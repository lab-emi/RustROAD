// SPDX-License-Identifier: Apache-2.0
//! Distributed wire capacitance and resistance from live pins or routed DBU geometry.
use crate::legalize::{Legalizer, PlacementEdit};
use crate::model::{Model, pin_info};
use crate::{Error, Phase, Result};
use rusteda_core::names;
use rusteda_core::netlist::{GateNetlist, NetId, PinDir, PortDir};
use rusteda_formats::spef::{Connection, Net, Nodes, Resistor, Spef};
use rustroad_core::routing::{Via, Wire};
use rustroad_formats::lef::{LefGeometry, LefLayerRc};
use rustroad_workspace::extract::RcProfile;
use rustroad_workspace::pdk::PhysicalBundle;
use rustroad_workspace::routing::RoutingState;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub struct WireRates {
    pub ohm_per_um: f64,
    pub pf_per_um: f64,
}

impl WireRates {
    fn valid(self) -> bool {
        [self.ohm_per_um, self.pf_per_um]
            .into_iter()
            .all(|v| v.is_finite() && v >= 0.0)
    }

    fn edge(self, um: f64) -> [f64; 2] {
        [self.ohm_per_um * um / 1000.0, self.pf_per_um * um]
    }
}

pub(crate) struct WireModel {
    units: f64,
    layers: BTreeMap<String, WireRates>,
    cuts: BTreeMap<String, f64>,
    axis: [WireRates; 2],
    explicit: Option<WireRates>,
}

impl WireModel {
    pub fn new(
        bundle: &PhysicalBundle,
        path: Option<&Path>,
        explicit: Option<WireRates>,
        nominal_layers: &BTreeMap<String, LefLayerRc>,
    ) -> Result<Self> {
        let units = f64::from(bundle.technology.dbu_per_micron);
        let mut layers = BTreeMap::new();
        let mut cuts = BTreeMap::new();
        let mut axis = [None; 2];
        let profile = path
            .map(rustroad_workspace::extract::load_profile)
            .transpose()?
            .map(|(p, _)| p);
        if let Some(p) = &profile
            && bundle
                .sources
                .iter()
                .any(|s| s.role == "technology_lef" && s.sha256 != p.technology_lef_sha256)
        {
            return Err(Error::Invalid(
                "RC profile technology LEF digest differs from the workspace".into(),
            ));
        }
        let profile_layers = profile
            .as_ref()
            .map(profile_rates)
            .transpose()?
            .unwrap_or_default();
        let nominal = WireRates {
            ohm_per_um: 0.5,
            pf_per_um: 0.0002,
        };
        for l in &bundle.technology.layers {
            if l.kind.as_deref() != Some("ROUTING") {
                continue;
            }
            let width = l.width.map_or(0.2, |w| w as f64 / units).max(0.01);
            let default = nominal_layers.get(&l.name).map_or(
                WireRates {
                    ohm_per_um: 0.1 / width,
                    pf_per_um: 0.00015 + width * 0.00025,
                },
                |rc| {
                    let parse =
                        |s: &Option<String>| s.as_deref().and_then(|v| v.parse::<f64>().ok());
                    let cap = parse(&rc.area_pf_per_um2)
                        .zip(parse(&rc.edge_pf_per_um))
                        .map_or(0.00015 + width * 0.00025, |(area, edge)| {
                            area * width + 2.0 * edge
                        });
                    WireRates {
                        ohm_per_um: parse(&rc.sheet_ohm).unwrap_or(0.1) / width,
                        pf_per_um: cap,
                    }
                },
            );
            let rates = explicit
                .or_else(|| profile_layers.get(&l.name).copied())
                .unwrap_or(default);
            if !rates.valid() {
                return Err(Error::Invalid(
                    "wire RC rates must be finite and nonnegative".into(),
                ));
            }
            layers.insert(l.name.clone(), rates);
            let i = usize::from(l.direction.as_deref() == Some("VERTICAL"));
            if axis[i].is_none_or(|(w, _)| width < w) {
                axis[i] = Some((width, rates));
            }
        }
        if let Some(p) = profile {
            let calibration = p.calibration();
            for c in p.cuts {
                // The via-geometry loop below sums one conductance per cut.
                let ohm = calibration
                    .via_ohm(c.resistance_ohm_per_cut, c.lef_resistance_ohm_nominal, 1)
                    .ok_or_else(|| Error::Invalid("invalid cut resistance in RC profile".into()))?;
                cuts.insert(c.name, ohm / 1000.0);
            }
        }
        if explicit.is_some_and(|r| !r.valid()) {
            return Err(Error::Invalid(
                "wire RC rates must be finite and nonnegative".into(),
            ));
        }
        let cut_rates = |name: &str| {
            cuts.get(name).copied().or_else(|| {
                nominal_layers
                    .get(name)?
                    .cut_ohm
                    .as_deref()?
                    .parse::<f64>()
                    .ok()
                    .map(|ohm| ohm / 1000.0)
            })
        };
        let via_rates: BTreeMap<_, _> = bundle
            .technology
            .vias
            .iter()
            .filter_map(|v| {
                let mut conductance = 0.0;
                for shape in &v.geometries {
                    let layer = match shape {
                        LefGeometry::Rect { layer, .. } | LefGeometry::Polygon { layer, .. } => {
                            layer
                        }
                    };
                    if let Some(kohm) = cut_rates(layer) {
                        conductance += kohm.recip();
                    }
                }
                if conductance > 0.0 {
                    Some((v.name.clone(), conductance.recip()))
                } else {
                    cut_rates(&v.name).map(|kohm| (v.name.clone(), kohm))
                }
            })
            .collect();
        let axis = [axis[0].or(axis[1]), axis[1].or(axis[0])]
            .map(|r| r.map(|(_, rates)| rates).or(explicit).unwrap_or(nominal));
        Ok(Self {
            units,
            layers,
            cuts: via_rates,
            axis,
            explicit,
        })
    }

