// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::{Phase, WireRates};
use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use rustroad_workspace::pdk::{ImportSources, import_pdk};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[path = "pdk.rs"]
mod pdk;

const WEAK: &str = "sky130_fd_sc_hd__buf_1";
const STRONG: &str = "sky130_fd_sc_hd__buf_4";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "resize-physical-benchmark-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, data: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        path
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn physical_rc_edits_match_fresh_timing_bit_for_bit() {
    let Some(lib) = pdk::sky130_typical() else {
        eprintln!("SKY130A unavailable, skipping distributed-RC timing parity");
        return;
    };
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| check(lib));
}

fn check(lib: PathBuf) {
    let dir = lib.parent().unwrap().parent().unwrap();
    let scratch = Scratch::new();
    let workspace = scratch.0.join("workspace");
    let sources = ImportSources {
        technology_lef: dir.join("techlef/sky130_fd_sc_hd__nom.tlef"),
        cell_lef: dir.join("lef/sky130_fd_sc_hd.lef"),
        netlist: scratch.file(
            "bench.v",
            r#"
module bench(input a, input b, output y, output z);
wire n0, n1;
sky130_fd_sc_hd__buf_1 src0 (.A(a), .X(n0));
sky130_fd_sc_hd__buf_1 sink0 (.A(n0), .X(y));
sky130_fd_sc_hd__buf_1 src1 (.A(b), .X(n1));
sky130_fd_sc_hd__buf_1 sink1 (.A(n1), .X(z));
endmodule
"#,
        ),
        floorplan: scratch.file(
            "floorplan.json",
            r#"{
    "name": "bench", "units_per_micron": 1000,
    "die_area": {"lx": 0, "ly": 0, "ux": 46000, "uy": 8160},
    "core_area": {"lx": 0, "ly": 0, "ux": 46000, "uy": 8160},
    "site": {"name": "unithd", "width": 460, "height": 2720},
    "rows": [
        {"x_start": 0, "x_end": 46000, "y": 0},
        {"x_start": 0, "x_end": 46000, "y": 2720},
        {"x_start": 0, "x_end": 46000, "y": 5440}
    ]
}"#,
        ),
    };
    let placement_limits = Limits::default();
    import_pdk(
        &workspace,
        "rev0",
        &sources,
        &placement_limits,
        &ConnectivityLimits::default(),
    )
    .unwrap();
    rustroad_workspace::place(&workspace, "rev1", &placement_limits).unwrap();
    let snapshot =
        rustroad_workspace::resize::read_base(&workspace, "rev2", &placement_limits).unwrap();
    let catalog =
        rustroad_workspace::resize::read_catalog(&snapshot, &BTreeSet::from([WEAK, STRONG]), true)
            .unwrap();
    let metadata = snapshot.metadata();
    let bundle = metadata.physical.as_ref().unwrap();
    let rates = WireModel::new(
        bundle,
        None,
        Some(WireRates {
            ohm_per_um: 0.3,
            pf_per_um: 0.00015,
        }),
        &catalog.layer_rc,
        None,
    )
    .unwrap();
    let limits = ResizerLimits::default();
    let mut legal = Legalizer::new(&metadata.design, bundle, snapshot.records(), &limits).unwrap();
    let (model, netlist) = Model::from_bundle(bundle, catalog.masters).unwrap();
    let mut rc = RcTable::new(&model, &netlist, &legal, Phase::PostPlace, &rates).unwrap();
    assert!(rc.source.nets.iter().any(|net| net.total_cap_pf > 0.0));
    let constraints = scratch.file(
        "bench.sdc",
        "create_clock -name ext -period 3\n\
        set_input_delay -clock ext 0.02 [get_ports {a b}]\n\
        set_output_delay -clock ext 0.2 [get_ports {y z}]\n",
    );
    let sdc = crate::read_sdc(&constraints).unwrap();
    let libs = vec![(
        "tt".into(),
        vec![rusteda_formats::liberty::read_file(&lib).unwrap()],
    )];
    let mut timing = Timing::new(netlist, libs, sdc, &mut rc, &limits).unwrap();
    let mut checks = timing.current.checks.clone();
    let mut incremental = Duration::ZERO;
    let mut fresh = Duration::ZERO;
    let mut sink_net = ["n0".to_owned(), "n1".to_owned()];
    let mut strong = [false; 2];
    const MOVES: usize = 40;
    for step in 0..MOVES {
        let lane = step % 2;
        let (edit, instance, master, anchor) = if (step / 2) % 4 == 3 {
            let name = format!("add{step}");
            let net_out = format!("edge{step}");
            let edit = Edit::InsertBuffer {
                net: std::mem::replace(&mut sink_net[lane], net_out.clone()),
                cell: WEAK.to_owned(),
                instance: name.clone(),
                net_out,
                sinks: vec![edits::Sink::Pin {
                    instance: format!("sink{lane}"),
                    pin: "A".to_owned(),
                }],
            };
            (edit, name, WEAK, [23000 + (step as i64) * 460 / 2, 2720])
        } else {
            strong[lane] = !strong[lane];
            let master = if strong[lane] { STRONG } else { WEAK };
            let name = format!("src{lane}");
            let (current, _) = legal.position(&name).unwrap();
            let edit = Edit::Resize {
                instance: name.clone(),
                cell: master.to_owned(),
            };
            (edit, name, master, [current.x, current.y])
        };
        let placement = legal
            .plan(&instance, &model.masters[master], anchor, &|_, _, _| {
                Ok(true)
            })
            .unwrap()
            .unwrap();
        let start = Instant::now();
        assert!(
            timing
                .try_batch(
                    &Estimate {
                        model: &model,
                        legal: &legal,
                        rates: &rates,
                    },
                    &mut rc,
                    &[edit],
                    Some((&instance, placement)),
                    &mut checks,
                    |_| true,
                    None,
                    |_, _, _, _| true,
                )
                .unwrap()
        );
        incremental += start.elapsed();
        legal.apply(&instance, placement);
        let candidate = &timing.current;
        let nl = &candidate.netlist;
        let mut fresh_rc = RcTable::new(&model, nl, &legal, Phase::PostPlace, &rates).unwrap();
        let start = Instant::now();
        let (full, reference_checks) = timing
            .analyze_state(nl, &mut fresh_rc, None, None, false)
            .unwrap()
            .unwrap();
        fresh += start.elapsed();
        let inc = &candidate.state.corners[0].node_values;
        let reference = &full.corners[0].node_values;
        let equal_bits = |a: &[f64], b: &[f64]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
        };
        assert!(
            equal_bits(&inc.arr, &reference.arr),
            "arrival bits after edit {step}"
        );
        assert!(
            equal_bits(&inc.slew, &reference.slew),
            "slew bits after edit {step}"
        );
        assert_eq!(inc.pred, reference.pred, "predecessors after edit {step}");
        assert!(equal_bits(
            &candidate.state.backward[0].node_req,
            &full.backward[0].node_req
        ));
        assert_eq!(checks.corners, reference_checks.corners);
    }
    let ratio = fresh.as_secs_f64() / incremental.as_secs_f64();
    eprintln!(
        "{MOVES} edits with live distributed RC, incremental {incremental:?}, fresh {fresh:?}, {ratio:.2}x"
    );
    assert!(
        ratio >= 2.5,
        "in-memory physical timing speedup {ratio:.2}x"
    );
}

