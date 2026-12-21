// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Bi-directional semantic `rusteda.focus.v1` cross-probing for `RustROAD`.
//!
//! The wire types mirror the shared `rusteda-focus` contract (and `RustLayout`'s
//! `focus.rs`) field-for-field: `{schema, origin, seq, targets[{kind, block, path, uid, net,
//! bit}], hint{space, bbox_units}, layers}`. Outgoing messages never carry extra fields (the
//! `RustEDA Studio` reader uses `deny_unknown_fields`), DRC / LVS kinds are written with the
//! spellings every reader accepts (`drc_marker`, `lvs_mismatch`), and a placement *region*
//! is sent as a target-free `layout:<design>` DBU hint. Incoming messages additionally accept
//! the `drc` / `lvs` aliases, a `region` kind, and legacy coordinate payloads (`bbox_dbu`).
//!
//! Every message carries an `origin` and a Lamport `seq`; [`FocusSession`] drops our own echo
//! and replays of an `(origin, seq)` already applied.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustroad_core::Rect;
use rustroad_render::RoadScene;
use serde::{Deserialize, Serialize};

use crate::state::WorkbenchState;

/// Schema tag of the tool-neutral semantic cross-probe message.
pub const FOCUS_SCHEMA_V1: &str = "rusteda.focus.v1";
/// Legacy coordinate payload schema (normally written without any `schema` field).
pub const LEGACY_FOCUS_SCHEMA: &str = "rustlayout.focus.v1";
/// `origin` of messages written by `RustROAD`.
pub const FOCUS_ORIGIN_RUSTROAD: &str = "rustroad";
/// `hint.space` prefix of layout coordinates (DBU).
pub const LAYOUT_SPACE_PREFIX: &str = "layout:";
/// Upper bound on a focus file read from disk (matches `rusteda-focus`).
pub const MAX_FOCUS_FILE_BYTES: u64 = 1 << 20;
/// Highlight boxes emitted per resolved message.
const MAX_FOCUS_HIGHLIGHTS: usize = 256;
/// Targets accepted per incoming message.
const MAX_FOCUS_TARGETS: usize = 256;

/// Highlight color of resolved instances (crimson, matching `RustSchem` / `RustLayout`).
pub const INSTANCE_HIGHLIGHT_RGBA: [u8; 4] = [0xC6, 0x28, 0x28, 255];
/// Highlight color of resolved nets (teal).
pub const NET_HIGHLIGHT_RGBA: [u8; 4] = [0x00, 0x89, 0x7B, 255];
/// Highlight color of DRC / LVS / diagnostic markers (amber).
pub const MARKER_HIGHLIGHT_RGBA: [u8; 4] = [0xF2, 0xB5, 0x44, 255];
/// Highlight color of timing paths (red).
pub const TIMING_HIGHLIGHT_RGBA: [u8; 4] = [0xF5, 0x4C, 0x4C, 255];
/// Highlight color of bare regions (mint).
pub const REGION_HIGHLIGHT_RGBA: [u8; 4] = [0x4A, 0xDB, 0xC0, 255];

// ---------------------------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------------------------

/// Kind of a semantic cross-probe target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusTargetKind {
    /// A cell / macro instance (`path`).
    Instance,
    /// A net (`net`, optional `bit`).
    Net,
    /// An instance pin (`path` = instance path + pin name) or a top-level IO pin.
    Pin,
    /// A DRC marker (usually with a `layout:` hint).
    #[serde(alias = "drc")]
    DrcMarker,
    /// An LVS mismatch (`path` and/or `net`).
    #[serde(alias = "lvs")]
    LvsMismatch,
    /// A timing path (`path` / `net` of an endpoint, or a path id).
    TimingPath,
    /// A bare DBU region (`RustROAD` extension, accepted on input only; outgoing regions are
    /// encoded as a target-free hint so every reader understands them).
    Region,
}

impl FocusTargetKind {
    /// Wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Net => "net",
            Self::Pin => "pin",
            Self::DrcMarker => "drc_marker",
            Self::LvsMismatch => "lvs_mismatch",
            Self::TimingPath => "timing_path",
            Self::Region => "region",
        }
    }
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// One semantic cross-probe target (never coordinates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusTarget {
    /// Target kind.
    pub kind: FocusTargetKind,
    /// Block (design / top cell) that `path` and `net` are relative to.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub block: String,
    /// Hierarchical instance path inside `block` (`/U12`, `/u_core/U12`; pins: `/U12/A`).
    #[serde(default)]
    pub path: Option<String>,
    /// Persistent instance identity when the producer has stable ids.
    #[serde(default)]
    pub uid: Option<String>,
    /// Net name inside `block`.
    #[serde(default)]
    pub net: Option<String>,
    /// Bus bit index of `net`.
    #[serde(default)]
    pub bit: Option<i64>,
}

