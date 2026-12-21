// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Persistent-slab `wgpu` 30 GPU renderer for `RustROAD` (Metal / Vulkan / DX12).

#![deny(unsafe_code)]

use crate::scene::{Camera2D, RenderError, RenderStats, RenderTheme, RoadScene, VisibilityMask};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BenchReport {
    pub adapter_name: String,
    pub backend: String,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub cell_count: usize,
    pub wire_count: usize,
    pub upload_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub mean_ms: f64,
    pub fps_p50: f64,
    pub layer_toggle_ms: f64,
}

use crate::draw::{self, Annotations, Group, View};
use crate::overlays::AnalysisOverlays;
use crate::scene::{BlockageRect, center, union};
use rustroad_core::Rect;
use std::{collections::BTreeMap, ops::Range, sync::mpsc, time::Instant};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct RectInstance {
    xy: [f32; 4],
    dark: u32,
    light: u32,
    screen: u32,
    stroke: f32,
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    center: [f32; 2],
    size: [f32; 2],
    scale: f32,
    paper: u32,
    srgb: u32,
    pad: u32,
}
#[derive(Debug)]
struct Chunk {
    lod: bool,
    group: Group,
    bounds: Rect,
    range: Range<u32>,
}
#[derive(Debug)]
struct Batch {
    buffer: wgpu::Buffer,
    bind: wgpu::BindGroup,
}
#[derive(Debug)]
struct Slab {
    overview_scale: f64,
    origin: [i64; 2],
    die: Rect,
    core: Rect,
    cells: Vec<Rect>,
    nets: Vec<Option<Rect>>,
    macros: Vec<(Rect, bool)>,
    blockages: Vec<BlockageRect>,
    overlays: AnalysisOverlays,
    pages: Vec<(Batch, Vec<Chunk>)>,
}
#[derive(Debug)]
pub struct GpuSceneRenderer {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    format: wgpu::TextureFormat,
    adapter_name: String,
    backend_name: String,
    pipeline: wgpu::RenderPipeline,
    uniform: wgpu::Buffer,
    slab: Option<Slab>,
    dynamic: Vec<Batch>,
    previous_annotations: Vec<RectInstance>,
}
fn elapsed(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.
}
fn gpu_error(e: impl std::fmt::Display) -> RenderError {
    RenderError::GpuUnavailable(e.to_string())
}
impl GpuSceneRenderer {
    pub fn new_headless() -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(gpu_error)?;
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("RustROAD headless"),
            memory_hints: wgpu::MemoryHints::Performance,
            ..Default::default()
        }))
        .map_err(gpu_error)?;
        Ok(Self::from_external(
            Arc::new(device),
            Arc::new(queue),
            wgpu::TextureFormat::Rgba8Unorm,
            info.name,
            format!("{:?}", info.backend),
        ))
    }
    pub fn from_external(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        format: wgpu::TextureFormat,
        adapter_name: String,
        backend_name: String,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("RustROAD geometry"),
            source: wgpu::ShaderSource::Wgsl(include_str!("rect.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("RustROAD rectangles"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RustROAD camera"),
            size: size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device,
            queue,
            format,
            adapter_name,
            backend_name,
            pipeline,
            uniform,
            slab: None,
            dynamic: Vec::new(),
            previous_annotations: Vec::new(),
        }
    }
    pub fn device(&self) -> &Arc<wgpu::Device> {
        &self.device
    }
    pub fn queue(&self) -> &Arc<wgpu::Queue> {
        &self.queue
    }
    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }
    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    fn batch(&self, buffer: wgpu::Buffer) -> Batch {
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("RustROAD geometry"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffer.as_entire_binding(),
                },
            ],
        });
        Batch { buffer, bind }
    }
    fn capacity(&self) -> usize {
        let limits = self.device.limits();
        (limits.max_storage_buffer_binding_size as usize).min(limits.max_buffer_size as usize)
            / size_of::<RectInstance>()
    }
    fn page(&self, items: &[RectInstance]) -> Batch {
        self.batch(
            self.device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("RustROAD persistent geometry"),
                    contents: bytemuck::cast_slice(items),
                    usage: wgpu::BufferUsages::STORAGE,
                }),
        )
    }
    /// Store stable group ranges once. Partition into spatial chunks for zoomed
    /// views and coalesce adjacent visible ranges again at fit-all.
    pub fn upload_scene(&mut self, scene: &RoadScene) -> f64 {
        let start = Instant::now();
        let origin = center(scene.die_area);
        let mut groups = BTreeMap::<(Group, bool), Vec<(Rect, u32, u32)>>::new();
        draw::geometry(scene, |group, r, a, b| {
            groups.entry((group, false)).or_default().push((
                r,
                u32::from_le_bytes(a),
                u32::from_le_bytes(b),
            ))
        });
        let overview_scale = draw::overview_scale(scene);
        if overview_scale.is_finite() {
            draw::overview(scene, |group, r, a, b| {
                groups.entry((group, true)).or_default().push((
                    r,
                    u32::from_le_bytes(a),
                    u32::from_le_bytes(b),
                ))
            });
        }
        let mut pages = Vec::new();
        let mut data = Vec::new();
        let mut chunks = Vec::new();
        let capacity = self.capacity();
        let die = scene.die_area;
        let dx = ((die.ux - die.lx) / 32).max(1);
        let dy = ((die.uy - die.ly) / 32).max(1);
        for ((group, lod), mut items) in groups {
            // Preserve exact painter order for overlapping shapes with
            // different colors (notably clock and signal on the same layer).
            if items.len() > 8192
                && items
                    .iter()
                    .all(|item| item.1 == items[0].1 && item.2 == items[0].2)
            {
                items.sort_by_key(|(r, ..)| ((r.ly - die.ly) / dy, (r.lx - die.lx) / dx));
            }
            for chunk in items.chunks(capacity.min(512)) {
                if data.len() + chunk.len() > capacity {
                    pages.push((self.page(&data), std::mem::take(&mut chunks)));
                    data.clear();
                }
                let first = data.len() as u32;
                let mut bounds = chunk[0].0;
                for &(r, dark, light) in chunk {
                    bounds = union(bounds, r);
                    data.push(RectInstance {
                        xy: [
                            (r.lx - origin[0]) as f32,
                            (r.ly - origin[1]) as f32,
                            (r.ux - origin[0]) as f32,
                            (r.uy - origin[1]) as f32,
                        ],
                        dark,
                        light,
                        screen: 0,
                        stroke: 0.,
                    });
                }
                chunks.push(Chunk {
                    lod,
                    group,
                    bounds,
                    range: first..data.len() as u32,
                });
            }
        }
        if !data.is_empty() {
            pages.push((self.page(&data), chunks));
        }
        self.slab = Some(Slab {
            overview_scale,
            origin,
            die,
            core: scene.core_area,
            pages,
            macros: draw::macros(scene),
            cells: scene.cells.iter().map(|c| c.rect).collect(),
            nets: scene.nets.iter().map(|n| n.bbox).collect(),
            blockages: scene.blockages.clone(),
            overlays: scene.overlays.clone(),
        });
        elapsed(start)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_to_view(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        camera: &Camera2D,
        vis: &VisibilityMask,
        theme: RenderTheme,
    ) -> RenderStats {
        let start = Instant::now();
        let mut stats = RenderStats {
            backend: self.backend_name.clone(),
            width,
            height,
            ..Default::default()
        };
        let w = width as f32;
        let h = height as f32;
        let mut commands = Vec::<(Group, usize, Range<u32>)>::new();
        let mut page_count = 0;
        if let Some(s) = &self.slab {
            page_count = s.pages.len();
            let u = Uniforms {
                center: [
                    (camera.center_x_dbu - s.origin[0] as f64) as f32,
                    (camera.center_y_dbu - s.origin[1] as f64) as f32,
                ],
                size: [w, h],
                scale: camera.dbu_per_px.recip() as f32,
                paper: u32::from(theme == RenderTheme::PaperLight),
                srgb: u32::from(self.format.is_srgb()),
                pad: 0,
            };
            self.queue
                .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&u));
            let bounds = camera.visible_rect(w + 4., h + 4.);
            for (i, (_, chunks)) in s.pages.iter().enumerate() {
                for chunk in chunks {
                    let g = chunk.group;
                    if draw::has_overview(g) && chunk.lod != (camera.dbu_per_px >= s.overview_scale)
                    {
                        continue;
                    }
                    if !g.enabled(vis) || !rustroad_core::fixed::overlaps(chunk.bounds, bounds) {
                        continue;
                    }
                    g.count(&mut stats, chunk.range.len());
                    if let Some((prev, page, range)) = commands.last_mut()
                        && *prev == g
                        && *page == i
                        && range.end == chunk.range.start
                    {
                        range.end = chunk.range.end;
                    } else {
                        commands.push((g, i, chunk.range.clone()));
                    }
                }
            }
            let layers = draw::annotations(
                Annotations {
                    die: s.die,
                    core: s.core,
                    overlays: &s.overlays,
                    blockages: &s.blockages,
                    macros: &s.macros,
                    selected_cell: vis
                        .selected_cell
                        .and_then(|i| s.cells.get(i as usize).copied()),
                    selected_net: vis
                        .selected_net
                        .and_then(|i| s.nets.get(i as usize).copied().flatten()),
                },
                View { cam: camera, w, h },
                vis,
                theme,
            );
            let mut screen = Vec::new();
            let cap = self.capacity();
            for (g, items) in layers {
                g.count(&mut stats, items.len());
                let mut start = screen.len();
                screen.extend(items.iter().map(|p| RectInstance {
                    xy: p.xy,
                    dark: u32::from_le_bytes(p.color),
                    light: u32::from_le_bytes(p.color),
                    screen: 1,
                    stroke: p.stroke,
                }));
                while start < screen.len() {
                    let page = start / cap;
                    let end = screen.len().min((page + 1) * cap);
                    commands.push((
                        g,
                        page_count + page,
                        (start % cap) as u32..(end - page * cap) as u32,
                    ));
                    start = end;
                }
            }
            // Pan and zoom can move annotations. A role or layer toggle at a
            // stationary camera normally changes only the visible draw ranges.
            if screen != self.previous_annotations {
                for (i, chunk) in screen.chunks(cap).enumerate() {
                    if self
                        .dynamic
                        .get(i)
                        .is_none_or(|b| b.buffer.size() < std::mem::size_of_val(chunk) as u64)
                    {
                        let size = (chunk.len().next_power_of_two().min(cap)
                            * size_of::<RectInstance>()) as u64;
                        let batch =
                            self.batch(self.device.create_buffer(&wgpu::BufferDescriptor {
                                label: Some("RustROAD annotations"),
                                size,
                                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                                mapped_at_creation: false,
                            }));
                        if i == self.dynamic.len() {
                            self.dynamic.push(batch);
                        } else {
                            self.dynamic[i] = batch;
                        }
                    }
                    self.queue.write_buffer(
                        &self.dynamic[i].buffer,
                        0,
                        bytemuck::cast_slice(chunk),
                    );
                }
                self.previous_annotations = screen;
            }
            commands.sort_by_key(|(g, ..)| *g);
        }
        let [r, g, b, _] = theme.palette().bg.map(|k| {
            let v = f64::from(k) / 255.;
            if !self.format.is_srgb() {
                v
            } else if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("RustROAD scene"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a: 1. }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        if let Some(s) = &self.slab {
            let mut last = None;
            for (_, page, range) in commands {
                if last != Some(page) {
                    let batch = if page < page_count {
                        &s.pages[page].0
                    } else {
                        &self.dynamic[page - page_count]
                    };
                    pass.set_bind_group(0, &batch.bind, &[]);
                    last = Some(page);
                }
                pass.draw(0..4, range);
            }
        }
        drop(pass);
        stats.elapsed_ms = elapsed(start);
        stats
    }
    fn target(&self, width: u32, height: u32) -> Result<wgpu::Texture, RenderError> {
        draw::validate(width, height, &Camera2D::default())?;
        if width.max(height) > self.device.limits().max_texture_dimension_2d {
            return Err(RenderError::Budget("GPU texture extent".into()));
        }
        Ok(self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RustROAD headless"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        }))
    }
    fn wait(&self, id: wgpu::SubmissionIndex) -> Result<(), RenderError> {
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(id),
                timeout: None,
            })
            .map_err(gpu_error)?;
        Ok(())
    }
    pub fn render_headless_rgba(
        &mut self,
        scene: &RoadScene,
        width: u32,
        height: u32,
        camera: &Camera2D,
        vis: &VisibilityMask,
        theme: RenderTheme,
    ) -> Result<(Vec<u8>, RenderStats), RenderError> {
        draw::validate(width, height, camera)?;
        use wgpu::TextureFormat::*;
        if !matches!(
            self.format,
            Rgba8Unorm | Rgba8UnormSrgb | Bgra8Unorm | Bgra8UnormSrgb
        ) {
            return Err(RenderError::Invalid(
                "headless readback requires RGBA8 or BGRA8".into(),
            ));
        }
        let start = Instant::now();
        let texture = self.target(width, height)?;
        let view = texture.create_view(&Default::default());
        let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = u64::from(pitch) * u64::from(height);
        if size > self.device.limits().max_buffer_size {
            return Err(RenderError::Budget("GPU readback buffer".into()));
        }
        self.upload_scene(scene);
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RustROAD staging"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let mut stats = self.render_to_view(&mut encoder, &view, width, height, camera, vis, theme);
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        let id = self.queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.wait(id)?;
        rx.recv().map_err(gpu_error)?.map_err(gpu_error)?;
        let mapped = slice.get_mapped_range().map_err(gpu_error)?;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in mapped.chunks_exact(pitch as usize) {
            rgba.extend_from_slice(&row[..width as usize * 4]);
        }
        drop(mapped);
        staging.unmap();
        if matches!(self.format, Bgra8Unorm | Bgra8UnormSrgb) {
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
        }
        stats.elapsed_ms = elapsed(start);
        Ok((rgba, stats))
    }
    /// Wall time through GPU completion, without presentation or readback.
    pub fn bench_frames(
        &mut self,
        scene: &RoadScene,
        width: u32,
        height: u32,
        frames: usize,
        vis: &VisibilityMask,
        theme: RenderTheme,
    ) -> Result<BenchReport, RenderError> {
        if !(1..=1_000_000).contains(&frames) {
            return Err(RenderError::Invalid("expected 1..=1000000 frames".into()));
        }
        let texture = self.target(width, height)?;
        let view = texture.create_view(&Default::default());
        let upload_ms = self.upload_scene(scene);
        let base = Camera2D::fit_rect(scene.die_area, width as f32, height as f32, 0.04);
        let mut render = |cam: &Camera2D, v: &VisibilityMask| -> Result<f64, RenderError> {
            let start = Instant::now();
            let mut encoder = self.device.create_command_encoder(&Default::default());
            self.render_to_view(&mut encoder, &view, width, height, cam, v, theme);
            self.wait(self.queue.submit([encoder.finish()]))?;
            Ok(elapsed(start))
        };
        for _ in 0..12 {
            render(&base, vis)?;
        }
        let mut timings = Vec::with_capacity(frames);
        let mut camera = base;
        for i in 0..frames {
            let phase = std::f64::consts::TAU * i as f64 / frames as f64;
            camera = base;
            camera.dbu_per_px /= 1. + 0.16 * (1. - phase.cos());
            camera.pan_px(
                width as f32 * 0.06 * phase.sin() as f32,
                height as f32 * 0.04 * (2. * phase).sin() as f32,
            );
            timings.push(render(&camera, vis)?);
        }
        let mut toggled = vis.clone();
        toggled.sync_to_scene(scene);
        if let Some(first) = toggled.layer_visible.first_mut() {
            *first = !*first;
        } else {
            toggled.cell_roles[0] = !toggled.cell_roles[0];
        }
        let layer_toggle_ms = render(&camera, &toggled)?;
        timings.sort_unstable_by(f64::total_cmp);
        let p50_ms = timings[(frames * 50).div_ceil(100) - 1];
        Ok(BenchReport {
            adapter_name: self.adapter_name.clone(),
            backend: self.backend_name.clone(),
            width,
            height,
            frames,
            cell_count: scene.cells.len(),
            wire_count: scene.wires.len(),
            upload_ms,
            p50_ms,
            p95_ms: timings[(frames * 95).div_ceil(100) - 1],
            mean_ms: timings.iter().sum::<f64>() / frames as f64,
            fps_p50: 1000. / p50_ms,
            layer_toggle_ms,
        })
    }
}
