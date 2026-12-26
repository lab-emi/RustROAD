// SPDX-License-Identifier: Apache-2.0
//! Recover surplus area after the final electrical pass.
use super::*;

// Downsize and pin assignment can both affect a branched route. Preserve
// its full transition reserve when doing both in an annotated run.
fn may_relax_load(annotated: bool, sinks: usize) -> bool {
    !annotated || sinks == 1
}

// The routed wire can pick up coupling and detours. For wire-dominated
// loads (at least 60% wire), a third more wire capacitance can add 20%
// or more to total load. Keep the entire transition margin on those nets.
fn can_release_margin(pin_pf: f64, total_pf: f64) -> bool {
    pin_pf > 0. && total_pf >= pin_pf && total_pf - pin_pf < 0.60 * total_pf
}

#[derive(Default)]
pub(super) struct Reserve(FxHashMap<(usize, SessionNodeKey, LimitKind), f64>);

impl Reserve {
    pub(super) fn new(plan: &Planner<'_>) -> Self {
        let mut reserve = Self::default();
        let derate = plan.limits.slew_derate;
        if derate >= 1. {
            return reserve;
        }
        let mut compact = rustc_hash::FxHashSet::default();
        for (net, info) in plan.view.nl.nets() {
            if info.pins.len() < 2
                || info.pins.len() - 1 > plan.default_max_fanout
                || plan.model.ports.contains_key(&net)
                || !plan.data_net(net)
            {
                continue;
            }
            let Some(at) = plan.driver_location(net) else {
                continue;
            };
            let sinks = plan.sinks(net);
            if sinks.len() + 1 != info.pins.len() {
                continue;
            }
            let loads = plan.loads(&sinks);
            let pin_pf = loads.iter().map(|l| l.pin_pf).sum::<f64>();
            let total_pf = steiner::load_pf(at, &loads, plan.stage_cap_per_dbu);
            if may_relax_load(!plan.model.activity.is_empty(), sinks.len())
                && can_release_margin(pin_pf, total_pf)
            {
                compact.insert(net);
            }
        }
        // Both endpoints of the same wire share its uncertainty. A missing
        // or incomplete model keeps the full guard, as does a new pin.
        for (i, c) in plan.view.corners.iter().enumerate() {
            for row in &c.limits.rows {
                let key = plan.view.keys[row.node.index()];
                if row.kind == LimitKind::MaxTransition
                    && row.limit > 0.
                    && plan.net_of(key).is_some_and(|net| compact.contains(&net))
                {
                    reserve
                        .0
                        .insert((i, key, row.kind), -0.5 * (1. - derate) * row.limit);
                }
            }
        }
        reserve
    }

    pub(super) fn regressions<'a>(
        &'a self,
        before: &'a Checks,
        after: &'a Checks,
    ) -> impl Iterator<Item = SessionNodeKey> + 'a {
        after.slew_goals.iter().filter_map(|(key, &slack)| {
            let old = before.slew_goals.get(key).copied().unwrap_or_default();
            let floor = old.min(self.0.get(key).copied().unwrap_or_default());
            (slack + EPSILON < floor).then_some(key.1)
        })
    }
}

/// A short final setup sweep is useful only when the regular pass ran
/// out of budget with less than half the requested guard. Never spend the
/// extra sweeps needed for negative-slack repair on area recovery.
pub(super) fn revisit_setup(checks: &Checks, limits: &ResizerLimits, accepted: usize) -> bool {
    accepted == limits.max_iterations
        && checks.drvs.is_empty()
        && checks.corners.iter().all(|c| c.setup_violations == 0)
        && checks.corners.iter().any(|c| {
            c.worst_setup_slack_ns
                .is_some_and(|s| s < limits.setup_margin_ns * 0.5)
        })
}

struct Candidate {
    switching: f64,
    headroom: f64,
    area: f64,
    leakage: f64,
    instance: String,
    proposal: Proposal,
}

