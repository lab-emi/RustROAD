// SPDX-License-Identifier: Apache-2.0
//! Sparse conductance solves in supply-degradation coordinates. Solving for
//! VDD minus the rail voltage (or for ground bounce) keeps the RHS at the scale
//! of the loads even when all source voltages are much larger than the drops.

use crate::em::{BranchCurrent, branch_current};
use crate::loads::{CurrentLoads, Waveform, WaveformPlan};
use crate::mesh::PdnMesh;
use crate::{IrError, IrLimits, Result, check_limit, invalid, nonnegative, positive};
use rayon::prelude::*;
use rusteda_compute::device::{DeviceChoice, DeviceDecision, WorkloadProfile, select_device};
use rusteda_compute::{BackendKind, GpuRuntime, InputOrigin};
use rustspice_core::CscMatrix;
use rustspice_solver::{AdaptiveSparseSolver, LinearSolverKind};
use serde::Serialize;
use std::collections::BTreeSet;
use std::time::Instant;

const DIRICHLET: usize = usize::MAX;
const DIRECT_THRESHOLD: usize = 250_000;
const NARROW_BANDWIDTH: usize = 512;
const PCG_TOLERANCE: f64 = 1e-12;
const METAL_PCG_TOLERANCE: f64 = 1e-10;
const VECTOR_CHUNK: usize = 2_048;
const PARALLEL_MIN: usize = 8_192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IrSolverKind {
    #[default]
    Auto,
    Klu,
    Pcg,
}

#[derive(Debug)]
pub struct Solution {
    /// Arrays are in the canonical node order of the input mesh.
    pub voltages_v: Vec<f64>,
    pub drops_v: Vec<f64>,
    pub worst_node: usize,
    pub average_drop_v: f64,
    pub kind: IrSolverKind,
    pub linear_backend: &'static str,
    pub relative_residual: f64,
    pub iterations: usize,
    pub solve_ms: f64,
    pub transient: Option<TransientSolution>,
    pub device_decision: Option<DeviceDecision>,
}

#[derive(Debug, Serialize)]
pub struct TransientSolution {
    pub dt_ps: f64,
    pub steps: usize,
    pub peak_node: usize,
    pub peak_drop_v: f64,
    pub peak_time_ps: f64,
    pub per_node_max_drop_v: Vec<f64>,
    pub factorizations: usize,
    pub linear_backend: &'static str,
    pub solve_ms: f64,
    #[serde(skip)]
    pub(crate) peak_branch_currents: Vec<BranchCurrent>,
}

#[derive(Debug)]
struct Conductance {
    g: CscMatrix<f64>,
    full_to_free: Vec<usize>,
    fixed: Vec<f64>,
    rhs: Vec<f64>,
    anchored: Vec<f64>,
    bandwidth: usize,
}

