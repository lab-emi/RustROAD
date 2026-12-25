// SPDX-License-Identifier: Apache-2.0
use super::{Findings, Session, account, bundle, fail, headroom, route_state};
use crate::antenna::{PinAntennaKind, Prepared, charge_work, terminal_info};
use crate::geometry::ResourceLimits;
use crate::{Error, Metadata, Result, pdk::PhysicalBundle, physical, routing};
use rustroad_core::connectivity::{Direction, Master, PinOwner, PinUse};
use rustroad_core::routing::{self as core_routing, PriorEscapeCache, PriorRoutes, RouteInput};
use rustroad_core::{Cell, Limits, Orientation, Placed};
use rustroad_formats::eco::{self, DiodeCell, EcoCells, EcoLimits, EcoOp, EcoPlan};
use rustroad_formats::verilog::VerilogLimits;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Diode {
    master: Master,
    pin: String,
    contact: [i64; 2],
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
        let contact = physical::pin_bounds(pin)
            .map_or(master.size.map(|s| s / 2), |[lx, ly, ux, uy]| {
                [lx.midpoint(ux), ly.midpoint(uy)]
            });
        let pin = pin.name.clone();
        Ok(Some(Self {
            master,
            pin,
            contact,
        }))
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

struct SiteSearch {
    anchor: [i64; 2],
    size: [i64; 2],
    contact: [i64; 2],
    can_flip: bool,
    pitch: i64,
    radius: u64,
}

impl SiteSearch {
    /// Preserve the original nearest-site preference on the first attempt.
    /// On a failed batch, exclude its first choice and measure the distance
    /// from the actual diode contact to the receiving pin on either row.
    fn nearest(&self, slots: &[Slot], exclude: Option<[i64; 2]>) -> Option<(i64, i64, usize)> {
        let [width, height] = self.size;
        let mut best = None;
        for (index, slot) in slots.iter().enumerate() {
            let flipped = slot.orientation.is_flipped_y();
            if slot.hi - slot.lo < width || (flipped && !self.can_flip) {
                continue;
            }
            let [dx, dy] = if exclude.is_some() {
                let [x, y] = self.contact;
                [x, if flipped { height - y } else { y }]
            } else {
                [width / 2, 0]
            };
            let left = self.anchor[0]
                .saturating_sub(dx)
                .clamp(slot.lo, slot.hi - width);
            let floor = slot.lo + (left - slot.lo).div_euclid(self.pitch) * self.pitch;
            let ceil = (floor + self.pitch).min(slot.hi - width);
            for x in [floor, ceil] {
                let y = slot.y;
                // Keep the original geometric admission radius on retries.
                let distance =
                    (x + width / 2).abs_diff(self.anchor[0]) + y.abs_diff(self.anchor[1]);
                if distance > self.radius || exclude == Some([x, y]) {
                    continue;
                }
                let cost = (x + dx).abs_diff(self.anchor[0]) + (y + dy).abs_diff(self.anchor[1]);
                let key = (cost, y, x, index);
                if best.is_none_or(|old| key < old) {
                    best = Some(key);
                }
            }
        }
        best.map(|(_, y, x, index)| (x, y, index))
    }
}

#[allow(clippy::too_many_arguments)]
fn place_at(
    slots: &mut Vec<Slot>,
    anchor: [i64; 2],
    diode: &Diode,
    alternate: bool,
    site_width: i64,
    gap: i64,
    dbu: u32,
    work: &mut usize,
    limits: &ResourceLimits,
) -> Result<Option<[i64; 2]>> {
    charge_work(work, slots.len(), limits.max_work)?;
    let width = diode.master.size[0];
    let search = SiteSearch {
        anchor,
        size: diode.master.size,
        contact: diode.contact,
        can_flip: diode.master.symmetry.iter().any(|symmetry| symmetry == "X"),
        pitch: site_width,
        radius: 40 * u64::from(dbu),
    };
    let Some(first) = search.nearest(slots, None) else {
        return Ok(None);
    };
    let (x, y, index) = if alternate {
        charge_work(work, slots.len(), limits.max_work)?;
        search
            .nearest(slots, Some([first.0, first.1]))
            .unwrap_or(first)
    } else {
        first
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
        let mut eligible = BTreeMap::<String, (usize, f64, [i64; 2])>::new();
        for &terminal in session.index.terminals(id) {
            let terminal = terminal as usize;
            let t = &prep.input.terminals[terminal];
            let PinOwner::Instance {
                instance,
                terminal: pin,
            } = model.pins[t.pin as usize].owner
            else {
                continue;
            };
            let master = &model.masters[model.instance_masters[instance as usize] as usize];
            let pin = &master.pins[pin as usize];
            if pin.direction != Some(Direction::Input)
                || pin.use_ != PinUse::Signal
                || !master.class.as_deref().is_some_and(|class| {
                    matches!(class.split_whitespace().next(), Some("CORE" | "BLOCK"))
                })
                || master
                    .class
                    .as_deref()
                    .is_some_and(|class| class.split_whitespace().any(|c| c == "ANTENNACELL"))
            {
                continue;
            }
            let (label, _, _, _) = terminal_info(prep, design, model, terminal, None);
            let Some(&(stage, severity)) = by_pin.get(label.as_str()) else {
                continue;
            };
            let Some(shape) = t
                .shapes
                .iter()
                .filter(|s| prep.positions[s.layer as usize] <= stage)
                .min_by_key(|s| (prep.positions[s.layer as usize], s.rect.lx, s.rect.ly))
            else {
                continue;
            };
            let r = shape.rect;
            eligible.insert(
                label,
                (stage, severity, [r.lx.midpoint(r.ux), r.ly.midpoint(r.uy)]),
            );
        }
        if eligible.is_empty() {
            continue;
        }
        // Emit one diode target per disjoint violated gate island so multi-island
        // nets converge in one trial instead of sequential single-diode rounds.
        let mut row_order: Vec<(usize, f64, usize)> = rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                let &stage = rank.get(row.layer.as_str())?;
                Some((stage, row.ratio / row.effective_limit, idx))
            })
            .collect();
        row_order.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then(a.2.cmp(&b.2))
        });
        let mut covered_gates = BTreeSet::<&str>::new();
        for (_, row_sev, idx) in row_order {
            let row = &rows[idx];
            if row.gates.iter().any(|g| covered_gates.contains(g.as_str())) {
                continue;
            }
            let mut candidates: Vec<_> = row
                .gates
                .iter()
                .filter_map(|g| {
                    eligible
                        .get(g.as_str())
                        .map(|&(stage, severity, anchor)| (stage, severity, g.as_str(), anchor))
                })
                .collect();
            candidates.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| b.1.total_cmp(&a.1))
                    .then(a.2.cmp(b.2))
            });
            let take = if row_sev >= 1.8 { 2 } else { 1 };
            if !candidates.is_empty() {
                for &(stage, severity, _, anchor) in candidates.iter().take(take) {
                    targets.push(Target {
                        net,
                        anchor,
                        stage,
                        severity,
                    });
                }
                for g in &row.gates {
                    covered_gates.insert(g.as_str());
                }
            }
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
    pub input: RouteInput,
    pub count: usize,
    pub nets: Vec<String>,
}

