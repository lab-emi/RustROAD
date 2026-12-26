// SPDX-License-Identifier: Apache-2.0
//! Projected Nesterov iteration with the ePlace overflow schedule.
//! Checkpoints always describe the extrapolated point actually evaluated.
use super::super::diagnostics::{Capture, StageObservation};
use super::{
    EVALUATION_HORIZON, ElectrostaticConfig, ElectrostaticReport, Failure, Meter, Model, Output,
    StageReport, Value, density, diagonal, evaluate, norm, wire,
};

fn step_bound(step: f64, cfg: &ElectrostaticConfig) -> f64 {
    step.clamp(
        f64::from(cfg.min_step_micros) * 1e-6,
        f64::from(cfg.max_step_milli) * 1e-3,
    )
}

fn secant(num: f64, den: f64, step: f64, cfg: &ElectrostaticConfig) -> Option<f64> {
    if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= f64::MIN_POSITIVE {
        return None;
    }
    // Taking roots before division avoids overflowing the squared ratio.
    let next = num.sqrt() / den.sqrt();
    next.is_finite()
        .then(|| step_bound(next.min(4.0 * step), cfg))
}

fn multiplier(previous: f64, hpwl: f64) -> f64 {
    if hpwl <= f64::MIN_POSITIVE / 0.0035 {
        return 1.05;
    }
    let exponent = 1.0 - (hpwl - previous) / (0.0035 * hpwl);
    1.1f64.powf(exponent.clamp(-10.0, 10.0)).clamp(0.95, 1.05)
}