impl Conductance {
    fn build(mesh: &PdnMesh, loads: &CurrentLoads, vdd: f64) -> Result<Self> {
        let mut fixed = vec![None; mesh.nodes.len()];
        let default_voltage_v = if mesh.is_ground { 0.0 } else { vdd };
        let source_drop = |v: Option<f64>| {
            let voltage = v.unwrap_or(default_voltage_v);
            if mesh.is_ground {
                voltage
            } else {
                vdd - voltage
            }
        };
        for pad in &mesh.pads {
            let drop = source_drop(pad.voltage_v);
            if !drop.is_finite() {
                return Err(invalid("unrepresentable source voltage"));
            }
            if pad.r_pkg_ohm == 0.0 {
                if fixed[pad.node].is_some_and(|landed| landed != drop) {
                    return Err(invalid(format!(
                        "conflicting ideal source voltages at {:?}",
                        mesh.nodes[pad.node].at_dbu
                    )));
                }
                fixed[pad.node] = Some(drop);
            }
        }
        let mut dim = 0;
        let full_to_free: Vec<_> = fixed
            .iter()
            .map(|voltage| {
                if voltage.is_some() {
                    DIRICHLET
                } else {
                    let id = dim;
                    dim += 1;
                    id
                }
            })
            .collect();
        let mut rhs: Vec<_> = loads
            .per_node_a
            .iter()
            .zip(&full_to_free)
            .filter_map(|(&load, &id)| (id != DIRICHLET).then_some(load))
            .collect();
        let mut coords = Vec::with_capacity(mesh.branches.len().saturating_mul(2));
        let mut bandwidth = 0;
        for branch in &mesh.branches {
            let [u, v] = branch.nodes.map(|node| full_to_free[node]);
            if u != DIRICHLET && v != DIRICHLET {
                coords.extend([(u, v), (v, u)]);
                bandwidth = bandwidth.max(u.abs_diff(v));
            }
        }
        let mut g = CscMatrix::<f64>::from_pattern(dim, dim, &coords);
        drop(coords);
        let mut anchored = vec![0.0; dim];
        for branch in &mesh.branches {
            let [a, b] = branch.nodes;
            let [u, v] = branch.nodes.map(|node| full_to_free[node]);
            let conductance = branch.resistance_ohm.recip();
            match (u, v) {
                (DIRICHLET, DIRICHLET) => {}
                (free, DIRICHLET) | (DIRICHLET, free) => {
                    let source = if u == DIRICHLET { a } else { b };
                    anchored[free] += conductance;
                    rhs[free] += conductance * fixed[source].expect("ideal source node");
                }
                _ => {
                    g.values[g.diag_idx[u]] += conductance;
                    g.values[g.diag_idx[v]] += conductance;
                    let uv = g.find_value_index(u, v).expect("precomputed branch slot");
                    let vu = g.find_value_index(v, u).expect("precomputed branch slot");
                    g.values[uv] -= conductance;
                    g.values[vu] -= conductance;
                }
            }
        }
        for pad in &mesh.pads {
            let node = full_to_free[pad.node];
            if node != DIRICHLET {
                let conductance = pad.r_pkg_ohm.recip();
                anchored[node] += conductance;
                rhs[node] += conductance * source_drop(pad.voltage_v);
            }
        }
        for (row, &value) in anchored.iter().enumerate() {
            g.values[g.diag_idx[row]] += value;
        }
        if rhs.iter().any(|v| !v.is_finite())
            || g.values.iter().any(|v| !v.is_finite())
            || g.diag_idx.iter().any(|&i| !positive(g.values[i]))
        {
            return Err(invalid(
                "non-finite conductance, current, or source contribution",
            ));
        }
        let fixed = fixed.into_iter().map(|drop| drop.unwrap_or(0.0)).collect();
        Ok(Self {
            g,
            full_to_free,
            fixed,
            rhs,
            anchored,
            bandwidth,
        })
    }

    fn expand(&self, x: &[f64], drops: &mut [f64]) {
        for ((value, &id), &fixed) in drops.iter_mut().zip(&self.full_to_free).zip(&self.fixed) {
            *value = if id == DIRICHLET { fixed } else { x[id] };
        }
    }

    /// G is symmetric, so a CSC column also provides the sorted row entries.
    /// Use the equivalent edge-difference form for the Laplacian rows. This
    /// preserves KCL near convergence on grids with small voltage gradients.
    fn multiply(&self, x: &[f64], y: &mut [f64]) {
        let chunk = |part: usize, values: &mut [f64]| {
            for (row, out) in (part * VECTOR_CHUNK..).zip(values) {
                let start = self.g.col_ptr[row];
                let end = self.g.col_ptr[row + 1];
                let diagonal = self.g.diag_idx[row];
                let local = x[row];
                let mut sum = self.anchored[row] * local;
                for i in (start..diagonal).chain(diagonal + 1..end) {
                    sum -= self.g.values[i] * (local - x[self.g.row_idx[i]]);
                }
                *out = sum;
            }
        };
        if y.len() >= PARALLEL_MIN {
            y.par_chunks_mut(VECTOR_CHUNK)
                .enumerate()
                .for_each(|(i, part)| chunk(i, part));
        } else {
            y.chunks_mut(VECTOR_CHUNK)
                .enumerate()
                .for_each(|(i, part)| chunk(i, part));
        }
    }
}

/// Check reachability before solving and, when requested, integrate all
/// waveform steps with a single cached factorization of the BE matrix.
///
/// Defaults to [`DeviceChoice::Cpu`] for deterministic CPU execution. Use
/// [`solve_with_device`] to select GPU (`Metal`, `Gpu`, or `Auto`) acceleration
/// for sparse Laplacian PCG solves.
pub fn solve(
    mesh: &PdnMesh,
    loads: &CurrentLoads,
    vdd: f64,
    requested: IrSolverKind,
    waveform: Option<&Waveform>,
    limits: &IrLimits,
) -> Result<Solution> {
    solve_with_device(
        mesh,
        loads,
        vdd,
        requested,
        waveform,
        limits,
        DeviceChoice::Cpu,
    )
}

