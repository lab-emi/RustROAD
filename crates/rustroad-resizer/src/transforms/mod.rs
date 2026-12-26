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
use rusteda_formats::sdc::{CmdKind, Obj, Sdc};
use rusteda_workspace::edits::{Edit, Sink};
use rustroad_workspace::resize::Changes;
use ruststa::engine::incr::SessionNodeKey;
use ruststa::engine::limits::LimitKind;
use ruststa::engine::prop::SlackRecord;
use ruststa::engine::types::{An, NodeId};
use std::collections::{BTreeMap, BTreeSet};

mod area;
mod depth;
mod drv;
mod hold;
mod power;
mod setup;
mod steiner;

const EPSILON: f64 = 1e-9;
const CRITICAL_WINDOW_NS: f64 = 0.3;

pub(crate) struct Problem<'a> {
    pub model: Model<'a>,
    pub access: &'a crate::legalize::SnapshotAccess<'a>,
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
    pub timing: Timing,
    pub rates: WireModel,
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
    LongWire,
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

#[derive(Clone)]
struct PlaceAt {
    instance: String,
    master: String,
    anchor: [i64; 2],
}

#[derive(Clone)]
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

fn repair_passes(operations: Operations) -> [(Pass, bool); 9] {
    [
        (Pass::Drv, operations.repair_drv),
        (Pass::LongWire, operations.repair_drv),
        (Pass::Drv, operations.repair_drv),
        (Pass::Setup, operations.repair_setup),
        (Pass::Drv, operations.repair_drv && operations.repair_setup),
        (Pass::Hold, operations.repair_hold),
        (Pass::Drv, operations.repair_drv && operations.repair_hold),
        (Pass::Skew, operations.useful_skew),
        (Pass::Area, operations.recover_area),
    ]
}

