//! Self-authored export-gds integration fixture: four 1 x 2 um masters (one
//! with a child GDS structure), three routing layers, two cut layers/vias, two
//! ten-site rows (N and FS) and a fully routed seven-net design.
//! Before implementation: each case holds < 1 MiB of LEF/JSON/GDS text and
//! < 64 KiB of streamed output; four test workers stay < 16 MiB incremental.
//! No path, cut or clause enumeration; routing uses the existing hard caps.
//! Independent geometry/DRC/LVS oracles for real PDKs live in
//! scripts/verify_gds.py; this test checks structure, determinism, read-only
//! behaviour and every explicit failure mode.

use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use rustroad_formats::gds::{self, ElementKind, GdsLimits, GdsWriter, Real8, Strans};
use rustroad_workspace::gds::{ExportOptions, FIXED_DATES, ViaStyle, export_gds};
use rustroad_workspace::gds_merge::MergeStyle;
use rustroad_workspace::pdk::{ImportSources, import_pdk_with_config};
use rustroad_workspace::physical::{PhysicalConfig, TieCell};
use rustroad_workspace::{Error, place};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const TECHNOLOGY: &str = "VERSION 5.8 ;\n\
UNITS DATABASE MICRONS 1000 ; END UNITS\n\
MANUFACTURINGGRID 0.01 ;\n\
LAYER M1 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; THICKNESS 0.2 ; END M1\n\
LAYER V1 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V1\n\
LAYER M2 TYPE ROUTING ; DIRECTION VERTICAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; THICKNESS 0.2 ; END M2\n\
LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\n\
LAYER M3 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; THICKNESS 0.2 ; END M3\n\
SITE s CLASS CORE ; SYMMETRY X Y ; SIZE 1 BY 2 ; END s\n\
VIA V12 DEFAULT\n\
LAYER M1 ; RECT -0.05 -0.05 0.05 0.05 ;\n\
LAYER V1 ; RECT -0.03 -0.03 0.03 0.03 ;\n\
LAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ; END V12\n\
VIA V23 DEFAULT\n\
LAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\n\
LAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\n\
LAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\n\
END LIBRARY\n";

fn library(foreign: &dyn Fn(&str) -> String) -> String {
    let mut text = String::from("VERSION 5.8 ;\n");
    for name in ["BUF", "HI", "LO", "FILL"] {
        text.push_str(&format!(
            "MACRO {name}\nCLASS CORE ; {} ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n",
            foreign(name)
        ));
        if name == "BUF" {
            text.push_str("PIN A DIRECTION INPUT ; USE SIGNAL ; ANTENNAGATEAREA 0.015 ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n");
        }
        if name != "FILL" {
            text.push_str("PIN Y DIRECTION OUTPUT ; USE SIGNAL ; ANTENNADIFFAREA 0.02 ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n");
        }
        text.push_str("PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n");
        text.push_str("PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n");
        text.push_str(&format!("END {name}\n"));
    }
    text.push_str("END LIBRARY\n");
    text
}
fn same_name(name: &str) -> String {
    format!("FOREIGN {name} ;")
}

