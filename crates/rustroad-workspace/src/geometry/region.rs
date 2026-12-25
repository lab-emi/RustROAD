// SPDX-License-Identifier: Apache-2.0

use super::{
    BoxDbu, Point, ResourceLimits, admit, area, bounds_union, charge, checked_box, intersection,
};
use crate::Result;
use std::collections::BTreeMap;

type Interval = [i64; 2];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Strip {
    y: Interval,
    x: Vec<Interval>,
}

/// Sorted horizontal strips with disjoint, coalesced x intervals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Region {
    strips: Vec<Strip>,
}

#[derive(Clone, Copy)]
struct Event {
    y: i64,
    span: Interval,
    delta: i32,
}

#[derive(Clone, Copy, Default)]
struct Coverage {
    count: i32,
    length: i64,
    any: bool,
    full: bool,
}

fn update(
    tree: &mut [Coverage],
    node: usize,
    span: [usize; 2],
    query: [usize; 2],
    delta: i32,
    xs: &[i64],
) {
    if query[0] <= span[0] && span[1] <= query[1] {
        tree[node].count += delta;
    } else {
        let mid = span[0].midpoint(span[1]);
        if query[0] < mid {
            update(tree, node * 2, [span[0], mid], query, delta, xs);
        }
        if query[1] > mid {
            update(tree, node * 2 + 1, [mid, span[1]], query, delta, xs);
        }
    }
    let branch = span[1] - span[0] > 1;
    tree[node].length = if tree[node].count > 0 {
        xs[span[1]] - xs[span[0]]
    } else if branch {
        tree[node * 2].length + tree[node * 2 + 1].length
    } else {
        0
    };
    tree[node].any =
        tree[node].count > 0 || (branch && (tree[node * 2].any || tree[node * 2 + 1].any));
    tree[node].full =
        tree[node].count > 0 || (branch && tree[node * 2].full && tree[node * 2 + 1].full);
}

fn push_interval(out: &mut Vec<Interval>, i: Interval) {
    if let Some(last) = out.last_mut()
        && last[1] == i[0]
    {
        last[1] = i[1];
    } else {
        out.push(i);
    }
}

fn collect(tree: &[Coverage], node: usize, span: [usize; 2], xs: &[i64], out: &mut Vec<Interval>) {
    if !tree[node].any {
        return;
    }
    if tree[node].full {
        push_interval(out, [xs[span[0]], xs[span[1]]]);
        return;
    }
    let mid = span[0].midpoint(span[1]);
    collect(tree, node * 2, [span[0], mid], xs, out);
    collect(tree, node * 2 + 1, [mid, span[1]], xs, out);
}

impl Region {
    pub fn from_rects(rects: &[BoxDbu], limits: &ResourceLimits) -> Result<Self> {
        Self::union_with_work(rects, limits, &mut 0)
    }

