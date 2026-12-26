// SPDX-License-Identifier: Apache-2.0
//! Multi-corner timing transactions. Liberty/SDC are read once and the
//! previous lowered RustSTA state seeds each dirty cone.
//!
//! The physical repair interface consists of `Timing::view`, `try_batch`
//! (DRV, hold, area, clock edits), `try_setup` (data edits with transfers
//! and a primary-corner veto) and `after_detail`. Only a true result
//! publishes the trial. Legalization is owned by the caller. A batch that
//! changes clocks or requires unsupported timing semantics goes through
//! the general engine. Every eight accepted batches an independent full
//! solve compares live node values, required times, checks and endpoints.
//! The graph in a view is a clock/launch checkpoint. Use the live pin
//! map, node-ordered values, backward tables and driver_load for data.
use crate::legalize::{Legalizer, PlacementEdit};
use crate::model::{Model, cell_pins};
use crate::rc::{RcTable, WireModel};
use crate::{CornerMetrics, DrvCounts, Error, ResizerLimits, Result};
use rayon::prelude::*;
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
use ruststa::engine::incr::physical::{
    Decision, EcoView, Journal, NetPatch, PhysicalSession, Screening,
};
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
mod refresh;
mod sparse;

pub(crate) struct Timing {
    slew_derate: f64,
    corner_libs: Vec<(String, Vec<Library>)>,
    current: Candidate,
    committed: usize,
    pub profile: crate::SessionStats,
    sdc: Sdc,
    options: AnalysisOptions,
    compute_backward: bool,
    reductions: Vec<Arc<ReductionCache>>,
}

pub(crate) struct Candidate {
    pub netlist: GateNetlist,
    state: CandidateState,
    #[cfg(test)]
    pub checks: Checks,
}

struct CandidateState {
    graph: TimingGraph,
    corners: Vec<CornerAnalysis>,
    lowered: Vec<LoweredCorner<'static>>,
    backward: Vec<CornerBackwardState>,
    keys: Vec<SessionNodeKey>,
    ids: FxHashMap<SessionNodeKey, NodeId>,
    constraints: CompiledConstraints,
    live: Option<PhysicalSession>,
    edited: bool,
    clocks: BTreeSet<NetId>,
    pub forward_nodes: u64,
}

pub(crate) struct TimingView<'a> {
    pub nl: &'a GateNetlist,
    pub clocks: &'a BTreeSet<NetId>,
    live: Option<&'a PhysicalSession>,
    pub graph: &'a TimingGraph,
    pub corners: &'a [CornerAnalysis],
    lowered: &'a [LoweredCorner<'static>],
    pub backward: &'a [CornerBackwardState],
    pub keys: &'a [SessionNodeKey],
    pub ids: &'a FxHashMap<SessionNodeKey, NodeId>,
}

