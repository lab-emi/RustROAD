// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

use crate::RunContext;
use crate::pdk::PdkChoice;
use clap::{Args, Subcommand, ValueEnum};
use rustroad_core::Limits;
use rustroad_workspace::geometry::ResourceLimits;
use rustroad_workspace::latchup_density::{
    DensityRequest, LatchupPdk, LatchupRequest, UtilizationRequest, check_density, check_latchup,
    check_utilization,
};
use rustroad_workspace::lef_export::{MacroAntennaRequest, check_macro_antenna, export_lef};
use rustroad_workspace::metal_fill::{BelowTarget, FillRequest, metal_fill};
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum LayoutCommand {
    /// Export a placed or routed workspace as a LEF 5.8 block abstract.
    ExportLef {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Check antenna gate/diffusion area declarations on block macro inputs.
    CheckMacroAntenna {
        #[arg(long = "lef", num_args = 1..)]
        lefs: Vec<PathBuf>,
        #[arg(long)]
        design_lef: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Insert deterministic floating dummy metal tiles into a GDS.
    MetalFill(FillArgs),
    /// Certify contacted-tie coverage of well and substrate diffusion.
    CheckLatchup(LatchupArgs),
    /// Check final placed-cell utilization or sliding-window GDS metal density.
    CheckDensity(DensityArgs),
}

#[derive(Args)]
pub(crate) struct FillArgs {
    #[arg(long)]
    input_gds: PathBuf,
    #[arg(long)]
    rules: PathBuf,
    #[arg(long)]
    output_gds: PathBuf,
    #[arg(long)]
    input_def: Option<PathBuf>,
    #[arg(long = "macro-lef", num_args = 1..)]
    macro_lefs: Vec<PathBuf>,
    #[arg(long)]
    out_def_fills: Option<PathBuf>,
    /// Also merge the fill section into a new copy of the input DEF.
    #[arg(long, requires = "input_def")]
    out_filled_def: Option<PathBuf>,
    #[arg(long)]
    top: Option<String>,
    #[arg(long, value_enum, default_value_t = TargetMode::Refuse)]
    below_target: TargetMode,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum TargetMode {
    Refuse,
    Emit,
}

#[derive(Args)]
pub(crate) struct LatchupArgs {
    #[arg(long)]
    gds: PathBuf,
    /// Built-in PDK latchup rules (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, or aliases).
    #[arg(long, conflicts_with = "rules")]
    pdk: Option<PdkChoice>,
    #[arg(long)]
    rules: Option<PathBuf>,
    #[arg(long)]
    top: Option<String>,
    #[arg(long = "exclude-cell", num_args = 1..)]
    exclude_cells: Vec<String>,
    #[arg(long)]
    max_distance_dbu: Option<i64>,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub(crate) struct DensityArgs {
    #[arg(long, value_enum)]
    mode: DensityMode,
    #[arg(
        long = "def",
        visible_alias = "input-def",
        required_if_eq("mode", "utilization")
    )]
    def: Option<PathBuf>,
    #[arg(long = "lef", num_args = 1.., required_if_eq("mode", "utilization"))]
    lefs: Vec<PathBuf>,
    #[arg(
        long,
        visible_alias = "floorplan-json",
        required_if_eq("mode", "utilization")
    )]
    floorplan: Option<PathBuf>,
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=95), required_if_eq("mode", "utilization"))]
    max_percent: Option<u8>,
    #[arg(long, required_if_eq("mode", "gds-window"))]
    gds: Option<PathBuf>,
    #[arg(long, required_if_eq("mode", "gds-window"))]
    rules: Option<PathBuf>,
    /// Square window size or width and height in GDS DBU.
    #[arg(long, num_args = 1..=2, value_delimiter = ',')]
    window_dbu: Vec<i64>,
    /// Square step or x and y steps in GDS DBU.
    #[arg(long, num_args = 1..=2, value_delimiter = ',')]
    step_dbu: Vec<i64>,
    #[arg(long)]
    top: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum DensityMode {
    Utilization,
    GdsWindow,
}

