// SPDX-License-Identifier: Apache-2.0
//! In-core PDN planned from the floorplan, before any movable cell is placed.
//! Rails are unions of row edges, clipped at macro halos. Only their normal
//! LEF pin overlap is checked after placement. Stacks are arrayed instances
//! of the original fixed LEF vias; every intermediate layer gets real metal.

use crate::pdk::PhysicalBundle;
use crate::{Error, Result};
use rustroad_core::pdn::StrapPattern;
use rustroad_core::power::RailPolarity::{self, Ground, Power};
use rustroad_core::supply::{
    SupplyGrid, SupplyLimits, SupplyPort, SupplyVia, SupplyWire, wire_bounds,
};
use rustroad_core::{Design, Orientation, Rect, Row};
use rustroad_formats::lef::{LefGeometry, LefLayer};
use std::collections::{BTreeMap, BTreeSet};

fn invalid(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}
fn integer(n: i128) -> Result<i64> {
    i64::try_from(n).map_err(|_| invalid("PDN coordinate overflow"))
}
fn add(a: i64, b: i64) -> Result<i64> {
    integer(i128::from(a) + i128::from(b))
}
fn ceil(n: i128, grid: i64) -> Result<i64> {
    let g = i128::from(grid);
    integer((n + g - 1).div_euclid(g) * g)
}
fn within(a: Rect, b: Rect) -> bool {
    a.lx <= b.lx && a.ly <= b.ly && a.ux >= b.ux && a.uy >= b.uy
}
fn layer<'a>(bundle: &'a PhysicalBundle, name: &str) -> Result<&'a LefLayer> {
    bundle
        .technology
        .layers
        .iter()
        .find(|l| l.name == name && l.kind.as_deref() == Some("ROUTING"))
        .ok_or_else(|| invalid(format!("missing PDN layer {name}")))
}

/// Horizontal two-cut arrays. The envelope is the union bounding box of
/// *both* neighbouring via definitions on a landing, relative to the axis.
#[derive(Default, Clone, Copy)]
struct Extent {
    x: i64,
    y: i64,
}
struct Stack {
    cuts: Vec<(String, i64)>,
    pads: Vec<(String, i64, i64)>,
    bottom: Extent,
    top: Extent,
}
impl Stack {
    fn new(
        bundle: &PhysicalBundle,
        grid: i64,
        from: &str,
        to: &str,
        names: &[String],
        pitches: &[i64],
    ) -> Result<Self> {
        if names.is_empty() || names.len() > 8 || names.len() != pitches.len() {
            return Err(invalid("invalid supply stack length"));
        }
        let mut current = from.to_owned();
        let mut envelopes = BTreeMap::<String, Extent>::new();
        let mut cuts = Vec::new();
        for (name, &pitch) in names.iter().zip(pitches) {
            let via = bundle
                .technology
                .vias
                .iter()
                .find(|v| &v.name == name)
                .ok_or_else(|| invalid(format!("missing supply via {name}")))?;
            let metals = crate::macro_supply::metals(&bundle.technology, via)?;
            if !metals.contains_key(&current) || pitch < 0 || pitch % (2 * grid) != 0 {
                return Err(invalid("non-contiguous or off-grid supply stack"));
            }
            current = metals.keys().find(|l| **l != current).unwrap().clone();
            let dx = pitch / 2;
            for g in &via.geometries {
                let LefGeometry::Rect { layer: l, rect: r } = g else {
                    return Err(invalid("non-rectangular supply via"));
                };
                if r.iter().any(|x| x % grid != 0) || r[0] >= r[2] || r[1] >= r[3] {
                    return Err(invalid("invalid or off-grid supply via shape"));
                }
                if !metals.contains_key(l) {
                    let cut = bundle
                        .technology
                        .layers
                        .iter()
                        .find(|v| &v.name == l && v.kind.as_deref() == Some("CUT"))
                        .ok_or_else(|| invalid("unknown supply cut"))?;
                    if pitch != 0
                        && i128::from(pitch)
                            < i128::from(r[2]) - i128::from(r[0])
                                + i128::from(cut.spacing.unwrap_or(0))
                    {
                        return Err(invalid(format!("{name} cut array violates LEF spacing")));
                    }
                    continue;
                }
                let e = envelopes.entry(l.clone()).or_default();
                let radius = |a: i64, b: i64| i128::from(a).abs().max(i128::from(b).abs());
                e.x = e.x.max(integer(radius(r[0], r[2]) + i128::from(dx))?);
                e.y = e.y.max(integer(radius(r[1], r[3]))?);
            }
            cuts.push((name.clone(), dx));
        }
        if current != to || from == to || envelopes.len() != names.len() + 1 {
            return Err(invalid("supply via stack does not reach strap layer"));
        }
        let bottom = envelopes.remove(from).unwrap();
        let top = envelopes.remove(to).unwrap();
        let mut pads = Vec::new();
        for (name, e) in envelopes {
            let rule = layer(bundle, &name)?;
            let width = ceil(
                i128::from(rule.width.unwrap_or(0)).max(2 * i128::from(e.y)),
                2 * grid,
            )?;
            let area = i128::from(rule.min_area.unwrap_or(0));
            let length = ceil((area + i128::from(width) - 1) / i128::from(width), 2 * grid)?;
            // A positive centre line is required by the IR and DEF writers.
            let half_run = (length / 2).max(e.x).saturating_sub(width / 2).max(grid);
            pads.push((name, width, half_run));
        }
        Ok(Self {
            cuts,
            pads,
            bottom,
            top,
        })
    }
}

