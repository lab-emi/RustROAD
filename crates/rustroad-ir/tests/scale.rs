// SPDX-License-Identifier: Apache-2.0
use rustroad_ir::IrLimits;
use rustroad_ir::loads::{PowerInput, attach_power};
use rustroad_ir::mesh::extract_mesh;
use rustroad_ir::solver::{IrSolverKind, solve};
use std::time::Instant;

mod common;

#[test]
#[cfg_attr(debug_assertions, ignore = "time budget is measured in release builds")]
fn hundred_thousand_node_multilayer_pdn_is_fast_and_bit_exact() {
    let limits = IrLimits::default();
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