impl LayoutCommand {
    pub(crate) fn run(
        self,
        workspace: Option<&Path>,
        ws_limits: &Limits,
        max_input_mib: Option<u64>,
        ctx: RunContext,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let limits = ResourceLimits::default();
        let force_json = ctx.is_json(false);
        match self {
            Self::ExportLef { out, json } => {
                let json = json || force_json;
                let workspace =
                    workspace.ok_or("MISSING_WORKSPACE: --workspace <dir> is required")?;
                let report = export_lef(workspace, &out, ws_limits, &limits)?;
                output(
                    json,
                    &report,
                    &format!(
                        "Exported {} pins and {} obstruction rectangles to {}",
                        report.pins,
                        report.obstruction_rectangles,
                        report.output.path.display()
                    ),
                )?;
                if !json && !report.missing_sidewall_thickness_layers.is_empty() {
                    writeln!(
                        io::stdout().lock(),
                        "LEF THICKNESS absent on {}",
                        report
                            .missing_sidewall_thickness_layers
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
                Ok(())
            }
            Self::CheckMacroAntenna {
                lefs,
                design_lef,
                json,
            } => {
                let json = json || force_json;
                let report = check_macro_antenna(
                    workspace,
                    &MacroAntennaRequest { lefs, design_lef },
                    ws_limits,
                    &limits,
                )?;
                if !json {
                    let mut stdout = io::stdout().lock();
                    writeln!(
                        stdout,
                        "Checked {} pins in {} block macros",
                        report.pins_checked, report.block_macros_checked
                    )?;
                    for pin in &report.missing_properties {
                        writeln!(
                            stdout,
                            "{} {}.{} has no gate or diffusion antenna area",
                            pin.source.display(),
                            pin.macro_name,
                            pin.pin
                        )?;
                    }
                } else {
                    crate::emit(&report)?;
                }
                verdict(
                    report.status,
                    "MACRO_ANTENNA_VIOLATIONS: gate or diffusion antenna area is missing",
                )
            }
            Self::MetalFill(args) => {
                let json = args.json || force_json;
                let mut limits = limits;
                if let Some(mib) = max_input_mib {
                    // A routed DEF can be much larger than its mapped Verilog.
                    // Bound flattened geometry independently of the text cap.
                    limits.max_text_bytes = mib << 20;
                    let factor = mib.div_ceil(64).clamp(1, 8) as usize;
                    limits.max_shapes *= factor;
                    limits.max_vertices *= factor;
                    limits.max_region_items *= factor;
                    limits.max_work *= factor;
                    limits.max_tiles_per_phase *= factor;
                    limits.max_output_tiles *= factor.min(4);
                    limits.max_output_bytes *= factor.min(4) as u64;
                    limits.max_output_records *= factor.min(4) as u64;
                }
                let report = metal_fill(
                    &FillRequest {
                        input_gds: args.input_gds,
                        rules: args.rules,
                        output_gds: args.output_gds,
                        input_def: args.input_def,
                        macro_lefs: args.macro_lefs,
                        out_def_fills: args.out_def_fills,
                        out_filled_def: args.out_filled_def,
                        top: args.top,
                        below_target: match args.below_target {
                            TargetMode::Refuse => BelowTarget::Refuse,
                            TargetMode::Emit => BelowTarget::Emit,
                        },
                    },
                    &limits,
                )?;
                if json {
                    crate::emit(&report)
                } else {
                    let mut stdout = io::stdout().lock();
                    writeln!(
                        stdout,
                        "Wrote {} (SHA-256 {})",
                        report.output.path.display(),
                        report.output.sha256
                    )?;
                    for layer in report.layers.values() {
                        let status = if layer.below_geometric_target {
                            " below target"
                        } else {
                            ""
                        };
                        writeln!(
                            stdout,
                            "{} {:.6}% after {} fill tiles{status}",
                            layer.name, layer.geometric_coverage_pct, layer.added_boxes
                        )?;
                    }
                    Ok(())
                }
            }
            Self::CheckLatchup(args) => {
                let json = args.json || force_json;
                let report = check_latchup(
                    &LatchupRequest {
                        gds: args.gds,
                        rules: args.rules,
                        top: args.top,
                        pdk: args
                            .pdk
                            .map_or(LatchupPdk::IhpSg13g2, PdkChoice::into_latchup),
                        exclude_cells: args.exclude_cells.into_iter().collect(),
                        max_distance_dbu: args.max_distance_dbu,
                    },
                    &limits,
                )?;
                output(
                    json,
                    &report,
                    &format!(
                        "LU.a {} and LU.b {} at {} DBU",
                        report.rules["LU.a"].status,
                        report.rules["LU.b"].status,
                        report.max_distance_dbu
                    ),
                )?;
                verdict(
                    report.status,
                    "LATCHUP_UNVERIFIED: contacted-tie coverage could not be certified",
                )
            }
            Self::CheckDensity(args) => {
                let mut limits = limits;
                if let Some(mib) = max_input_mib {
                    limits.max_text_bytes = mib << 20;
                }
                limits.max_instances = ws_limits.max_cells;
                args.run(&limits, force_json)
            }
        }
    }
}

impl DensityArgs {
    fn run(
        self,
        limits: &ResourceLimits,
        force_json: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let json = self.json || force_json;
        let status = match self.mode {
            DensityMode::Utilization => {
                if self.gds.is_some()
                    || self.rules.is_some()
                    || !self.window_dbu.is_empty()
                    || !self.step_dbu.is_empty()
                {
                    return Err(
                        "INVALID_ARGUMENT: GDS, rules, window and step require gds-window mode"
                            .into(),
                    );
                }
                let report = check_utilization(
                    &UtilizationRequest {
                        def: self.def.ok_or("missing --def")?,
                        lefs: self.lefs,
                        floorplan: self.floorplan.ok_or("missing --floorplan")?,
                        max_percent: self.max_percent.ok_or("missing --max-percent")?,
                        top: self.top,
                    },
                    limits,
                )?;
                output(
                    json,
                    &report,
                    &format!(
                        "Utilization {:.6}% with {}% maximum ({})",
                        report.final_nonfiller_utilization_percent,
                        report.max_percent,
                        report.status
                    ),
                )?;
                report.status
            }
            DensityMode::GdsWindow => {
                if self.def.is_some()
                    || !self.lefs.is_empty()
                    || self.floorplan.is_some()
                    || self.max_percent.is_some()
                {
                    return Err("INVALID_ARGUMENT: DEF, LEF, floorplan and max percent require utilization mode".into());
                }
                let report = check_density(
                    &DensityRequest {
                        gds: self.gds.ok_or("missing --gds")?,
                        rules: self.rules.ok_or("missing --rules")?,
                        window_dbu: axes(&self.window_dbu)?,
                        step_dbu: axes(&self.step_dbu)?,
                        top: self.top,
                    },
                    limits,
                )?;
                if json {
                    crate::emit(&report)?;
                } else {
                    let mut stdout = io::stdout().lock();
                    for (name, layer) in &report.layers {
                        let min = &layer.worst_min_window;
                        let max = &layer.worst_max_window;
                        writeln!(
                            stdout,
                            "{name} {} (whole die {:.6}%, min {:.6}% at {:?}, max {:.6}% at {:?})",
                            layer.status,
                            layer.whole_die.density_pct,
                            min.density_pct,
                            min.bbox_dbu,
                            max.density_pct,
                            max.bbox_dbu
                        )?;
                    }
                }
                report.status
            }
        };
        verdict(
            status,
            "DENSITY_VIOLATIONS: one or more density limits were breached",
        )
    }
}

fn axes(value: &[i64]) -> Result<Option<[i64; 2]>, Box<dyn std::error::Error>> {
    match *value {
        [] => Ok(None),
        [a] => Ok(Some([a, a])),
        [a, b] => Ok(Some([a, b])),
        _ => Err("window and step dimensions need one or two values".into()),
    }
}

fn output(
    json: bool,
    value: &impl Serialize,
    text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        crate::emit(value)
    } else {
        Ok(writeln!(io::stdout().lock(), "{text}")?)
    }
}

fn verdict(status: &str, message: &'static str) -> Result<(), Box<dyn std::error::Error>> {
    if status == "passed" {
        Ok(())
    } else {
        Err(message.into())
    }
}
