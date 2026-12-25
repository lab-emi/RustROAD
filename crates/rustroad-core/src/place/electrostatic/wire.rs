//! Stable weighted-average wire model; gradients gather in stored pin order.
use super::{Failure, Meter, Model};

/// Scalar WA and its exact analytic derivative, with shifted exponentials.
#[cfg(test)]
pub(super) fn axis(values: &[f64], gamma: f64, gradient: &mut [f64]) -> Result<f64, Failure> {
    let mut scratch = vec![0.0; values.len()];
    axis_with(values, gamma, gradient, &mut scratch).map(|(energy, _)| energy)
}
/// [`axis`] with caller scratch: each shifted exponential is evaluated once
/// and reused by the gradient (the same values the energy sums used).
#[inline]
fn axis_with(
    values: &[f64],
    gamma: f64,
    gradient: &mut [f64],
    scratch: &mut [f64],
) -> Result<(f64, f64), Failure> {
    if values.is_empty()
        || values.len() != gradient.len()
        || values.len() != scratch.len()
        || !gamma.is_finite()
        || gamma <= 0.0
        || values.iter().any(|x| !x.is_finite())
    {
        return Err(Failure::Numerical("invalid_wa_input"));
    }
    let lo = values.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    // Two-terminal nets have just one distinct nontrivial exponential.
    // Keep the shifted WA formula and the same arithmetic order as below.
    if values.len() == 2 {
        let delta = hi - lo;
        let z = (-delta / gamma).exp();
        let sum = 1.0 + z;
        let moment = delta * z / sum;
        let g = (1.0 / sum) * (1.0 + moment / gamma) - (z / sum) * (1.0 - (delta - moment) / gamma);
        let value = delta - moment - moment;
        if !g.is_finite() || !value.is_finite() || value < -1e-12 {
            return Err(Failure::Numerical("nonfinite_wa_gradient"));
        }
        gradient[0] = if values[0] == hi { g } else { -g };
        gradient[1] = -gradient[0];
        return Ok((value.max(0.0), delta));
    }
    let (mut sp, mut sn, mut zp, mut zn) = (0.0, 0.0, 0.0, 0.0);
    for ((&z, p_out), n_out) in values
        .iter()
        .zip(gradient.iter_mut())
        .zip(scratch.iter_mut())
    {
        let (p, n) = (((z - hi) / gamma).exp(), ((lo - z) / gamma).exp());
        (*p_out, *n_out) = (p, n);
        sp += p;
        sn += n;
        zp += (z - hi) * p;
        zn += (z - lo) * n;
    }
    if !sp.is_finite() || !sn.is_finite() || sp < 1.0 || sn < 1.0 {
        return Err(Failure::Numerical("wa_denominator"));
    }
    let (mp, mn) = (zp / sp, zn / sn);
    for ((&z, g), &n) in values.iter().zip(gradient.iter_mut()).zip(scratch.iter()) {
        let p = *g / sp;
        let n = n / sn;
        *g = p * (1.0 + ((z - hi) - mp) / gamma) - n * (1.0 - ((z - lo) - mn) / gamma);
        if !g.is_finite() {
            return Err(Failure::Numerical("nonfinite_wa_gradient"));
        }
    }
    let energy = (hi - lo) + mp - mn;
    if !energy.is_finite() || energy < -1e-12 {
        return Err(Failure::Numerical("nonfinite_wa_energy"));
    }
    Ok((energy.max(0.0), hi - lo))
}
/// Energies and pin derivatives of one contiguous net range, in stored net
/// and pin order; the first failure carries its net index.
#[derive(Default)]
struct Chunk {
    nets: std::ops::Range<usize>,
    energy: Vec<[f64; 3]>,
    derivative: Vec<[f64; 2]>,
    values: [Vec<f64>; 2],
    deriv: Vec<f64>,
    scratch: Vec<f64>,
    failure: Option<(usize, Failure)>,
}
struct GpuWaPlan {
    net_ptr: Vec<u32>,
    pin_cell: Vec<u32>,
    pin_ox: Vec<f64>,
    pin_oy: Vec<f64>,
    net_w: Vec<f64>,
    cell_x: Vec<f64>,
    cell_y: Vec<f64>,
    fixed_slot: u32,
}

