// SPDX-License-Identifier: Apache-2.0
//! Workspace file-only driver for hierarchical auto macro placement (`rustroad macro-place`).
#![deny(unsafe_code)]

use crate::eco::{Artifact, write_atomic};
use crate::pdk::{Floorplan, MAX_LEF_BYTES, read_input, read_netlist};
use crate::physical::PhysicalConfig;
use crate::{Error, Result};
use rustroad_core::connectivity::{ConnectivityLimits, Geometry, Master, PinOwner};
use rustroad_core::fixed::FixedPlacement;
use rustroad_core::io::{IoConstraints, IoLimits, place_boundary_io, place_planned_io};
use rustroad_core::macro_place::{
    HyperNet, IoAnchor, MacroHaloMetadata, MacroPlaceConfig, MacroPlaceLimits, MacroPlacePin,
    MacroPlaceProblem, MacroSpec, StdCellSpec, place_macros,
};
use rustroad_core::{Orientation, Rect};
use rustroad_formats::{lef, verilog};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Instant;

/// Resource limits for the file-only `macro-place` command.
#[derive(Clone, Debug, Default)]
pub struct MacroPlaceWorkspaceLimits {
    pub verilog: verilog::VerilogLimits,
    pub connectivity: ConnectivityLimits,
    pub macro_place: MacroPlaceLimits,
}

/// Request parameters for [`macro_place`].
#[derive(Clone, Debug)]
pub struct MacroPlaceRequest {
    pub tech_lef: PathBuf,
    pub cell_lef: PathBuf,
    pub macro_lefs: Vec<PathBuf>,
    pub netlist: PathBuf,
    pub floorplan: PathBuf,
    pub physical_config: Option<PathBuf>,
    pub halo_um: f64,
    pub channel_um: f64,
    pub peripheral_weight: f64,
    pub seed: u64,
    pub max_clusters: usize,
    pub out_floorplan: PathBuf,
    pub out_physical_config: Option<PathBuf>,
    pub out_report: Option<PathBuf>,
}

/// Structured report emitted by `rustroad macro-place`.
#[derive(Clone, Debug, Serialize)]
pub struct MacroPlaceReport {
    pub schema: &'static str,
    pub ok: bool,
    pub command: &'static str,
    pub design: String,
    pub units_per_micron: u32,
    pub die_area: Rect,
    pub core_area: Rect,
    pub macro_count: usize,
    pub stdcell_count: usize,
    pub cluster_count: usize,
    pub hpwl_before_dbu: u64,
    pub hpwl_after_dbu: u64,
    pub overlap_count: usize,
    pub out_of_bounds_count: usize,
    pub cut_row_count: usize,
    pub full_width_rows: usize,
    pub min_channel_dbu: i64,
    pub halo_dbu: i64,
    pub channel_dbu: i64,
    pub peripheral_weight: f64,
    pub seed: u64,
    pub work_units: u64,
    pub deterministic_hash: String,
    pub wall_ms: u64,
    pub macro_placements: BTreeMap<String, FixedPlacement>,
    pub macro_ring_halos: Vec<MacroHaloMetadata>,
    pub outputs: Vec<Artifact>,
    pub status: &'static str,
}

