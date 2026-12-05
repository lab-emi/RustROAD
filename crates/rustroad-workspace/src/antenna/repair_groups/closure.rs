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
use rustroad_core::routing::{RouteInput, Routes, validate_with_work_limit};
use rustroad_core::{Limits, Placed};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod diodes;
mod headroom;

const CHECK_GROUP: usize = 512;
const MAX_NETS: usize = 100_000;
const MAX_FINDINGS_BYTES: usize = 64 << 20;
const MAX_TOTAL_WORK: usize = 20_000_000_000;
const MAX_DIODE_TRIALS_PER_ROUND: usize = 8;
const MAX_DIODES_PER_ROUND: usize = 64;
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
            resources: ResourceLimits::default(),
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
}

fn budget(request: &CloseAntennaRequest) -> Result<AntennaRequest> {
    let r = &request.resources;
    let hard = ResourceLimits::default();
    if !(1..=16).contains(&request.max_rounds)
        || !(1..=hard.max_candidates).contains(&r.max_candidates)
        || !(1..=hard.max_anchors).contains(&r.max_anchors)
        || !(1..=hard.max_bin_entries).contains(&r.max_bin_entries)
        || !(1..=hard.max_work).contains(&r.max_work)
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
        max_work: defaults.max_work.min(r.max_work),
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
    let mut request = request.clone();
    let names: Vec<_> = findings.net_ids.keys().cloned().collect();
    let mut bytes = 0usize;
    for group in names.chunks(CHECK_GROUP) {
        request.selected_nets = Some(group.to_vec());
        let report = check_prepared(metadata, placed, prep, &request, Some(source), Some(index))?;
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

fn ranked_plan(
    session: &Session,
    prep: &Prepared,
    findings: &Findings,
    pdk: Option<AntennaPdk>,
    cut_area_model: PathBuf,
    output: PathBuf,
) -> Result<Option<GroupRepairPlan>> {
    let macro_nets = macro_touches(session)?;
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
    if scored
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
        // Retry individual receiver additions if a full diode batch has a conflict.
        for size in std::iter::once(MAX_DIODES_PER_ROUND)
            .chain(std::iter::repeat_n(1, MAX_DIODE_TRIALS_PER_ROUND - 1))
        {
            let denied_before = denied.len();
            let Some(trial) = diodes::try_insert(
                session,
                prep,
                &self.findings,
                diode,
                self.limits,
                &self.request.resources,
                size,
                &mut denied,
                &mut self.work,
            )?
            else {
                if size == 1 && denied.len() == denied_before {
                    break;
                }
                continue;
            };
            let trial_bundle = bundle(&trial.metadata)?;
            let state = route_state(&trial.metadata)?;
            let input = candidate_input(&trial.metadata, &trial.placed)?;
            let earlier_input = std::mem::replace(&mut prep.input, input);
            let admissible = self.headroom.accepts(
                prep,
                trial_bundle,
                &state.routes,
                &mut self.work,
                MAX_TOTAL_WORK,
            )?;
            if admissible {
                let index = NetIndex::new(prep, &state.routes)?;
                let after = inspect(
                    &trial.metadata,
                    &trial.placed,
                    prep,
                    &index,
                    &session.source,
                    &self.antenna,
                )?;
                account(&mut self.work, after.work)?;
                if after.improves(&self.findings) {
                    session.metadata = trial.metadata;
                    session.placed = trial.placed;
                    session.refresh(prep)?;
                    session.advance()?;
                    self.findings = after;
                    return Ok(trial.count);
                }
            }
            prep.input = earlier_input;
            if size == 1 {
                denied.extend(trial.nets);
            }
        }
        Ok(0)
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

    fn jumpers(&mut self, session: &mut Session, prep: &Prepared) -> Result<usize> {
        if prep.model_partial {
            return Ok(0);
        }
        let Some(plan) = ranked_plan(
            session,
            prep,
            &self.findings,
            self.pdk,
            self.model_path.clone(),
            session.path.clone(),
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
        let macro_nets = macro_touches(session)?;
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
            let names = eligible_ranked(&check, &macro_nets, prep);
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

    fn offsets(&mut self, session: &mut Session, prep: &Prepared) -> Result<usize> {
        if !self.request.enable_via_offsets || prep.cut_area.is_none() {
            return Ok(0);
        }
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

/// Close antenna violations with receiver diodes, ranked jumpers and local
/// via offsets. Publish a single legal revision after final native checking.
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
        let d = if let Some(diode) = &diode {
            closure.diodes(&mut session, &mut prep, diode)?
        } else {
            0
        };
        let j = closure.jumpers(&mut session, &prep)?;
        let v = closure.offsets(&mut session, &prep)?;
        diodes_inserted += d;
        metal_jumpers_applied += j;
        via_offsets_applied += v;
        if d + j + v == 0 {
            break;
        }
    }
    let final_check = scan(&session, &prep, &closure.antenna, &mut closure.work)?;
    let violations_after = final_check.count;
    let partial = final_check.partial_model_nets;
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
