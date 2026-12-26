// SPDX-License-Identifier: Apache-2.0
//! Hold repair with delay-matched buffers.
use super::*;
// A veto belongs to a specific endpoint and alternative, not to the
// remaining endpoints in the pass. Each pin gets a bounded set of drives.
#[derive(Default)]
pub(super) struct Attempts(FxHashMap<SessionNodeKey, usize>);

impl Attempts {
    pub(super) fn reject(&mut self, target: Target) {
        if let Target::Hold(pin) = target {
            *self.0.entry(pin).or_default() += 1;
        }
    }

    pub(super) fn accepted(&mut self, batch: &[Proposal]) {
        for p in batch {
            if let Target::Hold(pin) = p.target {
                self.0.remove(&pin);
            }
        }
    }

    // Only advance alternatives for offending branches. Derive ownership
    // while trial connectivity still contains both names of each split.
    pub(super) fn prune(
        &mut self,
        batch: &ProposalBatch,
        nl: &GateNetlist,
        before: &Checks,
        after: &Checks,
        margin: f64,
    ) -> Option<ProposalBatch> {
        let mut bad = rustc_hash::FxHashSet::default();
        for (&key, &s) in &after.drvs {
            if s + EPSILON < before.drvs.get(&key).copied().unwrap_or_default() {
                bad.insert(key.1);
            }
        }
        for (&key, &s) in &after.setup {
            if s + EPSILON < before.setup.get(&key).copied().unwrap_or_default().min(0.) {
                bad.insert(key.1);
            }
        }
        for (&key, &s) in &before.hold {
            if after
                .hold
                .get(&key)
                .is_none_or(|&new| new + EPSILON < s.min(margin))
            {
                bad.insert(key.1);
            }
        }
        let nets: BTreeSet<_> = bad
            .iter()
            .filter_map(|&key| {
                let SessionNodeKey::Pin(pin) = key else {
                    return None;
                };
                let Conn::Net(n) = nl.pin(pin).ok()?.conn? else {
                    return None;
                };
                Some(nl.net_label(n))
            })
            .collect();
        let mut keep = Vec::new();
        for group in batch.proposals.chunk_by(|a, b| a.target == b.target) {
            let p = &group[0];
            let Target::Hold(pin) = p.target else {
                continue;
            };
            let worst = |c: &Checks| {
                (0..c.corners.len())
                    .filter_map(|i| c.hold.get(&(i, pin)).copied())
                    .fold(f64::INFINITY, f64::min)
            };
            let regressed = group.iter().any(|p| matches!(&p.edit, Edit::InsertBuffer{net, net_out, ..} if nets.contains(net) || nets.contains(net_out)));
            if regressed || bad.contains(&pin) || worst(after) <= worst(before) + EPSILON {
                self.reject(p.target);
            } else {
                keep.extend_from_slice(group);
            }
        }
        if keep.len() == batch.proposals.len() {
            // A remote sibling or aggregate check can veto a batch with
            // no local witness. Defer one alternative and retry the rest.
            let last = keep.last()?.target;
            keep.retain(|p| p.target != last);
            self.reject(last);
        }
        Some(ProposalBatch {
            target: keep.first()?.target,
            proposals: keep,
        })
    }
}

