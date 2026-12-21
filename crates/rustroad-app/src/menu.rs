// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Desktop menu bar (`File`, `Edit`, `View`, `Layers`, `Analysis`, `ECO`, `Tools`, `Window`,
//! `Help`) and global keyboard shortcuts of the `RustROAD` workbench.

#![deny(unsafe_code)]

use egui::{Button, Key, Modifiers, RichText, Ui, UiKind};
use egui_dock::{DockState, NodeIndex};
use rustroad_render::HeatmapKind;

use crate::jobs::JobKind;
use crate::panels::{DockTab, ViewportBridge, default_dock_state};
pub use crate::state::AppAction;
use crate::state::{ActiveTool, PaletteCommand, WorkbenchState};
use crate::theme::ui_colors;

/// Platform-appropriate primary command modifier label (`"Cmd"` on macOS, `"Ctrl"` elsewhere).
#[must_use]
pub const fn cmd_prefix() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}

fn cmd(key: &str) -> String {
    format!("{}+{key}", cmd_prefix())
}

fn item(ui: &mut Ui, label: &str, shortcut: &str, enabled: bool) -> bool {
    let mut btn = Button::new(label);
    if !shortcut.is_empty() {
        btn = btn.shortcut_text(shortcut);
    }
    if ui.add_enabled(enabled, btn).clicked() {
        ui.close_kind(UiKind::Menu);
        true
    } else {
        false
    }
}

fn check(ui: &mut Ui, value: &mut bool, label: &str) -> bool {
    ui.checkbox(value, label).changed()
}

/// Toggle a side dock tab, restoring it in its natural position when re-enabled.
pub fn toggle_dock_tab(dock: &mut DockState<DockTab>, tab: DockTab) {
    if tab == DockTab::Canvas {
        return;
    }
    if let Some(path) = dock.find_tab(&tab) {
        dock.remove_tab(path);
        return;
    }
    if let Some((node, _)) = dock.find_main_surface_tab(&DockTab::Canvas) {
        let surface = dock.main_surface_mut();
        match tab {
            DockTab::LayersAndHeatmaps | DockTab::Browser => {
                surface.split_left(node, 0.22, vec![tab]);
            }
            DockTab::Inspector | DockTab::TimingAndCts | DockTab::Diagnostics => {
                surface.split_right(node, 0.76, vec![tab]);
            }
            DockTab::QorTrend | DockTab::FloorplanEco | DockTab::Console => {
                surface.split_below(node, 0.72, vec![tab]);
            }
            DockTab::Canvas => {}
        }
    } else {
        dock.main_surface_mut()
            .split_right(NodeIndex::root(), 0.75, vec![tab]);
    }
}

/// Global keyboard shortcuts (skipped while a text field owns the keyboard).
pub fn handle_global_shortcuts(ui: &Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let ctx = ui.ctx().clone();
    let (palette, redo, undo, back, fwd, focus) = ctx.input_mut(|i| {
        // Redo first: `Cmd+Z` matches `Cmd+Shift+Z` logically.
        (
            i.consume_key(Modifiers::COMMAND, Key::K),
            i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
                || i.consume_key(Modifiers::COMMAND, Key::Y),
            i.consume_key(Modifiers::COMMAND, Key::Z),
            i.consume_key(Modifiers::NONE, Key::OpenBracket),
            i.consume_key(Modifiers::NONE, Key::CloseBracket),
            i.consume_key(Modifiers::COMMAND, Key::L),
        )
    });
    if palette {
        state.command_palette_open = !state.command_palette_open;
        state.command_query.clear();
    }
    if redo {
        state.editor_redo();
    } else if undo {
        state.editor_undo();
    }
    if focus {
        state.execute(PaletteCommand::EmitFocus);
    }
    if ctx.egui_wants_keyboard_input() {
        return;
    }
    if back {
        state.history_back();
    }
    if fwd {
        state.history_forward();
    }
    let keys = ctx.input(|i| {
        let plain = !i.modifiers.command && !i.modifiers.alt;
        let mut out: Vec<PaletteCommand> = Vec::new();
        if !plain {
            return out;
        }
        for (key, c) in [
            (Key::F, PaletteCommand::FitView),
            (Key::G, PaletteCommand::ToggleGrid),
            (Key::R, PaletteCommand::Tool(ActiveTool::Ruler)),
            (Key::M, PaletteCommand::Tool(ActiveTool::MacroDrag)),
            (Key::B, PaletteCommand::Tool(ActiveTool::DrawBlockage)),
            (Key::P, PaletteCommand::Tool(ActiveTool::PinSlotEdit)),
            (Key::Escape, PaletteCommand::Tool(ActiveTool::PanSelect)),
            (Key::T, PaletteCommand::ToggleTheme),
            (
                Key::Num1,
                PaletteCommand::Heatmap(HeatmapKind::PlacementDensity),
            ),
            (
                Key::Num2,
                PaletteCommand::Heatmap(HeatmapKind::RoutingCongestion),
            ),
            (Key::Num3, PaletteCommand::Heatmap(HeatmapKind::IrDrop)),
            (
                Key::Num4,
                PaletteCommand::Heatmap(HeatmapKind::EmUtilization),
            ),
            (Key::Num5, PaletteCommand::Heatmap(HeatmapKind::None)),
        ] {
            if i.key_pressed(key) {
                out.push(c);
            }
        }
        out
    });
    for c in keys {
        if let Some(a) = state.execute(c) {
            bridge.push_action(a);
        }
    }
}