impl FocusTarget {
    fn new(kind: FocusTargetKind, block: &str) -> Self {
        Self {
            kind,
            block: block.to_owned(),
            path: None,
            uid: None,
            net: None,
            bit: None,
        }
    }

    /// Instance target `block` + `/name`.
    #[must_use]
    pub fn instance(block: &str, name: &str) -> Self {
        Self {
            path: Some(format!("/{}", name.trim_start_matches('/'))),
            ..Self::new(FocusTargetKind::Instance, block)
        }
    }

    /// Net target `block` + `net`.
    #[must_use]
    pub fn net(block: &str, net: &str) -> Self {
        Self {
            net: Some(net.to_owned()),
            ..Self::new(FocusTargetKind::Net, block)
        }
    }

    /// Pin target `block` + `/instance/pin` (or `/PORT` for a top-level IO pin).
    #[must_use]
    pub fn pin(block: &str, instance: Option<&str>, pin: &str) -> Self {
        let path = match instance {
            Some(inst) => format!("/{}/{pin}", inst.trim_start_matches('/')),
            None => format!("/{pin}"),
        };
        Self {
            path: Some(path),
            ..Self::new(FocusTargetKind::Pin, block)
        }
    }

    /// Generic target of `kind` with an optional `path` and `net`.
    #[must_use]
    pub fn with(kind: FocusTargetKind, block: &str, path: Option<&str>, net: Option<&str>) -> Self {
        Self {
            path: path.map(str::to_owned),
            net: net.map(str::to_owned),
            ..Self::new(kind, block)
        }
    }

    /// Path without its leading `/` (`/u_core/U12` -> `u_core/U12`).
    #[must_use]
    pub fn path_trimmed(&self) -> Option<&str> {
        self.path
            .as_deref()
            .map(|p| p.trim().trim_start_matches('/'))
            .filter(|p| !p.is_empty())
    }

    /// Non-empty path components (`/X1/MN` -> `["X1", "MN"]`).
    #[must_use]
    pub fn path_components(&self) -> Vec<&str> {
        self.path
            .as_deref()
            .unwrap_or_default()
            .split('/')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect()
    }

    /// Trimmed non-empty net name.
    #[must_use]
    pub fn net_name(&self) -> Option<&str> {
        self.net.as_deref().map(str::trim).filter(|n| !n.is_empty())
    }

    /// Human-readable description (`instance /U1`, `net clk[3]`).
    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = self.kind.as_str().to_owned();
        if let Some(path) = self.path.as_deref().filter(|p| !p.trim().is_empty()) {
            let _ = write!(out, " {}", path.trim());
        }
        if let Some(net) = self.net_name() {
            if self.kind == FocusTargetKind::Net {
                let _ = write!(out, " {net}");
            } else {
                let _ = write!(out, " net {net}");
            }
            if let Some(bit) = self.bit {
                let _ = write!(out, "[{bit}]");
            }
        }
        out
    }
}

/// Coordinate hint tagged with its coordinate space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusHint {
    /// `layout:<design>` (DBU) or `schematic:<sheet>` (`mgu`, never interpreted here).
    pub space: String,
    /// `[min_x, min_y, max_x, max_y]` in the integer units of `space`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox_units: Option<[i64; 4]>,
}

impl FocusHint {
    /// Layout-space DBU hint of `rect` for design `design`.
    #[must_use]
    pub fn layout(design: &str, rect: Rect) -> Self {
        Self {
            space: format!("{LAYOUT_SPACE_PREFIX}{design}"),
            bbox_units: Some([rect.lx, rect.ly, rect.ux, rect.uy]),
        }
    }

    /// The DBU rectangle when this is a layout hint for `design` (or a bare `layout:` /
    /// `layout:dbu` hint); schematic hints are never interpreted as DBU.
    #[must_use]
    pub fn layout_rect(&self, design: &str) -> Option<Rect> {
        let cell = self.space.strip_prefix(LAYOUT_SPACE_PREFIX)?.trim();
        if !(cell.is_empty()
            || cell.eq_ignore_ascii_case("dbu")
            || cell.eq_ignore_ascii_case(design.trim()))
        {
            return None;
        }
        let [x0, y0, x1, y1] = self.bbox_units?;
        let rect = Rect {
            lx: x0.min(x1),
            ly: y0.min(y1),
            ux: x0.max(x1),
            uy: y0.max(y1),
        };
        (rect.lx < rect.ux || rect.ly < rect.uy).then_some(rect)
    }
}