fn automatic_solver(
    nodes: usize,
    dim: usize,
    max_direct_nodes: usize,
    bandwidth: usize,
    device: DeviceChoice,
    gpu_selected: bool,
) -> IrSolverKind {
    // The direct-solve budget applies to unknowns, after removing fixed sources.
    // The GPU crossover applies to the whole mesh, including the boundary size.
    let explicit_gpu = matches!(
        device,
        DeviceChoice::Gpu | DeviceChoice::Metal | DeviceChoice::Cuda
    );
    if dim > max_direct_nodes
        || (gpu_selected && (explicit_gpu || nodes >= DIRECT_THRESHOLD))
        || (nodes > DIRECT_THRESHOLD && bandwidth > NARROW_BANDWIDTH)
    {
        IrSolverKind::Pcg
    } else {
        IrSolverKind::Klu
    }
}

/// Like [`solve`], with explicit accelerator selection (`--device cpu|gpu|auto|metal|cuda`).
///
/// When GPU execution is selected for sparse Laplacian PCG, the symmetric conductance
/// matrix is solved via [`rusteda_compute::linalg::csr_pcg_solve`] using mixed-precision
/// Metal FP32 PCG with exact `f64` defect-correction restarts, verified to a relative
/// residual of at most `1e-10`.
pub fn solve_with_device(
    mesh: &PdnMesh,
    loads: &CurrentLoads,
    vdd: f64,
    requested: IrSolverKind,
    waveform: Option<&Waveform>,
    limits: &IrLimits,
    device: DeviceChoice,
) -> Result<Solution> {
    mesh.violations.require_connected()?;
    check_limit(mesh.nodes.len(), limits.max_nodes, "PDN nodes")?;
    check_limit(mesh.branches.len(), limits.max_branches, "PDN branches")?;
    if !positive(vdd)
        || loads.per_node_a.len() != mesh.nodes.len()
        || loads.per_node_a.iter().any(|&a| !nonnegative(a))
    {
        return Err(invalid(
            "positive finite vdd and nonnegative load currents for every node are required",
        ));
    }
    let waveform_plan = waveform
        .map(|wave| wave.prepare(mesh, limits))
        .transpose()?;
    let start = Instant::now();
    let mut network = Conductance::build(mesh, loads, vdd)?;
    let dim = network.g.nrows;
    let nnz = network.g.values.len();
    let threads = rayon::current_num_threads();
    let est_iters = (((dim as f64).sqrt() * 2.0).round() as usize)
        .clamp(100, limits.max_pcg_iterations.max(100));
    let gpu_pcg_available =
        GpuRuntime::Metal.compiled() && u32::try_from(dim).is_ok() && u32::try_from(nnz).is_ok();
    let pcg_profile = WorkloadProfile::ir_drop_pcg(dim, nnz, est_iters, threads, gpu_pcg_available);

    let (kind, device_decision) = match requested {
        IrSolverKind::Klu => {
            let decision = select_device(device, &WorkloadProfile::serial_or_io(threads))
                .map_err(|e| IrError::new(e.envelope_code(InputOrigin::Lowered), e.to_string()))?;
            (IrSolverKind::Klu, Some(decision))
        }
        IrSolverKind::Pcg => {
            let decision = select_device(device, &pcg_profile)
                .map_err(|e| IrError::new(e.envelope_code(InputOrigin::Lowered), e.to_string()))?;
            (IrSolverKind::Pcg, Some(decision))
        }
        IrSolverKind::Auto => {
            let decision = select_device(device, &pcg_profile)
                .map_err(|e| IrError::new(e.envelope_code(InputOrigin::Lowered), e.to_string()))?;
            let kind = automatic_solver(
                mesh.nodes.len(),
                dim,
                limits.max_direct_nodes,
                network.bandwidth,
                device,
                decision.uses_gpu(),
            );
            let decision = if kind == IrSolverKind::Klu {
                select_device(DeviceChoice::Cpu, &WorkloadProfile::serial_or_io(threads)).ok()
            } else {
                Some(decision)
            };
            (kind, decision)
        }
    };
    if kind == IrSolverKind::Klu || waveform_plan.is_some() {
        check_limit(
            network.g.nrows,
            limits.max_direct_nodes,
            "direct sparse solve nodes",
        )?;
    }
    let mut x = vec![0.0; network.g.nrows];
    let (linear_backend, iterations, relative_residual) = if x.is_empty() {
        ("fixed_voltage_sources", 0, 0.0)
    } else if kind == IrSolverKind::Pcg {
        let use_metal = device_decision.as_ref().is_some_and(|d| {
            d.uses_gpu() && matches!(d.selected, BackendKind::Metal | BackendKind::Gpu)
        });
        if use_metal {
            match pcg_metal(&network, &mut x, limits.max_pcg_iterations) {
                Ok((iterations, residual)) => ("metal-pcg", iterations, residual),
                Err(_) => {
                    // Mixed-precision f32 SpMV can stagnate on high-condition-number PDNs
                    // (κ > 10^7 from short high-conductance via stubs). Finish accurately in f64.
                    x.fill(0.0);
                    if requested == IrSolverKind::Auto && dim <= limits.max_direct_nodes {
                        let direct = factor_and_solve(&network.g, &network.rhs, &mut x)?;
                        (solver_name(direct.kind), 0, residual(&network, &x))
                    } else {
                        let (iterations, residual) =
                            pcg(&network, &mut x, limits.max_pcg_iterations)?;
                        ("cpu-pcg", iterations, residual)
                    }
                }
            }
        } else {
            match pcg(&network, &mut x, limits.max_pcg_iterations) {
                Ok((iterations, residual)) => ("cpu-pcg", iterations, residual),
                Err(_) if requested == IrSolverKind::Auto && dim <= limits.max_direct_nodes => {
                    x.fill(0.0);
                    let direct = factor_and_solve(&network.g, &network.rhs, &mut x)?;
                    (solver_name(direct.kind), 0, residual(&network, &x))
                }
                Err(err) => return Err(err),
            }
        }
    } else {
        let direct = factor_and_solve(&network.g, &network.rhs, &mut x)?;
        (solver_name(direct.kind), 0, residual(&network, &x))
    };
    let mut drops_v = vec![0.0; mesh.nodes.len()];
    network.expand(&x, &mut drops_v);
    let worst_node = peak_node(&drops_v);
    let average_drop_v = drops_v.iter().map(|drop| drop / drops_v.len() as f64).sum();
    let voltages_v: Vec<_> = drops_v
        .iter()
        .map(|drop| if mesh.is_ground { *drop } else { vdd - drop })
        .collect();
    if !relative_residual.is_finite() || voltages_v.iter().any(|v| !v.is_finite()) {
        return Err(numerical("non-finite solution or residual"));
    }
    let solve_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let transient = match (waveform, waveform_plan) {
        (Some(wave), Some(plan)) => Some(transient(mesh, &mut network, x, &drops_v, wave, &plan)?),
        _ => None,
    };
    Ok(Solution {
        voltages_v,
        drops_v,
        worst_node,
        average_drop_v,
        kind,
        linear_backend,
        relative_residual,
        iterations,
        solve_ms,
        transient,
        device_decision,
    })
}

