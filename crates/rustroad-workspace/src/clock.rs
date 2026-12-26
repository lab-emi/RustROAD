// SPDX-License-Identifier: Apache-2.0
//! Bounded level-balanced clock-buffer topology. No routed/skew claim.
//! State and work estimates were recorded in docs/tap-budget.md before this pass.
mod gate;
mod liberty;

use crate::pdk::PhysicalBundle;
use crate::{Error, Result, Stage, Summary};
use rustroad_core::connectivity::{Direction, PinOwner};
use rustroad_core::{Cell, Limits, Placed};
use rustroad_formats::verilog;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockConfig {
    pub port: String,
    /// Independent scalar sources, in deterministic tree construction order.
    /// The optional gated root below applies only to the primary port.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_ports: Vec<String>,
    /// Optional post-CTS ceiling on padded row occupancy, in thousandths.
    /// The placement gap is retained wherever it leaves this much room
    /// for the propagated-timing repair passes. Hard block halos never change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_padded_utilization_milli: Option<u16>,
    /// For an existing legal placement, legalize the new clock cells and
    /// defer optional detailed moves until after sizing and hold repair.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_seeded_detail: bool,
    /// Optional already-gated internal clock net. `port` still identifies the
    /// source clock in SDC; buffering this net preserves the gating logic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_net: Option<String>,
    pub cell: String,
    pub input_pin: String,
    pub output_pin: String,
    pub sink_pin: String,
    /// Optional additional sequential clock sink pin names (for example
    /// negative-edge `CLKN` or `CLK_N` alongside `CLK`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sink_pins: Vec<String>,
    pub max_fanout: usize,
    pub max_buffers: usize,
    pub max_work: usize,
    /// Optional clock-buffer master per tree level. Index 0 is the level that
    /// drives the sinks, index k the level k steps closer to the root; levels
    /// beyond the list reuse its last entry. Empty (the default) uses `cell`
    /// everywhere, which is the previous behaviour. Every master must expose
    /// exactly `input_pin`/`output_pin` as its single input/output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub level_cells: Vec<String>,
    /// Optional fanout per tree level, indexed like `level_cells`, each
    /// capped by `max_fanout` (and the SDC limit). Empty (the default) uses
    /// the cap at every level, which is the previous behaviour. A small
    /// fanout near the root merges only neighbouring groups of the
    /// clustering order: where the sinks are unevenly dense (around macros) an
    /// equal-count group of many upper-level buffers can wrap around the die.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub level_fanout: Vec<usize>,
    /// When a placement seed is present and the tree is rebuilt (no seeded
    /// leaf order), seed the root buffer at the seed of the instance driving
    /// `root_net` (e.g. a clock gate). Otherwise the seeded placer targets
    /// the mean of the root's neighbours, i.e. about the sink centroid, which
    /// can fall inside a macro and legalize to its far side, leaving the
    /// weak driver with a long net. Off (the default) is the previous
    /// behaviour.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root_at_driver: bool,
    /// Order in which sinks, then each level's buffers, are cut into groups of
    /// `max_fanout`. Omission keeps the legacy row-major (y, x) order.
    #[serde(default, skip_serializing_if = "ClockClustering::is_raster")]
    pub clustering: ClockClustering,
    /// Instance-name prefixes of non-inverting buffer trees (`<label>_<depth>_<index>`,
    /// depth 0 drives the original loads) whose same-depth sink sets are
    /// re-partitioned by Hilbert order before CTS. Group sizes are kept.
    /// Requires Hilbert clustering; empty (the default) leaves trees as built.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regroup_prefixes: Vec<String>,
    /// Re-place a design that was placed without a seed from its current
    /// placement: every placed logical cell is seeded at its position, and the
    /// new (and regrouped) buffers start from their pins' centroid, exactly
    /// as with an explicit `place --seed` of this revision. The seed is not
    /// persisted. Off (the default) places the buffered netlist from scratch,
    /// which repeats the whole global placement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed_from_placement: bool,
}
/// Sink grouping policy. Row-major order puts a whole placement row into one
/// group, so a leaf net can span the die; the Hilbert order keeps consecutive
/// groups spatially compact at every level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockClustering {
    #[default]
    Raster,
    Hilbert,
}
impl ClockClustering {
    fn is_raster(&self) -> bool {
        *self == ClockClustering::Raster
    }
}
/// Keep the spatial order, distributing the remainder among the first
/// groups so the smallest sibling never trails the largest by more than one.
fn balanced_groups<T>(items: &[T], limit: usize) -> impl Iterator<Item = &[T]> {
    let count = items.len().div_ceil(limit).max(1);
    let base = items.len() / count;
    let extra = items.len() % count;
    (0..count.min(items.len())).map(move |i| {
        let start = i * base + i.min(extra);
        &items[start..start + base + usize::from(i < extra)]
    })
}

