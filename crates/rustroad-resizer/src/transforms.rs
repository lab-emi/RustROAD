// SPDX-License-Identifier: Apache-2.0
//! Deterministic candidate construction and multi-corner acceptance.
use crate::family::{CellKind, Families, Variant};
use crate::legalize::Legalizer;
use crate::model::{Model, pin_info};
use crate::rc::{RcTable, WireModel, distance};
use crate::session::{Checks, Estimate, Timing, TimingView};
use crate::{
    CornerMetrics, Error, LegalizationStats, Operations, ResizerLimits, Result, TransformCounts,
};
use rustc_hash::FxHashMap;
use rusteda_compute::timing::pred_source;
use rusteda_core::liberty::Library;
use rusteda_core::names;
use rusteda_core::netlist::{Conn, GateNetlist, NetId, PinDir, PinId, PortDir};
use rusteda_formats::sdc::Sdc;
use rusteda_workspace::edits::{Edit, Sink};
use rustroad_workspace::resize::Changes;
use ruststa::engine::incr::SessionNodeKey;
use ruststa::engine::limits::LimitKind;
use ruststa::engine::prop::SlackRecord;
use ruststa::engine::types::{An, NodeId};
use std::collections::{BTreeMap, BTreeSet};

const EPSILON: f64 = 1e-9;

type DrvEntry = ((usize, SessionNodeKey, LimitKind), NetId);
type DrvPolicy<'a> = (
    Vec<DrvEntry>,
    Vec<&'a Variant>,
    Option<&'a Variant>,
    Option<&'a Variant>,
    usize,
);

pub(crate) struct Problem<'a> {
    pub model: Model<'a>,
    pub netlist: GateNetlist,
    pub legal: Legalizer,
    pub rc: RcTable,
    pub rates: WireModel,
    pub families: Families,
    pub libs: Vec<(String, Vec<Library>)>,
    pub sdc: Sdc,
    pub limits: &'a ResizerLimits,
    pub operations: Operations,
    pub long_wire_dbu: u64,
    pub device: rusteda_compute::device::DeviceChoice,
}

pub(crate) struct Outcome {
    pub before: Vec<CornerMetrics>,
    pub after: Vec<CornerMetrics>,
    pub changes: Option<Changes>,
    pub transforms: TransformCounts,
    pub legalization: LegalizationStats,
    pub iterations: usize,
    pub forward_nodes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Drv,
    Setup,
    Hold,
    Skew,
    Area,
}

#[derive(Clone, Copy)]
enum Kind {
    Up,
    Down,
    Buffer,
    Clone,
    Swap,
    Skew,
    Hold,
}

struct PlaceAt {
    instance: String,
    master: String,
    anchor: [i64; 2],
}

struct Proposal {
    edit: Edit,
    place: Option<PlaceAt>,
    kind: Kind,
    target: Target,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Setup,
    Drv((usize, SessionNodeKey, LimitKind)),
    LongWire,
    Hold(SessionNodeKey),
    Skew(SessionNodeKey),
    Area,
}

