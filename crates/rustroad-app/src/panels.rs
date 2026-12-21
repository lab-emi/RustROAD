// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `egui_dock` workbench: stage ribbon, canvas, layers & heatmaps, virtualized browser,
//! inspector, timing & CTS, diagnostics, QoR trend, floorplan / ECO, console, and the command
//! palette.

#![deny(unsafe_code)]

use egui::{
    Align2, Color32, FontId, Frame, Painter, Pos2, Rect as ERect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, TextureId, Ui, Vec2, WidgetText,
};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use rustroad_core::{Orientation, Rect};
use rustroad_render::{Camera2D, CellRole, DiagnosticSeverity, HeatmapKind, RoadScene};

use crate::editor::{IssueSeverity, PinEdge, PinSlotConstraint};
use crate::jobs::JobKind;
use crate::menu::{cmd_prefix, draw_menu_bar, handle_global_shortcuts};
use crate::state::{
    ActiveTool, AppAction, BrowserCategory, CanvasDrag, KpiTone, PaletteCommand, StageTimeline,
    WorkbenchState, palette_matches,
};
use crate::theme::{UiColors, dock_style, rgba, ui_colors};

/// Shapes drawn by the vector (non-GPU) canvas preview per frame.
const MAX_PREVIEW_SHAPES: usize = 40_000;
/// Rows per Top-N timing table.
const TOP_N_PATHS: usize = 50;

/// Dockable workbench tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DockTab {
    /// Central canvas.
    Canvas,
    /// Layer / heatmap / overlay visibility.
    LayersAndHeatmaps,
    /// Virtualized object browser.
    Browser,
    /// Selection inspector.
    Inspector,
    /// Top-N timing paths and CTS histogram.
    TimingAndCts,
    /// Antenna / IR / EM / pin-access diagnostics.
    Diagnostics,
    /// Cross-revision QoR trend.
    QorTrend,
    /// Floorplan / macro / pin-plan ECO editor and background jobs.
    FloorplanEco,
    /// CLI replay + job log.
    Console,
}

impl DockTab {
    /// Every tab.
    pub const ALL: [Self; 9] = [
        Self::Canvas,
        Self::LayersAndHeatmaps,
        Self::Browser,
        Self::Inspector,
        Self::TimingAndCts,
        Self::Diagnostics,
        Self::QorTrend,
        Self::FloorplanEco,
        Self::Console,
    ];

    /// Tab title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Canvas => "Canvas",
            Self::LayersAndHeatmaps => "Layers & Heatmaps",
            Self::Browser => "Browser",
            Self::Inspector => "Inspector",
            Self::TimingAndCts => "Timing & CTS",
            Self::Diagnostics => "Diagnostics",
            Self::QorTrend => "QoR Trend",
            Self::FloorplanEco => "Floorplan / ECO",
            Self::Console => "Console",
        }
    }
}

/// Default layout: layers + browser left, inspector / timing / diagnostics right, QoR /
/// floorplan / console below the canvas.
#[must_use]
pub fn default_dock_state() -> DockState<DockTab> {
    let mut dock = DockState::new(vec![DockTab::Canvas]);
    let s = dock.main_surface_mut();
    let [center, _left] = s.split_left(
        NodeIndex::root(),
        0.19,
        vec![DockTab::LayersAndHeatmaps, DockTab::Browser],
    );
    let [center, _right] = s.split_right(
        center,
        0.77,
        vec![
            DockTab::Inspector,
            DockTab::TimingAndCts,
            DockTab::Diagnostics,
        ],
    );
    let [_center, _bottom] = s.split_below(
        center,
        0.70,
        vec![DockTab::QorTrend, DockTab::FloorplanEco, DockTab::Console],
    );
    dock
}

/// Layout with every tab in its own leaf (headless all-tab verification).
#[must_use]
pub fn all_tabs_visible_dock_state() -> DockState<DockTab> {
    let mut dock = DockState::new(vec![DockTab::Canvas]);
    let s = dock.main_surface_mut();
    let [center, left] = s.split_left(NodeIndex::root(), 0.22, vec![DockTab::LayersAndHeatmaps]);
    let [_layers, _browser] = s.split_below(left, 0.5, vec![DockTab::Browser]);
    let [center, right] = s.split_right(center, 0.72, vec![DockTab::Inspector]);
    let [right, _timing] = s.split_below(right, 0.34, vec![DockTab::TimingAndCts]);
    let [_timing2, _diag] = s.split_below(right, 0.5, vec![DockTab::Diagnostics]);
    let [_center, bottom] = s.split_below(center, 0.62, vec![DockTab::QorTrend]);
    let [bottom, _eco] = s.split_right(bottom, 0.34, vec![DockTab::FloorplanEco]);
    let [_qor, _console] = s.split_right(bottom, 0.5, vec![DockTab::Console]);
    dock
}

/// The default layout with `tab` brought to the front of its leaf.
#[must_use]
pub fn dock_with_active_tab(tab: DockTab) -> DockState<DockTab> {
    let mut dock = default_dock_state();
    if let Some(path) = dock.find_tab(&tab) {
        let _ = dock.set_active_tab(path);
    }
    dock
}

/// Per-frame exchange between `panels` and the `runner` (GPU texture, desired canvas size,
/// queued host actions).
#[derive(Debug, Default)]
pub struct ViewportBridge {
    /// `egui` texture of the offscreen GPU canvas (`None`: vector preview fallback).
    pub canvas_tex_id: Option<TextureId>,
    /// Physical size of that texture.
    pub canvas_tex_size: [u32; 2],
    /// Camera the texture was rendered with.
    pub canvas_camera: Option<Camera2D>,
    /// Physical canvas size requested this frame.
    pub desired_canvas_px: [u32; 2],
    /// Canvas rectangle (points) this frame.
    pub canvas_rect: Option<ERect>,
    /// Pixels per point this frame.
    pub pixels_per_point: f32,
    /// Theme changed this frame (runner re-applies the `egui` style).
    pub theme_changed: bool,
    /// Last hovered canvas pixel (physical) — pinch-zoom anchor.
    pub last_canvas_cursor_px: Option<[f32; 2]>,
    /// The camera was fitted to the first real canvas size.
    pub auto_fitted: bool,
    /// Queued host actions.
    pub pending_actions: Vec<AppAction>,
}

impl ViewportBridge {
    /// Queue a host action.
    pub fn push_action(&mut self, action: AppAction) {
        self.pending_actions.push(action);
    }

    /// Drain queued host actions.
    pub fn take_actions(&mut self) -> Vec<AppAction> {
        std::mem::take(&mut self.pending_actions)
    }
}

/// Render the complete workbench inside `egui`'s root `Ui` (`egui 0.37` `run_ui`).
pub fn draw_workbench_ui(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    if state.reset_dock_requested {
        *dock = default_dock_state();
        state.reset_dock_requested = false;
    }
    let theme_before = state.theme;
    handle_global_shortcuts(ui, state, bridge);
    let c = ui_colors(state.theme);
    egui::Panel::top("rustroad-menubar")
        .exact_size(24.0)
        .show(ui, |ui| draw_menu_bar(ui, state, dock, bridge));
    egui::Panel::top("rustroad-ribbon")
        .exact_size(56.0)
        .show(ui, |ui| draw_stage_ribbon(ui, state));
    egui::Panel::bottom("rustroad-status")
        .exact_size(22.0)
        .show(ui, |ui| draw_status_bar(ui, state));
    let style = dock_style(ui.style(), state.theme);
    egui::CentralPanel::default()
        .frame(Frame::NONE.fill(c.canvas))
        .show(ui, |ui| {
            let mut viewer = WorkbenchTabViewer { state, bridge };
            DockArea::new(dock)
                .style(style)
                .show_close_buttons(true)
                .show_inside(ui, &mut viewer);
        });
    draw_command_palette(ui.ctx(), state, bridge);
    if state.theme != theme_before || state.theme_dirty {
        bridge.theme_changed = true;
    }
}

struct WorkbenchTabViewer<'a> {
    state: &'a mut WorkbenchState,
    bridge: &'a mut ViewportBridge,
}

