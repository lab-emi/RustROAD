// SPDX-License-Identifier: Apache-2.0
use crate::RunContext;
use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use rustroad_resizer::{Operations, Phase, Request, ResizerLimits, WireRates};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(long)]
    base_rev: String,
    /// Export the final routed revision after checked master swaps.
    #[arg(long)]
    out_def: Option<PathBuf>,
    #[arg(long)]
    out_verilog: Option<PathBuf>,
    /// Prohibited cells. Repeat or comma-separate names and * or ? globs.
    #[arg(long, value_delimiter = ',')]
    dont_use: Vec<String>,
    /// Liberty file as CORNER=PATH. Repeat for multiple libraries or corners.
    #[arg(long = "lib", required = true, value_parser = library)]
    libraries: Vec<(String, PathBuf)>,
    #[arg(long)]
    sdc: PathBuf,
    /// PDK layer resistance and ground capacitance calibration.
    #[arg(long, conflicts_with_all = ["wire_r_per_um", "wire_c_per_um"])]
    rc_profile: Option<PathBuf>,
    /// Wire resistance in ohms per micron.
    #[arg(long, requires = "wire_c_per_um")]
    wire_r_per_um: Option<f64>,
    /// Wire capacitance in pF per micron.
    #[arg(long, requires = "wire_r_per_um")]
    wire_c_per_um: Option<f64>,
    /// Long-wire guard capacitance in fF per micron.
    #[arg(long, default_value_t = ResizerLimits::default().long_wire_cap_ff_per_um)]
    long_wire_cap_ff_per_um: f64,
    /// Fraction of the SDC max transition to target before routing (0,1].
    #[arg(long, default_value_t = 1.0)]
    slew_derate: f64,
    /// Maximum number of inserted stages on a source-to-sink path.
    #[arg(long, default_value_t = ResizerLimits::default().max_depth)]
    max_depth: usize,
    /// Seeded detailed placement passes before the final timing update.
    #[arg(long, default_value_t = 0)]
    post_resize_detail_passes: usize,
    /// Track routing configuration for local buffer pin escape checks.
    #[arg(long)]
    routing_config: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "post-place")]
    phase: PhaseArg,
    #[arg(long)]
    repair_drv: bool,
    #[arg(long)]
    repair_setup: bool,
    #[arg(long)]
    repair_hold: bool,
    #[arg(long)]
    recover_area: bool,
    /// Flat JSON mapping net names to transitions per cycle. Enables pre-route area recovery.
    #[arg(long)]
    activity: Option<PathBuf>,
    #[arg(long)]
    useful_skew: bool,
    #[arg(long, default_value_t = 20)]
    max_iterations: usize,
    /// Number of distinct timing endpoints considered in one iteration.
    #[arg(long, default_value_t = ResizerLimits::default().max_critical_paths)]
    max_critical_paths: usize,
    /// Bound both single-move attempts and the size of independent hold batches.
    #[arg(long, default_value_t = ResizerLimits::default().max_candidates_per_pass)]
    max_candidates_per_pass: usize,
    #[arg(long, default_value_t = 85.0)]
    max_density_pct: f64,
    /// Pre-route setup headroom in ns. Does not change the SDC or reported slacks.
    #[arg(long, default_value_t = 0.0)]
    setup_margin_ns: f64,
    #[arg(long, default_value_t = 0.05)]
    hold_margin_ns: f64,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PhaseArg {
    #[value(name = "post-place")]
    Place,
    #[value(name = "post-cts")]
    Cts,
    #[value(name = "post-grt")]
    Grt,
    #[value(name = "post-route")]
    Route,
}

fn library(arg: &str) -> Result<(String, PathBuf), String> {
    let (corner, path) = arg.split_once('=').ok_or("expected CORNER=PATH")?;
    if corner.is_empty() || path.is_empty() {
        return Err("expected a nonempty corner and path".into());
    }
    Ok((corner.to_owned(), PathBuf::from(path)))
}

fn read_activity(path: &Path) -> Result<rustroad_resizer::Activity, String> {
    use std::io::Read;
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let error = |e: String| format!("--activity '{}': {e}", path.display());
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| error(e.to_string()))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(error("file exceeds 64 MiB".into()));
    }
    serde_json::from_slice(&bytes).map_err(|e| error(e.to_string()))
}

