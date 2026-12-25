// SPDX-License-Identifier: Apache-2.0
//! Exact integral rectangular assignment. Rows are ordered by logical bit,
//! columns by side and coordinate. Neither hash iteration nor netlist order
//! participates in tie breaking.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct NetBounds {
    pub lo: [i64; 2],
    pub hi: [i64; 2],
}

impl NetBounds {
    pub fn point(at: [i64; 2]) -> Self {
        Self { lo: at, hi: at }
    }
    pub fn include(&mut self, at: [i64; 2]) {
        for (d, x) in at.into_iter().enumerate() {
            self.lo[d] = self.lo[d].min(x);
            self.hi[d] = self.hi[d].max(x);
        }
    }
    fn increment(self, at: [i64; 2]) -> i128 {
        (0..2)
            .map(|d| i128::from(at[d].abs_diff(at[d].clamp(self.lo[d], self.hi[d]))))
            .sum()
    }
}

/// A pair of layer-specific constraints. An edge is named for the direction
/// of the wire entering the core. Single-layer callers need no extra fields.
#[derive(Clone, Copy)]
pub struct DirectionalIo<'a> {
    horizontal: &'a IoConstraints,
    vertical: &'a IoConstraints,
}
impl IoConstraints {
    pub fn with_vertical<'a>(&'a self, vertical: &'a Self) -> DirectionalIo<'a> {
        DirectionalIo {
            horizontal: self,
            vertical,
        }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    side: IoSide,
    center: [i64; 2],
}

fn bit(name: &str) -> (&str, Option<i64>, &str) {
    match name.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
        Some((base, index)) if let Ok(index) = index.parse() => (base, Some(index), name),
        _ => (name, None, name),
    }
}