impl GpuWaPlan {
    fn build(model: &Model<'_>) -> Result<Self, Failure> {
        let fixed_slot =
            u32::try_from(model.real).map_err(|_| Failure::Numerical("gpu_wa_cell_range"))?;
        let scale = model.domain.scale as f64;
        let mut net_ptr = Vec::with_capacity(model.problem.nets.len() + 1);
        let mut pin_cell = Vec::with_capacity(model.modeled_pins);
        let mut pin_ox = Vec::with_capacity(model.modeled_pins);
        let mut pin_oy = Vec::with_capacity(model.modeled_pins);
        let mut net_w = Vec::with_capacity(model.problem.nets.len());
        net_ptr.push(0u32);
        for (k, net) in model.problem.nets.iter().enumerate() {
            if net.len() < 2 || net.len() > model.max_net_pins {
                continue;
            }
            for (j, pin) in net.iter().enumerate() {
                match *pin {
                    super::super::PinRef::Cell(c) => {
                        if (c as usize) >= model.real {
                            return Err(Failure::Numerical("pin_index"));
                        }
                        pin_cell.push(c);
                        let [dx, dy] = model.problem.geometry.offset(k, j);
                        pin_ox.push(dx as f64 / scale);
                        pin_oy.push(dy as f64 / scale);
                    }
                    super::super::PinRef::Fixed(p) => {
                        let rel = model.domain.relative(p)?;
                        pin_cell.push(fixed_slot);
                        pin_ox.push(rel[0] as f64 / scale);
                        pin_oy.push(rel[1] as f64 / scale);
                    }
                }
            }
            let end = u32::try_from(pin_cell.len())
                .map_err(|_| Failure::Numerical("gpu_wa_pin_range"))?;
            net_ptr.push(end);
            net_w.push(f64::from(model.problem.weight(k)) / 1000.0);
        }
        let n_slots = model.real.saturating_add(1);
        Ok(Self {
            net_ptr,
            pin_cell,
            pin_ox,
            pin_oy,
            net_w,
            cell_x: vec![0.0; n_slots],
            cell_y: vec![0.0; n_slots],
            fixed_slot,
        })
    }
}