struct Builder {
    out: SupplyGrid,
    die: Rect,
    grid: i64,
    limits: SupplyLimits,
}
impl Builder {
    fn charge(&mut self, n: usize) -> Result<()> {
        self.out.work_units = self
            .out
            .work_units
            .checked_add(n)
            .filter(|&x| x <= self.limits.max_work)
            .ok_or_else(|| Error::Budget("supply geometry work".into()))?;
        Ok(())
    }
    fn wire(
        &mut self,
        polarity: RailPolarity,
        layer: &str,
        width: i64,
        start: [i64; 2],
        end: [i64; 2],
    ) -> Result<Rect> {
        self.charge(1)?;
        if self.out.wires.len() >= self.limits.max_wires {
            return Err(Error::Budget("supply wire count".into()));
        }
        let w = SupplyWire {
            polarity,
            layer: layer.into(),
            width,
            start,
            end,
        };
        let r = wire_bounds(&w).map_err(|e| invalid(e.to_string()))?;
        if start == end
            || !within(self.die, r)
            || [r.lx, r.ly, r.ux, r.uy].iter().any(|x| x % self.grid != 0)
        {
            return Err(invalid(format!(
                "invalid, off-grid or out-of-die supply wire {w:?}"
            )));
        }
        self.out.wires.push(w);
        Ok(r)
    }
    fn stack(&mut self, stack: &Stack, p: RailPolarity, [x, y]: [i64; 2]) -> Result<()> {
        for (name, dx) in &stack.cuts {
            for offset in [-dx, *dx] {
                self.charge(1)?;
                if self.out.vias.len() >= self.limits.max_vias {
                    return Err(Error::Budget("supply via count".into()));
                }
                self.out.vias.push(SupplyVia {
                    polarity: p,
                    name: name.clone(),
                    at: [add(x, offset)?, y],
                });
                if *dx == 0 {
                    break;
                }
            }
        }
        for (name, width, half_run) in &stack.pads {
            self.wire(
                p,
                name,
                *width,
                [add(x, -half_run)?, y],
                [add(x, *half_run)?, y],
            )?;
        }
        Ok(())
    }
    fn port(&mut self, p: RailPolarity, layer: &str, x: i64, y: i64, half: i64) -> Result<()> {
        if self.out.ports.len() >= 65536 {
            return Err(Error::Budget("supply ports".into()));
        }
        let rect = Rect {
            lx: add(x, -half)?,
            ux: add(x, half)?,
            ly: add(y, -half)?,
            uy: add(y, half)?,
        };
        if !within(self.die, rect) {
            return Err(invalid("supply port outside die"));
        }
        self.out.ports.push(SupplyPort {
            polarity: p,
            layer: layer.into(),
            rect,
        });
        Ok(())
    }
}

