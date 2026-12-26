//! Locked, immutable disk snapshots. Only HEAD publication changes visible state.
use fs2::FileExt;
use memmap2::Mmap;
use rustroad_core::{Design, Limits, Placed};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub mod access_test;
pub mod antenna;
pub mod clock;
mod connections;
pub mod eco;
pub mod extract;
pub mod floorplan;
pub mod gds;
pub mod gds_merge;
pub mod geometry;
pub mod input_buffer;
pub mod latchup_density;
mod layout_input;
mod layout_output;
pub mod lef_export;
pub mod macro_place;
pub mod macro_supply;
pub mod metal_fill;
pub mod netlist_export;
pub mod pdk;
pub mod physical;
pub mod pin_plan;
pub mod placement_diagnostics;
pub mod placement_seed;
mod port_ties;
mod receipt;
pub mod resize;
pub mod routing;
mod segmented_supply;
mod storage;
pub mod ties;
pub use receipt::{
    RECEIPT_DIR, Receipt, VALIDATION_EPOCH, Validation, build_identity, force_validate,
    receipt_path, set_force_validate,
};
use rustroad_core::connectivity::{ConnectedDesign, PinOwner};

/// design.json cap (also bounds the schema-5 mirrors). 64 MiB holds the
/// netlist, connectivity and filler records of ~25k-instance blocks; route
/// records of schema 6 live in routes.rbin (`routing::MAX_ROUTE_TABLE_BYTES`).
pub const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const LEGACY_RECORD_BYTES: usize = 40;
const RECORD_BYTES: usize = 48;
const MAX_ORPHAN_SLOTS: u64 = 128;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("IO_ERROR: {0}")]
    Io(#[from] std::io::Error),
    #[error("INVALID_JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Design(#[from] rustroad_core::Error),
    #[error("REVISION_CONFLICT: expected {expected}, workspace HEAD is {actual}")]
    Conflict { expected: String, actual: String },
    #[error("INVALID_WORKSPACE: {0}")]
    Invalid(String),
    #[error("BUDGET_EXCEEDED: {0}")]
    Budget(String),
    /// Coded stream-export failure (e.g. GDS_ODD_COORDINATE, GDS_CELL_MISSING).
    #[error("{code}: {message}")]
    Gds { code: &'static str, message: String },
    /// Coded failure of a file-only command (hold-eco, apply-eco,
    /// antenna-eco) or of a command's own input file: no workspace is
    /// involved, so the code is never INVALID_WORKSPACE (e.g. STALE_REPORT,
    /// ECO_APPLY, TIMING_REPORT, OUTPUT_PATH).
    #[error("{code}: {message}")]
    Input { code: &'static str, message: String },
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Imported,
    Placed,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<storage::Tables>,
    pub format_version: u32,
    /// Schema 7 instance records wrap the existing logical payload (1..=6).
    /// Older schema 7 side-table snapshots have only tables.logical_version
    /// and still use 40-byte instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_version: Option<u32>,
    pub revision: String,
    pub parent_revision: String,
    pub stage: Stage,
    pub design: Design,
    pub expansions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical: Option<pdk::PhysicalBundle>,
}
#[derive(Debug, Serialize)]
pub struct Summary {
    pub revision: String,
    pub stage: Stage,
    pub design: String,
    pub cells: usize,
    pub rows: usize,
    pub expansions: usize,
    pub placement_status: &'static str,
    pub drc_status: &'static str,
    pub lvs_status: &'static str,
    pub routing_status: &'static str,
    pub corner: &'static str,
    pub wire_model: &'static str,
    pub unconstrained_endpoints: Option<usize>,
    pub nets: Option<usize>,
    pub pins: Option<usize>,
    pub masters: Option<usize>,
    pub connectivity_status: &'static str,
    pub power_grid_status: &'static str,
    pub io_placement_status: &'static str,
    pub diagnostics: Vec<pdk::Diagnostic>,
    pub inserted_tie_cells: Option<usize>,
    pub inserted_port_buffers: Option<usize>,
    pub inserted_input_buffers: Option<usize>,
    pub filler_cells: Option<usize>,
    pub rail_continuity_status: &'static str,
    pub body_bias_status: &'static str,
    pub tap_cells: Option<usize>,
    pub tap_placement_status: &'static str,
    pub clock_buffers: Option<usize>,
    pub clock_topology_status: &'static str,
    pub clock_constraint_status: &'static str,
    pub routed_nets: Option<usize>,
    pub routing_segments: Option<usize>,
    pub routing_expansions: Option<usize>,
    /// Analytic placement record (absent for fixed-order packing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<physical::PlacementReport>,
    /// Track-router memory estimate of this route command (route only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_memory: Option<routing::RouteMemory>,
    /// ECO route only: the prior routing offered to the router.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eco_prior: Option<routing::EcoPrior>,
}
impl Metadata {
    fn record_bytes(&self) -> usize {
        if self.payload_version.is_some() {
            RECORD_BYTES
        } else {
            LEGACY_RECORD_BYTES
        }
    }

    pub fn summary(&self) -> Summary {
        Summary {
            revision: self.revision.clone(),
            stage: self.stage.clone(),
            design: self.design.name.clone(),
            cells: self.design.cells.len(),
            rows: self.design.rows.len(),
            expansions: self.expansions,
            placement_status: if self.stage == Stage::Placed {
                "placed_unverified"
            } else {
                "not_run"
            },
            drc_status: "unchecked",
            lvs_status: "unchecked",
            routing_status: match self.physical.as_ref().and_then(|p| p.routing.as_ref()) {
                Some(r) if r.scope == routing::RouteScope::Clock => "clock_geometry_checked",
                Some(_) => "signal_geometry_checked",
                None => "not_run",
            },
            corner: "not_applicable",
            wire_model: "none",
            unconstrained_endpoints: None,
            nets: self.physical.as_ref().map(|p| p.connectivity.nets.len()),
            pins: self.physical.as_ref().map(|p| p.connectivity.pins.len()),
            masters: self.physical.as_ref().map(|p| p.connectivity.masters.len()),
            connectivity_status: if self.physical.is_some() {
                "linked_unverified"
            } else {
                "not_imported"
            },
            power_grid_status: if self.physical.as_ref().is_some_and(|p| p.state.is_some()) {
                "primary_grid_generated"
            } else {
                "unchecked"
            },
            io_placement_status: if self.physical.as_ref().is_some_and(|p| p.state.is_some()) {
                "placed_geometry_checked"
            } else {
                "not_placed"
            },
            diagnostics: self
                .physical
                .as_ref()
                .map_or_else(Vec::new, |p| p.diagnostics.clone()),
            inserted_tie_cells: self
                .physical
                .as_ref()
                .and_then(|p| p.ties.as_ref().map(|t| t.new_cells)),
            inserted_port_buffers: self.physical.as_ref().map(|p| p.port_buffers.len()),
            inserted_input_buffers: self
                .physical
                .as_ref()
                .and_then(|p| p.input_buffers.as_ref().map(|r| r.buffers.len())),
            filler_cells: self
                .physical
                .as_ref()
                .and_then(|p| p.state.as_ref().map(|s| s.fillers_added)),
            rail_continuity_status: if self.physical.as_ref().is_some_and(|p| p.state.is_some()) {
                "geometry_checked"
            } else {
                "unchecked"
            },
            body_bias_status: if self
                .physical
                .as_ref()
                .is_some_and(|p| p.state.as_ref().is_some_and(|s| s.tap.is_some()))
            {
                "tap_inserted_contact_unverified"
            } else if self.physical.as_ref().is_some_and(|p| p.config.is_some()) {
                "logically_connected"
            } else {
                "unchecked"
            },
            tap_cells: self.physical.as_ref().map(|p| p.generated_taps.len()),
            tap_placement_status: if self
                .physical
                .as_ref()
                .is_some_and(|p| p.state.as_ref().is_some_and(|s| s.tap.is_some()))
            {
                "geometry_checked"
            } else {
                "unchecked"
            },
            clock_buffers: self
                .physical
                .as_ref()
                .and_then(|p| p.clock_tree.as_ref().map(|t| t.buffers.len())),
            clock_topology_status: if self
                .physical
                .as_ref()
                .is_some_and(|p| p.clock_tree.is_some())
            {
                if self.physical.as_ref().is_some_and(|p| p.routing.is_some()) {
                    "routed_geometry_checked"
                } else {
                    "unrouted_topology_checked"
                }
            } else {
                "not_run"
            },
            clock_constraint_status: if self
                .physical
                .as_ref()
                .and_then(|p| p.clock_tree.as_ref())
                .is_some_and(|c| c.constraints.is_some())
            {
                "explicit_sdc"
            } else {
                "unverified"
            },
            routed_nets: self
                .physical
                .as_ref()
                .and_then(|p| p.routing.as_ref().map(|r| r.routes.nets.len())),
            routing_segments: self.physical.as_ref().and_then(|p| {
                p.routing
                    .as_ref()
                    .map(|r| r.routes.wires.len() + r.routes.vias.len())
            }),
            routing_expansions: self
                .physical
                .as_ref()
                .and_then(|p| p.routing.as_ref().map(|r| r.routes.stats.expansions)),
            placement: self.physical.as_ref().and_then(|p| p.placement.clone()),
            route_memory: None,
            eco_prior: None,
        }
    }
}

pub struct Snapshot {
    // Held while mappings are alive; readers must never observe an unpublished snapshot.
    _lock: File,
    metadata: Metadata,
    map: Mmap,
    _connections: Option<ConnectionMaps>,
    _layout: Option<Mmap>,
    _routing: Option<Mmap>,
    validation: Validation,
    /// Receipt-backed read without route records (`ReadOptions::routes`).
    routes_deferred: bool,
}
struct ConnectionMaps {
    _pins: Option<Mmap>,
    _net_offsets: Mmap,
    _net_pins: Option<Mmap>,
}
impl Snapshot {
    /// Move the owned IR into a mutation while retaining its exclusive lock.
    /// The caller keeps the returned lock alive through revision publication.
    pub(crate) fn into_metadata(self) -> (File, Metadata) {
        let Self {
            _lock, metadata, ..
        } = self;
        (_lock, metadata)
    }
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
    /// How this snapshot's semantic validity was established.
    pub fn validation(&self) -> &Validation {
        &self.validation
    }
    /// True when the route records were not decoded (see `ReadOptions`).
    pub fn routes_deferred(&self) -> bool {
        self.routes_deferred
    }
    fn require_routes(&self) -> Result<()> {
        if self.routes_deferred {
            return Err(Error::Invalid(
                "snapshot was read without its route records".into(),
            ));
        }
        Ok(())
    }
    pub fn records(&self) -> impl ExactSizeIterator<Item = Placed> + '_ {
        self.map
            .chunks_exact(self.metadata.record_bytes())
            .map(decode_record)
    }
    pub fn summary(&self) -> Summary {
        let mut summary = self.metadata.summary();
        if self.routes_deferred
            && let Some(table) = self
                .metadata
                .physical
                .as_ref()
                .and_then(|p| p.routing.as_ref())
                .and_then(|r| r.table.as_ref())
        {
            // The receipt-bound route table records exactly these counts.
            summary.routed_nets = Some(table.nets);
            summary.routing_segments = Some(table.wires + table.vias);
        }
        summary
    }
    pub fn export_def(&self, output: &mut impl Write) -> Result<()> {
        self.require_routes()?;
        if self.metadata.stage != Stage::Placed {
            return Err(Error::Invalid(
                "place the design before exporting DEF".into(),
            ));
        }
        let records = self.records().collect::<Vec<_>>();
        if let Some(physical) = &self.metadata.physical {
            if physical.config.is_some() {
                crate::physical::export_def(&self.metadata.design, &records, physical, output)?;
            } else {
                rustroad_core::connectivity::write_connected_def(
                    &self.metadata.design,
                    &records,
                    &physical.connectivity,
                    &pdk::connection_limits(&self.metadata.design)?,
                    output,
                )?;
            }
        } else {
            rustroad_core::write_def(&self.metadata.design, &records, output)?;
        }
        Ok(())
    }
    pub fn export_verilog(&self, output: &mut impl Write) -> Result<()> {
        self.export_verilog_with_power(false, output)
    }
    pub fn export_verilog_with_power(
        &self,
        include_power: bool,
        output: &mut impl Write,
    ) -> Result<()> {
        self.export_verilog_bounded(
            if include_power {
                netlist_export::SupplyMode::Powered
            } else {
                netlist_export::SupplyMode::Logical
            },
            &netlist_export::ExportLimits::default(),
            output,
        )
    }
    /// Export with explicit structural, output, work and whole-process memory limits.
    ///
    /// # Errors
    /// Rejects missing physical data, malformed records and exhausted export limits.
    pub fn export_verilog_bounded(
        &self,
        mode: netlist_export::SupplyMode,
        limits: &netlist_export::ExportLimits,
        output: &mut impl Write,
    ) -> Result<()> {
        let physical = self
            .metadata
            .physical
            .as_ref()
            .ok_or_else(|| Error::Invalid("no mapped netlist imported".into()))?;
        crate::netlist_export::write(physical, mode, limits, output)?;
        Ok(())
    }
    pub fn connectivity(&self) -> Option<&ConnectedDesign> {
        self.metadata.physical.as_ref().map(|p| &p.connectivity)
    }
}

pub fn read_design(path: &Path, limits: &Limits) -> Result<Design> {
    let design: Design = serde_json::from_slice(&read_bounded(path, MAX_METADATA_BYTES)?)?;
    design.validate(limits)?;
    Ok(design)
}

pub fn init(path: &Path, base_rev: &str, design: Design, limits: &Limits) -> Result<Summary> {
    let lock = lock(path, true, true)?;
    let current = head(path)?;
    check_base(base_rev, &current)?;
    if current != "rev0" {
        return Err(Error::Invalid("workspace is already initialized".into()));
    }
    design.validate(limits)?;
    // Programmatic callers receive the same metadata byte cap as CLI imports.
    drop(serialize_bounded(&design)?);
    let records = rustroad_core::snapshot_records(&design, limits)?;
    let metadata = Metadata {
        tables: None,
        payload_version: None,
        format_version: 1,
        revision: String::new(),
        parent_revision: current,
        stage: Stage::Imported,
        design,
        expansions: 0,
        physical: None,
    };
    let result = commit(path, metadata, &records)?;
    drop(lock);
    Ok(result)
}

pub fn place(path: &Path, base_rev: &str, limits: &Limits) -> Result<Summary> {
    place_weighted(path, base_rev, limits, None)
}

pub fn place_weighted(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    weights: Option<&Path>,
) -> Result<Summary> {
    place_with(path, base_rev, limits, weights, None)
}

/// `place` with optional timing-driven net weights (`rustroad.net-weights.v1`).
/// The weights are stored with the physical bundle so that every later
/// re-placement of the workspace (clock-tree insertion) uses the same ones;
/// `None` keeps whatever the workspace already has.
/// `place` with optional timing-driven net weights and an ECO placement
/// seed (`rustroad.placement-seed.v1`, e.g. the previous layout); both are
/// stored with the physical bundle like the weights.
pub fn place_with(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    weights: Option<&Path>,
    seed: Option<&Path>,
) -> Result<Summary> {
    place_with_device(
        path,
        base_rev,
        limits,
        weights,
        seed,
        rusteda_compute::device::DeviceChoice::Cpu,
    )
}

/// Like [`place_with`], with explicit accelerator selection (`--device`) for electrostatic placement.
pub fn place_with_device(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    weights: Option<&Path>,
    seed: Option<&Path>,
    device: rusteda_compute::device::DeviceChoice,
) -> Result<Summary> {
    place_with_feedback(path, base_rev, limits, weights, seed, device, None)
}

/// Timing is supplied by the caller so neither core nor workspace links STA.
pub fn place_with_feedback(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    weights: Option<&Path>,
    seed: Option<&Path>,
    device: rusteda_compute::device::DeviceChoice,
    feedback: Option<&mut physical::PlacementTiming<'_>>,
) -> Result<Summary> {
    let seed = match seed {
        Some(file) => {
            let bytes = read_bounded(file, 64 << 20)?;
            let s: physical::PlacementSeed = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Invalid(format!("placement seed: {e}")))?;
            s.validate()?;
            Some(s)
        }
        None => None,
    };
    let weights = match weights {
        Some(file) => {
            let bytes = read_bounded(file, 64 << 20)?;
            let w: physical::NetWeights = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Invalid(format!("net weights: {e}")))?;
            w.validate()?;
            Some(w)
        }
        None => None,
    };
    let lock = lock(path, false, true)?;
    let current = head(path)?;
    check_base(base_rev, &current)?;
    let snapshot = load(path, lock, limits)?;
    let (_lock, mut metadata) = snapshot.into_metadata();
    if feedback.is_some()
        && (seed.is_some()
            || weights.is_some()
            || metadata.physical.as_ref().is_none_or(|b| {
                b.placement_seed.is_some()
                    || b.config
                        .as_ref()
                        .and_then(|c| c.placer.as_ref())
                        .and_then(|p| p.electrostatic.as_ref())
                        .and_then(|c| c.overflow_target_milli)
                        .is_none()
            }))
    {
        return Err(Error::Invalid(
            "timing placement requires unseeded adaptive global placement".into(),
        ));
    }
    if let Some(w) = weights {
        let bundle = metadata.physical.as_mut().ok_or_else(|| {
            Error::Invalid("net weights need a physical (import-pdk) workspace".into())
        })?;
        if bundle.config.as_ref().is_none_or(|c| c.placer.is_none()) {
            return Err(Error::Invalid(
                "net weights need the analytic placer (physical config `placer`)".into(),
            ));
        }
        bundle.net_weights = Some(w);
    }
    if let Some(sd) = seed {
        let bundle = metadata.physical.as_mut().ok_or_else(|| {
            Error::Invalid("a placement seed needs a physical (import-pdk) workspace".into())
        })?;
        if bundle.config.as_ref().is_none_or(|c| c.placer.is_none()) {
            return Err(Error::Invalid(
                "a placement seed needs the analytic placer (physical config `placer`)".into(),
            ));
        }
        bundle.placement_seed = Some(sd);
    }
    let supply = if let Some(bundle) = &mut metadata.physical
        && bundle.config.is_some()
    {
        crate::physical::clear_fillers(&mut metadata.design, bundle)?;
        Some(physical::plan_supply(
            &metadata.design,
            bundle,
            limits.max_expansions,
        )?)
    } else {
        None
    };
    let placement = rustroad_core::place_design_cpu_ref(&metadata.design, limits)?;
    let mut records = placement.cells;
    let mut expansions = placement.expansions;
    if let Some(bundle) = &mut metadata.physical
        && bundle.config.is_some()
    {
        let (p, e) = crate::physical::prepare_with_device(
            &mut metadata.design,
            bundle,
            records,
            limits,
            device,
            supply.expect("planned physical supply"),
            feedback,
        )?;
        records = p;
        expansions = expansions
            .checked_add(e)
            .ok_or_else(|| Error::Budget("placement work overflow".into()))?;
    }
    if expansions > limits.max_expansions {
        return Err(Error::Budget(
            "physical placement expansions exceeded".into(),
        ));
    }
    metadata.parent_revision = current;
    metadata.stage = Stage::Placed;
    metadata.expansions = expansions;
    // Keep the exclusive lock for the entire calculation and publication.
    commit(path, metadata, &records)
}

