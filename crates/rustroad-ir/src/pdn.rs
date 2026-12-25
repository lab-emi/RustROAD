// SPDX-License-Identifier: Apache-2.0
//! File-only multi-VDD / hierarchical PDN generator with built-in `rustroad-ir`
//! connectivity (`PowerGridViolations`), static IR-drop, EM, and DEF export.
#![deny(unsafe_code)]

use crate::em::check_em;
use crate::loads::{PowerInput, attach_power};
use crate::mesh::{
    Bounds, InstanceSpec, MESH_SCHEMA, MeshSpec, MetalRect, PadSpec, PinTap, Point,
    PowerGridViolations, SegmentSpec, SupplyPinSpec, ViaSpec, extract_mesh,
};
use crate::solver::{IrSolverKind, solve_with_device};
use crate::tech::{IrTech, LayerRule, ViaRule};
use crate::{IrError, IrLimits, Result, read_input, read_json};
use rusteda_compute::device::DeviceChoice;
use rustroad_core::fixed::FixedPlacement;
use rustroad_core::pdn::{
    CrossDomainNetSpec, GeneratedPdn, PdnContext, PdnMacroInstance, PdnMacroPin, PdnSpec,
    PdnStructuralViolation, TechLayerInfo, TechViaInfo, VoltageDomainSpec, generate_pdn,
};
use rustroad_core::{Orientation, Rect, def_name};
use rustroad_formats::lef::{self, LefDocument, LefGeometry, LefLimits, LefMacro, LefVia};
use rustroad_workspace::eco::{Artifact, write_atomic};
use rustroad_workspace::pdk::Floorplan;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_LEF_BYTES: usize = 64 * 1024 * 1024;

/// Request for [`run_pdn`].
#[derive(Clone, Debug)]
pub struct PdnRequest {
    pub spec: PathBuf,
    pub tech_lef: PathBuf,
    pub cell_lef: PathBuf,
    pub macro_lefs: Vec<PathBuf>,
    pub floorplan: PathBuf,
    pub def: Option<PathBuf>,
    pub power_report: Option<PathBuf>,
    pub out_pdn: Option<PathBuf>,
    pub out_def: Option<PathBuf>,
    pub out_report: Option<PathBuf>,
}

/// Per-net electrical verification summary produced by `rustroad-ir`.
#[derive(Clone, Debug, Serialize)]
pub struct DomainNetReport {
    pub domain: String,
    pub net: String,
    pub is_ground: bool,
    pub nominal_voltage_v: f64,
    pub ir_drop_limit_pct: f64,
    pub node_count: usize,
    pub branch_count: usize,
    pub wire_count: usize,
    pub via_count: usize,
    pub pad_count: usize,
    pub connected: bool,
    pub floating_islands: usize,
    pub unreachable_pins: usize,
    pub missing_via_landings: usize,
    pub worst_drop_v: Option<f64>,
    pub worst_drop_pct: Option<f64>,
    pub average_drop_v: Option<f64>,
    pub em_violation_count: usize,
    pub ir_drop_pass: bool,
    pub power_grid_violations: PowerGridViolations,
}

/// Top-level validation report emitted by `rustroad pdn`.
#[derive(Clone, Debug, Serialize)]
pub struct PdnReport {
    pub schema: &'static str,
    pub ok: bool,
    pub command: &'static str,
    pub design: String,
    pub units_per_micron: u32,
    pub domain_count: usize,
    pub wire_count: usize,
    pub landing_rect_count: usize,
    pub via_count: usize,
    pub pad_count: usize,
    pub obstruction_count: usize,
    pub domain_nets: Vec<DomainNetReport>,
    pub short_violations: Vec<PdnStructuralViolation>,
    pub obstruction_violations: Vec<PdnStructuralViolation>,
    pub domain_crossing_violations: Vec<PdnStructuralViolation>,
    pub ir_drop_violations: Vec<PdnStructuralViolation>,
    pub total_power_grid_violations: usize,
    pub total_violations: usize,
    pub deterministic_hash: String,
    pub wall_ms: u64,
    pub outputs: Vec<Artifact>,
    pub status: &'static str,
}

fn invalid(msg: impl Into<String>) -> IrError {
    IrError::new("INVALID_PDN", msg)
}

fn read_text(path: &Path, limits: &IrLimits) -> Result<String> {
    let bytes = read_input(path, limits)?;
    String::from_utf8(bytes).map_err(|_| invalid(format!("{}: non-UTF-8 input", path.display())))
}

fn is_block(m: &LefMacro) -> bool {
    m.class
        .as_deref()
        .and_then(|c| c.split_whitespace().next())
        .is_some_and(|c| c.eq_ignore_ascii_case("BLOCK"))
}

struct ExtractedTech {
    layers: Vec<TechLayerInfo>,
    vias: Vec<TechViaInfo>,
}

fn extract_tech_layers_and_vias(docs: &[&LefDocument]) -> Result<ExtractedTech> {
    let mut layer_order: Vec<String> = Vec::new();
    let mut routing_layers: BTreeMap<String, TechLayerInfo> = BTreeMap::new();
    let mut cut_layers: BTreeSet<String> = BTreeSet::new();
    for doc in docs {
        for l in &doc.layers {
            match l.kind.as_deref() {
                Some("ROUTING") => {
                    if !routing_layers.contains_key(&l.name) {
                        layer_order.push(l.name.clone());
                    }
                    routing_layers.insert(
                        l.name.clone(),
                        TechLayerInfo {
                            name: l.name.clone(),
                            min_width_dbu: l.width.unwrap_or(100).max(1),
                            min_spacing_dbu: l.spacing.unwrap_or(100).max(0),
                        },
                    );
                }
                Some("CUT") => {
                    cut_layers.insert(l.name.clone());
                }
                _ => {}
            }
        }
    }
    let ordered_layers: Vec<TechLayerInfo> = layer_order
        .iter()
        .filter_map(|n| routing_layers.get(n).cloned())
        .collect();

    // Pick canonical representative LEF via per (lower_layer, upper_layer) pair (preferring DEFAULT).
    let mut best_vias: BTreeMap<(String, String), (bool, TechViaInfo)> = BTreeMap::new();
    for doc in docs {
        for v in &doc.vias {
            let Some(info) = classify_via(v, &routing_layers, &cut_layers) else {
                continue;
            };
            let pair = if info.lower_layer <= info.upper_layer {
                (info.lower_layer.clone(), info.upper_layer.clone())
            } else {
                (info.upper_layer.clone(), info.lower_layer.clone())
            };
            let is_default = v.is_default;
            let replace = match best_vias.get(&pair) {
                None => true,
                Some((old_def, old_info)) => {
                    (is_default && !*old_def)
                        || (is_default == *old_def && info.name < old_info.name)
                }
            };
            if replace {
                best_vias.insert(pair, (is_default, info));
            }
        }
    }
    let vias: Vec<TechViaInfo> = best_vias.into_values().map(|(_, info)| info).collect();
    Ok(ExtractedTech {
        layers: ordered_layers,
        vias,
    })
}

