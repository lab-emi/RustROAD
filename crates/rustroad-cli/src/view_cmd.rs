// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustroad view` (interactive workbench), `rustroad render` (headless PNG / SVG with a
//! `rusteda.v1` receipt) and `rustroad bench` (GPU frame-time benchmark).
//!
//! `render` works in every build (CPU rasterizer / SVG writer); `view` and `bench` need the
//! default `gui` feature and fail with `RROAD_GUI_DISABLED` (exit 2) in headless builds.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{Args, ValueEnum};
use rusteda_compute::device::DeviceChoice;
use rustroad_core::Limits;
use rustroad_render::{
    Camera2D, HeatmapKind, RenderStats, RenderTheme, RoadScene, VisibilityMask,
    attach_antenna_report_json, attach_ir_overlay_json, attach_pin_plan_json,
    attach_timing_report_json, compute_revision_delta, load_scene_from_def_lef,
    load_scene_from_workspace,
};
use serde_json::json;

use crate::{RunContext, emit};

type CmdResult = Result<(), Box<dyn std::error::Error>>;

/// Coded error of `view` / `bench` in builds without the `gui` feature.
#[cfg(any(not(feature = "gui"), test))]
const GUI_DISABLED: &str = "RROAD_GUI_DISABLED";
/// Largest `render` / `bench` extent per axis.
const MAX_EXTENT_PX: u32 = 16_384;
/// Fit margin (fraction of the die per side).
const FIT_MARGIN: f64 = 0.03;

/// Color theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum ThemeArg {
    /// Signal Forge v2 dark.
    #[default]
    #[value(alias = "dark", alias = "signal-forge")]
    SignalForgeDark,
    /// Paper & Ink light.
    #[value(alias = "light", alias = "paper")]
    PaperLight,
}

impl From<ThemeArg> for RenderTheme {
    fn from(t: ThemeArg) -> Self {
        match t {
            ThemeArg::SignalForgeDark => Self::SignalForgeDark,
            ThemeArg::PaperLight => Self::PaperLight,
        }
    }
}

/// Heatmap layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum HeatmapArg {
    /// No heatmap.
    #[default]
    None,
    /// Placement density.
    Density,
    /// Routing congestion.
    Congestion,
    /// IR drop (needs an IR overlay).
    Ir,
    /// EM utilization (needs an IR overlay).
    Em,
}

impl From<HeatmapArg> for HeatmapKind {
    fn from(h: HeatmapArg) -> Self {
        match h {
            HeatmapArg::None => Self::None,
            HeatmapArg::Density => Self::PlacementDensity,
            HeatmapArg::Congestion => Self::RoutingCongestion,
            HeatmapArg::Ir => Self::IrDrop,
            HeatmapArg::Em => Self::EmUtilization,
        }
    }
}

/// Vector overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum OverlayArg {
    /// Clock tree.
    Cts,
    /// Timing paths (needs `--timing`).
    Timing,
    /// Macro / IO flylines.
    Flylines,
    /// Pin-plan migration arrows (needs `--pin-plan`).
    PinPlan,
    /// Diagnostics markers.
    Diagnostics,
    /// Cross-revision displacement (needs `--diff-rev`).
    Delta,
}

/// Analysis JSON overlays attached to the scene.
#[derive(Args, Debug, Default, Clone)]
pub(crate) struct OverlayFiles {
    /// Timing report JSON (`rustroad resize` / STA path report).
    #[arg(long)]
    timing: Option<PathBuf>,
    /// IR-drop / EM overlay JSON (`rustroad ir-drop --overlay-out`).
    #[arg(long)]
    ir_overlay: Option<PathBuf>,
    /// Pin-plan report JSON (`rustroad pin-plan --out-report`).
    #[arg(long)]
    pin_plan: Option<PathBuf>,
    /// Antenna report JSON (`rustroad close-antenna`).
    #[arg(long)]
    antenna: Option<PathBuf>,
}

impl OverlayFiles {
    fn attach(&self, scene: &mut RoadScene) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(p) = &self.timing {
            attach_timing_report_json(scene, p)?;
        }
        if let Some(p) = &self.ir_overlay {
            attach_ir_overlay_json(scene, p)?;
        }
        if let Some(p) = &self.pin_plan {
            attach_pin_plan_json(scene, p)?;
        }
        if let Some(p) = &self.antenna {
            attach_antenna_report_json(scene, p)?;
        }
        Ok(())
    }
}