type Rail = (RailPolarity, i64, i64, i64);
fn rails(design: &Design, rows: &[Row], limits: &SupplyLimits) -> Result<Vec<Rail>> {
    if rows.len() > limits.max_rails / 2 {
        return Err(Error::Budget("supply row count".into()));
    }
    let mut edges = Vec::with_capacity(rows.len() * 2);
    for row in rows {
        let [bottom, top] = match row.orientation {
            Orientation::N => [Ground, Power],
            Orientation::FS => [Power, Ground],
        };
        edges.push((bottom, row.y, row.x_start, row.x_end));
        edges.push((top, add(row.y, design.site.height)?, row.x_start, row.x_end));
    }
    edges.sort_unstable();
    let mut result: Vec<Rail> = Vec::new();
    for (p, y, a, z) in edges {
        if let Some(last) = result.last_mut()
            && (last.0, last.1) == (p, y)
            && last.3 >= a
        {
            last.3 = last.3.max(z);
        } else {
            result.push((p, y, a, z));
        }
    }
    Ok(result)
}

/// Free bands along one axis of the fixed-macro envelopes. A complete
/// pair in each flanking band also forms the sides of each macro ring.
fn bands(low: i64, high: i64, mut blocks: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    blocks.sort_unstable();
    let mut out = Vec::new();
    let mut start = low;
    for (a, z) in blocks {
        if start < a.min(high) {
            out.push((start, a.min(high)));
        }
        start = start.max(z);
    }
    if start < high {
        out.push((start, high));
    }
    out
}
fn lines(
    b: &mut Builder,
    ranges: Vec<(i64, i64)>,
    policy: Option<StrapPattern>,
    width: i64,
    gap: i64,
) -> Result<Vec<(RailPolarity, i64)>> {
    let mut lines = Vec::new();
    for (lo, hi) in ranges {
        b.charge(1)?;
        if i128::from(hi) - i128::from(lo) < 2 * i128::from(width) + i128::from(gap) {
            continue;
        }
        let pattern = policy.unwrap_or(StrapPattern {
            pitch: i64::MAX / b.grid * b.grid,
            offset: 0,
        });
        let pairs = pattern.pairs(
            lo,
            hi,
            width,
            gap,
            b.grid,
            (b.limits.max_wires - lines.len()) / 2,
        )?;
        for [x0, x1] in pairs {
            lines.extend([(Power, x0), (Ground, x1)]);
        }
    }
    if lines.is_empty() {
        return Err(invalid("no legal power/ground pair fits in the core"));
    }
    Ok(lines)
}