    pub fn zero(&self) -> bool {
        self.explicit
            .is_some_and(|r| r.ohm_per_um == 0.0 && r.pf_per_um == 0.0)
    }

    pub fn stage_cap_per_dbu(&self) -> f64 {
        (self.axis[0].pf_per_um + self.axis[1].pf_per_um) / (2.0 * self.units)
    }

    pub fn units(&self) -> f64 {
        self.units
    }

    fn estimate(&self, a: [i64; 2], b: [i64; 2]) -> [f64; 2] {
        let [rx, cx] = self.axis[0].edge(a[0].abs_diff(b[0]) as f64 / self.units);
        let [ry, cy] = self.axis[1].edge(a[1].abs_diff(b[1]) as f64 / self.units);
        [rx + ry, cx + cy]
    }
}

/// Each row is [spacing, coupling per side, ground per side] in um and pF/um.
/// Use a fixed mixture of adjacent and one-spare-track neighbors. Some
/// calibrations already fold weak coupling into ground (zero in column 1).
fn signal_cap(rows: &[[f64; 3]]) -> Option<f64> {
    let first = rows.first()?;
    let typical = rows.iter().min_by(|a, b| {
        let delta = |r: &[f64; 3]| (r[0] - 2.0 * first[0]).abs();
        delta(a).total_cmp(&delta(b))
    })?;
    let both_sides = |r: &[f64; 3]| 2.0 * (r[1] + r[2]);
    Some(0.2 * both_sides(first) + 0.8 * both_sides(typical))
}

fn profile_rates(p: &RcProfile) -> Result<BTreeMap<String, WireRates>> {
    let calibration = p.calibration();
    p.layers
        .iter()
        .map(|l| {
            let signal = l
                .contexts
                .iter()
                .find(|c| c.over == 0 && c.under.is_none())
                .and_then(|c| signal_cap(&c.rows));
            let Some(pf_per_um) = signal else {
                return Err(Error::Invalid(format!(
                    "RC layer {} lacks substrate calibration",
                    l.name
                )));
            };
            let rates = WireRates {
                ohm_per_um: calibration.sheet_ohm(
                    &l.name,
                    l.width_um,
                    l.sheet_resistance_ohm_per_square,
                ) / l.width_um,
                pf_per_um,
            };
            if !rates.valid() || l.width_um <= 0.0 || !l.width_um.is_finite() {
                return Err(Error::Invalid(format!("invalid RC layer {}", l.name)));
            }
            Ok((l.name.clone(), rates))
        })
        .collect()
}

#[derive(Clone)]
struct Terminal {
    name: String,
    port: bool,
    dir: char,
    at: Option<[i64; 2]>,
    physical_pin: Option<u32>,
}

fn spef_segment(s: &str) -> String {
    let mut name = String::new();
    for c in s.chars() {
        if matches!(c, '\\' | '/' | ':') {
            name.push('\\');
        }
        name.push(c);
    }
    name
}

