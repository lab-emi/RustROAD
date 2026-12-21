// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Headless workbench state (no `winit` / `wgpu`): scene + camera + visibility, revision
//! timeline with QoR history, `--watch` auto-reload, cross-revision deltas, selection, hover
//! HUD, tools, magnetic DBU rulers, bookmarks, view history, a virtualized object browser, the
//! command palette, the CLI replay log, the floorplan editor, background jobs, and
//! `rusteda.focus.v1` cross-probing.
//!
//! The workspace is only ever read through owned snapshots that are dropped immediately (no
//! shared lock is held while the GUI idles), and `--watch` probes `HEAD` without any lock, so
//! concurrent `rustroad` / `rusteda flow` writers are never blocked by an open viewer.

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustroad_core::{Limits, Rect, Row};
use rustroad_render::{
    BlockageRect, Camera2D, CellRole, HeatmapKind, QorSnapshot, RenderTheme, RevisionDelta,
    RoadScene, StageKind, VisibilityMask,
};
use rustroad_workspace::ReadOptions;

use crate::editor::FloorplanEditor;
use crate::focus::{
    FocusMessage, FocusResolution, FocusSession, FocusVerdict, FocusWatcher,
    default_focus_bus_path, emit_focus_for_selection, net_bbox, resolve_focus, timing_path_bbox,
    write_focus_message,
};
use crate::jobs::{BackgroundJobs, JobEvent, JobKind, JobSpec, JobWakeFn};

/// Revisions loaded into the stage timeline / QoR trend (most recent kept).
pub const MAX_TIMELINE_REVISIONS: usize = 64;
/// CLI replay lines retained.
pub const MAX_REPLAY_LINES: usize = 256;
/// Camera history depth.
pub const MAX_VIEW_HISTORY: usize = 128;
/// Bookmarks retained.
pub const MAX_BOOKMARKS: usize = 64;
/// Rulers retained.
pub const MAX_RULERS: usize = 64;

/// Launch options of `rustroad view` / [`crate::run_app`].
#[derive(Clone, Debug, Default)]
pub struct LaunchConfig {
    /// `RustROAD` workspace directory.
    pub workspace: Option<PathBuf>,
    /// Revision to open (`None` = HEAD).
    pub revision: Option<String>,
    /// Standalone DEF (when no workspace is given).
    pub def_path: Option<PathBuf>,
    /// LEF files accompanying `def_path`.
    pub lef_paths: Vec<PathBuf>,
    /// Timing report JSON overlay.
    pub timing_json: Option<PathBuf>,
    /// IR-drop overlay JSON.
    pub ir_overlay_json: Option<PathBuf>,
    /// Pin-plan JSON overlay.
    pub pin_plan_json: Option<PathBuf>,
    /// Antenna report JSON overlay.
    pub antenna_json: Option<PathBuf>,
    /// Follow workspace HEAD (`--watch`).
    pub watch: bool,
    /// `rusteda.focus.v1` bus file (`--watch-focus`).
    pub watch_focus: Option<PathBuf>,
    /// Initial theme.
    pub theme: RenderTheme,
    /// Workspace resource limits (`--max-cells` / `--max-rows` / `--max-expansions`).
    pub limits: Limits,
    /// `rustroad` executable for background jobs (default: the running executable).
    pub rustroad_bin: Option<PathBuf>,
}

/// Analysis-overlay inputs re-attached on every (re)load.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayInputs {
    /// Timing report JSON.
    pub timing: Option<PathBuf>,
    /// IR overlay JSON.
    pub ir: Option<PathBuf>,
    /// Pin-plan JSON.
    pub pin_plan: Option<PathBuf>,
    /// Antenna report JSON.
    pub antenna: Option<PathBuf>,
}

impl OverlayInputs {
    /// Overlay inputs of `config`.
    #[must_use]
    pub fn from_config(config: &LaunchConfig) -> Self {
        Self {
            timing: config.timing_json.clone(),
            ir: config.ir_overlay_json.clone(),
            pin_plan: config.pin_plan_json.clone(),
            antenna: config.antenna_json.clone(),
        }
    }
}

/// Attach every configured overlay to `scene`, returning non-fatal warnings.
pub fn attach_overlays(scene: &mut RoadScene, inputs: &OverlayInputs) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(p) = &inputs.timing
        && let Err(e) = rustroad_render::attach_timing_report_json(scene, p)
    {
        warnings.push(format!("timing overlay: {e}"));
    }
    if let Some(p) = &inputs.ir
        && let Err(e) = rustroad_render::attach_ir_overlay_json(scene, p)
    {
        warnings.push(format!("IR overlay: {e}"));
    }
    if let Some(p) = &inputs.pin_plan
        && let Err(e) = rustroad_render::attach_pin_plan_json(scene, p)
    {
        warnings.push(format!("pin-plan overlay: {e}"));
    }
    if let Some(p) = &inputs.antenna
        && let Err(e) = rustroad_render::attach_antenna_report_json(scene, p)
    {
        warnings.push(format!("antenna overlay: {e}"));
    }
    warnings
}

/// A revision loaded from a workspace (the snapshot and its lock are already released).
#[derive(Debug)]
pub struct LoadedRevision {
    /// Owned scene.
    pub scene: RoadScene,
    /// Workspace placement rows (with orientation).
    pub rows: Vec<Row>,
    /// Placement site name.
    pub site_name: String,
    /// Non-fatal overlay warnings.
    pub warnings: Vec<String>,
}

/// Load revision `rev` (or HEAD) of `ws`, extract an owned scene and drop the snapshot (and
/// its shared lock) before attaching overlays.
///
/// # Errors
/// The workspace / render error text (`INVALID_WORKSPACE: ...`).
pub fn load_revision(
    ws: &Path,
    rev: Option<&str>,
    limits: &Limits,
    overlays: &OverlayInputs,
) -> Result<LoadedRevision, String> {
    let snapshot = match rev {
        Some(r) => rustroad_workspace::read_revision_with(ws, r, limits, ReadOptions::default()),
        None => rustroad_workspace::read_with(ws, limits, ReadOptions::default()),
    }
    .map_err(|e| e.to_string())?;
    let scene = rustroad_render::extract_scene_from_snapshot(&snapshot);
    let rows = snapshot.metadata().design.rows.clone();
    let site_name = snapshot.metadata().design.site.name.clone();
    drop(snapshot);
    let mut scene = scene.map_err(|e| e.to_string())?;
    let warnings = attach_overlays(&mut scene, overlays);
    Ok(LoadedRevision {
        scene,
        rows,
        site_name,
        warnings,
    })
}

/// Read `<ws>/HEAD` without taking the workspace lock (the file is replaced atomically by
/// writers). `None` when absent, unreadable, or not a published `revN` label.
#[must_use]
pub fn probe_head_lockless(ws: &Path) -> Option<String> {
    let mut file = std::fs::File::open(ws.join("HEAD")).ok()?;
    let mut buf = [0u8; 32];
    let mut len = 0usize;
    while len < buf.len() {
        match file.read(&mut buf[len..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => len += n,
        }
    }
    let text = std::str::from_utf8(&buf[..len])
        .ok()?
        .trim_end_matches('\n');
    revision_number(text).filter(|&n| n >= 1)?;
    Some(text.to_owned())
}

/// `revN` -> `N` for canonical labels.
#[must_use]
pub fn revision_number(label: &str) -> Option<u64> {
    let digits = label.strip_prefix("rev")?;
    let n = digits.parse::<u64>().ok()?;
    (label == format!("rev{n}")).then_some(n)
}

// ---------------------------------------------------------------------------------------------
// Stage timeline
// ---------------------------------------------------------------------------------------------

/// One revision of the stage timeline.
#[derive(Clone, Debug)]
pub struct StageEntry {
    /// Revision label.
    pub revision: String,
    /// Inferred flow stage.
    pub stage: StageKind,
    /// QoR snapshot.
    pub qor: QorSnapshot,
}

impl StageEntry {
    /// Entry of `scene`.
    #[must_use]
    pub fn of_scene(scene: &RoadScene) -> Self {
        Self {
            revision: scene.revision.clone(),
            stage: scene.stage,
            qor: scene.qor.clone(),
        }
    }
}

/// Every discovered revision with its stage and QoR (immutable revisions are cached).
#[derive(Clone, Debug, Default)]
pub struct StageTimeline {
    /// Workspace HEAD at the last refresh.
    pub head: Option<String>,
    /// Entries sorted by revision number.
    pub entries: Vec<StageEntry>,
    /// Last refresh error.
    pub error: Option<String>,
}

impl StageTimeline {
    /// Stage display order of the ribbon.
    pub const RIBBON: [StageKind; 8] = [
        StageKind::Floorplan,
        StageKind::MacroPlace,
        StageKind::Place,
        StageKind::ClockTree,
        StageKind::Resize,
        StageKind::Route,
        StageKind::Antenna,
        StageKind::Pdn,
    ];

    /// Revision labels already known.
    #[must_use]
    pub fn known(&self) -> BTreeSet<String> {
        self.entries.iter().map(|e| e.revision.clone()).collect()
    }

    /// Insert or replace an entry, keeping revision order and the size bound.
    pub fn upsert(&mut self, entry: StageEntry) {
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.revision == entry.revision)
        {
            *e = entry;
        } else {
            self.entries.push(entry);
        }
        self.entries
            .sort_by_key(|e| revision_number(&e.revision).unwrap_or(u64::MAX));
        let excess = self.entries.len().saturating_sub(MAX_TIMELINE_REVISIONS);
        if excess > 0 {
            self.entries.drain(..excess);
        }
    }

    /// Entry of `rev`.
    #[must_use]
    pub fn entry(&self, rev: &str) -> Option<&StageEntry> {
        self.entries.iter().find(|e| e.revision == rev)
    }

    /// Latest revision whose stage is `kind`.
    #[must_use]
    pub fn latest_of_stage(&self, kind: StageKind) -> Option<&StageEntry> {
        self.entries.iter().rev().find(|e| e.stage == kind)
    }

    /// Revision labels in order.
    #[must_use]
    pub fn revisions(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.revision.clone()).collect()
    }

    /// Load the QoR of every listed revision not yet cached (bounded to the newest
    /// [`MAX_TIMELINE_REVISIONS`]). Returns the number of new entries.
    ///
    /// # Errors
    /// Listing failure.
    pub fn refresh(&mut self, ws: &Path, limits: &Limits) -> Result<usize, String> {
        let (head, entries, error) = scan_timeline(ws, limits, &self.known(), None);
        let n = entries.len();
        if head.is_some() {
            self.head = head;
        }
        for e in entries {
            self.upsert(e);
        }
        self.error.clone_from(&error);
        match error {
            Some(e) if n == 0 => Err(e),
            _ => Ok(n),
        }
    }
}