/// Renders the desktop menu bar.
pub fn draw_menu_bar(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    egui::MenuBar::new().ui(ui, |ui| {
        file_menu(ui, state, bridge);
        edit_menu(ui, state);
        view_menu(ui, state, bridge);
        layers_menu(ui, state);
        analysis_menu(ui, state);
        eco_menu(ui, state, bridge);
        tools_menu(ui, state);
        window_menu(ui, state, dock);
        help_menu(ui, state);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let c = ui_colors(state.theme);
            if let Some(s) = &state.scene {
                ui.label(
                    RichText::new(format!("{} · {}", s.design_name, s.revision))
                        .monospace()
                        .size(11.0)
                        .color(c.accent2),
                );
            }
        });
    });
}

fn file_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.menu_button("File", |ui| {
        if item(ui, "Open Workspace...", &cmd("O"), true) {
            bridge.push_action(AppAction::OpenWorkspaceDialog);
        }
        if item(ui, "Open DEF...", "", true) {
            bridge.push_action(AppAction::OpenDefDialog);
        }
        let has_ws = state.workspace.is_some();
        if item(ui, "Reload Workspace", &cmd("R"), has_ws) {
            state.execute(PaletteCommand::Reload);
        }
        let mut watch = state.watch.enabled;
        if ui
            .add_enabled(
                has_ws,
                egui::Checkbox::new(&mut watch, "Watch HEAD (--watch)"),
            )
            .changed()
        {
            state.execute(PaletteCommand::ToggleWatch);
        }
        if item(ui, "Watch Focus File...", "", true) {
            bridge.push_action(AppAction::WatchFocusDialog);
        }
        ui.separator();
        let has_scene = state.scene.is_some();
        if item(ui, "Export PNG...", &cmd("E"), has_scene) {
            bridge.push_action(AppAction::ExportPngDialog);
        }
        if item(ui, "Export SVG...", "", has_scene) {
            bridge.push_action(AppAction::ExportSvgDialog);
        }
        ui.separator();
        if item(ui, "Quit", &cmd("Q"), true) {
            bridge.push_action(AppAction::Quit);
        }
    });
}

fn edit_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Edit", |ui| {
        let (u, r) = state
            .editor
            .as_ref()
            .map_or((0, 0), |e| (e.undo_depth(), e.redo_depth()));
        if item(ui, &format!("Undo ({u})"), &cmd("Z"), u > 0) {
            state.editor_undo();
        }
        if item(ui, &format!("Redo ({r})"), &cmd("Shift+Z"), r > 0) {
            state.editor_redo();
        }
        ui.separator();
        if item(ui, "Clear Selection", "Esc", !state.selection.is_empty()) {
            state.clear_selection();
        }
        if item(ui, "Command Palette...", &cmd("K"), true) {
            state.command_palette_open = true;
            state.command_query.clear();
        }
    });
}

fn view_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.menu_button("View", |ui| {
        if item(ui, "Fit Die", "F", state.scene.is_some()) {
            state.execute(PaletteCommand::FitView);
        }
        if item(ui, "Back", "[", state.history.back_len() > 0) {
            state.history_back();
        }
        if item(ui, "Forward", "]", state.history.forward_len() > 0) {
            state.history_forward();
        }
        ui.separator();
        check(ui, &mut state.show_grid, "Grid (G)");
        check(ui, &mut state.show_minimap, "Minimap");
        check(ui, &mut state.show_hud, "Hover HUD");
        ui.separator();
        if item(ui, "Toggle Theme", "T", true) {
            state.toggle_theme();
            bridge.theme_changed = true;
        }
        ui.separator();
        if item(ui, "Bookmark View", "", state.scene.is_some()) {
            state.add_bookmark(None);
        }
        let mut goto = None;
        for (i, b) in state.bookmarks.iter().enumerate() {
            if item(ui, &format!("Go: {}", b.name), "", true) {
                goto = Some(i);
            }
        }
        if let Some(i) = goto {
            state.goto_bookmark(i);
        }
    });
}

fn layers_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Layers", |ui| {
        let v = &mut state.vis;
        let mut changed = false;
        changed |= check(ui, &mut v.die_core, "Die / Core");
        changed |= check(ui, &mut v.rows, "Rows");
        changed |= check(ui, &mut v.macros, "Macros");
        changed |= check(ui, &mut v.virtual_macros, "Virtual Macros");
        changed |= check(ui, &mut v.halos, "Halos");
        changed |= check(ui, &mut v.blockages, "Blockages");
        changed |= check(ui, &mut v.io_pins, "IO Pins");
        changed |= check(ui, &mut v.pdn, "PDN");
        changed |= check(ui, &mut v.wires, "Wires");
        changed |= check(ui, &mut v.vias, "Vias");
        ui.separator();
        if item(ui, "Show All Routing Layers", "", true) {
            v.layer_visible.iter_mut().for_each(|b| *b = true);
            changed = true;
        }
        if item(ui, "Hide All Routing Layers", "", true) {
            v.layer_visible.iter_mut().for_each(|b| *b = false);
            changed = true;
        }
        if changed {
            state.touch_vis();
        }
    });
}