/// A deterministic random stream with disjoint lanes. Swapping AND pins
/// changes the arc, even though its truth table is symmetric. Each clone
/// has separate fanout, and every moved load has two live source networks.
#[test]
fn mixed_physical_session_500_edits_and_refresh() {
    let Some(lib) = pdk::sky130_typical() else {
        eprintln!("SKY130A unavailable, skipping physical ECO stress test");
        return;
    };
    rayon::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap()
        .install(|| stress(lib));
}

fn stress(lib: PathBuf) {
    use std::fmt::Write as _;
    const LANES: usize = 24;
    const AND: &str = "sky130_fd_sc_hd__and2_1";
    let scratch = Scratch::new();
    let dir = lib.parent().unwrap().parent().unwrap();
    let workspace = scratch.0.join("stress");
    let mut ports = Vec::new();
    let mut gates = String::new();
    for i in 0..LANES {
        ports.push(format!("input a{i}, input b{i}, output y{i}, output z{i}"));
        writeln!(
            gates,
            "wire n{i}, m{i}, q{i};
        {WEAK} src{i} (.A(a{i}), .X(n{i}));
        {WEAK} aux{i} (.A(b{i}), .X(m{i}));
        {AND} gate{i} (.A(n{i}), .B(m{i}), .X(q{i}));
        {WEAK} tail{i} (.A(q{i}), .X(y{i}));
        {WEAK} load{i} (.A(n{i}), .X(z{i}));"
        )
        .unwrap();
        for j in 0..4 {
            ports.push(format!("output f{i}_{j}"));
            writeln!(gates, "{WEAK} fan{i}_{j} (.A(q{i}), .X(f{i}_{j}));").unwrap();
        }
    }
    let sources = ImportSources {
        technology_lef: dir.join("techlef/sky130_fd_sc_hd__nom.tlef"),
        cell_lef: dir.join("lef/sky130_fd_sc_hd.lef"),
        netlist: scratch.file(
            "stress.v",
            &format!("module stress({});\n{gates}\nendmodule\n", ports.join(", ")),
        ),
        floorplan: scratch.file(
            "floorplan.json",
            &format!(
                r#"{{
        "name":"stress","units_per_micron":1000,
        "die_area":{{"lx":0,"ly":0,"ux":184000,"uy":27200}},
        "core_area":{{"lx":0,"ly":0,"ux":184000,"uy":27200}},
        "site":{{"name":"unithd","width":460,"height":2720}},
        "rows":[{}]}}"#,
                (0..10)
                    .map(|r| format!(r#"{{"x_start":0,"x_end":184000,"y":{}}}"#, r * 2720))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ),
    };
    let placement = Limits::default();
    import_pdk(
        &workspace,
        "rev0",
        &sources,
        &placement,
        &ConnectivityLimits::default(),
    )
    .unwrap();
    rustroad_workspace::place(&workspace, "rev1", &placement).unwrap();
    let snap = rustroad_workspace::resize::read_base(&workspace, "rev2", &placement).unwrap();
    let catalog =
        rustroad_workspace::resize::read_catalog(&snap, &BTreeSet::from([WEAK, STRONG, AND]), true)
            .unwrap();
    let metadata = snap.metadata();
    let bundle = metadata.physical.as_ref().unwrap();
    let rates = WireModel::new(bundle, None, None, &catalog.layer_rc, None).unwrap();
    let limits = ResizerLimits::default();
    let mut legal = Legalizer::new(&metadata.design, bundle, snap.records(), &limits).unwrap();
    let (model, netlist) = Model::from_bundle(bundle, catalog.masters).unwrap();
    let mut rc = RcTable::new(&model, &netlist, &legal, Phase::PostPlace, &rates).unwrap();
    let sdc=crate::read_sdc(&scratch.file("stress.sdc","create_clock -name ext -period 1\nset_input_delay -clock ext 0.02 [all_inputs]\nset_output_delay -clock ext 0.2 [all_outputs]\nset_load 0.03 [all_outputs]\nset_max_transition 0.35 [current_design]\n")).unwrap();
    let libs = [
        ("tt", "tt_025C_1v80"),
        ("ss", "ss_100C_1v60"),
        ("ff", "ff_n40C_1v95"),
    ]
    .map(|(name, suffix)| {
        let path = dir.join(format!("lib/sky130_fd_sc_hd__{suffix}.lib"));
        (
            name.to_owned(),
            vec![rusteda_formats::liberty::read_file(&path).unwrap()],
        )
    });
    let mut timing = Timing::new(netlist, libs.into(), sdc, &mut rc, &limits).unwrap();
    let mut checks = timing.current.checks.clone();
    let mut seed = 0x9ca5c42du32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    let mut counts = [0; 5];
    let mut accepted = 0;
    let mut rebounds = 0;
    let mut clones = [0; LANES];
    for step in 0..500 {
        let lane = random() % LANES;
        let mut kind = random() % 5;
        if kind == 3 && clones[lane] == 4 {
            kind = 1
        }
        counts[kind] += 1;
        let commit = random() % 4 != 0;
        let nl = &timing.current.netlist;
        let pin = |name: &str| nl.find_pin(nl.find_instance(name).unwrap(), "A").unwrap();
        let net = |p| match nl.pin(p).unwrap().conn.unwrap() {
            Conn::Net(n) => n,
            _ => unreachable!(),
        };
        let mut moves = Vec::new();
        let mut edits = Vec::new();
        let mut placement = None;
        let mut place = |instance: String, master: &str, reference: &str| {
            let (anchor, _) = legal.position(reference).unwrap();
            let edit = legal
                .plan(
                    &instance,
                    &model.masters[master],
                    [anchor.x, anchor.y],
                    &|_, _, _| Ok(true),
                )
                .unwrap()
                .unwrap();
            placement = Some((instance, edit));
        };
        let gate = format!("gate{lane}");
        match kind {
            0 => {
                let name = format!("src{lane}");
                let cell = if crate::model::pin_info(nl, pin(&name)).cell == WEAK {
                    STRONG
                } else {
                    WEAK
                };
                place(name.clone(), cell, &name);
                edits.push(Edit::Resize {
                    instance: name,
                    cell: cell.into(),
                });
            }
            1 => {
                let instance = format!("buf{step}");
                let tail = format!("tail{lane}");
                place(instance.clone(), WEAK, &tail);
                edits.push(Edit::InsertBuffer {
                    net: nl.net_label(net(pin(&tail))).to_string(),
                    cell: WEAK.into(),
                    instance,
                    net_out: format!("wire{step}"),
                    sinks: vec![edits::Sink::Pin {
                        instance: tail,
                        pin: "A".into(),
                    }],
                });
            }
            2 => edits.push(Edit::SwapPins {
                instance: gate,
                pin_a: "A".into(),
                pin_b: "B".into(),
            }),
            3 => {
                let new_instance = format!("clone{step}");
                place(new_instance.clone(), AND, &gate);
                edits.push(Edit::Clone {
                    instance: gate,
                    new_instance,
                    new_net: format!("cloned{step}"),
                    sinks: vec![edits::Sink::Pin {
                        instance: format!("fan{lane}_{}", clones[lane]),
                        pin: "A".into(),
                    }],
                });
            }
            _ => {
                let load = pin(&format!("load{lane}"));
                let first = nl.find_net(&format!("n{lane}"), None).unwrap();
                let second = nl.find_net(&format!("m{lane}"), None).unwrap();
                moves.push((load, if net(load) == first { second } else { first }));
            }
        }
        let estimate = Estimate {
            model: &model,
            legal: &legal,
            rates: &rates,
        };
        let candidate = if moves.is_empty() {
            timing.try_batch(
                &estimate,
                &mut rc,
                &edits,
                placement.as_ref().map(|(name, p)| (name.as_str(), *p)),
                &mut checks,
                |_| true,
                None,
                |_, _, _, _| commit,
            )
        } else {
            let mut stats = crate::SetupStats::default();
            let mut trial = SetupTrial {
                primary: 1,
                concurrent: step % 3 != 0,
                stats: &mut stats,
                accept: &|_, _, _| commit,
            };
            timing.try_setup(
                &estimate,
                &mut rc,
                &[],
                &moves,
                &mut checks,
                &mut trial,
                |_| true,
            )
        }
        .unwrap_or_else(|e| panic!("step {step} {kind} {e:?}"));
        assert_eq!(candidate, commit);
        if candidate {
            if let Some((name, pos)) = placement {
                legal.apply(&name, pos);
            }
            if kind == 3 {
                clones[lane] += 1;
            }
            accepted += 1;
        }
        assert_eq!(
            timing.profile.full_trials, 0,
            "unexpected rebuild at {step} kind {kind}"
        );
        let live = &timing.current.netlist;
        let mut fresh_rc = RcTable::new(&model, live, &legal, Phase::PostPlace, &rates).unwrap();
        let (fresh, reference) = timing
            .analyze_state(live, &mut fresh_rc, None, None, false)
            .unwrap()
            .unwrap();
        refresh::verify(&timing.current.state, &checks, &fresh, &reference)
            .unwrap_or_else(|e| panic!("step {step} {kind} {e:?}"));
        // Exercise the non-checkpoint fallback with a live overlay. The
        // reference above was rebuilt without sharing reductions or solves.
        if step % 19 == 0 && timing.current.state.edited && timing.current.state.live.is_some() {
            let (rebound, rc_checks) = timing
                .analyze_state(live, &mut fresh_rc, Some(Default::default()), None, true)
                .unwrap()
                .unwrap();
            refresh::verify(&rebound, &rc_checks, &fresh, &reference)
                .unwrap_or_else(|e| panic!("live rebind at {step} {kind} {e:?}"));
            rebounds += 1;
        }
        assert_eq!(timing.profile.refreshes, accepted / 8);
    }
    let stats = &timing.profile;
    eprintln!(
        "500 ECOs {counts:?}, accepted {accepted}, rolled back {}, {stats:?}",
        500 - accepted
    );
    assert!(rebounds > 0);
    eprintln!("{rebounds} live rebinds matched the cold oracle");
    assert_eq!(stats.sparse_trials, 500);
    assert!(stats.waveform_nodes * 100 <= stats.corner_nodes * 15);
    assert!(stats.forward_nodes * 100 <= stats.corner_nodes * 15);
    // Negative control. A one-bit fault must be caught on the eighth batch.
    while timing.committed % 8 != 7 {
        timing.checkpoint(&mut rc, &checks).unwrap();
    }
    let slew = timing.current.state.corners[0]
        .node_values
        .slew
        .iter_mut()
        .find(|x| x.is_finite())
        .unwrap();
    *slew = f64::from_bits(slew.to_bits() ^ 1);
    let error = timing.checkpoint(&mut rc, &checks).unwrap_err();
    assert!(error.to_string().contains("slew"), "{error}");
    eprintln!("eighth-batch negative control detected {error}");
}
