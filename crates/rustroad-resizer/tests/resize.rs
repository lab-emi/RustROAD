// SPDX-License-Identifier: Apache-2.0
use rusteda_core::job::Ctx;
use rusteda_core::netlist::{Conn, GateNetlist, PinDir, PortDir};
use rusteda_formats::{liberty, sdc};
use rusteda_workspace::edits::{Edit, Sink};
use rustroad_core::connectivity::{Direction, Master, MasterPin, PinUse};
use rustroad_resizer::family::{CellKind, Families};
use ruststa::engine::analysis::{AnalysisOptions, EngineAnalysis, Propagation};
use ruststa::engine::incr::{SessionOptions, TimingSession, propagate_backward_all};
use ruststa::engine::input::constr::{CompiledConstraints, CornerLibs};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[path = "support/pdk.rs"]
mod pdk;

fn master(name: &str, width: i64, inputs: &[&str]) -> Master {
    Master {
        buses: BTreeMap::new(),
        obstruction_spacing: BTreeMap::new(),
        name: name.into(),
        class: Some("CORE".into()),
        symmetry: vec!["X".into()],
        site: "site".into(),
        size: [width, 1000],
        pins: inputs
            .iter()
            .map(|p| (*p, Direction::Input))
            .chain([("Y", Direction::Output)])
            .map(|(name, direction)| MasterPin {
                name: name.into(),
                direction: Some(direction),
                use_: PinUse::Signal,
                shape: None,
                ports: vec![],
            })
            .collect(),
        obstructions: vec![],
    }
}

#[test]
fn equivalence_uses_names_truth_tables_and_site_not_drive_suffixes() {
    let source = r#"library (custom) {
        time_unit : "1ns"; capacitive_load_unit (1,pf);
        cell (small) { area : 1;
            pin (A) { direction : input; } pin (B) { direction : input; }
            pin (C) { direction : input; } pin (Y) { direction : output; function : "!(A * B + C)"; }
        }
        cell (big) { area : 2;
            pin (C) { direction : input; } pin (B) { direction : input; }
            pin (A) { direction : input; } pin (Y) { direction : output; function : "(!C) * ((!B) + (!A))"; }
        }
        cell (forbidden) { area : 3; dont_use : true;
            pin (A) { direction : input; } pin (B) { direction : input; }
            pin (C) { direction : input; } pin (Y) { direction : output; function : "!(A * B + C)"; }
        }
        cell (different) { area : 2;
            pin (A) { direction : input; } pin (B) { direction : input; }
            pin (C) { direction : input; } pin (Y) { direction : output; function : "!(A * C + B)"; }
        }
        cell (inv) { area : 1; pin (D) { direction : input; }
            pin (Y) { direction : output; function : "!D"; }
        }
        cell (bfr) { area : 1; pin (D) { direction : input; }
            pin (Y) { direction : output; function : "D"; }
        }
    }"#;
    let lib = liberty::read_text(source, "custom").unwrap();
    let masters: BTreeMap<_, _> = [
        ("small", 100),
        ("big", 200),
        ("forbidden", 300),
        ("different", 200),
    ]
    .into_iter()
    .map(|(n, w)| (n.to_owned(), master(n, w, &["A", "B", "C"])))
    .chain(
        ["inv", "bfr"]
            .into_iter()
            .map(|n| (n.to_owned(), master(n, 100, &["D"]))),
    )
    .collect();
    let families = Families::classify(
        &[("tt".into(), vec![lib.clone()]), ("ss".into(), vec![lib])],
        &masters,
    );
    let (aoi, rank) = families.family("small").unwrap();
    assert_eq!(rank, 0);
    assert_eq!(
        aoi.variants
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>(),
        ["small", "big"]
    );
    assert_eq!(aoi.symmetric_inputs, [vec!["A", "B"]]);
    assert!(families.family("forbidden").is_none());
    assert_eq!(families.family("different").unwrap().0.variants.len(), 1);
    assert_eq!(families.family("inv").unwrap().0.kind, CellKind::Inverter);
    assert_eq!(families.family("bfr").unwrap().0.kind, CellKind::Buffer);
}

#[test]
fn probe_buffers_and_inverters_are_never_candidates_and_pdk_exclusions_are_additive() {
    let names = [
        "sky130_fd_sc_hd__probe_p_8",
        "sky130_fd_sc_hd__probec_p_8",
        "sky130_fd_sc_hd__dlygate4sd1_1",
        "sg13g2_lgcp_1",
        "buf_4",
    ];
    let cells = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let function = if i == 1 { "!A" } else { "A" };
            format!(
                r#"cell ({name}) {{ area : 1; pin (A) {{ direction : input; }}
            pin (Y) {{ direction : output; function : "{function}"; }} }}"#
            )
        })
        .collect::<String>();
    let lib = liberty::read_text(
        &format!(
            "library (custom) {{ time_unit : \"1ns\"; capacitive_load_unit (1,pf); {cells} }}"
        ),
        "custom",
    )
    .unwrap();
    let masters = names
        .into_iter()
        .map(|name| (name.into(), master(name, 100, &["A"])))
        .collect();
    let corners = [("tt".to_string(), vec![lib])];
    let families = Families::classify(&corners, &masters);
    assert!(families.family(names[0]).is_none());
    assert!(families.family(names[1]).is_none());
    assert_eq!(families.buffers().count(), 3);
    let patterns = ["*dlygate*".into(), "sg13g2_lgcp_1".into()];
    let policy = rustroad_core::dont_use::DontUse::new(&patterns).unwrap();
    let filtered = Families::classify_with_dont_use(&corners, &masters, policy);
    assert_eq!(
        filtered
            .buffers()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>(),
        ["buf_4"]
    );
}