fn classify_via(
    via: &LefVia,
    routing_layers: &BTreeMap<String, TechLayerInfo>,
    cut_layers: &BTreeSet<String>,
) -> Option<TechViaInfo> {
    let mut metals: BTreeSet<String> = BTreeSet::new();
    let mut cut_layer: Option<String> = None;
    let mut cuts: u32 = 0;
    let mut pad_half = 0i64;
    for g in &via.geometries {
        let (layer, rect) = match g {
            LefGeometry::Rect { layer, rect } => (layer, *rect),
            LefGeometry::Polygon { .. } => continue,
        };
        if routing_layers.contains_key(layer) {
            metals.insert(layer.clone());
            pad_half = pad_half
                .max(rect[0].abs())
                .max(rect[1].abs())
                .max(rect[2].abs())
                .max(rect[3].abs());
        } else if cut_layers.contains(layer) {
            cut_layer = Some(layer.clone());
            cuts = cuts.saturating_add(1);
        }
    }
    if metals.len() != 2 {
        return None;
    }
    let mut it = metals.into_iter();
    let lower_layer = it.next()?;
    let upper_layer = it.next()?;
    let cut_layer = cut_layer.unwrap_or_else(|| via.name.clone());
    Some(TechViaInfo {
        name: via.name.clone(),
        lower_layer,
        upper_layer,
        cut_layer,
        cuts: cuts.max(1),
        pad_half_dbu: pad_half.max(1),
    })
}

/// Synthesize a valid `IrTech` from an optional explicit JSON path or directly from LEF `layer_rc`.
fn load_or_synthesize_ir_tech(
    spec: &PdnSpec,
    spec_path: &Path,
    docs: &[&LefDocument],
    routing_layers: &[TechLayerInfo],
    vias: &[TechViaInfo],
    limits: &IrLimits,
) -> Result<IrTech> {
    if let Some(rel) = &spec.ir_tech {
        let p = Path::new(rel);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            spec_path.parent().unwrap_or_else(|| Path::new(".")).join(p)
        };
        return IrTech::read(&resolved, limits);
    }

    let mut rc_map: BTreeMap<String, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for doc in docs {
        for (name, rc) in &doc.layer_rc {
            let r_sh = rc.sheet_ohm.as_deref().and_then(|s| s.parse::<f64>().ok());
            let r_cut = rc.cut_ohm.as_deref().and_then(|s| s.parse::<f64>().ok());
            rc_map.insert(name.clone(), (r_sh, r_cut));
        }
    }

    let mut layers = BTreeMap::new();
    let n_layers = routing_layers.len().max(1);
    for (idx, l) in routing_layers.iter().enumerate() {
        let r_sheet = rc_map
            .get(&l.name)
            .and_then(|(sh, _)| *sh)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| {
                if idx == 0 {
                    0.110
                } else if idx + 1 == n_layers {
                    0.018
                } else if idx + 2 == n_layers {
                    0.035
                } else {
                    0.088
                }
            });
        let thickness = if idx + 1 == n_layers { 2.0 } else { 0.49 };
        let em_ma_per_um = if idx + 1 == n_layers { 12.0 } else { 2.0 };
        layers.insert(
            l.name.clone(),
            LayerRule {
                r_sheet_ohm_per_sq: r_sheet,
                thickness_um: thickness,
                em_max_ma_per_um: em_ma_per_um,
                em_max_a_per_m2: (em_ma_per_um * 1e9) / thickness,
                corner_squares: None,
            },
        );
    }

    let mut via_rules = BTreeMap::new();
    for v in vias {
        let r_cut = rc_map
            .get(&v.cut_layer)
            .and_then(|(_, c)| *c)
            .filter(|val| val.is_finite() && *val > 0.0)
            .unwrap_or(4.5);
        via_rules.entry(v.cut_layer.clone()).or_insert(ViaRule {
            r_cut_ohm: r_cut,
            em_max_ma_per_cut: 1.0,
            layers: Some([v.lower_layer.clone(), v.upper_layer.clone()]),
        });
    }

    let tech = IrTech {
        schema: "rustroad.ir-tech.v1".into(),
        name: Some("LEF-derived IR technology".into()),
        sources: vec!["tech_lef".into()],
        notes: Some(
            "Derived automatically from technology LEF layer_rc and conservative defaults".into(),
        ),
        corner_squares: 0.56,
        layers,
        vias: via_rules,
    };
    tech.validate(limits)?;
    Ok(tech)
}

#[derive(Clone, Debug)]
struct ParsedDefComponent {
    name: String,
    master: String,
    at: [i64; 2],
    orient: Orientation,
}

fn parse_def_components(text: &str, max_instances: usize) -> Result<Vec<ParsedDefComponent>> {
    let mut out = Vec::new();
    let mut in_components = false;
    let mut buf = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("COMPONENTS ") {
            in_components = true;
            continue;
        }
        if trimmed.starts_with("END COMPONENTS") {
            break;
        }
        if !in_components || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(trimmed);
        if trimmed.ends_with(';') {
            if let Some(comp) = parse_one_def_component(&buf)? {
                out.push(comp);
                if out.len() >= max_instances {
                    break;
                }
            }
            buf.clear();
        }
    }
    Ok(out)
}

fn parse_one_def_component(stmt: &str) -> Result<Option<ParsedDefComponent>> {
    let tokens: Vec<&str> = stmt.split_whitespace().collect();
    if tokens.len() < 3 || tokens[0] != "-" {
        return Ok(None);
    }
    for (idx, pair) in tokens.windows(2).enumerate().skip(3) {
        if !matches!(pair, ["+", "PLACED" | "FIXED" | "COVER"]) {
            continue;
        }
        let ["(", x, y, ")", orient, ..] = &tokens[idx + 2..] else {
            return Err(invalid("malformed DEF placement"));
        };
        let orient = orient.trim_end_matches(';');
        return Ok(Some(ParsedDefComponent {
            name: tokens[1].replace('\\', ""),
            master: tokens[2].replace('\\', ""),
            at: [
                x.parse().map_err(|_| invalid("invalid DEF x"))?,
                y.parse().map_err(|_| invalid("invalid DEF y"))?,
            ],
            orient: Orientation::parse_def(orient)
                .ok_or_else(|| invalid(format!("unsupported DEF orientation {orient}")))?,
        }));
    }
    Ok(None)
}

#[derive(Clone, Debug)]
struct ParsedDefNet {
    name: String,
    pins: Vec<(String, String)>,
}

