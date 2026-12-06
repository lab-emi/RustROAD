// SPDX-License-Identifier: Apache-2.0
use crate::RunContext;
use crate::pdk::PdkChoice;
use rusteda_compute::device::DeviceDecision;
use rustroad_ir::em::{EmViolation, check_em};
use rustroad_ir::loads::{
    PowerInput, Waveform, attach_power, read_power_rbin, read_voltage_sources,
};
use rustroad_ir::mesh::{
    MeshSpec, PdnMesh, Point, PowerGridViolations, extract_mesh, extract_workspace_pdn,
};
use rustroad_ir::overlay::build_overlay;
use rustroad_ir::solver::{IrSolverKind, TransientSolution, solve_with_device};
use rustroad_ir::tech::IrTech;
use rustroad_ir::{IrError, IrLimits, Result};
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("power").args(["power_rbin", "power_json", "uniform_power_w"])))]
#[command(group(clap::ArgGroup::new("tech_source").required(true).args(["tech", "pdk"])))]
pub(crate) struct Args {
    /// Standalone rustroad.pdn-mesh.v1 input, or use the placed workspace HEAD.
    #[arg(long)]
    mesh: Option<PathBuf>,
    /// Supply net (VDD or VSS aliases a workspace's configured nets).
    #[arg(long, default_value = "VDD")]
    net: String,
    /// Nominal supply voltage used to convert watts to amps.
    #[arg(long)]
    vdd: Option<f64>,
    /// PDK layer and cut resistance and EM rules JSON (`rustroad.ir-tech.v1`).
    #[arg(long, conflicts_with = "pdk")]
    tech: Option<PathBuf>,
    /// Built-in PDK IR-drop rules preset (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, or aliases).
    #[arg(long, conflicts_with = "tech")]
    pdk: Option<PdkChoice>,
    /// RustSTA binary per-instance power table.
    #[arg(long)]
    power_rbin: Option<PathBuf>,
    /// Named RustSTA corner. Otherwise prefer the closest nominal voltage.
    #[arg(long, requires = "power_rbin")]
    power_corner: Option<String>,
    /// JSON map from instance names to watts.
    #[arg(long)]
    power_json: Option<PathBuf>,
    /// Total watts distributed at uniform density across the design.
    #[arg(long)]
    uniform_power_w: Option<f64>,
    /// Override embedded or workspace voltage sources with text or JSON pads.
    #[arg(long)]
    vsrc: Option<PathBuf>,
    /// Fixed-step current waveforms and decoupling capacitance in JSON.
    #[arg(long)]
    transient: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "auto")]
    solver: SolverArg,
    /// Exit with an error when the worst static or transient drop exceeds this percentage.
    #[arg(long)]
    ir_drop_limit_pct: Option<f64>,
    /// Write a rustlayout.overlay.v1 heatmap and diagnostic markers.
    #[arg(long)]
    out_overlay: Option<PathBuf>,
    /// Print one rusteda.v1 JSON report.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SolverArg {
    Auto,
    Klu,
    Pcg,
}

impl From<SolverArg> for IrSolverKind {
    fn from(value: SolverArg) -> Self {
        match value {
            SolverArg::Auto => Self::Auto,
            SolverArg::Klu => Self::Klu,
            SolverArg::Pcg => Self::Pcg,
        }
    }
}

#[derive(Default, Serialize)]
struct Metrics {
    #[serde(rename = "ir__drop__worst_v")]
    worst_drop_v: Option<f64>,
    #[serde(rename = "ir__drop__worst_pct")]
    worst_drop_pct: Option<f64>,
    #[serde(rename = "ir__drop__avg_v")]
    average_drop_v: Option<f64>,
    total_power_w: Option<f64>,
    relative_residual: Option<f64>,
    pcg_iterations: Option<usize>,
}

#[derive(Serialize)]
struct Scope<'a> {
    net: String,
    mesh: Option<&'a Path>,
    vdd: Option<f64>,
    power_corner: Option<String>,
}

#[derive(Default, Serialize)]
struct Completeness {
    connected: Option<bool>,
    solved: bool,
}

