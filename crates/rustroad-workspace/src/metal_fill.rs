// SPDX-License-Identifier: Apache-2.0
//! Floating metal fill on bounded, exact DBU grids.
#![deny(unsafe_code)]

use crate::gds::{FIXED_DATES, FileIdentity, Hashing};
use crate::geometry::{
    AreaIndex, BoxDbu, COORD_LIMIT, ExactArea, Percent, ResourceLimits, Shape, admit, area, charge,
    expanded, invalid, percent,
};
use crate::layout_input::{
    DefDesign, FlattenOptions, Layout, is_block, macro_footprints, read_json, read_lef, rescale,
    rescale_box,
};
use crate::layout_output::StagedOutput;
use crate::{Error, Result};
use num_rational::BigRational;
use num_traits::ToPrimitive;
use rayon::prelude::*;
use rustroad_formats::gds::{GdsWriter, Payload, Record, record as rt};
use rustroad_formats::gdsmap::GdsLayer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

mod infill;

const SCHEMA: &str = "rustroad.metal-fill-rules.v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    schema: String,
    #[serde(default)]
    dbu_per_micron: Option<u32>,
    #[serde(default)]
    top: Option<String>,
    #[serde(default)]
    boundary_layer: Option<GdsLayer>,
    #[serde(default)]
    macro_cells: BTreeSet<String>,
    layers: Vec<LayerRule>,
    #[serde(default)]
    field_fill: Option<FieldFill>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldFill {
    device_layers: BTreeSet<GdsLayer>,
    rule: LayerRule,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Clearance {
    layer: GdsLayer,
    halo: i64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerRule {
    name: String,
    layer: i16,
    #[serde(default)]
    drawing_datatype: i16,
    dummy_datatype: i16,
    #[serde(default)]
    allow_same_drawing_purpose: bool,
    #[serde(default)]
    edge_halo: i64,
    #[serde(default)]
    infill: Option<infill::Infill>,
    tile_width: i64,
    tile_height: i64,
    pitch_x: i64,
    pitch_y: i64,
    #[serde(default)]
    row_stagger: i64,
    same_layer_halo: i64,
    #[serde(default)]
    adjacent_layers: Vec<Clearance>,
    #[serde(default)]
    exclusion_layers: Vec<GdsLayer>,
    #[serde(default)]
    exclusion_halo: i64,
    #[serde(default)]
    respect_macro_keepout: bool,
    min_density_pct: Percent,
    max_density_pct: Percent,
    phase_offsets: Vec<[i64; 2]>,
}

impl LayerRule {
    fn drawing(&self) -> GdsLayer {
        GdsLayer(self.layer, self.drawing_datatype)
    }

    fn dummy(&self) -> GdsLayer {
        GdsLayer(self.layer, self.dummy_datatype)
    }

    fn validate(&mut self, from: u32, to: u32, limits: &ResourceLimits) -> Result<()> {
        admit(
            self.phase_offsets.len(),
            limits.max_phases,
            "metal fill phases",
        )?;
        for size in [
            &mut self.tile_width,
            &mut self.tile_height,
            &mut self.pitch_x,
            &mut self.pitch_y,
            &mut self.row_stagger,
            &mut self.same_layer_halo,
            &mut self.exclusion_halo,
            &mut self.edge_halo,
        ]
        .into_iter()
        .chain(self.adjacent_layers.iter_mut().map(|a| &mut a.halo))
        .chain(self.phase_offsets.iter_mut().flatten())
        {
            *size = rescale(*size, from, to)?;
            if !(0..=COORD_LIMIT).contains(size) {
                return Err(invalid(format!(
                    "out-of-range fill geometry on {}",
                    self.name
                )));
            }
        }
        if let Some(infill) = &mut self.infill {
            infill.validate(
                from,
                to,
                [
                    self.tile_width,
                    self.pitch_x,
                    self.tile_height,
                    self.pitch_y,
                ],
                limits,
            )?;
        } else {
            self.phase_offsets.sort_unstable_by_key(|&[x, y]| (y, x));
        }
        let bad_phase = self.phase_offsets.is_empty()
            || self.phase_offsets.iter().collect::<BTreeSet<_>>().len() != self.phase_offsets.len()
            || self
                .phase_offsets
                .iter()
                .any(|&[x, y]| x >= self.pitch_x || y >= self.pitch_y);
        if !rustroad_core::valid_object_name(&self.name)
            || self.layer < 0
            || self.drawing_datatype < 0
            || self.dummy_datatype < 0
            || (self.drawing_datatype == self.dummy_datatype && !self.allow_same_drawing_purpose)
            || self.tile_width == 0
            || self.tile_height == 0
            || self.tile_height % 2 != 0
            || self.pitch_x < self.tile_width
            || self.pitch_y < self.tile_height
            || self.row_stagger >= self.pitch_x
            || self.min_density_pct >= self.max_density_pct
            || bad_phase
        {
            return Err(invalid(format!("invalid metal fill rule on {}", self.name)));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BelowTarget {
    #[default]
    Refuse,
    Emit,
}

pub struct FillRequest {
    pub input_gds: PathBuf,
    pub rules: PathBuf,
    pub output_gds: PathBuf,
    pub input_def: Option<PathBuf>,
    pub macro_lefs: Vec<PathBuf>,
    pub out_def_fills: Option<PathBuf>,
    pub out_filled_def: Option<PathBuf>,
    pub top: Option<String>,
    pub below_target: BelowTarget,
}

#[derive(Debug, Serialize)]
pub struct FillReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub status: &'static str,
    pub top: String,
    pub dbu_per_micron: u32,
    pub die_dbu: BoxDbu,
    pub input: FileIdentity,
    pub output: FileIdentity,
    pub def_fills: Option<FileIdentity>,
    pub filled_def: Option<FileIdentity>,
    pub def_dbu_per_micron: Option<u32>,
    pub macro_keepouts: usize,
    pub below_target: BelowTarget,
    pub layers: BTreeMap<String, LayerReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_fill: Option<LayerReport>,
}

#[derive(Debug, Serialize)]
pub struct LayerReport {
    pub name: String,
    pub phase_dbu: Option<[i64; 2]>,
    pub added_boxes: usize,
    pub geometric_coverage_pct: f64,
    pub below_geometric_target: bool,
    pub min_density_pct: f64,
    pub max_density_pct: f64,
    #[serde(flatten)]
    drawing: ExactArea,
    pub fill_area_dbu2: i128,
}

pub fn metal_fill(request: &FillRequest, limits: &ResourceLimits) -> Result<FillReport> {
    let output = StagedOutput::new_target(&request.output_gds)?;
    let fill_def = request
        .out_def_fills
        .as_deref()
        .map(StagedOutput::new_target)
        .transpose()?;
    let merged = request
        .out_filled_def
        .as_deref()
        .map(StagedOutput::new_target)
        .transpose()?;
    if merged.is_some() && request.input_def.is_none() {
        return Err(invalid("filled DEF requires an input DEF"));
    }
    if fill_def.as_ref() == Some(&output)
        || merged.as_ref() == Some(&output)
        || (merged.is_some() && merged == fill_def)
    {
        return Err(invalid("GDS and DEF fills need distinct outputs"));
    }
    admit(
        request.macro_lefs.len(),
        limits.max_input_files,
        "fill macro LEF files",
    )?;
    let mut rules: Rules = read_json(&request.rules, limits)?;
    if rules.schema != SCHEMA || rules.layers.is_empty() || rules.dbu_per_micron == Some(0) {
        return Err(invalid("invalid metal fill rule schema or DBU"));
    }
    let mut device_layers = BTreeSet::new();
    let mut field_layer = None;
    if let Some(field) = rules.field_fill {
        if field.device_layers.is_empty() || field.rule.dummy() == field.rule.drawing() {
            return Err(invalid(
                "field fill requires device layers and a separate purpose",
            ));
        }
        device_layers = field.device_layers;
        device_layers.insert(field.rule.drawing());
        field_layer = Some(field.rule.layer);
        rules.layers.push(field.rule);
    }
    admit(rules.layers.len(), 256, "metal fill layers")?;
    let def = request
        .input_def
        .as_deref()
        .map(|path| DefDesign::read(path, limits))
        .transpose()?;
    let purposes = rules
        .layers
        .iter()
        .flat_map(|r| {
            [r.drawing(), r.dummy()]
                .into_iter()
                .chain(r.adjacent_layers.iter().map(|a| a.layer))
                .chain(r.exclusion_layers.iter().copied())
        })
        .chain(rules.boundary_layer)
        .collect::<BTreeSet<_>>();
    let scanned: BTreeSet<_> = purposes.union(&device_layers).copied().collect();
    if scanned.iter().any(|&GdsLayer(n, d)| n < 0 || d < 0) {
        return Err(invalid("negative metal fill GDS layer or datatype"));
    }
    admit(scanned.len(), 1024, "metal fill GDS purposes")?;
    let top = request
        .top
        .as_deref()
        .or(rules.top.as_deref())
        .or(def.as_ref().map(|d| d.top.as_str()));
    let mut layout = Layout::read(&request.input_gds, top, &scanned, limits)?;
    let die = if let Some(def) = &def {
        if def.top != layout.top_name() {
            return Err(invalid("DEF and GDS top names differ"));
        }
        let die = rescale_box(def.die, def.units, layout.units)?;
        if let Some(boundary) = rules.boundary_layer
            && die != layout.die(Some(boundary))?
        {
            return Err(invalid("DEF and GDS die boundaries differ"));
        }
        die
    } else {
        layout.die(rules.boundary_layer)?
    };

    let mut names = BTreeSet::new();
    let mut drawing_layers = BTreeSet::new();
    for rule in &mut rules.layers {
        rule.validate(
            rules.dbu_per_micron.unwrap_or(layout.units),
            layout.units,
            limits,
        )?;
        if !names.insert(&rule.name) || !drawing_layers.insert(rule.layer) {
            return Err(invalid("duplicate metal fill name or drawing layer"));
        }
    }
    rules.layers.sort_unstable_by_key(LayerRule::drawing);
    let preserve_macros = rules.layers.iter().any(|r| r.respect_macro_keepout);
    let mut def_keepouts = Vec::new();
    let mut macro_cells = if preserve_macros {
        rules.macro_cells
    } else {
        BTreeSet::new()
    };
    if preserve_macros && !request.macro_lefs.is_empty() {
        let units = def.as_ref().map_or(layout.units, |d| d.units);
        let mut lefs = Vec::new();
        for path in &request.macro_lefs {
            let doc = read_lef(path, units, limits)?;
            for m in doc.macros.iter().filter(|m| is_block(m.class.as_deref())) {
                if def.is_none() {
                    macro_cells.insert(m.name.clone());
                    macro_cells.extend(m.foreign.iter().map(|f| f.name.clone()));
                }
            }
            lefs.push(doc);
        }
        if let Some(def) = &def {
            def_keepouts = macro_footprints(def, &lefs)?
                .into_iter()
                .map(|b| rescale_box(b, def.units, layout.units))
                .collect::<Result<_>>()?;
        }
    }
    let envelope = if field_layer.is_some() {
        // With no recognizable device footprint there is no proven margin.
        Some(Shape::Rect(
            layout
                .field_envelope(&device_layers, &purposes)?
                .unwrap_or(die),
        ))
    } else {
        None
    };
    let mut flat = layout.flatten(
        &FlattenOptions {
            macro_cells: &macro_cells,
            ..Default::default()
        },
        limits,
    )?;
    admit(
        flat.keepouts.len() + def_keepouts.len(),
        limits.max_shapes,
        "metal fill macro keepouts",
    )?;
    flat.keepouts.extend(def_keepouts);
    let keepouts: Vec<_> = flat.keepouts.iter().copied().map(Shape::Rect).collect();

    for rule in &rules.layers {
        if rule.dummy() != rule.drawing() && !flat.layer(rule.dummy()).is_empty() {
            return Err(invalid(format!(
                "GDS already contains dummy fill on {}",
                rule.name
            )));
        }
    }
    let mut results = Vec::new();
    let mut layers = BTreeMap::new();
    let mut tile_count = 0;
    let mut field_fill = None;
    for rule in &rules.layers {
        let mut obstacles: Vec<_> = flat
            .layer(rule.drawing())
            .iter()
            .map(|s| (s, rule.same_layer_halo))
            .chain(
                rule.adjacent_layers
                    .iter()
                    .flat_map(|a| flat.layer(a.layer).iter().map(move |s| (s, a.halo))),
            )
            .chain(
                rule.exclusion_layers
                    .iter()
                    .flat_map(|&layer| flat.layer(layer).iter().map(|s| (s, rule.exclusion_halo))),
            )
            .collect();
        if rule.respect_macro_keepout {
            obstacles.extend(keepouts.iter().map(|s| (s, 0)));
        }
        if Some(rule.layer) == field_layer
            && let Some(boundary) = &envelope
        {
            obstacles.push((boundary, rule.same_layer_halo));
        }
        let (tiles, report) = fill_layer(
            rule,
            die,
            flat.layer(rule.drawing()),
            &obstacles,
            request.below_target,
            limits,
        )?;
        charge(
            &mut tile_count,
            tiles.len(),
            limits.max_output_tiles,
            "total metal fill tiles",
        )?;
        if Some(rule.layer) == field_layer {
            field_fill = Some(report);
        } else {
            layers.insert(format!("{}/{}", rule.layer, rule.dummy_datatype), report);
        }
        results.push((rule, tiles));
    }

    let (staged_gds, gds) = StagedOutput::stage(output)?;
    let identity_out = write_gds(gds, &staged_gds.target, &layout, &results, limits)?;
    // Field diffusion has no routing-layer counterpart. Keep it in GDS
    // and out of both DEF conductors and the RC extraction matrix.
    results.retain(|(rule, _)| Some(rule.layer) != field_layer);
    let tile_count = tile_count - field_fill.as_ref().map_or(0, |f| f.added_boxes);
    let fill_units = def.as_ref().map_or(layout.units, |d| d.units);
    let staged_def = if let Some(path) = fill_def {
        let (staged, file) = StagedOutput::stage(path)?;
        let identity = write_def_fills(
            file,
            &staged.target,
            &results,
            tile_count,
            [layout.units, fill_units],
            None,
            limits,
        )?;
        Some((staged, identity))
    } else {
        None
    };
    let staged_merged = if let Some(path) = merged {
        let (source, _) = crate::pdk::read_input(
            request.input_def.as_deref().expect("checked above"),
            limits.max_text_bytes,
            "DEF",
        )?;
        let parts = design_parts(&source)?;
        let (staged, file) = StagedOutput::stage(path)?;
        let identity = write_def_fills(
            file,
            &staged.target,
            &results,
            tile_count,
            [layout.units, fill_units],
            Some(parts),
            limits,
        )?;
        Some((staged, identity))
    } else {
        None
    };
    let files: Vec<_> = staged_def
        .iter()
        .chain(&staged_merged)
        .map(|(file, _)| file)
        .chain([&staged_gds])
        .collect();
    publish(&files)?;

    Ok(FillReport {
        schema: "rusteda.v1",
        command: "metal-fill",
        status: "written",
        top: layout.top_name().into(),
        dbu_per_micron: layout.units,
        die_dbu: die,
        input: layout.input,
        output: identity_out,
        def_dbu_per_micron: staged_def
            .as_ref()
            .or(staged_merged.as_ref())
            .map(|_| fill_units),
        filled_def: staged_merged.map(|(_, identity)| identity),
        def_fills: staged_def.map(|(_, identity)| identity),
        macro_keepouts: keepouts.len(),
        below_target: request.below_target,
        field_fill,
        layers,
    })
}

fn drawn_area(
    drawing: &[Shape],
    die: BoxDbu,
    limits: &ResourceLimits,
    work: &mut usize,
) -> Result<BigRational> {
    Ok(if drawing.iter().all(|s| matches!(s, Shape::Rect(_))) {
        let rects: Vec<_> = drawing
            .iter()
            .filter_map(|s| crate::geometry::intersection(s.bounding_box(), die))
            .collect();
        BigRational::from_integer(crate::geometry::Region::union_area(&rects, limits, work)?.into())
    } else {
        AreaIndex::new(drawing, limits, work)?.area_in(die, limits, work)?
    })
}

fn fill_layer(
    rule: &LayerRule,
    die: BoxDbu,
    drawing: &[Shape],
    obstacles: &[(&Shape, i64)],
    below_target: BelowTarget,
    limits: &ResourceLimits,
) -> Result<(Vec<BoxDbu>, LayerReport)> {
    let die_area = area(die);
    let mut work = 0;
    let drawing_area = drawn_area(drawing, die, limits, &mut work)?;
    if rule
        .max_density_pct
        .compare_area(&drawing_area, die_area)
        .is_gt()
    {
        return Err(Error::Input {
            code: "METAL_FILL_ABOVE_MAXIMUM",
            message: rule.name.clone(),
        });
    }
    let bounds = expanded(die, -rule.edge_halo);
    let tile_area = i128::from(rule.tile_width) * i128::from(rule.tile_height);
    let mut tiles = Vec::new();
    let mut phase = None;
    if rule.infill.is_some() {
        tiles = infill::generate(
            rule,
            drawing,
            die,
            obstacles,
            &drawing_area,
            limits,
            &mut work,
        )?;
        // A multi-pitch result has no single phase.
    } else if crate::geometry::valid(bounds)
        && !rule
            .min_density_pct
            .compare_area(&drawing_area, die_area)
            .is_gt()
    {
        let cap_area = rule.max_density_pct.area_at(die_area) - &drawing_area;
        let capacity = (cap_area / BigRational::from_integer(tile_area.into()))
            .to_integer()
            .to_usize()
            .unwrap_or(usize::MAX);
        if capacity > 0 {
            admit(
                obstacles.len().saturating_mul(rule.phase_offsets.len()),
                limits.max_work,
                "metal fill obstacle/phase work",
            )?;
            let candidates: Vec<_> = rule
                .phase_offsets
                .par_iter()
                .map(|&offset| -> Result<_> {
                    let offset = [
                        (offset[0] - rule.edge_halo).rem_euclid(rule.pitch_x),
                        (offset[1] - rule.edge_halo).rem_euclid(rule.pitch_y),
                    ];
                    let mut grid = Grid::new(bounds, rule, offset, limits)?;
                    let mut phase_work = 0;
                    for &(s, h) in obstacles {
                        grid.block(s, h, limits, &mut phase_work)?;
                    }
                    Ok((grid.available(), grid, phase_work))
                })
                .collect();
            let mut best = None;
            let mut count = 0;
            for candidate in candidates {
                let (available, grid, phase_work) = candidate?;
                charge(
                    &mut work,
                    phase_work,
                    limits.max_work,
                    "metal fill phase rasterization",
                )?;
                if available > count {
                    best = Some(grid);
                    count = available;
                }
            }
            if let Some(grid) = best {
                phase = Some(grid.phase);
                let count = count.min(capacity);
                admit(count, limits.max_output_tiles, "metal fill output tiles")?;
                tiles.extend(grid.tiles().take(count));
            }
        }
    }
    let fill_area = tiles.iter().copied().map(area).sum::<i128>();
    let total = &drawing_area + BigRational::from_integer(fill_area.into());
    let below = rule.min_density_pct.compare_area(&total, die_area).is_lt();
    if below && below_target == BelowTarget::Refuse {
        return Err(Error::Input {
            code: "METAL_FILL_BELOW_GEOMETRIC_TARGET",
            message: rule.name.clone(),
        });
    }
    let report = LayerReport {
        name: rule.name.clone(),
        phase_dbu: phase,
        added_boxes: tiles.len(),
        geometric_coverage_pct: percent(&total, die_area),
        below_geometric_target: below,
        min_density_pct: rule.min_density_pct.as_f64(),
        max_density_pct: rule.max_density_pct.as_f64(),
        drawing: (&drawing_area).into(),
        fill_area_dbu2: fill_area,
    };
    Ok((tiles, report))
}

struct Grid {
    phase: [i64; 2],
    left: [i64; 2],
    bottom: i64,
    columns: [i64; 2],
    rows: i64,
    stride: usize,
    tile: [i64; 2],
    pitch: [i64; 2],
    blocked: Vec<u64>,
}

impl Grid {
    fn new(die: BoxDbu, r: &LayerRule, phase: [i64; 2], limits: &ResourceLimits) -> Result<Self> {
        let left = [die[0] + phase[0], die[0] + phase[0] + r.row_stagger];
        let bottom = die[1] + phase[1];
        let columns = left.map(|x| (1 + (die[2] - r.tile_width - x).div_euclid(r.pitch_x)).max(0));
        let rows = (1 + (die[3] - r.tile_height - bottom).div_euclid(r.pitch_y)).max(0);
        let stride = columns[0] as usize;
        let len = stride
            .checked_mul(rows as usize)
            .ok_or_else(|| Error::Budget("fill grid size".into()))?;
        admit(len, limits.max_tiles_per_phase, "fill tiles per phase")?;
        Ok(Self {
            phase,
            left,
            bottom,
            columns,
            rows,
            stride,
            tile: [r.tile_width, r.tile_height],
            pitch: [r.pitch_x, r.pitch_y],
            blocked: vec![0; len.div_ceil(64)],
        })
    }

    fn block(
        &mut self,
        shape: &Shape,
        halo: i64,
        limits: &ResourceLimits,
        work: &mut usize,
    ) -> Result<()> {
        charge(work, 1, limits.max_work, "metal fill obstacle scan")?;
        if self.stride == 0 || self.rows == 0 {
            return Ok(());
        }
        let [lx, ly, ux, uy] = expanded(shape.bounding_box(), halo);
        let columns = [0, 1].map(|parity| {
            overlapping_grid(
                lx,
                ux,
                self.left[parity],
                self.tile[0],
                self.pitch[0],
                self.columns[parity],
            )
        });
        if columns.iter().all(|range| range.is_empty()) {
            return Ok(());
        }
        let rows = overlapping_grid(ly, uy, self.bottom, self.tile[1], self.pitch[1], self.rows);
        charge(
            work,
            (rows.end - rows.start).max(0) as usize,
            limits.max_work,
            "metal fill raster rows",
        )?;
        for row in rows {
            let columns = columns[row as usize % 2].clone();
            if columns.is_empty() {
                continue;
            }
            let start = row as usize * self.stride + columns.start as usize;
            let end = row as usize * self.stride + columns.end as usize;
            match shape {
                Shape::Rect(_) => {
                    let first = start / 64;
                    let last = (end - 1) / 64;
                    charge(
                        work,
                        last - first + 1,
                        limits.max_work,
                        "metal fill rectangle rasterization",
                    )?;
                    let lo = u64::MAX << (start % 64);
                    let hi = u64::MAX >> (63 - (end - 1) % 64);
                    if first == last {
                        self.blocked[first] |= lo & hi;
                    } else {
                        self.blocked[first] |= lo;
                        self.blocked[last] |= hi;
                        self.blocked[first + 1..last].fill(u64::MAX);
                    }
                }
                Shape::Polygon(_) => {
                    charge(
                        work,
                        end - start,
                        limits.max_work,
                        "metal fill polygon rasterization",
                    )?;
                    for (col, i) in columns.zip(start..end) {
                        if !self.is_blocked(i)
                            && shape.overlaps_box(
                                expanded(self.rect(row, col), halo),
                                limits,
                                work,
                            )?
                        {
                            self.blocked[i / 64] |= 1 << (i % 64);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn is_blocked(&self, index: usize) -> bool {
        self.blocked[index / 64] & (1 << (index % 64)) != 0
    }

    fn rect(&self, row: i64, col: i64) -> BoxDbu {
        let x = self.left[row as usize % 2] + col * self.pitch[0];
        let y = self.bottom + row * self.pitch[1];
        [x, y, x + self.tile[0], y + self.tile[1]]
    }

    fn available(&self) -> usize {
        let slots = ((self.rows + 1) / 2) * self.columns[0] + (self.rows / 2) * self.columns[1];
        slots as usize
            - self
                .blocked
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum::<usize>()
    }

    fn tiles(&self) -> impl Iterator<Item = BoxDbu> + '_ {
        (0..self.rows).flat_map(move |row| {
            (0..self.columns[row as usize % 2]).filter_map(move |col| {
                let open = !self.is_blocked(row as usize * self.stride + col as usize);
                open.then(|| self.rect(row, col))
            })
        })
    }
}

/// Candidate origins p for which p < hi and lo < p + size.
fn overlapping_grid(
    lo: i64,
    hi: i64,
    origin: i64,
    size: i64,
    pitch: i64,
    count: i64,
) -> std::ops::Range<i64> {
    let start = (1 + (lo - size - origin).div_euclid(pitch)).max(0);
    let end = (1 + (hi - 1 - origin).div_euclid(pitch)).min(count);
    start..end
}

type LayerTiles<'a> = (&'a LayerRule, Vec<BoxDbu>);

fn write_gds(
    file: std::fs::File,
    path: &Path,
    layout: &Layout,
    results: &[LayerTiles<'_>],
    limits: &ResourceLimits,
) -> Result<FileIdentity> {
    let mut writer = GdsWriter::new(
        BufWriter::with_capacity(
            256 << 10,
            Hashing {
                inner: file,
                hasher: Sha256::new(),
            },
        ),
        limits.max_output_bytes,
        limits.max_output_records,
    );
    let (source, length) = crate::open_bounded(&layout.input.path, limits.gds.max_bytes as u64)?;
    if length != layout.input.bytes {
        return Err(invalid("input GDS length changed before streamout"));
    }
    let mut source = Hashing {
        inner: BufReader::with_capacity(256 << 10, source),
        hasher: Sha256::new(),
    };
    const HEADER_BYTES: usize = 6;
    const DATE_BYTES: usize = 28;
    let first_structure = layout.library.structures[0].source.start;
    writer.raw_from(&mut source, HEADER_BYTES)?;
    source.read_exact(&mut [0; DATE_BYTES])?;
    writer.record(&Record {
        rtype: rt::BGNLIB,
        payload: Payload::I16(FIXED_DATES.to_vec()),
    })?;
    writer.raw_from(&mut source, first_structure - HEADER_BYTES - DATE_BYTES)?;
    for (i, cell) in layout.library.structures.iter().enumerate() {
        let bytes = cell.source.len();
        if i != layout.top {
            writer.raw_from(&mut source, bytes)?;
            continue;
        }
        source.read_exact(&mut [0; DATE_BYTES])?;
        writer.record(&Record {
            rtype: rt::BGNSTR,
            payload: Payload::I16(FIXED_DATES.to_vec()),
        })?;
        writer.raw_from(&mut source, bytes - DATE_BYTES - 4)?;
        for (rule, tiles) in results {
            for &[lx, ly, ux, uy] in tiles {
                let cvt = |x| {
                    i32::try_from(x).map_err(|_| invalid("fill tile out of GDS coordinate range"))
                };
                writer.rectangle(
                    rule.layer,
                    rule.dummy_datatype,
                    [cvt(lx)?, cvt(ly)?, cvt(ux)?, cvt(uy)?],
                )?;
            }
        }
        writer.raw_from(&mut source, 4)?; // ENDSTR
    }
    writer.raw_from(&mut source, 4)?; // ENDLIB
    let used = layout
        .library
        .structures
        .last()
        .expect("at least the top structure")
        .source
        .end as u64
        + 4;
    let trailing = length - used;
    let read = std::io::copy(
        &mut source.by_ref().take(trailing + 1),
        &mut std::io::sink(),
    )?;
    if read != trailing || format!("{:x}", source.hasher.finalize()) != layout.input.sha256 {
        return Err(invalid("input GDS bytes changed during streamout"));
    }
    let bytes = writer.bytes_written();
    let hashing = writer
        .into_inner()?
        .into_inner()
        .map_err(|e| e.into_error())?;
    hashing.inner.sync_all()?;
    Ok(FileIdentity {
        path: path.into(),
        sha256: format!("{:x}", hashing.hasher.finalize()),
        bytes,
    })
}

fn write_def_fills(
    file: std::fs::File,
    path: &Path,
    results: &[LayerTiles<'_>],
    count: usize,
    [gds_units, def_units]: [u32; 2],
    design: Option<(&str, &str)>,
    limits: &ResourceLimits,
) -> Result<FileIdentity> {
    let mut out = BufWriter::new(Hashing {
        inner: file,
        hasher: Sha256::new(),
    });
    let mut bytes = 0;
    let mut write = |line: &str| -> Result<()> {
        charge(
            &mut bytes,
            line.len(),
            limits.max_text_bytes as usize,
            "DEF fills output bytes",
        )?;
        out.write_all(line.as_bytes())?;
        Ok(())
    };
    if let Some((before, _)) = design {
        write(before)?;
        if !before.ends_with('\n') {
            write("\n")?;
        }
    }
    write(&format!("FILLS {count} ;\n"))?;
    for (rule, tiles) in results {
        let name = rustroad_core::def_name(&rule.name);
        for tile in tiles {
            let [lx, ly, ux, uy] = rescale_box(*tile, gds_units, def_units)?;
            if uy <= ly || (uy - ly) % 2 != 0 {
                return Err(invalid(
                    "fill height must be positive and even in DEF units",
                ));
            }
            write(&format!(
                "- LAYER {name} RECT ( {lx} {ly} ) ( {ux} {uy} ) ;\n"
            ))?;
        }
    }
    write("END FILLS\n")?;
    if let Some((_, after)) = design {
        write(after)?;
    }
    let hashing = out.into_inner().map_err(|e| e.into_error())?;
    hashing.inner.sync_all()?;
    Ok(FileIdentity {
        path: path.into(),
        sha256: format!("{:x}", hashing.hasher.finalize()),
        bytes: bytes as u64,
    })
}

use crate::layout_input::design_parts;

fn publish(files: &[&StagedOutput]) -> Result<()> {
    for (i, file) in files.iter().enumerate() {
        if let Err(e) = file.publish() {
            for prior in files[..i].iter().rev() {
                prior.unpublish()?;
            }
            return Err(e);
        }
    }
    for file in files {
        StagedOutput::sync_parent(&file.target)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::intersection;

    fn rule(text: &str) -> LayerRule {
        let mut layer = serde_json::from_str::<Rules>(text)
            .unwrap()
            .layers
            .remove(0);
        layer
            .validate(1000, 1000, &ResourceLimits::default())
            .unwrap();
        layer
    }

    #[test]
    fn drawing_purpose_is_opt_in_and_original_metal_blocks_sky_fill() {
        let mut r = rule(include_str!(
            "../../../fixtures/pdk/sky130-metal-fill-rules.json"
        ));
        assert_eq!(r.drawing(), r.dummy());
        let obstacle = Shape::Rect([2000, 2000, 9000, 9000]);
        let halo = r.same_layer_halo;
        let (boxes, _) = fill_layer(
            &r,
            [0, 0, 20000, 20000],
            std::slice::from_ref(&obstacle),
            &[(&obstacle, halo)],
            BelowTarget::Emit,
            &ResourceLimits::default(),
        )
        .unwrap();
        assert!(!boxes.is_empty());
        assert!(
            boxes
                .iter()
                .all(|&b| intersection(expanded(b, halo), obstacle.bounding_box()).is_none())
        );
        r.allow_same_drawing_purpose = false;
        assert!(r.validate(1000, 1000, &ResourceLimits::default()).is_err());
    }

    #[test]
    fn secondary_and_edge_growth_fill_narrow_channels_without_crossing_halos() {
        let r = rule(include_str!(
            "../../../fixtures/pdk/ihp-metal-fill-rules.json"
        ));
        let die = [0, 0, 28400, 28400];
        // Periodic obstructions leave alternating full and partial tracks.
        let shapes: Vec<_> = (0..10)
            .map(|i| Shape::Rect([i * 2840, 0, i * 2840 + 180, 28400]))
            .collect();
        let obs: Vec<_> = shapes.iter().map(|s| (s, 450)).collect();
        let (boxes, report) = fill_layer(
            &r,
            die,
            &shapes,
            &obs,
            BelowTarget::Emit,
            &ResourceLimits::default(),
        )
        .unwrap();
        assert!(report.geometric_coverage_pct >= 35.0, "{report:?}");
        assert!(
            boxes
                .iter()
                .any(|b| b[2] - b[0] == 1000 || b[3] - b[1] == 1000)
        );
        assert!(boxes.iter().any(|b| b[2] - b[0] != b[3] - b[1]));
        for (i, &b) in boxes.iter().enumerate() {
            assert!(b[3] > b[1] && (b[3] - b[1]) % 2 == 0);
            assert!(
                shapes
                    .iter()
                    .all(|s| intersection(expanded(b, 450), s.bounding_box()).is_none())
            );
            assert!(
                boxes[..i]
                    .iter()
                    .all(|&old| intersection(expanded(b, 420), old).is_none())
            );
        }
    }

    #[test]
    fn filled_def_round_trip_and_duplicate_section_rejection() {
        let source = "DESIGN chip ;\nUNITS DISTANCE MICRONS 1000 ;\nEND DESIGN\n";
        let (before, after) = design_parts(source).unwrap();
        let merged =
            format!("{before}FILLS 1 ;\n- LAYER M1 RECT ( 1 2 ) ( 3 6 ) ;\nEND FILLS\n{after}");
        let mut seen = Vec::new();
        assert_eq!(
            crate::layout_input::visit_def_fills(&merged, "chip", 2000, 2, |name, b| {
                seen.push((name.to_owned(), b));
                Ok(())
            })
            .unwrap(),
            1
        );
        assert_eq!(seen, vec![("M1".to_owned(), [2, 4, 6, 12])]);
        assert!(design_parts(&merged).is_err());
        assert!(design_parts(before).is_err());
        assert!(design_parts(&format!("{source}END DESIGN\n")).is_err());
        assert!(
            crate::layout_input::visit_def_fills(
                "FILLS 1 ; END FILLS",
                "chip",
                1000,
                2,
                |_, _| Ok(())
            )
            .is_err()
        );
    }
}
