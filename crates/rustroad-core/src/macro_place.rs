// SPDX-License-Identifier: Apache-2.0
//! Hierarchical dataflow-aware auto macro placement (`rustroad macro-place`).
//!
//! * Multi-level dataflow-aware netlist coarsening into `<= max_clusters`
//!   weighted physical clusters while preserving hard macros as distinct
//!   rectangular movable blocks with exact pin offsets and allowed orientations.
//! * Mixed-size force-directed seeding + deterministic Simulated Annealing (SA)
//!   optimizing weighted macro+cluster+IO HPWL, macro-to-IO affinity,
//!   peripheral alignment, and exact-DBU halo/channel clearance.
//! * Exact-DBU site/row legalization, 0-overlap and in-core verification,
//!   automatic `cut-rows` generation, and macro-ring halo metadata.
//!
//! All coordinates are exact integer DBU (`i64`, widened to `i128` for products
//! and areas). Every operation is bounded by [`MacroPlaceLimits`] and is
//! bit-exact deterministic across repeated runs and thread counts.
#![deny(unsafe_code)]

use crate::fixed::{self, FixedPlacement};
use crate::{Cell, Design, Error, Orientation, Rect, Result, Row, Site, valid_object_name};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

/// Resource limits bounding memory and runtime for auto macro placement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroPlaceLimits {
    pub max_macros: usize,
    pub max_cells: usize,
    pub max_nets: usize,
    pub max_pins: usize,
    pub max_clusters: usize,
    pub max_sa_steps: usize,
    pub max_refine_iters: usize,
    pub max_work: u64,
}

impl Default for MacroPlaceLimits {
    fn default() -> Self {
        Self {
            max_macros: 4096,
            max_cells: 1_000_000,
            max_nets: 2_000_000,
            max_pins: 8_000_000,
            max_clusters: 4096,
            max_sa_steps: 500_000,
            max_refine_iters: 128,
            max_work: 200_000_000,
        }
    }
}

/// Hard macro block to place inside `core_area`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroSpec {
    pub name: String,
    pub master: String,
    pub width_dbu: i64,
    pub height_dbu: i64,
    /// Optional per-macro halo override; effective halo is `max(config.halo_dbu, halo_dbu)`.
    #[serde(default)]
    pub halo_dbu: i64,
    /// Allowed DEF orientations that preserve width and height. Empty defaults to `[N, FS]`.
    #[serde(default)]
    pub allowed_orientations: Vec<Orientation>,
    /// Optional prior/seed placement from an input floorplan (used for `hpwl_before_dbu`).
    #[serde(default)]
    pub initial_placement: Option<FixedPlacement>,
    /// Routing layers obstructed internally by the macro (from LEF `OBS`).
    #[serde(default)]
    pub blocked_layers: Vec<String>,
}

/// Standard-cell instance summary used for dataflow clustering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StdCellSpec {
    pub width_dbu: i64,
    pub height_dbu: i64,
}

/// Fixed I/O pin anchor in exact DBU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoAnchor {
    pub name: String,
    pub at_dbu: [i64; 2],
}

/// Pin endpoint on a netlist hyperedge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacroPlacePin {
    /// Pin on hard macro `macro_idx`, with relative offset `[dx, dy]` in `N` orientation.
    Macro {
        macro_idx: usize,
        pin_offset: [i64; 2],
    },
    /// Standard-cell instance index.
    Cell(usize),
    /// Fixed top-level I/O pin anchor coordinate in DBU.
    Io([i64; 2]),
}

/// Hypernet connecting macros, standard cells, and/or I/O pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperNet {
    pub weight: u32,
    pub pins: Vec<MacroPlacePin>,
}

/// Configuration for [`place_macros`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MacroPlaceConfig {
    pub design_name: String,
    pub units_per_micron: u32,
    pub die_area: Rect,
    pub core_area: Rect,
    pub site: Site,
    pub rows: Vec<Row>,
    pub halo_dbu: i64,
    pub channel_dbu: i64,
    pub peripheral_weight: f64,
    pub seed: u64,
    pub max_clusters: usize,
    /// Maximum pins on a single net considered for wirelength/clustering (skips global clocks/resets).
    pub max_net_pins: usize,
}

/// Input problem to the hierarchical auto macro placer.
#[derive(Clone, Debug)]
pub struct MacroPlaceProblem {
    pub config: MacroPlaceConfig,
    pub macros: Vec<MacroSpec>,
    pub stdcells: Vec<StdCellSpec>,
    pub ios: Vec<IoAnchor>,
    pub nets: Vec<HyperNet>,
}

/// Macro-ring halo and routing-blockage metadata emitted per placed macro.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroHaloMetadata {
    pub instance: String,
    pub master: String,
    pub footprint_dbu: Rect,
    pub halo_box_dbu: Rect,
    pub ring_box_dbu: Rect,
    pub orientation: Orientation,
    pub halo_dbu: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_layers: Vec<String>,
}

/// Output of [`place_macros`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroPlaceOutcome {
    pub macro_placements: BTreeMap<String, FixedPlacement>,
    pub cut_rows: Vec<Row>,
    pub cut_row_count: usize,
    pub macro_ring_halos: Vec<MacroHaloMetadata>,
    pub narrow_channel_blockages: Vec<Rect>,
    pub cluster_count: usize,
    pub stdcell_count: usize,
    pub macro_count: usize,
    pub hpwl_before_dbu: u64,
    pub hpwl_after_dbu: u64,
    pub overlap_count: usize,
    pub out_of_bounds_count: usize,
    pub min_channel_dbu: i64,
    pub full_width_rows: usize,
    pub work_units: u64,
    pub deterministic_hash: String,
}

struct WorkMeter {
    used: u64,
    max: u64,
}

impl WorkMeter {
    fn new(max: u64) -> Self {
        Self { used: 0, max }
    }

    fn charge(&mut self, units: u64) -> Result<()> {
        let next = self
            .used
            .checked_add(units)
            .filter(|&v| v <= self.max)
            .ok_or_else(|| {
                Error::Budget("MACRO_PLACE_WORK_LIMIT: macro placement work budget exceeded".into())
            })?;
        self.used = next;
        Ok(())
    }
}