pub fn read(path: &Path, limits: &Limits) -> Result<Snapshot> {
    let lock = lock(path, false, false)?;
    load(path, lock, limits)
}

/// What a read needs beyond the always-present metadata.
#[derive(Clone, Copy, Debug)]
pub struct ReadOptions {
    /// Decode the route records. A receipt-backed read of a command that
    /// never touches routes (inspect, export-verilog) may leave them out; the
    /// summary then reports the counts recorded with the route table, and
    /// route consumers (`Snapshot::export_def`, GDS) refuse the snapshot.
    pub routes: bool,
}
impl Default for ReadOptions {
    fn default() -> Self {
        Self { routes: true }
    }
}

/// `read` with explicit `ReadOptions`.
pub fn read_with(path: &Path, limits: &Limits, options: ReadOptions) -> Result<Snapshot> {
    let lock = lock(path, false, false)?;
    load_with(
        path,
        lock,
        limits,
        None,
        LoadOptions {
            routes: options.routes,
            force: false,
        },
    )
}

/// Read the workspace's current `HEAD` revision label (`rev0`, `rev1`, ...) under a brief shared lock.
///
/// The lock is dropped before returning so external CLI commands and `rusteda flow` are never blocked.
pub fn head_revision(path: &Path) -> Result<String> {
    let _lock = lock(path, false, false)?;
    head(path)
}

