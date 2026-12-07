//! Optional two-stage pin access for verified additive diode ECOs.
use super::{NetRoute, Plan, PriorRoutes, RawPlan, Router, Terminal, budget, invalid, trace};
use crate::routing::{Blockage, LayerRect, expand};
use crate::{Rect, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(super) struct CachedStableEscapes {
    graph_len: usize,
    obstacles_len: usize,
    entries: HashMap<u32, (u32, Box<[LayerRect]>, RawPlan)>,
}

const MAX_ADDED_PINS: usize = 1_024;
const MAX_UNCHANGED_NETS: usize = 250_000;
const MAX_PROJECTION_RECORDS: usize = 4_000_000;
const MAX_PROJECTION_SHAPES: usize = 8_000_000;
// Include temporary slot handles, owned shapes, vector capacity and indexing
// slack. The spatial index still enforces its ordinary shape and bin caps.
const PROJECTION_BYTES_PER_SHAPE: u64 = 112;

pub(super) fn charge(router: &mut Router<'_>, work: usize) -> Result<()> {
    router.spatial.work = router
        .spatial
        .work
        .checked_add(work)
        .filter(|&used| used <= router.limits.max_comparisons)
        .ok_or_else(|| budget("prior escape preservation comparison limit"))?;
    Ok(())
}

pub(super) fn reserve<'a>(
    router: &mut Router<'a>,
    groups: &BTreeMap<u32, Vec<&'a Terminal>>,
    terminals: &[&'a Terminal],
    prior: &PriorRoutes,
    base_bytes: u64,
) -> Result<(HashMap<u32, Plan>, BTreeMap<u32, NetRoute>)> {
    let started = std::time::Instant::now();
    if prior.preserve_escape_pins.len() > MAX_ADDED_PINS {
        return Err(budget("prior escape preservation added-pin limit"));
    }
    let (added, stable): (Vec<_>, Vec<_>) = terminals
        .iter()
        .copied()
        .partition(|t| prior.preserve_escape_pins.contains(&t.pin));
    if added.len() != prior.preserve_escape_pins.len() || added.iter().any(|t| t.driver) {
        return Err(invalid(
            "prior escape preservation needs verified added input terminals",
        ));
    }
    let affected: BTreeSet<_> = added.iter().map(|t| t.net).collect();
    if affected.is_empty() || affected.iter().any(|net| !prior.nets.contains_key(net)) {
        return Err(invalid(
            "prior escape preservation needs verified additions on offered nets",
        ));
    }
    charge(router, terminals.len().saturating_add(prior.nets.len()))?;
    let mut unchanged = Vec::new();
    for &net in prior
        .nets
        .keys()
        .filter(|net| groups.contains_key(net) && !affected.contains(net))
    {
        if unchanged.len() == MAX_UNCHANGED_NETS {
            return Err(budget("prior escape preservation unchanged-net limit"));
        }
        unchanged.push(net);
    }
    let mut records = 0usize;
    let mut shapes = 0usize;
    for net in &unchanged {
        let (wires, vias) = &prior.nets[net];
        records = records
            .saturating_add(wires.len())
            .saturating_add(vias.len());
        if records > MAX_PROJECTION_RECORDS.min(router.limits.max_segments) {
            return Err(budget("prior escape preservation projected records"));
        }
        shapes = shapes.saturating_add(wires.len());
        for via in vias {
            let template = router
                .input
                .vias
                .get(via.kind as usize)
                .ok_or_else(|| invalid("prior escape preservation via kind"))?;
            shapes = shapes.saturating_add(template.shapes.len());
        }
        if shapes > MAX_PROJECTION_SHAPES {
            return Err(budget("prior escape preservation projected shapes"));
        }
    }
    charge(router, records)?;
    let extra_bytes = (shapes as u64)
        .saturating_mul(PROJECTION_BYTES_PER_SHAPE)
        .saturating_add((terminals.len() as u64).saturating_mul(16));
    if base_bytes.saturating_add(extra_bytes) > router.plan.memory_mib.saturating_mul(1 << 20) {
        return Err(budget("prior escape preservation memory estimate"));
    }

    // Fast path when prior pin-access points are available: import every
    // unchanged net that still clears the new diode obstacles directly into
    // `router.spatial` FIRST, then reserve escapes ONLY for the affected nets
    // and the tiny handful of unchanged nets displaced by a diode cell or
    // blocking a needed pin's escape. This avoids redundant escape search and
    // projection on >99% of nets while preserving exact spacing against all
    // pre-routed geometry.
    if !prior.access.is_empty() {
        let access_layer = router.input.access_layer;
        let mut plans: HashMap<u32, Plan> = HashMap::with_capacity(terminals.len());
        let mut pre_routed: BTreeMap<u32, NetRoute> = BTreeMap::new();
        let mut probe_plans: HashMap<u32, Plan> = HashMap::new();
        for &net in &unchanged {
            let (wires, vias) = &prior.nets[&net];
            let terms = &groups[&net];
            probe_plans.clear();
            let mut all_ok = true;
            for &t in terms {
                let Some(acc) = prior.access.get(&t.pin).filter(|a| a.net == t.net) else {
                    all_ok = false;
                    break;
                };
                // Find the closest on-graph node on this net's prior route to
                // `acc.at` (routes.access stores the pin start point, while
                // Plan.top is the on-graph landing point on a routing layer).
                let mut top_node: Option<(u8, u64, u32)> = None;
                let mut consider_node = |layer: u32, node: u32, pt: [i64; 2]| {
                    let rank = u8::from(layer != access_layer);
                    let dist = pt[0].abs_diff(acc.at[0]) + pt[1].abs_diff(acc.at[1]);
                    if top_node.is_none_or(|b| (rank, dist, node) < b) {
                        top_node = Some((rank, dist, node));
                    }
                };
                let mut consider_pt = |layer: u32, pt: [i64; 2]| {
                    if let Some(&slot) = router.graph.slot.get(&layer)
                        && let Some(node) = router.graph.find(slot, pt)
                    {
                        consider_node(layer, node, pt);
                    }
                };
                consider_pt(acc.layer, acc.at);
                for v in vias {
                    let vt = &router.input.vias[v.kind as usize];
                    consider_pt(vt.upper, v.at);
                    consider_pt(vt.lower, v.at);
                }
                for w in wires {
                    if let Some(&slot) = router.graph.slot.get(&w.layer)
                        && let Some((node, pt)) = router
                            .graph
                            .nearest_on_segment(slot, w.start, w.end, acc.at)
                    {
                        consider_node(w.layer, node, pt);
                    }
                }
                let Some((_, _, top)) = top_node else {
                    all_ok = false;
                    break;
                };
                probe_plans.insert(
                    t.pin,
                    Plan {
                        access: acc.clone(),
                        top,
                        top_via: false,
                        portal_shapes: 0,
                        wires: Box::new([]),
                        vias: Box::new([]),
                        shapes: Box::new([]),
                        prior_backed: true,
                    },
                );
            }
            if all_ok && let Some(route) = router.import_prior(net, terms, &probe_plans, prior)? {
                pre_routed.insert(net, route);
                for (pin, plan) in probe_plans.drain() {
                    plans.insert(pin, plan);
                }
            }
        }
        let mut needed_terminals: Vec<&Terminal> = groups
            .iter()
            .filter(|(net, _)| !pre_routed.contains_key(net))
            .flat_map(|(_, terms)| terms.iter().copied())
            .collect();
        let mut ripped_pre_routed = 0usize;
        let mut attempts = 0usize;
        const MAX_BLOCKER_RIPS: usize = 16;
        let prev_skip_portals = router.skip_portals;
        router.skip_portals = true;
        let reserve_res: Result<()> = (|| {
            loop {
                if needed_terminals.is_empty() {
                    break;
                }
                let retained_records = plans.values().fold(0usize, |count, plan| {
                    count
                        .saturating_add(plan.wires.len())
                        .saturating_add(plan.vias.len())
                });
                match router.reserve_after(&needed_terminals, retained_records) {
                    Ok(extra) => {
                        plans.extend(extra);
                        break;
                    }
                    Err(err @ crate::Error::PinAccess { region, .. })
                        if attempts < MAX_BLOCKER_RIPS =>
                    {
                        attempts += 1;
                        let mut blockers = Vec::new();
                        for mult in [6i64, 12i64] {
                            let halo = expand(region, router.input.step.saturating_mul(mult))?;
                            let hits_halo = |r: Rect| -> bool {
                                r.lx <= halo.ux
                                    && halo.lx <= r.ux
                                    && r.ly <= halo.uy
                                    && halo.ly <= r.uy
                            };
                            blockers = pre_routed
                                .iter()
                                .filter(|(_, route)| {
                                    route.wires.iter().any(|w| {
                                        hits_halo(Rect {
                                            lx: w.start[0].min(w.end[0]),
                                            ly: w.start[1].min(w.end[1]),
                                            ux: w.start[0].max(w.end[0]),
                                            uy: w.start[1].max(w.end[1]),
                                        })
                                    }) || route.vias.iter().any(|v| {
                                        hits_halo(Rect {
                                            lx: v.at[0],
                                            ly: v.at[1],
                                            ux: v.at[0],
                                            uy: v.at[1],
                                        })
                                    })
                                })
                                .map(|(&net, _)| net)
                                .collect();
                            if !blockers.is_empty() {
                                break;
                            }
                        }
                        if blockers.is_empty() {
                            return Err(err);
                        }
                        for bnet in blockers {
                            if let Some(old) = pre_routed.remove(&bnet) {
                                charge(router, old.shapes.len())?;
                                for slot in old.shapes {
                                    router.spatial.remove(slot);
                                }
                                ripped_pre_routed += 1;
                            }
                            for &t in &groups[&bnet] {
                                plans.remove(&t.pin);
                                needed_terminals.push(t);
                            }
                        }
                        router.spatial.compact_dead()?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })();
        router.skip_portals = prev_skip_portals;
        reserve_res?;
        router.guard("prior escape preservation cleanup")?;
        trace(
            "prior escape preservation",
            started,
            format_args!(
                "fast path: staged {} added pins, pre_routed {} nets, reserved {} terminals, ripped {ripped_pre_routed} blocking prior nets",
                added.len(),
                pre_routed.len(),
                needed_terminals.len(),
            ),
        );
        return Ok((plans, pre_routed));
    }
    let pre_routed: BTreeMap<u32, NetRoute> = BTreeMap::new();
    let project_nets = unchanged;
    let mut plans: HashMap<u32, Plan> = if let Some(cache) = &prior.escape_cache {
        let cached_snapshot = cache.0.lock().ok().and_then(|guard| {
            let entry = guard.as_ref()?;
            if entry.graph_len != router.graph.len
                || entry.obstacles_len != router.input.obstacles.len()
            {
                return None;
            }
            let mut hits = Vec::with_capacity(stable.len());
            let mut misses = Vec::new();
            for &t in &stable {
                if let Some((net, shapes, raw)) = entry.entries.get(&t.pin)
                    && *net == t.net
                    && shapes.as_ref() == t.shapes.as_slice()
                {
                    hits.push((t.pin, raw.clone()));
                } else {
                    misses.push(t);
                }
            }
            if hits.is_empty() {
                None
            } else {
                Some((hits, misses))
            }
        });
        if let Some((hits, misses)) = cached_snapshot {
            let mut plans = HashMap::with_capacity(stable.len());
            let mut retained = 0usize;
            for (pin, raw) in hits {
                let plan = router.commit_raw_plan(raw)?;
                retained = retained
                    .saturating_add(plan.wires.len())
                    .saturating_add(plan.vias.len());
                plans.insert(pin, plan);
            }
            if !misses.is_empty() {
                let extra = router.reserve_after(&misses, retained)?;
                if let Ok(mut guard) = cache.0.lock()
                    && let Some(entry) = guard.as_mut()
                {
                    for &t in &misses {
                        if let Some(plan) = extra.get(&t.pin)
                            && let Some(raw) = snapshot_plan(router, plan)
                        {
                            entry
                                .entries
                                .insert(t.pin, (t.net, t.shapes.clone().into_boxed_slice(), raw));
                        }
                    }
                }
                plans.extend(extra);
            }
            plans
        } else {
            let plans = router.reserve(&stable)?;
            if let Ok(mut guard) = cache.0.lock() {
                let mut entries = HashMap::with_capacity(stable.len());
                for &t in &stable {
                    if let Some(plan) = plans.get(&t.pin)
                        && let Some(raw) = snapshot_plan(router, plan)
                    {
                        entries.insert(t.pin, (t.net, t.shapes.clone().into_boxed_slice(), raw));
                    }
                }
                *guard = Some(CachedStableEscapes {
                    graph_len: router.graph.len,
                    obstacles_len: router.input.obstacles.len(),
                    entries,
                });
            }
            plans
        }
    } else {
        router.reserve(&stable)?
    };
    router.guard("prior escape preservation initial access")?;
    let retained_records = plans.values().fold(0usize, |count, plan| {
        count
            .saturating_add(plan.wires.len())
            .saturating_add(plan.vias.len())
    });
    // Determine which previously unchanged nets near the added pins can still
    // be imported with only the original terminals reserved.
    let stable_routes = project(router, groups, &plans, prior, &project_nets, shapes)?;
    let stable_admits = stable_routes.nets;
    retire(router, stable_routes.slots)?;

    plans.extend(router.reserve_after(&added, retained_records)?);
    let first_attempt = project(router, groups, &plans, prior, &stable_admits, shapes)?;
    let stable_count = stable_admits.len();
    let unprotected_count = first_attempt.nets.len();
    let checks_per_net = unprotected_count.checked_ilog2().unwrap_or(0) as usize + 1;
    charge(router, stable_count.saturating_mul(checks_per_net))?;
    let lost: Vec<_> = stable_admits
        .into_iter()
        .filter(|net| first_attempt.nets.binary_search(net).is_err())
        .collect();
    let mut protected_shapes = 0;
    if lost.is_empty() {
        retire(router, first_attempt.slots)?;
    } else {
        // Remove only the fresh pins' first attempt. Their old peers stay
        // fixed, even if a later pin requests access repair.
        for terminal in &added {
            let plan = plans
                .remove(&terminal.pin)
                .ok_or_else(|| invalid("prior escape preservation missing fresh plan"))?;
            charge(router, plan.shapes.len())?;
            for slot in plan.shapes {
                router.spatial.remove(slot);
            }
        }
        retire(router, first_attempt.slots)?;
        let protected = project(router, groups, &plans, prior, &lost, shapes)?;
        if protected.nets != lost {
            return Err(invalid(
                "prior escape preservation changed a stable route admission",
            ));
        }
        protected_shapes = protected.slots.len();
        plans.extend(router.reserve_after(&added, retained_records)?);
        retire(router, protected.slots)?;
    }
    router.guard("prior escape preservation cleanup")?;
    trace(
        "prior escape preservation",
        started,
        format_args!(
            "staged {} added pins, {stable_count} prior nets before new pins, {unprotected_count} after unprotected access, protected {} prior nets {protected_shapes} shapes",
            added.len(),
            lost.len(),
        ),
    );
    Ok((plans, pre_routed))
}

struct Projection {
    nets: Vec<u32>,
    slots: Vec<usize>,
}

fn project(
    router: &mut Router<'_>,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    prior: &PriorRoutes,
    selected: &[u32],
    max_shapes: usize,
) -> Result<Projection> {
    if selected.is_empty() {
        return Ok(Projection {
            nets: Vec::new(),
            slots: Vec::new(),
        });
    }
    charge(router, plans.len().saturating_add(selected.len()))?;
    // Match the normal prior import, which sees these search envelopes
    // unless the routing plan drops them before detailed routing.
    let portals: Vec<_> = if router.plan.qor.as_ref().is_some_and(|q| q.drop_portals) {
        plans
            .values()
            .flat_map(|plan| {
                plan.shapes
                    .iter()
                    .rev()
                    .take(usize::from(plan.portal_shapes))
                    .copied()
            })
            .collect()
    } else {
        Vec::new()
    };
    charge(router, portals.len().saturating_mul(2))?;
    for &slot in &portals {
        router.spatial.remove(slot);
    }
    let mut out = Projection {
        nets: Vec::with_capacity(selected.len()),
        slots: Vec::new(),
    };
    let report = router.prior_rejects.take();
    for &net in selected {
        if let Some(route) = router.import_prior(net, &groups[&net], plans, prior)? {
            out.nets.push(net);
            if out.slots.len().saturating_add(route.shapes.len()) > max_shapes {
                return Err(budget("prior escape preservation projected shape slots"));
            }
            out.slots.extend(route.shapes);
        }
    }
    router.prior_rejects = report;
    for slot in portals {
        router.spatial.restore(slot)?;
    }
    router.guard("prior escape preservation temporary routes")?;
    Ok(out)
}

fn retire(router: &mut Router<'_>, slots: Vec<usize>) -> Result<()> {
    charge(router, slots.len())?;
    for slot in slots {
        router.spatial.remove(slot);
    }
    // Reclaim removed bins and let later searches reuse retired slots. Live
    // escape and portal handles keep their original IDs.
    let (_, entries, allocated_shapes, _) = router.spatial.footprint();
    charge(router, entries.saturating_add(allocated_shapes))?;
    router.spatial.compact_dead()
}

fn snapshot_plan(router: &Router<'_>, plan: &Plan) -> Option<RawPlan> {
    let mut blockages: Vec<Blockage> = Vec::with_capacity(plan.shapes.len());
    for &slot in &plan.shapes {
        blockages.push(router.spatial.blockage(slot)?);
    }
    Some(RawPlan {
        access: plan.access.clone(),
        top: plan.top,
        top_via: plan.top_via,
        portal_shapes: plan.portal_shapes,
        wires: plan.wires.clone(),
        vias: plan.vias.clone(),
        blockages,
    })
}
