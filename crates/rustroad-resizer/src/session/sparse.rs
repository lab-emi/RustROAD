// SPDX-License-Identifier: Apache-2.0
//! Bridge the netlist journal to RustSTA's persistent physical data paths.
use super::*;

impl CandidateState {
    fn start(&mut self, nl: &GateNetlist, options: &AnalysisOptions) {
        if self.live.is_none() {
            self.live = PhysicalSession::new(
                &EcoView {
                    netlist: nl,
                    keys: &self.keys,
                    ids: &self.ids,
                    graph: &self.graph,
                    constraints: &self.constraints,
                },
                &self.corners,
                &self.lowered,
                options,
            );
        }
    }

    fn extend_keys(&mut self, nl: &GateNetlist, patch: &[NetPatch<'_>]) -> Result<()> {
        let mut instances = BTreeSet::new();
        for p in patch {
            for key in &p.terminals {
                if let SessionNodeKey::Pin(pin) = key
                    && !self.ids.contains_key(key)
                {
                    let inst = nl.pin(*pin)?.inst;
                    instances.insert((inst.index(), inst));
                }
            }
        }
        for (_, inst) in instances {
            for &pin in &nl.instance(inst)?.connected {
                let key = SessionNodeKey::Pin(pin);
                if nl.pin(pin)?.conn.is_some() && !self.ids.contains_key(&key) {
                    self.ids.insert(key, NodeId(self.keys.len() as u32));
                    self.keys.push(key);
                }
            }
        }
        Ok(())
    }

    fn shrink_keys(&mut self, len: usize) {
        for key in self.keys.drain(len..) {
            self.ids.remove(&key);
        }
    }
}

/// A full reanalysis can change endpoint identities. The sparse engine
/// checks their identity before publishing any delta, so its clients can
/// consult only the changed electrical rows and the live endpoint table.
pub(crate) enum TrialChecks<'a> {
    Full(&'a Checks),
    Sparse {
        keys: &'a [SessionNodeKey],
        corners: &'a [CornerAnalysis],
        journal: &'a Journal,
    },
}

impl Checks {
    fn apply(
        &mut self,
        keys: &[SessionNodeKey],
        corners: &[CornerAnalysis],
        journal: &Journal,
        derate: f64,
        electrical_only: bool,
    ) {
        let result = self;
        for (i, c) in corners.iter().enumerate() {
            for &r in journal.limits(i) {
                let row = &c.limits.rows[r];
                let key = (i, keys[row.node.index()], row.kind);
                if row.slack < 0. {
                    result.drvs.insert(key, row.slack);
                } else {
                    result.drvs.remove(&key);
                }
                if row.kind == LimitKind::MaxTransition && derate < 1. && row.limit > 0. {
                    let slack = row.limit * derate - row.value;
                    if slack < 0. {
                        result.slew_goals.insert(key, slack);
                    } else {
                        result.slew_goals.remove(&key);
                    }
                }
            }
            result.corners[i] = metrics(c);
            if electrical_only {
                continue;
            }
            for j in journal.endpoints(i) {
                let ep = c.endpoints.endpoints.values().as_slice().get(j).unwrap();
                let key = (i, keys[ep.node.index()]);
                if let Some(r) = &ep.setup {
                    result.setup.insert(key, r.slack);
                }
                if let Some(r) = &ep.hold {
                    result.hold.insert(key, r.slack);
                }
            }
        }
    }
}

impl TrialChecks<'_> {
    /// Evaluate snapshot-based policy without copying endpoint maps for
    /// electrical passes. A sparse trial preserves endpoint coverage.
    pub(crate) fn inspect<T>(
        self,
        before: &Checks,
        derate: f64,
        electrical: bool,
        f: impl FnOnce(&Checks, &Checks, bool) -> T,
    ) -> T {
        let Self::Sparse {
            keys,
            corners,
            journal,
        } = self
        else {
            let Self::Full(after) = self else {
                unreachable!()
            };
            return f(before, after, false);
        };
        // A snapshot policy that sums electrical violations must preserve
        // the original iteration order, including for floating-point ties.
        // Clone those maps once and borrow the original check set directly.
        let mut after = if electrical {
            Checks {
                corners: before.corners.clone(),
                drvs: before.drvs.clone(),
                slew_goals: before.slew_goals.clone(),
                ..Checks::default()
            }
        } else {
            before.clone()
        };
        after.apply(keys, corners, journal, derate, electrical);
        f(before, &after, true)
    }
}

pub(super) fn metrics(c: &CornerAnalysis) -> CornerMetrics {
    let s = c.summary();
    let counts = DRV_KINDS.map(|k| c.limits.kind(k).violating);
    CornerMetrics {
        corner: c.corner_name.clone(),
        wns_ns: s.wns_setup_ns.map(|x| x.min(0.)),
        tns_ns: s.tns_setup_ns,
        worst_setup_slack_ns: s.wns_setup_ns,
        worst_hold_slack_ns: s.wns_hold_ns,
        setup_violations: s.violating_setup,
        hold_violations: s.violating_hold,
        drvs: DrvCounts {
            slew: counts[0],
            cap: counts[1],
            fanout: counts[2],
        },
    }
}

impl Timing {
    pub(super) fn prepare_patch(&mut self) {
        if self.compute_backward {
            self.current
                .state
                .start(&self.current.netlist, &self.options);
        }
    }

    pub(super) fn patch(
        &mut self,
        bindings: &[NetPatch<'_>],
        before: &mut Checks,
        screening: Screening,
        mut accept: impl FnMut(&GateNetlist, &Checks, TrialChecks<'_>, Option<usize>) -> bool,
    ) -> Result<Decision> {
        let state = &mut self.current.state;
        let nl = &self.current.netlist;
        let len = state.keys.len();
        if state.live.is_none() {
            return Ok(Decision::Rebuild);
        }
        state.extend_keys(nl, bindings)?;
        let view = EcoView {
            netlist: nl,
            keys: &state.keys,
            ids: &state.ids,
            graph: &state.graph,
            constraints: &state.constraints,
        };
        let result = state.live.as_mut().unwrap().trial(
            &view,
            &mut state.corners,
            &state.lowered,
            &mut state.backward,
            bindings,
            screening,
            |corners, journal, only| {
                let ok = accept(
                    nl,
                    before,
                    TrialChecks::Sparse {
                        keys: view.keys,
                        corners,
                        journal,
                    },
                    only,
                );
                // The all-corner callback is the last veto point. Publication
                // touches only journal rows. No accepted map is copied.
                if ok && only.is_none() {
                    before.apply(view.keys, corners, journal, self.slew_derate, false);
                }
                ok
            },
        );
        if !matches!(result, Ok(Decision::Accepted(_))) {
            state.shrink_keys(len);
        } else {
            state.edited = true;
        }
        let decision = result.map_err(|e| timing_diags(vec![e]))?;
        if let Decision::Accepted(work) | Decision::Rejected(work) = &decision {
            state.forward_nodes = work.forward;
            self.profile.sparse_trials += 1;
            self.profile.forward_nodes += work.forward;
            self.profile.waveform_nodes += work.wave;
            self.profile.corner_nodes += work.nodes;
            self.profile.rc_nets += work.bindings;
            self.profile.backward_nodes += work.backward;
        }
        Ok(decision)
    }
}
