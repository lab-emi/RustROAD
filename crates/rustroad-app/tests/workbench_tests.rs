// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Headless workbench integration tests: workspace timeline / revision switching / deltas,
//! lockless `--watch`, the 100k-object browser, the floorplan editor (512-step undo, validation,
//! `floorplan.json`, `--base-rev` commits and stale-base conflicts), `rusteda.focus.v1`
//! round-trips, background jobs, and headless `egui` frames across both themes.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustroad_app::focus::{FocusHint, parse_focus_payload};
use rustroad_app::jobs::JobSpec;
use rustroad_app::state::{BrowserCategory, PaletteCommand, StageTimeline, load_revision};
use rustroad_app::{
    BackgroundJobs, DockTab, FloorplanEditor, FocusMessage, FocusSession, FocusTarget,
    FocusTargetKind, FocusVerdict, JobKind, JobStatus, LaunchConfig, UNDO_LIMIT, WorkbenchState,
    dock_with_active_tab, drive_all_tabs_headless, drive_headless_summary,
    emit_focus_for_selection,
};
use rustroad_core::fixed::FixedPlacement;
use rustroad_core::{Cell, Design, Limits, Orientation, Rect, Row, Site};
use rustroad_render::{
    DiagnosticMarker, DiagnosticSeverity, RenderTheme, RoadScene, StageKind, TimingPathOverlay,
    TimingPathPoint, build_synthetic_stress_scene,
};

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