fn parse_def_nets(text: &str, max_nets: usize) -> Vec<ParsedDefNet> {
    let mut out = Vec::new();
    let mut in_nets = false;
    let mut buf = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("NETS ") {
            in_nets = true;
            continue;
        }
        if trimmed.starts_with("END NETS") {
            break;
        }
        if !in_nets || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(trimmed);
        if trimmed.ends_with(';') {
            if let Some(net) = parse_one_def_net(&buf) {
                out.push(net);
                if out.len() >= max_nets {
                    break;
                }
            }
            buf.clear();
        }
    }
    out
}

fn parse_one_def_net(stmt: &str) -> Option<ParsedDefNet> {
    let tokens: Vec<&str> = stmt.split_whitespace().collect();
    if tokens.len() < 2 || tokens[0] != "-" {
        return None;
    }
    let name = tokens[1].replace('\\', "");
    let mut pins = Vec::new();
    let mut i = 2;
    while i < tokens.len() {
        if tokens[i] == "+" {
            break;
        }
        if tokens[i] == "(" && i + 3 < tokens.len() && tokens[i + 3].starts_with(')') {
            let inst = tokens[i + 1].replace('\\', "");
            let pin = tokens[i + 2].replace('\\', "");
            pins.push((inst, pin));
            i += 4;
            continue;
        }
        i += 1;
    }
    Some(ParsedDefNet { name, pins })
}

fn pdn_pattern_matches(pattern: &str, candidate: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        candidate.starts_with(prefix)
    } else {
        pattern == candidate
    }
}

fn resolve_component_domain<'a>(
    comp: &ParsedDefComponent,
    lm: Option<&LefMacro>,
    domains: &'a [VoltageDomainSpec],
) -> Option<&'a VoltageDomainSpec> {
    if domains.is_empty() {
        return None;
    }
    // 1. Match explicit macro POWER pin name against domain `vdd_net`.
    if let Some(m) = lm {
        for pin in &m.pins {
            if pin
                .use_
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case("POWER"))
                && let Some(dom) = domains
                    .iter()
                    .find(|d| d.vdd_net.eq_ignore_ascii_case(&pin.name))
            {
                return Some(dom);
            }
        }
    }
    // 2. Match component placement point against explicit domain bounding regions.
    let cx = comp.at[0].saturating_add(lm.map_or(0, |m| m.size[0] / 2));
    let cy = comp.at[1].saturating_add(lm.map_or(0, |m| m.size[1] / 2));
    if let Some(dom) = domains.iter().find(|d| {
        d.region
            .is_some_and(|r| cx >= r.lx && cx <= r.ux && cy >= r.ly && cy <= r.uy)
    }) {
        return Some(dom);
    }
    // 3. Default to the primary (unbounded) domain.
    domains
        .iter()
        .find(|d| d.region.is_none())
        .or_else(|| domains.first())
}

/// Derive multi-domain crossings and illegal digital buffers on `USE ANALOG` nets directly
/// from DEF `NETS` connectivity and LEF pin metadata.
fn derive_def_connectivity_checks(
    def_text: Option<&str>,
    def_comps: &[ParsedDefComponent],
    lef_macros: &BTreeMap<String, &LefMacro>,
    spec: &PdnSpec,
    max_nets: usize,
) -> (Vec<CrossDomainNetSpec>, Vec<PdnStructuralViolation>) {
    let Some(text) = def_text else {
        return (Vec::new(), Vec::new());
    };
    let nets = parse_def_nets(text, max_nets);
    if nets.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let comp_map: BTreeMap<&str, &ParsedDefComponent> =
        def_comps.iter().map(|c| (c.name.as_str(), c)).collect();
    let explicit_cross_nets: BTreeSet<&str> = spec
        .cross_domain_nets
        .iter()
        .map(|c| c.net.as_str())
        .collect();

    let is_approved_boundary_cell = |comp: &ParsedDefComponent, dom: &VoltageDomainSpec| -> bool {
        dom.level_shifter_cells
            .iter()
            .chain(dom.isolation_cells.iter())
            .any(|p| pdn_pattern_matches(p, &comp.name) || pdn_pattern_matches(p, &comp.master))
    };

    let mut derived_crossings = Vec::new();
    let mut analog_buffer_violations = Vec::new();

    for net in &nets {
        let mut has_analog_pin = false;
        let mut std_cells_on_net: Vec<(&ParsedDefComponent, &LefMacro)> = Vec::new();
        let mut drivers: Vec<(&ParsedDefComponent, &VoltageDomainSpec)> = Vec::new();
        let mut sinks: Vec<(&ParsedDefComponent, &VoltageDomainSpec)> = Vec::new();
        let mut all_doms: Vec<(&ParsedDefComponent, &VoltageDomainSpec)> = Vec::new();

        for (inst_name, pin_name) in &net.pins {
            if inst_name == "PIN" {
                continue;
            }
            let Some(&comp) = comp_map.get(inst_name.as_str()) else {
                continue;
            };
            let lm = lef_macros.get(&comp.master).copied();
            let pin_def = lm.and_then(|m| {
                m.pins
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(pin_name))
            });
            if let Some(pin) = pin_def
                && pin
                    .use_
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case("ANALOG"))
            {
                has_analog_pin = true;
            }
            if let Some(m) = lm
                && !is_block(m)
            {
                std_cells_on_net.push((comp, m));
            }
            if let Some(dom) = resolve_component_domain(comp, lm, &spec.domains) {
                all_doms.push((comp, dom));
                match pin_def.and_then(|p| p.direction.as_deref()) {
                    Some(d) if d.eq_ignore_ascii_case("OUTPUT") => drivers.push((comp, dom)),
                    Some(d) if d.eq_ignore_ascii_case("INPUT") => sinks.push((comp, dom)),
                    _ => {
                        drivers.push((comp, dom));
                        sinks.push((comp, dom));
                    }
                }
            }
        }

        // Rule A: Reject any standard-cell digital buffer/gate attached to an ANALOG net.
        if has_analog_pin {
            for (comp, _m) in &std_cells_on_net {
                analog_buffer_violations.push(PdnStructuralViolation {
                    code: "ILLEGAL_ANALOG_BUFFER".into(),
                    domain: None,
                    net_a: Some(net.name.clone()),
                    net_b: None,
                    layer: None,
                    bbox_dbu: None,
                    message: format!(
                        "analog net {} is illegally attached to digital standard cell {} ({})",
                        net.name, comp.name, comp.master
                    ),
                });
            }
        }

        // Rule B: Synthesize cross-domain checks directly from DEF connectivity.
        if spec.domains.len() < 2 || explicit_cross_nets.contains(net.name.as_str()) {
            continue;
        }
        let mut emitted_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
        for &(drv, src_dom) in &drivers {
            for &(snk, dst_dom) in &sinks {
                if drv.name == snk.name || src_dom.name == dst_dom.name {
                    continue;
                }
                if !emitted_pairs.insert((src_dom.name.as_str(), dst_dom.name.as_str())) {
                    continue;
                }
                let boundary = all_doms.iter().find_map(|&(c, _)| {
                    (is_approved_boundary_cell(c, src_dom) || is_approved_boundary_cell(c, dst_dom))
                        .then_some(c)
                });
                derived_crossings.push(CrossDomainNetSpec {
                    net: net.name.clone(),
                    source_domain: src_dom.name.clone(),
                    sink_domain: dst_dom.name.clone(),
                    driver_instance: drv.name.clone(),
                    sink_instance: snk.name.clone(),
                    via_cell: boundary.map(|c| c.name.clone()),
                    via_master: boundary.map(|c| c.master.clone()),
                });
            }
        }
    }

    analog_buffer_violations.sort();
    analog_buffer_violations.dedup();
    (derived_crossings, analog_buffer_violations)
}