pub(crate) fn build(design: &Design, bundle: &PhysicalBundle, rows: &[Row]) -> Result<SupplyGrid> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| invalid("missing supply configuration"))?;
    let mesh = cfg.supply_mesh.as_ref();
    let grid = bundle
        .technology
        .manufacturing_grid
        .filter(|&n| n > 0 && n <= i64::MAX / 2)
        .ok_or_else(|| invalid("invalid supply manufacturing grid"))?;
    let core = design.core_area;
    let mut b = Builder {
        out: SupplyGrid {
            wires: Vec::new(),
            vias: Vec::new(),
            ports: Vec::new(),
            work_units: 0,
            scope: "in_core_row_rails_and_straps".into(),
            drc_status: "unchecked".into(),
        },
        die: design.die_area,
        grid,
        limits: SupplyLimits::default(),
    };
    let rail = layer(bundle, &cfg.rail_layer)?;
    let strap = layer(bundle, &cfg.strap_layer)?;
    let names = if cfg.rail_via_stack.is_empty() {
        std::slice::from_ref(&cfg.via)
    } else {
        &cfg.rail_via_stack
    };
    let pitches = mesh.map_or_else(|| vec![0; names.len()], |m| m.cut_pitches.clone());
    let stack = Stack::new(
        bundle,
        grid,
        &cfg.rail_layer,
        &cfg.strap_layer,
        names,
        &pitches,
    )?;
    // A two-layer input may omit rail width. The minimum route width
    // alone need not enclose the lower pad of the selected fixed via.
    let rail_width = match mesh {
        Some(m) => m.rail_width,
        None => ceil(
            i128::from(rail.width.unwrap_or(0)).max(2 * i128::from(stack.bottom.y)),
            2 * grid,
        )?,
    };
    let width = cfg
        .strap_width
        .or(strap.width)
        .ok_or_else(|| invalid("supply strap width absent"))?;
    let spacing = cfg.strap_spacing.or(strap.spacing).unwrap_or(grid);
    if width <= 0
        || width < strap.width.unwrap_or(0)
        || width / 2 < stack.top.x
        || rail_width < rail.width.unwrap_or(0)
        || rail_width / 2 < stack.bottom.y
        || spacing < strap.spacing.unwrap_or(0)
    {
        return Err(invalid(
            "PDN dimensions violate LEF width, spacing or via enclosure",
        ));
    }
    let blocks = rustroad_core::fixed::envelopes(design)?;
    let mut channels = bands(
        core.lx,
        core.ux,
        blocks.iter().map(|r| (r.lx, r.ux)).collect(),
    );
    // A narrow peripheral row between a macro halo and the core edge can
    // still be powered. Use only the free die margin for the missing part
    // of the pair, and extend those row ends to enclose the landing below.
    let west = add(design.die_area.lx, cfg.supply_left_inset.unwrap_or(0))?;
    let mut left = core.lx.max(west);
    let mut right = core.ux;
    for (lo, hi) in &mut channels {
        let pair = 2 * i128::from(width) + i128::from(spacing);
        if *lo == core.lx {
            left = left.min(integer(i128::from(*hi) - pair)?).max(west);
            *lo = left;
        } else if *hi == core.ux {
            right = right
                .max(integer(i128::from(*lo) + pair)?)
                .min(design.die_area.ux);
            *hi = right;
        }
    }
    let xs = lines(&mut b, channels, mesh.map(|m| m.vertical), width, spacing)?;
    let half = width / 2;
    let mut sources = BTreeSet::new();
    for &(p, x) in &xs {
        b.wire(p, &cfg.strap_layer, width, [x, core.ly], [x, core.uy])?;
        if mesh.is_none() && sources.insert(p) {
            b.port(p, &cfg.strap_layer, x, core.ly, half)?;
        }
    }
    let mut fed = BTreeSet::new();
    for (p, y, a, z) in rails(design, rows, &b.limits)? {
        let a = if a == core.lx { a.min(left) } else { a };
        let z = if z == core.ux { z.max(right) } else { z };
        if i128::from(z) - i128::from(a) <= i128::from(rail_width) {
            return Err(invalid("supply row too short for rail endcaps"));
        }
        let h = rail_width / 2;
        let r = b.wire(
            p,
            &cfg.rail_layer,
            rail_width,
            [add(a, h)?, y],
            [add(z, -h)?, y],
        )?;
        let mut landed = false;
        for &(q, x) in &xs {
            b.charge(1)?;
            if p == q && add(x, -stack.bottom.x)? >= r.lx && add(x, stack.bottom.x)? <= r.ux {
                b.stack(&stack, p, [x, y])?;
                landed = true;
                fed.insert((p, x));
            }
        }
        if !landed {
            return Err(invalid(format!(
                "no {p:?} strap over rail at y={y} [{a},{z}]"
            )));
        }
    }
    if let Some(mesh) = mesh {
        let top = layer(bundle, &mesh.top_layer)?;
        let cross = Stack::new(
            bundle,
            grid,
            &cfg.strap_layer,
            &mesh.top_layer,
            std::slice::from_ref(&mesh.top_via),
            &[mesh.top_cut_pitch],
        )?;
        if width < top.width.unwrap_or(0)
            || half < cross.top.y
            || spacing < top.spacing.unwrap_or(0)
            || cross.bottom.x > add(half, spacing.saturating_sub(strap.spacing.unwrap_or(0)))?
        {
            return Err(invalid(
                "inadequate PDN strap crossing enclosure or spacing",
            ));
        }
        let channels = bands(
            core.ly,
            core.uy,
            blocks.iter().map(|r| (r.ly, r.uy)).collect(),
        );
        let ys = lines(&mut b, channels, Some(mesh.horizontal), width, spacing)?;
        for (p, y) in ys {
            b.wire(p, &mesh.top_layer, width, [core.lx, y], [core.ux, y])?;
            for &(q, x) in &xs {
                b.charge(1)?;
                if q != p {
                    continue;
                }
                // Extend the lower conductor locally to enclose both cuts
                // without widening the entire routing obstruction.
                if cross.bottom.x > half {
                    let dx = cross.bottom.x - half;
                    b.wire(
                        p,
                        &cfg.strap_layer,
                        width,
                        [add(x, -dx)?, y],
                        [add(x, dx)?, y],
                    )?;
                }
                b.stack(&cross, p, [x, y])?;
                b.port(p, &mesh.top_layer, x, y, half)?;
            }
        }
    } else if fed.len() != xs.len() {
        return Err(invalid("unconnected channel strap"));
    }
    crate::macro_supply::collect(design, bundle, &mut b.out)?;
    if b.out.wires.len() > b.limits.max_wires
        || b.out.vias.len() > b.limits.max_vias
        || b.out.work_units > b.limits.max_work
    {
        return Err(Error::Budget("macro power grid".into()));
    }
    Ok(b.out)
}

