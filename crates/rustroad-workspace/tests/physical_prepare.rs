//! Self-authored integration fixture: four 1 x 2 um masters, three routing
//! layers, one cut layer/via and two rows. Input-buffer refusal tests use at
//! most 1,000 instances; other fixtures have fewer than 150.
//! Before implementation: source/AST/geometry/maps/exports total < 8 MiB per
//! test; two concurrent test workers stay < 16 MiB incremental fixture memory.
//! No PDK parse, path traversal, SAT problem or unbounded fixture generation.
//! Use repository CARGO_BUILD_JOBS=2/RUST_TEST_THREADS=2 and OS/time guards.
//! This tests workspace integration; real-PDK OpenDB/CEC remain separate gates.

use rustroad_core::connectivity::{ConnectivityLimits, PinOwner, PinUse};
use rustroad_core::{Limits, Orientation};
use rustroad_formats::verilog;
use rustroad_workspace::clock::{ClockClustering, ClockConfig};
use rustroad_workspace::pdk::{ImportSources, import_pdk_with_config};
use rustroad_workspace::physical::{PhysicalConfig, TapConfig, TieCell};
use rustroad_workspace::{Error, place, read};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const LOGIC: &str = "module chip(input a, output y, output h, output l);\n\
BUF b0 (.A(a), .Y(y)); BUF b1 (.A(1'b1), .Y(h)); BUF b2 (.A(1'b0), .Y(l));\n\
endmodule\n";

const TECHNOLOGY: &str = "VERSION 5.8 ;\n\
UNITS DATABASE MICRONS 1000 ; END UNITS\n\
MANUFACTURINGGRID 0.01 ;\n\
LAYER M1 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END M1\n\
LAYER V1 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V1\n\
LAYER M2 TYPE ROUTING ; DIRECTION VERTICAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END M2\n\
LAYER M3 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END M3\n\
SITE s CLASS CORE ; SYMMETRY X Y ; SIZE 1 BY 2 ; END s\n\
VIA V12 DEFAULT\n\
LAYER M1 ; RECT -0.05 -0.05 0.05 0.05 ;\n\
LAYER V1 ; RECT -0.03 -0.03 0.03 0.03 ;\n\
LAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ; END V12\n\
END LIBRARY\n";

fn library() -> String {
    let mut text = String::from("VERSION 5.8 ;\n");
    for name in ["BUF", "HI", "LO", "FILL"] {
        text.push_str(&format!(
            "MACRO {name}\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n"
        ));
        if name == "BUF" {
            text.push_str("PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n");
        }
        if name != "FILL" {
            text.push_str("PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n");
        }
        // Both rails straddle the cell boundary. FS therefore shares the top
        // power strip of its preceding N row without shorting ground.
        text.push_str("PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n");
        text.push_str("PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n");
        text.push_str(&format!("END {name}\n"));
    }
    text.push_str("END LIBRARY\n");
    text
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
        clock: None,
        placer: None,
        io_plan: None,
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    sources: ImportSources,
    config_path: PathBuf,
}
impl Fixture {
    fn new(logic: &str, configuration: &PhysicalConfig) -> Self {
        let parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.work/physical-tests");
        fs::create_dir_all(&parent).unwrap();
        let mut root = None;
        for _ in 0..128 {
            let candidate = parent.join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    root = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("fixture directory: {error}"),
            }
        }
        let root = root.expect("bounded fixture directory attempts exhausted");
        let sources = ImportSources {
            technology_lef: root.join("technology.lef"),
            cell_lef: root.join("cells.lef"),
            netlist: root.join("mapped.v"),
            floorplan: root.join("floorplan.json"),
        };
        fs::write(&sources.technology_lef, TECHNOLOGY).unwrap();
        fs::write(&sources.cell_lef, library()).unwrap();
        fs::write(&sources.netlist, logic).unwrap();
        let floorplan = serde_json::json!({
            "name":"chip", "units_per_micron":1000,
            "die_area":{"lx":0,"ly":0,"ux":20000,"uy":20000},
            "core_area":{"lx":5000,"ly":5000,"ux":15000,"uy":9000},
            "site":{"name":"s","width":1000,"height":2000},
            "rows":[{"x_start":5000,"x_end":15000,"y":5000,"orientation":"N"},
                     {"x_start":5000,"x_end":15000,"y":7000,"orientation":"N"}]
        });
        fs::write(&sources.floorplan, serde_json::to_vec(&floorplan).unwrap()).unwrap();
        let config_path = root.join("physical.json");
        fs::write(&config_path, serde_json::to_vec(configuration).unwrap()).unwrap();
        Self {
            workspace: root.join("workspace"),
            root,
            sources,
            config_path,
        }
    }
    fn import(&self) -> rustroad_workspace::Result<rustroad_workspace::Summary> {
        import_pdk_with_config(
            &self.workspace,
            "rev0",
            &self.sources,
            &limits(),
            &ConnectivityLimits::default(),
            Some(&self.config_path),
        )
    }
    fn head(&self) -> String {
        fs::read_to_string(self.workspace.join("HEAD")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn tapped_fixture() -> Fixture {
    let mut cfg = config();
    cfg.tap = Some(TapConfig {
        pattern: None,
        body_view: Default::default(),
        cell: "TAP".into(),
        max_gap: 3000,
        well_layer: "NW".into(),
        substrate_layer: "PW".into(),
    });
    let f = Fixture::new(LOGIC, &cfg);
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace(
            "END LIBRARY",
            "LAYER NW TYPE MASTERSLICE ; END NW\nLAYER PW TYPE MASTERSLICE ; END PW\nEND LIBRARY",
        ),
    )
    .unwrap();
    let tap = "MACRO TAP CLASS CORE WELLTAP ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\nPIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER NW ; RECT 0 1 1 2.1 ; LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\nPIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER PW ; RECT 0 -0.1 1 1 ; LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\nEND TAP\nEND LIBRARY";
    fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", tap)).unwrap();
    f
}

fn clock_fixture(max_buffers: usize) -> Fixture {
    let mut c = config();
    c.clock = Some(rustroad_workspace::clock::ClockConfig {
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
        max_buffers,
        max_work: 1000,
        level_cells: Vec::new(),
        level_fanout: Vec::new(),
        root_at_driver: false,
        clustering: Default::default(),
        regroup_prefixes: Vec::new(),
        seed_from_placement: false,
    });
    Fixture::new(
        "module chip(input a, output y, output h, output l); BUF b0(.A(a),.Y(y)); BUF b1(.A(a),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule",
        &c,
    )
}

fn mesh_fixture(cut_pitch: i64) -> Fixture {
    let mut cfg = config();
    cfg.strap_width = Some(400);
    cfg.strap_spacing = Some(400);
    cfg.supply_mesh = Some(
        serde_json::from_value(serde_json::json!({
            "rail_width":200, "vertical":{"pitch":2000,"offset":800},
            "horizontal":{"pitch":10000,"offset":7000}, "top_layer":"M4","top_via":"V24",
            "cut_pitches":[cut_pitch],"top_cut_pitch":200
        }))
        .unwrap(),
    );
    let f = Fixture::new(LOGIC, &cfg);
    let via="LAYER M4 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.2 ; SPACING 0.2 ; END M4
LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2
VIA V24 DEFAULT
LAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;
LAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;
LAYER M4 ; RECT -0.05 -0.05 0.05 0.05 ; END V24
END LIBRARY";
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace("END LIBRARY", via),
    )
    .unwrap();
    f
}

#[test]
fn mesh_round_trips_above_row_scaled_limits_and_exports_all_top_ports() {
    let f = mesh_fixture(200);
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(
        &f.workspace,
        &Limits {
            max_rows: 2,
            ..limits()
        },
    )
    .unwrap();
    let supply = &snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap()
        .supply;
    assert_eq!(supply.wires.len(), 3 + 10 + 2);
    assert_eq!(supply.vias.len(), 3 * 5 * 2 + 10 * 2);
    assert_eq!(supply.ports.len(), 10);
    assert!(
        supply
            .ports
            .iter()
            .all(|p| p.layer == "M4" && p.rect.lx >= 5000 && p.rect.ux <= 15000)
    );
    let mut bytes = Vec::new();
    snapshot.export_def(&mut bytes).unwrap();
    let def = String::from_utf8(bytes).unwrap();
    assert_eq!(def.matches("+ PORT + LAYER M4").count(), 10);
    assert_eq!(def.matches("+ SHAPE FOLLOWPIN").count(), 3);
    assert_eq!(def.matches("+ SHAPE STRIPE").count(), 12);
}

#[test]
fn mesh_straps_block_only_layers_with_interior_cell_metal() {
    // M2 stripes in this deliberately dense fixture occupy every site.
    // The usual M1-only cells still place. A signal pin on M2 cannot.
    for layer in ["M1", "M2"] {
        let f = mesh_fixture(200);
        let mut cfg: PhysicalConfig =
            serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
        cfg.placer = Some(Default::default());
        fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        fs::write(
            &f.sources.cell_lef,
            library().replace("LAYER M1 ; RECT 0.3", &format!("LAYER {layer} ; RECT 0.3")),
        )
        .unwrap();
        f.import().unwrap();
        let placed = place(&f.workspace, "rev1", &limits());
        if layer == "M1" {
            placed.unwrap();
        } else {
            let error = placed.unwrap_err();
            assert!(
                error.to_string().contains("no free row interval"),
                "{error}"
            );
            assert_eq!(f.head(), "rev1\n");
        }
    }
}

#[test]
fn illegal_cut_pitch_rejected_before_publication() {
    let f = mesh_fixture(100);
    f.import().unwrap();
    let e = place(&f.workspace, "rev1", &limits()).unwrap_err();
    assert!(e.to_string().contains("cut array"), "{e}");
    assert_eq!(f.head(), "rev1\n");
}

#[test]
fn in_core_stack_keeps_original_vias_and_enclosed_intermediate_metal() {
    // Three logic cells and two rows; <1 MiB including the workspace.
    let mut cfg = config();
    cfg.strap_layer = "M3".into();
    cfg.io_layer = "M2".into();
    cfg.rail_via_stack = vec!["V12".into(), "V23".into()];
    cfg.supply_left_inset = Some(1000);
    let f = Fixture::new(LOGIC, &cfg);
    let via = "LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\nVIA V23 DEFAULT\nLAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\nLAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\nEND LIBRARY";
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace("END LIBRARY", via),
    )
    .unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let supply = &snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap()
        .supply;
    assert!(supply.vias.iter().any(|v| v.name == "V12"));
    assert!(supply.vias.iter().any(|v| v.name == "V23"));
    assert_eq!(supply.vias.iter().map(|v| v.at[0]).min(), Some(9800));
    for v in &supply.vias {
        assert!(
            supply
                .wires
                .iter()
                .any(|w| w.layer == "M2" && w.polarity == v.polarity && {
                    let r = rustroad_core::supply::wire_bounds(w).unwrap();
                    r.lx <= v.at[0] - 50
                        && r.ly <= v.at[1] - 50
                        && r.ux >= v.at[0] + 50
                        && r.uy >= v.at[1] + 50
                }),
            "intermediate landing at {:?}",
            v.at
        );
    }
    let mut def = Vec::new();
    snapshot.export_def(&mut def).unwrap();
    let def = String::from_utf8(def).unwrap();
    for line in def.lines().filter(|line| line.ends_with(" V23")) {
        assert!(
            line.contains("+ ROUTED M2 0"),
            "higher via must start on its own lower layer: {line}"
        );
    }
}

#[test]
fn split_rail_stacks_above_the_last_full_row_land_on_a_spine() {
    // A fixed block on the upper row splits its rails above the last
    // full-width row. Every stack's strap pad must still sit on an
    // extended spine of its polarity, never beside one. <1 MiB per test.
    let mut cfg = config();
    cfg.macro_supply = Some(rustroad_workspace::macro_supply::Config {
        collection_layer: "M3".into(),
        pin_layer: "M2".into(),
        pin_via: "V23".into(),
        via_stack: vec!["V23".into()],
        wire_width: 200,
        wire_spacing: None,
        nearest_spine: false,
        connect_all_ports: false,
    });
    let f = Fixture::new(
        "module chip(input a, output y, output h, output l);\n\
         BUF b0 (.A(a), .Y(y)); BUF b1 (.A(1'b1), .Y(h)); BUF b2 (.A(1'b0), .Y(l));\n\
         RAM m0 (.D(a));\nendmodule\n",
        &cfg,
    );
    let via = "LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\nVIA V23 DEFAULT\nLAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\nLAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\nEND LIBRARY";
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace("END LIBRARY", via),
    )
    .unwrap();
    let ram = "MACRO RAM\nCLASS BLOCK ; ORIGIN 0 0 ; SIZE 2 BY 2 ; SYMMETRY X Y ;\n\
PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 0.9 0.9 1.1 1.1 ; END END D\n\
PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M2 ; RECT 0.2 1.5 1.8 1.8 ; END END VDD\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M2 ; RECT 0.2 0.2 1.8 0.5 ; END END VSS\n\
OBS LAYER M1 ; RECT 0 0 2 2 ; END\nEND RAM\nEND LIBRARY";
    fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", ram)).unwrap();
    let mut floorplan: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.sources.floorplan).unwrap()).unwrap();
    floorplan["macro_placements"] =
        serde_json::json!({"m0": {"x": 9000, "y": 7000, "orientation": "N", "halo": 0}});
    fs::write(
        &f.sources.floorplan,
        serde_json::to_vec(&floorplan).unwrap(),
    )
    .unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let supply = &snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap()
        .supply;
    let spines: Vec<_> = supply
        .wires
        .iter()
        .filter(|w| w.layer == "M2" && w.start[0] == w.end[0])
        .collect();
    assert!(spines.len() >= 4, "primary and channel spines: {spines:?}");
    let rail_stacks: Vec<_> = supply.vias.iter().filter(|v| v.name == "V12").collect();
    assert!(
        rail_stacks.iter().any(|v| v.at[1] >= 8900),
        "the split upper rail has its own stack: {rail_stacks:?}"
    );
    for v in rail_stacks {
        assert!(
            spines.iter().any(|w| w.polarity == v.polarity && {
                let r = rustroad_core::supply::wire_bounds(w).unwrap();
                r.lx <= v.at[0] - 50
                    && r.ly <= v.at[1] - 50
                    && r.ux >= v.at[0] + 50
                    && r.uy >= v.at[1] + 50
            }),
            "strap pad at {:?} lies beside every {:?} spine",
            v.at,
            v.polarity
        );
    }
}

