// SPDX-License-Identifier: Apache-2.0

use super::{
    BoxDbu, Point, Region, ResourceLimits, admit, bounds, charge, checked_box, intersection,
    invalid,
};
use crate::{Error, Result};
use num_rational::BigRational;
use num_traits::Zero;
use std::cmp::Ordering;
use std::collections::BTreeSet;

// Cross multiplication of two line evaluations needs up to 126 bits.
const POLYGON_COORD_LIMIT: i64 = 1 << 40;

#[derive(Clone, Debug)]
pub enum Shape {
    Rect(BoxDbu),
    Polygon(Polygon),
}

impl Shape {
    pub fn from_polygon(
        points: &[Point],
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Vec<Self>> {
        let frame = bounds(points).ok_or_else(|| invalid("empty polygon"))?;
        checked_box(frame)?;
        admit(points.len(), limits.max_vertices, "polygon vertices")?;

        let points = points.strip_suffix(&points[..1]).unwrap_or(points);
        if points.len() == 4 && is_rectangle(points, frame) {
            return Ok(vec![Self::Rect(frame)]);
        }
        let slabs = decompose(points, limits, work)?;
        if slabs.is_empty() {
            return Err(invalid("polygon has no positive area"));
        }
        if slabs.iter().all(|s| s.left.dx == 0 && s.right.dx == 0) {
            return Ok(slabs
                .into_iter()
                .map(|s| Self::Rect([s.left.x, s.y[0], s.right.x, s.y[1]]))
                .collect());
        }
        Ok(vec![Self::Polygon(Polygon { frame, slabs })])
    }

    pub fn bounding_box(&self) -> BoxDbu {
        match self {
            Self::Rect(b) => *b,
            Self::Polygon(p) => p.frame,
        }
    }

    /// Positive area intersection. Closed boundaries may touch.
    pub fn overlaps_box(
        &self,
        b: BoxDbu,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<bool> {
        if intersection(self.bounding_box(), b).is_none() {
            return Ok(false);
        }
        match self {
            Self::Rect(_) => Ok(true),
            Self::Polygon(p) => {
                let start = p.slabs.partition_point(|s| s.y[1] <= b[1]);
                for slab in &p.slabs[start..] {
                    if slab.y[0] >= b[3] {
                        break;
                    }
                    charge(work, 1, limits.max_work, "polygon intersection work")?;
                    if slab.overlaps_box(b) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

pub fn polygon_slabs(
    points: &[Point],
    limits: &ResourceLimits,
    work: &mut usize,
) -> Result<Vec<BoxDbu>> {
    Shape::from_polygon(points, limits, work)?
        .into_iter()
        .map(|s| match s {
            Shape::Rect(b) => Ok(b),
            Shape::Polygon(_) => Err(invalid(
                "non-Manhattan polygon cannot be represented as exact rectangles",
            )),
        })
        .collect()
}

fn is_rectangle(points: &[Point], b: BoxDbu) -> bool {
    let mut corners = 0u8;
    for (&a, &next) in points.iter().zip(points.iter().cycle().skip(1)) {
        if (a[0] != next[0]) == (a[1] != next[1])
            || (a[0] != b[0] && a[0] != b[2])
            || (a[1] != b[1] && a[1] != b[3])
        {
            return false;
        }
        let corner = usize::from(a[0] == b[2]) + 2 * usize::from(a[1] == b[3]);
        corners |= 1 << corner;
    }
    corners == 15
}

#[derive(Clone, Debug)]
pub struct Polygon {
    frame: BoxDbu,
    slabs: Vec<Slab>,
}

/// x(y) = x + dx * (y - y0) / dy; dy is strictly positive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Edge {
    x: i64,
    y0: i64,
    dx: i64,
    dy: i64,
}

impl Edge {
    fn vertical(x: i64) -> Self {
        Self {
            x,
            y0: 0,
            dx: 0,
            dy: 1,
        }
    }

    fn new([x, y0]: Point, [x1, y1]: Point) -> Self {
        if x == x1 {
            Self::vertical(x)
        } else {
            Self {
                x,
                y0,
                dx: x1 - x,
                dy: y1 - y0,
            }
        }
    }

    fn numerator_twice(self, twice_y: i64) -> i128 {
        2 * i128::from(self.x) * i128::from(self.dy)
            + i128::from(self.dx) * (i128::from(twice_y) - 2 * i128::from(self.y0))
    }

    fn compare(self, other: Self, twice_y: i64) -> Ordering {
        (self.numerator_twice(twice_y) * i128::from(other.dy))
            .cmp(&(other.numerator_twice(twice_y) * i128::from(self.dy)))
    }

    fn at(self, y: &BigRational) -> BigRational {
        let x = rational(self.x);
        if self.dx == 0 {
            x
        } else {
            x + (y - rational(self.y0)) * BigRational::new(self.dx.into(), self.dy.into())
        }
    }

    fn crossing(self, other: Self) -> Option<BigRational> {
        let a =
            i128::from(self.dx) * i128::from(other.dy) - i128::from(other.dx) * i128::from(self.dy);
        if a == 0 {
            return None;
        }
        let bias =
            |e: Self| i128::from(e.x) * i128::from(e.dy) - i128::from(e.dx) * i128::from(e.y0);
        let b = bias(other) * i128::from(self.dy) - bias(self) * i128::from(other.dy);
        Some(BigRational::new(b.into(), a.into()))
    }
}

#[derive(Clone, Copy, Debug)]
struct Slab {
    y: [i64; 2],
    left: Edge,
    right: Edge,
}

impl Slab {
    fn rectangle([lx, ly, ux, uy]: BoxDbu) -> Self {
        Self {
            y: [ly, uy],
            left: Edge::vertical(lx),
            right: Edge::vertical(ux),
        }
    }

    fn overlaps_box(self, [lx, ly, ux, uy]: BoxDbu) -> bool {
        let lo = ly.max(self.y[0]);
        let hi = uy.min(self.y[1]);
        // Both strict x inequalities must hold somewhere in the y overlap.
        // They cannot fail together because the slab's left <= right and lx < ux.
        lo < hi
            && [lo, hi]
                .iter()
                .any(|&y| self.left.compare(Edge::vertical(ux), 2 * y).is_lt())
            && [lo, hi]
                .iter()
                .any(|&y| self.right.compare(Edge::vertical(lx), 2 * y).is_gt())
    }
}

fn decompose(points: &[Point], limits: &ResourceLimits, work: &mut usize) -> Result<Vec<Slab>> {
    if points.len() < 3
        || points
            .iter()
            .flatten()
            .any(|&v| !(-POLYGON_COORD_LIMIT..=POLYGON_COORD_LIMIT).contains(&v))
    {
        return Err(invalid("polygon has insufficient or out-of-range vertices"));
    }
    let mut edges = Vec::new();
    let mut events = Vec::new();
    for (&a, &b) in points.iter().zip(points.iter().cycle().skip(1)) {
        if a[1] == b[1] {
            continue;
        }
        let (a, b) = if a[1] < b[1] { (a, b) } else { (b, a) };
        let index = edges.len();
        edges.push(Edge::new(a, b));
        events.extend([(a[1], index, true), (b[1], index, false)]);
    }
    let mut slabs = Vec::new();
    sweep(&mut events, |y, active| {
        charge(work, active.len(), limits.max_work, "polygon decomposition")?;
        let mut ordered: Vec<_> = active.iter().map(|&i| edges[i]).collect();
        ordered.sort_unstable_by(|a, b| a.compare(*b, y[0] + y[1]).then_with(|| a.cmp(b)));
        if !ordered.len().is_multiple_of(2)
            || ordered.windows(2).any(|p| {
                p[0].compare(p[1], 2 * y[0]).is_gt() || p[0].compare(p[1], 2 * y[1]).is_gt()
            })
        {
            return Err(invalid("self-crossing polygon"));
        }
        for pair in ordered.as_chunks::<2>().0 {
            if pair[0].compare(pair[1], y[0] + y[1]).is_lt() {
                admit(slabs.len() + 1, limits.max_region_items, "polygon slabs")?;
                slabs.push(Slab {
                    y,
                    left: pair[0],
                    right: pair[1],
                });
            }
        }
        Ok(())
    })?;
    Ok(slabs)
}

fn sweep(
    events: &mut [(i64, usize, bool)],
    mut visit: impl FnMut([i64; 2], &BTreeSet<usize>) -> Result<()>,
) -> Result<()> {
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut groups = events.chunk_by(|a, b| a.0 == b.0).peekable();
    while let Some(group) = groups.next() {
        for &(_, index, start) in group {
            if start {
                active.insert(index);
            } else {
                active.remove(&index);
            }
        }
        if let Some(next) = groups.peek()
            && !active.is_empty()
        {
            visit([group[0].0, next[0].0], &active)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Band {
    y: [BigRational; 2],
    runs: Vec<[Edge; 2]>,
}

fn rational(v: i64) -> BigRational {
    BigRational::from_integer(v.into())
}

/// Union area of GDS polygons, indexed by horizontal bands. The Manhattan
/// path uses integer interval sweeps. Sloped edges produce rational heights
/// and areas at crossings and window clips, even on an integer vertex grid.
pub struct AreaIndex {
    geometry: AreaGeometry,
}

enum AreaGeometry {
    Manhattan(Region),
    Sloped(Vec<Band>),
}

impl AreaIndex {
    pub fn new<'a>(
        shapes: impl IntoIterator<Item = &'a Shape>,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Self> {
        let mut rects = Vec::new();
        let mut slabs = Vec::new();
        for shape in shapes {
            match shape {
                Shape::Rect(b) => {
                    admit(
                        rects.len() + 1,
                        limits.max_region_items,
                        "area input rectangles",
                    )?;
                    rects.push(*b);
                }
                Shape::Polygon(p) => {
                    admit(
                        slabs.len() + p.slabs.len(),
                        limits.max_sloped_items,
                        "area input polygon slabs",
                    )?;
                    slabs.extend(&p.slabs);
                }
            }
        }
        let region = Region::union_with_work(&rects, limits, work)?;
        if slabs.is_empty() {
            return Ok(Self {
                geometry: AreaGeometry::Manhattan(region),
            });
        }
        let rects = region.rectangles();
        admit(
            slabs.len() + rects.len(),
            limits.max_region_items,
            "area sweep slabs",
        )?;
        slabs.extend(rects.into_iter().map(Slab::rectangle));
        let geometry = AreaGeometry::Sloped(union_bands(&slabs, limits, work)?);
        Ok(Self { geometry })
    }

    pub fn area_in(
        &self,
        frame: BoxDbu,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<BigRational> {
        checked_box(frame)?;
        let bands = match &self.geometry {
            AreaGeometry::Manhattan(r) => {
                return Ok(BigRational::from_integer(
                    r.area_in(frame, limits, work)?.into(),
                ));
            }
            AreaGeometry::Sloped(bands) => bands,
        };

        let yl = rational(frame[1]);
        let yr = rational(frame[3]);
        let xl = rational(frame[0]);
        let xr = rational(frame[2]);
        let sides = [Edge::vertical(frame[0]), Edge::vertical(frame[2])];
        let first = bands.partition_point(|b| b.y[1] <= yl);
        let mut total = BigRational::zero();
        for band in bands[first..].iter().take_while(|b| b.y[0] < yr) {
            let lo = band.y[0].clone().max(yl.clone());
            let hi = band.y[1].clone().min(yr.clone());
            for [left, right] in &band.runs {
                charge(work, 1, limits.max_work, "polygon area queries")?;
                let mut cuts = vec![lo.clone(), hi.clone()];
                for edge in [left, right] {
                    for side in sides {
                        if let Some(y) = edge.crossing(side)
                            && lo < y
                            && y < hi
                        {
                            cuts.push(y);
                        }
                    }
                }
                cuts.sort_unstable();
                cuts.dedup();
                let width = |y: &BigRational| {
                    (right.at(y).min(xr.clone()) - left.at(y).max(xl.clone()))
                        .max(BigRational::zero())
                };
                for y in cuts.windows(2) {
                    total += (&y[1] - &y[0]) * (width(&y[0]) + width(&y[1])) / rational(2);
                    if total.numer().bits().max(total.denom().bits()) > limits.max_rational_bits {
                        return Err(Error::Budget(
                            "exact polygon area rational bit limit".into(),
                        ));
                    }
                }
            }
        }
        Ok(total)
    }
}

fn union_bands(slabs: &[Slab], limits: &ResourceLimits, work: &mut usize) -> Result<Vec<Band>> {
    let mut events = Vec::with_capacity(2 * slabs.len());
    for (i, s) in slabs.iter().enumerate() {
        events.extend([(s.y[0], i, true), (s.y[1], i, false)]);
    }
    let mut bands = Vec::new();
    let mut items = 0;
    sweep(&mut events, |y, active| {
        let mut edges: Vec<_> = active
            .iter()
            .flat_map(|&i| [slabs[i].left, slabs[i].right])
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let lo = rational(y[0]);
        let hi = rational(y[1]);
        let mut cuts = vec![lo, hi];
        // Edges ordered differently at the two ends of the band cross exactly once.
        // Vertical edges need only be compared to slopes.
        let slopes: Vec<_> = edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| edge.dx != 0)
            .collect();
        charge(
            work,
            slopes.len().saturating_mul(edges.len()),
            limits.max_work,
            "polygon edge crossings",
        )?;
        for (i, a) in slopes {
            for (j, b) in edges.iter().enumerate() {
                if (b.dx != 0 && j <= i)
                    || !matches!(
                        (a.compare(*b, 2 * y[0]), a.compare(*b, 2 * y[1])),
                        (Ordering::Less, Ordering::Greater) | (Ordering::Greater, Ordering::Less)
                    )
                {
                    continue;
                }
                admit(
                    cuts.len() + 1,
                    limits.max_sloped_items,
                    "polygon crossings in one band",
                )?;
                cuts.push(a.crossing(*b).expect("crossing non-parallel edges"));
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for part in cuts.windows(2) {
            charge(work, active.len(), limits.max_work, "polygon union bands")?;
            let mid = (&part[0] + &part[1]) / rational(2);
            let mut intervals: Vec<_> = active
                .iter()
                .map(|&i| {
                    let s = slabs[i];
                    (s.left.at(&mid), s.right.at(&mid), s.left, s.right)
                })
                .collect();
            intervals.sort_unstable();
            let mut runs = Vec::new();
            let mut right: Option<BigRational> = None;
            for (lx, rx, l, r) in intervals {
                if right.as_ref().is_none_or(|x| *x < lx) {
                    runs.push([l, r]);
                    right = Some(rx);
                } else if right.as_ref().is_some_and(|x| *x < rx) {
                    runs.last_mut().expect("open union run")[1] = r;
                    right = Some(rx);
                }
            }
            charge(
                &mut items,
                1 + runs.len(),
                limits.max_sloped_items,
                "polygon union output",
            )?;
            bands.push(Band {
                y: [part[0].clone(), part[1].clone()],
                runs,
            });
        }
        Ok(())
    })?;
    Ok(bands)
}
