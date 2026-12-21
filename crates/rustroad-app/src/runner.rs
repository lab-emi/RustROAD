// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `winit 0.30` event loop + `wgpu 30` swapchain + zero-copy `egui-wgpu 0.37` host, plus the
//! headless frame drivers used by tests and CI.
//!
//! The canvas is rendered by [`GpuSceneRenderer`] (sharing the window's device and queue) into
//! an offscreen `Rgba8Unorm` texture that `egui` samples directly — no CPU readback. The loop
//! idles in `ControlFlow::Wait`: background loads, jobs and the `--watch` / `--watch-focus`
//! poller wake it through an [`EventLoopProxy`] only when something actually changed.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use egui::TextureId;
use egui_dock::DockState;
use rustroad_render::GpuSceneRenderer;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::panels::{
    DockTab, ViewportBridge, all_tabs_visible_dock_state, default_dock_state, draw_workbench_ui,
};
use crate::state::{AppAction, LaunchConfig, WorkbenchState, probe_head_lockless};
use crate::theme::{apply_theme, ui_colors};

/// Logical window size of headless frames.
pub const HEADLESS_WINDOW_POINTS: [f32; 2] = [1600.0, 1000.0];
/// Pixels per point of headless frames.
pub const HEADLESS_PIXELS_PER_POINT: f32 = 1.0;
/// Interval of the background `--watch` / `--watch-focus` probe thread.
pub const EXTERNAL_POLL_INTERVAL: Duration = Duration::from_millis(400);
/// A repaint requested sooner than this counts as "not idle".
pub const IDLE_REPAINT_THRESHOLD: Duration = Duration::from_secs(10);
/// Virtual time between headless passes (lets fade / scroll-bar animations finish, as if the
/// user paused between frames).
const HEADLESS_PASS_SECONDS: f64 = 0.25;
/// Maximum headless passes while waiting for the UI to settle.
const MAX_HEADLESS_PASSES: usize = 10;
/// Minimum headless passes (window sizing + paint).
const MIN_HEADLESS_PASSES: usize = 3;

/// Wake-up events delivered to the `winit` loop.
#[derive(Debug, Clone, Copy)]
enum UserEvent {
    /// Background work finished or an external file changed.
    Wake,
    /// Host actions (dialogs) are queued.
    DrainActions,
}

// ---------------------------------------------------------------------------------------------
// External change poller (`--watch` HEAD + `--watch-focus` file)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PollTargets {
    head_of: Option<PathBuf>,
    focus: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PollSignature {
    head: Option<String>,
    focus: Option<(Option<SystemTime>, u64)>,
}

fn poll_signature(t: &PollTargets) -> PollSignature {
    PollSignature {
        head: t.head_of.as_deref().and_then(probe_head_lockless),
        focus: t.focus.as_deref().and_then(|p: &Path| {
            std::fs::metadata(p)
                .ok()
                .map(|m| (m.modified().ok(), m.len()))
        }),
    }
}

/// Lock-free (workspace-wise) poller: probes `HEAD` (≤32-byte read, no workspace lock) and the
/// focus file's metadata, and wakes the event loop only when either changed.
struct ExternalPoller {
    targets: Arc<Mutex<PollTargets>>,
    stop: Arc<AtomicBool>,
}