/// `rustroad view`.
#[derive(Args, Debug)]
pub(crate) struct ViewArgs {
    /// Revision to open (default: HEAD).
    #[arg(long)]
    rev: Option<String>,
    /// Standalone DEF to open instead of a workspace.
    #[arg(long, conflicts_with = "rev")]
    def: Option<PathBuf>,
    /// LEF files for `--def` (repeatable).
    #[arg(long = "lef", requires = "def")]
    lefs: Vec<PathBuf>,
    #[command(flatten)]
    overlays: OverlayFiles,
    /// Follow the workspace HEAD and reload when a new revision is published.
    #[arg(long)]
    watch: bool,
    /// Watch (and publish to) a `rusteda.focus.v1` cross-probe file.
    #[arg(long)]
    watch_focus: Option<PathBuf>,
    /// Color theme.
    #[arg(long, value_enum, default_value_t = ThemeArg::SignalForgeDark, ignore_case = true)]
    theme: ThemeArg,
}

/// `rustroad render`.
#[derive(Args, Debug)]
pub(crate) struct RenderArgs {
    /// Revision to render (default: HEAD).
    #[arg(long)]
    rev: Option<String>,
    /// Comparison revision: attaches the `diff-rev -> rev` displacement delta.
    #[arg(long)]
    diff_rev: Option<String>,
    /// Standalone DEF to render instead of a workspace.
    #[arg(long, conflicts_with_all = ["rev", "diff_rev"])]
    def: Option<PathBuf>,
    /// LEF files for `--def` (repeatable).
    #[arg(long = "lef", requires = "def")]
    lefs: Vec<PathBuf>,
    /// Output image (`.png` or `.svg`).
    #[arg(long)]
    out: PathBuf,
    /// Image width in pixels.
    #[arg(long, default_value_t = 2400)]
    width: u32,
    /// Image height in pixels.
    #[arg(long, default_value_t = 1600)]
    height: u32,
    /// Color theme.
    #[arg(long, value_enum, default_value_t = ThemeArg::SignalForgeDark, ignore_case = true)]
    theme: ThemeArg,
    /// Heatmap layer.
    #[arg(long, value_enum, default_value_t = HeatmapArg::None, ignore_case = true)]
    heatmap: HeatmapArg,
    /// Vector overlays (repeatable; default: diagnostics, plus delta with `--diff-rev`).
    #[arg(long = "overlay", value_enum, ignore_case = true)]
    overlays: Vec<OverlayArg>,
    #[command(flatten)]
    files: OverlayFiles,
    /// Emit the JSON receipt (same as `--format json`).
    #[arg(long)]
    json: bool,
}

/// `rustroad bench`.
#[derive(Args, Debug)]
pub(crate) struct BenchArgs {
    /// Workspace revision to benchmark (with `-w`; default: HEAD).
    #[arg(long)]
    rev: Option<String>,
    /// Synthetic stress-scene standard cells (used without `-w`).
    #[arg(long, default_value_t = 100_000)]
    synthetic_cells: usize,
    /// Synthetic stress-scene macros (used without `-w`).
    #[arg(long, default_value_t = 16)]
    synthetic_macros: usize,
    /// Synthetic scene seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Frames to time.
    #[arg(long, default_value_t = 600)]
    frames: usize,
    /// Frame width in pixels.
    #[arg(long, default_value_t = 3024)]
    width: u32,
    /// Frame height in pixels.
    #[arg(long, default_value_t = 1964)]
    height: u32,
    /// Color theme.
    #[arg(long, value_enum, default_value_t = ThemeArg::SignalForgeDark, ignore_case = true)]
    theme: ThemeArg,
    /// Emit the JSON receipt (same as `--format json`).
    #[arg(long)]
    json: bool,
}

#[cfg(any(not(feature = "gui"), test))]
fn gui_disabled(cmd: &str) -> Box<dyn std::error::Error> {
    format!(
        "{GUI_DISABLED}: `rustroad {cmd}` needs the `gui` feature (this is a headless build); \
         rebuild with default features or use `rustroad render`"
    )
    .into()
}

fn check_extent(width: u32, height: u32) -> Result<(), Box<dyn std::error::Error>> {
    if (1..=MAX_EXTENT_PX).contains(&width) && (1..=MAX_EXTENT_PX).contains(&height) {
        Ok(())
    } else {
        Err(format!("INVALID_ARGUMENT: extent must be 1..={MAX_EXTENT_PX} px per axis").into())
    }
}

