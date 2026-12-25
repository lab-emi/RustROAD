//! One deterministic routability estimate at the start of fine spreading.
//! Demand is measured in preferred-direction track lengths per tile. The
//! corner updates below make even a die-spanning net constant work after
//! its terminals have been visited.
use super::{ElectrostaticConfig, Failure, Meter, Model, density::Body};

const MAX_SIDE: usize = 64;
const GRID_SIZE: usize = (MAX_SIDE + 1) * (MAX_SIDE + 1);
const TRACK_BUDGET: f64 = 1.5;
const MAX_INFLATION: f64 = 0.60;

pub(super) fn enabled(cfg: &ElectrostaticConfig) -> bool {
    cfg.track_pitch_dbu.is_some_and(|p| p[0] > 0 && p[1] > 0)
        && cfg.overflow_target_milli.is_some_and(|v| v < 200)
}

pub(super) fn state_bytes(cfg: &ElectrostaticConfig) -> u64 {
    if enabled(cfg) {
        (GRID_SIZE * size_of::<[f64; 3]>()) as u64
    } else {
        0
    }
}

pub(super) fn work(model: &Model<'_>) -> u64 {
    model.problem.nets.len() as u64 * 5 + model.objects() as u64 * 3 + GRID_SIZE as u64 * 4
}

struct Demand {
    size: [usize; 2],
    step: [f64; 2],
    bins: Vec<[f64; 3]>,
}

impl Demand {
    fn new(extent: [f64; 2], row_height: f64) -> Self {
        // Average over several rows so that a single pin cannot dominate
        // a postage-stamp tile. Cap storage independently of die aspect.
        let size = extent.map(|x| ((x / (8.0 * row_height)).round() as usize).clamp(1, MAX_SIDE));
        Self {
            size,
            step: std::array::from_fn(|d| extent[d] / size[d] as f64),
            bins: vec![[0.0; 3]; (size[0] + 1) * (size[1] + 1)],
        }
    }

    fn tile(&self, at: [f64; 2]) -> [usize; 2] {
        std::array::from_fn(|d| ((at[d] / self.step[d]) as usize).min(self.size[d] - 1))
    }

    fn index(&self, [x, y]: [usize; 2]) -> usize {
        x * (self.size[1] + 1) + y
    }

    fn terminal(&mut self, p: [f64; 2]) {
        let i = self.index(self.tile(p));
        self.bins[i][2] += 1.0;
    }

    fn net(&mut self, lo: [f64; 2], hi: [f64; 2], degree: usize) {
        let [l, b] = self.tile(lo);
        let [r, t] = self.tile(hi).map(|x| x + 1);
        // Rectangular uniform wire density. Bound the extra tree length
        // on branching nets without letting clocks dominate the estimate.
        let scale = ((degree - 1) as f64).sqrt().min(4.0) / ((r - l) * (t - b)) as f64;
        for (corner, sign) in [([l, b], 1.0), ([r, b], -1.0), ([l, t], -1.0), ([r, t], 1.0)] {
            let i = self.index(corner);
            for d in 0..2 {
                self.bins[i][d] += sign * scale * (hi[d] - lo[d]);
            }
        }
    }

    fn resolve(&mut self, pitch: [f64; 2]) -> f64 {
        let area = self.step[0] * self.step[1];
        let mut peak = 0.0f64;
        // A 2D inclusive prefix sum reconstructs demand in actual bins.
        // Leave the two prefix channels intact until all tiles are done.
        for x in 0..self.size[0] {
            let mut running = [0.0; 2];
            for y in 0..self.size[1] {
                let i = self.index([x, y]);
                for (d, v) in running.iter_mut().enumerate() {
                    *v += self.bins[i][d];
                    let left = if x == 0 {
                        0.0
                    } else {
                        self.bins[self.index([x - 1, y])][d]
                    };
                    self.bins[i][d] = left + *v;
                }
                let [h, v, pins] = self.bins[i];
                // Each pin needs local escape space in both directions.
                // Horizontal tracks are separated in y, vertical in x.
                let demand =
                    ((h * pitch[1]).max(v * pitch[0]) + 2.0 * pins * pitch[0] * pitch[1]) / area;
                peak = peak.max(demand);
                self.bins[i][2] = (demand / TRACK_BUDGET - 1.0).clamp(0.0, MAX_INFLATION);
            }
        }
        peak
    }

    fn factor(&self, at: [f64; 2]) -> f64 {
        self.bins[self.index(self.tile(at))][2]
    }