#[derive(Serialize)]
struct ReportError {
    code: &'static str,
    message: String,
    details: Option<()>,
}

#[derive(Serialize)]
struct TransientReport {
    hotspot_dbu: Point,
    hotspot_layer: String,
    #[serde(flatten)]
    solution: TransientSolution,
}

#[derive(Serialize)]
struct DeviceTelemetry {
    requested: &'static str,
    selected: &'static str,
    reason: String,
    hardware: String,
}

impl From<&DeviceDecision> for DeviceTelemetry {
    fn from(decision: &DeviceDecision) -> Self {
        Self {
            requested: decision.requested.name(),
            selected: decision.selected.name(),
            reason: decision.reason.clone(),
            hardware: decision.hardware.clone(),
        }
    }
}

#[derive(Serialize)]
struct Report<'a> {
    schema: &'static str,
    ok: bool,
    command: &'static str,
    workspace: Option<&'a Path>,
    base_rev: Option<()>,
    rev: Option<String>,
    new_rev: Option<()>,
    scope: Scope<'a>,
    completeness: Completeness,
    metrics: Metrics,
    em_violations: Vec<EmViolation>,
    power_grid_violations: PowerGridViolations,
    hotspot_dbu: Option<Point>,
    hotspot_layer: Option<String>,
    solver: Option<IrSolverKind>,
    linear_backend: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<DeviceTelemetry>,
    node_count: Option<usize>,
    branch_count: Option<usize>,
    solve_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transient: Option<TransientReport>,
    diagnostics: [(); 0],
    error: Option<ReportError>,
    next_actions: [(); 0],
}

impl Args {
    pub(crate) fn run(
        self,
        workspace: Option<&Path>,
        placement_limits: &rustroad_core::Limits,
        ctx: RunContext,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut report = Report {
            schema: "rusteda.v1",
            ok: false,
            command: "rustroad ir-drop",
            workspace,
            base_rev: None,
            rev: None,
            new_rev: None,
            scope: Scope {
                net: self.net.clone(),
                mesh: self.mesh.as_deref(),
                vdd: None,
                power_corner: None,
            },
            completeness: Completeness::default(),
            metrics: Metrics::default(),
            em_violations: Vec::new(),
            power_grid_violations: PowerGridViolations::default(),
            hotspot_dbu: None,
            hotspot_layer: None,
            solver: None,
            linear_backend: None,
            device: None,
            node_count: None,
            branch_count: None,
            solve_ms: None,
            transient: None,
            diagnostics: [],
            error: None,
            next_actions: [],
        };
        let outcome = self.analyze(&mut report, placement_limits, &IrLimits::default(), ctx);
        match &outcome {
            Ok(()) => report.ok = true,
            Err(error) => {
                report.error = Some(ReportError {
                    code: error.code,
                    message: error.message.clone(),
                    details: None,
                });
            }
        }
        if ctx.is_json(self.json) {
            crate::emit(&report)?;
        } else if !ctx.quiet || outcome.is_err() {
            report.write_text(&mut io::stdout().lock())?;
        }
        outcome.map_err(Into::into)
    }

