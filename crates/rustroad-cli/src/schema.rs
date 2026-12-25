// SPDX-License-Identifier: Apache-2.0
//! `rustroad schema <kind>`: documented JSON schemas and copy-pasteable examples.

use crate::RunContext;
use std::io::{self, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum SchemaKind {
    /// Floorplan JSON for `import-pdk --floorplan` and `pdn --floorplan`.
    Floorplan,
    /// Physical configuration JSON for `import-pdk --physical-config`.
    PhysicalConfig,
    /// Routing configuration JSON for `route --config`.
    RoutingConfig,
    /// Declarative multi-VDD PDN specification JSON for `pdn --spec`.
    PdnSpec,
}

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Configuration schema to display.
    #[arg(value_enum)]
    kind: SchemaKind,
    /// Emit only the raw, valid JSON example (ready to redirect into a file).
    #[arg(long)]
    json: bool,
}

const FLOORPLAN_EXAMPLE: &str = r#"{
  "name": "chip",
  "units_per_micron": 1000,
  "die_area": { "lx": 0, "ly": 0, "ux": 50000, "uy": 50000 },
  "core_area": { "lx": 4800, "ly": 3780, "ux": 45120, "uy": 45360 },
  "site": { "name": "CoreSite", "width": 480, "height": 3780 },
  "rows": [
    { "x_start": 4800, "x_end": 45120, "y": 3780, "orientation": "N" },
    { "x_start": 4800, "x_end": 45120, "y": 7560, "orientation": "FS" },
    { "x_start": 4800, "x_end": 45120, "y": 11340, "orientation": "N" },
    { "x_start": 4800, "x_end": 45120, "y": 15120, "orientation": "FS" }
  ]
}"#;

const FLOORPLAN_DOC: &str = r#"Schema: floorplan (used by `rustroad import-pdk --floorplan`, `rustroad pdn --floorplan`)
All coordinates are exact integer database units (DBU = microns * units_per_micron).

Required fields:
  name              string   Top module / design name (must match mapped Verilog module).
  units_per_micron  u32      LEF/DEF DATABASE MICRONS (typically 1000).
  die_area          Rect     Outer die box: { "lx", "ly", "ux", "uy" } in DBU.
  core_area         Rect     Standard-cell core box inside die_area.
  site              Site     Standard-cell site: { "name", "width", "height" } in DBU.
  rows              Row[]    Placement rows: [{ "x_start", "x_end", "y", "orientation" }].
                             Valid orientations: "N", "FS", "FN", "S" (omit orientation to default to "N").

Optional fields:
  macro_placements  map      Fixed hard macros: { "<inst>": { "x", "y", "orientation", "halo" } }.
  pin_buses         map      Per-master Verilog bus ranges: { "<master>": { "<port>": [msb, lsb] } }.
  cut_rows          Row[]    Row segments cut around macro halos (emitted by `macro-place`).
  macro_ring_halos  array    Macro-ring halo metadata (emitted by `macro-place`).

Note: `rustroad floorplan` can also derive a complete floorplan automatically from utilization and aspect."#;

const PHYSICAL_CONFIG_EXAMPLE: &str = r#"{
  "power_net": "VDD",
  "ground_net": "VSS",
  "power_pin": "VDD",
  "ground_pin": "VSS",
  "body_power_pins": [],
  "body_ground_pins": [],
  "rail_layer": "Metal1",
  "strap_layer": "Metal2",
  "via": "Via1_XX",
  "io_layer": "Metal3",
  "tie_high": { "cell": "sg13g2_tiehi", "pin": "L_HI" },
  "tie_low": { "cell": "sg13g2_tielo", "pin": "L_LO" },
  "filler_cells": [
    "sg13g2_fill_8",
    "sg13g2_fill_4",
    "sg13g2_fill_2",
    "sg13g2_fill_1"
  ],
  "alternating_rows": true,
  "io_width": 400,
  "io_spacing": 800,
  "strap_width": 400,
  "strap_spacing": 1000,
  "max_added_cells": 4000,
  "placer": {
    "global_iterations": 8,
    "cg_iterations": 60,
    "detailed_passes": 2,
    "electrostatic": {
      "max_iterations": 120,
      "max_evaluations": 384,
      "target_density_milli": 600
    }
  }
}"#;

const PHYSICAL_CONFIG_DOC: &str = r#"Schema: physical-config (used by `rustroad import-pdk --physical-config`, `rustroad floorplan --physical-config`)
Configures power rails, tie/tap/filler cells, I/O pins, clock tree, and analytic/electrostatic placement.