impl TabViewer for WorkbenchTabViewer<'_> {
    type Tab = DockTab;

    fn id(&mut self, tab: &mut Self::Tab) -> egui::Id {
        egui::Id::unique(("rustroad-dock-tab", *tab))
    }

    fn title(&mut self, tab: &mut Self::Tab) -> WidgetText {
        tab.title().into()
    }

    fn is_closeable(&self, tab: &Self::Tab) -> bool {
        *tab != DockTab::Canvas
    }

    fn scroll_bars(&self, tab: &Self::Tab) -> [bool; 2] {
        match tab {
            DockTab::Canvas | DockTab::Browser | DockTab::Diagnostics | DockTab::Console => {
                [false, false]
            }
            _ => [false, true],
        }
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Self::Tab) {
        match tab {
            DockTab::Canvas => draw_canvas_tab(ui, self.state, self.bridge),
            DockTab::LayersAndHeatmaps => draw_layers_tab(ui, self.state),
            DockTab::Browser => draw_browser_tab(ui, self.state),
            DockTab::Inspector => draw_inspector_tab(ui, self.state),
            DockTab::TimingAndCts => draw_timing_tab(ui, self.state),
            DockTab::Diagnostics => draw_diagnostics_tab(ui, self.state),
            DockTab::QorTrend => draw_qor_tab(ui, self.state),
            DockTab::FloorplanEco => draw_eco_tab(ui, self.state, self.bridge),
            DockTab::Console => draw_console_tab(ui, self.state),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn um_per_dbu(scene: &RoadScene) -> f64 {
    1.0 / f64::from(scene.dbu_per_micron.max(1))
}

fn tone_color(c: &UiColors, tone: KpiTone) -> Color32 {
    match tone {
        KpiTone::Neutral => c.text,
        KpiTone::Good => c.accent2,
        KpiTone::Warn => c.warn,
        KpiTone::Bad => c.error,
    }
}

fn heat_color(t: f32, alpha: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let stops: [[f32; 3]; 4] = [
        [0x2B as f32, 0x4C as f32, 0x7E as f32],
        [0x4A as f32, 0xDB as f32, 0xC0 as f32],
        [0xF2 as f32, 0xB5 as f32, 0x44 as f32],
        [0xF5 as f32, 0x4C as f32, 0x4C as f32],
    ];
    let x = t * 3.0;
    let i = (x.floor() as usize).min(2);
    let f = x - i as f32;
    let mix = |k: usize| (stops[i][k] + (stops[i + 1][k] - stops[i][k]) * f).round() as u8;
    Color32::from_rgba_unmultiplied(
        mix(0),
        mix(1),
        mix(2),
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    )
}

fn to_pos(state: &WorkbenchState, canvas: ERect, ppp: f32, x: f64, y: f64) -> Pos2 {
    let [sx, sy] = state.world_to_screen(x, y);
    canvas.min + Vec2::new(sx / ppp, sy / ppp)
}

fn to_screen_rect(state: &WorkbenchState, canvas: ERect, ppp: f32, r: Rect) -> ERect {
    let a = to_pos(state, canvas, ppp, r.lx as f64, r.ly as f64);
    let b = to_pos(state, canvas, ppp, r.ux as f64, r.uy as f64);
    ERect::from_two_pos(a, b)
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.lx <= b.ux && b.lx <= a.ux && a.ly <= b.uy && b.ly <= a.uy
}

fn canvas_px(canvas: ERect, ppp: f32, p: Pos2) -> [f32; 2] {
    [(p.x - canvas.min.x) * ppp, (p.y - canvas.min.y) * ppp]
}

fn small(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text.into()).size(11.0).color(color)
}

// ---------------------------------------------------------------------------------------------
// Stage ribbon & status bar
// ---------------------------------------------------------------------------------------------

fn draw_stage_ribbon(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let mut switch_to: Option<String> = None;
    let mut diff_to: Option<Option<String>> = None;
    let mut toggle_watch = false;
    let mut toggle_theme = false;
    let revisions: Vec<(String, &'static str)> = state
        .timeline
        .entries
        .iter()
        .map(|e| (e.revision.clone(), e.stage.short_label()))
        .collect();
    let active_stage = state.scene.as_ref().map(|s| s.stage);
    ui.horizontal(|ui| {
        for (i, kind) in StageTimeline::RIBBON.iter().enumerate() {
            if i > 0 {
                ui.label(small("→", c.muted));
            }
            let entry = state.timeline.latest_of_stage(*kind);
            let active = active_stage == Some(*kind);
            let color = if active {
                c.accent
            } else if entry.is_some() {
                c.accent2
            } else {
                c.muted
            };
            let text = RichText::new(kind.short_label())
                .strong()
                .size(11.5)
                .color(color);
            let resp = ui
                .add_enabled(entry.is_some(), egui::Button::selectable(active, text))
                .on_hover_text(entry.map_or_else(
                    || format!("{}: no revision yet", kind.short_label()),
                    |e| format!("{} — latest {}", kind.short_label(), e.revision),
                ));
            if resp.clicked()
                && let Some(e) = entry
            {
                switch_to = Some(e.revision.clone());
            }
        }
        ui.separator();
        let active = state.active_rev.clone().unwrap_or_else(|| "—".into());
        egui::ComboBox::from_id_salt("rustroad-rev")
            .selected_text(RichText::new(format!("rev: {active}")).monospace())
            .width(112.0)
            .show_ui(ui, |ui| {
                for (rev, stage) in revisions.iter().rev() {
                    if ui
                        .selectable_label(*rev == active, format!("{rev}  {stage}"))
                        .clicked()
                    {
                        switch_to = Some(rev.clone());
                    }
                }
            });
        let diff_label = state.diff_rev.clone().unwrap_or_else(|| "none".into());
        egui::ComboBox::from_id_salt("rustroad-diff-rev")
            .selected_text(RichText::new(format!("diff: {diff_label}")).monospace())
            .width(112.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(state.diff_rev.is_none(), "none")
                    .clicked()
                {
                    diff_to = Some(None);
                }
                for (rev, stage) in revisions.iter().rev() {
                    if ui
                        .selectable_label(
                            state.diff_rev.as_deref() == Some(rev),
                            format!("{rev}  {stage}"),
                        )
                        .clicked()
                    {
                        diff_to = Some(Some(rev.clone()));
                    }
                }
            });
        let (dot, col) = if state.watch.enabled {
            ("● watch", c.accent2)
        } else {
            ("○ watch", c.muted)
        };
        if ui
            .add_enabled(
                state.workspace.is_some(),
                egui::Button::new(small(dot, col)).frame(false),
            )
            .on_hover_text(format!(
                "--watch: follow workspace HEAD ({} reloads, HEAD {})",
                state.watch.reloads,
                state.timeline.head.as_deref().unwrap_or("?")
            ))
            .clicked()
        {
            toggle_watch = true;
        }
        if state.is_loading || state.jobs.is_running() {
            ui.spinner();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let label = match state.theme {
                rustroad_render::RenderTheme::SignalForgeDark => "☾ Signal Forge",
                rustroad_render::RenderTheme::PaperLight => "☀ Paper & Ink",
            };
            if ui
                .button(small(label, c.text))
                .on_hover_text("Toggle theme (T)")
                .clicked()
            {
                toggle_theme = true;
            }
        });
    });
    ui.horizontal(|ui| {
        for k in state.kpis() {
            let text = RichText::new(format!(" {} {} ", k.label, k.value))
                .monospace()
                .size(11.0)
                .color(tone_color(&c, k.tone))
                .background_color(c.surface);
            ui.label(text);
        }
        if let Some(d) = &state.delta {
            ui.label(
                RichText::new(format!(
                    " Δ {}→{}: {} moved · max {:.2} um · +{} −{} ",
                    d.rev_a,
                    d.rev_b,
                    d.displacements.len(),
                    d.max_displacement_dbu as f64 * state.scene.as_ref().map_or(0.001, um_per_dbu),
                    d.added_count,
                    d.removed_count
                ))
                .monospace()
                .size(11.0)
                .color(c.accent)
                .background_color(c.surface),
            );
        }
        if state
            .editor
            .as_ref()
            .is_some_and(crate::editor::FloorplanEditor::is_dirty)
        {
            ui.label(
                RichText::new(" ECO pending ")
                    .size(11.0)
                    .strong()
                    .color(c.warn)
                    .background_color(c.surface),
            );
        }
    });
    if let Some(rev) = switch_to
        && let Err(e) = state.switch_revision(&rev)
    {
        state.status_message = e;
    }
    if let Some(d) = diff_to
        && let Err(e) = state.set_diff_rev(d)
    {
        state.status_message = e;
    }
    if toggle_watch {
        state.execute(PaletteCommand::ToggleWatch);
    }
    if toggle_theme {
        state.toggle_theme();
    }
}

fn draw_status_bar(ui: &mut Ui, state: &WorkbenchState) {
    let c = ui_colors(state.theme);
    ui.horizontal_centered(|ui| {
        ui.label(small(&state.status_message, c.muted));
        if !state.warnings.is_empty() {
            ui.separator();
            ui.label(small(
                format!("⚠ {} warning(s)", state.warnings.len()),
                c.warn,
            ))
            .on_hover_text(state.warnings.join("\n"));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let (Some(h), Some(s)) = (&state.hover, &state.scene) {
                let u = um_per_dbu(s);
                ui.label(
                    small(
                        format!(
                            "({:.3}, {:.3}) um [{}, {}]",
                            h.world[0] * u,
                            h.world[1] * u,
                            h.world[0].round() as i64,
                            h.world[1].round() as i64
                        ),
                        c.text,
                    )
                    .monospace(),
                );
                ui.separator();
                let nm_px = state.camera.dbu_per_px * u * 1000.0;
                ui.label(small(format!("{nm_px:.1} nm/px"), c.accent2).monospace());
                ui.separator();
            }
            ui.label(small(state.tool.label(), c.accent));
            ui.separator();
            ui.label(small(state.jobs.status().label(), c.muted));
        });
    });
}

// ---------------------------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------------------------

fn draw_vector_preview(painter: &Painter, canvas: ERect, ppp: f32, state: &WorkbenchState) {
    let Some(s) = &state.scene else {
        return;
    };
    let pal = state.theme.palette();
    let vis = &state.vis;
    let view = state
        .camera
        .visible_rect(state.viewport_px[0], state.viewport_px[1]);
    let r = |d: Rect| to_screen_rect(state, canvas, ppp, d);
    let dbu_px = state.camera.dbu_per_px.max(1e-9);
    if vis.die_core {
        painter.rect_filled(r(s.die_area), 0.0, rgba(pal.die_fill));
        painter.rect_stroke(
            r(s.die_area),
            0.0,
            Stroke::new(1.0, rgba(pal.die_border)),
            StrokeKind::Inside,
        );
        painter.rect_stroke(
            r(s.core_area),
            0.0,
            Stroke::new(1.0, rgba(pal.core_border)),
            StrokeKind::Inside,
        );
    }
    if vis.rows && s.rows.len() <= 4000 && s.site_height as f64 / dbu_px > 2.0 {
        for (i, row) in s.rows.iter().enumerate() {
            if overlaps(view, *row) {
                let col = if i % 2 == 0 {
                    pal.row_stripe_a
                } else {
                    pal.row_stripe_b
                };
                painter.rect_filled(r(*row), 0.0, rgba(col));
            }
        }
    }
    let mut budget = MAX_PREVIEW_SHAPES;
    if let Some(grid) = s.overlays.heatmap(vis.active_heatmap) {
        for t in &grid.tiles {
            if budget == 0 {
                break;
            }
            if overlaps(view, t.rect) {
                painter.rect_filled(
                    r(t.rect),
                    0.0,
                    heat_color(t.normalized, vis.heatmap_opacity),
                );
                budget -= 1;
            }
        }
    }
    for c in &s.cells {
        if budget == 0 {
            break;
        }
        let is_macro = matches!(c.role, CellRole::Macro | CellRole::VirtualMacro);
        let shown = match c.role {
            CellRole::Macro => vis.macros,
            CellRole::VirtualMacro => vis.virtual_macros,
            role => vis.cell_roles[role.as_usize()],
        };
        if !shown || !overlaps(view, c.rect) {
            continue;
        }
        if !is_macro && ((c.rect.ux - c.rect.lx) as f64 / dbu_px) < 0.6 {
            continue;
        }
        let sr = r(c.rect);
        painter.rect_filled(sr, 0.0, rgba(c.role.color(&pal)));
        if is_macro {
            painter.rect_stroke(
                sr,
                0.0,
                Stroke::new(1.0, rgba(pal.die_border)),
                StrokeKind::Inside,
            );
            if vis.halos && c.halo > 0 {
                let env = Rect {
                    lx: c.rect.lx - c.halo,
                    ly: c.rect.ly - c.halo,
                    ux: c.rect.ux + c.halo,
                    uy: c.rect.uy + c.halo,
                };
                painter.rect_filled(r(env), 0.0, rgba(pal.halo_fill));
            }
        }
        budget -= 1;
    }
    if vis.blockages {
        for b in s.blockages.iter().filter(|b| !b.is_halo) {
            painter.rect_filled(r(b.rect), 0.0, rgba(pal.blockage_fill));
        }
    }
    if vis.io_pins {
        for p in &s.io_pins {
            let col = if p.is_analog {
                pal.io_analog
            } else {
                pal.io_digital
            };
            let sr = r(p.rect).expand(1.5);
            painter.rect_filled(sr, 0.0, rgba(col));
        }
    }
    if vis.wires {
        for w in s.wires.iter().take(budget) {
            let visible = vis
                .layer_visible
                .get(w.layer as usize)
                .copied()
                .unwrap_or(true);
            if visible && overlaps(view, w.rect) {
                let col = s
                    .layers
                    .get(w.layer as usize)
                    .map_or(pal.flyline_digital, |l| l.color_rgba);
                painter.rect_filled(r(w.rect), 0.0, rgba(col));
            }
        }
    }
    if vis.show_flylines {
        for f in &s.overlays.flylines {
            let col = if f.is_analog {
                pal.flyline_analog
            } else {
                pal.flyline_digital
            };
            painter.line_segment(
                [
                    to_pos(
                        state,
                        canvas,
                        ppp,
                        f.from_dbu[0] as f64,
                        f.from_dbu[1] as f64,
                    ),
                    to_pos(state, canvas, ppp, f.to_dbu[0] as f64, f.to_dbu[1] as f64),
                ],
                Stroke::new((f.bit_width as f32).sqrt().clamp(1.0, 4.0), rgba(col)),
            );
        }
    }
    if vis.show_timing_paths {
        for (i, p) in s.overlays.timing_paths.iter().enumerate() {
            let sel = vis.selected_timing_path == Some(i);
            if vis.selected_timing_path.is_some() && !sel {
                continue;
            }
            let pts: Vec<Pos2> = p
                .points
                .iter()
                .map(|pt| {
                    to_pos(
                        state,
                        canvas,
                        ppp,
                        pt.pos_dbu[0] as f64,
                        pt.pos_dbu[1] as f64,
                    )
                })
                .collect();
            let col = if p.slack_ns < 0.0 {
                pal.timing_worst
            } else {
                pal.timing_ok
            };
            painter.line(pts, Stroke::new(if sel { 2.5 } else { 1.2 }, rgba(col)));
        }
    }
    if vis.show_diagnostics {
        for d in &s.overlays.diagnostics {
            let col = match d.severity {
                DiagnosticSeverity::Error => pal.timing_worst,
                DiagnosticSeverity::Warning => pal.cts_root,
                DiagnosticSeverity::Info => pal.timing_ok,
            };
            painter.rect_stroke(
                r(d.rect).expand(2.0),
                0.0,
                Stroke::new(1.2, rgba(col)),
                StrokeKind::Outside,
            );
        }
    }
    for (rect, col) in &vis.highlight_rects {
        painter.rect_stroke(
            r(*rect).expand(2.0),
            0.0,
            Stroke::new(2.0, rgba(*col)),
            StrokeKind::Outside,
        );
    }
    if let Some(sel) = vis.selected_cell.and_then(|i| s.cells.get(i as usize)) {
        painter.rect_stroke(
            r(sel.rect).expand(1.5),
            0.0,
            Stroke::new(2.0, rgba(pal.cts_root)),
            StrokeKind::Outside,
        );
    }
}