/// List published revision labels (`rev1..revN`) present under `revisions/`, sorted numerically.
///
/// The shared lock is released immediately before returning.
pub fn list_revisions(path: &Path) -> Result<Vec<String>> {
    let _lock = lock(path, false, false)?;
    let revisions_dir = path.join("revisions");
    if !revisions_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut pairs: Vec<(u64, String)> = Vec::new();
    for entry in fs::read_dir(&revisions_dir)? {
        let entry = entry?;
        if pairs.len() >= 10_000 {
            return Err(Error::Budget("workspace revision listing limit".into()));
        }
        let name = entry.file_name();
        let Some(label) = name.to_str() else {
            continue;
        };
        if !rustroad_core::valid_handle(label) || !entry.path().join("design.json").is_file() {
            continue;
        }
        if let Ok(num) = revision_number(label)
            && num >= 1
        {
            pairs.push((num, label.to_owned()));
        }
    }
    pairs.sort_by_key(|(num, _)| *num);
    Ok(pairs.into_iter().map(|(_, label)| label).collect())
}

/// Open a specific published historical revision (`rev1..revN`) under a shared lock.
///
/// Callers in interactive viewers should extract owned display state and drop the returned
/// [`Snapshot`] immediately so writers are not blocked by the shared lock.
pub fn read_revision_with(
    path: &Path,
    revision: &str,
    limits: &Limits,
    options: ReadOptions,
) -> Result<Snapshot> {
    if !rustroad_core::valid_handle(revision) || revision_number(revision)? == 0 {
        return Err(Error::Invalid(format!(
            "invalid revision label: {revision}"
        )));
    }
    let lock = lock(path, false, false)?;
    load_revision_with(
        path,
        revision,
        lock,
        limits,
        None,
        LoadOptions {
            routes: options.routes,
            force: false,
        },
    )
}

/// Atomically commit updated fixed macro placements under `--base-rev` optimistic locking.
///
/// Resets any downstream placement/routing state back to [`Stage::Imported`] with fresh unplaced
/// records so a subsequent `place` / `route` pass runs cleanly over the new macro floorplan.
pub fn commit_fixed_placements(
    path: &Path,
    base_rev: &str,
    updates: &std::collections::BTreeMap<String, Option<rustroad_core::fixed::FixedPlacement>>,
    limits: &Limits,
) -> Result<Summary> {
    if updates.is_empty() {
        return Err(Error::Invalid("no fixed placement updates supplied".into()));
    }
    let lock = lock(path, false, true)?;
    let snapshot = load_with(
        path,
        lock,
        limits,
        None,
        LoadOptions {
            routes: false,
            force: false,
        },
    )?;
    let current = snapshot.metadata.revision.clone();
    check_base(base_rev, &current)?;
    let (_lock, mut metadata) = snapshot.into_metadata();
    let mut matched = 0usize;
    for cell in &mut metadata.design.cells {
        if let Some(next_fixed) = updates.get(&cell.name) {
            cell.fixed = *next_fixed;
            matched += 1;
        }
    }
    if matched != updates.len() {
        return Err(Error::Invalid(
            "one or more fixed placement target cells do not exist in design".into(),
        ));
    }
    metadata.design.validate(limits)?;
    rustroad_core::fixed::validate(&metadata.design, limits.max_expansions)?;
    metadata.parent_revision = current;
    metadata.revision.clear();
    metadata.stage = Stage::Imported;
    metadata.expansions = 0;
    if let Some(physical) = metadata.physical.as_mut() {
        physical.state = None;
        physical.routing = None;
        physical.placement = None;
    }
    let records = rustroad_core::snapshot_records(&metadata.design, limits)?;
    commit(path, metadata, &records)
}

