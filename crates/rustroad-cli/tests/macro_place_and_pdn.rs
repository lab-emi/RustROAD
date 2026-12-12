// SPDX-License-Identifier: Apache-2.0
//! End-to-end CLI tests for `rustroad macro-place` and `rustroad pdn`,
//! including thread-count determinism (`1 / 2 / 4`) and downstream
//! `import-pdk -> place -> route -> export-def` closure.
#![deny(unsafe_code)]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustroad")
}

struct CliFixture {
    root: PathBuf,
}

const TECH_LEF: &str = "VERSION 5.8 ;\n\
UNITS DATABASE MICRONS 1000 ; END UNITS\n\
MANUFACTURINGGRID 0.01 ;\n\
LAYER M1 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; OFFSET 0.2 ; WIDTH 0.2 ; SPACING 0.2 ; RESISTANCE RPERSQ 0.11 ; END M1\n\
LAYER V1 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; RESISTANCE 5.0 ; END V1\n\
LAYER M2 TYPE ROUTING ; DIRECTION VERTICAL ; PITCH 0.4 ; OFFSET 0.2 ; WIDTH 0.2 ; SPACING 0.2 ; RESISTANCE RPERSQ 0.088 ; END M2\n\
LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; RESISTANCE 5.0 ; END V2\n\
LAYER M3 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; OFFSET 0.2 ; WIDTH 0.2 ; SPACING 0.2 ; RESISTANCE RPERSQ 0.06 ; END M3\n\
LAYER V3 TYPE CUT ; WIDTH 0.1 ; SPACING 0.1 ; RESISTANCE 3.0 ; END V3\n\
LAYER M4 TYPE ROUTING ; DIRECTION VERTICAL ; PITCH 0.8 ; OFFSET 0.4 ; WIDTH 0.4 ; SPACING 0.4 ; RESISTANCE RPERSQ 0.03 ; END M4\n\
LAYER V4 TYPE CUT ; WIDTH 0.2 ; SPACING 0.2 ; RESISTANCE 1.5 ; END V4\n\
LAYER M5 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 1.6 ; OFFSET 0.8 ; WIDTH 0.8 ; SPACING 0.8 ; RESISTANCE RPERSQ 0.018 ; END M5\n\
SITE s CLASS CORE ; SYMMETRY X Y ; SIZE 1 BY 2 ; END s\n\
VIA V12 DEFAULT LAYER M1 ; RECT -0.1 -0.1 0.1 0.1 ; LAYER V1 ; RECT -0.03 -0.03 0.03 0.03 ; LAYER M2 ; RECT -0.1 -0.1 0.1 0.1 ; END V12\n\
VIA V23 DEFAULT LAYER M2 ; RECT -0.1 -0.1 0.1 0.1 ; LAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ; LAYER M3 ; RECT -0.1 -0.1 0.1 0.1 ; END V23\n\
VIA V34 DEFAULT LAYER M3 ; RECT -0.2 -0.2 0.2 0.2 ; LAYER V3 ; RECT -0.05 -0.05 0.05 0.05 ; LAYER M4 ; RECT -0.2 -0.2 0.2 0.2 ; END V34\n\
VIA V45 DEFAULT LAYER M4 ; RECT -0.4 -0.4 0.4 0.4 ; LAYER V4 ; RECT -0.1 -0.1 0.1 0.1 ; LAYER M5 ; RECT -0.4 -0.4 0.4 0.4 ; END V45\n\
END LIBRARY\n";

fn cell_lef() -> String {
    let mut s = String::from("VERSION 5.8 ;\n");
    for name in ["BUF", "HI", "LO", "FILL"] {
        s.push_str(&format!(
            "MACRO {name}\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n"
        ));
        if name == "BUF" {
            s.push_str("  PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n");
        }
        if name != "FILL" {
            s.push_str("  PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n");
        }
        s.push_str("  PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n");
        s.push_str("  PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n");
        s.push_str(&format!("END {name}\n"));
    }
    s.push_str("END LIBRARY\n");
    s
}

const MACRO_LEF: &str = "VERSION 5.8 ;\n\
MACRO TINY_SRAM\nCLASS BLOCK ; ORIGIN 0 0 ; FOREIGN TINY_SRAM 0 0 ; SIZE 12 BY 8 ; SYMMETRY X Y ;\n\
  PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 2.0 0.0 2.4 0.4 ; END END D\n\
  PIN Q DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 6.0 0.0 6.4 0.4 ; END END Q\n\
  PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M4 ; RECT 1.0 1.0 2.2 7.0 ; END END VDD\n\
  PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M4 ; RECT 9.8 1.0 11.0 7.0 ; END END VSS\n\
  OBS\n    LAYER M1 ; RECT 0 0 12 8 ;\n    LAYER M2 ; RECT 0 1.2 12 8 ;\n    LAYER M3 ; RECT 0 0 12 8 ;\n  END\n\
END TINY_SRAM\n\
END LIBRARY\n";