/// Scratch directory under the repository's git-ignored `.work/` (no symlinked temp roots).
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.work/rustroad-app-tests")
            .join(format!(
                "{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SITE_W: i64 = 100;
const SITE_H: i64 = 1000;
const CORE: Rect = Rect {
    lx: 2_000,
    ly: 2_000,
    ux: 38_000,
    uy: 28_000,
};
const MACRO_W: i64 = 6_000;
const MACRO_H: i64 = 5_000;
const HALO: i64 = 500;

fn limits() -> Limits {
    Limits::default()
}

/// 200 two-site standard cells plus two fixed haloed macros on 26 alternating rows.
fn design() -> Design {
    let rows = (0..26)
        .map(|i| Row {
            x_start: CORE.lx,
            x_end: CORE.ux,
            y: CORE.ly + i * SITE_H,
            orientation: if i % 2 == 0 {
                Orientation::N
            } else {
                Orientation::FS
            },
        })
        .collect();
    let mut cells: Vec<Cell> = (0..200)
        .map(|i| Cell {
            name: format!("u{i}"),
            master: if i % 5 == 0 { "DFF_X1" } else { "INV_X1" }.into(),
            width: 2 * SITE_W,
            height: SITE_H,
            fixed: None,
        })
        .collect();
    for (name, x, y) in [("M0", 4_000, 4_000), ("M1", 20_000, 15_000)] {
        cells.push(Cell {
            name: name.into(),
            master: "SRAM_BLOCK".into(),
            width: MACRO_W,
            height: MACRO_H,
            fixed: Some(FixedPlacement {
                x,
                y,
                orientation: Orientation::N,
                halo: HALO,
            }),
        });
    }
    Design {
        name: "wb_top".into(),
        units_per_micron: 1000,
        die_area: Rect {
            lx: 0,
            ly: 0,
            ux: 40_000,
            uy: 30_000,
        },
        core_area: CORE,
        site: Site {
            name: "core_site".into(),
            width: SITE_W,
            height: SITE_H,
        },
        rows,
        cells,
    }
}

/// Workspace with `rev1` (init) and `rev2` (place).
fn placed_workspace(tag: &str) -> Scratch {
    let s = Scratch::new(tag);
    let ws = s.path().join("ws");
    let init = rustroad_workspace::init(&ws, "rev0", design(), &limits()).expect("init");
    assert_eq!(init.revision, "rev1");
    let placed = rustroad_workspace::place(&ws, "rev1", &limits()).expect("place");
    assert_eq!(placed.revision, "rev2");
    s
}

fn open(ws: &Path, watch: bool) -> WorkbenchState {
    WorkbenchState::new(LaunchConfig {
        workspace: Some(ws.to_path_buf()),
        watch,
        limits: limits(),
        ..LaunchConfig::default()
    })
}

/// Synthetic scene plus deterministic diagnostics and one timing path (focus / UI tests).
fn rich_scene(cells: usize) -> RoadScene {
    let mut scene = build_synthetic_stress_scene(cells, 4, 7);
    let a = scene.cells[10].clone();
    let b = scene.cells[20].clone();
    scene.overlays.diagnostics.push(DiagnosticMarker {
        id: "ANT_0001".into(),
        category: "antenna".into(),
        severity: DiagnosticSeverity::Error,
        label: "antenna ratio 512 > 400".into(),
        rect: a.rect,
        net: scene.nets.first().map(|n| n.name.clone()),
        instance: Some(a.name.clone()),
        value: Some(512.0),
    });
    scene.overlays.diagnostics.push(DiagnosticMarker {
        id: "IR_0002".into(),
        category: "ir".into(),
        severity: DiagnosticSeverity::Warning,
        label: "IR drop 41 mV".into(),
        rect: b.rect,
        net: None,
        instance: None,
        value: Some(41.0),
    });
    let pt = |c: &rustroad_render::CellGlyph, arrival: f64| TimingPathPoint {
        inst_name: c.name.clone(),
        pin_name: "Z".into(),
        net_name: None,
        pos_dbu: [c.rect.lx, c.rect.ly],
        incr_delay_ns: 0.05,
        arrival_ns: arrival,
    };
    scene.overlays.timing_paths.push(TimingPathOverlay {
        id: "path_0".into(),
        startpoint: a.name.clone(),
        endpoint: b.name.clone(),
        clock: "clk".into(),
        slack_ns: -0.042,
        points: vec![pt(&a, 0.1), pt(&b, 0.35)],
    });
    scene.rebuild_indices();
    scene
}

// ---------------------------------------------------------------------------------------------
// Workspace timeline, revision switching, deltas, --watch
// ---------------------------------------------------------------------------------------------

#[test]
fn workspace_timeline_revision_switch_and_delta() {
    let s = placed_workspace("timeline");
    let ws = s.path().join("ws");
    let mut state = open(&ws, false);
    assert_eq!(
        state.active_rev.as_deref(),
        Some("rev2"),
        "{}",
        state.status_message
    );
    assert_eq!(state.timeline.revisions(), ["rev1", "rev2"]);
    assert_eq!(
        state.timeline.entry("rev1").map(|e| e.stage),
        Some(StageKind::Init)
    );
    assert_eq!(
        state.timeline.entry("rev2").map(|e| e.stage),
        Some(StageKind::Place)
    );
    assert_eq!(state.timeline.head.as_deref(), Some("rev2"));
    assert!(StageTimeline::RIBBON.contains(&StageKind::Place));
    let scene = state.scene.as_ref().expect("scene");
    assert_eq!(scene.cells.len(), 202);
    assert_eq!(state.editor.as_ref().map(|e| e.macros.len()), Some(2));

    state.switch_revision("rev1").expect("switch rev1");
    assert_eq!(state.active_rev.as_deref(), Some("rev1"));
    assert!(!state.following_head());
    state.switch_revision("rev2").expect("switch rev2");
    assert!(state.following_head());

    state.set_diff_rev(Some("rev1".into())).expect("diff");
    let d = state.delta.as_ref().expect("delta");
    assert_eq!((d.rev_a.as_str(), d.rev_b.as_str()), ("rev1", "rev2"));
    assert!(
        !d.changed_cells.is_empty() || !d.displacements.is_empty(),
        "placement must move cells relative to init"
    );
    assert!(state.vis.show_delta_vectors);
    assert!(
        state
            .replay
            .lines()
            .any(|l| l.contains("render") && l.contains("--diff-rev rev1")),
        "replay log records the equivalent render command"
    );
    state.set_diff_rev(None).expect("clear diff");
    assert!(state.delta.is_none());
}

#[test]
fn watch_detects_new_revision_without_blocking_concurrent_commit() {
    let s = placed_workspace("watch");
    let ws = s.path().join("ws");
    let mut state = open(&ws, true);
    assert_eq!(state.active_rev.as_deref(), Some("rev2"));
    assert!(!state.poll_watch(), "no change yet");

    // A writer commits while the viewer is open and polling: it must not be blocked.
    let (tx, rx) = mpsc::channel();
    let writer_ws = ws.clone();
    let writer = std::thread::spawn(move || {
        let t0 = Instant::now();
        let r = rustroad_workspace::place(&writer_ws, "rev2", &Limits::default())
            .map(|s| s.revision)
            .map_err(|e| e.to_string());
        let _ = tx.send((r, t0.elapsed()));
    });
    let mut observed = false;
    let deadline = Instant::now() + Duration::from_secs(120);
    let (result, writer_time) = loop {
        observed |= state.poll_watch();
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(v) => break v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                assert!(
                    Instant::now() < deadline,
                    "writer blocked by the open viewer"
                );
            }
            Err(e) => panic!("writer thread vanished: {e}"),
        }
    };
    writer.join().expect("writer");
    assert_eq!(result.as_deref(), Ok("rev3"));
    assert!(writer_time < Duration::from_secs(120));
    observed |= state.poll_watch();
    assert!(observed, "--watch must notice HEAD rev3");
    assert_eq!(state.active_rev.as_deref(), Some("rev3"));
    assert_eq!(state.timeline.head.as_deref(), Some("rev3"));
    assert!(state.timeline.revisions().contains(&"rev3".to_owned()));
    assert!(state.watch.reloads >= 1);
    assert!(!state.external_change_pending());
}

