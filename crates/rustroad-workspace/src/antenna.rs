//! Read-only native process-antenna check of a routed revision.
//!
//! Model (LEF/DEF 5.8 process-antenna semantics, OXIDE1 only): for every
//! routing or cut layer that carries an antenna rule, the routed net is
//! split into partial nets made of the conductors that exist when that layer
//! is fabricated (routing layers at or below it and the cuts below it; for a
//! cut layer, the routing layers below it and the cuts up to it). For each
//! partial net touching gate area the ratio
//!     metal / (gate + ANTENNAGATEPLUSDIFF x diffusion)
//! is compared with the layer limit. Metal is the union side area
//! (perimeter x LEF THICKNESS) for SIDE rules and the union area for AREA
//! rules. The diffusion-dependent rule (scalar or PWL in the connected
//! diffusion area) applies when diffusion is connected; otherwise the
//! non-diffusion rule applies, or the diffusion rule evaluated at zero when
//! the LEF states only that one. Cumulative area/side ratios retain each gate's
//! own damage history over process stages; metal and cut histories are separate.
//! Other oxide models and AREAMINUSDIFF remain explicitly unsupported.
//!
//! Conservative verdict: the native model leaves out cell-internal metal and
//! the foundry decks extract gate area from the layout, so the native ratio
//! reads low against the deck (sky130 clk/met3: 445.6 native vs 470.866
//! Magic, i.e. 5.4 % low; the phase-B1 length sweep bounds the under-read
//! below 8.4 %). A row is therefore `violated` when its ratio exceeds
//! `(1 - safety_margin) x limit` (default margin `DEFAULT_SAFETY_MARGIN` =
//! 0.10, above the measured bound); `exceeds_lef_limit` compares the active
//! ratio to the LEF limit without applying the margin. The foundry deck stays
//! the signoff gate (docs/rtl2gds.md).
//!
//! Inputs are the workspace's own technology/cell LEF sources, re-read and
//! verified by SHA-256, and the routed geometry: wires (LEF width), vias,
//! same-net patches and the routing-layer pin shapes of every terminal.
//! Optional what-if shapes (planted controls) are merged into named nets.
//!
//! Memory/work preflight (Rule 9): per net at most `max_shapes_per_net`
//! shapes (default 200,000; 64 B each with union-find state), pair checks
//! capped by `max_pair_checks` (2e8 total), and per component/layer union
//! grids capped by `max_union_cells` (4M cells, 1 B each). The pipeline
//! fixture uses < 1 MiB. No path, cut or cone is enumerated.
use crate::pdk::read_input;
use crate::routing::build_input_with_owners;
use crate::{Error, Result};
use rustroad_core::connectivity::PinOwner;
use rustroad_core::routing::{self as core_routing, LayerRect};
use rustroad_core::{Limits, Rect};
use rustroad_formats::lef::{self, AntennaRatio, LayerAntenna, PinAntennaKind, RATIO_SCALE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod batch;
mod cut_area;
mod inventory;
mod magic;
mod net_index;
mod presets;
mod repair_groups;
mod report;
mod sidewall_bridge;
pub use batch::{CheckBatchPlan, CheckBatchSummary, check_antenna_batch, read_check_batch_plan};
pub use inventory::{InventoryBounds, InventoryEntry, InventoryReport, antenna_inventory};
pub use magic::{
    MagicAntennaBindings, MagicAntennaInput, MagicFinding, MagicReceiver, bind_sky130_magic_antenna,
};
use net_index::NetIndex;
pub use presets::AntennaPdk;
pub use repair_groups::{
    CloseAntennaReport, CloseAntennaRequest, GroupRepairPlan, GroupRepairPolicy,
    GroupRepairSummary, RankedGroupRepair, ViaOffsetPlan, ViaOffsetSummary, close_antenna,
    plan_ranked_antenna_groups, read_group_repair_plan, read_via_offset_plan,
    repair_antenna_groups, repair_via_offsets,
};
pub use report::{
    AnalysisLimits, NetCoverage, NetObservation, ReportMemoryStats, SelectedAnalysis,
};
use report::{ReportMemory, Reservation, Rows};

pub const ANTENNA_SCHEMA: &str = "rustroad.antenna-check.v1";
/// Fraction of the LEF limit kept as margin for the native verdict; derived
/// from the measured native-vs-deck under-read (module documentation).
pub const DEFAULT_SAFETY_MARGIN: f64 = 0.10;
/// Legacy cumulative ceiling; explicit selected reports use the same hard live cap.
const MAX_REPORT_MEMORY_BYTES: usize = 128 * 1024 * 1024;
// Allocated rows contain the optional area slot even when it serializes away.
const ROW_SLOT_BYTES: usize = mem::size_of::<CheckRow>();
pub const SAFETY_MARGIN_DERIVATION: &str = "native partial-net ratios read low against the \
foundry deck: sky130 clk/met3 445.6 native vs 470.866 Magic (-5.4 %); planted met3 sweep: \
native 379.5 already fails Magic, native 366.6 passes (-5.1 % .. -8.4 %). Margin 0.10 exceeds \
the measured bound; the foundry deck remains the signoff gate.";

fn fail(code: &str, m: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("{code}: {m}"))
}

#[derive(Clone, Debug)]
pub struct AntennaRequest {
    pub extra_shapes: Option<PathBuf>,
    /// Optional built-in process rules in addition to the imported LEF.
    pub pdk: Option<AntennaPdk>,
    /// Optional PDK-pinned process-stage cut-area model.
    pub cut_area_model: Option<PathBuf>,
    /// Explicit read-only subset. Omission preserves the legacy complete inventory.
    pub selected_nets: Option<Vec<String>>,
    pub max_shapes_per_net: usize,
    /// Total retained conductor shapes across all selected logical nets.
    pub max_total_shapes: usize,
    pub max_pair_checks: usize,
    pub max_union_cells: usize,
    pub max_rows: usize,
    /// Total geometry-grid and process-stage work, including cumulative updates.
    pub max_work: usize,
    /// Fraction of each limit kept as margin (0 ..= 0.5).
    pub safety_margin: f64,
    /// Also check every net as one conductor per layer (`whole_net_*` rows):
    /// all of the net's metal on that layer over all of its gate area, with
    /// all of its diffusion. A checker that evaluates a hierarchical
    /// extraction node by node sees the net this way: Magic's `antennacheck`
    /// on a hierarchical extraction ignores the fabrication order of the top
    /// cell's wiring, so a layer jumper does not lower its ratio, while
    /// diffusion anywhere on the net (a driver, a diode) does. Off (the
    /// default) keeps the process-stage rows only.
    pub whole_net: bool,
}
impl Default for AntennaRequest {
    fn default() -> Self {
        Self {
            extra_shapes: None,
            pdk: None,
            cut_area_model: None,
            selected_nets: None,
            max_shapes_per_net: 200_000,
            max_total_shapes: 2_000_000,
            max_pair_checks: 200_000_000,
            max_union_cells: 4_000_000,
            max_rows: 100_000,
            max_work: 200_000_000,
            safety_margin: DEFAULT_SAFETY_MARGIN,
            whole_net: false,
        }
    }
}

/// The margin a report was produced with (also read back by antenna-eco).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyMargin {
    pub fraction: f64,
    pub rule: String,
    pub derivation: String,
}

/// What-if conductor added to a named net (planted control geometry), DBU.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraShape {
    pub net: String,
    pub layer: String,
    pub rect: [i64; 4],
}

