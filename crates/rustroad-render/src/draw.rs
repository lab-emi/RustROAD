// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Shared semantic paint ordering and screen-space annotations.
use crate::{
    overlays::{AnalysisOverlays, DeltaChangeKind, DiagnosticSeverity},
    scene::*,
};
use rustroad_core::Rect;
use std::collections::BTreeMap;
pub(crate) type Color = [u8; 4];
type Point = [f32; 2];

/// Order is part of the rendering contract. Keep independent visibility slots contiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    Die,
    Border,
    Rows,
    Halo,
    Blockage,
    Outlines,
    Cell(u8),
    Macro(bool),
    MacroEdge(bool),
    Pdn(u16),
    Wire(u16),
    Via(u16),
    Io,
    Heatmap,
    Overlays,
}
impl Group {
    pub fn enabled(self, v: &VisibilityMask) -> bool {
        use Group::*;
        match self {
            Die | Border => v.die_core,
            Rows => v.rows,
            Halo => v.halos,
            Blockage => v.blockages,
            Cell(i) => v.cell_roles[i as usize],
            Macro(virtual_) | MacroEdge(virtual_) => {
                if virtual_ {
                    v.virtual_macros && v.cell_roles[CellRole::VirtualMacro.as_usize()]
                } else {
                    v.macros && v.cell_roles[CellRole::Macro.as_usize()]
                }
            }
            Pdn(i) => {
                v.pdn
                    && v.pdn_domain_visible
                        .get(i as usize)
                        .copied()
                        .unwrap_or(true)
            }
            Wire(i) | Via(i) => {
                (if matches!(self, Wire(_)) {
                    v.wires
                } else {
                    v.vias
                }) && v.layer_visible.get(i as usize).copied().unwrap_or(true)
            }
            Io => v.io_pins,
            _ => true,
        }
    }
    pub fn count(self, stats: &mut RenderStats, n: usize) {
        use Group::*;
        match self {
            Cell(_) | Macro(_) => stats.draw_cells += n,
            Wire(_) => stats.draw_wires += n,
            Via(_) => stats.draw_vias += n,
            Pdn(_) => stats.draw_pdn += n,
            Heatmap => stats.draw_heatmap_tiles += n,
            _ => {}
        }
    }
}

pub(crate) fn validate(width: u32, height: u32, cam: &Camera2D) -> Result<(), RenderError> {
    if width == 0
        || height == 0
        || !cam.dbu_per_px.is_finite()
        || cam.dbu_per_px <= 0.
        || !cam.center_x_dbu.is_finite()
        || !cam.center_y_dbu.is_finite()
    {
        return Err(RenderError::Invalid(
            "invalid camera or image dimensions".into(),
        ));
    }
    if u64::from(width) * u64::from(height) > 64 * 1024 * 1024 || width.max(height) > 65536 {
        return Err(RenderError::Budget(
            "image exceeds 64 megapixels or 65536 px extent".into(),
        ));
    }
    Ok(())
}

/// Overview switches only when sites resolve to less than 2/3 pixel.
pub(crate) fn overview_scale(s: &RoadScene) -> f64 {
    if s.cells.len() < 200_000 {
        f64::INFINITY
    } else {
        s.site_width as f64 * 1.5
    }
}
pub(crate) fn has_overview(group: Group) -> bool {
    matches!(group, Group::Via(_)) || group == Group::Cell(CellRole::Logic as u8)
}