fn draw_grid(painter: &Painter, canvas: ERect, ppp: f32, state: &WorkbenchState, color: Color32) {
    let Some(s) = &state.scene else {
        return;
    };
    let dbu_um = f64::from(s.dbu_per_micron.max(1));
    let target_px = 48.0 * f64::from(ppp);
    let raw = state.camera.dbu_per_px * target_px / dbu_um;
    let mut step_um = 10f64.powf(raw.log10().ceil());
    if step_um / 2.0 >= raw {
        step_um /= 2.0;
    }
    let step = (step_um * dbu_um).max(1.0);
    let view = state
        .camera
        .visible_rect(state.viewport_px[0], state.viewport_px[1]);
    let stroke = Stroke::new(0.5, color);
    let mut x = (view.lx as f64 / step).floor() * step;
    let mut n = 0;
    while x <= view.ux as f64 && n < 400 {
        let a = to_pos(state, canvas, ppp, x, view.ly as f64);
        painter.vline(a.x, canvas.y_range(), stroke);
        x += step;
        n += 1;
    }
    let mut y = (view.ly as f64 / step).floor() * step;
    while y <= view.uy as f64 && n < 800 {
        let a = to_pos(state, canvas, ppp, view.lx as f64, y);
        painter.hline(canvas.x_range(), a.y, stroke);
        y += step;
        n += 1;
    }
}

fn draw_minimap(ui: &mut Ui, canvas: ERect, state: &mut WorkbenchState, c: &UiColors) {
    let Some(s) = &state.scene else {
        return;
    };
    let die = s.die_area;
    let dw = (die.ux - die.lx).max(1) as f32;
    let dh = (die.uy - die.ly).max(1) as f32;
    let max = Vec2::new(168.0, 112.0);
    let scale = (max.x / dw).min(max.y / dh);
    let size = Vec2::new(dw * scale, dh * scale);
    let mini = ERect::from_min_size(canvas.max - size - Vec2::splat(10.0), size);
    let painter = ui.painter_at(canvas);
    painter.rect_filled(mini.expand(3.0), 3.0, c.panel.gamma_multiply(0.92));
    painter.rect_stroke(
        mini.expand(3.0),
        3.0,
        Stroke::new(1.0, c.border),
        StrokeKind::Inside,
    );
    let map = |x: i64, y: i64| {
        Pos2::new(
            mini.min.x + (x - die.lx) as f32 * scale,
            mini.max.y - (y - die.ly) as f32 * scale,
        )
    };
    let mrect = |r: Rect| ERect::from_two_pos(map(r.lx, r.ly), map(r.ux, r.uy));
    painter.rect_stroke(
        mrect(s.core_area),
        0.0,
        Stroke::new(1.0, c.accent2),
        StrokeKind::Inside,
    );
    let pal = state.theme.palette();
    for cell in s
        .cells
        .iter()
        .filter(|c| matches!(c.role, CellRole::Macro | CellRole::VirtualMacro))
        .take(512)
    {
        painter.rect_filled(mrect(cell.rect), 0.0, rgba(pal.cell_macro));
    }
    let view = state
        .camera
        .visible_rect(state.viewport_px[0], state.viewport_px[1]);
    painter.rect_stroke(
        mrect(view).intersect(mini.expand(2.0)),
        0.0,
        Stroke::new(1.5, c.accent),
        StrokeKind::Inside,
    );
    let resp = ui.interact(
        mini,
        ui.scope_id().with("rustroad-minimap"),
        Sense::click_and_drag(),
    );
    if (resp.clicked() || resp.dragged())
        && let Some(p) = resp.interact_pointer_pos()
    {
        let x = die.lx as f64 + f64::from((p.x - mini.min.x) / scale);
        let y = die.ly as f64 + f64::from((mini.max.y - p.y) / scale);
        state.camera.center_x_dbu = x;
        state.camera.center_y_dbu = y;
        state.viewport_dirty = true;
    }
}

fn draw_hud(painter: &Painter, at: Pos2, lines: &[String], c: &UiColors) {
    if lines.is_empty() {
        return;
    }
    let font = FontId::monospace(11.0);
    let galleys: Vec<_> = lines
        .iter()
        .map(|l| painter.layout_no_wrap(l.clone(), font.clone(), c.text))
        .collect();
    let w = galleys.iter().map(|g| g.size().x).fold(0.0, f32::max) + 12.0;
    let h = galleys.iter().map(|g| g.size().y).sum::<f32>() + 8.0;
    let clip = painter.clip_rect();
    let mut origin = at + Vec2::new(16.0, 16.0);
    if origin.x + w > clip.max.x {
        origin.x = at.x - w - 8.0;
    }
    if origin.y + h > clip.max.y {
        origin.y = at.y - h - 8.0;
    }
    let bg = ERect::from_min_size(origin, Vec2::new(w, h));
    painter.rect_filled(bg, 4.0, c.panel.gamma_multiply(0.94));
    painter.rect_stroke(bg, 4.0, Stroke::new(1.0, c.border), StrokeKind::Inside);
    let mut y = origin.y + 4.0;
    for g in galleys {
        let gh = g.size().y;
        painter.galley(Pos2::new(origin.x + 6.0, y), g, c.text);
        y += gh;
    }
}

