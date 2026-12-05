// SPDX-License-Identifier: Apache-2.0
use super::{Findings, Session, account, bundle, fail, route_state};
use crate::antenna::{PinAntennaKind, Prepared, charge_work, terminal_info};
use crate::geometry::ResourceLimits;
use crate::{Error, Metadata, Result, pdk::PhysicalBundle, physical, routing};
use rustroad_core::connectivity::{Direction, Master, PinOwner, PinUse};
use rustroad_core::routing::{self as core_routing, PriorRoutes, RouteInput};
use rustroad_core::{Cell, Limits, Orientation, Placed};
use rustroad_formats::eco::{self, DiodeCell, EcoCells, EcoLimits, EcoOp, EcoPlan};
use rustroad_formats::verilog::VerilogLimits;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Diode {
    master: Master,
    pin: String,
}

impl Diode {
    pub(super) fn load(
        session: &Session,
        prep: &Prepared,
        name: &str,
        required: bool,
    ) -> Result<Option<Self>> {
        let mut catalog =
            crate::resize::read_catalog_from(&session.metadata, &BTreeSet::from([name]), false)?;
        let Some(master) = catalog.masters.remove(name) else {
            return if required {
                Err(fail(
                    "ANTENNA_DIODE",
                    format!("no row-compatible master {name} in the imported LEF"),
                ))
            } else {
                Ok(None)
            };
        };
        let signal: Vec<_> = master
            .pins
            .iter()
            .filter(|pin| !pin.use_.is_supply())
            .collect();
        let [pin] = signal.as_slice() else {
            return Err(fail(
                "ANTENNA_DIODE",
                format!("{name} must have one signal pin"),
            ));
        };
        if pin.direction != Some(Direction::Input)
            || pin.use_ != PinUse::Signal
            || !prep
                .pin_area
                .get(name)
                .and_then(|pins| pins.get(&pin.name))
                .is_some_and(|area| {
                    area.diffusion > 0 || area.at(PinAntennaKind::DiffArea, usize::MAX, true) > 0
                })
        {
            return Err(fail(
                "ANTENNA_DIODE",
                format!(
                    "{name}/{} lacks a diode input with LEF diffusion area",
                    pin.name
                ),
            ));
        }
        let pin = pin.name.clone();
        Ok(Some(Self { master, pin }))
    }
}

struct Slot {
    lo: i64,
    hi: i64,
    y: i64,
    orientation: Orientation,
}

fn free_slots(
    session: &Session,
    fillers: &BTreeSet<&str>,
    gap: i64,
    resources: &ResourceLimits,
) -> Result<Vec<Slot>> {
    let design = &session.metadata.design;
    let open = match physical::free_intervals(design, bundle(&session.metadata)?) {
        Ok(open) => open,
        Err(Error::Design(rustroad_core::Error::Capacity(_))) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let orientations: BTreeMap<_, _> = design
        .rows
        .iter()
        .map(|row| (row.y, row.orientation))
        .collect();
    let mut occupied = BTreeMap::<i64, Vec<(i64, i64)>>::new();
    for (spec, cell) in design.cells.iter().zip(&session.placed) {
        if spec.fixed.is_none() && !fillers.contains(spec.name.as_str()) {
            occupied.entry(cell.y).or_default().push((
                cell.x
                    .checked_sub(gap)
                    .ok_or_else(|| fail("ANTENNA_DIODE", "placed cell clearance overflow"))?,
                cell.x
                    .checked_add(cell.width)
                    .and_then(|x| x.checked_add(gap))
                    .ok_or_else(|| fail("ANTENNA_DIODE", "placed cell extent overflow"))?,
            ));
        }
    }
    for intervals in occupied.values_mut() {
        intervals.sort_unstable();
    }
    let mut slots = Vec::new();
    for row in open {
        let mut cursor = row.lx;
        let intervals = occupied.get(&row.y).map_or(&[][..], Vec::as_slice);
        let first = intervals.partition_point(|&(_, end)| end <= row.lx);
        let last = intervals.partition_point(|&(start, _)| start < row.ux);
        for (start, end) in intervals[first..last]
            .iter()
            .copied()
            .chain([(row.ux, row.ux)])
        {
            if cursor < start {
                if slots.len() == resources.max_anchors {
                    return Err(Error::Budget(
                        "ANTENNA_DIODE: placement interval limit".into(),
                    ));
                }
                slots.push(Slot {
                    lo: cursor,
                    hi: start,
                    y: row.y,
                    orientation: *orientations
                        .get(&row.y)
                        .ok_or_else(|| fail("ANTENNA_DIODE", "placement interval has no row"))?,
                });
            }
            cursor = cursor.max(end);
        }
    }
    Ok(slots)
}

#[allow(clippy::too_many_arguments)]
fn place_at(
    slots: &mut Vec<Slot>,
    anchor: [i64; 2],
    diode: &Diode,
    site_width: i64,
    gap: i64,
    dbu: u32,
    work: &mut usize,
    limits: &ResourceLimits,
) -> Result<Option<[i64; 2]>> {
    charge_work(work, slots.len(), limits.max_work)?;
    let width = diode.master.size[0];
    let can_flip = diode.master.symmetry.iter().any(|symmetry| symmetry == "X");
    let mut best = None;
    for (index, slot) in slots.iter().enumerate() {
        if slot.hi - slot.lo < width || (slot.orientation == Orientation::FS && !can_flip) {
            continue;
        }
        let left = anchor[0]
            .saturating_sub(width / 2)
            .clamp(slot.lo, slot.hi - width);
        let floor = slot.lo + (left - slot.lo).div_euclid(site_width) * site_width;
        let ceil = (floor + site_width).min(slot.hi - width);
        for x in [floor, ceil] {
            let distance = (x + width / 2).abs_diff(anchor[0]) + slot.y.abs_diff(anchor[1]);
            // Prefer a nearby receiver's fabrication component.
            let key = (distance, slot.y, x, index);
            if distance <= 16 * u64::from(dbu) && best.is_none_or(|old| key < old) {
                best = Some(key);
            }
        }
    }
    let Some((_, y, x, index)) = best else {
        return Ok(None);
    };
    let mut slot = slots.swap_remove(index);
    if slot.lo < x - gap {
        slots.push(Slot {
            hi: x - gap,
            ..slot
        });
    }
    if x + width + gap < slot.hi {
        slot.lo = x + width + gap;
        slots.push(slot);
    }
    if slots.len() > limits.max_anchors {
        return Err(Error::Budget(
            "ANTENNA_DIODE: placement interval limit".into(),
        ));
    }
    Ok(Some([x, y]))
}

struct Target<'a> {
    net: &'a str,
    anchor: [i64; 2],
    stage: usize,
    severity: f64,
}