    fn redistribute(
        &self,
        bodies: &mut [Body],
        positions: &[[f64; 2]],
        real: usize,
    ) -> (usize, f64) {
        let (cells, fillers) = bodies.split_at_mut(real);
        let filler_mass = fillers.iter().map(|b| b.area).sum::<f64>();
        let mut initial = 0.0;
        let mut requested = 0.0;
        for (body, &pos) in cells.iter().zip(positions) {
            initial += body.area;
            requested += body.area * self.factor(pos);
        }
        if requested <= 0.0 || filler_mass <= 0.0 {
            return (0, 0.0);
        }
        // Transfer charge from numerical fillers only. Limit both the
        // transfer and the maximum per-cell increase. The physical shape
        // and deposition support remain unchanged, so the existing memory
        // and interaction bounds still cover every evaluation.
        let transfer = requested.min(0.15 * initial).min(0.5 * filler_mass);
        let ratio = transfer / requested;
        let mut count = 0;
        for (cell, &pos) in cells.iter_mut().zip(positions) {
            let increment = ratio * self.factor(pos);
            if increment > 0.0 {
                cell.area *= 1.0 + increment;
                count += 1;
            }
        }
        for f in fillers {
            f.area *= 1.0 - transfer / filler_mass;
        }
        (count, transfer / initial)
    }
}

pub(super) fn inflate(
    model: &mut Model<'_>,
    positions: &[[f64; 2]],
    pitch_dbu: [i64; 2],
    meter: &mut Meter<'_>,
) -> Result<bool, Failure> {
    meter.work(work(model))?;
    meter.pins(model.modeled_pins as u64)?;
    let scale = model.domain.scale as f64;
    let extent = model.domain.extent;
    let mut field = Demand::new(extent, model.problem.row_height as f64 / scale);
    for (k, net) in model.problem.nets.iter().enumerate() {
        if !(2..=model.max_net_pins).contains(&net.len()) {
            continue;
        }
        let (mut lo, mut hi) = (extent, [0.0f64; 2]);
        for j in 0..net.len() {
            let mut p = model.pin(k, j, positions)?;
            for d in 0..2 {
                p[d] = p[d].clamp(0.0, extent[d]);
                lo[d] = lo[d].min(p[d]);
                hi[d] = hi[d].max(p[d]);
            }
            field.terminal(p);
        }
        field.net(lo, hi, net.len());
    }
    let peak = field.resolve(pitch_dbu.map(|p| p as f64 / scale));
    let (cells, added) = field.redistribute(&mut model.bodies, positions, model.real);
    meter.counts.congestion_peak_milli = Some((peak * 1000.0).round() as u64);
    meter.counts.inflated_cells = Some(cells);
    meter.counts.transferred_ppm = Some((added * 1e6).round() as u64);
    Ok(cells > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn body(area: f64) -> Body {
        Body {
            width: 1.0,
            height: 1.0,
            area,
        }
    }
    #[test]
    fn only_overloaded_tiles_gain_charge_and_mass_is_conserved() {
        let mut f = Demand::new([32.0, 16.0], 1.0);
        for _ in 0..14 {
            f.net([0.0, 1.0], [15.0, 1.0], 2);
            f.terminal([0.0, 1.0]);
        }
        let peak = f.resolve([0.5, 2.0]);
        assert!((peak - (14.0 * 15.0 + 28.0) / 64.0).abs() < 1e-12);
        assert!(f.factor([12.0, 2.0]) > 0.0);
        assert_eq!(f.factor([22.0, 1.0]), 0.0);
        assert_eq!(f.factor([4.0, 11.0]), 0.0);
        let mut b = [body(1.0), body(2.0), body(0.2)];
        let (count, added) = f.redistribute(&mut b, &[[1.0, 1.0], [27.0, 0.0]], 2);
        assert_eq!(count, 1);
        assert!((3.0 * added - 0.1).abs() < 1e-12);
        assert_eq!(b[1].area, 2.0);
        assert!((b.iter().map(|b| b.area).sum::<f64>() - 3.2).abs() < 1e-12);
    }
    #[test]
    fn corner_updates_cover_all_tiles_and_cancel_at_shared_edges() {
        let mut f = Demand::new([32.0, 24.0], 1.0);
        f.net([0.0, 0.0], [32.0, 24.0], 2);
        f.net([8.0, 8.0], [15.0, 15.0], 5);
        f.resolve([1.0, 1.0]);
        for x in 0..4 {
            for y in 0..3 {
                let extra = if x == 1 && y == 1 { 14.0 } else { 0.0 };
                let [h, v, _] = f.bins[f.index([x, y])];
                assert!((h - 32.0 / 12.0 - extra).abs() < 1e-12);
                assert!((v - 2.0 - extra).abs() < 1e-12);
            }
        }
        let mut b = [body(1.0)];
        assert_eq!(f.redistribute(&mut b, &[[0.0, 0.0]], 1), (0, 0.0));
    }
}
