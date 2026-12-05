// SPDX-License-Identifier: Apache-2.0
//! Integer-DBU spatial queries and centerline splitting.

use super::{Bounds, Point};
use crate::{Result, charge, check_limit, invalid};
use std::collections::BTreeMap;

pub(super) fn valid_box(b: Bounds) -> bool {
    b[0] < b[2] && b[1] < b[3]
}

pub(super) fn point_bounds([x, y]: Point) -> Bounds {
    [x, y, x, y]
}

pub(super) fn midpoint(a: i64, b: i64) -> i64 {
    (i128::from(a) + i128::from(b)).div_euclid(2) as i64
}

pub(super) fn center(b: Bounds) -> Point {
    [midpoint(b[0], b[2]), midpoint(b[1], b[3])]
}

pub(super) fn intersection(a: Bounds, b: Bounds) -> Option<Bounds> {
    let c = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (c[0] <= c[2] && c[1] <= c[3]).then_some(c)
}

pub(super) fn union(a: Bounds, b: Bounds) -> Bounds {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

pub(super) fn clamp([x, y]: Point, b: Bounds) -> Point {
    [x.clamp(b[0], b[2]), y.clamp(b[1], b[3])]
}

pub(super) fn distance(a: Point, b: Point) -> u128 {
    u128::from(a[0].abs_diff(b[0])) + u128::from(a[1].abs_diff(b[1]))
}

pub(super) fn line_bounds(lo: Point, hi: Point, width: i64) -> Result<Bounds> {
    let below = width / 2;
    let above = width - below;
    let overflow = || invalid("wire extent is outside the i64 DBU range");
    Ok([
        lo[0].min(hi[0]).checked_sub(below).ok_or_else(overflow)?,
        lo[1].min(hi[1]).checked_sub(below).ok_or_else(overflow)?,
        lo[0].max(hi[0]).checked_add(above).ok_or_else(overflow)?,
        lo[1].max(hi[1]).checked_add(above).ok_or_else(overflow)?,
    ])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Site {
    pub layer: usize,
    pub xy: Point,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Track {
    pub layer: usize,
    pub axis: usize,
    pub fixed: i64,
}

impl Track {
    fn site(self, along: i64) -> Site {
        let mut xy = [self.fixed; 2];
        xy[self.axis] = along;
        Site {
            layer: self.layer,
            xy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Run {
    pub track: Track,
    lo: i64,
    hi: i64,
    pub width: i64,
    pub bounds: Bounds,
}

impl Run {
    pub fn wire(layer: usize, a: Point, b: Point, width: i64) -> Result<Self> {
        let axis = usize::from(a[0] == b[0]);
        if a == b || a[1 - axis] != b[1 - axis] || width <= 0 {
            return Err(invalid(format!(
                "non-Manhattan, zero-length or zero-width wire {a:?} to {b:?}"
            )));
        }
        let track = Track {
            layer,
            axis,
            fixed: a[1 - axis],
        };
        Ok(Self {
            track,
            lo: a[axis].min(b[axis]),
            hi: a[axis].max(b[axis]),
            width,
            bounds: line_bounds(a, b, width)?,
        })
    }

    pub fn rectangle(layer: usize, bounds: Bounds) -> Result<Self> {
        if !valid_box(bounds) {
            return Err(invalid(format!("invalid metal rectangle {bounds:?}")));
        }
        let dx = bounds[2].abs_diff(bounds[0]);
        let dy = bounds[3].abs_diff(bounds[1]);
        let axis = usize::from(dx < dy);
        let width = i64::try_from(dx.min(dy)).map_err(|_| invalid("metal width overflow"))?;
        Ok(Self {
            track: Track {
                layer,
                axis,
                fixed: center(bounds)[1 - axis],
            },
            lo: bounds[axis],
            hi: bounds[axis + 2],
            width,
            bounds,
        })
    }

    pub fn project(self, xy: Point) -> Site {
        self.track.site(xy[self.track.axis].clamp(self.lo, self.hi))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Edge {
    pub sites: [Site; 2],
    pub width: i64,
    pub centerline: bool,
}

impl Edge {
    fn new(a: Site, b: Site, width: i64, centerline: bool) -> Self {
        Self {
            sites: [a.min(b), a.max(b)],
            width,
            centerline,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Event {
    at: i64,
    width: i64,
    start: bool,
}

pub(super) struct Splits {
    tracks: BTreeMap<Track, Vec<Event>>,
    bridges: Vec<Edge>,
    work: usize,
    limit: usize,
    max_branches: usize,
}

impl Splits {
    pub fn new(limit: usize, max_branches: usize) -> Self {
        Self {
            tracks: BTreeMap::new(),
            bridges: Vec::new(),
            work: 0,
            limit,
            max_branches,
        }
    }

    pub fn add_run(&mut self, run: Run) -> Result<()> {
        self.add_span(run.track, run.lo, run.hi, run.width)
    }

    fn add_span(&mut self, track: Track, lo: i64, hi: i64, width: i64) -> Result<()> {
        charge(&mut self.work, 2, self.limit, "PDN split events")?;
        self.tracks.entry(track).or_default().extend([
            Event {
                at: lo,
                width,
                start: true,
            },
            Event {
                at: hi,
                width,
                start: false,
            },
        ]);
        Ok(())
    }

    pub fn mark(&mut self, run: Run, site: Site) -> Result<()> {
        charge(&mut self.work, 1, self.limit, "PDN split events")?;
        self.tracks.entry(run.track).or_default().push(Event {
            at: site.xy[run.track.axis],
            width: 0,
            start: false,
        });
        Ok(())
    }

    pub fn anchor(&mut self, run: Run, xy: Point) -> Result<Site> {
        let on_run = run.project(xy);
        self.mark(run, on_run)?;
        let anchor = Site {
            layer: run.track.layer,
            xy,
        };
        if on_run != anchor {
            check_limit(
                self.bridges.len() + 1,
                self.max_branches,
                "metal access branches",
            )?;
            self.bridges
                .push(Edge::new(on_run, anchor, run.width, false));
        }
        Ok(anchor)
    }

    pub fn join(&mut self, a: Run, b: Run) -> Result<()> {
        let contact = intersection(a.bounds, b.bounds).expect("spatial intersection");
        if contact[0] == contact[2] && contact[1] == contact[3] {
            // A corner touch has zero conductor cross section.
            return Ok(());
        }
        if a.track == b.track {
            // The interval sweep unifies overlapping centerlines. Endcaps can
            // also connect wires with disjoint centerline intervals.
            let lo = a.hi.min(b.hi);
            let hi = a.lo.max(b.lo);
            if lo < hi {
                self.add_span(a.track, lo, hi, a.width.min(b.width))?;
            }
        } else {
            let point = if a.track.axis == b.track.axis {
                center(contact)
            } else {
                let mut cross = [0; 2];
                cross[1 - a.track.axis] = a.track.fixed;
                cross[1 - b.track.axis] = b.track.fixed;
                clamp(cross, contact)
            };
            self.anchor(a, point)?;
            self.anchor(b, point)?;
        }
        Ok(())
    }

    pub fn into_edges(self) -> Result<Vec<Edge>> {
        let mut edges = self.bridges;
        for (track, mut events) in self.tracks {
            events.sort_unstable();
            let mut active = BTreeMap::new();
            let mut previous = events[0].at;
            for group in events.chunk_by(|a, b| a.at == b.at) {
                let at = group[0].at;
                if at > previous
                    && let Some((&width, _)) = active.last_key_value()
                {
                    check_limit(edges.len() + 1, self.max_branches, "metal branches")?;
                    edges.push(Edge::new(track.site(previous), track.site(at), width, true));
                }
                for event in group.iter().filter(|event| event.width > 0) {
                    let count = active.entry(event.width).or_insert(0_u32);
                    if event.start {
                        *count += 1;
                    } else {
                        *count -= 1;
                        if *count == 0 {
                            active.remove(&event.width);
                        }
                    }
                }
                previous = at;
            }
        }
        edges.sort_unstable_by_key(|edge| {
            (edge.sites, std::cmp::Reverse(edge.width), !edge.centerline)
        });
        edges.dedup_by_key(|edge| edge.sites);
        Ok(edges)
    }
}

const LEAF_SIZE: usize = 8;

struct BvhNode {
    bounds: Bounds,
    contents: BvhContents,
}

enum BvhContents {
    Leaf(std::ops::Range<usize>),
    Inner(usize, usize),
}

pub(super) struct SpatialIndex<'a> {
    runs: &'a [Run],
    order: Vec<usize>,
    tree: Vec<BvhNode>,
    roots: Vec<Option<usize>>,
    work: usize,
    limit: usize,
}

impl<'a> SpatialIndex<'a> {
    pub fn new(runs: &'a [Run], layers: usize, limit: usize) -> Result<Self> {
        let mut index = Self {
            runs,
            order: (0..runs.len()).collect(),
            tree: Vec::new(),
            roots: vec![None; layers],
            work: 0,
            limit,
        };
        let mut start = 0;
        for group in runs.chunk_by(|a, b| a.track.layer == b.track.layer) {
            let end = start + group.len();
            index.roots[group[0].track.layer] = Some(index.build(start, end)?);
            start = end;
        }
        Ok(index)
    }

    fn build(&mut self, start: usize, end: usize) -> Result<usize> {
        charge(&mut self.work, end - start, self.limit, "PDN spatial index")?;
        let ids = &mut self.order[start..end];
        let bounds = ids
            .iter()
            .map(|&id| self.runs[id].bounds)
            .reduce(union)
            .expect("nonempty BVH node");
        let contents = if ids.len() <= LEAF_SIZE {
            BvhContents::Leaf(start..end)
        } else {
            // Split by the distribution of centers rather than the length of
            // the bounding box. Long, closely spaced rails still partition by row.
            let centers = ids
                .iter()
                .map(|&id| point_bounds(center(self.runs[id].bounds)))
                .reduce(union)
                .expect("nonempty BVH centers");
            let axis =
                usize::from(centers[2].abs_diff(centers[0]) < centers[3].abs_diff(centers[1]));
            let middle = ids.len() / 2;
            ids.select_nth_unstable_by_key(middle, |&id| {
                let b = self.runs[id].bounds;
                (midpoint(b[axis], b[axis + 2]), id)
            });
            BvhContents::Inner(
                self.build(start, start + middle)?,
                self.build(start + middle, end)?,
            )
        };
        let id = self.tree.len();
        self.tree.push(BvhNode { bounds, contents });
        Ok(id)
    }

    pub fn query(&mut self, layer: usize, bounds: Bounds, out: &mut Vec<usize>) -> Result<()> {
        out.clear();
        if let Some(root) = self.roots[layer] {
            self.visit(root, bounds, out)?;
        }
        Ok(())
    }

    fn visit(&mut self, id: usize, bounds: Bounds, out: &mut Vec<usize>) -> Result<()> {
        charge(&mut self.work, 1, self.limit, "PDN spatial queries")?;
        let node = &self.tree[id];
        if intersection(node.bounds, bounds).is_none() {
            return Ok(());
        }
        match &node.contents {
            BvhContents::Leaf(range) => {
                charge(
                    &mut self.work,
                    range.len(),
                    self.limit,
                    "PDN spatial queries",
                )?;
                out.extend(
                    self.order[range.clone()]
                        .iter()
                        .copied()
                        .filter(|&j| intersection(self.runs[j].bounds, bounds).is_some()),
                );
            }
            BvhContents::Inner(a, b) => {
                let (a, b) = (*a, *b);
                self.visit(a, bounds, out)?;
                self.visit(b, bounds, out)?;
            }
        }
        Ok(())
    }
}