/// Outcome of `verify_workspace`.
#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub status: &'static str,
    pub revision: String,
    /// Receipt found before the check: absent, current, or why it was unusable.
    pub previous_receipt: &'static str,
    /// written, current (already matching) or not_requested.
    pub receipt: &'static str,
    pub validator_epoch: u32,
    pub validator_build: String,
}

/// Fully validate the HEAD revision (ignoring any receipt) and optionally
/// stamp it with a receipt, so revisions committed before receipts existed
/// (or by another validator build) are trusted by later reads. `base_rev: None`
/// verifies under a shared lock without writing. `Some(revision)` requires HEAD
/// to match under the exclusive lock before validation or any receipt write;
/// the revision's own files are not modified.
///
/// # Errors
/// Returns a revision conflict for a stale base, or the underlying workspace,
/// validation, resource-budget or I/O error without writing a receipt.
pub fn verify_workspace(
    path: &Path,
    limits: &Limits,
    base_rev: Option<&str>,
) -> Result<VerifyReport> {
    let write_receipt = base_rev.is_some();
    let lock = lock(path, false, write_receipt)?;
    let current = head(path)?;
    if let Some(expected) = base_rev {
        check_base(expected, &current)?;
    }
    let directory = path.join("revisions").join(&current);
    // Whether the receipt on disk (if any) still binds the current bytes.
    let previous = receipt::read(path, &current).and_then(|existing| {
        let maps = receipt::Premapped::open(&directory, &existing).ok_or("receipt_stale")?;
        let design = read_bounded(&directory.join("design.json"), MAX_METADATA_BYTES)
            .map_err(|_| "receipt_stale")?;
        if maps.matches(&existing, &design) {
            Ok(existing)
        } else {
            Err("receipt_stale")
        }
    });
    let snapshot = load_with(
        path,
        lock,
        limits,
        None,
        LoadOptions {
            routes: true,
            force: true,
        },
    )?;
    let fresh = receipt::build(&directory, &snapshot.metadata)?;
    let previous_receipt = match &previous {
        Ok(existing) if *existing == fresh => "current",
        Ok(_) => "receipt_stale",
        Err(reason) => reason,
    };
    let receipt = if !write_receipt {
        "not_requested"
    } else if previous_receipt == "current" {
        "current"
    } else {
        receipt::write(path, &fresh)?;
        "written"
    };
    drop(snapshot);
    Ok(VerifyReport {
        status: "validated",
        revision: current,
        previous_receipt,
        receipt,
        validator_epoch: VALIDATION_EPOCH,
        validator_build: build_identity(),
    })
}

fn lock(path: &Path, create: bool, exclusive: bool) -> Result<File> {
    if create {
        fs::create_dir_all(path)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path.join("workspace.lock"))?;
    if exclusive {
        file.lock_exclusive()?;
    } else {
        FileExt::lock_shared(&file)?;
    }
    Ok(file)
}
fn revision_number(revision: &str) -> Result<u64> {
    let digits = revision
        .strip_prefix("rev")
        .ok_or_else(|| Error::Invalid("invalid revision handle".into()))?;
    let n = digits
        .parse::<u64>()
        .map_err(|_| Error::Invalid("invalid revision handle".into()))?;
    if revision != format!("rev{n}") {
        return Err(Error::Invalid("noncanonical revision handle".into()));
    }
    Ok(n)
}
fn head(path: &Path) -> Result<String> {
    match read_bounded(&path.join("HEAD"), 32) {
        Ok(bytes) => {
            let value = std::str::from_utf8(&bytes)
                .map_err(|_| Error::Invalid("non-UTF8 HEAD".into()))?
                .trim_end_matches('\n');
            if revision_number(value)? == 0 {
                return Err(Error::Invalid("published HEAD cannot be rev0".into()));
            }
            Ok(value.into())
        }
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok("rev0".into()),
        Err(error) => Err(error),
    }
}
fn check_base(expected: &str, actual: &str) -> Result<()> {
    revision_number(expected)?;
    if expected != actual {
        return Err(Error::Conflict {
            expected: expected.into(),
            actual: actual.into(),
        });
    }
    Ok(())
}
fn open_bounded(path: &Path, limit: u64) -> Result<(File, u64)> {
    // Do not block opening an ordinary named pipe supplied as an input file.
    if !fs::metadata(path)?.is_file() {
        return Err(Error::Invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Invalid("input is not a regular file".into()));
    }
    let length = file.metadata()?.len();
    if length > limit {
        return Err(Error::Budget(format!(
            "{} exceeds {limit} byte limit",
            path.display()
        )));
    }
    Ok((file, length))
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let (mut file, length) = open_bounded(path, limit)?;
    let mut bytes = Vec::with_capacity(length as usize);
    Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Budget("file grew while reading".into()));
    }
    Ok(bytes)
}
fn load(path: &Path, lock: File, limits: &Limits) -> Result<Snapshot> {
    load_capped(path, lock, limits, None)
}

/// Additional admission bounds for the explicit antenna-inventory reader.
/// Ordinary snapshot callers retain their existing limits and serialization.
#[derive(Clone, Copy, Debug)]
struct SnapshotCaps {
    route_bytes: u64,
    route_records: usize,
    routed_ids: usize,
    memory_bytes: u64,
    inventory_bytes: u64,
}

impl SnapshotCaps {
    fn admit(&self, metadata_bytes: u64, model_bytes: u64, route_bytes: u64) -> Result<()> {
        let estimate = metadata_bytes
            .saturating_add(model_bytes)
            .saturating_mul(16)
            .saturating_add(route_bytes.saturating_mul(2))
            .saturating_add(256 << 20)
            .saturating_add(self.inventory_bytes);
        if route_bytes > self.route_bytes || estimate > self.memory_bytes {
            return Err(Error::Budget(
                "ANTENNA_INVENTORY: snapshot byte/memory admission".into(),
            ));
        }
        Ok(())
    }

    fn counts(&self, counts: [usize; 5]) -> Result<()> {
        let records = counts
            .into_iter()
            .try_fold(0usize, usize::checked_add)
            .ok_or_else(|| Error::Budget("ANTENNA_INVENTORY: route count overflow".into()))?;
        if records > self.route_records || counts[4] > self.routed_ids {
            return Err(Error::Budget(
                "ANTENNA_INVENTORY: route record/ID admission".into(),
            ));
        }
        Ok(())
    }
}

fn load_capped(
    path: &Path,
    lock: File,
    limits: &Limits,
    caps: Option<SnapshotCaps>,
) -> Result<Snapshot> {
    load_with(path, lock, limits, caps, LoadOptions::FULL)
}

#[derive(Clone, Copy, Debug)]
struct LoadOptions {
    /// Decode route records even when a receipt makes it optional.
    routes: bool,
    /// Ignore any receipt (full validation).
    force: bool,
}
impl LoadOptions {
    const FULL: Self = Self {
        routes: true,
        force: false,
    };
}

/// Integrity work done while design.json is parsed.
enum Hashed {
    /// Receipt digests of design.json and every pre-mapped table.
    Receipt(bool),
    /// Full validation: SHA-256 of a pre-mapped routes.rbin, if present.
    Routes(Option<String>),
}

fn load_with(
    path: &Path,
    lock: File,
    limits: &Limits,
    caps: Option<SnapshotCaps>,
    options: LoadOptions,
) -> Result<Snapshot> {
    let current = head(path)?;
    load_revision_with(path, &current, lock, limits, caps, options)
}