    pub(super) fn union_with_work(
        rects: &[BoxDbu],
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Self> {
        Ok(Self::sweep(rects, limits, work, true)?.0)
    }

    /// The area of a single query needs only the length at the root of
    /// the coverage tree, not the potentially quadratic strip decomposition.
    pub(crate) fn union_area(
        rects: &[BoxDbu],
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<i128> {
        Ok(Self::sweep(rects, limits, work, false)?.1)
    }

    fn sweep(
        rects: &[BoxDbu],
        limits: &ResourceLimits,
        work: &mut usize,
        materialize: bool,
    ) -> Result<(Self, i128)> {
        admit(
            rects.len(),
            limits.max_region_items,
            "region input rectangles",
        )?;
        if rects.is_empty() {
            return Ok((Self::default(), 0));
        }
        let mut xs = Vec::with_capacity(rects.len() * 2);
        let mut events = Vec::with_capacity(rects.len() * 2);
        for &rect in rects {
            let [lx, ly, ux, uy] = checked_box(rect)?;
            xs.extend([lx, ux]);
            events.push(Event {
                y: ly,
                span: [lx, ux],
                delta: 1,
            });
            events.push(Event {
                y: uy,
                span: [lx, ux],
                delta: -1,
            });
        }
        xs.sort_unstable();
        xs.dedup();
        events.sort_unstable_by_key(|e| e.y);
        let count = xs.len() - 1;
        let mut tree = vec![Coverage::default(); 4 * count];
        let mut result = Self::default();
        let mut total = 0i128;
        let mut items = 0;
        let mut events = events.chunk_by(|a, b| a.y == b.y).peekable();
        while let Some(group) = events.next() {
            charge(work, group.len(), limits.max_work, "rectangle sweep")?;
            for e in group {
                let query = e
                    .span
                    .map(|x| xs.binary_search(&x).expect("compressed coordinate"));
                update(&mut tree, 1, [0, count], query, e.delta, &xs);
            }
            if let Some(next) = events.peek() {
                total += i128::from(tree[1].length) * i128::from(next[0].y - group[0].y);
                if !materialize {
                    continue;
                }
                let mut x = Vec::new();
                collect(&tree, 1, [0, count], &xs, &mut x);
                charge(work, x.len(), limits.max_work, "rectangle sweep")?;
                result.push([group[0].y, next[0].y], x, &mut items, limits)?;
            }
        }
        Ok((result, total))
    }

    fn push(
        &mut self,
        y: Interval,
        x: Vec<Interval>,
        items: &mut usize,
        limits: &ResourceLimits,
    ) -> Result<()> {
        if x.is_empty() {
            return Ok(());
        }
        if let Some(last) = self.strips.last_mut()
            && last.y[1] == y[0]
            && last.x == x
        {
            last.y[1] = y[1];
            return Ok(());
        }
        charge(items, x.len(), limits.max_region_items, "region intervals")?;
        self.strips.push(Strip { y, x });
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.strips.is_empty()
    }

    pub fn bounding_box(&self) -> Option<BoxDbu> {
        self.strips().reduce(bounds_union)
    }

    /// Horizontal rectangles of the normalized strip decomposition.
    pub fn strips(&self) -> impl Iterator<Item = BoxDbu> + '_ {
        self.strips
            .iter()
            .flat_map(|s| s.x.iter().map(|&[l, r]| [l, s.y[0], r, s.y[1]]))
    }

    /// Coalesce identical horizontal intervals across successive strips.
    pub fn rectangles(&self) -> Vec<BoxDbu> {
        let mut previous = BTreeMap::<Interval, usize>::new();
        let mut out: Vec<BoxDbu> = Vec::new();
        for row in &self.strips {
            let mut next = BTreeMap::new();
            for &i in &row.x {
                let index = previous.get(&i).copied().filter(|&j| out[j][3] == row.y[0]);
                let index = if let Some(j) = index {
                    out[j][3] = row.y[1];
                    j
                } else {
                    out.push([i[0], row.y[0], i[1], row.y[1]]);
                    out.len() - 1
                };
                next.insert(i, index);
            }
            previous = next;
        }
        out.sort_unstable();
        out
    }

    pub fn contains_point(&self, [x, y]: Point) -> bool {
        let index = self.strips.partition_point(|s| s.y[1] < y);
        self.strips[index..]
            .iter()
            .take_while(|s| s.y[0] <= y)
            .any(|s| {
                let i = s.x.partition_point(|span| span[1] < x);
                s.x.get(i).is_some_and(|span| span[0] <= x)
            })
    }

    pub fn area(&self) -> i128 {
        self.strips().map(area).sum()
    }

    pub fn area_in(&self, b: BoxDbu, limits: &ResourceLimits, work: &mut usize) -> Result<i128> {
        let start = self.strips.partition_point(|s| s.y[1] <= b[1]);
        let mut total = 0;
        for s in &self.strips[start..] {
            if s.y[0] >= b[3] {
                break;
            }
            charge(work, 1, limits.max_work, "rectangle area queries")?;
            let start = s.x.partition_point(|i| i[1] <= b[0]);
            for &[l, r] in &s.x[start..] {
                if l >= b[2] {
                    break;
                }
                charge(work, 1, limits.max_work, "rectangle area queries")?;
                if let Some(clipped) = intersection([l, s.y[0], r, s.y[1]], b) {
                    total += area(clipped);
                }
            }
        }
        Ok(total)
    }

    pub fn perimeter(&self) -> i128 {
        let mut previous: Option<&Strip> = None;
        let mut length = 0;
        for s in &self.strips {
            length += (s.y[1] - s.y[0]) as i128 * s.x.len() as i128;
            length += s.x.iter().map(|i| i128::from(i[1] - i[0])).sum::<i128>();
            if let Some(p) = previous.filter(|p| p.y[1] == s.y[0]) {
                visit_intervals(&p.x, &s.x, false, |i, j| {
                    length -= i128::from(p.x[i][1].min(s.x[j][1]) - p.x[i][0].max(s.x[j][0]));
                });
            }
            previous = Some(s);
        }
        2 * length
    }

    pub fn union(&self, other: &Self, limits: &ResourceLimits, work: &mut usize) -> Result<Self> {
        self.combine(other, |a, b| a || b, limits, work)
    }

    pub fn intersect(
        &self,
        other: &Self,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Self> {
        self.combine(other, |a, b| a && b, limits, work)
    }

    pub fn subtract(
        &self,
        other: &Self,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Self> {
        self.combine(other, |a, b| a && !b, limits, work)
    }

    fn combine(
        &self,
        other: &Self,
        take: impl Fn(bool, bool) -> bool,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Self> {
        let mut ys: Vec<_> = self
            .strips
            .iter()
            .chain(&other.strips)
            .flat_map(|s| s.y)
            .collect();
        ys.sort_unstable();
        ys.dedup();
        let (mut a, mut b) = (0, 0);
        let mut result = Self::default();
        let mut items = 0;
        for y in ys.windows(2) {
            let ax = at_y(&self.strips, &mut a, y[0]);
            let bx = at_y(&other.strips, &mut b, y[0]);
            charge(
                work,
                1 + ax.len() + bx.len(),
                limits.max_work,
                "region boolean work",
            )?;
            let x = combine_intervals(ax, bx, &take);
            result.push([y[0], y[1]], x, &mut items, limits)?;
        }
        Ok(result)
    }

    pub fn components(
        &self,
        corner: bool,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<Vec<Self>> {
        let count: usize = self.strips.iter().map(|s| s.x.len()).sum();
        charge(work, count, limits.max_work, "region components")?;
        let mut sets = Sets((0..count).collect());
        let mut offset = 0;
        for pair in self.strips.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let next = offset + a.x.len();
            if a.y[1] == b.y[0] {
                visit_intervals(&a.x, &b.x, corner, |i, j| sets.join(offset + i, next + j));
            }
            offset = next;
        }
        let mut groups = BTreeMap::<usize, Self>::new();
        for (i, [lx, ly, ux, uy]) in self.strips().enumerate() {
            let group = groups.entry(sets.root(i)).or_default();
            if let Some(last) = group.strips.last_mut()
                && last.y == [ly, uy]
            {
                last.x.push([lx, ux]);
            } else {
                group.strips.push(Strip {
                    y: [ly, uy],
                    x: vec![[lx, ux]],
                });
            }
        }
        Ok(groups.into_values().collect())
    }

    /// First endpoint of the leftmost vertical hull edge, in bottom-up order.
    pub(crate) fn anchor(&self) -> Option<Point> {
        self.strips()
            .map(|r| [r[0], r[1]])
            .min_by_key(|p| (p[0], p[1]))
    }
}

fn at_y<'a>(strips: &'a [Strip], index: &mut usize, y: i64) -> &'a [Interval] {
    while strips.get(*index).is_some_and(|s| s.y[1] <= y) {
        *index += 1;
    }
    strips
        .get(*index)
        .filter(|s| s.y[0] <= y)
        .map_or(&[], |s| &s.x)
}

fn combine_intervals(
    a: &[Interval],
    b: &[Interval],
    take: &impl Fn(bool, bool) -> bool,
) -> Vec<Interval> {
    let mut a = a.iter().flatten().copied().peekable();
    let mut b = b.iter().flatten().copied().peekable();
    let (mut a_on, mut b_on) = (false, false);
    let mut previous = 0;
    let mut out = Vec::new();
    while let Some(x) = a.peek().into_iter().chain(b.peek()).min().copied() {
        if take(a_on, b_on) {
            push_interval(&mut out, [previous, x]);
        }
        if a.peek() == Some(&x) {
            a.next();
            a_on = !a_on;
        }
        if b.peek() == Some(&x) {
            b.next();
            b_on = !b_on;
        }
        previous = x;
    }
    out
}

fn visit_intervals(
    a: &[Interval],
    b: &[Interval],
    corner: bool,
    mut visit: impl FnMut(usize, usize),
) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let lo = a[i][0].max(b[j][0]);
        let hi = a[i][1].min(b[j][1]);
        if lo < hi || (corner && lo == hi) {
            visit(i, j);
        }
        let (end_a, end_b) = (a[i][1], b[j][1]);
        i += usize::from(end_a <= end_b);
        j += usize::from(end_b <= end_a);
    }
}

struct Sets(Vec<usize>);

impl Sets {
    fn root(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }

    fn join(&mut self, i: usize, j: usize) {
        let (a, b) = (self.root(i), self.root(j));
        self.0[a.max(b)] = a.min(b);
    }
}