struct Terminals {
    net: String,
    pins: Vec<Terminal>,
}

impl Terminals {
    fn new(
        model: &Model<'_>,
        nl: &GateNetlist,
        net: NetId,
        legal: &Legalizer,
        change: Option<(&str, PlacementEdit)>,
    ) -> Result<Option<Self>> {
        let n = nl.net(net)?;
        let name = spef_segment(&names::unescape(&nl.net_label(net)));
        let ports = model.ports.get(&net).map_or(&[][..], Vec::as_slice);
        let mut outputs = 0;
        let mut inouts = 0;
        let mut pins = Vec::new();
        for p in ports {
            outputs += usize::from(p.direction != PortDir::Output);
            inouts += usize::from(p.direction == PortDir::Inout);
            pins.push(Terminal {
                name: spef_segment(&p.name),
                port: true,
                dir: if p.direction == PortDir::Input {
                    'I'
                } else {
                    'O'
                },
                at: p.at,
                physical_pin: Some(p.physical_pin),
            });
        }
        for &pin in &n.pins {
            let info = pin_info(nl, pin);
            outputs += usize::from(info.direction != PinDir::Input);
            inouts += usize::from(info.direction == PinDir::Inout);
            let first = spef_segment(&names::unescape(info.instance));
            let last = spef_segment(info.pin);
            pins.push(Terminal {
                name: format!("{first}:{last}"),
                port: false,
                dir: if info.direction == PinDir::Input {
                    'I'
                } else {
                    'O'
                },
                at: model.pin_location(nl, pin, legal, change),
                physical_pin: model.physical_pin.get(&pin).copied(),
            });
        }
        if outputs == 0 || pins.len() == outputs && inouts == 0 {
            return Ok(None);
        }
        if outputs != 1 || inouts != 0 {
            return Err(Error::Invalid(format!(
                "distributed RC needs a single driver and directional pins on {name}"
            )));
        }
        // Terminal indices are name ranks for both MST builders and tie breaks.
        pins.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.port.cmp(&b.port)));
        Ok(Some(Self { net: name, pins }))
    }

    fn estimated(self, rates: &WireModel) -> Net {
        let fallback = self.pins.iter().find_map(|p| p.at).unwrap_or([0, 0]);
        let mut at: Vec<_> = self.pins.iter().map(|p| p.at.unwrap_or(fallback)).collect();
        let mut net = Network::new(self);
        let median = [
            median(at.iter().map(|p| p[0])),
            median(at.iter().map(|p| p[1])),
        ];
        let (total, mut edges) = mst(&at);
        if at.len() > 2 && !at.contains(&median) {
            at.push(median);
            let (alternative, tree) = mst(&at);
            if alternative < total {
                net.node();
                edges = tree;
            }
        }
        for (a, b) in edges {
            net.edge(a, b, rates.estimate(at[a], at[b]));
        }
        net.finish()
    }
}

fn median(values: impl Iterator<Item = i64>) -> i64 {
    let mut v: Vec<_> = values.collect();
    let mid = v.len() / 2;
    *v.select_nth_unstable(mid).1
}

pub(crate) fn distance(a: [i64; 2], b: [i64; 2]) -> u64 {
    a[0].abs_diff(b[0]).saturating_add(a[1].abs_diff(b[1]))
}

pub(crate) fn mst(at: &[[i64; 2]]) -> (u64, Vec<(usize, usize)>) {
    if at.len() <= 64 {
        prim(at)
    } else {
        sweep_mst(at)
    }
}

