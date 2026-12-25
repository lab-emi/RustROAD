// SPDX-License-Identifier: Apache-2.0
//! Legal interval moves and real-pin horizontal reflection.
use super::*;

#[derive(Clone, Copy)]
struct Swap {
    gain: u64,
    row: usize,
    index: usize,
    other: usize,
    to: [i64; 2],
    back: [i64; 2],
}

/// Bounded HPWL-driven detailed placement on legal positions. With
/// `anchor` (cell-centre targets), a gap move must end within the move
/// window of the cell's own target or closer to it than its current place.
pub(super) fn detailed(
    problem: &PlaceProblem,
    pos: &mut [[i64; 2]],
    passes: usize,
    max_net_pins: usize,
    anchor: Option<&[[f64; 2]]>,
    work: &mut Work,
) -> Result<()> {
    improve(problem, pos, passes, max_net_pins, anchor, work, None)
}

type Access<'a> = dyn FnMut(usize, [i64; 2]) -> Result<bool> + 'a;

fn improve(
    problem: &PlaceProblem,
    pos: &mut [[i64; 2]],
    passes: usize,
    max_net_pins: usize,
    anchor: Option<&[[f64; 2]]>,
    work: &mut Work,
    mut guard: Option<&mut Access<'_>>,
) -> Result<()> {
    if passes == 0 {
        return Ok(());
    }
    let physical = guard.is_some();
    let mut allowed = |cell: usize, p: [i64; 2]| -> Result<bool> {
        match guard.as_mut() {
            Some(check) => check(cell, p),
            None => Ok(true),
        }
    };
    let n = pos.len();
    let mut nets_of: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (k, net) in problem.nets.iter().enumerate() {
        work.add(1)?;
        if net.len() < 2 || net.len() > max_net_pins {
            continue;
        }
        work.add(net.len() as u64)?;
        for p in net {
            if let PinRef::Cell(c) = p {
                let v = &mut nets_of[*c as usize];
                if v.last() != Some(&(k as u32)) {
                    v.push(k as u32);
                }
            }
        }
    }
    // Weighted (milli-unit) HPWL; with no weights every net counts 1000x,
    // which orders moves exactly like the unweighted sum.
    let mut shared = Vec::new();
    let mut cost = |pos: &[[i64; 2]], cells: &[usize], work: &mut Work| -> Result<u64> {
        let ks = if let [cell] = cells {
            &nets_of[*cell]
        } else {
            shared.clear();
            for &cell in cells {
                shared.extend_from_slice(&nets_of[cell]);
            }
            shared.sort_unstable();
            shared.dedup();
            &shared
        };
        let mut total = 0u64;
        for &k in ks {
            work.add(problem.nets[k as usize].len() as u64)?;
            total = total.saturating_add(
                problem
                    .net_hpwl(k as usize, pos)
                    .saturating_mul(u64::from(problem.weight(k as usize))),
            );
        }
        Ok(total)
    };
    let gap = problem.gap;
    for _ in 0..passes {
        let mut improved = false;
        // Occupancy per interval: sorted (x, width, cell).
        let mut occ: Vec<Vec<(i64, i64, usize)>> = vec![Vec::new(); problem.intervals.len()];
        let find = |p: [i64; 2]| -> Option<usize> {
            let i = problem
                .intervals
                .partition_point(|v| (v.y, v.lx) <= (p[1], p[0]));
            (i > 0 && problem.intervals[i - 1].y == p[1] && problem.intervals[i - 1].ux > p[0])
                .then(|| i - 1)
        };
        for (c, p) in pos.iter().enumerate() {
            let i = find(*p).ok_or_else(|| invalid("legal cell outside intervals"))?;
            occ[i].push((p[0], problem.widths[c], c));
        }
        for v in &mut occ {
            v.sort_unstable();
        }
        // Swap neighbours, allowing unequal widths on guarded unseeded rows,
        // then reorder adjacent three-cell
        // windows (including unequal widths) for exact local HPWL reduction.
        for v in occ.iter_mut() {
            for j in 1..v.len() {
                work.add(4)?;
                let (a, b) = (v[j - 1].2, v[j].2);
                if (!physical || anchor.is_some()) && problem.widths[a] != problem.widths[b] {
                    continue;
                }
                let before = cost(pos, &[a, b], work)?;
                let (pa, pb) = (pos[a], pos[b]);
                // Keep both outside edges and the original inter-cell gap.
                pos[a] = [pb[0] + problem.widths[b] - problem.widths[a], pb[1]];
                pos[b] = pa;
                if cost(pos, &[a, b], work)? < before && allowed(a, pos[a])? && allowed(b, pos[b])?
                {
                    v[j - 1] = (pos[b][0], problem.widths[b], b);
                    v[j] = (pos[a][0], problem.widths[a], a);
                    improved = true;
                } else {
                    pos[a] = pa;
                    pos[b] = pb;
                }
            }
            if anchor.is_none() && v.len() >= 3 {
                for j in 2..v.len() {
                    let (a, b, c) = (v[j - 2].2, v[j - 1].2, v[j].2);
                    let x0 = v[j - 2].0;
                    let right_edge = v[j].0 + v[j].1;
                    let packed =
                        problem.widths[a] + problem.widths[b] + problem.widths[c] + 2 * gap;
                    if x0 + packed > right_edge {
                        continue;
                    }
                    // Only permute nearly adjacent triples and preserve all
                    // existing inter-cell whitespace so pin congestion is never
                    // artificially clumped.
                    let extra = right_edge - (x0 + packed);
                    if extra > 2 * problem.row_height {
                        continue;
                    }
                    let pad1 = (extra / 2).div_euclid(problem.site) * problem.site;
                    let pad2 = extra - pad1;
                    work.add(12)?;
                    let y = pos[a][1];
                    let orig = [pos[a], pos[b], pos[c]];
                    let orig_items = [v[j - 2], v[j - 1], v[j]];
                    let mut best_cost = cost(pos, &[a, b, c], work)?;
                    let mut best_perm: Option<[usize; 3]> = None;
                    let perms = [[a, c, b], [b, a, c], [b, c, a], [c, a, b], [c, b, a]];
                    for perm in perms {
                        let x1 = x0 + problem.widths[perm[0]] + gap + pad1;
                        let x2 = x1 + problem.widths[perm[1]] + gap + pad2;
                        pos[perm[0]] = [x0, y];
                        pos[perm[1]] = [x1, y];
                        pos[perm[2]] = [x2, y];
                        let cand = cost(pos, &perm, work)?;
                        if cand < best_cost
                            && allowed(a, pos[a])?
                            && allowed(b, pos[b])?
                            && allowed(c, pos[c])?
                        {
                            best_cost = cand;
                            best_perm = Some(perm);
                        }
                    }
                    if let Some(perm) = best_perm {
                        let x1 = x0 + problem.widths[perm[0]] + gap + pad1;
                        let x2 = x1 + problem.widths[perm[1]] + gap + pad2;
                        pos[perm[0]] = [x0, y];
                        pos[perm[1]] = [x1, y];
                        pos[perm[2]] = [x2, y];
                        v[j - 2] = (x0, problem.widths[perm[0]], perm[0]);
                        v[j - 1] = (x1, problem.widths[perm[1]], perm[1]);
                        v[j] = (x2, problem.widths[perm[2]], perm[2]);
                        improved = true;
                    } else {
                        pos[a] = orig[0];
                        pos[b] = orig[1];
                        pos[c] = orig[2];
                        v[j - 2] = orig_items[0];
                        v[j - 1] = orig_items[1];
                        v[j] = orig_items[2];
                    }
                }
            }
        }
        // 2. Move a cell to a free gap or swap with an equal-width cell inside
        // its optimal HPWL median window.
        for c in 0..n {
            work.add(nets_of[c].len() as u64 + 1)?;
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for &k in &nets_of[c] {
                work.add(problem.nets[k as usize].len() as u64)?;
                let (mut x0, mut x1, mut y0, mut y1) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
                let k = k as usize;
                let (mut own_lo, mut own_hi) = ([i64::MAX; 2], [i64::MIN; 2]);
                for (j, p) in problem.nets[k].iter().enumerate() {
                    if *p == PinRef::Cell(c as u32) {
                        let off = problem.offset_at(k, j, pos[c][1]);
                        for d in 0..2 {
                            own_lo[d] = own_lo[d].min(off[d]);
                            own_hi[d] = own_hi[d].max(off[d]);
                        }
                        continue;
                    }
                    let [x, y] = problem.pin_at(k, j, pos);
                    x0 = x0.min(x);
                    x1 = x1.max(x);
                    y0 = y0.min(y);
                    y1 = y1.max(y);
                }
                if x0 <= x1 {
                    xs.extend([x0.saturating_sub(own_lo[0]), x1.saturating_sub(own_hi[0])]);
                    ys.extend([y0.saturating_sub(own_lo[1]), y1.saturating_sub(own_hi[1])]);
                }
            }
            if xs.is_empty() {
                continue;
            }
            xs.sort_unstable();
            ys.sort_unstable();
            let (mx, my) = (xs[xs.len() / 2], ys[ys.len() / 2]);
            let w = problem.widths[c];
            let cur = find(pos[c]).unwrap();
            // Best action ranked by strictly positive weighted-HPWL reduction `gain`.
            let mut best_gap: Option<(u64, usize, i64)> = None;
            let mut best_swap: Option<Swap> = None;
            let mut swap_probes = 0usize;
            let before = cost(pos, &[c], work)?;
            let height = i128::from(problem.row_height);
            // How far a cell centre lies outside the move window of the
            // cell's own target (0 inside; always 0 without an anchor).
            let away = |at: [i64; 2]| -> i128 {
                anchor.map_or(0, |a| {
                    let dx = (at[0] as f64 - a[c][0]).abs() as i128;
                    let dy = (at[1] as f64 - a[c][1]).abs() as i128;
                    (dx - 8 * height).max(0) + (dy - 2 * height).max(0)
                })
            };
            let centre = |p: [i64; 2]| [p[0] + w / 2, p[1] + problem.row_height / 2];
            let now_away = away(centre(pos[c]));
            let (mx, my) = match anchor {
                Some(a) => {
                    let (ax, ay) = (a[c][0] as i64, a[c][1] as i64);
                    let (hx, hy) = (8 * problem.row_height, 2 * problem.row_height);
                    (mx.clamp(ax - hx, ax + hx), my.clamp(ay - hy, ay + hy))
                }
                None => (mx, my),
            };
            let low_y = i128::from(my) - 2 * height;
            let high_y = i128::from(my) + 2 * height;
            let low_x = i128::from(mx) - 8 * height;
            let high_x = i128::from(mx) + 8 * height;
            let first = problem
                .intervals
                .partition_point(|v| i128::from(v.y) + height / 2 < low_y);
            let end = problem
                .intervals
                .partition_point(|v| i128::from(v.y) + height / 2 <= high_y);
            let mut row_start = first;
            while row_start < end {
                let row_y = problem.intervals[row_start].y;
                let row_end =
                    row_start + problem.intervals[row_start..end].partition_point(|v| v.y == row_y);
                let row = &problem.intervals[row_start..row_end];
                let x_start = row.partition_point(|v| i128::from(v.ux) < low_x);
                let x_end = row.partition_point(|v| i128::from(v.lx) <= high_x);
                let first_interval = row_start + x_start;
                for (relative, items) in occ[first_interval..row_start + x_end].iter().enumerate() {
                    let i = first_interval + relative;
                    let v = &problem.intervals[i];
                    // A full-width row is one interval. Restrict its gaps as
                    // well as its interval to the existing local x window.
                    let first = items.partition_point(|e| i128::from(e.0) < low_x);
                    let last = items
                        .partition_point(|e| i128::from(e.0) <= high_x)
                        .saturating_add(1)
                        .min(items.len() + 1);
                    work.add((last - first) as u64 + 1)?;
                    let mut left = if first == 0 {
                        v.lx
                    } else if items[first - 1].2 == c {
                        items[first - 1].0
                    } else {
                        items[first - 1].0 + items[first - 1].1 + gap
                    };
                    for k in first..last {
                        let right = if k < items.len() { items[k].0 } else { v.ux };
                        // Free gap [left, right) (own cell counts as free).
                        let (gl, gr) = (left, right);
                        if k < items.len() && items[k].2 == c {
                            left = left.max(items[k].0); // keep scanning past self
                            continue;
                        }
                        let room_end = if k < items.len() { gr - gap } else { gr };
                        if room_end - gl >= w
                            && i128::from(gl) <= high_x
                            && i128::from(room_end) >= low_x
                        {
                            let want = mx - w / 2;
                            let x = gl
                                + (((want - gl).clamp(0, room_end - w - gl)) / problem.site)
                                    * problem.site;
                            if x >= gl
                                && x + w <= room_end
                                && (away(centre([x, v.y])) == 0
                                    || away(centre([x, v.y])) < now_away)
                            {
                                let old = pos[c];
                                pos[c] = [x, v.y];
                                let after = cost(pos, &[c], work)?;
                                pos[c] = old;
                                if after < before {
                                    let gain = before - after;
                                    if best_gap.is_none_or(|b| gain > b.0) && allowed(c, [x, v.y])?
                                    {
                                        best_gap = Some((gain, i, x));
                                    }
                                }
                            }
                        }
                        if k < items.len() {
                            left = items[k].0 + items[k].1 + gap;
                        }
                        // Alternate rows can also absorb unequal widths if both vacancies fit.
                        if anchor.is_none()
                            && swap_probes < 12
                            && k < items.len()
                            && (items[k].1 == w || (physical && v.y != pos[c][1]))
                            && items[k].2 != c
                        {
                            let other = items[k].2;
                            swap_probes += 1;
                            let pair_before = cost(pos, &[c, other], work)?;
                            let (pc, po) = (pos[c], pos[other]);
                            let mut to = po;
                            let mut back = pc;
                            if items[k].1 != w {
                                let own = &occ[cur];
                                let at = own.partition_point(|e| e.0 < pc[0]);
                                let fit = |row: &[(i64, i64, usize)],
                                           i: usize,
                                           iv: &Interval,
                                           width: i64|
                                 -> Option<i64> {
                                    let left = if i == 0 {
                                        iv.lx
                                    } else {
                                        row[i - 1].0 + row[i - 1].1 + gap
                                    };
                                    let right = row.get(i + 1).map_or(iv.ux, |e| e.0 - gap);
                                    if right - left < width {
                                        return None;
                                    }
                                    let want = row[i].0
                                        + ((row[i].1 - width) / 2).div_euclid(problem.site)
                                            * problem.site;
                                    Some(want.clamp(left, right - width))
                                };
                                let Some(new) = fit(items, k, v, w) else {
                                    continue;
                                };
                                let Some(old) = fit(own, at, &problem.intervals[cur], items[k].1)
                                else {
                                    continue;
                                };
                                to[0] = new;
                                back[0] = old;
                            }
                            pos[c] = to;
                            pos[other] = back;
                            let pair_after = cost(pos, &[c, other], work)?;
                            pos[c] = pc;
                            pos[other] = po;
                            if pair_after < pair_before {
                                let gain = pair_before - pair_after;
                                if best_swap.is_none_or(|b| gain > b.gain)
                                    && allowed(c, to)?
                                    && allowed(other, back)?
                                {
                                    best_swap = Some(Swap {
                                        gain,
                                        row: i,
                                        index: k,
                                        other,
                                        to,
                                        back,
                                    });
                                }
                            }
                        }
                    }
                }
                row_start = row_end;
            }
            let gap_gain = best_gap.map_or(0, |b| b.0);
            let swap_gain = best_swap.map_or(0, |b| b.gain);
            if gap_gain > 0 && gap_gain >= swap_gain {
                let (_, i, x) = best_gap.unwrap();
                occ[cur].retain(|e| e.2 != c);
                pos[c] = [x, problem.intervals[i].y];
                let at = occ[i].partition_point(|e| e.0 < x);
                occ[i].insert(at, (x, w, c));
                improved = true;
            } else if swap_gain > 0 {
                let Swap {
                    row,
                    index,
                    other,
                    to,
                    back,
                    ..
                } = best_swap.unwrap();
                let own = occ[cur].partition_point(|e| e.0 < pos[c][0]);
                pos[c] = to;
                pos[other] = back;
                occ[row][index] = (to[0], w, c);
                occ[cur][own] = (back[0], problem.widths[other], other);
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    Ok(())
}

/// Initial reflection flags and master permissions supplied by the physical
/// adapter. The caller retains the final flags for DEF, extraction and ECO.
pub struct DetailOptions<'a> {
    pub mirrored: &'a mut [bool],
    pub symmetry_y: &'a [bool],
    pub anchors: Option<&'a [[f64; 2]]>,
    pub max_net_pins: usize,
    pub passes: usize,
    pub max_work: u64,
}

/// Apply guarded moves to a legal solution. Offsets in the problem are always
/// in the current horizontal frame; vertical polarity follows the actual row.
pub fn physical_detail(
    problem: &mut PlaceProblem,
    pos: &mut [[i64; 2]],
    options: DetailOptions<'_>,
    mut accessible: impl FnMut(usize, [i64; 2], bool) -> Result<bool>,
) -> Result<u64> {
    let DetailOptions {
        mirrored,
        symmetry_y,
        anchors,
        max_net_pins,
        passes,
        max_work,
    } = options;
    let n = problem.widths.len();
    if pos.len() != n
        || mirrored.len() != n
        || symmetry_y.len() != n
        || anchors.is_some_and(|a| a.len() != n)
        || passes > 100
    {
        return Err(invalid("physical detail dimensions"));
    }
    validate(problem, &PlaceConfig::default(), &PlaceLimits::default())?;
    check_legal(problem, pos)?;
    let mut work = Work {
        held: 0,
        used: 0,
        max: max_work,
    };
    let mut guard = |c: usize, at| accessible(c, at, mirrored[c]);
    improve(
        problem,
        pos,
        passes,
        max_net_pins,
        anchors,
        &mut work,
        Some(&mut guard),
    )?;
    if anchors.is_some() || n == 0 {
        return check_legal(problem, pos).map(|()| work.used);
    }
    let mut pins = vec![Vec::<(usize, usize)>::new(); n];
    for (k, net) in problem.nets.iter().enumerate() {
        work.add(net.len() as u64 + 1)?;
        for (j, pin) in net.iter().enumerate() {
            if let PinRef::Cell(c) = pin {
                pins[*c as usize].push((k, j));
            }
        }
    }
    independent(problem, pos, &pins, max_net_pins, &mut work, &mut guard)?;
    if !problem.geometry.offsets.is_empty() {
        mirror(
            problem,
            pos,
            &pins,
            symmetry_y,
            mirrored,
            &mut work,
            &mut accessible,
        )?;
    }
    check_legal(problem, pos)?;
    Ok(work.used)
}

type Incidence = Vec<(usize, usize)>;

fn incident_cost(
    p: &PlaceProblem,
    pos: &[[i64; 2]],
    pins: &Incidence,
    limit: usize,
    work: &mut Work,
) -> Result<(u128, u128)> {
    let mut prev = None;
    let mut cost = (0u128, 0u128);
    for &(k, _) in pins {
        if prev == Some(k) || p.nets[k].len() > limit {
            continue;
        }
        prev = Some(k);
        work.add(p.nets[k].len() as u64)?;
        let d = u128::from(p.net_hpwl(k, pos));
        cost.0 += d;
        cost.1 += d * u128::from(p.weight(k));
    }
    Ok(cost)
}

// Disjoint equal-width sites in local x stripes. For each independent
// triple no modeled net touches two members, so the three-by-three linear
// assignment is exactly the joint HPWL objective. No occupancy rebuild.
fn independent(
    p: &PlaceProblem,
    pos: &mut [[i64; 2]],
    pins: &[Incidence],
    limit: usize,
    work: &mut Work,
    allowed: &mut Access<'_>,
) -> Result<()> {
    let mut ids: Vec<_> = (0..pos.len()).collect();
    let stripe = p.row_height.saturating_mul(2);
    ids.sort_unstable_by_key(|&c| {
        (
            p.widths[c],
            pos[c][0].div_euclid(stripe),
            pos[c][1],
            pos[c][0],
            c,
        )
    });
    let mut last = vec![0usize; p.nets.len()];
    let mut epoch = 1;
    let mut group = Vec::with_capacity(3);
    for c in ids {
        if group.first().is_some_and(|&a| p.widths[a] != p.widths[c]) {
            group.clear();
            epoch += 1;
        }
        if pins[c]
            .iter()
            .any(|&(k, _)| p.nets[k].len() <= limit && last[k] == epoch)
        {
            continue;
        }
        for &(k, _) in &pins[c] {
            last[k] = epoch;
        }
        group.push(c);
        if group.len() != 3 {
            continue;
        }
        let cells = [group[0], group[1], group[2]];
        let original = cells.map(|i| pos[i]);
        let mut matrix = [[0u128; 3]; 3];
        for (i, &id) in cells.iter().enumerate() {
            for (j, &site) in original.iter().enumerate() {
                pos[id] = site;
                matrix[i][j] = incident_cost(p, pos, &pins[id], limit, work)?.1;
            }
            pos[id] = original[i];
        }
        let cost = |a: [usize; 3]| matrix[0][a[0]] + matrix[1][a[1]] + matrix[2][a[2]];
        let mut best = [0, 1, 2];
        for trial in [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            if cost(trial) >= cost(best) {
                continue;
            }
            let mut ok = true;
            for (i, &j) in trial.iter().enumerate() {
                if i != j && !allowed(cells[i], original[j])? {
                    ok = false;
                    break;
                }
            }
            if ok {
                best = trial;
            }
        }
        for i in 0..3 {
            pos[cells[i]] = original[best[i]];
        }
        group.clear();
        epoch += 1;
    }
    Ok(())
}

fn mirror(
    p: &mut PlaceProblem,
    pos: &[[i64; 2]],
    pins: &[Incidence],
    symmetry: &[bool],
    mirrored: &mut [bool],
    work: &mut Work,
    accessible: &mut impl FnMut(usize, [i64; 2], bool) -> Result<bool>,
) -> Result<()> {
    // Conservatively skip cells on very large nets. No ignored high-fanout
    // extreme can turn an apparently winning flip into a wire regression.
    for (c, terms) in pins.iter().enumerate() {
        if !symmetry[c] || terms.iter().any(|&(k, _)| p.nets[k].len() > 1024) {
            continue;
        }
        let flip = |p: &mut PlaceProblem| {
            for &(k, j) in terms {
                let dx = &mut p.geometry.offsets[k][j][0];
                *dx = (p.widths[c] % 2) - *dx;
            }
        };
        let before = incident_cost(p, pos, terms, usize::MAX, work)?;
        flip(p);
        let after = incident_cost(p, pos, terms, usize::MAX, work)?;
        if after.0 < before.0 && after.1 < before.1 && accessible(c, pos[c], !mirrored[c])? {
            mirrored[c] = !mirrored[c];
        } else {
            flip(p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Orientation;
    fn fixture(widths: Vec<i64>, targets: &[[i64; 2]], ends: &[i64]) -> PlaceProblem {
        PlaceProblem {
            nets: targets
                .iter()
                .enumerate()
                .map(|(i, &t)| vec![PinRef::Cell(i as u32), PinRef::Fixed(t)])
                .collect(),
            weights: vec![],
            widths,
            site: 1,
            row_height: 10,
            gap: 0,
            intervals: ends
                .iter()
                .enumerate()
                .map(|(i, &ux)| Interval {
                    y: i as i64 * 10,
                    lx: 0,
                    ux,
                })
                .collect(),
            geometry: PinGeometry {
                offsets: vec![vec![[0, 0]; 2]; targets.len()],
                rows: vec![(0, Orientation::N), (10, Orientation::FS)],
            },
        }
    }

    fn detail(
        p: &mut PlaceProblem,
        xy: &mut [[i64; 2]],
        passes: usize,
        allow: bool,
    ) -> Result<Vec<bool>> {
        let mut flags = vec![false; xy.len()];
        let perms = vec![true; xy.len()];
        let opts = DetailOptions {
            mirrored: &mut flags,
            symmetry_y: &perms,
            anchors: None,
            max_net_pins: 16,
            passes,
            max_work: 50_000,
        };
        physical_detail(p, xy, opts, |_, _, _| Ok(allow))?;
        Ok(flags)
    }

    #[test]
    fn unequal_neighbours_exchange_preserves_segment_and_gap() {
        let mut p = fixture(vec![6, 4], &[[9, 5], [2, 5]], &[12]);
        p.gap = 2;
        let mut pos = [[0, 0], [8, 0]];
        detail(&mut p, &mut pos, 1, true).unwrap();
        assert_eq!(pos, [[6, 0], [0, 0]]);
        assert_eq!(hpwl(&p, &pos), 0);
    }

    #[test]
    fn cross_row_swap_uses_both_widths_and_reflects_vertical_offsets() {
        let mut p = fixture(vec![6, 4], &[[3, 12], [3, 5]], &[6, 6]);
        p.geometry.offsets[0][0] = [0, 3];
        let mut pos = [[0, 0], [1, 10]];
        detail(&mut p, &mut pos, 1, false).unwrap();
        assert_eq!(pos, [[0, 0], [1, 10]]);
        detail(&mut p, &mut pos, 1, true).unwrap();
        assert_eq!(pos, [[0, 10], [1, 0]]);
        assert_eq!(hpwl(&p, &pos), 0);
    }

    #[test]
    fn independent_matching_can_execute_a_three_cycle() {
        let mut p = fixture(vec![4; 3], &[[2, 15], [2, 25], [2, 5]], &[4; 3]);
        let mut pos = [[0, 0], [0, 10], [0, 20]];
        detail(&mut p, &mut pos, 0, true).unwrap();
        assert_eq!(pos, [[0, 10], [0, 20], [0, 0]]);
        assert_eq!(hpwl(&p, &pos), 0);
    }

    #[test]
    fn reflection_needs_symmetry_access_and_a_strict_gain_on_both_rows() {
        for sym in [false, true] {
            for permit in [false, true] {
                let mut p = fixture(vec![9, 9], &[[8, 7], [8, 13]], &[9, 9]);
                for p in &mut p.geometry.offsets {
                    p[0] = [-3, 2];
                }
                let mut flags = [false; 2];
                let mut pos = [[0, 0], [0, 10]];
                for _ in 0..2 {
                    let opts = DetailOptions {
                        mirrored: &mut flags,
                        symmetry_y: &[sym, sym],
                        anchors: None,
                        max_net_pins: 4,
                        passes: 0,
                        max_work: 1000,
                    };
                    physical_detail(&mut p, &mut pos, opts, |_, _, mirror| Ok(!mirror || permit))
                        .unwrap();
                }
                assert_eq!(flags, [sym && permit; 2]);
                assert_eq!(hpwl(&p, &pos), if sym && permit { 0 } else { 14 });
            }
        }
    }

    #[test]
    fn macro_halo_and_fragmented_rows_survive_detailed_moves() {
        let mut p = fixture(vec![4, 4], &[[10, 5], [10, 5]], &[6]);
        p.intervals.push(Interval {
            y: 0,
            lx: 14,
            ux: 20,
        });
        let mut pos = [[0, 0], [16, 0]];
        detail(&mut p, &mut pos, 2, true).unwrap();
        assert!(pos.iter().all(|[x, _]| *x + 4 <= 6 || *x >= 14));
    }

    #[test]
    fn read_only_access_checker_vetoes_a_profitable_blocked_mirror() {
        use crate::Rect;
        use crate::routing::{
            AccessClass, Blockage, CandidatePin, LayerRect, PinAccessChecker, RouteInput,
            RouteLayer, RouteLimits, RouteVia, TrackPlan,
        };
        let rect = |lx, ly, ux, uy| Rect { lx, ly, ux, uy };
        let layers = [Some(false), Some(true), Some(false), None, None]
            .into_iter()
            .enumerate()
            .map(|(i, vertical)| RouteLayer {
                name: format!("layer{i}"),
                vertical,
                width: 20,
                spacing: 20,
                min_area: None,
                min_step: None,
                wide_spacing: None,
            })
            .collect();
        let vias = (0..2)
            .map(|i| RouteVia {
                name: format!("cut{i}"),
                lower: i,
                upper: i + 1,
                shapes: [i, i + 3, i + 1]
                    .into_iter()
                    .map(|layer| LayerRect {
                        layer,
                        rect: if layer >= 3 {
                            rect(-5, -5, 5, 5)
                        } else {
                            rect(-10, -10, 10, 10)
                        },
                    })
                    .collect(),
            })
            .collect();
        let tracks = TrackPlan {
            tracks: vec![Some((40, 20)), Some((40, 20)), Some((40, 20)), None, None],
            routing_layers: None,
            gcell: 200,
            global_iterations: 1,
            capacity_percent: 80,
            guide_margin: 1,
            expand_margin: 1,
            max_ripups_per_net: 1,
            max_repair_rounds: 1,
            via_cost: 80,
            wrong_way_factor: 4,
            heuristic_weight: 1,
            repair_heuristic_weight: None,
            single_owner_repair: None,
            own_pin_index: None,
            instance_index: None,
            memory_mib: 4096,
            max_history_entries: 1024,
            area_stacks: false,
            qor: None,
        };
        let input = RouteInput {
            die: rect(0, 0, 1000, 1000),
            grid: 5,
            step: 40,
            access_layer: 1,
            layers,
            vias,
            obstacles: vec![Blockage {
                layer: 0,
                rect: rect(500, 350, 650, 550),
                net: None,
            }],
            terminals: vec![],
            rules: true,
            instances: None,
            held_bytes: 0,
            ties: vec![],
            tracks: Some(tracks),
            access_classes: [20, 140]
                .map(|x| AccessClass {
                    shapes: vec![LayerRect {
                        layer: 0,
                        rect: rect(x - 10, 10, x + 10, 30),
                    }],
                    blockers: vec![],
                })
                .to_vec(),
        };
        let limits = RouteLimits::default();
        let checker = PinAccessChecker::new(&input, &limits).unwrap();
        let access = |xy, mirrored| {
            checker.pins_accessible_at(
                &[CandidatePin {
                    net: 5,
                    class: u32::from(mirrored),
                }],
                xy,
            )
        };
        let mut p = fixture(vec![160], &[[540, 420]], &[800]);
        p.row_height = 40;
        p.intervals[0].y = 400;
        p.geometry.offsets[0][0] = [-60, 0];
        let mut xy = [[400, 400]];
        assert!(access(xy[0], false).unwrap());
        assert!(!access(xy[0], true).unwrap());
        let mut flags = [false];
        let opts = DetailOptions {
            mirrored: &mut flags,
            symmetry_y: &[true],
            anchors: None,
            max_net_pins: 16,
            passes: 0,
            max_work: 1000,
        };
        physical_detail(&mut p, &mut xy, opts, |_, at, flipped| access(at, flipped)).unwrap();
        assert_eq!(flags, [false]);
        assert_eq!(hpwl(&p, &xy), 120);
    }

    #[test]
    fn exact_seed_at_full_interval_edge_does_not_jump_over_a_tap() {
        let mut p = fixture(vec![4], &[[2, 5]], &[4]);
        p.intervals.push(Interval {
            y: 0,
            lx: 5,
            ux: 50,
        });
        let cfg = PlaceConfig {
            detailed_passes: 0,
            ..Default::default()
        };
        let result = place_seeded(&p, &[Some([0, 0])], &cfg, &PlaceLimits::default()).unwrap();
        assert_eq!(result.positions, [[0, 0]]);
    }
}