/// Tool-neutral semantic cross-probe message (`rusteda.focus.v1`).
///
/// Serialization always writes all six fields (and nothing else), matching the shared
/// `rusteda-focus` reader exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusMessage {
    /// Always [`FOCUS_SCHEMA_V1`].
    pub schema: String,
    /// Producing tool: consumers drop their own echo.
    pub origin: String,
    /// Monotonic sequence number (Lamport clock shared by every tool on the focus bus).
    pub seq: u64,
    /// Semantic targets.
    #[serde(default)]
    pub targets: Vec<FocusTarget>,
    /// Optional coordinate hint in a tagged space.
    #[serde(default)]
    pub hint: Option<FocusHint>,
    /// Layer names to make visible.
    #[serde(default)]
    pub layers: Vec<String>,
}

impl FocusMessage {
    /// Empty message from `origin` with sequence `seq`.
    #[must_use]
    pub fn new(origin: &str, seq: u64) -> Self {
        Self {
            schema: FOCUS_SCHEMA_V1.to_owned(),
            origin: origin.to_owned(),
            seq,
            targets: Vec::new(),
            hint: None,
            layers: Vec::new(),
        }
    }

    /// Comma-separated target descriptions.
    #[must_use]
    pub fn describe_targets(&self) -> String {
        if self.targets.is_empty() {
            return match &self.hint {
                Some(h) => format!("region {}", h.space),
                None => "no targets".to_owned(),
            };
        }
        self.targets
            .iter()
            .map(FocusTarget::describe)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Serialize to compact JSON (one line, no trailing newline).
    ///
    /// # Errors
    /// Returns a message when serialization fails.
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Deserialize)]
struct LegacyPayload {
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    bbox_dbu: Option<[i64; 4]>,
    #[serde(default)]
    layers: Vec<String>,
}

/// Parse focus JSON: `"schema": "rusteda.focus.v1"` is semantic; a missing schema (or
/// `rustlayout.focus.v1`) is a legacy coordinate payload converted to a `layout:dbu` hint.
///
/// # Errors
/// Returns a message on malformed JSON, an unknown schema, or an invalid message.
pub fn parse_focus_payload(text: &str) -> Result<FocusMessage, String> {
    if text.len() as u64 > MAX_FOCUS_FILE_BYTES {
        return Err(format!(
            "focus payload exceeds {MAX_FOCUS_FILE_BYTES} bytes"
        ));
    }
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid focus JSON: {e}"))?;
    let schema = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    match schema.as_deref() {
        Some(FOCUS_SCHEMA_V1) => {
            let msg: FocusMessage = serde_json::from_value(value)
                .map_err(|e| format!("invalid {FOCUS_SCHEMA_V1} message: {e}"))?;
            if msg.targets.len() > MAX_FOCUS_TARGETS {
                return Err(format!(
                    "focus message has {} targets (limit {MAX_FOCUS_TARGETS})",
                    msg.targets.len()
                ));
            }
            Ok(msg)
        }
        None | Some(LEGACY_FOCUS_SCHEMA) => {
            let legacy: LegacyPayload = serde_json::from_value(value)
                .map_err(|e| format!("invalid {LEGACY_FOCUS_SCHEMA} payload: {e}"))?;
            Ok(FocusMessage {
                schema: FOCUS_SCHEMA_V1.to_owned(),
                origin: legacy
                    .origin
                    .unwrap_or_else(|| "legacy:rustlayout".to_owned()),
                seq: legacy.seq.unwrap_or(0),
                targets: Vec::new(),
                hint: legacy.bbox_dbu.map(|b| FocusHint {
                    space: format!("{LAYOUT_SPACE_PREFIX}dbu"),
                    bbox_units: Some(b),
                }),
                layers: legacy.layers,
            })
        }
        Some(other) => Err(format!(
            "unsupported focus schema `{other}` (expected `{FOCUS_SCHEMA_V1}`)"
        )),
    }
}