/// A limit in physical units: scalar or PWL (diffusion um^2, ratio).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Limit {
    Value { ratio: f64 },
    Pwl { points: Vec<[f64; 2]> },
}
impl Limit {
    fn from_lef(r: &AntennaRatio, dbu2: f64) -> Self {
        let s = RATIO_SCALE as f64;
        match r {
            AntennaRatio::Value(v) => Limit::Value {
                ratio: *v as f64 / s,
            },
            AntennaRatio::Pwl(p) => Limit::Pwl {
                points: p
                    .iter()
                    .map(|q| [q[0] as f64 / dbu2, q[1] as f64 / s])
                    .collect(),
            },
        }
    }
    /// PWL is linear between points and constant beyond the end points.
    pub fn at(&self, diff_um2: f64) -> f64 {
        match self {
            Limit::Value { ratio } => *ratio,
            Limit::Pwl { points } => {
                if diff_um2 <= points[0][0] {
                    return points[0][1];
                }
                for w in points.windows(2) {
                    if diff_um2 <= w[1][0] {
                        let t = (diff_um2 - w[0][0]) / (w[1][0] - w[0][0]);
                        return w[0][1] + t * (w[1][1] - w[0][1]);
                    }
                }
                points[points.len() - 1][1]
            }
        }
    }
}
/// The two LEF statements a check may use and the gate-plus-diff factor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulePair {
    pub keyword_no_diff: String,
    pub no_diff: Option<Limit>,
    pub keyword_with_diff: String,
    pub with_diff: Option<Limit>,
    pub gate_plus_diff: Option<f64>,
}
impl RulePair {
    /// (limit, keyword) for a partial net with `diff_um2` diffusion.
    pub fn limit(&self, diff_um2: f64) -> Option<(f64, String)> {
        let (first, second) = if diff_um2 > 0.0 {
            (
                (&self.with_diff, &self.keyword_with_diff),
                (&self.no_diff, &self.keyword_no_diff),
            )
        } else {
            (
                (&self.no_diff, &self.keyword_no_diff),
                (&self.with_diff, &self.keyword_with_diff),
            )
        };
        first
            .0
            .as_ref()
            .map(|l| (l.at(diff_um2), first.1.clone()))
            .or_else(|| {
                second
                    .0
                    .as_ref()
                    .map(|l| (l.at(diff_um2), second.1.clone()))
            })
    }
    pub fn denominator(&self, gate_um2: f64, diff_um2: f64) -> f64 {
        gate_um2
            + if diff_um2 > 0.0 {
                self.gate_plus_diff.unwrap_or(0.0) * diff_um2
            } else {
                0.0
            }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckRow {
    pub net: String,
    pub layer: String,
    /// side_area | area | cumulative_side_area | cumulative_area, and with
    /// `AntennaRequest::whole_net` also whole_net_side_area | whole_net_area.
    /// For cumulative rows, `ratio` sums historical partial ratios. Area and
    /// denominator fields describe the current process-stage component.
    pub kind: String,
    pub gates: Vec<String>,
    pub diffusions: Vec<String>,
    pub gate_area_um2: f64,
    pub diff_area_um2: f64,
    /// Drawn area, or perimeter times thickness for side-area rows.
    pub metal_um2: f64,
    /// Modeled area used for this stage's ratio when it differs from drawn area.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_metal_um2: Option<f64>,
    pub denominator_um2: f64,
    pub ratio: f64,
    pub limit: f64,
    /// `(1 - safety_margin) x limit`: the native verdict's threshold.
    pub effective_limit: f64,
    pub rule: String,
    pub rules: RulePair,
    /// Conservative native verdict: `ratio > effective_limit`.
    pub violated: bool,
    /// Active model's ratio exceeds the LEF limit without the safety margin.
    pub exceeds_lef_limit: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCheck {
    pub role: String,
    pub path: PathBuf,
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct AntennaScope {
    pub model: &'static str,
    pub routing_scope: &'static str,
    pub oxide: &'static str,
    pub cumulative: String,
    pub side_area: &'static str,
    pub block_ports: &'static str,
    pub cell_internal_metal: &'static str,
    pub checked_layers: Vec<String>,
    pub rule_free_layers: Vec<String>,
    pub extra_shapes: usize,
    /// Digest of the optional model also listed in the report sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut_area_model_sha256: Option<String>,
    pub drc_status: &'static str,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct AntennaStats {
    pub nets: usize,
    /// Rail-tie router nets (a tie-cell input joined to its own supply
    /// rail): supply metal, not checked here; the foundry decks check them.
    #[serde(skip_serializing_if = "is_zero")]
    pub supply_tie_nets_unchecked: usize,
    pub shapes: usize,
    pub partial_nets_checked: usize,
    pub pair_checks: usize,
    pub union_cells: usize,
    pub work: usize,
    pub cumulative_gate_updates: usize,
    pub report_memory_bytes: usize,
    /// Present only for the explicit selected path; the old field stays cumulative.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_memory: Option<ReportMemoryStats>,
}
fn is_zero(n: &usize) -> bool {
    *n == 0
}
#[derive(Clone, Debug, Serialize)]
pub struct NetWorst {
    pub net: String,
    pub worst_ratio_over_limit: f64,
    pub violated: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct AntennaReport {
    pub schema: &'static str,
    pub status: &'static str,
    pub safety_margin: SafetyMargin,
    /// Rows whose active ratio exceeds the un-margined LEF limit.
    pub lef_violations: usize,
    pub workspace_revision: String,
    pub design: String,
    pub dbu_per_micron: u32,
    pub sources: Vec<SourceCheck>,
    pub scope: AntennaScope,
    pub stats: AntennaStats,
    pub violations: usize,
    pub nets: Vec<NetWorst>,
    /// Which rows `checks` holds when not all: `violated` (every violated
    /// row; `selection.coverage[].rows` still counts all evaluated rows).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_rows: Option<&'static str>,
    pub checks: Vec<CheckRow>,
    pub unsupported: Vec<lef::AntennaUnsupported>,
    pub diagnostics: Vec<String>,
    /// Explicit identities, observations, effective limits and physical-source binding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<SelectedAnalysis>,
    // Keep rows and metadata reserved through the CLI's streaming serialization.
    // Caller-created report clones are outside one engine operation's memory scope.
    #[serde(skip)]
    _report_hold: Option<Arc<Reservation>>,
    #[serde(skip)]
    _metadata_hold: Option<Arc<Reservation>>,
}

struct Dsu(Vec<usize>);
impl Dsu {
    fn find(&mut self, mut a: usize) -> usize {
        while self.0[a] != a {
            self.0[a] = self.0[self.0[a]];
            a = self.0[a];
        }
        a
    }
    fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            self.0[hi] = lo;
        }
    }
}
fn touch(a: Rect, b: Rect) -> bool {
    a.lx <= b.ux && b.lx <= a.ux && a.ly <= b.uy && b.ly <= a.uy
}
fn overlap(a: Rect, b: Rect) -> bool {
    a.lx < b.ux && b.lx < a.ux && a.ly < b.uy && b.ly < a.uy
}

fn charge_work(work: &mut usize, count: usize, maximum: usize) -> Result<()> {
    *work = work
        .checked_add(count)
        .filter(|&total| total <= maximum)
        .ok_or_else(|| Error::Budget("ANTENNA: max_work".into()))?;
    Ok(())
}

/// Union area (DBU^2) and perimeter (DBU) of rectangles by coordinate compression.
fn union_area_perimeter(
    rects: &[Rect],
    max_cells: usize,
    used: &mut usize,
    work: &mut usize,
    max_work: usize,
) -> Result<(i128, i128)> {
    let (area, perimeter, _) =
        union_area_perimeter_weighted(rects, |_| 1, max_cells, used, work, max_work)?;
    Ok((area, perimeter))
}

/// The maximum weight covers each occupied tile once, even when duplicate
/// cut records or overlapping rectangles would overcount their raw union.
fn union_area_perimeter_weighted(
    rects: &[Rect],
    weight: impl Fn(&Rect) -> u8,
    max_cells: usize,
    used: &mut usize,
    work: &mut usize,
    max_work: usize,
) -> Result<(i128, i128, Option<i128>)> {
    let mut xs: Vec<i64> = rects.iter().flat_map(|r| [r.lx, r.ux]).collect();
    let mut ys: Vec<i64> = rects.iter().flat_map(|r| [r.ly, r.uy]).collect();
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let (nx, ny) = (xs.len().saturating_sub(1), ys.len().saturating_sub(1));
    let cells = nx
        .checked_mul(ny)
        .ok_or_else(|| Error::Budget("antenna union grid".into()))?;
    if cells > max_cells {
        return Err(Error::Budget(format!(
            "ANTENNA: union grid {cells} cells exceeds max_union_cells {max_cells}"
        )));
    }
    *used += cells;
    charge_work(work, cells.saturating_mul(2), max_work)?;
    let mut grid = vec![0u8; cells];
    for r in rects {
        let weight = weight(r);
        let x0 = xs.partition_point(|&x| x < r.lx);
        let x1 = xs.partition_point(|&x| x < r.ux);
        let y0 = ys.partition_point(|&y| y < r.ly);
        let y1 = ys.partition_point(|&y| y < r.uy);
        charge_work(work, (x1 - x0).saturating_mul(y1 - y0), max_work)?;
        for x in x0..x1 {
            for y in y0..y1 {
                let tile = &mut grid[x * ny + y];
                *tile = (*tile).max(weight);
            }
        }
    }
    let at = |x: isize, y: isize| -> bool {
        x >= 0
            && y >= 0
            && (x as usize) < nx
            && (y as usize) < ny
            && grid[x as usize * ny + y as usize] != 0
    };
    let (mut area, mut perimeter, mut extra_area) = (0i128, 0i128, 0i128);
    for x in 0..nx {
        for y in 0..ny {
            let weight = grid[x * ny + y];
            if weight == 0 {
                continue;
            }
            let dx = i128::from(xs[x + 1] - xs[x]);
            let dy = i128::from(ys[y + 1] - ys[y]);
            let tile_area = dx * dy;
            area += tile_area;
            if weight > 1 {
                extra_area = tile_area
                    .checked_mul(i128::from(weight - 1))
                    .and_then(|a| extra_area.checked_add(a))
                    .ok_or_else(|| Error::Budget("ANTENNA: weighted cut area overflow".into()))?;
            }
            let (xi, yi) = (x as isize, y as isize);
            if !at(xi - 1, yi) {
                perimeter += dy;
            }
            if !at(xi + 1, yi) {
                perimeter += dy;
            }
            if !at(xi, yi - 1) {
                perimeter += dx;
            }
            if !at(xi, yi + 1) {
                perimeter += dx;
            }
        }
    }
    let effective = if extra_area == 0 {
        None
    } else {
        Some(
            area.checked_add(extra_area)
                .ok_or_else(|| Error::Budget("ANTENNA: weighted cut area overflow".into()))?,
        )
    };
    Ok((area, perimeter, effective))
}

#[derive(Debug, PartialEq, Eq)]
struct Shape {
    layer: u32,
    rect: Rect,
    terminal: Option<usize>,
}

fn rules_for(a: &LayerAntenna, dbu2: f64, side: bool, cumulative: bool) -> RulePair {
    let s = RATIO_SCALE as f64;
    let scalar = |v: &Option<i64>| {
        v.map(|x| Limit::Value {
            ratio: x as f64 / s,
        })
    };
    let ratio = |v: &Option<AntennaRatio>| v.as_ref().map(|r| Limit::from_lef(r, dbu2));
    RulePair {
        keyword_no_diff: if cumulative && side {
            "ANTENNACUMSIDEAREARATIO"
        } else if cumulative {
            "ANTENNACUMAREARATIO"
        } else if side {
            "ANTENNASIDEAREARATIO"
        } else {
            "ANTENNAAREARATIO"
        }
        .into(),
        no_diff: if cumulative && side {
            scalar(&a.cum_side_area_ratio)
        } else if cumulative {
            scalar(&a.cum_area_ratio)
        } else if side {
            scalar(&a.side_area_ratio)
        } else {
            scalar(&a.area_ratio)
        },
        keyword_with_diff: if cumulative && side {
            "ANTENNACUMDIFFSIDEAREARATIO"
        } else if cumulative {
            "ANTENNACUMDIFFAREARATIO"
        } else if side {
            "ANTENNADIFFSIDEAREARATIO"
        } else {
            "ANTENNADIFFAREARATIO"
        }
        .into(),
        with_diff: if cumulative && side {
            ratio(&a.cum_diff_side_area_ratio)
        } else if cumulative {
            ratio(&a.cum_diff_area_ratio)
        } else if side {
            ratio(&a.diff_side_area_ratio)
        } else {
            ratio(&a.diff_area_ratio)
        },
        gate_plus_diff: a.gate_plus_diff.map(|v| v as f64 / s),
    }
}

fn check_budgets(request: &AntennaRequest) -> Result<()> {
    if request.max_shapes_per_net == 0
        || request.max_shapes_per_net > 1_000_000
        || request.max_total_shapes == 0
        || request.max_total_shapes > 8_000_000
        || request.max_pair_checks == 0
        || request.max_pair_checks > 2_000_000_000
        || request.max_union_cells == 0
        || request.max_union_cells > 64_000_000
        || request.max_rows == 0
        || request.max_rows > 1_000_000
        || request.max_work == 0
        || request.max_work > 2_000_000_000
    {
        return Err(fail(
            "INVALID_ARGUMENT",
            "antenna budgets outside hard bounds",
        ));
    }
    if !(request.safety_margin.is_finite() && (0.0..=0.5).contains(&request.safety_margin)) {
        return Err(fail(
            "INVALID_ARGUMENT",
            "--safety-margin must be within 0 ..= 0.5",
        ));
    }
    Ok(())
}

/// The LEF antenna data, route technology and layer order of one routed
/// revision, read once per command.
struct Prepared {
    dbu: u32,
    dbu2: f64,
    sources: Vec<SourceCheck>,
    input: core_routing::RouteInput,
    order: Vec<u32>,
    positions: Vec<usize>,
    cut_adjacent: HashMap<u32, (u32, u32)>,
    cut_area: Option<cut_area::Model>,
    sidewall_bridge: Option<sidewall_bridge::Model>,
    layer_rules: HashMap<String, LayerAntenna>,
    layer_rc: HashMap<String, lef::LefLayerRc>,
    deck_thickness_1e4: HashMap<String, i64>,
    pin_contact: Option<(presets::PinContact, usize)>,
    pin_area: HashMap<String, HashMap<String, PinArea>>,
    checked_layers: Vec<String>,
    rule_free_layers: Vec<String>,
    diagnostics: Vec<String>,
    model_partial: bool,
    cumulative: String,
    unsupported: Vec<lef::AntennaUnsupported>,
}

struct PinArea {
    gate: i64,
    diffusion: i64,
    values: Vec<(PinAntennaKind, Option<usize>, i64)>,
    unsupported_qualification: bool,
    contact_area: i128,
    base_history: Option<BaseHistory>,
}

/// A single gate with all of its internal metal on the first routing layer.
/// Only combine PAR and MAXCAR when the two annotations describe the same
/// damage (to LEF ratio precision). Multi-level histories remain unmodeled.
#[derive(Clone, Copy)]
struct BaseHistory {
    rank: usize,
    metal: i64,
    car: i64,
}

fn base_history(pin: &lef::PinAntenna, base: Option<(usize, &str)>) -> Option<BaseHistory> {
    let (rank, layer) = base?;
    if pin.values.len() != 3 || pin.values.iter().any(|v| v.layer.as_deref() != Some(layer)) {
        return None;
    }
    let quantity = |kind| {
        pin.values
            .iter()
            .find(|v| v.kind == kind && v.value > 0)
            .map(|v| v.value)
    };
    let gate = quantity(PinAntennaKind::GateArea)?;
    let metal = quantity(PinAntennaKind::PartialMetalArea)?;
    let car = quantity(PinAntennaKind::MaxAreaCar)?;
    let error = i128::from(metal) * i128::from(RATIO_SCALE) - i128::from(gate) * i128::from(car);
    (error.abs() <= i128::from(gate)).then_some(BaseHistory { rank, metal, car })
}

// A hard block can expose its first port above M1. Its cumulative
// damage may include buried wiring in addition to the metal on the
// exposed layer. Accept a single, fully qualified interface only when
// the declared CAR covers that metal. Carry the entire CAR per gate.
// Diffusion-only outputs contribute metal, never a gate denominator.
fn block_history(pin: &lef::PinAntenna, rank: usize, layer: &str) -> Option<BaseHistory> {
    use PinAntennaKind::{DiffArea, GateArea, MaxAreaCar, PartialMetalArea};
    if pin
        .values
        .iter()
        .any(|v| v.layer.as_deref() != Some(layer) || v.value <= 0)
    {
        return None;
    }
    let get = |kind| pin.values.iter().find(|v| v.kind == kind).map(|v| v.value);
    let metal = get(PartialMetalArea)?;
    let car = match pin.values.len() {
        2 if get(DiffArea).is_some() => 0,
        3 => {
            let gate = get(GateArea)?;
            let car = get(MaxAreaCar)?;
            if i128::from(metal) * i128::from(RATIO_SCALE)
                > i128::from(gate) * (i128::from(car) + 1)
            {
                return None;
            }
            car
        }
        _ => return None,
    };
    Some(BaseHistory { rank, metal, car })
}

impl PinArea {
    fn at(&self, kind: PinAntennaKind, rank: usize, carry: bool) -> i64 {
        self.values
            .iter()
            .filter(|(k, layer, _)| {
                *k == kind && layer.is_none_or(|l| if carry { l <= rank } else { l == rank })
            })
            .max_by_key(|(_, layer, _)| *layer)
            .map_or(0, |(_, _, value)| *value)
    }
}

fn verified_lef(bundle: &crate::pdk::PhysicalBundle, role: &str) -> Result<(String, SourceCheck)> {
    let pin = bundle
        .sources
        .iter()
        .find(|s| s.role == role)
        .ok_or_else(|| {
            fail(
                "ANTENNA_SOURCE",
                format!("workspace has no {role} identity"),
            )
        })?;
    let (text, read) = read_input(&pin.path, 64 * 1024 * 1024, role)?;
    if read.sha256 != pin.sha256 {
        return Err(fail(
            "ANTENNA_SOURCE_CHANGED",
            format!(
                "{} no longer matches the imported sha256",
                pin.path.display()
            ),
        ));
    }
    Ok((
        text,
        SourceCheck {
            role: role.into(),
            path: pin.path.clone(),
            sha256: read.sha256,
        },
    ))
}

fn source_fingerprint(
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    placed: &[rustroad_core::Placed],
    state: &crate::routing::RoutingState,
    sources: &[SourceCheck],
) -> Result<String> {
    report::fingerprint(&(
        ANTENNA_SCHEMA,
        design,
        model,
        placed,
        &state.scope,
        &state.config,
        &state.routes,
        sources,
    ))
}

fn prepare(
    design: &rustroad_core::Design,
    bundle: &crate::pdk::PhysicalBundle,
    placed: &[rustroad_core::Placed],
    state: &crate::routing::RoutingState,
    pdk: Option<AntennaPdk>,
) -> Result<Prepared> {
    // Re-read both LEF sources and require the imported identity.
    let dbu = design.units_per_micron;
    let dbu2 = f64::from(dbu) * f64::from(dbu);
    let mut docs = Vec::new();
    let mut sources = Vec::new();
    for role in ["technology_lef", "cell_lef"] {
        let (text, source) = verified_lef(bundle, role)?;
        let doc = lef::parse_lef(
            &text,
            dbu,
            &lef::LefLimits {
                max_input_bytes: 64 * 1024 * 1024,
                ..Default::default()
            },
        )
        .map_err(|e| fail("ANTENNA_LEF", e))?;
        sources.push(source);
        docs.push(doc);
    }
    let tech = &docs[0];
    let stack: HashMap<&str, usize> = tech
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| (l.name.as_str(), i))
        .collect();
    let mut layer_rules: HashMap<String, LayerAntenna> = docs
        .iter()
        .flat_map(|d| d.antenna.layers.iter())
        .map(|a| (a.layer.clone(), a.clone()))
        .collect();
    let (deck_thickness_1e4, pin_contact) = if let Some(pdk) = pdk {
        let (profile, source) = pdk.profile()?;
        if profile
            .routing_layers
            .iter()
            .any(|name| !stack.contains_key(name.as_str()))
        {
            return Err(fail(
                "ANTENNA_PDK",
                format!("technology LEF does not match {}", pdk.name()),
            ));
        }
        sources.push(source);
        let thickness = profile.add_rules(&mut layer_rules, i64::from(dbu) * i64::from(dbu))?;
        let contact = profile
            .pin_contact
            .map(|contact| {
                let rank = stack.get(contact.layer.as_str()).copied().ok_or_else(|| {
                    fail(
                        "ANTENNA_PDK",
                        format!("technology LEF lacks {}", contact.layer),
                    )
                })?;
                Ok::<_, Error>((contact, rank))
            })
            .transpose()?;
        (thickness, contact)
    } else {
        (HashMap::new(), None)
    };
    // Passive diode cells (`CLASS CORE ANTENNACELL`) contain no MOSFET poly gate
    // in silicon/GDS; some PDK LEFs (e.g. SKY130 `diode_2`) erroneously mirror
    // `ANTENNADIFFAREA` into `ANTENNAGATEAREA`, which would artificially inflate
    // the gate denominator vs foundry GDS antenna checks.
    let diode_macros: std::collections::HashSet<&str> = docs
        .iter()
        .flat_map(|d| &d.macros)
        .filter(|m| {
            m.class.as_deref().is_some_and(|c| {
                c.split_whitespace()
                    .any(|tok| tok.eq_ignore_ascii_case("ANTENNACELL"))
            })
        })
        .map(|m| m.name.as_str())
        .collect();
    let blocks: std::collections::HashSet<&str> = docs
        .iter()
        .flat_map(|d| &d.macros)
        .filter(|m| {
            m.class
                .as_deref()
                .is_some_and(|s| s.split_whitespace().next() == Some("BLOCK"))
        })
        .map(|m| m.name.as_str())
        .collect();
    let base_layer = tech
        .layers
        .iter()
        .enumerate()
        .find(|(_, layer)| layer.kind.as_deref() == Some("ROUTING"))
        .map(|(i, layer)| (i, layer.name.as_str()));
    let mut pin_area: HashMap<String, HashMap<String, PinArea>> = HashMap::new();
    for d in &docs {
        for p in &d.antenna.pins {
            let is_diode_cell = diode_macros.contains(p.macro_name.as_str()) && p.diff_area > 0;
            let mut unsupported_qualification = p.layer_qualified && p.values.is_empty();
            let base_history = base_history(p, base_layer)
                .or_else(|| {
                    if !blocks.contains(p.macro_name.as_str()) {
                        return None;
                    }
                    let layer = p.values.first()?.layer.as_deref()?;
                    let rank = *stack.get(layer)?;
                    if tech.layers[rank].kind.as_deref() != Some("ROUTING") {
                        return None;
                    }
                    block_history(p, rank, layer)
                })
                .filter(|_| !is_diode_cell);
            unsupported_qualification |= base_history.is_none()
                && p.values.iter().any(|value| {
                    !matches!(
                        value.kind,
                        PinAntennaKind::GateArea | PinAntennaKind::DiffArea
                    ) && !pin_contact.as_ref().is_some_and(|(contact, _)| {
                        value.kind == PinAntennaKind::PartialCutArea
                            && value.layer.as_deref() == Some(contact.layer.as_str())
                    })
                });
            let values = p
                .values
                .iter()
                .filter(|v| !(is_diode_cell && v.kind == PinAntennaKind::GateArea))
                .map(|v| {
                    let rank = v.layer.as_deref().and_then(|name| stack.get(name).copied());
                    unsupported_qualification |= v.layer.is_some() && rank.is_none();
                    (v.kind, rank, v.value)
                })
                .collect();
            let contact_area = p
                .values
                .iter()
                .find_map(|value| {
                    pin_contact
                        .as_ref()
                        .filter(|(contact, _)| {
                            value.kind == PinAntennaKind::PartialCutArea
                                && value.layer.as_deref() == Some(contact.layer.as_str())
                        })
                        .map(|_| i128::from(value.value))
                })
                .unwrap_or_default();
            pin_area.entry(p.macro_name.clone()).or_default().insert(
                p.pin.clone(),
                PinArea {
                    gate: if is_diode_cell { 0 } else { p.gate_area },
                    diffusion: p.diff_area,
                    values,
                    unsupported_qualification,
                    contact_area,
                    base_history,
                },
            );
        }
    }
    if let Some((contact, _)) = &pin_contact {
        let mut work = 0;
        let defaults = AntennaRequest::default();
        for master in docs.iter().flat_map(|doc| &doc.macros) {
            let Some(areas) = pin_area.get_mut(&master.name) else {
                continue;
            };
            for pin in &master.pins {
                let Some(area) = areas.get_mut(&pin.name) else {
                    continue;
                };
                if area.contact_area > 0 {
                    continue;
                }
                let mut rects = Vec::new();
                for geometry in pin.ports.iter().flat_map(|port| &port.geometries) {
                    match geometry {
                        lef::LefGeometry::Rect {
                            layer,
                            rect: [lx, ly, ux, uy],
                        } if layer == &contact.layer => {
                            rects.push(Rect {
                                lx: *lx,
                                ly: *ly,
                                ux: *ux,
                                uy: *uy,
                            });
                        }
                        lef::LefGeometry::Polygon { layer, .. } if layer == &contact.layer => {
                            area.unsupported_qualification = true;
                        }
                        _ => {}
                    }
                }
                if !rects.is_empty() {
                    area.contact_area = union_area_perimeter(
                        &rects,
                        defaults.max_union_cells,
                        &mut 0,
                        &mut work,
                        defaults.max_work,
                    )?
                    .0;
                }
            }
        }
    }
    let unsupported: Vec<_> = docs
        .iter()
        .flat_map(|d| d.antenna.unsupported.iter().cloned())
        .collect();
    let (input, _owners) =
        build_input_with_owners(design, bundle, placed, &state.config, state.scope)?;
    // Stack position of every route layer and the cut adjacency from the vias.
    let mut position = Vec::with_capacity(input.layers.len());
    for l in &input.layers {
        position.push(*stack.get(l.name.as_str()).ok_or_else(|| {
            fail(
                "ANTENNA_LEF",
                format!("route layer {} absent from the technology LEF", l.name),
            )
        })?);
    }
    let mut cut_adjacent: HashMap<u32, (u32, u32)> = HashMap::new();
    for v in &input.vias {
        for s in &v.shapes {
            if input.layers[s.layer as usize].vertical.is_none()
                && let Some(old) = cut_adjacent.insert(s.layer, (v.lower, v.upper))
                && old != (v.lower, v.upper)
            {
                return Err(fail(
                    "ANTENNA_LEF",
                    "a cut layer joins different layer pairs",
                ));
            }
        }
    }
    // Layers to check, bottom-up.
    let mut order: Vec<u32> = (0..input.layers.len() as u32).collect();
    if order.len() > 256 {
        return Err(Error::Budget("ANTENNA: at most256 process layers".into()));
    }
    order.sort_by_key(|&i| position[i as usize]);
    let mut checked_layers = Vec::new();
    let mut rule_free_layers = Vec::new();
    let mut diagnostics = Vec::new();
    let mut partial = false;
    if state.scope != crate::routing::RouteScope::All {
        diagnostics.push("ANTENNA_PARTIAL_ROUTING: only clock nets were routed; data-net antenna verification is incomplete".into());
    }
    let cumulative_side = layer_rules
        .values()
        .any(|a| a.cum_side_area_ratio.is_some() || a.cum_diff_side_area_ratio.is_some());
    for &i in &order {
        let name = input.layers[i as usize].name.as_str();
        if layer_rules
            .get(name)
            .is_some_and(|a| a.area_minus_diff.is_some())
        {
            diagnostics.push(format!(
                "ANTENNA_UNMODELED: {name} states an AREAMINUSDIFF rule"
            ));
            partial = true;
        }
        if cumulative_side
            && input.layers[i as usize].vertical.is_some()
            && layer_rules.get(name).is_none_or(|a| a.thickness.is_none())
            && !deck_thickness_1e4.contains_key(name)
        {
            diagnostics.push(format!("ANTENNA_NO_THICKNESS: {name} contributes to cumulative side history but has no THICKNESS"));
            partial = true;
        }
        let has_ratio = |a: &&LayerAntenna| {
            a.area_ratio.is_some()
                || a.diff_area_ratio.is_some()
                || a.side_area_ratio.is_some()
                || a.diff_side_area_ratio.is_some()
                || a.cum_area_ratio.is_some()
                || a.cum_diff_area_ratio.is_some()
                || a.cum_side_area_ratio.is_some()
                || a.cum_diff_side_area_ratio.is_some()
        };
        match layer_rules.get(name).filter(has_ratio) {
            None => rule_free_layers.push(name.to_string()),
            Some(a) => {
                let side = a.side_area_ratio.is_some()
                    || a.diff_side_area_ratio.is_some()
                    || a.cum_side_area_ratio.is_some()
                    || a.cum_diff_side_area_ratio.is_some();
                if side && a.thickness.is_none() && !deck_thickness_1e4.contains_key(name) {
                    diagnostics.push(format!("ANTENNA_NO_THICKNESS: {name} has a side-area rule but no THICKNESS; side checks skipped"));
                    partial = true;
                }
                if a.model.as_deref().is_some_and(|m| m != "OXIDE1") {
                    partial = true;
                }
                checked_layers.push(name.to_string());
            }
        }
    }
    if let Some((contact, _)) = &pin_contact {
        checked_layers.insert(0, contact.layer.clone());
    }
    let cumulative = if layer_rules.values().any(|a| {
        a.cum_area_ratio.is_some()
            || a.cum_diff_area_ratio.is_some()
            || a.cum_side_area_ratio.is_some()
            || a.cum_diff_side_area_ratio.is_some()
    }) {
        "per_gate_process_stage_dp".to_string()
    } else {
        "not_present_in_lef".to_string()
    };
    if !unsupported.is_empty() {
        partial = true;
        diagnostics.push(format!(
            "ANTENNA_UNSUPPORTED: {} LEF antenna statements are not modeled (see unsupported)",
            unsupported.len()
        ));
    }
    Ok(Prepared {
        dbu,
        dbu2,
        sources,
        input,
        order,
        positions: position,
        cut_adjacent,
        cut_area: None,
        sidewall_bridge: None,
        layer_rules,
        layer_rc: tech
            .layer_rc
            .iter()
            .map(|(name, rc)| (name.clone(), rc.clone()))
            .collect(),
        deck_thickness_1e4,
        pin_contact,
        pin_area,
        checked_layers,
        rule_free_layers,
        diagnostics,
        model_partial: partial,
        cumulative,
        unsupported,
    })
}

fn sidewall_area(
    prep: &Prepared,
    layer: &str,
    rule: &LayerAntenna,
    perimeter: i128,
) -> Option<f64> {
    rule.thickness
        .map(|thickness| (perimeter * i128::from(thickness)) as f64 / prep.dbu2)
        .or_else(|| {
            prep.deck_thickness_1e4.get(layer).map(|&thickness| {
                (perimeter * i128::from(thickness)) as f64 / (f64::from(prep.dbu) * 10_000.0)
            })
        })
}

/// Logical routed nets of `routes` (rail-tie router nets have ids past the
/// connectivity nets and are skipped).
fn logical_routed(routes: &core_routing::Routes, logical: u32) -> BTreeSet<u32> {
    routes
        .nets
        .iter()
        .copied()
        .filter(|&n| n < logical)
        .collect()
}

/// Conductor shapes of the nets in `only` (all logical routed nets when
/// `None`): wires (LEF width), vias, patches and routing-layer pin shapes.
fn net_shapes(
    prep: &Prepared,
    routes: &core_routing::Routes,
    routed: &BTreeSet<u32>,
    only: Option<u32>,
    selected: Option<&BTreeSet<u32>>,
    request: &AntennaRequest,
) -> Result<BTreeMap<u32, Vec<Shape>>> {
    let input = &prep.input;
    let keep = |n: u32| {
        routed.contains(&n)
            && only.is_none_or(|o| o == n)
            && selected.is_none_or(|nets| nets.contains(&n))
    };
    let mut per_net: BTreeMap<u32, Vec<Shape>> = BTreeMap::new();
    let mut total = 0;
    let mut push = |net: u32, shape: Shape| -> Result<()> {
        if total >= request.max_total_shapes {
            return Err(Error::Budget("ANTENNA: max_total_shapes".into()));
        }
        let shapes = per_net.entry(net).or_default();
        if shapes.len() >= request.max_shapes_per_net {
            return Err(Error::Budget("ANTENNA: max_shapes_per_net".into()));
        }
        shapes.push(shape);
        total += 1;
        Ok(())
    };
    for w in routes.wires.iter().filter(|w| keep(w.net)) {
        let width = input.layers[w.layer as usize].width;
        push(
            w.net,
            Shape {
                layer: w.layer,
                rect: core_routing::wire_rect(w, width)?,
                terminal: None,
            },
        )?;
    }
    for v in routes.vias.iter().filter(|v| keep(v.net)) {
        let via = input
            .vias
            .get(v.kind as usize)
            .ok_or_else(|| fail("ANTENNA_ROUTES", "via kind outside the technology"))?;
        for LayerRect { layer, rect } in &via.shapes {
            push(
                v.net,
                Shape {
                    layer: *layer,
                    rect: core_routing::shifted(*rect, v.at)?,
                    terminal: None,
                },
            )?;
        }
    }
    for p in routes.patches.iter().filter(|p| keep(p.net)) {
        push(
            p.net,
            Shape {
                layer: p.layer,
                rect: p.rect,
                terminal: None,
            },
        )?;
    }
    for (ti, t) in input.terminals.iter().enumerate() {
        if !keep(t.net) {
            continue;
        }
        for s in &t.shapes {
            push(
                t.net,
                Shape {
                    layer: s.layer,
                    rect: s.rect,
                    terminal: Some(ti),
                },
            )?;
        }
    }
    Ok(per_net)
}

fn terminal_area(
    prep: &Prepared,
    model: &rustroad_core::connectivity::ConnectedDesign,
    ti: usize,
    layer: Option<u32>,
) -> (i64, i64, bool) {
    let rank = layer.map_or(usize::MAX, |l| prep.positions[l as usize]);
    pin_antenna(prep, model, ti).map_or((0, 0, false), |area| area_at(area, rank))
}

fn area_at(area: &PinArea, rank: usize) -> (i64, i64, bool) {
    if area.values.is_empty() {
        return (area.gate, area.diffusion, area.unsupported_qualification);
    }
    (
        area.at(PinAntennaKind::GateArea, rank, true),
        area.at(PinAntennaKind::DiffArea, rank, true),
        area.unsupported_qualification,
    )
}

fn pin_antenna<'a>(
    prep: &'a Prepared,
    model: &rustroad_core::connectivity::ConnectedDesign,
    ti: usize,
) -> Option<&'a PinArea> {
    let t = &prep.input.terminals[ti];
    match model.pins[t.pin as usize].owner {
        PinOwner::Instance { instance, terminal } => {
            let master = &model.masters[model.instance_masters[instance as usize] as usize];
            let pin = &master.pins[terminal as usize].name;
            prep.pin_area
                .get(master.name.as_str())
                .and_then(|pins| pins.get(pin.as_str()))
        }
        PinOwner::Port { .. } => None,
    }
}