Required fields:
  power_net / ground_net        string     Supply net names (e.g. "VDD", "VSS").
  power_pin / ground_pin        string     Standard-cell PG pin names (e.g. "VDD"/"VSS" or "VPWR"/"VGND").
  body_power_pins / body_ground_pins       string[]  Bulk/well pin names (e.g. ["VPB"]/["VNB"] on SKY130, [] on IHP).
  rail_layer / strap_layer      string     LEF metal layers for row rails and vertical straps.
  via                           string     LEF fixed via connecting rail_layer to strap_layer.
  io_layer                      string     LEF metal layer for primary I/O pins.
  tie_high / tie_low            TieCell    Constant tie cells: { "cell": "<master>", "pin": "<out_pin>" }.
  filler_cells                  string[]   Filler cell masters, widest to narrowest.
  alternating_rows              bool       Flip alternating row orientations (N / FS) for shared rails.

Key optional fields:
  placer                        object     Enables analytic B2B + optional electrostatic global placement.
  tap                           object     Well-tap cell insertion: { "cell", "max_gap", "well_layer", "substrate_layer" }.
  clock                         object     Clock-tree buffer masters and fanout limits for `clock-tree`.
  placement_blockages           Rect[]     Core DBU rectangles closed to placed cells.
  cell_spacing_sites            u32        Mandatory horizontal spacing between adjacent placed cells (in sites).
  max_added_cells               usize      Cap on added tie/tap/clock/buffer cells."#;

const ROUTING_CONFIG_EXAMPLE: &str = r#"{
  "grid_step": 480,
  "access_layer": "Metal2",
  "layers": [
    { "name": "Metal1", "spacing": 180 },
    { "name": "Metal2", "spacing": 210 },
    { "name": "Metal3", "spacing": 210 },
    { "name": "Metal4", "spacing": 210 },
    { "name": "Metal5", "spacing": 210 }
  ],
  "vias": [
    { "name": "Via1_XX", "cut_spacing": 220 },
    { "name": "Via2_XX", "cut_spacing": 220 },
    { "name": "Via3_XX", "cut_spacing": 220 },
    { "name": "Via4_XX", "cut_spacing": 220 }
  ],
  "lef_rules": true,
  "max_skew_ns": 0.5
}"#;

const ROUTING_CONFIG_DOC: &str = r#"Schema: routing-config (used by `rustroad route --config`, `rustroad floorplan --routing-config`)
Defines routing layers, via rules, DRC spacing, track router options, and bounded search budgets.

Required fields:
  grid_step      i64           Routing grid step in DBU (> 0).
  access_layer   string        Primary pin-access routing layer name (must appear in `layers`).
  layers         LayerPolicy[] 2..=8 routing layers bottom-to-top: [{ "name", "spacing" }].
  vias           ViaPolicy[]   Up to 12 fixed vias connecting adjacent layers: [{ "name", "cut_spacing" }].
  max_skew_ns    f64           Clock-skew reporting ceiling in ns (> 0).

Key optional fields:
  lef_rules      bool          Enable LEF AREA / MINSTEP / ENCLOSURE rules and same-net cleanup.
  track_router   object        Enable track-based detailed router (requires `lef_rules: true`).
  limits         object        Override bounded search caps (`max_expansions`, `max_ripups`, etc.).
  batch_terminals usize        Optional terminal batch size for large designs (requires `track_router`)."#;

const PDN_SPEC_EXAMPLE: &str = r#"{
  "schema": "rustroad.pdn.v1",
  "domains": [
    {
      "name": "core",
      "vdd_net": "VDD",
      "vss_net": "VSS",
      "nominal_voltage_v": 1.2,
      "ir_drop_limit_pct": 5.0,
      "uniform_power_w": 0.025
    }
  ],
  "rings": [
    {
      "domain": "core",
      "horizontal_layer": "TopMetal1",
      "vertical_layer": "TopMetal2",
      "width_dbu": 2000,
      "spacing_dbu": 1000,
      "offset_dbu": 1500
    }
  ],
  "straps": [
    {
      "domain": "core",
      "layer": "TopMetal1",
      "direction": "horizontal",
      "width_dbu": 1600,
      "pitch_dbu": 20000,
      "offset_dbu": 4000,
      "connect_to": ["Metal1", "TopMetal2"]
    }
  ],
  "row_rails": {
    "layer": "Metal1",
    "width_dbu": 440,
    "alternating": true,
    "connect_to": ["TopMetal1"]
  },
  "ir_drop_limit_pct": 5.0
}"#;

