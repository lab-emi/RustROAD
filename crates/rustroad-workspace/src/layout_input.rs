// SPDX-License-Identifier: Apache-2.0
//! Bounded physical-file input shared by the standalone layout commands.
#![deny(unsafe_code)]

use crate::Result;
use crate::gds::{FileIdentity, Hashing};
use crate::geometry::{
    BoxDbu, COORD_LIMIT, Point, ResourceLimits, Shape, admit, bounds, bounds_union, charge,
    checked_box, invalid, span, valid,
};
use rustroad_formats::gds::{self, Element, ElementKind, Library, Strans};
use rustroad_formats::gdsmap::GdsLayer;
use rustroad_formats::lef::{self, LefDocument, LefLimits};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufReader, Seek};
use std::path::Path;

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path, limits: &ResourceLimits) -> Result<T> {
    Ok(serde_json::from_slice(&crate::read_bounded(
        path,
        limits.max_rules_bytes,
    )?)?)
}

pub(crate) fn read_lef(path: &Path, units: u32, limits: &ResourceLimits) -> Result<LefDocument> {
    let (text, _) = crate::pdk::read_input(path, limits.max_text_bytes, "LEF")?;
    parse_lef(&text, units, limits)
}

pub(crate) fn parse_lef(text: &str, units: u32, limits: &ResourceLimits) -> Result<LefDocument> {
    lef::parse_lef(
        text,
        units,
        &LefLimits {
            max_input_bytes: limits.max_text_bytes as usize,
            ..LefLimits::default()
        },
    )
    .map_err(|e| invalid(e.to_string()))
}

pub(crate) fn is_block(class: Option<&str>) -> bool {
    class
        .and_then(|c| c.split_whitespace().next())
        .is_some_and(|c| c.eq_ignore_ascii_case("BLOCK"))
}

#[derive(Clone, Copy, Default)]
struct LocalBounds {
    frame: Option<BoxDbu>,
    unsupported_path: bool,
}

impl LocalBounds {
    fn add(&mut self, frame: BoxDbu) {
        self.frame = Some(self.frame.map_or(frame, |old| bounds_union(old, frame)));
    }
}

pub(crate) struct Layout {
    pub input: FileIdentity,
    pub library: Library,
    pub top: usize,
    pub units: u32,
    local_bounds: Vec<LocalBounds>,
    index: HashMap<String, usize>,
}

pub(crate) struct Flattened {
    pub layers: BTreeMap<GdsLayer, Vec<Shape>>,
    pub keepouts: Vec<BoxDbu>,
}

impl Flattened {
    pub fn layer(&self, layer: GdsLayer) -> &[Shape] {
        self.layers.get(&layer).map_or(&[], Vec::as_slice)
    }
}

pub(crate) struct FlattenOptions<'a> {
    pub exclude: &'a BTreeSet<String>,
    /// Keep these purposes even in excluded subtrees (well domains).
    pub full: &'a BTreeSet<GdsLayer>,
    pub macro_cells: &'a BTreeSet<String>,
    pub reject_paths: bool,
}

impl Default for FlattenOptions<'_> {
    fn default() -> Self {
        static NAMES: BTreeSet<String> = BTreeSet::new();
        static LAYERS: BTreeSet<GdsLayer> = BTreeSet::new();
        Self {
            exclude: &NAMES,
            full: &LAYERS,
            macro_cells: &NAMES,
            reject_paths: false,
        }
    }
}

