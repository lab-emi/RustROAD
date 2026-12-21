// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustroad_render::*;
use std::time::Instant;

#[test]
#[cfg(feature = "gpu")]
fn gpu_readback_matches_cpu() {
    let mut gpu = match GpuSceneRenderer::new_headless() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("GPU unavailable: {e}");
            return;
        }
    };
    let s = build_synthetic_stress_scene(10_000, 16, 42);
    let (w, h) = (1441, 949);
    let cam = Camera2D::fit_rect(s.die_area, w as f32, h as f32, 0.07);
    let mut v = VisibilityMask {
        active_heatmap: HeatmapKind::PlacementDensity,
        show_cts: true,
        show_flylines: true,
        selected_cell: Some(50),
        ..Default::default()
    };
    v.sync_to_scene(&s);
    for theme in [RenderTheme::SignalForgeDark, RenderTheme::PaperLight] {
        for isolated in [false, true] {
            v.die_core = !isolated;
            v.rows = !isolated;
            v.active_heatmap = if isolated {
                HeatmapKind::None
            } else {
                HeatmapKind::PlacementDensity
            };
            let (cpu, stats) = render_cpu_rgba(&s, &cam, w, h, &v, theme).unwrap();
            let (pixels, gstats) = gpu.render_headless_rgba(&s, w, h, &cam, &v, theme).unwrap();
            assert_ne!(gstats.backend, "cpu");
            assert_eq!(gstats.draw_cells, stats.draw_cells);
            let iou = compute_rgba_iou(&cpu, &pixels, theme.palette().bg);
            let mae = cpu
                .iter()
                .zip(&pixels)
                .map(|(a, b)| a.abs_diff(*b) as u64)
                .sum::<u64>() as f64
                / cpu.len() as f64;
            eprintln!(
                "{theme:?} isolated={isolated} IoU={:.6}% MAE={mae:.5}",
                iou * 100.
            );
            assert!(iou >= 0.985 && mae < 2.);
        }
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "600 synchronized frames per scene on Apple M6 Metal, run with --release --ignored"]
fn retina_metal_gate() {
    let mut gpu = GpuSceneRenderer::new_headless().unwrap();
    assert_eq!(gpu.backend_name(), "Metal");
    assert!(gpu.adapter_name().contains("Apple M6"));
    let mut passed = true;
    for (count, limit) in [(100_000, 4.), (526_000, 8.3)] {
        let now = Instant::now();
        let s = build_synthetic_stress_scene(count, 16, 42);
        let ms = now.elapsed().as_secs_f64() * 1000.;
        let mut v = VisibilityMask::default();
        v.sync_to_scene(&s);
        let r = gpu
            .bench_frames(&s, 3024, 1964, 600, &v, RenderTheme::SignalForgeDark)
            .unwrap();
        eprintln!("generation {ms:.3} ms, {r:?}");
        passed &= ms < if count == 100_000 { 500. } else { 2000. };
        passed &= r.p50_ms <= limit && r.layer_toggle_ms < 2.;
    }
    assert!(passed, "generation, frame or toggle budget exceeded");
}

