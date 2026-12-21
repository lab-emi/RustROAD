// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! GUI-agnostic physical-design scene extractor, 7-mode P&R overlay analyzer,
//! Rayon CPU rasterizer, vector SVG exporter, and `wgpu` GPU renderer for `RustROAD`.
//!
//! Public API types and entrypoints in this crate form the frozen boundary shared between
//! `rustroad-render`, `rustroad-app`, and `rustroad-cli`.

#![deny(unsafe_code)]

pub mod cpu_raster;
mod draw;
#[cfg(feature = "gpu")]
pub mod gpu;
pub mod overlays;
pub mod scene;
pub mod svg;

pub use cpu_raster::{compute_rgba_iou, encode_png_bytes, render_cpu_rgba, write_png};
#[cfg(feature = "gpu")]
pub use gpu::{BenchReport, GpuSceneRenderer};
pub use overlays::{
    AnalysisOverlays, CtsEdge, CtsOverlay, DeltaChangeKind, DiagnosticMarker, DiagnosticSeverity,
    DisplacementVec, FlylineBundle, HeatmapGrid, HeatmapKind, HeatmapTile, PinMigrationArrow,
    RevisionDelta, TimingPathOverlay, TimingPathPoint, attach_antenna_report_json,
    attach_ir_overlay_json, attach_pin_plan_json, attach_timing_report_json,
    compute_revision_delta, recompute_builtin_overlays,
};
pub use scene::{
    BlockageRect, Camera2D, CellGlyph, CellRole, IoPinGlyph, LayerMeta, NetClassKind, NetGlyph,
    PdnDomainMeta, PdnGlyph, PinDirection, QorSnapshot, RenderError, RenderStats, RenderTheme,
    RoadScene, StageKind, ThemePalette, ViaGlyph, VisibilityMask, WireGlyph,
    build_synthetic_stress_scene, extract_scene_from_snapshot, infer_stage,
    load_scene_from_def_lef, load_scene_from_workspace,
};
pub use svg::render_svg;