enum CanvasIntent {
    Select(Option<u32>),
    ZoomSelection,
    Emit(&'static str),
    Flip(String),
    ToggleLock(String),
    Bookmark,
    ClearHighlights,
    Copy(String),
}

fn draw_canvas_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let c = ui_colors(state.theme);
    let avail = ui.available_size().max(Vec2::splat(8.0));
    let (canvas, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
    let ppp = ui.ctx().pixels_per_point().max(0.25);
    let phys = [
        (canvas.width() * ppp).round().max(1.0),
        (canvas.height() * ppp).round().max(1.0),
    ];
    bridge.desired_canvas_px = [phys[0] as u32, phys[1] as u32];
    bridge.canvas_rect = Some(canvas);
    bridge.pixels_per_point = ppp;
    state.set_viewport_px(phys[0], phys[1]);
    if !bridge.auto_fitted && state.scene.is_some() {
        // First real canvas size: fit the die once (later loads keep the user's camera).
        state.fit_view();
        bridge.auto_fitted = true;
    }

    let painter = ui.painter_at(canvas);
    painter.rect_filled(canvas, 0.0, c.canvas);
    if state.scene.is_none() {
        painter.text(
            canvas.center(),
            Align2::CENTER_CENTER,
            format!(
                "Open a RustROAD workspace ({}+O) or run `rustroad -w <ws> view`",
                cmd_prefix()
            ),
            FontId::proportional(14.0),
            c.muted,
        );
        return;
    }
    match bridge.canvas_tex_id {
        Some(tex) => {
            painter.image(
                tex,
                canvas,
                ERect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => draw_vector_preview(&painter, canvas, ppp, state),
    }
    if state.show_grid {
        draw_grid(&painter, canvas, ppp, state, c.border.gamma_multiply(0.8));
    }

    // Pin slots of the floorplan editor.
    if let Some(ed) = &state.editor {
        for slot in &ed.pin_slots {
            if let Some(seg) = ed.slot_segment(slot) {
                let a = to_pos(state, canvas, ppp, seg.lx as f64, seg.ly as f64);
                let b = to_pos(state, canvas, ppp, seg.ux as f64, seg.uy as f64);
                let col = if slot.is_analog { c.accent } else { c.accent2 };
                painter.line_segment([a, b], Stroke::new(3.0, col));
            }
        }
    }
    // Rulers.
    if let Some(s) = &state.scene {
        let dbu = s.dbu_per_micron;
        for r in &state.rulers {
            let a = to_pos(state, canvas, ppp, r.a.x as f64, r.a.y as f64);
            let b = to_pos(state, canvas, ppp, r.b.x as f64, r.b.y as f64);
            let corner = to_pos(state, canvas, ppp, r.b.x as f64, r.a.y as f64);
            painter.line_segment([a, b], Stroke::new(1.5, c.accent));
            painter.line_segment([a, corner], Stroke::new(0.8, c.muted));
            painter.line_segment([corner, b], Stroke::new(0.8, c.muted));
            painter.text(
                b + Vec2::new(6.0, -6.0),
                Align2::LEFT_BOTTOM,
                r.label(dbu),
                FontId::monospace(11.0),
                c.accent,
            );
        }
        if let Some(a) = state.ruler_anchor {
            let p = to_pos(state, canvas, ppp, a.x as f64, a.y as f64);
            painter.circle_stroke(p, 4.0, Stroke::new(1.5, c.accent));
            if let Some(h) = response.hover_pos() {
                painter.line_segment([p, h], Stroke::new(1.0, c.accent.gamma_multiply(0.7)));
            }
        }
    }
    // Drag ghosts.
    match &state.drag {
        Some(CanvasDrag::Macro { name, preview, .. }) => {
            if let Some((ghost, ok)) = state
                .editor
                .as_ref()
                .and_then(|ed| {
                    ed.preview_move(name, preview[0], preview[1])
                        .zip(ed.macro_by_name(name))
                })
                .map(|((st, res), m)| (m.footprint(&st), res))
            {
                let col = if ok.is_ok() { c.accent2 } else { c.error };
                let sr = to_screen_rect(state, canvas, ppp, ghost);
                painter.rect_filled(sr, 0.0, col.gamma_multiply(0.25));
                painter.rect_stroke(sr, 0.0, Stroke::new(1.5, col), StrokeKind::Inside);
                if let Err(e) = ok {
                    painter.text(
                        sr.left_top() + Vec2::new(0.0, -4.0),
                        Align2::LEFT_BOTTOM,
                        e,
                        FontId::proportional(11.0),
                        c.error,
                    );
                }
            }
        }
        Some(CanvasDrag::Blockage { start, end }) => {
            let r = Rect {
                lx: start[0].min(end[0]),
                ly: start[1].min(end[1]),
                ux: start[0].max(end[0]),
                uy: start[1].max(end[1]),
            };
            let sr = to_screen_rect(state, canvas, ppp, r);
            painter.rect_filled(sr, 0.0, c.error.gamma_multiply(0.2));
            painter.rect_stroke(sr, 0.0, Stroke::new(1.0, c.error), StrokeKind::Inside);
        }
        None => {}
    }

    // ---- interaction ----
    let hover_px = response.hover_pos().map(|p| canvas_px(canvas, ppp, p));
    if hover_px != bridge.last_canvas_cursor_px {
        bridge.last_canvas_cursor_px = hover_px;
        state.update_hover(hover_px);
    }
    if response.hovered() {
        let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
        if let Some([px, py]) = hover_px
            && (zoom - 1.0).abs() > 1e-4
        {
            state.zoom_at_px(f64::from(zoom), px, py);
        }
        if scroll != Vec2::ZERO {
            state.pan_px(scroll.x * ppp, scroll.y * ppp);
        }
    }
    let world_at = |state: &WorkbenchState, p: Pos2| {
        let [x, y] = canvas_px(canvas, ppp, p);
        let w = state.screen_to_world(x, y);
        [w[0].round() as i64, w[1].round() as i64]
    };
    if response.dragged_by(egui::PointerButton::Middle) {
        let d = response.drag_delta() * ppp;
        state.pan_px(d.x, d.y);
    }
    if response.drag_started_by(egui::PointerButton::Primary)
        && let Some(p) = response.interact_pointer_pos()
    {
        let w = world_at(state, p);
        state.drag = match state.tool {
            ActiveTool::MacroDrag => state
                .pick_at_px(canvas_px(canvas, ppp, p)[0], canvas_px(canvas, ppp, p)[1])
                .and_then(|i| state.scene.as_ref().and_then(|s| s.cells.get(i as usize)))
                .filter(|cell| matches!(cell.role, CellRole::Macro | CellRole::VirtualMacro))
                .map(|cell| CanvasDrag::Macro {
                    name: cell.name.clone(),
                    grab: [w[0] - cell.rect.lx, w[1] - cell.rect.ly],
                    preview: [cell.rect.lx, cell.rect.ly],
                }),
            ActiveTool::DrawBlockage => Some(CanvasDrag::Blockage { start: w, end: w }),
            _ => None,
        };
    }
    if response.dragged_by(egui::PointerButton::Primary) {
        let pointer = response.interact_pointer_pos();
        match (&mut state.drag, pointer) {
            (Some(CanvasDrag::Macro { grab, preview, .. }), Some(p)) => {
                let [x, y] = canvas_px(canvas, ppp, p);
                let w =
                    state
                        .camera
                        .screen_to_world(x, y, state.viewport_px[0], state.viewport_px[1]);
                *preview = [w[0].round() as i64 - grab[0], w[1].round() as i64 - grab[1]];
            }
            (Some(CanvasDrag::Blockage { end, .. }), Some(p)) => {
                let [x, y] = canvas_px(canvas, ppp, p);
                let w =
                    state
                        .camera
                        .screen_to_world(x, y, state.viewport_px[0], state.viewport_px[1]);
                *end = [w[0].round() as i64, w[1].round() as i64];
            }
            (None, _) => {
                let d = response.drag_delta() * ppp;
                state.pan_px(d.x, d.y);
            }
            _ => {}
        }
    }
    if response.drag_stopped() {
        match state.drag.take() {
            Some(CanvasDrag::Macro { name, preview, .. }) => {
                if state
                    .edit(|ed| ed.move_macro(&name, preview[0], preview[1]))
                    .is_ok()
                {
                    state.status_message = format!("Moved {name}");
                }
            }
            Some(CanvasDrag::Blockage { start, end }) => {
                let layer =
                    Some(state.eco_form.blockage_layer.trim().to_owned()).filter(|l| !l.is_empty());
                let rect = Rect {
                    lx: start[0].min(end[0]),
                    ly: start[1].min(end[1]),
                    ux: start[0].max(end[0]),
                    uy: start[1].max(end[1]),
                };
                if let Ok(i) = state.edit(|ed| ed.add_blockage(rect, layer)) {
                    state.status_message = format!("Added blockage #{i}");
                }
            }
            None => {}
        }
    }
    let mut intents: Vec<CanvasIntent> = Vec::new();
    if response.clicked()
        && let Some(p) = response.interact_pointer_pos()
    {
        let [x, y] = canvas_px(canvas, ppp, p);
        match state.tool {
            ActiveTool::Ruler => {
                state.ruler_click(x, y);
            }
            ActiveTool::PinSlotEdit => {
                let picked = state.pick_at_px(x, y);
                intents.push(CanvasIntent::Select(picked));
                if let (Some(i), Some(s)) = (picked, state.scene.as_ref())
                    && let Some(cell) = s.cells.get(i as usize)
                    && matches!(cell.role, CellRole::Macro | CellRole::VirtualMacro)
                {
                    let w = state.screen_to_world(x, y);
                    let r = cell.rect;
                    let d = [
                        (
                            PinEdge::North,
                            (r.uy as f64 - w[1]).abs(),
                            w[0] - r.lx as f64,
                        ),
                        (
                            PinEdge::South,
                            (w[1] - r.ly as f64).abs(),
                            w[0] - r.lx as f64,
                        ),
                        (
                            PinEdge::East,
                            (r.ux as f64 - w[0]).abs(),
                            w[1] - r.ly as f64,
                        ),
                        (
                            PinEdge::West,
                            (w[0] - r.lx as f64).abs(),
                            w[1] - r.ly as f64,
                        ),
                    ];
                    if let Some((edge, _, off)) = d.into_iter().min_by(|a, b| a.1.total_cmp(&b.1)) {
                        let step = s.site_width.max(1);
                        let start = ((off.max(0.0) as i64) / step) * step;
                        state.eco_form.slot_edge =
                            PinEdge::ALL.iter().position(|e| *e == edge).unwrap_or(0);
                        state.eco_form.slot_start = start;
                        state.eco_form.slot_end = start + step * 2;
                    }
                }
            }
            _ => intents.push(CanvasIntent::Select(state.pick_at_px(x, y))),
        }
    }
    if response.double_clicked() {
        intents.push(CanvasIntent::ZoomSelection);
    }
    let selected_macro = state
        .selection
        .cell
        .and_then(|i| state.scene.as_ref().and_then(|s| s.cells.get(i as usize)))
        .filter(|cell| matches!(cell.role, CellRole::Macro | CellRole::VirtualMacro))
        .map(|cell| (cell.name.clone(), cell.fixed));
    let selected_name = state
        .selection
        .cell
        .and_then(|i| state.scene.as_ref().and_then(|s| s.cells.get(i as usize)))
        .map(|cell| cell.name.clone());
    let has_sel = !state.selection.is_empty();
    response.context_menu(|ui| {
        if ui
            .add_enabled(has_sel, egui::Button::new("Zoom to Selection"))
            .clicked()
        {
            intents.push(CanvasIntent::ZoomSelection);
            ui.close_kind(egui::UiKind::Menu);
        }
        ui.separator();
        ui.label(
            RichText::new("Cross-probe (rusteda.focus.v1)")
                .small()
                .weak(),
        );
        for (label, tool) in [
            ("Show in RustLayout", "RustLayout"),
            ("Show in RustEDA Studio", "RustEDA Studio"),
            ("Show in RustSchem", "RustSchem"),
        ] {
            if ui.add_enabled(has_sel, egui::Button::new(label)).clicked() {
                intents.push(CanvasIntent::Emit(tool));
                ui.close_kind(egui::UiKind::Menu);
            }
        }
        if let Some((name, fixed)) = &selected_macro {
            ui.separator();
            if ui.button(format!("Flip {name} (N/FS)")).clicked() {
                intents.push(CanvasIntent::Flip(name.clone()));
                ui.close_kind(egui::UiKind::Menu);
            }
            if ui
                .button(if *fixed {
                    "Unlock (PLACED)"
                } else {
                    "Lock (FIXED)"
                })
                .clicked()
            {
                intents.push(CanvasIntent::ToggleLock(name.clone()));
                ui.close_kind(egui::UiKind::Menu);
            }
        }
        ui.separator();
        if let Some(name) = &selected_name
            && ui.button("Copy Instance Name").clicked()
        {
            intents.push(CanvasIntent::Copy(name.clone()));
            ui.close_kind(egui::UiKind::Menu);
        }
        if ui.button("Bookmark View").clicked() {
            intents.push(CanvasIntent::Bookmark);
            ui.close_kind(egui::UiKind::Menu);
        }
        if ui.button("Clear Highlights").clicked() {
            intents.push(CanvasIntent::ClearHighlights);
            ui.close_kind(egui::UiKind::Menu);
        }
    });
    for intent in intents {
        match intent {
            CanvasIntent::Select(idx) => {
                if idx.is_none() && !state.selection.is_empty() {
                    state.clear_selection();
                } else if idx.is_some() {
                    state.select_cell(idx);
                }
            }
            CanvasIntent::ZoomSelection => {
                if let Some(b) = state.selection_bbox() {
                    state.focus_rect(b);
                }
            }
            CanvasIntent::Emit(tool) => {
                if let Err(e) = state.emit_focus(Some(tool)) {
                    state.status_message = e;
                }
            }
            CanvasIntent::Flip(name) => {
                let _ = state.edit(|ed| ed.flip_macro(&name));
            }
            CanvasIntent::ToggleLock(name) => {
                let _ = state.edit(|ed| ed.toggle_fixed(&name));
            }
            CanvasIntent::Bookmark => state.add_bookmark(None),
            CanvasIntent::ClearHighlights => state.clear_selection(),
            CanvasIntent::Copy(name) => ui.ctx().copy_text(name),
        }
    }

    if state.show_minimap {
        draw_minimap(ui, canvas, state, &c);
    }
    if state.show_hud
        && let (Some(h), Some(p)) = (&state.hover, response.hover_pos())
    {
        draw_hud(&painter, p, &h.lines, &c);
    }
    painter.text(
        canvas.left_top() + Vec2::new(8.0, 6.0),
        Align2::LEFT_TOP,
        format!(
            "{} · {}",
            state.tool.label(),
            state.active_rev.as_deref().unwrap_or("")
        ),
        FontId::proportional(11.0),
        c.muted,
    );
}

// ---------------------------------------------------------------------------------------------
// Layers & heatmaps
// ---------------------------------------------------------------------------------------------

fn swatch(ui: &mut Ui, col: Color32) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
    ui.painter().rect_filled(r, 2.0, col);
}

fn draw_colorbar(ui: &mut Ui, state: &WorkbenchState, c: &UiColors) {
    let Some(s) = &state.scene else {
        return;
    };
    let kind = state.vis.active_heatmap;
    if kind == HeatmapKind::None {
        return;
    }
    let grid = s.overlays.heatmap(kind);
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().min(220.0), 12.0),
        Sense::hover(),
    );
    let n = 32;
    for i in 0..n {
        let t0 = i as f32 / n as f32;
        let x0 = rect.left() + rect.width() * t0;
        let x1 = rect.left() + rect.width() * (i + 1) as f32 / n as f32;
        ui.painter().rect_filled(
            ERect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom())),
            0.0,
            heat_color(t0, 1.0),
        );
    }
    ui.painter()
        .rect_stroke(rect, 0.0, Stroke::new(1.0, c.border), StrokeKind::Inside);
    match grid {
        Some(g) => {
            ui.horizontal(|ui| {
                ui.label(small(format!("{:.3}", g.min_value), c.muted).monospace());
                ui.label(small(&g.unit, c.muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(small(format!("{:.3}", g.max_value), c.muted).monospace());
                });
            });
            if let Some(t) = g.threshold {
                ui.label(small(format!("threshold {t:.3} {}", g.unit), c.warn));
            }
        }
        None => {
            ui.label(small(
                format!("{}: no data for this revision", kind.label()),
                c.warn,
            ));
        }
    }
}