fn scan_timeline(
    ws: &Path,
    limits: &Limits,
    known: &BTreeSet<String>,
    skip: Option<&str>,
) -> (Option<String>, Vec<StageEntry>, Option<String>) {
    let head = probe_head_lockless(ws);
    let revisions = match rustroad_workspace::list_revisions(ws) {
        Ok(r) => r,
        Err(e) => return (head, Vec::new(), Some(e.to_string())),
    };
    let start = revisions.len().saturating_sub(MAX_TIMELINE_REVISIONS);
    let mut out = Vec::new();
    let mut error = None;
    for rev in &revisions[start..] {
        if known.contains(rev) || skip == Some(rev.as_str()) {
            continue;
        }
        match load_revision(ws, Some(rev), limits, &OverlayInputs::default()) {
            Ok(l) => out.push(StageEntry::of_scene(&l.scene)),
            Err(e) => error = Some(format!("{rev}: {e}")),
        }
    }
    (head, out, error)
}

// ---------------------------------------------------------------------------------------------
// Tools, rulers, bookmarks, history
// ---------------------------------------------------------------------------------------------

/// Active canvas tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ActiveTool {
    /// Pan / click-select.
    #[default]
    PanSelect,
    /// Magnetic DBU ruler (`R`).
    Ruler,
    /// Drag macros (`M`).
    MacroDrag,
    /// Draw placement / routing blockages (`B`).
    DrawBlockage,
    /// Edit virtual-macro pin slots.
    PinSlotEdit,
}

impl ActiveTool {
    /// Every tool in toolbar order.
    pub const ALL: [Self; 5] = [
        Self::PanSelect,
        Self::Ruler,
        Self::MacroDrag,
        Self::DrawBlockage,
        Self::PinSlotEdit,
    ];

    /// Display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PanSelect => "Pan / Select",
            Self::Ruler => "Ruler",
            Self::MacroDrag => "Macro Drag",
            Self::DrawBlockage => "Blockage",
            Self::PinSlotEdit => "Pin Slots",
        }
    }

    /// Keyboard shortcut.
    #[must_use]
    pub const fn shortcut(self) -> &'static str {
        match self {
            Self::PanSelect => "Esc",
            Self::Ruler => "R",
            Self::MacroDrag => "M",
            Self::DrawBlockage => "B",
            Self::PinSlotEdit => "P",
        }
    }
}

/// What a magnetic snap locked onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapKind {
    /// Free point (no snap target within range).
    Free,
    /// Die corner / edge midpoint / center.
    Die,
    /// Core corner / edge midpoint / center.
    Core,
    /// Macro corner.
    MacroCorner,
    /// Standard-cell corner.
    CellCorner,
    /// Macro / cell edge midpoint or center.
    Midpoint,
}

/// A (possibly snapped) DBU point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapPoint {
    /// X (DBU).
    pub x: i64,
    /// Y (DBU).
    pub y: i64,
    /// Snap target.
    pub kind: SnapKind,
}

fn rect_snap_candidates(
    r: Rect,
    corner: SnapKind,
    mid: SnapKind,
    out: &mut Vec<(i64, i64, SnapKind)>,
) {
    let mx = r.lx + (r.ux - r.lx) / 2;
    let my = r.ly + (r.uy - r.ly) / 2;
    out.extend([
        (r.lx, r.ly, corner),
        (r.ux, r.ly, corner),
        (r.lx, r.uy, corner),
        (r.ux, r.uy, corner),
        (mx, r.ly, mid),
        (mx, r.uy, mid),
        (r.lx, my, mid),
        (r.ux, my, mid),
        (mx, my, mid),
    ]);
}

/// Snap `(x, y)` (DBU) to the nearest die / core / macro / cell corner or midpoint within
/// `radius_dbu`; otherwise return the rounded free point.
#[must_use]
pub fn snap_point(scene: &RoadScene, x: f64, y: f64, radius_dbu: f64) -> SnapPoint {
    let mut candidates = Vec::with_capacity(64);
    rect_snap_candidates(
        scene.die_area,
        SnapKind::Die,
        SnapKind::Die,
        &mut candidates,
    );
    rect_snap_candidates(
        scene.core_area,
        SnapKind::Core,
        SnapKind::Core,
        &mut candidates,
    );
    let r = radius_dbu.max(0.0);
    for c in &scene.cells {
        let near = (x >= c.rect.lx as f64 - r)
            && (x <= c.rect.ux as f64 + r)
            && (y >= c.rect.ly as f64 - r)
            && (y <= c.rect.uy as f64 + r);
        if !near {
            continue;
        }
        let corner = if matches!(c.role, CellRole::Macro | CellRole::VirtualMacro) {
            SnapKind::MacroCorner
        } else {
            SnapKind::CellCorner
        };
        rect_snap_candidates(c.rect, corner, SnapKind::Midpoint, &mut candidates);
        if candidates.len() > 4096 {
            break;
        }
    }
    let mut best: Option<(f64, SnapPoint)> = None;
    for (cx, cy, kind) in candidates {
        let d = ((cx as f64 - x).powi(2) + (cy as f64 - y).powi(2)).sqrt();
        if d <= r && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, SnapPoint { x: cx, y: cy, kind }));
        }
    }
    best.map_or(
        SnapPoint {
            x: x.round() as i64,
            y: y.round() as i64,
            kind: SnapKind::Free,
        },
        |(_, p)| p,
    )
}

/// A measured DBU segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ruler {
    /// Start.
    pub a: SnapPoint,
    /// End.
    pub b: SnapPoint,
}

impl Ruler {
    /// |dx| (DBU).
    #[must_use]
    pub const fn dx(&self) -> i64 {
        (self.b.x - self.a.x).abs()
    }

    /// |dy| (DBU).
    #[must_use]
    pub const fn dy(&self) -> i64 {
        (self.b.y - self.a.y).abs()
    }

    /// Manhattan length (DBU).
    #[must_use]
    pub const fn manhattan(&self) -> i64 {
        self.dx() + self.dy()
    }

    /// Euclidean length (DBU).
    #[must_use]
    pub fn euclid(&self) -> f64 {
        (self.dx() as f64).hypot(self.dy() as f64)
    }

    /// `dx / dy / L` label in microns.
    #[must_use]
    pub fn label(&self, dbu_per_micron: u32) -> String {
        let s = f64::from(dbu_per_micron.max(1));
        format!(
            "dx {:.3} um  dy {:.3} um  L {:.3} um  ({} DBU)",
            self.dx() as f64 / s,
            self.dy() as f64 / s,
            self.euclid() / s,
            self.manhattan()
        )
    }
}

/// A named camera.
#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    /// Name.
    pub name: String,
    /// Camera.
    pub camera: Camera2D,
}

/// Back / forward camera stack.
#[derive(Clone, Debug, Default)]
pub struct ViewHistory {
    back: Vec<Camera2D>,
    forward: Vec<Camera2D>,
}

impl ViewHistory {
    /// Record `camera` before a jump.
    pub fn push(&mut self, camera: Camera2D) {
        if self.back.last() != Some(&camera) {
            self.back.push(camera);
            if self.back.len() > MAX_VIEW_HISTORY {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// Step back from `current`.
    pub fn back(&mut self, current: Camera2D) -> Option<Camera2D> {
        let prev = self.back.pop()?;
        self.forward.push(current);
        Some(prev)
    }

    /// Step forward from `current`.
    pub fn forward(&mut self, current: Camera2D) -> Option<Camera2D> {
        let next = self.forward.pop()?;
        self.back.push(current);
        Some(next)
    }

    /// Back depth.
    #[must_use]
    pub fn back_len(&self) -> usize {
        self.back.len()
    }

    /// Forward depth.
    #[must_use]
    pub fn forward_len(&self) -> usize {
        self.forward.len()
    }
}

// ---------------------------------------------------------------------------------------------
// Virtualized object browser
// ---------------------------------------------------------------------------------------------

/// Object browser category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BrowserCategory {
    /// Every cell instance.
    #[default]
    Instances,
    /// Nets.
    Nets,
    /// Hard + virtual macros.
    Macros,
    /// Top-level IO pins.
    IoPins,
    /// CTS buffers.
    ClockBuffers,
    /// Analysis diagnostics.
    Diagnostics,
}

impl BrowserCategory {
    /// Every category.
    pub const ALL: [Self; 6] = [
        Self::Instances,
        Self::Nets,
        Self::Macros,
        Self::IoPins,
        Self::ClockBuffers,
        Self::Diagnostics,
    ];

    /// Display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Instances => "Instances",
            Self::Nets => "Nets",
            Self::Macros => "Macros",
            Self::IoPins => "IO Pins",
            Self::ClockBuffers => "Clock Buffers",
            Self::Diagnostics => "Diagnostics",
        }
    }
}

/// One rendered browser row (built lazily for visible rows only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserRow {
    /// Object name.
    pub label: String,
    /// Secondary detail.
    pub detail: String,
}

