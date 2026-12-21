// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Owned physical-design scene IR, camera math, themes, visibility mask, and scene loaders.

#![deny(unsafe_code)]

use crate::overlays::AnalysisOverlays;
use rustroad_core::{Limits, Orientation, Rect};
use rustroad_workspace::{Metadata, ReadOptions, Snapshot, Stage};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("WORKSPACE_ERROR: {0}")]
    Workspace(#[from] rustroad_workspace::Error),
    #[error("IO_ERROR: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON_ERROR: {0}")]
    Json(#[from] serde_json::Error),
    #[error("INVALID_RENDER_INPUT: {0}")]
    Invalid(String),
    #[error("GPU_UNAVAILABLE: {0}")]
    GpuUnavailable(String),
    #[error("RENDER_BUDGET: {0}")]
    Budget(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RenderTheme {
    #[default]
    SignalForgeDark,
    PaperLight,
}

impl RenderTheme {
    pub fn palette(self) -> ThemePalette {
        match self {
            Self::SignalForgeDark => ThemePalette {
                bg: [11, 18, 27, 255],
                die_fill: [18, 29, 42, 255],
                die_border: [158, 177, 192, 255],
                core_border: [74, 219, 192, 220],
                row_stripe_a: [22, 34, 48, 140],
                row_stripe_b: [16, 26, 38, 140],
                cell_logic: [56, 130, 196, 215],
                cell_seq: [98, 178, 240, 235],
                cell_clock: [240, 138, 75, 245],
                cell_eco: [74, 219, 192, 245],
                cell_tap: [108, 118, 138, 170],
                cell_filler: [48, 62, 78, 95],
                cell_macro: [198, 128, 74, 230],
                cell_virtual_macro: [240, 138, 75, 110],
                cell_io_buf: [176, 132, 236, 230],
                cell_tie: [120, 152, 136, 180],
                halo_fill: [240, 138, 75, 55],
                blockage_fill: [220, 72, 72, 65],
                io_digital: [74, 219, 192, 255],
                io_analog: [240, 138, 75, 255],
                cts_root: [255, 214, 102, 255],
                timing_worst: [245, 76, 76, 255],
                timing_ok: [74, 219, 192, 255],
                flyline_digital: [132, 194, 255, 165],
                flyline_analog: [240, 138, 75, 220],
                text: [245, 242, 234, 255],
                grid: [39, 60, 79, 120],
            },
            Self::PaperLight => ThemePalette {
                bg: [250, 248, 242, 255],
                die_fill: [255, 255, 255, 255],
                die_border: [31, 41, 55, 255],
                core_border: [15, 118, 110, 220],
                row_stripe_a: [241, 245, 249, 200],
                row_stripe_b: [248, 250, 252, 200],
                cell_logic: [59, 130, 246, 200],
                cell_seq: [29, 78, 216, 225],
                cell_clock: [217, 119, 6, 240],
                cell_eco: [13, 148, 136, 235],
                cell_tap: [148, 163, 184, 160],
                cell_filler: [203, 213, 225, 110],
                cell_macro: [180, 83, 9, 220],
                cell_virtual_macro: [217, 119, 6, 85],
                cell_io_buf: [124, 58, 237, 220],
                cell_tie: [71, 85, 105, 180],
                halo_fill: [217, 119, 6, 45],
                blockage_fill: [185, 28, 28, 55],
                io_digital: [15, 118, 110, 255],
                io_analog: [194, 65, 12, 255],
                cts_root: [180, 83, 9, 255],
                timing_worst: [185, 28, 28, 255],
                timing_ok: [15, 118, 110, 255],
                flyline_digital: [37, 99, 235, 165],
                flyline_analog: [194, 65, 12, 220],
                text: [17, 24, 39, 255],
                grid: [203, 213, 225, 150],
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub bg: [u8; 4],
    pub die_fill: [u8; 4],
    pub die_border: [u8; 4],
    pub core_border: [u8; 4],
    pub row_stripe_a: [u8; 4],
    pub row_stripe_b: [u8; 4],
    pub cell_logic: [u8; 4],
    pub cell_seq: [u8; 4],
    pub cell_clock: [u8; 4],
    pub cell_eco: [u8; 4],
    pub cell_tap: [u8; 4],
    pub cell_filler: [u8; 4],
    pub cell_macro: [u8; 4],
    pub cell_virtual_macro: [u8; 4],
    pub cell_io_buf: [u8; 4],
    pub cell_tie: [u8; 4],
    pub halo_fill: [u8; 4],
    pub blockage_fill: [u8; 4],
    pub io_digital: [u8; 4],
    pub io_analog: [u8; 4],
    pub cts_root: [u8; 4],
    pub timing_worst: [u8; 4],
    pub timing_ok: [u8; 4],
    pub flyline_digital: [u8; 4],
    pub flyline_analog: [u8; 4],
    pub text: [u8; 4],
    pub grid: [u8; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellRole {
    Logic = 0,
    Sequential = 1,
    ClockBuffer = 2,
    ResizerEco = 3,
    Tap = 4,
    Filler = 5,
    Macro = 6,
    VirtualMacro = 7,
    IoBuffer = 8,
    Tie = 9,
}

impl CellRole {
    pub const COUNT: usize = 10;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Logic,
        Self::Sequential,
        Self::ClockBuffer,
        Self::ResizerEco,
        Self::Tap,
        Self::Filler,
        Self::Macro,
        Self::VirtualMacro,
        Self::IoBuffer,
        Self::Tie,
    ];

    pub const fn as_usize(self) -> usize {
        self as usize
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Logic => "Logic",
            Self::Sequential => "Sequential (FF)",
            Self::ClockBuffer => "CTS Buffer",
            Self::ResizerEco => "Resizer ECO",
            Self::Tap => "Well-Tap / Endcap",
            Self::Filler => "Filler",
            Self::Macro => "Hard Macro",
            Self::VirtualMacro => "Virtual Analog Macro",
            Self::IoBuffer => "IO / Port Buffer",
            Self::Tie => "Tie Cell",
        }
    }

    pub fn color(self, palette: &ThemePalette) -> [u8; 4] {
        match self {
            Self::Logic => palette.cell_logic,
            Self::Sequential => palette.cell_seq,
            Self::ClockBuffer => palette.cell_clock,
            Self::ResizerEco => palette.cell_eco,
            Self::Tap => palette.cell_tap,
            Self::Filler => palette.cell_filler,
            Self::Macro => palette.cell_macro,
            Self::VirtualMacro => palette.cell_virtual_macro,
            Self::IoBuffer => palette.cell_io_buf,
            Self::Tie => palette.cell_tie,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CellGlyph {
    pub index: u32,
    pub name: String,
    pub master: String,
    pub role: CellRole,
    pub rect: Rect,
    pub orientation: Orientation,
    pub fixed: bool,
    pub halo: i64,
    pub pin_count: u16,
    pub is_virtual_abstract: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetClassKind {
    Digital,
    Clock,
    Analog,
    Power,
    Ground,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetGlyph {
    pub id: u32,
    pub name: String,
    pub class_kind: NetClassKind,
    pub pin_count: u32,
    pub hpwl_dbu: i64,
    pub is_clock: bool,
    pub is_analog: bool,
    pub routed: bool,
    pub bbox: Option<Rect>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct WireGlyph {
    pub net: u32,
    pub layer: u16,
    pub rect: Rect,
    pub is_clock: bool,
    pub is_analog: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ViaGlyph {
    pub net: u32,
    pub layer: u16,
    pub rect: Rect,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PdnGlyph {
    pub net: String,
    pub domain_idx: u16,
    pub layer: u16,
    pub rect: Rect,
    pub is_via: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinDirection {
    Input,
    Output,
    Inout,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IoPinGlyph {
    pub name: String,
    pub layer: u16,
    pub rect: Rect,
    pub direction: PinDirection,
    pub is_analog: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockageRect {
    pub label: String,
    pub rect: Rect,
    pub layer: Option<String>,
    pub is_halo: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerMeta {
    pub index: u16,
    pub name: String,
    pub color_rgba: [u8; 4],
    pub wire_count: usize,
    pub via_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PdnDomainMeta {
    pub index: u16,
    pub name: String,
    pub color_rgba: [u8; 4],
    pub seg_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    #[default]
    Init,
    Floorplan,
    MacroPlace,
    Place,
    ClockTree,
    Resize,
    Route,
    Antenna,
    Pdn,
}

impl StageKind {
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Init => "INIT",
            Self::Floorplan => "FP",
            Self::MacroPlace => "MP",
            Self::Place => "PL",
            Self::ClockTree => "CTS",
            Self::Resize => "RSZ",
            Self::Route => "RT",
            Self::Antenna => "ANT",
            Self::Pdn => "PDN",
        }
    }
}

pub fn infer_stage(meta: &Metadata) -> StageKind {
    if let Some(p) = &meta.physical {
        if let Some(r) = &p.routing {
            if r.scope == rustroad_workspace::routing::RouteScope::All {
                return StageKind::Route;
            }
            return StageKind::ClockTree;
        }
        if p.clock_tree.is_some() {
            return StageKind::ClockTree;
        }
        if meta.stage == Stage::Placed {
            return StageKind::Place;
        }
        if meta.design.cells.iter().any(|c| c.fixed.is_some()) {
            return StageKind::MacroPlace;
        }
        return StageKind::Floorplan;
    }
    if meta.stage == Stage::Placed {
        StageKind::Place
    } else {
        StageKind::Init
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QorSnapshot {
    pub revision: String,
    pub stage: StageKind,
    pub cells: usize,
    pub macros: usize,
    pub fillers: usize,
    pub taps: usize,
    pub clock_buffers: usize,
    pub nets: usize,
    pub routed_nets: usize,
    pub routing_segments: usize,
    pub total_hpwl_dbu: i64,
    pub wire_length_dbu: u64,
    pub utilization_pct: f64,
    pub wns_ns: Option<f64>,
    pub tns_ns: Option<f64>,
    pub max_ir_mv: Option<f64>,
    pub antenna_violations: usize,
    pub drc_markers: usize,
}

#[derive(Clone, Debug)]
pub struct RoadScene {
    pub design_name: String,
    pub revision: String,
    pub parent_revision: String,
    pub stage: StageKind,
    pub dbu_per_micron: u32,
    pub die_area: Rect,
    pub core_area: Rect,
    pub site_width: i64,
    pub site_height: i64,
    pub rows: Vec<Rect>,
    pub cells: Vec<CellGlyph>,
    pub nets: Vec<NetGlyph>,
    pub wires: Vec<WireGlyph>,
    pub vias: Vec<ViaGlyph>,
    pub pdn: Vec<PdnGlyph>,
    pub io_pins: Vec<IoPinGlyph>,
    pub blockages: Vec<BlockageRect>,
    pub layers: Vec<LayerMeta>,
    pub pdn_domains: Vec<PdnDomainMeta>,
    pub qor: QorSnapshot,
    pub overlays: AnalysisOverlays,
    pub cell_index_by_name: HashMap<String, u32>,
    pub net_index_by_name: HashMap<String, u32>,
}

impl RoadScene {
    pub fn rebuild_indices(&mut self) {
        self.cell_index_by_name.clear();
        self.cell_index_by_name.reserve(self.cells.len());
        for (i, c) in self.cells.iter().enumerate() {
            self.cell_index_by_name.insert(c.name.clone(), i as u32);
        }
        self.net_index_by_name.clear();
        self.net_index_by_name.reserve(self.nets.len());
        for (i, n) in self.nets.iter().enumerate() {
            self.net_index_by_name.insert(n.name.clone(), i as u32);
        }
    }

    pub fn find_cell_by_name(&self, name: &str) -> Option<&CellGlyph> {
        self.cell_index_by_name
            .get(name)
            .and_then(|&idx| self.cells.get(idx as usize))
    }

    pub fn find_net_by_name(&self, name: &str) -> Option<&NetGlyph> {
        self.net_index_by_name
            .get(name)
            .and_then(|&idx| self.nets.get(idx as usize))
    }

    pub fn pick_cell_at_dbu(&self, x: i64, y: i64) -> Option<u32> {
        // Prefer macros and non-filler active cells over fillers.
        let mut fallback = None;
        for (idx, c) in self.cells.iter().enumerate() {
            if x >= c.rect.lx && x <= c.rect.ux && y >= c.rect.ly && y <= c.rect.uy {
                if matches!(c.role, CellRole::Filler | CellRole::Tap) {
                    fallback = Some(idx as u32);
                } else {
                    return Some(idx as u32);
                }
            }
        }
        fallback
    }

    pub fn scene_bounds(&self) -> Rect {
        self.die_area
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Camera2D {
    pub center_x_dbu: f64,
    pub center_y_dbu: f64,
    pub dbu_per_px: f64,
}

impl Default for Camera2D {
    fn default() -> Self {
        Self {
            center_x_dbu: 0.0,
            center_y_dbu: 0.0,
            dbu_per_px: 100.0,
        }
    }
}

impl Camera2D {
    pub fn fit_rect(rect: Rect, width_px: f32, height_px: f32, margin_frac: f64) -> Self {
        let w = (rect.ux - rect.lx).max(1) as f64;
        let h = (rect.uy - rect.ly).max(1) as f64;
        let pad = 1.0 + margin_frac.clamp(0.0, 0.5) * 2.0;
        let sx = (w * pad) / (width_px.max(1.0) as f64);
        let sy = (h * pad) / (height_px.max(1.0) as f64);
        Self {
            center_x_dbu: (rect.lx as f64 + rect.ux as f64) * 0.5,
            center_y_dbu: (rect.ly as f64 + rect.uy as f64) * 0.5,
            dbu_per_px: sx.max(sy).max(1e-3),
        }
    }

    pub fn world_to_screen(
        &self,
        x_dbu: f64,
        y_dbu: f64,
        width_px: f32,
        height_px: f32,
    ) -> [f32; 2] {
        let sx = (x_dbu - self.center_x_dbu) / self.dbu_per_px + (width_px as f64) * 0.5;
        let sy = (height_px as f64) * 0.5 - (y_dbu - self.center_y_dbu) / self.dbu_per_px;
        [sx as f32, sy as f32]
    }

    pub fn screen_to_world(&self, sx: f32, sy: f32, width_px: f32, height_px: f32) -> [f64; 2] {
        let x = self.center_x_dbu + (sx as f64 - (width_px as f64) * 0.5) * self.dbu_per_px;
        let y = self.center_y_dbu + ((height_px as f64) * 0.5 - sy as f64) * self.dbu_per_px;
        [x, y]
    }

    pub fn visible_rect(&self, width_px: f32, height_px: f32) -> Rect {
        let half_w = (width_px as f64) * 0.5 * self.dbu_per_px;
        let half_h = (height_px as f64) * 0.5 * self.dbu_per_px;
        Rect {
            lx: (self.center_x_dbu - half_w).floor() as i64,
            ly: (self.center_y_dbu - half_h).floor() as i64,
            ux: (self.center_x_dbu + half_w).ceil() as i64,
            uy: (self.center_y_dbu + half_h).ceil() as i64,
        }
    }

    pub fn pan_px(&mut self, dx_px: f32, dy_px: f32) {
        self.center_x_dbu -= (dx_px as f64) * self.dbu_per_px;
        self.center_y_dbu += (dy_px as f64) * self.dbu_per_px;
    }

    pub fn zoom_at_px(
        &mut self,
        factor: f64,
        cursor_x: f32,
        cursor_y: f32,
        width_px: f32,
        height_px: f32,
    ) {
        let before = self.screen_to_world(cursor_x, cursor_y, width_px, height_px);
        let next = (self.dbu_per_px / factor.clamp(0.1, 10.0)).clamp(0.05, 1e9);
        self.dbu_per_px = next;
        let after = self.screen_to_world(cursor_x, cursor_y, width_px, height_px);
        self.center_x_dbu += before[0] - after[0];
        self.center_y_dbu += before[1] - after[1];
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisibilityMask {
    pub die_core: bool,
    pub rows: bool,
    pub macros: bool,
    pub virtual_macros: bool,
    pub halos: bool,
    pub blockages: bool,
    pub io_pins: bool,
    pub pdn: bool,
    pub wires: bool,
    pub vias: bool,
    pub cell_roles: [bool; CellRole::COUNT],
    pub layer_visible: Vec<bool>,
    pub pdn_domain_visible: Vec<bool>,
    pub active_heatmap: crate::overlays::HeatmapKind,
    pub heatmap_opacity: f32,
    pub show_cts: bool,
    pub show_timing_paths: bool,
    pub selected_timing_path: Option<usize>,
    pub show_flylines: bool,
    pub show_pin_migrations: bool,
    pub show_diagnostics: bool,
    pub show_delta_vectors: bool,
    pub show_delta_changes: bool,
    pub highlight_rects: Vec<(Rect, [u8; 4])>,
    pub selected_cell: Option<u32>,
    pub selected_net: Option<u32>,
}

impl Default for VisibilityMask {
    fn default() -> Self {
        let mut cell_roles = [true; CellRole::COUNT];
        cell_roles[CellRole::Filler.as_usize()] = false;
        Self {
            die_core: true,
            rows: true,
            macros: true,
            virtual_macros: true,
            halos: true,
            blockages: true,
            io_pins: true,
            pdn: true,
            wires: true,
            vias: true,
            cell_roles,
            layer_visible: Vec::new(),
            pdn_domain_visible: Vec::new(),
            active_heatmap: crate::overlays::HeatmapKind::None,
            heatmap_opacity: 0.55,
            show_cts: false,
            show_timing_paths: false,
            selected_timing_path: None,
            show_flylines: false,
            show_pin_migrations: false,
            show_diagnostics: true,
            show_delta_vectors: false,
            show_delta_changes: false,
            highlight_rects: Vec::new(),
            selected_cell: None,
            selected_net: None,
        }
    }
}

impl VisibilityMask {
    pub fn sync_to_scene(&mut self, scene: &RoadScene) {
        if self.layer_visible.len() != scene.layers.len() {
            self.layer_visible = vec![true; scene.layers.len()];
        }
        if self.pdn_domain_visible.len() != scene.pdn_domains.len() {
            self.pdn_domain_visible = vec![true; scene.pdn_domains.len()];
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RenderStats {
    pub backend: String,
    pub width: u32,
    pub height: u32,
    pub draw_cells: usize,
    pub draw_wires: usize,
    pub draw_vias: usize,
    pub draw_pdn: usize,
    pub draw_heatmap_tiles: usize,
    pub elapsed_ms: f64,
}

mod def;
mod snapshot;
mod synthetic;

pub use def::load_scene_from_def_lef;
pub use snapshot::extract_scene_from_snapshot;
pub use synthetic::build_synthetic_stress_scene;

/// All data returned here is owned. In particular no read lock escapes this function.
pub fn load_scene_from_workspace(
    ws: &Path,
    rev: Option<&str>,
    limits: &Limits,
) -> Result<RoadScene, RenderError> {
    let snapshot = match rev {
        Some(r) => rustroad_workspace::read_revision_with(ws, r, limits, ReadOptions::default())?,
        None => rustroad_workspace::read_with(ws, limits, ReadOptions::default())?,
    };
    extract_scene_from_snapshot(&snapshot)
}

pub(crate) fn read_input(path: &Path, max: u64) -> Result<String, RenderError> {
    use std::io::Read;
    let bad = |e: std::io::Error| RenderError::Invalid(format!("{}: {e}", path.display()));
    let md = path.metadata().map_err(bad)?;
    if !md.is_file() || md.len() == 0 {
        return Err(RenderError::Invalid(format!(
            "Expected non-empty file: {}",
            path.display()
        )));
    }
    if md.len() > max {
        return Err(RenderError::Budget(format!(
            "{} exceeds {max} bytes",
            path.display()
        )));
    }
    let mut s = String::new();
    std::fs::File::open(path)
        .map_err(bad)?
        .take(max + 1)
        .read_to_string(&mut s)
        .map_err(bad)?;
    if s.len() as u64 > max {
        return Err(RenderError::Budget("input grew while reading".into()));
    }
    Ok(s)
}

pub(crate) fn center(r: Rect) -> [i64; 2] {
    [r.lx.midpoint(r.ux), r.ly.midpoint(r.uy)]
}
pub(crate) fn area(r: Rect) -> u128 {
    u128::from(r.ux.abs_diff(r.lx)) * u128::from(r.uy.abs_diff(r.ly))
}
pub(crate) fn union(a: Rect, b: Rect) -> Rect {
    Rect {
        lx: a.lx.min(b.lx),
        ly: a.ly.min(b.ly),
        ux: a.ux.max(b.ux),
        uy: a.uy.max(b.uy),
    }
}
fn point([x, y]: [i64; 2]) -> Rect {
    Rect {
        lx: x,
        ly: y,
        ux: x,
        uy: y,
    }
}
fn segment(a: [i64; 2], b: [i64; 2], width: i64) -> Rect {
    let r = union(point(a), point(b));
    let lo = width.max(1) / 2;
    let hi = width.max(1) - lo;
    Rect {
        lx: r.lx.saturating_sub(lo),
        ly: r.ly.saturating_sub(lo),
        ux: r.ux.saturating_add(hi),
        uy: r.uy.saturating_add(hi),
    }
}

impl CellRole {
    pub(crate) fn is_macro(self) -> bool {
        matches!(self, Self::Macro | Self::VirtualMacro)
    }
}

// Explicit workspace roles take priority over heuristics for ordinary library cells.
fn classify(
    name: &str,
    master: &str,
    class: &str,
    analog: bool,
    large: bool,
    known: Option<CellRole>,
) -> CellRole {
    use CellRole::*;
    let n = name.to_ascii_lowercase();
    let m = master.to_ascii_lowercase();
    let class = class.to_ascii_lowercase();
    if analog
        || [&n, &m, &class].iter().any(|s| {
            ["virtual", "abstract", "analog"]
                .iter()
                .any(|p| s.contains(p))
        })
    {
        VirtualMacro
    } else if large || class.contains("block") {
        Macro
    } else if let Some(role) = known {
        role
    } else if class.contains("welltap") || class.contains("endcap") || m.contains("welltap") {
        Tap
    } else if class.contains("spacer") || class.contains("fill") || m.contains("fill") {
        Filler
    } else if ["tieh", "tiel", "tie_hi", "tie_lo", "conb"]
        .iter()
        .any(|k| m.contains(k))
    {
        Tie
    } else if m.contains("clkbuf") || n.starts_with("cts_") {
        ClockBuffer
    } else if ["eco_", "rsz_", "hold_", "drv_", "buf_"]
        .iter()
        .any(|k| n.starts_with(k))
    {
        ResizerEco
    } else if ["df", "ff", "reg", "latch"].iter().any(|k| m.contains(k)) {
        Sequential
    } else {
        Logic
    }
}

fn net_class(name: &str, usage: &str) -> NetClassKind {
    use NetClassKind::*;
    let name = name.to_ascii_lowercase();
    match usage.to_ascii_uppercase().as_str() {
        "POWER" => Power,
        "GROUND" => Ground,
        "ANALOG" => Analog,
        "CLOCK" => Clock,
        _ if ["vdd", "avdd", "dvdd", "vcc", "vpwr"]
            .iter()
            .any(|k| name.starts_with(k)) =>
        {
            Power
        }
        _ if ["vss", "avss", "dvss", "gnd", "vgnd"]
            .iter()
            .any(|k| name.starts_with(k)) =>
        {
            Ground
        }
        _ if name.contains("clk") || name.contains("clock") || name.starts_with("cts_") => Clock,
        _ => Digital,
    }
}

impl NetGlyph {
    fn new(id: u32, name: String, class_kind: NetClassKind) -> Self {
        Self {
            id,
            name,
            class_kind,
            pin_count: 0,
            hpwl_dbu: 0,
            is_clock: class_kind == NetClassKind::Clock,
            is_analog: class_kind == NetClassKind::Analog,
            routed: false,
            bbox: None,
        }
    }
    fn pin(&mut self, at: Option<[i64; 2]>) {
        self.pin_count += 1;
        if let Some(at) = at {
            let p = point(at);
            self.bbox = Some(self.bbox.map_or(p, |r| union(r, p)));
        }
    }
}

const METALS: [[u8; 4]; 8] = [
    [86, 167, 245, 152],
    [255, 144, 82, 150],
    [69, 222, 184, 158],
    [195, 147, 251, 165],
    [246, 207, 96, 175],
    [92, 217, 243, 184],
    [236, 113, 160, 184],
    [163, 219, 104, 185],
];

impl RoadScene {
    fn empty(design_name: String, die_area: Rect, dbu_per_micron: u32) -> Self {
        Self {
            design_name,
            revision: String::new(),
            parent_revision: String::new(),
            stage: StageKind::Init,
            dbu_per_micron,
            die_area,
            core_area: die_area,
            site_width: 1,
            site_height: 1,
            rows: vec![],
            cells: vec![],
            nets: vec![],
            wires: vec![],
            vias: vec![],
            pdn: vec![],
            io_pins: vec![],
            blockages: vec![],
            layers: vec![],
            pdn_domains: vec![],
            qor: QorSnapshot::default(),
            overlays: AnalysisOverlays::default(),
            cell_index_by_name: HashMap::new(),
            net_index_by_name: HashMap::new(),
        }
    }
    fn layer(&mut self, name: &str) -> Result<u16, RenderError> {
        if let Some(m) = self.layers.iter().find(|m| m.name == name) {
            return Ok(m.index);
        }
        let i = self.layers.len();
        if i >= 1024 {
            return Err(RenderError::Budget("layer count exceeds 1024".into()));
        }
        self.layers.push(LayerMeta {
            index: i as u16,
            name: name.into(),
            color_rgba: METALS[i % METALS.len()],
            wire_count: 0,
            via_count: 0,
        });
        Ok(i as u16)
    }
    fn power(
        &mut self,
        net: &str,
        layer: u16,
        rect: Rect,
        is_via: bool,
    ) -> Result<(), RenderError> {
        let idx = if let Some(d) = self.pdn_domains.iter().position(|d| d.name == net) {
            d
        } else {
            let i = self.pdn_domains.len();
            if i >= 1024 {
                return Err(RenderError::Budget("PDN domain count exceeds 1024".into()));
            }
            let color_rgba = match net.to_ascii_uppercase().as_str() {
                "VDD" | "VPWR" => [240, 88, 96, 190],
                "VSS" | "GND" | "VGND" => [88, 159, 236, 190],
                "VDD_CORE" => [255, 160, 66, 182],
                "VDD_AON" => [196, 120, 244, 185],
                "AVDD" => [242, 202, 79, 190],
                "DVDD" => [40, 198, 167, 180],
                _ => METALS[i % METALS.len()],
            };
            self.pdn_domains.push(PdnDomainMeta {
                index: i as u16,
                name: net.into(),
                color_rgba,
                seg_count: 0,
            });
            i
        };
        self.pdn_domains[idx].seg_count += 1;
        self.pdn.push(PdnGlyph {
            net: net.into(),
            domain_idx: idx as u16,
            layer,
            rect,
            is_via,
        });
        Ok(())
    }
    fn wire(&mut self, net: u32, layer: u16, a: [i64; 2], b: [i64; 2], width: i64) {
        self.qor.wire_length_dbu = self
            .qor
            .wire_length_dbu
            .saturating_add(a[0].abs_diff(b[0]))
            .saturating_add(a[1].abs_diff(b[1]));
        self.metal(net, layer, segment(a, b, width));
    }
    fn metal(&mut self, net: u32, layer: u16, rect: Rect) {
        let n = self.nets.get_mut(net as usize);
        let (is_clock, is_analog) = n.map_or((false, false), |n| {
            n.routed = true;
            (n.is_clock, n.is_analog)
        });
        self.wires.push(WireGlyph {
            net,
            layer,
            rect,
            is_clock,
            is_analog,
        });
        self.layers[layer as usize].wire_count += 1;
    }
    fn via(&mut self, net: u32, layer: u16, rect: Rect) {
        if let Some(n) = self.nets.get_mut(net as usize) {
            n.routed = true;
        }
        self.vias.push(ViaGlyph { net, layer, rect });
        self.layers[layer as usize].via_count += 1;
    }
    fn finish(&mut self, incidence: &[(u32, u32)]) {
        self.rebuild_indices();
        let q = &mut self.qor;
        q.revision.clone_from(&self.revision);
        q.stage = self.stage;
        q.cells = self.cells.len();
        q.nets = self.nets.len();
        q.routing_segments = self.wires.len();
        let mut occupied = 0u128;
        for c in &self.cells {
            if c.role != CellRole::Filler {
                occupied = occupied.saturating_add(area(c.rect));
            }
            match c.role {
                CellRole::Macro | CellRole::VirtualMacro => q.macros += 1,
                CellRole::Filler => q.fillers += 1,
                CellRole::Tap => q.taps += 1,
                CellRole::ClockBuffer => q.clock_buffers += 1,
                _ => {}
            }
        }
        q.utilization_pct = 100.0 * occupied as f64 / area(self.core_area).max(1) as f64;
        for n in &mut self.nets {
            if let Some(r) = n.bbox {
                n.hpwl_dbu =
                    r.ux.saturating_sub(r.lx)
                        .saturating_add(r.uy.saturating_sub(r.ly));
            }
            q.total_hpwl_dbu = q.total_hpwl_dbu.saturating_add(n.hpwl_dbu);
            q.routed_nets += usize::from(n.routed);
        }
        if !incidence.is_empty() {
            self.overlays.flylines = crate::overlays::bundles(self, incidence);
        }
        crate::overlays::recompute_builtin_overlays(self);
    }
}
