// SPDX-License-Identifier: Apache-2.0

use crate::Result;
use crate::geometry::{
    BoxDbu, COORD_LIMIT, Point, Region, ResourceLimits, Shape, admit, area, charge, expanded,
    intersection, invalid, span,
};
use crate::layout_input::{FlattenOptions, Flattened, Layout, read_json};
use rustroad_formats::gdsmap::GdsLayer;
use rustroad_formats::lef::parse_micron_dbu;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::path::PathBuf;

const SCHEMA: &str = "rustroad.latchup-rules.v1";
const REPORT_BOXES: usize = 32;

#[derive(Clone, Copy, Debug, Default)]
pub enum LatchupPdk {
    #[default]
    IhpSg13g2,
    Sky130a,
    Gf180mcuD,
}

pub struct LatchupRequest {
    pub gds: PathBuf,
    pub rules: Option<PathBuf>,
    pub pdk: LatchupPdk,
    pub top: Option<String>,
    pub exclude_cells: BTreeSet<String>,
    pub max_distance_dbu: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    schema: String,
    #[serde(default)]
    top: Option<String>,
    #[serde(default)]
    boundary_layer: Option<GdsLayer>,
    max_distance_um: Box<RawValue>,
    #[serde(default = "bool_true")]
    implicit_n: bool,
    layers: RuleLayers,
}

fn bool_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Mask {
    One(GdsLayer),
    Many(Vec<GdsLayer>),
}