fn netlist_two_macros() -> String {
    let mut v = String::from("module chip(input a, input b, output y0, output y1);\n");
    v.push_str("wire m0_q, m1_q;\n");
    for i in 0..16 {
        v.push_str(&format!("wire n{i};\n"));
    }
    v.push_str("TINY_SRAM u_sram0 (.D(a), .Q(m0_q));\n");
    v.push_str("TINY_SRAM u_sram1 (.D(b), .Q(m1_q));\n");
    for i in 0..8 {
        let inp = if i == 0 {
            "m0_q".to_string()
        } else {
            format!("n{}", i - 1)
        };
        v.push_str(&format!("BUF c0_{i} (.A({inp}), .Y(n{i}));\n"));
    }
    for i in 8..16 {
        let inp = if i == 8 {
            "m1_q".to_string()
        } else {
            format!("n{}", i - 1)
        };
        v.push_str(&format!("BUF c1_{i} (.A({inp}), .Y(n{i}));\n"));
    }
    v.push_str("assign y0 = n7;\nassign y1 = n15;\nendmodule\n");
    v
}

impl CliFixture {
    fn new(tag: &str) -> Self {
        let parent =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.work/cli-phase10-tests");
        fs::create_dir_all(&parent).unwrap();
        let root = parent.join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("tech.lef"), TECH_LEF).unwrap();
        fs::write(root.join("cells.lef"), cell_lef()).unwrap();
        fs::write(root.join("macro.lef"), MACRO_LEF).unwrap();
        // Combined LEF for downstream `import-pdk`.
        let combined = format!(
            "{}\n{}",
            cell_lef().replace("END LIBRARY", ""),
            MACRO_LEF.replace("VERSION 5.8 ;", "")
        );
        fs::write(root.join("combined.lef"), combined).unwrap();
        fs::write(root.join("mapped.v"), netlist_two_macros()).unwrap();