fn macro_from_lef(name: String, m: &LefMacro, placement: FixedPlacement) -> PdnMacroInstance {
    let mut pg_pins = Vec::new();
    let mut signal_pin_shapes = Vec::new();
    for pin in &m.pins {
        let mut rects = Vec::new();
        for port in &pin.ports {
            for g in &port.geometries {
                if let LefGeometry::Rect { layer, rect } = g {
                    rects.push((
                        layer.clone(),
                        Rect {
                            lx: rect[0],
                            ly: rect[1],
                            ux: rect[2],
                            uy: rect[3],
                        },
                    ));
                }
            }
        }
        match pin.use_.as_deref() {
            Some("POWER") => pg_pins.push(PdnMacroPin {
                name: pin.name.clone(),
                is_power: true,
                shapes: rects,
            }),
            Some("GROUND") => pg_pins.push(PdnMacroPin {
                name: pin.name.clone(),
                is_power: false,
                shapes: rects,
            }),
            _ => signal_pin_shapes.extend(rects),
        }
    }
    let mut pg_pin_layers: BTreeSet<&str> = BTreeSet::new();
    for p in &pg_pins {
        for (layer, _) in &p.shapes {
            pg_pin_layers.insert(layer.as_str());
        }
    }
    let mut obs_by_layer: BTreeMap<&str, Vec<Rect>> = BTreeMap::new();
    for g in &m.obstructions {
        if let LefGeometry::Rect { layer, rect } = g {
            obs_by_layer.entry(layer.as_str()).or_default().push(Rect {
                lx: rect[0],
                ly: rect[1],
                ux: rect[2],
                uy: rect[3],
            });
        }
    }
    let mut obs_shapes = Vec::new();
    for (layer, rects) in obs_by_layer {
        // Hardened hierarchical LEF block abstracts (e.g. `export-lef` on 25k-cell blocks)
        // can contain >100k per-cell OBS rects on internal layers. Coalesce dense non-PG-pin
        // layer obstructions into a single exact conservative bounding envelope per layer.
        if !pg_pin_layers.contains(layer) && rects.len() > 64 {
            let mut env = rects[0];
            for r in &rects[1..] {
                env.lx = env.lx.min(r.lx);
                env.ly = env.ly.min(r.ly);
                env.ux = env.ux.max(r.ux);
                env.uy = env.uy.max(r.uy);
            }
            obs_shapes.push((layer.to_string(), env));
        } else {
            for r in rects {
                obs_shapes.push((layer.to_string(), r));
            }
        }
    }
    PdnMacroInstance {
        name,
        master: m.name.clone(),
        placement,
        width_dbu: m.size[0],
        height_dbu: m.size[1],
        pg_pins,
        obs_shapes,
        signal_pin_shapes,
    }
}

struct ParsedPower {
    table: Option<BTreeMap<String, f64>>,
    total_w: Option<f64>,
}

/// Parse power report JSON (supports flat `{inst: watts}`, RustSTA power JSON with
/// `instances: [{name, total_w}]` or `total_power_w` / `metrics.total_power_w`).
fn read_power_report(path: &Path, limits: &IrLimits) -> Result<ParsedPower> {
    let val: serde_json::Value = read_json(path, limits)?;
    if let Some(obj) = val.as_object() {
        // Case 1: Structured RustSTA report with `instances` array or `total_power_w`.
        let total = obj
            .get("total_power_w")
            .and_then(|v| v.as_f64())
            .or_else(|| {
                obj.get("metrics")
                    .and_then(|m| m.get("total_power_w"))
                    .and_then(|v| v.as_f64())
            })
            .or_else(|| {
                obj.get("summary")
                    .and_then(|m| m.get("total_power_w"))
                    .and_then(|v| v.as_f64())
            });
        if let Some(arr) = obj.get("instances").and_then(|v| v.as_array()) {
            let mut map = BTreeMap::new();
            for item in arr {
                if let (Some(name), Some(w)) = (
                    item.get("name")
                        .or_else(|| item.get("instance"))
                        .and_then(|v| v.as_str()),
                    item.get("total_w")
                        .or_else(|| item.get("power_w"))
                        .and_then(|v| v.as_f64()),
                ) && w.is_finite()
                    && w >= 0.0
                {
                    map.insert(name.to_string(), w);
                }
            }
            return Ok(ParsedPower {
                table: (!map.is_empty()).then_some(map),
                total_w: total,
            });
        }
        if total.is_some() {
            return Ok(ParsedPower {
                table: None,
                total_w: total,
            });
        }
        // Case 1b: Multi-corner RustSTA `rusteda.v1` report (`corners: [{corner, total_power_w, instances}]`).
        if let Some(corners) = obj.get("corners").and_then(|v| v.as_array()) {
            let selected = corners
                .iter()
                .find(|c| c.get("corner").and_then(|v| v.as_str()) == Some("tt"))
                .or_else(|| corners.first());
            if let Some(corner_obj) = selected.and_then(|c| c.as_object()) {
                let corner_total = corner_obj
                    .get("total_power_w")
                    .and_then(|v| v.as_f64())
                    .filter(|w| w.is_finite() && *w >= 0.0);
                if let Some(arr) = corner_obj.get("instances").and_then(|v| v.as_array()) {
                    let mut map = BTreeMap::new();
                    for item in arr {
                        if let (Some(name), Some(w)) = (
                            item.get("name")
                                .or_else(|| item.get("instance"))
                                .and_then(|v| v.as_str()),
                            item.get("total_w")
                                .or_else(|| item.get("power_w"))
                                .and_then(|v| v.as_f64()),
                        ) && w.is_finite()
                        {
                            map.insert(name.to_string(), w.max(0.0));
                        }
                    }
                    if !map.is_empty() || corner_total.is_some() {
                        return Ok(ParsedPower {
                            table: (!map.is_empty()).then_some(map),
                            total_w: corner_total,
                        });
                    }
                } else if corner_total.is_some() {
                    return Ok(ParsedPower {
                        table: None,
                        total_w: corner_total,
                    });
                }
            }
        }
        // Case 2: Flat map `{ "u0": 0.001, ... }`.
        let mut flat = BTreeMap::new();
        let mut all_nums = !obj.is_empty();
        for (k, v) in obj {
            if let Some(w) = v.as_f64() {
                if w.is_finite() && w >= 0.0 {
                    flat.insert(k.clone(), w);
                } else {
                    all_nums = false;
                    break;
                }
            } else {
                all_nums = false;
                break;
            }
        }
        if all_nums {
            let sum: f64 = flat.values().sum();
            return Ok(ParsedPower {
                table: Some(flat),
                total_w: Some(sum),
            });
        }
    }
    Err(invalid(format!(
        "{}: unrecognized power report JSON structure",
        path.display()
    )))
}