fn limits() -> Limits {
    Limits {
        max_cells: 1000,
        max_rows: 16,
        max_expansions: 5000,
    }
}
fn config() -> PhysicalConfig {
    PhysicalConfig {
        macro_supply: None,
        rail_via_stack: Vec::new(),
        power_net: "VDD".into(),
        ground_net: "VSS".into(),
        power_pin: "VDD".into(),
        ground_pin: "VSS".into(),
        body_power_pins: Vec::new(),
        body_ground_pins: Vec::new(),
        rail_layer: "M1".into(),
        strap_layer: "M2".into(),
        via: "V12".into(),
        io_layer: "M3".into(),
        tie_high: TieCell {
            cell: "HI".into(),
            pin: "Y".into(),
            rail_input: None,
        },
        tie_low: TieCell {
            cell: "LO".into(),
            pin: "Y".into(),
            rail_input: None,
        },
        constant_cells: Vec::new(),
        filler_cells: vec!["FILL".into()],
        alternating_rows: true,
        cell_spacing_sites: 0,
        placement_blockages: Vec::new(),
        io_width: None,
        io_min_area: false,
        io_spacing: None,
        supply_mesh: None,
        strap_width: None,
        strap_spacing: None,
        supply_left_inset: None,
        max_added_cells: 64,
        max_tie_fanout: 8,
        tap: None,
        port_buffer: None,
        input_buffer: None,
        clock: Some(rustroad_workspace::clock::ClockConfig {
            extra_ports: Vec::new(),
            max_padded_utilization_milli: None,
            defer_seeded_detail: false,
            root_net: None,
            port: "a".into(),
            cell: "BUF".into(),
            input_pin: "A".into(),
            output_pin: "Y".into(),
            sink_pin: "A".into(),
            extra_sink_pins: Vec::new(),
            max_fanout: 2,
            max_buffers: 10,
            max_work: 1000,
            level_cells: Vec::new(),
            level_fanout: Vec::new(),
            root_at_driver: false,
            clustering: Default::default(),
            regroup_prefixes: Vec::new(),
            seed_from_placement: false,
        }),
        placer: None,
        io_plan: None,
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    cell_lef: PathBuf,
    head: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn fixture(technology: &str, foreign: &dyn Fn(&str) -> String, dbu: i64) -> Fixture {
    fixture_until(technology, foreign, dbu, true)
}
/// The fixture after clock synthesis (`route == false`: placed rows, supply
/// rails/straps/vias and clock buffers, no signal routing) or after routing.
fn fixture_until(
    technology: &str,
    foreign: &dyn Fn(&str) -> String,
    dbu: i64,
    route: bool,
) -> Fixture {
    let parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.work/gds-tests");
    fs::create_dir_all(&parent).unwrap();
    let root = parent.join(format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).unwrap();
    let sources = ImportSources {
        technology_lef: root.join("technology.lef"),
        cell_lef: root.join("cells.lef"),
        netlist: root.join("mapped.v"),
        floorplan: root.join("floorplan.json"),
    };
    fs::write(&sources.technology_lef, technology).unwrap();
    fs::write(&sources.cell_lef, library(foreign)).unwrap();
    fs::write(
        &sources.netlist,
        "module chip(input a, output y, output h, output l); BUF b0(.A(a),.Y(y)); BUF b1(.A(a),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule",
    )
    .unwrap();
    let k = dbu / 1000;
    let floorplan = serde_json::json!({
        "name":"chip", "units_per_micron":dbu,
        "die_area":{"lx":0,"ly":0,"ux":20000*k,"uy":20000*k},
        "core_area":{"lx":5000*k,"ly":5000*k,"ux":15000*k,"uy":9000*k},
        "site":{"name":"s","width":1000*k,"height":2000*k},
        "rows":[{"x_start":5000*k,"x_end":15000*k,"y":5000*k,"orientation":"N"},
                 {"x_start":5000*k,"x_end":15000*k,"y":7000*k,"orientation":"FS"}]
    });
    fs::write(&sources.floorplan, serde_json::to_vec(&floorplan).unwrap()).unwrap();
    let config_path = root.join("physical.json");
    fs::write(&config_path, serde_json::to_vec(&config()).unwrap()).unwrap();
    let workspace = root.join("workspace");
    let imported = import_pdk_with_config(
        &workspace,
        "rev0",
        &sources,
        &limits(),
        &ConnectivityLimits::default(),
        Some(&config_path),
    )
    .unwrap();
    let placed = place(&workspace, &imported.revision, &limits()).unwrap();
    let sdc = root.join("clock.sdc");
    fs::write(&sdc, "create_clock -name core -period 10 [get_ports a]\nset_clock_transition 0.1 [get_clocks core]\nset_max_fanout 2 [current_design]\n").unwrap();
    let clocked = rustroad_workspace::clock::synthesize_with_sdc(
        &workspace,
        &placed.revision,
        &limits(),
        Some(&sdc),
    )
    .unwrap();
    if !route {
        return Fixture {
            head: format!("{}\n", clocked.revision),
            cell_lef: sources.cell_lef,
            root,
            workspace,
        };
    }
    let routing = root.join("routing.json");
    let step = 400 * k;
    let value = serde_json::json!({"grid_step":step,"access_layer":"M2","layers":[{"name":"M1","spacing":200*k},{"name":"M2","spacing":200*k},{"name":"M3","spacing":200*k}],"vias":[{"name":"V12","cut_spacing":60*k},{"name":"V23","cut_spacing":60*k}],"max_skew_ns":1.0});
    fs::write(&routing, serde_json::to_vec(&value).unwrap()).unwrap();
    let routed = rustroad_workspace::routing::route(
        &workspace,
        &clocked.revision,
        &routing,
        rustroad_workspace::routing::RouteScope::All,
        &limits(),
    )
    .unwrap();
    assert_eq!(routed.routed_nets, Some(7));
    Fixture {
        head: format!("{}\n", routed.revision),
        cell_lef: sources.cell_lef,
        root,
        workspace,
    }
}

const UNITS_HEX: [&str; 2] = ["3e4189374bc6a7f0", "3944b82fa09b5a54"];
fn units() -> [Real8; 2] {
    UNITS_HEX.map(|h| Real8(u64::from_str_radix(h, 16).unwrap().to_be_bytes()))
}
/// Synthetic "PDK" cell library: BUF references LEAF; UNUSED is never placed.
fn cell_gds(path: &Path, omit: &str, extra: &[&str]) -> Vec<u8> {
    let mut w = GdsWriter::new(Vec::new(), 1 << 20, 1 << 16);
    w.begin_library(5, &[71, 2, 3, 4, 5, 6, 71, 2, 3, 4, 5, 6], "cells", units())
        .unwrap();
    for name in ["LEAF", "BUF", "HI", "LO", "FILL", "UNUSED"]
        .into_iter()
        .chain(extra.iter().copied())
    {
        if name == omit {
            continue;
        }
        w.begin_structure(name, &[71, 2, 3, 4, 5, 6, 71, 2, 3, 4, 5, 6])
            .unwrap();
        w.rectangle(64, 20, [0, 0, 1000, 2000]).unwrap();
        w.text(68, 5, [400, 500], "A").unwrap();
        if name == "BUF" {
            w.sref("LEAF", None, [100, 100]).unwrap();
        }
        w.end_structure().unwrap();
    }
    w.end_library().unwrap();
    let bytes = w.into_inner().unwrap();
    fs::write(path, &bytes).unwrap();
    bytes
}
fn layer_map(path: &Path, edit: &dyn Fn(&mut serde_json::Value)) {
    let sha = "0".repeat(64);
    let cite = serde_json::json!([{"source":"spec","sha256":sha,"lines":[1]}]);
    let routing = |lef: &str, n: i64| {
        serde_json::json!({"lef":lef,"kind":"routing","net":[[n,0]],"special_net":[[n,0]],"via":[[n,0]],
            "pin":[[n,0],[n,2]],"label":[n,1],"cite":cite})
    };
    let cut =
        |lef: &str, n: i64| serde_json::json!({"lef":lef,"kind":"cut","via":[[n,0]],"cite":cite});
    let mut value = serde_json::json!({
        "schema":"rustroad.gds-layer-map.v1","pdk":"toy","library":"toy_cells",
        "sources":[{"id":"spec","role":"test","path":"tests/gds_export.rs","sha256":sha,"bytes":1}],
        "layers":[routing("M1",1),cut("V1",10),routing("M2",2),cut("V2",11),routing("M3",3)],
        "boundary":{"layer":[100,0],"cite":cite}
    });
    edit(&mut value);
    fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    out
}
fn code(error: Error) -> &'static str {
    match error {
        Error::Gds { code, .. } => code,
        other => panic!("expected a coded GDS error, got {other}"),
    }
}

#[test]
fn routed_workspace_streams_deterministically_and_read_only() {
    let f = fixture(TECHNOLOGY, &same_name, 1000);
    let cells = f.root.join("cells.gds");
    let source = cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let before = tree(&f.workspace);
    let first = f.root.join("first.gds");
    let report = export_gds(
        &f.workspace,
        &ExportOptions::new(cells.clone(), map.clone(), first.clone()),
        &limits(),
    )
    .unwrap();
    assert_eq!(
        tree(&f.workspace),
        before,
        "export must not touch the workspace"
    );
    assert_eq!(
        fs::read_to_string(f.workspace.join("HEAD")).unwrap(),
        f.head
    );
    assert_eq!(report.status, "written");
    assert_eq!(report.coordinate_divisor, 1);
    // Only placed masters (BUF, FILL) and BUF's child LEAF are copied.
    assert_eq!(report.foreign_bindings_checked, 2);
    assert_eq!(report.pdk_structures, ["LEAF", "BUF", "FILL"]);
    // Default: the legacy stream (one rectangle per run and patch, via
    // structures and SREFs) that the structural harnesses inspect.
    assert_eq!((report.shape_merge, report.via_style), ("off", "cells"));
    assert_eq!(report.via_structures, ["VIA_V12", "VIA_V23"]);
    let bytes = fs::read(&first).unwrap();
    assert_eq!(report.output.bytes, bytes.len() as u64);
    assert_eq!(report.output.sha256, {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(&bytes))
    });

    // Re-export is byte-identical; copied cells equal the source structures.
    let second = f.root.join("second.gds");
    export_gds(
        &f.workspace,
        &ExportOptions::new(cells.clone(), map.clone(), second.clone()),
        &limits(),
    )
    .unwrap();
    assert_eq!(fs::read(&second).unwrap(), bytes);
    let input = gds::parse_library(&source, &GdsLimits::default(), true).unwrap();
    let output = gds::parse_library(&bytes, &GdsLimits::default(), true).unwrap();
    assert_eq!(output.units, input.units);
    assert_eq!(output.dates, FIXED_DATES);
    let index = input.index();
    for s in output.structures.iter().take(3) {
        assert_eq!(
            &bytes[s.source.clone()],
            &source[input.structures[index[s.name.as_str()]].source.clone()]
        );
    }
    let top = output.structures.last().unwrap();
    assert_eq!(top.name, "chip");
    assert_eq!(top.dates, FIXED_DATES);
    let count = |k: ElementKind| top.elements.iter().filter(|e| e.kind == k).count();
    let e = &report.elements;
    assert_eq!(
        count(ElementKind::Sref),
        e.instances + e.routed_vias + e.supply_vias
    );
    assert_eq!(
        count(ElementKind::Boundary),
        e.routed_wires + e.routed_patches + e.supply_wires + e.pin_shapes + 1
    );
    assert_eq!(e.merged_rectangles + e.merged_polygons, 0);
    assert!(e.routed_wires < e.stored_wire_records, "runs are merged");
    // Opt-in stream: each net's metal (wires, patches, supply geometry and
    // via shapes) as maximal non-overlapping rectangles, no via structures.
    let merged = f.root.join("merged.gds");
    let mut options = ExportOptions::new(cells.clone(), map.clone(), merged.clone());
    options.merge = MergeStyle::Rectangles;
    options.vias = ViaStyle::Flat;
    let flat = export_gds(&f.workspace, &options, &limits()).unwrap();
    assert_eq!((flat.shape_merge, flat.via_style), ("rectangles", "flat"));
    assert!(flat.via_structures.is_empty());
    let flat_library =
        gds::parse_library(&fs::read(&merged).unwrap(), &GdsLimits::default(), true).unwrap();
    let flat_top = flat_library.structures.last().unwrap();
    let flat_count = |k: ElementKind| flat_top.elements.iter().filter(|x| x.kind == k).count();
    let m = &flat.elements;
    assert_eq!(flat_count(ElementKind::Sref), m.instances);
    assert_eq!(m.merged_polygons, 0);
    assert_eq!(
        flat_count(ElementKind::Boundary),
        m.merged_rectangles + m.pin_shapes + 1
    );
    // Each fixture via has three shapes (two metals and a cut).
    assert!(
        m.merged_rectangles
            < m.routed_wires
                + m.routed_patches
                + m.supply_wires
                + 3 * (m.routed_vias + m.supply_vias)
    );
    assert_eq!(flat_count(ElementKind::Text), 6);
    fs::remove_file(&merged).unwrap();
    assert_eq!(count(ElementKind::Text), 6, "a, y, h, l, VDD, VSS");
    assert!(e.routed_wires > 0 && e.routed_vias > 0 && e.supply_vias > 0);
    // FS rows reflect about x at y + height; N rows have no STRANS.
    let snapshot = rustroad_workspace::read(&f.workspace, &limits()).unwrap();
    let records: Vec<_> = snapshot.records().collect();
    for (r, element) in records.iter().zip(top.elements.iter()) {
        if r.y == 7000 {
            assert_eq!(element.strans, Some(Strans::reflect_x()));
            assert_eq!(element.xy, vec![[r.x as i32, (r.y + r.height) as i32]]);
        } else {
            assert_eq!(element.strans, None);
            assert_eq!(element.xy, vec![[r.x as i32, r.y as i32]]);
        }
    }
    // Labels sit at pin centres on the label datatype; pins on both targets.
    let state = snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .clone()
        .unwrap();
    drop(snapshot);
    for pin in &state.io_pins {
        let text = top
            .elements
            .iter()
            .find(|x| x.string.as_deref() == Some(pin.name.as_str()))
            .unwrap();
        assert_eq!((text.layer, text.datatype), (Some(3), Some(1)));
        assert_eq!(
            text.xy,
            vec![[
                ((pin.rect.lx + pin.rect.ux) / 2) as i32,
                ((pin.rect.ly + pin.rect.uy) / 2) as i32
            ]]
        );
    }
    let boundary = top.elements.iter().find(|x| x.layer == Some(100)).unwrap();
    assert_eq!(boundary.xy[2], [20000, 20000]);

    // Output inside the workspace, onto an input, or over a directory: refused.
    for out in [
        f.workspace.join("x.gds"),
        cells.clone(),
        f.root.join("revisions-dir"),
    ] {
        if out.ends_with("revisions-dir") {
            fs::create_dir_all(&out).unwrap();
        }
        let error = export_gds(
            &f.workspace,
            &ExportOptions::new(cells.clone(), map.clone(), out),
            &limits(),
        )
        .unwrap_err();
        assert!(matches!(
            code(error),
            "GDS_OUTPUT_IN_WORKSPACE" | "GDS_OUTPUT"
        ));
    }
    assert_eq!(tree(&f.workspace), before);
    // Output caps are hard errors and leave nothing behind.
    let capped = f.root.join("capped.gds");
    let mut options = ExportOptions::new(cells.clone(), map.clone(), capped.clone());
    options.max_output_bytes = 512;
    assert_eq!(
        code(export_gds(&f.workspace, &options, &limits()).unwrap_err()),
        "GDS_BUDGET"
    );
    assert!(!capped.exists());
    let leftovers = fs::read_dir(&f.root)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
}