impl ExternalPoller {
    fn spawn(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let targets = Arc::new(Mutex::new(PollTargets::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (t, s) = (Arc::clone(&targets), Arc::clone(&stop));
        let _ = std::thread::Builder::new()
            .name("rustroad-external-poller".to_owned())
            .spawn(move || {
                let mut last: Option<(PollTargets, PollSignature)> = None;
                while !s.load(Ordering::Relaxed) {
                    std::thread::sleep(EXTERNAL_POLL_INTERVAL);
                    let targets = t.lock().map(|g| g.clone()).unwrap_or_default();
                    if targets == PollTargets::default() {
                        last = None;
                        continue;
                    }
                    let sig = poll_signature(&targets);
                    match &last {
                        Some((lt, ls)) if *lt == targets && *ls != sig => wake(),
                        _ => {}
                    }
                    last = Some((targets, sig));
                }
            });
        Self { targets, stop }
    }

    fn update(&self, state: &WorkbenchState) {
        let next = PollTargets {
            head_of: state.workspace.clone().filter(|_| state.watch.enabled),
            focus: state.focus_watcher.as_ref().map(|w| w.path().to_path_buf()),
        };
        if let Ok(mut g) = self.targets.lock()
            && *g != next
        {
            *g = next;
        }
    }
}

impl Drop for ExternalPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------------------------
// GPU window
// ---------------------------------------------------------------------------------------------

struct OffscreenTarget {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    tex_id: TextureId,
    width: u32,
    height: u32,
}

struct GpuWindowState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    scene_renderer: GpuSceneRenderer,
    uploaded_generation: Option<u64>,
    egui_ctx: egui::Context,
    egui_winit: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    canvas: Option<OffscreenTarget>,
    gpu_label: String,
}

impl GpuWindowState {
    fn new(window: Arc<Window>, theme: rustroad_render::RenderTheme) -> Result<Self, String> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("GPU_UNAVAILABLE: create_surface failed: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("GPU_UNAVAILABLE: no compatible adapter: {e}"))?;
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rustroad-app-device"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))
        .map_err(|e| format!("GPU_UNAVAILABLE: request_device failed: {e}"))?;
        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let caps = surface.get_capabilities(&adapter);
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| "GPU_UNAVAILABLE: surface reports no formats".to_owned())?;
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &surface_config);

        let backend = format!("{:?}", info.backend);
        let gpu_label = format!("{} ({backend})", info.name);
        let scene_renderer = GpuSceneRenderer::from_external(
            Arc::clone(&device),
            Arc::clone(&queue),
            wgpu::TextureFormat::Rgba8Unorm,
            info.name,
            backend,
        );

