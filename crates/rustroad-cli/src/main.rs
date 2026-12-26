// SPDX-License-Identifier: Apache-2.0
use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::DeviceChoice;
use rustroad_core::Limits;
use serde::Serialize;
use std::io::{self, Read, Write};
use std::path::PathBuf;

mod ir_drop;
mod layout_commands;
mod pdk;
mod pdn;
mod resize;
mod schema;
mod steps;
mod view_cmd;

const QUICK_START_HELP: &str = "\
Quick Start (RTL-to-GDS workflow):
  1. Print config templates:    rustroad schema floorplan --json > floorplan.json
                                rustroad schema physical-config --json > physical.json
                                rustroad schema routing-config --json > route.json
  2. Import LEF + netlist:      rustroad -w ws import-pdk --base-rev rev0 --tech-lef tech.lef --cell-lef cells.lef --netlist top.v --floorplan floorplan.json --physical-config physical.json
  3. Global place & legalize:   rustroad -w ws --device auto place --base-rev rev1
  4. Clock tree synthesis:      rustroad -w ws clock-tree --base-rev rev2 --sdc top.sdc
  5. Detailed routing:          rustroad -w ws route --base-rev rev3 --scope all --config route.json
  6. Timing repair / resize:    rustroad -w ws --device auto resize --base-rev rev4 --lib tt=std.lib --sdc top.sdc
  7. PDN & IR-drop analysis:    rustroad -w ws --device auto ir-drop --pdk ihp-sg13g2 --vdd 1.2 --uniform-power-w 0.05
                                rustroad pdn --spec pdn.json --tech-lef tech.lef --cell-lef cells.lef --floorplan floorplan.json
  8. Export GDSII stream:       rustroad -w ws export-gds --cell-gds cells.gds --layer-map map.json --out top.gds";

/// Shared global execution preferences propagated to subcommands.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunContext {
    pub(crate) device: DeviceChoice,
    pub(crate) format: OutputFormat,
    pub(crate) quiet: bool,
    pub(crate) verbose: bool,
}

impl RunContext {
    pub(crate) const fn is_json(self, subcommand_json: bool) -> bool {
        subcommand_json || matches!(self.format, OutputFormat::Json)
    }

    pub(crate) const fn is_verbose(self) -> bool {
        self.verbose && !self.quiet
    }
}

/// Global output format preference (`text` or `json`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    Json,
}

/// Global compute accelerator selector (`--device` / `RUSTEDA_DEVICE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum DeviceArg {
    #[default]
    Cpu,
    Gpu,
    Auto,
    #[value(alias = "mps")]
    Metal,
    #[value(alias = "cuda-native")]
    Cuda,
}

impl From<DeviceArg> for DeviceChoice {
    fn from(arg: DeviceArg) -> Self {
        match arg {
            DeviceArg::Cpu => Self::Cpu,
            DeviceArg::Gpu => Self::Gpu,
            DeviceArg::Auto => Self::Auto,
            DeviceArg::Metal => Self::Metal,
            DeviceArg::Cuda => Self::Cuda,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "rustroad",
    version,
    about = "Physical design workspace implemented in Rust",
    after_help = QUICK_START_HELP
)]
struct Cli {
    /// Workspace directory (immutable revisioned physical-design store).
    #[arg(short = 'w', long, global = true)]
    workspace: Option<PathBuf>,
    /// Compute accelerator backend (`auto` default, `cpu`, `gpu`, `metal`, `cuda`).
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = DeviceArg::Auto,
        ignore_case = true,
        env = rusteda_compute::device::DEVICE_ENV_VAR
    )]
    device: DeviceArg,
    /// Output format (`text` or `json`; subcommand `--json` flags remain supported).
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text, ignore_case = true)]
    format: OutputFormat,
    /// Suppress non-essential human-readable output.
    #[arg(short = 'q', long, global = true, conflicts_with = "verbose")]
    quiet: bool,
    /// Emit diagnostic progress and device-selection telemetry on stderr.
    #[arg(short = 'v', long, global = true, conflicts_with = "quiet")]
    verbose: bool,
    /// Worker threads for parallel CPU passes (`0` = all logical CPUs, default: 0).
    #[arg(long, global = true, default_value_t = 0, value_parser = clap::value_parser!(u16).range(0..=64))]
    threads: u16,
    #[arg(
        long,
        global = true,
        default_value_t = 250_000,
        help_heading = "Resource Limits"
    )]
    max_cells: usize,
    /// Maximum mapped-Verilog (default 16 MiB) or fill/density DEF (default 64 MiB) input size.
    #[arg(long, global = true, value_parser = clap::value_parser!(u64).range(1..=2048), help_heading = "Resource Limits")]
    max_input_mib: Option<u64>,
    #[arg(
        long,
        global = true,
        default_value_t = 100_000,
        help_heading = "Resource Limits"
    )]
    max_rows: usize,
    #[arg(
        long,
        global = true,
        default_value_t = 350_000,
        help_heading = "Resource Limits"
    )]
    max_expansions: usize,
    #[arg(
        long,
        global = true,
        default_value_t = 250_000,
        help_heading = "Resource Limits"
    )]
    max_nets: usize,
    #[arg(
        long,
        global = true,
        default_value_t = 1_000_000,
        help_heading = "Resource Limits"
    )]
    max_pins: usize,
    #[arg(
        long,
        global = true,
        default_value_t = 500_000,
        help_heading = "Resource Limits"
    )]
    max_aliases: usize,
    /// Ignore commit-time validation receipts: every workspace load re-runs
    /// the full validation (also `RUSTROAD_FORCE_VALIDATE=1`).
    #[arg(long, global = true)]
    verify_workspace: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(clap::Args)]
struct EcoBudgetArgs {
    #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u64).range(1..=65536))]
    eco_memory_mib: u64,
    #[arg(long, default_value_t = 4096)]
    max_eco_operations: usize,
}
impl EcoBudgetArgs {
    fn limits(
        &self,
        verilog: &rustroad_formats::verilog::VerilogLimits,
    ) -> rustroad_workspace::eco::EcoInputLimits {
        let mut verilog = verilog.clone();
        let defaults = rustroad_formats::verilog::VerilogLimits::default();
        if verilog.max_input_bytes <= defaults.max_input_bytes
            && verilog.max_instances <= defaults.max_instances
            && verilog.max_connections <= defaults.max_connections
        {
            verilog.max_tokens = defaults.max_tokens;
        }
        rustroad_workspace::eco::EcoInputLimits {
            verilog,
            memory_mib: self.eco_memory_mib,
            max_operations: self.max_eco_operations,
        }
    }
}

