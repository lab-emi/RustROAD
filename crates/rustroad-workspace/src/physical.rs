//! Bounded physical preparation, with explicit PDK role bindings.
//! Resource/coverage contract: docs/power-io-budget.md.
use crate::pdk::{PhysicalBundle, Technology};
use crate::{Error, Result};
use rustroad_core::connectivity::{
    Connection, ConnectivityLimits, Direction, Net, PinOwner, PinUse, Port,
};
use rustroad_core::io::{IoConstraints, IoLimits, IoPin, place_boundary_io};
use rustroad_core::power::{
    PowerCell, PowerRow, RailConfig, RailLimits, RailPolarity, RailReport, validate_rail_continuity,
};
use rustroad_core::supply::SupplyGrid;
use rustroad_core::{Cell, Design, Limits, Placed, def_name};
use rustroad_formats::{lef, verilog};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
mod canonical;

fn default_added() -> usize {
    250_000
}
fn default_fanout() -> usize {
    8
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TieCell {
    pub cell: String,
    pub pin: String,
    /// A logic cell used as the constant source (e.g. sky130 `inv_1` with
    /// `A` on ground for a logic 1) instead of a dedicated tie master: its
    /// one input is joined to the cell's own `supply` rail by the track
    /// router. Absent: `cell` has only outputs and supply pins (`conb_1`,
    /// `tieh`/`tiel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_input: Option<TieRailInput>,
}
/// A dedicated constant cell the input netlist may contain (e.g. sky130
/// `conb_1` from synthesis): the import dissolves its instances into
/// literals, which the `tie_high`/`tie_low` policy then implements.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConstantCell {
    pub cell: String,
    #[serde(default)]
    pub high: Vec<String>,
    #[serde(default)]
    pub low: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TieRailInput {
    pub pin: String,
    pub supply: RailPolarity,
}
impl TieCell {
    /// Rail input pin and whether it is tied to power.
    pub fn rail(&self) -> Option<(&str, bool)> {
        self.rail_input
            .as_ref()
            .map(|r| (r.pin.as_str(), r.supply == RailPolarity::Power))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapConfig {
    pub cell: String,
    /// Maximum clear horizontal interval between reserved tap-cell edges.
    pub max_gap: i64,
    /// Opt-in spatial pattern. Absent preserves the original uniform policy.
    /// Actual diffusion/body coverage requires independent GDS verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<rustroad_core::tap::TapPattern>,
    pub well_layer: String,
    pub substrate_layer: String,
    /// Some abstract LEFs expose only metal supply pins. Body contacts then
    /// require the original GDS and independent extraction/LVS verification.
    #[serde(default)]
    pub body_view: TapBodyView,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TapBodyView {
    #[default]
    Lef,
    Gds,
}
/// Explicit PDK identity-buffer role for separating aliased output ports.
/// Functional equivalence must be verified against the selected Liberty.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortBuffer {
    pub cell: String,
    pub input_pin: String,
    pub output_pin: String,
}
/// In-core mesh policy. All dimensions, including the cut centre pitches,
/// are expressed in the exact database units of the technology LEF.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyMesh {
    pub rail_width: i64,
    pub vertical: rustroad_core::pdn::StrapPattern,
    pub horizontal: rustroad_core::pdn::StrapPattern,
    pub top_layer: String,
    pub top_via: String,
    /// Two cuts per interface at the specified pitch. A zero selects a
    /// single, centred fixed via (for a transition with a larger cut).
    pub cut_pitches: Vec<i64>,
    pub top_cut_pitch: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supply_mesh: Option<SupplyMesh>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macro_supply: Option<crate::macro_supply::Config>,
    pub power_net: String,
    pub ground_net: String,
    pub power_pin: String,
    pub ground_pin: String,
    pub body_power_pins: Vec<String>,
    pub body_ground_pins: Vec<String>,
    pub rail_layer: String,
    pub strap_layer: String,
    pub via: String,
    /// Original fixed vias in order from the rail to the strap layer.
    /// Empty keeps the single `via` behavior.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rail_via_stack: Vec<String>,
    pub io_layer: String,
    pub tie_high: TieCell,
    pub tie_low: TieCell,
    /// Constant cells of the input netlist to rebuild with the tie policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constant_cells: Vec<ConstantCell>,
    pub filler_cells: Vec<String>,
    pub alternating_rows: bool,
    #[serde(default)]
    pub cell_spacing_sites: u32,
    /// Core regions (DBU) closed to placed cells: logic, ties, clock and ECO
    /// buffers. Row intervals inside them are removed before placement, cut
    /// outwards to whole sites; taps and fillers still cover those rows. A
    /// narrow channel between macros whose pins face away from it is one:
    /// every wire of a cell placed there leaves through the channel mouth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placement_blockages: Vec<rustroad_core::Rect>,
    #[serde(default)]
    pub io_width: Option<i64>,
    /// Grow square signal I/O pins to at least the I/O layer LEF AREA.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub io_min_area: bool,
    #[serde(default)]
    pub io_spacing: Option<i64>,
    #[serde(default)]
    pub strap_width: Option<i64>,
    #[serde(default)]
    pub strap_spacing: Option<i64>,
    /// Distance from the west die edge to the supply region, in DBU.
    /// Reserves room for signal pads on intermediate via-stack layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supply_left_inset: Option<i64>,
    #[serde(default = "default_added")]
    pub max_added_cells: usize,
    #[serde(default = "default_fanout")]
    pub max_tie_fanout: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap: Option<TapConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<crate::clock::ClockConfig>,
    /// Give each output port its own net. Constants get independent sources;
    /// other aliases and input-to-output feedthroughs use this buffer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_buffer: Option<PortBuffer>,
    /// Optional bounded trees on nonclock primary inputs; clocks remain under CTS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_buffer: Option<crate::input_buffer::Config>,
    /// Analytic placer (`rustroad_core::place`); absent keeps fixed-order
    /// packing, the deterministic baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placer: Option<rustroad_core::place::PlaceConfig>,
    /// Explicit I/O assignment (connectivity-aware order from `floorplan`);
    /// absent keeps round-robin side assignment in port order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_plan: Option<rustroad_core::io::IoPlan>,
}
/// Schema of a net-weight file (`place --net-weights`).
pub const NET_WEIGHTS_SCHEMA: &str = "rustroad.net-weights.v1";
/// Largest number of weighted nets in one file.
pub const MAX_WEIGHTED_NETS: usize = 1_000_000;
/// Largest number of `placement_blockages` regions.
pub const MAX_PLACEMENT_BLOCKAGES: usize = 64;
/// Timing-driven placement weights: net name -> weight in milli-units
/// (1000 = 1.0, at most `rustroad_core::place::MAX_NET_WEIGHT`). Nets not
/// listed keep 1000.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetWeights {
    pub schema: String,
    /// Free-form provenance (the STA revision and rule that produced them).
    #[serde(default)]
    pub source: serde_json::Value,
    pub weights: std::collections::BTreeMap<String, u32>,
}
impl NetWeights {
    pub fn validate(&self) -> Result<()> {
        if self.schema != NET_WEIGHTS_SCHEMA {
            return Err(Error::Invalid(format!(
                "net weights schema {} is not {NET_WEIGHTS_SCHEMA}",
                self.schema
            )));
        }
        if self.weights.len() > MAX_WEIGHTED_NETS {
            return Err(Error::Budget("net weights: too many nets".into()));
        }
        if let Some((n, w)) = self
            .weights
            .iter()
            .find(|(_, w)| **w == 0 || **w > rustroad_core::place::MAX_NET_WEIGHT)
        {
            return Err(Error::Invalid(format!(
                "net weight {w} of {n} is outside 1..={}",
                rustroad_core::place::MAX_NET_WEIGHT
            )));
        }
        Ok(())
    }
}
/// Schema of a placement seed file (`place --seed`).
pub const PLACEMENT_SEED_SCHEMA: &str = "rustroad.placement-seed.v1";
/// ECO placement seed: instance name -> lower-left (DBU), typically the
/// previous layout of the same design. Seeded cells are legalized from their
/// seed; new cells start at their net neighbours (no global placement).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementSeed {
    pub schema: String,
    #[serde(default)]
    pub source: serde_json::Value,
    pub cells: std::collections::BTreeMap<String, [i64; 2]>,
    /// Clock sinks of the source revision's tree in leaf order. `clock-tree`
    /// reuses this order, and so the source topology, when its sink set is
    /// unchanged; empty for a source without a clock tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clock_sinks: Vec<String>,
    /// Sinks (instance, pin) of each buffer regrouped by the source's
    /// `clock-tree` (`regroup_prefixes`). A level partitioned exactly by these
    /// lists keeps the partition when it is regrouped again.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub regroup: std::collections::BTreeMap<String, Vec<[String; 2]>>,
}
impl PlacementSeed {
    pub fn validate(&self) -> Result<()> {
        if self.schema != PLACEMENT_SEED_SCHEMA {
            return Err(Error::Invalid(format!(
                "placement seed schema {} is not {PLACEMENT_SEED_SCHEMA}",
                self.schema
            )));
        }
        if self.cells.len() > MAX_WEIGHTED_NETS || self.clock_sinks.len() > MAX_WEIGHTED_NETS {
            return Err(Error::Budget("placement seed: too many cells".into()));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.clock_sinks.len());
        if let Some(name) = self.clock_sinks.iter().find(|n| !seen.insert(n.as_str())) {
            return Err(Error::Invalid(format!(
                "placement seed: clock sink {name} repeated"
            )));
        }
        let sinks = self.regroup.values().map(Vec::len).sum::<usize>();
        if self.regroup.len() > MAX_WEIGHTED_NETS || sinks > MAX_WEIGHTED_NETS {
            return Err(Error::Budget(
                "placement seed: too many regrouped sinks".into(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(sinks);
        if let Some([i, p]) = self
            .regroup
            .values()
            .flatten()
            .find(|s| !seen.insert((s[0].as_str(), s[1].as_str())))
        {
            return Err(Error::Invalid(format!(
                "placement seed: regrouped sink {i}/{p} repeated"
            )));
        }
        Ok(())
    }
}
/// What the seeded placer did.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedUse {
    /// Cells placed from their seed.
    pub seeded: usize,
    /// Cells without a seed (new ECO cells, renamed clock buffers).
    pub unseeded: usize,
    /// Seed entries no current cell has (removed or renamed cells).
    pub unmatched: usize,
    /// Legalization displacement of the seeded cells (Manhattan, DBU).
    pub max_displacement_dbu: i64,
    pub total_displacement_dbu: i64,
}
/// Wirelength record of the last placement (pin-to-pin HPWL, DBU).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementReport {
    /// Pass used to choose the final boundary pins. Its work is included in work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_pass: Option<Box<PlacementReport>>,
    /// Explicit numerical target outcome; absent on the legacy path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub electrostatic: Option<rustroad_core::place::ElectrostaticReport>,
    pub mode: String,
    pub hpwl_dbu: u64,
    /// Fixed-order packing of the same cells into the same intervals.
    pub baseline_hpwl_dbu: u64,
    pub global_hpwl_dbu: u64,
    pub work: u64,
    pub status: String,
    /// Timing-driven weights applied (absent: unweighted placement).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_weights: Option<WeightUse>,
    /// Seeded ECO placement (absent: global placement).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<SeedUse>,
    /// Cells placed at their fixed-pin anchors: legalized before global
    /// placement (`anchor_isolated`) or retargeted after it
    /// (`retarget_isolated`); absent when both are off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchored_cells: Option<usize>,
}
/// What the placer did with `NetWeights`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeightUse {
    /// Listed nets found in the placement model and weighted.
    pub applied: usize,
    /// Listed nets the model does not have (supply, unconnected or renamed
    /// nets); reported, never guessed.
    pub unmatched: usize,
    pub max_weight: u32,
    /// Weighted HPWL / 1000 of the result (same nets as `hpwl_dbu`).
    pub weighted_hpwl_dbu: u64,
}
impl PhysicalConfig {
    pub fn validate(&self) -> Result<()> {
        // Validate the requested final target before the provisional I/O pass
        // substitutes its own (looser) overflow threshold.
        if let Some(solver) = self.placer.as_ref().and_then(|p| p.electrostatic.as_ref()) {
            solver.validate()?;
        }
        if let Some(mesh) = &self.supply_mesh
            && (mesh.cut_pitches.len() != self.rail_via_stack.len().max(1)
                || mesh.cut_pitches.iter().any(|p| *p < 0)
                || mesh.top_cut_pitch <= 0
                || mesh.rail_width <= 0
                || !rustroad_core::valid_object_name(&mesh.top_layer)
                || !rustroad_core::valid_object_name(&mesh.top_via)
                || [&self.strap_layer, &self.io_layer, &self.rail_layer].contains(&&mesh.top_layer))
        {
            return Err(Error::Invalid("invalid supply mesh configuration".into()));
        }
        if self.rail_via_stack.len() > 8
            || self
                .rail_via_stack
                .iter()
                .any(|v| !rustroad_core::valid_object_name(v))
            || self.rail_via_stack.first().is_some_and(|v| *v != self.via)
        {
            return Err(Error::Invalid("invalid rail via stack".into()));
        }
        if let Some(macro_supply) = &self.macro_supply {
            macro_supply.validate()?;
        }
        if self.cell_spacing_sites > 64
            || (self.cell_spacing_sites > 0 && self.tap.is_none() && self.placer.is_none())
        {
            return Err(Error::Invalid(
                "cell spacing needs tap-reserved rows or analytic placer and <=64 sites".into(),
            ));
        }
        // Only the analytic placer reads the blocked intervals; the
        // fixed-order fallback would ignore them silently.
        if self.placement_blockages.len() > MAX_PLACEMENT_BLOCKAGES
            || (!self.placement_blockages.is_empty() && self.placer.is_none())
            || self
                .placement_blockages
                .iter()
                .any(|b| b.lx >= b.ux || b.ly >= b.uy)
        {
            return Err(Error::Invalid(format!(
                "placement blockages need the analytic placer, lx<ux, ly<uy and at most {MAX_PLACEMENT_BLOCKAGES} regions"
            )));
        }
        if let Some(c) = &self.clock {
            c.validate()?;
        }
        if let Some(c) = &self.input_buffer {
            c.validate()?;
        }
        if let Some(b) = &self.port_buffer
            && (b.input_pin == b.output_pin
                || [&b.cell, &b.input_pin, &b.output_pin]
                    .iter()
                    .any(|n| !rustroad_core::valid_object_name(n)))
        {
            return Err(Error::Invalid("invalid output-port buffer role".into()));
        }
        if let Some(t) = &self.tap
            && (t.max_gap < 0
                || t.well_layer == t.substrate_layer
                || [&t.cell, &t.well_layer, &t.substrate_layer]
                    .iter()
                    .any(|n| !rustroad_core::valid_object_name(n)))
        {
            return Err(Error::Invalid("invalid tap policy".into()));
        }
        if let Some(TapConfig {
            max_gap,
            pattern: Some(rustroad_core::tap::TapPattern::Staggered { phase, .. }),
            ..
        }) = &self.tap
            && (*max_gap <= 0 || *phase < 0 || phase >= max_gap)
        {
            return Err(Error::Invalid("invalid staggered tap phase/pitch".into()));
        }
        if self.max_added_cells > crate::storage::MAX_CELLS
            || self.constant_cells.len() > 16
            || self.constant_cells.iter().any(|c| {
                c.high.len() + c.low.len() == 0
                    || c.high.len() + c.low.len() > 64
                    || c.cell == self.tie_high.cell
                    || c.cell == self.tie_low.cell
            })
            || self.max_tie_fanout == 0
            || self.max_tie_fanout > 10_000
            || self.filler_cells.is_empty()
            || self.filler_cells.len() > 64
            || self.body_power_pins.len() > 64
            || self.body_ground_pins.len() > 64
        {
            return Err(Error::Budget("physical configuration limit".into()));
        }
        for name in [
            &self.power_net,
            &self.ground_net,
            &self.power_pin,
            &self.ground_pin,
            &self.rail_layer,
            &self.strap_layer,
            &self.via,
            &self.io_layer,
            &self.tie_high.cell,
            &self.tie_high.pin,
            &self.tie_low.cell,
            &self.tie_low.pin,
        ]
        .into_iter()
        .chain(
            [&self.tie_high, &self.tie_low]
                .into_iter()
                .filter_map(|t| t.rail_input.as_ref().map(|r| &r.pin)),
        )
        .chain(
            self.constant_cells
                .iter()
                .flat_map(|c| std::iter::once(&c.cell).chain(&c.high).chain(&c.low)),
        )
        .chain(self.filler_cells.iter())
        .chain(self.body_power_pins.iter())
        .chain(self.body_ground_pins.iter())
        {
            if !rustroad_core::valid_object_name(name) {
                return Err(Error::Invalid("invalid physical configuration name".into()));
            }
        }
        if self.power_net == self.ground_net
            || self.power_pin == self.ground_pin
            || self.rail_layer == self.strap_layer
        {
            return Err(Error::Invalid(
                "power/ground or routing-layer roles must be distinct".into(),
            ));
        }
        if self.io_layer == self.rail_layer || self.io_layer == self.strap_layer {
            return Err(Error::Invalid(
                "I/O requires a layer separate from supply routing".into(),
            ));
        }
        if self.io_width.is_some_and(|v| v <= 0)
            || self.strap_width.is_some_and(|v| v <= 0)
            || self.io_spacing.is_some_and(|v| v < 0)
            || self.strap_spacing.is_some_and(|v| v < 0)
        {
            return Err(Error::Invalid("invalid physical width/spacing".into()));
        }
        if self.supply_left_inset.is_some_and(|inset| inset < 0) {
            return Err(Error::Invalid("negative left supply inset".into()));
        }
        let mut power = HashSet::new();
        power.insert(self.power_pin.as_str());
        for p in &self.body_power_pins {
            if !power.insert(p.as_str()) {
                return Err(Error::Invalid("duplicate power pin role".into()));
            }
        }
        let mut ground = HashSet::new();
        ground.insert(self.ground_pin.as_str());
        for p in &self.body_ground_pins {
            if !ground.insert(p.as_str()) {
                return Err(Error::Invalid("duplicate ground pin role".into()));
            }
        }
        if power.iter().any(|p| ground.contains(p)) {
            return Err(Error::Invalid("ambiguous power/ground pin role".into()));
        }
        // One master may serve both values only through rail inputs of
        // opposite supplies (same input pin, different rail).
        if self.tie_high.cell == self.tie_low.cell
            && self.tie_high.pin == self.tie_low.pin
            && !matches!(
                (&self.tie_high.rail_input, &self.tie_low.rail_input),
                (Some(h), Some(l)) if h.pin == l.pin && h.supply != l.supply
            )
        {
            return Err(Error::Invalid(
                "high/low tie outputs must be distinct".into(),
            ));
        }
        for t in [&self.tie_high, &self.tie_low] {
            if t.rail_input.as_ref().is_some_and(|r| r.pin == t.pin) {
                return Err(Error::Invalid(
                    "tie rail input and output must be different pins".into(),
                ));
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PhysicalState {
    pub io_pins: Vec<IoPin>,
    pub rails: RailReport,
    pub supply: SupplyGrid,
    pub fillers_added: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap: Option<rustroad_core::tap::TapReport>,
}

pub(super) fn validate_tap_master(bundle: &PhysicalBundle) -> Result<()> {
    let Some(cfg) = bundle.config.as_ref() else {
        return Ok(());
    };
    let Some(tap) = &cfg.tap else {
        if !bundle.generated_taps.is_empty() {
            return Err(Error::Invalid("tap instances without policy".into()));
        }
        return Ok(());
    };
    let m = bundle
        .connectivity
        .masters
        .iter()
        .find(|m| m.name == tap.cell)
        .ok_or_else(|| Error::Invalid("tap master absent".into()))?;
    if !m.class.as_deref().is_some_and(|c| {
        c.split_whitespace()
            .any(|s| s.eq_ignore_ascii_case("WELLTAP"))
    }) || m.pins.iter().any(|p| !p.use_.is_supply())
    {
        return Err(Error::Invalid(
            "tap master must be a signal-free LEF WELLTAP".into(),
        ));
    }
    for (name, usage, body) in [
        (&cfg.power_pin, PinUse::Power, &tap.well_layer),
        (&cfg.ground_pin, PinUse::Ground, &tap.substrate_layer),
    ] {
        let p = m
            .pins
            .iter()
            .find(|p| &p.name == name && p.use_ == usage)
            .ok_or_else(|| Error::Invalid("tap primary pin missing or wrong use".into()))?;
        let has = |name: &str| {
            p.ports.iter().flatten().any(|g| match g {
                rustroad_core::connectivity::Geometry::Rect { layer, .. }
                | rustroad_core::connectivity::Geometry::Polygon { layer, .. } => layer == name,
            })
        };
        if (tap.body_view == TapBodyView::Lef && !has(body)) || !has(&cfg.rail_layer) {
            return Err(Error::Invalid(
                "tap must expose both body and primary rail geometry on its supply pin".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn attach_supplies(
    masters: &[rustroad_core::connectivity::Master],
    instance_masters: &[u32],
    ports: &mut Vec<Port>,
    nets: &mut Vec<Net>,
    pins: &mut Vec<Connection>,
    cfg: &PhysicalConfig,
    limits: &ConnectivityLimits,
) -> Result<()> {
    cfg.validate()?;
    if nets.len() + 2 > limits.max_nets || pins.len() + 2 > limits.max_pins {
        return Err(Error::Budget("supply net/pin capacity".into()));
    }
    for name in [&cfg.power_net, &cfg.ground_net] {
        if nets.iter().any(|n| n.aliases.contains(name)) || ports.iter().any(|p| &p.name == name) {
            return Err(Error::Invalid(
                "supply name conflicts with a logical signal".into(),
            ));
        }
    }
    let first = nets.len() as u32;
    for (name, use_) in [
        (&cfg.power_net, PinUse::Power),
        (&cfg.ground_net, PinUse::Ground),
    ] {
        nets.push(Net {
            name: name.clone(),
            aliases: vec![name.clone()],
            class: None,
            use_,
        });
        let port = ports.len() as u32;
        ports.push(Port {
            name: name.clone(),
            direction: Direction::Inout,
            bits: vec![name.clone()],
            use_,
        });
        pins.push(Connection {
            owner: PinOwner::Port { port, bit: 0 },
            net: Some(nets.len() as u32 - 1),
        });
    }
    for pin in pins.iter_mut() {
        if let PinOwner::Instance { instance, terminal } = pin.owner {
            let spec =
                &masters[instance_masters[instance as usize] as usize].pins[terminal as usize];
            if spec.use_.is_supply() {
                let supply = if spec.name == cfg.power_pin
                    || cfg.body_power_pins.contains(&spec.name)
                {
                    (PinUse::Power, first)
                } else if spec.name == cfg.ground_pin || cfg.body_ground_pins.contains(&spec.name) {
                    (PinUse::Ground, first + 1)
                } else {
                    return Err(Error::Invalid(format!("unmapped supply pin {}", spec.name)));
                };
                if spec.use_ != supply.0 {
                    return Err(Error::Invalid("supply role disagrees with LEF USE".into()));
                }
                pin.net = Some(supply.1);
            }
        }
    }
    fold_tie_rails(masters, instance_masters, nets, pins, first)
}

/// The reserved rail-input tie wires (`ties::RAIL_*_WIRE`) are the supply
/// nets: their pins (tie-cell inputs only) move to the power/ground net and
/// the wire nets are removed (net indices above them shift down).
fn fold_tie_rails(
    masters: &[rustroad_core::connectivity::Master],
    instance_masters: &[u32],
    nets: &mut Vec<Net>,
    pins: &mut [Connection],
    first: u32,
) -> Result<()> {
    let mut fold: Vec<(u32, u32)> = Vec::new();
    for (wire, target) in [
        (crate::ties::RAIL_POWER_WIRE, first),
        (crate::ties::RAIL_GROUND_WIRE, first + 1),
    ] {
        if let Some(i) = nets
            .iter()
            .position(|n| n.aliases.iter().any(|a| a == wire))
        {
            if nets[i].aliases.len() != 1 || i as u32 >= first {
                return Err(Error::Invalid(format!("tie rail wire {wire} is aliased")));
            }
            fold.push((i as u32, target));
        }
    }
    if fold.is_empty() {
        return Ok(());
    }
    for pin in pins.iter_mut() {
        let Some(n) = pin.net else { continue };
        let Some(&(_, target)) = fold.iter().find(|(r, _)| *r == n) else {
            continue;
        };
        let input = match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let spec =
                    &masters[instance_masters[instance as usize] as usize].pins[terminal as usize];
                !spec.use_.is_supply() && spec.direction == Some(Direction::Input)
            }
            PinOwner::Port { .. } => false,
        };
        if !input {
            return Err(Error::Invalid(
                "tie rail wire drives something other than a cell input".into(),
            ));
        }
        pin.net = Some(target);
    }
    let mut removed: Vec<u32> = fold.iter().map(|(r, _)| *r).collect();
    removed.sort_unstable();
    let mut index = 0u32;
    nets.retain(|_| {
        let keep = removed.binary_search(&index).is_err();
        index += 1;
        keep
    });
    for pin in pins.iter_mut() {
        if let Some(n) = pin.net {
            pin.net = Some(n - removed.partition_point(|&r| r < n) as u32);
        }
    }
    Ok(())
}

/// Instance signal pins tied to a supply net (rail-input tie cells), in
/// connectivity pin order: (pin index, supply net). The track router joins
/// each to the instance's own rail; exports report them on the supply net.
pub(crate) fn rail_tie_pins(bundle: &PhysicalBundle) -> Vec<(u32, u32)> {
    let model = &bundle.connectivity;
    model
        .pins
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let net = p.net?;
            let PinOwner::Instance { instance, terminal } = p.owner else {
                return None;
            };
            let spec = &model.masters[model.instance_masters[instance as usize] as usize].pins
                [terminal as usize];
            (model.nets[net as usize].use_.is_supply() && !spec.use_.is_supply())
                .then_some((i as u32, net))
        })
        .collect()
}

/// Include in-place converted sources as well as newly inserted tie cells.
/// Only configured constant masters and proven supply-tied inputs qualify.
fn known_tie_bindings(bundle: &PhysicalBundle) -> Result<Vec<crate::ties::TieBinding>> {
    let Some(cfg) = &bundle.config else {
        return Ok(Vec::new());
    };
    let model = &bundle.connectivity;
    if model.instance_masters.len() != bundle.netlist.instances.len() {
        return Err(Error::Invalid("tie discovery instance count".into()));
    }
    let index = rustroad_core::connectivity::PinIndex::new(
        model,
        &crate::pdk::connection_limits_for_cells(bundle.netlist.instances.len())?,
    )?;
    let mut bindings = bundle
        .ties
        .as_ref()
        .map_or_else(Vec::new, |r| r.bindings.clone());
    let mut known: HashMap<(String, String), bool> = bindings
        .iter()
        .map(|b| ((b.instance.clone(), b.pin.clone()), b.value))
        .collect();
    for (i, instance) in bundle.netlist.instances.iter().enumerate() {
        let master = &model.masters[model.instance_masters[i] as usize];
        for (value, spec) in [(true, &cfg.tie_high), (false, &cfg.tie_low)] {
            if instance.cell != spec.cell {
                continue;
            }
            if let Some((input, power)) = spec.rail() {
                let terminal = master
                    .pins
                    .iter()
                    .position(|p| p.name == input)
                    .ok_or_else(|| Error::Invalid("tie discovery input pin".into()))?;
                let pin = index.get(PinOwner::Instance {
                    instance: i as u32,
                    terminal: terminal as u32,
                })?;
                let Some(net) = model.pins[pin as usize].net else {
                    continue;
                };
                let want = if power { PinUse::Power } else { PinUse::Ground };
                if model.nets[net as usize].use_ != want {
                    continue;
                }
            }
            let terminal = master
                .pins
                .iter()
                .position(|p| p.name == spec.pin)
                .ok_or_else(|| Error::Invalid("tie discovery output pin".into()))?;
            let pin = index.get(PinOwner::Instance {
                instance: i as u32,
                terminal: terminal as u32,
            })?;
            let Some(net) = model.pins[pin as usize].net else {
                continue;
            };
            let key = (instance.name.clone(), spec.pin.clone());
            if let Some(previous) = known.get(&key) {
                if *previous != value {
                    return Err(Error::Invalid("tie discovery polarity conflict".into()));
                }
                continue;
            }
            known.insert(key, value);
            bindings.push(crate::ties::TieBinding {
                instance: instance.name.clone(),
                pin: spec.pin.clone(),
                net: model.nets[net as usize].name.clone(),
                value,
            });
        }
    }
    Ok(bindings)
}

/// External ports need separate identities at import. Defer the physical
/// fanout split until sink coordinates have been legalized.
pub(super) fn separate_tie_ports(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    limits: &Limits,
) -> Result<()> {
    split_ties(design, bundle, limits, None).map(|_| ())
}

fn split_ties(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    limits: &Limits,
    placed: Option<&[Placed]>,
) -> Result<Vec<[i64; 2]>> {
    let mut all_bindings = known_tie_bindings(bundle)?;
    all_bindings.sort_unstable_by(|a, b| (&a.instance, &a.pin).cmp(&(&b.instance, &b.pin)));
    let (Some(cfg), Some(report)) = (&bundle.config, &mut bundle.ties) else {
        return Ok(Vec::new());
    };
    if all_bindings.is_empty() {
        return Ok(Vec::new());
    }
    let model = &bundle.connectivity;
    if model.pins.len() > limits.max_cells.saturating_mul(16) {
        return Err(Error::Budget("tie distribution pin scan".into()));
    }
    struct Group {
        binding: crate::ties::TieBinding,
        template: verilog::Instance,
        master: u32,
        active: String,
        used: usize,
    }
    let mut wanted: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, binding) in all_bindings.iter().enumerate() {
        wanted.entry(binding.instance.as_str()).or_default().push(i);
    }
    let mut templates = vec![None; all_bindings.len()];
    for (i, instance) in bundle.netlist.instances.iter().enumerate() {
        if let Some(bindings) = wanted.get(instance.name.as_str()) {
            for &binding in bindings {
                templates[binding] = Some((instance.clone(), model.instance_masters[i]));
            }
        }
    }
    let mut groups = all_bindings
        .iter()
        .zip(templates)
        .map(|(b, template)| {
            let (template, master) =
                template.ok_or_else(|| Error::Invalid("tie source missing".into()))?;
            Ok(Group {
                binding: b.clone(),
                template,
                master,
                active: b.net.clone(),
                used: 0,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let by_alias: HashMap<&str, usize> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g.binding.net.as_str(), i))
        .collect();
    let mut net_groups = HashMap::new();
    for (net, record) in model.nets.iter().enumerate() {
        for alias in &record.aliases {
            if let Some(&group) = by_alias.get(alias.as_str())
                && net_groups.insert(net as u32, group).is_some()
            {
                return Err(Error::Invalid("multiple tie sources on one net".into()));
            }
        }
    }
    if net_groups.len() != groups.len() {
        return Err(Error::Invalid("tie net binding missing".into()));
    }
    drop(by_alias);
    let mut names: HashSet<String> = bundle
        .netlist
        .instances
        .iter()
        .map(|i| i.name.as_str())
        .chain(bundle.netlist.wires.iter().map(|w| w.name.as_str()))
        .chain(bundle.netlist.ports.iter().map(|p| p.name.as_str()))
        .filter(|n| n.starts_with(crate::ties::TIE_COPY_PREFIX))
        .map(str::to_owned)
        .collect();
    let mut additions = Vec::new();
    let mut sequence = 0usize;
    let existing_added = report.new_cells;
    let existing_cells = design.cells.len();
    let mut advance = |group: &mut Group| -> Result<()> {
        if group.used < cfg.max_tie_fanout {
            return Ok(());
        }
        {
            if existing_added + additions.len() >= cfg.max_added_cells
                || existing_cells + additions.len() >= limits.max_cells
            {
                return Err(Error::Budget(
                    "tie fanout distribution added-cell limit".into(),
                ));
            }
            let (name, net) = loop {
                if sequence > limits.max_cells.saturating_add(names.len()) {
                    return Err(Error::Budget("tie distribution name search".into()));
                }
                let name = format!("{}{sequence}", crate::ties::TIE_COPY_PREFIX);
                let net = format!("{}{sequence}", crate::ties::TIE_COPY_NET_PREFIX);
                sequence += 1;
                if !names.contains(&name) && !names.contains(&net) {
                    names.insert(name.clone());
                    names.insert(net.clone());
                    break (name, net);
                }
            };
            let mut cell = group.template.clone();
            cell.name = name.clone();
            for pin in &model.masters[group.master as usize].pins {
                if pin.direction == Some(Direction::Output)
                    && pin.name != group.binding.pin
                    && let Some(connection) =
                        cell.connections.iter_mut().find(|c| c.pin == pin.name)
                {
                    connection.signal = verilog::Expr::Unconnected;
                }
            }
            cell.connections
                .iter_mut()
                .find(|c| c.pin == group.binding.pin)
                .ok_or_else(|| Error::Invalid("tie source output missing".into()))?
                .signal = verilog::Expr::Ident(net.clone());
            additions.push((
                cell,
                crate::ties::TieBinding {
                    instance: name,
                    net: net.clone(),
                    pin: group.binding.pin.clone(),
                    value: group.binding.value,
                },
                group.master,
            ));
            group.active = net;
            group.used = 0;
        }
        Ok(())
    };
    let mut moved_ports = Vec::new();
    let mut declarations: HashMap<_, _> = bundle
        .netlist
        .ports
        .iter()
        .map(|p| (p.name.clone(), p.range))
        .chain(
            bundle
                .netlist
                .wires
                .iter()
                .map(|w| (w.name.clone(), w.range)),
        )
        .collect();
    for pin in &model.pins {
        if let (Some(net), PinOwner::Port { port, bit }) = (pin.net, pin.owner)
            && let Some(&group) = net_groups.get(&net)
            && model.ports[port as usize].direction == Direction::Output
        {
            let group = &mut groups[group];
            advance(group)?;
            if group.active != group.binding.net {
                let declaration = &bundle.netlist.ports[port as usize];
                let expr = match declaration.range {
                    None => verilog::Expr::Ident(declaration.name.clone()),
                    Some(range) => verilog::Expr::BitSelect {
                        name: declaration.name.clone(),
                        index: if range.msb <= range.lsb {
                            range.msb + i64::from(bit)
                        } else {
                            range.msb - i64::from(bit)
                        },
                    },
                };
                moved_ports.push((expr, group.active.clone()));
            }
            group.used += 1;
            if cfg.port_buffer.is_some() {
                // One physical source per external constant output. Any
                // subsequent output or internal load starts a fresh source.
                group.used = cfg.max_tie_fanout;
            }
        }
    }
    let mut centroids = HashMap::<String, [i128; 3]>::new();
    let mut loads = model
        .pins
        .iter()
        .filter_map(|pin| {
            let PinOwner::Instance { instance, terminal } = pin.owner else {
                return None;
            };
            Some((instance, terminal, *net_groups.get(&pin.net?)?))
        })
        .collect::<Vec<_>>();
    if let Some(placed) = placed {
        let points: Vec<_> = loads
            .iter()
            .map(|&(i, _, _)| {
                let p = placed[i as usize];
                [p.x + p.width / 2, p.y + p.height / 2]
            })
            .collect();
        let names: Vec<_> = loads
            .iter()
            .map(|&(i, t, _)| {
                let m = &model.masters[model.instance_masters[i as usize] as usize];
                (
                    design.cells[i as usize].name.as_str(),
                    m.pins[t as usize].name.as_str(),
                )
            })
            .collect();
        let mut order = crate::ties::spatial_order(&points, &names);
        order.sort_by_key(|&i| loads[i].2);
        loads = order.into_iter().map(|i| loads[i]).collect();
    }
    let mut pending = 0usize;
    for (instance, terminal, group) in loads {
        let spec = &model.masters[model.instance_masters[instance as usize] as usize].pins
            [terminal as usize];
        if spec.use_.is_supply() || spec.direction != Some(Direction::Input) {
            continue;
        }
        let group = &mut groups[group];
        let Some(placed) = placed else {
            if group.used == cfg.max_tie_fanout {
                pending += 1;
                group.used = 0;
            }
            group.used += 1;
            continue;
        };
        advance(group)?;
        if group.active != group.binding.net {
            let p = placed[instance as usize];
            let sum = centroids.entry(group.active.clone()).or_default();
            sum[0] += i128::from(p.x + p.width / 2);
            sum[1] += i128::from(p.y + p.height / 2);
            sum[2] += 1;
            declarations.insert(group.active.clone(), None);
            crate::connections::replace_pin(
                &mut bundle.netlist.instances[instance as usize],
                &model.masters[model.instance_masters[instance as usize] as usize],
                &spec.name,
                verilog::Expr::Ident(group.active.clone()),
                &declarations,
            )?;
        }
        group.used += 1;
    }
    let added = additions.len();
    if existing_added + added + pending > cfg.max_added_cells
        || existing_cells + added + pending > limits.max_cells
    {
        return Err(Error::Budget(
            "tie fanout distribution added-cell limit".into(),
        ));
    }
    let mut targets = Vec::with_capacity(added);
    for (cell, binding, master) in additions {
        let size = model.masters[master as usize].size;
        if let Some([x, y, count]) = centroids.get(&binding.net).copied() {
            targets.push([
                (x / count) as i64 - size[0] / 2,
                (y / count) as i64 - size[1] / 2,
            ]);
        }
        design.cells.push(Cell {
            fixed: None,
            name: cell.name.clone(),
            master: cell.cell.clone(),
            width: size[0],
            height: size[1],
        });
        bundle.netlist.wires.push(verilog::Wire {
            name: binding.net.clone(),
            range: None,
        });
        bundle.netlist.instances.push(cell);
        report.new_cells += 1;
        report.constant_bits += 1;
        if binding.value {
            report.high_cells += 1;
        } else {
            report.low_cells += 1;
        }
        report.bindings.push(binding);
    }
    crate::port_ties::split(
        &mut bundle.netlist,
        moved_ports,
        &mut names,
        &mut sequence,
        limits.max_cells.saturating_mul(16).min(256_000_000),
    )?;
    if added != 0 {
        relink(bundle)?;
    }
    Ok(targets)
}

/// Search every free row interval for the nearest site to the cluster
/// centroid. The intervals already exclude fixed macros, reserved taps,
/// supply keepouts and user blockages. Subtract the actual legalized cells
/// once and split the winning interval on each insertion.
fn distribute_ties(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    placed: &mut Vec<Placed>,
    limits: &Limits,
    supply: &SupplyGrid,
    gap: i64,
) -> Result<usize> {
    let start = placed.len();
    let targets = split_ties(design, bundle, limits, Some(placed))?;
    if design.cells.len() != start + targets.len() {
        return Err(Error::Invalid("missing spatial tie target".into()));
    }
    if targets.is_empty() {
        return Ok(0);
    }
    let mut by_row: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    for (p, c) in placed.iter().zip(&design.cells) {
        if c.fixed.is_none() {
            by_row
                .entry(p.y)
                .or_default()
                .push((p.x - gap, p.x + p.width + gap));
        }
    }
    for row in by_row.values_mut() {
        row.sort_unstable();
    }
    let mut free = Vec::new();
    for iv in exclude_supply(design, bundle, supply, free_intervals(design, bundle)?)? {
        let mut x = iv.lx;
        if let Some(row) = by_row.get(&iv.y) {
            let first = row.partition_point(|&(_, end)| end <= iv.lx);
            for &(a, b) in row[first..].iter().take_while(|&&(a, _)| a < iv.ux) {
                if x < a {
                    free.push((iv.y, x, a));
                }
                x = x.max(b);
            }
        }
        if x < iv.ux {
            free.push((iv.y, x, iv.ux));
        }
    }
    let site = design.site.width;
    let mut work = 0usize;
    for ([tx, ty], cell) in targets.into_iter().zip(&design.cells[start..]) {
        work = work.saturating_add(free.len());
        if work > limits.max_expansions {
            return Err(Error::Budget("tie site search".into()));
        }
        let width = cell.width;
        let (_, y, x, index) = free
            .iter()
            .enumerate()
            .filter(|(_, (_, a, b))| b - a >= width)
            .map(|(i, &(y, a, b))| {
                let x = (a + (tx - a + site / 2).div_euclid(site) * site).clamp(a, b - width);
                ((x - tx).abs() + (y - ty).abs(), y, x, i)
            })
            .min()
            .ok_or_else(|| Error::Invalid(format!("no legal row site for {}", cell.name)))?;
        let (_, a, b) = free.swap_remove(index);
        if a < x - gap {
            free.push((y, a, x - gap));
        }
        if x + width + gap < b {
            free.push((y, x + width + gap, b));
        }
        placed.push(Placed {
            id: 0,
            x,
            y,
            width,
            height: cell.height,
        });
    }
    Ok(work)
}

/// Separate aliased external outputs without scanning or copying full logic
/// cones. Only port records and a bounded AST rewrite are needed.
pub(super) fn isolate_output_ports(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    limits: &Limits,
) -> Result<()> {
    let Some(cfg) = &bundle.config else {
        return Ok(());
    };
    let Some(role) = &cfg.port_buffer else {
        return Ok(());
    };
    let model = &bundle.connectivity;
    let master = model
        .masters
        .iter()
        .find(|m| m.name == role.cell)
        .ok_or_else(|| Error::Invalid("output-port buffer master missing".into()))?;
    let signal: Vec<_> = master.pins.iter().filter(|p| !p.use_.is_supply()).collect();
    if signal.len() != 2
        || !signal
            .iter()
            .any(|p| p.name == role.input_pin && p.direction == Some(Direction::Input))
        || !signal
            .iter()
            .any(|p| p.name == role.output_pin && p.direction == Some(Direction::Output))
    {
        return Err(Error::Invalid(
            "output-port buffer needs one configured input and output".into(),
        ));
    }
    let mut by_net: std::collections::BTreeMap<u32, (bool, Vec<(u32, u32)>)> = Default::default();
    // Port pins precede instance pins in canonical tables, but do not assume
    // that ordering when validating imported/reopened data.
    for pin in &model.pins {
        let (Some(net), PinOwner::Port { port, bit }) = (pin.net, pin.owner) else {
            continue;
        };
        let group = by_net.entry(net).or_default();
        match model.ports[port as usize].direction {
            Direction::Output => group.1.push((port, bit)),
            _ => group.0 = true,
        }
    }
    let mut ports = Vec::new();
    let classes = model.net_classes();
    for (net, (has_input, outputs)) in by_net {
        if !classes[net as usize].is_digital() {
            continue;
        }
        for (port, bit) in outputs.into_iter().skip(usize::from(!has_input)) {
            let p = &bundle.netlist.ports[port as usize];
            ports.push(match p.range {
                None => verilog::Expr::Ident(p.name.clone()),
                Some(r) => verilog::Expr::BitSelect {
                    name: p.name.clone(),
                    index: if r.msb <= r.lsb {
                        r.msb + i64::from(bit)
                    } else {
                        r.msb - i64::from(bit)
                    },
                },
            });
        }
    }
    if ports.is_empty() {
        return Ok(());
    }
    if ports.len() > 100_000
        || ports.len()
            > cfg
                .max_added_cells
                .saturating_sub(bundle.ties.as_ref().map_or(0, |t| t.new_cells))
        || ports.len() > limits.max_cells.saturating_sub(design.cells.len())
    {
        return Err(Error::Budget("output-port buffer cell limit".into()));
    }
    let mut names: HashSet<String> = bundle
        .netlist
        .instances
        .iter()
        .map(|i| &i.name)
        .chain(bundle.netlist.wires.iter().map(|w| &w.name))
        .chain(bundle.netlist.ports.iter().map(|p| &p.name))
        .filter(|n| n.starts_with("rr_port_"))
        .cloned()
        .collect();
    let mut sequence = 0;
    let internals = crate::port_ties::detach(
        &mut bundle.netlist,
        &ports,
        &mut names,
        &mut sequence,
        limits.max_cells.saturating_mul(16).min(256_000_000),
        "rr_port_core_",
    )?;
    for (port, internal) in ports.into_iter().zip(internals) {
        let name = loop {
            if sequence > limits.max_cells.saturating_add(names.len()) {
                return Err(Error::Budget("output-port buffer name search".into()));
            }
            let name = format!("rr_port_buffer_{sequence}");
            sequence += 1;
            if names.insert(name.clone()) {
                break name;
            }
        };
        bundle.netlist.instances.push(verilog::Instance {
            cell: role.cell.clone(),
            name: name.clone(),
            connections: vec![
                verilog::Connection {
                    pin: role.input_pin.clone(),
                    signal: verilog::Expr::Ident(internal),
                },
                verilog::Connection {
                    pin: role.output_pin.clone(),
                    signal: port,
                },
            ],
        });
        design.cells.push(Cell {
            fixed: None,
            name: name.clone(),
            master: role.cell.clone(),
            width: master.size[0],
            height: master.size[1],
        });
        bundle.port_buffers.push(name);
    }
    relink(bundle)?;
    Ok(())
}

pub(super) fn validate_output_ports(bundle: &PhysicalBundle) -> Result<()> {
    let Some(cfg) = &bundle.config else {
        return Ok(());
    };
    if cfg.port_buffer.is_none() {
        return Ok(());
    }
    if bundle.port_buffers.len() > 100_000 || bundle.port_buffers.len() > cfg.max_added_cells {
        return Err(Error::Budget("output-port buffer count".into()));
    }
    let mut seen = HashMap::new();
    let classes = bundle.connectivity.net_classes();
    for pin in &bundle.connectivity.pins {
        let (Some(net), PinOwner::Port { port, .. }) = (pin.net, pin.owner) else {
            continue;
        };
        if !classes[net as usize].is_digital() {
            continue;
        }
        let output = bundle.connectivity.ports[port as usize].direction == Direction::Output;
        if let Some(previous_output) = seen.insert(net, output)
            && (previous_output || output)
        {
            return Err(Error::Invalid("external output ports share a net".into()));
        }
    }
    Ok(())
}

pub(super) fn validate_ties(bundle: &PhysicalBundle) -> Result<()> {
    let (Some(cfg), Some(report)) = (&bundle.config, &bundle.ties) else {
        return Ok(());
    };
    if report.bindings.len() != report.new_cells || report.bindings.len() > cfg.max_added_cells {
        return Err(Error::Invalid("tie report count mismatch".into()));
    }
    if report.constant_bits != report.new_cells
        || report.high_cells.checked_add(report.low_cells) != Some(report.new_cells)
        || report.bindings.iter().filter(|b| b.value).count() != report.high_cells
    {
        return Err(Error::Invalid("tie report polarity/count mismatch".into()));
    }
    let model = &bundle.connectivity;
    let bindings = known_tie_bindings(bundle)?;
    if bindings.is_empty() {
        return Ok(());
    }
    let required: HashSet<&str> = bindings.iter().map(|b| b.instance.as_str()).collect();
    let instances: HashMap<_, _> = bundle
        .netlist
        .instances
        .iter()
        .enumerate()
        .filter(|(_, c)| required.contains(c.name.as_str()))
        .map(|(i, c)| (c.name.as_str(), i))
        .collect();
    let mut net_sinks = vec![0usize; model.nets.len()];
    for pin in &model.pins {
        if let Some(net) = pin.net {
            let sink = match pin.owner {
                PinOwner::Instance { instance, terminal } => {
                    let p = &model.masters[model.instance_masters[instance as usize] as usize].pins
                        [terminal as usize];
                    !p.use_.is_supply() && p.direction == Some(Direction::Input)
                }
                PinOwner::Port { port, .. } => {
                    model.ports[port as usize].direction == Direction::Output
                }
            };
            if sink {
                net_sinks[net as usize] += 1;
            }
        }
    }
    let pin_index = rustroad_core::connectivity::PinIndex::new(
        model,
        &crate::pdk::connection_limits_for_cells(bundle.netlist.instances.len())?,
    )?;
    let terminal_names: Vec<HashMap<_, _>> = model
        .masters
        .iter()
        .map(|m| {
            m.pins
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.as_str(), i))
                .collect()
        })
        .collect();
    let mut binding_names = HashSet::new();
    for binding in &bindings {
        let &i = instances
            .get(binding.instance.as_str())
            .ok_or_else(|| Error::Invalid("missing tie instance".into()))?;
        if !binding_names.insert((binding.instance.as_str(), binding.pin.as_str())) {
            return Err(Error::Invalid("duplicate tie report instance".into()));
        }
        let spec = if binding.value {
            &cfg.tie_high
        } else {
            &cfg.tie_low
        };
        if bundle.netlist.instances[i].cell != spec.cell || binding.pin != spec.pin {
            return Err(Error::Invalid("tie report binding mismatch".into()));
        }
        if let Some((rail_pin, power)) = spec.rail() {
            let terminal = *terminal_names[model.instance_masters[i] as usize]
                .get(rail_pin)
                .ok_or_else(|| Error::Invalid("tie rail input absent".into()))?;
            let pin = pin_index.get(PinOwner::Instance {
                instance: i as u32,
                terminal: terminal as u32,
            })?;
            let net = model.pins[pin as usize]
                .net
                .ok_or_else(|| Error::Invalid("tie rail input unconnected".into()))?;
            let want = if power {
                &cfg.power_net
            } else {
                &cfg.ground_net
            };
            if &model.nets[net as usize].name != want {
                return Err(Error::Invalid("tie rail input on the wrong supply".into()));
            }
        }
        let terminal = *terminal_names[model.instance_masters[i] as usize]
            .get(binding.pin.as_str())
            .ok_or_else(|| Error::Invalid("tie output absent".into()))?;
        let pin = pin_index.get(PinOwner::Instance {
            instance: i as u32,
            terminal: terminal as u32,
        })?;
        let net = model.pins[pin as usize]
            .net
            .ok_or_else(|| Error::Invalid("tie output unconnected".into()))?;
        if !model.nets[net as usize].aliases.contains(&binding.net)
            || (bundle.state.is_some() && net_sinks[net as usize] > cfg.max_tie_fanout)
        {
            return Err(Error::Budget("tie net identity/fanout limit".into()));
        }
    }
    Ok(())
}

pub(super) fn clear_fillers(design: &mut Design, bundle: &mut PhysicalBundle) -> Result<()> {
    bundle.routing = None;
    if bundle.generated_fillers.is_empty() && bundle.generated_taps.is_empty() {
        bundle.state = None;
        return Ok(());
    }
    let names: HashSet<_> = bundle
        .generated_fillers
        .iter()
        .chain(bundle.generated_taps.iter())
        .map(String::as_str)
        .collect();
    design.cells.retain(|c| !names.contains(c.name.as_str()));
    bundle
        .netlist
        .instances
        .retain(|c| !names.contains(c.name.as_str()));
    bundle.generated_fillers.clear();
    bundle.generated_taps.clear();
    bundle.state = None;
    relink(bundle)?;
    Ok(())
}
pub(super) fn relink(bundle: &mut PhysicalBundle) -> Result<()> {
    let connection_limits =
        crate::pdk::connection_limits_for_cells(bundle.netlist.instances.len())?;
    // All consumers use the rebuilt tables. Release obsolete connectivity
    // before allocating its replacement; failed edits never publish metadata.
    bundle.connectivity.instance_masters = Vec::new();
    bundle.connectivity.ports = Vec::new();
    let classes = std::mem::take(&mut bundle.connectivity.nets)
        .into_iter()
        .filter_map(|n| n.class.map(|class| (n.name, class)))
        .collect();
    bundle.connectivity.pins = Vec::new();
    let lookup: HashMap<_, _> = bundle
        .connectivity
        .masters
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name.as_str(), i as u32))
        .collect();
    let im = bundle
        .netlist
        .instances
        .iter()
        .map(|c| {
            lookup
                .get(c.cell.as_str())
                .copied()
                .ok_or_else(|| Error::Invalid("missing prepared master".into()))
        })
        .collect::<Result<Vec<_>>>()?;
    let (mut ports, mut nets, mut pins) = crate::pdk::link(
        &bundle.netlist,
        &bundle.connectivity.masters,
        &im,
        &connection_limits,
    )?;
    if let Some(cfg) = &bundle.config {
        attach_supplies(
            &bundle.connectivity.masters,
            &im,
            &mut ports,
            &mut nets,
            &mut pins,
            cfg,
            &connection_limits,
        )?;
    }
    crate::pdk::apply_classes(&mut nets, classes)?;
    bundle.connectivity.instance_masters = im;
    bundle.connectivity.ports = ports;
    bundle.connectivity.nets = nets;
    bundle.connectivity.pins = pins;
    validate_ties(bundle)
}

/// Only the row geometry and fixed macro placements are inputs. Do not
/// derive the power network from tentative cell positions or filler choices.
pub(super) fn plan_supply(
    design: &Design,
    bundle: &PhysicalBundle,
    work: usize,
) -> Result<SupplyGrid> {
    let rows = rustroad_core::fixed::row_segments(design, work)?;
    crate::segmented_supply::build(design, bundle, &rows)
}

pub(super) fn prepare_with_device(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    mut placed: Vec<Placed>,
    limits: &Limits,
    device: rusteda_compute::device::DeviceChoice,
    supply: SupplyGrid,
) -> Result<(Vec<Placed>, usize)> {
    let cfg = bundle
        .config
        .clone()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    validate_tap_master(bundle)?;
    let mut tap_work = 0usize;
    let row_segments = rustroad_core::fixed::row_segments(design, limits.max_expansions)?;
    let gap = i64::from(cfg.cell_spacing_sites)
        .checked_mul(design.site.width)
        .ok_or_else(|| Error::Budget("cell spacing overflow".into()))?;
    if design.rows.is_empty() || row_segments.is_empty() {
        return Err(Error::Invalid("placement has no available rows".into()));
    }
    let mut io_pass = None;
    if cfg.placer.as_ref().is_some_and(|p| p.optimize_io)
        && cfg.io_plan.is_none()
        && bundle.placement_seed.is_none()
        && let Some(initial_plan) = initial_io_plan(design, bundle)?
    {
        // Keep single-sink input cones attached to provisional boundary
        // anchors. Only the inferred I/O plan survives this pass.
        let mut provisional = placed.clone();
        let physical = bundle.config.as_mut().expect("checked above");
        physical.io_plan = Some(initial_plan);
        if let Some(e) = physical
            .placer
            .as_mut()
            .and_then(|p| p.electrostatic.as_mut())
            && e.overflow_target_milli.is_some()
        {
            e.overflow_target_milli = Some(200);
        }
        let first = analytic_with_device(
            design,
            bundle,
            &mut provisional,
            gap,
            limits,
            device,
            &supply,
        )?;
        let pins = reoptimize_io_plan_from_placed(design, bundle, &provisional)?;
        let physical = bundle.config.as_mut().expect("checked above");
        physical.placer = cfg.placer.clone();
        if let Some(plan) = pins {
            physical.io_plan = Some(plan);
        }
        io_pass = Some(Box::new(first));
    }
    bundle.placement = if cfg.placer.is_some() {
        let mut report =
            analytic_with_device(design, bundle, &mut placed, gap, limits, device, &supply)?;
        if let Some(first) = io_pass {
            report.work = report
                .work
                .checked_add(first.work)
                .ok_or_else(|| Error::Budget("two-pass placement work".into()))?;
            report.io_pass = Some(first);
        }
        Some(report)
    } else {
        None
    };
    let tie_work = distribute_ties(design, bundle, &mut placed, limits, &supply, gap)?;
    if let Some(tap) = &cfg.tap {
        let m = bundle
            .connectivity
            .masters
            .iter()
            .find(|m| m.name == tap.cell)
            .unwrap();
        let width = m.size[0];
        let remaining = cfg
            .max_added_cells
            .saturating_sub(bundle.port_buffers.len())
            .saturating_sub(bundle.input_buffers.as_ref().map_or(0, |r| r.buffers.len()))
            .saturating_sub(bundle.ties.as_ref().map_or(0, |t| t.new_cells))
            .saturating_sub(bundle.clock_tree.as_ref().map_or(0, |t| t.buffers.len()))
            .min(limits.max_cells.saturating_sub(design.cells.len()));
        let plan = rustroad_core::tap::place_with_pattern(
            design,
            width,
            tap.max_gap,
            gap,
            tap.pattern.as_ref(),
            &rustroad_core::tap::TapLimits {
                max_taps: remaining,
                max_work: limits.max_expansions,
            },
        )?;
        tap_work = plan.report.work_units;
        if cfg.placer.is_none() {
            for (p, xy) in placed.iter_mut().zip(plan.cells) {
                p.x = xy[0];
                p.y = xy[1];
            }
        }
        let mut used: HashSet<_> = design.cells.iter().map(|c| c.name.clone()).collect();
        let mut next = 0usize;
        for slot in plan.report.sites {
            let name = loop {
                if next > limits.max_cells.saturating_add(used.len()) {
                    return Err(Error::Budget("tap name search exceeded".into()));
                }
                let n = format!("rr_tap_{next}");
                next += 1;
                if used.insert(n.clone()) {
                    break n;
                }
            };
            design.cells.push(Cell {
                fixed: None,
                name: name.clone(),
                master: tap.cell.clone(),
                width,
                height: design.site.height,
            });
            bundle.netlist.instances.push(verilog::Instance {
                name: name.clone(),
                cell: tap.cell.clone(),
                connections: Vec::new(),
            });
            bundle.generated_taps.push(name);
            placed.push(Placed {
                id: 0,
                x: slot.x,
                y: slot.y,
                width,
                height: design.site.height,
            });
        }
    }
    finish_placement(
        design,
        bundle,
        placed,
        limits,
        &row_segments,
        tap_work.saturating_add(tie_work),
        supply,
    )
}

/// Fill and rebuild physical tables from legal logic and tap positions.
pub(super) fn finish_placement(
    design: &mut Design,
    bundle: &mut PhysicalBundle,
    mut placed: Vec<Placed>,
    limits: &Limits,
    row_segments: &[rustroad_core::Row],
    tap_work: usize,
    supply: SupplyGrid,
) -> Result<(Vec<Placed>, usize)> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let by_name: HashMap<_, _> = bundle
        .connectivity
        .masters
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name.clone(), i))
        .collect();
    let mut fillers = Vec::new();
    for name in &cfg.filler_cells {
        let m = &bundle.connectivity.masters[*by_name
            .get(name)
            .ok_or_else(|| Error::Invalid("filler master absent".into()))?];
        if m.pins.iter().any(|p| !p.use_.is_supply()) {
            return Err(Error::Invalid("filler has logical signal pins".into()));
        }
        fillers.push((m.size[0], m.name.clone()));
    }
    fillers.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    if fillers.last().map(|f| f.0) != Some(design.site.width) {
        return Err(Error::Invalid("filler list needs a one-site cell".into()));
    }
    let mut occupied = HashMap::<i64, Vec<(i64, i64)>>::new();
    for (cell, spec) in placed.iter().zip(&design.cells) {
        if spec.fixed.is_some() {
            continue;
        }
        occupied.entry(cell.y).or_default().push((
            cell.x,
            cell.x
                .checked_add(cell.width)
                .ok_or_else(|| Error::Invalid("cell extent overflow".into()))?,
        ));
    }
    let mut names: HashSet<String> = design.cells.iter().map(|c| c.name.clone()).collect();
    let mut new_positions = Vec::new();
    let mut sequence = 0usize;
    for intervals in occupied.values_mut() {
        intervals.sort_unstable();
    }
    for row in row_segments {
        let all = occupied.get(&row.y).map(Vec::as_slice).unwrap_or(&[]);
        let first = all.partition_point(|p| p.1 <= row.x_start);
        let last = all.partition_point(|p| p.0 < row.x_end);
        let intervals = &all[first..last];
        let mut cursor = row.x_start;
        for (a, b) in intervals
            .iter()
            .copied()
            .chain(std::iter::once((row.x_end, row.x_end)))
        {
            while cursor < a {
                let remaining = i128::from(a) - i128::from(cursor);
                let (width, master) = fillers
                    .iter()
                    .find(|f| i128::from(f.0) <= remaining)
                    .ok_or_else(|| Error::Invalid("unfillable row gap".into()))?;
                if design.cells.len() >= limits.max_cells
                    || bundle.generated_fillers.len()
                        + bundle.port_buffers.len()
                        + bundle.input_buffers.as_ref().map_or(0, |r| r.buffers.len())
                        + bundle.generated_taps.len()
                        + bundle.clock_tree.as_ref().map_or(0, |t| t.buffers.len())
                        + bundle.ties.as_ref().map_or(0, |t| t.new_cells)
                        >= cfg.max_added_cells
                {
                    return Err(Error::Budget("tie/filler instance limit".into()));
                }
                let name = loop {
                    if sequence > limits.max_cells.saturating_add(names.len()) {
                        return Err(Error::Budget("filler name search".into()));
                    }
                    let n = format!("rr_fill_{sequence}");
                    sequence += 1;
                    if names.insert(n.clone()) {
                        break n;
                    }
                };
                design.cells.push(Cell {
                    fixed: None,
                    name: name.clone(),
                    master: master.clone(),
                    width: *width,
                    height: design.site.height,
                });
                bundle.netlist.instances.push(verilog::Instance {
                    name: name.clone(),
                    cell: master.clone(),
                    connections: Vec::new(),
                });
                bundle.generated_fillers.push(name);
                new_positions.push((cursor, row.y));
                cursor = cursor
                    .checked_add(*width)
                    .ok_or_else(|| Error::Invalid("filler coordinate overflow".into()))?;
            }
            if cursor > a {
                return Err(Error::Invalid("overlap before filling".into()));
            }
            cursor = b;
        }
    }
    let original_len = placed.len();
    let ids = rustroad_core::snapshot_records(design, limits)?;
    for (i, p) in placed.iter_mut().enumerate() {
        p.id = ids[i].id;
    }
    for (i, (x, y)) in new_positions.into_iter().enumerate() {
        let mut p = ids[original_len + i];
        p.x = x;
        p.y = y;
        placed.push(p);
    }
    relink(bundle)?;
    bundle
        .connectivity
        .validate(design, &crate::pdk::connection_limits(design)?)?;
    let state = layout(design, bundle, &placed, supply)?;
    let expansions = bundle
        .generated_fillers
        .len()
        .checked_add(design.rows.len())
        .and_then(|v| v.checked_add(tap_work))
        .ok_or_else(|| Error::Budget("physical work overflow".into()))?;
    bundle.state = Some(state);
    validate_ties(bundle)?;
    bundle.diagnostics.retain(|d| {
        !matches!(
            d.code.as_str(),
            "POWER_GRID_UNCHECKED"
                | "IO_PLACEMENT_UNCHECKED"
                | "POWER_GRID_PENDING"
                | "IO_PLACEMENT_PENDING"
                | "PHYSICAL_SIGNOFF_UNCHECKED"
        )
    });
    bundle.diagnostics.push(crate::pdk::Diagnostic{code:"PHYSICAL_SIGNOFF_UNCHECKED".into(),source:"physical_preparation".into(),occurrences:1,message:"In-core supply rails, straps, vias and I/O geometry are generated and locally checked; well/tap continuity, DRC, IR/EM and extracted timing are not verified by this pass".into()});
    Ok((placed, expansions))
}

