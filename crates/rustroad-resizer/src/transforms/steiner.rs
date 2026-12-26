// SPDX-License-Identifier: Apache-2.0
//! Deterministic, bottom-up rectilinear buffering. Terminals enter in
//! (instance, pin) order. Indices break geometric ties in that order.
use crate::rc::distance;

const SEGMENT_LIMIT: usize = 192;
type Point = [i64; 2];
type Edge = (usize, usize);

/// Grow the closest terminal onto an existing segment. Choose the bend
/// which saves the most distance for unconnected terminals.
fn steiner_edges(root: [i64; 2], pins: &[[i64; 2]]) -> (Vec<Point>, Vec<Edge>) {
    let mut at: Vec<[i64; 2]> = std::iter::once(root).chain(pins.iter().copied()).collect();
    // Bound the segment-growth scan to small nets. The same sweep used
    // for distributed RC supplies a linear-size tree on huge nets.
    if pins.len() > SEGMENT_LIMIT {
        let edges = crate::rc::mst(&at).1;
        return (at, edges);
    }
    let mut edges: Vec<(usize, usize)> = Vec::new();
    // best attachment per open terminal: distance, point, edge (usize::MAX = the root node)
    let mut best: Vec<(u64, [i64; 2], usize)> = pins
        .iter()
        .map(|&p| (distance(p, root), root, usize::MAX))
        .collect();
    let mut open = vec![true; pins.len()];
    let near = |p: [i64; 2], a: [i64; 2], b: [i64; 2]| {
        [
            p[0].clamp(a[0].min(b[0]), a[0].max(b[0])),
            p[1].clamp(a[1].min(b[1]), a[1].max(b[1])),
        ]
    };
    for _ in 0..pins.len() {
        let j = (0..pins.len())
            .filter(|&i| open[i])
            .min_by_key(|&i| (best[i].0, i))
            .unwrap();
        open[j] = false;
        let (_, q, e) = best[j];
        // node at the attachment point
        let v = if e == usize::MAX {
            0
        } else {
            let (a, b) = edges[e];
            if at[a] == q {
                a
            } else if at[b] == q {
                b
            } else {
                let s = at.len();
                at.push(q);
                edges[e] = (a, s);
                let half = edges.len();
                edges.push((s, b));
                let (pa, ps) = (at[a], q);
                for (i, x) in best.iter_mut().enumerate() {
                    if open[i] && x.2 == e && near(x.1, pa, ps) != x.1 {
                        x.2 = half;
                    }
                }
                s
            }
        };
        let p = pins[j];
        let mut segments: Vec<usize> = Vec::new();
        if p[0] == q[0] || p[1] == q[1] {
            segments.push(edges.len());
            edges.push((v, j + 1));
        } else {
            let gain = |k: [i64; 2]| -> u128 {
                (0..pins.len())
                    .filter(|&i| open[i])
                    .map(|i| {
                        let d = distance(pins[i], near(pins[i], q, k))
                            .min(distance(pins[i], near(pins[i], k, p)));
                        u128::from(best[i].0.saturating_sub(d))
                    })
                    .sum()
            };
            let (k1, k2) = ([q[0], p[1]], [p[0], q[1]]);
            let k = if gain(k2) > gain(k1) { k2 } else { k1 };
            let c = at.len();
            at.push(k);
            segments.push(edges.len());
            edges.push((v, c));
            segments.push(edges.len());
            edges.push((c, j + 1));
        }
        for i in 0..pins.len() {
            if open[i] {
                for &s in &segments {
                    let z = near(pins[i], at[edges[s].0], at[edges[s].1]);
                    let d = distance(pins[i], z);
                    if d < best[i].0 {
                        best[i] = (d, z, s);
                    }
                }
            }
        }
    }
    (at, edges)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Drive {
    pub input_pf: f64,
    pub capacity_pf: f64,
    pub fanout: usize,
}

pub(super) fn select(drives: &[Drive], cap: f64, fanout: usize) -> Option<usize> {
    drives
        .iter()
        .position(|v| v.capacity_pf >= cap && v.fanout >= fanout)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Load {
    pub id: usize,
    pub at: Point,
    pub pin_pf: f64,
    pub depth: usize,
    pub critical: bool,
    pub violating: bool,
}

#[derive(Debug)]
pub(super) struct Stage {
    pub at: Point,
    pub loads: Vec<usize>,
    pub drive: usize,
}

pub(super) struct Policy<'a> {
    pub fanout: usize,
    pub wire_pf_per_dbu: f64,
    pub max_depth: usize,
    pub budget: usize,
    pub drives: &'a [Drive],
    pub critical: bool,
    pub asynchronous: bool,
    pub isolate_root: bool,
}

struct Builder<'a> {
    rules: &'a Policy<'a>,
    count: usize,
    stages: Vec<Stage>,
    depth: usize,
}