        let egui_ctx = egui::Context::default();
        apply_theme(&egui_ctx, theme);
        let egui_winit = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(
            &device,
            surface_format,
            egui_wgpu::RendererOptions::default(),
        );
        Ok(Self {
            window,
            surface,
            surface_config,
            device,
            queue,
            scene_renderer,
            uploaded_generation: None,
            egui_ctx,
            egui_winit,
            egui_renderer,
            canvas: None,
            gpu_label,
        })
    }

    /// (Re)create the offscreen canvas texture at `w x h`; returns `true` when it changed.
    fn ensure_canvas(&mut self, w: u32, h: u32) -> bool {
        let (w, h) = (w.clamp(1, 16_384), h.clamp(1, 16_384));
        if self
            .canvas
            .as_ref()
            .is_some_and(|c| c.width == w && c.height == h)
        {
            return false;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rustroad-canvas-offscreen"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let tex_id = match self.canvas.take() {
            Some(old) => {
                self.egui_renderer.update_egui_texture_from_wgpu_texture(
                    &self.device,
                    &view,
                    wgpu::FilterMode::Nearest,
                    old.tex_id,
                );
                old.tex_id
            }
            None => self.egui_renderer.register_native_texture(
                &self.device,
                &view,
                wgpu::FilterMode::Nearest,
            ),
        };
        self.canvas = Some(OffscreenTarget {
            _texture: texture,
            view,
            tex_id,
            width: w,
            height: h,
        });
        true
    }

    fn resize_surface(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    /// One frame: `egui` pass, offscreen canvas render (same submit, zero latency), present.
    /// Returns `true` when another frame is needed right away.
    fn render_frame(
        &mut self,
        state: &mut WorkbenchState,
        dock: &mut DockState<DockTab>,
        bridge: &mut ViewportBridge,
    ) -> bool {
        // The texture id is stable across resizes, so the panels can reference it before the
        // canvas is (re)rendered below.
        bridge.canvas_tex_id = state
            .scene
            .as_ref()
            .and(self.canvas.as_ref())
            .map(|c| c.tex_id);
        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let mut full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            draw_workbench_ui(ui, state, dock, bridge);
        });
        if bridge.theme_changed || state.theme_dirty {
            apply_theme(&self.egui_ctx, state.theme);
            bridge.theme_changed = false;
            state.theme_dirty = false;
        }
        self.egui_winit.handle_platform_output(
            &self.window,
            std::mem::take(&mut full_output.platform_output),
        );

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustroad-frame-encoder"),
            });

        // Canvas: upload geometry on scene change, render when dirty.
        let mut canvas_ready = false;
        if let Some(scene) = state.scene.as_ref() {
            let [dw, dh] = bridge.desired_canvas_px;
            if dw > 0 && dh > 0 && self.ensure_canvas(dw, dh) {
                state.viewport_dirty = true;
            }
            if self.uploaded_generation != Some(state.scene_generation) {
                let ms = self.scene_renderer.upload_scene(scene);
                self.uploaded_generation = Some(state.scene_generation);
                state.viewport_dirty = true;
                if ms > 50.0 {
                    state.status_message = format!(
                        "Uploaded {} cells to {} in {ms:.0} ms",
                        scene.cells.len(),
                        self.gpu_label
                    );
                }
            }
            if let Some(target) = self.canvas.as_ref() {
                if state.viewport_dirty {
                    let _stats = self.scene_renderer.render_to_view(
                        &mut encoder,
                        &target.view,
                        target.width,
                        target.height,
                        &state.camera,
                        &state.vis,
                        state.theme,
                    );
                    bridge.canvas_camera = Some(state.camera);
                    bridge.canvas_tex_size = [target.width, target.height];
                    state.viewport_dirty = false;
                }
                canvas_ready = true;
            }
        } else {
            bridge.canvas_camera = None;
        }
        // A canvas that appeared this frame was drawn as a vector preview; repaint once more.
        let canvas_appeared = canvas_ready && bridge.canvas_tex_id.is_none();

        let wants_repaint = frame_needs_repaint(&full_output);
        let paint_jobs = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        for (id, deltas) in &full_output.textures_delta.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let textures_to_free = std::mem::take(&mut full_output.textures_delta.free);

        let surface_tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.surface_config);
                self.queue.submit(std::iter::once(encoder.finish()));
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return true;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                self.queue.submit(std::iter::once(encoder.finish()));
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return false;
            }
        };
        let surface_view = surface_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: full_output.pixels_per_point,
        };
        let extra = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen,
        );
        let bg = ui_colors(state.theme).canvas;
        {
            let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustroad-egui-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &surface_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(bg.r()) / 255.0,
                            g: f64::from(bg.g()) / 255.0,
                            b: f64::from(bg.b()) / 255.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut rpass = rpass.forget_lifetime();
            self.egui_renderer.render(&mut rpass, &paint_jobs, &screen);
        }
        self.queue
            .submit(extra.into_iter().chain(std::iter::once(encoder.finish())));
        self.queue.present(surface_tex);
        for id in &textures_to_free {
            self.egui_renderer.free_texture(id);
        }
        canvas_appeared || state.viewport_dirty || wants_repaint
    }
}

// ---------------------------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------------------------

struct WorkbenchApp {
    state: WorkbenchState,
    dock: DockState<DockTab>,
    bridge: ViewportBridge,
    gpu: Option<GpuWindowState>,
    proxy: EventLoopProxy<UserEvent>,
    poller: ExternalPoller,
    init_error: Option<String>,
    title: String,
}

fn window_title(state: &WorkbenchState) -> String {
    match (&state.scene, &state.active_rev) {
        (Some(s), Some(rev)) => {
            let dirty = if state
                .editor
                .as_ref()
                .is_some_and(crate::editor::FloorplanEditor::is_dirty)
            {
                " •"
            } else {
                ""
            };
            format!(
                "RustROAD — {} @ {rev} [{}]{dirty}",
                s.design_name,
                s.stage.short_label()
            )
        }
        (Some(s), None) => format!("RustROAD — {}", s.design_name),
        _ => "RustROAD Workbench".to_owned(),
    }
}

impl WorkbenchApp {
    fn dialog(&self, title: &str) -> rfd::FileDialog {
        let mut dlg = rfd::FileDialog::new().set_title(title);
        let dir = self
            .state
            .workspace
            .clone()
            .or_else(|| std::env::current_dir().ok());
        if let Some(d) = dir {
            dlg = dlg.set_directory(d);
        }
        if let Some(gpu) = &self.gpu {
            dlg = dlg.set_parent(gpu.window.as_ref());
        }
        dlg
    }

    fn export_stem(&self) -> String {
        let design = self
            .state
            .scene
            .as_ref()
            .map_or("rustroad", |s| s.design_name.as_str());
        match &self.state.active_rev {
            Some(r) => format!("{design}_{r}"),
            None => design.to_owned(),
        }
    }