    fn analyze(
        &self,
        report: &mut Report<'_>,
        placement_limits: &rustroad_core::Limits,
        limits: &IrLimits,
        ctx: RunContext,
    ) -> Result<()> {
        let invalid = |message| IrError::new("INVALID_PDN", message);
        if self.vdd.is_some_and(|v| !v.is_finite() || v <= 0.0) {
            return Err(invalid("--vdd must be finite and positive"));
        }
        if self
            .ir_drop_limit_pct
            .is_some_and(|pct| !pct.is_finite() || pct < 0.0)
        {
            return Err(invalid(
                "--ir-drop-limit-pct must be finite and nonnegative",
            ));
        }
        let tech = match (&self.tech, self.pdk) {
            (Some(path), None) => IrTech::read(path, limits)?,
            (None, Some(pdk)) => IrTech::builtin_pdk(pdk.canonical_name(), limits)?,
            _ => return Err(invalid("pass one of --tech or --pdk")),
        };
        let mesh = self.mesh(report, &tech, placement_limits, limits)?;
        report.scope.net = mesh.net().into();
        report.node_count = Some(mesh.nodes().len());
        report.branch_count = Some(mesh.branches().len());
        report.completeness.connected = Some(mesh.power_grid_violations().is_empty());
        if !mesh.power_grid_violations().is_empty() {
            report.power_grid_violations = mesh.power_grid_violations().clone();
            if let Some(path) = &self.out_overlay {
                build_overlay(&mesh, None, &[], None)?.write_json(path)?;
            }
            return mesh.power_grid_violations().require_connected();
        }
        let (power, vdd) = self.power(report, limits)?;
        report.scope.vdd = Some(vdd);
        let wave = self
            .transient
            .as_deref()
            .map(|path| Waveform::read(path, limits))
            .transpose()?;
        let loads = attach_power(&mesh, &power, vdd, limits)?;
        let mut solution = solve_with_device(
            &mesh,
            &loads,
            vdd,
            self.solver.into(),
            wave.as_ref(),
            limits,
            ctx.device,
        )?;
        if let Some(decision) = &solution.device_decision {
            if ctx.is_verbose() {
                let _ = writeln!(
                    io::stderr().lock(),
                    "[rustroad ir-drop] {} (backend={})",
                    decision.summary_line(),
                    solution.linear_backend
                );
            }
            report.device = Some(DeviceTelemetry::from(decision));
        }
        let worst = solution.drops_v[solution.worst_node];
        let static_pct = (worst / vdd) * 100.0;
        let peak_pct = solution
            .transient
            .as_ref()
            .map_or(static_pct, |t| (t.peak_drop_v / vdd) * 100.0);
        if !static_pct.is_finite() || !peak_pct.is_finite() {
            return Err(IrError::new(
                "IR_NUMERIC_RANGE",
                "IR drop percentage overflow",
            ));
        }
        let hotspot = mesh.nodes()[solution.worst_node];
        report.completeness.solved = true;
        report.metrics = Metrics {
            worst_drop_v: Some(worst),
            worst_drop_pct: Some(static_pct),
            average_drop_v: Some(solution.average_drop_v),
            total_power_w: Some(loads.total_power_w),
            relative_residual: Some(solution.relative_residual),
            pcg_iterations: Some(solution.iterations),
        };
        report.hotspot_dbu = Some(hotspot.at_dbu);
        report.hotspot_layer = Some(mesh.layer_name(hotspot.layer).into());
        report.solver = Some(solution.kind);
        report.linear_backend = Some(solution.linear_backend);
        report.solve_ms = Some(solution.solve_ms);
        report.em_violations = check_em(&mesh, &tech, &solution)?;
        if let Some(path) = &self.out_overlay {
            let limit_v = self.ir_drop_limit_pct.map(|pct| (pct / 100.0) * vdd);
            build_overlay(&mesh, Some(&solution), &report.em_violations, limit_v)?
                .write_json(path)?;
        }
        report.transient = solution.transient.take().map(|solution| {
            let hotspot = mesh.nodes()[solution.peak_node];
            TransientReport {
                hotspot_dbu: hotspot.at_dbu,
                hotspot_layer: mesh.layer_name(hotspot.layer).into(),
                solution,
            }
        });
        if let Some(limit) = self.ir_drop_limit_pct
            && peak_pct > limit
        {
            return Err(IrError::new(
                "IR_DROP_LIMIT_EXCEEDED",
                format!("peak supply drop {peak_pct:.6}% exceeds {limit:.6}%"),
            ));
        }
        Ok(())
    }

