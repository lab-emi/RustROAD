// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Signal Forge v2 (dark) and Paper & Ink (light) `egui` themes for the `RustROAD` workbench.

#![deny(unsafe_code)]

use egui::{Color32, CornerRadius, Stroke, Style, Visuals};
use rustroad_render::RenderTheme;

/// Signal Forge v2 deep ink canvas `#0B121B`.
pub const SF_INK: Color32 = Color32::from_rgb(0x0B, 0x12, 0x1B);
/// Signal Forge v2 elevated panel `#121D2A`.
pub const SF_PANEL: Color32 = Color32::from_rgb(0x12, 0x1D, 0x2A);
/// Signal Forge v2 subtle surface `#172536`.
pub const SF_SURFACE: Color32 = Color32::from_rgb(0x17, 0x25, 0x36);
/// Signal Forge v2 border stroke `#273C4F`.
pub const SF_BORDER: Color32 = Color32::from_rgb(0x27, 0x3C, 0x4F);
/// Signal Forge v2 warm paper text `#F5F2EA`.
pub const SF_PAPER: Color32 = Color32::from_rgb(0xF5, 0xF2, 0xEA);
/// Signal Forge v2 primary copper accent `#F08A4B`.
pub const SF_COPPER: Color32 = Color32::from_rgb(0xF0, 0x8A, 0x4B);
/// Signal Forge v2 secondary mint accent `#4ADBC0`.
pub const SF_MINT: Color32 = Color32::from_rgb(0x4A, 0xDB, 0xC0);
/// Signal Forge v2 muted slate label `#9EB1C0`.
pub const SF_SLATE: Color32 = Color32::from_rgb(0x9E, 0xB1, 0xC0);
/// Signal Forge amber (ECO / pending-review banners).
pub const SF_AMBER: Color32 = Color32::from_rgb(0xF2, 0xB5, 0x44);
/// Signal Forge crimson (violations / errors).
pub const SF_CRIMSON: Color32 = Color32::from_rgb(0xF5, 0x4C, 0x4C);

/// Paper & Ink page background `#FAF8F2`.
pub const PI_PAGE: Color32 = Color32::from_rgb(0xFA, 0xF8, 0xF2);
/// Paper & Ink panel `#FFFFFF`.
pub const PI_PANEL: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
/// Paper & Ink subtle surface `#F1EEE5`.
pub const PI_SURFACE: Color32 = Color32::from_rgb(0xF1, 0xEE, 0xE5);
/// Paper & Ink border `#D6D3CB`.
pub const PI_BORDER: Color32 = Color32::from_rgb(0xD6, 0xD3, 0xCB);
/// Paper & Ink ink text `#1F2937`.
pub const PI_INK: Color32 = Color32::from_rgb(0x1F, 0x29, 0x37);
/// Paper & Ink teal accent `#0F766E`.
pub const PI_TEAL: Color32 = Color32::from_rgb(0x0F, 0x76, 0x6E);
/// Paper & Ink amber accent `#D97706`.
pub const PI_AMBER: Color32 = Color32::from_rgb(0xD9, 0x77, 0x06);
/// Paper & Ink muted label `#6B7280`.
pub const PI_MUTED: Color32 = Color32::from_rgb(0x6B, 0x72, 0x80);
/// Paper & Ink crimson `#B91C1C`.
pub const PI_CRIMSON: Color32 = Color32::from_rgb(0xB9, 0x1C, 0x1C);

/// Semantic UI colors of one theme, shared by every panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiColors {
    /// Canvas / page background.
    pub canvas: Color32,
    /// Panel fill.
    pub panel: Color32,
    /// Subtle surface (badges, inactive widgets).
    pub surface: Color32,
    /// Hairline border.
    pub border: Color32,
    /// Primary text.
    pub text: Color32,
    /// Muted text.
    pub muted: Color32,
    /// Primary accent (selection, active tool).
    pub accent: Color32,
    /// Secondary accent (good / routed / OK).
    pub accent2: Color32,
    /// Warning accent.
    pub warn: Color32,
    /// Error accent.
    pub error: Color32,
}

/// Semantic UI colors for `theme`.
#[must_use]
pub const fn ui_colors(theme: RenderTheme) -> UiColors {
    match theme {
        RenderTheme::SignalForgeDark => UiColors {
            canvas: SF_INK,
            panel: SF_PANEL,
            surface: SF_SURFACE,
            border: SF_BORDER,
            text: SF_PAPER,
            muted: SF_SLATE,
            accent: SF_COPPER,
            accent2: SF_MINT,
            warn: SF_AMBER,
            error: SF_CRIMSON,
        },
        RenderTheme::PaperLight => UiColors {
            canvas: PI_PAGE,
            panel: PI_PANEL,
            surface: PI_SURFACE,
            border: PI_BORDER,
            text: PI_INK,
            muted: PI_MUTED,
            accent: PI_AMBER,
            accent2: PI_TEAL,
            warn: PI_AMBER,
            error: PI_CRIMSON,
        },
    }
}

/// Convert a renderer RGBA tuple into an `egui` color (unmultiplied alpha).
#[must_use]
pub fn rgba(c: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
}

/// Is `theme` a dark theme?
#[must_use]
pub const fn is_dark(theme: RenderTheme) -> bool {
    matches!(theme, RenderTheme::SignalForgeDark)
}

