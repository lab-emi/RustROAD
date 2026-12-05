// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

use rustroad_core::Limits;
use rustroad_workspace::antenna::{MagicAntennaInput, MagicReceiver, bind_sky130_magic_antenna};
use rustroad_workspace::geometry::ResourceLimits;
use rustroad_workspace::routing::RoutingState;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TOP: &str = "antenna_fixture";
const PDK: &str = concat!(
    "/Users/cgao/pdks/sky130/3f30905e77ada11356a5098441448049bb2084ef83d9dcb23642006b5acd1ec2/",
    "root/ciel/sky130/versions/e7a6777d157a9d94c7ac757457b9e4309e9e9000/sky130A"
);

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
}

struct Fixture {
    root: PathBuf,
    pdk: PathBuf,
    routing: PathBuf,
    workspace: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_json(path: &Path, data: &Value) {
    fs::write(path, serde_json::to_vec_pretty(data).unwrap()).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn run(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn cli(workspace: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustroad"));
    command.arg("--workspace").arg(workspace);
    command
}

fn report(command: &mut Command) -> Value {
    serde_json::from_slice(&run(command)).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

impl Fixture {
    fn build(long: bool, macros: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = repo().join(".work/close-antenna-tests").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let pdk = std::env::var_os("RUSTROAD_SKY130_PDK")
            .map_or_else(|| PathBuf::from(PDK), PathBuf::from);
        let scl = pdk.join("libs.ref/sky130_fd_sc_hd");
        let tech = scl.join("techlef/sky130_fd_sc_hd__nom.tlef");
        let mut cells = scl.join("lef/sky130_fd_sc_hd.lef");
        let netlist = root.join("mapped.v");
        let core_right = if long { 239_200 } else { 27_140 };
        let mut floor = json!({
            "name": TOP, "units_per_micron": 1000,
            "die_area": {"lx": 0, "ly": 0, "ux": if long {250_000} else {34_000}, "uy": 27_200},
            "core_area": {"lx": 4600, "ly": 5440, "ux": core_right, "uy": 16_320},
            "site": {"name": "unithd", "width": 460, "height": 2720},
            "rows": (2..6).map(|row| json!({"x_start":4600,"x_end":core_right,"y": 2720 * row})).collect::<Vec<_>>(),
            "pin_buses": {}, "macro_placements": {}
        });
        let mut physical = read_json(&repo().join("fixtures/pdk/sky130-routed-physical.json"));
        physical.as_object_mut().unwrap().remove("clock");
        physical["io_layer"] = json!("met5");
        physical["io_width"] = json!(2000);
        physical["io_spacing"] = json!(1600);
        physical["max_added_cells"] = json!(4000);
        physical["io_plan"] = json!({
            "west":["y"],"east":["a"],"south":[],"north":[],"y_track":[1700,3400]
        });
        let blocks = if macros {
            let original = fs::read_to_string(&cells).unwrap();
            let (body, _) = original.rsplit_once("END LIBRARY").unwrap();
            cells = root.join("cells-macro.lef");
            fs::write(&cells, format!("{body}\nMACRO BLOCK_TEST\n  CLASS BLOCK ;\n  ORIGIN 0 0 ;\n  SIZE 1.84 BY 2.72 ;\n  SYMMETRY X Y ;\n  OBS LAYER met3 ; RECT 0.1 0.1 1.4 2.4 ;\n      LAYER met4 ; RECT 0.1 0.1 1.4 2.4 ; END\nEND BLOCK_TEST\nEND LIBRARY\n")).unwrap();
            floor["macro_placements"] =
                json!({"block0":{"x":14720,"y":13600},"block1":{"x":20700,"y":13600}});
            physical["macro_supply"] = json!({
                "collection_layer":"met3", "pin_layer":"met2", "pin_via":"M2M3_PR",
                "via_stack":["M2M3_PR"], "wire_width":400
            });
            "BLOCK_TEST block0 (); BLOCK_TEST block1 ();"
        } else {
            ""
        };
        fs::write(&netlist, format!("module {TOP} (input a, output y);\n {blocks}\n sky130_fd_sc_hd__inv_1 receiver (.A(a), .Y(y));\nendmodule\n")).unwrap();
        let floorplan = root.join("floorplan.json");
        let physical_config = root.join("physical.json");
        write_json(&floorplan, &floor);
        write_json(&physical_config, &physical);
        let routing = root.join("routing.json");
        let mut route = read_json(&repo().join("fixtures/pdk/sky130-scale-routing.json"));
        route["layers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"met5","spacing":1600}));
        route["vias"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"M4M5_PR","cut_spacing":800}));
        route["track_router"]["min_routing_layer"] = json!("met2");
        route["track_router"]["area_stacks"] = json!(true);
        // Force long preferred runs on met5, with a coincident V3/V4 at the receiver.
        route["track_router"]["qor"] = json!({"layer_cost_milli":{
            "li1":1000, "met1":1200, "met2":3000, "met3":12000, "met4":12000, "met5":1000
        }});
        write_json(&routing, &route);
        let workspace = root.join("base");
        run(cli(&workspace)
            .args(["--threads", "1", "import-pdk", "--base-rev", "rev0"])
            .arg("--tech-lef")
            .arg(tech)
            .arg("--cell-lef")
            .arg(cells)
            .arg("--netlist")
            .arg(netlist)
            .arg("--floorplan")
            .arg(floorplan)
            .arg("--physical-config")
            .arg(physical_config));
        run(cli(&workspace).args(["--threads", "1", "place", "--base-rev", "rev1"]));
        run(cli(&workspace)
            .args([
                "--threads",
                "1",
                "route",
                "--base-rev",
                "rev2",
                "--scope",
                "all",
                "--config",
            ])
            .arg(&routing));
        Self {
            root,
            pdk,
            routing,
            workspace,
        }
    }

    fn export(&self, workspace: &Path, name: &str) -> (PathBuf, String) {
        let path = self.root.join(format!("{name}.gds"));
        let gds = self
            .pdk
            .join("libs.ref/sky130_fd_sc_hd/gds/sky130_fd_sc_hd.gds");
        let export = report(
            cli(workspace)
                .arg("export-gds")
                .arg("--cell-gds")
                .arg(gds)
                .arg("--layer-map")
                .arg(repo().join("fixtures/pdk/sky130-gds-map.json"))
                .arg("--out")
                .arg(&path),
        );
        (
            path,
            export["output"]["sha256"].as_str().unwrap().to_owned(),
        )
    }

    fn close(&self, workspace: &Path, threads: usize) -> Command {
        let mut command = cli(workspace);
        command
            .args([
                "close-antenna",
                "--base-rev",
                "rev3",
                "--pdk",
                "sky130",
                "--max-rounds",
                "3",
                "--enable-via-offsets",
                "--json",
                "--threads",
            ])
            .arg(threads.to_string())
            .arg("--routing-config")
            .arg(&self.routing);
        command
    }
}

#[derive(Debug)]
struct Oracle {
    planes: Vec<String>,
    hierarchy_drc: usize,
    flat_drc: usize,
    antenna_time: Duration,
    drc_time: Duration,
}

impl Oracle {
    fn check(fixture: &Fixture, workspace: &Path, magic: &OsStr, gds: &Path, label: &str) -> Self {
        let scratch = fixture.root.join(label);
        fs::create_dir(&scratch).unwrap();
        let magicrc = fixture.pdk.join("libs.tech/magic/sky130A.magicrc");
        let run_script = |script: &str| {
            let mut command = Command::new(magic);
            command
                .current_dir(&scratch)
                .args(["-dnull", "-noconsole", "-rcfile"])
                .arg(&magicrc)
                .arg(repo().join("scripts/signoff").join(script))
                .env("PDK_ROOT", fixture.pdk.parent().unwrap())
                .env("GDS", gds)
                .env("CELL", TOP)
                .env("OUTDIR", &scratch);
            let start = Instant::now();
            let output = command.output().unwrap();
            let elapsed = start.elapsed();
            let log = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && !log.contains("RR_TOP_MISSING"),
                "{log}"
            );
            (log, elapsed)
        };
        let (antenna, antenna_time) = run_script("magic_antenna.tcl");
        let log = scratch.join("magic.log");
        fs::write(&log, &antenna).unwrap();
        let snapshot = rustroad_workspace::read(workspace, &Limits::default()).unwrap();
        let bindings = bind_sky130_magic_antenna(
            &snapshot,
            &MagicAntennaInput {
                log,
                extraction: scratch.clone(),
                dbu_per_magic_unit: 5,
            },
            &ResourceLimits::default(),
        )
        .unwrap();
        assert_eq!(bindings.unbound, 0, "{bindings:?}");
        let planes = bindings
            .findings
            .into_iter()
            .map(|finding| {
                assert_eq!(
                    finding.receiver,
                    Some(MagicReceiver {
                        instance: "receiver".into(),
                        pin: "A".into(),
                        net: "a".into(),
                    })
                );
                finding.plane
            })
            .collect();
        let (drc, drc_time) = run_script("magic_drc.tcl");
        for marker in ["RR_TECH sky130A", "RR_STYLE drc(full)", "RR_DONE"] {
            assert!(drc.contains(marker), "{drc}");
        }
        let count = |prefix| {
            drc.lines()
                .find_map(|line| line.strip_prefix(prefix))
                .unwrap_or_else(|| panic!("{drc}"))
                .trim()
                .parse::<usize>()
                .unwrap()
        };
        Self {
            planes,
            hierarchy_drc: count("RR_HIER_TOTAL "),
            flat_drc: count("RR_FLAT_TOTAL "),
            antenna_time,
            drc_time,
        }
    }
}

#[test]
#[ignore = "requires the installed SKY130A PDK and Magic 8.3.703"]
fn sky130a_magic_closes_real_metal_and_contact_antenna_and_is_deterministic() {
    let magic =
        std::env::var_os("RUSTROAD_MAGIC").unwrap_or_else(|| "/Users/cgao/bin/magic".into());
    assert_eq!(
        String::from_utf8(run(Command::new(&magic).arg("--version")))
            .unwrap()
            .trim(),
        "8.3.703"
    );
    let fixture = Fixture::build(true, false);
    let before = report(cli(&fixture.workspace).args(["check-antenna", "--pdk", "sky130"]));
    assert_eq!(before["violations"], 2, "{before}");
    for (layer, kind) in [("met5", "side_area"), ("via4", "area")] {
        assert!(
            before["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["violated"] == true
                    && row["net"] == "a"
                    && row["layer"] == layer
                    && row["kind"] == kind
                    && row["gates"] == json!(["receiver/A"]))
        );
    }
    let (gds, before_hash) = fixture.export(&fixture.workspace, "before");
    let before_oracle = Oracle::check(&fixture, &fixture.workspace, &magic, &gds, "magic-before");
    assert_eq!(before_oracle.planes, ["metal4 contact", "metal5"]);
    assert_eq!(
        (before_oracle.hierarchy_drc, before_oracle.flat_drc),
        (0, 0)
    );
    eprintln!(
        "Magic 8.3.703 before: antenna {} ({:?}), DRC hierarchy/flat {}/{} ({:?}), SHA-256 {before_hash}",
        before_oracle.planes.len(),
        before_oracle.antenna_time,
        before_oracle.hierarchy_drc,
        before_oracle.flat_drc,
        before_oracle.drc_time
    );

    let mut reference = None;
    for threads in [1, 2, 4] {
        let workspace = fixture.root.join(format!("threads-{threads}"));
        copy_tree(&fixture.workspace, &workspace);
        let start = Instant::now();
        let json_bytes = run(&mut fixture.close(&workspace, threads));
        let elapsed = start.elapsed();
        let result: Value = serde_json::from_slice(&json_bytes).unwrap();
        assert_eq!(result["schema"], "rusteda.v1");
        assert_eq!(result["status"], "closed", "{result}");
        assert_eq!(result["violations_before"], before["violations"]);
        assert_eq!(result["violations_after"], 0);
        assert_eq!(result["diodes_inserted"], 1);
        assert_eq!(result["new_rev"], "rev4");
        assert_eq!(
            fs::read_to_string(workspace.join("HEAD")).unwrap().trim(),
            "rev4"
        );
        for file in ["design.json", "routes.rbin"] {
            assert_eq!(
                fs::read(workspace.join("revisions/rev3").join(file)).unwrap(),
                fs::read(fixture.workspace.join("revisions/rev3").join(file)).unwrap()
            );
        }
        let after = report(cli(&workspace).args(["check-antenna", "--pdk", "sky130"]));
        assert_eq!(after["violations"], 0, "{after}");
        assert!(after["checks"].as_array().unwrap().iter().any(|row| {
            row["layer"] == "via4"
                && row["net"] == "a"
                && row["diffusions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|pin| pin == "rr_antenna_diode_0/DIODE")
        }));
        let (gds, hash) = fixture.export(&workspace, &format!("after-{threads}"));
        let gds_bytes = fs::read(&gds).unwrap();
        eprintln!("close-antenna {threads}T: {elapsed:?}, SHA-256 {hash}");
        if let Some((expected_json, expected_gds, expected_hash)) = &reference {
            assert_eq!(
                (&json_bytes, &gds_bytes, &hash),
                (expected_json, expected_gds, expected_hash)
            );
        } else {
            let oracle = Oracle::check(&fixture, &workspace, &magic, &gds, "magic-after");
            assert!(oracle.planes.is_empty(), "{oracle:?}");
            assert_eq!((oracle.hierarchy_drc, oracle.flat_drc), (0, 0));
            eprintln!(
                "Magic 8.3.703 after: antenna 0 ({:?}), DRC hierarchy/flat 0/0 ({:?})",
                oracle.antenna_time, oracle.drc_time
            );
            reference = Some((json_bytes, gds_bytes, hash));
            let clean =
                report(cli(&workspace).args(["close-antenna", "--base-rev", "rev4", "--json"]));
            assert_eq!(clean["status"], "closed");
            assert_eq!(clean["pdk"], "sky130A");
            assert_eq!(clean["new_rev"], "rev4");
            assert_eq!(clean["rounds"], 0);
        }
    }
}

fn route_state(workspace: &Path) -> RoutingState {
    rustroad_workspace::read(workspace, &Limits::default())
        .unwrap()
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .routing
        .clone()
        .unwrap()
}

#[test]
#[ignore = "requires the installed SKY130A PDK"]
fn horizontal_offset_keeps_v4_and_met5_and_fills_the_pad_gap_with_zero_or_two_macros() {
    for macros in [false, true] {
        let fixture = Fixture::build(false, macros);
        let selected = fixture.root.join("select.json");
        write_json(&selected, &json!(["a"]));
        let before = report(
            cli(&fixture.workspace)
                .args(["check-antenna", "--pdk", "sky130", "--selected-nets"])
                .arg(selected),
        );
        assert_eq!(before["violations"], 1, "{before}");
        assert_eq!(before["checks"][0]["layer"], "via4");
        let layout = route_state(&fixture.workspace);
        let headroom = fixture.root.join("headroom.json");
        let mut margins = json!({
            "schema":"rustroad.antenna-drv-headroom.v1", "source_sha256": "0".repeat(64),
            "nets":{"a":{"fanout_slack":0, "capacitance_slack_pf":0.1, "capacitance_limit_pf":0.1, "transition_slack_ns":1.0}}
        });
        write_json(&headroom, &margins);
        let stale = fixture
            .close(&fixture.workspace, 4)
            .arg("--drv-headroom")
            .arg(&headroom)
            .output()
            .unwrap();
        assert!(!stale.status.success());
        let error: Value = serde_json::from_slice(&stale.stderr).unwrap();
        assert_eq!(error["code"], "STALE_REPORT");
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("HEAD"))
                .unwrap()
                .trim(),
            "rev3"
        );
        margins["source_sha256"] = before["selection"]["source_sha256"].clone();
        write_json(&headroom, &margins);
        let result = report(
            fixture
                .close(&fixture.workspace, 4)
                .arg("--drv-headroom")
                .arg(headroom),
        );
        assert_eq!(result["status"], "closed", "{result}");
        assert_eq!(result["diodes_inserted"], 0);
        assert_eq!(result["via_offsets_applied"], 1);
        assert_eq!(result["violations_after"], 0);
        let after = route_state(&fixture.workspace);
        assert_eq!(after.routes.patches.len(), layout.routes.patches.len() + 1);
        let patch = after.routes.patches.last().unwrap();
        assert_eq!(after.layers[patch.layer as usize], "met4");
        assert_eq!(
            (patch.rect.ux - patch.rect.lx, patch.rect.uy - patch.rect.ly),
            (165, 330)
        );
        let on_layer = |state: &RoutingState| {
            state
                .routes
                .wires
                .iter()
                .filter(|w| state.layers[w.layer as usize] == "met5")
                .cloned()
                .collect::<Vec<_>>()
        };
        let via_sites = |state: &RoutingState, family: &str| {
            state
                .routes
                .vias
                .iter()
                .filter(|v| state.via_names[v.kind as usize].starts_with(family))
                .map(|v| (v.net, v.at))
                .collect::<Vec<_>>()
        };
        assert_eq!(on_layer(&layout), on_layer(&after));
        assert_eq!(via_sites(&layout, "M4M5"), via_sites(&after, "M4M5"));
        let old = via_sites(&layout, "M3M4");
        let new = via_sites(&after, "M3M4");
        let moved: Vec<_> = old.iter().zip(&new).filter(|(a, b)| a != b).collect();
        assert_eq!(moved.len(), 1);
        let ((net0, [x0, y0]), (net1, [x1, y1])) = moved[0];
        assert_eq!((net0, y0), (net1, y1));
        assert!([920, 1840].contains(&x0.abs_diff(*x1)));
    }
}