impl Args {
    pub(crate) fn run(
        self,
        workspace: &Path,
        placement: &Limits,
        connectivity: &ConnectivityLimits,
        parser_limits: &rustroad_formats::verilog::VerilogLimits,
        ctx: RunContext,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if ctx.is_verbose() {
            let _ = writeln!(
                io::stderr().lock(),
                "[rustroad resize] compute device requested={}",
                ctx.device.name()
            );
        }
        if (self.out_def.is_some() || self.out_verilog.is_some())
            && !matches!(self.phase, PhaseArg::Route)
        {
            return Err("routed exports require --phase post-route".into());
        }
        let base_rev = if self.base_rev == "HEAD" && matches!(self.phase, PhaseArg::Route) {
            rustroad_workspace::head_revision(workspace)?
        } else {
            self.base_rev
        };
        let mut liberty: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (corner, path) in self.libraries {
            liberty.entry(corner).or_default().push(path);
        }
        let mut operations = if self.repair_drv
            || self.repair_setup
            || self.repair_hold
            || self.recover_area
            || self.useful_skew
        {
            Operations {
                repair_drv: self.repair_drv,
                repair_setup: self.repair_setup,
                repair_hold: self.repair_hold,
                recover_area: self.recover_area,
                useful_skew: self.useful_skew,
            }
        } else {
            Operations::default()
        };
        let activity = self.activity.as_deref().map(read_activity).transpose()?;
        operations.recover_area |= activity.is_some();
        let report = rustroad_resizer::resize_with_device(
            workspace,
            &Request {
                base_rev,
                activity,
                dont_use: self.dont_use,
                liberty,
                sdc: self.sdc,
                rc_profile: self.rc_profile,
                wire_rates: self.wire_r_per_um.zip(self.wire_c_per_um).map(
                    |(ohm_per_um, pf_per_um)| WireRates {
                        ohm_per_um,
                        pf_per_um,
                    },
                ),
                phase: match self.phase {
                    PhaseArg::Place => Phase::PostPlace,
                    PhaseArg::Cts => Phase::PostCts,
                    PhaseArg::Grt => Phase::PostGrt,
                    PhaseArg::Route => Phase::PostRoute,
                },
                operations,
                limits: ResizerLimits {
                    max_iterations: self.max_iterations,
                    max_critical_paths: self.max_critical_paths,
                    max_candidates_per_pass: self.max_candidates_per_pass,
                    max_depth: self.max_depth,
                    post_resize_detail_passes: self.post_resize_detail_passes,
                    routing_config: self
                        .routing_config
                        .as_deref()
                        .map(rustroad_workspace::resize::read_routing_config)
                        .transpose()?,
                    long_wire_cap_ff_per_um: self.long_wire_cap_ff_per_um,
                    slew_derate: self.slew_derate,
                    max_density_pct: self.max_density_pct,
                    setup_margin_ns: self.setup_margin_ns,
                    hold_margin_ns: self.hold_margin_ns,
                    ..ResizerLimits::default()
                },
            },
            placement,
            connectivity,
            ctx.device,
        )?;
        if self.out_def.is_some() || self.out_verilog.is_some() {
            crate::export_routed(
                workspace,
                placement,
                parser_limits,
                self.out_def,
                self.out_verilog,
                crate::routing_export_memory_mib(self.routing_config.as_deref()),
                Some(&report.new_rev),
            )?;
        }
        if ctx.is_json(self.json) {
            return crate::emit(&report);
        }
        if ctx.quiet {
            return Ok(());
        }
        let mut output = io::stdout().lock();
        writeln!(
            output,
            "Committed {} from {} in {:.1} ms",
            report.new_rev, report.base_rev, report.wall_ms
        )?;
        for (before, after) in report.before.iter().zip(&report.after) {
            writeln!(
                output,
                "{}  WNS {} → {} ns  TNS {:.3} → {:.3} ns  hold violations {} → {}  DRVs {}/{}/{} → {}/{}/{}",
                after.corner,
                slack(before.wns_ns),
                slack(after.wns_ns),
                before.tns_ns,
                after.tns_ns,
                before.hold_violations,
                after.hold_violations,
                before.drvs.slew,
                before.drvs.cap,
                before.drvs.fanout,
                after.drvs.slew,
                after.drvs.cap,
                after.drvs.fanout,
            )?;
        }
        Ok(())
    }
}

fn slack(s: Option<f64>) -> String {
    s.map_or_else(|| "n/a".to_owned(), |ns| format!("{ns:.3}"))
}
