// SPDX-License-Identifier: Apache-2.0
//! Multi-corner timing transactions. Liberty/SDC are read once and the
//! previous lowered RustSTA state seeds each dirty cone.
use crate::legalize::{Legalizer, PlacementEdit};
use crate::model::{Model, cell_pins};
use crate::rc::{RcTable, WireModel};
use crate::{CornerMetrics, DrvCounts, Error, ResizerLimits, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use rusteda_core::job::{Ctx, Diag};
use rusteda_core::liberty::Library;
use rusteda_core::netlist::{Conn, GateNetlist, NetId, PinId};
use rusteda_formats::{sdc::Sdc, spef};
use rusteda_workspace::edits::{self, Edit};
use ruststa::engine::analysis::{
    AnalysisOptions, CornerAnalysis, CornerScreen, EngineAnalysis, Propagation, PropagationRecord,
    WireModelOption,
};
use ruststa::engine::delay::spef::{ParasiticInput, ReductionCache};
use ruststa::engine::graph::TimingGraph;
use ruststa::engine::incr::{
    CornerBackwardState, NodeMapping, PriorAnalysis, PriorCorner, SessionNodeKey,
    propagate_backward_all, propagate_backward_cone, session_node_keys,
};
use ruststa::engine::input::constr::{CompiledConstraints, CornerLibs};
use ruststa::engine::limits::LimitKind;
use ruststa::engine::prop::lower::LoweredCorner;
use ruststa::engine::types::NodeId;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) struct Timing {
    slew_derate: f64,
    corner_libs: Vec<(String, Vec<Library>)>,
    current: Candidate,
    sdc: Sdc,
    options: AnalysisOptions,
    compute_backward: bool,
    reductions: Vec<Arc<ReductionCache>>,
}

pub(crate) struct Candidate {
    pub netlist: GateNetlist,
    state: CandidateState,
    pub checks: Checks,
}

struct CandidateState {
    graph: TimingGraph,
    corners: Vec<CornerAnalysis>,
    lowered: Vec<LoweredCorner<'static>>,
    backward: Vec<CornerBackwardState>,
    keys: Vec<SessionNodeKey>,
    pub forward_nodes: u64,
}

pub(crate) struct TimingView<'a> {
    pub nl: &'a GateNetlist,
    pub graph: &'a TimingGraph,
    pub corners: &'a [CornerAnalysis],
    lowered: &'a [LoweredCorner<'static>],
    pub backward: &'a [CornerBackwardState],
    pub keys: &'a [SessionNodeKey],
}

#[derive(Default)]
pub(crate) struct Checks {
    pub corners: Vec<CornerMetrics>,
    // Soft transition goals drive sizing only. Preserve unmodified hard
    // limits and counts in drvs and in the published corner summaries.
    pub slew_goals: FxHashMap<(usize, SessionNodeKey, LimitKind), f64>,
    pub drvs: FxHashMap<(usize, SessionNodeKey, LimitKind), f64>,
    pub setup: FxHashMap<(usize, SessionNodeKey), f64>,
    pub hold: FxHashMap<(usize, SessionNodeKey), f64>,
}

pub(crate) type RcUndo = Vec<(NetId, Option<spef::Net>)>;

impl Candidate {
    pub fn forward_nodes(&self) -> u64 {
        self.state.forward_nodes
    }
}

