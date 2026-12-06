// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

use crate::RunContext;
use rustroad_ir::pdn::{PdnReport, PdnRequest, run_pdn_with_device};
use rustroad_ir::{IrError, IrLimits};
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Declarative PDN specification JSON (schema `rustroad.pdn.v1`).
    #[arg(long)]
    spec: PathBuf,
    #[arg(long)]
    tech_lef: PathBuf,
    #[arg(long)]
    cell_lef: PathBuf,
    #[arg(long = "macro-lef")]
    macro_lefs: Vec<PathBuf>,
    #[arg(long)]
    floorplan: PathBuf,
    #[arg(long)]
    def: Option<PathBuf>,
    #[arg(long)]
    power_report: Option<PathBuf>,
    #[arg(long)]
    out_pdn: Option<PathBuf>,
    #[arg(long)]
    out_def: Option<PathBuf>,
    #[arg(long)]
    out_report: Option<PathBuf>,
}

impl Args {
    pub(crate) fn run(self, ctx: RunContext) -> Result<(), Box<dyn std::error::Error>> {
        if ctx.is_verbose() {
            let _ = writeln!(
                io::stderr().lock(),
                "[rustroad pdn] compute device requested={}",
                ctx.device.name()
            );
        }
        let report: PdnReport = run_pdn_with_device(
            &PdnRequest {
                spec: self.spec,
                tech_lef: self.tech_lef,
                cell_lef: self.cell_lef,
                macro_lefs: self.macro_lefs,
                floorplan: self.floorplan,
                def: self.def,
                power_report: self.power_report,
                out_pdn: self.out_pdn,
                out_def: self.out_def,
                out_report: self.out_report,
            },
            &IrLimits::default(),
            ctx.device,
        )?;
        crate::emit(&report)?;
        if !report.ok {
            let code = primary_violation_code(&report);
            return Err(IrError::new(
                code,
                format!(
                    "PDN validation failed with {} violation(s) (shorts={}, obstructions={}, domain_crossings={}, power_grid={}, ir_drop={})",
                    report.total_violations,
                    report.short_violations.len(),
                    report.obstruction_violations.len(),
                    report.domain_crossing_violations.len(),
                    report.total_power_grid_violations,
                    report.ir_drop_violations.len()
                ),
            )
            .into());
        }
        Ok(())
    }
}

fn primary_violation_code(report: &PdnReport) -> &'static str {
    if let Some(v) = report.short_violations.first() {
        return match v.code.as_str() {
            "CROSS_DOMAIN_POWER_SHORT" => "CROSS_DOMAIN_POWER_SHORT",
            "POWER_GROUND_SHORT" => "POWER_GROUND_SHORT",
            _ => "PDN_SPACING_VIOLATION",
        };
    }
    if !report.obstruction_violations.is_empty() {
        return "PDN_OBSTRUCTION_COLLISION";
    }
    if let Some(v) = report.domain_crossing_violations.first() {
        return match v.code.as_str() {
            "MISSING_LEVEL_SHIFTER" => "MISSING_LEVEL_SHIFTER",
            "MISSING_ISOLATION_CELL" => "MISSING_ISOLATION_CELL",
            _ => "DOMAIN_CROSSING_VIOLATION",
        };
    }
    if report.total_power_grid_violations > 0 {
        return "PDN_DISCONNECTED";
    }
    if !report.ir_drop_violations.is_empty() {
        return "IR_DROP_LIMIT_EXCEEDED";
    }
    "PDN_VALIDATION_FAILED"
}
