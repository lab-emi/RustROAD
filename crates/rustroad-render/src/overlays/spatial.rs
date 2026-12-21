// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Integer tile intersection, spatial clock tree and macro connectivity summaries.
use super::*;
use crate::scene::area;
use std::collections::{BTreeMap, HashMap};

pub(super) fn grids(s: &RoadScene) -> (HeatmapGrid, HeatmapGrid) {
    let core = s.core_area;
    let n = ((s.cells.len() as f64 / 32.0).sqrt().ceil() as usize).clamp(16, 64);
    let edges = |lo: i64, hi: i64| -> Vec<i64> {
        let span = (i128::from(hi) - i128::from(lo)).max(1);
        let count = n.min(span as usize);
        (0..=count)
            .map(|i| (i128::from(lo) + span * i as i128 / count as i128) as i64)
            .collect()
    };
    let xs = edges(core.lx, core.ux);
    let ys = edges(core.ly, core.uy);
    let (cols, rows) = (xs.len() - 1, ys.len() - 1);
    let mut occupied = vec![0u128; rows * cols];
    let mut demand = vec![0u64; rows * cols];
    let mut visit = |r: Rect, wire: bool| {
        if r.lx >= core.ux || r.ly >= core.uy || r.ux <= core.lx || r.uy <= core.ly {
            return;
        }
        let mut y = ys.partition_point(|&v| v <= r.ly).saturating_sub(1);
        let first = xs.partition_point(|&v| v <= r.lx).saturating_sub(1);
        while y < rows && ys[y] < r.uy {
            let mut x = first;
            while x < cols && xs[x] < r.ux {
                let i = y * cols + x;
                if wire {
                    demand[i] += 1;
                } else {
                    occupied[i] += area(Rect {
                        lx: r.lx.max(xs[x]),
                        ly: r.ly.max(ys[y]),
                        ux: r.ux.min(xs[x + 1]),
                        uy: r.uy.min(ys[y + 1]),
                    });
                }
                x += 1;
            }
            y += 1;
        }
    };
    for c in &s.cells {
        if c.role != CellRole::Filler {
            visit(c.rect, false);
        }
    }
    for w in &s.wires {
        visit(w.rect, true);
    }
    let grid = |kind: HeatmapKind, threshold| HeatmapGrid {
        kind,
        title: kind.label().into(),
        unit: "%".into(),
        cols: cols as u32,
        rows: rows as u32,
        min_value: f64::INFINITY,
        max_value: 0.,
        threshold: Some(threshold),
        tiles: Vec::with_capacity(rows * cols),
    };
    let mut density = grid(HeatmapKind::PlacementDensity, 85.);
    let mut congestion = grid(HeatmapKind::RoutingCongestion, 100.);
    // The portable scene has no track table. Estimate pitch as twice the
    // observed minimum wire width, with alternating horizontal/vertical layers.
    let mut widths = vec![i64::MAX; s.layers.len().max(1)];
    for w in &s.wires {
        if let Some(width) = widths.get_mut(w.layer as usize) {
            *width = (*width).min((w.rect.ux - w.rect.lx).min(w.rect.uy - w.rect.ly).max(1));
        }
    }
    let mut tracks = [0.; 2];
    for (i, w) in widths.into_iter().enumerate() {
        let width = if w == i64::MAX {
            (s.site_width / 4).max(1)
        } else {
            w
        };
        tracks[i % 2] += 0.5 / width as f64;
    }
    for y in 0..rows {
        for x in 0..cols {
            let rect = Rect {
                lx: xs[x],
                ly: ys[y],
                ux: xs[x + 1],
                uy: ys[y + 1],
            };
            let i = y * cols + x;
            let capacity = ((rect.uy - rect.ly) as f64 * tracks[0]
                + (rect.ux - rect.lx) as f64 * tracks[1])
                .max(1.);
            for (g, value) in [
                (
                    &mut density,
                    100. * occupied[i] as f64 / area(rect).max(1) as f64,
                ),
                (&mut congestion, 100. * demand[i] as f64 / capacity),
            ] {
                g.min_value = g.min_value.min(value);
                g.max_value = g.max_value.max(value);
                g.tiles.push(HeatmapTile {
                    rect,
                    value,
                    normalized: (value / 100.).clamp(0., 1.) as f32,
                });
            }
        }
    }
    (density, congestion)
}