/// Terminal name, LEF gate and diffusion area (DBU^2) and LAYER qualification.
fn terminal_info(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    ti: usize,
    layer: Option<u32>,
) -> (String, i64, i64, bool) {
    let (gate, diffusion, partial) = terminal_area(prep, model, ti, layer);
    let name = match model.pins[prep.input.terminals[ti].pin as usize].owner {
        PinOwner::Instance { instance, terminal } => {
            let master = &model.masters[model.instance_masters[instance as usize] as usize];
            format!(
                "{}/{}",
                design.cells[instance as usize].name, master.pins[terminal as usize].name
            )
        }
        PinOwner::Port { port, bit } => model.ports[port as usize].bits[bit as usize].clone(),
    };
    (name, gate, diffusion, partial)
}

#[derive(Default)]
struct ComponentAreas {
    internal_metal: i128,
    gate: i64,
    diffusion: i64,
    terminals: usize,
    gates: Vec<(usize, String)>,
    diffusions: Vec<String>,
}

fn report_scratch_bytes(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    shapes: &[Shape],
) -> Result<usize> {
    let mut names = 0usize;
    let terminals: BTreeSet<_> = shapes.iter().filter_map(|s| s.terminal).collect();
    for terminal in terminals {
        let pin = &model.pins[prep.input.terminals[terminal].pin as usize];
        let bytes = match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let master = &model.masters[model.instance_masters[instance as usize] as usize];
                design.cells[instance as usize].name.len()
                    + master.pins[terminal as usize].name.len()
                    + master.name.len()
                    + 1
            }
            PinOwner::Port { port, bit } => model.ports[port as usize].bits[bit as usize].len(),
        };
        names = names
            .checked_add(bytes.saturating_mul(4) + 512)
            .ok_or_else(|| Error::Budget("ANTENNA: report scratch names".into()))?;
    }
    let pwl = prep
        .layer_rules
        .values()
        .map(|rule| {
            [
                &rule.diff_area_ratio,
                &rule.diff_side_area_ratio,
                &rule.cum_diff_area_ratio,
                &rule.cum_diff_side_area_ratio,
            ]
            .into_iter()
            .map(|value| match value {
                Some(AntennaRatio::Pwl(points)) => {
                    points.len().saturating_mul(mem::size_of::<[f64; 2]>())
                }
                _ => 0,
            })
            .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    names
        .checked_add(pwl.saturating_mul(2))
        .and_then(|n| n.checked_add(8192))
        .ok_or_else(|| Error::Budget("ANTENNA: report scratch rules".into()))
}

#[derive(Default)]
struct GateDamage {
    routing: f64,
    side: f64,
    cut: f64,
}
impl GateDamage {
    fn for_kind(&mut self, side: bool, cut: bool) -> &mut f64 {
        if side {
            &mut self.side
        } else if cut {
            &mut self.cut
        } else {
            &mut self.routing
        }
    }
}

/// Partial-net rows of one net (every checked layer with gate area).
#[allow(clippy::too_many_arguments)]
fn evaluate_net(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    net: u32,
    shapes: &[Shape],
    request: &AntennaRequest,
    stats: &mut AntennaStats,
    qualified: &mut bool,
    memory: Option<&ReportMemory>,
) -> Result<Rows> {
    let input = &prep.input;
    let dbu2 = prep.dbu2;
    let keep = 1.0 - request.safety_margin;
    let mut rows = Rows::new(memory)?;
    let _scratch_hold = if let Some(memory) = memory {
        charge_work(
            &mut stats.work,
            shapes.len() + prep.layer_rules.len(),
            request.max_work,
        )?;
        let bridge_bytes = prep
            .sidewall_bridge
            .as_ref()
            .map_or(0, |_| sidewall_bridge::scratch_bytes(shapes.len()));
        Some(
            memory.reserve(
                report_scratch_bytes(prep, design, model, shapes)?
                    .checked_add(bridge_bytes)
                    .ok_or_else(|| Error::Budget("ANTENNA: sidewall bridge scratch".into()))?,
            )?,
        )
    } else {
        None
    };
    stats.nets += 1;
    stats.shapes += shapes.len();
    if shapes.len() > request.max_shapes_per_net {
        return Err(Error::Budget(format!(
            "ANTENNA: net {} has {} shapes (max_shapes_per_net {})",
            model.nets[net as usize].name,
            shapes.len(),
            request.max_shapes_per_net
        )));
    }
    let net_name = model.nets[net as usize].name.clone();
    let mut by_layer: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, s) in shapes.iter().enumerate() {
        by_layer.entry(s.layer).or_default().push(i);
    }
    for list in by_layer.values_mut() {
        list.sort_by_key(|&i| (shapes[i].rect.lx, i));
    }
    let mut dsu = Dsu((0..shapes.len()).collect());
    let mut first_of_terminal: HashMap<usize, usize> = HashMap::new();
    // A gate has one component at each fabrication step. Its history survives
    // later component merges; averaging the histories would lose the worst gate.
    let mut damage: HashMap<usize, GateDamage> = HashMap::new();
    presets::check_pin_contacts(
        prep,
        design,
        model,
        &net_name,
        shapes,
        request,
        stats,
        &mut rows,
        &mut damage,
    )?;
    let mut added = vec![false; shapes.len()];
    for &layer in &prep.order {
        // No metal of this net on this layer: nothing to add or check.
        let Some(list) = by_layer.get(&layer) else {
            continue;
        };
        for &i in list {
            added[i] = true;
            if let Some(t) = shapes[i].terminal {
                match first_of_terminal.get(&t) {
                    Some(&f) => dsu.union(f, i),
                    None => {
                        first_of_terminal.insert(t, i);
                    }
                }
            }
        }
        // Same-layer touching, swept by lx.
        for (k, &i) in list.iter().enumerate() {
            for &j in &list[k + 1..] {
                if shapes[j].rect.lx > shapes[i].rect.ux {
                    break;
                }
                stats.pair_checks += 1;
                if stats.pair_checks > request.max_pair_checks {
                    return Err(Error::Budget("ANTENNA: max_pair_checks".into()));
                }
                if touch(shapes[i].rect, shapes[j].rect) {
                    dsu.union(i, j);
                }
            }
        }
        // Cut <-> adjacent routing layers (both already added when present).
        let joins: Vec<(u32, u32)> = if input.layers[layer as usize].vertical.is_none() {
            prep.cut_adjacent
                .get(&layer)
                .map(|&(lo, hi)| vec![(layer, lo), (layer, hi)])
                .unwrap_or_default()
        } else {
            prep.cut_adjacent
                .iter()
                .filter(|(_, (lo, hi))| *lo == layer || *hi == layer)
                .map(|(&c, _)| (c, layer))
                .collect()
        };
        for (cut, metal) in joins {
            let (Some(cs), Some(ms)) = (by_layer.get(&cut), by_layer.get(&metal)) else {
                continue;
            };
            for &c in cs {
                if !added[c] {
                    continue;
                }
                for &m in ms {
                    if !added[m] {
                        continue;
                    }
                    stats.pair_checks += 1;
                    if stats.pair_checks > request.max_pair_checks {
                        return Err(Error::Budget("ANTENNA: max_pair_checks".into()));
                    }
                    if overlap(shapes[c].rect, shapes[m].rect) {
                        dsu.union(c, m);
                    }
                }
            }
        }
        let lname = input.layers[layer as usize].name.as_str();
        let default_rule = LayerAntenna::default();
        let rule = prep.layer_rules.get(lname).unwrap_or(&default_rule);
        if rule.model.as_deref().is_some_and(|m| m != "OXIDE1") {
            continue;
        }
        // The DSU contains only the upper cut and earlier layers here.
        // A later upper-metal connection cannot transfer a cut's weight.
        let cut_weights = match &prep.cut_area {
            Some(model) if model.upper == layer => model.weights(
                by_layer.get(&model.lower).map(Vec::as_slice).unwrap_or(&[]),
                list,
                shapes,
                &mut dsu,
                request,
                stats,
            )?,
            _ => Vec::new(),
        };
        // Components with gate area: gate/diff sums and pin names.
        charge_work(
            &mut stats.work,
            first_of_terminal.len() + list.len(),
            request.max_work,
        )?;
        let mut comp: BTreeMap<usize, ComponentAreas> = BTreeMap::new();
        for (&t, &first) in &first_of_terminal {
            let root = dsu.find(first);
            let (name, g, d, q) = terminal_info(prep, design, model, t, Some(layer));
            *qualified |= q;
            let e = comp.entry(root).or_default();
            e.terminals += 1;
            e.gate = e
                .gate
                .checked_add(g)
                .ok_or_else(|| Error::Budget("ANTENNA: gate area overflow".into()))?;
            e.diffusion = e
                .diffusion
                .checked_add(d)
                .ok_or_else(|| Error::Budget("ANTENNA: diffusion area overflow".into()))?;
            if let Some(history) = pin_antenna(prep, model, t).and_then(|pin| pin.base_history) {
                // Refuse to certify a history detached from its physical port.
                *qualified |= prep.positions[shapes[first].layer as usize] != history.rank;
                if prep.positions[layer as usize] == history.rank {
                    e.internal_metal += i128::from(history.metal);
                }
            }
            if g > 0 {
                e.gates.push((t, name.clone()));
            }
            if d > 0 {
                e.diffusions.push(name);
            }
        }
        let mut metal: BTreeMap<usize, Vec<Rect>> = BTreeMap::new();
        for &i in list {
            metal.entry(dsu.find(i)).or_default().push(shapes[i].rect);
        }
        let bridge = prep
            .sidewall_bridge
            .as_ref()
            .filter(|bridge| bridge.measured_layer == layer);
        let bridges = match bridge {
            Some(bridge) => bridge.transfers(
                sidewall_bridge::Stage {
                    by_layer: &by_layer,
                    shapes,
                    components: &comp,
                    dsu: &mut dsu,
                },
                request,
                stats,
            )?,
            None => BTreeMap::new(),
        };
        let is_cut = input.layers[layer as usize].vertical.is_none();
        for (&root, rects) in &metal {
            let Some(component) = comp.get(&root) else {
                continue;
            };
            if component.gate <= 0 {
                continue;
            }
            stats.partial_nets_checked += 1;
            let (area, perimeter, effective_area) = if cut_weights.is_empty() {
                let (area, perimeter) = union_area_perimeter(
                    rects,
                    request.max_union_cells,
                    &mut stats.union_cells,
                    &mut stats.work,
                    request.max_work,
                )?;
                (area, perimeter, None)
            } else {
                charge_work(
                    &mut stats.work,
                    rects
                        .len()
                        .saturating_mul(cut_weights.len().ilog2() as usize + 1),
                    request.max_work,
                )?;
                union_area_perimeter_weighted(
                    rects,
                    |rect| cut_area::lookup(&cut_weights, shapes, rect),
                    request.max_union_cells,
                    &mut stats.union_cells,
                    &mut stats.work,
                    request.max_work,
                )?
            };
            let gate_um2 = component.gate as f64 / dbu2;
            let diff_um2 = component.diffusion as f64 / dbu2;
            let mut kinds = vec![(
                false,
                area as f64 / dbu2,
                // The internal polygons are unavailable. Conservatively allow
                // no overlap between the declared partial metal and routed union.
                if component.internal_metal > 0 {
                    Some((area + component.internal_metal) as f64 / dbu2)
                } else {
                    effective_area.map(|a| a as f64 / dbu2)
                },
            )];
            if !is_cut && let Some(side_area) = sidewall_area(prep, lname, rule, perimeter) {
                let modeled = match (bridge, bridges.get(&root)) {
                    (Some(bridge), Some(donor)) => {
                        let (_, donor_perimeter) = union_area_perimeter(
                            &metal[donor],
                            request.max_union_cells,
                            &mut stats.union_cells,
                            &mut stats.work,
                            request.max_work,
                        )?;
                        // Distinct M3 DSU roots have disjoint, non-touching shapes.
                        // Their union perimeter is the sum of the two perimeters.
                        Some(
                            (perimeter + donor_perimeter) as f64 * bridge.thickness_dbu as f64
                                / dbu2,
                        )
                    }
                    _ => None,
                };
                kinds.push((true, side_area, modeled));
            }
            for (side, metal_um2, effective_metal_um2) in kinds {
                let partial_rules = rules_for(rule, dbu2, side, false);
                let denominator = partial_rules.denominator(gate_um2, diff_um2);
                let partial_ratio = effective_metal_um2.unwrap_or(metal_um2) / denominator;
                charge_work(&mut stats.work, component.gates.len(), request.max_work)?;
                let mut worst: Option<(usize, String, f64)> = None;
                for (terminal, name) in &component.gates {
                    let value = damage.entry(*terminal).or_default().for_kind(side, is_cut);
                    let mut increment = partial_ratio;
                    if !side
                        && component.internal_metal > 0
                        && let Some(history) =
                            pin_antenna(prep, model, *terminal).and_then(|pin| pin.base_history)
                        && history.rank == prep.positions[layer as usize]
                    {
                        // Never dilute a gate's own damage when gates merge.
                        increment = increment
                            .max(metal_um2 / denominator + history.car as f64 / RATIO_SCALE as f64);
                    }
                    *value += increment;
                    stats.cumulative_gate_updates += 1;
                    if worst.as_ref().is_none_or(|(old, _, ratio)| {
                        value.total_cmp(ratio).is_gt() || (*value == *ratio && terminal < old)
                    }) {
                        worst = Some((*terminal, name.clone(), *value));
                    }
                }
                let mut push_row = |ratio: f64,
                                    cumulative: bool,
                                    rules: RulePair,
                                    worst_gate: Option<&str>|
                 -> Result<()> {
                    let Some((limit, keyword)) = rules.limit(diff_um2) else {
                        return Ok(());
                    };
                    if rows.data.len() >= request.max_rows {
                        return Err(Error::Budget("ANTENNA: max_rows".into()));
                    }
                    let gate_count = worst_gate.map_or(component.gates.len(), |_| 1);
                    let names = worst_gate.map_or_else(
                        || {
                            component
                                .gates
                                .iter()
                                .map(|(_, name)| name.len())
                                .sum::<usize>()
                        },
                        str::len,
                    ) + component.diffusions.iter().map(String::len).sum::<usize>();
                    let pwl_bytes = |limit: &Option<Limit>| match limit {
                        Some(Limit::Pwl { points }) => points.len() * mem::size_of::<[f64; 2]>(),
                        _ => 0,
                    };
                    // Charge before cloning any fanout list or variable-length name.
                    let bytes = ROW_SLOT_BYTES
                        + 256
                        + net_name.len()
                        + lname.len()
                        + names
                        + (gate_count + component.diffusions.len()) * 48
                        + pwl_bytes(&rules.no_diff)
                        + pwl_bytes(&rules.with_diff);
                    rows.charge_row(bytes, stats)?;
                    let mut gates = worst_gate.map_or_else(
                        || {
                            component
                                .gates
                                .iter()
                                .map(|(_, name)| name.clone())
                                .collect()
                        },
                        |name| vec![name.to_string()],
                    );
                    gates.sort();
                    let mut diffusions = component.diffusions.clone();
                    diffusions.sort();
                    let effective_limit = limit * keep;
                    rows.data.push(CheckRow {
                        net: net_name.clone(),
                        layer: lname.to_string(),
                        kind: match (cumulative, side) {
                            (true, true) => "cumulative_side_area",
                            (true, false) => "cumulative_area",
                            (false, true) => "side_area",
                            (false, false) => "area",
                        }
                        .into(),
                        gates,
                        diffusions,
                        gate_area_um2: gate_um2,
                        diff_area_um2: diff_um2,
                        metal_um2,
                        effective_metal_um2,
                        denominator_um2: denominator,
                        ratio,
                        limit,
                        effective_limit,
                        rule: if diff_um2 > 0.0 && rules.with_diff.is_some() {
                            format!("{keyword}@diffusion {diff_um2:.6}um2")
                        } else {
                            keyword
                        },
                        rules,
                        violated: ratio > effective_limit,
                        exceeds_lef_limit: ratio > limit,
                    });
                    Ok(())
                };
                push_row(partial_ratio, false, partial_rules, None)?;
                if let Some((_, name, ratio)) = worst {
                    push_row(ratio, true, rules_for(rule, dbu2, side, true), Some(&name))?;
                }
            }
        }
    }
    if request.whole_net {
        whole_net_rows(
            prep,
            design,
            model,
            &net_name,
            shapes,
            &by_layer,
            &first_of_terminal,
            request,
            stats,
            qualified,
            &mut rows,
        )?;
    }
    Ok(rows)
}