/// A macro whose supply pins have the given M2 port rectangles (micron text),
/// placed above the rows of the two-row fixture.
fn macro_supply_fixture(vdd_ports: &[&str], vss_ports: &[&str]) -> Fixture {
    let mut cfg = config();
    cfg.macro_supply = Some(rustroad_workspace::macro_supply::Config {
        collection_layer: "M3".into(),
        pin_layer: "M2".into(),
        pin_via: "V23".into(),
        via_stack: vec!["V23".into()],
        wire_width: 200,
        wire_spacing: None,
        nearest_spine: false,
        connect_all_ports: false,
    });
    let f = Fixture::new(
        "module chip(input a, output y, output h, output l);\n\
         BUF b0 (.A(a), .Y(y)); BUF b1 (.A(1'b1), .Y(h)); BUF b2 (.A(1'b0), .Y(l));\n\
         RAM m0 (.D(a));\nendmodule\n",
        &cfg,
    );
    let via = "LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\nVIA V23 DEFAULT\nLAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\nLAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\nEND LIBRARY";
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace("END LIBRARY", via),
    )
    .unwrap();
    let ports = |list: &[&str]| -> String {
        list.iter()
            .map(|r| format!("PORT LAYER M2 ; RECT {r} ; END "))
            .collect()
    };
    let ram = format!(
        "MACRO RAM\nCLASS BLOCK ; ORIGIN 0 0 ; SIZE 2 BY 2 ; SYMMETRY X Y ;\n\
PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 0.9 0.9 1.1 1.1 ; END END D\n\
PIN VDD DIRECTION INOUT ; USE POWER ; {}END VDD\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; {}END VSS\n\
OBS LAYER M1 ; RECT 0 0 2 2 ; END\nEND RAM\nEND LIBRARY",
        ports(vdd_ports),
        ports(vss_ports)
    );
    fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", &ram)).unwrap();
    let mut floorplan: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.sources.floorplan).unwrap()).unwrap();
    floorplan["macro_placements"] =
        serde_json::json!({"m0": {"x": 9000, "y": 7000, "orientation": "N", "halo": 0}});
    fs::write(
        &f.sources.floorplan,
        serde_json::to_vec(&floorplan).unwrap(),
    )
    .unwrap();
    f
}

#[test]
fn separate_macro_stripes_get_individual_vias_on_one_collector() {
    let f = macro_supply_fixture(
        &["0.2 1.5 0.8 1.8", "1.2 1.5 1.8 1.8"],
        &["0.2 0.2 1.8 0.5"],
    );
    let mut config: PhysicalConfig =
        serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
    config.macro_supply.as_mut().unwrap().connect_all_ports = true;
    fs::write(&f.config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let state = snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap();
    let grid = &state.supply;
    let power = rustroad_core::power::RailPolarity::Power;
    for x in [9500, 10500] {
        assert!(
            grid.vias
                .iter()
                .any(|v| v.name == "V23" && v.polarity == power && v.at == [x, 8650])
        );
    }
    assert_eq!(
        grid.wires
            .iter()
            .filter(|w| w.layer == "M3" && w.polarity == power)
            .count(),
        1
    );
}

#[test]
fn macro_supply_takes_a_later_pin_shape_when_the_first_collectors_would_touch() {
    // Both supply pins list a shape on the same macro edge first (as the
    // GF180 foundry SRAM does): two collectors at one height would short.
    // The ground pin's second shape is used instead; a pin without another
    // shape still fails the spacing check. <1 MiB per fixture.
    let f = macro_supply_fixture(
        &["0.2 1.5 0.8 1.8"],
        &["1.2 1.5 1.8 1.8", "0.2 0.2 1.8 0.5"],
    );
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let supply = &snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap()
        .supply;
    let collectors: Vec<_> = supply
        .wires
        .iter()
        .filter(|w| w.layer == "M3" && w.start[1] == w.end[1] && w.start[0] != w.end[0])
        .collect();
    assert_eq!(collectors.len(), 2, "{collectors:?}");
    let y = |polarity| {
        collectors
            .iter()
            .find(|w| w.polarity == polarity)
            .map(|w| w.start[1])
            .unwrap()
    };
    let (power, ground) = (
        y(rustroad_core::power::RailPolarity::Power),
        y(rustroad_core::power::RailPolarity::Ground),
    );
    assert!((8500..=8800).contains(&power), "first VDD shape: {power}");
    assert!(
        (7200..=7500).contains(&ground),
        "second VSS shape: {ground}"
    );

    let f = macro_supply_fixture(&["0.2 1.5 0.8 1.8"], &["1.2 1.5 1.8 1.8"]);
    f.import().unwrap();
    let error = place(&f.workspace, "rev1", &limits()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("opposite macro supply collection metals violate spacing"),
        "{error}"
    );
}

/// A block whose two supply pins are concentric rings (both centred on the
/// same row, as generated memory macros draw them), on a six-row core.
fn ring_macro_fixture(wire_spacing: Option<i64>) -> Fixture {
    let mut cfg = config();
    cfg.macro_supply = Some(rustroad_workspace::macro_supply::Config {
        collection_layer: "M3".into(),
        pin_layer: "M2".into(),
        pin_via: "V23".into(),
        via_stack: vec!["V23".into()],
        wire_width: 200,
        wire_spacing,
        nearest_spine: false,
        connect_all_ports: false,
    });
    let f = Fixture::new(
        "module chip(input a, output y, output h, output l);\n\
         BUF b0 (.A(a), .Y(y)); BUF b1 (.A(1'b1), .Y(h)); BUF b2 (.A(1'b0), .Y(l));\n\
         RAM m0 (.D(a));\nendmodule\n",
        &cfg,
    );
    let via = "LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\nVIA V23 DEFAULT\nLAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\nLAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\nEND LIBRARY";
    fs::write(
        &f.sources.technology_lef,
        TECHNOLOGY.replace("END LIBRARY", via),
    )
    .unwrap();
    let ram = "MACRO RAM\nCLASS BLOCK ; ORIGIN 0 0 ; SIZE 4 BY 8 ; SYMMETRY X Y ;\n\
PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 1.9 0 2.1 0.2 ; END END D\n\
PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M2 ; RECT 0.4 0.4 0.6 7.6 ; END END VDD\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M2 ; RECT 0.1 0.1 0.3 7.9 ; END END VSS\n\
OBS LAYER M1 ; RECT 0 0 4 8 ; END\nEND RAM\nEND LIBRARY";
    fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", ram)).unwrap();
    let rows: Vec<_> = (0..6)
        .map(
            |i| serde_json::json!({"x_start":5000,"x_end":15000,"y":5000+2000*i,"orientation":"N"}),
        )
        .collect();
    let floorplan = serde_json::json!({
        "name":"chip", "units_per_micron":1000,
        "die_area":{"lx":0,"ly":0,"ux":20000,"uy":20000},
        "core_area":{"lx":5000,"ly":5000,"ux":15000,"uy":17000},
        "site":{"name":"s","width":1000,"height":2000},
        "rows": rows,
        "macro_placements": {"m0": {"x": 9000, "y": 7000, "orientation": "N", "halo": 0}}
    });
    fs::write(
        &f.sources.floorplan,
        serde_json::to_vec(&floorplan).unwrap(),
    )
    .unwrap();
    f
}

#[test]
fn concentric_macro_supply_rings_get_separate_collector_rows() {
    // Both ring pins are centred on y = 11.0 um: the first access of each
    // would put the two collectors on top of each other. The second pin must
    // take another row of its own pin shape, the first keeps its centre.
    // Seven cells, six rows: <1 MiB.
    for spacing in [None, Some(1000)] {
        let f = ring_macro_fixture(spacing);
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let supply = &snapshot
            .metadata()
            .physical
            .as_ref()
            .unwrap()
            .state
            .as_ref()
            .unwrap()
            .supply;
        let collectors: Vec<_> = supply
            .wires
            .iter()
            .filter(|w| w.layer == "M3" && w.start[1] == w.end[1])
            .collect();
        assert_eq!(collectors.len(), 2, "{collectors:?}");
        let power = collectors
            .iter()
            .find(|w| w.polarity == rustroad_core::power::RailPolarity::Power)
            .unwrap();
        let ground = collectors
            .iter()
            .find(|w| w.polarity == rustroad_core::power::RailPolarity::Ground)
            .unwrap();
        assert_eq!(power.end, [9500, 11000], "first pin keeps its centre");
        assert_eq!(ground.end, [9200, 13000], "second pin moves one row up");
        let pin_vias: Vec<_> = supply
            .vias
            .iter()
            .filter(|v| v.name == "V23" && (v.at == power.end || v.at == ground.end))
            .collect();
        assert_eq!(pin_vias.len(), 2, "one enclosed via per ring: {pin_vias:?}");
    }
}

#[test]
fn concentric_macro_supply_rings_fail_when_no_row_clears_the_spacing() {
    // Rows are 2.0 um apart and the rings 7.8 um tall: a 2.5 um clearance
    // between 0.2 um collectors needs two rows of offset, which leaves the
    // pin. The explicit spacing error is kept; nothing is published.
    let f = ring_macro_fixture(Some(2500));
    f.import().unwrap();
    let error = place(&f.workspace, "rev1", &limits()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("opposite macro supply collection metals violate spacing"),
        "{error}"
    );
    assert_eq!(f.head(), "rev1\n");
}

#[test]
fn nearest_spine_collectors_stay_beside_their_macro() {
    // Two in-core channels. The nearer strap for each pin is on its
    // own side of the block, so the collectors can use the same height.
    let ram = "MACRO RAM\nCLASS BLOCK ; ORIGIN 0 0 ; SIZE 4 BY 8 ; SYMMETRY X Y ;\n\
PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M2 ; RECT 1.9 0 2.1 0.2 ; END END D\n\
PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M2 ; RECT 3.4 0.4 3.6 7.6 ; END END VDD\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M2 ; RECT 0.1 0.1 0.3 7.9 ; END END VSS\n\
OBS LAYER M1 ; RECT 0 0 4 8 ; END\nEND RAM\nEND LIBRARY";
    let run = |nearest: bool| {
        let f = ring_macro_fixture(None);
        let mut cfg: PhysicalConfig =
            serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
        cfg.macro_supply.as_mut().unwrap().nearest_spine = nearest;
        fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", ram)).unwrap();
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let supply = snapshot
            .metadata()
            .physical
            .as_ref()
            .unwrap()
            .state
            .as_ref()
            .unwrap()
            .supply
            .clone();
        drop(snapshot);
        supply
    };
    use rustroad_core::power::RailPolarity::{Ground, Power};
    let collector = |supply: &rustroad_core::supply::SupplyGrid, polarity| {
        supply
            .wires
            .iter()
            .find(|w| w.layer == "M3" && w.start[1] == w.end[1] && w.polarity == polarity)
            .unwrap()
            .clone()
    };
    let spine_xs = |supply: &rustroad_core::supply::SupplyGrid, polarity| -> Vec<i64> {
        supply
            .wires
            .iter()
            .filter(|w| w.layer == "M2" && w.start[0] == w.end[0] && w.polarity == polarity)
            .map(|w| w.start[0])
            .collect()
    };
    let first = run(false);
    let near = run(true);
    assert_eq!(spine_xs(&near, Power), [6800, 13800]);
    assert_eq!(collector(&first, Power).start[0], 6800);
    assert_eq!(collector(&first, Ground).start[0], 7200);
    let p = collector(&near, Power);
    let g = collector(&near, Ground);
    assert_eq!(p.start, [13800, 11000]);
    assert_eq!(g.start, [7200, 11000]);
    assert_eq!(p.end, [12500, 11000]);
    assert_eq!(g.end, [9200, 11000]);
    assert_eq!(collector(&first, Ground).end, [9200, 13000]);
    // Every pin via lands on its collector and the channel spine reaches it.
    let channel = near
        .wires
        .iter()
        .find(|w| w.layer == "M2" && w.start[0] == p.start[0] && w.polarity == Power)
        .unwrap();
    assert!(
        channel.start[1].min(channel.end[1]) <= 11000
            && channel.end[1].max(channel.start[1]) >= 11000
    );
}

#[test]
fn internal_clock_tree_preserves_its_original_driver() {
    // Five cells, two rows and fewer than 32 inserted buffers: <1 MiB. The
    // externally selected root must not silently bypass the original gate.
    let mut c = config();
    c.clock = Some(rustroad_workspace::clock::ClockConfig {
        extra_ports: Vec::new(),
        max_padded_utilization_milli: None,
        defer_seeded_detail: false,
        root_net: Some("gated".into()),
        port: "a".into(),
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
        sink_pin: "A".into(),
        extra_sink_pins: Vec::new(),
        max_fanout: 2,
        max_buffers: 32,
        max_work: 1000,
        level_cells: Vec::new(),
        level_fanout: Vec::new(),
        root_at_driver: false,
        clustering: Default::default(),
        regroup_prefixes: Vec::new(),
        seed_from_placement: false,
    });
    let f = Fixture::new(
        "module chip(input a, output y, output h, output l); wire gated; BUF gate(.A(a),.Y(gated)); BUF b0(.A(gated),.Y(y)); BUF b1(.A(gated),.Y(h)); BUF b2(.A(gated),.Y(l)); endmodule",
        &c,
    );
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    let gate = bundle
        .netlist
        .instances
        .iter()
        .find(|i| i.name == "gate")
        .unwrap();
    assert_eq!(gate.connections[0].signal, verilog::Expr::Ident("a".into()));
    assert_eq!(
        gate.connections[1].signal,
        verilog::Expr::Ident("gated".into())
    );
    let root = bundle
        .netlist
        .instances
        .iter()
        .filter(|i| i.name.starts_with("rr_clkbuf_"))
        .filter(|i| {
            i.connections
                .iter()
                .any(|p| p.pin == "A" && p.signal == verilog::Expr::Ident("gated".into()))
        })
        .count();
    assert_eq!(root, 1, "one tree root must stay behind the original gate");
    assert!(
        !bundle
            .netlist
            .instances
            .iter()
            .filter(|i| i.name.starts_with("rr_clkbuf_"))
            .any(|i| {
                i.connections
                    .iter()
                    .any(|p| p.pin == "A" && p.signal == verilog::Expr::Ident("a".into()))
            }),
        "clock buffering must not bypass the internal root"
    );
}

fn input_policy() -> rustroad_workspace::input_buffer::Config {
    rustroad_workspace::input_buffer::Config {
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
        max_fanout: 8,
        max_buffers: 128,
        max_sinks: 1000,
        max_work: 100_000,
        memory_mib: 16,
    }
}

fn input_logic(count: usize) -> String {
    assert!(count <= 650, "bounded fanout fixture");
    let mut text = format!("module chip(input a, output [{}:0] y);\n", count - 1);
    for i in 0..count {
        text.push_str(&format!("BUF b{i}(.A(a),.Y(y[{i}]));\n"));
    }
    text.push_str("endmodule\n");
    text
}

fn widen_input_fixture(f: &Fixture) {
    let mut floor: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.sources.floorplan).unwrap()).unwrap();
    floor["die_area"]["ux"] = 60_000.into();
    floor["core_area"]["ux"] = 55_000.into();
    for row in floor["rows"].as_array_mut().unwrap() {
        row["x_end"] = 55_000.into();
    }
    fs::write(&f.sources.floorplan, serde_json::to_vec(&floor).unwrap()).unwrap();
}

