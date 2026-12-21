// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Multi-threaded Rayon CPU rasterizer and PNG encoder.

#![deny(unsafe_code)]

use crate::scene::{Camera2D, RenderError, RenderStats, RenderTheme, RoadScene, VisibilityMask};
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::draw::{self, Color, Paint, View};
use rayon::prelude::*;
use std::time::Instant;

pub fn render_cpu_rgba(
    scene: &RoadScene,
    camera: &Camera2D,
    width: u32,
    height: u32,
    vis: &VisibilityMask,
    theme: RenderTheme,
) -> Result<(Vec<u8>, RenderStats), RenderError> {
    draw::validate(width, height, camera)?;
    let start = Instant::now();
    let mut stats = RenderStats {
        backend: "cpu".into(),
        width,
        height,
        ..Default::default()
    };
    let view = View {
        cam: camera,
        w: width as f32,
        h: height as f32,
    };
    let layers = draw::layers(scene, view, vis, theme);
    let stride = width as usize * 4;
    let mut rgba = vec![0; stride * height as usize];
    // Bucket once by covered scanlines. Each worker exclusively owns complete rows.
    const BAND: usize = 64;
    let mut bands = vec![Vec::<Paint>::new(); (height as usize).div_ceil(BAND)];
    let mut budget = 16_000_000usize;
    for (group, items) in layers {
        group.count(&mut stats, items.len());
        for mut p in items {
            if p.stroke == 0. {
                p.xy = draw::snap(p.xy);
            }
            let [_, a, _, b] = p.xy;
            let lo = ((a.min(b) - p.stroke) as usize).min(height as usize);
            let hi = ((a.max(b) + p.stroke).ceil() as usize).min(height as usize);
            let covered = &mut bands[lo / BAND..hi.div_ceil(BAND)];
            budget = budget.checked_sub(covered.len()).ok_or_else(|| {
                RenderError::Budget("too many primitives across raster bands".into())
            })?;
            for band in covered {
                band.push(p);
            }
        }
    }
    let bg = theme.palette().bg;
    rgba.par_chunks_mut(stride * BAND)
        .zip(bands.par_iter())
        .enumerate()
        .for_each(|(i, (rows, prims))| {
            for pixel in rows.as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&bg);
            }
            let base = i * BAND;
            let end = base + rows.len() / stride;
            for &p in prims {
                if p.stroke > 0. {
                    stroke(rows, stride, base, p);
                    continue;
                }
                let [x, y, u, v] = p.xy.map(|a| a as usize);
                let left = x.min(width as usize) * 4;
                let right = u.min(width as usize) * 4;
                for row in y.max(base)..v.min(end) {
                    let offset = (row - base) * stride;
                    blend(&mut rows[offset + left..offset + right], p.color);
                }
            }
        });
    stats.elapsed_ms = start.elapsed().as_secs_f64() * 1000.;
    Ok((rgba, stats))
}

#[inline]
fn blend(dst: &mut [u8], c: Color) {
    let a = u32::from(c[3]);
    if a == 255 {
        for pixel in dst.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&c);
        }
    } else if a != 0 {
        let premul = c.map(|k| u32::from(k) * a + 127);
        for pixel in dst.as_chunks_mut::<4>().0 {
            for k in 0..3 {
                pixel[k] = ((premul[k] + u32::from(pixel[k]) * (255 - a)) / 255) as u8;
            }
        }
    }
}

/// Intersect the two half-open strip constraints of a butt-ended segment
/// with each pixel-center scanline, avoiding a diagonal's full bounding box.
fn stroke(rows: &mut [u8], stride: usize, base: usize, p: Paint) {
    let [x, y, u, v] = p.xy;
    let (dx, dy) = (u - x, v - y);
    let len = dx.hypot(dy);
    if len < 0.0001 {
        return;
    }
    let half = p.stroke * 0.5;
    let first = base.max((y.min(v) - half) as usize);
    let last = (base + rows.len() / stride).min((y.max(v) + half).ceil() as usize);
    for row in first..last {
        let offset = row as f32 + 0.5 - y;
        let (mut lo, mut hi) = (0.0f32, (stride / 4) as f32);
        for (k, c, l, h) in [
            (dx, dy * offset, 0., len * len),
            (-dy, dx * offset, -half * len, half * len),
        ] {
            if k.abs() < 1e-8 {
                if c < l || c >= h {
                    hi = 0.;
                }
            } else {
                let a = x + (l - c) / k;
                let b = x + (h - c) / k;
                lo = lo.max(a.min(b));
                hi = hi.min(a.max(b));
            }
        }
        if hi > lo {
            let at = (row - base) * stride;
            blend(
                &mut rows
                    [at + 4 * ((lo - 0.5).ceil() as usize)..at + 4 * ((hi - 0.5).ceil() as usize)],
                p.color,
            );
        }
    }
}

pub fn encode_png_bytes(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, RenderError> {
    draw::validate(width, height, &Camera2D::default())?;
    if rgba.len() != (width as usize * height as usize * 4) {
        return Err(RenderError::Invalid(
            "RGBA buffer length differs from extent".into(),
        ));
    }
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| RenderError::Invalid(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| RenderError::Invalid(format!("PNG write error: {e}")))?;
    }
    Ok(buf)
}

pub fn write_png(path: &Path, rgba: &[u8], width: u32, height: u32) -> Result<String, RenderError> {
    let bytes = encode_png_bytes(rgba, width, height)?;
    let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(digest)
}

pub fn compute_rgba_iou(a: &[u8], b: &[u8], bg: [u8; 4]) -> f64 {
    if a.len() != b.len() || !a.len().is_multiple_of(4) {
        return 0.0;
    }
    let mut inter = 0u64;
    let mut union = 0u64;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0.iter()) {
        let fa = pa[..3] != bg[..3];
        let fb = pb[..3] != bg[..3];
        if fa || fb {
            union += 1;
            if fa && fb {
                inter += 1;
            }
        }
    }
    if union == 0 {
        1.0
    } else {
        inter as f64 / union as f64
    }
}