fn draw_layers_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let pal = state.theme.palette();
    let mut changed = false;
    let mut heatmap = state.vis.active_heatmap;
    egui::CollapsingHeader::new("Floorplan")
        .default_open(true)
        .show(ui, |ui| {
            let v = &mut state.vis;
            for (val, label) in [
                (&mut v.die_core, "Die / Core"),
                (&mut v.rows, "Rows"),
                (&mut v.macros, "Hard Macros"),
                (&mut v.virtual_macros, "Virtual Macros"),
                (&mut v.halos, "Halos"),
                (&mut v.blockages, "Blockages"),
                (&mut v.io_pins, "IO Pins"),
                (&mut v.pdn, "PDN"),
                (&mut v.wires, "Wires"),
                (&mut v.vias, "Vias"),
            ] {
                changed |= ui.checkbox(val, label).changed();
            }
        });
    egui::CollapsingHeader::new("Cell Roles")
        .default_open(true)
        .show(ui, |ui| {
            for role in CellRole::ALL {
                ui.horizontal(|ui| {
                    swatch(ui, rgba(role.color(&pal)));
                    changed |= ui
                        .checkbox(&mut state.vis.cell_roles[role.as_usize()], role.label())
                        .changed();
                });
            }
        });
    if let Some(s) = &state.scene {
        if !s.layers.is_empty() {
            egui::CollapsingHeader::new(format!("Routing Layers ({})", s.layers.len()))
                .default_open(false)
                .show(ui, |ui| {
                    for l in &s.layers {
                        if let Some(v) = state.vis.layer_visible.get_mut(l.index as usize) {
                            ui.horizontal(|ui| {
                                swatch(ui, rgba(l.color_rgba));
                                changed |= ui
                                    .checkbox(
                                        v,
                                        format!("{}  {}w {}v", l.name, l.wire_count, l.via_count),
                                    )
                                    .changed();
                            });
                        }
                    }
                });
        }
        if !s.pdn_domains.is_empty() {
            egui::CollapsingHeader::new("PDN Domains")
                .default_open(false)
                .show(ui, |ui| {
                    for d in &s.pdn_domains {
                        if let Some(v) = state.vis.pdn_domain_visible.get_mut(d.index as usize) {
                            ui.horizontal(|ui| {
                                swatch(ui, rgba(d.color_rgba));
                                changed |= ui
                                    .checkbox(v, format!("{} ({})", d.name, d.seg_count))
                                    .changed();
                            });
                        }
                    }
                });
        }
    }
    egui::CollapsingHeader::new("Heatmaps")
        .default_open(true)
        .show(ui, |ui| {
            for (i, k) in HeatmapKind::ALL.iter().enumerate() {
                let key = if *k == HeatmapKind::None { 5 } else { i };
                ui.radio_value(&mut heatmap, *k, format!("{}  [{key}]", k.label()));
            }
            changed |= ui
                .add(egui::Slider::new(&mut state.vis.heatmap_opacity, 0.05..=1.0).text("opacity"))
                .changed();
            draw_colorbar(ui, state, &c);
        });
    egui::CollapsingHeader::new("Overlays")
        .default_open(true)
        .show(ui, |ui| {
            let v = &mut state.vis;
            for (val, label) in [
                (&mut v.show_cts, "CTS Tree"),
                (&mut v.show_timing_paths, "Timing Paths"),
                (&mut v.show_flylines, "Flylines"),
                (&mut v.show_pin_migrations, "Pin-Plan Migration"),
                (&mut v.show_diagnostics, "Diagnostics"),
                (&mut v.show_delta_vectors, "Δ Displacement Vectors"),
                (&mut v.show_delta_changes, "Δ Added / Resized Cells"),
            ] {
                changed |= ui.checkbox(val, label).changed();
            }
        });
    if heatmap != state.vis.active_heatmap {
        state.set_heatmap(heatmap);
    }
    if changed {
        state.touch_vis();
    }
}

// ---------------------------------------------------------------------------------------------
// Browser
// ---------------------------------------------------------------------------------------------

fn draw_browser_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    ui.horizontal_wrapped(|ui| {
        for cat in BrowserCategory::ALL {
            if ui
                .selectable_label(state.browser.category == cat, cat.label())
                .clicked()
            {
                state.browser.set_category(cat);
            }
        }
    });
    ui.horizontal(|ui| {
        let mut q = state.browser.query.clone();
        let resp = ui.add(
            egui::TextEdit::singleline(&mut q)
                .hint_text("search (substring)")
                .desired_width(ui.available_width() - 64.0),
        );
        if resp.changed() {
            state.browser.set_query(&q);
        }
        if ui.checkbox(&mut state.browser.fuzzy, "fuzzy").changed() {
            state.browser.mark_dirty();
        }
    });
    let Some(scene) = state.scene.as_ref() else {
        ui.label(small("No design open", c.muted));
        return;
    };
    state.browser.refresh(scene);
    ui.label(
        small(
            format!(
                "{} match(es){} · {:.1} ms",
                state.browser.len(),
                if state.browser.truncated {
                    " (truncated)"
                } else {
                    ""
                },
                state.browser.last_filter.as_secs_f64() * 1000.0
            ),
            c.muted,
        )
        .monospace(),
    );
    ui.separator();
    let row_h = 18.0;
    let total = state.browser.len();
    let mut clicked: Option<(u32, bool)> = None;
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, row_h, total, |ui, range| {
            let page: Vec<u32> = state.browser.page(range.start, range.len()).to_vec();
            for idx in page {
                let row = state.browser.row(scene, idx);
                let selected = state.browser.selected == Some(idx);
                let resp = ui
                    .add_sized(
                        [ui.available_width(), row_h],
                        egui::Button::selectable(
                            selected,
                            RichText::new(&row.label).monospace().size(11.5),
                        ),
                    )
                    .on_hover_text(&row.detail);
                if resp.double_clicked() {
                    clicked = Some((idx, true));
                } else if resp.clicked() {
                    clicked = Some((idx, false));
                }
            }
        });
    if let Some((idx, zoom)) = clicked {
        state.select_browser_object(idx, zoom);
    }
}

// ---------------------------------------------------------------------------------------------
// Inspector
// ---------------------------------------------------------------------------------------------

fn kv(ui: &mut Ui, k: &str, v: impl Into<String>) {
    ui.label(RichText::new(k).size(11.0).weak());
    ui.label(RichText::new(v.into()).monospace().size(11.5));
    ui.end_row();
}

fn fmt_rect(r: Rect, u: f64) -> String {
    format!(
        "({:.3}, {:.3}) – ({:.3}, {:.3}) um",
        r.lx as f64 * u,
        r.ly as f64 * u,
        r.ux as f64 * u,
        r.uy as f64 * u
    )
}

enum MacroEdit {
    Nudge(i64, i64),
    Flip,
    Lock,
    Halo(i64),
}