#[test]
fn input_trees_preserve_bus_bits_and_clock_ownership_after_replacement() {
    for range in ["[1:0]", "[0:1]"] {
        let mut cfg = config();
        cfg.max_added_cells = 128;
        cfg.input_buffer = Some(input_policy());
        cfg.clock = Some(rustroad_workspace::clock::ClockConfig {
            extra_ports: Vec::new(),
            max_padded_utilization_milli: None,
            defer_seeded_detail: false,
            root_net: None,
            port: "clk".into(),
            cell: "BUF".into(),
            input_pin: "A".into(),
            output_pin: "Y".into(),
            sink_pin: "A".into(),
            extra_sink_pins: Vec::new(),
            max_fanout: 4,
            max_buffers: 32,
            max_work: 10_000,
            level_cells: Vec::new(),
            level_fanout: Vec::new(),
            root_at_driver: false,
            clustering: Default::default(),
            regroup_prefixes: Vec::new(),
            seed_from_placement: false,
        });
        let mut logic = format!(
            "module chip(input {range} a, input clk, output [30:0] y);\nwire rr_input_net_2;\n"
        );
        for i in 0..31 {
            let source = if i < 17 {
                "a[0]"
            } else if i < 22 {
                "a[1]"
            } else {
                "clk"
            };
            let name = if i == 0 {
                "rr_input_buffer_0".into()
            } else {
                format!("b{i}")
            };
            logic.push_str(&format!("BUF {name}(.A({source}),.Y(y[{i}]));\n"));
        }
        logic.push_str("endmodule\n");
        let f = Fixture::new(&logic, &cfg);
        widen_input_fixture(&f);
        let imported = f.import().unwrap();
        assert_eq!(imported.inserted_input_buffers, Some(3));
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let report = snapshot
            .metadata()
            .physical
            .as_ref()
            .unwrap()
            .input_buffers
            .as_ref()
            .unwrap();
        assert_eq!(report.trees.len(), 1);
        assert_eq!(report.trees[0].port, "a");
        assert_eq!(report.trees[0].bit, u32::from(range == "[1:0]"));
        assert_eq!(report.trees[0].sinks, 17);
        assert_eq!(report.skipped_clock_inputs, 1);
        assert!(report.buffers.iter().all(|b| b.name != "rr_input_buffer_0"));
        drop(snapshot);
        place(&f.workspace, "rev1", &limits()).unwrap();
        let clock = rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        assert_eq!(clock.inserted_input_buffers, Some(3));
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let mut output = Vec::new();
        snapshot.export_verilog(&mut output).unwrap();
        assert!(!output.is_empty());
    }
}

#[test]
fn input_trees_have_bounded_multilevel_topology_and_reject_a_cycle() {
    let mut cfg = config();
    cfg.input_buffer = Some(input_policy());
    let f = Fixture::new(&input_logic(73), &cfg);
    widen_input_fixture(&f);
    assert_eq!(f.import().unwrap().inserted_input_buffers, Some(12));
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let report = snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .input_buffers
        .as_ref()
        .unwrap();
    assert_eq!(report.trees[0].levels, 2);
    let leaf = report.buffers[0].instance;
    let root = report.buffers[10].instance;
    drop(snapshot);
    let path = f.workspace.join("revisions/rev1/design.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let physical = &mut value["physical"];
    let signal =
        physical["netlist"]["instances"][leaf as usize]["connections"][1]["signal"].clone();
    physical["netlist"]["instances"][root as usize]["connections"][0]["signal"] = signal;
    let net = physical["connectivity"]["pins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["owner"]["instance"] == leaf && p["owner"]["terminal"] == 1)
        .unwrap()["net"]
        .clone();
    for pin in physical["connectivity"]["pins"].as_array_mut().unwrap() {
        if pin["owner"]["instance"] == root && pin["owner"]["terminal"] == 0 {
            pin["net"] = net.clone();
        }
    }
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let error = match read(&f.workspace, &limits()) {
        Ok(_) => panic!("cyclic input buffer topology was accepted"),
        Err(e) => e,
    };
    assert!(error.to_string().contains("cyclic"), "{error}");
    assert_eq!(f.head(), "rev1\n");
}

#[test]
fn input_buffer_budgets_fail_before_publication() {
    for budget in ["buffers", "sinks", "work", "total", "memory"] {
        let mut cfg = config();
        let mut policy = input_policy();
        let count = if budget == "memory" { 650 } else { 17 };
        match budget {
            "buffers" => policy.max_buffers = 2,
            "sinks" => policy.max_sinks = 16,
            "work" => policy.max_work = 1,
            "total" => cfg.max_added_cells = 2,
            "memory" => {
                cfg.max_added_cells = 1000;
                policy.max_buffers = 500;
                policy.max_fanout = 3;
                policy.memory_mib = 1;
            }
            _ => unreachable!(),
        }
        cfg.input_buffer = Some(policy);
        let f = Fixture::new(&input_logic(count), &cfg);
        let error = f.import().unwrap_err();
        assert!(matches!(error, Error::Budget(_)), "{budget}: {error}");
        assert!(
            !f.workspace.join("HEAD").exists(),
            "{budget} published a revision"
        );
    }
}

#[test]
fn input_tree_passive_loads_are_counted_without_becoming_functional_endpoints() {
    let mut cfg = config();
    cfg.input_buffer = Some(input_policy());
    let logic = input_logic(17).replace("endmodule", "DIO d0(.D(a)); endmodule");
    let f = Fixture::new(&logic, &cfg);
    let diode = "MACRO DIO CLASS CORE ANTENNACELL ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\nPIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END D\nEND DIO\nEND LIBRARY";
    fs::write(&f.sources.cell_lef, library().replace("END LIBRARY", diode)).unwrap();
    assert_eq!(f.import().unwrap().inserted_input_buffers, Some(3));
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let tree = &snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .input_buffers
        .as_ref()
        .unwrap()
        .trees[0];
    assert_eq!(tree.sinks, 17);
    assert_eq!(tree.loads, 18);
}

#[test]
fn bounded_clock_tree_is_level_balanced_and_persistent() {
    let f = clock_fixture(10);
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let done = rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
    assert_eq!(done.clock_buffers, Some(3));
    assert_eq!(done.clock_topology_status, "unrouted_topology_checked");
    let s = read(&f.workspace, &limits()).unwrap();
    let report = s
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .clock_tree
        .as_ref()
        .unwrap();
    assert_eq!(report.levels, 2);
    assert_eq!(report.sinks.len(), 3);
    let before = s.records().collect::<Vec<_>>();
    let mut definition = Vec::new();
    s.export_def(&mut definition).unwrap();
    drop(s);
    assert!(
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits())
            .unwrap_err()
            .to_string()
            .contains("REVISION_CONFLICT")
    );
    let repeated = place(&f.workspace, &done.revision, &limits()).unwrap();
    let s = read(&f.workspace, &limits()).unwrap();
    assert_eq!(before, s.records().collect::<Vec<_>>());
    let mut after = Vec::new();
    s.export_def(&mut after).unwrap();
    assert_eq!(definition, after);
    drop(s);
    assert!(
        rustroad_workspace::clock::synthesize(&f.workspace, &repeated.revision, &limits()).is_err()
    );
    assert_eq!(f.head(), format!("{}\n", repeated.revision));
}

#[test]
fn clock_level_masters_follow_the_policy() {
    let buf2 = "MACRO BUF2\nCLASS CORE ; ORIGIN 0 0 ; SIZE 2 BY 2 ; SITE s ; SYMMETRY X Y ;\n\
PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n\
PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 1.5 1.3 1.7 1.5 ; END END Y\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 2 0.1 ; END END VSS\n\
PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 2 2.1 ; END END VDD\nEND BUF2\nEND LIBRARY\n";
    let logic = "module chip(input a, output y, output h, output l); BUF b0(.A(a),.Y(y)); BUF b1(.A(a),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule";
    for (levels, expect_ok) in [
        (vec!["BUF2".to_string(), "BUF".to_string()], true),
        (vec!["BUF2".to_string()], true),
        (vec!["FILL".to_string()], false),
    ] {
        let mut c = config();
        c.clock = Some(rustroad_workspace::clock::ClockConfig {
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
            level_cells: levels.clone(),
            level_fanout: Vec::new(),
            root_at_driver: false,
            clustering: Default::default(),
            regroup_prefixes: Vec::new(),
            seed_from_placement: false,
        });
        let f = Fixture::new(logic, &c);
        fs::write(
            &f.sources.cell_lef,
            library().replace("END LIBRARY\n", buf2),
        )
        .unwrap();
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let done = rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits());
        if !expect_ok {
            assert!(done.is_err(), "{levels:?}");
            assert_eq!(f.head(), "rev2\n");
            continue;
        }
        done.unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        let bundle = s.metadata().physical.as_ref().unwrap();
        let report = bundle.clock_tree.as_ref().unwrap();
        assert_eq!(report.levels, 2);
        let cell = |name: &str| {
            bundle
                .netlist
                .instances
                .iter()
                .find(|i| i.name == name)
                .unwrap()
                .cell
                .clone()
        };
        // rr_clkbuf_0/1 drive the sinks, rr_clkbuf_2 is the root.
        assert_eq!(cell("rr_clkbuf_0"), "BUF2");
        assert_eq!(cell("rr_clkbuf_1"), "BUF2");
        let root = if levels.len() == 1 { "BUF2" } else { "BUF" };
        assert_eq!(cell("rr_clkbuf_2"), root);
        let width = s
            .metadata()
            .design
            .cells
            .iter()
            .find(|c| c.name == "rr_clkbuf_0")
            .unwrap()
            .width;
        assert_eq!(width, 2000);
    }
}

#[test]
fn clock_level_fanout_narrows_upper_levels_only() {
    let bufs: String = (0..8)
        .map(|i| format!("BUF b{i}(.A(a),.Y(y{i})); "))
        .collect();
    let outs: String = (0..8).map(|i| format!(", output y{i}")).collect();
    let logic = format!("module chip(input a{outs}); {bufs}endmodule");
    for (level_fanout, levels, buffers) in [
        (vec![], 2, 3),
        (vec![4, 2], 2, 3),
        (vec![2], 3, 7),
        (vec![4, 1], 0, 0),
    ] {
        let mut c = config();
        c.clock = Some(rustroad_workspace::clock::ClockConfig {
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
            max_fanout: 4,
            max_buffers: 16,
            max_work: 1000,
            level_cells: Vec::new(),
            level_fanout: level_fanout.clone(),
            root_at_driver: false,
            clustering: Default::default(),
            regroup_prefixes: Vec::new(),
            seed_from_placement: false,
        });
        let f = Fixture::new(&logic, &c);
        if levels == 0 {
            // A level fanout below 2 could never reduce the tree.
            assert!(f.import().is_err(), "{level_fanout:?}");
            continue;
        }
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        let report = s
            .metadata()
            .physical
            .as_ref()
            .unwrap()
            .clock_tree
            .as_ref()
            .unwrap();
        assert_eq!(report.sinks.len(), 8, "{level_fanout:?}");
        assert_eq!(report.levels, levels, "{level_fanout:?}");
        assert_eq!(report.buffers.len(), buffers, "{level_fanout:?}");
        assert_eq!(report.max_fanout, 4);
    }
}

