// SPDX-License-Identifier: Apache-2.0
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const NETLIST: &str = r"
module chip(input a, output y);
wire mid;
BUF b0 (.A(a), .Y(mid));
BUF b1 (.A(mid), .Y(y));
endmodule
";

const TECHNOLOGY: &str = r"
VERSION 5.8 ;
UNITS DATABASE MICRONS 1000 ; END UNITS
MANUFACTURINGGRID 0.01 ;
LAYER Metal1 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END Metal1
LAYER Via1 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END Via1
LAYER Metal2 TYPE ROUTING ; DIRECTION VERTICAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END Metal2
LAYER Via2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END Via2
LAYER Metal3 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END Metal3
SITE s CLASS CORE ; SYMMETRY X Y ; SIZE 1 BY 2 ; END s
VIA V12 DEFAULT
LAYER Metal1 ; RECT -0.05 -0.05 0.05 0.05 ;
LAYER Via1 ; RECT -0.03 -0.03 0.03 0.03 ;
LAYER Metal2 ; RECT -0.05 -0.05 0.05 0.05 ; END V12
VIA V23 DEFAULT
LAYER Metal2 ; RECT -0.05 -0.05 0.05 0.05 ;
LAYER Via2 ; RECT -0.03 -0.03 0.03 0.03 ;
LAYER Metal3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23
END LIBRARY
";

fn cells() -> String {
    let mut result = String::from("VERSION 5.8 ;\n");
    for cell in ["BUF", "HI", "LO", "FILL"] {
        result.push_str(&format!(
            "MACRO {cell}\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n"
        ));
        if cell == "BUF" {
            result.push_str("PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER Metal1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n");
        }
        if cell != "FILL" {
            result.push_str("PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER Metal1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n");
        }
        result.push_str("PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER Metal1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n");
        result.push_str("PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER Metal1 ; RECT 0 1.9 1 2.1 ; END END VDD\n");
        result.push_str(&format!("END {cell}\n"));
    }
    result.push_str("END LIBRARY\n");
    result
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.work/ir-cli-tests");
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, data).unwrap();
        file
    }

    fn json(&self, name: &str, value: Value) -> PathBuf {
        self.file(name, serde_json::to_vec(&value).unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustroad"))
}

fn tech() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pdk/ihp-ir-tech.json")
}

fn output(command: &mut Command, success: bool) -> Output {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn report(command: &mut Command, success: bool) -> Value {
    let out = output(command.arg("--json"), success);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["schema"], "rusteda.v1");
    assert_eq!(json["ok"], success);
    json
}