impl Planner<'_> {
    pub(super) fn hold_batch(
        &self,
        sequence: &mut usize,
        remaining: usize,
        attempts: &Attempts,
        chains: &setup::chains::Chains,
        access: &crate::legalize::Access<'_>,
        legalization: &mut LegalizationStats,
    ) -> Result<Option<ProposalBatch>> {
        let budget = remaining
            .min(self.limits.max_candidates_per_pass)
            .min(self.limits.max_critical_paths);
        let mut out = Vec::new();
        if !self.allow_new_cell || budget == 0 {
            return Ok(None);
        }
        let mut nets = rustc_hash::FxHashSet::default();
        let mut names = rustc_hash::FxHashSet::default();

        // The global ranking includes removal on async control pins.
        // Consume each endpoint once at its worst corner so that a fast
        // removal path cannot be masked by a less restrictive hold check.
        for (_, key, slack) in self.ranked(true) {
            let Some(n) = self.net_of(key).filter(|&n| self.data_net(n)) else {
                continue;
            };
            let root = chains.root(n, self.limits.max_depth);
            let skip = attempts.0.get(&key).copied().unwrap_or_default();
            if skip >= 9 || nets.contains(&root) || !chains.can_extend(n, self.limits.max_depth) {
                continue;
            }
            let Some((sink, at)) = (match key {
                SessionNodeKey::Pin(p) => {
                    let info = pin_info(self.view.nl, p);
                    (info.direction == PinDir::Input
                        && self.model.can_rewire(p)
                        && !self.model.protected_cells.contains(info.instance))
                    .then(|| {
                        (
                            Sink::Pin {
                                instance: info.instance.to_owned(),
                                pin: info.pin.to_owned(),
                            },
                            self.location(key),
                        )
                    })
                }
                SessionNodeKey::PortBit(bit) => self
                    .model
                    .ports
                    .get(&n)
                    .filter(|ports| ports.len() == 1)
                    .and_then(|ports| {
                        ports
                            .iter()
                            .find(|p| p.bit == bit && p.direction == PortDir::Output)
                    })
                    .map(|p| {
                        (
                            Sink::Port {
                                port: self.view.nl.net_label(n),
                            },
                            p.at,
                        )
                    }),
            }) else {
                continue;
            };
            let Some(at) = at.or_else(|| self.driver_location(n)) else {
                continue;
            };
            let target = Target::Hold(key);
            let variants = self.buffer_variants(target, self.limits.hold_margin_ns - slack);
            if names.is_empty() {
                names.extend(
                    self.view.nl.nets().filter_map(|(_, net)| {
                        net.name.map(|s| self.view.nl.resolve(s).to_owned())
                    }),
                );
            }
            let fresh = self.fresh_name_pair(&mut names, sequence);
            // Splitting one short path reduces loading on its siblings.
            // Delay the shared branch if several endpoints on it need hold
            // reserve. The trial still checks every sibling and corner.
            let shared = [Some(root), (n != root).then_some(n)]
                .into_iter()
                .flatten()
                .filter_map(|branch| {
                    if !matches!(key, SessionNodeKey::Pin(_))
                        || !self.data_net(branch)
                        || !chains.can_extend(branch, self.limits.max_depth)
                    {
                        return None;
                    }
                    // Leave saturated repeater subtrees attached to their current
                    // driver. Direct hold sinks may still share a delay cell.
                    let include_repeaters =
                        chains.can_extend_branch(branch, self.limits.max_depth, 1);
                    if branch != n && !include_repeaters {
                        return None;
                    }
                    let mut loads = self.sinks(branch);
                    loads.retain(|load| {
                        let p = pin_info(self.view.nl, load.pin);
                        include_repeaters
                            && self.families.family(p.cell).is_some_and(|(f, _)| {
                                matches!(f.kind, CellKind::Buffer | CellKind::Delay)
                            })
                            || (0..self.checks.corners.len()).any(|corner| {
                                self.checks
                                    .hold
                                    .contains_key(&(corner, SessionNodeKey::Pin(load.pin)))
                            })
                    });
                    if !loads.is_empty()
                        && (loads.len() > 1 || branch != n)
                        && loads.len() <= self.default_max_fanout
                    {
                        let anchor = self
                            .driver_location(branch)
                            .unwrap_or_else(|| center(&loads));
                        Some((branch, self.sink_pins(&loads), anchor, self.loads(&loads)))
                    } else {
                        None
                    }
                });
            let single = match key {
                SessionNodeKey::Pin(pin) => self.loads(&[PlacedSink { pin, at }]),
                SessionNodeKey::PortBit(_) => Vec::new(),
            };
            let rate = self.wire_rate().max(self.stage_cap_per_dbu);
            let mut choices = Vec::new();
            for (branch, pins, anchor, loads) in
                shared.chain(std::iter::once((n, vec![sink], at, single)))
            {
                let mut count = 0;
                let mut delay = false;
                for &v in &variants {
                    let is_delay = self
                        .families
                        .family(&v.name)
                        .is_some_and(|(f, _)| f.kind == CellKind::Delay);
                    if delay && is_delay || v.max_fanout.is_some_and(|f| f < pins.len() as f64) {
                        continue;
                    }
                    let master = &self.model.masters[&v.name];
                    let origin = cell_origin(anchor, master);
                    let Some(pos) = self
                        .legal
                        .plan_with_retry(&fresh.0, master, origin, access, true)?
                    else {
                        legalization.rejected += 1;
                        continue;
                    };
                    let at = [
                        pos.placed.x + master.size[0] / 2,
                        pos.placed.y + master.size[1] / 2,
                    ];
                    let cap = if loads.is_empty() {
                        distance(at, anchor) as f64 * rate
                    } else {
                        steiner::load_pf(at, &loads, rate)
                    };
                    if self.families.capacity(v) < cap {
                        continue;
                    }
                    let drive = self.named_buffer(branch, pins.clone(), origin, v, target, &fresh);
                    let mut group = vec![drive];
                    if !is_delay
                        && !delay
                        && pins.len() > 1
                        && branch == n
                        && out.len() + 2 <= budget
                        && chains.can_extend_branch(branch, self.limits.max_depth, 2)
                        && let Some(input) = self.buffer_input_pin(&v.name)
                        && let Some(d) = variants
                            .iter()
                            .filter(|d| {
                                self.families
                                    .family(&d.name)
                                    .is_some_and(|(f, _)| f.kind == CellKind::Delay)
                                    && self.families.capacity(d)
                                        > self.families.input(&v.name, input).cap_pf
                            })
                            .max_by(|a, b| {
                                self.families
                                    .capacity(a)
                                    .total_cmp(&self.families.capacity(b))
                            })
                    {
                        let pair = self.fresh_name_pair(&mut names, sequence);
                        let master = &self.model.masters[&d.name];
                        let origin = cell_origin(at, master);
                        if let Some(pos) = self
                            .legal
                            .plan_with_retry(&pair.0, master, origin, access, true)?
                        {
                            let loc = [
                                pos.placed.x + master.size[0] / 2,
                                pos.placed.y + master.size[1] / 2,
                            ];
                            if self.families.capacity(d)
                                > self.families.input(&v.name, input).cap_pf
                                    + distance(loc, at) as f64 * rate
                            {
                                let sink = Sink::Pin {
                                    instance: fresh.0.clone(),
                                    pin: input.to_owned(),
                                };
                                group.push(self.named_buffer(
                                    branch,
                                    vec![sink],
                                    origin,
                                    d,
                                    target,
                                    &pair,
                                ));
                            }
                        } else {
                            legalization.rejected += 1;
                        }
                    }
                    choices.push(group);
                    delay |= is_delay;
                    count += 1;
                    if count >= 3 {
                        break;
                    }
                }
            }
            if let Some(p) = choices.into_iter().nth(skip) {
                out.extend(p);
                nets.insert(root);
                if out.len() >= budget {
                    break;
                }
            }
        }
        Ok(out.first().map(|p| p.target).map(|target| ProposalBatch {
            target,
            proposals: out,
        }))
    }
}