/// Deterministic SplitMix64 PRNG (zero OS entropy, independent of thread count).
#[derive(Clone, Copy, Debug)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() % (upper as u64)) as usize
    }

    fn next_f64(&mut self) -> f64 {
        // 53 bits of deterministic uniform precision in [0, 1).
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[derive(Clone, Copy, Debug)]
struct MacroBody {
    width: i64,
    height: i64,
    halo: i64,
    orientations: u8,
    min_x: i64,
    max_x: i64,
    min_y: i64,
    max_y: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacroPose {
    x: i64,
    y: i64,
    orient: Orientation,
}

#[derive(Clone, Debug)]
struct Cluster {
    area: i128,
}

#[derive(Clone, Copy, Debug)]
enum CoarsePin {
    Macro {
        macro_idx: u32,
        pin_offset: [i64; 2],
    },
    Cluster(u32),
    Io([i64; 2]),
}

#[derive(Clone, Debug)]
struct CoarseNet {
    weight: u64,
    has_io: bool,
    has_macro: bool,
    pins: Vec<CoarsePin>,
}

struct CoarseGraph {
    clusters: Vec<Cluster>,
    nets: Vec<CoarseNet>,
    macro_nets: Vec<Vec<usize>>,
    cluster_nets: Vec<Vec<usize>>,
    /// Multi-hop dataflow affinity edges `(macro_a, macro_b, weight)` discovered by
    /// bounded BFS across low-fanout stdcell paths (excluding global broadcast buses).
    macro_affinity: Vec<(u32, u32, u64)>,
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

fn budget(msg: impl Into<String>) -> Error {
    Error::Budget(msg.into())
}

fn snap_to_grid(val: i64, origin: i64, step: i64) -> i64 {
    let delta = i128::from(val) - i128::from(origin);
    let s = i128::from(step);
    let snapped = i128::from(origin) + ((delta + s.div_euclid(2)).div_euclid(s)) * s;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn snap_ceil(val: i64, origin: i64, step: i64) -> i64 {
    let delta = i128::from(val) - i128::from(origin);
    let s = i128::from(step);
    let snapped = i128::from(origin) + (delta + s - 1).div_euclid(s) * s;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn snap_floor(val: i64, origin: i64, step: i64) -> i64 {
    let delta = i128::from(val) - i128::from(origin);
    let s = i128::from(step);
    let snapped = i128::from(origin) + delta.div_euclid(s) * s;
    snapped.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

impl MacroBody {
    fn allows(self, o: Orientation) -> bool {
        self.orientations & (1 << o.index()) != 0
    }

    fn preferred(self, o: Orientation) -> Orientation {
        if self.allows(o) {
            return o;
        }
        let mirrored = o.with_mirrored_x(!o.is_mirrored_x());
        if self.allows(mirrored) {
            return mirrored;
        }
        Orientation::ALL[self.orientations.trailing_zeros() as usize]
    }

    fn next(self, o: Orientation) -> Orientation {
        for step in 1..4 {
            let other = Orientation::ALL[(o.index() + step) % 4];
            if self.allows(other) {
                return other;
            }
        }
        o
    }
}

fn transform_pin(pose: MacroPose, body: MacroBody, offset: [i64; 2]) -> [i64; 2] {
    let x = if pose.orient.is_mirrored_x() {
        body.width.saturating_sub(offset[0])
    } else {
        offset[0]
    };
    let y = if pose.orient.is_flipped_y() {
        body.height.saturating_sub(offset[1])
    } else {
        offset[1]
    };
    [pose.x.saturating_add(x), pose.y.saturating_add(y)]
}

fn macro_envelope(pose: MacroPose, body: MacroBody) -> Rect {
    Rect {
        lx: pose.x.saturating_sub(body.halo),
        ly: pose.y.saturating_sub(body.halo),
        ux: pose.x.saturating_add(body.width).saturating_add(body.halo),
        uy: pose.y.saturating_add(body.height).saturating_add(body.halo),
    }
}

fn macro_footprint(pose: MacroPose, body: MacroBody) -> Rect {
    Rect {
        lx: pose.x,
        ly: pose.y,
        ux: pose.x.saturating_add(body.width),
        uy: pose.y.saturating_add(body.height),
    }
}

/// Pairwise overlap area in DBU^2 between two macros inflated to require at least
/// `max(body_a.halo + body_b.halo, channel_dbu)` edge-to-edge separation.
fn pair_clearance_overlap(
    pa: MacroPose,
    ba: MacroBody,
    pb: MacroPose,
    bb: MacroBody,
    channel_dbu: i64,
) -> i128 {
    let req_gap = (i128::from(ba.halo) + i128::from(bb.halo)).max(i128::from(channel_dbu));
    let ax0 = i128::from(pa.x);
    let ay0 = i128::from(pa.y);
    let ax1 = ax0 + i128::from(ba.width);
    let ay1 = ay0 + i128::from(ba.height);
    let bx0 = i128::from(pb.x);
    let by0 = i128::from(pb.y);
    let bx1 = bx0 + i128::from(bb.width);
    let by1 = by0 + i128::from(bb.height);

    // Edge-to-edge gap along x and y: negative means overlapping footprints.
    let gap_x = (bx0 - ax1).max(ax0 - bx1);
    let gap_y = (by0 - ay1).max(ay0 - by1);
    if gap_x >= req_gap || gap_y >= req_gap {
        return 0;
    }
    let pen_x = req_gap - gap_x;
    let pen_y = req_gap - gap_y;
    pen_x.saturating_mul(pen_y)
}

/// Edge-to-edge Chebyshev separation between two macro footprints (negative if overlapping).
fn pair_edge_gap(pa: MacroPose, ba: MacroBody, pb: MacroPose, bb: MacroBody) -> i64 {
    let gap_x = (i128::from(pb.x) - (i128::from(pa.x) + i128::from(ba.width)))
        .max(i128::from(pa.x) - (i128::from(pb.x) + i128::from(bb.width)));
    let gap_y = (i128::from(pb.y) - (i128::from(pa.y) + i128::from(ba.height)))
        .max(i128::from(pa.y) - (i128::from(pb.y) + i128::from(bb.height)));
    gap_x
        .max(gap_y)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn validate_problem(problem: &MacroPlaceProblem, limits: &MacroPlaceLimits) -> Result<()> {
    let cfg = &problem.config;
    if !valid_object_name(&cfg.design_name) || cfg.units_per_micron == 0 {
        return Err(invalid("invalid macro-place design name or units"));
    }
    if cfg.site.width <= 0 || cfg.site.height <= 0 || !valid_object_name(&cfg.site.name) {
        return Err(invalid("invalid placement site dimensions"));
    }
    if cfg.die_area.lx >= cfg.die_area.ux
        || cfg.die_area.ly >= cfg.die_area.uy
        || cfg.core_area.lx >= cfg.core_area.ux
        || cfg.core_area.ly >= cfg.core_area.uy
        || cfg.core_area.lx < cfg.die_area.lx
        || cfg.core_area.ly < cfg.die_area.ly
        || cfg.core_area.ux > cfg.die_area.ux
        || cfg.core_area.uy > cfg.die_area.uy
    {
        return Err(invalid(
            "core_area must be a nonempty rectangle inside die_area",
        ));
    }
    if cfg.rows.is_empty() {
        return Err(invalid(
            "macro placement requires at least one placement row",
        ));
    }
    if cfg.halo_dbu < 0 || cfg.channel_dbu < 0 {
        return Err(invalid("halo_dbu and channel_dbu must be nonnegative"));
    }
    if !cfg.peripheral_weight.is_finite() || !(0.0..=100.0).contains(&cfg.peripheral_weight) {
        return Err(invalid("peripheral_weight must be finite in 0.0..=100.0"));
    }
    if cfg.max_clusters == 0 || cfg.max_clusters > limits.max_clusters {
        return Err(budget("max_clusters exceeds configured limit"));
    }
    if problem.macros.len() > limits.max_macros {
        return Err(budget("MACRO_PLACE_LIMIT: macro count exceeds max_macros"));
    }
    if problem.stdcells.len() > limits.max_cells {
        return Err(budget("MACRO_PLACE_LIMIT: stdcell count exceeds max_cells"));
    }
    if problem.nets.len() > limits.max_nets {
        return Err(budget("MACRO_PLACE_LIMIT: net count exceeds max_nets"));
    }
    let total_pins: usize = problem
        .nets
        .iter()
        .try_fold(0usize, |acc, n| acc.checked_add(n.pins.len()))
        .ok_or_else(|| budget("MACRO_PLACE_LIMIT: pin count overflow"))?;
    if total_pins > limits.max_pins {
        return Err(budget("MACRO_PLACE_LIMIT: pin count exceeds max_pins"));
    }
    for m in &problem.macros {
        if !valid_object_name(&m.name) || !valid_object_name(&m.master) {
            return Err(invalid(format!("invalid macro name/master {}", m.name)));
        }
        if m.width_dbu <= 0 || m.height_dbu <= 0 || m.halo_dbu < 0 {
            return Err(invalid(format!("invalid macro geometry for {}", m.name)));
        }
    }
    for c in &problem.stdcells {
        if c.width_dbu <= 0 || c.height_dbu <= 0 {
            return Err(invalid("nonpositive stdcell dimension"));
        }
    }
    Ok(())
}

/// Multi-level dataflow-aware coarsening of stdcells into `<= max_clusters` clusters.
/// Strictly O((V + E) log V) using flat CSR arrays and reusable scratch buffers.
fn coarsen_netlist(problem: &MacroPlaceProblem, work: &mut WorkMeter) -> Result<CoarseGraph> {
    let n_cells = problem.stdcells.len();
    let n_macros = problem.macros.len();
    let max_net_pins = problem.config.max_net_pins.max(2);
    let user_cap = problem.config.max_clusters.max(1);
    let target_clusters = if n_macros > 0 {
        (n_macros.saturating_mul(8))
            .clamp(32, user_cap)
            .min(n_cells.max(1))
    } else {
        user_cap
    };

    // 1. Build initial flat cell-to-net CSR and compute 2-hop dataflow macro affinity.
    let mut cell_deg = vec![0usize; n_cells];
    let mut active_nets = Vec::new();
    for (ni, net) in problem.nets.iter().enumerate() {
        work.charge(1)?;
        if net.pins.len() < 2 || net.pins.len() > max_net_pins {
            continue;
        }
        active_nets.push(ni);
        for &p in &net.pins {
            if let MacroPlacePin::Cell(c) = p
                && c < n_cells
            {
                cell_deg[c] += 1;
            }
        }
    }

    let mut cell_net_off = Vec::with_capacity(n_cells + 1);
    cell_net_off.push(0usize);
    for &d in &cell_deg {
        cell_net_off.push(cell_net_off.last().copied().unwrap() + d);
    }
    let mut cell_nets = vec![0u32; *cell_net_off.last().unwrap()];
    let mut cursor = cell_net_off[..n_cells].to_vec();
    for (local_ni, &ni) in active_nets.iter().enumerate() {
        for &p in &problem.nets[ni].pins {
            if let MacroPlacePin::Cell(c) = p
                && c < n_cells
            {
                cell_nets[cursor[c]] = local_ni as u32;
                cursor[c] += 1;
            }
        }
    }

    // 2-hop deterministic BFS from each macro to tag each cell with its primary dataflow macro.
    let mut cell_macro: Vec<Option<u32>> = vec![None; n_cells];
    let mut cell_hop: Vec<u8> = vec![u8::MAX; n_cells];
    if n_macros > 0 && n_cells > 0 {
        let mut queue: VecDeque<(usize, u32, u8)> = VecDeque::new();
        for &ni in &active_nets {
            let net = &problem.nets[ni];
            let mut first_macro: Option<u32> = None;
            for &p in &net.pins {
                if let MacroPlacePin::Macro { macro_idx, .. } = p {
                    let m = macro_idx as u32;
                    first_macro = Some(first_macro.map_or(m, |old| old.min(m)));
                }
            }
            if let Some(m) = first_macro {
                for &p in &net.pins {
                    if let MacroPlacePin::Cell(c) = p
                        && c < n_cells
                    {
                        work.charge(1)?;
                        if cell_hop[c] > 1 || (cell_hop[c] == 1 && cell_macro[c] > Some(m)) {
                            cell_hop[c] = 1;
                            cell_macro[c] = Some(m);
                            queue.push_back((c, m, 1));
                        }
                    }
                }
            }
        }
        while let Some((c, m, hop)) = queue.pop_front() {
            if hop >= 2 {
                continue;
            }
            for &local_ni in &cell_nets[cell_net_off[c]..cell_net_off[c + 1]] {
                let net = &problem.nets[active_nets[local_ni as usize]];
                if net.pins.len() > 32 {
                    continue;
                }
                for &p in &net.pins {
                    if let MacroPlacePin::Cell(nb) = p
                        && nb < n_cells
                    {
                        work.charge(1)?;
                        let next_hop = hop + 1;
                        if cell_hop[nb] > next_hop
                            || (cell_hop[nb] == next_hop && cell_macro[nb] > Some(m))
                        {
                            cell_hop[nb] = next_hop;
                            cell_macro[nb] = Some(m);
                        }
                    }
                }
            }
        }
    }

    // Initialize cluster state: 1 stdcell = 1 cluster before coarsening.
    let mut cluster_of_cell: Vec<u32> = (0..n_cells as u32).collect();
    let mut cluster_area: Vec<i128> = problem
        .stdcells
        .iter()
        .map(|c| i128::from(c.width_dbu) * i128::from(c.height_dbu))
        .collect();
    let mut cluster_macro: Vec<Option<u32>> = cell_macro;
    let total_stdcell_area: i128 = cluster_area.iter().copied().sum();
    let mut num_clusters = n_cells;

    // Build deduplicated cell-only hyperedges for coarsening passes.
    let mut level_nets: Vec<(u32, Vec<u32>)> = Vec::with_capacity(active_nets.len());
    for &ni in &active_nets {
        let net = &problem.nets[ni];
        let mut members: Vec<u32> = net
            .pins
            .iter()
            .filter_map(|p| match *p {
                MacroPlacePin::Cell(c) if c < n_cells => Some(c as u32),
                _ => None,
            })
            .collect();
        members.sort_unstable();
        members.dedup();
        if members.len() >= 2 && members.len() <= 64 {
            level_nets.push((net.weight.max(1), members));
        }
    }

    // Multi-level heavy-edge dataflow-aware coarsening until num_clusters <= target_clusters.
    let max_cluster_area = if target_clusters > 0 && total_stdcell_area > 0 {
        ((total_stdcell_area / (target_clusters as i128)) * 3 / 2).max(1)
    } else {
        i128::MAX
    };

    let mut level = 0usize;
    while num_clusters > target_clusters && level < 32 {
        level += 1;
        work.charge(num_clusters as u64)?;

        // Build CSR cluster -> level_net index.
        let mut deg = vec![0usize; num_clusters];
        for (_, members) in &level_nets {
            for &u in members {
                deg[u as usize] += 1;
            }
        }
        let mut off = Vec::with_capacity(num_clusters + 1);
        off.push(0usize);
        for &d in &deg {
            off.push(off.last().copied().unwrap() + d);
        }
        let mut inc = vec![0u32; *off.last().unwrap()];
        let mut pos = off[..num_clusters].to_vec();
        for (ni, (_, members)) in level_nets.iter().enumerate() {
            for &u in members {
                let ui = u as usize;
                inc[pos[ui]] = ni as u32;
                pos[ui] += 1;
            }
        }

        let mut matched = vec![false; num_clusters];
        let mut remap = vec![u32::MAX; num_clusters];
        let mut new_area = Vec::with_capacity(num_clusters.div_ceil(2));
        let mut new_macro = Vec::with_capacity(num_clusters.div_ceil(2));

        // Reusable O(deg) scratch buffer to accumulate neighbor affinities without HashMap overhead.
        let mut scores = vec![0.0f64; num_clusters];
        let mut touched: Vec<usize> = Vec::with_capacity(64);
        // Relax area cap slightly on later passes if needed so we always reach target_clusters.
        let area_cap = if level > 12 {
            max_cluster_area.saturating_mul(1i128 << (level - 12).min(10))
        } else {
            max_cluster_area
        };

        let mut remaining_needed = num_clusters.saturating_sub(target_clusters);

        for u in 0..num_clusters {
            if matched[u] {
                continue;
            }
            if remaining_needed == 0 {
                let id = new_area.len() as u32;
                matched[u] = true;
                remap[u] = id;
                new_area.push(cluster_area[u]);
                new_macro.push(cluster_macro[u]);
                continue;
            }
            touched.clear();
            let u_area = cluster_area[u];
            let u_mac = cluster_macro[u];
            for &ni in &inc[off[u]..off[u + 1]] {
                let (w, ref members) = level_nets[ni as usize];
                let contrib = f64::from(w) / ((members.len() - 1) as f64);
                work.charge(members.len() as u64)?;
                for &v_u32 in members {
                    let v = v_u32 as usize;
                    if v == u || matched[v] {
                        continue;
                    }
                    if u_area + cluster_area[v] > area_cap {
                        continue;
                    }
                    if scores[v] == 0.0 {
                        touched.push(v);
                    }
                    scores[v] += contrib;
                }
            }

            let mut best: Option<(f64, usize)> = None;
            for &v in &touched {
                let mult = match (u_mac, cluster_macro[v]) {
                    (Some(a), Some(b)) if a == b => 2.5,
                    (Some(_), Some(_)) => 0.35,
                    (Some(_), None) | (None, Some(_)) => 1.1,
                    (None, None) => 1.0,
                };
                let s = scores[v] * mult;
                scores[v] = 0.0;
                if best.is_none_or(|(bs, bv)| s > bs || (s == bs && v < bv)) {
                    best = Some((s, v));
                }
            }

            let id = new_area.len() as u32;
            matched[u] = true;
            remap[u] = id;
            if let Some((_, v)) = best {
                matched[v] = true;
                remap[v] = id;
                new_area.push(u_area + cluster_area[v]);
                new_macro.push(u_mac.or(cluster_macro[v]));
                remaining_needed = remaining_needed.saturating_sub(1);
            } else {
                new_area.push(u_area);
                new_macro.push(u_mac);
            }
        }

        // If graph-edge coarsening couldn't shrink further (disconnected logic islands),
        // pair adjacent unmatched clusters sharing the same dataflow macro affinity.
        if new_area.len() == num_clusters && num_clusters > target_clusters {
            let mut order: Vec<usize> = (0..num_clusters).collect();
            order.sort_by_key(|&u| (cluster_macro[u], cluster_area[u], u));
            new_area.clear();
            new_macro.clear();
            let mut idx = 0usize;
            let mut merges_left = num_clusters - target_clusters;
            while idx < order.len() {
                let id = new_area.len() as u32;
                let u = order[idx];
                remap[u] = id;
                if idx + 1 < order.len() && merges_left > 0 {
                    let v = order[idx + 1];
                    remap[v] = id;
                    new_area.push(cluster_area[u] + cluster_area[v]);
                    new_macro.push(cluster_macro[u].or(cluster_macro[v]));
                    merges_left -= 1;
                    idx += 2;
                } else {
                    new_area.push(cluster_area[u]);
                    new_macro.push(cluster_macro[u]);
                    idx += 1;
                }
            }
        }

        for cid in &mut cluster_of_cell {
            *cid = remap[*cid as usize];
        }
        cluster_area = new_area;
        cluster_macro = new_macro;
        num_clusters = cluster_area.len();

        // Contract hyperedges for next level.
        let mut next_nets = Vec::with_capacity(level_nets.len());
        for (w, mut members) in level_nets {
            for m in &mut members {
                *m = remap[*m as usize];
            }
            members.sort_unstable();
            members.dedup();
            if members.len() >= 2 {
                next_nets.push((w, members));
            }
        }
        level_nets = next_nets;
    }

    // Build final cluster records.
    let clusters: Vec<Cluster> = (0..num_clusters)
        .map(|k| Cluster {
            area: cluster_area[k].max(1),
        })
        .collect();

    // Build final coarsened hypernets over macros + clusters + fixed IOs.
    let mut coarse_nets: Vec<CoarseNet> = Vec::new();
    let mut macro_nets: Vec<Vec<usize>> = vec![Vec::new(); n_macros];
    let mut cluster_nets: Vec<Vec<usize>> = vec![Vec::new(); num_clusters];

    let mut seen_clusters: Vec<u32> = Vec::new();
    let mut seen_macros: Vec<(u32, [i64; 2])> = Vec::new();
    let mut seen_ios: Vec<[i64; 2]> = Vec::new();

    for &ni in &active_nets {
        let net = &problem.nets[ni];
        work.charge(net.pins.len() as u64)?;
        seen_clusters.clear();
        seen_macros.clear();
        seen_ios.clear();
        for &p in &net.pins {
            match p {
                MacroPlacePin::Macro {
                    macro_idx,
                    pin_offset,
                } if macro_idx < n_macros => {
                    seen_macros.push((macro_idx as u32, pin_offset));
                }
                MacroPlacePin::Cell(c) if c < n_cells => {
                    seen_clusters.push(cluster_of_cell[c]);
                }
                MacroPlacePin::Io(at) => {
                    seen_ios.push(at);
                }
                _ => {}
            }
        }
        seen_clusters.sort_unstable();
        seen_clusters.dedup();
        seen_macros.sort_unstable();
        seen_macros.dedup();
        seen_ios.sort_unstable();
        seen_ios.dedup();

        let total = seen_macros.len() + seen_clusters.len() + seen_ios.len();
        if total < 2 {
            continue;
        }
        let has_macro = !seen_macros.is_empty();
        let has_io = !seen_ios.is_empty();
        let mut pins = Vec::with_capacity(total);
        for &(m, off) in &seen_macros {
            pins.push(CoarsePin::Macro {
                macro_idx: m,
                pin_offset: off,
            });
        }
        for &c in &seen_clusters {
            pins.push(CoarsePin::Cluster(c));
        }
        for &io in &seen_ios {
            pins.push(CoarsePin::Io(io));
        }
        let net_idx = coarse_nets.len();
        let mut uniq_m: Vec<u32> = seen_macros.iter().map(|&(m, _)| m).collect();
        uniq_m.dedup();
        for m in uniq_m {
            macro_nets[m as usize].push(net_idx);
        }
        for &c in &seen_clusters {
            cluster_nets[c as usize].push(net_idx);
        }
        coarse_nets.push(CoarseNet {
            weight: u64::from(net.weight.max(1)),
            has_io,
            has_macro,
            pins,
        });
    }

    // Discover direct and multi-hop (<= 4 hops) macro-to-macro dataflow affinity over
    // low-fanout coarsened nets (excluding global broadcast/clock/reset buses).
    let mut macro_affinity: Vec<(u32, u32, u64)> = Vec::new();
    if n_macros >= 2 {
        let total_nodes = n_macros + num_clusters;
        let mut adj: Vec<Vec<(usize, u32)>> = vec![Vec::new(); total_nodes];
        for net in &coarse_nets {
            if net.pins.len() < 2 || net.pins.len() > 6 || net.has_io {
                continue;
            }
            let mut nodes = Vec::with_capacity(net.pins.len());
            for &p in &net.pins {
                match p {
                    CoarsePin::Macro { macro_idx, .. } => nodes.push(macro_idx as usize),
                    CoarsePin::Cluster(c) => nodes.push(n_macros + c as usize),
                    CoarsePin::Io(_) => {}
                }
            }
            nodes.sort_unstable();
            nodes.dedup();
            if nodes.len() < 2 {
                continue;
            }
            let nw = (net.weight as u32).min(16);
            for i in 0..nodes.len() {
                for j in (i + 1)..nodes.len() {
                    let u = nodes[i];
                    let v = nodes[j];
                    adj[u].push((v, nw));
                    adj[v].push((u, nw));
                }
            }
        }
        for list in &mut adj {
            list.sort_unstable_by_key(|&(nbr, _)| nbr);
            // Collapse parallel multi-bit bus edges between the same pair of coarse nodes.
            let mut merged: Vec<(usize, u32)> = Vec::with_capacity(list.len());
            for (nbr, w) in list.drain(..) {
                if let Some(last) = merged.last_mut()
                    && last.0 == nbr
                {
                    last.1 = last.1.saturating_add(w).min(64);
                } else {
                    merged.push((nbr, w));
                }
            }
            *list = merged;
        }
        let mut dist = vec![u8::MAX; total_nodes];
        let mut flow = vec![0u32; total_nodes];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for ma in 0..n_macros {
            work.charge(total_nodes as u64 + 1)?;
            dist.fill(u8::MAX);
            flow.fill(0);
            queue.clear();
            dist[ma] = 0;
            flow[ma] = 64;
            queue.push_back(ma);
            while let Some(u) = queue.pop_front() {
                let d = dist[u];
                if d >= 4 {
                    continue;
                }
                // Do not traverse through intermediate macros.
                if u < n_macros && u != ma {
                    continue;
                }
                let fu = flow[u];
                for &(v, w) in &adj[u] {
                    let edge_f = fu.min(w);
                    if dist[v] == u8::MAX {
                        dist[v] = d + 1;
                        flow[v] = edge_f;
                        queue.push_back(v);
                    } else if dist[v] == d + 1 {
                        flow[v] = flow[v].saturating_add(edge_f).min(64);
                    }
                }
            }
            for mb in (ma + 1)..n_macros {
                let d = dist[mb];
                if d <= 4 && flow[mb] > 0 {
                    let hop_bonus = u64::from(5 - d);
                    let w = (u64::from(flow[mb]).min(16)) * hop_bonus;
                    macro_affinity.push((ma as u32, mb as u32, w));
                }
            }
        }
    }

    Ok(CoarseGraph {
        clusters,
        nets: coarse_nets,
        macro_nets,
        cluster_nets,
        macro_affinity,
    })
}

fn net_hpwl_exact(
    net: &CoarseNet,
    poses: &[MacroPose],
    bodies: &[MacroBody],
    cluster_pos: &[[i64; 2]],
) -> u64 {
    let (mut x0, mut x1, mut y0, mut y1) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
    for &p in &net.pins {
        let [x, y] = match p {
            CoarsePin::Macro {
                macro_idx,
                pin_offset,
            } => {
                let m = macro_idx as usize;
                transform_pin(poses[m], bodies[m], pin_offset)
            }
            CoarsePin::Cluster(c) => cluster_pos[c as usize],
            CoarsePin::Io(at) => at,
        };
        x0 = x0.min(x);
        x1 = x1.max(x);
        y0 = y0.min(y);
        y1 = y1.max(y);
    }
    if x0 > x1 {
        return 0;
    }
    let dx = (i128::from(x1) - i128::from(x0)).max(0) as u64;
    let dy = (i128::from(y1) - i128::from(y0)).max(0) as u64;
    dx.saturating_add(dy)
}

fn total_coarse_hpwl(
    graph: &CoarseGraph,
    poses: &[MacroPose],
    bodies: &[MacroBody],
    cluster_pos: &[[i64; 2]],
) -> u64 {
    let mut sum = 0u64;
    for net in &graph.nets {
        sum = sum.saturating_add(
            net_hpwl_exact(net, poses, bodies, cluster_pos).saturating_mul(net.weight),
        );
    }
    sum
}

/// Weighted HPWL giving extra affinity to macro-to-IO nets (1.5x) and multi-hop
/// macro-to-macro dataflow channels so strongly coupled macros stay adjacent.
fn weighted_objective_hpwl(
    graph: &CoarseGraph,
    poses: &[MacroPose],
    bodies: &[MacroBody],
    cluster_pos: &[[i64; 2]],
) -> u128 {
    let mut sum = 0u128;
    for net in &graph.nets {
        let h = u128::from(net_hpwl_exact(net, poses, bodies, cluster_pos));
        let w = u128::from(net.weight);
        // 3/2 affinity boost for macro-to-IO nets; 1x otherwise (stored at 2x scale).
        let mult = if net.has_macro && net.has_io { 3 } else { 2 };
        sum = sum.saturating_add(h.saturating_mul(w).saturating_mul(mult));
    }
    for &(ma, mb, w) in &graph.macro_affinity {
        let a = ma as usize;
        let b = mb as usize;
        let ax = i128::from(poses[a].x) + i128::from(bodies[a].width) / 2;
        let ay = i128::from(poses[a].y) + i128::from(bodies[a].height) / 2;
        let bx = i128::from(poses[b].x) + i128::from(bodies[b].width) / 2;
        let by = i128::from(poses[b].y) + i128::from(bodies[b].height) / 2;
        let dist = ((ax - bx).abs() + (ay - by).abs()) as u128;
        // 2x scale matches the `sum / 2` below (effective weight = `w`).
        sum = sum.saturating_add(dist.saturating_mul(u128::from(w)).saturating_mul(2));
    }
    sum / 2
}

/// Push a cluster center outside all macro halos to the nearest legal open core point.
fn push_cluster_outside_macros(
    pt: [i64; 2],
    poses: &[MacroPose],
    bodies: &[MacroBody],
    core: Rect,
) -> [i64; 2] {
    let mut x = pt[0].clamp(core.lx, core.ux);
    let mut y = pt[1].clamp(core.ly, core.uy);
    for (pose, body) in poses.iter().zip(bodies) {
        let env = macro_envelope(*pose, *body);
        if x > env.lx && x < env.ux && y > env.ly && y < env.uy {
            let dl = x - env.lx;
            let dr = env.ux - x;
            let db = y - env.ly;
            let dt = env.uy - y;
            let best = dl.min(dr).min(db).min(dt);
            if best == dl && env.lx >= core.lx {
                x = env.lx;
            } else if best == dr && env.ux <= core.ux {
                x = env.ux;
            } else if best == db && env.ly >= core.ly {
                y = env.ly;
            } else if env.uy <= core.uy {
                y = env.uy;
            } else {
                x = env.lx.max(core.lx);
            }
        }
    }
    [x.clamp(core.lx, core.ux), y.clamp(core.ly, core.uy)]
}

/// Relax stdcell cluster centers using weighted force-directed equilibrium + macro repulsion.
fn relax_clusters(
    graph: &CoarseGraph,
    poses: &[MacroPose],
    bodies: &[MacroBody],
    cluster_pos: &mut [[i64; 2]],
    core: Rect,
    passes: usize,
    work: &mut WorkMeter,
) -> Result<()> {
    let nc = cluster_pos.len();
    if nc == 0 {
        return Ok(());
    }
    let cx = (core.lx + core.ux) / 2;
    let cy = (core.ly + core.uy) / 2;
    for _ in 0..passes {
        for c in 0..nc {
            let nets = &graph.cluster_nets[c];
            if nets.is_empty() {
                cluster_pos[c] = push_cluster_outside_macros([cx, cy], poses, bodies, core);
                continue;
            }
            work.charge(nets.len() as u64 + 1)?;
            let mut sx = 0i128;
            let mut sy = 0i128;
            let mut sw = 0i128;
            for &ni in nets {
                let net = &graph.nets[ni];
                let w = i128::from(net.weight);
                for &p in &net.pins {
                    let pt = match p {
                        CoarsePin::Cluster(o) if o as usize == c => continue,
                        CoarsePin::Cluster(o) => cluster_pos[o as usize],
                        CoarsePin::Macro {
                            macro_idx,
                            pin_offset,
                        } => {
                            let m = macro_idx as usize;
                            transform_pin(poses[m], bodies[m], pin_offset)
                        }
                        CoarsePin::Io(at) => at,
                    };
                    let pin_w = if matches!(p, CoarsePin::Macro { .. } | CoarsePin::Io(_)) {
                        w * 2
                    } else {
                        w
                    };
                    sx += i128::from(pt[0]) * pin_w;
                    sy += i128::from(pt[1]) * pin_w;
                    sw += pin_w;
                }
            }
            if sw > 0 {
                let nx = (sx / sw) as i64;
                let ny = (sy / sw) as i64;
                cluster_pos[c] = push_cluster_outside_macros([nx, ny], poses, bodies, core);
            }
        }
    }
    Ok(())
}

/// Deterministic shelf/perimeter packing that guarantees 0 overlap and valid clearances
/// whenever the macros geometrically fit inside `core_area`.
fn pack_macros_shelf(
    bodies: &[MacroBody],
    order: &[usize],
    core: Rect,
    site: &Site,
    channel_dbu: i64,
    reserve_full_rows: i64,
) -> Option<Vec<MacroPose>> {
    let m = bodies.len();
    let mut poses = vec![
        MacroPose {
            x: core.lx,
            y: core.ly,
            orient: Orientation::N,
        };
        m
    ];
    let mut placed: Vec<usize> = Vec::with_capacity(m);

    // Pack along the top perimeter first, then bottom perimeter (leaving middle full-width
    // rows open for stdcells & segmented power spines), then interior shelves if needed.
    let usable_top_y = core.uy;
    let usable_bot_y = core.ly + reserve_full_rows * site.height;

    let mut top_band = true;
    let mut top_y_cursor = usable_top_y;
    let mut bot_y_cursor = usable_bot_y;

    let mut cur_band_h = 0i64;
    let mut cur_band_halo = 0i64;
    let mut band_start_idx = 0usize;

    let commit_top_band = |poses: &mut [MacroPose],
                           placed: &[usize],
                           start_idx: usize,
                           top_y: i64,
                           bodies: &[MacroBody]|
     -> i64 {
        let mut min_env_y = top_y;
        for &idx in &placed[start_idx..] {
            let b = bodies[idx];
            let y_raw = top_y - b.halo - b.height;
            let y = snap_floor(y_raw, core.ly, site.height).clamp(b.min_y, b.max_y);
            poses[idx].y = y;
            poses[idx].orient = b.preferred(Orientation::N);
            min_env_y = min_env_y.min(y - b.halo);
        }
        min_env_y
    };

    for &idx in order {
        let b = bodies[idx];
        let eff_x_start = if placed.len() == band_start_idx {
            b.min_x
        } else {
            let prev = placed[placed.len() - 1];
            let prev_b = bodies[prev];
            let req_gap = (prev_b.halo + b.halo).max(channel_dbu);
            snap_ceil(poses[prev].x + prev_b.width + req_gap, core.lx, site.width)
        };

        let cur_x = if eff_x_start > b.max_x {
            // Close current band and flip to opposite perimeter band.
            if placed.len() > band_start_idx {
                if top_band {
                    let min_env_y =
                        commit_top_band(&mut poses, &placed, band_start_idx, top_y_cursor, bodies);
                    top_y_cursor = min_env_y - channel_dbu.max(cur_band_halo);
                } else {
                    bot_y_cursor =
                        bot_y_cursor + cur_band_h + cur_band_halo + channel_dbu.max(cur_band_halo);
                }
                band_start_idx = placed.len();
                cur_band_h = 0;
                cur_band_halo = 0;
                top_band = !top_band;
            }
            b.min_x
        } else {
            eff_x_start
        };

        if cur_x > b.max_x {
            return None;
        }

        let y = if top_band {
            let y_raw = top_y_cursor - b.halo - b.height;
            snap_floor(y_raw, core.ly, site.height)
        } else {
            let y_raw = bot_y_cursor + b.halo;
            snap_ceil(y_raw, core.ly, site.height)
        };

        if y < b.min_y || y > b.max_y {
            return None;
        }

        poses[idx] = MacroPose {
            x: cur_x,
            y,
            orient: b.preferred(if top_band {
                Orientation::N
            } else {
                Orientation::FS
            }),
        };
        cur_band_h = cur_band_h.max(b.height + 2 * b.halo);
        cur_band_halo = cur_band_halo.max(b.halo);
        placed.push(idx);
    }

    if top_band && placed.len() > band_start_idx {
        commit_top_band(&mut poses, &placed, band_start_idx, top_y_cursor, bodies);
    }

    // Verify 0 pairwise clearance overlap and in-bounds.
    for i in 0..m {
        if poses[i].x < bodies[i].min_x
            || poses[i].x > bodies[i].max_x
            || poses[i].y < bodies[i].min_y
            || poses[i].y > bodies[i].max_y
        {
            return None;
        }
        for j in 0..i {
            if pair_clearance_overlap(poses[i], bodies[i], poses[j], bodies[j], channel_dbu) > 0 {
                return None;
            }
        }
    }
    Some(poses)
}

/// Count how many rows in `rows` are completely unobstructed by any macro halo.
fn count_full_width_rows(
    rows: &[Row],
    site_h: i64,
    poses: &[MacroPose],
    bodies: &[MacroBody],
) -> usize {
    rows.iter()
        .filter(|row| {
            let r_ly = row.y;
            let r_uy = row.y + site_h;
            poses.iter().zip(bodies).all(|(p, b)| {
                let env = macro_envelope(*p, *b);
                r_uy <= env.ly || r_ly >= env.uy
            })
        })
        .count()
}

/// Minimum macro-free vertical channel width required for a pair of vertical supply spines
/// in `segmented_supply.rs`.
fn power_channel_width(core: Rect, site: &Site, channel_dbu: i64) -> i64 {
    let core_w = (core.ux - core.lx).max(1);
    channel_dbu
        .clamp(4_000, 8_000)
        .min(core_w / 4)
        .max(site.width.saturating_mul(2))
}

/// Count how many cut-row horizontal strips have no macro-free vertical power channel
/// (`segmented_supply.rs` requires every segmented row span either to touch `core.lx`
/// or to overlap a macro-free vertical X band wide enough for a power/ground spine pair).
/// Runs in O(m^2 log m) independent of total row count.
fn count_unpowered_y_strips(
    core: Rect,
    poses: &[MacroPose],
    bodies: &[MacroBody],
    min_channel_w: i64,
) -> usize {
    let m = poses.len();
    if m <= 1 {
        return 0;
    }
    let mut envs = Vec::with_capacity(m);
    let mut x_ranges = Vec::with_capacity(m);
    let mut y_breaks = Vec::with_capacity(2 * m + 2);
    y_breaks.push(core.ly);
    y_breaks.push(core.uy);
    for (p, b) in poses.iter().zip(bodies) {
        let e = macro_envelope(*p, *b);
        let lx = e.lx.max(core.lx);
        let ux = e.ux.min(core.ux);
        let ly = e.ly.max(core.ly);
        let uy = e.uy.min(core.uy);
        if lx < ux && ly < uy {
            envs.push(Rect { lx, ly, ux, uy });
            x_ranges.push((lx, ux));
            y_breaks.push(ly);
            y_breaks.push(uy);
        }
    }
    if envs.is_empty() {
        return 0;
    }
    x_ranges.sort_unstable();
    let mut v_bands: Vec<(i64, i64)> = Vec::new();
    let mut cx = core.lx;
    for (a, z) in x_ranges {
        if cx < a {
            let w = a - cx;
            if cx == core.lx || w >= min_channel_w {
                v_bands.push((cx, a));
            }
        }
        cx = cx.max(z);
    }
    if cx < core.ux && (cx == core.lx || core.ux - cx >= min_channel_w) {
        v_bands.push((cx, core.ux));
    }

    y_breaks.sort_unstable();
    y_breaks.dedup();
    let mut row_blocks: Vec<(i64, i64)> = Vec::with_capacity(m);
    let mut unpowered = 0usize;
    for win in y_breaks.windows(2) {
        let (y0, y1) = (win[0], win[1]);
        if y1 <= y0 {
            continue;
        }
        row_blocks.clear();
        for &e in &envs {
            if e.ly < y1 && e.uy > y0 {
                row_blocks.push((e.lx, e.ux));
            }
        }
        if row_blocks.is_empty() {
            continue;
        }
        row_blocks.sort_unstable();
        // Walk complementary horizontal cut segments (sx, ex) in this Y strip.
        let mut sx = core.lx;
        for &(a, z) in &row_blocks {
            if sx < a {
                let ex = a;
                let powered = sx == core.lx
                    || v_bands.iter().any(|&(lo, hi)| {
                        lo >= sx && lo + min_channel_w <= ex && hi >= lo + min_channel_w
                    });
                if !powered {
                    unpowered += 1;
                }
            }
            sx = sx.max(z);
        }
        if sx < core.ux {
            let ex = core.ux;
            let powered = sx == core.lx
                || v_bands.iter().any(|&(lo, hi)| {
                    lo >= sx && lo + min_channel_w <= ex && hi >= lo + min_channel_w
                });
            if !powered {
                unpowered += 1;
            }
        }
    }
    unpowered
}

/// Exact-DBU legalizer: snaps every macro to `(site_width, row_height)` inside
/// `core_area` minus halo, eliminates all overlaps and channel clearance violations
/// via minimum-displacement search (falling back to deterministic shelf packing).
fn legalize_macros(
    targets: &[MacroPose],
    bodies: &[MacroBody],
    core: Rect,
    site: &Site,
    rows: &[Row],
    channel_dbu: i64,
    work: &mut WorkMeter,
) -> Result<Vec<MacroPose>> {
    let m = bodies.len();
    if m == 0 {
        return Ok(Vec::new());
    }
    let min_pwr_ch = power_channel_width(core, site, channel_dbu);
    let need_full_rows = rows.len() >= 4
        && bodies.iter().all(|b| {
            i128::from(core.uy - core.ly)
                >= i128::from(b.height) + 2 * i128::from(b.halo) + 2 * i128::from(site.height)
        });

    let snap_pose = |p: MacroPose, b: MacroBody| -> MacroPose {
        MacroPose {
            x: snap_to_grid(p.x, core.lx, site.width).clamp(b.min_x, b.max_x),
            y: snap_to_grid(p.y, core.ly, site.height).clamp(b.min_y, b.max_y),
            orient: b.preferred(p.orient),
        }
    };

    // Fast path: check if snapping targets is already completely legal.
    let mut poses: Vec<MacroPose> = targets
        .iter()
        .zip(bodies)
        .map(|(&p, &b)| snap_pose(p, b))
        .collect();

    let is_all_legal = |cand: &[MacroPose], require_power_channels: bool| -> bool {
        for i in 0..m {
            if cand[i].x < bodies[i].min_x
                || cand[i].x > bodies[i].max_x
                || cand[i].y < bodies[i].min_y
                || cand[i].y > bodies[i].max_y
            {
                return false;
            }
            for j in 0..i {
                if pair_clearance_overlap(cand[i], bodies[i], cand[j], bodies[j], channel_dbu) > 0 {
                    return false;
                }
            }
        }
        if need_full_rows && count_full_width_rows(rows, site.height, cand, bodies) < 2 {
            return false;
        }
        !require_power_channels || count_unpowered_y_strips(core, cand, bodies, min_pwr_ch) == 0
    };

    if is_all_legal(&poses, true) {
        return Ok(poses);
    }

    // Greedy minimum-displacement sequential legalization (largest area first).
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by_key(|&i| {
        (
            std::cmp::Reverse(i128::from(bodies[i].width) * i128::from(bodies[i].height)),
            i,
        )
    });

    let mut placed_indices: Vec<usize> = Vec::with_capacity(m);
    let mut greedy_ok = true;
    for &idx in &order {
        let b = bodies[idx];
        let base = snap_pose(targets[idx], b);
        let fits = |cand: MacroPose, placed: &[usize]| -> bool {
            if cand.x < b.min_x || cand.x > b.max_x || cand.y < b.min_y || cand.y > b.max_y {
                return false;
            }
            for &j in placed {
                if pair_clearance_overlap(cand, b, poses[j], bodies[j], channel_dbu) > 0 {
                    return false;
                }
            }
            true
        };
        if fits(base, &placed_indices) {
            poses[idx] = base;
            placed_indices.push(idx);
            continue;
        }

        // Collect deterministic candidate coordinates: snapped target, core edges,
        // and tight abutments beside every already-placed macro.
        let mut xs = vec![base.x, b.min_x, b.max_x];
        let mut ys = vec![base.y, b.min_y, b.max_y];
        // Also reserve bottom-2-rows line so full-width rows can remain unobstructed.
        let bot2 = snap_ceil(core.ly + 2 * site.height + b.halo, core.ly, site.height)
            .clamp(b.min_y, b.max_y);
        ys.push(bot2);

        for &j in &placed_indices {
            let pj = poses[j];
            let bj = bodies[j];
            let req = (b.halo + bj.halo).max(channel_dbu);
            xs.push(snap_floor(pj.x - req - b.width, core.lx, site.width).clamp(b.min_x, b.max_x));
            xs.push(snap_ceil(pj.x + bj.width + req, core.lx, site.width).clamp(b.min_x, b.max_x));
            xs.push(pj.x.clamp(b.min_x, b.max_x));
            ys.push(
                snap_floor(pj.y - req - b.height, core.ly, site.height).clamp(b.min_y, b.max_y),
            );
            ys.push(
                snap_ceil(pj.y + bj.height + req, core.ly, site.height).clamp(b.min_y, b.max_y),
            );
            ys.push(pj.y.clamp(b.min_y, b.max_y));
        }
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();

        let mut best_cand: Option<(i128, MacroPose)> = None;
        for &cx in &xs {
            for &cy in &ys {
                work.charge(1)?;
                let cand = MacroPose {
                    x: cx,
                    y: cy,
                    orient: base.orient,
                };
                if !fits(cand, &placed_indices) {
                    continue;
                }
                let disp = (i128::from(cx) - i128::from(base.x)).abs()
                    + (i128::from(cy) - i128::from(base.y)).abs();
                if best_cand
                    .is_none_or(|(bd, bp)| disp < bd || (disp == bd && (cy, cx) < (bp.y, bp.x)))
                {
                    best_cand = Some((disp, cand));
                }
            }
        }
        if let Some((_, cand)) = best_cand {
            poses[idx] = cand;
            placed_indices.push(idx);
        } else {
            greedy_ok = false;
            break;
        }
    }

    if greedy_ok && is_all_legal(&poses, true) {
        return Ok(poses);
    }

    // Fallback: deterministic perimeter shelf packing (column-aligned for vertical power
    // channels) with full-row reservation, then without full-row reservation if core is tight.
    for reserve in [2i64, 0i64] {
        if let Some(packed) = pack_macros_shelf(bodies, &order, core, site, channel_dbu, reserve)
            && (!need_full_rows
                || reserve == 0
                || count_full_width_rows(rows, site.height, &packed, bodies) >= 2)
        {
            return Ok(packed);
        }
    }

    if greedy_ok && is_all_legal(&poses, false) {
        return Ok(poses);
    }

    // Final simple row-by-row compact grid fallback from bottom-left.
    let mut compact = vec![
        MacroPose {
            x: core.lx,
            y: core.ly,
            orient: Orientation::N,
        };
        m
    ];
    let mut x = core.lx;
    let mut y = core.ly;
    let mut shelf_top = core.ly;
    let mut first_in_shelf = true;
    for &idx in &order {
        let b = bodies[idx];
        let cand_x = if first_in_shelf {
            b.min_x
        } else {
            snap_ceil(x + b.halo, core.lx, site.width).max(b.min_x)
        };
        let cand_y = snap_ceil(y + b.halo, core.ly, site.height).max(b.min_y);
        let (px, py) = if cand_x <= b.max_x && cand_y <= b.max_y {
            (cand_x, cand_y)
        } else {
            y = shelf_top;
            let ny = snap_ceil(y + b.halo, core.ly, site.height).max(b.min_y);
            if b.min_x > b.max_x || ny > b.max_y {
                return Err(invalid(
                    "MACRO_PLACE_NO_FIT: macros with halo and channel clearance do not fit inside core_area",
                ));
            }
            (b.min_x, ny)
        };
        compact[idx] = MacroPose {
            x: px,
            y: py,
            orient: b.preferred(Orientation::N),
        };
        let step_gap = b.halo.max(channel_dbu);
        x = px + b.width + step_gap;
        shelf_top = shelf_top.max(py + b.height + step_gap);
        first_in_shelf = false;
    }
    for i in 0..m {
        for j in 0..i {
            if pair_clearance_overlap(compact[i], bodies[i], compact[j], bodies[j], channel_dbu) > 0
            {
                return Err(invalid(
                    "MACRO_PLACE_NO_FIT: macros with halo and channel clearance do not fit inside core_area",
                ));
            }
        }
    }
    Ok(compact)
}

/// Peripheral distance penalty: 0 when a macro sits flush against one of the 4 valid
/// core boundary edges; increases linearly as the macro moves toward the core interior.
fn peripheral_distance(pose: MacroPose, body: MacroBody) -> i64 {
    let dl = (pose.x - body.min_x).max(0);
    let dr = (body.max_x - pose.x).max(0);
    let db = (pose.y - body.min_y).max(0);
    let dt = (body.max_y - pose.y).max(0);
    dl.min(dr).min(db).min(dt)
}

/// Run mixed-size force-directed seeding + deterministic Simulated Annealing +
/// exact-DBU legalization, cut-row generation, and halo metadata extraction.
pub fn place_macros(
    problem: &MacroPlaceProblem,
    limits: &MacroPlaceLimits,
) -> Result<MacroPlaceOutcome> {
    validate_problem(problem, limits)?;
    let mut work = WorkMeter::new(limits.max_work);
    let cfg = &problem.config;
    let core = cfg.core_area;
    let site = &cfg.site;
    let m = problem.macros.len();

    // 1. Multi-level dataflow-aware netlist coarsening.
    let graph = coarsen_netlist(problem, &mut work)?;

    // If there are no macros, return cleanly with untouched rows.
    if m == 0 {
        let mut h = Sha256::new();
        h.update(cfg.design_name.as_bytes());
        h.update(b":no_macros");
        return Ok(MacroPlaceOutcome {
            macro_placements: BTreeMap::new(),
            cut_rows: cfg.rows.clone(),
            cut_row_count: cfg.rows.len(),
            macro_ring_halos: Vec::new(),
            narrow_channel_blockages: Vec::new(),
            cluster_count: graph.clusters.len(),
            stdcell_count: problem.stdcells.len(),
            macro_count: 0,
            hpwl_before_dbu: 0,
            hpwl_after_dbu: 0,
            overlap_count: 0,
            out_of_bounds_count: 0,
            min_channel_dbu: 0,
            full_width_rows: cfg.rows.len(),
            work_units: work.used,
            deterministic_hash: format!("{:x}", h.finalize()),
        });
    }

    // 2. Build macro body descriptors and check single-macro feasibility.
    let mut bodies = Vec::with_capacity(m);
    for spec in &problem.macros {
        let halo = cfg.halo_dbu.max(spec.halo_dbu);
        let min_x = snap_ceil(core.lx.saturating_add(halo), core.lx, site.width);
        let max_x = snap_floor(
            core.ux.saturating_sub(halo).saturating_sub(spec.width_dbu),
            core.lx,
            site.width,
        );
        let min_y = snap_ceil(core.ly.saturating_add(halo), core.ly, site.height);
        let max_y = snap_floor(
            core.uy.saturating_sub(halo).saturating_sub(spec.height_dbu),
            core.ly,
            site.height,
        );
        if min_x > max_x || min_y > max_y {
            return Err(invalid(format!(
                "MACRO_PLACE_NO_FIT: macro {} ({}x{} + halo {}) does not fit inside core_area",
                spec.name, spec.width_dbu, spec.height_dbu, halo
            )));
        }
        let allowed = if spec.allowed_orientations.is_empty() {
            &[Orientation::N, Orientation::FS][..]
        } else {
            &spec.allowed_orientations
        };
        let orientations = allowed.iter().fold(0u8, |mask, o| mask | (1 << o.index()));
        bodies.push(MacroBody {
            width: spec.width_dbu,
            height: spec.height_dbu,
            halo,
            orientations,
            min_x,
            max_x,
            min_y,
            max_y,
        });
    }

    // 3. Measure honest `hpwl_before_dbu` from input macro placements (if all provided)
    //    or deterministic naive initial shelf packing.
    let default_order: Vec<usize> = (0..m).collect();
    let baseline_poses: Vec<MacroPose> = if problem
        .macros
        .iter()
        .all(|spec| spec.initial_placement.is_some())
    {
        problem
            .macros
            .iter()
            .zip(&bodies)
            .map(|(spec, b)| {
                let p = spec.initial_placement.unwrap();
                MacroPose {
                    x: p.x.clamp(b.min_x, b.max_x),
                    y: p.y.clamp(b.min_y, b.max_y),
                    orient: b.preferred(p.orientation),
                }
            })
            .collect()
    } else if let Some(packed) =
        pack_macros_shelf(&bodies, &default_order, core, site, cfg.channel_dbu, 2)
            .or_else(|| pack_macros_shelf(&bodies, &default_order, core, site, cfg.channel_dbu, 0))
    {
        packed
    } else {
        bodies
            .iter()
            .map(|b| MacroPose {
                x: b.min_x,
                y: b.min_y,
                orient: b.preferred(Orientation::N),
            })
            .collect()
    };

    let core_cx = (core.lx + core.ux) / 2;
    let core_cy = (core.ly + core.uy) / 2;
    let mut cluster_pos: Vec<[i64; 2]> = vec![[core_cx, core_cy]; graph.clusters.len()];
    relax_clusters(
        &graph,
        &baseline_poses,
        &bodies,
        &mut cluster_pos,
        core,
        8,
        &mut work,
    )?;
    let hpwl_before_dbu = total_coarse_hpwl(&graph, &baseline_poses, &bodies, &cluster_pos);

    // 4. Mixed-size continuous force-directed / electrostatic-style seeding.
    let mut fx: Vec<f64> = baseline_poses
        .iter()
        .zip(&bodies)
        .map(|(p, b)| (p.x + b.width / 2) as f64)
        .collect();
    let mut fy: Vec<f64> = baseline_poses
        .iter()
        .zip(&bodies)
        .map(|(p, b)| (p.y + b.height / 2) as f64)
        .collect();
    let refine_iters = limits.max_refine_iters.min(28);
    let core_w_f = (core.ux - core.lx) as f64;
    let core_h_f = (core.uy - core.ly) as f64;

    for iter in 0..refine_iters {
        work.charge((m * m + graph.clusters.len()) as u64 + 1)?;
        // Update integer scratch poses from continuous centers for cluster pull.
        let temp_poses: Vec<MacroPose> = (0..m)
            .map(|i| {
                let b = bodies[i];
                MacroPose {
                    x: snap_to_grid((fx[i] - b.width as f64 / 2.0) as i64, core.lx, site.width)
                        .clamp(b.min_x, b.max_x),
                    y: snap_to_grid((fy[i] - b.height as f64 / 2.0) as i64, core.ly, site.height)
                        .clamp(b.min_y, b.max_y),
                    orient: b.preferred(Orientation::N),
                }
            })
            .collect();
        relax_clusters(
            &graph,
            &temp_poses,
            &bodies,
            &mut cluster_pos,
            core,
            2,
            &mut work,
        )?;

        let step = 0.35 / (1.0 + 0.08 * iter as f64);
        let mut next_x = fx.clone();
        let mut next_y = fy.clone();

        for i in 0..m {
            let b = bodies[i];
            let mut tx = 0.0;
            let mut ty = 0.0;
            let mut tw = 0.0;
            for &ni in &graph.macro_nets[i] {
                let net = &graph.nets[ni];
                let nw = net.weight as f64;
                for &p in &net.pins {
                    match p {
                        CoarsePin::Macro { macro_idx, .. } if macro_idx as usize == i => {}
                        CoarsePin::Macro { macro_idx, .. } => {
                            let j = macro_idx as usize;
                            tx += fx[j] * nw;
                            ty += fy[j] * nw;
                            tw += nw;
                        }
                        CoarsePin::Cluster(c) => {
                            tx += cluster_pos[c as usize][0] as f64 * nw;
                            ty += cluster_pos[c as usize][1] as f64 * nw;
                            tw += nw;
                        }
                        CoarsePin::Io(at) => {
                            let w_io = nw * 2.5;
                            tx += at[0] as f64 * w_io;
                            ty += at[1] as f64 * w_io;
                            tw += w_io;
                        }
                    }
                }
            }
            for &(ma, mb, aw) in &graph.macro_affinity {
                let w_aff = aw as f64;
                if ma as usize == i {
                    let j = mb as usize;
                    tx += fx[j] * w_aff;
                    ty += fy[j] * w_aff;
                    tw += w_aff;
                } else if mb as usize == i {
                    let j = ma as usize;
                    tx += fx[j] * w_aff;
                    ty += fy[j] * w_aff;
                    tw += w_aff;
                }
            }
            if tw > 0.0 {
                let ax = tx / tw - fx[i];
                let ay = ty / tw - fy[i];
                next_x[i] += step * ax;
                next_y[i] += step * ay;
            }
            // Soft peripheral push away from core center toward nearest perimeter edge.
            if cfg.peripheral_weight > 0.0 {
                let dx_c = next_x[i] - core_cx as f64;
                let dy_c = next_y[i] - core_cy as f64;
                let norm = (dx_c * dx_c + dy_c * dy_c).sqrt().max(1.0);
                let push = step * cfg.peripheral_weight * 0.12 * core_w_f.min(core_h_f);
                if dx_c.abs() < 1.0 && dy_c.abs() < 1.0 {
                    // Deterministic tie break along perimeter quadrants.
                    let angle = (i as f64 + 0.5) * std::f64::consts::TAU / (m as f64);
                    next_x[i] += push * angle.cos();
                    next_y[i] += push * angle.sin();
                } else {
                    next_x[i] += push * (dx_c / norm);
                    next_y[i] += push * (dy_c / norm);
                }
            }
            // Pairwise overlap repulsion between macros.
            for j in 0..m {
                if i == j {
                    continue;
                }
                let bj = bodies[j];
                let req_gap = (b.halo + bj.halo).max(cfg.channel_dbu) as f64;
                let min_dx = (b.width + bj.width) as f64 / 2.0 + req_gap;
                let min_dy = (b.height + bj.height) as f64 / 2.0 + req_gap;
                let dx = fx[i] - fx[j];
                let dy = fy[i] - fy[j];
                let ov_x = min_dx - dx.abs();
                let ov_y = min_dy - dy.abs();
                if ov_x > 0.0 && ov_y > 0.0 {
                    if ov_x <= ov_y {
                        let sign = if dx > 0.0 || (dx == 0.0 && i > j) {
                            1.0
                        } else {
                            -1.0
                        };
                        next_x[i] += sign * ov_x * 0.35;
                    } else {
                        let sign = if dy > 0.0 || (dy == 0.0 && i > j) {
                            1.0
                        } else {
                            -1.0
                        };
                        next_y[i] += sign * ov_y * 0.35;
                    }
                }
            }
            next_x[i] = next_x[i].clamp(
                b.min_x as f64 + b.width as f64 / 2.0,
                b.max_x as f64 + b.width as f64 / 2.0,
            );
            next_y[i] = next_y[i].clamp(
                b.min_y as f64 + b.height as f64 / 2.0,
                b.max_y as f64 + b.height as f64 / 2.0,
            );
        }
        fx = next_x;
        fy = next_y;
    }

    let seed_targets: Vec<MacroPose> = (0..m)
        .map(|i| {
            let b = bodies[i];
            let x = snap_to_grid((fx[i] - b.width as f64 / 2.0) as i64, core.lx, site.width)
                .clamp(b.min_x, b.max_x);
            let y = snap_to_grid((fy[i] - b.height as f64 / 2.0) as i64, core.ly, site.height)
                .clamp(b.min_y, b.max_y);
            // Default orientation faces pins inward toward core center.
            let orient = b.preferred(if y + b.height / 2 < core_cy {
                Orientation::FS
            } else {
                Orientation::N
            });
            MacroPose { x, y, orient }
        })
        .collect();

    let mut cur_poses = legalize_macros(
        &seed_targets,
        &bodies,
        core,
        site,
        &cfg.rows,
        cfg.channel_dbu,
        &mut work,
    )?;
    relax_clusters(
        &graph,
        &cur_poses,
        &bodies,
        &mut cluster_pos,
        core,
        6,
        &mut work,
    )?;

    // 5. Deterministic Simulated Annealing over exact-DBU snapped macro placements.
    let core_hp = ((core.ux - core.lx) + (core.uy - core.ly)).max(1) as f64;
    let avg_macro_area: f64 = bodies
        .iter()
        .map(|b| (b.width as f64) * (b.height as f64))
        .sum::<f64>()
        / (m as f64).max(1.0);
    let total_net_weight: f64 = graph
        .nets
        .iter()
        .map(|n| n.weight as f64)
        .sum::<f64>()
        .max(1.0);
    let avg_macro_deg: f64 = graph
        .macro_nets
        .iter()
        .map(|nets| {
            nets.iter()
                .map(|&ni| graph.nets[ni].weight as f64)
                .sum::<f64>()
        })
        .sum::<f64>()
        / (m as f64).max(1.0);
    // Normalize peripheral and overlap penalties relative to per-macro wirelength force.
    let periph_scale = cfg.peripheral_weight
        * (avg_macro_deg * 2.6).max((total_net_weight / (m as f64).max(1.0)) * 0.6);
    let base_ov_scale = (total_net_weight * core_hp) / avg_macro_area.max(1.0);
    let need_full_rows = cfg.rows.len() >= 4
        && bodies.iter().all(|b| {
            i128::from(core.uy - core.ly)
                >= i128::from(b.height) + 2 * i128::from(b.halo) + 2 * i128::from(site.height)
        });
    let min_pwr_ch = power_channel_width(core, site, cfg.channel_dbu);
    let total_macro_env_area: i128 = bodies
        .iter()
        .map(|b| i128::from(b.width + 2 * b.halo) * i128::from(b.height + 2 * b.halo))
        .sum();
    let total_cluster_area: i128 = graph.clusters.iter().map(|c| c.area).sum();
    let core_area_i128 = (i128::from(core.ux - core.lx) * i128::from(core.uy - core.ly)).max(1);
    let bin_area = (core_area_i128 / 16).max(1);
    let avg_util = ((total_macro_env_area + total_cluster_area) as f64) / (core_area_i128 as f64);
    let target_bin_util = (avg_util * 1.25).clamp(0.55, 0.92);
    let bin_cap = ((bin_area as f64) * target_bin_util) as i128;

    let eval_energy =
        |poses: &[MacroPose], cpos: &[[i64; 2]], ov_mult: f64| -> (f64, u128, i128, usize, usize) {
            let hpwl = weighted_objective_hpwl(&graph, poses, &bodies, cpos);
            let mut periph = 0i128;
            for (p, b) in poses.iter().zip(&bodies) {
                periph += i128::from(peripheral_distance(*p, *b));
            }
            let mut ov_area = 0i128;
            let mut ov_pairs = 0usize;
            for i in 0..m {
                for j in 0..i {
                    let ov = pair_clearance_overlap(
                        poses[i],
                        bodies[i],
                        poses[j],
                        bodies[j],
                        cfg.channel_dbu,
                    );
                    if ov > 0 {
                        ov_area = ov_area.saturating_add(ov);
                        ov_pairs += 1;
                    }
                }
            }
            // Coarse 4x4 mixed-size bin density check + cluster-on-macro overlap penalty so
            // macros never pile into one side of the core and starve stdcells of local area.
            let mut bin_used = [0i128; 16];
            let bw = ((core.ux - core.lx) / 4).max(1);
            let bh = ((core.uy - core.ly) / 4).max(1);
            for (p, b) in poses.iter().zip(&bodies) {
                let env = macro_envelope(*p, *b);
                let ex0 = env.lx.max(core.lx);
                let ex1 = env.ux.min(core.ux);
                let ey0 = env.ly.max(core.ly);
                let ey1 = env.uy.min(core.uy);
                if ex1 <= ex0 || ey1 <= ey0 {
                    continue;
                }
                for by in 0..4usize {
                    let y0 = core.ly + (by as i64) * bh;
                    let y1 = if by == 3 { core.uy } else { y0 + bh };
                    let oy = ey1.min(y1) - ey0.max(y0);
                    if oy <= 0 {
                        continue;
                    }
                    for bx in 0..4usize {
                        let x0 = core.lx + (bx as i64) * bw;
                        let x1 = if bx == 3 { core.ux } else { x0 + bw };
                        let ox = ex1.min(x1) - ex0.max(x0);
                        if ox > 0 {
                            bin_used[by * 4 + bx] = bin_used[by * 4 + bx]
                                .saturating_add(i128::from(ox) * i128::from(oy));
                        }
                    }
                }
            }
            let mut cluster_ov_area = 0i128;
            for (c_idx, &[cx, cy]) in cpos.iter().enumerate() {
                let carea = graph.clusters[c_idx].area;
                let bx = (((cx - core.lx) / bw).clamp(0, 3)) as usize;
                let by = (((cy - core.ly) / bh).clamp(0, 3)) as usize;
                bin_used[by * 4 + bx] = bin_used[by * 4 + bx].saturating_add(carea);
                for (p, b) in poses.iter().zip(&bodies) {
                    let env = macro_envelope(*p, *b);
                    if cx >= env.lx && cx <= env.ux && cy >= env.ly && cy <= env.uy {
                        cluster_ov_area = cluster_ov_area.saturating_add(carea);
                        break;
                    }
                }
            }
            let mut density_overflow = 0i128;
            for &u in &bin_used {
                if u > bin_cap {
                    density_overflow = density_overflow.saturating_add(u - bin_cap);
                }
            }
            // Penalize swallowing all full-width rows or starving cut rows of vertical power channels.
            let row_pen = if need_full_rows
                && count_full_width_rows(&cfg.rows, site.height, poses, &bodies) < 2
            {
                base_ov_scale * avg_macro_area * 0.5
            } else {
                0.0
            };
            let unpowered = count_unpowered_y_strips(core, poses, &bodies, min_pwr_ch);
            let pwr_pen = if unpowered > 0 {
                base_ov_scale * avg_macro_area * 0.35 * (unpowered as f64)
            } else {
                0.0
            };
            let energy = (hpwl as f64)
                + periph_scale * (periph as f64)
                + ov_mult * base_ov_scale * (ov_area as f64)
                + 0.15 * base_ov_scale * (cluster_ov_area as f64)
                + 0.28 * base_ov_scale * (density_overflow as f64)
                + row_pen
                + pwr_pen;
            (energy, hpwl, ov_area, ov_pairs, unpowered)
        };

    let mut rng = SplitMix64::new(cfg.seed);
    let sa_steps = (m * 2500).clamp(4_000, 48_000).min(limits.max_sa_steps);
    let refresh_period = (m * 6).clamp(24, 64);
    let t_start = (total_net_weight * core_hp * 0.08).max(1000.0);
    let t_end = (core_hp * 0.001).max(1.0);

    let (init_e, _, _, init_ov_pairs, init_unpowered) = eval_energy(&cur_poses, &cluster_pos, 2.0);
    let mut cur_energy = init_e;
    let mut best_legal_poses = cur_poses.clone();
    let mut best_legal_score = if init_ov_pairs == 0 && init_unpowered == 0 {
        cur_energy
    } else {
        f64::INFINITY
    };

    // Also evaluate baseline poses so SA is guaranteed no worse than initial legal placement.
    if baseline_poses
        .iter()
        .zip(&bodies)
        .all(|(p, b)| p.x >= b.min_x && p.x <= b.max_x && p.y >= b.min_y && p.y <= b.max_y)
    {
        let mut base_cpos = cluster_pos.clone();
        relax_clusters(
            &graph,
            &baseline_poses,
            &bodies,
            &mut base_cpos,
            core,
            4,
            &mut work,
        )?;
        let (be, _, _, bov, bunp) = eval_energy(&baseline_poses, &base_cpos, 8.0);
        if bov == 0
            && bunp == 0
            && (!need_full_rows
                || count_full_width_rows(&cfg.rows, site.height, &baseline_poses, &bodies) >= 2)
            && be < best_legal_score
        {
            best_legal_score = be;
            best_legal_poses = baseline_poses.clone();
        }
    }

    for step in 0..sa_steps {
        work.charge(m as u64 + 4)?;
        let frac = (step as f64) / (sa_steps.max(1) as f64);
        let temp = t_start * (t_end / t_start).powf(frac);
        let ov_mult = 2.0 + 18.0 * frac * frac;

        if step > 0 && step % refresh_period == 0 {
            relax_clusters(
                &graph,
                &cur_poses,
                &bodies,
                &mut cluster_pos,
                core,
                2,
                &mut work,
            )?;
            let (e, _, _, ovp, unp) = eval_energy(&cur_poses, &cluster_pos, ov_mult);
            cur_energy = e;
            if ovp == 0
                && unp == 0
                && (!need_full_rows
                    || count_full_width_rows(&cfg.rows, site.height, &cur_poses, &bodies) >= 2)
                && e < best_legal_score
            {
                best_legal_score = e;
                best_legal_poses = cur_poses.clone();
            }
        }

        let move_roll = rng.next_usize(100);
        let i = rng.next_usize(m);
        let bi = bodies[i];
        let old_i = cur_poses[i];
        let mut swapped: Option<(usize, MacroPose)> = None;

        if move_roll < 30 {
            // 1. Temperature-scaled local grid shift.
            let span_x =
                (((bi.max_x - bi.min_x) as f64) * (1.0 - 0.85 * frac)).max(site.width as f64);
            let span_y =
                (((bi.max_y - bi.min_y) as f64) * (1.0 - 0.85 * frac)).max(site.height as f64);
            let dx = ((rng.next_f64() * 2.0 - 1.0) * span_x) as i64;
            let dy = ((rng.next_f64() * 2.0 - 1.0) * span_y) as i64;
            cur_poses[i].x = snap_to_grid(old_i.x.saturating_add(dx), core.lx, site.width)
                .clamp(bi.min_x, bi.max_x);
            cur_poses[i].y = snap_to_grid(old_i.y.saturating_add(dy), core.ly, site.height)
                .clamp(bi.min_y, bi.max_y);
        } else if move_roll < 55 {
            // 2. Perimeter snap move: place flush against North, South, West, or East core edge.
            let edge = rng.next_usize(4);
            let rx = bi.min_x
                + snap_to_grid(
                    (rng.next_f64() * (bi.max_x - bi.min_x) as f64) as i64,
                    0,
                    site.width,
                );
            let ry = bi.min_y
                + snap_to_grid(
                    (rng.next_f64() * (bi.max_y - bi.min_y) as f64) as i64,
                    0,
                    site.height,
                );
            match edge {
                0 => {
                    cur_poses[i].x = rx.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = bi.max_y;
                    cur_poses[i].orient = bi.preferred(Orientation::N);
                }
                1 => {
                    cur_poses[i].x = rx.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = bi.min_y;
                    cur_poses[i].orient = bi.preferred(Orientation::FS);
                }
                2 => {
                    cur_poses[i].x = bi.min_x;
                    cur_poses[i].y = ry.clamp(bi.min_y, bi.max_y);
                }
                _ => {
                    cur_poses[i].x = bi.max_x;
                    cur_poses[i].y = ry.clamp(bi.min_y, bi.max_y);
                }
            }
        } else if move_roll < 78 && m >= 2 {
            // 3. Neighbor-abut & column-align move preserving clean vertical power channels.
            let mut j = rng.next_usize(m - 1);
            if j >= i {
                j += 1;
            }
            let pj = cur_poses[j];
            let bj = bodies[j];
            let req = (bi.halo + bj.halo).max(cfg.channel_dbu);
            match rng.next_usize(6) {
                0 => {
                    cur_poses[i].x = snap_ceil(pj.x + bj.width + req, core.lx, site.width)
                        .clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = pj.y.clamp(bi.min_y, bi.max_y);
                }
                1 => {
                    cur_poses[i].x = snap_floor(pj.x - req - bi.width, core.lx, site.width)
                        .clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = pj.y.clamp(bi.min_y, bi.max_y);
                }
                2 => {
                    cur_poses[i].x = pj.x.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = snap_ceil(pj.y + bj.height + req, core.ly, site.height)
                        .clamp(bi.min_y, bi.max_y);
                }
                3 => {
                    cur_poses[i].x = pj.x.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = snap_floor(pj.y - req - bi.height, core.ly, site.height)
                        .clamp(bi.min_y, bi.max_y);
                }
                4 => {
                    // Column-align on North perimeter opposite macro j.
                    cur_poses[i].x = pj.x.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = bi.max_y;
                    cur_poses[i].orient = bi.preferred(Orientation::N);
                }
                _ => {
                    // Column-align on South perimeter opposite macro j.
                    cur_poses[i].x = pj.x.clamp(bi.min_x, bi.max_x);
                    cur_poses[i].y = bi.min_y;
                    cur_poses[i].orient = bi.preferred(Orientation::FS);
                }
            }
        } else if move_roll < 90 && m >= 2 {
            // 4. Swap positions of two macros.
            let mut j = rng.next_usize(m - 1);
            if j >= i {
                j += 1;
            }
            let bj = bodies[j];
            let old_j = cur_poses[j];
            cur_poses[i].x = old_j.x.clamp(bi.min_x, bi.max_x);
            cur_poses[i].y = old_j.y.clamp(bi.min_y, bi.max_y);
            cur_poses[j].x = old_i.x.clamp(bj.min_x, bj.max_x);
            cur_poses[j].y = old_i.y.clamp(bj.min_y, bj.max_y);
            swapped = Some((j, old_j));
        } else {
            // 5. Advance to the next permitted orientation.
            cur_poses[i].orient = bi.next(old_i.orient);
        }

        let (new_energy, _, _, new_ov_pairs, new_unp) =
            eval_energy(&cur_poses, &cluster_pos, ov_mult);
        let delta = new_energy - cur_energy;
        let accept = delta <= 0.0 || rng.next_f64() < (-delta / temp).exp();
        if accept {
            cur_energy = new_energy;
            if new_ov_pairs == 0
                && new_unp == 0
                && (!need_full_rows
                    || count_full_width_rows(&cfg.rows, site.height, &cur_poses, &bodies) >= 2)
                && new_energy < best_legal_score
            {
                best_legal_score = new_energy;
                best_legal_poses = cur_poses.clone();
            }
        } else {
            cur_poses[i] = old_i;
            if let Some((j, old_j)) = swapped {
                cur_poses[j] = old_j;
            }
        }
    }

    // 6. Pick best legal candidate and enforce strict exact-DBU legalization.
    let mut final_poses = if best_legal_score.is_finite() {
        best_legal_poses
    } else {
        legalize_macros(
            &cur_poses,
            &bodies,
            core,
            site,
            &cfg.rows,
            cfg.channel_dbu,
            &mut work,
        )?
    };
    relax_clusters(
        &graph,
        &final_poses,
        &bodies,
        &mut cluster_pos,
        core,
        8,
        &mut work,
    )?;

    // 7. Deterministic post-SA greedy polish: orientation optimization + pairwise swaps
    //    strictly improving exact HPWL with 0 overlap and intact power channels.
    let legal_pair = |cand: &[MacroPose]| -> bool {
        for i in 0..m {
            if cand[i].x < bodies[i].min_x
                || cand[i].x > bodies[i].max_x
                || cand[i].y < bodies[i].min_y
                || cand[i].y > bodies[i].max_y
            {
                return false;
            }
            for j in 0..i {
                if pair_clearance_overlap(cand[i], bodies[i], cand[j], bodies[j], cfg.channel_dbu)
                    > 0
                {
                    return false;
                }
            }
        }
        if need_full_rows && count_full_width_rows(&cfg.rows, site.height, cand, &bodies) < 2 {
            return false;
        }
        count_unpowered_y_strips(core, cand, &bodies, min_pwr_ch) == 0
    };

    let mut trial_cpos = cluster_pos.clone();
    for _ in 0..4 {
        let mut improved = false;
        // 7a. Try flipping each macro orientation to minimize exact HPWL.
        for i in 0..m {
            if bodies[i].orientations.count_ones() == 1 {
                continue;
            }
            let before = eval_energy(&final_poses, &cluster_pos, 20.0).0;
            let orig = final_poses[i].orient;
            final_poses[i].orient = bodies[i].next(orig);
            trial_cpos.copy_from_slice(&cluster_pos);
            relax_clusters(
                &graph,
                &final_poses,
                &bodies,
                &mut trial_cpos,
                core,
                2,
                &mut work,
            )?;
            let after = eval_energy(&final_poses, &trial_cpos, 20.0).0;
            if after + 1e-6 < before {
                cluster_pos.copy_from_slice(&trial_cpos);
                improved = true;
            } else {
                final_poses[i].orient = orig;
            }
        }
        // 7b. Try pairwise swaps between macros (with orientation transfer + relaxed clusters).
        for i in 0..m {
            for j in (i + 1)..m {
                work.charge(m as u64 + 1)?;
                let before = eval_energy(&final_poses, &cluster_pos, 20.0).0;
                let (pi, pj) = (final_poses[i], final_poses[j]);
                final_poses[i].x = pj.x.clamp(bodies[i].min_x, bodies[i].max_x);
                final_poses[i].y = pj.y.clamp(bodies[i].min_y, bodies[i].max_y);
                if bodies[i].allows(pj.orient) {
                    final_poses[i].orient = pj.orient;
                }
                final_poses[j].x = pi.x.clamp(bodies[j].min_x, bodies[j].max_x);
                final_poses[j].y = pi.y.clamp(bodies[j].min_y, bodies[j].max_y);
                if bodies[j].allows(pi.orient) {
                    final_poses[j].orient = pi.orient;
                }
                if legal_pair(&final_poses) {
                    trial_cpos.copy_from_slice(&cluster_pos);
                    relax_clusters(
                        &graph,
                        &final_poses,
                        &bodies,
                        &mut trial_cpos,
                        core,
                        6,
                        &mut work,
                    )?;
                    if eval_energy(&final_poses, &trial_cpos, 20.0).0 + 1e-6 < before {
                        cluster_pos.copy_from_slice(&trial_cpos);
                        improved = true;
                        continue;
                    }
                }
                final_poses[i] = pi;
                final_poses[j] = pj;
            }
        }
        if !improved {
            break;
        }
    }

    // Final exact-DBU legalize guard (no-op if already legal).
    final_poses = legalize_macros(
        &final_poses,
        &bodies,
        core,
        site,
        &cfg.rows,
        cfg.channel_dbu,
        &mut work,
    )?;
    relax_clusters(
        &graph,
        &final_poses,
        &bodies,
        &mut cluster_pos,
        core,
        8,
        &mut work,
    )?;

    // 8. Independent exact verification of 0 overlap, 0 out-of-bounds, channel clearance,
    //    automatic cut-rows, and macro-ring halo metadata.
    let mut overlap_count = 0usize;
    let mut out_of_bounds_count = 0usize;
    let mut min_channel_dbu = i64::MAX;

    for i in 0..m {
        let env = macro_envelope(final_poses[i], bodies[i]);
        if env.lx < core.lx || env.ly < core.ly || env.ux > core.ux || env.uy > core.uy {
            out_of_bounds_count += 1;
        }
        if m == 1 {
            min_channel_dbu = (final_poses[i].x - core.lx)
                .min(core.ux - (final_poses[i].x + bodies[i].width))
                .min(final_poses[i].y - core.ly)
                .min(core.uy - (final_poses[i].y + bodies[i].height));
        }
        for j in 0..i {
            let env_j = macro_envelope(final_poses[j], bodies[j]);
            if fixed::overlaps(env, env_j) {
                overlap_count += 1;
            }
            let gap = pair_edge_gap(final_poses[i], bodies[i], final_poses[j], bodies[j]);
            min_channel_dbu = min_channel_dbu.min(gap);
        }
    }
    if overlap_count > 0 || out_of_bounds_count > 0 {
        return Err(invalid(format!(
            "MACRO_PLACE_VERIFY_FAILED: overlap_count={overlap_count}, out_of_bounds_count={out_of_bounds_count}"
        )));
    }
    if min_channel_dbu == i64::MAX {
        min_channel_dbu = 0;
    }

    // Construct a minimal Design containing the placed fixed macros to compute
    // authoritative cut rows via `rustroad_core::fixed::row_segments`.
    let macro_cells: Vec<Cell> = problem
        .macros
        .iter()
        .zip(&final_poses)
        .zip(&bodies)
        .map(|((spec, pose), body)| Cell {
            name: spec.name.clone(),
            master: spec.master.clone(),
            width: body.width,
            height: body.height,
            fixed: Some(FixedPlacement {
                x: pose.x,
                y: pose.y,
                orientation: pose.orient,
                halo: body.halo,
            }),
        })
        .collect();
    let probe_design = Design {
        name: cfg.design_name.clone(),
        units_per_micron: cfg.units_per_micron,
        die_area: cfg.die_area,
        core_area: cfg.core_area,
        site: cfg.site.clone(),
        rows: cfg.rows.clone(),
        cells: macro_cells,
    };
    let row_work_cap = (cfg.rows.len().saturating_mul(m + 1).saturating_mul(4)).max(1_000_000);
    fixed::validate(&probe_design, row_work_cap)?;
    let cut_rows = fixed::row_segments(&probe_design, row_work_cap)?;
    let full_width_rows = count_full_width_rows(&cfg.rows, site.height, &final_poses, &bodies);

    // Emit canonical sorted `macro_placements`, `macro_ring_halos`, and narrow channel blockages.
    let mut macro_placements = BTreeMap::new();
    let mut macro_ring_halos = Vec::with_capacity(m);
    for ((spec, &pose), &body) in problem.macros.iter().zip(&final_poses).zip(&bodies) {
        let fixed_p = FixedPlacement {
            x: pose.x,
            y: pose.y,
            orientation: pose.orient,
            halo: body.halo,
        };
        macro_placements.insert(spec.name.clone(), fixed_p);
        let footprint = macro_footprint(pose, body);
        let halo_box = macro_envelope(pose, body);
        let ring_expand = (body.halo / 2).max(site.width);
        let ring_box = Rect {
            lx: footprint.lx.saturating_sub(ring_expand).max(core.lx),
            ly: footprint.ly.saturating_sub(ring_expand).max(core.ly),
            ux: footprint.ux.saturating_add(ring_expand).min(core.ux),
            uy: footprint.uy.saturating_add(ring_expand).min(core.uy),
        };
        let mut blocked_layers = spec.blocked_layers.clone();
        blocked_layers.sort();
        blocked_layers.dedup();
        macro_ring_halos.push(MacroHaloMetadata {
            instance: spec.name.clone(),
            master: spec.master.clone(),
            footprint_dbu: footprint,
            halo_box_dbu: halo_box,
            ring_box_dbu: ring_box,
            orientation: pose.orient,
            halo_dbu: body.halo,
            blocked_layers,
        });
    }
    macro_ring_halos.sort_by(|a, b| a.instance.cmp(&b.instance));

    // Identify narrow unroutable stdcell channels between adjacent macro halos
    // (width < 4 * row_height) that should become placement blockages if desired.
    let narrow_thresh = site.height.saturating_mul(4);
    let mut narrow_channel_blockages = Vec::new();
    for i in 0..m {
        let a = macro_envelope(final_poses[i], bodies[i]);
        for j in (i + 1)..m {
            let b = macro_envelope(final_poses[j], bodies[j]);
            let oy_lo = a.ly.max(b.ly);
            let oy_hi = a.uy.min(b.uy);
            if oy_hi > oy_lo {
                let (left_ux, right_lx) = if a.ux <= b.lx {
                    (a.ux, b.lx)
                } else if b.ux <= a.lx {
                    (b.ux, a.lx)
                } else {
                    (0, 0)
                };
                if right_lx > left_ux && right_lx - left_ux < narrow_thresh {
                    narrow_channel_blockages.push(Rect {
                        lx: left_ux,
                        ly: oy_lo,
                        ux: right_lx,
                        uy: oy_hi,
                    });
                }
            }
        }
    }
    narrow_channel_blockages.sort_by_key(|r| (r.lx, r.ly, r.ux, r.uy));
    narrow_channel_blockages.dedup();
    narrow_channel_blockages.truncate(64);

    let hpwl_after_dbu = total_coarse_hpwl(&graph, &final_poses, &bodies, &cluster_pos);

    // Compute canonical SHA-256 deterministic hash over placements + cut rows.
    let mut hasher = Sha256::new();
    hasher.update(cfg.design_name.as_bytes());
    hasher.update(b"|");
    for (name, p) in &macro_placements {
        hasher.update(name.as_bytes());
        hasher.update(p.x.to_le_bytes());
        hasher.update(p.y.to_le_bytes());
        hasher.update(p.orientation.def().as_bytes());
        hasher.update(p.halo.to_le_bytes());
    }
    hasher.update(b"|cut_rows:");
    for r in &cut_rows {
        hasher.update(r.x_start.to_le_bytes());
        hasher.update(r.x_end.to_le_bytes());
        hasher.update(r.y.to_le_bytes());
        hasher.update(r.orientation.def().as_bytes());
    }
    let deterministic_hash = format!("{:x}", hasher.finalize());

    Ok(MacroPlaceOutcome {
        macro_placements,
        cut_row_count: cut_rows.len(),
        cut_rows,
        macro_ring_halos,
        narrow_channel_blockages,
        cluster_count: graph.clusters.len(),
        stdcell_count: problem.stdcells.len(),
        macro_count: m,
        hpwl_before_dbu,
        hpwl_after_dbu,
        overlap_count,
        out_of_bounds_count,
        min_channel_dbu,
        full_width_rows,
        work_units: work.used,
        deterministic_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_problem(num_macros: usize, num_cells: usize) -> MacroPlaceProblem {
        let site = Site {
            name: "CoreSite".into(),
            width: 480,
            height: 3780,
        };
        let core_w = 1_200_000 / site.width * site.width;
        let num_rows = 240usize;
        let core_h = num_rows as i64 * site.height;
        let core = Rect {
            lx: 20 * site.width,
            ly: 6 * site.height,
            ux: 20 * site.width + core_w,
            uy: 6 * site.height + core_h,
        };
        let die = Rect {
            lx: 0,
            ly: 0,
            ux: core.ux + 20 * site.width,
            uy: core.uy + 6 * site.height,
        };
        let rows: Vec<Row> = (0..num_rows)
            .map(|r| Row {
                x_start: core.lx,
                x_end: core.ux,
                y: core.ly + r as i64 * site.height,
                orientation: if r % 2 == 0 {
                    Orientation::N
                } else {
                    Orientation::FS
                },
            })
            .collect();
        let macros: Vec<MacroSpec> = (0..num_macros)
            .map(|i| MacroSpec {
                name: format!("u_sram_{i}"),
                master: "SRAM_1P".into(),
                width_dbu: 180_000,
                height_dbu: 120_000,
                halo_dbu: 10_000,
                allowed_orientations: vec![Orientation::N, Orientation::FS],
                initial_placement: None,
                blocked_layers: vec!["Metal1".into(), "Metal2".into(), "Metal3".into()],
            })
            .collect();
        let stdcells = vec![
            StdCellSpec {
                width_dbu: 4 * site.width,
                height_dbu: site.height,
            };
            num_cells
        ];
        let mut nets = Vec::new();
        let mut ios = Vec::new();
        for i in 0..num_macros {
            let io_pt = if i % 2 == 0 {
                [core.lx, core.uy - (i as i64 + 1) * 40_000]
            } else {
                [core.ux, core.ly + (i as i64 + 1) * 40_000]
            };
            ios.push(IoAnchor {
                name: format!("io_{i}"),
                at_dbu: io_pt,
            });
            nets.push(HyperNet {
                weight: 4,
                pins: vec![
                    MacroPlacePin::Macro {
                        macro_idx: i,
                        pin_offset: [90_000, 1_000],
                    },
                    MacroPlacePin::Io(io_pt),
                ],
            });
        }
        // Connect clusters of cells strongly to each macro and in chains.
        for c in 0..num_cells {
            let m_idx = c % num_macros.max(1);
            if c % 5 == 0 && num_macros > 0 {
                nets.push(HyperNet {
                    weight: 2,
                    pins: vec![
                        MacroPlacePin::Macro {
                            macro_idx: m_idx,
                            pin_offset: [((c * 7919) % 160_000) as i64 + 10_000, 1_000],
                        },
                        MacroPlacePin::Cell(c),
                    ],
                });
            }
            if c + 1 < num_cells {
                nets.push(HyperNet {
                    weight: 1,
                    pins: vec![MacroPlacePin::Cell(c), MacroPlacePin::Cell(c + 1)],
                });
            }
        }
        MacroPlaceProblem {
            config: MacroPlaceConfig {
                design_name: "soc_test".into(),
                units_per_micron: 1000,
                die_area: die,
                core_area: core,
                site,
                rows,
                halo_dbu: 10_000,
                channel_dbu: 20_000,
                peripheral_weight: 0.35,
                seed: 42,
                max_clusters: 128,
                max_net_pins: 256,
            },
            macros,
            stdcells,
            ios,
            nets,
        }
    }

    #[test]
    fn places_eight_macros_legally_and_deterministically_with_cut_rows() {
        let prob = sample_problem(8, 2000);
        let limits = MacroPlaceLimits::default();
        let a = place_macros(&prob, &limits).unwrap();
        let b = place_macros(&prob, &limits).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.macro_count, 8);
        assert_eq!(a.overlap_count, 0);
        assert_eq!(a.out_of_bounds_count, 0);
        assert!(a.min_channel_dbu >= 20_000, "channel {}", a.min_channel_dbu);
        assert!(a.cluster_count <= 128 && a.cluster_count >= 50);
        assert!(a.cut_row_count > prob.config.rows.len());
        assert!(a.full_width_rows >= 2);
        assert!(a.hpwl_after_dbu <= a.hpwl_before_dbu);
    }

    #[test]
    fn enforces_resource_limits_without_panicking() {
        let prob = sample_problem(4, 100);
        let tiny = MacroPlaceLimits {
            max_macros: 2,
            ..Default::default()
        };
        assert!(matches!(place_macros(&prob, &tiny), Err(Error::Budget(_))));
        let tiny_work = MacroPlaceLimits {
            max_work: 10,
            ..Default::default()
        };
        assert!(matches!(
            place_macros(&prob, &tiny_work),
            Err(Error::Budget(_))
        ));
    }
}