fn layer<'a>(technology: &'a Technology, name: &str) -> Result<&'a lef::LefLayer> {
    let layer = technology
        .layers
        .iter()
        .find(|l| l.name == name)
        .ok_or_else(|| Error::Invalid(format!("unknown layer {name}")))?;
    if layer.kind.as_deref() != Some("ROUTING") {
        return Err(Error::Invalid(
            "physical placement layer must be ROUTING".into(),
        ));
    }
    Ok(layer)
}
pub(super) fn layout(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &[Placed],
    supply: SupplyGrid,
) -> Result<PhysicalState> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    validate_tap_master(bundle)?;
    rustroad_core::validate_placement(
        design,
        placed,
        &Limits {
            max_cells: design.cells.len().max(250_000),
            // Validate the cell-by-macro product within the same ceiling as
            // the row-segment checks below, including physical-only cells.
            max_expansions: 64_000_000,
            ..Limits::default()
        },
    )?;
    let mut intervals: Vec<_> = placed
        .iter()
        .zip(&design.cells)
        .filter(|(_, c)| c.fixed.is_none())
        .map(|(p, _)| (p.y, p.x, p.x.checked_add(p.width).unwrap()))
        .collect();
    intervals.sort_unstable();
    let mut cursor = 0usize;
    let row_segments = rustroad_core::fixed::row_segments(design, 64_000_000)?;
    for row in &row_segments {
        let mut x = row.x_start;
        while cursor < intervals.len()
            && intervals[cursor].0 == row.y
            && intervals[cursor].1 < row.x_end
        {
            if intervals[cursor].1 != x {
                return Err(Error::Invalid("power row has a placement gap".into()));
            }
            x = intervals[cursor].2;
            cursor += 1;
        }
        if x != row.x_end {
            return Err(Error::Invalid("power row is not filled end to end".into()));
        }
    }
    let cells = placed
        .iter()
        .enumerate()
        .filter(|(i, _)| design.cells[*i].fixed.is_none())
        .map(|(i, p)| {
            Ok(PowerCell {
                instance: i as u32,
                master: bundle.connectivity.instance_masters[i],
                x: p.x,
                y: p.y,
                orientation: rustroad_core::placed_orientation_for(design, &design.cells[i], p)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    for cell in &cells {
        if cell.orientation == rustroad_core::Orientation::FS
            && !bundle.connectivity.masters[cell.master as usize]
                .symmetry
                .iter()
                .any(|s| s == "X")
        {
            return Err(Error::Invalid(
                "FS placement requires LEF SYMMETRY X".into(),
            ));
        }
    }
    let rows = row_segments
        .iter()
        .map(|r| PowerRow {
            x_start: r.x_start,
            x_end: r.x_end,
            y: r.y,
            height: design.site.height,
            orientation: r.orientation,
        })
        .collect::<Vec<_>>();
    let rails = validate_rail_continuity(
        &bundle.connectivity.masters,
        &cells,
        &rows,
        &RailConfig {
            power_pin: cfg.power_pin.clone(),
            ground_pin: cfg.ground_pin.clone(),
            rail_layer: cfg.rail_layer.clone(),
        },
        &RailLimits {
            max_cells: design.cells.len().max(250_000),
            max_rows: design.rows.len().max(100_000),
            max_intervals: design.cells.len().saturating_mul(8).max(1_000_000),
            max_work: design.cells.len().saturating_mul(128).max(64_000_000),
            ..RailLimits::default()
        },
    )
    .map_err(|e| Error::Invalid(e.to_string()))?;
    if rails.status != "pass" {
        return Err(Error::Invalid(format!(
            "primary rail continuity failed: {:?}",
            rails.diagnostics
        )));
    }
    let io_pins = io_pins(design, bundle)?;
    // A row edge shared by two mirrored rows is a single conductor. Every
    // validated LEF interval must overlap its preplanned rail.
    let mut tracks = std::collections::BTreeMap::new();
    for wire in supply.wires.iter().filter(|w| w.layer == cfg.rail_layer) {
        let r =
            rustroad_core::supply::wire_bounds(wire).map_err(|e| Error::Invalid(e.to_string()))?;
        tracks.insert((wire.polarity, wire.start[1], r.lx), r);
    }
    for span in &rails.row_rails {
        let row = &row_segments[span.row as usize];
        let y = match span.edge {
            rustroad_core::power::RailEdge::Bottom => row.y,
            rustroad_core::power::RailEdge::Top => row.y + design.site.height,
        };
        if !tracks
            .range((span.polarity, y, i64::MIN)..=(span.polarity, y, span.x_start))
            .next_back()
            .is_some_and(|(_, r)| r.ux >= span.x_end && r.ly < span.y_max && span.y_min < r.uy)
        {
            return Err(Error::Invalid(
                "placed supply pin misses planned rail".into(),
            ));
        }
    }
    let tap_report = if let Some(tap) = &cfg.tap {
        let m = bundle
            .connectivity
            .masters
            .iter()
            .find(|m| m.name == tap.cell)
            .unwrap();
        let report = rustroad_core::tap::reserve_with_pattern(
            design,
            m.size[0],
            tap.max_gap,
            tap.pattern.as_ref(),
            &tap_limits(design, cfg),
        )?;
        let indices: HashMap<_, _> = design
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), i))
            .collect();
        let mut actual = Vec::with_capacity(bundle.generated_taps.len());
        for name in &bundle.generated_taps {
            let i = *indices
                .get(name.as_str())
                .ok_or_else(|| Error::Invalid("tap instance missing".into()))?;
            if design.cells[i].master != tap.cell {
                return Err(Error::Invalid("tap master mismatch".into()));
            }
            actual.push((placed[i].y, placed[i].x));
        }
        actual.sort_unstable();
        let mut expected: Vec<_> = report.sites.iter().map(|s| (s.y, s.x)).collect();
        expected.sort_unstable();
        if actual != expected {
            return Err(Error::Invalid(
                "tap placement/coverage differs from reserved policy".into(),
            ));
        }
        Some(report)
    } else {
        None
    };
    Ok(PhysicalState {
        io_pins,
        rails,
        supply,
        fillers_added: bundle.generated_fillers.len(),
        tap: tap_report,
    })
}