/// A necessary-condition screen. The setup-limiting corner often
/// vetoes a delay cell. Never infer the sign of a slack change from
/// the buffer delay alone: upstream loading can change too.
pub(super) fn primary(target: Target, before: &Checks) -> Option<usize> {
    if !matches!(target, Target::Hold(_)) {
        return None;
    }
    let slack = |c: &CornerMetrics| c.worst_setup_slack_ns.unwrap_or(f64::INFINITY);
    before
        .corners
        .iter()
        .enumerate()
        .min_by(|a, b| slack(a.1).total_cmp(&slack(b.1)))
        .map(|(i, _)| i)
}

/// Sparse trials cannot add or lose endpoints. Unchanged rows still
/// meet the same per-pin inequalities as in the full acceptance rule.
pub(super) fn screen(
    before: &Checks,
    trial: &crate::session::TrialChecks<'_>,
    only: Option<usize>,
    target: Target,
    batch: &[Proposal],
    margin: f64,
) -> Option<bool> {
    let Target::Hold(pin) = target else {
        return None;
    };
    let crate::session::TrialChecks::Sparse {
        keys,
        corners,
        journal,
    } = trial
    else {
        return None;
    };
    let pins = batch
        .iter()
        .filter_map(|p| match p.target {
            Target::Hold(k) => Some(k),
            _ => None,
        })
        .chain(batch.is_empty().then_some(pin));
    let mut targets: FxHashMap<_, _> = pins.map(|k| (k, vec![None; corners.len()])).collect();
    for (i, c) in corners
        .iter()
        .enumerate()
        .filter(|(i, _)| only.is_none_or(|j| j == *i))
    {
        let old = &before.corners[i];
        let now = c.summary();
        if now.wns_setup_ns.unwrap_or(0.).min(0.) + EPSILON < old.wns_ns.unwrap_or(0.)
            || now.tns_setup_ns + EPSILON < old.tns_ns
        {
            return Some(false);
        }
        for &idx in journal.limits(i) {
            let row = &c.limits.rows[idx];
            if row.slack < 0.
                && before
                    .drvs
                    .get(&(i, keys[row.node.index()], row.kind))
                    .is_none_or(|&old| row.slack + EPSILON < old)
            {
                return Some(false);
            }
        }
        for j in journal.endpoints(i) {
            let ep = &c.endpoints.endpoints.values().as_slice()[j];
            let key = keys[ep.node.index()];
            if let Some(setup) = &ep.setup
                && setup.slack + EPSILON
                    < before.setup.get(&(i, key)).copied().unwrap_or(0.).min(0.)
            {
                return Some(false);
            }
            if let Some(hold) = &ep.hold {
                let old = before.hold[&(i, key)];
                if hold.slack < 0. && (old >= 0. || hold.slack + EPSILON < old) {
                    return Some(false);
                }
                if let Some(t) = targets.get_mut(&key) {
                    t[i] = Some(hold.slack)
                } else if hold.slack + EPSILON < old.min(margin) {
                    return Some(false);
                }
            }
        }
    }
    Some(
        !targets.is_empty()
            && targets.into_iter().all(|(k, changes)| {
                let mut old = f64::INFINITY;
                let mut new = f64::INFINITY;
                for (i, slack) in changes.into_iter().enumerate() {
                    if let Some(&v) = before.hold.get(&(i, k)) {
                        old = old.min(v);
                        if only.is_none_or(|j| j == i) {
                            new = new.min(slack.unwrap_or(v));
                        }
                    }
                }
                // A primary-only minimum is an upper bound on the final one.
                old < margin && new > old + EPSILON
            }),
    )
}