#[derive(Clone, Default)]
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
                .par_iter()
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
        #[cfg(test)]
        let checks = Checks::new(&keys, &analysis.corners, limits.slew_derate)?;
        let current = Candidate {
            state: CandidateState {
                clocks: clock_nets(&netlist, &keys, &analysis.corners),
                edited: false,
                graph: analysis.graph,
                corners: analysis.corners,
                lowered: record.lowered,
                backward,
                ids: index_keys(&keys),
                constraints: analysis.constraints,
                live: None,
                keys,
                forward_nodes: record.evaluated.iter().sum(),
            },
            netlist,
            #[cfg(test)]
            checks,
        };
        Ok(Self {
            committed: 0,
            profile: Default::default(),
            reductions,
            corner_libs: libs,
            slew_derate: limits.slew_derate,
            current,
            sdc,
            options,
            compute_backward,
        })
    }

    /// Re-import assigns new pin handles and detail placement can move
    /// every cell. Retime from the final coordinates, sharing only compiled
    /// libraries and exact RC reductions. Never reuse a recycled pin ID.
    pub fn after_detail(
        self,
        nl: GateNetlist,
        rc: &mut RcTable,
    ) -> Result<(Vec<CornerMetrics>, u64)> {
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
        let compiled = self
            .current
            .state
            .corners
            .iter()
            .map(|c| Arc::clone(&c.lib))
            .collect();
        let frozen = nl.freeze();
        let (_, analysis) = rayon::join(
            || self.current.state.release(),
            || -> Result<_> {
                let constraints = CompiledConstraints::compile(&self.sdc, &frozen, &corners)
                    .map_err(|e| timing_diags(e.diags))?;
                with_rc(rc, self.options, &names, &self.reductions, |options| {
                    EngineAnalysis::analyze_with_shared_libs(
                        &frozen,
                        &corners,
                        Some(compiled),
                        constraints,
                        &options,
                        Ctx::NONE,
                        Propagation::Full,
                        false,
                    )
                    .map_err(timing_diags)
                })
            },
        );
        let (analysis, record) = analysis?;
        let mut summaries = Vec::with_capacity(corners.len());
        for c in &analysis.corners {
            check_budget(c)?;
            summaries.push(sparse::metrics(c));
        }
        Ok((summaries, record.evaluated.iter().sum()))
    }

    /// Rebind live HPWL parasitics while retaining compiled Liberty and verified waveforms.
    pub(crate) fn update_wires(&mut self, rc: &mut RcTable) -> Result<()> {
        let (state, _) = self
            .analyze_state(&self.current.netlist, rc, None, None, true)?
            .ok_or_else(|| Error::Invalid("placement timing refresh failed".into()))?;
        self.current.state = state;
        Ok(())
    }

    pub fn view(&self) -> TimingView<'_> {
        let c = &self.current;
        TimingView {
            nl: &c.netlist,
            clocks: &c.state.clocks,
            live: c.state.live.as_ref(),
            graph: &c.state.graph,
            corners: &c.state.corners,
            lowered: &c.state.lowered,
            backward: &c.state.backward,
            keys: &c.state.keys,
            ids: &c.state.ids,
        }
    }

    pub fn forward_nodes(&self) -> u64 {
        self.current.state.forward_nodes
    }

    // TimingSession's public edit API cannot replace its RC input. Use the
    // same public RustSTA cone engine with newly bound physical parasitics.
    // `corner_libs` owns the parsed libraries, so no candidate clones or reloads them.
    fn analyze_state(
        &self,
        nl: &GateNetlist,
        rc: &mut RcTable,
        dirty: Option<FxHashSet<SessionNodeKey>>,
        mut trial: Option<(&Checks, &mut SetupTrial<'_>)>,
        reuse_waveforms: bool,
    ) -> Result<Option<(CandidateState, Checks)>> {
        let old = self.view();
        let keys = session_node_keys(nl);
        let mapping = dirty
            .as_ref()
            .filter(|_| !self.current.state.edited)
            .map(|dirty| NodeMapping::from_key_index(old.ids, old.keys.len(), &keys, dirty));
        let prior = old.prior();
        // The overlay never mutates the immutable lowering. Revalidate each
        // waveform against its actual freshly bound inputs at a checkpoint.
        // Every appended pin is absent from the last checkpoint graph.
        let refresh;
        let propagation = if let Some(mapping) = &mapping {
            Propagation::Cone {
                prior: &prior,
                mapping,
            }
        } else if reuse_waveforms {
            refresh =
                NodeMapping::from_key_index(old.ids, old.keys.len(), &keys, &FxHashSet::default());
            if dirty.is_some() {
                old.rebind(&prior, &refresh)
            } else {
                // Checkpoints never read the live physical row overlay.
                Propagation::Refresh {
                    prior: &prior,
                    mapping: &refresh,
                }
            }
        } else {
            Propagation::Full
        };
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
        // The Liberty model is immutable. A full reference analysis may
        // share these tables but never a graph, load, launch or reduction.
        let compiled_libs = Some(old.corners.iter().map(|c| Arc::clone(&c.lib)).collect());
        let frozen = nl.freeze();
        let constraints = CompiledConstraints::compile(&self.sdc, &frozen, &corners)
            .map_err(|e| timing_diags(e.diags))?;
        let primary = trial.as_ref().map(|(_, t)| t.primary);
        let mut failure = None;
        let mut first_work = (0, 0, 0);
        let mut accept = |corner: &CornerAnalysis, record: &PropagationRecord| {
            let (before, t) = trial.as_ref().expect("selected setup corner");
            first_work = work(record);
            match Checks::new(&keys, std::slice::from_ref(corner), self.slew_derate) {
                Ok(checks) => (t.accept)(before, TrialChecks::Full(&checks), Some(t.primary)),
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
            if dirty.is_some() {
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
            if let Some((_, t)) = trial {
                t.charge(first_work);
                t.stats.primary_rejected += 1;
            }
            return Ok(None);
        };
        let checks = Checks::new(&keys, &analysis.corners, self.slew_derate)?;
        if let Some((before, t)) = trial.as_mut() {
            t.charge(work(&record));
            if !(t.accept)(before, TrialChecks::Full(&checks), None) {
                return Ok(None);
            }
        }
        let backward = if self.compute_backward {
            backward_states(&old, &analysis, &record, mapping.as_ref())
        } else {
            Vec::new()
        };
        let state = CandidateState {
            clocks: clock_nets(nl, &keys, &analysis.corners),
            edited: false,
            graph: analysis.graph,
            corners: analysis.corners,
            lowered: record.lowered,
            backward,
            ids: index_keys(&keys),
            constraints: analysis.constraints,
            live: None,
            keys,
            forward_nodes: record.evaluated.iter().sum(),
        };
        Ok(Some((state, checks)))
    }
}

impl TimingView<'_> {
    fn rebind<'p>(
        &'p self,
        prior: &'p PriorAnalysis<'p>,
        mapping: &'p NodeMapping,
    ) -> Propagation<'p> {
        match self.live {
            Some(session) => Propagation::Rebind {
                prior,
                mapping,
                session,
                corners: self.corners,
            },
            None => Propagation::Refresh { prior, mapping },
        }
    }

    fn prior(&self) -> PriorAnalysis<'_> {
        PriorAnalysis {
            graph: self.graph,
            corners: self
                .corners
                .iter()
                .zip(self.lowered)
                .map(|(c, lowered)| PriorCorner {
                    lowered,
                    node_values: &c.node_values,
                })
                .collect(),
        }
    }

    /// Actual late pi load for the requested output. The immutable graph
    /// suffices only when no physical overlay is active.
    pub fn driver_load(
        &self,
        corner: usize,
        node: NodeId,
        tr: ruststa::engine::types::Tr,
    ) -> Option<ruststa::engine::delay::wire::DriverLoad> {
        let row = if let Some(live) = self.live {
            live.net_row(node)?
        } else {
            self.graph.outgoing(node).iter().find_map(|&i| {
                match self.graph.arcs()[i as usize].kind {
                    ruststa::engine::graph::ArcKind::Net { net } => Some(net),
                    _ => None,
                }
            })?
        };
        let loads = &self.corners[corner].net_loads;
        Some(loads.physical[row.index()].map_or_else(
            || loads.driver_loads[row.index()][tr.index()][1],
            |l| l[tr.index() * 2 + 1],
        ))
    }
}