fn io_constraints_and_names(
    design: &Design,
    bundle: &PhysicalBundle,
) -> Result<(IoConstraints, Vec<String>)> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let grid = bundle.technology.manufacturing_grid.ok_or_else(|| {
        Error::Invalid("manufacturing grid required for physical preparation".into())
    })?;
    let io_layer = layer(&bundle.technology, &cfg.io_layer)?;
    // Smallest grid-aligned square side whose area meets the LEF AREA rule.
    let area_side = match (cfg.io_min_area, io_layer.min_area) {
        (true, Some(area)) => {
            let area =
                u128::try_from(area).map_err(|_| Error::Invalid("I/O layer area rule".into()))?;
            let mut side = area.isqrt();
            if side * side < area {
                side += 1;
            }
            let g = u128::try_from(grid).map_err(|_| Error::Invalid("grid".into()))?;
            i64::try_from(side.div_ceil(g) * g)
                .map_err(|_| Error::Invalid("I/O area side overflow".into()))?
        }
        (true, None) => {
            return Err(Error::Invalid(
                "io_min_area requires a LEF AREA rule on the I/O layer".into(),
            ));
        }
        _ => 0,
    };
    let io_constraints = IoConstraints {
        die: design.die_area,
        core: design.core_area,
        grid,
        layer: cfg.io_layer.clone(),
        min_width: cfg
            .io_width
            .or(io_layer.width)
            .ok_or_else(|| Error::Invalid("I/O minimum width missing".into()))?
            .max(io_layer.width.unwrap_or(0))
            .max(area_side),
        min_spacing: cfg
            .io_spacing
            .or(io_layer.spacing)
            .ok_or_else(|| Error::Invalid("I/O minimum spacing missing".into()))?
            .max(io_layer.spacing.unwrap_or(0)),
    };
    let names = bundle
        .connectivity
        .ports
        .iter()
        .filter(|p| !p.use_.is_supply())
        .flat_map(|p| p.bits.iter().cloned())
        .collect::<Vec<_>>();
    Ok((io_constraints, names))
}