#[test]
fn placed_and_routed_head_use_real_ruststa_rbin_and_export_overlay() {
    let f = Scratch::new();
    let ws = f.0.join("workspace");
    let lef = f.file("tech.lef", TECHNOLOGY);
    let cell_lib = f.file("cells.lef", cells());
    let netlist = f.file("pdn_cells.v", NETLIST);
    let floorplan = f.json(
        "floorplan.json",
        json!({
            "name":"chip", "units_per_micron":1000,
            "die_area":{"lx":0,"ly":0,"ux":20000,"uy":20000},
            "core_area":{"lx":5000,"ly":5000,"ux":15000,"uy":9000},
            "site":{"name":"s","width":1000,"height":2000},
            "rows":[{"x_start":5000,"x_end":15000,"y":5000,"orientation":"N"},
                    {"x_start":5000,"x_end":15000,"y":7000,"orientation":"N"}]
        }),
    );
    let physical = f.json(
        "physical.json",
        json!({
            "power_net":"VDD","ground_net":"VSS","power_pin":"VDD","ground_pin":"VSS",
            "body_power_pins":[],"body_ground_pins":[],
            "rail_layer":"Metal1","strap_layer":"Metal2","via":"V12","io_layer":"Metal3",
            "tie_high":{"cell":"HI","pin":"Y"},"tie_low":{"cell":"LO","pin":"Y"},
            "filler_cells":["FILL"],"alternating_rows":true
        }),
    );
    output(
        cli()
            .arg("--workspace")
            .arg(&ws)
            .args(["import-pdk", "--base-rev", "rev0", "--tech-lef"])
            .arg(lef)
            .arg("--cell-lef")
            .arg(cell_lib)
            .arg("--netlist")
            .arg(netlist)
            .arg("--floorplan")
            .arg(floorplan)
            .arg("--physical-config")
            .arg(physical),
        true,
    );
    output(
        cli()
            .arg("--workspace")
            .arg(&ws)
            .args(["place", "--base-rev", "rev1"]),
        true,
    );

    // Exported by the Phase 2 RustSTA CLI using the same NETLIST, corner tt,
    // RustSTA's verification/fixtures/power/tiny.lib, and an SDC period of
    // 20 ns on a and a 0.02 pF load on y.
    let power = f.file("power.rbin", include_bytes!("fixtures/ir-power.rbin"));
    let overlay_path = f.0.join("overlay.json");
    let run_ir = || {
        report(
            cli()
                .arg("ir-drop")
                .arg("--workspace")
                .arg(&ws)
                .arg("--tech")
                .arg(tech())
                .arg("--power-rbin")
                .arg(&power)
                .arg("--out-overlay")
                .arg(&overlay_path),
            true,
        )
    };
    let placed = run_ir();
    assert_eq!(placed["rev"], "rev2");
    assert_eq!(placed["scope"]["power_corner"], "tt");
    assert_eq!(placed["scope"]["vdd"], 2.0);
    assert_eq!(placed["power_grid_violations"], json!([]));
    assert!(placed["metrics"]["ir__drop__worst_v"].as_f64().unwrap() > 0.0);
    assert!((placed["metrics"]["total_power_w"].as_f64().unwrap() - 0.0004092).abs() < 1e-14);
    assert!(placed["branch_count"].as_u64().unwrap() > 3);

    let route = f.json("route.json", json!({
        "grid_step":400,"access_layer":"Metal2","max_skew_ns":1.0,
        "layers":[{"name":"Metal1","spacing":200},{"name":"Metal2","spacing":200},{"name":"Metal3","spacing":200}],
        "vias":[{"name":"V12","cut_spacing":60},{"name":"V23","cut_spacing":60}]
    }));
    output(
        cli()
            .arg("--workspace")
            .arg(&ws)
            .args(["route", "--base-rev", "rev2", "--scope", "all", "--config"])
            .arg(route),
        true,
    );
    let routed = run_ir();
    assert_eq!(routed["rev"], "rev3");
    assert_eq!(routed["metrics"], placed["metrics"]);
    assert_eq!(fs::read_to_string(ws.join("HEAD")).unwrap(), "rev3\n");

    let overlay: Value = serde_json::from_slice(&fs::read(&overlay_path).unwrap()).unwrap();
    assert_eq!(overlay["schema"], "rustlayout.overlay.v1");
    assert_eq!(overlay["kind"], "ir_drop");
    assert_eq!(overlay["dbu_per_micron"], 1000);
    assert_eq!(overlay["heatmap"]["unit"], "mV");
    assert!(overlay["heatmap"]["max_value"].as_f64().unwrap() > 0.0);
    assert!(
        overlay["markers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["category"] == "ir_hotspot")
    );

    let mut bad = fs::read(&power).unwrap();
    bad[45] ^= 1;
    let bad = f.file("corrupt.rbin", bad);
    let failed = report(
        cli()
            .arg("--workspace")
            .arg(&ws)
            .arg("ir-drop")
            .arg("--tech")
            .arg(tech())
            .arg("--power-rbin")
            .arg(bad),
        false,
    );
    assert_eq!(failed["error"]["code"], "INVALID_POWER_TABLE");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("checksum")
    );
}

#[test]
fn disconnected_mesh_has_diagnostics_and_empty_overlay() {
    let f = Scratch::new();
    let mesh = f.json(
        "mesh.json",
        json!({
            "schema":"rustroad.pdn-mesh.v1","dbu_per_micron":1000,
            "segments":[
                {"layer":"Metal1","start":[-1000,0],"end":[0,0],"width_dbu":100},
                {"layer":"Metal1","start":[1000,2000],"end":[2000,2000],"width_dbu":100}
            ]
        }),
    );
    let vsrc = f.file("vsrc.loc", "# x y layer\n-1 0 Metal1\n");
    let overlay_path = f.0.join("open.json");
    let failed = report(
        cli()
            .arg("ir-drop")
            .arg("--mesh")
            .arg(mesh)
            .arg("--tech")
            .arg(tech())
            .arg("--vsrc")
            .arg(vsrc)
            .args(["--vdd", "1.2", "--uniform-power-w", "0.001"])
            .arg("--out-overlay")
            .arg(&overlay_path),
        false,
    );
    assert_eq!(failed["error"]["code"], "PDN_DISCONNECTED");
    assert_eq!(
        failed["power_grid_violations"][0]["at_dbu"],
        json!([1000, 2000])
    );
    assert!(failed["metrics"]["ir__drop__worst_v"].is_null());
    let overlay: Value = serde_json::from_slice(&fs::read(overlay_path).unwrap()).unwrap();
    assert_eq!(overlay["heatmap"]["tiles"], json!([]));
    assert_eq!(overlay["markers"][0]["category"], "pdn_open");
}