/// Read and parse a focus file (bounded to [`MAX_FOCUS_FILE_BYTES`]).
///
/// # Errors
/// Returns a message when unreadable, oversized, or invalid.
pub fn read_focus_payload(path: &Path) -> Result<FocusMessage, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if len > MAX_FOCUS_FILE_BYTES {
        return Err(format!(
            "{}: focus file is {len} bytes (limit {MAX_FOCUS_FILE_BYTES})",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_focus_payload(&text)
}

/// Atomically publish a `rusteda.focus.v1` message (sibling temporary file + `rename`),
/// creating parent directories.
///
/// # Errors
/// Returns a message when the file cannot be written.
pub fn write_focus_message(path: &Path, msg: &FocusMessage) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(msg).map_err(|e| e.to_string())?;
    json.push('\n');
    let name = path
        .file_name()
        .ok_or_else(|| format!("focus path `{}` has no file name", path.display()))?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(
        ".{}.{}.{stamp}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let result = std::fs::write(&tmp, json)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Default shared focus bus: `$RUSTEDA_FOCUS` or `<tmp>/rusteda-focus/focus.json`.
#[must_use]
pub fn default_focus_bus_path() -> PathBuf {
    std::env::var_os("RUSTEDA_FOCUS")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || {
                std::env::temp_dir()
                    .join("rusteda-focus")
                    .join("focus.json")
            },
            PathBuf::from,
        )
}

// ---------------------------------------------------------------------------------------------
// Echo / replay suppression
// ---------------------------------------------------------------------------------------------

/// Verdict of [`FocusSession::observe`] on an incoming message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusVerdict {
    /// A new message from another tool: apply it.
    Accept,
    /// Our own message read back from the shared file.
    Echo,
    /// Not newer than the last message already applied from the same origin.
    Stale {
        /// Last `seq` applied from that origin.
        last_seen: u64,
    },
}

/// One tool's endpoint on the shared focus file: stamps outgoing messages with a monotonic
/// Lamport `seq` and suppresses echoes and replays of incoming ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusSession {
    origin: String,
    clock: u64,
    last_seen: BTreeMap<String, u64>,
}

impl Default for FocusSession {
    fn default() -> Self {
        Self::new(FOCUS_ORIGIN_RUSTROAD)
    }
}

impl FocusSession {
    /// Endpoint for tool `origin`.
    #[must_use]
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_owned(),
            clock: 0,
            last_seen: BTreeMap::new(),
        }
    }

    /// This endpoint's `origin`.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Current Lamport clock.
    #[must_use]
    pub const fn clock(&self) -> u64 {
        self.clock
    }

    /// Next outgoing `seq`: one past everything sent or seen, including the shared `bus`
    /// file's current message, so it stays monotonic across tool restarts.
    pub fn next_seq(&mut self, bus: Option<&Path>) -> u64 {
        if let Some(current) = bus.and_then(|p| read_focus_payload(p).ok()) {
            self.clock = self.clock.max(current.seq);
        }
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    /// Set `msg.origin` / `msg.seq` for publication on `bus`.
    pub fn stamp(&mut self, msg: &mut FocusMessage, bus: Option<&Path>) {
        msg.schema = FOCUS_SCHEMA_V1.to_owned();
        msg.origin.clone_from(&self.origin);
        msg.seq = self.next_seq(bus);
    }

    /// Classify an incoming message, recording it when accepted.
    pub fn observe(&mut self, msg: &FocusMessage) -> FocusVerdict {
        self.clock = self.clock.max(msg.seq);
        let origin = msg.origin.trim().to_ascii_lowercase();
        if origin == self.origin.to_ascii_lowercase() {
            return FocusVerdict::Echo;
        }
        if let Some(&last_seen) = self.last_seen.get(&origin)
            && msg.seq <= last_seen
        {
            return FocusVerdict::Stale { last_seen };
        }
        self.last_seen.insert(origin, msg.seq);
        FocusVerdict::Accept
    }
}

/// Polls a `--watch-focus` file by `(mtime, len)` without any lock and yields each changed,
/// parseable message once.
#[derive(Debug, Clone)]
pub struct FocusWatcher {
    path: PathBuf,
    last_stamp: Option<(SystemTime, u64)>,
    last_error: Option<String>,
}