fn targets<'a>(
    session: &Session,
    prep: &Prepared,
    findings: &'a Findings,
) -> Result<Vec<Target<'a>>> {
    let model = session.model()?;
    let design = &session.metadata.design;
    let mut targets = Vec::new();
    let rank: BTreeMap<_, _> = prep
        .input
        .layers
        .iter()
        .enumerate()
        .map(|(id, l)| (l.name.as_str(), prep.positions[id]))
        .collect();
    for (net, rows) in &findings.rows {
        if findings.protected.contains(net) {
            continue;
        }
        let mut by_pin = BTreeMap::new();
        for row in rows {
            // A diode placed outside the cell cannot protect an earlier pin-contact process stage.
            let Some(&stage) = rank.get(row.layer.as_str()) else {
                continue;
            };
            for name in &row.gates {
                let score = row.ratio / row.effective_limit;
                by_pin
                    .entry(name.as_str())
                    .and_modify(|old: &mut (usize, f64)| {
                        if (stage, -score) < (old.0, -old.1) {
                            *old = (stage, score);
                        }
                    })
                    .or_insert((stage, score));
            }
        }
        let id = findings.net_ids[net];
        let target = session
            .index
            .terminals(id)
            .iter()
            .filter_map(|&terminal| {
                let terminal = terminal as usize;
                let t = &prep.input.terminals[terminal];
                let PinOwner::Instance {
                    instance,
                    terminal: pin,
                } = model.pins[t.pin as usize].owner
                else {
                    return None;
                };
                let master = &model.masters[model.instance_masters[instance as usize] as usize];
                let pin = &master.pins[pin as usize];
                if pin.direction != Some(Direction::Input)
                    || pin.use_ != PinUse::Signal
                    || !master
                        .class
                        .as_deref()
                        .is_some_and(|class| class.split_whitespace().next() == Some("CORE"))
                    || master
                        .class
                        .as_deref()
                        .is_some_and(|class| class.split_whitespace().any(|c| c == "ANTENNACELL"))
                {
                    return None;
                }
                let (label, _, _, _) = terminal_info(prep, design, model, terminal, None);
                let &(stage, severity) = by_pin.get(label.as_str())?;
                let shape = t
                    .shapes
                    .iter()
                    .filter(|s| prep.positions[s.layer as usize] <= stage)
                    .min_by_key(|s| (prep.positions[s.layer as usize], s.rect.lx, s.rect.ly))?;
                let r = shape.rect;
                Some((
                    stage,
                    severity,
                    label,
                    [r.lx.midpoint(r.ux), r.ly.midpoint(r.uy)],
                ))
            })
            .min_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| b.1.total_cmp(&a.1))
                    .then(a.2.cmp(&b.2))
            });
        if let Some((stage, severity, _, anchor)) = target {
            targets.push(Target {
                net,
                anchor,
                stage,
                severity,
            });
        }
    }
    targets.sort_by(|a, b| {
        a.stage
            .cmp(&b.stage)
            .then_with(|| b.severity.total_cmp(&a.severity))
            .then(a.net.cmp(b.net))
    });
    Ok(targets)
}