fn format_specialnets(pdn: &GeneratedPdn) -> Result<String> {
    let mut nets: BTreeMap<
        String,
        (
            bool,
            Vec<&rustroad_core::pdn::PdnWire>,
            Vec<&rustroad_core::pdn::PdnVia>,
        ),
    > = BTreeMap::new();
    for dom in &pdn.domains {
        nets.entry(dom.vdd_net.clone())
            .or_insert_with(|| (false, Vec::new(), Vec::new()));
        nets.entry(dom.vss_net.clone())
            .or_insert_with(|| (true, Vec::new(), Vec::new()));
    }
    for w in &pdn.wires {
        nets.entry(w.net.clone())
            .or_insert_with(|| (w.is_ground, Vec::new(), Vec::new()))
            .1
            .push(w);
    }
    for v in &pdn.vias {
        nets.entry(v.net.clone())
            .or_insert_with(|| (v.is_ground, Vec::new(), Vec::new()))
            .2
            .push(v);
    }

    let mut out = String::new();
    let _ = writeln!(out, "SPECIALNETS {} ;", nets.len());
    for (net_name, (is_ground, net_wires, net_vias)) in &nets {
        let use_str = if *is_ground { "GROUND" } else { "POWER" };
        let _ = write!(
            out,
            "- {} ( * {} ) + USE {use_str}",
            def_name(net_name),
            def_name(net_name)
        );
        let mut first = true;
        for w in net_wires {
            let kw = if first { "+ ROUTED" } else { "  NEW" };
            first = false;
            let ext = w.width_dbu / 2;
            let _ = write!(
                out,
                "\n  {kw} {} {} ( {} {} {} ) ( {} {} {} )",
                def_name(&w.layer),
                w.width_dbu,
                w.start[0],
                w.start[1],
                ext,
                w.end[0],
                w.end[1],
                ext
            );
        }
        for v in net_vias {
            let kw = if first { "+ ROUTED" } else { "  NEW" };
            first = false;
            let _ = write!(
                out,
                "\n  {kw} {} 0 ( {} {} ) {}",
                def_name(&v.lower_layer),
                v.at_dbu[0],
                v.at_dbu[1],
                def_name(&v.via_name)
            );
        }
        let _ = writeln!(out, " ;");
    }
    let _ = writeln!(out, "END SPECIALNETS");
    Ok(out)
}

fn splice_def_specialnets(
    base_def: Option<&str>,
    floor: &Floorplan,
    pdn: &GeneratedPdn,
) -> Result<String> {
    let sn = format_specialnets(pdn)?;
    if let Some(text) = base_def {
        if let Some(start) = text.find("SPECIALNETS ")
            && let Some(end_rel) = text[start..].find("END SPECIALNETS")
        {
            let end = start + end_rel + "END SPECIALNETS".len();
            let mut merged = String::with_capacity(text.len() + sn.len());
            merged.push_str(&text[..start]);
            merged.push_str(sn.trim_end());
            merged.push_str(&text[end..]);
            return Ok(merged);
        }
        if let Some(end_design) = text.rfind("END DESIGN") {
            let mut merged = String::with_capacity(text.len() + sn.len() + 4);
            merged.push_str(&text[..end_design]);
            if !merged.ends_with('\n') {
                merged.push('\n');
            }
            merged.push_str(&sn);
            merged.push_str(&text[end_design..]);
            return Ok(merged);
        }
        let mut merged = text.to_string();
        if !merged.ends_with('\n') {
            merged.push('\n');
        }
        merged.push_str(&sn);
        return Ok(merged);
    }

    // Standalone DEF 5.8 containing DIEAREA, ROWS, and SPECIALNETS.
    let mut out = String::new();
    let _ = writeln!(out, "VERSION 5.8 ;");
    let _ = writeln!(out, "DIVIDERCHAR \"/\" ;");
    let _ = writeln!(out, "BUSBITCHARS \"[]\" ;");
    let _ = writeln!(out, "DESIGN {} ;", def_name(&floor.name));
    let _ = writeln!(out, "UNITS DISTANCE MICRONS {} ;", floor.units_per_micron);
    let _ = writeln!(
        out,
        "DIEAREA ( {} {} ) ( {} {} ) ;",
        floor.die_area.lx, floor.die_area.ly, floor.die_area.ux, floor.die_area.uy
    );
    for (i, r) in floor.rows.iter().enumerate() {
        let count = (r.x_end - r.x_start) / floor.site.width.max(1);
        let _ = writeln!(
            out,
            "ROW row{i} {} {} {} {} DO {count} BY 1 STEP {} 0 ;",
            def_name(&floor.site.name),
            r.x_start,
            r.y,
            r.orientation.def(),
            floor.site.width
        );
    }
    out.push_str(&sn);
    let _ = writeln!(out, "END DESIGN");
    Ok(out)
}

/// Execute `rustroad pdn`: generate multi-VDD PDN geometry, run built-in structural +
/// `rustroad-ir` electrical verification, and write requested outputs.
pub fn run_pdn(req: &PdnRequest, ir_limits: &IrLimits) -> Result<PdnReport> {
    run_pdn_with_device(req, ir_limits, DeviceChoice::Cpu)
}

