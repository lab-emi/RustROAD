//! Bounded ordered repair rounds sharing one decoded and exclusively locked state.
//!
//! The session keeps the routes in memory. Each repair that inserts jumpers
//! creates the next logical revision (the name a per-attempt commit would
//! have published); only the last one is validated and committed, once, with
//! the original base as its parent, so a session writes one revision instead
//! of one per attempt. Reports carry the logical revision names and the
//! physical-source fingerprint of each state.
use super::net_index::NetIndex;
use super::report::SourceDigest;
use super::{
    AntennaPdk, AntennaReport, AntennaRequest, InventoryBounds, InventoryReport, NetObservation,
    Prepared, RepairReport, RepairRequest, RepairScope, RepairSession, check_prepared,
    cut_area_source, inventory, planner_limits, prepare_model, repair_prepared, source_fingerprint,
    validate_selection,
};
use crate::{Error, Metadata, Result, SnapshotCaps};
use rustroad_core::{Limits, Placed, connectivity::PinOwner};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

mod closure;
mod via_offsets;
pub use closure::{
    CloseAntennaReport, CloseAntennaRequest, close_antenna, plan_ranked_antenna_groups,
};
pub use via_offsets::{ViaOffsetPlan, ViaOffsetSummary, read_via_offset_plan, repair_via_offsets};

fn trace(message: impl FnOnce() -> String) {
    if std::env::var_os("RUSTROAD_ANTENNA_TRACE").is_some() {
        eprintln!("[antenna-session] {}", message());
    }
}

/// Hard-capped grouped-runner policy; smaller bounds support bounded experiments.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRepairPolicy {
    pub group_names: usize,
    pub max_groups: usize,
    pub max_attempts: usize,
    pub max_total_jumpers: usize,
    pub max_commands: usize,
    pub max_report_bytes: u64,
    pub max_cumulative_work: usize,
}
impl Default for GroupRepairPolicy {
    fn default() -> Self {
        Self {
            group_names: 128,
            max_groups: 1024,
            max_attempts: 64,
            max_total_jumpers: 4096,
            max_commands: 4096,
            max_report_bytes: 8 << 30,
            max_cumulative_work: 200_000_000_000,
        }
    }
}

