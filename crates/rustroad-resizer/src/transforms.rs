// SPDX-License-Identifier: Apache-2.0
//! Deterministic candidate construction and multi-corner acceptance.
use crate::family::{CellKind, Families, Variant};
use crate::legalize::Legalizer;
use crate::model::{Model, pin_info};
use crate::rc::{RcTable, WireModel, distance};
use crate::session::{Checks, Estimate, Timing, TimingView};
use crate::{
    CornerMetrics, Error, LegalizationStats, Operations, ResizerLimits, Result, TransformCounts,
};
use rustc_hash::FxHashMap;
use rusteda_compute::timing::pred_source;
use rusteda_core::liberty::Library;
use rusteda_core::names;
use rusteda_core::netlist::{Conn, GateNetlist, NetId, PinDir, PinId, PortDir};
use rusteda_formats::sdc::Sdc;
use rusteda_workspace::edits::{Edit, Sink};
use rustroad_workspace::resize::Changes;
use ruststa::engine::incr::SessionNodeKey;
use ruststa::engine::limits::LimitKind;
use ruststa::engine::prop::SlackRecord;
use ruststa::engine::types::{An, NodeId};
use std::collections::{BTreeMap, BTreeSet};

const EPSILON: f64 = 1e-9;

pub(crate) struct Problem<'a> {
    pub model: Model<'a>,
    pub netlist: GateNetlist,
    pub legal: Legalizer,
    pub rc: RcTable,
    pub rates: WireModel,
    pub families: Families,
    pub libs: Vec<(String, Vec<Library>)>,
    pub sdc: Sdc,
    pub limits: &'a ResizerLimits,
    pub operations: Operations,
    pub long_wire_dbu: u64,
    pub device: rusteda_compute::device::DeviceChoice,
}

pub(crate) struct Outcome {
    pub before: Vec<CornerMetrics>,
    pub after: Vec<CornerMetrics>,
    pub changes: Option<Changes>,
    pub transforms: TransformCounts,
    pub legalization: LegalizationStats,
    pub iterations: usize,
    pub forward_nodes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Drv,
    Setup,
    Hold,
    Skew,
    Area,
}

#[derive(Clone, Copy)]
enum Kind {
    Up,
    Down,
    Buffer,
    Clone,
    Swap,
    Skew,
    Hold,
}

struct PlaceAt {
    instance: String,
    master: String,
    anchor: [i64; 2],
}

struct Proposal {
    edit: Edit,
    place: Option<PlaceAt>,
    kind: Kind,
    target: Target,
}

#[derive(Clone, Copy)]
enum Target {
    Setup,
    Drv((usize, SessionNodeKey, LimitKind)),
    Hold(SessionNodeKey),
    Skew(SessionNodeKey),
    Area,
}

