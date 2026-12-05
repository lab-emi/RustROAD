// SPDX-License-Identifier: Apache-2.0
//! Exact DBU PDN geometry, attachment, and source reachability.

mod geometry;
mod workspace;

use crate::tech::IrTech;
use crate::{
    IrError, IrLimits, Result, check_limit, check_name, invalid, nonnegative, positive, read_json,
};
use geometry::{
    Edge, Run, Site, SpatialIndex, Splits, center, clamp, distance, intersection, point_bounds,
    union, valid_box,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub use workspace::extract_workspace_pdn;

pub type Point = [i64; 2];
pub type Bounds = [i64; 4];
pub const MESH_SCHEMA: &str = "rustroad.pdn-mesh.v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentSpec {
    pub layer: String,
    pub start: Point,
    pub end: Point,
    #[serde(alias = "width")]
    pub width_dbu: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetalRect {
    pub layer: String,
    pub bbox_dbu: Bounds,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ViaSpec {
    pub at_dbu: Point,
    pub lower: String,
    pub upper: String,
    pub cut: String,
    pub cuts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox_dbu: Option<Bounds>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PadSpec {
    pub at_dbu: Point,
    pub layer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_v: Option<f64>,
    #[serde(default)]
    pub r_pkg_ohm: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PinTap {
    pub layer: String,
    pub at_dbu: Point,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox_dbu: Option<Bounds>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyPinSpec {
    pub name: String,
    #[serde(default)]
    pub taps: Vec<PinTap>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceSpec {
    pub name: String,
    pub bbox_dbu: Bounds,
    #[serde(default)]
    pub pins: Vec<SupplyPinSpec>,
    #[serde(default)]
    pub is_macro: bool,
    #[serde(default)]
    pub is_decap: bool,
    #[serde(default, alias = "C_decap", skip_serializing_if = "Option::is_none")]
    pub decap_f: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshSpec {
    pub schema: String,
    #[serde(default = "default_net")]
    pub net: String,
    #[serde(default)]
    pub is_ground: bool,
    pub dbu_per_micron: u32,
    #[serde(default)]
    pub segments: Vec<SegmentSpec>,
    #[serde(default)]
    pub rectangles: Vec<MetalRect>,
    #[serde(default)]
    pub vias: Vec<ViaSpec>,
    #[serde(default)]
    pub pads: Vec<PadSpec>,
    #[serde(default)]
    pub instances: Vec<InstanceSpec>,
}

fn default_net() -> String {
    "VDD".into()
}

impl MeshSpec {
    pub fn read(path: &Path, limits: &IrLimits) -> Result<Self> {
        let spec: Self = read_json(path, limits)?;
        spec.validate(limits)?;
        Ok(spec)
    }

    fn validate(&self, limits: &IrLimits) -> Result<()> {
        if self.schema != MESH_SCHEMA || self.dbu_per_micron == 0 {
            return Err(invalid("invalid PDN mesh schema or DBU per micron"));
        }
        check_name(&self.net, limits)?;
        check_limit(
            self.segments.len().saturating_add(self.rectangles.len()),
            limits.max_shapes,
            "PDN metal shapes",
        )?;
        check_limit(self.vias.len(), limits.max_vias, "PDN via arrays")?;
        check_limit(self.pads.len(), limits.max_pads, "PDN pads")?;
        check_limit(self.instances.len(), limits.max_instances, "PDN instances")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GridViolation {
    pub code: &'static str,
    pub at_dbu: Point,
    pub bbox_dbu: Bounds,
    pub layer: Option<String>,
    pub instance: Option<String>,
    pub pin: Option<String>,
    pub node_count: Option<usize>,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PowerGridViolations {
    pub items: Vec<GridViolation>,
}

impl PowerGridViolations {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn require_connected(&self) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        let first = &self.items[0];
        Err(IrError::new(
            "PDN_DISCONNECTED",
            format!(
                "{} grid violation(s), first {} at {:?}: {}",
                self.items.len(),
                first.code,
                first.at_dbu,
                first.message
            ),
        ))
    }
}

impl GridViolation {
    fn new(
        code: &'static str,
        at_dbu: Point,
        layer: Option<&str>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            at_dbu,
            bbox_dbu: overlay_point_bounds(at_dbu),
            layer: layer.map(str::to_owned),
            instance: None,
            pin: None,
            node_count: None,
            message: message.into(),
        }
    }
}

pub(crate) fn overlay_point_bounds([x, y]: Point) -> Bounds {
    let axis = |c: i64| {
        if c == i64::MAX {
            [c - 1, c]
        } else {
            [c, c + 1]
        }
    };
    let [x0, x1] = axis(x);
    let [y0, y1] = axis(y);
    [x0, y0, x1, y1]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Node {
    pub layer: usize,
    pub at_dbu: Point,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchKind {
    Metal { layer: usize, width_dbu: i64 },
    Via { rule: usize, cuts: u32 },
}

#[derive(Clone, Copy, Debug)]
pub struct Branch {
    pub nodes: [usize; 2],
    pub resistance_ohm: f64,
    pub bbox_dbu: Bounds,
    pub kind: BranchKind,
}

#[derive(Clone, Copy, Debug)]
pub struct VoltageSource {
    pub node: usize,
    pub voltage_v: Option<f64>,
    pub r_pkg_ohm: f64,
}

#[derive(Clone, Debug)]
pub struct Instance {
    pub name: String,
    pub bbox_dbu: Bounds,
    pub nodes: Vec<usize>,
    pub is_decap: bool,
    pub decap_f: Option<f64>,
}

#[derive(Debug)]
pub struct PdnMesh {
    pub(crate) net: String,
    pub(crate) is_ground: bool,
    pub(crate) dbu_per_micron: u32,
    pub(crate) layers: Vec<String>,
    pub(crate) via_rules: Vec<String>,
    pub(crate) nodes: Vec<Node>,
    pub(crate) branches: Vec<Branch>,
    pub(crate) pads: Vec<VoltageSource>,
    pub(crate) instances: Vec<Instance>,
    pub(crate) violations: PowerGridViolations,
}

impl PdnMesh {
    pub fn net(&self) -> &str {
        &self.net
    }
    pub fn is_ground(&self) -> bool {
        self.is_ground
    }
    pub fn dbu_per_micron(&self) -> u32 {
        self.dbu_per_micron
    }
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    pub fn layer_name(&self, layer: usize) -> &str {
        &self.layers[layer]
    }
    pub fn via_rule_name(&self, rule: usize) -> &str {
        &self.via_rules[rule]
    }
    pub fn branches(&self) -> &[Branch] {
        &self.branches
    }
    pub fn pads(&self) -> &[VoltageSource] {
        &self.pads
    }
    pub fn instances(&self) -> &[Instance] {
        &self.instances
    }
    pub fn power_grid_violations(&self) -> &PowerGridViolations {
        &self.violations
    }
}

struct ViaEdge {
    sites: [Site; 2],
    rule: usize,
    cuts: u32,
    bounds: Bounds,
}

struct PendingInstance<'a> {
    spec: &'a InstanceSpec,
    contacts: Vec<(&'a str, Site, Point)>,
}

struct Attachments<'a> {
    runs: &'a [Run],
    index: SpatialIndex<'a>,
    splits: Splits,
    candidates: Vec<usize>,
    limits: &'a IrLimits,
}

impl Attachments<'_> {
    fn contact(
        &mut self,
        layer: usize,
        xy: Point,
        rect: Bounds,
        keep_anchor: bool,
    ) -> Result<Option<Site>> {
        self.index.query(layer, rect, &mut self.candidates)?;
        let best = self
            .candidates
            .iter()
            .map(|&id| {
                let run = self.runs[id];
                let overlap = intersection(rect, run.bounds).expect("spatial intersection");
                let clipped = clamp(xy, overlap);
                let projected = run.project(clipped);
                let contact = if keep_anchor { clipped } else { projected.xy };
                (
                    (
                        distance(xy, contact),
                        distance(projected.xy, clipped),
                        projected,
                        id,
                    ),
                    contact,
                )
            })
            .min_by_key(|&(key, _)| key);
        let Some(((_, _, projected, id), contact)) = best else {
            return Ok(None);
        };
        let run = self.runs[id];
        if keep_anchor {
            self.splits.anchor(run, contact).map(Some)
        } else {
            self.splits.mark(run, projected)?;
            Ok(Some(projected))
        }
    }

    fn instance<'a>(
        &mut self,
        instance: &'a InstanceSpec,
        layers: &[String],
        violations: &mut Vec<GridViolation>,
    ) -> Result<PendingInstance<'a>> {
        check_name(&instance.name, self.limits)?;
        if !valid_box(instance.bbox_dbu) || instance.decap_f.is_some_and(|c| !nonnegative(c)) {
            return Err(invalid(format!(
                "invalid physical extent or decap for {}",
                instance.name
            )));
        }
        let origin = center(instance.bbox_dbu);
        if instance.pins.is_empty() {
            violations.push(pin_violation(&instance.name, None, origin, None));
        }
        let mut contacts = Vec::new();
        let mut pin_names = BTreeSet::new();
        for pin in &instance.pins {
            check_name(&pin.name, self.limits)?;
            if !pin_names.insert(&pin.name) {
                return Err(invalid(format!(
                    "duplicate pin {}.{}",
                    instance.name, pin.name
                )));
            }
            let mut candidates = Vec::new();
            for tap in &pin.taps {
                let layer = named(layers, &tap.layer, "pin metal layer")?;
                let rect = tap.bbox_dbu.unwrap_or_else(|| point_bounds(tap.at_dbu));
                if tap
                    .bbox_dbu
                    .is_some_and(|r| !valid_box(r) || clamp(tap.at_dbu, r) != tap.at_dbu)
                {
                    return Err(invalid(format!(
                        "invalid tap rectangle on {}.{}",
                        instance.name, pin.name
                    )));
                }
                if let Some(site) = self.contact(layer, tap.at_dbu, rect, instance.is_macro)? {
                    candidates.push((pin.name.as_str(), site, tap.at_dbu));
                } else if instance.is_macro {
                    violations.push(pin_violation(
                        &instance.name,
                        Some(&pin.name),
                        tap.at_dbu,
                        Some(&tap.layer),
                    ));
                }
            }
            if candidates.is_empty() && (!instance.is_macro || pin.taps.is_empty()) {
                let first = pin.taps.first();
                violations.push(pin_violation(
                    &instance.name,
                    Some(&pin.name),
                    first.map_or(origin, |tap| tap.at_dbu),
                    first.map(|tap| tap.layer.as_str()),
                ));
            }
            if instance.is_macro {
                contacts.extend(candidates);
            } else if let Some(best) = candidates
                .into_iter()
                .min_by_key(|(_, site, at)| (distance(origin, site.xy), *site, *at))
            {
                contacts.push(best);
            }
        }
        Ok(PendingInstance {
            spec: instance,
            contacts,
        })
    }
}

fn pin_violation(name: &str, pin: Option<&str>, at: Point, layer: Option<&str>) -> GridViolation {
    let mut issue = GridViolation::new(
        "UNREACHABLE_SUPPLY_PIN",
        at,
        layer,
        "instance supply pin has no conductive path to a voltage source",
    );
    issue.instance = Some(name.into());
    issue.pin = pin.map(str::to_owned);
    issue
}

fn named(names: &[String], name: &str, what: &str) -> Result<usize> {
    names
        .binary_search_by(|entry| entry.as_str().cmp(name))
        .map_err(|_| invalid(format!("unknown {what} {name}")))
}

/// Build a canonical resistor network and report every source-free component
/// and supply pin. A source override replaces the embedded or workspace pads.
pub fn extract_mesh(
    spec: &MeshSpec,
    tech: &IrTech,
    source_override: Option<&[PadSpec]>,
    limits: &IrLimits,
) -> Result<PdnMesh> {
    spec.validate(limits)?;
    tech.validate(limits)?;
    let layers: Vec<_> = tech.layers.keys().cloned().collect();
    let via_rules: Vec<_> = tech.vias.keys().cloned().collect();
    let mut runs = Vec::with_capacity(spec.segments.len() + spec.rectangles.len());
    for wire in &spec.segments {
        let layer = named(&layers, &wire.layer, "metal layer")?;
        runs.push(Run::wire(layer, wire.start, wire.end, wire.width_dbu)?);
    }
    for rect in &spec.rectangles {
        let layer = named(&layers, &rect.layer, "metal layer")?;
        runs.push(Run::rectangle(layer, rect.bbox_dbu)?);
    }
    runs.sort_unstable();
    runs.dedup();
    let mut find = Attachments {
        runs: &runs,
        index: SpatialIndex::new(&runs, layers.len(), limits.max_geometry_work)?,
        splits: Splits::new(limits.max_geometry_work, limits.max_branches),
        candidates: Vec::new(),
        limits,
    };
    for (id, &run) in runs.iter().enumerate() {
        find.splits.add_run(run)?;
        find.index
            .query(run.track.layer, run.bounds, &mut find.candidates)?;
        for &other in find.candidates.iter().filter(|&&other| other > id) {
            find.splits.join(run, runs[other])?;
        }
    }

    let mut violations = Vec::new();
    let mut vias = Vec::with_capacity(spec.vias.len());
    let mut unique_vias = BTreeMap::new();
    for via in &spec.vias {
        let a = named(&layers, &via.lower, "via metal layer")?;
        let b = named(&layers, &via.upper, "via metal layer")?;
        let rule = named(&via_rules, &via.cut, "via cut rule")?;
        if a == b || via.cuts == 0 || via.bbox_dbu.is_some_and(|r| !valid_box(r)) {
            return Err(invalid(format!(
                "invalid via {} at {:?}",
                via.cut, via.at_dbu
            )));
        }
        if tech.vias[&via.cut]
            .layers
            .as_ref()
            .is_some_and(|[lower, upper]| {
                !((lower == &via.lower && upper == &via.upper)
                    || (lower == &via.upper && upper == &via.lower))
            })
        {
            return Err(invalid(format!(
                "via rule {} cannot connect {} to {} at {:?}",
                via.cut, via.lower, via.upper, via.at_dbu
            )));
        }
        let bounds = via
            .bbox_dbu
            .unwrap_or_else(|| overlay_point_bounds(via.at_dbu));
        let unique = (a.min(b), a.max(b), via.at_dbu, rule);
        if unique_vias
            .insert(unique, (via.cuts, bounds))
            .is_some_and(|existing| existing != (via.cuts, bounds))
        {
            return Err(invalid(format!(
                "conflicting via arrays at {:?}",
                via.at_dbu
            )));
        }
    }
    for ((a, b, xy, rule), (cuts, bounds)) in unique_vias {
        let mut lands = [None; 2];
        for (i, layer) in [a, b].into_iter().enumerate() {
            lands[i] = find.contact(layer, xy, point_bounds(xy), true)?;
            if lands[i].is_none() {
                let mut violation = GridViolation::new(
                    "MISSING_VIA_LANDING",
                    xy,
                    Some(&layers[layer]),
                    format!("{} has no landing metal", via_rules[rule]),
                );
                violation.bbox_dbu = union(violation.bbox_dbu, bounds);
                violations.push(violation);
            }
        }
        if let [Some(a), Some(b)] = lands {
            vias.push(ViaEdge {
                sites: [a, b],
                rule,
                cuts,
                bounds,
            });
        }
    }

    let source_specs = source_override.unwrap_or(&spec.pads);
    check_limit(source_specs.len(), limits.max_pads, "voltage sources")?;
    let mut pads = Vec::with_capacity(source_specs.len());
    for pad in source_specs {
        let layer = named(&layers, &pad.layer, "pad metal layer")?;
        if !nonnegative(pad.r_pkg_ohm) || pad.voltage_v.is_some_and(|v| !v.is_finite()) {
            return Err(invalid(format!("invalid source at {:?}", pad.at_dbu)));
        }
        if let Some(site) = find.contact(layer, pad.at_dbu, point_bounds(pad.at_dbu), true)? {
            pads.push((site, pad));
        } else {
            violations.push(GridViolation::new(
                "UNREACHABLE_VOLTAGE_SOURCE",
                pad.at_dbu,
                Some(&pad.layer),
                "voltage source has no landing metal",
            ));
        }
    }
    pads.sort_by(|(a, x), (b, y)| {
        a.cmp(b)
            .then_with(|| x.r_pkg_ohm.total_cmp(&y.r_pkg_ohm))
            .then_with(|| match (x.voltage_v, y.voltage_v) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                _ => x.voltage_v.is_some().cmp(&y.voltage_v.is_some()),
            })
    });

    let mut specs: Vec<_> = spec.instances.iter().collect();
    specs.sort_unstable_by_key(|inst| inst.name.as_str());
    if specs.windows(2).any(|p| p[0].name == p[1].name) {
        return Err(invalid("duplicate instance name in mesh"));
    }
    let pending = specs
        .into_iter()
        .map(|instance| find.instance(instance, &layers, &mut violations))
        .collect::<Result<Vec<_>>>()?;
    let edges = find.splits.into_edges()?;
    check_limit(
        edges.len().saturating_add(vias.len()),
        limits.max_branches,
        "PDN branches",
    )?;
    let mut sites: Vec<_> = edges
        .iter()
        .flat_map(|edge| edge.sites)
        .chain(vias.iter().flat_map(|via| via.sites))
        .collect();
    sites.sort_unstable();
    sites.dedup();
    check_limit(sites.len(), limits.max_nodes, "PDN nodes")?;
    let site_id = |site: Site| {
        sites
            .binary_search(&site)
            .expect("contact split a metal branch")
    };
    let nodes: Vec<_> = sites
        .iter()
        .map(|site| Node {
            layer: site.layer,
            at_dbu: site.xy,
        })
        .collect();
    let branches = branches(edges, vias, &site_id, &layers, &via_rules, tech)?;
    let pads: Vec<_> = pads
        .into_iter()
        .map(|(site, pad)| VoltageSource {
            node: site_id(site),
            voltage_v: pad.voltage_v,
            r_pkg_ohm: pad.r_pkg_ohm,
        })
        .collect();
    if pads.is_empty() {
        let at = nodes.first().map_or_else(
            || source_specs.first().map_or([0, 0], |pad| pad.at_dbu),
            |node| node.at_dbu,
        );
        violations.push(GridViolation::new(
            "NO_VOLTAGE_SOURCE",
            at,
            None,
            "grid has no attached voltage source",
        ));
    }
    let reachable = check_components(&nodes, &branches, &pads, &layers, &mut violations);
    let instances = pending
        .into_iter()
        .map(|instance| {
            let mut attached = Vec::new();
            for (pin, site, at) in instance.contacts {
                let id = site_id(site);
                if !reachable[id] {
                    violations.push(pin_violation(
                        &instance.spec.name,
                        Some(pin),
                        at,
                        Some(&layers[site.layer]),
                    ));
                }
                attached.push(id);
            }
            attached.sort_unstable();
            attached.dedup();
            Instance {
                name: instance.spec.name.clone(),
                bbox_dbu: instance.spec.bbox_dbu,
                nodes: attached,
                is_decap: instance.spec.is_decap,
                decap_f: instance.spec.decap_f,
            }
        })
        .collect();
    violations.sort_unstable();
    violations.dedup();
    Ok(PdnMesh {
        net: spec.net.clone(),
        dbu_per_micron: spec.dbu_per_micron,
        is_ground: spec.is_ground || matches!(spec.net.as_str(), "VSS" | "GND"),
        layers,
        via_rules,
        nodes,
        branches,
        pads,
        instances,
        violations: PowerGridViolations { items: violations },
    })
}

fn branches(
    edges: Vec<Edge>,
    vias: Vec<ViaEdge>,
    site_id: &impl Fn(Site) -> usize,
    layers: &[String],
    via_rules: &[String],
    tech: &IrTech,
) -> Result<Vec<Branch>> {
    let mut metals: Vec<_> = edges
        .into_iter()
        .map(|edge| (edge, edge.sites.map(site_id)))
        .collect();
    let mut directions = vec![
        0_u8;
        metals
            .iter()
            .flat_map(|(_, ids)| *ids)
            .max()
            .map_or(0, |id| id + 1)
    ];
    for &(edge, [u, v]) in &metals {
        if edge.centerline {
            let axis = u8::from(edge.sites[0].xy[0] == edge.sites[1].xy[0]);
            directions[u] |= 1 << (axis * 2);
            directions[v] |= 2 << (axis * 2);
        }
    }
    let junction = |id: usize| {
        let mask = directions[id];
        mask & 0b0011 != 0 && mask & 0b1100 != 0 && mask != 0b1111
    };
    let mut out = Vec::with_capacity(metals.len() + vias.len());
    for (edge, ids) in metals.drain(..) {
        let [a, b] = edge.sites;
        let rule = &tech.layers[&layers[a.layer]];
        let squares = distance(a.xy, b.xy) as f64 / edge.width as f64;
        let joints = if edge.centerline {
            ids.into_iter().filter(|&id| junction(id)).count()
        } else {
            0
        };
        let factor = rule.corner_squares.unwrap_or(tech.corner_squares);
        let effective = squares - (joints as f64) * (1.0 - factor) * squares.min(1.0) * 0.5;
        let resistance_ohm = rule.r_sheet_ohm_per_sq * effective;
        if !positive(resistance_ohm) || !positive(resistance_ohm.recip()) {
            return Err(invalid(format!(
                "unrepresentable metal resistance at {:?}",
                a.xy
            )));
        }
        out.push(Branch {
            nodes: ids,
            resistance_ohm,
            bbox_dbu: branch_bounds(a.xy, b.xy, edge.width),
            kind: BranchKind::Metal {
                layer: a.layer,
                width_dbu: edge.width,
            },
        });
    }
    for via in vias {
        let resistance_ohm = tech.vias[&via_rules[via.rule]].r_cut_ohm / f64::from(via.cuts);
        if !positive(resistance_ohm) || !positive(resistance_ohm.recip()) {
            return Err(invalid(format!(
                "unrepresentable via resistance at {:?}",
                via.sites[0].xy
            )));
        }
        out.push(Branch {
            nodes: via.sites.map(site_id),
            resistance_ohm,
            bbox_dbu: via.bounds,
            kind: BranchKind::Via {
                rule: via.rule,
                cuts: via.cuts,
            },
        });
    }
    out.sort_by_key(|branch| branch.nodes);
    Ok(out)
}

fn branch_bounds(a: Point, b: Point, width: i64) -> Bounds {
    let span = |axis: usize| {
        let lo = a[axis].min(b[axis]);
        let hi = a[axis].max(b[axis]);
        if a[1 - axis] != b[1 - axis] {
            [
                lo.saturating_sub(width / 2),
                hi.saturating_add(width - width / 2),
            ]
        } else {
            [lo, hi]
        }
    };
    let [x0, x1] = span(0);
    let [y0, y1] = span(1);
    [x0, y0, x1, y1]
}

fn check_components(
    nodes: &[Node],
    branches: &[Branch],
    pads: &[VoltageSource],
    layers: &[String],
    violations: &mut Vec<GridViolation>,
) -> Vec<bool> {
    let mut parent: Vec<_> = (0..nodes.len()).collect();
    let mut size = vec![1; nodes.len()];
    fn root(parent: &mut [usize], mut id: usize) -> usize {
        while parent[id] != id {
            parent[id] = parent[parent[id]];
            id = parent[id];
        }
        id
    }
    for branch in branches {
        let [u, v] = branch.nodes.map(|node| root(&mut parent, node));
        if u != v {
            let (big, small) = if size[u] >= size[v] { (u, v) } else { (v, u) };
            parent[small] = big;
            size[big] += size[small];
        }
    }
    let roots: Vec<_> = (0..nodes.len()).map(|id| root(&mut parent, id)).collect();
    let mut sourced = vec![false; nodes.len()];
    for pad in pads {
        sourced[roots[pad.node]] = true;
    }
    let mut floating: BTreeMap<_, (usize, Bounds)> = BTreeMap::new();
    for (id, node) in nodes.iter().enumerate() {
        let component = roots[id];
        if !sourced[component] {
            floating
                .entry(component)
                .or_insert((id, overlay_point_bounds(node.at_dbu)));
        }
    }
    for branch in branches {
        if let Some((_, bounds)) = floating.get_mut(&roots[branch.nodes[0]]) {
            *bounds = union(*bounds, branch.bbox_dbu);
        }
    }
    for (component, (id, bbox)) in floating {
        let node = nodes[id];
        let mut issue = GridViolation::new(
            "FLOATING_PDN_COMPONENT",
            node.at_dbu,
            Some(&layers[node.layer]),
            "metal island has no path to a voltage source",
        );
        issue.node_count = Some(size[component]);
        issue.bbox_dbu = bbox;
        violations.push(issue);
    }
    roots
        .into_iter()
        .map(|component| sourced[component])
        .collect()
}