/// Manhattan MST in O(n log n) time and O(n) space. In each orientation
/// sweep increasing x+y. Retire a point on meeting its nearest neighbor
/// in the octant 0 <= dy <= dx. Four sweeps cover all undirected octants.
/// Widen before rotating so negative coordinates and large dies are safe.
fn sweep_mst(at: &[[i64; 2]]) -> (u64, Vec<(usize, usize)>) {
    let mut candidates = Vec::new();
    let mut order: Vec<_> = (0..at.len()).collect();
    for dir in 0..4 {
        let point = |i: usize| {
            let [x, y] = at[i].map(i128::from);
            match dir {
                0 => (x, y),
                1 => (y, x),
                2 => (-y, x),
                _ => (x, -y),
            }
        };
        order.sort_unstable_by_key(|&i| {
            let (x, y) = point(i);
            (x + y, x, i)
        });
        let mut active = BTreeMap::<i128, usize>::new();
        for &i in &order {
            let (x, y) = point(i);
            while let Some((&key, &j)) = active.range(..=y).next_back() {
                let (px, py) = point(j);
                if x - px < y - py {
                    break;
                }
                candidates.push((distance(at[i], at[j]), i.min(j), i.max(j)));
                active.remove(&key);
            }
            active.insert(y, i);
        }
    }
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while i != parent[i] {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    candidates.sort_unstable();
    let mut parent: Vec<_> = (0..at.len()).collect();
    let mut size = vec![1; at.len()];
    let mut edges = Vec::new();
    let mut total = 0u64;
    for (length, i, j) in candidates {
        let (mut a, mut b) = (root(&mut parent, i), root(&mut parent, j));
        if a == b {
            continue;
        }
        if size[a] < size[b] {
            std::mem::swap(&mut a, &mut b);
        }
        parent[b] = a;
        size[a] += size[b];
        total = total.saturating_add(length);
        edges.push((i, j));
        if edges.len() + 1 == at.len() {
            break;
        }
    }
    (total, edges)
}

fn prim(at: &[[i64; 2]]) -> (u64, Vec<(usize, usize)>) {
    let mut best = vec![(u64::MAX, 0); at.len()];
    let mut used = vec![false; at.len()];
    best[0] = (0, 0);
    let mut edges = Vec::new();
    let mut length = 0u64;
    for _ in 0..at.len() {
        let (i, &(cost, parent)) = best
            .iter()
            .enumerate()
            .filter(|(i, _)| !used[*i])
            .min_by_key(|(i, value)| (**value, *i))
            .unwrap();
        used[i] = true;
        if i != 0 {
            edges.push((parent, i));
        }
        length = length.saturating_add(cost);
        for (j, point) in at.iter().enumerate().filter(|(j, _)| !used[*j]) {
            best[j] = best[j].min((distance(at[i], *point), i));
        }
    }
    (length, edges)
}

struct Network {
    net: Net,
    internal_names: BTreeSet<String>,
}

impl Network {
    fn new(terminals: Terminals) -> Self {
        let mut nodes = Nodes::new();
        let mut connections = Vec::new();
        let mut internal_names = BTreeSet::new();
        for p in terminals.pins {
            connections.push(Connection {
                node: nodes.len() as u32,
                port: p.port,
                direction: p.dir,
            });
            nodes.push(&p.name, 0.0);
            if p.name.starts_with("rr_rc_") {
                internal_names.insert(p.name);
            }
        }
        Self {
            net: Net {
                name: terminals.net,
                total_cap_pf: 0.0,
                nodes,
                connections,
                resistors: Vec::new(),
            },
            internal_names,
        }
    }

    fn node(&mut self) -> usize {
        let node = self.net.nodes.len();
        let mut name = format!("rr_rc_{node}");
        while self.internal_names.contains(&name) {
            name.push('_');
        }
        self.net.nodes.push(&name, 0.0);
        node
    }

    fn edge(&mut self, a: usize, b: usize, [kohm, cap]: [f64; 2]) {
        if a != b {
            self.net.nodes.caps_mut()[a] += cap / 2.0;
            self.net.nodes.caps_mut()[b] += cap / 2.0;
            self.net.resistors.push(Resistor {
                a: a as u32,
                b: b as u32,
                kohm,
            });
        }
    }

    fn finish(mut self) -> Net {
        self.net.total_cap_pf = self.net.nodes.caps().iter().sum();
        self.net
    }
}

type Vertex = (u32, [i64; 2]);

#[derive(Default)]
struct Routed<'a> {
    wires: Vec<&'a Wire>,
    vias: Vec<&'a Via>,
    access: BTreeMap<u32, Vertex>,
}