fn contains_ci(hay: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let h = hay.as_bytes();
    if needle_lower.len() > h.len() {
        return false;
    }
    h.windows(needle_lower.len()).any(|w| {
        w.iter()
            .zip(needle_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    })
}

fn fuzzy_ci(hay: &str, needle_lower: &[u8]) -> bool {
    let mut it = needle_lower.iter().peekable();
    for b in hay.bytes() {
        match it.peek() {
            Some(&&n) if b.to_ascii_lowercase() == n => {
                it.next();
            }
            Some(_) => {}
            None => break,
        }
    }
    it.peek().is_none()
}

/// Bounded, virtualized object browser over 100k+ scene objects: filtering stores matching
/// indices only; rows are formatted for the visible page.
#[derive(Clone, Debug, Default)]
pub struct ObjectBrowser {
    /// Active category.
    pub category: BrowserCategory,
    /// Search text (substring, case-insensitive).
    pub query: String,
    /// Fuzzy subsequence matching instead of substring.
    pub fuzzy: bool,
    matches: Vec<u32>,
    /// Matching stopped at [`Self::MAX_RESULTS`].
    pub truncated: bool,
    dirty: bool,
    /// Duration of the last filter pass.
    pub last_filter: Duration,
    /// Selected object index (category-relative).
    pub selected: Option<u32>,
}

impl ObjectBrowser {
    /// Matches retained per filter pass.
    pub const MAX_RESULTS: usize = 250_000;
    /// Query length bound.
    pub const MAX_QUERY: usize = 256;

    /// Browser with nothing filtered yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dirty: true,
            ..Self::default()
        }
    }

    /// Switch category (re-filters lazily).
    pub fn set_category(&mut self, category: BrowserCategory) {
        if self.category != category {
            self.category = category;
            self.selected = None;
            self.dirty = true;
        }
    }

    /// Replace the query (re-filters lazily).
    pub fn set_query(&mut self, query: &str) {
        let q: String = query.chars().take(Self::MAX_QUERY).collect();
        if q != self.query {
            self.query = q;
            self.dirty = true;
        }
    }

    /// Force a re-filter on the next [`Self::refresh`].
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Needs a re-filter?
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Number of objects in `category` of `scene`.
    #[must_use]
    pub fn universe(scene: &RoadScene, category: BrowserCategory) -> usize {
        match category {
            BrowserCategory::Instances
            | BrowserCategory::Macros
            | BrowserCategory::ClockBuffers => scene.cells.len(),
            BrowserCategory::Nets => scene.nets.len(),
            BrowserCategory::IoPins => scene.io_pins.len(),
            BrowserCategory::Diagnostics => scene.overlays.diagnostics.len(),
        }
    }

    fn name(scene: &RoadScene, category: BrowserCategory, idx: usize) -> Option<&str> {
        match category {
            BrowserCategory::Instances => scene.cells.get(idx).map(|c| c.name.as_str()),
            BrowserCategory::Macros => scene
                .cells
                .get(idx)
                .filter(|c| matches!(c.role, CellRole::Macro | CellRole::VirtualMacro))
                .map(|c| c.name.as_str()),
            BrowserCategory::ClockBuffers => scene
                .cells
                .get(idx)
                .filter(|c| c.role == CellRole::ClockBuffer)
                .map(|c| c.name.as_str()),
            BrowserCategory::Nets => scene.nets.get(idx).map(|n| n.name.as_str()),
            BrowserCategory::IoPins => scene.io_pins.get(idx).map(|p| p.name.as_str()),
            BrowserCategory::Diagnostics => scene
                .overlays
                .diagnostics
                .get(idx)
                .map(|d| d.label.as_str()),
        }
    }

    /// Re-filter when dirty.
    pub fn refresh(&mut self, scene: &RoadScene) {
        if !self.dirty {
            return;
        }
        let t0 = Instant::now();
        let needle: Vec<u8> = self.query.trim().to_ascii_lowercase().into_bytes();
        let n = Self::universe(scene, self.category);
        self.matches.clear();
        self.truncated = false;
        for idx in 0..n {
            let Some(name) = Self::name(scene, self.category, idx) else {
                continue;
            };
            let hit = if self.fuzzy {
                fuzzy_ci(name, &needle)
            } else {
                contains_ci(name, &needle)
            };
            if hit {
                if self.matches.len() >= Self::MAX_RESULTS {
                    self.truncated = true;
                    break;
                }
                self.matches.push(idx as u32);
            }
        }
        self.dirty = false;
        self.last_filter = t0.elapsed();
    }

    /// Matching objects.
    #[must_use]
    pub fn len(&self) -> usize {
        self.matches.len()
    }

    /// No matches?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }

    /// O(1) page of matching indices.
    #[must_use]
    pub fn page(&self, start: usize, len: usize) -> &[u32] {
        let s = start.min(self.matches.len());
        let e = s.saturating_add(len).min(self.matches.len());
        &self.matches[s..e]
    }

    /// Formatted row of object `idx` in the active category.
    #[must_use]
    pub fn row(&self, scene: &RoadScene, idx: u32) -> BrowserRow {
        let i = idx as usize;
        let um = f64::from(scene.dbu_per_micron.max(1));
        let (label, detail) = match self.category {
            BrowserCategory::Instances
            | BrowserCategory::Macros
            | BrowserCategory::ClockBuffers => {
                scene.cells.get(i).map_or_else(Default::default, |c| {
                    (
                        c.name.clone(),
                        format!(
                            "{} · {} · ({:.2}, {:.2}) um",
                            c.master,
                            c.role.label(),
                            c.rect.lx as f64 / um,
                            c.rect.ly as f64 / um
                        ),
                    )
                })
            }
            BrowserCategory::Nets => scene.nets.get(i).map_or_else(Default::default, |n| {
                (
                    n.name.clone(),
                    format!(
                        "{:?} · {} pins · HPWL {:.2} um{}",
                        n.class_kind,
                        n.pin_count,
                        n.hpwl_dbu as f64 / um,
                        if n.routed { " · routed" } else { "" }
                    ),
                )
            }),
            BrowserCategory::IoPins => scene.io_pins.get(i).map_or_else(Default::default, |p| {
                (
                    p.name.clone(),
                    format!(
                        "{:?}{} · ({:.2}, {:.2}) um",
                        p.direction,
                        if p.is_analog { " · analog" } else { "" },
                        p.rect.lx as f64 / um,
                        p.rect.ly as f64 / um
                    ),
                )
            }),
            BrowserCategory::Diagnostics => {
                scene
                    .overlays
                    .diagnostics
                    .get(i)
                    .map_or_else(Default::default, |d| {
                        (
                            d.label.clone(),
                            format!("{} · {:?} · {}", d.category, d.severity, d.id),
                        )
                    })
            }
        };
        BrowserRow { label, detail }
    }

    /// DBU box of object `idx` in `category`.
    #[must_use]
    pub fn bbox(scene: &RoadScene, category: BrowserCategory, idx: u32) -> Option<Rect> {
        let i = idx as usize;
        match category {
            BrowserCategory::Instances
            | BrowserCategory::Macros
            | BrowserCategory::ClockBuffers => scene.cells.get(i).map(|c| c.rect),
            BrowserCategory::Nets => net_bbox(scene, idx),
            BrowserCategory::IoPins => scene.io_pins.get(i).map(|p| p.rect),
            BrowserCategory::Diagnostics => scene.overlays.diagnostics.get(i).map(|d| d.rect),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Command palette, host actions, replay log
// ---------------------------------------------------------------------------------------------

/// Host-level desktop actions (native dialogs, quit) executed by the runner outside `egui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// Pick a workspace directory.
    OpenWorkspaceDialog,
    /// Pick a standalone DEF.
    OpenDefDialog,
    /// Pick a `--watch-focus` file.
    WatchFocusDialog,
    /// Export the view as PNG.
    ExportPngDialog,
    /// Export the view as SVG.
    ExportSvgDialog,
    /// Export `floorplan.json`.
    ExportFloorplanDialog,
    /// Export `pin_constraints.json`.
    ExportPinConstraintsDialog,
    /// Export `blockages.json`.
    ExportBlockagesDialog,
    /// Quit.
    Quit,
}

/// Command palette entries (`Cmd/Ctrl+K`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    /// Zoom to the die.
    FitView,
    /// Toggle the DBU grid.
    ToggleGrid,
    /// Switch Signal Forge / Paper & Ink.
    ToggleTheme,
    /// Select a canvas tool.
    Tool(ActiveTool),
    /// Undo the last floorplan edit.
    Undo,
    /// Redo.
    Redo,
    /// Select a heatmap.
    Heatmap(HeatmapKind),
    /// Toggle the CTS overlay.
    ToggleCts,
    /// Toggle timing paths.
    ToggleTimingPaths,
    /// Toggle flylines.
    ToggleFlylines,
    /// Toggle pin-plan migration arrows.
    TogglePinPlan,
    /// Toggle diagnostics markers.
    ToggleDiagnostics,
    /// Toggle the revision delta overlay.
    ToggleDelta,
    /// Reload the workspace.
    Reload,
    /// Toggle `--watch`.
    ToggleWatch,
    /// Clear rulers.
    ClearRulers,
    /// Bookmark the current view.
    AddBookmark,
    /// View history back.
    HistoryBack,
    /// View history forward.
    HistoryForward,
    /// Publish the selection on the focus bus.
    EmitFocus,
    /// Commit macro edits (`--base-rev`).
    CommitFloorplan,
    /// Reset the dock layout.
    ResetLayout,
    /// Host action.
    Host(AppAction),
}

impl PaletteCommand {
    /// Every palette entry.
    #[must_use]
    pub fn all() -> Vec<Self> {
        let mut v = vec![Self::FitView, Self::ToggleGrid, Self::ToggleTheme];
        v.extend(ActiveTool::ALL.map(Self::Tool));
        v.extend([Self::Undo, Self::Redo]);
        v.extend(HeatmapKind::ALL.map(Self::Heatmap));
        v.extend([
            Self::ToggleCts,
            Self::ToggleTimingPaths,
            Self::ToggleFlylines,
            Self::TogglePinPlan,
            Self::ToggleDiagnostics,
            Self::ToggleDelta,
            Self::Reload,
            Self::ToggleWatch,
            Self::ClearRulers,
            Self::AddBookmark,
            Self::HistoryBack,
            Self::HistoryForward,
            Self::EmitFocus,
            Self::CommitFloorplan,
            Self::ResetLayout,
            Self::Host(AppAction::OpenWorkspaceDialog),
            Self::Host(AppAction::OpenDefDialog),
            Self::Host(AppAction::WatchFocusDialog),
            Self::Host(AppAction::ExportPngDialog),
            Self::Host(AppAction::ExportSvgDialog),
            Self::Host(AppAction::ExportFloorplanDialog),
            Self::Host(AppAction::ExportPinConstraintsDialog),
            Self::Host(AppAction::ExportBlockagesDialog),
        ]);
        v
    }

    /// Palette label.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::FitView => "View: Fit Die (F)".into(),
            Self::ToggleGrid => "View: Toggle Grid (G)".into(),
            Self::ToggleTheme => "View: Toggle Theme (Signal Forge / Paper & Ink) (T)".into(),
            Self::Tool(t) => format!("Tool: {} ({})", t.label(), t.shortcut()),
            Self::Undo => "Edit: Undo Floorplan Edit".into(),
            Self::Redo => "Edit: Redo Floorplan Edit".into(),
            Self::Heatmap(k) => format!("Heatmap: {}", k.label()),
            Self::ToggleCts => "Analysis: Toggle CTS Tree".into(),
            Self::ToggleTimingPaths => "Analysis: Toggle Timing Paths".into(),
            Self::ToggleFlylines => "Analysis: Toggle Flylines".into(),
            Self::TogglePinPlan => "Analysis: Toggle Pin-Plan Migration".into(),
            Self::ToggleDiagnostics => "Analysis: Toggle Diagnostics".into(),
            Self::ToggleDelta => "Analysis: Toggle Revision Delta".into(),
            Self::Reload => "File: Reload Workspace".into(),
            Self::ToggleWatch => "File: Toggle --watch HEAD".into(),
            Self::ClearRulers => "Tools: Clear Rulers".into(),
            Self::AddBookmark => "View: Bookmark Current View".into(),
            Self::HistoryBack => "View: Back".into(),
            Self::HistoryForward => "View: Forward".into(),
            Self::EmitFocus => "Cross-Probe: Send Selection (rusteda.focus.v1)".into(),
            Self::CommitFloorplan => "ECO: Commit to Workspace (--base-rev)".into(),
            Self::ResetLayout => "Window: Reset Panel Layout".into(),
            Self::Host(a) => match a {
                AppAction::OpenWorkspaceDialog => "File: Open Workspace...".into(),
                AppAction::OpenDefDialog => "File: Open DEF...".into(),
                AppAction::WatchFocusDialog => "File: Watch Focus File...".into(),
                AppAction::ExportPngDialog => "File: Export PNG...".into(),
                AppAction::ExportSvgDialog => "File: Export SVG...".into(),
                AppAction::ExportFloorplanDialog => "ECO: Export floorplan.json...".into(),
                AppAction::ExportPinConstraintsDialog => {
                    "ECO: Export pin_constraints.json...".into()
                }
                AppAction::ExportBlockagesDialog => "ECO: Export blockages.json...".into(),
                AppAction::Quit => "File: Quit".into(),
            },
        }
    }
}

/// Palette entries matching `query` (case-insensitive fuzzy subsequence).
#[must_use]
pub fn palette_matches(query: &str) -> Vec<PaletteCommand> {
    let needle = query.trim().to_ascii_lowercase().into_bytes();
    PaletteCommand::all()
        .into_iter()
        .filter(|c| fuzzy_ci(&c.label(), &needle))
        .collect()
}

/// Bounded log of equivalent `rustroad ...` commands.
#[derive(Clone, Debug, Default)]
pub struct ReplayLog {
    lines: VecDeque<String>,
}