    fn save_path(&self, title: &str, filter: &str, ext: &str, name: &str) -> Option<PathBuf> {
        self.dialog(title)
            .add_filter(filter, &[ext])
            .set_file_name(name)
            .save_file()
    }

    fn handle_actions(&mut self, event_loop: &ActiveEventLoop) {
        for action in self.bridge.take_actions() {
            let result: Result<(), String> = match action {
                AppAction::OpenWorkspaceDialog => {
                    match self.dialog("Open RustROAD Workspace").pick_folder() {
                        Some(ws) => self.state.open_workspace(ws),
                        None => Ok(()),
                    }
                }
                AppAction::OpenDefDialog => {
                    let def = self
                        .dialog("Open DEF")
                        .add_filter("DEF", &["def"])
                        .add_filter("All Files", &["*"])
                        .pick_file();
                    match def {
                        Some(def) => {
                            let lefs = self
                                .dialog("Select LEF files (tech + cells + macros)")
                                .add_filter("LEF", &["lef", "tlef"])
                                .pick_files()
                                .unwrap_or_default();
                            self.state.open_def(&def, &lefs)
                        }
                        None => Ok(()),
                    }
                }
                AppAction::WatchFocusDialog => {
                    if let Some(p) = self
                        .dialog("Watch rusteda.focus.v1 file")
                        .add_filter("JSON", &["json"])
                        .pick_file()
                    {
                        self.state.set_focus_watch(Some(p));
                    }
                    Ok(())
                }
                AppAction::ExportPngDialog => {
                    let name = format!("{}.png", self.export_stem());
                    match self.save_path("Export View (.png)", "PNG Image", "png", &name) {
                        Some(p) => self.state.export_png(&p).map(|_| ()),
                        None => Ok(()),
                    }
                }
                AppAction::ExportSvgDialog => {
                    let name = format!("{}.svg", self.export_stem());
                    match self.save_path("Export View (.svg)", "SVG Image", "svg", &name) {
                        Some(p) => self.state.export_svg(&p),
                        None => Ok(()),
                    }
                }
                AppAction::ExportFloorplanDialog => {
                    match self.save_path(
                        "Export floorplan.json",
                        "Floorplan JSON",
                        "json",
                        "floorplan.json",
                    ) {
                        Some(p) => self.state.export_floorplan(&p),
                        None => Ok(()),
                    }
                }
                AppAction::ExportPinConstraintsDialog => {
                    match self.save_path(
                        "Export pin_constraints.json",
                        "Pin constraints JSON",
                        "json",
                        "pin_constraints.json",
                    ) {
                        Some(p) => self.state.export_pin_constraints(&p),
                        None => Ok(()),
                    }
                }
                AppAction::ExportBlockagesDialog => {
                    match self.save_path(
                        "Export blockages.json",
                        "Blockages JSON",
                        "json",
                        "blockages.json",
                    ) {
                        Some(p) => self.state.export_blockages(&p),
                        None => Ok(()),
                    }
                }
                AppAction::Quit => {
                    event_loop.exit();
                    return;
                }
            };
            if let Err(e) = result {
                self.state.status_message = e;
            }
        }
        self.request_redraw();
    }

    fn request_redraw(&mut self) {
        self.poller.update(&self.state);
        if let Some(gpu) = &self.gpu {
            let title = window_title(&self.state);
            if title != self.title {
                gpu.window.set_title(&title);
                self.title = title;
            }
            gpu.window.request_redraw();
        }
    }
}

/// Events egui must not see: the runner owns pinch-zoom (anchored at the canvas cursor) and
/// redraw requests.
fn forward_to_egui(event: &WindowEvent) -> bool {
    !matches!(
        event,
        WindowEvent::RedrawRequested | WindowEvent::PinchGesture { .. }
    )
}

