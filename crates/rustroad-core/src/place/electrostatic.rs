// SPDX-License-Identifier: Apache-2.0
//! Opt-in bounded numerical targets; the common integer legalizer remains authoritative.
use super::{Interval, PinRef, PlaceConfig, PlaceLimits, PlaceProblem, PlaceResult, Work};
use crate::{Error, Rect, Result};
mod congestion;
mod density;
pub(super) mod diagnostics;
mod optimizer;
mod poisson;
pub(super) mod timing;
mod wire;

const HARD_TOTAL_WORK: u64 = 384_000_000_000;

/// Bound both the retained baseline and refinement, including 2,000
/// evaluations on 512-square grids and the admitted object interactions.
pub(super) fn bounded_limits(limits: &PlaceLimits) -> PlaceLimits {
    PlaceLimits {
        max_work: limits.max_work.min(HARD_TOTAL_WORK),
        ..limits.clone()
    }
}

fn refinement_work_limit(caller: u64, baseline: u64, additional: u64) -> u64 {
    caller
        .min(HARD_TOTAL_WORK)
        .min(baseline.saturating_add(additional))
}

/// Budgets and integer-scaled parameters for unseeded electrostatic placement.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ElectrostaticConfig {
    /// Total accepted-step horizon (1..=1000).
    pub max_iterations: usize,
    /// Every full wire/deposition/Poisson trial consumes one evaluation (1..=2000).
    pub max_evaluations: usize,
    /// Retry limit after the first trial (0..=4).
    pub max_backtracks: usize,
    /// Requested numerical workers, also bounded by the calling Rayon pool.
    pub workers: usize,
    /// Additional placement-state allowance (1..=4096 MiB).
    pub max_state_mib: u64,
    /// Movable input ceiling (at most 1,000,000).
    pub max_cells: usize,
    /// Total input pin occurrences, including repeated and unmodelled pins.
    pub max_pins: usize,
    /// Total input net records, including nets above the fanout cutoff.
    pub max_nets: usize,
    /// Free rectangles; no spacing area is subtracted a second time.
    pub max_intervals: usize,
    /// Numerical-only filler budget; zero with positive slack explicitly falls back.
    pub max_fillers: usize,
    /// Physical-area target in milli-units, at most 900.
    pub target_density_milli: u32,
    /// Enable adaptive density growth and stop at this real-cell overflow
    /// (1..=250 milli-units). Omission retains fixed-stage replay semantics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow_target_milli: Option<u32>,
    /// Three strictly decreasing smoothing lengths, in milli-bin units.
    pub smoothing_bins_milli: [u32; 3],
    /// Multiplier of the guarded gradient-norm density weight, in milli-units.
    pub density_weight_milli: u32,
    /// Initial preconditioned step, in milli-units.
    pub initial_step_milli: u32,
    /// Minimum permitted step, in micro-units.
    pub min_step_micros: u32,
    /// Maximum secant step, in milli-units.
    pub max_step_milli: u32,
    /// Maximum coordinate change per trial, in milli-bin units.
    pub max_move_bins_milli: u32,
    /// Maximum support Cartesian product for any one object (at most 262144).
    pub max_bins_per_object: usize,
    /// Counts both forward deposition and adjoint visits (at most 96000000).
    pub max_interactions_per_evaluation: usize,
    /// Cumulative forward and adjoint bin visits.
    pub max_density_interactions: u64,
    /// Cumulative wire and exact-checkpoint pin visits.
    pub max_net_pin_evaluations: u64,
    /// Cumulative separable-transform multiply-add terms.
    pub max_transform_terms: u64,
    /// Exact integer interval/bin capacity intersections.
    pub max_capacity_interactions: u64,
    /// Additional numerical work, also bounded by the original remaining work cap.
    pub max_work: u64,
    /// Deposit each cell with its mandatory row spacing, so the density target
    /// describes what the legalizer must actually fit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub spacing_aware_density: bool,
    /// Minimum electrostatic width per connected signal pin, in milli-sites
    /// (`0` disables pin-density inflation). Inflates only the density-solver
    /// footprint of pin-dense small cells so congested combinational clusters
    /// spread smoothly without manual placement blockages.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub pin_density_sites_milli: u32,
    /// Preferred track separation [x, y] from the current LEF, in DBU.
    /// Populated by the physical adapter for the fixed-pin pass only.
    #[serde(skip)]
    pub track_pitch_dbu: Option<[i64; 2]>,
    /// End at an exhausted evaluation cap with the best exact-target
    /// checkpoint, reporting `evaluation_horizon_after_checkpoint`; the common
    /// legalizer and the no-worse integer gate still decide acceptance.
    /// Set to false to require strict baseline fallback instead.
    #[serde(skip_serializing_if = "is_true")]
    pub stop_at_evaluation_cap: bool,
}
fn is_true(value: &bool) -> bool {
    *value
}
fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}
impl Default for ElectrostaticConfig {
    fn default() -> Self {
        Self {
            max_iterations: 200,
            max_evaluations: 512,
            max_backtracks: 4,
            workers: 4,
            max_state_mib: 4096,
            max_cells: 1_000_000,
            max_pins: 10_000_000,
            max_nets: 1_000_000,
            max_intervals: 1_000_000,
            max_fillers: 4096,
            target_density_milli: 600,
            overflow_target_milli: None,
            smoothing_bins_milli: [2000, 1000, 500],
            density_weight_milli: 1000,
            initial_step_milli: 1000,
            min_step_micros: 1,
            max_step_milli: 4000,
            max_move_bins_milli: 2000,
            max_bins_per_object: 262_144,
            max_interactions_per_evaluation: 96_000_000,
            max_density_interactions: 192_000_000_000,
            max_net_pin_evaluations: 32_000_000_000,
            max_transform_terms: 40_000_000_000,
            max_capacity_interactions: 256_000_000,
            max_work: 384_000_000_000,
            spacing_aware_density: false,
            pin_density_sites_milli: 0,
            track_pitch_dbu: None,
            stop_at_evaluation_cap: true,
        }
    }
}
impl ElectrostaticConfig {
    // Reject oversized designs before computing a legacy baseline. These are
    // input limits, unlike optimization budgets that can expire mid-refinement.
    pub(super) fn validate_capacity(&self, problem: &PlaceProblem) -> Result<()> {
        for (limit, count, cap) in [
            ("max_cells", problem.widths.len(), self.max_cells),
            ("max_nets", problem.nets.len(), self.max_nets),
        ] {
            if count > cap {
                return Err(super::budget(&format!(
                    "ELECTROSTATIC_CAPACITY: {limit} exceeded ({count} > {cap})"
                )));
            }
        }
        Ok(())
    }