fn load_revision_with(
    path: &Path,
    target_rev: &str,
    lock: File,
    limits: &Limits,
    caps: Option<SnapshotCaps>,
    options: LoadOptions,
) -> Result<Snapshot> {
    let current = target_rev.to_owned();
    if current == "rev0" {
        return Err(Error::Invalid("workspace has no published revision".into()));
    }
    let revision_dir = path.join("revisions").join(&current);
    let metadata_path = revision_dir.join("design.json");
    let metadata_bytes = fs::metadata(&metadata_path)?.len();
    if let Some(caps) = caps {
        caps.admit(metadata_bytes, 0, 0)?;
    }
    // A receipt is only a candidate here; it is trusted after every byte it
    // binds has been hashed and the configuration digest recomputed.
    let mut premapped = receipt::Premapped::empty();
    let mut candidate = None;
    let mut validation = Validation::Full("forced");
    if !(options.force || receipt::force_validate()) {
        match receipt::read(path, &current) {
            Ok(r) => match receipt::Premapped::open(&revision_dir, &r) {
                Some(maps) => {
                    premapped = maps;
                    candidate = Some(r);
                }
                None => validation = Validation::Full("receipt_files_mismatch"),
            },
            Err(reason) => validation = Validation::Full(reason),
        }
    }
    // Full validation: hash routes.rbin (best effort; the regular path below
    // reports any problem) while design.json is parsed.
    let mut routes_map = None;
    if candidate.is_none() {
        routes_map = receipt::map_file(&revision_dir.join(routing::ROUTE_TABLE))
            .ok()
            .flatten();
    }
    let raw = read_bounded(&metadata_path, MAX_METADATA_BYTES)?;
    let (parsed, hashed) = rayon::join(
        || serde_json::from_slice::<Metadata>(&raw),
        || match &candidate {
            Some(r) => Hashed::Receipt(premapped.matches(r, &raw)),
            None => Hashed::Routes(routes_map.as_deref().map(routing::sha256_hex)),
        },
    );
    drop(raw);
    let mut metadata: Metadata = parsed?;
    let mut routes_sha = None;
    let trusted = match hashed {
        Hashed::Receipt(true) => {
            let r = candidate.as_ref().expect("receipt candidate");
            if receipt::config_digest(&metadata)? == r.config_xxh3_128 {
                true
            } else {
                validation = Validation::Full("receipt_config_mismatch");
                false
            }
        }
        Hashed::Receipt(false) => {
            validation = Validation::Full("receipt_digest_mismatch");
            false
        }
        Hashed::Routes(sha) => {
            routes_sha = sha;
            false
        }
    };
    if trusted {
        validation = Validation::Receipt;
    } else {
        // Untrusted: drop pre-mapped tables; the regular checks map them again.
        premapped = receipt::Premapped::empty();
    }
    if let Some(caps) = caps {
        let model_bytes = metadata.tables.as_ref().map_or(0, storage::Tables::bytes);
        let state = metadata.physical.as_ref().and_then(|p| p.routing.as_ref());
        let route_bytes = state.and_then(|r| r.table.as_ref()).map_or(0, |t| t.bytes);
        caps.admit(metadata_bytes, model_bytes, route_bytes)?;
        if let Some(r) = state {
            let counts = r.table.as_ref().map_or(
                [
                    r.routes.wires.len(),
                    r.routes.vias.len(),
                    r.routes.access.len(),
                    r.routes.patches.len(),
                    r.routes.nets.len(),
                ],
                |t| [t.wires, t.vias, t.access, t.patches, t.nets],
            );
            caps.counts(counts)?;
        }
    }
    let format_version = storage::restore(&mut metadata, &revision_dir, limits)?;
    if !matches!(format_version, 1..=6)
        || metadata.revision != current
        || revision_number(&metadata.parent_revision)? >= revision_number(&current)?
    {
        return Err(Error::Invalid("snapshot schema/revision mismatch".into()));
    }
    metadata.design.validate(limits)?;
    if (format_version >= 2) != metadata.physical.is_some()
        || (format_version >= 3)
            != metadata
                .physical
                .as_ref()
                .is_some_and(|p| p.config.is_some())
    {
        return Err(Error::Invalid("connected schema/payload mismatch".into()));
    }
    if (format_version >= 4)
        != metadata.physical.as_ref().is_some_and(|p| {
            p.routing.is_some()
                || p.config
                    .as_ref()
                    .is_some_and(|c| c.tap.is_some() || c.clock.is_some())
        })
    {
        return Err(Error::Invalid("tap schema/configuration mismatch".into()));
    }
    if (format_version >= 5)
        != metadata
            .physical
            .as_ref()
            .is_some_and(|p| p.routing.is_some())
        || (format_version == 6)
            != metadata
                .physical
                .as_ref()
                .and_then(|p| p.routing.as_ref())
                .is_some_and(|r| r.table.is_some() && r.config.track_router.is_some())
    {
        return Err(Error::Invalid("routing schema/payload mismatch".into()));
    }
    // Schema 6: the route records live in the authoritative routes.rbin.
    let mut routes_deferred = false;
    if format_version == 6 {
        let routing = metadata
            .physical
            .as_mut()
            .and_then(|p| p.routing.as_mut())
            .unwrap();
        let table = routing.table.clone().unwrap();
        let r = &routing.routes;
        if table.file != routing::ROUTE_TABLE
            || !r.wires.is_empty()
            || !r.vias.is_empty()
            || !r.access.is_empty()
            || !r.patches.is_empty()
            || !r.nets.is_empty()
        {
            return Err(Error::Invalid(
                "schema 6 routes must live only in routes.rbin".into(),
            ));
        }
        if table.bytes > routing::MAX_ROUTE_TABLE_BYTES {
            return Err(Error::Budget("route table byte cap".into()));
        }
        let length =
            usize::try_from(table.bytes).map_err(|_| Error::Budget("route table length".into()))?;
        let route_path = revision_dir.join(routing::ROUTE_TABLE);
        if trusted && !options.routes {
            // Receipt-bound bytes that this read does not need.
            routes_deferred = true;
        } else {
            let (map, sha) = if trusted {
                (
                    take_table(&mut premapped, &route_path, length)?,
                    routing::RouteSha::Receipt,
                )
            } else {
                match routes_map.take() {
                    // The parallel hash covered exactly this mapping.
                    Some(m) if m.len() == length && fs::metadata(&route_path)?.is_file() => (
                        Some(m),
                        routes_sha
                            .take()
                            .map_or(routing::RouteSha::Compute, routing::RouteSha::Known),
                    ),
                    _ => (map_table(&route_path, length)?, routing::RouteSha::Compute),
                }
            };
            let mut decoded =
                routing::decode_route_table_with(map.as_deref().unwrap_or(&[]), &table, sha)?;
            decoded.stats = routing.routes.stats.clone();
            routing.routes = decoded;
        }
    }
    drop(routes_map);
    let connections = if let Some(physical) = &metadata.physical {
        if trusted {
            pdk::validate_bundle_bounds(physical, &metadata.design)?;
            Some(map_connection_tables(
                &revision_dir,
                &physical.connectivity,
                &mut premapped,
            )?)
        } else {
            pdk::validate_bundle(
                physical,
                &metadata.design,
                &pdk::connection_limits(&metadata.design)?,
            )?;
            Some(read_connection_tables(
                &revision_dir,
                &metadata.design,
                &physical.connectivity,
            )?)
        }
    } else {
        None
    };
    if metadata.stage == Stage::Imported && metadata.expansions != 0 {
        return Err(Error::Invalid(
            "imported snapshot has placement expansions".into(),
        ));
    }
    let expected = metadata
        .design
        .cells
        .len()
        .checked_mul(metadata.record_bytes())
        .ok_or_else(|| Error::Budget("table length overflow".into()))?;
    let map = match premapped.take("instances.rbin", expected) {
        Some(Some(map)) => map,
        _ => {
            let file = File::open(revision_dir.join("instances.rbin"))?;
            if file.metadata()?.len() != expected as u64 {
                return Err(Error::Invalid("instance table length mismatch".into()));
            }
            // SAFETY: writers only create new immutable revision files while holding the
            // workspace lock, and never truncate a published table. Mapping is read-only.
            // External programs must honor this contract; arbitrary outside file mutation
            // is unsupported, as with every mmap-backed workspace.
            #[allow(unsafe_code)]
            let map = unsafe { Mmap::map(&file)? };
            map
        }
    };
    if metadata.record_bytes() == RECORD_BYTES
        && map
            .as_chunks::<RECORD_BYTES>()
            .0
            .iter()
            .any(|record| record[40] > 1 || record[41..] != [0; 7])
    {
        return Err(Error::Invalid(
            "invalid instance mirror flag or reserved bytes".into(),
        ));
    }
    let snapshot = Snapshot {
        _lock: lock,
        metadata,
        map,
        _connections: connections,
        _layout: None,
        _routing: None,
        validation,
        routes_deferred,
    };
    let mut seen = HashSet::with_capacity(snapshot.metadata.design.cells.len());
    for (record, cell) in snapshot.records().zip(&snapshot.metadata.design.cells) {
        if record.id == 0
            || !seen.insert(record.id)
            || record.width != cell.width
            || record.height != cell.height
        {
            return Err(Error::Invalid(
                "instance table identity/dimension mismatch".into(),
            ));
        }
    }
    let mut snapshot = snapshot;
    if snapshot.metadata.stage == Stage::Placed {
        if !trusted {
            check_placed(&snapshot)?;
        }
        if let Some(bundle) = &snapshot.metadata.physical
            && bundle.config.is_some()
        {
            let records = if trusted {
                Vec::new()
            } else {
                snapshot.records().collect::<Vec<_>>()
            };
            if !trusted {
                crate::physical::validate_state(&snapshot.metadata.design, bundle, &records)?;
            }
            let state = bundle.state.as_ref().unwrap();
            let length = crate::physical::table_len(state)?;
            let map = take_table(&mut premapped, &revision_dir.join("physical.rbin"), length)?
                .ok_or_else(|| Error::Invalid("empty prepared geometry table".into()))?;
            crate::physical::validate_table(state, &map)?;
            snapshot._layout = Some(map);
            if !trusted {
                crate::routing::validate_state(&snapshot.metadata.design, bundle, &records)?;
            } else if let Some(routing) = &bundle.routing
                && !snapshot.routes_deferred
            {
                crate::routing::validate_bounds(routing)?;
            }
            if let Some(routing) = bundle.routing.as_ref().filter(|r| r.table.is_none()) {
                let expected = crate::routing::table_bytes(routing)?;
                let map = take_table(
                    &mut premapped,
                    &revision_dir.join("routing.rbin"),
                    expected.len(),
                )?;
                if map.as_ref().map_or(&[][..], |m| &m[..]) != expected {
                    return Err(Error::Invalid("routing table mismatch".into()));
                }
                snapshot._routing = map;
            }
        }
    } else if snapshot
        .metadata
        .physical
        .as_ref()
        .is_some_and(|p| p.state.is_some())
    {
        return Err(Error::Invalid(
            "imported snapshot has prepared state".into(),
        ));
    }
    Ok(snapshot)
}

