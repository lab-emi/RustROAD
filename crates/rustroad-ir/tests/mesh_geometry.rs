// SPDX-License-Identifier: Apache-2.0
use rustroad_ir::IrLimits;
use rustroad_ir::mesh::{BranchKind, MetalRect, extract_mesh};

mod common;
use common::{pad, spec, tech, via, wire};

#[test]
fn overlapping_collinear_metal_uses_union_width_and_exact_t_junction() {
    let mut tech = tech();
    tech.corner_squares = 0.56;
    let mut spec = spec();
    spec.segments = vec![
        wire("M1", [-10_000, -31], [10_000, -31], 300),
        wire("M1", [5_000, -31], [-5_000, -31], 701),
        wire("M1", [0, -31], [0, 5_000], 400),
        wire("M1", [-5_000, -31], [5_000, -31], 701),
    ];
    spec.pads.push(pad("M1", [-10_000, -31]));
    let mesh = extract_mesh(&spec, &tech, None, &IrLimits::default()).unwrap();
    assert!(mesh.power_grid_violations().is_empty());
    assert_eq!(mesh.nodes().len(), 6);
    assert_eq!(mesh.branches().len(), 5);
    let joint = mesh
        .nodes()
        .iter()
        .position(|node| node.at_dbu == [0, -31])
        .unwrap();
    for branch in mesh.branches() {
        let [a, b] = branch.nodes.map(|i| mesh.nodes()[i].at_dbu);
        let length = a[0].abs_diff(b[0]) + a[1].abs_diff(b[1]);
        let meets_t = branch.nodes.contains(&joint);
        let width = if a[0] == b[0] {
            400
        } else if meets_t {
            701
        } else {
            300
        };
        assert!(matches!(branch.kind, BranchKind::Metal { width_dbu, .. } if width_dbu == width));
        let expected = 0.1 * (length as f64 / width as f64 - if meets_t { 0.22 } else { 0.0 });
        assert!((branch.resistance_ohm - expected).abs() < 1e-14);
    }
}

#[test]
fn missing_intermediate_landing_reports_every_open_via() {
    let mut tech = tech();
    tech.layers.insert("M3".into(), tech.layers["M2"].clone());
    let mut rule = tech.vias["V1"].clone();
    rule.layers = Some(["M2".into(), "M3".into()]);
    tech.vias.insert("V2".into(), rule);
    let mut spec = spec();
    spec.segments = vec![
        wire("M1", [0, 0], [4_000, 0], 200),
        wire("M3", [0, 0], [0, 4_000], 200),
    ];
    spec.pads.push(pad("M3", [0, 4_000]));
    let mut top = via([0, 0], 2);
    top.lower = "M2".into();
    top.upper = "M3".into();
    top.cut = "V2".into();
    spec.vias = vec![via([0, 0], 2), top];
    let limits = IrLimits::default();
    let missing = extract_mesh(&spec, &tech, None, &limits).unwrap();
    let vias: Vec<_> = missing
        .power_grid_violations()
        .items
        .iter()
        .filter(|issue| issue.code == "MISSING_VIA_LANDING")
        .collect();
    assert_eq!(vias.len(), 2);
    assert!(
        vias.iter()
            .all(|issue| issue.at_dbu == [0, 0] && issue.layer.as_deref() == Some("M2"))
    );
    spec.rectangles.push(MetalRect {
        layer: "M2".into(),
        bbox_dbu: [-200, 0, 200, 200],
    });
    let complete = extract_mesh(&spec, &tech, None, &limits).unwrap();
    assert!(complete.power_grid_violations().is_empty());
}

#[test]
fn all_shipped_pdk_presets_validate() {
    use std::path::Path;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pdk");
    for file in [
        "ihp-ir-tech.json",
        "sky130-ir-tech.json",
        "gf180-ir-tech.json",
    ] {
        let tech = rustroad_ir::tech::IrTech::read(&root.join(file), &IrLimits::default()).unwrap();
        assert_eq!(tech.corner_squares, 0.56);
        assert!(!tech.sources.is_empty());
    }
}