/// Merge same-role runs within a row. Scale alpha by the occupied fraction
/// so gaps do not turn into solid fill. Keep all other roles independently selectable.
pub(crate) fn overview(s: &RoadScene, mut emit: impl FnMut(Group, Rect, Color, Color)) {
    let a = RenderTheme::SignalForgeDark.palette();
    let b = RenderTheme::PaperLight.palette();
    let mut logic: Vec<_> = s
        .cells
        .iter()
        .filter(|c| c.role == CellRole::Logic)
        .map(|c| c.rect)
        .collect();
    logic.sort_unstable_by_key(|r| (r.ly, r.lx));
    let mut rows = logic.into_iter().peekable();
    while let Some(mut r) = rows.next() {
        let mut occupied = r.ux - r.lx;
        while let Some(&next) = rows.peek() {
            if next.ly != r.ly
                || next.uy != r.uy
                || next.lx - r.ux > s.site_width * 4
                || next.lx < r.ux
            {
                break;
            }
            occupied += next.ux - next.lx;
            r.ux = next.ux;
            rows.next();
        }
        let fill = |c: Color| {
            alpha(
                c,
                (f64::from(c[3]) * occupied as f64 / (r.ux - r.lx).max(1) as f64).round() as u8,
            )
        };
        emit(
            Group::Cell(CellRole::Logic as u8),
            r,
            fill(a.cell_logic),
            fill(b.cell_logic),
        );
    }
    // Preserve the local metal area of sub-site via cuts per layer. Large
    // pads retain their exact geometry. One coarse tile spans 16 row heights.
    let pitch = s.site_height.max(1) * 16;
    let mut bins = std::collections::BTreeMap::<(u16, i64, i64), u128>::new();
    for v in &s.vias {
        let Some(l) = s.layers.get(v.layer as usize) else {
            continue;
        };
        if (v.rect.ux - v.rect.lx).max(v.rect.uy - v.rect.ly) > s.site_width {
            let c = alpha(l.color_rgba, 255);
            emit(Group::Via(v.layer), v.rect, c, c);
            continue;
        }
        let [x, y] = center(v.rect);
        *bins
            .entry((
                v.layer,
                (x - s.die_area.lx).div_euclid(pitch),
                (y - s.die_area.ly).div_euclid(pitch),
            ))
            .or_default() += area(v.rect);
    }
    for ((layer, x, y), sum) in bins {
        let lx = s.die_area.lx + x * pitch;
        let ly = s.die_area.ly + y * pitch;
        let r = Rect {
            lx,
            ly,
            ux: (lx + pitch).min(s.die_area.ux),
            uy: (ly + pitch).min(s.die_area.uy),
        };
        let c = alpha(
            s.layers[layer as usize].color_rgba,
            (255. * sum as f64 / area(r).max(1) as f64).ceil() as u8,
        );
        emit(Group::Via(layer), r, c, c);
    }
}