use rustroad_core::{Limits, Orientation, Rect};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "rr-render-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let p = self.0.join(name);
        fs::write(&p, data).unwrap();
        p
    }
    fn json(&self, value: serde_json::Value) -> PathBuf {
        self.put("report.json", serde_json::to_vec(&value).unwrap())
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn owned_revisions_release_lock_and_preserve_macro_positions() {
    use rustroad_core::{Cell, Design, Row, Site, fixed::FixedPlacement};
    use rustroad_workspace::{commit_fixed_placements, init, place};
    let temp = Temp::new();
    let ws = temp.0.join("db");
    let limits = Limits::default();
    let core = Rect {
        lx: 100,
        ly: 100,
        ux: 2100,
        uy: 900,
    };
    let fixed = FixedPlacement {
        x: 400,
        y: 400,
        orientation: Orientation::FS,
        halo: 50,
    };
    let design = Design {
        name: "chip".into(),
        units_per_micron: 1000,
        die_area: Rect {
            lx: 0,
            ly: 0,
            ux: 2200,
            uy: 1000,
        },
        core_area: core,
        site: Site {
            name: "site".into(),
            width: 50,
            height: 100,
        },
        rows: (0..8)
            .map(|i| Row {
                x_start: 100,
                x_end: 2100,
                y: 100 + 100 * i,
                orientation: if i % 2 == 0 {
                    Orientation::FS
                } else {
                    Orientation::N
                },
            })
            .collect(),
        cells: vec![
            Cell {
                name: "U1".into(),
                master: "DFF".into(),
                width: 150,
                height: 100,
                fixed: None,
            },
            Cell {
                name: "ADC".into(),
                master: "virtual_adc".into(),
                width: 300,
                height: 300,
                fixed: Some(fixed),
            },
        ],
    };
    let first = init(&ws, "rev0", design, &limits).unwrap();
    let placed = place(&ws, &first.revision, &limits).unwrap();
    let a = load_scene_from_workspace(&ws, None, &limits).unwrap();
    assert_eq!(a.rows.len(), 8);
    assert_eq!(a.cells[0].orientation, Orientation::FS);
    assert_eq!(a.cells[0].role, CellRole::Sequential);
    assert_eq!(a.cells[1].role, CellRole::VirtualMacro);
    assert_eq!(a.blockages[0].rect.lx, 350);
    assert_eq!(a.qor.macros, 1);
    assert_eq!(a.qor.utilization_pct, 6.5625);
    // Acquire the exclusive lock from another thread while retaining and subsequently querying a.
    let moved = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                commit_fixed_placements(
                    &ws,
                    &placed.revision,
                    &BTreeMap::from([("ADC".into(), Some(FixedPlacement { x: 1100, ..fixed }))]),
                    &limits,
                )
            })
            .join()
            .unwrap()
            .unwrap()
    });
    place(&ws, &moved.revision, &limits).unwrap();
    let b = load_scene_from_workspace(&ws, None, &limits).unwrap();
    let old = load_scene_from_workspace(&ws, Some(&a.revision), &limits).unwrap();
    assert_eq!(old.cells[1].rect, a.cells[1].rect);
    let delta = compute_revision_delta(&a, &b);
    assert_eq!(delta.max_displacement_dbu, 700);
    assert_eq!(delta.mean_displacement_dbu, 700.);
    assert_eq!(delta.displacements.len(), 1);
    assert_eq!(delta.displacements[0].cell_name, "ADC");
}

const DEF: &str = r#"VERSION 5.8 ; DESIGN demo ; UNITS DISTANCE MICRONS 1000 ;
DIEAREA ( -500 -500 ) ( 20500 12500 ) ;
ROW bottom site 0 0 N DO 20 BY 1 STEP 1000 0 ;
ROW top site 0 2000 FS DO 20 BY 1 STEP 1000 0 ;
COMPONENTS 2 ;
- x NAND + PLACED ( 1000 2000 ) FS ;
- ram BLOCK + FIXED ( 13000 1000 ) N + HALO 10 20 30 40 ;
END COMPONENTS
PINS 1 ;
- pad + NET sig + DIRECTION INPUT + USE ANALOG + LAYER M1 ( -25 -25 ) ( 25 25 ) + FIXED ( 0 1000 ) N ;
END PINS
SPECIALNETS 1 ;
- VDD + USE POWER + ROUTED M2 160 ( 100 0 ) ( * 11000 ) V12 ;
END SPECIALNETS
NETS 2 ;
- sig ( PIN pad ) ( x A ) + ROUTED M1 ( 0 1000 ) ( 2000 * ) V12 NEW M2 ( 2000 1000 ) ( * 3000 ) ;
- clock ( x Y ) ( ram CLK ) + USE CLOCK + ROUTED M1 ( 2000 3000 ) ( 15000 * ) ;
END NETS
BLOCKAGES 1 ; - LAYER M2 RECT ( 5000 2000 ) ( 6000 3000 ) ; END BLOCKAGES
END DESIGN"#;