/// Hilbert-curve index of a point on a 2^16 x 2^16 lattice (O(16) integer work).
fn hilbert_index(mut x: u32, mut y: u32) -> u64 {
    const N: u32 = 1 << 16;
    let mut d = 0u64;
    let mut s = N / 2;
    while s > 0 {
        let rx = u32::from(x & s != 0);
        let ry = u32::from(y & s != 0);
        d += u64::from(s) * u64::from(s) * u64::from((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                x = N - 1 - x;
                y = N - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        s /= 2;
    }
    d
}
/// Hilbert keys for integer DBU points, scaled by the common (square) span.
pub fn hilbert_keys(points: &[[i64; 2]]) -> Vec<u64> {
    let lo = |k: usize| points.iter().map(|p| p[k]).min().unwrap_or(0);
    let (x0, y0) = (lo(0), lo(1));
    let span = points
        .iter()
        .map(|p| (p[0] - x0).max(p[1] - y0))
        .max()
        .unwrap_or(0)
        .max(1) as i128;
    let scale = |v: i64| ((v as i128) * i128::from((1u32 << 16) - 1) / span) as u32;
    points
        .iter()
        .map(|p| hilbert_index(scale(p[0] - x0), scale(p[1] - y0)))
        .collect()
}
/// Upper bound on sink connections a regroup pass may touch.
const MAX_REGROUP_SINKS: usize = 4_000_000;

/// Re-partition the sinks of each named buffer-tree level by Hilbert order of
/// their positions, keeping every buffer's sink count. Every buffer at one
/// depth of a tree carries the same non-inverted signal, so only the physical
/// grouping changes. A level whose nets touch a port, an assignment or a
/// non-scalar connection is left unchanged. A level whose buffers `seed`
/// partitions exactly into the current sinks, at the current group sizes,
/// keeps that partition (an earlier regroup of the same design). Returns the
/// regrouped buffers and those of them that kept the seed partition.
fn regroup_trees(
    bundle: &mut PhysicalBundle,
    positions: &[Placed],
    prefixes: &[String],
    seed: &std::collections::BTreeMap<String, Vec<[String; 2]>>,
) -> Result<(Vec<String>, Vec<String>)> {
    if prefixes.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    // label -> depth -> buffer instance indices (netlist order).
    let mut trees: std::collections::BTreeMap<&str, std::collections::BTreeMap<u32, Vec<usize>>> =
        std::collections::BTreeMap::new();
    for (i, instance) in bundle.netlist.instances.iter().enumerate() {
        if !prefixes
            .iter()
            .any(|p| instance.name.starts_with(p.as_str()))
        {
            continue;
        }
        let mut parts = instance.name.rsplitn(3, '_');
        let (Some(index), Some(depth), Some(label)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(_), Ok(depth)) = (index.parse::<u32>(), depth.parse::<u32>()) else {
            continue;
        };
        trees
            .entry(label)
            .or_default()
            .entry(depth)
            .or_default()
            .push(i);
    }
    let trees: Vec<Vec<Vec<usize>>> = trees
        .into_values()
        .map(|levels| levels.into_values().collect())
        .collect();
    // Scalar net -> (instance, connection) sinks; ports and assignments pin a net.
    let mut users: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut touched = 0usize;
    for (i, instance) in bundle.netlist.instances.iter().enumerate() {
        for (c, connection) in instance.connections.iter().enumerate() {
            if let verilog::Expr::Ident(net) = &connection.signal {
                touched += 1;
                if touched > MAX_REGROUP_SINKS {
                    return Err(budget("buffer regroup connection count"));
                }
                users.entry(net.clone()).or_default().push((i, c));
            }
        }
    }
    let mut pinned: HashSet<String> = bundle
        .netlist
        .ports
        .iter()
        .map(|p| p.name.clone())
        .collect();
    for (net, class) in bundle
        .connectivity
        .nets
        .iter()
        .zip(bundle.connectivity.net_classes())
    {
        if !class.is_digital() {
            pinned.extend(net.aliases.iter().cloned());
        }
    }
    fn names(e: &verilog::Expr, out: &mut HashSet<String>) {
        match e {
            verilog::Expr::Ident(n) => {
                out.insert(n.clone());
            }
            verilog::Expr::BitSelect { name, .. } | verilog::Expr::PartSelect { name, .. } => {
                out.insert(name.clone());
            }
            verilog::Expr::Concat(items) => items.iter().for_each(|i| names(i, out)),
            _ => {}
        }
    }
    for a in &bundle.netlist.assigns {
        names(&a.lhs, &mut pinned);
        names(&a.rhs, &mut pinned);
    }
    for instance in &bundle.netlist.instances {
        for connection in &instance.connections {
            if !matches!(connection.signal, verilog::Expr::Ident(_)) {
                names(&connection.signal, &mut pinned);
            }
        }
    }
    let output_pin = |bundle: &PhysicalBundle, i: usize| -> Option<String> {
        let m = &bundle.connectivity.masters[bundle.connectivity.instance_masters[i] as usize];
        let mut outputs = m
            .pins
            .iter()
            .filter(|p| p.direction == Some(Direction::Output));
        match (outputs.next(), outputs.next()) {
            (Some(p), None) => Some(p.name.clone()),
            _ => None,
        }
    };
    let centre = |p: &Placed| [p.x + p.width / 2, p.y + p.height / 2];
    let mut moved: HashMap<usize, [i64; 2]> = HashMap::new();
    let (mut regrouped, mut kept) = (Vec::new(), Vec::new());
    for levels in trees {
        for buffers in levels {
            // (net, sinks) per buffer; any unsupported shape skips the level.
            let mut level = Vec::with_capacity(buffers.len());
            for &b in &buffers {
                let Some(pin) = output_pin(bundle, b) else {
                    level.clear();
                    break;
                };
                let Some(verilog::Expr::Ident(net)) = bundle.netlist.instances[b]
                    .connections
                    .iter()
                    .find(|c| c.pin == pin)
                    .map(|c| &c.signal)
                else {
                    level.clear();
                    break;
                };
                if pinned.contains(net) {
                    level.clear();
                    break;
                }
                let sinks: Vec<(usize, usize)> = users[net]
                    .iter()
                    .copied()
                    .filter(|&(i, _)| i != b)
                    .collect();
                level.push((net.clone(), sinks));
            }
            if level.len() != buffers.len() || level.len() < 2 {
                continue;
            }
            let sinks: Vec<(usize, usize)> =
                level.iter().flat_map(|l| l.1.iter().copied()).collect();
            let points: Vec<[i64; 2]> = sinks
                .iter()
                .map(|&(i, _)| {
                    moved
                        .get(&i)
                        .copied()
                        .unwrap_or_else(|| centre(&positions[i]))
                })
                .collect();
            let index: HashMap<(&str, &str), usize> = sinks
                .iter()
                .enumerate()
                .map(|(k, &(i, c))| {
                    let instance = &bundle.netlist.instances[i];
                    (
                        (instance.name.as_str(), instance.connections[c].pin.as_str()),
                        k,
                    )
                })
                .collect();
            let mut used = vec![false; sinks.len()];
            let seeded: Option<Vec<Vec<usize>>> = buffers
                .iter()
                .zip(&level)
                .map(|(&b, (_, group))| {
                    let names = seed.get(&bundle.netlist.instances[b].name)?;
                    if names.len() != group.len() {
                        return None;
                    }
                    names
                        .iter()
                        .map(|[i, p]| {
                            let k = *index.get(&(i.as_str(), p.as_str()))?;
                            (!std::mem::replace(&mut used[k], true)).then_some(k)
                        })
                        .collect()
                })
                .collect();
            drop(index);
            let reused = seeded.is_some();
            let chunks = seeded.unwrap_or_else(|| {
                let keys = hilbert_keys(&points);
                let mut order: Vec<usize> = (0..sinks.len()).collect();
                order.sort_unstable_by_key(|&k| (keys[k], points[k], sinks[k]));
                let mut at = 0usize;
                level
                    .iter()
                    .map(|(_, group)| {
                        at += group.len();
                        order[at - group.len()..at].to_vec()
                    })
                    .collect()
            });
            for ((&b, (net, _)), chunk) in buffers.iter().zip(&level).zip(&chunks) {
                let (mut sx, mut sy) = (0i128, 0i128);
                for &k in chunk {
                    let (i, c) = sinks[k];
                    bundle.netlist.instances[i].connections[c].signal =
                        verilog::Expr::Ident(net.clone());
                    sx += i128::from(points[k][0]);
                    sy += i128::from(points[k][1]);
                }
                let n = chunk.len().max(1) as i128;
                moved.insert(b, [(sx / n) as i64, (sy / n) as i64]);
                regrouped.push(bundle.netlist.instances[b].name.clone());
                if reused {
                    kept.push(bundle.netlist.instances[b].name.clone());
                }
            }
            for (net, _) in &level {
                users.remove(net);
            }
            // Later (upper) levels see the new sink membership.
            for &(i, c) in &sinks {
                if let verilog::Expr::Ident(net) =
                    &bundle.netlist.instances[i].connections[c].signal
                {
                    users.entry(net.clone()).or_default().push((i, c));
                }
            }
        }
    }
    Ok((regrouped, kept))
}

impl ClockConfig {
    pub(crate) fn ports(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.port.as_str()).chain(self.extra_ports.iter().map(String::as_str))
    }
    /// True when `pin` matches the primary `sink_pin` or any configured `extra_sink_pins`.
    pub fn is_sink_pin(&self, pin: &str) -> bool {
        pin == self.sink_pin || self.extra_sink_pins.iter().any(|extra| extra == pin)
    }
    /// Master for a tree level counted from the sinks (0 = drives the sinks).
    pub fn cell_for_level(&self, level_from_sinks: usize) -> &str {
        match self.level_cells.len() {
            0 => &self.cell,
            n => &self.level_cells[level_from_sinks.min(n - 1)],
        }
    }
    /// Fanout of a tree level counted from the sinks, at most `cap`.
    pub fn fanout_for_level(&self, level_from_sinks: usize, cap: usize) -> usize {
        match self.level_fanout.len() {
            0 => cap,
            n => self.level_fanout[level_from_sinks.min(n - 1)].min(cap),
        }
    }
    /// Every master this configuration may instantiate (deduplicated, ordered).
    pub fn masters(&self) -> Vec<String> {
        let mut out = vec![self.cell.clone()];
        for c in &self.level_cells {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    }
    pub fn validate(&self) -> Result<()> {
        if self
            .max_padded_utilization_milli
            .is_some_and(|p| !(1..=1000).contains(&p))
        {
            return Err(fail("invalid padded clock placement utilization"));
        }
        if self
            .root_net
            .as_ref()
            .is_some_and(|n| !rustroad_core::valid_object_name(n))
        {
            return Err(Error::Invalid("invalid internal clock root name".into()));
        }
        let mut ports = HashSet::new();
        if self.extra_ports.len() >= 64
            || self
                .ports()
                .any(|name| !rustroad_core::valid_object_name(name) || !ports.insert(name))
        {
            return Err(fail("invalid or duplicate clock port"));
        }
        if self.extra_sink_pins.len() > 16
            || self
                .extra_sink_pins
                .iter()
                .any(|n| !rustroad_core::valid_object_name(n))
        {
            return Err(Error::Invalid("invalid clock extra_sink_pins".into()));
        }
        if self.level_cells.len() > 32
            || self
                .level_cells
                .iter()
                .any(|n| !rustroad_core::valid_object_name(n))
        {
            return Err(Error::Invalid("invalid clock level_cells".into()));
        }
        if self.level_fanout.len() > 32 || self.level_fanout.iter().any(|f| !(2..=1024).contains(f))
        {
            return Err(Error::Invalid("invalid clock level_fanout".into()));
        }
        if self.regroup_prefixes.len() > 16
            || self
                .regroup_prefixes
                .iter()
                .any(|p| !rustroad_core::valid_object_name(p))
            || (!self.regroup_prefixes.is_empty() && self.clustering != ClockClustering::Hilbert)
        {
            return Err(Error::Invalid(
                "invalid clock regroup_prefixes (needs Hilbert clustering)".into(),
            ));
        }
        if self.max_fanout < 2
            || self.max_fanout > 1024
            || self.max_buffers > 250_000
            || self.max_work > 16_000_000
            || self.max_work == 0
        {
            return Err(Error::Budget("clock configuration limit".into()));
        }
        if [
            &self.port,
            &self.cell,
            &self.input_pin,
            &self.output_pin,
            &self.sink_pin,
        ]
        .iter()
        .any(|n| !rustroad_core::valid_object_name(n))
            || self.input_pin == self.output_pin
        {
            return Err(Error::Invalid("invalid clock role".into()));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockSink {
    pub instance: String,
    pub pin: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockReport {
    /// Counts partition the flat, storage-backed endpoint arrays by source.
    /// Omitted for the original single-root workspace format.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<ClockDomain>,
    pub sinks: Vec<ClockSink>,
    pub buffers: Vec<String>,
    pub levels: usize,
    pub max_fanout: usize,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<ClockConstraintBinding>,
    /// Buffers of `regroup_prefixes` trees whose sinks were reassigned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regrouped: Vec<String>,
    /// The leaf order came from the placement seed (`clock_sinks`) instead
    /// of the configured clustering.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed_order: bool,
    /// Regrouped buffers that kept the placement seed's partition (`regroup`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seed_regrouped: usize,
    /// The rebuilt root buffer was seeded at the root net's driver
    /// (`root_at_driver`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub root_at_driver: bool,
    /// Validated leaf replacements recorded by the physical timing resizer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub leaf_masters: BTreeMap<String, String>,
    /// Resolved internal clock net when CTS stepped past a single-input clock
    /// root inverter/buffer (e.g. synthesized `negedge clk` on a posedge-only PDK).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_net: Option<String>,
    /// Proven polarity and source of an automatically inferred root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_function: Option<RootFunction>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockDomain {
    pub port: String,
    pub sinks: usize,
    pub buffers: usize,
    pub levels: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_net: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_function: Option<RootFunction>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootFunction {
    pub cell: String,
    pub inverted: bool,
    pub liberty_sha256: String,
}

struct RootCandidate<'a> {
    net: u32,
    name: String,
    cell: &'a str,
    input: &'a str,
    output: &'a str,
    enable: Option<gate::Enable<'a>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockConstraintBinding {
    pub source: crate::pdk::SourcePin,
    pub clock: rustroad_formats::sdc::ClockConstraints,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_clocks: Vec<rustroad_formats::sdc::ClockConstraints>,
}

fn read_constraints(path: &Path, cfg: &ClockConfig) -> Result<ClockConstraintBinding> {
    let (text, source) = crate::pdk::read_input(path, 1024 * 1024, "cts_sdc")?;
    let parse = |s: &str| rustroad_formats::sdc::parse(s).map_err(Error::Invalid);
    let mut by_port = BTreeMap::new();
    if cfg.extra_ports.is_empty() {
        let clock = parse(&text)?;
        by_port.insert(clock.port.clone(), clock);
    } else {
        // A multi-domain CTS projection contains one primary declaration per
        // line. Do not silently drop unsupported timing commands.
        for line in text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            let clock = parse(line)?;
            if by_port.len() >= 64 || by_port.insert(clock.port.clone(), clock).is_some() {
                return Err(fail("duplicate or excessive SDC clock roots"));
            }
        }
    }
    let mut clocks = cfg.ports().map(|port| {
        by_port
            .remove(port)
            .ok_or_else(|| fail("SDC clock port differs from physical clock configuration"))
    });
    let clock = clocks.next().unwrap()?;
    let extra_clocks = clocks.collect::<Result<_>>()?;
    if !by_port.is_empty() {
        return Err(fail("SDC has unconfigured clock roots"));
    }
    Ok(ClockConstraintBinding {
        source,
        clock,
        extra_clocks,
    })
}
fn is_zero(n: &usize) -> bool {
    *n == 0
}
fn fail(s: &str) -> Error {
    Error::Invalid(s.into())
}
fn budget(s: &str) -> Error {
    Error::Budget(s.into())
}
pub(crate) fn root_net(bundle: &PhysicalBundle, cfg: &ClockConfig) -> Result<u32> {
    let internal = cfg.root_net.as_deref().or_else(|| {
        bundle
            .clock_tree
            .as_ref()
            .and_then(|t| t.root_net.as_deref())
    });
    source_net(bundle, &cfg.port, internal)
}

pub(crate) fn source_net(
    bundle: &PhysicalBundle,
    port_name: &str,
    internal_name: Option<&str>,
) -> Result<u32> {
    let p = bundle
        .connectivity
        .ports
        .iter()
        .find(|p| p.name == port_name)
        .ok_or_else(|| fail("clock port absent"))?;
    if p.direction != Direction::Input || p.bits.len() != 1 || p.bits[0] != port_name {
        return Err(fail("clock must be one scalar input port"));
    }
    let root = bundle
        .connectivity
        .nets
        .iter()
        .position(|n| n.aliases.iter().any(|name| name == port_name))
        .map(|n| n as u32)
        .ok_or_else(|| fail("clock source net absent"))?;
    let classes = bundle.connectivity.net_classes();
    if !classes[root as usize].is_digital() {
        return Err(fail("CTS requires a digital source net"));
    }
    for pin in &bundle.connectivity.pins {
        if pin.net == Some(root)
            && let PinOwner::Port { port, .. } = pin.owner
            && bundle.connectivity.ports[port as usize].name != port_name
        {
            return Err(fail("clock source aliases another top-level port"));
        }
    }
    let Some(name) = internal_name else {
        return Ok(root);
    };
    let internal = bundle
        .connectivity
        .nets
        .iter()
        .position(|n| n.aliases.iter().any(|a| a == name))
        .map(|n| n as u32)
        .ok_or_else(|| fail("configured internal clock net absent"))?;
    if !classes[internal as usize].is_digital() {
        return Err(fail("CTS requires a digital internal net"));
    }
    if internal == root {
        return Ok(root);
    }
    let mut drivers = 0;
    for pin in &bundle.connectivity.pins {
        if pin.net != Some(internal) {
            continue;
        }
        let PinOwner::Instance { instance, terminal } = pin.owner else {
            return Err(fail("internal clock root aliases a top-level port"));
        };
        let master = &bundle.connectivity.masters
            [bundle.connectivity.instance_masters[instance as usize] as usize];
        let terminal = &master.pins[terminal as usize];
        if terminal.direction == Some(Direction::Output) && !terminal.use_.is_supply() {
            drivers += 1;
        }
    }
    if drivers != 1 {
        return Err(fail("internal clock root must have exactly one driver"));
    }
    Ok(internal)
}
fn master<'a>(
    bundle: &'a PhysicalBundle,
    cfg: &ClockConfig,
    name: &str,
) -> Result<&'a rustroad_core::connectivity::Master> {
    let m = bundle
        .connectivity
        .masters
        .iter()
        .find(|m| m.name == name)
        .ok_or_else(|| fail("clock buffer master absent"))?;
    let inputs: Vec<_> = m
        .pins
        .iter()
        .filter(|p| !p.use_.is_supply() && p.direction == Some(Direction::Input))
        .collect();
    let outputs: Vec<_> = m
        .pins
        .iter()
        .filter(|p| !p.use_.is_supply() && p.direction == Some(Direction::Output))
        .collect();
    if inputs.len() != 1
        || outputs.len() != 1
        || inputs[0].name != cfg.input_pin
        || outputs[0].name != cfg.output_pin
    {
        return Err(fail(
            "clock buffer must have the configured one input and one output",
        ));
    }
    Ok(m)
}

/// A LEF `ANTENNACELL` master with exactly one non-supply pin, an input: an
/// antenna diode. It may stay on the clock source net as a passive load (it
/// still counts toward the net's fanout); it is never a clock sink.
pub(crate) fn is_passive_antenna(master: &rustroad_core::connectivity::Master) -> bool {
    let signal: Vec<_> = master.pins.iter().filter(|p| !p.use_.is_supply()).collect();
    master.class.as_deref().is_some_and(|c| {
        c.split_whitespace()
            .any(|w| w.eq_ignore_ascii_case("ANTENNACELL"))
    }) && signal.len() == 1
        && signal[0].direction == Some(Direction::Input)
}

pub(crate) fn validate_tree(bundle: &PhysicalBundle) -> Result<()> {
    let Some(report) = &bundle.clock_tree else {
        return Ok(());
    };
    let cfg = bundle
        .config
        .as_ref()
        .and_then(|c| c.clock.as_ref())
        .ok_or_else(|| fail("clock tree without configuration"))?;
    cfg.validate()?;
    for name in cfg.masters() {
        master(bundle, cfg, &name)?;
    }
    let fanout = if let Some(c) = &report.constraints {
        c.clock.validate().map_err(Error::Invalid)?;
        for clock in &c.extra_clocks {
            clock.validate().map_err(Error::Invalid)?;
        }
        if c.extra_clocks.iter().map(|c| &c.port).ne(&cfg.extra_ports)
            || c.clock.port != cfg.port
            || c.source.bytes > 1024 * 1024
            || c.source.sha256.len() != 64
            || !c.source.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(fail("clock constraint source/port mismatch"));
        }
        cfg.max_fanout
            .min(c.clock.max_fanout.unwrap_or(cfg.max_fanout))
    } else {
        cfg.max_fanout
    };
    if report.buffers.is_empty()
        || report.buffers.len() > cfg.max_buffers
        || report.sinks.is_empty()
        || report.sinks.len() > cfg.max_work
        || report.sinks.len() > cfg.max_buffers.saturating_mul(fanout)
        || report.levels == 0
        || report.levels > 32
        || report.max_fanout != fanout
    {
        return Err(budget("clock report limit"));
    }
    let by_name: HashMap<_, _> = bundle
        .netlist
        .instances
        .iter()
        .enumerate()
        .map(|(i, x)| (x.name.as_str(), i))
        .collect();
    let buffers: HashSet<_> = report
        .buffers
        .iter()
        .map(|n| {
            by_name
                .get(n.as_str())
                .copied()
                .ok_or_else(|| fail("clock buffer missing"))
        })
        .collect::<Result<_>>()?;
    let leaves: HashSet<_> = report
        .sinks
        .iter()
        .map(|s| {
            Ok((
                *by_name
                    .get(s.instance.as_str())
                    .ok_or_else(|| fail("clock sink missing"))?,
                s.pin.as_str(),
            ))
        })
        .collect::<Result<_>>()?;
    if buffers.len() != report.buffers.len() || leaves.len() != report.sinks.len() {
        return Err(fail("duplicate clock report endpoint"));
    }
    for (name, cell) in &report.leaf_masters {
        if !by_name
            .get(name.as_str())
            .is_some_and(|i| buffers.contains(i))
        {
            return Err(fail("clock leaf replacement does not name a tree buffer"));
        }
        master(bundle, cfg, cell)?;
    }
    if report
        .root_net
        .as_ref()
        .is_some_and(|n| !rustroad_core::valid_object_name(n))
    {
        return Err(fail("invalid clock report root_net"));
    }
    let model = &bundle.connectivity;
    let mut queue = VecDeque::new();
    let mut domains = HashMap::new();
    if report.domains.is_empty() && cfg.extra_ports.is_empty() {
        queue.push_back((root_net(bundle, cfg)?, 0usize, report.levels, 0usize));
    } else {
        if report.domains.len() != cfg.ports().count()
            || report.domains.iter().map(|d| d.levels).max() != Some(report.levels)
        {
            return Err(fail("clock domain count or depth mismatch"));
        }
        let (mut nb, mut ns) = (0usize, 0usize);
        for (domain, (port, d)) in cfg.ports().zip(&report.domains).enumerate() {
            if port != d.port
                || d.levels == 0
                || d.buffers == 0
                || d.sinks == 0
                || d.buffers > buffers.len() - nb
                || d.sinks > leaves.len() - ns
                || d.root_net
                    .as_deref()
                    .is_some_and(|n| !rustroad_core::valid_object_name(n))
            {
                return Err(fail("invalid clock domain"));
            }
            let root = if domain == 0 {
                if d.root_net != report.root_net {
                    return Err(fail("primary clock root mismatch"));
                }
                root_net(bundle, cfg)?
            } else {
                source_net(bundle, port, d.root_net.as_deref())?
            };
            for b in &report.buffers[nb..nb + d.buffers] {
                domains.insert((by_name[b.as_str()], cfg.input_pin.as_str()), domain);
            }
            for s in &report.sinks[ns..ns + d.sinks] {
                domains.insert((by_name[s.instance.as_str()], s.pin.as_str()), domain);
            }
            nb += d.buffers;
            ns += d.sinks;
            queue.push_back((root, 0, d.levels, domain));
        }
        if nb != buffers.len() || ns != leaves.len() {
            return Err(fail("clock domain coverage mismatch"));
        }
    }
    // Only clock-tree nets need receiver lists. Collecting every data-net
    // receiver duplicated the complete design graph during clock validation.
    let mut receivers = HashMap::with_capacity(buffers.len() + 1);
    for &(root, ..) in &queue {
        if receivers.insert(root, Vec::new()).is_some() {
            return Err(fail("merged clock roots"));
        }
    }
    let mut outputs = HashMap::new();
    for pin in &model.pins {
        if let (PinOwner::Instance { instance, terminal }, Some(net)) = (pin.owner, pin.net) {
            let spec = &model.masters[model.instance_masters[instance as usize] as usize].pins
                [terminal as usize];
            if spec.use_.is_supply() {
                continue;
            }
            if spec.direction == Some(Direction::Output)
                && buffers.contains(&(instance as usize))
                && spec.name == cfg.output_pin
            {
                outputs.insert(instance as usize, net);
                if receivers.insert(net, Vec::new()).is_some() {
                    return Err(fail("merged clock-buffer output net"));
                }
            }
        }
    }
    let mut receiver_count = 0usize;
    for pin in &model.pins {
        if let (PinOwner::Instance { instance, terminal }, Some(net)) = (pin.owner, pin.net)
            && let Some(list) = receivers.get_mut(&net)
        {
            let master = &model.masters[model.instance_masters[instance as usize] as usize];
            let spec = &master.pins[terminal as usize];
            if !spec.use_.is_supply()
                && spec.direction == Some(Direction::Input)
                && !is_passive_antenna(master)
            {
                receiver_count += 1;
                if receiver_count > cfg.max_work || list.len() >= fanout {
                    return Err(budget("clock receiver work/fanout limit"));
                }
                list.push((instance as usize, terminal as usize));
            }
        }
    }
    let mut visited = HashSet::new();
    let mut seen_buffers = HashSet::new();
    let mut seen_leaves = HashSet::new();
    let mut work = 0usize;
    while let Some((net, depth, levels, domain)) = queue.pop_front() {
        if depth > 32 || !visited.insert(net) {
            return Err(fail("clock cycle or merged tree branch"));
        }
        let list = receivers
            .get(&net)
            .ok_or_else(|| fail("clock output net missing"))?;
        if list.is_empty() || list.len() > fanout {
            return Err(fail("clock fanout exceeded"));
        }
        for &(instance, terminal) in list {
            work += 1;
            if work > cfg.max_work {
                return Err(budget("clock validation max_work"));
            }
            let master = &model.masters[model.instance_masters[instance] as usize];
            let pin = &master.pins[terminal];
            if !domains.is_empty() && domains.get(&(instance, pin.name.as_str())) != Some(&domain) {
                return Err(fail("clock branch belongs to another domain"));
            }
            if buffers.contains(&instance) {
                if pin.name != cfg.input_pin || !seen_buffers.insert(instance) {
                    return Err(fail("clock buffer wiring error"));
                }
                // A buffer driven from BFS depth d sits levels - d
                // levels above the sinks (1-based), i.e. index levels-d-1.
                let level = levels
                    .checked_sub(depth + 1)
                    .ok_or_else(|| fail("clock buffer deeper than the reported levels"))?;
                let inst = &bundle.netlist.instances[instance];
                let expected = match report.leaf_masters.get(&inst.name) {
                    Some(cell) if level == 0 => cell.as_str(),
                    Some(_) => return Err(fail("clock master replacement requires a leaf")),
                    None => cfg.cell_for_level(level),
                };
                if inst.cell != expected {
                    return Err(fail("clock buffer master differs from its level policy"));
                }
                queue.push_back((
                    *outputs
                        .get(&instance)
                        .ok_or_else(|| fail("clock buffer output missing"))?,
                    depth + 1,
                    levels,
                    domain,
                ));
            } else {
                if !cfg.is_sink_pin(&pin.name)
                    || !leaves.contains(&(instance, pin.name.as_str()))
                    || depth != levels
                {
                    return Err(fail("clock sink/depth mismatch"));
                }
                seen_leaves.insert((instance, pin.name.as_str()));
            }
        }
    }
    if seen_leaves.len() != leaves.len() || seen_buffers.len() != buffers.len() {
        return Err(fail("disconnected clock tree"));
    }
    Ok(())
}

pub fn synthesize(path: &Path, base_rev: &str, limits: &Limits) -> Result<Summary> {
    synthesize_with_sdc(path, base_rev, limits, None)
}

pub fn synthesize_with_sdc(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    sdc: Option<&Path>,
) -> Result<Summary> {
    synthesize_with_liberty(path, base_rev, limits, sdc, None)
}

/// Automatic traversal behind a single clock root requires a Liberty function.
/// Explicitly configured internal clocks can also be driven by multi-input gates.
pub fn synthesize_with_liberty(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    sdc: Option<&Path>,
    liberty: Option<&Path>,
) -> Result<Summary> {
    synthesize_with_dont_use(path, base_rev, limits, sdc, liberty, &[])
}

fn check_masters(cfg: &ClockConfig, patterns: &[String]) -> Result<()> {
    let policy = rustroad_core::dont_use::DontUse::new(patterns)?;
    for name in cfg.masters() {
        if policy.excludes_buffer(&name) {
            return Err(Error::Input {
                code: "CTS_DONT_USE",
                message: format!("prohibited clock buffer {name}"),
            });
        }
    }
    Ok(())
}

/// Cap the soft placement gap by the whitespace actually available after
/// adding clock cells. Work in row widths so even very large DBU coordinates
/// need no floating-point density or die-area products.
fn spacing_budget(total: i128, used: i128, site: i64, count: usize, limit: u16) -> u32 {
    let per_site = i128::from(site) * count as i128;
    let free = (total * i128::from(limit) / 1000 - used).max(0);
    free.checked_div(per_site)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(u32::MAX)
}

struct DomainPlan {
    current: Vec<(usize, String)>,
    leaves: Vec<ClockSink>,
    root_signal: String,
    discovered_root_net: Option<String>,
    root_function: Option<RootFunction>,
    root_driver: Option<String>,
    seed_order: bool,
}

fn plan_domain(
    bundle: &PhysicalBundle,
    positions: &[Placed],
    cfg: &ClockConfig,
    liberty: Option<&Path>,
    fanout: usize,
) -> Result<DomainPlan> {
    let port_root = source_net(bundle, &cfg.port, cfg.root_net.as_deref())?;
    // When no explicit internal `root_net` is configured and the top clock port
    // drives a proven clock inverter, buffer or latch-controlled AND,
    // balance the output net without modifying the gating circuit.
    let mut root_function = None;
    let (root, root_signal, discovered_root_net) = if cfg.root_net.is_none() {
        if let Some(candidate) = gate::discover(bundle, cfg, port_root) {
            let path = liberty.ok_or_else(|| {
                fail(
                    "automatic clock root requires --liberty to verify buffer or inverter function or latch-controlled gate",
                )
            })?;
            let (text, source) = crate::pdk::read_input(path, 128 << 20, "cts_liberty")?;
            let inverted = liberty::root_inverted(
                &text,
                candidate.cell,
                candidate.input,
                candidate.output,
                candidate.enable.as_ref(),
            )?;
            root_function = Some(RootFunction {
                cell: candidate.cell.into(),
                inverted,
                liberty_sha256: source.sha256,
            });
            (candidate.net, candidate.name.clone(), Some(candidate.name))
        } else {
            (port_root, cfg.port.clone(), None)
        }
    } else {
        (
            port_root,
            cfg.root_net.as_ref().unwrap_or(&cfg.port).clone(),
            None,
        )
    };
    if !bundle.connectivity.net_classes()[root as usize].is_digital() {
        return Err(fail("CTS cannot buffer a protected net"));
    }
    // The instance driving an internal root net, where `root_at_driver`
    // seeds a rebuilt root buffer (root_net admits exactly one driver).
    let root_driver = if cfg.root_at_driver {
        bundle.connectivity.pins.iter().find_map(|pin| {
            let PinOwner::Instance { instance, terminal } = pin.owner else {
                return None;
            };
            let spec = &bundle.connectivity.masters
                [bundle.connectivity.instance_masters[instance as usize] as usize]
                .pins[terminal as usize];
            (pin.net == Some(root)
                && spec.direction == Some(Direction::Output)
                && !spec.use_.is_supply())
            .then(|| bundle.netlist.instances[instance as usize].name.clone())
        })
    } else {
        None
    };
    let mut sinks = Vec::new();
    for pin in &bundle.connectivity.pins {
        if pin.net == Some(root)
            && let PinOwner::Instance { instance, terminal } = pin.owner
        {
            let m = &bundle.connectivity.masters
                [bundle.connectivity.instance_masters[instance as usize] as usize];
            if is_passive_antenna(m) {
                continue;
            }
            let p = &m.pins[terminal as usize];
            if p.direction == Some(Direction::Output) {
                continue;
            }
            if !cfg.is_sink_pin(&p.name) || p.direction != Some(Direction::Input) {
                return Err(fail("clock root drives an unsupported non-clock pin"));
            }
            sinks.push((
                positions[instance as usize].y,
                positions[instance as usize].x,
                instance as usize,
                p.name.clone(),
            ));
            if sinks.len() > cfg.max_work || sinks.len() > cfg.max_buffers.saturating_mul(fanout) {
                return Err(budget("clock sink count"));
            }
        }
    }
    if sinks.is_empty() {
        return Err(fail("clock has no selected sinks"));
    }
    // Chunking follows the sink order, so the leaf order of an earlier tree
    // over the same sinks (placement seed) reproduces its whole topology.
    let seeded: Option<Vec<u64>> = bundle.placement_seed.as_ref().and_then(|seed| {
        if seed.clock_sinks.len() < sinks.len() {
            return None;
        }
        let order: HashMap<&str, u64> = seed
            .clock_sinks
            .iter()
            .zip(0u64..)
            .map(|(name, k)| (name.as_str(), k))
            .collect();
        sinks
            .iter()
            .map(|s| {
                order
                    .get(bundle.netlist.instances[s.2].name.as_str())
                    .copied()
            })
            .collect()
    });
    let seed_order = seeded.is_some();
    let keys = match (seeded, cfg.clustering) {
        (Some(keys), _) => keys,
        (None, ClockClustering::Raster) => vec![0; sinks.len()],
        (None, ClockClustering::Hilbert) => {
            hilbert_keys(&sinks.iter().map(|s| [s.1, s.0]).collect::<Vec<_>>())
        }
    };
    let mut sinks: Vec<_> = keys.into_iter().zip(sinks).collect();
    sinks.sort_unstable_by(|(ka, a), (kb, b)| {
        (ka, a.0, a.1).cmp(&(kb, b.0, b.1)).then_with(|| {
            bundle.netlist.instances[a.2]
                .name
                .cmp(&bundle.netlist.instances[b.2].name)
                .then_with(|| a.3.cmp(&b.3))
        })
    });
    let sinks: Vec<_> = sinks.into_iter().map(|(_, s)| s).collect();
    let leaves: Vec<_> = sinks
        .iter()
        .map(|s| ClockSink {
            instance: bundle.netlist.instances[s.2].name.clone(),
            pin: s.3.clone(),
        })
        .collect();
    let current: Vec<(usize, String)> = sinks.into_iter().map(|s| (s.2, s.3)).collect();
    Ok(DomainPlan {
        current,
        leaves,
        root_signal,
        discovered_root_net,
        root_function,
        root_driver,
        seed_order,
    })
}

/// Reject forbidden explicitly configured masters before constructing a
/// tree. CTS has no implicit replacement library or alternative pin mapping.
pub fn synthesize_with_dont_use(
    path: &Path,
    base_rev: &str,
    limits: &Limits,
    sdc: Option<&Path>,
    liberty: Option<&Path>,
    dont_use: &[String],
) -> Result<Summary> {
    let lock = crate::lock(path, false, true)?;
    let current = crate::head(path)?;
    crate::check_base(base_rev, &current)?;
    let snapshot = crate::load(path, lock, limits)?;
    if snapshot.metadata().stage != Stage::Placed {
        return Err(fail("place the design before clock synthesis"));
    }
    let positions: Vec<Placed> = snapshot.records().collect();
    let own_seed = match snapshot.metadata().physical.as_ref() {
        Some(b)
            if b.placement_seed.is_none()
                && b.config
                    .as_ref()
                    .and_then(|c| c.clock.as_ref())
                    .is_some_and(|c| c.seed_from_placement) =>
        {
            Some(crate::placement_seed::from_snapshot(&snapshot)?)
        }
        _ => None,
    };
    let (_lock, mut metadata) = snapshot.into_metadata();
    let bundle = metadata
        .physical
        .as_mut()
        .ok_or_else(|| fail("mapped design required"))?;
    if bundle.clock_tree.is_some() {
        return Err(fail(
            "clock tree already exists; reimport to choose a new topology",
        ));
    }
    let seeded_here = own_seed.is_some();
    if let Some(seed) = own_seed {
        bundle.placement_seed = Some(seed);
    }
    let cfg = bundle
        .config
        .as_ref()
        .and_then(|c| c.clock.clone())
        .ok_or_else(|| fail("clock configuration required"))?;
    cfg.validate()?;
    check_masters(&cfg, dont_use)?;
    let constraints = sdc.map(|p| read_constraints(p, &cfg)).transpose()?;
    let fanout = cfg.max_fanout.min(
        constraints
            .as_ref()
            .and_then(|c| c.clock.max_fanout)
            .unwrap_or(cfg.max_fanout),
    );
    let mut sizes = HashMap::new();
    for name in cfg.masters() {
        sizes.insert(name.clone(), master(bundle, &cfg, &name)?.size);
    }
    let regroup_seed = bundle
        .placement_seed
        .as_ref()
        .map(|s| s.regroup.clone())
        .unwrap_or_default();
    let (regrouped, kept) =
        regroup_trees(bundle, &positions, &cfg.regroup_prefixes, &regroup_seed)?;
    drop(regroup_seed);
    let mut plans = Vec::new();
    let mut total = 0usize;
    for (index, port) in cfg.ports().enumerate() {
        let mut domain = cfg.clone();
        domain.port = port.to_string();
        if index != 0 {
            domain.root_net = None;
        }
        let plan = plan_domain(bundle, &positions, &domain, liberty, fanout)?;
        total += plan.leaves.len();
        if total > cfg.max_work || total > cfg.max_buffers.saturating_mul(fanout) {
            return Err(budget("aggregate clock sink count"));
        }
        plans.push(plan);
    }
    // clear_fillers retains the logical instance order. Remap the sorted sink
    // indices even when a valid loaded revision interleaves generated cells.
    let removed: Vec<usize> = {
        let generated: HashSet<&str> = bundle
            .generated_fillers
            .iter()
            .chain(&bundle.generated_taps)
            .map(String::as_str)
            .collect();
        bundle
            .netlist
            .instances
            .iter()
            .enumerate()
            .filter_map(|(i, instance)| generated.contains(instance.name.as_str()).then_some(i))
            .collect()
    };
    for plan in &mut plans {
        for (index, _) in &mut plan.current {
            *index -= removed.partition_point(|removed| removed < index);
        }
    }
    drop(removed);
    crate::physical::clear_fillers(&mut metadata.design, bundle)?;
    let mut names: HashSet<String> = bundle
        .netlist
        .instances
        .iter()
        .map(|i| i.name.as_str())
        .chain(bundle.netlist.wires.iter().map(|w| w.name.as_str()))
        .chain(bundle.netlist.ports.iter().map(|p| p.name.as_str()))
        .filter(|n| n.starts_with("rr_clkbuf_") || n.starts_with("rr_clock_"))
        .map(str::to_owned)
        .collect();
    let mut buffers = Vec::new();
    let available_buffers = bundle
        .config
        .as_ref()
        .unwrap()
        .max_added_cells
        .saturating_sub(bundle.port_buffers.len())
        .saturating_sub(bundle.input_buffers.as_ref().map_or(0, |r| r.buffers.len()))
        .saturating_sub(bundle.ties.as_ref().map_or(0, |t| t.new_cells));
    let mut work = 0usize;
    let mut domains = Vec::new();
    let mut leaves = Vec::with_capacity(total);
    let mut root_seeds = Vec::new();
    let seed_order = plans.iter().all(|plan| plan.seed_order);
    let mut sequence = 0usize;
    for (port, plan) in cfg.ports().zip(plans) {
        let first = buffers.len();
        let mut levels = 0usize;
        let DomainPlan {
            mut current,
            root_signal,
            ..
        } = plan;
        loop {
            levels += 1;
            if levels > 32 {
                return Err(budget("clock tree depth"));
            }
            let cell = cfg.cell_for_level(levels - 1).to_string();
            let size = sizes[&cell];
            let mut next = Vec::new();
            for group in balanced_groups(&current, cfg.fanout_for_level(levels - 1, fanout)) {
                work = work
                    .checked_add(group.len() + 1)
                    .ok_or_else(|| budget("clock work overflow"))?;
                if work > cfg.max_work {
                    return Err(budget("clock max_work"));
                }
                if buffers.len() >= cfg.max_buffers
                    || buffers.len() >= available_buffers
                    || metadata.design.cells.len() >= limits.max_cells
                {
                    return Err(budget("clock buffer count"));
                }
                let (name, net) = loop {
                    if sequence > cfg.max_work {
                        return Err(budget("clock name collision budget"));
                    }
                    let n = format!("rr_clkbuf_{sequence}");
                    let w = format!("rr_clock_{sequence}");
                    sequence += 1;
                    if !names.contains(&n) && !names.contains(&w) {
                        names.insert(n.clone());
                        names.insert(w.clone());
                        break (n, w);
                    }
                };
                for (instance, sink_pin) in group {
                    let pin = if levels == 1 {
                        sink_pin.as_str()
                    } else {
                        cfg.input_pin.as_str()
                    };
                    bundle.netlist.instances[*instance]
                        .connections
                        .iter_mut()
                        .find(|c| c.pin == pin)
                        .ok_or_else(|| fail("clock sink connection absent"))?
                        .signal = verilog::Expr::Ident(net.clone());
                }
                let i = bundle.netlist.instances.len();
                bundle.netlist.instances.push(verilog::Instance {
                    name: name.clone(),
                    cell: cell.clone(),
                    connections: vec![
                        verilog::Connection {
                            pin: cfg.input_pin.clone(),
                            signal: verilog::Expr::Ident(root_signal.clone()),
                        },
                        verilog::Connection {
                            pin: cfg.output_pin.clone(),
                            signal: verilog::Expr::Ident(net.clone()),
                        },
                    ],
                });
                bundle.netlist.wires.push(verilog::Wire {
                    name: net,
                    range: None,
                });
                metadata.design.cells.push(Cell {
                    fixed: None,
                    name: name.clone(),
                    master: cell.clone(),
                    width: size[0],
                    height: size[1],
                });
                buffers.push(name);
                next.push((i, cfg.input_pin.clone()));
            }
            current = next;
            if current.len() == 1 {
                break;
            }
        }
        if let Some(driver) = plan.root_driver {
            root_seeds.push((buffers.last().unwrap().clone(), driver));
        }
        domains.push(ClockDomain {
            port: port.to_owned(),
            levels,
            buffers: buffers.len() - first,
            sinks: plan.leaves.len(),
            root_net: plan.discovered_root_net,
            root_function: plan.root_function,
        });
        leaves.extend(plan.leaves);
    }
    let levels = domains.iter().map(|d| d.levels).max().unwrap();
    let discovered_root_net = domains[0].root_net.clone();
    let root_function = domains[0].root_function.clone();
    if domains.len() == 1 {
        domains.clear();
    }
    bundle.clock_tree = Some(ClockReport {
        domains,
        sinks: leaves,
        buffers,
        levels,
        max_fanout: fanout,
        scope: "unrouted level-balanced topology; no skew/RC guarantee".into(),
        constraints,
        regrouped,
        seed_order,
        seed_regrouped: kept.len(),
        root_at_driver: false,
        leaf_masters: BTreeMap::new(),
        root_net: discovered_root_net,
        root_function,
    });
    let mut root_seeded = false;
    if cfg.clustering == ClockClustering::Hilbert
        && let Some(seed) = bundle.placement_seed.as_mut()
    {
        // A seed recorded for an earlier tree names different groups; new
        // buffers start from their own pins' centroid instead. A reused leaf
        // order rebuilds the same groups under the same names.
        let tree = bundle.clock_tree.as_ref().unwrap();
        let rebuilt = if seed_order {
            &[][..]
        } else {
            &tree.buffers[..]
        };
        let kept: HashSet<&String> = kept.iter().collect();
        for name in rebuilt
            .iter()
            .chain(tree.regrouped.iter().filter(|n| !kept.contains(n)))
        {
            seed.cells.remove(name);
            seed.mirrored_x.remove(name);
        }
        for (name, driver) in root_seeds {
            if !seed_order && let Some(at) = seed.cells.get(&driver).copied() {
                seed.cells.insert(name, at);
                root_seeded = true;
            }
        }
    }
    if root_seeded {
        bundle.clock_tree.as_mut().unwrap().root_at_driver = true;
    }
    if let Some(limit) = cfg.max_padded_utilization_milli
        && let Some(physical) = bundle.config.as_mut()
    {
        let d = &metadata.design;
        let width = d
            .rows
            .iter()
            .map(|row| i128::from(row.x_end) - i128::from(row.x_start))
            .sum();
        let used = d
            .cells
            .iter()
            .map(|c| i128::from(c.width) * (i128::from(c.height) / i128::from(d.site.height)))
            .sum();
        let count = d.cells.iter().filter(|c| c.fixed.is_none()).count();
        let gap = spacing_budget(width, used, d.site.width, count, limit);
        physical.cell_spacing_sites = physical.cell_spacing_sites.min(gap);
    }
    crate::physical::relink(bundle)?;
    validate_tree(bundle)?;
    let supply = crate::physical::plan_supply(&metadata.design, bundle, limits.max_expansions)?;
    let initial = rustroad_core::place_design_cpu_ref(&metadata.design, limits)?;
    // Keep pin escape, site, halo, supply, tap and filler checks active.
    // Only the optional detailed refinement is shared with the resize pass.
    let saved_passes = if cfg.defer_seeded_detail && bundle.placement_seed.is_some() {
        bundle
            .config
            .as_mut()
            .and_then(|c| c.placer.as_mut())
            .map(|p| std::mem::take(&mut p.detailed_passes))
    } else {
        None
    };
    let (records, extra) = crate::physical::prepare_with_device(
        &mut metadata.design,
        bundle,
        initial.cells,
        limits,
        rusteda_compute::device::DeviceChoice::Cpu,
        supply,
        None,
    )?;
    if let Some(passes) = saved_passes
        && let Some(placer) = bundle.config.as_mut().and_then(|c| c.placer.as_mut())
    {
        placer.detailed_passes = passes;
    }
    if seeded_here {
        bundle.placement_seed = None;
    }
    metadata.expansions = initial
        .expansions
        .checked_add(extra)
        .ok_or_else(|| budget("clock placement work overflow"))?;
    if metadata.expansions > limits.max_expansions {
        return Err(budget("clock placement expansion cap"));
    }
    metadata.parent_revision = crate::head(path)?;
    metadata.stage = Stage::Placed;
    crate::commit(path, metadata, &records)
}

#[cfg(test)]
mod tests {
    #[test]
    fn spacing_budget_reserves_repair_space_and_rounds_down() {
        assert_eq!(spacing_budget(1000, 600, 10, 10, 800), 2);
        assert_eq!(spacing_budget(1000, 601, 10, 10, 800), 1);
        assert_eq!(spacing_budget(1000, 810, 10, 10, 800), 0);
        assert_eq!(spacing_budget(1000, 810, 10, 0, 800), u32::MAX);
    }

    #[test]
    fn spatial_siblings_are_balanced_at_every_level() {
        let sizes = |n| {
            super::balanced_groups(&vec![(); n], 16)
                .map(<[_]>::len)
                .collect::<Vec<_>>()
        };
        assert_eq!(sizes(17), [9, 8]);
        assert_eq!(sizes(33), [11, 11, 11]);
        for mut n in [2, 16, 17, 33, 257, 4097] {
            while n > 1 {
                let s = sizes(n);
                assert_eq!(s.iter().sum::<usize>(), n);
                assert!(s[0] <= 16 && s[0] - s[s.len() - 1] <= 1);
                n = s.len();
            }
        }
    }

    use super::*;

    #[test]
    fn multi_clock_ports_are_distinct_bounded_and_round_trip_with_macro_sinks() {
        let json = serde_json::json!({
            "port":"fast", "extra_ports":["slow", "aux"], "clustering":"hilbert",
            "cell":"BUF", "input_pin":"A", "output_pin":"Y", "sink_pin":"CK",
            "max_fanout":8, "max_buffers":65536, "max_work":16000000,
            "extra_sink_pins":["CLKN", "CLK_N", "A_CLK"]
        });
        let mut cfg: ClockConfig = serde_json::from_value(json.clone()).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.ports().collect::<Vec<_>>(), ["fast", "slow", "aux"]);
        assert!(cfg.is_sink_pin("A_CLK"));
        assert!(!cfg.is_sink_pin("A_ADDR"));
        assert_eq!(serde_json::to_value(&cfg).unwrap(), json);
        cfg.extra_ports.push("fast".into());
        assert!(cfg.validate().is_err());
        let mut bad = json;
        bad["extra_port"] = serde_json::json!("misspelled");
        assert!(serde_json::from_value::<ClockConfig>(bad).is_err());
    }

    #[test]
    fn clock_exclusions_cover_default_and_per_level_buffers() {
        let mut cfg: ClockConfig = serde_json::from_value(serde_json::json!({
            "port":"clk", "cell":"BUF", "input_pin":"A", "output_pin":"Y",
            "sink_pin":"CK", "max_fanout":8, "max_buffers":8, "max_work":64,
            "level_cells":["BUF","sky130_fd_sc_hd__clkdlybuf4s15_1"]
        }))
        .unwrap();
        assert!(check_masters(&cfg, &["BUF2".into()]).is_ok());
        for pattern in ["BUF", "sky130_fd_sc_hd__clkdly*"] {
            assert!(
                check_masters(&cfg, &[pattern.into()])
                    .unwrap_err()
                    .to_string()
                    .contains("CTS_DONT_USE")
            );
        }
        cfg.level_cells = vec!["sky130_fd_sc_hd__probec_p_8".into()];
        assert!(check_masters(&cfg, &[]).is_err());
    }

    #[test]
    fn hilbert_prefix_fills_a_square_with_unit_steps() {
        // The first 4^6 curve cells are exactly the 64x64 corner square and
        // consecutive cells are lattice neighbours (16 KiB of state).
        let mut at = vec![None; 64 * 64];
        for x in 0..64u32 {
            for y in 0..64u32 {
                let d = hilbert_index(x, y) as usize;
                assert!(d < at.len() && at[d].is_none());
                at[d] = Some((x, y));
            }
        }
        for w in at.windows(2) {
            let (a, b) = (w[0].unwrap(), w[1].unwrap());
            assert_eq!(a.0.abs_diff(b.0) + a.1.abs_diff(b.1), 1);
        }
        assert_eq!(hilbert_index(0, 0), 0);
        assert!(hilbert_index(u16::MAX as u32, 0) > hilbert_index(0, u16::MAX as u32));
    }

    #[test]
    fn hilbert_groups_are_compact_where_raster_groups_span_rows() {
        // 8 rows x 32 columns of sinks, groups of 8: a raster group is a
        // whole-width row segment, a Hilbert group stays near-square.
        let points: Vec<[i64; 2]> = (0..8)
            .flat_map(|y| (0..32).map(move |x| [x * 10_000, y * 3_360]))
            .collect();
        let half_perimeter = |order: &[usize]| {
            order
                .chunks(8)
                .map(|g| {
                    let xs = g.iter().map(|&i| points[i][0]);
                    let ys = g.iter().map(|&i| points[i][1]);
                    (xs.clone().max().unwrap() - xs.min().unwrap())
                        + (ys.clone().max().unwrap() - ys.min().unwrap())
                })
                .max()
                .unwrap()
        };
        let mut raster: Vec<usize> = (0..points.len()).collect();
        raster.sort_by_key(|&i| (points[i][1], points[i][0]));
        let keys = hilbert_keys(&points);
        let mut hilbert: Vec<usize> = (0..points.len()).collect();
        hilbert.sort_by_key(|&i| (keys[i], points[i][1], points[i][0]));
        assert_eq!(half_perimeter(&raster), 70_000);
        assert!(
            half_perimeter(&hilbert) <= 40_000,
            "{}",
            half_perimeter(&hilbert)
        );
        // Degenerate inputs stay defined: one point and coincident points.
        assert_eq!(hilbert_keys(&[[5, 5]]), vec![0]);
        assert_eq!(hilbert_keys(&[[7, 7], [7, 7]]), vec![0, 0]);
        let config: ClockConfig = serde_json::from_value(serde_json::json!({
            "port": "clk", "cell": "BUF", "input_pin": "A", "output_pin": "Y",
            "sink_pin": "CK", "max_fanout": 8, "max_buffers": 8, "max_work": 64
        }))
        .unwrap();
        assert_eq!(config.clustering, ClockClustering::Raster);
        assert!(
            serde_json::to_value(&config)
                .unwrap()
                .get("clustering")
                .is_none()
        );
    }
}