impl<'a> DirectionalIo<'a> {
    pub(super) fn validate(self) -> IoResult<()> {
        let (h, v) = (self.horizontal, self.vertical);
        h.validate()?;
        v.validate()?;
        if (h.core, h.die, h.grid) != (v.core, v.die, v.grid) || (h.layer == v.layer && h != v) {
            return Err(invalid("inconsistent directional I/O constraints"));
        }
        Ok(())
    }
    pub(super) fn side(self, side: IoSide) -> &'a IoConstraints {
        if side.vertical() {
            self.horizontal
        } else {
            self.vertical
        }
    }
    pub(super) fn longest_name(self) -> &'a IoConstraints {
        if self.vertical.layer.len() > self.horizontal.layer.len() {
            self.vertical
        } else {
            self.horizontal
        }
    }
    pub(super) fn slots(
        self,
        plan: &IoPlan,
        limits: &IoLimits,
    ) -> IoResult<[(i128, i128, usize); 4]> {
        let lattice = |c: &IoConstraints| {
            let (w, s) = c.validate()?;
            planned_slots(c, plan, w, s, limits)
        };
        let [w, e, ..] = lattice(self.horizontal)?;
        let [.., s, n] = lattice(self.vertical)?;
        Ok([w, e, s, n])
    }
    pub(super) fn validate_pins(self, pins: &[IoPin], limits: &IoLimits) -> IoResult<()> {
        if self.horizontal == self.vertical {
            return validate_boundary_io(pins, self.horizontal, limits);
        }
        for h in [true, false] {
            let group: Vec<_> = pins
                .iter()
                .filter(|p| p.side.vertical() == h)
                .cloned()
                .collect();
            validate_boundary_io(
                &group,
                if h { self.horizontal } else { self.vertical },
                limits,
            )?;
        }
        Ok(())
    }
    pub fn balanced(
        self,
        names: &[String],
        tracks: [Option<[i64; 2]>; 2],
        limits: &IoLimits,
    ) -> IoResult<Vec<IoPin>> {
        self.validate()?;
        check_text(
            names.iter().map(String::as_str),
            &self.longest_name().layer,
            limits,
        )?;
        if names.len().saturating_mul(4) > limits.max_expansions {
            return Err(budget("max_expansions exceeded"));
        }
        let mut plan = IoPlan {
            west: vec![],
            east: vec![],
            south: vec![],
            north: vec![],
            x_track: tracks[0],
            y_track: tracks[1],
            targets: BTreeMap::new(),
        };
        let capacities = self.slots(&plan, limits)?.map(|s| s.2);
        let lists = [
            &mut plan.west,
            &mut plan.east,
            &mut plan.south,
            &mut plan.north,
        ];
        let mut next = 0;
        for name in names {
            let Some(j) = (0..4)
                .map(|d| (d + next) % 4)
                .find(|&j| lists[j].len() < capacities[j])
            else {
                return Err(IoError::Capacity {
                    requested: names.len(),
                    capacity: capacities.iter().map(|&x| x as u128).sum(),
                });
            };
            lists[j].push(name.clone());
            next = (j + 1) % 4;
        }
        self.place(names, &plan, limits)
    }

    pub fn place(self, names: &[String], plan: &IoPlan, limits: &IoLimits) -> IoResult<Vec<IoPin>> {
        place_by_side(names, plan, self, limits)
    }
    /// Match inclusive pin bounding boxes to legal slots. A missing box
    /// denotes a disconnected port, which adds no wirelength.
    pub fn assign(
        self,
        names: &[String],
        nets: &[Option<NetBounds>],
        tracks: [Option<[i64; 2]>; 2],
        obstructions: &[(String, Rect)],
        limits: &IoLimits,
    ) -> IoResult<IoPlan> {
        self.validate()?;
        if nets.len() != names.len()
            || nets
                .iter()
                .flatten()
                .any(|b| b.lo[0] > b.hi[0] || b.lo[1] > b.hi[1])
        {
            return Err(invalid("expected one valid pin box per port"));
        }
        check_text(
            names.iter().map(String::as_str),
            &self.longest_name().layer,
            limits,
        )?;
        if names.len().saturating_mul(4) > limits.max_expansions {
            return Err(budget("max_expansions exceeded"));
        }
        let mut plan = IoPlan {
            west: vec![],
            east: vec![],
            south: vec![],
            north: vec![],
            x_track: tracks[0],
            y_track: tracks[1],
            targets: BTreeMap::new(),
        };
        let lattice = self.slots(&plan, limits)?;
        if names.is_empty() {
            return Ok(plan);
        }
        let mut slots = Vec::new();
        let mut checks = 0usize;
        for (side, (first, step, count)) in SIDES.into_iter().zip(lattice) {
            let c = self.side(side);
            let (width, spacing) = c.effective_dimensions()?;
            // Only shapes within a pin depth of this boundary can conflict.
            let mut strip = c.die;
            match side {
                IoSide::West => strip.ux = coord(i128::from(strip.lx) + i128::from(width))?,
                IoSide::East => strip.lx = coord(i128::from(strip.ux) - i128::from(width))?,
                IoSide::South => strip.uy = coord(i128::from(strip.ly) + i128::from(width))?,
                IoSide::North => strip.ly = coord(i128::from(strip.uy) - i128::from(width))?,
            }
            let nearby: Vec<_> = obstructions
                .iter()
                .filter(|(l, r)| l == &c.layer && !separated(strip, *r, spacing))
                .collect();
            checks = checks.saturating_add(count.saturating_mul(nearby.len()));
            if checks > 64_000_000 || slots.len().saturating_add(count) > 400_000 {
                return Err(budget("I/O obstruction work or slot limit"));
            }
            for i in 0..count {
                let r = at(c, side, first + step * i as i128, width)?;
                if nearby.iter().any(|(_, b)| !separated(r, *b, spacing)) {
                    continue;
                }
                slots.push(Slot {
                    side,
                    center: [r.lx + width / 2, r.ly + width / 2],
                });
            }
        }
        if slots.len() < names.len() {
            return Err(IoError::Capacity {
                requested: names.len(),
                capacity: slots.len() as u128,
            });
        }
        let mut order: Vec<_> = (0..names.len()).collect();
        order.sort_unstable_by_key(|&i| bit(&names[i]));
        // A small linear rank bias gives monotonically increasing bit order
        // among equal-cost choices. Its slope is at most 1/128 of wire cost.
        let mut ranks = vec![0i128; names.len()];
        for bus in order.chunk_by(|&a, &b| bit(&names[a]).0 == bit(&names[b]).0) {
            if bus.len() > 1 {
                for (j, &i) in bus.iter().enumerate() {
                    ranks[i] = 256 - 512 * j as i128 / (bus.len() - 1) as i128;
                }
            }
        }
        let die = self.horizontal.die;
        let assignment = matching(names.len(), slots.len(), |i, j| {
            let port = order[i];
            let slot = slots[j];
            let axis = usize::from(slot.side.vertical());
            let mid = [die.lx.midpoint(die.ux), die.ly.midpoint(die.uy)][axis];
            let wire = nets[port].map_or(0, |b| b.increment(slot.center));
            32768 * wire + ranks[port] * (i128::from(slot.center[axis]) - i128::from(mid))
        })?;
        let lists = [
            &mut plan.west,
            &mut plan.east,
            &mut plan.south,
            &mut plan.north,
        ];
        for (j, row) in assignment.into_iter().enumerate() {
            let Some(i) = row else { continue };
            let slot = slots[j];
            let name = &names[order[i]];
            lists[slot.side.index()].push(name.clone());
            plan.targets
                .insert(name.clone(), slot.center[usize::from(slot.side.vertical())]);
        }
        // Re-run the persisted-plan decoder. Reject any rounding or drift.
        for p in self.place(names, &plan, limits)? {
            let r = p.rect;
            let center = if p.side.vertical() {
                r.ly + (r.uy - r.ly) / 2
            } else {
                r.lx + (r.ux - r.lx) / 2
            };
            if center != plan.targets[&p.name] {
                return Err(invalid("I/O slot replay drift"));
            }
        }
        Ok(plan)
    }
}

