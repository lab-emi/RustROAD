// SPDX-License-Identifier: Apache-2.0
//! Declarative multi-VDD / hierarchical PDN generator (`rustroad.pdn.v1`).
//!
//! Generates exact-DBU core rings, multi-layer vertical/horizontal straps,
//! standard-cell row rails, per-macro power rings & PG pin taps, stacked vias,
//! and obstruction avoidance across one or more voltage domains.
//!
//! Includes exact-DBU geometric short checking (same-domain PG shorts and
//! cross-domain power shorts), obstruction collision checking, and UPF-style
//! voltage-domain isolation / level-shifter boundary checking. Electrical
//! resistive-grid connectivity (`PowerGridViolations`) and IR-drop/EM checks
//! are run downstream in `rustroad-ir::pdn`.
#![deny(unsafe_code)]

use crate::fixed::FixedPlacement;
use crate::{Error, Rect, Result, Row, Site, transform_rect, valid_object_name};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const PDN_SPEC_SCHEMA: &str = "rustroad.pdn.v1";
pub const PDN_OUTPUT_SCHEMA: &str = "rustroad.pdn-output.v1";

fn default_true() -> bool {
    true
}

/// Resource limits bounding PDN synthesis and structural checking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PdnLimits {
    pub max_domains: usize,
    pub max_rings: usize,
    pub max_straps: usize,
    pub max_macro_rings: usize,
    pub max_wires: usize,
    pub max_vias: usize,
    pub max_obstructions: usize,
    pub max_instances: usize,
    pub max_cross_domain_nets: usize,
    pub max_work: u64,
}

impl Default for PdnLimits {
    fn default() -> Self {
        Self {
            max_domains: 64,
            max_rings: 256,
            max_straps: 256,
            max_macro_rings: 4096,
            max_wires: 500_000,
            max_vias: 2_000_000,
            max_obstructions: 500_000,
            max_instances: 1_000_000,
            max_cross_domain_nets: 200_000,
            max_work: 500_000_000,
        }
    }
}

/// Voltage-source pad specification in exact DBU.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnPadSpec {
    pub at_dbu: [i64; 2],
    pub layer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_v: Option<f64>,
    #[serde(default)]
    pub r_pkg_ohm: f64,
}

/// Declarative voltage domain definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoltageDomainSpec {
    pub name: String,
    pub vdd_net: String,
    pub vss_net: String,
    pub nominal_voltage_v: f64,
    /// Optional domain bounding box in DBU (`None` covers full `core_area`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Rect>,
    /// Optional per-domain maximum static IR drop percentage (e.g. `5.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ir_drop_limit_pct: Option<f64>,
    /// Approved isolation cell masters or instance names for this domain.
    #[serde(default)]
    pub isolation_cells: Vec<String>,
    /// Approved level-shifter masters or instance names for this domain.
    #[serde(default)]
    pub level_shifter_cells: Vec<String>,
    /// Optional explicit voltage source pads; auto-generated on top ring/straps if empty.
    #[serde(default)]
    pub pads: Vec<PdnPadSpec>,
    /// Optional fallback uniform power load (W) when `--power-report` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uniform_power_w: Option<f64>,
}

/// Core/domain power ring specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreRingSpec {
    pub domain: String,
    pub horizontal_layer: String,
    pub vertical_layer: String,
    pub width_dbu: i64,
    pub spacing_dbu: i64,
    /// Positive expands outside domain region (clamped to die); negative insets inside region.
    pub offset_dbu: i64,
    #[serde(default = "default_true")]
    pub connect_vias: bool,
    #[serde(default)]
    pub vdd_only: bool,
}

/// Strap orientation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrapDirection {
    Horizontal,
    Vertical,
}

/// Multi-layer power/ground strap grid specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrapSpec {
    pub domain: String,
    pub layer: String,
    pub direction: StrapDirection,
    pub width_dbu: i64,
    pub pitch_dbu: i64,
    #[serde(default)]
    pub offset_dbu: i64,
    /// Optional spacing between paired VDD and VSS stripes; defaults to `width_dbu`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spacing_dbu: Option<i64>,
    /// Target layers to stitch via stacks to where same-net stripes intersect.
    #[serde(default)]
    pub connect_to: Vec<String>,
    #[serde(default = "default_true")]
    pub extend_to_ring: bool,
    /// Set false to omit via drops on this strap layer (also used in fault-injection tests).
    #[serde(default = "default_true")]
    pub drop_vias: bool,
}

/// Periodic power/return pairs. Offsets refer to the first power centre,
/// spacing is the edge gap. Only complete pairs are legal. If the origin
/// would lose the only pair, centre it on the manufacturing grid instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrapPattern {
    pub pitch: i64,
    pub offset: i64,
}

impl StrapPattern {
    pub fn pairs(
        self,
        low: i64,
        high: i64,
        width: i64,
        spacing: i64,
        grid: i64,
        max_pairs: usize,
    ) -> Result<Vec<[i64; 2]>> {
        let w = i128::from(width);
        let step = i128::from(self.pitch);
        let distance = w + i128::from(spacing);
        let g = i128::from(grid);
        if grid <= 0
            || width <= 0
            || spacing <= 0
            || self.offset < 0
            || step < 2 * distance
            || w % (2 * g) != 0
            || [self.offset, self.pitch, low, high, spacing]
                .iter()
                .any(|x| x % grid != 0)
        {
            return Err(invalid("invalid or off-grid PDN strap pattern"));
        }
        let first = i128::from(low) + w / 2;
        let last = i128::from(high) - w / 2 - distance;
        if first > last {
            return Err(invalid("no legal power/ground pair fits in the core"));
        }
        let mut x = i128::from(low) + i128::from(self.offset);
        if x < first || x > last {
            x = first + (last - first) / (2 * g) * g;
        }
        let mut out = Vec::new();
        while x <= last {
            if out.len() >= max_pairs {
                return Err(budget("PDN strap pair count"));
            }
            // Both centres lie between the i64 input bounds.
            out.push([x as i64, (x + distance) as i64]);
            x += step;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod pattern_tests {
    use super::*;
    #[test]
    fn bounded_paired_straps() {
        let pattern = StrapPattern {
            pitch: 75600,
            offset: 13600,
        };
        let pairs = |end, limit| pattern.pairs(0, end, 2200, 4000, 5, limit);
        assert_eq!(pairs(100000, 2).unwrap(), [[13600, 19800], [89200, 95400]]);
        assert_eq!(pairs(8400, 1).unwrap(), [[1100, 7300]]);
        assert_eq!(pairs(9005, 1).unwrap(), [[1400, 7600]]);
        assert!(pairs(8395, 1).is_err());
        assert!(pairs(100000, 1).is_err());
        assert!(pairs(i64::MAX, 1).is_err());
        assert!(pattern.pairs(0, 100000, 2200, 4000, 0, 2).is_err());
    }
}

/// Per-macro power ring and PG pin-tap specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroRingSpec {
    pub domain: String,
    /// Matches macro instance name or master name (`"*"` or prefix `"foo*"` supported).
    pub macro_pattern: String,
    pub horizontal_layer: String,
    pub vertical_layer: String,
    pub width_dbu: i64,
    pub spacing_dbu: i64,
    pub halo_offset_dbu: i64,
    #[serde(default = "default_true")]
    pub connect_pins: bool,
    #[serde(default)]
    pub connect_to: Vec<String>,
    #[serde(default = "default_true")]
    pub connect_vias: bool,
}

/// Explicit PDN metal obstruction (avoided by generated straps and rails).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnObstruction {
    pub layer: String,
    pub rect: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Standard-cell row rail specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowRailSpec {
    pub layer: String,
    pub width_dbu: i64,
    #[serde(default = "default_true")]
    pub alternating: bool,
    #[serde(default)]
    pub connect_to: Vec<String>,
}

/// Cross-domain signal connection checked for isolation and level-shifter coverage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossDomainNetSpec {
    pub net: String,
    pub source_domain: String,
    pub sink_domain: String,
    pub driver_instance: String,
    pub sink_instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_cell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_master: Option<String>,
}

/// Top-level declarative PDN specification (`schema: "rustroad.pdn.v1"`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnSpec {
    pub schema: String,
    pub domains: Vec<VoltageDomainSpec>,
    #[serde(default)]
    pub rings: Vec<CoreRingSpec>,
    #[serde(default)]
    pub straps: Vec<StrapSpec>,
    #[serde(default)]
    pub macro_rings: Vec<MacroRingSpec>,
    #[serde(default)]
    pub obstructions: Vec<PdnObstruction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_rails: Option<RowRailSpec>,
    #[serde(default)]
    pub cross_domain_nets: Vec<CrossDomainNetSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ir_drop_limit_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ir_tech: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<PdnLimits>,
}

/// Technology layer description passed to the core PDN synthesizer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TechLayerInfo {
    pub name: String,
    pub min_width_dbu: i64,
    pub min_spacing_dbu: i64,
}

/// Technology fixed via description connecting two routing layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TechViaInfo {
    pub name: String,
    pub lower_layer: String,
    pub upper_layer: String,
    pub cut_layer: String,
    pub cuts: u32,
    pub pad_half_dbu: i64,
}

