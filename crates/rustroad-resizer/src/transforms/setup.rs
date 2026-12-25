// SPDX-License-Identifier: Apache-2.0
//! Bounded setup batches after electrical stabilization. Score the actual
//! legalized placement, with the same acceptance rule on the primary corner
//! and the final scenario set.
use super::*;
use crate::session::SetupTrial;
mod moves;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Action {
    Upsize,
    Hoist,
    Isolate,
    StrongBuffer,
    PinSwap,
    Clone,
}

/// Stable tie-breaks and tabu identities are names in the input design.
type Key = (Action, String, String, String, String);
struct SetupMove {
    key: Key,
    gain: f64,
    nets: Vec<NetId>,
    proposal: Option<Proposal>,
    moves: Vec<(PinId, NetId)>,
}

#[derive(Default)]
struct History {
    tabu: BTreeSet<Key>,
    failures: BTreeMap<Key, i32>,
}

impl History {
    fn reject(&mut self, keys: &[Key]) -> usize {
        if let [key] = keys {
            self.tabu.insert(key.clone());
        }
        for key in keys {
            *self.failures.entry(key.clone()).or_default() += 1;
        }
        (keys.len() / 2).max(1)
    }
    fn pack(
        &self,
        mut candidates: Vec<SetupMove>,
        count: usize,
        mut room: usize,
    ) -> Vec<SetupMove> {
        candidates.retain_mut(|m| {
            m.gain *= 0.6_f64.powi(self.failures.get(&m.key).copied().unwrap_or_default());
            m.gain > 0.002 && m.gain.is_finite() && !self.tabu.contains(&m.key)
        });
        candidates.sort_by(|x, y| y.gain.total_cmp(&x.gain).then_with(|| x.key.cmp(&y.key)));
        let mut used = BTreeSet::new();
        let mut out = Vec::new();
        for m in candidates {
            if out.len() == count {
                break;
            }
            if m.nets.iter().any(|net| used.contains(net)) {
                continue;
            }
            if matches!(
                m.key.0,
                Action::Isolate | Action::StrongBuffer | Action::Clone
            ) {
                if room == 0 {
                    continue;
                }
                room -= 1;
            }
            used.extend(m.nets.iter().copied());
            out.push(m);
        }
        out
    }
}

