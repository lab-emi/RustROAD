// SPDX-License-Identifier: Apache-2.0
//! Bounded, master-only post-route repair on immutable extracted networks.
use super::*;
use crate::session::{Checks, Estimate, Timing};
use rustc_hash::FxHashMap;
use rusteda_core::names;
use rusteda_core::netlist::{Conn, PinDir};
use rusteda_workspace::edits::Edit;
use rustroad_core::connectivity::Master;
use rustroad_formats::lef::LefLayerRc;
use rustroad_workspace::resize::{ResizeSession, commit_routed};
use ruststa::engine::incr::SessionNodeKey;
use ruststa::engine::types::An;

fn safe(before: &Checks, after: &Checks, operations: Operations) -> bool {
    // No new or deeper violation at *any* endpoint, rule or corner.
    // Positive slack may be spent only down to zero. A missing check fails closed.
    let mut gain = false;
    for (old, new, enabled) in [
        (&before.setup, &after.setup, operations.repair_setup),
        (&before.hold, &after.hold, operations.repair_hold),
    ] {
        if old.len() != new.len() {
            return false;
        }
        for (k, &a) in old {
            let Some(&b) = new.get(k) else {
                return false;
            };
            if !a.is_finite() || !b.is_finite() || b < a.min(0.) {
                return false;
            }
            gain |= enabled && a < 0. && b > a + 1e-9;
        }
    }
    for (key, &slack) in &after.drvs {
        if !slack.is_finite() || before.drvs.get(key).is_none_or(|&a| slack < a) {
            return false;
        }
    }
    gain || (operations.repair_drv
        && before
            .drvs
            .iter()
            .any(|(key, &a)| after.drvs.get(key).is_none_or(|&b| b > a + 1e-9)))
}

type Choices = BTreeMap<String, Vec<(String, bool)>>;