pub(crate) fn geometry(s: &RoadScene, mut emit: impl FnMut(Group, Rect, Color, Color)) {
    let a = RenderTheme::SignalForgeDark.palette();
    let b = RenderTheme::PaperLight.palette();
    emit(Group::Die, s.die_area, a.die_fill, b.die_fill);
    for (i, &r) in s.rows.iter().enumerate() {
        if i % 2 == 0 {
            emit(Group::Rows, r, a.row_stripe_a, b.row_stripe_a)
        } else {
            emit(Group::Rows, r, a.row_stripe_b, b.row_stripe_b)
        }
    }
    for block in &s.blockages {
        if block.is_halo {
            emit(Group::Halo, block.rect, a.halo_fill, b.halo_fill)
        } else {
            emit(
                Group::Blockage,
                block.rect,
                a.blockage_fill,
                b.blockage_fill,
            )
        }
    }
    for c in &s.cells {
        let g = if c.role.is_macro() {
            Group::Macro(c.role == CellRole::VirtualMacro)
        } else {
            Group::Cell(c.role as u8)
        };
        emit(g, c.rect, c.role.color(&a), c.role.color(&b));
    }
    for p in &s.pdn {
        if let Some(domain) = s.pdn_domains.get(p.domain_idx as usize) {
            let mut color = domain.color_rgba;
            if p.is_via {
                color[3] = 255;
            }
            emit(Group::Pdn(p.domain_idx), p.rect, color, color);
        }
    }
    for w in &s.wires {
        if let Some(l) = s.layers.get(w.layer as usize) {
            let color = |p: ThemePalette| {
                if w.is_clock {
                    p.cts_root
                } else if w.is_analog {
                    p.flyline_analog
                } else {
                    l.color_rgba
                }
            };
            emit(Group::Wire(w.layer), w.rect, color(a), color(b));
        }
    }
    for v in &s.vias {
        if let Some(l) = s.layers.get(v.layer as usize) {
            let mut c = l.color_rgba;
            c[3] = 255;
            emit(Group::Via(v.layer), v.rect, c, c);
        }
    }
    for pin in &s.io_pins {
        if pin.is_analog {
            emit(Group::Io, pin.rect, a.io_analog, b.io_analog)
        } else {
            emit(Group::Io, pin.rect, a.io_digital, b.io_digital)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Paint {
    pub xy: [f32; 4],
    pub color: Color,
    /// Zero for a filled rectangle. A positive width specifies a stroked segment.
    pub stroke: f32,
}
pub(crate) type Layers = BTreeMap<Group, Vec<Paint>>;

#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub cam: &'a Camera2D,
    pub w: f32,
    pub h: f32,
}
impl View<'_> {
    pub fn project(self, [x, y]: [i64; 2]) -> Point {
        self.cam.world_to_screen(x as f64, y as f64, self.w, self.h)
    }
    pub fn rect(self, r: Rect) -> [f32; 4] {
        let [x, y] = self.project([r.lx, r.uy]);
        let [u, v] = self.project([r.ux, r.ly]);
        [x, y, u, v]
    }
    fn in_view(self, [x, y, u, v]: [f32; 4], pad: f32) -> bool {
        x.min(u) < self.w + pad && y.min(v) < self.h + pad && x.max(u) > -pad && y.max(v) > -pad
    }
}
/// Pixel grid shared with the shader. Keep a one-pixel footprint for thin metal.
pub(crate) fn snap([x, y, u, v]: [f32; 4]) -> [f32; 4] {
    let [l, t, u, v] = [x, y, u, v].map(|a| (a + 0.5).floor());
    [l, t, u.max(l + 1.), v.max(t + 1.)]
}
fn mix(a: Color, b: Color, t: f32) -> Color {
    std::array::from_fn(|i| {
        (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t.clamp(0., 1.)).round() as u8
    })
}
pub(crate) fn inferno(t: f32) -> Color {
    let stops = [
        [0, 0, 4, 255],
        [31, 12, 72, 255],
        [87, 16, 110, 255],
        [139, 34, 106, 255],
        [188, 55, 84, 255],
        [228, 89, 51, 255],
        [249, 142, 9, 255],
        [249, 201, 50, 255],
        [252, 255, 164, 255],
    ];
    let x = t.clamp(0., 1.) * 8.;
    let i = (x as usize).min(7);
    mix(stops[i], stops[i + 1], x - i as f32)
}
fn alpha(mut color: Color, a: u8) -> Color {
    color[3] = a;
    color
}

struct Pen<'a> {
    view: View<'a>,
    layers: Layers,
    group: Group,
}
impl Pen<'_> {
    fn put(&mut self, xy: [f32; 4], color: Color, stroke: f32) {
        if self.view.in_view(xy, stroke) {
            self.layers
                .entry(self.group)
                .or_default()
                .push(Paint { xy, color, stroke });
        }
    }
    fn line(&mut self, a: Point, b: Point, color: Color, width: f32) {
        self.put([a[0], a[1], b[0], b[1]], color, width);
    }
    fn arrow(&mut self, a: Point, b: Point, color: Color, width: f32) {
        self.line(a, b, color, width);
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let length = dx.hypot(dy);
        if length > 3. {
            let d = length.min(8.) / length;
            for k in [-0.5, 0.5] {
                self.line(
                    b,
                    [b[0] - d * (dx + k * dy), b[1] - d * (dy - k * dx)],
                    color,
                    width,
                );
            }
        }
    }
    fn outline(&mut self, r: Rect, color: Color, w: f32, dashed: bool) {
        let xy = self.view.rect(r);
        if !self.view.in_view(xy, w) {
            return;
        }
        let [x, y, u, v] = xy;
        if dashed {
            let mut k = x.max(0.);
            while k < u.min(self.view.w) {
                for j in [y, v] {
                    self.put([k, j, (k + 5.).min(u), j + w], color, 0.);
                }
                k += 9.;
            }
            let mut k = y.max(0.);
            while k < v.min(self.view.h) {
                for i in [x, u] {
                    self.put([i, k, i + w, (k + 5.).min(v)], color, 0.);
                }
                k += 9.;
            }
        } else {
            for edge in [
                [x, y, u, y + w],
                [x, v - w, u, v],
                [x, y, x + w, v],
                [u - w, y, u, v],
            ] {
                self.put(edge, color, 0.);
            }
        }
    }
}