fn numerical(message: impl Into<String>) -> IrError {
    IrError::new("IR_SOLVER_FAILED", message)
}

fn factor_and_solve(
    g: &CscMatrix<f64>,
    rhs: &[f64],
    x: &mut [f64],
) -> Result<AdaptiveSparseSolver> {
    let mut direct = AdaptiveSparseSolver::compile(g).map_err(|e| numerical(e.to_string()))?;
    direct
        .factorize_and_solve(g, rhs, x)
        .map_err(|e| numerical(e.to_string()))?;
    Ok(direct)
}

fn solver_name(kind: LinearSolverKind) -> &'static str {
    match kind {
        LinearSolverKind::CircuitKlu => "circuit_klu",
        LinearSolverKind::FaerSupernodal => "faer_supernodal",
        LinearSolverKind::CraneliftJit => "cranelift_jit",
        LinearSolverKind::UnrolledSymbolic => "unrolled_symbolic",
        LinearSolverKind::DensePartialPivotLu => "dense_lu",
        LinearSolverKind::PreconditionedCg => "cpu-pcg",
    }
}

fn peak_node(drops: &[f64]) -> usize {
    let mut worst = 0;
    for (node, &drop) in drops.iter().enumerate().skip(1) {
        if drop > drops[worst] {
            worst = node;
        }
    }
    worst
}

