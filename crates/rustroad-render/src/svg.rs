// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Layered vector output. Coalesce dense geometry without embedding raster images.
#![deny(unsafe_code)]
use crate::{
    draw::{self, Color, Group, Paint, View},
    scene::*,
};
use std::fmt::Write;

fn escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn rgb([r, g, b, _]: Color) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}
fn layer(g: Group) -> usize {
    use Group::*;
    match g {
        Die | Border => 0,
        Rows => 1,
        Halo | Blockage | Outlines => 2,
        Cell(_) => 3,
        Macro(_) | MacroEdge(_) => 4,
        Pdn(_) => 5,
        Wire(_) => 6,
        Via(_) => 7,
        Io => 8,
        Heatmap => 9,
        Overlays => 10,
    }
}
const NAMES: [&str; 11] = [
    "die",
    "rows",
    "blockages",
    "cells",
    "macros",
    "pdn",
    "wires",
    "vias",
    "io",
    "heatmap",
    "overlays",
];

fn primitive(out: &mut String, p: Paint) {
    let [x, y, u, v] = p.xy;
    let color = rgb(p.color);
    let alpha = f32::from(p.color[3]) / 255.;
    if p.stroke > 0. {
        writeln!(out,r#"<path d="M{x:.2} {y:.2}L{u:.2} {v:.2}" stroke="{color}" stroke-width="{}" stroke-opacity="{alpha:.3}" fill="none"/>"#,p.stroke).unwrap();
    } else {
        writeln!(out,r#"<rect x="{x:.2}" y="{y:.2}" width="{:.2}" height="{:.2}" fill="{color}" fill-opacity="{alpha:.3}"/>"#,(u-x).max(0.35),(v-y).max(0.35)).unwrap();
    }
}

/// Accumulate projected area and area-weighted color per screen bin. Only
/// dense layers enter this path. Preserve the sparse macroscopic geometry.
fn dense(out: &mut String, items: &[Paint], view: View, limit: usize) {
    let n = (limit as f32).sqrt().floor().max(1.) as usize;
    let dx = view.w / n as f32;
    let dy = view.h / n as f32;
    let mut bins = vec![[0f64; 4]; n * n];
    for p in items {
        let [x, y, u, v] = p.xy;
        let x = x.max(0.);
        let y = y.max(0.);
        let u = u.min(view.w);
        let v = v.min(view.h);
        if u <= x || v <= y {
            continue;
        }
        let col = (((x + u) * 0.5 / dx) as usize).min(n - 1);
        let row = (((y + v) * 0.5 / dy) as usize).min(n - 1);
        let sum = &mut bins[row * n + col];
        let weight = f64::from((u - x) * (v - y)) * f64::from(p.color[3]);
        for (c, &value) in sum[..3].iter_mut().zip(&p.color) {
            *c += weight * f64::from(value);
        }
        sum[3] += weight;
    }
    writeln!(
        out,
        r#"<g data-lod="area" data-source-count="{}">"#,
        items.len()
    )
    .unwrap();
    for (i, b) in bins.into_iter().enumerate() {
        if b[3] <= 0. {
            continue;
        }
        let mut color = b.map(|v| (v / b[3]).round() as u8);
        color[3] = (b[3] / f64::from(dx * dy)).ceil() as u8;
        let x = (i % n) as f32 * dx;
        let y = (i / n) as f32 * dy;
        primitive(
            out,
            Paint {
                xy: [x, y, x + dx, y + dy],
                color,
                stroke: 0.,
            },
        );
    }
    out.push_str("</g>\n");
}

pub fn render_svg(
    scene: &RoadScene,
    camera: &Camera2D,
    width: u32,
    height: u32,
    vis: &VisibilityMask,
    theme: RenderTheme,
) -> Result<String, RenderError> {
    draw::validate(width, height, camera)?;
    let view = View {
        cam: camera,
        w: width as f32,
        h: height as f32,
    };
    let p = theme.palette();
    let title = format!(
        "{} · {} · {}",
        escape(&scene.design_name),
        escape(&scene.revision),
        scene.stage.short_label()
    );
    let mut out = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" font-family="Inter, sans-serif">
<title>{title}</title>
<rect width="100%" height="100%" fill="{}"/>
"#,
        rgb(p.bg)
    );
    let layers = draw::layers(scene, view, vis, theme);
    let mut items = layers.iter().peekable();
    // Bound the element budget globally, even for designs with many metal layers.
    // Water-fill the budget so a few large layers cannot starve the
    // small ones and normal-sized drawings retain every original rectangle.
    let mut sizes: Vec<_> = layers.values().map(Vec::len).collect();
    sizes.sort_unstable();
    let mut remaining = 100_000usize;
    let mut cap = remaining;
    for (i, &n) in sizes.iter().enumerate() {
        cap = remaining / (sizes.len() - i);
        if n > cap {
            break;
        }
        remaining -= n;
    }
    for (i, id) in NAMES.iter().enumerate() {
        writeln!(out, r#"<g id="{id}">"#).unwrap();
        while items.peek().is_some_and(|(g, _)| layer(**g) == i) {
            let (&group, prims) = items.next().unwrap();
            let quota = cap.max(1);
            if prims.len() > quota
                && matches!(
                    group,
                    Group::Cell(_)
                        | Group::Wire(_)
                        | Group::Via(_)
                        | Group::Pdn(_)
                        | Group::Heatmap
                        | Group::Rows
                )
            {
                dense(&mut out, prims, view, quota);
            } else {
                let step = prims.len().div_ceil(quota.max(1)).max(1);
                if step > 1 {
                    writeln!(
                        out,
                        r#"<desc>Sampled every {step} of {} primitives</desc>"#,
                        prims.len()
                    )
                    .unwrap();
                }
                for &p in prims.iter().step_by(step) {
                    primitive(&mut out, p);
                }
            }
        }
        out.push_str("</g>\n");
    }
    let ink = rgb(p.text);
    let bg = rgb(p.bg);
    let dbu = f64::from(scene.dbu_per_micron.max(1));
    let target = (f64::from(width) * 0.16).min(160.) * camera.dbu_per_px / dbu;
    let base = 10f64.powf(target.log10().floor());
    let scale = base
        * if target >= 5. * base {
            5.
        } else if target >= 2. * base {
            2.
        } else {
            1.
        };
    let len = scale * dbu / camera.dbu_per_px;
    let y = height.saturating_sub(18);
    writeln!(
        out,
        r#"<g id="legend" fill="{ink}" font-size="12">
<rect width="100%" height="32" fill="{bg}" opacity=".94"/>
<text x="16" y="21" font-size="15" font-weight="600">{title}</text>
<g transform="translate(16 {y})">
<rect x="-7" y="-25" width="{:.2}" height="36" rx="3" fill="{bg}" opacity=".94"/>
<path d="M0 -4V3M0 0h{len:.2}M{len:.2} -4V3" stroke="{ink}" stroke-width="2"/>
<text y="-9">{scale} µm</text></g>"#,
        len.max(72.) + 14.
    )
    .unwrap();
    if let Some(g) = scene.overlays.heatmap(vis.active_heatmap) {
        out.push_str(r#"<defs><linearGradient id="heat-ramp">"#);
        for i in 0..=8 {
            write!(
                out,
                r#"<stop offset="{}" stop-color="{}"/>"#,
                i as f32 / 8.,
                rgb(draw::inferno(i as f32 / 8.))
            )
            .unwrap();
        }
        let top = width.saturating_sub(248);
        let (lo, hi) = if g.unit == "%" {
            (0., 100.)
        } else {
            (g.min_value, g.max_value)
        };
        writeln!(
            out,
            r##"</linearGradient></defs>
<g id="colorbar" transform="translate({top} {y})">
<rect x="-9" y="-26" width="242" height="38" rx="3" fill="{bg}" opacity=".94"/>
<text y="-10">{} · {:.2}–{:.2} {}</text>
<rect width="222" height="8" fill="url(#heat-ramp)"/></g>"##,
            escape(&g.title),
            lo,
            hi,
            escape(&g.unit)
        )
        .unwrap();
    }
    out.push_str("</g>\n</svg>\n");
    Ok(out)
}
