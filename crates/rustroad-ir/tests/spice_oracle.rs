// SPDX-License-Identifier: Apache-2.0
use rustroad_ir::IrLimits;
use rustroad_ir::loads::{CurrentPulse, PowerInput, Waveform, attach_power};
use rustroad_ir::mesh::extract_mesh;
use rustroad_ir::solver::{IrSolverKind, solve};
use rustspice_core::AnalysisCmd;
use rustspice_solver::{Simulator, TranSpec};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

mod common;
use common::{cell, grid, pad, spec, tech, wire};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.work/ir-spice-tests");
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn rustspice_binary() -> Option<PathBuf> {
    std::env::var_os("RUSTROAD_RUSTSPICE")
        .map(PathBuf::from)
        .or_else(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../.work/target/RustSpice/release/rustspice");
            path.is_file().then_some(path)
        })
}

fn reference(deck: &str, nodes: usize) -> Vec<Vec<f64>> {
    let scratch = Scratch::new();
    let netlist = scratch.0.join("pdn.sp");
    fs::write(&netlist, deck).unwrap();
    if let Some(binary) = rustspice_binary() {
        let raw = scratch.0.join("pdn.raw");
        let output = Command::new(binary)
            .arg("run")
            .arg(&netlist)
            .arg("--raw")
            .arg(&raw)
            .arg("--strict")
            .output()
            .expect("run RustSpice MNA oracle");
        assert!(
            output.status.success(),
            "RustSpice failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return raw_nodes(&fs::read(raw).unwrap(), nodes);
    }

    // The pinned RustSpice frontend and MNA engine also run on hosts without
    // the CLI executable. They parse the same independent SPICE deck.
    let mut sim = Simulator::from_spice(&fs::read_to_string(netlist).unwrap()).unwrap();
    let rows = match sim.netlist.analyses[0] {
        AnalysisCmd::Op => vec![sim.run_dc_op().unwrap().solution],
        AnalysisCmd::Tran {
            tstep,
            tstop,
            tstart,
            tmax,
            uic,
        } => {
            sim.run_transient_spec(&TranSpec {
                tstep,
                tstop,
                tstart,
                tmax,
                uic,
            })
            .unwrap()
            .waveforms
        }
        _ => panic!("unexpected oracle analysis"),
    };
    let names: Vec<_> = (0..nodes).map(|id| format!("n{id}")).collect();
    rows.iter()
        .map(|row| {
            names
                .iter()
                .map(|name| sim.node_voltage(row, name).unwrap())
                .collect()
        })
        .collect()
}

fn raw_nodes(raw: &[u8], nodes: usize) -> Vec<Vec<f64>> {
    let delimiter = b"Binary:\n";
    let split = raw
        .windows(delimiter.len())
        .position(|w| w == delimiter)
        .expect("binary rawfile");
    let header = std::str::from_utf8(&raw[..split]).unwrap();
    let field = |key| {
        header
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .trim()
            .parse::<usize>()
            .unwrap()
    };
    let cols = field("No. Variables:");
    let rows = field("No. Points:");
    let (_, variables) = header.split_once("Variables:\n").unwrap();
    let mut column_map = vec![None; nodes];
    for line in variables.lines() {
        let mut words = line.split_whitespace();
        let column: usize = words.next().unwrap().parse().unwrap();
        let name = words.next().unwrap();
        if let Some(id) = name
            .strip_prefix("v(n")
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| s.parse::<usize>().ok())
        {
            column_map[id] = Some(column);
        }
    }
    let body = &raw[split + delimiter.len()..];
    assert_eq!(body.len(), cols * rows * 8);
    body.chunks_exact(cols * 8)
        .map(|row| {
            column_map
                .iter()
                .map(|column| {
                    let start = column.expect("PDN node in RustSpice output") * 8;
                    f64::from_le_bytes(row[start..start + 8].try_into().unwrap())
                })
                .collect()
        })
        .collect()
}