fn draw_inspector_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let Some(s) = state.scene.as_ref() else {
        ui.label(small("No design open", c.muted));
        return;
    };
    let u = um_per_dbu(s);
    let sel = state.selection.clone();
    let mut edit: Option<(String, MacroEdit)> = None;
    if sel.is_empty() {
        ui.label(RichText::new(&s.design_name).strong());
        egui::Grid::new("rr-insp-design")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "revision", &s.revision);
                kv(ui, "parent", &s.parent_revision);
                kv(ui, "stage", s.stage.short_label());
                kv(ui, "DBU/um", s.dbu_per_micron.to_string());
                kv(ui, "die", fmt_rect(s.die_area, u));
                kv(ui, "core", fmt_rect(s.core_area, u));
                kv(
                    ui,
                    "site",
                    format!("{} x {} DBU", s.site_width, s.site_height),
                );
                kv(ui, "cells", s.cells.len().to_string());
                kv(ui, "nets", s.nets.len().to_string());
                kv(ui, "rows", s.rows.len().to_string());
            });
        ui.label(small(
            "Click an object on the canvas or in the browser.",
            c.muted,
        ));
        return;
    }
    if let Some(cell) = sel.cell.and_then(|i| s.cells.get(i as usize)) {
        ui.label(RichText::new(&cell.name).strong().color(c.accent));
        egui::Grid::new("rr-insp-cell")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "master", &cell.master);
                kv(ui, "role", cell.role.label());
                kv(
                    ui,
                    "origin",
                    format!("({}, {}) DBU", cell.rect.lx, cell.rect.ly),
                );
                kv(ui, "bbox", fmt_rect(cell.rect, u));
                kv(
                    ui,
                    "size",
                    format!(
                        "{:.3} x {:.3} um",
                        (cell.rect.ux - cell.rect.lx) as f64 * u,
                        (cell.rect.uy - cell.rect.ly) as f64 * u
                    ),
                );
                kv(ui, "orient", format!("{:?}", cell.orientation));
                kv(ui, "status", if cell.fixed { "FIXED" } else { "PLACED" });
                kv(ui, "halo", format!("{} DBU", cell.halo));
                kv(ui, "pins", cell.pin_count.to_string());
                if cell.is_virtual_abstract {
                    kv(ui, "abstract", "virtual analog");
                }
            });
        if matches!(cell.role, CellRole::Macro | CellRole::VirtualMacro) {
            ui.separator();
            ui.label(small("Quick macro edit (site-snapped, undoable)", c.muted));
            let (sw, sh) = (s.site_width.max(1), s.site_height.max(1));
            ui.horizontal(|ui| {
                for (label, dx, dy) in [("◀", -sw, 0), ("▶", sw, 0), ("▲", 0, sh), ("▼", 0, -sh)]
                {
                    if ui.button(label).clicked() {
                        edit = Some((cell.name.clone(), MacroEdit::Nudge(dx, dy)));
                    }
                }
                if ui.button("Flip N/FS").clicked() {
                    edit = Some((cell.name.clone(), MacroEdit::Flip));
                }
                if ui
                    .button(if cell.fixed { "Unlock" } else { "Lock" })
                    .clicked()
                {
                    edit = Some((cell.name.clone(), MacroEdit::Lock));
                }
            });
            ui.horizontal(|ui| {
                ui.label(small("halo", c.muted));
                if ui.button("−").clicked() {
                    edit = Some((cell.name.clone(), MacroEdit::Halo((cell.halo - sw).max(0))));
                }
                ui.label(RichText::new(format!("{} DBU", cell.halo)).monospace());
                if ui.button("+").clicked() {
                    edit = Some((cell.name.clone(), MacroEdit::Halo(cell.halo + sw)));
                }
            });
        }
    }
    if let Some(net) = sel.net.and_then(|i| s.nets.get(i as usize)) {
        ui.label(RichText::new(&net.name).strong().color(c.accent2));
        egui::Grid::new("rr-insp-net")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "class", format!("{:?}", net.class_kind));
                kv(ui, "pins", net.pin_count.to_string());
                kv(ui, "HPWL", format!("{:.3} um", net.hpwl_dbu as f64 * u));
                kv(ui, "routed", if net.routed { "yes" } else { "no" });
                if let Some(b) = net.bbox {
                    kv(ui, "bbox", fmt_rect(b, u));
                }
            });
    }
    if let Some(p) = sel.io_pin.and_then(|i| s.io_pins.get(i)) {
        ui.label(RichText::new(&p.name).strong().color(c.accent2));
        egui::Grid::new("rr-insp-pin")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "direction", format!("{:?}", p.direction));
                kv(
                    ui,
                    "layer",
                    s.layers
                        .get(p.layer as usize)
                        .map_or_else(|| p.layer.to_string(), |l| l.name.clone()),
                );
                kv(ui, "bbox", fmt_rect(p.rect, u));
                kv(ui, "analog", if p.is_analog { "yes" } else { "no" });
            });
    }
    if let Some(d) = sel.diagnostic.and_then(|i| s.overlays.diagnostics.get(i)) {
        ui.label(RichText::new(&d.label).strong().color(c.warn));
        egui::Grid::new("rr-insp-diag")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "id", &d.id);
                kv(ui, "category", &d.category);
                kv(ui, "severity", format!("{:?}", d.severity));
                if let Some(v) = d.value {
                    kv(ui, "value", format!("{v:.4}"));
                }
                if let Some(n) = &d.net {
                    kv(ui, "net", n);
                }
                if let Some(i) = &d.instance {
                    kv(ui, "instance", i);
                }
                kv(ui, "bbox", fmt_rect(d.rect, u));
            });
    }
    if let Some(p) = sel.timing_path.and_then(|i| s.overlays.timing_paths.get(i)) {
        ui.label(RichText::new(&p.id).strong().color(if p.slack_ns < 0.0 {
            c.error
        } else {
            c.accent2
        }));
        egui::Grid::new("rr-insp-path")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                kv(ui, "start", &p.startpoint);
                kv(ui, "end", &p.endpoint);
                kv(ui, "clock", &p.clock);
                kv(ui, "slack", format!("{:.4} ns", p.slack_ns));
                kv(ui, "points", p.points.len().to_string());
            });
        for pt in p.points.iter().take(64) {
            ui.label(
                small(
                    format!(
                        "{:>8.4} ns  +{:.4}  {}/{}",
                        pt.arrival_ns, pt.incr_delay_ns, pt.inst_name, pt.pin_name
                    ),
                    c.text,
                )
                .monospace(),
            );
        }
    }
    if let Some(r) = sel.region {
        ui.label(RichText::new("Region").strong());
        ui.label(small(fmt_rect(r, u), c.text).monospace());
    }
    if let Some((name, e)) = edit {
        let _ = match e {
            MacroEdit::Nudge(dx, dy) => state.edit(|ed| ed.move_macro_by(&name, dx, dy)),
            MacroEdit::Flip => state.edit(|ed| ed.flip_macro(&name)),
            MacroEdit::Lock => state.edit(|ed| ed.toggle_fixed(&name)),
            MacroEdit::Halo(h) => state.edit(|ed| ed.set_halo(&name, h)),
        };
    }
}

// ---------------------------------------------------------------------------------------------
// Timing & CTS
// ---------------------------------------------------------------------------------------------

fn draw_timing_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let Some(s) = state.scene.as_ref() else {
        ui.label(small("No design open", c.muted));
        return;
    };
    let mut pick: Option<usize> = None;
    ui.label(RichText::new("Top-N Timing Paths").strong());
    if s.overlays.timing_paths.is_empty() {
        ui.label(small(
            "No timing report attached (--timing <report.json>).",
            c.muted,
        ));
    } else {
        let mut order: Vec<usize> = (0..s.overlays.timing_paths.len()).collect();
        order.sort_by(|&a, &b| {
            s.overlays.timing_paths[a]
                .slack_ns
                .total_cmp(&s.overlays.timing_paths[b].slack_ns)
        });
        egui::Grid::new("rr-top-paths")
            .num_columns(4)
            .striped(true)
            .show(ui, |ui| {
                ui.label(small("slack ns", c.muted));
                ui.label(small("start → end", c.muted));
                ui.label(small("clock", c.muted));
                ui.label(small("pts", c.muted));
                ui.end_row();
                for &i in order.iter().take(TOP_N_PATHS) {
                    let p = &s.overlays.timing_paths[i];
                    let col = if p.slack_ns < 0.0 { c.error } else { c.accent2 };
                    let sel = state.selection.timing_path == Some(i);
                    if ui
                        .add(egui::Button::selectable(
                            sel,
                            RichText::new(format!("{:+.4}", p.slack_ns))
                                .monospace()
                                .color(col),
                        ))
                        .clicked()
                    {
                        pick = Some(i);
                    }
                    ui.label(small(format!("{} → {}", p.startpoint, p.endpoint), c.text));
                    ui.label(small(&p.clock, c.muted));
                    ui.label(small(p.points.len().to_string(), c.muted));
                    ui.end_row();
                }
            });
    }
    ui.separator();
    ui.label(RichText::new("Clock Tree").strong());
    match &s.overlays.cts {
        None => {
            ui.label(small("No clock tree in this revision.", c.muted));
        }
        Some(cts) => {
            egui::Grid::new("rr-cts").num_columns(2).show(ui, |ui| {
                kv(ui, "root", &cts.root_name);
                kv(ui, "levels", cts.levels.to_string());
                kv(ui, "buffers", cts.buffer_count.to_string());
                kv(ui, "sinks", cts.sink_count.to_string());
                kv(ui, "max skew (proxy)", format!("{:.4}", cts.max_skew_proxy));
            });
            let hist = &cts.arrival_histogram;
            if !hist.is_empty() {
                ui.label(small("Arrival histogram", c.muted));
                let (rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width().max(60.0), 90.0),
                    Sense::hover(),
                );
                let painter = ui.painter_at(rect);
                painter.rect_stroke(rect, 2.0, Stroke::new(1.0, c.border), StrokeKind::Inside);
                let max = hist.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1) as f32;
                let bw = rect.width() / hist.len() as f32;
                for (i, (_, n)) in hist.iter().enumerate() {
                    let h = (rect.height() - 4.0) * (*n as f32 / max);
                    let x0 = rect.left() + i as f32 * bw + 1.0;
                    painter.rect_filled(
                        ERect::from_min_max(
                            Pos2::new(x0, rect.bottom() - h - 2.0),
                            Pos2::new(x0 + (bw - 2.0).max(1.0), rect.bottom() - 2.0),
                        ),
                        1.0,
                        c.accent,
                    );
                }
                if let (Some(first), Some(last)) = (hist.first(), hist.last()) {
                    ui.horizontal(|ui| {
                        ui.label(small(format!("{:.3}", first.0), c.muted).monospace());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(small(format!("{:.3}", last.0), c.muted).monospace());
                        });
                    });
                }
            }
            let mut show = state.vis.show_cts;
            if ui.checkbox(&mut show, "Show CTS tree on canvas").changed() {
                state.vis.show_cts = show;
                state.touch_vis();
            }
        }
    }
    if let Some(i) = pick {
        state.select_timing_path(Some(i));
    }
}

// ---------------------------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------------------------