/// Signal I/O pin geometry (round-robin, or the explicit `io_plan`).
pub(crate) fn io_pins(design: &Design, bundle: &PhysicalBundle) -> Result<Vec<IoPin>> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let (io_constraints, names) = io_constraints_and_names(design, bundle)?;
    match &cfg.io_plan {
        Some(plan) => {
            rustroad_core::io::place_planned_io(&names, plan, &io_constraints, &IoLimits::default())
        }
        None => place_boundary_io(&names, &io_constraints, &IoLimits::default()),
    }
    .map_err(|e| Error::Invalid(e.to_string()))
}

/// Keep contiguous bus bits together for provisional boundary anchors.
fn initial_io_plan(
    design: &Design,
    bundle: &PhysicalBundle,
) -> Result<Option<rustroad_core::io::IoPlan>> {
    let (constraints, names) = io_constraints_and_names(design, bundle)?;
    if names.is_empty() {
        return Ok(None);
    }
    let cfg = bundle.config.as_ref().unwrap();
    let io_layer = layer(&bundle.technology, &cfg.io_layer)?;
    let (x_track, y_track) = {
        let o = io_layer.offset.unwrap_or([0, 0]);
        let xt = io_layer
            .pitch
            .map(|p| p[0])
            .filter(|&p| p > 0 && p % constraints.grid == 0 && o[0] % constraints.grid == 0)
            .map(|p| [p, o[0]]);
        let yt = io_layer
            .pitch
            .map(|p| p[1])
            .filter(|&p| p > 0 && p % constraints.grid == 0 && o[1] % constraints.grid == 0)
            .map(|p| [p, o[1]]);
        let probe = rustroad_core::io::IoPlan {
            west: Vec::new(),
            east: Vec::new(),
            south: Vec::new(),
            north: Vec::new(),
            x_track: xt,
            y_track: yt,
            targets: Default::default(),
        };
        let cap: usize =
            rustroad_core::io::planned_capacity(&constraints, &probe, &IoLimits::default())
                .map_or(0, |c| c.iter().sum());
        if cap >= names.len() {
            (xt, yt)
        } else {
            (None, None)
        }
    };
    let probe = rustroad_core::io::IoPlan {
        west: Vec::new(),
        east: Vec::new(),
        south: Vec::new(),
        north: Vec::new(),
        x_track,
        y_track,
        targets: Default::default(),
    };
    let caps = rustroad_core::io::planned_capacity(&constraints, &probe, &IoLimits::default())
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let total_cap: usize = caps.iter().sum();
    if total_cap < names.len() {
        return Ok(None);
    }

    // Keep bus bits contiguous. A positive fractional quota must leave a
    // usable slot, otherwise rounding can force every port onto the last side.
    let mut init_sides: [Vec<String>; 4] = Default::default();
    let target_per_side: [usize; 4] = std::array::from_fn(|s| {
        let share = (names.len() as u128 * caps[s] as u128 / total_cap as u128) as usize;
        share.max(usize::from(caps[s] > 0))
    });
    let mut cur_side = 0usize;
    for name in &names {
        while cur_side < 3
            && (init_sides[cur_side].len() >= caps[cur_side]
                || (init_sides[cur_side].len() >= target_per_side[cur_side]
                    && init_sides[cur_side + 1..]
                        .iter()
                        .enumerate()
                        .any(|(k, v)| v.len() < caps[cur_side + 1 + k])))
        {
            cur_side += 1;
        }
        if init_sides[cur_side].len() >= caps[cur_side] {
            cur_side = (0..4)
                .find(|&s| init_sides[s].len() < caps[s])
                .ok_or_else(|| Error::Invalid("I/O capacity exhausted".into()))?;
        }
        init_sides[cur_side].push(name.clone());
    }
    let [west, east, south, north] = init_sides;
    let init_plan = rustroad_core::io::IoPlan {
        west,
        east,
        south,
        north,
        x_track,
        y_track,
        targets: Default::default(),
    };
    Ok(Some(init_plan))
}