/// Project the fixed metal onto the rows that actually carry non-PG cell
/// geometry on that layer. Upper metals and stacks inside the legal shared
/// rail band do not consume placement sites. Include both row orientations.
pub(super) fn placement_keepouts<'a>(
    design: &Design,
    bundle: &'a PhysicalBundle,
    supply: &SupplyGrid,
) -> Result<Vec<Rect>> {
    use rustroad_core::connectivity::Geometry;
    if !bundle
        .config
        .as_ref()
        .is_some_and(|c| c.supply_mesh.is_some())
    {
        return Ok(Vec::new());
    }
    let h = design.site.height;
    let mut clearance = BTreeMap::<&str, i64>::new();
    let mut used = BTreeSet::new();
    for (cell, &id) in design
        .cells
        .iter()
        .zip(&bundle.connectivity.instance_masters)
    {
        if cell.fixed.is_some() || !used.insert(id) {
            continue;
        }
        let m = &bundle.connectivity.masters[id as usize];
        let signal = m
            .pins
            .iter()
            .filter(|pin| !pin.use_.is_supply())
            .flat_map(|pin| pin.ports.iter().flatten());
        for shape in signal.chain(&m.obstructions) {
            let mut include = |layer: &'a str, y: i64| {
                let edge = y.min(h.saturating_sub(y)).max(0);
                clearance
                    .entry(layer)
                    .and_modify(|v| *v = (*v).min(edge))
                    .or_insert(edge);
            };
            match shape {
                Geometry::Rect { layer, rect } => {
                    include(layer, rect[1]);
                    include(layer, rect[3]);
                }
                Geometry::Polygon { layer, points } => {
                    for p in points {
                        include(layer, p[1]);
                    }
                }
            }
        }
    }
    let mut out = BTreeSet::new();
    let rows: BTreeSet<_> = design.rows.iter().map(|r| r.y).collect();
    let mut work = 0usize;
    for wire in &supply.wires {
        let Some(&edge) = clearance.get(wire.layer.as_str()) else {
            continue;
        };
        let r = wire_bounds(wire).map_err(|e| invalid(e.to_string()))?;
        for &y in rows.range(r.ly.saturating_sub(h)..r.uy) {
            work += 1;
            if work > SupplyLimits::default().max_work || out.len() > 65_536 {
                return Err(Error::Budget("supply placement intersections".into()));
            }
            let top = add(y, h)?;
            if add(y, edge)? < r.uy && add(top, -edge)? > r.ly {
                out.insert((y, top, r.lx, r.ux));
            }
        }
    }
    Ok(out
        .into_iter()
        .map(|(ly, uy, lx, ux)| Rect { lx, ly, ux, uy })
        .collect())
}
