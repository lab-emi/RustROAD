// SPDX-License-Identifier: Apache-2.0
use rustroad_ir::IrLimits;
use rustroad_ir::em::{EmLimit, check_em};
use rustroad_ir::loads::{CurrentLoads, PowerInput, attach_power};
use rustroad_ir::mesh::{BranchKind, MeshSpec, PdnMesh, Point, extract_mesh};
use rustroad_ir::overlay::build_overlay;
use rustroad_ir::solver::{IrSolverKind, Solution, solve};

mod common;
use common::{cell, pad, spec, tap, tech, via, wire};

fn grid(spec: &MeshSpec) -> PdnMesh {
    extract_mesh(spec, &tech(), None, &IrLimits::default()).unwrap()
}

fn static_result(mesh: &PdnMesh, power: &[(&str, f64)]) -> Solution {
    let limits = IrLimits::default();
    let power = PowerInput::Table(
        power
            .iter()
            .map(|(name, watts)| ((*name).into(), *watts))
            .collect(),
    );
    let loads = attach_power(mesh, &power, 1.0, &limits).unwrap();
    solve(mesh, &loads, 1.0, IrSolverKind::Klu, None, &limits).unwrap()
}

fn at(mesh: &PdnMesh, answer: &Solution, xy: Point) -> f64 {
    let id = mesh
        .nodes()
        .iter()
        .position(|node| node.at_dbu == xy)
        .unwrap();
    answer.drops_v[id]
}

fn line() -> MeshSpec {
    let mut spec = spec();
    spec.segments.push(wire("M1", [0, 0], [4_000, 0], 1_000));
    spec.pads.push(pad("M1", [0, 0]));
    spec.instances.push(cell("load", "M1", [4_000, 0]));
    spec
}

fn via_feed() -> MeshSpec {
    let mut spec = line();
    spec.segments.push(wire("M2", [0, 0], [0, 4_000], 1_000));
    spec.vias.push(via([0, 0], 4));
    spec.pads = vec![pad("M2", [0, 4_000])];
    spec
}

fn assert_disconnected(mesh: &PdnMesh, at: Point) {
    let violations = mesh.power_grid_violations();
    assert!(
        violations
            .items
            .iter()
            .any(|e| e.code == "FLOATING_PDN_COMPONENT" && e.at_dbu == at)
    );
    let loads = CurrentLoads {
        per_node_a: vec![0.0; mesh.nodes().len()],
        total_power_w: 0.0,
    };
    let error = solve(
        mesh,
        &loads,
        1.0,
        IrSolverKind::Auto,
        None,
        &IrLimits::default(),
    )
    .unwrap_err();
    assert_eq!(error.code, "PDN_DISCONNECTED");
    let overlay = build_overlay(mesh, None, &[], None).unwrap();
    assert!(overlay.heatmap.tiles.is_empty());
    assert!(overlay.markers.iter().any(|m| m.category == "pdn_open"));
}

#[test]
fn mutant_01_cut_via_stack() {
    let mut spec = via_feed();
    let good = grid(&spec);
    assert!(good.power_grid_violations().is_empty());
    spec.vias.clear();
    let open = grid(&spec);
    assert_disconnected(&open, [0, 0]);
    assert!(open.power_grid_violations().items.iter().any(|e| {
        e.code == "UNREACHABLE_SUPPLY_PIN"
            && e.instance.as_deref() == Some("load")
            && e.at_dbu == [4_000, 0]
    }));
}

#[test]
fn mutant_02_missing_stripe_raises_local_drop() {
    let mut spec = common::grid(3, 3, false, 4_000);
    spec.pads.push(pad("M1", [4_000, 0]));
    spec.instances.push(cell("load", "M1", [4_000, 8_000]));
    let intact = grid(&spec);
    let baseline = static_result(&intact, &[("load", 0.002)]);
    let original = at(&intact, &baseline, [4_000, 8_000]);
    spec.segments
        .retain(|wire| wire.start != [4_000, 0] || wire.end != [4_000, 8_000]);
    let defect = grid(&spec);
    let result = static_result(&defect, &[("load", 0.002)]);
    assert!(at(&defect, &result, [4_000, 8_000]) > original * 1.2);
    assert_eq!(defect.nodes()[result.worst_node].at_dbu, [4_000, 8_000]);
    assert_eq!(at(&defect, &result, [0, 0]), 0.0);
}

#[test]
fn mutant_03_open_standard_cell_rail() {
    let mut spec = spec();
    spec.segments = vec![
        wire("M1", [0, 0], [0, 2_000], 100),
        wire("M1", [0, 2_000], [4_000, 2_000], 100),
    ];
    spec.pads.push(pad("M1", [0, 0]));
    spec.instances.push(cell("row_cell", "M1", [3_000, 2_000]));
    assert!(grid(&spec).power_grid_violations().is_empty());
    spec.segments[1].start[0] = 2_000;
    let defect = grid(&spec);
    assert_disconnected(&defect, [2_000, 2_000]);
    assert!(
        defect
            .power_grid_violations()
            .items
            .iter()
            .any(|e| e.pin.as_deref() == Some("PG") && e.at_dbu == [3_000, 2_000])
    );
}