impl Mask {
    fn layers(&self) -> &[GdsLayer] {
        match self {
            Self::One(l) => std::slice::from_ref(l),
            Self::Many(l) => l,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleLayers {
    active: Mask,
    psd: Mask,
    #[serde(default)]
    nsd: Option<Mask>,
    #[serde(default)]
    nsd_block: Option<Mask>,
    #[serde(default)]
    tie_active: Option<Mask>,
    nwell: Mask,
    #[serde(default)]
    pwell_block: Option<Mask>,
    #[serde(default)]
    pwell_draw: Option<Mask>,
    contact: Mask,
}

impl RuleLayers {
    fn full(&self) -> BTreeSet<GdsLayer> {
        [
            Some(&self.nwell),
            self.pwell_block.as_ref(),
            self.pwell_draw.as_ref(),
        ]
        .into_iter()
        .flatten()
        .flat_map(Mask::layers)
        .copied()
        .collect()
    }

    fn selected(&self) -> BTreeSet<GdsLayer> {
        [
            Some(&self.active),
            Some(&self.psd),
            self.nsd.as_ref(),
            self.nsd_block.as_ref(),
            self.tie_active.as_ref(),
            Some(&self.contact),
        ]
        .into_iter()
        .flatten()
        .flat_map(Mask::layers)
        .copied()
        .collect()
    }
}

impl Rules {
    fn builtin(pdk: LatchupPdk) -> Result<Self> {
        let data = match pdk {
            LatchupPdk::IhpSg13g2 => {
                include_str!("../../../../fixtures/pdk/ihp-latchup-rules.json")
            }
            LatchupPdk::Sky130a => {
                include_str!("../../../../fixtures/pdk/sky130-latchup-rules.json")
            }
            LatchupPdk::Gf180mcuD => {
                include_str!("../../../../fixtures/pdk/gf180-latchup-rules.json")
            }
        };
        Ok(serde_json::from_str(data)?)
    }
}

#[derive(Debug, Serialize)]
pub struct LatchupReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub status: &'static str,
    pub top: String,
    pub dbu_per_micron: u32,
    pub max_distance_dbu: i64,
    pub excluded_cells: BTreeSet<String>,
    pub rules: BTreeMap<&'static str, RuleReport>,
}

#[derive(Debug, Serialize)]
pub struct RuleReport {
    pub status: &'static str,
    pub domains: usize,
    pub target_polygons: usize,
    pub tie_points: usize,
    pub distance: &'static str,
    pub uncertified_count: usize,
    pub uncertified_boxes: Vec<Failure>,
    pub in_well_domains: usize,
    pub in_well_uncertified_count: usize,
    pub in_well_uncertified_boxes: Vec<Failure>,
}

impl RuleReport {
    fn new(in_well: bool) -> Self {
        Self {
            status: "passed",
            domains: 0,
            target_polygons: 0,
            tie_points: 0,
            distance: if in_well {
                "in_well_L1_upper_bound_and_straight_L1"
            } else {
                "straight_L1"
            },
            uncertified_count: 0,
            uncertified_boxes: Vec::new(),
            in_well_domains: 0,
            in_well_uncertified_count: 0,
            in_well_uncertified_boxes: Vec::new(),
        }
    }

    fn fail(&mut self, failure: Failure, in_well: bool) {
        self.status = "unverified";
        let (count, boxes) = if in_well {
            (
                &mut self.in_well_uncertified_count,
                &mut self.in_well_uncertified_boxes,
            )
        } else {
            (&mut self.uncertified_count, &mut self.uncertified_boxes)
        };
        *count += 1;
        if boxes.len() < REPORT_BOXES {
            boxes.push(failure);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Failure {
    #[serde(rename = "box")]
    pub bbox: BoxDbu,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub center: Option<Point>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nearest_l1_distance_dbu_at_least: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<&'static str>,
}

pub fn check_latchup(request: &LatchupRequest, limits: &ResourceLimits) -> Result<LatchupReport> {
    let rules = match &request.rules {
        Some(path) => read_json(path, limits)?,
        None => Rules::builtin(request.pdk)?,
    };
    if rules.schema != SCHEMA {
        return Err(invalid("invalid latch-up rule schema"));
    }
    let full = rules.layers.full();
    let selected = rules.layers.selected();
    if selected.is_empty() || full.is_empty() || !full.is_disjoint(&selected) {
        return Err(invalid(
            "latch-up well layers must be distinct from target and tie layers",
        ));
    }
    let purposes = full
        .union(&selected)
        .copied()
        .chain(rules.boundary_layer)
        .collect::<BTreeSet<_>>();
    admit(purposes.len(), 256, "latch-up layer purposes")?;
    if purposes.iter().any(|&GdsLayer(n, d)| n < 0 || d < 0)
        || rules.layers.active.layers().is_empty()
        || rules.layers.psd.layers().is_empty()
        || rules.layers.nwell.layers().is_empty()
        || rules.layers.contact.layers().is_empty()
        || (!rules.implicit_n
            && rules
                .layers
                .nsd
                .as_ref()
                .is_none_or(|m| m.layers().is_empty()))
    {
        return Err(invalid("invalid or empty latch-up layer purpose"));
    }
    let top = request.top.as_deref().or(rules.top.as_deref());
    let layout = Layout::read(&request.gds, top, &purposes, limits)?;
    let distance = request.max_distance_dbu.map_or_else(
        || {
            parse_micron_dbu(rules.max_distance_um.get(), layout.units)
                .map_err(|e| invalid(e.to_string()))
        },
        Ok,
    )?;
    if !(1..=COORD_LIMIT).contains(&distance) {
        return Err(invalid(
            "latch-up maximum distance is outside the positive DBU range",
        ));
    }
    let flattened = layout.flatten(
        &FlattenOptions {
            exclude: &request.exclude_cells,
            full: &full,
            reject_paths: true,
            ..Default::default()
        },
        limits,
    )?;
    let die = layout.die(rules.boundary_layer)?;
    let l = &rules.layers;
    let active = mask_region(&flattened, Some(&l.active), limits)?;
    let p_dopant = mask_region(&flattened, Some(&l.psd), limits)?;
    let n_dopant = mask_region(&flattened, l.nsd.as_ref(), limits)?;
    let n_block = mask_region(&flattened, l.nsd_block.as_ref(), limits)?;
    let nwell = mask_region(&flattened, Some(&l.nwell), limits)?;
    let pwell_block = mask_region(&flattened, l.pwell_block.as_ref(), limits)?;
    let pwell_draw = mask_region(&flattened, l.pwell_draw.as_ref(), limits)?;
    let contacts = mask_region(&flattened, Some(&l.contact), limits)?;

    let budget = &mut Budget::new(limits);
    let frame = Region::from_rects(&[die], limits)?;
    let pwell = frame
        .subtract(&nwell, limits, &mut budget.work)?
        .subtract(&pwell_block, limits, &mut budget.work)?
        .union(&pwell_draw, limits, &mut budget.work)?;
    let p_active = active.intersect(&p_dopant, limits, &mut budget.work)?;
    let n_active = n_active(
        &active,
        &p_dopant,
        &n_dopant,
        &n_block,
        rules.implicit_n,
        budget,
    )?;
    let (p_ties, n_ties) = if let Some(tap) = &l.tie_active {
        let tap = mask_region(&flattened, Some(tap), limits)?;
        let p = tap.intersect(&p_dopant, limits, &mut budget.work)?;
        let n = self::n_active(
            &tap,
            &p_dopant,
            &n_dopant,
            &n_block,
            rules.implicit_n,
            budget,
        )?;
        (p, n)
    } else {
        (p_active.clone(), n_active.clone())
    };
    let n_ties = contacts.intersect(&n_ties, limits, &mut budget.work)?;
    let p_ties = contacts.intersect(&p_ties, limits, &mut budget.work)?;
    let a = certify_rule(&nwell, &p_active, &n_ties, distance, true, budget)?;
    let b = certify_rule(&pwell, &n_active, &p_ties, distance, false, budget)?;
    let status = if a.status == "passed" && b.status == "passed" {
        "passed"
    } else {
        "unverified"
    };
    Ok(LatchupReport {
        schema: "rusteda.v1",
        command: "check-latchup",
        status,
        top: layout.top_name().into(),
        dbu_per_micron: layout.units,
        max_distance_dbu: distance,
        excluded_cells: request.exclude_cells.clone(),
        rules: BTreeMap::from([("LU.a", a), ("LU.b", b)]),
    })
}

fn mask_region(flat: &Flattened, mask: Option<&Mask>, limits: &ResourceLimits) -> Result<Region> {
    let mut rects = Vec::new();
    for &layer in mask.into_iter().flat_map(Mask::layers) {
        let shapes = flat.layer(layer);
        admit(
            rects.len() + shapes.len(),
            limits.max_region_items,
            "latch-up source region",
        )?;
        for shape in shapes {
            match shape {
                Shape::Rect(b) => rects.push(*b),
                Shape::Polygon(_) => {
                    return Err(invalid("latch-up requires Manhattan source polygons"));
                }
            }
        }
    }
    Region::from_rects(&rects, limits)
}

fn n_active(
    active: &Region,
    psd: &Region,
    nsd: &Region,
    block: &Region,
    implicit: bool,
    budget: &mut Budget<'_>,
) -> Result<Region> {
    let limits = budget.limits;
    let explicit = active.intersect(nsd, limits, &mut budget.work)?;
    if implicit {
        active
            .subtract(psd, limits, &mut budget.work)?
            .subtract(block, limits, &mut budget.work)?
            .union(&explicit, limits, &mut budget.work)
    } else {
        Ok(explicit)
    }
}

struct Budget<'a> {
    limits: &'a ResourceLimits,
    work: usize,
    domains: usize,
    bins: usize,
    anchors: usize,
    boxes: usize,
}

impl<'a> Budget<'a> {
    fn new(limits: &'a ResourceLimits) -> Self {
        Self {
            limits,
            work: 0,
            domains: 0,
            bins: 0,
            anchors: 0,
            boxes: 0,
        }
    }

    fn work(&mut self, amount: usize) -> Result<()> {
        charge(
            &mut self.work,
            amount,
            self.limits.max_work,
            "latch-up geometry or distance checks",
        )
    }

    fn bin(&mut self) -> Result<()> {
        charge(
            &mut self.bins,
            1,
            self.limits.max_bin_entries,
            "latch-up spatial bin entries",
        )
    }

    fn anchor(&mut self) -> Result<()> {
        charge(
            &mut self.anchors,
            1,
            self.limits.max_anchors,
            "latch-up anchors and relays",
        )?;
        self.bin()
    }
}

fn certify_rule(
    domain: &Region,
    target: &Region,
    ties: &Region,
    distance: i64,
    in_well: bool,
    budget: &mut Budget<'_>,
) -> Result<RuleReport> {
    let limits = budget.limits;
    let target = target.intersect(domain, limits, &mut budget.work)?;
    let ties = ties.intersect(domain, limits, &mut budget.work)?;
    let domains = domain.components(false, limits, &mut budget.work)?;
    charge(
        &mut budget.domains,
        domains.len(),
        limits.max_domains,
        "latch-up well domains",
    )?;
    let frames: Vec<_> = domains
        .iter()
        .map(|d| d.bounding_box().expect("nonempty domain"))
        .collect();
    let grid = DomainBins::new(&frames, distance, budget)?;
    let target_groups = grid.partition(&target, budget)?;
    let tie_groups = grid.partition(&ties, budget)?;
    let mut report = RuleReport::new(in_well);
    for (((domain, frame), targets), ties) in domains
        .iter()
        .zip(frames)
        .zip(target_groups)
        .zip(tie_groups)
    {
        if targets.is_empty() {
            continue;
        }
        let targets =
            Region::from_rects(&targets, limits)?.intersect(domain, limits, &mut budget.work)?;
        if targets.is_empty() {
            continue;
        }
        report.domains += 1;
        let ties =
            Region::from_rects(&ties, limits)?.intersect(domain, limits, &mut budget.work)?;
        let anchors = ties.components(true, limits, &mut budget.work)?;
        let points = TiePoints::new(anchors.iter().filter_map(Region::anchor), distance, budget)?;
        report.tie_points += points.count;
        let corridor = if in_well && area(frame) != domain.area() {
            report.in_well_domains += 1;
            Some(WellCorridor::new(domain, frame, &points, budget)?)
        } else {
            None
        };
        let mut known = BTreeSet::new();
        for target in targets.components(true, limits, &mut budget.work)? {
            let frame = target.bounding_box().expect("nonempty target");
            known.insert(frame);
            report.target_polygons += 1;
            if let Some(f) = certify_box(frame, &points, None, budget)? {
                report.fail(f, false);
            } else if let Some(corridor) = &corridor
                && !corridor.clear(frame, distance, budget)?
            {
                for part in target.strips() {
                    if let Some(f) = certify_box(part, &points, Some(corridor), budget)? {
                        report.fail(f, true);
                        break;
                    }
                }
            }
        }
        let mut additional = BTreeSet::new();
        for piece in targets.components(false, limits, &mut budget.work)? {
            if let Some(b) = piece.bounding_box()
                && !known.contains(&b)
            {
                additional.insert(b);
            }
        }
        for b in additional {
            if let Some(f) = certify_box(b, &points, None, budget)? {
                report.fail(f, false);
            }
        }
    }
    if report.target_polygons == 0 || report.tie_points == 0 {
        report.status = "unverified";
    }
    Ok(report)
}

struct DomainBins<'a> {
    frames: &'a [BoxDbu],
    size: i64,
    bins: BTreeMap<Point, Vec<usize>>,
}

impl<'a> DomainBins<'a> {
    fn new(frames: &'a [BoxDbu], size: i64, budget: &mut Budget<'_>) -> Result<Self> {
        let mut index = Self {
            frames,
            size,
            bins: BTreeMap::new(),
        };
        if frames.len() > 1 {
            for (i, &f) in frames.iter().enumerate() {
                for p in index.keys(f) {
                    budget.bin()?;
                    index.bins.entry(p).or_default().push(i);
                }
            }
        }
        Ok(index)
    }

    fn keys(&self, b: BoxDbu) -> impl Iterator<Item = Point> + use<> {
        let [lx, ly, ux, uy] = b.map(|x| x.div_euclid(self.size));
        (lx..=ux).flat_map(move |x| (ly..=uy).map(move |y| [x, y]))
    }

    fn partition(&self, region: &Region, budget: &mut Budget<'_>) -> Result<Vec<Vec<BoxDbu>>> {
        if self.frames.len() == 1 {
            return Ok(vec![region.strips().collect()]);
        }
        let mut result = vec![Vec::new(); self.frames.len()];
        let mut items = 0;
        for rect in region.strips() {
            let mut seen = HashSet::new();
            for key in self.keys(rect) {
                budget.work(1)?;
                for &i in self.bins.get(&key).into_iter().flatten() {
                    budget.work(1)?;
                    if seen.insert(i) && intersection(rect, self.frames[i]).is_some() {
                        charge(
                            &mut items,
                            1,
                            budget.limits.max_region_items,
                            "latch-up partition rectangles",
                        )?;
                        result[i].push(rect);
                    }
                }
            }
        }
        Ok(result)
    }
}

fn l1(a: Point, b: Point) -> i64 {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs()
}

fn bin_key(p: Point, distance: i64) -> Point {
    p.map(|x| x.div_euclid(distance))
}

fn neighbours(p: Point, distance: i64) -> impl Iterator<Item = Point> + Clone {
    let [x, y] = bin_key(p, distance);
    (x - 1..=x + 1).flat_map(move |i| (y - 1..=y + 1).map(move |j| [i, j]))
}

struct TiePoints {
    limit: i64,
    bins: BTreeMap<Point, Vec<Point>>,
    count: usize,
}

impl TiePoints {
    fn new(
        points: impl Iterator<Item = Point>,
        limit: i64,
        budget: &mut Budget<'_>,
    ) -> Result<Self> {
        let mut out = Self {
            limit,
            bins: BTreeMap::new(),
            count: 0,
        };
        for p in points {
            budget.anchor()?;
            out.count += 1;
            out.bins.entry(bin_key(p, limit)).or_default().push(p);
        }
        Ok(out)
    }

    fn nearby<'a>(
        &'a self,
        p: Point,
        budget: &mut Budget<'_>,
    ) -> Result<impl Iterator<Item = Point> + use<'a>> {
        let bins = neighbours(p, self.limit).filter_map(|k| self.bins.get(&k));
        let count = bins.clone().map(Vec::len).sum();
        admit(
            count,
            budget.limits.max_candidates,
            "latch-up nearby tie candidates",
        )?;
        budget.work(count)?;
        Ok(bins.flatten().copied())
    }

    fn nearest(&self, p: Point, budget: &mut Budget<'_>) -> Result<i64> {
        let mut best = self.limit + 1;
        for anchor in self.nearby(p, budget)? {
            best = best.min(l1(p, anchor));
        }
        Ok(best)
    }

    fn candidates(&self, p: Point, budget: &mut Budget<'_>) -> Result<Vec<(i64, Point)>> {
        let mut options = self
            .nearby(p, budget)?
            .filter_map(|a| {
                let d = l1(p, a);
                (d <= self.limit).then_some((d, a))
            })
            .collect::<Vec<_>>();
        options.sort_unstable();
        Ok(options)
    }
}

struct Holes {
    slabs: Vec<BoxDbu>,
    widest: i64,
}

impl Holes {
    fn new(rects: impl Iterator<Item = BoxDbu>, frame: BoxDbu) -> Self {
        let mut slabs: Vec<_> = rects
            .map(|mut b| {
                for i in 0..4 {
                    if b[i] == frame[i] {
                        b[i] += if i < 2 { -1 } else { 1 };
                    }
                }
                b
            })
            .collect();
        slabs.sort_unstable();
        let widest = slabs.iter().map(|b| b[2] - b[0]).max().unwrap_or(0);
        Self { slabs, widest }
    }

