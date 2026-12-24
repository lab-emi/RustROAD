// SPDX-License-Identifier: Apache-2.0
//! Track router (`cpu_ref`, deterministic, single worker).
//!
//! 1. **Track graph.** Every routing layer gets its own track lines from the
//!    LEF PITCH/OFFSET (or a profile override). Along a track the nodes are
//!    the track lines of the layers it shares a via with ("stops"), so a via
//!    always lands on a node of both layers. Wrong-way edges join neighbouring
//!    tracks at a shared stop. Node ids are dense per layer; the graph holds no
//!    per-edge storage.
//! 2. **Pin access** (conflict aware). Each terminal climbs from its pin
//!    shapes to an on-graph node of the access layer through a small local
//!    lattice (pin coordinates plus the nearby track coordinates), reusing the
//!    LEF-rule access table, via variants and same-pin notch checks. The most
//!    constrained terminals go first; a terminal without a legal escape rips
//!    up the escapes of nearby terminals, takes its own first and lets them
//!    re-search (bounded).
//! 3. **Global routing.** A GCell grid with per-edge track capacity measured
//!    against fixed geometry. Nets are routed tree-wise with A*; overflowing
//!    nets are ripped up and re-routed with present and history costs for a
//!    bounded number of iterations (negotiated congestion). The dilated GCell
//!    set of each net is its guide.
//! 4. **Detailed routing.** A* on the track graph inside the guide (then an
//!    expanded box) with every wire and via checked against obstacles and
//!    other nets (`Spatial`). Nets that still fail are re-routed in a soft mode
//!    in which routed metal of other nets is passable at a cost; the nets it
//!    crosses are ripped up and queued, with node history raising the price of
//!    contested places (bounded rounds and rip-ups per net).
//! 5. **Output.** Wires are maximal collinear runs split at junctions, then the
//!    bounded same-net pass (`routing::cleanup`) and `routing::validate` run.
//!
//! Every search, queue and table is capped; see docs/scaling.md for the
//! memory estimate that `check_plan` and `route` enforce before allocating.
#[path = "route_cycle_repair.rs"]
mod cycle_repair;
#[path = "route_owner_repair.rs"]
mod owner_repair;
#[path = "prior_escape.rs"]
mod prior_escape;
#[path = "route_replay.rs"]
pub(crate) mod replay;
#[path = "route_straighten.rs"]
mod straighten;

use crate::route_rules;
use crate::route_search::{History, Search, State};
use crate::routing::{
    Access, AccessEntry, Blockage, BuildFx, LayerRect, RouteInput, RouteLimits, RouteStats, Routes,
    Soft, Spatial, SpatialQueryScratch, Terminal, TrackPlan, Via, ViaPair, WIRE, Wire,
    access_table_at, budget, contains, distance, expand, int, invalid, no_route, quartile_points,
    shifted, validate, via_pairs, wire_rect,
};
use crate::{Rect, Result};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

const NONE: u32 = u32::MAX;
/// Bytes per graph node held by the detailed search (cost, parent, move,
/// epoch tag, history).
const NODE_BYTES: u64 = 24;
/// Bytes per GCell (search state and guide marks) and per GCell edge.
const GCELL_BYTES: u64 = 56;
/// Bytes per spatial shape: the blockage (48), query mark (8), alive and
/// routed flags, rounded up.
const SHAPE_BYTES: u64 = 64;
/// Bytes per spatial bin entry: 8, doubled for vector growth.
const ENTRY_BYTES: u64 = 16;
/// Bytes per grid bin of one layer (head and tail entry index).
const GRID_BYTES: u64 = 8;
/// Shapes the router adds per terminal (escape, routed runs and vias,
/// ripped-up shapes that stay indexed; measured 13-16), and bin entries per
/// added shape (measured 2.4-4 over all shapes).
const SHAPES_PER_TERMINAL: u64 = 20;
const ENTRIES_PER_SHAPE: u64 = 4;
/// Output records per terminal (wires, vias, patches, access; measured
/// 5.2-7.0) and bytes per record across the output and the same-net groups.
const RECORDS_PER_TERMINAL: u64 = 10;
const RECORD_BYTES: u64 = 128;
/// Escape plans, hash/tree metadata, groups, guides and queues. Completed
/// wire/via vectors and the active net's raw topology are counted separately.
const ROUTED_BYTES_PER_TERMINAL: u64 = 768 - 3 * std::mem::size_of::<usize>() as u64;
const ACTIVE_TOPOLOGY_BYTES: u64 = 172;
const MAX_VIA_PAD_ENTRIES: usize = 1_000_000;
const MAX_TARGET_PROJECTIONS_PER_SINK: usize = 1024;
/// Preserve the existing new-owner price while evaluating same-round owner reuse.
/// Lowering this independently can accelerate searches but increase queue growth.
const NEW_OWNER_VIAS: u64 = 80;
/// A constrained trial should prefer short clear detours before displacing its owner.
const SINGLE_OWNER_VIAS: u64 = 4;
/// A scout may use less than, but never more than, the configured search budget.
const SOFT_SCOUT_EXPANSIONS: usize = 250_000;
/// Recover clear sink prefixes without unbounded exhaustive searches.
const REUSE_ONLY_EXPANSIONS: usize = 10_000;
/// Sorted window index plus construction headroom (one entry per terminal).
const WINDOW_INDEX_BYTES: u64 = 32;
/// Net-aware pin access: extra escape cost (DBU-equivalent) a top may have
/// over the cheapest one and still be chosen for being nearer the net.
const ACCESS_HINT_SLACK: u64 = 840;
/// Net-aware pin access looks at nets of at most this many terminals.
const ACCESS_HINT_TERMINALS: usize = 8;
/// Work for one optional upper-layer access scout, before ordinary fallback.
const UPPER_ACCESS_EXPANSIONS: usize = 2048;
type AccessKey = (u32, Vec<(u32, [i64; 2])>);
type AccessTables = BTreeMap<AccessKey, Vec<AccessEntry>>;

/// Inputs of one pin-access pass (`Router::reserve_pass`).
#[derive(Clone, Copy)]
struct AccessPass<'p, 'a> {
    terminals: &'p [&'a Terminal],
    /// Terminal indices, most constrained first.
    order: &'p [usize],
    /// Repair window of each terminal.
    windows: &'p [Rect],
    /// Net members for access preferences (empty: cheapest tops only).
    by_net: &'p HashMap<u32, Vec<usize>, BuildFx>,
    /// Escapes kept live from an earlier stage of pin access.
    retained_records: usize,
    started: std::time::Instant,
}

fn access_key(class: u32, origin: [i64; 2], points: &[(u32, [i64; 2])]) -> Result<AccessKey> {
    Ok((
        class,
        points
            .iter()
            .map(|&(layer, p)| {
                Ok((
                    layer,
                    [
                        int(i128::from(p[0]) - i128::from(origin[0]))?,
                        int(i128::from(p[1]) - i128::from(origin[1]))?,
                    ],
                ))
            })
            .collect::<Result<_>>()?,
    ))
}

/// A driver at a remote port need not be the geometric root of an undirected
/// wire tree. During repair, join central internal terminals first and ports
/// last. Reuse the group storage and charge partitioning plus bounded sorts.
fn repair_terminal_order(
    group: &mut [&Terminal],
    point: impl Fn(&Terminal) -> [i64; 2],
    work: &mut usize,
    cap: usize,
) -> Result<()> {
    if group.len() < 2 {
        return Ok(());
    }
    let cost = group
        .len()
        .checked_mul(group.len().ilog2() as usize + 1)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| budget("repair terminal-order work"))?;
    *work = work
        .checked_add(cost)
        .filter(|&n| n <= cap)
        .ok_or_else(|| budget("repair terminal-order work"))?;
    let mut internal = 0;
    for i in 0..group.len() {
        if group[i].class.is_some() {
            group.swap(i, internal);
            internal += 1;
        }
    }
    let central = if internal == 0 { group.len() } else { internal };
    group[..central].sort_unstable_by_key(|t| (point(t)[0], t.pin));
    let x = point(group[central / 2])[0];
    group[..central].sort_unstable_by_key(|t| (point(t)[1], t.pin));
    let y = point(group[central / 2])[1];
    group.sort_unstable_by_key(|t| {
        let p = point(t);
        (
            internal != 0 && t.class.is_none(),
            p[0].abs_diff(x).saturating_add(p[1].abs_diff(y)),
            !t.driver,
            t.pin,
        )
    });
    Ok(())
}

/// Prim connection order for the initial detailed route (Prim 1957, "Shortest
/// connection networks and some generalizations"): `group[0]` (the driver)
/// stays first; every later position takes the remaining terminal whose
/// point is nearest (L1) to any terminal already placed, ties broken by pin
/// id. A sequential router that joins each sink to the tree built so far then
/// grows a spanning tree close to the minimum one instead of zig-zagging in
/// pin-id order. Pure function of the points and pin ids; O(k^2) work, charged.
fn prim_terminal_order(
    group: &mut [&Terminal],
    point: impl Fn(&Terminal) -> [i64; 2],
    work: &mut usize,
    cap: usize,
) -> Result<()> {
    let k = group.len();
    if k < 3 {
        return Ok(());
    }
    *work = work
        .checked_add(
            k.checked_mul(k)
                .ok_or_else(|| budget("prim terminal-order work"))?,
        )
        .filter(|&n| n <= cap)
        .ok_or_else(|| budget("prim terminal-order work"))?;
    let points: Vec<[i64; 2]> = group.iter().map(|t| point(t)).collect();
    let l1 = |a: [i64; 2], b: [i64; 2]| a[0].abs_diff(b[0]).saturating_add(a[1].abs_diff(b[1]));
    // order[i]: index into `group` of the terminal at position i.
    let mut order: Vec<usize> = (0..k).collect();
    let mut best: Vec<u64> = points.iter().map(|&p| l1(p, points[0])).collect();
    for position in 1..k {
        let mut pick = position;
        for candidate in position + 1..k {
            let (c, p) = (order[candidate], order[pick]);
            if (best[c], group[c].pin) < (best[p], group[p].pin) {
                pick = candidate;
            }
        }
        order.swap(position, pick);
        let joined = points[order[position]];
        for &rest in &order[position + 1..] {
            best[rest] = best[rest].min(l1(points[rest], joined));
        }
    }
    let original: Vec<&Terminal> = group.to_vec();
    for (slot, index) in group.iter_mut().zip(order) {
        *slot = original[index];
    }
    Ok(())
}

fn alternate_repair_root(
    group: &mut [&Terminal],
    point: impl Fn(&Terminal) -> [i64; 2],
    work: &mut usize,
    cap: usize,
) -> Result<bool> {
    *work = work
        .checked_add(group.len())
        .filter(|&n| n <= cap)
        .ok_or_else(|| budget("alternate-root work"))?;
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let origin = point(first);
    let best = group
        .iter()
        .enumerate()
        .skip(1)
        .max_by_key(|(_, t)| {
            let at = point(t);
            (
                t.class.is_some(),
                t.driver,
                origin[0]
                    .abs_diff(at[0])
                    .saturating_add(origin[1].abs_diff(at[1])),
                Reverse(t.pin),
            )
        })
        .map(|(i, _)| i);
    if let Some(i) = best {
        group.swap(0, i);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn alternate_repair_root_by_distance(
    group: &mut [&Terminal],
    point: impl Fn(&Terminal) -> [i64; 2],
    work: &mut usize,
    cap: usize,
) -> Result<bool> {
    *work = work
        .checked_add(group.len())
        .filter(|&n| n <= cap)
        .ok_or_else(|| budget("alternate-root work"))?;
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let origin = point(first);
    let best = group
        .iter()
        .enumerate()
        .skip(1)
        .max_by_key(|(_, t)| {
            let at = point(t);
            (
                t.class.is_some(),
                origin[0]
                    .abs_diff(at[0])
                    .saturating_add(origin[1].abs_diff(at[1])),
                t.driver,
                Reverse(t.pin),
            )
        })
        .map(|(i, _)| i);
    if let Some(i) = best {
        group.swap(0, i);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Immutable x-interval index for pin-access repair. A query scans only
/// lower bounds in [query.lx - widest_window, query.ux], then checks y and
/// exact overlap. Every candidate and the one-time build are work charged.
struct WindowIndex {
    order: Vec<(i64, usize)>,
    width: i64,
}
impl WindowIndex {
    fn new(windows: &[Rect], work: &mut usize, cap: usize) -> Result<Self> {
        *work = work
            .checked_add(windows.len())
            .filter(|&n| n <= cap)
            .ok_or_else(|| budget("pin access window-index work"))?;
        let mut order = Vec::new();
        order
            .try_reserve_exact(windows.len())
            .map_err(|_| budget("pin access window index"))?;
        let mut width = 0;
        for (i, r) in windows.iter().enumerate() {
            width = width.max(
                r.ux.checked_sub(r.lx)
                    .ok_or_else(|| budget("pin access window span"))?,
            );
            order.push((r.lx, i));
        }
        order.sort_unstable();
        Ok(Self { order, width })
    }
    fn overlapping(
        &self,
        windows: &[Rect],
        query: Rect,
        work: &mut usize,
        cap: usize,
    ) -> Result<Vec<usize>> {
        let lo = query.lx.saturating_sub(self.width);
        let begin = self.order.partition_point(|&(x, _)| x < lo);
        let end = self.order.partition_point(|&(x, _)| x <= query.ux);
        *work = work
            .checked_add(end - begin)
            .filter(|&n| n <= cap)
            .ok_or_else(|| budget("pin access window-query work"))?;
        Ok(self.order[begin..end]
            .iter()
            .filter_map(|&(_, i)| {
                let r = windows[i];
                (r.lx <= query.ux && query.lx <= r.ux && r.ly <= query.uy && query.ly <= r.uy)
                    .then_some(i)
            })
            .collect())
    }
}

fn access_cache_limit(plan: &TrackPlan) -> u64 {
    (plan.memory_mib.saturating_mul(1 << 20) / 32).clamp(1 << 16, 64 << 20)
}

/// Upfront whole-route memory estimate (bytes) of the track router.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct MemoryEstimate {
    /// Held by the caller before routing (`RouteInput::held_bytes`).
    pub held: u64,
    /// Detailed-search arrays and GCell state.
    pub search: u64,
    /// The router's spatial index (grid, fixed and routed shapes, entries).
    pub spatial: u64,
    /// Routed state (per-net edges, escape plans, guides).
    pub routed: u64,
    /// Rule repair and validation: a second index over fixed shapes and the
    /// result, same-net groups and the output records.
    pub check: u64,
}
impl MemoryEstimate {
    pub fn total(&self) -> u64 {
        self.held
            .saturating_add(self.search)
            .saturating_add(self.spatial)
            .saturating_add(self.routed)
            .saturating_add(self.check)
    }
}

struct GLayer {
    layer: u32,
    vertical: bool,
    tracks: Vec<i64>,
    stops: Vec<i64>,
    base: usize,
}
struct GPair {
    lower: usize,
    upper: usize,
    kinds: Vec<usize>,
    lo_stop_up_track: Vec<u32>,
    lo_track_up_stop: Vec<u32>,
    up_stop_lo_track: Vec<u32>,
    up_track_lo_stop: Vec<u32>,
}
struct Graph {
    layers: Vec<GLayer>,
    slot: HashMap<u32, usize, BuildFx>,
    pairs: Vec<GPair>,
    len: usize,
}

/// Track coordinates of one layer inside the die (wire fully inside).
fn layer_tracks(input: &RouteInput, layer: u32, pitch: i64, offset: i64) -> Result<Vec<i64>> {
    let l = &input.layers[layer as usize];
    let vertical = l
        .vertical
        .ok_or_else(|| invalid("track layer is a cut layer"))?;
    let (lo, hi) = if vertical {
        (input.die.lx, input.die.ux)
    } else {
        (input.die.ly, input.die.uy)
    };
    let half = l.width / 2;
    let first = i128::from(lo) + i128::from(half);
    let k0 = (first - i128::from(offset) + i128::from(pitch) - 1).div_euclid(i128::from(pitch));
    let mut out = Vec::new();
    let mut k = k0;
    loop {
        let c = i128::from(offset) + k * i128::from(pitch);
        if c + i128::from(half) > i128::from(hi) {
            break;
        }
        out.push(int(c)?);
        if out.len() > (1 << 20) {
            return Err(budget("track count per layer"));
        }
        k += 1;
    }
    Ok(out)
}

fn index_of(v: &[i64], x: i64) -> u32 {
    v.binary_search(&x).map_or(NONE, |i| i as u32)
}

impl Graph {
    fn hop_distances(&self) -> Result<Vec<Vec<u16>>> {
        let n = self.layers.len();
        if n > 64 {
            return Err(budget("pin-access layer-hop table"));
        }
        let mut hops = vec![vec![u16::MAX; n]; n];
        for (i, row) in hops.iter_mut().enumerate() {
            row[i] = 0;
        }
        for pair in &self.pairs {
            hops[pair.lower][pair.upper] = 1;
            hops[pair.upper][pair.lower] = 1;
        }
        for via in 0..n {
            for from in 0..n {
                for to in 0..n {
                    hops[from][to] =
                        hops[from][to].min(hops[from][via].saturating_add(hops[via][to]));
                }
            }
        }
        Ok(hops)
    }
    fn new(input: &RouteInput, plan: &TrackPlan, limits: &RouteLimits) -> Result<Self> {
        let mut layers = Vec::new();
        let mut slot = HashMap::with_hasher(BuildFx);
        for (i, l) in input.layers.iter().enumerate() {
            let Some(vertical) = l.vertical else {
                continue;
            };
            let (pitch, offset) = plan
                .tracks
                .get(i)
                .copied()
                .flatten()
                .ok_or_else(|| invalid("routing layer without track pitch"))?;
            slot.insert(i as u32, layers.len());
            layers.push(GLayer {
                layer: i as u32,
                vertical,
                tracks: layer_tracks(input, i as u32, pitch, offset)?,
                stops: Vec::new(),
                base: 0,
            });
        }
        let mut pairs = Vec::new();
        for p in via_pairs(input) {
            let (lo, up) = (slot[&p.lower], slot[&p.upper]);
            if layers[lo].vertical == layers[up].vertical {
                return Err(invalid(
                    "track router needs alternating layer directions per via pair",
                ));
            }
            pairs.push(GPair {
                lower: lo,
                upper: up,
                kinds: p.kinds,
                lo_stop_up_track: Vec::new(),
                lo_track_up_stop: Vec::new(),
                up_stop_lo_track: Vec::new(),
                up_track_lo_stop: Vec::new(),
            });
        }
        let mut stops: Vec<BTreeSet<i64>> = vec![BTreeSet::new(); layers.len()];
        for p in &pairs {
            stops[p.lower].extend(layers[p.upper].tracks.iter().copied());
            stops[p.upper].extend(layers[p.lower].tracks.iter().copied());
        }
        let mut len = 0usize;
        for (l, s) in layers.iter_mut().zip(stops) {
            if s.is_empty() || l.tracks.is_empty() {
                return Err(invalid("track layer without tracks or via stops"));
            }
            l.stops = s.into_iter().collect();
            l.base = len;
            len = len
                .checked_add(
                    l.tracks
                        .len()
                        .checked_mul(l.stops.len())
                        .ok_or_else(|| budget("track graph size overflow"))?,
                )
                .ok_or_else(|| budget("track graph size overflow"))?;
            if len > limits.max_grid_nodes || len >= NONE as usize {
                return Err(budget("routing grid node count"));
            }
        }
        for p in &mut pairs {
            let (lo, up) = (&layers[p.lower], &layers[p.upper]);
            p.lo_stop_up_track = lo.stops.iter().map(|&c| index_of(&up.tracks, c)).collect();
            p.lo_track_up_stop = lo.tracks.iter().map(|&c| index_of(&up.stops, c)).collect();
            p.up_stop_lo_track = up.stops.iter().map(|&c| index_of(&lo.tracks, c)).collect();
            p.up_track_lo_stop = up.tracks.iter().map(|&c| index_of(&lo.stops, c)).collect();
        }
        Ok(Self {
            layers,
            slot,
            pairs,
            len,
        })
    }
    fn locate(&self, id: u32) -> (usize, usize, usize) {
        let i = id as usize;
        let l = self.layers.partition_point(|g| g.base <= i) - 1;
        let g = &self.layers[l];
        let k = i - g.base;
        (l, k / g.stops.len(), k % g.stops.len())
    }
    fn xy(&self, l: usize, t: usize, s: usize) -> [i64; 2] {
        let g = &self.layers[l];
        if g.vertical {
            [g.tracks[t], g.stops[s]]
        } else {
            [g.stops[s], g.tracks[t]]
        }
    }
    fn point(&self, id: u32) -> (u32, [i64; 2]) {
        let (l, t, s) = self.locate(id);
        (self.layers[l].layer, self.xy(l, t, s))
    }
    fn node(&self, l: usize, t: usize, s: usize) -> u32 {
        (self.layers[l].base + t * self.layers[l].stops.len() + s) as u32
    }
    fn find(&self, l: usize, p: [i64; 2]) -> Option<u32> {
        let g = &self.layers[l];
        let (c, a) = if g.vertical {
            (p[0], p[1])
        } else {
            (p[1], p[0])
        };
        let t = g.tracks.binary_search(&c).ok()?;
        let s = g.stops.binary_search(&a).ok()?;
        Some(self.node(l, t, s))
    }

    /// Nearest on-graph node lying on axis-aligned segment `a..=b` of layer `l`
    /// to `target`, handling both preferred-direction and wrong-way segments.
    pub(super) fn nearest_on_segment(
        &self,
        l: usize,
        a: [i64; 2],
        b: [i64; 2],
        target: [i64; 2],
    ) -> Option<(u32, [i64; 2])> {
        let g = &self.layers[l];
        let mut best: Option<(u64, u32, [i64; 2])> = None;
        let mut consider = |t: usize, s: usize| {
            let pt = if g.vertical {
                [g.tracks[t], g.stops[s]]
            } else {
                [g.stops[s], g.tracks[t]]
            };
            let dist = pt[0].abs_diff(target[0]) + pt[1].abs_diff(target[1]);
            let node = self.node(l, t, s);
            if best.is_none_or(|cur| (dist, node) < (cur.0, cur.1)) {
                best = Some((dist, node, pt));
            }
        };
        if g.vertical {
            if a[0] == b[0] {
                if let Ok(t) = g.tracks.binary_search(&a[0]) {
                    let (lo, hi) = (a[1].min(b[1]), a[1].max(b[1]));
                    let idx = g.stops.partition_point(|&v| v < target[1].clamp(lo, hi));
                    if idx < g.stops.len() && g.stops[idx] <= hi && g.stops[idx] >= lo {
                        consider(t, idx);
                    }
                    if idx > 0 && g.stops[idx - 1] >= lo && g.stops[idx - 1] <= hi {
                        consider(t, idx - 1);
                    }
                }
            } else if a[1] == b[1]
                && let Ok(s) = g.stops.binary_search(&a[1])
            {
                let (lo, hi) = (a[0].min(b[0]), a[0].max(b[0]));
                let idx = g.tracks.partition_point(|&v| v < target[0].clamp(lo, hi));
                if idx < g.tracks.len() && g.tracks[idx] <= hi && g.tracks[idx] >= lo {
                    consider(idx, s);
                }
                if idx > 0 && g.tracks[idx - 1] >= lo && g.tracks[idx - 1] <= hi {
                    consider(idx - 1, s);
                }
            }
        } else if a[1] == b[1] {
            if let Ok(t) = g.tracks.binary_search(&a[1]) {
                let (lo, hi) = (a[0].min(b[0]), a[0].max(b[0]));
                let idx = g.stops.partition_point(|&v| v < target[0].clamp(lo, hi));
                if idx < g.stops.len() && g.stops[idx] <= hi && g.stops[idx] >= lo {
                    consider(t, idx);
                }
                if idx > 0 && g.stops[idx - 1] >= lo && g.stops[idx - 1] <= hi {
                    consider(t, idx - 1);
                }
            }
        } else if a[0] == b[0]
            && let Ok(s) = g.stops.binary_search(&a[0])
        {
            let (lo, hi) = (a[1].min(b[1]), a[1].max(b[1]));
            let idx = g.tracks.partition_point(|&v| v < target[1].clamp(lo, hi));
            if idx < g.tracks.len() && g.tracks[idx] <= hi && g.tracks[idx] >= lo {
                consider(idx, s);
            }
            if idx > 0 && g.tracks[idx - 1] >= lo && g.tracks[idx - 1] <= hi {
                consider(idx - 1, s);
            }
        }
        best.map(|(_, node, pt)| (node, pt))
    }

    /// Add the two stops bracketing the root's preferred-axis coordinate.
    /// These are ordinary macro wires; callers run the same whole-span checks.
    fn target_neighbors(&self, id: u32, target: [i64; 2], out: &mut Vec<(u32, Move)>) -> usize {
        let (layer, track, _) = self.locate(id);
        let g = &self.layers[layer];
        let at = target[usize::from(g.vertical)];
        let right = g.stops.partition_point(|&p| p < at);
        let work = g.stops.len().max(1).ilog2() as usize + 1 + 2 * out.len();
        for stop in [
            right.checked_sub(1),
            (right < g.stops.len()).then_some(right),
        ]
        .into_iter()
        .flatten()
        {
            let next = self.node(layer, track, stop);
            if next != id && !out.iter().any(|&(n, _)| n == next) {
                out.push((next, Move::Along));
            }
        }
        work
    }
    /// Neighbours: (node, move) with move = WIRE (preferred), WRONG or via
    /// pair index. Writes into `out` and returns the count.
    fn neighbors(&self, id: u32, out: &mut Vec<(u32, Move)>) {
        out.clear();
        let (l, t, s) = self.locate(id);
        let g = &self.layers[l];
        if s > 0 {
            out.push((id - 1, Move::Along));
        }
        if s + 1 < g.stops.len() {
            out.push((id + 1, Move::Along));
        }
        // Additional straight, fully checked moves accelerate large open
        // channels. Unit moves remain available for every turn and obstacle.
        for jump in [16usize, 64, 256] {
            if s >= jump {
                out.push((id - jump as u32, Move::Along));
            }
            if s + jump < g.stops.len() {
                out.push((id + jump as u32, Move::Along));
            }
        }
        let n = g.stops.len() as u32;
        if t > 0 {
            out.push((id - n, Move::Wrong));
        }
        if t + 1 < g.tracks.len() {
            out.push((id + n, Move::Wrong));
        }
        for (pi, p) in self.pairs.iter().enumerate() {
            if p.lower == l {
                let (ut, us) = (p.lo_stop_up_track[s], p.lo_track_up_stop[t]);
                if ut != NONE && us != NONE {
                    out.push((self.node(p.upper, ut as usize, us as usize), Move::Via(pi)));
                }
            } else if p.upper == l {
                let (lt, ls) = (p.up_stop_lo_track[s], p.up_track_lo_stop[t]);
                if lt != NONE && ls != NONE {
                    out.push((self.node(p.lower, lt as usize, ls as usize), Move::Via(pi)));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Move {
    Along,
    Wrong,
    Via(usize),
}

/// Quartile landing points of many-rectangle pins, bounded: the centre of
/// every rectangle first, then the other quartile points, at most 128.
fn bounded_points(
    shapes: &[LayerRect],
    grid: i64,
    die: Option<Rect>,
) -> Result<Vec<(u32, [i64; 2])>> {
    if let Ok(points) = quartile_points(shapes, grid, die) {
        return Ok(points);
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for pass in 0..2 {
        for s in shapes {
            let all = quartile_points(std::slice::from_ref(s), grid, die)?;
            let pick: Vec<_> = if pass == 0 {
                all.into_iter().take(1).collect()
            } else {
                all.into_iter().skip(1).collect()
            };
            for p in pick {
                if out.len() < 128 && seen.insert(p) {
                    out.push(p);
                }
            }
        }
    }
    Ok(out)
}

/// Validate the plan against the input (called from `routing::preflight`).
pub(crate) fn check_plan(input: &RouteInput, plan: &TrackPlan) -> Result<()> {
    if !input.rules {
        return Err(invalid("track router requires LEF-rule mode"));
    }
    if input.layers.len().saturating_mul(input.vias.len()) > MAX_VIA_PAD_ENTRIES {
        return Err(budget("via-pad area table"));
    }
    if let Some(config) = &plan.single_owner_repair {
        config.validate(&RouteLimits::ceiling())?;
    }
    if let Some([lower, upper]) = plan.routing_layers
        && (lower > upper
            || [lower, upper].iter().any(|&layer| {
                input
                    .layers
                    .get(layer as usize)
                    .is_none_or(|l| l.vertical.is_none())
            })
            || !plan.allows_routing_layer(input.access_layer))
    {
        return Err(invalid(
            "signal-routing layer range or access layer outside range",
        ));
    }
    if plan.tracks.len() != input.layers.len()
        || plan.gcell <= 0
        || plan.global_iterations > 1000
        || plan.capacity_percent == 0
        || plan.capacity_percent > 100
        || plan.guide_margin > 64
        || plan.expand_margin > 256
        || plan.max_ripups_per_net > 10_000
        || plan.max_repair_rounds > 10_000_000
        || plan.via_cost == 0
        || plan.via_cost > 1 << 40
        || plan.wrong_way_factor == 0
        || plan.wrong_way_factor > 1000
        || !(1..=16).contains(&plan.heuristic_weight)
        || plan
            .repair_heuristic_weight
            .is_some_and(|weight| !(1..=16).contains(&weight))
        || plan.memory_mib == 0
        || plan.memory_mib > 65_536
        || plan.max_history_entries == 0
        || plan.max_history_entries > 64_000_000
    {
        return Err(invalid("track plan parameters"));
    }
    if let Some(qor) = &plan.qor {
        qor.validate(input.layers.len())?;
    }
    for (l, t) in input.layers.iter().zip(&plan.tracks) {
        match (l.vertical, t) {
            (Some(_), Some((pitch, offset))) => {
                if *pitch <= 0
                    || pitch % input.grid != 0
                    || offset % input.grid != 0
                    || *pitch < l.width
                {
                    return Err(invalid("track pitch/offset off the manufacturing grid"));
                }
            }
            (None, None) => {}
            _ => return Err(invalid("track plan layer kinds")),
        }
    }
    Ok(())
}

/// Number of track-graph nodes (validate() telemetry; no search state).
pub(crate) fn graph_nodes(input: &RouteInput, limits: &RouteLimits) -> Result<usize> {
    let plan = input
        .tracks
        .as_ref()
        .ok_or_else(|| invalid("track plan absent"))?;
    Ok(Graph::new(input, plan, limits)?.len)
}

/// Upfront whole-route estimate for this input (graph `nodes`, `gcells`),
/// computed without allocating router state: fixed bin entries are counted
/// shape by shape, the bin grid from the die and obstacle extent.
fn memory_estimate_limited(
    input: &RouteInput,
    nodes: usize,
    gcells: usize,
    limits: &RouteLimits,
) -> Result<MemoryEstimate> {
    let bin = crate::routing::bin_side(input)?;
    let (x0, x1, y0, y1, cells) = crate::routing::bin_extent(input, bin);
    let layers = input.layers.len() as u64;
    let slots = cells.saturating_mul(layers);
    let mode = crate::routing::bin_mode(input, cells);
    let page_side = crate::routing::BIN_PAGE_SIDE;
    let page_x = (x1.div_euclid(page_side) - x0.div_euclid(page_side) + 1) as u64;
    let page_y = (y1.div_euclid(page_side) - y0.div_euclid(page_side) + 1) as u64;
    let pages = page_x.saturating_mul(page_y).saturating_mul(layers);

    let mut fixed_entries = 0u64;
    for b in &input.obstacles {
        let span = |lo: i64, hi: i64| (hi.div_euclid(bin) - lo.div_euclid(bin) + 1).max(0) as u64;
        fixed_entries = fixed_entries
            .saturating_add(span(b.rect.lx, b.rect.ux).saturating_mul(span(b.rect.ly, b.rect.uy)));
    }
    let instance_index = crate::routing::instance_index_bytes(input, limits)?;
    let o = input.obstacles.len() as u64;
    let t = input.terminals.len() as u64;
    let fixed_records = input
        .obstacles
        .len()
        .saturating_add(input.instances.as_ref().map_or(0, |i| i.len()));
    let portal_shapes = input
        .vias
        .iter()
        .map(|v| v.shapes.len() as u64)
        .max()
        .unwrap_or(0);
    let added = t
        .saturating_mul(SHAPES_PER_TERMINAL.saturating_add(portal_shapes))
        .min(limits.max_obstacles.saturating_sub(fixed_records) as u64);
    let index = |shapes: u64| {
        // Both Spatial implementations enforce this before every insertion.
        // The checker cannot retain 2*max_segments shapes past this limit.
        let shapes = shapes.min(limits.max_obstacles.saturating_sub(fixed_records) as u64);
        let entries = fixed_entries.saturating_add(shapes.saturating_mul(ENTRIES_PER_SHAPE));
        let grid = match mode {
            crate::routing::BinMode::Sparse => slots.min(entries).saturating_mul(96),
            crate::routing::BinMode::Paged => pages.min(entries).saturating_mul(8320),
            crate::routing::BinMode::Dense => slots.saturating_mul(GRID_BYTES),
        };
        // Fixed rectangles are shared with RouteInput; only their query marks
        // are additional. Added geometry retains its full state allowance.
        grid.saturating_add(instance_index)
            .saturating_add(o.saturating_mul(16))
            .saturating_add(shapes.saturating_mul(SHAPE_BYTES))
            .saturating_add(
                fixed_entries
                    .saturating_add(shapes.saturating_mul(ENTRIES_PER_SHAPE))
                    .saturating_mul(ENTRY_BYTES),
            )
    };
    let records = t
        .saturating_mul(RECORDS_PER_TERMINAL)
        .min(limits.max_segments as u64);
    let (mut width, mut height) = (0i128, 0i128);
    for terminal in &input.terminals {
        if let Some(first) = terminal.shapes.first() {
            let (mut lx, mut ly, mut ux, mut uy) =
                (first.rect.lx, first.rect.ly, first.rect.ux, first.rect.uy);
            for s in &terminal.shapes[1..] {
                lx = lx.min(s.rect.lx);
                ly = ly.min(s.rect.ly);
                ux = ux.max(s.rect.ux);
                uy = uy.max(s.rect.uy);
            }
            width = width.max(i128::from(ux) - i128::from(lx));
            height = height.max(i128::from(uy) - i128::from(ly));
        }
    }
    // Only one escape's potential is live. Its axes consist of grid points
    // within the existing four-step halo, plus at most two end positions.
    let halo = i128::from(input.step.max(0)).saturating_mul(8);
    let grid = i128::from(input.grid.max(1));
    let axis_points = (width + halo) / grid + (height + halo) / grid + 4;
    let access_memory = u64::try_from(axis_points)
        .unwrap_or(u64::MAX)
        .saturating_mul(8)
        .saturating_add(layers.saturating_mul(layers).saturating_mul(2))
        .saturating_add(layers.saturating_mul(32))
        .saturating_add(
            if input
                .tracks
                .as_ref()
                .and_then(|plan| plan.qor.as_ref())
                .is_some_and(|q| q.short_net_access)
            {
                // Net member groups and the temporary frontier for a single scout.
                t.saturating_mul(96).saturating_add(2 << 20)
            } else {
                0
            },
        );
    let shapes_per_record = input
        .vias
        .iter()
        .map(|v| v.shapes.len() as u64)
        .max()
        .unwrap_or(1)
        .max(1);
    let rule_shapes = records.saturating_mul(shapes_per_record).saturating_add(
        input
            .terminals
            .iter()
            .map(|t| t.shapes.len() as u64)
            .sum::<u64>(),
    );
    let rule_grid_cells =
        (limits.max_rule_grid_cells as u64).min(rule_shapes.saturating_mul(2).saturating_pow(2));
    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
        eprintln!(
            "[troute] estimate inputs grid_cells {cells} layers {layers} fixed_entries {fixed_entries} obstacles {o} terminals {t} nodes {nodes} gcells {gcells} held {}",
            input.held_bytes
        );
    }
    Ok(MemoryEstimate {
        held: input.held_bytes,
        search: (if nodes <= crate::route_search::DENSE_NODES {
            (nodes as u64).saturating_mul(NODE_BYTES)
        } else {
            // Paged records keep at most 32 B per record of page storage
            // (`route_search::page_budget`); records beyond it overflow to a
            // hash map, as all sparse records did before pages.
            (nodes.min(limits.max_search_expansions.saturating_add(limits.max_heap)) as u64)
                .saturating_mul(64)
        })
        .saturating_add((nodes.min(limits.max_heap) as u64).saturating_mul(128))
        .saturating_add((gcells as u64).saturating_mul(GCELL_BYTES))
        .saturating_add(access_memory)
        .saturating_add(
            if input
                .tracks
                .as_ref()
                .and_then(|plan| plan.qor.as_ref())
                .is_some_and(|q| q.dense_net_order)
            {
                // Cached sort keys and the two GCell occupancy arrays.
                t.saturating_mul(48)
                    .saturating_add((gcells as u64).saturating_mul(16))
            } else {
                0
            },
        )
        .saturating_add(
            if input
                .tracks
                .as_ref()
                .is_some_and(|p| p.own_pin_index.is_some())
            {
                input.layers.len() as u64 * 64
            } else {
                0
            },
        )
        .saturating_add(layers.saturating_mul(input.vias.len() as u64 + 32))
        .saturating_add(crate::routing_target::memory_bytes(
            limits.max_target_segments,
        ))
        .saturating_add(
            input
                .tracks
                .as_ref()
                .and_then(|p| p.single_owner_repair.as_ref())
                .map_or(0, |config| {
                    config.working_bytes(
                        limits,
                        input.vias.iter().map(|v| v.shapes.len()).max().unwrap_or(1),
                    )
                }),
        ),
        spatial: index(added),
        routed: t
            // Bounded set of nets already considered for local cycle repair.
            .saturating_mul(ROUTED_BYTES_PER_TERMINAL + 64)
            .saturating_add(
                t.saturating_mul(portal_shapes.saturating_add(1))
                    .saturating_mul(8),
            )
            .saturating_add(t.saturating_mul(WINDOW_INDEX_BYTES))
            .saturating_add(records.saturating_mul(96))
            .saturating_add(
                if input
                    .tracks
                    .as_ref()
                    .and_then(|p| p.qor.as_ref())
                    .is_some_and(|q| q.atomic_eager_repair)
                {
                    // Keep the staged routes until the whole group can commit.
                    // Per-search scratch and the spatial index are separate.
                    (ATOMIC_REPAIR_MAX_SHAPES as u64)
                        .saturating_mul(ATOMIC_REPAIR_MAX_OWNERS as u64 * 160)
                } else {
                    0
                },
            )
            .saturating_add(
                (nodes.min(limits.max_segments).min(limits.max_active_nodes) as u64)
                    .saturating_mul(ACTIVE_TOPOLOGY_BYTES),
            )
            .saturating_add(access_cache_limit(
                input.tracks.as_ref().expect("track plan"),
            ))
            .saturating_add(if nodes <= crate::route_search::DENSE_NODES {
                0
            } else {
                (nodes
                    .min(limits.max_expansions)
                    .min(input.tracks.as_ref().unwrap().max_history_entries)
                    as u64)
                    .saturating_mul(32)
            }),
        check: index(records.saturating_mul(2))
            .saturating_add(records.saturating_mul(RECORD_BYTES))
            .saturating_add(rule_grid_cells.saturating_mul(64))
            .saturating_add(if input.layers.iter().any(|l| l.wide_spacing.is_some()) {
                // One retained Rect plus the worst-case component Vec and
                // its capacity growth; storage is shared across threads.
                rule_shapes
                    .min(limits.max_obstacles as u64)
                    .saturating_mul(96)
                    .saturating_add(16 * 1024 * 1024)
            } else {
                0
            }),
    })
}

/// `memory_estimate` for a track-router input (graph and GCell counts
/// derived as `route` derives them); `None` without a track plan.
pub(crate) fn estimate_for(
    input: &RouteInput,
    limits: &RouteLimits,
) -> Result<Option<MemoryEstimate>> {
    let Some(plan) = input.tracks.as_ref() else {
        return Ok(None);
    };
    let graph = Graph::new(input, plan, limits)?;
    let cells = Cells::new(input.die, plan.gcell)?;
    memory_estimate_limited(input, graph.len, cells.len(), limits).map(Some)
}

/// Extra validation storage once completed output records are already resident.
pub(crate) fn validation_working_bytes(
    input: &RouteInput,
    out: &Routes,
    limits: &RouteLimits,
) -> Result<u64> {
    let estimate = estimate_for(input, limits)?.ok_or_else(|| invalid("track plan absent"))?;
    let assumed_records = (input.terminals.len() as u64)
        .saturating_mul(RECORDS_PER_TERMINAL)
        .min(limits.max_segments as u64);
    let records = out
        .wires
        .len()
        .saturating_add(out.vias.len())
        .saturating_add(out.patches.len())
        .saturating_add(out.access.len()) as u64;
    Ok(estimate
        .check
        .saturating_sub(assumed_records.saturating_mul(RECORD_BYTES))
        // Pin uniqueness, net counts and compact terminal coverage indices.
        .saturating_add((input.terminals.len() as u64).saturating_mul(32))
        .saturating_add(records.saturating_mul(24))
        .saturating_add(
            (limits.max_active_nodes as u64)
                .saturating_mul(16)
                .saturating_mul(std::mem::size_of::<crate::route_rules::Shape>() as u64),
        )
        .saturating_add((limits.max_rule_violations as u64).saturating_mul(1024)))
}

/// GCell grid over the die.
struct Cells {
    lx: i64,
    ly: i64,
    g: i64,
    nx: usize,
    ny: usize,
}
impl Cells {
    fn new(die: Rect, g: i64) -> Result<Self> {
        let nx = usize::try_from(
            (i128::from(die.ux) - i128::from(die.lx) + i128::from(g) - 1) / i128::from(g),
        )
        .map_err(|_| budget("gcell count"))?;
        let ny = usize::try_from(
            (i128::from(die.uy) - i128::from(die.ly) + i128::from(g) - 1) / i128::from(g),
        )
        .map_err(|_| budget("gcell count"))?;
        if nx == 0 || ny == 0 || nx.saturating_mul(ny) > 16_000_000 {
            return Err(budget("gcell grid size"));
        }
        Ok(Self {
            lx: die.lx,
            ly: die.ly,
            g,
            nx,
            ny,
        })
    }
    fn of(&self, p: [i64; 2]) -> u32 {
        let x = ((p[0] - self.lx) / self.g).clamp(0, self.nx as i64 - 1) as usize;
        let y = ((p[1] - self.ly) / self.g).clamp(0, self.ny as i64 - 1) as usize;
        (y * self.nx + x) as u32
    }
    fn len(&self) -> usize {
        self.nx * self.ny
    }
    fn xy(&self, c: u32) -> (usize, usize) {
        (c as usize % self.nx, c as usize / self.nx)
    }
    /// Horizontal-crossing edges first ((x,y)-(x+1,y)), then vertical.
    fn edges(&self) -> usize {
        (self.nx - 1) * self.ny + self.nx * (self.ny - 1)
    }
    fn edge(&self, a: u32, b: u32) -> usize {
        let ((ax, ay), (bx, by)) = (self.xy(a), self.xy(b));
        if ay == by {
            ay * (self.nx - 1) + ax.min(bx)
        } else {
            (self.nx - 1) * self.ny + ay.min(by) * self.nx + ax
        }
    }
    fn neighbors(&self, c: u32, out: &mut Vec<u32>) {
        out.clear();
        let (x, y) = self.xy(c);
        if x > 0 {
            out.push(c - 1);
        }
        if x + 1 < self.nx {
            out.push(c + 1);
        }
        if y > 0 {
            out.push(c - self.nx as u32);
        }
        if y + 1 < self.ny {
            out.push(c + self.nx as u32);
        }
    }
}

/// Uncommitted escape geometry produced by read-only parallel pin-access search.
#[derive(Clone)]
pub(super) struct RawPlan {
    pub(super) access: Access,
    pub(super) top: u32,
    pub(super) top_via: bool,
    pub(super) portal_shapes: u8,
    pub(super) wires: Box<[Wire]>,
    pub(super) vias: Box<[Via]>,
    pub(super) blockages: Vec<Blockage>,
}

/// Uncommitted net route produced by read-only parallel detailed search.
struct RawNetRoute {
    wires: Vec<Wire>,
    vias: Vec<Via>,
    rects: Vec<(u32, Rect)>,
}

enum RawOutcome {
    Routed(RawNetRoute),
    Failed,
    Limited { swap_first_two: bool },
}

/// Thread-local reusable buffers for read-only pin-access search.
struct AccessScratch {
    spatial: SpatialQueryScratch,
    xs: Vec<i64>,
    ys: Vec<i64>,
    dx: Vec<u64>,
    dy: Vec<u64>,
    hops: Vec<u64>,
    visited: Vec<(u64, u32, u32, u32)>,
    epoch: u32,
    heap: BinaryHeap<Reverse<(u64, u64, u32)>>,
    pin_by_layer: Vec<Vec<Rect>>,
    table_kinds: HashMap<(u32, [i64; 2]), usize, BuildFx>,
    next: Vec<(u32, Option<usize>)>,
    listed: Vec<usize>,
    metal: Vec<Rect>,
}

impl AccessScratch {
    fn new(num_layers: usize) -> Self {
        Self {
            spatial: SpatialQueryScratch::default(),
            xs: Vec::with_capacity(64),
            ys: Vec::with_capacity(64),
            dx: Vec::with_capacity(64),
            dy: Vec::with_capacity(64),
            hops: Vec::with_capacity(8),
            visited: Vec::with_capacity(2048),
            epoch: 0,
            heap: BinaryHeap::with_capacity(256),
            pin_by_layer: vec![Vec::new(); num_layers],
            table_kinds: HashMap::with_hasher(BuildFx),
            next: Vec::with_capacity(8),
            listed: Vec::with_capacity(8),
            metal: Vec::with_capacity(8),
        }
    }
}

fn pot_cost(dx: &[u64], dy: &[u64], hops: &[u64], id: u32) -> Result<u64> {
    let pl = dx.len() * dy.len();
    let cell = id as usize % pl;
    dx[cell % dx.len()]
        .checked_add(dy[cell / dx.len()])
        .and_then(|d| d.checked_add(hops[id as usize / pl]))
        .ok_or_else(|| budget("pin-access lower-bound cost"))
}

/// Thread-local scratch state for parallel read-only hard detailed routing.
struct DetailWorker {
    search: Search,
    epoch: u32,
    heap: crate::route_queue::Pending,
    gmark: Vec<u32>,
    gepoch: u32,
    spatial_scratch: SpatialQueryScratch,
    nbuf: Vec<(u32, Move)>,
    via_kinds: Vec<usize>,
}

impl DetailWorker {
    fn new(graph_len: usize, search_limit: usize, heap_limit: usize, cells_len: usize) -> Self {
        Self {
            search: Search::new_sparse(graph_len, search_limit),
            epoch: 0,
            heap: crate::route_queue::Pending::new(heap_limit),
            gmark: vec![0; cells_len],
            gepoch: 0,
            spatial_scratch: SpatialQueryScratch::default(),
            nbuf: Vec::with_capacity(8),
            via_kinds: Vec::with_capacity(8),
        }
    }

    fn mark_region(&mut self, cells: &Cells, guide: &[u32], expand_by: Option<usize>) {
        self.gepoch = self.gepoch.wrapping_add(1);
        if self.gepoch == 0 {
            self.gmark.fill(0);
            self.gepoch = 1;
        }
        match expand_by {
            None => {
                for &c in guide {
                    self.gmark[c as usize] = self.gepoch;
                }
            }
            Some(m) => {
                let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
                for &c in guide {
                    let (x, y) = cells.xy(c);
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
                let (x0, y0) = (x0.saturating_sub(m), y0.saturating_sub(m));
                let (x1, y1) = ((x1 + m).min(cells.nx - 1), (y1 + m).min(cells.ny - 1));
                for y in y0..=y1 {
                    let row = y * cells.nx;
                    for x in x0..=x1 {
                        self.gmark[row + x] = self.gepoch;
                    }
                }
            }
        }
    }

    fn mark_region_corridor(&mut self, cells: &Cells, guide: &[u32], m: usize) {
        self.gepoch = self.gepoch.wrapping_add(1);
        if self.gepoch == 0 {
            self.gmark.fill(0);
            self.gepoch = 1;
        }
        for &c in guide {
            let (x, y) = cells.xy(c);
            let (x0, y0) = (x.saturating_sub(m), y.saturating_sub(m));
            let (x1, y1) = ((x + m).min(cells.nx - 1), (y + m).min(cells.ny - 1));
            for yy in y0..=y1 {
                let row = yy * cells.nx;
                for xx in x0..=x1 {
                    self.gmark[row + xx] = self.gepoch;
                }
            }
        }
    }
}

/// Reusable read-only access search for placement. Build the obstacle
/// snapshot without the movable cell being tested. Orientation-specific
/// access classes include that master's other pins and internal blockages.
/// A successful query certifies local escapes only, not global routability.
pub struct PinAccessChecker<'a> {
    router: Router<'a>,
}

impl<'a> PinAccessChecker<'a> {
    pub fn new(input: &'a RouteInput, limits: &'a RouteLimits) -> Result<Self> {
        crate::routing::preflight(input, limits)?;
        let plan = input
            .tracks
            .as_ref()
            .ok_or_else(|| invalid("pin access needs a track plan"))?;
        let graph = Graph::new(input, plan, limits)?;
        let cells = Cells::new(input.die, plan.gcell)?;
        if memory_estimate_limited(input, graph.len, cells.len(), limits)?.total()
            > plan.memory_mib.saturating_mul(1 << 20)
        {
            return Err(budget("pin access memory estimate"));
        }
        let router = Router::prepared(input, limits, graph, cells)?;
        Ok(Self { router })
    }

    /// Check all signal pins together at an integer DBU origin. Supply pins
    /// in a stable master order. Invalid classes and exhausted search limits
    /// are errors, never a successful access result.
    pub fn pins_accessible_at(
        &self,
        pins: &[crate::own_pins::CandidatePin],
        origin: [i64; 2],
    ) -> Result<bool> {
        let r = &self.router;
        let input = r.input;
        if pins.is_empty() || pins.len() > r.limits.max_obstacles || pins.len() > u32::MAX as usize
        {
            return Err(invalid("candidate pin count"));
        }
        if origin.iter().any(|x| x.rem_euclid(input.grid) != 0) {
            return Ok(false);
        }
        let mut scratch = AccessScratch::new(input.layers.len());
        let mut work = 0usize;
        let mut expansions = 0;
        let mut reserved = Vec::<Blockage>::new();
        let tables = AccessTables::new();
        for (i, pin) in pins.iter().enumerate() {
            let t = pin.at(input, origin, i as u32)?;
            let class = &input.access_classes[pin.class as usize];
            let mut avoid = Vec::new();
            for s in &class.blockers {
                let rule = &input.layers[s.layer as usize];
                avoid.push(LayerRect {
                    layer: s.layer,
                    rect: expand(shifted(s.rect, origin)?, rule.spacing)?,
                });
            }
            work = work
                .checked_add(reserved.len() + class.blockers.len())
                .filter(|&w| w <= r.limits.max_comparisons)
                .ok_or_else(|| budget("candidate pin work"))?;
            for b in &reserved {
                if b.net != Some(pin.net) {
                    avoid.push(LayerRect {
                        layer: b.layer,
                        rect: expand(b.rect, input.layers[b.layer as usize].spacing)?,
                    });
                }
            }
            for s in &t.shapes {
                if !contains(input.die, [s.rect.lx, s.rect.ly])
                    || !contains(input.die, [s.rect.ux, s.rect.uy])
                {
                    return Ok(false);
                }
                if r.spatial
                    .probe_with_scratch(&mut scratch.spatial, &mut work, s.layer, s.rect, t.net)?
                    .is_none()
                    || overlaps_any(&avoid, s.layer, s.rect, &mut work, r.limits.max_comparisons)?
                {
                    return Ok(false);
                }
            }
            let (plan, w, e) = r.escape_avoiding_readonly(
                &mut scratch,
                work,
                expansions,
                &t,
                &tables,
                &avoid,
                &[],
                None,
            )?;
            let Some(plan) = plan else { return Ok(false) };
            work += w;
            expansions += e;
            if reserved.len().saturating_add(plan.blockages.len()) > r.limits.max_obstacles {
                return Err(budget("candidate pin escape geometry"));
            }
            reserved.extend(plan.blockages);
        }
        Ok(true)
    }
}

/// Refine only a failed search's local axes. Intermediate escape vertices
/// may sit halfway between tracks, but every landing remains on the
/// manufacturing grid and every escape top is still a real graph node.
fn half_tracks(axis: &mut Vec<i64>, coords: &[i64], grid: i64) {
    for pair in coords.windows(2) {
        let mid = pair[0].midpoint(pair[1]);
        if let Some(at) = mid.checked_sub(mid.rem_euclid(grid))
            && at > pair[0]
            && at < pair[1]
        {
            axis.push(at);
        }
    }
}

/// A committed pin escape: geometry plus the on-graph top node.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Plan {
    pub(super) access: Access,
    pub(super) top: u32,
    /// A further via at `top` would stack: the escape reaches it through a
    /// via, or its own top-layer metal is below the layer's AREA.
    pub(super) top_via: bool,
    /// Search-only via envelopes at the end of `shapes`.
    pub(super) portal_shapes: u8,
    pub(super) wires: Box<[Wire]>,
    pub(super) vias: Box<[Via]>,
    pub(super) shapes: Box<[usize]>,
    /// True when the escape geometry is already carried by an imported prior
    /// net route (lazy escape materialization if the net is rejected or ripped).
    pub(super) prior_backed: bool,
}

fn nearest_axis(axis: &[i64], point: i64) -> u64 {
    let right = axis.partition_point(|&x| x < point);
    axis.get(right)
        .into_iter()
        .chain(right.checked_sub(1).and_then(|i| axis.get(i)))
        .map(|&x| point.abs_diff(x))
        .min()
        .unwrap_or(0)
}

struct Router<'a> {
    input: &'a RouteInput,
    plan: &'a TrackPlan,
    heuristic_weight_override: Option<u64>,
    close_expanded: bool,
    last_search_touched_guide: bool,
    query_indices_override: Option<crate::routing::QueryIndices>,
    /// Replay-only counterfactual; normal routing permits all routed owners.
    allowed_victim: Option<u32>,
    /// The partner a net yields to after a two-net rip cycle: the soft search
    /// treats that partner's metal as blocked instead of ripping it.
    protected: Option<u32>,
    trial_search_limit: Option<usize>,
    trial_expansion_limit: Option<usize>,
    deferred_history: Option<Vec<u32>>,
    /// Ordinary soft routing updates history immediately, recording old values
    /// only while a replaceable candidate is being constructed.
    recorded_history: Option<Vec<(u32, u16)>>,
    single_owner_stats: Option<crate::routing::SingleOwnerRepairStats>,
    limits: &'a RouteLimits,
    graph: Graph,
    access_hops: Vec<Vec<u16>>,
    target_costs: crate::routing_target::CostModel,
    /// Wire-step multiplier per input layer, thousandths (1000 = legacy).
    layer_milli: Vec<u64>,
    /// Via step cost per graph via pair (legacy: `via_cost` for every pair).
    pair_via: Vec<u64>,
    /// Same-layer turn surcharge (0 = legacy).
    bend_cost: u64,
    /// Wrong-way multiplier of detailed searches during post-route via
    /// reduction (`RouteQor::via_reduction`); `None` uses the plan's.
    wrong_way_override: Option<u64>,
    /// Terminals whose access portals were released (`RouteQor::release_portals`).
    portals_released: HashSet<u32, BuildFx>,
    /// Skip requiring/reserving upper-layer access portals when reserving
    /// escapes in the presence of already-routed prior/detailed wires.
    pub(super) skip_portals: bool,
    /// Tests only: hinted terminals keep their hints after a failed escape
    /// (no fallback to the cheapest top), to reproduce the livelock the
    /// fallback removes.
    #[cfg(test)]
    keep_hints_after_repair: bool,
    /// Tests only: a failed net-aware access pass fails pin access instead
    /// of being redone without hints.
    #[cfg(test)]
    no_access_retry: bool,
    /// Net-aware pin-access passes that failed and were redone without hints.
    access_retries: usize,
    cells: Cells,
    spatial: Spatial<'a>,
    pairs: Vec<ViaPair>,
    slots: HashMap<u32, usize>,
    expansions: usize,
    // Detailed search state.
    search: Search,
    epoch: u32,
    history: History,
    gmark: Vec<u32>,
    gepoch: u32,
    /// Per input layer: may two vias stack through it (every via pad on the
    /// layer meets the LEF AREA alone)?
    stack_ok: Vec<bool>,
    /// Actual via-kind pad area certificates, indexed by layer then kind.
    via_pad_ok: Vec<Vec<bool>>,
    /// Per input layer: wire run (DBU) between an entering and a leaving via
    /// on a layer that is not `stack_ok` (AREA / width, rounded up).
    min_run: Vec<u64>,
    /// Minimum-run stack rule of the current net in ordinary searches:
    /// 0 off, 1 routed stacks (an escape stack only costs more), 2 both.
    area_level: u8,
    access_entries: usize,
    access_cache_bytes: u64,
    /// Rule-repair notch zones by net: within them a relaxed net is searched
    /// with the strict same-net rule (no near misses), so a repeated notch or
    /// patched wide-metal pair cannot be rebuilt identically. Empty before
    /// rule repair; at most `MAX_NOTCH_ZONES` in total.
    notch_zones: BTreeMap<u32, Vec<LayerRect>>,
    /// Rule-repair exclusions by net. A search tests near misses only against
    /// committed metal, so a notch between two parts of one path survives
    /// strict re-routing unchanged. Own metal may not enter these rectangles;
    /// dropped if they wall the net in. Shares `MAX_NOTCH_ZONES`.
    own_exclusions: BTreeMap<u32, Vec<LayerRect>>,
    /// Trace mode: why prior nets were not kept.
    prior_rejects: Option<BTreeMap<String, usize>>,
}

/// Search lower bound of the detailed router for per-pair via prices, a
/// wrong-way multiplier and per-input-layer wire multipliers.
fn target_cost_model(
    graph: &Graph,
    pair_via: &[u64],
    wrong: u64,
    layer_milli: &[u64],
) -> Result<crate::routing_target::CostModel> {
    crate::routing_target::CostModel::weighted(
        &graph.layers.iter().map(|l| l.vertical).collect::<Vec<_>>(),
        &graph
            .pairs
            .iter()
            .zip(pair_via)
            .map(|(p, &cost)| (p.lower, p.upper, cost))
            .collect::<Vec<_>>(),
        wrong,
        &graph
            .layers
            .iter()
            .map(|l| layer_milli[l.layer as usize])
            .collect::<Vec<_>>(),
    )
}

/// Completed net geometry; the active search alone retains raw grid edges.
#[derive(Default, Clone)]
struct NetRoute {
    wires: Vec<Wire>,
    vias: Vec<Via>,
    shapes: Vec<usize>,
}
impl NetRoute {
    fn segments(&self) -> usize {
        self.wires.len().saturating_add(self.vias.len())
    }
}

fn retain_route(
    routes: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    net: u32,
    route: NetRoute,
    limit: usize,
) -> Result<()> {
    let count = retained_edges.saturating_sub(routes.get(&net).map_or(0, NetRoute::segments));
    let count = count
        .checked_add(route.segments())
        .filter(|&n| n <= limit)
        .ok_or_else(|| budget("retained routing-segment limit"))?;
    routes.insert(net, route);
    *retained_edges = count;
    Ok(())
}

fn remove_route(
    routes: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    net: u32,
) -> Option<NetRoute> {
    let route = routes.remove(&net)?;
    *retained_edges -= route.segments();
    Some(route)
}

enum Outcome {
    Routed(NetRoute, Vec<u32>),
    Failed(u32),
    Limited(u32),
}

impl<'a> Router<'a> {
    fn prepared(
        input: &'a RouteInput,
        limits: &'a RouteLimits,
        graph: Graph,
        cells: Cells,
    ) -> Result<Self> {
        let plan = input
            .tracks
            .as_ref()
            .ok_or_else(|| invalid("track plan absent"))?;
        let pairs = via_pairs(input);
        let mut slots = HashMap::new();
        let mut k = 0usize;
        for (i, l) in input.layers.iter().enumerate() {
            if l.vertical.is_some() {
                slots.insert(i as u32, k);
                k += 1;
            }
        }
        let n = graph.len;
        let gl = cells.len();
        let access_hops = graph.hop_distances()?;
        // Step prices: legacy unit multipliers unless quality controls set them.
        let layer_milli: Vec<u64> = (0..input.layers.len() as u32)
            .map(|l| plan.qor.as_ref().map_or(1000, |q| q.layer_milli(l)))
            .collect();
        let pair_via: Vec<u64> = graph
            .pairs
            .iter()
            .map(|p| {
                let upper = graph.layers[p.upper].layer;
                match plan.qor.as_ref().map(|q| q.via_milli(upper)) {
                    None | Some(1000) => plan.via_cost,
                    Some(milli) => plan.via_cost.saturating_mul(milli) / 1000,
                }
            })
            .collect();
        let target_costs =
            target_cost_model(&graph, &pair_via, plan.wrong_way_factor, &layer_milli)?;
        let bend_cost = plan.qor.as_ref().map_or(0, |q| q.bend_cost);
        let mut r = Router {
            input,
            plan,
            heuristic_weight_override: None,
            close_expanded: input.terminals.len() > 64,
            last_search_touched_guide: false,
            query_indices_override: None,
            allowed_victim: None,
            protected: None,
            trial_search_limit: None,
            trial_expansion_limit: None,
            deferred_history: None,
            recorded_history: None,
            single_owner_stats: plan
                .single_owner_repair
                .as_ref()
                .map(|_| Default::default()),
            limits,
            graph,
            access_hops,
            target_costs,
            layer_milli,
            pair_via,
            bend_cost,
            wrong_way_override: None,
            portals_released: HashSet::with_hasher(BuildFx),
            skip_portals: false,
            #[cfg(test)]
            keep_hints_after_repair: false,
            #[cfg(test)]
            no_access_retry: false,
            access_retries: 0,
            cells,
            spatial: Spatial::new(input, limits)?,
            pairs,
            slots,
            expansions: 0,
            search: Search::new(
                n,
                limits
                    .max_search_expansions
                    .saturating_add(limits.max_heap)
                    .min(n),
            )?,
            epoch: 0,
            history: History::new(
                n,
                limits.max_expansions.min(n).min(plan.max_history_entries),
            )?,
            gmark: vec![0; gl],
            gepoch: 0,
            stack_ok: vec![true; input.layers.len()],
            via_pad_ok: vec![vec![true; input.vias.len()]; input.layers.len()],
            min_run: vec![0; input.layers.len()],
            area_level: if plan.area_stacks { 2 } else { 0 },
            access_entries: 0,
            access_cache_bytes: 0,
            notch_zones: BTreeMap::new(),
            own_exclusions: BTreeMap::new(),
            prior_rejects: std::env::var_os("RUSTROAD_ROUTE_TRACE").map(|_| BTreeMap::new()),
        };
        for (i, l) in input.layers.iter().enumerate() {
            let Some(min) = l.min_area else {
                continue;
            };
            r.min_run[i] = u64::try_from(min)
                .unwrap_or(0)
                .div_ceil(l.width.max(1) as u64);
            for (kind, via) in input.vias.iter().enumerate() {
                let pads: Vec<_> = via
                    .shapes
                    .iter()
                    .filter(|s| s.layer == i as u32)
                    .map(|s| s.rect)
                    .collect();
                r.via_pad_ok[i][kind] = pads.is_empty()
                    || route_rules::union_area(&pads, &mut r.spatial.work, limits.max_comparisons)?
                        >= i128::from(min);
            }
            r.stack_ok[i] = r.via_pad_ok[i].iter().all(|&enough| enough);
        }
        Ok(r)
    }

    fn width(&self, layer: u32) -> i64 {
        self.input.layers[layer as usize].width
    }
    /// Drop the access portals of a routed net's terminals (opt-in). Each
    /// terminal is released once, so a shape slot reused after compaction is
    /// never removed by a later release.
    fn release_portals(&mut self, terminals: &[&Terminal], plans: &HashMap<u32, Plan>) {
        if !self
            .plan
            .qor
            .as_ref()
            .is_some_and(|q| q.release_portals || q.drop_portals)
        {
            return;
        }
        for t in terminals {
            let plan = &plans[&t.pin];
            if plan.portal_shapes == 0 || !self.portals_released.insert(t.pin) {
                continue;
            }
            for &id in plan
                .shapes
                .iter()
                .rev()
                .take(usize::from(plan.portal_shapes))
            {
                self.spatial.remove(id);
            }
        }
    }
    fn note_history(&mut self, node: u32) -> Result<()> {
        if let Some(pending) = &mut self.deferred_history {
            if pending.len() >= self.limits.max_active_nodes {
                return Err(budget("single-owner deferred history cap"));
            }
            pending
                .try_reserve(1)
                .map_err(|_| budget("single-owner deferred history allocation"))?;
            pending.push(node);
            Ok(())
        } else {
            if let Some(recorded) = &mut self.recorded_history {
                if recorded.len() >= self.limits.max_active_nodes {
                    return Err(budget("soft history journal cap"));
                }
                recorded
                    .try_reserve(1)
                    .map_err(|_| budget("soft history journal allocation"))?;
                recorded.push((node, self.history.get(node)));
            }
            self.history.increment(node)
        }
    }
    fn detail_weight(&self, soft: bool) -> u64 {
        self.heuristic_weight_override.unwrap_or_else(|| {
            if soft {
                self.plan
                    .repair_heuristic_weight
                    .unwrap_or(self.plan.heuristic_weight)
            } else {
                self.plan.heuristic_weight
            }
        })
    }
    fn escape_pad_ok(&self, plan: &Plan) -> bool {
        let (layer, at) = self.graph.point(plan.top);
        plan.vias.iter().any(|v| {
            v.at == at
                && self.input.vias[v.kind as usize]
                    .shapes
                    .iter()
                    .any(|s| s.layer == layer)
                && self.via_pad_ok[layer as usize][v.kind as usize]
        })
    }

    /// Protect one usable upward via while the rest of the pin escapes are
    /// reserved. Its envelope is search geometry only, never output metal.
    #[allow(clippy::too_many_arguments)]
    fn access_portal_readonly(
        &self,
        scratch: &mut SpatialQueryScratch,
        work: &mut usize,
        slot: usize,
        at: [i64; 2],
        net: u32,
        incoming_ok: bool,
        avoid: &[LayerRect],
    ) -> Result<Option<usize>> {
        let layer = self.graph.layers[slot].layer as usize;
        for pair in &self.graph.pairs {
            if pair.lower != slot || self.graph.find(pair.upper, at).is_none() {
                continue;
            }
            'portal: for &kind in &pair.kinds {
                if !avoid.is_empty() {
                    for shape in &self.input.vias[kind].shapes {
                        if overlaps_any(
                            avoid,
                            shape.layer,
                            shifted(shape.rect, at)?,
                            work,
                            self.limits.max_comparisons,
                        )? {
                            continue 'portal;
                        }
                    }
                }
                if !incoming_ok && !self.via_pad_ok[layer][kind] {
                    continue;
                }
                if self
                    .spatial
                    .via_probe_with_scratch(scratch, work, kind, at, net)?
                    .is_some()
                {
                    return Ok(Some(kind));
                }
            }
        }
        Ok(None)
    }
    /// Runtime guard: the process's peak resident set (where the platform
    /// reports it) must stay within `memory_mib`; checked at phase
    /// boundaries and every 65536 expansions.
    fn guard(&self, what: &str) -> Result<()> {
        let cap = self.plan.memory_mib.saturating_mul(1 << 20);
        match crate::memory::peak_rss_bytes() {
            Some(rss) if rss > cap => Err(budget(&format!(
                "memory_mib {}: peak resident set {} MiB at {what}",
                self.plan.memory_mib,
                rss >> 20
            ))),
            _ => Ok(()),
        }
    }
    fn tick(&mut self, search: &mut usize, what: &str, pin: u32, net: u32) -> Result<()> {
        *search += 1;
        self.expansions += 1;
        if self.expansions.is_multiple_of(1 << 16) {
            self.guard(what)?;
        }
        if *search > self.limits.max_search_expansions {
            return Err(budget(&format!(
                "routing expansion limit: per-search {what}, pin {pin} net {net}"
            )));
        }
        if self.expansions > self.limits.max_expansions {
            return Err(budget(&format!(
                "routing expansion limit: total {what}, pin {pin} net {net}"
            )));
        }
        Ok(())
    }

    // ---------------------------------------------------------------- access

    /// On-graph points of the pin layers inside the shapes (absolute).
    fn graph_points(&self, shapes: &[LayerRect]) -> Vec<(u32, [i64; 2])> {
        let mut out = BTreeSet::new();
        for s in shapes {
            let Some(&l) = self.graph.slot.get(&s.layer) else {
                continue;
            };
            let g = &self.graph.layers[l];
            let (clo, chi, alo, ahi) = if g.vertical {
                (s.rect.lx, s.rect.ux, s.rect.ly, s.rect.uy)
            } else {
                (s.rect.ly, s.rect.uy, s.rect.lx, s.rect.ux)
            };
            let t0 = g.tracks.partition_point(|&c| c < clo);
            let t1 = g.tracks.partition_point(|&c| c <= chi);
            let s0 = g.stops.partition_point(|&c| c < alo);
            let s1 = g.stops.partition_point(|&c| c <= ahi);
            for t in t0..t1 {
                for st in s0..s1 {
                    if out.len() >= 256 {
                        break;
                    }
                    out.insert((s.layer, self.graph.xy(l, t, st)));
                }
            }
        }
        out.into_iter().collect()
    }

    /// Ensure the cached access table for `t` is present in `tables`.
    /// Returns `Ok(true)` if the cache was cleared during insertion.
    fn ensure_access_table(&mut self, t: &Terminal, tables: &mut AccessTables) -> Result<bool> {
        let Some((class, origin)) = t.class else {
            return Ok(false);
        };
        let on_graph = self.graph_points(&t.shapes);
        let key = access_key(class, origin, &on_graph)?;
        if tables.contains_key(&key) {
            return Ok(false);
        }
        let c = &self.input.access_classes[class as usize];
        let mut points: Vec<(u32, [i64; 2])> = bounded_points(&c.shapes, self.input.grid, None)?;
        let known: HashSet<_, BuildFx> = points.iter().copied().collect();
        for &r in &key.1 {
            if !known.contains(&r) {
                points.push(r);
            }
        }
        let mut work = 0usize;
        let table = access_table_at(
            self.input,
            &self.slots,
            &self.pairs,
            c,
            &points,
            &mut work,
            self.limits,
        )?;
        let bytes = (table.capacity() * std::mem::size_of::<AccessEntry>()) as u64
            + table
                .iter()
                .map(|e| (e.kinds.capacity() * std::mem::size_of::<usize>() + 16) as u64)
                .sum::<u64>()
            + (key.1.capacity() * std::mem::size_of::<(u32, [i64; 2])>()) as u64
            + 256;
        let cap = access_cache_limit(self.plan);
        if bytes > cap {
            return Err(budget("single pin access table memory limit"));
        }
        let mut cleared = false;
        if self.access_cache_bytes.saturating_add(bytes) > cap {
            self.spatial.work = self
                .spatial
                .work
                .checked_add(self.access_entries)
                .filter(|&n| n <= self.limits.max_comparisons)
                .ok_or_else(|| budget("access cache work limit"))?;
            tables.clear();
            self.access_entries = 0;
            self.access_cache_bytes = 0;
            cleared = true;
        }
        self.access_entries = self
            .access_entries
            .checked_add(table.len())
            .filter(|&n| n <= self.limits.max_segments)
            .ok_or_else(|| budget("pin access cache-entry limit"))?;
        self.spatial.work = self
            .spatial
            .work
            .checked_add(work)
            .filter(|&n| n <= self.limits.max_comparisons)
            .ok_or_else(|| budget("routing comparison limit"))?;
        self.access_cache_bytes += bytes;
        tables.insert(key, table);
        Ok(cleared)
    }

    /// Start points (layer, point, cost, table kinds) of one terminal using a
    /// pre-populated read-only access table cache.
    #[allow(clippy::type_complexity)]
    fn starts_readonly(
        &self,
        t: &Terminal,
        tables: &AccessTables,
        with_via_kinds: bool,
    ) -> Result<Vec<(u32, [i64; 2], u64, Option<Vec<usize>>)>> {
        let step = self.input.step as u64;
        let generic = bounded_points(&t.shapes, self.input.grid, Some(self.input.die))?;
        let on_graph = self.graph_points(&t.shapes);
        let mut starts = Vec::new();
        if let Some((class, origin)) = t.class {
            let key = access_key(class, origin, &on_graph)?;
            if let Some(entries) = tables.get(&key) {
                let allowed: HashSet<_, BuildFx> =
                    generic.iter().chain(&on_graph).copied().collect();
                let graph: HashSet<_, BuildFx> = on_graph.iter().copied().collect();
                for e in entries {
                    let p = [
                        int(i128::from(e.at[0]) + i128::from(origin[0]))?,
                        int(i128::from(e.at[1]) + i128::from(origin[1]))?,
                    ];
                    if allowed.contains(&(e.layer, p)) && contains(self.input.die, p) {
                        let cost = match (graph.contains(&(e.layer, p)), e.fits) {
                            (true, true) => 0,
                            (false, false) => step,
                            _ => step / 2,
                        };
                        starts.push((e.layer, p, cost, with_via_kinds.then(|| e.kinds.clone())));
                    }
                }
            }
        }
        if starts.is_empty() {
            let graph: HashSet<_, BuildFx> = on_graph.iter().copied().collect();
            for &(l, p) in on_graph.iter().chain(&generic) {
                if starts
                    .iter()
                    .any(|s: &(u32, [i64; 2], u64, _)| s.0 == l && s.1 == p)
                {
                    continue;
                }
                let half = self.width(l) / 2;
                let square = Rect {
                    lx: p[0] - half,
                    ly: p[1] - half,
                    ux: p[0] + half,
                    uy: p[1] + half,
                };
                let fits = t.shapes.iter().any(|s| {
                    s.layer == l
                        && s.rect.lx <= square.lx
                        && s.rect.ly <= square.ly
                        && s.rect.ux >= square.ux
                        && s.rect.uy >= square.uy
                });
                let cost = match (graph.contains(&(l, p)), fits) {
                    (true, true) => 0,
                    (true, false) => step / 2,
                    _ => step,
                };
                starts.push((l, p, cost, None));
            }
        }
        Ok(starts)
    }

    /// Start points (layer, point, cost, table kinds) of one terminal.
    #[allow(clippy::type_complexity)]
    fn starts(
        &mut self,
        t: &Terminal,
        tables: &mut AccessTables,
        with_via_kinds: bool,
    ) -> Result<Vec<(u32, [i64; 2], u64, Option<Vec<usize>>)>> {
        self.ensure_access_table(t, tables)?;
        self.starts_readonly(t, tables, with_via_kinds)
    }

    fn commit_raw_plan(&mut self, raw: RawPlan) -> Result<Plan> {
        let mut shapes = Vec::with_capacity(raw.blockages.len());
        for blockage in raw.blockages {
            shapes.push(self.spatial.add_fixed(blockage)?);
        }
        Ok(Plan {
            access: raw.access,
            top: raw.top,
            top_via: raw.top_via,
            portal_shapes: raw.portal_shapes,
            wires: raw.wires,
            vias: raw.vias,
            shapes: shapes.into_boxed_slice(),
            prior_backed: false,
        })
    }

    /// Materialize real escape plans for any terminal of a net whose escape
    /// was lazily backed by a prior route (e.g. if the prior route was
    /// rejected or ripped up during repair).
    fn ensure_net_plans(
        &mut self,
        terminals: &[&'a Terminal],
        plans: &mut HashMap<u32, Plan>,
        retained_records: usize,
    ) -> Result<()> {
        let missing: Vec<&'a Terminal> = terminals
            .iter()
            .copied()
            .filter(|t| plans.get(&t.pin).is_some_and(|p| p.prior_backed))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let prev = self.skip_portals;
        self.skip_portals = true;
        let reserved = self.reserve_after(&missing, retained_records);
        self.skip_portals = prev;
        plans.extend(reserved?);
        Ok(())
    }

    /// Escape search whose metal above the pin layer stays off `avoid`, the
    /// landing footprints of neighbouring pins that this escape displaced.
    /// With `area_stacks`, an escape whose own top metal meets AREA is tried
    /// first; the ordinary escape remains the fallback for a crowded pin.
    fn escape_avoiding(
        &mut self,
        t: &Terminal,
        tables: &mut AccessTables,
        avoid: &[LayerRect],
        hint: &[Rect],
        preferred_slot: Option<usize>,
    ) -> Result<Option<Plan>> {
        self.ensure_access_table(t, tables)?;
        let mut scratch = AccessScratch::new(self.input.layers.len());
        let base_work = self.spatial.work;
        let base_exp = self.expansions;
        let (raw, work_delta, exp_delta) = self.escape_avoiding_readonly(
            &mut scratch,
            base_work,
            base_exp,
            t,
            tables,
            avoid,
            hint,
            preferred_slot,
        )?;
        self.spatial.work = self
            .spatial
            .work
            .checked_add(work_delta)
            .filter(|&w| w <= self.limits.max_comparisons)
            .ok_or_else(|| budget("routing comparison limit"))?;
        self.expansions = self
            .expansions
            .checked_add(exp_delta)
            .filter(|&e| e <= self.limits.max_expansions)
            .ok_or_else(|| {
                budget(&format!(
                    "routing expansion limit: total pin access, pin {} net {}",
                    t.pin, t.net
                ))
            })?;
        match raw {
            Some(raw) => Ok(Some(self.commit_raw_plan(raw)?)),
            None => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn escape_avoiding_readonly(
        &self,
        scratch: &mut AccessScratch,
        base_work: usize,
        base_exp: usize,
        t: &Terminal,
        tables: &AccessTables,
        avoid: &[LayerRect],
        hint: &[Rect],
        preferred_slot: Option<usize>,
    ) -> Result<(Option<RawPlan>, usize, usize)> {
        let normal_slot = self.graph.slot[&self.input.access_layer];
        let mut work = base_work;
        let mut exp_delta = 0usize;
        let upper = self
            .graph
            .layers
            .get(normal_slot + 1)
            .filter(|g| self.plan.allows_routing_layer(g.layer))
            .filter(|_| self.access_hops[normal_slot][normal_slot + 1] == 1)
            .map(|_| normal_slot + 1);
        // Keep the ordinary escape unchanged whenever possible. A blocked
        // portal can still escape via an off-track cut and turn one layer up.
        for (slot, refine) in [
            (preferred_slot, false),
            (Some(normal_slot), false),
            (Some(normal_slot), true),
            (upper, true),
        ] {
            let Some(slot) = slot else { continue };
            for require_area in [true, false] {
                if require_area && !self.plan.area_stacks {
                    continue;
                }
                if let Some(plan) = self.escape_search_readonly(
                    scratch,
                    &mut work,
                    &mut exp_delta,
                    base_exp,
                    t,
                    tables,
                    avoid,
                    hint,
                    slot,
                    require_area,
                    refine,
                )? {
                    return Ok((Some(plan), work - base_work, exp_delta));
                }
            }
        }
        Ok((None, work - base_work, exp_delta))
    }

    #[allow(clippy::too_many_arguments)]
    fn escape_search_readonly(
        &self,
        scratch: &mut AccessScratch,
        work: &mut usize,
        exp_delta: &mut usize,
        base_exp: usize,
        t: &Terminal,
        tables: &AccessTables,
        avoid: &[LayerRect],
        hint: &[Rect],
        access_slot: usize,
        require_area: bool,
        refine: bool,
    ) -> Result<Option<RawPlan>> {
        let input = self.input;
        let mut starts = self.starts_readonly(t, tables, true)?;
        if refine {
            // Quartiles can miss the legal interval by one manufacturing
            // grid step on a short pin. Include the two inset endpoints and
            // center on each axis, snapping inwards to fit the pin metal.
            for s in &t.shapes {
                let half = self.width(s.layer) / 2;
                let axis = |a: i64, b: i64| {
                    let lo = a.saturating_add(half);
                    let hi = b.saturating_sub(half);
                    let snap = |v: i64| v.saturating_sub(v.rem_euclid(input.grid));
                    [
                        snap(lo.saturating_add(input.grid - 1)),
                        snap(lo.midpoint(hi)),
                        snap(hi),
                    ]
                };
                for x in axis(s.rect.lx, s.rect.ux) {
                    for y in axis(s.rect.ly, s.rect.uy) {
                        let at = [x, y];
                        if starts.len() < 256
                            && contains(s.rect, at)
                            && contains(input.die, at)
                            && !starts.iter().any(|a| a.0 == s.layer && a.1 == at)
                        {
                            starts.push((s.layer, at, input.step as u64, None));
                        }
                    }
                }
            }
        }
        if starts.is_empty() {
            return Ok(None);
        }
        let upper_scout = access_slot != self.graph.slot[&input.access_layer];
        let pin_slot = starts
            .iter()
            .filter_map(|s| self.graph.slot.get(&s.0).copied())
            .min()
            .ok_or_else(|| invalid("terminal without a routing-layer shape"))?;
        let above = pin_slot >= access_slot;
        let slots: Vec<usize> = if above {
            vec![pin_slot]
        } else {
            (pin_slot..=access_slot).collect()
        };
        let goal_slot = if above { pin_slot } else { access_slot };
        let reach = input
            .step
            .checked_mul(4)
            .ok_or_else(|| invalid("access radius overflow"))?;
        let bounds = expand(
            Rect {
                lx: starts.iter().map(|p| p.1[0]).min().unwrap(),
                ly: starts.iter().map(|p| p.1[1]).min().unwrap(),
                ux: starts.iter().map(|p| p.1[0]).max().unwrap(),
                uy: starts.iter().map(|p| p.1[1]).max().unwrap(),
            },
            reach,
        )?;
        scratch.xs.clear();
        scratch.ys.clear();
        for s in &starts {
            scratch.xs.push(s.1[0]);
            scratch.ys.push(s.1[1]);
        }
        for &l in &slots {
            let g = &self.graph.layers[l];
            let (cs, ss) = (&g.tracks, &g.stops);
            let (xv, yv) = if g.vertical { (cs, ss) } else { (ss, cs) };
            let x0 = xv.partition_point(|&x| x < bounds.lx);
            let x1 = xv.partition_point(|&x| x <= bounds.ux);
            let y0 = yv.partition_point(|&y| y < bounds.ly);
            let y1 = yv.partition_point(|&y| y <= bounds.uy);
            scratch.xs.extend_from_slice(&xv[x0..x1]);
            scratch.ys.extend_from_slice(&yv[y0..y1]);
            if refine {
                half_tracks(&mut scratch.xs, &xv[x0..x1], input.grid);
                half_tracks(&mut scratch.ys, &yv[y0..y1], input.grid);
            }
        }
        scratch.xs.sort_unstable();
        scratch.xs.dedup();
        scratch.ys.sort_unstable();
        scratch.ys.dedup();
        let goal = &self.graph.layers[goal_slot];
        let (gx, gy) = if goal.vertical {
            (&goal.tracks, &goal.stops)
        } else {
            (&goal.stops, &goal.tracks)
        };
        scratch.dx.clear();
        scratch
            .dx
            .extend(scratch.xs.iter().map(|&x| nearest_axis(gx, x)));
        scratch.dy.clear();
        scratch
            .dy
            .extend(scratch.ys.iter().map(|&y| nearest_axis(gy, y)));
        scratch.hops.clear();
        for &s in &slots {
            let n = self.access_hops[s][goal_slot];
            let h = if n == u16::MAX {
                0
            } else {
                u64::from(n)
                    .checked_mul(input.step as u64)
                    .ok_or_else(|| budget("pin-access layer-hop cost"))?
            };
            scratch.hops.push(h);
        }
        let nx = scratch.xs.len();
        let ny = scratch.ys.len();
        let plane = nx.saturating_mul(ny);
        let local_len = plane.saturating_mul(slots.len());
        if local_len > self.limits.max_grid_nodes.min(u32::MAX as usize) {
            return Err(budget("pin access lattice"));
        }
        if scratch.pin_by_layer.len() < input.layers.len() {
            scratch
                .pin_by_layer
                .resize_with(input.layers.len(), Vec::new);
        }
        for slot_shapes in &mut scratch.pin_by_layer {
            slot_shapes.clear();
        }
        for s in &t.shapes {
            if let Some(slot_shapes) = scratch.pin_by_layer.get_mut(s.layer as usize) {
                slot_shapes.push(s.rect);
            }
        }
        scratch.table_kinds.clear();
        for (si, (l, p, _, k)) in starts.iter().enumerate() {
            if k.is_some() {
                scratch.table_kinds.insert((*l, *p), si);
            }
        }
        scratch.heap.clear();
        scratch.epoch = scratch.epoch.wrapping_add(1);
        if scratch.epoch == 0 {
            scratch.visited.fill((u64::MAX, NONE, WIRE, 0));
            scratch.epoch = 1;
        }
        if scratch.visited.len() < local_len {
            scratch.visited.resize(local_len, (u64::MAX, NONE, WIRE, 0));
        }
        let epoch = scratch.epoch;
        let local_id = |xs: &[i64], ys: &[i64], li: usize, p: [i64; 2]| -> Option<u32> {
            let x = xs.binary_search(&p[0]).ok()?;
            let y = ys.binary_search(&p[1]).ok()?;
            Some((li * xs.len() * ys.len() + y * xs.len() + x) as u32)
        };
        let local_at = |xs: &[i64], ys: &[i64], id: u32| -> (usize, [i64; 2]) {
            let i = id as usize;
            let pl = xs.len() * ys.len();
            let k = i % pl;
            (i / pl, [xs[k % xs.len()], ys[k / xs.len()]])
        };
        let mut visited_count = 0usize;
        for (layer, at, cost, _) in &starts {
            let Some(&gs) = self.graph.slot.get(layer) else {
                continue;
            };
            let Some(li) = slots.iter().position(|s| *s == gs) else {
                continue;
            };
            let half = self.width(*layer) / 2;
            let r = Rect {
                lx: at[0] - half,
                ly: at[1] - half,
                ux: at[0] + half,
                uy: at[1] + half,
            };
            if self
                .spatial
                .probe_with_scratch(&mut scratch.spatial, work, *layer, r, t.net)?
                .is_some()
            {
                let id = local_id(&scratch.xs, &scratch.ys, li, *at).unwrap();
                let entry = &mut scratch.visited[id as usize];
                let old_cost = if entry.3 == epoch { entry.0 } else { u64::MAX };
                if old_cost > *cost {
                    if old_cost == u64::MAX {
                        visited_count += 1;
                    }
                    *entry = (*cost, NONE, WIRE, epoch);
                    scratch.heap.push(Reverse((
                        cost.saturating_add(pot_cost(&scratch.dx, &scratch.dy, &scratch.hops, id)?),
                        *cost,
                        id,
                    )));
                }
            }
        }
        let hint_slack = (input.step as u64).clamp(420, ACCESS_HINT_SLACK);
        let mut found = None;
        let mut search = 0usize;
        let mut first_goal: Option<u64> = None;
        let mut best_goal: Option<((u64, u64, u32), Option<usize>)> = None;
        while let Some(Reverse((priority, cost, id))) = scratch.heap.pop() {
            if first_goal.is_some_and(|c| priority > c.saturating_add(hint_slack)) {
                break;
            }
            let cur_v = scratch.visited[id as usize];
            if cur_v.3 != epoch || cur_v.0 != cost {
                continue;
            }
            let (li, at) = local_at(&scratch.xs, &scratch.ys, id);
            if self.plan.wrong_way_factor >= 1
                && let (Some(fg), Some(((best_key, _, _), _))) = (first_goal, best_goal)
            {
                let near_at = hint
                    .iter()
                    .map(|r| {
                        at[0].abs_diff(at[0].clamp(r.lx, r.ux))
                            + at[1].abs_diff(at[1].clamp(r.ly, r.uy))
                    })
                    .min()
                    .unwrap_or(0);
                let c_max = u128::from(fg.saturating_add(hint_slack));
                let lhs =
                    2u128 * (u128::from(cost) + u128::from(scratch.hops[li]) + u128::from(near_at));
                if lhs > u128::from(best_key) + c_max {
                    continue;
                }
            }
            if slots[li] == goal_slot && self.graph.find(goal_slot, at).is_some() {
                let needs_portal = !self.skip_portals
                    && !above
                    && self.graph.pairs.iter().any(|p| p.lower == goal_slot);
                let incoming = cur_v.2;
                let goal_layer = self.graph.layers[goal_slot].layer;
                let enough = if require_area && !self.stack_ok[goal_layer as usize] {
                    scratch.metal.clear();
                    let mut cur = id;
                    for _ in 0..64 {
                        let (_, parent, kind, _) = scratch.visited[cur as usize];
                        if parent == NONE {
                            break;
                        }
                        let (cl, cp) = local_at(&scratch.xs, &scratch.ys, cur);
                        if slots[cl] != goal_slot {
                            break;
                        }
                        if kind == WIRE {
                            scratch.metal.push(wire_rect(
                                &Wire {
                                    net: t.net,
                                    layer: goal_layer,
                                    start: local_at(&scratch.xs, &scratch.ys, parent).1,
                                    end: cp,
                                },
                                self.width(goal_layer),
                            )?);
                        } else {
                            for pad in &input.vias[kind as usize].shapes {
                                if pad.layer == goal_layer {
                                    scratch.metal.push(shifted(pad.rect, cp)?);
                                }
                            }
                            break;
                        }
                        cur = parent;
                    }
                    match input.layers[goal_layer as usize].min_area {
                        Some(min) => {
                            route_rules::union_area(
                                &scratch.metal,
                                work,
                                self.limits.max_comparisons,
                            )? >= i128::from(min)
                        }
                        None => true,
                    }
                } else {
                    incoming == WIRE || self.via_pad_ok[goal_layer as usize][incoming as usize]
                };
                let portal = if needs_portal {
                    self.access_portal_readonly(
                        &mut scratch.spatial,
                        work,
                        goal_slot,
                        at,
                        t.net,
                        enough,
                        avoid,
                    )?
                } else {
                    None
                };
                if !needs_portal || portal.is_some() {
                    if hint.is_empty() {
                        found = Some((id, portal));
                        break;
                    }
                    let near = hint
                        .iter()
                        .map(|r| {
                            at[0].abs_diff(at[0].clamp(r.lx, r.ux))
                                + at[1].abs_diff(at[1].clamp(r.ly, r.uy))
                        })
                        .min()
                        .unwrap_or(0);
                    let key = (cost.saturating_add(near.saturating_mul(2)), cost, id);
                    if best_goal.is_none_or(|(b, _)| key < b) {
                        best_goal = Some((key, portal));
                    }
                    first_goal.get_or_insert(cost);
                }
            }
            if upper_scout
                && search >= UPPER_ACCESS_EXPANSIONS.min(self.limits.max_search_expansions)
            {
                break;
            }
            search += 1;
            *exp_delta += 1;
            if search > self.limits.max_search_expansions {
                return Err(budget(&format!(
                    "routing expansion limit: per-search pin access, pin {} net {}",
                    t.pin, t.net
                )));
            }
            if base_exp.saturating_add(*exp_delta) > self.limits.max_expansions {
                return Err(budget(&format!(
                    "routing expansion limit: total pin access, pin {} net {}",
                    t.pin, t.net
                )));
            }
            let layer = self.graph.layers[slots[li]].layer;
            let short_run = if slots[li] == pin_slot || self.stack_ok[layer as usize] {
                false
            } else {
                let need = self.min_run[layer as usize];
                let mut cur = id;
                let origin = at;
                let mut short = true;
                for _ in 0..64 {
                    *work = work
                        .checked_add(1)
                        .filter(|&n| n <= self.limits.max_comparisons)
                        .ok_or_else(|| budget("pin access area work"))?;
                    let (_, parent, kind, _) = scratch.visited[cur as usize];
                    if parent == NONE {
                        short = false;
                        break;
                    }
                    if kind != WIRE {
                        short = !self.via_pad_ok[layer as usize][kind as usize];
                        break;
                    }
                    let point = local_at(&scratch.xs, &scratch.ys, parent).1;
                    if origin[0]
                        .abs_diff(point[0])
                        .max(origin[1].abs_diff(point[1]))
                        >= need
                    {
                        short = false;
                        break;
                    }
                    cur = parent;
                }
                short
            };
            let cell = id as usize % plane;
            let (xi, yi) = (cell % nx, cell / nx);
            scratch.next.clear();
            if xi > 0 {
                scratch.next.push((id - 1, None));
            }
            if xi + 1 < nx {
                scratch.next.push((id + 1, None));
            }
            if yi > 0 {
                scratch.next.push((id - nx as u32, None));
            }
            if yi + 1 < ny {
                scratch.next.push((id + nx as u32, None));
            }
            for (pi, p) in self.pairs.iter().enumerate() {
                let other = if p.lower == layer {
                    p.upper
                } else if p.upper == layer {
                    p.lower
                } else {
                    continue;
                };
                let Some(&os) = self.graph.slot.get(&other) else {
                    continue;
                };
                if let Some(oi) = slots.iter().position(|s| *s == os) {
                    scratch
                        .next
                        .push(((oi * plane + yi * nx + xi) as u32, Some(pi)));
                }
            }
            for ni in 0..scratch.next.len() {
                let (nid, via) = scratch.next[ni];
                let (_, q) = local_at(&scratch.xs, &scratch.ys, nid);
                if !contains(bounds, q) {
                    continue;
                }
                let length = if via.is_some() {
                    input.step as u64
                } else {
                    let along = input.layers[layer as usize].vertical == Some(at[0] == q[0]);
                    distance(at, q)?
                        .checked_mul(if along { 1 } else { self.plan.wrong_way_factor })
                        .ok_or_else(|| budget("pin access wrong-way cost"))?
                };
                let nc = cost
                    .checked_add(length)
                    .ok_or_else(|| budget("access cost overflow"))?;
                let old_nv = scratch.visited[nid as usize];
                if old_nv.3 == epoch && old_nv.0 <= nc {
                    continue;
                }
                let next_prio =
                    nc.saturating_add(pot_cost(&scratch.dx, &scratch.dy, &scratch.hops, nid)?);
                if let Some(fg) = first_goal {
                    let c_max_u64 = fg.saturating_add(hint_slack);
                    if next_prio > c_max_u64 {
                        continue;
                    }
                    if self.plan.wrong_way_factor >= 1
                        && let Some(((best_key, _, _), _)) = best_goal
                    {
                        let nli = nid as usize / plane;
                        let near_q = hint
                            .iter()
                            .map(|r| {
                                q[0].abs_diff(q[0].clamp(r.lx, r.ux))
                                    + q[1].abs_diff(q[1].clamp(r.ly, r.uy))
                            })
                            .min()
                            .unwrap_or(0);
                        let lhs = 2u128
                            * (u128::from(nc) + u128::from(scratch.hops[nli]) + u128::from(near_q));
                        if lhs > u128::from(best_key) + u128::from(c_max_u64) {
                            continue;
                        }
                    }
                }
                let kind = if let Some(pi) = via {
                    let pair = &self.pairs[pi];
                    let (_, parent, incoming, _) = scratch.visited[id as usize];
                    let direction = if parent == NONE {
                        None
                    } else if incoming == WIRE {
                        Some(local_at(&scratch.xs, &scratch.ys, parent).1[0] == at[0])
                    } else {
                        self.pad_direction(incoming as usize, layer)
                    };
                    let pre_sorted =
                        pair.escape_kinds(pair.lower == layer, self.plan.area_stacks, direction);
                    let listed: &[usize] = match scratch.table_kinds.get(&(layer, at)) {
                        Some(&si) if pair.lower == layer => {
                            scratch.listed.clear();
                            if let Some(ks) = starts[si].3.as_deref() {
                                for &k in pre_sorted {
                                    if ks.contains(&k) {
                                        scratch.listed.push(k);
                                    }
                                }
                            }
                            &scratch.listed
                        }
                        _ => pre_sorted,
                    };
                    *work = work
                        .checked_add(
                            listed
                                .len()
                                .saturating_mul(listed.len().max(1).ilog2() as usize + 1),
                        )
                        .filter(|&n| n <= self.limits.max_comparisons)
                        .ok_or_else(|| budget("pin access via-order work"))?;
                    let mut chosen = None;
                    'kinds: for &k in listed {
                        if short_run && !self.via_pad_ok[layer as usize][k] {
                            continue;
                        }
                        if !avoid.is_empty() {
                            for s in &input.vias[k].shapes {
                                if overlaps_any(
                                    avoid,
                                    s.layer,
                                    shifted(s.rect, at)?,
                                    work,
                                    self.limits.max_comparisons,
                                )? {
                                    continue 'kinds;
                                }
                            }
                        }
                        for s in &input.vias[k].shapes {
                            let rule = &input.layers[s.layer as usize];
                            let own = &scratch.pin_by_layer[s.layer as usize];
                            if rule.vertical.is_some()
                                && !own.is_empty()
                                && !route_rules::local_ok(
                                    shifted(s.rect, at)?,
                                    own,
                                    rule.spacing,
                                    work,
                                    self.limits.max_comparisons,
                                )?
                            {
                                continue 'kinds;
                            }
                        }
                        if self
                            .spatial
                            .via_probe_with_scratch(&mut scratch.spatial, work, k, at, t.net)?
                            .is_some()
                        {
                            chosen = Some(k as u32);
                            break;
                        }
                    }
                    match chosen {
                        Some(k) => k,
                        None => continue,
                    }
                } else {
                    let rect = wire_rect(
                        &Wire {
                            net: t.net,
                            layer,
                            start: at,
                            end: q,
                        },
                        self.width(layer),
                    )?;
                    let own_empty = scratch.pin_by_layer[layer as usize].is_empty();
                    if !own_empty
                        && !route_rules::local_ok(
                            rect,
                            &scratch.pin_by_layer[layer as usize],
                            input.layers[layer as usize].spacing,
                            work,
                            self.limits.max_comparisons,
                        )?
                    {
                        if !self.plan.qor.as_ref().is_some_and(|q| q.path_aware_access) {
                            continue;
                        }
                        scratch.metal.clear();
                        scratch
                            .metal
                            .extend_from_slice(&scratch.pin_by_layer[layer as usize]);
                        let own_len = scratch.metal.len();
                        let mut cur = id;
                        for _ in 0..64 {
                            *work = work
                                .checked_add(1)
                                .filter(|&n| n <= self.limits.max_comparisons)
                                .ok_or_else(|| budget("pin access path work"))?;
                            let (_, parent, kind, _) = scratch.visited[cur as usize];
                            if parent == NONE || kind != WIRE {
                                break;
                            }
                            let (pl, pp) = local_at(&scratch.xs, &scratch.ys, parent);
                            if pl != li {
                                break;
                            }
                            scratch.metal.push(wire_rect(
                                &Wire {
                                    net: t.net,
                                    layer,
                                    start: pp,
                                    end: local_at(&scratch.xs, &scratch.ys, cur).1,
                                },
                                self.width(layer),
                            )?);
                            cur = parent;
                        }
                        if scratch.metal.len() == own_len
                            || !route_rules::local_ok(
                                rect,
                                &scratch.metal,
                                input.layers[layer as usize].spacing,
                                work,
                                self.limits.max_comparisons,
                            )?
                        {
                            continue;
                        }
                    }
                    if !avoid.is_empty()
                        && overlaps_any(avoid, layer, rect, work, self.limits.max_comparisons)?
                    {
                        continue;
                    }
                    if self
                        .spatial
                        .probe_with_scratch(&mut scratch.spatial, work, layer, rect, t.net)?
                        .is_none()
                    {
                        continue;
                    }
                    WIRE
                };
                if scratch.heap.len() >= self.limits.max_heap
                    || visited_count >= self.limits.max_grid_nodes
                {
                    return Err(budget("pin access frontier"));
                }
                let entry = &mut scratch.visited[nid as usize];
                if entry.3 != epoch {
                    visited_count += 1;
                }
                *entry = (nc, id, kind, epoch);
                scratch.heap.push(Reverse((next_prio, nc, nid)));
            }
        }
        if found.is_none() {
            found = best_goal.map(|((_, _, id), portal)| (id, portal));
        }
        let Some((top, portal)) = found else {
            trace(
                "access failed",
                std::time::Instant::now(),
                format_args!(
                    "pin {} net {} shapes {:?} starts {:?} slots {:?} visited {}",
                    t.pin, t.net, t.shapes, starts, slots, visited_count,
                ),
            );
            return Ok(None);
        };
        let top_v = scratch.visited[top as usize];
        let top_via = top_v.1 != NONE && top_v.2 != WIRE;
        let mut wires = Vec::new();
        let mut vias = Vec::new();
        let mut current = top;
        let mut steps = 0usize;
        while scratch.visited[current as usize].1 != NONE {
            let (_, prev, kind, _) = scratch.visited[current as usize];
            let (la, a) = local_at(&scratch.xs, &scratch.ys, current);
            let (lb, b) = local_at(&scratch.xs, &scratch.ys, prev);
            if la == lb {
                wires.push(Wire {
                    net: t.net,
                    layer: self.graph.layers[slots[la]].layer,
                    start: b,
                    end: a,
                });
            } else {
                vias.push(Via {
                    net: t.net,
                    kind,
                    at: a,
                });
            }
            current = prev;
            steps += 1;
            if steps > self.limits.max_segments {
                return Err(budget("access path limit"));
            }
        }
        let (li, mut at) = local_at(&scratch.xs, &scratch.ys, current);
        let access_layer = self.graph.layers[slots[li]].layer;
        while let Some(w) = wires.last() {
            let rect = wire_rect(w, self.width(w.layer))?;
            let inside = covered(rect, &scratch.pin_by_layer[w.layer as usize]);
            if w.layer != access_layer || w.start != at || !inside {
                break;
            }
            at = w.end;
            wires.pop();
        }
        let (tli, tat) = local_at(&scratch.xs, &scratch.ys, top);
        let top_node = self
            .graph
            .find(slots[tli], tat)
            .ok_or_else(|| invalid("access top off graph"))?;
        let top_layer = self.graph.layers[slots[tli]].layer;
        let top_via = top_via
            || (!self.stack_ok[top_layer as usize]
                && scratch.pin_by_layer[top_layer as usize].is_empty()
                && match input.layers[top_layer as usize].min_area {
                    Some(min) => {
                        scratch.metal.clear();
                        for w in wires.iter().filter(|w| w.layer == top_layer) {
                            scratch.metal.push(wire_rect(w, self.width(top_layer))?);
                        }
                        for v in &vias {
                            for pad in &input.vias[v.kind as usize].shapes {
                                if pad.layer == top_layer {
                                    scratch.metal.push(shifted(pad.rect, v.at)?);
                                }
                            }
                        }
                        !scratch.metal.is_empty()
                            && route_rules::union_area(
                                &scratch.metal,
                                work,
                                self.limits.max_comparisons,
                            )? < i128::from(min)
                    }
                    None => false,
                });
        let mut blockages = Vec::with_capacity(wires.len() + vias.len() * 3 + 3);
        for w in &wires {
            blockages.push(Blockage {
                layer: w.layer,
                rect: wire_rect(w, self.width(w.layer))?,
                net: Some(w.net),
            });
        }
        for v in &vias {
            for s in &input.vias[v.kind as usize].shapes {
                blockages.push(Blockage {
                    layer: s.layer,
                    rect: shifted(s.rect, v.at)?,
                    net: Some(v.net),
                });
            }
        }
        let portal_shapes = if let Some(kind) = portal {
            let (_, at) = local_at(&scratch.xs, &scratch.ys, top);
            for shape in &input.vias[kind].shapes {
                blockages.push(Blockage {
                    layer: shape.layer,
                    rect: shifted(shape.rect, at)?,
                    net: Some(t.net),
                });
            }
            input.vias[kind].shapes.len() as u8
        } else {
            0
        };
        Ok(Some(RawPlan {
            access: Access {
                pin: t.pin,
                net: t.net,
                layer: access_layer,
                at,
            },
            top: top_node,
            top_via,
            portal_shapes,
            wires: wires.into_boxed_slice(),
            vias: vias.into_boxed_slice(),
            blockages,
        }))
    }

    #[cfg(test)]
    fn hints_survive_repair(&self) -> bool {
        self.keep_hints_after_repair
    }
    #[cfg(not(test))]
    fn hints_survive_repair(&self) -> bool {
        false
    }
    #[cfg(test)]
    fn access_retry_disabled(&self) -> bool {
        self.no_access_retry
    }
    #[cfg(not(test))]
    fn access_retry_disabled(&self) -> bool {
        false
    }

    /// Conflict-aware escapes for every terminal of a routed net.
    fn reserve(&mut self, terminals: &[&'a Terminal]) -> Result<HashMap<u32, Plan>> {
        self.reserve_after(terminals, 0)
    }

    fn reserve_after(
        &mut self,
        terminals: &[&'a Terminal],
        retained_records: usize,
    ) -> Result<HashMap<u32, Plan>> {
        let started = std::time::Instant::now();
        let mut tables = BTreeMap::new();
        // Most constrained first: fewest start candidates, then pin index.
        let mut order: Vec<(usize, u32, usize)> = Vec::with_capacity(terminals.len());
        for (i, t) in terminals.iter().enumerate() {
            let n = self.starts(t, &mut tables, false)?.len();
            order.push((n, t.pin, i));
            if i.is_multiple_of(100_000) {
                trace(
                    "access count",
                    started,
                    format_args!(
                        "terminals {i}/{} tables {} work {}",
                        terminals.len(),
                        tables.len(),
                        self.spatial.work
                    ),
                );
            }
        }
        order.sort_unstable();
        trace(
            "access candidates",
            started,
            format_args!("terminals {} work {}", terminals.len(), self.spatial.work),
        );
        let windows: Vec<Rect> = terminals
            .iter()
            .map(|t| {
                let mut r = t.shapes[0].rect;
                for s in &t.shapes {
                    r.lx = r.lx.min(s.rect.lx);
                    r.ly = r.ly.min(s.rect.ly);
                    r.ux = r.ux.max(s.rect.ux);
                    r.uy = r.uy.max(s.rect.uy);
                }
                expand(r, self.input.step.saturating_mul(4))
            })
            .collect::<Result<_>>()?;
        let order: Vec<usize> = order.into_iter().map(|o| o.2).collect();
        // Member lookups are shared by the two optional access preferences.
        let mut by_net: HashMap<u32, Vec<usize>, BuildFx> = HashMap::with_hasher(BuildFx);
        if self
            .plan
            .qor
            .as_ref()
            .is_some_and(|q| q.net_aware_access || q.short_net_access)
        {
            for (i, t) in terminals.iter().enumerate() {
                by_net.entry(t.net).or_default().push(i);
            }
        }
        let mut plans: HashMap<u32, Plan> = HashMap::new();
        let mut window_index = None;
        let pass = AccessPass {
            terminals,
            order: &order,
            windows: &windows,
            by_net: &by_net,
            retained_records,
            started,
        };
        let Some(failure) = self.reserve_pass(&pass, &mut tables, &mut window_index, &mut plans)?
        else {
            return Ok(plans);
        };
        if by_net.is_empty() || self.access_retry_disabled() {
            for plan in plans.drain().map(|(_, plan)| plan) {
                for id in plan.shapes {
                    self.spatial.remove(id);
                }
            }
            return Err(failure);
        }
        // Net-aware access is a preference, never a reason to fail: if its
        // pass cannot place every escape, drop it and redo pin access without
        // hints (the legacy pass, from the same start state). Deterministic,
        // and the shipped flows never take this path.
        trace(
            "access retry",
            started,
            format_args!("without net hints after: {failure}"),
        );
        for plan in plans.drain().map(|(_, plan)| plan) {
            for id in plan.shapes {
                self.spatial.remove(id);
            }
        }
        self.access_retries += 1;
        let empty = HashMap::with_hasher(BuildFx);
        let pass = AccessPass {
            by_net: &empty,
            ..pass
        };
        match self.reserve_pass(&pass, &mut tables, &mut window_index, &mut plans)? {
            None => Ok(plans),
            Some(failure) => {
                for plan in plans.drain().map(|(_, plan)| plan) {
                    for id in plan.shapes {
                        self.spatial.remove(id);
                    }
                }
                Err(failure)
            }
        }
    }

    fn short_net_access_slot(&self, members: &[usize], windows: &[Rect]) -> Option<usize> {
        if !(2..=4).contains(&members.len()) {
            return None;
        }
        let base = self.graph.slot[&self.input.access_layer];
        let upper = base + 1;
        let layer = self.graph.layers.get(upper)?;
        let vertical = self.graph.layers[base].vertical;
        if vertical == layer.vertical
            || !self.plan.allows_routing_layer(layer.layer)
            || !self
                .graph
                .pairs
                .iter()
                .any(|p| p.lower == base && p.upper == upper)
        {
            return None;
        }
        let mut lo = [i64::MAX; 2];
        let mut hi = [i64::MIN; 2];
        for &member in members {
            let r = windows[member];
            let x = r.lx.midpoint(r.ux);
            let y = r.ly.midpoint(r.uy);
            lo = [lo[0].min(x), lo[1].min(y)];
            hi = [hi[0].max(x), hi[1].max(y)];
        }
        let across = usize::from(!vertical);
        let cross = hi[across].abs_diff(lo[across]);
        let along = hi[1 - across].abs_diff(lo[1 - across]);
        (cross > 0 && cross >= 2 * along && cross + along <= 2 * self.plan.gcell as u64)
            .then_some(upper)
    }

    /// One pin-access pass in `pass.order` with conflict repair. Escapes go
    /// into `plans` (and the spatial index). `Ok(Some(error))` is an access
    /// failure (a pin with no legal escape, or the repair-round cap) with
    /// `plans` holding the escapes placed so far; `Err` is any other error.
    fn reserve_pass(
        &mut self,
        pass: &AccessPass<'_, 'a>,
        tables: &mut AccessTables,
        window_index: &mut Option<WindowIndex>,
        plans: &mut HashMap<u32, Plan>,
    ) -> Result<Option<crate::Error>> {
        let AccessPass {
            terminals,
            windows,
            by_net,
            retained_records,
            started,
            ..
        } = *pass;
        let mut queue: VecDeque<usize> = pass.order.iter().copied().collect();
        // A terminal whose escape failed, and every escape it displaced, take
        // the cheapest top from then on, so a repair cannot be re-blocked by
        // the same nearer-to-the-net top of a neighbour on every attempt.
        let mut unhinted: HashSet<usize, BuildFx> = HashSet::with_hasher(BuildFx);
        let mut plan_records = retained_records;
        let mut owner: BTreeMap<u32, usize> = BTreeMap::new();
        let mut attempts = vec![0usize; terminals.len()];
        // Landing footprints of the pins a failed terminal displaced. Its
        // next escape first stays off them, so the displaced pins can land.
        let mut protect: HashMap<usize, Vec<LayerRect>> = HashMap::new();
        let qor = self.plan.qor.as_ref();
        let net_aware = qor.is_some_and(|q| q.net_aware_access);
        let short_net_access = qor.is_some_and(|q| q.short_net_access);
        let (mut upper_attempts, mut upper_kept) = (0, 0);
        let mut rounds = 0usize;
        let base_slot = self.graph.slot[&self.input.access_layer];
        let top_slot = (base_slot + 1).min(self.graph.layers.len().saturating_sub(1));
        let portal_slot = (top_slot + 1).min(self.graph.layers.len().saturating_sub(1));
        let access_top_layer = self.graph.layers[portal_slot].layer;
        let max_access_layer = terminals
            .iter()
            .flat_map(|t| t.shapes.iter().map(|s| s.layer))
            .max()
            .unwrap_or(0)
            .max(access_top_layer);
        // Only layers and vias reachable during pin escape (including the upward
        // portal via on `top_slot + 1`) can appear in a parallel batch's escape
        // shapes; excluding thick top-metal power layers keeps dilated windows
        // tight while guaranteeing exact pairwise geometric independence.
        let mut access_layers = vec![false; self.input.layers.len()];
        for (idx, layer) in self.input.layers.iter().enumerate() {
            if (idx as u32) <= max_access_layer && layer.vertical.is_some() {
                access_layers[idx] = true;
            }
        }
        let max_via_pad = self
            .input
            .vias
            .iter()
            .filter(|v| v.lower <= max_access_layer && v.upper <= max_access_layer)
            .flat_map(|v| &v.shapes)
            .inspect(|s| {
                if let Some(slot) = access_layers.get_mut(s.layer as usize) {
                    *slot = true;
                }
            })
            .map(|s| {
                s.rect
                    .lx
                    .abs()
                    .max(s.rect.ux.abs())
                    .max(s.rect.ly.abs())
                    .max(s.rect.uy.abs())
            })
            .max()
            .unwrap_or(0);
        let max_layer_pad = self
            .input
            .layers
            .iter()
            .enumerate()
            .filter(|&(idx, _)| access_layers[idx])
            .map(|(_, l)| {
                let sp = l
                    .wide_spacing
                    .map_or(l.spacing, |w| l.spacing.max(w.spacing));
                sp.saturating_add(l.width)
            })
            .max()
            .unwrap_or(0);
        let access_margin = max_layer_pad.saturating_add(max_via_pad).saturating_add(1);
        let repair_zone_pad = self
            .input
            .step
            .saturating_mul(8)
            .saturating_add(access_margin.saturating_mul(2));
        let dilated_windows: Vec<Rect> = if terminals.len() >= 64 {
            windows
                .iter()
                .map(|&r| expand(r, access_margin))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let mut blocked_boxes: Vec<Rect> = Vec::with_capacity(512);
        let mut blocked_nets: HashSet<u32, BuildFx> = HashSet::with_hasher(BuildFx);
        let mut batch: Vec<usize> = Vec::with_capacity(256);
        let mut deferred: Vec<usize> = Vec::with_capacity(512);
        let mut serial_repair: HashSet<usize, BuildFx> = HashSet::with_hasher(BuildFx);
        let mut failed_zones: Vec<Rect> = Vec::new();
        let mut failed_nets: HashSet<u32, BuildFx> = HashSet::with_hasher(BuildFx);
        let mut requeue: Vec<usize> = Vec::new();
        let access_threads = rayon::current_num_threads().max(1);
        let num_layers = self.input.layers.len();
        let mut access_scratches: Vec<AccessScratch> = if terminals.len() >= 64 {
            (0..access_threads)
                .map(|_| AccessScratch::new(num_layers))
                .collect()
        } else {
            Vec::new()
        };
        while !queue.is_empty() {
            // Deterministic parallel pin-access batch: collect up to 96
            // terminals whose dilated escape windows are pairwise disjoint
            // (and disjoint from any skipped earlier terminal, and distinct
            // nets when net-aware hinting is enabled).
            if terminals.len() >= 64
                && queue.len() >= 8
                && !protect.contains_key(&queue[0])
                && attempts[queue[0]] == 0
                && !serial_repair.contains(&queue[0])
            {
                batch.clear();
                deferred.clear();
                blocked_boxes.clear();
                blocked_nets.clear();
                while let Some(i) = queue.pop_front() {
                    if protect.contains_key(&i) || attempts[i] > 0 || serial_repair.contains(&i) {
                        deferred.push(i);
                        break;
                    }
                    let dw = dilated_windows[i];
                    let net = terminals[i].net;
                    let conflicts = (net_aware && blocked_nets.contains(&net))
                        || blocked_boxes.iter().any(|b| {
                            dw.lx <= b.ux && b.lx <= dw.ux && dw.ly <= b.uy && b.ly <= dw.uy
                        });
                    blocked_boxes.push(dw);
                    if net_aware {
                        blocked_nets.insert(net);
                    }
                    if conflicts {
                        deferred.push(i);
                        if deferred.len() >= 512 {
                            break;
                        }
                    } else {
                        batch.push(i);
                        if batch.len() >= 256 {
                            break;
                        }
                    }
                }
                for j in deferred.drain(..).rev() {
                    queue.push_front(j);
                }
                if batch.len() >= 4 {
                    let mut cache_cleared = false;
                    for &i in &batch {
                        if self.ensure_access_table(terminals[i], tables)? {
                            cache_cleared = true;
                        }
                    }
                    if !cache_cleared {
                        let items: Vec<(usize, Vec<Rect>, Option<usize>)> = batch
                            .iter()
                            .map(|&i| {
                                let t = terminals[i];
                                let members = by_net.get(&t.net).filter(|_| !unhinted.contains(&i));
                                let hint: Vec<Rect> = match members {
                                    Some(members)
                                        if net_aware && members.len() <= ACCESS_HINT_TERMINALS =>
                                    {
                                        members
                                            .iter()
                                            .filter(|&&j| j != i)
                                            .map(|&j| {
                                                let o = terminals[j];
                                                match plans.get(&o.pin) {
                                                    Some(p) => {
                                                        let at = self.graph.point(p.top).1;
                                                        Rect {
                                                            lx: at[0],
                                                            ly: at[1],
                                                            ux: at[0],
                                                            uy: at[1],
                                                        }
                                                    }
                                                    None => pin_box(o),
                                                }
                                            })
                                            .collect()
                                    }
                                    _ => Vec::new(),
                                };
                                let preferred =
                                    members.filter(|_| short_net_access).and_then(|members| {
                                        self.short_net_access_slot(members, windows)
                                    });
                                (i, hint, preferred)
                            })
                            .collect();
                        let base_work = self.spatial.work;
                        let base_exp = self.expansions;
                        let next_item = AtomicUsize::new(0);
                        let active_workers = items.len().min(access_scratches.len());
                        type AccessEval = Result<(Option<RawPlan>, usize, usize)>;
                        let worker_out: Vec<Vec<(usize, AccessEval)>> = access_scratches
                            [..active_workers]
                            .par_iter_mut()
                            .map(|scratch| {
                                let mut local = Vec::new();
                                loop {
                                    let pos = next_item.fetch_add(1, Ordering::Relaxed);
                                    if pos >= items.len() {
                                        break;
                                    }
                                    let (i, ref hint, preferred) = items[pos];
                                    let res = self.escape_avoiding_readonly(
                                        scratch,
                                        base_work,
                                        base_exp,
                                        terminals[i],
                                        tables,
                                        &[],
                                        hint,
                                        preferred,
                                    );
                                    local.push((pos, res));
                                }
                                local
                            })
                            .collect();
                        let mut results: Vec<Option<AccessEval>> =
                            (0..items.len()).map(|_| None).collect();
                        for chunk in worker_out {
                            for (pos, res) in chunk {
                                results[pos] = Some(res);
                            }
                        }
                        failed_zones.clear();
                        failed_nets.clear();
                        requeue.clear();
                        for (res, &(i, _, preferred)) in results.into_iter().zip(&items) {
                            let (raw, work_delta, exp_delta) =
                                res.ok_or_else(|| invalid("missing parallel access result"))??;
                            let dw = dilated_windows[i];
                            let net = terminals[i].net;
                            let blocked_by_failure = !failed_zones.is_empty()
                                && ((net_aware && failed_nets.contains(&net))
                                    || failed_zones.iter().any(|z| {
                                        dw.lx <= z.ux
                                            && z.lx <= dw.ux
                                            && dw.ly <= z.uy
                                            && z.ly <= dw.uy
                                    }));
                            match raw {
                                Some(raw) if !blocked_by_failure => {
                                    rounds += 1;
                                    if rounds > terminals.len().saturating_mul(8) + 64 {
                                        return Ok(Some(budget("pin access repair rounds")));
                                    }
                                    upper_attempts += usize::from(preferred.is_some());
                                    self.spatial.work = self
                                        .spatial
                                        .work
                                        .checked_add(work_delta)
                                        .filter(|&w| w <= self.limits.max_comparisons)
                                        .ok_or_else(|| budget("routing comparison limit"))?;
                                    self.expansions = self
                                        .expansions
                                        .checked_add(exp_delta)
                                        .filter(|&e| e <= self.limits.max_expansions)
                                        .ok_or_else(|| {
                                            budget("routing expansion limit: total pin access")
                                        })?;
                                    let plan = self.commit_raw_plan(raw)?;
                                    upper_kept += usize::from(preferred.is_some_and(|slot| {
                                        self.graph.layers[slot].layer
                                            == self.graph.point(plan.top).0
                                    }));
                                    plan_records = plan_records
                                        .checked_add(plan.wires.len())
                                        .and_then(|n| n.checked_add(plan.vias.len()))
                                        .filter(|&n| n <= self.limits.max_segments)
                                        .ok_or_else(|| {
                                            budget("pin access retained-record limit")
                                        })?;
                                    let t = terminals[i];
                                    plans.insert(t.pin, plan);
                                    owner.insert(t.pin, i);
                                    if plans.len().is_multiple_of(4096) {
                                        self.guard("pin access")?;
                                    }
                                }
                                other => {
                                    if other.is_none() {
                                        serial_repair.insert(i);
                                    }
                                    failed_zones.push(expand(windows[i], repair_zone_pad)?);
                                    if net_aware {
                                        failed_nets.insert(net);
                                    }
                                    requeue.push(i);
                                }
                            }
                        }
                        for &rem in requeue.iter().rev() {
                            queue.push_front(rem);
                        }
                        if requeue.is_empty() {
                            continue;
                        }
                    } else {
                        for &rem in batch.iter().rev() {
                            queue.push_front(rem);
                        }
                    }
                } else {
                    for &rem in batch.iter().rev() {
                        queue.push_front(rem);
                    }
                }
            }
            let Some(i) = queue.pop_front() else {
                break;
            };
            serial_repair.remove(&i);
            rounds += 1;
            if rounds > terminals.len().saturating_mul(8) + 64 {
                return Ok(Some(budget("pin access repair rounds")));
            }
            let t = terminals[i];
            if rounds.is_multiple_of(100_000) {
                trace(
                    "access progress",
                    started,
                    format_args!(
                        "complete {} rounds {rounds} work {}",
                        plans.len(),
                        self.spatial.work
                    ),
                );
            }
            let avoid = protect.remove(&i).unwrap_or_default();
            let members = by_net.get(&t.net).filter(|_| !unhinted.contains(&i));
            let hint: Vec<Rect> = match members {
                Some(members) if net_aware && members.len() <= ACCESS_HINT_TERMINALS => members
                    .iter()
                    .filter(|&&j| j != i)
                    .map(|&j| {
                        let o = terminals[j];
                        match plans.get(&o.pin) {
                            Some(p) => {
                                let at = self.graph.point(p.top).1;
                                Rect {
                                    lx: at[0],
                                    ly: at[1],
                                    ux: at[0],
                                    uy: at[1],
                                }
                            }
                            None => pin_box(o),
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let preferred = members
                .filter(|_| short_net_access)
                .and_then(|members| self.short_net_access_slot(members, windows));
            upper_attempts += usize::from(preferred.is_some());
            let mut plan = None;
            if !avoid.is_empty() {
                plan = self.escape_avoiding(t, tables, &avoid, &hint, preferred)?;
            }
            if plan.is_none() {
                plan = self.escape_avoiding(t, tables, &[], &hint, preferred)?;
            }
            if let Some(plan) = plan {
                upper_kept += usize::from(preferred.is_some_and(|slot| {
                    self.graph.layers[slot].layer == self.graph.point(plan.top).0
                }));
                plan_records = plan_records
                    .checked_add(plan.wires.len())
                    .and_then(|n| n.checked_add(plan.vias.len()))
                    .filter(|&n| n <= self.limits.max_segments)
                    .ok_or_else(|| budget("pin access retained-record limit"))?;
                plans.insert(t.pin, plan);
                owner.insert(t.pin, i);
                if plans.len().is_multiple_of(4096) {
                    self.guard("pin access")?;
                }
                continue;
            }
            attempts[i] += 1;
            if attempts[i] > 3 {
                return Ok(Some(crate::Error::PinAccess {
                    pin: t.pin,
                    net: t.net,
                    region: windows[i],
                    comparisons: self.spatial.work,
                    expansions: self.expansions,
                }));
            }
            // Rip up escapes of terminals whose windows overlap this one.
            if window_index.is_none() {
                *window_index = Some(WindowIndex::new(
                    windows,
                    &mut self.spatial.work,
                    self.limits.max_comparisons,
                )?);
            }
            let mut victims: Vec<u32> = window_index
                .as_ref()
                .unwrap()
                .overlapping(
                    windows,
                    windows[i],
                    &mut self.spatial.work,
                    self.limits.max_comparisons,
                )?
                .into_iter()
                .map(|j| terminals[j].pin)
                .filter(|pin| owner.contains_key(pin))
                .collect();
            // Match the original ascending-pin repair order exactly.
            victims.sort_unstable();
            if victims.is_empty() {
                return Ok(Some(crate::Error::PinAccess {
                    pin: t.pin,
                    net: t.net,
                    region: windows[i],
                    comparisons: self.spatial.work,
                    expansions: self.expansions,
                }));
            }
            let mut footprints = Vec::new();
            for &p in &victims {
                for shape in &terminals[owner[&p]].shapes {
                    let above = shape.layer + 1;
                    if let Some(rule) = self.input.layers.get(above as usize) {
                        footprints.push(LayerRect {
                            layer: above,
                            rect: expand(shape.rect, rule.spacing)?,
                        });
                    }
                }
            }
            if footprints.len() > self.limits.max_active_nodes {
                return Err(budget("pin access protected footprints"));
            }
            protect.insert(i, footprints);
            let mut back = Vec::new();
            for p in victims {
                let plan = plans.remove(&p).unwrap();
                plan_records -= plan.wires.len() + plan.vias.len();
                for id in plan.shapes {
                    self.spatial.remove(id);
                }
                back.push(owner.remove(&p).unwrap());
            }
            if !by_net.is_empty() && !self.hints_survive_repair() {
                unhinted.insert(i);
                unhinted.extend(back.iter().copied());
            }
            // Rotate the victims so repeated repairs try different orders.
            let rot = attempts[i] % back.len().max(1);
            back.rotate_left(rot);
            // Overlapping search windows can span several independent rows.
            // Re-establish the most constrained escapes before a neighbour
            // with more options can consume their only legal landing site.
            // Stable sorting preserves the rotation among equal retry counts.
            back.sort_by_key(|&j| Reverse(attempts[j]));
            for j in back.into_iter().rev() {
                queue.push_front(j);
            }
            queue.push_front(i);
        }
        if short_net_access {
            trace(
                "pin access preference",
                started,
                format_args!("upper attempts {upper_attempts} kept {upper_kept}"),
            );
        }
        Ok(None)
    }

    // ---------------------------------------------------------------- global

    /// Per-edge track capacity against fixed geometry (net-less probes).
    fn capacities(&mut self) -> Result<Vec<u32>> {
        let c = &self.cells;
        let mut cap = vec![0u32; c.edges()];
        let (nx, ny, g, lx, ly) = (c.nx, c.ny, c.g, c.lx, c.ly);
        for l in 0..self.graph.layers.len() {
            let layer = self.graph.layers[l].layer;
            if !self.plan.allows_routing_layer(layer) {
                continue;
            }
            let vertical = self.graph.layers[l].vertical;
            let tracks = self.graph.layers[l].tracks.clone();
            let half = self.width(layer) / 2;
            for &tc in &tracks {
                // Tracks cross boundaries perpendicular to the layer direction.
                let (row, count) = if vertical {
                    (((tc - lx) / g).clamp(0, nx as i64 - 1) as usize, ny)
                } else {
                    (((tc - ly) / g).clamp(0, ny as i64 - 1) as usize, nx)
                };
                for b in 1..count {
                    let along = if vertical { ly } else { lx } + b as i64 * g;
                    // Capacity means a continuous channel between the adjacent
                    // GCell centres. A boundary-only square misses crossbars
                    // inside either cell and can trap detailed routing in a
                    // guide that excludes the required obstacle detour.
                    let near = along.saturating_sub(g / 2).saturating_sub(half);
                    let far = along.saturating_add(g - g / 2).saturating_add(half);
                    let rect = if vertical {
                        Rect {
                            lx: tc - half,
                            ux: tc + half,
                            ly: near.max(self.input.die.ly),
                            uy: far.min(self.input.die.uy),
                        }
                    } else {
                        Rect {
                            lx: near.max(self.input.die.lx),
                            ux: far.min(self.input.die.ux),
                            ly: tc - half,
                            uy: tc + half,
                        }
                    };
                    if !self.spatial.span_clear(layer, rect, NONE)? {
                        continue;
                    }
                    let e = if vertical {
                        (nx - 1) * ny + (b - 1) * nx + row
                    } else {
                        row * (nx - 1) + (b - 1)
                    };
                    cap[e] += 1;
                }
            }
        }
        for v in &mut cap {
            *v = (u64::from(*v) * u64::from(self.plan.capacity_percent) / 100) as u32;
        }
        Ok(cap)
    }

    /// Components of continuous positive-capacity GCell channels. Labels and
    /// the iterative traversal stack each retain at most one entry per cell.
    fn positive_components(&mut self, cap: &[u32]) -> Result<Vec<u32>> {
        let count = self.cells.len();
        let mut labels = vec![NONE; count];
        let mut pending = Vec::new();
        pending
            .try_reserve_exact(count)
            .map_err(|_| budget("global component traversal allocation"))?;
        let mut neighbors = Vec::with_capacity(4);
        for root in 0..count {
            if labels[root] != NONE {
                continue;
            }
            let label = root as u32;
            labels[root] = label;
            pending.push(label);
            while let Some(cell) = pending.pop() {
                self.cells.neighbors(cell, &mut neighbors);
                self.spatial.work = self
                    .spatial
                    .work
                    .checked_add(1 + neighbors.len())
                    .filter(|&work| work <= self.limits.max_comparisons)
                    .ok_or_else(|| budget("global component work"))?;
                for &next in &neighbors {
                    if labels[next as usize] == NONE && cap[self.cells.edge(cell, next)] > 0 {
                        labels[next as usize] = label;
                        pending.push(next);
                    }
                }
            }
        }
        Ok(labels)
    }

    /// Negotiated-congestion global routing; returns one guide per net.
    fn global(
        &mut self,
        nets: &[(u32, Vec<u32>)],
        plans: &HashMap<u32, Plan>,
    ) -> Result<BTreeMap<u32, Vec<u32>>> {
        // Envelopes protect detailed access but are not existing conductor
        // capacity. In particular they must not seal a terminal's GCell.
        let count = plans.values().try_fold(0usize, |count, p| {
            count
                .checked_add(usize::from(p.portal_shapes))
                .ok_or_else(|| budget("access portal count"))
        })?;
        self.spatial.work = self
            .spatial
            .work
            .checked_add(count.saturating_mul(2))
            .filter(|&n| n <= self.limits.max_comparisons)
            .ok_or_else(|| budget("access portal capacity work"))?;
        for plan in plans.values() {
            for &id in plan
                .shapes
                .iter()
                .rev()
                .take(usize::from(plan.portal_shapes))
            {
                self.spatial.remove(id);
            }
        }
        let result = self.capacities();
        for plan in plans.values() {
            for &id in plan
                .shapes
                .iter()
                .rev()
                .take(usize::from(plan.portal_shapes))
            {
                self.spatial.restore(id)?;
            }
        }
        let cap = result?;
        let components = self.positive_components(&cap)?;
        let n = self.cells.len();
        let mut usage = vec![0u32; cap.len()];
        let mut hist = vec![0u32; cap.len()];
        let mut cost = vec![u64::MAX; n];
        let mut parent = vec![NONE; n];
        let mut tag = vec![0u32; n];
        let mut epoch = 0u32;
        let mut routes: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut cellsets: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut retained_edges = 0usize;
        let mut buf = Vec::with_capacity(4);
        let unit = 1000u64;
        let mut order: Vec<(u64, u32)> = nets
            .iter()
            .map(|(net, pins)| {
                let xs: Vec<_> = pins.iter().map(|c| self.cells.xy(*c)).collect();
                let w =
                    xs.iter().map(|p| p.0).max().unwrap() - xs.iter().map(|p| p.0).min().unwrap();
                let h =
                    xs.iter().map(|p| p.1).max().unwrap() - xs.iter().map(|p| p.1).min().unwrap();
                ((w + h) as u64, *net)
            })
            .collect();
        order.sort_unstable();
        let pins: BTreeMap<u32, &Vec<u32>> = nets.iter().map(|(n, p)| (*n, p)).collect();
        let mut work = 0usize;
        for iteration in 0..=self.plan.global_iterations {
            let reroute: Vec<u32> = if iteration == 0 {
                order.iter().map(|o| o.1).collect()
            } else {
                let over: Vec<bool> = usage.iter().zip(&cap).map(|(u, c)| u > c).collect();
                if !over.iter().any(|o| *o) {
                    break;
                }
                for (e, o) in over.iter().enumerate() {
                    if *o {
                        hist[e] = hist[e].saturating_add(1);
                    }
                }
                order
                    .iter()
                    .map(|o| o.1)
                    .filter(|net| routes[net].iter().any(|e| over[*e]))
                    .collect()
            };
            let factor = 1 + iteration as u64;
            for net in reroute {
                if let Some(old) = routes.remove(&net) {
                    retained_edges -= old.len();
                    for e in old {
                        usage[e] -= 1;
                    }
                }
                let targets = pins[&net];
                let mut tree: BTreeSet<u32> = BTreeSet::from([targets[0]]);
                let mut edges = BTreeSet::new();
                let root = self.cells.xy(targets[0]);
                let mut rest: Vec<u32> = targets[1..].to_vec();
                rest.sort_by_key(|c| {
                    let (x, y) = self.cells.xy(*c);
                    (x.abs_diff(root.0) + y.abs_diff(root.1), *c)
                });
                for sink in rest {
                    if tree.contains(&sink) {
                        continue;
                    }
                    // When a continuous-capacity detour exists, zero-capacity
                    // shortcuts cannot help detailed routing. Preserve the
                    // negotiated fallback for terminals in separate components:
                    // conservative capacity does not prove disconnection.
                    self.spatial.work = self
                        .spatial
                        .work
                        .checked_add(tree.len())
                        .filter(|&work| work <= self.limits.max_comparisons)
                        .ok_or_else(|| budget("global component target work"))?;
                    let positive = tree
                        .iter()
                        .any(|&cell| components[cell as usize] == components[sink as usize]);
                    epoch += 1;
                    let pts: Vec<_> = tree.iter().map(|c| self.cells.xy(*c)).collect();
                    let (bx0, bx1) = (
                        pts.iter().map(|p| p.0).min().unwrap(),
                        pts.iter().map(|p| p.0).max().unwrap(),
                    );
                    let (by0, by1) = (
                        pts.iter().map(|p| p.1).min().unwrap(),
                        pts.iter().map(|p| p.1).max().unwrap(),
                    );
                    let h = |c: u32| -> u64 {
                        let (x, y) = self.cells.xy(c);
                        let dx = if x < bx0 {
                            bx0 - x
                        } else {
                            x.saturating_sub(bx1)
                        };
                        let dy = if y < by0 {
                            by0 - y
                        } else {
                            y.saturating_sub(by1)
                        };
                        (dx + dy) as u64 * unit
                    };
                    let mut heap = BinaryHeap::new();
                    cost[sink as usize] = 0;
                    parent[sink as usize] = NONE;
                    tag[sink as usize] = epoch;
                    heap.push(Reverse((h(sink), Reverse(0u64), sink)));
                    let mut found = None;
                    while let Some(Reverse((_, Reverse(c), id))) = heap.pop() {
                        if tag[id as usize] != epoch || cost[id as usize] != c {
                            continue;
                        }
                        if tree.contains(&id) {
                            found = Some(id);
                            break;
                        }
                        work += 1;
                        if work.is_multiple_of(1 << 16) {
                            self.guard("global search")?;
                        }
                        if self.expansions.saturating_add(work) > self.limits.max_expansions {
                            return Err(budget("global routing expansion limit"));
                        }
                        self.cells.neighbors(id, &mut buf);
                        for &nb in &buf {
                            let e = self.cells.edge(id, nb);
                            if positive && cap[e] == 0 {
                                continue;
                            }
                            let over = u64::from((usage[e] + 1).saturating_sub(cap[e]));
                            let step =
                                unit + u64::from(hist[e]) * unit / 2 + over * factor * unit * 4;
                            let nc = c + step;
                            if tag[nb as usize] == epoch && cost[nb as usize] <= nc {
                                continue;
                            }
                            tag[nb as usize] = epoch;
                            cost[nb as usize] = nc;
                            parent[nb as usize] = id;
                            if heap.len() >= self.limits.max_heap {
                                return Err(budget("global routing frontier"));
                            }
                            heap.push(Reverse((nc + h(nb), Reverse(nc), nb)));
                        }
                    }
                    let mut cur = found.ok_or_else(|| invalid("global routing disconnected"))?;
                    while parent[cur as usize] != NONE {
                        let p = parent[cur as usize];
                        edges.insert(self.cells.edge(cur, p));
                        tree.insert(cur);
                        if edges.len() > self.limits.max_segments
                            || tree.len() > self.limits.max_segments
                        {
                            return Err(budget("global routing net size"));
                        }
                        cur = p;
                    }
                    tree.insert(cur);
                }
                for &e in &edges {
                    usage[e] += 1;
                }
                retained_edges = retained_edges
                    .checked_add(edges.len())
                    .filter(|&n| n <= self.limits.max_segments)
                    .ok_or_else(|| budget("retained global-edge limit"))?;
                routes.insert(net, edges.into_iter().collect());
                cellsets.insert(net, tree.into_iter().collect());
            }
        }
        self.expansions = self.expansions.saturating_add(work);
        // Guides: dilated GCell sets.
        let m = self.plan.guide_margin as i64;
        let mut guides = BTreeMap::new();
        let mut guide_cells = 0usize;
        for (net, set) in cellsets {
            let mut g = BTreeSet::new();
            for c in set {
                let (x, y) = self.cells.xy(c);
                for dy in -m..=m {
                    for dx in -m..=m {
                        self.spatial.work = self
                            .spatial
                            .work
                            .checked_add(1)
                            .filter(|&n| n <= self.limits.max_comparisons)
                            .ok_or_else(|| budget("global guide work limit"))?;
                        let (xx, yy) = (x as i64 + dx, y as i64 + dy);
                        if xx >= 0
                            && yy >= 0
                            && (xx as usize) < self.cells.nx
                            && (yy as usize) < self.cells.ny
                        {
                            g.insert((yy as usize * self.cells.nx + xx as usize) as u32);
                            if g.len() > self.limits.max_segments {
                                return Err(budget("global guide size"));
                            }
                        }
                    }
                }
            }
            guide_cells = guide_cells
                .checked_add(g.len())
                .filter(|&n| n <= self.limits.max_segments)
                .ok_or_else(|| budget("retained global-guide limit"))?;
            guides.insert(net, g.into_iter().collect());
        }
        Ok(guides)
    }

    // -------------------------------------------------------------- detailed

    fn mark_region(&mut self, guide: &[u32], expand_by: Option<usize>) {
        self.gepoch += 1;
        match expand_by {
            None => {
                for &c in guide {
                    self.gmark[c as usize] = self.gepoch;
                }
            }
            Some(m) => {
                let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
                for &c in guide {
                    let (x, y) = self.cells.xy(c);
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
                let (x0, y0) = (x0.saturating_sub(m), y0.saturating_sub(m));
                let (x1, y1) = (
                    (x1 + m).min(self.cells.nx - 1),
                    (y1 + m).min(self.cells.ny - 1),
                );
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        self.gmark[y * self.cells.nx + x] = self.gepoch;
                    }
                }
            }
        }
    }

    fn mark_region_corridor(&mut self, guide: &[u32], m: usize) {
        self.gepoch += 1;
        for &c in guide {
            let (x, y) = self.cells.xy(c);
            let (x0, y0) = (x.saturating_sub(m), y.saturating_sub(m));
            let (x1, y1) = (
                (x + m).min(self.cells.nx - 1),
                (y + m).min(self.cells.ny - 1),
            );
            for yy in y0..=y1 {
                let row = yy * self.cells.nx;
                for xx in x0..=x1 {
                    self.gmark[row + xx] = self.gepoch;
                }
            }
        }
    }

    /// Is the pad of via `kind` on `layer` at least as long along the given
    /// direction as across it?
    fn pad_along(&self, kind: usize, layer: u32, vertical: bool) -> bool {
        pad_along_kind(self.input, kind, layer, vertical)
    }

    fn pad_direction(&self, kind: usize, layer: u32) -> Option<bool> {
        match (
            self.pad_along(kind, layer, true),
            self.pad_along(kind, layer, false),
        ) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }

    /// `RouteQor::dedupe_vias` where the pairs come from, pin access: the
    /// escapes of one net that land vias of one layer pair at one point share
    /// one via. With `net_aware_access` two neighbouring pins of one net can
    /// escape to the same top through the same via point, each with the
    /// variant its own access search picked (24 nets on Ibex: `Via1_XY_so`
    /// and `Via1_YY_so` between the two pins' Metal1 escapes, under one
    /// Metal2 stub to the shared top). The kept via is the first variant, by
    /// kind, whose pads lie along the net's escape wires through that point
    /// on each of its two layers where those wires share an axis (the
    /// `orient_vias` rule), else the lowest kind; it stays in the first plan,
    /// in terminal order, that holds it. Every other via of the group leaves
    /// its plan together with its pad shapes in the search index, so the
    /// searches, rule repair and the output all see one via. A via at its
    /// own plan's escape top stays (the escape's stacking and pad checks read
    /// it); `assemble` writes such a pair once. Run once, right after pin
    /// access, before any search. Returns the number of vias removed. Work:
    /// one sort of each net's escape vias and one scan of its escape wires
    /// per coincident group, charged.
    fn share_escape_vias(
        &mut self,
        groups: &BTreeMap<u32, Vec<&Terminal>>,
        plans: &mut HashMap<u32, Plan>,
    ) -> Result<usize> {
        let cap = self.limits.max_comparisons;
        let mut removed = 0usize;
        // (point, layer pair, terminal index, via index, kind)
        type Entry = ([i64; 2], (u32, u32), usize, usize, u32);
        let mut entries: Vec<Entry> = Vec::new();
        for terminals in groups.values() {
            entries.clear();
            for (ti, t) in terminals.iter().enumerate() {
                let plan = plans
                    .get(&t.pin)
                    .ok_or_else(|| invalid("terminal without an escape plan"))?;
                for (vi, v) in plan.vias.iter().enumerate() {
                    let k = &self.input.vias[v.kind as usize];
                    entries.push((v.at, (k.lower, k.upper), ti, vi, v.kind));
                }
            }
            if entries.len() < 2 {
                continue;
            }
            self.spatial.work = self
                .spatial
                .work
                .checked_add(
                    entries
                        .len()
                        .saturating_mul(entries.len().ilog2() as usize + 1),
                )
                .filter(|&n| n <= cap)
                .ok_or_else(|| budget("escape via sharing work"))?;
            entries.sort_unstable();
            // (terminal index, via index) of every via that leaves its plan.
            let mut drop: Vec<(usize, usize)> = Vec::new();
            let mut start = 0;
            while start < entries.len() {
                let key = (entries[start].0, entries[start].1);
                let mut end = start + 1;
                while end < entries.len() && (entries[end].0, entries[end].1) == key {
                    end += 1;
                }
                if end - start > 1 {
                    let (at, (lower, upper)) = key;
                    let escape_wires = terminals
                        .iter()
                        .map(|t| plans[&t.pin].wires.len())
                        .sum::<usize>();
                    self.spatial.work = self
                        .spatial
                        .work
                        .checked_add(escape_wires)
                        .filter(|&n| n <= cap)
                        .ok_or_else(|| budget("escape via sharing work"))?;
                    // Per layer of the pair: the one axis of the net's escape
                    // wires through `at`, if they share one.
                    let axis = |layer: u32| -> Option<bool> {
                        let mut found = None;
                        for w in terminals
                            .iter()
                            .flat_map(|t| plans[&t.pin].wires.iter())
                            .filter(|w| w.layer == layer && on_wire(w, at) && w.start != w.end)
                        {
                            let vertical = w.start[0] == w.end[0];
                            match found {
                                None => found = Some(vertical),
                                Some(v) if v != vertical => return None,
                                Some(_) => {}
                            }
                        }
                        found
                    };
                    let wants: Vec<(u32, bool)> = [lower, upper]
                        .into_iter()
                        .filter_map(|l| axis(l).map(|d| (l, d)))
                        .collect();
                    let group = &entries[start..end];
                    let kind = group
                        .iter()
                        .map(|e| e.4)
                        .filter(|&k| {
                            wants
                                .iter()
                                .all(|&(l, d)| pad_along_kind(self.input, k as usize, l, d))
                        })
                        .min()
                        .unwrap_or_else(|| group.iter().map(|e| e.4).min().unwrap_or(0));
                    let keep = group
                        .iter()
                        .filter(|e| e.4 == kind)
                        .map(|e| (e.2, e.3))
                        .min();
                    for e in group {
                        if Some((e.2, e.3)) == keep
                            || self.graph.point(plans[&terminals[e.2].pin].top).1 == at
                        {
                            continue;
                        }
                        drop.push((e.2, e.3));
                    }
                }
                start = end;
            }
            if drop.is_empty() {
                continue;
            }
            drop.sort_unstable();
            let mut k = 0;
            while k < drop.len() {
                let ti = drop[k].0;
                let mut gone: Vec<usize> = Vec::new();
                while k < drop.len() && drop[k].0 == ti {
                    gone.push(drop[k].1);
                    k += 1;
                }
                let plan = plans
                    .get_mut(&terminals[ti].pin)
                    .ok_or_else(|| invalid("terminal without an escape plan"))?;
                // `escape` lays out the shape ids as one per wire, then every
                // pad of each via in order, then the portal envelopes.
                let via_shapes: usize = plan
                    .vias
                    .iter()
                    .map(|v| self.input.vias[v.kind as usize].shapes.len())
                    .sum();
                if plan.shapes.len()
                    != plan.wires.len() + via_shapes + usize::from(plan.portal_shapes)
                {
                    return Err(invalid("escape plan shape layout"));
                }
                let mut vias = Vec::with_capacity(plan.vias.len() - gone.len());
                let mut shapes = Vec::with_capacity(plan.shapes.len());
                shapes.extend_from_slice(&plan.shapes[..plan.wires.len()]);
                let mut offset = plan.wires.len();
                for (vi, v) in plan.vias.iter().enumerate() {
                    let n = self.input.vias[v.kind as usize].shapes.len();
                    let ids = &plan.shapes[offset..offset + n];
                    if gone.binary_search(&vi).is_ok() {
                        for &id in ids {
                            self.spatial.remove(id);
                        }
                        removed += 1;
                    } else {
                        vias.push(v.clone());
                        shapes.extend_from_slice(ids);
                    }
                    offset += n;
                }
                shapes.extend_from_slice(&plan.shapes[offset..]);
                plan.vias = vias.into_boxed_slice();
                plan.shapes = shapes.into_boxed_slice();
            }
        }
        Ok(removed)
    }

    /// Re-pick routed via variants so that on each layer where exactly one
    /// wire ends at the via, the pad is elongated along that wire (LEF58
    /// end-of-line enclosure rules are not modelled natively). A variant is
    /// taken only when it clears every other net.
    fn orient_vias(&mut self, routed: &mut BTreeMap<u32, NetRoute>) -> Result<usize> {
        let mut changed = 0usize;
        for (&net, route) in routed.iter_mut() {
            // (layer, point) -> incident wire directions and sides.
            type Ends = HashMap<(u32, [i64; 2]), Vec<(bool, i8)>>;
            let mut ends: Ends = HashMap::new();
            for wire in &route.wires {
                let la = wire.layer;
                let (pa, pb) = (wire.start, wire.end);
                let vertical = pa[0] == pb[0];
                let axis = usize::from(vertical);
                let (lo, hi) = if pa[axis] <= pb[axis] {
                    (pa, pb)
                } else {
                    (pb, pa)
                };
                ends.entry((la, lo)).or_default().push((vertical, 1));
                ends.entry((la, hi)).or_default().push((vertical, -1));
            }
            for via in &mut route.vias {
                let (kind, at) = (via.kind, via.at);
                let v = &self.input.vias[kind as usize];
                let need = |layer: u32| -> Option<bool> {
                    let list = ends.get(&(layer, at))?;
                    let first = list[0];
                    (list.len() == 1).then_some(first.0)
                };
                let wants: Vec<(u32, bool)> = [v.lower, v.upper]
                    .into_iter()
                    .filter_map(|l| need(l).map(|d| (l, d)))
                    .collect();
                if wants
                    .iter()
                    .all(|&(l, d)| self.pad_along(kind as usize, l, d))
                {
                    continue;
                }
                let pair = self
                    .graph
                    .pairs
                    .iter()
                    .find(|p| p.kinds.contains(&(kind as usize)))
                    .map(|p| p.kinds.clone())
                    .unwrap_or_default();
                for k in pair {
                    if k == kind as usize || !wants.iter().all(|&(l, d)| self.pad_along(k, l, d)) {
                        continue;
                    }
                    // Clear of other nets and without a new same-net near
                    // miss (which the same-net pass would have to patch).
                    if self.spatial.via_probe(k, at, net)? == Some(false) {
                        for s in &self.input.vias[k].shapes {
                            route.shapes.push(self.spatial.add_routed(Blockage {
                                layer: s.layer,
                                rect: shifted(s.rect, at)?,
                                net: Some(net),
                            })?);
                        }
                        via.kind = k as u32;
                        changed += 1;
                        break;
                    }
                }
            }
        }
        Ok(changed)
    }

    fn via_on_own_pin_work(
        &self,
        kind: usize,
        at: [i64; 2],
        own: &crate::own_pins::OwnPins,
        work: &mut usize,
    ) -> Result<bool> {
        for shape in &self.input.vias[kind].shapes {
            if let Ok(rect) = shifted(shape.rect, at)
                && own.blocks(shape.layer, rect, &[at], work, self.limits.max_comparisons)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Would via `kind` at `at` land on a pin of its own net other than at
    /// that pin's escape top?
    fn via_on_own_pin(
        &mut self,
        kind: usize,
        at: [i64; 2],
        own: &crate::own_pins::OwnPins,
    ) -> Result<bool> {
        for shape in &self.input.vias[kind].shapes {
            if let Ok(rect) = shifted(shape.rect, at)
                && own.blocks(
                    shape.layer,
                    rect,
                    &[at],
                    &mut self.spatial.work,
                    self.limits.max_comparisons,
                )?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Prior geometry of `net` as a routed net, when it still reaches the
    /// planned escape top of every terminal and each shape is clear of fixed
    /// geometry and of other nets already in the index; otherwise `None` and
    /// nothing is added (the net routes from scratch).
    fn import_prior(
        &mut self,
        net: u32,
        terminals: &[&Terminal],
        plans: &HashMap<u32, Plan>,
        prior: &PriorRoutes,
    ) -> Result<Option<NetRoute>> {
        let Some((wires, vias)) = prior.nets.get(&net) else {
            return Ok(None);
        };
        if wires
            .iter()
            .any(|w| w.net != net || w.layer as usize >= self.input.layers.len())
            || vias
                .iter()
                .any(|v| v.net != net || v.kind as usize >= self.input.vias.len())
        {
            return Err(invalid(
                "prior route record of another net or outside the stack",
            ));
        }
        let on = |w: &Wire, p: [i64; 2]| {
            let (lx, ux) = (w.start[0].min(w.end[0]), w.start[0].max(w.end[0]));
            let (ly, uy) = (w.start[1].min(w.end[1]), w.start[1].max(w.end[1]));
            (lx..=ux).contains(&p[0]) && (ly..=uy).contains(&p[1]) && (lx == ux || ly == uy)
        };
        // Two axis-parallel centre lines on one layer share a point.
        let touch = |a: &Wire, b: &Wire| {
            a.layer == b.layer
                && a.start[0].min(a.end[0]).max(b.start[0].min(b.end[0]))
                    <= a.start[0].max(a.end[0]).min(b.start[0].max(b.end[0]))
                && a.start[1].min(a.end[1]).max(b.start[1].min(b.end[1]))
                    <= a.start[1].max(a.end[1]).min(b.start[1].max(b.end[1]))
        };
        for t in terminals {
            // A route may join a pin's escape anywhere; the escape beyond the
            // junction is then pruned from the stored result. The prior reaches
            // the terminal when its metal shares a point with the escape (same
            // layer) or lands a via of the escape, or covers the escape top.
            let plan = &plans[&t.pin];
            let (layer, p) = self.graph.point(plan.top);
            self.spatial.work = self
                .spatial
                .work
                .checked_add(
                    (wires.len() + vias.len())
                        .saturating_mul(plan.wires.len() + plan.vias.len() + 1),
                )
                .filter(|&n| n <= self.limits.max_comparisons)
                .ok_or_else(|| budget("prior route connectivity work"))?;
            let reached = wires.iter().any(|w| w.layer == layer && on(w, p))
                || vias.iter().any(|v| {
                    let k = &self.input.vias[v.kind as usize];
                    v.at == p && (k.lower == layer || k.upper == layer)
                })
                || plan.wires.iter().any(|e| wires.iter().any(|w| touch(w, e)))
                || plan
                    .vias
                    .iter()
                    .any(|e| vias.iter().any(|v| v.kind == e.kind && v.at == e.at));
            if !reached {
                self.reject_prior("terminal".into());
                return Ok(None);
            }
        }
        let mut rects = Vec::new();
        for w in wires {
            rects.push((
                w.layer,
                self.edge_rect(w.layer, w.start, w.end, net)?,
                false,
            ));
        }
        for v in vias {
            for s in &self.input.vias[v.kind as usize].shapes {
                rects.push((s.layer, shifted(s.rect, v.at)?, true));
            }
        }
        for &(layer, rect, via) in &rects {
            if self.spatial.probe(layer, rect, net)?.is_none() {
                if self.prior_rejects.is_some() {
                    let kind = if via { "via" } else { "wire" };
                    self.reject_prior(format!("{kind} {}", self.input.layers[layer as usize].name));
                }
                return Ok(None);
            }
        }
        let rects: Vec<_> = rects.into_iter().map(|(l, r, _)| (l, r)).collect();
        let mut route = NetRoute {
            wires: wires.clone(),
            vias: vias.clone(),
            shapes: Vec::with_capacity(rects.len()),
        };
        for (layer, rect) in rects {
            route.shapes.push(self.spatial.add_routed(Blockage {
                layer,
                rect,
                net: Some(net),
            })?);
        }
        Ok(Some(route))
    }

    /// Diagnostic tally of rejected prior nets (trace mode only).
    fn reject_prior(&mut self, reason: String) {
        if let Some(map) = self.prior_rejects.as_mut() {
            *map.entry(reason).or_insert(0) += 1;
        }
    }

    fn edge_rect(&self, layer: u32, a: [i64; 2], b: [i64; 2], net: u32) -> Result<Rect> {
        wire_rect(
            &Wire {
                net,
                layer,
                start: a,
                end: b,
            },
            self.width(layer),
        )
    }

    /// Route one net from its escapes. Hard mode: nothing may be crossed.
    /// Soft mode: routed metal of other nets is crossable at a price; the
    /// crossed nets are returned as victims.
    #[allow(clippy::too_many_arguments)]
    fn route_net(
        &mut self,
        net: u32,
        terminals: &[&Terminal],
        plans: &HashMap<u32, Plan>,
        soft: bool,
        strict: bool,
        rips: &BTreeMap<u32, usize>,
        round: usize,
    ) -> Result<Outcome> {
        let heuristic_weight = match self.plan.qor.as_ref() {
            Some(q)
                if !soft
                    && self.heuristic_weight_override.is_none()
                    && terminals.len() <= q.small_net_terminals =>
            {
                q.small_net_weight
            }
            _ => self.detail_weight(soft),
        };
        let large_trace = (terminals.len() >= 1024
            && std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some())
        .then(std::time::Instant::now);
        if let Some(started) = large_trace {
            trace(
                "large net",
                started,
                format_args!("net {net} terminals {} soft {soft}", terminals.len()),
            );
        }
        let mut out = NetRoute::default();
        let mut edges = BTreeMap::new();
        let root = plans[&terminals[0].pin].top;
        let (root_layer, root_point) = self.graph.point(root);
        if terminals.iter().any(|t| {
            !self
                .plan
                .allows_routing_layer(self.graph.point(plans[&t.pin].top).0)
        }) {
            return Err(no_route(
                "pin escape top lies outside signal-routing layers",
            ));
        }
        let mut target = crate::routing_target::TreeDistance::new(
            self.graph.slot[&root_layer],
            root_point,
            self.limits.max_target_segments,
        )?;
        let mut tree: HashSet<u32, BuildFx> = HashSet::with_hasher(BuildFx);
        tree.insert(root);
        // Tree junctions remember whether an actual incident pad meets AREA.
        let mut via_nodes: HashMap<u32, bool, BuildFx> = HashMap::with_hasher(BuildFx);
        if plans[&terminals[0].pin].top_via {
            via_nodes.insert(root, self.escape_pad_ok(&plans[&terminals[0].pin]));
        }
        let mut victims_all: HashSet<u32, BuildFx> = HashSet::with_hasher(BuildFx);
        let mut victims_buf: Vec<u32> = Vec::with_capacity(8);
        let mut heap = crate::route_queue::Pending::new(self.limits.max_heap);
        let via_cost = self.plan.via_cost;
        let wrong = self
            .wrong_way_override
            .unwrap_or(self.plan.wrong_way_factor);
        let conflict = if self.close_expanded && soft {
            if self.allowed_victim.is_some() {
                via_cost.saturating_mul(SINGLE_OWNER_VIAS)
            } else {
                via_cost.saturating_mul(NEW_OWNER_VIAS)
            }
        } else {
            via_cost.saturating_mul(10)
        };
        let near_cost = via_cost;
        let hist_unit = via_cost / 2;
        let zones = self.notch_zones.get(&net).cloned().unwrap_or_default();
        let excluded = self.own_exclusions.get(&net).cloned().unwrap_or_default();
        let mut nbuf = Vec::with_capacity(8);
        let mut via_kinds = Vec::new();
        // Own pin metal, except where a terminal's escape reaches the graph:
        // a path that runs over, or drops a via onto, a pin of its own net
        // would connect that pin a second time (an RC loop through the pin
        // metal that extractors see as a mesh).
        let own_count = terminals.iter().try_fold(0usize, |n, t| {
            n.checked_add(t.shapes.len())
                .filter(|&n| n <= self.limits.max_active_nodes)
                .ok_or_else(|| budget("active detailed routing topology: same-net pin geometry"))
        })?;
        let mut own = Vec::new();
        own.try_reserve_exact(own_count)
            .map_err(|_| budget("same-net pin geometry allocation"))?;
        for t in terminals {
            let top = self.graph.point(plans[&t.pin].top).1;
            own.extend(t.shapes.iter().map(|s| (s.layer, s.rect, top)));
        }
        let own = crate::own_pins::OwnPins::with_index(
            own,
            self.input.layers.len(),
            &mut self.spatial.work,
            self.limits.max_comparisons,
            self.query_indices_override
                .as_ref()
                .map_or(self.plan.own_pin_index, |q| q.own_pin_index),
        )?;
        for (sink_index, t) in terminals[1..].iter().enumerate() {
            if let Some(started) = large_trace
                && sink_index.is_multiple_of(256)
            {
                trace(
                    "large net progress",
                    started,
                    format_args!(
                        "net {net} sink {sink_index}/{} expansions {}",
                        terminals.len(),
                        self.expansions
                    ),
                );
            }
            let start = plans[&t.pin].top;
            let start_via = plans[&t.pin].top_via;
            let start_pad_ok = self.escape_pad_ok(&plans[&t.pin]);
            if tree.contains(&start) {
                continue;
            }
            let mut tree_sorted = Vec::new();
            if self.close_expanded {
                self.history.ensure_prefix()?;
                if tree.len() > 1 {
                    tree_sorted
                        .try_reserve_exact(tree.len())
                        .map_err(|_| budget("routing tree sort allocation"))?;
                    tree_sorted.extend(tree.iter().copied());
                    tree_sorted.sort_unstable();
                }
            }
            let mut found = None;
            let mut limited = false;
            let mut touched_guide = false;
            let full_soft_limit = self
                .trial_search_limit
                .unwrap_or(self.limits.max_search_expansions);
            let stages: [(u64, usize, bool); 3] = if self.close_expanded && soft {
                let reuse_budget = self
                    .limits
                    .scouts
                    .as_ref()
                    .map_or(REUSE_ONLY_EXPANSIONS, |scouts| scouts.reuse_expansions);
                let soft_budget = self
                    .limits
                    .scouts
                    .as_ref()
                    .map_or(SOFT_SCOUT_EXPANSIONS, |scouts| scouts.soft_expansions);
                let reuse_limit = self
                    .limits
                    .max_hard_search_expansions
                    .unwrap_or(reuse_budget)
                    .min(reuse_budget)
                    .min(full_soft_limit);
                if self.allowed_victim.is_some() {
                    [
                        (heuristic_weight, reuse_limit, false),
                        (heuristic_weight, full_soft_limit, true),
                        (0, 0, true),
                    ]
                } else {
                    [
                        (heuristic_weight, reuse_limit, false),
                        (heuristic_weight, soft_budget.min(full_soft_limit), true),
                        if heuristic_weight == 3 && full_soft_limit <= soft_budget {
                            (0, 0, true)
                        } else {
                            (3, full_soft_limit, true)
                        },
                    ]
                }
            } else {
                let cap = if !soft {
                    if self.close_expanded
                        && let Some(limit) = self.trial_search_limit
                    {
                        limit
                    } else {
                        self.limits
                            .max_hard_search_expansions
                            .unwrap_or(self.limits.max_search_expansions)
                    }
                } else {
                    full_soft_limit
                };
                [(heuristic_weight, cap, true), (0, 0, true), (0, 0, true)]
            };
            for (stage, (pin_weight, pin_limit, new_owners_allowed)) in
                stages.into_iter().enumerate()
            {
                if pin_limit == 0 {
                    break;
                }
                self.epoch = self
                    .epoch
                    .checked_add(1)
                    .ok_or_else(|| budget("routing search count"))?;
                let epoch = self.epoch;
                // Prefer greater progress when priority costs tie. Taking
                // the smallest g first floods every equally short interior path.
                // Node id remains the final deterministic tie-break.
                heap.clear();
                self.search.begin(epoch);
                self.search.set(
                    start,
                    State {
                        cost: 0,
                        parent: NONE,
                        kind: WIRE,
                    },
                )?;
                heap.offer(
                    (
                        target
                            .distance(
                                self.graph.slot[&self.graph.point(start).0],
                                self.graph.point(start).1,
                                &self.target_costs,
                                &mut self.spatial.work,
                                self.limits.max_comparisons,
                            )?
                            .saturating_mul(pin_weight),
                        Reverse(0u64),
                        start,
                    ),
                    &mut self.search,
                )?;
                limited = false;
                touched_guide = false;
                let mut projection_attempts = 0;
                let mut search = 0usize;
                while let Some((priority, Reverse(cost), id)) = heap.pop(&mut self.search) {
                    let close_nodes = self.close_expanded || (pin_weight > 1 && search >= 32_768);
                    let Some((state, closed)) = self.search.get_with_closed(id) else {
                        continue;
                    };
                    if (close_nodes && closed) || state.cost != cost {
                        continue;
                    }
                    if tree.contains(&id) {
                        found = Some(id);
                        break;
                    }
                    // A bounded hard search may defer to the existing wider-guide
                    // and rip-up attempts. Partial metal is removed by the same
                    // failed-attempt cleanup as an exhausted frontier. Soft-search
                    // and aggregate budgets still stop the command explicitly.
                    if !soft && search >= pin_limit {
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!(
                                "[troute] deferred hard search net {net} pin {} expansions {search}",
                                t.pin
                            );
                        }
                        limited = true;
                        break;
                    }
                    if self
                        .trial_expansion_limit
                        .is_some_and(|limit| self.expansions >= limit)
                    {
                        limited = true;
                        break;
                    }
                    if soft && search == pin_limit {
                        if pin_limit == full_soft_limit
                            && std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some()
                        {
                            eprintln!(
                                "[troute] search cap net {net} pin {} soft {soft} repair_step {round} ripups {} start {:?} root {:?} current {:?} tree_nodes {} targets {} cost {cost}",
                                t.pin,
                                rips.get(&net).copied().unwrap_or(0),
                                self.graph.point(start),
                                (root_layer, root_point),
                                self.graph.point(id),
                                tree.len(),
                                target.len(),
                            );
                        }
                        limited = true;
                        break;
                    }
                    self.tick(&mut search, "detailed", t.pin, net)?;
                    if close_nodes {
                        self.search.close(id);
                    }
                    let (l, t_, s_) = self.graph.locate(id);
                    let layer = self.graph.layers[l].layer;
                    let p = self.graph.xy(l, t_, s_);
                    let layer_milli = self.layer_milli[layer as usize];
                    // Axis of the wire step that reached this node (None after
                    // a via or at the start); only read for the bend surcharge.
                    let incoming_wire = id != start && state.kind == WIRE;
                    let incoming_vertical =
                        if self.bend_cost != 0 && incoming_wire && state.parent != NONE {
                            let (parent_layer, at) = self.graph.point(state.parent);
                            (parent_layer == layer).then_some(at[0] == p[0])
                        } else {
                            None
                        };
                    let target_distance = target.bounds_distance(p);
                    let interior_distance = if target_distance == 0 {
                        // During this search the tree is fixed. A non-saturated
                        // queue score retains exactly g + weight*h, so reuse h.
                        Some(if priority != u64::MAX {
                            (priority - cost) / pin_weight
                        } else {
                            target.distance(
                                l,
                                p,
                                &self.target_costs,
                                &mut self.spatial.work,
                                self.limits.max_comparisons,
                            )?
                        })
                    } else {
                        None
                    };
                    self.graph.neighbors(id, &mut nbuf);
                    // Dense channels otherwise retry nearly identical long-span
                    // probes at every unit stop. These optional edges are sampled;
                    // ordinary edges still cover every legal local detour.
                    if projection_attempts < MAX_TARGET_PROJECTIONS_PER_SINK
                        && (search <= 16 || s_.is_multiple_of(64))
                    {
                        projection_attempts += 1;
                        let work = self.graph.target_neighbors(id, root_point, &mut nbuf);
                        self.spatial.work = self
                            .spatial
                            .work
                            .checked_add(work)
                            .filter(|&n| n <= self.limits.max_comparisons)
                            .ok_or_else(|| budget("target projection work"))?;
                    }
                    // Minimum area depends on the incoming path, so it cannot be
                    // a general edge restriction in a one-cost-per-node search.
                    // Initial routes use bounded geometric cleanup; a net whose
                    // cleanup fails is retried with conservative strict rules.
                    // Area-aware ordinary searches forbid short routed stacks
                    // and, at level 2, short stacks on an escape's top metal;
                    // at level 1 an escape stack only costs more.
                    let mut escape_stack = false;
                    let no_stack =
                        (strict || self.area_level > 0) && !self.stack_ok[layer as usize] && {
                            let need = self.min_run[layer as usize];
                            let mut run = 0u64;
                            let mut cur = id;
                            let mut steps = 0usize;
                            loop {
                                if cur == start {
                                    escape_stack = start_via && !start_pad_ok && run < need;
                                    break (strict || self.area_level > 1) && escape_stack;
                                }
                                let previous = self
                                    .search
                                    .get(cur)
                                    .ok_or_else(|| invalid("missing routing parent state"))?;
                                if previous.kind != WIRE {
                                    let kind = previous.kind as usize;
                                    break !self.via_pad_ok[layer as usize][kind] && run < need;
                                }
                                let prev = previous.parent;
                                run += distance(self.graph.point(cur).1, self.graph.point(prev).1)?;
                                cur = prev;
                                steps += 1;
                                if run >= need || steps > 64 {
                                    break false;
                                }
                            }
                        };
                    for &(next, mv) in nbuf.iter() {
                        let previous_cost = if close_nodes {
                            match self.search.get_with_closed(next) {
                                Some((_, true)) => continue,
                                Some((state, false)) => Some(state.cost),
                                None => None,
                            }
                        } else {
                            None
                        };
                        let (nl, q) = self.graph.point(next);
                        if !self.plan.allows_routing_layer(nl) {
                            continue;
                        }
                        let mut next_distance = None;
                        if matches!(mv, Move::Along) && id.abs_diff(next) > 1 {
                            if let Some(current) = interior_distance {
                                let remaining = target.distance(
                                    self.graph.slot[&nl],
                                    q,
                                    &self.target_costs,
                                    &mut self.spatial.work,
                                    self.limits.max_comparisons,
                                )?;
                                if remaining >= current {
                                    continue;
                                }
                                next_distance = Some(remaining);
                            } else if target.bounds_distance(q) >= target_distance {
                                continue;
                            }
                        }
                        let joins = tree.contains(&next);
                        if self.gmark[self.cells.of(q) as usize] != self.gepoch && !joins {
                            touched_guide = true;
                            continue;
                        }
                        let mut step = match mv {
                            Move::Along => scaled(distance(p, q)?, layer_milli),
                            Move::Wrong => {
                                scaled(distance(p, q)?.saturating_mul(wrong), layer_milli)
                            }
                            Move::Via(pi) if escape_stack => self.pair_via[pi].saturating_mul(3),
                            Move::Via(pi) => self.pair_via[pi],
                        };
                        if self.bend_cost != 0
                            && !matches!(mv, Move::Via(_))
                            && incoming_vertical.is_some_and(|v| v != (p[0] == q[0]))
                        {
                            step = step.saturating_add(self.bend_cost);
                        }
                        // No search record changes while this move's costs and
                        // geometry are checked.
                        let previous_cost = if close_nodes {
                            previous_cost
                        } else {
                            self.search.get(next).map(|state| state.cost)
                        };
                        if previous_cost.is_some_and(|old| old <= cost.saturating_add(step)) {
                            continue;
                        }
                        let jump = if matches!(mv, Move::Along) {
                            id.abs_diff(next) as usize
                        } else {
                            1
                        };
                        if jump > 1 {
                            let from_cell = self.cells.of(p);
                            let to_cell = self.cells.of(q);
                            let stride = if p[0] == q[0] { self.cells.nx } else { 1 };
                            let cell_count = from_cell.abs_diff(to_cell) as usize / stride + 1;
                            let inspect_nodes = tree.len() > 1 || !self.history.is_zero();
                            let extra_work = if !inspect_nodes {
                                0
                            } else if self.close_expanded {
                                tree_sorted.len().max(1).ilog2() as usize + 1
                            } else {
                                jump
                            };
                            self.spatial.work = self
                                .spatial
                                .work
                                .checked_add(cell_count + extra_work)
                                .filter(|&n| n <= self.limits.max_comparisons)
                                .ok_or_else(|| budget("routing macro-move work"))?;
                            let before_end = if next > id { next - 1 } else { next + 1 };
                            let only_end_in_cell =
                                self.cells.of(self.graph.point(before_end).1) != to_cell;
                            let mut usable = true;
                            for cell in
                                (from_cell.min(to_cell)..=from_cell.max(to_cell)).step_by(stride)
                            {
                                if self.gmark[cell as usize] != self.gepoch
                                    && !(cell == to_cell && joins && only_end_in_cell)
                                {
                                    touched_guide = true;
                                    usable = false;
                                    break;
                                }
                            }
                            if tree.len() == 1 && id.min(next) < root && root < id.max(next) {
                                usable = false;
                            }
                            if usable && inspect_nodes {
                                if self.close_expanded {
                                    if tree.len() > 1 {
                                        let idx =
                                            tree_sorted.partition_point(|&n| n <= id.min(next));
                                        if tree_sorted.get(idx).is_some_and(|&n| n < id.max(next)) {
                                            usable = false;
                                        }
                                    }
                                    if usable && !self.history.is_zero() {
                                        let (h_lo, h_hi) = if next > id {
                                            (id + 1, next)
                                        } else {
                                            (next, id - 1)
                                        };
                                        let (h_sum, h_work) = self.history.range_sum(h_lo, h_hi);
                                        self.spatial.work = self
                                            .spatial
                                            .work
                                            .checked_add(h_work)
                                            .filter(|&n| n <= self.limits.max_comparisons)
                                            .ok_or_else(|| budget("routing macro-move work"))?;
                                        step = step.saturating_add(h_sum.saturating_mul(hist_unit));
                                    }
                                } else {
                                    for node in id.min(next)..=id.max(next) {
                                        if node == id {
                                            continue;
                                        }
                                        if node != next && tree.contains(&node) {
                                            usable = false;
                                            break;
                                        }
                                        if !self.history.is_zero() {
                                            step = step.saturating_add(
                                                u64::from(self.history.get(node))
                                                    .saturating_mul(hist_unit),
                                            );
                                        }
                                    }
                                }
                            }
                            if !usable {
                                continue;
                            }
                        } else {
                            step = step.saturating_add(
                                u64::from(self.history.get(next)).saturating_mul(hist_unit),
                            );
                        }
                        let base = cost.saturating_add(step);
                        if previous_cost.is_some_and(|old| old <= base) {
                            continue;
                        }
                        let (kind, extra) = match mv {
                            Move::Via(pi) => {
                                if zoned_point(&excluded, layer, nl, p) {
                                    continue;
                                }
                                // A wire that ends here on this layer wants the
                                // pad elongated along it (end-of-line enclosure).
                                via_kinds.clear();
                                for index in 0..self.graph.pairs[pi].kinds.len() {
                                    let kind = self.graph.pairs[pi].kinds[index];
                                    if no_stack && !self.via_pad_ok[layer as usize][kind] {
                                        continue;
                                    }
                                    if strict
                                        && joins
                                        && via_nodes.get(&next) == Some(&false)
                                        && !self.via_pad_ok[nl as usize][kind]
                                    {
                                        continue;
                                    }
                                    if !self.via_on_own_pin(kind, p, &own)? {
                                        via_kinds.push(kind);
                                    }
                                }
                                if via_kinds.is_empty() {
                                    continue;
                                }
                                if incoming_wire && via_kinds.len() > 1 {
                                    let vertical = incoming_vertical.unwrap_or_else(|| {
                                        self.graph.point(state.parent).1[0] == p[0]
                                    });
                                    // Stable 2-way partition: preferred pad-along variants first
                                    // without full sort overhead on the 2-4 element hot slice.
                                    let mut front = 0usize;
                                    for idx in 0..via_kinds.len() {
                                        if self.pad_along(via_kinds[idx], layer, vertical) {
                                            if idx != front {
                                                let k = via_kinds[idx];
                                                via_kinds.copy_within(front..idx, front + 1);
                                                via_kinds[front] = k;
                                            }
                                            front += 1;
                                        }
                                    }
                                }
                                if soft {
                                    let mut best: Option<(u64, usize)> = None;
                                    for &k in &via_kinds {
                                        if let Some(near) = self.spatial.via_probe_soft_into(
                                            k,
                                            p,
                                            net,
                                            &mut victims_buf,
                                        )? {
                                            if self.allowed_victim.is_some_and(|allowed| {
                                                victims_buf.iter().any(|&owner| owner != allowed)
                                            }) || self
                                                .protected
                                                .is_some_and(|p| victims_buf.contains(&p))
                                            {
                                                continue;
                                            }
                                            if !new_owners_allowed
                                                && victims_buf
                                                    .iter()
                                                    .any(|v| !victims_all.contains(v))
                                            {
                                                continue;
                                            }
                                            let c = victims_buf
                                                .iter()
                                                .map(|v| {
                                                    if self.close_expanded {
                                                        // Earlier sinks have already committed to
                                                        // removing this owner. Keep only a small
                                                        // traversal cost instead of paying for a
                                                        // second victim. No per-path owner sets.
                                                        if victims_all.contains(v) {
                                                            via_cost
                                                        } else if self.allowed_victim.is_none() {
                                                            conflict.saturating_mul(
                                                                1 + rips
                                                                    .get(v)
                                                                    .copied()
                                                                    .unwrap_or(0)
                                                                    as u64,
                                                            )
                                                        } else {
                                                            conflict
                                                        }
                                                    } else {
                                                        conflict.saturating_mul(
                                                            1 + rips.get(v).copied().unwrap_or(0)
                                                                as u64,
                                                        )
                                                    }
                                                })
                                                .fold(0u64, u64::saturating_add)
                                                .saturating_add(if near { near_cost } else { 0 });
                                            if near && (strict || zoned_point(&zones, layer, nl, p))
                                            {
                                                continue;
                                            }
                                            if best.is_none_or(|b| c < b.0) {
                                                best = Some((c, k));
                                            }
                                            if c == 0 {
                                                break;
                                            }
                                        }
                                    }
                                    match best {
                                        Some((c, k)) => (k as u32, c),
                                        None => continue,
                                    }
                                } else if strict || zoned_point(&zones, layer, nl, p) {
                                    let mut chosen = None;
                                    for &k in &via_kinds {
                                        if self.spatial.via_probe(k, p, net)? == Some(false) {
                                            chosen = Some(k);
                                            break;
                                        }
                                    }
                                    match chosen {
                                        Some(k) => (k as u32, 0),
                                        None => continue,
                                    }
                                } else {
                                    match self.spatial.choose(&via_kinds, p, net)? {
                                        Some(k) => (k as u32, 0),
                                        None => continue,
                                    }
                                }
                            }
                            _ => {
                                let rect = self.edge_rect(layer, p, q, net)?;
                                if zoned(&excluded, layer, rect) {
                                    continue;
                                }
                                if own.blocks(
                                    layer,
                                    rect,
                                    &[p, q],
                                    &mut self.spatial.work,
                                    self.limits.max_comparisons,
                                )? {
                                    continue;
                                }
                                if soft {
                                    let Some(near) = self.spatial.probe_soft_into(
                                        layer,
                                        rect,
                                        net,
                                        &mut victims_buf,
                                    )?
                                    else {
                                        continue;
                                    };
                                    if near && (strict || zoned(&zones, layer, rect)) {
                                        continue;
                                    }
                                    if self.allowed_victim.is_some_and(|allowed| {
                                        victims_buf.iter().any(|&owner| owner != allowed)
                                    }) || self
                                        .protected
                                        .is_some_and(|p| victims_buf.contains(&p))
                                    {
                                        continue;
                                    }
                                    if !new_owners_allowed
                                        && victims_buf.iter().any(|v| !victims_all.contains(v))
                                    {
                                        continue;
                                    }
                                    (
                                        WIRE,
                                        victims_buf
                                            .iter()
                                            .map(|v| {
                                                if self.close_expanded {
                                                    // Earlier sinks have already committed to
                                                    // removing this owner. Keep only a small
                                                    // traversal cost instead of paying for a
                                                    // second victim. No per-path owner sets.
                                                    if victims_all.contains(v) {
                                                        via_cost
                                                    } else if self.allowed_victim.is_none() {
                                                        conflict.saturating_mul(
                                                            1 + rips.get(v).copied().unwrap_or(0)
                                                                as u64,
                                                        )
                                                    } else {
                                                        conflict
                                                    }
                                                } else {
                                                    conflict.saturating_mul(
                                                        1 + rips.get(v).copied().unwrap_or(0)
                                                            as u64,
                                                    )
                                                }
                                            })
                                            .fold(0u64, u64::saturating_add)
                                            .saturating_add(if near { near_cost } else { 0 }),
                                    )
                                } else {
                                    match self.spatial.probe(layer, rect, net)? {
                                        None => continue,
                                        Some(true) if strict || zoned(&zones, layer, rect) => {
                                            continue;
                                        }
                                        Some(near) => (WIRE, if near { near_cost } else { 0 }),
                                    }
                                }
                            }
                        };
                        let nc = base.saturating_add(extra);
                        if previous_cost.is_some_and(|old| old <= nc) {
                            continue;
                        }
                        self.search.set(
                            next,
                            State {
                                cost: nc,
                                parent: id,
                                kind,
                            },
                        )?;
                        let remaining = match next_distance {
                            Some(value) => value,
                            None => target.distance(
                                self.graph.slot[&nl],
                                q,
                                &self.target_costs,
                                &mut self.spatial.work,
                                self.limits.max_comparisons,
                            )?,
                        };
                        heap.offer(
                            (
                                nc.saturating_add(remaining.saturating_mul(pin_weight)),
                                Reverse(nc),
                                next,
                            ),
                            &mut self.search,
                        )
                        .map_err(|e| budget(&format!("{e}; pin {} net {net}", t.pin)))?;
                    }
                }
                if soft && std::env::var("RUSTROAD_ROUTE_TRACE").is_ok_and(|v| v == "2") {
                    eprintln!(
                        "[troute-search] {}",
                        serde_json::json!({
                            "round": round, "net": net, "pin": t.pin, "stage": stage,
                            "weight": pin_weight, "cap": pin_limit, "expansions": search,
                        "new_owners_allowed": new_owners_allowed,
                            "owner": self.allowed_victim, "selected_owners": victims_all.len(),
                            "status": if found.is_some() { "routed" } else if limited { "limited" } else { "exhausted" },
                        })
                    );
                }
                // Exhausting the reuse-only graph says nothing about a path
                // that may displace another owner. Continue to the soft stage.
                if found.is_some() || (!limited && new_owners_allowed) {
                    break;
                }
            }
            let Some(mut current) = found else {
                self.last_search_touched_guide = touched_guide;
                for id in out.shapes.drain(..) {
                    self.spatial.remove(id);
                }
                return Ok(if limited {
                    Outcome::Limited(t.pin)
                } else {
                    Outcome::Failed(t.pin)
                });
            };
            // Trace back, commit shapes so later sinks see this net's metal.
            let mut path = Vec::new();
            loop {
                let state = self
                    .search
                    .get(current)
                    .ok_or_else(|| invalid("missing routing trace state"))?;
                if state.parent == NONE {
                    break;
                }
                let prev = state.parent;
                let a = self.graph.locate(prev);
                let b = self.graph.locate(current);
                if state.kind == WIRE && a.0 == b.0 && a.1 == b.1 && prev.abs_diff(current) > 1 {
                    let mut at = current;
                    while at != prev {
                        if path.len() >= self.limits.max_search_expansions {
                            return Err(budget("routing macro trace limit"));
                        }
                        let before = if at < prev { at + 1 } else { at - 1 };
                        path.push((before, at, state.kind));
                        at = before;
                    }
                } else {
                    path.push((prev, current, state.kind));
                }
                current = prev;
                if path.len() > self.limits.max_search_expansions {
                    return Err(budget("routing trace limit"));
                }
            }
            // Collinear new wire edges of one track line become one shape.
            type Line = (u32, bool, i64);
            type Span = (i64, i64, u32, u32);
            let mut lines: BTreeMap<Line, Vec<Span>> = BTreeMap::new();
            for &(a, b, kind) in &path {
                let (la, pa) = self.graph.point(a);
                let (lb, pb) = self.graph.point(b);
                let key = (a.min(b), a.max(b));
                if edges.contains_key(&key) {
                    continue;
                }
                if edges.len() >= self.limits.max_segments {
                    return Err(budget("detailed routing net size"));
                }
                let new_nodes = usize::from(!tree.contains(&a)) + usize::from(!tree.contains(&b));
                if edges.len() >= self.limits.max_active_nodes
                    || tree.len().saturating_add(new_nodes) > self.limits.max_active_nodes
                {
                    return Err(budget("active detailed routing topology"));
                }
                edges.insert(key, kind);
                tree.insert(a);
                tree.insert(b);
                if la == lb {
                    let vertical = pa[0] == pb[0];
                    let (cross, lo, hi) = if vertical {
                        (pa[0], pa[1].min(pb[1]), pa[1].max(pb[1]))
                    } else {
                        (pa[1], pa[0].min(pb[0]), pa[0].max(pb[0]))
                    };
                    lines
                        .entry((la, vertical, cross))
                        .or_default()
                        .push((lo, hi, a, b));
                } else {
                    target.add(
                        self.graph.slot[&la],
                        pa,
                        pa,
                        &mut self.spatial.work,
                        self.limits.max_comparisons,
                    )?;
                    target.add(
                        self.graph.slot[&lb],
                        pb,
                        pb,
                        &mut self.spatial.work,
                        self.limits.max_comparisons,
                    )?;
                    for (node, layer) in [(a, la), (b, lb)] {
                        let enough = self.via_pad_ok[layer as usize][kind as usize];
                        via_nodes
                            .entry(node)
                            .and_modify(|value| *value |= enough)
                            .or_insert(enough);
                    }
                    if soft
                        && let Soft::Clear { victims, .. } =
                            self.spatial.via_probe_soft(kind as usize, pa, net)?
                        && !victims.is_empty()
                    {
                        victims_all.extend(victims);
                        self.note_history(b)?;
                    }
                    for s in &self.input.vias[kind as usize].shapes {
                        out.shapes.push(self.spatial.add_routed(Blockage {
                            layer: s.layer,
                            rect: shifted(s.rect, pa)?,
                            net: Some(net),
                        })?);
                    }
                }
            }
            for ((layer, vertical, cross), mut spans) in lines {
                spans.sort_unstable();
                let mut first = 0;
                while first < spans.len() {
                    let (lo, mut hi, _, _) = spans[first];
                    let mut end = first + 1;
                    while end < spans.len() && spans[end].0 <= hi {
                        hi = hi.max(spans[end].1);
                        end += 1;
                    }
                    let (pa, pb) = if vertical {
                        ([cross, lo], [cross, hi])
                    } else {
                        ([lo, cross], [hi, cross])
                    };
                    target.add(
                        self.graph.slot[&layer],
                        pa,
                        pb,
                        &mut self.spatial.work,
                        self.limits.max_comparisons,
                    )?;
                    let rect = self.edge_rect(layer, pa, pb, net)?;
                    if soft
                        && let Soft::Clear { victims, .. } =
                            self.spatial.probe_soft(layer, rect, net)?
                        && !victims.is_empty()
                    {
                        victims_all.extend(victims);
                        // A crossing is local to its conflicting unit edges.
                        // Marking the entire run also penalizes clear space and
                        // can exhaust sparse history on a single long wire.
                        for &(_, _, a, b) in &spans[first..end] {
                            let unit = self.edge_rect(
                                layer,
                                self.graph.point(a).1,
                                self.graph.point(b).1,
                                net,
                            )?;
                            match self.spatial.probe_soft(layer, unit, net)? {
                                Soft::Clear { victims, .. } if !victims.is_empty() => {
                                    self.note_history(b)?;
                                }
                                Soft::Clear { .. } => {}
                                Soft::Blocked => {
                                    return Err(invalid(
                                        "merged routing span contains blocked unit geometry",
                                    ));
                                }
                            }
                        }
                    }
                    out.shapes.push(self.spatial.add_routed(Blockage {
                        layer,
                        rect,
                        net: Some(net),
                    })?);
                    first = end;
                }
            }
            target.add(
                self.graph.slot[&self.graph.point(start).0],
                self.graph.point(start).1,
                self.graph.point(start).1,
                &mut self.spatial.work,
                self.limits.max_comparisons,
            )?;
            tree.insert(start);
            if start_via {
                via_nodes
                    .entry(start)
                    .and_modify(|value| *value |= start_pad_ok)
                    .or_insert(start_pad_ok);
            }
        }
        victims_all.remove(&net);
        let mut wires = Vec::new();
        for ((a, b), kind) in edges {
            let (la, pa) = self.graph.point(a);
            let (lb, pb) = self.graph.point(b);
            if la == lb {
                wires.push(Wire {
                    net,
                    layer: la,
                    start: pa,
                    end: pb,
                });
            } else {
                if kind == WIRE {
                    return Err(invalid("missing path via"));
                }
                out.vias.push(Via { net, kind, at: pa });
            }
        }
        let vias: Vec<&Via> = out
            .vias
            .iter()
            .chain(terminals.iter().flat_map(|t| plans[&t.pin].vias.iter()))
            .collect();
        let access: Vec<&Access> = terminals.iter().map(|t| &plans[&t.pin].access).collect();
        let pairs: Vec<(u32, u32)> = self.input.vias.iter().map(|v| (v.lower, v.upper)).collect();
        out.wires = crate::wire_runs::collinear_runs(
            &wires.iter().collect::<Vec<_>>(),
            &vias,
            &pairs,
            &access,
            self.limits.max_comparisons,
        )?;
        let mut victims_out: Vec<u32> = victims_all.into_iter().collect();
        victims_out.sort_unstable();
        Ok(Outcome::Routed(out, victims_out))
    }

    /// Read-only hard initial-pass detailed routing for one net (runs both
    /// guide-exact and corridor-expanded attempts on a worker-local scratch).
    /// Requires empty history, empty notch_zones, and empty own_exclusions.
    #[allow(clippy::too_many_arguments)]
    fn route_net_hard_readonly(
        &self,
        worker: &mut DetailWorker,
        base_work: usize,
        base_exp: usize,
        net: u32,
        terminals: &[&Terminal],
        plans: &HashMap<u32, Plan>,
        guide: &[u32],
        first_pass_cap: Option<usize>,
    ) -> Result<(RawOutcome, usize, usize)> {
        let mut work = base_work;
        let mut exp_delta = 0usize;
        let mut terms: Vec<&Terminal> = terminals.to_vec();
        let mut swapped = false;
        let mut last_outcome = RawOutcome::Failed;

        let heuristic_weight = match self.plan.qor.as_ref() {
            Some(q)
                if self.heuristic_weight_override.is_none()
                    && terms.len() <= q.small_net_terminals =>
            {
                q.small_net_weight
            }
            _ => self.detail_weight(false),
        };
        let via_cost = self.plan.via_cost;
        let near_cost = via_cost;
        let wrong = self
            .wrong_way_override
            .unwrap_or(self.plan.wrong_way_factor);
        let pin_limit = if self.close_expanded
            && let Some(limit) = first_pass_cap
        {
            limit
        } else {
            self.limits
                .max_hard_search_expansions
                .unwrap_or(self.limits.max_search_expansions)
        };

        if terms.iter().any(|t| {
            !self
                .plan
                .allows_routing_layer(self.graph.point(plans[&t.pin].top).0)
        }) {
            return Err(no_route(
                "pin escape top lies outside signal-routing layers",
            ));
        }
        let own_count = terms.iter().try_fold(0usize, |n, t| {
            n.checked_add(t.shapes.len())
                .filter(|&n| n <= self.limits.max_active_nodes)
                .ok_or_else(|| budget("active detailed routing topology: same-net pin geometry"))
        })?;
        let mut own_vec = Vec::new();
        own_vec
            .try_reserve_exact(own_count)
            .map_err(|_| budget("same-net pin geometry allocation"))?;
        for t in &terms {
            let top = self.graph.point(plans[&t.pin].top).1;
            own_vec.extend(t.shapes.iter().map(|s| (s.layer, s.rect, top)));
        }
        let own = crate::own_pins::OwnPins::with_index(
            own_vec,
            self.input.layers.len(),
            &mut work,
            self.limits.max_comparisons,
            self.query_indices_override
                .as_ref()
                .map_or(self.plan.own_pin_index, |q| q.own_pin_index),
        )?;

        for expand_by in [None, Some(self.plan.expand_margin)] {
            if self.close_expanded {
                if let Some(m) = expand_by {
                    worker.mark_region_corridor(&self.cells, guide, m);
                } else {
                    worker.mark_region(&self.cells, guide, None);
                }
            } else {
                worker.mark_region(&self.cells, guide, expand_by);
            }

            let mut local_own: Vec<(u32, Rect)> = Vec::new();
            let mut edges: BTreeMap<(u32, u32), u32> = BTreeMap::new();
            let root = plans[&terms[0].pin].top;
            let (root_layer, root_point) = self.graph.point(root);
            let mut target = crate::routing_target::TreeDistance::new(
                self.graph.slot[&root_layer],
                root_point,
                self.limits.max_target_segments,
            )?;
            let mut tree: HashSet<u32, BuildFx> = HashSet::with_hasher(BuildFx);
            tree.insert(root);
            let mut attempt_failed: Option<(bool, u32, bool)> = None;

            for t in &terms[1..] {
                let start = plans[&t.pin].top;
                let start_via = plans[&t.pin].top_via;
                let start_pad_ok = self.escape_pad_ok(&plans[&t.pin]);
                if tree.contains(&start) {
                    continue;
                }
                let mut tree_sorted = Vec::new();
                if self.close_expanded && tree.len() > 1 {
                    tree_sorted
                        .try_reserve_exact(tree.len())
                        .map_err(|_| budget("routing tree sort allocation"))?;
                    tree_sorted.extend(tree.iter().copied());
                    tree_sorted.sort_unstable();
                }

                worker.epoch = worker
                    .epoch
                    .checked_add(1)
                    .ok_or_else(|| budget("routing search count"))?;
                let epoch = worker.epoch;
                worker.heap.clear();
                worker.search.begin(epoch);
                worker.search.set(
                    start,
                    State {
                        cost: 0,
                        parent: NONE,
                        kind: WIRE,
                    },
                )?;
                worker.heap.offer(
                    (
                        target
                            .distance(
                                self.graph.slot[&self.graph.point(start).0],
                                self.graph.point(start).1,
                                &self.target_costs,
                                &mut work,
                                self.limits.max_comparisons,
                            )?
                            .saturating_mul(heuristic_weight),
                        Reverse(0u64),
                        start,
                    ),
                    &mut worker.search,
                )?;
                let mut found = None;
                let mut limited = false;
                let mut touched_guide = false;
                let mut projection_attempts = 0usize;
                let mut search = 0usize;
                while let Some((priority, Reverse(cost), id)) = worker.heap.pop(&mut worker.search)
                {
                    let close_nodes =
                        self.close_expanded || (heuristic_weight > 1 && search >= 32_768);
                    let Some((state, closed)) = worker.search.get_with_closed(id) else {
                        continue;
                    };
                    if (close_nodes && closed) || state.cost != cost {
                        continue;
                    }
                    if tree.contains(&id) {
                        found = Some(id);
                        break;
                    }
                    if search >= pin_limit {
                        limited = true;
                        break;
                    }
                    search += 1;
                    exp_delta += 1;
                    if search > self.limits.max_search_expansions {
                        return Err(budget(&format!(
                            "routing expansion limit: per-search detailed, pin {} net {net}",
                            t.pin
                        )));
                    }
                    if base_exp.saturating_add(exp_delta) > self.limits.max_expansions {
                        return Err(budget(&format!(
                            "routing expansion limit: total detailed, pin {} net {net}",
                            t.pin
                        )));
                    }
                    if close_nodes {
                        worker.search.close(id);
                    }
                    let (l, t_, s_) = self.graph.locate(id);
                    let layer = self.graph.layers[l].layer;
                    let p = self.graph.xy(l, t_, s_);
                    let layer_milli = self.layer_milli[layer as usize];
                    let incoming_wire = id != start && state.kind == WIRE;
                    let incoming_vertical =
                        if self.bend_cost != 0 && incoming_wire && state.parent != NONE {
                            let (parent_layer, at) = self.graph.point(state.parent);
                            (parent_layer == layer).then_some(at[0] == p[0])
                        } else {
                            None
                        };
                    let target_distance = target.bounds_distance(p);
                    let interior_distance = if target_distance == 0 {
                        Some(if priority != u64::MAX {
                            (priority - cost) / heuristic_weight
                        } else {
                            target.distance(
                                l,
                                p,
                                &self.target_costs,
                                &mut work,
                                self.limits.max_comparisons,
                            )?
                        })
                    } else {
                        None
                    };
                    self.graph.neighbors(id, &mut worker.nbuf);
                    if projection_attempts < MAX_TARGET_PROJECTIONS_PER_SINK
                        && (search <= 16 || s_.is_multiple_of(64))
                    {
                        projection_attempts += 1;
                        let pw = self
                            .graph
                            .target_neighbors(id, root_point, &mut worker.nbuf);
                        work = work
                            .checked_add(pw)
                            .filter(|&n| n <= self.limits.max_comparisons)
                            .ok_or_else(|| budget("target projection work"))?;
                    }
                    let mut escape_stack = false;
                    let no_stack = self.area_level > 0 && !self.stack_ok[layer as usize] && {
                        let need = self.min_run[layer as usize];
                        let mut run = 0u64;
                        let mut cur = id;
                        let mut steps = 0usize;
                        loop {
                            if cur == start {
                                escape_stack = start_via && !start_pad_ok && run < need;
                                break self.area_level > 1 && escape_stack;
                            }
                            let previous = worker
                                .search
                                .get(cur)
                                .ok_or_else(|| invalid("missing routing parent state"))?;
                            if previous.kind != WIRE {
                                let kind = previous.kind as usize;
                                break !self.via_pad_ok[layer as usize][kind] && run < need;
                            }
                            let prev = previous.parent;
                            run += distance(self.graph.point(cur).1, self.graph.point(prev).1)?;
                            cur = prev;
                            steps += 1;
                            if run >= need || steps > 64 {
                                break false;
                            }
                        }
                    };
                    for &(next, mv) in &worker.nbuf {
                        let previous_cost = if close_nodes {
                            match worker.search.get_with_closed(next) {
                                Some((_, true)) => continue,
                                Some((st, false)) => Some(st.cost),
                                None => None,
                            }
                        } else {
                            None
                        };
                        let (nl, q) = self.graph.point(next);
                        if !self.plan.allows_routing_layer(nl) {
                            continue;
                        }
                        let mut next_distance = None;
                        if matches!(mv, Move::Along) && id.abs_diff(next) > 1 {
                            if let Some(current) = interior_distance {
                                let remaining = target.distance(
                                    self.graph.slot[&nl],
                                    q,
                                    &self.target_costs,
                                    &mut work,
                                    self.limits.max_comparisons,
                                )?;
                                if remaining >= current {
                                    continue;
                                }
                                next_distance = Some(remaining);
                            } else if target.bounds_distance(q) >= target_distance {
                                continue;
                            }
                        }
                        let joins = tree.contains(&next);
                        if worker.gmark[self.cells.of(q) as usize] != worker.gepoch && !joins {
                            touched_guide = true;
                            continue;
                        }
                        let mut step = match mv {
                            Move::Along => scaled(distance(p, q)?, layer_milli),
                            Move::Wrong => {
                                scaled(distance(p, q)?.saturating_mul(wrong), layer_milli)
                            }
                            Move::Via(pi) if escape_stack => self.pair_via[pi].saturating_mul(3),
                            Move::Via(pi) => self.pair_via[pi],
                        };
                        if self.bend_cost != 0
                            && !matches!(mv, Move::Via(_))
                            && incoming_vertical.is_some_and(|v| v != (p[0] == q[0]))
                        {
                            step = step.saturating_add(self.bend_cost);
                        }
                        let previous_cost = if close_nodes {
                            previous_cost
                        } else {
                            worker.search.get(next).map(|st| st.cost)
                        };
                        if previous_cost.is_some_and(|old| old <= cost.saturating_add(step)) {
                            continue;
                        }
                        let jump = if matches!(mv, Move::Along) {
                            id.abs_diff(next) as usize
                        } else {
                            1
                        };
                        if jump > 1 {
                            let from_cell = self.cells.of(p);
                            let to_cell = self.cells.of(q);
                            let stride = if p[0] == q[0] { self.cells.nx } else { 1 };
                            let cell_count = from_cell.abs_diff(to_cell) as usize / stride + 1;
                            let inspect_nodes = tree.len() > 1;
                            let extra_work = if !inspect_nodes {
                                0
                            } else if self.close_expanded {
                                tree_sorted.len().max(1).ilog2() as usize + 1
                            } else {
                                jump
                            };
                            work = work
                                .checked_add(cell_count + extra_work)
                                .filter(|&n| n <= self.limits.max_comparisons)
                                .ok_or_else(|| budget("routing macro-move work"))?;
                            let before_end = if next > id { next - 1 } else { next + 1 };
                            let only_end_in_cell =
                                self.cells.of(self.graph.point(before_end).1) != to_cell;
                            let mut usable = true;
                            for cell in
                                (from_cell.min(to_cell)..=from_cell.max(to_cell)).step_by(stride)
                            {
                                if worker.gmark[cell as usize] != worker.gepoch
                                    && !(cell == to_cell && joins && only_end_in_cell)
                                {
                                    touched_guide = true;
                                    usable = false;
                                    break;
                                }
                            }
                            if tree.len() == 1 && id.min(next) < root && root < id.max(next) {
                                usable = false;
                            }
                            if usable && inspect_nodes {
                                if self.close_expanded {
                                    let idx = tree_sorted.partition_point(|&n| n <= id.min(next));
                                    if tree_sorted.get(idx).is_some_and(|&n| n < id.max(next)) {
                                        usable = false;
                                    }
                                } else {
                                    for node in id.min(next)..=id.max(next) {
                                        if node != id && node != next && tree.contains(&node) {
                                            usable = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if !usable {
                                continue;
                            }
                        }
                        let base = cost.saturating_add(step);
                        if previous_cost.is_some_and(|old| old <= base) {
                            continue;
                        }
                        let (kind, extra) = match mv {
                            Move::Via(pi) => {
                                worker.via_kinds.clear();
                                for &k in &self.graph.pairs[pi].kinds {
                                    if no_stack && !self.via_pad_ok[layer as usize][k] {
                                        continue;
                                    }
                                    if !self.via_on_own_pin_work(k, p, &own, &mut work)? {
                                        worker.via_kinds.push(k);
                                    }
                                }
                                if worker.via_kinds.is_empty() {
                                    continue;
                                }
                                if incoming_wire && worker.via_kinds.len() > 1 {
                                    let vertical = incoming_vertical.unwrap_or_else(|| {
                                        self.graph.point(state.parent).1[0] == p[0]
                                    });
                                    let mut front = 0usize;
                                    for idx in 0..worker.via_kinds.len() {
                                        if self.pad_along(worker.via_kinds[idx], layer, vertical) {
                                            if idx != front {
                                                let k = worker.via_kinds[idx];
                                                worker.via_kinds.copy_within(front..idx, front + 1);
                                                worker.via_kinds[front] = k;
                                            }
                                            front += 1;
                                        }
                                    }
                                }
                                match self.spatial.choose_with_scratch_local(
                                    &mut worker.spatial_scratch,
                                    &mut work,
                                    &worker.via_kinds,
                                    p,
                                    net,
                                    &local_own,
                                )? {
                                    Some(k) => (k as u32, 0),
                                    None => continue,
                                }
                            }
                            _ => {
                                let rect = self.edge_rect(layer, p, q, net)?;
                                if own.blocks(
                                    layer,
                                    rect,
                                    &[p, q],
                                    &mut work,
                                    self.limits.max_comparisons,
                                )? {
                                    continue;
                                }
                                match self.spatial.probe_with_scratch_local(
                                    &mut worker.spatial_scratch,
                                    &mut work,
                                    layer,
                                    rect,
                                    net,
                                    &local_own,
                                )? {
                                    None => continue,
                                    Some(near) => (WIRE, if near { near_cost } else { 0 }),
                                }
                            }
                        };
                        let nc = base.saturating_add(extra);
                        if previous_cost.is_some_and(|old| old <= nc) {
                            continue;
                        }
                        worker.search.set(
                            next,
                            State {
                                cost: nc,
                                parent: id,
                                kind,
                            },
                        )?;
                        let remaining = match next_distance {
                            Some(value) => value,
                            None => target.distance(
                                self.graph.slot[&nl],
                                q,
                                &self.target_costs,
                                &mut work,
                                self.limits.max_comparisons,
                            )?,
                        };
                        worker
                            .heap
                            .offer(
                                (
                                    nc.saturating_add(remaining.saturating_mul(heuristic_weight)),
                                    Reverse(nc),
                                    next,
                                ),
                                &mut worker.search,
                            )
                            .map_err(|e| budget(&format!("{e}; pin {} net {net}", t.pin)))?;
                    }
                }
                let Some(mut current) = found else {
                    attempt_failed = Some((limited, t.pin, touched_guide));
                    break;
                };
                let mut path = Vec::new();
                loop {
                    let st = worker
                        .search
                        .get(current)
                        .ok_or_else(|| invalid("missing routing trace state"))?;
                    if st.parent == NONE {
                        break;
                    }
                    let prev = st.parent;
                    let a = self.graph.locate(prev);
                    let b = self.graph.locate(current);
                    if st.kind == WIRE && a.0 == b.0 && a.1 == b.1 && prev.abs_diff(current) > 1 {
                        let mut at = current;
                        while at != prev {
                            if path.len() >= self.limits.max_search_expansions {
                                return Err(budget("routing macro trace limit"));
                            }
                            let before = if at < prev { at + 1 } else { at - 1 };
                            path.push((before, at, st.kind));
                            at = before;
                        }
                    } else {
                        path.push((prev, current, st.kind));
                    }
                    current = prev;
                    if path.len() > self.limits.max_search_expansions {
                        return Err(budget("routing trace limit"));
                    }
                }
                type Line = (u32, bool, i64);
                type Span = (i64, i64, u32, u32);
                let mut lines: BTreeMap<Line, Vec<Span>> = BTreeMap::new();
                for &(a, b, kind) in &path {
                    let (la, pa) = self.graph.point(a);
                    let (lb, pb) = self.graph.point(b);
                    let key = (a.min(b), a.max(b));
                    if edges.contains_key(&key) {
                        continue;
                    }
                    if edges.len() >= self.limits.max_segments {
                        return Err(budget("detailed routing net size"));
                    }
                    let new_nodes =
                        usize::from(!tree.contains(&a)) + usize::from(!tree.contains(&b));
                    if edges.len() >= self.limits.max_active_nodes
                        || tree.len().saturating_add(new_nodes) > self.limits.max_active_nodes
                    {
                        return Err(budget("active detailed routing topology"));
                    }
                    edges.insert(key, kind);
                    tree.insert(a);
                    tree.insert(b);
                    if la == lb {
                        let vertical = pa[0] == pb[0];
                        let (cross, lo, hi) = if vertical {
                            (pa[0], pa[1].min(pb[1]), pa[1].max(pb[1]))
                        } else {
                            (pa[1], pa[0].min(pb[0]), pa[0].max(pb[0]))
                        };
                        lines
                            .entry((la, vertical, cross))
                            .or_default()
                            .push((lo, hi, a, b));
                    } else {
                        target.add(
                            self.graph.slot[&la],
                            pa,
                            pa,
                            &mut work,
                            self.limits.max_comparisons,
                        )?;
                        target.add(
                            self.graph.slot[&lb],
                            pb,
                            pb,
                            &mut work,
                            self.limits.max_comparisons,
                        )?;
                        for s in &self.input.vias[kind as usize].shapes {
                            local_own.push((s.layer, shifted(s.rect, pa)?));
                        }
                    }
                }
                for ((layer, vertical, cross), mut spans) in lines {
                    spans.sort_unstable();
                    let mut first = 0;
                    while first < spans.len() {
                        let (lo, mut hi, _, _) = spans[first];
                        let mut end = first + 1;
                        while end < spans.len() && spans[end].0 <= hi {
                            hi = hi.max(spans[end].1);
                            end += 1;
                        }
                        let (pa, pb) = if vertical {
                            ([cross, lo], [cross, hi])
                        } else {
                            ([lo, cross], [hi, cross])
                        };
                        target.add(
                            self.graph.slot[&layer],
                            pa,
                            pb,
                            &mut work,
                            self.limits.max_comparisons,
                        )?;
                        let rect = self.edge_rect(layer, pa, pb, net)?;
                        local_own.push((layer, rect));
                        first = end;
                    }
                }
                target.add(
                    self.graph.slot[&self.graph.point(start).0],
                    self.graph.point(start).1,
                    self.graph.point(start).1,
                    &mut work,
                    self.limits.max_comparisons,
                )?;
                tree.insert(start);
            }

            if let Some((limited, pin, touched_guide)) = attempt_failed {
                if !limited && self.close_expanded && !touched_guide {
                    return Ok((RawOutcome::Failed, work - base_work, exp_delta));
                }
                if limited && self.close_expanded {
                    if terms
                        .get(1)
                        .is_some_and(|t| t.pin == pin && t.class.is_some())
                    {
                        terms.swap(0, 1);
                        swapped = !swapped;
                    }
                    last_outcome = RawOutcome::Limited {
                        swap_first_two: swapped,
                    };
                } else {
                    last_outcome = RawOutcome::Failed;
                }
                continue;
            }

            let mut wires = Vec::new();
            let mut out_vias = Vec::new();
            for ((a, b), kind) in edges {
                let (la, pa) = self.graph.point(a);
                let (lb, pb) = self.graph.point(b);
                if la == lb {
                    wires.push(Wire {
                        net,
                        layer: la,
                        start: pa,
                        end: pb,
                    });
                } else {
                    if kind == WIRE {
                        return Err(invalid("missing path via"));
                    }
                    out_vias.push(Via { net, kind, at: pa });
                }
            }
            let vias_ref: Vec<&Via> = out_vias
                .iter()
                .chain(terms.iter().flat_map(|t| plans[&t.pin].vias.iter()))
                .collect();
            let access_ref: Vec<&Access> = terms.iter().map(|t| &plans[&t.pin].access).collect();
            let pairs: Vec<(u32, u32)> =
                self.input.vias.iter().map(|v| (v.lower, v.upper)).collect();
            let merged_wires = crate::wire_runs::collinear_runs(
                &wires.iter().collect::<Vec<_>>(),
                &vias_ref,
                &pairs,
                &access_ref,
                self.limits.max_comparisons,
            )?;
            return Ok((
                RawOutcome::Routed(RawNetRoute {
                    wires: merged_wires,
                    vias: out_vias,
                    rects: local_own,
                }),
                work - base_work,
                exp_delta,
            ));
        }

        Ok((last_outcome, work - base_work, exp_delta))
    }
}

/// Fill to reserve for a same-net notch between `a` and `b` on `layer` that
/// survived a re-route and that cleanup could not fill
/// (`RouteQor::notch_bridge`): the first of `route_rules::local_fills`
/// (robust box, stair bridge, bars clipped to two widths past the gap) that
/// no fixed geometry blocks and that routed metal of other nets does block,
/// with those nets (sorted) as the victims to re-route. A candidate that is
/// already clear is skipped (cleanup's own clearance test failed on geometry
/// this index does not hold). `None` when no candidate qualifies. A pure
/// function of the geometry and the index, so the choice is order-stable.
fn notch_fill_reservation(
    spatial: &mut Spatial<'_>,
    net: u32,
    layer: u32,
    a: Rect,
    b: Rect,
) -> Result<Option<(Vec<Rect>, BTreeSet<u32>)>> {
    let width = spatial.input.layers[layer as usize].width;
    let candidates = route_rules::local_fills(a, b, width, spatial.input.grid);
    'candidate: for rects in candidates {
        let mut victims = BTreeSet::new();
        for rect in &rects {
            match spatial.probe_soft(layer, *rect, net)? {
                Soft::Blocked => continue 'candidate,
                Soft::Clear { victims: v, .. } => victims.extend(v),
            }
        }
        victims.remove(&net);
        if !victims.is_empty() {
            return Ok(Some((rects, victims)));
        }
    }
    Ok(None)
}

/// Bounding box of a terminal's pin shapes.
fn pin_box(t: &Terminal) -> Rect {
    t.shapes.iter().skip(1).fold(t.shapes[0].rect, |r, s| Rect {
        lx: r.lx.min(s.rect.lx),
        ly: r.ly.min(s.rect.ly),
        ux: r.ux.max(s.rect.ux),
        uy: r.uy.max(s.rect.uy),
    })
}

/// Wire-step cost at a layer multiplier in thousandths (1000 is exact),
/// rounded up: the search bound scales whole distances and rounds down
/// (`routing_target::CostModel`), so a path of several fractional steps never
/// costs less than the bound charges for it.
pub(crate) fn scaled(cost: u64, milli: u64) -> u64 {
    if milli == 1000 {
        cost
    } else {
        cost.saturating_mul(milli).div_ceil(1000)
    }
}

fn trace(what: &str, start: std::time::Instant, extra: std::fmt::Arguments<'_>) {
    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
        let mib = |b: Option<u64>| b.map_or_else(|| "-".into(), |b| format!("{}", b >> 20));
        eprintln!(
            "[troute] {what} {:.3}s rss {} MiB peak {} MiB {extra}",
            start.elapsed().as_secs_f64(),
            mib(crate::memory::rss_bytes()),
            mib(crate::memory::peak_rss_bytes()),
        );
    }
}

/// The queue ledger includes hard successes and counts actual enqueues. Raw
/// victim counts alone overstate growth when a victim is already pending.
fn trace_repair_round(
    router: &Router<'_>,
    round: usize,
    net: u32,
    before: (usize, usize, usize),
    queue_after: usize,
    route: &NetRoute,
    victims: &[u32],
) {
    if std::env::var("RUSTROAD_ROUTE_TRACE").is_ok_and(|v| v == "2") {
        let wire_length = route.wires.iter().try_fold(0u64, |sum, w| {
            sum.checked_add(w.start[0].abs_diff(w.end[0]))
                .and_then(|sum| sum.checked_add(w.start[1].abs_diff(w.end[1])))
        });
        eprintln!(
            "[troute-round] {}",
            serde_json::json!({
                "round": round, "net": net, "queue_before": before.0,
                "queue_after": queue_after, "victims": victims,
                "newly_queued": queue_after.saturating_add(1).saturating_sub(before.0),
                "expansions": router.expansions - before.1,
                "comparisons": router.spatial.work - before.2,
                "wire_length_dbu": wire_length, "vias": route.vias.len(),
            })
        );
    }
}

/// One non-recursive, bounded attempt to reconnect a displaced routed net.
/// First routed length per net and the bounded rejections of longer
/// re-routes (`RouteLimits::repair_detour`). Without a bound it admits all.
struct DetourLedger {
    bound: Option<crate::routing::DetourBound>,
    first: HashMap<u32, u64>,
    rejected: HashMap<u32, usize>,
    total: usize,
}
impl DetourLedger {
    fn new(bound: Option<crate::routing::DetourBound>) -> Self {
        Self {
            bound,
            first: HashMap::new(),
            rejected: HashMap::new(),
            total: 0,
        }
    }
    fn record(&mut self, net: u32, route: &NetRoute) {
        if self.bound.is_some() {
            self.first.entry(net).or_insert_with(|| route_length(route));
        }
    }
    /// Whether `route` may be retained for `net`; a refusal is counted. The
    /// first route of a net is its reference and is always admitted.
    fn admits(&mut self, net: u32, route: &NetRoute) -> bool {
        let Some(bound) = self.bound else {
            return true;
        };
        let length = route_length(route);
        let Some(&first) = self.first.get(&net) else {
            self.first.insert(net, length);
            return true;
        };
        if length <= bound.allowed(first) || self.total >= bound.max_rejections {
            return true;
        }
        let count = self.rejected.entry(net).or_insert(0);
        if *count >= bound.max_rejections_per_net {
            return true;
        }
        *count += 1;
        self.total += 1;
        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
            eprintln!(
                "[troute] detour rejected net {net} length {length} first {first} allowed {}",
                bound.allowed(first)
            );
        }
        false
    }
}

/// Manhattan wire length of a completed route (vias excluded).
fn route_length(route: &NetRoute) -> u64 {
    route
        .wires
        .iter()
        .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
        .sum()
}

/// Post-route via reduction (`RouteQor::via_reduction`, see
/// `routing::ViaReduction`): with every net routed, re-route each candidate
/// net alone against the fixed metal of all others, with via steps priced at
/// `via_milli` thousandths, the configured wrong-way factor and search
/// weight (the lower bound is rebuilt with the same prices, so weight 1 is
/// admissible), and keep the new route only when it has fewer routed vias
/// within the length allowance. A rejected or failed re-route restores the
/// old route's index shapes unchanged (no index compaction runs in between,
/// so every removed shape id is still its own). Candidates: at most
/// `max_terminals` terminals and at least `min_vias` routed vias, by
/// decreasing via count then net id, so the order is a function of the
/// routed state alone. In an ECO route (`prior`), a net whose route still
/// equals its prior geometry is no candidate: the ECO keeps unchanged nets
/// as they were and only the nets it routed are re-assigned.
#[allow(clippy::too_many_arguments)]
fn reduce_vias(
    r: &mut Router<'_>,
    cfg: &crate::routing::ViaReduction,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    guides: &BTreeMap<u32, Vec<u32>>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    demoted: &BTreeMap<u32, u8>,
    prior: Option<&PriorRoutes>,
    t0: std::time::Instant,
) -> Result<()> {
    if r.trial_search_limit.is_some()
        || r.trial_expansion_limit.is_some()
        || r.allowed_victim.is_some()
        || r.protected.is_some()
    {
        return Err(invalid("via reduction inside a trial search"));
    }
    let wrong = if cfg.wrong_way_factor == 0 {
        r.plan.wrong_way_factor
    } else {
        cfg.wrong_way_factor
    };
    let pair_via: Vec<u64> = r
        .pair_via
        .iter()
        .map(|&cost| scaled(cost, u64::from(cfg.via_milli)))
        .collect();
    let costs = target_cost_model(&r.graph, &pair_via, wrong, &r.layer_milli)?;
    let saved_pair_via = std::mem::replace(&mut r.pair_via, pair_via);
    let saved_costs = std::mem::replace(&mut r.target_costs, costs);
    let saved_weight = r.heuristic_weight_override.replace(cfg.weight);
    r.wrong_way_override = Some(wrong);
    let result = reduce_vias_passes(
        r,
        cfg,
        groups,
        plans,
        guides,
        routed,
        retained_edges,
        demoted,
        prior,
        t0,
    );
    r.trial_expansion_limit = None;
    r.wrong_way_override = None;
    r.heuristic_weight_override = saved_weight;
    r.target_costs = saved_costs;
    r.pair_via = saved_pair_via;
    result
}

/// Totals of one via-reduction run, summed over its passes (the `via
/// reduction` trace lines; unit tests read them through
/// `VIA_REDUCTION_TALLY`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ViaReductionTally {
    /// Candidate re-routes tried.
    candidates: usize,
    /// Nets skipped because they still hold their ECO prior geometry.
    prior_unchanged: usize,
    kept: usize,
    limited: usize,
    failed: usize,
    vias_removed: u64,
}

#[cfg(test)]
thread_local! {
    /// The tally of the last via-reduction run on this thread (tests only).
    static VIA_REDUCTION_TALLY: std::cell::Cell<Option<ViaReductionTally>> =
        const { std::cell::Cell::new(None) };
}

#[allow(clippy::too_many_arguments)]
fn reduce_vias_passes(
    r: &mut Router<'_>,
    cfg: &crate::routing::ViaReduction,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    guides: &BTreeMap<u32, Vec<u32>>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    demoted: &BTreeMap<u32, u8>,
    prior: Option<&PriorRoutes>,
    t0: std::time::Instant,
) -> Result<()> {
    let limits = r.limits;
    let none = BTreeMap::new();
    let trace_nets = std::env::var("RUSTROAD_ROUTE_TRACE").is_ok_and(|v| v == "2");
    let mut tally = ViaReductionTally::default();
    for pass in 0..cfg.passes {
        // ECO: comparing a net's route with its prior record is charged to
        // the comparison budget (nothing without a prior).
        let (mut prior_unchanged, mut prior_work) = (0usize, 0usize);
        let mut order: Vec<(Reverse<usize>, u32)> = routed
            .iter()
            .filter_map(|(&net, route)| {
                let terminals = groups.get(&net)?;
                if terminals.len() > cfg.max_terminals {
                    return None;
                }
                if let Some((wires, vias)) = prior.and_then(|p| p.nets.get(&net)) {
                    prior_work = prior_work.saturating_add(route.segments());
                    if route.wires == *wires && route.vias == *vias {
                        prior_unchanged += 1;
                        return None;
                    }
                }
                let (vias, length) = routed_size(route, terminals, plans);
                if let [a, b] = terminals.as_slice() {
                    let slot = |t: &Terminal| r.graph.slot[&r.graph.point(plans[&t.pin].top).0];
                    if vias <= u64::from(r.access_hops[slot(a)][slot(b)]) {
                        return None;
                    }
                }
                let connections = terminals.len().saturating_sub(1).max(1) as u64;
                (vias as usize >= cfg.min_vias
                    && cfg
                        .max_connection_length
                        .is_none_or(|limit| length.div_ceil(connections) <= limit))
                .then_some((Reverse(vias as usize), net))
            })
            .collect();
        order.sort_unstable();
        r.spatial.work = r
            .spatial
            .work
            .checked_add(
                order
                    .len()
                    .saturating_mul(order.len().max(1).ilog2() as usize + 1)
                    .saturating_add(prior_work),
            )
            .filter(|&n| n <= limits.max_comparisons)
            .ok_or_else(|| budget("via reduction order work"))?;
        let (mut kept, mut limited, mut failed) = (0usize, 0usize, 0usize);
        let (mut vias_removed, mut length_added, mut length_removed) = (0u64, 0u64, 0u64);
        // Trace only: [nets, kept, vias removed, expansions] by terminal
        // count (2, 3, 4-5, 6-10, more).
        let mut classes = [[0usize; 4]; 5];
        for &(_, net) in &order {
            if groups[&net].iter().any(|t| plans[&t.pin].prior_backed) {
                continue;
            }
            let class = match groups[&net].len() {
                0..=2 => 0,
                3 => 1,
                4..=5 => 2,
                6..=10 => 3,
                _ => 4,
            };
            let expansions_before = r.expansions;
            let old = remove_route(routed, retained_edges, net)
                .ok_or_else(|| invalid("via reduction candidate without a route"))?;
            r.spatial.work = r
                .spatial
                .work
                .checked_add(old.shapes.len())
                .filter(|&n| n <= limits.max_comparisons)
                .ok_or_else(|| budget("via reduction rip-up work"))?;
            for &id in &old.shapes {
                r.spatial.remove(id);
            }
            r.area_level = if r.plan.area_stacks {
                2 - demoted.get(&net).copied().unwrap_or(0)
            } else {
                0
            };
            let g = &guides[&net];
            let margin = cfg.margin.unwrap_or(r.plan.expand_margin);
            if r.close_expanded {
                r.mark_region_corridor(g, margin);
            } else {
                r.mark_region(g, Some(margin));
            }
            r.trial_expansion_limit = Some(r.expansions.saturating_add(cfg.net_expansions));
            let outcome = r.route_net(net, &groups[&net], plans, false, false, &none, 0);
            r.trial_expansion_limit = None;
            let terminals = &groups[&net];
            let (old_vias, old_len) = routed_size(&old, terminals, plans);
            let mut new_size = None;
            let better = match outcome? {
                Outcome::Routed(new, victims) => {
                    if !victims.is_empty() {
                        return Err(invalid("hard via-reduction search displaced a net"));
                    }
                    let (new_vias, new_len) = routed_size(&new, terminals, plans);
                    new_size = Some((new_vias, new_len));
                    let allowance = old_vias
                        .saturating_sub(new_vias)
                        .saturating_mul(cfg.length_per_via);
                    let pieces_ok = !cfg.keep_pieces
                        || !(new_vias < old_vias && new_len <= old_len.saturating_add(allowance))
                        || straighten::net_pieces(r, &new, terminals, plans)?
                            <= straighten::net_pieces(r, &old, terminals, plans)?;
                    if new_vias < old_vias
                        && new_len <= old_len.saturating_add(allowance)
                        && pieces_ok
                    {
                        vias_removed += old_vias - new_vias;
                        length_added += new_len.saturating_sub(old_len);
                        length_removed += old_len.saturating_sub(new_len);
                        Some(new)
                    } else {
                        discard_route(r, new)?;
                        None
                    }
                }
                Outcome::Limited(_) => {
                    limited += 1;
                    None
                }
                Outcome::Failed(_) => {
                    failed += 1;
                    None
                }
            };
            let spent = r.expansions.saturating_sub(expansions_before);
            if trace_nets {
                eprintln!(
                    "[troute-via] net {net} terminals {} vias {old_vias} length {old_len} new {new_size:?} kept {} exp {spent}",
                    terminals.len(),
                    better.is_some()
                );
            }
            let row = &mut classes[class];
            row[0] += 1;
            row[3] = row[3].saturating_add(spent);
            if better.is_some() {
                row[1] += 1;
                row[2] += old_vias.saturating_sub(new_size.map_or(old_vias, |(v, _)| v)) as usize;
            }
            let route = match better {
                Some(new) => {
                    kept += 1;
                    new
                }
                None => {
                    for &id in &old.shapes {
                        r.spatial.restore(id)?;
                    }
                    old
                }
            };
            retain_route(routed, retained_edges, net, route, limits.max_segments)?;
        }
        trace(
            "via reduction",
            t0,
            format_args!(
                "pass {pass} candidates {} kept {kept} limited {limited} failed {failed} vias -{vias_removed} length +{length_added} -{length_removed} work {} exp {} by terminals [nets kept vias exp] 2:{:?} 3:{:?} 4-5:{:?} 6-10:{:?} more:{:?}{}",
                order.len(),
                r.spatial.work,
                r.expansions,
                classes[0],
                classes[1],
                classes[2],
                classes[3],
                classes[4],
                if prior.is_some() {
                    format!(" prior_unchanged {prior_unchanged}")
                } else {
                    String::new()
                }
            ),
        );
        tally.candidates += order.len();
        tally.prior_unchanged += prior_unchanged;
        tally.kept += kept;
        tally.limited += limited;
        tally.failed += failed;
        tally.vias_removed += vias_removed;
        if kept == 0 {
            break;
        }
    }
    trace(
        "via reduction",
        t0,
        format_args!(
            "total candidates {} kept {} limited {} failed {} vias -{} prior_unchanged {}",
            tally.candidates,
            tally.kept,
            tally.limited,
            tally.failed,
            tally.vias_removed,
            tally.prior_unchanged
        ),
    );
    #[cfg(test)]
    VIA_REDUCTION_TALLY.with(|t| t.set(Some(tally)));
    Ok(())
}

/// Routed vias and wire length of a net's route without its pin escapes:
/// an imported prior route (ECO) holds the escapes as ordinary records,
/// possibly merged into collinear runs, so a route via of the same kind and
/// place as a planned escape via is not counted, nor the length of a planned
/// escape wire that a route wire covers. A searched route can also hold a
/// via stacked on its own escape via (same kind and place, a duplicate
/// record); it is not counted either, while the receipt (`def_metrics.py`)
/// counts every via record (24 such duplicates on the Ibex routes).
fn routed_size(
    route: &NetRoute,
    terminals: &[&Terminal],
    plans: &HashMap<u32, Plan>,
) -> (u64, u64) {
    let covers = |w: &Wire, e: &Wire| {
        let (lx, ux) = (w.start[0].min(w.end[0]), w.start[0].max(w.end[0]));
        let (ly, uy) = (w.start[1].min(w.end[1]), w.start[1].max(w.end[1]));
        w.layer == e.layer
            && (lx == ux || ly == uy)
            && [e.start, e.end]
                .iter()
                .all(|p| (lx..=ux).contains(&p[0]) && (ly..=uy).contains(&p[1]))
    };
    let mut vias = route.vias.len() as u64;
    let mut length = route_length(route);
    for t in terminals {
        let plan = &plans[&t.pin];
        for v in &plan.vias {
            if route.vias.iter().any(|x| x.kind == v.kind && x.at == v.at) {
                vias = vias.saturating_sub(1);
            }
        }
        for e in &plan.wires {
            if route.wires.iter().any(|w| covers(w, e)) {
                length = length
                    .saturating_sub(e.start[0].abs_diff(e.end[0]) + e.start[1].abs_diff(e.end[1]));
            }
        }
    }
    (vias, length)
}

/// Remove a refused route's geometry; nothing else was retained for it.
fn discard_route(router: &mut Router<'_>, route: NetRoute) -> Result<()> {
    router.spatial.work = router
        .spatial
        .work
        .checked_add(route.shapes.len())
        .filter(|&n| n <= router.limits.max_comparisons)
        .ok_or_else(|| budget("detour rejection work"))?;
    for id in route.shapes {
        router.spatial.remove(id);
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "the group shares one expansion ceiling"
)]
fn eager_hard_repair(
    router: &mut Router<'_>,
    net: u32,
    terminals: &[&Terminal],
    plans: &HashMap<u32, Plan>,
    strict: bool,
    rips: &BTreeMap<u32, usize>,
    round: usize,
    group_end: Option<usize>,
) -> Result<Option<NetRoute>> {
    let Some(allowance) = router.limits.eager_repair_expansions else {
        return Ok(None);
    };
    let allowance =
        allowance.min(group_end.map_or(usize::MAX, |end| end.saturating_sub(router.expansions)));
    if allowance == 0 {
        return Ok(None);
    }
    if router.trial_search_limit.is_some()
        || router.trial_expansion_limit.is_some()
        || router.allowed_victim.is_some()
    {
        return Err(invalid("nested eager victim repair"));
    }
    let before = router.expansions;
    // An explicit per-search cap lets a displaced net search past the ordinary
    // hard handoff; the whole-net allowance below still bounds the attempt.
    router.trial_search_limit = Some(
        allowance.min(
            router.limits.eager_repair_search_expansions.unwrap_or(
                router
                    .limits
                    .max_hard_search_expansions
                    .unwrap_or(router.limits.max_search_expansions),
            ),
        ),
    );
    router.trial_expansion_limit = Some(before.saturating_add(allowance));
    let result = router.route_net(net, terminals, plans, false, strict, rips, round);
    // Global budget/memory failures remain errors, but never leave nested state.
    router.trial_search_limit = None;
    router.trial_expansion_limit = None;
    let repaired = match result? {
        Outcome::Routed(route, victims) => {
            if !victims.is_empty() {
                return Err(invalid("hard eager repair displaced another owner"));
            }
            Some(route)
        }
        Outcome::Failed(_) | Outcome::Limited(_) => None,
    };
    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
        eprintln!(
            "[troute] eager victim {net} repaired {} expansions {} cap {allowance}",
            repaired.is_some(),
            router.expansions - before,
        );
    }
    Ok(repaired)
}

// Old shape IDs remain reserved until all owners have legal replacement routes.
const ATOMIC_REPAIR_MAX_OWNERS: usize = 4;
const ATOMIC_REPAIR_MAX_SHAPES: usize = 8192;
const ATOMIC_REPAIR_MAX_TERMINALS: usize = 12;
const ATOMIC_REPAIR_MAX_ATTEMPTS: usize = 256;
const ATOMIC_REPAIR_MAX_EXPANSIONS: usize = 2_000_000;

#[allow(clippy::too_many_arguments)]
fn repair_group(
    r: &mut Router<'_>,
    owners: &mut [u32],
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    guides: &BTreeMap<u32, Vec<u32>>,
    strict: &BTreeSet<u32>,
    demoted: &BTreeMap<u32, u8>,
    rips: &BTreeMap<u32, usize>,
    round: usize,
    wide: usize,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    detour: &mut DetourLedger,
) -> Result<bool> {
    debug_assert!((2..=ATOMIC_REPAIR_MAX_OWNERS).contains(&owners.len()));
    let old_segments: usize = owners.iter().map(|net| routed[net].segments()).sum();
    let old_shapes: usize = owners.iter().map(|net| routed[net].shapes.len()).sum();
    // Reserve the removal and possible restoration work before detaching.
    r.spatial.work = r
        .spatial
        .work
        .checked_add(2 * old_shapes)
        .filter(|&n| n <= r.limits.max_comparisons)
        .ok_or_else(|| budget("atomic repair geometry work"))?;
    for net in owners.iter() {
        for &id in &routed[net].shapes {
            r.spatial.remove(id);
        }
    }
    let previous_area_level = r.area_level;
    let expansion_end = r.expansions.saturating_add(ATOMIC_REPAIR_MAX_EXPANSIONS);
    let mut repaired = Vec::with_capacity(owners.len());
    let mut failure = Ok(false);
    for attempt in 0..2 {
        let mut segments = *retained_edges - old_segments;
        let result = (|| -> Result<()> {
            for &net in owners.iter() {
                r.area_level = if r.plan.area_stacks {
                    2 - demoted.get(&net).copied().unwrap_or(0)
                } else {
                    0
                };
                r.mark_region_corridor(&guides[&net], wide);
                let Some(new) = eager_hard_repair(
                    r,
                    net,
                    &groups[&net],
                    plans,
                    strict.contains(&net),
                    rips,
                    round,
                    Some(expansion_end),
                )?
                else {
                    break;
                };
                segments = segments.saturating_add(new.segments());
                if new.shapes.len().max(new.segments()) > ATOMIC_REPAIR_MAX_SHAPES
                    || segments > r.limits.max_segments
                {
                    discard_route(r, new)?;
                    break;
                }
                repaired.push((net, new));
            }
            Ok(())
        })();
        r.area_level = previous_area_level;
        let placed = repaired.len();
        if result.is_ok()
            && placed == owners.len()
            && repaired
                .iter()
                .all(|(net, route)| detour.admits(*net, route))
        {
            for (net, route) in repaired {
                routed.insert(net, route);
            }
            *retained_edges = segments;
            return Ok(true);
        }
        for (_, route) in repaired.drain(..) {
            discard_route(r, route)?;
        }
        if attempt != 0
            || result.is_err()
            || owners.len() <= 2
            || placed == 0
            || placed == owners.len()
            || r.expansions >= expansion_end
        {
            failure = result.map(|()| false);
            break;
        }
        // A later owner may have lost its only path to an earlier replacement.
        // Give that owner first choice once, retaining the order of the rest.
        owners[..=placed].rotate_right(1);
    }
    for net in owners.iter() {
        for &id in &routed[net].shapes {
            r.spatial.restore(id)?;
        }
    }
    failure
}

fn dense_net_priority(
    cells: impl IntoIterator<Item = u32>,
    loads: &[usize],
    dense: usize,
) -> usize {
    let mut first_dense_cell = None;
    let mut spans_dense_cells = false;
    let mut peak = 0;
    let mut total = 0usize;
    for cell in cells {
        let load = loads[cell as usize];
        total = total.saturating_add(load);
        peak = peak.max(load);
        if load >= dense {
            spans_dense_cells |= *first_dense_cell.get_or_insert(cell) != cell;
        }
    }
    if spans_dense_cells && peak >= dense.saturating_mul(5).div_ceil(4) {
        total
    } else {
        0
    }
}

fn prioritize_dense_nets(
    r: &mut Router<'_>,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    order: &mut [(usize, u32)],
) -> Result<()> {
    let work = r
        .input
        .terminals
        .len()
        .saturating_mul(2)
        .saturating_add(r.cells.len().saturating_mul(3))
        .saturating_add(
            order
                .len()
                .saturating_mul(order.len().max(1).ilog2() as usize + 1),
        );
    r.spatial.work = r
        .spatial
        .work
        .checked_add(work)
        .filter(|&work| work <= r.limits.max_comparisons)
        .ok_or_else(|| budget("dense net order work"))?;
    let cell_of = |terminal: &&Terminal| r.cells.of(r.graph.point(plans[&terminal.pin].top).1);
    let mut loads = vec![0usize; r.cells.len()];
    for terminal in groups.values().flatten() {
        loads[cell_of(terminal) as usize] += 1;
    }
    let mut occupied: Vec<_> = loads.iter().copied().filter(|&n| n != 0).collect();
    if occupied.is_empty() {
        order.sort_unstable();
        return Ok(());
    }
    let index = (occupied.len() * 9).div_ceil(10) - 1;
    let dense = *occupied.select_nth_unstable(index).1;
    let mut promoted = 0;
    order.sort_by_cached_key(|&(guide_cells, net)| {
        let terminals = &groups[&net];
        let priority = if (3..=12).contains(&terminals.len()) {
            dense_net_priority(terminals.iter().map(cell_of), &loads, dense)
        } else {
            0
        };
        promoted += usize::from(priority > 0);
        (std::cmp::Reverse(priority), guide_cells, net)
    });
    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
        eprintln!(
            "[troute] dense net order promoted {promoted} of {} p90 {dense} nonempty gcells {}",
            order.len(),
            occupied.len()
        );
    }
    Ok(())
}

/// Track-router entry point (called by `routing::route_cpu_ref`).
pub(crate) fn route(input: &RouteInput, limits: &RouteLimits) -> Result<Routes> {
    route_with_prior(input, limits, None)
}

fn terminal_groups(input: &RouteInput) -> Result<BTreeMap<u32, Vec<&Terminal>>> {
    let mut groups = BTreeMap::<u32, Vec<&Terminal>>::new();
    for terminal in &input.terminals {
        groups.entry(terminal.net).or_default().push(terminal);
    }
    groups.retain(|_, terminals| terminals.len() >= 2);
    for terminals in groups.values_mut() {
        terminals.sort_by_key(|terminal| (!terminal.driver, terminal.pin));
        if terminals.iter().filter(|terminal| terminal.driver).count() != 1 {
            return Err(invalid("routed net needs one driver"));
        }
    }
    Ok(groups)
}

/// Reusable in-memory cache of stable pin-escape plans across repeated ECO
/// routing trials (e.g. antenna diode closure) on the same base grid.
#[derive(Clone, Default)]
pub struct PriorEscapeCache(
    std::sync::Arc<std::sync::Mutex<Option<prior_escape::CachedStableEscapes>>>,
);

impl std::fmt::Debug for PriorEscapeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PriorEscapeCache").finish_non_exhaustive()
    }
}

/// ECO routing: the geometry of an earlier routing of the same design, by
/// router net id of *this* input (the caller maps names and drops nets whose
/// pins changed). Only wires and vias are kept; cleanup patches are rebuilt.
#[derive(Clone, Debug, Default)]
pub struct PriorRoutes {
    pub nets: BTreeMap<u32, (Vec<Wire>, Vec<Via>)>,
    /// Optional prior pin-access landing points keyed by *this* input's pin ID.
    /// Allows O(1) escape preservation for unchanged nets far from added pins.
    pub access: HashMap<u32, Access>,
    /// Exact added diode pin IDs to delay until unchanged routes are reserved.
    /// Empty selects ordinary pin access.
    pub preserve_escape_pins: BTreeSet<u32>,
    /// Optional cross-trial cache of stable pin escape plans.
    pub escape_cache: Option<PriorEscapeCache>,
}

/// Track routing that first keeps every prior net whose geometry still
/// reaches each planned escape top of its terminals and clears the fixed
/// shapes and the nets kept before it; all other nets route as usual and may
/// rip kept nets up. Cleanup, rule repair and `validate` treat kept geometry
/// like any routed net, so the result is checked exactly like a full route.
pub(crate) fn route_with_prior(
    input: &RouteInput,
    limits: &RouteLimits,
    prior: Option<&PriorRoutes>,
) -> Result<Routes> {
    let t0 = std::time::Instant::now();
    let plan = input
        .tracks
        .as_ref()
        .ok_or_else(|| invalid("track plan absent"))?;
    let graph = Graph::new(input, plan, limits)?;
    let cells = Cells::new(input.die, plan.gcell)?;
    let estimate = memory_estimate_limited(input, graph.len, cells.len(), limits)?;
    trace(
        "estimate",
        t0,
        format_args!(
            "nodes {} gcells {} obstacles {} terminals {} {estimate:?} total {} MiB (cap {} MiB)",
            graph.len,
            cells.len(),
            input.obstacles.len(),
            input.terminals.len(),
            estimate.total() >> 20,
            plan.memory_mib
        ),
    );
    let cap = plan.memory_mib.saturating_mul(1 << 20);
    if estimate.total() > cap {
        return Err(budget(&format!(
            "track router memory estimate {} MiB exceeds memory_mib {} \
             (held {} search {} spatial {} routed {} check {} MiB)",
            estimate.total() >> 20,
            plan.memory_mib,
            estimate.held >> 20,
            estimate.search >> 20,
            estimate.spatial >> 20,
            estimate.routed >> 20,
            estimate.check >> 20
        )));
    }
    let mut groups = terminal_groups(input)?;
    let mut r = Router::prepared(input, limits, graph, cells)?;
    r.guard("setup")?;
    trace("spatial index", t0, format_args!("work {}", r.spatial.work));
    let all: Vec<&Terminal> = groups.values().flatten().copied().collect();
    let (mut plans, pre_routed) = if let Some(prior) =
        prior.filter(|p| !p.preserve_escape_pins.is_empty())
    {
        match prior_escape::reserve(&mut r, &groups, &all, prior, estimate.total()) {
            Ok(res) => res,
            Err(error @ crate::Error::PinAccess { .. }) => {
                eprintln!(
                    "[troute] prior escape preservation fell back to ordinary access: {error}"
                );
                let (work, expansions, retries) = (r.spatial.work, r.expansions, r.access_retries);
                // A failed reservation may retain partial shapes. Rebuild the
                // entire index before spending the remaining work allowance.
                drop(r);
                let graph = Graph::new(input, plan, limits)?;
                let cells = Cells::new(input.die, plan.gcell)?;
                r = Router::prepared(input, limits, graph, cells)?;
                prior_escape::charge(&mut r, work)?;
                r.expansions = expansions;
                r.access_retries = retries.saturating_add(1);
                (r.reserve(&all)?, BTreeMap::new())
            }
            Err(error) => return Err(error),
        }
    } else {
        (r.reserve(&all)?, BTreeMap::new())
    };
    r.guard("pin access")?;
    trace(
        "access",
        t0,
        format_args!(
            "terminals {} work {} exp {}",
            all.len(),
            r.spatial.work,
            r.expansions
        ),
    );
    drop(all);
    if r.plan.qor.as_ref().is_some_and(|q| q.dedupe_vias) {
        let shared = r.share_escape_vias(&groups, &mut plans)?;
        trace(
            "dedupe",
            t0,
            format_args!("escape vias shared {shared} work {}", r.spatial.work),
        );
    }
    // Escapes stay fixed from here on, except for `straighten.escape_jogs`.
    if r.plan.qor.as_ref().is_some_and(|q| q.prim_order) {
        for group in groups.values_mut() {
            prim_terminal_order(
                group,
                |t| r.graph.point(plans[&t.pin].top).1,
                &mut r.spatial.work,
                limits.max_comparisons,
            )?;
        }
    }
    // Global routing over the escape tops (skip already pre-routed prior nets,
    // building their fallback guides directly from their existing geometry).
    let nets: Vec<(u32, Vec<u32>)> = groups
        .iter()
        .filter(|(net, _)| !pre_routed.contains_key(net))
        .map(|(net, g)| {
            let mut cells: Vec<u32> = g
                .iter()
                .map(|t| r.cells.of(r.graph.point(plans[&t.pin].top).1))
                .collect();
            let first = cells[0];
            cells.sort_unstable();
            cells.dedup();
            let pos = cells.iter().position(|c| *c == first).unwrap();
            cells.swap(0, pos);
            (*net, cells)
        })
        .collect();
    let mut guides = if nets.is_empty() {
        BTreeMap::new()
    } else {
        r.global(&nets, &plans)?
    };
    for (&net, route) in &pre_routed {
        let mut cells: Vec<u32> = groups[&net]
            .iter()
            .map(|t| r.cells.of(r.graph.point(plans[&t.pin].top).1))
            .collect();
        for w in &route.wires {
            cells.push(r.cells.of(w.start));
            cells.push(r.cells.of(w.end));
        }
        cells.sort_unstable();
        cells.dedup();
        guides.insert(net, cells);
    }
    r.guard("global routing")?;
    trace(
        "global",
        t0,
        format_args!(
            "nets {} work {} exp {}",
            nets.len(),
            r.spatial.work,
            r.expansions
        ),
    );
    drop(nets);
    if r.plan.qor.as_ref().is_some_and(|q| q.drop_portals) {
        for group in groups.values() {
            r.release_portals(group, &plans);
        }
    }
    // Detailed routing: small-guide nets first, with optional dense-net priority.
    let mut order: Vec<(usize, u32)> = guides.iter().map(|(n, g)| (g.len(), *n)).collect();
    if r.plan.qor.as_ref().is_some_and(|q| q.dense_net_order) {
        prioritize_dense_nets(&mut r, &groups, &plans, &mut order)?;
    } else {
        order.sort_unstable();
    }
    let mut routed: BTreeMap<u32, NetRoute> = BTreeMap::new();
    let mut retained_edges = 0usize;
    let mut queue: VecDeque<u32> = VecDeque::new();
    let none = BTreeMap::new();
    let mut detour = DetourLedger::new(limits.repair_detour);
    for (net, route) in pre_routed {
        detour.record(net, &route);
        retain_route(
            &mut routed,
            &mut retained_edges,
            net,
            route,
            limits.max_segments,
        )?;
    }
    if let Some(prior) = prior {
        let mut kept = routed.len();
        for (&net, terminals) in &groups {
            if routed.contains_key(&net) {
                continue;
            }
            if let Some(route) = r.import_prior(net, terminals, &plans, prior)? {
                detour.record(net, &route);
                retain_route(
                    &mut routed,
                    &mut retained_edges,
                    net,
                    route,
                    limits.max_segments,
                )?;
                kept += 1;
            }
        }
        r.guard("prior routes")?;
        // Materialize real escape plans for any net whose prior route was
        // rejected so detailed routing has committed escape geometry.
        for (&net, terminals) in &groups {
            if !routed.contains_key(&net) {
                r.ensure_net_plans(terminals, &mut plans, retained_edges)?;
            }
        }
        trace(
            "prior",
            t0,
            format_args!(
                "kept {kept} of {} nets ({} offered) work {} rejected {:?}",
                groups.len(),
                prior.nets.len(),
                r.spatial.work,
                r.prior_rejects
            ),
        );
    }
    let first_pass_cap = r
        .limits
        .scouts
        .as_ref()
        .and_then(|scouts| scouts.first_pass_expansions)
        .map(|n| n.min(r.limits.max_search_expansions));
    let max_via_pad = input
        .vias
        .iter()
        .flat_map(|v| &v.shapes)
        .map(|s| {
            s.rect
                .lx
                .abs()
                .max(s.rect.ux.abs())
                .max(s.rect.ly.abs())
                .max(s.rect.uy.abs())
        })
        .max()
        .unwrap_or(0);
    let max_layer_pad = input
        .layers
        .iter()
        .map(|l| l.spacing.saturating_add(l.width))
        .max()
        .unwrap_or(0);
    let pad_extra =
        ((max_layer_pad.saturating_add(max_via_pad) + r.cells.g - 1) / r.cells.g).max(1) as usize;
    let gbox_pad = r.plan.expand_margin.saturating_add(pad_extra);
    let gboxes: Vec<(usize, usize, usize, usize)> = if order.len() >= 16 {
        order
            .iter()
            .map(|&(_, net)| {
                let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
                for &c in &guides[&net] {
                    let (x, y) = r.cells.xy(c);
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
                (
                    x0.saturating_sub(gbox_pad),
                    y0.saturating_sub(gbox_pad),
                    x1.saturating_add(gbox_pad),
                    y1.saturating_add(gbox_pad),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut pending_order: VecDeque<usize> = (0..order.len())
        .filter(|&idx| !routed.contains_key(&order[idx].1))
        .collect();
    let mut processed = 0usize;
    let mut next_trace = 0usize;
    let mut next_guard = 512usize;
    let mut net_batch: Vec<usize> = Vec::with_capacity(64);
    let mut net_deferred: Vec<usize> = Vec::with_capacity(32);
    let mut blocked_gboxes: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(96);
    let worker_search_limit = limits
        .max_search_expansions
        .saturating_add(limits.max_heap)
        .min(r.graph.len);
    let detail_threads = rayon::current_num_threads().max(1);
    let mut detail_workers: Vec<DetailWorker> = if pending_order.len() >= 16 {
        let count = (pending_order.len() / 4).clamp(1, detail_threads);
        (0..count)
            .map(|_| {
                DetailWorker::new(
                    r.graph.len,
                    worker_search_limit,
                    limits.max_heap,
                    r.cells.len(),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    while !pending_order.is_empty() {
        if processed >= next_trace {
            let (_, entries, shapes, _) = r.spatial.footprint();
            trace(
                "detailed progress",
                t0,
                format_args!(
                    "nets {processed}/{} failed {} shapes {shapes} bin_entries {entries} work {} exp {}",
                    order.len(),
                    queue.len(),
                    r.spatial.work,
                    r.expansions
                ),
            );
            next_trace = processed + 1000;
        }
        if !detail_workers.is_empty()
            && pending_order.len() >= 8
            && r.history.is_zero()
            && r.notch_zones.is_empty()
            && r.own_exclusions.is_empty()
        {
            net_batch.clear();
            net_deferred.clear();
            blocked_gboxes.clear();
            while let Some(idx) = pending_order.pop_front() {
                let net = order[idx].1;
                if groups[&net].len() > 64 {
                    net_deferred.push(idx);
                    break;
                }
                let gb = gboxes[idx];
                let conflicts = blocked_gboxes
                    .iter()
                    .any(|b| gb.0 <= b.2 && b.0 <= gb.2 && gb.1 <= b.3 && b.1 <= gb.3);
                blocked_gboxes.push(gb);
                if conflicts {
                    net_deferred.push(idx);
                    if net_deferred.len() >= 32 {
                        break;
                    }
                } else {
                    net_batch.push(idx);
                    if net_batch.len() >= 64 {
                        break;
                    }
                }
            }
            for idx in net_deferred.drain(..).rev() {
                pending_order.push_front(idx);
            }
            let mut speculative = false;
            if net_batch.len() < 4 {
                for &idx in net_batch.iter().rev() {
                    pending_order.push_front(idx);
                }
                net_batch.clear();
                // Batch boundaries decide which already committed routes are
                // visible to a search. Keep the 1–4 worker ordering at any
                // pool size; workers only affect evaluation concurrency.
                const SPECULATIVE_WINDOW: usize = 8;
                while net_batch.len() < SPECULATIVE_WINDOW {
                    let Some(&idx) = pending_order.front() else {
                        break;
                    };
                    let net = order[idx].1;
                    if groups[&net].len() > 64 {
                        break;
                    }
                    let _ = pending_order.pop_front();
                    net_batch.push(idx);
                }
                if net_batch.len() >= 4 {
                    speculative = true;
                }
            }
            if net_batch.len() >= 4 {
                let base_work = r.spatial.work;
                let base_exp = r.expansions;
                let next_item = AtomicUsize::new(0);
                let active_workers = net_batch.len().min(detail_workers.len());
                type DetailEval = Result<(RawOutcome, usize, usize)>;
                let worker_out: Vec<Vec<(usize, DetailEval)>> = detail_workers[..active_workers]
                    .par_iter_mut()
                    .map(|worker| {
                        let mut local = Vec::new();
                        loop {
                            let pos = next_item.fetch_add(1, Ordering::Relaxed);
                            if pos >= net_batch.len() {
                                break;
                            }
                            let idx = net_batch[pos];
                            let net = order[idx].1;
                            let res = r.route_net_hard_readonly(
                                worker,
                                base_work,
                                base_exp,
                                net,
                                &groups[&net],
                                &plans,
                                &guides[&net],
                                first_pass_cap,
                            );
                            local.push((pos, res));
                        }
                        local
                    })
                    .collect();
                let mut results: Vec<Option<Result<(RawOutcome, usize, usize)>>> =
                    (0..net_batch.len()).map(|_| None).collect();
                for chunk in worker_out {
                    for (pos, res) in chunk {
                        results[pos] = Some(res);
                    }
                }
                let mut committed_by_layer: Vec<Vec<Rect>> = if speculative {
                    vec![Vec::new(); r.input.layers.len()]
                } else {
                    Vec::new()
                };
                let mut committed_bbox: Vec<Option<Rect>> = if speculative {
                    vec![None; r.input.layers.len()]
                } else {
                    Vec::new()
                };
                let mut conflicts_requeue: Vec<usize> = Vec::new();
                for (pos, (res, &idx)) in results.into_iter().zip(&net_batch).enumerate() {
                    let net = order[idx].1;
                    let (outcome, work_delta, exp_delta) =
                        res.ok_or_else(|| invalid("missing parallel detail result"))??;
                    r.spatial.work = r
                        .spatial
                        .work
                        .checked_add(work_delta)
                        .filter(|&w| w <= limits.max_comparisons)
                        .ok_or_else(|| budget("routing comparison limit"))?;
                    r.expansions = r
                        .expansions
                        .checked_add(exp_delta)
                        .filter(|&e| e <= limits.max_expansions)
                        .ok_or_else(|| {
                            budget(&format!(
                                "routing expansion limit: total detailed, net {net}"
                            ))
                        })?;
                    match outcome {
                        RawOutcome::Routed(raw) => {
                            if speculative && pos > 0 {
                                let mut collides = false;
                                'check_rects: for &(layer, rect) in &raw.rects {
                                    let li = layer as usize;
                                    let Some(bbox) = committed_bbox[li] else {
                                        continue;
                                    };
                                    let rule = &r.input.layers[li];
                                    let query = expand(rect, rule.spacing)?;
                                    if !crate::routing::overlap(query, bbox) {
                                        continue;
                                    }
                                    for &other in &committed_by_layer[li] {
                                        if crate::routing::overlap(query, other)
                                            && !(r.input.rules
                                                && crate::routing::routing_separated(
                                                    rule, rect, other,
                                                ))
                                        {
                                            collides = true;
                                            break 'check_rects;
                                        }
                                    }
                                }
                                if collides {
                                    conflicts_requeue.push(idx);
                                    continue;
                                }
                            }
                            let mut shapes = Vec::with_capacity(raw.rects.len());
                            for (layer, rect) in raw.rects {
                                if speculative {
                                    let li = layer as usize;
                                    committed_by_layer[li].push(rect);
                                    committed_bbox[li] = Some(match committed_bbox[li] {
                                        Some(b) => Rect {
                                            lx: b.lx.min(rect.lx),
                                            ly: b.ly.min(rect.ly),
                                            ux: b.ux.max(rect.ux),
                                            uy: b.uy.max(rect.uy),
                                        },
                                        None => rect,
                                    });
                                }
                                shapes.push(r.spatial.add_routed(Blockage {
                                    layer,
                                    rect,
                                    net: Some(net),
                                })?);
                            }
                            let route = NetRoute {
                                wires: raw.wires,
                                vias: raw.vias,
                                shapes,
                            };
                            r.release_portals(&groups[&net], &plans);
                            detour.record(net, &route);
                            retain_route(
                                &mut routed,
                                &mut retained_edges,
                                net,
                                route,
                                limits.max_segments,
                            )?;
                        }
                        RawOutcome::Limited { swap_first_two } => {
                            if swap_first_two
                                && let Some(group) = groups.get_mut(&net)
                                && group.len() >= 2
                            {
                                group.swap(0, 1);
                            }
                            queue.push_back(net);
                        }
                        RawOutcome::Failed => {
                            queue.push_back(net);
                        }
                    }
                    processed += 1;
                }
                for idx in conflicts_requeue.into_iter().rev() {
                    pending_order.push_front(idx);
                }
                if r.spatial.should_compact() {
                    r.spatial.compact_dead()?;
                }
                if processed >= next_guard {
                    r.guard("detailed routing")?;
                    next_guard = processed + 512;
                }
                continue;
            } else {
                for &idx in net_batch.iter().rev() {
                    pending_order.push_front(idx);
                }
            }
        }
        let Some(idx) = pending_order.pop_front() else {
            break;
        };
        let net = order[idx].1;
        let g = &guides[&net];
        let mut done = false;
        for expand_by in [None, Some(r.plan.expand_margin)] {
            if r.close_expanded {
                if let Some(m) = expand_by {
                    r.mark_region_corridor(g, m);
                } else {
                    r.mark_region(g, None);
                }
            } else {
                r.mark_region(g, expand_by);
            }
            let prev_limit = r.trial_search_limit;
            if r.close_expanded && first_pass_cap.is_some() {
                r.trial_search_limit = first_pass_cap;
            }
            let first = r.route_net(net, &groups[&net], &plans, false, false, &none, 0);
            r.trial_search_limit = prev_limit;
            match first? {
                Outcome::Routed(route, _) => {
                    r.release_portals(&groups[&net], &plans);
                    detour.record(net, &route);
                    retain_route(
                        &mut routed,
                        &mut retained_edges,
                        net,
                        route,
                        limits.max_segments,
                    )?;
                    done = true;
                    break;
                }
                Outcome::Failed(_) if r.close_expanded && !r.last_search_touched_guide => {
                    break;
                }
                Outcome::Limited(pin) if r.close_expanded => {
                    if let Some(group) = groups.get_mut(&net)
                        && group
                            .get(1)
                            .is_some_and(|t| t.pin == pin && t.class.is_some())
                    {
                        group.swap(0, 1);
                    }
                }
                _ => {}
            }
        }
        if !done {
            queue.push_back(net);
        }
        processed += 1;
    }
    trace(
        "detailed",
        t0,
        format_args!(
            "failed {} work {} exp {}",
            queue.len(),
            r.spatial.work,
            r.expansions
        ),
    );
    let mut rips: BTreeMap<u32, usize> = BTreeMap::new();
    let mut strict: BTreeSet<u32> = BTreeSet::new();
    // Nets whose strict re-route found no path; they get one ordinary retry.
    let mut relaxed: BTreeSet<u32> = BTreeSet::new();
    // Area-rule levels a net lost after the rule walled it in (at most 2).
    let mut demoted: BTreeMap<u32, u8> = BTreeMap::new();
    // Wide-metal pairs (owner, other, layer) -> repairs already tried.
    let mut wide_seen: BTreeMap<(u32, u32, u32), u8> = BTreeMap::new();
    let mut cycle_tried: BTreeSet<u32> = BTreeSet::new();
    // With `RouteQor::strict_wide_cycles`: cycle cuts tried per wide region
    // (owner, layer, rect), at most `MAX_REGION_CUTS` each.
    let mut cycle_regions: BTreeMap<(u32, u32, [i64; 4]), u8> = BTreeMap::new();
    let strict_wide_cycles = r.plan.qor.as_ref().is_some_and(|q| q.strict_wide_cycles);
    let atomic_owner_limit = limits
        .eager_repair_max_victims
        .unwrap_or(1)
        .min(ATOMIC_REPAIR_MAX_OWNERS);
    let atomic_eager_repair = prior.is_none()
        && r.close_expanded
        && limits.eager_repair_expansions.is_some()
        && atomic_owner_limit >= 2
        && r.plan.qor.as_ref().is_some_and(|q| q.atomic_eager_repair);
    let mut atomic_repair_attempts = 0;
    // Remaining violations by exact geometry -> passes seen, and the notch
    // zones placed for them (bounded by `MAX_NOTCH_ZONES`).
    let mut rule_seen: BTreeMap<String, u8> = BTreeMap::new();
    let mut zone_count = 0usize;
    // Same-net notch fills reserved as fixed metal (net, layer, rects).
    let mut notch_reserved: BTreeSet<(u32, u32, Vec<[i64; 4]>)> = BTreeSet::new();
    let notch_bridge = r.plan.qor.as_ref().is_some_and(|q| q.notch_bridge);
    let mut tried_notched_vias = false;
    // Directed rip counts (ripper, victim), at most `MAX_PAIR_RIPS` pairs. Two
    // nets that keep ripping each other rebuild the same pair of routes every
    // time (their rip prices grow together), so once both directions reach
    // `PAIR_YIELD` the net just ripped yields: its soft search treats the
    // partner as blocked. A yield that walls the net in is dropped; each
    // direction is tried once.
    let mut pair_rips: BTreeMap<(u32, u32), u16> = BTreeMap::new();
    let mut yields: BTreeMap<u32, u32> = BTreeMap::new();
    let mut yield_tried: BTreeSet<(u32, u32)> = BTreeSet::new();
    if !queue.is_empty() {
        for group in groups.values_mut() {
            repair_terminal_order(
                group,
                |t| r.graph.point(plans[&t.pin].top).1,
                &mut r.spatial.work,
                limits.max_comparisons,
            )?;
        }
    }
    let mut round = 0usize;
    let via_layers: Vec<(u32, u32)> = input.vias.iter().map(|v| (v.lower, v.upper)).collect();
    for pass in 0..=MAX_RULE_PASS {
        // Repair: negotiated rip-up and reroute.
        while let Some(net) = queue.pop_front() {
            round += 1;
            let round_before = (queue.len() + 1, r.expansions, r.spatial.work);
            if round.is_multiple_of(100) {
                trace(
                    "repair progress",
                    t0,
                    format_args!(
                        "rounds {round} queued {} work {} exp {}",
                        queue.len(),
                        r.spatial.work,
                        r.expansions
                    ),
                );
            }
            if round > r.plan.max_repair_rounds {
                return Err(no_route(&format!(
                    "repair rounds exhausted, {} nets unrouted (net {net} first)",
                    queue.len() + 1
                )));
            }
            if r.close_expanded && r.spatial.should_compact() {
                r.spatial.compact_dead()?;
            }
            let g = &guides[&net];
            let tight = strict.contains(&net);
            r.area_level = if r.plan.area_stacks {
                2 - demoted.get(&net).copied().unwrap_or(0)
            } else {
                0
            };
            if r.close_expanded {
                r.mark_region_corridor(g, r.plan.expand_margin);
            } else {
                r.mark_region(g, Some(r.plan.expand_margin));
            }
            let hard = r
                .route_net(net, &groups[&net], &plans, false, tight, &rips, round)
                .inspect_err(|error| {
                    replay::capture_budget_error(
                        &r,
                        error,
                        replay::BudgetCapturePoint {
                            net,
                            terminals: &groups[&net],
                            plans: &plans,
                            strict: tight,
                            rips: &rips,
                            round,
                            stage: replay::BudgetErrorStage::RepairHard,
                        },
                    )
                })?;
            let mut repair_pin = match hard {
                Outcome::Routed(route, _) if detour.admits(net, &route) => {
                    retain_route(
                        &mut routed,
                        &mut retained_edges,
                        net,
                        route,
                        limits.max_segments,
                    )?;
                    trace_repair_round(
                        &r,
                        round,
                        net,
                        round_before,
                        queue.len(),
                        &routed[&net],
                        &[],
                    );
                    continue;
                }
                Outcome::Routed(route, _) => {
                    discard_route(&mut r, route)?;
                    None
                }
                Outcome::Failed(pin) => Some(pin),
                Outcome::Limited(pin) => {
                    if r.close_expanded
                        && let Some(group) = groups.get_mut(&net)
                    {
                        let group_len = group.len();
                        if let Some(pos) = group
                            .iter()
                            .position(|t| t.pin == pin && (group_len == 2 || t.class.is_some()))
                            && pos > 0
                        {
                            group.swap(0, pos);
                        }
                    }
                    None
                }
            };
            let hard_touched_guide = r.last_search_touched_guide;
            let wide = r
                .plan
                .expand_margin
                .saturating_mul(2)
                .saturating_add(rips.get(&net).copied().unwrap_or(0).min(16));
            if r.close_expanded {
                r.mark_region_corridor(g, wide);
            } else {
                r.mark_region(g, Some(wide));
            }
            if r.close_expanded && (repair_pin.is_none() || hard_touched_guide) {
                let prev_weight = r.heuristic_weight_override;
                let prev_limit = r.trial_search_limit;
                if repair_pin.is_some() {
                    r.heuristic_weight_override = Some(r.plan.repair_heuristic_weight.unwrap_or(2));
                } else {
                    r.trial_search_limit = Some(
                        r.limits
                            .scouts
                            .as_ref()
                            .map_or(25_000, |scouts| scouts.wide_hard_expansions)
                            .min(r.limits.max_search_expansions),
                    );
                }
                let wide_hard = r.route_net(net, &groups[&net], &plans, false, tight, &rips, round);
                r.heuristic_weight_override = prev_weight;
                r.trial_search_limit = prev_limit;
                let wide_hard = wide_hard.inspect_err(|error| {
                    replay::capture_budget_error(
                        &r,
                        error,
                        replay::BudgetCapturePoint {
                            net,
                            terminals: &groups[&net],
                            plans: &plans,
                            strict: tight,
                            rips: &rips,
                            round,
                            stage: replay::BudgetErrorStage::RepairHard,
                        },
                    )
                })?;
                match wide_hard {
                    Outcome::Routed(route, _) if detour.admits(net, &route) => {
                        retain_route(
                            &mut routed,
                            &mut retained_edges,
                            net,
                            route,
                            limits.max_segments,
                        )?;
                        trace_repair_round(
                            &r,
                            round,
                            net,
                            round_before,
                            queue.len(),
                            &routed[&net],
                            &[],
                        );
                        continue;
                    }
                    Outcome::Routed(route, _) => {
                        discard_route(&mut r, route)?;
                        repair_pin = None;
                    }
                    Outcome::Failed(pin) => repair_pin = Some(pin),
                    Outcome::Limited(_) => repair_pin = None,
                }
            }
            replay::capture_if_requested(&r, net, &groups[&net], &plans, tight, &rips, round)?;
            r.protected = yields.get(&net).copied();
            let owner_config = r.plan.single_owner_repair.clone();
            let mut owner_allocation = owner_config.as_ref().map(owner_repair::Allocation::new);
            let single = if let (Some(config), Some(failed_pin)) = (&owner_config, repair_pin) {
                owner_repair::run(
                    &mut r,
                    &owner_repair::Request {
                        config,
                        net,
                        terminals: &groups[&net],
                        plans: &plans,
                        strict: tight,
                        rips: &rips,
                        round,
                        failed_pin,
                    },
                    owner_allocation.as_mut().expect("owner allocation"),
                )
                .inspect_err(|error| {
                    replay::capture_budget_error(
                        &r,
                        error,
                        replay::BudgetCapturePoint {
                            net,
                            terminals: &groups[&net],
                            plans: &plans,
                            strict: tight,
                            rips: &rips,
                            round,
                            stage: replay::BudgetErrorStage::RepairOwner,
                        },
                    )
                })?
            } else {
                None
            };
            let mut outcome = if let Some((route, victims)) = single {
                Outcome::Routed(route, victims)
            } else if let Some(config) = &owner_config {
                owner_repair::soft(
                    &mut r,
                    &owner_repair::Request {
                        config,
                        net,
                        terminals: &groups[&net],
                        plans: &plans,
                        strict: tight,
                        rips: &rips,
                        round,
                        failed_pin: repair_pin.unwrap_or(groups[&net][0].pin),
                    },
                    owner_allocation.as_mut().expect("owner allocation"),
                )
                .inspect_err(|error| {
                    replay::capture_budget_error(
                        &r,
                        error,
                        replay::BudgetCapturePoint {
                            net,
                            terminals: &groups[&net],
                            plans: &plans,
                            strict: tight,
                            rips: &rips,
                            round,
                            stage: replay::BudgetErrorStage::RepairSoft,
                        },
                    )
                })?
            } else {
                r.route_net(net, &groups[&net], &plans, true, tight, &rips, round)
                    .inspect_err(|error| {
                        replay::capture_budget_error(
                            &r,
                            error,
                            replay::BudgetCapturePoint {
                                net,
                                terminals: &groups[&net],
                                plans: &plans,
                                strict: tight,
                                rips: &rips,
                                round,
                                stage: replay::BudgetErrorStage::RepairSoft,
                            },
                        )
                    })?
            };
            // A strict failure is walled in by the strict rules themselves;
            // relaxing the net is cheaper than a full alternate-root search.
            let retry_needed = if r.close_expanded {
                matches!(outcome, Outcome::Limited(_))
                    || (!tight && matches!(outcome, Outcome::Failed(_)))
            } else {
                matches!(outcome, Outcome::Limited(_))
            };
            if retry_needed {
                if r.close_expanded {
                    r.mark_region(g, Some(wide));
                }
                let swapped = if r.close_expanded {
                    if let Outcome::Failed(failed_pin) = outcome
                        && let Some(pos) = groups[&net].iter().position(|t| t.pin == failed_pin)
                        && pos > 0
                    {
                        groups.get_mut(&net).unwrap().swap(0, pos);
                        Ok(true)
                    } else {
                        alternate_repair_root_by_distance(
                            groups.get_mut(&net).unwrap(),
                            |t| r.graph.point(plans[&t.pin].top).1,
                            &mut r.spatial.work,
                            limits.max_comparisons,
                        )
                    }
                } else {
                    alternate_repair_root(
                        groups.get_mut(&net).unwrap(),
                        |t| r.graph.point(plans[&t.pin].top).1,
                        &mut r.spatial.work,
                        limits.max_comparisons,
                    )
                }
                .inspect_err(|error| {
                    replay::capture_budget_error(
                        &r,
                        error,
                        replay::BudgetCapturePoint {
                            net,
                            terminals: &groups[&net],
                            plans: &plans,
                            strict: tight,
                            rips: &rips,
                            round,
                            stage: replay::BudgetErrorStage::RepairAlternateRoot,
                        },
                    )
                })?;
                if swapped || r.close_expanded {
                    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                        eprintln!("[troute] bounded alternate-root retry net {net}");
                    }
                    let prev_weight = r.heuristic_weight_override;
                    if r.close_expanded {
                        r.heuristic_weight_override = Some(1);
                    }
                    let retry_outcome = if let Some(config) = &owner_config {
                        owner_repair::soft(
                            &mut r,
                            &owner_repair::Request {
                                config,
                                net,
                                terminals: &groups[&net],
                                plans: &plans,
                                strict: tight,
                                rips: &rips,
                                round,
                                failed_pin: repair_pin.unwrap_or(groups[&net][0].pin),
                            },
                            owner_allocation.as_mut().expect("owner allocation"),
                        )
                    } else {
                        r.route_net(net, &groups[&net], &plans, true, tight, &rips, round)
                    };
                    r.heuristic_weight_override = prev_weight;
                    outcome = retry_outcome.inspect_err(|error| {
                        replay::capture_budget_error(
                            &r,
                            error,
                            replay::BudgetCapturePoint {
                                net,
                                terminals: &groups[&net],
                                plans: &plans,
                                strict: tight,
                                rips: &rips,
                                round,
                                stage: replay::BudgetErrorStage::RepairAlternateSoft,
                            },
                        )
                    })?;
                }
            }
            let protected = r.protected.take();
            if protected.is_some() && matches!(outcome, Outcome::Failed(_) | Outcome::Limited(_)) {
                // Yielding walled the net in: route it as before.
                if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                    eprintln!("[troute] yield walls in net {net}, dropped");
                }
                yields.remove(&net);
                queue.push_back(net);
                continue;
            }
            match outcome {
                Outcome::Limited(pin) => {
                    let captured = replay::capture_at_phase(
                        &r,
                        net,
                        &groups[&net],
                        &plans,
                        tight,
                        &rips,
                        replay::CaptureMoment::post_failure(round, pin),
                    );
                    replay::finish_limited_capture(&r, captured, net, round)?;
                    return Err(budget(&format!(
                        "per-search detailed limit after bounded root retries, pin {pin} net {net}"
                    )));
                }
                Outcome::Failed(pin) => {
                    if r.own_exclusions.remove(&net).is_some() {
                        // An exclusion walled the net in: route it as before.
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!("[troute] exclusion walls in net {net} pin {pin}, dropped");
                        }
                        queue.push_back(net);
                        continue;
                    }
                    // Strict rules (no near misses, no short stacked pads) can
                    // wall in a pin; the ordinary mode plus cleanup and the
                    // final rule check stays sound, so retry once without them.
                    if tight && relaxed.insert(net) {
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!(
                                "[troute] strict re-route failed, relaxing net {net} pin {pin}"
                            );
                        }
                        strict.remove(&net);
                        queue.push_back(net);
                        continue;
                    }
                    if !tight && r.notch_zones.remove(&net).is_some() {
                        // A notch zone walled the net in: route it as before.
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!("[troute] notch zone walls in net {net} pin {pin}, dropped");
                        }
                        queue.push_back(net);
                        continue;
                    }
                    if r.area_level > 0 {
                        *demoted.entry(net).or_insert(0) += 1;
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!(
                                "[troute] area-aware route failed, level {} for net {net} pin {pin}",
                                r.area_level - 1
                            );
                        }
                        queue.push_back(net);
                        continue;
                    }
                    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                        for t in &groups[&net] {
                            eprintln!(
                                "[troute] unroutable net {net}: pin {} top {:?} shapes {:?}",
                                t.pin,
                                plans.get(&t.pin).map(|plan| r.graph.point(plan.top)),
                                t.shapes
                            );
                        }
                    }
                    return Err(no_route(&format!(
                        "pin {pin} net {net}: no path even with rip-up (fixed geometry blocks)"
                    )));
                }
                Outcome::Routed(route, victims) => {
                    for &v in &victims {
                        if !pair_rips.contains_key(&(net, v)) && pair_rips.len() >= MAX_PAIR_RIPS {
                            continue;
                        }
                        let c = pair_rips.entry((net, v)).or_insert(0);
                        *c = c.saturating_add(1);
                        if *c >= PAIR_YIELD
                            && pair_rips
                                .get(&(v, net))
                                .is_some_and(|&back| back >= PAIR_YIELD)
                            && yield_tried.insert((v, net))
                        {
                            if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                                eprintln!("[troute] rip cycle nets {net} and {v}: {v} yields");
                            }
                            yields.insert(v, net);
                        }
                    }
                    if std::env::var("RUSTROAD_ROUTE_TRACE").is_ok_and(|v| v == "2") {
                        eprintln!(
                            "[troute] round {round} net {net} soft victims {:?} work {} exp {}",
                            victims, r.spatial.work, r.expansions
                        );
                    }
                    detour.record(net, &route);
                    retain_route(
                        &mut routed,
                        &mut retained_edges,
                        net,
                        route,
                        limits.max_segments,
                    )?;
                    if atomic_eager_repair
                        && atomic_repair_attempts < ATOMIC_REPAIR_MAX_ATTEMPTS
                        && (victims.len() >= 3 || rips.get(&net).copied().unwrap_or(0) >= 2)
                        && groups[&net].len() <= ATOMIC_REPAIR_MAX_TERMINALS
                        && routed[&net].shapes.len() <= ATOMIC_REPAIR_MAX_SHAPES
                        && let [first, rest @ ..] = victims.as_slice()
                        && victims.len() <= atomic_owner_limit
                    {
                        let movable = |v| {
                            v != net
                                && protected != Some(v)
                                && rips.get(&v).copied().unwrap_or(0) < r.plan.max_ripups_per_net
                                && groups.get(&v).is_some_and(|terminals| {
                                    terminals.len() <= ATOMIC_REPAIR_MAX_TERMINALS
                                })
                                && routed.get(&v).is_some_and(|route| {
                                    route.shapes.len().max(route.segments())
                                        <= ATOMIC_REPAIR_MAX_SHAPES
                                })
                        };
                        // With a single soft victim, use one earlier displaced
                        // neighbor to avoid repeating the same one-net repair.
                        let mut owners = victims.clone();
                        if rest.is_empty() {
                            owners.extend(
                                pair_rips
                                    .range((net, 0)..=(net, u32::MAX))
                                    .take(16)
                                    .filter(|&(&(_, v), _)| v != *first && movable(v))
                                    .max_by_key(|&(&(_, v), &count)| (count, std::cmp::Reverse(v)))
                                    .map(|(&(_, v), _)| v),
                            );
                        }
                        if owners.len() >= 2 && owners.iter().copied().all(movable) {
                            atomic_repair_attempts += 1;
                            if owners.len() == 2 {
                                // Keep the alternative order used for pairs.
                                owners.reverse();
                            } else {
                                let near: Vec<_> = if let Some(pin) = repair_pin {
                                    vec![r.graph.point(plans[&pin].top).1]
                                } else {
                                    groups[&net]
                                        .iter()
                                        .map(|t| r.graph.point(plans[&t.pin].top).1)
                                        .collect()
                                };
                                // Give the net closest to the failed escape
                                // the first choice of the remaining access.
                                owners.sort_unstable_by_key(|owner| {
                                    let terminals = &groups[owner];
                                    let distance = terminals
                                        .iter()
                                        .map(|t| {
                                            let [x, y] = r.graph.point(plans[&t.pin].top).1;
                                            near.iter()
                                                .map(|p| x.abs_diff(p[0]) + y.abs_diff(p[1]))
                                                .min()
                                                .unwrap()
                                        })
                                        .min()
                                        .unwrap();
                                    (distance, std::cmp::Reverse(terminals.len()), *owner)
                                });
                            }
                            let kept = repair_group(
                                &mut r,
                                &mut owners,
                                &groups,
                                &plans,
                                &guides,
                                &strict,
                                &demoted,
                                &rips,
                                round,
                                wide,
                                &mut routed,
                                &mut retained_edges,
                                &mut detour,
                            )?;
                            if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                                eprintln!(
                                    "[troute] atomic eager repair round {round} net {net} owners {owners:?} kept {kept}"
                                );
                            }
                            if kept {
                                for &victim in &owners {
                                    *rips.entry(victim).or_insert(0) += 1;
                                }
                                r.spatial.work = r
                                    .spatial
                                    .work
                                    .checked_add(owners.len() * queue.len())
                                    .filter(|&n| n <= limits.max_comparisons)
                                    .ok_or_else(|| budget("atomic repair queue work"))?;
                                queue.retain(|pending| !owners.contains(pending));
                                trace_repair_round(
                                    &r,
                                    round,
                                    net,
                                    round_before,
                                    queue.len(),
                                    &routed[&net],
                                    &[],
                                );
                                continue;
                            }
                        }
                    }
                    let eager_enabled = limits.eager_repair_expansions.is_some()
                        && victims.len() <= limits.eager_repair_max_victims.unwrap_or(1);
                    // At most sixteen IDs; no displaced route is kept alive.
                    let mut eager_candidates =
                        Vec::with_capacity(if eager_enabled { victims.len() } else { 0 });
                    for &v in &victims {
                        let c = rips.entry(v).or_insert(0);
                        *c += 1;
                        if *c > r.plan.max_ripups_per_net {
                            return Err(no_route(&format!(
                                "net {v} ripped up more than {} times",
                                r.plan.max_ripups_per_net
                            )));
                        }
                        let had_route =
                            if let Some(old) = remove_route(&mut routed, &mut retained_edges, v) {
                                for id in old.shapes {
                                    r.spatial.remove(id);
                                }
                                r.ensure_net_plans(&groups[&v], &mut plans, retained_edges)?;
                                true
                            } else {
                                false
                            };
                        if eager_enabled && had_route {
                            eager_candidates.push(v);
                        }
                    }
                    // Free all affected old routes first, then try to reconnect
                    // within the resulting space without displacing third parties.
                    r.spatial.work = r
                        .spatial
                        .work
                        .checked_add(victims.len().saturating_mul(eager_candidates.len()))
                        .filter(|&n| n <= limits.max_comparisons)
                        .ok_or_else(|| budget("eager candidate membership work"))?;
                    for &v in &victims {
                        if eager_candidates.contains(&v) {
                            let guide = &guides[&v];
                            if r.close_expanded {
                                r.mark_region_corridor(guide, wide);
                            } else {
                                r.mark_region(guide, Some(wide));
                            }
                            if let Some(repaired) = eager_hard_repair(
                                &mut r,
                                v,
                                &groups[&v],
                                &plans,
                                strict.contains(&v),
                                &rips,
                                round,
                                None,
                            )? {
                                if detour.admits(v, &repaired) {
                                    retain_route(
                                        &mut routed,
                                        &mut retained_edges,
                                        v,
                                        repaired,
                                        limits.max_segments,
                                    )?;
                                    r.spatial.work = r
                                        .spatial
                                        .work
                                        .checked_add(queue.len())
                                        .filter(|&n| n <= limits.max_comparisons)
                                        .ok_or_else(|| budget("eager repair queue work"))?;
                                    queue.retain(|pending| *pending != v);
                                    continue;
                                }
                                discard_route(&mut r, repaired)?;
                            }
                        }
                        if !queue.contains(&v) {
                            queue.push_back(v);
                        }
                    }
                    trace_repair_round(
                        &r,
                        round,
                        net,
                        round_before,
                        queue.len(),
                        &routed[&net],
                        &victims,
                    );
                }
            }
        }
        trace(
            "repair",
            t0,
            format_args!(
                "pass {pass} rounds {round} rips {} detour_rejections {} work {} exp {}",
                rips.values().sum::<usize>(),
                detour.total,
                r.spatial.work,
                r.expansions
            ),
        );
        r.guard("repair")?;
        if pass == 0
            && let Some(reduction) = plan.qor.as_ref().and_then(|q| q.via_reduction.as_ref())
        {
            reduce_vias(
                &mut r,
                reduction,
                &groups,
                &plans,
                &guides,
                &mut routed,
                &mut retained_edges,
                &demoted,
                prior,
                t0,
            )?;
            r.guard("via reduction")?;
        }
        if pass == 0
            && let Some(cfg) = plan.qor.as_ref().and_then(|q| q.straighten.as_ref())
        {
            straighten::straighten(
                &mut r,
                cfg,
                &groups,
                &mut plans,
                straighten::Region {
                    guides: &guides,
                    demoted: &demoted,
                },
                &mut routed,
                &mut retained_edges,
                prior,
                t0,
            )?;
            r.guard("straightening")?;
        }
        if r.plan
            .qor
            .as_ref()
            .is_some_and(|q| q.release_portals || q.drop_portals)
        {
            let nets: Vec<u32> = routed.keys().copied().collect();
            for net in nets {
                r.release_portals(&groups[&net], &plans);
            }
        }
        let oriented = r.orient_vias(&mut routed)?;
        trace("orient", t0, format_args!("vias re-picked {oriented}"));
        let mut deduped = 0usize;
        let mut out = assemble(
            &r,
            &groups,
            &plans,
            &routed,
            input,
            limits,
            &via_layers,
            &mut deduped,
        )?;
        if r.plan.qor.as_ref().is_some_and(|q| q.dedupe_vias) {
            trace(
                "dedupe",
                t0,
                format_args!("pass {pass} coincident vias removed {deduped}"),
            );
        }
        let (work, remaining) = crate::routing::cleanup_report(input, &mut out, limits)?;
        r.guard("rule repair")?;
        trace(
            "cleanup",
            t0,
            format_args!(
                "pass {pass} work {work} remaining {} patches {}",
                remaining.len(),
                out.patches.len()
            ),
        );
        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
            for violation in remaining.iter().take(16) {
                eprintln!("[troute] rule repair {}", violation.describe());
            }
        }
        if let Some(path) = std::env::var_os("RUSTROAD_RULE_DUMP") {
            dump_rule_state(std::path::Path::new(&path), pass, &out, &remaining)?;
        }
        out.stats.comparisons = out
            .stats
            .comparisons
            .checked_add(work)
            .ok_or_else(|| budget("routing comparison limit"))?;
        let mut reoriented = false;
        if notch_bridge
            && !tried_notched_vias
            && !remaining.is_empty()
            && remaining.len() <= route_rules::MAX_VIA_NOTCHES
            && remaining
                .iter()
                .all(|v| matches!(v, route_rules::Violation::Spacing { .. }))
        {
            tried_notched_vias = true;
            // Only this uncommitted assembly changes. On rejection the live
            // search retains its routes, escape plans and original violations.
            let cap = limits
                .max_comparisons
                .checked_sub(out.stats.comparisons)
                .ok_or_else(|| budget("routing comparison limit"))?;
            let mut trial_work = 0;
            let count = route_rules::reorient_notched_vias(
                input,
                &mut out,
                &remaining,
                &mut trial_work,
                cap,
            )?;
            if count > 0 {
                let trial_limits = RouteLimits {
                    max_comparisons: cap - trial_work,
                    ..limits.clone()
                };
                let (cleanup_work, unresolved) =
                    crate::routing::cleanup_report(input, &mut out, &trial_limits)?;
                trial_work = trial_work
                    .checked_add(cleanup_work)
                    .filter(|&n| n <= cap)
                    .ok_or_else(|| budget("routing comparison limit"))?;
                reoriented = unresolved.is_empty();
                r.guard("via notch repair")?;
                trace(
                    "via notch repair",
                    t0,
                    format_args!("reoriented {count} remaining {}", unresolved.len()),
                );
            }
            out.stats.comparisons += trial_work;
            r.spatial.work = r
                .spatial
                .work
                .checked_add(trial_work)
                .filter(|&n| n <= limits.max_comparisons)
                .ok_or_else(|| budget("routing comparison limit"))?;
        }
        if remaining.is_empty() || reoriented {
            if out.stats.comparisons > limits.max_comparisons {
                return Err(budget("routing comparison limit"));
            }
            out.stats.wire_length_dbu = out.wires.iter().try_fold(0u64, |n, w| {
                n.checked_add(distance(w.start, w.end)?)
                    .ok_or_else(|| budget("total wire length"))
            })?;
            match validate(input, &out, limits) {
                Err(crate::Error::Invalid(reason)) if reoriented => {
                    trace("via notch repair rejected", t0, format_args!("{reason}"));
                }
                result => {
                    result?;
                    r.guard("validation")?;
                    let fp = r.spatial.footprint();
                    trace(
                        "validated",
                        t0,
                        format_args!(
                            "records {} wires {} vias {} access {} patches {} bins {} entries {} shapes {} bin {} obstacles {} terminals {} die {:?} layers {}",
                            out.wires.len() + out.vias.len(),
                            out.wires.len(),
                            out.vias.len(),
                            out.access.len(),
                            out.patches.len(),
                            fp.0,
                            fp.1,
                            fp.2,
                            fp.3,
                            input.obstacles.len(),
                            input.terminals.len(),
                            input.die,
                            input.layers.len()
                        ),
                    );
                    return Ok(out);
                }
            }
        }
        if pass == MAX_RULE_PASS {
            let v = &remaining[0];
            return Err(no_route(&format!(
                "ROUTING_RULE unresolved {} ({} total)",
                v.describe(),
                remaining.len()
            )));
        }
        // Re-route the offending nets in strict mode (no near misses). A
        // wide-metal pair that survives a repair is fixed geometry: an escape
        // U-notch or a routed loop of the owner, filled by cleanup, or a pin
        // escape of the neighbour. Second time: a fixed halo of the owner
        // (wide parts grown by wide minus normal spacing) keeps the routed
        // neighbour out, and the neighbour moves. Third time: a halo of the
        // neighbour's facing metal near the wide parts keeps the owner out,
        // and the owner moves. A halo is only placed where it keeps clear of
        // every fixed shape of other nets (pins, escapes, earlier halos), so
        // it can never wall in a pin.
        //
        // A relaxed net (its strict re-route found no path) is re-routed with
        // same-net near misses allowed and, its surroundings unchanged,
        // rebuilds the same notch every pass; a fixed pin escape next to its
        // own routed metal then becomes a patched wide shape no halo can
        // move. Once the same violation geometry repeats, the net is searched
        // strictly within `notch_zone` of it (the rest of the net stays
        // relaxed, so the zone cannot wall in a distant pin).
        let mut bad = BTreeSet::new();
        // Owners whose detail cycle was cut in this pass (strict wide
        // cycles): their other entries in `remaining` are stale.
        let mut cut_owners: BTreeSet<u32> = BTreeSet::new();
        for v in &remaining {
            let seen = rule_seen.entry(v.describe()).or_insert(0);
            *seen = seen.saturating_add(1);
            let n = v.net();
            if *seen >= 2
                && relaxed.contains(&n)
                && zone_count < MAX_NOTCH_ZONES
                && let Some(zone) = notch_zone(input, v)?
            {
                let zones = r.notch_zones.entry(n).or_default();
                if !zones
                    .iter()
                    .any(|z| z.layer == zone.layer && z.rect == zone.rect)
                {
                    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                        eprintln!(
                            "[troute] notch zone net {n} layer {} {:?} for {}",
                            zone.layer,
                            zone.rect,
                            v.describe()
                        );
                    }
                    zones.push(zone);
                    zone_count += 1;
                }
            }
            // A same-net notch that survives a re-route and that cleanup could
            // not fill is walled in by other nets' metal. Reserve the first
            // fill (robust box, then the bridges, smallest first) that only
            // routed metal blocks as fixed metal of this net, and re-route
            // the nets in its way, so the next cleanup can place the patch.
            // Candidates and victims are pure functions of the geometry
            // (order-stable); each reservation is placed once.
            // Only with `RouteQor::notch_bridge`.
            if notch_bridge
                && *seen >= 2
                && zone_count < MAX_NOTCH_ZONES
                && let route_rules::Violation::Spacing { layer, a, b, .. } = *v
                && let Some((rects, victims)) =
                    notch_fill_reservation(&mut r.spatial, n, layer, a, b)?
            {
                let key = rects.iter().map(|q| [q.lx, q.ly, q.ux, q.uy]).collect();
                if notch_reserved.insert((n, layer, key)) {
                    for rect in rects {
                        if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                            eprintln!(
                                "[troute] notch fill reserved net {n} layer {layer} {rect:?} victims {victims:?}"
                            );
                        }
                        r.spatial.add_fixed(Blockage {
                            layer,
                            rect,
                            net: Some(n),
                        })?;
                        zone_count += 1;
                    }
                    bad.extend(victims);
                }
            }
            // A notch that survives a strict re-route lies between two parts of
            // one path: the search never sees it. Keep the net out of its
            // smaller shape, so the next path cannot rebuild it.
            if *seen >= 2
                && !relaxed.contains(&n)
                && zone_count < MAX_NOTCH_ZONES
                && let route_rules::Violation::Spacing { layer, a, b, .. } = *v
            {
                let size = |r: Rect| i128::from(r.ux - r.lx) * i128::from(r.uy - r.ly);
                let rect = if size(a) <= size(b) { a } else { b };
                let exclusions = r.own_exclusions.entry(n).or_default();
                if !exclusions
                    .iter()
                    .any(|z| z.layer == layer && z.rect == rect)
                {
                    if std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some() {
                        eprintln!("[troute] exclusion net {n} layer {layer} {rect:?}");
                    }
                    exclusions.push(LayerRect { layer, rect });
                    zone_count += 1;
                }
            }
            if let route_rules::Violation::Wide {
                owner,
                other,
                layer,
                wide,
                near,
                ..
            } = *v
                && owner != other
                && let Some(rule) = input.layers[layer as usize].wide_spacing
            {
                let tries = wide_seen.entry((owner, other, layer)).or_insert(0);
                *tries = tries.saturating_add(1);
                // Strict wide cycles: a strict search refuses same-net near
                // misses only, so a detail loop through the owner's own fixed
                // escape at full spacing (a ring whose hole cleanup fills into
                // wide metal) is rebuilt by every strict re-route, and a halo
                // cannot move a neighbour's fixed escape. From the second
                // sighting, cut a proven-redundant detail wire of the loop
                // first (bounded per region; other entries of the owner wait
                // for the next pass).
                if strict_wide_cycles
                    && strict_wide_cycle_entry(
                        &mut r,
                        &groups,
                        &plans,
                        &mut routed,
                        &mut retained_edges,
                        StrictWideState {
                            regions: &mut cycle_regions,
                            cut_owners: &mut cut_owners,
                            bad: &mut bad,
                        },
                        *tries,
                        (owner, layer, wide),
                    )?
                {
                    continue;
                }
                let grow = (rule.spacing - input.layers[layer as usize].spacing).max(0);
                let halo = expand(wide, grow)?;
                if *tries == 2
                    && routed.contains_key(&other)
                    && !matches!(r.spatial.probe_soft(layer, halo, owner)?, Soft::Blocked)
                {
                    r.spatial.add_fixed(Blockage {
                        layer,
                        rect: halo,
                        net: Some(owner),
                    })?;
                    bad.insert(other);
                    continue;
                }
                let zone = expand(wide, rule.spacing)?;
                let facing = Rect {
                    lx: near.lx.max(zone.lx),
                    ly: near.ly.max(zone.ly),
                    ux: near.ux.min(zone.ux),
                    uy: near.uy.min(zone.uy),
                };
                if *tries >= 2 && facing.lx < facing.ux && facing.ly < facing.uy {
                    let halo = expand(facing, grow)?;
                    if !matches!(r.spatial.probe_soft(layer, halo, other)?, Soft::Blocked) {
                        r.spatial.add_fixed(Blockage {
                            layer,
                            rect: halo,
                            net: Some(other),
                        })?;
                        bad.insert(owner);
                        continue;
                    }
                }
                if !strict_wide_cycles
                    && *tries >= 3
                    && relaxed.contains(&owner)
                    && cycle_tried.insert(owner)
                    && cut_wide_cycle(
                        &mut r,
                        &groups,
                        &plans,
                        &mut routed,
                        &mut retained_edges,
                        owner,
                        LayerRect { layer, rect: wide },
                    )?
                {
                    // Every span in `remaining` was measured before this cut.
                    // Recheck geometry next pass instead of undoing the repair
                    // through an earlier or later stale entry for this owner.
                    bad.clear();
                    break;
                }
            }
            if cut_owners.contains(&v.net()) {
                continue;
            }
            bad.insert(v.net());
        }
        for net in bad {
            if let Some(old) = remove_route(&mut routed, &mut retained_edges, net) {
                for id in old.shapes {
                    r.spatial.remove(id);
                }
            }
            r.ensure_net_plans(&groups[&net], &mut plans, retained_edges)?;
            if !relaxed.contains(&net) {
                strict.insert(net);
            }
            queue.push_back(net);
        }
    }
    unreachable!("bounded repair passes return")
}

/// The bounded detail-cycle cut (`route_cycle_repair`) of `owner`'s route in
/// `region`: removes one proven-redundant detail wire of a loop (fixed
/// escapes untouched) and keeps the retained record count in step. `false`
/// when the owner has no route or no such wire.
fn cut_wide_cycle(
    r: &mut Router<'_>,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    owner: u32,
    region: LayerRect,
) -> Result<bool> {
    if groups[&owner].iter().any(|t| plans[&t.pin].prior_backed) {
        return Ok(false);
    }
    let Some(detail) = routed.get_mut(&owner) else {
        return Ok(false);
    };
    if !cycle_repair::repair(r, &groups[&owner], plans, detail, region)? {
        return Ok(false);
    }
    *retained_edges = retained_edges
        .checked_sub(1)
        .ok_or_else(|| invalid("wide-cycle retained record count"))?;
    Ok(true)
}

/// Rule-repair bookkeeping of `RouteQor::strict_wide_cycles`.
struct StrictWideState<'s> {
    /// Cuts tried per wide region (owner, layer, rect), all passes.
    regions: &'s mut BTreeMap<(u32, u32, [i64; 4]), u8>,
    /// Owners cut in this pass: their other entries were measured before
    /// the cut and wait for the next pass's check.
    cut_owners: &'s mut BTreeSet<u32>,
    /// Nets to re-route after this pass.
    bad: &'s mut BTreeSet<u32>,
}

/// One wide-pair entry of rule repair with `RouteQor::strict_wide_cycles`:
/// an owner already cut in this pass is skipped; otherwise, from the second
/// sighting of the pair (`tries`) and at most `MAX_REGION_CUTS` times per
/// wide region, a proven-redundant detail wire of the owner's loop in the
/// region is cut and the owner is not re-routed in this pass. A strict
/// search refuses same-net near misses only, so it rebuilds a loop through
/// the owner's own fixed escape at full spacing, and a halo cannot move a
/// neighbour's fixed escape. Returns whether the entry is handled; `false`
/// leaves it to the halos.
#[allow(clippy::too_many_arguments)]
fn strict_wide_cycle_entry(
    r: &mut Router<'_>,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained_edges: &mut usize,
    state: StrictWideState<'_>,
    tries: u8,
    (owner, layer, wide): (u32, u32, Rect),
) -> Result<bool> {
    if state.cut_owners.contains(&owner) {
        return Ok(true);
    }
    if tries >= 2
        && region_cut_allowed(state.regions, (owner, layer, wide))
        && cut_wide_cycle(
            r,
            groups,
            plans,
            routed,
            retained_edges,
            owner,
            LayerRect { layer, rect: wide },
        )?
    {
        state.cut_owners.insert(owner);
        state.bad.remove(&owner);
        return Ok(true);
    }
    Ok(false)
}

/// Strict wide cycles: may rule repair try the bounded detail-cycle cut for
/// this wide region (owner, layer, rectangle) once more? At most
/// `MAX_REGION_CUTS` tries per region; records the try when it allows one.
fn region_cut_allowed(
    regions: &mut BTreeMap<(u32, u32, [i64; 4]), u8>,
    (owner, layer, wide): (u32, u32, Rect),
) -> bool {
    let tries = regions
        .entry((owner, layer, [wide.lx, wide.ly, wide.ux, wide.uy]))
        .or_insert(0);
    if *tries >= MAX_REGION_CUTS {
        return false;
    }
    *tries += 1;
    true
}

/// Detail-cycle cuts per wide region with `RouteQor::strict_wide_cycles` (a
/// later re-route of the owner for another violation can rebuild a cut ring).
const MAX_REGION_CUTS: u8 = 3;

/// Last cleanup pass: a wide-metal pair needs up to three repairs (owner,
/// neighbour behind an owner halo, owner behind a neighbour halo), and a
/// repair can expose a new pair.
const MAX_RULE_PASS: usize = 8;

/// Mutual rips of one net pair before the net just ripped yields (converging
/// Ibex routes peak at 3–5; the fe22b cycle reached the 256 rip limit).
const PAIR_YIELD: u16 = 8;

/// Directed rip pairs tracked for yields (about 40 B each).
const MAX_PAIR_RIPS: usize = 1 << 18;

/// Total rule-repair notch zones (each one rectangle of one net).
const MAX_NOTCH_ZONES: usize = 4096;

/// Where a repeated violation of a relaxed net is searched strictly: its
/// same-net notch (or neck) grown by the layer spacing, or the patched wide
/// part grown by the wide spacing when the wide owner itself is re-routed.
/// Other violations (area, holes, floating metal, a routed neighbour of
/// unpatched wide metal) are not same-net notches.
fn notch_zone(input: &RouteInput, v: &route_rules::Violation) -> Result<Option<LayerRect>> {
    use route_rules::Violation;
    let bound = |a: Rect, b: Rect| Rect {
        lx: a.lx.min(b.lx),
        ly: a.ly.min(b.ly),
        ux: a.ux.max(b.ux),
        uy: a.uy.max(b.uy),
    };
    let zone = match *v {
        Violation::Spacing { layer, a, b, .. } | Violation::Neck { layer, a, b, .. } => {
            let spacing = input.layers[layer as usize].spacing;
            Some((layer, expand(bound(a, b), spacing)?))
        }
        Violation::Wide {
            net,
            owner,
            layer,
            wide,
            ..
        } if net == owner => match input.layers[layer as usize].wide_spacing {
            Some(rule) => Some((layer, expand(wide, rule.spacing)?)),
            None => None,
        },
        _ => None,
    };
    Ok(zone.map(|(layer, rect)| LayerRect { layer, rect }))
}

/// Does a routed edge rectangle reach a notch zone of its net?
fn zoned(zones: &[LayerRect], layer: u32, rect: Rect) -> bool {
    zones
        .iter()
        .any(|z| z.layer == layer && crate::routing::overlap(z.rect, rect))
}

/// Does a via at `p` between `a` and `b` land in a notch zone of its net?
fn zoned_point(zones: &[LayerRect], a: u32, b: u32, p: [i64; 2]) -> bool {
    zones
        .iter()
        .any(|z| (z.layer == a || z.layer == b) && contains(z.rect, p))
}

/// Diagnostic only (`RUSTROAD_RULE_DUMP=<file>`): the cleaned routes of one
/// pass and every violation cleanup left, written to `<file>.pass<N>.json`.
/// Never part of a routing revision; at most 1 GiB is written.
fn dump_rule_state(
    path: &std::path::Path,
    pass: usize,
    out: &Routes,
    remaining: &[crate::route_rules::Violation],
) -> Result<()> {
    use std::io::Write;
    let file = path.with_extension(format!("pass{pass}.json"));
    let violations: Vec<serde_json::Value> = remaining
        .iter()
        .map(|v| serde_json::json!({"net": v.net(), "describe": v.describe()}))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({
        "schema": "rustroad.rule-dump.v1",
        "pass": pass,
        "violations": violations,
        "routes": out,
    }))
    .map_err(|e| invalid(&format!("rule dump encode: {e}")))?;
    if body.len() > 1 << 30 {
        return Err(budget("rule dump byte limit"));
    }
    std::fs::File::create(&file)
        .and_then(|mut f| f.write_all(&body))
        .map_err(|e| invalid(&format!("rule dump write: {e}")))
}

/// Records of the current routing state (escapes plus routed edges), wires
/// merged into maximal collinear runs split at junctions.
/// Is `r` wholly covered by the union of `by` (rectilinear, coordinate
/// compression; `by` is one pin's few rectangles)?
/// True when `r` on `layer` has positive-area overlap with an `avoid` rect.
fn overlaps_any(
    avoid: &[LayerRect],
    layer: u32,
    r: Rect,
    work: &mut usize,
    max_work: usize,
) -> Result<bool> {
    *work = work
        .checked_add(avoid.len())
        .filter(|&n| n <= max_work)
        .ok_or_else(|| budget("pin access protected-footprint work"))?;
    Ok(avoid.iter().any(|a| {
        a.layer == layer
            && r.lx < a.rect.ux
            && a.rect.lx < r.ux
            && r.ly < a.rect.uy
            && a.rect.ly < r.uy
    }))
}

fn covered(r: Rect, by: &[Rect]) -> bool {
    if by.len() > 64 {
        return false;
    }
    let mut xs = vec![r.lx, r.ux];
    let mut ys = vec![r.ly, r.uy];
    for b in by {
        xs.extend([b.lx.clamp(r.lx, r.ux), b.ux.clamp(r.lx, r.ux)]);
        ys.extend([b.ly.clamp(r.ly, r.uy), b.uy.clamp(r.ly, r.uy)]);
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    xs.windows(2).all(|x| {
        ys.windows(2).all(|y| {
            let (cx, cy) = (x[0] + (x[1] - x[0]) / 2, y[0] + (y[1] - y[0]) / 2);
            by.iter().any(|b| {
                b.lx <= x[0]
                    && x[1] <= b.ux
                    && b.ly <= y[0]
                    && y[1] <= b.uy
                    && contains(*b, [cx, cy])
            })
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble(
    r: &Router<'_>,
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    routed: &BTreeMap<u32, NetRoute>,
    input: &RouteInput,
    limits: &RouteLimits,
    via_layers: &[(u32, u32)],
    deduped: &mut usize,
) -> Result<Routes> {
    let dedupe = r.plan.qor.as_ref().is_some_and(|q| q.dedupe_vias);
    let records = plans.values().try_fold(0usize, |n, p| {
        n.checked_add(p.wires.len())
            .and_then(|n| n.checked_add(p.vias.len()))
            .ok_or_else(|| budget("routing record count overflow"))
    })?;
    let records = routed.values().try_fold(records, |n, r| {
        n.checked_add(r.segments())
            .ok_or_else(|| budget("routing record count overflow"))
    })?;
    if records > limits.max_segments {
        return Err(budget("routing intermediate record limit"));
    }
    let mut runs = Vec::new();
    let mut vias: Vec<Via> = Vec::new();
    let mut access: Vec<Access> = Vec::new();
    let mut nets_out = Vec::new();
    let mut wire_refs = Vec::new();
    let mut via_refs = Vec::new();
    let mut access_refs = Vec::new();
    let mut work = 0;
    for (&net, terminals) in groups {
        nets_out.push(net);
        wire_refs.clear();
        via_refs.clear();
        access_refs.clear();
        for t in terminals {
            let p = &plans[&t.pin];
            wire_refs.extend(p.wires.iter());
            via_refs.extend(p.vias.iter());
            access_refs.push(&p.access);
        }
        let route = routed
            .get(&net)
            .ok_or_else(|| no_route(&format!("net {net} left unrouted")))?;
        wire_refs.extend(route.wires.iter());
        via_refs.extend(route.vias.iter());
        via_refs.sort_unstable_by_key(|v| (v.kind, v.at));
        via_refs.dedup();
        if dedupe {
            *deduped = deduped.saturating_add(dedupe_coincident_vias(
                input,
                &mut via_refs,
                &wire_refs,
                &mut work,
                limits.max_comparisons,
            )?);
        }
        let net_runs = crate::wire_runs::net_runs(
            &wire_refs,
            &via_refs,
            via_layers,
            &access_refs,
            &mut work,
            limits.max_comparisons,
            limits
                .max_segments
                .saturating_sub(runs.len())
                .saturating_sub(vias.len())
                .saturating_sub(via_refs.len()),
        )?;
        runs.len()
            .checked_add(vias.len())
            .and_then(|n| n.checked_add(net_runs.len()))
            .and_then(|n| n.checked_add(via_refs.len()))
            .filter(|&n| n <= limits.max_segments)
            .ok_or_else(|| budget("routing output segment limit"))?;
        runs.extend(net_runs);
        vias.extend(via_refs.iter().map(|v| (*v).clone()));
        access.extend(access_refs.iter().map(|a| (*a).clone()));
    }
    let _ = input;
    Ok(Routes {
        wires: runs,
        vias,
        access,
        patches: Vec::new(),
        nets: nets_out,
        stats: RouteStats {
            grid_nodes: r.graph.len,
            expansions: r.expansions,
            comparisons: r.spatial.work,
            wire_length_dbu: 0,
            single_owner_repair: r.single_owner_stats.clone(),
        },
    })
}

/// Axis-parallel centre line of `w` contains `p` (a zero-length record has
/// no axis and contains only its point).
fn on_wire(w: &Wire, p: [i64; 2]) -> bool {
    let (lx, ux) = (w.start[0].min(w.end[0]), w.start[0].max(w.end[0]));
    let (ly, uy) = (w.start[1].min(w.end[1]), w.start[1].max(w.end[1]));
    (lx == ux || ly == uy) && (lx..=ux).contains(&p[0]) && (ly..=uy).contains(&p[1])
}

/// `RouteQor::dedupe_vias`: among the vias of one net in `vias` that share a
/// point and a layer pair (different variants of one cut; identical records
/// were already removed), keep one and drop the others. The kept variant is
/// the first, by kind, whose pads are elongated along the net's wires at
/// that point on each of its two layers where those wires share one axis
/// (as `orient_vias` picks); without such a variant, the lowest kind. Every
/// dropped via is redundant: the kept one joins the same two layers at the
/// same point, and every wire of the net that reached the dropped via ends
/// at that point. Returns the number of vias dropped. Work: one sort and
/// one scan of the wires per coincident group, charged.
fn dedupe_coincident_vias(
    input: &RouteInput,
    vias: &mut Vec<&Via>,
    wires: &[&Wire],
    work: &mut usize,
    cap: usize,
) -> Result<usize> {
    let pair = |v: &Via| {
        let k = &input.vias[v.kind as usize];
        (k.lower, k.upper)
    };
    *work = work
        .checked_add(
            vias.len()
                .saturating_mul(vias.len().max(1).ilog2() as usize + 1),
        )
        .filter(|&n| n <= cap)
        .ok_or_else(|| budget("coincident via work"))?;
    let mut order: Vec<usize> = (0..vias.len()).collect();
    order.sort_unstable_by_key(|&i| (vias[i].net, vias[i].at, pair(vias[i]), vias[i].kind));
    let mut drop = vec![false; vias.len()];
    let mut dropped = 0usize;
    let mut start = 0;
    while start < order.len() {
        let key = |i: usize| (vias[i].net, vias[i].at, pair(vias[i]));
        let first = order[start];
        let mut end = start + 1;
        while end < order.len() && key(order[end]) == key(first) {
            end += 1;
        }
        if end - start > 1 {
            let (net, at, (lower, upper)) = key(first);
            *work = work
                .checked_add(wires.len())
                .filter(|&n| n <= cap)
                .ok_or_else(|| budget("coincident via work"))?;
            // Per layer of the pair: the one axis of the wires through `at`,
            // if they share one.
            let axis = |layer: u32| -> Option<bool> {
                let mut found = None;
                for w in wires
                    .iter()
                    .filter(|w| w.net == net && w.layer == layer && on_wire(w, at))
                {
                    if w.start == w.end {
                        continue;
                    }
                    let vertical = w.start[0] == w.end[0];
                    match found {
                        None => found = Some(vertical),
                        Some(v) if v != vertical => return None,
                        Some(_) => {}
                    }
                }
                found
            };
            let wants: Vec<(u32, bool)> = [lower, upper]
                .into_iter()
                .filter_map(|l| axis(l).map(|d| (l, d)))
                .collect();
            let keep = order[start..end]
                .iter()
                .copied()
                .find(|&i| {
                    wants
                        .iter()
                        .all(|&(l, d)| pad_along_kind(input, vias[i].kind as usize, l, d))
                })
                .unwrap_or(first);
            for &i in &order[start..end] {
                if i != keep {
                    drop[i] = true;
                    dropped += 1;
                }
            }
        }
        start = end;
    }
    if dropped > 0 {
        let mut i = 0;
        vias.retain(|_| {
            let keep = !drop[i];
            i += 1;
            keep
        });
    }
    Ok(dropped)
}

/// Every pad of via `kind` on `layer` is at least as long along the axis
/// (`vertical`) as across it (`Router::pad_along`).
fn pad_along_kind(input: &RouteInput, kind: usize, layer: u32, vertical: bool) -> bool {
    input.vias[kind]
        .shapes
        .iter()
        .filter(|s| s.layer == layer)
        .all(|s| {
            let (w, h) = (s.rect.ux - s.rect.lx, s.rect.uy - s.rect.ly);
            if vertical { h >= w } else { w >= h }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_edge_limit_is_transactional_and_released_on_ripup() {
        let mut routes = BTreeMap::new();
        let mut edges = 0;
        let one = || NetRoute {
            wires: vec![Wire {
                net: 1,
                layer: 0,
                start: [0, 0],
                end: [10, 0],
            }],
            vias: Vec::new(),
            shapes: Vec::new(),
        };
        retain_route(&mut routes, &mut edges, 1, one(), 1).unwrap();
        assert!(retain_route(&mut routes, &mut edges, 2, one(), 1).is_err());
        assert_eq!(edges, 1);
        assert_eq!(routes.len(), 1);
        remove_route(&mut routes, &mut edges, 1).unwrap();
        assert_eq!(edges, 0);
        retain_route(&mut routes, &mut edges, 2, one(), 1).unwrap();
        assert_eq!(routes[&2].segments(), 1);
    }

    #[test]
    fn covered_handles_unions_of_pin_rectangles() {
        let l = [rect(0, 0, 10, 4), rect(0, 4, 4, 10)];
        assert!(covered(rect(1, 1, 9, 3), &l));
        assert!(covered(rect(1, 2, 3, 9), &l), "spans both rectangles");
        assert!(!covered(rect(3, 3, 6, 6), &l), "pokes out of the L");
        assert!(!covered(rect(-1, 1, 2, 2), &l));
        assert!(!covered(rect(0, 0, 1, 1), &[]));
    }
    use crate::routing::{LayerRect, RouteLayer, RouteVia, route_cpu_ref};

    fn rect(lx: i64, ly: i64, ux: i64, uy: i64) -> Rect {
        Rect { lx, ly, ux, uy }
    }
    fn layer(name: &str, vertical: Option<bool>) -> RouteLayer {
        RouteLayer {
            name: name.into(),
            width: 20,
            spacing: 20,
            vertical,
            min_area: None,
            min_step: None,
            wide_spacing: None,
        }
    }
    fn via(name: &str, lower: u32, cut: u32, upper: u32) -> RouteVia {
        let pad = rect(-10, -10, 10, 10);
        RouteVia {
            name: name.into(),
            lower,
            upper,
            shapes: vec![
                LayerRect {
                    layer: lower,
                    rect: pad,
                },
                LayerRect {
                    layer: cut,
                    rect: rect(-5, -5, 5, 5),
                },
                LayerRect {
                    layer: upper,
                    rect: pad,
                },
            ],
        }
    }
    fn plan() -> TrackPlan {
        TrackPlan {
            tracks: vec![Some((40, 20)), Some((40, 20)), Some((40, 20)), None, None],
            routing_layers: None,
            gcell: 200,
            global_iterations: 10,
            capacity_percent: 80,
            guide_margin: 1,
            expand_margin: 4,
            max_ripups_per_net: 8,
            max_repair_rounds: 1000,
            via_cost: 80,
            wrong_way_factor: 4,
            heuristic_weight: 1,
            repair_heuristic_weight: None,
            single_owner_repair: None,
            own_pin_index: None,
            instance_index: None,
            // The runtime guard compares this cap with the whole test
            // process's peak resident set, which earlier tests of a serial
            // run raise; 64 MiB left about 2 MiB of headroom.
            memory_mib: 256,
            max_history_entries: crate::routing::DEFAULT_MAX_HISTORY_ENTRIES,
            area_stacks: false,
            qor: None,
        }
    }
    fn terminal(pin: u32, net: u32, driver: bool, r: Rect) -> Terminal {
        Terminal {
            pin,
            net,
            driver,
            shapes: vec![LayerRect { layer: 0, rect: r }],
            class: None,
        }
    }
    /// M1 (H) / M2 (V) / M3 (H) on a 40-DBU track pitch, pins on M1 tracks.
    fn input(terminals: Vec<Terminal>, obstacles: Vec<Blockage>) -> RouteInput {
        RouteInput {
            die: rect(0, 0, 1000, 1000),
            grid: 5,
            step: 40,
            access_layer: 1,
            layers: vec![
                layer("M1", Some(false)),
                layer("M2", Some(true)),
                layer("M3", Some(false)),
                layer("V1", None),
                layer("V2", None),
            ],
            vias: vec![via("V12", 0, 3, 1), via("V23", 1, 4, 2)],
            obstacles,
            terminals,
            rules: true,
            access_classes: Vec::new(),
            tracks: Some(plan()),
            ties: Vec::new(),
            instances: None,
            held_bytes: 0,
        }
    }
    fn limits() -> RouteLimits {
        RouteLimits::default()
    }

    #[test]
    fn notch_via_repair_keeps_the_cut_and_other_pad() {
        // Two pins, two via cuts and two wires. The first pin faces the second
        // via's lower pad across a 10 DBU gap with a 20 DBU spacing rule.
        let near = rect(480, 305, 570, 335);
        let mut design = input(
            vec![
                terminal(0, 7, true, near),
                terminal(1, 7, false, rect(595, 290, 610, 310)),
            ],
            Vec::new(),
        );
        design.vias[0].shapes[0].rect = rect(-20, -10, 20, 10);
        let mut vertical = design.vias[0].clone();
        vertical.name = "V12_vertical".into();
        vertical.shapes[0].rect = rect(-10, -20, 10, 20);
        let mut changed_cut = vertical.clone();
        changed_cut.name = "V12_changed_cut".into();
        changed_cut.shapes[1].rect = rect(0, -5, 10, 5);
        design.vias.push(changed_cut);
        design.vias.push(vertical);
        let at = [600, 300];
        let violation = route_rules::Violation::Spacing {
            net: 7,
            layer: 0,
            a: near,
            b: rect(580, 290, 620, 310),
        };
        let limits = limits();
        let mut routes = Routes {
            wires: vec![
                Wire {
                    net: 7,
                    layer: 1,
                    start: [530, 320],
                    end: [530, 300],
                },
                Wire {
                    net: 7,
                    layer: 1,
                    start: [530, 300],
                    end: at,
                },
            ],
            vias: vec![
                Via {
                    net: 7,
                    kind: 0,
                    at: [530, 320],
                },
                Via {
                    net: 7,
                    kind: 0,
                    at,
                },
            ],
            access: vec![
                Access {
                    net: 7,
                    pin: 0,
                    layer: 0,
                    at: [530, 320],
                },
                Access {
                    net: 7,
                    pin: 1,
                    layer: 0,
                    at,
                },
            ],
            patches: vec![crate::routing::Patch {
                net: 7,
                layer: 0,
                rect: rect(570, 285, 580, 305),
            }],
            nets: vec![7],
            stats: RouteStats {
                grid_nodes: graph_nodes(&design, &limits).unwrap(),
                wire_length_dbu: 90,
                ..Default::default()
            },
        };
        let issues = [violation];
        let mut work = 0;
        assert!(matches!(
            route_rules::reorient_notched_vias(&design, &mut routes, &issues, &mut work, 1),
            Err(crate::Error::Budget(_))
        ));
        assert_eq!(routes.vias[1].kind, 0);
        assert_eq!(routes.patches.len(), 1);
        assert_eq!(
            route_rules::reorient_notched_vias(&design, &mut routes, &issues, &mut work, 1000)
                .unwrap(),
            1
        );
        assert_eq!(routes.vias[0].kind, 0);
        assert_eq!(
            routes.vias[1],
            Via {
                net: 7,
                kind: 3,
                at
            }
        );
        assert!(routes.patches.is_empty());
        validate(&design, &routes, &limits).unwrap();
    }

    // Hand-constructed cuts: no external PDK or alternate routing algorithm is
    // used as an oracle. At most 1,875 graph nodes and 10,000 expansions/trial.
    fn conflict_fixture(points: &[[i64; 2]]) -> RouteInput {
        let mut design = input(
            points
                .iter()
                .enumerate()
                .map(|(pin, &[x, y])| {
                    terminal(
                        pin as u32,
                        7,
                        pin == 0,
                        rect(x - 10, y - 10, x + 10, y + 10),
                    )
                })
                .collect(),
            Vec::new(),
        );
        design.access_layer = 0;
        let plan = design.tracks.as_mut().unwrap();
        plan.routing_layers = Some([0, 0]);
        plan.wrong_way_factor = 1;
        plan.repair_heuristic_weight = Some(1);
        design
    }

    #[test]
    fn prior_routes_keep_unchanged_nets_and_reroute_moved_ones() {
        // Three two-pin nets. Re-routing with their own result as the prior
        // keeps every net and reproduces the routing; after one pin of net 2
        // moves, only net 2 is routed again (its prior misses the new escape
        // top) and the result is validated like a full route.
        let pins = |moved: bool| {
            input(
                vec![
                    terminal(0, 0, true, rect(90, 90, 110, 110)),
                    terminal(1, 0, false, rect(890, 90, 910, 110)),
                    terminal(2, 1, true, rect(90, 490, 110, 510)),
                    terminal(3, 1, false, rect(890, 490, 910, 510)),
                    terminal(4, 2, true, rect(90, 850, 110, 870)),
                    if moved {
                        terminal(5, 2, false, rect(650, 850, 670, 870))
                    } else {
                        terminal(5, 2, false, rect(890, 850, 910, 870))
                    },
                ],
                Vec::new(),
            )
        };
        let limits = limits();
        let design = pins(false);
        let full = route(&design, &limits).unwrap();
        validate(&design, &full, &limits).unwrap();
        let mut prior = PriorRoutes::default();
        for w in &full.wires {
            prior.nets.entry(w.net).or_default().0.push(w.clone());
        }
        for v in &full.vias {
            prior.nets.entry(v.net).or_default().1.push(v.clone());
        }
        let again = route_with_prior(&design, &limits, Some(&prior)).unwrap();
        validate(&design, &again, &limits).unwrap();
        assert_eq!(again.nets, full.nets);
        let key = |r: &Routes, net: u32| {
            let mut w: Vec<_> = r
                .wires
                .iter()
                .filter(|w| w.net == net)
                .map(|w| (w.layer, w.start, w.end))
                .collect();
            let mut v: Vec<_> = r
                .vias
                .iter()
                .filter(|v| v.net == net)
                .map(|v| (v.kind, v.at))
                .collect();
            w.sort_unstable();
            v.sort_unstable();
            (w, v)
        };
        for net in 0..3 {
            assert_eq!(key(&again, net), key(&full, net), "net {net}");
        }
        let moved = pins(true);
        let eco = route_with_prior(&moved, &limits, Some(&prior)).unwrap();
        validate(&moved, &eco, &limits).unwrap();
        assert_eq!(key(&eco, 0), key(&full, 0));
        assert_eq!(key(&eco, 1), key(&full, 1));
        assert_ne!(key(&eco, 2), key(&full, 2));
        // A prior record of a foreign net is an input error, not a route.
        let mut wrong = prior.clone();
        let stolen = wrong.nets[&1].0[0].clone();
        wrong.nets.get_mut(&0).unwrap().0.push(stolen);
        assert!(route_with_prior(&design, &limits, Some(&wrong)).is_err());
        // Batched: a one-batch prior run replayed through the batch router keeps
        // every net; a plan that splits the design is refused with a prior.
        let mut design = design;
        design.tracks.as_mut().unwrap().memory_mib = 1024;
        let (batched, _) = crate::route_batches::route(&design, &limits, 100).unwrap();
        let mut own = PriorRoutes::default();
        for w in &batched.wires {
            own.nets.entry(w.net).or_default().0.push(w.clone());
        }
        for v in &batched.vias {
            own.nets.entry(v.net).or_default().1.push(v.clone());
        }
        let (replay, _) =
            crate::route_batches::route_with_prior(&design, &limits, 100, Some(&own)).unwrap();
        for net in 0..3 {
            assert_eq!(key(&replay, net), key(&batched, net), "batched net {net}");
        }
        assert!(crate::route_batches::route_with_prior(&design, &limits, 2, Some(&own)).is_err());
    }

    #[test]
    fn staged_prior_escape_finishes_with_the_ordinary_router() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(130, 130, 150, 150)),
                terminal(1, 0, false, rect(570, 130, 590, 150)),
                terminal(2, 1, true, rect(130, 610, 150, 630)),
                terminal(3, 1, false, rect(570, 610, 590, 630)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let previous = route(&design, &limits).unwrap();
        let mut prior = PriorRoutes::default();
        for wire in &previous.wires {
            prior.nets.entry(wire.net).or_default().0.push(wire.clone());
        }
        for via in &previous.vias {
            prior.nets.entry(via.net).or_default().1.push(via.clone());
        }
        design
            .terminals
            .push(terminal(4, 1, false, rect(370, 690, 390, 710)));
        let ordinary = route_with_prior(&design, &limits, Some(&prior)).unwrap();
        prior.preserve_escape_pins.insert(4);
        let staged = route_with_prior(&design, &limits, Some(&prior)).unwrap();
        validate(&design, &staged, &limits).unwrap();
        assert!(staged.access.iter().any(|a| a.pin == 4 && a.net == 1));
        assert!(staged.stats.comparisons > ordinary.stats.comparisons);
        assert_eq!(
            staged
                .wires
                .iter()
                .filter(|w| w.net == 0)
                .collect::<Vec<_>>(),
            previous
                .wires
                .iter()
                .filter(|w| w.net == 0)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn own_exclusion_keeps_the_net_out_of_a_notch_shape_on_its_own_path() {
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(90, 890, 110, 910)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let route = |exclusions: Vec<LayerRect>| {
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            if !exclusions.is_empty() {
                router.own_exclusions.insert(7, exclusions);
            }
            match router
                .route_net(7, &terminals, &plans, false, false, &BTreeMap::new(), 1)
                .unwrap()
            {
                Outcome::Routed(route, _) => route,
                _ => panic!("the fixture is open around the exclusion"),
            }
        };
        let free = route(Vec::new());
        let track = free
            .wires
            .iter()
            .find(|w| w.layer == 1 && w.end[1] - w.start[1] > 400)
            .expect("fixture premise: a long M2 run");
        let middle = (track.start[1] + track.end[1]) / 2;
        let exclusion = LayerRect {
            layer: 1,
            rect: rect(
                track.start[0] - 10,
                middle - 40,
                track.start[0] + 10,
                middle + 40,
            ),
        };
        let moved = route(vec![exclusion.clone()]);
        assert_ne!(moved.wires, free.wires);
        for wire in moved.wires.iter().filter(|w| w.layer == 1) {
            assert!(
                !crate::routing::overlap(wire_rect(wire, 20).unwrap(), exclusion.rect),
                "{wire:?}"
            );
        }
    }

    #[test]
    fn notch_zone_forbids_same_net_near_misses_only_inside_it() {
        // A fixed same-net M2 stub (a pin escape) 3 DBU beside the x = 100 M2
        // track. The cheapest relaxed route between the pins runs straight
        // up that track past the stub, a same-net notch that cleanup must
        // fill. A notch zone around the stub must divert exactly that part
        // of the search; elsewhere the net stays relaxed.
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(90, 890, 110, 910)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let stub = rect(113, 480, 127, 520);
        let route = |zones: Vec<LayerRect>| {
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            router
                .spatial
                .add_fixed(Blockage {
                    layer: 1,
                    rect: stub,
                    net: Some(7),
                })
                .unwrap();
            if !zones.is_empty() {
                router.notch_zones.insert(7, zones);
            }
            match router
                .route_net(7, &terminals, &plans, false, false, &BTreeMap::new(), 1)
                .unwrap()
            {
                Outcome::Routed(route, _) => route,
                _ => panic!("the fixture is open around the stub"),
            }
        };
        let near = |r: &NetRoute| {
            r.wires.iter().any(|w| {
                w.layer == 1
                    && route_rules::relation(wire_rect(w, 20).unwrap(), stub, 20)
                        == route_rules::Relation::Near
            })
        };
        let relaxed = route(Vec::new());
        assert!(near(&relaxed), "fixture premise: {:?}", relaxed.wires);
        let zone = LayerRect {
            layer: 1,
            rect: expand(stub, 20).unwrap(),
        };
        let zoned = route(vec![zone.clone()]);
        assert!(!near(&zoned), "{:?}", zoned.wires);
        // A zone on another layer, or away from the stub, changes nothing.
        for other in [
            LayerRect {
                layer: 2,
                rect: zone.rect,
            },
            LayerRect {
                layer: 1,
                rect: rect(700, 100, 800, 200),
            },
        ] {
            assert_eq!(route(vec![other]).wires, relaxed.wires);
        }
        // Zones come only from same-net notches and patched wide owners.
        let spacing = route_rules::Violation::Spacing {
            net: 7,
            layer: 1,
            a: rect(90, 480, 110, 520),
            b: stub,
        };
        assert_eq!(
            notch_zone(&design, &spacing)
                .unwrap()
                .map(|z| (z.layer, z.rect)),
            Some((1, rect(70, 460, 147, 540)))
        );
        let floating = route_rules::Violation::Floating {
            net: 7,
            layer: 1,
            rect: stub,
        };
        assert!(notch_zone(&design, &floating).unwrap().is_none());
    }
    #[test]
    fn yielding_net_never_rips_its_protected_partner() {
        // fe22b: nets 14972 and 13203 ripped each other 256 times in rule
        // repair pass 1. The net that yields must treat its partner's metal
        // as blocked: it detours where it can and fails where it cannot.
        let design = conflict_fixture(&[[100, 100], [900, 100]]);
        let limits = RouteLimits {
            max_search_expansions: 10_000,
            ..limits()
        };
        let route = |wall: Rect, protected: Option<u32>| {
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.close_expanded = true;
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            router
                .spatial
                .add_routed(Blockage {
                    layer: 0,
                    rect: wall,
                    net: Some(9),
                })
                .unwrap();
            router.protected = protected;
            router
                .route_net(7, &terminals, &plans, true, false, &BTreeMap::new(), 1)
                .unwrap()
        };
        let full = rect(480, 0, 520, 1000);
        match route(full, None) {
            Outcome::Routed(_, victims) => assert_eq!(victims, [9]),
            _ => panic!("a full-height wall of owner 9 is crossed by ripping it"),
        }
        assert!(
            matches!(route(full, Some(9)), Outcome::Failed(_)),
            "a protected partner wall cannot be crossed"
        );
        assert!(
            matches!(route(full, Some(10)), Outcome::Routed(_, ref v) if v == &[9]),
            "protecting another net changes nothing"
        );
        let Outcome::Routed(detour, victims) = route(rect(480, 0, 520, 800), Some(9)) else {
            panic!("the wall leaves a gap above y 800");
        };
        assert!(victims.is_empty());
        assert!(
            !detour.wires.iter().any(|w| {
                w.start[0].min(w.end[0]) < 520
                    && w.start[0].max(w.end[0]) > 480
                    && w.start[1].min(w.end[1]) < 800
            }),
            "independent geometry check: the detour stays clear of the wall"
        );
    }
    #[test]
    fn later_sink_reuses_an_owner_already_selected_by_the_first_sink() {
        let design = conflict_fixture(&[[100, 100], [100, 900], [900, 900]]);
        let limits = RouteLimits {
            max_search_expansions: 10_000,
            ..limits()
        };
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        router.close_expanded = true;
        router.gmark.fill(1);
        router.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        // The first sink must cross owner 9. The second can cross 9 again at
        // y<700 or take the shorter route through a previously untouched 10.
        for (owner, rect) in [
            (9, rect(0, 480, 1000, 520)),
            (9, rect(480, 450, 520, 700)),
            (10, rect(480, 700, 520, 1000)),
        ] {
            router
                .spatial
                .add_routed(Blockage {
                    layer: 0,
                    rect,
                    net: Some(owner),
                })
                .unwrap();
        }
        let Outcome::Routed(route, victims) = router
            .route_net(
                7,
                &terminals,
                &plans,
                true,
                false,
                &BTreeMap::from([(9, 8)]),
                1,
            )
            .unwrap()
        else {
            panic!("the fixture has a route through owner 9");
        };
        assert_eq!(
            victims,
            [9],
            "the committed first sink already requires owner 9's removal"
        );
        assert!(
            !route.wires.iter().any(|w| {
                w.start[0].min(w.end[0]) < 520
                    && w.start[0].max(w.end[0]) > 480
                    && w.start[1].max(w.end[1]) >= 700
            }),
            "independent geometry check: the route must avoid owner 10"
        );
    }

    #[test]
    fn single_owner_trial_prefers_a_short_clear_detour() {
        use crate::routing::{SingleOwnerRepairConfig, SingleOwnerRepairStats};
        let design = conflict_fixture(&[[100, 100], [900, 100]]);
        let limits = RouteLimits {
            max_search_expansions: 10_000,
            ..limits()
        };
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        router.close_expanded = true;
        router.gmark.fill(1);
        router.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        router
            .spatial
            .add_routed(Blockage {
                layer: 0,
                rect: rect(480, 0, 520, 180),
                net: Some(9),
            })
            .unwrap();
        let config = SingleOwnerRepairConfig {
            max_candidates: 1,
            max_frontier_nodes: 4096,
            first_search_expansions: 10_000,
            max_progress_candidates: 0,
            progress_search_expansions: 10_000,
            max_total_expansions: 10_000,
            post_soft_refinement: None,
            heuristic_weight: Some(1),
        };
        router.single_owner_stats = Some(SingleOwnerRepairStats::default());
        let rips = BTreeMap::new();
        let request = owner_repair::Request {
            config: &config,
            net: 7,
            terminals: &terminals,
            plans: &plans,
            strict: false,
            rips: &rips,
            round: 1,
            failed_pin: 1,
        };
        let Outcome::Routed(_, victims) = owner_repair::trial(
            &mut router,
            &request,
            &mut owner_repair::Allocation::new(&config),
            9,
            10_000,
        )
        .unwrap() else {
            panic!("the fixture has an unobstructed detour above y180");
        };
        assert!(
            victims.is_empty(),
            "do not displace owner 9 merely to avoid a 240 DBU detour"
        );
        assert!(
            router.history.is_zero(),
            "a clear detour must not raise congestion history"
        );
    }

    #[test]
    fn soft_repair_preserves_a_clear_prefix_before_a_later_blocked_sink() {
        let mut design = conflict_fixture(&[[100, 100], [900, 100], [100, 4900]]);
        design.die = rect(0, 0, 1000, 5000);
        let limits = RouteLimits {
            max_search_expansions: 10_000,
            ..limits()
        };
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        router.close_expanded = true;
        router.gmark.fill(1);
        router.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        for (owner, rect) in [
            (9, rect(480, 0, 520, 4000)),
            (10, rect(0, 4480, 1000, 4520)),
        ] {
            router
                .spatial
                .add_routed(Blockage {
                    layer: 0,
                    rect,
                    net: Some(owner),
                })
                .unwrap();
        }
        let hard = router
            .route_net(7, &terminals, &plans, false, false, &BTreeMap::new(), 1)
            .unwrap();
        assert!(
            matches!(hard, Outcome::Failed(2)),
            "the first sink is clear; only the last sink requires owner 10"
        );
        let Outcome::Routed(_, victims) = router
            .route_net(7, &terminals, &plans, true, false, &BTreeMap::new(), 1)
            .unwrap()
        else {
            panic!("crossing owner 10 connects all three terminals");
        };
        assert_eq!(
            victims,
            [10],
            "soft repair must not sacrifice the earlier clear sink to shorten its wire"
        );
    }

    #[test]
    fn soft_stages_respect_a_smaller_configured_search_cap() {
        let design = conflict_fixture(&[[100, 100], [900, 900]]);
        let limits = RouteLimits {
            max_search_expansions: 1,
            ..limits()
        };
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        router.close_expanded = true;
        router.gmark.fill(1);
        router.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        let before = router.expansions;
        let result = router
            .route_net(7, &terminals, &plans, true, false, &BTreeMap::new(), 1)
            .unwrap();
        assert!(
            matches!(result, Outcome::Limited(1)),
            "one expansion cannot connect these diagonal terminals"
        );
        assert!(
            router.expansions - before <= 3,
            "all stages must honor the one-expansion cap"
        );
    }

    #[test]
    fn atomic_repair_restores_four_routes_if_one_exceeds_its_detour_bound() {
        let mut design = conflict_fixture(&[[100, 100], [100, 900]]);
        for (net, x) in [(8, 300), (9, 700), (10, 900)] {
            let pin = design.terminals.len() as u32;
            design.terminals.extend([
                terminal(pin, net, true, rect(x - 10, 90, x + 10, 110)),
                terminal(pin + 1, net, false, rect(x - 10, 890, x + 10, 910)),
            ]);
        }
        let mut owners = [7, 8, 9, 10];
        let limits = RouteLimits {
            eager_repair_expansions: Some(5000),
            ..limits()
        };
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let all_cells: Vec<_> = (0..cells.len() as u32).collect();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        router.close_expanded = true;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        let groups: BTreeMap<_, _> = owners
            .into_iter()
            .zip(
                terminals
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pins| pins.to_vec()),
            )
            .collect();
        let guides: BTreeMap<_, _> = owners
            .into_iter()
            .map(|net| (net, all_cells.clone()))
            .collect();
        let mut routed = BTreeMap::new();
        let mut segments = 0;
        let rips = BTreeMap::new();
        for net in owners {
            router.mark_region_corridor(&guides[&net], 1);
            let old = eager_hard_repair(
                &mut router,
                net,
                &groups[&net],
                &plans,
                false,
                &rips,
                1,
                None,
            )
            .unwrap()
            .unwrap();
            retain_route(&mut routed, &mut segments, net, old, limits.max_segments).unwrap();
        }
        let old_shapes = owners.map(|net| routed[&net].shapes.clone());
        let old_segments = segments;
        let mut detour = DetourLedger::new(Some(crate::routing::DetourBound {
            percent: 100,
            slack: 0,
            max_rejections_per_net: 1,
            max_rejections: 1,
        }));
        for &owner in &owners[..3] {
            detour.record(owner, &routed[&owner]);
        }
        detour.first.insert(owners[3], 0);
        for kept in [false, true] {
            let before = router.expansions;
            assert_eq!(
                repair_group(
                    &mut router,
                    &mut owners,
                    &groups,
                    &plans,
                    &guides,
                    &BTreeSet::new(),
                    &BTreeMap::new(),
                    &rips,
                    2,
                    1,
                    &mut routed,
                    &mut segments,
                    &mut detour,
                )
                .unwrap(),
                kept
            );
            assert!(router.expansions > before);
            assert!(router.expansions - before <= 20_000);
            assert_eq!(segments, old_segments);
            for (net, old) in owners.into_iter().zip(&old_shapes) {
                assert_eq!(routed[&net].shapes == *old, !kept);
                assert!(old.iter().all(|&id| router.spatial.is_alive(id) != kept));
                assert!(
                    routed[&net]
                        .shapes
                        .iter()
                        .all(|&id| router.spatial.is_alive(id))
                );
            }
        }
    }

    #[test]
    fn eager_repair_is_bounded_never_displaces_and_restores_trial_state() {
        let design = conflict_fixture(&[[100, 100], [900, 900]]);
        for (allowance, blocked, expected) in
            [(5000, false, true), (5000, true, false), (1, false, false)]
        {
            let limits = RouteLimits {
                eager_repair_expansions: Some(allowance),
                ..limits()
            };
            limits.validate_track().unwrap();
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.close_expanded = true;
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            if blocked {
                router
                    .spatial
                    .add_routed(Blockage {
                        layer: 0,
                        rect: rect(0, 480, 1000, 520),
                        net: Some(9),
                    })
                    .unwrap();
            }
            let live_shapes = |router: &Router<'_>| {
                let value = serde_json::to_value(router.spatial.capture().unwrap()).unwrap();
                value["shapes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(value["alive"].as_array().unwrap())
                    .filter_map(|(shape, alive)| alive.as_bool().unwrap().then_some(shape.clone()))
                    .collect::<Vec<_>>()
            };
            let shapes = live_shapes(&router);
            let history = router.history.capture().unwrap();
            let before = router.expansions;
            let result = eager_hard_repair(
                &mut router,
                7,
                &terminals,
                &plans,
                false,
                &BTreeMap::new(),
                1,
                None,
            )
            .unwrap();
            assert_eq!(result.is_some(), expected);
            assert!(router.expansions - before <= allowance);
            assert!(router.trial_search_limit.is_none() && router.trial_expansion_limit.is_none());
            assert_eq!(router.history.capture().unwrap(), history);
            if let Some(route) = result {
                let groups = BTreeMap::from([(7, terminals)]);
                let routed = BTreeMap::from([(7, route)]);
                let via_layers = design
                    .vias
                    .iter()
                    .map(|v| (v.lower, v.upper))
                    .collect::<Vec<_>>();
                let mut output = assemble(
                    &router,
                    &groups,
                    &plans,
                    &routed,
                    &design,
                    &limits,
                    &via_layers,
                    &mut 0,
                )
                .unwrap();
                output.stats.wire_length_dbu = output
                    .wires
                    .iter()
                    .map(|wire| {
                        wire.start[0].abs_diff(wire.end[0]) + wire.start[1].abs_diff(wire.end[1])
                    })
                    .sum();
                validate(&design, &output, &limits).unwrap();
            } else {
                assert_eq!(
                    live_shapes(&router),
                    shapes,
                    "failed eager attempt must leave no tentative metal"
                );
            }
        }
        assert!(
            serde_json::to_value(limits())
                .unwrap()
                .get("eager_repair_expansions")
                .is_none()
        );
        for allowance in [0, limits().max_search_expansions + 1] {
            assert!(
                RouteLimits {
                    eager_repair_expansions: Some(allowance),
                    ..limits()
                }
                .validate_track()
                .is_err()
            );
        }
        assert!(
            serde_json::to_value(limits())
                .unwrap()
                .get("eager_repair_max_victims")
                .is_none()
        );
        for max_victims in [0, 17] {
            assert!(
                RouteLimits {
                    eager_repair_expansions: Some(5000),
                    eager_repair_max_victims: Some(max_victims),
                    ..limits()
                }
                .validate_track()
                .is_err()
            );
        }
        assert!(
            RouteLimits {
                eager_repair_max_victims: Some(4),
                ..limits()
            }
            .validate_track()
            .is_err()
        );
        RouteLimits {
            eager_repair_expansions: Some(5000),
            eager_repair_max_victims: Some(4),
            ..limits()
        }
        .validate_track()
        .unwrap();
        assert!(
            serde_json::to_value(limits())
                .unwrap()
                .get("eager_repair_search_expansions")
                .is_none()
        );
        for (allowance, search) in [(Some(5000), 0), (Some(5000), 5001), (None, 10)] {
            assert!(
                RouteLimits {
                    eager_repair_expansions: allowance,
                    eager_repair_search_expansions: Some(search),
                    ..limits()
                }
                .validate_track()
                .is_err()
            );
        }
        RouteLimits {
            eager_repair_expansions: Some(5000),
            eager_repair_search_expansions: Some(5000),
            ..limits()
        }
        .validate_track()
        .unwrap();
    }

    #[test]
    fn eager_search_cap_lets_a_displaced_net_pass_the_hard_handoff() {
        // A detour longer than the ordinary hard cap but inside the eager
        // allowance: the default cap fails, the explicit cap reconnects.
        let design = conflict_fixture(&[[100, 100], [900, 900]]);
        let base = RouteLimits {
            max_hard_search_expansions: Some(1),
            eager_repair_expansions: Some(5000),
            ..limits()
        };
        let attempt = |limits: &RouteLimits| {
            limits.validate_track().unwrap();
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, limits, graph, cells).unwrap();
            router.close_expanded = true;
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            let before = router.expansions;
            let result = eager_hard_repair(
                &mut router,
                7,
                &terminals,
                &plans,
                false,
                &BTreeMap::new(),
                1,
                None,
            )
            .unwrap();
            assert!(router.expansions - before <= 5000);
            assert!(router.trial_search_limit.is_none() && router.trial_expansion_limit.is_none());
            result.is_some()
        };
        assert!(!attempt(&base), "ordinary hard cap must still defer");
        assert!(attempt(&RouteLimits {
            eager_repair_search_expansions: Some(5000),
            ..base.clone()
        }));
    }

    #[test]
    fn fast_candidate_accepts_only_non_growing_routes_and_rolls_back_rejections() {
        use crate::routing::SingleOwnerRepairConfig;
        let design = conflict_fixture(&[[100, 100], [900, 900]]);
        let limits = limits();
        let config = SingleOwnerRepairConfig {
            max_candidates: 1,
            max_frontier_nodes: 4096,
            first_search_expansions: 10_000,
            max_progress_candidates: 0,
            progress_search_expansions: 10_000,
            max_total_expansions: 10_000,
            post_soft_refinement: None,
            heuristic_weight: Some(3),
        };
        for barriers in 0..=2 {
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.close_expanded = true;
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            // Each full-width barrier is an independent, unavoidable owner.
            for n in 0..barriers {
                let y = 390 + 200 * n;
                router
                    .spatial
                    .add_routed(Blockage {
                        layer: 0,
                        rect: rect(0, y, 1000, y + 20),
                        net: Some(9 + n as u32),
                    })
                    .unwrap();
            }
            let live_shapes = |router: &Router<'_>| {
                let value = serde_json::to_value(router.spatial.capture().unwrap()).unwrap();
                value["shapes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(value["alive"].as_array().unwrap())
                    .filter_map(|(shape, alive)| alive.as_bool().unwrap().then_some(shape.clone()))
                    .collect::<Vec<_>>()
            };
            router.history.increment(plans[&0].top).unwrap();
            let original_history = router.history.capture().unwrap();
            let original_shapes = live_shapes(&router);
            let rips = BTreeMap::new();
            let before = router.expansions;
            let result = owner_repair::fast_non_growing(
                &mut router,
                &owner_repair::Request {
                    config: &config,
                    net: 7,
                    terminals: &terminals,
                    plans: &plans,
                    strict: false,
                    rips: &rips,
                    round: 1,
                    failed_pin: 1,
                },
            )
            .unwrap();
            if barriers < 2 {
                let Some(Outcome::Routed(_, victims)) = result else {
                    panic!("zero or one unavoidable owner is acceptable");
                };
                assert_eq!(victims.len(), barriers as usize);
            } else {
                assert!(
                    result.is_none(),
                    "a fast route crossing two independent cuts must be rejected"
                );
                assert_eq!(router.history.capture().unwrap(), original_history);
                assert_eq!(live_shapes(&router), original_shapes);
            }
            assert!(router.expansions > before, "even rejected work is charged");
            assert!(router.expansions - before <= config.max_total_expansions);
            assert!(
                router.recorded_history.is_none()
                    && router.trial_search_limit.is_none()
                    && router.trial_expansion_limit.is_none()
                    && router.heuristic_weight_override.is_none()
            );
        }
    }

    #[test]
    fn fast_candidate_restores_limits_on_local_and_global_budget_failure() {
        use crate::routing::SingleOwnerRepairConfig;
        for global in [false, true] {
            let design = conflict_fixture(&[[100, 100], [900, 900]]);
            let limits = limits();
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            router.close_expanded = true;
            router.heuristic_weight_override = Some(2);
            router.gmark.fill(1);
            router.gepoch = 1;
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            let config = SingleOwnerRepairConfig {
                max_candidates: 1,
                max_frontier_nodes: 4096,
                first_search_expansions: 10_000,
                max_progress_candidates: 0,
                progress_search_expansions: 10_000,
                max_total_expansions: 1,
                post_soft_refinement: None,
                heuristic_weight: Some(3),
            };
            let rips = BTreeMap::new();
            if global {
                router.spatial.work = limits.max_comparisons;
            }
            let before = router.expansions;
            let result = owner_repair::fast_non_growing(
                &mut router,
                &owner_repair::Request {
                    config: &config,
                    net: 7,
                    terminals: &terminals,
                    plans: &plans,
                    strict: false,
                    rips: &rips,
                    round: 1,
                    failed_pin: 1,
                },
            );
            if global {
                assert!(matches!(result, Err(crate::Error::Budget(_))));
            } else {
                assert!(matches!(result, Ok(None)));
            }
            assert!(router.expansions - before <= 1);
            assert_eq!(router.heuristic_weight_override, Some(2));
            assert!(
                router.recorded_history.is_none()
                    && router.trial_search_limit.is_none()
                    && router.trial_expansion_limit.is_none()
            );
        }
    }

    #[test]
    fn global_guides_prefer_existing_positive_capacity_detours() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(4990, 90, 5010, 110)),
                terminal(1, 0, false, rect(4990, 890, 5010, 910)),
            ],
            vec![
                Blockage {
                    layer: 1,
                    rect: rect(1000, 490, 9000, 510),
                    net: None,
                },
                Blockage {
                    layer: 2,
                    rect: rect(1000, 490, 9000, 510),
                    net: None,
                },
            ],
        );
        design.die.ux = 10_000;
        design.access_layer = 2;
        let plan = design.tracks.as_mut().unwrap();
        plan.routing_layers = Some([1, 2]);
        plan.global_iterations = 0;
        plan.guide_margin = 0;
        plan.expand_margin = 0;
        plan.memory_mib = 128;
        let routes = route_cpu_ref(&design, &limits()).expect(
            "a positive-capacity path around a wide fixed bar must outrank a zero-capacity shortcut",
        );
        validate(&design, &routes, &limits()).unwrap();
        assert!(routes.wires.iter().any(|wire| {
            wire.start[0].min(wire.end[0]) < 980 || wire.start[0].max(wire.end[0]) > 9020
        }));
    }

    #[test]
    fn global_guides_see_fixed_crossbars_between_cell_boundaries() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(490, 90, 510, 110)),
                terminal(1, 0, false, rect(490, 890, 510, 910)),
            ],
            vec![
                Blockage {
                    layer: 1,
                    rect: rect(200, 490, 800, 510),
                    net: None,
                },
                Blockage {
                    layer: 2,
                    rect: rect(200, 490, 800, 510),
                    net: None,
                },
            ],
        );
        design.access_layer = 2;
        let plan = design.tracks.as_mut().unwrap();
        plan.routing_layers = Some([1, 2]);
        plan.guide_margin = 0;
        plan.expand_margin = 0;
        let routes = route_cpu_ref(&design, &limits()).expect(
            "a bar between y400/y600 boundaries requires the global guide to detour around x200..800",
        );
        validate(&design, &routes, &limits()).unwrap();
        assert!(
            routes
                .wires
                .iter()
                .any(|w| { w.start[0].min(w.end[0]) < 180 || w.start[0].max(w.end[0]) > 820 })
        );
    }

    #[test]
    fn signal_layer_limits_keep_lower_pin_access_and_restrict_detail() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 90, 910, 110)),
            ],
            Vec::new(),
        );
        let unrestricted = route_cpu_ref(&design, &limits()).unwrap();
        assert!(unrestricted.wires.iter().any(|wire| wire.layer == 0));
        design.tracks.as_mut().unwrap().routing_layers = Some([1, 1]);
        let routes = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &routes, &limits()).unwrap();
        assert!(routes.wires.iter().all(|wire| wire.layer == 1));
        assert_eq!(routes.vias.len(), 2, "only the two M1-to-M2 pin escapes");
        assert!(routes.vias.iter().all(|via| via.kind == 0));
        assert!(routes.access.iter().all(|access| access.layer == 0));
        design.tracks.as_mut().unwrap().routing_layers = Some([2, 1]);
        assert!(route_cpu_ref(&design, &limits()).is_err());
        design.tracks.as_mut().unwrap().routing_layers = Some([1, 3]);
        assert!(
            route_cpu_ref(&design, &limits()).is_err(),
            "cut as max layer"
        );
        design.tracks.as_mut().unwrap().routing_layers = Some([2, 2]);
        assert!(
            route_cpu_ref(&design, &limits()).is_err(),
            "access below min layer"
        );
    }

    #[test]
    fn unrelated_repairs_do_not_make_a_crossing_exceed_the_search_budget() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(9890, 9890, 9910, 9910)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 10000, 10000);
        design.tracks.as_mut().unwrap().memory_mib = 256;
        design.tracks.as_mut().unwrap().heuristic_weight = 4;
        design.tracks.as_mut().unwrap().max_ripups_per_net = 24;
        let limits = RouteLimits {
            max_search_expansions: 2000,
            ..limits()
        };
        for (round, current_rips, victim_rips, history_limit) in [
            (0, 0, 0, None),
            (750, 0, 0, None),
            (750, 23, 23, None),
            (0, 0, 0, Some(16)),
        ] {
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let nodes = graph.len;
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let cell_count = cells.len();
            let mut r = Router {
                input: &design,
                plan,
                heuristic_weight_override: None,
                close_expanded: false,
                last_search_touched_guide: false,
                query_indices_override: None,
                allowed_victim: None,
                protected: None,
                trial_search_limit: None,
                trial_expansion_limit: None,
                deferred_history: None,
                recorded_history: None,
                single_owner_stats: None,
                limits: &limits,
                access_hops: graph.hop_distances().unwrap(),
                target_costs: crate::routing_target::CostModel::new(
                    &[false, true, false],
                    &[(0, 1), (1, 2)],
                    plan.via_cost,
                    plan.wrong_way_factor,
                )
                .unwrap(),
                layer_milli: vec![1000; design.layers.len()],
                pair_via: vec![plan.via_cost; graph.pairs.len()],
                bend_cost: 0,
                wrong_way_override: None,
                portals_released: HashSet::with_hasher(BuildFx),
                skip_portals: false,
                keep_hints_after_repair: false,
                no_access_retry: false,
                access_retries: 0,
                graph,
                cells,
                spatial: Spatial::new(&design, &limits).unwrap(),
                pairs: via_pairs(&design),
                slots: HashMap::from([(0, 0), (1, 1), (2, 2)]),
                expansions: 0,
                search: Search::new(nodes, nodes).unwrap(),
                epoch: 0,
                history: match history_limit {
                    // Embed the small fixture in the sparse history backend
                    // to check a real storage limit without a huge layout.
                    Some(cap) => History::new(3_000_000_000, cap).unwrap(),
                    None => History::new(nodes, nodes).unwrap(),
                },
                gmark: vec![1; cell_count],
                gepoch: 1,
                stack_ok: vec![true; design.layers.len()],
                via_pad_ok: vec![vec![true; design.vias.len()]; design.layers.len()],
                min_run: vec![0; design.layers.len()],
                area_level: 0,
                access_entries: 0,
                access_cache_bytes: 0,
                notch_zones: BTreeMap::new(),
                own_exclusions: BTreeMap::new(),
                prior_rejects: std::env::var_os("RUSTROAD_ROUTE_TRACE").map(|_| BTreeMap::new()),
            };
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = r.reserve(&terminals).unwrap();
            // Three previously routed wires form a cut across all routing layers.
            // The original input is clear once their owning net has been ripped up.
            for layer in 0..3 {
                r.spatial
                    .add_routed(Blockage {
                        layer,
                        rect: rect(0, 4980, 10000, 5020),
                        net: Some(9),
                    })
                    .unwrap();
            }
            let outcome = r
                .route_net(
                    0,
                    &terminals,
                    &plans,
                    true,
                    false,
                    &BTreeMap::from([(0, current_rips), (9, victim_rips)]),
                    round,
                )
                .unwrap();
            let Outcome::Routed(route, victims) = outcome else {
                panic!(
                    "crossing must finish within 2000 expansions after repair {round}, \
                     current rip-ups {current_rips}, victim rip-ups {victim_rips}"
                );
            };
            assert_eq!(victims, [9], "the crossing must declare the ripped net");
            if history_limit.is_some() {
                assert!(nodes <= 200_000, "bounded history inspection fixture");
                let mut marked = 0;
                for id in 0..nodes as u32 {
                    if r.history.get(id) != 0 {
                        let p = r.graph.point(id).1;
                        assert!(
                            (4900..=5100).contains(&p[1]),
                            "clear wire location {p:?} was marked congested"
                        );
                        marked += 1;
                    }
                }
                assert!((1..=16).contains(&marked), "localized history: {marked}");
            }
            let groups = BTreeMap::from([(0, terminals)]);
            let routes = BTreeMap::from([(0, route)]);
            let mut out = assemble(
                &r,
                &groups,
                &plans,
                &routes,
                &design,
                &limits,
                &[(0, 1), (1, 2)],
                &mut 0,
            )
            .unwrap();
            out.stats.wire_length_dbu = out
                .wires
                .iter()
                .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
                .sum();
            validate(&design, &out, &limits).unwrap();
        }
    }

    #[test]
    fn long_moves_reach_segments_inside_a_branched_tree_bounding_box() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(249970, 249970, 249990, 249990)),
                terminal(2, 0, false, rect(124970, 124970, 124990, 124990)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 250000, 250000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 100000;
        plan.capacity_percent = 100;
        plan.memory_mib = 256;
        let bounded = RouteLimits {
            max_axis: 32768,
            max_grid_nodes: 200_000_000,
            max_expansions: 200,
            ..limits()
        };
        let result = route_cpu_ref(&design, &bounded).unwrap();
        validate(&design, &result, &bounded).unwrap();
        assert_eq!(result.access.len(), 3);
        assert_eq!(result.nets, [0]);
    }

    #[test]
    fn open_global_plateau_reaches_the_target_within_the_linear_work_budget() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(9970, 9970, 9990, 9990)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 10000, 10000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 40;
        plan.capacity_percent = 100;
        plan.memory_mib = 256;
        let bounded = RouteLimits {
            max_expansions: 10_000,
            ..limits()
        };
        let result = route_cpu_ref(&design, &bounded).unwrap();
        validate(&design, &result, &bounded).unwrap();
        assert!(result.stats.expansions <= 10_000);
        assert_eq!(result.nets, [0]);
        assert_eq!(result.access.len(), 2);
    }

    #[test]
    fn long_track_moves_keep_checked_unit_geometry_under_a_tight_search_budget() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(9970, 9970, 9990, 9990)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 10000, 10000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 40;
        plan.capacity_percent = 100;
        plan.memory_mib = 256;
        let bounded = RouteLimits {
            max_expansions: 800,
            ..limits()
        };
        let result = route_cpu_ref(&design, &bounded).unwrap();
        validate(&design, &result, &bounded).unwrap();
        assert!(result.stats.expansions < 800);
        assert_eq!(result.access.len(), 2);
        let graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &bounded).unwrap();
        let node = graph.find(0, [500, 500]).unwrap();
        let mut neighbours = Vec::new();
        graph.neighbors(node, &mut neighbours);
        let long: Vec<_> = neighbours
            .iter()
            .filter(|(next, kind)| *kind == Move::Along && node.abs_diff(*next) > 1)
            .collect();
        assert!(!long.is_empty() && long.len() <= 6);
        for &&(next, _) in &long {
            let a = graph.locate(node);
            let b = graph.locate(next);
            assert_eq!((a.0, a.1), (b.0, b.1));
            assert!(node.abs_diff(next) <= 256);
        }
    }

    #[test]
    fn target_projection_crosses_large_open_tracks_with_bounded_expansions() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(999970, 999970, 999990, 999990)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 1_000_000, 1_000_000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 50_000;
        plan.memory_mib = 256;
        let capped = RouteLimits {
            max_axis: 30_000,
            max_grid_nodes: 2_000_000_000,
            max_search_expansions: 100_000,
            max_heap: 20_000,
            max_active_nodes: 100_000,
            max_expansions: 80,
            ..limits()
        };
        let out = route_cpu_ref(&design, &capped).unwrap();
        validate(&design, &out, &capped).unwrap();
        assert!(out.stats.expansions <= 80);
        assert!(out.stats.grid_nodes > 1_000_000_000);
    }

    #[test]
    fn weighted_search_is_deterministic_checked_and_still_budgeted() {
        let mut obstacles = Vec::new();
        for layer in [0, 1, 2] {
            for rect in [rect(4980, 0, 5020, 4930), rect(4980, 5070, 5020, 10000)] {
                obstacles.push(Blockage {
                    layer,
                    rect,
                    net: None,
                });
            }
        }
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(9970, 9970, 9990, 9990)),
            ],
            obstacles,
        );
        design.die = rect(0, 0, 10000, 10000);
        design.tracks.as_mut().unwrap().gcell = 1000;
        design.tracks.as_mut().unwrap().memory_mib = 256;
        design.tracks.as_mut().unwrap().heuristic_weight = 2;
        let weighted = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &weighted, &limits()).unwrap();
        let again = route_cpu_ref(&design, &limits()).unwrap();
        assert_eq!(weighted.wires, again.wires);
        assert_eq!(weighted.vias, again.vias);
        assert_eq!(weighted.access, again.access);
        let capped = RouteLimits {
            max_expansions: weighted.stats.expansions - 1,
            ..limits()
        };
        assert!(matches!(
            route_cpu_ref(&design, &capped),
            Err(crate::Error::Budget(_))
        ));
        for invalid_weight in [0, 17, u64::MAX] {
            design.tracks.as_mut().unwrap().heuristic_weight = invalid_weight;
            assert!(check_plan(&design, design.tracks.as_ref().unwrap()).is_err());
        }
    }

    #[test]
    fn repair_order_starts_in_the_cluster_and_is_permutation_independent() {
        let pins = [
            [0, 0],
            [1000, 1000],
            [1000, 1040],
            [1040, 1000],
            [1040, 1040],
        ];
        let terminals: Vec<_> = pins
            .iter()
            .enumerate()
            .map(|(i, &p)| terminal(i as u32, 0, i == 0, rect(p[0], p[1], p[0] + 1, p[1] + 1)))
            .collect();
        let mut ordered: Vec<_> = terminals.iter().collect();
        let original = ordered.clone();
        assert!(repair_terminal_order(&mut ordered, |t| pins[t.pin as usize], &mut 0, 1).is_err());
        assert_eq!(
            ordered.iter().map(|t| t.pin).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
        repair_terminal_order(&mut ordered, |t| pins[t.pin as usize], &mut 0, 100).unwrap();
        assert_eq!(ordered[0].pin, 1);
        assert_eq!(ordered.last().unwrap().pin, 0);
        let mut permuted = original.into_iter().rev().collect::<Vec<_>>();
        repair_terminal_order(&mut permuted, |t| pins[t.pin as usize], &mut 0, 100).unwrap();
        assert_eq!(
            ordered.iter().map(|t| t.pin).collect::<Vec<_>>(),
            permuted.iter().map(|t| t.pin).collect::<Vec<_>>()
        );
    }

    #[test]
    fn remote_internal_driver_does_not_override_the_cluster_root() {
        let points = [[0, 9000], [100, 100], [120, 120], [140, 100], [160, 140]];
        let terminals: Vec<_> = points
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let mut pin = terminal(i as u32, 0, i == 0, rect(p[0], p[1], p[0] + 1, p[1] + 1));
                pin.class = Some((0, [0, 0]));
                pin
            })
            .collect();
        let mut ordered: Vec<_> = terminals.iter().collect();
        repair_terminal_order(&mut ordered, |t| points[t.pin as usize], &mut 0, 100).unwrap();
        assert_eq!(
            ordered[0].pin, 2,
            "geometric tree starts in the sink cluster"
        );
        assert_eq!(ordered.last().unwrap().pin, 0);
        assert!(
            ordered.last().unwrap().driver,
            "the electrical driver is unchanged"
        );
        let mut reversed: Vec<_> = terminals.iter().rev().collect();
        repair_terminal_order(&mut reversed, |t| points[t.pin as usize], &mut 0, 100).unwrap();
        assert_eq!(
            ordered.iter().map(|p| p.pin).collect::<Vec<_>>(),
            reversed.iter().map(|p| p.pin).collect::<Vec<_>>()
        );
    }

    #[test]
    fn two_terminal_repair_grows_from_the_internal_cell_toward_the_port() {
        let port = terminal(0, 0, true, rect(8990, 8990, 9010, 9010));
        let mut cell = terminal(1, 0, false, rect(90, 90, 110, 110));
        cell.class = Some((0, [0, 0]));
        let mut ordered = [&port, &cell];
        repair_terminal_order(
            &mut ordered,
            |t| if t.pin == 0 { [9000, 9000] } else { [100, 100] },
            &mut 0,
            100,
        )
        .unwrap();
        assert_eq!([ordered[0].pin, ordered[1].pin], [1, 0]);
        assert!(
            ordered[1].driver,
            "the physical root does not change the logical driver"
        );
    }

    #[test]
    fn alternate_root_prefers_an_internal_driver_and_honors_work_caps() {
        let mut sink = terminal(0, 0, false, rect(90, 90, 110, 110));
        sink.class = Some((0, [0, 0]));
        let mut driver = terminal(1, 0, true, rect(190, 190, 210, 210));
        driver.class = Some((0, [0, 0]));
        let port = terminal(2, 0, false, rect(8990, 8990, 9010, 9010));
        let mut ordered = [&sink, &driver, &port];
        let point = |t: &Terminal| [t.shapes[0].rect.lx, t.shapes[0].rect.ly];
        assert!(alternate_repair_root(&mut ordered, point, &mut 0, 1).is_err());
        assert_eq!(ordered[0].pin, 0);
        assert!(alternate_repair_root(&mut ordered, point, &mut 0, 10).unwrap());
        assert_eq!(ordered[0].pin, 1);
    }

    #[test]
    fn soft_search_exhaustion_still_fails_after_bounded_root_retries() {
        for requested_phase in [
            replay::ReplayPhase::PostFailure,
            replay::ReplayPhase::PostBudgetError,
        ] {
            let mut design = input(
                vec![
                    terminal(0, 0, true, rect(10, 10, 30, 30)),
                    terminal(1, 0, false, rect(9970, 9970, 9990, 9990)),
                ],
                Vec::new(),
            );
            design.die = rect(0, 0, 10000, 10000);
            design.access_layer = 0;
            design.tracks.as_mut().unwrap().gcell = 1000;
            design.tracks.as_mut().unwrap().memory_mib = 256;
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "rustroad-post-failure-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir(&directory).unwrap();
            let snapshot = directory.join("failure.json");
            let capped = RouteLimits {
                max_search_expansions: 1,
                replay: Some(replay::ReplayCapture {
                    path: snapshot.clone(),
                    net: None,
                    round: None,
                    max_bytes: 1 << 20,
                    phase: requested_phase,
                }),
                ..limits()
            };
            let error = route_cpu_ref(&design, &capped).unwrap_err();
            assert!(
                error.to_string().contains("bounded root retries"),
                "{error}"
            );
            let state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
            assert_eq!(state["phase"], "post_failure");
            assert_eq!(state["net"], 0);
            assert!(state["failed_pin"].as_u64().is_some());
            assert!(state["expansions"].as_u64().unwrap() > 0);
            let report = crate::routing::replay_route(
                &design,
                &capped,
                &snapshot,
                &replay::ReplayOptions::default(),
            )
            .unwrap();
            assert_eq!(report.source_phase, replay::ReplayPhase::PostFailure);
            assert_eq!(
                report.source_failed_pin.unwrap(),
                state["failed_pin"].as_u64().unwrap() as u32
            );
            assert!(
                report
                    .scope
                    .contains("original failed call is not replayed")
            );
            assert_eq!(
                report.expansions_before as u64,
                state["expansions"].as_u64().unwrap()
            );
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn global_budget_error_capture_keeps_primary_error_and_actual_partial_scope() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(10, 10, 30, 30)),
                terminal(1, 0, false, rect(9970, 9970, 9990, 9990)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 10000, 10000);
        design.access_layer = 0;
        design.tracks.as_mut().unwrap().gcell = 1000;
        design.tracks.as_mut().unwrap().memory_mib = 256;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "rustroad-global-budget-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let before_path = directory.join("before.json");
        let mut cap = RouteLimits {
            max_search_expansions: 1,
            replay: Some(replay::ReplayCapture {
                path: before_path.clone(),
                net: Some(0),
                round: None,
                max_bytes: 1 << 20,
                phase: replay::ReplayPhase::PreSoft,
            }),
            ..limits()
        };
        assert!(
            route_cpu_ref(&design, &cap)
                .unwrap_err()
                .to_string()
                .contains("bounded root retries")
        );
        let before: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&before_path).unwrap()).unwrap();
        cap.max_comparisons = before["spatial"]["work"].as_u64().unwrap() as usize;
        let actual = directory.join("actual.json");
        cap.replay = Some(replay::ReplayCapture {
            path: actual.clone(),
            net: None,
            round: None,
            max_bytes: 1 << 20,
            phase: replay::ReplayPhase::PostBudgetError,
        });
        let error = route_cpu_ref(&design, &cap).unwrap_err().to_string();
        assert!(error.starts_with("BUDGET_EXCEEDED:"), "{error}");
        assert!(
            !error.contains("bounded root retries"),
            "must exercise global Err rather than Outcome::Limited"
        );
        let original = std::fs::read(&actual).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&original).unwrap();
        assert_eq!(state["phase"], "post_budget_error");
        assert_eq!(state["net"], 0);
        assert!(state["failed_pin"].is_null());
        assert_eq!(state["budget_error"]["source_stage"], "repair_soft");
        assert_eq!(
            state["budget_error"]["source_error_code"],
            "BUDGET_EXCEEDED"
        );
        assert_eq!(
            state["budget_error"]["contains_uncommitted_current_net_state"],
            true
        );
        assert_eq!(state["spatial"]["work"], before["spatial"]["work"]);
        assert_eq!(state["expansions"], before["expansions"]);
        let mut disabled = cap.clone();
        disabled.replay = None;
        assert_eq!(
            route_cpu_ref(&design, &disabled).unwrap_err().to_string(),
            error
        );
        // An existing artifact and a failed/oversize output retain the original error.
        assert_eq!(route_cpu_ref(&design, &cap).unwrap_err().to_string(), error);
        assert_eq!(std::fs::read(&actual).unwrap(), original);
        let small = directory.join("oversize.json");
        cap.replay.as_mut().unwrap().path = small.clone();
        cap.replay.as_mut().unwrap().max_bytes = 1024;
        assert_eq!(route_cpu_ref(&design, &cap).unwrap_err().to_string(), error);
        assert!(!small.exists());
        let parent_file = directory.join("not-a-directory");
        std::fs::write(&parent_file, b"preserve").unwrap();
        cap.replay.as_mut().unwrap().path = parent_file.join("state.json");
        cap.replay.as_mut().unwrap().max_bytes = 1 << 20;
        assert_eq!(route_cpu_ref(&design, &cap).unwrap_err().to_string(), error);
        assert_eq!(std::fs::read(&parent_file).unwrap(), b"preserve");
        design.layers[0].spacing += 1;
        assert!(
            crate::routing::replay_route(
                &design,
                &disabled,
                &actual,
                &replay::ReplayOptions::default()
            )
            .unwrap_err()
            .to_string()
            .contains("REPLAY_INPUT_CHANGED")
        );
        design.layers[0].spacing -= 1;
        let mut forged = state;
        forged["budget_error"]["contains_uncommitted_current_net_state"] = false.into();
        let forged_path = directory.join("forged.json");
        std::fs::write(&forged_path, serde_json::to_vec(&forged).unwrap()).unwrap();
        assert!(
            crate::routing::replay_route(
                &design,
                &disabled,
                &forged_path,
                &replay::ReplayOptions::default()
            )
            .unwrap_err()
            .to_string()
            .contains("budget-error context differs")
        );
        assert_eq!(std::fs::read(&actual).unwrap(), original);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn actual_via_pad_area_allows_a_legal_stack_despite_a_smaller_variant() {
        // M2 offers only isolated via landing squares, so the only connection
        // crosses M3. The large actual pad meets M2 AREA; an unused small
        // variant must not force a wire run out of the isolated landing.
        let mut blocks = vec![Blockage {
            layer: 0,
            rect: rect(140, 0, 860, 1000),
            net: None,
        }];
        for r in [
            rect(0, 0, 1000, 60),
            rect(0, 140, 1000, 1000),
            rect(0, 60, 60, 140),
            rect(140, 60, 860, 140),
            rect(940, 60, 1000, 140),
        ] {
            blocks.push(Blockage {
                layer: 1,
                rect: r,
                net: None,
            });
        }
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 90, 910, 110)),
            ],
            blocks,
        );
        design.layers[1].min_area = Some(400);
        let mut small = via("small", 0, 3, 1);
        small.shapes.iter_mut().find(|s| s.layer == 1).unwrap().rect = rect(-5, -5, 5, 5);
        design.vias.push(small);
        let out = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &out, &limits()).unwrap();
        assert!(out.wires.iter().any(|w| w.layer == 2));
        for via in &mut design.vias {
            for pad in &mut via.shapes {
                if pad.layer == 1 {
                    pad.rect = rect(-5, -5, 5, 5);
                }
            }
        }
        design.layers[1].min_area = Some(10_000);
        assert!(
            route_cpu_ref(&design, &limits()).is_err(),
            "an isolated island with no room for its required area must fail"
        );
    }

    #[test]
    fn area_aware_escape_top_metal_meets_the_area_rule() {
        // Pins on M1 escape to M2 (AREA 1600, a lone pad is 400). Only the
        // area-aware escape must carry enough M2 metal of its own.
        let top_areas = |area_stacks: bool| -> Vec<i128> {
            let mut design = input(
                vec![
                    terminal(0, 0, true, rect(90, 90, 110, 110)),
                    terminal(1, 0, false, rect(890, 890, 910, 910)),
                ],
                Vec::new(),
            );
            design.layers[1].min_area = Some(1600);
            design.tracks.as_mut().unwrap().area_stacks = area_stacks;
            let limits = limits();
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            let terminals: Vec<_> = design.terminals.iter().collect();
            let plans = router.reserve(&terminals).unwrap();
            let mut areas: Vec<i128> = plans
                .values()
                .map(|p| {
                    let mut metal: Vec<Rect> = p
                        .wires
                        .iter()
                        .filter(|w| w.layer == 1)
                        .map(|w| wire_rect(w, 20).unwrap())
                        .collect();
                    for v in p.vias.iter() {
                        for pad in &design.vias[v.kind as usize].shapes {
                            if pad.layer == 1 {
                                metal.push(shifted(pad.rect, v.at).unwrap());
                            }
                        }
                    }
                    let mut work = 0;
                    route_rules::union_area(&metal, &mut work, usize::MAX).unwrap()
                })
                .collect();
            areas.sort_unstable();
            areas
        };
        assert!(
            top_areas(true).iter().all(|&a| a >= 1600),
            "{:?}",
            top_areas(true)
        );
        assert!(
            top_areas(false).iter().any(|&a| a < 1600),
            "{:?}",
            top_areas(false)
        );
    }

    #[test]
    fn area_aware_search_runs_on_a_layer_before_stacking_through_it() {
        // M1 is cut between the pins, so the route climbs M1 -> M2 -> M3. A
        // lone M2 via pad (400) is below AREA 1600; the area-aware search
        // must leave every M2 landing along a run instead of stacking.
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 90, 910, 110)),
            ],
            vec![Blockage {
                layer: 0,
                rect: rect(300, 0, 700, 1000),
                net: None,
            }],
        );
        design.access_layer = 0;
        design.layers[1].min_area = Some(1600);
        design.tracks.as_mut().unwrap().area_stacks = true;
        let out = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &out, &limits()).unwrap();
        assert!(out.wires.iter().any(|w| w.layer == 2));
        let lower: BTreeSet<[i64; 2]> = out
            .vias
            .iter()
            .filter(|v| v.kind == 0)
            .map(|v| v.at)
            .collect();
        assert!(
            out.vias
                .iter()
                .all(|v| v.kind != 1 || !lower.contains(&v.at)),
            "no V12/V23 stack through the M2 area rule: {:?}",
            out.vias
        );
    }

    #[test]
    fn access_reserves_an_extendable_landing_on_phase_offset_tracks() {
        let mut blocks = vec![Blockage {
            layer: 0,
            rect: rect(340, 0, 660, 1000),
            net: None,
        }];
        for r in [
            rect(0, 0, 1000, 60),
            rect(0, 140, 1000, 1000),
            rect(0, 60, 70, 140),
            rect(130, 60, 160, 140),
            rect(300, 60, 700, 140),
            rect(840, 60, 870, 140),
            rect(930, 60, 1000, 140),
        ] {
            blocks.push(Blockage {
                layer: 1,
                rect: r,
                net: None,
            });
        }
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 90, 910, 110)),
            ],
            blocks,
        );
        design.tracks.as_mut().unwrap().tracks[0] = Some((40, 0));
        design.vias[1]
            .shapes
            .iter_mut()
            .find(|s| s.layer == 1)
            .unwrap()
            .rect = rect(-20, -20, 20, 20);
        let out = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &out, &limits()).unwrap();
        assert!(out.wires.iter().any(|w| w.layer == 2));
        let again = route_cpu_ref(&design, &limits()).unwrap();
        assert_eq!(out.wires, again.wires);
        assert_eq!(out.vias, again.vias);
    }

    #[test]
    fn minimum_area_via_islands_are_repaired_before_returning_a_route() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                Terminal {
                    pin: 1,
                    net: 0,
                    driver: false,
                    shapes: vec![LayerRect {
                        layer: 2,
                        rect: rect(90, 90, 110, 110),
                    }],
                    class: None,
                },
            ],
            Vec::new(),
        );
        design.access_layer = 0;
        design.layers[1].min_area = Some(1000);
        let out = route_cpu_ref(&design, &limits()).unwrap();
        assert!(out.wires.iter().any(|w| w.layer == 1));
        validate(&design, &out, &limits()).unwrap();
        let mut unpatched = out;
        unpatched.wires.retain(|w| w.layer != 1);
        assert!(validate(&design, &unpatched, &limits()).is_err());
    }

    #[test]
    fn multilayer_access_meets_internal_area_before_detailed_routing() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 90, 910, 110)),
            ],
            Vec::new(),
        );
        design.access_layer = 2;
        design.layers[1].min_area = Some(1600);
        let limits = RouteLimits {
            max_rule_violations: 1,
            ..limits()
        };
        let routes = route_cpu_ref(&design, &limits)
            .expect("multi-layer escapes must not publish two undersized internal islands");
        validate(&design, &routes, &limits).unwrap();
    }

    #[test]
    fn vertical_access_pad_does_not_force_an_unrepairable_pin_notch() {
        let mut target = terminal(1, 0, false, rect(1680, 830, 1700, 850));
        target.shapes[0].layer = 2;
        let mut design = input(
            vec![terminal(0, 0, true, rect(265, 270, 535, 605)), target],
            vec![
                Blockage {
                    layer: 0,
                    rect: rect(200, 785, 250, 900),
                    net: None,
                },
                Blockage {
                    layer: 1,
                    rect: rect(0, 0, 495, 2000),
                    net: None,
                },
                Blockage {
                    layer: 1,
                    rect: rect(0, 0, 2000, 525),
                    net: None,
                },
            ],
        );
        design.die = rect(0, 0, 2000, 2000);
        design.step = 420;
        for (i, layer) in design.layers.iter_mut().enumerate() {
            layer.width = if i == 0 { 160 } else { 200 };
            layer.spacing = if i == 0 { 180 } else { 210 };
        }
        let mut horizontal = via("V12H", 0, 3, 1);
        horizontal.shapes[0].rect = rect(-145, -105, 145, 105);
        horizontal.shapes[1].rect = rect(-95, -95, 95, 95);
        horizontal.shapes[2].rect = rect(-145, -100, 145, 100);
        let mut vertical = horizontal.clone();
        vertical.name = "V12V".into();
        vertical.shapes[0].rect = rect(-105, -145, 105, 145);
        let mut upper = via("V23", 1, 4, 2);
        upper.shapes[0].rect = rect(-145, -100, 145, 100);
        upper.shapes[1].rect = rect(-95, -95, 95, 95);
        upper.shapes[2].rect = rect(-145, -100, 145, 100);
        design.vias = vec![horizontal, vertical, upper];
        let plan = design.tracks.as_mut().unwrap();
        plan.tracks = vec![
            Some((420, 100)),
            Some((420, 10)),
            Some((420, 0)),
            None,
            None,
        ];
        plan.gcell = 840;
        let routes = route_cpu_ref(&design, &limits())
            .expect("a vertical landing variant permits a connected notch-free escape");
        validate(&design, &routes, &limits()).unwrap();
    }

    #[test]
    fn adjacent_pin_escapes_keep_room_on_the_upper_layer() {
        let mut target0 = terminal(2, 0, false, rect(1670, 410, 1690, 430));
        let mut target1 = terminal(3, 1, false, rect(1670, 1250, 1690, 1270));
        target0.shapes[0].layer = 2;
        target1.shapes[0].layer = 2;
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(515, 220, 745, 625)),
                terminal(1, 1, true, rect(945, 220, 1215, 625)),
                target0,
                target1,
            ],
            [
                rect(0, 0, 335, 2000),
                rect(1395, 0, 2000, 2000),
                rect(0, 0, 2000, 40),
                rect(0, 805, 2000, 2000),
            ]
            .into_iter()
            .map(|rect| Blockage {
                layer: 0,
                rect,
                net: None,
            })
            .collect(),
        );
        design.die = rect(0, 0, 2000, 2000);
        design.step = 420;
        for (i, layer) in design.layers.iter_mut().enumerate() {
            layer.width = if i == 0 { 160 } else { 200 };
            layer.spacing = if i == 0 { 180 } else { 210 };
        }
        let mut wide = via("V12wide", 0, 3, 1);
        wide.shapes[0].rect = rect(-105, -145, 105, 145);
        wide.shapes[1].rect = rect(-95, -95, 95, 95);
        wide.shapes[2].rect = rect(-145, -100, 145, 100);
        let mut narrow = wide.clone();
        narrow.name = "V12narrow".into();
        narrow.shapes[2].rect = rect(-100, -145, 100, 145);
        let mut upper = via("V23", 1, 4, 2);
        upper.shapes[0].rect = rect(-100, -145, 100, 145);
        upper.shapes[1].rect = rect(-95, -95, 95, 95);
        upper.shapes[2].rect = rect(-145, -100, 145, 100);
        design.vias = vec![wide, narrow, upper];
        let plan = design.tracks.as_mut().unwrap();
        plan.tracks = vec![Some((420, 0)), Some((420, 210)), Some((420, 0)), None, None];
        plan.gcell = 840;
        let routes = route_cpu_ref(&design, &limits()).expect(
            "both narrow pins need compatible upper pads, independent of reservation order",
        );
        validate(&design, &routes, &limits()).unwrap();
        // The next cut needs the same choice when the middle layer admits
        // only one landing row; either wide upper pad seals its neighbour.
        design.access_layer = 2;
        design.terminals[2].shapes[0].rect = rect(200, 410, 220, 430);
        let mut second_narrow = design.vias[2].clone();
        second_narrow.name = "V23narrow".into();
        second_narrow.shapes[2].rect = rect(-100, -145, 100, 145);
        design.vias.push(second_narrow);
        design.obstacles.extend(
            [
                rect(0, 0, 2000, 65),
                rect(0, 775, 2000, 2000),
                rect(0, 0, 320, 2000),
                rect(1405, 0, 2000, 2000),
            ]
            .into_iter()
            .map(|rect| Blockage {
                layer: 1,
                rect,
                net: None,
            }),
        );
        let routes = route_cpu_ref(&design, &limits())
            .expect("compatible narrow orientation must propagate through the middle layer");
        validate(&design, &routes, &limits()).unwrap();
    }

    #[test]
    fn protected_footprints_reject_only_positive_area_overlap_on_their_layer() {
        let avoid = [LayerRect {
            layer: 1,
            rect: rect(0, 0, 100, 100),
        }];
        let mut work = 0;
        assert!(overlaps_any(&avoid, 1, rect(99, 99, 200, 200), &mut work, 10).unwrap());
        assert!(!overlaps_any(&avoid, 1, rect(100, 0, 200, 100), &mut work, 10).unwrap());
        assert!(!overlaps_any(&avoid, 2, rect(10, 10, 20, 20), &mut work, 10).unwrap());
        assert!(!overlaps_any(&[], 1, rect(10, 10, 20, 20), &mut work, 10).unwrap());
        assert_eq!(work, 3);
        assert!(overlaps_any(&avoid, 1, rect(10, 10, 20, 20), &mut work, 3).is_err());
    }

    #[test]
    fn stacked_pins_on_one_track_escape_away_from_each_other() {
        // Real EZ130 NOR4BBX1 (FS) C/D geometry: both pins only reach one
        // Metal2 track and Metal2 needs a minimum-area run before Via2. The
        // cheaper run of either pin points at the other pin's landing; the
        // retry must keep the first escape off the displaced pin's footprint.
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(1315, 1870, 1615, 2220)),
                terminal(1, 1, true, rect(1365, 1115, 1805, 1480)),
                terminal(2, 0, false, rect(3990, 6300, 4010, 6320)),
                terminal(3, 1, false, rect(3990, 100, 4010, 120)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 4200, 6720);
        design.step = 420;
        design.grid = 5;
        design.access_layer = 2;
        for (i, layer) in design.layers.iter_mut().enumerate() {
            layer.width = if i == 0 { 160 } else { 200 };
            layer.spacing = if i == 0 { 180 } else { 210 };
        }
        design.layers[1].min_area = Some(144_000);
        design.layers[2].min_area = Some(144_000);
        design.terminals[2].shapes[0].layer = 2;
        design.terminals[3].shapes[0].layer = 2;
        let mut v1 = via("Via1", 0, 3, 1);
        v1.shapes[0].rect = rect(-145, -100, 145, 100);
        v1.shapes[1].rect = rect(-95, -95, 95, 95);
        v1.shapes[2].rect = rect(-100, -145, 100, 145);
        let mut v2 = via("Via2", 1, 4, 2);
        v2.shapes[0].rect = rect(-100, -145, 100, 145);
        v2.shapes[1].rect = rect(-95, -95, 95, 95);
        v2.shapes[2].rect = rect(-145, -100, 145, 100);
        design.vias = vec![v1, v2];
        let plan = design.tracks.as_mut().unwrap();
        plan.tracks = vec![Some((420, 0)), Some((420, 210)), Some((420, 0)), None, None];
        plan.gcell = 1680;
        let routes = route_cpu_ref(&design, &limits())
            .expect("pins sharing one track must both reserve an escape");
        validate(&design, &routes, &limits()).unwrap();
        // Net-aware access leans each escape toward its net's far pin; the
        // displaced pin and its repair fall back to the cheapest tops, so the
        // same repair still converges (and portals may be dropped later).
        design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            prim_order: true,
            drop_portals: true,
            net_aware_access: true,
            ..Default::default()
        });
        let aware = route_cpu_ref(&design, &limits())
            .expect("net-aware access must keep the shared-track repair");
        validate(&design, &aware, &limits()).unwrap();
    }

    #[test]
    fn an_earlier_batch_must_not_seal_a_later_pins_only_escape() {
        // A lower-layer pin is enclosed by fixed cell metal. Its only escape
        // is upward at (500,500), where the earlier net prefers a straight wire.
        let mut terms = vec![
            terminal(0, 0, true, rect(490, 90, 510, 110)),
            terminal(1, 0, false, rect(490, 890, 510, 910)),
            terminal(2, 1, true, rect(490, 490, 510, 510)),
            terminal(3, 1, false, rect(90, 690, 110, 710)),
        ];
        terms[0].shapes[0].layer = 1;
        terms[1].shapes[0].layer = 1;
        let mut fixed = vec![Blockage {
            layer: 0,
            rect: terms[2].shapes[0].rect,
            net: Some(1),
        }];
        for rect in [
            rect(420, 420, 470, 580),
            rect(530, 420, 580, 580),
            rect(470, 420, 530, 470),
            rect(470, 530, 530, 580),
        ] {
            fixed.push(Blockage {
                layer: 0,
                rect,
                net: None,
            });
        }
        let mut design = input(terms, fixed);
        // Room for the fixed full-design validation estimate (about 234 MB)
        // and for the resident memory of the test process, which the guard
        // counts and which other tests running in it raise.
        design.tracks.as_mut().unwrap().memory_mib = 1024;
        design.tracks.as_mut().unwrap().single_owner_repair =
            Some(crate::routing::SingleOwnerRepairConfig {
                max_candidates: 4,
                max_frontier_nodes: 4096,
                first_search_expansions: 50_000,
                max_progress_candidates: 2,
                progress_search_expansions: 200_000,
                max_total_expansions: 1_000_000,
                post_soft_refinement: None,
                heuristic_weight: None,
            });
        let together = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &together, &limits()).unwrap();
        let (batched, report) = crate::route_batches::route(&design, &limits(), 2).unwrap();
        validate(&design, &batched, &limits()).unwrap();
        assert_eq!(batched.nets, [0, 1]);
        assert_eq!(batched.access.len(), 4);
        assert!(
            batched.stats.single_owner_repair.is_some(),
            "batch assembly retains measured optional stage telemetry"
        );
        assert_eq!(report.repair_attempts, 1);
        assert_eq!(report.displaced_nets, 1);
        let (again, _) = crate::route_batches::route(&design, &limits(), 2).unwrap();
        assert_eq!(batched.wires, again.wires);
        assert_eq!(batched.vias, again.vias);
        assert_eq!(batched.access, again.access);
        for limited in [
            RouteLimits {
                max_batch_retries: 0,
                ..limits()
            },
            RouteLimits {
                max_batch_repair_terminals: 3,
                ..limits()
            },
            RouteLimits {
                max_expansions: batched.stats.expansions - 1,
                ..limits()
            },
        ] {
            assert!(matches!(
                crate::route_batches::route(&design, &limited, 2),
                Err(crate::Error::Budget(_))
            ));
        }
    }

    #[test]
    fn bounded_batches_preserve_all_nets_and_validate_the_combined_geometry() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(490, 90, 510, 110)),
                terminal(2, 1, true, rect(90, 490, 110, 510)),
                terminal(3, 1, false, rect(490, 490, 510, 510)),
            ],
            Vec::new(),
        );
        // As above: the guard counts the whole test process.
        design.tracks.as_mut().unwrap().memory_mib = 1024;
        let (out, report) = crate::route_batches::route(&design, &limits(), 2).unwrap();
        assert_eq!(report.batches, 2);
        assert_eq!(out.nets, [0, 1]);
        assert_eq!(out.access.len(), 4);
        validate(&design, &out, &limits()).unwrap();
        let (again, _) = crate::route_batches::route(&design, &limits(), 2).unwrap();
        assert_eq!(out.wires, again.wires);
        assert_eq!(out.vias, again.vias);
        assert_eq!(out.access, again.access);
        let repair = RouteLimits {
            max_hard_search_expansions: Some(1),
            ..limits()
        };
        let (repaired, _) = crate::route_batches::route(&design, &repair, 2).unwrap();
        validate(&design, &repaired, &repair).unwrap();
        assert_eq!(repaired.nets, [0, 1]);
        assert_eq!(repaired.access.len(), 4);
        assert!(crate::route_batches::route(&design, &limits(), 1).is_err());
        let limited = RouteLimits {
            max_expansions: out.stats.expansions - 1,
            ..limits()
        };
        assert!(crate::route_batches::route(&design, &limited, 2).is_err());
        let mut disconnected = out.clone();
        disconnected.access.pop();
        assert!(validate(&design, &disconnected, &limits()).is_err());
        design.terminals[2].net = 0;
        assert!(crate::route_batches::route(&design, &limits(), 2).is_err());
    }

    // This fixture intentionally reproduces push-grown spare capacity.
    #[allow(clippy::vec_init_then_push)]
    fn escape_buffers(net: u32) -> (Vec<Wire>, Vec<Via>, Vec<usize>) {
        let mut wires = Vec::new();
        wires.push(Wire {
            net,
            layer: 0,
            start: [0, 0],
            end: [10, 0],
        });
        let mut vias = Vec::new();
        vias.push(Via {
            net,
            kind: 0,
            at: [10, 0],
        });
        let mut shapes = Vec::new();
        for i in 0..6 {
            shapes.push(i);
        }
        (wires, vias, shapes)
    }

    #[test]
    #[ignore = "isolated memory fixture; use an OS memory/time guard"]
    fn retained_escape_untrimmed_memory_fixture() {
        type Untrimmed = (Access, u32, bool, Vec<Wire>, Vec<Via>, Vec<usize>);
        let mut plans: Vec<Untrimmed> = Vec::with_capacity(500_001);
        for net in 0..500_001 {
            let (wires, vias, shapes) = escape_buffers(net);
            plans.push((
                Access {
                    pin: net,
                    net,
                    layer: 0,
                    at: [0, 0],
                },
                net,
                true,
                wires,
                vias,
                shapes,
            ));
        }
        assert_eq!(
            plans
                .iter()
                .map(|p| p.3.len() + p.4.len() + p.5.len())
                .sum::<usize>(),
            500_001 * 8
        );
        std::hint::black_box(plans);
    }

    #[test]
    #[ignore = "isolated memory fixture; use an OS memory/time guard"]
    fn retained_escape_compact_memory_fixture() {
        let mut plans = Vec::with_capacity(500_001);
        for net in 0..500_001 {
            let (wires, vias, shapes) = escape_buffers(net);
            plans.push(Plan {
                access: Access {
                    pin: net,
                    net,
                    layer: 0,
                    at: [0, 0],
                },
                top: net,
                top_via: true,
                portal_shapes: 0,
                wires: wires.into_boxed_slice(),
                vias: vias.into_boxed_slice(),
                shapes: shapes.into_boxed_slice(),
                prior_backed: false,
            });
        }
        assert_eq!(
            plans
                .iter()
                .map(|p| p.wires.len() + p.vias.len() + p.shapes.len())
                .sum::<usize>(),
            500_001 * 8
        );
        std::hint::black_box(plans);
    }

    fn rule_scale_fixture() -> (RouteInput, Routes) {
        let mut terminals = Vec::new();
        let mut wires = Vec::new();
        let mut vias = Vec::new();
        for net in 0..100_001u32 {
            let x = i64::from(net % 1000) * 400 + 100;
            let y = i64::from(net / 1000) * 400 + 100;
            terminals.push(terminal(
                2 * net,
                net,
                true,
                rect(x - 10, y - 10, x + 10, y + 10),
            ));
            terminals.push(terminal(
                2 * net + 1,
                net,
                false,
                rect(x + 110, y - 10, x + 130, y + 10),
            ));
            for start in [0, 40, 80] {
                wires.push(Wire {
                    net,
                    layer: 0,
                    start: [x + start, y],
                    end: [x + start + 40, y],
                });
            }
            vias.push(Via {
                net,
                kind: 0,
                at: [x + 40, y],
            });
        }
        let mut design = input(terminals, vec![]);
        design.die = rect(0, 0, 400_000, 401_000);
        let routes = Routes {
            wires,
            vias,
            access: vec![],
            patches: vec![],
            nets: (0..100_001).collect(),
            stats: Default::default(),
        };
        (design, routes)
    }

    #[test]
    #[ignore = "memory comparison fixture; run under an OS memory and wall-clock guard"]
    fn rule_groups_whole_design_memory_fixture() {
        let (design, routes) = rule_scale_fixture();
        let groups = crate::route_rules::collect(&design, &routes).unwrap();
        assert_eq!(groups.len(), 200_002);
        assert_eq!(groups.values().map(Vec::len).sum::<usize>(), 500_005);
    }

    #[test]
    #[ignore = "memory comparison fixture; run under an OS memory and wall-clock guard"]
    fn rule_groups_indexed_memory_fixture() {
        let (design, routes) = rule_scale_fixture();
        let mut work = 0;
        let limits = RouteLimits {
            max_comparisons: 1_000_000_000,
            ..limits()
        };
        let index =
            crate::rule_index::RuleIndex::new(&design, &routes, &mut work, limits.max_comparisons)
                .unwrap();
        let mut shapes = 0;
        let mut groups = 0;
        for &net in index.nets() {
            let collected = index
                .collect(&design, &routes, net, &limits, &mut work)
                .unwrap();
            groups += collected.len();
            shapes += collected.values().map(Vec::len).sum::<usize>();
        }
        assert_eq!(groups, 200_002);
        assert_eq!(shapes, 500_005);
    }

    #[test]
    fn same_net_rule_diagnostic_limit_never_reports_a_clean_layout() {
        let design = input(vec![], vec![]);
        let routes = Routes {
            wires: [100, 130, 160]
                .into_iter()
                .map(|y| Wire {
                    net: 1,
                    layer: 0,
                    start: [100, y],
                    end: [200, y],
                })
                .collect(),
            vias: vec![],
            patches: vec![],
            access: vec![],
            nets: vec![1],
            stats: Default::default(),
        };
        let all = crate::route_rules::check(&design, &routes, &limits(), &mut 0).unwrap();
        assert_eq!(all.len(), 2);
        let capped = RouteLimits {
            max_rule_violations: 1,
            ..limits()
        };
        let error = crate::route_rules::check(&design, &routes, &capped, &mut 0).unwrap_err();
        assert!(error.to_string().contains("same-net diagnostic count"));
    }

    #[test]
    fn indexed_rule_groups_match_whole_collection_and_freeze_the_round() {
        let design = input(
            vec![
                terminal(0, 9, false, rect(90, 90, 110, 110)),
                terminal(1, 2, true, rect(10, 10, 30, 30)),
                terminal(2, 4, false, rect(290, 290, 310, 310)),
            ],
            vec![],
        );
        let mut routes = Routes {
            wires: vec![
                Wire {
                    net: 9,
                    layer: 0,
                    start: [100, 100],
                    end: [140, 100],
                },
                Wire {
                    net: 2,
                    layer: 0,
                    start: [20, 20],
                    end: [60, 20],
                },
                Wire {
                    net: 9,
                    layer: 0,
                    start: [120, 100],
                    end: [160, 100],
                },
            ],
            vias: vec![
                Via {
                    net: 9,
                    kind: 0,
                    at: [100, 100],
                },
                Via {
                    net: 4,
                    kind: 1,
                    at: [300, 300],
                },
            ],
            patches: vec![crate::routing::Patch {
                net: 2,
                layer: 0,
                rect: rect(40, 10, 50, 30),
            }],
            access: vec![],
            nets: vec![9, 2],
            stats: Default::default(),
        };
        let expected = crate::route_rules::collect(&design, &routes).unwrap();
        let index = crate::rule_index::RuleIndex::new(&design, &routes, &mut 0, 10_000).unwrap();
        let mut actual = BTreeMap::new();
        for &net in index.nets() {
            actual.extend(
                index
                    .collect(&design, &routes, net, &limits(), &mut 0)
                    .unwrap(),
            );
        }
        let normalized = |groups: BTreeMap<_, Vec<crate::route_rules::Shape>>| {
            groups
                .into_iter()
                .map(|(key, values)| {
                    (
                        key,
                        values
                            .into_iter()
                            .map(|s| (s.rect, s.origin))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(normalized(actual), normalized(expected));
        let original = index
            .collect(&design, &routes, 9, &limits(), &mut 0)
            .unwrap();
        routes.wires.push(Wire {
            net: 9,
            layer: 0,
            start: [160, 100],
            end: [200, 100],
        });
        assert_eq!(index.wires(&routes, 9).unwrap().count(), 3);
        assert_eq!(
            normalized(
                index
                    .collect(&design, &routes, 9, &limits(), &mut 0)
                    .unwrap()
            ),
            normalized(original)
        );
        let tiny = RouteLimits {
            max_obstacles: 1,
            ..limits()
        };
        assert!(index.collect(&design, &routes, 9, &tiny, &mut 0).is_err());
        assert!(crate::rule_index::RuleIndex::new(&design, &routes, &mut 0, 1).is_err());
        routes.wires.clear();
        assert!(index.wires(&routes, 9).is_err());
    }

    #[test]
    fn large_implicit_grid_routes_with_bounded_sparse_state() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(890, 890, 910, 910)),
            ],
            Vec::new(),
        );
        design.die = rect(0, 0, 400_000, 400_000);
        let plan = design.tracks.as_mut().expect("track plan");
        plan.gcell = 10_000;
        plan.memory_mib = 256;
        let caps = RouteLimits {
            max_grid_nodes: 400_000_000,
            max_expansions: 100_000,
            max_search_expansions: 5_000,
            max_heap: 20_000,
            ..RouteLimits::default()
        };
        let estimate = estimate_for(&design, &caps)
            .expect("estimate")
            .expect("track estimate");
        // Includes the indexed frontier while remaining independent of the
        // 300-million-node implicit lattice size.
        assert!(estimate.total() < 40 * 1024 * 1024, "{estimate:?}");
        let result = route_cpu_ref(&design, &caps).expect("route the local connection");
        assert_eq!(result.stats.grid_nodes, 300_000_000);
        assert_eq!(result.nets, vec![0]);
        assert!(!result.wires.is_empty());
        assert!(result.stats.expansions <= caps.max_expansions);
    }

    #[test]
    fn track_graph_nodes_follow_pitch_and_offset() {
        let i = input(Vec::new(), Vec::new());
        let g = Graph::new(&i, i.tracks.as_ref().unwrap(), &limits()).unwrap();
        // 25 tracks per layer (20..980 step 40), 25 stops each.
        assert_eq!(g.len, 3 * 25 * 25);
        assert_eq!(g.layers[0].tracks.first(), Some(&20));
        assert_eq!(g.layers[1].stops, g.layers[0].tracks);
        let id = g.find(1, [100, 220]).unwrap();
        assert_eq!(g.point(id), (1, [100, 220]));
        let mut n = Vec::new();
        g.neighbors(id, &mut n);
        // Two unit along-track, two wrong-way, via down and via up;
        // additional long moves keep the same underlying graph nodes.
        assert_eq!(
            n.iter()
                .filter(|(next, kind)| *kind != Move::Along || id.abs_diff(*next) == 1)
                .count(),
            6
        );
        assert!(n.len() > 6);
        assert_eq!(graph_nodes(&i, &limits()).unwrap(), g.len);
    }

    #[test]
    fn routes_several_nets_validates_and_is_deterministic() {
        let mut t = Vec::new();
        // Three nets crossing each other between the die corners.
        let pins = [
            ((100, 100), (900, 900)),
            ((100, 900), (900, 100)),
            ((500, 100), (500, 900)),
        ];
        for (n, (a, b)) in pins.iter().enumerate() {
            let n = n as u32;
            t.push(terminal(
                2 * n,
                n,
                true,
                rect(a.0 - 10, a.1 - 10, a.0 + 10, a.1 + 10),
            ));
            t.push(terminal(
                2 * n + 1,
                n,
                false,
                rect(b.0 - 10, b.1 - 10, b.0 + 10, b.1 + 10),
            ));
        }
        let i = input(t, Vec::new());
        let a = route_cpu_ref(&i, &limits()).unwrap();
        let b = route_cpu_ref(&i, &limits()).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        assert_eq!(a.nets, vec![0, 1, 2]);
        crate::routing::validate(&i, &a, &limits()).unwrap();
        // Output wires are runs: no same-net collinear pair overlaps.
        for (k, w) in a.wires.iter().enumerate() {
            for v in &a.wires[k + 1..] {
                if w.net == v.net && w.layer == v.layer {
                    let collinear_x = w.start[0] == w.end[0]
                        && v.start[0] == v.end[0]
                        && w.start[0] == v.start[0];
                    let collinear_y = w.start[1] == w.end[1]
                        && v.start[1] == v.end[1]
                        && w.start[1] == v.start[1];
                    if collinear_x {
                        let (a0, a1) = (w.start[1].min(w.end[1]), w.start[1].max(w.end[1]));
                        let (b0, b1) = (v.start[1].min(v.end[1]), v.start[1].max(v.end[1]));
                        assert!(a1 <= b0 || b1 <= a0, "{w:?} overlaps {v:?}");
                    }
                    if collinear_y {
                        let (a0, a1) = (w.start[0].min(w.end[0]), w.start[0].max(w.end[0]));
                        let (b0, b1) = (v.start[0].min(v.end[0]), v.start[0].max(v.end[0]));
                        assert!(a1 <= b0 || b1 <= a0, "{w:?} overlaps {v:?}");
                    }
                }
            }
        }
        // Removing a via disconnects a net: validate rejects it.
        let mut bad = a.clone();
        bad.vias.pop();
        assert!(crate::routing::validate(&i, &bad, &limits()).is_err());
    }

    #[test]
    fn prim_order_joins_the_nearest_terminal_first_and_ignores_input_order() {
        // Driver at the origin; sinks on a line and one off to the side.
        let at = |pin: u32, x: i64, y: i64, driver: bool| {
            terminal(pin, 0, driver, rect(x - 5, y - 5, x + 5, y + 5))
        };
        let terminals = [
            at(0, 0, 0, true),
            at(1, 900, 0, false),
            at(2, 300, 0, false),
            at(3, 600, 0, false),
            at(4, 300, 400, false),
            at(5, 0, 300, false),
        ];
        let centre = |t: &Terminal| {
            let r = t.shapes[0].rect;
            [(r.lx + r.ux) / 2, (r.ly + r.uy) / 2]
        };
        let mut group: Vec<&Terminal> = terminals.iter().collect();
        let mut work = 0;
        prim_terminal_order(&mut group, centre, &mut work, 1_000).unwrap();
        // Each step takes the smallest L1 distance to any joined terminal,
        // ties by pin id: 2 (300 from 0, ties 5), 3 (300 from 2, ties 5),
        // 1 (300 from 3, ties 5), 5 (300 from 0), 4 (400 from 2 or 5).
        let order: Vec<u32> = group.iter().map(|t| t.pin).collect();
        assert_eq!(order, vec![0, 2, 3, 1, 5, 4]);
        assert_eq!(work, 36);
        // Any input order of the sinks gives the same sequence.
        let mut shuffled: Vec<&Terminal> = [0usize, 4, 1, 5, 3, 2]
            .iter()
            .map(|&i| &terminals[i])
            .collect();
        prim_terminal_order(&mut shuffled, centre, &mut 0, 1_000).unwrap();
        assert_eq!(shuffled.iter().map(|t| t.pin).collect::<Vec<_>>(), order);
        // Two-terminal groups are untouched; the work cap is enforced.
        let mut pair: Vec<&Terminal> = vec![&terminals[0], &terminals[1]];
        prim_terminal_order(&mut pair, centre, &mut 0, 0).unwrap();
        assert!(prim_terminal_order(&mut group, centre, &mut 0, 35).is_err());
    }

    #[test]
    fn notch_fill_reservation_takes_the_first_fill_only_routed_metal_blocks() {
        // The captured Metal2 stair notch (net 12085) moved near the origin:
        // an upper pad and a lower escape of net 7 face over 80 DBU across a
        // 175 DBU gap (width 200, spacing 210). Candidates, in order: robust
        // box, stair bridge, two bars clipped to two widths past the gap.
        let mut design = input(Vec::new(), Vec::new());
        design.die = rect(0, 0, 3000, 3000);
        for l in &mut design.layers[..3] {
            (l.width, l.spacing) = (200, 210);
        }
        let (a, b) = (rect(550, 1275, 750, 1565), rect(670, 480, 870, 1100));
        let robust = rect(550, 875, 870, 1500);
        let stair = rect(550, 1085, 870, 1290);
        assert_eq!(
            route_rules::local_fills(a, b, 200, 5),
            vec![
                vec![robust],
                vec![stair],
                vec![rect(550, 700, 750, 1565)],
                vec![rect(670, 700, 870, 1565)],
            ]
        );
        let limits = limits();
        // Fixed metal of net 11 above the pair (within spacing of the robust
        // box and both clipped bars, 310 DBU clear of the stair bridge) and a
        // routed net-9 wire 30 DBU right of the pair.
        let fixed = rect(800, 1600, 1000, 1700);
        let wire = rect(900, 1150, 1300, 1250);
        let reserve = |with_fixed: bool, with_wire: bool, swap: bool| {
            let mut spatial = Spatial::new(&design, &limits).unwrap();
            for shape in [a, b] {
                spatial
                    .add_routed(Blockage {
                        layer: 1,
                        rect: shape,
                        net: Some(7),
                    })
                    .unwrap();
            }
            if with_fixed {
                spatial
                    .add_fixed(Blockage {
                        layer: 1,
                        rect: fixed,
                        net: Some(11),
                    })
                    .unwrap();
            }
            if with_wire {
                spatial
                    .add_routed(Blockage {
                        layer: 1,
                        rect: wire,
                        net: Some(9),
                    })
                    .unwrap();
            }
            let (x, y) = if swap { (b, a) } else { (a, b) };
            notch_fill_reservation(&mut spatial, 7, 1, x, y).unwrap()
        };
        let victims = BTreeSet::from([9u32]);
        // Only routed metal in the way: the robust box, net 9 re-routed.
        assert_eq!(
            reserve(false, true, false),
            Some((vec![robust], victims.clone()))
        );
        // Fixed metal blocks the robust box: the stair bridge is reserved.
        assert_eq!(
            reserve(true, true, false),
            Some((vec![stair], victims.clone()))
        );
        // Order-stable: the pair in either order picks the same fill.
        assert_eq!(reserve(true, true, true), Some((vec![stair], victims)));
        // Nothing to re-route: every fill is clear or blocked by fixed metal.
        assert_eq!(reserve(false, false, false), None);
        assert_eq!(reserve(true, false, false), None);
    }

    /// One EZ130-like 8-track standard-cell row: Metal1 pins (net, box)
    /// between Metal1 rails, real Via1/Via2 pads and widths, Metal2 and
    /// Metal3 minimum area, net-aware pin access on `access_layer`. Pin ids
    /// follow the slice; the first pin of each net drives it.
    fn access_row(width: i64, access_layer: u32, pins: &[(u32, Rect)]) -> RouteInput {
        let mut seen = BTreeSet::new();
        let terminals = pins
            .iter()
            .enumerate()
            .map(|(pin, &(net, r))| terminal(pin as u32, net, seen.insert(net), r))
            .collect();
        let rails = [rect(0, 0, width, 120), rect(0, 3240, width, 3360)]
            .map(|rect| Blockage {
                layer: 0,
                rect,
                net: None,
            })
            .to_vec();
        let mut design = input(terminals, rails);
        design.die = rect(0, 0, width, 3360);
        design.step = 420;
        design.access_layer = access_layer;
        for (i, layer) in design.layers.iter_mut().enumerate() {
            layer.width = if i == 0 { 160 } else { 200 };
            layer.spacing = if i == 0 { 180 } else { 210 };
        }
        design.layers[1].min_area = Some(144_000);
        design.layers[2].min_area = Some(144_000);
        let mut v1 = via("Via1", 0, 3, 1);
        v1.shapes[0].rect = rect(-145, -100, 145, 100);
        v1.shapes[1].rect = rect(-95, -95, 95, 95);
        v1.shapes[2].rect = rect(-100, -145, 100, 145);
        let mut v2 = via("Via2", 1, 4, 2);
        v2.shapes[0].rect = rect(-100, -145, 100, 145);
        v2.shapes[1].rect = rect(-95, -95, 95, 95);
        v2.shapes[2].rect = rect(-145, -100, 145, 100);
        design.vias = vec![v1, v2];
        let plan = design.tracks.as_mut().unwrap();
        plan.tracks = vec![Some((420, 0)), Some((420, 210)), Some((420, 0)), None, None];
        plan.gcell = 1680;
        plan.qor = Some(crate::routing::RouteQor {
            net_aware_access: true,
            ..Default::default()
        });
        design
    }

    #[test]
    fn placement_query_reserves_pins_locally_and_is_repeatable() {
        use crate::routing::{AccessClass, CandidatePin};
        let mut design = access_row(
            12_600,
            1,
            &[
                (7, rect(630, 1260, 1050, 1680)),
                (7, rect(9870, 1260, 10290, 1680)),
            ],
        );
        design.access_classes.push(AccessClass {
            shapes: vec![LayerRect {
                layer: 0,
                rect: rect(0, 0, 420, 420),
            }],
            blockers: vec![],
        });
        let limits = limits();
        let check = PinAccessChecker::new(&design, &limits).unwrap();
        let pin = CandidatePin { net: 8, class: 0 };
        let free = [4830, 1260];
        assert!(check.pins_accessible_at(&[pin], free).unwrap());
        assert!(!check.pins_accessible_at(&[pin], [4830, 0]).unwrap());
        assert!(!check.pins_accessible_at(&[pin], [4831, 1260]).unwrap());
        assert!(!check.pins_accessible_at(&[pin], [-5, 1260]).unwrap());
        assert!(
            !check
                .pins_accessible_at(&[pin, CandidatePin { net: 9, ..pin }], free)
                .unwrap()
        );
        assert!(
            check
                .pins_accessible_at(&[CandidatePin { class: 1, ..pin }], free)
                .is_err()
        );
        assert!(check.pins_accessible_at(&[pin], free).unwrap());
    }

    #[test]
    fn half_pitch_escape_axes_snap_to_the_manufacturing_grid() {
        let mut coords = vec![];
        half_tracks(&mut coords, &[0, 425, 850], 5);
        assert_eq!(coords, [210, 635]);
    }

    /// Pin access only: (escapes as (access, top, wires, vias) by pin, or
    /// the error; net-aware passes redone without hints).
    #[allow(clippy::type_complexity)]
    fn access_only(
        design: &RouteInput,
        keep_hints: bool,
        no_retry: bool,
    ) -> (
        Result<BTreeMap<u32, (Access, u32, Vec<Wire>, Vec<Via>)>>,
        usize,
    ) {
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(design, &limits, graph, cells).unwrap();
        router.gmark.fill(1);
        router.gepoch = 1;
        router.keep_hints_after_repair = keep_hints;
        router.no_access_retry = no_retry;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).map(|plans| {
            plans
                .into_iter()
                .map(|(pin, p)| (pin, (p.access, p.top, p.wires.into(), p.vias.into())))
                .collect()
        });
        (plans, router.access_retries)
    }

    #[test]
    fn short_cross_track_net_uses_an_upper_escape_when_legal() {
        let mut design = access_row(
            5040,
            1,
            &[
                (0, rect(470, 1100, 790, 1420)),
                (0, rect(2150, 1100, 2470, 1420)),
            ],
        );
        let lower = access_only(&design, false, false).0.unwrap();
        assert!(
            lower
                .values()
                .all(|(_, _, _, vias)| vias.iter().all(|v| v.kind == 0))
        );
        design
            .tracks
            .as_mut()
            .unwrap()
            .qor
            .as_mut()
            .unwrap()
            .short_net_access = true;
        let upper = access_only(&design, false, false).0.unwrap();
        assert!(
            upper
                .values()
                .all(|(_, _, _, vias)| vias.iter().any(|v| v.kind == 1))
        );
        let routed = route_cpu_ref(&design, &limits()).unwrap();
        validate(&design, &routed, &limits()).unwrap();

        // A pin already on the normal access layer needs no upper portal.
        // Cover the next layer and verify that the scout falls back for both.
        for terminal in &mut design.terminals {
            terminal.shapes[0].layer = 1;
        }
        design.obstacles.push(Blockage {
            layer: 2,
            rect: design.die,
            net: None,
        });
        let fallback = access_only(&design, false, false).0.unwrap();
        design
            .tracks
            .as_mut()
            .unwrap()
            .qor
            .as_mut()
            .unwrap()
            .short_net_access = false;
        let normal = access_only(&design, false, false).0.unwrap();
        assert_eq!(fallback, normal);
    }

    #[test]
    fn net_aware_access_falls_back_to_the_cheapest_tops_after_a_failed_escape() {
        // A tight row that used to livelock with hints retained.
        // The refined local search now completes both repair orders.
        let design = access_row(
            2940,
            1,
            &[
                (2, rect(1855, 1630, 2145, 1945)),
                (0, rect(230, 1595, 520, 1910)),
                (0, rect(2350, 830, 2640, 1145)),
                (0, rect(885, 980, 1085, 1580)),
                (1, rect(1220, 1780, 1510, 2095)),
                (1, rect(1780, 570, 1980, 1170)),
                (1, rect(1695, 2320, 1895, 2920)),
                (2, rect(1130, 370, 1480, 630)),
                (2, rect(2355, 2295, 2655, 2645)),
            ],
        );
        let (fallback, retries) = access_only(&design, false, false);
        assert_eq!(fallback.unwrap().len(), 9);
        assert_eq!(retries, 0, "the hinted pass converges by itself");
        let (kept, _) = access_only(&design, true, true);
        let (retried, retries) = access_only(&design, true, false);
        assert_eq!(kept.as_ref().unwrap().len(), 9);
        assert_eq!(retried.unwrap(), kept.unwrap());
        assert_eq!(retries, 0);
        // Deterministic.
        assert_eq!(
            access_only(&design, false, false).0.unwrap(),
            access_only(&design, false, false).0.unwrap()
        );
    }

    #[test]
    fn failed_net_aware_access_is_redone_without_hints() {
        // A row from the same search where the hinted pass fails even with
        // the per-pin fallback (13 of 3,000 rows) while legacy access
        // succeeds: pin access is redone without hints from the same start
        // state, so the escapes equal the legacy ones exactly. With the retry
        // every searched row whose legacy access succeeded also succeeded.
        let pins = [
            (0, rect(710, 1245, 870, 1945)),
            (0, rect(1050, 730, 1400, 990)),
            (2, rect(1370, 2540, 1810, 2905)),
            (0, rect(2305, 1930, 2465, 2630)),
            (1, rect(80, 1600, 240, 2300)),
            (1, rect(1295, 1750, 1610, 2300)),
            (1, rect(490, 2275, 930, 2640)),
            (1, rect(2130, 640, 2430, 990)),
            (2, rect(1175, 1235, 1525, 1495)),
            (3, rect(55, 560, 345, 875)),
            (2, rect(1795, 1550, 1995, 2150)),
            (2, rect(525, 380, 725, 980)),
        ];
        let design = access_row(2520, 2, &pins);
        let (aware, retries) = access_only(&design, false, false);
        assert_eq!(retries, 1);
        let (failed, _) = access_only(&design, false, true);
        assert!(matches!(failed, Err(crate::Error::PinAccess { .. })));
        let mut legacy = access_row(2520, 2, &pins);
        legacy.tracks.as_mut().unwrap().qor = None;
        let (legacy, retries) = access_only(&legacy, false, false);
        assert_eq!(retries, 0);
        assert_eq!(aware.unwrap(), legacy.unwrap());
    }

    /// A block pin on the access layer M2, between two M2 tracks, at the
    /// lower edge of its block: obstructions leave a pin-wide slot that only
    /// opens downwards (the layout of generated memory macros).
    fn off_track_block_pin(path_aware: bool) -> RouteInput {
        let mut pin = terminal(0, 0, true, rect(145, 200, 175, 270));
        pin.shapes[0].layer = 1;
        let far = terminal(1, 0, false, rect(590, 610, 630, 630));
        let block = [
            rect(0, 225, 115, 400),
            rect(205, 225, 400, 400),
            rect(115, 290, 205, 400),
        ]
        .map(|rect| Blockage {
            layer: 1,
            rect,
            net: None,
        })
        .to_vec();
        let mut design = input(vec![pin, far], block);
        design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            path_aware_access: path_aware,
            ..Default::default()
        });
        design
    }

    #[test]
    fn path_aware_access_leaves_an_off_track_pin_through_its_own_wire() {
        // M2 tracks are x = 140 and 180, the pin spans 145..175 and its block
        // closes every jog above y = 205. A wire can only leave downwards; its
        // second step (and the jog to a track) lies 10 DBU below the pin, less
        // than the 20 DBU spacing, with the gap covered by the first step.
        // Pin shapes alone do not cover the original jog. The fallback
        // must find a different legal escape without path-aware access.
        let (refined, _) = access_only(&off_track_block_pin(false), false, false);
        assert_eq!(refined.unwrap().len(), 2);
        let (aware, _) = access_only(&off_track_block_pin(true), false, false);
        let aware = aware.unwrap();
        let (_, _, wires, vias) = &aware[&0];
        assert!(vias.is_empty(), "the escape stays on the pin's own layer");
        assert!(!wires.is_empty() && wires.iter().all(|w| w.layer == 1));
        let end = wires
            .iter()
            .flat_map(|w| [w.start, w.end])
            .find(|p| (p[0] == 140 || p[0] == 180) && p[1] < 200 && (p[1] - 20) % 40 == 0)
            .expect("the escape ends on a track node below the block edge");
        assert!(end[1] <= 180);
        // Every wire is clear of the block and the union with the pin has no
        // uncovered gap: the full same-net rule check accepts it.
        let pin = rect(145, 200, 175, 270);
        let mut metal = vec![pin];
        for w in wires {
            metal.push(wire_rect(w, 20).unwrap());
        }
        let mut work = 0usize;
        for (i, r) in metal.iter().enumerate() {
            let others: Vec<Rect> = metal
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, r)| *r)
                .collect();
            assert!(route_rules::local_ok(*r, &others, 20, &mut work, 1_000_000).unwrap());
        }
        // Deterministic.
        assert_eq!(
            access_only(&off_track_block_pin(true), false, false)
                .0
                .unwrap(),
            aware
        );
    }

    fn crossing_nets() -> RouteInput {
        let mut t = Vec::new();
        // A four-sink net, two crossing two-pin nets and a three-pin net.
        let pins: [&[(i64, i64)]; 4] = [
            &[(100, 500), (900, 520), (300, 900), (700, 100), (500, 500)],
            &[(100, 100), (900, 900)],
            &[(100, 900), (900, 100)],
            &[(500, 100), (500, 900), (200, 300)],
        ];
        let mut pin = 0;
        for (net, points) in pins.iter().enumerate() {
            for (k, &(x, y)) in points.iter().enumerate() {
                t.push(terminal(
                    pin,
                    net as u32,
                    k == 0,
                    rect(x - 10, y - 10, x + 10, y + 10),
                ));
                pin += 1;
            }
        }
        input(t, Vec::new())
    }

    #[test]
    fn dense_net_priority_requires_multiple_dense_cells_and_one_high_load() {
        let loads = [32, 32, 39, 40, 30];
        assert_eq!(dense_net_priority([0, 1, 2], &loads, 32), 0);
        assert_eq!(dense_net_priority([3, 3, 3], &loads, 32), 0);
        assert_eq!(dense_net_priority([1, 3, 4], &loads, 32), 102);
    }

    #[test]
    fn default_quality_controls_reproduce_the_legacy_route() {
        let legacy = crossing_nets();
        let mut defaulted = crossing_nets();
        defaulted.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor::default());
        let a = route_cpu_ref(&legacy, &limits()).unwrap();
        let b = route_cpu_ref(&defaulted, &limits()).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        assert_eq!(a.access, b.access);
        assert_eq!(a.patches, b.patches);
    }

    #[test]
    fn quality_controls_route_validly_and_deterministically() {
        let mut design = crossing_nets();
        design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            prim_order: true,
            release_portals: true,
            drop_portals: true,
            net_aware_access: true,
            short_net_access: false,
            path_aware_access: true,
            layer_cost_milli: vec![1000, 1000, 1300, 1000, 1000],
            via_cost_milli: vec![1000, 1000, 1500, 1000, 1000],
            bend_cost: 40,
            small_net_terminals: 3,
            small_net_weight: 1,
            dense_net_order: true,
            notch_bridge: true,
            strict_wide_cycles: true,
            atomic_eager_repair: false,
            via_reduction: None,
            dedupe_vias: true,
            straighten: Some(crate::routing::Straighten {
                passes: 2,
                turn_at_ends: false,
                reroute: Some(crate::routing::StraightenReroute {
                    bend_cost: 40,
                    max_terminals: 8,
                    net_expansions: 100_000,
                    weight: 1,
                }),
                neighbors: None,
                escape_jogs: false,
            }),
        });
        let a = route_cpu_ref(&design, &limits()).unwrap();
        let b = route_cpu_ref(&design, &limits()).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        assert_eq!(a.access, b.access);
        assert_eq!(a.nets, vec![0, 1, 2, 3]);
        crate::routing::validate(&design, &a, &limits()).unwrap();
        // Out-of-range controls are rejected before routing.
        for bad in [
            crate::routing::RouteQor {
                layer_cost_milli: vec![999, 1000, 1000, 1000, 1000],
                ..Default::default()
            },
            crate::routing::RouteQor {
                via_cost_milli: vec![1000; 4],
                ..Default::default()
            },
            crate::routing::RouteQor {
                small_net_terminals: 4,
                ..Default::default()
            },
            crate::routing::RouteQor {
                small_net_terminals: 4,
                small_net_weight: 17,
                ..Default::default()
            },
        ] {
            let mut d = crossing_nets();
            d.tracks.as_mut().unwrap().qor = Some(bad);
            assert!(route_cpu_ref(&d, &limits()).is_err());
        }
    }

    /// One two-pin net, signal routing on M2 (V) and M3 (H) only, whose M2
    /// escapes sit five tracks apart: the normal prices (via 80, wrong way
    /// 4) join them over M3 with two routed vias; an M2 wrong-way jog has
    /// the same length and no routed via.
    fn offset_pair() -> RouteInput {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 490, 110, 510)),
                terminal(1, 0, false, rect(290, 890, 310, 910)),
            ],
            Vec::new(),
        );
        design.tracks.as_mut().unwrap().routing_layers = Some([1, 2]);
        design
    }
    fn via_reduction(via_milli: u32, wrong_way_factor: u64) -> crate::routing::ViaReduction {
        crate::routing::ViaReduction {
            passes: 2,
            via_milli,
            wrong_way_factor,
            max_terminals: 8,
            length_per_via: 0,
            net_expansions: 100_000,
            weight: 1,
            margin: None,
            min_vias: 1,
            max_connection_length: None,
            keep_pieces: false,
        }
    }
    fn with_reduction(
        mut design: RouteInput,
        reduction: Option<crate::routing::ViaReduction>,
    ) -> RouteInput {
        design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            via_reduction: reduction,
            ..Default::default()
        });
        design
    }
    fn route_length_of(routes: &Routes) -> u64 {
        routes
            .wires
            .iter()
            .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
            .sum()
    }

    #[test]
    fn via_reduction_trades_routed_vias_for_a_wrong_way_jog() {
        let legacy = route_cpu_ref(&offset_pair(), &limits()).unwrap();
        let reduced_design = with_reduction(offset_pair(), Some(via_reduction(16_000, 1)));
        let reduced = route_cpu_ref(&reduced_design, &limits()).unwrap();
        crate::routing::validate(&reduced_design, &reduced, &limits()).unwrap();
        // Escape vias are fixed; only routed vias can go.
        assert!(
            reduced.vias.len() < legacy.vias.len(),
            "legacy {:?} reduced {:?}",
            legacy.vias,
            reduced.vias
        );
        assert!(route_length_of(&reduced) <= route_length_of(&legacy));
        let again = route_cpu_ref(&reduced_design, &limits()).unwrap();
        assert_eq!(reduced.wires, again.wires);
        assert_eq!(reduced.vias, again.vias);
        assert_eq!(reduced.patches, again.patches);
    }

    #[test]
    fn via_reduction_with_keep_pieces_never_adds_wire_pieces() {
        // The output's wires are runs split at every junction (DEF pieces).
        let legacy = route_cpu_ref(&offset_pair(), &limits()).unwrap();
        let plain_design = with_reduction(offset_pair(), Some(via_reduction(16_000, 1)));
        let plain = route_cpu_ref(&plain_design, &limits()).unwrap();
        let keep_design = with_reduction(
            offset_pair(),
            Some(crate::routing::ViaReduction {
                keep_pieces: true,
                ..via_reduction(16_000, 1)
            }),
        );
        let keep = route_cpu_ref(&keep_design, &limits()).unwrap();
        crate::routing::validate(&keep_design, &keep, &limits()).unwrap();
        assert!(keep.wires.len() <= legacy.wires.len(), "{keep:?}");
        assert!(keep.vias.len() <= legacy.vias.len());
        assert!(keep.vias.len() >= plain.vias.len());
        assert!(route_length_of(&keep) <= route_length_of(&legacy));
        let again = route_cpu_ref(&keep_design, &limits()).unwrap();
        assert_eq!((keep.wires, keep.vias), (again.wires, again.vias));
    }

    #[test]
    fn via_reduction_keeps_routes_it_cannot_improve_unchanged() {
        // Normal prices: the admissible re-route finds no route with fewer
        // vias, so every old route (and its index shapes) is restored.
        for fixture in [offset_pair as fn() -> RouteInput, crossing_nets] {
            let legacy = route_cpu_ref(&fixture(), &limits()).unwrap();
            let same = with_reduction(fixture(), Some(via_reduction(1000, 0)));
            let kept = route_cpu_ref(&same, &limits()).unwrap();
            assert_eq!(legacy.wires, kept.wires);
            assert_eq!(legacy.vias, kept.vias);
            assert_eq!(legacy.access, kept.access);
            assert_eq!(legacy.patches, kept.patches);
        }
        // A connection-length filter below the net's length admits no
        // candidate, even with the prices that would remove its vias.
        let legacy = route_cpu_ref(&offset_pair(), &limits()).unwrap();
        let filtered = with_reduction(
            offset_pair(),
            Some(crate::routing::ViaReduction {
                max_connection_length: Some(1),
                ..via_reduction(16_000, 1)
            }),
        );
        let kept = route_cpu_ref(&filtered, &limits()).unwrap();
        assert_eq!(legacy.wires, kept.wires);
        assert_eq!(legacy.vias, kept.vias);
        // `None` is the legacy route; the default controls leave it off.
        assert_eq!(crate::routing::RouteQor::default().via_reduction, None);
        assert!(!crate::routing::RouteQor::default().strict_wide_cycles);
    }

    #[test]
    fn via_reduction_on_crossing_nets_is_valid_deterministic_and_never_adds_vias() {
        let legacy = route_cpu_ref(&crossing_nets(), &limits()).unwrap();
        let design = with_reduction(crossing_nets(), Some(via_reduction(8000, 2)));
        let a = route_cpu_ref(&design, &limits()).unwrap();
        let b = route_cpu_ref(&design, &limits()).unwrap();
        crate::routing::validate(&design, &a, &limits()).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        assert_eq!(a.patches, b.patches);
        assert_eq!(a.nets, legacy.nets);
        assert!(a.vias.len() <= legacy.vias.len());
    }

    /// Two Via1 variants of one layer pair: `XY` has its M1 pad along x and
    /// its M2 pad along y, `YY` both pads along y (the Ibex `Via1_XY_so` /
    /// `Via1_YY_so` shape classes at fixture scale).
    fn variant_input() -> RouteInput {
        let mut design = input(Vec::new(), Vec::new());
        let variant = |name: &str, m1: Rect| RouteVia {
            name: name.into(),
            lower: 0,
            upper: 1,
            shapes: vec![
                LayerRect { layer: 0, rect: m1 },
                LayerRect {
                    layer: 3,
                    rect: rect(-5, -5, 5, 5),
                },
                LayerRect {
                    layer: 1,
                    rect: rect(-10, -15, 10, 15),
                },
            ],
        };
        design.vias = vec![
            variant("V12_YY", rect(-10, -15, 10, 15)),
            variant("V12_XY", rect(-15, -10, 15, 10)),
            via("V23", 1, 4, 2),
        ];
        design
    }

    #[test]
    fn coincident_vias_of_one_layer_pair_keep_the_variant_along_the_wires() {
        let design = variant_input();
        let via = |kind: u32, at: [i64; 2]| Via { net: 5, kind, at };
        let wire = |layer: u32, start: [i64; 2], end: [i64; 2]| Wire {
            net: 5,
            layer,
            start,
            end,
        };
        // The Ibex pattern: M1 runs on both sides of the point, an M2 stub
        // ending there, both variants at the point; elsewhere one V23 and a
        // lone V12 that must stay.
        let vias = [
            via(0, [100, 100]),
            via(1, [100, 100]),
            via(2, [100, 100]),
            via(0, [300, 100]),
        ];
        let wires = [
            wire(0, [60, 100], [100, 100]),
            wire(0, [100, 100], [180, 100]),
            wire(1, [100, 40], [100, 100]),
        ];
        let wire_refs: Vec<&Wire> = wires.iter().collect();
        let mut refs: Vec<&Via> = vias.iter().collect();
        let mut work = 0;
        let dropped =
            dedupe_coincident_vias(&design, &mut refs, &wire_refs, &mut work, usize::MAX).unwrap();
        assert_eq!(dropped, 1);
        assert!(work > 0);
        let kept: Vec<(u32, [i64; 2])> = refs.iter().map(|v| (v.kind, v.at)).collect();
        assert_eq!(
            kept,
            vec![(1, [100, 100]), (2, [100, 100]), (0, [300, 100])]
        );
        // Wires that agree with no variant (M1 along y): the lowest kind.
        let wires = [
            wire(0, [100, 60], [100, 100]),
            wire(0, [100, 100], [140, 100]),
        ];
        let wire_refs: Vec<&Wire> = wires.iter().collect();
        let mut refs: Vec<&Via> = vias[..2].iter().collect();
        assert_eq!(
            dedupe_coincident_vias(&design, &mut refs, &wire_refs, &mut work, usize::MAX).unwrap(),
            1
        );
        assert_eq!(refs[0].kind, 0);
        // A conflict between different nets must remain visible to DRC.
        let other = Via { net: 6, ..vias[0] };
        let mut refs = vec![&vias[0], &other];
        assert_eq!(
            dedupe_coincident_vias(&design, &mut refs, &wire_refs, &mut work, usize::MAX).unwrap(),
            0
        );
        assert_eq!(refs.len(), 2);
        // The work is charged against the comparison budget.
        let mut refs: Vec<&Via> = vias.iter().collect();
        let mut work = 0;
        assert!(dedupe_coincident_vias(&design, &mut refs, &wire_refs, &mut work, 1).is_err());
    }

    #[test]
    fn coincident_via_dedupe_is_off_by_default_and_never_changes_a_clean_route() {
        // Every route of the crossing fixture is the same with and without the
        // dedupe (it holds no coincident pair), and the control serializes to
        // nothing when off.
        let legacy = crossing_nets();
        let mut on = crossing_nets();
        on.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            dedupe_vias: true,
            ..Default::default()
        });
        let a = route_cpu_ref(&legacy, &limits()).unwrap();
        let b = route_cpu_ref(&on, &limits()).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        assert_eq!(a.patches, b.patches);
        assert_eq!(
            serde_json::to_string(&crate::routing::RouteQor::default()).unwrap(),
            "{}"
        );
    }

    /// Straighten a five-run M2 staircase of a two-pin net (written into the
    /// router as negotiated repair can leave one) with an optional fixed
    /// M2 blockage of another net; returns the routed net's wires and vias
    /// after the pass, its tally and the validated output.
    fn straighten_staircase(
        blockers: &[Rect],
        turn_at_ends: bool,
    ) -> (Vec<Wire>, Vec<Via>, straighten::StraightenTally, Routes) {
        straighten_staircase_with(blockers, turn_at_ends, None)
    }
    fn straighten_staircase_with(
        blockers: &[Rect],
        turn_at_ends: bool,
        reroute: Option<crate::routing::StraightenReroute>,
    ) -> (Vec<Wire>, Vec<Via>, straighten::StraightenTally, Routes) {
        straighten_staircase_case(&StaircaseCase {
            blockers,
            turn_at_ends,
            reroute,
            ..StaircaseCase::default()
        })
    }
    /// Options of the staircase fixture: other-net M2 blockages, the
    /// straightening controls, an M2 wide-spacing rule, and an ECO prior
    /// for the net (`Some(true)`: its current geometry, `Some(false)`:
    /// other geometry).
    #[derive(Default)]
    struct StaircaseCase<'b> {
        blockers: &'b [Rect],
        turn_at_ends: bool,
        reroute: Option<crate::routing::StraightenReroute>,
        wide: Option<crate::routing::WideSpacing>,
        prior: Option<bool>,
    }
    fn straighten_staircase_case(
        case: &StaircaseCase<'_>,
    ) -> (Vec<Wire>, Vec<Via>, straighten::StraightenTally, Routes) {
        let obstacles = case
            .blockers
            .iter()
            .map(|&rect| Blockage {
                layer: 1,
                rect,
                net: Some(9),
            })
            .collect();
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(650, 610, 670, 630)),
            ],
            obstacles,
        );
        design.layers[1].wide_spacing = case.wide;
        let cfg = crate::routing::Straighten {
            passes: 2,
            turn_at_ends: case.turn_at_ends,
            reroute: case.reroute.clone(),
            neighbors: None,
            escape_jogs: false,
        };
        {
            let plan = design.tracks.as_mut().unwrap();
            plan.routing_layers = Some([1, 1]);
            plan.wrong_way_factor = 1;
            plan.qor = Some(crate::routing::RouteQor {
                straighten: Some(cfg.clone()),
                ..Default::default()
            });
        }
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let terminals: Vec<&Terminal> = design.terminals.iter().collect();
        let mut plans = router.reserve(&terminals).unwrap();
        let a = router.graph.point(plans[&0].top).1;
        let b = router.graph.point(plans[&1].top).1;
        assert_eq!(
            (a, b),
            ([100, 100], [660, 620]),
            "escape tops of the fixture"
        );
        let points = [a, [100, 260], [380, 260], [380, 460], [660, 460], b];
        let mut route = NetRoute::default();
        for p in points.windows(2) {
            let w = Wire {
                net: 0,
                layer: 1,
                start: p[0],
                end: p[1],
            };
            let rect = router.edge_rect(1, w.start, w.end, 0).unwrap();
            route.shapes.push(
                router
                    .spatial
                    .add_routed(Blockage {
                        layer: 1,
                        rect,
                        net: Some(0),
                    })
                    .unwrap(),
            );
            route.wires.push(w);
        }
        let old_length = route_length(&route);
        let prior = case.prior.map(|same| PriorRoutes {
            access: HashMap::new(),
            preserve_escape_pins: BTreeSet::new(),
            escape_cache: None,
            nets: BTreeMap::from([(
                0,
                if same {
                    (route.wires.clone(), route.vias.clone())
                } else {
                    (route.wires[..1].to_vec(), Vec::new())
                },
            )]),
        });
        let mut retained = route.segments();
        let mut routed = BTreeMap::from([(0, route)]);
        let groups = BTreeMap::from([(0, terminals)]);
        let guides = BTreeMap::from([(0, (0..router.cells.len() as u32).collect::<Vec<_>>())]);
        straighten::straighten(
            &mut router,
            &cfg,
            &groups,
            &mut plans,
            straighten::Region {
                guides: &guides,
                demoted: &BTreeMap::new(),
            },
            &mut routed,
            &mut retained,
            prior.as_ref(),
            std::time::Instant::now(),
        )
        .unwrap();
        let tally = straighten::TALLY.with(|t| t.get()).unwrap();
        let route = &routed[&0];
        assert_eq!(retained, route.segments());
        assert!(route_length(route) <= old_length);
        assert!(route.vias.is_empty(), "the pass never adds a via");
        let via_layers: Vec<(u32, u32)> = design.vias.iter().map(|v| (v.lower, v.upper)).collect();
        let mut out = assemble(
            &router,
            &groups,
            &plans,
            &routed,
            &design,
            &limits,
            &via_layers,
            &mut 0,
        )
        .unwrap();
        crate::routing::cleanup_report(&design, &mut out, &limits).unwrap();
        out.stats.wire_length_dbu = out
            .wires
            .iter()
            .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
            .sum();
        validate(&design, &out, &limits).unwrap();
        (route.wires.clone(), route.vias.clone(), tally, out)
    }

    /// Net 0's staircase between the escape tops (100, 100) and (660, 620),
    /// walled in: fixed metal of net 9 refuses every candidate whose last
    /// leg runs up x 660 below row 440, and net 5's routed detour (pins at
    /// (220, 300) and (300, 300), routed up to row 700 and back) every
    /// candidate row from 300 to 700. With `neighbors` (`moves`), returns
    /// net 0's and net 5's routes, the tally and the validated output.
    fn walled_staircase(
        moves: Option<crate::routing::StraightenNeighbors>,
    ) -> (Vec<Wire>, Vec<Wire>, straighten::StraightenTally, Routes) {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(650, 610, 670, 630)),
                terminal(2, 5, true, rect(210, 290, 230, 310)),
                terminal(3, 5, false, rect(290, 290, 310, 310)),
            ],
            vec![Blockage {
                layer: 1,
                rect: rect(410, 120, 640, 420),
                net: Some(9),
            }],
        );
        let cfg = crate::routing::Straighten {
            passes: 2,
            turn_at_ends: false,
            reroute: None,
            neighbors: moves,
            escape_jogs: false,
        };
        {
            let plan = design.tracks.as_mut().unwrap();
            plan.routing_layers = Some([1, 1]);
            plan.wrong_way_factor = 1;
            plan.qor = Some(crate::routing::RouteQor {
                straighten: Some(cfg.clone()),
                ..Default::default()
            });
        }
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let terminals: Vec<&Terminal> = design.terminals.iter().collect();
        let mut plans = router.reserve(&terminals).unwrap();
        let tops: Vec<[i64; 2]> = (0..4)
            .map(|p| router.graph.point(plans[&p].top).1)
            .collect();
        assert_eq!(
            tops,
            vec![[100, 100], [660, 620], [220, 300], [300, 300]],
            "escape tops of the fixture"
        );
        let mut retained = 0usize;
        let mut routed = BTreeMap::new();
        for (net, points) in [
            (
                0u32,
                &[
                    [100, 100],
                    [100, 260],
                    [380, 260],
                    [380, 460],
                    [660, 460],
                    [660, 620],
                ][..],
            ),
            (5, &[[220, 300], [220, 700], [300, 700], [300, 300]][..]),
        ] {
            let mut route = NetRoute::default();
            for p in points.windows(2) {
                let w = Wire {
                    net,
                    layer: 1,
                    start: p[0],
                    end: p[1],
                };
                let rect = router.edge_rect(1, w.start, w.end, net).unwrap();
                route.shapes.push(
                    router
                        .spatial
                        .add_routed(Blockage {
                            layer: 1,
                            rect,
                            net: Some(net),
                        })
                        .unwrap(),
                );
                route.wires.push(w);
            }
            retained += route.segments();
            routed.insert(net, route);
        }
        let groups = BTreeMap::from([(0, terminals[..2].to_vec()), (5, terminals[2..].to_vec())]);
        let all: Vec<u32> = (0..router.cells.len() as u32).collect();
        let guides = BTreeMap::from([(0, all.clone()), (5, all)]);
        straighten::straighten(
            &mut router,
            &cfg,
            &groups,
            &mut plans,
            straighten::Region {
                guides: &guides,
                demoted: &BTreeMap::new(),
            },
            &mut routed,
            &mut retained,
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        let tally = straighten::TALLY.with(|t| t.get()).unwrap();
        assert_eq!(
            retained,
            routed.values().map(NetRoute::segments).sum::<usize>()
        );
        let via_layers: Vec<(u32, u32)> = design.vias.iter().map(|v| (v.lower, v.upper)).collect();
        let mut out = assemble(
            &router,
            &groups,
            &plans,
            &routed,
            &design,
            &limits,
            &via_layers,
            &mut 0,
        )
        .unwrap();
        crate::routing::cleanup_report(&design, &mut out, &limits).unwrap();
        out.stats.wire_length_dbu = out
            .wires
            .iter()
            .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
            .sum();
        validate(&design, &out, &limits).unwrap();
        (
            routed[&0].wires.clone(),
            routed[&5].wires.clone(),
            tally,
            out,
        )
    }

    /// Two pins of net 0 on M1 escaping to M2 with AREA (each escape has a
    /// stub of its own along M2), and a fabricated route that leaves pin
    /// 0's escape top with a jog to the next track and then runs up that
    /// track to pin 1's top. With `escape_jogs` when `on`: returns pin 0's
    /// access-layer plan wires, net 0's route, the tally and the validated
    /// output.
    fn escape_jog_case(on: bool) -> (Vec<Wire>, Vec<Wire>, straighten::StraightenTally, Routes) {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(130, 690, 150, 710)),
            ],
            Vec::new(),
        );
        design.layers[1].min_area = Some(1600);
        let cfg = crate::routing::Straighten {
            passes: 1,
            turn_at_ends: false,
            reroute: None,
            neighbors: None,
            escape_jogs: on,
        };
        {
            let plan = design.tracks.as_mut().unwrap();
            plan.routing_layers = Some([1, 1]);
            plan.wrong_way_factor = 1;
            plan.area_stacks = true;
            plan.qor = Some(crate::routing::RouteQor {
                straighten: Some(cfg.clone()),
                ..Default::default()
            });
        }
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let terminals: Vec<&Terminal> = design.terminals.iter().collect();
        let mut plans = router.reserve(&terminals).unwrap();
        let t0 = router.graph.point(plans[&0].top).1;
        let t1 = router.graph.point(plans[&1].top).1;
        // Both stubs run down M2 from their vias (AREA), so the route turns
        // back past pin 0's via.
        assert_eq!(
            (t0, t1),
            ([100, 20], [140, 620]),
            "escape tops of the fixture"
        );
        let points = [t0, [140, t0[1]], t1];
        let mut route = NetRoute::default();
        for p in points.windows(2) {
            let w = Wire {
                net: 0,
                layer: 1,
                start: p[0],
                end: p[1],
            };
            let rect = router.edge_rect(1, w.start, w.end, 0).unwrap();
            route.shapes.push(
                router
                    .spatial
                    .add_routed(Blockage {
                        layer: 1,
                        rect,
                        net: Some(0),
                    })
                    .unwrap(),
            );
            route.wires.push(w);
        }
        let mut retained = route.segments();
        let mut routed = BTreeMap::from([(0, route)]);
        let groups = BTreeMap::from([(0, terminals)]);
        let guides = BTreeMap::from([(0, (0..router.cells.len() as u32).collect::<Vec<_>>())]);
        straighten::straighten(
            &mut router,
            &cfg,
            &groups,
            &mut plans,
            straighten::Region {
                guides: &guides,
                demoted: &BTreeMap::new(),
            },
            &mut routed,
            &mut retained,
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        let tally = straighten::TALLY.with(|t| t.get()).unwrap();
        assert_eq!(retained, routed[&0].segments());
        let via_layers: Vec<(u32, u32)> = design.vias.iter().map(|v| (v.lower, v.upper)).collect();
        let mut out = assemble(
            &router,
            &groups,
            &plans,
            &routed,
            &design,
            &limits,
            &via_layers,
            &mut 0,
        )
        .unwrap();
        crate::routing::cleanup_report(&design, &mut out, &limits).unwrap();
        out.stats.wire_length_dbu = out
            .wires
            .iter()
            .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
            .sum();
        validate(&design, &out, &limits).unwrap();
        let m2: Vec<Wire> = plans[&0]
            .wires
            .iter()
            .filter(|w| w.layer == 1)
            .cloned()
            .collect();
        (m2, routed[&0].wires.clone(), tally, out)
    }

    #[test]
    fn escape_jogs_move_the_turn_at_an_escape_top_to_its_via() {
        let (stub, route, tally, before) = escape_jog_case(false);
        assert!(
            stub.iter().all(|w| w.start[0] == 100 && w.end[0] == 100),
            "{stub:?}"
        );
        assert_eq!(route.len(), 2);
        assert_eq!((tally.jogs, tally.jogs_kept), (0, 0));
        let (stub, route, tally, after) = escape_jog_case(true);
        // The escape now jogs at its via (row 100) and keeps its 80 DBU of
        // stub along track 140 toward the route, which keeps the rest of its
        // run up track 140.
        let legs: Vec<_> = stub.iter().map(|w| (w.start, w.end)).collect();
        assert_eq!(
            legs,
            vec![([100, 100], [140, 100]), ([140, 100], [140, 180])],
            "{legs:?}"
        );
        assert_eq!(
            route.iter().map(|w| (w.start, w.end)).collect::<Vec<_>>(),
            vec![([140, 180], [140, 620])]
        );
        assert_eq!((tally.jogs, tally.jogs_kept), (1, 1));
        // One M2 piece fewer in the output, twice the stub less wire, the
        // same vias.
        let pieces = |o: &Routes| o.wires.iter().filter(|w| w.layer == 1).count();
        assert_eq!(pieces(&after) + 1, pieces(&before));
        assert_eq!(
            after.stats.wire_length_dbu + 160,
            before.stats.wire_length_dbu
        );
        assert_eq!(after.vias, before.vias);
        // Deterministic.
        let (again, route2, _, out2) = escape_jog_case(true);
        assert_eq!((again, route2), (stub, route));
        assert_eq!(out2.wires, after.wires);
    }

    #[test]
    fn straightening_moves_the_net_that_walls_a_staircase_in() {
        // Without moves the staircase stays: every candidate is refused.
        let (net0, net5, tally, _) = walled_staircase(None);
        assert_eq!((net0.len(), net5.len()), (5, 3));
        assert_eq!((tally.kept, tally.moves), (0, 0), "{tally:?}");
        // With moves: net 5 is ripped up, net 0 takes the Z on row 460 and
        // net 5 routes straight between its tops; fewer pieces, no more
        // wire, both validated.
        let moves = crate::routing::StraightenNeighbors {
            max_victims: 2,
            max_terminals: 8,
            net_expansions: 100_000,
            length_per_piece: 0,
            passes: 1,
        };
        let (net0, net5, tally, out) = walled_staircase(Some(moves.clone()));
        let mut runs: Vec<_> = net0.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert_eq!(
            runs,
            vec![
                ([100, 100], [100, 460]),
                ([100, 460], [660, 460]),
                ([660, 460], [660, 620]),
            ]
        );
        assert_eq!(net5.len(), 1, "{net5:?}");
        // Pieces: net 0's five runs and net 5's three become three and one.
        assert_eq!(
            (tally.moves, tally.moves_kept, tally.move_pieces),
            (1, 1, 4),
            "{tally:?}"
        );
        // Deterministic.
        let (again0, again5, _, out2) = walled_staircase(Some(moves.clone()));
        assert_eq!((again0, again5), (net0, net5));
        assert_eq!(out.wires, out2.wires);
        // Out-of-range controls are refused.
        for bad in [
            crate::routing::StraightenNeighbors {
                max_victims: 0,
                ..moves.clone()
            },
            crate::routing::StraightenNeighbors {
                max_terminals: 1,
                ..moves.clone()
            },
            crate::routing::StraightenNeighbors {
                net_expansions: 0,
                ..moves.clone()
            },
            crate::routing::StraightenNeighbors {
                passes: 5,
                ..moves.clone()
            },
        ] {
            let qor = crate::routing::RouteQor {
                straighten: Some(crate::routing::Straighten {
                    passes: 1,
                    turn_at_ends: false,
                    reroute: None,
                    neighbors: Some(bad.clone()),
                    escape_jogs: false,
                }),
                ..Default::default()
            };
            assert!(qor.validate(5).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn straightening_turns_a_staircase_into_a_z_on_its_own_corner_row() {
        let (wires, vias, tally, out) = straighten_staircase(&[], false);
        let mut runs: Vec<_> = wires.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert_eq!(
            runs,
            vec![
                ([100, 100], [100, 260]),
                ([100, 260], [660, 260]),
                ([660, 260], [660, 620]),
            ]
        );
        assert!(vias.is_empty());
        assert_eq!(
            (
                tally.chains,
                tally.kept,
                tally.nets,
                tally.runs_removed,
                tally.length_removed
            ),
            (2, 1, 1, 2, 0),
            "the second pass sees the Z as a chain without a shorter candidate"
        );
        // Turning at the ends: the L that keeps the driver end's axis.
        let (turned, _, tally, _) = straighten_staircase(&[], true);
        let mut runs: Vec<_> = turned.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert_eq!(
            runs,
            vec![([100, 100], [100, 620]), ([100, 620], [660, 620])]
        );
        assert_eq!((tally.kept, tally.runs_removed), (1, 3));
        // Deterministic.
        let (again, _, _, out2) = straighten_staircase(&[], false);
        assert_eq!(again, wires);
        assert_eq!(out.wires, out2.wires);
        assert_eq!(out.vias, out2.vias);
        assert_eq!(out.patches, out2.patches);
    }

    #[test]
    fn straightening_reroute_replaces_a_staircase_by_a_bend_priced_search() {
        // The bend-priced re-route rips the staircase up and searches again
        // (M2 only, so no via can appear): the L has fewer runs at the same
        // length and is kept before any geometric rewrite is needed.
        let reroute = crate::routing::StraightenReroute {
            bend_cost: 40,
            max_terminals: 8,
            net_expansions: 100_000,
            weight: 1,
        };
        let (wires, vias, tally, out) =
            straighten_staircase_with(&[], false, Some(reroute.clone()));
        assert!(vias.is_empty());
        assert_eq!(wires.len(), 2, "{wires:?}");
        assert_eq!(
            (tally.rerouted, tally.reroute_kept, tally.reroute_runs),
            (1, 1, 3)
        );
        assert_eq!(tally.kept, 0, "nothing left for the rewrites");
        assert!(out.wires.iter().all(|w| w.net == 0));
        // A re-route capped at one expansion keeps the staircase, which the
        // rewrites then turn into the Z.
        let (wires, _, tally, _) = straighten_staircase_with(
            &[],
            false,
            Some(crate::routing::StraightenReroute {
                net_expansions: 1,
                ..reroute
            }),
        );
        assert_eq!(
            (tally.rerouted, tally.reroute_kept, tally.reroute_limited),
            (1, 0, 1)
        );
        assert_eq!((wires.len(), tally.kept), (3, 1));
    }

    #[test]
    fn straightening_chains_stop_at_junctions_and_skip_runs_that_meet_escapes_inside() {
        let design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(650, 450, 670, 470)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let wire = |a: [i64; 2], b: [i64; 2]| Wire {
            net: 0,
            layer: 1,
            start: a,
            end: b,
        };
        // V H V H between two vias, then a stub past the second via.
        let wires = vec![
            wire([100, 100], [100, 260]),
            wire([100, 260], [380, 260]),
            wire([380, 260], [380, 460]),
            wire([380, 460], [660, 460]),
            wire([660, 460], [700, 460]),
        ];
        let vias = vec![
            Via {
                net: 0,
                kind: 0,
                at: [100, 100],
            },
            Via {
                net: 0,
                kind: 0,
                at: [660, 460],
            },
        ];
        let none = straighten::Fixed {
            plan_wires: Vec::new(),
            plan_vias: Vec::new(),
            access: Vec::new(),
            pins: Vec::new(),
        };
        let chains = router.chains(&wires, &vias, &none).unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].wires, vec![0, 1, 2, 3]);
        assert_eq!(chains[0].points.first(), Some(&[100, 100]));
        assert_eq!(chains[0].points.last(), Some(&[660, 460]));
        // An escape wire ending inside the second run joins the net there
        // (the run is not split at it): that chain is left alone.
        let escape = wire([240, 100], [240, 260]);
        let pinned = straighten::Fixed {
            plan_wires: vec![&escape],
            ..none
        };
        assert!(router.chains(&wires, &vias, &pinned).unwrap().is_empty());
        // Ending at a corner instead makes the corner a junction: the chain
        // then starts there.
        let at_corner = wire([100, 260], [40, 260]);
        let split = straighten::Fixed {
            plan_wires: vec![&at_corner],
            plan_vias: Vec::new(),
            access: Vec::new(),
            pins: Vec::new(),
        };
        let chains = router.chains(&wires, &vias, &split).unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].wires, vec![1, 2, 3]);
    }

    #[test]
    fn straightening_skips_a_candidate_another_nets_metal_blocks() {
        // Net 9's fixed M2 metal on the first candidate's middle row (y 260):
        // the second candidate (row 460) is taken; the old staircase is clear.
        let (wires, _, tally, out) = straighten_staircase(&[rect(530, 250, 550, 270)], false);
        let mut runs: Vec<_> = wires.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert_eq!(
            runs,
            vec![
                ([100, 100], [100, 460]),
                ([100, 460], [660, 460]),
                ([660, 460], [660, 620]),
            ]
        );
        assert_eq!((tally.kept, tally.blocked), (1, 1));
        assert!(out.wires.iter().all(|w| w.net == 0));
        // Both corner rows blocked: the minimum-bend search finds the Z on
        // another stop row clear of the blockage.
        let blocker = rect(530, 250, 550, 470);
        let (wires, _, tally, out) = straighten_staircase(&[blocker], false);
        assert_eq!(wires.len(), 3);
        // The second pass sees the Z (three runs, both ends along y): no
        // shorter path exists, so it is not searched again.
        assert_eq!(
            (tally.kept, tally.blocked, tally.searched, tally.found),
            (1, 2, 1, 1)
        );
        assert!(wires.iter().all(|w| {
            let r = wire_rect(w, 20).unwrap();
            r.ux + 20 <= blocker.lx
                || r.lx >= blocker.ux + 20
                || r.uy + 20 <= blocker.ly
                || r.ly >= blocker.uy + 20
        }));
        assert!(out.wires.iter().all(|w| w.net == 0));
        // Metal above-left and below-right of the staircase (each 40 DBU from
        // it): every monotone path that keeps both end axes has five runs, so
        // the staircase stays.
        let walls = [rect(150, 310, 330, 640), rect(430, 80, 610, 410)];
        let (wires, _, tally, _) = straighten_staircase(&walls, false);
        assert_eq!(wires.len(), 5);
        assert_eq!((tally.kept, tally.found), (0, 1));
    }

    #[test]
    fn straightening_refuses_a_candidate_inside_wide_metal_spacing() {
        // Net 9's block (200 x 90, wide at 60) lies 30 DBU above the first Z
        // candidate's middle row (y 260): clear at the 20 DBU spacing, but
        // inside the 40 DBU wide spacing over a 200 DBU parallel run (at least
        // 100). The staircase itself keeps 30 DBU to it over a 90 DBU run, so
        // it is legal; the Z on the other corner row (y 460) is taken.
        let block = rect(420, 300, 620, 390);
        let wide = crate::routing::WideSpacing {
            width: 60,
            parallel_run: 100,
            spacing: 40,
        };
        let (wires, _, tally, out) = straighten_staircase_case(&StaircaseCase {
            blockers: &[block],
            wide: Some(wide),
            ..StaircaseCase::default()
        });
        let mut runs: Vec<_> = wires.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert_eq!(
            runs,
            vec![
                ([100, 100], [100, 460]),
                ([100, 460], [660, 460]),
                ([660, 460], [660, 620]),
            ]
        );
        assert!(tally.wide >= 1, "{tally:?}");
        assert_eq!(tally.kept, 1, "{tally:?}");
        assert!(out.wires.iter().all(|w| w.net == 0));
        // Control: without the wide rule the same block leaves row 260 legal.
        let (wires, _, tally, _) = straighten_staircase(&[block], false);
        let mut runs: Vec<_> = wires.iter().map(|w| (w.start, w.end)).collect();
        runs.sort_unstable();
        assert!(runs.contains(&([100, 260], [660, 260])), "{runs:?}");
        assert_eq!((tally.wide, tally.kept), (0, 1));
    }

    #[test]
    fn straightening_in_an_eco_route_leaves_nets_that_keep_their_prior_geometry() {
        let reroute = crate::routing::StraightenReroute {
            bend_cost: 40,
            max_terminals: 8,
            net_expansions: 100_000,
            weight: 1,
        };
        // The net still holds its prior geometry: neither the re-route nor
        // the rewrites touch it.
        let (wires, vias, tally, _) = straighten_staircase_case(&StaircaseCase {
            reroute: Some(reroute.clone()),
            prior: Some(true),
            ..StaircaseCase::default()
        });
        assert_eq!(wires.len(), 5, "{wires:?}");
        assert!(vias.is_empty());
        assert_eq!(
            (tally.rerouted, tally.chains, tally.kept, tally.skipped),
            (0, 0, 0, 1),
            "{tally:?}"
        );
        // A prior of other geometry (the ECO routed the net again): the
        // re-route runs, and without it the rewrites.
        let (wires, _, tally, _) = straighten_staircase_case(&StaircaseCase {
            reroute: Some(reroute.clone()),
            prior: Some(false),
            ..StaircaseCase::default()
        });
        assert_eq!(wires.len(), 2, "{wires:?}");
        assert_eq!(
            (tally.rerouted, tally.reroute_kept, tally.skipped),
            (1, 1, 0)
        );
        let (wires, _, tally, _) = straighten_staircase_case(&StaircaseCase {
            prior: Some(false),
            ..StaircaseCase::default()
        });
        assert_eq!(wires.len(), 3, "{wires:?}");
        assert_eq!((tally.kept, tally.skipped), (1, 0));
        // End to end: an identity ECO of a routed design (its own output as
        // the prior) with the cleanup on keeps every net and writes the
        // routes of the same ECO without it.
        let design = |on: bool| {
            let mut design = crossing_nets();
            design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
                dedupe_vias: true,
                straighten: on.then(|| crate::routing::Straighten {
                    passes: 2,
                    turn_at_ends: true,
                    reroute: Some(reroute.clone()),
                    neighbors: None,
                    escape_jogs: false,
                }),
                ..Default::default()
            });
            design
        };
        let limits = limits();
        let full = route(&design(true), &limits).unwrap();
        let prior = prior_of(&full);
        straighten::TALLY.with(|t| t.set(None));
        let eco = route_with_prior(&design(true), &limits, Some(&prior)).unwrap();
        crate::routing::validate(&design(true), &eco, &limits).unwrap();
        let tally = straighten::TALLY.with(|t| t.get()).expect("the pass ran");
        assert_eq!(
            (tally.skipped, tally.rerouted, tally.kept),
            (4, 0, 0),
            "{tally:?}"
        );
        let plain = route_with_prior(&design(false), &limits, Some(&prior)).unwrap();
        assert_eq!(eco.wires, plain.wires);
        assert_eq!(eco.vias, plain.vias);
        assert_eq!(eco.patches, plain.patches);
    }

    #[test]
    fn straightening_turns_at_a_via_junction_and_the_via_follows_the_new_arrival() {
        // A five-run M2 staircase from the driver's escape top to a routed
        // V23 at (660, 620) whose M2 pad is elongated along y (the chain
        // arrives along y), then M3 to a V23 on the sink's escape top. The
        // other V23 variant has its M2 pad along x.
        let run = |turn: bool| {
            let mut design = input(
                vec![
                    terminal(0, 0, true, rect(90, 90, 110, 110)),
                    terminal(1, 0, false, rect(890, 610, 910, 630)),
                ],
                Vec::new(),
            );
            let v23 = |name: &str, m2: Rect| RouteVia {
                name: name.into(),
                lower: 1,
                upper: 2,
                shapes: vec![
                    LayerRect { layer: 1, rect: m2 },
                    LayerRect {
                        layer: 4,
                        rect: rect(-5, -5, 5, 5),
                    },
                    LayerRect {
                        layer: 2,
                        rect: rect(-10, -10, 10, 10),
                    },
                ],
            };
            design.vias = vec![
                via("V12", 0, 3, 1),
                v23("V23_Y", rect(-10, -15, 10, 15)),
                v23("V23_X", rect(-15, -10, 15, 10)),
            ];
            let cfg = crate::routing::Straighten {
                passes: 2,
                turn_at_ends: turn,
                reroute: None,
                neighbors: None,
                escape_jogs: false,
            };
            {
                let plan = design.tracks.as_mut().unwrap();
                plan.routing_layers = Some([1, 2]);
                plan.wrong_way_factor = 1;
                plan.qor = Some(crate::routing::RouteQor {
                    straighten: Some(cfg.clone()),
                    ..Default::default()
                });
            }
            let limits = limits();
            let plan = design.tracks.as_ref().unwrap();
            let graph = Graph::new(&design, plan, &limits).unwrap();
            let cells = Cells::new(design.die, plan.gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            let terminals: Vec<&Terminal> = design.terminals.iter().collect();
            let mut plans = router.reserve(&terminals).unwrap();
            assert_eq!(router.graph.point(plans[&0].top), (1, [100, 100]));
            assert_eq!(router.graph.point(plans[&1].top), (1, [900, 620]));
            let mut route = NetRoute::default();
            let corners = [
                [100, 100],
                [100, 260],
                [380, 260],
                [380, 460],
                [660, 460],
                [660, 620],
            ];
            let mut wires: Vec<Wire> = corners
                .windows(2)
                .map(|p| Wire {
                    net: 0,
                    layer: 1,
                    start: p[0],
                    end: p[1],
                })
                .collect();
            wires.push(Wire {
                net: 0,
                layer: 2,
                start: [660, 620],
                end: [900, 620],
            });
            for w in wires {
                let rect = router.edge_rect(w.layer, w.start, w.end, 0).unwrap();
                route.shapes.push(
                    router
                        .spatial
                        .add_routed(Blockage {
                            layer: w.layer,
                            rect,
                            net: Some(0),
                        })
                        .unwrap(),
                );
                route.wires.push(w);
            }
            for at in [[660, 620], [900, 620]] {
                for s in &design.vias[1].shapes {
                    route.shapes.push(
                        router
                            .spatial
                            .add_routed(Blockage {
                                layer: s.layer,
                                rect: shifted(s.rect, at).unwrap(),
                                net: Some(0),
                            })
                            .unwrap(),
                    );
                }
                route.vias.push(Via {
                    net: 0,
                    kind: 1,
                    at,
                });
            }
            let old_length = route_length(&route);
            let mut retained = route.segments();
            let mut routed = BTreeMap::from([(0, route)]);
            let groups = BTreeMap::from([(0, terminals)]);
            let guides = BTreeMap::from([(0, (0..router.cells.len() as u32).collect::<Vec<_>>())]);
            straighten::straighten(
                &mut router,
                &cfg,
                &groups,
                &mut plans,
                straighten::Region {
                    guides: &guides,
                    demoted: &BTreeMap::new(),
                },
                &mut routed,
                &mut retained,
                None,
                std::time::Instant::now(),
            )
            .unwrap();
            let oriented = router.orient_vias(&mut routed).unwrap();
            let route = &routed[&0];
            assert_eq!(route_length(route), old_length);
            let via_layers: Vec<(u32, u32)> =
                design.vias.iter().map(|v| (v.lower, v.upper)).collect();
            let mut out = assemble(
                &router,
                &groups,
                &plans,
                &routed,
                &design,
                &limits,
                &via_layers,
                &mut 0,
            )
            .unwrap();
            crate::routing::cleanup_report(&design, &mut out, &limits).unwrap();
            out.stats.wire_length_dbu = out
                .wires
                .iter()
                .map(|w| w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1]))
                .sum();
            validate(&design, &out, &limits).unwrap();
            let mut m2: Vec<_> = route
                .wires
                .iter()
                .filter(|w| w.layer == 1)
                .map(|w| (w.start, w.end))
                .collect();
            m2.sort_unstable();
            let kinds: Vec<(u32, [i64; 2])> = route.vias.iter().map(|v| (v.kind, v.at)).collect();
            (m2, kinds, oriented, out.vias.len())
        };
        // Keeping the end axes: the Z on the first corner row, still arriving
        // along y, so the via keeps its variant.
        let (m2, kinds, oriented, vias) = run(false);
        assert_eq!(
            m2,
            vec![
                ([100, 100], [100, 260]),
                ([100, 260], [660, 260]),
                ([660, 260], [660, 620]),
            ]
        );
        assert_eq!(kinds, vec![(1, [660, 620]), (1, [900, 620])]);
        assert_eq!(oriented, 0);
        // Turning at the ends: the L arrives at the via along x, and
        // `orient_vias` re-picks the variant whose M2 pad lies along it; the
        // result validates with the same vias.
        let (m2, kinds, oriented, turned_vias) = run(true);
        assert_eq!(m2.len(), 2, "{m2:?}");
        assert!(
            m2.iter()
                .any(|&(a, b)| (a, b) == ([100, 620], [660, 620])
                    || (b, a) == ([100, 620], [660, 620])),
            "{m2:?}"
        );
        assert_eq!(kinds, vec![(2, [660, 620]), (1, [900, 620])]);
        assert_eq!(oriented, 1);
        assert_eq!(turned_vias, vias);
    }

    #[test]
    fn escape_vias_of_one_net_at_one_point_share_one_via() {
        // The Ibex pattern at fixture scale: pins 0 and 1 of net 5 escape on
        // M1 from both sides to one via point (100, 100) and up an M2 stub to
        // one top (100, 140), with different V12 variants (YY = kind 0, XY =
        // kind 1). Pins 2 and 3 share a via point that is each one's own
        // escape top, which pin access keeps.
        let mut design = variant_input();
        design.terminals = vec![
            terminal(0, 5, true, rect(50, 90, 70, 110)),
            terminal(1, 5, false, rect(130, 90, 150, 110)),
            terminal(2, 5, false, rect(490, 490, 510, 510)),
            terminal(3, 5, false, rect(490, 490, 510, 510)),
        ];
        design.tracks.as_mut().unwrap().qor = Some(crate::routing::RouteQor {
            dedupe_vias: true,
            ..Default::default()
        });
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut r = Router::prepared(&design, &limits, graph, cells).unwrap();
        let slot = r.graph.layers.iter().position(|g| g.layer == 1).unwrap();
        // An escape plan laid out as `escape` lays it out: one shape per
        // wire, every pad of each via, then the portal envelope (V23 pads).
        let manual = |r: &mut Router<'_>,
                      pin: u32,
                      at: [i64; 2],
                      wires: &[([i64; 2], [i64; 2], u32)],
                      vias: &[(u32, [i64; 2])],
                      top: [i64; 2]| {
            let wires: Vec<Wire> = wires
                .iter()
                .map(|&(start, end, layer)| Wire {
                    net: 5,
                    layer,
                    start,
                    end,
                })
                .collect();
            let vias: Vec<Via> = vias
                .iter()
                .map(|&(kind, at)| Via { net: 5, kind, at })
                .collect();
            let mut shapes = Vec::new();
            for w in &wires {
                let rect = wire_rect(w, r.width(w.layer)).unwrap();
                shapes.push(
                    r.spatial
                        .add_fixed(Blockage {
                            layer: w.layer,
                            rect,
                            net: Some(5),
                        })
                        .unwrap(),
                );
            }
            let portal = r.input.vias[2].shapes.clone();
            for (v, at) in vias
                .iter()
                .flat_map(|v| {
                    r.input.vias[v.kind as usize]
                        .shapes
                        .iter()
                        .map(move |s| (s.clone(), v.at))
                })
                .chain(portal.into_iter().map(|s| (s, top)))
                .collect::<Vec<_>>()
            {
                shapes.push(
                    r.spatial
                        .add_fixed(Blockage {
                            layer: v.layer,
                            rect: shifted(v.rect, at).unwrap(),
                            net: Some(5),
                        })
                        .unwrap(),
                );
            }
            Plan {
                access: Access {
                    pin,
                    net: 5,
                    layer: 0,
                    at,
                },
                top: r.graph.find(slot, top).unwrap(),
                top_via: false,
                portal_shapes: 3,
                wires: wires.into_boxed_slice(),
                vias: vias.into_boxed_slice(),
                shapes: shapes.into_boxed_slice(),
                prior_backed: false,
            }
        };
        let stub = ([100, 100], [100, 140], 1);
        let mut plans = HashMap::new();
        plans.insert(
            0,
            manual(
                &mut r,
                0,
                [60, 100],
                &[([60, 100], [100, 100], 0), stub],
                &[(1, [100, 100])],
                [100, 140],
            ),
        );
        plans.insert(
            1,
            manual(
                &mut r,
                1,
                [140, 100],
                &[([140, 100], [100, 100], 0), stub],
                &[(0, [100, 100])],
                [100, 140],
            ),
        );
        plans.insert(
            2,
            manual(&mut r, 2, [500, 500], &[], &[(0, [500, 500])], [500, 500]),
        );
        plans.insert(
            3,
            manual(&mut r, 3, [500, 500], &[], &[(1, [500, 500])], [500, 500]),
        );
        let before: Vec<usize> = plans[&1].shapes.to_vec();
        let groups = BTreeMap::from([(5, design.terminals.iter().collect::<Vec<_>>())]);
        let work = r.spatial.work;
        assert_eq!(r.share_escape_vias(&groups, &mut plans).unwrap(), 1);
        assert!(r.spatial.work > work, "work charged");
        // Both escapes' M1 wires run along x through the point and the stub
        // along y: the XY variant (pin 0's) stays; pin 1's YY via and its three
        // pads leave the plan and the index, its wires and portal stay.
        assert_eq!(
            plans[&0].vias.to_vec(),
            vec![Via {
                net: 5,
                kind: 1,
                at: [100, 100]
            }]
        );
        assert!(plans[&1].vias.is_empty());
        let after: Vec<usize> = plans[&1].shapes.to_vec();
        assert_eq!(after, [&before[..2], &before[5..]].concat());
        assert_eq!(plans[&1].portal_shapes, 3);
        assert!(before[2..5].iter().all(|&id| !r.spatial.is_alive(id)));
        assert!(after.iter().all(|&id| r.spatial.is_alive(id)));
        // The pair on the escape tops stays in the plans; `assemble` writes
        // it once (the output backstop), and one via at (100, 100).
        assert_eq!((plans[&2].vias.len(), plans[&3].vias.len()), (1, 1));
        let routed = BTreeMap::from([(5, NetRoute::default())]);
        let via_layers: Vec<(u32, u32)> = design.vias.iter().map(|v| (v.lower, v.upper)).collect();
        let mut deduped = 0;
        let out = assemble(
            &r,
            &groups,
            &plans,
            &routed,
            &design,
            &limits,
            &via_layers,
            &mut deduped,
        )
        .unwrap();
        assert_eq!(deduped, 1);
        let mut at: Vec<(u32, [i64; 2])> = out.vias.iter().map(|v| (v.kind, v.at)).collect();
        at.sort_unstable();
        assert_eq!(at, vec![(0, [500, 500]), (1, [100, 100])]);
        // Swapping the variants moves the kept via to pin 1's plan.
        let mut plans = HashMap::from([
            (
                0,
                manual(
                    &mut r,
                    0,
                    [60, 100],
                    &[([60, 100], [100, 100], 0), stub],
                    &[(0, [100, 100])],
                    [100, 140],
                ),
            ),
            (
                1,
                manual(
                    &mut r,
                    1,
                    [140, 100],
                    &[([140, 100], [100, 100], 0), stub],
                    &[(1, [100, 100])],
                    [100, 140],
                ),
            ),
        ]);
        let groups = BTreeMap::from([(5, design.terminals[..2].iter().collect::<Vec<_>>())]);
        assert_eq!(r.share_escape_vias(&groups, &mut plans).unwrap(), 1);
        assert!(plans[&0].vias.is_empty());
        assert_eq!(plans[&1].vias.len(), 1);
    }

    #[test]
    fn straightening_and_dedupe_are_off_by_default_and_reject_out_of_range_passes() {
        assert_eq!(crate::routing::RouteQor::default().straighten, None);
        assert!(!crate::routing::RouteQor::default().dedupe_vias);
        for bad in [
            crate::routing::StraightenReroute {
                bend_cost: 0,
                max_terminals: 10,
                net_expansions: 1,
                weight: 1,
            },
            crate::routing::StraightenReroute {
                bend_cost: 1,
                max_terminals: 1,
                net_expansions: 1,
                weight: 1,
            },
            crate::routing::StraightenReroute {
                bend_cost: 1,
                max_terminals: 10,
                net_expansions: 0,
                weight: 1,
            },
            crate::routing::StraightenReroute {
                bend_cost: 1,
                max_terminals: 10,
                net_expansions: 1,
                weight: 17,
            },
        ] {
            let qor = crate::routing::RouteQor {
                straighten: Some(crate::routing::Straighten {
                    passes: 1,
                    turn_at_ends: false,
                    reroute: Some(bad.clone()),
                    neighbors: None,
                    escape_jogs: false,
                }),
                ..Default::default()
            };
            assert!(qor.validate(5).is_err(), "{bad:?}");
        }
        for passes in [0, 5] {
            let qor = crate::routing::RouteQor {
                straighten: Some(crate::routing::Straighten {
                    passes,
                    turn_at_ends: false,
                    reroute: None,
                    neighbors: None,
                    escape_jogs: false,
                }),
                ..Default::default()
            };
            assert!(qor.validate(5).is_err(), "passes {passes}");
        }
        let qor = crate::routing::RouteQor {
            straighten: Some(crate::routing::Straighten {
                passes: 4,
                turn_at_ends: true,
                reroute: Some(crate::routing::StraightenReroute {
                    bend_cost: 420,
                    max_terminals: 10,
                    net_expansions: 10_000,
                    weight: 1,
                }),
                neighbors: None,
                escape_jogs: false,
            }),
            ..Default::default()
        };
        qor.validate(5).unwrap();
        // On the crossing fixture the pass keeps every via, never adds wire
        // and the result validates.
        let legacy = crossing_nets();
        let mut on = crossing_nets();
        on.tracks.as_mut().unwrap().qor = Some(qor);
        let a = route_cpu_ref(&legacy, &limits()).unwrap();
        let b = route_cpu_ref(&on, &limits()).unwrap();
        crate::routing::validate(&on, &b, &limits()).unwrap();
        assert_eq!(a.vias.len(), b.vias.len());
        assert!(route_length_of(&b) <= route_length_of(&a));
        assert!(b.wires.len() <= a.wires.len());
    }

    #[test]
    fn via_reduction_rejects_out_of_range_controls() {
        let good = via_reduction(3000, 0);
        assert!(good.validate().is_ok());
        for bad in [
            crate::routing::ViaReduction {
                passes: 0,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                passes: 5,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                via_milli: 999,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                via_milli: 64_001,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                wrong_way_factor: 1001,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                max_terminals: 1,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                net_expansions: 0,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                weight: 0,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                weight: 17,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                margin: Some(65),
                ..good.clone()
            },
            crate::routing::ViaReduction {
                min_vias: 0,
                ..good.clone()
            },
            crate::routing::ViaReduction {
                max_connection_length: Some(0),
                ..good.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            let design = with_reduction(offset_pair(), Some(bad));
            assert!(route_cpu_ref(&design, &limits()).is_err());
        }
    }

    #[test]
    fn strict_wide_cycle_cuts_are_bounded_per_region() {
        let a = rect(0, 0, 420, 1040);
        let b = rect(5880, 0, 6300, 1040);
        let mut regions = BTreeMap::new();
        for _ in 0..MAX_REGION_CUTS {
            assert!(region_cut_allowed(&mut regions, (9, 1, a)));
        }
        assert!(!region_cut_allowed(&mut regions, (9, 1, a)));
        // Another region of the same owner, layer or net is independent.
        assert!(region_cut_allowed(&mut regions, (9, 1, b)));
        assert!(region_cut_allowed(&mut regions, (9, 2, a)));
        assert!(region_cut_allowed(&mut regions, (8, 1, a)));
        assert_eq!(regions.len(), 4);
    }

    /// The tally of the last via-reduction run on this thread (taken).
    fn take_tally() -> Option<ViaReductionTally> {
        VIA_REDUCTION_TALLY.with(|t| t.take())
    }
    /// Sorted (layer, start, end) wires and (kind, at) vias of one net.
    #[allow(clippy::type_complexity)]
    fn net_key(
        routes: &Routes,
        net: u32,
    ) -> (Vec<(u32, [i64; 2], [i64; 2])>, Vec<(u32, [i64; 2])>) {
        let mut w: Vec<_> = routes
            .wires
            .iter()
            .filter(|w| w.net == net)
            .map(|w| (w.layer, w.start, w.end))
            .collect();
        let mut v: Vec<_> = routes
            .vias
            .iter()
            .filter(|v| v.net == net)
            .map(|v| (v.kind, v.at))
            .collect();
        w.sort_unstable();
        v.sort_unstable();
        (w, v)
    }
    fn prior_of(routes: &Routes) -> PriorRoutes {
        let mut prior = PriorRoutes::default();
        for w in &routes.wires {
            prior.nets.entry(w.net).or_default().0.push(w.clone());
        }
        for v in &routes.vias {
            prior.nets.entry(v.net).or_default().1.push(v.clone());
        }
        prior
    }

    #[test]
    fn via_reduction_restores_routes_whose_re_route_hits_the_expansion_cap() {
        // The prices that turn the offset pair's two routed vias into a jog,
        // but one search expansion per net: every re-route stops `Limited`
        // and the old route comes back exactly.
        let legacy = route_cpu_ref(&offset_pair(), &limits()).unwrap();
        let capped = with_reduction(
            offset_pair(),
            Some(crate::routing::ViaReduction {
                net_expansions: 1,
                ..via_reduction(16_000, 1)
            }),
        );
        take_tally();
        let kept = route_cpu_ref(&capped, &limits()).unwrap();
        let tally = take_tally().expect("the pass ran");
        assert_eq!((tally.candidates, tally.limited), (1, 1), "{tally:?}");
        assert_eq!((tally.kept, tally.failed, tally.vias_removed), (0, 0, 0));
        assert_eq!(legacy.wires, kept.wires);
        assert_eq!(legacy.vias, kept.vias);
        assert_eq!(legacy.access, kept.access);
        assert_eq!(legacy.patches, kept.patches);
        // Premise: without the cap the same pass removes the vias.
        let free = route_cpu_ref(
            &with_reduction(offset_pair(), Some(via_reduction(16_000, 1))),
            &limits(),
        )
        .unwrap();
        let tally = take_tally().expect("the pass ran");
        assert!(tally.kept == 1 && tally.vias_removed > 0, "{tally:?}");
        assert!(free.vias.len() < legacy.vias.len());
    }

    #[test]
    fn via_reduction_restores_routes_whose_re_route_fails_in_its_region() {
        // The offset pair routed, then re-routed by the pass within a guide
        // of one far GCell and no margin: the hard search cannot reach the
        // pins, fails, and the old route and its index shapes come back.
        let cfg = crate::routing::ViaReduction {
            margin: Some(0),
            ..via_reduction(16_000, 1)
        };
        let design = with_reduction(offset_pair(), Some(cfg.clone()));
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut r = Router::prepared(&design, &limits, graph, cells).unwrap();
        r.gmark.fill(1);
        r.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = r.reserve(&terminals).unwrap();
        let Outcome::Routed(old, _) = r
            .route_net(0, &terminals, &plans, false, false, &BTreeMap::new(), 1)
            .unwrap()
        else {
            panic!("the fixture is open");
        };
        assert!(!old.vias.is_empty(), "premise: routed vias to remove");
        let groups: BTreeMap<u32, Vec<&Terminal>> = [(0, terminals.clone())].into();
        let mut routed = BTreeMap::new();
        let mut retained = 0usize;
        retain_route(
            &mut routed,
            &mut retained,
            0,
            old.clone(),
            limits.max_segments,
        )
        .unwrap();
        let guides: BTreeMap<u32, Vec<u32>> = [(0, vec![r.cells.of([900, 100])])].into();
        take_tally();
        reduce_vias(
            &mut r,
            &cfg,
            &groups,
            &plans,
            &guides,
            &mut routed,
            &mut retained,
            &BTreeMap::new(),
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        let tally = take_tally().expect("the pass ran");
        assert_eq!((tally.candidates, tally.failed), (1, 1), "{tally:?}");
        assert_eq!((tally.kept, tally.limited), (0, 0));
        assert_eq!(routed[&0].wires, old.wires);
        assert_eq!(routed[&0].vias, old.vias);
        assert_eq!(routed[&0].shapes, old.shapes);
        assert_eq!(retained, old.segments());
        // The restored shapes block another net again.
        for w in &old.wires {
            let rect = wire_rect(w, 20).unwrap();
            assert!(
                r.spatial.probe(w.layer, rect, 99).unwrap().is_none(),
                "{w:?}"
            );
        }
        // The pass left the router's prices and limits as it found them.
        assert!(r.trial_expansion_limit.is_none() && r.wrong_way_override.is_none());
    }

    #[test]
    fn via_reduction_skips_nets_above_max_terminals() {
        // crossing_nets: a five-terminal, a three-terminal and two two-pin
        // nets. One pass, every net with a routed via is a candidate up to
        // its terminal limit.
        let one_pass = |max_terminals: usize| {
            let design = with_reduction(
                crossing_nets(),
                Some(crate::routing::ViaReduction {
                    passes: 1,
                    max_terminals,
                    ..via_reduction(1000, 0)
                }),
            );
            take_tally();
            let routes = route_cpu_ref(&design, &limits()).unwrap();
            crate::routing::validate(&design, &routes, &limits()).unwrap();
            take_tally().expect("the pass ran").candidates
        };
        let (two, three, five) = (one_pass(2), one_pass(3), one_pass(5));
        assert!(two <= 2, "two-pin nets only: {two}");
        assert!(two < three && three < five, "{two} {three} {five}");
        assert_eq!(five, 4, "every net has a routed via");
    }

    #[test]
    fn via_reduction_in_an_eco_route_keeps_prior_nets_and_re_assigns_rerouted_ones() {
        // Two offset pairs. The prior is the route without the pass, which
        // the pass would change (premise below).
        let pairs = |moved: bool| {
            let mut design = input(
                vec![
                    terminal(0, 0, true, rect(90, 490, 110, 510)),
                    terminal(1, 0, false, rect(290, 890, 310, 910)),
                    terminal(2, 1, true, rect(610, 490, 630, 510)),
                    if moved {
                        terminal(3, 1, false, rect(490, 890, 510, 910))
                    } else {
                        terminal(3, 1, false, rect(810, 890, 830, 910))
                    },
                ],
                Vec::new(),
            );
            design.tracks.as_mut().unwrap().routing_layers = Some([1, 2]);
            design
        };
        let limits = limits();
        let full = route(&pairs(false), &limits).unwrap();
        let prior = prior_of(&full);
        let same = with_reduction(pairs(false), Some(via_reduction(16_000, 1)));
        let reduced = route(&same, &limits).unwrap();
        assert_ne!(net_key(&reduced, 0), net_key(&full, 0), "premise");
        // Nothing moved: every net keeps its prior geometry, none is tried.
        take_tally();
        let eco = route_with_prior(&same, &limits, Some(&prior)).unwrap();
        crate::routing::validate(&same, &eco, &limits).unwrap();
        let tally = take_tally().expect("the pass ran");
        assert_eq!(
            (tally.candidates, tally.prior_unchanged),
            (0, 2),
            "{tally:?}"
        );
        for net in 0..2 {
            assert_eq!(net_key(&eco, net), net_key(&full, net), "net {net}");
        }
        // A pin of net 1 moved: net 0 is kept, net 1 is routed by the ECO
        // and re-assigned by the pass (fewer vias than the ECO without it).
        let moved = with_reduction(
            pairs(true),
            Some(crate::routing::ViaReduction {
                passes: 1,
                ..via_reduction(16_000, 1)
            }),
        );
        take_tally();
        let eco = route_with_prior(&moved, &limits, Some(&prior)).unwrap();
        crate::routing::validate(&moved, &eco, &limits).unwrap();
        let tally = take_tally().expect("the pass ran");
        assert_eq!(
            (tally.prior_unchanged, tally.candidates, tally.kept),
            (1, 1, 1),
            "{tally:?}"
        );
        assert_eq!(net_key(&eco, 0), net_key(&full, 0));
        let plain = route_with_prior(&pairs(true), &limits, Some(&prior)).unwrap();
        assert_eq!(net_key(&plain, 0), net_key(&full, 0));
        assert!(net_key(&eco, 1).1.len() < net_key(&plain, 1).1.len());
    }

    #[test]
    fn strict_wide_cycle_entry_cuts_a_redundant_loop_wire_once_per_pass_and_region() {
        // Net 7 routed straight up M2 between two pins, then given a loop on
        // M2 beside the middle of its run (two bars and a parallel wire one
        // track over): the shape a strict re-route rebuilt every pass on
        // Ibex. Rule repair's strict entry for a wide pair over that region
        // must leave the first sighting to the halos, cut one loop wire from
        // the second, skip the owner's other entries in the same pass, and
        // stop after `MAX_REGION_CUTS` cuts of the region.
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(90, 890, 110, 910)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut r = Router::prepared(&design, &limits, graph, cells).unwrap();
        r.gmark.fill(1);
        r.gepoch = 1;
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = r.reserve(&terminals).unwrap();
        let Outcome::Routed(tree, _) = r
            .route_net(7, &terminals, &plans, false, false, &BTreeMap::new(), 1)
            .unwrap()
        else {
            panic!("the fixture is open");
        };
        let run = tree
            .wires
            .iter()
            .find(|w| w.layer == 1 && w.start[0] == w.end[0] && w.start[1].abs_diff(w.end[1]) > 400)
            .cloned()
            .expect("fixture premise: a long M2 run");
        let x = run.start[0];
        let middle = (run.start[1] + run.end[1]) / 2;
        let (a, b) = (middle - 80, middle + 80);
        let wire = |start: [i64; 2], end: [i64; 2]| Wire {
            net: 7,
            layer: 1,
            start,
            end,
        };
        let ring = [
            wire([x, a], [x + 40, a]),
            wire([x + 40, a], [x + 40, b]),
            wire([x + 40, b], [x, b]),
        ];
        let groups: BTreeMap<u32, Vec<&Terminal>> = [(7, terminals.clone())].into();
        let mut routed = BTreeMap::new();
        let mut retained = 0usize;
        // (Re)build the looped route with its index shapes.
        let looped =
            |r: &mut Router<'_>, routed: &mut BTreeMap<u32, NetRoute>, retained: &mut usize| {
                if let Some(old) = remove_route(routed, retained, 7) {
                    for id in old.shapes {
                        r.spatial.remove(id);
                    }
                }
                let mut route = NetRoute {
                    wires: tree.wires.iter().chain(&ring).cloned().collect(),
                    vias: tree.vias.clone(),
                    shapes: Vec::new(),
                };
                for w in &route.wires {
                    route.shapes.push(
                        r.spatial
                            .add_routed(Blockage {
                                layer: w.layer,
                                rect: wire_rect(w, 20).unwrap(),
                                net: Some(7),
                            })
                            .unwrap(),
                    );
                }
                for v in &route.vias {
                    for shape in &design.vias[v.kind as usize].shapes {
                        route.shapes.push(
                            r.spatial
                                .add_routed(Blockage {
                                    layer: shape.layer,
                                    rect: shifted(shape.rect, v.at).unwrap(),
                                    net: Some(7),
                                })
                                .unwrap(),
                        );
                    }
                }
                retain_route(routed, retained, 7, route, limits.max_segments).unwrap();
            };
        let wide = rect(x - 10, a - 10, x + 50, b + 10);
        let mut regions = BTreeMap::new();
        let mut cut_owners = BTreeSet::new();
        let mut bad = BTreeSet::from([7u32, 9]);
        let full = tree.wires.len() + ring.len();
        let mut entry = |r: &mut Router<'_>,
                         routed: &mut BTreeMap<u32, NetRoute>,
                         retained: &mut usize,
                         cut_owners: &mut BTreeSet<u32>,
                         bad: &mut BTreeSet<u32>,
                         tries: u8| {
            strict_wide_cycle_entry(
                r,
                &groups,
                &plans,
                routed,
                retained,
                StrictWideState {
                    regions: &mut regions,
                    cut_owners,
                    bad,
                },
                tries,
                (7, 1, wide),
            )
            .unwrap()
        };
        looped(&mut r, &mut routed, &mut retained);
        // First sighting: left to the halos, nothing cut.
        assert!(!entry(
            &mut r,
            &mut routed,
            &mut retained,
            &mut cut_owners,
            &mut bad,
            1
        ));
        assert_eq!(routed[&7].wires.len(), full);
        assert!(cut_owners.is_empty() && bad.contains(&7));
        // Second sighting: one loop wire goes; the owner waits for the next
        // check instead of a re-route; the record count follows.
        assert!(entry(
            &mut r,
            &mut routed,
            &mut retained,
            &mut cut_owners,
            &mut bad,
            2
        ));
        assert_eq!(routed[&7].wires.len(), full - 1);
        assert!(ring.iter().any(|w| !routed[&7].wires.contains(w)));
        assert!(tree.wires.iter().all(|w| routed[&7].wires.contains(w)));
        assert_eq!(retained, routed[&7].segments());
        assert_eq!(cut_owners, BTreeSet::from([7]));
        assert_eq!(bad, BTreeSet::from([9]));
        // Another entry of the owner in the same pass is stale: skipped.
        let after = routed[&7].wires.clone();
        assert!(entry(
            &mut r,
            &mut routed,
            &mut retained,
            &mut cut_owners,
            &mut bad,
            3
        ));
        assert_eq!(routed[&7].wires, after);
        // Later passes rebuild the loop (a re-route for another violation):
        // the region allows `MAX_REGION_CUTS` cuts in all, then the entry
        // falls back to the halos with the loop intact.
        for _ in 1..MAX_REGION_CUTS {
            cut_owners.clear();
            looped(&mut r, &mut routed, &mut retained);
            assert!(entry(
                &mut r,
                &mut routed,
                &mut retained,
                &mut cut_owners,
                &mut bad,
                4
            ));
            assert_eq!(routed[&7].wires.len(), full - 1);
        }
        cut_owners.clear();
        bad.insert(7);
        looped(&mut r, &mut routed, &mut retained);
        assert!(!entry(
            &mut r,
            &mut routed,
            &mut retained,
            &mut cut_owners,
            &mut bad,
            5
        ));
        assert_eq!(routed[&7].wires.len(), full);
        assert!(cut_owners.is_empty() && bad.contains(&7));
        // A tree has no redundant wire: nothing is cut in a fresh region.
        let elsewhere = rect(x - 10, a - 50, x + 10, a - 20);
        remove_route(&mut routed, &mut retained, 7);
        retain_route(
            &mut routed,
            &mut retained,
            7,
            tree.clone(),
            limits.max_segments,
        )
        .unwrap();
        assert!(
            !strict_wide_cycle_entry(
                &mut r,
                &groups,
                &plans,
                &mut routed,
                &mut retained,
                StrictWideState {
                    regions: &mut BTreeMap::new(),
                    cut_owners: &mut cut_owners,
                    bad: &mut bad,
                },
                2,
                (7, 1, elsewhere),
            )
            .unwrap()
        );
        assert_eq!(routed[&7].wires, tree.wires);
    }

    #[test]
    fn detour_ledger_admits_first_bounds_reroutes_and_escalates() {
        let route = |len: i64| NetRoute {
            wires: vec![Wire {
                net: 7,
                layer: 0,
                start: [0, 0],
                end: [len, 0],
            }],
            ..NetRoute::default()
        };
        let bound = crate::routing::DetourBound {
            percent: 150,
            slack: 10,
            max_rejections_per_net: 2,
            max_rejections: 3,
        };
        assert_eq!(bound.allowed(100), 160);
        let mut legacy = DetourLedger::new(None);
        legacy.record(7, &route(100));
        assert!(legacy.admits(7, &route(10_000)) && legacy.first.is_empty());
        let mut ledger = DetourLedger::new(Some(bound));
        // The first route of a net is its reference, however long.
        assert!(ledger.admits(7, &route(100)));
        assert!(ledger.admits(7, &route(160)));
        assert!(!ledger.admits(7, &route(161)));
        assert!(!ledger.admits(7, &route(500)));
        // Per-net escalation: a third refusal is never issued for net 7.
        assert!(ledger.admits(7, &route(500)));
        ledger.record(8, &route(100));
        ledger.record(8, &route(1));
        assert_eq!(ledger.first[&8], 100);
        assert!(!ledger.admits(8, &route(400)));
        // The global cap (3) is reached: everything is admitted afterwards.
        assert!(ledger.admits(8, &route(400)));
        assert_eq!(ledger.total, 3);
    }

    #[test]
    fn repair_detour_bound_keeps_routes_valid_and_deterministic() {
        let mut t = Vec::new();
        let pins = [
            ((100, 100), (900, 900)),
            ((100, 900), (900, 100)),
            ((500, 100), (500, 900)),
            ((100, 500), (900, 500)),
        ];
        for (n, (a, b)) in pins.iter().enumerate() {
            let n = n as u32;
            t.push(terminal(
                2 * n,
                n,
                true,
                rect(a.0 - 10, a.1 - 10, a.0 + 10, a.1 + 10),
            ));
            t.push(terminal(
                2 * n + 1,
                n,
                false,
                rect(b.0 - 10, b.1 - 10, b.0 + 10, b.1 + 10),
            ));
        }
        let i = input(t, Vec::new());
        let mut bounded = limits();
        bounded.repair_detour = Some(crate::routing::DetourBound {
            percent: 100,
            slack: 0,
            max_rejections_per_net: 4,
            max_rejections: 64,
        });
        bounded.validate_track().unwrap();
        let a = route_cpu_ref(&i, &bounded).unwrap();
        let b = route_cpu_ref(&i, &bounded).unwrap();
        assert_eq!(a.wires, b.wires);
        assert_eq!(a.vias, b.vias);
        crate::routing::validate(&i, &a, &bounded).unwrap();
        let mut invalid = bounded.clone();
        invalid.repair_detour.as_mut().unwrap().percent = 99;
        assert!(invalid.validate_track().is_err());
    }

    #[test]
    fn blocked_corridor_forces_a_detour_or_fails_explicitly() {
        // A full-height M2 and M3 wall with a single gap on M1 track 500.
        let mut obstacles = Vec::new();
        for l in [0u32, 1, 2] {
            obstacles.push(Blockage {
                layer: l,
                rect: rect(480, 0, 520, 470),
                net: None,
            });
            obstacles.push(Blockage {
                layer: l,
                rect: rect(480, 530, 520, 1000),
                net: None,
            });
        }
        let t = vec![
            terminal(0, 0, true, rect(90, 490, 110, 510)),
            terminal(1, 0, false, rect(890, 490, 910, 510)),
        ];
        let i = input(t, obstacles.clone());
        let r = route_cpu_ref(&i, &limits()).unwrap();
        crate::routing::validate(&i, &r, &limits()).unwrap();
        // Close the gap: no path, a structured NO_ROUTE, never a panic.
        let mut closed = obstacles;
        for l in [0u32, 1, 2] {
            closed.push(Blockage {
                layer: l,
                rect: rect(480, 460, 520, 540),
                net: None,
            });
        }
        let t = vec![
            terminal(0, 0, true, rect(90, 490, 110, 510)),
            terminal(1, 0, false, rect(890, 490, 910, 510)),
        ];
        let err = route_cpu_ref(&input(t, closed), &limits()).unwrap_err();
        assert!(err.to_string().contains("NO_ROUTE"), "{err}");
    }

    #[test]
    fn supply_tie_joins_a_pin_to_its_own_rail_zone_only() {
        use crate::routing::SupplyTie;
        // Ground rail (net 9) and power rail (net 8) on M1 tracks y=20/980.
        let ground = rect(0, 0, 1000, 40);
        let obstacles = vec![
            Blockage {
                layer: 0,
                rect: ground,
                net: Some(9),
            },
            Blockage {
                layer: 0,
                rect: rect(0, 960, 1000, 1000),
                net: Some(8),
            },
        ];
        let zone = rect(200, 0, 400, 40);
        let tie = |zone: Rect| {
            vec![
                terminal(0, 5, false, rect(290, 490, 310, 510)),
                Terminal {
                    pin: 1,
                    net: 5,
                    driver: true,
                    shapes: vec![LayerRect {
                        layer: 0,
                        rect: zone,
                    }],
                    class: None,
                },
            ]
        };
        let mut i = input(tie(zone), obstacles.clone());
        // Undeclared, the rail is foreign metal and the zone has no start.
        assert!(route_cpu_ref(&i, &limits()).is_err());
        i.ties = vec![SupplyTie {
            net: 5,
            supply: 9,
            zone: LayerRect {
                layer: 0,
                rect: zone,
            },
        }];
        let r = route_cpu_ref(&i, &limits()).unwrap();
        crate::routing::validate(&i, &r, &limits()).unwrap();
        assert_eq!(r.nets, vec![5]);
        // Every tie shape that reaches rail metal does so inside its zone.
        let mut shapes: Vec<(u32, Rect)> = r
            .wires
            .iter()
            .map(|w| (w.layer, crate::routing::wire_rect(w, 20).unwrap()))
            .collect();
        for v in &r.vias {
            for sh in &i.vias[v.kind as usize].shapes {
                shapes.push((sh.layer, shifted(sh.rect, v.at).unwrap()));
            }
        }
        let touching: Vec<_> = shapes
            .iter()
            .filter(|(l, s)| *l == 0 && crate::routing::overlap(*s, ground))
            .collect();
        assert!(!touching.is_empty(), "the tie reaches its rail");
        assert!(
            touching
                .iter()
                .all(|(_, s)| crate::routing::overlap(*s, zone)),
            "{touching:?}"
        );
        // A tie whose pseudo-driver is not its zone, or that names a routed
        // net as its supply, is refused before search.
        let mut bad = input(tie(rect(200, 0, 420, 40)), obstacles.clone());
        bad.ties = i.ties.clone();
        assert!(route_cpu_ref(&bad, &limits()).is_err());
        let mut bad = input(tie(zone), obstacles);
        bad.ties = i.ties.clone();
        bad.ties[0].supply = 5;
        assert!(route_cpu_ref(&bad, &limits()).is_err());
    }

    #[test]
    fn plan_budgets_and_memory_estimate_are_enforced() {
        let t = vec![
            terminal(0, 0, true, rect(90, 90, 110, 110)),
            terminal(1, 0, false, rect(890, 890, 910, 910)),
        ];
        let mut i = input(t, Vec::new());
        let tight = RouteLimits {
            max_grid_nodes: 100,
            ..RouteLimits::default()
        };
        assert!(matches!(
            route_cpu_ref(&i, &tight),
            Err(crate::Error::Budget(_))
        ));
        let few = RouteLimits {
            max_search_expansions: 1,
            ..RouteLimits::default()
        };
        assert!(matches!(
            route_cpu_ref(&i, &few),
            Err(crate::Error::Budget(_))
        ));
        let invalid_hard = RouteLimits {
            max_hard_search_expansions: Some(few.max_search_expansions + 1),
            ..few.clone()
        };
        assert!(invalid_hard.validate_track().is_err());
        // Above the lattice defaults is fine for the track router, above the
        // absolute ceiling is not.
        let raised = RouteLimits {
            max_grid_nodes: 10_000_000,
            ..RouteLimits::default()
        };
        route_cpu_ref(&i, &raised).unwrap();
        let absurd = RouteLimits {
            max_grid_nodes: usize::MAX,
            ..RouteLimits::default()
        };
        assert!(route_cpu_ref(&i, &absurd).is_err());
        // The runtime guard: an estimate below a 4 MiB cap still stops once
        // the process' peak resident set (any test process) is above it.
        if crate::memory::peak_rss_bytes().is_some() {
            let mut small = input(i.terminals.clone(), Vec::new());
            small.tracks.as_mut().unwrap().memory_mib = 4;
            assert!(estimate_for(&small, &limits()).unwrap().unwrap().total() < 4 << 20);
            let err = route_cpu_ref(&small, &limits()).unwrap_err();
            assert!(err.to_string().contains("peak resident set"), "{err}");
        }
        let e = memory_estimate_limited(&i, 1_000_000, 10_000, &RouteLimits::default()).unwrap();
        assert!(e.search > 24_000_000 && e.total() > e.search + e.spatial);
        i.held_bytes = 1 << 40;
        assert!(matches!(
            route_cpu_ref(&i, &limits()),
            Err(crate::Error::Budget(_))
        ));
        i.held_bytes = 0;
        if let Some(p) = i.tracks.as_mut() {
            p.capacity_percent = 0;
        }
        assert!(route_cpu_ref(&i, &limits()).is_err());
        i.tracks.as_mut().unwrap().capacity_percent = 80;
        i.tracks.as_mut().unwrap().max_history_entries = 0;
        assert!(route_cpu_ref(&i, &limits()).is_err(), "zero history budget");
        i.tracks.as_mut().unwrap().max_history_entries =
            crate::routing::DEFAULT_MAX_HISTORY_ENTRIES;
        i.tracks.as_mut().unwrap().tracks[0] = Some((43, 20));
        assert!(route_cpu_ref(&i, &limits()).is_err(), "off-grid pitch");
        i.tracks.as_mut().unwrap().tracks[0] = Some((40, 20));
        i.rules = false;
        assert!(
            route_cpu_ref(&i, &limits()).is_err(),
            "track mode needs rules"
        );
    }

    #[test]
    fn soft_probe_reports_routed_victims_but_fixed_shapes_block() {
        let i = input(Vec::new(), Vec::new());
        let l = limits();
        let mut s = Spatial::new(&i, &l).unwrap();
        let routed = s
            .add_routed(Blockage {
                layer: 1,
                rect: rect(100, 100, 120, 300),
                net: Some(7),
            })
            .unwrap();
        s.add_fixed(Blockage {
            layer: 1,
            rect: rect(400, 100, 420, 300),
            net: Some(8),
        })
        .unwrap();
        let probe = |s: &mut Spatial<'_>, r: Rect| match s.probe_soft(1, r, 1).unwrap() {
            Soft::Blocked => None,
            Soft::Clear { victims, .. } => Some(victims),
        };
        assert_eq!(probe(&mut s, rect(100, 200, 200, 220)), Some(vec![7]));
        assert_eq!(probe(&mut s, rect(380, 200, 400, 220)), None);
        assert_eq!(probe(&mut s, rect(600, 200, 620, 220)), Some(vec![]));
        s.remove(routed);
        assert_eq!(probe(&mut s, rect(100, 200, 200, 220)), Some(vec![]));
        assert!(s.clear(1, rect(100, 200, 200, 220), 1).unwrap());
    }
    #[test]
    fn window_index_matches_exhaustive_overlap_and_bounds_work() {
        let windows: Vec<_> = (0..10_000)
            .map(|i| {
                let x = (i % 100) * 10 - 500;
                let y = (i / 100) * 10 - 500;
                Rect {
                    lx: x,
                    ly: y,
                    ux: x + 4,
                    uy: y + 4,
                }
            })
            .collect();
        let mut work = 0;
        let index = WindowIndex::new(&windows, &mut work, 20_000).unwrap();
        for query in [
            Rect {
                lx: -502,
                ly: -502,
                ux: -499,
                uy: -499,
            },
            Rect {
                lx: -4,
                ly: -4,
                ux: 4,
                uy: 4,
            },
            Rect {
                lx: 1000,
                ly: 0,
                ux: 1004,
                uy: 4,
            },
            Rect {
                lx: -15,
                ly: 12,
                ux: 23,
                uy: 26,
            },
        ] {
            let mut actual = index
                .overlapping(&windows, query, &mut work, 20_000)
                .unwrap();
            actual.sort_unstable();
            let expected: Vec<_> = windows
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    (r.lx <= query.ux && query.lx <= r.ux && r.ly <= query.uy && query.ly <= r.uy)
                        .then_some(i)
                })
                .collect();
            assert_eq!(actual, expected);
        }
        assert!(work < 11_000, "queries must avoid whole-design rescans");
        assert!(WindowIndex::new(&windows, &mut 0, 9999).is_err());
        assert!(index.overlapping(&windows, windows[0], &mut 0, 99).is_err());
    }
    #[test]
    fn access_keys_share_exact_geometry_across_unrelated_track_phases() {
        let points = [(0, [10, 20]), (0, [30, 40]), (2, [50, 60])];
        let key = access_key(7, [0, 0], &points).unwrap();
        // Arbitrary translation, deliberately unrelated to any track LCM.
        let translated: Vec<_> = points
            .iter()
            .map(|&(l, p)| (l, [p[0] - 37, p[1] + 93]))
            .collect();
        assert_eq!(key, access_key(7, [-37, 93], &translated).unwrap());
        assert_ne!(key, access_key(8, [-37, 93], &translated).unwrap());
        assert_ne!(key, access_key(7, [-37, 93], &translated[..2]).unwrap());
        assert!(access_key(7, [i64::MIN, 0], &[(0, [i64::MAX, 0])]).is_err());
    }
    #[test]
    fn branched_tree_routes_without_exploring_its_empty_bounding_box() {
        let points = [[100, 100], [39_900, 100], [39_900, 39_900], [100, 39_900]];
        let mut design = input(
            points
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    terminal(
                        i as u32,
                        0,
                        i == 0,
                        rect(p[0] - 10, p[1] - 10, p[0] + 10, p[1] + 10),
                    )
                })
                .collect(),
            vec![],
        );
        design.die = rect(0, 0, 40_000, 40_000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 40_000; // one guide cell; no narrow-guide shortcut
        plan.memory_mib = 256;
        let limits = RouteLimits {
            max_grid_nodes: 4_000_000,
            max_expansions: 100_000,
            max_search_expansions: 20_000,
            max_heap: 50_000,
            max_comparisons: 20_000_000,
            ..Default::default()
        };
        let routed = route_cpu_ref(&design, &limits).unwrap();
        assert_eq!(routed.nets, vec![0]);
        assert_eq!(routed.access.len(), 4);
        assert!(routed.stats.expansions < 100_000);
        let bounded = RouteLimits {
            max_active_nodes: 100,
            ..limits
        };
        assert!(
            route_cpu_ref(&design, &bounded)
                .unwrap_err()
                .to_string()
                .contains("active detailed routing topology")
        );
    }
    #[test]
    fn diagonal_route_bounds_equal_cost_frontiers() {
        let mut design = input(
            vec![
                terminal(0, 0, true, rect(90, 90, 110, 110)),
                terminal(1, 0, false, rect(39_890, 39_890, 39_910, 39_910)),
            ],
            vec![],
        );
        design.die = rect(0, 0, 40_000, 40_000);
        let plan = design.tracks.as_mut().unwrap();
        plan.gcell = 40_000;
        plan.memory_mib = 256;
        let limits = RouteLimits {
            max_grid_nodes: 4_000_000,
            max_expansions: 40_000,
            max_search_expansions: 20_000,
            max_heap: 50_000,
            max_comparisons: 10_000_000,
            ..Default::default()
        };
        let routed = route_cpu_ref(&design, &limits).unwrap();
        assert_eq!(routed.nets, vec![0]);
        assert_eq!(routed.access.len(), 2);
        assert!(routed.stats.expansions < 40_000);
    }

    #[test]
    fn access_potential_uses_exact_axis_distances_and_shortest_layer_hops() {
        assert_eq!(nearest_axis(&[-10, 10], 0), 10);
        assert_eq!(nearest_axis(&[-10, 10], -12), 2);
        assert_eq!(nearest_axis(&[-10, 10], 10), 0);
        let design = input(vec![], vec![]);
        let mut graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &limits()).unwrap();
        assert_eq!(graph.hop_distances().unwrap()[0][2], 2);
        let shortcut = GPair {
            lower: 0,
            upper: 2,
            kinds: vec![],
            lo_stop_up_track: vec![],
            lo_track_up_stop: vec![],
            up_stop_lo_track: vec![],
            up_track_lo_stop: vec![],
        };
        // Only topology matters to this helper; it must not assume adjacent layer ids.
        graph.pairs.push(shortcut);
        assert_eq!(graph.hop_distances().unwrap()[0][2], 1);
        let dx = [10u64, 0];
        let dy = [5u64, 0];
        let hops = [80u64, 0];
        assert_eq!(pot_cost(&dx, &dy, &hops, 0).unwrap(), 95);
        assert_eq!(pot_cost(&dx, &dy, &hops, 3).unwrap(), 80);
        assert_eq!(pot_cost(&dx, &dy, &hops, 4).unwrap(), 15);
    }
    #[test]
    fn soft_weight_is_explicit_bounded_and_omitted_from_legacy_encoding() {
        let mut design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(690, 690, 710, 710)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let original = serde_json::to_value(design.tracks.as_ref().unwrap()).unwrap();
        assert!(original.get("repair_heuristic_weight").is_none());
        design.tracks.as_mut().unwrap().heuristic_weight = 4;
        design.tracks.as_mut().unwrap().repair_heuristic_weight = Some(1);
        let plan = design.tracks.as_ref().unwrap();
        let graph = Graph::new(&design, plan, &limits).unwrap();
        let cells = Cells::new(design.die, plan.gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        assert_eq!(router.detail_weight(false), 4);
        assert_eq!(router.detail_weight(true), 1);
        router.heuristic_weight_override = Some(4);
        assert_eq!(router.detail_weight(false), 4);
        assert_eq!(router.detail_weight(true), 4);
        drop(router);
        for invalid_weight in [0, 17, u64::MAX] {
            design.tracks.as_mut().unwrap().repair_heuristic_weight = Some(invalid_weight);
            assert!(check_plan(&design, design.tracks.as_ref().unwrap()).is_err());
        }
    }

    #[test]
    fn owner_weight_is_bounded_and_restored_for_all_trial_outcomes() {
        use crate::routing::{SingleOwnerRepairConfig, SingleOwnerRepairStats};
        // Ten tiny (<1,000-state) trials, no PDK parse or path enumeration.
        let config = SingleOwnerRepairConfig {
            max_candidates: 4,
            max_frontier_nodes: 4096,
            first_search_expansions: 50_000,
            max_progress_candidates: 1,
            progress_search_expansions: 200_000,
            max_total_expansions: 1_000_000,
            post_soft_refinement: None,
            heuristic_weight: Some(1),
        };
        let limits = limits();
        config.validate(&limits).unwrap();
        let mut legacy = config.clone();
        legacy.heuristic_weight = None;
        let encoded = serde_json::to_value(&legacy).unwrap();
        assert!(encoded.get("heuristic_weight").is_none());
        assert_eq!(
            serde_json::from_value::<SingleOwnerRepairConfig>(encoded).unwrap(),
            legacy
        );
        for value in [0, 17, u64::MAX] {
            let mut invalid = config.clone();
            invalid.heuristic_weight = Some(value);
            assert!(invalid.validate(&limits).is_err());
        }
        for outer in [None, Some(2)] {
            for case in 0..5 {
                let mut design = input(
                    vec![
                        terminal(0, 7, true, rect(90, 90, 110, 110)),
                        terminal(1, 7, false, rect(690, 690, 710, 710)),
                    ],
                    Vec::new(),
                );
                let plan = design.tracks.as_mut().unwrap();
                plan.heuristic_weight = 4;
                plan.repair_heuristic_weight = Some(2);
                if case == 4 {
                    plan.routing_layers = Some([0, 1]);
                }
                let graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &limits).unwrap();
                let cells = Cells::new(design.die, design.tracks.as_ref().unwrap().gcell).unwrap();
                let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
                let terminals: Vec<_> = design.terminals.iter().collect();
                let mut plans = router.reserve(&terminals).unwrap();
                router.gmark.fill(1);
                router.gepoch = 1;
                for layer in 0..3 {
                    router
                        .spatial
                        .add_routed(Blockage {
                            layer,
                            rect: rect(design.die.lx, 390, design.die.ux, 410),
                            net: Some(9),
                        })
                        .unwrap();
                }
                router.heuristic_weight_override = outer;
                router.single_owner_stats = Some(SingleOwnerRepairStats::default());
                if case == 3 {
                    router.spatial.work = limits.max_comparisons;
                } else if case == 4 {
                    plans.get_mut(&terminals[0].pin).unwrap().top = router.graph.node(2, 0, 0);
                }
                let rips = BTreeMap::new();
                let request = owner_repair::Request {
                    config: &config,
                    net: 7,
                    terminals: &terminals,
                    plans: &plans,
                    strict: false,
                    rips: &rips,
                    round: 1,
                    failed_pin: terminals[1].pin,
                };
                let result = owner_repair::trial(
                    &mut router,
                    &request,
                    &mut owner_repair::Allocation::new(&config),
                    if case == 1 { 8 } else { 9 },
                    if case == 2 { 1 } else { 200_000 },
                );
                match case {
                    0 => assert!(matches!(result, Ok(Outcome::Routed(_, _)))),
                    1 => assert!(matches!(result, Ok(Outcome::Failed(_)))),
                    2 => assert!(matches!(result, Ok(Outcome::Limited(_)))),
                    3 => assert!(matches!(result, Err(crate::Error::Budget(_)))),
                    4 => assert!(
                        matches!(result, Err(crate::Error::Invalid(ref message)) if message.contains("NO_ROUTE"))
                    ),
                    _ => unreachable!(),
                }
                assert_eq!(router.heuristic_weight_override, outer);
                assert_eq!(router.detail_weight(false), outer.unwrap_or(4));
                assert_eq!(router.detail_weight(true), outer.unwrap_or(2));
                assert_eq!(
                    router.single_owner_stats.as_ref().unwrap().heuristic_weight,
                    Some(1)
                );
                assert!(router.allowed_victim.is_none());
                assert!(router.deferred_history.is_none());
                assert!(router.trial_search_limit.is_none());
                assert!(router.trial_expansion_limit.is_none());
            }
        }
    }

    #[test]
    fn post_soft_failure_restores_geometry_history_and_shared_allocation() {
        use crate::routing::{PostSoftRefinement, SingleOwnerRepairConfig};
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(690, 690, 710, 710)),
                terminal(4, 7, false, rect(890, 690, 910, 710)),
                terminal(2, 9, true, rect(890, 890, 910, 910)),
                terminal(3, 8, true, rect(790, 890, 810, 910)),
            ],
            Vec::new(),
        );
        let limits = limits();
        let terminals: Vec<_> = design.terminals.iter().filter(|t| t.net == 7).collect();
        let prepare = || {
            let graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &limits).unwrap();
            let cells = Cells::new(design.die, design.tracks.as_ref().unwrap().gcell).unwrap();
            let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
            let plans = router.reserve(&terminals).unwrap();
            router.gmark.fill(1);
            router.gepoch = 1;
            for layer in 0..3 {
                for (y, net) in [(390, 8), (590, 9)] {
                    router
                        .spatial
                        .add_routed(Blockage {
                            layer,
                            rect: rect(design.die.lx, y, design.die.ux, y + 20),
                            net: Some(net),
                        })
                        .unwrap();
                }
            }
            (router, plans)
        };
        let live_shapes = |router: &Router<'_>| {
            let value = serde_json::to_value(router.spatial.capture().unwrap()).unwrap();
            value["shapes"]
                .as_array()
                .unwrap()
                .iter()
                .zip(value["alive"].as_array().unwrap())
                .filter_map(|(shape, alive)| alive.as_bool().unwrap().then_some(shape.clone()))
                .collect::<Vec<_>>()
        };
        let rips = BTreeMap::new();
        let (mut baseline, plans) = prepare();
        let Outcome::Routed(original, original_victims) = baseline
            .route_net(7, &terminals, &plans, true, false, &rips, 1)
            .unwrap()
        else {
            panic!("two routed barriers must be rippable together");
        };
        assert_eq!(original_victims, [8, 9]);
        let history = baseline.history.capture().unwrap();
        assert!(
            !history.is_empty(),
            "fixture must exercise the history journal"
        );
        let shapes = live_shapes(&baseline);
        let baseline_expansions = baseline.expansions;
        let config = SingleOwnerRepairConfig {
            max_candidates: 4,
            max_frontier_nodes: 4096,
            first_search_expansions: 50_000,
            max_progress_candidates: 2,
            progress_search_expansions: 200_000,
            max_total_expansions: 1_000_000,
            post_soft_refinement: Some(PostSoftRefinement::SingleOwner),
            heuristic_weight: None,
        };
        let mut legacy = config.clone();
        legacy.post_soft_refinement = None;
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("post_soft_refinement").is_none());
        let decoded: SingleOwnerRepairConfig = serde_json::from_value(legacy_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), legacy_json);
        assert!(config.working_bytes(&limits, 3) > legacy.working_bytes(&limits, 3));
        for quota in [1, 1_000_000] {
            let config = SingleOwnerRepairConfig {
                max_total_expansions: quota,
                ..config.clone()
            };
            let (mut router, plans) = prepare();
            let mut allocation = owner_repair::Allocation::new(&config);
            let request = owner_repair::Request {
                config: &config,
                net: 7,
                terminals: &terminals,
                plans: &plans,
                strict: false,
                rips: &rips,
                round: 1,
                failed_pin: terminals[1].pin,
            };
            if quota == 1 {
                assert!(matches!(
                    router
                        .route_net(7, &terminals, &plans, false, false, &rips, 1)
                        .unwrap(),
                    Outcome::Failed(_)
                ));
                assert!(
                    owner_repair::run(&mut router, &request, &mut allocation)
                        .unwrap()
                        .is_none()
                );
            }
            let Outcome::Routed(route, victims) =
                owner_repair::soft(&mut router, &request, &mut allocation).unwrap()
            else {
                panic!("failed refinement must retain the completed fallback");
            };
            assert_eq!(route.wires, original.wires);
            assert_eq!(route.vias, original.vias);
            assert_eq!(victims, original_victims);
            assert_eq!(router.history.capture().unwrap(), history);
            assert_eq!(live_shapes(&router), shapes);
            assert!(router.recorded_history.is_none() && router.deferred_history.is_none());
            let stats = router.single_owner_stats.unwrap();
            assert!(stats.trial_expansions <= quota);
            let post = stats.post_soft_refinement.unwrap();
            assert_eq!(post.successes, 0);
            if quota == 1 {
                assert_eq!(
                    stats.trial_expansions, 1,
                    "pre and post share one allocation"
                );
                assert_eq!(post.attempts, 0);
                assert_eq!(post.quota_skips, 1);
            } else {
                assert_eq!(post.fallbacks, 1);
                assert_eq!(post.attempts, 2);
            }
        }
        let (mut router, plans) = prepare();
        router.expansions = limits.max_expansions - baseline_expansions;
        let mut allocation = owner_repair::Allocation::new(&config);
        let error = owner_repair::soft(
            &mut router,
            &owner_repair::Request {
                config: &config,
                net: 7,
                terminals: &terminals,
                plans: &plans,
                strict: false,
                rips: &rips,
                round: 1,
                failed_pin: terminals[1].pin,
            },
            &mut allocation,
        )
        .err()
        .expect("aggregate exhaustion must abort");
        assert!(
            error.to_string().contains("routing expansion limit: total"),
            "{error}"
        );
        assert!(router.expansions > limits.max_expansions);
        assert!(router.recorded_history.is_none() && router.deferred_history.is_none());
    }

    #[test]
    fn replay_preserves_compacted_shape_slots() {
        let design = conflict_fixture(&[[100, 100], [900, 900]]);
        let limits = limits();
        let mut spatial = Spatial::new(&design, &limits).unwrap();
        let blockage = |offset| Blockage {
            layer: 0,
            rect: rect(offset, 100, offset + 40, 140),
            net: Some(9),
        };
        let free = spatial.add_routed(blockage(180)).unwrap();
        let indexed_dead = spatial.add_routed(blockage(300)).unwrap();
        let live = spatial.add_routed(blockage(440)).unwrap();
        spatial.remove(free);
        spatial.compact_dead().unwrap();
        spatial.remove(indexed_dead);
        let mut snapshot = serde_json::to_value(spatial.capture().unwrap()).unwrap();
        let decode = |value: &serde_json::Value| serde_json::from_value(value.clone()).unwrap();
        let mut exact =
            Spatial::restore_capture(&design, &limits, decode(&snapshot), false).unwrap();
        assert_eq!(exact.footprint(), spatial.footprint());
        assert!(!exact.is_alive(indexed_dead) && exact.is_alive(live));
        assert_eq!(exact.add_routed(blockage(710)).unwrap(), free);

        // Old compacted snapshots retained shape IDs, but omitted the free list.
        snapshot.as_object_mut().unwrap().remove("free_offsets");
        assert!(Spatial::restore_capture(&design, &limits, decode(&snapshot), false).is_err());
        let mut rebuilt =
            Spatial::restore_capture(&design, &limits, decode(&snapshot), true).unwrap();
        assert!(!rebuilt.is_alive(indexed_dead) && rebuilt.is_alive(live));
        assert_eq!(rebuilt.add_routed(blockage(710)).unwrap(), free);
        assert_eq!(rebuilt.add_routed(blockage(810)).unwrap(), indexed_dead);
    }

    #[test]
    fn hard_replay_preserves_occupied_routes_and_requires_an_explicit_bound() {
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(690, 690, 710, 710)),
                terminal(2, 9, true, rect(890, 890, 910, 910)),
                terminal(3, 8, true, rect(790, 890, 810, 910)),
            ],
            Vec::new(),
        );
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "rustroad-hard-replay-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let snapshot = directory.join("state.json");
        let mut limits = limits();
        limits.max_hard_search_expansions = Some(100_000);
        limits.eager_repair_expansions = Some(100_000);
        limits.eager_repair_search_expansions = Some(10_000);
        limits.scouts = Some(crate::routing::ScoutLimits {
            wide_hard_expansions: 1_000,
            soft_expansions: 1_000,
            reuse_expansions: 1_000,
            fast_expansions: 1_000,
            owner_first_expansions: 1_000,
            owner_progress_expansions: 1_000,
            first_pass_expansions: None,
        });
        limits.replay = Some(replay::ReplayCapture {
            path: snapshot.clone(),
            net: Some(7),
            round: Some(7),
            max_bytes: 1 << 20,
            phase: replay::ReplayPhase::PreSoft,
        });
        let graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &limits).unwrap();
        let cells = Cells::new(design.die, design.tracks.as_ref().unwrap().gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let terminals: Vec<_> = design.terminals.iter().filter(|t| t.net == 7).collect();
        let plans = router.reserve(&terminals).unwrap();
        router.gmark.fill(1);
        router.gepoch = 1;
        for layer in 0..3 {
            router
                .spatial
                .add_routed(Blockage {
                    layer,
                    rect: rect(design.die.lx, 390, design.die.ux, 410),
                    net: Some(9),
                })
                .unwrap();
        }
        replay::capture_if_requested(&router, 7, &terminals, &plans, false, &BTreeMap::new(), 7)
            .unwrap();
        let original = std::fs::read(&snapshot).unwrap();
        let soft = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions::default(),
        )
        .unwrap();
        assert_eq!(soft.search_mode, "soft_ripup");
        assert_eq!(soft.status, "routed");
        assert_eq!(soft.victims, [9]);
        let hard = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                max_search_expansions: Some(limits.max_search_expansions),
                hard_search: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hard.search_mode, "hard_no_ripup");
        assert_eq!(hard.status, "no_route");
        assert!(hard.victims.is_empty() && hard.wires.is_none());
        let traced = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                max_search_expansions: Some(limits.max_search_expansions),
                hard_search: true,
                probe_search_frontier: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(traced.status, hard.status);
        assert_eq!(traced.expansions_after, hard.expansions_after);
        assert!(!traced.search_frontier.unwrap().is_empty());
        assert!(traced.search_frontier_work.unwrap() > 0);
        assert!(
            traced
                .boundary_owners
                .unwrap()
                .iter()
                .any(|row| row.net == 9)
        );
        let stage_config = crate::routing::SingleOwnerRepairConfig {
            max_candidates: 4,
            max_frontier_nodes: 4096,
            first_search_expansions: 50_000,
            max_progress_candidates: 2,
            progress_search_expansions: 200_000,
            max_total_expansions: 1_000_000,
            post_soft_refinement: None,
            heuristic_weight: None,
        };
        let selected = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                single_owner_repair: Some(stage_config.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(selected.status, "routed");
        assert_eq!(selected.victims, [9]);
        let stats = selected.single_owner_repair.unwrap();
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.attempts, 1);
        assert!(
            stats.trial_expansions > 0
                && stats.trial_expansions <= stage_config.max_total_expansions
        );
        assert!(stats.committed_history_updates > 0);
        let fallback = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                single_owner_repair: Some(crate::routing::SingleOwnerRepairConfig {
                    max_total_expansions: 1,
                    ..stage_config.clone()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            fallback.status, "routed",
            "local allocation falls back without resetting the global ledger"
        );
        let stats = fallback.single_owner_repair.unwrap();
        assert_eq!(stats.trial_expansions, 1);
        assert_eq!(stats.successes, 0);
        assert_eq!(stats.committed_history_updates, 0);
        assert_eq!(stats.local_budget_exhaustions, 1);
        for invalid in [
            crate::routing::SingleOwnerRepairConfig {
                max_candidates: 17,
                ..stage_config.clone()
            },
            crate::routing::SingleOwnerRepairConfig {
                max_frontier_nodes: 0,
                ..stage_config.clone()
            },
            crate::routing::SingleOwnerRepairConfig {
                first_search_expansions: 500001,
                ..stage_config.clone()
            },
            crate::routing::SingleOwnerRepairConfig {
                max_total_expansions: 20000001,
                ..stage_config.clone()
            },
        ] {
            assert!(invalid.validate(&limits).is_err());
        }
        assert!(
            serde_json::to_value(design.tracks.as_ref().unwrap())
                .unwrap()
                .get("single_owner_repair")
                .is_none()
        );
        for (owner, expected) in [(9, "routed"), (8, "no_route")] {
            let single = crate::routing::replay_route(
                &design,
                &limits,
                &snapshot,
                &replay::ReplayOptions {
                    max_search_expansions: Some(limits.max_search_expansions),
                    allowed_victim: Some(owner),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(single.search_mode, "soft_single_owner");
            assert_eq!(single.status, expected);
            assert!(single.victims.iter().all(|&net| net == owner));
            if owner == 9 {
                assert_eq!(single.victims, [9]);
            }
        }
        let limited = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                max_search_expansions: Some(1),
                hard_search: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(limited.status, "budget_exceeded");
        for options in [
            replay::ReplayOptions {
                reconnect_victims: vec![9, 9],
                max_search_expansions: Some(1_000),
                ..Default::default()
            },
            replay::ReplayOptions {
                reconnect_victims: vec![8, 9],
                ..Default::default()
            },
            replay::ReplayOptions {
                hard_search: true,
                ..Default::default()
            },
            replay::ReplayOptions {
                hard_search: true,
                probe_terminals: true,
                max_search_expansions: Some(limits.max_search_expansions),
                ..Default::default()
            },
            replay::ReplayOptions {
                probe_search_frontier: true,
                ..Default::default()
            },
            replay::ReplayOptions {
                allowed_victim: Some(9),
                ..Default::default()
            },
            replay::ReplayOptions {
                allowed_victim: Some(7),
                max_search_expansions: Some(limits.max_search_expansions),
                ..Default::default()
            },
            replay::ReplayOptions {
                allowed_victim: Some(u32::MAX),
                max_search_expansions: Some(limits.max_search_expansions),
                ..Default::default()
            },
            replay::ReplayOptions {
                allowed_victim: Some(9),
                hard_search: true,
                max_search_expansions: Some(limits.max_search_expansions),
                ..Default::default()
            },
        ] {
            assert!(crate::routing::replay_route(&design, &limits, &snapshot, &options).is_err());
        }
        assert_eq!(original, std::fs::read(&snapshot).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn exact_replay_roundtrips_one_search_and_rejects_stale_or_excessive_state() {
        let design = input(
            vec![
                terminal(0, 7, true, rect(90, 90, 110, 110)),
                terminal(1, 7, false, rect(690, 690, 710, 710)),
            ],
            Vec::new(),
        );
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("rustroad-replay-{}-{unique}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let snapshot = directory.join("state.json");
        let mut limits = limits();
        limits.replay = Some(replay::ReplayCapture {
            path: snapshot.clone(),
            net: Some(7),
            round: Some(7),
            max_bytes: 1 << 20,
            phase: replay::ReplayPhase::PreSoft,
        });
        let graph = Graph::new(&design, design.tracks.as_ref().unwrap(), &limits).unwrap();
        let cells = Cells::new(design.die, design.tracks.as_ref().unwrap().gcell).unwrap();
        let mut router = Router::prepared(&design, &limits, graph, cells).unwrap();
        let terminals: Vec<_> = design.terminals.iter().collect();
        let plans = router.reserve(&terminals).unwrap();
        router.gmark.fill(1);
        router.gepoch = 1;
        let before = (router.spatial.work, router.expansions);
        replay::capture_if_requested(&router, 7, &terminals, &plans, false, &BTreeMap::new(), 7)
            .unwrap();
        assert_eq!(
            before,
            (router.spatial.work, router.expansions),
            "capture must not consume routing state"
        );
        let original = std::fs::read(&snapshot).unwrap();
        let probe = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions {
                probe_terminals: true,
                heuristic_weight: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(probe.status, "geometry_probed");
        assert_eq!(probe.expansions_before, probe.expansions_after);
        assert!(probe.wires.is_none() && probe.vias.is_none());
        assert_eq!(probe.configured_heuristic_weight, 1);
        assert_eq!(probe.used_heuristic_weight, 2);
        let probes = probe.terminal_probes.unwrap();
        assert_eq!(probes.len(), 2);
        assert!(probes.iter().all(|p| !p.neighbors.is_empty()));
        assert!(probes.iter().flat_map(|p| &p.neighbors).any(|p| {
            p.geometry == "clear_or_rippable" && p.in_guide && p.routing_layer_allowed
        }));
        assert_eq!(original, std::fs::read(&snapshot).unwrap());
        for weight in [0, 17] {
            assert!(
                crate::routing::replay_route(
                    &design,
                    &limits,
                    &snapshot,
                    &replay::ReplayOptions {
                        heuristic_weight: Some(weight),
                        ..Default::default()
                    },
                )
                .is_err()
            );
        }
        let mut legacy: serde_json::Value = serde_json::from_slice(&original).unwrap();
        legacy.as_object_mut().unwrap().remove("phase");
        legacy.as_object_mut().unwrap().remove("failed_pin");
        let legacy_path = directory.join("legacy-pre-soft.json");
        std::fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let legacy_report = crate::routing::replay_route(
            &design,
            &limits,
            &legacy_path,
            &replay::ReplayOptions::default(),
        )
        .unwrap();
        assert_eq!(
            legacy_report.comparisons_before, before.0,
            "legacy restoration must not charge the reconstructed spatial index twice"
        );
        assert_eq!(legacy_report.source_phase, replay::ReplayPhase::PreSoft);
        assert!(legacy_report.source_failed_pin.is_none());
        assert!(
            replay::capture_if_requested(
                &router,
                7,
                &terminals,
                &plans,
                false,
                &BTreeMap::new(),
                7
            )
            .is_err(),
            "published snapshots cannot be overwritten"
        );
        assert_eq!(original, std::fs::read(&snapshot).unwrap());
        let Outcome::Routed(direct, victims) = router
            .route_net(7, &terminals, &plans, true, false, &BTreeMap::new(), 7)
            .unwrap()
        else {
            panic!("small direct search must route");
        };
        let report = crate::routing::replay_route(
            &design,
            &limits,
            &snapshot,
            &replay::ReplayOptions::default(),
        )
        .unwrap();
        assert_eq!(report.status, "routed");
        assert_eq!(report.wires.as_ref().unwrap(), &direct.wires);
        assert_eq!(report.vias.as_ref().unwrap(), &direct.vias);
        assert_eq!(report.victims, victims);
        let mut outer = limits.clone();
        outer.max_comparisons += 100;
        outer.max_expansions += 100;
        let bounded = crate::routing::replay_route(
            &design,
            &outer,
            &snapshot,
            &replay::ReplayOptions::default(),
        )
        .unwrap();
        assert_eq!(
            bounded.wires, report.wires,
            "batch ledger must retain captured smaller budgets"
        );
        outer.max_comparisons = limits.max_comparisons - 1;
        assert!(
            crate::routing::replay_route(
                &design,
                &outer,
                &snapshot,
                &replay::ReplayOptions::default()
            )
            .unwrap_err()
            .to_string()
            .contains("REPLAY_LIMITS_CHANGED")
        );

        let mut changed = design;
        changed.grid = 10;
        assert!(
            crate::routing::replay_route(
                &changed,
                &limits,
                &snapshot,
                &replay::ReplayOptions::default()
            )
            .unwrap_err()
            .to_string()
            .contains("REPLAY_INPUT_CHANGED")
        );
        let oversized = directory.join("oversized.json");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len((512 << 20) + 1)
            .unwrap();
        assert!(matches!(
            crate::routing::replay_route(
                &changed,
                &limits,
                &oversized,
                &replay::ReplayOptions::default()
            ),
            Err(crate::Error::Budget(_))
        ));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