#[test]
fn mixed_edits_reuse_ruststa_and_match_fresh_full_analysis() {
    let Some(lib) = pdk::sky130_typical() else {
        eprintln!("SKY130A Liberty unavailable, skipping external-library timing benchmark");
        return;
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    pool.install(|| benchmark(lib));
}

fn benchmark(lib: PathBuf) {
    const LANES: usize = 2;
    const MOVES: usize = 48;
    const WEAK: &str = "sky130_fd_sc_hd__buf_1";
    const STRONG: &str = "sky130_fd_sc_hd__buf_4";
    let library = liberty::read_file(&lib).unwrap();
    let mut netlist = GateNetlist::new("bench").unwrap();
    let buf = netlist
        .add_cell_type(WEAK, &[("A", PinDir::Input), ("X", PinDir::Output)])
        .unwrap();
    for i in 0..LANES {
        let din = netlist
            .add_port(&format!("a{i}"), PortDir::Input, None)
            .unwrap();
        let dout = netlist
            .add_port(&format!("q{i}"), PortDir::Output, None)
            .unwrap();
        let mid = netlist.add_net(Some(&format!("n{i}")), None).unwrap();
        let src = netlist.add_instance(&format!("src{i}"), buf).unwrap();
        let sink = netlist.add_instance(&format!("sink{i}"), buf).unwrap();
        netlist
            .connect(src, "A", Conn::Net(netlist.ports()[din].bits[0]))
            .unwrap();
        netlist.connect(src, "X", Conn::Net(mid)).unwrap();
        netlist.connect(sink, "A", Conn::Net(mid)).unwrap();
        netlist
            .connect(sink, "X", Conn::Net(netlist.ports()[dout].bits[0]))
            .unwrap();
    }
    let source = sdc::Source::new(
        "bench.sdc",
        "create_clock -name ext -period 3\nset_input_delay -clock ext 0.1 [get_ports a*]\nset_output_delay -clock ext 0.1 [get_ports q*]\n",
    );
    let (sdc, diags) = sdc::read(&[source], &sdc::Env::default(), &sdc::Limits::default());
    assert!(diags.is_empty(), "{diags:?}");
    let options = AnalysisOptions::ideal();
    let mut session = TimingSession::with_options(
        netlist,
        vec![("tt".into(), vec![library])],
        sdc.clone(),
        SessionOptions {
            analysis: options.clone(),
            intern_library_cells: false,
            backward: true,
        },
    )
    .unwrap();
    let mut incremental = Duration::ZERO;
    let mut fresh = Duration::ZERO;
    let mut fanout = 0;
    for step in 0..MOVES {
        let i = step % LANES;
        let edit = match step / LANES % 4 {
            action @ (0 | 2) => Edit::Resize {
                instance: format!("src{i}"),
                cell: if action == 0 {
                    STRONG.into()
                } else {
                    WEAK.into()
                },
            },
            1 => Edit::InsertBuffer {
                net: format!("n{i}"),
                cell: WEAK.into(),
                instance: format!("added{i}"),
                net_out: format!("split{i}"),
                sinks: vec![Sink::Pin {
                    instance: format!("sink{i}"),
                    pin: "A".into(),
                }],
            },
            _ => Edit::RemoveBuffer {
                instance: format!("added{i}"),
            },
        };
        let start = Instant::now();
        let stats = session.apply_named_edits(&[edit]).unwrap();
        incremental += start.elapsed();
        assert!(stats.forward_nodes_evaluated < stats.total_nodes);
        fanout += stats.forward_nodes_evaluated;
        let start = Instant::now();
        let frozen = session.netlist().freeze();
        let corner = [CornerLibs::new("tt", &session.corner_libs()[0].1)];
        let constraints = CompiledConstraints::compile(&sdc, &frozen, &corner).unwrap();
        let (reference, state) = EngineAnalysis::analyze_with(
            &frozen,
            &corner,
            None,
            constraints,
            &options,
            Ctx::NONE,
            Propagation::Full,
            true,
        )
        .unwrap();
        let full = &reference.corners[0];
        let backward = propagate_backward_all(
            &reference.graph,
            &state.lowered[0],
            &full.propagated,
            &full.node_values,
            &full.endpoints.records,
        );
        fresh += start.elapsed();
        let incremental_values = &session.corners()[0].node_values;
        let full_values = &full.node_values;
        let bits = |a: &[f64], b: &[f64]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
        };
        assert!(bits(&incremental_values.arr, &full_values.arr));
        assert!(bits(&incremental_values.slew, &full_values.slew));
        assert_eq!(incremental_values.pred, full_values.pred);
        assert!(bits(
            &session.backward(0).unwrap().node_req,
            &backward.node_req
        ));
    }
    session.verify_against_full().unwrap();
    let speedup = fresh.as_secs_f64() / incremental.as_secs_f64();
    eprintln!(
        "{MOVES} edits, {fanout} node evaluations, incremental {incremental:?}, fresh {fresh:?}, {speedup:.2}x"
    );
    assert!(
        speedup >= 2.5,
        "in-memory incremental speedup {speedup:.2}x"
    );
}