impl Routed<'_> {
    fn network(
        &self,
        terminals: &Terminals,
        route: &RoutingState,
        rates: &WireModel,
    ) -> Option<Net> {
        let anchors: Vec<_> = terminals
            .pins
            .iter()
            .map(|p| self.access.get(&p.physical_pin?).copied())
            .collect::<Option<_>>()?;
        let vias: Vec<_> = self
            .vias
            .iter()
            .map(|v| {
                let lower = *route.via_lower_layers.get(v.kind as usize)?;
                let name = route.via_names.get(v.kind as usize)?;
                Some((
                    (lower, v.at),
                    (lower + 1, v.at),
                    rates.cuts.get(name).copied().unwrap_or(0.005),
                ))
            })
            .collect::<Option<_>>()?;
        // Some route records span several access or via points. Split at
        // those vertices so their connections land on the conductor.
        let mut lines = BTreeMap::<(u32, usize, i64), BTreeSet<i64>>::new();
        let endpoints = self
            .wires
            .iter()
            .flat_map(|w| [(w.layer, w.start), (w.layer, w.end)]);
        for (layer, point) in endpoints
            .chain(anchors.iter().copied())
            .chain(vias.iter().flat_map(|&(a, b, _)| [a, b]))
        {
            for axis in 0..2 {
                lines
                    .entry((layer, axis, point[1 - axis]))
                    .or_default()
                    .insert(point[axis]);
            }
        }
        let mut network = Network::new(Terminals {
            net: terminals.net.clone(),
            pins: terminals.pins.clone(),
        });
        let mut vertices = BTreeMap::new();
        let mut vertex = |v, net: &mut Network| *vertices.entry(v).or_insert_with(|| net.node());
        for w in &self.wires {
            let layer = route.layers.get(w.layer as usize)?;
            let wire = rates.layers.get(layer).copied().unwrap_or(rates.axis[0]);
            let axis = usize::from(w.start[0] == w.end[0]);
            let cross = w.start[1 - axis];
            if cross != w.end[1 - axis] {
                return None;
            }
            let (lo, hi) = (
                w.start[axis].min(w.end[axis]),
                w.start[axis].max(w.end[axis]),
            );
            let to_vertex = |at| (w.layer, if axis == 0 { [at, cross] } else { [cross, at] });
            let mut last = (lo, vertex(to_vertex(lo), &mut network));
            for &stop in lines[&(w.layer, axis, cross)]
                .range((std::ops::Bound::Excluded(lo), std::ops::Bound::Included(hi)))
            {
                let next = vertex(to_vertex(stop), &mut network);
                network.edge(
                    last.1,
                    next,
                    wire.edge(last.0.abs_diff(stop) as f64 / rates.units),
                );
                last = (stop, next);
            }
        }
        for (a, b, r) in vias {
            let a = vertex(a, &mut network);
            let b = vertex(b, &mut network);
            network.edge(a, b, [r, 0.0]);
        }
        for (i, anchor) in anchors.into_iter().enumerate() {
            // Access records are route graph vertices. Otherwise estimate the
            // net from its placed pins rather than fabricate a disconnected tree.
            let v = *vertices.get(&anchor)?;
            network.edge(i, v, [0.0, 0.0]);
        }
        Some(network.finish())
    }
}

pub(crate) struct RcTable {
    pub source: Spef,
    lookup: BTreeMap<NetId, usize>,
    pub routed_nets: usize,
}

impl RcTable {
    pub fn new(
        model: &Model<'_>,
        nl: &GateNetlist,
        legal: &Legalizer,
        phase: Phase,
        rates: &WireModel,
    ) -> Result<Self> {
        let mut source = Spef {
            design: nl.name().to_owned(),
            divider: '/',
            delimiter: ':',
            bus_delimiter: ('[', ']'),
            nets: Vec::new(),
            coupling_records: 0,
            metadata_records: 0,
            node_count: 0,
            element_count: 0,
        };
        let mut lookup = BTreeMap::new();
        let mut routed_nets = 0;
        if rates.zero() {
            return Ok(Self {
                source,
                lookup,
                routed_nets,
            });
        }
        let route = model.bundle.routing.as_ref().filter(|_| phase.routed());
        let mut paths: BTreeMap<NetId, Routed<'_>> = BTreeMap::new();
        if let Some(r) = route {
            let net = |n: u32| model.initial_nets.get(n as usize).copied().flatten();
            for w in &r.routes.wires {
                if let Some(n) = net(w.net) {
                    paths.entry(n).or_default().wires.push(w);
                }
            }
            for v in &r.routes.vias {
                if let Some(n) = net(v.net) {
                    paths.entry(n).or_default().vias.push(v);
                }
            }
            for a in &r.routes.access {
                if let Some(n) = net(a.net) {
                    paths
                        .entry(n)
                        .or_default()
                        .access
                        .insert(a.pin, (a.layer, a.at));
                }
            }
        }
        for (id, _) in nl.nets() {
            if let Some(terms) = Terminals::new(model, nl, id, legal, None)? {
                let routed = paths
                    .get(&id)
                    .zip(route)
                    .and_then(|(p, r)| p.network(&terms, r, rates));
                routed_nets += usize::from(routed.is_some());
                let rc = routed.unwrap_or_else(|| terms.estimated(rates));
                lookup.insert(id, source.nets.len());
                source.node_count += rc.nodes.len();
                source.element_count += rc.resistors.len();
                source.nets.push(rc);
            }
        }
        Ok(Self {
            source,
            lookup,
            routed_nets,
        })
    }