fn compare_dc(width: i64, height: i64) {
    let limits = IrLimits::default();
    let tech = tech();
    let mut spec = grid(width, height, false, 1_000);
    // Mix ideal pad constraints and a package resistor in the MNA oracle.
    spec.pads.last_mut().unwrap().r_pkg_ohm = 0.25;
    let mesh = extract_mesh(&spec, &tech, None, &limits).unwrap();
    assert_eq!(mesh.nodes().len(), (width * height) as usize);
    assert_eq!(
        mesh.branches().len(),
        (2 * width * height - width - height) as usize
    );
    let loads = attach_power(&mesh, &PowerInput::UniformWatts(0.005), 1.0, &limits).unwrap();
    let mut deck = String::from("PDN modified nodal analysis oracle\n");
    for (i, branch) in mesh.branches().iter().enumerate() {
        let [a, b] = branch.nodes;
        writeln!(&mut deck, "R{i} n{a} n{b} {:.17e}", branch.resistance_ohm).unwrap();
    }
    for (i, pad) in mesh.pads().iter().enumerate() {
        let node = pad.node;
        if pad.r_pkg_ohm > 0.0 {
            writeln!(
                &mut deck,
                "V{i} pkg{i} 0 1\nRpkg{i} pkg{i} n{node} {}",
                pad.r_pkg_ohm
            )
            .unwrap();
        } else {
            writeln!(&mut deck, "V{i} n{node} 0 1").unwrap();
        }
    }
    for (i, current) in loads.per_node_a.iter().enumerate() {
        writeln!(&mut deck, "I{i} n{i} 0 {current:.17e}").unwrap();
    }
    deck.push_str(".op\n.end\n");
    let reference = reference(&deck, mesh.nodes().len());
    assert_eq!(reference.len(), 1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    for solver in [IrSolverKind::Klu, IrSolverKind::Pcg] {
        let answer = pool
            .install(|| solve(&mesh, &loads, 1.0, solver, None, &limits))
            .unwrap();
        if solver == IrSolverKind::Pcg {
            assert!(answer.relative_residual <= 1e-12);
        } else {
            assert_eq!(answer.linear_backend, "circuit_klu");
        }
        let max = answer
            .voltages_v
            .iter()
            .zip(&reference[0])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        eprintln!(
            "{} nodes {solver:?} ({}) RustSpice max voltage error {max:.9e} V",
            mesh.nodes().len(),
            answer.linear_backend
        );
        assert!(max <= 1e-9, "{solver:?}: {max:e} V");
    }
}

#[test]
fn static_1k_node_mna_oracle() {
    compare_dc(40, 25);
}

#[test]
fn static_10k_node_mna_oracle() {
    compare_dc(100, 100);
}

#[test]
fn transient_decap_matches_spice_and_reuses_one_factorization() {
    let limits = IrLimits::default();
    let mut tech = tech();
    tech.layers.get_mut("M1").unwrap().r_sheet_ohm_per_sq = 10.0;
    let mut spec = spec();
    spec.segments.push(wire("M1", [0, 0], [1_000, 0], 1_000));
    spec.pads.push(pad("M1", [0, 0]));
    let mut load = cell("switch", "M1", [1_000, 0]);
    load.is_decap = true;
    spec.instances.push(load);
    let mesh = extract_mesh(&spec, &tech, None, &limits).unwrap();
    let loads = attach_power(
        &mesh,
        &PowerInput::Table(BTreeMap::from([("switch".into(), 0.001)])),
        1.0,
        &limits,
    )
    .unwrap();
    let mut previous_peak = f64::INFINITY;
    for cap in [0.0, 20e-12, 40e-12] {
        let (decap_f_per_um2, decap_f) = if cap == 20e-12 {
            (cap / 0.25, BTreeMap::new())
        } else {
            (0.0, BTreeMap::from([("switch".into(), cap)]))
        };
        let wave = Waveform {
            schema: None,
            dt_ps: 0.25,
            steps: 1_200,
            pulses: vec![CurrentPulse {
                instance: Some("switch".into()),
                bbox_dbu: None,
                start_step: 80,
                end_step: 480,
                current_a: 0.01,
            }],
            decap_f_per_um2,
            decap_f,
        };
        let result = solve(&mesh, &loads, 1.0, IrSolverKind::Klu, Some(&wave), &limits).unwrap();
        let dynamic = result.transient.unwrap();
        assert_eq!(dynamic.factorizations, 1);
        assert_eq!(dynamic.peak_node, 1);
        assert!((20.0..=120.0).contains(&dynamic.peak_time_ps));
        assert!(dynamic.peak_drop_v < previous_peak);
        previous_peak = dynamic.peak_drop_v;

        let mut deck = String::from(
            "PDN transient oracle\nV1 n0 0 1\nRrail n0 n1 10\nIbias n1 0 0.001\nIpulse n1 0 PWL(0 0 20p 0 20.000001p 0.01 120p 0.01 120.000001p 0)\n",
        );
        if cap > 0.0 {
            writeln!(&mut deck, "Cdecap n1 0 {cap:.17e}").unwrap();
        }
        deck.push_str(".tran 0.25p 300p 0 0.25p\n.end\n");
        let reference = reference(&deck, mesh.nodes().len());
        let peak = reference.iter().map(|row| 1.0 - row[1]).fold(0.0, f64::max);
        let error_pct = (dynamic.peak_drop_v - peak).abs() / peak * 100.0;
        eprintln!(
            "C={cap:e} F peak {:.9e} V, RustSpice {peak:.9e} V, error {error_pct:.6}%",
            dynamic.peak_drop_v
        );
        assert!(error_pct <= 1.0, "{cap:e}: peak error {error_pct:.6}%");
    }
}