fn draw_diagnostics_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let Some(s) = state.scene.as_ref() else {
        ui.label(small("No design open", c.muted));
        return;
    };
    let diags = &s.overlays.diagnostics;
    let mut cats: Vec<&str> = diags.iter().map(|d| d.category.as_str()).collect();
    cats.sort_unstable();
    cats.dedup();
    let f = &mut state.diag_filter;
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("rr-diag-cat")
            .selected_text(f.category.clone().unwrap_or_else(|| "All".into()))
            .show_ui(ui, |ui| {
                if ui.selectable_label(f.category.is_none(), "All").clicked() {
                    f.category = None;
                }
                for cat in &cats {
                    if ui
                        .selectable_label(f.category.as_deref() == Some(*cat), *cat)
                        .clicked()
                    {
                        f.category = Some((*cat).to_owned());
                    }
                }
            });
        ui.add(
            egui::TextEdit::singleline(&mut f.text)
                .hint_text("filter")
                .desired_width(110.0),
        );
        ui.checkbox(&mut f.errors_only, "errors");
    });
    let needle = f.text.trim().to_ascii_lowercase();
    let shown: Vec<usize> = diags
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            f.category.as_deref().is_none_or(|cat| d.category == cat)
                && (!f.errors_only || d.severity == DiagnosticSeverity::Error)
                && (needle.is_empty()
                    || d.label.to_ascii_lowercase().contains(&needle)
                    || d.id.to_ascii_lowercase().contains(&needle)
                    || d.net
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(&needle)))
        })
        .map(|(i, _)| i)
        .collect();
    ui.label(small(
        format!("{} / {} markers", shown.len(), diags.len()),
        c.muted,
    ));
    ui.separator();
    let mut pick: Option<(usize, bool)> = None;
    let row_h = 18.0;
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, row_h, shown.len(), |ui, range| {
            for &i in &shown[range] {
                let d = &diags[i];
                let col = match d.severity {
                    DiagnosticSeverity::Error => c.error,
                    DiagnosticSeverity::Warning => c.warn,
                    DiagnosticSeverity::Info => c.accent2,
                };
                let sel = state.selection.diagnostic == Some(i);
                let resp = ui.add_sized(
                    [ui.available_width(), row_h],
                    egui::Button::selectable(
                        sel,
                        RichText::new(format!("[{}] {}", d.category, d.label))
                            .size(11.0)
                            .color(col),
                    ),
                );
                if resp.double_clicked() {
                    pick = Some((i, true));
                } else if resp.clicked() {
                    pick = Some((i, false));
                }
            }
        });
    if let Some((i, zoom)) = pick {
        state.select_diagnostic(Some(i), zoom);
    }
}

// ---------------------------------------------------------------------------------------------
// QoR trend
// ---------------------------------------------------------------------------------------------

fn sparkline(ui: &mut Ui, label: &str, values: &[f64], active: Option<usize>, c: &UiColors) {
    ui.label(small(label, c.muted));
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().clamp(60.0, 320.0), 34.0),
        Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0, c.border), StrokeKind::Inside);
    if values.len() < 2 {
        return;
    }
    let (lo, hi) = values
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
            (a.min(*v), b.max(*v))
        });
    let span = (hi - lo).max(1e-12);
    let pts: Vec<Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            Pos2::new(
                rect.left() + 3.0 + (rect.width() - 6.0) * i as f32 / (values.len() - 1) as f32,
                rect.bottom() - 3.0 - (rect.height() - 6.0) * ((v - lo) / span) as f32,
            )
        })
        .collect();
    if let Some(p) = active.and_then(|i| pts.get(i)) {
        painter.circle_filled(*p, 3.0, c.accent);
    }
    painter.line(pts, Stroke::new(1.5, c.accent2));
}

fn draw_qor_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let entries = &state.timeline.entries;
    if entries.is_empty() {
        ui.label(small("No revisions loaded.", c.muted));
        return;
    }
    let um = state.scene.as_ref().map_or(0.001, um_per_dbu);
    let active_idx = state
        .active_rev
        .as_deref()
        .and_then(|r| entries.iter().position(|e| e.revision == r));
    let mut switch: Option<String> = None;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            let hpwl: Vec<f64> = entries
                .iter()
                .map(|e| e.qor.total_hpwl_dbu as f64 * um / 1000.0)
                .collect();
            let util: Vec<f64> = entries.iter().map(|e| e.qor.utilization_pct).collect();
            let cells: Vec<f64> = entries.iter().map(|e| e.qor.cells as f64).collect();
            sparkline(ui, "HPWL (mm)", &hpwl, active_idx, &c);
            sparkline(ui, "Utilization %", &util, active_idx, &c);
            sparkline(ui, "Cells", &cells, active_idx, &c);
        });
        ui.separator();
        ScrollArea::both().max_height(260.0).show(ui, |ui| {
            egui::Grid::new("rr-qor")
                .num_columns(11)
                .striped(true)
                .show(ui, |ui| {
                    for h in [
                        "rev", "stage", "cells", "macros", "HPWL mm", "util %", "WNS", "TNS",
                        "IR mV", "ant", "drc",
                    ] {
                        ui.label(small(h, c.muted));
                    }
                    ui.end_row();
                    for (i, e) in entries.iter().enumerate() {
                        let q = &e.qor;
                        if ui
                            .selectable_label(
                                active_idx == Some(i),
                                RichText::new(&e.revision).monospace(),
                            )
                            .clicked()
                        {
                            switch = Some(e.revision.clone());
                        }
                        ui.label(small(e.stage.short_label(), c.accent2));
                        ui.label(small(q.cells.to_string(), c.text).monospace());
                        ui.label(small(q.macros.to_string(), c.text).monospace());
                        ui.label(
                            small(
                                format!("{:.3}", q.total_hpwl_dbu as f64 * um / 1000.0),
                                c.text,
                            )
                            .monospace(),
                        );
                        ui.label(small(format!("{:.1}", q.utilization_pct), c.text).monospace());
                        let opt = |v: Option<f64>, p: usize| {
                            v.map_or_else(|| "—".to_owned(), |x| format!("{x:.p$}"))
                        };
                        ui.label(small(opt(q.wns_ns, 3), c.text).monospace());
                        ui.label(small(opt(q.tns_ns, 2), c.text).monospace());
                        ui.label(small(opt(q.max_ir_mv, 1), c.text).monospace());
                        ui.label(small(q.antenna_violations.to_string(), c.text).monospace());
                        ui.label(small(q.drc_markers.to_string(), c.text).monospace());
                        ui.end_row();
                    }
                });
        });
    });
    if let Some(rev) = switch
        && let Err(e) = state.switch_revision(&rev)
    {
        state.status_message = e;
    }
}

// ---------------------------------------------------------------------------------------------
// Floorplan / ECO
// ---------------------------------------------------------------------------------------------

enum EcoIntent {
    Undo,
    Redo,
    SelectMacro(String),
    Nudge(String, i64, i64),
    MoveTo(String, i64, i64),
    Orient(String, Orientation),
    Lock(String, bool),
    Halo(String, i64),
    AddBlockageFromView,
    DeleteBlockage(usize),
    AddSlot(PinSlotConstraint),
    DeleteSlot(usize),
    Commit,
    Job(JobKind),
    CancelJob,
}