pub(crate) fn optimize(problem: Problem<'_>) -> Result<Outcome> {
    let Problem {
        model,
        netlist,
        mut legal,
        mut rc,
        rates,
        families,
        libs,
        sdc,
        limits,
        operations,
        long_wire_dbu,
        device,
    } = problem;
    let mut timing = Timing::new_with_device(netlist, libs, sdc, &mut rc, limits, device)?;
    let mut checks = {
        let v = timing.view();
        Checks::new(v.keys, v.corners)?
    };
    let before = checks.corners.clone();
    let mut transforms = TransformCounts::default();
    let mut legalization = LegalizationStats::default();
    let mut changed = false;
    let mut iterations = 0;
    let mut sequence = 0;
    let mut leaf_masters = BTreeMap::new();
    let mut forward_nodes = timing.forward_nodes();
    let passes = [
        (Pass::Drv, operations.repair_drv),
        (Pass::Setup, operations.repair_setup),
        (Pass::Hold, operations.repair_hold),
        (Pass::Skew, operations.useful_skew),
        (Pass::Area, operations.recover_area),
    ];
    for _ in 0..limits.max_iterations {
        iterations += 1;
        let mut accepted = false;
        for (pass, enabled) in passes {
            if !enabled || !has_work(pass, &checks) {
                continue;
            }
            let view = timing.view();
            let generated = model.names(view.nl, &mut sequence);
            let budget = transforms.buffers_inserted + transforms.cloned < limits.max_new_cells;
            let plan = Planner::new(
                view,
                &checks,
                &model,
                &legal,
                &families,
                limits,
                long_wire_dbu,
                generated,
                budget,
            );
            for proposal in plan
                .proposals(pass)
                .into_iter()
                .take(limits.max_candidates_per_pass)
            {
                let allowed = proposal.place.as_ref().and_then(|p| {
                    legal
                        .plan(&p.instance, &model.masters[&p.master], p.anchor)
                        .map(|pos| (p.instance.as_str(), pos))
                });
                if proposal.place.is_some() && allowed.is_none() {
                    legalization.rejected += 1;
                    transforms.rollbacks += 1;
                    continue;
                }
                let estimate = Estimate {
                    model: &model,
                    legal: &legal,
                    rates: &rates,
                };
                let (mut candidate, undo) =
                    match timing.try_edit(&estimate, &mut rc, &proposal.edit, allowed) {
                        Ok(result) => result,
                        Err(Error::Edit(_)) => {
                            transforms.rollbacks += 1;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                forward_nodes = forward_nodes.saturating_add(candidate.forward_nodes());
                if !accept(&checks, &candidate.checks, proposal.target, limits) {
                    transforms.rollbacks += 1;
                    rc.rollback(undo);
                    continue;
                }
                if let Some((name, placement)) = allowed {
                    legalization.placements += 1;
                    legalization.moved_existing +=
                        usize::from(legal.position(name).is_some_and(|(p, _)| {
                            [p.x, p.y] != [placement.placed.x, placement.placed.y]
                        }));
                    legalization.total_displacement_dbu = legalization
                        .total_displacement_dbu
                        .saturating_add(placement.displacement);
                    legalization.max_displacement_dbu = legalization
                        .max_displacement_dbu
                        .max(placement.displacement);
                    legal.apply(name, placement);
                }
                match proposal.kind {
                    Kind::Up => transforms.upsized += 1,
                    Kind::Down => transforms.downsized += 1,
                    Kind::Clone => transforms.cloned += 1,
                    Kind::Buffer => transforms.buffers_inserted += 1,
                    Kind::Swap => transforms.pins_swapped += 1,
                    Kind::Skew => {
                        transforms.skew_adjusted += 1;
                        let p = proposal.place.unwrap();
                        if model.clock_leaves.contains(&p.instance) {
                            leaf_masters.insert(names::unescape(&p.instance), p.master);
                        }
                    }
                    Kind::Hold => {
                        transforms.hold_buffers += 1;
                        transforms.buffers_inserted += 1;
                    }
                }
                checks = std::mem::take(&mut candidate.checks);
                timing.accept(candidate);
                accepted = true;
                changed = true;
                break;
            }
        }
        if !accepted {
            break;
        }
    }
    if legalization.placements != 0 {
        legalization.mean_displacement_dbu =
            legalization.total_displacement_dbu as f64 / legalization.placements as f64;
    }
    let changes = changed
        .then(|| model.finish(timing.view().nl, &legal, leaf_masters))
        .transpose()?;
    Ok(Outcome {
        before,
        after: checks.corners,
        changes,
        transforms,
        legalization,
        iterations,
        forward_nodes,
    })
}

fn has_work(pass: Pass, checks: &Checks) -> bool {
    match pass {
        Pass::Drv => !checks.drvs.is_empty(),
        Pass::Setup | Pass::Skew => checks.corners.iter().any(|c| c.setup_violations > 0),
        Pass::Hold => checks.corners.iter().any(|c| c.hold_violations > 0),
        Pass::Area => {
            checks.drvs.is_empty() && checks.corners.iter().all(|c| c.hold_violations == 0)
        }
    }
}

fn accept(before: &Checks, after: &Checks, target: Target, limits: &ResizerLimits) -> bool {
    // All candidates may remove rules/violations through a legitimate rewrite,
    // but no new pin/corner/rule violation may replace an existing one.
    if after.drvs.keys().any(|k| !before.drvs.contains_key(k))
        || before.setup.keys().any(|k| !after.setup.contains_key(k))
        || before.hold.keys().any(|k| !after.hold.contains_key(k))
    {
        return false;
    }
    if after.hold.iter().any(|(key, &slack)| {
        let old = before.hold.get(key).copied().unwrap_or(0.0);
        slack < 0.0 && (old >= 0.0 || slack + EPSILON < old)
    }) {
        return false;
    }
    let mut improves_setup = false;
    for (a, b) in before.corners.iter().zip(&after.corners) {
        let (w0, w1) = (a.wns_ns.unwrap_or(0.0), b.wns_ns.unwrap_or(0.0));
        if w1 + EPSILON < w0 || b.tns_ns + EPSILON < a.tns_ns {
            return false;
        }
        improves_setup |= w1 > w0 + EPSILON || b.tns_ns > a.tns_ns + EPSILON;
        if matches!(target, Target::Area)
            && b.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY) + EPSILON
                < a.worst_setup_slack_ns.unwrap_or(f64::NEG_INFINITY)
        {
            return false;
        }
    }
    match target {
        Target::Setup => improves_setup,
        Target::Drv(key) => {
            after.drvs.len() < before.drvs.len()
                || after.drvs.get(&key).copied().unwrap_or(0.0) > before.drvs[&key] + EPSILON
        }
        Target::Hold(target) => after.hold.iter().any(|(key, &slack)| {
            key.1 == target
                && before
                    .hold
                    .get(key)
                    .is_some_and(|&old| old < 0.0 && slack > old + EPSILON)
        }),
        Target::Skew(target) => {
            improves_setup
                && after.hold.iter().all(|(key, &slack)| {
                    let old = before.hold.get(key).copied().unwrap_or(f64::INFINITY);
                    slack > limits.hold_margin_ns || key.1 != target && slack + EPSILON >= old
                })
                && after.setup.iter().all(|(key, &slack)| {
                    before
                        .setup
                        .get(key)
                        .is_none_or(|old| (slack - old).abs() <= limits.max_skew_delta_ns)
                })
        }
        Target::Area => after.drvs.is_empty(),
    }
}

struct Planner<'a> {
    view: TimingView<'a>,
    checks: &'a Checks,
    model: &'a Model<'a>,
    legal: &'a Legalizer,
    families: &'a Families,
    limits: &'a ResizerLimits,
    long_wire_dbu: u64,
    generated: (String, String),
    allow_new_cell: bool,
    nodes: FxHashMap<SessionNodeKey, NodeId>,
    port_nets: BTreeMap<u32, NetId>,
    clocks: BTreeSet<NetId>,
}