/// Geometry needed by the screen-space passes, separate from the persistent metal and cells.
pub(crate) struct Annotations<'a> {
    pub die: Rect,
    pub core: Rect,
    pub overlays: &'a AnalysisOverlays,
    pub blockages: &'a [BlockageRect],
    pub macros: &'a [(Rect, bool)],
    pub selected_cell: Option<Rect>,
    pub selected_net: Option<Rect>,
}
pub(crate) fn annotations(
    a: Annotations,
    view: View,
    vis: &VisibilityMask,
    theme: RenderTheme,
) -> Layers {
    let p = theme.palette();
    let mut pen = Pen {
        view,
        layers: Layers::new(),
        group: Group::Border,
    };
    if vis.die_core {
        pen.outline(a.die, p.die_border, 2., false);
        pen.outline(a.core, p.core_border, 1., false);
    }
    pen.group = Group::Outlines;
    for b in a.blockages {
        if (b.is_halo && vis.halos) || (!b.is_halo && vis.blockages) {
            pen.outline(
                b.rect,
                alpha(
                    if b.is_halo {
                        p.halo_fill
                    } else {
                        p.blockage_fill
                    },
                    155,
                ),
                1.,
                false,
            );
        }
    }
    let o = a.overlays;
    pen.group = Group::Heatmap;
    if let Some(g) = o.heatmap(vis.active_heatmap) {
        let base_opacity = vis.heatmap_opacity.clamp(0., 1.);
        for t in &g.tiles {
            if t.normalized <= 0.001 {
                continue;
            }
            let alpha_u8 = (255. * base_opacity * (0.35 + 0.65 * t.normalized)).round() as u8;
            pen.put(
                view.rect(t.rect),
                alpha(inferno(t.normalized), alpha_u8),
                0.,
            );
        }
    }
    for &(r, virtual_) in a.macros {
        pen.group = Group::MacroEdge(virtual_);
        if pen.group.enabled(vis) {
            pen.outline(
                r,
                if virtual_ { p.io_analog } else { p.die_border },
                if virtual_ { 2. } else { 1. },
                virtual_,
            );
        }
    }
    pen.group = Group::Overlays;
    if vis.show_cts
        && let Some(tree) = &o.cts
    {
        let max = tree
            .edges
            .iter()
            .map(|e| e.arrival_proxy)
            .fold(0.001, f32::max);
        for e in &tree.edges {
            pen.line(
                view.project(e.from_dbu),
                view.project(e.to_dbu),
                mix(p.cts_root, p.timing_worst, e.arrival_proxy / max),
                if e.is_sink { 1. } else { 2. },
            );
        }
        if let Some(root) = tree.root_dbu {
            let [x, y] = view.project(root);
            pen.put([x - 4., y - 4., x + 4., y + 4.], p.cts_root, 0.);
        }
    }
    if vis.show_timing_paths {
        for (i, path) in o.timing_paths.iter().enumerate() {
            if vis.selected_timing_path.is_some_and(|id| id != i) {
                continue;
            }
            let c = if path.slack_ns < 0. {
                p.timing_worst
            } else {
                p.cts_root
            };
            for pair in path.points.windows(2) {
                let a = view.project(pair[0].pos_dbu);
                let b = view.project(pair[1].pos_dbu);
                pen.line(a, b, alpha(c, 65), 8.);
                pen.line(a, b, c, 3.);
            }
        }
    }
    if vis.show_flylines {
        for f in &o.flylines {
            pen.line(
                view.project(f.from_dbu),
                view.project(f.to_dbu),
                if f.is_analog {
                    p.flyline_analog
                } else {
                    p.flyline_digital
                },
                1. + (f.bit_width.max(1) as f32).log2().min(9.),
            );
        }
    }
    if vis.show_pin_migrations {
        for m in &o.pin_migrations {
            pen.arrow(
                view.project(m.from_dbu),
                view.project(m.to_dbu),
                if m.is_analog {
                    p.io_analog
                } else {
                    p.io_digital
                },
                2.,
            );
        }
    }
    if let Some(d) = &o.delta {
        if vis.show_delta_vectors {
            for m in &d.displacements {
                pen.arrow(
                    view.project(m.from_dbu),
                    view.project(m.to_dbu),
                    p.cell_eco,
                    1.5,
                );
            }
        }
        if vis.show_delta_changes {
            for (_, r, change) in &d.changed_cells {
                pen.outline(
                    *r,
                    match change {
                        DeltaChangeKind::Removed => p.timing_worst,
                        DeltaChangeKind::Resized => p.cts_root,
                        DeltaChangeKind::Moved => p.cell_seq,
                        _ => p.cell_eco,
                    },
                    2.,
                    false,
                );
            }
        }
    }
    if vis.show_diagnostics {
        for m in &o.diagnostics {
            let c = match m.severity {
                DiagnosticSeverity::Error => p.timing_worst,
                DiagnosticSeverity::Warning => p.cts_root,
                DiagnosticSeverity::Info => p.io_digital,
            };
            let [x, y] = view.project(center(m.rect));
            pen.outline(m.rect, c, 1., false);
            for k in [-4., 4.] {
                pen.line([x - 4., y - k], [x + 4., y + k], c, 2.);
            }
        }
    }
    if let Some(r) = a.selected_net {
        pen.outline(r, p.cts_root, 3., false);
    }
    if let Some(r) = a.selected_cell {
        pen.outline(r, p.text, 3., false);
    }
    for &(r, c) in &vis.highlight_rects {
        pen.outline(r, c, 2., false);
    }
    pen.layers
}