/// Exact area of a union of rectangles by coordinate compression (test-only,
/// independent of the export code).
fn union_area(rects: &[[i64; 4]]) -> i128 {
    let mut xs: Vec<i64> = rects.iter().flat_map(|r| [r[0], r[2]]).collect();
    let mut ys: Vec<i64> = rects.iter().flat_map(|r| [r[1], r[3]]).collect();
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let mut area = 0i128;
    for i in 0..xs.len().saturating_sub(1) {
        for j in 0..ys.len().saturating_sub(1) {
            if rects
                .iter()
                .any(|r| r[0] <= xs[i] && xs[i] < r[2] && r[1] <= ys[j] && ys[j] < r[3])
            {
                area += i128::from(xs[i + 1] - xs[i]) * i128::from(ys[j + 1] - ys[j]);
            }
        }
    }
    area
}

#[test]
fn def_and_gds_write_merged_runs_with_the_stored_lattice_metal() {
    let f = fixture(TECHNOLOGY, &same_name, 1000);
    let snapshot = rustroad_workspace::read(&f.workspace, &limits()).unwrap();
    let mut def = Vec::new();
    snapshot.export_def(&mut def).unwrap();
    let routing = snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .routing
        .clone()
        .unwrap();
    let nets: Vec<String> = snapshot
        .connectivity()
        .unwrap()
        .nets
        .iter()
        .map(|n| n.name.clone())
        .collect();
    drop(snapshot);
    // All toy routing layers have WIDTH 0.2 um: half width 100 DBU.
    let rect = |a: [i64; 2], b: [i64; 2]| {
        [
            a[0].min(b[0]) - 100,
            a[1].min(b[1]) - 100,
            a[0].max(b[0]) + 100,
            a[1].max(b[1]) + 100,
        ]
    };
    let mut stored = BTreeMap::<(String, String), Vec<[i64; 4]>>::new();
    for w in &routing.routes.wires {
        stored
            .entry((
                nets[w.net as usize].clone(),
                routing.layers[w.layer as usize].clone(),
            ))
            .or_default()
            .push(rect(w.start, w.end));
    }
    // Wire paths of the DEF NETS section, per (net, layer).
    let text = String::from_utf8(def).unwrap();
    let body = text.split("\nNETS ").nth(1).unwrap();
    let body = body.split("\nEND NETS").next().unwrap();
    let mut written = BTreeMap::<(String, String), Vec<[i64; 4]>>::new();
    let mut net = String::new();
    let mut paths = 0usize;
    for line in body.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.first() == Some(&"-") {
            net = t[1].to_string();
            continue;
        }
        let at = match t.first() {
            Some(&"NEW") => 1,
            Some(&"+") if t.get(1) == Some(&"ROUTED") => 2,
            _ => continue,
        };
        // A standard connected route may continue after each point/via. Expand
        // its wire segments independently of the exporter before comparing metal.
        let mut layer = t[at];
        assert_eq!(t[at + 1], "(");
        let mut point = [
            t[at + 2].parse::<i64>().unwrap(),
            t[at + 3].parse().unwrap(),
        ];
        assert_eq!(t[at + 4], ")");
        let mut cursor = at + 5;
        while cursor < t.len() {
            match t[cursor] {
                "(" => {
                    let next = [
                        t[cursor + 1].parse::<i64>().unwrap(),
                        t[cursor + 2].parse().unwrap(),
                    ];
                    assert_eq!(t[cursor + 3], ")");
                    written
                        .entry((net.clone(), layer.to_string()))
                        .or_default()
                        .push(rect(point, next));
                    point = next;
                    paths += 1;
                    cursor += 4;
                }
                "RECT" | ";" => break,
                via => {
                    // These are the two original masters in this fixed LEF fixture.
                    layer = match (via, layer) {
                        ("V12", "M1") => "M2",
                        ("V12", "M2") => "M1",
                        ("V23", "M2") => "M3",
                        ("V23", "M3") => "M2",
                        _ => panic!("unexpected fixture via {via} on {layer}"),
                    };
                    cursor += 1;
                }
            }
        }
    }
    assert_eq!(
        stored.keys().collect::<Vec<_>>(),
        written.keys().collect::<Vec<_>>()
    );
    for (key, rects) in &stored {
        let both: Vec<[i64; 4]> = rects.iter().chain(&written[key]).copied().collect();
        let a = union_area(rects);
        assert_eq!(a, union_area(&written[key]), "{key:?}");
        assert_eq!(a, union_area(&both), "{key:?} unions differ");
    }
    assert!(paths < routing.routes.wires.len(), "{paths} paths");
    // GDS writes the same runs: one rectangle per run (one net target here).
    let cells = f.root.join("cells.gds");
    cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let report = export_gds(
        &f.workspace,
        &ExportOptions::new(cells, map, f.root.join("runs.gds")),
        &limits(),
    )
    .unwrap();
    assert_eq!(report.elements.routed_wires, paths);
    assert_eq!(
        report.elements.stored_wire_records,
        routing.routes.wires.len()
    );
    assert_eq!(report.elements.routed_patches, routing.routes.patches.len());
}