/// Shortest augmenting paths with row/column duals. A dummy column starts
/// the tree. Slack values share an offset so only newly scanned rows touch
/// all columns. Up to 128 MiB of costs plus O(rows + columns) scratch.
fn matching(
    n: usize,
    m: usize,
    cost: impl Fn(usize, usize) -> i128,
) -> IoResult<Vec<Option<usize>>> {
    let count = n
        .checked_mul(m)
        .filter(|&v| v <= 16_777_216)
        .ok_or_else(|| budget("I/O assignment matrix"))?;
    let mut matrix = Vec::with_capacity(count);
    for i in 0..n {
        for j in 0..m {
            let v = cost(i, j);
            // Keep each dual update representable even on the longest path.
            if v.unsigned_abs() > i64::MAX as u128 / (8 * (n as u128 + 1)) {
                return Err(budget("I/O assignment coordinate range"));
            }
            matrix.push(v as i64);
        }
    }
    let mut owner = vec![None; m + 1];
    let mut dual = vec![0i64; m];
    let mut dist = vec![i64::MAX; m + 1];
    let mut parent = vec![0; m];
    let mut visited = vec![false; m + 1];
    let mut tree = Vec::with_capacity(n + 1);
    let mut work = 0u64;
    for root in 0..n {
        owner[m] = Some(root);
        dist.fill(i64::MAX);
        dist[m] = 0;
        tree.clear();
        let mut j = m;
        while let Some(i) = owner[j] {
            work += m as u64;
            if work > 1_000_000_000 {
                return Err(budget("I/O assignment relaxations"));
            }
            tree.push(j);
            visited[j] = true;
            let row = &matrix[i * m..(i + 1) * m];
            let offset = if j == m {
                0
            } else {
                dist[j] - row[j] + dual[j]
            };
            let mut best = m;
            let mut min = i64::MAX;
            for k in 0..m {
                if visited[k] {
                    continue;
                }
                let candidate = offset + row[k] - dual[k];
                if candidate < dist[k] {
                    dist[k] = candidate;
                    parent[k] = j;
                }
                if dist[k] < min || (dist[k] == min && owner[k].is_none() && owner[best].is_some())
                {
                    min = dist[k];
                    best = k;
                }
            }
            j = best;
        }
        for &k in &tree {
            visited[k] = false;
            if k != m {
                dual[k] += dist[k] - dist[j];
            }
        }
        while j != m {
            owner[j] = owner[parent[j]];
            j = parent[j];
        }
    }
    owner.pop();
    Ok(owner)
}

pub fn plan_nearest_io(
    names: &[String],
    points: &[[i64; 2]],
    x_track: Option<[i64; 2]>,
    y_track: Option<[i64; 2]>,
    config: &IoConstraints,
    limits: &IoLimits,
) -> IoResult<IoPlan> {
    let nets: Vec<_> = points.iter().map(|&p| Some(NetBounds::point(p))).collect();
    config
        .with_vertical(config)
        .assign(names, &nets, [x_track, y_track], &[], limits)
}

#[test]
fn matching_is_globally_minimal_including_negative_rank_bias() {
    for s in 0..100 {
        let cost = |i: usize, j: usize| ((i * 11 + j * 7 + s * i * j + s * 13) % 31) as i128 - 15;
        let got = matching(3, 5, cost).unwrap();
        let total: i128 = got
            .iter()
            .enumerate()
            .filter_map(|(j, &i)| i.map(|i| cost(i, j)))
            .sum();
        let mut best = i128::MAX;
        for a in 0..5 {
            for b in 0..5 {
                for c in 0..5 {
                    if a != b && a != c && b != c {
                        best = best.min(cost(0, a) + cost(1, b) + cost(2, c));
                    }
                }
            }
        }
        assert_eq!(total, best);
    }
}