fn residual(network: &Conductance, x: &[f64]) -> f64 {
    let mut ax = vec![0.0; x.len()];
    network.multiply(x, &mut ax);
    let scale = network.rhs.iter().map(|v| v.abs()).fold(0.0, f64::max);
    if scale == 0.0 {
        return ax.iter().map(|v| v.abs()).fold(0.0, f64::max);
    }
    let (error, rhs) = ax
        .iter()
        .zip(&network.rhs)
        .fold((0.0, 0.0), |(e, b), (&ax, &rhs)| {
            let diff = (rhs - ax) / scale;
            let rhs = rhs / scale;
            (e + diff * diff, b + rhs * rhs)
        });
    (error / rhs).sqrt()
}

struct Products {
    partials: Vec<f64>,
}

impl Products {
    fn dot(&mut self, a: &[f64], b: &[f64]) -> f64 {
        let dot = |(a, b): (&[f64], &[f64])| a.iter().zip(b).map(|(&x, &y)| x * y).sum();
        if a.len() >= PARALLEL_MIN {
            a.par_chunks(VECTOR_CHUNK)
                .zip(b.par_chunks(VECTOR_CHUNK))
                .map(dot)
                .collect_into_vec(&mut self.partials);
        } else {
            self.partials.clear();
            self.partials
                .extend(a.chunks(VECTOR_CHUNK).zip(b.chunks(VECTOR_CHUNK)).map(dot));
        }
        // Fixed chunk boundaries and a balanced reduction give identical
        // arithmetic order even when Rayon changes worker counts.
        let mut len = self.partials.len();
        while len > 1 {
            for i in 0..len / 2 {
                self.partials[i] = self.partials[i * 2] + self.partials[i * 2 + 1];
            }
            if len % 2 == 1 {
                self.partials[len / 2] = self.partials[len - 1];
            }
            len = len.div_ceil(2);
        }
        self.partials[0]
    }
}

fn pcg(network: &Conductance, x: &mut [f64], max_iterations: usize) -> Result<(usize, f64)> {
    let scale = network
        .rhs
        .iter()
        .map(|value| value.abs())
        .fold(0.0, f64::max);
    if scale == 0.0 {
        return Ok((0, 0.0));
    }
    let inv_diag: Vec<_> = network
        .g
        .diag_idx
        .iter()
        .map(|&i| network.g.values[i].recip())
        .collect();
    let rhs: Vec<_> = network.rhs.iter().map(|b| b / scale).collect();
    let mut r = rhs.clone();
    let mut z: Vec<_> = r.iter().zip(&inv_diag).map(|(&r, &m)| r * m).collect();
    let mut p = z.clone();
    let mut ap = vec![0.0; x.len()];
    let mut products = Products {
        partials: Vec::new(),
    };
    let norm_b_squared = products.dot(&rhs, &rhs);
    let target = norm_b_squared * (PCG_TOLERANCE * PCG_TOLERANCE);
    let mut rho = products.dot(&r, &z);
    let mut residual_sq = norm_b_squared;
    for iteration in 1..=max_iterations {
        network.multiply(&p, &mut ap);
        let curvature = products.dot(&p, &ap);
        if !positive(curvature) || !positive(rho) {
            return Err(numerical(format!(
                "PCG lost positive curvature at iteration {iteration}"
            )));
        }
        let alpha = rho / curvature;
        for (((value, r), &p), &ap) in x.iter_mut().zip(&mut r).zip(&p).zip(&ap) {
            *value += alpha * p;
            *r -= alpha * ap;
        }
        residual_sq = products.dot(&r, &r);
        let refresh = residual_sq <= target;
        if refresh {
            network.multiply(x, &mut ap);
            for ((r, &b), &ax) in r.iter_mut().zip(&rhs).zip(&ap) {
                *r = b - ax;
            }
            residual_sq = products.dot(&r, &r);
            if residual_sq <= target {
                let volts: Vec<_> = x.iter().map(|x| x * scale).collect();
                let relative = residual(network, &volts);
                if relative <= PCG_TOLERANCE {
                    x.copy_from_slice(&volts);
                    return Ok((iteration, relative));
                }
            }
        }
        for ((z, &r), &m) in z.iter_mut().zip(&r).zip(&inv_diag) {
            *z = r * m;
        }
        let next_rho = products.dot(&r, &z);
        if refresh {
            p.copy_from_slice(&z);
        } else {
            let beta = next_rho / rho;
            for (p, &z) in p.iter_mut().zip(&z) {
                *p = z + beta * *p;
            }
        }
        rho = next_rho;
    }
    Err(numerical(format!(
        "PCG did not reach {PCG_TOLERANCE:e} after {max_iterations} iterations (relative residual {:e})",
        (residual_sq / norm_b_squared).sqrt()
    )))
}