/// Top-level BOUNDARY elements plus the shapes of SREFed `VIA_*` structures
/// (translated; via SREFs carry no STRANS), as (layer, datatype, closed xy).
fn flat_metal(library: &gds::Library) -> Vec<(i16, i16, Vec<[i64; 2]>)> {
    let top = library.structures.last().unwrap();
    let index = library.index();
    let mut out = Vec::new();
    let mut add = |e: &gds::Element, dx: i64, dy: i64| {
        let xy =
            e.xy.iter()
                .map(|p| [i64::from(p[0]) + dx, i64::from(p[1]) + dy])
                .collect();
        out.push((e.layer.unwrap(), e.datatype.unwrap(), xy));
    };
    for e in &top.elements {
        match e.kind {
            ElementKind::Boundary => add(e, 0, 0),
            ElementKind::Sref if e.sname.as_deref().is_some_and(|n| n.starts_with("VIA_")) => {
                assert_eq!(e.strans, None);
                let via = &library.structures[index[e.sname.as_deref().unwrap()]];
                for v in via
                    .elements
                    .iter()
                    .filter(|v| v.kind == ElementKind::Boundary)
                {
                    add(v, i64::from(e.xy[0][0]), i64::from(e.xy[0][1]));
                }
            }
            _ => {}
        }
    }
    out
}

/// Even-odd coverage of each compressed-grid cell centre by the shapes on
/// `layer`/`datatype` (independent of the exporter).
fn coverage(
    shapes: &[(i16, i16, Vec<[i64; 2]>)],
    layer: i16,
    datatype: i16,
    xs: &[i64],
    ys: &[i64],
) -> Vec<u32> {
    let shapes: Vec<&Vec<[i64; 2]>> = shapes
        .iter()
        .filter(|s| s.0 == layer && s.1 == datatype)
        .map(|s| &s.2)
        .collect();
    let mut out = Vec::new();
    for i in 0..xs.len().saturating_sub(1) {
        for j in 0..ys.len().saturating_sub(1) {
            let (cx, cy) = (xs[i] + xs[i + 1], ys[j] + ys[j + 1]);
            let mut n = 0;
            for xy in &shapes {
                let mut inside = false;
                for k in 0..xy.len() - 1 {
                    let (a, b) = (xy[k], xy[k + 1]);
                    if a[0] == b[0]
                        && 2 * a[0] > cx
                        && 2 * a[1].min(b[1]) < cy
                        && cy < 2 * a[1].max(b[1])
                    {
                        inside = !inside;
                    }
                }
                n += u32::from(inside);
            }
            out.push(n);
        }
    }
    out
}

#[test]
fn merged_styles_and_flat_vias_write_the_same_geometry() {
    let f = fixture(TECHNOLOGY, &same_name, 1000);
    let cells = f.root.join("cells.gds");
    cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let export = |style: MergeStyle, vias: ViaStyle| {
        let out = f.root.join(format!("{}-{}.gds", style.name(), vias.name()));
        let mut options = ExportOptions::new(cells.clone(), map.clone(), out.clone());
        options.merge = style;
        options.vias = vias;
        let report = export_gds(&f.workspace, &options, &limits()).unwrap();
        assert_eq!(
            (report.shape_merge, report.via_style),
            (style.name(), vias.name())
        );
        let again = f
            .root
            .join(format!("{}-{}-again.gds", style.name(), vias.name()));
        options.out = again.clone();
        export_gds(&f.workspace, &options, &limits()).unwrap();
        let bytes = fs::read(&out).unwrap();
        assert_eq!(
            fs::read(&again).unwrap(),
            bytes,
            "{style:?} {vias:?} is deterministic"
        );
        (
            report,
            gds::parse_library(&bytes, &GdsLimits::default(), true).unwrap(),
        )
    };
    let (legacy, reference) = export(MergeStyle::Off, ViaStyle::Cells);
    assert_eq!(
        legacy.elements.merged_rectangles + legacy.elements.merged_polygons,
        0
    );
    assert_eq!(legacy.via_structures, ["VIA_V12", "VIA_V23"]);
    let base = flat_metal(&reference);
    let top_of = |l: &gds::Library| l.structures.last().unwrap().clone();
    let kept = kept_elements;
    let reference_kept = kept(&top_of(&reference));
    for (style, vias) in [
        (MergeStyle::Rectangles, ViaStyle::Cells),
        (MergeStyle::Polygons, ViaStyle::Cells),
        (MergeStyle::Off, ViaStyle::Flat),
        (MergeStyle::Rectangles, ViaStyle::Flat),
        (MergeStyle::Polygons, ViaStyle::Flat),
    ] {
        let (report, library) = export(style, vias);
        let top = top_of(&library);
        assert_eq!(kept(&top), reference_kept, "{style:?} {vias:?}");
        let shapes = flat_metal(&library);
        let mut xs: Vec<i64> = base
            .iter()
            .chain(&shapes)
            .flat_map(|s| s.2.iter().map(|p| p[0]))
            .collect();
        let mut ys: Vec<i64> = base
            .iter()
            .chain(&shapes)
            .flat_map(|s| s.2.iter().map(|p| p[1]))
            .collect();
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();
        // Routing layers 1..3 and cut layers 10, 11, datatype 0.
        for layer in [1, 2, 3, 10, 11] {
            let before = coverage(&base, layer, 0, &xs, &ys);
            let after = coverage(&shapes, layer, 0, &xs, &ys);
            let covered = |v: &[u32]| v.iter().map(|&n| n > 0).collect::<Vec<_>>();
            assert_eq!(
                covered(&before),
                covered(&after),
                "{style:?} {vias:?} layer {layer}: same geometry"
            );
            assert!(before.iter().any(|&n| n > 0));
        }
        let srefs = top
            .elements
            .iter()
            .filter(|e| e.kind == ElementKind::Sref)
            .count();
        if vias == ViaStyle::Flat {
            assert!(report.via_structures.is_empty());
            assert!(
                library
                    .structures
                    .iter()
                    .all(|s| !s.name.starts_with("VIA_"))
            );
            assert_eq!(srefs, report.elements.instances);
        } else {
            assert_eq!(report.via_structures, legacy.via_structures);
            assert_eq!(
                srefs,
                report.elements.instances
                    + report.elements.routed_vias
                    + report.elements.supply_vias
            );
            let boundaries = top
                .elements
                .iter()
                .filter(|e| e.kind == ElementKind::Boundary)
                .count();
            let legacy_boundaries = top_of(&reference)
                .elements
                .iter()
                .filter(|e| e.kind == ElementKind::Boundary)
                .count();
            assert!(
                boundaries < legacy_boundaries,
                "{style:?} writes fewer shapes"
            );
        }
        assert_eq!(report.elements.routed_vias, legacy.elements.routed_vias);
        assert_eq!(report.elements.supply_vias, legacy.elements.supply_vias);
        assert_eq!(report.elements.routed_wires, legacy.elements.routed_wires);
        assert_eq!(report.elements.merged_capped_pieces, 0);
    }
}