impl Timing {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by integration test support")
    )]
    pub fn new(
        netlist: GateNetlist,
        libs: Vec<(String, Vec<Library>)>,
        sdc: Sdc,
        rc: &mut RcTable,
        limits: &ResizerLimits,
    ) -> Result<Self> {
        Self::new_with_device(
            netlist,
            libs,
            sdc,
            rc,
            limits,
            rusteda_compute::device::DeviceChoice::Cpu,
            true,
        )
    }

    pub fn new_with_device(
        netlist: GateNetlist,
        libs: Vec<(String, Vec<Library>)>,
        sdc: Sdc,
        rc: &mut RcTable,
        limits: &ResizerLimits,
        device: rusteda_compute::device::DeviceChoice,
        compute_backward: bool,
    ) -> Result<Self> {
        use rusteda_compute::device::DeviceChoice;
        use ruststa::engine::prop::lower::BackendKind as StaBackendKind;

        let backend = match device {
            DeviceChoice::Cpu | DeviceChoice::Auto => StaBackendKind::Cpu,
            DeviceChoice::Gpu => StaBackendKind::Gpu,
            DeviceChoice::Metal => StaBackendKind::Metal,
            DeviceChoice::Cuda => StaBackendKind::Cuda,
        };
        let options = AnalysisOptions {
            backend,
            device: Some(device),
            max_limit_rows: limits.max_drv_rows,
            max_state_bytes: limits.max_timing_bytes,
            concurrent_corners: true,
            ..AnalysisOptions::ideal()
        };
        let keys = session_node_keys(&netlist);
        let corners: Vec<_> = libs
            .iter()
            .map(|(name, corner_libs)| CornerLibs::new(name, corner_libs))
            .collect();
        let names: Vec<_> = libs.iter().map(|(name, _)| name.clone()).collect();
        let frozen = netlist.freeze();
        let constraints = CompiledConstraints::compile(&sdc, &frozen, &corners)
            .map_err(|e| timing_diags(e.diags))?;
        let reductions: Vec<_> = names
            .iter()
            .map(|_| Arc::new(ReductionCache::default()))
            .collect();
        let (analysis, record) = with_rc(rc, options.clone(), &names, &reductions, |options| {
            EngineAnalysis::analyze_with_shared_libs(
                &frozen,
                &corners,
                None,
                constraints,
                &options,
                Ctx::NONE,
                Propagation::Full,
                true,
            )
            .map_err(timing_diags)
        })?;
        let backward = if compute_backward {
            analysis
                .corners
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    propagate_backward_all(
                        &analysis.graph,
                        &record.lowered[i],
                        &c.propagated,
                        &c.node_values,
                        &c.endpoints.records,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let checks = Checks::new(&keys, &analysis.corners, limits.slew_derate)?;
        let current = Candidate {
            netlist,
            state: CandidateState {
                graph: analysis.graph,
                corners: analysis.corners,
                lowered: record.lowered,
                backward,
                keys,
                forward_nodes: record.evaluated.iter().sum(),
            },
            checks,
        };
        Ok(Self {
            reductions,
            corner_libs: libs,
            slew_derate: limits.slew_derate,
            current,
            sdc,
            options,
            compute_backward,
        })
    }

    pub fn into_inputs(self) -> (Vec<(String, Vec<Library>)>, Sdc) {
        (self.corner_libs, self.sdc)
    }

    pub fn view(&self) -> TimingView<'_> {
        let c = &self.current;
        TimingView {
            nl: &c.netlist,
            graph: &c.state.graph,
            corners: &c.state.corners,
            lowered: &c.state.lowered,
            backward: &c.state.backward,
            keys: &c.state.keys,
        }
    }

    pub fn try_edit(
        &self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edit: &Edit,
        placement: Option<(&str, PlacementEdit)>,
    ) -> Result<(Candidate, RcUndo)> {
        let prior_view = self.view();
        let mut nl = prior_view.nl.clone();
        let applied = edits::apply(&mut nl, edit, &|name| {
            estimate.model.masters.get(name).map(cell_pins)
        })?;
        let mut touched: BTreeSet<_> = applied.nets.into_iter().collect();
        if let Some((inst, _)) = placement {
            for design in [prior_view.nl, &nl] {
                if let Some(id) = design.find_instance(inst) {
                    for &p in &design.instance(id)?.connected {
                        if let Some(Conn::Net(n)) = design.pin(p)?.conn {
                            touched.insert(n);
                        }
                    }
                }
            }
        }
        let dirty = dirty_keys(&nl, &touched, estimate.model)?;
        let patch = RcTable::estimate_edits(
            estimate.model,
            &nl,
            estimate.legal,
            placement,
            estimate.rates,
            &touched,
        )?;
        let undo = rc.patch(patch);
        match self.analyze(nl, rc, Some(dirty)) {
            Ok(candidate) => Ok((candidate, undo)),
            Err(e) => {
                rc.rollback(undo);
                Err(e)
            }
        }
    }

    /// Apply a batch of edits with pre-legalized placements in a single
    /// incremental STA transaction.
    pub fn try_edits(
        &self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edits: &[Edit],
        legal_after: &Legalizer,
        placed_instances: &[&str],
    ) -> Result<(Candidate, RcUndo)> {
        self.try_edits_with_moves(estimate, rc, edits, &[], legal_after, placed_instances)
    }

    /// The uncommitted candidate includes both structural edits and load
    /// transfers. Re-estimate both ends of each transfer.
    pub fn try_edits_with_moves(
        &self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edits: &[Edit],
        moves: &[(PinId, NetId)],
        legal_after: &Legalizer,
        placed_instances: &[&str],
    ) -> Result<(Candidate, RcUndo)> {
        let prior_view = self.view();
        let mut nl = prior_view.nl.clone();
        let mut touched = BTreeSet::new();
        for &(pin, to) in moves {
            if let Conn::Net(from) = nl.move_pin(pin, Conn::Net(to))? {
                touched.insert(from);
            }
            touched.insert(to);
        }
        for edit in edits {
            let applied = edits::apply(&mut nl, edit, &|name| {
                estimate.model.masters.get(name).map(cell_pins)
            })?;
            touched.extend(applied.nets);
        }
        for &inst in placed_instances {
            for design in [prior_view.nl, &nl] {
                if let Some(id) = design.find_instance(inst) {
                    for &p in &design.instance(id)?.connected {
                        if let Some(Conn::Net(n)) = design.pin(p)?.conn {
                            touched.insert(n);
                        }
                    }
                }
            }
        }
        let dirty = dirty_keys(&nl, &touched, estimate.model)?;
        let patch = RcTable::estimate_edits(
            estimate.model,
            &nl,
            legal_after,
            None,
            estimate.rates,
            &touched,
        )?;
        let undo = rc.patch(patch);
        match self.analyze(nl, rc, Some(dirty)) {
            Ok(candidate) => Ok((candidate, undo)),
            Err(e) => {
                rc.rollback(undo);
                Err(e)
            }
        }
    }

    pub fn accept(&mut self, candidate: Candidate) {
        self.current = candidate;
    }

    pub fn forward_nodes(&self) -> u64 {
        self.current.state.forward_nodes
    }

    // TimingSession's public edit API cannot replace its RC input. Use the
    // same public RustSTA cone engine with newly bound physical parasitics.
    // `corner_libs` owns the parsed libraries, so no candidate clones or reloads them.
    fn analyze(
        &self,
        nl: GateNetlist,
        rc: &mut RcTable,
        dirty: Option<FxHashSet<SessionNodeKey>>,
    ) -> Result<Candidate> {
        let (state, checks) = self
            .analyze_state(&nl, rc, dirty, None)?
            .expect("unscreened transaction");
        Ok(Candidate {
            netlist: nl,
            state,
            checks,
        })
    }

    fn analyze_state(
        &self,
        nl: &GateNetlist,
        rc: &mut RcTable,
        dirty: Option<FxHashSet<SessionNodeKey>>,
        mut trial: Option<&mut SetupTrial<'_>>,
    ) -> Result<Option<(CandidateState, Checks)>> {
        let old = self.view();
        let keys = session_node_keys(nl);
        let mapping = dirty.as_ref().map(|dirty| {
            let index = old
                .keys
                .iter()
                .enumerate()
                .map(|(i, &k)| (k, NodeId(i as u32)))
                .collect();
            NodeMapping::from_key_index(&index, old.keys.len(), &keys, dirty)
        });
        let prior = PriorAnalysis {
            graph: old.graph,
            corners: old
                .corners
                .iter()
                .zip(old.lowered)
                .map(|(c, lowered)| PriorCorner {
                    lowered,
                    node_values: &c.node_values,
                })
                .collect(),
        };
        let propagation = mapping
            .as_ref()
            .map_or(Propagation::Full, |mapping| Propagation::Cone {
                prior: &prior,
                mapping,
            });
        let corners: Vec<_> = self
            .corner_libs
            .iter()
            .map(|(name, libs)| CornerLibs::new(name, libs))
            .collect();
        let names: Vec<_> = self
            .corner_libs
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let compiled_libs = dirty
            .as_ref()
            .map(|_| old.corners.iter().map(|c| Arc::clone(&c.lib)).collect());
        let frozen = nl.freeze();
        let constraints = CompiledConstraints::compile(&self.sdc, &frozen, &corners)
            .map_err(|e| timing_diags(e.diags))?;
        let primary = trial.as_ref().map(|t| t.primary);
        let mut failure = None;
        let mut first_work = (0, 0, 0);
        let mut accept = |corner: &CornerAnalysis, record: &PropagationRecord| {
            let t = trial.as_ref().expect("selected setup corner");
            first_work = work(record);
            match Checks::new(&keys, std::slice::from_ref(corner), self.slew_derate) {
                Ok(checks) => (t.accept)(&checks, Some(t.primary)),
                Err(e) => {
                    failure = Some(e);
                    false
                }
            }
        };
        let screen = primary.map(|index| CornerScreen {
            index,
            accept: &mut accept,
        });
        let outcome = with_rc(
            rc,
            self.options.clone(),
            &names,
            // An independent full reanalysis must not read or replace
            // the live session's per-net reductions.
            if mapping.is_some() {
                &self.reductions
            } else {
                &[]
            },
            |options| {
                EngineAnalysis::analyze_screened(
                    &frozen,
                    &corners,
                    compiled_libs,
                    constraints,
                    &options,
                    Ctx::NONE,
                    propagation,
                    true,
                    screen,
                )
                .map_err(timing_diags)
            },
        )?;
        if let Some(error) = failure {
            return Err(error);
        }
        let Some((analysis, record)) = outcome else {
            if let Some(t) = trial {
                t.charge(first_work);
                t.stats.primary_rejected += 1;
            }
            return Ok(None);
        };
        let checks = Checks::new(&keys, &analysis.corners, self.slew_derate)?;
        if let Some(t) = trial.as_mut() {
            t.charge(work(&record));
            if !(t.accept)(&checks, None) {
                return Ok(None);
            }
        }
        let backward = if self.compute_backward {
            backward_states(&old, &analysis, &record, mapping.as_ref())
        } else {
            Vec::new()
        };
        let state = CandidateState {
            graph: analysis.graph,
            corners: analysis.corners,
            lowered: record.lowered,
            backward,
            keys,
            forward_nodes: record.evaluated.iter().sum(),
        };
        Ok(Some((state, checks)))
    }
}