pub(crate) fn optimize(problem: Problem<'_>) -> Result<Outcome> {
    let Problem {
        model,
        access,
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
        .chain(sdc.cmds.iter().filter_map(|cmd| match &cmd.kind {
            CmdKind::SetMaxFanout {
                value,
                objects: Obj::CurrentDesign,
            } => Some(*value),
            _ => None,
        }))
        .filter(|&v| v.is_finite() && v > 0.0)
        .fold(16.0f64, f64::min)
        .floor() as usize;
    // Respect tighter design-wide SDC limits as well as Liberty. A
    // one-sink limit cannot be repaired by branching and stays a STA check.
    let default_max_fanout = default_max_fanout.clamp(1, 16);
    let mut timing = Timing::new_with_device(
        netlist,
        libs,
        sdc,
        &mut rc,
        limits,
        device,
        operations.recover_area || operations.repair_drv || operations.repair_setup,
    )?;
    let mut checks = {
        let v = timing.view();
        Checks::new(v.keys, v.corners, limits.slew_derate)?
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
    // A long-wire sweep covers every net. Resolve any remaining hard
    // and derated transition demand to a fixed point before setup. Neither
    // setup nor hold can re-enter the preventive wire pass.
    let mut setup_pending = operations.repair_setup;
    // A dense row may have no legal site within one local wire length.
    // Allow a second one for preventive edits while keeping the configured
    // displacement, pin-access and electrical checks in force.
    let preventive_detour = if drv::packed_tree(&model, default_max_fanout) {
        long_wire_dbu.saturating_mul(2)
    } else {
        long_wire_dbu
    };
    let mut cleanup = true;
    let passes = repair_passes(operations);
    let followup = [
        (Pass::Setup, true),
        (Pass::Drv, operations.repair_drv),
        (Pass::Hold, operations.repair_hold),
        (Pass::Drv, operations.repair_drv && operations.repair_hold),
    ];
    for (index, (pass, enabled)) in passes.into_iter().chain(followup).enumerate() {
        if index == passes.len()
            && !(operations.recover_area
                && operations.repair_setup
                && area::revisit_setup(&checks, limits, transforms.setup.accepted))
        {
            break;
        }
        if !enabled || (pass == Pass::Drv && !cleanup) {
            continue;
        }
        // Post-setup area recovery spends only surplus slack. Keep
        // marginal paths and their electrical guard cells intact.
        if pass == Pass::Area
            && operations.repair_setup
            && (transforms.setup.accepted > limits.max_iterations
                || checks
                    .corners
                    .iter()
                    .any(|c| c.worst_setup_slack_ns.is_none_or(|s| s <= 0.)))
        {
            continue;
        }
        if pass == Pass::Setup {
            setup_pending = false;
            let followup_limits;
            let limits = if index < passes.len() {
                limits
            } else {
                followup_limits = ResizerLimits {
                    max_iterations: limits.max_iterations.div_ceil(4),
                    setup_margin_ns: limits.setup_margin_ns * 0.5,
                    ..limits.clone()
                };
                &followup_limits
            };
            let prior = (transforms.setup.accepted, transforms.setup.forward_nodes);
            cleanup = setup::repair(
                &mut timing,
                &mut checks,
                &mut legal,
                &mut rc,
                &model,
                &families,
                &rates,
                access,
                limits,
                operations.repair_hold,
                long_wire_dbu,
                default_max_fanout,
                &mut sequence,
                &mut transforms,
                &mut legalization,
            )?;
            changed |= cleanup;
            forward_nodes = forward_nodes.saturating_add(transforms.setup.forward_nodes - prior.1);
            iterations += transforms.setup.accepted - prior.0;
            continue;
        }
        // The first DRV sweep splits fanout. The preventive sweep then
        // sizes every coupled wire before iterating remaining demand.
        let mut attempts = hold::Attempts::default();
        let guarded = pass == Pass::Area
            && operations.repair_setup
            && checks.corners.iter().any(|c| {
                c.worst_setup_slack_ns
                    .is_some_and(|s| s < 2. * limits.setup_margin_ns)
            });
        let mut blocked_area = BTreeMap::new();
        let mut area_reserve = area::Reserve::default();
        let mut chains = (pass == Pass::Hold).then(|| {
            setup::chains::Chains::new(timing.view().nl, &model, &families, limits.max_depth)
        });
        let once = pass == Pass::LongWire || (pass == Pass::Drv && !long_wire_checked);
        if pass == Pass::LongWire {
            if long_wire_checked {
                continue;
            }
            long_wire_checked = true;
        }
        if pass == Pass::Hold {
            cleanup = false;
        }
        for _ in 0..if once { 1 } else { limits.max_iterations } {
            let mut accepted = false;
            // Input drivers and block boundary loads can have no explicit
            // STA limit row. Give them one electrical planning pass as well.
            if !(pass == Pass::Drv && once) && !has_work(pass, &checks, limits.hold_margin_ns) {
                break;
            }
            // Stage independent repairs in one legalizer and timing transaction.
            if matches!(pass, Pass::Drv | Pass::LongWire | Pass::Hold | Pass::Area) {
                let remaining_cells = limits
                    .max_new_cells
                    .saturating_sub(transforms.buffers_inserted + transforms.cloned);
                let mut wire_upgrades = Vec::new();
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
                        rates.stage_cap_per_dbu(),
                    );
                    match pass {
                        Pass::Drv => plan.drv_combined_batch(
                            &mut sequence,
                            remaining_cells,
                            long_wire_checked && !rates.zero(),
                        ),
                        Pass::LongWire => plan
                            .long_wire_guard_batch(
                                &mut sequence,
                                remaining_cells,
                                rates.units(),
                                &mut wire_upgrades,
                            )
                            .into_iter()
                            .collect(),
                        Pass::Hold => plan
                            .hold_batch(
                                &mut sequence,
                                remaining_cells,
                                &attempts,
                                chains.as_ref().unwrap(),
                                access,
                                &mut legalization,
                            )?
                            .into_iter()
                            .collect(),
                        Pass::Area => {
                            area_reserve = area::Reserve::new(&plan);
                            plan.area_batches(&blocked_area, guarded)
                        }
                        _ => Vec::new(),
                    }
                };
                let mut tried_drv_fallback = pass != Pass::Drv;
                let mut batch_idx = 0usize;
                let mut batch_accepted = false;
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
                    let hold_targets: Vec<_> = if pass == Pass::Hold {
                        batch
                            .proposals
                            .chunk_by(|a, b| a.target == b.target)
                            .map(|p| p[0].target)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let BatchPlacement {
                        undo: batch_undo,
                        placed: placed_edits,
                        kept,
                    } = place_with_driver_fallbacks(
                        batch.proposals,
                        std::mem::take(&mut wire_upgrades),
                        |edits| {
                            legalize_batch(
                                &mut legal,
                                &model.masters,
                                edits,
                                &mut legalization,
                                access,
                                &families,
                                (pass == Pass::Drv && checks.drvs.is_empty())
                                    .then_some(preventive_detour),
                            )
                        },
                    )?;
                    for target in hold_targets {
                        if !kept.iter().any(|p| p.target == target) {
                            attempts.reject(target);
                        }
                    }
                    if kept.is_empty() {
                        continue;
                    }
                    let batch = ProposalBatch {
                        target: if pass == Pass::Hold {
                            kept[0].target
                        } else {
                            batch.target
                        },
                        proposals: kept,
                    };
                    let repairs_slew = batch.proposals.iter().any(|p| p.target.is_slew());
                    let edit_list: Vec<Edit> =
                        batch.proposals.iter().map(|p| p.edit.clone()).collect();
                    let estimate = Estimate {
                        model: &model,
                        legal: &legal,
                        rates: &rates,
                    };
                    let mut depth_ok = true;
                    let mut retry = None;
                    let screen = hold::primary(batch.target, &checks);
                    let next = timing.try_batch(
                        &estimate,
                        &mut rc,
                        &edit_list,
                        None,
                        &mut checks,
                        |nl| {
                            depth_ok = match &mut chains {
                                Some(c) => c.trial(
                                    nl,
                                    &model,
                                    &families,
                                    &edit_list,
                                    &[],
                                    limits.max_depth,
                                ),
                                None => depth::allowed(nl, &model, &families, limits.max_depth),
                            };
                            depth_ok
                        },
                        screen,
                        |nl, before, trial, only| {
                            if let Some(ok) = hold::screen(
                                before,
                                &trial,
                                only,
                                batch.target,
                                &batch.proposals,
                                limits.hold_margin_ns,
                            ) {
                                if !ok {
                                    retry = trial.inspect(
                                        before,
                                        limits.slew_derate,
                                        false,
                                        |before, after, _| {
                                            attempts.prune(
                                                &batch,
                                                nl,
                                                before,
                                                after,
                                                limits.hold_margin_ns,
                                            )
                                        },
                                    );
                                }
                                return ok;
                            }
                            let electrical =
                                matches!(batch.target, Target::Drv(_) | Target::LongWire);
                            trial.inspect(
                                before,
                                limits.slew_derate,
                                electrical,
                                |before, after, fixed_endpoints| {
                                    let ok = accept_candidate(
                                        before,
                                        after,
                                        batch.target,
                                        &batch.proposals,
                                        limits,
                                        operations.repair_hold,
                                        setup_pending,
                                        fixed_endpoints,
                                        &area_reserve,
                                    );
                                    if !ok && pass == Pass::Hold {
                                        retry = attempts.prune(
                                            &batch,
                                            nl,
                                            before,
                                            after,
                                            limits.hold_margin_ns,
                                        );
                                    }
                                    if pass == Pass::Area && !ok && batch_idx < 6 {
                                        retry = area::retry_area(
                                            batch.clone(),
                                            nl,
                                            after
                                                .drvs
                                                .keys()
                                                .map(|k| k.1)
                                                .chain(area_reserve.regressions(before, after)),
                                            &mut blocked_area,
                                        );
                                    }
                                    if !ok && pass == Pass::LongWire && batch_idx < 3 {
                                        retry = drv::retry_guard(batch.clone(), nl, after, before);
                                    }
                                    ok
                                },
                            )
                        },
                    );
                    if let Some(c) = &mut chains {
                        c.finish(matches!(next, Ok(true)));
                    }
                    if !depth_ok {
                        for p in batch.proposals.chunk_by(|a, b| a.target == b.target) {
                            attempts.reject(p[0].target);
                        }
                        legal.rollback_apply(batch_undo);
                        // Preserve independent driver upgrades if extending an
                        // existing path would exceed the insertion budget.
                        if pass == Pass::LongWire
                            && batch
                                .proposals
                                .iter()
                                .any(|p| matches!(p.kind, Kind::Buffer))
                        {
                            batches.push(ProposalBatch {
                                target: batch.target,
                                proposals: batch
                                    .proposals
                                    .into_iter()
                                    .filter(|p| !matches!(p.kind, Kind::Buffer))
                                    .collect(),
                            });
                        }
                        continue;
                    }
                    match next {
                        Ok(true) => {}
                        Err(Error::Edit(_)) => {
                            for p in batch.proposals.chunk_by(|a, b| a.target == b.target) {
                                attempts.reject(p[0].target);
                            }
                            legal.rollback_apply(batch_undo);
                            transforms.rollbacks += 1;
                            transforms.slew_rollbacks += usize::from(repairs_slew);
                            continue;
                        }
                        Err(e) => {
                            legal.rollback_apply(batch_undo);
                            return Err(e);
                        }
                        Ok(false) => {
                            legal.rollback_apply(batch_undo);
                            transforms.rollbacks += 1;
                            transforms.slew_rollbacks += usize::from(repairs_slew);
                            if pass == Pass::Area
                                && retry.is_none()
                                && (batch_idx == 1 || (guarded && batch_idx < 4))
                                && batch.proposals.len() > 1
                            {
                                // Retry the most urgent area edits first.
                                let mut proposals = batch.proposals;
                                proposals.truncate(proposals.len() / 2);
                                batches.push(ProposalBatch {
                                    proposals,
                                    target: batch.target,
                                });
                            } else if let Some(retry) = retry {
                                batches.push(retry);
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
                                    rates.stage_cap_per_dbu(),
                                );
                                batches.extend(
                                    plan.drv_fallback_batches(&mut sequence, remaining_cells),
                                );
                            }
                            continue;
                        }
                    };
                    forward_nodes = forward_nodes.saturating_add(timing.forward_nodes());
                    record_placements(&mut legalization, &placed_edits);
                    cleanup |= pass == Pass::Hold;
                    if pass == Pass::Hold {
                        attempts.accepted(&batch.proposals);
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
                    batch_accepted = true;
                    accepted = true;
                    changed = true;
                    break;
                }
                if guarded {
                    iterations += usize::from(batch_accepted);
                    break;
                }
                if pass == Pass::Area && !batch_accepted && !blocked_area.is_empty() {
                    if batch_idx > 1 {
                        continue;
                    }
                    break;
                }
                if pass == Pass::Hold && !batch_accepted {
                    if batch_idx == 0 {
                        break;
                    }
                    continue;
                }
                if batch_accepted || pass == Pass::LongWire {
                    if !accepted {
                        break;
                    }
                    iterations += 1;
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
                rates.stage_cap_per_dbu(),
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
                let allowed = if let Some(p) = &proposal.place {
                    legal
                        .plan(&p.instance, &model.masters[&p.master], p.anchor, access)?
                        .map(|pos| (p.instance.as_str(), pos))
                } else {
                    None
                };
                if proposal.place.is_some() && allowed.is_none() {
                    legalization.rejected += 1;
                    transforms.rollbacks += 1;
                    transforms.slew_rollbacks += usize::from(proposal.target.is_slew());
                    consecutive_fail += 1;
                    continue;
                }
                let estimate = Estimate {
                    model: &model,
                    legal: &legal,
                    rates: &rates,
                };
                // Single edits have no batch to prune. Evaluate their corners
                // together rather than imposing a second scheduling barrier.
                let screen = None;
                let edits = std::slice::from_ref(&proposal.edit);
                let result = timing.try_batch(
                    &estimate,
                    &mut rc,
                    edits,
                    allowed,
                    &mut checks,
                    |nl| match &mut chains {
                        Some(c) => c.trial(nl, &model, &families, edits, &[], limits.max_depth),
                        None => depth::allowed(nl, &model, &families, limits.max_depth),
                    },
                    screen,
                    |_, before, trial, only| {
                        if let Some(ok) = hold::screen(
                            before,
                            &trial,
                            only,
                            proposal.target,
                            &[],
                            limits.hold_margin_ns,
                        ) {
                            return ok;
                        }
                        trial.inspect(
                            before,
                            limits.slew_derate,
                            matches!(proposal.target, Target::Drv(_) | Target::LongWire),
                            |before, after, fixed_endpoints| {
                                accept_candidate(
                                    before,
                                    after,
                                    proposal.target,
                                    &[],
                                    limits,
                                    operations.repair_hold,
                                    false,
                                    fixed_endpoints,
                                    &area_reserve,
                                )
                            },
                        )
                    },
                );
                if let Some(c) = &mut chains {
                    c.finish(matches!(result, Ok(true)));
                }
                match result {
                    Ok(true) => {}
                    Ok(false) | Err(Error::Edit(_)) => {
                        transforms.rollbacks += 1;
                        transforms.slew_rollbacks += usize::from(proposal.target.is_slew());
                        consecutive_fail += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                forward_nodes = forward_nodes.saturating_add(timing.forward_nodes());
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
                record_kind(
                    proposal.kind,
                    &mut transforms,
                    proposal.place.as_ref(),
                    &model,
                    &mut leaf_masters,
                );
                cleanup |= pass == Pass::Hold;
                accepted = true;
                changed = true;
                break;
            }
            if !accepted {
                break;
            }
            iterations += 1;
        }
    }
    if !model.activity.is_empty() && has_work(Pass::Area, &checks, limits.hold_margin_ns) {
        let plan = Planner::new(
            timing.view(),
            &checks,
            &model,
            &legal,
            &families,
            limits,
            long_wire_dbu,
            Default::default(),
            false,
            default_max_fanout,
            rates.stage_cap_per_dbu(),
        );
        let mut edits = plan.power_swaps();
        let estimate = Estimate {
            model: &model,
            legal: &legal,
            rates: &rates,
        };
        while !edits.is_empty() {
            if timing.try_batch(
                &estimate,
                &mut rc,
                &edits,
                None,
                &mut checks,
                |_| true,
                None,
                |_, before, trial, _| {
                    trial.inspect(before, limits.slew_derate, false, |before, after, fixed| {
                        power::safe(before, after, limits, fixed)
                    })
                },
            )? {
                transforms.pins_swapped += edits.len();
                forward_nodes = forward_nodes.saturating_add(timing.forward_nodes());
                changed = true;
                iterations += 1;
                break;
            }
            transforms.rollbacks += 1;
            edits.truncate(edits.len() / 2);
        }
    }
    if legalization.placements != 0 {
        legalization.mean_displacement_dbu =
            legalization.total_displacement_dbu as f64 / legalization.placements as f64;
    }
    let changes = changed
        .then(|| model.finish(timing.view().nl, &legal, leaf_masters))
        .transpose()?;
    transforms.session = std::mem::take(&mut timing.profile);
    Ok(Outcome {
        timing,
        rates,
        before,
        after: checks.corners,
        changes,
        transforms,
        legalization,
        iterations,
        forward_nodes,
    })
}

fn record_placements(
    legalization: &mut LegalizationStats,
    placed_edits: &[(String, crate::legalize::PlacementEdit, bool)],
) {
    for (_, pos, moved) in placed_edits {
        legalization.placements += 1;
        legalization.moved_existing += usize::from(*moved);
        legalization.total_displacement_dbu = legalization
            .total_displacement_dbu
            .saturating_add(pos.displacement);
        legalization.max_displacement_dbu = legalization.max_displacement_dbu.max(pos.displacement);
    }
}

impl Target {
    fn is_slew(self) -> bool {
        matches!(self, Self::Drv((_, _, LimitKind::MaxTransition)))
    }
}

#[derive(Default)]
struct BatchPlacement {
    undo: Vec<(String, Option<crate::legalize::CellPosition>)>,
    placed: Vec<(String, crate::legalize::PlacementEdit, bool)>,
    kept: Vec<Proposal>,
}

// Keep the preferred buffers and all placement decisions in their original
// order. Retry only rejected buffer instances, after all variants have failed.
// Both sets of edits share a single STA transaction and rollback journal.
fn place_with_driver_fallbacks(
    proposals: Vec<Proposal>,
    alternatives: Vec<(String, Proposal)>,
    mut place: impl FnMut(Vec<Proposal>) -> Result<BatchPlacement>,
) -> Result<BatchPlacement> {
    let mut batch = place(proposals)?;
    if alternatives.is_empty() {
        return Ok(batch);
    }
    let placed: BTreeSet<_> = batch
        .placed
        .iter()
        .map(|(name, _, _)| name.as_str())
        .collect();
    let retry: Vec<_> = alternatives
        .into_iter()
        .filter_map(|(name, driver)| (!placed.contains(name.as_str())).then_some(driver))
        .collect();
    if !retry.is_empty() {
        let extra = place(retry)?;
        batch.undo.extend(extra.undo);
        batch.placed.extend(extra.placed);
        batch.kept.extend(extra.kept);
    }
    Ok(batch)
}

// A tree is emitted in bottom-up order. Every edit for that tree moves
// loads from the same original net, including the final root buffer.
fn same_tree(a: &Proposal, b: &Proposal) -> bool {
    matches!((&a.edit, &b.edit), (Edit::InsertBuffer { net: x, .. }, Edit::InsertBuffer { net: y, .. }) if x == y)
}

fn legalize_batch(
    legal: &mut Legalizer,
    masters: &BTreeMap<String, rustroad_core::connectivity::Master>,
    proposals: Vec<Proposal>,
    stats: &mut LegalizationStats,
    access: &crate::legalize::SnapshotAccess<'_>,
    families: &Families,
    max_detour: Option<u64>,
) -> Result<BatchPlacement> {
    let mut batch = BatchPlacement::default();
    let mut iter = proposals.into_iter();
    let mut probes = Vec::new();
    let mut offset = 0;
    while let Some(first) = iter.as_slice().first() {
        // Only the immutable pin checks are parallel. A bounded lookahead
        // is indexed by the original proposal, including any dropped trees.
        if offset >= probes.len() && iter.len() >= 24 && rayon::current_num_threads() > 1 {
            use rayon::prelude::*;
            probes = iter.as_slice()[..iter.len().min(128)]
                .par_iter()
                .with_min_len(2)
                .map(|p| {
                    p.place
                        .as_ref()
                        .map(|at| {
                            legal.probe(&at.instance, &masters[&at.master], at.anchor, access)
                        })
                        .unwrap_or_default()
                })
                .collect();
            offset = 0;
        }
        let count = 1 + iter.as_slice()[1..]
            .iter()
            .take_while(|p| same_tree(first, p))
            .count();
        let start = batch.kept.len();
        let checkpoint = batch.undo.len();
        batch.kept.extend(iter.by_ref().take(count));
        let cached = probes.get(offset..).unwrap_or_default();
        offset += count;
        let mut complete = true;
        for (i, proposal) in batch.kept[start..].iter_mut().enumerate() {
            let Some(at) = &mut proposal.place else {
                continue;
            };
            // Avoid adding a long detour for a purely preventive wire edit.
            let expand =
                max_detour.is_none() && matches!(proposal.target, Target::Drv(_) | Target::Hold(_));
            let mut selected = legal.plan_with_retry(
                &at.instance,
                &masters[&at.master],
                at.anchor,
                &|m, o, xy| match cached.get(i).and_then(|hint| hint.check(o, xy)) {
                    Some(ok) => Ok(ok),
                    None => access(m, o, xy),
                },
                expand,
            )?;
            // A legal row need not provide an escape for every master.
            // Prefer a stronger pin-compatible option. If a necessary
            // electrical repair has no room, also try a smaller characterized
            // drive. Only the subsequent STA transaction can accept it.
            if selected.is_none()
                && let Edit::InsertBuffer { cell, sinks, .. } = &mut proposal.edit
                && let Some((family, rank)) = families.family(cell)
            {
                let initial = &family.variants[rank];
                let mid = [0, 1].map(|i| at.anchor[i].saturating_add(masters[cell].size[i] / 2));
                for alt in family.variants[rank + 1..]
                    .iter()
                    .chain(family.variants[..rank].iter().rev())
                {
                    let compact = expand
                        && matches!(proposal.target, Target::Drv(_))
                        && alt.area < initial.area
                        && families.capacity(alt) > 0.;
                    if !allowed_cell(&alt.name, family.kind, proposal.target)
                        || !compact && families.capacity(alt) < families.capacity(initial)
                        || alt.max_fanout.is_some_and(|f| f < sinks.len() as f64)
                    {
                        continue;
                    }
                    let master = &masters[&alt.name];
                    let anchor = cell_origin(mid, master);
                    if let Some(pos) =
                        legal.plan_with_retry(&at.instance, master, anchor, access, expand)?
                    {
                        cell.clone_from(&alt.name);
                        at.master.clone_from(&alt.name);
                        at.anchor = anchor;
                        selected = Some(pos);
                        break;
                    }
                }
            }
            // A preventive resize is counterproductive if it creates another
            // long wire. Keep soft repairs local even on a congested row.
            let Some(pos) = selected.filter(|p| max_detour.is_none_or(|d| p.displacement <= d))
            else {
                complete = false;
                break;
            };
            let moved = legal
                .position(&at.instance)
                .is_some_and(|(o, _)| [o.x, o.y] != [pos.placed.x, pos.placed.y]);
            let prior = legal.apply_undoable(&at.instance, pos);
            batch.undo.push((at.instance.clone(), prior));
            batch.placed.push((at.instance.clone(), pos, moved));
        }
        if !complete {
            legal.rollback_apply(batch.undo.split_off(checkpoint));
            batch.placed.truncate(checkpoint);
            stats.rejected += batch.kept.len() - start;
            batch.kept.truncate(start);
        }
    }
    Ok(batch)
}

fn has_work(pass: Pass, checks: &Checks, hold_margin_ns: f64) -> bool {
    match pass {
        Pass::Drv => !checks.drvs.is_empty() || !checks.slew_goals.is_empty(),
        Pass::LongWire => true,
        Pass::Setup => unreachable!("setup uses its margin and batch budget"),
        Pass::Skew => checks.corners.iter().any(|c| c.setup_violations > 0),
        Pass::Hold => checks.hold.values().any(|&s| s < hold_margin_ns),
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

#[derive(Clone)]
struct ProposalBatch {
    proposals: Vec<Proposal>,
    target: Target,
}

#[cfg(test)]
fn accept(
    before: &Checks,
    after: &Checks,
    target: Target,
    limits: &ResizerLimits,
    repair_hold: bool,
) -> bool {
    accept_candidate(
        before,
        after,
        target,
        &[],
        limits,
        repair_hold,
        false,
        false,
        &area::Reserve::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn accept_candidate(
    before: &Checks,
    after: &Checks,
    target: Target,
    batch: &[Proposal],
    limits: &ResizerLimits,
    repair_hold: bool,
    setup_pending: bool,
    fixed_endpoints: bool,
    area_reserve: &area::Reserve,
) -> bool {
    if matches!(target, Target::Drv(_) | Target::LongWire) {
        // Electrical repair precedes timing optimization. Preserve coverage,
        // guarding setup at every propagated corner. Transition repair
        // is independent of TNS and hold. Other electrical work retains
        // the hold floor when there is no subsequent hold pass.
        let transition = target.is_slew() || batch.iter().any(|p| p.target.is_slew());
        let (sum0, worst0) = drv_severity(&before.drvs);
        let (sum1, worst1) = drv_severity(&after.drvs);
        // A pre-setup batch may need a slower, electrically safe path.
        // Require strict electrical progress or a preventive wire guard.
        // Preserve the original floors for standalone and cleanup passes.
        let staged = setup_pending
            && (target == Target::LongWire
                || sum1 + EPSILON < sum0
                || drv_severity(&after.slew_goals).0 + EPSILON
                    < drv_severity(&before.slew_goals).0);
        return before.corners.len() == after.corners.len()
            && (fixed_endpoints
                || before.setup.keys().all(|k| after.setup.contains_key(k))
                    && before.hold.keys().all(|k| after.hold.contains_key(k)))
            && before.corners.iter().zip(&after.corners).all(|(a, b)| {
                let safe = |old: Option<f64>, new: Option<f64>| match (old, new) {
                    (Some(x), Some(y)) => y + EPSILON >= x.min(0.0),
                    (Some(_), None) => false,
                    (None, new) => new.is_none_or(|y| y >= 0.0),
                };
                a.corner == b.corner
                    && (safe(a.worst_setup_slack_ns, b.worst_setup_slack_ns)
                        || (staged && b.worst_setup_slack_ns.is_some()))
                    && (transition
                        || repair_hold
                        || safe(a.worst_hold_slack_ns, b.worst_hold_slack_ns))
            })
            && sum1 <= sum0 + EPSILON
            && worst1 <= worst0 + EPSILON;
    }

    // All candidates may remove rules/violations through a legitimate rewrite.
    // Timing and area passes must not introduce new violations.
    if after.drvs.keys().any(|k| !before.drvs.contains_key(k))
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
            // The setup pass already reserved this much slack for RC drift.
            // A smaller area target must not spend that reserve again.
            let floor = before_slk.min(limits.area_margin_ns.max(limits.setup_margin_ns));
            if after_slk + EPSILON < floor {
                return false;
            }
        }
    }
    match target {
        Target::Setup => unreachable!("setup uses screened batch acceptance"),
        Target::Drv(_) | Target::LongWire => unreachable!("electrical acceptance handled above"),
        Target::Hold(pin) => {
            // Legalization can drop an edit. Check exactly the survivors.
            let pins = batch
                .iter()
                .filter_map(|p| match p.target {
                    Target::Hold(key) => Some(key),
                    _ => None,
                })
                .chain(batch.is_empty().then_some(pin));
            hold::improves(before, after, pins, limits.hold_margin_ns)
        }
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
        Target::Area => {
            after.drvs.is_empty() && area_reserve.regressions(before, after).next().is_none()
        }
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
    stage_cap_per_dbu: f64,
    nodes: &'a FxHashMap<SessionNodeKey, NodeId>,
    port_nets: BTreeMap<u32, NetId>,
    clocks: &'a BTreeSet<NetId>,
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
        stage_cap_per_dbu: f64,
    ) -> Self {
        let nodes = view.ids;
        let port_nets = model
            .ports
            .iter()
            .flat_map(|(&n, ps)| ps.iter().map(move |p| (p.bit, n)))
            .collect();
        Self {
            clocks: view.clocks,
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
            stage_cap_per_dbu,
            nodes,
            port_nets,
        }
    }

    fn proposals(&self, pass: Pass) -> Vec<Proposal> {
        match pass {
            Pass::Drv => self.drv(),
            Pass::LongWire => Vec::new(),
            Pass::Setup => unreachable!("setup is batched"),
            Pass::Hold => unreachable!("hold is batched"),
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

    fn node_name(&self, key: SessionNodeKey) -> (&str, &str, u32) {
        match key {
            SessionNodeKey::Pin(pin) => {
                let info = pin_info(self.view.nl, pin);
                (info.instance, info.pin, 0)
            }
            SessionNodeKey::PortBit(bit) => ("", "", bit),
        }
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
        let mut sinks: Vec<_> = self
            .view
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
            .collect();
        // Subsequent stable spatial and distance sorts preserve name ties.
        sinks.sort_unstable_by_key(|s| {
            let p = pin_info(self.view.nl, s.pin);
            (p.instance, p.pin)
        });
        sinks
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
        if !self.allowed_variant(variant, target) {
            return None;
        }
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
        (instance, wire): &(String, String),
    ) -> Proposal {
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

    fn allowed_variant(&self, v: &Variant, target: Target) -> bool {
        self.families
            .family(&v.name)
            .is_some_and(|(family, _)| allowed_cell(&v.name, family.kind, target))
    }

    fn buffer_variants(&self, target: Target, wanted_delay: f64) -> Vec<&Variant> {
        let mut variants: Vec<_> = self
            .families
            .buffers()
            .filter(|v| {
                v.delay_ns.is_some()
                    && self.allowed_variant(v, target)
                    && (target != Target::Setup || v.drive.is_some_and(|d| d > 0.0))
            })
            .collect();
        variants.sort_by(|a, b| {
            let score = |v: &Variant| match target {
                Target::Hold(_) => (v.delay_ns.unwrap() - wanted_delay).abs(),
                Target::Drv(_) | Target::LongWire => v.drive.unwrap_or(v.area),
                Target::Setup => v.drive.expect("characterized setup buffer"),
                _ => v.delay_ns.unwrap(),
            };
            score(a)
                .total_cmp(&score(b))
                .then(a.area.total_cmp(&b.area))
                .then(a.name.cmp(&b.name))
        });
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
                &self.generated,
            ));
        }
    }

    fn ranked(&self, hold: bool) -> Vec<(usize, SessionNodeKey, f64)> {
        let list = if hold {
            &self.checks.hold
        } else {
            &self.checks.setup
        };
        let target = if hold {
            self.limits.hold_margin_ns
        } else {
            self.limits.setup_margin_ns
        };
        let mut list: Vec<_> = list
            .iter()
            .filter(|(_, s)| **s < target)
            .map(|(&(c, key), &slack)| (c, key, slack))
            .collect();
        let compare = |a: &(usize, SessionNodeKey, f64), b: &(usize, SessionNodeKey, f64)| {
            a.2.total_cmp(&b.2)
                .then_with(|| self.node_name(a.1).cmp(&self.node_name(b.1)))
                .then(a.0.cmp(&b.0))
        };
        // A setup check is unique by endpoint and corner. Select the
        // bounded frontier before sorting it. Hold also needs deduplication
        // across corners, so retain its complete order until that step.
        if !hold && list.len() > self.limits.max_critical_paths {
            list.select_nth_unstable_by(self.limits.max_critical_paths, compare);
            list.truncate(self.limits.max_critical_paths);
        }
        list.sort_by(compare);
        // One repair covers the pin at every corner. Keep its worst
        // hold/removal check before applying the endpoint budget.
        if hold {
            let mut seen = BTreeSet::new();
            list.retain(|&(_, key, _)| seen.insert(key_order(key)));
        }
        // The hold planner limits the frontier after skipping blocked pins.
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

fn allowed_cell(name: &str, kind: CellKind, target: Target) -> bool {
    if matches!(target, Target::Hold(_)) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    kind != CellKind::Delay
        && !["dlygate", "clkdlybuf", "dlymetal"]
            .iter()
            .any(|s| lower.contains(s))
}

fn center(sinks: &[PlacedSink]) -> [i64; 2] {
    [0, 1].map(|axis| {
        let mut values: Vec<_> = sinks.iter().map(|s| s.at[axis]).collect();
        let middle = values.len() / 2;
        *values.select_nth_unstable(middle).1
    })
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
    sinks.sort_by_key(|s| (s.at[axis], s.at[1 - axis]));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_wire_is_part_of_drv_before_setup_and_hold() {
        let ops = Operations::default();
        assert!(matches!(
            repair_passes(ops),
            [
                (Pass::Drv, true),
                (Pass::LongWire, true),
                (Pass::Drv, true),
                (Pass::Setup, true),
                (Pass::Drv, true),
                (Pass::Hold, true),
                (Pass::Drv, true),
                ..
            ]
        ));
        assert!(matches!(
            repair_passes(Operations {
                repair_drv: false,
                ..ops
            }),
            [(Pass::Drv, false), (Pass::LongWire, false), ..]
        ));
    }

    #[test]
    fn drv_batches_may_leave_violations_but_must_preserve_total_and_worst() {
        let a = (0, SessionNodeKey::PortBit(0), LimitKind::MaxTransition);
        let b = (0, SessionNodeKey::PortBit(1), LimitKind::MaxCapacitance);
        let checks = |x, y| Checks {
            drvs: FxHashMap::from_iter([(a, x), (b, y)]),
            ..Default::default()
        };
        let before = checks(-2.0, -1.0);
        for target in [Target::LongWire, Target::Drv(a)] {
            let limits = ResizerLimits::default();
            assert!(accept(&before, &checks(-1.5, -1.0), target, &limits, false));
            assert!(accept(&before, &checks(-2.0, -1.0), target, &limits, false));
            assert!(!accept(
                &before,
                &checks(-2.2, -0.5),
                target,
                &limits,
                false
            ));
            assert!(!accept(
                &before,
                &checks(-1.9, -1.2),
                target,
                &limits,
                false
            ));
        }
    }

    #[test]
    fn drv_acceptance_guards_each_timing_floor_without_a_tns_veto() {
        let checks = |setup: f64, hold: f64, tns| Checks {
            corners: vec![crate::CornerMetrics {
                corner: "ss".into(),
                wns_ns: Some(setup.min(0.0)),
                tns_ns: tns,
                worst_setup_slack_ns: Some(setup),
                worst_hold_slack_ns: Some(hold),
                setup_violations: 0,
                hold_violations: 0,
                drvs: Default::default(),
            }],
            ..Default::default()
        };
        let before = checks(-0.2, 0.2, -0.5);
        let slew = Target::Drv((0, SessionNodeKey::PortBit(0), LimitKind::MaxTransition));
        assert!(accept(
            &before,
            &checks(-0.2, -0.1, -1.0),
            slew,
            &ResizerLimits::default(),
            false
        ));
        let ok = |s, h| {
            accept(
                &before,
                &checks(s, h, -0.51),
                Target::LongWire,
                &ResizerLimits::default(),
                false,
            )
        };
        assert!(ok(-0.2, 0.01));
        assert!(!ok(-0.21, 0.1));
        assert!(!ok(-0.1, -0.01));
        assert!(accept(
            &checks(-0.2, -0.3, -0.5),
            &checks(-0.1, -0.31, -0.51),
            Target::LongWire,
            &ResizerLimits::default(),
            true
        ));
    }

    #[test]
    fn positive_hold_margin_requires_real_worst_corner_progress() {
        let pin = SessionNodeKey::PortBit(3);
        let sample = |a, b| Checks {
            hold: FxHashMap::from_iter([((0, pin), a), ((1, pin), b)]),
            ..Default::default()
        };
        let limits = ResizerLimits::default();
        let before = sample(0.03, 0.04);
        assert!(has_work(Pass::Hold, &before, limits.hold_margin_ns));
        assert!(!has_work(Pass::Hold, &before, 0.0));
        let ok = |after: &Checks| accept(&before, after, Target::Hold(pin), &limits, true);
        assert!(ok(&sample(0.06, 0.08)));
        assert!(!ok(&sample(0.02, 0.06)));
        assert!(!ok(&sample(-0.02, 0.06)));
        let mut lost = sample(0.06, 0.08);
        lost.hold.remove(&(0, pin));
        assert!(!ok(&lost));
    }

    #[test]
    fn area_recovery_respects_the_larger_of_setup_and_area_margins() {
        let checks = |slack| Checks {
            corners: vec![crate::CornerMetrics {
                corner: "ss".into(),
                wns_ns: Some(0.0),
                tns_ns: 0.0,
                worst_setup_slack_ns: Some(slack),
                worst_hold_slack_ns: Some(0.1),
                setup_violations: 0,
                hold_violations: 0,
                drvs: Default::default(),
            }],
            ..Default::default()
        };
        for (setup_margin_ns, area_margin_ns) in [(0.5, 0.1), (0.1, 0.5)] {
            let limits = ResizerLimits {
                setup_margin_ns,
                area_margin_ns,
                ..Default::default()
            };
            let ok = |a, b| accept(&checks(a), &checks(b), Target::Area, &limits, false);
            assert!(ok(1.0, 0.5));
            assert!(!ok(1.0, 0.4));
            assert!(ok(0.3, 0.3));
            assert!(!ok(0.3, 0.2));
        }
    }

    #[test]
    fn area_recovery_preserves_derated_transition_slack_per_pin_and_corner() {
        let limits = ResizerLimits::default();
        let key = (0, SessionNodeKey::PortBit(0), LimitKind::MaxTransition);
        let mut before = Checks::default();
        let mut after = Checks::default();
        let ok = |a: &Checks, b: &Checks| accept(a, b, Target::Area, &limits, false);
        assert!(ok(&before, &after));
        after.slew_goals.insert(key, -0.02);
        assert!(!ok(&before, &after));
        before.slew_goals.insert(key, -0.01);
        assert!(!ok(&before, &after));
        before.slew_goals.insert(key, -0.03);
        assert!(ok(&before, &after));
        after.slew_goals.insert((1, key.1, key.2), -0.001);
        assert!(!ok(&before, &after));
    }

    #[test]
    fn sizing_continues_when_only_a_transition_margin_is_missing() {
        let mut checks = Checks::default();
        assert!(!has_work(Pass::Drv, &checks, 0.0));
        checks.slew_goals.insert(
            (0, SessionNodeKey::PortBit(0), LimitKind::MaxTransition),
            -0.01,
        );
        assert!(has_work(Pass::Drv, &checks, 0.0));
        assert!(checks.drvs.is_empty());
    }

    #[test]
    fn delay_cells_are_exclusive_to_hold() {
        let key = SessionNodeKey::PortBit(0);
        for (name, kind) in [
            ("lib__dlygate4sd3_1", CellKind::Buffer),
            ("CLKDLYBUF_4", CellKind::Buffer),
            ("dlymetal6_2", CellKind::Logic),
            ("wait_1", CellKind::Delay),
        ] {
            for target in [
                Target::Drv((0, key, LimitKind::MaxTransition)),
                Target::LongWire,
                Target::Setup,
                Target::Area,
            ] {
                assert!(!allowed_cell(name, kind, target));
                assert!(allowed_cell("buf_2", CellKind::Buffer, target));
            }
            assert!(allowed_cell(name, kind, Target::Hold(key)));
        }
    }

    #[test]
    fn cached_pin_escapes_follow_serial_occupancy_and_tree_rollbacks() {
        let run = |threads| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    let (mut legal, master) = crate::legalize::tests::fixture();
                    let mut wide = master.clone();
                    wide.size[0] = 100_000;
                    let masters = BTreeMap::from([("small".into(), master), ("wide".into(), wide)]);
                    // Overlapping guesses force cache misses; an impossible
                    // second stage rolls the first placement back.
                    let proposals = (0..144)
                        .map(|i| {
                            let cell = if i == 1 { "wide" } else { "small" };
                            let instance = format!("leaf{i}");
                            Proposal {
                                kind: Kind::Buffer,
                                edit: Edit::InsertBuffer {
                                    net: format!("n{}", i.max(1)),
                                    cell: cell.into(),
                                    instance: instance.clone(),
                                    net_out: format!("o{i}"),
                                    sinks: vec![],
                                },
                                place: Some(PlaceAt {
                                    instance,
                                    master: cell.into(),
                                    anchor: [2_000, 0],
                                }),
                                target: Target::LongWire,
                            }
                        })
                        .collect();
                    let mut stats = LegalizationStats::default();
                    let batch = legalize_batch(
                        &mut legal,
                        &masters,
                        proposals,
                        &mut stats,
                        &|_, _, [x, y]| Ok((x + y).rem_euclid(3_000) != 0),
                        &Families::default(),
                        None,
                    )
                    .unwrap();
                    assert!(stats.rejected >= 2);
                    assert!(batch.placed.len() >= 2);
                    assert!(legal.position("leaf0").is_none());
                    let result = batch
                        .placed
                        .iter()
                        .map(|(name, p, _)| (name.clone(), p.placed.x, p.placed.y, p.orientation))
                        .collect::<Vec<_>>();
                    legal.rollback_apply(batch.undo);
                    assert_eq!(legal.positions().count(), 1);
                    (result, stats.rejected)
                })
        };
        let serial = run(1);
        assert_eq!(serial, run(4));
        assert_eq!(serial, run(12));
    }

    #[test]
    fn only_a_rejected_wire_buffer_retries_its_driver() {
        for (buffer, expected) in [("wide", "existing"), ("small", "repeater")] {
            let (mut legal, master) = crate::legalize::tests::fixture();
            let original = legal.position("existing").unwrap().0;
            let mut wide = master.clone();
            wide.size[0] = 100_000;
            let masters = BTreeMap::from([("small".into(), master), ("wide".into(), wide)]);
            let insert = Proposal {
                kind: Kind::Buffer,
                edit: Edit::InsertBuffer {
                    net: "data".into(),
                    cell: buffer.into(),
                    instance: "repeater".into(),
                    net_out: "branch".into(),
                    sinks: vec![],
                },
                place: Some(PlaceAt {
                    instance: "repeater".into(),
                    master: buffer.into(),
                    anchor: [6_000, 0],
                }),
                target: Target::LongWire,
            };
            let upgrade = Proposal {
                kind: Kind::Up,
                edit: Edit::Resize {
                    instance: "existing".into(),
                    cell: "small".into(),
                },
                place: Some(PlaceAt {
                    instance: "existing".into(),
                    master: "small".into(),
                    anchor: [original.x, original.y],
                }),
                target: Target::LongWire,
            };
            let mut stats = LegalizationStats::default();
            let batch = place_with_driver_fallbacks(
                vec![insert],
                vec![("repeater".into(), upgrade)],
                |edits| {
                    legalize_batch(
                        &mut legal,
                        &masters,
                        edits,
                        &mut stats,
                        &|_, _, _| Ok(true),
                        &Families::default(),
                        None,
                    )
                },
            )
            .unwrap();
            assert_eq!(batch.kept.len(), 1);
            assert_eq!(batch.placed.len(), 1);
            assert_eq!(batch.placed[0].0, expected);
            assert_eq!(stats.rejected, usize::from(buffer == "wide"));
            legal.rollback_apply(batch.undo);
            assert!(legal.position("repeater").is_none());
            assert_eq!(legal.position("existing").unwrap().0.x, original.x);
        }
    }

    #[test]
    fn failed_tree_rolls_back_its_legalized_leaves_only() {
        let (mut legal, master) = crate::legalize::tests::fixture();
        let mut wide = master.clone();
        wide.size[0] = 100_000;
        let masters = BTreeMap::from([("small".into(), master), ("wide".into(), wide)]);
        let insert = |net: &str, cell: &str, name: &str| Proposal {
            kind: Kind::Buffer,
            edit: Edit::InsertBuffer {
                net: net.into(),
                cell: cell.into(),
                instance: name.into(),
                net_out: format!("{name}_out"),
                sinks: vec![],
            },
            place: Some(PlaceAt {
                instance: name.into(),
                master: cell.into(),
                anchor: [2_000, 0],
            }),
            target: Target::LongWire,
        };
        let proposals = vec![
            insert("a", "small", "leaf"),
            insert("a", "wide", "root"),
            insert("b", "small", "good"),
        ];
        let mut stats = LegalizationStats::default();
        let batch = legalize_batch(
            &mut legal,
            &masters,
            proposals,
            &mut stats,
            &|_, _, _| Ok(true),
            &Families::default(),
            None,
        )
        .unwrap();
        assert_eq!(stats.rejected, 2);
        assert_eq!(
            (batch.kept.len(), batch.placed.len(), batch.undo.len()),
            (1, 1, 1)
        );
        assert!(legal.position("leaf").is_none());
        assert!(legal.position("root").is_none());
        assert_eq!(legal.position("good").unwrap().0.x, 2_000);
        legal.rollback_apply(batch.undo);
        assert!(legal.position("good").is_none());
    }
}