#[test]
fn standalone_def_lef_and_rejections() {
    let temp = Temp::new();
    let lef = temp.put(
        "lib.lef",
        r#"VERSION 5.8 ;
LAYER M1 TYPE ROUTING ; DIRECTION HORIZONTAL ; PITCH 0.4 ; WIDTH 0.1 ; END M1
SITE site CLASS CORE ; SIZE 1 BY 2 ; END site
MACRO NAND CLASS CORE ; ORIGIN 0 0 ; SIZE 2 BY 2 ; SITE site ; END NAND
MACRO BLOCK CLASS BLOCK ; ORIGIN 0 0 ; SIZE 4 BY 3 ; END BLOCK
END LIBRARY"#,
    );
    let def = temp.put("placed.def", DEF);
    let s = load_scene_from_def_lef(&def, &[lef]).unwrap();
    assert_eq!(s.design_name, "demo");
    assert_eq!(s.cells.len(), 2);
    assert_eq!(s.rows.len(), 2);
    assert_eq!(s.site_width, 1000);
    assert_eq!(s.cells[0].rect.ux, 3000);
    assert_eq!(s.cells[0].orientation, Orientation::FS);
    assert_eq!(s.cells[1].role, CellRole::Macro);
    assert_eq!(s.io_pins[0].rect.lx, -25);
    assert!(s.io_pins[0].is_analog);
    assert_eq!(s.wires.len(), 3);
    assert_eq!(s.vias.len(), 1);
    assert_eq!(s.wires[0].rect.uy - s.wires[0].rect.ly, 100);
    assert!(s.wires[0].is_analog && s.wires[2].is_clock);
    assert_eq!(s.pdn.len(), 2);
    assert!(s.pdn[1].is_via);
    assert_eq!(s.blockages.len(), 2);
    assert_eq!(s.qor.routed_nets, 2);
    assert_eq!(s.qor.wire_length_dbu, 17000);
    assert_eq!(s.nets[0].hpwl_dbu, 4000);
    assert_eq!(s.overlays.flylines.len(), 1);
    assert!(load_scene_from_def_lef(&def, &[temp.put("bad.lef", "MACRO bad")]).is_err());
    assert!(load_scene_from_def_lef(&temp.0.join("missing"), &[]).is_err());
    for bad in [
        String::from("not DEF"),
        DEF.replace("END DESIGN", ""),
        DEF.replace("COMPONENTS 2", "COMPONENTS 5"),
        DEF.replace("DO 20", "DO 999999999"),
        DEF.replace("1000 2000", "oops 2000"),
        DEF.replace("20500 12500", "-550 12500"),
    ] {
        assert!(load_scene_from_def_lef(&temp.put("bad.def", bad), &[]).is_err());
    }
    let huge = temp.0.join("huge.def");
    fs::File::create(&huge)
        .unwrap()
        .set_len((128 << 20) + 1)
        .unwrap();
    assert!(matches!(
        load_scene_from_def_lef(&huge, &[]),
        Err(RenderError::Budget(_))
    ));
}