impl ApplicationHandler<UserEvent> for WorkbenchApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title(window_title(&self.state))
            .with_inner_size(LogicalSize::new(1600.0, 1000.0))
            .with_min_inner_size(LogicalSize::new(900.0, 600.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.init_error = Some(format!("GUI_INIT: window creation failed: {e}"));
                event_loop.exit();
                return;
            }
        };
        match GpuWindowState::new(window, self.state.theme) {
            Ok(gpu) => {
                self.state.status_message =
                    format!("{} · {}", self.state.status_message, gpu.gpu_label);
                self.gpu = Some(gpu);
                self.request_redraw();
            }
            Err(e) => {
                self.init_error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => {
                if self.state.poll_background() {
                    self.request_redraw();
                }
            }
            UserEvent::DrainActions => self.handle_actions(event_loop),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        if forward_to_egui(&event) {
            let resp = gpu.egui_winit.on_window_event(&gpu.window, &event);
            if resp.repaint {
                gpu.window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                gpu.resize_surface(size.width, size.height);
                self.state.viewport_dirty = true;
                gpu.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let s = gpu.window.inner_size();
                gpu.resize_surface(s.width, s.height);
                self.state.viewport_dirty = true;
                gpu.window.request_redraw();
            }
            WindowEvent::PinchGesture { delta, .. } => {
                let [w, h] = self.state.viewport_px;
                let [x, y] = self
                    .bridge
                    .last_canvas_cursor_px
                    .unwrap_or([w * 0.5, h * 0.5]);
                let factor = delta.clamp(-0.5, 0.5).exp();
                self.state.zoom_at_px(factor, x, y);
                gpu.window.request_redraw();
            }
            WindowEvent::DroppedFile(path) => {
                let r = if path.is_dir() {
                    self.state.open_workspace(path)
                } else if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("def"))
                {
                    self.state.open_def(&path, &[])
                } else {
                    Err(format!("Unsupported drop: {}", path.display()))
                };
                if let Err(e) = r {
                    self.state.status_message = e;
                }
                gpu.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let _ = self.state.poll_background();
                let more = gpu.render_frame(&mut self.state, &mut self.dock, &mut self.bridge);
                if !self.bridge.pending_actions.is_empty() {
                    let _ = self.proxy.send_event(UserEvent::DrainActions);
                }
                let title = window_title(&self.state);
                if title != self.title {
                    gpu.window.set_title(&title);
                    self.title = title;
                }
                self.poller.update(&self.state);
                if more {
                    gpu.window.request_redraw();
                }
                // Strict idle: background threads wake the loop through the proxy.
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if self.state.poll_background() {
            self.request_redraw();
        }
    }
}

/// Launch the interactive workbench (`rustroad view`). Blocks until the window closes.
///
/// # Errors
/// Event-loop, window or GPU initialization failure (`GUI_INIT` / `GPU_UNAVAILABLE`).
pub fn run_app(config: LaunchConfig) -> Result<(), String> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("GUI_INIT: event loop creation failed: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let wake_proxy = proxy.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_proxy.send_event(UserEvent::Wake);
    });

    let mut state = WorkbenchState::new(config);
    state.async_loads = true;
    state.wake = Some(Arc::clone(&wake));
    state.jobs.set_wake(Some(Arc::clone(&wake)));
    let poller = ExternalPoller::spawn(wake);
    poller.update(&state);

    let mut app = WorkbenchApp {
        title: window_title(&state),
        state,
        dock: default_dock_state(),
        bridge: ViewportBridge::default(),
        gpu: None,
        proxy,
        poller,
        init_error: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("GUI_INIT: event loop failed: {e}"))?;
    app.state.jobs.cancel();
    match app.init_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// Headless drivers (tests, CI)
// ---------------------------------------------------------------------------------------------

fn headless_input(viewport: [f32; 2], time: f64) -> egui::RawInput {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(viewport[0].max(64.0), viewport[1].max(64.0)),
        )),
        time: Some(time),
        ..Default::default()
    };
    input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .native_pixels_per_point = Some(HEADLESS_PIXELS_PER_POINT);
    input
}

/// Does `output` request another frame soon (animation, pending sizing pass, ...)?
#[must_use]
pub fn frame_needs_repaint(output: &egui::FullOutput) -> bool {
    output
        .viewport_output
        .values()
        .any(|v| v.repaint_delay < IDLE_REPAINT_THRESHOLD)
}

