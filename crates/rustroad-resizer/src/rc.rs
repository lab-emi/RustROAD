// SPDX-License-Identifier: Apache-2.0
//! Distributed wire capacitance and resistance from live pins or routed DBU geometry.
use crate::legalize::{Legalizer, PlacementEdit};
use crate::model::{Model, pin_info};
use crate::{Error, Phase, Result};
use rayon::prelude::*;
use rusteda_core::names;
use rusteda_core::netlist::{GateNetlist, NetId, PinDir, PortDir};
use rusteda_formats::spef::{Connection, Net, Nodes, Resistor, Spef};
use rustroad_core::connectivity::Geometry;
use rustroad_core::routing::{Via, Wire};
use rustroad_formats::lef::{LefGeometry, LefLayerRc};
use rustroad_workspace::extract::RcProfile;
use rustroad_workspace::pdk::PhysicalBundle;
use rustroad_workspace::routing::RoutingConfig;
use rustroad_workspace::routing::RoutingState;
use ruststa::engine::incr::{SessionNodeKey, physical::NetPatch};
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
    stack: Stack,
    explicit: Option<WireRates>,
}

impl WireModel {
    pub fn new(
        bundle: &PhysicalBundle,
        path: Option<&Path>,
        explicit: Option<WireRates>,
        nominal_layers: &BTreeMap<String, LefLayerRc>,
        routing: Option<&RoutingConfig>,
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
        let mut links = Vec::new();
        let mut coupled = BTreeMap::new();
        if let Some(p) = profile {
            let calibration = p.calibration();
            for l in &p.layers {
                if let Some(context) = l.contexts.iter().find(|c| c.over == 0 && c.under.is_none())
                    && let Some(&[_, coupling, ground]) = context.rows.first()
                {
                    // A long shared trunk can parallel two occupied tracks.
                    // Guard one opposite transition and one quiet neighbor.
                    // A calibration that folds coupling into ground at one
                    // spare track cannot predict the aggressor swing there.
                    // On electrically crowded nets bound it by the measured
                    // two-sided capacitance at minimum spacing.
                    let folded = spare_track(&context.rows).is_some_and(|r| r[1] == 0.);
                    let adjacent = if folded { 2. * (coupling + ground) } else { 0. };
                    coupled.insert(l.name.clone(), (3. * coupling + 2. * ground, adjacent));
                }
            }
            for c in p.cuts {
                // The via-geometry loop below sums one conductance per cut.
                let ohm = calibration
                    .via_ohm(c.resistance_ohm_per_cut, c.lef_resistance_ohm_nominal, 1)
                    .ok_or_else(|| Error::Invalid("invalid cut resistance in RC profile".into()))?;
                links.push((c.lower, c.upper, ohm / 1000.));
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
        let mut stack = Stack::new(
            bundle,
            routing,
            &layers,
            &via_rates,
            &links,
            explicit.is_some(),
        );
        let mut axis = [axis[0].or(axis[1]), axis[1].or(axis[0])]
            .map(|r| r.map(|(_, rates)| rates).or(explicit).unwrap_or(nominal));
        for (i, rate) in axis.iter_mut().enumerate() {
            if let Some(r) = stack.rates[i] {
                *rate = r;
                if let Some(name) = stack
                    .ids
                    .iter()
                    .find_map(|(name, &id)| (id == stack.axes[i]).then_some(name))
                    && let Some(&(ceiling, adjacent)) = coupled.get(name)
                {
                    // Average track occupancy from routed C / estimated tree
                    // length. Leave extracted and user-specified rates intact.
                    rate.pf_per_um *= 0.91;
                    stack.trunk[i] = ceiling;
                    stack.adjacent[i] = adjacent.max(rate.pf_per_um);
                }
            }
        }
        Ok(Self {
            stack,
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

    fn estimate(&self, a: [i64; 2], b: [i64; 2], from: usize, to: usize, detour: f64) -> [f64; 2] {
        let [rx, cx] = self.axis[0].edge(a[0].abs_diff(b[0]) as f64 / self.units * detour);
        let [ry, cy] = self.axis[1].edge(a[1].abs_diff(b[1]) as f64 / self.units * detour);
        let [h, v] = self.stack.axes;
        let r = |a, b| self.stack.between(a, b);
        let via = match (a[0] != b[0], a[1] != b[1]) {
            (true, true) => r(h, v) + (r(from, h) + r(v, to)).min(r(from, v) + r(h, to)),
            (true, false) => r(from, h) + r(h, to),
            (false, true) => r(from, v) + r(v, to),
            _ => r(from, to),
        };
        [rx + ry + via, cx + cy]
    }
}

/// Access resistance is a shortest path through the cut graph, in kOhm.
/// Profile links describe a single cut. Without those, use the actual LEF
/// via geometry (parallel cuts) rather than guessing from the layer name.
#[derive(Default)]
struct Stack {
    ids: BTreeMap<String, usize>,
    path: Vec<Vec<f64>>,
    axes: [usize; 2],
    trunk: [f64; 2],
    adjacent: [f64; 2],
    rates: [Option<WireRates>; 2],
    access: usize,
    io: usize,
}
impl Stack {
    fn new(
        bundle: &PhysicalBundle,
        routing: Option<&RoutingConfig>,
        rates: &BTreeMap<String, WireRates>,
        vias: &BTreeMap<String, f64>,
        links: &[(String, String, f64)],
        explicit: bool,
    ) -> Self {
        if explicit || rates.is_empty() {
            return Self::default();
        }
        let layers: Vec<_> = bundle
            .technology
            .layers
            .iter()
            .filter(|l| rates.contains_key(&l.name))
            .collect();
        let ids: BTreeMap<_, _> = layers
            .iter()
            .enumerate()
            .map(|(i, l)| (l.name.clone(), i))
            .collect();
        let mut path = vec![vec![f64::INFINITY; layers.len()]; layers.len()];
        for (i, row) in path.iter_mut().enumerate() {
            row[i] = 0.;
        }
        let mut connect = |a: usize, b: usize, r: f64| {
            if r.is_finite() && r >= 0. {
                path[a][b] = path[a][b].min(r);
                path[b][a] = path[a][b];
            }
        };
        for (lo, hi, r) in links {
            if let (Some(&a), Some(&b)) = (ids.get(lo), ids.get(hi)) {
                connect(a, b, *r);
            }
        }
        for via in &bundle.technology.vias {
            let Some(&r) = vias.get(&via.name) else {
                continue;
            };
            let mut lands = via.geometries.iter().filter_map(|s| match s {
                LefGeometry::Rect { layer, .. } | LefGeometry::Polygon { layer, .. } => {
                    ids.get(layer).copied()
                }
            });
            if let Some(a) = lands.next()
                && let Some(b) = lands.find(|&i| i != a)
                && !links.iter().any(|(x, y, _)| {
                    (x == &layers[a].name && y == &layers[b].name)
                        || (x == &layers[b].name && y == &layers[a].name)
                })
            {
                connect(a, b, r);
            }
        }
        for k in 0..path.len() {
            for i in 0..path.len() {
                for j in 0..path.len() {
                    path[i][j] = path[i][j].min(path[i][k] + path[k][j]);
                }
            }
        }
        let access = routing
            .and_then(|cfg| ids.get(&cfg.access_layer))
            .copied()
            .unwrap_or(0);
        let io = bundle
            .config
            .as_ref()
            .and_then(|cfg| ids.get(&cfg.io_layer))
            .copied()
            .unwrap_or(access);
        let mut axes = [access; 2];
        let mut axis_rates = [None; 2];
        // Prefer the first legal horizontal and vertical signal layers at
        // or above the configured access layer. LEF routing layers are not
        // necessarily stored in vertical order. Router policies are.
        let mut set = |i: usize| {
            let layer = &layers[i];
            let j = usize::from(layer.direction.as_deref() == Some("VERTICAL"));
            if axis_rates[j].is_none() {
                axes[j] = i;
                axis_rates[j] = Some(rates[&layer.name]);
            }
        };
        if let Some(cfg) = routing {
            for policy in cfg.layers.iter().skip_while(|l| l.name != cfg.access_layer) {
                if let Some(&i) = ids.get(&policy.name) {
                    set(i);
                }
            }
        } else {
            for i in 0..layers.len() {
                set(i);
            }
        }
        Self {
            ids,
            path,
            axes,
            trunk: [0.; 2],
            adjacent: [0.; 2],
            access,
            io,
            rates: axis_rates,
        }
    }

    fn between(&self, a: usize, b: usize) -> f64 {
        if a == b || self.path.is_empty() {
            return 0.;
        }
        let r = self.path[a][b];
        if r.is_finite() { r } else { 0. }
    }
    fn pin(&self, model: &Model<'_>, master: &str, name: &str) -> usize {
        if self.ids.is_empty() {
            return self.access;
        }
        model
            .masters
            .get(master)
            .and_then(|m| m.pins.iter().find(|p| p.name == name))
            .into_iter()
            .flat_map(|p| p.ports.iter().flatten())
            .filter_map(|s| match s {
                Geometry::Rect { layer, .. } | Geometry::Polygon { layer, .. } => {
                    self.ids.get(layer).copied()
                }
            })
            .min_by(|&a, &b| {
                self.between(a, self.access)
                    .total_cmp(&self.between(b, self.access))
            })
            .unwrap_or(self.access)
    }
}

/// Each row is [spacing, coupling per side, ground per side] in um and pF/um.
/// Use a fixed mixture of adjacent and one-spare-track neighbors. Some
/// calibrations already fold weak coupling into ground (zero in column 1).
fn spare_track(rows: &[[f64; 3]]) -> Option<&[f64; 3]> {
    let first = rows.first()?;
    rows.iter().min_by(|a, b| {
        let delta = |r: &[f64; 3]| (r[0] - 2.0 * first[0]).abs();
        delta(a).total_cmp(&delta(b))
    })
}

fn signal_cap(rows: &[[f64; 3]]) -> Option<f64> {
    let first = rows.first()?;
    let typical = spare_track(rows)?;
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
    layer: usize,
    key: SessionNodeKey,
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
    crowded: bool,
}

impl Terminals {
    fn new(
        model: &Model<'_>,
        nl: &GateNetlist,
        net: NetId,
        legal: &impl crate::legalize::Coordinates,
        change: Option<(&str, PlacementEdit)>,
        rates: &WireModel,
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
                layer: rates.stack.io,
                key: SessionNodeKey::PortBit(p.bit),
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
        let mut crowded = false;
        for &pin in &n.pins {
            let info = pin_info(nl, pin);
            outputs += usize::from(info.direction != PinDir::Input);
            inouts += usize::from(info.direction == PinDir::Inout);
            // The fanout-of-four rule assumes an inverter driver. For a
            // multi-input stack driving more than four loads, guard against
            // two adjacent occupied tracks instead of assuming mean spacing.
            if info.direction == PinDir::Output && n.pins.len() > 5 {
                crowded = nl
                    .instance(nl.pin(pin)?.inst)?
                    .connected
                    .iter()
                    .filter(|&&p| pin_info(nl, p).direction == PinDir::Input)
                    .take(3)
                    .count()
                    == 3;
            }
            let first = spef_segment(&names::unescape(info.instance));
            let last = spef_segment(info.pin);
            pins.push(Terminal {
                layer: rates.stack.pin(model, info.cell, info.pin),
                key: SessionNodeKey::Pin(pin),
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
        Ok(Some(Self {
            net: name,
            pins,
            crowded,
        }))
    }

    fn estimated(self, rates: &WireModel) -> Net {
        let fallback = self.pins.iter().find_map(|p| p.at).unwrap_or([0, 0]);
        let mut at: Vec<_> = self.pins.iter().map(|p| p.at.unwrap_or(fallback)).collect();
        let mut layers: Vec<_> = self.pins.iter().map(|p| p.layer).collect();
        let crowded = self.crowded
            && rates
                .stack
                .adjacent
                .iter()
                .zip(rates.axis)
                .any(|(&guard, rate)| guard > rate.pf_per_um);
        let mut net = Network::new(self);
        let median = [
            median(at.iter().map(|p| p[0])),
            median(at.iter().map(|p| p[1])),
        ];
        let (mut total, mut edges) = mst(&at);
        if at.len() > 2 && !at.contains(&median) {
            at.push(median);
            let (alternative, tree) = mst(&at);
            if alternative < total {
                net.node();
                layers.push(rates.stack.access);
                edges = tree;
                total = alternative;
            }
        }
        // The measured ratio of routed to rectilinear tree length is
        // 1.030..1.038 for branched nets. Two-pin routes are near unity.
        let detour = if rates.explicit.is_none() && layers.len() > 2 {
            1.03
        } else {
            1.
        };
        let mut degree = vec![0; layers.len()];
        for &(a, b) in &edges {
            degree[a] += 1;
            degree[b] += 1;
        }
        let mut nodes: Vec<_> = (0..layers.len()).collect();
        for (i, layer) in layers.iter_mut().enumerate() {
            // A branch shares one via to the physical terminal. Keep the
            // access stub explicit so its R loads the right capacitance.
            let r = rates.stack.between(*layer, rates.stack.access);
            if degree[i] > 1 && r > 0. {
                nodes[i] = net.node();
                net.edge(i, nodes[i], [r, 0.]);
                *layer = rates.stack.access;
            }
        }
        for (a, b) in edges {
            let mut rc = rates.estimate(at[a], at[b], layers[a], layers[b], detour);
            // On a dominant shared edge guard the switching neighbor as
            // well. Other branches normally retain the mean capacitance.
            let dominant = degree[a] > 1 && degree[b] > 1 && distance(at[a], at[b]) > total / 2;
            if dominant || crowded {
                let bound = if dominant {
                    rates.stack.trunk
                } else {
                    rates.stack.adjacent
                };
                let cap = [0, 1]
                    .into_iter()
                    .map(|j| bound[j] * at[a][j].abs_diff(at[b][j]) as f64)
                    .sum::<f64>()
                    * detour
                    / rates.units;
                rc[1] = rc[1].max(cap);
            }
            net.edge(nodes[a], nodes[b], rc);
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
            crowded: terminals.crowded,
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
    immutable_routes: bool,
}

impl RcTable {
    /// Collapse each live bounding box into a star with equal branches.
    /// The sum of the pi capacitances is the entire HPWL load, independent
    /// of terminal order. Timing IDs remain stable across both samples.
    pub fn placement(
        model: &Model<'_>,
        nl: &GateNetlist,
        rates: &WireModel,
        ids: &[Option<NetId>],
    ) -> Result<Self> {
        struct NoPositions;
        impl crate::legalize::Coordinates for NoPositions {
            fn position(
                &self,
                _: &str,
            ) -> Option<(rustroad_core::Placed, rustroad_core::Orientation)> {
                None
            }
        }
        let mut table = Self::empty(nl);
        for id in ids.iter().copied().flatten() {
            let Some(terms) = Terminals::new(model, nl, id, &NoPositions, None, rates)? else {
                continue;
            };
            let count = terms.pins.len();
            if count < 2 {
                continue;
            }
            let mut network = Network::new(terms);
            let root = network.node();
            for i in 0..count {
                network.edge(root, i, [0., 0.]);
            }
            let net = network.finish();
            table.source.node_count += net.nodes.len();
            table.source.element_count += net.resistors.len();
            table.lookup.insert(id, table.source.nets.len());
            table.source.nets.push(net);
        }
        Ok(table)
    }

    pub fn set_spans(&mut self, rates: &WireModel, ids: &[Option<NetId>], spans: &[[i64; 2]]) {
        for (id, &[x, y]) in ids.iter().zip(spans) {
            let Some(&k) = id.as_ref().and_then(|id| self.lookup.get(id)) else {
                continue;
            };
            let net = &mut self.source.nets[k];
            let [rx, cx] = rates.axis[0].edge(x as f64 / rates.units);
            let [ry, cy] = rates.axis[1].edge(y as f64 / rates.units);
            let n = net.resistors.len() as f64;
            net.total_cap_pf = cx + cy;
            net.nodes.caps_mut().fill(net.total_cap_pf / (2. * n));
            *net.nodes.caps_mut().last_mut().unwrap() = net.total_cap_pf / 2.;
            for r in &mut net.resistors {
                r.kohm = (rx + ry) / n;
            }
        }
    }

    fn empty(nl: &GateNetlist) -> Self {
        Self {
            source: Spef {
                design: nl.name().to_owned(),
                divider: '/',
                delimiter: ':',
                bus_delimiter: ('[', ']'),
                nets: Vec::new(),
                coupling_records: 0,
                metadata_records: 0,
                node_count: 0,
                element_count: 0,
            },
            lookup: BTreeMap::new(),
            routed_nets: 0,
            immutable_routes: false,
        }
    }
    pub fn new(
        model: &Model<'_>,
        nl: &GateNetlist,
        legal: &impl crate::legalize::Coordinates,
        phase: Phase,
        rates: &WireModel,
    ) -> Result<Self> {
        let Self {
            mut source,
            mut lookup,
            mut routed_nets,
            ..
        } = Self::empty(nl);
        if rates.zero() {
            return Ok(Self {
                source,
                lookup,
                routed_nets,
                immutable_routes: false,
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
        // Independent reductions, published in netlist order. Bound the
        // working set and preserve the first failing net in that order.
        let ids: Vec<_> = nl.nets().map(|(id, _)| id).collect();
        for chunk in ids.chunks(8192) {
            let nets: Vec<_> = chunk
                .par_iter()
                .with_min_len(32)
                .map(|&id| {
                    let Some(terms) = Terminals::new(model, nl, id, legal, None, rates)? else {
                        return Ok::<_, Error>(None);
                    };
                    let routed = paths
                        .get(&id)
                        .zip(route)
                        .and_then(|(p, r)| p.network(&terms, r, rates));
                    if phase == Phase::PostRoute && routed.is_none() {
                        return Err(Error::Invalid(format!(
                            "no complete extracted route for {}",
                            terms.net
                        )));
                    }
                    Ok(Some((
                        routed.is_some(),
                        routed.unwrap_or_else(|| terms.estimated(rates)),
                    )))
                })
                .collect();
            for (&id, net) in chunk.iter().zip(nets) {
                if let Some((routed, rc)) = net? {
                    routed_nets += usize::from(routed);
                    lookup.insert(id, source.nets.len());
                    source.node_count += rc.nodes.len();
                    source.element_count += rc.resistors.len();
                    source.nets.push(rc);
                }
            }
        }
        Ok(Self {
            source,
            lookup,
            routed_nets,
            immutable_routes: phase == Phase::PostRoute,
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

    pub fn replace<'a>(
        &'a mut self,
        model: &Model<'_>,
        nl: &GateNetlist,
        legal: &Legalizer,
        change: Option<(&str, PlacementEdit)>,
        rates: &WireModel,
        touched: &BTreeSet<NetId>,
    ) -> Result<(crate::session::RcUndo, Vec<NetPatch<'a>>)> {
        // The post-route planner has no topology or movement operations.
        // Rebind pin capacitances without replacing any extracted RC by HPWL.
        if self.immutable_routes {
            let mut bindings = Vec::new();
            for &id in touched {
                let Some(terms) = Terminals::new(model, nl, id, legal, None, rates)? else {
                    continue;
                };
                let k = self
                    .lookup
                    .get(&id)
                    .ok_or_else(|| Error::Invalid("unextracted ECO net".into()))?;
                bindings.push(NetPatch {
                    id,
                    terminals: terms.pins.iter().map(|p| p.key).collect(),
                    net: &self.source.nets[*k],
                });
            }
            return Ok((Vec::new(), bindings));
        }
        let mut nets = Vec::new();
        let mut keys = Vec::new();
        if !rates.zero() {
            let estimate = |&id: &NetId| -> Result<_> {
                Ok(
                    Terminals::new(model, nl, id, legal, change, rates)?.map(|terms| {
                        let terminals = terms.pins.iter().map(|p| p.key).collect();
                        ((id, terminals), (id, terms.estimated(rates)))
                    }),
                )
            };
            let mut add = |pair: Option<(_, _)>| {
                if let Some((key, net)) = pair {
                    keys.push(key);
                    nets.push(net);
                }
            };
            if touched.len() >= 64 && rayon::current_num_threads() > 1 {
                let ordered: Vec<_> = touched.iter().copied().collect();
                for item in ordered
                    .par_iter()
                    .with_min_len(8)
                    .map(estimate)
                    .collect::<Vec<_>>()
                {
                    add(item?);
                }
            } else {
                for id in touched {
                    add(estimate(id)?);
                }
            }
        }
        let undo = self.patch(nets);
        let bindings = keys
            .into_iter()
            .map(|(id, terminals)| NetPatch {
                id,
                terminals,
                net: &self.source.nets[self.lookup[&id]],
            })
            .collect();
        Ok((undo, bindings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn estimated_access_and_turns_pay_each_cut_once() {
        let rate = WireRates {
            ohm_per_um: 1.,
            pf_per_um: 0.0002,
        };
        let model = WireModel {
            units: 1000.,
            axis: [rate; 2],
            explicit: None,
            layers: BTreeMap::new(),
            cuts: BTreeMap::new(),
            stack: Stack {
                path: vec![
                    vec![0., 0.009, 0.013],
                    vec![0.009, 0., 0.004],
                    vec![0.013, 0.004, 0.],
                ],
                access: 1,
                axes: [1, 2],
                ..Stack::default()
            },
        };
        let [r, c] = model.estimate([0, 0], [1000, 2000], 0, 0, 1.03);
        assert!((r - (0.00309 + 2. * (0.009 + 0.004))).abs() < 1e-14);
        assert!((c - 0.000618).abs() < 1e-14);
        let horizontal = model.estimate([0, 0], [1000, 0], 1, 1, 1.);
        assert_eq!(horizontal, [0.001, 0.0002]);
        let vertical = model.estimate([0, 0], [0, 2000], 0, 1, 1.);
        assert!((vertical[0] - 0.019).abs() < 1e-14);
        assert_eq!(model.estimate([0, 0], [0, 0], 0, 1, 1.), [0.009, 0.]);
    }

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