fn proposals(
    timing: &Timing,
    checks: &Checks,
    estimate: &Estimate<'_>,
    choices: &Choices,
    used: &BTreeMap<String, String>,
    operations: Operations,
    cap: usize,
) -> Result<Vec<(String, String, bool)>> {
    let v = timing.view();
    let mut electrical = FxHashMap::default();
    if operations.repair_drv {
        for (&(_, key, _), &slack) in &checks.drvs {
            if let SessionNodeKey::Pin(pin) = key
                && let Some(Conn::Net(net)) = v.nl.pin(pin)?.conn
            {
                let entry = electrical.entry(net).or_insert(0f64);
                *entry = entry.min(slack);
            }
        }
    }
    let mut candidates = Vec::new();
    for (&key, node) in v.ids {
        let SessionNodeKey::Pin(pin) = key else {
            continue;
        };
        let info = model::pin_info(v.nl, pin);
        if info.direction != PinDir::Output {
            continue;
        }
        let Some(variants) = choices.get(info.cell) else {
            continue;
        };
        let Some(Conn::Net(net)) = v.nl.pin(pin)?.conn else {
            continue;
        };
        if v.clocks.contains(&net)
            || estimate.model.protected_nets.contains(&net)
            || estimate.model.protected_cells.contains(info.instance)
            || estimate.legal.is_fixed(info.instance)
            || used.contains_key(&names::unescape(info.instance))
        {
            continue;
        }
        let slack = |an: An| {
            v.backward
                .iter()
                .flat_map(|b| b.pin_slack[node.index()].iter())
                .map(|pair| pair[an.index()])
                .filter(|s| s.is_finite())
                .fold(0., f64::min)
        };
        let setup = if operations.repair_setup {
            slack(An::Late)
        } else {
            0.
        };
        let hold = if operations.repair_hold {
            slack(An::Early)
        } else {
            0.
        };
        let drv = electrical.get(&net).copied().unwrap_or(0.);
        for (cell, up) in variants {
            let score = if *up { drv.min(setup) } else { hold };
            if score < 0. {
                candidates.push((score, info.instance, cell.as_str(), *up));
            }
        }
    }
    candidates.sort_unstable_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    candidates.dedup();
    Ok(candidates
        .into_iter()
        .take(cap)
        .map(|(_, i, c, up)| (i.to_owned(), c.to_owned(), up))
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn repair(
    session: ResizeSession<'_>,
    request: &Request,
    connectivity: &ConnectivityLimits,
    device: rusteda_compute::device::DeviceChoice,
    start: Instant,
    masters: BTreeMap<String, Master>,
    layer_rc: BTreeMap<String, LefLayerRc>,
    families: family::Families,
    libs: Vec<(String, Vec<Library>)>,
    sdc: sdc::Sdc,
) -> Result<Report> {
    let limits = &request.limits;
    let snapshot = session.snapshot();
    let metadata = snapshot.metadata();
    let bundle = metadata.physical.as_ref().unwrap();
    if bundle
        .routing
        .as_ref()
        .is_none_or(|r| r.scope != rustroad_workspace::routing::RouteScope::All)
        || limits.post_resize_detail_passes != 0
        || request.operations.recover_area
        || request.operations.useful_skew
    {
        return Err(Error::Invalid(
            "post-route repair requires full routing and permits only drive swaps".into(),
        ));
    }
    let choices = families.routed_variants(&masters);
    let mut swaps = BTreeMap::new();
    let mut report = Report {
        schema: "rusteda.v1",
        engine: "rustroad",
        ok: true,
        command: "rustroad resize",
        base_rev: request.base_rev.clone(),
        new_rev: request.base_rev.clone(),
        phase: Phase::PostRoute,
        before: Vec::new(),
        after: Vec::new(),
        transforms: TransformCounts::default(),
        legalization: LegalizationStats::default(),
        iterations: 0,
        forward_nodes_evaluated: 0,
        post_detail_retimed: false,
        routed_nets_used: 0,
        routing_invalidated: false,
        compatible_master_pairs: Some(choices.values().map(Vec::len).sum()),
        wall_ms: 0.,
        compute_device: None,
    };
    if metadata
        .design
        .cells
        .iter()
        .any(|c| c.fixed.is_none() && choices.contains_key(&c.master))
    {
        let rates = rc::WireModel::new(
            bundle,
            request.rc_profile.as_deref(),
            request.wire_rates,
            &layer_rc,
            limits.routing_config.as_ref(),
        )?;
        let legal = legalize::Legalizer::new(&metadata.design, bundle, snapshot.records(), limits)?;
        let (model, nl) = model::Model::from_bundle(bundle, masters)?;
        let mut rc = rc::RcTable::new(&model, &nl, &legal, Phase::PostRoute, &rates)?;
        if rc.routed_nets == 0 {
            return Err(Error::Invalid(
                "post-route repair needs extracted parasitics".into(),
            ));
        }
        report.routed_nets_used = rc.routed_nets;
        let mut timing = Timing::new_with_device(nl, libs, sdc, &mut rc, limits, device, true)?;
        let mut checks = Checks::new(timing.view().keys, timing.view().corners, 1.)?;
        report.before = checks.corners.clone();
        let estimate = Estimate {
            model: &model,
            legal: &legal,
            rates: &rates,
        };
        let mut remaining = limits.max_candidates_per_pass.min(32);
        while swaps.len() < limits.max_iterations.min(8) && remaining > 0 {
            let mut accepted = false;
            for (instance, cell, up) in proposals(
                &timing,
                &checks,
                &estimate,
                &choices,
                &swaps,
                request.operations,
                remaining,
            )? {
                remaining -= 1;
                let edit = Edit::Resize {
                    instance: instance.clone(),
                    cell: cell.clone(),
                };
                if timing.try_batch(
                    &estimate,
                    &mut rc,
                    &[edit],
                    None,
                    &mut checks,
                    |_| true,
                    None,
                    |_, before, trial, only| {
                        only.is_none()
                            && trial.inspect(before, 1., false, |a, b, _| {
                                safe(a, b, request.operations)
                            })
                    },
                )? {
                    swaps.insert(names::unescape(&instance), cell);
                    report.transforms.upsized += usize::from(up);
                    report.transforms.downsized += usize::from(!up);
                    accepted = true;
                    break;
                }
            }
            if !accepted {
                break;
            }
        }
        report.iterations = swaps.len();
        report.after = checks.corners;
        report.forward_nodes_evaluated = timing.forward_nodes();
        report.transforms.session = timing.profile;
    }
    report.new_rev = commit_routed(session, &swaps, connectivity)?.revision;
    report.wall_ms = start.elapsed().as_secs_f64() * 1000.;
    Ok(report)
}

#[test]
fn routed_acceptance_requires_gain_without_new_or_deeper_violations() {
    use ruststa::engine::limits::LimitKind;
    let key = SessionNodeKey::PortBit(0);
    let mut before = Checks::default();
    before.setup.insert((0, key), -0.1);
    before.hold.insert((2, key), 0.05);
    let drv = (1, key, LimitKind::MaxTransition);
    before.drvs.insert(drv, -0.01);
    let ok = |trial: &Checks| safe(&before, trial, Operations::default());
    assert!(!ok(&before));
    let mut trial = before.clone();
    trial.setup.insert((0, key), 0.1);
    assert!(ok(&trial));
    trial.hold.insert((2, key), -0.001);
    assert!(!ok(&trial));
    trial.hold.clear();
    assert!(!ok(&trial));
    trial.hold.clone_from(&before.hold);
    trial.drvs.insert(drv, -0.02);
    assert!(!ok(&trial));
    trial.drvs.clear();
    assert!(ok(&trial));
    trial
        .drvs
        .insert((2, key, LimitKind::MaxCapacitance), -0.001);
    assert!(!ok(&trial));
}