impl ReplayLog {
    /// Append a line.
    pub fn push(&mut self, line: impl Into<String>) {
        if self.lines.len() >= MAX_REPLAY_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line.into());
    }

    /// Lines, oldest first.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    /// Line count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Empty?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// KPI badge tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KpiTone {
    /// Neutral.
    Neutral,
    /// Good.
    Good,
    /// Warning.
    Warn,
    /// Violation.
    Bad,
}

/// One stage-ribbon KPI badge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kpi {
    /// Label (`Util%`).
    pub label: &'static str,
    /// Formatted value.
    pub value: String,
    /// Tone.
    pub tone: KpiTone,
}

/// Current selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Cell index.
    pub cell: Option<u32>,
    /// Net index.
    pub net: Option<u32>,
    /// IO pin index.
    pub io_pin: Option<usize>,
    /// Diagnostic index.
    pub diagnostic: Option<usize>,
    /// Timing path index.
    pub timing_path: Option<usize>,
    /// Bare region (from focus).
    pub region: Option<Rect>,
}

impl Selection {
    /// Anything selected?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Hover heads-up display.
#[derive(Clone, Debug, PartialEq)]
pub struct HoverHud {
    /// Cursor world position (DBU).
    pub world: [f64; 2],
    /// Cell under the cursor.
    pub cell: Option<u32>,
    /// Display lines.
    pub lines: Vec<String>,
}

/// `--watch` state.
#[derive(Clone, Debug, Default)]
pub struct WatchState {
    /// Following HEAD.
    pub enabled: bool,
    /// HEAD seen at the last probe.
    pub last_head: Option<String>,
    /// Number of HEAD advances observed.
    pub reloads: u64,
}

/// Canvas drag in progress (UI scratch).
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasDrag {
    /// Dragging macro `name`, grabbed at `grab` DBU offset from its origin.
    Macro {
        /// Macro.
        name: String,
        /// Grab offset (DBU).
        grab: [i64; 2],
        /// Current preview origin (DBU).
        preview: [i64; 2],
    },
    /// Rubber-band blockage from `start` to `end` (DBU).
    Blockage {
        /// Anchor.
        start: [i64; 2],
        /// Current corner.
        end: [i64; 2],
    },
}

/// Floorplan / ECO form scratch values.
#[derive(Clone, Debug, Default)]
pub struct EcoForm {
    /// Selected macro in the ECO tab.
    pub macro_name: Option<String>,
    /// Routing layer for new blockages (empty = placement blockage).
    pub blockage_layer: String,
    /// Pin-slot form: pin name.
    pub slot_pin: String,
    /// Pin-slot form: net name.
    pub slot_net: String,
    /// Pin-slot form: edge index into `PinEdge::ALL`.
    pub slot_edge: usize,
    /// Pin-slot form: start (DBU).
    pub slot_start: i64,
    /// Pin-slot form: end (DBU).
    pub slot_end: i64,
    /// Pin-slot form: analog.
    pub slot_analog: bool,
    /// Move-to form: x (DBU).
    pub move_x: i64,
    /// Move-to form: y (DBU).
    pub move_y: i64,
    /// Halo form (DBU).
    pub halo: i64,
    /// Macro the move / halo form values were loaded from.
    pub form_macro: Option<String>,
    /// Last commit / export message.
    pub last_result: Option<Result<String, String>>,
}

/// Diagnostics tab filter.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticsFilter {
    /// Category (`None` = all).
    pub category: Option<String>,
    /// Free-text filter.
    pub text: String,
    /// Errors only.
    pub errors_only: bool,
}

struct LoadRequest {
    ws: PathBuf,
    rev: Option<String>,
    diff_rev: Option<String>,
    limits: Limits,
    overlays: OverlayInputs,
    known: BTreeSet<String>,
}

/// Outcome of a background (or synchronous) workspace load.
#[derive(Debug)]
pub struct LoadResult {
    loaded: Result<Box<LoadedRevision>, String>,
    head: Option<String>,
    new_entries: Vec<StageEntry>,
    timeline_error: Option<String>,
    delta: Option<Result<RevisionDelta, String>>,
}

fn run_load(req: &LoadRequest) -> LoadResult {
    let loaded =
        load_revision(&req.ws, req.rev.as_deref(), &req.limits, &req.overlays).map(Box::new);
    let skip = loaded.as_ref().ok().map(|l| l.scene.revision.clone());
    let (head, mut new_entries, timeline_error) =
        scan_timeline(&req.ws, &req.limits, &req.known, skip.as_deref());
    if let Ok(l) = &loaded {
        new_entries.push(StageEntry::of_scene(&l.scene));
    }
    let delta = match (&loaded, &req.diff_rev) {
        (Ok(l), Some(d)) if *d != l.scene.revision => Some(
            load_revision(&req.ws, Some(d), &req.limits, &OverlayInputs::default())
                .map(|other| rustroad_render::compute_revision_delta(&other.scene, &l.scene)),
        ),
        _ => None,
    };
    LoadResult {
        loaded,
        head,
        new_entries,
        timeline_error,
        delta,
    }
}

// ---------------------------------------------------------------------------------------------
// WorkbenchState
// ---------------------------------------------------------------------------------------------

/// Complete headless workbench state.
pub struct WorkbenchState {
    /// Launch configuration.
    pub config: LaunchConfig,
    /// Workspace directory.
    pub workspace: Option<PathBuf>,
    /// Workspace limits.
    pub limits: Limits,
    /// Overlay inputs re-attached on reload.
    pub overlay_inputs: OverlayInputs,
    /// Active scene.
    pub scene: Option<RoadScene>,
    /// Bumped whenever the scene geometry changes (GPU re-upload).
    pub scene_generation: u64,
    /// Camera.
    pub camera: Camera2D,
    /// Canvas size (physical pixels).
    pub viewport_px: [f32; 2],
    /// Visibility mask.
    pub vis: VisibilityMask,
    /// Theme.
    pub theme: RenderTheme,
    /// Revision timeline.
    pub timeline: StageTimeline,
    /// Open revision.
    pub active_rev: Option<String>,
    /// Comparison revision.
    pub diff_rev: Option<String>,
    /// Delta `diff_rev -> active_rev`.
    pub delta: Option<RevisionDelta>,
    /// `--watch` state.
    pub watch: WatchState,
    /// Hover HUD.
    pub hover: Option<HoverHud>,
    /// Active tool.
    pub tool: ActiveTool,
    /// First ruler point while measuring.
    pub ruler_anchor: Option<SnapPoint>,
    /// Finished rulers.
    pub rulers: Vec<Ruler>,
    /// Bookmarks.
    pub bookmarks: Vec<Bookmark>,
    /// Camera history.
    pub history: ViewHistory,
    /// Object browser.
    pub browser: ObjectBrowser,
    /// Command palette open.
    pub command_palette_open: bool,
    /// Command palette query.
    pub command_query: String,
    /// CLI replay log.
    pub replay: ReplayLog,
    /// Floorplan editor (when a scene is loaded).
    pub editor: Option<FloorplanEditor>,
    /// Background jobs.
    pub jobs: BackgroundJobs,
    /// Extra CLI args per job kind (UI text).
    pub job_extra_args: BTreeMap<JobKind, String>,
    /// Focus endpoint.
    pub focus_session: FocusSession,
    /// `--watch-focus` watcher.
    pub focus_watcher: Option<FocusWatcher>,
    /// Focus bus written by cross-probe actions.
    pub focus_bus: PathBuf,
    /// Last applied focus resolution.
    pub last_focus: Option<FocusResolution>,
    /// Selection.
    pub selection: Selection,
    /// Status bar text.
    pub status_message: String,
    /// Non-fatal warnings (overlay attach failures, ...).
    pub warnings: Vec<String>,
    /// Canvas texture must be re-rendered.
    pub viewport_dirty: bool,
    /// Theme changed: `egui` style must be re-applied.
    pub theme_dirty: bool,
    /// Grid overlay.
    pub show_grid: bool,
    /// Minimap corner box.
    pub show_minimap: bool,
    /// Hover HUD.
    pub show_hud: bool,
    /// Dock layout reset requested.
    pub reset_dock_requested: bool,
    /// Background load in flight.
    pub is_loading: bool,
    /// Load on a worker thread (GUI) instead of synchronously (headless).
    pub async_loads: bool,
    /// Event-loop wake callback for background work.
    pub wake: Option<JobWakeFn>,
    /// Canvas drag scratch.
    pub drag: Option<CanvasDrag>,
    /// ECO form scratch.
    pub eco_form: EcoForm,
    /// Diagnostics filter.
    pub diag_filter: DiagnosticsFilter,
    /// Had explicit halo blockages in the loaded scene.
    scene_halo_blockages: bool,
    pending_load: Option<mpsc::Receiver<LoadResult>>,
}

impl std::fmt::Debug for WorkbenchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkbenchState")
            .field("workspace", &self.workspace)
            .field("active_rev", &self.active_rev)
            .field("cells", &self.scene.as_ref().map(|s| s.cells.len()))
            .field("theme", &self.theme)
            .field("tool", &self.tool)
            .finish_non_exhaustive()
    }
}

impl WorkbenchState {
    fn blank(config: LaunchConfig) -> Self {
        let focus_bus = config
            .watch_focus
            .clone()
            .unwrap_or_else(default_focus_bus_path);
        let focus_watcher = config.watch_focus.clone().map(FocusWatcher::new);
        Self {
            workspace: config.workspace.clone(),
            limits: config.limits.clone(),
            overlay_inputs: OverlayInputs::from_config(&config),
            scene: None,
            scene_generation: 0,
            camera: Camera2D::default(),
            viewport_px: [1600.0, 1000.0],
            vis: VisibilityMask::default(),
            theme: config.theme,
            timeline: StageTimeline::default(),
            active_rev: None,
            diff_rev: None,
            delta: None,
            watch: WatchState {
                enabled: config.watch,
                ..WatchState::default()
            },
            hover: None,
            tool: ActiveTool::PanSelect,
            ruler_anchor: None,
            rulers: Vec::new(),
            bookmarks: Vec::new(),
            history: ViewHistory::default(),
            browser: ObjectBrowser::new(),
            command_palette_open: false,
            command_query: String::new(),
            replay: ReplayLog::default(),
            editor: None,
            jobs: BackgroundJobs::default(),
            job_extra_args: BTreeMap::new(),
            focus_session: FocusSession::default(),
            focus_watcher,
            focus_bus,
            last_focus: None,
            selection: Selection::default(),
            status_message: "Ready".to_owned(),
            warnings: Vec::new(),
            viewport_dirty: true,
            theme_dirty: true,
            show_grid: false,
            show_minimap: true,
            show_hud: true,
            reset_dock_requested: false,
            is_loading: false,
            async_loads: false,
            wake: None,
            drag: None,
            eco_form: EcoForm::default(),
            diag_filter: DiagnosticsFilter::default(),
            scene_halo_blockages: false,
            pending_load: None,
            config,
        }
    }