// A rail tie also has a router-only pseudo-driver after the real pin
// table. Its revision-local escape cannot belong to an inserted diode.
fn diode_escape_pin(
    pins: &[rustroad_core::connectivity::Connection],
    pin: u32,
    first_diode: usize,
) -> Option<u32> {
    match pins.get(pin as usize)?.owner {
        PinOwner::Instance { instance, .. } if instance as usize >= first_diode => Some(pin),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn prior_routes(
    old_design: &rustroad_core::Design,
    old: &PhysicalBundle,
    trial_design: &rustroad_core::Design,
    trial: &PhysicalBundle,
    input: &RouteInput,
    routes: &core_routing::Routes,
    first_diode: usize,
    escape_cache: Option<PriorEscapeCache>,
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
    fn pin_key<'a>(
        design: &'a rustroad_core::Design,
        conn: &'a rustroad_core::connectivity::ConnectedDesign,
        pin: u32,
    ) -> Option<(bool, &'a str, u32)> {
        match conn.pins.get(pin as usize)?.owner {
            PinOwner::Instance { instance, terminal } => Some((
                false,
                design.cells.get(instance as usize)?.name.as_str(),
                terminal,
            )),
            PinOwner::Port { port, bit } => {
                Some((true, conn.ports.get(port as usize)?.name.as_str(), bit))
            }
        }
    }
    let mut old_access: std::collections::HashMap<(bool, &str, u32), &core_routing::Access> =
        std::collections::HashMap::with_capacity(routes.access.len());
    for acc in &routes.access {
        if let Some(key) = pin_key(old_design, &old.connectivity, acc.pin) {
            old_access.insert(key, acc);
        }
    }
    for t in &input.terminals {
        if let Some(key) = pin_key(trial_design, &trial.connectivity, t.pin)
            && let Some(&acc) = old_access.get(&key)
            && map.get(&acc.net) == Some(&t.net)
        {
            prior.access.insert(
                t.pin,
                core_routing::Access {
                    pin: t.pin,
                    net: t.net,
                    layer: acc.layer,
                    at: acc.at,
                },
            );
        }
    }
    prior.preserve_escape_pins = input
        .terminals
        .iter()
        .filter_map(|t| diode_escape_pin(&trial.connectivity.pins, t.pin, first_diode))
        .collect();
    prior.escape_cache = escape_cache;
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
    alternate_sites: bool,
    headroom: &headroom::Headroom,
    denied: &mut BTreeSet<String>,
    total_work: &mut usize,
    escape_cache: Option<&PriorEscapeCache>,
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
    let mut cur_sinks: BTreeMap<&str, usize> = BTreeMap::new();
    for t in prep.input.terminals.iter().filter(|t| !t.driver) {
        if let Some(net) = old.connectivity.nets.get(t.net as usize) {
            *cur_sinks.entry(net.name.as_str()).or_default() += 1;
        }
    }
    let mut added_per_net: BTreeMap<&str, usize> = BTreeMap::new();
    let prefix = "rr_antenna_diode_";
    let mut sequence = eco::next_sequence(&old.netlist, prefix);
    for target in targets {
        if denied.contains(target.net) {
            continue;
        }
        let existing = cur_sinks.get(target.net).copied().unwrap_or(0);
        let added = added_per_net.get(target.net).copied().unwrap_or(0);
        if !headroom.fits_diode(target.net, existing, added) {
            continue;
        }
        let Some([x, y]) = place_at(
            &mut slots,
            target.anchor,
            diode,
            alternate_sites,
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
        *added_per_net.entry(target.net).or_default() += 1;
        positions.push((name, x, y));
        if nets.last().map(String::as_str) != Some(target.net) {
            nets.push(target.net.to_owned());
        }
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
            mirrored_x: false,
            id: 0,
            x,
            y,
            width,
            height,
        });
    }
    trial_bundle.generated_fillers.clear();
    trial_bundle.placement = None;
    let supply = trial_bundle
        .state
        .take()
        .ok_or_else(|| Error::Invalid("missing pre-placement supply".into()))?
        .supply;
    let (placed, expansions) = physical::finish_placement(
        &mut trial.design,
        trial_bundle,
        placed,
        limits,
        &rows,
        0,
        supply,
    )?;
    trial.expansions = expansions;
    let mut input = routing::build_input(
        &trial.design,
        trial_bundle,
        &placed,
        &route.config,
        route.scope,
    )?;
    let prior = track.map(|_| {
        prior_routes(
            d,
            old,
            &trial.design,
            trial_bundle,
            &input,
            &route.routes,
            first_diode,
            escape_cache.cloned(),
        )
    });
    input.held_bytes = core_routing::loaded_held_estimate(
        held_workspace,
        &input,
        rustroad_core::memory::live_bytes(),
    );
    // Reuse ordinary track-router ECO admission and hard routing checks. The
    // old layout stays available for a whole-trial rollback.
    // Honor routing.json's budgets (only clamping if resources.max_work is larger,
    // never choking a 25B routing config down to 200M).
    let mut budget = route.config.limits.clone();
    let work_cap = resources.max_work.max(budget.max_comparisons);
    budget.max_expansions = budget.max_expansions.min(work_cap);
    budget.max_comparisons = budget.max_comparisons.min(work_cap);
    if prior.is_some()
        && old.connectivity.masters.iter().any(|m| {
            m.class
                .as_deref()
                .is_some_and(|c| c.split_whitespace().next() == Some("BLOCK"))
        })
    {
        // The ECO attaches local branches to preserved routes. Defer a
        // costly detour around a hard block to a smaller trial or alternate
        // site, without exhausting the entire design budget on each retry.
        budget.max_expansions = budget
            .max_expansions
            .min(500_000usize.saturating_mul(plan.operations.len()));
    }
    account(total_work, budget.max_expansions)?;
    let rejected = |error: &rustroad_core::Error| match error {
        rustroad_core::Error::PinAccess { .. }
        | rustroad_core::Error::Budget(_)
        | rustroad_core::Error::Capacity(_) => true,
        rustroad_core::Error::Invalid(detail) => {
            detail.contains("NO_ROUTE") || detail.starts_with("ROUTING_RULE")
        }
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
        input,
        count: plan.operations.len(),
        nets,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustroad_core::connectivity::Connection;

    #[test]
    fn alternate_site_uses_oriented_pin_and_preserves_bounds() {
        let slots = [
            Slot {
                lo: 0,
                hi: 60,
                y: 0,
                orientation: Orientation::N,
            },
            Slot {
                lo: 0,
                hi: 60,
                y: 20,
                orientation: Orientation::FS,
            },
            Slot {
                lo: 0,
                hi: 10,
                y: 40,
                orientation: Orientation::N,
            },
        ];
        let mut search = SiteSearch {
            anchor: [22, 37],
            size: [20, 20],
            contact: [2, 3],
            can_flip: true,
            pitch: 10,
            radius: 40,
        };
        assert_eq!(search.nearest(&slots, None), Some((10, 20, 1)));
        assert_eq!(search.nearest(&slots, Some([10, 20])), Some((20, 20, 1)));
        search.can_flip = false;
        assert_eq!(search.nearest(&slots, None), Some((10, 0, 0)));
        search.radius = 30;
        assert_eq!(search.nearest(&slots, Some([10, 0])), None);
        search.can_flip = true;
        search.anchor = [22, 15];
        // The flipped row's contact is at 37. The unflipped one is at 3.
        assert_eq!(search.nearest(&slots, Some([10, 20])), Some((20, 0, 0)));
    }

    #[test]
    fn inserted_diode_preserves_only_its_escape_with_rail_tie_drivers() {
        let instance_pin = |instance, terminal| Connection {
            owner: PinOwner::Instance { instance, terminal },
            net: Some(0),
        };
        // conb_1 input and output, then the new diode. The tie's
        // pseudo-driver is assigned pins.len() by routing::build_input.
        let pins = [instance_pin(0, 0), instance_pin(0, 1), instance_pin(1, 0)];
        let escapes: Vec<_> = (0..=pins.len() as u32)
            .filter_map(|pin| diode_escape_pin(&pins, pin, 1))
            .collect();
        assert_eq!(escapes, [2]);
    }
}