#[test]
fn all_overlays_and_report_variants() {
    use rustroad_ir::{
        IrLimits,
        em::check_em,
        loads::CurrentLoads,
        mesh::{MESH_SCHEMA, MeshSpec, extract_mesh},
        overlay::build_overlay,
        solver::{IrSolverKind, solve},
        tech::IrTech,
    };
    let tmp = Temp::new();
    let mut scene = build_synthetic_stress_scene(2048, 8, 7);
    let o = &scene.overlays;
    let density = o.density.as_ref().unwrap();
    assert_eq!(density.threshold, Some(85.));
    assert!(
        density
            .tiles
            .iter()
            .all(|t| (0.0..=1.0).contains(&t.normalized))
    );
    assert!(o.congestion.as_ref().unwrap().max_value > 0.);
    let cts = o.cts.as_ref().unwrap();
    assert_eq!(cts.arrival_histogram.len(), 10);
    assert_eq!(
        cts.arrival_histogram
            .iter()
            .map(|t| t.1 as usize)
            .sum::<usize>(),
        cts.sink_count
    );
    assert!(cts.max_skew_proxy > 0. && cts.buffer_count > 1);
    assert!(o.flylines.iter().any(|b| b.is_analog && b.bit_width > 1));
    let limits = IrLimits::default();
    let tech = IrTech::builtin_pdk("ihp", &limits).unwrap();
    let spec: MeshSpec = serde_json::from_value(json!({"schema":MESH_SCHEMA,"dbu_per_micron":1000,
        "segments":[{"layer":"Metal1","start":[12000,12000],"end":[22000,12000],"width":200}],
        "pads":[{"layer":"Metal1","at_dbu":[12000,12000]}]}))
    .unwrap();
    let mesh = extract_mesh(&spec, &tech, None, &limits).unwrap();
    let loads = CurrentLoads {
        per_node_a: vec![0., 0.002],
        total_power_w: 0.002,
    };
    let solution = solve(&mesh, &loads, 1., IrSolverKind::Auto, None, &limits).unwrap();
    let em = check_em(&mesh, &tech, &solution).unwrap();
    assert!(!em.is_empty());
    let overlay = build_overlay(&mesh, Some(&solution), &em, Some(0.005)).unwrap();
    let ir = tmp.0.join("overlay.json");
    overlay.write_json(&ir).unwrap();
    attach_ir_overlay_json(&mut scene, &ir).unwrap();
    assert_eq!(scene.overlays.ir_drop.as_ref().unwrap().tiles.len(), 2);
    assert!((scene.qor.max_ir_mv.unwrap() - 11.).abs() < 1e-8);
    assert!(scene.overlays.em_util.as_ref().unwrap().max_value > 100.);
    let sta=tmp.json(json!({"paths":[{"startpoint":"U1/Q","endpoint":"U2/D","slack":-0.2,"capture_clock":"clk",
        "points":[{"pin":"U1/Q","cell":"DFF"},{"pin":"U2/D","incr":0.1}]}],"setup":{"wns":-0.2,"tns":-0.35}}));
    attach_timing_report_json(&mut scene, &sta).unwrap();
    assert_eq!(scene.qor.tns_ns, Some(-0.35));
    assert_eq!(scene.overlays.timing_paths[0].points.len(), 2);
    let path=tmp.json(json!({"critical_paths":[{"startpoint":"U1","endpoint":"U2","slack_ns":-0.3,
        "stages":[{"inst_name":"U1","pin_name":"Q"},{"inst_name":"U2","pin_name":"D","arrival_ns":1.1}]}]}));
    attach_timing_report_json(&mut scene, &path).unwrap();
    assert_eq!(scene.qor.wns_ns, Some(-0.3));
    assert_eq!(scene.qor.tns_ns, Some(-0.3));
    let r = scene.find_cell_by_name("U1").unwrap().rect;
    assert_eq!(
        scene.overlays.timing_paths[0].points[0].pos_dbu,
        [r.lx.midpoint(r.ux), r.ly.midpoint(r.uy)]
    );
    let plan=tmp.json(json!({"instance":"U_MACRO_0","pins":[{"name":"Q","before":[12000,13000],"after":{"x":20000,"y":18000},"hpwl_delta_dbu":-100}]}));
    attach_pin_plan_json(&mut scene, &plan).unwrap();
    assert_eq!(scene.overlays.pin_migrations[0].delta_hpwl_dbu, -100);
    let ant = tmp.json(
        json!({"violations":[{"net":"n1","layer":"M2","ratio":1.5,"limit":1.2,"pin":"U1/Q"}]}),
    );
    attach_antenna_report_json(&mut scene, &ant).unwrap();
    assert_eq!(scene.qor.antenna_violations, 1);
    assert_eq!(scene.overlays.diagnostics.last().unwrap().rect, r);
    let ant=tmp.json(json!({"violations":1,"checks":[{"violated":false},{"violated":true,"net":"n1","layer":"M2","ratio":1.5,"limit":1.2,
        "bbox_dbu":{"lx":1,"ly":2,"ux":3,"uy":4}}]}));
    attach_antenna_report_json(&mut scene, &ant).unwrap();
    recompute_builtin_overlays(&mut scene);
    assert_eq!(
        scene
            .overlays
            .diagnostics
            .iter()
            .filter(|d| d.category == "antenna")
            .count(),
        1
    );
    assert_eq!(scene.overlays.diagnostics.last().unwrap().rect.ly, 2);
    for f in [
        attach_ir_overlay_json,
        attach_timing_report_json,
        attach_pin_plan_json,
        attach_antenna_report_json,
    ] {
        assert!(f(&mut scene, &tmp.json(json!({"bad":"report"}))).is_err());
    }
    assert!(scene.overlays.ir_drop.is_some());
}