/// Assign I/O pins once from the first legalized pass.
fn reoptimize_io_plan_from_placed(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &[Placed],
) -> Result<Option<rustroad_core::io::IoPlan>> {
    let (constraints, names) = io_constraints_and_names(design, bundle)?;
    if names.is_empty() {
        return Ok(None);
    }
    // Reuse the track policy selected for the provisional plan. The die,
    // layer and port set are unchanged between passes.
    let probe = bundle
        .config
        .as_ref()
        .and_then(|cfg| cfg.io_plan.as_ref())
        .ok_or_else(|| Error::Invalid("provisional I/O plan absent".into()))?;
    let (x_track, y_track) = (probe.x_track, probe.y_track);
    let caps = rustroad_core::io::planned_capacity(&constraints, probe, &IoLimits::default())
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let total_cap: usize = caps.iter().sum();
    if total_cap < names.len() {
        return Ok(None);
    }
    let model = &bundle.connectivity;
    let bit_index: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut io_net_bits: Vec<Vec<usize>> = vec![Vec::new(); model.nets.len()];
    let mut io_net_totals = vec![[0i128; 3]; model.nets.len()];
    for pin in &model.pins {
        let Some(n) = pin.net else { continue };
        let ni = n as usize;
        if model.nets[ni].use_.is_supply() {
            continue;
        }
        match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let m = &model.masters[model.instance_masters[instance as usize] as usize];
                if m.pins[terminal as usize].use_.is_supply() {
                    continue;
                }
                if (instance as usize) < placed.len() {
                    let p = &placed[instance as usize];
                    let at = fixed_pin_centre(
                        design,
                        &design.cells[instance as usize],
                        p,
                        &m.pins[terminal as usize],
                    )?;
                    io_net_totals[ni][0] += i128::from(at[0]);
                    io_net_totals[ni][1] += i128::from(at[1]);
                    io_net_totals[ni][2] += 1;
                }
            }
            PinOwner::Port { port, bit } => {
                let name = &model.ports[port as usize].bits[bit as usize];
                if let Some(&b) = bit_index.get(name.as_str()) {
                    io_net_bits[ni].push(b);
                }
            }
        }
    }
    let mut sum = vec![[0i128; 2]; names.len()];
    let mut count = vec![0i128; names.len()];
    for (bits, [x, y, n]) in io_net_bits.iter().zip(io_net_totals) {
        for &b in bits {
            sum[b][0] += x;
            sum[b][1] += y;
            count[b] += n;
        }
    }
    let core = design.core_area;
    let middle = [(core.lx + core.ux) / 2, (core.ly + core.uy) / 2];
    let centroid: Vec<[i64; 2]> = (0..names.len())
        .map(|b| {
            if count[b] == 0 {
                middle
            } else {
                [(sum[b][0] / count[b]) as i64, (sum[b][1] / count[b]) as i64]
            }
        })
        .collect();
    let dist = |p: [i64; 2]| -> [i64; 4] {
        [
            p[0] - core.lx,
            core.ux - p[0],
            p[1] - core.ly,
            core.uy - p[1],
        ]
    };
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_key(|&b| {
        let mut v = dist(centroid[b]);
        v.sort_unstable();
        (std::cmp::Reverse(v[1] - v[0]), b)
    });
    let balanced_cap: [usize; 4] = std::array::from_fn(|s| {
        let share = ((names.len() as u128 * caps[s] as u128) / (total_cap as u128).max(1)) as usize;
        (share + share / 5 + 4).min(caps[s])
    });
    let mut sides: [Vec<usize>; 4] = Default::default();
    for b in order {
        let dv = dist(centroid[b]);
        let mut ranked = [0usize, 1, 2, 3];
        ranked.sort_by_key(|&s| (dv[s], s));
        let Some(s) = ranked
            .into_iter()
            .find(|&s| sides[s].len() < balanced_cap[s])
            .or_else(|| ranked.into_iter().find(|&s| sides[s].len() < caps[s]))
        else {
            return Ok(None);
        };
        sides[s].push(b);
    }
    let mut targets = std::collections::BTreeMap::new();
    let mut lists: [Vec<String>; 4] = Default::default();
    for (s, list) in sides.iter_mut().enumerate() {
        let axis = usize::from(s < 2);
        list.sort_by_key(|&b| (centroid[b][axis], b));
        for &b in list.iter() {
            targets.insert(names[b].clone(), centroid[b][axis]);
            lists[s].push(names[b].clone());
        }
    }
    let [west, east, south, north] = lists;
    let plan = rustroad_core::io::IoPlan {
        west,
        east,
        south,
        north,
        x_track,
        y_track,
        targets,
    };
    if rustroad_core::io::place_planned_io(&names, &plan, &constraints, &IoLimits::default())
        .is_ok()
    {
        Ok(Some(plan))
    } else {
        Ok(None)
    }
}

fn tap_limits(design: &Design, cfg: &PhysicalConfig) -> rustroad_core::tap::TapLimits {
    rustroad_core::tap::TapLimits {
        max_taps: cfg.max_added_cells,
        max_work: design
            .cells
            .len()
            .saturating_mul(4)
            .saturating_add(cfg.max_added_cells.saturating_mul(2))
            .saturating_add(design.rows.len())
            .max(1_000_000),
    }
}

/// Free row intervals between reserved taps (whole rows without taps), less
/// the configured placement blockages.
pub(crate) fn free_intervals(
    design: &Design,
    bundle: &PhysicalBundle,
) -> Result<Vec<rustroad_core::place::Interval>> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let mut out = tap_free_intervals(design, bundle, cfg)?;
    if let Some(state) = &bundle.state {
        out = exclude_supply(design, bundle, &state.supply, out)?;
    }
    block_intervals(
        out,
        &cfg.placement_blockages,
        design.site.width,
        design.site.height,
    )
}