mod transaction;
pub(crate) use transaction::SetupTrial;
use transaction::work;

pub(crate) struct Estimate<'a> {
    pub model: &'a Model<'a>,
    pub legal: &'a Legalizer,
    pub rates: &'a WireModel,
}

fn dirty_keys(
    nl: &GateNetlist,
    nets: &BTreeSet<NetId>,
    model: &Model<'_>,
) -> Result<FxHashSet<SessionNodeKey>> {
    let mut keys = FxHashSet::default();
    for &n in nets {
        keys.extend(nl.net(n)?.pins.iter().copied().map(SessionNodeKey::Pin));
        if let Some(ports) = model.ports.get(&n) {
            keys.extend(ports.iter().map(|p| SessionNodeKey::PortBit(p.bit)));
        }
    }
    Ok(keys)
}

fn timing_diags(diags: Vec<Diag>) -> Error {
    Error::Timing(ruststa::engine::incr::SessionError::Diag(diags))
}

fn with_rc<T>(
    table: &mut RcTable,
    mut options: AnalysisOptions,
    corners: &[String],
    reductions: &[Arc<ReductionCache>],
    run: impl FnOnce(AnalysisOptions) -> Result<T>,
) -> Result<T> {
    if table.source.nets.is_empty() {
        return run(options);
    }
    // Move the existing in-memory table into a shared input. RustSTA binds
    // it for each corner. No untouched RC record is cloned to form a candidate.
    let mut empty = spef::Spef {
        design: table.source.design.clone(),
        divider: '/',
        delimiter: ':',
        bus_delimiter: ('[', ']'),
        nets: Vec::new(),
        coupling_records: 0,
        metadata_records: 0,
        node_count: 0,
        element_count: 0,
    };
    std::mem::swap(&mut table.source, &mut empty);
    let data = Arc::new(empty);
    options.wire_model = WireModelOption::Auto;
    options.parasitics = corners
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut input = ParasiticInput::new(name, Arc::clone(&data));
            if let Some(cache) = reductions.get(index) {
                input = input.with_reduction_cache(Arc::clone(cache));
            }
            Arc::new(input)
        })
        .collect();
    let result = run(options);
    table.source = Arc::try_unwrap(data)
        .map_err(|_| Error::Invalid("RustSTA retained the candidate RC input".into()))?;
    result
}

