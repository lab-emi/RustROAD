// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Interactive P&R desktop workbench for `RustROAD` (`winit 0.30` + `wgpu 30` + `egui 0.37` +
//! `egui_dock 0.22`).
//!
//! * [`state`] — headless [`WorkbenchState`]: scene, camera, revision timeline, `--watch`,
//!   selection, tools, rulers, bookmarks, virtualized browser, command palette, replay log.
//! * [`editor`] — [`FloorplanEditor`]: macro / blockage / pin-slot ECO with 512-step undo,
//!   validation, `floorplan.json` export and `--base-rev` workspace commits.
//! * [`focus`] — `rusteda.focus.v1` cross-probing with `RustLayout`, `RustEDA Studio` and
//!   `RustSchem`.
//! * [`jobs`] — cancellable background `rustroad` passes.
//! * [`theme`], [`menu`], [`panels`] — Signal Forge v2 / Paper & Ink `egui_dock` workbench.
//! * [`runner`] — `winit` / `wgpu` host ([`run_app`]) and headless frame drivers.

#![deny(unsafe_code)]

pub mod editor;
pub mod focus;
pub mod jobs;
pub mod menu;
pub mod panels;
pub mod runner;
pub mod state;
pub mod theme;

pub use editor::{
    FloorplanEditor, PinEdge, PinSlotConstraint, UNDO_LIMIT, ValidationIssue, ValidationReport,
};
pub use focus::{
    FOCUS_ORIGIN_RUSTROAD, FOCUS_SCHEMA_V1, FocusMessage, FocusSession, FocusTarget,
    FocusTargetKind, FocusVerdict, FocusWatcher, emit_focus_for_selection, resolve_focus,
};
pub use jobs::{BackgroundJobs, JobKind, JobSpec, JobStatus};
pub use panels::{
    DockTab, ViewportBridge, all_tabs_visible_dock_state, default_dock_state, dock_with_active_tab,
    draw_workbench_ui,
};
pub use runner::{
    HeadlessFrameSummary, collect_painted_text, drive_all_tabs_headless, drive_headless_frames,
    drive_headless_summary, drive_panels_frame_headless, frame_needs_repaint, run_app,
    summarize_headless_frame,
};
pub use state::{LaunchConfig, WorkbenchState};
pub use theme::apply_theme;