    /// Validate numerical parameters and resource ceilings before placement.
    pub fn validate(&self) -> Result<()> {
        for (v, cap) in [
            (self.max_iterations, 1000),
            (self.max_evaluations, 2000),
            (self.workers, 16),
            (self.max_cells, 1_000_000),
            (self.max_pins, 10_000_000),
            (self.max_nets, 1_000_000),
            (self.max_intervals, 1_000_000),
            (self.max_bins_per_object, 262_144),
            (self.max_interactions_per_evaluation, 96_000_000),
        ] {
            if v == 0 || v > cap {
                return Err(super::invalid("electrostatic limit outside hard bounds"));
            }
        }
        if self.max_backtracks > 4
            || self.max_fillers > 4096
            || self.max_state_mib == 0
            || self.max_state_mib > 4096
            || !(1..=900).contains(&self.target_density_milli)
            || self
                .overflow_target_milli
                .is_some_and(|v| !(1..=250).contains(&v))
            || !(1..=16_000).contains(&self.density_weight_milli)
            || self
                .smoothing_bins_milli
                .iter()
                .any(|x| !(1..=16_000).contains(x))
            || !self.smoothing_bins_milli.windows(2).all(|w| w[0] > w[1])
            || self.initial_step_milli == 0
            || self.initial_step_milli > self.max_step_milli
            || self.max_step_milli > 16_000
            || self.min_step_micros == 0
            || u64::from(self.min_step_micros) > 1000 * u64::from(self.initial_step_milli)
            || !(1..=16_000).contains(&self.max_move_bins_milli)
            || self.pin_density_sites_milli > 16_000
        {
            return Err(super::invalid("electrostatic numerical parameter"));
        }
        for (v, cap) in [
            (self.max_density_interactions, 192_000_000_000),
            (self.max_net_pin_evaluations, 32_000_000_000),
            (self.max_transform_terms, 40_000_000_000),
            (self.max_capacity_interactions, 256_000_000),
            (self.max_work, 384_000_000_000),
        ] {
            if v == 0 || v > cap {
                return Err(super::invalid("electrostatic cumulative limit"));
            }
        }
        Ok(())
    }
}
/// Actual bounded numerical work; no count implies a physical signoff verdict.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Counters {
    pub iterations: usize,
    pub evaluations: usize,
    pub line_search_trials: usize,
    pub backtracks: usize,
    pub momentum_restarts: usize,
    pub secant_skips: usize,
    pub pin_evaluations: u64,
    pub density_interactions: u64,
    pub transform_terms: u64,
    pub capacity_interactions: u64,
    /// Peak estimated demand in thousandths of one track family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub congestion_peak_milli: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inflated_cells: Option<usize>,
    /// Additional charge in millionths of initial movable charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred_ppm: Option<u64>,
}
/// One stage has fixed smoothing and density weight.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StageReport {
    pub gamma_normalized: f64,
    pub density_weight: f64,
    pub wire_gradient_norm: f64,
    pub density_gradient_norm: f64,
}
/// Prototype outcome, including explicit fallback and numerical diagnostics.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ElectrostaticReport {
    pub status: String,
    pub reason: String,
    pub termination: String,
    pub workers: usize,
    pub numerical_fillers: usize,
    pub grid: [usize; 2],
    /// Overflow and iteration refer to the returned numerical checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_iteration: Option<usize>,
    pub state_estimate_bytes: Option<u64>,
    pub state_limit_bytes: u64,
    pub baseline_work: u64,
    pub numerical_and_candidate_work: u64,
    pub baseline_hpwl_dbu: u64,
    pub baseline_weighted_hpwl_milli: Option<u64>,
    pub candidate_hpwl_dbu: Option<u64>,
    pub candidate_weighted_hpwl_milli: Option<u64>,
    pub maximum_mass_residual: Option<f64>,
    pub maximum_poisson_residual: Option<f64>,
    pub counts: Counters,
    pub stages: Vec<StageReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timing_updates: Vec<timing::TimingUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_device: Option<String>,
}
#[derive(Clone, Copy, Debug)]
enum Failure {
    Budget(&'static str),
    Numerical(&'static str),
    NoStep(&'static str),
}
impl Failure {
    fn status(self) -> &'static str {
        match self {
            Self::Budget(_) => "fallback_budget",
            Self::Numerical(_) => "fallback_numerical",
            Self::NoStep(_) => "fallback_line_search",
        }
    }
    fn reason(self) -> &'static str {
        match self {
            Self::Budget(s) | Self::Numerical(s) | Self::NoStep(s) => s,
        }
    }
}
struct Meter<'a> {
    config: &'a ElectrostaticConfig,
    counts: &'a mut Counters,
    work: &'a mut Work,
    start_work: u64,
    current_interactions: usize,
}
impl Meter<'_> {
    fn work(&mut self, n: u64) -> std::result::Result<(), Failure> {
        if n > self
            .config
            .max_work
            .saturating_sub(self.work.used.saturating_sub(self.start_work))
            || n > self.work.max.saturating_sub(self.work.used)
        {
            return Err(Failure::Budget("max_work"));
        }
        self.work.add(n).map_err(|_| Failure::Budget("max_work"))
    }
    fn evaluation(&mut self) -> std::result::Result<(), Failure> {
        if self.counts.evaluations >= self.config.max_evaluations {
            return Err(Failure::Budget("max_evaluations"));
        }
        self.work(1)?;
        self.counts.evaluations += 1;
        self.current_interactions = 0;
        Ok(())
    }
    fn pins(&mut self, n: u64) -> std::result::Result<(), Failure> {
        if n > self
            .config
            .max_net_pin_evaluations
            .saturating_sub(self.counts.pin_evaluations)
        {
            return Err(Failure::Budget("max_net_pin_evaluations"));
        }
        self.work(n)?;
        self.counts.pin_evaluations += n;
        Ok(())
    }
    fn transforms(&mut self, n: u64) -> std::result::Result<(), Failure> {
        if n > self
            .config
            .max_transform_terms
            .saturating_sub(self.counts.transform_terms)
        {
            return Err(Failure::Budget("max_transform_terms"));
        }
        self.work(n)?;
        self.counts.transform_terms += n;
        Ok(())
    }
    fn capacity(&mut self, n: u64) -> std::result::Result<(), Failure> {
        if n > self
            .config
            .max_capacity_interactions
            .saturating_sub(self.counts.capacity_interactions)
        {
            return Err(Failure::Budget("max_capacity_interactions"));
        }
        self.work(n)?;
        self.counts.capacity_interactions += n;
        Ok(())
    }
    #[inline]
    fn interactions(&mut self, n: usize) -> std::result::Result<(), Failure> {
        if n > self.config.max_bins_per_object
            || n > self
                .config
                .max_interactions_per_evaluation
                .saturating_sub(self.current_interactions)
            || n as u64
                > self
                    .config
                    .max_density_interactions
                    .saturating_sub(self.counts.density_interactions)
        {
            return Err(Failure::Budget("density_interactions"));
        }
        self.work(n as u64)?;
        self.current_interactions += n;
        self.counts.density_interactions += n as u64;
        Ok(())
    }
}
#[derive(Clone, Copy)]
struct Domain {
    origin: [i64; 2],
    size: [i64; 2],
    scale: i64,
    extent: [f64; 2],
}
impl Domain {
    fn new(region: Rect) -> std::result::Result<Self, Failure> {
        let (w, h) = (
            i128::from(region.ux) - i128::from(region.lx),
            i128::from(region.uy) - i128::from(region.ly),
        );
        if w <= 0 || h <= 0 || w > 1i128 << 52 || h > 1i128 << 52 {
            return Err(Failure::Numerical("unsupported_exact_core_extent"));
        }
        let size = [w as i64, h as i64];
        let scale = size[0].max(size[1]);
        Ok(Self {
            origin: [region.lx, region.ly],
            size,
            scale,
            extent: [size[0] as f64 / scale as f64, size[1] as f64 / scale as f64],
        })
    }
    fn relative(&self, p: [i64; 2]) -> std::result::Result<[i64; 2], Failure> {
        let delta = [
            i128::from(p[0]) - i128::from(self.origin[0]),
            i128::from(p[1]) - i128::from(self.origin[1]),
        ];
        if delta.iter().any(|x| x.abs() > 1i128 << 52) {
            return Err(Failure::Numerical("unsupported_exact_coordinate"));
        }
        Ok([delta[0] as i64, delta[1] as i64])
    }
}
struct Model<'a> {
    problem: &'a PlaceProblem,
    domain: Domain,
    real: usize,
    fillers: usize,
    bodies: Vec<density::Body>,
    degree: Vec<f64>,
    weights: Vec<u32>,
    max_net_pins: usize,
    modeled_pins: usize,
    total_pins: usize,
    target_density: f64,
    workers: usize,
    use_gpu_wa: bool,
    warm: bool,
    boundary: Vec<(usize, usize)>,
}
impl Model<'_> {
    fn weight(&self, k: usize) -> u32 {
        self.weights
            .get(k)
            .copied()
            .unwrap_or_else(|| self.problem.weight(k))
    }
    fn objects(&self) -> usize {
        self.real + self.fillers
    }
    fn shape(&self, i: usize) -> density::Body {
        self.bodies[i]
    }
    #[inline]
    fn project(&self, i: usize, p: [f64; 2]) -> std::result::Result<[f64; 2], Failure> {
        if p.iter().any(|x| !x.is_finite()) {
            return Err(Failure::Numerical("nonfinite_position"));
        }
        let density::Body {
            width: deposited,
            height: h,
            ..
        } = self.shape(i);
        // A cell may touch the core edge: spacing separates neighbours only.
        let w = if i < self.real {
            self.problem.widths[i] as f64 / self.domain.scale as f64
        } else {
            deposited
        };
        let lo = [w / 2.0, h / 2.0];
        let hi = [
            self.domain.extent[0] - w / 2.0,
            self.domain.extent[1] - h / 2.0,
        ];
        if lo[0] > hi[0] || lo[1] > hi[1] {
            return Err(Failure::Numerical("object_larger_than_core"));
        }
        Ok([p[0].clamp(lo[0], hi[0]), p[1].clamp(lo[1], hi[1])])
    }
    #[inline]
    fn pin(
        &self,
        k: usize,
        j: usize,
        positions: &[[f64; 2]],
    ) -> std::result::Result<[f64; 2], Failure> {
        match self.problem.nets[k][j] {
            PinRef::Cell(c) => {
                // Global variables have no legal row yet. Keep the N-frame
                // offset continuous until legalization chooses a row.
                let at = positions
                    .get(c as usize)
                    .ok_or(Failure::Numerical("pin_index"))?;
                let [dx, dy] = self.problem.geometry.offset(k, j);
                let scale = self.domain.scale as f64;
                Ok([at[0] + dx as f64 / scale, at[1] + dy as f64 / scale])
            }
            PinRef::Fixed(p) => {
                let p = self.domain.relative(p)?;
                let scale = self.domain.scale as f64;
                Ok([p[0] as f64 / scale, p[1] as f64 / scale])
            }
        }
    }
    fn lower_left(&self, positions: &[[f64; 2]]) -> std::result::Result<Vec<[i64; 2]>, Failure> {
        let scale = self.domain.scale as f64;
        positions[..self.real]
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let lo = [
                    p[0] * scale - self.problem.widths[i] as f64 / 2.0,
                    p[1] * scale - self.problem.row_height as f64 / 2.0,
                ];
                if lo
                    .iter()
                    .any(|x| !x.is_finite() || x.abs() > (1u64 << 52) as f64)
                {
                    return Err(Failure::Numerical("target_conversion"));
                }
                Ok([lo[0].round() as i64, lo[1].round() as i64])
            })
            .collect()
    }
}
fn translated(
    problem: &PlaceProblem,
    domain: Domain,
) -> std::result::Result<PlaceProblem, Failure> {
    let intervals = problem
        .intervals
        .iter()
        .map(|iv| {
            let lo = domain.relative([iv.lx, iv.y])?;
            let hi = domain.relative([iv.ux, iv.y])?;
            Ok(Interval {
                lx: lo[0],
                ux: hi[0],
                y: lo[1],
            })
        })
        .collect::<std::result::Result<Vec<_>, Failure>>()?;
    let nets = problem
        .nets
        .iter()
        .map(|net| {
            net.iter()
                .map(|pin| match *pin {
                    PinRef::Cell(c) => Ok(PinRef::Cell(c)),
                    PinRef::Fixed(p) => Ok(PinRef::Fixed(domain.relative(p)?)),
                })
                .collect()
        })
        .collect::<std::result::Result<Vec<_>, Failure>>()?;
    Ok(PlaceProblem {
        geometry: super::PinGeometry {
            offsets: problem.geometry.offsets.clone(),
            rows: problem
                .geometry
                .rows
                .iter()
                .map(|&(y, o)| Ok((domain.relative([domain.origin[0], y])?[1], o)))
                .collect::<std::result::Result<_, Failure>>()?,
        },
        widths: problem.widths.clone(),
        row_height: problem.row_height,
        site: problem.site,
        gap: problem.gap,
        weights: problem.weights.clone(),
        nets,
        intervals,
    })
}
fn exact_objective(
    problem: &PlaceProblem,
    positions: &[[i64; 2]],
) -> std::result::Result<(u64, u64), Failure> {
    let (mut raw, mut weighted) = (0u128, 0u128);
    for (k, net) in problem.nets.iter().enumerate() {
        if net.len() < 2 {
            continue;
        }
        let (mut lo, mut hi) = ([i128::MAX; 2], [i128::MIN; 2]);
        for j in 0..net.len() {
            let p = problem.pin_at(k, j, positions).map(i128::from);
            for d in 0..2 {
                lo[d] = lo[d].min(p[d]);
                hi[d] = hi[d].max(p[d]);
            }
        }
        let length = ((hi[0] - lo[0]) + (hi[1] - lo[1])) as u128;
        raw += length;
        weighted += length * u128::from(problem.weight(k));
    }
    Ok((
        u64::try_from(raw).map_err(|_| Failure::Numerical("hpwl_range"))?,
        u64::try_from(weighted).map_err(|_| Failure::Numerical("weighted_hpwl_range"))?,
    ))
}