/// Like [`run_pdn`], forwarding `device` to the internal IR-drop solver.
pub fn run_pdn_with_device(
    req: &PdnRequest,
    ir_limits: &IrLimits,
    device: DeviceChoice,
) -> Result<PdnReport> {
    let started = Instant::now();

    // Refuse overwriting any input file.
    let mut inputs: Vec<&PathBuf> = vec![&req.spec, &req.tech_lef, &req.cell_lef, &req.floorplan];
    inputs.extend(req.macro_lefs.iter());
    if let Some(p) = &req.def {
        inputs.push(p);
    }
    if let Some(p) = &req.power_report {
        inputs.push(p);
    }
    for out in [&req.out_pdn, &req.out_def, &req.out_report]
        .into_iter()
        .flatten()
    {
        if inputs.contains(&out) {
            return Err(IrError::new(
                "OUTPUT_PATH",
                "PDN output would overwrite an input file",
            ));
        }
    }

    let spec: PdnSpec = read_json(&req.spec, ir_limits)?;
    let floor: Floorplan = read_json(&req.floorplan, ir_limits)?;
    let dbu = floor.units_per_micron;
    if dbu == 0 {
        return Err(invalid("floorplan units_per_micron must be positive"));
    }

    let llef = LefLimits {
        max_input_bytes: MAX_LEF_BYTES,
        ..Default::default()
    };
    let tech_text = read_text(&req.tech_lef, ir_limits)?;
    let tech_doc = lef::parse_lef(&tech_text, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
    drop(tech_text);

    let cell_text = read_text(&req.cell_lef, ir_limits)?;
    let cell_doc = lef::parse_lef(&cell_text, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
    drop(cell_text);

    let mut macro_docs = Vec::with_capacity(req.macro_lefs.len());
    for mp in &req.macro_lefs {
        let mtext = read_text(mp, ir_limits)?;
        let mdoc = lef::parse_lef(&mtext, dbu, &llef).map_err(|e| invalid(e.to_string()))?;
        macro_docs.push(mdoc);
    }

    let mut all_docs: Vec<&LefDocument> = vec![&tech_doc, &cell_doc];
    all_docs.extend(macro_docs.iter());
    let ExtractedTech {
        layers: routing_layers,
        vias: tech_vias,
    } = extract_tech_layers_and_vias(&all_docs)?;

    let mut lef_macros: BTreeMap<String, &LefMacro> = BTreeMap::new();
    let mut block_masters: Vec<&LefMacro> = Vec::new();
    for doc in &all_docs {
        for m in &doc.macros {
            lef_macros.insert(m.name.clone(), m);
            if is_block(m) {
                block_masters.push(m);
            }
        }
    }

    // Parse optional DEF components.
    let def_text = req
        .def
        .as_deref()
        .map(|p| read_text(p, ir_limits))
        .transpose()?;
    let def_comps = def_text
        .as_deref()
        .map(|t| parse_def_components(t, ir_limits.max_instances))
        .transpose()?
        .unwrap_or_default();

    // Resolve placed hard macros from DEF + floorplan metadata.
    let mut macro_instances: Vec<PdnMacroInstance> = Vec::new();
    let mut seen_macros: BTreeSet<String> = BTreeSet::new();
    let mut stdcell_comps: Vec<(String, Rect)> = Vec::new();

    for c in &def_comps {
        if let Some(&lm) = lef_macros.get(&c.master) {
            if is_block(lm) {
                if seen_macros.insert(c.name.clone()) {
                    let halo = floor.macro_placements.get(&c.name).map_or(0, |p| p.halo);
                    macro_instances.push(macro_from_lef(
                        c.name.clone(),
                        lm,
                        FixedPlacement {
                            x: c.at[0],
                            y: c.at[1],
                            orientation: c.orient,
                            halo,
                        },
                    ));
                }
            } else {
                stdcell_comps.push((
                    c.name.clone(),
                    Rect {
                        lx: c.at[0],
                        ly: c.at[1],
                        ux: c.at[0].saturating_add(lm.size[0]),
                        uy: c.at[1].saturating_add(lm.size[1]),
                    },
                ));
            }
        }
    }

    // Also include macros declared in `floorplan.macro_placements` if no DEF listed them.
    let halo_master_map: BTreeMap<&str, &str> = floor
        .macro_ring_halos
        .iter()
        .map(|h| (h.instance.as_str(), h.master.as_str()))
        .collect();
    for (inst_name, &fp) in &floor.macro_placements {
        if seen_macros.contains(inst_name) {
            continue;
        }
        let resolved_master = halo_master_map
            .get(inst_name.as_str())
            .and_then(|&m| lef_macros.get(m).copied())
            .or_else(|| {
                if block_masters.len() == 1 {
                    Some(block_masters[0])
                } else {
                    block_masters
                        .iter()
                        .copied()
                        .find(|m| inst_name.contains(&m.name))
                }
            });
        if let Some(lm) = resolved_master {
            seen_macros.insert(inst_name.clone());
            macro_instances.push(macro_from_lef(inst_name.clone(), lm, fp));
        }
    }

    let grid = tech_doc
        .manufacturing_grid
        .or(cell_doc.manufacturing_grid)
        .unwrap_or(1)
        .max(1);

    let (derived_crossings, analog_buffer_violations) = derive_def_connectivity_checks(
        def_text.as_deref(),
        &def_comps,
        &lef_macros,
        &spec,
        ir_limits.max_instances.max(65_536),
    );

    let ctx = PdnContext {
        design_name: floor.name.clone(),
        units_per_micron: dbu,
        manufacturing_grid: grid,
        die_area: floor.die_area,
        core_area: floor.core_area,
        site: floor.site.clone(),
        rows: floor.rows.clone(),
        layers: routing_layers.clone(),
        vias: tech_vias.clone(),
        macros: macro_instances.clone(),
        extra_obstructions: Vec::new(),
        extra_cross_domain_nets: derived_crossings,
    };

    // 1. Synthesize exact-DBU multi-VDD PDN geometry + structural checks.
    let mut pdn =
        generate_pdn(&spec, &ctx).map_err(|e| IrError::new("PDN_GENERATE", e.to_string()))?;
    pdn.domain_crossing_violations
        .extend(analog_buffer_violations);
    pdn.domain_crossing_violations.sort();
    pdn.domain_crossing_violations.dedup();

    // 2. Load or synthesize `IrTech` and optional power report.
    let ir_tech = load_or_synthesize_ir_tech(
        &spec,
        &req.spec,
        &all_docs,
        &routing_layers,
        &tech_vias,
        ir_limits,
    )?;
    let ParsedPower {
        table: power_table,
        total_w: power_total_w,
    } = match req.power_report.as_deref() {
        Some(p) => read_power_report(p, ir_limits)?,
        None => ParsedPower {
            table: None,
            total_w: None,
        },
    };

    // 3. Built-in `rustroad-ir` resistive extraction + `PowerGridViolations` + IR-drop/EM per domain & net.
    let mut domain_nets = Vec::new();
    let mut ir_drop_violations = Vec::new();
    let mut total_pg_violations = 0usize;

    let rail_layer_name = spec
        .row_rails
        .as_ref()
        .map(|r| r.layer.as_str())
        .unwrap_or_else(|| routing_layers.first().map_or("Metal1", |l| l.name.as_str()));

    for dom in &spec.domains {
        let reg = dom.region.unwrap_or(floor.core_area);
        let limit_pct = dom
            .ir_drop_limit_pct
            .or(spec.ir_drop_limit_pct)
            .unwrap_or(5.0);

        for (net_name, is_ground) in [(dom.vdd_net.as_str(), false), (dom.vss_net.as_str(), true)] {
            let mut segments = Vec::new();
            let mut rectangles = Vec::new();
            let mut net_wire_count = 0usize;
            for w in pdn
                .wires
                .iter()
                .filter(|w| w.domain == dom.name && w.net == net_name)
            {
                net_wire_count += 1;
                if w.start == w.end {
                    let b = w.bounds();
                    rectangles.push(MetalRect {
                        layer: w.layer.clone(),
                        bbox_dbu: [b.lx, b.ly, b.ux, b.uy],
                    });
                } else {
                    segments.push(SegmentSpec {
                        layer: w.layer.clone(),
                        start: w.start,
                        end: w.end,
                        width_dbu: w.width_dbu,
                    });
                }
            }
            for lr in pdn
                .landing_rects
                .iter()
                .filter(|l| l.domain == dom.name && l.net == net_name)
            {
                rectangles.push(MetalRect {
                    layer: lr.layer.clone(),
                    bbox_dbu: [lr.rect.lx, lr.rect.ly, lr.rect.ux, lr.rect.uy],
                });
            }
            let net_vias: Vec<ViaSpec> = pdn
                .vias
                .iter()
                .filter(|v| v.domain == dom.name && v.net == net_name)
                .map(|v| ViaSpec {
                    at_dbu: v.at_dbu,
                    lower: v.lower_layer.clone(),
                    upper: v.upper_layer.clone(),
                    cut: v.cut_layer.clone(),
                    cuts: v.cuts,
                    bbox_dbu: Some([v.bbox_dbu.lx, v.bbox_dbu.ly, v.bbox_dbu.ux, v.bbox_dbu.uy]),
                })
                .collect();
            let net_pads: Vec<PadSpec> = pdn
                .pads
                .iter()
                .filter(|p| p.domain == dom.name && p.net == net_name)
                .map(|p| PadSpec {
                    at_dbu: p.at_dbu,
                    layer: p.layer.clone(),
                    voltage_v: p.voltage_v,
                    r_pkg_ohm: p.r_pkg_ohm,
                })
                .collect();

            // Build load instances inside this domain:
            // (a) Every placed macro in `reg` with its exact transformed PG pin taps.
            let mut instances: Vec<InstanceSpec> = Vec::new();
            for mac in &macro_instances {
                let fp = mac.footprint();
                let cx = (fp.lx + fp.ux) / 2;
                let cy = (fp.ly + fp.uy) / 2;
                if cx < reg.lx || cx > reg.ux || cy < reg.ly || cy > reg.uy {
                    continue;
                }
                let mut pins = Vec::new();
                for pin in &mac.pg_pins {
                    if pin.is_power == !is_ground {
                        let mut taps = Vec::new();
                        for (layer, local_r) in &pin.shapes {
                            if !ir_tech.layers.contains_key(layer) {
                                continue;
                            }
                            if let Ok(pr) = mac.transform_local(*local_r) {
                                let at: Point = [(pr.lx + pr.ux) / 2, (pr.ly + pr.uy) / 2];
                                let bbox: Bounds = [pr.lx, pr.ly, pr.ux, pr.uy];
                                taps.push(PinTap {
                                    layer: layer.clone(),
                                    at_dbu: at,
                                    bbox_dbu: Some(bbox),
                                });
                            }
                        }
                        pins.push(SupplyPinSpec {
                            name: pin.name.clone(),
                            taps,
                        });
                    }
                }
                if !pins.is_empty() {
                    instances.push(InstanceSpec {
                        name: mac.name.clone(),
                        bbox_dbu: [fp.lx, fp.ly, fp.ux, fp.uy],
                        pins,
                        is_macro: true,
                        is_decap: false,
                        decap_f: None,
                    });
                }
            }

            // (b) Stdcell instances from DEF inside `reg`, or representative load taps on
            //     every row rail segment so every single row rail is verified connected!
            if !stdcell_comps.is_empty() {
                for (cname, r) in &stdcell_comps {
                    let cx = (r.lx + r.ux) / 2;
                    let cy = (r.ly + r.uy) / 2;
                    if cx < reg.lx || cx > reg.ux || cy < reg.ly || cy > reg.uy {
                        continue;
                    }
                    // Tap both bottom and top row rail boundaries of the cell.
                    let taps = vec![
                        PinTap {
                            layer: rail_layer_name.to_string(),
                            at_dbu: [cx, r.ly],
                            bbox_dbu: Some([r.lx, r.ly, r.ux, r.ly + 1]),
                        },
                        PinTap {
                            layer: rail_layer_name.to_string(),
                            at_dbu: [cx, r.uy],
                            bbox_dbu: Some([r.lx, r.uy - 1, r.ux, r.uy]),
                        },
                    ];
                    instances.push(InstanceSpec {
                        name: cname.clone(),
                        bbox_dbu: [r.lx, r.ly, r.ux, r.uy],
                        pins: vec![SupplyPinSpec {
                            name: net_name.to_string(),
                            taps,
                        }],
                        is_macro: false,
                        is_decap: false,
                        decap_f: None,
                    });
                }
            } else {
                // Sample one deterministic load tap at the midpoint of every row rail segment
                // so any disconnected row rail is guaranteed to trigger `UNREACHABLE_SUPPLY_PIN`.
                for (r_idx, rw) in pdn
                    .wires
                    .iter()
                    .filter(|w| w.domain == dom.name && w.net == net_name && w.role == "row_rail")
                    .enumerate()
                {
                    let mx = (rw.start[0] + rw.end[0]) / 2;
                    let my = rw.start[1];
                    let b = rw.bounds();
                    instances.push(InstanceSpec {
                        name: format!("__rail_tap_{}_{}_{r_idx}", dom.name, net_name),
                        bbox_dbu: [b.lx, b.ly, b.ux, b.uy],
                        pins: vec![SupplyPinSpec {
                            name: net_name.to_string(),
                            taps: vec![PinTap {
                                layer: rw.layer.clone(),
                                at_dbu: [mx, my],
                                bbox_dbu: Some([b.lx, b.ly, b.ux, b.uy]),
                            }],
                        }],
                        is_macro: false,
                        is_decap: false,
                        decap_f: None,
                    });
                }
            }

            let mesh_spec = MeshSpec {
                schema: MESH_SCHEMA.into(),
                net: net_name.to_string(),
                is_ground,
                dbu_per_micron: dbu,
                segments,
                rectangles,
                vias: net_vias.clone(),
                pads: net_pads.clone(),
                instances,
            };

            let mesh = extract_mesh(&mesh_spec, &ir_tech, None, ir_limits)?;
            let pgv = mesh.power_grid_violations().clone();
            let floating_islands = pgv
                .items
                .iter()
                .filter(|v| v.code == "FLOATING_PDN_COMPONENT")
                .count();
            let unreachable_pins = pgv
                .items
                .iter()
                .filter(|v| v.code == "UNREACHABLE_SUPPLY_PIN")
                .count();
            let missing_via_landings = pgv
                .items
                .iter()
                .filter(|v| v.code == "MISSING_VIA_LANDING")
                .count();
            let connected = pgv.is_empty();
            total_pg_violations += pgv.items.len();

            let (worst_drop_v, worst_drop_pct, average_drop_v, em_violation_count, ir_drop_pass) =
                if connected {
                    // Determine domain power load.
                    let domain_watts = dom
                        .uniform_power_w
                        .or_else(|| power_total_w.map(|t| t / (spec.domains.len().max(1) as f64)))
                        .unwrap_or(0.05);
                    let power_input = if let Some(table) = &power_table {
                        let filtered: BTreeMap<String, f64> = mesh
                            .instances()
                            .iter()
                            .filter_map(|inst| {
                                table.get(&inst.name).map(|&w| (inst.name.clone(), w))
                            })
                            .collect();
                        if !filtered.is_empty() {
                            PowerInput::Table(filtered)
                        } else {
                            PowerInput::UniformWatts(domain_watts)
                        }
                    } else {
                        PowerInput::UniformWatts(domain_watts)
                    };
                    let loads =
                        attach_power(&mesh, &power_input, dom.nominal_voltage_v, ir_limits)?;
                    let solver_kind = if device != DeviceChoice::Cpu {
                        IrSolverKind::Auto
                    } else if mesh.nodes().len() <= ir_limits.max_direct_nodes {
                        IrSolverKind::Klu
                    } else {
                        IrSolverKind::Auto
                    };
                    let sol = solve_with_device(
                        &mesh,
                        &loads,
                        dom.nominal_voltage_v,
                        solver_kind,
                        None,
                        ir_limits,
                        device,
                    )?;
                    let worst_v = sol.drops_v[sol.worst_node];
                    let worst_pct = (worst_v / dom.nominal_voltage_v) * 100.0;
                    let em = check_em(&mesh, &ir_tech, &sol)?;
                    let pass = worst_pct <= limit_pct;
                    if !pass {
                        let hs = mesh.nodes()[sol.worst_node];
                        ir_drop_violations.push(PdnStructuralViolation {
                            code: "IR_DROP_LIMIT_EXCEEDED".into(),
                            domain: Some(dom.name.clone()),
                            net_a: Some(net_name.to_string()),
                            net_b: None,
                            layer: Some(mesh.layer_name(hs.layer).to_string()),
                            bbox_dbu: Some(Rect {
                                lx: hs.at_dbu[0],
                                ly: hs.at_dbu[1],
                                ux: hs.at_dbu[0] + 1,
                                uy: hs.at_dbu[1] + 1,
                            }),
                            message: format!(
                                "domain {} net {} worst IR drop {:.4}% ({:.3} mV) exceeds {:.4}% limit",
                                dom.name,
                                net_name,
                                worst_pct,
                                worst_v * 1000.0,
                                limit_pct
                            ),
                        });
                    }
                    (
                        Some(worst_v),
                        Some(worst_pct),
                        Some(sol.average_drop_v),
                        em.len(),
                        pass,
                    )
                } else {
                    (None, None, None, 0, false)
                };

            domain_nets.push(DomainNetReport {
                domain: dom.name.clone(),
                net: net_name.to_string(),
                is_ground,
                nominal_voltage_v: dom.nominal_voltage_v,
                ir_drop_limit_pct: limit_pct,
                node_count: mesh.nodes().len(),
                branch_count: mesh.branches().len(),
                wire_count: net_wire_count,
                via_count: net_vias.len(),
                pad_count: net_pads.len(),
                connected,
                floating_islands,
                unreachable_pins,
                missing_via_landings,
                worst_drop_v,
                worst_drop_pct,
                average_drop_v,
                em_violation_count,
                ir_drop_pass,
                power_grid_violations: pgv,
            });
        }
    }

    let total_violations = total_pg_violations
        + pdn.short_violations.len()
        + pdn.obstruction_violations.len()
        + pdn.domain_crossing_violations.len()
        + ir_drop_violations.len();
    let ok = total_violations == 0;

    // 4. Write requested outputs atomically BEFORE failing on violations so callers can
    //    always inspect the generated PDN & exact violation report.
    let mut outputs = Vec::new();
    if let Some(out_pdn) = &req.out_pdn {
        let mut bytes = serde_json::to_vec_pretty(&pdn)
            .map_err(|e| IrError::new("PDN_SERIALIZE", e.to_string()))?;
        bytes.push(b'\n');
        let art =
            write_atomic(out_pdn, &bytes).map_err(|e| IrError::new("IR_IO", e.to_string()))?;
        outputs.push(art);
    }
    if let Some(out_def) = &req.out_def {
        let def_out = splice_def_specialnets(def_text.as_deref(), &floor, &pdn)?;
        let art = write_atomic(out_def, def_out.as_bytes())
            .map_err(|e| IrError::new("IR_IO", e.to_string()))?;
        outputs.push(art);
    }

    let wall_ms = started.elapsed().as_millis() as u64;
    let mut report = PdnReport {
        schema: "rustroad.pdn-report.v1",
        ok,
        command: "rustroad pdn",
        design: floor.name,
        units_per_micron: dbu,
        domain_count: spec.domains.len(),
        wire_count: pdn.wires.len(),
        landing_rect_count: pdn.landing_rects.len(),
        via_count: pdn.vias.len(),
        pad_count: pdn.pads.len(),
        obstruction_count: pdn.obstructions.len(),
        domain_nets,
        short_violations: pdn.short_violations,
        obstruction_violations: pdn.obstruction_violations,
        domain_crossing_violations: pdn.domain_crossing_violations,
        ir_drop_violations,
        total_power_grid_violations: total_pg_violations,
        total_violations,
        deterministic_hash: pdn.deterministic_hash,
        wall_ms,
        outputs,
        status: if ok { "passed" } else { "failed" },
    };

    if let Some(out_report) = &req.out_report {
        let mut bytes = serde_json::to_vec_pretty(&report)
            .map_err(|e| IrError::new("PDN_SERIALIZE", e.to_string()))?;
        bytes.push(b'\n');
        let art =
            write_atomic(out_report, &bytes).map_err(|e| IrError::new("IR_IO", e.to_string()))?;
        report.outputs.push(art);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn def_preserves_the_four_axis_aligned_placements() {
        for orient in Orientation::ALL {
            let stmt = format!(
                "- u sky130_fd_sc_hd__a21oi_1 + PLACED ( -12 34 ) {};",
                orient.as_def_str()
            );
            let comp = parse_one_def_component(&stmt).unwrap().unwrap();
            assert_eq!(comp.at, [-12, 34]);
            assert_eq!(comp.orient, orient);
        }
        assert!(parse_one_def_component("- u inv + FIXED ( 0 0 ) E ;").is_err());
        assert!(parse_one_def_component("- u inv + PLACED ( 0 0 )").is_err());
    }
}