impl Layout {
    pub fn read(
        path: &Path,
        top: Option<&str>,
        layers: &BTreeSet<GdsLayer>,
        limits: &ResourceLimits,
    ) -> Result<Self> {
        let path = std::fs::canonicalize(path)?;
        let (file, length) = crate::open_bounded(&path, limits.gds.max_bytes as u64)?;
        let mut input = Hashing {
            inner: BufReader::with_capacity(256 << 10, file),
            hasher: Sha256::new(),
        };
        let mut local = HashMap::<String, LocalBounds>::new();
        // Validate the stream and retain only references and the requested
        // purposes. Streamout will copy the indexed ranges from this source.
        let library = gds::parse_library_stream(&mut input, &limits.gds, |name, e| {
            if e.sname.is_some() {
                return true;
            }
            let entry = if let Some(entry) = local.get_mut(name) {
                entry
            } else {
                local.entry(name.to_owned()).or_default()
            };
            if let Some(frame) = element_bounds(e) {
                entry.add(frame);
            } else if e.kind == ElementKind::Path && e.width.is_some_and(|w| w != 0) {
                entry.unsupported_path = true;
            }
            is_area(e) && purpose(e).is_some_and(|p| layers.contains(&p))
        })?;
        if input.inner.stream_position()? != length {
            return Err(invalid("input GDS length changed during the record scan"));
        }
        let input = FileIdentity {
            path,
            sha256: format!("{:x}", input.hasher.finalize()),
            bytes: length,
        };
        let units = gds::dbu_per_micron(&library.units)?;
        let top = match top {
            Some(name) => library
                .structures
                .iter()
                .position(|s| s.name == name)
                .ok_or_else(|| invalid(format!("GDS top {name} is missing")))?,
            None => {
                let referenced: HashSet<_> = library
                    .structures
                    .iter()
                    .flat_map(|s| &s.references)
                    .collect();
                let mut roots = library
                    .structures
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !referenced.contains(&s.name));
                let (i, _) = roots.next().ok_or_else(|| invalid("GDS has no top cell"))?;
                if roots.next().is_some() {
                    return Err(invalid("GDS has multiple top cells, select one explicitly"));
                }
                i
            }
        };
        library.closure(&[&library.structures[top].name], &limits.gds)?;
        let local_bounds = library
            .structures
            .iter()
            .map(|s| local.remove(&s.name).unwrap_or_default())
            .collect();
        let index = library
            .structures
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), i))
            .collect();
        Ok(Self {
            input,
            library,
            top,
            units,
            local_bounds,
            index,
        })
    }

    pub fn top_name(&self) -> &str {
        &self.library.structures[self.top].name
    }

    pub fn die(&self, boundary: Option<GdsLayer>) -> Result<BoxDbu> {
        if let Some(layer) = boundary {
            let frame = self.library.structures[self.top]
                .elements
                .iter()
                .filter(|e| purpose(e) == Some(layer))
                .filter_map(element_bounds)
                .reduce(bounds_union)
                .ok_or_else(|| {
                    invalid(format!(
                        "GDS top has no boundary on {}/{}",
                        layer.0, layer.1
                    ))
                })?;
            return checked_box(frame);
        }
        let mut memo = vec![None; self.library.structures.len()];
        let frame = self
            .cell_bounds(self.top, &mut memo)?
            .ok_or_else(|| invalid("GDS top contains no geometry"))?;
        checked_box(frame)
    }

    /// Conservative device envelope for field diffusion. Reduce each
    /// cell before visiting the hierarchy, so an array of devices never
    /// requires flattening all contacts or wells into individual polygons.
    pub fn field_envelope(
        &mut self,
        devices: &BTreeSet<GdsLayer>,
        retain: &BTreeSet<GdsLayer>,
    ) -> Result<Option<BoxDbu>> {
        let mut local = vec![LocalBounds::default(); self.library.structures.len()];
        for (cell, frame) in self.library.structures.iter_mut().zip(&mut local) {
            for e in &cell.elements {
                if purpose(e).is_some_and(|p| devices.contains(&p)) {
                    frame.add(element_bounds(e).ok_or_else(|| invalid("unknown device bounds"))?);
                }
            }
            cell.elements
                .retain(|e| e.sname.is_some() || purpose(e).is_some_and(|p| retain.contains(&p)));
        }
        let mut memo = vec![None; local.len()];
        self.bounds_from(self.top, &local, &mut memo)
    }

    fn cell_bounds(&self, i: usize, memo: &mut [Option<LocalBounds>]) -> Result<Option<BoxDbu>> {
        self.bounds_from(i, &self.local_bounds, memo)
    }

    fn bounds_from(
        &self,
        i: usize,
        local: &[LocalBounds],
        memo: &mut [Option<LocalBounds>],
    ) -> Result<Option<BoxDbu>> {
        if let Some(b) = memo[i] {
            return Ok(b.frame);
        }
        let mut b = local[i];
        if b.unsupported_path {
            return Err(invalid(format!(
                "GDS cell {} contains a path without exact DBU bounds; supply a die boundary",
                self.library.structures[i].name,
            )));
        }
        for element in self.library.structures[i]
            .elements
            .iter()
            .filter(|e| e.sname.is_some())
        {
            let reference = Reference::new(element)?;
            if let Some(child) = self.bounds_from(self.index[reference.name], local, memo)? {
                for col in [0, reference.columns - 1] {
                    for row in [0, reference.rows - 1] {
                        b.add(reference.at(col, row).apply_box(child)?);
                    }
                }
            }
        }
        memo[i] = Some(b);
        Ok(b.frame)
    }

    pub fn flatten(
        &self,
        options: &FlattenOptions<'_>,
        limits: &ResourceLimits,
    ) -> Result<Flattened> {
        let mut flatten = Flatten {
            layout: self,
            options,
            limits,
            memo: vec![None; self.library.structures.len()],
            matched_exclusions: BTreeSet::new(),
            out: Flattened {
                layers: BTreeMap::new(),
                keepouts: Vec::new(),
            },
            instances: 0,
            shapes: 0,
            vertices: 0,
            pieces: 0,
            work: 0,
        };
        if options.exclude.contains(self.top_name()) {
            return Err(invalid("cannot exclude the top cell"));
        }
        flatten.visit(self.top, Transform::IDENTITY, false, false)?;
        if let Some(missing) = options
            .exclude
            .difference(&flatten.matched_exclusions)
            .next()
        {
            return Err(invalid(format!(
                "excluded cell {missing} is not in the top hierarchy"
            )));
        }
        Ok(flatten.out)
    }
}