#[derive(clap::Args)]
struct PlaceArgs {
    #[arg(long)]
    base_rev: String,
    /// Timing-driven net weights (`rustroad.net-weights.v1`, analytic placer only).
    #[arg(long)]
    net_weights: Option<PathBuf>,
    /// Refresh slow-corner slack weights during fixed-IO global placement.
    #[arg(long, requires_all=["timing_lib","timing_rc_profile"], conflicts_with_all=["seed","net_weights"])]
    timing_sdc: Option<PathBuf>,
    #[arg(long, requires = "timing_sdc")]
    timing_lib: Vec<PathBuf>,
    #[arg(long, requires = "timing_sdc")]
    timing_rc_profile: Option<PathBuf>,
    #[arg(long, requires = "timing_sdc")]
    timing_alpha_milli: Option<u32>,
    /// ECO placement seed (`rustroad.placement-seed.v1`): seeded cells are
    /// legalized from their seed, new cells start at their neighbours.
    #[arg(long)]
    seed: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Print documented JSON schemas and copy-pasteable examples for config files.
    Schema(schema::Args),
    /// Extract a supply grid and analyze static IR drop, transient drop, and EM.
    IrDrop(ir_drop::Args),
    /// Generate and validate a declarative multi-VDD / hierarchical PDN (`rustroad.pdn.v1`).
    Pdn(pdn::Args),
    /// Repair physical timing in memory and publish a legalized revision.
    Resize(resize::Args),
    /// Import the strict JSON physical-design subset into a new workspace.
    Init {
        #[arg(long)]
        base_rev: String,
        #[arg(long)]
        input: PathBuf,
    },
    /// Import real LEF technology/cells and a flat mapped Verilog netlist.
    ImportPdk {
        #[arg(long)]
        base_rev: String,
        #[arg(long)]
        tech_lef: PathBuf,
        #[arg(long)]
        cell_lef: PathBuf,
        #[arg(long)]
        netlist: PathBuf,
        #[arg(long)]
        floorplan: PathBuf,
        #[arg(long)]
        physical_config: Option<PathBuf>,
    },
    /// Place standard cells with analytic/electrostatic global placement and row legalization.
    Place(PlaceArgs),
    /// [diagnostic] Research-only stage-current observations; writes no physical design revision.
    #[command(hide = true)]
    PlaceP1Diagnose {
        #[arg(long)]
        base_rev: String,
        /// Fresh disjoint private diagnostic workspace (never adopted).
        #[arg(long)]
        out_workspace: PathBuf,
        #[arg(long)]
        out_base_rev: String,
    },
    /// Build a bounded level-balanced clock-buffer topology, then replace placement.
    #[command(visible_alias = "cts")]
    ClockTree {
        /// Prohibited clock cells. Repeat or comma-separate names and * or ? globs.
        #[arg(long, value_delimiter = ',')]
        dont_use: Vec<String>,
        #[arg(long)]
        base_rev: String,
        /// Strict primary-clock SDC; unsupported timing semantics fail explicitly.
        #[arg(long)]
        sdc: Option<PathBuf>,
        /// Standard-cell Liberty used to prove an inferred clock-root buffer/inverter.
        #[arg(long)]
        liberty: Option<PathBuf>,
    },
    /// Bounded obstacle-aware routing with explicit technology and search limits.
    Route {
        #[arg(long)]
        base_rev: String,
        #[arg(long)]
        config: PathBuf,
        #[arg(long, value_parser=["clock", "all"], default_value="clock")]
        scope: String,
        /// ECO: an earlier routed workspace of the same design (read-only);
        /// nets whose pins are unchanged keep its geometry when still valid.
        #[arg(long, requires = "prior_rev")]
        prior_workspace: Option<PathBuf>,
        /// HEAD revision the prior workspace must be at (REVISION_CONFLICT otherwise).
        #[arg(long, requires = "prior_workspace")]
        prior_rev: Option<String>,
        /// Typed ECO plan permitting the router to check prior geometry on diode nets.
        #[arg(long, requires = "prior_workspace")]
        prior_diode_plan: Option<PathBuf>,
        /// Reserve unchanged prior routes while planning new diode escapes.
        #[arg(long, requires = "prior_diode_plan")]
        preserve_prior_escapes: bool,
        /// Optional DEF path to export immediately after routing (avoids reload).
        #[arg(long)]
        out_def: Option<PathBuf>,
        /// Optional Verilog netlist path to export immediately after routing.
        #[arg(long)]
        out_verilog: Option<PathBuf>,
    },
    /// [diagnostic] Read-only geometric cleanup on a `RUSTROAD_RULE_DUMP` file.
    #[command(hide = true)]
    CleanupReplay {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        dump: PathBuf,
    },
    /// [diagnostic] Read-only local route replay; does not publish a revision or signoff verdict.
    #[command(hide = true)]
    ReplayRoute {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        max_search_expansions: Option<usize>,
        #[arg(long, num_args = 4, allow_hyphen_values = true)]
        guide_bounds: Vec<i64>,
        /// Diagnose immediate terminal geometry without running a route search.
        #[arg(long)]
        probe_terminals: bool,
        /// Explicit bounded search experiment after validating the captured source.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=16))]
        heuristic_weight: Option<u64>,
        /// Read-only no-rip-up diagnostic; requires --max-search-expansions.
        #[arg(
            long,
            requires = "max_search_expansions",
            conflicts_with = "probe_terminals"
        )]
        hard_search: bool,
        /// Report <=4096 discovered states of the final hard diagnostic sink.
        #[arg(long, requires = "hard_search")]
        probe_search_frontier: bool,
        /// Rebuild spatial bins from live shapes before the read-only search.
        #[arg(long)]
        rebuild_spatial_index: bool,
        /// Permit only this routed net to be displaced in a bounded soft replay.
        #[arg(long, requires = "max_search_expansions", conflicts_with_all = ["hard_search", "probe_terminals"])]
        allowed_victim: Option<u32>,
        /// Try reconnecting these observed soft victims in the supplied order.
        #[arg(long, num_args = 2..=4, requires = "max_search_expansions", conflicts_with_all = ["allowed_victim", "hard_search", "probe_terminals", "single_owner_repair_config", "query_indices_config"])]
        reconnect_victims: Vec<u32>,
        /// Explicit bounded production-stage policy for a read-only replay.
        #[arg(long, conflicts_with_all = ["allowed_victim", "hard_search", "probe_terminals", "probe_search_frontier"])]
        single_owner_repair_config: Option<PathBuf>,
        /// Exact query-index experiment, validated after the captured source.
        #[arg(long)]
        query_indices_config: Option<PathBuf>,
    },
    /// Write checked routed geometry and scope as JSON.
    ExportRoutes,
    /// [internal] Explicit routed logical-net names, including no-geometry members.
    AntennaInventory {
        #[arg(long, default_value_t = 250_000)]
        max_inventory_nets: usize,
        #[arg(long, default_value_t = 1_000_000)]
        max_inventory_routed_ids: usize,
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u64).range(1..=64))]
        max_inventory_name_mib: u64,
        #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(1..=512))]
        max_inventory_route_mib: u64,
        #[arg(long, default_value_t = 10_000_000)]
        max_inventory_work: usize,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u64).range(1..=128))]
        max_inventory_output_mib: u64,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u64).range(1..=128))]
        inventory_memory_mib: u64,
    },
    /// [diagnostic] Write a read-only pin-access test DEF for external DRC decks.
    ExportAccessTest {
        #[arg(long)]
        config: PathBuf,
    },
    /// Read the current revision and honest analysis coverage.
    Inspect,
    /// Fully validate the HEAD revision, ignoring its validation receipt;
    /// with --write-receipt, stamp it so later reads skip re-validation.
    VerifyWorkspace {
        /// Write (or refresh) `receipts/<HEAD>.json` after the check.
        #[arg(long, requires = "base_rev")]
        write_receipt: bool,
        /// Required for a receipt write; HEAD must match under the exclusive lock.
        #[arg(long, requires = "write_receipt")]
        base_rev: Option<String>,
    },
    /// Write placed DEF, including imported PINS/NETS when present.
    ExportDef,
    /// Write a bounded, read-only seed for `place --seed` in a fresh workspace.
    ExportPlacementSeed,
    /// Write the imported logical netlist to stdout with canonical syntax.
    ExportVerilog {
        #[arg(long)]
        include_power: bool,
        /// Maximum emitted bytes; output may be partial on failure.
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u64).range(1..=16384))]
        max_output_mib: u64,
        /// Whole-process export memory allowance including the loaded snapshot.
        #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u64).range(1..=65536))]
        export_memory_mib: u64,
        #[arg(long, default_value_t = 200_000_000)]
        max_export_work: usize,
    },
    /// Read-only native RC extraction of the routed HEAD revision to SPEF.
    Extract {
        /// rustroad.rc-profile.v1 JSON (scripts/build_rc_profile.py).
        #[arg(long)]
        rc_profile: PathBuf,
        /// Floating metal rectangles in a DEF FILLS section or full DEF.
        #[arg(long)]
        fills: Option<PathBuf>,
        /// Must equal the profile corner (min, nom or max).
        #[arg(long)]
        corner: String,
        /// SPEF output path, written atomically outside the workspace.
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(1..=16384))]
        max_spef_mib: u64,
        #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u64).range(1..=65536))]
        extract_memory_mib: u64,
        #[arg(long, default_value_t = 2_000_000)]
        max_extract_shapes: usize,
        #[arg(long, default_value_t = 8_000_000)]
        max_extract_bin_entries: usize,
        #[arg(long, default_value_t = 256_000_000)]
        max_virtual_shapes: usize,
        #[arg(long, default_value_t = 64_000_000)]
        max_instance_bin_entries: usize,
        /// Straight wire runs longer than this are split into several resistors.
        #[arg(long, default_value_t = 25.0)]
        max_segment_um: f64,
        #[arg(long, default_value_t = 1_500_000)]
        max_rc_nodes: usize,
        #[arg(long, default_value_t = 4_000_000)]
        max_coupling_caps: usize,
        /// Resistors + nodes + 2 x couplings (hard ceiling 8x the default).
        #[arg(long, default_value_t = 6_000_000)]
        max_rc_elements: usize,
        #[arg(long, default_value_t = 2_000_000_000)]
        max_extract_work: usize,
        /// Candidate shapes per wire run (scratch 2,048 B each; ceiling
        /// rustroad_core::extract::MAX_CANDIDATES_CEILING = 384 MiB of scratch).
        #[arg(long, default_value_t = 65_536)]
        max_extract_candidates: usize,
        /// Accepted for compatibility (1..=16); no effect. Strips are
        /// computed on the global --threads pool.
        #[arg(long, default_value_t = 1)]
        extract_query_workers: usize,
        /// Accepted for compatibility (1..=64); no effect.
        #[arg(long, default_value_t = 8)]
        extract_query_batch_runs: usize,
        /// Accepted for compatibility (1..=64 MiB); no effect. Parallel strip
        /// scratch is admitted against --extract-memory-mib.
        #[arg(long, default_value_t = 32)]
        extract_query_scratch_mib: u64,
        /// Test knob: strip units per parallel chunk (0 = default of 64); a
        /// non-zero value also forces chunks on one thread. Output is
        /// identical for every value.
        #[arg(long, default_value_t = 0, hide = true)]
        extract_tile_units: usize,
        /// Couplings below this value (fF) become ground capacitance at both
        /// nodes; 0 keeps every coupling capacitor.
        #[arg(long, default_value_t = 0.0)]
        min_coupling_ff: f64,
    },
    /// Write the linked connectivity/LEF geometry snapshot as JSON.
    ExportConnectivity,
    /// Write a deterministic hierarchical GDSII stream (read-only; HEAD unchanged).
    ExportGds {
        /// PDK standard-cell GDS; used structures are copied byte-identically.
        #[arg(long)]
        cell_gds: PathBuf,
        /// Per-PDK layer map profile (schema rustroad.gds-layer-map.v1).
        #[arg(long)]
        layer_map: PathBuf,
        /// Destination file, outside the workspace; written atomically.
        #[arg(long)]
        out: PathBuf,
        /// Cell LEF override for the FOREIGN check; must match the imported sha256.
        #[arg(long)]
        cell_lef: Option<PathBuf>,
        #[arg(long, default_value_t = rustroad_workspace::gds::DEFAULT_MAX_OUTPUT_BYTES)]
        max_gds_bytes: u64,
        #[arg(long, default_value_t = rustroad_workspace::gds::DEFAULT_MAX_OUTPUT_RECORDS)]
        max_gds_records: u64,
        /// Top-level net metal: `off` (default) writes one rectangle per
        /// routed run and patch (the DEF view), `rectangles` each net's metal
        /// per GDS layer as maximal non-overlapping rectangles, `polygons` as
        /// one polygon per hole-free piece. The metal is identical.
        #[arg(long, default_value = rustroad_workspace::gds::DEFAULT_MERGE.name())]
        merge_shapes: String,
        /// Vias: `cells` (default) writes one structure per used fixed via
        /// and one SREF per via; `flat` writes each via's LEF shapes into the
        /// top cell with its net's metal. `--merge-shapes rectangles --vias
        /// flat` is the cheapest stream for DRC/LVS engines; the defaults
        /// keep the structure the verification harnesses inspect.
        #[arg(long, default_value = rustroad_workspace::gds::DEFAULT_VIAS.name())]
        vias: String,
    },
    /// Inspect pinned external tools and PDK files; readiness is not signoff.
    FlowCheck {
        #[arg(long)]
        manifest: PathBuf,
    },
    /// Plan and apply hold-fix delay cells on a mapped netlist from RustSTA
    /// hold_fix/endpoints reports (files only; no RustROAD workspace is read or
    /// written). Reports are bound to --timed-netlist through the revision
    /// record of the STA workspace they name (read under a shared lock: its
    /// netlist source must have the xxh3-64 of --timed-netlist); stale reports
    /// fail STALE_REPORT, an unreadable record REPORT_PROVENANCE.
    HoldEco {
        #[command(flatten)]
        budget: EcoBudgetArgs,
        /// Flat mapped Verilog netlist to edit (never overwritten).
        #[arg(long)]
        netlist: PathBuf,
        /// The netlist the timing engine imported for these reports (the
        /// post-CTS export of --netlist); --netlist must be refined by it and
        /// the reports' STA revision must record it as its netlist source.
        #[arg(long)]
        timed_netlist: PathBuf,
        /// SHA-256 recorded when --timed-netlist was handed to the timing engine.
        #[arg(long)]
        timed_netlist_sha256: Option<String>,
        /// Override of the profile's cell-LEF path (same SHA-256 required).
        #[arg(long)]
        cell_lef: Option<PathBuf>,
        /// Explicit `{master:{port:[msb,lsb]}}` metadata; no bracket-name guessing.
        #[arg(long)]
        cell_buses: Option<PathBuf>,
        /// `ruststa report --section hold_fix --target-margin M --limit 0` JSON (repeatable).
        #[arg(long = "hold-report", required = true)]
        hold_reports: Vec<PathBuf>,
        /// `ruststa report --section endpoints --corner C --limit 0` JSON (repeatable).
        #[arg(long = "setup-report", required = true)]
        setup_reports: Vec<PathBuf>,
        /// Liberty-derived profile, schema rustroad.delay-cells.v1.
        #[arg(long)]
        delay_cells: PathBuf,
        /// Corners whose hold slack must reach the target margin (repeatable).
        #[arg(long = "hold-corner", required = true)]
        hold_corners: Vec<String>,
        #[arg(long, default_value = "ss")]
        setup_corner: String,
        #[arg(long, default_value_t = 0.05)]
        target_margin_ns: f64,
        #[arg(long, default_value_t = 0.05)]
        setup_margin_ns: f64,
        #[arg(long, default_value_t = 4)]
        max_chain: usize,
        #[arg(long, default_value_t = 8)]
        max_total_chain: usize,
        #[arg(long, default_value_t = 4096)]
        max_sinks: usize,
        #[arg(long, default_value_t = 200_000)]
        max_combinations: usize,
        #[arg(long, default_value = "rr_eco_hold_")]
        prefix: String,
        /// `ruststa report --section pins --corner C --limit 0` JSON of the same
        /// revision (repeatable, one per setup corner; must cover
        /// --setup-corner). Enables path-aware placement: delay goes where every
        /// path through the point keeps its setup slack (a sink pin on the worst
        /// hold path, or every sink of one net, e.g. an input port).
        #[arg(long = "pins-report")]
        pins_reports: Vec<PathBuf>,
        /// Apply the feasible part and list the infeasible endpoints (status
        /// `partial`) instead of failing the whole plan.
        #[arg(long)]
        allow_partial: bool,
        /// Largest sink count of a net-level point (path-aware mode).
        #[arg(long, default_value_t = 8)]
        max_group_sinks: usize,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        plan_out: PathBuf,
    },
    /// Plan and apply antenna diodes for the violations of a check-antenna
    /// report on a mapped netlist (files only; no workspace is read or written).
    AntennaEco {
        #[command(flatten)]
        budget: EcoBudgetArgs,
        #[arg(long)]
        netlist: PathBuf,
        /// `rustroad check-antenna` JSON (schema rustroad.antenna-check.v1).
        #[arg(long)]
        antenna_report: PathBuf,
        /// Profile whose antenna_cells name the diode (rustroad.delay-cells.v1).
        #[arg(long)]
        delay_cells: PathBuf,
        #[arg(long)]
        cell: Option<String>,
        #[arg(long, default_value_t = 1)]
        min_diodes: usize,
        #[arg(long, default_value_t = 4)]
        max_diodes_per_net: usize,
        #[arg(long, default_value = "rr_eco_ant_")]
        prefix: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        plan_out: PathBuf,
        /// List violating nets that the netlist does not name (clock-tree and
        /// tie nets of the layout) as skipped instead of refusing the plan.
        #[arg(long)]
        skip_unknown_nets: bool,
    },
    /// Read-only native process-antenna check of the routed HEAD (JSON report).
    CheckAntenna {
        /// Apply built-in antenna rules (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, or aliases).
        #[arg(long)]
        pdk: Option<pdk::PdkChoice>,
        /// What-if shapes `[{net, layer, rect:[lx,ly,ux,uy]}]` in DBU merged into nets.
        #[arg(long)]
        extra_shapes: Option<PathBuf>,
        /// Optional PDK-pinned process-stage cut-area model.
        #[arg(long)]
        cut_area_model: Option<PathBuf>,
        /// Explicit bounded routed-net subset; omitted keeps the legacy complete report.
        #[arg(long)]
        selected_nets: Option<PathBuf>,
        #[arg(long, default_value_t = 200_000)]
        max_shapes_per_net: usize,
        #[arg(long, default_value_t = 2_000_000)]
        max_total_shapes: usize,
        #[arg(long, default_value_t = 200_000_000)]
        max_pair_checks: usize,
        #[arg(long, default_value_t = 4_000_000)]
        max_union_cells: usize,
        #[arg(long, default_value_t = 100_000)]
        max_rows: usize,
        /// Total process-stage and geometry-grid work budget.
        #[arg(long, default_value_t = 200_000_000)]
        max_work: usize,
        /// Fraction of each LEF limit kept as margin for the native verdict
        /// (default derived from the measured native-vs-deck under-read).
        #[arg(long, default_value_t = rustroad_workspace::antenna::DEFAULT_SAFETY_MARGIN)]
        safety_margin: f64,
        /// Also report every net as one conductor per layer (`whole_net_*`
        /// rows: all its metal on the layer over all its gate area, with all
        /// its diffusion), as a node-by-node check of a hierarchical
        /// extraction sees it. Layer jumpers do not lower these rows; a
        /// diode does.
        #[arg(long)]
        whole_net: bool,
    },
    /// [internal] Stream ordered selected checks while decoding and preparing HEAD once.
    CheckAntennaBatch {
        /// Bounded rustroad.antenna-check-batch.v1 plan, pinned to one revision.
        #[arg(long)]
        plan: PathBuf,
    },
    /// Close native process-antenna violations and publish one routed revision.
    CloseAntenna {
        #[arg(long)]
        base_rev: String,
        /// PDK antenna profile (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, or aliases). Inferred from the LEF if omitted.
        #[arg(long)]
        pdk: Option<pdk::PdkChoice>,
        #[arg(long)]
        routing_config: Option<PathBuf>,
        /// Override the built-in cut and sidewall calibration with a pinned JSON model.
        #[arg(long)]
        model: Option<PathBuf>,
        #[arg(long)]
        diode_cell: Option<String>,
        #[arg(long, default_value_t = 3)]
        max_rounds: usize,
        #[arg(long)]
        enable_via_offsets: bool,
        /// Revision-bound per-net electrical margins from timing analysis.
        #[arg(long)]
        drv_headroom: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        /// Optional DEF path to export immediately after antenna closure.
        #[arg(long)]
        out_def: Option<PathBuf>,
        /// Optional Verilog netlist path to export immediately after antenna closure.
        #[arg(long)]
        out_verilog: Option<PathBuf>,
    },
    /// [internal] Repair canonical antenna groups in one bounded, exclusively locked process.
    RepairAntennaGroups {
        #[arg(long)]
        base_rev: String,
        #[arg(long)]
        plan: PathBuf,
    },
    /// [internal] Try ranked short offsets for contacts of the pinned antenna cut model.
    RepairViaOffsets {
        #[arg(long)]
        base_rev: String,
        #[arg(long)]
        plan: PathBuf,
    },
    /// Diode-free antenna repair of HEAD: layer jumpers on the violating
    /// nets of the native check (new revision; netlist and placement kept).
    RepairAntenna {
        #[arg(long)]
        base_rev: String,
        /// Use one PDK-pinned cut-area model for initial and trial checks.
        #[arg(long)]
        cut_area_model: Option<PathBuf>,
        /// `check-antenna` report of --base-rev (same revision, margin and
        /// violated rows required; STALE_REPORT otherwise).
        #[arg(long)]
        antenna_report: Option<PathBuf>,
        /// New selected inventory with exact scope/limits/source binding and live memory cap.
        /// The row bound is inherited unless --max-antenna-rows explicitly matches it.
        #[arg(long, conflicts_with = "antenna_report", requires = "selected_nets")]
        selected_report: Option<PathBuf>,
        /// JSON array of routed, supported net names. Permits an explicit
        /// partial-route experiment; requires full independent revalidation.
        #[arg(long)]
        selected_nets: Option<PathBuf>,
        /// Antenna report rows; separate from the global placement-row --max-rows.
        #[arg(long)]
        max_antenna_rows: Option<usize>,
        #[arg(long, default_value_t = rustroad_workspace::antenna::DEFAULT_SAFETY_MARGIN)]
        safety_margin: f64,
        #[arg(long, default_value_t = 16)]
        max_jumpers_per_net: usize,
        #[arg(long, default_value_t = 4096)]
        max_jumpers: usize,
        /// Cut positions probed per straight run of the violating layer.
        #[arg(long, default_value_t = 512)]
        max_positions: usize,
        /// Legal candidates evaluated per jumper decision.
        #[arg(long, default_value_t = 32)]
        max_candidates: usize,
        /// Cumulative model work; also caps planner/validation comparisons.
        #[arg(long, default_value_t = 200_000_000)]
        max_work: usize,
        /// Optional lower cap on the jumper planner's own work; once spent,
        /// the remaining selected nets are reported unrepaired.
        #[arg(long)]
        max_planner_work: Option<usize>,
    },
    /// Lock track-aligned macro boundary pins against a placed DEF (files only).
    PinPlan {
        #[arg(long)]
        def: PathBuf,
        #[arg(long = "lef", required = true)]
        lefs: Vec<PathBuf>,
        #[arg(long = "macro")]
        master: String,
        #[arg(long = "abstract")]
        manifest: PathBuf,
        #[arg(long)]
        out_abstract: PathBuf,
        #[arg(long)]
        out_report: Option<PathBuf>,
    },
    /// Hierarchical dataflow-aware auto macro placement (files only).
    MacroPlace {
        #[arg(long)]
        tech_lef: PathBuf,
        #[arg(long)]
        cell_lef: PathBuf,
        #[arg(long = "macro-lef")]
        macro_lefs: Vec<PathBuf>,
        #[arg(long)]
        netlist: PathBuf,
        #[arg(long)]
        floorplan: PathBuf,
        #[arg(long)]
        physical_config: Option<PathBuf>,
        #[arg(long, default_value_t = 10.0)]
        halo_um: f64,
        #[arg(long, default_value_t = 20.0)]
        channel_um: f64,
        #[arg(long, default_value_t = 0.35)]
        peripheral_weight: f64,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long, default_value_t = 256)]
        max_clusters: usize,
        #[arg(long)]
        out_floorplan: PathBuf,
        #[arg(long)]
        out_physical_config: Option<PathBuf>,
        #[arg(long)]
        out_report: Option<PathBuf>,
    },
    /// Derive die/core/rows and a connectivity-aware I/O plan from cell area,
    /// utilization and aspect (files only; writes a floorplan and a physical
    /// configuration for import-pdk).
    Floorplan {
        #[arg(long)]
        tech_lef: PathBuf,
        #[arg(long)]
        cell_lef: PathBuf,
        #[arg(long)]
        netlist: PathBuf,
        /// Physical profile (tap/tie/filler/clock/I/O roles).
        #[arg(long)]
        physical_config: PathBuf,
        /// Routing profile (track pitches for I/O landing and snapping).
        #[arg(long)]
        routing_config: PathBuf,
        #[arg(long)]
        site: String,
        #[arg(long, default_value_t = 0.5)]
        utilization: f64,
        #[arg(long, default_value_t = 1.0)]
        aspect: f64,
        #[arg(long, default_value_t = 10.0)]
        margin_um: f64,
        #[arg(long)]
        clock_port: Option<String>,
        #[arg(long)]
        no_clock: bool,
        #[arg(long)]
        fixed_order: bool,
        #[arg(long)]
        out_floorplan: PathBuf,
        #[arg(long)]
        out_physical_config: PathBuf,
    },
    /// Apply a typed rustroad.eco-plan.v1 to a mapped netlist (files only).
    /// insert_buffer sinks must be cell-LEF INPUT pins.
    ApplyEco {
        #[command(flatten)]
        budget: EcoBudgetArgs,
        #[arg(long)]
        netlist: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        delay_cells: PathBuf,
        /// Override of the profile's cell-LEF path (same SHA-256 required).
        #[arg(long)]
        cell_lef: Option<PathBuf>,
        /// Explicit `{master:{port:[msb,lsb]}}` metadata, bound into the receipt.
        #[arg(long)]
        cell_buses: Option<PathBuf>,
        /// Sizing profile (scripts/build_sizing_profile.py); required for resize_cell
        #[arg(long)]
        sizing_profile: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Open the interactive P&R workbench (GPU desktop window; needs the `gui` feature).
    View(view_cmd::ViewArgs),
    /// Render a workspace revision or DEF to PNG / SVG with a `rusteda.v1` receipt.
    Render(view_cmd::RenderArgs),
    /// Benchmark GPU scene rendering (workspace revision or synthetic stress scene).
    Bench(view_cmd::BenchArgs),
    #[command(flatten)]
    Step(steps::StepCommand),
    #[command(flatten)]
    Layout(layout_commands::LayoutCommand),
}

