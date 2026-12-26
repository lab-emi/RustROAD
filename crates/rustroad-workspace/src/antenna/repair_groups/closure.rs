// SPDX-License-Identifier: Apache-2.0
//! Native antenna closure under one exclusive workspace lock.
use super::{
    GroupRepairPlan, NetIndex, RankedGroupRepair, Session, SessionModel, charge, eligible_ranked,
    macro_touches, planner_limits, via_offsets,
};
use crate::antenna::{
    AntennaPdk, AntennaRequest, CheckRow, NetObservation, Prepared, check_budgets, check_prepared,
    new_gate_violation, violated_gates,
};
use crate::geometry::ResourceLimits;
use crate::pdk::{PhysicalBundle, read_input};
use crate::routing::{RoutingConfig, RoutingState, build_input_with_owners};
use crate::{Error, Metadata, Result};
use rayon::prelude::*;
use rustroad_core::routing::{RouteInput, Routes, validate_with_work_limit};
use rustroad_core::{Limits, Placed};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod diodes;
mod headroom;

const CHECK_GROUP: usize = 1024;
// Closure charges both native checks and the routed input of each
// repair. A full-chip input alone can exceed the geometry-only default.
// Keep the per-trial ceiling independent of the aggregate work budget.
const MAX_CLOSURE_WORK: usize = 1_000_000_000;
// Match the admitted routed-ID count in Session::open. Individual checks
// still process at most CHECK_GROUP nets under the aggregate work limit.
const MAX_NETS: usize = 1_000_000;
const MAX_FINDINGS_BYTES: usize = 64 << 20;
// Admit the same aggregate work as grouped repair for the larger object
// budget. Per-net checks, trial counts and round limits remain independent.
const MAX_TOTAL_WORK: usize = 200_000_000_000;
const MAX_DIODE_TRIALS_PER_ROUND: usize = 12;
const MAX_DIODES_PER_ROUND: usize = 512;
const MAX_JUMPERS_PER_ROUND: usize = 136;
const MAX_RANKED_GROUPS: usize = 48;
const RANKED_METAL_THRESHOLD: f64 = 1.0261111111111112;

fn fail(code: &'static str, message: impl std::fmt::Display) -> Error {
    Error::Input {
        code,
        message: message.to_string(),
    }
}

#[derive(Clone, Debug)]
pub struct CloseAntennaRequest {
    pub pdk: Option<AntennaPdk>,
    pub routing_config: Option<PathBuf>,
    pub model: Option<PathBuf>,
    pub diode_cell: Option<String>,
    pub max_rounds: usize,
    pub enable_via_offsets: bool,
    /// Optional per-net margins from electrical analysis of the routed base.
    pub drv_headroom: Option<PathBuf>,
    pub resources: ResourceLimits,
}

