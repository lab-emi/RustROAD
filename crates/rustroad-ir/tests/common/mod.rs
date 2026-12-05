// SPDX-License-Identifier: Apache-2.0
#![allow(dead_code)]

use rustroad_ir::mesh::{
    InstanceSpec, MESH_SCHEMA, MeshSpec, PadSpec, PinTap, Point, SegmentSpec, SupplyPinSpec,
    ViaSpec,
};
use rustroad_ir::tech::{IrTech, LayerRule, ViaRule};
use std::collections::BTreeMap;

pub fn tech() -> IrTech {
    let rule = LayerRule {
        r_sheet_ohm_per_sq: 0.1,
        thickness_um: 0.5,
        em_max_ma_per_um: 1.0,
        em_max_a_per_m2: 2e9,
        corner_squares: None,
    };
    IrTech {
        schema: "rustroad.ir-tech.v1".into(),
        name: None,
        sources: Vec::new(),
        notes: None,
        corner_squares: 1.0,
        layers: BTreeMap::from([("M1".into(), rule.clone()), ("M2".into(), rule)]),
        vias: BTreeMap::from([(
            "V1".into(),
            ViaRule {
                r_cut_ohm: 0.8,
                em_max_ma_per_cut: 0.4,
                layers: Some(["M1".into(), "M2".into()]),
            },
        )]),
    }
}

pub fn spec() -> MeshSpec {
    MeshSpec {
        schema: MESH_SCHEMA.into(),
        net: "VDD".into(),
        is_ground: false,
        dbu_per_micron: 1_000,
        segments: Vec::new(),
        rectangles: Vec::new(),
        vias: Vec::new(),
        pads: Vec::new(),
        instances: Vec::new(),
    }
}

pub fn wire(layer: &str, start: Point, end: Point, width_dbu: i64) -> SegmentSpec {
    SegmentSpec {
        layer: layer.into(),
        start,
        end,
        width_dbu,
    }
}

pub fn pad(layer: &str, at_dbu: Point) -> PadSpec {
    PadSpec {
        layer: layer.into(),
        at_dbu,
        voltage_v: None,
        r_pkg_ohm: 0.0,
    }
}

pub fn tap(layer: &str, at_dbu: Point) -> PinTap {
    PinTap {
        layer: layer.into(),
        at_dbu,
        bbox_dbu: None,
    }
}

pub fn cell(name: &str, layer: &str, [x, y]: Point) -> InstanceSpec {
    InstanceSpec {
        name: name.into(),
        bbox_dbu: [x - 250, y - 250, x + 250, y + 250],
        pins: vec![SupplyPinSpec {
            name: "PG".into(),
            taps: vec![tap(layer, [x, y])],
        }],
        is_macro: false,
        is_decap: false,
        decap_f: None,
    }
}

pub fn via(at_dbu: Point, cuts: u32) -> ViaSpec {
    ViaSpec {
        at_dbu,
        lower: "M1".into(),
        upper: "M2".into(),
        cut: "V1".into(),
        cuts,
        bbox_dbu: None,
    }
}

pub fn grid(width: i64, height: i64, multilayer: bool, pitch: i64) -> MeshSpec {
    let mut grid = spec();
    let top = if multilayer { "M2" } else { "M1" };
    for y in 0..height {
        grid.segments.push(wire(
            "M1",
            [0, y * pitch],
            [(width - 1) * pitch, y * pitch],
            pitch * 3 / 10,
        ));
    }
    for x in 0..width {
        grid.segments.push(wire(
            top,
            [x * pitch, 0],
            [x * pitch, (height - 1) * pitch],
            pitch * 4 / 10,
        ));
    }
    if multilayer {
        for x in 0..width {
            for y in 0..height {
                grid.vias.push(via([x * pitch, y * pitch], 4));
            }
        }
    }
    for x in (0..width).step_by(12) {
        for y in (0..height).step_by(12) {
            grid.pads.push(pad(top, [x * pitch, y * pitch]));
        }
    }
    grid
}