#[test]
fn antenna_diode_stays_a_passive_load_on_the_clock_root() {
    let diode = "MACRO DIO\nCLASS CORE ANTENNACELL ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n\
PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END D\n\
PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n\
PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\nEND DIO\nEND LIBRARY\n";
    let mut c = config();
    c.clock = Some(rustroad_workspace::clock::ClockConfig {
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
    });
    let f = Fixture::new(
        "module chip(input a, output y, output h, output l); BUF b0(.A(a),.Y(y)); BUF b1(.A(a),.Y(h)); BUF b2(.A(a),.Y(l)); DIO d0(.D(a)); endmodule",
        &c,
    );
    fs::write(
        &f.sources.cell_lef,
        library().replace("END LIBRARY\n", diode),
    )
    .unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
    let s = read(&f.workspace, &limits()).unwrap();
    let bundle = s.metadata().physical.as_ref().unwrap();
    let report = bundle.clock_tree.as_ref().unwrap();
    assert_eq!(report.sinks.len(), 3);
    let d0 = bundle
        .netlist
        .instances
        .iter()
        .find(|i| i.name == "d0")
        .unwrap();
    assert_eq!(d0.connections[0].signal, verilog::Expr::Ident("a".into()));
}

#[test]
fn clock_budget_failure_keeps_previous_revision() {
    let f = clock_fixture(1);
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    assert!(rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).is_err());
    assert_eq!(f.head(), "rev2\n");
    assert!(read(&f.workspace, &limits()).is_ok());
}

#[test]
fn constrained_clock_and_routed_snapshot_are_transactional() {
    let f = clock_fixture(10);
    let technology = TECHNOLOGY.replace("END LIBRARY", "LAYER V2 TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V2\nVIA V23 DEFAULT\nLAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ;\nLAYER V2 ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M3 ; RECT -0.05 -0.05 0.05 0.05 ; END V23\nEND LIBRARY");
    fs::write(&f.sources.technology_lef, technology).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let sdc = f.root.join("clock.sdc");
    fs::write(&sdc, "create_generated_clock -name unsupported").unwrap();
    assert!(
        rustroad_workspace::clock::synthesize_with_sdc(&f.workspace, "rev2", &limits(), Some(&sdc))
            .is_err()
    );
    assert_eq!(f.head(), "rev2\n");
    fs::write(&sdc,"create_clock -name core -period 10 [get_ports a]\nset_clock_transition 0.1 [get_clocks core]\nset_max_fanout 2 [current_design]\n").unwrap();
    let clk =
        rustroad_workspace::clock::synthesize_with_sdc(&f.workspace, "rev2", &limits(), Some(&sdc))
            .unwrap();
    assert_eq!(clk.clock_constraint_status, "explicit_sdc");
    let config = f.root.join("routing.json");
    let mut value = serde_json::json!({"grid_step":400,"access_layer":"M2","layers":[{"name":"M1","spacing":200},{"name":"M2","spacing":200},{"name":"M3","spacing":200}],"vias":[{"name":"V12","cut_spacing":60},{"name":"V23","cut_spacing":60}],"max_skew_ns":1.0});
    fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    let routed = rustroad_workspace::routing::route(
        &f.workspace,
        &clk.revision,
        &config,
        rustroad_workspace::routing::RouteScope::All,
        &limits(),
    )
    .unwrap();
    assert_eq!(routed.routed_nets, Some(7));
    let snapshot = read(&f.workspace, &limits()).unwrap();
    assert_eq!(snapshot.metadata().payload_version, Some(5));
    let mut def = Vec::new();
    snapshot.export_def(&mut def).unwrap();
    assert!(String::from_utf8(def).unwrap().contains("\n  NEW M"));
    drop(snapshot);
    value["limits"] = serde_json::to_value(rustroad_core::routing::RouteLimits {
        max_grid_nodes: 1,
        ..Default::default()
    })
    .unwrap();
    fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(
        rustroad_workspace::routing::route(
            &f.workspace,
            &routed.revision,
            &config,
            rustroad_workspace::routing::RouteScope::All,
            &limits()
        )
        .is_err()
    );
    assert_eq!(f.head(), format!("{}\n", routed.revision));
    let table = f
        .workspace
        .join("revisions")
        .join(&routed.revision)
        .join("routing.rbin");
    let original = fs::read(&table).unwrap();
    let mut corrupt = original.clone();
    corrupt[0] ^= 1;
    fs::write(&table, &corrupt).unwrap();
    assert!(read(&f.workspace, &limits()).is_err());
    fs::write(&table, &original).unwrap();
    let p = place(&f.workspace, &routed.revision, &limits()).unwrap();
    assert_eq!(p.routed_nets, None);
    assert_eq!(
        read(&f.workspace, &limits())
            .unwrap()
            .metadata()
            .payload_version,
        Some(4)
    );
}

#[test]
fn clock_port_alias_fails_explicitly_without_publication() {
    let f = clock_fixture(10);
    fs::write(
        &f.sources.netlist,
        "module chip(input a, output y, output h, output l, output forwarded); assign forwarded=a; BUF b0(.A(a),.Y(y)); BUF b1(.A(a),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule",
    )
    .unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let error = rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap_err();
    assert!(error.to_string().contains("aliases another top-level port"));
    assert_eq!(f.head(), "rev2\n");
}

#[test]
fn tap_reservations_are_persistent_and_logically_invisible() {
    let f = tapped_fixture();
    f.import().unwrap();
    let first = place(&f.workspace, "rev1", &limits()).unwrap();
    assert_eq!(first.tap_cells, Some(8));
    let s = read(&f.workspace, &limits()).unwrap();
    assert_eq!(s.metadata().payload_version, Some(4));
    assert_eq!(
        s.metadata()
            .physical
            .as_ref()
            .unwrap()
            .state
            .as_ref()
            .unwrap()
            .tap
            .as_ref()
            .unwrap()
            .max_clear_gap,
        2000
    );
    let before = s.records().collect::<Vec<_>>();
    let mut v = Vec::new();
    s.export_verilog(&mut v).unwrap();
    assert!(!String::from_utf8(v).unwrap().contains("TAP "));
    let mut def = Vec::new();
    s.export_def(&mut def).unwrap();
    drop(s);
    let second = place(&f.workspace, &first.revision, &limits()).unwrap();
    assert_eq!(second.tap_cells, Some(8));
    let s = read(&f.workspace, &limits()).unwrap();
    assert_eq!(before, s.records().collect::<Vec<_>>());
    let mut after = Vec::new();
    s.export_def(&mut after).unwrap();
    assert_eq!(def, after);
}

#[test]
fn tap_identity_and_spacing_fail_without_publishing() {
    let f = tapped_fixture();
    let mut cfg: PhysicalConfig =
        serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
    cfg.tap.as_mut().unwrap().cell = "FILL".into();
    fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    assert!(f.import().unwrap_err().to_string().contains("WELLTAP"));
    assert!(!f.workspace.join("HEAD").exists());
    cfg.tap.as_mut().unwrap().cell = "TAP".into();
    cfg.tap.as_mut().unwrap().max_gap = 0;
    fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    f.import().unwrap();
    assert!(place(&f.workspace, "rev1", &limits()).is_err());
    assert_eq!(f.head(), "rev1\n");
}

#[test]
fn staggered_taps_roundtrip_reopen_repeat_and_stale_revision_contract() {
    let f = tapped_fixture();
    let mut cfg: PhysicalConfig =
        serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
    let legacy_json = serde_json::to_value(&cfg).unwrap();
    assert!(legacy_json["tap"].get("pattern").is_none());
    cfg.tap.as_mut().unwrap().max_gap = 5000;
    cfg.tap.as_mut().unwrap().pattern = Some(rustroad_core::tap::TapPattern::Staggered {
        phase: 2000,
        unpaired: None,
    });
    fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    f.import().unwrap();
    let first = place(&f.workspace, "rev1", &limits()).unwrap();
    let s = read(&f.workspace, &limits()).unwrap();
    let tap = s
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .state
        .as_ref()
        .unwrap()
        .tap
        .as_ref()
        .unwrap();
    assert_eq!(tap.requested_max_gap, 5000);
    assert!(tap.max_clear_gap <= 5000);
    assert_eq!(
        s.metadata()
            .physical
            .as_ref()
            .unwrap()
            .config
            .as_ref()
            .unwrap()
            .tap
            .as_ref()
            .unwrap()
            .pattern,
        Some(rustroad_core::tap::TapPattern::Staggered {
            phase: 2000,
            unpaired: None
        })
    );
    let mut before = Vec::new();
    s.export_def(&mut before).unwrap();
    drop(s);
    assert!(matches!(
        place(&f.workspace, "rev1", &limits()),
        Err(rustroad_workspace::Error::Conflict { .. })
    ));
    assert_eq!(f.head().trim(), first.revision);
    place(&f.workspace, &first.revision, &limits()).unwrap();
    let s = read(&f.workspace, &limits()).unwrap();
    let mut after = Vec::new();
    s.export_def(&mut after).unwrap();
    assert_eq!(before, after);
}

#[test]
fn malformed_staggered_tap_policy_rejects_before_workspace_publication() {
    for pattern in [
        r#"{"kind":"checkerboard","phase":2000}"#,
        r#"{"kind":"staggered","phase":3000}"#,
        r#"{"kind":"staggered","phase":-1}"#,
        r#"{"kind":"staggered","phase":1000,"pitch":5000}"#,
    ] {
        let f = tapped_fixture();
        let mut cfg: serde_json::Value =
            serde_json::from_slice(&fs::read(&f.config_path).unwrap()).unwrap();
        cfg["tap"]["pattern"] = serde_json::from_str(pattern).unwrap();
        fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(f.import().is_err());
        assert!(!f.workspace.join("HEAD").exists());
    }
}