type Point = [i64; 2];
fn distance(a: Point, b: Point) -> u64 {
    a[0].abs_diff(b[0]).saturating_add(a[1].abs_diff(b[1]))
}

#[derive(Clone, Copy)]
struct Node {
    at: Point,
    arrival: f64,
    depth: u16,
    index: usize,
}

// A median-split tree per level prevents quadratic sink-to-buffer searches.
fn partition(nodes: &mut [Node], axis: usize) {
    if nodes.len() < 2 {
        return;
    }
    let (a, _, b) = nodes.select_nth_unstable_by_key(nodes.len() / 2, |p| (p.at[axis], p.index));
    partition(a, axis ^ 1);
    partition(b, axis ^ 1);
}
fn nearest(nodes: &[Node], axis: usize, q: Point, best: &mut Node) {
    if nodes.is_empty() {
        return;
    }
    let (left, right) = nodes.split_at(nodes.len() / 2);
    let p = right[0];
    let key = |a: Node| (distance(a.at, q), a.index);
    if key(p) < key(*best) {
        *best = p;
    }
    let (near, far) = if q[axis] < p.at[axis] {
        (left, &right[1..])
    } else {
        (&right[1..], left)
    };
    nearest(near, axis ^ 1, q, best);
    if q[axis].abs_diff(p.at[axis]) < distance(best.at, q) {
        nearest(far, axis ^ 1, q, best);
    }
}

pub(super) fn clock(s: &RoadScene) -> Option<CtsOverlay> {
    let mut buffers: Vec<_> = s
        .cells
        .iter()
        .filter(|c| c.role == CellRole::ClockBuffer)
        .collect();
    let net = s.nets.iter().find(|n| n.is_clock);
    if buffers.is_empty() && net.is_none() {
        return None;
    }
    let name = net.map_or("clock", |n| &n.name);
    let root = s
        .io_pins
        .iter()
        .find(|p| p.name == name)
        .map_or_else(|| center(s.core_area), |p| center(p.rect));
    let span = (s.die_area.ux - s.die_area.lx)
        .max(s.die_area.uy - s.die_area.ly)
        .max(1) as f64;
    let mut tree = CtsOverlay {
        root_name: name.into(),
        root_dbu: Some(root),
        buffer_count: buffers.len(),
        ..Default::default()
    };
    buffers.sort_unstable_by_key(|c| (distance(root, center(c.rect)), c.index));
    let initial = Node {
        at: root,
        arrival: 0.,
        depth: 0,
        index: 0,
    };
    let mut parents = vec![initial];
    let mut all = Vec::with_capacity(buffers.len());
    let mut connect = |c: &crate::CellGlyph, parents: &[Node], sink: bool| {
        let at = center(c.rect);
        let mut p = parents[0];
        nearest(parents, 0, at, &mut p);
        let arrival = p.arrival + distance(at, p.at) as f64 / span;
        let depth = p.depth + 1;
        tree.levels = tree.levels.max(depth as usize);
        tree.edges.push(CtsEdge {
            from_dbu: p.at,
            to_dbu: at,
            depth,
            arrival_proxy: arrival as f32,
            is_sink: sink,
            target_name: c.name.clone(),
        });
        Node {
            at,
            arrival,
            depth,
            index: c.index as usize,
        }
    };
    // Each next cohort can only choose already connected parents.
    let mut rest = buffers.as_slice();
    let mut fanout = 1;
    while !rest.is_empty() {
        let (level, next) = rest.split_at(fanout.min(rest.len()));
        let mut children: Vec<_> = level.iter().map(|c| connect(c, &parents, false)).collect();
        all.extend_from_slice(&children);
        partition(&mut children, 0);
        parents = children;
        rest = next;
        fanout *= 4;
    }
    if all.is_empty() {
        all.push(initial);
    }
    partition(&mut all, 0);
    let mut arrivals = Vec::new();
    for c in &s.cells {
        if c.role == CellRole::Sequential {
            arrivals.push(connect(c, &all, true).arrival);
        }
    }
    tree.sink_count = arrivals.len();
    let min = arrivals
        .iter()
        .copied()
        .reduce(f64::min)
        .unwrap_or_default();
    let max = arrivals
        .iter()
        .copied()
        .reduce(f64::max)
        .unwrap_or_default();
    tree.max_skew_proxy = max - min;
    let step = (max - min) / 10.;
    tree.arrival_histogram = (0..10).map(|i| (min + i as f64 * step, 0)).collect();
    for a in arrivals {
        let i = if step > 0. {
            ((a - min) / step) as usize
        } else {
            0
        };
        tree.arrival_histogram[i.min(9)].1 += 1;
    }
    Some(tree)
}