fn worst(checks: &Checks) -> Option<(usize, f64)> {
    checks
        .corners
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.worst_setup_slack_ns.map(|w| (i, w)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

fn score(checks: &Checks, corner: Option<usize>, margin: f64) -> (f64, f64) {
    let mut w = 0_f64;
    let mut t = 0.;
    for (i, c) in checks
        .corners
        .iter()
        .enumerate()
        .filter(|(i, _)| corner.is_none_or(|k| k == *i))
    {
        w = w.min(c.worst_setup_slack_ns.unwrap_or(margin) - margin);
        if margin == 0. {
            t += c.tns_ns;
        } else {
            // Sum in value order so the acceptance boundary cannot depend
            // on pin IDs or hash table insertion order.
            let mut violations: Vec<_> = checks
                .setup
                .iter()
                .filter_map(|(&(j, _), &s)| (i == j && s < margin).then_some(s - margin))
                .collect();
            violations.sort_unstable_by(f64::total_cmp);
            t += violations.into_iter().sum::<f64>();
        }
    }
    (w, t)
}

fn su_accept(
    before: &Checks,
    after: &Checks,
    primary: Option<usize>,
    limits: &ResizerLimits,
    repair_hold: bool,
) -> bool {
    let selected = |i| primary.is_none_or(|p| p == i);
    let dst = |i| if primary.is_some() { 0 } else { i };
    if after.corners.len() != primary.map_or(before.corners.len(), |_| 1)
        || before
            .corners
            .iter()
            .enumerate()
            .any(|(i, c)| selected(i) && c.corner != after.corners[dst(i)].corner)
        || before
            .setup
            .keys()
            .any(|&(i, k)| selected(i) && !after.setup.contains_key(&(dst(i), k)))
        || before
            .hold
            .keys()
            .any(|&(i, k)| selected(i) && !after.hold.contains_key(&(dst(i), k)))
    {
        return false;
    }
    for (a, b) in [
        (&before.drvs, &after.drvs),
        (&before.slew_goals, &after.slew_goals),
    ] {
        if b.iter().any(|(&(i, p, k), &s)| {
            a.get(&(primary.unwrap_or(i), p, k))
                .is_none_or(|&old| s < old)
        }) {
            return false;
        }
    }
    let old_hold = before
        .hold
        .iter()
        .filter(|((i, _), _)| selected(*i))
        .map(|(_, s)| *s)
        .fold(f64::INFINITY, f64::min);
    let floor = if repair_hold {
        old_hold.min(0.)
    } else {
        limits.hold_margin_ns
    };
    if after.hold.values().any(|&s| s < floor) {
        return false;
    }
    let (w, t) = score(before, primary, limits.setup_margin_ns);
    let (wn, tn) = score(after, None, limits.setup_margin_ns);
    let (dw, dt) = (wn - w, tn - t);
    (dw > 1e-5 && dt > -0.5_f64.max(0.01 * t.abs())) || (dw > -1e-6 && dt > 1e-4)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn repair(
    timing: &mut Timing,
    checks: &mut Checks,
    legal: &mut Legalizer,
    rc: &mut RcTable,
    model: &Model<'_>,
    families: &Families,
    rates: &WireModel,
    access: &crate::legalize::Access<'_>,
    limits: &ResizerLimits,
    repair_hold: bool,
    long_wire_dbu: u64,
    fanout: usize,
    sequence: &mut usize,
    transforms: &mut TransformCounts,
    legalization: &mut LegalizationStats,
) -> Result<bool> {
    let mut history = History::default();
    let mut count = 16;
    // A rejected batch consumes a trial but no legalization iteration.
    for _ in 0..limits.max_candidates_per_pass {
        if transforms.setup.accepted >= limits.max_iterations {
            break;
        }
        let Some((primary, slack)) = worst(checks).filter(|(_, w)| *w < limits.setup_margin_ns)
        else {
            break;
        };
        let room = limits
            .max_new_cells
            .saturating_sub(transforms.buffers_inserted + transforms.cloned);
        let plan = Planner::new(
            timing.view(),
            checks,
            model,
            legal,
            families,
            limits,
            long_wire_dbu,
            Default::default(),
            room > 0,
            fanout,
            rates.stage_cap_per_dbu(),
        );
        let batch = history.pack(plan.setup_moves(sequence, slack), count, room);
        if batch.is_empty() {
            break;
        }
        let mut placed = Vec::new();
        let mut undo = Vec::new();
        let mut edits = Vec::new();
        let mut moves = Vec::new();
        let mut keys = Vec::new();
        for m in batch {
            if let Some(p) = m.proposal {
                if let Some(at) = p.place {
                    let Some(pos) =
                        legal.plan(&at.instance, &model.masters[&at.master], at.anchor, access)?
                    else {
                        legalization.rejected += 1;
                        history.tabu.insert(m.key);
                        continue;
                    };
                    let moved = legal
                        .position(&at.instance)
                        .is_some_and(|(o, _)| [o.x, o.y] != [pos.placed.x, pos.placed.y]);
                    let prior = legal.apply_undoable(&at.instance, pos);
                    placed.push((at.instance.clone(), pos, moved));
                    undo.push((at.instance, prior));
                }
                edits.push(p.edit);
            }
            moves.extend(m.moves);
            keys.push(m.key);
        }
        if keys.is_empty() {
            continue;
        }
        let estimate = Estimate {
            model,
            legal,
            rates,
        };
        transforms.setup.trials += 1;
        let mut trial = SetupTrial {
            primary,
            accept: &|after, only| su_accept(checks, after, only, limits, repair_hold),
            stats: &mut transforms.setup,
        };
        let result = timing.try_setup(&estimate, rc, &edits, &moves, &mut trial, |nl| {
            depth::allowed(nl, model, families, limits.max_depth)
        });
        let next = match result {
            Ok(Some(next)) => next,
            Ok(None) | Err(Error::Edit(_)) => {
                legal.rollback_apply(undo);
                transforms.rollbacks += 1;
                count = history.reject(&keys);
                continue;
            }
            Err(e) => {
                legal.rollback_apply(undo);
                return Err(e);
            }
        };
        *checks = next;
        transforms.setup.accepted += 1;
        count = (2 * count).min(16);
        record_placements(legalization, &placed);
        for key in keys {
            let stats = &mut transforms.setup;
            match key.0 {
                Action::Upsize => {
                    stats.upsized += 1;
                    transforms.upsized += 1;
                }
                Action::Hoist => stats.hoisted += 1,
                Action::Isolate => {
                    stats.isolated += 1;
                    transforms.buffers_inserted += 1;
                }
                Action::StrongBuffer => {
                    stats.buffered += 1;
                    transforms.buffers_inserted += 1;
                }
                Action::PinSwap => {
                    stats.swapped += 1;
                    transforms.pins_swapped += 1;
                }
                Action::Clone => {
                    stats.cloned += 1;
                    transforms.cloned += 1;
                }
            }
        }
    }
    Ok(transforms.setup.accepted > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(slack: f64, hold: f64) -> Checks {
        let key = (0, SessionNodeKey::PortBit(0));
        Checks {
            corners: vec![CornerMetrics {
                corner: "ss".into(),
                wns_ns: Some(slack.min(0.)),
                tns_ns: slack.min(0.),
                worst_setup_slack_ns: Some(slack),
                worst_hold_slack_ns: Some(hold),
                setup_violations: u32::from(slack < 0.),
                hold_violations: u32::from(hold < 0.),
                drvs: Default::default(),
            }],
            setup: FxHashMap::from_iter([(key, slack)]),
            hold: FxHashMap::from_iter([(key, hold)]),
            ..Default::default()
        }
    }

    #[test]
    fn setup_margin_drives_positive_slack_and_is_validated() {
        let mut limits = ResizerLimits::default();
        let a = sample(0.12, 0.10);
        let b = sample(0.21, 0.04);
        assert!(!su_accept(&a, &b, None, &limits, true));
        limits.setup_margin_ns = 0.3;
        assert!(limits.validate().is_ok());
        assert!(su_accept(&a, &b, None, &limits, true));
        assert!(!su_accept(&a, &b, None, &limits, false));
        for invalid in [-0.01, f64::INFINITY, f64::NAN] {
            limits.setup_margin_ns = invalid;
            assert!(limits.validate().is_err());
        }
    }

    #[test]
    fn veto_new_or_worsened_hard_and_derated_violations_and_missing_endpoints() {
        let mut a = sample(-0.2, -0.01);
        let mut b = sample(-0.1, -0.01);
        let limits = ResizerLimits {
            slew_derate: 0.85,
            ..Default::default()
        };
        let accepts = |a: &Checks, b: &Checks| {
            su_accept(a, b, None, &limits, true) && su_accept(a, b, Some(0), &limits, true)
        };
        let key = (0, SessionNodeKey::PortBit(1), LimitKind::MaxTransition);
        assert!(accepts(&a, &b));
        assert!(!accepts(&a, &sample(-0.1, -0.02)));
        b.slew_goals.insert(key, -0.02);
        assert!(!accepts(&a, &b));
        a.slew_goals.insert(key, -0.01);
        assert!(!accepts(&a, &b));
        b.slew_goals.insert(key, -0.005);
        assert!(accepts(&a, &b));
        b.drvs.insert(key, -0.05);
        assert!(!accepts(&a, &b));
        a.drvs.insert(key, -0.01);
        assert!(!accepts(&a, &b));
        b.drvs.clear();
        b.setup.clear();
        assert!(!accepts(&a, &b));
    }

    #[test]
    fn primary_index_and_secondary_veto_are_independent() {
        let mut a = sample(-0.01, 0.1);
        a.corners[0].corner = "tt".into();
        a.corners.extend(sample(-0.2, 0.1).corners);
        let pin = SessionNodeKey::PortBit(0);
        a.setup.insert((1, pin), -0.2);
        a.hold.insert((1, pin), 0.1);
        let limits = ResizerLimits::default();
        assert_eq!(worst(&a), Some((1, -0.2)));
        let head = sample(-0.1, 0.08);
        assert!(su_accept(&a, &head, Some(1), &limits, true));
        let mut b = sample(-0.01, 0.1);
        b.corners[0].corner = "tt".into();
        b.corners.extend(head.corners);
        b.setup.insert((1, pin), -0.1);
        b.hold.insert((1, pin), 0.08);
        assert!(su_accept(&a, &b, None, &limits, true));
        b.slew_goals
            .insert((0, pin, LimitKind::MaxTransition), -0.01);
        assert!(!su_accept(&a, &b, None, &limits, true));
    }

    #[test]
    fn wns_and_tns_tradeoff_is_bounded() {
        let a = sample(-0.4, 0.1);
        let mut b = sample(-0.3, 0.1);
        let accepted = |b: &Checks| su_accept(&a, b, None, &ResizerLimits::default(), true);
        b.corners[0].tns_ns = -0.89;
        assert!(accepted(&b));
        b.corners[0].tns_ns = -0.91;
        assert!(!accepted(&b));
        b.corners[0].worst_setup_slack_ns = Some(-0.4);
        b.corners[0].tns_ns = -0.399;
        assert!(accepted(&b));
        b.corners[0].tns_ns = -0.39999;
        assert!(!accepted(&b));
    }

    #[test]
    fn deterministic_batch_names_disjoint_nets_decay_tabu_and_cell_budget() {
        let mut history = History::default();
        let mut nl = GateNetlist::new("batch").unwrap();
        let nets: Vec<_> = (0..20)
            .map(|i| nl.add_net(Some(&format!("n{i}")), None).unwrap())
            .collect();
        let make = |i: usize, n: usize| SetupMove {
            key: (
                Action::Clone,
                format!("gate{i:02}"),
                "Y".into(),
                "load".into(),
                "A".into(),
            ),
            gain: 1.,
            nets: vec![nets[n]],
            proposal: None,
            moves: vec![],
        };
        let proposals = || {
            (0..20)
                .rev()
                .map(|i| make(i, i))
                .chain([make(21, 0)])
                .collect()
        };
        let batch = history.pack(proposals(), 16, 20);
        assert_eq!(batch.len(), 16);
        assert_eq!(batch[0].key.1, "gate00");
        assert_eq!(batch[15].key.1, "gate15");
        let keys: Vec<_> = batch.into_iter().map(|m| m.key).collect();
        assert_eq!(history.reject(&keys), 8);
        let second = history.pack(proposals(), 8, 6);
        assert_eq!(second.len(), 6);
        assert_eq!(second[0].key.1, "gate16");
        assert_eq!(second.last().unwrap().gain, 0.6);
        assert_eq!(history.reject(&keys[1..2]), 1);
        assert!(history.pack(vec![make(1, 1)], 1, 1).is_empty());
        assert_eq!(history.pack(vec![make(2, 1), make(3, 1)], 16, 4).len(), 1);
    }
}