    pub fn patch(&mut self, nets: Vec<(NetId, Net)>) -> Vec<(NetId, Option<Net>)> {
        let mut undo = Vec::with_capacity(nets.len());
        for (id, net) in nets {
            self.source.node_count += net.nodes.len();
            self.source.element_count += net.resistors.len();
            let old = if let Some(&i) = self.lookup.get(&id) {
                let old = std::mem::replace(&mut self.source.nets[i], net);
                self.source.node_count -= old.nodes.len();
                self.source.element_count -= old.resistors.len();
                Some(old)
            } else {
                self.lookup.insert(id, self.source.nets.len());
                self.source.nets.push(net);
                None
            };
            undo.push((id, old));
        }
        undo
    }

    pub fn rollback(&mut self, undo: Vec<(NetId, Option<Net>)>) {
        for (id, old) in undo.into_iter().rev() {
            let i = self.lookup[&id];
            let replaced = if let Some(net) = old {
                self.source.node_count += net.nodes.len();
                self.source.element_count += net.resistors.len();
                std::mem::replace(&mut self.source.nets[i], net)
            } else {
                self.lookup.remove(&id);
                debug_assert_eq!(i + 1, self.source.nets.len());
                self.source.nets.pop().unwrap()
            };
            self.source.node_count -= replaced.nodes.len();
            self.source.element_count -= replaced.resistors.len();
        }
    }

    pub fn estimate_edits(
        model: &Model<'_>,
        nl: &GateNetlist,
        legal: &Legalizer,
        change: Option<(&str, PlacementEdit)>,
        rates: &WireModel,
        touched: &BTreeSet<NetId>,
    ) -> Result<Vec<(NetId, Net)>> {
        let mut nets = Vec::new();
        if !rates.zero() {
            for &id in touched {
                if let Some(terminals) = Terminals::new(model, nl, id, legal, change)? {
                    nets.push((id, terminals.estimated(rates)));
                }
            }
        }
        Ok(nets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signal_cap_includes_neighbors_and_folded_coupling() {
        let ihp = [
            [0.21, 0.000117597, 0.0000162371],
            [0.42, 0.0, 0.0000842924],
            [2.52, 0.0, 0.000040774],
        ];
        let sky = [
            [0.14, 0.000105491, 0.00000952417],
            [0.28, 0.0000815844, 0.0000117812],
            [1.68, 0.0, 0.0000466363],
        ];
        for rows in [ihp, sky] {
            let cap = signal_cap(&rows).unwrap();
            assert!((0.00018..0.00020).contains(&cap));
            assert!(cap > 2.0 * rows[2][2]);
        }
        assert_eq!(signal_cap(&[]), None);
    }
    #[test]
    fn thirty_third_terminal_keeps_the_shared_trunk() {
        let line: Vec<_> = (0..35).map(|i| [i * 1_000, 0]).collect();
        for n in 31..=35 {
            let (wire, edges) = mst(&line[..n]);
            assert_eq!(wire, (n - 1) as u64 * 1_000);
            assert_eq!(edges.len(), n - 1);
        }
    }

    #[test]
    fn large_net_mst_tracks_prim_across_cutoff_and_coincident_pins() {
        for n in [32, 33, 64, 65, 123, 256] {
            let line: Vec<_> = (0..n).map(|i| [3 * i, 0]).collect();
            assert_eq!(mst(&line).0, 3 * (n as u64 - 1));
            for seed in 0..12 {
                let pts: Vec<_> = (0..n)
                    .map(|i| [(i * 97 + seed * i * i) % 39 - 30, (i * 17 + seed) % 13 - 7])
                    .collect();
                let (length, edges) = sweep_mst(&pts);
                assert_eq!(edges.len(), pts.len() - 1);
                assert_eq!(length, prim(&pts).0);
                assert_eq!(sweep_mst(&pts).1, edges);
            }
        }
    }
}