/// Applies the Signal Forge v2 dark or Paper & Ink light CAD theme to `ctx`.
///
/// Text-cursor blinking is disabled so a focused search box never forces periodic repaints
/// (the workbench idles at `ControlFlow::Wait`).
pub fn apply_theme(ctx: &egui::Context, theme: RenderTheme) {
    let c = ui_colors(theme);
    let dark = is_dark(theme);
    let mut style = Style::default();
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.window_margin = egui::Margin::same(8);
    style.spacing.button_padding = egui::vec2(7.0, 3.0);

    let mut visuals = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.panel_fill = c.panel;
    visuals.window_fill = c.panel;
    visuals.extreme_bg_color = if dark { SF_INK } else { PI_PANEL };
    visuals.faint_bg_color = c.surface;
    visuals.code_bg_color = c.surface;
    visuals.override_text_color = Some(c.text);
    visuals.hyperlink_color = c.accent2;
    visuals.warn_fg_color = c.warn;
    visuals.error_fg_color = c.error;
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(
        c.accent.r(),
        c.accent.g(),
        c.accent.b(),
        if dark { 64 } else { 72 },
    );
    visuals.selection.stroke = Stroke::new(1.0, c.accent);
    visuals.text_cursor.blink = false;
    visuals.text_cursor.stroke = Stroke::new(2.0, c.accent2);
    visuals.window_stroke = Stroke::new(1.0, c.border);

    let hovered = if dark {
        Color32::from_rgb(0x1E, 0x31, 0x46)
    } else {
        Color32::from_rgb(0xEC, 0xE7, 0xDA)
    };
    let active = if dark {
        Color32::from_rgb(0x28, 0x41, 0x5B)
    } else {
        Color32::from_rgb(0xE2, 0xDC, 0xCC)
    };
    let w = &mut visuals.widgets;
    w.noninteractive.bg_fill = c.panel;
    w.noninteractive.weak_bg_fill = c.panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0, c.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, c.muted);
    w.noninteractive.corner_radius = CornerRadius::same(4);
    w.inactive.bg_fill = c.surface;
    w.inactive.weak_bg_fill = c.surface;
    w.inactive.bg_stroke = Stroke::new(1.0, c.border);
    w.inactive.fg_stroke = Stroke::new(1.0, c.text);
    w.inactive.corner_radius = CornerRadius::same(4);
    w.hovered.bg_fill = hovered;
    w.hovered.weak_bg_fill = hovered;
    w.hovered.bg_stroke = Stroke::new(1.0, c.accent);
    w.hovered.fg_stroke = Stroke::new(1.0, c.text);
    w.hovered.corner_radius = CornerRadius::same(4);
    w.active.bg_fill = active;
    w.active.weak_bg_fill = active;
    w.active.bg_stroke = Stroke::new(1.2, c.accent2);
    w.active.fg_stroke = Stroke::new(1.0, c.text);
    w.active.corner_radius = CornerRadius::same(4);
    w.open.bg_fill = active;
    w.open.weak_bg_fill = active;

    style.visuals = visuals;
    let egui_theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_style_of(egui_theme, style);
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

/// Builds a matching `egui_dock::Style` from the active `egui::Style`.
#[must_use]
pub fn dock_style(egui_style: &Style, theme: RenderTheme) -> egui_dock::Style {
    let c = ui_colors(theme);
    let mut style = egui_dock::Style::from_egui(egui_style);
    style.dock_area_padding = Some(egui::Margin::same(2));
    style.tab_bar.bg_fill = c.canvas;
    style.tab_bar.hline_color = c.border;
    style.tab.active.bg_fill = c.panel;
    style.tab.active.text_color = c.text;
    style.tab.active.outline_color = c.border;
    style.tab.focused.bg_fill = c.panel;
    style.tab.focused.text_color = c.accent;
    style.tab.focused.outline_color = c.accent;
    style.tab.inactive.bg_fill = c.canvas;
    style.tab.inactive.text_color = c.muted;
    style.tab.tab_body.bg_fill = c.panel;
    style.tab.tab_body.stroke = Stroke::new(1.0, c.border);
    style.separator.color_idle = c.border;
    style.separator.color_hovered = c.accent;
    style.separator.color_dragged = c.accent2;
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_match_signal_forge_and_paper_ink_specs() {
        let dark = ui_colors(RenderTheme::SignalForgeDark);
        assert_eq!(dark.canvas, Color32::from_rgb(0x0B, 0x12, 0x1B));
        assert_eq!(dark.panel, Color32::from_rgb(0x12, 0x1D, 0x2A));
        assert_eq!(dark.border, Color32::from_rgb(0x27, 0x3C, 0x4F));
        assert_eq!(dark.text, Color32::from_rgb(0xF5, 0xF2, 0xEA));
        assert_eq!(dark.accent, Color32::from_rgb(0xF0, 0x8A, 0x4B));
        assert_eq!(dark.accent2, Color32::from_rgb(0x4A, 0xDB, 0xC0));
        let light = ui_colors(RenderTheme::PaperLight);
        assert_eq!(light.canvas, Color32::from_rgb(0xFA, 0xF8, 0xF2));
        assert_eq!(light.panel, Color32::from_rgb(0xFF, 0xFF, 0xFF));
        assert_eq!(light.text, Color32::from_rgb(0x1F, 0x29, 0x37));
        assert_eq!(light.accent2, Color32::from_rgb(0x0F, 0x76, 0x6E));
        assert_eq!(light.accent, Color32::from_rgb(0xD9, 0x77, 0x06));
    }

    #[test]
    fn apply_theme_switches_egui_dark_mode() {
        let ctx = egui::Context::default();
        apply_theme(&ctx, RenderTheme::PaperLight);
        assert!(!ctx.global_style().visuals.dark_mode);
        apply_theme(&ctx, RenderTheme::SignalForgeDark);
        assert!(ctx.global_style().visuals.dark_mode);
    }
}