const PDN_SPEC_DOC: &str = r#"Schema: pdn-spec (`rustroad.pdn.v1`, used by `rustroad pdn --spec`)
Declarative multi-VDD / hierarchical PDN specification with structural and IR-drop verification.

Required fields:
  schema             string              Must be "rustroad.pdn.v1".
  domains            VoltageDomainSpec[] One or more voltage domains:
                                         { "name", "vdd_net", "vss_net", "nominal_voltage_v", ... }.

Key optional fields:
  rings              CoreRingSpec[]      Core/domain power rings: horizontal/vertical layers, width, spacing, offset.
  straps             StrapSpec[]         Multi-layer PG stripe grids: domain, layer, direction ("horizontal"|"vertical"),
                                         width_dbu, pitch_dbu, offset_dbu, connect_to.
  macro_rings        MacroRingSpec[]     Per-macro power rings & PG pin taps (`macro_pattern` supports "*" / "prefix*").
  row_rails          RowRailSpec         Standard-cell row rails: { "layer", "width_dbu", "alternating", "connect_to" }.
  obstructions       PdnObstruction[]    Explicit DBU keepout boxes avoided by generated straps/rails.
  cross_domain_nets  array               UPF-style domain crossings checked for level-shifter / isolation cells.
  ir_drop_limit_pct  f64                 Global static IR-drop pass/fail limit (%).
  ir_tech            string              Optional path to `rustroad.ir-tech.v1` JSON (relative to spec file)."#;

pub(crate) const fn example_json(kind: SchemaKind) -> &'static str {
    match kind {
        SchemaKind::Floorplan => FLOORPLAN_EXAMPLE,
        SchemaKind::PhysicalConfig => PHYSICAL_CONFIG_EXAMPLE,
        SchemaKind::RoutingConfig => ROUTING_CONFIG_EXAMPLE,
        SchemaKind::PdnSpec => PDN_SPEC_EXAMPLE,
    }
}

pub(crate) const fn field_reference(kind: SchemaKind) -> &'static str {
    match kind {
        SchemaKind::Floorplan => FLOORPLAN_DOC,
        SchemaKind::PhysicalConfig => PHYSICAL_CONFIG_DOC,
        SchemaKind::RoutingConfig => ROUTING_CONFIG_DOC,
        SchemaKind::PdnSpec => PDN_SPEC_DOC,
    }
}

impl Args {
    pub(crate) fn run(self, ctx: RunContext) -> Result<(), Box<dyn std::error::Error>> {
        let mut out = io::stdout().lock();
        if ctx.is_json(self.json) {
            writeln!(out, "{}", example_json(self.kind))?;
            return Ok(());
        }
        if !ctx.quiet {
            writeln!(out, "{}\n", field_reference(self.kind))?;
            writeln!(out, "Example JSON:")?;
        }
        writeln!(out, "{}", example_json(self.kind))?;
        if !ctx.quiet {
            writeln!(
                out,
                "\nTip: pass --json (or --format json) to emit only the raw JSON example."
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_schema_examples_parse_against_real_rustroad_structs() {
        let floorplan: rustroad_workspace::pdk::Floorplan =
            serde_json::from_str(example_json(SchemaKind::Floorplan))
                .expect("floorplan schema example must parse into Floorplan");
        assert_eq!(floorplan.units_per_micron, 1000);
        assert!(!floorplan.rows.is_empty());

        let physical: rustroad_workspace::physical::PhysicalConfig =
            serde_json::from_str(example_json(SchemaKind::PhysicalConfig))
                .expect("physical-config schema example must parse into PhysicalConfig");
        assert_eq!(physical.power_net, "VDD");
        assert!(physical.placer.is_some());

        let routing: rustroad_workspace::routing::RoutingConfig =
            serde_json::from_str(example_json(SchemaKind::RoutingConfig))
                .expect("routing-config schema example must parse into RoutingConfig");
        assert!(routing.layers.len() >= 2);
        assert!(routing.lef_rules);

        let pdn: rustroad_core::pdn::PdnSpec =
            serde_json::from_str(example_json(SchemaKind::PdnSpec))
                .expect("pdn-spec schema example must parse into PdnSpec");
        assert_eq!(pdn.schema, rustroad_core::pdn::PDN_SPEC_SCHEMA);
        assert_eq!(pdn.domains.len(), 1);
    }
}