#[test]
fn mutant_04_open_macro_ring_increases_drop_at_macro_taps() {
    let mut spec = spec();
    spec.segments = vec![
        wire("M1", [0, 0], [4_000, 0], 400),
        wire("M1", [4_000, 0], [4_000, 4_000], 400),
        wire("M1", [4_000, 4_000], [0, 4_000], 400),
        wire("M1", [0, 4_000], [0, 0], 400),
    ];
    spec.pads.push(pad("M1", [0, 0]));
    let mut mac = cell("macro", "M1", [4_000, 4_000]);
    mac.is_macro = true;
    mac.bbox_dbu = [0, 0, 4_200, 4_200];
    mac.pins[0].taps.push(tap("M1", [4_000, 2_000]));
    spec.instances.push(mac);
    let intact = grid(&spec);
    assert_eq!(intact.instances()[0].nodes.len(), 2);
    let baseline = static_result(&intact, &[("macro", 0.002)]);
    spec.segments.remove(0);
    let defect = grid(&spec);
    let result = static_result(&defect, &[("macro", 0.002)]);
    assert!(result.drops_v[result.worst_node] > baseline.drops_v[baseline.worst_node] * 1.4);
    assert!(at(&defect, &result, [4_000, 2_000]) > at(&intact, &baseline, [4_000, 2_000]) * 1.4);
    let [x, y] = defect.nodes()[result.worst_node].at_dbu;
    assert!((0..4_200).contains(&x) && (0..4_200).contains(&y));
}

#[test]
fn mutant_05_half_width_triggers_metal_em() {
    let mut spec = line();
    let baseline = grid(&spec);
    let solve = |mesh: &PdnMesh| static_result(mesh, &[("load", 0.0008)]);
    assert!(
        check_em(&baseline, &tech(), &solve(&baseline))
            .unwrap()
            .is_empty()
    );
    spec.segments[0].width_dbu /= 2;
    let mesh = grid(&spec);
    let violations = check_em(&mesh, &tech(), &solve(&mesh)).unwrap();
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].bbox_dbu, [0, -250, 4_000, 250]);
    assert!((violations[0].utilization - 1.6).abs() < 1e-12);
    match violations[0].limit {
        EmLimit::Metal {
            density_a_per_m2,
            density_ma_per_um,
            ..
        } => {
            assert!((density_a_per_m2 - 3.2e9).abs() < 1e-5);
            assert!((density_ma_per_um - 1.6).abs() < 1e-12);
        }
        EmLimit::Via { .. } => panic!("missing metal EM violation"),
    }
}

#[test]
fn mutant_06_fewer_via_cuts_trigger_via_em() {
    let mut spec = via_feed();
    let intact = grid(&spec);
    let solve = |mesh: &PdnMesh| static_result(mesh, &[("load", 0.0008)]);
    assert!(
        check_em(&intact, &tech(), &solve(&intact))
            .unwrap()
            .is_empty()
    );
    spec.vias[0].cuts = 1;
    let mesh = grid(&spec);
    let violation = check_em(&mesh, &tech(), &solve(&mesh))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(violation.from_dbu, [0, 0]);
    assert!((violation.utilization - 2.0).abs() < 1e-12);
    assert!(matches!(violation.limit, EmLimit::Via { cuts: 1, .. }));
    let r = |mesh: &PdnMesh| {
        mesh.branches()
            .iter()
            .find(|e| matches!(e.kind, BranchKind::Via { .. }))
            .unwrap()
            .resistance_ohm
    };
    assert_eq!(r(&mesh), 4.0 * r(&intact));
}

#[test]
fn mutant_07_tenfold_switching_current_pinpoints_hotspot() {
    let mut spec = line();
    spec.segments.push(wire("M1", [0, 0], [-4_000, 0], 1_000));
    spec.instances.push(cell("control", "M1", [-4_000, 0]));
    let mesh = grid(&spec);
    let baseline = static_result(&mesh, &[("control", 0.0004), ("load", 0.0004)]);
    let spike = static_result(&mesh, &[("control", 0.0004), ("load", 0.004)]);
    assert!(
        (at(&mesh, &spike, [4_000, 0]) / at(&mesh, &baseline, [4_000, 0]) - 10.0).abs() < 1e-12
    );
    assert_eq!(
        at(&mesh, &spike, [-4_000, 0]),
        at(&mesh, &baseline, [-4_000, 0])
    );
    let overlay = build_overlay(&mesh, Some(&spike), &[], None).unwrap();
    assert!(
        overlay
            .markers
            .iter()
            .any(|m| m.category == "ir_hotspot" && m.bbox_dbu == [4_000, 0, 4_001, 1])
    );
}

#[test]
fn mutant_08_half_the_voltage_sources_double_the_drop() {
    let mut spec = line();
    spec.pads.push(pad("M1", [4_000, 0]));
    spec.instances = vec![cell("load", "M1", [2_000, 0])];
    let intact = grid(&spec);
    let baseline = static_result(&intact, &[("load", 0.001)]);
    spec.pads.pop();
    let reduced = grid(&spec);
    let result = static_result(&reduced, &[("load", 0.001)]);
    assert!(
        (result.drops_v[result.worst_node] / baseline.drops_v[baseline.worst_node] - 2.0).abs()
            < 1e-12
    );
}

#[test]
fn mutant_09_floating_metal_island_is_reported() {
    let mut spec = line();
    assert!(grid(&spec).power_grid_violations().is_empty());
    spec.segments
        .push(wire("M1", [7_000, 8_000], [9_000, 8_000], 200));
    assert_disconnected(&grid(&spec), [7_000, 8_000]);
}

#[test]
fn mutant_10_invalid_zero_width_is_coded() {
    let mut spec = line();
    assert!(grid(&spec).power_grid_violations().is_empty());
    spec.segments[0].width_dbu = 0;
    let error = extract_mesh(&spec, &tech(), None, &IrLimits::default()).unwrap_err();
    assert_eq!(error.code, "INVALID_PDN");
    assert!(error.message.contains("zero-width"));
}