/// Preserve each live setup, electrical and non-target hold constraint.
/// Positive slack above the requested reserve is available for repair.
pub(super) fn improves(
    before: &Checks,
    after: &Checks,
    pins: impl Iterator<Item = SessionNodeKey>,
    margin: f64,
) -> bool {
    if before.corners.len() != after.corners.len()
        || before
            .corners
            .iter()
            .zip(&after.corners)
            .any(|(a, b)| a.corner != b.corner)
        || after
            .drvs
            .iter()
            .any(|(key, &slack)| slack + EPSILON < before.drvs.get(key).copied().unwrap_or(0.0))
        || after.setup.iter().any(|(key, &slack)| {
            slack + EPSILON < before.setup.get(key).copied().unwrap_or(0.0).min(0.0)
        })
    {
        return false;
    }
    let mut worst: FxHashMap<_, _> = pins.map(|k| (k, (f64::INFINITY, f64::INFINITY))).collect();
    for (key, &old) in &before.hold {
        let Some(&new) = after.hold.get(key) else {
            return false;
        };
        if let Some((a, b)) = worst.get_mut(&key.1) {
            *a = a.min(old);
            *b = b.min(new);
        } else if new + EPSILON < old.min(margin) {
            return false;
        }
    }
    !worst.is_empty() && worst.values().all(|&(a, b)| a < margin && b > a + EPSILON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn veto_advances_only_the_stalled_endpoint_and_keeps_pairs_atomic() {
        let [a, b] = [0, 1].map(SessionNodeKey::PortBit);
        let sample = |s| Checks {
            corners: vec![CornerMetrics {
                corner: "ss".into(),
                wns_ns: Some(0.),
                tns_ns: 0.,
                worst_setup_slack_ns: Some(1.),
                worst_hold_slack_ns: Some(-0.1),
                setup_violations: 0,
                hold_violations: 1,
                drvs: Default::default(),
            }],
            hold: FxHashMap::from_iter([((0, a), -0.1), ((0, b), s)]),
            ..Default::default()
        };
        let proposal = |k| Proposal {
            target: Target::Hold(k),
            kind: Kind::Hold,
            place: None,
            edit: Edit::Resize {
                instance: "x".into(),
                cell: "d".into(),
            },
        };
        let both = ProposalBatch {
            target: Target::Hold(a),
            proposals: vec![proposal(a), proposal(a), proposal(b)],
        };
        let mut attempts = Attempts::default();
        let nl = GateNetlist::new("shared").unwrap();
        let retry = attempts
            .prune(&both, &nl, &sample(-0.2), &sample(0.), 0.05)
            .unwrap();
        assert_eq!(retry.proposals.len(), 1);
        assert!(retry.target == Target::Hold(b));
        assert_eq!(attempts.0.get(&a), Some(&1));
        assert!(!attempts.0.contains_key(&b));
    }

    #[test]
    fn every_hold_target_must_improve_without_spending_other_reserves() {
        let [a, b, sibling] = [1, 2, 3].map(SessionNodeKey::PortBit);
        let sample = |sa, sb, sc| Checks {
            hold: FxHashMap::from_iter([((0, a), sa), ((0, b), sb), ((0, sibling), sc)]),
            ..Default::default()
        };
        let before = sample(0.01, 0.02, 0.04);
        let ok = |after: &Checks| improves(&before, after, [a, b].into_iter(), 0.05);
        assert!(ok(&sample(0.07, 0.06, 0.04)));
        // A better global minimum must not hide a stalled or missing target.
        assert!(!ok(&sample(0.07, 0.02, 0.04)));
        assert!(!ok(&sample(0.07, 0.06, 0.03)));
        let mut after = sample(0.07, 0.06, 0.04);
        after.setup.insert((0, b), -0.01);
        assert!(!ok(&after));
        after.setup.clear();
        after.drvs.insert((0, b, LimitKind::MaxTransition), -0.01);
        assert!(!ok(&after));
        after.drvs.clear();
        after.hold.remove(&(0, b));
        assert!(!ok(&after));
    }
}
