// SPDX-License-Identifier: Apache-2.0
//! Shared RustLayout JSON heatmap and diagnostic markers.

use crate::em::{EmLimit, EmViolation};
use crate::mesh::{Bounds, PdnMesh, Point, overlay_point_bounds};
use crate::solver::Solution;
use crate::{IrError, Result, invalid};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{File, rename};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Serialize)]
pub struct Overlay {
    pub schema: &'static str,
    pub kind: &'static str,
    pub title: String,
    pub dbu_per_micron: u32,
    pub heatmap: Heatmap,
    pub markers: Vec<Marker>,
}

#[derive(Debug, Serialize)]
pub struct Heatmap {
    pub unit: &'static str,
    pub min_value: f64,
    pub max_value: f64,
    pub tiles: Vec<Tile>,
}

#[derive(Debug, Serialize)]
pub struct Tile {
    pub bbox_dbu: Bounds,
    pub value: f64,
}

#[derive(Debug, Serialize)]
pub struct Marker {
    pub bbox_dbu: Bounds,
    pub severity: &'static str,
    pub category: &'static str,
    pub label: String,
    pub value: f64,
}

pub fn build_overlay(
    mesh: &PdnMesh,
    solution: Option<&Solution>,
    em: &[EmViolation],
    limit_v: Option<f64>,
) -> Result<Overlay> {
    let mut heatmap = Heatmap {
        unit: "mV",
        min_value: 0.0,
        max_value: 0.0,
        tiles: Vec::new(),
    };
    let mut markers = Vec::new();
    if let Some(solution) = solution {
        let (drops, peak) = solution.transient.as_ref().map_or(
            (solution.drops_v.as_slice(), solution.worst_node),
            |dynamic| (dynamic.per_node_max_drop_v.as_slice(), dynamic.peak_node),
        );
        if drops.len() != mesh.nodes.len() || peak >= drops.len() {
            return Err(invalid("overlay requires a solution of this mesh"));
        }
        heatmap = heatmap_tiles(mesh, drops)?;
        let node = mesh.nodes[peak];
        let value = drops[peak] * 1_000.0;
        markers.push(Marker {
            bbox_dbu: overlay_point_bounds(node.at_dbu),
            severity: if limit_v.is_some_and(|limit| drops[peak] > limit) {
                "error"
            } else {
                "info"
            },
            category: "ir_hotspot",
            label: format!(
                "{} {:.4} mV at {:?}",
                mesh.layers[node.layer], value, node.at_dbu
            ),
            value,
        });
    }
    for violation in em {
        let name = match &violation.limit {
            EmLimit::Metal { layer, .. } => layer,
            EmLimit::Via { cut, .. } => cut,
        };
        markers.push(Marker {
            bbox_dbu: violation.bbox_dbu,
            severity: "warning",
            category: "em_violation",
            label: format!(
                "{} at {:.1}% of EM limit",
                name,
                violation.utilization * 100.0
            ),
            value: violation.utilization,
        });
    }
    for violation in &mesh.violations.items {
        let subject = violation
            .instance
            .as_deref()
            .or(violation.layer.as_deref())
            .unwrap_or(mesh.net());
        markers.push(Marker {
            bbox_dbu: violation.bbox_dbu,
            severity: "error",
            category: "pdn_open",
            label: format!(
                "{} on {} at {:?}",
                violation.code, subject, violation.at_dbu
            ),
            value: violation.node_count.unwrap_or(1) as f64,
        });
    }
    let quantity = if mesh.is_ground {
        "ground bounce"
    } else {
        "IR drop"
    };
    let mode = if solution.is_some_and(|s| s.transient.is_some()) {
        "Peak transient "
    } else {
        ""
    };
    Ok(Overlay {
        schema: "rustlayout.overlay.v1",
        kind: "ir_drop",
        title: format!("{mode}{} {quantity}", mesh.net()),
        dbu_per_micron: mesh.dbu_per_micron,
        heatmap,
        markers,
    })
}

fn heatmap_tiles(mesh: &PdnMesh, drops: &[f64]) -> Result<Heatmap> {
    let mut planar = BTreeMap::new();
    for (node, drop) in mesh.nodes.iter().zip(drops) {
        let mv = *drop * 1_000.0;
        if !mv.is_finite() {
            return Err(IrError::new("IR_NUMERIC_RANGE", "overlay voltage overflow"));
        }
        planar
            .entry(node.at_dbu)
            .and_modify(|previous: &mut f64| *previous = previous.max(mv))
            .or_insert(mv);
    }
    let xs = coordinates(planar.keys(), 0);
    let ys = coordinates(planar.keys(), 1);
    let tiles = planar
        .iter()
        .map(|(xy, &value)| {
            let [x0, x1] = axis_tile(&xs, xy[0]);
            let [y0, y1] = axis_tile(&ys, xy[1]);
            Tile {
                bbox_dbu: [x0, y0, x1, y1],
                value,
            }
        })
        .collect();
    Ok(Heatmap {
        unit: "mV",
        min_value: planar.values().copied().reduce(f64::min).unwrap_or(0.0),
        max_value: planar.values().copied().reduce(f64::max).unwrap_or(0.0),
        tiles,
    })
}

fn coordinates<'a>(points: impl Iterator<Item = &'a Point>, axis: usize) -> Vec<i64> {
    let mut coordinates: Vec<_> = points.map(|xy| xy[axis]).collect();
    coordinates.sort_unstable();
    coordinates.dedup();
    coordinates
}

fn axis_tile(axis: &[i64], coordinate: i64) -> [i64; 2] {
    let i = axis
        .binary_search(&coordinate)
        .expect("known heatmap coordinate");
    let c = i128::from(coordinate);
    let left = i.checked_sub(1).map(|p| i128::from(axis[p]));
    let right = axis.get(i + 1).map(|&p| i128::from(p));
    let boundary = |a: i128, b: i128| (a + b + 1).div_euclid(2);
    let lo = left.map_or_else(
        || c - right.map_or(1, |r| ((r - c) / 2).max(1)),
        |l| boundary(l, c),
    );
    let hi = right.map_or_else(
        || c + left.map_or(1, |l| ((c - l) / 2).max(1)),
        |r| boundary(c, r),
    );
    let lo = lo.clamp(i128::from(i64::MIN), i128::from(i64::MAX) - 1) as i64;
    let hi = hi.clamp(i128::from(lo) + 1, i128::from(i64::MAX)) as i64;
    [lo, hi]
}

impl Overlay {
    /// Publish a complete overlay with an atomic rename.
    pub fn write_json(&self, path: &Path) -> Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let error =
            |message: String| IrError::new("IR_IO", format!("{}: {message}", path.display()));
        for _ in 0..128 {
            let temp = path.with_file_name(format!(
                ".ir-overlay-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let file = match File::options().create_new(true).write(true).open(&temp) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(error(e.to_string())),
            };
            let result = (|| -> Result<()> {
                let mut out = BufWriter::new(file);
                serde_json::to_writer(&mut out, self).map_err(|e| error(e.to_string()))?;
                out.write_all(b"\n")
                    .and_then(|_| out.flush())
                    .and_then(|_| out.get_ref().sync_all())
                    .map_err(|e| error(e.to_string()))?;
                drop(out);
                rename(&temp, path).map_err(|e| error(e.to_string()))?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(temp);
            }
            return result;
        }
        Err(error("could not reserve an overlay staging file".into()))
    }
}