/// Instances (non-via SREFs), labels, pin shapes and the PR boundary of the
/// top cell, formatted and sorted: everything but net metal and vias.
fn kept_elements(s: &gds::Structure) -> Vec<String> {
    let mut v: Vec<String> = s
        .elements
        .iter()
        .filter(|e| match e.kind {
            ElementKind::Sref => !e.sname.as_deref().unwrap().starts_with("VIA_"),
            ElementKind::Boundary => e.datatype != Some(0) || e.layer == Some(100),
            _ => true,
        })
        .map(|e| format!("{e:?}"))
        .collect();
    v.sort();
    v
}

#[test]
fn unrouted_supply_geometry_writes_the_same_geometry_in_every_style() {
    // The design stops before signal routing (`routing_status: absent`): the
    // merged/flat styles then draw only the supply nets (rails, straps and
    // their vias) in their own pass. POLYGON vias cannot reach this path
    // (placement refuses a POLYGON supply via: "macro supply requires
    // rectangular fixed vias", and the router a POLYGON routing via); the flat
    // polygon writer is covered by the `gds` unit tests.
    let f = fixture_until(TECHNOLOGY, &same_name, 1000, false);
    let cells = f.root.join("cells.gds");
    cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let export = |style: MergeStyle, vias: ViaStyle| {
        let out = f
            .root
            .join(format!("u-{}-{}.gds", style.name(), vias.name()));
        let mut options = ExportOptions::new(cells.clone(), map.clone(), out.clone());
        options.merge = style;
        options.vias = vias;
        let report = export_gds(&f.workspace, &options, &limits()).unwrap();
        options.out = f
            .root
            .join(format!("u-{}-{}-again.gds", style.name(), vias.name()));
        export_gds(&f.workspace, &options, &limits()).unwrap();
        let bytes = fs::read(&out).unwrap();
        assert_eq!(
            fs::read(&options.out).unwrap(),
            bytes,
            "{style:?} {vias:?} is deterministic"
        );
        (
            report,
            gds::parse_library(&bytes, &GdsLimits::default(), true).unwrap(),
        )
    };
    let non_rect = |s: &gds::Structure| {
        s.elements
            .iter()
            .filter(|e| e.kind == ElementKind::Boundary && e.xy.len() > 5)
            .count()
    };
    let (legacy, reference) = export(MergeStyle::Off, ViaStyle::Cells);
    assert_eq!(legacy.routing_status, "absent");
    assert_eq!(legacy.via_structures, ["VIA_V12"]);
    let e = &legacy.elements;
    assert!(e.supply_wires > 0 && e.supply_vias > 0);
    assert_eq!(e.routed_wires + e.routed_patches + e.routed_vias, 0);
    assert_eq!(non_rect(reference.structures.last().unwrap()), 0);
    let base = flat_metal(&reference);
    let reference_kept = kept_elements(reference.structures.last().unwrap());
    for (style, vias) in [
        (MergeStyle::Rectangles, ViaStyle::Flat),
        (MergeStyle::Polygons, ViaStyle::Flat),
        (MergeStyle::Off, ViaStyle::Flat),
        (MergeStyle::Rectangles, ViaStyle::Cells),
    ] {
        let (report, library) = export(style, vias);
        assert_eq!(report.routing_status, "absent");
        let top = library.structures.last().unwrap();
        assert_eq!(kept_elements(top), reference_kept, "{style:?} {vias:?}");
        let r = &report.elements;
        assert_eq!(
            (r.supply_wires, r.supply_vias),
            (e.supply_wires, e.supply_vias)
        );
        assert_eq!(r.merged_capped_pieces, 0);
        let shapes = flat_metal(&library);
        let mut xs: Vec<i64> = base
            .iter()
            .chain(&shapes)
            .flat_map(|s| s.2.iter().map(|p| p[0]))
            .collect();
        let mut ys: Vec<i64> = base
            .iter()
            .chain(&shapes)
            .flat_map(|s| s.2.iter().map(|p| p[1]))
            .collect();
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();
        for layer in [1, 2, 3, 10, 11] {
            let before = coverage(&base, layer, 0, &xs, &ys);
            let after = coverage(&shapes, layer, 0, &xs, &ys);
            let covered = |v: &[u32]| v.iter().map(|&n| n > 0).collect::<Vec<_>>();
            assert_eq!(
                covered(&before),
                covered(&after),
                "{style:?} {vias:?} layer {layer}"
            );
            if layer != 3 && layer != 11 {
                assert!(
                    before.iter().any(|&n| n > 0),
                    "layer {layer} has supply metal"
                );
            }
        }
        if vias == ViaStyle::Flat {
            assert!(report.via_structures.is_empty());
            assert!(
                library
                    .structures
                    .iter()
                    .all(|s| !s.name.starts_with("VIA_"))
            );
        } else {
            assert_eq!(report.via_structures, ["VIA_V12"]);
        }
        // Only the polygon style writes non-rectangular boundaries.
        assert_eq!(non_rect(top), r.merged_polygons, "{style:?} {vias:?}");
        if style != MergeStyle::Polygons {
            assert_eq!(r.merged_polygons, 0);
        }
        if style != MergeStyle::Off {
            let boundaries = top
                .elements
                .iter()
                .filter(|x| x.kind == ElementKind::Boundary)
                .count();
            let legacy_boundaries = reference
                .structures
                .last()
                .unwrap()
                .elements
                .iter()
                .filter(|x| x.kind == ElementKind::Boundary)
                .count();
            assert!(
                boundaries < legacy_boundaries + 3 * r.supply_vias,
                "{style:?} {vias:?}"
            );
        }
    }
}