fn pcg_metal(network: &Conductance, x: &mut [f64], max_iterations: usize) -> Result<(usize, f64)> {
    let scale = network
        .rhs
        .iter()
        .map(|value| value.abs())
        .fold(0.0, f64::max);
    if scale == 0.0 {
        return Ok((0, 0.0));
    }
    // Conductance::g is symmetric, so CSC (col_ptr, row_idx, values) is identical to CSR.
    let row_ptr: Vec<u32> = network
        .g
        .col_ptr
        .iter()
        .map(|&idx| u32::try_from(idx).map_err(|_| numerical("PDN matrix exceeds u32 CSR index")))
        .collect::<Result<_>>()?;
    let col_idx: Vec<u32> = network
        .g
        .row_idx
        .iter()
        .map(|&idx| u32::try_from(idx).map_err(|_| numerical("PDN matrix exceeds u32 CSR index")))
        .collect::<Result<_>>()?;
    let inv_diag: Vec<f64> = network
        .g
        .diag_idx
        .iter()
        .map(|&i| network.g.values[i].recip())
        .collect();
    let scaled_rhs: Vec<f64> = network.rhs.iter().map(|&b| b / scale).collect();
    let b_norm_sq: f64 = scaled_rhs.iter().map(|v| v * v).sum();
    if !positive(b_norm_sq) {
        return Ok((0, 0.0));
    }

    let mut x_scaled = vec![0.0; x.len()];
    let mut defect = scaled_rhs.clone();
    let mut ax = vec![0.0; x.len()];
    let mut total_iters = 0usize;
    let mut relative = 1.0_f64;

    while total_iters < max_iterations {
        let remaining = max_iterations - total_iters;
        let round_tol = if total_iters == 0 {
            PCG_TOLERANCE
        } else {
            (PCG_TOLERANCE / relative.max(1e-15)).clamp(PCG_TOLERANCE, 1e-3)
        };
        let res = rusteda_compute::linalg::csr_pcg_solve(
            &row_ptr,
            &col_idx,
            &network.g.values,
            &inv_diag,
            &defect,
            round_tol,
            remaining,
            true,
        )
        .map_err(|e| IrError::new(e.envelope_code(InputOrigin::Lowered), e.to_string()))?;

        for (dst, &dx) in x_scaled.iter_mut().zip(&res.x) {
            *dst += dx;
        }
        total_iters = total_iters.saturating_add(res.iters);

        // Verify the exact f64 residual using the edge-difference Laplacian.
        network.multiply(&x_scaled, &mut ax);
        let mut err_sq = 0.0_f64;
        for ((d, &b), &a) in defect.iter_mut().zip(&scaled_rhs).zip(&ax) {
            let diff = b - a;
            *d = diff;
            err_sq += diff * diff;
        }
        relative = (err_sq / b_norm_sq).sqrt();
        if !relative.is_finite() {
            return Err(numerical("Metal PCG produced non-finite residual"));
        }
        if relative <= METAL_PCG_TOLERANCE {
            for (dst, &v) in x.iter_mut().zip(&x_scaled) {
                *dst = v * scale;
            }
            let verified = residual(network, x);
            if verified <= METAL_PCG_TOLERANCE {
                return Ok((total_iters, verified));
            }
            relative = verified;
        }
        if res.iters == 0 {
            break;
        }
    }
    Err(numerical(format!(
        "Metal PCG did not reach {METAL_PCG_TOLERANCE:e} after {total_iters} iterations (relative residual {relative:e})"
    )))
}