fn fail(code: &'static str, message: impl Into<String>) -> Error {
    Error::Input {
        code,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

fn is_block_macro(m: &lef::LefMacro) -> bool {
    m.class
        .as_deref()
        .and_then(|c| c.split_whitespace().next())
        .is_some_and(|c| c.eq_ignore_ascii_case("BLOCK"))
}

/// Infer Verilog bus ranges `[msb, lsb]` from indexed LEF pin names like `A_DIN[0]..A_DIN[31]`
/// when not explicitly provided in `floorplan.pin_buses`.
fn infer_pin_buses(
    m: &lef::LefMacro,
    existing: Option<&BTreeMap<String, [i64; 2]>>,
) -> BTreeMap<String, [i64; 2]> {
    let mut out = existing.cloned().unwrap_or_default();
    let mut spans: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for pin in &m.pins {
        if let Some((base, rest)) = pin.name.rsplit_once('[')
            && let Some(num_str) = rest.strip_suffix(']')
            && let Ok(idx) = num_str.parse::<i64>()
            && !base.is_empty()
        {
            spans
                .entry(base.to_string())
                .and_modify(|(lo, hi)| {
                    *lo = (*lo).min(idx);
                    *hi = (*hi).max(idx);
                })
                .or_insert((idx, idx));
        }
    }
    for (base, (lo, hi)) in spans {
        out.entry(base).or_insert([hi, lo]);
    }
    out
}

fn allowed_orientations(sym: &[String]) -> Vec<Orientation> {
    if sym.is_empty() {
        return vec![Orientation::N, Orientation::FS];
    }
    let has_x = sym.iter().any(|s| s.eq_ignore_ascii_case("X"));
    let has_y = sym.iter().any(|s| s.eq_ignore_ascii_case("Y"));
    Orientation::ALL
        .into_iter()
        .filter(|o| (!o.is_flipped_y() || has_x) && (!o.is_mirrored_x() || has_y))
        .collect()
}

fn pin_center_offset(master: &Master, terminal: usize) -> [i64; 2] {
    let pin = &master.pins[terminal];
    let (mut sx, mut sy, mut cnt) = (0i128, 0i128, 0i128);
    for shape in pin.ports.iter().flatten() {
        match shape {
            Geometry::Rect { rect, .. } => {
                sx += (i128::from(rect[0]) + i128::from(rect[2])) / 2;
                sy += (i128::from(rect[1]) + i128::from(rect[3])) / 2;
                cnt += 1;
            }
            Geometry::Polygon { points, .. } if !points.is_empty() => {
                let (mut lx, mut ly, mut ux, mut uy) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
                for &[x, y] in points {
                    lx = lx.min(x);
                    ly = ly.min(y);
                    ux = ux.max(x);
                    uy = uy.max(y);
                }
                sx += (i128::from(lx) + i128::from(ux)) / 2;
                sy += (i128::from(ly) + i128::from(uy)) / 2;
                cnt += 1;
            }
            _ => {}
        }
    }
    if cnt > 0 {
        [(sx / cnt) as i64, (sy / cnt) as i64]
    } else {
        [master.size[0] / 2, master.size[1] / 2]
    }
}

fn blocked_layers_of(m: &lef::LefMacro) -> Vec<String> {
    let mut layers = BTreeSet::new();
    for g in &m.obstructions {
        match g {
            lef::LefGeometry::Rect { layer, .. } | lef::LefGeometry::Polygon { layer, .. } => {
                layers.insert(layer.clone());
            }
        }
    }
    layers.into_iter().collect()
}

/// Run hierarchical auto macro placement and emit updated floorplan/config/report JSON files.
pub fn macro_place(
    req: &MacroPlaceRequest,
    limits: &MacroPlaceWorkspaceLimits,
) -> Result<MacroPlaceReport> {
    let started = Instant::now();
    if !req.halo_um.is_finite() || !(0.0..=10_000.0).contains(&req.halo_um) {
        return Err(invalid("halo_um must be finite in 0..=10000"));
    }
    if !req.channel_um.is_finite() || !(0.0..=10_000.0).contains(&req.channel_um) {
        return Err(invalid("channel_um must be finite in 0..=10000"));
    }
    if !req.peripheral_weight.is_finite() || !(0.0..=100.0).contains(&req.peripheral_weight) {
        return Err(invalid("peripheral_weight must be finite in 0..=100"));
    }
    if req.out_physical_config.is_some() && req.physical_config.is_none() {
        return Err(fail(
            "MISSING_PHYSICAL_CONFIG",
            "--out-physical-config requires --physical-config",
        ));
    }

    // Refuse overwriting any input file or colliding output paths.
    let mut inputs: Vec<&PathBuf> =
        vec![&req.tech_lef, &req.cell_lef, &req.netlist, &req.floorplan];
    inputs.extend(req.macro_lefs.iter());
    if let Some(p) = &req.physical_config {
        inputs.push(p);
    }
    let mut outs: Vec<&PathBuf> = vec![&req.out_floorplan];
    if let Some(p) = &req.out_physical_config {
        outs.push(p);
    }
    if let Some(p) = &req.out_report {
        outs.push(p);
    }
    for (i, out) in outs.iter().enumerate() {
        for input in &inputs {
            if out == input {
                return Err(fail(
                    "OUTPUT_PATH",
                    "macro-place output would overwrite an input file",
                ));
            }
        }
        for other in &outs[..i] {
            if out == other {
                return Err(fail("OUTPUT_PATH", "macro-place outputs must differ"));
            }
        }
    }

    // 1. Read floorplan, LEFs, netlist, and optional physical config.
    let (floor_text, _) = read_input(&req.floorplan, 16 * 1024 * 1024, "floorplan")?;
    let floor: Floorplan = serde_json::from_str(&floor_text)?;
    let dbu = floor.units_per_micron;
    if dbu == 0 {
        return Err(invalid("floorplan units_per_micron must be positive"));
    }
    let llef = lef::LefLimits {
        max_input_bytes: MAX_LEF_BYTES as usize,
        ..Default::default()
    };
    let (tech_text, _) = read_input(&req.tech_lef, MAX_LEF_BYTES, "technology_lef")?;
    let tech = lef::parse_lef(&tech_text, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
    drop(tech_text);

    let (cell_text, _) = read_input(&req.cell_lef, MAX_LEF_BYTES, "cell_lef")?;
    let cell_doc = lef::parse_lef(&cell_text, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
    drop(cell_text);

    let mut macro_docs = Vec::with_capacity(req.macro_lefs.len());
    for mpath in &req.macro_lefs {
        let (mtext, _) = read_input(mpath, MAX_LEF_BYTES, "macro_lef")?;
        let mdoc = lef::parse_lef(&mtext, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
        macro_docs.push(mdoc);
    }

    let mut phys_cfg: Option<PhysicalConfig> = if let Some(p) = &req.physical_config {
        let (txt, _) = read_input(p, 1024 * 1024, "physical_config")?;
        let c: PhysicalConfig = serde_json::from_str(&txt)?;
        c.validate()?;
        Some(c)
    } else {
        None
    };

    let (netlist, _) = read_netlist(&req.netlist, &limits.verilog)?;
    if floor.name != netlist.module {
        return Err(invalid(
            "floorplan name does not match mapped netlist module",
        ));
    }

    // 2. Build merged master dictionary (tech + cell + macro LEFs).
    let mut lef_macros: BTreeMap<String, &lef::LefMacro> = BTreeMap::new();
    for m in tech
        .macros
        .iter()
        .chain(&cell_doc.macros)
        .chain(macro_docs.iter().flat_map(|d| d.macros.iter()))
    {
        if let Some(existing) = lef_macros.insert(m.name.clone(), m)
            && existing.size != m.size
        {
            return Err(invalid(format!(
                "conflicting LEF macro dimensions for {}",
                m.name
            )));
        }
    }

    let mut merged_pin_buses = floor.pin_buses.clone();
    let mut used_master_names = BTreeSet::new();
    for inst in &netlist.instances {
        used_master_names.insert(inst.cell.as_str());
    }
    let mut masters: Vec<Master> = Vec::with_capacity(used_master_names.len());
    let mut master_idx: HashMap<String, u32> = HashMap::with_capacity(used_master_names.len());
    let mut master_is_block: Vec<bool> = Vec::with_capacity(used_master_names.len());
    let mut master_orients: Vec<Vec<Orientation>> = Vec::with_capacity(used_master_names.len());
    let mut master_obs_layers: Vec<Vec<String>> = Vec::with_capacity(used_master_names.len());

    for name in used_master_names {
        let lm = *lef_macros
            .get(name)
            .ok_or_else(|| invalid(format!("missing LEF master {name}")))?;
        let is_blk = is_block_macro(lm);
        let buses = if is_blk {
            let b = infer_pin_buses(lm, floor.pin_buses.get(name));
            if !b.is_empty() {
                merged_pin_buses.insert(name.to_string(), b.clone());
            }
            b
        } else {
            floor.pin_buses.get(name).cloned().unwrap_or_default()
        };
        let mat = crate::pdk::materialize_master(lm, buses)?;
        let id = masters.len() as u32;
        master_idx.insert(name.to_string(), id);
        masters.push(mat);
        master_is_block.push(is_blk);
        master_orients.push(allowed_orientations(&lm.symmetry));
        master_obs_layers.push(blocked_layers_of(lm));
    }

    let instance_masters: Vec<u32> = netlist
        .instances
        .iter()
        .map(|i| master_idx[i.cell.as_str()])
        .collect();

    // 3. Link connectivity once using existing canonical RustROAD linker.
    let (ports, nets, pins) =
        crate::pdk::link(&netlist, &masters, &instance_masters, &limits.connectivity)?;

    // 4. Separate hard macros (`CLASS BLOCK`) vs movable standard cells.
    let halo_dbu = (req.halo_um * f64::from(dbu)).round() as i64;
    let channel_dbu = (req.channel_um * f64::from(dbu)).round() as i64;
    let mut inst_role: Vec<(bool, usize)> = Vec::with_capacity(netlist.instances.len());
    let mut macro_specs = Vec::new();
    let mut stdcells = Vec::new();

    for (i, inst) in netlist.instances.iter().enumerate() {
        let mid = instance_masters[i] as usize;
        let master = &masters[mid];
        if master_is_block[mid] {
            let idx = macro_specs.len();
            inst_role.push((true, idx));
            let init = floor.macro_placements.get(&inst.name).copied();
            let eff_halo = init.map_or(halo_dbu, |p| halo_dbu.max(p.halo));
            macro_specs.push(MacroSpec {
                name: inst.name.clone(),
                master: inst.cell.clone(),
                width_dbu: master.size[0],
                height_dbu: master.size[1],
                halo_dbu: eff_halo,
                allowed_orientations: master_orients[mid].clone(),
                initial_placement: init,
                blocked_layers: master_obs_layers[mid].clone(),
            });
        } else {
            let idx = stdcells.len();
            inst_role.push((false, idx));
            stdcells.push(StdCellSpec {
                width_dbu: master.size[0],
                height_dbu: master.size[1],
            });
        }
    }

    // 5. Resolve boundary I/O coordinates (using `io_plan` if present in physical_config,
    //    else deterministic perimeter distribution around `core_area`).
    let io_names: Vec<String> = ports
        .iter()
        .filter(|p| !p.use_.is_supply())
        .flat_map(|p| p.bits.iter().cloned())
        .collect();
    let grid = tech
        .manufacturing_grid
        .or(cell_doc.manufacturing_grid)
        .unwrap_or(1)
        .max(1);
    let mut io_coords: HashMap<String, [i64; 2]> = HashMap::with_capacity(io_names.len());
    let mut io_anchors: Vec<IoAnchor> = Vec::with_capacity(io_names.len());
    if !io_names.is_empty() {
        let io_layer_name = phys_cfg
            .as_ref()
            .map(|c| c.io_layer.clone())
            .or_else(|| {
                tech.layers
                    .iter()
                    .find(|l| l.kind.as_deref() == Some("ROUTING"))
                    .map(|l| l.name.clone())
            })
            .unwrap_or_else(|| "Metal2".into());
        let io_constraints = IoConstraints {
            die: floor.die_area,
            core: floor.core_area,
            grid,
            layer: io_layer_name,
            min_width: phys_cfg
                .as_ref()
                .and_then(|c| c.io_width)
                .unwrap_or(grid * 2)
                .max(grid),
            min_spacing: phys_cfg
                .as_ref()
                .and_then(|c| c.io_spacing)
                .unwrap_or(grid * 2)
                .max(grid),
        };
        let placed_io = phys_cfg
            .as_ref()
            .and_then(|c| c.io_plan.as_ref())
            .and_then(|plan| {
                place_planned_io(&io_names, plan, &io_constraints, &IoLimits::default()).ok()
            })
            .or_else(|| place_boundary_io(&io_names, &io_constraints, &IoLimits::default()).ok());

        if let Some(pins_io) = placed_io {
            for p in pins_io {
                let at = [(p.rect.lx + p.rect.ux) / 2, (p.rect.ly + p.rect.uy) / 2];
                io_coords.insert(p.name.clone(), at);
                io_anchors.push(IoAnchor {
                    name: p.name,
                    at_dbu: at,
                });
            }
        } else {
            // Deterministic fallback along the 4 core edges if perimeter is very tight.
            let c = floor.core_area;
            let n_io = io_names.len();
            for (k, name) in io_names.iter().enumerate() {
                let side = k % 4;
                let rank = k / 4;
                let per_side = n_io.div_ceil(4);
                let num =
                    (rank as i64 * 2 + 1) * (if side < 2 { c.uy - c.ly } else { c.ux - c.lx });
                let den = (per_side as i64 * 2).max(1);
                let at = match side {
                    0 => [c.lx, c.ly + num / den],
                    1 => [c.ux, c.ly + num / den],
                    2 => [c.lx + num / den, c.ly],
                    _ => [c.lx + num / den, c.uy],
                };
                io_coords.insert(name.clone(), at);
                io_anchors.push(IoAnchor {
                    name: name.clone(),
                    at_dbu: at,
                });
            }
        }
    }

    // 6. Build exact hypernets with macro pin-center offsets.
    let mut pin_offsets: Vec<Vec<[i64; 2]>> = Vec::with_capacity(masters.len());
    for (mid, m) in masters.iter().enumerate() {
        if master_is_block[mid] {
            pin_offsets.push((0..m.pins.len()).map(|t| pin_center_offset(m, t)).collect());
        } else {
            pin_offsets.push(Vec::new());
        }
    }

    let mut net_pin_lists: Vec<Vec<MacroPlacePin>> = vec![Vec::new(); nets.len()];
    for conn in &pins {
        let Some(ni) = conn.net else { continue };
        match conn.owner {
            PinOwner::Instance { instance, terminal } => {
                let i = instance as usize;
                let mid = instance_masters[i] as usize;
                if masters[mid].pins[terminal as usize].use_.is_supply() {
                    continue;
                }
                let (is_macro, local_idx) = inst_role[i];
                if is_macro {
                    net_pin_lists[ni as usize].push(MacroPlacePin::Macro {
                        macro_idx: local_idx,
                        pin_offset: pin_offsets[mid][terminal as usize],
                    });
                } else {
                    net_pin_lists[ni as usize].push(MacroPlacePin::Cell(local_idx));
                }
            }
            PinOwner::Port { port, bit } => {
                let p = &ports[port as usize];
                if p.use_.is_supply() {
                    continue;
                }
                let bit_name = &p.bits[bit as usize];
                if let Some(&at) = io_coords.get(bit_name) {
                    net_pin_lists[ni as usize].push(MacroPlacePin::Io(at));
                }
            }
        }
    }

    let hypernets: Vec<HyperNet> = net_pin_lists
        .into_iter()
        .filter(|ps| ps.len() >= 2)
        .map(|pins| HyperNet { weight: 1, pins })
        .collect();

    // 7. Solve macro placement!
    let problem = MacroPlaceProblem {
        config: MacroPlaceConfig {
            design_name: floor.name.clone(),
            units_per_micron: dbu,
            die_area: floor.die_area,
            core_area: floor.core_area,
            site: floor.site.clone(),
            rows: floor.rows.clone(),
            halo_dbu,
            channel_dbu,
            peripheral_weight: req.peripheral_weight,
            seed: req.seed,
            max_clusters: req.max_clusters,
            max_net_pins: 256,
        },
        macros: macro_specs,
        stdcells,
        ios: io_anchors,
        nets: hypernets,
    };
    let outcome = place_macros(&problem, &limits.macro_place)?;

    // 8. Emit outputs atomically (`--out-floorplan`, optional `--out-physical-config`, optional `--out-report`).
    let mut outputs = Vec::new();
    let out_floor = Floorplan {
        name: floor.name.clone(),
        units_per_micron: dbu,
        die_area: floor.die_area,
        core_area: floor.core_area,
        site: floor.site.clone(),
        rows: floor.rows.clone(),
        macro_placements: outcome.macro_placements.clone(),
        pin_buses: merged_pin_buses,
        net_classes: floor.net_classes,
        cut_rows: outcome.cut_rows.clone(),
        macro_ring_halos: outcome.macro_ring_halos.clone(),
    };
    let mut floor_bytes = serde_json::to_vec_pretty(&out_floor)?;
    floor_bytes.push(b'\n');
    outputs.push(write_atomic(&req.out_floorplan, &floor_bytes)?);

    if let (Some(out_cfg_path), Some(cfg)) = (&req.out_physical_config, phys_cfg.as_mut()) {
        if cfg.placer.is_some() && !outcome.narrow_channel_blockages.is_empty() {
            let mut merged = cfg.placement_blockages.clone();
            for rect in &outcome.narrow_channel_blockages {
                if !merged.contains(rect) && merged.len() < crate::physical::MAX_PLACEMENT_BLOCKAGES
                {
                    merged.push(*rect);
                }
            }
            cfg.placement_blockages = merged;
        }
        // A single-via spine occupies the same layer as standard-cell
        // access. Reserve the actual pair at the left of each secondary
        // channel (see segmented_supply::build), including spacing at both
        // ends. Otherwise a legal placement can bury every access to a pin.
        if cfg.placer.is_some()
            && cfg.rail_via_stack.is_empty()
            && let (Some(width), Some(gap)) = (cfg.strap_width, cfg.strap_spacing)
        {
            let mut halos: Vec<_> = outcome
                .macro_ring_halos
                .iter()
                .map(|m| m.halo_box_dbu)
                .collect();
            halos.sort_by_key(|r| r.lx);
            let mut left = floor.core_area.lx;
            for right in halos.into_iter().chain([Rect {
                lx: floor.core_area.ux,
                ..floor.core_area
            }]) {
                let span = width.saturating_mul(2).saturating_add(gap);
                if left > floor.core_area.lx && right.lx.saturating_sub(left) >= span {
                    if cfg.placement_blockages.len() >= crate::physical::MAX_PLACEMENT_BLOCKAGES {
                        return Err(Error::Budget("macro power channel blockages".into()));
                    }
                    cfg.placement_blockages.push(Rect {
                        lx: left.saturating_sub(gap).max(floor.core_area.lx),
                        ux: left
                            .saturating_add(span)
                            .saturating_add(gap)
                            .min(floor.core_area.ux),
                        ..floor.core_area
                    });
                }
                left = left.max(right.ux);
            }
        }
        cfg.validate()?;
        let mut cfg_bytes = serde_json::to_vec_pretty(&cfg)?;
        cfg_bytes.push(b'\n');
        outputs.push(write_atomic(out_cfg_path, &cfg_bytes)?);
    }

    let wall_ms = started.elapsed().as_millis() as u64;
    let mut report = MacroPlaceReport {
        schema: "rustroad.macro-place.v1",
        ok: true,
        command: "rustroad macro-place",
        design: floor.name,
        units_per_micron: dbu,
        die_area: floor.die_area,
        core_area: floor.core_area,
        macro_count: outcome.macro_count,
        stdcell_count: outcome.stdcell_count,
        cluster_count: outcome.cluster_count,
        hpwl_before_dbu: outcome.hpwl_before_dbu,
        hpwl_after_dbu: outcome.hpwl_after_dbu,
        overlap_count: outcome.overlap_count,
        out_of_bounds_count: outcome.out_of_bounds_count,
        cut_row_count: outcome.cut_row_count,
        full_width_rows: outcome.full_width_rows,
        min_channel_dbu: outcome.min_channel_dbu,
        halo_dbu,
        channel_dbu,
        peripheral_weight: req.peripheral_weight,
        seed: req.seed,
        work_units: outcome.work_units,
        deterministic_hash: outcome.deterministic_hash,
        wall_ms,
        macro_placements: outcome.macro_placements,
        macro_ring_halos: outcome.macro_ring_halos,
        outputs,
        status: "written",
    };

    if let Some(report_path) = &req.out_report {
        let mut rep_bytes = serde_json::to_vec_pretty(&report)?;
        rep_bytes.push(b'\n');
        let art = write_atomic(report_path, &rep_bytes)?;
        report.outputs.push(art);
    }

    Ok(report)
}