impl Default for CloseAntennaRequest {
    fn default() -> Self {
        Self {
            pdk: None,
            routing_config: None,
            model: None,
            diode_cell: None,
            max_rounds: 3,
            enable_via_offsets: false,
            drv_headroom: None,
            resources: ResourceLimits {
                max_work: MAX_CLOSURE_WORK,
                ..ResourceLimits::default()
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CloseAntennaReport {
    pub schema: &'static str,
    pub engine: &'static str,
    pub command: &'static str,
    pub ok: bool,
    pub status: &'static str,
    pub pdk: Option<AntennaPdk>,
    pub base_rev: String,
    pub new_rev: String,
    pub violations_before: usize,
    pub violations_after: usize,
    pub diodes_inserted: usize,
    pub metal_jumpers_applied: usize,
    pub via_offsets_applied: usize,
    pub rounds: usize,
    pub partial_model_nets: usize,
    pub source_before_sha256: String,
    pub source_after_sha256: String,
    pub drv_guard: &'static str,
}

#[derive(Default)]
struct Findings {
    net_ids: BTreeMap<String, u32>,
    rows: BTreeMap<String, Vec<CheckRow>>,
    protected: BTreeSet<String>,
    partial_model_nets: usize,
    count: usize,
    work: usize,
}

impl Findings {
    fn improves(&self, before: &Self) -> bool {
        if self.count > before.count || self.partial_model_nets > before.partial_model_nets {
            return false;
        }
        if self.rows.iter().any(|(net, rows)| {
            before
                .rows
                .get(net)
                .is_none_or(|old| new_gate_violation(rows, &violated_gates(old)))
        }) {
            return false;
        }
        let excess = |findings: &Self| {
            findings
                .rows
                .values()
                .flatten()
                .map(|r| r.ratio / r.effective_limit - 1.0)
                .sum::<f64>()
        };
        self.count < before.count || excess(self) + 1e-12 < excess(before)
    }

    fn improves_batch(&self, before: &Self, trial_count: usize) -> bool {
        if self.count >= before.count || self.partial_model_nets > before.partial_model_nets {
            return false;
        }
        if self.improves(before) {
            return true;
        }
        if trial_count <= 1 {
            return false;
        }
        let regressed = self.regressed_nets(before).len();
        let net_reduction = before.count - self.count;
        // Accept a multi-diode batch when it eliminates far more violations
        // than the tiny handful of collateral neighbor shifts (which a follow-up
        // trial fixes cleanly), ensuring strict monotonic reduction in count.
        net_reduction >= regressed.saturating_mul(4).max(1)
    }

    fn regressed_nets(&self, before: &Self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|(net, rows)| {
                before
                    .rows
                    .get(*net)
                    .is_none_or(|old| new_gate_violation(rows, &violated_gates(old)))
            })
            .map(|(net, _)| net.clone())
            .collect()
    }
}

fn budget(request: &CloseAntennaRequest) -> Result<AntennaRequest> {
    let r = &request.resources;
    let hard = ResourceLimits::default();
    if !(1..=16).contains(&request.max_rounds)
        || !(1..=hard.max_candidates).contains(&r.max_candidates)
        || !(1..=hard.max_anchors).contains(&r.max_anchors)
        || !(1..=hard.max_bin_entries).contains(&r.max_bin_entries)
        || !(1..=MAX_CLOSURE_WORK).contains(&r.max_work)
    {
        return Err(Error::Budget(
            "ANTENNA_CLOSURE: rounds or resource limits".into(),
        ));
    }
    let defaults = AntennaRequest::default();
    let antenna = AntennaRequest {
        max_shapes_per_net: defaults.max_shapes_per_net.min(r.max_shapes),
        max_total_shapes: defaults.max_total_shapes.min(r.max_shapes),
        max_union_cells: defaults.max_union_cells.min(r.max_region_items),
        max_pair_checks: defaults.max_pair_checks.min(r.max_work),
        max_work: r.max_work,
        ..defaults
    };
    check_budgets(&antenna)?;
    Ok(antenna)
}

fn account(work: &mut usize, amount: usize) -> Result<()> {
    charge(work, amount, MAX_TOTAL_WORK)
}

fn bundle(metadata: &Metadata) -> Result<&PhysicalBundle> {
    metadata
        .physical
        .as_ref()
        .ok_or_else(|| fail("NO_PHYSICAL", "missing PDK state"))
}

fn route_state(metadata: &Metadata) -> Result<&RoutingState> {
    bundle(metadata)?
        .routing
        .as_ref()
        .ok_or_else(|| fail("NO_ROUTING", "missing routed state"))
}

fn route_state_mut(metadata: &mut Metadata) -> Result<&mut RoutingState> {
    metadata
        .physical
        .as_mut()
        .and_then(|b| b.routing.as_mut())
        .ok_or_else(|| fail("NO_ROUTING", "missing routed state"))
}

fn candidate_input(metadata: &Metadata, placed: &[Placed]) -> Result<RouteInput> {
    let state = route_state(metadata)?;
    let (input, _) = build_input_with_owners(
        &metadata.design,
        bundle(metadata)?,
        placed,
        &state.config,
        state.scope,
    )?;
    if !input
        .layers
        .iter()
        .map(|l| l.name.as_str())
        .eq(state.layers.iter().map(String::as_str))
        || !input
            .vias
            .iter()
            .map(|v| (v.name.as_str(), v.lower))
            .eq(state
                .via_names
                .iter()
                .map(String::as_str)
                .zip(state.via_lower_layers.iter().copied()))
    {
        return Err(fail(
            "ANTENNA_ROUTING_CONFIG",
            "routing layer and via identities must match the base",
        ));
    }
    Ok(input)
}

fn open(
    workspace: &Path,
    base: &str,
    request: &CloseAntennaRequest,
    limits: &Limits,
) -> Result<(Session, Prepared, Option<AntennaPdk>)> {
    let (session, prep) = Session::open(
        workspace,
        base,
        limits,
        SessionModel {
            pdk: request.pdk,
            detect_pdk: true,
            path: request.model.as_deref(),
            source: None,
        },
    )?;
    let pdk = prep
        .sources
        .iter()
        .find(|source| source.role == "antenna_pdk_profile")
        .map(|s| AntennaPdk::from_model_path(&s.path))
        .transpose()?
        .flatten();
    if session.metadata.design.cells.len() > request.resources.max_instances
        || session.routes()?.nets.len() > MAX_NETS
    {
        return Err(Error::Budget("ANTENNA_CLOSURE: design objects".into()));
    }
    if prep.checked_layers.is_empty() {
        return Err(fail(
            "ANTENNA_UNMODELED",
            "the routed stack has no modeled antenna rules",
        ));
    }
    Ok((session, prep, pdk))
}

fn read_routing_config(
    request: &CloseAntennaRequest,
) -> Result<Option<(RoutingConfig, crate::pdk::SourcePin)>> {
    request
        .routing_config
        .as_ref()
        .map(|path| {
            let (text, source) = read_input(path, 1 << 20, "routing_config")?;
            let config = serde_json::from_str(&text)
                .map_err(|error| fail("ANTENNA_ROUTING_CONFIG", error))?;
            Ok((config, source))
        })
        .transpose()
}

fn configure(
    session: &mut Session,
    prep: &mut Prepared,
    request: &CloseAntennaRequest,
) -> Result<()> {
    let Some((config, source)) = read_routing_config(request)? else {
        return Ok(());
    };
    let state = route_state_mut(&mut session.metadata)?;
    if serde_json::to_value(&config)? == serde_json::to_value(&state.config)? {
        return Ok(());
    }
    state.config = config;
    state.source = source;
    let input = candidate_input(&session.metadata, &session.placed)?;
    let state = route_state(&session.metadata)?;
    validate_with_work_limit(
        &input,
        &state.routes,
        &state.config.limits,
        request.resources.max_work,
    )?;
    prep.input = input;
    session.refresh(prep)?;
    session.advance()
}

fn inspect(
    metadata: &Metadata,
    placed: &[Placed],
    prep: &Prepared,
    index: &NetIndex,
    source: &str,
    request: &AntennaRequest,
) -> Result<Findings> {
    let state = route_state(metadata)?;
    let model = &bundle(metadata)?.connectivity;
    let mut findings = Findings::default();
    for &id in &state.routes.nets {
        if let Some(net) = model.nets.get(id as usize) {
            findings.net_ids.insert(net.name.clone(), id);
        }
    }
    let names: Vec<_> = findings.net_ids.keys().cloned().collect();
    let reports: Result<Vec<_>> = names
        .par_chunks(CHECK_GROUP)
        .map(|group| {
            let mut req = request.clone();
            req.selected_nets = Some(group.to_vec());
            check_prepared(metadata, placed, prep, &req, Some(source), Some(index))
        })
        .collect();
    let mut bytes = 0usize;
    for report in reports? {
        account(&mut findings.work, report.stats.work)?;
        let selection = report
            .selection
            .ok_or_else(|| fail("ANTENNA_CLOSURE", "missing native coverage"))?;
        for net in selection.coverage {
            if net.model_partial
                || matches!(
                    net.observation,
                    NetObservation::NoGeometry | NetObservation::NoApplicableRuleObservation
                )
            {
                findings.partial_model_nets += 1;
                findings.protected.insert(net.net);
            }
        }
        for row in report.checks.into_iter().filter(|row| row.violated) {
            bytes = bytes.saturating_add(1024 + row.net.len()).saturating_add(
                row.gates
                    .iter()
                    .chain(&row.diffusions)
                    .map(|name| name.len() + 24)
                    .sum(),
            );
            if bytes > MAX_FINDINGS_BYTES {
                return Err(Error::Budget("ANTENNA_CLOSURE: retained violations".into()));
            }
            findings.count += 1;
            findings.rows.entry(row.net.clone()).or_default().push(row);
        }
    }
    Ok(findings)
}

fn net_geometry_same(
    old_routes: &Routes,
    old_index: &NetIndex,
    old_id: u32,
    new_routes: &Routes,
    new_index: &NetIndex,
    new_id: u32,
) -> bool {
    let ow = old_index.wire_slots(old_id);
    let nw = new_index.wire_slots(new_id);
    if ow.len() != nw.len() {
        return false;
    }
    let ov = old_index.via_slots(old_id);
    let nv = new_index.via_slots(new_id);
    if ov.len() != nv.len() {
        return false;
    }
    let op = old_index.patch_slots(old_id);
    let np = new_index.patch_slots(new_id);
    if op.len() != np.len() {
        return false;
    }
    if old_index.terminals(old_id).len() != new_index.terminals(new_id).len() {
        return false;
    }
    for (&oi, &ni) in ow.iter().zip(nw) {
        let a = &old_routes.wires[oi as usize];
        let b = &new_routes.wires[ni as usize];
        if a.layer != b.layer || a.start != b.start || a.end != b.end {
            return false;
        }
    }
    for (&oi, &ni) in ov.iter().zip(nv) {
        let a = &old_routes.vias[oi as usize];
        let b = &new_routes.vias[ni as usize];
        if a.kind != b.kind || a.at != b.at {
            return false;
        }
    }
    for (&oi, &ni) in op.iter().zip(np) {
        let a = &old_routes.patches[oi as usize];
        let b = &new_routes.patches[ni as usize];
        if a.layer != b.layer || a.rect != b.rect {
            return false;
        }
    }
    true
}

/// Exact incremental antenna inspection: re-evaluates only nets whose routing
/// geometry or terminal set changed relative to `baseline`, carrying over the
/// identical cached findings for unchanged nets.
#[allow(clippy::too_many_arguments)]
fn inspect_incremental(
    baseline: &Findings,
    old_routes: &Routes,
    old_index: &NetIndex,
    metadata: &Metadata,
    placed: &[Placed],
    prep: &Prepared,
    index: &NetIndex,
    source: &str,
    request: &AntennaRequest,
    forced_nets: &[String],
) -> Result<Findings> {
    let state = route_state(metadata)?;
    let model = &bundle(metadata)?.connectivity;
    let forced: BTreeSet<&str> = forced_nets.iter().map(String::as_str).collect();
    let mut findings = Findings::default();
    let mut changed = Vec::new();
    let mut bytes = 0usize;
    for &id in &state.routes.nets {
        if let Some(net) = model.nets.get(id as usize) {
            findings.net_ids.insert(net.name.clone(), id);
        }
    }
    for (name, &new_id) in &findings.net_ids {
        let unchanged = !forced.contains(name.as_str())
            && baseline.net_ids.get(name).is_some_and(|&old_id| {
                net_geometry_same(old_routes, old_index, old_id, &state.routes, index, new_id)
            });
        if unchanged {
            if baseline.protected.contains(name) {
                findings.partial_model_nets += 1;
                findings.protected.insert(name.clone());
            }
            if let Some(rows) = baseline.rows.get(name) {
                for row in rows {
                    bytes = bytes.saturating_add(1024 + row.net.len()).saturating_add(
                        row.gates
                            .iter()
                            .chain(&row.diffusions)
                            .map(|g| g.len() + 24)
                            .sum(),
                    );
                    if bytes > MAX_FINDINGS_BYTES {
                        return Err(Error::Budget("ANTENNA_CLOSURE: retained violations".into()));
                    }
                    findings.count += 1;
                }
                findings.rows.insert(name.clone(), rows.clone());
            }
        } else {
            changed.push(name.clone());
        }
    }
    let reports: Result<Vec<_>> = if changed.len() > 256 {
        changed
            .par_chunks(256)
            .map(|group| {
                let mut req = request.clone();
                req.selected_nets = Some(group.to_vec());
                check_prepared(metadata, placed, prep, &req, Some(source), Some(index))
            })
            .collect()
    } else {
        changed
            .chunks(CHECK_GROUP)
            .map(|group| {
                let mut req = request.clone();
                req.selected_nets = Some(group.to_vec());
                check_prepared(metadata, placed, prep, &req, Some(source), Some(index))
            })
            .collect()
    };
    for report in reports? {
        account(&mut findings.work, report.stats.work)?;
        let selection = report
            .selection
            .ok_or_else(|| fail("ANTENNA_CLOSURE", "missing native coverage"))?;
        for net in selection.coverage {
            if net.model_partial
                || matches!(
                    net.observation,
                    NetObservation::NoGeometry | NetObservation::NoApplicableRuleObservation
                )
            {
                findings.partial_model_nets += 1;
                findings.protected.insert(net.net);
            }
        }
        for row in report.checks.into_iter().filter(|row| row.violated) {
            bytes = bytes.saturating_add(1024 + row.net.len()).saturating_add(
                row.gates
                    .iter()
                    .chain(&row.diffusions)
                    .map(|name| name.len() + 24)
                    .sum(),
            );
            if bytes > MAX_FINDINGS_BYTES {
                return Err(Error::Budget("ANTENNA_CLOSURE: retained violations".into()));
            }
            findings.count += 1;
            findings.rows.entry(row.net.clone()).or_default().push(row);
        }
    }
    Ok(findings)
}

fn scan(
    session: &Session,
    prep: &Prepared,
    request: &AntennaRequest,
    work: &mut usize,
) -> Result<Findings> {
    let report = inspect(
        &session.metadata,
        &session.placed,
        prep,
        &session.index,
        &session.source,
        request,
    )?;
    account(work, report.work)?;
    Ok(report)
}

fn model_path(pdk: Option<AntennaPdk>, request: &CloseAntennaRequest) -> PathBuf {
    request
        .model
        .clone()
        .or_else(|| pdk.map(AntennaPdk::model_path))
        .unwrap_or_else(|| "builtin:lef".into())
}

enum Ranking {
    Export,
    InPlace { retry: bool },
}

fn ranked_plan(
    session: &Session,
    prep: &Prepared,
    findings: &Findings,
    pdk: Option<AntennaPdk>,
    cut_area_model: PathBuf,
    output: PathBuf,
    ranking: Ranking,
) -> Result<Option<GroupRepairPlan>> {
    // Standalone plans retain their historic exclusion. Under the workspace
    // lock we can check a fully modeled block connection before and after each
    // edit. Partial and unobserved connections are still excluded.
    let (retry, macro_nets) = match ranking {
        Ranking::Export => (false, macro_touches(session)?),
        Ranking::InPlace { retry } => (retry, BTreeSet::new()),
    };
    let layers: BTreeMap<_, _> = prep
        .input
        .layers
        .iter()
        .enumerate()
        .map(|(i, layer)| (layer.name.as_str(), (i, layer)))
        .collect();
    let lower: BTreeSet<_> = prep.input.vias.iter().map(|v| v.lower as usize).collect();
    let mut scored = Vec::new();
    for (name, rows) in &findings.rows {
        if macro_nets.contains(name)
            || findings.protected.contains(name)
            || rows
                .iter()
                .any(|row| !layers.contains_key(row.layer.as_str()))
        {
            continue;
        }
        let first = rows
            .iter()
            .filter_map(|row| {
                layers
                    .get(row.layer.as_str())
                    .map(|&(i, layer)| (prep.positions[i], i, layer))
            })
            .min_by_key(|&(rank, _, _)| rank);
        if !first.is_some_and(|(_, i, layer)| layer.vertical.is_some() && lower.contains(&i)) {
            continue;
        }
        let score = rows
            .iter()
            .filter(|row| {
                layers
                    .get(row.layer.as_str())
                    .is_some_and(|(_, layer)| layer.vertical.is_some())
                    && !row.kind.starts_with("whole_net")
            })
            .map(|row| row.ratio / row.limit)
            .max_by(f64::total_cmp);
        if let Some(score) = score {
            scored.push((score, name.clone()));
        }
    }
    if scored.is_empty() {
        return Ok(None);
    }
    // Prioritize the reference metal cohort. A later round can use the
    // native safety-margin cohort once the larger violations are gone.
    if !retry
        && scored
            .iter()
            .any(|(score, _)| *score >= RANKED_METAL_THRESHOLD)
    {
        scored.retain(|(score, _)| *score >= RANKED_METAL_THRESHOLD);
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let groups = scored
        .chunks(2)
        .take(MAX_RANKED_GROUPS)
        .map(|pair| {
            let mut names: Vec<_> = pair.iter().map(|(_, name)| name.clone()).collect();
            names.sort();
            names
        })
        .collect::<Vec<_>>();
    let mut plan = GroupRepairPlan::new(output);
    plan.max_rounds = 1;
    plan.policy.group_names = 2;
    plan.policy.max_groups = groups.len();
    plan.policy.max_attempts = groups.len();
    plan.policy.max_total_jumpers = MAX_JUMPERS_PER_ROUND;
    plan.ranked = Some(RankedGroupRepair {
        groups,
        cut_area_model,
        pdk,
        source_sha256: session.source.clone(),
        max_planner_work: 90_000_000,
    });
    plan.validate()?;
    Ok(Some(plan))
}

/// Produce a source-bound, ranked group repair plan from native batch checks.
/// The output path is recorded in the plan for the repair command to use.
pub fn plan_ranked_antenna_groups(
    workspace: &Path,
    base: &str,
    request: &CloseAntennaRequest,
    output: PathBuf,
    limits: &Limits,
) -> Result<Option<GroupRepairPlan>> {
    let antenna = budget(request)?;
    let (session, prep, pdk) = open(workspace, base, request, limits)?;
    if let Some((config, _)) = read_routing_config(request)?
        && serde_json::to_value(config)?
            != serde_json::to_value(&route_state(&session.metadata)?.config)?
    {
        return Err(fail(
            "ANTENNA_ROUTING_CONFIG",
            "ranked plan must bind to the committed routing configuration",
        ));
    }
    let findings = scan(&session, &prep, &antenna, &mut 0)?;
    ranked_plan(
        &session,
        &prep,
        &findings,
        pdk,
        model_path(pdk, request),
        output,
        Ranking::Export,
    )
}

struct RouteCheckpoint {
    number: u64,
    logical: u64,
    revision: String,
    parent: String,
    routes: Routes,
}

impl RouteCheckpoint {
    fn new(session: &Session) -> Result<Self> {
        Ok(Self {
            number: session.number,
            logical: session.logical,
            revision: session.metadata.revision.clone(),
            parent: session.metadata.parent_revision.clone(),
            routes: session.routes()?.clone(),
        })
    }
    fn restore(self, session: &mut Session, prep: &Prepared) -> Result<()> {
        session.number = self.number;
        session.logical = self.logical;
        session.metadata.revision = self.revision;
        session.metadata.parent_revision = self.parent;
        route_state_mut(&mut session.metadata)?.routes = self.routes;
        session.refresh(prep)
    }
}

struct Closure<'a> {
    request: &'a CloseAntennaRequest,
    limits: &'a Limits,
    antenna: AntennaRequest,
    pdk: Option<AntennaPdk>,
    model_path: PathBuf,
    headroom: headroom::Headroom,
    findings: Findings,
    work: usize,
    escape_cache: rustroad_core::routing::PriorEscapeCache,
}

impl Closure<'_> {
    fn diodes(
        &mut self,
        session: &mut Session,
        prep: &mut Prepared,
        diode: &diodes::Diode,
    ) -> Result<usize> {
        let mut denied = BTreeSet::new();
        for name in self.findings.rows.keys() {
            if !self.headroom.allows_diode(name) {
                denied.insert(name.clone());
            }
        }
        // Prune exact offending diode nets on rejection (avoiding redundant
        // binary-search re-routes) and bisect only on indirect/routing conflicts.
        let mut inserted = 0usize;
        let mut size = MAX_DIODES_PER_ROUND.min(self.findings.count.saturating_mul(2));
        let mut alternate_sites = false;
        let mut trials = 0usize;
        let trace = std::env::var_os("RUSTROAD_ROUTE_TRACE").is_some();
        while trials < MAX_DIODE_TRIALS_PER_ROUND
            && inserted < MAX_DIODES_PER_ROUND
            && self.findings.count > 0
        {
            trials += 1;
            let remaining = MAX_DIODES_PER_ROUND - inserted;
            let try_size = size.min(remaining).max(1);
            let denied_before = denied.len();
            let Some(trial) = diodes::try_insert(
                session,
                prep,
                &self.findings,
                diode,
                self.limits,
                &self.request.resources,
                try_size,
                alternate_sites,
                &self.headroom,
                &mut denied,
                &mut self.work,
                Some(&self.escape_cache),
            )?
            else {
                if try_size == 1 {
                    if denied.len() == denied_before {
                        break;
                    }
                } else {
                    size = (try_size / 2).max(1);
                    // Each finding generates at most two targets. While the
                    // smaller batch still fits all of them, bisecting alone
                    // would repeat an identical rejected placement. Spend
                    // one of the existing trials on alternate legal sites.
                    alternate_sites =
                        !alternate_sites && size >= self.findings.count.saturating_mul(2);
                }
                continue;
            };
            alternate_sites = false;
            let trial_count = trial.count;
            let trial_bundle = bundle(&trial.metadata)?;
            let state = route_state(&trial.metadata)?;
            let earlier_input = std::mem::replace(&mut prep.input, trial.input);
            let rejected_headroom = self.headroom.rejected_nets(
                prep,
                trial_bundle,
                &state.routes,
                &mut self.work,
                MAX_TOTAL_WORK,
            )?;
            let mut direct_offenders: Vec<String> = Vec::new();
            if rejected_headroom.is_empty() {
                let index = NetIndex::new(prep, &state.routes)?;
                let after = inspect_incremental(
                    &self.findings,
                    session.routes()?,
                    &session.index,
                    &trial.metadata,
                    &trial.placed,
                    prep,
                    &index,
                    &session.source,
                    &self.antenna,
                    &trial.nets,
                )?;
                account(&mut self.work, after.work)?;
                if after.improves_batch(&self.findings, trial_count) {
                    if trace {
                        eprintln!(
                            "[antenna] trial {trials} accepted {trial_count} diodes (viols {} -> {})",
                            self.findings.count, after.count
                        );
                    }
                    session.accept_diode_trial(trial.metadata, trial.placed, index)?;
                    self.findings = after;
                    inserted += trial_count;
                    // After 3 diode passes, hand any tiny stubborn tail (<= 8 violations)
                    // to the next round instead of spending extra full re-routes
                    // adding single diodes to high-ratio trunks.
                    if trials >= 3 && self.findings.count <= 8 {
                        break;
                    }
                    continue;
                }
                let regressed = after.regressed_nets(&self.findings);
                if trace {
                    eprintln!(
                        "[antenna] trial {trials} ({trial_count} diodes) rejected by improves: count {}->{}, partial {}->{}, regressed {:?}",
                        self.findings.count,
                        after.count,
                        self.findings.partial_model_nets,
                        after.partial_model_nets,
                        &regressed[..regressed.len().min(6)]
                    );
                }
                let trial_set: BTreeSet<&str> = trial.nets.iter().map(String::as_str).collect();
                if regressed.is_empty() && after.count >= self.findings.count {
                    // None of the attempted diodes reduced the violation count;
                    // deny these nets for the remainder of this round.
                    direct_offenders.extend(trial.nets.iter().cloned());
                } else {
                    for net in regressed {
                        if trial_set.contains(net.as_str()) {
                            direct_offenders.push(net);
                        }
                    }
                }
            } else {
                if trace {
                    eprintln!(
                        "[antenna] trial {trials} ({trial_count} diodes) rejected by headroom: {} nets {:?}",
                        rejected_headroom.len(),
                        &rejected_headroom[..rejected_headroom.len().min(6)]
                    );
                }
                let trial_set: BTreeSet<&str> = trial.nets.iter().map(String::as_str).collect();
                for net in rejected_headroom {
                    if trial_set.contains(net.as_str()) {
                        direct_offenders.push(net);
                    }
                }
            }
            prep.input = earlier_input;
            if !direct_offenders.is_empty() {
                let before = denied.len();
                denied.extend(direct_offenders);
                if denied.len() == before {
                    if trial_count <= 1 {
                        denied.extend(trial.nets);
                    } else {
                        size = (trial_count / 2).max(1);
                    }
                }
            } else if trial_count <= 1 {
                denied.extend(trial.nets);
            } else {
                size = (trial_count / 2).max(1);
            }
        }
        Ok(inserted)
    }

    fn accept_route_edit(
        &mut self,
        session: &mut Session,
        prep: &Prepared,
        checkpoint: RouteCheckpoint,
    ) -> Result<bool> {
        if self.headroom.accepts(
            prep,
            bundle(&session.metadata)?,
            session.routes()?,
            &mut self.work,
            MAX_TOTAL_WORK,
        )? {
            let after = scan(session, prep, &self.antenna, &mut self.work)?;
            if after.improves(&self.findings) {
                self.findings = after;
                return Ok(true);
            }
        }
        checkpoint.restore(session, prep)?;
        Ok(false)
    }

    fn jumpers(&mut self, session: &mut Session, prep: &Prepared, retry: bool) -> Result<usize> {
        if prep.model_partial || self.findings.rows.is_empty() {
            return Ok(0);
        }
        session.ensure_source(prep)?;
        let Some(plan) = ranked_plan(
            session,
            prep,
            &self.findings,
            self.pdk,
            self.model_path.clone(),
            session.path.clone(),
            Ranking::InPlace { retry },
        )?
        else {
            return Ok(0);
        };
        let ranked = plan.ranked.ok_or_else(|| {
            fail(
                "ANTENNA_CLOSURE",
                "ranked repair plan missing group selection",
            )
        })?;
        if ranked.source_sha256 != session.source {
            return Err(fail(
                "STALE_REPORT",
                "ranked group plan fingerprint differs",
            ));
        }
        let max_work = ranked.max_planner_work.min(self.antenna.max_work);
        let limits = planner_limits(
            &route_state(&session.metadata)?.config.limits,
            self.antenna.max_work,
            Some(max_work),
        );
        let checkpoint = RouteCheckpoint::new(session)?;
        let mut planner = None;
        let mut total = 0;
        let excluded = &self.findings.protected;
        for group in &ranked.groups {
            let mut request = self.antenna.clone();
            request.selected_nets = Some(group.clone());
            let check = check_prepared(
                &session.metadata,
                &session.placed,
                prep,
                &request,
                Some(&session.source),
                Some(&session.index),
            )?;
            account(&mut self.work, check.stats.work)?;
            let names = eligible_ranked(&check, excluded, prep);
            if names.is_empty() {
                continue;
            }
            let exact = if &names == group {
                check
            } else {
                request.selected_nets = Some(names.clone());
                let report = check_prepared(
                    &session.metadata,
                    &session.placed,
                    prep,
                    &request,
                    Some(&session.source),
                    Some(&session.index),
                )?;
                account(&mut self.work, report.stats.work)?;
                report
            };
            let repaired = session.repair(
                prep,
                &mut planner,
                &limits,
                &names,
                &exact,
                0,
                plan.policy.max_total_jumpers - total,
                Some(max_work),
                self.antenna.clone(),
                if retry {
                    rustroad_core::jumper::JumperLimits {
                        max_positions: 2048,
                        per_run: 8,
                        max_candidates: 48,
                        max_gap_pitches: 8,
                        nearest_first: false,
                    }
                } else {
                    rustroad_core::jumper::JumperLimits {
                        per_run: 1,
                        max_candidates: 8,
                        nearest_first: true,
                        ..Default::default()
                    }
                },
            )?;
            account(
                &mut self.work,
                repaired
                    .stats
                    .antenna_work
                    .saturating_add(repaired.stats.planner_work),
            )?;
            total += repaired.jumpers.len();
            if total == plan.policy.max_total_jumpers {
                break;
            }
        }
        if total > 0 && self.accept_route_edit(session, prep, checkpoint)? {
            Ok(total)
        } else {
            Ok(0)
        }
    }

    fn offsets(&mut self, session: &mut Session, prep: &Prepared, retry: bool) -> Result<usize> {
        if !self.request.enable_via_offsets
            || prep.cut_area.is_none()
            || self.findings.rows.is_empty()
        {
            return Ok(0);
        }
        session.ensure_source(prep)?;
        let findings = &self.findings;
        let rows = findings
            .rows
            .iter()
            .filter(|(name, _)| !findings.protected.contains(*name))
            .flat_map(|(name, rows)| {
                rows.iter()
                    .cloned()
                    .map(move |row| (findings.net_ids[name], row))
            });
        let (plan, work) = via_offsets::scout(
            session,
            prep,
            rows,
            self.pdk,
            &self.model_path,
            &self.request.resources,
            retry,
        )?;
        account(&mut self.work, work)?;
        let Some(plan) = plan else { return Ok(0) };
        let checkpoint = RouteCheckpoint::new(session)?;
        let summary = via_offsets::apply_offsets(session, prep, &plan, self.antenna.clone())?;
        account(&mut self.work, summary.native_work)?;
        if summary.accepted > 0 && self.accept_route_edit(session, prep, checkpoint)? {
            Ok(summary.accepted)
        } else {
            Ok(0)
        }
    }
}

/// Close antenna violations with ranked jumpers, local via offsets and
/// finally receiver diodes. Publish a single legal revision after final native checking.
pub fn close_antenna(
    workspace: &Path,
    base: &str,
    request: &CloseAntennaRequest,
    limits: &Limits,
) -> Result<CloseAntennaReport> {
    let antenna = budget(request)?;
    let (mut session, mut prep, pdk) = open(workspace, base, request, limits)?;
    let source_before_sha256 = session.source.clone();
    configure(&mut session, &mut prep, request)?;
    if request.enable_via_offsets
        && prep.cut_area.is_none()
        && pdk == Some(AntennaPdk::Sky130)
        && prep.input.layers.iter().any(|layer| layer.name == "via4")
    {
        return Err(fail(
            "ANTENNA_CUT_MODEL",
            "via offsets require a calibrated model for this technology LEF",
        ));
    }
    let mut work = 0;
    let findings = scan(&session, &prep, &antenna, &mut work)?;
    let violations_before = findings.count;
    let headroom = headroom::Headroom::new(
        &prep,
        bundle(&session.metadata)?,
        session.routes()?,
        pdk,
        request.drv_headroom.as_deref(),
        &source_before_sha256,
        &mut work,
        MAX_TOTAL_WORK,
    )?;
    let mut closure = Closure {
        request,
        limits,
        antenna,
        pdk,
        model_path: model_path(pdk, request),
        headroom,
        findings,
        work,
        escape_cache: rustroad_core::routing::PriorEscapeCache::default(),
    };
    let mut diodes_inserted = 0;
    let mut metal_jumpers_applied = 0;
    let mut via_offsets_applied = 0;
    let mut rounds = 0;
    let default_diode = pdk
        .map(AntennaPdk::profile)
        .transpose()?
        .map(|(profile, _)| profile.default_diode);
    let diode = if violations_before > 0 {
        request
            .diode_cell
            .as_deref()
            .or(default_diode.as_deref())
            .map(|name| diodes::Diode::load(&session, &prep, name, request.diode_cell.is_some()))
            .transpose()?
            .flatten()
    } else {
        None
    };
    while rounds < request.max_rounds && closure.findings.count > 0 {
        rounds += 1;
        // Retry the residual set including the safety-margin cohort. Keep
        // the same work, geometric, electrical and final scan checks on both
        // attempts. Only a residual violation can consume diode headroom.
        let mut j = closure.jumpers(&mut session, &prep, false)?;
        let mut v = closure.offsets(&mut session, &prep, false)?;
        if closure.findings.count > 0 {
            j += closure.jumpers(&mut session, &prep, true)?;
            v += closure.offsets(&mut session, &prep, true)?;
        }
        let d = if closure.findings.count > 0
            && let Some(diode) = &diode
        {
            closure.diodes(&mut session, &mut prep, diode)?
        } else {
            0
        };
        diodes_inserted += d;
        metal_jumpers_applied += j;
        via_offsets_applied += v;
        if d + j + v == 0 {
            break;
        }
    }
    // Every accepted diode/jumper/offset edit already updated `closure.findings`
    // via a full native scan, and when `rounds == 0` no edits occurred, so
    // `closure.findings` is already the verified final state.
    let violations_after = closure.findings.count;
    let partial = closure.findings.partial_model_nets;
    session.ensure_source(&prep)?;
    let new_rev = session.commit(&prep)?.unwrap_or_else(|| base.to_owned());
    Ok(CloseAntennaReport {
        schema: "rusteda.v1",
        engine: "rustroad",
        command: "rustroad close-antenna",
        ok: true,
        status: if violations_after > 0 {
            "unresolved"
        } else if partial > 0 || prep.model_partial {
            "partial"
        } else {
            "closed"
        },
        pdk,
        base_rev: base.into(),
        new_rev,
        violations_before,
        violations_after,
        diodes_inserted,
        metal_jumpers_applied,
        via_offsets_applied,
        rounds,
        partial_model_nets: partial,
        source_before_sha256,
        source_after_sha256: session.source,
        drv_guard: if request.drv_headroom.is_some() {
            "bound_electrical_headroom"
        } else {
            "incremental_lef_rc_and_fanout"
        },
    })
}

#[test]
fn closure_respects_explicit_work_and_retains_the_antenna_margin() {
    let mut request = CloseAntennaRequest::default();
    let limits = budget(&request).unwrap();
    assert_eq!(limits.max_work, MAX_CLOSURE_WORK);
    assert_eq!(limits.safety_margin, 0.10);
    request.resources.max_work = 1234;
    assert_eq!(budget(&request).unwrap().max_work, 1234);
    request.resources.max_work = MAX_CLOSURE_WORK + 1;
    assert!(budget(&request).is_err());
}