/// Drive headless frames on one `egui` context until the UI settles (at least 3, at most 10
/// passes). `events` are injected into the first pass only. Returns the final output and its
/// tessellation.
pub fn drive_headless_frames(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
    viewport: [f32; 2],
    events: &[egui::Event],
) -> (egui::FullOutput, Vec<egui::ClippedPrimitive>) {
    let ctx = egui::Context::default();
    apply_theme(&ctx, state.theme);
    state.theme_dirty = false;
    let mut output = egui::FullOutput::default();
    for pass in 0..MAX_HEADLESS_PASSES {
        let mut input = headless_input(viewport, pass as f64 * HEADLESS_PASS_SECONDS);
        if pass == 0 {
            input.events = events.to_vec();
        }
        output = ctx.run_ui(input, |ui| draw_workbench_ui(ui, state, dock, bridge));
        output.textures_delta.clear();
        if bridge.theme_changed || state.theme_dirty {
            apply_theme(&ctx, state.theme);
            bridge.theme_changed = false;
            state.theme_dirty = false;
        }
        if pass + 1 >= MIN_HEADLESS_PASSES && !frame_needs_repaint(&output) {
            break;
        }
    }
    let primitives = ctx.tessellate(output.shapes.clone(), output.pixels_per_point);
    (output, primitives)
}

/// Run a complete headless workbench frame (no window, no GPU: the canvas falls back to the
/// vector preview) with `dock` at `viewport` logical points, and return the final `egui`
/// output.
pub fn drive_panels_frame_headless(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    viewport: [f32; 2],
) -> egui::FullOutput {
    let mut bridge = ViewportBridge::default();
    drive_headless_frames(state, dock, &mut bridge, viewport, &[]).0
}

/// Every painted text run of `shapes`, newline-separated.
#[must_use]
pub fn collect_painted_text(shapes: &[egui::epaint::ClippedShape]) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(t) => {
                out.push_str(t.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    for c in shapes {
        walk(&c.shape, &mut out);
    }
    out
}

/// Geometry / text statistics of a headless frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadlessFrameSummary {
    /// Clipped shapes.
    pub shape_count: usize,
    /// Tessellated primitives.
    pub primitive_count: usize,
    /// Mesh vertices.
    pub vertex_count: usize,
    /// All painted text.
    pub text: String,
    /// The frame still requests a repaint.
    pub needs_repaint: bool,
}

/// Summarize `output` / `primitives`.
#[must_use]
pub fn summarize_headless_frame(
    output: &egui::FullOutput,
    primitives: &[egui::ClippedPrimitive],
) -> HeadlessFrameSummary {
    let vertex_count = primitives
        .iter()
        .map(|p| match &p.primitive {
            egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
            egui::epaint::Primitive::Callback(_) => 0,
        })
        .sum();
    HeadlessFrameSummary {
        shape_count: output.shapes.len(),
        primitive_count: primitives.len(),
        vertex_count,
        text: collect_painted_text(&output.shapes),
        needs_repaint: frame_needs_repaint(output),
    }
}

/// Drive `dock` headlessly and summarize the settled frame.
pub fn drive_headless_summary(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    viewport: [f32; 2],
) -> HeadlessFrameSummary {
    let mut bridge = ViewportBridge::default();
    let (out, prims) = drive_headless_frames(state, dock, &mut bridge, viewport, &[]);
    summarize_headless_frame(&out, &prims)
}

/// Headless frame with every dock tab visible in its own leaf.
pub fn drive_all_tabs_headless(state: &mut WorkbenchState) -> HeadlessFrameSummary {
    let mut dock = all_tabs_visible_dock_state();
    drive_headless_summary(state, &mut dock, HEADLESS_WINDOW_POINTS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_and_redraw_are_not_forwarded_to_egui() {
        assert!(!forward_to_egui(&WindowEvent::RedrawRequested));
        assert!(forward_to_egui(&WindowEvent::CloseRequested));
        assert!(forward_to_egui(&WindowEvent::Focused(true)));
    }

    #[test]
    fn poll_signature_ignores_missing_targets() {
        let t = PollTargets {
            head_of: Some(std::env::temp_dir().join("rustroad-no-such-ws-for-poller")),
            focus: Some(std::env::temp_dir().join("rustroad-no-such-focus.json")),
        };
        assert_eq!(poll_signature(&t), PollSignature::default());
    }
}