#[test]
fn vss_package_bounce_and_transient_threshold() {
    let f = Scratch::new();
    let mesh = f.json(
        "mesh.json",
        json!({
            "schema":"rustroad.pdn-mesh.v1","net":"VSS","dbu_per_micron":1000,
            "segments":[{"layer":"Metal1","start":[0,0],"end":[4000,0],"width_dbu":1000}],
            "instances":[{"name":"gate","bbox_dbu":[3900,-100,4100,100],"pins":[
                {"name":"VSS","taps":[{"layer":"Metal1","at_dbu":[4000,0]}]}
            ]}]
        }),
    );
    let vsrc = f.json(
        "vsrc.json",
        json!({"schema":"rustroad.vsrc.v1","pads":[
            {"layer":"Metal1","at_dbu":[0,0],"r_pkg_ohm":0.5}
        ]}),
    );
    let power = f.json("power.json", json!({"gate":0.001}));
    let wave = f.json("wave.json", json!({
        "dt_ps":1,"steps":2,"pulses":[{"bbox_dbu":[3900,-100,4100,100],"start_step":0,"end_step":1,"current_a":0.001}]
    }));
    let failed = report(
        cli()
            .arg("ir-drop")
            .arg("--mesh")
            .arg(mesh)
            .arg("--tech")
            .arg(tech())
            .arg("--vsrc")
            .arg(vsrc)
            .arg("--power-json")
            .arg(power)
            .arg("--transient")
            .arg(wave)
            .args([
                "--vdd",
                "1.0",
                "--net",
                "VSS",
                "--solver",
                "pcg",
                "--ir-drop-limit-pct",
                "0.15",
            ]),
        false,
    );
    assert_eq!(failed["error"]["code"], "IR_DROP_LIMIT_EXCEEDED");
    assert_eq!(failed["solver"], "pcg");
    let static_worst = failed["metrics"]["ir__drop__worst_v"].as_f64().unwrap();
    assert!((static_worst - 0.00094).abs() < 1e-14);
    let peak = failed["transient"]["peak_drop_v"].as_f64().unwrap();
    assert!((peak - 2.0 * static_worst).abs() < 1e-14);
    assert_eq!(failed["transient"]["factorizations"], 1);
    assert_eq!(failed["transient"]["hotspot_dbu"], json!([4000, 0]));
    assert_eq!(failed["em_violations"][0]["kind"], "metal");
}

#[test]
#[cfg(target_os = "macos")]
fn ir_drop_cli_supports_builtin_pdk_format_json_and_metal_device() {
    let f = Scratch::new();
    let mesh = f.json(
        "mesh.json",
        json!({
            "schema":"rustroad.pdn-mesh.v1","net":"VDD","dbu_per_micron":1000,
            "segments":[
                {"layer":"Metal1","start":[0,0],"end":[4000,0],"width_dbu":1000},
                {"layer":"Metal1","start":[0,2000],"end":[4000,2000],"width_dbu":1000},
                {"layer":"Metal2","start":[0,0],"end":[0,2000],"width_dbu":1000},
                {"layer":"Metal2","start":[4000,0],"end":[4000,2000],"width_dbu":1000}
            ],
            "vias":[
                {"lower":"Metal1","upper":"Metal2","cut":"Via1","at_dbu":[0,0],"cuts":1},
                {"lower":"Metal1","upper":"Metal2","cut":"Via1","at_dbu":[4000,0],"cuts":1},
                {"lower":"Metal1","upper":"Metal2","cut":"Via1","at_dbu":[0,2000],"cuts":1},
                {"lower":"Metal1","upper":"Metal2","cut":"Via1","at_dbu":[4000,2000],"cuts":1}
            ],
            "pads":[{"layer":"Metal2","at_dbu":[0,0]}]
        }),
    );
    let out = output(
        cli()
            .args(["--device", "metal", "--format", "json", "-v", "ir-drop"])
            .arg("--mesh")
            .arg(&mesh)
            .args([
                "--pdk",
                "sg13g2",
                "--vdd",
                "1.2",
                "--uniform-power-w",
                "0.002",
            ]),
        true,
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["solver"], "pcg");
    assert_eq!(json["linear_backend"], "metal-pcg");
    assert_eq!(json["device"]["selected"], "metal");
    assert!(json["metrics"]["ir__drop__worst_v"].as_f64().unwrap() > 0.0);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("device=metal"), "stderr: {stderr}");
}