fn transient(
    mesh: &PdnMesh,
    network: &mut Conductance,
    mut previous: Vec<f64>,
    initial: &[f64],
    wave: &Waveform,
    plan: &WaveformPlan,
) -> Result<TransientSolution> {
    let start = Instant::now();
    let dt_s = wave.dt_ps * 1e-12;
    let mut cdt = vec![0.0; network.g.nrows];
    for (&id, &c) in network.full_to_free.iter().zip(&plan.capacitance_f) {
        if id != DIRICHLET {
            let cdt_value = c / dt_s;
            let diag = &mut network.g.values[network.g.diag_idx[id]];
            *diag += cdt_value;
            if !diag.is_finite() {
                return Err(invalid("C/dt overflows the transient conductance"));
            }
            cdt[id] = cdt_value;
        }
    }
    let mut factor = None;
    let mut peak_node = peak_node(initial);
    let mut peak_drop_v = initial[peak_node];
    let mut peak_time_ps = 0.0;
    let mut drops = initial.to_vec();
    let mut per_node_max_drop_v = initial.to_vec();
    let mut peak_branch_currents: Vec<_> = mesh
        .branches
        .iter()
        .map(|branch| BranchCurrent {
            current_a: branch_current(branch, initial, mesh.is_ground),
            time_ps: None,
        })
        .collect();
    let mut active = BTreeSet::new();
    let mut rhs = network.rhs.clone();
    let mut next = vec![0.0; previous.len()];
    for (step, events) in plan.events.iter().enumerate() {
        for &(id, start) in events {
            if start {
                active.insert(id);
            } else {
                active.remove(&id);
            }
        }
        rhs.copy_from_slice(&network.rhs);
        for &id in &active {
            for &(node, amp) in &plan.pulses[id] {
                let free = network.full_to_free[node];
                if free != DIRICHLET {
                    rhs[free] += amp;
                }
            }
        }
        for ((r, &c), &v) in rhs.iter_mut().zip(&cdt).zip(&previous) {
            *r += c * v;
        }
        if rhs.iter().any(|v| !v.is_finite()) {
            return Err(numerical("transient RHS overflow"));
        }
        if let Some(direct) = &mut factor {
            AdaptiveSparseSolver::solve_cached(direct, &rhs, &mut next)
                .map_err(|e| numerical(e.to_string()))?;
        } else if !next.is_empty() {
            factor = Some(factor_and_solve(&network.g, &rhs, &mut next)?);
        }
        if next.iter().any(|v| !v.is_finite()) {
            return Err(numerical("non-finite transient solution"));
        }
        let time_ps = (step + 1) as f64 * wave.dt_ps;
        network.expand(&next, &mut drops);
        for (node, (max, &drop)) in per_node_max_drop_v.iter_mut().zip(&drops).enumerate() {
            *max = max.max(drop);
            if drop > peak_drop_v {
                peak_drop_v = drop;
                peak_node = node;
                peak_time_ps = time_ps;
            }
        }
        for (peak, branch) in peak_branch_currents.iter_mut().zip(&mesh.branches) {
            let current_a = branch_current(branch, &drops, mesh.is_ground);
            if current_a.abs() > peak.current_a.abs() {
                *peak = BranchCurrent {
                    current_a,
                    time_ps: Some(time_ps),
                };
            }
        }
        std::mem::swap(&mut previous, &mut next);
    }
    Ok(TransientSolution {
        dt_ps: wave.dt_ps,
        steps: wave.steps,
        peak_node,
        peak_drop_v,
        peak_time_ps,
        per_node_max_drop_v,
        factorizations: usize::from(factor.is_some()),
        linear_backend: factor
            .as_ref()
            .map_or("fixed_voltage_sources", |solver| solver_name(solver.kind)),
        solve_ms: start.elapsed().as_secs_f64() * 1_000.0,
        peak_branch_currents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_gpu_crossover_includes_250k_and_respects_the_direct_budget() {
        let choose =
            |nodes, gpu| automatic_solver(nodes, nodes - 1, 250_000, 10, DeviceChoice::Auto, gpu);
        assert_eq!(choose(249_999, true), IrSolverKind::Klu);
        assert_eq!(choose(250_000, true), IrSolverKind::Pcg);
        assert_eq!(choose(250_001, true), IrSolverKind::Pcg);
        assert_eq!(choose(250_000, false), IrSolverKind::Klu);
        assert_eq!(choose(250_002, false), IrSolverKind::Pcg);
        assert_eq!(
            automatic_solver(100, 99, 250_000, 10, DeviceChoice::Metal, true),
            IrSolverKind::Pcg
        );
    }
}
