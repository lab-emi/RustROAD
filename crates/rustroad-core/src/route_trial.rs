// SPDX-License-Identifier: Apache-2.0
//! Immutable routing trials with worker-local geometry.
use super::*;

pub(super) enum Trial {
    Initial(Option<usize>),
    Pair,
    Repair {
        wide: bool,
    },
    Replacement {
        per_pin: Option<usize>,
        margin: usize,
        limit: usize,
        area: u8,
    },
}

impl Router<'_> {
    /// Search against a frozen index. Local shapes accumulated on each
    /// Steiner branch are visible only to this trial. Strict rule repair with
    /// notch zones or explicit exclusion regions uses the serial router.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn route_net_hard_readonly(
        &self,
        worker: &mut DetailWorker,
        base_work: usize,
        base_exp: usize,
        net: u32,
        terminals: &[&Terminal],
        plans: &HashMap<u32, Plan>,
        guide: &[u32],
        trial: Trial,
    ) -> Result<(RawOutcome, usize, usize)> {
        let mut work = base_work;
        let mut exp_delta = 0usize;
        let mut terms: Vec<&Terminal> = terminals.to_vec();
        let mut swapped = false;
        let mut last_outcome = RawOutcome::Failed;

        let mut heuristic_weight = match self.plan.qor.as_ref() {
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
        let mut pin_limit = self
            .limits
            .max_hard_search_expansions
            .unwrap_or(self.limits.max_search_expansions);
        let mut net_limit = usize::MAX;
        let mut area_level = self.area_level;
        let mut attempts = [None, Some(self.plan.expand_margin)].into_iter();
        match trial {
            Trial::Initial(cap) => {
                if self.close_expanded
                    && let Some(n) = cap
                {
                    pin_limit = n;
                }
            }
            Trial::Pair => {
                heuristic_weight = self.detail_weight(true);
                pin_limit = self
                    .limits
                    .scouts
                    .as_ref()
                    .map_or(SOFT_SCOUT_EXPANSIONS, |s| s.soft_expansions)
                    .min(pin_limit);
                attempts = [Some(self.plan.expand_margin.saturating_mul(2)), None].into_iter();
                attempts.next_back();
            }
            Trial::Repair { wide } => {
                attempts.next();
                if wide {
                    attempts = [None, Some(self.plan.expand_margin.saturating_mul(2))].into_iter();
                    attempts.next();
                    pin_limit = self
                        .limits
                        .scouts
                        .as_ref()
                        .map_or(25_000, |s| s.wide_hard_expansions)
                        .min(self.limits.max_search_expansions);
                }
            }
            Trial::Replacement {
                per_pin,
                margin,
                limit,
                area,
            } => {
                attempts = [Some(margin), None].into_iter();
                attempts.next_back();
                pin_limit = per_pin
                    .unwrap_or(pin_limit)
                    .min(self.limits.max_search_expansions);
                net_limit = limit;
                area_level = area;
            }
        }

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

        for expand_by in attempts {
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

                let (start_layer, start_point) = self.graph.point(start);
                let (initial_distance, junction) = target.connection(
                    self.graph.slot[&start_layer],
                    start_point,
                    &self.target_costs,
                    &mut work,
                    self.limits.max_comparisons,
                )?;
                let corridor = (expand_by.is_none() && self.close_expanded && terms.len() > 2)
                    .then(|| BranchCorridor::new(&self.cells, start_point, junction));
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
                        initial_distance.saturating_mul(heuristic_weight),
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
                    if search >= pin_limit || exp_delta >= net_limit {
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
                        let pw = self.graph.target_neighbors(id, junction, &mut worker.nbuf);
                        work = work
                            .checked_add(pw)
                            .filter(|&n| n <= self.limits.max_comparisons)
                            .ok_or_else(|| budget("target projection work"))?;
                    }
                    let mut escape_stack = false;
                    let no_stack = area_level > 0 && !self.stack_ok[layer as usize] && {
                        let need = self.min_run[layer as usize];
                        let mut run = 0u64;
                        let mut cur = id;
                        let mut steps = 0usize;
                        loop {
                            if cur == start {
                                escape_stack = start_via && !start_pad_ok && run < need;
                                break area_level > 1 && escape_stack;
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
                        let (next_slot, nt, ns) = self.graph.locate(next);
                        let nl = self.graph.layers[next_slot].layer;
                        let q = self.graph.xy(next_slot, nt, ns);
                        if !self.plan.allows_routing_layer(nl) {
                            continue;
                        }
                        let mut next_distance = None;
                        if matches!(mv, Move::Along) && id.abs_diff(next) > 1 {
                            if let Some(current) = interior_distance {
                                let remaining = target.distance(
                                    next_slot,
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
                        let to_cell = self.cells.of(q);
                        let outside = worker.gmark[to_cell as usize] != worker.gepoch
                            || corridor.is_some_and(|c| !c.contains(&self.cells, to_cell));
                        let joins = outside && tree.contains(&next);
                        if outside && !joins {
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
                                if (worker.gmark[cell as usize] != worker.gepoch
                                    || corridor.is_some_and(|c| !c.contains(&self.cells, cell)))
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
                        if !self.history.is_zero() {
                            let (lo, hi) = if next > id {
                                (id + 1, next)
                            } else {
                                (next, id - 1)
                            };
                            let (sum, charged) = if jump == 1 {
                                (u64::from(self.history.get(next)), 1)
                            } else {
                                self.history.range_sum(lo, hi)
                            };
                            work = work
                                .checked_add(charged)
                                .filter(|&w| w <= self.limits.max_comparisons)
                                .ok_or_else(|| budget("routing macro-move work"))?;
                            step = step.saturating_add(sum.saturating_mul(via_cost / 2));
                        }
                        let base = cost.saturating_add(step);
                        if previous_cost.is_some_and(|old| old <= base) {
                            continue;
                        }
                        worker.spatial_scratch.crossed = false;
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
                        let penalty = if worker.spatial_scratch.crossed {
                            via_cost.saturating_mul(4 * SINGLE_OWNER_VIAS)
                        } else {
                            0
                        };
                        let nc = base.saturating_add(extra).saturating_add(penalty);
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
                                next_slot,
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

/// Intersect the one-GCell global guide with this branch's endpoints plus
/// one GCell on either side. Widening removes this constraint entirely.
/// Both endpoints and intervening cells of every macro move are checked.
#[derive(Clone, Copy)]
struct BranchCorridor {
    x: [usize; 2],
    y: [usize; 2],
}
impl BranchCorridor {
    fn new(cells: &Cells, a: [i64; 2], b: [i64; 2]) -> Self {
        let (ax, ay) = cells.xy(cells.of(a));
        let (bx, by) = cells.xy(cells.of(b));
        let span = |a: usize, b: usize| [a.min(b).saturating_sub(1), a.max(b) + 1];
        Self {
            x: span(ax, bx),
            y: span(ay, by),
        }
    }
    fn contains(self, cells: &Cells, id: u32) -> bool {
        let (x, y) = cells.xy(id);
        (self.x[0]..=self.x[1]).contains(&x) && (self.y[0]..=self.y[1]).contains(&y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn branch_margin_and_progressive_widening_include_detours() {
        let cells = Cells {
            lx: 0,
            ly: 0,
            g: 10,
            nx: 12,
            ny: 12,
        };
        let source = [31, 31];
        let goal = [81, 31];
        let corridor = BranchCorridor::new(&cells, source, goal);
        assert!(corridor.contains(&cells, cells.of([51, 41])));
        let detour = cells.of([51, 51]);
        assert!(!corridor.contains(&cells, detour));
        let guide = (3..=8).map(|x| cells.of([10 * x, 30])).collect::<Vec<_>>();
        let mut worker = DetailWorker::new(1024, 64, 64, cells.len());
        worker.mark_region(&cells, &guide, None);
        assert_ne!(worker.gmark[detour as usize], worker.gepoch);
        worker.mark_region_corridor(&cells, &guide, 2);
        assert_eq!(worker.gmark[detour as usize], worker.gepoch);
    }
}
