// SPDX-License-Identifier: Apache-2.0
use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use rustroad_formats::verilog::{self, Assign, Direction, Expr, Port};
use rustroad_workspace::resize::{self, Changes};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy)]
enum Process {
    Ihp,
    Sky,
    Gf,
}

struct Pdk {
    name: &'static str,
    site: &'static str,
    step: [i64; 2],
    library: [PathBuf; 3],
    tech: PathBuf,
    cells: PathBuf,
    buf: String,
    buf_pins: [&'static str; 2],
    nand: String,
    nand_pins: [&'static str; 3],
    ff: String,
    reset: bool,
}

fn dirs(path: impl AsRef<Path>) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
}

fn pdk(process: Process) -> Option<Pdk> {
    let root = std::env::var_os("RUSTROAD_TEST_PDK_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join("pdks")))?;
    let (tag, name, cell, site, step, corners, buf_pins, nand_pins, flop) = match process {
        Process::Ihp => (
            "ihp-open-pdk",
            "IHP SG13G2",
            "sg13g2_stdcell",
            "CoreSite",
            [480, 3780],
            ["typ_1p20V_25C", "slow_1p08V_125C", "fast_1p32V_m40C"],
            ["A", "X"],
            ["A", "B", "Y"],
            "dfrbpq_1",
        ),
        Process::Sky => (
            "sky130",
            "SKY130A",
            "sky130_fd_sc_hd",
            "unithd",
            [460, 2720],
            ["tt_025C_1v80", "ss_100C_1v60", "ff_n40C_1v95"],
            ["A", "X"],
            ["A", "B", "Y"],
            "dfxtp_1",
        ),
        Process::Gf => (
            "gf180mcu",
            "GF180MCU D",
            "gf180mcu_fd_sc_mcu7t5v0",
            "GF018hv5v_mcu_sc7",
            [560, 3920],
            ["tt_025C_3v30", "ss_125C_3v00", "ff_n40C_3v60"],
            ["I", "Z"],
            ["A1", "A2", "ZN"],
            "dffq_1",
        ),
    };
    let ihp = matches!(process, Process::Ihp);
    let mut candidates: Vec<_> = dirs(root.join(tag))
        .flat_map(|d| {
            let paths = match process {
                Process::Ihp => vec![d.join("root/ihp-sg13g2/libs.ref")],
                Process::Sky => dirs(d.join("root/ciel/sky130/versions"))
                    .map(|v| v.join("sky130A/libs.ref"))
                    .collect(),
                Process::Gf => vec![d.join("root/share/pdk/gf180mcuD/libs.ref")],
            };
            paths.into_iter().map(move |d| d.join(cell))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().find_map(|dir| {
        let library = corners.map(|s| {
            dir.join(if ihp {
                format!("lib/{cell}_{s}.lib")
            } else {
                format!("lib/{cell}__{s}.lib")
            })
        });
        let cells = dir.join(format!("lef/{cell}.lef"));
        let tech = dir.join(if ihp {
            "lef/sg13g2_tech.lef".into()
        } else {
            format!("techlef/{cell}__nom.tlef")
        });
        let master = |n: &str| {
            if ihp {
                format!("sg13g2_{n}")
            } else {
                format!("{cell}__{n}")
            }
        };
        (cells.is_file() && tech.is_file() && library.iter().all(|l| l.is_file())).then(|| Pdk {
            name,
            site,
            step,
            library,
            tech,
            cells,
            buf: master("buf_1"),
            buf_pins,
            nand: master("nand2_1"),
            nand_pins,
            ff: master(flop),
            reset: ihp,
        })
    })
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.work/resize-tests");
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!("{}-{tag}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, data).unwrap();
        file
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("retained failing resize fixture at {}", self.0.display());
        } else {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

fn cli(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustroad"));
    cmd.arg("--workspace").arg(workspace);
    cmd
}

fn execute(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{cmd:?}\n{both}");
    both
}

fn tool(name: &str) -> Option<PathBuf> {
    let bin = std::env::var_os("RUSTROAD_TEST_ORACLE_BIN")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join("bin")));
    bin.map(|p| p.join(name))
        .filter(|p| p.is_file())
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|p| p.join(name))
                .find(|p| p.is_file())
        })
}

fn mapped_datapath(pdk: &Pdk) -> String {
    let reg = |name: &str, d: &str, q: &str| {
        let reset = if pdk.reset { ", .RESET_B(reset_b)" } else { "" };
        format!("{} {name} (.CLK(clk), .D({d}), .Q({q}){reset});\n", pdk.ff)
    };
    let buf = |name: &str, a: &str, y: &str| {
        let [input, output] = pdk.buf_pins;
        format!("{} {name} (.{input}({a}), .{output}({y}));\n", pdk.buf)
    };
    let nand = |name: &str, a: &str, b: &str, y: &str| {
        let [p, q, output] = pdk.nand_pins;
        format!(
            "{} {name} (.{p}({a}), .{q}({b}), .{output}({y}));\n",
            pdk.nand
        )
    };
    let mut v = "module chip(input clk, input d, input g, input fast, input reset_b, output y, output h, output [7:0] taps);\nwire qa, stem, mid0, mid1, mid2, ds;\n".to_owned();
    v.push_str(&reg("launch", "d", "qa"));
    v.push_str(&nand("u_weak", "qa", "g", "stem"));
    v.push_str(&nand("comb", "stem", "d", "mid0"));
    v.push_str(&buf("u_first", "mid0", "mid1"));
    v.push_str(&buf("second", "mid1", "mid2"));
    v.push_str(&buf("third", "mid2", "ds"));
    v.push_str(&reg("capture", "ds", "y"));
    v.push_str(&reg("quick", "fast", "h"));
    for i in 0..8 {
        v.push_str(&buf(&format!("b{i}"), "stem", &format!("taps[{i}]")));
    }
    v.push_str("endmodule\n");
    v
}

fn import_and_place(
    scratch: &Scratch,
    pdk: &Pdk,
    suffix: &str,
    verilog: String,
    config: Option<&Path>,
) -> PathBuf {
    import_with_classes(scratch, pdk, suffix, verilog, config, json!({}))
}

fn import_with_classes(
    scratch: &Scratch,
    pdk: &Pdk,
    suffix: &str,
    verilog: String,
    config: Option<&Path>,
    classes: Value,
) -> PathBuf {
    let workspace = scratch.0.join(format!("ws-{suffix}"));
    let netlist = scratch.file("chip.v", verilog);
    let [step, height] = pdk.step;
    let floor = scratch.file("floorplan.json", json!({
        "name":"chip", "units_per_micron":1000, "net_classes":classes,
        "die_area": {"lx":-10000,"ly":-10000,"ux":204*step+10000,"uy":10*height+10000},
        "core_area": {"lx":2*step,"ly":height,"ux":202*step,"uy":9*height},
        "site":{"name":pdk.site,"width":step,"height":height},
        "rows": (1..=8).map(|row| json!({"x_start":2*step,"x_end":202*step,"y":row*height})).collect::<Vec<_>>(),
    }).to_string());
    let mut import = cli(&workspace);
    import
        .args(["import-pdk", "--base-rev", "rev0", "--tech-lef"])
        .arg(&pdk.tech)
        .arg("--cell-lef")
        .arg(&pdk.cells)
        .arg("--netlist")
        .arg(netlist)
        .arg("--floorplan")
        .arg(floor);
    if let Some(config) = config {
        import.arg("--physical-config").arg(config);
    }
    execute(&mut import);
    execute(cli(&workspace).args(["place", "--base-rev", "rev1"]));
    workspace
}

fn placed(scratch: &Scratch, pdk: &Pdk, suffix: &str) -> PathBuf {
    let workspace = import_and_place(scratch, pdk, suffix, mapped_datapath(pdk), None);
    let [step, height] = pdk.step;
    let limits = Limits::default();
    let base = resize::read_base(&workspace, "rev2", &limits).unwrap();
    let phy = base.metadata().physical.as_ref().unwrap();
    let mut positions: BTreeMap<_, _> = base
        .metadata()
        .design
        .cells
        .iter()
        .zip(base.records())
        .map(|(c, p)| (c.name.clone(), [p.x, p.y]))
        .collect();
    // Load groups straddle a long trunk and occupy separate rows.
    for i in 0..8 {
        positions.insert(
            format!("b{i}"),
            [step * (90 + (i % 4) * 20), height * (3 + i / 4)],
        );
    }
    positions.insert("capture".to_owned(), [step * 147, height * 6]);
    let changes = Changes {
        netlist: phy.netlist.clone(),
        positions,
        masters: resize::read_catalog(&base, &Default::default(), false)
            .unwrap()
            .masters,
        clock_leaf_masters: BTreeMap::new(),
        port_buffer_masters: BTreeMap::new(),
    };
    drop(base);
    let next = resize::commit(
        &workspace,
        "rev2",
        Some(changes),
        &limits,
        &ConnectivityLimits::default(),
    )
    .unwrap();
    assert_eq!(next.revision, "rev3");
    workspace
}

fn timing_sdc(scratch: &Scratch, period: f64, fast_min: f64) -> PathBuf {
    scratch.file(
        "timing.sdc",
        format!(
            "create_clock -name core -period {period:.12} [get_ports clk]\n\
        set_input_delay -clock core -max 0.02 [get_ports {{d g fast}}]\n\
        set_input_delay -clock core -min 0.20 [get_ports {{d g}}]\n\
        set_input_delay -clock core -min {fast_min:.12} [get_ports fast]\n\
        set_input_transition 0.025 [get_ports {{d g fast}}]\n\
        set_case_analysis 1 [get_ports reset_b]\n\
        set_max_fanout 5 [current_design]\n"
        ),
    )
}

#[derive(Clone, Copy, Debug)]
struct Sta {
    setup: f64,
    hold: f64,
    hold_violations: u32,
    drv: [u32; 3],
}
impl Sta {
    fn fmax_mhz(self, period: f64) -> f64 {
        1000.0 / (period - self.setup)
    }
}

fn opensta(tool: &Path, scratch: &Scratch, library: &Path, netlist: &Path, sdc: &Path) -> Sta {
    let script = scratch.file("opensta.tcl", format!(r#"
read_liberty {{{}}}
read_verilog {{{}}}
link_design chip
read_sdc {{{}}}
puts "RESIZE [sta::format_time [sta::worst_slack_cmd max] 9] [sta::format_time [sta::worst_slack_cmd min] 9] [sta::endpoint_violation_count min] [sta::max_slew_violation_count] [sta::max_capacitance_violation_count] [sta::max_fanout_violation_count]"
exit
"#, library.display(), netlist.display(), sdc.display()));
    let output = execute(
        Command::new(tool)
            .args(["-no_init", "-no_splash", "-exit"])
            .arg(script),
    );
    assert!(
        !output.lines().any(|l| l.trim_start().starts_with("Error")),
        "{output}"
    );
    let line = output
        .lines()
        .find_map(|l| l.strip_prefix("RESIZE "))
        .unwrap_or_else(|| panic!("{output}"));
    let fields: Vec<_> = line.split_whitespace().collect();
    Sta {
        setup: fields[0].parse().unwrap(),
        hold: fields[1].parse().unwrap(),
        hold_violations: fields[2].parse().unwrap(),
        drv: [fields[3], fields[4], fields[5]].map(|x| x.parse().unwrap()),
    }
}

fn resize_cmd(workspace: &Path, pdk: &Pdk, sdc: &Path, base: &str) -> Command {
    let mut cmd = cli(workspace);
    cmd.args([
        "resize",
        "--base-rev",
        base,
        "--wire-r-per-um",
        "0.2",
        "--wire-c-per-um",
        "0.000002",
        "--repair-drv",
        "--repair-setup",
        "--repair-hold",
        "--recover-area",
        "--useful-skew",
        "--json",
    ]);
    for (n, l) in ["tt", "ss", "ff"].into_iter().zip(&pdk.library) {
        cmd.arg("--lib").arg(format!("{n}={}", l.display()));
    }
    cmd.arg("--sdc").arg(sdc);
    cmd
}

fn verify_placement(def: &str, workspace: &Path) {
    let snapshot = rustroad_workspace::read(workspace, &Limits::default()).unwrap();
    let design = &snapshot.metadata().design;
    let masters: BTreeMap<_, _> = design
        .cells
        .iter()
        .map(|c| (c.master.as_str(), [c.width, c.height]))
        .collect();
    let mut boxes: Vec<[i64; 4]> = Vec::new();
    let mut components = false;
    for line in def.lines() {
        if line.starts_with("COMPONENTS ") {
            components = true;
        } else if line == "END COMPONENTS" {
            break;
        } else if components && line.starts_with("- ") {
            let fields: Vec<_> = line.split_whitespace().collect();
            assert_eq!(fields[4], "PLACED", "{line}");
            let x: i64 = fields[6].parse().unwrap();
            let y: i64 = fields[7].parse().unwrap();
            let [w, h] = masters[fields[2]];
            assert!(design.rows.iter().any(|r| r.y == y
                && r.x_start <= x
                && x + w <= r.x_end
                && (x - r.x_start) % design.site.width == 0));
            let die = design.die_area;
            assert!(die.lx <= x && die.ly <= y && x + w <= die.ux && y + h <= die.uy);
            assert!(
                boxes
                    .iter()
                    .all(|&[a, b, c, d]| x + w <= a || c <= x || y + h <= b || d <= y)
            );
            boxes.push([x, y, x + w, y + h]);
        }
    }
    assert_eq!(boxes.len(), design.cells.len());
}

fn cut_state(pdk: &Pdk, path: &Path) -> Vec<u8> {
    let mut netlist =
        verilog::parse_verilog(&fs::read_to_string(path).unwrap(), &Default::default()).unwrap();
    let mut state_ports = Vec::new();
    for inst in &netlist.instances {
        if inst.cell == pdk.ff {
            for pin in &inst.connections {
                let name = format!("cut_{}_{}", inst.name, pin.pin);
                let tap = Expr::Ident(name.clone());
                let (direction, lhs, rhs) = if pin.pin == "Q" {
                    (Direction::Input, pin.signal.clone(), tap)
                } else {
                    (Direction::Output, tap, pin.signal.clone())
                };
                state_ports.push(Port {
                    name,
                    range: None,
                    direction,
                });
                netlist.assigns.push(Assign { lhs, rhs });
            }
        }
    }
    assert_eq!(state_ports.len(), if pdk.reset { 12 } else { 9 });
    state_ports.sort_by(|a, b| a.name.cmp(&b.name));
    netlist.ports.extend(state_ports);
    netlist.instances.retain(|i| i.cell != pdk.ff);
    let mut bytes = Vec::new();
    verilog::write_verilog(&netlist, &mut bytes).unwrap();
    bytes
}

fn cec(yosys: &Path, abc: &Path, pdk: &Pdk, scratch: &Scratch, netlists: [&Path; 2]) {
    let mut images = Vec::new();
    for (i, netlist) in netlists.into_iter().enumerate() {
        let cut = scratch.file(&format!("cut{i}.v"), cut_state(pdk, netlist));
        let image = scratch.0.join(format!("cut{i}.aig"));
        let commands = format!(
            "read_liberty -ignore_miss_func -ignore_miss_dir -ignore_miss_data_latch \"{}\"\nread_verilog \"{}\"\nhierarchy -check -top chip\nflatten\nopt\ncheck -assert\naigmap\nwrite_aiger -symbols \"{}\"\n",
            pdk.library[0].display(),
            cut.display(),
            image.display()
        );
        execute(
            Command::new(yosys)
                .arg("-Q")
                .arg("-s")
                .arg(scratch.file("cec.ys", commands)),
        );
        images.push(image);
    }
    let proof = execute(
        Command::new(abc)
            .current_dir(&scratch.0)
            .arg("-c")
            .arg(format!(
                "&cec {} {}",
                images[0].display(),
                images[1].display()
            )),
    );
    assert!(proof.contains("Networks are equivalent"), "{proof}");
    eprintln!("{} ABC &cec proven", pdk.name);
}

fn closure(process: Process, tag: &str, deterministic: bool) {
    let (Some(pdk), Some(sta), Some(yosys), Some(abc)) =
        (pdk(process), tool("sta"), tool("yosys"), tool("abc"))
    else {
        eprintln!(
            "{tag}: local PDK or OpenSTA/Yosys/ABC unavailable, skipping external oracle test"
        );
        return;
    };
    let scratch = Scratch::new(tag);
    let workspace = placed(&scratch, &pdk, "original");
    let before = scratch.file("before.v", execute(cli(&workspace).arg("export-verilog")));
    let original_def = execute(cli(&workspace).arg("export-def"));
    verify_placement(&original_def, &workspace);
    let relaxed = timing_sdc(&scratch, 30.0, 0.0);
    let calibration = pdk
        .library
        .each_ref()
        .map(|lib| opensta(&sta, &scratch, lib, &before, &relaxed));
    let period = 0.95 * (30.0 - calibration[1].setup);
    let fast_min = -0.08 - calibration.iter().map(|m| m.hold).reduce(f64::min).unwrap();
    let sdc = timing_sdc(&scratch, period, fast_min);
    let before_sta = pdk
        .library
        .each_ref()
        .map(|lib| opensta(&sta, &scratch, lib, &before, &sdc));
    let report: Value =
        serde_json::from_str(&execute(&mut resize_cmd(&workspace, &pdk, &sdc, "rev3"))).unwrap();
    assert_eq!(report["schema"], "rusteda.v1");
    assert_eq!(report["new_rev"], "rev4");
    assert!(
        report["transforms"]["buffers_inserted"].as_u64().unwrap() >= 2,
        "{report}"
    );
    assert!(
        report["transforms"]["hold_buffers"].as_u64().unwrap() >= 1,
        "{report}"
    );
    for c in report["after"].as_array().unwrap() {
        assert_eq!(c["setup_violations"], 0, "{report}");
        assert_eq!(c["hold_violations"], 0, "{report}");
        assert_eq!(c["drvs"], json!({"slew":0,"cap":0,"fanout":0}), "{report}");
    }
    let after_verilog = execute(cli(&workspace).arg("export-verilog"));
    let after = scratch.file("after.v", &after_verilog);
    let def = execute(cli(&workspace).arg("export-def"));
    verify_placement(&def, &workspace);
    for (index, lib) in pdk.library.iter().enumerate() {
        let a = before_sta[index];
        let b = opensta(&sta, &scratch, lib, &after, &sdc);
        eprintln!(
            "{} {} WNS {:.6} -> {:.6} ns, Fmax {:.2} -> {:.2} MHz, hold {:.6} -> {:.6} ns ({} -> {}), DRV {:?} -> {:?}",
            pdk.name,
            ["TT", "SS", "FF"][index],
            a.setup,
            b.setup,
            a.fmax_mhz(period),
            b.fmax_mhz(period),
            a.hold,
            b.hold,
            a.hold_violations,
            b.hold_violations,
            a.drv,
            b.drv
        );
        assert!(a.hold_violations > 0 && a.drv[2] > 0);
        assert!(b.hold >= 0.0 && b.hold_violations == 0 && b.drv == [0; 3]);
        if index == 1 {
            assert!(a.setup < 0.0 && b.setup >= 0.0);
            assert!(b.fmax_mhz(period) / a.fmax_mhz(period) >= 1.05);
        }
    }
    cec(&yosys, &abc, &pdk, &scratch, [&before, &after]);

    let stale = resize_cmd(&workspace, &pdk, &sdc, "rev3").output().unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("REVISION_CONFLICT"));
    assert_eq!(
        fs::read_to_string(workspace.join("HEAD")).unwrap().trim(),
        "rev4"
    );

    if deterministic {
        let duplicate = placed(&scratch, &pdk, "repeat");
        let rerun: Value =
            serde_json::from_str(&execute(&mut resize_cmd(&duplicate, &pdk, &sdc, "rev3")))
                .unwrap();
        let stable = |mut v: Value| {
            assert!(v.as_object_mut().unwrap().remove("wall_ms").is_some());
            v
        };
        assert_eq!(stable(report.clone()), stable(rerun));
        let refreshed: Value =
            serde_json::from_str(&execute(&mut resize_cmd(&duplicate, &pdk, &sdc, "rev4")))
                .unwrap();
        assert_eq!(report["after"], refreshed["before"]);
        assert_eq!(
            after_verilog,
            execute(cli(&duplicate).arg("export-verilog"))
        );
        assert_eq!(def, execute(cli(&duplicate).arg("export-def")));
    }
}

#[test]
fn ihp_sg13g2_tight_clock_closes_and_is_deterministic() {
    closure(Process::Ihp, "ihp", true);
}

#[test]
fn sky130a_tight_clock_closes() {
    closure(Process::Sky, "sky", false);
}

#[test]
fn gf180mcud_tight_clock_closes() {
    closure(Process::Gf, "gf", false);
}

#[test]
fn drv_only_repairs_coupled_wire_before_timing_optimization() {
    let Some(pdk) = pdk(Process::Sky) else {
        eprintln!("SKY130A unavailable, skipping long-wire fixture");
        return;
    };
    let scratch = Scratch::new("long_wire");
    let constraints = fs::read_to_string(timing_sdc(&scratch, 10., 0.)).unwrap();
    let sdc = scratch.file(
        "wire.sdc",
        constraints.replace("set_max_fanout 5", "set_max_fanout 16"),
    );
    let run = |rate: &str| {
        let ws = placed(&scratch, &pdk, rate);
        let text = execute(
            cli(&ws)
                .args([
                    "resize",
                    "--base-rev",
                    "rev3",
                    "--repair-drv",
                    "--max-iterations",
                    "1",
                    "--long-wire-cap-ff-per-um",
                    rate,
                    "--wire-r-per-um",
                    "0.2",
                    "--wire-c-per-um",
                    "0.000002",
                    "--json",
                    "--lib",
                ])
                .arg(format!("tt={}", pdk.library[0].display()))
                .arg("--sdc")
                .arg(&sdc),
        );
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let low = run("0.01");
    let high = run("3.0");
    assert_eq!(low["before"], high["before"]);
    assert_ne!(low["transforms"], high["transforms"]);
    assert_eq!(high["transforms"]["hold_buffers"], 0);
}

#[test]
fn abandoned_resize_releases_writer_lock_without_publishing() {
    let Some(pdk) = pdk(Process::Ihp) else {
        eprintln!("IHP unavailable, skipping resize lock fixture");
        return;
    };
    let scratch = Scratch::new("resize-lock");
    let workspace = import_and_place(&scratch, &pdk, "lock", mapped_datapath(&pdk), None);
    let limits = Limits::default();
    let original = fs::read(workspace.join("HEAD")).unwrap();
    let probe = fs::File::open(workspace.join("workspace.lock")).unwrap();
    let session = resize::ResizeSession::begin(&workspace, "rev2", &limits).unwrap();
    assert!(matches!(
        probe.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(session);
    probe.try_lock_shared().unwrap();
    drop(probe);
    assert_eq!(fs::read(workspace.join("HEAD")).unwrap(), original);
    assert!(!workspace.join("revisions/rev3").exists());
    assert!(resize::ResizeSession::begin(&workspace, "rev1", &limits).is_err());
    resize::read_base(&workspace, "rev2", &limits).unwrap();
}

#[test]
fn post_resize_detail_retimes_the_published_placement() {
    let Some(pdk) = pdk(Process::Sky) else {
        eprintln!("SKY130A unavailable, skipping detailed resize fixture");
        return;
    };
    let scratch = Scratch::new("detail");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pdk");
    let mut config: Value =
        serde_json::from_slice(&fs::read(fixtures.join("sky130-power-io.json")).unwrap()).unwrap();
    config["placer"] = json!({"detailed_passes":0});
    let config = scratch.file("detail.json", config.to_string());
    let mut rtl = format!(
        "module chip(input a,output [7:0] y);\nwire n;\n{} drv (.A(a),.X(n));\n",
        pdk.buf
    );
    for i in 0..8 {
        rtl.push_str(&format!("{} u{i} (.A(n),.X(y[{i}]));\n", pdk.buf));
    }
    rtl.push_str("endmodule\n");
    let workspace = import_and_place(&scratch, &pdk, "detail", rtl, Some(&config));
    let sdc = scratch.file(
        "detail.sdc",
        concat!(
            "create_clock -name core -period 3\n",
            "set_input_delay -clock core 0.02 [get_ports a]\n",
            "set_output_delay -clock core 0.02 [get_ports y*]\n",
            "set_max_fanout 3 [current_design]\n",
        ),
    );
    let run = |rev: &str, passes: &str| {
        let out = execute(
            cli(&workspace)
                .args([
                    "resize",
                    "--base-rev",
                    rev,
                    "--repair-drv",
                    "--max-depth",
                    "2",
                    "--post-resize-detail-passes",
                    passes,
                    "--wire-r-per-um",
                    "0.2",
                    "--wire-c-per-um",
                    "0.000002",
                    "--json",
                    "--lib",
                ])
                .arg(format!("tt={}", pdk.library[0].display()))
                .arg("--sdc")
                .arg(&sdc),
        );
        serde_json::from_str::<Value>(&out).unwrap()
    };
    let report = run("rev2", "1");
    assert_eq!(report["post_detail_retimed"], true);
    assert!(report["transforms"]["buffers_inserted"].as_u64().unwrap() > 0);
    let refreshed = run("rev3", "0");
    assert_eq!(refreshed["post_detail_retimed"], false);
    assert_eq!(report["after"], refreshed["before"]);
}

#[test]
fn post_grt_uses_wire_geometry_and_rolls_back_density_failures() {
    let Some(pdk) = pdk(Process::Sky) else {
        eprintln!("SKY130A unavailable, skipping routed resizer test");
        return;
    };
    let scratch = Scratch::new("route");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pdk");
    let workspace = import_and_place(
        &scratch,
        &pdk,
        "route",
        format!(
            r#"
module chip(input a, output y);
wire n;
{buf} u0 (.A(a), .X(n));
{buf} u1 (.A(n), .X(y));
endmodule
"#,
            buf = pdk.buf
        ),
        Some(&fixtures.join("sky130-power-io.json")),
    );
    execute(
        cli(&workspace)
            .args(["route", "--scope", "all", "--base-rev", "rev2", "--config"])
            .arg(fixtures.join("sky130-routing.json")),
    );
    let original_def = execute(cli(&workspace).arg("export-def"));
    let original_v = execute(cli(&workspace).arg("export-verilog"));
    let sdc = scratch.file(
        "route.sdc",
        "create_clock -name core -period 3\n\
        set_input_delay -clock core 0.02 [get_ports a]\n\
        set_output_delay -min -0.5 -clock core [get_ports y]\n\
        set_output_delay -max 0.02 -clock core [get_ports y]\n",
    );
    let extra_lib = scratch.file(
        "extra.lib",
        "library (unused_macro) { time_unit : \"1ns\"; }",
    );
    let run = |rev: &str, density: &str| {
        let output = execute(
            cli(&workspace)
                .args([
                    "resize",
                    "--phase",
                    "post-grt",
                    "--base-rev",
                    rev,
                    "--repair-hold",
                    "--max-density-pct",
                    density,
                    "--json",
                    "--lib",
                ])
                .arg(format!("tt={}", pdk.library[0].display()))
                .arg("--lib")
                .arg(format!("tt={}", extra_lib.display()))
                .arg("--sdc")
                .arg(&sdc),
        );
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let blocked = run("rev3", "0.001");
    assert_eq!(blocked["routed_nets_used"], 3);
    assert!(blocked["legalization"]["rejected"].as_u64().unwrap() > 0);
    assert_eq!(blocked["before"], blocked["after"]);
    assert_eq!(blocked["routing_invalidated"], false);
    assert_eq!(execute(cli(&workspace).arg("export-verilog")), original_v);
    assert_eq!(execute(cli(&workspace).arg("export-def")), original_def);

    let repaired = run("rev4", "85");
    assert_eq!(repaired["routed_nets_used"], 3);
    assert!(repaired["transforms"]["hold_buffers"].as_u64().unwrap() > 0);
    assert_eq!(repaired["after"][0]["hold_violations"], 0);
    assert_eq!(repaired["routing_invalidated"], true);
    let def = execute(cli(&workspace).arg("export-def"));
    verify_placement(&def, &workspace);
}

#[test]
fn post_route_changes_only_equivalent_masters_and_preserves_wire_records() {
    let Some(mut pdk) = pdk(Process::Sky) else {
        eprintln!("SKY130A unavailable, skipping routed resizer test");
        return;
    };
    let scratch = Scratch::new("footprint");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pdk");
    // Make a synthetic cell library for this fixture only. Retain the real
    // Liberty drive curves and substitute an identical physical abstract.
    let mut cells = fs::read_to_string(&pdk.cells).unwrap();
    let strong = pdk.buf.replace("buf_1", "buf_4");
    let block = |name: &str| {
        let start = cells.find(&format!("MACRO {name}\n")).unwrap();
        let end = format!("END {name}\n");
        start..start + cells[start..].find(&end).unwrap() + end.len()
    };
    let copy = cells[block(&pdk.buf)].replace(&pdk.buf, &strong);
    cells.replace_range(block(&strong), &copy);
    pdk.cells = scratch.file("synthetic.lef", cells);
    let sdc=scratch.file("repair.sdc","create_clock -name core -period 1.5\nset_input_delay -clock core 0.02 [get_ports a]\nset_output_delay -clock core 0.02 [get_ports y]\nset_load 0.12 [get_ports y]\nset_max_transition 0.7 [current_design]\n");
    let mut expected = None;
    for t in ["1", "4", "12"] {
        let workspace = import_and_place(
            &scratch,
            &pdk,
            t,
            format!(
                "module chip(input a, output y); wire n; {buf} u0 (.A(a),.X(n)); {buf} u1 (.A(n),.X(y)); endmodule\n",
                buf = pdk.buf
            ),
            Some(&fixtures.join("sky130-power-io.json")),
        );
        execute(
            cli(&workspace)
                .args([
                    "--threads",
                    t,
                    "route",
                    "--scope",
                    "all",
                    "--base-rev",
                    "rev2",
                    "--config",
                ])
                .arg(fixtures.join("sky130-routing.json")),
        );
        let original = execute(cli(&workspace).arg("export-def"));
        let mut cmd = cli(&workspace);
        cmd.args([
            "--threads",
            t,
            "resize",
            "--phase",
            "post-route",
            "--base-rev",
            "rev3",
            "--sdc",
        ])
        .arg(&sdc)
        .arg("--json");
        for (corner, lib) in ["tt", "ss", "ff"].iter().zip(&pdk.library) {
            cmd.arg("--lib").arg(format!("{corner}={}", lib.display()));
        }
        let r: Value = serde_json::from_str(&execute(&mut cmd)).unwrap();
        assert_eq!(r["routed_nets_used"], 3, "{r}");
        assert_eq!(r["routing_invalidated"], false);
        assert!(r["transforms"]["upsized"].as_u64().unwrap() > 0, "{r}");
        assert_eq!(r["new_rev"], "rev4");
        assert_eq!(r["after"].as_array().unwrap().len(), 3);
        assert!(
            r["before"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["setup_violations"].as_u64().unwrap() > 0)
        );
        assert!(
            r["before"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["drvs"]["slew"].as_u64().unwrap() > 0)
        );
        for corner in r["after"].as_array().unwrap() {
            assert_eq!(corner["setup_violations"], 0);
            assert_eq!(corner["hold_violations"], 0);
            assert_eq!(corner["drvs"], json!({"slew":0,"cap":0,"fanout":0}));
        }
        for file in ["routing.rbin", "instances.rbin", "physical.rbin"] {
            let bytes =
                |rev: &str| fs::read(workspace.join("revisions").join(rev).join(file)).unwrap();
            assert!(bytes("rev3") == bytes("rev4"), "{file} changed");
        }
        let def = execute(cli(&workspace).arg("export-def"));
        let v = execute(cli(&workspace).arg("export-verilog"));
        assert!(def.contains(&strong) && v.contains(&strong));
        assert_eq!(def.replace(&strong, &pdk.buf), original);
        verify_placement(&def, &workspace);
        let sample = (def, v, r["after"].clone(), r["transforms"].clone());
        if let Some(first) = &expected {
            assert_eq!(first, &sample);
        }
        expected = Some(sample);
    }
}

#[test]
fn propagated_clock_leaf_resize_borrows_setup_with_hold_margin() {
    let Some(pdk) = pdk(Process::Ihp) else {
        eprintln!("IHP SG13G2 unavailable, skipping useful skew test");
        return;
    };
    let scratch = Scratch::new("skew");
    let workspace = import_and_place(
        &scratch,
        &pdk,
        "skew",
        r#"
module chip(input clk, input d, input g, input reset_b, output y);
wire cl, cc, qa, n, ds;
sg13g2_buf_1 launch_leaf (.A(clk), .X(cl));
sg13g2_buf_1 cap_leaf (.A(clk), .X(cc));
sg13g2_dfrbpq_1 launch (.CLK(cl), .D(d), .Q(qa), .RESET_B(reset_b));
sg13g2_nand2_1 cmb (.A(qa), .B(g), .Y(n));
sg13g2_buf_1 old (.A(n), .X(ds));
sg13g2_dfrbpq_1 capture (.CLK(cc), .D(ds), .Q(y), .RESET_B(reset_b));
endmodule
"#
        .to_owned(),
        None,
    );
    let sdc = scratch.file(
        "skew.sdc",
        "create_clock -name core -period 0.579 [get_ports clk]\n\
        set_propagated_clock [get_clocks core]\n\
        set_input_delay -clock core -max 0.02 [get_ports {d g}]\n\
        set_input_delay -clock core -min 0.20 [get_ports {d g}]\n\
        set_input_transition 0.025 [get_ports {d g}]\n\
        set_case_analysis 1 [get_ports reset_b]\n",
    );
    let mut cmd = cli(&workspace);
    cmd.args([
        "resize",
        "--phase",
        "post-cts",
        "--base-rev",
        "rev2",
        "--useful-skew",
        "--wire-r-per-um",
        "0.2",
        "--wire-c-per-um",
        "0.000002",
        "--json",
    ]);
    for (corner, path) in ["tt", "ss", "ff"].into_iter().zip(&pdk.library) {
        cmd.arg("--lib").arg(format!("{corner}={}", path.display()));
    }
    let report: Value = serde_json::from_str(&execute(cmd.arg("--sdc").arg(sdc))).unwrap();
    assert!(
        report["transforms"]["skew_adjusted"].as_u64().unwrap() > 0,
        "{report}"
    );
    assert!(
        report["before"][1]["wns_ns"].as_f64().unwrap() < 0.0,
        "{report}"
    );
    for c in report["after"].as_array().unwrap() {
        assert_eq!(c["setup_violations"], 0, "{report}");
        assert_eq!(c["hold_violations"], 0, "{report}");
        assert!(
            c["worst_hold_slack_ns"].as_f64().unwrap() > 0.05,
            "{report}"
        );
    }
    verify_placement(&execute(cli(&workspace).arg("export-def")), &workspace);
}

#[test]
fn resize_preserves_an_analog_inout_with_digital_endpoints() {
    let Some(pdk) = pdk(Process::Sky) else {
        eprintln!("SKY130A unavailable, skipping analog pad resizer test");
        return;
    };
    let scratch = Scratch::new("analog");
    let workspace = import_with_classes(
        &scratch,
        &pdk,
        "pad",
        format!(
            "module chip(input a, inout pad, output y);
        {buf} u0(.A(a),.X(pad)); {buf} u1(.A(pad),.X(y)); endmodule",
            buf = pdk.buf
        ),
        None,
        json!({"pad":"analog_signal"}),
    );
    let before = execute(cli(&workspace).arg("export-verilog"));
    let sdc = scratch.file("pad.sdc",
        "create_clock -name core -period 3\nset_input_delay -clock core 0.02 [get_ports a]\nset_output_delay -clock core -min -0.5 [get_ports y]\nset_max_fanout 1 [current_design]\n");
    let report: Value =
        serde_json::from_str(&execute(&mut resize_cmd(&workspace, &pdk, &sdc, "rev2"))).unwrap();
    assert_eq!(report["before"], report["after"]);
    assert_eq!(execute(cli(&workspace).arg("export-verilog")), before);
    assert!(
        execute(cli(&workspace).arg("export-def"))
            .lines()
            .any(|line| line.starts_with("- pad (") && line.contains("USE ANALOG"))
    );
}

#[test]
fn activity_rejects_malformed_rates_before_opening_a_workspace() {
    let scratch = Scratch::new("activity-invalid");
    for invalid in [
        "{}",
        "[]",
        r#"{"x": -0.5}"#,
        r#"{"x": 1e7}"#,
        r#"{"x": "1"}"#,
        r#"{"a b": 0.1}"#,
        r#"{"":0}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a":1} []"#,
    ] {
        let path = scratch.file("activity.json", invalid);
        let result = cli(&scratch.0.join("missing"))
            .args([
                "resize",
                "--base-rev",
                "rev2",
                "--lib",
                "tt=missing.lib",
                "--sdc",
                "missing.sdc",
                "--activity",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            message.contains("--activity") && message.contains("activity.json"),
            "{invalid} {message}"
        );
    }
}

#[test]
fn activity_swaps_only_equivalent_annotated_inputs() {
    let Some(pdk) = pdk(Process::Ihp) else {
        eprintln!("IHP unavailable, skipping measured pin load test");
        return;
    };
    let scratch = Scratch::new("activity");
    let rtl = format!(
        "module chip(input a,b,output y,z);\n{} u0 (.A(a),.B(b),.Y(y));\n{} u1 (.A(b),.B(a),.Y(z));\nendmodule\n",
        pdk.nand, pdk.nand
    );
    let sdc = scratch.file(
        "timing.sdc",
        concat!(
            "create_clock -name core -period 10\n",
            "set_input_delay -clock core 0.02 [get_ports {a b}]\n",
            "set_output_delay -clock core 0.02 [get_ports {y z}]\n",
            "set_input_transition 0.025 [get_ports {a b}]\n"
        ),
    );
    let run = |tag: &str, rates: Option<&str>| {
        let ws = import_and_place(&scratch, &pdk, tag, rtl.clone(), None);
        let mut cmd = resize_cmd(&ws, &pdk, &sdc, "rev2");
        if let Some(text) = rates {
            cmd.arg("--activity").arg(scratch.file("rates.json", text));
        }
        let report: Value = serde_json::from_str(&execute(&mut cmd)).unwrap();
        assert_eq!(report["transforms"]["slew_rollbacks"], 0);
        (report, execute(cli(&ws).arg("export-verilog")))
    };
    let (base, original) = run("default", None);
    assert!(base["transforms"].get("activity").is_none());
    let (partial, unchanged) = run("partial", Some(r#"{"a":1}"#));
    assert_eq!(partial["transforms"]["activity"]["swaps"], 0);
    assert_eq!(unchanged, original);
    let (full, swapped) = run("full", Some(r#"{"a":1.25,"b":0,"other[0]":1}"#));
    let activity = &full["transforms"]["activity"];
    assert_eq!(activity["supplied_names"], 3);
    assert_eq!(activity["matched_names"], 2);
    assert_eq!(activity["swaps"], 1, "{full}");
    assert_ne!(swapped, original);
    for corner in full["after"].as_array().unwrap() {
        assert_eq!(corner["setup_violations"], 0);
        assert_eq!(corner["hold_violations"], 0);
        assert_eq!(corner["drvs"], json!({"slew":0,"cap":0,"fanout":0}));
    }
}