fn is_area(e: &Element) -> bool {
    matches!(
        e.kind,
        ElementKind::Boundary | ElementKind::Box | ElementKind::Path
    )
}

fn purpose(e: &Element) -> Option<GdsLayer> {
    Some(GdsLayer(e.layer?, e.datatype?))
}

fn element_bounds(e: &Element) -> Option<BoxDbu> {
    if e.kind == ElementKind::Path {
        path_rects(e).ok()?.into_iter().reduce(bounds_union)
    } else {
        e.xy.iter()
            .map(|&[x, y]| [i64::from(x), i64::from(y), i64::from(x), i64::from(y)])
            .reduce(bounds_union)
    }
}

struct Flatten<'a> {
    layout: &'a Layout,
    options: &'a FlattenOptions<'a>,
    limits: &'a ResourceLimits,
    memo: Vec<Option<LocalBounds>>,
    matched_exclusions: BTreeSet<String>,
    out: Flattened,
    instances: usize,
    shapes: usize,
    vertices: usize,
    pieces: usize,
    work: usize,
}

impl Flatten<'_> {
    fn visit(&mut self, i: usize, t: Transform, excluded: bool, under_macro: bool) -> Result<()> {
        charge(
            &mut self.instances,
            1,
            self.limits.max_instances,
            "GDS flattened instances",
        )?;
        let cell = &self.layout.library.structures[i];
        let named_exclusion = self.options.exclude.contains(&cell.name);
        if named_exclusion {
            self.matched_exclusions.insert(cell.name.clone());
        }
        let excluded = excluded || named_exclusion;
        let is_macro = i != self.layout.top && self.options.macro_cells.contains(&cell.name);
        if is_macro && !under_macro {
            admit(
                self.out.keepouts.len() + 1,
                self.limits.max_shapes,
                "GDS macro keepout boxes",
            )?;
            let frame = self
                .layout
                .cell_bounds(i, &mut self.memo)?
                .ok_or_else(|| invalid(format!("macro {} has no GDS geometry", cell.name)))?;
            self.out.keepouts.push(checked_box(t.apply_box(frame)?)?);
        }
        for e in &cell.elements {
            if e.sname.is_some() {
                let r = Reference::new(e)?;
                let remaining = self.limits.max_instances.saturating_sub(self.instances);
                admit(
                    (r.rows * r.columns) as usize,
                    remaining,
                    "GDS expanded array instances",
                )?;
                let child = self.layout.index[r.name];
                for row in 0..r.rows {
                    for col in 0..r.columns {
                        self.visit(
                            child,
                            t.compose(r.at(col, row))?,
                            excluded,
                            under_macro || is_macro,
                        )?;
                    }
                }
            } else {
                let layer = purpose(e).expect("filtered area purpose");
                if excluded && !self.options.full.contains(&layer) {
                    continue;
                }
                charge(
                    &mut self.shapes,
                    1,
                    self.limits.max_shapes,
                    "GDS flattened shapes",
                )?;
                charge(
                    &mut self.vertices,
                    e.xy.len(),
                    self.limits.max_vertices,
                    "GDS flattened vertices",
                )?;
                let shapes = if e.kind == ElementKind::Path {
                    if self.options.reject_paths {
                        return Err(invalid("latch-up does not support PATH source geometry"));
                    }
                    path_rects(e)?
                        .into_iter()
                        .map(|b| Ok(Shape::Rect(t.apply_box(b)?)))
                        .collect::<Result<Vec<_>>>()?
                } else {
                    let points =
                        e.xy.iter()
                            .map(|p| t.apply(p.map(i64::from)))
                            .collect::<Result<Vec<_>>>()?;
                    // Area-less boundaries are empty in region Boolean operations.
                    if bounds(&points).is_none_or(|b| !valid(b)) {
                        continue;
                    }
                    Shape::from_polygon(&points, self.limits, &mut self.work)?
                };
                charge(
                    &mut self.pieces,
                    shapes.len(),
                    self.limits.max_region_items,
                    "GDS flattened geometry pieces",
                )?;
                self.out.layers.entry(layer).or_default().extend(shapes);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Transform {
    /// Output axis rows, signed 1-based input axes.
    axes: [i8; 2],
    origin: Point,
}

impl Transform {
    const IDENTITY: Self = Self {
        axes: [1, 2],
        origin: [0, 0],
    };

    fn apply(self, p: Point) -> Result<Point> {
        let q = [0, 1].map(|i| self.origin[i] + signed(self.axes[i], p));
        if q.iter()
            .any(|&v| !(-COORD_LIMIT..=COORD_LIMIT).contains(&v))
        {
            return Err(invalid("GDS transformed coordinate out of range"));
        }
        Ok(q)
    }

    fn apply_box(self, [lx, ly, ux, uy]: BoxDbu) -> Result<BoxDbu> {
        Ok(span(self.apply([lx, ly])?, self.apply([ux, uy])?))
    }

    fn compose(self, child: Self) -> Result<Self> {
        let axes = self
            .axes
            .map(|axis| axis.signum() * child.axes[axis.unsigned_abs() as usize - 1]);
        Ok(Self {
            axes,
            origin: self.apply(child.origin)?,
        })
    }
}

fn signed(axis: i8, p: Point) -> i64 {
    i64::from(axis.signum()) * p[axis.unsigned_abs() as usize - 1]
}

struct Reference<'a> {
    name: &'a str,
    base: Transform,
    columns: i64,
    rows: i64,
    col_step: Point,
    row_step: Point,
}

impl<'a> Reference<'a> {
    fn new(e: &'a Element) -> Result<Self> {
        let mut axes = [1, 2];
        if let Some(s) = &e.strans {
            if s.flags & !Strans::REFLECT_X != 0
                || s.mag
                    .is_some_and(|m| !m.is_exact_f64() || m.to_f64() != 1.0)
                || s.angle.is_some_and(|a| !a.is_exact_f64())
            {
                return Err(invalid("GDS reference needs a unit orthogonal transform"));
            }
            axes = match s.angle.map_or(0.0, |a| a.to_f64().rem_euclid(360.0)) {
                0.0 => [1, 2],
                90.0 => [-2, 1],
                180.0 => [-1, -2],
                270.0 => [2, -1],
                _ => return Err(invalid("GDS reference angle is not orthogonal")),
            };
            if s.flags & Strans::REFLECT_X != 0 {
                axes = axes.map(|a: i8| if a.unsigned_abs() == 2 { -a } else { a });
            }
        }
        let origin = e.xy[0].map(i64::from);
        let [columns, rows] = e.colrow.unwrap_or([1, 1]).map(i64::from);
        let step = |point: [i32; 2], count: i64| -> Result<_> {
            if count == 1 {
                return Ok([0, 0]);
            }
            let delta = [
                i64::from(point[0]) - origin[0],
                i64::from(point[1]) - origin[1],
            ];
            if delta.iter().any(|&d| d % count != 0) {
                return Err(invalid("GDS AREF pitch is off the integer DBU grid"));
            }
            Ok(delta.map(|d| d / count))
        };
        let (col_step, row_step) = if e.kind == ElementKind::Aref {
            (step(e.xy[1], columns)?, step(e.xy[2], rows)?)
        } else {
            ([0, 0], [0, 0])
        };
        Ok(Self {
            name: e.sname.as_deref().expect("validated GDS reference"),
            base: Transform { axes, origin },
            columns,
            rows,
            col_step,
            row_step,
        })
    }

    fn at(&self, col: i64, row: i64) -> Transform {
        Transform {
            origin: [0, 1]
                .map(|i| self.base.origin[i] + col * self.col_step[i] + row * self.row_step[i]),
            ..self.base
        }
    }
}

fn path_rects(e: &Element) -> Result<Vec<BoxDbu>> {
    let width = i64::from(e.width.unwrap_or(0)).abs();
    if width == 0 {
        return Ok(Vec::new());
    }
    if width % 2 != 0 {
        return Err(invalid("GDS PATH with half-DBU edges"));
    }
    let half = width / 2;
    let (first, last) = match e.pathtype.unwrap_or(0) {
        0 => (0, 0),
        2 => (half, half),
        4 => (
            i64::from(e.bgnextn.unwrap_or(0)),
            i64::from(e.endextn.unwrap_or(0)),
        ),
        _ => return Err(invalid("GDS PATH has unsupported non-rectangular end caps")),
    };
    let mut out = Vec::new();
    for (i, pair) in e.xy.windows(2).enumerate() {
        let (a, b) = (pair[0].map(i64::from), pair[1].map(i64::from));
        let delta = [b[0] - a[0], b[1] - a[1]];
        let axis = match (delta[0] != 0, delta[1] != 0) {
            (true, false) => 0,
            (false, true) => 1,
            _ => return Err(invalid("GDS PATH needs nonzero Manhattan segments")),
        };
        let sign = delta[axis].signum();
        let mut start = a;
        let mut end = b;
        start[axis] -= sign * if i == 0 { first } else { half };
        end[axis] += sign * if i + 2 == e.xy.len() { last } else { half };
        if (end[axis] - start[axis]) * sign <= 0 {
            return Err(invalid("GDS PATH end extensions erase the segment"));
        }
        let mut b = span(start, end);
        let normal = 1 - axis;
        b[normal] -= half;
        b[normal + 2] += half;
        out.push(b);
    }
    Ok(out)
}

#[derive(Debug)]
pub(crate) struct Component {
    pub master: String,
    pub at: Point,
    pub orientation: String,
}

impl Component {
    pub fn footprint(&self, mut size: [i64; 2]) -> Result<BoxDbu> {
        if matches!(self.orientation.as_str(), "W" | "E" | "FW" | "FE") {
            size.swap(0, 1);
        }
        let x = self.at[0]
            .checked_add(size[0])
            .ok_or_else(|| invalid("DEF footprint overflow"))?;
        let y = self.at[1]
            .checked_add(size[1])
            .ok_or_else(|| invalid("DEF footprint overflow"))?;
        checked_box([self.at[0], self.at[1], x, y])
    }
}

pub(crate) struct DefDesign {
    pub top: String,
    pub units: u32,
    pub die: BoxDbu,
    pub components: BTreeMap<String, Component>,
}

impl DefDesign {
    pub fn read(path: &Path, limits: &ResourceLimits) -> Result<Self> {
        let (text, _) = crate::pdk::read_input(path, limits.max_text_bytes, "DEF")?;
        let mut t = DefTokens(&text);
        let (mut top, mut units, mut die, mut components) = (None, None, None, None);
        while let Some(word) = t.next()? {
            match word {
                "DESIGN" if top.is_none() => {
                    top = Some(def_identifier(t.take()?));
                    t.expect(";")?;
                }
                "UNITS" if units.is_none() => {
                    t.expect("DISTANCE")?;
                    t.expect("MICRONS")?;
                    units = Some(t.number::<u32>()?);
                    t.expect(";")?;
                }
                "DIEAREA" if die.is_none() => {
                    let [lx, ly] = t.point()?;
                    let [ux, uy] = t.point()?;
                    t.expect(";")?;
                    die = Some(checked_box([lx, ly, ux, uy])?);
                }
                "COMPONENTS" if components.is_none() => {
                    let count = t.number::<usize>()?;
                    admit(count, limits.max_instances, "DEF component count")?;
                    t.expect(";")?;
                    components = Some(t.components(count)?);
                    if top.is_some() && units.is_some() && die.is_some() {
                        break;
                    }
                }
                "DESIGN" | "UNITS" | "DIEAREA" | "COMPONENTS" => {
                    return Err(invalid(format!("duplicate DEF {word}")));
                }
                _ => {}
            }
        }
        let missing =
            || invalid("DEF needs DESIGN, nonzero UNITS, rectangular DIEAREA and COMPONENTS");
        Ok(Self {
            top: top.ok_or_else(missing)?,
            units: units.filter(|&n| n != 0).ok_or_else(missing)?,
            die: die.ok_or_else(missing)?,
            components: components.ok_or_else(missing)?,
        })
    }
}

fn def_identifier(word: &str) -> String {
    let mut out = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    out
}

/// Parse the rectangular subset emitted by metal-fill, without retaining
/// tokens or cloning the component/net tables of a full DEF. A section
/// without a UNITS declaration inherits the workspace DBU.
pub(crate) fn visit_def_fills(
    text: &str,
    design: &str,
    dbu: u32,
    max_shapes: usize,
    mut visit: impl FnMut(&str, BoxDbu) -> Result<()>,
) -> Result<usize> {
    let mut t = DefTokens(text);
    let mut units = None;
    let mut count = None;
    let mut previous = "";
    while let Some(word) = t.next()? {
        match word {
            "DESIGN" if previous != "END" && count.is_none() => {
                if def_identifier(t.take()?) != design {
                    return Err(invalid("filled DEF design mismatch"));
                }
                t.expect(";")?;
            }
            "UNITS" => {
                if units.is_some() || count.is_some() {
                    return Err(invalid("duplicated or late DEF units"));
                }
                t.expect("DISTANCE")?;
                t.expect("MICRONS")?;
                let n = t.number::<u32>()?;
                if n == 0 {
                    return Err(invalid("zero DEF units"));
                }
                units = Some(n);
                t.expect(";")?;
            }
            "FILLS" => {
                if count.is_some() || previous == "END" {
                    return Err(invalid("duplicate or unmatched DEF FILLS"));
                }
                let n = t.number::<usize>()?;
                admit(n, max_shapes, "DEF fill rectangles")?;
                count = Some(n);
                t.expect(";")?;
                for _ in 0..n {
                    t.expect("-")?;
                    t.expect("LAYER")?;
                    let name = t.take()?;
                    t.expect("RECT")?;
                    let [lx, ly] = t.point()?;
                    let [ux, uy] = t.point()?;
                    t.expect(";")?;
                    let b = rescale_box([lx, ly, ux, uy], units.unwrap_or(dbu), dbu)?;
                    visit(&def_identifier(name), b)?;
                }
                t.expect("END")?;
                t.expect("FILLS")?;
            }
            _ => {}
        }
        previous = word;
    }
    count.ok_or_else(|| invalid("missing DEF FILLS"))
}

/// Keep the original bytes intact around the insertion point. The
/// terminator can be indented or share a line with the previous section.
pub(super) fn design_parts(text: &str) -> Result<(&str, &str)> {
    let mut t = DefTokens(text);
    let mut end = None;
    let mut offset = None;
    while let Some(word) = t.next()? {
        if word == "FILLS" {
            return Err(invalid("input DEF already contains FILLS"));
        }
        if word == "DESIGN"
            && let Some(start) = offset
            && end.replace(start).is_some()
        {
            return Err(invalid("repeated END DESIGN"));
        }
        offset = (word == "END").then(|| text.len() - t.0.len() - word.len());
    }
    Ok(text.split_at(end.ok_or_else(|| invalid("missing END DESIGN"))?))
}

struct DefTokens<'a>(&'a str);

impl<'a> DefTokens<'a> {
    fn next(&mut self) -> Result<Option<&'a str>> {
        self.0 = self.0.trim_start();
        while self.0.starts_with('#') {
            self.0 = self
                .0
                .split_once('\n')
                .map_or("", |(_, rest)| rest.trim_start());
        }
        if self.0.is_empty() {
            return Ok(None);
        }
        let bytes = self.0.as_bytes();
        let delimiter = |b: u8| matches!(b, b'(' | b')' | b';');
        let mut n = 0;
        if delimiter(bytes[0]) {
            n = 1;
        } else {
            while n < bytes.len() && !bytes[n].is_ascii_whitespace() && !delimiter(bytes[n]) {
                n += if bytes[n] == b'\\' && n + 1 < bytes.len() {
                    2
                } else {
                    1
                };
                admit(n, 65_536, "DEF token length")?;
            }
        }
        let (word, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(Some(word))
    }

    fn take(&mut self) -> Result<&'a str> {
        self.next()?.ok_or_else(|| invalid("unexpected end of DEF"))
    }

    fn expect(&mut self, keyword: &str) -> Result<()> {
        let actual = self.take()?;
        if actual != keyword {
            return Err(invalid(format!("DEF expected {keyword}, found {actual}")));
        }
        Ok(())
    }

    fn number<T: std::str::FromStr>(&mut self) -> Result<T> {
        let token = self.take()?;
        token
            .parse()
            .map_err(|_| invalid(format!("invalid DEF number {token}")))
    }

    fn point(&mut self) -> Result<Point> {
        self.expect("(")?;
        let p = [self.number::<i64>()?, self.number::<i64>()?];
        self.expect(")")?;
        if p.iter()
            .any(|&v| !(-COORD_LIMIT..=COORD_LIMIT).contains(&v))
        {
            return Err(invalid("DEF point out of DBU range"));
        }
        Ok(p)
    }

    fn components(&mut self, count: usize) -> Result<BTreeMap<String, Component>> {
        let mut result = BTreeMap::new();
        for _ in 0..count {
            self.expect("-")?;
            let name = def_identifier(self.take()?);
            let master = def_identifier(self.take()?);
            let mut placed = None;
            let bytes_at_start = self.0.len();
            loop {
                admit(
                    bytes_at_start - self.0.len(),
                    1 << 20,
                    "DEF component statement",
                )?;
                let token = self.take()?;
                if token == ";" {
                    break;
                }
                if token == "+" && matches!(self.take()?, "FIXED" | "PLACED" | "COVER") {
                    let at = self.point()?;
                    let orientation = self.take()?;
                    if placed.is_some()
                        || !matches!(
                            orientation,
                            "N" | "S" | "W" | "E" | "FN" | "FS" | "FW" | "FE"
                        )
                    {
                        return Err(invalid(format!(
                            "invalid DEF component placement for {name}"
                        )));
                    }
                    placed = Some((at, orientation.into()));
                }
            }
            let (at, orientation) =
                placed.ok_or_else(|| invalid(format!("DEF component {name} is unplaced")))?;
            if result
                .insert(
                    name.clone(),
                    Component {
                        master,
                        at,
                        orientation,
                    },
                )
                .is_some()
            {
                return Err(invalid(format!("duplicate DEF component {name}")));
            }
        }
        self.expect("END")?;
        self.expect("COMPONENTS")?;
        Ok(result)
    }
}