#[test]
fn missing_cells_collisions_and_wrong_maps_fail_explicitly() {
    let f = fixture(TECHNOLOGY, &same_name, 1000);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let out = f.root.join("out.gds");
    let run = |cells: &Path, map: &Path| {
        export_gds(
            &f.workspace,
            &ExportOptions::new(cells.to_path_buf(), map.to_path_buf(), out.clone()),
            &limits(),
        )
    };
    let cells = f.root.join("cells.gds");
    for omit in ["BUF", "LEAF"] {
        cell_gds(&cells, omit, &[]);
        assert_eq!(
            code(run(&cells, &map).unwrap_err()),
            "GDS_CELL_MISSING",
            "{omit}"
        );
    }
    for extra in ["VIA_V12", "chip"] {
        cell_gds(&cells, "", &[extra]);
        assert_eq!(
            code(run(&cells, &map).unwrap_err()),
            "GDS_NAME_COLLISION",
            "{extra}"
        );
        let flat = f.root.join("flat-via-names.gds");
        let mut options = ExportOptions::new(cells.clone(), map.clone(), flat.clone());
        options.vias = ViaStyle::Flat;
        let result = export_gds(&f.workspace, &options, &limits());
        if extra == "VIA_V12" {
            // Flat vias write no via structures, so a same-named PDK cell is no collision.
            result.unwrap();
            fs::remove_file(flat).unwrap();
        } else {
            assert_eq!(code(result.unwrap_err()), "GDS_NAME_COLLISION");
        }
    }
    cell_gds(&cells, "", &[]);
    let wrong = f.root.join("wrong.json");
    layer_map(&wrong, &|v| {
        v["layers"].as_array_mut().unwrap().remove(2);
    });
    assert_eq!(code(run(&cells, &wrong).unwrap_err()), "GDS_LAYER_UNMAPPED");
    layer_map(&wrong, &|v| {
        v["layers"][0]["lef"] = "V1".into();
        v["layers"][1]["lef"] = "M1".into();
    });
    assert_eq!(code(run(&cells, &wrong).unwrap_err()), "GDS_LAYER_KIND");
    layer_map(&wrong, &|v| v["layers"][0]["cite"] = serde_json::json!([]));
    assert_eq!(code(run(&cells, &wrong).unwrap_err()), "GDS_LAYER_MAP");
    // A half-nanometre GDS grid would require rescaling library units: refused.
    let mut w = GdsWriter::new(Vec::new(), 1 << 20, 1 << 16);
    w.begin_library(
        5,
        &FIXED_DATES,
        "cells",
        [
            Real8::from_f64(5e-4).unwrap(),
            Real8::from_f64(5e-10).unwrap(),
        ],
    )
    .unwrap();
    w.end_library().unwrap();
    fs::write(&cells, w.into_inner().unwrap()).unwrap();
    assert_eq!(
        code(run(&cells, &map).unwrap_err()),
        "GDS_UNITS_UNSUPPORTED"
    );
    // Changing the cell LEF after import is detected through its sha256.
    cell_gds(&cells, "", &[]);
    fs::write(&f.cell_lef, library(&same_name) + "\n").unwrap();
    assert_eq!(code(run(&cells, &map).unwrap_err()), "GDS_SOURCE_CHANGED");
    assert!(!out.exists());
}

#[test]
fn foreign_bindings_must_name_the_same_cell_at_the_origin() {
    for (foreign, expected) in [
        (
            &(|n: &str| {
                if n == "BUF" {
                    "FOREIGN BUF 0.01 0 ;".into()
                } else {
                    same_name(n)
                }
            }) as &dyn Fn(&str) -> String,
            "GDS_FOREIGN_MISMATCH",
        ),
        (
            &|n: &str| {
                if n == "FILL" {
                    "FOREIGN OTHER ;".into()
                } else {
                    same_name(n)
                }
            },
            "GDS_FOREIGN_MISMATCH",
        ),
        (&|_: &str| String::new(), "GDS_FOREIGN_MISSING"),
    ] {
        let f = fixture(TECHNOLOGY, foreign, 1000);
        let cells = f.root.join("cells.gds");
        cell_gds(&cells, "", &[]);
        let map = f.root.join("map.json");
        layer_map(&map, &|_| {});
        let error = export_gds(
            &f.workspace,
            &ExportOptions::new(cells, map, f.root.join("out.gds")),
            &limits(),
        )
        .unwrap_err();
        assert_eq!(code(error), expected);
    }
}