#[test]
fn lost_tap_metadata_is_rejected_on_read() {
    let f = tapped_fixture();
    f.import().unwrap();
    let p = place(&f.workspace, "rev1", &limits()).unwrap();
    let file = f
        .workspace
        .join("revisions")
        .join(p.revision)
        .join("design.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    value["physical"]["generated_taps"]
        .as_array_mut()
        .unwrap()
        .pop();
    fs::write(file, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(read(&f.workspace, &limits()).is_err());
}

#[test]
fn placement_seed_export_is_read_only_and_excludes_only_generated_cells() {
    let fixture = tapped_fixture();
    fs::write(
        &fixture.sources.netlist,
        LOGIC.replace("BUF b0 (", "BUF rr_fill_logical ("),
    )
    .unwrap();
    fixture.import().unwrap();
    let before = fixture.head();
    let imported = read(&fixture.workspace, &limits()).unwrap();
    assert!(
        rustroad_workspace::placement_seed::from_snapshot(&imported).is_err(),
        "an imported but unplaced snapshot cannot provide coordinates"
    );
    drop(imported);
    assert_eq!(fixture.head(), before);
    place(&fixture.workspace, "rev1", &limits()).unwrap();
    let before = fixture.head();
    let snapshot = read(&fixture.workspace, &limits()).unwrap();
    let seed = rustroad_workspace::placement_seed::from_snapshot(&snapshot).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    assert!(seed.cells.contains_key("rr_fill_logical"));
    assert!(!bundle.generated_fillers.is_empty());
    assert!(!bundle.generated_taps.is_empty());
    for name in bundle
        .generated_fillers
        .iter()
        .chain(&bundle.generated_taps)
    {
        assert!(
            !seed.cells.contains_key(name),
            "physical-only instance {name}"
        );
    }
    assert_eq!(
        seed.cells.len(),
        snapshot.metadata().design.cells.len()
            - bundle.generated_fillers.len()
            - bundle.generated_taps.len()
    );
    for (cell, placed) in snapshot
        .metadata()
        .design
        .cells
        .iter()
        .zip(snapshot.records())
    {
        if let Some(point) = seed.cells.get(&cell.name) {
            assert_eq!(*point, [placed.x, placed.y]);
        }
    }
    assert_eq!(seed.source["revision"], "rev2");
    assert_eq!(seed.source["units_per_micron"], 1000);
    assert!(seed.source["imported_netlist_sha256"].as_str().is_some());
    let bytes = serde_json::to_vec_pretty(&seed).unwrap();
    assert!(bytes.len() <= rustroad_workspace::placement_seed::MAX_OUTPUT_BYTES);
    let restored: rustroad_workspace::physical::PlacementSeed =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(seed, restored);
    drop(snapshot);
    assert_eq!(fixture.head(), before);
}

#[test]
fn preparation_roundtrip_covers_ties_fillers_orientations_io_and_supplies() {
    let f = Fixture::new(LOGIC, &config());
    assert_eq!(f.import().unwrap().revision, "rev1");
    let summary = place(&f.workspace, "rev1", &limits()).unwrap();
    assert_eq!(summary.revision, "rev2");
    assert_eq!(summary.cells, 20);
    assert_eq!(summary.inserted_tie_cells, Some(2));
    assert_eq!(summary.filler_cells, Some(15));
    assert_eq!(summary.drc_status, "unchecked");
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let metadata = snapshot.metadata();
    assert_eq!(metadata.payload_version, Some(3));
    assert_eq!(metadata.design.rows[0].orientation, Orientation::N);
    assert_eq!(metadata.design.rows[1].orientation, Orientation::FS);
    let bundle = metadata.physical.as_ref().unwrap();
    let state = bundle.state.as_ref().unwrap();
    assert_eq!(state.rails.status, "pass");
    assert_eq!(state.rails.occupied_rows, 2);
    assert_eq!(state.rails.shared_boundaries_checked, 1);
    assert_eq!(state.fillers_added, 15);
    assert_eq!(state.io_pins.len(), 4);
    assert_eq!(state.supply.ports.len(), 2);
    assert!(!state.supply.vias.is_empty());
    assert_eq!(state.supply.drc_status, "unchecked");
    assert_eq!(
        bundle
            .ties
            .as_ref()
            .unwrap()
            .bindings
            .iter()
            .filter(|b| b.value)
            .count(),
        1
    );
    assert_eq!(
        bundle
            .ties
            .as_ref()
            .unwrap()
            .bindings
            .iter()
            .filter(|b| !b.value)
            .count(),
        1
    );
    for pin in &state.io_pins {
        let r = pin.rect;
        assert!(r.lx >= 0 && r.ly >= 0 && r.ux <= 20000 && r.uy <= 20000);
        assert!(r.ux <= 5000 || r.lx >= 15000 || r.uy <= 5000 || r.ly >= 9000);
        assert!([r.lx, r.ly, r.ux, r.uy].iter().all(|c| c % 10 == 0));
    }
    let model = &bundle.connectivity;
    let mut supply_endpoints = 0usize;
    for pin in &model.pins {
        if let PinOwner::Instance { instance, terminal } = pin.owner {
            let spec = &model.masters[model.instance_masters[instance as usize] as usize].pins
                [terminal as usize];
            if spec.use_.is_supply() {
                assert_eq!(model.nets[pin.net.unwrap() as usize].use_, spec.use_);
                supply_endpoints += 1;
            }
        }
    }
    assert_eq!(supply_endpoints, 40);
    assert_eq!(
        model
            .nets
            .iter()
            .filter(|n| n.use_ == PinUse::Power)
            .count(),
        1
    );
    assert_eq!(
        model
            .nets
            .iter()
            .filter(|n| n.use_ == PinUse::Ground)
            .count(),
        1
    );
    let mut def = Vec::new();
    snapshot.export_def(&mut def).unwrap();
    let def = String::from_utf8(def).unwrap();
    assert!(def.contains("ROW row1 s 5000 7000 FS DO 10 BY 1 STEP 1000 0 ;"));
    assert!(def.contains("SPECIALNETS 2 ;"));
    assert!(def.contains("+ USE POWER"));
    assert!(def.contains("+ USE GROUND"));
    assert!(def.contains("+ FIXED"));
    let mut powered = Vec::new();
    snapshot
        .export_verilog_with_power(true, &mut powered)
        .unwrap();
    let powered = verilog::parse_verilog(
        std::str::from_utf8(&powered).unwrap(),
        &verilog::VerilogLimits::default(),
    )
    .unwrap();
    assert_eq!(powered.instances.len(), 20);
    assert_eq!(
        powered
            .ports
            .iter()
            .filter(|p| p.direction == verilog::Direction::Inout)
            .count(),
        2
    );
    assert!(powered.instances.iter().all(|i| {
        ["VDD", "VSS"]
            .iter()
            .all(|p| i.connections.iter().any(|c| c.pin == *p))
    }));
    let mut logical = Vec::new();
    snapshot
        .export_verilog_with_power(false, &mut logical)
        .unwrap();
    let logical = verilog::parse_verilog(
        std::str::from_utf8(&logical).unwrap(),
        &verilog::VerilogLimits::default(),
    )
    .unwrap();
    assert_eq!(logical.instances.len(), 5);
    assert!(
        logical
            .ports
            .iter()
            .all(|p| p.direction != verilog::Direction::Inout)
    );
    let records = snapshot.records().collect::<Vec<_>>();
    let physical = serde_json::to_value(state).unwrap();
    drop(snapshot);
    let second = place(&f.workspace, "rev2", &limits()).unwrap();
    assert_eq!(second.revision, "rev3");
    assert_eq!(
        (second.cells, second.inserted_tie_cells, second.filler_cells),
        (20, Some(2), Some(15))
    );
    let snapshot = read(&f.workspace, &limits()).unwrap();
    assert_eq!(snapshot.records().collect::<Vec<_>>(), records);
    assert_eq!(
        serde_json::to_value(
            snapshot
                .metadata()
                .physical
                .as_ref()
                .unwrap()
                .state
                .as_ref()
                .unwrap()
        )
        .unwrap(),
        physical
    );
    let mut again = Vec::new();
    snapshot.export_def(&mut again).unwrap();
    assert_eq!(String::from_utf8(again).unwrap(), def);
    drop(snapshot);
    let before = f.head();
    assert!(matches!(
        place(&f.workspace, "rev2", &limits()),
        Err(Error::Conflict { .. })
    ));
    assert_eq!(f.head(), before);
}

#[test]
fn physical_side_table_corruption_is_detected_without_live_mappings() {
    let f = Fixture::new(LOGIC, &config());
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    drop(snapshot);
    let table = f.workspace.join("revisions/rev2/physical.rbin");
    let mut bytes = fs::read(&table).unwrap();
    assert!(!bytes.is_empty());
    bytes[0] ^= 1;
    fs::write(&table, bytes).unwrap();
    assert!(matches!(
        read(&f.workspace, &limits()),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn invalid_config_fanout_and_added_cell_budgets_do_not_publish() {
    let mut bad = config();
    bad.ground_net = bad.power_net.clone();
    let f = Fixture::new(LOGIC, &bad);
    assert!(f.import().is_err());
    assert!(!f.workspace.join("HEAD").exists());
    let mut limited = config();
    limited.max_added_cells = 0;
    let f = Fixture::new(LOGIC, &limited);
    let error = f.import().unwrap_err();
    assert!(error.to_string().contains("TIE_BUDGET"));
    assert!(!f.workspace.join("HEAD").exists());
    let mut low_fanout = config();
    low_fanout.max_tie_fanout = 1;
    low_fanout.max_added_cells = 1;
    let logic = "module chip(input a,output y,output h,output l); wire k; assign k=1'b1; BUF b0(.A(k),.Y(y)); BUF b1(.A(k),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule";
    let f = Fixture::new(logic, &low_fanout);
    let error = f.import().unwrap_err();
    assert!(error.to_string().contains("fanout"));
    assert!(!f.workspace.join("HEAD").exists());
}

#[test]
fn shared_constant_sources_are_replicated_with_bounded_fanout() {
    let mut cfg = config();
    cfg.max_tie_fanout = 1;
    let logic = "module chip(input a,output y,output h,output l); wire k; assign k=1'b1; BUF b0(.A(k),.Y(y)); BUF b1(.A(k),.Y(h)); BUF b2(.A(a),.Y(l)); endmodule";
    let f = Fixture::new(logic, &cfg);
    f.import().expect("shared constant should be replicated");
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    assert_eq!(bundle.ties.as_ref().unwrap().new_cells, 2);
    let input = |name: &str| {
        bundle
            .netlist
            .instances
            .iter()
            .find(|i| i.name == name)
            .unwrap()
            .connections
            .iter()
            .find(|p| p.pin == "A")
            .unwrap()
            .signal
            .clone()
    };
    assert_ne!(input("b0"), input("b1"));
    let copied = bundle
        .netlist
        .instances
        .iter()
        .find(|i| i.name.starts_with("rr_tie_copy_"))
        .unwrap();
    assert_eq!(copied.cell, "HI");
}

#[test]
fn in_place_constant_sources_are_included_in_fanout_repair() {
    let mut cfg = config();
    cfg.max_tie_fanout = 1;
    let f = Fixture::new(
        "module chip(output y,output z); wire k; HI source(.Y(k)); BUF b0(.A(k),.Y(y)); BUF b1(.A(k),.Y(z)); endmodule",
        &cfg,
    );
    f.import().expect("existing source must be replicated");
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    assert_eq!(bundle.ties.as_ref().unwrap().new_cells, 1);
    assert!(bundle.netlist.instances.iter().any(|i| i.name == "source"));
    assert_eq!(
        bundle
            .netlist
            .instances
            .iter()
            .filter(|i| i.cell == "HI")
            .count(),
        2
    );
}

#[test]
fn constant_top_level_alias_repair_obeys_its_added_cell_budget() {
    let mut cfg = config();
    cfg.max_tie_fanout = 1;
    cfg.max_added_cells = 1;
    let f = Fixture::new(
        "module chip(output a,output b); wire k; assign k=1'b1; assign a=k; assign b=k; endmodule",
        &cfg,
    );
    let error = f
        .import()
        .expect_err("port repair must obey its cell budget");
    assert!(error.to_string().contains("fanout"));
    assert!(!f.workspace.join("HEAD").exists());
}

#[test]
fn constant_output_aliases_are_split_without_changing_port_identity() {
    let mut cfg = config();
    cfg.max_tie_fanout = 1;
    let f = Fixture::new(
        "module chip(output a,output b); wire k; assign k=1'b1; assign a=k; assign b=k; endmodule",
        &cfg,
    );
    f.import().expect("constant port aliases should be split");
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    assert_eq!(bundle.ties.as_ref().unwrap().new_cells, 2);
    let port_nets: Vec<_> = bundle
        .connectivity
        .pins
        .iter()
        .filter_map(|p| {
            if let PinOwner::Port { port, .. } = p.owner
                && bundle.connectivity.ports[port as usize].direction
                    == rustroad_core::connectivity::Direction::Output
            {
                p.net
            } else {
                None
            }
        })
        .collect();
    assert_eq!(port_nets.len(), 2);
    assert_ne!(port_nets[0], port_nets[1]);
}

#[test]
fn explicit_spacing_does_not_require_a_scalar_lef_spacing() {
    let mut cfg = config();
    cfg.io_spacing = Some(200);
    cfg.strap_spacing = Some(200);
    let f = Fixture::new(LOGIC, &cfg);
    // A retained layer can lack a simple SPACING scalar (for example when its
    // rules are represented by a more complex table). Explicit caller values
    // must be sufficient; this does not claim that those complex rules pass.
    let technology = TECHNOLOGY
        .replace("WIDTH 0.2 ; SPACING 0.2 ; END M2", "WIDTH 0.2 ; END M2")
        .replace("WIDTH 0.2 ; SPACING 0.2 ; END M3", "WIDTH 0.2 ; END M3");
    fs::write(&f.sources.technology_lef, technology).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    assert!(
        snapshot
            .metadata()
            .physical
            .as_ref()
            .unwrap()
            .state
            .is_some()
    );
}

#[test]
fn flipped_row_requires_master_x_symmetry_before_publication() {
    let f = Fixture::new(LOGIC, &config());
    fs::write(
        &f.sources.cell_lef,
        library().replace("SYMMETRY X Y", "SYMMETRY Y"),
    )
    .unwrap();
    f.import().unwrap();
    let before = f.head();
    let error = place(&f.workspace, "rev1", &limits()).unwrap_err();
    assert!(error.to_string().contains("SYMMETRY X"));
    assert_eq!(f.head(), before);
    let snapshot = read(&f.workspace, &limits()).unwrap();
    assert_eq!(
        snapshot.metadata().stage,
        rustroad_workspace::Stage::Imported
    );
}

#[test]
fn io_and_supply_layers_must_remain_distinct() {
    let mut cfg = config();
    cfg.io_layer = cfg.strap_layer.clone();
    let f = Fixture::new(LOGIC, &cfg);
    assert!(f.import().is_err());
    assert!(!f.workspace.join("HEAD").exists());
}

#[test]
fn configured_snapshot_requires_its_tie_report() {
    let f = Fixture::new(LOGIC, &config());
    f.import().unwrap();
    let before = f.head();
    let path = f.workspace.join("revisions/rev1/design.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    metadata["physical"]["ties"] = serde_json::Value::Null;
    // No active reader/mapping exists while the corruption control is planted.
    fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(matches!(
        read(&f.workspace, &limits()),
        Err(Error::Invalid(_))
    ));
    assert_eq!(f.head(), before);
}

#[test]
fn conflicting_fixed_via_definitions_do_not_publish() {
    let f = Fixture::new(LOGIC, &config());
    let conflicting_via = "VIA V12 DEFAULT\n\
LAYER M1 ; RECT -0.06 -0.05 0.06 0.05 ;\n\
LAYER V1 ; RECT -0.03 -0.03 0.03 0.03 ;\n\
LAYER M2 ; RECT -0.05 -0.05 0.05 0.05 ; END V12\n\
END LIBRARY\n";
    fs::write(
        &f.sources.cell_lef,
        library().replace("END LIBRARY\n", conflicting_via),
    )
    .unwrap();
    let error = f.import().unwrap_err();
    assert!(error.to_string().contains("conflicting fixed VIA"));
    assert!(!f.workspace.join("HEAD").exists());
}

#[test]
fn output_aliases_and_feedthroughs_have_distinct_external_nets() {
    let mut cfg = config();
    cfg.port_buffer = Some(rustroad_workspace::physical::PortBuffer {
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
    });
    let source = "module chip(input [1:0] a, output [0:1] y, output [1:0] z, output [3:0] c); BUF b0(.A(a[0]), .Y(y[0])); assign y[1]=a[1]; assign z={y[0],y[1]}; assign c=4'b1010; endmodule";
    let f = Fixture::new(source, &cfg);
    let report = f.import().unwrap();
    assert_eq!(report.inserted_port_buffers, Some(3));
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let model = &snapshot.metadata().physical.as_ref().unwrap().connectivity;
    let mut outputs = std::collections::HashSet::new();
    for pin in &model.pins {
        if let PinOwner::Port { port, .. } = pin.owner
            && model.ports[port as usize].direction
                == rustroad_core::connectivity::Direction::Output
        {
            assert!(outputs.insert(pin.net.unwrap()));
        }
    }
    assert_eq!(outputs.len(), 8);
    drop(snapshot);
    cfg.max_added_cells = 4;
    let blocked = Fixture::new(source, &cfg);
    assert!(matches!(blocked.import(), Err(Error::Budget(_))));
    assert!(!blocked.workspace.join("HEAD").exists());
}

fn regroup_clock(clustering: ClockClustering, prefixes: &[&str]) -> ClockConfig {
    ClockConfig {
        extra_ports: Vec::new(),
        max_padded_utilization_milli: None,
        defer_seeded_detail: false,
        root_net: None,
        port: "clk".into(),
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
        sink_pin: "A".into(),
        extra_sink_pins: Vec::new(),
        max_fanout: 4,
        max_buffers: 8,
        max_work: 10_000,
        level_cells: Vec::new(),
        level_fanout: Vec::new(),
        root_at_driver: false,
        clustering,
        regroup_prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
        seed_from_placement: false,
    }
}

#[test]
fn regroup_requires_hilbert_and_a_bounded_prefix_list() {
    assert!(
        regroup_clock(ClockClustering::Hilbert, &["native_fanout_"])
            .validate()
            .is_ok()
    );
    assert!(
        regroup_clock(ClockClustering::Raster, &["native_fanout_"])
            .validate()
            .is_err()
    );
    assert!(
        regroup_clock(ClockClustering::Hilbert, &["bad name"])
            .validate()
            .is_err()
    );
    let many: Vec<String> = (0..17).map(|i| format!("p{i}_")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert!(
        regroup_clock(ClockClustering::Hilbert, &many)
            .validate()
            .is_err()
    );
}

#[test]
fn regroup_moves_sinks_between_same_level_buffers_by_hilbert_order_only() {
    // 17 logic cells plus at most 2 clock buffers on a 2 x 50-site fixture;
    // < 1 MiB including the workspace.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.clock = Some(regroup_clock(ClockClustering::Hilbert, &["native_fanout_"]));
    let mut logic = String::from(
        "module chip(input a, input b, input clk, output [5:0] y, output [5:0] z, output w, output k);\n\
         wire n0, n1, m0;\n\
         BUF native_fanout_0_0_0(.A(a),.Y(n0)); BUF native_fanout_0_0_1(.A(a),.Y(n1));\n\
         BUF native_fanout_1_0_0(.A(b),.Y(m0)); BUF native_fanout_1_0_1(.A(b),.Y(w));\n\
         BUF c0(.A(clk),.Y(k));\n",
    );
    // Interleaved membership: a geometric grouping almost surely differs.
    for i in 0..6 {
        let (n, m) = if i % 2 == 0 {
            ("n0", "m0")
        } else {
            ("n1", "w")
        };
        logic.push_str(&format!(
            "BUF s{i}(.A({n}),.Y(y[{i}])); BUF t{i}(.A({m}),.Y(z[{i}]));\n"
        ));
    }
    logic.push_str("endmodule\n");
    let f = Fixture::new(&logic, &cfg);
    widen_input_fixture(&f);
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let placed = read(&f.workspace, &limits()).unwrap();
    let centre: std::collections::HashMap<String, [i64; 2]> = placed
        .metadata()
        .design
        .cells
        .iter()
        .zip(placed.records())
        .map(|(c, p)| (c.name.clone(), [p.x + p.width / 2, p.y + p.height / 2]))
        .collect();
    drop(placed);
    rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    assert_eq!(
        bundle.clock_tree.as_ref().unwrap().regrouped,
        ["native_fanout_0_0_0", "native_fanout_0_0_1"]
    );
    let driver = |sink: &str| -> String {
        let i = bundle
            .netlist
            .instances
            .iter()
            .find(|i| i.name == sink)
            .unwrap();
        match &i.connections.iter().find(|c| c.pin == "A").unwrap().signal {
            verilog::Expr::Ident(n) => n.clone(),
            other => panic!("{other:?}"),
        }
    };
    // The level whose buffer drives a port is left exactly as written.
    for i in 0..6 {
        assert_eq!(
            driver(&format!("t{i}")),
            if i % 2 == 0 { "m0" } else { "w" }
        );
    }
    // Same-level reassignment only, group sizes kept, contiguous Hilbert chunks.
    let names: Vec<String> = (0..6).map(|i| format!("s{i}")).collect();
    let points: Vec<[i64; 2]> = names.iter().map(|n| centre[n]).collect();
    let keys = rustroad_workspace::clock::hilbert_keys(&points);
    let mut order: Vec<usize> = (0..6).collect();
    order.sort_by_key(|&k| (keys[k], points[k]));
    let mut first: Vec<usize> = order[..3].to_vec();
    first.sort_unstable();
    assert!(
        first != [0, 2, 4] && first != [1, 3, 5],
        "fixture must force a reassignment"
    );
    for (chunk, net) in order.chunks(3).zip(["n0", "n1"]) {
        for &k in chunk {
            assert_eq!(driver(&names[k]), net, "{}", names[k]);
        }
    }
    for b in ["native_fanout_0_0_0", "native_fanout_0_0_1"] {
        let i = bundle
            .netlist
            .instances
            .iter()
            .find(|i| i.name == b)
            .unwrap();
        assert_eq!(
            i.connections.iter().find(|c| c.pin == "A").unwrap().signal,
            verilog::Expr::Ident("a".into())
        );
    }
}

#[test]
fn clock_tree_reuses_the_leaf_order_of_a_seed_over_the_same_sinks() {
    // Five clock sinks, fan-out 2 (six buffers) on a 2 x 50-site fixture,
    // three small workspaces; < 1 MiB each.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.placer = Some(Default::default());
    cfg.clock = Some(ClockConfig {
        max_fanout: 2,
        max_buffers: 16,
        ..regroup_clock(ClockClustering::Hilbert, &[])
    });
    let mut logic = String::from("module chip(input clk, output [4:0] y);\n");
    for i in 0..5 {
        logic.push_str(&format!("BUF s{i}(.A(clk),.Y(y[{i}]));\n"));
    }
    logic.push_str("endmodule\n");
    let tree = |f: &Fixture| {
        let s = read(&f.workspace, &limits()).unwrap();
        let bundle = s.metadata().physical.as_ref().unwrap();
        let report = bundle.clock_tree.clone().unwrap();
        let drivers: Vec<String> = report
            .sinks
            .iter()
            .map(|sink| {
                let i = bundle
                    .netlist
                    .instances
                    .iter()
                    .find(|i| i.name == sink.instance)
                    .unwrap();
                match &i.connections.iter().find(|c| c.pin == "A").unwrap().signal {
                    verilog::Expr::Ident(n) => n.clone(),
                    other => panic!("{other:?}"),
                }
            })
            .collect();
        (report, drivers)
    };
    let first = Fixture::new(&logic, &cfg);
    widen_input_fixture(&first);
    first.import().unwrap();
    place(&first.workspace, "rev1", &limits()).unwrap();
    rustroad_workspace::clock::synthesize(&first.workspace, "rev2", &limits()).unwrap();
    let (report, _) = tree(&first);
    assert!(!report.seed_order);
    let snapshot = read(&first.workspace, &limits()).unwrap();
    let mut seed = rustroad_workspace::placement_seed::from_snapshot(&snapshot).unwrap();
    drop(snapshot);
    let leaves: Vec<String> = report.sinks.iter().map(|s| s.instance.clone()).collect();
    assert_eq!(seed.clock_sinks, leaves);
    // The reversed order is not the geometric one, so only reuse yields it.
    seed.clock_sinks.reverse();
    let rerun = |seed: &rustroad_workspace::physical::PlacementSeed| {
        let f = Fixture::new(&logic, &cfg);
        widen_input_fixture(&f);
        f.import().unwrap();
        let file = f.root.join("seed.json");
        fs::write(&file, serde_json::to_vec(seed).unwrap()).unwrap();
        rustroad_workspace::place_with(&f.workspace, "rev1", &limits(), None, Some(&file)).unwrap();
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        f
    };
    let reused = rerun(&seed);
    let (report, drivers) = tree(&reused);
    assert!(report.seed_order);
    let order: Vec<String> = report.sinks.iter().map(|s| s.instance.clone()).collect();
    assert_eq!(order, seed.clock_sinks);
    // Leaf groups are consecutive chunks of the reused order.
    for (k, chunk) in drivers.chunks(2).enumerate() {
        assert!(chunk.iter().all(|d| d == &chunk[0]), "leaf group {k}");
        assert!(drivers[..2 * k].iter().all(|d| d != &chunk[0]));
    }
    // Another sink set keeps the configured clustering.
    seed.clock_sinks.pop();
    let fallback = rerun(&seed);
    assert!(!tree(&fallback).0.seed_order);
    seed.clock_sinks.push(seed.clock_sinks[0].clone());
    assert!(seed.validate().is_err(), "repeated clock sink");
}

#[test]
fn clock_tree_seed_from_placement_equals_an_explicit_seed_of_the_same_revision() {
    // `clock.seed_from_placement` must re-place exactly as the default does
    // after `placement_seed::from_snapshot` of the unseeded revision and
    // `place --seed` with it. Five clock sinks, fan-out 2 (six buffers) on a
    // 2 x 50-site fixture; four small workspaces, < 1 MiB each.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.placer = Some(Default::default());
    cfg.clock = Some(ClockConfig {
        max_fanout: 2,
        max_buffers: 16,
        ..regroup_clock(ClockClustering::Hilbert, &[])
    });
    let mut logic = String::from("module chip(input clk, output [4:0] y);\n");
    for i in 0..5 {
        logic.push_str(&format!("BUF s{i}(.A(clk),.Y(y[{i}]));\n"));
    }
    logic.push_str("endmodule\n");
    let cells = |f: &Fixture| -> Vec<(String, [i64; 2])> {
        let s = read(&f.workspace, &limits()).unwrap();
        s.metadata()
            .design
            .cells
            .iter()
            .zip(s.records())
            .map(|(c, r)| (c.name.clone(), [r.x, r.y]))
            .collect()
    };
    let fixture = |seed_from_placement: bool| {
        let mut c = cfg.clone();
        c.clock.as_mut().unwrap().seed_from_placement = seed_from_placement;
        let f = Fixture::new(&logic, &c);
        widen_input_fixture(&f);
        f.import().unwrap();
        f
    };
    // Opt-in: unseeded placement, then the clock tree seeds itself.
    let own = fixture(true);
    place(&own.workspace, "rev1", &limits()).unwrap();
    let placed = cells(&own);
    rustroad_workspace::clock::synthesize(&own.workspace, "rev2", &limits()).unwrap();
    let own_cells = cells(&own);
    // Default: the same unseeded placement exported as a seed ...
    let first = fixture(false);
    place(&first.workspace, "rev1", &limits()).unwrap();
    assert_eq!(cells(&first), placed);
    let seed = {
        let s = read(&first.workspace, &limits()).unwrap();
        rustroad_workspace::placement_seed::from_snapshot(&s).unwrap()
    };
    // ... and placed with `place --seed` before the default clock tree.
    let explicit = fixture(false);
    let file = explicit.root.join("seed.json");
    fs::write(&file, serde_json::to_vec(&seed).unwrap()).unwrap();
    rustroad_workspace::place_with(&explicit.workspace, "rev1", &limits(), None, Some(&file))
        .unwrap();
    // Seeding a legal placement with itself keeps it.
    assert_eq!(cells(&explicit), placed);
    rustroad_workspace::clock::synthesize(&explicit.workspace, "rev2", &limits()).unwrap();
    let explicit_cells = cells(&explicit);
    // The six tree buffers are new cells (generated cells are re-planned).
    let names: std::collections::BTreeSet<&String> = placed.iter().map(|(n, _)| n).collect();
    assert!(own_cells.iter().filter(|(n, _)| !names.contains(n)).count() >= 6);
    assert_eq!(own_cells, explicit_cells);
    let report = |f: &Fixture| {
        let s = read(&f.workspace, &limits()).unwrap();
        let b = s.metadata().physical.as_ref().unwrap();
        let r = b.placement.clone().unwrap();
        (
            r.mode,
            r.hpwl_dbu,
            r.seed.map(|s| (s.seeded, s.unseeded, s.unmatched)),
        )
    };
    assert_eq!(report(&own), report(&explicit));
}

#[test]
fn clock_tree_can_reuse_an_unseeded_placement_as_its_seed() {
    // Five clock sinks, fan-out 2 (six buffers) on a 2 x 50-site fixture;
    // three small workspaces, < 1 MiB each.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.placer = Some(Default::default());
    cfg.clock = Some(ClockConfig {
        max_fanout: 2,
        max_buffers: 16,
        ..regroup_clock(ClockClustering::Hilbert, &[])
    });
    let mut logic = String::from("module chip(input clk, output [4:0] y);\n");
    for i in 0..5 {
        logic.push_str(&format!("BUF s{i}(.A(clk),.Y(y[{i}]));\n"));
    }
    logic.push_str("endmodule\n");
    // Positions of the given logical cells in a snapshot.
    let at = |s: &rustroad_workspace::Snapshot,
              names: &std::collections::BTreeMap<String, [i64; 2]>| {
        let found: std::collections::BTreeMap<String, [i64; 2]> = s
            .metadata()
            .design
            .cells
            .iter()
            .zip(s.records())
            .filter(|(c, _)| names.contains_key(&c.name))
            .map(|(c, r)| (c.name.clone(), [r.x, r.y]))
            .collect();
        assert_eq!(found.len(), names.len());
        found
    };
    let run = |seed_from_placement: bool| {
        let mut c = cfg.clone();
        c.clock.as_mut().unwrap().seed_from_placement = seed_from_placement;
        let f = Fixture::new(&logic, &c);
        widen_input_fixture(&f);
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        // Placed logical cells without generated taps and fillers.
        let before = rustroad_workspace::placement_seed::from_snapshot(&s)
            .unwrap()
            .cells;
        assert!(before.len() >= 5);
        drop(s);
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        let after = at(&s, &before);
        let bundle = s.metadata().physical.as_ref().unwrap();
        // The internal seed is never persisted into the revision.
        assert!(bundle.placement_seed.is_none());
        let report = bundle.placement.clone().unwrap();
        let buffers = bundle.clock_tree.as_ref().unwrap().buffers.len();
        let text = serde_json::to_string(bundle.config.as_ref().unwrap()).unwrap();
        assert_eq!(text.contains("seed_from_placement"), seed_from_placement);
        (before, after, report, buffers)
    };
    let (before, after, report, buffers) = run(true);
    assert_eq!(buffers, 6);
    assert_eq!(report.mode, "seeded_eco_legalize");
    let seed = report.seed.unwrap();
    // Every logical cell is seeded at its placed position; the new buffers
    // are the only unseeded cells and nothing in the seed is left unmatched.
    assert_eq!(seed.seeded, before.len());
    assert_eq!(seed.unseeded, buffers);
    assert_eq!(seed.unmatched, 0);
    let moved: i64 = before
        .iter()
        .map(|(n, p)| (p[0] - after[n][0]).abs() + (p[1] - after[n][1]).abs())
        .sum();
    assert_eq!(moved, seed.total_displacement_dbu);
    // The default keeps the previous behaviour: a fresh unseeded placement.
    let (_, _, plain, buffers) = run(false);
    assert_eq!(buffers, 6);
    assert_ne!(plain.mode, "seeded_eco_legalize");
    assert!(plain.seed.is_none());
    // Repeating the opt-in run is deterministic.
    let (b2, a2, r2, _) = run(true);
    assert_eq!((b2, a2), (before, after));
    assert_eq!(r2.hpwl_dbu, report.hpwl_dbu);
}

#[test]
fn rebuilt_root_buffer_starts_at_the_gate_only_when_asked() {
    // A gate at the left end drives five sinks at the right end of a 2 x 50
    // site row pair (six buffers, fan-out 2); two small workspaces, < 1 MiB.
    // Without the option the rebuilt root targets its neighbours' mean, i.e.
    // the sink side; with it, the gate's seed.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.placer = Some(Default::default());
    cfg.clock = Some(ClockConfig {
        extra_ports: Vec::new(),
        max_padded_utilization_milli: None,
        defer_seeded_detail: false,
        root_net: Some("gated".into()),
        max_fanout: 2,
        max_buffers: 16,
        ..regroup_clock(ClockClustering::Hilbert, &[])
    });
    let mut logic = String::from(
        "module chip(input clk, output [4:0] y); wire gated; BUF gate(.A(clk),.Y(gated));\n",
    );
    for i in 0..5 {
        logic.push_str(&format!("BUF s{i}(.A(gated),.Y(y[{i}]));\n"));
    }
    logic.push_str("endmodule\n");
    let first = Fixture::new(&logic, &cfg);
    widen_input_fixture(&first);
    first.import().unwrap();
    place(&first.workspace, "rev1", &limits()).unwrap();
    rustroad_workspace::clock::synthesize(&first.workspace, "rev2", &limits()).unwrap();
    let snapshot = read(&first.workspace, &limits()).unwrap();
    let mut seed = rustroad_workspace::placement_seed::from_snapshot(&snapshot).unwrap();
    drop(snapshot);
    seed.clock_sinks.clear();
    seed.cells.insert("gate".into(), [5_000, 5_000]);
    for i in 0..5 {
        seed.cells
            .insert(format!("s{i}"), [45_000 + 2_000 * i, 7_000]);
    }
    let run = |at_driver: bool| {
        let mut c = cfg.clone();
        c.clock.as_mut().unwrap().root_at_driver = at_driver;
        let f = Fixture::new(&logic, &c);
        widen_input_fixture(&f);
        f.import().unwrap();
        let file = f.root.join("seed.json");
        fs::write(&file, serde_json::to_vec(&seed).unwrap()).unwrap();
        rustroad_workspace::place_with(&f.workspace, "rev1", &limits(), None, Some(&file)).unwrap();
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        let bundle = s.metadata().physical.as_ref().unwrap();
        let report = bundle.clock_tree.clone().unwrap();
        assert!(!report.seed_order);
        let root = report.buffers.last().unwrap().clone();
        let x = |name: &str| {
            s.metadata()
                .design
                .cells
                .iter()
                .zip(s.records())
                .find(|(c, _)| c.name == name)
                .unwrap()
                .1
                .x
        };
        (report.root_at_driver, x(&root) - x("gate"))
    };
    let (flag, apart) = run(false);
    assert!(!flag);
    assert!(apart > 20_000, "default root follows its children: {apart}");
    let (flag, apart) = run(true);
    assert!(flag);
    assert!(apart.abs() <= 3_000, "root beside its gate: {apart}");
}

#[test]
fn regroup_keeps_a_seed_partition_that_covers_the_level_exactly() {
    // Same 17-cell, 2 x 50-site fixture as the Hilbert regroup test, three
    // workspaces; < 1 MiB each.
    let mut cfg = config();
    cfg.max_added_cells = 128;
    cfg.placer = Some(Default::default());
    cfg.clock = Some(regroup_clock(ClockClustering::Hilbert, &["native_fanout_"]));
    let mut logic = String::from(
        "module chip(input a, input clk, output [5:0] y, output k);\n\
         wire n0, n1;\n\
         BUF native_fanout_0_0_0(.A(a),.Y(n0)); BUF native_fanout_0_0_1(.A(a),.Y(n1));\n\
         BUF c0(.A(clk),.Y(k));\n",
    );
    for i in 0..6 {
        let n = if i % 2 == 0 { "n0" } else { "n1" };
        logic.push_str(&format!("BUF s{i}(.A({n}),.Y(y[{i}]));\n"));
    }
    logic.push_str("endmodule\n");
    let run = |seed: Option<&rustroad_workspace::physical::PlacementSeed>| {
        let f = Fixture::new(&logic, &cfg);
        widen_input_fixture(&f);
        f.import().unwrap();
        let file = f.root.join("seed.json");
        if let Some(seed) = seed {
            fs::write(&file, serde_json::to_vec(seed).unwrap()).unwrap();
        }
        rustroad_workspace::place_with(
            &f.workspace,
            "rev1",
            &limits(),
            None,
            seed.map(|_| file.as_path()),
        )
        .unwrap();
        rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
        let s = read(&f.workspace, &limits()).unwrap();
        let bundle = s.metadata().physical.as_ref().unwrap();
        let report = bundle.clock_tree.clone().unwrap();
        let mut groups = std::collections::BTreeMap::<String, Vec<String>>::new();
        for i in &bundle.netlist.instances {
            if let Some(verilog::Expr::Ident(n)) = i
                .connections
                .iter()
                .find(|c| c.pin == "A")
                .map(|c| &c.signal)
                && i.name.starts_with('s')
            {
                groups.entry(n.clone()).or_default().push(i.name.clone());
            }
        }
        let seed = rustroad_workspace::placement_seed::from_snapshot(&s).unwrap();
        drop(s);
        (report, groups, seed)
    };
    let (report, groups, mut seed) = run(None);
    assert_eq!(report.seed_regrouped, 0);
    assert_eq!(seed.regroup.len(), 2);
    for (buffer, net) in [("native_fanout_0_0_0", "n0"), ("native_fanout_0_0_1", "n1")] {
        let mut names: Vec<String> = seed.regroup[buffer].iter().map(|s| s[0].clone()).collect();
        names.sort();
        assert_eq!(names, groups[net], "{buffer}");
        assert!(seed.regroup[buffer].iter().all(|s| s[1] == "A"));
    }
    // Swap one sink: a partition the geometry did not choose, sizes kept.
    let first = seed
        .regroup
        .get_mut("native_fanout_0_0_0")
        .unwrap()
        .pop()
        .unwrap();
    let second = seed
        .regroup
        .get_mut("native_fanout_0_0_1")
        .unwrap()
        .pop()
        .unwrap();
    seed.regroup
        .get_mut("native_fanout_0_0_0")
        .unwrap()
        .push(second);
    seed.regroup
        .get_mut("native_fanout_0_0_1")
        .unwrap()
        .push(first);
    let expected: Vec<Vec<String>> = ["native_fanout_0_0_0", "native_fanout_0_0_1"]
        .iter()
        .map(|b| {
            let mut v: Vec<String> = seed.regroup[*b].iter().map(|s| s[0].clone()).collect();
            v.sort();
            v
        })
        .collect();
    let (report, groups, _) = run(Some(&seed));
    assert_eq!(report.seed_regrouped, 2);
    assert_eq!(groups["n0"], expected[0]);
    assert_eq!(groups["n1"], expected[1]);
    // A partition naming another sink falls back to the Hilbert regroup.
    seed.regroup.get_mut("native_fanout_0_0_0").unwrap()[0][0] = "absent".into();
    assert_eq!(run(Some(&seed)).0.seed_regrouped, 0);
    seed.regroup.get_mut("native_fanout_0_0_0").unwrap()[0] =
        seed.regroup["native_fanout_0_0_1"][0].clone();
    assert!(seed.validate().is_err(), "repeated regrouped sink");
}

#[test]
fn placement_blockages_keep_every_placed_cell_out_and_need_the_analytic_placer() {
    let f = tapped_fixture();
    let mut cfg = config();
    cfg.tap = Some(TapConfig {
        pattern: None,
        body_view: Default::default(),
        cell: "TAP".into(),
        max_gap: 3000,
        well_layer: "NW".into(),
        substrate_layer: "PW".into(),
    });
    // The right 4 of 10 sites in both rows are closed to placed cells.
    let blocked = rustroad_core::Rect {
        lx: 11_000,
        ly: 5_000,
        ux: 15_000,
        uy: 9_000,
    };
    cfg.placement_blockages = vec![blocked];
    fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    assert!(matches!(f.import(), Err(Error::Invalid(m)) if m.contains("analytic placer")));
    cfg.placer = Some(Default::default());
    fs::write(&f.config_path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let s = read(&f.workspace, &limits()).unwrap();
    let bundle = s.metadata().physical.as_ref().unwrap();
    let generated: std::collections::HashSet<&str> = bundle
        .generated_fillers
        .iter()
        .chain(&bundle.generated_taps)
        .map(String::as_str)
        .collect();
    let mut placed = 0;
    for (cell, p) in s.metadata().design.cells.iter().zip(s.records()) {
        if generated.contains(cell.name.as_str()) {
            continue;
        }
        placed += 1;
        assert!(
            p.x + p.width <= blocked.lx,
            "{} at x {} enters the blockage",
            cell.name,
            p.x
        );
    }
    assert!(placed >= 3);
}

#[test]
fn clock_tree_accepts_extra_sink_pins_for_mixed_edge_flops() {
    let mut c = config();
    c.clock = Some(ClockConfig {
        extra_ports: Vec::new(),
        max_padded_utilization_milli: None,
        defer_seeded_detail: false,
        root_net: None,
        port: "clk".into(),
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
        sink_pin: "CLK".into(),
        extra_sink_pins: vec!["CLKN".into()],
        max_fanout: 2,
        max_buffers: 32,
        max_work: 1000,
        level_cells: Vec::new(),
        level_fanout: Vec::new(),
        root_at_driver: false,
        clustering: Default::default(),
        regroup_prefixes: Vec::new(),
        seed_from_placement: false,
    });
    let f = Fixture::new(
        "module chip(input clk, input d, output q0, output q1, output q2); DFFP r0(.CLK(clk),.D(d),.Q(q0)); DFFN r1(.CLKN(clk),.D(d),.Q(q1)); DFFN r2(.CLKN(clk),.D(d),.Q(q2)); endmodule",
        &c,
    );
    let mut lef = library().replace("END LIBRARY\n", "");
    for (name, cpin) in [("DFFP", "CLK"), ("DFFN", "CLKN")] {
        lef.push_str(&format!(
            "MACRO {name}\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n\
             PIN {cpin} DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.2 0.4 0.4 0.6 ; END END {cpin}\n\
             PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 0.4 0.7 0.6 ; END END D\n\
             PIN Q DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Q\n\
             PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n\
             PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n\
             END {name}\n"
        ));
    }
    lef.push_str("END LIBRARY\n");
    fs::write(&f.sources.cell_lef, lef).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    let report = bundle.clock_tree.as_ref().unwrap();
    assert_eq!(report.sinks.len(), 3);
    assert!(
        report
            .sinks
            .iter()
            .any(|s| s.instance == "r0" && s.pin == "CLK")
    );
    assert!(
        report
            .sinks
            .iter()
            .any(|s| s.instance == "r1" && s.pin == "CLKN")
    );
    assert!(
        report
            .sinks
            .iter()
            .any(|s| s.instance == "r2" && s.pin == "CLKN")
    );
    assert_eq!(report.root_net, None);
}

#[test]
fn clock_tree_steps_behind_single_clock_root_inverter() {
    let mut c = config();
    c.clock = Some(ClockConfig {
        extra_ports: Vec::new(),
        max_padded_utilization_milli: None,
        defer_seeded_detail: false,
        root_net: None,
        port: "clk".into(),
        cell: "BUF".into(),
        input_pin: "A".into(),
        output_pin: "Y".into(),
        sink_pin: "CLK".into(),
        extra_sink_pins: Vec::new(),
        max_fanout: 2,
        max_buffers: 32,
        max_work: 1000,
        level_cells: Vec::new(),
        level_fanout: Vec::new(),
        root_at_driver: false,
        clustering: Default::default(),
        regroup_prefixes: Vec::new(),
        seed_from_placement: false,
    });
    let f = Fixture::new(
        "module chip(input clk, input d, output q0, output q1, output q2); wire n0; INV g0(.A(clk),.Y(n0)); DFFP r0(.CLK(n0),.D(d),.Q(q0)); DFFP r1(.CLK(n0),.D(d),.Q(q1)); DFFP r2(.CLK(n0),.D(d),.Q(q2)); endmodule",
        &c,
    );
    let mut lef = library().replace("END LIBRARY\n", "");
    lef.push_str(
        "MACRO INV\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n\
         PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n\
         PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n\
         PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n\
         PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n\
         END INV\n\
         MACRO DFFP\nCLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n\
         PIN CLK DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.2 0.4 0.4 0.6 ; END END CLK\n\
         PIN D DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 0.4 0.7 0.6 ; END END D\n\
         PIN Q DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Q\n\
         PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\n\
         PIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n\
         END DFFP\n\
         END LIBRARY\n",
    );
    fs::write(&f.sources.cell_lef, lef).unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    assert!(rustroad_workspace::clock::synthesize(&f.workspace, "rev2", &limits()).is_err());
    let liberty = f.root.join("cells.lib");
    let synth = || {
        rustroad_workspace::clock::synthesize_with_liberty(
            &f.workspace,
            "rev2",
            &limits(),
            None,
            Some(&liberty),
        )
    };
    for function in ["0", "A ^ A", "B", "!(A)"] {
        fs::write(
            &liberty,
            format!(
                r#"library (test) {{ cell (INV) {{
            pin(A) {{ direction : input; }}
            pin(Y) {{ direction : output; function : "{function}"; }}
        }} }}"#
            ),
        )
        .unwrap();
        if function == "!(A)" {
            synth().unwrap();
        } else {
            assert!(synth().is_err());
        }
    }
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    let report = bundle.clock_tree.as_ref().unwrap();
    assert!(report.root_function.as_ref().unwrap().inverted);
    assert_eq!(report.root_net.as_deref(), Some("n0"));
    assert_eq!(report.sinks.len(), 3);
    // Inverter remains wired clk -> n0, and clock buffers tap n0 (never bypassing clk).
    let inv = bundle
        .netlist
        .instances
        .iter()
        .find(|i| i.name == "g0")
        .unwrap();
    assert_eq!(
        inv.connections[0].signal,
        verilog::Expr::Ident("clk".into())
    );
    assert_eq!(inv.connections[1].signal, verilog::Expr::Ident("n0".into()));
    assert!(
        bundle
            .netlist
            .instances
            .iter()
            .filter(|i| i.name.starts_with("rr_clkbuf_"))
            .any(|i| i
                .connections
                .iter()
                .any(|p| p.pin == "A" && p.signal == verilog::Expr::Ident("n0".into())))
    );
    assert!(
        !bundle
            .netlist
            .instances
            .iter()
            .filter(|i| i.name.starts_with("rr_clkbuf_"))
            .any(|i| i
                .connections
                .iter()
                .any(|p| p.pin == "A" && p.signal == verilog::Expr::Ident("clk".into())))
    );
}

#[test]
fn analog_and_explicit_classes_exclude_input_trees() {
    use rustroad_core::connectivity::NetClass;
    for explicit in [false, true] {
        let mut cfg = config();
        cfg.input_buffer = Some(input_policy());
        let f = Fixture::new(&input_logic(17), &cfg);
        widen_input_fixture(&f);
        if explicit {
            let mut floor: serde_json::Value =
                serde_json::from_slice(&fs::read(&f.sources.floorplan).unwrap()).unwrap();
            floor["net_classes"] = serde_json::json!({"a":"analog_signal"});
            fs::write(&f.sources.floorplan, serde_json::to_vec(&floor).unwrap()).unwrap();
        } else {
            fs::write(
                &f.sources.cell_lef,
                library().replacen("USE SIGNAL", "USE ANALOG", 1),
            )
            .unwrap();
        }
        let summary = f.import().unwrap();
        assert_eq!(summary.inserted_input_buffers, Some(0));
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let c = &snapshot.metadata().physical.as_ref().unwrap().connectivity;
        let index = c.nets.iter().position(|n| n.name == "a").unwrap();
        assert_eq!(c.net_classes()[index], NetClass::AnalogSignal);
        if !explicit {
            assert_eq!(c.nets[index].use_, PinUse::Analog);
        }
    }
}

#[test]
fn only_resolved_and_analog_nets_accept_multiple_drivers_and_inout() {
    let logic = "module chip(inout a, output y); BUF b(.A(a),.Y(y)); BUF c(.A(a),.Y(y)); endmodule";
    let f = Fixture::new(logic, &config());
    assert!(f.import().is_err());
    let mut floor: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.sources.floorplan).unwrap()).unwrap();
    floor["net_classes"] = serde_json::json!({"a":"resolved_bidirectional","y":"analog_signal"});
    fs::write(&f.sources.floorplan, serde_json::to_vec(&floor).unwrap()).unwrap();
    f.import().unwrap();
    let f = Fixture::new(logic, &config());
    fs::write(
        &f.sources.cell_lef,
        library().replacen("USE SIGNAL", "USE ANALOG", 2),
    )
    .unwrap();
    f.import().unwrap();
}

#[test]
fn automatic_io_replays_as_one_fixed_pass_after_instance_shuffle() {
    // Includes both literal sources and asymmetric LEF pin rectangles.
    let mut cfg = config();
    cfg.placer = Some(rustroad_core::place::PlaceConfig {
        optimize_io: true,
        electrostatic: Some(rustroad_core::place::ElectrostaticConfig {
            overflow_target_milli: Some(70),
            max_iterations: 6,
            max_evaluations: 24,
            max_fillers: 64,
            workers: 1,
            ..Default::default()
        }),
        ..Default::default()
    });
    let solve = |text: &str, cfg: &PhysicalConfig| {
        let f = Fixture::new(text, cfg);
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let bundle = snapshot.metadata().physical.as_ref().unwrap();
        let mut bytes = Vec::new();
        snapshot.export_def(&mut bytes).unwrap();
        (
            bytes,
            bundle.placement.clone().unwrap(),
            bundle.config.clone().unwrap(),
        )
    };
    // Each net has just one cell terminal. The floating solution has
    // zero wire cost, yet both ports must contribute real fixed endpoints
    // to the second pass. Changing the port order cannot move those pins.
    let (_, one, planned) = solve(
        "module chip(input a, output y); BUF b(.A(a),.Y(y)); endmodule",
        &cfg,
    );
    assert_eq!(one.io_pass.unwrap().hpwl_dbu, 0);
    assert!(one.hpwl_dbu > 0);
    let plan = planned.io_plan.unwrap();
    assert_eq!(plan.targets.len(), 2);
    let (_, _, reordered) = solve(
        "module chip(output y, input a); BUF b(.A(a),.Y(y)); endmodule",
        &cfg,
    );
    assert_eq!(reordered.io_plan.unwrap(), plan);
    let (definition, report, mut fixed) = solve(LOGIC, &cfg);
    assert!(report.io_pass.is_some());
    assert!(fixed.io_plan.is_some());
    assert_eq!(cfg.placer, fixed.placer);
    let shuffled = "module chip(input a, output y, output h, output l);\n\
        BUF b2 (.A(1'b0), .Y(l)); BUF b0 (.A(a), .Y(y)); BUF b1 (.A(1'b1), .Y(h));\nendmodule\n";
    assert_eq!(definition, solve(shuffled, &cfg).0);
    fixed.placer.as_mut().unwrap().optimize_io = false;
    let (replay, single, _) = solve(shuffled, &fixed);
    assert!(single.io_pass.is_none());
    assert_eq!(report.work, single.work + report.io_pass.unwrap().work);
    assert_eq!(report.hpwl_dbu, single.hpwl_dbu);
    assert_eq!(replay, definition);
}

#[test]
fn legal_tie_copies_and_their_sink_groups_survive_reversed_instance_order() {
    let mut cfg = config();
    cfg.placer = Some(Default::default());
    cfg.max_tie_fanout = 2;
    let solve = |order: [usize; 4]| {
        let mut verilog = String::from(
            "module chip(output a,output b,output c,output d); wire k; HI source(.Y(k)); ",
        );
        for i in order {
            let output = ["a", "b", "c", "d"][i];
            verilog.push_str(&format!("BUF b{i}(.A(k),.Y({output})); "));
        }
        verilog.push_str("endmodule");
        let f = Fixture::new(&verilog, &cfg);
        f.import().unwrap();
        place(&f.workspace, "rev1", &limits()).unwrap();
        let snapshot = read(&f.workspace, &limits()).unwrap();
        let bundle = snapshot.metadata().physical.as_ref().unwrap();
        assert_eq!(bundle.ties.as_ref().unwrap().new_cells, 1);
        let mut bytes = Vec::new();
        snapshot.export_def(&mut bytes).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("rr_tie_copy_"));
        bytes
    };
    assert_eq!(solve([0, 1, 2, 3]), solve([3, 2, 1, 0]));
}

#[test]
fn separate_clock_sources_keep_their_own_depth_and_macro_loads() {
    let mut c = config();
    c.clock = Some(ClockConfig {
        extra_ports: vec!["slow".into()],
        extra_sink_pins: vec!["A_CLK".into()],
        max_fanout: 2,
        ..regroup_clock(ClockClustering::Hilbert, &[])
    });
    let f = Fixture::new(
        "module chip(input clk, input slow, output z, output x, output y, output h);
        BUF rr_clkbuf_0(.A(clk),.Y(z)); BUF b1(.A(clk),.Y(x)); BUF b2(.A(clk),.Y(y));
        SRAM bank(.A_CLK(slow),.Y(h)); endmodule",
        &c,
    );
    let lib = library();
    let part = lib
        .split_once("MACRO BUF")
        .unwrap()
        .1
        .split_once("END BUF")
        .unwrap()
        .0;
    let ram = part
        .replace("PIN A ", "PIN A_CLK ")
        .replace("END END A\n", "END END A_CLK\n");
    fs::write(
        &f.sources.cell_lef,
        lib.replace(
            "END LIBRARY",
            &format!("MACRO SRAM{ram}END SRAM\nEND LIBRARY"),
        ),
    )
    .unwrap();
    f.import().unwrap();
    place(&f.workspace, "rev1", &limits()).unwrap();
    let sdc = f.root.join("cts.sdc");
    let fast = "create_clock -period 10 [get_ports clk]\n";
    fs::write(&sdc, fast).unwrap();
    let run = || {
        rustroad_workspace::clock::synthesize_with_sdc(&f.workspace, "rev2", &limits(), Some(&sdc))
    };
    assert!(run().is_err());
    assert_eq!(f.head(), "rev2\n");
    fs::write(
        &sdc,
        format!("create_clock -period 17 [get_ports slow]\n{fast}"),
    )
    .unwrap();
    run().unwrap();
    let snapshot = read(&f.workspace, &limits()).unwrap();
    let bundle = snapshot.metadata().physical.as_ref().unwrap();
    let tree = bundle.clock_tree.as_ref().unwrap();
    let domains = tree
        .domains
        .iter()
        .map(|d| (d.port.as_str(), d.sinks, d.buffers, d.levels))
        .collect::<Vec<_>>();
    assert_eq!(domains, [("clk", 3, 3, 2), ("slow", 1, 1, 1)]);
    assert_eq!(tree.sinks[3].pin, "A_CLK");
    assert_eq!(
        tree.constraints.as_ref().unwrap().extra_clocks[0].period_ns,
        17.
    );
    assert_eq!(
        tree.buffers,
        ["rr_clkbuf_1", "rr_clkbuf_2", "rr_clkbuf_3", "rr_clkbuf_4"]
    );
    for (name, src) in [("rr_clkbuf_3", "clk"), ("rr_clkbuf_4", "slow")] {
        let cell = bundle
            .netlist
            .instances
            .iter()
            .find(|i| i.name == name)
            .unwrap();
        assert!(
            cell.connections
                .iter()
                .any(|c| c.pin == "A" && matches!(&c.signal,verilog::Expr::Ident(n) if n==src))
        );
    }
}