pub(crate) fn optimize(problem: Problem<'_>) -> Result<Outcome> {
    let Problem {
        model,
        netlist,
        mut legal,
        mut rc,
        rates,
        families,
        libs,
        sdc,
        limits,
        operations,
        long_wire_dbu,
        device,
    } = problem;
    let default_max_fanout = libs
        .iter()
        .flat_map(|(_, corner_libs)| corner_libs.iter())
        .filter_map(|lib| lib.default_max_fanout)
        .filter(|&v| v.is_finite() && v >= 2.0)
        .fold(12.0f64, f64::min)
        .floor() as usize;
    let default_max_fanout = default_max_fanout.clamp(2, 16);
    let mut timing = Timing::new_with_device(
        netlist,
        libs,
        sdc,
        &mut rc,
        limits,
        device,
        operations.recover_area,
    )?;
    let mut checks = {
        let v = timing.view();
        Checks::new(v.keys, v.corners)?
    };
    let before = checks.corners.clone();
    let mut transforms = TransformCounts::default();
    let mut legalization = LegalizationStats::default();
    let mut changed = false;
    let mut iterations = 0;
    let mut sequence = 0;
    let mut leaf_masters = BTreeMap::new();
    let mut forward_nodes = timing.forward_nodes();
    let mut long_wire_checked = rates.zero() || !operations.repair_drv;
    let passes = [
        (Pass::Drv, operations.repair_drv),
        (Pass::Setup, operations.repair_setup),
        (Pass::Hold, operations.repair_hold),
        (Pass::Skew, operations.useful_skew),
        (Pass::Area, operations.recover_area),
    ];
    for _ in 0..limits.max_iterations {
        iterations += 1;
        let mut accepted = false;
        for (pass, enabled) in passes {
            if pass == Pass::Area && !long_wire_checked {
                long_wire_checked = true;
                let remaining_cells = limits
                    .max_new_cells
                    .saturating_sub(transforms.buffers_inserted + transforms.cloned);
                let lw_batch = {
                    let view = timing.view();
                    let plan = Planner::new(
                        view,
                        &checks,
                        &model,
                        &legal,
                        &families,
                        limits,
                        long_wire_dbu,
                        (String::new(), String::new()),
                        remaining_cells > 0,
                        default_max_fanout,
                    );
                    plan.long_wire_guard_batch(&mut sequence, remaining_cells, rates.units())
                };
                if let Some(batch) = lw_batch
                    && !batch.proposals.is_empty()
                {
                    let mut active_proposals = batch.proposals;
                    for _retry in 0..3 {
                        if active_proposals.is_empty() {
                            break;
                        }
                        let mut legal_undo = Vec::new();
                        let mut trial_placed: Vec<(String, crate::legalize::PlacementEdit, bool)> =
                            Vec::new();
                        let mut trial_kept: Vec<Proposal> =
                            Vec::with_capacity(active_proposals.len());
                        for p in active_proposals {
                            if let Some(at) = &p.place {
                                if let Some(pos) =
                                    legal.plan(&at.instance, &model.masters[&at.master], at.anchor)
                                {
                                    let moved =
                                        legal.position(&at.instance).is_some_and(|(o, _)| {
                                            [o.x, o.y] != [pos.placed.x, pos.placed.y]
                                        });
                                    let prior = legal.apply_undoable(&at.instance, pos);
                                    legal_undo.push((at.instance.clone(), prior));
                                    trial_placed.push((at.instance.clone(), pos, moved));
                                    trial_kept.push(p);
                                }
                            } else {
                                trial_kept.push(p);
                            }
                        }
                        if trial_kept.is_empty() {
                            legal.rollback_apply(legal_undo);
                            break;
                        }
                        let edit_list: Vec<Edit> =
                            trial_kept.iter().map(|p| p.edit.clone()).collect();
                        let placed_names: Vec<&str> =
                            trial_placed.iter().map(|(n, _, _)| n.as_str()).collect();
                        let estimate = Estimate {
                            model: &model,
                            legal: &legal,
                            rates: &rates,
                        };
                        match timing.try_edits(
                            &estimate,
                            &mut rc,
                            &edit_list,
                            &legal,
                            &placed_names,
                        ) {
                            Ok((mut candidate, undo)) => {
                                forward_nodes =
                                    forward_nodes.saturating_add(candidate.forward_nodes());
                                if accept_batch(
                                    &checks,
                                    &candidate.checks,
                                    Target::LongWire,
                                    limits,
                                ) {
                                    for (_, pos, moved) in &trial_placed {
                                        legalization.placements += 1;
                                        legalization.moved_existing += usize::from(*moved);
                                        legalization.total_displacement_dbu = legalization
                                            .total_displacement_dbu
                                            .saturating_add(pos.displacement);
                                        legalization.max_displacement_dbu =
                                            legalization.max_displacement_dbu.max(pos.displacement);
                                    }
                                    for p in &trial_kept {
                                        record_kind(
                                            p.kind,
                                            &mut transforms,
                                            p.place.as_ref(),
                                            &model,
                                            &mut leaf_masters,
                                        );
                                    }
                                    checks = std::mem::take(&mut candidate.checks);
                                    timing.accept(candidate);
                                    accepted = true;
                                    changed = true;
                                    break;
                                }
                                legal.rollback_apply(legal_undo);
                                // Prune proposals whose cell/net triggered a new DRV so one
                                // upstream-sensitive upsize never blocks 300+ clean guards.
                                let bad_keys: Vec<SessionNodeKey> =
                                    candidate.checks.drvs.keys().map(|k| k.1).collect();
                                let mut bad_insts: rustc_hash::FxHashSet<String> =
                                    Default::default();
                                let mut bad_nets: rustc_hash::FxHashSet<String> =
                                    Default::default();
                                {
                                    let nl = &candidate.netlist;
                                    for key in bad_keys {
                                        if let SessionNodeKey::Pin(pin) = key
                                            && let Ok(p) = nl.pin(pin)
                                        {
                                            if let Ok(inst) = nl.instance(p.inst) {
                                                bad_insts.insert(nl.resolve(inst.name).to_owned());
                                                for &ip in &inst.connected {
                                                    if let Ok(pr) = nl.pin(ip)
                                                        && let Some(Conn::Net(n)) = pr.conn
                                                    {
                                                        bad_nets.insert(nl.net_label(n));
                                                    }
                                                }
                                            }
                                            if let Some(Conn::Net(n)) = p.conn {
                                                bad_nets.insert(nl.net_label(n));
                                            }
                                        }
                                    }
                                }
                                transforms.rollbacks += 1;
                                rc.rollback(undo);
                                let before_len = trial_kept.len();
                                active_proposals = trial_kept
                                    .into_iter()
                                    .filter(|p| match &p.edit {
                                        Edit::Resize { instance, .. } => {
                                            if bad_insts.contains(instance) {
                                                return false;
                                            }
                                            // Also prune upsized sinks whose larger input pin
                                            // capacitance pushed an upstream driver into a DRV.
                                            let nl = &candidate.netlist;
                                            if let Some(id) = nl.find_instance(instance)
                                                && let Ok(inst) = nl.instance(id)
                                            {
                                                let loads_bad_net = inst.connected.iter().any(|&ip| {
                                                    nl.pin(ip).ok().is_some_and(|pr| {
                                                        matches!(
                                                            pr.conn,
                                                            Some(Conn::Net(n))
                                                                if bad_nets.contains(&nl.net_label(n))
                                                        )
                                                    })
                                                });
                                                if loads_bad_net {
                                                    return false;
                                                }
                                            }
                                            true
                                        }
                                        Edit::InsertBuffer {
                                            net,
                                            instance,
                                            net_out,
                                            ..
                                        } => {
                                            !bad_nets.contains(net)
                                                && !bad_nets.contains(net_out)
                                                && !bad_insts.contains(instance)
                                        }
                                        _ => true,
                                    })
                                    .collect();
                                if active_proposals.len() == before_len {
                                    // Non-DRV rejection (e.g. hold); keep only buffer inserts
                                    // or bisect once.
                                    let half = active_proposals.len() / 2;
                                    active_proposals.truncate(half);
                                }
                            }
                            Err(_) => {
                                legal.rollback_apply(legal_undo);
                                transforms.rollbacks += 1;
                                break;
                            }
                        }
                    }
                }
            }
            if !enabled || !has_work(pass, &checks) {
                continue;
            }
            // Fast batched closure for DRV buffer trees and non-critical area/power recovery.
            if matches!(pass, Pass::Drv | Pass::Area) {
                let remaining_cells = limits
                    .max_new_cells
                    .saturating_sub(transforms.buffers_inserted + transforms.cloned);
                let mut batches = {
                    let view = timing.view();
                    let plan = Planner::new(
                        view,
                        &checks,
                        &model,
                        &legal,
                        &families,
                        limits,
                        long_wire_dbu,
                        (String::new(), String::new()),
                        remaining_cells > 0,
                        default_max_fanout,
                    );
                    match pass {
                        Pass::Drv => plan.drv_combined_batch(&mut sequence, remaining_cells),
                        Pass::Area => plan.area_batches(),
                        _ => Vec::new(),
                    }
                };
                let mut tried_drv_fallback = pass != Pass::Drv;
                let mut batch_idx = 0usize;
                while batch_idx < batches.len() {
                    let batch = std::mem::replace(
                        &mut batches[batch_idx],
                        ProposalBatch {
                            proposals: Vec::new(),
                            target: Target::Area,
                        },
                    );
                    batch_idx += 1;
                    if batch.proposals.is_empty() {
                        continue;
                    }
                    let mut batch_undo = Vec::new();
                    let mut placed_edits: Vec<(String, crate::legalize::PlacementEdit, bool)> =
                        Vec::new();
                    let mut kept_proposals: Vec<Proposal> =
                        Vec::with_capacity(batch.proposals.len());
                    // Legalize each target group atomically with O(group) undo so we
                    // never clone the full-chip Legalizer per net.
                    let mut idx = 0;
                    while idx < batch.proposals.len() {
                        let group_target = batch.proposals[idx].target;
                        let mut end = idx + 1;
                        if matches!(group_target, Target::Drv(_)) {
                            while end < batch.proposals.len()
                                && batch.proposals[end].target == group_target
                            {
                                end += 1;
                            }
                        }
                        let group = &batch.proposals[idx..end];
                        if group.len() == 1 {
                            let p = &group[0];
                            if let Some(at) = &p.place {
                                if let Some(pos) =
                                    legal.plan(&at.instance, &model.masters[&at.master], at.anchor)
                                {
                                    let moved =
                                        legal.position(&at.instance).is_some_and(|(o, _)| {
                                            [o.x, o.y] != [pos.placed.x, pos.placed.y]
                                        });
                                    let prior = legal.apply_undoable(&at.instance, pos);
                                    batch_undo.push((at.instance.clone(), prior));
                                    placed_edits.push((at.instance.clone(), pos, moved));
                                    kept_proposals.push(Proposal {
                                        edit: p.edit.clone(),
                                        place: p.place.as_ref().map(|pl| PlaceAt {
                                            instance: pl.instance.clone(),
                                            master: pl.master.clone(),
                                            anchor: pl.anchor,
                                        }),
                                        kind: p.kind,
                                        target: p.target,
                                    });
                                } else {
                                    legalization.rejected += 1;
                                }
                            } else {
                                kept_proposals.push(Proposal {
                                    edit: p.edit.clone(),
                                    place: None,
                                    kind: p.kind,
                                    target: p.target,
                                });
                            }
                        } else {
                            let mut group_undo = Vec::with_capacity(group.len());
                            let mut trial_edits = Vec::with_capacity(group.len());
                            let mut group_ok = true;
                            for p in group {
                                if let Some(at) = &p.place {
                                    if let Some(pos) = legal.plan(
                                        &at.instance,
                                        &model.masters[&at.master],
                                        at.anchor,
                                    ) {
                                        let moved =
                                            legal.position(&at.instance).is_some_and(|(o, _)| {
                                                [o.x, o.y] != [pos.placed.x, pos.placed.y]
                                            });
                                        let prior = legal.apply_undoable(&at.instance, pos);
                                        group_undo.push((at.instance.clone(), prior));
                                        trial_edits.push((at.instance.clone(), pos, moved));
                                    } else {
                                        group_ok = false;
                                        break;
                                    }
                                }
                            }
                            if group_ok {
                                batch_undo.extend(group_undo);
                                placed_edits.extend(trial_edits);
                                for p in group {
                                    kept_proposals.push(Proposal {
                                        edit: p.edit.clone(),
                                        place: p.place.as_ref().map(|pl| PlaceAt {
                                            instance: pl.instance.clone(),
                                            master: pl.master.clone(),
                                            anchor: pl.anchor,
                                        }),
                                        kind: p.kind,
                                        target: p.target,
                                    });
                                }
                            } else {
                                legal.rollback_apply(group_undo);
                                legalization.rejected += 1;
                            }
                        }
                        idx = end;
                    }
                    if kept_proposals.is_empty() {
                        legal.rollback_apply(batch_undo);
                        transforms.rollbacks += 1;
                        continue;
                    }
                    let batch = ProposalBatch {
                        proposals: kept_proposals,
                        target: batch.target,
                    };
                    let edit_list: Vec<Edit> =
                        batch.proposals.iter().map(|p| p.edit.clone()).collect();
                    let placed_names: Vec<&str> =
                        placed_edits.iter().map(|(n, _, _)| n.as_str()).collect();
                    let estimate = Estimate {
                        model: &model,
                        legal: &legal,
                        rates: &rates,
                    };
                    let (mut candidate, undo) = match timing.try_edits(
                        &estimate,
                        &mut rc,
                        &edit_list,
                        &legal,
                        &placed_names,
                    ) {
                        Ok(result) => result,
                        Err(Error::Edit(_)) => {
                            legal.rollback_apply(batch_undo);
                            transforms.rollbacks += 1;
                            continue;
                        }
                        Err(e) => {
                            legal.rollback_apply(batch_undo);
                            return Err(e);
                        }
                    };
                    forward_nodes = forward_nodes.saturating_add(candidate.forward_nodes());
                    if !accept_batch(&checks, &candidate.checks, batch.target, limits) {
                        legal.rollback_apply(batch_undo);
                        transforms.rollbacks += 1;
                        rc.rollback(undo);
                        // For Area batches, try first half on rejection so one sensitive
                        // cell does not block all other non-critical downsizes.
                        if pass == Pass::Area && batch.proposals.len() > 1 {
                            let half = batch.proposals.len() / 2;
                            let mut sub_undo_legal = Vec::new();
                            let mut sub_placed = Vec::new();
                            let mut sub_ok = true;
                            for p in &batch.proposals[..half] {
                                if let Some(at) = &p.place {
                                    if let Some(pos) = legal.plan(
                                        &at.instance,
                                        &model.masters[&at.master],
                                        at.anchor,
                                    ) {
                                        let moved =
                                            legal.position(&at.instance).is_some_and(|(o, _)| {
                                                [o.x, o.y] != [pos.placed.x, pos.placed.y]
                                            });
                                        let prior = legal.apply_undoable(&at.instance, pos);
                                        sub_undo_legal.push((at.instance.clone(), prior));
                                        sub_placed.push((at.instance.clone(), pos, moved));
                                    } else {
                                        sub_ok = false;
                                        break;
                                    }
                                }
                            }
                            if sub_ok {
                                let sub_edits: Vec<Edit> = batch.proposals[..half]
                                    .iter()
                                    .map(|p| p.edit.clone())
                                    .collect();
                                let sub_names: Vec<&str> =
                                    sub_placed.iter().map(|(n, _, _)| n.as_str()).collect();
                                let est = Estimate {
                                    model: &model,
                                    legal: &legal,
                                    rates: &rates,
                                };
                                if let Ok((mut sub_cand, sub_undo)) =
                                    timing.try_edits(&est, &mut rc, &sub_edits, &legal, &sub_names)
                                {
                                    forward_nodes =
                                        forward_nodes.saturating_add(sub_cand.forward_nodes());
                                    if accept_batch(&checks, &sub_cand.checks, batch.target, limits)
                                    {
                                        for (_, pos, moved) in &sub_placed {
                                            legalization.placements += 1;
                                            legalization.moved_existing += usize::from(*moved);
                                            legalization.total_displacement_dbu = legalization
                                                .total_displacement_dbu
                                                .saturating_add(pos.displacement);
                                            legalization.max_displacement_dbu = legalization
                                                .max_displacement_dbu
                                                .max(pos.displacement);
                                        }
                                        for p in &batch.proposals[..half] {
                                            record_kind(
                                                p.kind,
                                                &mut transforms,
                                                p.place.as_ref(),
                                                &model,
                                                &mut leaf_masters,
                                            );
                                        }
                                        checks = std::mem::take(&mut sub_cand.checks);
                                        timing.accept(sub_cand);
                                        accepted = true;
                                        changed = true;
                                        break;
                                    }
                                    transforms.rollbacks += 1;
                                    rc.rollback(sub_undo);
                                }
                            }
                            legal.rollback_apply(sub_undo_legal);
                        }
                        if !tried_drv_fallback && batch_idx >= batches.len() {
                            tried_drv_fallback = true;
                            let view = timing.view();
                            let plan = Planner::new(
                                view,
                                &checks,
                                &model,
                                &legal,
                                &families,
                                limits,
                                long_wire_dbu,
                                (String::new(), String::new()),
                                remaining_cells > 0,
                                default_max_fanout,
                            );
                            batches
                                .extend(plan.drv_fallback_batches(&mut sequence, remaining_cells));
                        }
                        continue;
                    }
                    for (_, pos, moved) in &placed_edits {
                        legalization.placements += 1;
                        legalization.moved_existing += usize::from(*moved);
                        legalization.total_displacement_dbu = legalization
                            .total_displacement_dbu
                            .saturating_add(pos.displacement);
                        legalization.max_displacement_dbu =
                            legalization.max_displacement_dbu.max(pos.displacement);
                    }
                    for p in &batch.proposals {
                        record_kind(
                            p.kind,
                            &mut transforms,
                            p.place.as_ref(),
                            &model,
                            &mut leaf_masters,
                        );
                    }
                    checks = std::mem::take(&mut candidate.checks);
                    timing.accept(candidate);
                    accepted = true;
                    changed = true;
                    break;
                }
                if accepted {
                    continue;
                }
            }
            let view = timing.view();
            let generated = model.names(view.nl, &mut sequence);
            let budget = transforms.buffers_inserted + transforms.cloned < limits.max_new_cells;
            let plan = Planner::new(
                view,
                &checks,
                &model,
                &legal,
                &families,
                limits,
                long_wire_dbu,
                generated,
                budget,
                default_max_fanout,
            );
            let mut consecutive_fail = 0usize;
            for proposal in plan
                .proposals(pass)
                .into_iter()
                .take(limits.max_candidates_per_pass)
            {
                if consecutive_fail >= 16 {
                    break;
                }
                let allowed = proposal.place.as_ref().and_then(|p| {
                    legal
                        .plan(&p.instance, &model.masters[&p.master], p.anchor)
                        .map(|pos| (p.instance.as_str(), pos))
                });
                if proposal.place.is_some() && allowed.is_none() {
                    legalization.rejected += 1;
                    transforms.rollbacks += 1;
                    consecutive_fail += 1;
                    continue;
                }
                let estimate = Estimate {
                    model: &model,
                    legal: &legal,
                    rates: &rates,
                };
                let (mut candidate, undo) =
                    match timing.try_edit(&estimate, &mut rc, &proposal.edit, allowed) {
                        Ok(result) => result,
                        Err(Error::Edit(_)) => {
                            transforms.rollbacks += 1;
                            consecutive_fail += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                forward_nodes = forward_nodes.saturating_add(candidate.forward_nodes());
                if !accept(&checks, &candidate.checks, proposal.target, limits) {
                    transforms.rollbacks += 1;
                    rc.rollback(undo);
                    consecutive_fail += 1;
                    continue;
                }
                if let Some((name, placement)) = allowed {
                    legalization.placements += 1;
                    legalization.moved_existing +=
                        usize::from(legal.position(name).is_some_and(|(p, _)| {
                            [p.x, p.y] != [placement.placed.x, placement.placed.y]
                        }));
                    legalization.total_displacement_dbu = legalization
                        .total_displacement_dbu
                        .saturating_add(placement.displacement);
                    legalization.max_displacement_dbu = legalization
                        .max_displacement_dbu
                        .max(placement.displacement);
                    legal.apply(name, placement);
                }
                match proposal.kind {
                    Kind::Up => transforms.upsized += 1,
                    Kind::Down => transforms.downsized += 1,
                    Kind::Clone => transforms.cloned += 1,
                    Kind::Buffer => transforms.buffers_inserted += 1,
                    Kind::Swap => transforms.pins_swapped += 1,
                    Kind::Skew => {
                        transforms.skew_adjusted += 1;
                        let p = proposal.place.unwrap();
                        if model.clock_leaves.contains(&p.instance) {
                            leaf_masters.insert(names::unescape(&p.instance), p.master);
                        }
                    }
                    Kind::Hold => {
                        transforms.hold_buffers += 1;
                        transforms.buffers_inserted += 1;
                    }
                }
                checks = std::mem::take(&mut candidate.checks);
                timing.accept(candidate);
                accepted = true;
                changed = true;
                break;
            }
        }
        if !accepted {
            break;
        }
    }
    if legalization.placements != 0 {
        legalization.mean_displacement_dbu =
            legalization.total_displacement_dbu as f64 / legalization.placements as f64;
    }
    let changes = changed
        .then(|| model.finish(timing.view().nl, &legal, leaf_masters))
        .transpose()?;
    Ok(Outcome {
        before,
        after: checks.corners,
        changes,
        transforms,
        legalization,
        iterations,
        forward_nodes,
    })
}

fn has_work(pass: Pass, checks: &Checks) -> bool {
    match pass {
        Pass::Drv => !checks.drvs.is_empty(),
        Pass::Setup | Pass::Skew => checks.corners.iter().any(|c| c.setup_violations > 0),
        Pass::Hold => checks.corners.iter().any(|c| c.hold_violations > 0),
        Pass::Area => {
            checks.drvs.is_empty() && checks.corners.iter().all(|c| c.hold_violations == 0)
        }
    }
}

fn drv_severity(drvs: &FxHashMap<(usize, SessionNodeKey, LimitKind), f64>) -> (f64, f64) {
    let mut sum = 0.0f64;
    let mut worst = 0.0f64;
    for &v in drvs.values() {
        let mag = (-v).max(0.0);
        sum += mag;
        worst = worst.max(mag);
    }
    (sum, worst)
}

fn record_kind(
    kind: Kind,
    transforms: &mut TransformCounts,
    place: Option<&PlaceAt>,
    model: &Model<'_>,
    leaf_masters: &mut BTreeMap<String, String>,
) {
    match kind {
        Kind::Up => transforms.upsized += 1,
        Kind::Down => transforms.downsized += 1,
        Kind::Clone => transforms.cloned += 1,
        Kind::Buffer => transforms.buffers_inserted += 1,
        Kind::Swap => transforms.pins_swapped += 1,
        Kind::Skew => {
            transforms.skew_adjusted += 1;
            if let Some(p) = place
                && model.clock_leaves.contains(&p.instance)
            {
                leaf_masters.insert(names::unescape(&p.instance), p.master.clone());
            }
        }
        Kind::Hold => {
            transforms.hold_buffers += 1;
            transforms.buffers_inserted += 1;
        }
    }
}

struct ProposalBatch {
    proposals: Vec<Proposal>,
    target: Target,
}

fn accept_batch(before: &Checks, after: &Checks, target: Target, limits: &ResizerLimits) -> bool {
    if before.setup.keys().any(|k| !after.setup.contains_key(k))
        || before.hold.keys().any(|k| !after.hold.contains_key(k))
    {
        return false;
    }
    if after.hold.iter().any(|(key, &slack)| {
        let old = before.hold.get(key).copied().unwrap_or(0.0);
        slack < 0.0 && (old >= 0.0 || slack + EPSILON < old)
    }) {
        return false;
    }
    for (a, b) in before.corners.iter().zip(&after.corners) {
        let (w0, w1) = (a.wns_ns.unwrap_or(0.0), b.wns_ns.unwrap_or(0.0));
        if w1 + EPSILON < w0 || b.tns_ns + EPSILON < a.tns_ns {
            return false;
        }
        if matches!(target, Target::Area) {
            let before_slk = a.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY);
            let after_slk = b.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY);
            let floor = before_slk.min(limits.area_margin_ns);
            if after_slk + EPSILON < floor {
                return false;
            }
        }
    }
    match target {
        Target::Drv(_) => {
            let (sum0, worst0) = drv_severity(&before.drvs);
            let (sum1, worst1) = drv_severity(&after.drvs);
            after.drvs.is_empty()
                || (after.drvs.len() < before.drvs.len() && sum1 <= sum0 + EPSILON)
                || (sum1 + EPSILON < sum0 && worst1 <= worst0 + EPSILON)
        }
        Target::Area | Target::LongWire => after.drvs.is_empty(),
        _ => accept(before, after, target, limits),
    }
}