pub(super) fn load_pf(at: Point, loads: &[Load], rate: f64) -> f64 {
    let points = std::iter::once(at)
        .chain(loads.iter().map(|l| l.at))
        .collect::<Vec<_>>();
    loads.iter().map(|l| l.pin_pf).sum::<f64>() + crate::rc::mst(&points).0 as f64 * rate
}

// Keep asynchronous endpoints on balanced, local branches to give
// removal checks a common minimum insertion delay.
fn spatial_groups(loads: &mut [Load], groups: usize, cuts: &mut Vec<usize>) {
    if groups <= 1 {
        cuts.push(loads.len());
        return;
    }
    let span = [0, 1].map(|i| {
        let (lo, hi) = loads
            .iter()
            .map(|l| l.at[i])
            .fold((i64::MAX, i64::MIN), |(a, b), x| (a.min(x), b.max(x)));
        lo.abs_diff(hi)
    });
    let axis = usize::from(span[1] > span[0]);
    let mid = loads.len() * (groups / 2) / groups;
    loads.select_nth_unstable_by_key(mid, |l| (l.at[axis], l.at[1 - axis], l.id));
    let (a, b) = loads.split_at_mut(mid);
    spatial_groups(a, groups / 2, cuts);
    spatial_groups(b, groups - groups / 2, cuts);
}

fn minimum_depth(mut count: usize, fanout: usize) -> usize {
    let mut depth = 0;
    while count > fanout {
        count = count.div_ceil(fanout);
        depth += 1;
    }
    depth
}

impl Policy<'_> {
    pub fn plan(&self, root: Point, sinks: &[Load]) -> Option<Vec<Stage>> {
        let f = self.fanout;
        if !(2..=16).contains(&f)
            || sinks.len() <= f
            || self.max_depth == 0
            || self.drives.is_empty()
            || (sinks.len() - f).div_ceil(f - 1) > self.budget
        {
            return None;
        }
        let minimum = minimum_depth(sinks.len(), f);
        if minimum > self.max_depth {
            return None;
        }
        let mut builder = Builder {
            rules: self,
            count: sinks.len(),
            stages: Vec::new(),
            depth: self.max_depth,
        };
        let reserve =
            usize::from((self.isolate_root || self.asynchronous) && self.max_depth > minimum);
        // Preserve one level for later coupled-wire guard edits when
        // possible. Never reject a feasible tree just to reserve space.
        if self.max_depth > minimum {
            builder.depth -= 1;
        }
        // The unbuffered timing graph can make unrelated paths appear
        // critical. Retain shared branches, but keep the absolute victims
        // within three levels of minimum height until timing is refreshed.
        if !self.critical && !self.asynchronous && sinks.iter().any(|l| l.violating) {
            builder.depth = builder.depth.min(minimum + 3);
        }
        let mut front = sinks.to_vec();
        let mut direct = Vec::new();
        if self.critical && !self.isolate_root && !self.asynchronous {
            let urgent = sinks.iter().filter(|l| l.violating).count();
            let mixed = sinks.iter().any(|l| l.critical) && sinks.iter().any(|l| !l.critical);
            if let Some(branches) = mixed.then(|| builder.mixed(root, sinks)).flatten() {
                front = branches;
            } else {
                // A failed mixed plan consumes neither names nor budget. Try
                // a minimum-height tree, bypassing urgent pins when possible.
                builder.stages.clear();
                if urgent > 0 && urgent + (sinks.len() - urgent).div_ceil(f) <= f {
                    (direct, front) = sinks.iter().copied().partition(|l| l.violating);
                    front = builder.shallow_layer(front, root)?;
                }
            }
        }
        let mut loads = loop {
            if front.len() <= f {
                break front;
            }
            if !self.critical && !self.asynchronous {
                let checkpoint = builder.stages.len();
                if let Some(loads) = builder.trunk(root, &front) {
                    break loads;
                }
                // A long thin subtree may consume all its levels before
                // reaching another branch. Collapse one local leaf layer
                // and regrow the trunk, never relax the insertion bound.
                builder.stages.truncate(checkpoint);
            }
            front = builder.shallow_layer(front, root)?;
        };
        loads.extend(direct);
        builder.depth = self.max_depth;
        let top = if reserve > 0 {
            vec![builder.buffer(root, loads)?]
        } else {
            loads
        };
        // Optimize the two nets adjoining each movable branch, with a
        // bounded candidate set independent of the original net degree.
        let mut positions = sinks
            .iter()
            .map(|l| l.at)
            .chain(builder.stages.iter().map(|s| s.at))
            .collect::<Vec<_>>();
        let mut parent = vec![None; builder.stages.len()];
        for (i, s) in builder.stages.iter().enumerate() {
            for &id in &s.loads {
                if id >= sinks.len() {
                    parent[id - sinks.len()] = Some(i);
                }
            }
        }
        let top = top.iter().map(|l| l.id).collect::<Vec<_>>();
        for (i, s) in builder.stages.iter().enumerate().rev() {
            if s.at == root || s.loads.len() < 2 {
                continue;
            }
            let (driver, siblings) = match parent[i] {
                Some(p) => (positions[sinks.len() + p], &builder.stages[p].loads),
                None => (root, &top),
            };
            let id = sinks.len() + i;
            let mut up = vec![driver];
            up.extend(siblings.iter().filter(|&&j| j != id).map(|&j| positions[j]));
            let down = s.loads.iter().map(|&j| positions[j]).collect::<Vec<_>>();
            positions[id] = junction(s.at, &up, &down);
        }
        // Recompute input loads in postorder. Keep the original solution
        // if even the largest variant cannot drive the revised geometry.
        let mut revised = Builder {
            rules: self,
            count: sinks.len(),
            stages: Vec::new(),
            depth: self.max_depth,
        };
        let mut terms = sinks.to_vec();
        for (s, &at) in builder.stages.iter().zip(&positions[sinks.len()..]) {
            let Some(added) = revised.buffer(at, s.loads.iter().map(|&id| terms[id]).collect())
            else {
                return Some(builder.stages);
            };
            terms.push(added);
        }
        Some(revised.stages)
    }
}