fn draw_eco_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let c = ui_colors(state.theme);
    let Some(ed) = state.editor.as_ref() else {
        ui.label(small("No design open", c.muted));
        return;
    };
    let mut intents: Vec<EcoIntent> = Vec::new();
    let report = ed.validate();
    // Validation banner.
    ui.horizontal_wrapped(|ui| {
        let (txt, col) = if report.has_errors() {
            (format!("✖ {} error(s)", report.error_count()), c.error)
        } else if report.issues.is_empty() {
            ("✔ floorplan valid".to_owned(), c.accent2)
        } else {
            (format!("⚠ {} warning(s)", report.issues.len()), c.warn)
        };
        ui.label(RichText::new(txt).strong().color(col));
        ui.label(small(
            format!(
                "· {} macro(s) edited · ΔHPWL≈{:+.3} um · base {}",
                report.dirty_macros,
                report.hpwl_delta_dbu as f64 / f64::from(ed.units_per_micron.max(1)),
                ed.base_revision
            ),
            c.muted,
        ));
        if ui
            .add_enabled(
                ed.undo_depth() > 0,
                egui::Button::new(format!("↶ Undo ({})", ed.undo_depth())),
            )
            .clicked()
        {
            intents.push(EcoIntent::Undo);
        }
        if ui
            .add_enabled(
                ed.redo_depth() > 0,
                egui::Button::new(format!("↷ Redo ({})", ed.redo_depth())),
            )
            .clicked()
        {
            intents.push(EcoIntent::Redo);
        }
    });
    for issue in report.issues.iter().take(6) {
        let col = if issue.severity == IssueSeverity::Error {
            c.error
        } else {
            c.warn
        };
        ui.label(small(format!("{}: {}", issue.code, issue.message), col));
    }
    ui.separator();
    ui.columns(3, |cols| {
        // Macros.
        let ui = &mut cols[0];
        ui.label(RichText::new(format!("Macros ({})", ed.macros.len())).strong());
        ScrollArea::vertical()
            .id_salt("rr-eco-macros")
            .max_height(150.0)
            .show(ui, |ui| {
                for m in &ed.macros {
                    let sel = state.eco_form.macro_name.as_deref() == Some(m.name.as_str());
                    let mut text = RichText::new(format!(
                        "{}{}{}",
                        if m.is_dirty() { "● " } else { "" },
                        m.name,
                        if m.state.fixed { "  FIXED" } else { "" }
                    ))
                    .monospace()
                    .size(11.0);
                    if m.is_dirty() {
                        text = text.color(c.warn);
                    }
                    if ui.selectable_label(sel, text).clicked() {
                        intents.push(EcoIntent::SelectMacro(m.name.clone()));
                    }
                }
            });
        if let Some(m) = state
            .eco_form
            .macro_name
            .as_deref()
            .and_then(|n| ed.macro_by_name(n))
        {
            if state.eco_form.form_macro.as_deref() != Some(m.name.as_str()) {
                state.eco_form.form_macro = Some(m.name.clone());
                state.eco_form.move_x = m.state.x;
                state.eco_form.move_y = m.state.y;
                state.eco_form.halo = m.state.halo;
            }
            let (sw, sh) = (ed.site.width.max(1), ed.site.height.max(1));
            ui.horizontal(|ui| {
                for (label, dx, dy) in [("◀", -sw, 0), ("▶", sw, 0), ("▲", 0, sh), ("▼", 0, -sh)]
                {
                    if ui.small_button(label).clicked() {
                        intents.push(EcoIntent::Nudge(m.name.clone(), dx, dy));
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(small("x", c.muted));
                ui.add(egui::DragValue::new(&mut state.eco_form.move_x).speed(sw as f64));
                ui.label(small("y", c.muted));
                ui.add(egui::DragValue::new(&mut state.eco_form.move_y).speed(sh as f64));
                if ui.small_button("Move").clicked() {
                    intents.push(EcoIntent::MoveTo(
                        m.name.clone(),
                        state.eco_form.move_x,
                        state.eco_form.move_y,
                    ));
                }
            });
            ui.horizontal(|ui| {
                for o in [Orientation::N, Orientation::FS] {
                    if ui
                        .selectable_label(m.state.orientation == o, format!("{o:?}"))
                        .clicked()
                    {
                        intents.push(EcoIntent::Orient(m.name.clone(), o));
                    }
                }
                let mut fixed = m.state.fixed;
                if ui.checkbox(&mut fixed, "FIXED").changed() {
                    intents.push(EcoIntent::Lock(m.name.clone(), fixed));
                }
            });
            ui.horizontal(|ui| {
                ui.label(small("halo", c.muted));
                ui.add(
                    egui::DragValue::new(&mut state.eco_form.halo)
                        .speed(sw as f64)
                        .range(0..=i64::MAX / 4),
                );
                if ui.small_button("Set").clicked() {
                    intents.push(EcoIntent::Halo(m.name.clone(), state.eco_form.halo));
                }
            });
        }
        // Blockages + pin slots.
        let ui = &mut cols[1];
        ui.label(RichText::new(format!("Blockages ({})", ed.blockages.len())).strong());
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut state.eco_form.blockage_layer)
                    .hint_text("layer (empty = placement)")
                    .desired_width(120.0),
            );
            if ui.small_button("+ from view").clicked() {
                intents.push(EcoIntent::AddBlockageFromView);
            }
        });
        ScrollArea::vertical()
            .id_salt("rr-eco-blk")
            .max_height(70.0)
            .show(ui, |ui| {
                for (i, b) in ed.blockages.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(small(
                            format!("{} {}", b.label, b.layer.as_deref().unwrap_or("placement")),
                            c.text,
                        ));
                        if ui.small_button("✖").clicked() {
                            intents.push(EcoIntent::DeleteBlockage(i));
                        }
                    });
                }
            });
        ui.separator();
        ui.label(RichText::new(format!("Pin Slots ({})", ed.pin_slots.len())).strong());
        let f = &mut state.eco_form;
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut f.slot_pin)
                    .hint_text("pin")
                    .desired_width(60.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut f.slot_net)
                    .hint_text("net")
                    .desired_width(60.0),
            );
            egui::ComboBox::from_id_salt("rr-slot-edge")
                .selected_text(PinEdge::ALL[f.slot_edge.min(3)].label())
                .width(60.0)
                .show_ui(ui, |ui| {
                    for (i, e) in PinEdge::ALL.iter().enumerate() {
                        ui.selectable_value(&mut f.slot_edge, i, e.label());
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut f.slot_start)
                    .prefix("[")
                    .speed(10.0),
            );
            ui.add(
                egui::DragValue::new(&mut f.slot_end)
                    .suffix(")")
                    .speed(10.0),
            );
            ui.checkbox(&mut f.slot_analog, "analog");
            if ui.small_button("+ slot").clicked()
                && let Some(name) = f.macro_name.clone()
            {
                intents.push(EcoIntent::AddSlot(PinSlotConstraint {
                    macro_name: name,
                    pin: f.slot_pin.trim().to_owned(),
                    net: Some(f.slot_net.trim().to_owned()).filter(|n| !n.is_empty()),
                    edge: PinEdge::ALL[f.slot_edge.min(3)],
                    start_dbu: f.slot_start,
                    end_dbu: f.slot_end,
                    is_analog: f.slot_analog,
                }));
            }
        });
        ScrollArea::vertical()
            .id_salt("rr-eco-slots")
            .max_height(70.0)
            .show(ui, |ui| {
                for (i, s) in ed.pin_slots.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(small(
                            format!(
                                "{}/{} {} [{}, {}){}",
                                s.macro_name,
                                s.pin,
                                s.edge.label(),
                                s.start_dbu,
                                s.end_dbu,
                                if s.is_analog { " A" } else { "" }
                            ),
                            c.text,
                        ));
                        if ui.small_button("✖").clicked() {
                            intents.push(EcoIntent::DeleteSlot(i));
                        }
                    });
                }
            });
        // Commit / export / jobs.
        let ui = &mut cols[2];
        let base = ed.base_revision.clone();
        let can_commit =
            state.workspace.is_some() && !ed.pending_updates().is_empty() && !report.has_errors();
        if ui
            .add_enabled(
                can_commit,
                egui::Button::new(
                    RichText::new(format!("Commit to Workspace (--base-rev {base})")).strong(),
                ),
            )
            .clicked()
        {
            intents.push(EcoIntent::Commit);
        }
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("Export floorplan.json").clicked() {
                bridge.push_action(AppAction::ExportFloorplanDialog);
            }
            if ui.small_button("pin_constraints.json").clicked() {
                bridge.push_action(AppAction::ExportPinConstraintsDialog);
            }
            if ui.small_button("blockages.json").clicked() {
                bridge.push_action(AppAction::ExportBlockagesDialog);
            }
        });
        if let Some(r) = &state.eco_form.last_result {
            match r {
                Ok(m) => ui.label(small(m, c.accent2)),
                Err(e) => ui.label(small(e, c.error)),
            };
        }
        ui.separator();
        ui.label(RichText::new("Background Jobs").strong());
        let running = state.jobs.is_running();
        ui.horizontal(|ui| {
            ui.label(small(state.jobs.status().label(), c.muted));
            if let Some(t) = state.jobs.elapsed() {
                ui.label(small(format!("{:.1}s", t.as_secs_f64()), c.muted));
            }
            if ui
                .add_enabled(running, egui::Button::new("Cancel"))
                .clicked()
            {
                intents.push(EcoIntent::CancelJob);
            }
        });
        ScrollArea::vertical()
            .id_salt("rr-eco-jobs")
            .max_height(150.0)
            .show(ui, |ui| {
                for kind in JobKind::ALL {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !running && state.workspace.is_some(),
                                egui::Button::new(kind.label()).small(),
                            )
                            .on_hover_text(format!("rustroad {}", kind.subcommand()))
                            .clicked()
                        {
                            intents.push(EcoIntent::Job(kind));
                        }
                        let text = state.job_extra_args.entry(kind).or_default();
                        ui.add(
                            egui::TextEdit::singleline(text)
                                .hint_text(kind.args_template())
                                .desired_width(ui.available_width())
                                .font(egui::TextStyle::Small),
                        );
                    });
                }
            });
    });
    for intent in intents {
        let r: Result<(), String> = match intent {
            EcoIntent::Undo => {
                state.editor_undo();
                Ok(())
            }
            EcoIntent::Redo => {
                state.editor_redo();
                Ok(())
            }
            EcoIntent::SelectMacro(name) => {
                state.eco_form.macro_name = Some(name.clone());
                if let Some(i) = state
                    .editor
                    .as_ref()
                    .and_then(|e| e.macro_by_name(&name))
                    .map(|m| m.cell_index)
                {
                    state.select_cell(Some(i));
                }
                Ok(())
            }
            EcoIntent::Nudge(n, dx, dy) => state.edit(|ed| ed.move_macro_by(&n, dx, dy)),
            EcoIntent::MoveTo(n, x, y) => state.edit(|ed| ed.move_macro(&n, x, y)),
            EcoIntent::Orient(n, o) => state.edit(|ed| ed.set_orientation(&n, o)),
            EcoIntent::Lock(n, f) => state.edit(|ed| ed.set_fixed(&n, f)),
            EcoIntent::Halo(n, h) => state.edit(|ed| ed.set_halo(&n, h)),
            EcoIntent::AddBlockageFromView => {
                let v = state
                    .camera
                    .visible_rect(state.viewport_px[0], state.viewport_px[1]);
                let (w, h) = ((v.ux - v.lx) / 4, (v.uy - v.ly) / 4);
                let rect = Rect {
                    lx: v.lx + w,
                    ly: v.ly + h,
                    ux: v.ux - w,
                    uy: v.uy - h,
                };
                let layer =
                    Some(state.eco_form.blockage_layer.trim().to_owned()).filter(|l| !l.is_empty());
                state.edit(|ed| ed.add_blockage(rect, layer)).map(|_| ())
            }
            EcoIntent::DeleteBlockage(i) => state.edit(|ed| ed.delete_blockage(i)),
            EcoIntent::AddSlot(slot) => state.edit(|ed| ed.add_pin_slot(slot)).map(|_| ()),
            EcoIntent::DeleteSlot(i) => state.edit(|ed| ed.delete_pin_slot(i)),
            EcoIntent::Commit => state.commit_editor().map(|_| ()),
            EcoIntent::Job(k) => state.launch_job(k),
            EcoIntent::CancelJob => {
                state.jobs.cancel();
                Ok(())
            }
        };
        if let Err(e) = r {
            state.status_message = e;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Console
// ---------------------------------------------------------------------------------------------

fn draw_console_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let c = ui_colors(state.theme);
    let ws = state
        .workspace
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("<ws>"));
    let eco = state
        .editor
        .as_ref()
        .map(|e| e.cli_replay_commands(&ws))
        .unwrap_or_default();
    let session: Vec<String> = state.replay.lines().map(str::to_owned).collect();
    let jobs = state.jobs.output_tail();
    ui.horizontal(|ui| {
        if ui.small_button("Copy ECO replay").clicked() {
            ui.ctx().copy_text(eco.join("\n"));
        }
        if ui.small_button("Copy session log").clicked() {
            ui.ctx().copy_text(session.join("\n"));
        }
        if ui.small_button("Copy job output").clicked() {
            ui.ctx().copy_text(jobs.join("\n"));
        }
        ui.label(small(
            format!(
                "{} replay · {} session · {} job lines",
                eco.len(),
                session.len(),
                jobs.len()
            ),
            c.muted,
        ));
    });
    ui.separator();
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.label(RichText::new("Floorplan ECO replay").strong().size(11.5));
            for l in &eco {
                let col = if l.starts_with('#') {
                    c.muted
                } else {
                    c.accent2
                };
                ui.label(small(l, col).monospace());
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("Session (equivalent rustroad commands)")
                    .strong()
                    .size(11.5),
            );
            for l in &session {
                let col = if l.starts_with('#') { c.muted } else { c.text };
                ui.label(small(l, col).monospace());
            }
            ui.add_space(4.0);
            ui.label(RichText::new("Background job output").strong().size(11.5));
            for l in &jobs {
                let col = if l.starts_with("[stderr]") {
                    c.warn
                } else {
                    c.text
                };
                ui.label(small(l, col).monospace());
            }
        });
}

// ---------------------------------------------------------------------------------------------
// Command palette
// ---------------------------------------------------------------------------------------------

fn draw_command_palette(
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
) {
    if !state.command_palette_open {
        return;
    }
    let mut open = true;
    let mut run: Option<PaletteCommand> = None;
    let matches = palette_matches(&state.command_query);
    egui::Window::new("Command Palette")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .title_bar(true)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 72.0))
        .fixed_size(Vec2::new(440.0, 340.0))
        .show(ctx, |ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut state.command_query)
                    .hint_text(format!("Type a command… ({}+K)", cmd_prefix()))
                    .desired_width(f32::INFINITY),
            );
            if !resp.has_focus() {
                resp.request_focus();
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                run = matches.first().copied();
            }
            ui.separator();
            ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                for (i, m) in matches.iter().enumerate().take(64) {
                    let text = RichText::new(m.label()).size(12.0);
                    if ui
                        .add_sized(
                            [ui.available_width(), 18.0],
                            egui::Button::selectable(i == 0, text),
                        )
                        .clicked()
                    {
                        run = Some(*m);
                    }
                }
            });
        });
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        open = false;
    }
    if let Some(cmd) = run {
        open = false;
        if let Some(a) = state.execute(cmd) {
            bridge.push_action(a);
        }
    }
    if !open {
        state.command_palette_open = false;
        state.command_query.clear();
    }
}