pub(crate) fn macro_footprints(def: &DefDesign, lefs: &[LefDocument]) -> Result<Vec<BoxDbu>> {
    let mut master_sizes = HashMap::new();
    for m in lefs
        .iter()
        .flat_map(|l| &l.macros)
        .filter(|m| is_block(m.class.as_deref()))
    {
        if master_sizes.insert(m.name.as_str(), m.size).is_some() {
            return Err(invalid(format!("duplicate macro LEF master {}", m.name)));
        }
    }
    def.components
        .values()
        .filter_map(|c| {
            master_sizes
                .get(c.master.as_str())
                .map(|&size| c.footprint(size))
        })
        .collect()
}

pub(crate) fn rescale(value: i64, from: u32, to: u32) -> Result<i64> {
    let scaled = i128::from(value) * i128::from(to);
    if scaled % i128::from(from) != 0 {
        return Err(invalid("coordinate is off the destination DBU grid"));
    }
    i64::try_from(scaled / i128::from(from))
        .map_err(|_| invalid("rescaled coordinate is out of DBU range"))
}

pub(crate) fn rescale_box(b: BoxDbu, from: u32, to: u32) -> Result<BoxDbu> {
    let [lx, ly, ux, uy] = b;
    checked_box([
        rescale(lx, from, to)?,
        rescale(ly, from, to)?,
        rescale(ux, from, to)?,
        rescale(uy, from, to)?,
    ])
}