fn free_intervals_diagnostic(
    design: &Design,
    bundle: &PhysicalBundle,
    admission: &mut DiagnosticPreparation,
) -> Result<Vec<rustroad_core::place::Interval>> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let out = tap_free_intervals_observed(design, bundle, cfg, Some(&mut *admission))?;
    block_intervals_observed(
        out,
        &cfg.placement_blockages,
        design.site.width,
        design.site.height,
        Some(admission),
    )
}

/// Remove every blockage from the intervals of the rows it overlaps, cutting
/// outwards to whole sites from each interval's start (taps and rows are on
/// the site grid). Work is intervals x blockages, both bounded upstream.
fn block_intervals(
    intervals: Vec<rustroad_core::place::Interval>,
    blockages: &[rustroad_core::Rect],
    site: i64,
    row_height: i64,
) -> Result<Vec<rustroad_core::place::Interval>> {
    block_intervals_observed(intervals, blockages, site, row_height, None)
}

fn block_intervals_observed(
    intervals: Vec<rustroad_core::place::Interval>,
    blockages: &[rustroad_core::Rect],
    site: i64,
    row_height: i64,
    mut diagnostic: Option<&mut DiagnosticPreparation>,
) -> Result<Vec<rustroad_core::place::Interval>> {
    let bound = if diagnostic.is_some() {
        let bound = intervals
            .len()
            .checked_mul(
                blockages
                    .len()
                    .checked_add(1)
                    .ok_or_else(|| Error::Budget("diagnostic blockage count".into()))?,
            )
            .filter(|n| *n <= 250_000)
            .ok_or_else(|| Error::Budget("diagnostic split-interval admission".into()))?;
        Some(bound)
    } else {
        None
    };
    if blockages.is_empty() {
        return Ok(intervals);
    }
    if site <= 0 {
        return Err(Error::Invalid("nonpositive placement site".into()));
    }
    let mut out = if let Some(bound) = bound {
        let mut out = Vec::new();
        out.try_reserve_exact(bound)
            .map_err(|_| Error::Budget("diagnostic intervals allocation".into()))?;
        if out.capacity() > bound {
            return Err(Error::Budget("diagnostic interval capacity".into()));
        }
        out
    } else {
        Vec::with_capacity(intervals.len())
    };
    for v in intervals {
        if let Some(admission) = diagnostic.as_deref_mut() {
            admission.charge(blockages.len() as u64 + 1)?;
        }
        let mut cuts: Vec<(i64, i64)> = blockages
            .iter()
            .filter(|b| v.y < b.uy && b.ly < v.y + row_height && v.lx < b.ux && b.lx < v.ux)
            .map(|b| {
                let lo = v.lx + (b.lx - v.lx).max(0) / site * site;
                let hi = v.lx + ((b.ux - v.lx) + site - 1) / site * site;
                (lo, hi.min(v.ux))
            })
            .collect();
        cuts.sort_unstable();
        let mut x = v.lx;
        for (lo, hi) in cuts {
            if x < lo {
                out.push(rustroad_core::place::Interval { lx: x, ux: lo, ..v });
            }
            x = x.max(hi);
        }
        if x < v.ux {
            out.push(rustroad_core::place::Interval { lx: x, ..v });
        }
    }
    if out.is_empty() {
        return Err(Error::Design(rustroad_core::Error::Capacity(
            "placement blockages leave no free row interval".into(),
        )));
    }
    Ok(out)
}

fn tap_free_intervals(
    design: &Design,
    bundle: &PhysicalBundle,
    cfg: &PhysicalConfig,
) -> Result<Vec<rustroad_core::place::Interval>> {
    tap_free_intervals_observed(design, bundle, cfg, None)
}

fn tap_free_intervals_observed(
    design: &Design,
    bundle: &PhysicalBundle,
    cfg: &PhysicalConfig,
    mut diagnostic: Option<&mut DiagnosticPreparation>,
) -> Result<Vec<rustroad_core::place::Interval>> {
    let mut out = Vec::new();
    if let Some(tap) = &cfg.tap {
        let m = bundle
            .connectivity
            .masters
            .iter()
            .find(|m| m.name == tap.cell)
            .ok_or_else(|| Error::Invalid("tap master absent".into()))?;
        let report = rustroad_core::tap::reserve_with_pattern(
            design,
            m.size[0],
            tap.max_gap,
            tap.pattern.as_ref(),
            &tap_limits(design, cfg),
        )?;
        if let Some(admission) = diagnostic.as_deref_mut() {
            admission.charge(report.work_units as u64)?;
            if report.sites.len() > 250_000 {
                return Err(Error::Budget("diagnostic tap site count".into()));
            }
            out.try_reserve_exact(report.sites.len())
                .map_err(|_| Error::Budget("diagnostic tap interval allocation".into()))?;
            if out.capacity() > report.sites.len() {
                return Err(Error::Budget("diagnostic tap interval capacity".into()));
            }
        }
        for pair in report.sites.windows(2) {
            if let Some(admission) = diagnostic.as_deref_mut() {
                admission.charge(1)?;
            }
            if pair[0].row == pair[1].row {
                let x = pair[0].x + pair[0].width;
                if x < pair[1].x {
                    out.push(rustroad_core::place::Interval {
                        y: pair[0].y,
                        lx: x,
                        ux: pair[1].x,
                    });
                }
            }
        }
    } else {
        if let Some(admission) = diagnostic.as_deref_mut() {
            let fixed = design
                .cells
                .iter()
                .filter(|cell| cell.fixed.is_some())
                .count();
            admission.charge(
                (design.rows.len() as u64)
                    .checked_mul(fixed as u64)
                    .ok_or_else(|| Error::Budget("diagnostic row subtraction work".into()))?,
            )?;
            let bound = design
                .rows
                .len()
                .checked_mul(fixed + 1)
                .filter(|n| *n <= 250_000)
                .ok_or_else(|| Error::Budget("diagnostic row intervals admission".into()))?;
            out.try_reserve_exact(bound)
                .map_err(|_| Error::Budget("diagnostic row interval allocation".into()))?;
            if out.capacity() > bound {
                return Err(Error::Budget("diagnostic row interval capacity".into()));
            }
        }
        for r in rustroad_core::fixed::row_segments(design, 64_000_000)? {
            if let Some(admission) = diagnostic.as_deref_mut() {
                admission.charge(1)?;
                if out.len() >= 250_000 {
                    return Err(Error::Budget("diagnostic row interval count".into()));
                }
            }
            out.push(rustroad_core::place::Interval {
                y: r.y,
                lx: r.x_start,
                ux: r.x_end,
            });
        }
    }
    out.sort_unstable_by_key(|v| (v.y, v.lx));
    Ok(out)
}

/// Unoriented union of all LEF access shapes of one master terminal.
pub(crate) fn pin_bounds(pin: &rustroad_core::connectivity::MasterPin) -> Option<[i64; 4]> {
    let mut bounds: Option<[i64; 4]> = None;
    for geometry in pin.ports.iter().flatten() {
        let r = match geometry {
            rustroad_core::connectivity::Geometry::Rect { rect, .. } => *rect,
            rustroad_core::connectivity::Geometry::Polygon { points, .. } => {
                let xs = points.iter().map(|p| p[0]);
                let ys = points.iter().map(|p| p[1]);
                match (xs.clone().min(), ys.clone().min(), xs.max(), ys.max()) {
                    (Some(lx), Some(ly), Some(ux), Some(uy)) => [lx, ly, ux, uy],
                    _ => continue,
                }
            }
        };
        bounds = Some(match bounds {
            None => r,
            Some(b) => [
                b[0].min(r[0]),
                b[1].min(r[1]),
                b[2].max(r[2]),
                b[3].max(r[3]),
            ],
        });
    }
    bounds
}

fn master_pin_offset(p: &Placed, pin: &rustroad_core::connectivity::MasterPin) -> [i64; 2] {
    pin_bounds(pin).map_or([0, 0], |[lx, ly, ux, uy]| {
        [
            lx.midpoint(ux) - p.width / 2,
            ly.midpoint(uy) - p.height / 2,
        ]
    })
}

/// Placement anchor of a fixed instance's pin: the centre of its oriented LEF
/// pin geometry (bounding box over every port shape), or the instance centre
/// for a pin without shapes. A macro's pins sit on its edges, often hundreds
/// of microns from its centre.
fn fixed_pin_centre(
    design: &Design,
    cell: &Cell,
    placed: &Placed,
    pin: &rustroad_core::connectivity::MasterPin,
) -> Result<[i64; 2]> {
    let Some([lx, ly, ux, uy]) = pin_bounds(pin) else {
        return Ok([placed.x + placed.width / 2, placed.y + placed.height / 2]);
    };
    let orientation = rustroad_core::placed_orientation_for(design, cell, placed)?;
    let r = rustroad_core::transform_rect(
        rustroad_core::Rect { lx, ly, ux, uy },
        placed.x,
        placed.y,
        placed.height,
        orientation,
    )?;
    Ok([(r.lx + r.ux) / 2, (r.ly + r.uy) / 2])
}

/// One owned compute problem borrowing the existing immutable physical config.
pub(crate) struct AnalyticProblem<'config> {
    pub(crate) moving: Vec<usize>,
    pub(crate) problem: rustroad_core::place::PlaceProblem,
    pub(crate) limits: rustroad_core::place::PlaceLimits,
    pub(crate) config: &'config rustroad_core::place::PlaceConfig,
    pub(crate) weight_use: Option<WeightUse>,
}
impl std::fmt::Debug for AnalyticProblem<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalyticProblem")
            .field("movables", &self.moving.len())
            .field("nets", &self.problem.nets.len())
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Bounded diagnostic-only preparation; default placement passes no admission.
#[derive(Debug, Default)]
pub(crate) struct DiagnosticPreparation {
    pub(crate) work: u64,
    pub(crate) io_pins: Option<Vec<IoPin>>,
}
impl DiagnosticPreparation {
    fn charge(&mut self, units: u64) -> Result<()> {
        self.work = self
            .work
            .checked_add(units)
            .filter(|n| *n <= 20_000_000_000)
            .ok_or_else(|| Error::Budget("diagnostic preparation work".into()))?;
        Ok(())
    }
}

pub(crate) fn diagnostic_problem<'config>(
    design: &Design,
    bundle: &'config PhysicalBundle,
    placed: &[Placed],
    limits: &Limits,
    admission: &mut DiagnosticPreparation,
) -> Result<AnalyticProblem<'config>> {
    admission.charge(diagnostic_admit(design, bundle)?)?;
    admission.charge(design.rows.len() as u64)?;
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("diagnostic missing physical config".into()))?;
    let gap = i64::from(cfg.cell_spacing_sites)
        .checked_mul(design.site.width)
        .ok_or_else(|| Error::Budget("diagnostic spacing overflow".into()))?;
    analytic_problem(design, bundle, placed, gap, limits, Some(admission))
}

/// Admit the interval upper bound before even the legacy initial row packing.
pub(crate) fn diagnostic_admit(design: &Design, bundle: &PhysicalBundle) -> Result<u64> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("diagnostic missing physical config".into()))?;
    if cfg.max_added_cells > 250_000 || cfg.placement_blockages.len() > 1024 {
        return Err(Error::Budget("diagnostic preparation scope".into()));
    }
    validate_tap_master(bundle)?;
    let fixed = design
        .cells
        .iter()
        .filter(|cell| cell.fixed.is_some())
        .count();
    let pieces = design
        .rows
        .len()
        .checked_mul(
            fixed
                .checked_add(1)
                .ok_or_else(|| Error::Budget("diagnostic fixed count".into()))?,
        )
        .ok_or_else(|| Error::Budget("diagnostic row interval bound".into()))?;
    if pieces > 250_000 {
        return Err(Error::Budget("diagnostic row interval admission".into()));
    }
    let mut pins = 0usize;
    let mut text = 0usize;
    for port in &bundle.connectivity.ports {
        if port.use_.is_supply() {
            continue;
        }
        for name in &port.bits {
            pins = pins
                .checked_add(1)
                .filter(|n| *n <= 4096)
                .ok_or_else(|| Error::Budget("diagnostic effective I/O count".into()))?;
            text = text
                .checked_add(name.len())
                .and_then(|n| n.checked_add(cfg.io_layer.len()))
                .filter(|n| *n <= 1 << 20)
                .ok_or_else(|| Error::Budget("diagnostic effective I/O text".into()))?;
        }
    }
    (design.cells.len() as u64)
        .checked_add(bundle.connectivity.ports.len() as u64)
        .and_then(|n| n.checked_add(pins as u64))
        .ok_or_else(|| Error::Budget("diagnostic input record work".into()))
}

fn analytic_problem<'config>(
    design: &Design,
    bundle: &'config PhysicalBundle,
    placed: &[Placed],
    gap: i64,
    limits: &Limits,
    mut diagnostic: Option<&mut DiagnosticPreparation>,
) -> Result<AnalyticProblem<'config>> {
    let (mut moving, net_order) = canonical::order(design, &bundle.connectivity)?;
    // Tap sites are already reserved in free_intervals. An ECO starts with
    // taps installed, unlike initial placement.
    if !bundle.generated_taps.is_empty() {
        let taps: HashSet<_> = bundle.generated_taps.iter().map(String::as_str).collect();
        moving.retain(|&i| !taps.contains(design.cells[i].name.as_str()));
    }
    let mut variable = vec![None; placed.len()];
    for (j, &i) in moving.iter().enumerate() {
        variable[i] = Some(j as u32);
    }
    let cfg = bundle.config.as_ref().unwrap();
    let pc = cfg.placer.as_ref().unwrap();
    let model = &bundle.connectivity;
    let io = io_pins(design, bundle)?;
    let centre: HashMap<&str, [i64; 2]> = io
        .iter()
        .map(|p| {
            (
                p.name.as_str(),
                [(p.rect.lx + p.rect.ux) / 2, (p.rect.ly + p.rect.uy) / 2],
            )
        })
        .collect();
    let mut nets: Vec<Vec<rustroad_core::place::PinRef>> = vec![Vec::new(); model.nets.len()];
    let mut offsets = vec![Vec::new(); model.nets.len()];
    // Timing-driven weights by net name (aliases too); unlisted nets 1000.
    let mut weights: Vec<u32> = Vec::new();
    let mut weight_use = None;
    if let Some(nw) = &bundle.net_weights {
        nw.validate()?;
        let mut applied = 0usize;
        weights = model
            .nets
            .iter()
            .map(|n| {
                let w = std::iter::once(&n.name)
                    .chain(&n.aliases)
                    .find_map(|name| nw.weights.get(name).copied());
                if w.is_some() {
                    applied += 1;
                }
                w.unwrap_or(1000)
            })
            .collect();
        weight_use = Some(WeightUse {
            applied,
            unmatched: nw.weights.len().saturating_sub(applied),
            max_weight: weights.iter().copied().max().unwrap_or(1000),
            weighted_hpwl_dbu: 0,
        });
    }
    for pin in &model.pins {
        let Some(n) = pin.net else { continue };
        if model.nets[n as usize].use_.is_supply() {
            continue;
        }
        match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let m = &model.masters[model.instance_masters[instance as usize] as usize];
                if m.pins[terminal as usize].use_.is_supply() {
                    continue;
                }
                if (instance as usize) < placed.len() {
                    if let Some(v) = variable[instance as usize] {
                        nets[n as usize].push(rustroad_core::place::PinRef::Cell(v));
                        offsets[n as usize].push(master_pin_offset(
                            &placed[instance as usize],
                            &m.pins[terminal as usize],
                        ));
                    } else {
                        let p = &placed[instance as usize];
                        let at = fixed_pin_centre(
                            design,
                            &design.cells[instance as usize],
                            p,
                            &m.pins[terminal as usize],
                        )?;
                        nets[n as usize].push(rustroad_core::place::PinRef::Fixed(at));
                        offsets[n as usize].push([0, 0]);
                    }
                }
            }
            PinOwner::Port { port, bit } => {
                let name = &model.ports[port as usize].bits[bit as usize];
                if let Some(c) = centre.get(name.as_str()) {
                    nets[n as usize].push(rustroad_core::place::PinRef::Fixed(*c));
                    offsets[n as usize].push([0, 0]);
                }
            }
        }
    }
    let selected: Vec<_> = net_order
        .into_iter()
        .filter(|&k| nets[k].len() >= 2)
        .collect();
    if !weights.is_empty() {
        weights = selected.iter().map(|&k| weights[k]).collect();
    }
    let offsets = selected
        .iter()
        .map(|&k| std::mem::take(&mut offsets[k]))
        .collect();
    let nets = selected
        .iter()
        .map(|&k| std::mem::take(&mut nets[k]))
        .collect();
    let problem = rustroad_core::place::PlaceProblem {
        geometry: rustroad_core::place::PinGeometry {
            offsets,
            rows: design.rows.iter().map(|r| (r.y, r.orientation)).collect(),
        },
        weights,
        widths: moving.iter().map(|&i| placed[i].width).collect(),
        row_height: design.site.height,
        site: design.site.width,
        gap,
        nets,
        intervals: match diagnostic.as_deref_mut() {
            Some(admission) => free_intervals_diagnostic(design, bundle, admission)?,
            None => free_intervals(design, bundle)?,
        },
    };
    let place_limits = rustroad_core::place::PlaceLimits {
        max_cells: limits.max_cells,
        max_pins: model
            .pins
            .len()
            .max(rustroad_core::place::PlaceLimits::default().max_pins),
        max_work: (design.cells.len() as u64)
            .saturating_mul(50_000)
            .max(20_000_000_000),
    };
    if let Some(admission) = diagnostic {
        // Retain the already computed exact I/O rectangles only for diagnostics.
        // The ordinary None path neither clones nor retains an additional view.
        admission.charge(io.len() as u64)?;
        drop(centre);
        admission.io_pins = Some(io);
    }
    Ok(AnalyticProblem {
        moving,
        problem,
        limits: place_limits,
        config: pc,
        weight_use,
    })
}