/// Per-job wire buffers, sized once in the calling thread: numerical workers
/// never allocate, so no allocator state is created on pool threads.
#[derive(Default)]
pub(super) struct Scratch {
    chunks: Vec<Chunk>,
    pub(super) hpwl: Option<f64>,
    gpu: Option<GpuWaPlan>,
}
impl Scratch {
    fn prepare(&mut self, model: &Model<'_>, workers: usize) {
        let nets = model.problem.nets.len();
        let size = nets.div_ceil(workers).max(1);
        let range = |w: usize| (w * size).min(nets)..((w + 1) * size).min(nets);
        if self.chunks.len() == workers
            && self
                .chunks
                .iter()
                .enumerate()
                .all(|(w, c)| c.nets == range(w))
        {
            return;
        }
        self.chunks = (0..workers)
            .map(|w| {
                let nets = range(w);
                let modeled = |k: &usize| {
                    let n = model.problem.nets[*k].len();
                    (2..=model.max_net_pins).contains(&n).then_some(n)
                };
                let pins = nets.clone().filter_map(|k| modeled(&k)).sum();
                Chunk {
                    energy: Vec::with_capacity(nets.len()),
                    derivative: Vec::with_capacity(pins),
                    values: std::array::from_fn(|_| vec![0.0; model.max_net_pins]),
                    deriv: vec![0.0; model.max_net_pins],
                    scratch: vec![0.0; model.max_net_pins],
                    nets,
                    failure: None,
                }
            })
            .collect();
    }
}
fn chunk(model: &Model<'_>, positions: &[[f64; 2]], gamma: f64, out: &mut Chunk) {
    out.energy.clear();
    out.derivative.clear();
    out.failure = None;
    for k in out.nets.clone() {
        let net = &model.problem.nets[k];
        if net.len() < 2 || net.len() > model.max_net_pins {
            continue;
        }
        let at = out.derivative.len();
        out.derivative.resize(at + net.len(), [0.0; 2]);
        let mut energy = [0.0; 3];
        for j in 0..net.len() {
            let p = match model.pin(k, j, positions) {
                Ok(p) => p,
                Err(failure) => {
                    out.failure = Some((k, failure));
                    return;
                }
            };
            out.values[0][j] = p[0];
            out.values[1][j] = p[1];
        }
        for (dimension, values) in out.values.iter().enumerate() {
            let (values, deriv, scratch) = (
                &values[..net.len()],
                &mut out.deriv[..net.len()],
                &mut out.scratch[..net.len()],
            );
            match axis_with(values, gamma, deriv, scratch) {
                Ok((e, span)) => {
                    energy[dimension] = e;
                    energy[2] += span;
                }
                Err(failure) => {
                    out.failure = Some((k, failure));
                    return;
                }
            }
            for (slot, &g) in out.derivative[at..].iter_mut().zip(deriv.iter()) {
                slot[dimension] = g;
            }
        }
        out.energy.push(energy);
    }
}
pub(super) fn evaluate(
    model: &Model<'_>,
    positions: &[[f64; 2]],
    gamma: f64,
    gradient: &mut [[f64; 2]],
    scratch: &mut Scratch,
    meter: &mut Meter<'_>,
) -> Result<f64, Failure> {
    scratch.hpwl = None;
    gradient.fill([0.0; 2]);
    meter.pins(model.modeled_pins as u64)?;
    if model.use_gpu_wa {
        if !gamma.is_finite() || gamma <= 0.0 {
            return Err(Failure::Numerical("invalid_wa_input"));
        }
        if scratch.gpu.is_none() {
            scratch.gpu = Some(GpuWaPlan::build(model)?);
        }
        let plan = scratch.gpu.as_mut().expect("gpu WA plan initialized above");
        if plan.net_w.is_empty() {
            return Ok(0.0);
        }
        for (i, pos) in positions[..model.real].iter().enumerate() {
            if !pos[0].is_finite() || !pos[1].is_finite() {
                return Err(Failure::Numerical("invalid_wa_input"));
            }
            plan.cell_x[i] = pos[0];
            plan.cell_y[i] = pos[1];
        }
        plan.cell_x[plan.fixed_slot as usize] = 0.0;
        plan.cell_y[plan.fixed_slot as usize] = 0.0;
        if let Ok((energy, gx, gy)) = rusteda_compute::linalg::wa_wirelength_eval(
            &plan.net_ptr,
            &plan.pin_cell,
            &plan.pin_ox,
            &plan.pin_oy,
            &plan.cell_x,
            &plan.cell_y,
            &plan.net_w,
            gamma,
            true,
        ) {
            let mut finite = energy.is_finite() && energy >= -1e-6;
            if finite {
                for (idx, &cell) in plan.pin_cell.iter().enumerate() {
                    if cell != plan.fixed_slot {
                        let c = cell as usize;
                        let dx = gx[idx];
                        let dy = gy[idx];
                        if !dx.is_finite() || !dy.is_finite() {
                            finite = false;
                            break;
                        }
                        gradient[c][0] += dx;
                        gradient[c][1] += dy;
                    }
                }
            }
            if finite {
                return Ok(energy.max(0.0));
            }
            // GPU returned non-finite output; clear partial accumulation and fall back to exact CPU WA.
            gradient.fill([0.0; 2]);
        }
    }
    // Independent contiguous net ranges evaluate in parallel; energies and
    // gradients are then gathered serially in stored net and pin order, so
    // every sum has the same operands in the same order for any worker count.
    let nets = model.problem.nets.len();
    let workers = model.workers.clamp(1, nets.max(1));
    scratch.prepare(model, workers);
    if workers == 1 {
        chunk(model, positions, gamma, &mut scratch.chunks[0]);
    } else {
        use rayon::prelude::*;
        scratch
            .chunks
            .par_iter_mut()
            .for_each(|c| chunk(model, positions, gamma, c));
    }
    let mut energy = 0.0;
    let mut length = 0.0;
    for c in &scratch.chunks {
        let (mut e, mut d) = (0usize, 0usize);
        for k in c.nets.clone() {
            if let Some((at, failure)) = c.failure
                && at == k
            {
                return Err(failure);
            }
            let net = &model.problem.nets[k];
            if net.len() < 2 || net.len() > model.max_net_pins {
                continue;
            }
            let weight = f64::from(model.problem.weight(k)) / 1000.0;
            let pins = &c.derivative[d..d + net.len()];
            length += c.energy[e][2];
            energy += weight * c.energy[e][0];
            energy += weight * c.energy[e][1];
            for (pin, g) in net.iter().zip(pins) {
                if let super::super::PinRef::Cell(cell) = *pin {
                    let slot = &mut gradient[cell as usize];
                    slot[0] += weight * g[0];
                    slot[1] += weight * g[1];
                }
            }
            e += 1;
            d += net.len();
        }
    }
    scratch.hpwl = Some(length);
    if !energy.is_finite() {
        return Err(Failure::Numerical("nonfinite_wire_objective"));
    }
    Ok(energy)
}