    /// Build the state and synchronously load the configured workspace revision or DEF.
    #[must_use]
    pub fn new(config: LaunchConfig) -> Self {
        let mut state = Self::blank(config);
        if let Some(ws) = state.workspace.clone() {
            let rev = state.config.revision.clone();
            if let Err(e) = state.load_workspace_blocking(&ws, rev.as_deref()) {
                state.status_message = e;
            }
            state.watch.last_head = probe_head_lockless(&ws);
        } else if let Some(def) = state.config.def_path.clone() {
            match rustroad_render::load_scene_from_def_lef(&def, &state.config.lef_paths) {
                Ok(mut scene) => {
                    state.warnings = attach_overlays(&mut scene, &state.overlay_inputs);
                    state.timeline.upsert(StageEntry::of_scene(&scene));
                    state.install_scene(scene, None, None);
                    state.status_message = format!("Loaded {}", def.display());
                }
                Err(e) => state.status_message = format!("DEF load failed: {e}"),
            }
        }
        state
    }

    /// State over an in-memory scene (tests, benchmarks, synthetic stress scenes).
    #[must_use]
    pub fn from_scene(scene: RoadScene, theme: RenderTheme) -> Self {
        let mut state = Self::blank(LaunchConfig {
            theme,
            ..LaunchConfig::default()
        });
        state.timeline.upsert(StageEntry::of_scene(&scene));
        state.install_scene(scene, None, None);
        state
    }

    /// Install `scene` as the active scene (keeps the camera when the design is unchanged).
    pub fn install_scene(
        &mut self,
        scene: RoadScene,
        rows: Option<Vec<Row>>,
        site_name: Option<&str>,
    ) {
        let same_design = self
            .scene
            .as_ref()
            .is_some_and(|s| s.design_name == scene.design_name && s.die_area == scene.die_area);
        self.scene_halo_blockages = scene.blockages.iter().any(|b| b.is_halo);
        self.editor = Some(FloorplanEditor::from_scene(&scene, rows, site_name));
        self.active_rev = Some(scene.revision.clone());
        if let Some(delta) = &self.delta {
            let mut scene = scene;
            scene.overlays.delta = Some(delta.clone());
            self.scene = Some(scene);
        } else {
            self.scene = Some(scene);
        }
        if let Some(s) = &self.scene {
            self.vis.sync_to_scene(s);
            let n_cells = s.cells.len() as u32;
            if self.selection.cell.is_some_and(|c| c >= n_cells) {
                self.selection = Selection::default();
            }
        }
        if !same_design {
            self.selection = Selection::default();
            self.fit_view();
        }
        self.sync_selection_to_vis();
        self.browser.mark_dirty();
        self.scene_generation = self.scene_generation.wrapping_add(1);
        self.viewport_dirty = true;
    }

    fn load_request(&self, ws: &Path, rev: Option<&str>) -> LoadRequest {
        LoadRequest {
            ws: ws.to_path_buf(),
            rev: rev.map(str::to_owned),
            diff_rev: self.diff_rev.clone(),
            limits: self.limits.clone(),
            overlays: self.overlay_inputs.clone(),
            known: self.timeline.known(),
        }
    }

    fn apply_load(&mut self, result: LoadResult) -> Result<(), String> {
        self.is_loading = false;
        if result.head.is_some() {
            self.timeline.head.clone_from(&result.head);
        }
        for e in result.new_entries {
            self.timeline.upsert(e);
        }
        self.timeline.error = result.timeline_error;
        match result.delta {
            Some(Ok(d)) => self.delta = Some(d),
            Some(Err(e)) => {
                self.delta = None;
                self.warnings.push(format!("diff revision: {e}"));
            }
            None => {
                if self.diff_rev.is_none() {
                    self.delta = None;
                }
            }
        }
        let loaded = result.loaded?;
        let LoadedRevision {
            scene,
            rows,
            site_name,
            warnings,
        } = *loaded;
        self.warnings = warnings;
        let rev = scene.revision.clone();
        self.install_scene(scene, Some(rows), Some(&site_name));
        if self.delta.is_some() {
            self.vis.show_delta_vectors = true;
        }
        self.status_message = format!("Loaded {} ({} revisions)", rev, self.timeline.entries.len());
        Ok(())
    }

    /// Synchronously load revision `rev` (or HEAD) of `ws` plus any new timeline entries.
    ///
    /// # Errors
    /// The workspace error text.
    pub fn load_workspace_blocking(&mut self, ws: &Path, rev: Option<&str>) -> Result<(), String> {
        self.workspace = Some(ws.to_path_buf());
        let req = self.load_request(ws, rev);
        self.apply_load(run_load(&req))
    }

    /// Load revision `rev` (or HEAD): on a worker thread when [`Self::async_loads`] is set,
    /// otherwise synchronously.
    ///
    /// # Errors
    /// No workspace, or (synchronous mode) the workspace error text.
    pub fn request_load(&mut self, rev: Option<&str>) -> Result<(), String> {
        let ws = self
            .workspace
            .clone()
            .ok_or_else(|| "NO_WORKSPACE: open a workspace first".to_owned())?;
        if !self.async_loads {
            return self.load_workspace_blocking(&ws, rev);
        }
        let req = self.load_request(&ws, rev);
        let (tx, rx) = mpsc::channel();
        let wake = self.wake.clone();
        std::thread::Builder::new()
            .name("rustroad-ws-loader".to_owned())
            .spawn(move || {
                let result = run_load(&req);
                if tx.send(result).is_ok()
                    && let Some(w) = wake
                {
                    w();
                }
            })
            .map_err(|e| format!("loader thread: {e}"))?;
        self.pending_load = Some(rx);
        self.is_loading = true;
        self.status_message = format!("Loading {}...", rev.unwrap_or("HEAD"));
        Ok(())
    }

    /// Switch the open revision.
    ///
    /// # Errors
    /// Workspace error.
    pub fn switch_revision(&mut self, rev: &str) -> Result<(), String> {
        let head = self.timeline.head.clone();
        let r = self.request_load(Some(rev));
        if r.is_ok() {
            self.replay
                .push(self.render_command_for(Some(rev), "view.png"));
            if head.as_deref() != Some(rev) {
                self.status_message = format!("Viewing {rev} (HEAD {})", head.unwrap_or_default());
            }
        }
        r
    }

    /// Reload the open revision (or HEAD when following it).
    ///
    /// # Errors
    /// Workspace error.
    pub fn reload(&mut self) -> Result<(), String> {
        let rev = if self.following_head() {
            None
        } else {
            self.active_rev.clone()
        };
        self.request_load(rev.as_deref())
    }

    /// Open another workspace (HEAD revision); resets the timeline and comparison revision.
    ///
    /// # Errors
    /// Workspace error (synchronous mode).
    pub fn open_workspace(&mut self, ws: PathBuf) -> Result<(), String> {
        self.workspace = Some(ws.clone());
        self.config.workspace = Some(ws.clone());
        self.config.def_path = None;
        self.timeline = StageTimeline::default();
        self.diff_rev = None;
        self.delta = None;
        self.watch.last_head = probe_head_lockless(&ws);
        self.replay.push(format!(
            "rustroad -w {} view",
            crate::editor::shell_quote(&ws.display().to_string())
        ));
        self.request_load(None)
    }

    /// Open a standalone DEF (+ LEFs) without a workspace.
    ///
    /// # Errors
    /// DEF / LEF parse error.
    pub fn open_def(&mut self, def: &Path, lefs: &[PathBuf]) -> Result<(), String> {
        let mut scene = rustroad_render::load_scene_from_def_lef(def, lefs)
            .map_err(|e| format!("DEF load failed: {e}"))?;
        self.warnings = attach_overlays(&mut scene, &self.overlay_inputs);
        self.workspace = None;
        self.config.workspace = None;
        self.config.def_path = Some(def.to_path_buf());
        self.config.lef_paths = lefs.to_vec();
        self.timeline = StageTimeline::default();
        self.diff_rev = None;
        self.delta = None;
        self.timeline.upsert(StageEntry::of_scene(&scene));
        self.install_scene(scene, None, None);
        let mut line = format!(
            "rustroad view --def {}",
            crate::editor::shell_quote(&def.display().to_string())
        );
        for l in lefs {
            line.push_str(" --lef ");
            line.push_str(&crate::editor::shell_quote(&l.display().to_string()));
        }
        self.replay.push(line);
        self.status_message = format!("Loaded {}", def.display());
        Ok(())
    }

    /// Is the open revision the workspace HEAD?
    #[must_use]
    pub fn following_head(&self) -> bool {
        match (&self.active_rev, &self.timeline.head) {
            (Some(a), Some(h)) => a == h,
            _ => true,
        }
    }

    /// Select (or clear) the comparison revision and compute `RevisionDelta(diff -> active)`.
    ///
    /// # Errors
    /// Workspace error while loading the comparison revision.
    pub fn set_diff_rev(&mut self, rev: Option<String>) -> Result<(), String> {
        self.diff_rev = rev;
        let Some(diff) = self.diff_rev.clone() else {
            self.delta = None;
            if let Some(s) = self.scene.as_mut() {
                s.overlays.delta = None;
            }
            self.vis.show_delta_vectors = false;
            self.vis.show_delta_changes = false;
            self.viewport_dirty = true;
            return Ok(());
        };
        let (Some(ws), Some(scene)) = (self.workspace.clone(), self.scene.as_mut()) else {
            return Err("NO_WORKSPACE: diff revisions need a workspace".into());
        };
        let other = load_revision(&ws, Some(&diff), &self.limits, &OverlayInputs::default())?;
        let delta = rustroad_render::compute_revision_delta(&other.scene, scene);
        scene.overlays.delta = Some(delta.clone());
        self.delta = Some(delta);
        self.vis.show_delta_vectors = true;
        self.vis.show_delta_changes = true;
        self.viewport_dirty = true;
        self.scene_generation = self.scene_generation.wrapping_add(1);
        let active = self.active_rev.clone();
        self.replay
            .push(self.render_command_for(active.as_deref(), "delta.png"));
        Ok(())
    }

    /// Lockless `--watch` probe: when HEAD advanced, refresh the timeline and (if following
    /// HEAD) load the new revision. Returns `true` when HEAD changed.
    pub fn poll_watch(&mut self) -> bool {
        if !self.watch.enabled || self.is_loading {
            return false;
        }
        let Some(ws) = self.workspace.clone() else {
            return false;
        };
        let Some(head) = probe_head_lockless(&ws) else {
            return false;
        };
        if self.watch.last_head.as_deref() == Some(head.as_str()) {
            return false;
        }
        let follow = self.following_head();
        self.watch.last_head = Some(head.clone());
        self.watch.reloads += 1;
        let rev = if follow {
            None
        } else {
            self.active_rev.clone()
        };
        if let Err(e) = self.request_load(rev.as_deref()) {
            self.status_message = format!("--watch reload failed: {e}");
        } else if !self.async_loads {
            self.status_message = format!("--watch: HEAD advanced to {head}");
        }
        true
    }

    /// Cheap probe for the event-loop poller: would [`Self::poll_watch`] or
    /// [`Self::poll_focus`] find something new? (metadata / 32-byte reads only)
    #[must_use]
    pub fn external_change_pending(&self) -> bool {
        let head_moved = self.watch.enabled
            && self
                .workspace
                .as_deref()
                .and_then(probe_head_lockless)
                .is_some_and(|h| self.watch.last_head.as_deref() != Some(h.as_str()));
        head_moved
            || self
                .focus_watcher
                .as_ref()
                .is_some_and(FocusWatcher::changed)
    }