impl FocusWatcher {
    /// Watch `path` (which may not exist yet).
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_stamp: None,
            last_error: None,
        }
    }

    /// Watched file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Last parse / read error, if the latest change was unreadable.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Cheap change probe (metadata only, never reads the file).
    #[must_use]
    pub fn changed(&self) -> bool {
        file_stamp(&self.path).is_some_and(|s| Some(s) != self.last_stamp)
    }

    /// Return the new message when the file changed since the last poll.
    pub fn poll(&mut self) -> Option<FocusMessage> {
        let stamp = file_stamp(&self.path)?;
        if Some(stamp) == self.last_stamp {
            return None;
        }
        self.last_stamp = Some(stamp);
        match read_focus_payload(&self.path) {
            Ok(msg) => {
                self.last_error = None;
                Some(msg)
            }
            Err(e) => {
                self.last_error = Some(e);
                None
            }
        }
    }

    /// Mark the current file contents as seen (e.g. right after we wrote it ourselves).
    pub fn mark_seen(&mut self) {
        self.last_stamp = file_stamp(&self.path);
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

// ---------------------------------------------------------------------------------------------
// Resolution against a RoadScene
// ---------------------------------------------------------------------------------------------

/// How the targets of one message resolved in the open `RustROAD` scene.
#[derive(Debug, Clone, Default)]
pub struct FocusResolution {
    /// Union of every resolved box (exact DBU) — the camera zoom target.
    pub bbox: Option<Rect>,
    /// Highlight boxes in exact DBU with their RGBA color.
    pub highlights: Vec<(Rect, [u8; 4])>,
    /// Cell to select.
    pub selected_cell: Option<u32>,
    /// Net to select.
    pub selected_net: Option<u32>,
    /// Timing path (index into `scene.overlays.timing_paths`) to select.
    pub selected_timing_path: Option<usize>,
    /// Diagnostic (index into `scene.overlays.diagnostics`) to select.
    pub selected_diagnostic: Option<usize>,
    /// Resolved targets (`instance /U1 -> U1`).
    pub found: Vec<String>,
    /// Targets absent from the open scene.
    pub missing: Vec<String>,
}

impl FocusResolution {
    /// Whether at least one target (or the region hint) resolved.
    #[must_use]
    pub fn is_resolved(&self) -> bool {
        !self.found.is_empty()
    }

    fn add(&mut self, rect: Rect, color: [u8; 4]) {
        self.bbox = Some(match self.bbox {
            Some(b) => union(b, rect),
            None => rect,
        });
        if self.highlights.len() < MAX_FOCUS_HIGHLIGHTS {
            self.highlights.push((rect, color));
        }
    }
}

/// Union of two rectangles.
#[must_use]
pub fn union(a: Rect, b: Rect) -> Rect {
    Rect {
        lx: a.lx.min(b.lx),
        ly: a.ly.min(b.ly),
        ux: a.ux.max(b.ux),
        uy: a.uy.max(b.uy),
    }
}

fn point_rect(p: [i64; 2], half: i64) -> Rect {
    Rect {
        lx: p[0] - half,
        ly: p[1] - half,
        ux: p[0] + half,
        uy: p[1] + half,
    }
}

fn net_spellings(name: &str, bit: Option<i64>) -> Vec<String> {
    match bit {
        Some(b) => vec![
            format!("{name}[{b}]"),
            format!("{name}<{b}>"),
            format!("{name}_{b}"),
            name.to_owned(),
        ],
        None => vec![name.to_owned()],
    }
}

fn find_cell(scene: &RoadScene, target: &FocusTarget) -> Option<u32> {
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(p) = target.path_trimmed() {
        candidates.push(p);
        if let Some(leaf) = target.path_components().last() {
            candidates.push(leaf);
        }
    }
    if let Some(uid) = target
        .uid
        .as_deref()
        .map(|u| u.trim().trim_start_matches('/'))
    {
        candidates.push(uid);
    }
    for c in candidates {
        if let Some(&idx) = scene.cell_index_by_name.get(c) {
            return Some(idx);
        }
        // Flattened hierarchical names are often escaped with `.` or `_` instead of `/`.
        if c.contains('/') {
            for sep in ['.', '_'] {
                let alt = c.replace('/', &sep.to_string());
                if let Some(&idx) = scene.cell_index_by_name.get(alt.as_str()) {
                    return Some(idx);
                }
            }
        }
    }
    None
}

fn find_net(scene: &RoadScene, name: &str, bit: Option<i64>) -> Option<u32> {
    net_spellings(name, bit)
        .iter()
        .find_map(|s| scene.net_index_by_name.get(s.as_str()).copied())
}

/// DBU bounding box of net `id`: the stored glyph bbox, else the union of its wires, else
/// the IO pin carrying the same name.
#[must_use]
pub fn net_bbox(scene: &RoadScene, id: u32) -> Option<Rect> {
    let net = scene.nets.get(id as usize)?;
    if let Some(b) = net.bbox {
        return Some(b);
    }
    let mut bbox: Option<Rect> = None;
    for w in scene.wires.iter().filter(|w| w.net == id) {
        bbox = Some(bbox.map_or(w.rect, |b| union(b, w.rect)));
    }
    bbox.or_else(|| {
        scene
            .io_pins
            .iter()
            .find(|p| p.name == net.name)
            .map(|p| p.rect)
    })
}

/// DBU bounding box of timing path `idx` (union of its points, padded by one site height).
#[must_use]
pub fn timing_path_bbox(scene: &RoadScene, idx: usize) -> Option<Rect> {
    let path = scene.overlays.timing_paths.get(idx)?;
    let pad = scene.site_height.max(1);
    path.points
        .iter()
        .map(|p| point_rect(p.pos_dbu, pad))
        .reduce(union)
}

fn find_timing_path(scene: &RoadScene, target: &FocusTarget) -> Option<usize> {
    let keys: Vec<&str> = target
        .path_trimmed()
        .into_iter()
        .chain(target.path_components().last().copied())
        .chain(target.net_name())
        .chain(target.uid.as_deref())
        .collect();
    scene.overlays.timing_paths.iter().position(|p| {
        keys.iter().any(|k| {
            p.id == *k
                || p.endpoint == *k
                || p.startpoint == *k
                || p.endpoint.trim_start_matches('/') == *k
                || p.points
                    .last()
                    .is_some_and(|pt| pt.inst_name == *k || pt.net_name.as_deref() == Some(*k))
        })
    })
}

fn find_diagnostic(scene: &RoadScene, target: &FocusTarget) -> Option<usize> {
    let path = target.path_trimmed();
    let uid = target.uid.as_deref();
    let net = target.net_name();
    scene.overlays.diagnostics.iter().position(|d| {
        path.is_some_and(|p| d.id == p || d.instance.as_deref() == Some(p))
            || uid.is_some_and(|u| d.id == u)
            || net.is_some_and(|n| d.net.as_deref() == Some(n))
    })
}

/// Resolve every target (and the layout hint) of `msg` against `scene`.
#[must_use]
pub fn resolve_focus(scene: &RoadScene, msg: &FocusMessage) -> FocusResolution {
    let mut res = FocusResolution::default();
    for target in msg.targets.iter().take(MAX_FOCUS_TARGETS) {
        let desc = target.describe();
        let before = res.found.len();
        match target.kind {
            FocusTargetKind::Instance => {
                if let Some(idx) = find_cell(scene, target) {
                    let cell = &scene.cells[idx as usize];
                    res.add(cell.rect, INSTANCE_HIGHLIGHT_RGBA);
                    res.selected_cell.get_or_insert(idx);
                    res.found.push(format!("{desc} -> {}", cell.name));
                }
            }
            FocusTargetKind::Net => {
                if let Some(name) = target.net_name()
                    && let Some(id) = find_net(scene, name, target.bit)
                {
                    if let Some(b) = net_bbox(scene, id) {
                        res.add(b, NET_HIGHLIGHT_RGBA);
                    }
                    res.selected_net.get_or_insert(id);
                    res.found
                        .push(format!("{desc} -> {}", scene.nets[id as usize].name));
                } else if let Some(name) = target.net_name()
                    && let Some(pin) = scene.io_pins.iter().find(|p| p.name == name)
                {
                    res.add(pin.rect, NET_HIGHLIGHT_RGBA);
                    res.found.push(format!("{desc} -> port {}", pin.name));
                }
            }
            FocusTargetKind::Pin => {
                let comps = target.path_components();
                let io = comps
                    .last()
                    .and_then(|leaf| scene.io_pins.iter().find(|p| p.name == *leaf))
                    .filter(|_| comps.len() == 1)
                    .or_else(|| {
                        target
                            .net_name()
                            .and_then(|n| scene.io_pins.iter().find(|p| p.name == n))
                    });
                if let Some(pin) = io {
                    res.add(pin.rect, NET_HIGHLIGHT_RGBA);
                    res.found.push(format!("{desc} -> port {}", pin.name));
                } else if comps.len() >= 2 {
                    let inst = comps[..comps.len() - 1].join("/");
                    let probe = FocusTarget::instance(&target.block, &inst);
                    if let Some(idx) = find_cell(scene, &probe) {
                        let cell = &scene.cells[idx as usize];
                        res.add(cell.rect, INSTANCE_HIGHLIGHT_RGBA);
                        res.selected_cell.get_or_insert(idx);
                        res.found.push(format!(
                            "{desc} -> {}/{}",
                            cell.name,
                            comps[comps.len() - 1]
                        ));
                    }
                }
            }
            FocusTargetKind::DrcMarker => {
                if let Some(i) = find_diagnostic(scene, target) {
                    let d = &scene.overlays.diagnostics[i];
                    res.add(d.rect, MARKER_HIGHLIGHT_RGBA);
                    res.selected_diagnostic.get_or_insert(i);
                    res.found.push(format!("{desc} -> {}", d.id));
                } else if let Some(r) = msg
                    .hint
                    .as_ref()
                    .and_then(|h| h.layout_rect(&scene.design_name))
                {
                    res.add(r, MARKER_HIGHLIGHT_RGBA);
                    res.found.push(format!("{desc} -> hint"));
                }
            }
            FocusTargetKind::LvsMismatch => {
                if let Some(idx) = find_cell(scene, target) {
                    let cell = &scene.cells[idx as usize];
                    res.add(cell.rect, MARKER_HIGHLIGHT_RGBA);
                    res.selected_cell.get_or_insert(idx);
                    res.found.push(format!("{desc} -> {}", cell.name));
                }
                if let Some(name) = target.net_name()
                    && let Some(id) = find_net(scene, name, target.bit)
                {
                    if let Some(b) = net_bbox(scene, id) {
                        res.add(b, MARKER_HIGHLIGHT_RGBA);
                    }
                    res.selected_net.get_or_insert(id);
                    if res.found.len() == before {
                        res.found
                            .push(format!("{desc} -> {}", scene.nets[id as usize].name));
                    }
                }
            }
            FocusTargetKind::TimingPath => {
                if let Some(i) = find_timing_path(scene, target) {
                    if let Some(b) = timing_path_bbox(scene, i) {
                        res.add(b, TIMING_HIGHLIGHT_RGBA);
                    }
                    let pad = (scene.site_height / 2).max(1);
                    for pt in &scene.overlays.timing_paths[i].points {
                        if res.highlights.len() >= MAX_FOCUS_HIGHLIGHTS {
                            break;
                        }
                        res.highlights
                            .push((point_rect(pt.pos_dbu, pad), TIMING_HIGHLIGHT_RGBA));
                    }
                    res.selected_timing_path.get_or_insert(i);
                    res.found
                        .push(format!("{desc} -> {}", scene.overlays.timing_paths[i].id));
                } else if let Some(idx) = find_cell(scene, target) {
                    let cell = &scene.cells[idx as usize];
                    res.add(cell.rect, TIMING_HIGHLIGHT_RGBA);
                    res.selected_cell.get_or_insert(idx);
                    res.found.push(format!("{desc} -> endpoint {}", cell.name));
                }
            }
            FocusTargetKind::Region => {
                if let Some(r) = msg
                    .hint
                    .as_ref()
                    .and_then(|h| h.layout_rect(&scene.design_name))
                {
                    res.add(r, REGION_HIGHLIGHT_RGBA);
                    res.found.push(format!("{desc} -> hint"));
                }
            }
        }
        if res.found.len() == before {
            res.missing.push(desc);
        }
    }
    // A target-free message (or one whose targets all missed) still zooms to its DBU hint.
    if res.found.is_empty()
        && let Some(r) = msg
            .hint
            .as_ref()
            .and_then(|h| h.layout_rect(&scene.design_name))
    {
        res.add(r, REGION_HIGHLIGHT_RGBA);
        res.found
            .push(format!("region [{}, {}, {}, {}]", r.lx, r.ly, r.ux, r.uy));
    }
    res
}

/// Build the outgoing message for the workbench's current selection (cell, net, IO pin,
/// diagnostic, timing path or region), with a `layout:<design>` DBU hint. `None` when nothing
/// is selected.
#[must_use]
pub fn emit_focus_for_selection(
    scene: &RoadScene,
    state: &WorkbenchState,
    seq: u64,
) -> Option<FocusMessage> {
    let block = scene.design_name.as_str();
    let sel = &state.selection;
    let mut msg = FocusMessage::new(FOCUS_ORIGIN_RUSTROAD, seq);
    let mut bbox: Option<Rect> = None;
    let mut grow = |r: Rect| bbox = Some(bbox.map_or(r, |b| union(b, r)));
    if let Some(idx) = sel.cell
        && let Some(cell) = scene.cells.get(idx as usize)
    {
        msg.targets.push(FocusTarget::instance(block, &cell.name));
        grow(cell.rect);
    }
    if let Some(id) = sel.net
        && let Some(net) = scene.nets.get(id as usize)
    {
        msg.targets.push(FocusTarget::net(block, &net.name));
        if let Some(b) = net_bbox(scene, id) {
            grow(b);
        }
    }
    if let Some(i) = sel.io_pin
        && let Some(pin) = scene.io_pins.get(i)
    {
        msg.targets.push(FocusTarget::pin(block, None, &pin.name));
        grow(pin.rect);
    }
    if let Some(i) = sel.diagnostic
        && let Some(d) = scene.overlays.diagnostics.get(i)
    {
        msg.targets.push(FocusTarget {
            uid: Some(d.id.clone()),
            ..FocusTarget::with(
                FocusTargetKind::DrcMarker,
                block,
                d.instance.as_deref().map(|i| format!("/{i}")).as_deref(),
                d.net.as_deref(),
            )
        });
        grow(d.rect);
    }
    if let Some(i) = sel.timing_path
        && let Some(p) = scene.overlays.timing_paths.get(i)
    {
        let endpoint_inst = p.points.last().map(|pt| pt.inst_name.as_str());
        msg.targets.push(FocusTarget {
            uid: Some(p.id.clone()),
            ..FocusTarget::with(
                FocusTargetKind::TimingPath,
                block,
                Some(&format!(
                    "/{}",
                    endpoint_inst.unwrap_or(p.endpoint.as_str())
                )),
                p.points.last().and_then(|pt| pt.net_name.as_deref()),
            )
        });
        if let Some(b) = timing_path_bbox(scene, i) {
            grow(b);
        }
    }
    if let Some(r) = sel.region {
        grow(r);
    }
    let bbox = bbox?;
    msg.hint = Some(FocusHint::layout(block, bbox));
    Some(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_use_reader_compatible_spellings() {
        let t = FocusTarget::with(FocusTargetKind::DrcMarker, "top", None, None);
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"drc_marker\""), "{json}");
        let parsed: FocusTarget = serde_json::from_str(
            r#"{"kind":"drc","block":"top","path":null,"uid":null,"net":null,"bit":null}"#,
        )
        .unwrap();
        assert_eq!(parsed.kind, FocusTargetKind::DrcMarker);
        let parsed: FocusTarget = serde_json::from_str(r#"{"kind":"lvs","block":null}"#).unwrap();
        assert_eq!(parsed.kind, FocusTargetKind::LvsMismatch);
        assert!(parsed.block.is_empty());
    }

    #[test]
    fn message_serializes_exactly_the_shared_fields() {
        let mut msg = FocusMessage::new(FOCUS_ORIGIN_RUSTROAD, 7);
        msg.targets.push(FocusTarget::instance("top", "U1"));
        msg.hint = Some(FocusHint::layout(
            "top",
            Rect {
                lx: 0,
                ly: 0,
                ux: 10,
                uy: 10,
            },
        ));
        let v: serde_json::Value = serde_json::from_str(&msg.to_json().unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["hint", "layers", "origin", "schema", "seq", "targets"]
        );
        let t = v["targets"][0].as_object().unwrap();
        let mut tkeys: Vec<&str> = t.keys().map(String::as_str).collect();
        tkeys.sort_unstable();
        assert_eq!(tkeys, ["bit", "block", "kind", "net", "path", "uid"]);
    }

    #[test]
    fn legacy_payload_becomes_layout_hint() {
        let msg = parse_focus_payload(r#"{"bbox_dbu":[1,2,30,40]}"#).unwrap();
        assert!(msg.targets.is_empty());
        let rect = msg.hint.unwrap().layout_rect("anything").unwrap();
        assert_eq!((rect.lx, rect.uy), (1, 40));
        assert!(parse_focus_payload(r#"{"schema":"other.v9"}"#).is_err());
    }

    #[test]
    fn session_suppresses_echo_and_replays() {
        let mut s = FocusSession::new(FOCUS_ORIGIN_RUSTROAD);
        let own = FocusMessage::new("RustROAD", 3);
        assert_eq!(s.observe(&own), FocusVerdict::Echo);
        let other = FocusMessage::new("rustlayout", 4);
        assert_eq!(s.observe(&other), FocusVerdict::Accept);
        assert_eq!(s.observe(&other), FocusVerdict::Stale { last_seen: 4 });
        assert!(s.next_seq(None) > 4);
    }
}
