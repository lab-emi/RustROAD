// SPDX-License-Identifier: Apache-2.0
use rusteda_compute::device::DeviceChoice;
use rustroad_ir::IrLimits;
use rustroad_ir::loads::{PowerInput, attach_power};
use rustroad_ir::mesh::extract_mesh;
use rustroad_ir::solver::{IrSolverKind, solve, solve_with_device};
use std::time::Instant;

mod common;

#[test]
#[cfg_attr(debug_assertions, ignore = "time budget is measured in release builds")]
fn hundred_thousand_node_multilayer_pdn_is_fast_and_bit_exact() {
    // Exercise Auto's iterative branch independently of the direct-solver
    // crossover (now above this 100k-node PCG regression).
    let limits = IrLimits {
        max_direct_nodes: 50_000,
        ..IrLimits::default()
    };
    let start = Instant::now();
    let mesh = extract_mesh(
        &common::grid(250, 200, true, 2_000),
        &common::tech(),
        None,
        &limits,
    )
    .unwrap();
    let loads = attach_power(&mesh, &PowerInput::UniformWatts(0.25), 1.0, &limits).unwrap();
    assert_eq!(mesh.nodes().len(), 100_000);
    assert_eq!(mesh.branches().len(), 149_550);
    eprintln!(
        "100k multilayer mesh extraction and loads: {:.3} s",
        start.elapsed().as_secs_f64()
    );
    let mut bit_reference = Vec::new();
    for threads in [1, 2, 4, 8] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let result = pool
            .install(|| solve(&mesh, &loads, 1.0, IrSolverKind::Auto, None, &limits))
            .unwrap();
        eprintln!(
            "{threads} threads: {:.3} ms for {} PCG iterations, residual {:.3e}",
            result.solve_ms, result.iterations, result.relative_residual
        );
        assert_eq!(result.kind, IrSolverKind::Pcg);
        assert!(result.relative_residual <= 1e-12);
        assert!(result.solve_ms < 3_000.0, "{} ms", result.solve_ms);
        let bits: Vec<_> = result
            .drops_v
            .iter()
            .chain(&result.voltages_v)
            .map(|v| v.to_bits())
            .collect();
        if threads == 1 {
            bit_reference = bits;
        } else {
            assert_eq!(
                bit_reference, bits,
                "voltage and drop bits with {threads} threads"
            );
        }
    }
}

#[test]
#[cfg(target_os = "macos")]
fn metal_pcg_matches_cpu_pcg_within_1e_9() {
    let limits = IrLimits::default();
    let mesh = extract_mesh(
        &common::grid(50, 40, true, 2_000),
        &common::tech(),
        None,
        &limits,
    )
    .unwrap();
    let loads = attach_power(&mesh, &PowerInput::UniformWatts(0.05), 1.0, &limits).unwrap();
    let cpu = solve_with_device(
        &mesh,
        &loads,
        1.0,
        IrSolverKind::Pcg,
        None,
        &limits,
        DeviceChoice::Cpu,
    )
    .unwrap();
    let metal = solve_with_device(
        &mesh,
        &loads,
        1.0,
        IrSolverKind::Pcg,
        None,
        &limits,
        DeviceChoice::Metal,
    )
    .unwrap();
    assert_eq!(cpu.linear_backend, "cpu-pcg");
    assert_eq!(metal.linear_backend, "metal-pcg");
    assert!(
        metal.relative_residual <= 1e-10,
        "metal residual {:.3e} > 1e-10",
        metal.relative_residual
    );
    let max_diff = cpu
        .voltages_v
        .iter()
        .zip(&metal.voltages_v)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_diff < 1e-9,
        "metal vs cpu max voltage diff {max_diff:.3e} V >= 1e-9 V"
    );
}

#[test]
#[cfg(target_os = "macos")]
#[cfg_attr(
    debug_assertions,
    ignore = "large PDN GPU benchmark runs in release builds"
)]
fn metal_pcg_large_pdn_matches_cpu_and_benchmarks() {
    let limits = IrLimits::default();
    for (w, h, label) in [(250, 200, "100k"), (500, 250, "250k")] {
        let mesh = extract_mesh(
            &common::grid(w, h, true, 2_000),
            &common::tech(),
            None,
            &limits,
        )
        .unwrap();
        let loads = attach_power(&mesh, &PowerInput::UniformWatts(0.25), 1.0, &limits).unwrap();
        assert_eq!(mesh.nodes().len(), (w * h * 2) as usize);

        // Warm up Metal device once before timing steady-state solve.
        let _warmup = solve_with_device(
            &mesh,
            &loads,
            1.0,
            IrSolverKind::Pcg,
            None,
            &limits,
            DeviceChoice::Metal,
        )
        .unwrap();

        let pool_2t = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let cpu_2t = pool_2t
            .install(|| {
                solve_with_device(
                    &mesh,
                    &loads,
                    1.0,
                    IrSolverKind::Pcg,
                    None,
                    &limits,
                    DeviceChoice::Cpu,
                )
            })
            .unwrap();
        let cpu_all = solve_with_device(
            &mesh,
            &loads,
            1.0,
            IrSolverKind::Pcg,
            None,
            &limits,
            DeviceChoice::Cpu,
        )
        .unwrap();
        let metal = solve_with_device(
            &mesh,
            &loads,
            1.0,
            IrSolverKind::Auto,
            None,
            &limits,
            DeviceChoice::Metal,
        )
        .unwrap();
        let auto = solve_with_device(
            &mesh,
            &loads,
            1.0,
            IrSolverKind::Auto,
            None,
            &limits,
            DeviceChoice::Auto,
        )
        .unwrap();

        assert_eq!(cpu_all.linear_backend, "cpu-pcg");
        assert_eq!(metal.linear_backend, "metal-pcg");
        assert!(
            metal.relative_residual <= 1e-10,
            "{label} metal residual {:.3e}",
            metal.relative_residual
        );
        let max_diff = cpu_all
            .voltages_v
            .iter()
            .zip(&metal.voltages_v)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        eprintln!(
            "{label}-node multilayer PDN ({} branches): CPU 2T {:.2} ms | CPU all-core {:.2} ms ({} iters, res {:.2e}) vs Metal PCG {:.2} ms ({} iters, res {:.2e}) -> {:.2}x vs 2T, {:.2}x vs all-core, max |dV|={:.3e} V | auto selected {} ({})",
            mesh.branches().len(),
            cpu_2t.solve_ms,
            cpu_all.solve_ms,
            cpu_all.iterations,
            cpu_all.relative_residual,
            metal.solve_ms,
            metal.iterations,
            metal.relative_residual,
            cpu_2t.solve_ms / metal.solve_ms.max(1e-6),
            cpu_all.solve_ms / metal.solve_ms.max(1e-6),
            max_diff,
            auto.linear_backend,
            auto.device_decision
                .as_ref()
                .map_or("none", |d| d.reason.as_str()),
        );
        assert!(
            max_diff < 1e-9,
            "{label} PDN metal vs cpu max voltage diff {max_diff:.3e} V"
        );
    }
}