pub(super) struct DiodeTrial {
    pub metadata: Metadata,
    pub placed: Vec<Placed>,
    pub count: usize,
    pub nets: Vec<String>,
}

fn prior_routes(
    old: &PhysicalBundle,
    trial: &PhysicalBundle,
    input: &RouteInput,
    routes: &core_routing::Routes,
    first_diode: usize,
) -> PriorRoutes {
    let new_ids: BTreeMap<_, _> = trial
        .connectivity
        .nets
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.as_str(), i as u32))
        .collect();
    let map: BTreeMap<_, _> = old
        .connectivity
        .nets
        .iter()
        .enumerate()
        .filter_map(|(i, n)| new_ids.get(n.name.as_str()).map(|&id| (i as u32, id)))
        .collect();
    let mut prior = PriorRoutes::default();
    for w in &routes.wires {
        if let Some(&net) = map.get(&w.net) {
            prior
                .nets
                .entry(net)
                .or_default()
                .0
                .push(core_routing::Wire { net, ..w.clone() });
        }
    }
    for v in &routes.vias {
        if let Some(&net) = map.get(&v.net) {
            prior
                .nets
                .entry(net)
                .or_default()
                .1
                .push(core_routing::Via { net, ..v.clone() });
        }
    }
    prior.preserve_escape_pins = input
        .terminals
        .iter()
        .filter_map(|t| match trial.connectivity.pins[t.pin as usize].owner {
            PinOwner::Instance { instance, .. } if instance as usize >= first_diode => Some(t.pin),
            _ => None,
        })
        .collect();
    prior
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_insert(
    session: &Session,
    prep: &Prepared,
    findings: &Findings,
    diode: &Diode,
    limits: &Limits,
    resources: &ResourceLimits,
    count_limit: usize,
    denied: &mut BTreeSet<String>,
    total_work: &mut usize,
) -> Result<Option<DiodeTrial>> {
    let old = bundle(&session.metadata)?;
    let route = route_state(&session.metadata)?;
    let track = route.config.track_router.as_ref();
    let targets = targets(session, prep, findings)?;
    if targets.is_empty() {
        return Ok(None);
    }
    let fillers: BTreeSet<_> = old.generated_fillers.iter().map(String::as_str).collect();
    let rows = rustroad_core::fixed::row_segments(&session.metadata.design, resources.max_work)?;
    let d = &session.metadata.design;
    let config = old
        .config
        .as_ref()
        .ok_or_else(|| fail("ANTENNA_DIODE", "physical configuration required"))?;
    let gap = d
        .site
        .width
        .checked_mul(i64::from(config.cell_spacing_sites))
        .ok_or_else(|| fail("ANTENNA_DIODE", "placement clearance overflow"))?;
    let mut slots = free_slots(session, &fillers, gap, resources)?;
    let mut work = 0;
    let mut operations = Vec::new();
    let mut positions = Vec::new();
    let mut nets = Vec::new();
    let prefix = "rr_antenna_diode_";
    let mut sequence = eco::next_sequence(&old.netlist, prefix);
    for target in targets {
        if denied.contains(target.net) {
            continue;
        }
        let Some([x, y]) = place_at(
            &mut slots,
            target.anchor,
            diode,
            d.site.width,
            gap,
            d.units_per_micron,
            &mut work,
            resources,
        )?
        else {
            continue;
        };
        let name = format!("{prefix}{sequence}");
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| Error::Budget("ANTENNA_DIODE: instance sequence".into()))?;
        operations.push(EcoOp::InsertDiode {
            cell: diode.master.name.clone(),
            instance: name.clone(),
            net: target.net.into(),
        });
        positions.push((name, x, y));
        nets.push(target.net.to_owned());
        if operations.len() == count_limit {
            break;
        }
    }
    account(total_work, work)?;
    if operations.is_empty() {
        return Ok(None);
    }
    let eco_cells = EcoCells {
        diodes: vec![DiodeCell {
            name: diode.master.name.clone(),
            pin: diode.pin.clone(),
        }],
        ..EcoCells::default()
    };
    let plan = EcoPlan {
        schema: eco::ECO_PLAN_SCHEMA.into(),
        module: old.netlist.module.clone(),
        operations,
    };
    let held_workspace =
        routing::revision_bytes(&session.path, &session.base_revision)?.saturating_mul(2);
    if held_workspace.saturating_mul(core_routing::WORKSPACE_LOAD_FACTOR)
        > track
            .map_or(2048, |track| track.memory_mib)
            .saturating_mul(1 << 20)
    {
        return Err(Error::Budget(
            "ANTENNA_DIODE: base and trial snapshots exceed the router memory allowance".into(),
        ));
    }
    let mut trial = session.metadata.clone();
    let trial_bundle = trial
        .physical
        .as_mut()
        .ok_or_else(|| fail("NO_PHYSICAL", "missing diode trial state"))?;
    let verilog_limits = VerilogLimits {
        max_instances: limits.max_cells,
        max_nets: resources.max_shapes,
        max_connections: resources.max_shapes,
        max_expr_nodes: resources.max_work,
        ..VerilogLimits::default()
    };
    trial_bundle
        .netlist
        .instances
        .retain(|i| !fillers.contains(i.name.as_str()));
    let (netlist, _) = eco::apply(
        &trial_bundle.netlist,
        &plan,
        &eco_cells,
        &EcoLimits::default(),
        &verilog_limits,
    )
    .map_err(|error| fail("ANTENNA_DIODE", error))?;
    trial_bundle.netlist = netlist;
    if !trial_bundle
        .connectivity
        .masters
        .iter()
        .any(|m| m.name == diode.master.name)
    {
        trial_bundle.connectivity.masters.push(diode.master.clone());
    }
    let mut placed = Vec::new();
    for (cell, record) in d.cells.iter().zip(&session.placed) {
        if !fillers.contains(cell.name.as_str()) {
            placed.push(*record);
        }
    }
    trial
        .design
        .cells
        .retain(|c| !fillers.contains(c.name.as_str()));
    let first_diode = trial.design.cells.len();
    let [width, height] = diode.master.size;
    for (name, x, y) in positions {
        trial.design.cells.push(Cell {
            name,
            master: diode.master.name.clone(),
            width,
            height,
            fixed: None,
        });
        placed.push(Placed {
            id: 0,
            x,
            y,
            width,
            height,
        });
    }
    trial_bundle.generated_fillers.clear();
    trial_bundle.placement = None;
    let (placed, expansions) =
        physical::finish_placement(&mut trial.design, trial_bundle, placed, limits, &rows, 0)?;
    trial.expansions = expansions;
    let mut input = routing::build_input(
        &trial.design,
        trial_bundle,
        &placed,
        &route.config,
        route.scope,
    )?;
    let prior = track.map(|_| prior_routes(old, trial_bundle, &input, &route.routes, first_diode));
    input.held_bytes = core_routing::loaded_held_estimate(
        held_workspace,
        &input,
        rustroad_core::memory::live_bytes(),
    );
    // Reuse ordinary track-router ECO admission and hard routing checks. The
    // old layout stays available for a whole-trial rollback.
    let mut budget = route.config.limits.clone();
    budget.max_expansions = budget.max_expansions.min(resources.max_work);
    budget.max_comparisons = budget.max_comparisons.min(resources.max_work);
    account(
        total_work,
        budget.max_comparisons.saturating_add(budget.max_expansions),
    )?;
    let rejected = |error: &rustroad_core::Error| match error {
        rustroad_core::Error::PinAccess { .. } => true,
        rustroad_core::Error::Invalid(detail) => {
            detail.contains("NO_ROUTE") || detail.starts_with("ROUTING_RULE")
        }
        rustroad_core::Error::Budget(_) | rustroad_core::Error::Capacity(_) => false,
    };
    let search = match &prior {
        Some(prior) => core_routing::route_cpu_ref_with_prior(&input, &budget, prior),
        None => core_routing::route_cpu_ref(&input, &budget),
    };
    let routed = match search {
        Ok(routed) => routed,
        Err(error) if rejected(&error) => {
            if count_limit == 1 {
                denied.extend(nets);
            }
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let state = trial_bundle
        .routing
        .as_mut()
        .ok_or_else(|| fail("NO_ROUTING", "missing diode trial routing"))?;
    state.routes = routed;
    state.table = None;
    Ok(Some(DiodeTrial {
        metadata: trial,
        placed,
        count: plan.operations.len(),
        nets,
    }))
}