#[derive(Default)]
struct Group {
    macros: Vec<u32>,
    sum: [i128; 2],
    count: i128,
}
pub(crate) fn bundles(s: &RoadScene, pins: &[(u32, u32)]) -> Vec<FlylineBundle> {
    let mut groups = HashMap::<u32, Group>::new();
    for &(n, i) in pins {
        if s.cells[i as usize].role.is_macro()
            && !matches!(
                s.nets[n as usize].class_kind,
                NetClassKind::Power | NetClassKind::Ground
            )
        {
            groups.entry(n).or_default().macros.push(i);
        }
    }
    for &(n, i) in pins {
        if let Some(g) = groups.get_mut(&n)
            && !s.cells[i as usize].role.is_macro()
        {
            let [x, y] = center(s.cells[i as usize].rect);
            g.sum[0] += i128::from(x);
            g.sum[1] += i128::from(y);
            g.count += 1;
        }
    }
    let mut pairs = BTreeMap::<(u32, Option<u32>, bool), ([i128; 2], u32)>::new();
    for (n, mut g) in groups {
        g.macros.sort_unstable();
        g.macros.dedup();
        let analog = s.nets[n as usize].is_analog;
        let first = g.macros[0];
        for &idx in &g.macros {
            if idx != first {
                pairs.entry((first, Some(idx), analog)).or_default().1 += 1;
            }
            if g.count > 0 {
                let (sum, count) = pairs.entry((idx, None, analog)).or_default();
                sum[0] += g.sum[0] / g.count;
                sum[1] += g.sum[1] / g.count;
                *count += 1;
            }
        }
    }
    let mut pairs: Vec<_> = pairs.into_iter().collect();
    pairs.sort_by_key(|(_, (_, w))| std::cmp::Reverse(*w));
    pairs
        .into_iter()
        .take(256)
        .map(|((i, j, is_analog), (sum, bit_width))| {
            let a = &s.cells[i as usize];
            let b = j.map(|j| &s.cells[j as usize]);
            FlylineBundle {
                from_name: a.name.clone(),
                from_dbu: center(a.rect),
                to_name: b.map_or("Standard cells", |c| &c.name).into(),
                to_dbu: b.map_or_else(
                    || sum.map(|v| (v / i128::from(bit_width)) as i64),
                    |c| center(c.rect),
                ),
                is_analog,
                bit_width,
            }
        })
        .collect()
}

pub(super) fn estimated_bundles(s: &RoadScene) -> Vec<FlylineBundle> {
    if s.nets.is_empty() || !s.cells.iter().any(|c| c.role.is_macro()) {
        return Vec::new();
    }
    let mut endpoints = HashMap::new();
    for (i, c) in s.cells.iter().enumerate() {
        endpoints.insert(center(c.rect), i as u32);
    }
    let mut pins = Vec::new();
    for (id, n) in s.nets.iter().enumerate() {
        if let Some(r) = n.bbox {
            for at in [[r.lx, r.ly], [r.ux, r.uy], [r.lx, r.uy], [r.ux, r.ly]] {
                if let Some(&i) = endpoints.get(&at) {
                    pins.push((id as u32, i));
                }
            }
        }
    }
    bundles(s, &pins)
}
