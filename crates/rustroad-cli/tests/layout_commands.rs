// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

use rustroad_formats::gds::{self, Element, ElementKind, GdsLimits, GdsWriter, Real8, Strans};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const DATE: [i16; 12] = [121, 3, 5, 6, 7, 8, 122, 1, 2, 3, 4, 5];
type Rect = [i32; 4];

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/layout-cmd-tests")
            .join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        path
    }

    fn json(&self, name: &str, data: &Value) -> PathBuf {
        self.file(name, serde_json::to_vec(data).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustroad"))
}

fn report(cmd: &mut Command, expect_pass: bool) -> Value {
    let output = cmd.arg("--json").output().unwrap();
    assert_eq!(
        output.status.success(),
        expect_pass,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stdout)));
    assert_eq!(value["schema"], "rusteda.v1");
    value
}

fn start_gds() -> GdsWriter<Vec<u8>> {
    let mut w = GdsWriter::new(Vec::new(), 4 << 20, 200_000);
    w.begin_library(
        600,
        &DATE,
        "synthetic",
        [0.001, 1e-9].map(|u| Real8::from_f64(u).unwrap()),
    )
    .unwrap();
    w
}

fn finish_gds(f: &Fixture, mut w: GdsWriter<Vec<u8>>, name: &str) -> PathBuf {
    w.end_structure().unwrap();
    w.end_library().unwrap();
    f.file(name, w.into_inner().unwrap())
}