#[test]
fn finer_lef_grid_divides_exactly_and_rejects_odd_coordinates() {
    // 2000 DBU/um LEF against a 0.001 um cell GDS: divide by two exactly.
    let fine = TECHNOLOGY
        .replace("MICRONS 1000", "MICRONS 2000")
        .replace("MANUFACTURINGGRID 0.01", "MANUFACTURINGGRID 0.0005");
    let f = fixture(&fine, &same_name, 2000);
    let cells = f.root.join("cells.gds");
    cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let report = export_gds(
        &f.workspace,
        &ExportOptions::new(cells.clone(), map.clone(), f.root.join("even.gds")),
        &limits(),
    )
    .unwrap();
    assert_eq!(report.coordinate_divisor, 2);
    let output = gds::parse_library(
        &fs::read(&report.output.path).unwrap(),
        &GdsLimits::default(),
        true,
    )
    .unwrap();
    let boundary = output
        .structures
        .last()
        .unwrap()
        .elements
        .iter()
        .find(|x| x.layer == Some(100))
        .unwrap();
    assert_eq!(
        boundary.xy[2],
        [20000, 20000],
        "40000 LEF DBU -> 20000 GDS DBU"
    );
    // A 0.0005 um cut edge (odd LEF DBU) has no exact 0.001 um representation.
    let odd = fine.replace(
        "LAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;",
        "LAYER V2 ; RECT -0.0305 -0.03 0.03 0.03 ;",
    );
    let f = fixture(&odd, &same_name, 2000);
    let cells = f.root.join("cells.gds");
    cell_gds(&cells, "", &[]);
    let map = f.root.join("map.json");
    layer_map(&map, &|_| {});
    let out = f.root.join("odd.gds");
    let error = export_gds(
        &f.workspace,
        &ExportOptions::new(cells, map, out.clone()),
        &limits(),
    )
    .unwrap_err();
    assert_eq!(code(error), "GDS_ODD_COORDINATE");
    assert!(!out.exists());
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
#[ignore = "requires explicit routed real-PDK workspaces and pinned cell GDS; absence is unverified"]
fn real_pdk_routed_workspaces_stream_verbatim_cells() {
    // Each workspace is copied first: the source flow run is never touched.
    for (tag, map, divisor) in [
        ("SKY130", "sky130-gds-map.json", 1),
        ("GF180", "gf180-gds-map.json", 2),
    ] {
        let source = PathBuf::from(
            std::env::var(format!("RUSTROAD_{tag}_GDS_WORKSPACE"))
                .expect("explicit routed workspace required"),
        );
        let cells = PathBuf::from(
            std::env::var(format!("RUSTROAD_{tag}_CELL_GDS")).expect("explicit cell GDS required"),
        );
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/gds-tests")
            .join(format!("real-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let workspace = root.join("workspace");
        copy_tree(&source, &workspace);
        let before = tree(&workspace);
        let map = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/pdk")
            .join(map);
        let limits = Limits {
            max_cells: 2000,
            max_rows: 128,
            max_expansions: 350_000,
        };
        let out = root.join("native.gds");
        let report = export_gds(
            &workspace,
            &ExportOptions::new(cells.clone(), map.clone(), out.clone()),
            &limits,
        )
        .unwrap();
        let again = root.join("again.gds");
        export_gds(
            &workspace,
            &ExportOptions::new(cells.clone(), map, again.clone()),
            &limits,
        )
        .unwrap();
        assert_eq!(tree(&workspace), before);
        assert_eq!(report.coordinate_divisor, divisor);
        // Lattice records are merged into far fewer DEF/GDS runs.
        let e = &report.elements;
        assert!(e.stored_wire_records > 1000 && e.routed_wires > 50, "{e:?}");
        assert!(
            e.routed_wires < e.stored_wire_records && e.labels == 12,
            "{e:?}"
        );
        let bytes = fs::read(&out).unwrap();
        assert_eq!(bytes, fs::read(&again).unwrap());
        let source_bytes = fs::read(&cells).unwrap();
        let library = gds::parse_library(&source_bytes, &GdsLimits::default(), false).unwrap();
        let output = gds::parse_library(&bytes, &GdsLimits::default(), false).unwrap();
        let index = library.index();
        for name in &report.pdk_structures {
            let s = output.structures.iter().find(|s| &s.name == name).unwrap();
            assert_eq!(
                &bytes[s.source.clone()],
                &source_bytes[library.structures[index[name.as_str()]].source.clone()],
                "{name} copied verbatim"
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn routed_lef_abstract_round_trips_and_routes_in_a_parent() {
    use rustroad_core::connectivity::PinOwner;
    use rustroad_formats::lef::{self, LefGeometry, PinAntennaKind};
    use rustroad_workspace::geometry::{Region, ResourceLimits, area, intersection};
    use rustroad_workspace::lef_export::{MacroAntennaRequest, check_macro_antenna, export_lef};

    let f = fixture(TECHNOLOGY, &same_name, 1000);
    let resources = ResourceLimits::default();
    let abstract_lef = f.root.join("chip.lef");
    let report = export_lef(&f.workspace, &abstract_lef, &limits(), &resources).unwrap();
    assert_eq!(report.pins, 6);
    assert!(report.obstruction_rectangles > 0);
    assert!(report.missing_sidewall_thickness_layers.is_empty());
    assert_eq!(
        fs::read_to_string(f.workspace.join("HEAD")).unwrap(),
        f.head
    );

    let text = fs::read_to_string(&abstract_lef).unwrap();
    let doc = lef::parse_lef(&text, 1000, &Default::default()).unwrap();
    assert!(doc.antenna.unsupported.is_empty());
    assert_eq!(doc.source_dbu_per_micron, Some(1000));
    let m = &doc.macros[0];
    assert_eq!(m.class.as_deref(), Some("BLOCK"));
    assert_eq!(m.name, "chip");
    assert_eq!(m.foreign[0].name, "chip");
    assert_eq!(m.size, [20_000, 20_000]);
    assert_eq!(m.origin, [0, 0]);
    assert_eq!(m.symmetry, ["X", "Y", "R90"]);
    assert_eq!(
        m.pins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["VDD", "VSS", "a", "h", "l", "y"]
    );
    let snapshot = rustroad_workspace::read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    let state = bundle.state.as_ref().unwrap();
    for pin in &m.pins {
        let signal = state.io_pins.iter().find(|p| p.name == pin.name);
        let port = if let Some(p) = signal {
            (p.layer.as_str(), p.rect)
        } else {
            let supply = state
                .supply
                .ports
                .iter()
                .find(|s| {
                    (s.polarity == rustroad_core::power::RailPolarity::Power) == (pin.name == "VDD")
                })
                .unwrap();
            (supply.layer.as_str(), supply.rect)
        };
        let mut boxes = Vec::new();
        for g in &pin.ports[0].geometries {
            let LefGeometry::Rect { layer, rect } = g else {
                panic!("non-rectangle port")
            };
            assert_eq!(layer, port.0);
            boxes.push(*rect);
            for g in &m.obstructions {
                let LefGeometry::Rect {
                    layer: obs,
                    rect: bounds,
                } = g
                else {
                    panic!("non-rectangle OBS")
                };
                assert!(obs != layer || intersection(*bounds, *rect).is_none());
            }
        }
        let landing = [port.1.lx, port.1.ly, port.1.ux, port.1.uy];
        let region = Region::from_rects(&boxes, &resources).unwrap();
        assert_eq!(
            region.area_in(landing, &resources, &mut 0).unwrap(),
            area(landing)
        );
        // Signal access may descend through a via entirely inside the
        // landing. The supply abstraction must expose the full strap.
        if region.area() == area(landing) {
            assert!(signal.is_some(), "unexposed supply strap {}", pin.name);
            let route = bundle.routing.as_ref().unwrap();
            assert!(
                route.routes.vias.iter().any(|v| {
                    let [x, y] = v.at;
                    landing[0] <= x
                        && x <= landing[2]
                        && landing[1] <= y
                        && y <= landing[3]
                        && bundle.connectivity.nets[v.net as usize]
                            .aliases
                            .contains(&pin.name)
                }),
                "no access via inside pin {}",
                pin.name
            );
        }
    }
    let mut exported = BTreeMap::<&str, Vec<_>>::new();
    for g in m.obstructions.iter().chain(
        m.pins
            .iter()
            .flat_map(|p| &p.ports)
            .flat_map(|p| &p.geometries),
    ) {
        let LefGeometry::Rect { layer, rect } = g else {
            panic!("non-rectangle abstract")
        };
        exported.entry(layer).or_default().push(*rect);
    }
    let exported: BTreeMap<_, _> = exported
        .into_iter()
        .map(|(layer, rects)| (layer, Region::from_rects(&rects, &resources).unwrap()))
        .collect();
    let assert_covered = |layer: &str, rect: [i64; 4]| {
        assert_eq!(
            exported[layer].area_in(rect, &resources, &mut 0).unwrap(),
            area(rect),
            "{layer} {rect:?}"
        );
    };
    let route = bundle.routing.as_ref().unwrap();
    for w in &route.routes.wires {
        let name = &route.layers[w.layer as usize];
        let width = bundle
            .technology
            .layers
            .iter()
            .find(|l| l.name == *name)
            .unwrap()
            .width
            .unwrap();
        let r = rustroad_core::routing::wire_rect(w, width).unwrap();
        assert_covered(name, [r.lx, r.ly, r.ux, r.uy]);
    }
    for w in &state.supply.wires {
        let line = rustroad_core::routing::Wire {
            net: 0,
            layer: 0,
            start: w.start,
            end: w.end,
        };
        let r = rustroad_core::routing::wire_rect(&line, w.width).unwrap();
        assert_covered(&w.layer, [r.lx, r.ly, r.ux, r.uy]);
    }
    let used_vias = route
        .routes
        .vias
        .iter()
        .map(|v| (&route.via_names[v.kind as usize], v.at))
        .chain(state.supply.vias.iter().map(|v| (&v.name, v.at)));
    for (name, [x, y]) in used_vias {
        let via = bundle
            .technology
            .vias
            .iter()
            .find(|v| v.name == *name)
            .unwrap();
        for g in &via.geometries {
            let LefGeometry::Rect {
                layer,
                rect: [lx, ly, ux, uy],
            } = g
            else {
                panic!("non-rectangle test VIA")
            };
            assert_covered(layer, [lx + x, ly + y, ux + x, uy + y]);
        }
    }
    let inputs = doc.antenna.pins.iter().find(|p| p.pin == "a").unwrap();
    let net = bundle
        .connectivity
        .nets
        .iter()
        .position(|n| n.aliases.iter().any(|a| a == "a"))
        .unwrap() as u32;
    let connected = bundle
        .connectivity
        .pins
        .iter()
        .filter(|p| {
            if let PinOwner::Instance { instance, terminal } = p.owner {
                let m = &bundle.connectivity.masters
                    [bundle.connectivity.instance_masters[instance as usize] as usize];
                p.net == Some(net) && m.pins[terminal as usize].name == "A"
            } else {
                false
            }
        })
        .count();
    assert_eq!(inputs.gate_area, 15_000 * connected as i64);
    for kind in [
        PinAntennaKind::PartialMetalArea,
        PinAntennaKind::PartialMetalSideArea,
        PinAntennaKind::PartialCutArea,
    ] {
        assert!(
            inputs
                .values
                .iter()
                .any(|v| v.kind == kind && v.layer.is_some() && v.value > 0)
        );
    }
    let y = doc.antenna.pins.iter().find(|p| p.pin == "y").unwrap();
    assert_eq!(y.diff_area, 20_000);
    drop(snapshot);

    let request = MacroAntennaRequest {
        lefs: Vec::new(),
        design_lef: Some(abstract_lef.clone()),
    };
    let checked = check_macro_antenna(None, &request, &limits(), &resources).unwrap();
    assert_eq!(checked.status, "passed");
    let mutant = f.root.join("missing-gate.lef");
    fs::write(
        &mutant,
        text.lines()
            .filter(|line| !line.contains("ANTENNAGATEAREA"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let bad = check_macro_antenna(
        None,
        &MacroAntennaRequest {
            lefs: vec![mutant],
            design_lef: None,
        },
        &limits(),
        &resources,
    )
    .unwrap();
    assert_eq!(bad.status, "failed");
    assert_eq!(bad.missing_properties.len(), 1);
    assert_eq!(bad.missing_properties[0].pin, "a");

    let sources = ImportSources {
        technology_lef: f.root.join("technology.lef"),
        cell_lef: f.root.join("parent-cells.lef"),
        netlist: f.root.join("parent.v"),
        floorplan: f.root.join("parent-floorplan.json"),
    };
    fs::write(
        &sources.cell_lef,
        library(&same_name).replace(
            "END LIBRARY",
            text.split_once("MACRO chip")
                .map(|(_, rest)| format!("MACRO chip{rest}"))
                .unwrap()
                .as_str(),
        ),
    )
    .unwrap();
    fs::write(&sources.netlist, "module parent(input a, output y, output h, output l); chip u0(.a(a),.y(y),.h(h),.l(l)); endmodule").unwrap();
    let floorplan = serde_json::json!({
        "name":"parent", "units_per_micron":1000,
        "die_area":{"lx":0,"ly":0,"ux":48000,"uy":46000},
        "core_area":{"lx":4000,"ly":4000,"ux":44000,"uy":42000},
        "site":{"name":"s","width":1000,"height":2000},
        "rows":[{"x_start":4000,"x_end":44000,"y":4000,"orientation":"N"},
                 {"x_start":4000,"x_end":44000,"y":6000,"orientation":"FS"}],
        "macro_placements":{"u0":{"x":12000,"y":14000,"orientation":"N","halo":0}}
    });
    fs::write(&sources.floorplan, serde_json::to_vec(&floorplan).unwrap()).unwrap();
    let parent = f.root.join("parent-workspace");
    let parent_config = f.root.join("parent-physical.json");
    let mut physical = config();
    physical.max_added_cells = 128;
    physical.clock = None;
    physical.macro_supply = Some(rustroad_workspace::macro_supply::Config {
        collection_layer: "M3".into(),
        pin_layer: "M2".into(),
        pin_via: "V23".into(),
        via_stack: vec!["V23".into()],
        wire_width: 200,
        wire_spacing: None,
        nearest_spine: false,
        connect_all_ports: false,
    });
    fs::write(&parent_config, serde_json::to_vec(&physical).unwrap()).unwrap();
    let imported = import_pdk_with_config(
        &parent,
        "rev0",
        &sources,
        &limits(),
        &ConnectivityLimits::default(),
        Some(&parent_config),
    )
    .unwrap();
    let placed = place(&parent, &imported.revision, &limits()).unwrap();
    let routed = rustroad_workspace::routing::route(
        &parent,
        &placed.revision,
        &f.root.join("routing.json"),
        rustroad_workspace::routing::RouteScope::All,
        &limits(),
    )
    .unwrap();
    assert_eq!(routed.routed_nets, Some(4));
    let parent_snapshot = rustroad_workspace::read(&parent, &limits()).unwrap();
    let result = parent_snapshot.metadata().physical.as_ref().unwrap();
    let routes = &result.routing.as_ref().unwrap().routes;
    let model = &result.connectivity;
    let macro_connections = routes
        .access
        .iter()
        .filter_map(|a| {
            let pin = model.pins[a.pin as usize];
            let PinOwner::Instance { instance, terminal } = pin.owner else {
                return None;
            };
            let m = &model.masters[model.instance_masters[instance as usize] as usize];
            (m.name == "chip").then(|| m.pins[terminal as usize].name.as_str())
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        macro_connections,
        ["a", "h", "l", "y"].into_iter().collect()
    );
    let parent_lef = f.root.join("parent.lef");
    export_lef(&parent, &parent_lef, &limits(), &resources).unwrap();
    let parent_lef = lef::parse_lef(
        &fs::read_to_string(parent_lef).unwrap(),
        1000,
        &Default::default(),
    )
    .unwrap();
    let mut parent_obs = BTreeMap::<&str, Vec<_>>::new();
    for g in &parent_lef.macros[0].obstructions {
        let LefGeometry::Rect { layer, rect } = g else {
            panic!("non-rectangle parent OBS")
        };
        parent_obs.entry(layer).or_default().push(*rect);
    }
    let parent_obs: BTreeMap<_, _> = parent_obs
        .into_iter()
        .map(|(layer, rects)| (layer, Region::from_rects(&rects, &resources).unwrap()))
        .collect();
    for g in &m.obstructions {
        let LefGeometry::Rect {
            layer,
            rect: [lx, ly, ux, uy],
        } = g
        else {
            panic!("non-rectangle child OBS")
        };
        let translated = [lx + 12000, ly + 14000, ux + 12000, uy + 14000];
        assert_eq!(
            parent_obs[layer.as_str()]
                .area_in(translated, &resources, &mut 0)
                .unwrap(),
            area(translated)
        );
    }
}
