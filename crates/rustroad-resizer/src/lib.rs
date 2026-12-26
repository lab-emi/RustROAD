// SPDX-License-Identifier: Apache-2.0
//! In-memory physical timing optimization of immutable RustROAD revisions.
#![deny(unsafe_code)]

mod activity;
pub use activity::{Activity, ActivityReport};
pub mod family;
mod legalize;
mod model;
pub mod placement;
mod rc;
mod routed;
mod session;
mod transforms;

use rayon::prelude::*;
pub use rc::WireRates;
use rusteda_core::diag::Severity;
use rusteda_core::liberty::Library;
use rusteda_formats::{liberty, sdc};
use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Workspace(#[from] rustroad_workspace::Error),
    #[error(transparent)]
    Placement(#[from] rustroad_core::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Netlist(#[from] rusteda_core::netlist::NetlistError),
    #[error(transparent)]
    Edit(#[from] rusteda_workspace::edits::EditsError),
    #[error("RESIZE_TIMING: {0}")]
    Timing(#[from] ruststa::engine::incr::SessionError),
    #[error("RESIZE_INPUT: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    #[default]
    PostPlace,
    PostCts,
    PostGrt,
    PostRoute,
}
impl Phase {
    pub(crate) fn routed(self) -> bool {
        matches!(self, Self::PostGrt | Self::PostRoute)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Operations {
    pub repair_drv: bool,
    pub repair_setup: bool,
    pub repair_hold: bool,
    pub recover_area: bool,
    pub useful_skew: bool,
}
impl Default for Operations {
    fn default() -> Self {
        Self {
            repair_drv: true,
            repair_setup: true,
            repair_hold: true,
            recover_area: false,
            useful_skew: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResizerLimits {
    /// Accepted iterations per repair sweep. Setup can refine a remaining
    /// violation for one sweep, or two with multiple violating corners.
    pub max_iterations: usize,
    /// Attempt limit per sweep, including candidates rejected by timing.
    pub max_candidates_per_pass: usize,
    pub max_critical_paths: usize,
    pub max_path_depth: usize,
    pub max_new_cells: usize,
    pub max_depth: usize,
    pub post_resize_detail_passes: usize,
    pub routing_config: Option<rustroad_workspace::routing::RoutingConfig>,
    pub max_density_pct: f64,
    /// Reserve setup slack before detail placement and routing.
    pub setup_margin_ns: f64,
    pub hold_margin_ns: f64,
    pub max_skew_delta_ns: f64,
    pub area_margin_ns: f64,
    /// Horizontal bound on DRV retries. Other edits stay within 128 sites.
    pub max_displacement_sites: u32,
    /// Vertical bound on DRV retries. Other edits stay within 12 rows.
    pub max_displacement_rows: u32,
    pub long_wire_sites: u32,
    /// Conservative routed wire load used by the DRV guard, in fF/um.
    pub long_wire_cap_ff_per_um: f64,
    /// Fraction of the SDC transition limit used only for pre-route repair.
    pub slew_derate: f64,
    pub max_row_work: usize,
    pub max_drv_rows: usize,
    pub max_timing_bytes: u64,
}

impl Default for ResizerLimits {
    fn default() -> Self {
        Self {
            max_iterations: 20,
            max_candidates_per_pass: 64,
            max_critical_paths: 32,
            max_path_depth: 512,
            max_new_cells: 8192,
            max_depth: 6,
            post_resize_detail_passes: 0,
            routing_config: None,
            max_density_pct: 85.0,
            setup_margin_ns: 0.0,
            hold_margin_ns: 0.05,
            max_skew_delta_ns: 0.10,
            area_margin_ns: 0.10,
            max_displacement_sites: 384,
            max_displacement_rows: 36,
            long_wire_sites: 32,
            long_wire_cap_ff_per_um: 0.50,
            slew_derate: 1.0,
            max_row_work: 64_000_000,
            max_drv_rows: 1_000_000,
            max_timing_bytes: 16 << 30,
        }
    }
}

impl ResizerLimits {
    fn validate(&self) -> Result<()> {
        if !(1..=1000).contains(&self.max_iterations)
            || !(1..=4096).contains(&self.max_candidates_per_pass)
            || !(1..=1024).contains(&self.max_critical_paths)
            || !(1..=65_536).contains(&self.max_path_depth)
            || self.max_new_cells > 250_000
            || self.max_depth > 64
            || !(0.0 < self.slew_derate && self.slew_derate <= 1.0)
            || self.post_resize_detail_passes > 16
            || !(0.0..=100.0).contains(&self.max_density_pct)
            || self.max_density_pct == 0.0
            || !self.setup_margin_ns.is_finite()
            || self.setup_margin_ns < 0.0
            || !self.hold_margin_ns.is_finite()
            || self.hold_margin_ns < 0.0
            || !self.max_skew_delta_ns.is_finite()
            || self.max_skew_delta_ns <= 0.0
            || !self.long_wire_cap_ff_per_um.is_finite()
            || self.long_wire_cap_ff_per_um <= 0.0
            || !self.area_margin_ns.is_finite()
            || self.area_margin_ns < 0.0
            || self.max_displacement_sites > 4096
            || self.max_displacement_rows > 128
            || self.max_row_work == 0
            || self.max_drv_rows == 0
            || self.max_timing_bytes == 0
        {
            return Err(Error::Invalid(
                "invalid resizer budgets, density or timing margins".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Request {
    pub activity: Option<Activity>,
    pub base_rev: String,
    /// Additional PDK exclusions (exact cell names or whole-name globs).
    pub dont_use: Vec<String>,
    pub liberty: BTreeMap<String, Vec<PathBuf>>,
    pub sdc: PathBuf,
    pub rc_profile: Option<PathBuf>,
    pub wire_rates: Option<WireRates>,
    pub phase: Phase,
    pub operations: Operations,
    pub limits: ResizerLimits,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DrvCounts {
    pub slew: u64,
    pub cap: u64,
    pub fanout: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CornerMetrics {
    pub corner: String,
    pub wns_ns: Option<f64>,
    pub tns_ns: f64,
    pub worst_setup_slack_ns: Option<f64>,
    pub worst_hold_slack_ns: Option<f64>,
    pub setup_violations: u32,
    pub hold_violations: u32,
    pub drvs: DrvCounts,
}

#[derive(Debug, Default, Serialize)]
pub struct TransformCounts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<ActivityReport>,
    pub upsized: usize,
    pub downsized: usize,
    pub cloned: usize,
    pub buffers_inserted: usize,
    pub pins_swapped: usize,
    pub skew_adjusted: usize,
    pub hold_buffers: usize,
    pub rollbacks: usize,
    /// Rejected timing trials containing a transition repair.
    pub slew_rollbacks: usize,
    /// Setup-only counts, including the work of rejected trials.
    pub setup: SetupStats,
    pub session: SessionStats,
}

/// Counters for all repair passes, including rejected ECOs. A full
/// checkpoint is reported separately from sparse propagation.
#[derive(Debug, Default, Serialize)]
pub struct SessionStats {
    pub sparse_trials: u64,
    pub full_trials: u64,
    pub refreshes: u64,
    pub rc_nets: u64,
    pub waveform_nodes: u64,
    pub forward_nodes: u64,
    pub backward_nodes: u64,
    pub corner_nodes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct SetupStats {
    pub trials: usize,
    pub accepted: usize,
    pub primary_rejected: usize,
    pub upsized: usize,
    pub hoisted: usize,
    pub isolated: usize,
    pub buffered: usize,
    pub swapped: usize,
    pub cloned: usize,
    pub waveform_nodes: u64,
    pub forward_nodes: u64,
    pub corner_nodes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct LegalizationStats {
    pub placements: usize,
    pub moved_existing: usize,
    pub max_displacement_dbu: u64,
    pub total_displacement_dbu: u64,
    pub mean_displacement_dbu: f64,
    pub rejected: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema: &'static str,
    pub engine: &'static str,
    pub ok: bool,
    pub command: &'static str,
    pub base_rev: String,
    pub new_rev: String,
    pub phase: Phase,
    pub before: Vec<CornerMetrics>,
    pub after: Vec<CornerMetrics>,
    pub transforms: TransformCounts,
    pub legalization: LegalizationStats,
    pub iterations: usize,
    pub forward_nodes_evaluated: u64,
    pub post_detail_retimed: bool,
    pub routed_nets_used: usize,
    /// Directed, cross-corner equivalent master pairs with identical geometry.
    /// No available pair means no extraction, no timing claim, and no new revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatible_master_pairs: Option<usize>,
    pub routing_invalidated: bool,
    pub wall_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_device: Option<String>,
}

pub fn resize(
    path: &Path,
    request: &Request,
    placement: &Limits,
    connectivity: &ConnectivityLimits,
) -> Result<Report> {
    resize_with_device(
        path,
        request,
        placement,
        connectivity,
        rusteda_compute::device::DeviceChoice::Cpu,
    )
}

/// Like [`resize`], propagating `device` into the embedded RustSTA timing engine.
pub fn resize_with_device(
    path: &Path,
    request: &Request,
    placement: &Limits,
    connectivity: &ConnectivityLimits,
    device: rusteda_compute::device::DeviceChoice,
) -> Result<Report> {
    let start = Instant::now();
    request.limits.validate()?;
    if request.activity.is_some() && (!request.operations.recover_area || request.phase.routed()) {
        return Err(Error::Invalid(
            "--activity requires pre-route area recovery".into(),
        ));
    }
    let dont_use = rustroad_core::dont_use::DontUse::new(&request.dont_use)?;
    if request.rc_profile.is_some() && request.wire_rates.is_some() {
        return Err(Error::Invalid(
            "select an RC profile or explicit wire rates".into(),
        ));
    }
    let (session, libs) = rayon::join(
        || rustroad_workspace::resize::ResizeSession::begin(path, &request.base_rev, placement),
        || read_libraries(&request.liberty),
    );
    let session = session?;
    let snapshot = session.snapshot();
    let metadata = snapshot.metadata();
    let bundle = metadata.physical.as_ref().unwrap();
    let libs = libs?;
    let sdc = read_sdc(&request.sdc)?;
    let names = libs
        .iter()
        .flat_map(|(_, l)| l)
        .flat_map(|lib| lib.cells.iter().map(|c| c.name.as_str()))
        .collect();
    let catalog = rustroad_workspace::resize::read_catalog(
        snapshot,
        &names,
        request.rc_profile.is_none() && request.wire_rates.is_none(),
    )?;
    let masters = catalog.masters;
    let slew_ns = sdc
        .cmds
        .iter()
        .filter_map(|c| match &c.kind {
            sdc::CmdKind::SetMaxTransition {
                value,
                objects: sdc::Obj::CurrentDesign,
                ..
            } => Some(*value),
            _ => None,
        })
        .fold(f64::INFINITY, f64::min);
    // Keep the signoff limits intact. A pre-route margin changes buffer
    // load estimates, never which endpoints fail the timing checks.
    let families = family::Families::with_slew(
        &libs,
        &masters,
        dont_use,
        slew_ns * request.limits.slew_derate,
    );
    if request.phase == Phase::PostRoute {
        return routed::repair(
            session,
            request,
            connectivity,
            device,
            start,
            masters,
            catalog.layer_rc,
            families,
            libs,
            sdc,
        );
    }
    let design = &metadata.design;
    let legal = legalize::Legalizer::new(design, bundle, snapshot.records(), &request.limits)?;
    let rates = rc::WireModel::new(
        bundle,
        request.rc_profile.as_deref(),
        request.wire_rates,
        &catalog.layer_rc,
        request.limits.routing_config.as_ref(),
    )?;
    let access_model = request
        .limits
        .routing_config
        .as_ref()
        .filter(|cfg| cfg.track_router.is_some())
        .map(|cfg| {
            rustroad_workspace::resize::buffer_access(
                snapshot,
                cfg,
                families.buffers().map(|v| &masters[&v.name]),
            )
        })
        .transpose()?;
    let checker = access_model
        .as_ref()
        .zip(request.limits.routing_config.as_ref())
        .map(|(model, cfg)| {
            rustroad_core::routing::PinAccessChecker::new(&model.input, &cfg.limits)
        })
        .transpose()?;
    let access = |master: &rustroad_core::connectivity::Master,
                  orientation: rustroad_core::Orientation,
                  origin| {
        if let Some((model, checker)) = access_model.as_ref().zip(checker.as_ref())
            && let Some(pins) = model.pins.get(&master.name)
        {
            return Ok(checker.pins_accessible_at(&pins[orientation.index()], origin)?);
        }
        Ok(true)
    };
    let (mut model, netlist) = model::Model::from_bundle(bundle, masters)?;
    let activity = request
        .activity
        .as_ref()
        .map(|a| a.bind(&mut model))
        .transpose()?;
    let rc = rc::RcTable::new(&model, &netlist, &legal, request.phase, &rates)?;
    let routed_nets_used = rc.routed_nets;
    let has_routes = bundle.routing.is_some();
    let available = placement
        .max_cells
        .min(connectivity.max_instances)
        .saturating_sub(
            design
                .cells
                .len()
                .saturating_sub(bundle.generated_fillers.len()),
        );
    let mut limits = request.limits.clone();
    limits.max_new_cells = limits.max_new_cells.min(available);
    limits.long_wire_sites = limits.long_wire_sites.max(1);
    let long_wire_dbu = design
        .site
        .width
        .unsigned_abs()
        .saturating_mul(u64::from(limits.long_wire_sites));
    let mut out = transforms::optimize(transforms::Problem {
        model,
        access: &access,
        netlist,
        legal,
        rc,
        rates,
        families,
        libs,
        sdc,
        limits: &limits,
        operations: request.operations,
        long_wire_dbu,
        device,
    })?;
    out.transforms.activity = activity.map(|mut report| {
        report.swaps = out.transforms.pins_swapped - out.transforms.setup.swapped;
        report
    });
    let routing_invalidated = out.changes.is_some() && has_routes;
    drop(checker);
    drop(access_model);
    let mut retimed = false;
    let summary = rustroad_workspace::resize::commit_session(
        session,
        out.changes,
        connectivity,
        limits.post_resize_detail_passes,
        |design, bundle, records| {
            let update = || -> Result<_> {
                let (legal, imported) = rayon::join(
                    || legalize::FinalPlacement::new(design, bundle, records),
                    || {
                        let masters = bundle
                            .connectivity
                            .masters
                            .iter()
                            .map(|m| (m.name.clone(), m.clone()))
                            .collect();
                        model::Model::from_bundle(bundle, masters)
                    },
                );
                let legal = legal?;
                let (model, nl) = imported?;
                let mut rc = rc::RcTable::new(&model, &nl, &legal, Phase::PostPlace, &out.rates)?;
                out.timing.after_detail(nl, &mut rc)
            };
            let (after, nodes) = update().map_err(|e| {
                rustroad_workspace::Error::Invalid(format!("post-detail timing: {e}"))
            })?;
            out.after = after;
            out.forward_nodes = out.forward_nodes.saturating_add(nodes);
            retimed = true;
            Ok(())
        },
    )?;
    let compute_device =
        (device != rusteda_compute::device::DeviceChoice::Cpu).then(|| device.name().to_owned());
    Ok(Report {
        schema: "rusteda.v1",
        engine: "rustroad",
        ok: true,
        command: "rustroad resize",
        base_rev: request.base_rev.clone(),
        new_rev: summary.revision,
        phase: request.phase,
        before: out.before,
        after: out.after,
        transforms: out.transforms,
        legalization: out.legalization,
        iterations: out.iterations,
        forward_nodes_evaluated: out.forward_nodes,
        post_detail_retimed: retimed,
        routed_nets_used,
        compatible_master_pairs: None,
        routing_invalidated,
        wall_ms: start.elapsed().as_secs_f64() * 1000.0,
        compute_device,
    })
}

fn read_libraries(paths: &BTreeMap<String, Vec<PathBuf>>) -> Result<Vec<(String, Vec<Library>)>> {
    if paths.is_empty() || paths.len() > 32 {
        return Err(Error::Invalid(
            "supply one to 32 named library corners".into(),
        ));
    }
    let entries: Vec<(&String, &Vec<PathBuf>)> = paths.iter().collect();
    for (name, files) in &entries {
        if name.is_empty() || name.len() > 128 || files.is_empty() || files.len() > 32 {
            return Err(Error::Invalid(format!("invalid library group {name:?}")));
        }
        for path in *files {
            if !path.metadata()?.is_file() {
                return Err(Error::Invalid(format!(
                    "{} is not a regular Liberty file",
                    path.display()
                )));
            }
        }
    }
    entries
        .into_par_iter()
        .map(|(name, files)| {
            let mut cells = BTreeSet::new();
            let mut libs = Vec::with_capacity(files.len());
            for path in files {
                let lib = liberty::read_file(path)
                    .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
                for cell in &lib.cells {
                    if !cells.insert(cell.name.clone()) {
                        return Err(Error::Invalid(format!(
                            "duplicate cell {} at corner {name}",
                            cell.name
                        )));
                    }
                }
                libs.push(lib);
            }
            Ok((name.clone(), libs))
        })
        .collect()
}

fn read_sdc(path: &Path) -> Result<sdc::Sdc> {
    const MAX_SDC_BYTES: u64 = 16 << 20;
    if !path.metadata()?.is_file() {
        return Err(Error::Invalid("SDC input must be a regular file".into()));
    }
    let mut content = String::new();
    File::open(path)?
        .take(MAX_SDC_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_SDC_BYTES {
        return Err(Error::Invalid("SDC byte budget exceeded".into()));
    }
    let name = path.to_string_lossy();
    let (constraints, diagnostics) = sdc::read(
        &[sdc::Source::new(name, content)],
        &sdc::Env::default(),
        &sdc::Limits::default(),
    );
    let errors: Vec<_> = diagnostics
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    if errors.is_empty() {
        Ok(constraints)
    } else {
        Err(ruststa::engine::incr::SessionError::Diag(errors).into())
    }
}