#[derive(Clone, Copy)]
struct PlacedSink {
    pin: PinId,
    at: [i64; 2],
}

impl<'a> Planner<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        view: TimingView<'a>,
        checks: &'a Checks,
        model: &'a Model<'a>,
        legal: &'a Legalizer,
        families: &'a Families,
        limits: &'a ResizerLimits,
        long_wire_dbu: u64,
        generated: (String, String),
        allow_new_cell: bool,
    ) -> Self {
        let nodes = view
            .keys
            .iter()
            .enumerate()
            .map(|(i, &key)| (key, NodeId(i as u32)))
            .collect();
        let port_nets = model
            .ports
            .iter()
            .flat_map(|(&n, ps)| ps.iter().map(move |p| (p.bit, n)))
            .collect();
        let mut this = Self {
            view,
            checks,
            model,
            legal,
            families,
            limits,
            long_wire_dbu,
            generated,
            allow_new_cell,
            nodes,
            port_nets,
            clocks: BTreeSet::new(),
        };
        for (i, &key) in this.view.keys.iter().enumerate() {
            if this.view.corners.iter().any(|c| {
                let n = NodeId(i as u32);
                !c.clock_model.node_clocks(n).is_empty()
                    || !c.clock_model.logic_network_clocks(n).is_empty()
            }) && let Some(n) = this.net_of(key)
            {
                this.clocks.insert(n);
            }
        }
        this
    }

    fn proposals(&self, pass: Pass) -> Vec<Proposal> {
        match pass {
            Pass::Drv => self.drv(),
            Pass::Setup => self.setup(),
            Pass::Hold => self.hold(),
            Pass::Skew => self.skew(),
            Pass::Area => self.area(),
        }
    }

    fn net_of(&self, key: SessionNodeKey) -> Option<NetId> {
        match key {
            SessionNodeKey::Pin(p) => match self.view.nl.pin(p).ok()?.conn? {
                Conn::Net(n) => Some(n),
                Conn::Const(_) => None,
            },
            SessionNodeKey::PortBit(p) => self.port_nets.get(&p).copied(),
        }
    }

    fn driver(&self, n: NetId) -> Option<PinId> {
        let mut drivers = self
            .view
            .nl
            .net(n)
            .ok()?
            .pins
            .iter()
            .copied()
            .filter(|&p| pin_info(self.view.nl, p).direction.drives());
        let driver = drivers.next()?;
        (drivers.next().is_none() && pin_info(self.view.nl, driver).direction == PinDir::Output)
            .then_some(driver)
    }

    fn location(&self, key: SessionNodeKey) -> Option<[i64; 2]> {
        match key {
            SessionNodeKey::Pin(p) => self.model.pin_location(self.view.nl, p, self.legal, None),
            SessionNodeKey::PortBit(b) => {
                self.model
                    .ports
                    .get(&self.net_of(key)?)?
                    .iter()
                    .find(|p| p.bit == b)?
                    .at
            }
        }
    }

    fn driver_location(&self, net: NetId) -> Option<[i64; 2]> {
        self.driver(net)
            .and_then(|p| self.location(SessionNodeKey::Pin(p)))
            .or_else(|| {
                self.model
                    .ports
                    .get(&net)?
                    .iter()
                    .find(|p| p.direction == PortDir::Input)?
                    .at
            })
    }

    fn editable(&self, instance: &str) -> bool {
        !self.legal.is_fixed(instance) && !self.model.protected_cells.contains(instance)
    }

    fn data_net(&self, net: NetId) -> bool {
        !self.clocks.contains(&net) && !self.model.protected_nets.contains(&net)
    }

    fn sinks(&self, net: NetId) -> Vec<PlacedSink> {
        self.view
            .nl
            .net(net)
            .into_iter()
            .flat_map(|n| &n.pins)
            .filter_map(|&p| {
                let info = pin_info(self.view.nl, p);
                if info.direction == PinDir::Input
                    && self.model.can_rewire(p)
                    && !self.model.protected_cells.contains(info.instance)
                {
                    self.location(SessionNodeKey::Pin(p))
                        .map(|at| PlacedSink { pin: p, at })
                } else {
                    None
                }
            })
            .collect()
    }

    fn sink_pins(&self, sinks: &[PlacedSink]) -> Vec<Sink> {
        let mut ordered: Vec<_> = sinks
            .iter()
            .map(|s| {
                let info = pin_info(self.view.nl, s.pin);
                (info.instance, info.pin)
            })
            .collect();
        ordered.sort_unstable();
        ordered
            .into_iter()
            .map(|(i, p)| Sink::Pin {
                instance: i.to_owned(),
                pin: p.to_owned(),
            })
            .collect()
    }

    fn resize(
        &self,
        instance: &str,
        variant: &Variant,
        kind: Kind,
        target: Target,
    ) -> Option<Proposal> {
        let (p, _) = self.legal.position(instance)?;
        Some(Proposal {
            edit: Edit::Resize {
                instance: instance.to_owned(),
                cell: variant.name.clone(),
            },
            place: Some(PlaceAt {
                instance: instance.to_owned(),
                master: variant.name.clone(),
                anchor: [p.x, p.y],
            }),
            kind,
            target,
        })
    }

    fn upsizes(&self, pin: PinId, target: Target) -> Vec<Proposal> {
        let info = pin_info(self.view.nl, pin);
        let Some((family, rank)) = self
            .families
            .family(info.cell)
            .filter(|_| self.editable(info.instance))
        else {
            return Vec::new();
        };
        family.variants[rank + 1..]
            .iter()
            .filter_map(|v| self.resize(info.instance, v, Kind::Up, target))
            .collect()
    }

    fn named_buffer(
        &self,
        net: NetId,
        sinks: Vec<Sink>,
        anchor: [i64; 2],
        variant: &Variant,
        target: Target,
    ) -> Proposal {
        let (instance, wire) = &self.generated;
        Proposal {
            edit: Edit::InsertBuffer {
                net: self.view.nl.net_label(net),
                cell: variant.name.clone(),
                instance: instance.clone(),
                net_out: wire.clone(),
                sinks,
            },
            place: Some(PlaceAt {
                instance: instance.clone(),
                master: variant.name.clone(),
                anchor,
            }),
            kind: if matches!(target, Target::Hold(_)) {
                Kind::Hold
            } else {
                Kind::Buffer
            },
            target,
        }
    }

    fn buffer_variants(&self, target: Target, wanted_delay: f64) -> Vec<&Variant> {
        let mut variants: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some())
            .collect();
        variants.sort_by(|a, b| {
            let score = |v: &Variant| match target {
                Target::Hold(_) => (v.delay_ns.unwrap() - wanted_delay).abs(),
                Target::Drv(_) => -v.drive.unwrap_or(v.area),
                _ => v.delay_ns.unwrap(),
            };
            score(a)
                .total_cmp(&score(b))
                .then(a.area.total_cmp(&b.area))
                .then(a.name.cmp(&b.name))
        });
        if matches!(target, Target::Drv(_)) && variants.len() > 2 {
            // Give the weakest input capacitance a chance when the split
            // would otherwise overload the upstream driver.
            let k = variants
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.area.total_cmp(&b.area))
                .unwrap()
                .0;
            let smallest = variants.remove(k);
            variants.insert(1, smallest);
        }
        variants.truncate(8);
        variants
    }

    fn buffers(&self, net: NetId, group: &[PlacedSink], target: Target, out: &mut Vec<Proposal>) {
        if group.is_empty() || !self.allow_new_cell {
            return;
        }
        let center = center(group);
        let at = self
            .driver_location(net)
            .map_or(center, |driver| midpoint(driver, center));
        let sinks = self.sink_pins(group);
        for variant in self.buffer_variants(target, 0.0) {
            out.push(self.named_buffer(
                net,
                sinks.clone(),
                cell_origin(at, &self.model.masters[&variant.name]),
                variant,
                target,
            ));
        }
    }

    fn drv(&self) -> Vec<Proposal> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (&key, _) in list {
            let Some(net) = self
                .net_of(key.1)
                .filter(|&n| self.data_net(n) && seen.insert(n))
            else {
                continue;
            };
            let target = Target::Drv(key);
            if let Some(driver) = self.driver(net) {
                out.extend(self.upsizes(driver, target));
            }
            if self.allow_new_cell {
                let mut sinks = self.sinks(net);
                spatial_sort(&mut sinks);
                if sinks.len() <= 1 {
                    self.buffers(net, &sinks, target, &mut out);
                } else {
                    let [far, near] = spatial_halves(&sinks, self.driver_location(net));
                    self.buffers(net, far, target, &mut out);
                    self.buffers(net, near, target, &mut out);
                    for half in [far, near] {
                        if half.len() > 1 {
                            self.buffers(net, &half[..half.len() / 2], target, &mut out);
                        }
                    }
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }

    fn ranked(&self, hold: bool) -> Vec<(usize, SessionNodeKey, f64)> {
        let list = if hold {
            &self.checks.hold
        } else {
            &self.checks.setup
        };
        let mut list: Vec<_> = list
            .iter()
            .filter(|(_, s)| **s < 0.0)
            .map(|(&(c, key), &slack)| (c, key, slack))
            .collect();
        list.sort_by(|a, b| {
            a.2.total_cmp(&b.2)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.0.cmp(&b.0))
        });
        list.truncate(self.limits.max_critical_paths);
        list
    }

    fn timing_path(&self, corner: usize, record: &SlackRecord) -> Vec<NodeId> {
        let c = &self.view.corners[corner];
        let mut node = record.endpoint;
        let mut tr = record.data_tr.index();
        let mut path = vec![node];
        while path.len() < self.limits.max_path_depth {
            let pred =
                c.node_values
                    .predecessor(node.index(), record.tag.index(), tr, An::Late.index());
            let Some((src, src_tr)) = pred_source(pred) else {
                break;
            };
            node = NodeId(src);
            tr = src_tr;
            path.push(node);
        }
        path
    }

    fn setup(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut drivers = BTreeSet::new();
        let mut swapped = BTreeSet::new();
        for (corner, key, _) in self.ranked(false) {
            let c = &self.view.corners[corner];
            let Some(rec) = c.endpoint(self.nodes[&key]).and_then(|r| r.setup.as_ref()) else {
                continue;
            };
            let path = self.timing_path(corner, rec);
            for (i, &node) in path.iter().enumerate() {
                let SessionNodeKey::Pin(pin) = self.view.keys[node.index()] else {
                    continue;
                };
                let info = pin_info(self.view.nl, pin);
                let Some(net) = self
                    .net_of(SessionNodeKey::Pin(pin))
                    .filter(|&n| self.data_net(n))
                else {
                    continue;
                };
                if info.direction == PinDir::Output && drivers.insert(pin) {
                    out.extend(self.upsizes(pin, Target::Setup));
                    let prev = i.checked_sub(1).map(|k| self.view.keys[path[k].index()]);
                    self.setup_split(pin, net, prev, &mut out);
                } else if info.direction == PinDir::Input && swapped.insert(pin) {
                    self.swap(pin, &mut out);
                }
                if out.len() >= self.limits.max_candidates_per_pass {
                    return out;
                }
            }
        }
        out
    }

    fn swap(&self, pin: PinId, out: &mut Vec<Proposal>) {
        let info = pin_info(self.view.nl, pin);
        let Some((family, _)) = self
            .families
            .family(info.cell)
            .filter(|_| self.editable(info.instance))
        else {
            return;
        };
        let Some(group) = family
            .symmetric_inputs
            .iter()
            .find(|g| g.iter().any(|p| p == info.pin))
        else {
            return;
        };
        let id = self.view.nl.pin(pin).unwrap().inst;
        for other in group.iter().filter(|p| p.as_str() != info.pin) {
            let Ok(pb) = self.view.nl.find_pin(id, other.as_str()) else {
                continue;
            };
            let n = self.net_of(SessionNodeKey::Pin(pb));
            if n.is_none_or(|n| !self.data_net(n)) || n == self.net_of(SessionNodeKey::Pin(pin)) {
                continue;
            }
            out.push(Proposal {
                edit: Edit::SwapPins {
                    instance: info.instance.to_owned(),
                    pin_a: info.pin.to_owned(),
                    pin_b: other.clone(),
                },
                place: None,
                kind: Kind::Swap,
                target: Target::Setup,
            });
        }
    }

    fn setup_split(
        &self,
        driver: PinId,
        net: NetId,
        path_sink: Option<SessionNodeKey>,
        out: &mut Vec<Proposal>,
    ) {
        if !self.allow_new_cell {
            return;
        }
        let mut sinks = self.sinks(net);
        spatial_sort(&mut sinks);
        let Some(at) = self.driver_location(net) else {
            return;
        };
        if sinks.len() >= 4
            && distance(sinks[0].at, sinks[sinks.len() - 1].at) >= self.long_wire_dbu / 4
        {
            let info = pin_info(self.view.nl, driver);
            if self.editable(info.instance)
                && self
                    .families
                    .family(info.cell)
                    .is_some_and(|(f, _)| !f.sequential && f.outputs == 1)
                && self
                    .view
                    .nl
                    .find_instance(info.instance)
                    .and_then(|id| self.view.nl.instance(id).ok())
                    .is_some_and(|inst| {
                        inst.connected.iter().all(|&pin| {
                            self.net_of(SessionNodeKey::Pin(pin))
                                .is_none_or(|net| self.data_net(net))
                        })
                    })
            {
                let [split, _] = spatial_halves(&sinks, Some(at));
                self.clone_group(info.instance, info.cell, split, out);
                if let Some(SessionNodeKey::Pin(critical)) = path_sink
                    && let Some(critical) = sinks.iter().find(|s| s.pin == critical)
                {
                    self.clone_group(
                        info.instance,
                        info.cell,
                        std::slice::from_ref(critical),
                        out,
                    );
                }
            }
        }
        let best_sink = match path_sink {
            Some(SessionNodeKey::Pin(pin)) => sinks.iter().find(|s| s.pin == pin),
            _ => sinks.iter().max_by_key(|s| (distance(at, s.at), s.pin)),
        };
        if let Some(s) = best_sink
            && distance(at, s.at) >= self.long_wire_dbu
        {
            self.buffers(net, std::slice::from_ref(s), Target::Setup, out);
            if sinks.len() > 2 {
                let [group, _] = spatial_halves(&sinks, Some(at));
                self.buffers(net, group, Target::Setup, out);
            }
        }
    }

    fn clone_group(
        &self,
        instance: &str,
        master: &str,
        group: &[PlacedSink],
        out: &mut Vec<Proposal>,
    ) {
        let (clone, net) = &self.generated;
        out.push(Proposal {
            edit: Edit::Clone {
                instance: instance.to_owned(),
                new_instance: clone.clone(),
                new_net: net.clone(),
                sinks: self.sink_pins(group),
            },
            place: Some(PlaceAt {
                instance: clone.clone(),
                master: master.to_owned(),
                anchor: cell_origin(center(group), &self.model.masters[master]),
            }),
            kind: Kind::Clone,
            target: Target::Setup,
        });
    }

    fn hold(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        if !self.allow_new_cell {
            return out;
        }
        for (_, key, slack) in self.ranked(true) {
            if !seen.insert(key_order(key)) {
                continue;
            }
            let Some(n) = self.net_of(key).filter(|&n| self.data_net(n)) else {
                continue;
            };
            let Some((sink, at)) = (match key {
                SessionNodeKey::Pin(p) => {
                    let info = pin_info(self.view.nl, p);
                    (info.direction == PinDir::Input
                        && self.model.can_rewire(p)
                        && !self.model.protected_cells.contains(info.instance))
                    .then(|| {
                        (
                            Sink::Pin {
                                instance: info.instance.to_owned(),
                                pin: info.pin.to_owned(),
                            },
                            self.location(key),
                        )
                    })
                }
                SessionNodeKey::PortBit(bit) => self
                    .model
                    .ports
                    .get(&n)
                    .filter(|ports| ports.len() == 1)
                    .and_then(|ports| {
                        ports
                            .iter()
                            .find(|p| p.bit == bit && p.direction == PortDir::Output)
                    })
                    .map(|p| {
                        (
                            Sink::Port {
                                port: self.view.nl.net_label(n),
                            },
                            p.at,
                        )
                    }),
            }) else {
                continue;
            };
            let Some(at) = at.or_else(|| self.driver_location(n)) else {
                continue;
            };
            let target = Target::Hold(key);
            for variant in self.buffer_variants(target, -slack + self.limits.hold_margin_ns) {
                out.push(self.named_buffer(
                    n,
                    vec![sink.clone()],
                    cell_origin(at, &self.model.masters[&variant.name]),
                    variant,
                    target,
                ));
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }

    fn area(&self) -> Vec<Proposal> {
        let mut cells: Vec<_> = self.view.nl.instances().collect();
        cells.sort_unstable_by_key(|(_, i)| self.view.nl.resolve(i.name));
        let mut out = Vec::new();
        for (_, i) in cells {
            let name = self.view.nl.resolve(i.name);
            if !self.editable(name) {
                continue;
            }
            let master = self
                .view
                .nl
                .resolve(self.view.nl.cell(i.cell).unwrap().name);
            let Some((family, rank)) = self.families.family(master) else {
                continue;
            };
            let before = &family.variants[rank];
            let mut outputs = i
                .connected
                .iter()
                .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Output)
                .peekable();
            let is_noncritical = outputs.peek().is_some()
                && outputs.all(|&p| {
                    let n = self.nodes[&SessionNodeKey::Pin(p)];
                    self.net_of(SessionNodeKey::Pin(p))
                        .is_some_and(|net| self.data_net(net))
                        && self.view.backward.iter().all(|s| {
                            s.pin_slack[n.index()]
                                .iter()
                                .map(|p| p[An::Late.index()])
                                .filter(|x| x.is_finite())
                                .reduce(f64::min)
                                .is_some_and(|slack| slack > self.limits.area_margin_ns)
                        })
                });
            if is_noncritical {
                for v in family.variants[..rank].iter().filter(|v| {
                    v.area < before.area
                        && v.leakage.zip(before.leakage).is_none_or(|(a, b)| a <= b)
                }) {
                    out.extend(self.resize(name, v, Kind::Down, Target::Area));
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }

    fn skew(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let sequential_clock_pins: BTreeSet<_> = self
            .view
            .graph
            .launches()
            .iter()
            .map(|launch| launch.clock_pin)
            .chain(self.view.graph.checks().iter().map(|check| check.clock_pin))
            .collect();
        for (corner, key, _) in self.ranked(false) {
            let c = &self.view.corners[corner];
            let Some(record) = c.endpoint(self.nodes[&key]).and_then(|r| r.setup.as_ref()) else {
                continue;
            };
            if !self.checks.hold.iter().any(|(k, _)| k.1 == key)
                || self
                    .checks
                    .hold
                    .iter()
                    .any(|(k, &s)| k.1 == key && s <= self.limits.hold_margin_ns)
                || !c.clock_model.is_propagated(record.capture_clock)
            {
                continue;
            }
            let capture = record.clock_pin;
            let path = self.timing_path(corner, record);
            let launch = path.last().and_then(|&node| {
                self.view
                    .graph
                    .launches()
                    .iter()
                    .find(|a| a.out_pin == node)
                    .map(|a| a.clock_pin)
            });
            for n in [capture, launch].into_iter().flatten() {
                let Some(net) = self.net_of(self.view.keys[n.index()]) else {
                    continue;
                };
                let Some(driver) = self.driver(net) else {
                    continue;
                };
                let info = pin_info(self.view.nl, driver);
                let linked_leaf = self.model.clock_leaves.contains(info.instance);
                let external_leaf = self.editable(info.instance)
                    && !self.model.ports.contains_key(&net)
                    && self.view.nl.net(net).is_ok_and(|n| {
                        n.pins.iter().all(|&pin| {
                            pin == driver
                                || self
                                    .nodes
                                    .get(&SessionNodeKey::Pin(pin))
                                    .is_some_and(|node| sequential_clock_pins.contains(node))
                        })
                    });
                if (!linked_leaf && !external_leaf) || !seen.insert((key_order(key), driver)) {
                    continue;
                }
                let Some((family, rank)) = self.families.family(info.cell) else {
                    continue;
                };
                if !matches!(family.kind, CellKind::Buffer | CellKind::Delay) {
                    continue;
                }
                let target = Target::Skew(key);
                for step in 1..family.variants.len() {
                    for k in [rank.checked_sub(step), Some(rank + step)]
                        .into_iter()
                        .flatten()
                    {
                        if let Some(variant) = family.variants.get(k) {
                            out.extend(self.resize(info.instance, variant, Kind::Skew, target));
                        }
                    }
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}

fn center(sinks: &[PlacedSink]) -> [i64; 2] {
    [0, 1].map(|axis| {
        let mut values: Vec<_> = sinks.iter().map(|s| s.at[axis]).collect();
        let middle = values.len() / 2;
        *values.select_nth_unstable(middle).1
    })
}

fn spatial_sort(sinks: &mut [PlacedSink]) {
    if sinks.is_empty() {
        return;
    }
    let spans = [0, 1].map(|axis| {
        let (lo, hi) = sinks
            .iter()
            .map(|s| s.at[axis])
            .fold((i64::MAX, i64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        hi.abs_diff(lo)
    });
    let axis = usize::from(spans[1] > spans[0]);
    sinks.sort_unstable_by_key(|s| (s.at[axis], s.at[1 - axis], s.pin));
}

fn spatial_halves(sinks: &[PlacedSink], driver: Option<[i64; 2]>) -> [&[PlacedSink]; 2] {
    let (a, b) = sinks.split_at(sinks.len() / 2);
    if driver.is_some_and(|driver| distance(driver, center(a)) > distance(driver, center(b))) {
        [a, b]
    } else {
        [b, a]
    }
}

fn midpoint(a: [i64; 2], b: [i64; 2]) -> [i64; 2] {
    [a[0].midpoint(b[0]), a[1].midpoint(b[1])]
}

fn cell_origin(mid: [i64; 2], master: &rustroad_core::connectivity::Master) -> [i64; 2] {
    [
        mid[0].saturating_sub(master.size[0] / 2),
        mid[1].saturating_sub(master.size[1] / 2),
    ]
}

fn key_order(k: SessionNodeKey) -> (u32, Option<PinId>) {
    match k {
        SessionNodeKey::PortBit(b) => (b, None),
        SessionNodeKey::Pin(p) => (u32::MAX, Some(p)),
    }
}