pub(crate) fn macros(s: &RoadScene) -> Vec<(Rect, bool)> {
    s.cells
        .iter()
        .filter(|c| c.role.is_macro())
        .map(|c| {
            (
                c.rect,
                c.is_virtual_abstract || c.role == CellRole::VirtualMacro,
            )
        })
        .collect()
}

pub(crate) fn layers(
    s: &RoadScene,
    view: View,
    vis: &VisibilityMask,
    theme: RenderTheme,
) -> Layers {
    let mut layers = annotations(
        Annotations {
            die: s.die_area,
            core: s.core_area,
            overlays: &s.overlays,
            blockages: &s.blockages,
            macros: &macros(s),
            selected_cell: vis
                .selected_cell
                .and_then(|i| s.cells.get(i as usize))
                .map(|c| c.rect),
            selected_net: vis
                .selected_net
                .and_then(|i| s.nets.get(i as usize))
                .and_then(|n| n.bbox),
        },
        view,
        vis,
        theme,
    );
    let lod = view.cam.dbu_per_px >= overview_scale(s);
    let mut append = |group: Group, r, dark, light| {
        if group.enabled(vis) {
            let xy = view.rect(r);
            if view.in_view(xy, 1.) {
                layers.entry(group).or_default().push(Paint {
                    xy,
                    color: if theme == RenderTheme::PaperLight {
                        light
                    } else {
                        dark
                    },
                    stroke: 0.,
                });
            }
        }
    };
    geometry(s, |g, r, a, b| {
        if !lod || !has_overview(g) {
            append(g, r, a, b)
        }
    });
    if lod {
        overview(s, append);
    }
    layers
}