/// Placed hard macro with exact transformed PG pins and internal OBS boxes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdnMacroPin {
    pub name: String,
    pub is_power: bool,
    pub shapes: Vec<(String, Rect)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdnMacroInstance {
    pub name: String,
    pub master: String,
    pub placement: FixedPlacement,
    pub width_dbu: i64,
    pub height_dbu: i64,
    pub pg_pins: Vec<PdnMacroPin>,
    pub obs_shapes: Vec<(String, Rect)>,
    pub signal_pin_shapes: Vec<(String, Rect)>,
}

impl PdnMacroInstance {
    pub fn footprint(&self) -> Rect {
        Rect {
            lx: self.placement.x,
            ly: self.placement.y,
            ux: self.placement.x.saturating_add(self.width_dbu),
            uy: self.placement.y.saturating_add(self.height_dbu),
        }
    }

    pub fn envelope(&self) -> Rect {
        let h = self.placement.halo.max(0);
        Rect {
            lx: self.placement.x.saturating_sub(h),
            ly: self.placement.y.saturating_sub(h),
            ux: self
                .placement
                .x
                .saturating_add(self.width_dbu)
                .saturating_add(h),
            uy: self
                .placement
                .y
                .saturating_add(self.height_dbu)
                .saturating_add(h),
        }
    }

    pub fn transform_local(&self, local: Rect) -> Result<Rect> {
        transform_rect(
            local,
            self.placement.x,
            self.placement.y,
            self.width_dbu,
            self.height_dbu,
            self.placement.orientation,
        )
    }
}

/// Physical context for PDN generation.
#[derive(Clone, Debug)]
pub struct PdnContext {
    pub design_name: String,
    pub units_per_micron: u32,
    pub manufacturing_grid: i64,
    pub die_area: Rect,
    pub core_area: Rect,
    pub site: Site,
    pub rows: Vec<Row>,
    pub layers: Vec<TechLayerInfo>,
    pub vias: Vec<TechViaInfo>,
    pub macros: Vec<PdnMacroInstance>,
    pub extra_obstructions: Vec<PdnObstruction>,
    pub extra_cross_domain_nets: Vec<CrossDomainNetSpec>,
}

/// Generated PDN stripe/ring/rail/tap wire segment in exact DBU.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnWire {
    pub domain: String,
    pub net: String,
    pub is_ground: bool,
    pub role: String,
    pub layer: String,
    pub width_dbu: i64,
    pub start: [i64; 2],
    pub end: [i64; 2],
}

impl PdnWire {
    pub fn bounds(&self) -> Rect {
        let half = self.width_dbu / 2;
        Rect {
            lx: self.start[0].min(self.end[0]).saturating_sub(half),
            ly: self.start[1].min(self.end[1]).saturating_sub(half),
            ux: self.start[0].max(self.end[0]).saturating_add(half),
            uy: self.start[1].max(self.end[1]).saturating_add(half),
        }
    }
}

/// Generated intermediate metal landing rectangle for stacked vias.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnLandingRect {
    pub domain: String,
    pub net: String,
    pub is_ground: bool,
    pub layer: String,
    pub rect: Rect,
}

/// Generated PDN via stack entry in exact DBU.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnVia {
    pub domain: String,
    pub net: String,
    pub is_ground: bool,
    pub via_name: String,
    pub lower_layer: String,
    pub upper_layer: String,
    pub cut_layer: String,
    pub cuts: u32,
    pub at_dbu: [i64; 2],
    pub bbox_dbu: Rect,
}

/// Generated voltage source pad entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnPad {
    pub domain: String,
    pub net: String,
    pub is_ground: bool,
    pub layer: String,
    pub at_dbu: [i64; 2],
    pub voltage_v: Option<f64>,
    pub r_pkg_ohm: f64,
}

/// Structural PDN violation (short, spacing, obstruction collision, or domain-crossing error).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdnStructuralViolation {
    pub code: String,
    pub domain: Option<String>,
    pub net_a: Option<String>,
    pub net_b: Option<String>,
    pub layer: Option<String>,
    pub bbox_dbu: Option<Rect>,
    pub message: String,
}

/// Generated multi-VDD PDN layout + exact structural checks.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedPdn {
    pub schema: String,
    pub design: String,
    pub units_per_micron: u32,
    pub die_area: Rect,
    pub core_area: Rect,
    pub domains: Vec<VoltageDomainSpec>,
    pub wires: Vec<PdnWire>,
    pub landing_rects: Vec<PdnLandingRect>,
    pub vias: Vec<PdnVia>,
    pub pads: Vec<PdnPad>,
    pub obstructions: Vec<PdnObstruction>,
    pub short_violations: Vec<PdnStructuralViolation>,
    pub obstruction_violations: Vec<PdnStructuralViolation>,
    pub domain_crossing_violations: Vec<PdnStructuralViolation>,
    pub work_units: u64,
    pub deterministic_hash: String,
}

struct Meter {
    used: u64,
    max: u64,
}