/// A pre-mapped receipt table, or a fresh `map_table`.
fn take_table(
    premapped: &mut receipt::Premapped,
    path: &Path,
    bytes: usize,
) -> Result<Option<Mmap>> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match premapped.take(name, bytes) {
        Some(map) => Ok(map),
        None => map_table(path, bytes),
    }
}

fn check_placed(snapshot: &Snapshot) -> Result<()> {
    let records = snapshot.records().collect::<Vec<_>>();
    check_placed_records(&snapshot.metadata.design, &records)
}
fn check_placed_records(design: &Design, records: &[Placed]) -> Result<()> {
    rustroad_core::validate_placement(
        design,
        records,
        &Limits {
            max_cells: design.cells.len().max(250_000),
            // Match the bounded physical row/halo validation, not the
            // placement search's default expansion allowance.
            max_expansions: 64_000_000,
            ..Limits::default()
        },
    )
    .map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(())
}
/// The placed-stage checks of a full read (`load_with`) that commit does not
/// otherwise run; a receipt is only written when they pass.
fn placed_checks(metadata: &Metadata, records: &[Placed]) -> Result<()> {
    if metadata.stage == Stage::Placed {
        check_placed_records(&metadata.design, records)?;
        if let Some(bundle) = &metadata.physical
            && bundle.config.is_some()
        {
            crate::physical::validate_state(&metadata.design, bundle, records)?;
        }
    }
    Ok(())
}

fn commit(path: &Path, mut metadata: Metadata, records: &[Placed]) -> Result<Summary> {
    commit_in_place(path, &mut metadata, records)
}

/// Commit a revision whose routing state was just validated in-process by
/// `route_cpu_ref*` on the identical `Design`, `PhysicalBundle`, and `Placed`
/// snapshot, avoiding a redundant full-chip `build_input` + `validate_geometry`
/// while still running `placed_checks` and routing header/bounds checks.
pub(crate) fn commit_validated(
    path: &Path,
    mut metadata: Metadata,
    records: &[Placed],
) -> Result<Summary> {
    commit_with(path, &mut metadata, records, None, true)
}

fn commit_in_place(path: &Path, metadata: &mut Metadata, records: &[Placed]) -> Result<Summary> {
    commit_with(path, metadata, records, None, false)
}

/// `commit_in_place` under exactly `rev{number}` (a session's last logical
/// revision, chosen by `next_free_revision`); refused when that revision
/// already exists.
pub(crate) fn commit_as(
    path: &Path,
    metadata: &mut Metadata,
    records: &[Placed],
    number: u64,
) -> Result<Summary> {
    commit_with(path, metadata, records, Some(number), false)
}

pub(crate) fn commit_as_validated(
    path: &Path,
    metadata: &mut Metadata,
    records: &[Placed],
    number: u64,
) -> Result<Summary> {
    commit_with(path, metadata, records, Some(number), true)
}