fn backward_states(
    old: &TimingView<'_>,
    analysis: &EngineAnalysis<'_>,
    record: &PropagationRecord,
    mapping: Option<&NodeMapping>,
) -> Vec<CornerBackwardState> {
    analysis
        .corners
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if let Some(mapping) = mapping
                && let Some(changed) = &record.changed[i]
            {
                propagate_backward_cone(
                    Some(old.graph),
                    Some(&old.lowered[i]),
                    &old.corners[i].node_values,
                    &old.backward[i],
                    &analysis.graph,
                    &record.lowered[i],
                    &c.propagated,
                    &c.node_values,
                    changed,
                    &c.endpoints.records,
                    mapping,
                )
                .0
            } else {
                ruststa::engine::incr::propagate_backward_all(
                    &analysis.graph,
                    &record.lowered[i],
                    &c.propagated,
                    &c.node_values,
                    &c.endpoints.records,
                )
            }
        })
        .collect()
}

const DRV_KINDS: [LimitKind; 3] = [
    LimitKind::MaxTransition,
    LimitKind::MaxCapacitance,
    LimitKind::MaxFanout,
];

impl Checks {
    pub fn new(
        keys: &[SessionNodeKey],
        corners: &[CornerAnalysis],
        slew_derate: f64,
    ) -> Result<Self> {
        let mut out = Self::default();
        for (i, c) in corners.iter().enumerate() {
            let s = c.summary();
            let counts = DRV_KINDS.map(|k| c.limits.kind(k).violating);
            let mut retained = 0u64;
            for row in &c.limits.rows {
                if row.kind == LimitKind::MaxTransition && slew_derate < 1.0 && row.limit > 0.0 {
                    let slack = row.limit * slew_derate - row.value;
                    if slack < 0.0 {
                        out.slew_goals
                            .insert((i, keys[row.node.index()], row.kind), slack);
                    }
                }
                if row.kind.is_drv() && row.slack < 0.0 {
                    out.drvs
                        .insert((i, keys[row.node.index()], row.kind), row.slack);
                    retained += 1;
                }
            }
            if retained != counts.iter().sum::<u64>() {
                return Err(Error::Invalid(format!(
                    "DRV row budget truncated violations at corner {}",
                    c.corner_name
                )));
            }
            for endpoint in c.endpoints.endpoints.values() {
                // Async controls have distinct recovery/removal records.
                // Keep the tightest applicable check at each pin and corner.
                if let Some(rec) = endpoint
                    .hold
                    .iter()
                    .chain(&endpoint.removal)
                    .min_by(|a, b| a.slack.total_cmp(&b.slack))
                {
                    out.hold.insert((i, keys[endpoint.node.index()]), rec.slack);
                }
                if let Some(rec) = endpoint
                    .setup
                    .iter()
                    .chain(&endpoint.recovery)
                    .min_by(|a, b| a.slack.total_cmp(&b.slack))
                {
                    out.setup
                        .insert((i, keys[endpoint.node.index()]), rec.slack);
                }
            }
            out.corners.push(CornerMetrics {
                corner: c.corner_name.clone(),
                wns_ns: s.wns_setup_ns.map(|v| v.min(0.0)),
                tns_ns: s.tns_setup_ns,
                worst_setup_slack_ns: s.wns_setup_ns,
                worst_hold_slack_ns: s.wns_hold_ns,
                setup_violations: s.violating_setup,
                hold_violations: s.violating_hold,
                drvs: DrvCounts {
                    slew: counts[0],
                    cap: counts[1],
                    fanout: counts[2],
                },
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../tests/support/physical_bench.rs"]
mod tests;
