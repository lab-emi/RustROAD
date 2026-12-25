// SPDX-License-Identifier: Apache-2.0
//! Fixed routing windows. Only evaluation concurrency depends on the worker pool.
use super::*;

pub(super) type GBox = (usize, usize, usize, usize);
const BATCH: usize = 96;
const DEFERRED: usize = 128;
const SPECULATIVE_WINDOW: usize = 40;

pub(super) fn guide_box(cells: &Cells, guide: &[u32], pad: usize) -> GBox {
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for &c in guide {
        let (x, y) = cells.xy(c);
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    (
        x0.saturating_sub(pad),
        y0.saturating_sub(pad),
        x1.saturating_add(pad),
        y1.saturating_add(pad),
    )
}

#[derive(Default)]
pub(super) struct Window {
    pub batch: Vec<usize>,
    deferred: Vec<usize>,
    blocked: Vec<GBox>,
}

impl Window {
    /// Greedy independent set in queue order. A skipped box cannot block
    /// another candidate. The prefix of deferred nets stays in FIFO order.
    pub fn select(
        &mut self,
        pending: &mut VecDeque<usize>,
        bounds: impl Fn(usize) -> Option<GBox>,
    ) {
        self.batch.clear();
        self.blocked.clear();
        while let Some(&idx) = pending.front() {
            let Some(gb) = bounds(idx) else { break };
            pending.pop_front();
            if self
                .blocked
                .iter()
                .any(|b| gb.0 <= b.2 && b.0 <= gb.2 && gb.1 <= b.3 && b.1 <= gb.3)
            {
                self.deferred.push(idx);
                if self.deferred.len() >= DEFERRED {
                    break;
                }
            } else {
                self.blocked.push(gb);
                self.batch.push(idx);
                if self.batch.len() >= BATCH {
                    break;
                }
            }
        }
        for idx in self.deferred.drain(..).rev() {
            pending.push_front(idx);
        }
    }

    /// Dense, long guides share many cells but often use disjoint tracks.
    /// Retry the original prefix optimistically and check every commit.
    pub fn detail(
        &mut self,
        pending: &mut VecDeque<usize>,
        bounds: impl Fn(usize) -> Option<GBox>,
    ) -> bool {
        // Peek at a bounded prefix. If the independent set is small, keep
        // the original order, including interleaved deferred nets.
        let mut prefix = pending.iter().copied().take(BATCH + DEFERRED).collect();
        self.select(&mut prefix, &bounds);
        if self.batch.len() >= 24 {
            for _ in 0..self.batch.len() {
                pending.pop_front();
            }
            for (dst, src) in pending.iter_mut().zip(prefix) {
                *dst = src;
            }
            return false;
        }
        self.batch.clear();
        while self.batch.len() < SPECULATIVE_WINDOW {
            let Some(&idx) = pending.front() else { break };
            if bounds(idx).is_none() {
                break;
            }
            pending.pop_front();
            self.batch.push(idx);
        }
        true
    }
}

pub(super) type Evaluation = (RawOutcome, usize, usize);

/// Reuse bounded search storage per worker. Results and any error are consumed
/// in batch order, independently of work stealing and scheduling.
pub(super) fn evaluate(
    workers: &mut [DetailWorker],
    count: usize,
    run: impl Fn(&mut DetailWorker, usize) -> Result<Evaluation> + Sync,
) -> Result<Vec<Evaluation>> {
    let cursor = AtomicUsize::new(0);
    let active = workers.len().min(count);
    let chunks: Vec<_> = workers[..active]
        .par_iter_mut()
        .map(|worker| {
            let mut local = Vec::new();
            loop {
                let pos = cursor.fetch_add(1, Ordering::Relaxed);
                if pos >= count {
                    break;
                }
                local.push((pos, run(worker, pos)));
            }
            local
        })
        .collect();
    let mut results: Vec<_> = (0..count).map(|_| None).collect();
    for (pos, result) in chunks.into_iter().flatten() {
        results[pos] = Some(result);
    }
    results
        .into_iter()
        .map(|r| r.ok_or_else(|| invalid("missing parallel detail result"))?)
        .collect()
}

pub(super) fn charge(r: &mut Router<'_>, net: u32, work: usize, expansions: usize) -> Result<()> {
    r.spatial.work = r
        .spatial
        .work
        .checked_add(work)
        .filter(|&w| w <= r.limits.max_comparisons)
        .ok_or_else(|| budget("routing comparison limit"))?;
    r.expansions = r
        .expansions
        .checked_add(expansions)
        .filter(|&e| e <= r.limits.max_expansions)
        .ok_or_else(|| {
            budget(&format!(
                "routing expansion limit: total detailed, net {net}"
            ))
        })?;
    Ok(())
}

/// A proposed replacement is checked against the live index after its old
/// route is removed. Probe every wire and every cut/pad before indexing any
/// of them. A stale trial can thus never overwrite another accepted route.
pub(super) fn commit_clear(
    r: &mut Router<'_>,
    net: u32,
    raw: RawNetRoute,
) -> Result<Option<NetRoute>> {
    for &(layer, rect) in &raw.rects {
        if r.spatial.probe(layer, rect, net)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(index(r, net, raw)?))
}

fn index(r: &mut Router<'_>, net: u32, raw: RawNetRoute) -> Result<NetRoute> {
    let mut shapes = Vec::with_capacity(raw.rects.len());
    for (layer, rect) in raw.rects {
        shapes.push(r.spatial.add_routed(Blockage {
            layer,
            rect,
            net: Some(net),
        })?);
    }
    Ok(NetRoute {
        wires: raw.wires,
        vias: raw.vias,
        shapes,
    })
}

/// Try hard repairs before negotiation, then attempt atomic swaps with a
/// single owner on full routes. Collisions and unsuccessful searches keep
/// FIFO order for normal repair. Every proposed route is rechecked.
#[allow(clippy::too_many_arguments)]
pub(super) fn repair(
    r: &mut Router<'_>,
    queue: &mut VecDeque<u32>,
    workers: &mut [DetailWorker],
    groups: &mut BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    guides: &BTreeMap<u32, Vec<u32>>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained: &mut usize,
    detour: &mut DetourLedger,
    rips: &mut BTreeMap<u32, usize>,
    full_route: bool,
) -> Result<BTreeSet<u32>> {
    let mut exhausted = BTreeSet::new();
    if workers.is_empty()
        || queue.len() < 4
        || queue.len() > r.plan.max_repair_rounds
        || !r.close_expanded
        || !r.history.is_zero()
        || !r.notch_zones.is_empty()
        || !r.own_exclusions.is_empty()
    {
        return Ok(exhausted);
    }
    let mut pending: Vec<_> = queue
        .drain(..)
        .enumerate()
        .map(|(pos, net)| (pos, net, false))
        .collect();
    let mut unresolved = Vec::new();
    for _ in 0..3 {
        let mut retry = Vec::new();
        for chunk in pending.chunks(SPECULATIVE_WINDOW) {
            let trials = evaluate(workers, chunk.len(), |worker, pos| {
                let (_, net, wide) = chunk[pos];
                if groups[&net].len() > 64 {
                    return Ok((RawOutcome::Failed, 0, 0));
                }
                r.route_net_hard_readonly(
                    worker,
                    r.spatial.work,
                    r.expansions,
                    net,
                    &groups[&net],
                    plans,
                    &guides[&net],
                    Trial::Repair { wide },
                )
            })?;
            for (&(pos, net, wide), (result, work, exp)) in chunk.iter().zip(trials) {
                charge(r, net, work, exp)?;
                match result {
                    RawOutcome::Routed(raw) => {
                        let Some(route) = commit_clear(r, net, raw)? else {
                            retry.push((pos, net, wide));
                            continue;
                        };
                        if detour.admits(net, &route) {
                            retain_route(routed, retained, net, route, r.limits.max_segments)?;
                            continue;
                        }
                        discard_route(r, route)?;
                    }
                    RawOutcome::Limited { swap_first_two } if !wide => {
                        if swap_first_two && let Some(group) = groups.get_mut(&net) {
                            group.swap(0, 1);
                        }
                        retry.push((pos, net, true));
                        continue;
                    }
                    RawOutcome::Limited { .. } => {
                        exhausted.insert(net);
                    }
                    RawOutcome::Failed
                        if groups[&net].len() <= 64 && r.plan.single_owner_repair.is_none() =>
                    {
                        exhausted.insert(net);
                    }
                    _ => {}
                }
                unresolved.push((pos, net));
            }
        }
        pending = retry;
        if pending.is_empty() {
            break;
        }
    }
    unresolved.extend(pending.into_iter().map(|(pos, net, _)| (pos, net)));
    unresolved.sort_unstable();
    if full_route {
        reconnect_pairs(
            r,
            &mut unresolved,
            workers,
            groups,
            plans,
            guides,
            routed,
            retained,
            detour,
            rips,
        )?;
        exhausted.retain(|net| !routed.contains_key(net));
    }
    queue.extend(unresolved.into_iter().map(|(_, net)| net));
    Ok(exhausted)
}

/// A single-owner trial may cross routed metal. The primary proposal is
/// checked against the live index and reserved *alongside* the owner's old
/// route. Other replacements therefore see both. No net is ripped up unless
/// both sides can be connected, and a rollback only drops the reservation.
#[allow(clippy::too_many_arguments)]
fn reconnect_pairs(
    r: &mut Router<'_>,
    unresolved: &mut Vec<(usize, u32)>,
    workers: &mut [DetailWorker],
    groups: &BTreeMap<u32, Vec<&Terminal>>,
    plans: &HashMap<u32, Plan>,
    guides: &BTreeMap<u32, Vec<u32>>,
    routed: &mut BTreeMap<u32, NetRoute>,
    retained: &mut usize,
    detour: &mut DetourLedger,
    rips: &mut BTreeMap<u32, usize>,
) -> Result<()> {
    let Some(limit) = r.limits.eager_repair_expansions else {
        return Ok(());
    };
    if r.plan.single_owner_repair.is_some()
        || r.plan.max_ripups_per_net == 0
        || unresolved.len() < 4
    {
        return Ok(());
    }
    let margin = r.plan.expand_margin.saturating_mul(2);
    let mut resolved = BTreeSet::new();
    for chunk in unresolved.chunks(SPECULATIVE_WINDOW) {
        let proposals = evaluate(workers, chunk.len(), |worker, pos| {
            let net = chunk[pos].1;
            if groups[&net].len() > 64 {
                return Ok((RawOutcome::Failed, 0, 0));
            }
            worker.spatial_scratch.displace = true;
            let trial = r.route_net_hard_readonly(
                worker,
                r.spatial.work,
                r.expansions,
                net,
                &groups[&net],
                plans,
                &guides[&net],
                Trial::Pair,
            );
            worker.spatial_scratch.displace = false;
            trial
        })?;
        let mut pairs = Vec::new();
        let mut reserved = BTreeSet::new();
        let mut victims = Vec::new();
        'next: for (&(_, net), (proposal, work, exp)) in chunk.iter().zip(proposals) {
            charge(r, net, work, exp)?;
            let RawOutcome::Routed(raw) = proposal else {
                continue;
            };
            let mut owner = None;
            for &(layer, rect) in &raw.rects {
                if r.spatial
                    .probe_soft_into(layer, rect, net, &mut victims)?
                    .is_none()
                {
                    continue 'next;
                }
                for &v in &victims {
                    if owner.is_some_and(|o| o != v)
                        || !routed.contains_key(&v)
                        || rips.contains_key(&v)
                        || reserved.contains(&v)
                        || groups[&v].len() > 64
                        || groups[&v].iter().any(|t| plans[&t.pin].prior_backed)
                    {
                        continue 'next;
                    }
                    owner = Some(v);
                }
            }
            let route = index(r, net, raw)?;
            if let Some(v) = owner {
                reserved.insert(v);
                pairs.push((net, v, route));
            } else {
                detour.record(net, &route);
                retain_route(routed, retained, net, route, r.limits.max_segments)?;
                resolved.insert(net);
            }
        }
        let replacements = evaluate(workers, pairs.len(), |worker, pos| {
            let v = pairs[pos].1;
            worker
                .spatial_scratch
                .hidden
                .extend(routed[&v].shapes.iter().copied());
            let trial = r.route_net_hard_readonly(
                worker,
                r.spatial.work,
                r.expansions,
                v,
                &groups[&v],
                plans,
                &guides[&v],
                Trial::Replacement {
                    per_pin: r.limits.eager_repair_search_expansions,
                    margin,
                    limit,
                    area: r.area_level,
                },
            );
            worker.spatial_scratch.hidden.clear();
            trial
        })?;
        for ((net, v, route), (result, work, exp)) in pairs.into_iter().zip(replacements) {
            charge(r, v, work, exp)?;
            if let RawOutcome::Routed(raw) = result {
                for &id in &routed[&v].shapes {
                    r.spatial.remove(id);
                }
                if let Some(other) = commit_clear(r, v, raw)? {
                    if detour.admits(v, &other) {
                        detour.record(net, &route);
                        retain_route(routed, retained, v, other, r.limits.max_segments)?;
                        retain_route(routed, retained, net, route, r.limits.max_segments)?;
                        rips.insert(v, 1);
                        resolved.insert(net);
                        continue;
                    }
                    discard_route(r, other)?;
                }
                for &id in &routed[&v].shapes {
                    r.spatial.restore(id)?;
                }
            }
            discard_route(r, route)?;
        }
    }
    unresolved.retain(|&(_, net)| !resolved.contains(&net));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_guide_does_not_block_previously_disjoint_nets() {
        let boxes = [(0, 0, 2, 2), (1, 1, 6, 6), (5, 5, 7, 7), (0, 0, 1, 1)];
        let mut pending = (0..4).collect();
        let mut window = Window::default();
        window.select(&mut pending, |i| Some(boxes[i]));
        assert_eq!(window.batch, [0, 2]);
        assert_eq!(pending, [1, 3]);
    }

    #[test]
    fn fixed_windows_preserve_the_prefix_and_every_index() {
        let schedule = |threads| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    let mut queue = (0..501).collect::<VecDeque<usize>>();
                    let mut batches = Vec::new();
                    let mut win = Window::default();
                    while !queue.is_empty() {
                        let speculative = win.detail(&mut queue, |i| Some((i % 37, 0, i % 37, 0)));
                        assert!(!win.batch.is_empty());
                        batches.push((speculative, win.batch.clone()));
                    }
                    batches
                })
        };
        let result = schedule(1);
        assert_eq!(result, schedule(4));
        assert_eq!(result, schedule(12));
        let mut all: Vec<_> = result.into_iter().flat_map(|(_, batch)| batch).collect();
        all.sort_unstable();
        assert_eq!(all, (0..501).collect::<Vec<_>>());
    }
}