/// `whole_net_*` rows of one net: per checked layer, the union of all of the
/// net's shapes on it over the gate and diffusion area of all its terminals
/// (`AntennaRequest::whole_net`).
#[allow(clippy::too_many_arguments)]
fn whole_net_rows(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    net_name: &str,
    shapes: &[Shape],
    by_layer: &HashMap<u32, Vec<usize>>,
    terminals: &HashMap<usize, usize>,
    request: &AntennaRequest,
    stats: &mut AntennaStats,
    qualified: &mut bool,
    rows: &mut Rows,
) -> Result<()> {
    let input = &prep.input;
    let dbu2 = prep.dbu2;
    let keep = 1.0 - request.safety_margin;
    let mut order: Vec<usize> = terminals.keys().copied().collect();
    order.sort_unstable();
    for &layer in &prep.order {
        let Some(list) = by_layer.get(&layer) else {
            continue;
        };
        let lname = input.layers[layer as usize].name.as_str();
        let default_rule = LayerAntenna::default();
        let rule = prep.layer_rules.get(lname).unwrap_or(&default_rule);
        if rule.model.as_deref().is_some_and(|m| m != "OXIDE1") {
            continue;
        }
        charge_work(&mut stats.work, order.len() + list.len(), request.max_work)?;
        let (mut gate, mut diffusion) = (0i64, 0i64);
        let mut gates = Vec::new();
        let mut diffusions = Vec::new();
        for &t in &order {
            let (name, g, d, q) = terminal_info(prep, design, model, t, Some(layer));
            *qualified |= q;
            gate = gate
                .checked_add(g)
                .ok_or_else(|| Error::Budget("ANTENNA: gate area overflow".into()))?;
            diffusion = diffusion
                .checked_add(d)
                .ok_or_else(|| Error::Budget("ANTENNA: diffusion area overflow".into()))?;
            if g > 0 {
                gates.push(name.clone());
            }
            if d > 0 {
                diffusions.push(name);
            }
        }
        if gate <= 0 {
            continue;
        }
        let rects: Vec<Rect> = list.iter().map(|&i| shapes[i].rect).collect();
        let (area, perimeter) = union_area_perimeter(
            &rects,
            request.max_union_cells,
            &mut stats.union_cells,
            &mut stats.work,
            request.max_work,
        )?;
        let gate_um2 = gate as f64 / dbu2;
        let diff_um2 = diffusion as f64 / dbu2;
        let is_cut = input.layers[layer as usize].vertical.is_none();
        let mut kinds = vec![(false, area as f64 / dbu2)];
        if !is_cut && let Some(side_area) = sidewall_area(prep, lname, rule, perimeter) {
            kinds.push((true, side_area));
        }
        gates.sort();
        diffusions.sort();
        for (side, metal_um2) in kinds {
            let rules = rules_for(rule, dbu2, side, false);
            let Some((limit, keyword)) = rules.limit(diff_um2) else {
                continue;
            };
            if rows.data.len() >= request.max_rows {
                return Err(Error::Budget("ANTENNA: max_rows".into()));
            }
            let pwl_bytes = |limit: &Option<Limit>| match limit {
                Some(Limit::Pwl { points }) => points.len() * mem::size_of::<[f64; 2]>(),
                _ => 0,
            };
            let bytes = ROW_SLOT_BYTES
                + 256
                + net_name.len()
                + lname.len()
                + gates
                    .iter()
                    .chain(&diffusions)
                    .map(String::len)
                    .sum::<usize>()
                + (gates.len() + diffusions.len()) * 48
                + pwl_bytes(&rules.no_diff)
                + pwl_bytes(&rules.with_diff);
            rows.charge_row(bytes, stats)?;
            let denominator = rules.denominator(gate_um2, diff_um2);
            let ratio = metal_um2 / denominator;
            let effective_limit = limit * keep;
            rows.data.push(CheckRow {
                net: net_name.to_string(),
                layer: lname.to_string(),
                kind: if side {
                    "whole_net_side_area"
                } else {
                    "whole_net_area"
                }
                .into(),
                gates: gates.clone(),
                diffusions: diffusions.clone(),
                gate_area_um2: gate_um2,
                diff_area_um2: diff_um2,
                metal_um2,
                effective_metal_um2: None,
                denominator_um2: denominator,
                ratio,
                limit,
                effective_limit,
                rule: if diff_um2 > 0.0 && rules.with_diff.is_some() {
                    format!("{keyword}@diffusion {diff_um2:.6}um2")
                } else {
                    keyword
                },
                rules,
                violated: ratio > effective_limit,
                exceeds_lef_limit: ratio > limit,
            });
        }
    }
    Ok(())
}

fn sort_rows(rows: &mut [CheckRow]) {
    rows.sort_by(|a, b| {
        (b.ratio / b.limit)
            .total_cmp(&(a.ratio / a.limit))
            .then_with(|| a.net.cmp(&b.net))
            .then_with(|| a.layer.cmp(&b.layer))
            .then_with(|| a.kind.cmp(&b.kind))
    });
}

fn charge_shape_scan(
    prep: &Prepared,
    routes: &core_routing::Routes,
    request: &AntennaRequest,
    stats: &mut AntennaStats,
) -> Result<()> {
    let count = routes
        .wires
        .len()
        .saturating_add(routes.vias.len())
        .saturating_add(routes.patches.len())
        .saturating_add(prep.input.terminals.len());
    charge_work(&mut stats.work, count, request.max_work)
}

/// Rows of every routed logical net (plus what-if shapes), unsorted, with
/// the per-net worst ratio over limit.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn evaluate_all(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    routes: &core_routing::Routes,
    request: &AntennaRequest,
    stats: &mut AntennaStats,
    qualified: &mut bool,
    extra: Vec<(u32, Shape)>,
    selected: Option<&BTreeSet<u32>>,
    memory: Option<&ReportMemory>,
    mut coverage: Option<&mut Vec<NetCoverage>>,
    index: Option<&NetIndex>,
) -> Result<(Rows, BTreeMap<String, (f64, bool)>)> {
    let routed = logical_routed(routes, model.nets.len() as u32);
    charge_shape_scan(prep, routes, request, stats)?;
    // Only the new explicit report path changes retention; legacy repair behavior stays.
    let early_selection = memory.and(selected);
    // The per-net index yields the scan's map for the selected routed nets
    // unless a shape budget would trip (the scan then reports it).
    let indexed = match (index, early_selection) {
        (Some(index), Some(nets)) => {
            let nets: Vec<u32> = nets
                .iter()
                .copied()
                .filter(|n| routed.contains(n))
                .collect();
            index.net_shapes(
                prep,
                routes,
                &nets,
                request.max_shapes_per_net,
                request.max_total_shapes,
            )?
        }
        _ => None,
    };
    let mut per_net = match indexed {
        Some(per_net) => {
            if std::env::var_os("RUSTROAD_ANTENNA_PARANOID").is_some()
                && per_net != net_shapes(prep, routes, &routed, None, early_selection, request)?
            {
                return Err(fail("ANTENNA_INDEX", "indexed shapes differ from the scan"));
            }
            per_net
        }
        None => net_shapes(prep, routes, &routed, None, early_selection, request)?,
    };
    let total: usize = per_net.values().map(Vec::len).sum();
    if extra.len() > request.max_total_shapes.saturating_sub(total) {
        return Err(Error::Budget("ANTENNA: max_total_shapes".into()));
    }
    for (net, shape) in extra {
        let shapes = per_net.entry(net).or_default();
        if shapes.len() >= request.max_shapes_per_net {
            return Err(Error::Budget("ANTENNA: max_shapes_per_net".into()));
        }
        shapes.push(shape);
    }
    if let Some(selected) = selected {
        per_net.retain(|net, _| selected.contains(net));
        if coverage.is_some() {
            for &net in selected {
                per_net.entry(net).or_default();
            }
        }
    }
    let mut gate_info: BTreeMap<u32, (usize, bool)> = BTreeMap::new();
    if coverage.is_some() {
        charge_work(
            &mut stats.work,
            prep.input.terminals.len(),
            request.max_work,
        )?;
        let mut note = |ti: usize, net: u32| {
            let (gate, _, partial) = terminal_area(prep, model, ti, None);
            let entry = gate_info.entry(net).or_default();
            entry.0 += usize::from(gate > 0);
            entry.1 |= partial;
        };
        match index {
            // Same per-net sums from each net's own terminals.
            Some(index) => {
                for &net in per_net.keys() {
                    for &ti in index.terminals(net) {
                        note(ti as usize, net);
                    }
                }
            }
            None => {
                for (ti, terminal) in prep.input.terminals.iter().enumerate() {
                    if per_net.contains_key(&terminal.net) {
                        note(ti, terminal.net);
                    }
                }
            }
        }
    }
    let mut rows = Rows::new(memory)?;
    let mut worst: BTreeMap<String, (f64, bool)> = BTreeMap::new();
    let entries: Vec<(u32, &[Shape])> = per_net
        .iter()
        .map(|(&net, shapes)| (net, shapes.as_slice()))
        .collect();
    if entries.len() >= 16 {
        use rayon::prelude::*;
        let threads = rayon::current_num_threads().max(1);
        let chunk_size = entries.len().div_ceil(threads).max(1);
        let track_scratch = memory.is_some();
        let chunk_results: Vec<Result<Vec<(u32, Rows, AntennaStats, bool, usize)>>> = entries
            .par_chunks(chunk_size)
            .map(|chunk| {
                let mut out = Vec::with_capacity(chunk.len());
                for &(net, shapes) in chunk {
                    let mut local_stats = AntennaStats::default();
                    let mut net_partial = false;
                    let scratch_bytes = if track_scratch {
                        charge_work(
                            &mut local_stats.work,
                            shapes.len() + prep.layer_rules.len(),
                            request.max_work,
                        )?;
                        let bridge_bytes = prep
                            .sidewall_bridge
                            .as_ref()
                            .map_or(0, |_| sidewall_bridge::scratch_bytes(shapes.len()));
                        report_scratch_bytes(prep, design, model, shapes)?
                            .checked_add(bridge_bytes)
                            .ok_or_else(|| {
                                Error::Budget("ANTENNA: sidewall bridge scratch".into())
                            })?
                    } else {
                        0
                    };
                    // Evaluate with `memory = None` to avoid cross-thread atomic CAS
                    // contention; exact reservation is charged below during merge.
                    let net_rows = evaluate_net(
                        prep,
                        design,
                        model,
                        net,
                        shapes,
                        request,
                        &mut local_stats,
                        &mut net_partial,
                        None,
                    )?;
                    out.push((net, net_rows, local_stats, net_partial, scratch_bytes));
                }
                Ok(out)
            })
            .collect();
        let mut entry_idx = 0usize;
        for chunk in chunk_results {
            for (net, net_rows, local_stats, net_partial, scratch_bytes) in chunk? {
                let (_, shapes) = entries[entry_idx];
                entry_idx += 1;
                let _scratch_hold = match memory {
                    Some(m) if scratch_bytes > 0 => Some(m.reserve(scratch_bytes)?),
                    _ => None,
                };
                charge_work(&mut stats.work, local_stats.work, request.max_work)?;
                stats.nets += local_stats.nets;
                stats.shapes += local_stats.shapes;
                stats.partial_nets_checked += local_stats.partial_nets_checked;
                stats.pair_checks = stats.pair_checks.saturating_add(local_stats.pair_checks);
                if stats.pair_checks > request.max_pair_checks {
                    return Err(Error::Budget("ANTENNA: max_pair_checks".into()));
                }
                stats.union_cells = stats.union_cells.saturating_add(local_stats.union_cells);
                if stats.union_cells > request.max_union_cells {
                    return Err(Error::Budget("ANTENNA: max_union_cells".into()));
                }
                stats.cumulative_gate_updates += local_stats.cumulative_gate_updates;
                stats.report_memory_bytes = stats
                    .report_memory_bytes
                    .checked_add(local_stats.report_memory_bytes)
                    .filter(|&n| memory.is_some() || n <= MAX_REPORT_MEMORY_BYTES)
                    .ok_or_else(|| Error::Budget("ANTENNA: report memory budget".into()))?;
                *qualified |= net_partial;
                for r in &net_rows.data {
                    let w = worst.entry(r.net.clone()).or_insert((0.0, false));
                    w.0 = w.0.max(r.ratio / r.limit);
                    w.1 |= r.violated;
                }
                if let Some(coverage) = &mut coverage {
                    let (gate_terminals, pin_partial) =
                        gate_info.get(&net).copied().unwrap_or_default();
                    coverage.push(NetCoverage {
                        net: model.nets[net as usize].name.clone(),
                        shapes: shapes.len(),
                        rows: net_rows.data.len(),
                        gate_terminals,
                        observation: if shapes.is_empty() {
                            NetObservation::NoGeometry
                        } else if gate_terminals == 0 {
                            NetObservation::NoGateArea
                        } else if net_rows.data.is_empty() {
                            NetObservation::NoApplicableRuleObservation
                        } else {
                            NetObservation::Observed
                        },
                        model_partial: prep.model_partial || pin_partial || net_partial,
                    });
                }
                if net_rows.data.len() > request.max_rows.saturating_sub(rows.data.len()) {
                    return Err(Error::Budget("ANTENNA: max_rows".into()));
                }
                rows.append_unleased(net_rows, local_stats.report_memory_bytes)?;
            }
        }
    } else {
        for &(net, shapes) in &entries {
            let mut net_partial = false;
            let net_rows = evaluate_net(
                prep,
                design,
                model,
                net,
                shapes,
                request,
                stats,
                &mut net_partial,
                memory,
            )?;
            *qualified |= net_partial;
            for r in &net_rows.data {
                let w = worst.entry(r.net.clone()).or_insert((0.0, false));
                w.0 = w.0.max(r.ratio / r.limit);
                w.1 |= r.violated;
            }
            if let Some(coverage) = &mut coverage {
                let (gate_terminals, pin_partial) =
                    gate_info.get(&net).copied().unwrap_or_default();
                coverage.push(NetCoverage {
                    net: model.nets[net as usize].name.clone(),
                    shapes: shapes.len(),
                    rows: net_rows.data.len(),
                    gate_terminals,
                    observation: if shapes.is_empty() {
                        NetObservation::NoGeometry
                    } else if gate_terminals == 0 {
                        NetObservation::NoGateArea
                    } else if net_rows.data.is_empty() {
                        NetObservation::NoApplicableRuleObservation
                    } else {
                        NetObservation::Observed
                    },
                    model_partial: prep.model_partial || pin_partial || net_partial,
                });
            }
            if net_rows.data.len() > request.max_rows.saturating_sub(rows.data.len()) {
                return Err(Error::Budget("ANTENNA: max_rows".into()));
            }
            rows.append(net_rows)?;
        }
    }
    Ok((rows, worst))
}