fn accept(before: &Checks, after: &Checks, target: Target, limits: &ResizerLimits) -> bool {
    // All candidates may remove rules/violations through a legitimate rewrite.
    // For non-DRV targets, no new DRV key may appear; for DRV buffer splits on
    // very-high-fanout nets, a temporary intermediate buffer DRV is allowed only
    // when total DRV severity strictly shrinks and worst DRV does not worsen.
    let new_drv_key = after.drvs.keys().any(|k| !before.drvs.contains_key(k));
    if (!matches!(target, Target::Drv(_)) && new_drv_key)
        || before.setup.keys().any(|k| !after.setup.contains_key(k))
        || before.hold.keys().any(|k| !after.hold.contains_key(k))
    {
        return false;
    }
    if after.hold.iter().any(|(key, &slack)| {
        let old = before.hold.get(key).copied().unwrap_or(0.0);
        slack < 0.0 && (old >= 0.0 || slack + EPSILON < old)
    }) {
        return false;
    }
    let mut improves_setup = false;
    for (a, b) in before.corners.iter().zip(&after.corners) {
        let (w0, w1) = (a.wns_ns.unwrap_or(0.0), b.wns_ns.unwrap_or(0.0));
        if w1 + EPSILON < w0 || b.tns_ns + EPSILON < a.tns_ns {
            return false;
        }
        improves_setup |= w1 > w0 + EPSILON || b.tns_ns > a.tns_ns + EPSILON;
        if matches!(target, Target::Area) {
            let before_slk = a.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY);
            let after_slk = b.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY);
            let floor = before_slk.min(limits.area_margin_ns);
            if after_slk + EPSILON < floor {
                return false;
            }
        }
    }
    match target {
        Target::Setup => improves_setup,
        Target::Drv(key) => {
            if new_drv_key {
                let (sum0, worst0) = drv_severity(&before.drvs);
                let (sum1, worst1) = drv_severity(&after.drvs);
                sum1 + EPSILON < sum0 && worst1 + EPSILON < worst0
            } else {
                after.drvs.len() < before.drvs.len()
                    || after.drvs.get(&key).copied().unwrap_or(0.0) > before.drvs[&key] + EPSILON
            }
        }
        Target::Hold(target) => after.hold.iter().any(|(key, &slack)| {
            key.1 == target
                && before
                    .hold
                    .get(key)
                    .is_some_and(|&old| old < 0.0 && slack > old + EPSILON)
        }),
        Target::Skew(target) => {
            improves_setup
                && after.hold.iter().all(|(key, &slack)| {
                    let old = before.hold.get(key).copied().unwrap_or(f64::INFINITY);
                    slack > limits.hold_margin_ns || key.1 != target && slack + EPSILON >= old
                })
                && after.setup.iter().all(|(key, &slack)| {
                    before
                        .setup
                        .get(key)
                        .is_none_or(|old| (slack - old).abs() <= limits.max_skew_delta_ns)
                })
        }
        Target::Area | Target::LongWire => after.drvs.is_empty(),
    }
}