fn hpwl(
    cached: Option<f64>,
    model: &Model<'_>,
    positions: &[[f64; 2]],
    meter: &mut Meter<'_>,
) -> Result<f64, Failure> {
    meter.pins(model.modeled_pins as u64)?;
    // CPU WA already visited every pin. Consume the same per-net bounds
    // in canonical order, retaining the original work budget on either path.
    if let Some(length) = cached {
        return length
            .is_finite()
            .then_some(length)
            .ok_or(Failure::Numerical("nonfinite_hpwl"));
    }
    let mut total = 0.0;
    for (k, net) in model.problem.nets.iter().enumerate() {
        if !(2..=model.max_net_pins).contains(&net.len()) {
            continue;
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for j in 0..net.len() {
            let at = model.pin(k, j, positions)?;
            for d in 0..2 {
                lo[d] = lo[d].min(at[d]);
                hi[d] = hi[d].max(at[d]);
            }
        }
        total += (hi[0] - lo[0]) + (hi[1] - lo[1]);
    }
    if !total.is_finite() {
        return Err(Failure::Numerical("nonfinite_hpwl"));
    }
    Ok(total)
}

fn precondition(
    model: &Model<'_>,
    out: &mut [[f64; 2]],
    wire: &[[f64; 2]],
    density: &[[f64; 2]],
    lambda: f64,
) -> Result<(), Failure> {
    for (i, g) in out.iter_mut().enumerate() {
        let denom = diagonal(model, i, lambda)?;
        for (d, x) in g.iter_mut().enumerate() {
            *x = (wire[i][d] + lambda * density[i][d]) / denom;
            if !x.is_finite() {
                return Err(Failure::Numerical("nonfinite_objective_gradient"));
            }
        }
    }
    Ok(())
}

struct Checkpoint {
    positions: Vec<[f64; 2]>,
    overflow: f64,
    length: f64,
    iteration: usize,
    value: Value,
    parameters: StageReport,
}
impl Checkpoint {
    fn improves(&self, overflow: f64, length: f64) -> bool {
        (overflow, length) < (self.overflow, self.length)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    model: &mut Model<'_>,
    density: &mut density::Density,
    initial: Vec<[f64; 2]>,
    cfg: &ElectrostaticConfig,
    meter: &mut Meter<'_>,
    report: &mut ElectrostaticReport,
    mut capture: Option<&mut Capture<'_>>,
    feedback: &mut super::super::timing::Feedback<'_, '_>,
) -> Result<Output, Failure> {
    let target = f64::from(
        cfg.overflow_target_milli
            .ok_or(Failure::Numerical("missing_overflow_target"))?,
    ) / 1000.0;
    if let Some(c) = capture.as_deref_mut() {
        c.entered(meter)?;
    }
    let n = model.objects();
    let bin = density.grid.hx.max(density.grid.hy);
    let smoothing = |o: f64| 8.0 * bin * 10f64.powf((20.0 * o.clamp(0.0, 1.0) - 11.0) / 9.0);
    let radius = bin * f64::from(cfg.max_move_bins_milli) / 1000.0;
    let (mut x, mut y) = (initial.clone(), initial);
    let (mut trial, mut next) = (x.clone(), y.clone());
    let mut scratch = wire::Scratch::default();
    let (mut wg, mut dg) = (vec![[0.0; 2]; n], vec![[0.0; 2]; n]);
    let (mut g, mut gn) = (vec![[0.0; 2]; n], vec![[0.0; 2]; n]);
    evaluate(
        model,
        density,
        &y,
        smoothing(1.0),
        (&mut wg, &mut dg, &mut scratch),
        meter,
        report,
    )?;
    let mut gamma = smoothing(density.overflow);
    let value = evaluate(
        model,
        density,
        &y,
        gamma,
        (&mut wg, &mut dg, &mut scratch),
        meter,
        report,
    )?;
    let l1 = |v: &[[f64; 2]]| v.iter().map(|p| p[0].abs() + p[1].abs()).sum::<f64>();
    // A warm solution has already spread its area. Rebuild the multiplier
    // from the live gradient norms, without repeating the clustering phase.
    let initial_weight = if model.warm {
        0.15
    } else if !model.boundary.is_empty() {
        0.001
    } else {
        8e-5
    };
    let mut lambda = (initial_weight * f64::from(cfg.density_weight_milli) / 1000.0
        * l1(&wg).max(1e-12)
        / l1(&dg).max(1e-30))
    .clamp(1e-12, 1e12);
    precondition(model, &mut g, &wg, &dg, lambda)?;
    let largest = g.iter().flatten().map(|v| v.abs()).fold(0.0, f64::max);
    let mut step = step_bound(
        0.1 * bin * f64::from(cfg.initial_step_milli) / 1000.0 / largest.max(1e-30),
        cfg,
    );
    let mut previous = hpwl(scratch.hpwl, model, &y, meter)?;
    let params = |gamma, lambda, w: &[[f64; 2]], d: &[[f64; 2]]| StageReport {
        gamma_normalized: gamma,
        density_weight: lambda,
        wire_gradient_norm: norm(w),
        density_gradient_norm: norm(d),
    };
    let mut best = Checkpoint {
        positions: y.clone(),
        length: previous,
        overflow: density.overflow,
        iteration: 0,
        value,
        parameters: params(gamma, lambda, &wg, &dg),
    };
    let mut a = 1.0f64;
    let mut pitch = cfg
        .track_pitch_dbu
        .filter(|_| super::super::congestion::enabled(cfg));
    let termination = 'solve: loop {
        if best.overflow <= target && (!model.warm || best.iteration >= 12) {
            break "overflow_target";
        }
        if meter.counts.iterations == cfg.max_iterations {
            break "iteration_horizon";
        }
        let next_a = (1.0 + (4.0 * a * a + 1.0).sqrt()) / 2.0;
        let momentum = (a - 1.0) / next_a;
        let mut retries = 0;
        let value = loop {
            if meter.counts.evaluations >= cfg.max_evaluations
                && cfg.stop_at_evaluation_cap
                && best.iteration > 0
            {
                break 'solve EVALUATION_HORIZON;
            }
            meter.work(6 * n as u64)?;
            meter.counts.line_search_trials += 1;
            for i in 0..n {
                let delta = g[i].map(|v| (step * v).clamp(-radius, radius));
                trial[i] = model.project(i, [y[i][0] - delta[0], y[i][1] - delta[1]])?;
                next[i] = model.project(
                    i,
                    std::array::from_fn(|d| trial[i][d] + momentum * (trial[i][d] - x[i][d])),
                )?;
            }
            let value = evaluate(
                model,
                density,
                &next,
                gamma,
                (&mut wg, &mut dg, &mut scratch),
                meter,
                report,
            )?;
            precondition(model, &mut gn, &wg, &dg, lambda)?;
            let (mut num, mut den) = (0.0, 0.0);
            for i in 0..n {
                for d in 0..2 {
                    num += (next[i][d] - y[i][d]).powi(2);
                    den += (gn[i][d] - g[i][d]).powi(2);
                }
            }
            let Some(predicted) = secant(num, den, step, cfg) else {
                meter.counts.secant_skips += 1;
                break value;
            };
            let accept = predicted >= 0.95 * step || retries == cfg.max_backtracks;
            step = predicted;
            if accept {
                break value;
            }
            retries += 1;
            meter.counts.backtracks += 1;
        };
        std::mem::swap(&mut x, &mut trial);
        std::mem::swap(&mut y, &mut next);
        a = next_a;
        meter.counts.iterations += 1;
        // Re-estimate routing demand once, after cells have spread enough
        // for wire crossings to be meaningful. The new charge distribution
        // defines a different energy, so restart momentum and rebase the
        // checkpoint and force at this same accepted position.
        let mut value = value;
        let reweighted = meter.counts.evaluations < cfg.max_evaluations
            && feedback.update(model, &y, density.overflow, meter, report)?;
        let inflated = if density.overflow < 0.20
            && meter.counts.evaluations < cfg.max_evaluations
            && let Some(spacing) = pitch.take()
        {
            super::super::congestion::inflate(model, &y, spacing, meter)?
        } else {
            false
        };
        let changed = reweighted || inflated;
        if changed {
            // GPU plans cache net weights. Rebuild them at the new objective.
            if reweighted {
                scratch = wire::Scratch::default();
            }
            value = evaluate(
                model,
                density,
                &y,
                gamma,
                (&mut wg, &mut dg, &mut scratch),
                meter,
                report,
            )?;
            a = 1.0;
            meter.counts.momentum_restarts += 1;
        }
        let overflow = density.overflow;
        let length = hpwl(scratch.hpwl, model, &y, meter)?;
        if changed
            || (model.warm && meter.counts.iterations <= 12)
            || best.improves(overflow, length)
        {
            best.positions.clone_from(&y);
            best.overflow = overflow;
            best.iteration = meter.counts.iterations;
            best.length = length;
            best.value = value;
            best.parameters = params(gamma, lambda, &wg, &dg);
        } else if best.overflow < 0.3 && overflow > best.overflow + 0.15 {
            break "diverged_after_checkpoint";
        }
        let growth = multiplier(previous, length);
        // Keep spreading when an unanchored cluster's wirelength grows as
        // cells fan out. The step size remains bounded by the secant test.
        let growth = if !model.boundary.is_empty() && overflow > 0.25 {
            (growth * 1.07).clamp(1.015, 1.105)
        } else if model.warm {
            growth.max(1.015)
        } else {
            growth
        };
        lambda = (lambda * growth).clamp(1e-12, 1e12);
        previous = length;
        gamma = smoothing(overflow);
        precondition(model, &mut g, &wg, &dg, lambda)?;
    };
    if let Some(c) = capture {
        c.finish_stage(
            StageObservation {
                stage: 0,
                positions: &best.positions,
                value: best.value,
                parameters: &best.parameters,
                exit: termination,
            },
            meter,
        )?;
    }
    report.stages.push(best.parameters);
    report.overflow = Some(best.overflow);
    report.checkpoint_iteration = Some(best.iteration);
    Ok(Output {
        positions: best.positions,
        termination: termination.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secant_is_finite_and_bounded_even_for_singular_curvature() {
        let c = ElectrostaticConfig::default();
        for den in [0.0, 1e-320, f64::NAN, f64::INFINITY] {
            assert_eq!(secant(1.0, den, 0.5, &c), None);
        }
        assert_eq!(secant(1.0, 1e-300, 0.5, &c), Some(2.0));
        assert_eq!(secant(1.0, 1e-300, 2.0, &c), Some(4.0));
        assert_eq!(secant(1e-300, 1.0, 1.0, &c), Some(1e-6));
    }
    #[test]
    fn zero_length_and_coincident_pins_have_a_finite_weight_schedule() {
        for h in [0.0, 1e-320, 1.0] {
            assert_eq!(multiplier(1.0, h), 1.05);
            assert!(multiplier(0.0, h).is_finite());
        }
        assert_eq!(multiplier(0.0, 1.0), 0.95);
    }
}