fn resolve_selection(
    names: &[String],
    model: &rustroad_core::connectivity::ConnectedDesign,
    routes: &core_routing::Routes,
) -> Result<BTreeSet<u32>> {
    validate_selection(names)?;
    let by_name: HashMap<&str, u32> = model
        .nets
        .iter()
        .enumerate()
        .map(|(i, net)| (net.name.as_str(), i as u32))
        .collect();
    let routed = logical_routed(routes, model.nets.len() as u32);
    let mut selected = BTreeSet::new();
    for name in names {
        let net = *by_name
            .get(name.as_str())
            .ok_or_else(|| fail("ANTENNA_SELECTION", format!("net {name} absent")))?;
        if !routed.contains(&net) {
            return Err(fail(
                "ANTENNA_SELECTION",
                format!("net {name} has no routed geometry"),
            ));
        }
        selected.insert(net);
    }
    Ok(selected)
}

fn metadata_bytes(names: &[String]) -> Result<usize> {
    names.iter().try_fold(16384usize, |total, name| {
        total
            .checked_add(1024 + name.len().saturating_mul(8))
            .ok_or_else(|| Error::Budget("ANTENNA: selected metadata".into()))
    })
}

#[allow(clippy::too_many_arguments)]
fn selected_analysis(
    prep: &Prepared,
    design: &rustroad_core::Design,
    model: &rustroad_core::connectivity::ConnectedDesign,
    placed: &[rustroad_core::Placed],
    state: &crate::routing::RoutingState,
    request: &AntennaRequest,
    names: &[String],
    mut coverage: Vec<NetCoverage>,
    source_sha256: Option<&str>,
) -> Result<SelectedAnalysis> {
    let mut canonical_nets = names.to_vec();
    canonical_nets.sort();
    coverage.sort_by(|a, b| a.net.cmp(&b.net));
    Ok(SelectedAnalysis {
        schema: "rustroad.antenna-selected.v1".into(),
        scope: "explicit_routed_net_subset".into(),
        selection_sha256: report::fingerprint(&canonical_nets)?,
        source_sha256: match source_sha256 {
            Some(value) => value.to_owned(),
            None => source_fingerprint(design, model, placed, state, &prep.sources)?,
        },
        canonical_nets,
        limits: AnalysisLimits::from(request),
        coverage,
    })
}

pub fn check_antenna(
    workspace: &Path,
    request: &AntennaRequest,
    limits: &Limits,
) -> Result<AntennaReport> {
    check_budgets(request)?;
    let snapshot = crate::read(workspace, limits)?;
    let metadata = snapshot.metadata();
    let design = &metadata.design;
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| fail("NO_PHYSICAL", "import a PDK design first"))?;
    let state = bundle
        .routing
        .as_ref()
        .ok_or_else(|| fail("NO_ROUTING", "route before the antenna check"))?;
    let placed: Vec<_> = snapshot.records().collect();
    let prep = prepare_model(
        design,
        bundle,
        &placed,
        state,
        request.pdk,
        request.cut_area_model.as_deref(),
    )?;
    check_prepared(metadata, &placed, &prep, request, None, None)
}

fn prepare_model(
    design: &rustroad_core::Design,
    bundle: &crate::pdk::PhysicalBundle,
    placed: &[rustroad_core::Placed],
    state: &crate::routing::RoutingState,
    pdk: Option<AntennaPdk>,
    path: Option<&Path>,
) -> Result<Prepared> {
    let path = path.filter(|path| *path != Path::new("builtin:lef"));
    let builtin = path.map(AntennaPdk::from_model_path).transpose()?.flatten();
    if builtin.is_some() && pdk.is_some() && builtin != pdk {
        return Err(fail("ANTENNA_PDK", "conflicting built-in models"));
    }
    let pdk = pdk.or(builtin);
    let mut prep = prepare(design, bundle, placed, state, pdk)?;
    let cut = match (path, builtin, pdk) {
        (Some(path), None, _) => Some(cut_area::read(path, &prep)?),
        (_, _, Some(AntennaPdk::Sky130)) => cut_area::sky130(&prep)?,
        _ => None,
    };
    if let Some(calibration) = cut {
        prep.cut_area = calibration.cuts;
        prep.sidewall_bridge = calibration.bridge;
        prep.sources.push(calibration.source);
    }
    Ok(prep)
}

fn cut_area_source(sources: &[SourceCheck]) -> Option<&SourceCheck> {
    sources
        .iter()
        .find(|source| source.role == "antenna_cut_area")
}

fn check_prepared(
    metadata: &crate::Metadata,
    placed: &[rustroad_core::Placed],
    prep: &Prepared,
    request: &AntennaRequest,
    source_sha256: Option<&str>,
    index: Option<&NetIndex>,
) -> Result<AntennaReport> {
    let design = &metadata.design;
    // Both callers validated these fields while preparing the same snapshot.
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| fail("NO_PHYSICAL", "missing prepared physical state"))?;
    let state = bundle
        .routing
        .as_ref()
        .ok_or_else(|| fail("NO_ROUTING", "missing prepared routing state"))?;
    let model = &bundle.connectivity;
    let selected = request
        .selected_nets
        .as_deref()
        .map(|names| resolve_selection(names, model, &state.routes))
        .transpose()?;
    let memory = selected
        .as_ref()
        .map(|_| ReportMemory::new(MAX_REPORT_MEMORY_BYTES));
    let metadata_hold = match (&memory, &request.selected_nets) {
        (Some(memory), Some(names)) => Some(memory.reserve(metadata_bytes(names)?)?),
        _ => None,
    };
    let mut diagnostics = prep.diagnostics.clone();
    let mut partial = prep.model_partial || state.scope != crate::routing::RouteScope::All;
    let logical = model.nets.len() as u32;
    let routed = logical_routed(&state.routes, logical);
    let supply_ties = state.routes.nets.len() - routed.len();
    if supply_ties > 0 {
        diagnostics.push(format!(
            "ANTENNA_SUPPLY_TIES: {supply_ties} rail-tie nets (tie-cell input to its own supply rail) are supply metal and not checked natively"
        ));
    }
    let mut extra_shapes = Vec::new();
    if let Some(path) = &request.extra_shapes {
        let (text, _) = read_input(path, 16 * 1024 * 1024, "extra_shapes")?;
        let extra: Vec<ExtraShape> = serde_json::from_str(&text)?;
        if extra.len() > 10_000 {
            return Err(Error::Budget(
                "ANTENNA: more than 10000 extra shapes".into(),
            ));
        }
        for e in extra {
            let net = model
                .nets
                .iter()
                .position(|n| n.name == e.net)
                .ok_or_else(|| fail("ANTENNA_EXTRA", format!("net {} absent", e.net)))?
                as u32;
            let layer = prep
                .input
                .layers
                .iter()
                .position(|l| l.name == e.layer && l.vertical.is_some())
                .ok_or_else(|| {
                    fail(
                        "ANTENNA_EXTRA",
                        format!("{} is not a routing layer", e.layer),
                    )
                })? as u32;
            let [lx, ly, ux, uy] = e.rect;
            if lx >= ux || ly >= uy {
                return Err(fail(
                    "ANTENNA_EXTRA",
                    "extra rectangle must have positive extents",
                ));
            }
            if !routed.contains(&net) {
                return Err(fail(
                    "ANTENNA_EXTRA",
                    format!("net {} is not routed", e.net),
                ));
            }
            if selected.as_ref().is_some_and(|nets| !nets.contains(&net)) {
                return Err(fail(
                    "ANTENNA_SELECTION",
                    "what-if net is outside the selection",
                ));
            }
            extra_shapes.push((
                net,
                Shape {
                    layer,
                    rect: Rect { lx, ly, ux, uy },
                    terminal: None,
                },
            ));
        }
    }
    let extra_count = extra_shapes.len();
    let mut stats = AntennaStats {
        supply_tie_nets_unchecked: supply_ties,
        ..AntennaStats::default()
    };
    let mut qualified = false;
    let mut coverage = Vec::new();
    let (mut rows, worst) = evaluate_all(
        prep,
        design,
        model,
        &state.routes,
        request,
        &mut stats,
        &mut qualified,
        extra_shapes,
        selected.as_ref(),
        memory.as_ref(),
        selected.as_ref().map(|_| &mut coverage),
        index,
    )?;
    if qualified {
        partial = true;
        diagnostics.push("ANTENNA_HIERARCHICAL_PIN_UNMODELED: pin partial-metal/cut or MAXCAR histories, unknown layers or legacy missing qualifiers require independent foundry checking".into());
    }
    sort_rows(&mut rows.data);
    let violations = rows.data.iter().filter(|r| r.violated).count();
    let lef_violations = rows.data.iter().filter(|r| r.exceeds_lef_limit).count();
    if violations > request.max_rows {
        return Err(Error::Budget(format!(
            "ANTENNA: {violations} violations exceed max_rows"
        )));
    }
    rows.data.truncate(request.max_rows);
    let selection = request
        .selected_nets
        .as_ref()
        .map(|names| {
            selected_analysis(
                prep,
                design,
                model,
                placed,
                state,
                request,
                names,
                coverage,
                source_sha256,
            )
        })
        .transpose()?;
    let status = if let Some(selection) = &selection {
        if violations > 0 {
            "subset_violated"
        } else if partial
            || selection
                .coverage
                .iter()
                .any(|net| net.model_partial || net.observation != NetObservation::Observed)
        {
            "subset_partial"
        } else {
            "subset_clean"
        }
    } else if violations > 0 {
        "violated"
    } else if partial {
        "partial"
    } else {
        "passed"
    };
    if extra_count > 0 {
        diagnostics.push(format!("ANTENNA_WHAT_IF: {extra_count} extra shapes from --extra-shapes are merged into their nets"));
    }
    let (rows, report_hold) = rows.into_output();
    stats.report_memory = memory
        .as_ref()
        .map(|memory| memory.stats(stats.report_memory_bytes));
    Ok(AntennaReport {
        schema: ANTENNA_SCHEMA,
        status,
        safety_margin: SafetyMargin {
            fraction: request.safety_margin,
            rule: if prep.cut_area.is_some() && prep.sidewall_bridge.is_some() {
                "violated when the active ratio > (1 - fraction) x LEF limit. exceeds_lef_limit compares the active ratio, including optional cut weights and local sidewall transfers, to the un-margined LEF limit."
            } else if prep.cut_area.is_some() {
                "violated when the active ratio > (1 - fraction) x LEF limit. exceeds_lef_limit compares the active ratio (with cut-area weights where applicable) to the LEF limit without applying the margin. lef_violations counts those rows."
            } else if prep.sidewall_bridge.is_some() {
                "violated when the active ratio > (1 - fraction) x LEF limit. The active sidewall ratio includes modeled local transfers."
            } else {
                "violated when ratio > (1 - fraction) x LEF limit; exceeds_lef_limit is the raw comparison"
            }.into(),
            derivation: SAFETY_MARGIN_DERIVATION.into(),
        },
        lef_violations,
        workspace_revision: metadata.revision.clone(),
        design: design.name.clone(),
        dbu_per_micron: prep.dbu,
        sources: prep.sources.clone(),
        scope: AntennaScope {
            model: if request.whole_net {
                "LEF process-antenna partial ratios, per-gate cumulative process-stage DP and \
                 whole-net per-layer ratios"
            } else {
                "LEF process-antenna partial ratios and per-gate cumulative process-stage DP"
            },
            routing_scope: match state.scope {
                crate::routing::RouteScope::All => "all_signal_nets",
                crate::routing::RouteScope::Clock => "clock_nets_only",
            },
            oxide: "OXIDE1",
            cumulative: prep.cumulative.clone(),
            side_area: if prep.sidewall_bridge.is_some() {
                "drawn union perimeter x LEF THICKNESS; effective sidewall includes PDK-calibrated local bridge transfers on matched process components"
            } else {
                "union perimeter x LEF THICKNESS"
            },
            block_ports: "top-level ports carry no gate or diffusion area",
            cell_internal_metal: "routing-layer pin port geometry and supported LEF pin histories counted; other internal metal not modeled",
            checked_layers: prep.checked_layers.clone(),
            rule_free_layers: prep.rule_free_layers.clone(),
            extra_shapes: extra_count,
            cut_area_model_sha256: cut_area_source(&prep.sources).map(|source| source.sha256.clone()),
            drc_status: "unchecked",
        },
        stats,
        violations,
        nets: worst
            .into_iter()
            .map(|(net, (r, v))| NetWorst {
                net,
                worst_ratio_over_limit: r,
                violated: v,
            })
            .collect(),
        check_rows: None,
        checks: rows,
        unsupported: prep.unsupported.clone(),
        diagnostics,
        selection,
        _report_hold: report_hold,
        _metadata_hold: metadata_hold.map(Arc::new),
    })
}

pub const REPAIR_SCHEMA: &str = "rustroad.antenna-repair.v1";

/// A complete native check or an explicitly selected set of supported nets.
/// Selection never upgrades an incomplete routed design to a signoff pass.
#[derive(Clone, Debug, Default)]
pub enum RepairScope {
    #[default]
    CompleteDesign,
    SelectedSupportedNets(Vec<String>),
}

/// Read an explicit selection, bounded independently of the geometry model.
pub fn read_repair_selection(path: &Path) -> Result<RepairScope> {
    read_check_selection(path).map(RepairScope::SelectedSupportedNets)
}

/// Read the same bounded names for the explicit read-only selected checker.
pub fn read_check_selection(path: &Path) -> Result<Vec<String>> {
    let (text, _) = read_input(path, 2 * 1024 * 1024, "antenna_selection")?;
    let nets: Vec<String> = serde_json::from_str(&text)?;
    validate_selection(&nets)?;
    Ok(nets)
}

const MAX_SELECTION_NETS: usize = 4096;

fn validate_selection(nets: &[String]) -> Result<()> {
    if nets.is_empty()
        || nets.len() > MAX_SELECTION_NETS
        || nets
            .iter()
            .any(|n| n.is_empty() || n.len() > 4096 || n.contains(['\0', '\r', '\n']))
        || nets.iter().collect::<BTreeSet<_>>().len() != nets.len()
    {
        return Err(fail(
            "ANTENNA_SELECTION",
            "expected1..4096 distinct net names, at most4096 bytes each and no line breaks",
        ));
    }
    Ok(())
}