// ---------------------------------------------------------------------------------------------
// Virtualized browser
// ---------------------------------------------------------------------------------------------

#[test]
fn browser_virtualizes_100k_objects_with_bounded_search() {
    let scene = build_synthetic_stress_scene(100_000, 16, 3);
    let total_cells = scene.cells.len();
    assert!(total_cells >= 100_000);
    let mut state = WorkbenchState::from_scene(scene, RenderTheme::SignalForgeDark);
    let scene = state.scene.take().expect("scene");

    let t0 = Instant::now();
    state.browser.refresh(&scene);
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert_eq!(state.browser.len(), total_cells);
    let page = state.browser.page(50_000, 40).to_vec();
    assert_eq!(page.len(), 40);
    assert_eq!(page[0], 50_000);
    assert!(state.browser.page(total_cells - 5, 40).len() == 5);
    let row = state.browser.row(&scene, page[0]);
    assert!(!row.label.is_empty());

    state.browser.set_query("U4242");
    state.browser.refresh(&scene);
    assert!(!state.browser.is_empty());
    for &i in state.browser.page(0, state.browser.len()) {
        assert!(
            scene.cells[i as usize]
                .name
                .to_ascii_lowercase()
                .contains("u4242")
        );
    }

    state.browser.fuzzy = true;
    state.browser.set_query("u9x9");
    state.browser.refresh(&scene);
    assert!(
        state.browser.is_empty(),
        "no synthetic name contains an 'x'"
    );

    state.browser.set_category(BrowserCategory::Macros);
    state.browser.set_query("");
    state.browser.refresh(&scene);
    assert_eq!(state.browser.len(), 16);
    state.browser.set_category(BrowserCategory::Nets);
    state.browser.refresh(&scene);
    assert_eq!(state.browser.len(), scene.nets.len());
    state.scene = Some(scene);
}

// ---------------------------------------------------------------------------------------------
// Floorplan editor
// ---------------------------------------------------------------------------------------------

fn editor_from_ws(ws: &Path, rev: &str) -> FloorplanEditor {
    let loaded = load_revision(ws, Some(rev), &limits(), &Default::default()).expect("load");
    FloorplanEditor::from_scene(&loaded.scene, Some(loaded.rows), Some(&loaded.site_name))
}

/// Deterministic SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn signed(&mut self, n: i64) -> i64 {
        self.below((2 * n + 1) as u64) as i64 - n
    }
}