struct Planner<'a> {
    view: TimingView<'a>,
    checks: &'a Checks,
    model: &'a Model<'a>,
    legal: &'a Legalizer,
    families: &'a Families,
    limits: &'a ResizerLimits,
    long_wire_dbu: u64,
    generated: (String, String),
    allow_new_cell: bool,
    default_max_fanout: usize,
    nodes: FxHashMap<SessionNodeKey, NodeId>,
    port_nets: BTreeMap<u32, NetId>,
    clocks: BTreeSet<NetId>,
}

#[derive(Clone, Copy)]
struct PlacedSink {
    pin: PinId,
    at: [i64; 2],
}

impl<'a> Planner<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        view: TimingView<'a>,
        checks: &'a Checks,
        model: &'a Model<'a>,
        legal: &'a Legalizer,
        families: &'a Families,
        limits: &'a ResizerLimits,
        long_wire_dbu: u64,
        generated: (String, String),
        allow_new_cell: bool,
        default_max_fanout: usize,
    ) -> Self {
        let nodes = view
            .keys
            .iter()
            .enumerate()
            .map(|(i, &key)| (key, NodeId(i as u32)))
            .collect();
        let port_nets = model
            .ports
            .iter()
            .flat_map(|(&n, ps)| ps.iter().map(move |p| (p.bit, n)))
            .collect();
        let mut this = Self {
            view,
            checks,
            model,
            legal,
            families,
            limits,
            long_wire_dbu,
            generated,
            allow_new_cell,
            default_max_fanout,
            nodes,
            port_nets,
            clocks: BTreeSet::new(),
        };
        for (i, &key) in this.view.keys.iter().enumerate() {
            if this.view.corners.iter().any(|c| {
                let n = NodeId(i as u32);
                !c.clock_model.node_clocks(n).is_empty()
                    || !c.clock_model.logic_network_clocks(n).is_empty()
            }) && let Some(n) = this.net_of(key)
            {
                this.clocks.insert(n);
            }
        }
        this
    }

    fn proposals(&self, pass: Pass) -> Vec<Proposal> {
        match pass {
            Pass::Drv => self.drv(),
            Pass::Setup => self.setup(),
            Pass::Hold => self.hold(),
            Pass::Skew => self.skew(),
            Pass::Area => self.area(),
        }
    }

    fn net_of(&self, key: SessionNodeKey) -> Option<NetId> {
        match key {
            SessionNodeKey::Pin(p) => match self.view.nl.pin(p).ok()?.conn? {
                Conn::Net(n) => Some(n),
                Conn::Const(_) => None,
            },
            SessionNodeKey::PortBit(p) => self.port_nets.get(&p).copied(),
        }
    }

    fn driver(&self, n: NetId) -> Option<PinId> {
        let mut drivers = self
            .view
            .nl
            .net(n)
            .ok()?
            .pins
            .iter()
            .copied()
            .filter(|&p| pin_info(self.view.nl, p).direction.drives());
        let driver = drivers.next()?;
        (drivers.next().is_none() && pin_info(self.view.nl, driver).direction == PinDir::Output)
            .then_some(driver)
    }

    fn location(&self, key: SessionNodeKey) -> Option<[i64; 2]> {
        match key {
            SessionNodeKey::Pin(p) => self.model.pin_location(self.view.nl, p, self.legal, None),
            SessionNodeKey::PortBit(b) => {
                self.model
                    .ports
                    .get(&self.net_of(key)?)?
                    .iter()
                    .find(|p| p.bit == b)?
                    .at
            }
        }
    }

    fn driver_location(&self, net: NetId) -> Option<[i64; 2]> {
        self.driver(net)
            .and_then(|p| self.location(SessionNodeKey::Pin(p)))
            .or_else(|| {
                self.model
                    .ports
                    .get(&net)?
                    .iter()
                    .find(|p| p.direction == PortDir::Input)?
                    .at
            })
    }

    fn editable(&self, instance: &str) -> bool {
        !self.legal.is_fixed(instance) && !self.model.protected_cells.contains(instance)
    }

    fn data_net(&self, net: NetId) -> bool {
        !self.clocks.contains(&net) && !self.model.protected_nets.contains(&net)
    }

    fn sinks(&self, net: NetId) -> Vec<PlacedSink> {
        self.view
            .nl
            .net(net)
            .into_iter()
            .flat_map(|n| &n.pins)
            .filter_map(|&p| {
                let info = pin_info(self.view.nl, p);
                if info.direction == PinDir::Input
                    && self.model.can_rewire(p)
                    && !self.model.protected_cells.contains(info.instance)
                {
                    self.location(SessionNodeKey::Pin(p))
                        .map(|at| PlacedSink { pin: p, at })
                } else {
                    None
                }
            })
            .collect()
    }

    fn sink_pins(&self, sinks: &[PlacedSink]) -> Vec<Sink> {
        let mut ordered: Vec<_> = sinks
            .iter()
            .map(|s| {
                let info = pin_info(self.view.nl, s.pin);
                (info.instance, info.pin)
            })
            .collect();
        ordered.sort_unstable();
        ordered
            .into_iter()
            .map(|(i, p)| Sink::Pin {
                instance: i.to_owned(),
                pin: p.to_owned(),
            })
            .collect()
    }

    fn resize(
        &self,
        instance: &str,
        variant: &Variant,
        kind: Kind,
        target: Target,
    ) -> Option<Proposal> {
        let (p, _) = self.legal.position(instance)?;
        Some(Proposal {
            edit: Edit::Resize {
                instance: instance.to_owned(),
                cell: variant.name.clone(),
            },
            place: Some(PlaceAt {
                instance: instance.to_owned(),
                master: variant.name.clone(),
                anchor: [p.x, p.y],
            }),
            kind,
            target,
        })
    }

    fn upsizes(&self, pin: PinId, target: Target) -> Vec<Proposal> {
        let info = pin_info(self.view.nl, pin);
        let Some((family, rank)) = self
            .families
            .family(info.cell)
            .filter(|_| self.editable(info.instance))
        else {
            return Vec::new();
        };
        family.variants[rank + 1..]
            .iter()
            .filter_map(|v| self.resize(info.instance, v, Kind::Up, target))
            .collect()
    }

    fn named_buffer(
        &self,
        net: NetId,
        sinks: Vec<Sink>,
        anchor: [i64; 2],
        variant: &Variant,
        target: Target,
    ) -> Proposal {
        let (instance, wire) = &self.generated;
        Proposal {
            edit: Edit::InsertBuffer {
                net: self.view.nl.net_label(net),
                cell: variant.name.clone(),
                instance: instance.clone(),
                net_out: wire.clone(),
                sinks,
            },
            place: Some(PlaceAt {
                instance: instance.clone(),
                master: variant.name.clone(),
                anchor,
            }),
            kind: if matches!(target, Target::Hold(_)) {
                Kind::Hold
            } else {
                Kind::Buffer
            },
            target,
        }
    }

    fn buffer_variants(&self, target: Target, wanted_delay: f64) -> Vec<&Variant> {
        let mut variants: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some())
            .collect();
        variants.sort_by(|a, b| {
            let score = |v: &Variant| match target {
                Target::Hold(_) => (v.delay_ns.unwrap() - wanted_delay).abs(),
                Target::Drv(_) => -v.drive.unwrap_or(v.area),
                _ => v.delay_ns.unwrap(),
            };
            score(a)
                .total_cmp(&score(b))
                .then(a.area.total_cmp(&b.area))
                .then(a.name.cmp(&b.name))
        });
        if matches!(target, Target::Drv(_)) && variants.len() > 2 {
            // Give the weakest input capacitance a chance when the split
            // would otherwise overload the upstream driver.
            let k = variants
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.area.total_cmp(&b.area))
                .unwrap()
                .0;
            let smallest = variants.remove(k);
            variants.insert(1, smallest);
        }
        variants.truncate(8);
        variants
    }

    fn buffers(&self, net: NetId, group: &[PlacedSink], target: Target, out: &mut Vec<Proposal>) {
        if group.is_empty() || !self.allow_new_cell {
            return;
        }
        let center = center(group);
        let at = self
            .driver_location(net)
            .map_or(center, |driver| midpoint(driver, center));
        let sinks = self.sink_pins(group);
        for variant in self.buffer_variants(target, 0.0) {
            out.push(self.named_buffer(
                net,
                sinks.clone(),
                cell_origin(at, &self.model.masters[&variant.name]),
                variant,
                target,
            ));
        }
    }

    fn fresh_name_pair(
        &self,
        existing_nets: &mut rustc_hash::FxHashSet<String>,
        sequence: &mut usize,
    ) -> (String, String) {
        loop {
            let inst = format!("rr_resize_{}", *sequence);
            let wire = format!("rr_resize_net_{}", *sequence);
            *sequence += 1;
            if !self.model.reserved_names.contains(&inst)
                && self.view.nl.find_instance(&inst).is_none()
                && self.view.nl.find_port(&wire).is_none()
                && !existing_nets.contains(&wire)
            {
                existing_nets.insert(wire.clone());
                return (inst, wire);
            }
        }
    }

    fn buffer_input_pin(&self, master_name: &str) -> Option<&str> {
        self.model
            .masters
            .get(master_name)?
            .pins
            .iter()
            .find_map(|p| {
                (!p.use_.is_supply()
                    && p.direction == Some(rustroad_core::connectivity::Direction::Input))
                .then_some(p.name.as_str())
            })
    }

    /// Build a spatial balanced multi-level buffer tree for a high-fanout/high-cap
    /// net in a single atomic batch of `Edit::InsertBuffer` operations.
    #[allow(clippy::too_many_arguments)]
    fn build_buffer_tree(
        &self,
        net: NetId,
        sinks: &[PlacedSink],
        variant: &Variant,
        root_variant: Option<&Variant>,
        max_fanout: usize,
        target: Target,
        existing_nets: &mut rustc_hash::FxHashSet<String>,
        sequence: &mut usize,
        budget: &mut usize,
    ) -> Vec<Proposal> {
        let Some(in_pin) = self.buffer_input_pin(&variant.name) else {
            return Vec::new();
        };
        let in_pin = in_pin.to_owned();
        let net_name = self.view.nl.net_label(net);
        let master = &self.model.masters[&variant.name];
        let driver_at = self.driver_location(net);

        // Current frontier items waiting to be driven by `net`: (Sink, [x, y]).
        let mut frontier: Vec<(Sink, [i64; 2])> = sinks
            .iter()
            .map(|s| {
                let info = pin_info(self.view.nl, s.pin);
                (
                    Sink::Pin {
                        instance: info.instance.to_owned(),
                        pin: info.pin.to_owned(),
                    },
                    s.at,
                )
            })
            .collect();
        let mut proposals = Vec::new();
        while frontier.len() > max_fanout && *budget > 0 {
            // Minimal partial split: whenever `frontier.len() <= max_fanout * max_fanout`,
            // `k = ceil((S - F) / (F - 1))` buffers is the exact minimum needed. Partition
            // ALL sinks spatially into `k + 1` compact clusters (avoiding hollow rings around
            // the driver!), keep the cluster closest to the driver directly on the driver
            // (trimmed to `keep_direct = F - k`), and buffer the remaining `k` compact clusters.
            if max_fanout >= 2 && frontier.len() <= max_fanout.saturating_mul(max_fanout) {
                let k = (frontier.len() - max_fanout).div_ceil(max_fanout - 1);
                if k > *budget {
                    break;
                }
                let keep_direct = max_fanout - k;
                let ref_pt = driver_at.unwrap_or_else(|| {
                    let mut xs: Vec<i64> = frontier.iter().map(|(_, at)| at[0]).collect();
                    let mut ys: Vec<i64> = frontier.iter().map(|(_, at)| at[1]).collect();
                    [
                        *xs.select_nth_unstable(frontier.len() / 2).1,
                        *ys.select_nth_unstable(frontier.len() / 2).1,
                    ]
                });
                let (mut direct_sinks, mut clusters) = if keep_direct == 0 {
                    (Vec::new(), spatial_partition_k(&frontier, k, max_fanout))
                } else {
                    let mut all_clusters = spatial_partition_k(&frontier, k + 1, max_fanout);
                    let direct_idx = all_clusters
                        .iter()
                        .enumerate()
                        .min_by_key(|&(idx, c)| {
                            let mut xs: Vec<i64> = c.iter().map(|(_, at)| at[0]).collect();
                            let mut ys: Vec<i64> = c.iter().map(|(_, at)| at[1]).collect();
                            let cx = *xs.select_nth_unstable(c.len() / 2).1;
                            let cy = *ys.select_nth_unstable(c.len() / 2).1;
                            (distance(ref_pt, [cx, cy]), c.len(), idx)
                        })
                        .map_or(0, |(idx, _)| idx);
                    let mut direct = all_clusters.remove(direct_idx);
                    if direct.len() > keep_direct {
                        direct.sort_by(|a, b| {
                            distance(ref_pt, a.1)
                                .cmp(&distance(ref_pt, b.1))
                                .then_with(|| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)))
                        });
                        let overflow: Vec<_> = direct.drain(keep_direct..).collect();
                        let centroids: Vec<[i64; 2]> = all_clusters
                            .iter()
                            .map(|c| {
                                let mut xs: Vec<i64> = c.iter().map(|(_, at)| at[0]).collect();
                                let mut ys: Vec<i64> = c.iter().map(|(_, at)| at[1]).collect();
                                [
                                    *xs.select_nth_unstable(c.len() / 2).1,
                                    *ys.select_nth_unstable(c.len() / 2).1,
                                ]
                            })
                            .collect();
                        for item in overflow {
                            if let Some((best_c, _)) = all_clusters
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| c.len() < max_fanout)
                                .min_by_key(|&(ci, c)| {
                                    (distance(item.1, centroids[ci]), c.len(), ci)
                                })
                            {
                                all_clusters[best_c].push(item);
                            } else {
                                direct.push(item);
                            }
                        }
                    }
                    (direct, all_clusters)
                };
                clusters.retain(|c| !c.is_empty());
                if clusters.len() > *budget {
                    break;
                }
                for cluster in clusters {
                    let place_pos = cluster_buffer_pos(&cluster, driver_at);
                    let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                    *budget -= 1;
                    let mut sink_list: Vec<Sink> = cluster.into_iter().map(|(s, _)| s).collect();
                    sink_list.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: net_name.clone(),
                            cell: variant.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: sink_list,
                        },
                        place: Some(PlaceAt {
                            instance: inst.clone(),
                            master: variant.name.clone(),
                            anchor: cell_origin(place_pos, master),
                        }),
                        kind: Kind::Buffer,
                        target,
                    });
                    direct_sinks.push((
                        Sink::Pin {
                            instance: inst,
                            pin: in_pin.clone(),
                        },
                        place_pos,
                    ));
                }
                frontier = direct_sinks;
                break;
            }
            let k = frontier.len().div_ceil(max_fanout);
            let clusters = spatial_partition_k(&frontier, k, max_fanout);
            if clusters.len() > *budget {
                break;
            }
            let mut next_frontier = Vec::with_capacity(clusters.len());
            for cluster in clusters {
                let place_pos = cluster_buffer_pos(&cluster, driver_at);
                let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                *budget -= 1;
                let mut sink_list: Vec<Sink> = cluster.into_iter().map(|(s, _)| s).collect();
                sink_list.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
                proposals.push(Proposal {
                    edit: Edit::InsertBuffer {
                        net: net_name.clone(),
                        cell: variant.name.clone(),
                        instance: inst.clone(),
                        net_out: wire,
                        sinks: sink_list,
                    },
                    place: Some(PlaceAt {
                        instance: inst.clone(),
                        master: variant.name.clone(),
                        anchor: cell_origin(place_pos, master),
                    }),
                    kind: Kind::Buffer,
                    target,
                });
                next_frontier.push((
                    Sink::Pin {
                        instance: inst,
                        pin: in_pin.clone(),
                    },
                    place_pos,
                ));
            }
            frontier = next_frontier;
        }
        // Protect weak or primary-input roots on wide multi-branch trees:
        // - If a cell driver can simply be upsized to >= 0.6 pF drive, upsize it in place
        //   (0 extra cells, 0 extra trunk wire!).
        // - Otherwise (primary input port like reset_n, or weak un-upsizable driver on a
        //   trunk >= long_wire_dbu), insert one strong root buffer right next to the source:
        //   this gives 4x capacitance headroom AND protects primary-input ports against
        //   long metal antenna ratios by isolating the port to a short local stub.
        if !proposals.is_empty()
            && let Some(d_pos) = driver_at
            && frontier.len() >= 2
        {
            let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
            for &(_, at) in &frontier {
                lx = lx.min(at[0]);
                ux = ux.max(at[0]);
                ly = ly.min(at[1]);
                uy = uy.max(at[1]);
            }
            let hpwl_dbu = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly));
            if hpwl_dbu >= self.long_wire_dbu {
                let mut root_handled = false;
                if let Some(driver) = self.driver(net) {
                    let info = pin_info(self.view.nl, driver);
                    if let Some((family, rank)) = self.families.family(info.cell)
                        && (family.variants[rank].max_cap.is_some_and(|c| c >= 0.6)
                            || (self.editable(info.instance)
                                && family.variants[rank + 1..]
                                    .iter()
                                    .any(|v| v.max_cap.is_some_and(|c| c >= 0.6))))
                    {
                        // Existing cell already has >= 0.6 pF drive or can be upsized
                        // in place by `long_wire_guard_batch` (0 extra cells/wire).
                        root_handled = true;
                    }
                }
                if !root_handled
                    && *budget > 0
                    && let Some(rv) = root_variant
                {
                    let r_master = &self.model.masters[&rv.name];
                    let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                    *budget -= 1;
                    // For primary-input ports at the die perimeter (outside core rows),
                    // clamp the port coordinate onto the frontier's core bounding box so
                    // legalization always lands inside a valid row close to the port.
                    let root_anchor = if self.driver(net).is_some() {
                        d_pos
                    } else {
                        let core = self.legal.core_area();
                        [
                            d_pos[0].clamp(core.lx, core.ux),
                            d_pos[1].clamp(core.ly, core.uy),
                        ]
                    };
                    let mut sink_list: Vec<Sink> = frontier.into_iter().map(|(s, _)| s).collect();
                    sink_list.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: net_name,
                            cell: rv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: sink_list,
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: rv.name.clone(),
                            anchor: cell_origin(root_anchor, r_master),
                        }),
                        kind: Kind::Buffer,
                        target,
                    });
                }
            }
        }
        proposals
    }

    /// Protect cell drivers on high-load pre-route nets against 3D coupled
    /// post-route capacitance/slew DRVs using a coupled wire + pin load
    /// estimate: upsize cells in place when a stronger variant exists (zero
    /// extra cells/wire), or place one strong buffer right next to an already
    /// max-size driver so the weak gate only sees a local stub.
    fn long_wire_guard_batch(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
        dbu_per_um: f64,
    ) -> Option<ProposalBatch> {
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let all_buffers: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some())
            .collect();
        let nom_cap = all_buffers
            .iter()
            .filter_map(|v| v.max_cap)
            .filter(|&c| c.is_finite() && c > 0.0)
            .fold(f64::INFINITY, f64::min);
        let nom_cap = if nom_cap.is_finite() { nom_cap } else { 0.3 };
        let buf_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 1.8))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or_else(|| {
                all_buffers
                    .iter()
                    .copied()
                    .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            });
        let strong_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 3.5))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or(buf_variant);
        let per_sink_cap = 0.008 * (nom_cap / 0.3).clamp(0.35, 1.0);
        let tree_fanout = if self.default_max_fanout >= 6 {
            self.default_max_fanout - 1
        } else {
            self.default_max_fanout
        };
        let mut budget = max_new_cells;
        let mut proposals = Vec::new();
        let mut upsized_insts: rustc_hash::FxHashSet<String> = Default::default();
        let mut nets: Vec<(String, NetId)> = self
            .view
            .nl
            .nets()
            .filter(|&(net, _)| self.data_net(net))
            .map(|(net, _)| (self.view.nl.net_label(net), net))
            .collect();
        nets.sort_unstable();
        let inv_dbu = if dbu_per_um > 0.0 {
            1.0 / dbu_per_um
        } else {
            1e-3
        };
        for (_, net) in nets {
            let sinks = self.sinks(net);
            if sinks.is_empty() {
                continue;
            }
            let Some(driver) = self.driver(net) else {
                // Primary input ports carry no output diffusion diode and cannot be
                // upsized; buffer long primary-input wires right beside the die edge
                // so the port-to-buffer stub stays tiny (< 200 antenna ratio) and the
                // buffer's output diffusion protects the long downstream route.
                if self.allow_new_cell
                    && budget > 0
                    && let Some(d_pos) = self.driver_location(net)
                    && let Some(bv) = buf_variant
                {
                    let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
                    for s in &sinks {
                        lx = lx.min(s.at[0]);
                        ux = ux.max(s.at[0]);
                        ly = ly.min(s.at[1]);
                        uy = uy.max(s.at[1]);
                    }
                    let span_um = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly)) as f64 * inv_dbu;
                    if span_um >= 145.0 {
                        if sinks.len() > tree_fanout {
                            let tree = self.build_buffer_tree(
                                net,
                                &sinks,
                                bv,
                                strong_variant,
                                tree_fanout,
                                Target::LongWire,
                                &mut existing_nets,
                                sequence,
                                &mut budget,
                            );
                            proposals.extend(tree);
                        } else {
                            let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                            budget -= 1;
                            // Clamp perimeter port onto core area so legalization lands right
                            // inside the nearest row beside the die edge (short port stub).
                            let core = self.legal.core_area();
                            let anchor_pt = [
                                d_pos[0].clamp(core.lx, core.ux),
                                d_pos[1].clamp(core.ly, core.uy),
                            ];
                            proposals.push(Proposal {
                                edit: Edit::InsertBuffer {
                                    net: self.view.nl.net_label(net),
                                    cell: bv.name.clone(),
                                    instance: inst.clone(),
                                    net_out: wire,
                                    sinks: self.sink_pins(&sinks),
                                },
                                place: Some(PlaceAt {
                                    instance: inst,
                                    master: bv.name.clone(),
                                    anchor: cell_origin(anchor_pt, &self.model.masters[&bv.name]),
                                }),
                                kind: Kind::Buffer,
                                target: Target::LongWire,
                            });
                        }
                    }
                }
                continue;
            };
            let info = pin_info(self.view.nl, driver);
            if upsized_insts.contains(info.instance) {
                continue;
            }
            let family_info = self
                .editable(info.instance)
                .then(|| self.families.family(info.cell))
                .flatten();
            let Some(d_pos) = self.location(SessionNodeKey::Pin(driver)) else {
                continue;
            };
            let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
            for s in &sinks {
                lx = lx.min(s.at[0]);
                ux = ux.max(s.at[0]);
                ly = ly.min(s.at[1]);
                uy = uy.max(s.at[1]);
            }
            let span_um = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly)) as f64 * inv_dbu;
            // Split wide fanout-saturated nets (>= 250 um at max_fanout) onto one
            // compact buffer so post-route antenna diode insertion never pushes
            // fanout above the library default_max_fanout limit. For weak
            // flat-cap drivers (cur_cap <= 0.35 pF), offload all but the 2
            // closest sinks (capped by default_max_fanout - 1 for the buffer)
            // so the original weak gate's remaining span stays well below max_cap.
            let cur_cap = family_info
                .and_then(|(f, r)| f.variants[r].max_cap)
                .unwrap_or(nom_cap);
            if self.allow_new_cell
                && budget > 0
                && self.default_max_fanout >= 4
                && sinks.len() >= self.default_max_fanout
                && span_um >= 250.0
                && let Some(bv) = buf_variant
            {
                let mut ordered = sinks.clone();
                ordered.sort_by(|a, b| {
                    distance(d_pos, b.at)
                        .cmp(&distance(d_pos, a.at))
                        .then_with(|| a.at.cmp(&b.at))
                });
                let max_buf_sinks = self.default_max_fanout.saturating_sub(1).max(2);
                let split_n = if cur_cap <= 0.35 && bv.max_cap.is_some_and(|c| c > cur_cap * 1.1) {
                    ordered.len().saturating_sub(2).clamp(2, max_buf_sinks)
                } else {
                    (ordered.len() / 2).clamp(2, max_buf_sinks)
                };
                let far = &ordered[..split_n];
                let place_pos = midpoint(d_pos, center(far));
                let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                proposals.push(Proposal {
                    edit: Edit::InsertBuffer {
                        net: self.view.nl.net_label(net),
                        cell: bv.name.clone(),
                        instance: inst.clone(),
                        net_out: wire,
                        sinks: self.sink_pins(far),
                    },
                    place: Some(PlaceAt {
                        instance: inst,
                        master: bv.name.clone(),
                        anchor: cell_origin(place_pos, &self.model.masters[&bv.name]),
                    }),
                    kind: Kind::Buffer,
                    target: Target::LongWire,
                });
                continue;
            }
            // Short low-fanout wires have negligible post-route coupling overhead
            // relative to pre-route STA, which already verified exact Liberty cap/slew.
            let flat_cap_lib = cur_cap >= 0.20;
            if (flat_cap_lib && span_um < 50.0 && sinks.len() < 4)
                || (!flat_cap_lib && span_um < 65.0 && sinks.len() < 4)
            {
                continue;
            }
            // Estimate real 3D coupled routed capacitance. Flat-max_cap libraries
            // (cur_cap >= 0.20 pF, e.g. IHP SG13G2) saturate slew well before their
            // nominal max_cap, while drive-proportional libraries (cur_cap < 0.20 pF,
            // e.g. SKY130) already enforce tight per-drive Liberty max_cap/slew and
            // only need guarding for genuine long-wire coupling (~0.42 fF/um).
            let wire_pf_per_um = if flat_cap_lib { 0.00070 } else { 0.00050 };
            let est_cap_pf = span_um * wire_pf_per_um + sinks.len() as f64 * per_sink_cap;
            let input_count = self
                .view
                .nl
                .find_instance(info.instance)
                .and_then(|id| self.view.nl.instance(id).ok())
                .map_or(1, |inst| {
                    inst.connected
                        .iter()
                        .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Input)
                        .count()
                });
            let safe_fraction = if input_count >= 3 && cur_cap >= 0.20 {
                if cur_cap <= 0.35 && sinks.len() >= 2 && span_um >= 130.0 {
                    0.26
                } else {
                    0.32
                }
            } else if sinks.len() >= 5 {
                0.50
            } else {
                0.62
            };
            if est_cap_pf <= safe_fraction * cur_cap {
                continue;
            }
            let needed_cap = est_cap_pf / safe_fraction;
            let buf_cap = buf_variant.and_then(|v| v.max_cap).unwrap_or(nom_cap * 2.0);
            if let Some((family, rank)) = family_info
                && let Some(up_v) = family.variants[rank + 1..]
                    .iter()
                    .find(|v| v.max_cap.is_some_and(|c| c >= needed_cap))
                && let Some(prop) = self.resize(info.instance, up_v, Kind::Up, Target::LongWire)
            {
                upsized_insts.insert(info.instance.to_owned());
                proposals.push(prop);
            } else if self.allow_new_cell
                && budget > 0
                // Choose buffer drive based on actual buffer load capacity (0.62 * buf_cap),
                // NOT the weak 3-input gate's `needed_cap`, so compact 2x buffers are used
                // instead of wide 4x+ buffers whose dense internal Metal1 OBS causes congestion.
                && let Some(bv) = if est_cap_pf > 0.62 * buf_cap {
                    strong_variant
                } else {
                    buf_variant
                }
            {
                if bv.max_cap.unwrap_or(nom_cap * 2.0) > cur_cap * 1.1 || input_count >= 3 {
                    let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                    budget -= 1;
                    let c_pos = center(&sinks);
                    let place_pos = [
                        d_pos[0] + (c_pos[0] - d_pos[0]) / 4,
                        d_pos[1] + (c_pos[1] - d_pos[1]) / 4,
                    ];
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: self.view.nl.net_label(net),
                            cell: bv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: self.sink_pins(&sinks),
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: bv.name.clone(),
                            anchor: cell_origin(place_pos, &self.model.masters[&bv.name]),
                        }),
                        kind: Kind::Buffer,
                        target: Target::LongWire,
                    });
                } else if sinks.len() >= 2 && est_cap_pf > 0.72 * cur_cap {
                    // Driver is already at/above buffer cap: split the farthest half
                    // of sinks onto a buffer to cut both driver and buffer load in half.
                    let mut ordered = sinks.clone();
                    ordered.sort_by(|a, b| {
                        distance(d_pos, b.at)
                            .cmp(&distance(d_pos, a.at))
                            .then_with(|| a.at.cmp(&b.at))
                    });
                    let split_n = (ordered.len() / 2).max(1);
                    let far = &ordered[..split_n];
                    let place_pos = midpoint(d_pos, center(far));
                    let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                    budget -= 1;
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: self.view.nl.net_label(net),
                            cell: bv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: self.sink_pins(far),
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: bv.name.clone(),
                            anchor: cell_origin(place_pos, &self.model.masters[&bv.name]),
                        }),
                        kind: Kind::Buffer,
                        target: Target::LongWire,
                    });
                }
            }
        }
        (!proposals.is_empty()).then_some(ProposalBatch {
            proposals,
            target: Target::LongWire,
        })
    }

    fn drv_entries_and_policy(&self) -> Option<DrvPolicy<'_>> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        if list.is_empty() {
            return None;
        }
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let first_key = *list[0].0;
        let first_target = Target::Drv(first_key);
        let variants = self.buffer_variants(first_target, 0.0);
        let all_buffers: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some())
            .collect();
        // Prefer the smallest-area buffer with >= ~2x nominal drive (e.g.
        // sg13g2_buf_2 on IHP, sky130_fd_sc_hd__buf_2 on SKY130) for fanout
        // trees, avoiding weak 1x and giant 8x/16x cells.
        let nom_cap = all_buffers
            .iter()
            .filter_map(|v| v.max_cap)
            .filter(|&c| c.is_finite() && c > 0.0)
            .fold(f64::INFINITY, f64::min);
        let nom_cap = if nom_cap.is_finite() { nom_cap } else { 0.3 };
        let tree_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 1.8))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or_else(|| variants.get(variants.len() / 2).copied())
            .or_else(|| variants.first().copied());
        let root_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 3.5))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or(tree_variant);
        let raw_fanout = tree_variant
            .and_then(|v| v.max_fanout)
            .filter(|&f| f.is_finite() && f >= 2.0)
            .map_or(self.default_max_fanout, |f| {
                (f.floor() as usize).min(self.default_max_fanout)
            })
            .clamp(2, 16);
        // Reserve 1 fanout slot on buffer-tree nets when max_fanout >= 6 so
        // post-route antenna diode insertion never pushes fanout past the limit.
        let tree_fanout = if raw_fanout >= 6 {
            raw_fanout - 1
        } else {
            raw_fanout
        };
        let mut net_cache: FxHashMap<NetId, (bool, bool)> = Default::default();
        let mut seen_primary: rustc_hash::FxHashSet<NetId> = Default::default();
        let mut seen_slew: rustc_hash::FxHashSet<NetId> = Default::default();
        let mut primary_entries: Vec<((usize, SessionNodeKey, LimitKind), NetId)> = Vec::new();
        let mut slew_entries: Vec<((usize, SessionNodeKey, LimitKind), NetId)> = Vec::new();
        for &(&key, _) in &list {
            let Some(net) = self.net_of(key.1) else {
                continue;
            };
            if seen_primary.contains(&net) {
                continue;
            }
            let (is_data, high_fanout) = *net_cache.entry(net).or_insert_with(|| {
                if !self.data_net(net) {
                    (false, false)
                } else {
                    (true, self.sinks(net).len() > tree_fanout)
                }
            });
            if !is_data {
                continue;
            }
            let is_primary =
                matches!(key.2, LimitKind::MaxFanout | LimitKind::MaxCapacitance) || high_fanout;
            if is_primary {
                seen_primary.insert(net);
                primary_entries.push((key, net));
            } else if primary_entries.is_empty() && seen_slew.insert(net) {
                slew_entries.push((key, net));
            }
        }
        let net_entries = if !primary_entries.is_empty() {
            primary_entries
        } else {
            slew_entries
        };
        if net_entries.is_empty() {
            return None;
        }
        Some((
            net_entries,
            variants,
            tree_variant,
            root_variant,
            tree_fanout,
        ))
    }

    fn drv_combined_batch(&self, sequence: &mut usize, max_new_cells: usize) -> Vec<ProposalBatch> {
        let Some((net_entries, _variants, tree_variant, root_variant, tree_fanout)) =
            self.drv_entries_and_policy()
        else {
            return Vec::new();
        };
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let mut batches = Vec::new();
        // 1. Try one combined batch fixing all disjoint violating nets simultaneously.
        let mut combined = Vec::new();
        let mut budget = max_new_cells;
        let first_target = Target::Drv(net_entries[0].0);
        let mut upsized_insts: rustc_hash::FxHashSet<String> = Default::default();
        for &(key, net) in &net_entries {
            let target = Target::Drv(key);
            let sinks = self.sinks(net);
            if sinks.len() > tree_fanout
                && let Some(variant) = tree_variant
                && self.allow_new_cell
            {
                let tree = self.build_buffer_tree(
                    net,
                    &sinks,
                    variant,
                    root_variant,
                    tree_fanout,
                    target,
                    &mut existing_nets,
                    sequence,
                    &mut budget,
                );
                if !tree.is_empty() {
                    combined.extend(tree);
                    continue;
                }
            }
            if let Some(driver) = self.driver(net) {
                let inst_name = pin_info(self.view.nl, driver).instance;
                if !upsized_insts.contains(inst_name) {
                    let ups = self.upsizes(driver, target);
                    if let Some(up) = ups.get(ups.len() / 2).or_else(|| ups.first()) {
                        upsized_insts.insert(inst_name.to_owned());
                        combined.push(Proposal {
                            edit: up.edit.clone(),
                            place: up.place.as_ref().map(|p| PlaceAt {
                                instance: p.instance.clone(),
                                master: p.master.clone(),
                                anchor: p.anchor,
                            }),
                            kind: up.kind,
                            target: up.target,
                        });
                        continue;
                    }
                }
            }
            // Buffer a low-fanout primary-port or already-max-size cap/slew net only
            // when upsizing was not available.
            if !sinks.is_empty()
                && budget > 0
                && self.allow_new_cell
                && let Some(variant) = tree_variant
            {
                let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                let c_pos = center(&sinks);
                let place_pos = self
                    .driver_location(net)
                    .map_or(c_pos, |d| midpoint(d, c_pos));
                combined.push(Proposal {
                    edit: Edit::InsertBuffer {
                        net: self.view.nl.net_label(net),
                        cell: variant.name.clone(),
                        instance: inst.clone(),
                        net_out: wire,
                        sinks: self.sink_pins(&sinks),
                    },
                    place: Some(PlaceAt {
                        instance: inst,
                        master: variant.name.clone(),
                        anchor: cell_origin(place_pos, &self.model.masters[&variant.name]),
                    }),
                    kind: Kind::Buffer,
                    target,
                });
            }
        }
        if !combined.is_empty() {
            batches.push(ProposalBatch {
                proposals: combined,
                target: first_target,
            });
        }
        batches
    }

    fn drv_fallback_batches(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
    ) -> Vec<ProposalBatch> {
        let Some((net_entries, variants, tree_variant, root_variant, tree_fanout)) =
            self.drv_entries_and_policy()
        else {
            return Vec::new();
        };
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let mut batches = Vec::new();
        // 2. Fallback: per-net spatial buffer trees for each high-fanout violating net.
        for &(key, net) in net_entries.iter().take(8) {
            let target = Target::Drv(key);
            let sinks = self.sinks(net);
            if sinks.len() > tree_fanout && self.allow_new_cell {
                for variant in [tree_variant, variants.first().copied()]
                    .into_iter()
                    .flatten()
                    .take(2)
                {
                    let mut per_net_budget = max_new_cells;
                    let tree = self.build_buffer_tree(
                        net,
                        &sinks,
                        variant,
                        root_variant,
                        tree_fanout,
                        target,
                        &mut existing_nets,
                        sequence,
                        &mut per_net_budget,
                    );
                    if !tree.is_empty() {
                        batches.push(ProposalBatch {
                            proposals: tree,
                            target,
                        });
                    }
                }
            }
        }
        batches
    }

    fn area_batches(&self) -> Vec<ProposalBatch> {
        let mut candidates: Vec<(f64, f64, String, Proposal)> = Vec::new();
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
            if !is_noncritical {
                continue;
            }
            let best = family.variants[..rank]
                .iter()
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
                candidates.push((area_gain, leak_gain, name.to_owned(), prop));
            }
        }
        candidates.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.total_cmp(&a.1))
                .then(a.2.cmp(&b.2))
        });
        if candidates.is_empty() {
            return Vec::new();
        }
        let batch_size = 256.min(candidates.len());
        let proposals: Vec<Proposal> = candidates
            .into_iter()
            .take(batch_size)
            .map(|(_, _, _, p)| p)
            .collect();
        vec![ProposalBatch {
            proposals,
            target: Target::Area,
        }]
    }

    fn drv(&self) -> Vec<Proposal> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (&key, _) in list {
            let Some(net) = self
                .net_of(key.1)
                .filter(|&n| self.data_net(n) && seen.insert(n))
            else {
                continue;
            };
            let target = Target::Drv(key);
            if let Some(driver) = self.driver(net) {
                out.extend(self.upsizes(driver, target));
            }
            if self.allow_new_cell {
                let mut sinks = self.sinks(net);
                spatial_sort(&mut sinks);
                if sinks.len() <= 1 {
                    self.buffers(net, &sinks, target, &mut out);
                } else {
                    let [far, near] = spatial_halves(&sinks, self.driver_location(net));
                    self.buffers(net, far, target, &mut out);
                    self.buffers(net, near, target, &mut out);
                    for half in [far, near] {
                        if half.len() > 1 {
                            self.buffers(net, &half[..half.len() / 2], target, &mut out);
                        }
                    }
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }

    fn ranked(&self, hold: bool) -> Vec<(usize, SessionNodeKey, f64)> {
        let list = if hold {
            &self.checks.hold
        } else {
            &self.checks.setup
        };
        let mut list: Vec<_> = list
            .iter()
            .filter(|(_, s)| **s < 0.0)
            .map(|(&(c, key), &slack)| (c, key, slack))
            .collect();
        list.sort_by(|a, b| {
            a.2.total_cmp(&b.2)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.0.cmp(&b.0))
        });
        list.truncate(self.limits.max_critical_paths);
        list
    }

    fn timing_path(&self, corner: usize, record: &SlackRecord) -> Vec<NodeId> {
        let c = &self.view.corners[corner];
        let mut node = record.endpoint;
        let mut tr = record.data_tr.index();
        let mut path = vec![node];
        while path.len() < self.limits.max_path_depth {
            let pred =
                c.node_values
                    .predecessor(node.index(), record.tag.index(), tr, An::Late.index());
            let Some((src, src_tr)) = pred_source(pred) else {
                break;
            };
            node = NodeId(src);
            tr = src_tr;
            path.push(node);
        }
        path
    }

    fn setup(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut drivers = BTreeSet::new();
        let mut swapped = BTreeSet::new();
        for (corner, key, _) in self.ranked(false) {
            let c = &self.view.corners[corner];
            let Some(rec) = c.endpoint(self.nodes[&key]).and_then(|r| r.setup.as_ref()) else {
                continue;
            };
            let path = self.timing_path(corner, rec);
            for (i, &node) in path.iter().enumerate() {
                let SessionNodeKey::Pin(pin) = self.view.keys[node.index()] else {
                    continue;
                };
                let info = pin_info(self.view.nl, pin);
                let Some(net) = self
                    .net_of(SessionNodeKey::Pin(pin))
                    .filter(|&n| self.data_net(n))
                else {
                    continue;
                };
                if info.direction == PinDir::Output && drivers.insert(pin) {
                    out.extend(self.upsizes(pin, Target::Setup));
                    let prev = i.checked_sub(1).map(|k| self.view.keys[path[k].index()]);
                    self.setup_split(pin, net, prev, &mut out);
                } else if info.direction == PinDir::Input && swapped.insert(pin) {
                    self.swap(pin, &mut out);
                }
                if out.len() >= self.limits.max_candidates_per_pass {
                    return out;
                }
            }
        }
        out
    }

    fn swap(&self, pin: PinId, out: &mut Vec<Proposal>) {
        let info = pin_info(self.view.nl, pin);
        let Some((family, _)) = self
            .families
            .family(info.cell)
            .filter(|_| self.editable(info.instance))
        else {
            return;
        };
        let Some(group) = family
            .symmetric_inputs
            .iter()
            .find(|g| g.iter().any(|p| p == info.pin))
        else {
            return;
        };
        let id = self.view.nl.pin(pin).unwrap().inst;
        for other in group.iter().filter(|p| p.as_str() != info.pin) {
            let Ok(pb) = self.view.nl.find_pin(id, other.as_str()) else {
                continue;
            };
            let n = self.net_of(SessionNodeKey::Pin(pb));
            if n.is_none_or(|n| !self.data_net(n)) || n == self.net_of(SessionNodeKey::Pin(pin)) {
                continue;
            }
            out.push(Proposal {
                edit: Edit::SwapPins {
                    instance: info.instance.to_owned(),
                    pin_a: info.pin.to_owned(),
                    pin_b: other.clone(),
                },
                place: None,
                kind: Kind::Swap,
                target: Target::Setup,
            });
        }
    }

    fn setup_split(
        &self,
        driver: PinId,
        net: NetId,
        path_sink: Option<SessionNodeKey>,
        out: &mut Vec<Proposal>,
    ) {
        if !self.allow_new_cell {
            return;
        }
        let mut sinks = self.sinks(net);
        spatial_sort(&mut sinks);
        let Some(at) = self.driver_location(net) else {
            return;
        };
        if sinks.len() >= 4
            && distance(sinks[0].at, sinks[sinks.len() - 1].at) >= self.long_wire_dbu / 4
        {
            let info = pin_info(self.view.nl, driver);
            if self.editable(info.instance)
                && self
                    .families
                    .family(info.cell)
                    .is_some_and(|(f, _)| !f.sequential && f.outputs == 1)
                && self
                    .view
                    .nl
                    .find_instance(info.instance)
                    .and_then(|id| self.view.nl.instance(id).ok())
                    .is_some_and(|inst| {
                        inst.connected.iter().all(|&pin| {
                            self.net_of(SessionNodeKey::Pin(pin))
                                .is_none_or(|net| self.data_net(net))
                        })
                    })
            {
                let [split, _] = spatial_halves(&sinks, Some(at));
                self.clone_group(info.instance, info.cell, split, out);
                if let Some(SessionNodeKey::Pin(critical)) = path_sink
                    && let Some(critical) = sinks.iter().find(|s| s.pin == critical)
                {
                    self.clone_group(
                        info.instance,
                        info.cell,
                        std::slice::from_ref(critical),
                        out,
                    );
                }
            }
        }
        let best_sink = match path_sink {
            Some(SessionNodeKey::Pin(pin)) => sinks.iter().find(|s| s.pin == pin),
            _ => sinks.iter().max_by_key(|s| (distance(at, s.at), s.pin)),
        };
        if let Some(s) = best_sink
            && distance(at, s.at) >= self.long_wire_dbu
        {
            self.buffers(net, std::slice::from_ref(s), Target::Setup, out);
            if sinks.len() > 2 {
                let [group, _] = spatial_halves(&sinks, Some(at));
                self.buffers(net, group, Target::Setup, out);
            }
        }
    }

    fn clone_group(
        &self,
        instance: &str,
        master: &str,
        group: &[PlacedSink],
        out: &mut Vec<Proposal>,
    ) {
        let (clone, net) = &self.generated;
        out.push(Proposal {
            edit: Edit::Clone {
                instance: instance.to_owned(),
                new_instance: clone.clone(),
                new_net: net.clone(),
                sinks: self.sink_pins(group),
            },
            place: Some(PlaceAt {
                instance: clone.clone(),
                master: master.to_owned(),
                anchor: cell_origin(center(group), &self.model.masters[master]),
            }),
            kind: Kind::Clone,
            target: Target::Setup,
        });
    }

    fn hold(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        if !self.allow_new_cell {
            return out;
        }
        for (_, key, slack) in self.ranked(true) {
            if !seen.insert(key_order(key)) {
                continue;
            }
            let Some(n) = self.net_of(key).filter(|&n| self.data_net(n)) else {
                continue;
            };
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
            for variant in self.buffer_variants(target, -slack + self.limits.hold_margin_ns) {
                out.push(self.named_buffer(
                    n,
                    vec![sink.clone()],
                    cell_origin(at, &self.model.masters[&variant.name]),
                    variant,
                    target,
                ));
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }

    fn area(&self) -> Vec<Proposal> {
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

    fn skew(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let sequential_clock_pins: BTreeSet<_> = self
            .view
            .graph
            .launches()
            .iter()
            .map(|launch| launch.clock_pin)
            .chain(self.view.graph.checks().iter().map(|check| check.clock_pin))
            .collect();
        for (corner, key, _) in self.ranked(false) {
            let c = &self.view.corners[corner];
            let Some(record) = c.endpoint(self.nodes[&key]).and_then(|r| r.setup.as_ref()) else {
                continue;
            };
            if !self.checks.hold.iter().any(|(k, _)| k.1 == key)
                || self
                    .checks
                    .hold
                    .iter()
                    .any(|(k, &s)| k.1 == key && s <= self.limits.hold_margin_ns)
                || !c.clock_model.is_propagated(record.capture_clock)
            {
                continue;
            }
            let capture = record.clock_pin;
            let path = self.timing_path(corner, record);
            let launch = path.last().and_then(|&node| {
                self.view
                    .graph
                    .launches()
                    .iter()
                    .find(|a| a.out_pin == node)
                    .map(|a| a.clock_pin)
            });
            for n in [capture, launch].into_iter().flatten() {
                let Some(net) = self.net_of(self.view.keys[n.index()]) else {
                    continue;
                };
                let Some(driver) = self.driver(net) else {
                    continue;
                };
                let info = pin_info(self.view.nl, driver);
                let linked_leaf = self.model.clock_leaves.contains(info.instance);
                let external_leaf = self.editable(info.instance)
                    && !self.model.ports.contains_key(&net)
                    && self.view.nl.net(net).is_ok_and(|n| {
                        n.pins.iter().all(|&pin| {
                            pin == driver
                                || self
                                    .nodes
                                    .get(&SessionNodeKey::Pin(pin))
                                    .is_some_and(|node| sequential_clock_pins.contains(node))
                        })
                    });
                if (!linked_leaf && !external_leaf) || !seen.insert((key_order(key), driver)) {
                    continue;
                }
                let Some((family, rank)) = self.families.family(info.cell) else {
                    continue;
                };
                if !matches!(family.kind, CellKind::Buffer | CellKind::Delay) {
                    continue;
                }
                let target = Target::Skew(key);
                for step in 1..family.variants.len() {
                    for k in [rank.checked_sub(step), Some(rank + step)]
                        .into_iter()
                        .flatten()
                    {
                        if let Some(variant) = family.variants.get(k) {
                            out.extend(self.resize(info.instance, variant, Kind::Skew, target));
                        }
                    }
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}

fn center(sinks: &[PlacedSink]) -> [i64; 2] {
    [0, 1].map(|axis| {
        let mut values: Vec<_> = sinks.iter().map(|s| s.at[axis]).collect();
        let middle = values.len() / 2;
        *values.select_nth_unstable(middle).1
    })
}

/// Steiner-friendly buffer position for a sink cluster: midpoint between the
/// driver's projection onto the cluster bounding box (minimum trunk wire with
/// zero extra cluster HPWL) and the cluster median (spreads nearby buffers).
fn cluster_buffer_pos(cluster: &[(Sink, [i64; 2])], driver_at: Option<[i64; 2]>) -> [i64; 2] {
    let mut xs: Vec<i64> = cluster.iter().map(|(_, at)| at[0]).collect();
    let mut ys: Vec<i64> = cluster.iter().map(|(_, at)| at[1]).collect();
    let (mut lx, mut ux, mut ly, mut uy) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
    for &(_, at) in cluster {
        lx = lx.min(at[0]);
        ux = ux.max(at[0]);
        ly = ly.min(at[1]);
        uy = uy.max(at[1]);
    }
    let mid_x = *xs.select_nth_unstable(cluster.len() / 2).1;
    let mid_y = *ys.select_nth_unstable(cluster.len() / 2).1;
    let med = [mid_x, mid_y];
    match driver_at {
        Some(d) => {
            let clamped = [d[0].clamp(lx, ux), d[1].clamp(ly, uy)];
            midpoint(clamped, med)
        }
        None => med,
    }
}

/// Balanced `k`-way KD-tree spatial partition into exactly `k` clusters,
/// each of size at most `max_chunk` (eliminates power-of-2 cluster inflation).
fn spatial_partition_k(
    items: &[(Sink, [i64; 2])],
    k: usize,
    max_chunk: usize,
) -> Vec<Vec<(Sink, [i64; 2])>> {
    if k <= 1 || items.len() <= max_chunk {
        return vec![items.to_vec()];
    }
    let mut work = items.to_vec();
    let spans = [0, 1].map(|axis| {
        let (lo, hi) = work
            .iter()
            .map(|(_, at)| at[axis])
            .fold((i64::MAX, i64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        hi.abs_diff(lo)
    });
    let axis = usize::from(spans[1] > spans[0]);
    work.sort_by(|a, b| {
        a.1[axis]
            .cmp(&b.1[axis])
            .then(a.1[1 - axis].cmp(&b.1[1 - axis]))
            .then_with(|| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)))
    });
    let left_k = k / 2;
    let right_k = k - left_k;
    let lo_mid = work
        .len()
        .saturating_sub(right_k.saturating_mul(max_chunk))
        .max(1);
    let hi_mid = left_k.saturating_mul(max_chunk).min(work.len() - 1);
    let mid = ((work.len() * left_k) / k).clamp(lo_mid, hi_mid);
    let right = work.split_off(mid);
    let mut out = spatial_partition_k(&work, left_k, max_chunk);
    out.extend(spatial_partition_k(&right, right_k, max_chunk));
    out
}

fn spatial_sort(sinks: &mut [PlacedSink]) {
    if sinks.is_empty() {
        return;
    }
    let spans = [0, 1].map(|axis| {
        let (lo, hi) = sinks
            .iter()
            .map(|s| s.at[axis])
            .fold((i64::MAX, i64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        hi.abs_diff(lo)
    });
    let axis = usize::from(spans[1] > spans[0]);
    sinks.sort_unstable_by_key(|s| (s.at[axis], s.at[1 - axis], s.pin));
}

fn spatial_halves(sinks: &[PlacedSink], driver: Option<[i64; 2]>) -> [&[PlacedSink]; 2] {
    let (a, b) = sinks.split_at(sinks.len() / 2);
    if driver.is_some_and(|driver| distance(driver, center(a)) > distance(driver, center(b))) {
        [a, b]
    } else {
        [b, a]
    }
}

fn midpoint(a: [i64; 2], b: [i64; 2]) -> [i64; 2] {
    [a[0].midpoint(b[0]), a[1].midpoint(b[1])]
}

fn cell_origin(mid: [i64; 2], master: &rustroad_core::connectivity::Master) -> [i64; 2] {
    [
        mid[0].saturating_sub(master.size[0] / 2),
        mid[1].saturating_sub(master.size[1] / 2),
    ]
}

fn key_order(k: SessionNodeKey) -> (u32, Option<PinId>) {
    match k {
        SessionNodeKey::PortBit(b) => (b, None),
        SessionNodeKey::Pin(p) => (u32::MAX, Some(p)),
    }
}