/// `repair-antenna`: diode-free repair of the native antenna violations of
/// HEAD by layer jumpers (`rustroad_core::jumper`).
#[derive(Clone, Debug)]
pub struct RepairRequest {
    /// Budgets and safety margin of the native check (no what-if shapes).
    pub antenna: AntennaRequest,
    /// `check-antenna` report of the base revision; when given, its revision,
    /// margin and violated rows must equal the recomputed ones.
    pub report: Option<PathBuf>,
    /// Explicit selected-report binding; mutually exclusive with the legacy full report.
    pub selected_report: Option<PathBuf>,
    /// Explicit row override, otherwise inherited from a selected report (legacy100k).
    pub max_rows: Option<usize>,
    pub scope: RepairScope,
    pub max_jumpers_per_net: usize,
    pub max_jumpers: usize,
    pub jumper: rustroad_core::jumper::JumperLimits,
    /// Further cap on the jumper planner's own work (always also bounded by
    /// `antenna.max_work` and the routing comparison limit).
    pub max_planner_work: Option<usize>,
}
impl Default for RepairRequest {
    fn default() -> Self {
        Self {
            antenna: AntennaRequest::default(),
            report: None,
            selected_report: None,
            max_rows: None,
            scope: RepairScope::CompleteDesign,
            max_jumpers_per_net: 16,
            max_jumpers: 4096,
            jumper: rustroad_core::jumper::JumperLimits::default(),
            max_planner_work: None,
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct JumperRecord {
    pub net: String,
    pub layer: String,
    pub upper: String,
    pub via: String,
    pub gate_side: [i64; 2],
    pub far_side: [i64; 2],
    pub gate_distance_um: f64,
    pub run_length_um: f64,
    /// Worst ratio of the net's rows on `layer` before and after (kind with
    /// the largest ratio over limit), and that row's effective limit.
    pub ratio_before: f64,
    pub ratio_after: f64,
    pub effective_limit: f64,
}
/// Unrepaired reason once the jumper planner's cumulative work budget is spent.
const PLANNER_BUDGET: &str = "jumper planner work budget exhausted";

#[derive(Clone, Debug, Serialize)]
pub struct Unrepaired {
    pub net: String,
    pub layer: String,
    pub ratio: f64,
    pub effective_limit: f64,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct RepairCount {
    pub violations: usize,
    pub lef_violations: usize,
    pub nets: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct RepairStats {
    pub candidates_evaluated: usize,
    pub planner_work: usize,
    /// Cumulative geometry and model work across base, candidates and after.
    pub antenna_work: usize,
    pub wire_length_dbu_before: u64,
    pub wire_length_dbu_after: u64,
    pub wires_before: usize,
    pub wires_after: usize,
    pub vias_before: usize,
    pub vias_after: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_memory: Option<ReportMemoryStats>,
}
#[derive(Clone, Debug, Serialize)]
pub struct RepairReport {
    pub schema: &'static str,
    /// clean (nothing violated), repaired (no native violation left),
    /// partial (some left; jumpers inserted), unrepaired (none inserted).
    pub status: &'static str,
    pub method: &'static str,
    pub design: String,
    pub base_revision: String,
    /// New revision when jumpers were committed, else the base revision.
    pub revision: String,
    pub routing_scope: &'static str,
    pub repair_scope: &'static str,
    /// Empty for the complete-design request, otherwise exactly the selection.
    pub selected_nets: Vec<String>,
    /// Full routing, extraction, foundry DRC/antenna/LVS and timing are separate.
    pub requires_full_revalidation: bool,
    pub safety_margin: f64,
    pub before: RepairCount,
    pub after: RepairCount,
    pub jumpers: Vec<JumperRecord>,
    pub unrepaired: Vec<Unrepaired>,
    pub stats: RepairStats,
    pub drc_status: &'static str,
    pub antenna_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_analysis: Option<SelectedAnalysis>,
    #[serde(skip)]
    _report_hold: Option<Arc<Reservation>>,
}

fn count(rows: &[CheckRow]) -> RepairCount {
    let nets: BTreeSet<String> = rows
        .iter()
        .filter(|r| r.violated)
        .map(|r| r.net.clone())
        .collect();
    RepairCount {
        violations: rows.iter().filter(|r| r.violated).count(),
        lef_violations: rows.iter().filter(|r| r.exceeds_lef_limit).count(),
        nets: nets.into_iter().collect(),
    }
}

/// Worst (ratio / effective limit) per layer name of one net's rows.
fn excess_by_layer(rows: &[CheckRow]) -> BTreeMap<String, (f64, f64, f64)> {
    let mut out: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
    for r in rows {
        let x = r.ratio / r.effective_limit;
        let e = out
            .entry(r.layer.clone())
            .or_insert((x, r.ratio, r.effective_limit));
        if x > e.0 {
            *e = (x, r.ratio, r.effective_limit);
        }
    }
    out
}

type GateViolation<'a> = (&'a str, &'a str, &'a str);

fn violated_gates(rows: &[CheckRow]) -> BTreeSet<GateViolation<'_>> {
    rows.iter()
        .filter(|row| row.violated)
        .flat_map(|row| {
            row.gates
                .iter()
                .map(|gate| (row.layer.as_str(), row.kind.as_str(), gate.as_str()))
        })
        .collect()
}

fn new_gate_violation(rows: &[CheckRow], before: &BTreeSet<GateViolation<'_>>) -> bool {
    rows.iter().filter(|row| row.violated).any(|row| {
        row.gates
            .iter()
            .any(|gate| !before.contains(&(row.layer.as_str(), row.kind.as_str(), gate.as_str())))
    })
}

/// Check the caller's report against the recomputed rows (same revision,
/// margin and violated row set).
fn bind_report(
    path: &Path,
    revision: &str,
    margin: f64,
    model: Option<&SourceCheck>,
    rows: &[CheckRow],
) -> Result<()> {
    let (text, _) = read_input(path, MAX_REPORT_MEMORY_BYTES as u64, "antenna_report")?;
    let mut v: serde_json::Value = serde_json::from_str(&text)?;
    let stale = |m: &str| fail("STALE_REPORT", format!("{}: {m}", path.display()));
    if v["schema"] != ANTENNA_SCHEMA {
        return Err(stale("not a rustroad.antenna-check.v1 report"));
    }
    if v.get("selection").is_some() {
        return Err(stale(
            "selected inventory requires --selected-report binding",
        ));
    }
    if v["workspace_revision"] != revision {
        return Err(stale("report revision differs from --base-rev"));
    }
    if v["safety_margin"]["fraction"].as_f64() != Some(margin) {
        return Err(stale("report safety margin differs"));
    }
    if v["scope"]["extra_shapes"].as_u64() != Some(0) {
        return Err(stale("report contains what-if shapes"));
    }
    let declared_sha = &v["scope"]["cut_area_model_sha256"];
    let mut model_sources = v["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["role"] == "antenna_cut_area");
    let reported_model: Option<SourceCheck> = model_sources
        .next()
        .map(|entry| serde_json::from_value(entry.clone()))
        .transpose()?;
    if (!declared_sha.is_null() && !declared_sha.is_string())
        || declared_sha.as_str() != model.map(|source| source.sha256.as_str())
        || reported_model.as_ref() != model
        || model_sources.next().is_some()
    {
        return Err(stale("cut-area model source or digest differs"));
    }
    let checked = v["checks"]
        .as_array()
        .ok_or_else(|| stale("report has no checks"))?;
    if checked.len() != rows.len() || checked.len() > 1_000_000 {
        return Err(stale("row inventory differs from the recomputed check"));
    }
    let theirs: Vec<CheckRow> = serde_json::from_value(v["checks"].take())?;
    // Per-gate cumulative rows may share net/layer/kind. Preserve gate and
    // diffusion identities AND multiplicity; a set of three labels loses rows.
    // Numeric ratios are freshly recomputed and are never taken from the file.
    type Key<'a> = (
        &'a str,
        &'a str,
        &'a str,
        &'a [String],
        &'a [String],
        bool,
        bool,
    );
    fn inventory(rows: &[CheckRow]) -> BTreeMap<Key<'_>, usize> {
        let mut out = BTreeMap::new();
        for row in rows {
            let key = (
                row.net.as_str(),
                row.layer.as_str(),
                row.kind.as_str(),
                row.gates.as_slice(),
                row.diffusions.as_slice(),
                row.violated,
                row.exceeds_lef_limit,
            );
            *out.entry(key).or_default() += 1;
        }
        out
    }
    let violations = rows.iter().filter(|r| r.violated).count();
    if v["violations"].as_u64() != Some(violations as u64) || inventory(&theirs) != inventory(rows)
    {
        return Err(stale(
            "row identities or flags differ from the recomputed check",
        ));
    }
    Ok(())
}

pub fn repair_antenna(
    path: &Path,
    base_rev: &str,
    request: &RepairRequest,
    limits: &Limits,
) -> Result<RepairReport> {
    let lock = crate::lock(path, false, true)?;
    let current = crate::head(path)?;
    crate::check_base(base_rev, &current)?;
    let snapshot = crate::load(path, lock, limits)?;
    let placed: Vec<_> = snapshot.records().collect();
    let (_lock, mut metadata) = snapshot.into_metadata();
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| fail("NO_PHYSICAL", "import a PDK design first"))?;
    let state = bundle
        .routing
        .as_ref()
        .ok_or_else(|| fail("NO_ROUTING", "route before the antenna repair"))?;
    let prep = prepare_model(
        &metadata.design,
        bundle,
        &placed,
        state,
        request.antenna.pdk,
        request.antenna.cut_area_model.as_deref(),
    )?;
    repair_prepared(path, base_rev, request, &mut metadata, &placed, &prep, None)
}

/// One `repair-antenna-groups` session's state for a selected repair: the
/// selected check of the current routes (in memory, as written), the routes'
/// per-net index and physical-source fingerprint, and the persistent jumper
/// planner. The edited routes stay in memory; nothing is committed.
struct RepairSession<'s, 'a> {
    before: &'s AntennaReport,
    /// Bytes of `before` as written (charged like a read report).
    before_bytes: usize,
    source: &'s str,
    index: &'s mut NetIndex,
    planner: &'s mut Option<rustroad_core::jumper::JumperPlanner<'a>>,
    planner_limits: &'a core_routing::RouteLimits,
    /// Run the full routing validation after every edit (the former check).
    paranoid: bool,
}

/// The jumper planner's cap: the route comparison limit, the antenna work
/// cap and the optional planner cap.
fn planner_limits(
    route_limits: &core_routing::RouteLimits,
    max_work: usize,
    max_planner_work: Option<usize>,
) -> core_routing::RouteLimits {
    let mut limits = route_limits.clone();
    limits.max_comparisons = limits
        .max_comparisons
        .min(max_work)
        .min(max_planner_work.unwrap_or(usize::MAX));
    limits
}

/// Full scan count `charge_shape_scan` charges for routes with these counts.
fn charge_counts(
    prep: &Prepared,
    counts: [usize; 3],
    request: &AntennaRequest,
    stats: &mut AntennaStats,
) -> Result<()> {
    let count = counts[0]
        .saturating_add(counts[1])
        .saturating_add(counts[2])
        .saturating_add(prep.input.terminals.len());
    charge_work(&mut stats.work, count, request.max_work)
}
fn record_counts(r: &core_routing::Routes) -> [usize; 3] {
    [r.wires.len(), r.vias.len(), r.patches.len()]
}

/// The planner operations a repair uses (a session's persistent planner or a
/// one-shot one, behind one reference type).
trait Planner {
    fn upper_of(&self, layer: u32) -> Option<(u32, Vec<u32>)>;
    fn candidates(
        &mut self,
        routes: &core_routing::Routes,
        net: u32,
        layer: u32,
        gate_pins: &[u32],
        limits: &rustroad_core::jumper::JumperLimits,
        wide: bool,
    ) -> rustroad_core::Result<Vec<rustroad_core::jumper::Jumper>>;
    fn commit(&mut self, jumper: &rustroad_core::jumper::Jumper) -> rustroad_core::Result<()>;
    fn work(&self) -> usize;
}
impl Planner for rustroad_core::jumper::JumperPlanner<'_> {
    fn upper_of(&self, layer: u32) -> Option<(u32, Vec<u32>)> {
        Self::upper_of(self, layer)
    }
    fn candidates(
        &mut self,
        routes: &core_routing::Routes,
        net: u32,
        layer: u32,
        gate_pins: &[u32],
        limits: &rustroad_core::jumper::JumperLimits,
        wide: bool,
    ) -> rustroad_core::Result<Vec<rustroad_core::jumper::Jumper>> {
        if wide {
            Self::wide_candidates(self, routes, net, layer, gate_pins, limits)
        } else {
            Self::candidates(self, routes, net, layer, gate_pins, limits)
        }
    }
    fn commit(&mut self, jumper: &rustroad_core::jumper::Jumper) -> rustroad_core::Result<()> {
        Self::commit(self, jumper)
    }
    fn work(&self) -> usize {
        Self::work(self)
    }
}