#[test]
fn editor_512_step_seeded_undo_redo_round_trips() {
    let s = placed_workspace("undo");
    let mut ed = editor_from_ws(&s.path().join("ws"), "rev2");
    let start = ed.snapshot();
    let mut rng = Rng(0xC0FF_EE00_D15E_A5E5);
    let mut snapshots = vec![start.clone()];
    let mut attempts = 0;
    while snapshots.len() <= 700 && attempts < 20_000 {
        attempts += 1;
        let name = if rng.below(2) == 0 { "M0" } else { "M1" };
        let r = match rng.below(7) {
            0 | 1 => ed.move_macro_by(name, rng.signed(20) * SITE_W, rng.signed(3) * SITE_H),
            2 => ed.flip_macro(name),
            3 => ed.set_halo(name, (rng.below(8) as i64) * SITE_W),
            4 => {
                let x = CORE.lx + (rng.below(300) as i64) * SITE_W;
                let y = CORE.ly + (rng.below(20) as i64) * SITE_H;
                ed.add_blockage(
                    Rect {
                        lx: x,
                        ly: y,
                        ux: x + 1_000,
                        uy: y + 1_000,
                    },
                    (rng.below(2) == 0).then(|| "Metal2".to_owned()),
                )
                .map(|_| ())
            }
            5 if !ed.blockages.is_empty() => {
                let i = rng.below(ed.blockages.len() as u64) as usize;
                ed.move_blockage(i, rng.signed(5) * SITE_W, rng.signed(2) * SITE_H)
            }
            6 if !ed.blockages.is_empty() => {
                let i = rng.below(ed.blockages.len() as u64) as usize;
                ed.delete_blockage(i)
            }
            _ => continue,
        };
        if r.is_ok() {
            // No-op edits (zero moves, unchanged halos) succeed without entering the history.
            let snap = ed.snapshot();
            if &snap != snapshots.last().expect("snapshot") {
                snapshots.push(snap);
            }
        } else {
            assert_eq!(
                &ed.snapshot(),
                snapshots.last().expect("snapshot"),
                "failed edits are no-ops"
            );
        }
    }
    let applied = snapshots.len() - 1;
    assert!(applied > UNDO_LIMIT, "only {applied} edits applied");
    assert_eq!(ed.undo_depth(), UNDO_LIMIT);
    let end = ed.snapshot();
    for step in 0..UNDO_LIMIT {
        assert!(ed.undo(), "undo {step}");
        assert_eq!(
            ed.snapshot(),
            snapshots[applied - step - 1],
            "undo step {step}"
        );
    }
    assert!(!ed.undo(), "history is capped at {UNDO_LIMIT}");
    assert_eq!(ed.redo_depth(), UNDO_LIMIT);
    for step in 0..UNDO_LIMIT {
        assert!(ed.redo(), "redo {step}");
    }
    assert!(!ed.redo());
    assert_eq!(ed.snapshot(), end);
    // A new edit clears the redo stack.
    ed.undo();
    ed.flip_macro("M0").expect("flip");
    assert_eq!(ed.redo_depth(), 0);
}

#[test]
fn editor_rejects_out_of_core_and_overlapping_halos() {
    let s = placed_workspace("validate");
    let mut ed = editor_from_ws(&s.path().join("ws"), "rev2");
    let before = ed.snapshot();
    let e = ed.move_macro("M0", 0, 0).expect_err("outside core");
    assert!(e.contains("MACRO_OUTSIDE_CORE"), "{e}");
    let e = ed
        .move_macro("M0", 20_000 + 2 * SITE_W, 15_000)
        .expect_err("overlaps M1");
    assert!(e.contains("MACRO_HALO_OVERLAP"), "{e}");
    let e = ed.set_halo("M1", 12_000).expect_err("halo leaves the core");
    assert!(e.contains("MACRO_OUTSIDE_CORE"), "{e}");
    assert_eq!(ed.snapshot(), before);
    assert_eq!(ed.undo_depth(), 0);
    // Off-grid requests snap to the site grid.
    ed.move_macro("M0", 4_151, 4_000).expect("snapped move");
    let m0 = ed.macro_by_name("M0").expect("M0");
    assert_eq!((m0.state.x, m0.state.y), (4_200, 4_000));
    assert!(!ed.validate().has_errors());
    // Blockages must have area inside the die.
    assert!(
        ed.add_blockage(
            Rect {
                lx: 10,
                ly: 10,
                ux: 10,
                uy: 50
            },
            None
        )
        .is_err()
    );
}