    /// Drain finished loads, jobs, `--watch` and focus events. Returns `true` when anything
    /// visible changed.
    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        if let Some(rx) = &self.pending_load {
            match rx.try_recv() {
                Ok(result) => {
                    self.pending_load = None;
                    if let Err(e) = self.apply_load(result) {
                        self.status_message = format!("Load failed: {e}");
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_load = None;
                    self.is_loading = false;
                    self.status_message = "Load worker exited without a result".into();
                    changed = true;
                }
            }
        }
        if let Some(event) = self.jobs.poll() {
            self.on_job_event(&event);
            changed = true;
        }
        changed |= self.poll_watch();
        changed |= self.poll_focus();
        changed
    }

    fn on_job_event(&mut self, event: &JobEvent) {
        self.status_message = format!(
            "{} ({:.1}s)",
            event.status.label(),
            event.elapsed.as_secs_f64()
        );
        if event.reload_workspace {
            self.watch.last_head = None;
            if let Err(e) = self.request_load(None) {
                self.status_message = format!("{}; reload failed: {e}", event.status.label());
            }
            if let Some(ws) = &self.workspace {
                self.watch.last_head = probe_head_lockless(ws);
            }
        }
    }

    /// Launch background `rustroad` pass `kind` on the open workspace (`--base-rev` = HEAD).
    ///
    /// # Errors
    /// A job is already running or the process cannot start.
    pub fn launch_job(&mut self, kind: JobKind) -> Result<(), String> {
        let program = self
            .config
            .rustroad_bin
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| "JOB_SPAWN: cannot locate the rustroad executable".to_owned())?;
        let base = self
            .workspace
            .as_deref()
            .and_then(probe_head_lockless)
            .or_else(|| self.active_rev.clone());
        let extra = split_args(self.job_extra_args.get(&kind).map_or("", String::as_str));
        let spec = JobSpec::rustroad(
            kind,
            &program,
            self.workspace.as_deref(),
            base.as_deref(),
            &extra,
        );
        let line = spec.command_line();
        self.jobs.spawn(spec)?;
        self.replay.push(line);
        self.status_message = format!("Started {}", kind.subcommand());
        Ok(())
    }

    // ----------------------------------------------------------------------------------------
    // Camera & picking
    // ----------------------------------------------------------------------------------------

    /// Resize the canvas (physical pixels).
    pub fn set_viewport_px(&mut self, w: f32, h: f32) {
        let next = [w.max(1.0), h.max(1.0)];
        if (next[0] - self.viewport_px[0]).abs() > 0.5
            || (next[1] - self.viewport_px[1]).abs() > 0.5
        {
            self.viewport_px = next;
            self.viewport_dirty = true;
        }
    }

    /// Zoom to the die.
    pub fn fit_view(&mut self) {
        if let Some(s) = &self.scene {
            self.camera =
                Camera2D::fit_rect(s.die_area, self.viewport_px[0], self.viewport_px[1], 0.04);
            self.viewport_dirty = true;
        }
    }

    /// Jump to `rect` (recorded in the view history).
    pub fn focus_rect(&mut self, rect: Rect) {
        self.history.push(self.camera);
        let pad = Rect {
            lx: rect.lx.min(rect.ux),
            ly: rect.ly.min(rect.uy),
            ux: rect.ux.max(rect.lx + 1),
            uy: rect.uy.max(rect.ly + 1),
        };
        self.camera = Camera2D::fit_rect(pad, self.viewport_px[0], self.viewport_px[1], 0.25);
        self.viewport_dirty = true;
    }

    /// Pan by screen pixels.
    pub fn pan_px(&mut self, dx: f32, dy: f32) {
        if dx != 0.0 || dy != 0.0 {
            self.camera.pan_px(dx, dy);
            self.viewport_dirty = true;
        }
    }

    /// Zoom by `factor` around canvas pixel `(x, y)`.
    pub fn zoom_at_px(&mut self, factor: f64, x: f32, y: f32) {
        if (factor - 1.0).abs() > f64::EPSILON {
            self.camera
                .zoom_at_px(factor, x, y, self.viewport_px[0], self.viewport_px[1]);
            self.viewport_dirty = true;
        }
    }

    /// Canvas pixel -> DBU.
    #[must_use]
    pub fn screen_to_world(&self, x: f32, y: f32) -> [f64; 2] {
        self.camera
            .screen_to_world(x, y, self.viewport_px[0], self.viewport_px[1])
    }

    /// DBU -> canvas pixel.
    #[must_use]
    pub fn world_to_screen(&self, x: f64, y: f64) -> [f32; 2] {
        self.camera
            .world_to_screen(x, y, self.viewport_px[0], self.viewport_px[1])
    }

    /// Cell under canvas pixel `(x, y)`.
    #[must_use]
    pub fn pick_at_px(&self, x: f32, y: f32) -> Option<u32> {
        let s = self.scene.as_ref()?;
        let [wx, wy] = self.screen_to_world(x, y);
        s.pick_cell_at_dbu(wx.round() as i64, wy.round() as i64)
    }

    /// Magnetic snap radius (DBU) for a 10 px pick aperture.
    #[must_use]
    pub fn snap_radius_dbu(&self) -> f64 {
        self.camera.dbu_per_px * 10.0
    }

    /// Update the hover HUD for canvas pixel `(x, y)` (`None` clears it).
    pub fn update_hover(&mut self, at: Option<[f32; 2]>) {
        let (Some([x, y]), Some(s)) = (at, self.scene.as_ref()) else {
            self.hover = None;
            return;
        };
        let world = self.screen_to_world(x, y);
        let um = f64::from(s.dbu_per_micron.max(1));
        let cell = s.pick_cell_at_dbu(world[0].round() as i64, world[1].round() as i64);
        let mut lines = vec![format!(
            "({:.3}, {:.3}) um  [{}, {}] DBU",
            world[0] / um,
            world[1] / um,
            world[0].round() as i64,
            world[1].round() as i64
        )];
        if let Some(c) = cell.and_then(|i| s.cells.get(i as usize)) {
            lines.push(format!("{} ({})", c.name, c.master));
            lines.push(format!(
                "{} · {:.2} x {:.2} um{}",
                c.role.label(),
                (c.rect.ux - c.rect.lx) as f64 / um,
                (c.rect.uy - c.rect.ly) as f64 / um,
                if c.fixed { " · FIXED" } else { "" }
            ));
        }
        if let Some(t) = s.overlays.heatmap(self.vis.active_heatmap).and_then(|g| {
            g.tiles
                .iter()
                .find(|t| {
                    world[0] >= t.rect.lx as f64
                        && world[0] <= t.rect.ux as f64
                        && world[1] >= t.rect.ly as f64
                        && world[1] <= t.rect.uy as f64
                })
                .map(|t| (g, t))
        }) {
            lines.push(format!("{}: {:.3} {}", t.0.title, t.1.value, t.0.unit));
        }
        self.hover = Some(HoverHud { world, cell, lines });
    }

    /// Ruler click at canvas pixel `(x, y)`: first click anchors, second finishes.
    pub fn ruler_click(&mut self, x: f32, y: f32) -> Option<Ruler> {
        let s = self.scene.as_ref()?;
        let [wx, wy] = self.screen_to_world(x, y);
        let p = snap_point(s, wx, wy, self.snap_radius_dbu());
        match self.ruler_anchor.take() {
            None => {
                self.ruler_anchor = Some(p);
                None
            }
            Some(a) => {
                let r = Ruler { a, b: p };
                self.rulers.push(r);
                if self.rulers.len() > MAX_RULERS {
                    self.rulers.remove(0);
                }
                self.status_message = r.label(s.dbu_per_micron);
                Some(r)
            }
        }
    }

    /// Bookmark the current view.
    pub fn add_bookmark(&mut self, name: Option<String>) {
        let name = name.unwrap_or_else(|| format!("View {}", self.bookmarks.len() + 1));
        self.bookmarks.push(Bookmark {
            name,
            camera: self.camera,
        });
        if self.bookmarks.len() > MAX_BOOKMARKS {
            self.bookmarks.remove(0);
        }
    }

    /// Jump to bookmark `i`.
    pub fn goto_bookmark(&mut self, i: usize) {
        if let Some(b) = self.bookmarks.get(i) {
            let cam = b.camera;
            self.history.push(self.camera);
            self.camera = cam;
            self.viewport_dirty = true;
        }
    }

    /// View history back.
    pub fn history_back(&mut self) {
        if let Some(c) = self.history.back(self.camera) {
            self.camera = c;
            self.viewport_dirty = true;
        }
    }

    /// View history forward.
    pub fn history_forward(&mut self) {
        if let Some(c) = self.history.forward(self.camera) {
            self.camera = c;
            self.viewport_dirty = true;
        }
    }

    // ----------------------------------------------------------------------------------------
    // Selection
    // ----------------------------------------------------------------------------------------

    /// Mirror the selection into the visibility mask.
    pub fn sync_selection_to_vis(&mut self) {
        self.vis.selected_cell = self.selection.cell;
        self.vis.selected_net = self.selection.net;
        self.vis.selected_timing_path = self.selection.timing_path;
        if self.selection.timing_path.is_some() {
            self.vis.show_timing_paths = true;
        }
        self.viewport_dirty = true;
    }

    /// Clear the selection and focus highlights.
    pub fn clear_selection(&mut self) {
        self.selection = Selection::default();
        self.vis.highlight_rects.clear();
        self.sync_selection_to_vis();
    }

    /// Select cell `idx` (and the macro in the ECO form).
    pub fn select_cell(&mut self, idx: Option<u32>) {
        self.selection = Selection {
            cell: idx,
            ..Selection::default()
        };
        if let (Some(i), Some(s)) = (idx, self.scene.as_ref())
            && let Some(c) = s.cells.get(i as usize)
            && matches!(c.role, CellRole::Macro | CellRole::VirtualMacro)
        {
            self.eco_form.macro_name = Some(c.name.clone());
        }
        self.sync_selection_to_vis();
    }

    /// Select net `id`.
    pub fn select_net(&mut self, id: Option<u32>) {
        self.selection = Selection {
            net: id,
            ..Selection::default()
        };
        self.sync_selection_to_vis();
    }

    /// Select timing path `i` and zoom to it.
    pub fn select_timing_path(&mut self, i: Option<usize>) {
        self.selection = Selection {
            timing_path: i,
            ..Selection::default()
        };
        self.sync_selection_to_vis();
        if let (Some(i), Some(s)) = (i, self.scene.as_ref())
            && let Some(b) = timing_path_bbox(s, i)
        {
            self.focus_rect(b);
        }
    }

    /// Select diagnostic `i` and zoom to it.
    pub fn select_diagnostic(&mut self, i: Option<usize>, zoom: bool) {
        self.selection = Selection {
            diagnostic: i,
            ..Selection::default()
        };
        self.sync_selection_to_vis();
        if zoom
            && let (Some(i), Some(s)) = (i, self.scene.as_ref())
            && let Some(d) = s.overlays.diagnostics.get(i)
        {
            let r = d.rect;
            self.focus_rect(r);
        }
    }

    /// Select browser object `idx` of the active category and zoom to it.
    pub fn select_browser_object(&mut self, idx: u32, zoom: bool) {
        let category = self.browser.category;
        self.browser.selected = Some(idx);
        match category {
            BrowserCategory::Instances
            | BrowserCategory::Macros
            | BrowserCategory::ClockBuffers => {
                self.select_cell(Some(idx));
            }
            BrowserCategory::Nets => self.select_net(Some(idx)),
            BrowserCategory::IoPins => {
                self.selection = Selection {
                    io_pin: Some(idx as usize),
                    ..Selection::default()
                };
                self.sync_selection_to_vis();
            }
            BrowserCategory::Diagnostics => self.select_diagnostic(Some(idx as usize), false),
        }
        if zoom
            && let Some(r) = self
                .scene
                .as_ref()
                .and_then(|s| ObjectBrowser::bbox(s, category, idx))
        {
            self.focus_rect(r);
        }
    }

    /// DBU box of the current selection.
    #[must_use]
    pub fn selection_bbox(&self) -> Option<Rect> {
        let s = self.scene.as_ref()?;
        let sel = &self.selection;
        sel.cell
            .and_then(|i| s.cells.get(i as usize).map(|c| c.rect))
            .or_else(|| sel.net.and_then(|n| net_bbox(s, n)))
            .or_else(|| sel.io_pin.and_then(|i| s.io_pins.get(i).map(|p| p.rect)))
            .or_else(|| {
                sel.diagnostic
                    .and_then(|i| s.overlays.diagnostics.get(i).map(|d| d.rect))
            })
            .or_else(|| sel.timing_path.and_then(|i| timing_path_bbox(s, i)))
            .or(sel.region)
    }

    // ----------------------------------------------------------------------------------------
    // Cross-probing
    // ----------------------------------------------------------------------------------------

    /// Apply an incoming `rusteda.focus.v1` message (echo / replay suppressed).
    pub fn apply_focus_message(&mut self, msg: &FocusMessage) -> FocusVerdict {
        let verdict = self.focus_session.observe(msg);
        if verdict != FocusVerdict::Accept {
            return verdict;
        }
        let Some(scene) = self.scene.as_ref() else {
            self.status_message = format!("Focus from {} ignored: no design open", msg.origin);
            return verdict;
        };
        let res = resolve_focus(scene, msg);
        self.vis.highlight_rects = res.highlights.clone();
        self.selection = Selection {
            cell: res.selected_cell,
            net: res.selected_net,
            io_pin: None,
            diagnostic: res.selected_diagnostic,
            timing_path: res.selected_timing_path,
            region: if res.selected_cell.is_none() && res.selected_net.is_none() {
                res.bbox
            } else {
                None
            },
        };
        self.sync_selection_to_vis();
        if let Some(b) = res.bbox {
            self.focus_rect(b);
        }
        self.status_message = if res.is_resolved() {
            format!("Focus from {}: {}", msg.origin, res.found.join(", "))
        } else {
            format!(
                "Focus from {}: unresolved {}",
                msg.origin,
                msg.describe_targets()
            )
        };
        self.last_focus = Some(res);
        verdict
    }

    /// Poll the `--watch-focus` file. Returns `true` when a message was applied.
    pub fn poll_focus(&mut self) -> bool {
        let Some(msg) = self.focus_watcher.as_mut().and_then(FocusWatcher::poll) else {
            return false;
        };
        self.apply_focus_message(&msg) == FocusVerdict::Accept
    }

    /// Start watching `path` for focus messages (and publish to it).
    pub fn set_focus_watch(&mut self, path: Option<PathBuf>) {
        if let Some(p) = &path {
            self.focus_bus.clone_from(p);
        }
        self.focus_watcher = path.map(FocusWatcher::new);
    }

    /// Publish the current selection on the focus bus. Returns the message written.
    ///
    /// # Errors
    /// Nothing selected or the bus cannot be written.
    pub fn emit_focus(&mut self, target_tool: Option<&str>) -> Result<FocusMessage, String> {
        let bus = self.focus_bus.clone();
        let seq = self.focus_session.next_seq(Some(&bus));
        let scene = self
            .scene
            .as_ref()
            .ok_or_else(|| "FOCUS_EMPTY: no design open".to_owned())?;
        let msg = emit_focus_for_selection(scene, self, seq)
            .ok_or_else(|| "FOCUS_EMPTY: nothing selected".to_owned())?;
        write_focus_message(&bus, &msg)?;
        if let Some(w) = self.focus_watcher.as_mut().filter(|w| w.path() == bus) {
            w.mark_seen();
        }
        self.status_message = format!(
            "Sent {} to {} (seq {})",
            msg.describe_targets(),
            target_tool.unwrap_or("focus bus"),
            msg.seq
        );
        self.replay.push(format!(
            "# focus -> {}: {}",
            bus.display(),
            msg.to_json().unwrap_or_default()
        ));
        Ok(msg)
    }

    // ----------------------------------------------------------------------------------------
    // View options
    // ----------------------------------------------------------------------------------------

    /// Set the theme.
    pub fn set_theme(&mut self, theme: RenderTheme) {
        if self.theme != theme {
            self.theme = theme;
            self.theme_dirty = true;
            self.viewport_dirty = true;
        }
    }

    /// Toggle Signal Forge / Paper & Ink.
    pub fn toggle_theme(&mut self) {
        self.set_theme(match self.theme {
            RenderTheme::SignalForgeDark => RenderTheme::PaperLight,
            RenderTheme::PaperLight => RenderTheme::SignalForgeDark,
        });
    }

    /// Select the active heatmap.
    pub fn set_heatmap(&mut self, kind: HeatmapKind) {
        if self.vis.active_heatmap != kind {
            self.vis.active_heatmap = kind;
            self.viewport_dirty = true;
            let rev = self.active_rev.clone();
            self.replay
                .push(self.render_command_for(rev.as_deref(), "view.png"));
        }
    }

    /// Mark the canvas for re-render after a visibility change.
    pub fn touch_vis(&mut self) {
        self.viewport_dirty = true;
    }

    /// KPI badges of the open revision.
    #[must_use]
    pub fn kpis(&self) -> Vec<Kpi> {
        let Some(s) = &self.scene else {
            return Vec::new();
        };
        let q = &s.qor;
        let um = f64::from(s.dbu_per_micron.max(1));
        let mut v = vec![
            Kpi {
                label: "Util%",
                value: format!("{:.1}", q.utilization_pct),
                tone: if q.utilization_pct > 85.0 {
                    KpiTone::Warn
                } else {
                    KpiTone::Neutral
                },
            },
            Kpi {
                label: "HPWL",
                value: format!("{:.3} mm", q.total_hpwl_dbu as f64 / um / 1000.0),
                tone: KpiTone::Neutral,
            },
        ];
        v.push(match (q.wns_ns, q.tns_ns) {
            (Some(w), t) => Kpi {
                label: "WNS/TNS",
                value: format!("{w:.3} / {:.2} ns", t.unwrap_or(0.0)),
                tone: if w < 0.0 { KpiTone::Bad } else { KpiTone::Good },
            },
            (None, _) => Kpi {
                label: "WNS/TNS",
                value: "n/a".into(),
                tone: KpiTone::Neutral,
            },
        });
        v.push(match q.max_ir_mv {
            Some(mv) => Kpi {
                label: "IR mV",
                value: format!("{mv:.1}"),
                tone: if mv > 60.0 {
                    KpiTone::Warn
                } else {
                    KpiTone::Good
                },
            },
            None => Kpi {
                label: "IR mV",
                value: "n/a".into(),
                tone: KpiTone::Neutral,
            },
        });
        v.push(Kpi {
            label: "Ant",
            value: q.antenna_violations.to_string(),
            tone: if q.antenna_violations > 0 {
                KpiTone::Bad
            } else {
                KpiTone::Good
            },
        });
        v.push(Kpi {
            label: "DRC",
            value: q.drc_markers.to_string(),
            tone: if q.drc_markers > 0 {
                KpiTone::Bad
            } else {
                KpiTone::Good
            },
        });
        v
    }

    /// Equivalent `rustroad render` command of the current view for revision `rev`.
    #[must_use]
    pub fn render_command_for(&self, rev: Option<&str>, out: &str) -> String {
        use crate::editor::shell_quote;
        let mut parts = vec!["rustroad".to_owned()];
        if let Some(ws) = &self.workspace {
            parts.push("-w".into());
            parts.push(shell_quote(&ws.display().to_string()));
        }
        parts.push("render".into());
        if let Some(r) = rev {
            parts.push(format!("--rev {}", shell_quote(r)));
        }
        if let Some(d) = &self.diff_rev {
            parts.push(format!("--diff-rev {}", shell_quote(d)));
        }
        if self.workspace.is_none()
            && let Some(def) = &self.config.def_path
        {
            parts.push(format!("--def {}", shell_quote(&def.display().to_string())));
            for lef in &self.config.lef_paths {
                parts.push(format!("--lef {}", shell_quote(&lef.display().to_string())));
            }
        }
        parts.push(format!(
            "--theme {}",
            match self.theme {
                RenderTheme::SignalForgeDark => "signal-forge-dark",
                RenderTheme::PaperLight => "paper-light",
            }
        ));
        parts.push(format!(
            "--heatmap {}",
            match self.vis.active_heatmap {
                HeatmapKind::None => "none",
                HeatmapKind::PlacementDensity => "density",
                HeatmapKind::RoutingCongestion => "congestion",
                HeatmapKind::IrDrop => "ir",
                HeatmapKind::EmUtilization => "em",
            }
        ));
        for (on, name) in [
            (self.vis.show_cts, "cts"),
            (self.vis.show_timing_paths, "timing"),
            (self.vis.show_flylines, "flylines"),
            (self.vis.show_pin_migrations, "pin-plan"),
            (self.vis.show_diagnostics, "diagnostics"),
            (
                self.vis.show_delta_vectors || self.vis.show_delta_changes,
                "delta",
            ),
        ] {
            if on {
                parts.push(format!("--overlay {name}"));
            }
        }
        for (flag, path) in [
            ("--timing", &self.overlay_inputs.timing),
            ("--ir-overlay", &self.overlay_inputs.ir),
            ("--pin-plan", &self.overlay_inputs.pin_plan),
            ("--antenna", &self.overlay_inputs.antenna),
        ] {
            if let Some(p) = path {
                parts.push(format!("{flag} {}", shell_quote(&p.display().to_string())));
            }
        }
        parts.push(format!(
            "--width {} --height {}",
            self.viewport_px[0].round() as u32,
            self.viewport_px[1].round() as u32
        ));
        parts.push(format!("--out {}", shell_quote(out)));
        parts.join(" ")
    }

    // ----------------------------------------------------------------------------------------
    // Floorplan editor glue
    // ----------------------------------------------------------------------------------------

    /// Mirror the editor's macros and blockages into the scene for display.
    pub fn sync_editor_to_scene(&mut self) {
        let (Some(ed), Some(scene)) = (self.editor.as_ref(), self.scene.as_mut()) else {
            return;
        };
        for m in &ed.macros {
            if let Some(c) = scene.cells.get_mut(m.cell_index as usize) {
                c.rect = m.rect();
                c.orientation = m.state.orientation;
                c.fixed = m.state.fixed;
                c.halo = m.state.halo;
            }
        }
        let mut blockages = ed.blockages.clone();
        if self.scene_halo_blockages {
            blockages.extend(
                ed.macros
                    .iter()
                    .filter(|m| m.state.halo > 0)
                    .map(|m| BlockageRect {
                        label: format!("{}_halo", m.name),
                        rect: m.envelope(&m.state),
                        layer: None,
                        is_halo: true,
                    }),
            );
        }
        scene.blockages = blockages;
        self.scene_generation = self.scene_generation.wrapping_add(1);
        self.viewport_dirty = true;
    }

    /// Run an editor mutation, mirror it to the scene, and report the outcome in the status bar.
    ///
    /// # Errors
    /// The editor's validation message (state unchanged).
    pub fn edit<T>(
        &mut self,
        f: impl FnOnce(&mut FloorplanEditor) -> Result<T, String>,
    ) -> Result<T, String> {
        let ed = self
            .editor
            .as_mut()
            .ok_or_else(|| "NO_DESIGN: open a design first".to_owned())?;
        match f(ed) {
            Ok(v) => {
                self.sync_editor_to_scene();
                Ok(v)
            }
            Err(e) => {
                self.status_message.clone_from(&e);
                Err(e)
            }
        }
    }

    /// Undo the last floorplan edit.
    pub fn editor_undo(&mut self) -> bool {
        let done = self.editor.as_mut().is_some_and(FloorplanEditor::undo);
        if done {
            self.sync_editor_to_scene();
        }
        done
    }

    /// Redo the last undone floorplan edit.
    pub fn editor_redo(&mut self) -> bool {
        let done = self.editor.as_mut().is_some_and(FloorplanEditor::redo);
        if done {
            self.sync_editor_to_scene();
        }
        done
    }

    /// Commit macro edits to the workspace under `--base-rev <editor base>` and reload HEAD.
    ///
    /// # Errors
    /// No workspace / no edits / validation / `REVISION_CONFLICT`.
    pub fn commit_editor(&mut self) -> Result<String, String> {
        let ws = self
            .workspace
            .clone()
            .ok_or_else(|| "NO_WORKSPACE: commit needs a workspace".to_owned())?;
        let limits = self.limits.clone();
        let ed = self
            .editor
            .as_mut()
            .ok_or_else(|| "NO_DESIGN: open a design first".to_owned())?;
        let base = ed.base_revision.clone();
        let replay = ed.cli_replay_commands(&ws);
        let result = ed.commit_to_workspace(&ws, &base, &limits);
        match result {
            Ok(summary) => {
                for line in replay {
                    self.replay.push(line);
                }
                let msg = format!(
                    "Committed macro floorplan {base} -> {} ({} cells)",
                    summary.revision, summary.cells
                );
                self.status_message.clone_from(&msg);
                self.eco_form.last_result = Some(Ok(msg.clone()));
                self.watch.last_head = Some(summary.revision.clone());
                if let Err(e) = self.request_load(Some(&summary.revision)) {
                    self.status_message = format!("{msg}; reload failed: {e}");
                }
                Ok(msg)
            }
            Err(e) => {
                self.status_message.clone_from(&e);
                self.eco_form.last_result = Some(Err(e.clone()));
                Err(e)
            }
        }
    }

    // ----------------------------------------------------------------------------------------
    // Exports (CPU raster / SVG: byte-identical to `rustroad render`)
    // ----------------------------------------------------------------------------------------

    /// Export the current view as PNG (CPU rasterizer). Returns the `sha256:` digest.
    ///
    /// # Errors
    /// No design or a render / IO error.
    pub fn export_png(&mut self, path: &Path) -> Result<String, String> {
        let s = self.scene.as_ref().ok_or("NO_DESIGN: nothing to export")?;
        let (w, h) = (
            self.viewport_px[0].round().max(1.0) as u32,
            self.viewport_px[1].round().max(1.0) as u32,
        );
        let (rgba, _) =
            rustroad_render::render_cpu_rgba(s, &self.camera, w, h, &self.vis, self.theme)
                .map_err(|e| e.to_string())?;
        let digest = rustroad_render::write_png(path, &rgba, w, h).map_err(|e| e.to_string())?;
        let rev = self.active_rev.clone();
        self.replay
            .push(self.render_command_for(rev.as_deref(), &path.display().to_string()));
        self.status_message = format!("Exported {} ({digest})", path.display());
        Ok(digest)
    }

    /// Export the current view as SVG.
    ///
    /// # Errors
    /// No design or a render / IO error.
    pub fn export_svg(&mut self, path: &Path) -> Result<(), String> {
        let s = self.scene.as_ref().ok_or("NO_DESIGN: nothing to export")?;
        let (w, h) = (
            self.viewport_px[0].round().max(1.0) as u32,
            self.viewport_px[1].round().max(1.0) as u32,
        );
        let svg = rustroad_render::render_svg(s, &self.camera, w, h, &self.vis, self.theme)
            .map_err(|e| e.to_string())?;
        write_text(path, &svg)?;
        let rev = self.active_rev.clone();
        self.replay
            .push(self.render_command_for(rev.as_deref(), &path.display().to_string()));
        self.status_message = format!("Exported {}", path.display());
        Ok(())
    }

    /// Write the editor's `floorplan.json`.
    ///
    /// # Errors
    /// Validation or IO error.
    pub fn export_floorplan(&mut self, path: &Path) -> Result<(), String> {
        let json = self
            .editor
            .as_ref()
            .ok_or("NO_DESIGN: nothing to export")?
            .export_floorplan_json()?;
        write_text(path, &json)?;
        self.replay
            .push(format!("# floorplan.json written: {}", path.display()));
        self.status_message = format!("Exported {}", path.display());
        Ok(())
    }

    /// Write the editor's `pin_constraints.json`.
    ///
    /// # Errors
    /// Validation or IO error.
    pub fn export_pin_constraints(&mut self, path: &Path) -> Result<(), String> {
        let json = self
            .editor
            .as_ref()
            .ok_or("NO_DESIGN: nothing to export")?
            .export_pin_constraints_json()?;
        write_text(path, &json)?;
        self.status_message = format!("Exported {}", path.display());
        Ok(())
    }

    /// Write the editor's `blockages.json`.
    ///
    /// # Errors
    /// IO error.
    pub fn export_blockages(&mut self, path: &Path) -> Result<(), String> {
        let json = self
            .editor
            .as_ref()
            .ok_or("NO_DESIGN: nothing to export")?
            .export_blockages_json()?;
        write_text(path, &json)?;
        self.status_message = format!("Exported {}", path.display());
        Ok(())
    }

    // ----------------------------------------------------------------------------------------
    // Command palette
    // ----------------------------------------------------------------------------------------

    /// Execute a palette / menu / shortcut command. Host-level actions (dialogs) are returned.
    pub fn execute(&mut self, cmd: PaletteCommand) -> Option<AppAction> {
        let result: Result<(), String> = match cmd {
            PaletteCommand::FitView => {
                self.history.push(self.camera);
                self.fit_view();
                Ok(())
            }
            PaletteCommand::ToggleGrid => {
                self.show_grid = !self.show_grid;
                Ok(())
            }
            PaletteCommand::ToggleTheme => {
                self.toggle_theme();
                Ok(())
            }
            PaletteCommand::Tool(t) => {
                self.tool = t;
                self.ruler_anchor = None;
                self.drag = None;
                Ok(())
            }
            PaletteCommand::Undo => {
                self.editor_undo();
                Ok(())
            }
            PaletteCommand::Redo => {
                self.editor_redo();
                Ok(())
            }
            PaletteCommand::Heatmap(k) => {
                self.set_heatmap(k);
                Ok(())
            }
            PaletteCommand::ToggleCts => {
                self.vis.show_cts = !self.vis.show_cts;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::ToggleTimingPaths => {
                self.vis.show_timing_paths = !self.vis.show_timing_paths;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::ToggleFlylines => {
                self.vis.show_flylines = !self.vis.show_flylines;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::TogglePinPlan => {
                self.vis.show_pin_migrations = !self.vis.show_pin_migrations;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::ToggleDiagnostics => {
                self.vis.show_diagnostics = !self.vis.show_diagnostics;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::ToggleDelta => {
                let on = !(self.vis.show_delta_vectors || self.vis.show_delta_changes);
                self.vis.show_delta_vectors = on;
                self.vis.show_delta_changes = on;
                self.touch_vis();
                Ok(())
            }
            PaletteCommand::Reload => self.reload(),
            PaletteCommand::ToggleWatch => {
                self.watch.enabled = !self.watch.enabled;
                if let Some(ws) = &self.workspace {
                    self.watch.last_head = probe_head_lockless(ws);
                }
                Ok(())
            }
            PaletteCommand::ClearRulers => {
                self.rulers.clear();
                self.ruler_anchor = None;
                Ok(())
            }
            PaletteCommand::AddBookmark => {
                self.add_bookmark(None);
                Ok(())
            }
            PaletteCommand::HistoryBack => {
                self.history_back();
                Ok(())
            }
            PaletteCommand::HistoryForward => {
                self.history_forward();
                Ok(())
            }
            PaletteCommand::EmitFocus => self.emit_focus(None).map(|_| ()),
            PaletteCommand::CommitFloorplan => self.commit_editor().map(|_| ()),
            PaletteCommand::ResetLayout => {
                self.reset_dock_requested = true;
                Ok(())
            }
            PaletteCommand::Host(a) => return Some(a),
        };
        if let Err(e) = result {
            self.status_message = e;
        }
        None
    }
}

/// Write `text` to `path`, creating parent directories.
///
/// # Errors
/// IO error text.
pub fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Split extra CLI args (whitespace separated, `'...'` / `"..."` quoting).
#[must_use]
pub fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in text.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
                has = true;
            }
            (None, c) if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_labels_are_canonical() {
        assert_eq!(revision_number("rev12"), Some(12));
        assert_eq!(revision_number("rev012"), None);
        assert_eq!(revision_number("r12"), None);
    }

    #[test]
    fn split_args_honours_quotes() {
        assert_eq!(
            split_args("--lib tt='a b.lib'  --sdc \"x y.sdc\" ''"),
            ["--lib", "tt=a b.lib", "--sdc", "x y.sdc", ""]
        );
    }

    #[test]
    fn substring_and_fuzzy_matchers() {
        assert!(contains_ci("U_MACRO_12", b"macro_1"));
        assert!(!contains_ci("U12", b"u13"));
        assert!(fuzzy_ci("U_MACRO_12", b"um12"));
        assert!(!fuzzy_ci("U_MACRO_12", b"m21x"));
    }

    #[test]
    fn palette_filters_fuzzily() {
        let hits = palette_matches("theme");
        assert!(hits.contains(&PaletteCommand::ToggleTheme));
        assert_eq!(palette_matches("").len(), PaletteCommand::all().len());
    }

    #[test]
    fn view_history_round_trips() {
        let mut h = ViewHistory::default();
        let a = Camera2D::default();
        let b = Camera2D {
            dbu_per_px: 5.0,
            ..a
        };
        h.push(a);
        assert_eq!(h.back(b), Some(a));
        assert_eq!(h.forward(a), Some(b));
    }
}