#[allow(clippy::too_many_lines)]
fn repair_prepared<'a>(
    path: &Path,
    base_rev: &str,
    request: &RepairRequest,
    metadata: &mut crate::Metadata,
    placed: &[rustroad_core::Placed],
    prep: &'a Prepared,
    session: Option<RepairSession<'_, 'a>>,
) -> Result<RepairReport> {
    use rustroad_core::jumper::{Jumper, JumperPlanner, apply, apply_in_place};
    let in_session = session.is_some();
    let (in_memory, mut session_index, mut session_planner, paranoid) = match session {
        Some(RepairSession {
            before,
            before_bytes,
            source,
            index,
            planner,
            planner_limits,
            paranoid,
        }) => (
            Some((before, before_bytes, source)),
            Some(index),
            Some((planner, planner_limits)),
            paranoid,
        ),
        None => (None, None, None, false),
    };
    let mut antenna = request.antenna.clone();
    if antenna.selected_nets.is_some()
        || (request.selected_report.is_some() && request.report.is_some())
        || (request.selected_report.is_some()
            && matches!(request.scope, RepairScope::CompleteDesign))
        || (in_session
            && (request.selected_report.is_some()
                || request.report.is_some()
                || matches!(request.scope, RepairScope::CompleteDesign)))
    {
        return Err(fail(
            "INVALID_ARGUMENT",
            "selected-report needs an explicit repair scope and no legacy report",
        ));
    }
    let memory = (request.selected_report.is_some() || in_session)
        .then(|| ReportMemory::new(MAX_REPORT_MEMORY_BYTES));
    let selected_input = match (&request.selected_report, &memory) {
        (Some(path), Some(memory)) => Some(report::SelectedInput::load(path, memory)?),
        _ => None,
    };
    let input_limits = match (&selected_input, &in_memory) {
        (Some(input), _) => Some(&input.analysis.limits),
        (None, Some((before, _, _))) => Some(
            &before
                .selection
                .as_ref()
                .ok_or_else(|| fail("STALE_REPORT", "the selected check has no selection"))?
                .limits,
        ),
        (None, None) => None,
    };
    if let Some(rows) = request.max_rows {
        antenna.max_rows = rows;
    } else if let Some(limits) = input_limits {
        if antenna.max_rows != AntennaRequest::default().max_rows
            && antenna.max_rows != limits.max_rows
        {
            return Err(fail(
                "REPORT_LIMIT_MISMATCH",
                "typed row bound conflicts with the selected report",
            ));
        }
        antenna.max_rows = limits.max_rows;
    }
    check_budgets(&antenna)?;
    if input_limits.is_some_and(|limits| *limits != AnalysisLimits::from(&antenna)) {
        return Err(fail(
            "REPORT_LIMIT_MISMATCH",
            "selected check and repair limits differ",
        ));
    }
    let mut output_hold = match (&memory, &request.scope) {
        (Some(memory), RepairScope::SelectedSupportedNets(names)) => {
            Some(memory.reserve(metadata_bytes(names)?)?)
        }
        _ => None,
    };
    if antenna.extra_shapes.is_some() {
        return Err(fail(
            "INVALID_ARGUMENT",
            "repair-antenna takes no what-if shapes",
        ));
    }
    if request.max_jumpers_per_net == 0
        || request.max_jumpers_per_net > 64
        || request.max_jumpers == 0
        || request.max_jumpers > 1_000_000
    {
        return Err(fail(
            "INVALID_ARGUMENT",
            "jumper budgets outside hard bounds",
        ));
    }
    request.jumper.validate()?;
    // A session holds the exclusive lock and edits logical revisions in
    // memory; the workspace HEAD stays at its materialized base.
    let current = if in_session {
        metadata.revision.clone()
    } else {
        crate::head(path)?
    };
    crate::check_base(base_rev, &current)?;
    crate::check_base(base_rev, &metadata.revision)?;
    let routing_scope;
    let selected_names;
    let selected;
    let before;
    let analysis;
    let mut stats = AntennaStats::default();
    let mut qualified = false;
    let (len0, wires0, vias0);
    let mut jumpers = Vec::new();
    let mut accepted: Vec<Jumper> = Vec::new();
    let mut unrepaired = Vec::new();
    let mut evaluated = 0usize;
    let mut planner_work = 0usize;
    let route_limits;
    let one_shot_limits;
    let mut built_index = None;
    {
        let design = &metadata.design;
        let bundle = metadata
            .physical
            .as_ref()
            .ok_or_else(|| fail("NO_PHYSICAL", "import a PDK design first"))?;
        let state = bundle
            .routing
            .as_ref()
            .ok_or_else(|| fail("NO_ROUTING", "route before the antenna repair"))?;
        let model = &bundle.connectivity;
        route_limits = state.config.limits.clone();
        one_shot_limits = planner_limits(&route_limits, antenna.max_work, request.max_planner_work);
        routing_scope = match state.scope {
            crate::routing::RouteScope::All => "all_signal_nets",
            crate::routing::RouteScope::Clock => "clock_nets_only",
        };
        selected_names = match &request.scope {
            RepairScope::CompleteDesign => Vec::new(),
            RepairScope::SelectedSupportedNets(nets) => {
                validate_selection(nets)?;
                nets.clone()
            }
        };
        selected = match &request.scope {
            RepairScope::CompleteDesign => None,
            RepairScope::SelectedSupportedNets(nets) => {
                let by_name: HashMap<&str, u32> = model
                    .nets
                    .iter()
                    .enumerate()
                    .map(|(i, net)| (net.name.as_str(), i as u32))
                    .collect();
                let routed = logical_routed(&state.routes, model.nets.len() as u32);
                let mut selected = BTreeSet::new();
                for name in nets {
                    let net = *by_name
                        .get(name.as_str())
                        .ok_or_else(|| fail("ANTENNA_SELECTION", format!("net {name} absent")))?;
                    if !routed.contains(&net) {
                        return Err(fail(
                            "ANTENNA_SELECTION",
                            format!("net {name} has no routed geometry"),
                        ));
                    }
                    selected.insert(net);
                }
                Some(selected)
            }
        };
        if prep.model_partial
            || (selected.is_none() && state.scope != crate::routing::RouteScope::All)
        {
            return Err(fail(
                "ANTENNA_UNMODELED",
                "complete repair requires all-signal routing and a supported model; an explicit supported-net selection is required for a partial route",
            ));
        }
        if let Some(input) = &selected_input {
            charge_work(&mut stats.work, input.input_bytes(), antenna.max_work)?;
        }
        if let Some((_, bytes, _)) = &in_memory {
            charge_work(&mut stats.work, *bytes, antenna.max_work)?;
        }
        if selected.is_some()
            && let Some(report) = &request.report
        {
            // A supplied checker report describes the full routed scope. Bind it
            // before selecting, even if unselected macro histories remain partial.
            let (all_rows, _) = evaluate_all(
                prep,
                design,
                model,
                &state.routes,
                &antenna,
                &mut stats,
                &mut false,
                Vec::new(),
                None,
                None,
                None,
                None,
            )?;
            bind_report(
                report,
                &current,
                antenna.safety_margin,
                cut_area_source(&prep.sources),
                &all_rows.data,
            )?;
        }
        let index: &NetIndex = match &session_index {
            Some(index) => {
                index.check(&state.routes)?;
                index
            }
            None => built_index.insert(NetIndex::new(prep, &state.routes)?),
        };
        let mut coverage = Vec::new();
        let (rows_before, _) = evaluate_all(
            prep,
            design,
            model,
            &state.routes,
            &antenna,
            &mut stats,
            &mut qualified,
            Vec::new(),
            selected.as_ref(),
            memory.as_ref(),
            (selected_input.is_some() || in_session).then_some(&mut coverage),
            Some(index),
        )?;
        if qualified {
            return Err(fail(
                "ANTENNA_UNMODELED",
                "repair requires a complete native antenna model; use independent foundry checking for hierarchical pin histories",
            ));
        }
        if selected.is_none()
            && let Some(report) = &request.report
        {
            bind_report(
                report,
                &current,
                antenna.safety_margin,
                cut_area_source(&prep.sources),
                &rows_before.data,
            )?;
        }
        analysis = if let (Some(memory), true) = (&memory, selected_input.is_some() || in_session) {
            let fresh = selected_analysis(
                prep,
                design,
                model,
                placed,
                state,
                &antenna,
                &selected_names,
                coverage,
                in_memory.map(|(_, _, source)| source),
            )?;
            if let Some(input) = &selected_input {
                input.bind(
                    &current,
                    antenna.safety_margin,
                    &design.name,
                    prep.dbu,
                    routing_scope,
                    &prep.sources,
                    &fresh,
                    &rows_before.data,
                    memory,
                )?;
            }
            if let Some((before, _, _)) = &in_memory {
                report::bind_in_memory(
                    before,
                    &current,
                    antenna.safety_margin,
                    &design.name,
                    prep.dbu,
                    routing_scope,
                    &prep.sources,
                    &fresh,
                    &rows_before.data,
                )?;
            }
            Some(fresh)
        } else {
            None
        };
        drop(selected_input);
        if selected.is_some() {
            let observed: BTreeSet<&str> = rows_before
                .data
                .iter()
                .map(|row| row.net.as_str())
                .collect();
            if let Some(name) = selected_names
                .iter()
                .find(|name| !observed.contains(name.as_str()))
            {
                return Err(fail(
                    "ANTENNA_SELECTION",
                    format!("net {name} has no native gate/rule observation"),
                ));
            }
        }
        before = count(&rows_before.data);
        let routes = &state.routes;
        (len0, wires0, vias0) = (
            routes.stats.wire_length_dbu,
            routes.wires.len(),
            routes.vias.len(),
        );
        if !before.nets.is_empty() {
            let input = &prep.input;
            // A session keeps one planner whose index equals a fresh build
            // over the current routes at every attempt start.
            let mut one_shot = None;
            let planner: &mut dyn Planner = match &mut session_planner {
                Some((slot, limits)) => {
                    if limits.max_comparisons != one_shot_limits.max_comparisons {
                        return Err(fail("ANTENNA_REPAIR", "session planner limits differ"));
                    }
                    if slot.is_none() {
                        **slot = Some(JumperPlanner::persistent(input, routes, limits)?);
                    }
                    let planner = slot.as_mut().unwrap();
                    planner.begin()?;
                    planner
                }
                None => one_shot.insert(JumperPlanner::new(input, routes, &one_shot_limits)?),
            };
            let trace = std::env::var_os("RUSTROAD_JUMPER_TRACE").is_some();
            let name_of = |l: u32| input.layers[l as usize].name.clone();
            let layer_id = |name: &str| -> Option<u32> {
                input
                    .layers
                    .iter()
                    .position(|l| l.name == name)
                    .map(|i| i as u32)
            };
            let rank: HashMap<u32, usize> = prep
                .order
                .iter()
                .enumerate()
                .map(|(i, &l)| (l, i))
                .collect();
            // Record counts of the full routes with every jumper accepted so
            // far; candidate evaluation charges the full scan it replaced.
            let mut full = record_counts(routes);
            // Once the planner's work budget is spent, every remaining selected net
            // is reported unrepaired (its worst before-row) instead of aborting.
            let mut exhausted = false;
            for net_name in &before.nets {
                if exhausted {
                    if let Some(row) = rows_before
                        .data
                        .iter()
                        .filter(|r| r.violated && &r.net == net_name)
                        .min_by_key(|r| layer_id(&r.layer).and_then(|l| rank.get(&l)).copied())
                    {
                        if let Some(hold) = &mut output_hold {
                            hold.grow(
                                2 * mem::size_of::<Unrepaired>()
                                    + net_name.len()
                                    + row.layer.len()
                                    + PLANNER_BUDGET.len()
                                    + 256,
                            )?;
                        }
                        unrepaired.push(Unrepaired {
                            net: net_name.clone(),
                            layer: row.layer.clone(),
                            ratio: row.ratio,
                            effective_limit: row.effective_limit,
                            reason: PLANNER_BUDGET.into(),
                        });
                    }
                    continue;
                }
                let net = model
                    .nets
                    .iter()
                    .position(|n| &n.name == net_name)
                    .ok_or_else(|| fail("ANTENNA_REPAIR", format!("net {net_name} absent")))?
                    as u32;
                let gate_names: Vec<(String, u32)> = index
                    .terminals(net)
                    .iter()
                    .filter_map(|&ti| {
                        let (name, gate, _, _) =
                            terminal_info(prep, design, model, ti as usize, None);
                        (gate > 0).then_some((name, input.terminals[ti as usize].pin))
                    })
                    .collect();
                // This net's records: jumpers and their rule checks touch only
                // them, so a net view gives the full routes' answers.
                let mut routes_net = index.local(routes, net)?;
                let eval = |r: &core_routing::Routes,
                            current: &core_routing::Routes,
                            full: [usize; 3],
                            scratch: &mut AntennaStats|
                 -> Result<Rows> {
                    let (a, b) = (record_counts(r), record_counts(current));
                    let counts = [0, 1, 2].map(|k| full[k] - b[k] + a[k]);
                    charge_counts(prep, counts, &antenna, scratch)?;
                    let shapes = net_index::local_shapes(prep, index, r, net)?;
                    let cap = antenna.max_shapes_per_net.min(antenna.max_total_shapes);
                    if shapes.len() > cap {
                        return Err(Error::Budget(
                            if antenna.max_total_shapes <= antenna.max_shapes_per_net {
                                "ANTENNA: max_total_shapes"
                            } else {
                                "ANTENNA: max_shapes_per_net"
                            }
                            .into(),
                        ));
                    }
                    evaluate_net(
                        prep,
                        design,
                        model,
                        net,
                        &shapes,
                        &antenna,
                        scratch,
                        &mut false,
                        memory.as_ref(),
                    )
                };
                let mut inserted = 0usize;
                loop {
                    let rows = eval(&routes_net, &routes_net, full, &mut stats)?;
                    let bad: Vec<&CheckRow> = rows.data.iter().filter(|r| r.violated).collect();
                    let Some(row) = bad
                        .iter()
                        .min_by_key(|r| layer_id(&r.layer).and_then(|l| rank.get(&l)).copied())
                        .copied()
                    else {
                        break;
                    };
                    let mut stop = |reason: &str| -> Result<Unrepaired> {
                        if let Some(hold) = &mut output_hold {
                            hold.grow(
                                2 * mem::size_of::<Unrepaired>()
                                    + net_name.len()
                                    + row.layer.len()
                                    + reason.len()
                                    + 256,
                            )?;
                        }
                        Ok(Unrepaired {
                            net: net_name.clone(),
                            layer: row.layer.clone(),
                            ratio: row.ratio,
                            effective_limit: row.effective_limit,
                            reason: reason.into(),
                        })
                    };
                    if inserted >= request.max_jumpers_per_net
                        || jumpers.len() >= request.max_jumpers
                    {
                        unrepaired.push(stop("jumper budget reached")?);
                        break;
                    }
                    let layer = layer_id(&row.layer)
                        .ok_or_else(|| fail("ANTENNA_REPAIR", "row layer is not a route layer"))?;
                    if input.layers[layer as usize].vertical.is_none() {
                        unrepaired.push(stop(
                            "cut-layer rule: a jumper cannot shorten a via partial net",
                        )?);
                        break;
                    }
                    let expanded = request.jumper.max_gap_pitches
                        > rustroad_core::jumper::JumperLimits::default().max_gap_pitches;
                    let cumulative = row.kind.starts_with("cumulative_");
                    if planner.upper_of(layer).is_none() && !(expanded && cumulative) {
                        unrepaired.push(stop("no routing layer above the violating layer")?);
                        break;
                    }
                    let excess0 = excess_by_layer(&rows.data);
                    charge_work(
                        &mut stats.work,
                        rows.data.iter().map(|r| r.gates.len()).sum(),
                        antenna.max_work,
                    )?;
                    let violated0 = violated_gates(&rows.data);
                    let x0 = excess0[&row.layer].0;
                    let tried = evaluated;
                    // (layer excess after, clean, edited net routes, jumpers, rows)
                    type Choice = (f64, bool, core_routing::Routes, Vec<Jumper>, Rows);
                    let judge = |trial: core_routing::Routes,
                                 chosen: Vec<Jumper>,
                                 scratch: &mut AntennaStats|
                     -> Result<Option<Choice>> {
                        let after = eval(&trial, &routes_net, full, scratch)?;
                        charge_work(
                            &mut scratch.work,
                            after.data.iter().map(|r| r.gates.len()).sum(),
                            antenna.max_work,
                        )?;
                        let fresh = new_gate_violation(&after.data, &violated0);
                        let x = excess_by_layer(&after.data)
                            .get(&row.layer)
                            .map_or(0.0, |e| e.0);
                        if trace {
                            eprintln!(
                                "[jumper] {net_name} {} x0 {x0:.3} -> {x:.3} fresh {fresh} jumpers {:?}",
                                row.layer,
                                chosen
                                    .iter()
                                    .map(|c| (c.gate_side, c.far_side))
                                    .collect::<Vec<_>>()
                            );
                        }
                        if fresh || x >= x0 {
                            return Ok(None);
                        }
                        let clean = !after.data.iter().any(|r| r.violated);
                        Ok(Some((x, clean, trial, chosen, after)))
                    };
                    let better = |a: &Choice, b: &Option<Choice>| -> bool {
                        b.as_ref()
                            .is_none_or(|b| (a.1 && !b.1) || (a.1 == b.1 && a.0 < b.0))
                    };
                    // A: one jumper on the longest runs of the gates' partial
                    // net; the first that clears the net, else the largest drop.
                    // Seeds: the gates of the violating partial nets of this layer.
                    let row_gates: BTreeSet<&String> = bad
                        .iter()
                        .filter(|r| r.layer == row.layer)
                        .flat_map(|r| r.gates.iter())
                        .collect();
                    let seeds: Vec<u32> = gate_names
                        .iter()
                        .filter(|(n, _)| row_gates.contains(n))
                        .map(|(_, p)| *p)
                        .collect();
                    let candidates = match planner.candidates(
                        &routes_net,
                        net,
                        layer,
                        &seeds,
                        &request.jumper,
                        false,
                    ) {
                        // Only the planner's own work and spatial limits are charged here.
                        Err(rustroad_core::Error::Budget(m)) => {
                            if trace {
                                eprintln!("[jumper] {net_name}: {m}");
                            }
                            unrepaired.push(stop(PLANNER_BUDGET)?);
                            exhausted = true;
                            break;
                        }
                        other => other?,
                    };
                    let mut best: Option<Choice> = None;
                    for c in candidates {
                        evaluated += 1;
                        let trial = apply(input, &routes_net, &c)?;
                        if let Some(choice) = judge(trial, vec![c], &mut stats)?
                            && better(&choice, &best)
                        {
                            let clean = choice.1;
                            best = Some(choice);
                            if clean {
                                break;
                            }
                        }
                    }
                    // B: isolate every gate of the violating partial net with a
                    // jumper on its nearest run (multi-sink trees: the trunk
                    // keeps no gate once each sink is cut off).
                    if !best.as_ref().is_some_and(|b| b.1) {
                        let nearest = rustroad_core::jumper::JumperLimits {
                            nearest_first: true,
                            per_run: 1,
                            ..request.jumper.clone()
                        };
                        let mut trial = routes_net.clone();
                        let mut chosen = Vec::new();
                        for (name, pin) in &gate_names {
                            if !row_gates.contains(name)
                                || inserted + chosen.len() >= request.max_jumpers_per_net
                                || jumpers.len() + chosen.len() >= request.max_jumpers
                            {
                                continue;
                            }
                            let c = match planner.candidates(
                                &trial,
                                net,
                                layer,
                                &[*pin],
                                &nearest,
                                false,
                            ) {
                                Err(rustroad_core::Error::Budget(m)) => {
                                    if trace {
                                        eprintln!("[jumper] {net_name}: {m}");
                                    }
                                    exhausted = true;
                                    break;
                                }
                                other => other?,
                            };
                            if let Some(c) = c.into_iter().next() {
                                evaluated += 1;
                                trial = apply(input, &trial, &c)?;
                                chosen.push(c);
                            }
                        }
                        if exhausted {
                            unrepaired.push(stop(PLANNER_BUDGET)?);
                            break;
                        }
                        if !chosen.is_empty()
                            && let Some(choice) = judge(trial, chosen, &mut stats)?
                            && better(&choice, &best)
                        {
                            best = Some(choice);
                        }
                    }
                    // C: On a multi-gate trunk a single cut can concentrate
                    // the conductor on either side. During an expanded retry
                    // only, keep cutting the longest run of the worst remaining
                    // island in a private trial. Only a fully judged set of cuts
                    // can enter the planner or change the published route.
                    if expanded && !best.as_ref().is_some_and(|b| b.1) {
                        // Prefer the short, low-capacitance edit. Only if it
                        // stalls, try a wider span on later layers, then on all.
                        // A cumulative row includes damage incurred before this
                        // metal was deposited. If its own runs cannot clear it,
                        // restart on successively lower routing layers of the
                        // same gate island. Each attempt starts from the original
                        // routes and shares the planner and evaluation budgets.
                        let earlier = if cumulative {
                            &prep.order[..rank[&layer]]
                        } else {
                            &[]
                        };
                        let lower = earlier
                            .iter()
                            .rev()
                            .copied()
                            .filter(|&l| input.layers[l as usize].vertical.is_some())
                            .flat_map(|l| [(l, false, false), (l, true, true)]);
                        for (base, wide_upper, wide_base) in [
                            (layer, false, false),
                            (layer, true, false),
                            (layer, true, true),
                        ]
                        .into_iter()
                        .chain(lower)
                        {
                            if best.as_ref().is_some_and(|b| b.1) {
                                break;
                            }
                            if planner.upper_of(base).is_none() {
                                continue;
                            }
                            let mut trial = routes_net.clone();
                            let mut chosen = Vec::new();
                            let mut island = if base == layer {
                                seeds.clone()
                            } else {
                                let gates: BTreeSet<_> = row.gates.iter().collect();
                                gate_names
                                    .iter()
                                    .filter(|(name, _)| gates.contains(name))
                                    .map(|(_, pin)| *pin)
                                    .collect()
                            };
                            let mut target_layer = base;
                            let longest = rustroad_core::jumper::JumperLimits {
                                nearest_first: false,
                                per_run: 1,
                                max_candidates: 1,
                                ..request.jumper.clone()
                            };
                            while inserted + chosen.len() < request.max_jumpers_per_net
                                && jumpers.len() + chosen.len() < request.max_jumpers
                            {
                                let wide = if target_layer == base {
                                    wide_base
                                } else {
                                    wide_upper
                                };
                                let candidates = planner.candidates(
                                    &trial,
                                    net,
                                    target_layer,
                                    &island,
                                    &longest,
                                    wide,
                                );
                                let cuts = match candidates {
                                    Err(rustroad_core::Error::Budget(_)) => break,
                                    other => other?,
                                };
                                let Some(cut) = cuts.into_iter().next() else {
                                    // A short upper run may leave no legal landing pair.
                                    // Reduce the gate's earlier contribution instead.
                                    if rank[&target_layer] > rank[&base] && wide_base {
                                        target_layer = base;
                                        continue;
                                    }
                                    break;
                                };
                                trial = apply(input, &trial, &cut)?;
                                chosen.push(cut);
                                evaluated += 1;
                                let checked = eval(&trial, &routes_net, full, &mut stats)?;
                                charge_work(
                                    &mut stats.work,
                                    checked.data.iter().map(|r| r.gates.len()).sum(),
                                    antenna.max_work,
                                )?;
                                // A Metal N bridge can create a cumulative violation
                                // on N+1. Chase that island only in this private trial.
                                // The published edit still has to pass the full judge.
                                let next = checked
                                    .data
                                    .iter()
                                    .filter(|r| r.violated)
                                    .filter_map(|r| Some((layer_id(&r.layer)?, r)))
                                    .min_by(|(la, a), (lb, b)| {
                                        rank.get(la).cmp(&rank.get(lb)).then_with(|| {
                                            (b.ratio / b.effective_limit)
                                                .total_cmp(&(a.ratio / a.effective_limit))
                                        })
                                    });
                                let Some((next_layer, worst)) = next else {
                                    if let Some(choice) = judge(trial, chosen, &mut stats)?
                                        && better(&choice, &best)
                                    {
                                        best = Some(choice);
                                    }
                                    break;
                                };
                                if trace {
                                    eprintln!(
                                        "[jumper] {net_name} trial {} remaining {} {:.3}",
                                        chosen.len(),
                                        worst.layer,
                                        worst.ratio / worst.effective_limit
                                    );
                                }
                                if next_layer != layer
                                    && !new_gate_violation(&checked.data, &violated0)
                                {
                                    if let Some(choice) = judge(trial, chosen, &mut stats)?
                                        && better(&choice, &best)
                                    {
                                        best = Some(choice);
                                    }
                                    break;
                                }
                                target_layer = if next_layer == layer
                                    && worst.kind.starts_with("cumulative_")
                                {
                                    base
                                } else {
                                    next_layer
                                };
                                if input.layers[target_layer as usize].vertical.is_none()
                                    || planner.upper_of(target_layer).is_none()
                                {
                                    break;
                                }
                                let gates: BTreeSet<_> = worst.gates.iter().collect();
                                island = gate_names
                                    .iter()
                                    .filter(|(name, _)| gates.contains(name))
                                    .map(|(_, pin)| *pin)
                                    .collect();
                                if island.is_empty() {
                                    break;
                                }
                            }
                        }
                    }
                    let Some((_, _, trial, chosen, after)) = best else {
                        unrepaired.push(stop(if evaluated == tried {
                            "no legal jumper position on the gates' partial net"
                        } else {
                            "no jumper candidate lowers the partial-net ratio"
                        })?);
                        break;
                    };
                    let e1 = excess_by_layer(&after.data);
                    for c in &chosen {
                        let cut_layer = name_of(c.layer);
                        let (_, r0, lim) = excess0.get(&cut_layer).copied().unwrap_or_else(|| {
                            (
                                0.0,
                                0.0,
                                e1.get(&cut_layer).map_or(row.effective_limit, |e| e.2),
                            )
                        });
                        planner.commit(c)?;
                        if let Some(hold) = &mut output_hold {
                            hold.grow(
                                2 * mem::size_of::<JumperRecord>()
                                    + net_name.len()
                                    + input.layers[c.layer as usize].name.len()
                                    + input.layers[c.upper as usize].name.len()
                                    + input.vias[c.via as usize].name.len()
                                    + 256,
                            )?;
                        }
                        jumpers.push(JumperRecord {
                            net: net_name.clone(),
                            layer: name_of(c.layer),
                            upper: name_of(c.upper),
                            via: input.vias[c.via as usize].name.clone(),
                            gate_side: c.gate_side,
                            far_side: c.far_side,
                            gate_distance_um: c.gate_distance as f64 / f64::from(prep.dbu),
                            run_length_um: c.run_length as f64 / f64::from(prep.dbu),
                            ratio_before: r0,
                            ratio_after: e1.get(&cut_layer).map_or(0.0, |e| e.1),
                            effective_limit: lim,
                        });
                    }
                    let (a, b) = (record_counts(&trial), record_counts(&routes_net));
                    full = [0, 1, 2].map(|k| full[k] - b[k] + a[k]);
                    accepted.extend(chosen.iter().cloned());
                    routes_net = trial;
                    inserted += chosen.len();
                }
            }
            planner_work = planner.work();
        }
        drop(rows_before);
    }
    // Apply the accepted jumpers to the full routes in acceptance order (the
    // same edits `apply` made one by one) and re-index them.
    if !accepted.is_empty() {
        let bundle = metadata.physical.as_mut().unwrap();
        let routes = &mut bundle.routing.as_mut().unwrap().routes;
        for c in &accepted {
            let splice = apply_in_place(&prep.input, routes, c)?;
            if let Some((Some(planner), _)) = &mut session_planner {
                planner.splice(&splice)?;
            }
        }
        match &mut session_index {
            Some(index) => **index = NetIndex::new(prep, routes)?,
            None => built_index = Some(NetIndex::new(prep, routes)?),
        }
    }
    if let Some((Some(planner), _)) = &mut session_planner {
        let routes = &metadata
            .physical
            .as_ref()
            .unwrap()
            .routing
            .as_ref()
            .unwrap()
            .routes;
        planner.rebase(routes)?;
        if paranoid && !planner.matches_fresh(routes)? {
            return Err(fail(
                "ANTENNA_REPAIR",
                "persistent jumper planner index differs from a fresh build",
            ));
        }
    }
    let design = &metadata.design;
    let bundle = metadata.physical.as_ref().unwrap();
    let state = bundle.routing.as_ref().unwrap();
    let routes = &state.routes;
    let after = if jumpers.is_empty() {
        before.clone()
    } else {
        let index = match &session_index {
            Some(index) => &**index,
            None => built_index.as_ref().unwrap(),
        };
        let rows = evaluate_all(
            prep,
            design,
            &bundle.connectivity,
            routes,
            &antenna,
            &mut stats,
            &mut qualified,
            Vec::new(),
            selected.as_ref(),
            memory.as_ref(),
            None,
            Some(index),
        )?
        .0;
        count(&rows.data)
    };
    let (len1, wires1, vias1) = (
        routes.stats.wire_length_dbu,
        routes.wires.len(),
        routes.vias.len(),
    );
    let status = if selected.is_some() {
        if before.violations == 0 {
            "subset_clean"
        } else if jumpers.is_empty() {
            "subset_unrepaired"
        } else if after.violations == 0 {
            "subset_repaired"
        } else {
            "subset_partial"
        }
    } else if before.violations == 0 {
        "clean"
    } else if jumpers.is_empty() {
        "unrepaired"
    } else if after.violations == 0 {
        "repaired"
    } else {
        "partial"
    };
    let mut revision = current.clone();
    if !jumpers.is_empty() && (!in_session || paranoid) {
        core_routing::validate_with_work_limit(
            &prep.input,
            routes,
            &route_limits,
            antenna.max_work,
        )?;
        if !in_session {
            metadata.parent_revision = current.clone();
            revision = crate::commit_in_place(path, metadata, placed)?.revision;
        }
    }
    Ok(RepairReport {
        schema: REPAIR_SCHEMA,
        status,
        method: "layer jumpers: the violating layer's straight run nearest the gates is cut and \
                 bridged on the next routing layer up (two vias and a short wire); candidates \
                 are accepted only when the native partial-net ratio of the net drops without a \
                 new violated row; netlist and placement unchanged",
        design: metadata.design.name.clone(),
        base_revision: current,
        revision,
        routing_scope,
        repair_scope: if selected.is_some() {
            "selected_supported_nets"
        } else {
            "complete_native_design"
        },
        selected_nets: selected_names,
        requires_full_revalidation: true,
        safety_margin: antenna.safety_margin,
        before,
        after,
        jumpers,
        unrepaired,
        stats: RepairStats {
            candidates_evaluated: evaluated,
            planner_work,
            antenna_work: stats.work,
            wire_length_dbu_before: len0,
            wire_length_dbu_after: len1,
            wires_before: wires0,
            wires_after: wires1,
            vias_before: vias0,
            vias_after: vias1,
            report_memory: memory
                .as_ref()
                .map(|memory| memory.stats(stats.report_memory_bytes)),
        },
        drc_status: "unchecked",
        antenna_status: if selected.is_some() {
            "partial_selected_supported_nets"
        } else {
            "native_only"
        },
        selected_analysis: analysis,
        _report_hold: output_hold.map(Arc::new),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_history_requires_a_consistent_single_layer_interface() {
        use PinAntennaKind::{DiffArea, GateArea, MaxAreaCar, PartialMetalArea};
        let value = |kind, value| lef::PinAntennaValue {
            kind,
            value,
            layer: Some("M2".into()),
        };
        let mut pin = lef::PinAntenna {
            macro_name: "array".into(),
            pin: "A".into(),
            gate_area: 2,
            diff_area: 0,
            layer_qualified: true,
            values: vec![
                value(GateArea, 2),
                value(PartialMetalArea, 6),
                value(MaxAreaCar, 4 * RATIO_SCALE),
            ],
        };
        let history = block_history(&pin, 2, "M2").unwrap();
        assert_eq!(
            (history.rank, history.metal, history.car),
            (2, 6, 4 * RATIO_SCALE)
        );
        assert!(base_history(&pin, Some((0, "M1"))).is_none());
        pin.values[2].value = 2 * RATIO_SCALE;
        assert!(block_history(&pin, 2, "M2").is_none());
        pin.values = vec![value(DiffArea, 2), value(PartialMetalArea, 6)];
        let history = block_history(&pin, 2, "M2").unwrap();
        assert_eq!((history.metal, history.car), (6, 0));
        pin.values[0].layer = Some("M1".into());
        assert!(block_history(&pin, 2, "M2").is_none());
        pin.values[0].layer = None;
        assert!(block_history(&pin, 2, "M2").is_none());
    }

    #[test]
    fn report_binding_preserves_multiple_gates_on_one_net_layer_and_kind() {
        let first = CheckRow {
            net: "clock".into(),
            layer: "M2".into(),
            kind: "cumulative_area".into(),
            gates: vec!["g1/CK".into()],
            diffusions: vec![],
            gate_area_um2: 0.1,
            diff_area_um2: 0.0,
            metal_um2: 30.0,
            effective_metal_um2: None,
            denominator_um2: 0.1,
            ratio: 300.0,
            limit: 200.0,
            effective_limit: 200.0,
            rule: "ANTENNACUMAREARATIO".into(),
            rules: RulePair {
                keyword_no_diff: "ANTENNACUMAREARATIO".into(),
                no_diff: Some(Limit::Value { ratio: 200.0 }),
                keyword_with_diff: "ANTENNACUMDIFFAREARATIO".into(),
                with_diff: None,
                gate_plus_diff: None,
            },
            violated: true,
            exceeds_lef_limit: true,
        };
        let mut second = first.clone();
        second.gates[0] = "g2/CK".into();
        let rows = vec![first, second];
        let before = violated_gates(&rows[..1]);
        assert!(!new_gate_violation(&rows[..1], &before));
        assert!(new_gate_violation(&rows[1..], &before));
        let root =
            std::env::temp_dir().join(format!("rustroad-antenna-bind-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("report.json");
        let mut report = serde_json::json!({"schema": ANTENNA_SCHEMA, "workspace_revision":"rev4",
            "safety_margin":{"fraction":0.0}, "scope":{"extra_shapes":0},
            "violations":2, "checks":rows});
        std::fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
        bind_report(&path, "rev4", 0.0, None, &rows).unwrap();
        let mut calibrated = report.clone();
        let source = SourceCheck {
            role: "antenna_cut_area".into(),
            path: root.join("model.json"),
            sha256: "5".repeat(64),
        };
        calibrated["scope"]["cut_area_model_sha256"] = serde_json::json!(source.sha256);
        calibrated["sources"] = serde_json::json!([source]);
        std::fs::write(&path, serde_json::to_vec(&calibrated).unwrap()).unwrap();
        bind_report(&path, "rev4", 0.0, Some(&source), &rows).unwrap();
        assert!(bind_report(&path, "rev4", 0.0, None, &rows).is_err());
        calibrated["sources"][0]["sha256"] = serde_json::json!("7".repeat(64));
        std::fs::write(&path, serde_json::to_vec(&calibrated).unwrap()).unwrap();
        assert!(
            bind_report(&path, "rev4", 0.0, Some(&source), &rows)
                .unwrap_err()
                .to_string()
                .contains("cut-area model source or digest differs")
        );
        report["checks"][1]["gates"][0] = serde_json::json!("another_gate");
        std::fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
        assert!(
            bind_report(&path, "rev4", 0.0, None, &rows)
                .unwrap_err()
                .to_string()
                .contains("STALE_REPORT")
        );
        report["checks"].as_array_mut().unwrap().pop();
        std::fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
        assert!(
            bind_report(&path, "rev4", 0.0, None, &rows)
                .unwrap_err()
                .to_string()
                .contains("STALE_REPORT")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn r(lx: i64, ly: i64, ux: i64, uy: i64) -> Rect {
        Rect { lx, ly, ux, uy }
    }
    #[test]
    fn union_area_and_perimeter_merge_overlaps() {
        let mut used = 0;
        let mut work = 0;
        // Two overlapping 10x2 bars forming an L: area 10*2 + 2*8 = 36; perimeter 2*(10+10) = 40.
        let (a, p) = union_area_perimeter(
            &[r(0, 0, 10, 2), r(0, 0, 2, 10)],
            100,
            &mut used,
            &mut work,
            10000,
        )
        .unwrap();
        assert_eq!((a, p), (36, 40));
        // Collinear lattice edges with overlapping end extensions = one bar.
        let (a, p) = union_area_perimeter(
            &[r(0, 0, 6, 2), r(4, 0, 10, 2), r(8, 0, 14, 2)],
            100,
            &mut used,
            &mut work,
            10000,
        )
        .unwrap();
        assert_eq!((a, p), (28, 32));
        // Disjoint shapes add up; touching edges merge.
        let (a, p) = union_area_perimeter(
            &[r(0, 0, 1, 1), r(1, 0, 2, 1)],
            100,
            &mut used,
            &mut work,
            10000,
        )
        .unwrap();
        assert_eq!((a, p), (2, 6));
        assert!(
            union_area_perimeter(
                &[r(0, 0, 10, 2), r(1, 1, 3, 9), r(5, 5, 7, 7)],
                4,
                &mut used,
                &mut work,
                10000,
            )
            .is_err()
        );
    }
    #[test]
    fn weighted_cut_union_observes_each_physical_tile_once() {
        let first = r(0, 0, 10, 2);
        let next = r(5, 0, 15, 2);
        let (mut used, mut work) = (0, 0);
        let (area, perimeter, effective) = union_area_perimeter_weighted(
            &[first, next, first],
            |rect| if *rect == first { 4 } else { 2 },
            100,
            &mut used,
            &mut work,
            10000,
        )
        .unwrap();
        assert_eq!((area, perimeter, effective), (30, 34, Some(100)));
    }
    #[test]
    fn rule_selection_and_pwl() {
        let pwl = Limit::Pwl {
            points: vec![
                [0.0, 400.0],
                [0.0125, 400.0],
                [0.0225, 2609.0],
                [22.5, 11600.0],
            ],
        };
        assert_eq!(pwl.at(0.0), 400.0);
        assert!((pwl.at(0.4347) - (2609.0 + (0.4347 - 0.0225) / 22.4775 * 8991.0)).abs() < 1e-9);
        assert_eq!(pwl.at(100.0), 11600.0);
        // Diffusion-only rule evaluated at zero diffusion for gate-only nets.
        let sky = RulePair {
            keyword_no_diff: "ANTENNASIDEAREARATIO".into(),
            no_diff: None,
            keyword_with_diff: "ANTENNADIFFSIDEAREARATIO".into(),
            with_diff: Some(pwl),
            gate_plus_diff: None,
        };
        assert_eq!(sky.limit(0.0).unwrap().0, 400.0);
        assert!(sky.limit(1.0).unwrap().0 > 2609.0);
        assert_eq!(sky.denominator(0.5, 1.0), 0.5);
        // GF180 Metal2+: diff rule with gate-plus-diff; no non-diff rule.
        let gf = RulePair {
            keyword_no_diff: "ANTENNASIDEAREARATIO".into(),
            no_diff: None,
            keyword_with_diff: "ANTENNADIFFSIDEAREARATIO".into(),
            with_diff: Some(Limit::Value { ratio: 400.0 }),
            gate_plus_diff: Some(15.0),
        };
        assert_eq!(gf.denominator(2.6, 0.41), 2.6 + 15.0 * 0.41);
        assert_eq!(gf.denominator(2.6, 0.0), 2.6);
        // Metal1: only the non-diff rule exists and applies with diffusion too.
        let m1 = RulePair {
            keyword_no_diff: "ANTENNASIDEAREARATIO".into(),
            no_diff: Some(Limit::Value { ratio: 400.0 }),
            keyword_with_diff: "ANTENNADIFFSIDEAREARATIO".into(),
            with_diff: None,
            gate_plus_diff: None,
        };
        assert_eq!(
            m1.limit(0.3).unwrap(),
            (400.0, "ANTENNASIDEAREARATIO".to_string())
        );
        let none = RulePair {
            no_diff: None,
            with_diff: None,
            ..m1
        };
        assert!(none.limit(0.0).is_none());
    }
}