#[test]
fn floorplan_json_export_is_a_valid_workspace_floorplan() {
    let s = placed_workspace("export");
    let mut ed = editor_from_ws(&s.path().join("ws"), "rev2");
    ed.move_macro_by("M0", 10 * SITE_W, 2 * SITE_H)
        .expect("move");
    ed.flip_macro("M1").expect("flip");
    ed.add_blockage(
        Rect {
            lx: 30_000,
            ly: 3_000,
            ux: 33_000,
            uy: 6_000,
        },
        None,
    )
    .expect("blockage");
    let json = ed.export_floorplan_json().expect("export");
    let fp: rustroad_workspace::pdk::Floorplan =
        serde_json::from_str(&json).expect("valid rustroad_workspace::pdk::Floorplan");
    let v: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(v["name"], "wb_top");
    assert_eq!(v["macro_placements"]["M0"]["x"], 4_000 + 10 * SITE_W);
    assert_eq!(v["macro_placements"]["M0"]["y"], 4_000 + 2 * SITE_H);
    assert_eq!(v["macro_placements"]["M1"]["orientation"], "FS");
    let _ = fp;
    let pins: serde_json::Value =
        serde_json::from_str(&ed.export_pin_constraints_json().expect("pins")).expect("json");
    assert_eq!(pins["schema"], "rustroad.pin-constraints.v1");
    let replay = ed.cli_replay_commands(&s.path().join("ws"));
    assert!(replay.iter().any(|l| l.contains("--base-rev")));
}

#[test]
fn commit_with_base_rev_then_stale_base_reports_revision_conflict() {
    let s = placed_workspace("commit");
    let ws = s.path().join("ws");
    let mut state = open(&ws, false);
    state
        .edit(|ed| ed.move_macro_by("M0", 4 * SITE_W, SITE_H))
        .expect("edit");
    let moved = state
        .editor
        .as_ref()
        .and_then(|e| e.macro_by_name("M0"))
        .map(|m| (m.state.x, m.state.y))
        .expect("M0");
    let msg = state.commit_editor().expect("commit");
    assert!(msg.contains("rev2 -> rev3"), "{msg}");
    assert_eq!(state.active_rev.as_deref(), Some("rev3"));
    let ed = state.editor.as_ref().expect("editor");
    assert_eq!(ed.base_revision, "rev3");
    assert!(!ed.is_dirty());
    let m0 = ed.macro_by_name("M0").expect("M0");
    assert_eq!(
        (m0.state.x, m0.state.y),
        moved,
        "committed placement round-trips"
    );

    // A second editor still based on rev2 must be rejected.
    let mut stale = editor_from_ws(&ws, "rev2");
    stale.move_macro_by("M1", -SITE_W, 0).expect("edit");
    let err = stale
        .commit_to_workspace(&ws, "rev2", &limits())
        .expect_err("stale base");
    assert!(err.contains("REVISION_CONFLICT"), "{err}");
    assert_eq!(
        rustroad_workspace::head_revision(&ws).expect("head"),
        "rev3",
        "a rejected commit publishes nothing"
    );
    // Nothing to commit.
    let mut clean = editor_from_ws(&ws, "rev3");
    assert!(
        clean
            .commit_to_workspace(&ws, "rev3", &limits())
            .expect_err("no changes")
            .starts_with("NO_CHANGES")
    );
}

// ---------------------------------------------------------------------------------------------
// rusteda.focus.v1
// ---------------------------------------------------------------------------------------------

fn round_trip(a: &WorkbenchState, b: &mut WorkbenchState, seq: u64) -> FocusMessage {
    let scene = a.scene.as_ref().expect("scene");
    let msg = emit_focus_for_selection(scene, a, seq).expect("selection emits a message");
    let wire = msg.to_json().expect("json");
    let parsed = parse_focus_payload(&wire).expect("parse");
    assert_eq!(parsed, msg);
    assert_eq!(b.apply_focus_message(&parsed), FocusVerdict::Accept);
    parsed
}