fn load_scene(
    workspace: Option<&Path>,
    rev: Option<&str>,
    def: Option<&Path>,
    lefs: &[PathBuf],
    limits: &Limits,
) -> Result<RoadScene, Box<dyn std::error::Error>> {
    match (def, workspace) {
        (Some(def), _) => Ok(load_scene_from_def_lef(def, lefs)?),
        (None, Some(ws)) => Ok(load_scene_from_workspace(ws, rev, limits)?),
        (None, None) => Err("MISSING_WORKSPACE: pass -w <workspace> or --def <file.def>".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// view
// ---------------------------------------------------------------------------------------------

/// `rustroad view`.
///
/// # Errors
/// `RROAD_GUI_DISABLED` in headless builds; window / GPU initialization errors otherwise.
#[cfg(feature = "gui")]
pub(crate) fn run_view(
    args: ViewArgs,
    workspace: Option<&Path>,
    limits: &Limits,
    _ctx: RunContext,
) -> CmdResult {
    if workspace.is_some() && args.def.is_some() {
        return Err("INVALID_ARGUMENT: pass either -w <workspace> or --def, not both".into());
    }
    let config = rustroad_app::LaunchConfig {
        workspace: workspace.map(Path::to_path_buf),
        revision: args.rev,
        def_path: args.def,
        lef_paths: args.lefs,
        timing_json: args.overlays.timing,
        ir_overlay_json: args.overlays.ir_overlay,
        pin_plan_json: args.overlays.pin_plan,
        antenna_json: args.overlays.antenna,
        watch: args.watch,
        watch_focus: args.watch_focus,
        theme: args.theme.into(),
        limits: limits.clone(),
        rustroad_bin: std::env::current_exe().ok(),
    };
    rustroad_app::run_app(config).map_err(Into::into)
}

/// `rustroad view` (headless build).
///
/// # Errors
/// Always `RROAD_GUI_DISABLED`.
#[cfg(not(feature = "gui"))]
pub(crate) fn run_view(
    _args: ViewArgs,
    _workspace: Option<&Path>,
    _limits: &Limits,
    _ctx: RunContext,
) -> CmdResult {
    Err(gui_disabled("view"))
}

// ---------------------------------------------------------------------------------------------
// render
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageFormat {
    Png,
    Svg,
}

fn image_format(out: &Path) -> Result<ImageFormat, Box<dyn std::error::Error>> {
    match out
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Ok(ImageFormat::Png),
        Some("svg") => Ok(ImageFormat::Svg),
        _ => Err(format!(
            "INVALID_ARGUMENT: --out must end in .png or .svg (got {})",
            out.display()
        )
        .into()),
    }
}

fn render_visibility(scene: &RoadScene, args: &RenderArgs) -> VisibilityMask {
    let mut vis = VisibilityMask::default();
    vis.sync_to_scene(scene);
    vis.active_heatmap = args.heatmap.into();
    if !args.overlays.is_empty() {
        vis.show_cts = false;
        vis.show_timing_paths = false;
        vis.show_flylines = false;
        vis.show_pin_migrations = false;
        vis.show_diagnostics = false;
        vis.show_delta_vectors = false;
        vis.show_delta_changes = false;
    }
    for o in &args.overlays {
        match o {
            OverlayArg::Cts => vis.show_cts = true,
            OverlayArg::Timing => vis.show_timing_paths = true,
            OverlayArg::Flylines => vis.show_flylines = true,
            OverlayArg::PinPlan => vis.show_pin_migrations = true,
            OverlayArg::Diagnostics => vis.show_diagnostics = true,
            OverlayArg::Delta => {
                vis.show_delta_vectors = true;
                vis.show_delta_changes = true;
            }
        }
    }
    if args.overlays.is_empty() && scene.overlays.delta.is_some() {
        vis.show_delta_vectors = true;
        vis.show_delta_changes = true;
    }
    vis
}

#[cfg(feature = "gui")]
fn gpu_rgba(
    scene: &RoadScene,
    camera: &Camera2D,
    width: u32,
    height: u32,
    vis: &VisibilityMask,
    theme: RenderTheme,
) -> Result<(Vec<u8>, RenderStats), Box<dyn std::error::Error>> {
    let mut gpu = rustroad_render::GpuSceneRenderer::new_headless()?;
    gpu.upload_scene(scene);
    Ok(gpu.render_headless_rgba(scene, width, height, camera, vis, theme)?)
}

#[cfg(not(feature = "gui"))]
fn gpu_rgba(
    _scene: &RoadScene,
    _camera: &Camera2D,
    _width: u32,
    _height: u32,
    _vis: &VisibilityMask,
    _theme: RenderTheme,
) -> Result<(Vec<u8>, RenderStats), Box<dyn std::error::Error>> {
    Err(gui_disabled("render --device gpu"))
}

/// `rustroad render`.
///
/// # Errors
/// Workspace / DEF load, overlay attach, render or IO errors.
pub(crate) fn run_render(
    args: RenderArgs,
    workspace: Option<&Path>,
    limits: &Limits,
    ctx: RunContext,
) -> CmdResult {
    let start = Instant::now();
    check_extent(args.width, args.height)?;
    let format = image_format(&args.out)?;
    if workspace.is_some() && args.def.is_some() {
        return Err("INVALID_ARGUMENT: pass either -w <workspace> or --def, not both".into());
    }
    let mut scene = load_scene(
        workspace,
        args.rev.as_deref(),
        args.def.as_deref(),
        &args.lefs,
        limits,
    )?;
    args.files.attach(&mut scene)?;
    if let Some(diff) = args.diff_rev.as_deref() {
        let ws = workspace.ok_or("MISSING_WORKSPACE: --diff-rev needs -w <workspace>")?;
        let other = load_scene_from_workspace(ws, Some(diff), limits)?;
        scene.overlays.delta = Some(compute_revision_delta(&other, &scene));
    }
    let theme: RenderTheme = args.theme.into();
    let vis = render_visibility(&scene, &args);
    let camera = Camera2D::fit_rect(
        scene.scene_bounds(),
        args.width as f32,
        args.height as f32,
        FIT_MARGIN,
    );
    let (sha256, stats) = match format {
        ImageFormat::Svg => {
            let t0 = Instant::now();
            let svg =
                rustroad_render::render_svg(&scene, &camera, args.width, args.height, &vis, theme)?;
            if let Some(parent) = args.out.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&args.out, svg.as_bytes())?;
            let stats = RenderStats {
                backend: "svg".to_owned(),
                width: args.width,
                height: args.height,
                draw_cells: scene.cells.len(),
                draw_wires: scene.wires.len(),
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                ..RenderStats::default()
            };
            (
                format!("sha256:{}", rustroad_pyjson::sha256_hex(svg.as_bytes())),
                stats,
            )
        }
        ImageFormat::Png => {
            let (rgba, stats) = if matches!(ctx.device, DeviceChoice::Gpu | DeviceChoice::Metal) {
                gpu_rgba(&scene, &camera, args.width, args.height, &vis, theme)?
            } else {
                rustroad_render::render_cpu_rgba(
                    &scene,
                    &camera,
                    args.width,
                    args.height,
                    &vis,
                    theme,
                )?
            };
            let digest = rustroad_render::write_png(&args.out, &rgba, args.width, args.height)?;
            (digest, stats)
        }
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let receipt = json!({
        "schema": "rusteda.v1",
        "command": "render",
        "status": "ok",
        "design": scene.design_name,
        "revision": scene.revision,
        "stage": scene.stage.short_label(),
        "diff_rev": args.diff_rev,
        "out": args.out.display().to_string(),
        "format": match format { ImageFormat::Png => "png", ImageFormat::Svg => "svg" },
        "sha256": sha256,
        "backend": stats.backend,
        "width": args.width,
        "height": args.height,
        "theme": theme,
        "heatmap": vis.active_heatmap.label(),
        "elapsed_ms": elapsed_ms,
        "render_ms": stats.elapsed_ms,
        "draw_cells": stats.draw_cells,
        "draw_wires": stats.draw_wires,
        "draw_vias": stats.draw_vias,
        "draw_heatmap_tiles": stats.draw_heatmap_tiles,
    });
    if ctx.is_json(args.json) {
        emit(&receipt)
    } else {
        if !ctx.quiet {
            println!(
                "rendered {} @ {} -> {} ({}x{}, {}, {} cells, {} wires, {elapsed_ms:.1} ms) {sha256}",
                scene.design_name,
                scene.revision,
                args.out.display(),
                args.width,
                args.height,
                stats.backend,
                stats.draw_cells,
                stats.draw_wires,
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// bench
// ---------------------------------------------------------------------------------------------

/// `rustroad bench`.
///
/// # Errors
/// Scene load, GPU initialization or benchmark errors.
#[cfg(feature = "gui")]
pub(crate) fn run_bench(
    args: BenchArgs,
    workspace: Option<&Path>,
    limits: &Limits,
    ctx: RunContext,
) -> CmdResult {
    if ctx.device == DeviceChoice::Cpu {
        return Err(
            "INVALID_ARGUMENT: bench measures GPU frame times and cannot use --device cpu".into(),
        );
    }
    check_extent(args.width, args.height)?;
    if !(1..=1_000_000).contains(&args.frames) {
        return Err("INVALID_ARGUMENT: --frames must be 1..=1000000".into());
    }
    let start = Instant::now();
    let (scene, source) = match workspace {
        Some(ws) => (
            load_scene_from_workspace(ws, args.rev.as_deref(), limits)?,
            "workspace",
        ),
        None => {
            const MAX_SYNTHETIC_MACROS: usize = 65_536;
            let macro_limit = MAX_SYNTHETIC_MACROS.min(limits.max_cells);
            if args.synthetic_macros > macro_limit {
                return Err(format!(
                    "BUDGET_EXCEEDED: --synthetic-macros {} exceeds {macro_limit}",
                    args.synthetic_macros
                )
                .into());
            }
            if args.synthetic_cells > limits.max_cells - args.synthetic_macros {
                return Err(format!(
                    "BUDGET_EXCEEDED: --synthetic-cells {} plus --synthetic-macros {} exceeds --max-cells {}",
                    args.synthetic_cells, args.synthetic_macros, limits.max_cells
                )
                .into());
            }
            (
                rustroad_render::build_synthetic_stress_scene(
                    args.synthetic_cells,
                    args.synthetic_macros,
                    args.seed,
                ),
                "synthetic",
            )
        }
    };
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    let theme: RenderTheme = args.theme.into();
    let mut vis = VisibilityMask::default();
    vis.sync_to_scene(&scene);
    let mut gpu = rustroad_render::GpuSceneRenderer::new_headless()?;
    let report = gpu.bench_frames(&scene, args.width, args.height, args.frames, &vis, theme)?;
    if ctx.is_json(args.json) {
        emit(&json!({
            "schema": "rusteda.v1",
            "command": "bench",
            "status": "ok",
            "source": source,
            "seed": workspace.is_none().then_some(args.seed),
            "design": scene.design_name,
            "revision": scene.revision,
            "theme": theme,
            "load_ms": load_ms,
            "report": report,
        }))
    } else {
        if !ctx.quiet {
            println!(
                "RustROAD GPU bench ({source}: {} @ {})",
                scene.design_name, scene.revision
            );
            println!(
                "  adapter        {} ({})",
                report.adapter_name, report.backend
            );
            println!("  extent         {} x {} px", report.width, report.height);
            println!("  frames         {}", report.frames);
            println!(
                "  cells / wires  {} / {}",
                report.cell_count, report.wire_count
            );
            println!("  scene load     {load_ms:.1} ms");
            println!("  upload         {:.2} ms", report.upload_ms);
            println!(
                "  frame p50      {:.3} ms ({:.0} fps)",
                report.p50_ms, report.fps_p50
            );
            println!("  frame p95      {:.3} ms", report.p95_ms);
            println!("  frame mean     {:.3} ms", report.mean_ms);
            println!("  layer toggle   {:.3} ms", report.layer_toggle_ms);
        }
        Ok(())
    }
}

/// `rustroad bench` (headless build).
///
/// # Errors
/// Always `RROAD_GUI_DISABLED`.
#[cfg(not(feature = "gui"))]
pub(crate) fn run_bench(
    _args: BenchArgs,
    _workspace: Option<&Path>,
    _limits: &Limits,
    _ctx: RunContext,
) -> CmdResult {
    Err(gui_disabled("bench"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_follows_extension() {
        assert_eq!(
            image_format(Path::new("a/b.PNG")).ok(),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            image_format(Path::new("x.svg")).ok(),
            Some(ImageFormat::Svg)
        );
        assert!(image_format(Path::new("x.jpg")).is_err());
    }

    #[test]
    fn extents_are_bounded() {
        assert!(check_extent(2400, 1600).is_ok());
        assert!(check_extent(0, 10).is_err());
        assert!(check_extent(10, MAX_EXTENT_PX + 1).is_err());
    }

    #[test]
    fn gui_disabled_error_is_coded() {
        assert!(
            gui_disabled("view")
                .to_string()
                .starts_with("RROAD_GUI_DISABLED: ")
        );
    }
}