fn analysis_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Analysis", |ui| {
        for (i, k) in HeatmapKind::ALL.iter().enumerate() {
            let key = if *k == HeatmapKind::None {
                "5".to_owned()
            } else {
                i.to_string()
            };
            let selected = state.vis.active_heatmap == *k;
            if ui
                .add(Button::selectable(selected, k.label()).shortcut_text(key))
                .clicked()
            {
                state.set_heatmap(*k);
                ui.close_kind(UiKind::Menu);
            }
        }
        ui.separator();
        let v = &mut state.vis;
        let mut changed = false;
        changed |= check(ui, &mut v.show_cts, "CTS Tree");
        changed |= check(ui, &mut v.show_timing_paths, "Timing Paths");
        changed |= check(ui, &mut v.show_flylines, "Flylines");
        changed |= check(ui, &mut v.show_pin_migrations, "Pin-Plan Migration");
        changed |= check(ui, &mut v.show_diagnostics, "Diagnostics");
        changed |= check(ui, &mut v.show_delta_vectors, "Delta Displacement");
        changed |= check(ui, &mut v.show_delta_changes, "Delta Changes");
        if changed {
            state.touch_vis();
        }
    });
}

fn eco_menu(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    ui.menu_button("ECO", |ui| {
        let has_ed = state.editor.is_some();
        let can_commit = state.workspace.is_some()
            && state
                .editor
                .as_ref()
                .is_some_and(|e| !e.pending_updates().is_empty());
        if item(ui, "Commit to Workspace (--base-rev)", "", can_commit) {
            state.execute(PaletteCommand::CommitFloorplan);
        }
        if item(ui, "Export floorplan.json...", "", has_ed) {
            bridge.push_action(AppAction::ExportFloorplanDialog);
        }
        if item(ui, "Export pin_constraints.json...", "", has_ed) {
            bridge.push_action(AppAction::ExportPinConstraintsDialog);
        }
        if item(ui, "Export blockages.json...", "", has_ed) {
            bridge.push_action(AppAction::ExportBlockagesDialog);
        }
        ui.separator();
        let running = state.jobs.is_running();
        for kind in JobKind::ALL {
            if item(
                ui,
                &format!("Run {} (rustroad {})", kind.label(), kind.subcommand()),
                "",
                !running && state.workspace.is_some(),
            ) && let Err(e) = state.launch_job(kind)
            {
                state.status_message = e;
            }
        }
        if item(ui, "Cancel Running Job", "", running) {
            state.jobs.cancel();
        }
    });
}

fn tools_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Tools", |ui| {
        for t in ActiveTool::ALL {
            if ui
                .add(Button::selectable(state.tool == t, t.label()).shortcut_text(t.shortcut()))
                .clicked()
            {
                state.execute(PaletteCommand::Tool(t));
                ui.close_kind(UiKind::Menu);
            }
        }
        ui.separator();
        if item(ui, "Clear Rulers", "", !state.rulers.is_empty()) {
            state.execute(PaletteCommand::ClearRulers);
        }
        if item(
            ui,
            "Send Selection to Focus Bus",
            &cmd("L"),
            !state.selection.is_empty(),
        ) {
            state.execute(PaletteCommand::EmitFocus);
        }
    });
}

fn window_menu(ui: &mut Ui, state: &mut WorkbenchState, dock: &mut DockState<DockTab>) {
    ui.menu_button("Window", |ui| {
        for tab in DockTab::ALL {
            if tab == DockTab::Canvas {
                continue;
            }
            let mut open = dock.find_tab(&tab).is_some();
            if ui.checkbox(&mut open, tab.title()).changed() {
                toggle_dock_tab(dock, tab);
            }
        }
        ui.separator();
        if item(ui, "Reset Panel Layout", "", true) {
            *dock = default_dock_state();
            state.reset_dock_requested = false;
        }
    });
}

fn help_menu(ui: &mut Ui, state: &mut WorkbenchState) {
    ui.menu_button("Help", |ui| {
        ui.label(RichText::new("RustROAD P&R Workbench").strong());
        ui.label(format!("{} K  command palette", cmd_prefix()));
        ui.label("F fit · G grid · R ruler · M macro drag · B blockage · T theme");
        ui.label("1..4 heatmaps · 5 heatmap off · [ / ] view history");
        ui.label(format!(
            "{} Z / {} Shift Z undo / redo",
            cmd_prefix(),
            cmd_prefix()
        ));
        ui.label(format!(
            "{} L send selection (rusteda.focus.v1)",
            cmd_prefix()
        ));
        ui.separator();
        ui.label(format!("Focus bus: {}", state.focus_bus.display()));
    });
}