        let mut rows = Vec::new();
        for r in 0..24 {
            rows.push(json!({
                "x_start": 6_000,
                "x_end": 54_000,
                "y": 6_000 + r * 2_000,
                "orientation": if r % 2 == 0 { "N" } else { "FS" }
            }));
        }
        fs::write(
            root.join("floorplan.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "chip",
                "units_per_micron": 1000,
                "die_area": { "lx": 0, "ly": 0, "ux": 60_000, "uy": 60_000 },
                "core_area": { "lx": 6_000, "ly": 6_000, "ux": 54_000, "uy": 54_000 },
                "site": { "name": "s", "width": 1_000, "height": 2_000 },
                "rows": rows,
                "macro_placements": {},
                "pin_buses": {}
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            root.join("physical.json"),
            serde_json::to_vec_pretty(&json!({
                "power_net": "VDD",
                "ground_net": "VSS",
                "power_pin": "VDD",
                "ground_pin": "VSS",
                "body_power_pins": [],
                "body_ground_pins": [],
                "rail_layer": "M1",
                "strap_layer": "M2",
                "strap_width": 400,
                "strap_spacing": 400,
                "supply_left_inset": 1000,
                "via": "V12",
                "io_layer": "M3",
                "tie_high": { "cell": "HI", "pin": "Y" },
                "tie_low": { "cell": "LO", "pin": "Y" },
                "filler_cells": ["FILL"],
                "alternating_rows": true,
                "max_added_cells": 4096,
                "max_tie_fanout": 8,
                "placer": {},
                "macro_supply": {
                    "collection_layer": "M5",
                    "pin_layer": "M4",
                    "pin_via": "V45",
                    "via_stack": ["V23", "V34", "V45"],
                    "wire_width": 800,
                    "nearest_spine": true
                }
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            root.join("routing.json"),
            serde_json::to_vec_pretty(&json!({
                "grid_step": 400,
                "access_layer": "M2",
                "layers": [
                    { "name": "M1", "spacing": 200 },
                    { "name": "M2", "spacing": 200 },
                    { "name": "M3", "spacing": 200 },
                    { "name": "M4", "spacing": 400 },
                    { "name": "M5", "spacing": 800 }
                ],
                "vias": [
                    { "name": "V12", "cut_spacing": 60 },
                    { "name": "V23", "cut_spacing": 60 },
                    { "name": "V34", "cut_spacing": 100 },
                    { "name": "V45", "cut_spacing": 200 }
                ],
                "lef_rules": true,
                "max_skew_ns": 1.0,
                "track_router": {
                    "gcell": 2000,
                    "via_cost": 800,
                    "min_routing_layer": "M2",
                    "max_routing_layer": "M5"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        Self { root }
    }

    fn p(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn run_ok(&self, args: &[&str]) -> Value {
        let out = Command::new(bin()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "rustroad {:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for CliFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn macro_place_cli_is_bit_exact_across_threads_and_closes_downstream_pnr() {
    let f = CliFixture::new("mp-cli");
    let mut hashes = Vec::new();
    for threads in ["1", "2", "4"] {
        let out_fp = f.p(&format!("fp-t{threads}.json"));
        let out_pc = f.p(&format!("pc-t{threads}.json"));
        let out_rep = f.p(&format!("rep-t{threads}.json"));
        let report = f.run_ok(&[
            "--threads",
            threads,
            "macro-place",
            "--tech-lef",
            f.p("tech.lef").to_str().unwrap(),
            "--cell-lef",
            f.p("cells.lef").to_str().unwrap(),
            "--macro-lef",
            f.p("macro.lef").to_str().unwrap(),
            "--netlist",
            f.p("mapped.v").to_str().unwrap(),
            "--floorplan",
            f.p("floorplan.json").to_str().unwrap(),
            "--physical-config",
            f.p("physical.json").to_str().unwrap(),
            "--halo-um",
            "3.0",
            "--channel-um",
            "4.0",
            "--peripheral-weight",
            "0.4",
            "--seed",
            "7",
            "--max-clusters",
            "64",
            "--out-floorplan",
            out_fp.to_str().unwrap(),
            "--out-physical-config",
            out_pc.to_str().unwrap(),
            "--out-report",
            out_rep.to_str().unwrap(),
        ]);
        assert_eq!(report["schema"], "rustroad.macro-place.v1");
        assert_eq!(report["ok"], true);
        assert_eq!(report["macro_count"], 2);
        assert_eq!(report["overlap_count"], 0);
        assert_eq!(report["out_of_bounds_count"], 0);
        assert!(report["cut_row_count"].as_u64().unwrap() > 0);
        let fp_json: Value = serde_json::from_slice(&fs::read(&out_fp).unwrap()).unwrap();
        let cut_rows = fp_json["cut_rows"].as_array().unwrap();
        assert_eq!(
            cut_rows.len() as u64,
            report["cut_row_count"].as_u64().unwrap()
        );
        let trimmed = cut_rows.iter().any(|r| {
            r["x_start"].as_i64().unwrap() > 6_000 || r["x_end"].as_i64().unwrap() < 54_000
        });
        assert!(
            trimmed || cut_rows.len() < 24,
            "expected cut_rows to be trimmed around macros"
        );
        assert!(out_rep.is_file());
        hashes.push(report["deterministic_hash"].as_str().unwrap().to_string());
    }
    assert_eq!(hashes[0], hashes[1]);
    assert_eq!(hashes[1], hashes[2]);
    assert_eq!(
        fs::read(f.p("fp-t1.json")).unwrap(),
        fs::read(f.p("fp-t4.json")).unwrap()
    );

    // Feed auto-placed floorplan straight into downstream import-pdk -> place -> route -> export-def!
    let ws = f.p("ws");
    let imp = f.run_ok(&[
        "--workspace",
        ws.to_str().unwrap(),
        "import-pdk",
        "--base-rev",
        "rev0",
        "--tech-lef",
        f.p("tech.lef").to_str().unwrap(),
        "--cell-lef",
        f.p("combined.lef").to_str().unwrap(),
        "--netlist",
        f.p("mapped.v").to_str().unwrap(),
        "--floorplan",
        f.p("fp-t1.json").to_str().unwrap(),
        "--physical-config",
        f.p("pc-t1.json").to_str().unwrap(),
    ]);
    let rev1 = imp["revision"].as_str().unwrap();
    let placed = f.run_ok(&[
        "--workspace",
        ws.to_str().unwrap(),
        "place",
        "--base-rev",
        rev1,
    ]);
    let rev2 = placed["revision"].as_str().unwrap();
    let routed = f.run_ok(&[
        "--workspace",
        ws.to_str().unwrap(),
        "route",
        "--base-rev",
        rev2,
        "--config",
        f.p("routing.json").to_str().unwrap(),
        "--scope",
        "all",
    ]);
    assert!(routed["routed_nets"].as_u64().unwrap() >= 18);

    // Also run `rustroad pdn` CLI on the exported DEF + auto-placed floorplan!
    let def_out = Command::new(bin())
        .args(["--workspace", ws.to_str().unwrap(), "export-def"])
        .output()
        .unwrap();
    assert!(def_out.status.success());
    let def_path = f.p("placed.def");
    fs::write(&def_path, &def_out.stdout).unwrap();

    let pdn_spec = f.p("pdn.json");
    fs::write(
        &pdn_spec,
        serde_json::to_vec_pretty(&json!({
            "schema": "rustroad.pdn.v1",
            "ir_drop_limit_pct": 5.0,
            "domains": [{
                "name": "CORE",
                "vdd_net": "VDD",
                "vss_net": "VSS",
                "nominal_voltage_v": 1.2,
                "uniform_power_w": 0.005
            }],
            "row_rails": { "layer": "M1", "width_dbu": 200, "alternating": true, "connect_to": ["M4"] },
            "rings": [{
                "domain": "CORE",
                "horizontal_layer": "M5",
                "vertical_layer": "M4",
                "width_dbu": 1_200,
                "spacing_dbu": 800,
                "offset_dbu": 1_000,
                "connect_vias": true
            }],
            "straps": [{
                "domain": "CORE",
                "layer": "M4",
                "direction": "vertical",
                "width_dbu": 600,
                "pitch_dbu": 4_000,
                "offset_dbu": 1_200,
                "spacing_dbu": 800,
                "connect_to": ["M1", "M5"],
                "extend_to_ring": true,
                "drop_vias": true
            }],
            "macro_rings": [{
                "domain": "CORE",
                "macro_pattern": "*",
                "horizontal_layer": "M5",
                "vertical_layer": "M4",
                "width_dbu": 800,
                "spacing_dbu": 800,
                "halo_offset_dbu": 400,
                "connect_pins": true,
                "connect_to": ["M4", "M5"],
                "connect_vias": true
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let pdn_rep = f.run_ok(&[
        "pdn",
        "--spec",
        pdn_spec.to_str().unwrap(),
        "--tech-lef",
        f.p("tech.lef").to_str().unwrap(),
        "--cell-lef",
        f.p("cells.lef").to_str().unwrap(),
        "--macro-lef",
        f.p("macro.lef").to_str().unwrap(),
        "--floorplan",
        f.p("fp-t1.json").to_str().unwrap(),
        "--def",
        def_path.to_str().unwrap(),
        "--out-pdn",
        f.p("out-pdn.json").to_str().unwrap(),
        "--out-def",
        f.p("out-pdn.def").to_str().unwrap(),
        "--out-report",
        f.p("out-pdn-report.json").to_str().unwrap(),
    ]);
    assert_eq!(pdn_rep["ok"], true);
    assert_eq!(pdn_rep["total_violations"], 0);
    assert!(Path::new(&f.p("out-pdn.json")).is_file());
    assert!(Path::new(&f.p("out-pdn.def")).is_file());
    assert!(Path::new(&f.p("out-pdn-report.json")).is_file());
    let def_text = fs::read_to_string(f.p("out-pdn.def")).unwrap();
    assert!(def_text.contains("SPECIALNETS"));

    // Planted cross-domain short via CLI must exit non-zero and emit coded violation in report.
    let mutant_spec = f.p("pdn-mutant.json");
    fs::write(
        &mutant_spec,
        serde_json::to_vec_pretty(&json!({
            "schema": "rustroad.pdn.v1",
            "ir_drop_limit_pct": 5.0,
            "domains": [
                {
                    "name": "CORE",
                    "vdd_net": "VDD_CORE",
                    "vss_net": "VSS_CORE",
                    "nominal_voltage_v": 1.2,
                    "region": { "lx": 6_000, "ly": 6_000, "ux": 36_000, "uy": 54_000 },
                    "uniform_power_w": 0.002
                },
                {
                    "name": "AON",
                    "vdd_net": "VDD_AON",
                    "vss_net": "VSS_AON",
                    "nominal_voltage_v": 1.8,
                    "region": { "lx": 30_000, "ly": 6_000, "ux": 54_000, "uy": 54_000 },
                    "uniform_power_w": 0.002
                }
            ],
            "rings": [
                {
                    "domain": "CORE",
                    "horizontal_layer": "M5",
                    "vertical_layer": "M4",
                    "width_dbu": 1_200,
                    "spacing_dbu": 800,
                    "offset_dbu": 800,
                    "connect_vias": true
                },
                {
                    "domain": "AON",
                    "horizontal_layer": "M5",
                    "vertical_layer": "M4",
                    "width_dbu": 1_200,
                    "spacing_dbu": 800,
                    "offset_dbu": 800,
                    "connect_vias": true
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut_rep_path = f.p("out-mutant-report.json");
    let mut_out = Command::new(bin())
        .args([
            "pdn",
            "--spec",
            mutant_spec.to_str().unwrap(),
            "--tech-lef",
            f.p("tech.lef").to_str().unwrap(),
            "--cell-lef",
            f.p("cells.lef").to_str().unwrap(),
            "--floorplan",
            f.p("fp-t1.json").to_str().unwrap(),
            "--out-report",
            mut_rep_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !mut_out.status.success(),
        "expected non-zero exit on planted cross-domain short"
    );
    let mut_rep: Value = serde_json::from_slice(&fs::read(&mut_rep_path).unwrap()).unwrap();
    assert_eq!(mut_rep["ok"], false);
    assert!(
        mut_rep["short_violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["code"] == "CROSS_DOMAIN_POWER_SHORT")
    );
}

#[test]
fn pin_plan_locks_on_global_tracks_and_reduces_wirelength() {
    let f = CliFixture::new("pins");
    let doc = json!({"schema":"rusteda.macro-abstract.v1","master":"ADC","dbu_per_um":1000,
        "pdk":"fixture","timing":{},"interface":{"size_dbu":[8000,8000],"pins":[
         {"name":"A","layer":"M3","use":"ANALOG","edge":"W","locked":false,"rects_dbu":[[0,500,200,700]]},
         {"name":"B","layer":"M3","use":"SIGNAL","edge":"W","locked":false,"rects_dbu":[[0,900,200,1100]]},
         {"name":"VDD","layer":"M4","use":"POWER","edge":"N","locked":true,"rects_dbu":[[400,7200,1200,8000]]}
        ]},"evidence":{},"revs":{}});
    fs::write(f.p("abstract.json"), doc.to_string()).unwrap();
    fs::write(
        f.p("placed.def"),
        "UNITS DISTANCE MICRONS 1000 ;
COMPONENTS 2 ; - m ADC + FIXED ( 5100 5100 ) FS ;
- c BUF + PLACED ( 19000 5300 ) N ; END COMPONENTS
PINS 1 ; - vin + NET vin + FIXED ( 22000 6200 ) N ; END PINS
NETS 2 ; - vin ( PIN vin ) ( m A ) ; - sense ( m B ) ( c A ) ; END NETS
END DESIGN",
    )
    .unwrap();
    let run = || {
        f.run_ok(&[
            "pin-plan",
            "--macro",
            "ADC",
            "--def",
            f.p("placed.def").to_str().unwrap(),
            "--lef",
            f.p("tech.lef").to_str().unwrap(),
            "--lef",
            f.p("cells.lef").to_str().unwrap(),
            "--abstract",
            f.p("abstract.json").to_str().unwrap(),
            "--out-abstract",
            f.p("out.json").to_str().unwrap(),
            "--out-report",
            f.p("report.json").to_str().unwrap(),
            "--format",
            "json",
        ])
    };
    let report = run();
    let first = fs::read(f.p("out.json")).unwrap();
    assert_eq!(report, run());
    assert_eq!(first, fs::read(f.p("out.json")).unwrap());
    assert_eq!(report["schema"], "rustroad.pin-plan.v1");
    assert!(
        report["hpwl_after_dbu"].as_i64().unwrap() < report["hpwl_before_dbu"].as_i64().unwrap()
    );
    let out: Value = serde_json::from_slice(&first).unwrap();
    let pins = &out["interface"]["pins"];
    assert_eq!(pins[2], doc["interface"]["pins"][2]);
    assert_eq!(
        out["evidence"]["contract"]["interface_rev"],
        out["revs"]["interface_rev"]
    );
    let mut tracks = Vec::new();
    for i in [0, 1] {
        assert_eq!(pins[i]["edge"], "E");
        assert_eq!(pins[i]["locked"], true);
        let r = &pins[i]["rects_dbu"][0];
        let global = 5100 + 8000 - (r[1].as_i64().unwrap() + r[3].as_i64().unwrap()) / 2;
        assert_eq!(global % 400, 200);
        tracks.push(global);
    }
    assert!(tracks[0].abs_diff(tracks[1]) >= 400);
}