fn estimate(
    problem: &PlaceProblem,
    cfg: &ElectrostaticConfig,
) -> std::result::Result<(u64, usize), Failure> {
    let n = problem.widths.len();
    if problem.intervals.len() > cfg.max_intervals {
        return Err(Failure::Budget("max_intervals"));
    }
    let pins = problem
        .nets
        .iter()
        .try_fold(0usize, |n, net| n.checked_add(net.len()))
        .ok_or(Failure::Budget("max_pins"))?;
    if pins > cfg.max_pins {
        return Err(Failure::Budget("max_pins"));
    }
    // Includes the retained baseline, translated integer view, checkpoint and
    // all coordinate/gradient histories. No allocation scales as cells*bins.
    let bins = density::grid_side(n).pow(2) as u64;
    let bytes = congestion::state_bytes(cfg)
        + 288 * (n + cfg.max_fillers) as u64
        + 80 * bins
        + 16 * problem.geometry.rows.len() as u64
        + 96 * pins as u64
        + 96 * problem.nets.len() as u64
        + 112 * problem.intervals.len() as u64
        + (1 << 20);
    if bytes > cfg.max_state_mib * (1 << 20) {
        return Err(Failure::Budget("max_state_mib"));
    }
    Ok((bytes, pins))
}
pub(super) fn interval_region(problem: &PlaceProblem) -> Result<Rect> {
    let first = problem
        .intervals
        .first()
        .ok_or_else(|| super::invalid("electrostatic empty intervals"))?;
    let (mut lx, mut ux, mut ly, mut uy) = (
        first.lx,
        first.ux,
        first.y,
        i128::from(first.y) + i128::from(problem.row_height),
    );
    for v in &problem.intervals {
        lx = lx.min(v.lx);
        ux = ux.max(v.ux);
        ly = ly.min(v.y);
        uy = uy.max(i128::from(v.y) + i128::from(problem.row_height));
    }
    Ok(Rect {
        lx,
        ux,
        ly,
        uy: i64::try_from(uy).map_err(|_| super::invalid("electrostatic core extent"))?,
    })
}
fn prepare_model<'a>(
    problem: &'a PlaceProblem,
    config: &PlaceConfig,
    domain: Domain,
    pins: usize,
    workers: usize,
) -> std::result::Result<Model<'a>, Failure> {
    let cfg = config
        .electrostatic
        .as_ref()
        .ok_or(Failure::Numerical("missing_mode"))?;
    let n = problem.widths.len();
    let scale = domain.scale as f64;
    let padding = if cfg.spacing_aware_density {
        problem.gap
    } else {
        0
    };
    let pin_counts = if cfg.pin_density_sites_milli > 0 {
        let mut counts = vec![0u32; n];
        // A single cell terminal still consumes pin access when its
        // boundary port is free in the first I/O planning pass.
        for net in &problem.nets {
            for pin in net {
                if let PinRef::Cell(c) = *pin {
                    let idx = c as usize;
                    if idx < n {
                        counts[idx] = counts[idx].saturating_add(1);
                    }
                }
            }
        }
        Some(counts)
    } else {
        None
    };
    let max_body_width = i128::from(domain.size[0]);
    let bodies: Vec<_> = problem
        .widths
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let mut deposited = i128::from(*w) + i128::from(padding);
            if let Some(counts) = pin_counts.as_deref() {
                let pin_w = (i128::from(counts[i])
                    * i128::from(problem.site)
                    * i128::from(cfg.pin_density_sites_milli)
                    + 999)
                    / 1000;
                deposited = deposited.max(pin_w).min(max_body_width);
            }
            density::Body {
                width: deposited as f64 / scale,
                height: problem.row_height as f64 / scale,
                area: (deposited * i128::from(problem.row_height)) as f64 / (scale * scale),
            }
        })
        .collect();
    if bodies.iter().any(|a| !a.area.is_finite() || a.area <= 0.0) {
        return Err(Failure::Numerical("cell_area"));
    }
    let mut degree = vec![0.0; n + cfg.max_fillers];
    let mut modeled_pins = 0;
    for (k, net) in problem.nets.iter().enumerate() {
        if net.len() < 2 || net.len() > config.max_net_pins {
            continue;
        }
        modeled_pins += net.len();
        let weight = f64::from(problem.weight(k)) / 1000.0;
        for pin in net {
            if let PinRef::Cell(c) = *pin {
                degree[c as usize] += weight;
            }
        }
    }
    Ok(Model {
        problem,
        domain,
        real: n,
        fillers: 0,
        bodies,
        degree,
        weights: Vec::new(),
        max_net_pins: config.max_net_pins.min(pins),
        modeled_pins,
        total_pins: pins,
        target_density: f64::from(cfg.target_density_milli) / 1000.0,
        workers,
        use_gpu_wa: false,
        warm: false,
        boundary: if config.optimize_io {
            problem
                .nets
                .iter()
                .enumerate()
                .filter_map(|(k, net)| match net.as_slice() {
                    [PinRef::Cell(c)] => Some((k, *c as usize)),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        },
    })
}
fn initial_positions(
    model: &mut Model<'_>,
    baseline: &[[i64; 2]],
    density: &density::Density,
    cfg: &ElectrostaticConfig,
) -> std::result::Result<Vec<[f64; 2]>, Failure> {
    let scale = model.domain.scale as f64;
    let mut positions = Vec::with_capacity(model.real + cfg.max_fillers);
    for (i, p) in baseline.iter().enumerate() {
        positions.push(model.project(
            i,
            [
                (p[0] as f64 + model.problem.widths[i] as f64 / 2.0) / scale,
                (p[1] as f64 + model.problem.row_height as f64 / 2.0) / scale,
            ],
        )?);
    }
    let free = density.capacity.iter().sum::<f64>();
    let real = model.bodies.iter().map(|b| b.area).sum::<f64>();
    let slack = (model.target_density * free - real).max(0.0);
    if !slack.is_finite() {
        return Err(Failure::Numerical("filler_charge"));
    }
    if slack > 1e-20 {
        if cfg.max_fillers == 0 {
            return Err(Failure::Budget("max_fillers"));
        }
        model.fillers = cfg.max_fillers;
        let area = slack / model.fillers as f64;
        let fraction = (area / (model.domain.extent[0] * model.domain.extent[1])).sqrt();
        let body = density::Body {
            width: model.domain.extent[0] * fraction,
            height: model.domain.extent[1] * fraction,
            area,
        };
        model
            .bodies
            .try_reserve_exact(model.fillers)
            .map_err(|_| Failure::Budget("filler_allocation"))?;
        model.bodies.resize(model.real + model.fillers, body);
        let (mut bin, mut before) = (0usize, 0.0);
        for k in 0..model.fillers {
            let target = (k as f64 + 0.5) * free / model.fillers as f64;
            while bin + 1 < density.capacity.len() && before + density.capacity[bin] < target {
                before += density.capacity[bin];
                bin += 1;
            }
            if density.capacity[bin] <= 0.0 {
                return Err(Failure::Numerical("filler_capacity"));
            }
            positions.push(model.project(
                model.real + k,
                [
                    (bin / density.grid.ny) as f64 * density.grid.hx + density.grid.hx / 2.0,
                    (bin % density.grid.ny) as f64 * density.grid.hy + density.grid.hy / 2.0,
                ],
            )?);
        }
    }
    Ok(positions)
}
fn admit_evaluations(
    model: &Model<'_>,
    density: &density::Density,
    cfg: &ElectrostaticConfig,
    meter: &mut Meter<'_>,
    base_bytes: u64,
) -> std::result::Result<(u64, u64), Failure> {
    let mut interactions = 0u64;
    let mut weight_bytes = 0u64;
    meter.work(model.objects() as u64)?;
    for i in 0..model.objects() {
        let density::Body {
            width: w,
            height: h,
            ..
        } = model.shape(i);
        let n = density::interaction_bound(w, h, &density.grid);
        weight_bytes += density::weight_bytes(w, h, &density.grid);
        if n > cfg.max_bins_per_object {
            return Err(Failure::Budget("max_bins_per_object"));
        }
        interactions = interactions
            .checked_add(n as u64 * 2)
            .ok_or(Failure::Budget("interaction_bound"))?;
    }
    let bytes = base_bytes.saturating_add(weight_bytes);
    if bytes > cfg.max_state_mib * (1 << 20) {
        return Err(Failure::Budget("max_state_mib"));
    }
    if interactions > cfg.max_interactions_per_evaluation as u64 {
        return Err(Failure::Budget("max_interactions_per_evaluation"));
    }
    let evals = cfg.max_evaluations as u64;
    let extra = congestion::enabled(cfg);
    let pin_bound = (model.modeled_pins as u64)
        .saturating_mul(evals + u64::from(extra))
        .saturating_add((model.total_pins as u64).saturating_mul(cfg.max_iterations as u64 + 3));
    let density_bound = interactions.saturating_mul(evals);
    let transform_bound = density.grid.terms().saturating_mul(evals);
    if pin_bound
        > cfg
            .max_net_pin_evaluations
            .saturating_sub(meter.counts.pin_evaluations)
    {
        return Err(Failure::Budget("requested_net_pin_evaluations"));
    }
    if density_bound
        > cfg
            .max_density_interactions
            .saturating_sub(meter.counts.density_interactions)
    {
        return Err(Failure::Budget("requested_density_interactions"));
    }
    if transform_bound
        > cfg
            .max_transform_terms
            .saturating_sub(meter.counts.transform_terms)
    {
        return Err(Failure::Budget("requested_transform_terms"));
    }
    let work = pin_bound
        .saturating_add(if extra { congestion::work(model) } else { 0 })
        .saturating_add(density_bound)
        .saturating_add(transform_bound)
        .saturating_add(
            evals.saturating_mul(density.grid.bins() as u64 * 11 + 1 + model.objects() as u64 * 6),
        )
        .saturating_add((cfg.max_iterations as u64).saturating_mul(model.objects() as u64 * 20));
    if work
        > cfg
            .max_work
            .saturating_sub(meter.work.used.saturating_sub(meter.start_work))
        || work > meter.work.max.saturating_sub(meter.work.used)
    {
        return Err(Failure::Budget("requested_evaluation_work"));
    }
    Ok((work, bytes))
}
fn legal_error(error: Error) -> Failure {
    match error {
        Error::Budget(_) => Failure::Budget("candidate_legalizer_work"),
        _ => Failure::NoStep("candidate_legalizer"),
    }
}
pub(super) fn refine_with_device(
    problem: &PlaceProblem,
    config: &PlaceConfig,
    limits: &PlaceLimits,
    baseline: (PlaceResult, bool),
    region: Option<Rect>,
    device: rusteda_compute::device::DeviceChoice,
    feedback: Option<&mut timing::TimingFeedback<'_>>,
) -> Result<PlaceResult> {
    refine_observed(
        problem, config, limits, baseline, region, device, None, feedback,
    )
}

#[allow(clippy::too_many_arguments)]
fn refine_observed(
    problem: &PlaceProblem,
    config: &PlaceConfig,
    limits: &PlaceLimits,
    (mut baseline, warm): (PlaceResult, bool),
    region: Option<Rect>,
    device: rusteda_compute::device::DeviceChoice,
    mut capture: Option<&mut diagnostics::Capture<'_>>,
    callback: Option<&mut timing::TimingFeedback<'_>>,
) -> Result<PlaceResult> {
    let mut feedback = timing::Feedback {
        callback,
        error: None,
    };
    use rusteda_compute::device::{DeviceChoice, WorkloadProfile, select_device};
    use rusteda_compute::{BackendKind, GpuRuntime, InputOrigin};

    let cfg = config
        .electrostatic
        .as_ref()
        .ok_or_else(|| super::invalid("missing electrostatic config"))?;
    let baseline_work = baseline.work;
    let mut report = ElectrostaticReport {
        status: "fallback".into(),
        reason: String::new(),
        termination: String::new(),
        workers: 0,
        numerical_fillers: 0,
        grid: [density::grid_side(problem.widths.len()); 2],
        overflow: None,
        checkpoint_iteration: None,
        state_estimate_bytes: None,
        state_limit_bytes: cfg.max_state_mib * (1 << 20),
        baseline_work,
        numerical_and_candidate_work: 0,
        baseline_hpwl_dbu: baseline.hpwl,
        baseline_weighted_hpwl_milli: None,
        candidate_hpwl_dbu: None,
        candidate_weighted_hpwl_milli: None,
        maximum_mass_residual: None,
        maximum_poisson_residual: None,
        counts: Counters::default(),
        stages: Vec::new(),
        timing_updates: Vec::new(),
        compute_device: None,
    };
    if problem.widths.is_empty() {
        report.status = "not_applied_empty".into();
        report.reason = "no_movable_cells".into();
        report.termination = "empty".into();
        baseline.electrostatic = Some(report);
        return Ok(baseline);
    }
    // Resolve accelerator choice up front so an explicit unavailable GPU (e.g. `--device cuda`)
    // fails cleanly rather than being swallowed into an electrostatic fallback.
    let approx_pins: usize = problem
        .nets
        .iter()
        .filter(|net| (2..=config.max_net_pins).contains(&net.len()))
        .map(Vec::len)
        .sum();
    let gpu_wa_available = GpuRuntime::Metal.compiled()
        && approx_pins > 0
        && u32::try_from(problem.widths.len().saturating_add(1)).is_ok()
        && u32::try_from(approx_pins).is_ok();
    let eff_workers = cfg.workers.min(rayon::current_num_threads());
    let profile = WorkloadProfile::electrostatic_place(
        problem.widths.len(),
        approx_pins,
        cfg.max_evaluations,
        eff_workers,
        gpu_wa_available,
    );
    let decision = select_device(device, &profile)
        .map_err(|e| Error::Invalid(format!("{}: {e}", e.envelope_code(InputOrigin::Lowered))))?;
    let use_gpu_wa =
        decision.uses_gpu() && matches!(decision.selected, BackendKind::Metal | BackendKind::Gpu);
    if device != DeviceChoice::Cpu {
        report.compute_device = Some(decision.summary_line());
    }
    let mut counts = Counters::default();
    let mut work = Work {
        held: 0,
        used: baseline_work,
        // Common retarget/legalizer/detail helpers charge this same counter.
        // Their work must obey the configured additional cap as well.
        max: refinement_work_limit(limits.max_work, baseline_work, cfg.max_work),
    };
    let mut accepted = None;
    let attempt = (|| -> std::result::Result<(), Failure> {
        let mut meter = Meter {
            config: cfg,
            counts: &mut counts,
            work: &mut work,
            start_work: baseline_work,
            current_interactions: 0,
        };
        meter.work(problem.nets.len() as u64)?;
        let (bytes, pins) = estimate(problem, cfg)?;
        report.state_estimate_bytes = Some(bytes);
        let region = match region {
            Some(r) => r,
            None => interval_region(problem).map_err(|_| Failure::Numerical("core_extent"))?,
        };
        let domain = Domain::new(region)?;
        meter.work(
            (pins + problem.widths.len() + problem.nets.len() + problem.intervals.len()) as u64,
        )?;
        let shifted = translated(problem, domain)?;
        let relative_domain = Domain {
            origin: [0, 0],
            ..domain
        };
        let workers = cfg.workers.min(rayon::current_num_threads());
        report.workers = workers;
        let local_baseline = baseline
            .positions
            .iter()
            .map(|p| domain.relative(*p))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        meter.pins(pins as u64)?;
        meter.work((problem.widths.len() + problem.nets.len()) as u64)?;
        let mut model = prepare_model(&shifted, config, relative_domain, pins, workers)?;
        model.use_gpu_wa = use_gpu_wa;
        model.warm = warm;
        meter.pins(pins as u64)?;
        let base_cost = exact_objective(&shifted, &local_baseline)?;
        report.baseline_hpwl_dbu = base_cost.0;
        report.baseline_weighted_hpwl_milli = Some(base_cost.1);
        if let Some(capture) = capture.as_deref_mut() {
            capture.observe_known(
                diagnostics::Label {
                    name: "legacy_baseline",
                    stage: None,
                    phase: diagnostics::DiagnosticPhase::SourceBaseline,
                },
                &baseline.positions,
                diagnostics::NativeCost {
                    hpwl_dbu: base_cost.0,
                    weighted_hpwl_milli: base_cost.1,
                },
                &meter,
            )?;
        }
        let mut density = density::Density::new(&model, &mut meter)?;
        report.grid = [density.grid.nx, density.grid.ny];
        meter.work((problem.widths.len() + cfg.max_fillers + density.grid.bins()) as u64)?;
        let mut initial = initial_positions(&mut model, &local_baseline, &density, cfg)?;
        if model.lower_left(&initial)? != local_baseline {
            return Err(Failure::Numerical("normalization_roundtrip"));
        }
        drop(local_baseline);
        if !warm && cfg.overflow_target_milli.is_some() {
            // The legal baseline remains available for rollback. Start the
            // accelerated solve at the overlapping wire-only equilibrium.
            let (region, mut centres) = super::initial_centres(&shifted).map_err(legal_error)?;
            for _ in 0..if model.boundary.is_empty() { 8 } else { 3 } {
                super::quadratic(&shifted, config, &mut centres, None, region, meter.work)
                    .map_err(legal_error)?;
            }
            let scale = model.domain.scale as f64;
            for (i, p) in centres.into_iter().enumerate() {
                initial[i] = model.project(i, p.map(|x| x / scale))?;
            }
        }
        report.numerical_fillers = model.fillers;
        let (admitted_work, bytes) = admit_evaluations(&model, &density, cfg, &mut meter, bytes)?;
        report.state_estimate_bytes = Some(bytes);
        if let Some(capture) = capture.as_deref_mut() {
            let hold = diagnostics::Capture::hold_units(model.objects())?;
            let required = admitted_work
                .checked_add(cfg.max_evaluations as u64)
                .and_then(|n| n.checked_add(hold))
                .ok_or(Failure::Budget("diagnostic_admission_overflow"))?;
            if required > meter.work.max.saturating_sub(meter.work.used)
                || required
                    > cfg
                        .max_work
                        .saturating_sub(meter.work.used.saturating_sub(baseline_work))
            {
                return Err(Failure::Budget(
                    "diagnostic_requested_evaluation_and_capture_work",
                ));
            }
            let extra = (model.objects() as u64)
                .checked_mul(48)
                .and_then(|n| n.checked_add((model.real as u64).checked_mul(48)?))
                .and_then(|n| n.checked_add(128 << 10))
                .ok_or(Failure::Budget("diagnostic_state_overflow"))?;
            capture.state_bytes = bytes
                .checked_add(extra)
                .filter(|n| *n <= cfg.max_state_mib * (1 << 20))
                .ok_or(Failure::Budget("diagnostic_state_admission"))?;
            meter
                .work
                .reserve(hold)
                .map_err(|_| Failure::Budget("diagnostic_work_hold"))?;
            capture.objects = Some(model.objects());
        }
        let outcome = optimizer::run(
            &mut model,
            &mut density,
            initial,
            cfg,
            &mut meter,
            &mut report,
            capture.as_deref_mut(),
            &mut feedback,
        )?;
        if let Some(capture) = capture.as_deref_mut() {
            capture.released = meter.work.release_reserved();
        }
        report.termination = outcome.termination;
        let scale = model.domain.scale as f64;
        let mut targets: Vec<[f64; 2]> = outcome.positions[..model.real]
            .iter()
            .map(|p| [p[0] * scale, p[1] * scale])
            .collect();
        drop(density);
        let mut anchored = 0;
        if config.retarget_isolated {
            let anchors = super::isolated_targets(&shifted, config.max_net_pins, meter.work)
                .map_err(legal_error)?;
            for (t, a) in targets.iter_mut().zip(anchors) {
                if let Some(a) = a {
                    *t = a;
                    anchored += 1;
                }
            }
        }
        let global: Vec<[i64; 2]> = targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                [
                    (t[0] - shifted.widths[i] as f64 / 2.0).round() as i64,
                    (t[1] - shifted.row_height as f64 / 2.0).round() as i64,
                ]
            })
            .collect();
        meter.pins(pins as u64)?;
        let global_hpwl = exact_objective(&shifted, &global)?.0;
        let mut legal =
            super::legalize(&shifted, &targets, None, meter.work).map_err(legal_error)?;
        super::detailed(
            &shifted,
            &mut legal,
            config.detailed_passes,
            config.max_net_pins,
            None,
            meter.work,
        )
        .map_err(legal_error)?;
        super::check_legal(&shifted, &legal).map_err(legal_error)?;
        meter.pins(pins as u64)?;
        let candidate_cost = exact_objective(&shifted, &legal)?;
        report.candidate_hpwl_dbu = Some(candidate_cost.0);
        report.candidate_weighted_hpwl_milli = Some(candidate_cost.1);
        if candidate_cost.0 > base_cost.0 || candidate_cost.1 > base_cost.1 {
            report.status = "fallback_no_improvement".into();
            report.reason = "post_legalization_exact_objective".into();
            if capture.is_none() {
                return Ok(());
            }
        } else {
            for p in &mut legal {
                for (d, value) in p.iter_mut().enumerate() {
                    *value = i64::try_from(i128::from(*value) + i128::from(domain.origin[d]))
                        .map_err(|_| Failure::Numerical("published_coordinate_range"))?;
                }
            }
            super::check_legal(problem, &legal).map_err(legal_error)?;
            accepted = Some((legal, candidate_cost.0, global_hpwl, anchored));
            report.status = "accepted_no_worse".into();
            report.reason = "exact_integer_objective_gate".into();
        }
        if let Some(capture) = capture.as_deref_mut() {
            capture.reference_work = meter.work.used;
            capture.reference_counts = meter.counts.clone();
            let reference = accepted
                .as_ref()
                .map_or(baseline.positions.as_slice(), |result| result.0.as_slice());
            capture.emit_global(
                diagnostics::Label {
                    name: "default",
                    stage: None,
                    phase: diagnostics::DiagnosticPhase::DefaultSelected,
                },
                reference,
                problem,
                &mut meter,
            )?;
            capture.replay(
                diagnostics::TrialContext {
                    model: &model,
                    global_problem: problem,
                    config,
                    origin: domain.origin,
                },
                &mut meter,
            )?;
        }
        Ok(())
    })();
    if let Some(capture) = capture.as_deref_mut() {
        capture.released = capture
            .released
            .checked_add(work.release_reserved())
            .ok_or_else(|| super::budget("diagnostic hold settlement overflow"))?;
        capture.final_work = work.used;
        capture.final_counts = counts.clone();
    }
    if let Some(error) = feedback.error {
        return Err(error);
    }
    if let Err(failure) = attempt {
        if capture.is_some() {
            return Err(match failure {
                Failure::Budget(reason) => {
                    super::budget(&format!("diagnostic unverified: {reason}"))
                }
                _ => super::invalid(&format!("diagnostic unverified: {}", failure.reason())),
            });
        }
        report.status = failure.status().into();
        report.reason = failure.reason().into();
        report.termination = failure.reason().into();
    }
    let reference_work = capture
        .as_ref()
        .map_or(work.used, |capture| capture.reference_work);
    report.counts = capture
        .as_ref()
        .map_or(counts, |capture| capture.reference_counts.clone());
    report.numerical_and_candidate_work = reference_work.saturating_sub(baseline_work);
    baseline.work = reference_work;
    if let Some((positions, hpwl, global_hpwl, anchored)) = accepted {
        baseline.positions = positions;
        baseline.hpwl = hpwl;
        baseline.global_hpwl = global_hpwl;
        baseline.anchored = anchored;
    }
    baseline.electrostatic = Some(report);
    Ok(baseline)
}
pub(super) fn skipped_seeded(
    baseline: &PlaceResult,
    cfg: &ElectrostaticConfig,
) -> ElectrostaticReport {
    ElectrostaticReport {
        status: "not_applied_seeded".into(),
        reason: "P1_is_unseeded_only".into(),
        termination: "seeded_path_unchanged".into(),
        workers: 0,
        numerical_fillers: 0,
        grid: [density::grid_side(baseline.positions.len()); 2],
        overflow: None,
        checkpoint_iteration: None,
        state_estimate_bytes: None,
        state_limit_bytes: cfg.max_state_mib * (1 << 20),
        baseline_work: baseline.work,
        numerical_and_candidate_work: 0,
        baseline_hpwl_dbu: baseline.hpwl,
        baseline_weighted_hpwl_milli: None,
        candidate_hpwl_dbu: None,
        candidate_weighted_hpwl_milli: None,
        maximum_mass_residual: None,
        maximum_poisson_residual: None,
        counts: Counters::default(),
        stages: Vec::new(),
        timing_updates: Vec::new(),
        compute_device: None,
    }
}

#[cfg(test)]
mod tests;