impl Planner<'_> {
    pub(super) fn area_batches(
        &self,
        blocked: &BTreeMap<String, BTreeSet<String>>,
        guarded: bool,
    ) -> Vec<ProposalBatch> {
        let mut candidates = Vec::new();
        let slack_floor = if guarded {
            self.limits
                .area_margin_ns
                .max(2. * self.limits.setup_margin_ns)
        } else {
            self.limits.area_margin_ns
        };
        for (_, i) in self.view.nl.instances() {
            let name = self.view.nl.resolve(i.name);
            if !self.editable(name) {
                continue;
            }
            let master = self
                .view
                .nl
                .resolve(self.view.nl.cell(i.cell).unwrap().name);
            let Some((family, rank)) = self.families.family(master) else {
                continue;
            };
            if guarded && (family.sequential || rank == 0) {
                continue;
            }
            let before = &family.variants[rank];
            let mut outputs = i
                .connected
                .iter()
                .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Output)
                .peekable();
            let mut required_pf = 0_f64;
            let is_noncritical = outputs.peek().is_some()
                && outputs.all(|&p| {
                    let n = self.nodes[&SessionNodeKey::Pin(p)];
                    let Some(net) = self.net_of(SessionNodeKey::Pin(p)) else {
                        return false;
                    };
                    if !self.data_net(net) {
                        return false;
                    }
                    // Reserve wire headroom with the same distributed estimate
                    // used for drive sizing. Exclude unknown boundary loads.
                    if self.model.ports.contains_key(&net) {
                        return false;
                    }
                    let sinks = self.sinks(net);
                    if sinks.is_empty() || sinks.len() > self.default_max_fanout {
                        return false;
                    }
                    let Some(at) = self.driver_location(net) else {
                        return false;
                    };
                    let rate = self.wire_rate().max(self.stage_cap_per_dbu);
                    required_pf = required_pf.max(steiner::load_pf(at, &self.loads(&sinks), rate));
                    self.view.backward.iter().all(|s| {
                        s.pin_slack[n.index()]
                            .iter()
                            .map(|p| p[An::Late.index()])
                            .filter(|x| x.is_finite())
                            .reduce(f64::min)
                            .is_some_and(|slack| slack > slack_floor)
                    })
                });
            if !is_noncritical {
                continue;
            }
            let best = family.variants[..rank]
                .iter()
                .filter(|v| {
                    !blocked
                        .get(name)
                        .is_some_and(|cells| cells.contains(&v.name))
                })
                .filter(|v| {
                    (!guarded || self.families.capacity(v) > required_pf)
                        && v.max_cap
                            .is_none_or(|cap| cap * self.limits.slew_derate > required_pf)
                })
                .filter(|v| {
                    (v.area < before.area - EPSILON
                        && v.leakage
                            .zip(before.leakage)
                            .is_none_or(|(a, b)| a <= b + EPSILON))
                        || ((v.area - before.area).abs() <= EPSILON
                            && v.leakage
                                .zip(before.leakage)
                                .is_some_and(|(a, b)| a + EPSILON < b))
                })
                .min_by(|a, b| {
                    a.area
                        .total_cmp(&b.area)
                        .then_with(|| {
                            a.leakage
                                .unwrap_or(f64::INFINITY)
                                .total_cmp(&b.leakage.unwrap_or(f64::INFINITY))
                        })
                        .then(a.name.cmp(&b.name))
                });
            if let Some(v) = best
                && let Some(prop) = self.resize(name, v, Kind::Down, Target::Area)
            {
                let area_gain = (before.area - v.area).max(0.0);
                let leak_gain = before
                    .leakage
                    .zip(v.leakage)
                    .map_or(0.0, |(b, a)| (b - a).max(0.0));
                // On marginal designs prefer cells with the greatest
                // characterized drive reserve after downsizing. The full
                // corner checks still decide whether the batch commits.
                let headroom = if guarded {
                    self.families.capacity(v) / required_pf.max(EPSILON)
                } else {
                    0.
                };
                candidates.push(Candidate {
                    switching: self.downsize_gain(&i.connected, &v.name),
                    headroom,
                    area: area_gain,
                    leakage: leak_gain,
                    instance: name.to_owned(),
                    proposal: prop,
                });
            }
        }
        candidates.sort_by(|a, b| {
            b.switching
                .total_cmp(&a.switching)
                .then(b.headroom.total_cmp(&a.headroom))
                .then(b.area.total_cmp(&a.area))
                .then(b.leakage.total_cmp(&a.leakage))
                .then(a.instance.cmp(&b.instance))
        });
        if candidates.is_empty() {
            return Vec::new();
        }
        // A guarded sweep tries one batch with bounded backoff. The
        // ordinary sweep can repeatedly refill the smaller batch.
        let batch_size = if guarded { 512 } else { 256 };
        let proposals = candidates
            .into_iter()
            .take(batch_size)
            .map(|c| c.proposal)
            .collect();
        vec![ProposalBatch {
            proposals,
            target: Target::Area,
        }]
    }

    pub(super) fn area(&self) -> Vec<Proposal> {
        let mut cells: Vec<_> = self.view.nl.instances().collect();
        cells.sort_unstable_by_key(|(_, i)| self.view.nl.resolve(i.name));
        let mut out = Vec::new();
        for (_, i) in cells {
            let name = self.view.nl.resolve(i.name);
            if !self.editable(name) {
                continue;
            }
            let master = self
                .view
                .nl
                .resolve(self.view.nl.cell(i.cell).unwrap().name);
            let Some((family, rank)) = self.families.family(master) else {
                continue;
            };
            let before = &family.variants[rank];
            let mut outputs = i
                .connected
                .iter()
                .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Output)
                .peekable();
            let is_noncritical = outputs.peek().is_some()
                && outputs.all(|&p| {
                    let n = self.nodes[&SessionNodeKey::Pin(p)];
                    let Some(net) = self.net_of(SessionNodeKey::Pin(p)) else {
                        return false;
                    };
                    if !self.data_net(net) {
                        return false;
                    }
                    // Preserve drive strength on multi-load or long-span nets so
                    // post-route 3D coupled wire capacitance never triggers cap/slew DRVs.
                    let sinks = self.sinks(net);
                    if sinks.len() >= 5 {
                        return false;
                    }
                    if let Some(d_pos) = self.location(SessionNodeKey::Pin(p)) {
                        let (mut lx, mut ux, mut ly, mut uy) =
                            (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
                        for s in &sinks {
                            lx = lx.min(s.at[0]);
                            ux = ux.max(s.at[0]);
                            ly = ly.min(s.at[1]);
                            uy = uy.max(s.at[1]);
                        }
                        let span_dbu = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly));
                        let limit_dbu = self.long_wire_dbu / 2;
                        if span_dbu >= limit_dbu {
                            return false;
                        }
                    }
                    self.view.backward.iter().all(|s| {
                        s.pin_slack[n.index()]
                            .iter()
                            .map(|p| p[An::Late.index()])
                            .filter(|x| x.is_finite())
                            .reduce(f64::min)
                            .is_some_and(|slack| slack > self.limits.area_margin_ns)
                    })
                });
            if is_noncritical {
                for v in family.variants[..rank].iter().filter(|v| {
                    v.area < before.area
                        && v.leakage.zip(before.leakage).is_none_or(|(a, b)| a <= b)
                }) {
                    out.extend(self.resize(name, v, Kind::Down, Target::Area));
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}

// A resized register shares the clock and reset nets with many
// unrelated edits. Attribute an electrical veto to the driver of the
// offending net, never to the full input cone of a register.
pub(super) fn retry_area(
    mut batch: ProposalBatch,
    nl: &GateNetlist,
    violations: impl Iterator<Item = SessionNodeKey>,
    blocked: &mut BTreeMap<String, BTreeSet<String>>,
) -> Option<ProposalBatch> {
    let mut drivers = BTreeSet::new();
    for key in violations {
        let SessionNodeKey::Pin(pin) = key else {
            continue;
        };
        if let Some(Conn::Net(n)) = nl.pin(pin).ok()?.conn {
            for &p in &nl.net(n).ok()?.pins {
                let info = pin_info(nl, p);
                if info.direction == PinDir::Output {
                    drivers.insert(info.instance);
                }
            }
        }
    }
    let old_len = batch.proposals.len();
    // A weak variant failing transition does not rule out an
    // intermediate drive strength on the next area sweep.
    batch.proposals.retain(|p| {
        if let Edit::Resize { instance, cell } = &p.edit
            && drivers.contains(instance.as_str())
        {
            blocked
                .entry(instance.clone())
                .or_default()
                .insert(cell.clone());
            false
        } else {
            true
        }
    });
    (!batch.proposals.is_empty() && batch.proposals.len() < old_len).then_some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exhausted_setup_with_a_partial_margin_gets_an_extra_sweep() {
        let limits = ResizerLimits {
            max_iterations: 8,
            setup_margin_ns: 0.4,
            ..Default::default()
        };
        let row = |slack: f64| CornerMetrics {
            corner: "ss".into(),
            wns_ns: Some(slack.min(0.)),
            tns_ns: slack.min(0.),
            worst_setup_slack_ns: Some(slack),
            worst_hold_slack_ns: Some(0.2),
            setup_violations: u32::from(slack < 0.),
            hold_violations: 0,
            drvs: Default::default(),
        };
        let check = |slack, accepted| {
            revisit_setup(
                &Checks {
                    corners: vec![row(0.8), row(slack)],
                    ..Default::default()
                },
                &limits,
                accepted,
            )
        };
        assert!(check(0.1, 8));
        assert!(!check(0.1, 7));
        assert!(!check(0.1, 9));
        assert!(!check(0.2, 8));
        assert!(!check(-0.02, 8));
    }

    #[test]
    fn only_point_to_point_loads_may_spend_margin_during_activity_recovery() {
        assert!(may_relax_load(false, 2));
        assert!(may_relax_load(true, 1));
        assert!(!may_relax_load(true, 2));
    }

    #[test]
    fn only_a_small_wire_share_can_release_half_the_transition_margin() {
        assert!(can_release_margin(0.030, 0.045));
        assert!(can_release_margin(0.050, 0.100));
        assert!(!can_release_margin(2., 5.));
        assert!(!can_release_margin(0.020, 0.100));
        assert!(!can_release_margin(0., 0.));
        assert!(!can_release_margin(0., 0.100));
    }
}