/// One bounded coordinate-descent sweep. Score both adjacent trees,
/// including their shared runs, instead of summing point-to-point stars.
fn junction(initial: Point, up: &[Point], down: &[Point]) -> Point {
    let length = |at, pins: &[Point]| {
        let mut nodes = [at; 17];
        nodes[1..=pins.len()].copy_from_slice(pins);
        crate::rc::mst(&nodes[..=pins.len()]).0
    };
    let score = |at| {
        let out = length(at, down);
        (
            out.saturating_add(length(at, up)),
            out,
            distance(initial, at),
            at,
        )
    };
    std::iter::once(initial)
        .chain(
            down.iter()
                .flat_map(|&p| [p, [p[0], initial[1]], [initial[0], p[1]]]),
        )
        .map(score)
        .min()
        .unwrap()
        .3
}

impl Builder<'_> {
    // All insertion paths use this one checked operation, including
    // branch points, long-edge repeaters, fallback and driver isolation.
    fn buffer(&mut self, at: Point, loads: Vec<Load>) -> Option<Load> {
        let depth = loads.iter().map(|l| l.depth).max()?.checked_add(1)?;
        if depth > self.depth
            || loads.len() > self.rules.fanout
            || self.stages.len() >= self.rules.budget
        {
            return None;
        }
        let cap = load_pf(at, &loads, self.rules.wire_pf_per_dbu);
        // Avoid accumulating the entire slew budget at every level of
        // a chain. Narrow trees tend to be deeper, so reserve a larger
        // drive for trunks. Never lengthen an asynchronous branch for it.
        let margin = if self.rules.asynchronous || self.rules.fanout > 8 {
            1.0
        } else {
            1.8 + depth as f64
        };
        let drive = select(self.rules.drives, cap * margin, loads.len())
            .or_else(|| select(self.rules.drives, cap, loads.len()))?;
        let id = self.count + self.stages.len();
        self.stages.push(Stage {
            at,
            drive,
            loads: loads.iter().map(|l| l.id).collect(),
        });
        Some(Load {
            id,
            at,
            pin_pf: self.rules.drives[drive].input_pf,
            depth,
            critical: false,
            violating: false,
        })
    }

    // Reserve the shortest paths for near-critical pins. Give remaining
    // root slots to shared branches of the non-critical Steiner tree.
    fn mixed(&mut self, root: Point, sinks: &[Load]) -> Option<Vec<Load>> {
        let f = self.rules.fanout;
        let (mut hot, cold): (Vec<_>, Vec<_>) = sinks.iter().copied().partition(|l| l.critical);
        while hot.len() >= f {
            hot = self.shallow_layer(hot, root)?;
        }
        let slots = f - hot.len();
        let checkpoint = self.stages.len();
        let mut branches = self.trunk(root, &cold).unwrap_or_else(|| {
            self.stages.truncate(checkpoint);
            cold
        });
        while branches.len() > slots {
            branches = self.shallow_layer(branches, root)?;
        }
        hot.extend(branches);
        Some(hot)
    }

    fn trunk(&mut self, root: Point, sinks: &[Load]) -> Option<Vec<Load>> {
        let pins = sinks.iter().map(|l| l.at).collect::<Vec<_>>();
        let (at, edges) = steiner_edges(root, &pins);
        let mut children = vec![vec![]; at.len()];
        for (u, v) in edges {
            children[u].push(v);
            children[v].push(u);
        }
        // Iterative traversal bounds stack use even for a long trunk.
        let mut order = Vec::with_capacity(at.len());
        let mut stack = vec![(0, usize::MAX)];
        while let Some((v, parent)) = stack.pop() {
            order.push((v, parent));
            stack.extend(
                children[v]
                    .iter()
                    .rev()
                    .filter(|&&c| c != parent)
                    .map(|&c| (c, v)),
            );
        }
        self.grow(&at, &order, sinks)
    }

    fn shallow_layer(&mut self, mut front: Vec<Load>, root: Point) -> Option<Vec<Load>> {
        let f = self.rules.fanout;
        let groups = front.len().div_ceil(f);
        let mut cuts = Vec::with_capacity(groups);
        spatial_groups(&mut front, groups, &mut cuts);
        let mut next = Vec::with_capacity(groups);
        let mut rest = front.as_slice();
        for len in cuts {
            let (part, tail) = rest.split_at(len);
            rest = tail;
            let at = [0, 1].map(|axis| {
                let mut x = part.iter().map(|l| l.at[axis]).collect::<Vec<_>>();
                x.sort_unstable();
                root[axis].clamp(x[0], x[x.len() - 1])
            });
            next.push(self.buffer(at, part.to_vec())?);
        }
        Some(next)
    }

    fn grow(&mut self, at: &[Point], order: &[Edge], sinks: &[Load]) -> Option<Vec<Load>> {
        let f = self.rules.fanout;
        let rate = self.rules.wire_pf_per_dbu;
        // A stage normally carries several gate loads of wire per pin.
        // Leave headroom for a stronger drive at junctions and the root.
        let stage_pf = (4.0 * f as f64 * self.rules.drives[0].input_pf).min(
            self.rules
                .drives
                .iter()
                .map(|v| v.capacity_pf)
                .fold(0., f64::max),
        );
        let mut pending = vec![Vec::<Vec<Load>>::new(); at.len()];
        for &(v, parent) in order.iter().rev() {
            let mut parts = std::mem::take(&mut pending[v]);
            if (1..=sinks.len()).contains(&v) {
                parts.push(vec![sinks[v - 1]]);
            }
            // Avoid a quadratic list of branches on coincident terminals.
            if parts.len() > 2 * f {
                return None;
            }
            let mut count = parts.iter().map(Vec::len).sum::<usize>();
            while count > f {
                // Buffer the fullest legal branch first. Preserve a mature
                // subtree's depth when it joins a younger branch.
                parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
                let mut take = Vec::new();
                for part in &mut parts {
                    if part.len() + take.len() <= f && part.iter().all(|l| l.depth < self.depth) {
                        take.append(part);
                    }
                }
                if take.len() < f / 2 && parts.iter().flatten().any(|l| l.depth == self.depth) {
                    parts.push(std::mem::take(&mut take));
                    let mut all = std::mem::take(&mut parts)
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>();
                    all.sort_unstable_by_key(|l| (l.depth, l.id));
                    parts.push(all);
                    for part in &mut parts {
                        part.retain(|l| {
                            if take.len() < f && l.depth < self.depth {
                                take.push(*l);
                                false
                            } else {
                                true
                            }
                        });
                    }
                }
                if take.len() < 2 {
                    return None;
                }
                count -= take.len() - 1;
                parts.retain(|p| !p.is_empty());
                parts.push(vec![self.buffer(at[v], take)?]);
            }
            let mut loads = parts.into_iter().flatten().collect::<Vec<_>>();
            if parent == usize::MAX {
                return Some(loads);
            }
            let mut here = at[v];
            let top = at[parent];
            // On a very long edge distribute repeaters on the actual trunk.
            // Every iteration consumes one level and one cell, even at run=0.
            while stage_pf > 0.0 && rate > 0.0 && loads.iter().all(|l| l.depth < self.depth) {
                let cap = load_pf(here, &loads, rate);
                if cap + distance(here, top) as f64 * rate <= stage_pf {
                    break;
                }
                let mut run = ((stage_pf - cap).max(0.0) / rate) as u64;
                if run == 0 && loads.len() == 1 && loads[0].at == here {
                    break;
                }
                for axis in 0..2 {
                    let step = run.min(top[axis].abs_diff(here[axis]));
                    here[axis] = if top[axis] > here[axis] {
                        here[axis].saturating_add_unsigned(step)
                    } else {
                        here[axis].saturating_sub_unsigned(step)
                    };
                    run -= step;
                }
                loads = vec![self.buffer(here, loads)?];
            }
            pending[parent].push(loads);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const OPTIONS: [Drive; 1] = [Drive {
        input_pf: 0.003,
        capacity_pf: 1000.,
        fanout: 16,
    }];
    fn policy() -> Policy<'static> {
        Policy {
            fanout: 4,
            wire_pf_per_dbu: 0.000001,
            max_depth: crate::ResizerLimits::default().max_depth,
            budget: 10000,
            drives: &OPTIONS,
            critical: false,
            asynchronous: false,
            isolate_root: false,
        }
    }
    fn loads(n: usize) -> Vec<Load> {
        (0..n)
            .map(|id| Load {
                id,
                at: [id as i64 * 13000, (id % 5) as i64 * 7000],
                depth: 0,
                critical: false,
                violating: false,
                pin_pf: 0.002,
            })
            .collect()
    }
    fn check(rules: &Policy<'_>, sinks: &[Load], stages: &[Stage]) -> usize {
        let mut depth = vec![0; sinks.len()];
        let mut used = vec![false; sinks.len() + stages.len()];
        for stage in stages {
            assert!((1..=rules.fanout).contains(&stage.loads.len()));
            let d = stage
                .loads
                .iter()
                .map(|&i| {
                    assert!(!std::mem::replace(&mut used[i], true));
                    depth[i]
                })
                .max()
                .unwrap()
                + 1;
            assert!(d <= rules.max_depth);
            depth.push(d);
        }
        assert!(used.iter().filter(|&&b| !b).count() <= rules.fanout);
        assert!(stages.len() <= rules.budget);
        depth.into_iter().max().unwrap()
    }
    #[test]
    fn branch_merge_trunk_repeaters_root_and_fallback_obey_depth() {
        let mut rules = policy();
        assert_eq!(rules.max_depth, 6);
        for d in 1..=6 {
            rules.max_depth = d;
            for n in [5, 15, 17, 63, 255, 721] {
                let s = loads(n);
                for isolation in [false, true] {
                    rules.isolate_root = isolation;
                    let result = rules.plan([0, 0], &s);
                    if n <= 4usize.pow(d as u32 + 1) {
                        check(&rules, &s, &result.unwrap());
                    } else {
                        assert!(result.is_none());
                    }
                }
            }
        }
        let mut s = loads(5);
        for l in &mut s {
            l.at[0] += 1_000_000;
        }
        let tree = rules.plan([0, 0], &s).unwrap();
        assert!(tree.iter().any(|b| b.loads.len() == 1));
        assert_eq!(check(&rules, &s, &tree), 6);
        assert_eq!(tree.last().unwrap().at, [0, 0]);
    }

    #[test]
    fn absolute_violation_limits_an_otherwise_cold_trunk() {
        let rules = policy();
        let mut s = loads(5);
        for l in &mut s {
            l.at[0] += 1_000_000;
        }
        let cold = rules.plan([0, 0], &s).unwrap();
        s[0].violating = true;
        s[0].critical = true;
        let guarded = rules.plan([0, 0], &s).unwrap();
        assert!(check(&rules, &s, &cold) > check(&rules, &s, &guarded));
        assert!(check(&rules, &s, &guarded) <= minimum_depth(s.len(), rules.fanout) + 3);
    }

    #[test]
    fn fanout_one_and_exhausted_budgets_are_finite_and_atomic() {
        let mut rules = policy();
        let s = loads(50);
        rules.fanout = 1;
        assert!(rules.plan([0, 0], &s).is_none());
        rules.fanout = 4;
        rules.max_depth = 0;
        assert!(rules.plan([0, 0], &s).is_none());
        rules.max_depth = 6;
        rules.budget = 1;
        assert!(rules.plan([0, 0], &s).is_none());
        rules.budget = 0;
        assert!(rules.plan([0, 0], &s).is_none());
    }

    #[test]
    fn sweep_handles_huge_coincident_net_in_bounded_space() {
        let mut rules = policy();
        rules.fanout = 16;
        let mut s = loads(32768);
        for l in &mut s {
            l.at = [10, 20];
        }
        let tree = rules.plan([0, 0], &s).unwrap();
        check(&rules, &s, &tree);
    }

    #[test]
    fn violating_load_uses_spare_root_fanout_without_bypassing_async_isolation() {
        let mut rules = policy();
        rules.critical = true;
        let mut pins = loads(9);
        pins[5].violating = true;
        let stages = rules.plan([0, 0], &pins).unwrap();
        assert_eq!(check(&rules, &pins, &stages), 1);
        assert!(stages.iter().all(|s| !s.loads.contains(&5)));
        rules.asynchronous = true;
        let stages = rules.plan([0, 0], &pins).unwrap();
        assert!(stages.iter().any(|s| s.loads.contains(&5)));
        assert_eq!(check(&rules, &pins, &stages), 2);
    }

    #[test]
    fn mixed_slacks_leave_critical_pins_direct_and_share_cold_branches() {
        let mut rules = policy();
        rules.critical = true;
        let mut s = loads(48);
        s[2].critical = true;
        s[2].violating = true;
        s[7].critical = true;
        let tree = rules.plan([0, 0], &s).unwrap();
        assert!((2..=6).contains(&check(&rules, &s, &tree)));
        assert!(
            tree.iter()
                .all(|t| !t.loads.contains(&2) && !t.loads.contains(&7))
        );
        rules.asynchronous = true;
        let reset = rules.plan([0, 0], &s).unwrap();
        assert!(reset.iter().any(|t| t.loads.contains(&2)));
        assert_eq!(check(&rules, &s, &reset), 3);
    }

    #[test]
    fn critical_minimum_height_and_async_removal_isolation() {
        let mut rules = policy();
        rules.critical = true;
        let s = loads(50);
        let shallow = rules.plan([0, 0], &s).unwrap();
        assert_eq!(check(&rules, &s, &shallow), 2);
        rules.asynchronous = true;
        let delay = rules.plan([0, 0], &s).unwrap();
        assert_eq!(check(&rules, &s, &delay), 3);
        assert_eq!(delay.last().unwrap().at, [0, 0]);
    }

    #[test]
    fn branch_projection_shares_the_trunk_and_breaks_ties_by_rank() {
        let pins = [[30, 0], [20, 12], [20, -12]];
        let (at, edges) = steiner_edges([0, 0], &pins);
        assert!(at.contains(&[20, 0]));
        assert_eq!(
            edges
                .iter()
                .map(|&(i, j)| distance(at[i], at[j]))
                .sum::<u64>(),
            54
        );
        assert_eq!(steiner_edges([0, 0], &pins), (at, edges));
    }

    #[test]
    fn full_drive_ladder_uses_wire_and_pin_capacitance() {
        let drives = [1, 2, 4, 8, 16].map(|x| Drive {
            input_pf: 0.001,
            capacity_pf: 0.01 * f64::from(x),
            fanout: 8,
        });
        let mut pins = loads(2);
        pins[0].at = [0, 0];
        pins[1].at = [50_000, 0];
        let cap = load_pf([0, 0], &pins, 0.00000025);
        assert!((cap - 0.0165).abs() < 1e-10);
        assert_eq!(select(&drives, cap, 2), Some(1));
        assert_eq!(
            select(&drives, load_pf([0, 0], &pins, 0.00000050), 2),
            Some(2)
        );
        for (i, pf) in [0.009, 0.018, 0.035, 0.076, 0.15].into_iter().enumerate() {
            assert_eq!(select(&drives, pf, 1), Some(i));
        }
        assert_eq!(select(&drives, 0.17, 2), None);
        assert_eq!(select(&drives, 0.002, 9), None);
    }
}