fn emit(value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}

fn emit_diagnostic(value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    // A broken pipe/serialization failure after publication leaves a provisional
    // HEAD, not an accepted diagnostic. The outer actual receipt must show exit0.
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self
                .0
                .len()
                .checked_add(bytes.len())
                .is_none_or(|n| n > 64 << 10)
            {
                return Err(io::Error::other("diagnostic CLI receipt cap"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bounded(Vec::new());
    bytes.0.try_reserve_exact(64 << 10)?;
    serde_json::to_writer(&mut bytes, value)?;
    bytes.write_all(b"\n")?;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    output.write_all(&bytes.0)?;
    output.flush()?;
    Ok(())
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let ctx = RunContext {
        device: cli.device.into(),
        format: cli.format,
        quiet: cli.quiet,
        verbose: cli.verbose,
    };
    // Flow steps are file-only and open no workspace in this process.
    let cli = match cli.command {
        Command::Schema(args) => return args.run(ctx),
        Command::IrDrop(args) => {
            let limits = Limits {
                max_cells: cli.max_cells,
                max_rows: cli.max_rows,
                max_expansions: cli.max_expansions,
            };
            return args.run(cli.workspace.as_deref(), &limits, ctx);
        }
        Command::Pdn(args) => return args.run(ctx),
        Command::Step(step) => return steps::run(step),
        Command::Layout(command) => {
            let limits = Limits {
                max_cells: cli.max_cells,
                max_rows: cli.max_rows,
                max_expansions: cli.max_expansions,
            };
            return command.run(cli.workspace.as_deref(), &limits, cli.max_input_mib, ctx);
        }
        Command::View(args) => {
            let limits = Limits {
                max_cells: cli.max_cells,
                max_rows: cli.max_rows,
                max_expansions: cli.max_expansions,
            };
            return view_cmd::run_view(args, cli.workspace.as_deref(), &limits, ctx);
        }
        Command::Render(args) => {
            let limits = Limits {
                max_cells: cli.max_cells,
                max_rows: cli.max_rows,
                max_expansions: cli.max_expansions,
            };
            return view_cmd::run_render(args, cli.workspace.as_deref(), &limits, ctx);
        }
        Command::Bench(args) => {
            let limits = Limits {
                max_cells: cli.max_cells,
                max_rows: cli.max_rows,
                max_expansions: cli.max_expansions,
            };
            return view_cmd::run_bench(args, cli.workspace.as_deref(), &limits, ctx);
        }
        command => Cli { command, ..cli },
    };
    let max_input_mib = cli.max_input_mib.unwrap_or(16);
    let parser_limits = rustroad_formats::verilog::VerilogLimits {
        max_input_bytes: max_input_mib as usize * 1024 * 1024,
        max_tokens: (max_input_mib as usize * 1024 * 1024).clamp(2_000_000, 500_000_000),
        max_instances: cli.max_cells,
        max_connections: cli.max_pins,
        max_expr_nodes: cli.max_pins,
        max_nets: cli.max_nets,
        ..Default::default()
    };
    let connectivity_limits = rustroad_core::connectivity::ConnectivityLimits {
        max_instances: cli.max_cells,
        max_nets: cli.max_nets,
        max_pins: cli.max_pins,
        max_aliases: cli.max_aliases,
        ..Default::default()
    };
    let mut floor_limits = rustroad_workspace::floorplan::FloorplanLimits {
        verilog: parser_limits.clone(),
        connectivity: connectivity_limits.clone(),
        placement: rustroad_core::place::PlaceLimits {
            max_cells: cli.max_cells,
            max_pins: cli.max_pins,
            max_work: (cli.max_cells as u64)
                .saturating_mul(50_000)
                .max(20_000_000_000),
        },
        ..Default::default()
    };
    if max_input_mib > 16 || cli.max_cells > 250_000 {
        floor_limits.ties.max_work = (max_input_mib as usize * 1024 * 1024).saturating_mul(16);
    }
    // File-only ECO commands read netlists/reports and write new files; they
    // never open a workspace, so --workspace is not required for them.
    match &cli.command {
        Command::HoldEco {
            budget,
            netlist,
            timed_netlist,
            timed_netlist_sha256,
            cell_lef,
            cell_buses,
            hold_reports,
            setup_reports,
            delay_cells,
            hold_corners,
            setup_corner,
            target_margin_ns,
            setup_margin_ns,
            max_chain,
            max_total_chain,
            max_sinks,
            max_combinations,
            prefix,
            pins_reports,
            allow_partial,
            max_group_sinks,
            out,
            plan_out,
        } => {
            return emit(&rustroad_workspace::eco::plan_hold_with_limits(
                &rustroad_workspace::eco::HoldEcoRequest {
                    netlist: netlist.clone(),
                    hold_reports: hold_reports.clone(),
                    setup_reports: setup_reports.clone(),
                    profile: delay_cells.clone(),
                    hold_corners: hold_corners.clone(),
                    setup_corner: setup_corner.clone(),
                    target_margin_ns: *target_margin_ns,
                    setup_margin_ns: *setup_margin_ns,
                    max_chain: *max_chain,
                    max_total_chain: *max_total_chain,
                    max_sinks: *max_sinks,
                    max_combinations: *max_combinations,
                    prefix: prefix.clone(),
                    out: out.clone(),
                    plan_out: plan_out.clone(),
                    timed_netlist: timed_netlist.clone(),
                    timed_netlist_sha256: timed_netlist_sha256.clone(),
                    cell_lef: cell_lef.clone(),
                    cell_buses: cell_buses.clone(),
                    pins_reports: pins_reports.clone(),
                    allow_partial: *allow_partial,
                    max_group_sinks: *max_group_sinks,
                },
                &budget.limits(&parser_limits),
            )?);
        }
        Command::PinPlan {
            def,
            lefs,
            master,
            manifest,
            out_abstract,
            out_report,
        } => {
            use rustroad_workspace::pin_plan::{PinPlanRequest, pin_plan};
            let report = pin_plan(&PinPlanRequest {
                def: def.clone(),
                lefs: lefs.clone(),
                master: master.clone(),
                manifest: manifest.clone(),
                out_abstract: out_abstract.clone(),
                out_report: out_report.clone(),
            })?;
            if ctx.is_json(false) {
                return emit(&report);
            }
            println!(
                "{}: {} pins locked, HPWL {} -> {} DBU, {}",
                report.master,
                report.pins,
                report.hpwl_before_dbu,
                report.hpwl_after_dbu,
                report.interface_rev
            );
            return Ok(());
        }
        Command::MacroPlace {
            tech_lef,
            cell_lef,
            macro_lefs,
            netlist,
            floorplan,
            physical_config,
            halo_um,
            channel_um,
            peripheral_weight,
            seed,
            max_clusters,
            out_floorplan,
            out_physical_config,
            out_report,
        } => {
            let mp_limits = rustroad_workspace::macro_place::MacroPlaceWorkspaceLimits {
                verilog: parser_limits.clone(),
                connectivity: connectivity_limits.clone(),
                macro_place: rustroad_core::macro_place::MacroPlaceLimits {
                    max_cells: cli.max_cells.max(1_000_000),
                    max_nets: cli.max_nets.max(2_000_000),
                    max_pins: cli.max_pins.max(8_000_000),
                    ..Default::default()
                },
            };
            return emit(&rustroad_workspace::macro_place::macro_place(
                &rustroad_workspace::macro_place::MacroPlaceRequest {
                    tech_lef: tech_lef.clone(),
                    cell_lef: cell_lef.clone(),
                    macro_lefs: macro_lefs.clone(),
                    netlist: netlist.clone(),
                    floorplan: floorplan.clone(),
                    physical_config: physical_config.clone(),
                    halo_um: *halo_um,
                    channel_um: *channel_um,
                    peripheral_weight: *peripheral_weight,
                    seed: *seed,
                    max_clusters: *max_clusters,
                    out_floorplan: out_floorplan.clone(),
                    out_physical_config: out_physical_config.clone(),
                    out_report: out_report.clone(),
                },
                &mp_limits,
            )?);
        }
        Command::Floorplan {
            tech_lef,
            cell_lef,
            netlist,
            physical_config,
            routing_config,
            site,
            utilization,
            aspect,
            margin_um,
            clock_port,
            no_clock,
            fixed_order,
            out_floorplan,
            out_physical_config,
        } => {
            return emit(&rustroad_workspace::floorplan::floorplan_with_limits(
                &rustroad_workspace::floorplan::FloorplanRequest {
                    tech_lef: tech_lef.clone(),
                    cell_lef: cell_lef.clone(),
                    netlist: netlist.clone(),
                    physical_config: physical_config.clone(),
                    routing_config: routing_config.clone(),
                    site: site.clone(),
                    utilization: *utilization,
                    aspect: *aspect,
                    margin_um: *margin_um,
                    clock_port: clock_port.clone(),
                    no_clock: *no_clock,
                    fixed_order: *fixed_order,
                    out_floorplan: out_floorplan.clone(),
                    out_physical_config: out_physical_config.clone(),
                },
                &floor_limits,
            )?);
        }
        Command::ApplyEco {
            budget,
            netlist,
            plan,
            delay_cells,
            cell_lef,
            cell_buses,
            sizing_profile,
            out,
        } => {
            return emit(&rustroad_workspace::eco::apply_plan_with_options(
                netlist,
                plan,
                delay_cells,
                out,
                &rustroad_workspace::eco::ApplyOptions {
                    cell_lef: cell_lef.as_deref(),
                    sizing: sizing_profile.as_deref(),
                    cell_buses: cell_buses.as_deref(),
                },
                &budget.limits(&parser_limits),
            )?);
        }
        Command::AntennaEco {
            budget,
            netlist,
            antenna_report,
            delay_cells,
            cell,
            min_diodes,
            max_diodes_per_net,
            prefix,
            out,
            plan_out,
            skip_unknown_nets,
        } => {
            return emit(&rustroad_workspace::eco::plan_antenna_with_limits(
                &rustroad_workspace::eco::AntennaEcoRequest {
                    netlist: netlist.clone(),
                    report: antenna_report.clone(),
                    profile: delay_cells.clone(),
                    cell: cell.clone(),
                    min_diodes: *min_diodes,
                    max_diodes_per_net: *max_diodes_per_net,
                    prefix: prefix.clone(),
                    out: out.clone(),
                    plan_out: plan_out.clone(),
                    skip_unknown_nets: *skip_unknown_nets,
                },
                &budget.limits(&parser_limits),
            )?);
        }
        _ => {}
    }
    let workspace = cli
        .workspace
        .ok_or("MISSING_WORKSPACE: --workspace <dir> is required")?;
    let limits = Limits {
        max_cells: cli.max_cells,
        max_rows: cli.max_rows,
        max_expansions: cli.max_expansions,
    };
    let connection_limits = rustroad_core::connectivity::ConnectivityLimits {
        max_instances: cli.max_cells,
        max_nets: cli.max_nets,
        max_pins: cli.max_pins,
        max_aliases: cli.max_aliases,
        ..Default::default()
    };
    match cli.command {
        Command::Resize(args) => {
            args.run(&workspace, &limits, &connection_limits, &parser_limits, ctx)
        }
        Command::Init { base_rev, input } => {
            let design = rustroad_workspace::read_design(&input, &limits)?;
            emit(&rustroad_workspace::init(
                &workspace, &base_rev, design, &limits,
            )?)
        }
        Command::ImportPdk {
            base_rev,
            tech_lef,
            cell_lef,
            netlist,
            floorplan,
            physical_config,
        } => {
            let sources = rustroad_workspace::pdk::ImportSources {
                technology_lef: tech_lef,
                cell_lef,
                netlist,
                floorplan,
            };
            emit(&rustroad_workspace::pdk::import_pdk_bounded(
                &workspace,
                &base_rev,
                &sources,
                &limits,
                &connection_limits,
                physical_config.as_deref(),
                &parser_limits,
            )?)
        }
        Command::Place(PlaceArgs {
            base_rev,
            net_weights,
            seed,
            timing_sdc,
            timing_lib,
            timing_rc_profile,
            timing_alpha_milli,
        }) => {
            let mut feedback = timing_sdc
                .as_deref()
                .zip(timing_rc_profile.as_deref())
                .map(|(sdc, profile)| {
                    rustroad_resizer::placement::feedback(
                        sdc,
                        &timing_lib,
                        profile,
                        timing_alpha_milli.unwrap_or(1000),
                    )
                })
                .transpose()?;
            let summary = rustroad_workspace::place_with_feedback(
                &workspace,
                &base_rev,
                &limits,
                net_weights.as_deref(),
                seed.as_deref(),
                ctx.device,
                feedback.as_deref_mut(),
            )?;
            if ctx.is_verbose() {
                let device_note = summary
                    .placement
                    .as_ref()
                    .and_then(|p| p.electrostatic.as_ref())
                    .and_then(|e| e.compute_device.as_deref());
                match device_note {
                    Some(info) => {
                        let _ = writeln!(io::stderr().lock(), "[rustroad place] {info}");
                    }
                    None => {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "[rustroad place] device=cpu (requested={})",
                            ctx.device.name()
                        );
                    }
                }
            }
            emit(&summary)
        }
        Command::PlaceP1Diagnose {
            base_rev,
            out_workspace,
            out_base_rev,
        } => emit_diagnostic(&rustroad_workspace::placement_diagnostics::diagnose(
            &workspace,
            &base_rev,
            &out_workspace,
            &out_base_rev,
            &limits,
        )?),
        Command::ClockTree {
            base_rev,
            sdc,
            liberty,
            dont_use,
        } => emit(&rustroad_workspace::clock::synthesize_with_dont_use(
            &workspace,
            &base_rev,
            &limits,
            sdc.as_deref(),
            liberty.as_deref(),
            &dont_use,
        )?),
        Command::Route {
            base_rev,
            config,
            scope,
            prior_workspace,
            prior_rev,
            prior_diode_plan,
            preserve_prior_escapes,
            out_def,
            out_verilog,
        } => {
            let prior = prior_workspace
                .as_deref()
                .zip(prior_rev.as_deref())
                .map(|(w, r)| rustroad_workspace::routing::PriorSource {
                    workspace: w,
                    revision: r,
                });
            let report = rustroad_workspace::routing::route_eco_with_options(
                &workspace,
                &base_rev,
                &config,
                if scope == "clock" {
                    rustroad_workspace::routing::RouteScope::Clock
                } else {
                    rustroad_workspace::routing::RouteScope::All
                },
                prior.as_ref(),
                rustroad_workspace::routing::PriorDiodeOptions {
                    plan: prior_diode_plan.as_deref(),
                    preserve_escapes: preserve_prior_escapes,
                },
                &limits,
            )?;
            export_routed(
                &workspace,
                &limits,
                &parser_limits,
                out_def,
                out_verilog,
                routing_export_memory_mib(Some(config.as_path())),
                None,
            )?;
            emit(&report)
        }
        Command::ExportRoutes => {
            let snapshot = rustroad_workspace::read(&workspace, &limits)?;
            emit(
                snapshot
                    .metadata()
                    .physical
                    .as_ref()
                    .and_then(|p| p.routing.as_ref())
                    .ok_or("NO_ROUTING: route first")?,
            )
        }
        Command::AntennaInventory {
            max_inventory_nets,
            max_inventory_routed_ids,
            max_inventory_name_mib,
            max_inventory_route_mib,
            max_inventory_work,
            max_inventory_output_mib,
            inventory_memory_mib,
        } => {
            let report = rustroad_workspace::antenna::antenna_inventory(
                &workspace,
                &rustroad_workspace::antenna::InventoryBounds {
                    max_logical_nets: max_inventory_nets,
                    max_routed_ids: max_inventory_routed_ids,
                    max_name_bytes: (max_inventory_name_mib << 20) as usize,
                    max_route_bytes: max_inventory_route_mib << 20,
                    max_work: max_inventory_work,
                    max_output_bytes: (max_inventory_output_mib << 20) as usize,
                    memory_bytes: (inventory_memory_mib << 20) as usize,
                },
                &limits,
            )?;
            let stdout = io::stdout();
            let mut output = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
            report.write_json(&mut output)?;
            writeln!(output)?;
            output.flush()?;
            Ok(())
        }
        Command::ExportAccessTest { config } => {
            let stdout = io::stdout();
            let mut output = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
            rustroad_workspace::access_test::export_access_test(
                &workspace,
                &config,
                &limits,
                &mut output,
            )?;
            output.flush()?;
            Ok(())
        }
        Command::CleanupReplay { config, dump } => emit(
            &rustroad_workspace::routing::cleanup_replay(&workspace, &config, &dump, &limits)?,
        ),
        Command::ReplayRoute {
            config,
            snapshot,
            max_search_expansions,
            guide_bounds,
            probe_terminals,
            heuristic_weight,
            hard_search,
            probe_search_frontier,
            rebuild_spatial_index,
            allowed_victim,
            reconnect_victims,
            single_owner_repair_config,
            query_indices_config,
        } => {
            let query_indices = match query_indices_config {
                None => None,
                Some(path) => {
                    let mut data = Vec::new();
                    std::fs::File::open(path)?
                        .take(4097)
                        .read_to_end(&mut data)?;
                    if data.len() > 4096 {
                        return Err("INVALID_ARGUMENT: query policy exceeds4096bytes".into());
                    }
                    Some(serde_json::from_slice::<
                        rustroad_core::routing::QueryIndices,
                    >(&data)?)
                }
            };
            let single_owner_repair = match single_owner_repair_config {
                None => None,
                Some(path) => {
                    let mut data = Vec::new();
                    std::fs::File::open(path)?
                        .take(4097)
                        .read_to_end(&mut data)?;
                    if data.len() > 4096 {
                        return Err("INVALID_ARGUMENT: owner repair policy exceeds4096bytes".into());
                    }
                    Some(serde_json::from_slice::<
                        rustroad_core::routing::SingleOwnerRepairConfig,
                    >(&data)?)
                }
            };
            let guide = match guide_bounds.as_slice() {
                [] => None,
                &[lx, ly, ux, uy] => Some(rustroad_core::Rect { lx, ly, ux, uy }),
                _ => {
                    return Err(
                        "INVALID_ARGUMENT: guide bounds require four DBU coordinates".into(),
                    );
                }
            };
            emit(&rustroad_workspace::routing::replay_route(
                &workspace,
                &config,
                &snapshot,
                &rustroad_core::routing::ReplayOptions {
                    max_search_expansions,
                    guide_bounds: guide,
                    probe_terminals,
                    heuristic_weight,
                    hard_search,
                    probe_search_frontier,
                    rebuild_spatial_index,
                    allowed_victim,
                    reconnect_victims,
                    single_owner_repair,
                    query_indices,
                },
                &limits,
            )?)
        }
        Command::Inspect => {
            let snapshot = rustroad_workspace::read_with(
                &workspace,
                &limits,
                rustroad_workspace::ReadOptions { routes: false },
            )?;
            emit(&snapshot.summary())?;
            finish(snapshot)
        }
        Command::VerifyWorkspace {
            write_receipt: _,
            base_rev,
        } => emit(&rustroad_workspace::verify_workspace(
            &workspace,
            &limits,
            base_rev.as_deref(),
        )?),
        Command::ExportDef => {
            let snapshot = rustroad_workspace::read(&workspace, &limits)?;
            let stdout = io::stdout();
            let mut output = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
            snapshot.export_def(&mut output)?;
            output.flush()?;
            finish(snapshot)
        }
        Command::ExportPlacementSeed => {
            let snapshot = rustroad_workspace::read(&workspace, &limits)?;
            emit(&rustroad_workspace::placement_seed::from_snapshot(
                &snapshot,
            )?)
        }
        Command::ExportVerilog {
            include_power,
            max_output_mib,
            export_memory_mib,
            max_export_work,
        } => {
            let snapshot = rustroad_workspace::read_with(
                &workspace,
                &limits,
                rustroad_workspace::ReadOptions { routes: false },
            )?;
            let stdout = io::stdout();
            let mut output = io::BufWriter::with_capacity(256 * 1024, stdout.lock());
            let mut syntax = parser_limits.clone();
            syntax.max_input_bytes = usize::try_from(max_output_mib.saturating_mul(1 << 20))?;
            snapshot.export_verilog_bounded(
                if include_power {
                    rustroad_workspace::netlist_export::SupplyMode::Powered
                } else {
                    rustroad_workspace::netlist_export::SupplyMode::Logical
                },
                &rustroad_workspace::netlist_export::ExportLimits {
                    verilog: syntax,
                    memory_mib: export_memory_mib,
                    max_work: max_export_work,
                },
                &mut output,
            )?;
            output.flush()?;
            drop(output);
            finish(snapshot)
        }
        Command::ExportConnectivity => {
            let snapshot = rustroad_workspace::read(&workspace, &limits)?;
            let model = snapshot
                .connectivity()
                .ok_or("NO_CONNECTIVITY: import a mapped netlist first")?;
            emit(model)
        }
        Command::ExportGds {
            cell_gds,
            layer_map,
            out,
            cell_lef,
            max_gds_bytes,
            max_gds_records,
            merge_shapes,
            vias,
        } => {
            let mut options = rustroad_workspace::gds::ExportOptions::new(cell_gds, layer_map, out);
            options.cell_lef = cell_lef;
            options.max_output_bytes = max_gds_bytes;
            options.max_output_records = max_gds_records;
            options.merge = rustroad_workspace::gds_merge::MergeStyle::parse(&merge_shapes)?;
            options.vias = rustroad_workspace::gds::ViaStyle::parse(&vias)?;
            let snapshot = rustroad_workspace::read(&workspace, &limits)?;
            emit(&rustroad_workspace::gds::export_snapshot(
                &workspace, &snapshot, &options,
            )?)?;
            finish(snapshot)
        }
        Command::Extract {
            rc_profile,
            fills,
            corner,
            out,
            max_spef_mib,
            extract_memory_mib,
            max_extract_shapes,
            max_extract_bin_entries,
            max_virtual_shapes,
            max_instance_bin_entries,
            max_segment_um,
            max_rc_nodes,
            max_coupling_caps,
            max_rc_elements,
            max_extract_work,
            max_extract_candidates,
            extract_query_workers,
            extract_query_batch_runs,
            extract_query_scratch_mib,
            extract_tile_units,
            min_coupling_ff,
        } => {
            if !(max_segment_um.is_finite() && (0.1..=10_000.0).contains(&max_segment_um)) {
                return Err("INVALID_ARGUMENT: --max-segment-um must be within 0.1..=10000".into());
            }
            let extract_limits = rustroad_core::extract::ExtractLimits {
                memory_mib: extract_memory_mib,
                max_shapes: max_extract_shapes,
                max_bin_entries: max_extract_bin_entries,
                max_virtual_shapes,
                max_instance_bin_entries,
                max_nodes: max_rc_nodes,
                max_couplings: max_coupling_caps,
                max_elements: max_rc_elements,
                max_work: max_extract_work,
                max_candidates: max_extract_candidates,
                max_segment_length: 1, // converted after loading the locked snapshot
                query_workers: extract_query_workers,
                query_batch_runs: extract_query_batch_runs,
                query_scratch_mib: extract_query_scratch_mib,
                tile_units: extract_tile_units,
                min_coupling_pf: min_coupling_ff / 1000.0,
            };
            emit(&rustroad_workspace::extract::extract_with_segment_um(
                &workspace,
                &rustroad_workspace::extract::ExtractRequest {
                    profile: rc_profile,
                    fills,
                    corner,
                    out,
                    max_spef_bytes: max_spef_mib * 1024 * 1024,
                    limits: extract_limits,
                },
                &limits,
                max_segment_um,
            )?)
        }
        Command::FlowCheck { manifest } => {
            let _snapshot = rustroad_workspace::read(&workspace, &limits)?;
            emit(&rustroad_flow::assess_path(&manifest)?)
        }
        Command::CheckAntenna {
            pdk,
            extra_shapes,
            cut_area_model,
            selected_nets,
            max_shapes_per_net,
            max_total_shapes,
            max_pair_checks,
            max_union_cells,
            max_rows,
            max_work,
            safety_margin,
            whole_net,
        } => emit(&rustroad_workspace::antenna::check_antenna(
            &workspace,
            &rustroad_workspace::antenna::AntennaRequest {
                pdk: pdk.map(pdk::PdkChoice::into_antenna),
                extra_shapes,
                cut_area_model,
                selected_nets: selected_nets
                    .as_deref()
                    .map(rustroad_workspace::antenna::read_check_selection)
                    .transpose()?,
                max_shapes_per_net,
                max_total_shapes,
                max_pair_checks,
                max_union_cells,
                max_rows,
                max_work,
                safety_margin,
                whole_net,
            },
            &limits,
        )?),
        Command::CheckAntennaBatch { plan } => {
            let plan = rustroad_workspace::antenna::read_check_batch_plan(&plan)?;
            let stdout = io::stdout();
            rustroad_workspace::antenna::check_antenna_batch(
                &workspace,
                &plan,
                &limits,
                &mut stdout.lock(),
            )?;
            Ok(())
        }
        Command::CloseAntenna {
            base_rev,
            pdk,
            routing_config,
            model,
            diode_cell,
            max_rounds,
            enable_via_offsets,
            drv_headroom,
            json,
            out_def,
            out_verilog,
        } => {
            let export_mem_mib = routing_export_memory_mib(routing_config.as_deref());
            let report = rustroad_workspace::antenna::close_antenna(
                &workspace,
                &base_rev,
                &rustroad_workspace::antenna::CloseAntennaRequest {
                    pdk: pdk.map(pdk::PdkChoice::into_antenna),
                    routing_config,
                    model,
                    diode_cell,
                    max_rounds,
                    enable_via_offsets,
                    drv_headroom,
                    ..Default::default()
                },
                &limits,
            )?;
            export_routed(
                &workspace,
                &limits,
                &parser_limits,
                out_def,
                out_verilog,
                export_mem_mib,
                None,
            )?;
            if ctx.is_json(json) {
                emit(&report)
            } else if ctx.quiet {
                Ok(())
            } else {
                writeln!(
                    io::stdout().lock(),
                    "{} {} ({} → {} modeled violations, {} diodes, {} jumpers, {} offsets)",
                    report.status,
                    report.new_rev,
                    report.violations_before,
                    report.violations_after,
                    report.diodes_inserted,
                    report.metal_jumpers_applied,
                    report.via_offsets_applied,
                )?;
                Ok(())
            }
        }
        Command::RepairAntennaGroups { base_rev, plan } => {
            let plan = rustroad_workspace::antenna::read_group_repair_plan(&plan)?;
            emit(&rustroad_workspace::antenna::repair_antenna_groups(
                &workspace, &base_rev, &plan, &limits,
            )?)
        }
        Command::RepairViaOffsets { base_rev, plan } => {
            let plan = rustroad_workspace::antenna::read_via_offset_plan(&plan)?;
            emit(&rustroad_workspace::antenna::repair_via_offsets(
                &workspace, &base_rev, &plan, &limits,
            )?)
        }
        Command::RepairAntenna {
            base_rev,
            cut_area_model,
            antenna_report,
            selected_report,
            selected_nets,
            max_antenna_rows,
            safety_margin,
            max_jumpers_per_net,
            max_jumpers,
            max_positions,
            max_candidates,
            max_work,
            max_planner_work,
        } => emit(&rustroad_workspace::antenna::repair_antenna(
            &workspace,
            &base_rev,
            &rustroad_workspace::antenna::RepairRequest {
                antenna: rustroad_workspace::antenna::AntennaRequest {
                    cut_area_model,
                    safety_margin,
                    max_work,
                    ..Default::default()
                },
                report: antenna_report,
                selected_report,
                max_rows: max_antenna_rows,
                scope: selected_nets
                    .as_deref()
                    .map(rustroad_workspace::antenna::read_repair_selection)
                    .transpose()?
                    .unwrap_or_default(),
                max_jumpers_per_net,
                max_jumpers,
                jumper: rustroad_core::jumper::JumperLimits {
                    max_positions,
                    max_candidates,
                    ..Default::default()
                },
                max_planner_work,
            },
            &limits,
        )?),
        Command::HoldEco { .. }
        | Command::ApplyEco { .. }
        | Command::AntennaEco { .. }
        | Command::Floorplan { .. }
        | Command::PinPlan { .. }
        | Command::MacroPlace { .. }
        | Command::Schema(_)
        | Command::Pdn(_)
        | Command::IrDrop(_)
        | Command::Step(_)
        | Command::Layout(_)
        | Command::View(_)
        | Command::Render(_)
        | Command::Bench(_) => {
            unreachable!("file-only commands return before the workspace check")
        }
    }
}

/// End of a read-only command whose output is complete and flushed: the
/// snapshot's large owned IR is released by process exit instead of being
/// freed object by object (its shared lock closes with the process).
fn finish(snapshot: rustroad_workspace::Snapshot) -> Result<(), Box<dyn std::error::Error>> {
    io::stdout().lock().flush()?;
    std::mem::forget(snapshot);
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    rustroad_workspace::set_force_validate(cli.verify_workspace);
    let num_threads = if cli.threads == 0 {
        let avail = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2)
            .min(64);
        if matches!(&cli.command, Command::PlaceP1Diagnose { .. }) {
            avail.min(4)
        } else {
            avail
        }
    } else {
        usize::from(cli.threads)
    };
    if matches!(&cli.command, Command::PlaceP1Diagnose { .. }) && num_threads > 4 {
        let _ = writeln!(
            io::stderr().lock(),
            "{}",
            serde_json::json!({"status":"error","code":"BUDGET_EXCEEDED","message":"diagnostic supports at most four numerical pool threads"})
        );
        std::process::exit(2);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build();
    // The GUI event loop must own the process main thread (winit / macOS AppKit), so `view`
    // runs outside the rayon pool; every other command is unchanged.
    let outcome = match pool {
        Ok(_) if matches!(&cli.command, Command::View(_)) => run(cli).map_err(|e| e.to_string()),
        Ok(pool) => pool.install(|| run(cli).map_err(|e| e.to_string())),
        Err(error) => Err(error.to_string()),
    };
    if let Err(message) = outcome {
        let code = message
            .split(':')
            .next()
            .filter(|s| s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
            .unwrap_or("RUSTROAD_ERROR");
        let _ = writeln!(
            io::stderr().lock(),
            "{}",
            serde_json::json!({ "status": "error", "code": code, "message": message })
        );
        std::process::exit(2);
    }
}

/// Honor `track_router.memory_mib` (or top-level `memory_mib`) from the routing config JSON
/// for the post-route Verilog export (falling back to 2048 MiB when absent, clamped to `netlist_export` bounds).
fn export_routed(
    workspace: &std::path::Path,
    limits: &rustroad_core::Limits,
    parser_limits: &rustroad_formats::verilog::VerilogLimits,
    out_def: Option<PathBuf>,
    out_verilog: Option<PathBuf>,
    export_mem_mib: u64,
    expected: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if out_def.is_some() || out_verilog.is_some() {
        let snapshot = rustroad_workspace::read_with(
            workspace,
            limits,
            rustroad_workspace::ReadOptions {
                routes: out_def.is_some(),
            },
        )?;
        if expected.is_some_and(|r| r != snapshot.metadata().revision) {
            return Err("workspace changed before post-route export".into());
        }
        if let Some(path) = &out_def {
            let file = std::fs::File::create(path)?;
            let mut output = io::BufWriter::with_capacity(256 * 1024, file);
            snapshot.export_def(&mut output)?;
            output.flush()?;
        }
        if let Some(path) = &out_verilog {
            let file = std::fs::File::create(path)?;
            let mut output = io::BufWriter::with_capacity(256 * 1024, file);
            let mut syntax = parser_limits.clone();
            syntax.max_input_bytes = 256 * 1024 * 1024;
            snapshot.export_verilog_bounded(
                rustroad_workspace::netlist_export::SupplyMode::Logical,
                &rustroad_workspace::netlist_export::ExportLimits {
                    verilog: syntax,
                    memory_mib: export_mem_mib,
                    max_work: 50_000_000,
                },
                &mut output,
            )?;
            output.flush()?;
        }
    }
    Ok(())
}

fn routing_export_memory_mib(config_path: Option<&std::path::Path>) -> u64 {
    let from_cfg = config_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|txt| serde_json::from_str::<serde_json::Value>(&txt).ok())
        .and_then(|val| {
            val.get("track_router")
                .and_then(|tr| tr.get("memory_mib"))
                .and_then(serde_json::Value::as_u64)
                .or_else(|| val.get("memory_mib").and_then(serde_json::Value::as_u64))
        });
    from_cfg.unwrap_or(2048).clamp(512, 65536)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn routing_export_memory_mib_reads_nested_track_router_budget() {
        let dir = std::env::temp_dir().join(format!("rustroad_mem_cfg_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let nested = dir.join("nested.json");
        std::fs::write(&nested, r#"{"track_router":{"memory_mib":8192}}"#).unwrap();
        assert_eq!(routing_export_memory_mib(Some(&nested)), 8192);
        let top = dir.join("top.json");
        std::fs::write(&top, r#"{"memory_mib":4096}"#).unwrap();
        assert_eq!(routing_export_memory_mib(Some(&top)), 4096);
        assert_eq!(routing_export_memory_mib(None), 2048);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receipt_writes_require_an_explicit_base_revision() {
        let base = ["rustroad", "--workspace", "demo", "verify-workspace"];
        assert!(Cli::try_parse_from(base).is_ok());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--write-receipt"])).is_err());
        assert!(Cli::try_parse_from(base.into_iter().chain(["--base-rev", "rev1"])).is_err());
        assert!(
            Cli::try_parse_from(
                base.into_iter()
                    .chain(["--write-receipt", "--base-rev", "rev1"])
            )
            .is_ok()
        );
    }

    #[test]
    fn diagnostic_output_base_reaches_workspace_conflict_before_source_loading() {
        // Three HEAD-only outputs <128B plus a two-thread local pool. This
        // exercises CLI dispatch/error variants, not geometry or a PDK oracle.
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Temp(std::env::temp_dir().join(format!(
            "rustroad-p1-output-base-{}-{stamp}",
            std::process::id()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        for (name, head, base, prefix) in [
            (
                "mismatch",
                b"rev7\n".as_slice(),
                "empty",
                "REVISION_CONFLICT:",
            ),
            ("matching", b"rev7\n", "rev7", "INVALID_WORKSPACE:"),
            ("invalid", b"rev07\n", "empty", "INVALID_WORKSPACE:"),
        ] {
            let output = root.0.join(name);
            std::fs::create_dir(&output).unwrap();
            std::fs::write(output.join("HEAD"), head).unwrap();
            let mut permissions = std::fs::metadata(output.join("HEAD"))
                .unwrap()
                .permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(output.join("HEAD"), permissions).unwrap();
            let source = root.0.join("source-not-created");
            let cli = Cli::try_parse_from([
                "rustroad",
                "--workspace",
                source.to_str().unwrap(),
                "--threads",
                "2",
                "place-p1-diagnose",
                "--base-rev",
                "rev1",
                "--out-workspace",
                output.to_str().unwrap(),
                "--out-base-rev",
                base,
            ])
            .unwrap();
            let message = pool.install(|| run(cli).unwrap_err().to_string());
            assert!(message.starts_with(prefix), "{message}");
            if name == "matching" {
                assert!(message.contains("OUTPUT_NOT_FRESH"));
            }
            assert_eq!(std::fs::read(output.join("HEAD")).unwrap(), head);
            assert_eq!(std::fs::read_dir(&output).unwrap().count(), 1);
            assert!(!source.exists());
        }
    }
    #[test]
    fn cts_and_resize_accept_repeated_and_comma_separated_dont_use() {
        for command in ["resize", "clock-tree", "cts"] {
            let mut args = vec![
                "rustroad",
                command,
                "--base-rev",
                "rev1",
                "--dont-use",
                "*probe*,*_lp*",
                "--dont-use",
                "sg13g2_sighold",
            ];
            if command == "resize" {
                args.extend(["--lib", "tt=tt.lib", "--sdc", "top.sdc"]);
            }
            let parsed = Cli::command().try_get_matches_from(args).unwrap();
            let patterns = parsed
                .subcommand()
                .unwrap()
                .1
                .get_many::<String>("dont_use")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>();
            assert_eq!(patterns, ["*probe*", "*_lp*", "sg13g2_sighold"]);
        }
    }

    #[test]
    fn command_shape_accepts_workspace_after_subcommand() {
        Cli::command().debug_assert();
        assert!(
            Cli::try_parse_from([
                "rustroad",
                "init",
                "--workspace",
                "demo",
                "--base-rev",
                "rev0",
                "--input",
                "design.json"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["rustroad", "place", "--workspace", "demo"]).is_err());
        // Export is read-only: it takes no --base-rev and needs all three paths.
        assert!(
            Cli::try_parse_from([
                "rustroad",
                "export-gds",
                "--workspace",
                "w",
                "--cell-gds",
                "c.gds",
                "--layer-map",
                "m.json",
                "--out",
                "o.gds"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "rustroad",
                "export-gds",
                "--workspace",
                "w",
                "--cell-gds",
                "c.gds",
                "--out",
                "o.gds"
            ])
            .is_err()
        );
        assert!(run(Cli::try_parse_from(["rustroad", "inspect"]).unwrap()).is_err());
    }
    #[test]
    fn export_gds_styles_default_to_the_legacy_stream_and_reject_unknown_values() {
        let export = |extra: &[&str]| {
            let mut argv = vec![
                "rustroad",
                "export-gds",
                "--workspace",
                "rustroad-export-style-test-workspace-not-created",
                "--cell-gds",
                "c.gds",
                "--layer-map",
                "m.json",
                "--out",
                "o.gds",
            ];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv).unwrap()
        };
        match export(&[]).command {
            Command::ExportGds {
                merge_shapes, vias, ..
            } => assert_eq!((merge_shapes.as_str(), vias.as_str()), ("off", "cells")),
            _ => panic!("export-gds"),
        }
        match export(&["--merge-shapes", "rectangles", "--vias", "flat"]).command {
            Command::ExportGds {
                merge_shapes, vias, ..
            } => assert_eq!(
                (merge_shapes.as_str(), vias.as_str()),
                ("rectangles", "flat")
            ),
            _ => panic!("export-gds"),
        }
        // Unknown styles fail with their coded error before any file is read.
        for (extra, code) in [
            (["--merge-shapes", "triangles"], "GDS_MERGE_STYLE:"),
            (["--vias", "tiles"], "GDS_VIA_STYLE:"),
        ] {
            let message = run(export(&extra)).unwrap_err().to_string();
            assert!(message.starts_with(code), "{message}");
        }
    }

    #[test]
    fn cli_version_name_global_flags_and_help_organization() {
        let mut cmd = Cli::command();
        assert_eq!(cmd.get_name(), "rustroad");
        let version = cmd.render_version();
        assert!(
            version.starts_with("rustroad "),
            "unexpected version string: {version}"
        );
        assert!(
            !version.starts_with("rustroad-cli"),
            "binary name leaked crate name: {version}"
        );

        let help = cmd.render_long_help().to_string();
        assert!(help.contains("Resource Limits"), "{help}");
        assert!(help.contains("Quick Start"), "{help}");
        assert!(help.contains("schema"), "{help}");
        assert!(help.contains("--device"), "{help}");
        assert!(help.contains("--format"), "{help}");
        assert!(help.contains("-w, --workspace"), "{help}");
        assert!(help.contains("-q, --quiet"), "{help}");
        assert!(help.contains("-v, --verbose"), "{help}");
        assert!(
            !help.contains("(not global optimization)"),
            "outdated place description still present:\n{help}"
        );
        assert!(!help.contains("place-p1-diagnose"), "{help}");
        assert!(!help.contains("cleanup-replay"), "{help}");
        assert!(!help.contains("replay-route"), "{help}");

        // Global short/long flags work before or after subcommands.
        let parsed = Cli::try_parse_from([
            "rustroad",
            "-w",
            "demo_ws",
            "--device",
            "METAL",
            "--format",
            "json",
            "-v",
            "--threads",
            "0",
            "inspect",
        ])
        .unwrap();
        assert_eq!(
            parsed.workspace.as_deref(),
            Some(std::path::Path::new("demo_ws"))
        );
        assert_eq!(DeviceChoice::from(parsed.device), DeviceChoice::Metal);
        assert_eq!(parsed.format, OutputFormat::Json);
        assert!(parsed.verbose);
        assert!(!parsed.quiet);
        assert_eq!(parsed.threads, 0);

        // -q and -v conflict.
        assert!(Cli::try_parse_from(["rustroad", "-q", "-v", "inspect"]).is_err());

        // All device values parse.
        for (raw, expected) in [
            ("cpu", DeviceChoice::Cpu),
            ("gpu", DeviceChoice::Gpu),
            ("auto", DeviceChoice::Auto),
            ("metal", DeviceChoice::Metal),
            ("cuda", DeviceChoice::Cuda),
        ] {
            let cli = Cli::try_parse_from(["rustroad", "--device", raw, "inspect"]).unwrap();
            assert_eq!(DeviceChoice::from(cli.device), expected);
        }

        // Schema subcommand parses all four kinds without --workspace.
        for kind in ["floorplan", "physical-config", "routing-config", "pdn-spec"] {
            assert!(Cli::try_parse_from(["rustroad", "schema", kind]).is_ok());
            assert!(Cli::try_parse_from(["rustroad", "schema", kind, "--json"]).is_ok());
        }
    }

    #[test]
    fn unified_pdk_aliases_parse_across_subcommands() {
        for alias in [
            "ihp-sg13g2",
            "sg13g2",
            "ihp",
            "sky130A",
            "sky130",
            "sky130a",
            "gf180mcuD",
            "gf180",
            "gf180mcud",
            "gf180mcu-d",
        ] {
            assert!(
                Cli::try_parse_from([
                    "rustroad",
                    "-w",
                    "ws",
                    "ir-drop",
                    "--pdk",
                    alias,
                    "--vdd",
                    "1.2",
                    "--uniform-power-w",
                    "0.01"
                ])
                .is_ok(),
                "ir-drop failed on --pdk {alias}"
            );
            assert!(
                Cli::try_parse_from(["rustroad", "-w", "ws", "check-antenna", "--pdk", alias])
                    .is_ok(),
                "check-antenna failed on --pdk {alias}"
            );
            assert!(
                Cli::try_parse_from([
                    "rustroad",
                    "-w",
                    "ws",
                    "close-antenna",
                    "--base-rev",
                    "rev1",
                    "--pdk",
                    alias
                ])
                .is_ok(),
                "close-antenna failed on --pdk {alias}"
            );
            assert!(
                Cli::try_parse_from([
                    "rustroad",
                    "check-latchup",
                    "--gds",
                    "a.gds",
                    "--pdk",
                    alias
                ])
                .is_ok(),
                "check-latchup failed on --pdk {alias}"
            );
            assert!(
                Cli::try_parse_from([
                    "rustroad",
                    "rc-profile",
                    "--pdk",
                    alias,
                    "--corner",
                    "nom",
                    "--pdk-root",
                    "root",
                    "--out",
                    "rc.json"
                ])
                .is_ok(),
                "rc-profile failed on --pdk {alias}"
            );
        }
    }
}