#[test]
fn focus_round_trips_every_kind_with_echo_suppression() {
    let scene = rich_scene(4_000);
    let mut a = WorkbenchState::from_scene(scene.clone(), RenderTheme::SignalForgeDark);
    let mut b = WorkbenchState::from_scene(scene, RenderTheme::PaperLight);
    b.focus_session = FocusSession::new("rusteda-studio");
    let mut seq = 0;
    let mut next = || {
        seq += 1;
        seq
    };

    // Instance.
    a.select_cell(Some(42));
    let m = round_trip(&a, &mut b, next());
    assert_eq!(m.targets[0].kind, FocusTargetKind::Instance);
    assert_eq!(b.selection.cell, Some(42));
    assert!(!b.vis.highlight_rects.is_empty());

    // Net.
    a.clear_selection();
    a.select_net(Some(7));
    round_trip(&a, &mut b, next());
    assert_eq!(b.selection.net, Some(7));

    // Pin (top-level IO).
    a.clear_selection();
    a.selection.io_pin = Some(0);
    let m = round_trip(&a, &mut b, next());
    assert_eq!(m.targets[0].kind, FocusTargetKind::Pin);
    let last = b.last_focus.as_ref().expect("resolution");
    assert!(last.missing.is_empty(), "{:?}", last.missing);

    // DRC marker (diagnostic).
    a.clear_selection();
    a.select_diagnostic(Some(1), false);
    let m = round_trip(&a, &mut b, next());
    assert_eq!(m.targets[0].kind, FocusTargetKind::DrcMarker);
    assert_eq!(b.selection.diagnostic, Some(1));

    // Timing path.
    a.clear_selection();
    a.select_timing_path(Some(0));
    let m = round_trip(&a, &mut b, next());
    assert_eq!(m.targets[0].kind, FocusTargetKind::TimingPath);
    assert_eq!(b.selection.timing_path, Some(0));

    // Region: target-free layout hint.
    let region = Rect {
        lx: 10_000,
        ly: 12_000,
        ux: 30_000,
        uy: 31_000,
    };
    a.clear_selection();
    a.selection.region = Some(region);
    let m = round_trip(&a, &mut b, next());
    assert!(
        m.hint
            .as_ref()
            .is_some_and(|h| h.space.starts_with("layout:"))
    );
    assert_eq!(b.selection.region, Some(region));

    // Wire spelling of the shared contract.
    let mut drc = FocusMessage::new("rustlayout", next());
    drc.targets.push(FocusTarget::with(
        FocusTargetKind::DrcMarker,
        "x",
        Some("/ANT_0001"),
        None,
    ));
    let wire = drc.to_json().expect("json");
    assert!(wire.contains("\"drc_marker\""), "{wire}");
    // Region messages from other tools resolve through their DBU hint.
    let design = b
        .scene
        .as_ref()
        .map(|s| s.design_name.clone())
        .expect("scene");
    let mut other = FocusMessage::new("rustlayout", next());
    other.targets.push(FocusTarget::with(
        FocusTargetKind::Region,
        &design,
        None,
        None,
    ));
    other.hint = Some(FocusHint::layout(&design, region));
    assert_eq!(b.apply_focus_message(&other), FocusVerdict::Accept);
    assert_eq!(b.last_focus.as_ref().map(|r| r.bbox), Some(Some(region)));

    // Echo + replay suppression.
    a.select_cell(Some(5));
    let own = emit_focus_for_selection(a.scene.as_ref().expect("scene"), &a, next()).expect("msg");
    assert_eq!(a.apply_focus_message(&own), FocusVerdict::Echo);
    assert_eq!(b.apply_focus_message(&own), FocusVerdict::Accept);
    assert!(matches!(
        b.apply_focus_message(&own),
        FocusVerdict::Stale { .. }
    ));
}

#[test]
fn focus_bus_file_round_trip_between_two_workbenches() {
    let s = Scratch::new("focus-bus");
    let bus = s.path().join("focus.json");
    let scene = rich_scene(2_000);
    let mut a = WorkbenchState::from_scene(scene.clone(), RenderTheme::SignalForgeDark);
    let mut b = WorkbenchState::from_scene(scene, RenderTheme::SignalForgeDark);
    b.focus_session = FocusSession::new("rustlayout");
    a.set_focus_watch(Some(bus.clone()));
    b.set_focus_watch(Some(bus.clone()));
    a.select_cell(Some(99));
    let sent = a.execute(PaletteCommand::EmitFocus);
    assert!(sent.is_none());
    assert!(bus.is_file(), "{}", a.status_message);
    assert!(!a.poll_focus(), "own message is not re-applied");
    assert!(b.poll_focus(), "{}", b.status_message);
    assert_eq!(b.selection.cell, Some(99));
    assert!(!b.poll_focus(), "unchanged file is not re-applied");
}

