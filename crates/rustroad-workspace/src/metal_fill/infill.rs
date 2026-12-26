// SPDX-License-Identifier: Apache-2.0
//! Multi-pass floating tiles and bounded whole-edge growth.
#![deny(unsafe_code)]
use super::*;
use crate::geometry::{intersection, valid};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Infill {
    gap: i64,
    max_size: i64,
    growth: Vec<i64>,
    #[serde(default)]
    secondary_width: Option<i64>,
    #[serde(default)]
    window: Option<Window>,
    #[serde(default)]
    dense_width: Option<i64>,
    #[serde(default)]
    dense_threshold_pct: Option<Percent>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    size: i64,
    step: i64,
    min_density_pct: Percent,
}

impl Window {
    fn underfilled(
        &self,
        die: BoxDbu,
        drawing: &[Shape],
        packing: &mut Packing<'_>,
    ) -> Result<bool> {
        let mut windows = 0;
        for x in (die[0]..die[2]).step_by(self.step as usize) {
            for y in (die[1]..die[3]).step_by(self.step as usize) {
                charge(
                    &mut windows,
                    1,
                    packing.limits.max_windows,
                    "fill density windows",
                )?;
                let b = [
                    x,
                    y,
                    (x + self.size).min(die[2]),
                    (y + self.size).min(die[3]),
                ];
                if b == die {
                    continue;
                }
                charge(
                    packing.work,
                    drawing.len() + packing.tiles.len(),
                    packing.limits.max_work,
                    "fill window intersections",
                )?;
                let metal = drawn_area(drawing, b, packing.limits, packing.work)?;
                let fill: i128 = packing
                    .tiles
                    .iter()
                    .filter_map(|&t| intersection(t, b))
                    .map(area)
                    .sum();
                if metal + BigRational::from_integer(fill.into())
                    < self.min_density_pct.area_at(area(b))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl Infill {
    pub(super) fn validate(
        &mut self,
        from: u32,
        to: u32,
        size: [i64; 4],
        limits: &ResourceLimits,
    ) -> Result<()> {
        let [w, px, h, py] = size;
        if let Some(window) = &mut self.window {
            window.size = rescale(window.size, from, to)?;
            window.step = rescale(window.step, from, to)?;
            if !(1..=COORD_LIMIT).contains(&window.size)
                || !(1..=window.size).contains(&window.step)
                || self.secondary_width.is_none()
            {
                return Err(invalid("invalid secondary fill window"));
            }
        }
        admit(
            self.growth.len(),
            limits.max_phases,
            "metal fill growth steps",
        )?;
        for value in self
            .growth
            .iter_mut()
            .chain(&mut self.secondary_width)
            .chain(&mut self.dense_width)
            .chain([&mut self.gap, &mut self.max_size])
        {
            *value = rescale(*value, from, to)?;
            if !(1..=COORD_LIMIT).contains(value) {
                return Err(invalid("invalid infill dimensions"));
            }
        }
        if px < w + self.gap
            || py < h + self.gap
            || self.max_size < w.max(h)
            || self.dense_threshold_pct.is_some() != self.dense_width.is_some()
            || self.growth.iter().any(|d| d % 2 != 0)
            || self
                .secondary_width
                .iter()
                .chain(&self.dense_width)
                .any(|&v| v > self.max_size || v % 2 != 0)
        {
            return Err(invalid("invalid fill pitch, height or growth bound"));
        }
        Ok(())
    }
}

struct Packing<'a> {
    bounds: BoxDbu,
    obstacles: Vec<(&'a Shape, i64)>,
    tiles: Vec<BoxDbu>,
    gap: i64,
    added: i128,
    cap: i128,
    work: &'a mut usize,
    limits: &'a ResourceLimits,
}

impl Packing<'_> {
    fn phase(&mut self, r: &LayerRule, anchor: [i64; 2], edge: i64) -> Result<()> {
        let offset = [
            (anchor[0] - edge).rem_euclid(r.pitch_x),
            (anchor[1] - edge).rem_euclid(r.pitch_y),
        ];
        let mut grid = Grid::new(self.bounds, r, offset, self.limits)?;
        for &(shape, halo) in &self.obstacles {
            grid.block(shape, halo, self.limits, self.work)?;
        }
        for &tile in &self.tiles {
            grid.block(&Shape::Rect(tile), self.gap, self.limits, self.work)?;
        }
        let size = i128::from(r.tile_width) * i128::from(r.tile_height);
        let capacity = ((self.cap - self.added) / size)
            .to_usize()
            .unwrap_or(usize::MAX);
        let n = grid.available().min(capacity);
        admit(
            self.tiles.len() + n,
            self.limits.max_output_tiles,
            "metal fill output tiles",
        )?;
        charge(
            self.work,
            grid.blocked.len(),
            self.limits.max_work,
            "fill grid scan",
        )?;
        self.tiles.extend(grid.tiles().take(n));
        self.added += size * n as i128;
        Ok(())
    }

    fn densify(&mut self, spec: &Infill, target: i128) -> Result<()> {
        if self.tiles.is_empty() || spec.growth.is_empty() {
            return Ok(());
        }
        // Index a conservative envelope of every tile once. Each candidate
        // is tested against the live rectangles, including preceding moves.
        let reach = spec.growth.iter().sum::<i64>().min(spec.max_size);
        let mut bins = Bins::new(self.bounds, spec.max_size, self.limits)?;
        for (i, &(s, h)) in self.obstacles.iter().enumerate() {
            bins.insert(expanded(s.bounding_box(), h), i, self.limits, self.work)?;
        }
        let base = self.obstacles.len();
        for (i, &tile) in self.tiles.iter().enumerate() {
            bins.insert(
                expanded(tile, reach + self.gap),
                base + i,
                self.limits,
                self.work,
            )?;
        }
        for &delta in &spec.growth {
            for side in [2, 0, 3, 1] {
                // Interleave rows so reaching the global margin does not
                // concentrate all extra area at one edge of the die.
                let count = self.tiles.len();
                'tile: for i in (0..64).flat_map(|k| (k..count).step_by(64)) {
                    let old = self.tiles[i];
                    let mut b = old;
                    b[side] += if side < 2 { -delta } else { delta };
                    let axis = side % 2;
                    if b[axis + 2] - b[axis] > spec.max_size
                        || intersection(b, self.bounds) != Some(b)
                    {
                        continue;
                    }
                    let mut strip = b;
                    strip[side ^ 2] = old[side];
                    let extra = area(strip);
                    if self.added + extra > self.cap {
                        continue;
                    }
                    for k in bins.cover(strip) {
                        for &j in &bins.cells[k] {
                            charge(
                                self.work,
                                1,
                                self.limits.max_work,
                                "metal fill growth probes",
                            )?;
                            if j < base {
                                let (s, h) = self.obstacles[j];
                                if s.overlaps_box(expanded(strip, h), self.limits, self.work)? {
                                    continue 'tile;
                                }
                            } else if j != base + i
                                && intersection(expanded(strip, self.gap), self.tiles[j - base])
                                    .is_some()
                            {
                                continue 'tile;
                            }
                        }
                    }
                    self.tiles[i] = b;
                    self.added += extra;
                }
                if self.added >= target {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

struct Bins {
    bounds: BoxDbu,
    pitch: i64,
    cols: usize,
    cells: Vec<Vec<usize>>,
    entries: usize,
}
impl Bins {
    fn new(bounds: BoxDbu, pitch: i64, limits: &ResourceLimits) -> Result<Self> {
        let count = |i: usize| ((bounds[i + 2] - bounds[i] - 1) / pitch + 1) as usize;
        let cols = count(0);
        let n = cols.saturating_mul(count(1));
        admit(n, limits.max_tiles_per_phase, "fill growth bins")?;
        Ok(Self {
            bounds,
            pitch,
            cols,
            entries: 0,
            cells: vec![Vec::new(); n],
        })
    }
    fn cover(&self, b: BoxDbu) -> impl Iterator<Item = usize> + use<> {
        let cols = self.cols;
        let range = |i: usize| {
            let first = (b[i] - self.bounds[i]) / self.pitch;
            let last = (b[i + 2] - 1 - self.bounds[i]) / self.pitch;
            first as usize..=last as usize
        };
        let xs = range(0);
        range(1).flat_map(move |y| xs.clone().map(move |x| y * cols + x))
    }
    fn insert(
        &mut self,
        b: BoxDbu,
        i: usize,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<()> {
        if let Some(b) = intersection(b, self.bounds) {
            for k in self.cover(b) {
                charge(work, 1, limits.max_work, "metal fill index work")?;
                charge(
                    &mut self.entries,
                    1,
                    limits.max_region_items,
                    "metal fill growth index",
                )?;
                self.cells[k].push(i);
            }
        }
        Ok(())
    }
}

pub(super) fn generate(
    r: &LayerRule,
    drawing: &[Shape],
    die: BoxDbu,
    obstacles: &[(&Shape, i64)],
    drawn: &BigRational,
    limits: &ResourceLimits,
    work: &mut usize,
) -> Result<Vec<BoxDbu>> {
    let spec = r.infill.as_ref().expect("infill selected");
    let die_area = area(die);
    let minimum = r.min_density_pct.area_at(die_area) - drawn;
    let needed = |margin: i128| {
        (&minimum + BigRational::new((die_area * margin).into(), 1000.into()))
            .ceil()
            .to_integer()
            .to_i128()
            .expect("bounded die")
    };
    let cap = (r.max_density_pct.area_at(die_area) - drawn)
        .to_integer()
        .to_i128()
        .expect("bounded die");
    let mut rule = r.clone();
    let square = |rule: &mut LayerRule, width: i64| {
        rule.tile_height = width;
        rule.tile_width = width;
        rule.pitch_x = width + spec.gap;
        rule.pitch_y = rule.pitch_x;
        rule.row_stagger = 0;
    };
    if let (Some(w), Some(pct)) = (spec.dense_width, spec.dense_threshold_pct)
        && !pct.compare_area(drawn, die_area).is_lt()
    {
        square(&mut rule, w);
        rule.same_layer_halo = spec.gap;
        rule.edge_halo = spec.gap;
        let half = rule.pitch_x / 2;
        rule.phase_offsets = [[0, 0], [1, 1], [1, 0], [0, 1]]
            .map(|xy| xy.map(|n| spec.gap + n * half))
            .to_vec();
    }
    let edge = rule.edge_halo;
    let bounds = expanded(die, -edge);
    // Even a globally dense layer can have empty peripheral windows.
    // Always try its primary legal lattice, under the exact maximum.
    if !valid(bounds) || cap <= 0 {
        return Ok(Vec::new());
    }
    let mut packing = Packing {
        bounds,
        obstacles: obstacles.to_vec(),
        tiles: Vec::new(),
        gap: spec.gap,
        added: 0,
        cap,
        work,
        limits,
    };
    for (_, halo) in &mut packing.obstacles[..drawing.len()] {
        *halo = rule.same_layer_halo;
    }
    for &offset in &rule.phase_offsets {
        packing.phase(&rule, offset, edge)?;
        if packing.added >= needed(30) {
            break;
        }
    }
    // A dense trunk can raise the global mean while a clipped window
    // remains sparse. Use only legal secondary phases in that case.
    let sparse_window = if let Some(window) = &spec.window {
        window.underfilled(die, drawing, &mut packing)?
    } else {
        false
    };
    if (packing.added < needed(0) || sparse_window)
        && let Some(width) = spec.secondary_width
    {
        square(&mut rule, width);
        let half = rule.pitch_x / 2;
        for offset in [[0, 0], [half, half], [0, half], [half, 0]] {
            packing.phase(&rule, offset, edge)?;
            if !sparse_window && packing.added >= needed(20) {
                break;
            }
        }
        if packing.added < needed(0) {
            let quarter = rule.pitch_x / 4;
            'offsets: for x in 0..4 {
                for y in 0..4 {
                    if x % 2 == 0 && y % 2 == 0 {
                        continue;
                    }
                    packing.phase(&rule, [x * quarter, y * quarter], edge)?;
                    if packing.added >= needed(2) {
                        break 'offsets;
                    }
                }
            }
        }
    }
    if packing.added < needed(0) {
        packing.densify(spec, needed(10))?;
    }
    Ok(packing.tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ihp_top_metal_fills_strap_corridors_on_the_manufacturing_grid() {
        let rules: Rules = serde_json::from_str(include_str!(
            "../../../../fixtures/pdk/ihp-metal-fill-rules.json"
        ))
        .unwrap();
        let limits = ResourceLimits::default();
        let pitch = 17_760;
        let die = [0, 0, 12 * pitch, 12 * pitch];
        let straps: Vec<_> = (0..12)
            .map(|i| Shape::Rect([i * pitch, 0, i * pitch + 2_200, die[3]]))
            .collect();
        for name in ["TopMetal1", "TopMetal2"] {
            let mut rule = rules
                .layers
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .clone();
            rule.validate(1000, 1000, &limits).unwrap();
            let obstacles: Vec<_> = straps.iter().map(|s| (s, rule.same_layer_halo)).collect();
            let (tiles, report) =
                fill_layer(&rule, die, &straps, &obstacles, BelowTarget::Emit, &limits).unwrap();
            assert!(!report.below_geometric_target, "{report:?}");
            assert!(report.geometric_coverage_pct >= 25.0, "{report:?}");
            for (i, &tile) in tiles.iter().enumerate() {
                assert!(tile.iter().all(|v| v % 5 == 0));
                for axis in 0..2 {
                    assert!((5_000..=10_000).contains(&(tile[axis + 2] - tile[axis])));
                }
                let keepout = expanded(tile, 3_100);
                assert_eq!(intersection(keepout, die), Some(keepout));
                assert!(
                    straps
                        .iter()
                        .all(|s| intersection(keepout, s.bounding_box()).is_none())
                );
                assert!(
                    tiles[..i]
                        .iter()
                        .all(|&b| intersection(keepout, b).is_none())
                );
            }
        }
    }

    #[test]
    fn clipped_windows_count_the_union_of_drawing_and_local_tiles() {
        let window: Window =
            serde_json::from_str(r#"{"size":800,"step":400,"min_density_pct":25}"#).unwrap();
        let die = [0, 0, 820, 800];
        let drawing = [Shape::Rect([0, 0, 800, 800]), Shape::Rect([0, 0, 800, 800])];
        let mut work = 0;
        let mut packing = Packing {
            bounds: die,
            obstacles: Vec::new(),
            tiles: Vec::new(),
            gap: 1,
            added: 0,
            cap: area(die),
            work: &mut work,
            limits: &ResourceLimits::default(),
        };
        assert!(window.underfilled(die, &drawing, &mut packing).unwrap());
        packing.tiles.push([810, 0, 820, 800]);
        assert!(!window.underfilled(die, &drawing, &mut packing).unwrap());
        let overlap = [
            Shape::Rect([800, 0, 803, 800]),
            Shape::Rect([800, 0, 803, 800]),
            drawing[0].clone(),
        ];
        packing.tiles.clear();
        assert!(window.underfilled(die, &overlap, &mut packing).unwrap());
    }
}