    fn mesh(
        &self,
        report: &mut Report<'_>,
        tech: &IrTech,
        placement_limits: &rustroad_core::Limits,
        limits: &IrLimits,
    ) -> Result<PdnMesh> {
        let sources = |dbu| {
            self.vsrc
                .as_deref()
                .map(|path| read_voltage_sources(path, dbu, limits))
                .transpose()
        };
        match (self.mesh.as_deref(), report.workspace) {
            (Some(path), None) => {
                let spec = MeshSpec::read(path, limits)?;
                if spec.net != self.net {
                    return Err(IrError::new(
                        "INVALID_PDN",
                        format!("mesh describes {}, requested {}", spec.net, self.net),
                    ));
                }
                extract_mesh(
                    &spec,
                    tech,
                    sources(spec.dbu_per_micron)?.as_deref(),
                    limits,
                )
            }
            (None, Some(workspace)) => {
                let snapshot = rustroad_workspace::read_with(
                    workspace,
                    placement_limits,
                    rustroad_workspace::ReadOptions { routes: false },
                )
                .map_err(|e| IrError::new("IR_WORKSPACE", e.to_string()))?;
                report.rev = Some(snapshot.metadata().revision.clone());
                let dbu = snapshot.metadata().design.units_per_micron;
                extract_workspace_pdn(&snapshot, &self.net, tech, sources(dbu)?.as_deref(), limits)
            }
            (None, None) => Err(IrError::new(
                "MISSING_WORKSPACE",
                "pass --workspace or --mesh",
            )),
            _ => Err(IrError::new(
                "INVALID_PDN",
                "pass one of --workspace and --mesh",
            )),
        }
    }

    fn power(&self, report: &mut Report<'_>, limits: &IrLimits) -> Result<(PowerInput, f64)> {
        let mut vdd = self.vdd;
        let power = if let Some(path) = &self.power_rbin {
            let corners = read_power_rbin(path, limits)?;
            let selected = if let Some(name) = &self.power_corner {
                corners.into_iter().find(|c| &c.name == name)
            } else if let Some(v) = vdd {
                corners.into_iter().min_by(|a, b| {
                    (a.nominal_voltage_v - v)
                        .abs()
                        .total_cmp(&(b.nominal_voltage_v - v).abs())
                        .then_with(|| a.name.cmp(&b.name))
                })
            } else {
                corners.into_iter().next()
            }
            .ok_or_else(|| {
                IrError::new(
                    "INVALID_POWER_TABLE",
                    "requested power.rbin corner is absent",
                )
            })?;
            report.scope.power_corner = Some(selected.name.clone());
            vdd = vdd.or(Some(selected.nominal_voltage_v));
            selected.into_power_input()
        } else if let Some(path) = &self.power_json {
            PowerInput::read_json(path, limits)?
        } else if let Some(watts) = self.uniform_power_w {
            PowerInput::UniformWatts(watts)
        } else if self.transient.is_some() {
            PowerInput::UniformWatts(0.0)
        } else {
            return Err(IrError::new(
                "INVALID_POWER_TABLE",
                "pass --power-rbin, --power-json, or --uniform-power-w",
            ));
        };
        let vdd = vdd.filter(|v| v.is_finite() && *v > 0.0).ok_or_else(|| {
            IrError::new(
                "INVALID_PDN",
                "pass a positive --vdd or use a power.rbin corner with a positive nominal voltage",
            )
        })?;
        Ok((power, vdd))
    }
}

impl Report<'_> {
    fn write_text(&self, out: &mut impl Write) -> io::Result<()> {
        if let (Some(volts), Some(percent)) =
            (self.metrics.worst_drop_v, self.metrics.worst_drop_pct)
        {
            writeln!(
                out,
                "{} worst static drop {:.6} mV ({percent:.4}%) at {:?} on {}",
                self.scope.net,
                volts * 1_000.0,
                self.hotspot_dbu.unwrap_or_default(),
                self.hotspot_layer.as_deref().unwrap_or("")
            )?;
        }
        if let Some(transient) = &self.transient {
            writeln!(
                out,
                "{} worst transient drop {:.6} mV at {} ps at {:?}",
                self.scope.net,
                transient.solution.peak_drop_v * 1_000.0,
                transient.solution.peak_time_ps,
                transient.hotspot_dbu
            )?;
        }
        for violation in &self.em_violations {
            writeln!(
                out,
                "EM at {:?} to {:?} with {:.2}% utilization",
                violation.from_dbu,
                violation.to_dbu,
                violation.utilization * 100.0
            )?;
        }
        for issue in &self.power_grid_violations.items {
            writeln!(
                out,
                "{} at {:?} {}",
                issue.code, issue.at_dbu, issue.message
            )?;
        }
        Ok(())
    }
}