fn rectangles(w: &mut GdsWriter<Vec<u8>>, rects: &[(i16, i16, Rect)]) {
    for &(layer, dat, rect) in rects {
        w.rectangle(layer, dat, rect).unwrap();
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn overlaps(a: Rect, b: Rect, halo: i32) -> bool {
    a[0] < b[2] + halo && a[2] > b[0] - halo && a[1] < b[3] + halo && a[3] > b[1] - halo
}

fn fill_input(f: &Fixture, blocked: bool) -> PathBuf {
    let mut gds = start_gds();
    gds.begin_structure("RAM", &DATE).unwrap();
    gds.rectangle(120, 0, [0, 0, 6000, 4000]).unwrap();
    gds.end_structure().unwrap();
    gds.begin_structure("chip", &DATE).unwrap();
    rectangles(
        &mut gds,
        &[
            (0, 0, [0, 0, 100000, 100000]),
            (36, 0, [10000, 7000, 14000, 16000]),
            (42, 0, [34000, 7000, 43000, 12000]),
            (46, 0, [19000, 15000, 21000, 28000]),
            (81, 0, [1000, 20000, 6000, 42000]),
            (
                75,
                0,
                if blocked {
                    [0, 0, 100000, 100000]
                } else {
                    [55000, 30000, 60000, 32000]
                },
            ),
        ],
    );
    // x+y <= 75000 within [37000,46000] x [29000,38000].
    gds.boundary(
        46,
        0,
        &[
            [37000, 29000],
            [46000, 29000],
            [37000, 38000],
            [37000, 29000],
        ],
    )
    .unwrap();
    gds.sref("RAM", None, [68000, 64000]).unwrap();
    finish_gds(f, gds, "input.gds")
}

fn fill_args(input: &Path, rules: &Path, output: &Path) -> Command {
    let mut c = cli();
    c.args([
        "metal-fill",
        "--input-gds",
        path_str(input),
        "--rules",
        path_str(rules),
        "--output-gds",
        path_str(output),
    ]);
    c
}

#[test]
fn ihp_field_diffusion_respects_the_hierarchical_device_envelope_and_stays_out_of_def() {
    let f = Fixture::new();
    let mut gds = start_gds();
    gds.begin_structure("device", &DATE).unwrap();
    gds.rectangle(1, 0, [1000, 1000, 3000, 3000]).unwrap();
    gds.rectangle(31, 0, [0, 0, 8000, 8000]).unwrap();
    gds.end_structure().unwrap();
    gds.begin_structure("chip", &DATE).unwrap();
    gds.rectangle(0, 0, [0, 0, 100000, 100000]).unwrap();
    gds.sref("device", None, [15000, 15000]).unwrap();
    gds.sref("device", None, [72000, 72000]).unwrap();
    let input = finish_gds(&f, gds, "input.gds");
    let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pdk/ihp-metal-fill-rules.json");
    let output = f.0.join("filled.gds");
    let fills = f.0.join("fills.def");
    let result = report(
        fill_args(&input, &rules, &output).args([
            "--out-def-fills",
            path_str(&fills),
            "--below-target",
            "emit",
        ]),
        true,
    );
    let bytes = fs::read(output).unwrap();
    let filled = gds::parse_library(&bytes, &GdsLimits::default(), true).unwrap();
    let mut field = 0u64;
    for e in filled.structures[1]
        .elements
        .iter()
        .filter(|e| e.layer == Some(1) && e.datatype == Some(22))
    {
        let [a, _, b, _, _] = e.xy.as_slice() else {
            panic!("expected rectangle")
        };
        assert!(!overlaps(
            [a[0], a[1], b[0], b[1]],
            [15000, 15000, 80000, 80000],
            2000
        ));
        assert_eq!([b[0] - a[0], b[1] - a[1]], [2000, 2000]);
        field += 1;
    }
    assert!(field > 0);
    assert_eq!(field, result["field_fill"]["added_boxes"].as_u64().unwrap());
    let def = fs::read_to_string(fills).unwrap();
    assert!(!def.contains("Activ"));
    let metals: u64 = result["layers"]
        .as_object()
        .unwrap()
        .values()
        .map(|r| r["added_boxes"].as_u64().unwrap())
        .sum();
    assert!(def.starts_with(&format!("FILLS {metals} ;")));
    assert_eq!(def.matches("- LAYER ").count() as u64, metals);
}

#[test]
fn gf180_multilayer_fill_has_exact_halos_and_thread_determinism() {
    let f = Fixture::new();
    let input = fill_input(&f, false);
    let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pdk/gf180-metal-fill-rules.json");
    let def = f.file("chip.def", "VERSION 5.8 ;\nDESIGN chip ;\nUNITS DISTANCE MICRONS 2000 ;\nDIEAREA ( 0 0 ) ( 200000 200000 ) ;\nCOMPONENTS 1 ;\n- ram RAM + FIXED ( 136000 128000 ) N ;\nEND COMPONENTS\nEND DESIGN\n");
    let lef = f.file(
        "ram.lef",
        "VERSION 5.8 ; MACRO RAM CLASS BLOCK ; SIZE 6 BY 4 ; END RAM END LIBRARY",
    );
    let mut baseline: Option<(Value, Vec<u8>, Vec<u8>)> = None;
    for threads in [1, 4, 12] {
        let merged = f.0.join(format!("merged-{threads}.def"));
        let output = f.0.join(format!("filled-{threads}.gds"));
        let fills = f.0.join(format!("fills-{threads}.def"));
        let report = report(
            fill_args(&input, &rules, &output).args([
                "--threads",
                &threads.to_string(),
                "--input-def",
                path_str(&def),
                "--macro-lef",
                path_str(&lef),
                "--out-def-fills",
                path_str(&fills),
                "--out-filled-def",
                path_str(&merged),
            ]),
            true,
        );
        let bytes = fs::read(output).unwrap();
        let def_out = fs::read(fills).unwrap();
        let original = fs::read_to_string(&def).unwrap();
        let inserted = std::str::from_utf8(&def_out).unwrap();
        assert_eq!(
            fs::read_to_string(&merged).unwrap(),
            original.replace("END DESIGN", &format!("{inserted}END DESIGN"))
        );
        let refused = f.0.join(format!("refused-{threads}.gds"));
        let duplicate = f.0.join(format!("duplicate-{threads}.def"));
        let status = fill_args(&input, &rules, &refused)
            .args([
                "--input-def",
                path_str(&merged),
                "--out-filled-def",
                path_str(&duplicate),
            ])
            .output()
            .unwrap();
        assert!(!status.status.success());
        assert!(!refused.exists() && !duplicate.exists());
        assert_eq!(report["macro_keepouts"], 1);
        assert_eq!(report["def_dbu_per_micron"], 2000);
        assert!(
            report["layers"]["46/4"]["geometric_coverage_pct"]
                .as_f64()
                .unwrap()
                > 30.0
        );
        if let Some((old, gds, def)) = &baseline {
            assert_eq!(old["output"]["sha256"], report["output"]["sha256"]);
            assert_eq!(old["layers"], report["layers"]);
            assert_eq!(gds, &bytes);
            assert_eq!(def, &def_out);
        } else {
            baseline = Some((report, bytes, def_out));
        }
    }

    let (result, bytes, def_out) = baseline.unwrap();
    let original = fs::read(&input).unwrap();
    let source = gds::parse_library(&original, &GdsLimits::default(), true).unwrap();
    let filled = gds::parse_library(&bytes, &GdsLimits::default(), true).unwrap();
    assert_eq!(
        &bytes[filled.structures[0].source.clone()],
        &original[source.structures[0].source.clone()]
    );
    assert_eq!(
        &filled.structures[1].elements[..source.structures[1].elements.len()],
        &source.structures[1].elements
    );
    assert_eq!(filled.dates, rustroad_workspace::gds::FIXED_DATES);
    assert_eq!(
        filled.structures[1].dates,
        rustroad_workspace::gds::FIXED_DATES
    );

    let mut counts = std::collections::BTreeMap::new();
    let marker = [55000, 30000, 60000, 32000];
    let keepout = [68000, 64000, 74000, 68000];
    for e in filled.structures[1]
        .elements
        .iter()
        .filter(|e| e.datatype == Some(4))
    {
        let layer = e.layer.unwrap();
        *counts.entry(layer).or_insert(0_u64) += 1;
        let [a, _, b, _, _] = e.xy.as_slice() else {
            panic!("fill must be a rectangle")
        };
        let tile = [a[0], a[1], b[0], b[1]];
        assert_eq!(b[0] - a[0], 2000);
        assert_eq!(b[1] - a[1], 2000);
        assert!(!overlaps(tile, marker, 6000), "{tile:?}");
        if layer != 81 {
            assert!(!overlaps(tile, keepout, 0), "{tile:?}");
        }
        if layer == 36 {
            assert!(!overlaps(tile, [10000, 7000, 14000, 16000], 2000));
            assert!(!overlaps(tile, [34000, 7000, 43000, 12000], 1000));
        } else if layer == 46 {
            assert!(!overlaps(tile, [19000, 15000, 21000, 28000], 2000));
            assert!(!overlaps(tile, [34000, 7000, 43000, 12000], 1000));
            assert!(!overlaps(tile, [1000, 20000, 6000, 42000], 1000));
            if overlaps(tile, [37000, 29000, 46000, 38000], 2000) {
                assert!((tile[0] - 2000).max(37000) + (tile[1] - 2000).max(29000) >= 75000);
            }
        }
    }
    for (layer, count) in counts {
        assert_eq!(result["layers"][format!("{layer}/4")]["added_boxes"], count);
    }
    let def_out = String::from_utf8(def_out).unwrap();
    assert!(def_out.contains("- LAYER Metal4 RECT"));
    assert!(def_out.ends_with("END FILLS\n"));
}

#[test]
fn fill_cannot_publish_refused_or_partially_written_output() {
    let f = Fixture::new();
    let input = fill_input(&f, true);
    let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pdk/gf180-metal-fill-rules.json");
    let output = f.0.join("filled.gds");
    let def_out = f.0.join("fills.def");
    let refused = fill_args(&input, &rules, &output)
        .args([
            "--out-def-fills",
            path_str(&def_out),
            "--below-target",
            "refuse",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("METAL_FILL_BELOW_GEOMETRIC_TARGET"));
    assert!(!output.exists() && !def_out.exists());
    let emitted = report(
        fill_args(&input, &rules, &output).args(["--below-target", "emit"]),
        true,
    );
    assert_eq!(emitted["layers"]["46/4"]["below_geometric_target"], true);
    assert_eq!(emitted["layers"]["46/4"]["added_boxes"], 0);
    assert!(
        !fill_args(&input, &rules, &output)
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn fill_uses_gds_macro_bounds_and_caps_density() {
    let f = Fixture::new();
    let input = fill_input(&f, false);
    let mut rules: Value = serde_json::from_str(include_str!(
        "../../../fixtures/pdk/gf180-metal-fill-rules.json"
    ))
    .unwrap();
    rules["layers"] = json!([rules["layers"][2]]);
    rules["layers"][0]["max_density_pct"] = json!(31);
    rules["macro_cells"] = json!(["RAM"]);
    let rules = f.json("rules.json", &rules);
    let output = f.0.join("filled.gds");
    let result = report(&mut fill_args(&input, &rules, &output), true);
    assert_eq!(result["macro_keepouts"], 1);
    let l = &result["layers"]["46/4"];
    let pct = l["geometric_coverage_pct"].as_f64().unwrap();
    assert!(pct > 30.0 && pct <= 31.0);
    assert!(pct + 0.04 > 31.0, "another tile would still fit");
    let filled =
        gds::parse_library(&fs::read(output).unwrap(), &GdsLimits::default(), true).unwrap();
    for e in &filled.structures[1].elements {
        if e.layer == Some(46) && e.datatype == Some(4) {
            assert!(!overlaps(
                [e.xy[0][0], e.xy[0][1], e.xy[2][0], e.xy[2][1]],
                [68000, 64000, 74000, 68000],
                0
            ));
        }
    }
}

fn latchup_input(f: &Fixture, contacts: bool, corridor: bool) -> PathBuf {
    let mut gds = start_gds();
    gds.begin_structure("chip", &DATE).unwrap();
    gds.rectangle(100, 0, [-5, -5, 160, 110]).unwrap();
    if corridor {
        gds.boundary(
            31,
            0,
            &[
                [0, 0],
                [100, 0],
                [100, 100],
                [70, 100],
                [70, 20],
                [30, 20],
                [30, 100],
                [0, 100],
                [0, 0],
            ],
        )
        .unwrap();
    } else {
        gds.rectangle(31, 0, [0, 0, 100, 100]).unwrap();
    }
    let target = [15, 80, 21, 86];
    let tap = if corridor {
        [72, 81, 80, 87]
    } else {
        [23, 80, 30, 86]
    };
    rectangles(
        &mut gds,
        &[
            (1, 0, target),
            (14, 0, target),
            (1, 0, tap),
            (1, 0, [109, 60, 115, 66]),
            (1, 0, [116, 61, 125, 70]),
            (14, 0, [116, 61, 125, 70]),
        ],
    );
    if contacts {
        rectangles(
            &mut gds,
            &[
                (6, 0, [tap[0] + 1, tap[1] + 1, tap[0] + 3, tap[1] + 3]),
                (6, 0, [117, 62, 119, 64]),
            ],
        );
    }
    finish_gds(
        f,
        gds,
        if corridor {
            "corridor.gds"
        } else if contacts {
            "clean.gds"
        } else {
            "mutant.gds"
        },
    )
}

fn check_latchup(path: &Path, distance: &str, pass: bool) -> Value {
    report(
        cli().args([
            "check-latchup",
            "--gds",
            path_str(path),
            "--pdk",
            "ihp-sg13g2",
            "--max-distance-dbu",
            distance,
        ]),
        pass,
    )
}

#[test]
fn latchup_checks_both_domains_and_requires_contacted_taps() {
    let f = Fixture::new();
    let clean = latchup_input(&f, true, false);
    let good = check_latchup(&clean, "30", true);
    assert_eq!(good["rules"]["LU.a"]["tie_points"], 1);
    assert_eq!(good["rules"]["LU.b"]["tie_points"], 1);

    let mutant = latchup_input(&f, false, false);
    let bad = check_latchup(&mutant, "30", false);
    for rule in ["LU.a", "LU.b"] {
        assert_eq!(bad["rules"][rule]["status"], "unverified");
        assert_eq!(bad["rules"][rule]["uncertified_count"], 1);
        assert_eq!(bad["rules"][rule]["tie_points"], 0);
    }
}

#[test]
fn latchup_catches_well_detour_that_passes_straight_distance() {
    let f = Fixture::new();
    let mutant = latchup_input(&f, true, true);
    let bad = check_latchup(&mutant, "70", false);
    let a = &bad["rules"]["LU.a"];
    assert_eq!(a["uncertified_count"], 0);
    assert_eq!(a["in_well_uncertified_count"], 1);
    assert_eq!(
        a["in_well_uncertified_boxes"][0]["diagnostic"],
        "NO_CERTIFIED_IN_WELL_PATH_WITHIN_LIMIT"
    );
    assert_eq!(bad["rules"]["LU.b"]["status"], "passed");
    let good = check_latchup(&mutant, "200", true);
    assert_eq!(good["rules"]["LU.a"]["in_well_domains"], 1);
}

#[test]
fn utilization_matches_reference_on_overlapping_rotated_macro_halos() {
    let f = Fixture::new();
    let def = f.file("placed.def", "VERSION 5.8 ;\nDESIGN chip ;\nUNITS DISTANCE MICRONS 10 ;\nDIEAREA ( 0 0 ) ( 100 100 ) ;\nCOMPONENTS 8 ;\n- m0 BLOCK + FIXED ( 10 10 ) N ;\n- m1 BLOCK + FIXED ( 40 10 ) E ;\n- l0 LOGIC + PLACED ( 70 0 ) FS ;\n- d0 FILL + PLACED ( 70 20 ) N ;\n- t0 TAP + PLACED ( 70 30 ) N ;\n- e0 END + PLACED ( 70 40 ) N ;\n- a0 DIODE + PLACED ( 70 50 ) N ;\n- t1 TIE + PLACED ( 70 60 ) N ;\nEND COMPONENTS\nEND DESIGN\n");
    let lef = f.file("masters.lef", "VERSION 5.8 ;\nMACRO BLOCK\nCLASS BLOCK ;\nSIZE 3 BY 2 ;\nEND BLOCK\nMACRO LOGIC\nCLASS CORE ;\nSIZE 2 BY 2 ;\nEND LOGIC\nMACRO FILL\nCLASS CORE SPACER ;\nSIZE 1 BY 1 ;\nEND FILL\nMACRO TAP\nCLASS CORE WELLTAP ;\nSIZE 1 BY 1 ;\nEND TAP\nMACRO END\nCLASS ENDCAP ;\nSIZE 1 BY 1 ;\nEND END\nMACRO DIODE\nCLASS CORE ANTENNACELL ;\nSIZE 1 BY 1 ;\nEND DIODE\nMACRO TIE\nCLASS CORE TIEHIGH ;\nSIZE 1 BY 1 ;\nEND TIE\nEND LIBRARY\n");
    let floor = f.json(
        "floorplan.json",
        &json!({"die_um":[0,0,10,10], "macro_halo_um":1, "macros":{
            "m0":{"cell":"BLOCK","location_um":[1,1],"orientation":"N"},
            "m1":{"cell":"BLOCK","location_um":[4,1],"orientation":"E"},
        }}),
    );
    let run = |max: &str, success| {
        report(
            cli().args([
                "check-density",
                "--mode",
                "utilization",
                "--def",
                path_str(&def),
                "--lef",
                path_str(&lef),
                "--floorplan",
                path_str(&floor),
                "--max-percent",
                max,
                "--top",
                "chip",
            ]),
            success,
        )
    };
    let good = run("12", true);
    let bad = run("11", false);
    // Reference density.py covers [0,0,50,40] and [30,0,70,50], with overlap [30,0,50,40].
    assert_eq!(
        good["area_dbu2"],
        json!({"core":10000,"macros":1200,"macro_halos_inclusive":3200,"available":6800,
        "final_nonfiller_standard_cells":800,"reported_separately_filler_decap":100})
    );
    assert_eq!(
        good["class_area_dbu2"],
        json!({"macro":1200,"filler":100,"logic":400,"tap":100,"endcap":100,"antenna":100,"tie":100})
    );
    assert_eq!(
        good["final_nonfiller_utilization_percent"],
        80_000.0 / 6800.0
    );
    assert_eq!(good["macro_inclusive_core_utilization_percent"], 20.0);
    assert_eq!(bad["status"], "failed");
}

#[test]
fn density_windows_catch_local_breaches_and_transform_arefs_exactly() {
    let f = Fixture::new();
    let mut gds = start_gds();
    gds.begin_structure("TILE", &DATE).unwrap();
    gds.rectangle(36, 0, [0, 0, 20, 40]).unwrap();
    gds.end_structure().unwrap();
    gds.begin_structure("chip", &DATE).unwrap();
    let mut a = Element::new(ElementKind::Aref);
    a.sname = Some("TILE".into());
    a.strans = Some(Strans {
        flags: Strans::REFLECT_X,
        mag: None,
        angle: Some(Real8::from_f64(90.0).unwrap()),
    });
    a.colrow = Some([1, 2]);
    a.xy = vec![[0, 0], [1, 0], [0, 40]];
    gds.element(&a).unwrap();
    // Duplicate and overlapping geometry contributes no second area.
    gds.rectangle(36, 0, [10, 0, 40, 40]).unwrap();
    gds.rectangle(0, 0, [0, 0, 80, 40]).unwrap();
    let input = finish_gds(&f, gds, "density.gds");
    let rules = f.json(
        "rules.json",
        &json!({"schema":"rustroad.density-rules.v1","boundary_layer":[0,0],
        "layers":[{"name":"Metal2","layer":[36,0],"min_pct":25,"max_pct":75}]}),
    );
    let mut previous = None;
    for threads in [1, 2, 4, 8] {
        let value = report(
            cli().args([
                "check-density",
                "--gds",
                path_str(&input),
                "--rules",
                path_str(&rules),
                "--mode",
                "gds-window",
                "--window-dbu",
                "40",
                "--step-dbu",
                "40,40",
                "--threads",
                &threads.to_string(),
            ]),
            false,
        );
        if let Some(old) = &previous {
            assert_eq!(old, &value);
        }
        previous = Some(value);
    }
    let l = &previous.unwrap()["layers"]["Metal2"];
    assert_eq!(l["whole_die"]["status"], "passed");
    assert_eq!(l["whole_die"]["density_pct"], 50.0);
    assert_eq!(l["below_min_windows"], 1);
    assert_eq!(l["above_max_windows"], 1);
    assert_eq!(l["worst_min_window"]["bbox_dbu"], json!([40, 0, 80, 40]));
    assert_eq!(l["worst_min_window"]["area_dbu2"], 0);
    assert_eq!(l["worst_max_window"]["bbox_dbu"], json!([0, 0, 40, 40]));
    assert_eq!(l["worst_max_window"]["area_dbu2"], 1600);
}

#[test]
fn macro_antenna_cli_reports_exact_missing_pin_and_fails() {
    let f = Fixture::new();
    let missing = f.file(
        "bad.lef",
        "VERSION 5.8 ; MACRO top CLASS BLOCK ; SIZE 1 BY 1 ;
        PIN a DIRECTION INPUT ; USE SIGNAL ; END a
        PIN io DIRECTION INOUT ; ANTENNADIFFAREA 0.002 ; END io
        PIN y DIRECTION OUTPUT ; END y
        PIN v DIRECTION INOUT ; USE POWER ; END v
        END top END LIBRARY",
    );
    let value = report(
        cli().args([
            "check-macro-antenna",
            "--lef",
            path_str(&missing),
            "--design-lef",
            path_str(&missing),
        ]),
        false,
    );
    assert_eq!(value["pins_checked"], 4);
    let pins = value["missing_properties"].as_array().unwrap();
    assert_eq!(pins.len(), 2);
    assert_eq!(pins[0]["scope"], "design");
    assert_eq!(pins[1]["scope"], "library");
    assert!(
        pins.iter()
            .all(|p| p["pin"] == "a" && p["macro_name"] == "top")
    );
    let good = f.file(
        "good.lef",
        fs::read_to_string(&missing).unwrap().replace(
            "USE SIGNAL ; END a",
            "USE SIGNAL ; ANTENNAGATEAREA 0.001 ; END a",
        ),
    );
    let value = report(
        cli().args(["check-macro-antenna", "--design-lef", path_str(&good)]),
        true,
    );
    assert_eq!(value["missing_properties"], json!([]));
}

#[test]
fn latchup_exclusions_keep_wells_but_remove_macro_diffusion() {
    let f = Fixture::new();
    let mut gds = start_gds();
    gds.begin_structure("RAM", &DATE).unwrap();
    rectangles(
        &mut gds,
        &[
            (31, 0, [0, 0, 100, 100]),
            (1, 0, [80, 80, 88, 88]),
            (14, 0, [80, 80, 88, 88]),
        ],
    );
    gds.end_structure().unwrap();
    gds.begin_structure("chip", &DATE).unwrap();
    gds.sref("RAM", None, [0, 0]).unwrap();
    rectangles(
        &mut gds,
        &[
            (100, 0, [-5, -5, 160, 110]),
            (1, 0, [10, 10, 16, 16]),
            (14, 0, [10, 10, 16, 16]),
            (1, 0, [18, 10, 24, 16]),
            (6, 0, [19, 11, 21, 13]),
            (1, 0, [109, 60, 115, 66]),
            (1, 0, [116, 61, 125, 70]),
            (14, 0, [116, 61, 125, 70]),
            (6, 0, [117, 62, 119, 64]),
        ],
    );
    let input = finish_gds(&f, gds, "with-macro.gds");
    let bad = check_latchup(&input, "30", false);
    assert_eq!(bad["rules"]["LU.a"]["uncertified_count"], 1);
    let mut cmd = cli();
    cmd.args([
        "check-latchup",
        "--gds",
        path_str(&input),
        "--exclude-cell",
        "RAM",
        "--max-distance-dbu",
        "30",
    ]);
    let good = report(&mut cmd, true);
    assert_eq!(good["rules"]["LU.a"]["domains"], 1);
    assert_eq!(good["rules"]["LU.a"]["target_polygons"], 1);
    assert_eq!(good["excluded_cells"], json!(["RAM"]));
}

#[test]
fn density_compares_fractional_clip_area_at_exact_decimal_limits() {
    let f = Fixture::new();
    let mut gds = start_gds();
    gds.begin_structure("chip", &DATE).unwrap();
    gds.boundary(36, 0, &[[0, 0], [3, 0], [0, 2], [0, 0]])
        .unwrap();
    let input = finish_gds(&f, gds, "triangle.gds");
    let rules = f.json(
        "rules.json",
        &json!({
            "schema":"rustroad.density-rules.v1",
            "die_dbu":[0,0,3,2],
            "window_dbu":2, "step_dbu":[1,1],
            "layers":[{"name":"Metal2","layer":36,"datatypes":[0,4],"min_pct":0,"max_pct":83.333333}]
        }),
    );
    let result = report(
        cli().args([
            "check-density",
            "--mode",
            "gds-window",
            "--gds",
            path_str(&input),
            "--rules",
            path_str(&rules),
            "--window-dbu",
            "1",
            "2",
            "--step-dbu",
            "1",
        ]),
        false,
    );
    let layer = &result["layers"]["Metal2"];
    assert_eq!(layer["whole_die"]["area_dbu2"], 3);
    assert_eq!(layer["above_max_windows"], 1);
    assert_eq!(layer["worst_max_window"]["bbox_dbu"], json!([0, 0, 1, 2]));
    assert_eq!(layer["worst_max_window"]["fractional_area_dbu2"], "5/3");
    let rules_defaults = report(
        cli().args([
            "check-density",
            "--mode",
            "gds-window",
            "--gds",
            path_str(&input),
            "--rules",
            path_str(&rules),
        ]),
        true,
    );
    assert_eq!(rules_defaults["window_dbu"], json!([2, 2]));
}