fn exclude_supply(
    design: &Design,
    bundle: &PhysicalBundle,
    supply: &SupplyGrid,
    open: Vec<rustroad_core::place::Interval>,
) -> Result<Vec<rustroad_core::place::Interval>> {
    let blocked = crate::segmented_supply::placement_keepouts(design, bundle, supply)?;
    if open.len().saturating_mul(blocked.len())
        > rustroad_core::supply::SupplyLimits::default().max_work
    {
        return Err(Error::Budget("supply placement intervals".into()));
    }
    block_intervals(open, &blocked, design.site.width, design.site.height)
}

/// Re-use the canonical, obstacle-filtered problem, including the live
/// supply grid. All seeds are the legalized ECO coordinates.
pub(super) fn post_resize_detail(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &mut [Placed],
    limits: &Limits,
    passes: usize,
) -> Result<usize> {
    let cfg = bundle
        .config
        .as_ref()
        .filter(|c| c.placer.is_some())
        .ok_or_else(|| Error::Invalid("post-resize detail requires a placer".into()))?;
    let gap = i64::from(cfg.cell_spacing_sites)
        .checked_mul(design.site.width)
        .ok_or_else(|| Error::Budget("post-resize cell spacing".into()))?;
    let AnalyticProblem {
        moving,
        mut problem,
        limits: place_limits,
        config,
        ..
    } = analytic_problem(design, bundle, placed, gap, limits, None)?;
    let state = bundle
        .state
        .as_ref()
        .ok_or_else(|| Error::Invalid("missing pre-placement supply".into()))?;
    problem.intervals = exclude_supply(design, bundle, &state.supply, problem.intervals)?;
    let mut config = config.clone();
    config.detailed_passes = passes;
    let seeds = moving
        .iter()
        .map(|&i| Some([placed[i].x, placed[i].y]))
        .collect::<Vec<_>>();
    let result = rustroad_core::place::place_seeded(&problem, &seeds, &config, &place_limits)?;
    for (&i, &[x, y]) in moving.iter().zip(&result.positions) {
        placed[i].x = x;
        placed[i].y = y;
    }
    usize::try_from(result.work).map_err(|_| Error::Budget("post-resize work".into()))
}

/// Analytic placement precedes physical tap/filler insertion, as before.
fn analytic_with_device(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &mut [Placed],
    gap: i64,
    limits: &Limits,
    device: rusteda_compute::device::DeviceChoice,
    supply: &SupplyGrid,
) -> Result<PlacementReport> {
    let AnalyticProblem {
        moving,
        mut problem,
        limits: place_limits,
        config: pc,
        weight_use,
    } = analytic_problem(design, bundle, placed, gap, limits, None)?;
    problem.intervals = exclude_supply(design, bundle, supply, problem.intervals)?;
    let mut seed_use = None;
    let mut seeds = Vec::new();
    let result = match &bundle.placement_seed {
        Some(seed) => {
            seed.validate()?;
            seeds = moving
                .iter()
                .map(|&i| seed.cells.get(&design.cells[i].name).copied())
                .collect::<Vec<_>>();
            let seeded = seeds.iter().filter(|s| s.is_some()).count();
            seed_use = Some(SeedUse {
                seeded,
                unseeded: seeds.len() - seeded,
                unmatched: seed.cells.len().saturating_sub(seeded),
                max_displacement_dbu: 0,
                total_displacement_dbu: 0,
            });
            // A rebuilt clock root intentionally shares the driver's seed.
            // Preserve that locality through the detailed-placement pass.
            let mut seeded_config = pc.clone();
            if bundle
                .clock_tree
                .as_ref()
                .is_some_and(|tree| tree.root_at_driver)
            {
                seeded_config.local_detail = true;
            }
            rustroad_core::place::place_seeded(&problem, &seeds, &seeded_config, &place_limits)?
        }
        None if pc.electrostatic.is_some() => rustroad_core::place::place_in_region_with_device(
            &problem,
            pc,
            &place_limits,
            design.core_area,
            device,
        )?,
        None => rustroad_core::place::place_with_device(&problem, pc, &place_limits, device)?,
    };
    if let Some(u) = &mut seed_use {
        for (s, p) in seeds.iter().zip(&result.positions) {
            if let Some(s) = s {
                let d = (s[0] - p[0]).abs() + (s[1] - p[1]).abs();
                u.max_displacement_dbu = u.max_displacement_dbu.max(d);
                u.total_displacement_dbu = u.total_displacement_dbu.saturating_add(d);
            }
        }
    }
    for (&i, xy) in moving.iter().zip(&result.positions) {
        placed[i].x = xy[0];
        placed[i].y = xy[1];
    }
    // Baseline: canonical-order packing into the same free intervals.
    let mut baseline = Vec::with_capacity(placed.len());
    let mut iv = 0usize;
    let mut x = problem
        .intervals
        .first()
        .ok_or_else(|| Error::Invalid("placement has no free intervals".into()))?
        .lx;
    for w in &problem.widths {
        loop {
            let v = problem
                .intervals
                .get(iv)
                .ok_or_else(|| Error::Invalid("baseline packing ran out of intervals".into()))?;
            if x + w <= v.ux {
                baseline.push([x, v.y]);
                x += w + gap;
                break;
            }
            iv += 1;
            x = problem.intervals.get(iv).map_or(0, |v| v.lx);
        }
    }
    Ok(PlacementReport {
        io_pass: None,
        mode: if seed_use.is_some() {
            "seeded_eco_legalize".into()
        } else if result
            .electrostatic
            .as_ref()
            .is_some_and(|r| r.status == "accepted_no_worse")
        {
            "analytic_electrostatic_p1".into()
        } else {
            "analytic_b2b_bisection".into()
        },
        electrostatic: result.electrostatic.clone(),
        seed: seed_use,
        hpwl_dbu: result.hpwl,
        baseline_hpwl_dbu: rustroad_core::place::hpwl(&problem, &baseline),
        global_hpwl_dbu: result.global_hpwl,
        work: result.work,
        status: "legal_checked".into(),
        anchored_cells: ((pc.anchor_isolated || pc.retarget_isolated)
            && bundle.placement_seed.is_none())
        .then_some(result.anchored),
        net_weights: weight_use.map(|u| WeightUse {
            weighted_hpwl_dbu: rustroad_core::place::weighted_hpwl(&problem, &result.positions)
                / 1000,
            ..u
        }),
    })
}

pub(super) fn validate_state(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &[Placed],
) -> Result<()> {
    let state = bundle
        .state
        .as_ref()
        .ok_or_else(|| Error::Invalid("prepared placement state absent".into()))?;
    let supply = plan_supply(design, bundle, 64_000_000)?;
    let expected = layout(design, bundle, placed, supply)?;
    if state != &expected {
        return Err(Error::Invalid(
            "prepared layout differs from validated geometry".into(),
        ));
    }
    Ok(())
}

/// LVS netlist only: an `assign w = x;` between an internal scalar wire `w`
/// (driven by nothing else) and a scalar signal `x` is folded away by
/// renaming every use of `w` to `x` (e.g. tie-cell nets). Port-bit targets
/// and vector aliases are kept, so netlists without such assigns are
/// unchanged.
#[cfg(test)]
fn fold_internal_aliases(netlist: &mut verilog::Netlist) {
    let ports: HashSet<&str> = netlist.ports.iter().map(|p| p.name.as_str()).collect();
    let scalar_ports: HashSet<&str> = netlist
        .ports
        .iter()
        .filter(|p| p.range.is_none())
        .map(|p| p.name.as_str())
        .collect();
    let scalar_wires: HashSet<&str> = netlist
        .wires
        .iter()
        .filter(|w| w.range.is_none())
        .map(|w| w.name.as_str())
        .collect();
    let mut lhs_count: HashMap<&str, usize> = HashMap::new();
    for a in &netlist.assigns {
        if let verilog::Expr::Ident(l) = &a.lhs {
            *lhs_count.entry(l.as_str()).or_default() += 1;
        }
    }
    let mut map: HashMap<String, String> = HashMap::new();
    for a in &netlist.assigns {
        if let (verilog::Expr::Ident(l), verilog::Expr::Ident(r)) = (&a.lhs, &a.rhs)
            && scalar_wires.contains(l.as_str())
            && !ports.contains(l.as_str())
            && lhs_count[l.as_str()] == 1
            && (scalar_wires.contains(r.as_str()) || scalar_ports.contains(r.as_str()))
            && l != r
        {
            map.insert(l.clone(), r.clone());
        }
    }
    if map.is_empty() {
        return;
    }
    let resolve = |name: &str| -> String {
        let mut cur = name.to_string();
        for _ in 0..=map.len() {
            match map.get(&cur) {
                Some(next) if next != name => cur = next.clone(),
                _ => break,
            }
        }
        cur
    };
    // A cycle of aliases resolves to itself; keep those assigns.
    let folded: HashMap<String, String> = map
        .keys()
        .map(|k| (k.clone(), resolve(k)))
        .filter(|(k, v)| k != v && !map.contains_key(v))
        .collect();
    netlist.assigns.retain(|a| match &a.lhs {
        verilog::Expr::Ident(l) => !folded.contains_key(l),
        _ => true,
    });
    let rename = |e: &mut verilog::Expr| {
        if let verilog::Expr::Ident(n) = e
            && let Some(r) = folded.get(n)
        {
            *n = r.clone();
        }
    };
    for a in &mut netlist.assigns {
        rename(&mut a.rhs);
        if let verilog::Expr::Concat(items) = &mut a.rhs {
            items.iter_mut().for_each(rename);
        }
    }
    for inst in &mut netlist.instances {
        for c in &mut inst.connections {
            rename(&mut c.signal);
            if let verilog::Expr::Concat(items) = &mut c.signal {
                items.iter_mut().for_each(rename);
            }
        }
    }
    netlist.wires.retain(|w| !folded.contains_key(&w.name));
}

/// Replace the reserved tie-rail wires by `power`/`ground` (supply port
/// names in the powered export, `1'b1`/`1'b0` in the logical one) and drop
/// their declarations.
#[cfg(test)]
fn bind_tie_rails(netlist: &mut verilog::Netlist, power: &verilog::Expr, ground: &verilog::Expr) {
    use crate::ties::{RAIL_GROUND_WIRE, RAIL_POWER_WIRE};
    let bind = |e: &mut verilog::Expr| {
        if let verilog::Expr::Ident(name) = e {
            if name == RAIL_POWER_WIRE {
                *e = power.clone();
            } else if name == RAIL_GROUND_WIRE {
                *e = ground.clone();
            }
        }
    };
    for inst in &mut netlist.instances {
        for c in &mut inst.connections {
            bind(&mut c.signal);
        }
    }
    netlist
        .wires
        .retain(|w| w.name != RAIL_POWER_WIRE && w.name != RAIL_GROUND_WIRE);
}

#[cfg(test)]
pub(super) fn export_verilog_legacy(
    bundle: &PhysicalBundle,
    include_power: bool,
    output: &mut impl Write,
) -> Result<()> {
    let mut netlist = bundle.netlist.clone();
    if let Some(cfg) = bundle.config.as_ref().filter(|_| include_power) {
        bind_tie_rails(
            &mut netlist,
            &verilog::Expr::Ident(cfg.power_net.clone()),
            &verilog::Expr::Ident(cfg.ground_net.clone()),
        );
    } else {
        bind_tie_rails(
            &mut netlist,
            &verilog::Expr::Constant("1'b1".into()),
            &verilog::Expr::Constant("1'b0".into()),
        );
    }
    if include_power {
        fold_internal_aliases(&mut netlist);
        // An open signal pin (`.PIN()` or omitted, e.g. the unused output of
        // a two-output tie cell) gets its own one-pin net `rr_open_N`: the
        // same connectivity, in the form every LVS reader takes.
        let mut used: HashSet<String> = netlist
            .ports
            .iter()
            .map(|p| p.name.clone())
            .chain(netlist.wires.iter().map(|w| w.name.clone()))
            .collect();
        let mut next = 0usize;
        let mut opened = Vec::new();
        for (i, inst) in netlist.instances.iter_mut().enumerate() {
            let m = &bundle.connectivity.masters[bundle.connectivity.instance_masters[i] as usize];
            for pin in m.pins.iter().filter(|p| !p.use_.is_supply()) {
                let open = match inst.connections.iter().position(|c| c.pin == pin.name) {
                    Some(k) => matches!(inst.connections[k].signal, verilog::Expr::Unconnected)
                        .then_some(k),
                    None => {
                        inst.connections.push(verilog::Connection {
                            pin: pin.name.clone(),
                            signal: verilog::Expr::Unconnected,
                        });
                        Some(inst.connections.len() - 1)
                    }
                };
                if let Some(k) = open {
                    let name = loop {
                        let n = format!("rr_open_{next}");
                        next += 1;
                        if used.insert(n.clone()) {
                            break n;
                        }
                    };
                    inst.connections[k].signal = verilog::Expr::Ident(name.clone());
                    opened.push(verilog::Wire { name, range: None });
                }
            }
        }
        netlist.wires.extend(opened);
        if let Some(cfg) = &bundle.config {
            for name in [&cfg.power_net, &cfg.ground_net] {
                netlist.ports.push(verilog::Port {
                    name: name.clone(),
                    direction: verilog::Direction::Inout,
                    range: None,
                });
            }
            for (i, inst) in netlist.instances.iter_mut().enumerate() {
                let m =
                    &bundle.connectivity.masters[bundle.connectivity.instance_masters[i] as usize];
                for pin in &m.pins {
                    if pin.use_.is_supply() {
                        inst.connections.push(verilog::Connection {
                            pin: pin.name.clone(),
                            signal: verilog::Expr::Ident(if pin.use_ == PinUse::Power {
                                cfg.power_net.clone()
                            } else {
                                cfg.ground_net.clone()
                            }),
                        });
                    }
                }
            }
        }
    } else {
        let names: HashSet<_> = bundle
            .generated_fillers
            .iter()
            .chain(bundle.generated_taps.iter())
            .collect();
        netlist.instances.retain(|i| !names.contains(&i.name));
    }
    verilog::write_verilog(&netlist, output).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(())
}