#[test]
fn parallel_raster_png_and_svg() {
    use sha2::{Digest, Sha256};
    let mut s = build_synthetic_stress_scene(10_000, 16, 42);
    s.design_name = "Design <A> & B".into();
    let (w, h) = (2400, 1600);
    let cam = Camera2D::fit_rect(s.die_area, w as f32, h as f32, 0.06);
    let vis = VisibilityMask {
        active_heatmap: HeatmapKind::RoutingCongestion,
        show_flylines: true,
        show_cts: true,
        ..Default::default()
    };
    let tmp = Temp::new();
    for theme in [RenderTheme::SignalForgeDark, RenderTheme::PaperLight] {
        let now = Instant::now();
        let (rgba, stats) = render_cpu_rgba(&s, &cam, w, h, &vis, theme).unwrap();
        let ms = now.elapsed().as_secs_f64() * 1000.;
        eprintln!("{theme:?} CPU 2400×1600 {ms:.4} ms");
        if !cfg!(debug_assertions) {
            assert!(ms < 80.);
        }
        assert!(stats.draw_cells > 9000 && stats.draw_wires == 20000 && stats.draw_pdn > 0);
        let single = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let (other, _) = single.install(|| render_cpu_rgba(&s, &cam, w, h, &vis, theme).unwrap());
        assert_eq!(rgba, other);
        let bytes = encode_png_bytes(&rgba, w, h).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let digest = write_png(&tmp.0.join("plot.png"), &other, w, h).unwrap();
        assert_eq!(digest, format!("sha256:{:x}", Sha256::digest(&bytes)));
        let svg = render_svg(&s, &cam, w, h, &vis, theme).unwrap();
        for group in [
            "die", "rows", "cells", "macros", "wires", "pdn", "heatmap", "overlays", "legend",
            "colorbar",
        ] {
            assert!(svg.contains(&format!(r#"<g id="{group}""#)));
        }
        assert!(
            svg.contains("Design &lt;A&gt; &amp; B")
                && svg.contains("µm")
                && svg.ends_with("</svg>\n")
        );
        let path = tmp.put("scene.svg", svg);
        if let Ok(status) = std::process::Command::new("xmllint")
            .arg("--noout")
            .arg(path)
            .status()
        {
            assert!(status.success());
        }
    }
    assert!(render_cpu_rgba(&s, &cam, u32::MAX, h, &vis, RenderTheme::PaperLight).is_err());
}

#[test]
fn routed_workspace_roundtrip() {
    use rustroad_core::connectivity::ConnectivityLimits;
    use rustroad_workspace::{
        pdk::{ImportSources, import_pdk_with_config},
        place, read,
        routing::{RouteScope, route},
    };
    let temp = Temp::new();
    let mut tech = String::from(
        "VERSION 5.8 ; UNITS DATABASE MICRONS 1000 ; END UNITS\nMANUFACTURINGGRID 0.01 ;\nSITE s CLASS CORE ; SYMMETRY X Y ; SIZE 1 BY 2 ; END s\n",
    );
    for i in 1..=3 {
        let dir = if i == 2 { "VERTICAL" } else { "HORIZONTAL" };
        tech += &format!(
            "LAYER M{i} TYPE ROUTING ; DIRECTION {dir} ; PITCH 0.4 ; OFFSET 0.2 ; WIDTH 0.2 ; SPACING 0.2 ; END M{i}\n"
        );
        if i < 3 {
            tech += &format!("LAYER V{i} TYPE CUT ; WIDTH 0.06 ; SPACING 0.06 ; END V{i}\n");
        }
    }
    for i in 1..=2 {
        let j = i + 1;
        tech += &format!(
            "VIA V{i}{j} DEFAULT\nLAYER M{i} ; RECT -0.1 -0.1 0.1 0.1 ;\nLAYER V{i} ; RECT -0.03 -0.03 0.03 0.03 ;\nLAYER M{j} ; RECT -0.1 -0.1 0.1 0.1 ; END V{i}{j}\n"
        );
    }
    tech += "END LIBRARY\n";
    let mut cells = String::from("VERSION 5.8 ;\n");
    for master in ["BUF", "HI", "LO", "FILL"] {
        cells += &format!(
            "MACRO {master} CLASS CORE ; ORIGIN 0 0 ; SIZE 1 BY 2 ; SITE s ; SYMMETRY X Y ;\n"
        );
        if master == "BUF" {
            cells += "PIN A DIRECTION INPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.3 0.4 0.5 0.6 ; END END A\n";
        }
        if master != "FILL" {
            cells += "PIN Y DIRECTION OUTPUT ; USE SIGNAL ; PORT LAYER M1 ; RECT 0.5 1.3 0.7 1.5 ; END END Y\n";
        }
        cells += "PIN VSS DIRECTION INOUT ; USE GROUND ; PORT LAYER M1 ; RECT 0 -0.1 1 0.1 ; END END VSS\nPIN VDD DIRECTION INOUT ; USE POWER ; PORT LAYER M1 ; RECT 0 1.9 1 2.1 ; END END VDD\n";
        cells += &format!("END {master}\n");
    }
    cells += "END LIBRARY\n";
    let sources=ImportSources{
        technology_lef:temp.put("tech.lef",tech),cell_lef:temp.put("cells.lef",cells),
        netlist:temp.put("chip.v","module chip(input a, output y);\nwire n;\nBUF b0 (.A(a), .Y(n)); BUF b1 (.A(n), .Y(y));\nendmodule\n"),
        floorplan:temp.put("floor.json",json!({"name":"chip","units_per_micron":1000,
            "die_area":{"lx":0,"ly":0,"ux":20000,"uy":20000},"core_area":{"lx":5000,"ly":5000,"ux":15000,"uy":9000},
            "site":{"name":"s","width":1000,"height":2000},
            "rows":[{"x_start":5000,"x_end":15000,"y":5000,"orientation":"N"},{"x_start":5000,"x_end":15000,"y":7000,"orientation":"N"}]}).to_string()),
    };
    let config=temp.put("physical.json",json!({"power_net":"VDD","ground_net":"VSS","power_pin":"VDD","ground_pin":"VSS",
        "body_power_pins":[],"body_ground_pins":[],"rail_layer":"M1","strap_layer":"M2","via":"V12","io_layer":"M3",
        "tie_high":{"cell":"HI","pin":"Y"},"tie_low":{"cell":"LO","pin":"Y"},"filler_cells":["FILL"],"alternating_rows":true}).to_string());
    let routing=temp.put("route.json",json!({"grid_step":400,"access_layer":"M2","layers":[{"name":"M1","spacing":200},{"name":"M2","spacing":200},{"name":"M3","spacing":200}],
        "vias":[{"name":"V12","cut_spacing":60},{"name":"V23","cut_spacing":60}],"lef_rules":true,"max_skew_ns":1.0,
        "track_router":{"gcell":2000,"via_cost":800}}).to_string());
    let limits = Limits::default();
    let ws = temp.0.join("route-ws");
    let imported = import_pdk_with_config(
        &ws,
        "rev0",
        &sources,
        &limits,
        &ConnectivityLimits::default(),
        Some(&config),
    )
    .unwrap();
    let placed = place(&ws, &imported.revision, &limits).unwrap();
    let before = load_scene_from_workspace(&ws, None, &limits).unwrap();
    route(&ws, &placed.revision, &routing, RouteScope::All, &limits).unwrap();
    let s = load_scene_from_workspace(&ws, None, &limits).unwrap();
    assert_eq!(s.stage, StageKind::Route);
    assert_eq!(s.parent_revision, before.revision);
    assert_eq!(s.qor.fillers, 18);
    assert_eq!(s.qor.utilization_pct, 10.);
    assert_eq!(s.io_pins.len(), 2);
    assert_eq!(s.pdn_domains.len(), 2);
    assert!(
        s.io_pins
            .iter()
            .any(|p| p.direction == PinDirection::Output)
    );
    assert!(s.pdn.iter().any(|p| p.is_via));
    let n = s.find_net_by_name("n").unwrap();
    assert!(n.routed);
    assert_eq!(n.pin_count, 2);
    assert_eq!(n.hpwl_dbu, 1700);
    assert!(!s.vias.is_empty() && !s.wires.is_empty());
    assert_eq!(
        s.layers.iter().map(|l| l.wire_count).sum::<usize>(),
        s.wires.len()
    );
    assert_eq!(
        s.layers.iter().map(|l| l.via_count).sum::<usize>(),
        s.vias.len()
    );
    let snapshot = read(&ws, &limits).unwrap();
    let routing = snapshot
        .metadata()
        .physical
        .as_ref()
        .unwrap()
        .routing
        .as_ref()
        .unwrap();
    assert_eq!(s.qor.wire_length_dbu, routing.routes.stats.wire_length_dbu);
    let mut def = Vec::new();
    snapshot.export_def(&mut def).unwrap();
    let standalone = load_scene_from_def_lef(
        &temp.put("routed.def", def),
        &[sources.technology_lef, sources.cell_lef],
    )
    .unwrap();
    assert_eq!(standalone.qor.wire_length_dbu, s.qor.wire_length_dbu);
    assert_eq!(standalone.vias.len(), s.vias.len());
    assert_eq!(standalone.qor.cells, s.qor.cells);
}

#[test]
fn revision_change_kinds_and_visibility_controls() {
    use DeltaChangeKind::*;
    let a = build_synthetic_stress_scene(128, 4, 91);
    let mut b = a.clone();
    b.cells.pop();
    b.cells[0].master = "RAM_WIDE".into();
    b.cells[1].rect.lx += 50;
    b.cells[1].rect.ux += 50;
    b.qor.total_hpwl_dbu -= 11;
    for (role, kind) in [
        (CellRole::ClockBuffer, AddedCts),
        (CellRole::ResizerEco, AddedEco),
        (CellRole::Tap, AddedTap),
        (CellRole::Filler, AddedFiller),
        (CellRole::Logic, AddedOther),
    ] {
        let mut cell = b.cells[10].clone();
        cell.name = format!("{kind:?}");
        cell.index = b.cells.len() as u32;
        cell.role = role;
        b.cells.push(cell);
    }
    b.rebuild_indices();
    let delta = compute_revision_delta(&a, &b);
    assert_eq!(
        (delta.added_count, delta.removed_count, delta.resized_count),
        (5, 1, 1)
    );
    assert_eq!(delta.hpwl_delta_dbu, -11);
    assert_eq!(delta.max_displacement_dbu, 50);
    for kind in [
        Moved,
        Resized,
        Removed,
        AddedCts,
        AddedEco,
        AddedTap,
        AddedFiller,
        AddedOther,
    ] {
        assert!(delta.changed_cells.iter().any(|(_, _, k)| *k == kind));
    }
    b.overlays.delta = Some(delta);
    let cam = Camera2D::fit_rect(b.die_area, 720., 480., 0.04);
    let theme = RenderTheme::SignalForgeDark;
    let mut v = VisibilityMask {
        die_core: false,
        rows: false,
        macros: false,
        virtual_macros: false,
        halos: false,
        blockages: false,
        io_pins: false,
        cell_roles: [false; CellRole::COUNT],
        show_diagnostics: false,
        ..Default::default()
    };
    v.sync_to_scene(&b);
    v.layer_visible.fill(false);
    v.pdn_domain_visible.fill(false);
    let render = |v: &VisibilityMask| render_cpu_rgba(&b, &cam, 720, 480, v, theme).unwrap();
    let (blank, stats) = render(&v);
    assert_eq!(
        stats.draw_cells + stats.draw_pdn + stats.draw_vias + stats.draw_wires,
        0
    );
    assert!(
        blank
            .as_chunks::<4>()
            .0
            .iter()
            .all(|&p| p == theme.palette().bg)
    );
    v.layer_visible[1] = true;
    v.pdn_domain_visible[1] = true;
    let (visible, stats) = render(&v);
    assert_ne!(visible, blank);
    assert_eq!(stats.draw_pdn, b.pdn_domains[1].seg_count);
    assert_eq!(stats.draw_wires, b.layers[1].wire_count);
    assert_eq!(stats.draw_vias, b.layers[1].via_count);
    v.show_delta_changes = true;
    v.show_delta_vectors = true;
    assert_ne!(visible, render(&v).0);
}

#[test]
fn density_conserves_area_and_reports_replacements() {
    let mut s = build_synthetic_stress_scene(500, 3, 7);
    let grid = s.overlays.density.as_ref().unwrap();
    let weighted_area = grid
        .tiles
        .iter()
        .map(|t| t.value * ((t.rect.ux - t.rect.lx) * (t.rect.uy - t.rect.ly)) as f64)
        .sum::<f64>();
    let core = s.core_area;
    let percent = weighted_area / ((core.ux - core.lx) * (core.uy - core.ly)) as f64;
    assert!((percent - s.qor.utilization_pct).abs() < 1e-8);
    let tmp = Temp::new();
    let input=tmp.json(json!({"before":[{"name":"Q","pos_dbu":[50,100]}],"after":[{"name":"Q","pos_dbu":[60,110]}],"instance":"U_MACRO_1"}));
    attach_pin_plan_json(&mut s, &input).unwrap();
    assert_eq!(s.overlays.pin_migrations[0].from_dbu, [50, 100]);
    let input = tmp.json(
        json!({"schema":"rustroad.pin-plan.v1","pins":5,"hpwl_before_dbu":40,"hpwl_after_dbu":32}),
    );
    attach_pin_plan_json(&mut s, &input).unwrap();
    assert!(s.overlays.pin_migrations.is_empty());
    let close = tmp.json(
        json!({"command":"rustroad close-antenna","violations_before":12,"violations_after":2}),
    );
    attach_antenna_report_json(&mut s, &close).unwrap();
    assert_eq!(s.qor.antenna_violations, 2);
    assert!(encode_png_bytes(&[0; 4], 2, 5).is_err());
}

#[test]
fn svg_bounds_large_design() {
    let scene = build_synthetic_stress_scene(100_000, 16, 5);
    let camera = Camera2D::fit_rect(scene.die_area, 1800., 1200., 0.04);
    let out = render_svg(
        &scene,
        &camera,
        1800,
        1200,
        &VisibilityMask::default(),
        RenderTheme::PaperLight,
    )
    .unwrap();
    assert!(out.contains("data-lod") && out.matches("<rect ").count() <= 100_010);
    assert!(out.len() < 20_000_000);
    let temp = Temp::new();
    let path = temp.put("large.svg", out);
    if let Ok(status) = std::process::Command::new("xmllint")
        .arg("--noout")
        .arg(path)
        .status()
    {
        assert!(status.success());
    }
}
