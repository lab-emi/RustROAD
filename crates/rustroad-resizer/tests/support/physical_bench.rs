// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::{Phase, WireRates};
use rustroad_core::Limits;
use rustroad_core::connectivity::ConnectivityLimits;
use rustroad_workspace::pdk::{ImportSources, import_pdk};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[path = "pdk.rs"]
mod pdk;

const WEAK: &str = "sky130_fd_sc_hd__buf_1";
const STRONG: &str = "sky130_fd_sc_hd__buf_4";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../.work/resize-physical-benchmark-{}",
            std::process::id()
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
        let (candidate, _) = timing
            .try_edit(
                &Estimate {
                    model: &model,
                    legal: &legal,
                    rates: &rates,
                },
                &mut rc,
                &edit,
                Some((&instance, placement)),
            )
            .unwrap();
        incremental += start.elapsed();
        legal.apply(&instance, placement);
        let nl = candidate.netlist.clone();
        let mut fresh_rc = RcTable::new(&model, &nl, &legal, Phase::PostPlace, &rates).unwrap();
        let start = Instant::now();
        let full = timing.analyze(nl, &mut fresh_rc, None).unwrap();
        fresh += start.elapsed();
        let inc = &candidate.state.corners[0].node_values;
        let reference = &full.state.corners[0].node_values;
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
            &full.state.backward[0].node_req
        ));
        assert_eq!(candidate.checks.corners, full.checks.corners);
        timing.accept(candidate);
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