    fn overlap(&self, b: BoxDbu, budget: &mut Budget<'_>) -> Result<bool> {
        let start = self.slabs.partition_point(|h| h[0] < b[0] - self.widest);
        for h in self.slabs[start..].iter().take_while(|h| h[0] < b[2]) {
            budget.work(1)?;
            if b[0] < h[2] && b[1] < h[3] && h[1] < b[3] {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Monotone L1 hops wholly inside the closed well. The two orthogonal hole
/// decompositions avoid treating a decomposition seam as a legal path.
struct WellCorridor<'a> {
    domain: &'a Region,
    frame: BoxDbu,
    horizontal: Holes,
    vertical: Holes,
    relays: BTreeMap<Point, Vec<(Point, i64)>>,
}

impl<'a> WellCorridor<'a> {
    fn new(
        domain: &'a Region,
        frame: BoxDbu,
        points: &TiePoints,
        budget: &mut Budget<'_>,
    ) -> Result<Self> {
        let limits = budget.limits;
        let outside =
            Region::from_rects(&[frame], limits)?.subtract(domain, limits, &mut budget.work)?;
        let swap = |[lx, ly, ux, uy]: BoxDbu| [ly, lx, uy, ux];
        let columns = Region::from_rects(&outside.strips().map(swap).collect::<Vec<_>>(), limits)?;
        let horizontal = Holes::new(outside.strips(), frame);
        let vertical = Holes::new(columns.strips().map(swap), frame);
        admit(
            horizontal.slabs.len() + vertical.slabs.len(),
            limits.max_anchors,
            "latch-up well corridor slabs",
        )?;
        let mut corridor = Self {
            domain,
            frame,
            horizontal,
            vertical,
            relays: BTreeMap::new(),
        };
        let corners: BTreeSet<_> = corridor
            .horizontal
            .slabs
            .iter()
            .flat_map(|&[lx, ly, ux, uy]| [[lx, ly], [lx, uy], [ux, ly], [ux, uy]])
            .filter(|&p| domain.contains_point(p))
            .collect();
        let corners: Vec<_> = corners.into_iter().collect();
        let mut bins: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut distance = vec![points.limit + 1; corners.len()];
        let mut queue = BinaryHeap::new();
        for (i, &p) in corners.iter().enumerate() {
            budget.anchor()?;
            bins.entry(bin_key(p, points.limit)).or_default().push(i);
            for (d, a) in points.candidates(p, budget)? {
                if corridor.contains(span(p, a), budget)? {
                    distance[i] = d;
                    queue.push(Reverse((d, i)));
                    break;
                }
            }
        }
        while let Some(Reverse((d, i))) = queue.pop() {
            if d != distance[i] {
                continue;
            }
            let p = corners[i];
            for j in neighbours(p, points.limit)
                .filter_map(|k| bins.get(&k))
                .flatten()
                .copied()
            {
                budget.work(1)?;
                let q = corners[j];
                let d = d + l1(p, q);
                if d <= points.limit && d < distance[j] && corridor.contains(span(p, q), budget)? {
                    distance[j] = d;
                    admit(queue.len() + 1, limits.max_anchors, "latch-up relay queue")?;
                    queue.push(Reverse((d, j)));
                }
            }
        }
        for (p, d) in corners.into_iter().zip(distance) {
            if d <= points.limit {
                corridor
                    .relays
                    .entry(bin_key(p, points.limit))
                    .or_default()
                    .push((p, d));
            }
        }
        Ok(corridor)
    }

    fn contains(&self, b: BoxDbu, budget: &mut Budget<'_>) -> Result<bool> {
        let f = self.frame;
        budget.work(1)?;
        if b[0] < f[0] || b[1] < f[1] || b[2] > f[2] || b[3] > f[3] {
            return Ok(false);
        }
        if b[0] == b[2] && b[1] == b[3] {
            return Ok(self.domain.contains_point([b[0], b[1]]));
        }
        let holes = if b[1] == b[3] {
            &self.vertical
        } else {
            &self.horizontal
        };
        Ok(!holes.overlap(b, budget)?)
    }

    fn clear(&self, b: BoxDbu, distance: i64, budget: &mut Budget<'_>) -> Result<bool> {
        Ok(!self.horizontal.overlap(expanded(b, distance), budget)?)
    }

    fn reach(
        &self,
        b: BoxDbu,
        p: Point,
        radius: i64,
        points: &TiePoints,
        budget: &mut Budget<'_>,
    ) -> Result<(bool, i64)> {
        let threshold = points.limit - radius;
        let to = |q: Point| {
            [
                b[0].min(q[0]),
                b[1].min(q[1]),
                b[2].max(q[0]),
                b[3].max(q[1]),
            ]
        };
        let mut options = points.candidates(p, budget)?;
        for &(d, q) in options.iter().take_while(|(d, _)| *d <= threshold) {
            if self.contains(to(q), budget)? {
                return Ok((true, d));
            }
        }
        for &(q, length) in neighbours(p, points.limit)
            .filter_map(|k| self.relays.get(&k))
            .flatten()
        {
            budget.work(1)?;
            let d = l1(p, q) + length;
            if d <= points.limit {
                admit(
                    options.len() + 1,
                    budget.limits.max_anchors,
                    "latch-up relay candidates",
                )?;
                if d <= threshold && self.contains(to(q), budget)? {
                    return Ok((true, d));
                }
                options.push((d, q));
            }
        }
        options.sort_unstable();
        for (d, q) in options {
            if self.contains(span(p, q), budget)? {
                return Ok((false, d));
            }
        }
        Ok((false, points.limit + 1))
    }
}

fn certify_box(
    bbox: BoxDbu,
    points: &TiePoints,
    corridor: Option<&WellCorridor<'_>>,
    budget: &mut Budget<'_>,
) -> Result<Option<Failure>> {
    let mut pending = vec![(bbox, 0)];
    while let Some((b @ [lx, ly, ux, uy], depth)) = pending.pop() {
        charge(
            &mut budget.boxes,
            1,
            budget.limits.max_boxes,
            "latch-up certificate boxes",
        )?;
        let [x, y] = [lx + (ux - lx) / 2, ly + (uy - ly) / 2];
        let radius = (x - lx).max(ux - x) + (y - ly).max(uy - y);
        let (accepted, distance) = if let Some(corridor) = corridor {
            corridor.reach(b, [x, y], radius, points, budget)?
        } else {
            let nearest = points.nearest([x, y], budget)?;
            (nearest + radius <= points.limit, nearest)
        };
        if accepted {
            continue;
        }
        if distance > points.limit {
            return Ok(Some(Failure {
                bbox: b,
                center: Some([x, y]),
                nearest_l1_distance_dbu_at_least: corridor.is_none().then_some(distance),
                diagnostic: corridor
                    .is_some()
                    .then_some("NO_CERTIFIED_IN_WELL_PATH_WITHIN_LIMIT"),
            }));
        }
        if depth >= budget.limits.max_depth || (lx == ux && ly == uy) {
            return Err(crate::Error::Budget(
                "latch-up certificate subdivision depth".into(),
            ));
        }
        if (ux - lx).max(uy - ly) <= 1 {
            return Ok(Some(Failure {
                bbox: b,
                center: None,
                nearest_l1_distance_dbu_at_least: None,
                diagnostic: Some("CONTINUOUS_DBU_BOX_UNCERTIFIED"),
            }));
        }
        let children = if ux - lx >= uy - ly {
            [[lx, ly, x, uy], [x, ly, ux, uy]]
        } else {
            [[lx, ly, ux, y], [lx, y, ux, uy]]
        };
        admit(
            pending.len() + 2,
            budget.limits.max_pending,
            "latch-up certificate pending boxes",
        )?;
        pending.extend(children.map(|child| (child, depth + 1)));
    }
    Ok(None)
}