/// DEF of a loaded snapshot. The arguments must come from a `Snapshot`
/// (`Snapshot::export_def` is the only caller): the load already validated
/// the prepared layout (`validate_state`) and the routing geometry, either
/// directly or through a matching commit-time validation receipt, so they are
/// not re-derived here.
pub(super) fn export_def(
    design: &Design,
    placed: &[Placed],
    bundle: &PhysicalBundle,
    output: &mut impl Write,
) -> Result<()> {
    let state = bundle
        .state
        .as_ref()
        .ok_or_else(|| Error::Invalid("prepared placement state absent".into()))?;
    let model = &bundle.connectivity;
    // Opt-in (`track_router.qor.def_tracks`): the router's track grid.
    let tracks = match &bundle.routing {
        Some(routing)
            if routing
                .config
                .track_router
                .as_ref()
                .and_then(|t| t.qor.as_ref())
                .is_some_and(|q| q.def_tracks) =>
        {
            crate::routing::def_tracks(bundle, &routing.config, design.die_area)?
        }
        _ => Vec::new(),
    };
    rustroad_core::write_def_components_with(design, placed, &tracks, output)?;
    let aliases: HashMap<_, _> = model
        .nets
        .iter()
        .enumerate()
        .flat_map(|(i, n)| n.aliases.iter().map(move |a| (a.as_str(), i)))
        .collect();
    let geometry: HashMap<_, _> = state
        .io_pins
        .iter()
        .map(|p| (p.name.as_str(), (p.layer.as_str(), p.rect)))
        .collect();
    writeln!(
        output,
        "PINS {} ;",
        model.ports.iter().map(|p| p.bits.len()).sum::<usize>()
    )?;
    for p in &model.ports {
        for name in &p.bits {
            let ni = *aliases
                .get(name.as_str())
                .ok_or_else(|| Error::Invalid("port net absent".into()))?;
            write!(
                output,
                "- {} + NET {} + DIRECTION {} + USE {}",
                def_name(name),
                def_name(&model.nets[ni].name),
                p.direction.def(),
                model.nets[ni].effective_use().def()
            )?;
            let mut add_port = |layer: &str, rect: rustroad_core::Rect| {
                write!(
                    output,
                    " + PORT + LAYER {} ( 0 0 ) ( {} {} ) + FIXED ( {} {} ) N",
                    def_name(layer),
                    rect.ux - rect.lx,
                    rect.uy - rect.ly,
                    rect.lx,
                    rect.ly
                )
            };
            if p.use_.is_supply() {
                let polarity = if p.use_ == PinUse::Power {
                    RailPolarity::Power
                } else {
                    RailPolarity::Ground
                };
                for port in state.supply.ports.iter().filter(|s| s.polarity == polarity) {
                    add_port(&port.layer, port.rect)?;
                }
            } else {
                let (layer, rect) = geometry
                    .get(name.as_str())
                    .ok_or_else(|| Error::Invalid("I/O geometry absent".into()))?;
                add_port(layer, *rect)?;
            }
            writeln!(output, " ;")?;
        }
    }
    writeln!(output, "END PINS")?;
    let csr = model.lower_csr(design, &crate::pdk::connection_limits(design)?)?;
    let mut routed_wires = HashMap::<u32, Vec<_>>::new();
    let mut routed_vias = HashMap::<u32, Vec<_>>::new();
    let mut routed_patches = HashMap::<u32, Vec<_>>::new();
    // One DEF path per maximal collinear run (identical metal union), not one
    // per stored lattice edge: per-edge paths each carry their own end
    // extension, which reference extractors count again.
    let runs = match &bundle.routing {
        Some(routing) => crate::routing::export_runs(bundle, routing)?,
        None => Vec::new(),
    };
    // Rail ties are supply metal: their regular wiring is written under
    // the supply net's own NETS entry (the net is in both sections).
    let export = crate::routing::ExportNets::new(bundle);
    if let Some(routing) = &bundle.routing {
        for wire in &runs {
            routed_wires
                .entry(export.of(wire.net)?)
                .or_default()
                .push(wire);
        }
        for via in &routing.routes.vias {
            routed_vias
                .entry(export.of(via.net)?)
                .or_default()
                .push(via);
        }
        for patch in &routing.routes.patches {
            routed_patches
                .entry(export.of(patch.net)?)
                .or_default()
                .push(patch);
        }
    }
    let via_layers = bundle
        .routing
        .as_ref()
        .map(|routing| crate::routing::via_layer_pairs(bundle, routing))
        .transpose()?
        .unwrap_or_default();
    let tied: HashSet<u32> = routed_wires
        .keys()
        .chain(routed_vias.keys())
        .copied()
        .filter(|&n| model.nets[n as usize].use_.is_supply())
        .collect();
    let signal_pin = |pi: u32| match model.pins[pi as usize].owner {
        PinOwner::Instance { instance, terminal } => !model.masters
            [model.instance_masters[instance as usize] as usize]
            .pins[terminal as usize]
            .use_
            .is_supply(),
        PinOwner::Port { .. } => false,
    };
    for special in [false, true] {
        let count = model
            .nets
            .iter()
            .enumerate()
            .filter(|(i, n)| {
                n.use_.is_supply() == special || (!special && tied.contains(&(*i as u32)))
            })
            .count();
        let section = if special { "SPECIALNETS" } else { "NETS" };
        writeln!(output, "{section} {count} ;")?;
        for (ni, net) in model.nets.iter().enumerate() {
            let tie_entry = !special && tied.contains(&(ni as u32));
            if net.use_.is_supply() != special && !tie_entry {
                continue;
            }
            write!(output, "- {}", def_name(&net.name))?;
            for &pi in &csr.pin_indices[csr.offsets[ni] as usize..csr.offsets[ni + 1] as usize] {
                if tie_entry && !signal_pin(pi) {
                    continue;
                }
                match model.pins[pi as usize].owner {
                    PinOwner::Instance { instance, terminal } => write!(
                        output,
                        " ( {} {} )",
                        def_name(&design.cells[instance as usize].name),
                        def_name(
                            &model.masters[model.instance_masters[instance as usize] as usize].pins
                                [terminal as usize]
                                .name
                        )
                    )?,
                    PinOwner::Port { port, bit } => write!(
                        output,
                        " ( PIN {} )",
                        def_name(&model.ports[port as usize].bits[bit as usize])
                    )?,
                }
            }
            write!(output, " + USE {}", net.effective_use().def())?;
            if !special && let Some(routing) = &bundle.routing {
                crate::routing::write_def_paths(
                    routing,
                    &via_layers,
                    routed_wires.get(&(ni as u32)).map_or(&[], Vec::as_slice),
                    routed_vias.get(&(ni as u32)).map_or(&[], Vec::as_slice),
                    routed_patches.get(&(ni as u32)).map_or(&[], Vec::as_slice),
                    output,
                )?;
            }
            if special {
                let polarity = if net.use_ == PinUse::Power {
                    RailPolarity::Power
                } else {
                    RailPolarity::Ground
                };
                for w in state.supply.wires.iter().filter(|w| w.polarity == polarity) {
                    write!(
                        output,
                        "\n  + ROUTED {} {} + SHAPE {} ( {} {} {} ) ( {} {} {} )",
                        def_name(&w.layer),
                        w.width,
                        if w.layer == state.rails.rail_layer {
                            "FOLLOWPIN"
                        } else {
                            "STRIPE"
                        },
                        w.start[0],
                        w.start[1],
                        w.width / 2,
                        w.end[0],
                        w.end[1],
                        w.width / 2
                    )?;
                }
                for v in state.supply.vias.iter().filter(|v| v.polarity == polarity) {
                    let source = bundle
                        .technology
                        .vias
                        .iter()
                        .find(|via| via.name == v.name)
                        .ok_or_else(|| {
                            std::io::Error::other("supply via missing from technology")
                        })?;
                    let lower = bundle
                        .technology
                        .layers
                        .iter()
                        .find(|layer| {
                            layer.kind.as_deref() == Some("ROUTING")
                                && source.geometries.iter().any(|g| match g {
                                    lef::LefGeometry::Rect { layer: name, .. }
                                    | lef::LefGeometry::Polygon { layer: name, .. } => {
                                        name == &layer.name
                                    }
                                })
                        })
                        .ok_or_else(|| std::io::Error::other("supply via has no routing layer"))?;
                    write!(
                        output,
                        "\n  + ROUTED {} 0 ( {} {} ) {}",
                        def_name(&lower.name),
                        v.at[0],
                        v.at[1],
                        def_name(&v.name)
                    )?;
                }
            }
            writeln!(output, " ;")?;
        }
        writeln!(output, "END {section}")?;
    }
    writeln!(output, "END DESIGN")?;
    Ok(())
}

pub(super) fn table_len(state: &PhysicalState) -> Result<usize> {
    let count = state
        .io_pins
        .len()
        .checked_add(state.supply.ports.len())
        .and_then(|n| n.checked_add(state.supply.wires.len()))
        .and_then(|n| n.checked_add(state.supply.vias.len()))
        .and_then(|n| n.checked_add(state.tap.as_ref().map_or(0, |t| t.sites.len())))
        .ok_or_else(|| Error::Budget("physical table count overflow".into()))?;
    let bytes = count
        .checked_mul(64)
        .filter(|&n| n <= 2 * 1024 * 1024 * 1024)
        .ok_or_else(|| Error::Budget("physical table byte cap".into()))?;
    Ok(bytes)
}

fn table_records(state: &PhysicalState) -> impl Iterator<Item = [i64; 8]> + '_ {
    state
        .io_pins
        .iter()
        .enumerate()
        .map(|(i, p)| {
            [
                1, i as i64, p.rect.lx, p.rect.ly, p.rect.ux, p.rect.uy, 0, 0,
            ]
        })
        .chain(state.supply.ports.iter().enumerate().map(|(i, p)| {
            [
                2, i as i64, p.rect.lx, p.rect.ly, p.rect.ux, p.rect.uy, 0, 0,
            ]
        }))
        .chain(state.supply.wires.iter().enumerate().map(|(i, w)| {
            [
                3, i as i64, w.start[0], w.start[1], w.end[0], w.end[1], w.width, 0,
            ]
        }))
        .chain(
            state
                .supply
                .vias
                .iter()
                .enumerate()
                .map(|(i, v)| [4, i as i64, v.at[0], v.at[1], 0, 0, 0, 0]),
        )
        .chain(
            state
                .tap
                .iter()
                .flat_map(|t| t.sites.iter())
                .enumerate()
                .map(|(i, t)| [5, i as i64, t.x, t.y, t.width, t.row as i64, 0, 0]),
        )
}

/// The prepared geometry table as written to `physical.rbin`.
pub(super) fn table_bytes(state: &PhysicalState) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(table_len(state)?)
        .map_err(|_| Error::Budget("prepared geometry table allocation".into()))?;
    for record in table_records(state) {
        for value in record {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    Ok(bytes)
}

pub(super) fn validate_table(state: &PhysicalState, bytes: &[u8]) -> Result<()> {
    if bytes.len() != table_len(state)? {
        return Err(Error::Invalid(
            "prepared geometry table length mismatch".into(),
        ));
    }
    for (record, expected) in bytes.as_chunks::<64>().0.iter().zip(table_records(state)) {
        for (field, value) in record.as_chunks::<8>().0.iter().zip(expected) {
            if i64::from_le_bytes(*field) != value {
                return Err(Error::Invalid("prepared geometry table mismatch".into()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod fixed_pin_tests {
    use super::fixed_pin_centre;
    use rustroad_core::connectivity::{Geometry, MasterPin, PinUse};
    use rustroad_core::fixed::FixedPlacement;
    use rustroad_core::{Cell, Design, Orientation, Placed, Rect, Row, Site};

    #[test]
    fn a_fixed_pin_is_anchored_at_its_oriented_shape_not_the_macro_centre() {
        // A 16 x 4 um block with one pin shape at its lower-left edge.
        let rect = |lx, ly, ux, uy| Rect { lx, ly, ux, uy };
        let design = Design {
            name: "d".into(),
            units_per_micron: 1000,
            die_area: rect(0, 0, 60_000, 20_000),
            core_area: rect(0, 0, 60_000, 20_000),
            site: Site {
                name: "s".into(),
                width: 1000,
                height: 2000,
            },
            rows: vec![Row {
                x_start: 0,
                x_end: 60_000,
                y: 0,
                orientation: Orientation::N,
            }],
            cells: Vec::new(),
        };
        let cell = |orientation| Cell {
            name: "m0".into(),
            master: "M".into(),
            width: 16_000,
            height: 4_000,
            fixed: Some(FixedPlacement {
                x: 20_000,
                y: 6_000,
                orientation,
                halo: 0,
            }),
        };
        let placed = Placed {
            id: 0,
            x: 20_000,
            y: 6_000,
            width: 16_000,
            height: 4_000,
        };
        let pin = |ports| MasterPin {
            name: "Q".into(),
            direction: None,
            use_: PinUse::Signal,
            shape: None,
            ports,
        };
        let shapes = vec![vec![
            Geometry::Rect {
                layer: "M2".into(),
                rect: [400, 0, 600, 200],
            },
            Geometry::Polygon {
                layer: "M3".into(),
                points: vec![[400, 0], [800, 0], [800, 200], [400, 200]],
            },
        ]];
        assert_eq!(
            fixed_pin_centre(
                &design,
                &cell(Orientation::N),
                &placed,
                &pin(shapes.clone())
            )
            .unwrap(),
            [20_600, 6_100]
        );
        assert_eq!(
            fixed_pin_centre(&design, &cell(Orientation::FS), &placed, &pin(shapes)).unwrap(),
            [20_600, 9_900]
        );
        assert_eq!(
            fixed_pin_centre(&design, &cell(Orientation::N), &placed, &pin(Vec::new())).unwrap(),
            [28_000, 8_000]
        );
    }
}

#[cfg(test)]
mod blockage_tests {
    use super::block_intervals;
    use rustroad_core::Rect;
    use rustroad_core::place::Interval;

    #[test]
    fn a_blockage_removes_whole_sites_only_from_the_rows_it_overlaps() {
        // Two rows of 100 sites (site 10, row height 50); the blockage covers
        // x 205..397 of the lower row only and is cut outwards to 200..400.
        let rows = vec![
            Interval {
                y: 0,
                lx: 0,
                ux: 1000,
            },
            Interval {
                y: 50,
                lx: 0,
                ux: 1000,
            },
        ];
        let b = [Rect {
            lx: 205,
            ly: 10,
            ux: 397,
            uy: 50,
        }];
        let out = block_intervals(rows.clone(), &b, 10, 50).unwrap();
        assert_eq!(
            out,
            vec![
                Interval {
                    y: 0,
                    lx: 0,
                    ux: 200
                },
                Interval {
                    y: 0,
                    lx: 400,
                    ux: 1000
                },
                Interval {
                    y: 50,
                    lx: 0,
                    ux: 1000
                },
            ]
        );
        // No blockage keeps the intervals; a blockage over everything fails.
        assert_eq!(block_intervals(rows.clone(), &[], 10, 50).unwrap(), rows);
        let all = [Rect {
            lx: -5,
            ly: -5,
            ux: 2000,
            uy: 2000,
        }];
        assert!(block_intervals(rows, &all, 10, 50).is_err());
    }

    #[test]
    fn disjoint_blockages_preserve_the_free_span_between_them() {
        let rows = vec![Interval {
            y: 0,
            lx: 30,
            ux: 330,
        }];
        let cuts = [
            Rect {
                lx: 212,
                ly: 0,
                ux: 244,
                uy: 10,
            },
            Rect {
                lx: 95,
                ly: 0,
                ux: 153,
                uy: 10,
            },
        ];
        let out = block_intervals(rows, &cuts, 10, 50).unwrap();
        assert_eq!(
            out,
            vec![
                Interval {
                    y: 0,
                    lx: 30,
                    ux: 90
                },
                Interval {
                    y: 0,
                    lx: 160,
                    ux: 210
                },
                Interval {
                    y: 0,
                    lx: 250,
                    ux: 330
                },
            ]
        );
    }

    #[test]
    fn overlapping_blockages_and_tap_gaps_keep_intervals_disjoint() {
        // An interval that starts after a tap (lx 30) keeps its own site grid.
        let rows = vec![Interval {
            y: 0,
            lx: 30,
            ux: 330,
        }];
        let b = [
            Rect {
                lx: 95,
                ly: 0,
                ux: 150,
                uy: 10,
            },
            Rect {
                lx: 120,
                ly: 0,
                ux: 175,
                uy: 10,
            },
        ];
        let out = block_intervals(rows, &b, 10, 50).unwrap();
        assert_eq!(
            out,
            vec![
                Interval {
                    y: 0,
                    lx: 30,
                    ux: 90
                },
                Interval {
                    y: 0,
                    lx: 180,
                    ux: 330
                },
            ]
        );
    }
}