impl Meter {
    fn new(max: u64) -> Self {
        Self { used: 0, max }
    }
    fn charge(&mut self, n: u64) -> Result<()> {
        let next = self
            .used
            .checked_add(n)
            .filter(|&v| v <= self.max)
            .ok_or_else(|| {
                Error::Budget("PDN_WORK_LIMIT: PDN generation work cap exceeded".into())
            })?;
        self.used = next;
        Ok(())
    }
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

fn budget(msg: impl Into<String>) -> Error {
    Error::Budget(msg.into())
}

fn snap_grid(v: i64, g: i64) -> i64 {
    let g = g.max(1) as i128;
    let x = i128::from(v);
    let snapped = ((x + g.div_euclid(2)).div_euclid(g)) * g;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn snap_up(v: i64, g: i64) -> i64 {
    let g = g.max(1) as i128;
    let x = i128::from(v);
    let snapped = ((x + g - 1).div_euclid(g)) * g;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn snap_down(v: i64, g: i64) -> i64 {
    let g = g.max(1) as i128;
    let x = i128::from(v);
    let snapped = x.div_euclid(g) * g;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn snap_even_width(w: i64, g: i64) -> i64 {
    let step = (g.max(1) * 2).max(2);
    let s = i128::from(step);
    let x = i128::from(w.max(step));
    let rounded = ((x + s - 1).div_euclid(s)) * s;
    rounded.min(i128::from(i64::MAX)) as i64
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.lx < b.ux && b.lx < a.ux && a.ly < b.uy && b.ly < a.uy
}

fn rects_intersect_inclusive(a: Rect, b: Rect) -> Option<Rect> {
    let lx = a.lx.max(b.lx);
    let ly = a.ly.max(b.ly);
    let ux = a.ux.min(b.ux);
    let uy = a.uy.min(b.uy);
    (lx <= ux && ly <= uy).then_some(Rect { lx, ly, ux, uy })
}

fn matches_pattern(pattern: &str, name: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return name.starts_with(prefix);
    }
    pattern == name
}

/// Subtract sorted disjoint blocking intervals `[bl, bu]` from `[start, end]`,
/// returning non-empty sub-intervals outside all blockers.
fn subtract_intervals(
    start: i64,
    end: i64,
    mut blocks: Vec<(i64, i64)>,
    min_len: i64,
) -> Vec<(i64, i64)> {
    if start >= end {
        return Vec::new();
    }
    blocks.sort_unstable();
    let mut out = Vec::new();
    let mut cur = start;
    for (bl, bu) in blocks {
        if bu <= cur {
            continue;
        }
        if bl >= end {
            break;
        }
        if bl > cur && bl - cur >= min_len {
            out.push((cur, bl));
        }
        cur = cur.max(bu);
    }
    if end > cur && end - cur >= min_len {
        out.push((cur, end));
    }
    out
}

/// Shortest deterministic via chain connecting `from_layer` to `to_layer`.
fn find_via_chain<'a>(
    from_layer: &str,
    to_layer: &str,
    vias: &'a [TechViaInfo],
) -> Option<Vec<&'a TechViaInfo>> {
    if from_layer == to_layer {
        return Some(Vec::new());
    }
    let mut adj: BTreeMap<&str, Vec<(&str, &'a TechViaInfo)>> = BTreeMap::new();
    for v in vias {
        adj.entry(v.lower_layer.as_str())
            .or_default()
            .push((v.upper_layer.as_str(), v));
        adj.entry(v.upper_layer.as_str())
            .or_default()
            .push((v.lower_layer.as_str(), v));
    }
    for list in adj.values_mut() {
        list.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    }
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut parent: BTreeMap<&str, (&str, &'a TechViaInfo)> = BTreeMap::new();
    let mut queue = VecDeque::new();
    visited.insert(from_layer);
    queue.push_back(from_layer);
    while let Some(u) = queue.pop_front() {
        if u == to_layer {
            let mut chain = Vec::new();
            let mut cur = to_layer;
            while let Some(&(prev, via)) = parent.get(cur) {
                chain.push(via);
                cur = prev;
            }
            chain.reverse();
            return Some(chain);
        }
        if let Some(neighbors) = adj.get(u) {
            for &(v, via) in neighbors {
                if visited.insert(v) {
                    parent.insert(v, (u, via));
                    queue.push_back(v);
                }
            }
        }
    }
    None
}

pub fn validate_pdn_spec(spec: &PdnSpec, limits: &PdnLimits) -> Result<()> {
    if spec.schema != PDN_SPEC_SCHEMA {
        return Err(invalid(format!(
            "PDN spec schema {} is not {PDN_SPEC_SCHEMA}",
            spec.schema
        )));
    }
    if spec.domains.is_empty() {
        return Err(invalid("PDN spec requires at least one voltage domain"));
    }
    if spec.domains.len() > limits.max_domains {
        return Err(budget("PDN domain count exceeds limit"));
    }
    if spec.rings.len() > limits.max_rings {
        return Err(budget("PDN ring count exceeds limit"));
    }
    if spec.straps.len() > limits.max_straps {
        return Err(budget("PDN strap count exceeds limit"));
    }
    if spec.macro_rings.len() > limits.max_macro_rings {
        return Err(budget("PDN macro_ring count exceeds limit"));
    }
    if spec.obstructions.len() > limits.max_obstructions {
        return Err(budget("PDN obstruction count exceeds limit"));
    }
    if spec.cross_domain_nets.len() > limits.max_cross_domain_nets {
        return Err(budget("PDN cross-domain net count exceeds limit"));
    }
    if spec
        .ir_drop_limit_pct
        .is_some_and(|v| !v.is_finite() || v <= 0.0 || v > 100.0)
    {
        return Err(invalid("PDN ir_drop_limit_pct must be finite in (0, 100]"));
    }
    let mut domain_names = BTreeSet::new();
    for d in &spec.domains {
        if !valid_object_name(&d.name)
            || !valid_object_name(&d.vdd_net)
            || !valid_object_name(&d.vss_net)
            || d.vdd_net == d.vss_net
        {
            return Err(invalid(format!("invalid voltage domain {}", d.name)));
        }
        if !domain_names.insert(d.name.as_str()) {
            return Err(invalid(format!("duplicate voltage domain {}", d.name)));
        }
        if !d.nominal_voltage_v.is_finite() || d.nominal_voltage_v <= 0.0 {
            return Err(invalid(format!(
                "domain {} nominal_voltage_v must be positive",
                d.name
            )));
        }
        if let Some(r) = d.region
            && (r.lx >= r.ux || r.ly >= r.uy)
        {
            return Err(invalid(format!("domain {} region is invalid", d.name)));
        }
        if d.ir_drop_limit_pct
            .is_some_and(|v| !v.is_finite() || v <= 0.0 || v > 100.0)
        {
            return Err(invalid(format!(
                "domain {} ir_drop_limit_pct out of range",
                d.name
            )));
        }
    }
    for r in &spec.rings {
        if !domain_names.contains(r.domain.as_str()) {
            return Err(invalid(format!(
                "ring references unknown domain {}",
                r.domain
            )));
        }
        if r.width_dbu <= 0 || r.spacing_dbu < 0 {
            return Err(invalid(
                "ring width_dbu must be positive and spacing nonnegative",
            ));
        }
    }
    for s in &spec.straps {
        if !domain_names.contains(s.domain.as_str()) {
            return Err(invalid(format!(
                "strap references unknown domain {}",
                s.domain
            )));
        }
        if s.width_dbu <= 0 || s.pitch_dbu <= 0 || s.spacing_dbu.is_some_and(|v| v < 0) {
            return Err(invalid("strap width_dbu and pitch_dbu must be positive"));
        }
    }
    for mr in &spec.macro_rings {
        if !domain_names.contains(mr.domain.as_str()) {
            return Err(invalid(format!(
                "macro_ring references unknown domain {}",
                mr.domain
            )));
        }
        if mr.width_dbu <= 0 || mr.spacing_dbu < 0 || mr.halo_offset_dbu < 0 {
            return Err(invalid("invalid macro_ring width/spacing/halo_offset"));
        }
    }
    Ok(())
}

/// Generate exact-DBU multi-VDD PDN geometry and run structural checks
/// (power/cross-domain shorts, obstruction collisions, and UPF domain crossings).
pub fn generate_pdn(spec: &PdnSpec, ctx: &PdnContext) -> Result<GeneratedPdn> {
    let limits = spec.limits.clone().unwrap_or_default();
    validate_pdn_spec(spec, &limits)?;
    if ctx.units_per_micron == 0 || ctx.manufacturing_grid <= 0 {
        return Err(invalid(
            "invalid PDN technology units or manufacturing grid",
        ));
    }
    let grid = ctx.manufacturing_grid;
    let mut meter = Meter::new(limits.max_work);

    let layer_map: BTreeMap<&str, &TechLayerInfo> =
        ctx.layers.iter().map(|l| (l.name.as_str(), l)).collect();
    let require_layer = |name: &str| -> Result<&TechLayerInfo> {
        layer_map
            .get(name)
            .copied()
            .ok_or_else(|| invalid(format!("PDN layer {name} absent from technology LEF")))
    };

    // Collect all explicit + macro internal OBS + extra obstructions.
    let mut all_obs: Vec<PdnObstruction> = Vec::new();
    all_obs.extend(spec.obstructions.iter().cloned());
    all_obs.extend(ctx.extra_obstructions.iter().cloned());
    for m in &ctx.macros {
        for (layer, local_r) in &m.obs_shapes {
            let r = m.transform_local(*local_r)?;
            all_obs.push(PdnObstruction {
                layer: layer.clone(),
                rect: r,
                reason: Some(format!("macro_obs:{}", m.name)),
            });
        }
    }
    if all_obs.len() > limits.max_obstructions {
        return Err(budget("PDN total obstruction count exceeds limit"));
    }
    let mut obs_by_layer: BTreeMap<String, Vec<Rect>> = BTreeMap::new();
    for o in &all_obs {
        obs_by_layer
            .entry(o.layer.clone())
            .or_default()
            .push(o.rect);
    }

    let domain_region = |d: &VoltageDomainSpec| -> Rect { d.region.unwrap_or(ctx.core_area) };
    let domain_by_name: BTreeMap<&str, &VoltageDomainSpec> =
        spec.domains.iter().map(|d| (d.name.as_str(), d)).collect();

    let mut wires: Vec<PdnWire> = Vec::new();
    let mut landing_rects: Vec<PdnLandingRect> = Vec::new();
    let mut vias: Vec<PdnVia> = Vec::new();
    let mut pads: Vec<PdnPad> = Vec::new();

    let push_wire = |wires: &mut Vec<PdnWire>, w: PdnWire, meter: &mut Meter| -> Result<()> {
        meter.charge(1)?;
        if wires.len() >= limits.max_wires {
            return Err(budget("PDN wire count exceeds max_wires"));
        }
        wires.push(w);
        Ok(())
    };

    // Helper: drop a via stack between `layer_a` and `layer_b` at `at`, adding
    // intermediate landing pads on traversed intermediate layers so resistive extraction
    // always sees continuous metal across stacked vias.
    let drop_via_stack = |domain: &str,
                          net: &str,
                          is_ground: bool,
                          layer_a: &str,
                          layer_b: &str,
                          at: [i64; 2],
                          overlap_w: i64,
                          overlap_h: i64,
                          allow_obs: bool,
                          vias: &mut Vec<PdnVia>,
                          landing_rects: &mut Vec<PdnLandingRect>,
                          meter: &mut Meter|
     -> Result<bool> {
        let Some(chain) = find_via_chain(layer_a, layer_b, &ctx.vias) else {
            return Ok(false);
        };
        if chain.is_empty() {
            return Ok(true);
        }
        // Check intermediate/endpoint obstructions along the stack.
        if !allow_obs {
            let mut cur_layer = layer_a;
            for via_info in &chain {
                let next_layer = if via_info.lower_layer == cur_layer {
                    via_info.upper_layer.as_str()
                } else {
                    via_info.lower_layer.as_str()
                };
                let half = via_info.pad_half_dbu.max(grid);
                let vb = Rect {
                    lx: at[0] - half,
                    ly: at[1] - half,
                    ux: at[0] + half,
                    uy: at[1] + half,
                };
                if let Some(obs_list) = obs_by_layer.get(via_info.cut_layer.as_str())
                    && obs_list.iter().any(|&o| rects_overlap(o, vb))
                {
                    return Ok(false);
                }
                cur_layer = next_layer;
            }
        }

        // Scale cut array count conservatively from overlap area.
        let mut cur_layer = layer_a;
        for (step_idx, via_info) in chain.iter().enumerate() {
            meter.charge(1)?;
            if vias.len() >= limits.max_vias {
                return Err(budget("PDN via count exceeds max_vias"));
            }
            let next_layer = if via_info.lower_layer == cur_layer {
                via_info.upper_layer.as_str()
            } else {
                via_info.lower_layer.as_str()
            };
            let half = via_info.pad_half_dbu.max(grid);
            let pitch = (half * 2).max(1);
            let nx = (overlap_w / pitch).clamp(1, 8) as u32;
            let ny = (overlap_h / pitch).clamp(1, 8) as u32;
            let cuts = via_info
                .cuts
                .max(1)
                .saturating_mul(nx.saturating_mul(ny))
                .min(64);
            let bbox_dbu = Rect {
                lx: at[0] - half,
                ly: at[1] - half,
                ux: at[0] + half,
                uy: at[1] + half,
            };
            vias.push(PdnVia {
                domain: domain.to_string(),
                net: net.to_string(),
                is_ground,
                via_name: via_info.name.clone(),
                lower_layer: via_info.lower_layer.clone(),
                upper_layer: via_info.upper_layer.clone(),
                cut_layer: via_info.cut_layer.clone(),
                cuts,
                at_dbu: at,
                bbox_dbu,
            });
            // Intermediate layer between consecutive vias needs a landing pad rectangle.
            if step_idx + 1 < chain.len() {
                let pad_half = half.max(
                    layer_map
                        .get(next_layer)
                        .map_or(grid, |l| (l.min_width_dbu + 1) / 2),
                );
                let pad_half = snap_even_width(pad_half * 2, grid) / 2;
                landing_rects.push(PdnLandingRect {
                    domain: domain.to_string(),
                    net: net.to_string(),
                    is_ground,
                    layer: next_layer.to_string(),
                    rect: Rect {
                        lx: at[0] - pad_half,
                        ly: at[1] - pad_half,
                        ux: at[0] + pad_half,
                        uy: at[1] + pad_half,
                    },
                });
            }
            cur_layer = next_layer;
        }
        Ok(true)
    };

    // Track per-domain ring bounding extents (for `extend_to_ring` straps).
    let mut domain_ring_extent: BTreeMap<(String, String), Rect> = BTreeMap::new();

    // 1. Core / Domain Rings.
    for ring in &spec.rings {
        require_layer(&ring.horizontal_layer)?;
        require_layer(&ring.vertical_layer)?;
        let dom = domain_by_name[ring.domain.as_str()];
        let reg = domain_region(dom);
        let w = snap_even_width(ring.width_dbu, grid);
        let half = w / 2;
        let sp = ring.spacing_dbu;
        let step = w + sp;

        let nets_to_draw: Vec<(&str, bool, i64)> = if ring.vdd_only {
            vec![(dom.vdd_net.as_str(), false, 0)]
        } else {
            vec![
                (dom.vdd_net.as_str(), false, 0),
                (dom.vss_net.as_str(), true, step),
            ]
        };

        for (net_name, is_ground, extra_off) in nets_to_draw {
            let delta = ring.offset_dbu + extra_off;
            let lx = snap_grid(reg.lx - delta - half, grid)
                .clamp(ctx.die_area.lx + half, ctx.die_area.ux - half);
            let ux = snap_grid(reg.ux + delta + half, grid)
                .clamp(ctx.die_area.lx + half, ctx.die_area.ux - half);
            let ly = snap_grid(reg.ly - delta - half, grid)
                .clamp(ctx.die_area.ly + half, ctx.die_area.uy - half);
            let uy = snap_grid(reg.uy + delta + half, grid)
                .clamp(ctx.die_area.ly + half, ctx.die_area.uy - half);
            if lx >= ux || ly >= uy {
                return Err(invalid(format!(
                    "ring for domain {} net {} collapsed outside die_area",
                    dom.name, net_name
                )));
            }
            domain_ring_extent
                .entry((dom.name.clone(), net_name.to_string()))
                .and_modify(|e| {
                    e.lx = e.lx.min(lx);
                    e.ly = e.ly.min(ly);
                    e.ux = e.ux.max(ux);
                    e.uy = e.uy.max(uy);
                })
                .or_insert(Rect { lx, ly, ux, uy });

            // Bottom & top horizontal ring segments.
            for y in [ly, uy] {
                push_wire(
                    &mut wires,
                    PdnWire {
                        domain: dom.name.clone(),
                        net: net_name.to_string(),
                        is_ground,
                        role: "core_ring".into(),
                        layer: ring.horizontal_layer.clone(),
                        width_dbu: w,
                        start: [lx, y],
                        end: [ux, y],
                    },
                    &mut meter,
                )?;
            }
            // Left & right vertical ring segments.
            for x in [lx, ux] {
                push_wire(
                    &mut wires,
                    PdnWire {
                        domain: dom.name.clone(),
                        net: net_name.to_string(),
                        is_ground,
                        role: "core_ring".into(),
                        layer: ring.vertical_layer.clone(),
                        width_dbu: w,
                        start: [x, ly],
                        end: [x, uy],
                    },
                    &mut meter,
                )?;
            }
            // 4 corner via stacks.
            if ring.connect_vias && ring.horizontal_layer != ring.vertical_layer {
                for corner in [[lx, ly], [ux, ly], [lx, uy], [ux, uy]] {
                    drop_via_stack(
                        &dom.name,
                        net_name,
                        is_ground,
                        &ring.horizontal_layer,
                        &ring.vertical_layer,
                        corner,
                        w,
                        w,
                        false,
                        &mut vias,
                        &mut landing_rects,
                        &mut meter,
                    )?;
                }
            }
        }
    }

    // 2. Standard-Cell Row Rails (clipped to each domain region and outside macro footprints/OBS).
    if let Some(rr) = &spec.row_rails {
        require_layer(&rr.layer)?;
        let rail_w = snap_even_width(rr.width_dbu, grid);
        let half = rail_w / 2;
        let macro_boxes: Vec<Rect> = ctx.macros.iter().map(PdnMacroInstance::envelope).collect();
        let layer_obs = obs_by_layer.get(&rr.layer).map_or(&[][..], Vec::as_slice);

        for dom in &spec.domains {
            let reg = domain_region(dom);
            // Deduplicate shared row rail Y coordinates across rows intersecting `reg`.
            let mut rail_ys: BTreeMap<i64, bool> = BTreeMap::new(); // y -> is_ground
            for (r_idx, row) in ctx.rows.iter().enumerate() {
                let y_bot = row.y;
                let y_top = row.y + ctx.site.height;
                if y_top <= reg.ly || y_bot >= reg.uy {
                    continue;
                }
                let bot_gnd = if rr.alternating { r_idx % 2 == 0 } else { true };
                let top_gnd = !bot_gnd;
                if y_bot >= reg.ly && y_bot <= reg.uy {
                    rail_ys.entry(y_bot).or_insert(bot_gnd);
                }
                if y_top >= reg.ly && y_top <= reg.uy {
                    rail_ys.entry(y_top).or_insert(top_gnd);
                }
            }

            let rail_min_sp = layer_map[rr.layer.as_str()].min_spacing_dbu.max(grid);
            let rail_inset = if dom.region.is_some() {
                half + rail_min_sp
            } else {
                0
            };
            let rail_lx = reg.lx.saturating_add(rail_inset);
            let rail_ux = reg.ux.saturating_sub(rail_inset);

            for (y, is_ground) in rail_ys {
                meter.charge(1)?;
                let net_name = if is_ground {
                    dom.vss_net.as_str()
                } else {
                    dom.vdd_net.as_str()
                };
                let mut blocks = Vec::new();
                for &mb in &macro_boxes {
                    // Clip row rails strictly to macro halo envelopes (matching `cut_rows`)
                    // without shrinking legal boundary stdcell/filler sites; actual M1 OBS
                    // shapes in `layer_obs` below enforce exact `rail_min_sp` clearance.
                    if mb.ly < y && mb.uy > y {
                        blocks.push((mb.lx, mb.ux));
                    }
                }
                for &ob in layer_obs {
                    if ob.ly - rail_min_sp < y + half && ob.uy + rail_min_sp > y - half {
                        blocks.push((ob.lx - rail_min_sp - half, ob.ux + rail_min_sp + half));
                    }
                }
                let ring_ext = if dom.region.is_none() {
                    domain_ring_extent
                        .get(&(dom.name.clone(), net_name.to_string()))
                        .copied()
                } else {
                    None
                };
                let segs =
                    subtract_intervals(rail_lx, rail_ux, blocks, ctx.site.width.max(grid * 2));
                for (mut sx, mut ex) in segs {
                    if let Some(re) = ring_ext {
                        if sx == rail_lx
                            && re.lx < sx
                            && !layer_obs.iter().any(|&ob| {
                                ob.ly - rail_min_sp < y + half
                                    && ob.uy + rail_min_sp > y - half
                                    && ob.lx - rail_min_sp < sx + half
                                    && ob.ux + rail_min_sp > re.lx - half
                            })
                        {
                            sx = re.lx;
                        }
                        if ex == rail_ux
                            && re.ux > ex
                            && !layer_obs.iter().any(|&ob| {
                                ob.ly - rail_min_sp < y + half
                                    && ob.uy + rail_min_sp > y - half
                                    && ob.lx - rail_min_sp < re.ux + half
                                    && ob.ux + rail_min_sp > ex - half
                            })
                        {
                            ex = re.ux;
                        }
                    }
                    let sx = snap_up(sx, grid);
                    let ex = snap_down(ex, grid);
                    if ex > sx {
                        push_wire(
                            &mut wires,
                            PdnWire {
                                domain: dom.name.clone(),
                                net: net_name.to_string(),
                                is_ground,
                                role: "row_rail".into(),
                                layer: rr.layer.clone(),
                                width_dbu: rail_w,
                                start: [sx, y],
                                end: [ex, y],
                            },
                            &mut meter,
                        )?;
                    }
                }
            }
        }
    }

    // 3. Per-Macro Power Rings & Macro PG Pin Taps.
    for mr in &spec.macro_rings {
        require_layer(&mr.horizontal_layer)?;
        require_layer(&mr.vertical_layer)?;
        let dom = domain_by_name[mr.domain.as_str()];
        let reg = domain_region(dom);
        let w = snap_even_width(mr.width_dbu, grid);
        let half = w / 2;
        let step = w + mr.spacing_dbu;

        for mac in &ctx.macros {
            if !matches_pattern(&mr.macro_pattern, &mac.name)
                && !matches_pattern(&mr.macro_pattern, &mac.master)
            {
                continue;
            }
            let fp = mac.footprint();
            let cx = (fp.lx + fp.ux) / 2;
            let cy = (fp.ly + fp.uy) / 2;
            if cx < reg.lx || cx > reg.ux || cy < reg.ly || cy > reg.uy {
                continue;
            }
            let mut ring_rects: BTreeMap<bool, Rect> = BTreeMap::new(); // is_ground -> centerline rect
            for (net_name, is_ground, extra_off) in [
                (dom.vdd_net.as_str(), false, 0i64),
                (dom.vss_net.as_str(), true, step),
            ] {
                let delta = mr.halo_offset_dbu + extra_off;
                let lx = snap_grid(fp.lx - delta - half, grid)
                    .clamp(ctx.die_area.lx + half, ctx.die_area.ux - half);
                let ux = snap_grid(fp.ux + delta + half, grid)
                    .clamp(ctx.die_area.lx + half, ctx.die_area.ux - half);
                let ly = snap_grid(fp.ly - delta - half, grid)
                    .clamp(ctx.die_area.ly + half, ctx.die_area.uy - half);
                let uy = snap_grid(fp.uy + delta + half, grid)
                    .clamp(ctx.die_area.ly + half, ctx.die_area.uy - half);
                ring_rects.insert(is_ground, Rect { lx, ly, ux, uy });

                for y in [ly, uy] {
                    push_wire(
                        &mut wires,
                        PdnWire {
                            domain: dom.name.clone(),
                            net: net_name.to_string(),
                            is_ground,
                            role: "macro_ring".into(),
                            layer: mr.horizontal_layer.clone(),
                            width_dbu: w,
                            start: [lx, y],
                            end: [ux, y],
                        },
                        &mut meter,
                    )?;
                }
                for x in [lx, ux] {
                    push_wire(
                        &mut wires,
                        PdnWire {
                            domain: dom.name.clone(),
                            net: net_name.to_string(),
                            is_ground,
                            role: "macro_ring".into(),
                            layer: mr.vertical_layer.clone(),
                            width_dbu: w,
                            start: [x, ly],
                            end: [x, uy],
                        },
                        &mut meter,
                    )?;
                }
                if mr.connect_vias && mr.horizontal_layer != mr.vertical_layer {
                    for corner in [[lx, ly], [ux, ly], [lx, uy], [ux, uy]] {
                        drop_via_stack(
                            &dom.name,
                            net_name,
                            is_ground,
                            &mr.horizontal_layer,
                            &mr.vertical_layer,
                            corner,
                            w,
                            w,
                            false,
                            &mut vias,
                            &mut landing_rects,
                            &mut meter,
                        )?;
                    }
                }
            }

            // Connect macro PG pin shapes to the macro ring with exact orthogonal stubs + vias.
            if mr.connect_pins {
                for pin in &mac.pg_pins {
                    let is_ground = !pin.is_power;
                    let net_name = if is_ground {
                        dom.vss_net.as_str()
                    } else {
                        dom.vdd_net.as_str()
                    };
                    let ring_c = ring_rects[&is_ground];
                    for (pin_layer, local_rect) in &pin.shapes {
                        if !layer_map.contains_key(pin_layer.as_str()) {
                            continue;
                        }
                        let pr = mac.transform_local(*local_rect)?;
                        // Choose distinct tap positions for power (1/3) vs ground (2/3)
                        // along tall/wide stripes so opposite-polarity stubs stay separated.
                        let span_x = pr.ux - pr.lx;
                        let span_y = pr.uy - pr.ly;
                        let tap_x = snap_grid(
                            if span_x > w * 4 {
                                pr.lx
                                    + if is_ground {
                                        (span_x * 2) / 3
                                    } else {
                                        span_x / 3
                                    }
                            } else {
                                (pr.lx + pr.ux) / 2
                            },
                            grid,
                        )
                        .clamp(pr.lx, pr.ux);
                        let tap_y = snap_grid(
                            if span_y > w * 4 {
                                pr.ly
                                    + if is_ground {
                                        (span_y * 2) / 3
                                    } else {
                                        span_y / 3
                                    }
                            } else {
                                (pr.ly + pr.uy) / 2
                            },
                            grid,
                        )
                        .clamp(pr.ly, pr.uy);
                        // Pick nearest macro ring side (left, right, bottom, top).
                        let d_l = (tap_x - ring_c.lx).abs();
                        let d_r = (ring_c.ux - tap_x).abs();
                        let d_b = (tap_y - ring_c.ly).abs();
                        let d_t = (ring_c.uy - tap_y).abs();
                        let min_d = d_l.min(d_r).min(d_b).min(d_t);

                        let (stub_end, stub_layer, ring_layer) = if min_d == d_l {
                            (
                                [ring_c.lx, tap_y],
                                mr.horizontal_layer.as_str(),
                                mr.vertical_layer.as_str(),
                            )
                        } else if min_d == d_r {
                            (
                                [ring_c.ux, tap_y],
                                mr.horizontal_layer.as_str(),
                                mr.vertical_layer.as_str(),
                            )
                        } else if min_d == d_b {
                            (
                                [tap_x, ring_c.ly],
                                mr.vertical_layer.as_str(),
                                mr.horizontal_layer.as_str(),
                            )
                        } else {
                            (
                                [tap_x, ring_c.uy],
                                mr.vertical_layer.as_str(),
                                mr.horizontal_layer.as_str(),
                            )
                        };
                        let stub_w = snap_even_width(
                            (pr.ux - pr.lx)
                                .min(pr.uy - pr.ly)
                                .min(w)
                                .max(layer_map[stub_layer].min_width_dbu),
                            grid,
                        );
                        // Route the crossing stub on the orthogonal ring layer so outer-ring
                        // stubs bridge cleanly over the inner ring without same-layer shorts.
                        push_wire(
                            &mut wires,
                            PdnWire {
                                domain: dom.name.clone(),
                                net: net_name.to_string(),
                                is_ground,
                                role: "macro_pin_tap".into(),
                                layer: stub_layer.to_string(),
                                width_dbu: stub_w,
                                start: [tap_x, tap_y],
                                end: stub_end,
                            },
                            &mut meter,
                        )?;
                        // Emit a small landing patch on `pin_layer` at `[tap_x, tap_y]` so
                        // resistive extraction always finds the macro pin tap metal.
                        let pin_w = snap_even_width(
                            (pr.ux - pr.lx)
                                .min(pr.uy - pr.ly)
                                .max(layer_map[pin_layer.as_str()].min_width_dbu),
                            grid,
                        );
                        let pin_half = pin_w / 2;
                        landing_rects.push(PdnLandingRect {
                            domain: dom.name.clone(),
                            net: net_name.to_string(),
                            is_ground,
                            layer: pin_layer.clone(),
                            rect: Rect {
                                lx: tap_x - pin_half,
                                ly: tap_y - pin_half,
                                ux: tap_x + pin_half,
                                uy: tap_y + pin_half,
                            },
                        });
                        if mr.connect_vias {
                            if pin_layer.as_str() != stub_layer {
                                drop_via_stack(
                                    &dom.name,
                                    net_name,
                                    is_ground,
                                    pin_layer,
                                    stub_layer,
                                    [tap_x, tap_y],
                                    stub_w,
                                    stub_w,
                                    true,
                                    &mut vias,
                                    &mut landing_rects,
                                    &mut meter,
                                )?;
                            }
                            if stub_layer != ring_layer {
                                drop_via_stack(
                                    &dom.name,
                                    net_name,
                                    is_ground,
                                    stub_layer,
                                    ring_layer,
                                    stub_end,
                                    stub_w,
                                    w,
                                    true,
                                    &mut vias,
                                    &mut landing_rects,
                                    &mut meter,
                                )?;
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Multi-Layer Vertical & Horizontal Straps (clipped around obstructions and
    //    same-domain opposite-net macro rings/taps on the same layer).
    let pre_strap_wire_count = wires.len();
    let pre_strap_landing_count = landing_rects.len();
    let mut strap_wire_ranges: Vec<(usize, usize, &StrapSpec)> = Vec::new();
    for strap in &spec.straps {
        let layer_info = require_layer(&strap.layer)?;
        let min_sp = layer_info.min_spacing_dbu.max(grid);
        let dom = domain_by_name[strap.domain.as_str()];
        let reg = domain_region(dom);
        let w = snap_even_width(strap.width_dbu, grid);
        let half = w / 2;
        let pair_gap = strap.spacing_dbu.unwrap_or(w);
        let pair_step = w + pair_gap;
        let layer_obs = obs_by_layer
            .get(&strap.layer)
            .map_or(&[][..], Vec::as_slice);
        let start_idx = wires.len();

        for (net_name, is_ground, pair_off) in [
            (dom.vdd_net.as_str(), false, 0i64),
            (dom.vss_net.as_str(), true, pair_step),
        ] {
            let mut keepouts: Vec<Rect> = Vec::with_capacity(layer_obs.len() + 16);
            keepouts.extend_from_slice(layer_obs);
            for existing in &wires[..pre_strap_wire_count] {
                if existing.domain == dom.name
                    && existing.layer == strap.layer
                    && existing.net != net_name
                    && (existing.role == "macro_ring" || existing.role == "macro_pin_tap")
                {
                    keepouts.push(existing.bounds());
                }
            }
            for lr in &landing_rects[..pre_strap_landing_count] {
                if lr.domain == dom.name && lr.layer == strap.layer && lr.net != net_name {
                    keepouts.push(lr.rect);
                }
            }
            let ring_ext = if strap.extend_to_ring {
                domain_ring_extent
                    .get(&(dom.name.clone(), net_name.to_string()))
                    .copied()
            } else {
                None
            };
            match strap.direction {
                StrapDirection::Vertical => {
                    let y_lo = ring_ext.map_or(reg.ly, |e| e.ly);
                    let y_hi = ring_ext.map_or(reg.uy, |e| e.uy);
                    let mut x = snap_grid(reg.lx + strap.offset_dbu + pair_off, grid);
                    let mut count = 0usize;
                    while x + half <= reg.ux && count < 100_000 {
                        count += 1;
                        meter.charge(1)?;
                        if x - half >= reg.lx {
                            let mut blocks = Vec::new();
                            for &ob in &keepouts {
                                if ob.lx - min_sp < x + half && ob.ux + min_sp > x - half {
                                    blocks.push((ob.ly - min_sp - half, ob.uy + min_sp + half));
                                }
                            }
                            let segs = subtract_intervals(y_lo, y_hi, blocks, w.max(grid * 2));
                            for (sy, ey) in segs {
                                let sy_s = snap_up(sy, grid);
                                let ey_s = snap_down(ey, grid);
                                if ey_s > sy_s {
                                    push_wire(
                                        &mut wires,
                                        PdnWire {
                                            domain: dom.name.clone(),
                                            net: net_name.to_string(),
                                            is_ground,
                                            role: "strap".into(),
                                            layer: strap.layer.clone(),
                                            width_dbu: w,
                                            start: [x, sy_s],
                                            end: [x, ey_s],
                                        },
                                        &mut meter,
                                    )?;
                                }
                            }
                        }
                        x = x.saturating_add(strap.pitch_dbu);
                    }
                }
                StrapDirection::Horizontal => {
                    let x_lo = ring_ext.map_or(reg.lx, |e| e.lx);
                    let x_hi = ring_ext.map_or(reg.ux, |e| e.ux);
                    let mut y = snap_grid(reg.ly + strap.offset_dbu + pair_off, grid);
                    let mut count = 0usize;
                    while y + half <= reg.uy && count < 100_000 {
                        count += 1;
                        meter.charge(1)?;
                        if y - half >= reg.ly {
                            let mut blocks = Vec::new();
                            for &ob in &keepouts {
                                if ob.ly - min_sp < y + half && ob.uy + min_sp > y - half {
                                    blocks.push((ob.lx - min_sp - half, ob.ux + min_sp + half));
                                }
                            }
                            let segs = subtract_intervals(x_lo, x_hi, blocks, w.max(grid * 2));
                            for (sx, ex) in segs {
                                let sx_s = snap_up(sx, grid);
                                let ex_s = snap_down(ex, grid);
                                if ex_s > sx_s {
                                    push_wire(
                                        &mut wires,
                                        PdnWire {
                                            domain: dom.name.clone(),
                                            net: net_name.to_string(),
                                            is_ground,
                                            role: "strap".into(),
                                            layer: strap.layer.clone(),
                                            width_dbu: w,
                                            start: [sx_s, y],
                                            end: [ex_s, y],
                                        },
                                        &mut meter,
                                    )?;
                                }
                            }
                        }
                        y = y.saturating_add(strap.pitch_dbu);
                    }
                }
            }
        }
        strap_wire_ranges.push((start_idx, wires.len(), strap));
    }

    // 5. Stitch via stacks between crossing same-domain, same-net wires according to
    //    `strap.connect_to`, `macro_ring.connect_to`, and `row_rails.connect_to`.
    let mut connect_pairs: BTreeSet<(String, String, String)> = BTreeSet::new(); // (domain, layer_a, layer_b)
    for strap in &spec.straps {
        if !strap.drop_vias {
            continue;
        }
        for target in &strap.connect_to {
            let (a, b) = if strap.layer <= *target {
                (strap.layer.clone(), target.clone())
            } else {
                (target.clone(), strap.layer.clone())
            };
            connect_pairs.insert((strap.domain.clone(), a, b));
        }
    }
    for mr in &spec.macro_rings {
        if !mr.connect_vias {
            continue;
        }
        for target in &mr.connect_to {
            for rl in [&mr.horizontal_layer, &mr.vertical_layer] {
                let (a, b) = if rl <= target {
                    (rl.clone(), target.clone())
                } else {
                    (target.clone(), rl.clone())
                };
                connect_pairs.insert((mr.domain.clone(), a, b));
            }
        }
    }
    if let Some(rr) = &spec.row_rails {
        for dom in &spec.domains {
            for target in &rr.connect_to {
                let (a, b) = if rr.layer <= *target {
                    (rr.layer.clone(), target.clone())
                } else {
                    (target.clone(), rr.layer.clone())
                };
                connect_pairs.insert((dom.name.clone(), a, b));
            }
        }
    }

    // Index wires by (domain, net, layer) for fast O(K_a * K_b_local) intersection stitching.
    let mut wires_by_key: BTreeMap<(&str, &str, &str), Vec<usize>> = BTreeMap::new();
    for (idx, w) in wires.iter().enumerate() {
        wires_by_key
            .entry((w.domain.as_str(), w.net.as_str(), w.layer.as_str()))
            .or_default()
            .push(idx);
    }

    struct PendingVia {
        domain: String,
        net: String,
        is_ground: bool,
        layer_a: String,
        layer_b: String,
        at: [i64; 2],
        overlap_w: i64,
        overlap_h: i64,
    }
    let mut dropped_keys: BTreeSet<(String, String, String, String, [i64; 2])> = BTreeSet::new();
    let mut pending_vias: Vec<PendingVia> = Vec::new();

    for (dom_name, layer_a, layer_b) in &connect_pairs {
        if layer_a == layer_b {
            continue;
        }
        let dom = domain_by_name[dom_name.as_str()];
        for (net_name, is_ground) in [(dom.vdd_net.as_str(), false), (dom.vss_net.as_str(), true)] {
            let Some(list_a) = wires_by_key.get(&(dom_name.as_str(), net_name, layer_a.as_str()))
            else {
                continue;
            };
            let Some(list_b) = wires_by_key.get(&(dom_name.as_str(), net_name, layer_b.as_str()))
            else {
                continue;
            };
            // Precompute bounds sorted by lx for sweep pruning.
            let mut b_sorted: Vec<(Rect, usize)> = list_b
                .iter()
                .map(|&idx| (wires[idx].bounds(), idx))
                .collect();
            b_sorted.sort_unstable_by_key(|(r, _)| (r.lx, r.ly, r.ux, r.uy));
            let mut max_ux_prefix = Vec::with_capacity(b_sorted.len());
            let mut run_ux = i64::MIN;
            for &(r, _) in &b_sorted {
                run_ux = run_ux.max(r.ux);
                max_ux_prefix.push(run_ux);
            }
            for &ia in list_a {
                let wa = &wires[ia];
                let ba = wa.bounds();
                let end = b_sorted.partition_point(|&(r, _)| r.lx <= ba.ux);
                let mut k = end;
                while k > 0 {
                    k -= 1;
                    if max_ux_prefix[k] < ba.lx {
                        break;
                    }
                    meter.charge(1)?;
                    let (bb, ib) = b_sorted[k];
                    if let Some(ov) = rects_intersect_inclusive(ba, bb) {
                        let wb = &wires[ib];
                        // Compute centerline crossing if orthogonal, else overlap center.
                        let at = [
                            snap_grid((ov.lx + ov.ux) / 2, grid),
                            snap_grid((ov.ly + ov.uy) / 2, grid),
                        ];
                        let key = (
                            dom_name.clone(),
                            net_name.to_string(),
                            layer_a.clone(),
                            layer_b.clone(),
                            at,
                        );
                        if dropped_keys.insert(key) {
                            pending_vias.push(PendingVia {
                                domain: dom_name.clone(),
                                net: net_name.to_string(),
                                is_ground,
                                layer_a: layer_a.clone(),
                                layer_b: layer_b.clone(),
                                at,
                                overlap_w: (ov.ux - ov.lx).max(wa.width_dbu.min(wb.width_dbu)),
                                overlap_h: (ov.uy - ov.ly).max(wa.width_dbu.min(wb.width_dbu)),
                            });
                        }
                    }
                }
            }
        }
    }

    // Build per-(domain, layer) shape index so multi-layer via stacks in Step 5 never
    // drop an intermediate landing pad that shorts or violates spacing with an existing
    // same-domain opposite-net wire (e.g. a TopMetal1->Metal1 stack crossing a Metal4/5
    // macro ring bar).
    let mut dom_layer_shapes: BTreeMap<(String, String), Vec<(String, Rect)>> = BTreeMap::new();
    for w in &wires {
        dom_layer_shapes
            .entry((w.domain.clone(), w.layer.clone()))
            .or_default()
            .push((w.net.clone(), w.bounds()));
    }
    for lr in &landing_rects {
        dom_layer_shapes
            .entry((lr.domain.clone(), lr.layer.clone()))
            .or_default()
            .push((lr.net.clone(), lr.rect));
    }

    for pv in pending_vias {
        if let Some(chain) = find_via_chain(&pv.layer_a, &pv.layer_b, &ctx.vias) {
            let mut cur_layer = pv.layer_a.as_str();
            let mut blocked = false;
            for (step_idx, via_info) in chain.iter().enumerate() {
                let next_layer = if via_info.lower_layer == cur_layer {
                    via_info.upper_layer.as_str()
                } else {
                    via_info.lower_layer.as_str()
                };
                if step_idx + 1 < chain.len() {
                    let half = via_info.pad_half_dbu.max(grid);
                    let pad_half = half.max(
                        layer_map
                            .get(next_layer)
                            .map_or(grid, |l| (l.min_width_dbu + 1) / 2),
                    );
                    let pad_half = snap_even_width(pad_half * 2, grid) / 2;
                    let pad = Rect {
                        lx: pv.at[0] - pad_half,
                        ly: pv.at[1] - pad_half,
                        ux: pv.at[0] + pad_half,
                        uy: pv.at[1] + pad_half,
                    };
                    let min_sp = layer_map
                        .get(next_layer)
                        .map_or(0, |l| l.min_spacing_dbu)
                        .max(0);
                    if let Some(obs_list) = obs_by_layer.get(next_layer)
                        && obs_list.iter().any(|&o| rects_overlap(o, pad))
                    {
                        blocked = true;
                        break;
                    }
                    if let Some(shapes) =
                        dom_layer_shapes.get(&(pv.domain.clone(), next_layer.to_string()))
                        && shapes.iter().any(|(other_net, r)| {
                            other_net != &pv.net
                                && pad.lx < r.ux.saturating_add(min_sp)
                                && r.lx < pad.ux.saturating_add(min_sp)
                                && pad.ly < r.uy.saturating_add(min_sp)
                                && r.ly < pad.uy.saturating_add(min_sp)
                        })
                    {
                        blocked = true;
                        break;
                    }
                }
                cur_layer = next_layer;
            }
            if blocked {
                continue;
            }
        }
        let prev_landings = landing_rects.len();
        drop_via_stack(
            &pv.domain,
            &pv.net,
            pv.is_ground,
            &pv.layer_a,
            &pv.layer_b,
            pv.at,
            pv.overlap_w,
            pv.overlap_h,
            false,
            &mut vias,
            &mut landing_rects,
            &mut meter,
        )?;
        for lr in &landing_rects[prev_landings..] {
            dom_layer_shapes
                .entry((lr.domain.clone(), lr.layer.clone()))
                .or_default()
                .push((lr.net.clone(), lr.rect));
        }
    }

    // Also keep track of strap ranges just for validation/sanity (mark used).
    let _ = strap_wire_ranges.len();

    // 6. Voltage source pads (explicit from spec, or auto-placed on highest metal layer per domain net).
    let layer_rank: BTreeMap<&str, usize> = ctx
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| (l.name.as_str(), i))
        .collect();
    for dom in &spec.domains {
        for (net_name, is_ground) in [(dom.vdd_net.as_str(), false), (dom.vss_net.as_str(), true)] {
            let matching_pads: Vec<&PdnPadSpec> = dom
                .pads
                .iter()
                .filter(|p| p.net.as_deref().is_none_or(|n| n == net_name))
                .collect();
            if !matching_pads.is_empty() {
                for p in matching_pads {
                    pads.push(PdnPad {
                        domain: dom.name.clone(),
                        net: net_name.to_string(),
                        is_ground,
                        layer: p.layer.clone(),
                        at_dbu: p.at_dbu,
                        voltage_v: p.voltage_v,
                        r_pkg_ohm: p.r_pkg_ohm,
                    });
                }
            } else {
                // Auto-place up to 4 perimeter pads on the top-most metal layer present for this net.
                let net_wires: Vec<&PdnWire> = wires
                    .iter()
                    .filter(|w| w.domain == dom.name && w.net == net_name)
                    .collect();
                if let Some(top_layer) = net_wires
                    .iter()
                    .max_by_key(|w| {
                        (
                            layer_rank.get(w.layer.as_str()).copied().unwrap_or(0),
                            w.layer.as_str(),
                        )
                    })
                    .map(|w| w.layer.as_str())
                {
                    let mut top_pts: Vec<[i64; 2]> = net_wires
                        .iter()
                        .filter(|w| w.layer == top_layer)
                        .flat_map(|w| [w.start, w.end])
                        .collect();
                    top_pts.sort_unstable();
                    top_pts.dedup();
                    let mut chosen = Vec::new();
                    if let Some(&first) = top_pts.first() {
                        chosen.push(first);
                    }
                    if let Some(&last) = top_pts.last()
                        && !chosen.contains(&last)
                    {
                        chosen.push(last);
                    }
                    if top_pts.len() >= 4 {
                        for idx in [top_pts.len() / 3, (2 * top_pts.len()) / 3] {
                            let pt = top_pts[idx];
                            if !chosen.contains(&pt) {
                                chosen.push(pt);
                            }
                        }
                    }
                    for at in chosen {
                        pads.push(PdnPad {
                            domain: dom.name.clone(),
                            net: net_name.to_string(),
                            is_ground,
                            layer: top_layer.to_string(),
                            at_dbu: at,
                            voltage_v: Some(if is_ground {
                                0.0
                            } else {
                                dom.nominal_voltage_v
                            }),
                            r_pkg_ohm: 0.0,
                        });
                    }
                }
            }
        }
    }

    // Canonical deterministic ordering & dedup.
    wires.sort();
    wires.dedup();
    landing_rects.sort();
    landing_rects.dedup();
    vias.sort();
    vias.dedup();

    // 7. Exact-DBU multi-net short & spacing checker across ALL domains.
    let short_violations = check_power_shorts(&wires, &landing_rects, &layer_map, &mut meter)?;

    // 8. Exact-DBU obstruction / signal pin collision checker.
    let obstruction_violations =
        check_obstruction_collisions(&wires, &vias, &spec.obstructions, &ctx.macros, &mut meter)?;

    // 9. UPF-style voltage domain crossing isolation / level-shifter checker.
    let domain_crossing_violations = check_domain_crossings(
        spec,
        &ctx.extra_cross_domain_nets,
        &domain_by_name,
        &mut meter,
    )?;

    // 10. Canonical SHA-256 deterministic hash.
    let mut h = Sha256::new();
    h.update(ctx.design_name.as_bytes());
    h.update(b"|pdn|");
    for w in &wires {
        h.update(w.domain.as_bytes());
        h.update(w.net.as_bytes());
        h.update(w.layer.as_bytes());
        h.update(w.width_dbu.to_le_bytes());
        h.update(w.start[0].to_le_bytes());
        h.update(w.start[1].to_le_bytes());
        h.update(w.end[0].to_le_bytes());
        h.update(w.end[1].to_le_bytes());
    }
    for v in &vias {
        h.update(v.domain.as_bytes());
        h.update(v.net.as_bytes());
        h.update(v.via_name.as_bytes());
        h.update(v.at_dbu[0].to_le_bytes());
        h.update(v.at_dbu[1].to_le_bytes());
    }
    let deterministic_hash = format!("{:x}", h.finalize());

    Ok(GeneratedPdn {
        schema: PDN_OUTPUT_SCHEMA.into(),
        design: ctx.design_name.clone(),
        units_per_micron: ctx.units_per_micron,
        die_area: ctx.die_area,
        core_area: ctx.core_area,
        domains: spec.domains.clone(),
        wires,
        landing_rects,
        vias,
        pads,
        obstructions: all_obs,
        short_violations,
        obstruction_violations,
        domain_crossing_violations,
        work_units: meter.used,
        deterministic_hash,
    })
}

/// Sweep-line exact-DBU short & minimum-spacing check between shapes of distinct nets on the same layer.
fn check_power_shorts(
    wires: &[PdnWire],
    landings: &[PdnLandingRect],
    layer_map: &BTreeMap<&str, &TechLayerInfo>,
    meter: &mut Meter,
) -> Result<Vec<PdnStructuralViolation>> {
    #[derive(Clone)]
    struct MetalBox<'a> {
        rect: Rect,
        domain: &'a str,
        net: &'a str,
    }
    let mut by_layer: BTreeMap<&str, Vec<MetalBox<'_>>> = BTreeMap::new();
    for w in wires {
        by_layer
            .entry(w.layer.as_str())
            .or_default()
            .push(MetalBox {
                rect: w.bounds(),
                domain: w.domain.as_str(),
                net: w.net.as_str(),
            });
    }
    for l in landings {
        by_layer
            .entry(l.layer.as_str())
            .or_default()
            .push(MetalBox {
                rect: l.rect,
                domain: l.domain.as_str(),
                net: l.net.as_str(),
            });
    }

    let mut violations = Vec::new();
    for (layer, mut boxes) in by_layer {
        let min_sp = layer_map.get(layer).map_or(0, |l| l.min_spacing_dbu).max(0);
        boxes.sort_unstable_by_key(|b| (b.rect.lx, b.rect.ly, b.rect.ux, b.rect.uy));
        for i in 0..boxes.len() {
            let a = &boxes[i];
            let a_limit = a.rect.ux.saturating_add(min_sp);
            for b in &boxes[(i + 1)..] {
                if b.rect.lx >= a_limit {
                    break;
                }
                meter.charge(1)?;
                if a.net == b.net {
                    continue;
                }
                let direct_overlap = rects_overlap(a.rect, b.rect);
                let spacing_breach = min_sp > 0
                    && a.rect.lx < b.rect.ux.saturating_add(min_sp)
                    && b.rect.lx < a.rect.ux.saturating_add(min_sp)
                    && a.rect.ly < b.rect.uy.saturating_add(min_sp)
                    && b.rect.ly < a.rect.uy.saturating_add(min_sp);
                if direct_overlap || spacing_breach {
                    let cross_domain = a.domain != b.domain;
                    let code = if cross_domain {
                        "CROSS_DOMAIN_POWER_SHORT"
                    } else if direct_overlap {
                        "POWER_GROUND_SHORT"
                    } else {
                        "PDN_SPACING_VIOLATION"
                    };
                    let bbox = Rect {
                        lx: a.rect.lx.max(b.rect.lx),
                        ly: a.rect.ly.max(b.rect.ly),
                        ux: a.rect.ux.min(b.rect.ux).max(a.rect.lx.max(b.rect.lx) + 1),
                        uy: a.rect.uy.min(b.rect.uy).max(a.rect.ly.max(b.rect.ly) + 1),
                    };
                    violations.push(PdnStructuralViolation {
                        code: code.into(),
                        domain: Some(if cross_domain {
                            format!("{}/{}", a.domain, b.domain)
                        } else {
                            a.domain.to_string()
                        }),
                        net_a: Some(a.net.to_string()),
                        net_b: Some(b.net.to_string()),
                        layer: Some(layer.to_string()),
                        bbox_dbu: Some(bbox),
                        message: format!(
                            "{} ({}) and {} ({}) {} on {layer}",
                            a.net,
                            a.domain,
                            b.net,
                            b.domain,
                            if direct_overlap {
                                "short"
                            } else {
                                "violate minimum spacing"
                            }
                        ),
                    });
                    if violations.len() >= 1024 {
                        violations.sort();
                        violations.dedup();
                        return Ok(violations);
                    }
                }
            }
        }
    }
    violations.sort();
    violations.dedup();
    Ok(violations)
}

fn check_obstruction_collisions(
    wires: &[PdnWire],
    vias: &[PdnVia],
    explicit_obs: &[PdnObstruction],
    macros: &[PdnMacroInstance],
    meter: &mut Meter,
) -> Result<Vec<PdnStructuralViolation>> {
    let mut keepouts_by_layer: BTreeMap<&str, Vec<(Rect, String)>> = BTreeMap::new();
    for o in explicit_obs {
        keepouts_by_layer
            .entry(o.layer.as_str())
            .or_default()
            .push((
                o.rect,
                o.reason.clone().unwrap_or_else(|| "obstruction".into()),
            ));
    }
    let mut macro_signal_keepouts: Vec<(String, Rect, String)> = Vec::new();
    for m in macros {
        for (layer, local_r) in &m.signal_pin_shapes {
            let r = m.transform_local(*local_r)?;
            macro_signal_keepouts.push((layer.clone(), r, format!("macro_signal_pin:{}", m.name)));
        }
    }
    for (layer, r, label) in &macro_signal_keepouts {
        keepouts_by_layer
            .entry(layer.as_str())
            .or_default()
            .push((*r, label.clone()));
    }

    let mut violations = Vec::new();
    for w in wires {
        // Macro pin taps are intentionally allowed on macro PG pin layers, not signal pins.
        let wb = w.bounds();
        if let Some(keepouts) = keepouts_by_layer.get(w.layer.as_str()) {
            for (kr, reason) in keepouts {
                meter.charge(1)?;
                if rects_overlap(wb, *kr) {
                    violations.push(PdnStructuralViolation {
                        code: "PDN_OBSTRUCTION_COLLISION".into(),
                        domain: Some(w.domain.clone()),
                        net_a: Some(w.net.clone()),
                        net_b: None,
                        layer: Some(w.layer.clone()),
                        bbox_dbu: Some(Rect {
                            lx: wb.lx.max(kr.lx),
                            ly: wb.ly.max(kr.ly),
                            ux: wb.ux.min(kr.ux),
                            uy: wb.uy.min(kr.uy),
                        }),
                        message: format!(
                            "PDN {} wire on {} collides with {}",
                            w.net, w.layer, reason
                        ),
                    });
                }
            }
        }
    }
    for v in vias {
        for layer in [
            v.lower_layer.as_str(),
            v.upper_layer.as_str(),
            v.cut_layer.as_str(),
        ] {
            if let Some(keepouts) = keepouts_by_layer.get(layer) {
                for (kr, reason) in keepouts {
                    meter.charge(1)?;
                    if rects_overlap(v.bbox_dbu, *kr) {
                        violations.push(PdnStructuralViolation {
                            code: "PDN_OBSTRUCTION_COLLISION".into(),
                            domain: Some(v.domain.clone()),
                            net_a: Some(v.net.clone()),
                            net_b: None,
                            layer: Some(layer.to_string()),
                            bbox_dbu: Some(v.bbox_dbu),
                            message: format!(
                                "PDN via {} on {} collides with {}",
                                v.via_name, layer, reason
                            ),
                        });
                    }
                }
            }
        }
    }
    violations.sort();
    violations.dedup();
    Ok(violations)
}

fn check_domain_crossings(
    spec: &PdnSpec,
    extra: &[CrossDomainNetSpec],
    domain_by_name: &BTreeMap<&str, &VoltageDomainSpec>,
    meter: &mut Meter,
) -> Result<Vec<PdnStructuralViolation>> {
    let mut violations = Vec::new();
    for crossing in spec.cross_domain_nets.iter().chain(extra.iter()) {
        meter.charge(1)?;
        if crossing.source_domain == crossing.sink_domain {
            continue;
        }
        let Some(&src) = domain_by_name.get(crossing.source_domain.as_str()) else {
            violations.push(PdnStructuralViolation {
                code: "UNKNOWN_VOLTAGE_DOMAIN".into(),
                domain: Some(crossing.source_domain.clone()),
                net_a: Some(crossing.net.clone()),
                net_b: None,
                layer: None,
                bbox_dbu: None,
                message: format!(
                    "cross-domain net {} references unknown source domain {}",
                    crossing.net, crossing.source_domain
                ),
            });
            continue;
        };
        let Some(&dst) = domain_by_name.get(crossing.sink_domain.as_str()) else {
            violations.push(PdnStructuralViolation {
                code: "UNKNOWN_VOLTAGE_DOMAIN".into(),
                domain: Some(crossing.sink_domain.clone()),
                net_a: Some(crossing.net.clone()),
                net_b: None,
                layer: None,
                bbox_dbu: None,
                message: format!(
                    "cross-domain net {} references unknown sink domain {}",
                    crossing.net, crossing.sink_domain
                ),
            });
            continue;
        };

        let voltage_differs = (src.nominal_voltage_v - dst.nominal_voltage_v).abs() > 1e-6;
        let matches_any = |allowed: &[String]| -> bool {
            crossing
                .via_cell
                .as_deref()
                .is_some_and(|c| allowed.iter().any(|p| matches_pattern(p, c)))
                || crossing
                    .via_master
                    .as_deref()
                    .is_some_and(|m| allowed.iter().any(|p| matches_pattern(p, m)))
        };

        let has_ls = matches_any(&dst.level_shifter_cells) || matches_any(&src.level_shifter_cells);
        let has_iso =
            matches_any(&dst.isolation_cells) || matches_any(&src.isolation_cells) || has_ls;

        if voltage_differs && !has_ls {
            violations.push(PdnStructuralViolation {
                code: "MISSING_LEVEL_SHIFTER".into(),
                domain: Some(format!("{}->{}", src.name, dst.name)),
                net_a: Some(crossing.net.clone()),
                net_b: None,
                layer: None,
                bbox_dbu: None,
                message: format!(
                    "net {} crosses {} ({:.3}V) -> {} ({:.3}V) from {} to {} without an approved level shifter",
                    crossing.net,
                    src.name,
                    src.nominal_voltage_v,
                    dst.name,
                    dst.nominal_voltage_v,
                    crossing.driver_instance,
                    crossing.sink_instance
                ),
            });
        } else if !has_iso {
            violations.push(PdnStructuralViolation {
                code: "MISSING_ISOLATION_CELL".into(),
                domain: Some(format!("{}->{}", src.name, dst.name)),
                net_a: Some(crossing.net.clone()),
                net_b: None,
                layer: None,
                bbox_dbu: None,
                message: format!(
                    "net {} crosses {} -> {} from {} to {} without an approved isolation cell",
                    crossing.net,
                    src.name,
                    dst.name,
                    crossing.driver_instance,
                    crossing.sink_instance
                ),
            });
        }
    }
    violations.sort();
    violations.dedup();
    Ok(violations)
}