/// The revision number a commit whose parent is `rev{parent}` would take
/// now: the first of `MAX_ORPHAN_SLOTS` slots after the parent with no
/// directory entry (orphans of interrupted commits are skipped, never
/// reused). A session that names its logical revisions with this, under the
/// exclusive lock, names them exactly as per-attempt commits would.
pub(crate) fn next_free_revision(path: &Path, parent: u64) -> Result<u64> {
    let revisions = path.join("revisions");
    for offset in 1..=MAX_ORPHAN_SLOTS {
        let number = parent
            .checked_add(offset)
            .ok_or_else(|| Error::Budget("revision number exhausted".into()))?;
        match fs::symlink_metadata(revisions.join(format!("rev{number}"))) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(number),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Err(Error::Budget(
        "too many orphan revisions; inspect workspace before recovery".into(),
    ))
}

fn commit_with(
    path: &Path,
    metadata: &mut Metadata,
    records: &[Placed],
    number: Option<u64>,
    route_already_validated: bool,
) -> Result<Summary> {
    metadata.format_version = storage::logical_version(metadata)?;
    if let Some(p) = &metadata.physical {
        metadata.format_version = if p
            .routing
            .as_ref()
            .is_some_and(|r| r.config.track_router.is_some())
        {
            6
        } else if p.routing.is_some() {
            5
        } else if p
            .config
            .as_ref()
            .is_some_and(|c| c.tap.is_some() || c.clock.is_some())
        {
            4
        } else if p.config.is_some() {
            3
        } else {
            2
        };
    }
    // Everything a full read checks: routing here, the bundle link below; the
    // placed-stage checks run beside routing and only gate the receipt (a
    // failing revision is published exactly as before and fails on read).
    let (routing, placed) = rayon::join(
        || match &metadata.physical {
            Some(p) if route_already_validated => p
                .routing
                .as_ref()
                .map_or(Ok(()), crate::routing::validate_bounds),
            Some(p) => crate::routing::validate_state(&metadata.design, p, records),
            None => Ok(()),
        },
        || placed_checks(metadata, records),
    );
    routing?;
    fs::create_dir_all(path.join("revisions"))?;
    let first = match number {
        Some(n) => n,
        None => revision_number(&metadata.parent_revision)?
            .checked_add(1)
            .ok_or_else(|| Error::Budget("revision number exhausted".into()))?,
    };
    let mut chosen: Option<PathBuf> = None;
    for offset in 0..if number.is_some() {
        1
    } else {
        MAX_ORPHAN_SLOTS
    } {
        let number = first
            .checked_add(offset)
            .ok_or_else(|| Error::Budget("revision number exhausted".into()))?;
        let revision = format!("rev{number}");
        let directory = path.join("revisions").join(&revision);
        match fs::create_dir(&directory) {
            Ok(()) => {
                metadata.revision = revision;
                chosen = Some(directory);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let directory = chosen.ok_or_else(|| {
        if number.is_some() {
            Error::Invalid(format!(
                "REVISION_CONFLICT: rev{first} already exists; inspect workspace before recovery"
            ))
        } else {
            Error::Budget("too many orphan revisions; inspect workspace before recovery".into())
        }
    })?;
    // Schema 6: move the route records out of design.json into routes.rbin.
    let mut held = None;
    if metadata.format_version == 6 {
        let r = metadata
            .physical
            .as_mut()
            .and_then(|p| p.routing.as_mut())
            .unwrap();
        r.table = Some(routing::write_route_table(
            &r.routes,
            &directory.join(routing::ROUTE_TABLE),
        )?);
        let empty = rustroad_core::routing::Routes {
            wires: Vec::new(),
            vias: Vec::new(),
            access: Vec::new(),
            patches: Vec::new(),
            nets: Vec::new(),
            stats: r.routes.stats.clone(),
        };
        held = Some(std::mem::replace(&mut r.routes, empty));
    }
    let bytes = storage::serialize(metadata, &directory)?;
    if let Some(routes) = held
        && let Some(r) = metadata.physical.as_mut().and_then(|p| p.routing.as_mut())
    {
        r.routes = routes;
    }
    write_new(&directory.join("design.json"), &bytes)?;
    let mut table = Vec::new();
    table
        .try_reserve_exact(records.len().saturating_mul(RECORD_BYTES))
        .map_err(|_| Error::Budget("instance table allocation".into()))?;
    for record in records {
        table.extend_from_slice(&record.id.to_le_bytes());
        table.extend_from_slice(&record.x.to_le_bytes());
        table.extend_from_slice(&record.y.to_le_bytes());
        table.extend_from_slice(&record.width.to_le_bytes());
        table.extend_from_slice(&record.height.to_le_bytes());
        table.push(u8::from(record.mirrored_x));
        table.extend_from_slice(&[0; 7]);
    }
    // Every table is an independent synced file (never a hard link to the
    // parent's identical table): an in-place edit of one revision can never
    // reach another, and snapshot tools that pin `st_nlink == 1` admit it.
    write_new(&directory.join("instances.rbin"), &table)?;
    drop(table);
    if let Some(physical) = &metadata.physical {
        pdk::validate_bundle(
            physical,
            &metadata.design,
            &pdk::connection_limits(&metadata.design)?,
        )?;
        write_connection_tables(&directory, &metadata.design, &physical.connectivity)?;
        if let Some(routing) = &physical.routing
            && routing.table.is_none()
        {
            write_new(
                &directory.join("routing.rbin"),
                &crate::routing::table_bytes(routing)?,
            )?;
        }
        if let Some(state) = &physical.state {
            write_new(
                &directory.join("physical.rbin"),
                &crate::physical::table_bytes(state)?,
            )?;
        }
    }
    // The receipt is a cache: failing to write it only costs a later read
    // its full validation, so it never fails the commit. Without a fresh
    // receipt, any receipt left under this revision name by a removed
    // orphan is dropped (it would not match these bytes anyway).
    let stamped = placed.is_ok()
        && receipt::build(&directory, metadata)
            .and_then(|r| receipt::write(path, &r))
            .is_ok();
    if !stamped {
        receipt::remove(path, &metadata.revision);
    }
    sync_directory(&directory)?;
    sync_directory(&path.join("revisions"))?;
    let pending = path.join(format!("HEAD-{}.pending", metadata.revision));
    write_new(&pending, format!("{}\n", metadata.revision).as_bytes())?;
    fs::rename(&pending, path.join("HEAD"))?;
    sync_directory(path)?;
    Ok(metadata.summary())
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn owner_record(pin: &rustroad_core::connectivity::Connection) -> [u32; 4] {
    match pin.owner {
        PinOwner::Instance { instance, terminal } => {
            [0, instance, terminal, pin.net.unwrap_or(u32::MAX)]
        }
        PinOwner::Port { port, bit } => [1, port, bit, pin.net.unwrap_or(u32::MAX)],
    }
}
fn write_connection_tables(
    directory: &Path,
    design: &Design,
    model: &ConnectedDesign,
) -> Result<()> {
    let csr = model.lower_csr(design, &pdk::connection_limits(design)?)?;
    let mut bytes = Vec::new();
    for pin in &model.pins {
        for field in owner_record(pin) {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
    }
    write_new(&directory.join("pins.rbin"), &bytes)?;
    bytes.clear();
    for offset in &csr.offsets {
        bytes.extend_from_slice(&offset.to_le_bytes());
    }
    write_new(&directory.join("net_offsets.rbin"), &bytes)?;
    bytes.clear();
    for pin in &csr.pin_indices {
        bytes.extend_from_slice(&pin.to_le_bytes());
    }
    write_new(&directory.join("net_pins.rbin"), &bytes)
}
fn map_table(path: &Path, bytes: usize) -> Result<Option<Mmap>> {
    if !fs::metadata(path)?.is_file() {
        return Err(Error::Invalid("side table must be a regular file".into()));
    }
    let file = File::open(path)?;
    if file.metadata()?.len() != bytes as u64 {
        return Err(Error::Invalid(format!(
            "{}: connection table length mismatch",
            path.display()
        )));
    }
    if bytes == 0 {
        return Ok(None);
    }
    // SAFETY: immutable published files; snapshot retains the workspace lock.
    #[allow(unsafe_code)]
    let map = unsafe { Mmap::map(&file)? };
    Ok(Some(map))
}
fn read_connection_tables(
    directory: &Path,
    design: &Design,
    model: &ConnectedDesign,
) -> Result<ConnectionMaps> {
    let csr = model.lower_csr(design, &pdk::connection_limits(design)?)?;
    let pins = map_table(
        &directory.join("pins.rbin"),
        model
            .pins
            .len()
            .checked_mul(16)
            .ok_or_else(|| Error::Budget("pin table overflow".into()))?,
    )?;
    let offsets = map_table(
        &directory.join("net_offsets.rbin"),
        csr.offsets
            .len()
            .checked_mul(8)
            .ok_or_else(|| Error::Budget("offset table overflow".into()))?,
    )?
    .ok_or_else(|| Error::Invalid("missing offset sentinel".into()))?;
    let net_pins = map_table(
        &directory.join("net_pins.rbin"),
        csr.pin_indices
            .len()
            .checked_mul(4)
            .ok_or_else(|| Error::Budget("CSR table overflow".into()))?,
    )?;
    for (bytes, expected) in pins
        .as_deref()
        .unwrap_or(&[])
        .as_chunks::<16>()
        .0
        .iter()
        .zip(&model.pins)
    {
        for (b, field) in bytes.as_chunks::<4>().0.iter().zip(owner_record(expected)) {
            if u32::from_le_bytes(*b) != field {
                return Err(Error::Invalid(
                    "pin side table differs from metadata".into(),
                ));
            }
        }
    }
    for (bytes, expected) in offsets.as_chunks::<8>().0.iter().zip(csr.offsets) {
        if u64::from_le_bytes(*bytes) != expected {
            return Err(Error::Invalid("net offsets differ from metadata".into()));
        }
    }
    for (bytes, expected) in net_pins
        .as_deref()
        .unwrap_or(&[])
        .as_chunks::<4>()
        .0
        .iter()
        .zip(csr.pin_indices)
    {
        if u32::from_le_bytes(*bytes) != expected {
            return Err(Error::Invalid("net CSR differs from metadata".into()));
        }
    }
    Ok(ConnectionMaps {
        _pins: pins,
        _net_offsets: offsets,
        _net_pins: net_pins,
    })
}
/// Receipt-backed read: map the connection tables at the lengths the model
/// implies; their contents were compared with the model at commit.
fn map_connection_tables(
    directory: &Path,
    model: &ConnectedDesign,
    premapped: &mut receipt::Premapped,
) -> Result<ConnectionMaps> {
    let overflow = || Error::Budget("connection table overflow".into());
    let connected = model.pins.iter().filter(|p| p.net.is_some()).count();
    let pins = take_table(
        premapped,
        &directory.join("pins.rbin"),
        model.pins.len().checked_mul(16).ok_or_else(overflow)?,
    )?;
    let offsets = take_table(
        premapped,
        &directory.join("net_offsets.rbin"),
        (model.nets.len() + 1).checked_mul(8).ok_or_else(overflow)?,
    )?
    .ok_or_else(|| Error::Invalid("missing offset sentinel".into()))?;
    let net_pins = take_table(
        premapped,
        &directory.join("net_pins.rbin"),
        connected.checked_mul(4).ok_or_else(overflow)?,
    )?;
    Ok(ConnectionMaps {
        _pins: pins,
        _net_offsets: offsets,
        _net_pins: net_pins,
    })
}
fn serialize_bounded(value: &impl Serialize) -> Result<Vec<u8>> {
    struct Buffer {
        bytes: Vec<u8>,
        exceeded: bool,
    }
    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > (MAX_METADATA_BYTES as usize).saturating_sub(self.bytes.len()) {
                self.exceeded = true;
                return Err(std::io::Error::other("metadata byte budget exceeded"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut buffer = Buffer {
        bytes: Vec::new(),
        exceeded: false,
    };
    if let Err(error) = serde_json::to_writer(&mut buffer, value) {
        if buffer.exceeded {
            return Err(Error::Budget("serialized metadata exceeds limit".into()));
        }
        return Err(Error::Json(error));
    }
    Ok(buffer.bytes)
}
fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn decode_record(bytes: &[u8]) -> Placed {
    fn i64_at(b: &[u8], index: usize) -> i64 {
        i64::from_le_bytes(b[index..index + 8].try_into().expect("fixed record"))
    }
    Placed {
        mirrored_x: bytes.get(40) == Some(&1),
        id: u64::from_le_bytes(bytes[..8].try_into().expect("fixed record")),
        x: i64_at(bytes, 8),
        y: i64_at(bytes, 16),
        width: i64_at(bytes, 24),
        height: i64_at(bytes, 32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustroad_core::{Cell, Rect, Row, Site};
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    fn dir() -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/tests")
            .join(format!(
                "{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn fixture() -> Design {
        Design {
            name: "tiny".into(),
            units_per_micron: 1000,
            die_area: Rect {
                lx: 0,
                ly: 0,
                ux: 100,
                uy: 40,
            },
            core_area: Rect {
                lx: 0,
                ly: 0,
                ux: 100,
                uy: 40,
            },
            site: Site {
                name: "rustroad_site".into(),
                width: 10,
                height: 20,
            },
            rows: vec![Row {
                x_start: 0,
                x_end: 100,
                y: 0,
                orientation: rustroad_core::Orientation::N,
            }],
            cells: vec![Cell {
                fixed: None,
                name: "u0".into(),
                master: "BUF".into(),
                width: 10,
                height: 20,
            }],
        }
    }
    #[test]
    fn v7_mirror_roundtrip_rejects_noncanonical_bytes() {
        let dir = dir();
        let limits = Limits::default();
        init(&dir, "rev0", fixture(), &limits).unwrap();
        place(&dir, "rev1", &limits).unwrap();
        let snap = read(&dir, &limits).unwrap();
        let mut records: Vec<_> = snap.records().collect();
        let mut meta = snap.metadata().clone();
        drop(snap);
        meta.parent_revision = "rev2".into();
        assert!(!records[0].mirrored_x);
        let json = serde_json::to_value(records[0]).unwrap();
        assert!(json.get("mirrored_x").is_none());
        assert_eq!(serde_json::from_value::<Placed>(json).unwrap(), records[0]);
        records[0].mirrored_x = true;
        commit(&dir, meta, &records).unwrap();
        let snap = read(&dir, &limits).unwrap();
        assert_eq!(snap.metadata().format_version, 7);
        assert_eq!(snap.records().collect::<Vec<_>>(), records);
        let mut def = Vec::new();
        snap.export_def(&mut def).unwrap();
        assert!(String::from_utf8(def).unwrap().contains(") FN ;"));
        drop(snap);
        let table = dir.join("revisions/rev3/instances.rbin");
        let bytes = fs::read(&table).unwrap();
        assert_eq!(bytes.len(), 48);
        assert_eq!(&bytes[40..], &[1, 0, 0, 0, 0, 0, 0, 0]);
        for at in [40, 41, 47] {
            let mut bad = bytes.clone();
            bad[at] = 2;
            fs::write(&table, bad).unwrap();
            assert!(matches!(read(&dir, &limits), Err(Error::Invalid(_))));
        }
        fs::write(&table, &bytes[..40]).unwrap();
        assert!(read(&dir, &limits).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn revision_conflicts_and_binary_roundtrip() {
        let dir = dir();
        let limits = Limits::default();
        assert_eq!(
            init(&dir, "rev0", fixture(), &limits).unwrap().revision,
            "rev1"
        );
        assert!(matches!(
            place(&dir, "rev0", &limits),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(place(&dir, "rev1", &limits).unwrap().revision, "rev2");
        let read = read(&dir, &limits).unwrap();
        assert_eq!(read.records().next().unwrap().width, 10);
        let mut def = Vec::new();
        read.export_def(&mut def).unwrap();
        assert!(
            String::from_utf8(def)
                .unwrap()
                .contains("+ PLACED ( 0 0 ) N")
        );
        drop(read);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn failed_placement_leaves_head_and_orphan_is_skipped() {
        let dir = dir();
        let limits = Limits::default();
        init(&dir, "rev0", fixture(), &limits).unwrap();
        let limited = Limits {
            max_expansions: 0,
            ..limits.clone()
        };
        assert!(place(&dir, "rev1", &limited).is_err());
        assert_eq!(head(&dir).unwrap(), "rev1");
        fs::create_dir(dir.join("revisions/rev2")).unwrap();
        assert_eq!(place(&dir, "rev1", &limits).unwrap().revision, "rev3");
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn corruption_is_not_accepted_as_a_snapshot() {
        let dir = dir();
        let limits = Limits::default();
        init(&dir, "rev0", fixture(), &limits).unwrap();
        fs::write(dir.join("revisions/rev1/instances.rbin"), [0; 3]).unwrap();
        assert!(matches!(read(&dir, &limits), Err(Error::Invalid(_))));
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn stale_receipt_never_skips_placement_validation() {
        let dir = dir();
        let limits = Limits::default();
        init(&dir, "rev0", fixture(), &limits).unwrap();
        place(&dir, "rev1", &limits).unwrap();
        let revision = dir.join("revisions/rev2");
        assert!(receipt_path(&dir, "rev2").is_file());
        assert_eq!(
            fs::read_dir(&revision).unwrap().count(),
            2,
            "receipt kept outside"
        );
        assert_eq!(
            load_with(
                &dir,
                lock(&dir, false, false).unwrap(),
                &limits,
                None,
                LoadOptions::FULL
            )
            .unwrap()
            .validation,
            Validation::Receipt
        );
        assert_eq!(
            load_with(
                &dir,
                lock(&dir, false, false).unwrap(),
                &limits,
                None,
                LoadOptions {
                    routes: true,
                    force: true
                }
            )
            .unwrap()
            .validation,
            Validation::Full("forced")
        );
        // Move the cell off its site grid: same table length and identity,
        // so only the (receipt-skippable) placement check can reject it.
        let table = revision.join("instances.rbin");
        let original = fs::read(&table).unwrap();
        let mut moved = original.clone();
        moved[8..16].copy_from_slice(&3i64.to_le_bytes());
        fs::write(&table, &moved).unwrap();
        assert!(matches!(read(&dir, &limits), Err(Error::Invalid(_))));
        fs::write(&table, &original).unwrap();
        assert_eq!(read(&dir, &limits).unwrap().validation, Validation::Receipt);
        // An unknown extra file in the revision is not covered by the receipt.
        fs::write(revision.join("extra.bin"), b"x").unwrap();
        assert_eq!(
            read(&dir, &limits).unwrap().validation,
            Validation::Full("receipt_files_mismatch")
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn concurrent_writers_require_the_current_revision() {
        let dir = dir();
        let limits = Limits::default();
        init(&dir, "rev0", fixture(), &limits).unwrap();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = dir.clone();
                std::thread::spawn(move || place(&path, "rev1", &Limits::default()))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(Error::Conflict { .. })))
                .count(),
            1
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