fn clock_nets(
    nl: &GateNetlist,
    keys: &[SessionNodeKey],
    corners: &[CornerAnalysis],
) -> BTreeSet<NetId> {
    let ports: Vec<_> = nl
        .ports()
        .iter()
        .flat_map(|p| p.bits.iter().copied())
        .collect();
    keys.iter()
        .enumerate()
        .filter_map(|(i, k)| {
            let node = NodeId(i as u32);
            if !corners.iter().any(|c| {
                !c.clock_model.node_clocks(node).is_empty()
                    || !c.clock_model.logic_network_clocks(node).is_empty()
            }) {
                return None;
            }
            match *k {
                SessionNodeKey::Pin(pin) => match nl.pin(pin).ok()?.conn? {
                    Conn::Net(n) => Some(n),
                    Conn::Const(_) => None,
                },
                SessionNodeKey::PortBit(bit) => Some(ports[bit as usize]),
            }
        })
        .collect()
}

fn index_keys(keys: &[SessionNodeKey]) -> FxHashMap<SessionNodeKey, NodeId> {
    keys.iter()
        .enumerate()
        .map(|(v, &k)| (k, NodeId(v as u32)))
        .collect()
}
mod transaction;
pub(crate) use sparse::TrialChecks;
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
        .par_iter()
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

fn check_budget(c: &CornerAnalysis) -> Result<()> {
    for k in DRV_KINDS {
        let counts = c.limits.kind(k);
        // Rows are ordered worst-first for each kind.
        if counts.violating > counts.stored {
            return Err(Error::Invalid(format!(
                "DRV row budget truncated violations at corner {}",
                c.corner_name
            )));
        }
    }
    Ok(())
}

impl Checks {
    pub fn new(
        keys: &[SessionNodeKey],
        corners: &[CornerAnalysis],
        slew_derate: f64,
    ) -> Result<Self> {
        let parts: Vec<_> = corners
            .par_iter()
            .enumerate()
            .map(|(i, c)| {
                check_budget(c)?;
                let mut out = Self::default();
                for row in &c.limits.rows {
                    if row.kind == LimitKind::MaxTransition && slew_derate < 1.0 && row.limit > 0.0
                    {
                        let slack = row.limit * slew_derate - row.value;
                        if slack < 0.0 {
                            out.slew_goals
                                .insert((i, keys[row.node.index()], row.kind), slack);
                        }
                    }
                    if row.kind.is_drv() && row.slack < 0.0 {
                        out.drvs
                            .insert((i, keys[row.node.index()], row.kind), row.slack);
                    }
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
                out.corners.push(sparse::metrics(c));
                Ok(out)
            })
            .collect::<Result<_>>()?;
        let mut parts = parts.into_iter();
        let mut out = parts.next().unwrap_or_default();
        for other in parts {
            out.corners.extend(other.corners);
            out.slew_goals.extend(other.slew_goals);
            out.drvs.extend(other.drvs);
            out.setup.extend(other.setup);
            out.hold.extend(other.hold);
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../tests/support/physical_bench.rs"]
mod tests;