/// A deterministic selected-repair plan with a fresh artifact directory.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRepairPlan {
    pub schema: String,
    pub output: PathBuf,
    pub max_rounds: usize,
    pub deadline_seconds: u64,
    pub policy: GroupRepairPolicy,
    /// Write every check row (default: violated rows only; coverage still
    /// counts all evaluated rows).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_rows: bool,
    /// A frozen metal-only repair subset, in externally scored group order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranked: Option<RankedGroupRepair>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedGroupRepair {
    /// Outer order is priority order. Each group contains sorted canonical names.
    pub groups: Vec<Vec<String>>,
    pub cut_area_model: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk: Option<AntennaPdk>,
    /// Source fingerprint of the base check, including the exact model.
    pub source_sha256: String,
    /// Planner work limit per attempt; aggregate work remains in the policy.
    pub max_planner_work: usize,
}
impl GroupRepairPlan {
    /// Use the frozen native grouped-runner's round, deadline and budget policy.
    #[must_use]
    pub fn new(output: PathBuf) -> Self {
        Self {
            schema: "rustroad.antenna-group-repair.v1".into(),
            output,
            max_rounds: 3,
            deadline_seconds: 1800,
            policy: GroupRepairPolicy::default(),
            full_rows: false,
            ranked: None,
        }
    }
    fn validate(&self) -> Result<()> {
        let p = &self.policy;
        if self.schema != "rustroad.antenna-group-repair.v1"
            || self.output.as_os_str().is_empty()
            || !(1..=3).contains(&self.max_rounds)
            || !(1..=1800).contains(&self.deadline_seconds)
            || !(1..=128).contains(&p.group_names)
            || !(1..=1024).contains(&p.max_groups)
            || !(1..=64).contains(&p.max_attempts)
            || !(1..=4096).contains(&p.max_total_jumpers)
            || !(1..=4096).contains(&p.max_commands)
            || !(1..=8 << 30).contains(&p.max_report_bytes)
            || !(1..=200_000_000_000).contains(&p.max_cumulative_work)
        {
            return Err(Error::Budget("ANTENNA_GROUP_REPAIR: plan bounds".into()));
        }
        if let Some(ranked) = &self.ranked {
            if ranked.groups.is_empty()
                || ranked.groups.len() > p.max_groups
                || ranked.cut_area_model.as_os_str().is_empty()
                || ranked.source_sha256.len() != 64
                || !ranked.source_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || !(1..=AntennaRequest::default().max_work).contains(&ranked.max_planner_work)
            {
                return Err(Error::Budget(
                    "ANTENNA_GROUP_REPAIR: ranked plan bounds".into(),
                ));
            }
            let mut seen = BTreeSet::new();
            for group in &ranked.groups {
                validate_selection(group)?;
                if group.len() > p.group_names
                    || group.windows(2).any(|pair| pair[0] >= pair[1])
                    || group.iter().any(|name| !seen.insert(name))
                {
                    return Err(super::fail(
                        "ANTENNA_GROUP_REPAIR",
                        "ranked groups require distinct canonical names in sorted groups",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Read a bounded orchestration plan before acquiring any workspace mutation lock.
///
/// # Errors
/// Fails on malformed JSON, input larger than 64 KiB, or bounds outside hard caps.
pub fn read_group_repair_plan(path: &Path) -> Result<GroupRepairPlan> {
    let (text, _) = crate::pdk::read_input(path, 64 << 10, "antenna_group_plan")?;
    let plan: GroupRepairPlan = serde_json::from_str(&text)?;
    plan.validate()?;
    Ok(plan)
}

/// One repair decision, preserving the canonical selected set and real ancestry.
#[derive(Clone, Debug, Serialize)]
pub struct GroupRepairAttempt {
    pub round: usize,
    pub group: usize,
    pub base_revision: String,
    pub revision: String,
    pub selected_nets: Vec<String>,
    pub jumpers: usize,
}

/// Compact native pre-screening receipt; foundry signoff remains separate.
#[derive(Clone, Debug, Serialize)]
pub struct GroupRepairSummary {
    pub schema: &'static str,
    pub status: &'static str,
    pub initial_revision: String,
    pub final_revision: String,
    /// Logical revisions created by repairs; only the last is materialized.
    pub logical_revisions: usize,
    /// The one revision this session committed (its parent is the initial
    /// revision), if any repair inserted jumpers.
    pub committed_revision: Option<String>,
    /// Which rows check reports hold: `violated` or `all`.
    pub check_rows: &'static str,
    pub scope: &'static str,
    pub route_scope: &'static str,
    pub inventory_status: &'static str,
    pub native_analysis_status: &'static str,
    pub whole_layout_antenna_status: &'static str,
    pub drc_status: &'static str,
    pub corner: &'static str,
    pub wire_model: &'static str,
    pub unconstrained_endpoints: Option<usize>,
    pub requires_full_revalidation: bool,
    pub attempts: Vec<GroupRepairAttempt>,
    pub groups: usize,
    pub observations: BTreeMap<String, usize>,
    pub excluded_macro_touch: Vec<String>,
    pub unresolved_supported_nets: Vec<String>,
    pub total_jumpers: usize,
    pub stop_reason: Option<&'static str>,
    pub skipped_futile_groups: usize,
    pub reported_work: usize,
    pub unreported_validation_work_upper_bound: usize,
    pub work_budget_charge: usize,
    pub report_bytes: u64,
    pub wall_seconds: f64,
}

struct Output {
    directory: PathBuf,
    bytes: u64,
    count: usize,
    max_bytes: u64,
    max_count: usize,
}
struct CappedWriter<W> {
    output: W,
    bytes: u64,
    cap: u64,
}
impl<W: Write> Write for CappedWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.cap.saturating_sub(self.bytes) {
            return Err(io::Error::other("ANTENNA_GROUP_REPAIR: report byte budget"));
        }
        let written = self.output.write(data)?;
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}
impl Output {
    /// A check report: compact, with only its violated rows unless `full`.
    fn write_check(&mut self, name: &str, report: &mut AntennaReport, full: bool) -> Result<u64> {
        if full {
            return self.write(name, report, false).map(|(_, bytes)| bytes);
        }
        let rows = std::mem::take(&mut report.checks);
        report.checks = rows.iter().filter(|row| row.violated).cloned().collect();
        report.check_rows = Some("violated");
        let written = self.write(name, report, false);
        report.checks = rows;
        report.check_rows = None;
        written.map(|(_, bytes)| bytes)
    }
    /// Publish `name` as a hard link of an identical earlier report (counted
    /// like a written one); falls back to writing `value`.
    fn link(&mut self, name: &str, from: &Path, value: &impl Serialize) -> Result<u64> {
        if self.count >= self.max_count {
            return Err(Error::Budget("ANTENNA_GROUP_REPAIR: report count".into()));
        }
        let path = self.directory.join(format!("{name}.json"));
        let bytes = fs::metadata(from)?.len();
        if bytes <= self.max_bytes.saturating_sub(self.bytes) && fs::hard_link(from, &path).is_ok()
        {
            self.bytes += bytes;
            self.count += 1;
            return Ok(bytes);
        }
        self.write(name, value, false).map(|(_, bytes)| bytes)
    }
    fn write(
        &mut self,
        name: &str,
        value: &impl Serialize,
        pretty: bool,
    ) -> Result<(PathBuf, u64)> {
        if self.count >= self.max_count {
            return Err(Error::Budget("ANTENNA_GROUP_REPAIR: report count".into()));
        }
        let path = self.directory.join(format!("{name}.json"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut output = CappedWriter {
            output: BufWriter::new(file),
            bytes: 0,
            cap: self.max_bytes.saturating_sub(self.bytes).min(
                if name.starts_with("inventory-") || name.starts_with("model-") {
                    64 << 20
                } else {
                    128 << 20
                },
            ),
        };
        let result = if pretty {
            serde_json::to_writer_pretty(&mut output, value)
        } else {
            serde_json::to_writer(&mut output, value)
        };
        result.map_err(|error| {
            if error.is_io() {
                Error::Budget("ANTENNA_GROUP_REPAIR: report byte budget".into())
            } else {
                Error::Json(error)
            }
        })?;
        output.write_all(b"\n")?;
        output.flush()?;
        self.bytes += output.bytes;
        self.count += 1;
        Ok((path, output.bytes))
    }
}

struct Session {
    path: PathBuf,
    _lock: File,
    metadata: Metadata,
    placed: Vec<Placed>,
    /// Physical-source fingerprint of the current (logical) state.
    source: String,
    digest: SourceDigest,
    index: NetIndex,
    /// The materialized base revision.
    base_revision: String,
    /// Number of the current (logical) revision.
    number: u64,
    /// Logical revisions created so far.
    logical: u64,
    source_dirty: bool,
    /// True when the current in-memory routes were just validated in full by
    /// `route_cpu_ref_with_prior` with no subsequent unvalidated edits.
    route_validated: bool,
    paranoid: bool,
}
#[derive(Default)]
struct SessionModel<'a> {
    pdk: Option<AntennaPdk>,
    detect_pdk: bool,
    path: Option<&'a Path>,
    source: Option<&'a str>,
}

impl Session {
    fn open(
        path: &Path,
        base_rev: &str,
        limits: &Limits,
        model: SessionModel<'_>,
    ) -> Result<(Self, Prepared)> {
        let lock = crate::lock(path, false, true)?;
        crate::check_base(base_rev, &crate::head(path)?)?;
        let number = crate::revision_number(base_rev)?;
        let snapshot = crate::load_capped(
            path,
            lock,
            limits,
            Some(SnapshotCaps {
                route_bytes: 256 << 20,
                route_records: 4_194_304,
                routed_ids: 1_000_000,
                // Keep the 2 GiB floor for small designs. Account for the
                // decoded model at 4 KiB per admitted cell, capped at 4 GiB.
                memory_bytes: (limits.max_cells as u64)
                    .saturating_mul(4096)
                    .clamp(2 << 30, 4 << 30),
                inventory_bytes: 64 << 20,
            }),
        )?;
        let placed: Vec<_> = snapshot.records().collect();
        let (_lock, metadata) = snapshot.into_metadata();
        let bundle = metadata
            .physical
            .as_ref()
            .ok_or_else(|| super::fail("NO_PHYSICAL", "import first"))?;
        let state = bundle
            .routing
            .as_ref()
            .ok_or_else(|| super::fail("NO_ROUTING", "route first"))?;
        if state.scope != crate::routing::RouteScope::All {
            return Err(super::fail(
                "ANTENNA_GROUP_REPAIR",
                "all-signal routing is required",
            ));
        }
        // Preparation depends on static placement/PDN/LEF/config, not signal routes.
        // The selected jumper worker changes only signal routes and revision fields.
        let pdk = match model.pdk {
            None if model.detect_pdk => AntennaPdk::detect(&bundle.technology)?,
            pdk => pdk,
        };
        let prep = prepare_model(&metadata.design, bundle, &placed, state, pdk, model.path)?;
        let digest = SourceDigest::new(
            &metadata.design,
            &bundle.connectivity,
            &placed,
            state,
            &prep.sources,
        )?;
        let source = digest.fingerprint(&state.routes)?;
        if model.source.is_some_and(|sha| sha != source) {
            return Err(super::fail(
                "STALE_REPORT",
                "ranked base route or model source differs",
            ));
        }
        let paranoid = std::env::var_os("RUSTROAD_ANTENNA_PARANOID").is_some();
        if paranoid
            && source
                != source_fingerprint(
                    &metadata.design,
                    &bundle.connectivity,
                    &placed,
                    state,
                    &prep.sources,
                )?
        {
            return Err(super::fail(
                "ANTENNA_GROUP_REPAIR",
                "incremental source fingerprint differs",
            ));
        }
        let index = NetIndex::new(&prep, &state.routes)?;
        Ok((
            Self {
                path: path.to_owned(),
                _lock,
                metadata,
                placed,
                source,
                digest,
                index,
                base_revision: base_rev.to_owned(),
                number,
                logical: 0,
                source_dirty: false,
                route_validated: false,
                paranoid,
            },
            prep,
        ))
    }
    fn routes(&self) -> Result<&rustroad_core::routing::Routes> {
        self.metadata
            .physical
            .as_ref()
            .and_then(|p| p.routing.as_ref())
            .map(|r| &r.routes)
            .ok_or_else(|| super::fail("NO_ROUTING", "missing routing state"))
    }

    fn refresh(&mut self, prep: &Prepared) -> Result<()> {
        let bundle = self
            .metadata
            .physical
            .as_ref()
            .ok_or_else(|| super::fail("NO_PHYSICAL", "missing physical state"))?;
        let state = bundle
            .routing
            .as_ref()
            .ok_or_else(|| super::fail("NO_ROUTING", "missing routing state"))?;
        self.digest = SourceDigest::new(
            &self.metadata.design,
            &bundle.connectivity,
            &self.placed,
            state,
            &prep.sources,
        )?;
        self.source = self.digest.fingerprint(&state.routes)?;
        self.index = NetIndex::new(prep, &state.routes)?;
        self.source_dirty = false;
        self.route_validated = false;
        Ok(())
    }

    fn accept_diode_trial(
        &mut self,
        metadata: Metadata,
        placed: Vec<Placed>,
        index: NetIndex,
    ) -> Result<()> {
        self.metadata = metadata;
        self.placed = placed;
        self.index = index;
        self.source_dirty = true;
        self.route_validated = true;
        self.logical += 1;
        self.number = crate::next_free_revision(&self.path, self.number)?;
        self.metadata
            .parent_revision
            .clone_from(&self.metadata.revision);
        self.metadata.revision = format!("rev{}", self.number);
        Ok(())
    }

    fn ensure_source(&mut self, prep: &Prepared) -> Result<()> {
        if !self.source_dirty {
            return Ok(());
        }
        let bundle = self
            .metadata
            .physical
            .as_ref()
            .ok_or_else(|| super::fail("NO_PHYSICAL", "missing physical state"))?;
        let state = bundle
            .routing
            .as_ref()
            .ok_or_else(|| super::fail("NO_ROUTING", "missing routing state"))?;
        self.digest = SourceDigest::new(
            &self.metadata.design,
            &bundle.connectivity,
            &self.placed,
            state,
            &prep.sources,
        )?;
        self.source = self.digest.fingerprint(&state.routes)?;
        self.source_dirty = false;
        Ok(())
    }

    fn advance(&mut self) -> Result<()> {
        self.logical += 1;
        self.number = crate::next_free_revision(&self.path, self.number)?;
        self.metadata
            .parent_revision
            .clone_from(&self.metadata.revision);
        self.metadata.revision = format!("rev{}", self.number);
        self.source = self.digest.fingerprint(self.routes()?)?;
        self.source_dirty = false;
        self.route_validated = false;
        Ok(())
    }
    fn inventory(&self, prep: &Prepared) -> Result<InventoryReport> {
        let mut inventory = inventory::from_prepared(
            &self.metadata,
            &self.placed,
            &InventoryBounds::default(),
            Some(&self.source),
        )?;
        if let Some(model) = cut_area_source(&prep.sources) {
            inventory.sources.push(model.clone());
        }
        Ok(inventory)
    }
    fn check(&self, prep: &Prepared, names: &[String]) -> Result<AntennaReport> {
        let request = AntennaRequest {
            selected_nets: Some(names.to_vec()),
            ..AntennaRequest::default()
        };
        check_prepared(
            &self.metadata,
            &self.placed,
            prep,
            &request,
            Some(&self.source),
            Some(&self.index),
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn repair<'a>(
        &mut self,
        prep: &'a Prepared,
        planner: &mut Option<rustroad_core::jumper::JumperPlanner<'a>>,
        planner_limits: &'a rustroad_core::routing::RouteLimits,
        names: &[String],
        before: &AntennaReport,
        before_bytes: u64,
        remaining: usize,
        max_planner_work: Option<usize>,
        antenna: AntennaRequest,
        jumper: rustroad_core::jumper::JumperLimits,
    ) -> Result<RepairReport> {
        let base = self.metadata.revision.clone();
        let mut result = repair_prepared(
            &self.path,
            &base,
            &RepairRequest {
                antenna,
                scope: RepairScope::SelectedSupportedNets(names.to_vec()),
                max_jumpers: remaining,
                jumper,
                max_planner_work,
                ..RepairRequest::default()
            },
            &mut self.metadata,
            &self.placed,
            prep,
            Some(RepairSession {
                before,
                before_bytes: usize::try_from(before_bytes)
                    .map_err(|_| Error::Budget("ANTENNA: report input bytes".into()))?,
                source: &self.source,
                index: &mut self.index,
                planner,
                planner_limits,
                paranoid: self.paranoid,
            }),
        )?;
        if !result.jumpers.is_empty() {
            // The revision a per-attempt commit would have published: the
            // next slot after its parent, skipping orphan directories of
            // interrupted commits exactly as `commit_in_place` does (the
            // session holds the exclusive lock, so the slots cannot change).
            self.advance()?;
            result.revision.clone_from(&self.metadata.revision);
        }
        Ok(result)
    }
    /// Commit the final routes as the last logical revision, whose parent is
    /// the materialized base. `commit_as` runs full routing validation
    /// (`validate_state`) and placed-stage checks before publishing, so the
    /// receipt it writes certifies exactly what a later read would verify.
    fn commit(&mut self, _prep: &Prepared) -> Result<Option<String>> {
        if self.logical == 0 {
            return Ok(None);
        }
        let logical = self.metadata.revision.clone();
        self.metadata
            .parent_revision
            .clone_from(&self.base_revision);
        let summary = if self.route_validated && !self.paranoid {
            crate::commit_as_validated(&self.path, &mut self.metadata, &self.placed, self.number)?
        } else {
            crate::commit_as(&self.path, &mut self.metadata, &self.placed, self.number)?
        };
        if summary.revision != logical {
            return Err(super::fail(
                "ANTENNA_GROUP_REPAIR",
                "committed revision differs from the logical revision",
            ));
        }
        Ok(Some(summary.revision))
    }
    fn model(&self) -> Result<&rustroad_core::connectivity::ConnectedDesign> {
        self.metadata
            .physical
            .as_ref()
            .map(|bundle| &bundle.connectivity)
            .ok_or_else(|| super::fail("NO_PHYSICAL", "missing physical state"))
    }
}

fn macro_touches(session: &Session) -> Result<BTreeSet<String>> {
    let model = session.model()?;
    if model.masters.len() > 4096
        || model.instance_masters.len() > 1_000_000
        || model.nets.len() > 1_000_000
        || model.pins.len() > 8_000_000
    {
        return Err(Error::Budget("ANTENNA_GROUP_REPAIR: model objects".into()));
    }
    let mut touches = BTreeSet::new();
    for pin in &model.pins {
        if let (Some(net), PinOwner::Instance { instance, .. }) = (pin.net, pin.owner)
            && model.masters[model.instance_masters[instance as usize] as usize]
                .class
                .as_deref()
                .is_some_and(|class| class.split_whitespace().next() == Some("BLOCK"))
        {
            touches.insert(model.nets[net as usize].name.clone());
        }
    }
    Ok(touches)
}

fn violating(report: &AntennaReport) -> BTreeSet<String> {
    report
        .nets
        .iter()
        .filter(|net| net.violated)
        .map(|net| net.net.clone())
        .collect()
}
fn eligible(report: &AntennaReport, touches: &BTreeSet<String>) -> Vec<String> {
    let violated = violating(report);
    report
        .selection
        .as_ref()
        .map_or_else(Vec::new, |selection| {
            selection
                .coverage
                .iter()
                .filter(|net| {
                    violated.contains(&net.net)
                        && !touches.contains(&net.net)
                        && !net.model_partial
                        && net.observation == NetObservation::Observed
                })
                .map(|net| net.net.clone())
                .collect()
        })
}

/// Apply the existing first-violating-layer restriction before spending a
/// ranked attempt. Keep all rows for evaluation and final coverage.
fn eligible_ranked(
    report: &AntennaReport,
    touches: &BTreeSet<String>,
    prep: &Prepared,
) -> Vec<String> {
    let layers: BTreeMap<&str, usize> = prep
        .input
        .layers
        .iter()
        .enumerate()
        .map(|(id, layer)| (layer.name.as_str(), id))
        .collect();
    let mut first: BTreeMap<&str, usize> = BTreeMap::new();
    let mut pin_cut = BTreeSet::new();
    for row in report.checks.iter().filter(|row| row.violated) {
        let Some(&id) = layers.get(row.layer.as_str()) else {
            pin_cut.insert(row.net.as_str());
            continue;
        };
        let existing = first.entry(row.net.as_str()).or_insert(id);
        if prep.positions[id] < prep.positions[*existing] {
            *existing = id;
        }
    }
    let upper: BTreeSet<_> = prep.input.vias.iter().map(|via| via.lower).collect();
    eligible(report, touches)
        .into_iter()
        .filter(|net| {
            !pin_cut.contains(net.as_str())
                && first.get(net.as_str()).is_some_and(|&id| {
                    prep.input.layers[id].vertical.is_some() && upper.contains(&(id as u32))
                })
        })
        .collect()
}
fn charge(work: &mut usize, add: usize, cap: usize) -> Result<()> {
    *work = work
        .checked_add(add)
        .filter(|&n| n <= cap)
        .ok_or_else(|| Error::Budget("ANTENNA_GROUP_REPAIR: aggregate work".into()))?;
    Ok(())
}

/// Reproduce bounded grouped jumper decisions in one daemonless native process.
///
/// Preserve every repair decision, legacy per-operation check and budget.
/// Repairs edit the routes in memory as logical revisions; the final state is
/// validated in full and committed once (see the module notes). Reports are
/// compact JSON and hold the violated rows unless the plan asks for all. The
/// output directory must not exist. Failure commits nothing and leaves partial
/// evidence; only a successfully written summary completes the operation.
///
/// # Errors
/// Fails on a base-revision conflict, invalid plan, stale sources, model/geometry
/// limits, aggregate budgets, or I/O errors. Foundry signoff is never inferred.
#[allow(clippy::too_many_lines)]
pub fn repair_antenna_groups(
    workspace: &Path,
    base_rev: &str,
    plan: &GroupRepairPlan,
    limits: &Limits,
) -> Result<GroupRepairSummary> {
    plan.validate()?;
    let started = Instant::now();
    let ranked = plan.ranked.as_ref();
    let (mut session, prep) = Session::open(
        workspace,
        base_rev,
        limits,
        ranked.map_or_else(SessionModel::default, |ranked| SessionModel {
            pdk: ranked.pdk,
            path: Some(&ranked.cut_area_model),
            source: Some(&ranked.source_sha256),
            ..SessionModel::default()
        }),
    )?;
    trace(|| format!("open {:.3}s", started.elapsed().as_secs_f64()));
    let per_work = AntennaRequest::default().max_work;
    let max_planner_work = ranked.map(|ranked| ranked.max_planner_work);
    let session_limits = planner_limits(
        &session
            .metadata
            .physical
            .as_ref()
            .and_then(|p| p.routing.as_ref())
            .ok_or_else(|| super::fail("NO_ROUTING", "route first"))?
            .config
            .limits,
        per_work,
        max_planner_work,
    );
    // The planner's spatial and rule ledgers can each reach the limit.
    // Preserve the original reservation for an ordinary inventory pass.
    let planner_bound = 2 * ranked.map_or(per_work, |_| session_limits.max_comparisons);
    let repair_bound = 2 * per_work + planner_bound;
    let before_repair_bound = repair_bound + ranked.map_or(0, |_| per_work);
    let mut planner = None;
    fs::create_dir(&plan.output)?;
    let p = &plan.policy;
    let full_rows = plan.full_rows;
    // Reserve bounded summary/selection metadata in the aggregate output budget.
    let mut output = Output {
        directory: plan.output.clone(),
        bytes: 0,
        count: 0,
        max_bytes: p.max_report_bytes.saturating_sub(16 << 20),
        max_count: p.max_commands,
    };
    let tick = Instant::now();
    let initial = session.inventory(&prep)?;
    output.write("inventory-initial", &initial, false)?;
    let inventory_seconds = tick.elapsed().as_secs_f64();
    let names: Vec<_> = initial
        .nets
        .iter()
        .map(|net| net.canonical_name.clone())
        .collect();
    if names.is_empty() {
        return Err(super::fail(
            "ANTENNA_GROUP_REPAIR",
            "empty routed inventory",
        ));
    }
    let tick = Instant::now();
    let (initial_model_path, _) = output.write("model-initial", session.model()?, false)?;
    let initial_model = super::report::fingerprint(session.model()?)?;
    let model_seconds = tick.elapsed().as_secs_f64();
    let touches = macro_touches(&session)?;
    let groups: Vec<_> = if let Some(ranked) = ranked {
        if let Some(name) = ranked
            .groups
            .iter()
            .flatten()
            .find(|name| names.binary_search(name).is_err())
        {
            return Err(super::fail(
                "ANTENNA_SELECTION",
                format!("ranked net {name} has no routed canonical identity"),
            ));
        }
        ranked.groups.iter().map(Vec::as_slice).collect()
    } else {
        names.chunks(p.group_names).collect()
    };
    let eligible_group = |report: &AntennaReport| {
        if ranked.is_some() {
            eligible_ranked(report, &touches, &prep)
        } else {
            eligible(report, &touches)
        }
    };
    if groups.len() > p.max_groups {
        return Err(Error::Budget("ANTENNA_GROUP_REPAIR: groups".into()));
    }
    let mut attempts = Vec::new();
    let mut total_jumpers = 0usize;
    let mut work = 0usize;
    let mut reported_work = 0usize;
    let mut validation_work = 0usize;
    let mut futile = BTreeSet::new();
    let mut skipped = 0usize;
    let mut stop = None;
    let mut check_seconds = 0.0f64;
    let mut attempt_seconds = 0.0f64;
    let (mut checks_total, mut repairs_total) = (0.0f64, 0.0f64);
    let remaining = || plan.deadline_seconds as f64 - started.elapsed().as_secs_f64();
    let reserve = |seconds: f64| {
        1.5 * (inventory_seconds + model_seconds + groups.len() as f64 * seconds) + 60.0
    };
    for round in 0..plan.max_rounds {
        let mut changed = false;
        for (group, names) in groups.iter().enumerate() {
            if remaining() < reserve(check_seconds) + 1.5 * check_seconds {
                stop = Some("deadline_reserve");
                break;
            }
            if per_work > p.max_cumulative_work.saturating_sub(work) {
                return Err(Error::Budget(
                    "ANTENNA_GROUP_REPAIR: check work admission".into(),
                ));
            }
            let tick = Instant::now();
            let mut report = session.check(&prep, names)?;
            output.write_check(
                &format!("round-{round}-group-{group}"),
                &mut report,
                full_rows,
            )?;
            charge(&mut work, report.stats.work, p.max_cumulative_work)?;
            reported_work += report.stats.work;
            check_seconds = check_seconds.max(tick.elapsed().as_secs_f64());
            checks_total += tick.elapsed().as_secs_f64();
            let selected = eligible_group(&report);
            drop(report);
            if selected.is_empty() {
                continue;
            }
            if futile.contains(&selected) {
                skipped += 1;
                continue;
            }
            if attempts.len() >= p.max_attempts {
                stop = Some("attempt_budget");
                break;
            }
            if total_jumpers >= p.max_total_jumpers {
                stop = Some("jumper_budget");
                break;
            }
            if before_repair_bound > p.max_cumulative_work.saturating_sub(work) {
                stop = Some("work_budget");
                break;
            }
            if remaining() < reserve(check_seconds) + attempt_seconds.max(2.0 * check_seconds) {
                stop = Some("deadline_reserve");
                break;
            }
            let tick = Instant::now();
            let mut before = session.check(&prep, &selected)?;
            if eligible_group(&before) != selected || violating(&before).len() != selected.len() {
                return Err(super::fail(
                    "ANTENNA_GROUP_REPAIR",
                    "fresh supported obligations changed",
                ));
            }
            let before_bytes = output.write_check(
                &format!("repair-{}-before", attempts.len()),
                &mut before,
                full_rows,
            )?;
            charge(&mut work, before.stats.work, p.max_cumulative_work)?;
            reported_work += before.stats.work;
            if repair_bound > p.max_cumulative_work.saturating_sub(work) {
                return Err(Error::Budget(
                    "ANTENNA_GROUP_REPAIR: repair work admission".into(),
                ));
            }
            let base = session.metadata.revision.clone();
            let repair_tick = Instant::now();
            let repair = session.repair(
                &prep,
                &mut planner,
                &session_limits,
                &selected,
                &before,
                before_bytes,
                p.max_total_jumpers - total_jumpers,
                max_planner_work,
                AntennaRequest::default(),
                Default::default(),
            )?;
            drop(before);
            repairs_total += repair_tick.elapsed().as_secs_f64();
            trace(|| {
                format!(
                    "repair {} {:.3}s jumpers {} planner_work {}",
                    attempts.len(),
                    repair_tick.elapsed().as_secs_f64(),
                    repair.jumpers.len(),
                    repair.stats.planner_work
                )
            });
            output.write(&format!("repair-{}", attempts.len()), &repair, false)?;
            let reported = repair
                .stats
                .antenna_work
                .checked_add(repair.stats.planner_work)
                .ok_or_else(|| {
                    Error::Budget("ANTENNA_GROUP_REPAIR: repair work overflow".into())
                })?;
            if repair.stats.antenna_work > per_work || repair.stats.planner_work > planner_bound {
                return Err(Error::Budget(
                    "ANTENNA_GROUP_REPAIR: repair work bounds".into(),
                ));
            }
            charge(&mut work, reported + per_work, p.max_cumulative_work)?;
            reported_work += reported;
            validation_work += per_work;
            total_jumpers += repair.jumpers.len();
            if repair.revision != base {
                changed = true;
            } else {
                futile.insert(selected.clone());
            }
            attempts.push(GroupRepairAttempt {
                round,
                group,
                base_revision: base,
                revision: repair.revision.clone(),
                selected_nets: selected,
                jumpers: repair.jumpers.len(),
            });
            attempt_seconds = attempt_seconds.max(tick.elapsed().as_secs_f64());
        }
        if stop.is_some() || !changed {
            break;
        }
    }
    trace(|| {
        format!(
            "rounds done {:.3}s (checks {checks_total:.3}s repairs {repairs_total:.3}s)",
            started.elapsed().as_secs_f64()
        )
    });
    let final_inventory = session.inventory(&prep)?;
    if final_inventory.nets != initial.nets
        || final_inventory.excluded_nonlogical_supply_tie_count
            != initial.excluded_nonlogical_supply_tie_count
    {
        return Err(super::fail(
            "ANTENNA_GROUP_REPAIR",
            "routed membership changed",
        ));
    }
    output.write("inventory-final", &final_inventory, false)?;
    if super::report::fingerprint(session.model()?)? != initial_model {
        return Err(super::fail(
            "ANTENNA_GROUP_REPAIR",
            "logical connectivity changed",
        ));
    }
    // The connectivity model is unchanged (fingerprint above): same bytes.
    output.link("model-final", &initial_model_path, session.model()?)?;
    let mut violations = BTreeSet::new();
    let mut partial = false;
    let mut observations = BTreeMap::new();
    let tick = Instant::now();
    // Final checks of one state are independent: evaluate a batch of groups
    // on the pool, then account and write them in group order.
    let batch = rayon::current_num_threads().clamp(1, 16) * 2;
    for (first, chunk) in groups
        .chunks(batch)
        .enumerate()
        .map(|(i, c)| (i * batch, c))
    {
        if ranked.is_some()
            && chunk.len().saturating_mul(per_work) > p.max_cumulative_work.saturating_sub(work)
        {
            return Err(Error::Budget(
                "ANTENNA_GROUP_REPAIR: final check window work admission".into(),
            ));
        }
        use rayon::prelude::*;
        let reports: Vec<Result<AntennaReport>> = chunk
            .par_iter()
            .map(|names| session.check(&prep, names))
            .collect();
        for (offset, report) in reports.into_iter().enumerate() {
            let group = first + offset;
            if per_work > p.max_cumulative_work.saturating_sub(work) {
                return Err(Error::Budget(
                    "ANTENNA_GROUP_REPAIR: final check work admission".into(),
                ));
            }
            let mut report = report?;
            output.write_check(&format!("final-group-{group}"), &mut report, full_rows)?;
            charge(&mut work, report.stats.work, p.max_cumulative_work)?;
            reported_work += report.stats.work;
            violations.extend(violating(&report));
            if let Some(selection) = &report.selection {
                partial |= !report.unsupported.is_empty() || report.status == "subset_partial";
                for net in &selection.coverage {
                    partial |= net.model_partial || net.observation != NetObservation::Observed;
                    let key = match net.observation {
                        NetObservation::Observed => "observed",
                        NetObservation::NoGeometry => "no_geometry",
                        NetObservation::NoGateArea => "no_gate_area",
                        NetObservation::NoApplicableRuleObservation => {
                            "no_applicable_rule_observation"
                        }
                    };
                    *observations.entry(key.to_owned()).or_insert(0) += 1;
                }
            }
        }
    }
    trace(|| format!("final checks {:.3}s", tick.elapsed().as_secs_f64()));
    if started.elapsed().as_secs() > plan.deadline_seconds {
        return Err(super::fail("ANTENNA_GROUP_REPAIR", "deadline exceeded"));
    }
    let tick = Instant::now();
    let committed = session.commit(&prep)?;
    trace(|| format!("validate + commit {:.3}s", tick.elapsed().as_secs_f64()));
    let unresolved: Vec<_> = violations.difference(&touches).cloned().collect();
    let summary = GroupRepairSummary {
        schema: "rustroad.antenna-group-repair-result.v2",
        status: if ranked.is_some() && unresolved.is_empty() {
            "subset_complete"
        } else if ranked.is_some() {
            "subset_unresolved"
        } else if unresolved.is_empty() {
            "complete"
        } else {
            "unresolved"
        },
        initial_revision: base_rev.to_owned(),
        final_revision: session.metadata.revision.clone(),
        logical_revisions: session.logical as usize,
        committed_revision: committed,
        check_rows: if full_rows { "all" } else { "violated" },
        scope: if ranked.is_some() {
            "selected_supported_nets"
        } else {
            "supported_standard_cell_subset"
        },
        route_scope: "all_signal_nets",
        inventory_status: "complete",
        native_analysis_status: if ranked.is_some() && partial {
            "subset_partial"
        } else if ranked.is_some() && violations.is_empty() {
            "subset_clean"
        } else if ranked.is_some() {
            "subset_violated"
        } else if partial {
            "partial"
        } else if violations.is_empty() {
            "clean"
        } else {
            "violated"
        },
        whole_layout_antenna_status: "unchecked",
        drc_status: "unchecked",
        corner: "not_applicable",
        wire_model: "none",
        unconstrained_endpoints: None,
        requires_full_revalidation: true,
        attempts,
        groups: groups.len(),
        observations,
        excluded_macro_touch: violations.intersection(&touches).cloned().collect(),
        unresolved_supported_nets: unresolved,
        total_jumpers,
        stop_reason: stop,
        skipped_futile_groups: skipped,
        reported_work,
        unreported_validation_work_upper_bound: validation_work,
        work_budget_charge: work,
        report_bytes: output.bytes,
        wall_seconds: started.elapsed().as_secs_f64(),
    };
    output.max_bytes = p.max_report_bytes;
    // Final lineage metadata does not consume the legacy operation counter.
    output.max_count += 1;
    output.write("summary", &summary, true)?;
    trace(|| format!("done {:.3}s", started.elapsed().as_secs_f64()));
    Ok(summary)
}