// ---------------------------------------------------------------------------------------------
// Background jobs
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn background_jobs_lifecycle_and_cancel() {
    let sh = |script: &str| {
        JobSpec::custom(
            JobKind::Place,
            "/bin/sh",
            vec!["-c".to_owned(), script.to_owned()],
        )
    };
    let mut jobs = BackgroundJobs::default();
    assert_eq!(jobs.status(), &JobStatus::Idle);

    jobs.spawn(sh("echo hello-out; echo hello-err 1>&2"))
        .expect("spawn");
    assert!(jobs.is_running());
    assert!(jobs.spawn(sh("true")).is_err(), "one job at a time");
    let ev = jobs.wait(Duration::from_secs(30)).expect("finished");
    assert_eq!(ev.status, JobStatus::Succeeded(JobKind::Place));
    assert!(ev.reload_workspace, "place writes a revision");
    let tail = jobs.output_tail();
    assert!(tail.iter().any(|l| l.contains("hello-out")), "{tail:?}");
    assert!(tail.iter().any(|l| l == "[stderr] hello-err"), "{tail:?}");

    jobs.spawn(sh("exit 3")).expect("spawn");
    let ev = jobs.wait(Duration::from_secs(30)).expect("finished");
    assert!(
        matches!(ev.status, JobStatus::Failed { code: Some(3), .. }),
        "{:?}",
        ev.status
    );
    assert!(!ev.reload_workspace);

    jobs.spawn(sh("sleep 30")).expect("spawn");
    let t0 = Instant::now();
    assert!(jobs.cancel());
    let ev = jobs
        .wait(Duration::from_secs(10))
        .expect("cancelled promptly");
    assert_eq!(ev.status, JobStatus::Cancelled(JobKind::Place));
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert!(!jobs.is_running());
    assert_eq!(jobs.history().len(), 3);
}

// ---------------------------------------------------------------------------------------------
// Headless egui
// ---------------------------------------------------------------------------------------------

#[test]
fn headless_egui_frames_all_tabs_both_themes_and_idle() {
    let s = placed_workspace("egui");
    let ws = s.path().join("ws");
    let mut state = open(&ws, false);
    assert!(state.scene.is_some());
    for theme in [RenderTheme::SignalForgeDark, RenderTheme::PaperLight] {
        state.set_theme(theme);
        let summary = drive_all_tabs_headless(&mut state);
        assert!(summary.shape_count > 0 && summary.vertex_count > 0);
        for tab in DockTab::ALL {
            assert!(
                summary.text.contains(tab.title()),
                "{theme:?}: missing tab {}",
                tab.title()
            );
        }
        for needle in ["FP", "PL", "CTS", "rev2", "Util%", "Undo"] {
            assert!(summary.text.contains(needle), "{theme:?}: missing {needle}");
        }
        assert!(
            !summary.needs_repaint,
            "{theme:?}: idle frame must not request a repaint"
        );
        assert!(!state.theme_dirty);
    }
    // Each tab individually in the default layout.
    for tab in DockTab::ALL {
        let mut dock = dock_with_active_tab(tab);
        let summary = drive_headless_summary(&mut state, &mut dock, [1600.0, 1000.0]);
        assert!(summary.shape_count > 0, "{tab:?}");
        if tab == DockTab::FloorplanEco {
            assert!(
                summary
                    .text
                    .contains("Commit to Workspace (--base-rev rev2)")
            );
        }
        assert!(!summary.needs_repaint, "{tab:?} must settle");
    }
    // Command palette.
    state.command_palette_open = true;
    let summary = drive_all_tabs_headless(&mut state);
    assert!(summary.text.contains("Command Palette"));
    assert!(summary.text.contains("Fit Die"), "{}", summary.text);
    assert!(!summary.needs_repaint);
    state.command_palette_open = false;
}

#[test]
fn headless_egui_scales_to_a_large_synthetic_scene() {
    let mut state = WorkbenchState::from_scene(rich_scene(60_000), RenderTheme::PaperLight);
    let t0 = Instant::now();
    let summary = drive_all_tabs_headless(&mut state);
    assert!(summary.vertex_count > 0);
    assert!(!summary.needs_repaint);
    assert!(t0.elapsed() < Duration::from_secs(60));
}
