// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rustroad render` / `view` / `bench` CLI contract, in both the default (`gui`) build and the
//! headless `--no-default-features` build.

#![deny(unsafe_code)]

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/gui-cli-tests")
            .join(format!(
                "{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("fixture dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustroad"))
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().expect("spawn rustroad")
}

fn ok_json(cmd: &mut Command) -> Value {
    let out = run(cmd);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn coded_failure(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
}

/// 120 standard cells + one fixed haloed macro, initialized (`rev1`) and placed (`rev2`).
fn placed_workspace(f: &Fixture) -> PathBuf {
    let rows: Vec<Value> = (0..16)
        .map(|i| json!({"x_start": 1000, "x_end": 25000, "y": 1000 + i * 1000, "orientation": if i % 2 == 0 { "N" } else { "FS" }}))
        .collect();
    let mut cells: Vec<Value> = (0..120)
        .map(|i| json!({"name": format!("u{i}"), "master": "INV_X1", "width": 200, "height": 1000}))
        .collect();
    cells.push(json!({
        "name": "RAM0", "master": "SRAM_BLOCK", "width": 5000, "height": 4000,
        "fixed": {"x": 3000, "y": 3000, "orientation": "N", "halo": 400}
    }));
    let design = json!({
        "name": "cli_top",
        "units_per_micron": 1000,
        "die_area": {"lx": 0, "ly": 0, "ux": 26000, "uy": 18000},
        "core_area": {"lx": 1000, "ly": 1000, "ux": 25000, "uy": 17000},
        "site": {"name": "core_site", "width": 100, "height": 1000},
        "rows": rows,
        "cells": cells,
    });
    let input = f.path().join("design.json");
    fs::write(&input, serde_json::to_vec(&design).expect("json")).expect("write design");
    let ws = f.path().join("ws");
    let init = run(cli()
        .arg("-w")
        .arg(&ws)
        .args(["init", "--base-rev", "rev0", "--input"])
        .arg(&input));
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let place = run(cli()
        .arg("-w")
        .arg(&ws)
        .args(["place", "--base-rev", "rev1"]));
    assert!(
        place.status.success(),
        "{}",
        String::from_utf8_lossy(&place.stderr)
    );
    ws
}

fn assert_receipt(r: &Value, out: &Path, format: &str, width: u64, height: u64) {
    assert_eq!(r["schema"], "rusteda.v1");
    assert_eq!(r["command"], "render");
    assert_eq!(r["status"], "ok");
    assert_eq!(r["format"], format);
    assert_eq!(r["out"], out.display().to_string());
    assert_eq!(r["width"], width);
    assert_eq!(r["height"], height);
    assert!(r["backend"].as_str().is_some_and(|b| !b.is_empty()));
    assert!(r["elapsed_ms"].as_f64().is_some_and(|ms| ms >= 0.0));
    assert!(r["draw_cells"].as_u64().is_some_and(|n| n > 0));
    assert!(r["draw_wires"].is_u64());
    let bytes = fs::read(out).expect("rendered file");
    let digest = format!("sha256:{}", rustroad_pyjson::sha256_hex(&bytes));
    assert_eq!(r["sha256"], digest, "receipt digest matches the file");
}

#[test]
fn render_png_and_svg_on_a_real_workspace() {
    let f = Fixture::new("render");
    let ws = placed_workspace(&f);

    let png = f.path().join("out/view.png");
    let r = ok_json(
        cli()
            .arg("-w")
            .arg(&ws)
            .args(["--format", "json", "--device", "cpu", "render", "--out"])
            .arg(&png)
            .args(["--width", "640", "--height", "480", "--heatmap", "density"]),
    );
    assert_receipt(&r, &png, "png", 640, 480);
    assert_eq!(r["revision"], "rev2");
    assert_eq!(r["design"], "cli_top");
    let bytes = fs::read(&png).expect("png");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");

    let svg = f.path().join("out/delta.svg");
    let r = ok_json(
        cli()
            .arg("-w")
            .arg(&ws)
            .args(["render", "--json", "--rev", "rev2", "--diff-rev", "rev1"])
            .args(["--overlay", "delta", "--overlay", "diagnostics"])
            .args([
                "--theme",
                "paper-light",
                "--width",
                "800",
                "--height",
                "600",
                "--out",
            ])
            .arg(&svg),
    );
    assert_receipt(&r, &svg, "svg", 800, 600);
    assert_eq!(r["diff_rev"], "rev1");
    assert_eq!(r["theme"], "paper-light");
    let text = fs::read_to_string(&svg).expect("svg");
    assert!(text.contains("<svg"), "{}", &text[..text.len().min(200)]);
    assert!(text.trim_end().ends_with("</svg>"));
    assert!(text.contains("<rect"));

    // Deterministic CPU raster: the same view renders byte-identically.
    let again = f.path().join("out/view2.png");
    let r2 = ok_json(
        cli()
            .arg("-w")
            .arg(&ws)
            .args(["--format", "json", "--device", "cpu", "render", "--out"])
            .arg(&again)
            .args(["--width", "640", "--height", "480", "--heatmap", "density"]),
    );
    let first = fs::read(&png).expect("png");
    assert_eq!(fs::read(&again).expect("png"), first);
    assert_ne!(r2["out"], r["out"]);

    // Text mode prints one summary line.
    let out = run(cli()
        .arg("-w")
        .arg(&ws)
        .args(["render", "--out"])
        .arg(f.path().join("out/plain.png"))
        .args(["--width", "200", "--height", "150"]));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8_lossy(&out.stdout);
    assert!(line.starts_with("rendered cli_top @ rev2"), "{line}");
}

#[test]
fn render_rejects_bad_requests_with_coded_errors() {
    let f = Fixture::new("render-errors");
    let bad_ext = coded_failure(&run(cli()
        .args(["render", "--out"])
        .arg(f.path().join("x.jpg"))));
    assert_eq!(bad_ext["code"], "INVALID_ARGUMENT");
    let no_ws = coded_failure(&run(cli()
        .args(["render", "--out"])
        .arg(f.path().join("x.png"))));
    assert_eq!(no_ws["code"], "MISSING_WORKSPACE");
    let huge = coded_failure(&run(cli()
        .args(["render", "--width", "99999", "--out"])
        .arg(f.path().join("x.png"))));
    assert_eq!(huge["code"], "INVALID_ARGUMENT");
    assert!(!f.path().join("x.png").exists());
}

#[cfg(feature = "gui")]
#[test]
fn bench_rejects_cpu_and_excess_macros_before_gpu_setup() {
    let cpu = coded_failure(&run(cli().args(["--device", "cpu", "bench", "--json"])));
    assert_eq!(cpu["code"], "INVALID_ARGUMENT");
    let huge = coded_failure(&run(cli().args([
        "bench",
        "--synthetic-macros",
        "65537",
        "--json",
    ])));
    assert_eq!(huge["code"], "BUDGET_EXCEEDED");
}

#[cfg(feature = "gui")]
#[test]
fn bench_reports_gpu_frame_times_or_a_coded_gpu_error() {
    let out = run(cli().args([
        "bench",
        "--json",
        "--seed",
        "749",
        "--synthetic-cells",
        "2000",
        "--synthetic-macros",
        "2",
        "--frames",
        "5",
        "--width",
        "320",
        "--height",
        "200",
    ]));
    if out.status.success() {
        let r: Value = serde_json::from_slice(&out.stdout).expect("receipt");
        assert_eq!(r["schema"], "rusteda.v1");
        assert_eq!(r["command"], "bench");
        assert_eq!(r["source"], "synthetic");
        assert_eq!(r["seed"], 749);
        assert_eq!(r["report"]["frames"], 5);
        assert!(
            r["report"]["cell_count"]
                .as_u64()
                .is_some_and(|n| n >= 2000)
        );
        assert!(r["report"]["p50_ms"].as_f64().is_some_and(|ms| ms > 0.0));
    } else {
        // Machines without a usable adapter fail loudly, never silently fall back.
        assert_eq!(coded_failure(&out)["code"], "GPU_UNAVAILABLE");
    }
}

#[cfg(feature = "gui")]
#[test]
fn view_help_lists_workbench_options() {
    let out = run(cli().args(["view", "--help"]));
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--rev",
        "--def",
        "--lef",
        "--watch",
        "--watch-focus",
        "--theme",
        "--timing",
    ] {
        assert!(help.contains(flag), "missing {flag}: {help}");
    }
}

#[cfg(not(feature = "gui"))]
#[test]
fn headless_build_renders_but_view_and_bench_report_gui_disabled() {
    let f = Fixture::new("headless");
    let ws = placed_workspace(&f);
    let png = f.path().join("headless.png");
    let r = ok_json(
        cli()
            .arg("-w")
            .arg(&ws)
            .args([
                "--format", "json", "render", "--width", "320", "--height", "240", "--out",
            ])
            .arg(&png),
    );
    assert_receipt(&r, &png, "png", 320, 240);
    assert_eq!(r["backend"], "cpu");

    let view = coded_failure(&run(cli().arg("-w").arg(&ws).arg("view")));
    assert_eq!(view["code"], "RROAD_GUI_DISABLED");
    assert_eq!(view["status"], "error");
    let bench = coded_failure(&run(cli().args(["bench", "--frames", "1"])));
    assert_eq!(bench["code"], "RROAD_GUI_DISABLED");
    let gpu_png = coded_failure(&run(cli()
        .arg("-w")
        .arg(&ws)
        .args(["--device", "gpu", "render", "--out"])
        .arg(f.path().join("gpu.png"))));
    assert_eq!(gpu_png["code"], "RROAD_GUI_DISABLED");
}
