// SPDX-License-Identifier: Apache-2.0

use crate::Result;
use crate::geometry::{
    AreaIndex, BoxDbu, COORD_LIMIT, ExactArea, Percent, Region, ResourceLimits, admit, area,
    charge, checked_box, expanded, intersection, invalid, percent,
};
use crate::layout_input::{DefDesign, FlattenOptions, Layout, read_json, read_lef};
use num_rational::BigRational;
use rayon::prelude::*;
use rustroad_formats::{gdsmap::GdsLayer, lef::parse_micron_dbu};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub struct UtilizationRequest {
    pub def: PathBuf,
    pub lefs: Vec<PathBuf>,
    pub floorplan: PathBuf,
    pub max_percent: u8,
    pub top: Option<String>,
}

#[derive(Deserialize)]
struct Floorplan {
    #[serde(default)]
    top: Option<String>,
    die_um: [Box<RawValue>; 4],
    macro_halo_um: Box<RawValue>,
    macros: BTreeMap<String, MacroPlacement>,
}

#[derive(Deserialize)]
struct MacroPlacement {
    cell: String,
    location_um: [Box<RawValue>; 2],
    orientation: String,
}

#[derive(Debug, Serialize)]
pub struct UtilizationReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub mode: &'static str,
    pub status: &'static str,
    pub max_percent: u8,
    pub final_nonfiller_utilization_percent: f64,
    pub macro_inclusive_core_utilization_percent: f64,
    pub area_dbu2: UtilizationArea,
    pub dbu_per_um: u32,
    pub component_count: usize,
    pub masters: BTreeMap<String, usize>,
    pub placement_region: &'static str,
    pub region_um: [Box<RawValue>; 4],
    pub macro_halo_um: Box<RawValue>,
    pub class_area_dbu2: BTreeMap<&'static str, i128>,
    pub class_count: BTreeMap<&'static str, usize>,
    pub excluded_gap_fill_masters: Vec<String>,
    pub definition: &'static str,
}

#[derive(Debug, Serialize)]
pub struct UtilizationArea {
    pub core: i128,
    pub macros: i128,
    pub macro_halos_inclusive: i128,
    pub available: i128,
    pub final_nonfiller_standard_cells: i128,
    pub reported_separately_filler_decap: i128,
}

const CLASSES: [&str; 7] = [
    "macro", "filler", "tap", "endcap", "antenna", "tie", "logic",
];

fn class(s: Option<&str>) -> &'static str {
    let tokens = s.unwrap_or_default().split_whitespace().collect::<Vec<_>>();
    for (name, group) in [
        ("BLOCK", "macro"),
        ("SPACER", "filler"),
        ("WELLTAP", "tap"),
        ("ENDCAP", "endcap"),
        ("ANTENNACELL", "antenna"),
        ("TIEHIGH", "tie"),
        ("TIELOW", "tie"),
    ] {
        if tokens.iter().any(|token| token.eq_ignore_ascii_case(name)) {
            return group;
        }
    }
    "logic"
}

fn microns(value: &RawValue, units: u32) -> Result<i64> {
    let text = value.get();
    let string;
    let raw = if text.starts_with('"') {
        string = serde_json::from_str::<String>(text)?;
        string.as_str()
    } else {
        text
    };
    let value = parse_micron_dbu(raw, units).map_err(|e| invalid(e.to_string()))?;
    if !(-COORD_LIMIT..=COORD_LIMIT).contains(&value) {
        return Err(invalid("floorplan coordinate out of DBU range"));
    }
    Ok(value)
}

pub fn check_utilization(
    request: &UtilizationRequest,
    limits: &ResourceLimits,
) -> Result<UtilizationReport> {
    if !(1..=95).contains(&request.max_percent) || request.lefs.is_empty() {
        return Err(invalid(
            "utilization needs a maximum in 1..=95 and at least one LEF",
        ));
    }
    admit(
        request.lefs.len(),
        limits.max_input_files,
        "utilization LEF files",
    )?;
    let def = DefDesign::read(&request.def, limits)?;
    let floor: Floorplan = read_json(&request.floorplan, limits)?;
    if request.top.as_ref().is_some_and(|top| top != &def.top)
        || floor.top.as_ref().is_some_and(|top| top != &def.top)
    {
        return Err(invalid("DEF_TOP: DEF and reference top names differ"));
    }
    let [lx, ly, ux, uy] = &floor.die_um;
    let die = checked_box([
        microns(lx, def.units)?,
        microns(ly, def.units)?,
        microns(ux, def.units)?,
        microns(uy, def.units)?,
    ])?;
    if die != def.die {
        return Err(invalid(format!(
            "DEF_DIE_DIFFERS_FROM_REFERENCE_CONFIGURATION: {:?} vs {die:?}",
            def.die
        )));
    }
    let die_area = area(die);
    let halo = microns(&floor.macro_halo_um, def.units)?;
    if halo < 0 {
        return Err(invalid("negative floorplan macro halo"));
    }
    let mut masters = BTreeMap::new();
    for path in &request.lefs {
        for m in read_lef(path, def.units, limits)?.macros {
            let category = class(m.class.as_deref());
            admit(
                masters.len() + 1,
                limits.max_shapes,
                "utilization LEF master count",
            )?;
            if masters.insert(m.name.clone(), (m.size, category)).is_some() {
                return Err(invalid(format!("LEF_DUPLICATE_MASTER: {}", m.name)));
            }
        }
    }
    if masters.is_empty() {
        return Err(invalid("LEF_EMPTY: no macro or standard-cell footprints"));
    }
    let mut areas = BTreeMap::from(CLASSES.map(|c| (c, 0i128)));
    let mut counts = BTreeMap::from(CLASSES.map(|c| (c, 0usize)));
    let mut by_master = BTreeMap::<String, usize>::new();
    let mut macro_count = 0;
    let mut boxes = Vec::new();
    for (name, component) in &def.components {
        let &(size, kind) = masters
            .get(&component.master)
            .ok_or_else(|| invalid(format!("COMPONENT_WITHOUT_LEF: {}", component.master)))?;
        let [w, h] = size;
        if !(1..=COORD_LIMIT).contains(&w) || !(1..=COORD_LIMIT).contains(&h) {
            return Err(invalid("LEF_FOOTPRINT: invalid or out-of-range dimensions"));
        }
        *areas.get_mut(kind).expect("known cell class") += i128::from(w) * i128::from(h);
        *counts.get_mut(kind).expect("known cell class") += 1;
        *by_master.entry(component.master.clone()).or_default() += 1;
        if kind == "macro" {
            macro_count += 1;
            let want = floor
                .macros
                .get(name)
                .ok_or_else(|| invalid(format!("MACRO_INSTANCE_SET_DIFFERS: {name}")))?;
            let [x, y] = &want.location_um;
            if component.master != want.cell
                || component.orientation != want.orientation
                || component.at != [microns(x, def.units)?, microns(y, def.units)?]
            {
                return Err(invalid(format!("MACRO_PLACEMENT_DIFFERS: {name}")));
            }
            let bbox = expanded(component.footprint(size)?, halo);
            boxes.push(
                intersection(bbox, die)
                    .ok_or_else(|| invalid(format!("MACRO_OUTSIDE_DIE: {name}")))?,
            );
        }
    }
    if macro_count != floor.macros.len() {
        return Err(invalid("MACRO_INSTANCE_SET_DIFFERS"));
    }
    let reserved = Region::from_rects(&boxes, limits)?.area();
    let available = die_area - reserved;
    if available <= 0 {
        return Err(invalid("AVAILABLE_AREA: macro halos cover the die"));
    }
    let occupied = ["tap", "endcap", "antenna", "tie", "logic"]
        .iter()
        .map(|k| areas[k])
        .sum::<i128>();
    let occupancy = BigRational::from_integer(occupied.into());
    let maximum = Percent::from_whole(request.max_percent).expect("validated percentage");
    let status = if maximum.compare_area(&occupancy, available).is_gt() {
        "failed"
    } else {
        "passed"
    };
    let macro_area = areas["macro"];
    let excluded_gap_fill_masters = by_master
        .keys()
        .filter(|name| masters[*name].1 == "filler")
        .cloned()
        .collect();
    Ok(UtilizationReport {
        schema: "rusteda.v1",
        command: "check-density",
        mode: "utilization",
        status,
        max_percent: request.max_percent,
        final_nonfiller_utilization_percent: percent(&occupancy, available),
        macro_inclusive_core_utilization_percent: percent(
            &BigRational::from_integer((occupied + macro_area).into()),
            die_area,
        ),
        area_dbu2: UtilizationArea {
            core: die_area,
            macros: macro_area,
            macro_halos_inclusive: reserved,
            available,
            final_nonfiller_standard_cells: occupied,
            reported_separately_filler_decap: areas["filler"],
        },
        dbu_per_um: def.units,
        component_count: def.components.len(),
        masters: by_master,
        placement_region: "die of the reference configuration",
        region_um: floor.die_um,
        macro_halo_um: floor.macro_halo_um,
        class_area_dbu2: areas,
        class_count: counts,
        excluded_gap_fill_masters,
        definition: "all final cell footprint except LEF class SPACER (fill, decap) and LEF class BLOCK (macros), divided by the die minus the union of the macro halo boxes; classes read from the LEF, DBU from the DEF",
    })
}

pub struct DensityRequest {
    pub gds: PathBuf,
    pub rules: PathBuf,
    pub top: Option<String>,
    pub window_dbu: Option<[i64; 2]>,
    pub step_dbu: Option<[i64; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    schema: String,
    #[serde(default)]
    top: Option<String>,
    #[serde(default)]
    die_dbu: Option<BoxDbu>,
    #[serde(default)]
    boundary_layer: Option<GdsLayer>,
    #[serde(default)]
    window_dbu: Option<Dimensions>,
    #[serde(default)]
    step_dbu: Option<Dimensions>,
    layers: Vec<LayerRule>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
enum Dimensions {
    Square(i64),
    Rectangular([i64; 2]),
}

impl Dimensions {
    fn axes(self) -> [i64; 2] {
        match self {
            Self::Square(size) => [size; 2],
            Self::Rectangular(size) => size,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LayerNumber {
    Number(i16),
    Pair(GdsLayer),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerRule {
    name: String,
    #[serde(default)]
    layer: Option<LayerNumber>,
    #[serde(default)]
    datatype: Option<i16>,
    #[serde(default)]
    datatypes: Vec<i16>,
    #[serde(default)]
    purposes: Vec<GdsLayer>,
    min_pct: Percent,
    max_pct: Percent,
}

impl LayerRule {
    fn purposes(&mut self) -> Result<()> {
        let single = self.datatypes.is_empty();
        match (&self.layer, self.datatype, self.purposes.is_empty(), single) {
            (Some(LayerNumber::Number(n)), d, true, true) => {
                self.purposes.push(GdsLayer(*n, d.unwrap_or(0)));
            }
            (Some(LayerNumber::Number(n)), None, true, false) => {
                self.purposes
                    .extend(self.datatypes.iter().map(|&d| GdsLayer(*n, d)));
            }
            (Some(LayerNumber::Pair(p)), None, true, true) => self.purposes.push(*p),
            (None, None, false, true) => {}
            _ => {
                return Err(invalid(format!(
                    "use layer with datatype(s) or use purposes for {}",
                    self.name
                )));
            }
        }
        self.purposes.sort_unstable();
        if self.purposes.windows(2).any(|p| p[0] == p[1])
            || self.purposes.iter().any(|&GdsLayer(n, d)| n < 0 || d < 0)
        {
            return Err(invalid(format!(
                "invalid or duplicate density purpose on {}",
                self.name
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct DensityReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub mode: &'static str,
    pub status: &'static str,
    pub top: String,
    pub dbu_per_micron: u32,
    pub die_dbu: BoxDbu,
    pub window_dbu: [i64; 2],
    pub step_dbu: [i64; 2],
    pub layers: BTreeMap<String, LayerDensity>,
}

#[derive(Debug, Serialize)]
pub struct LayerDensity {
    pub status: &'static str,
    pub purposes: Vec<GdsLayer>,
    pub min_pct: f64,
    pub max_pct: f64,
    pub whole_die: Window,
    pub window_count: usize,
    pub below_min_windows: usize,
    pub above_max_windows: usize,
    pub worst_min_window: Window,
    pub worst_max_window: Window,
}

#[derive(Debug, Serialize)]
pub struct Window {
    pub bbox_dbu: BoxDbu,
    pub density_pct: f64,
    pub window_area_dbu2: i128,
    #[serde(flatten)]
    metal: ExactArea,
    pub status: &'static str,
}

impl Window {
    fn new(frame: BoxDbu, drawn: &BigRational, rule: &LayerRule) -> Self {
        let total = area(frame);
        let status = if rule.min_pct.compare_area(drawn, total).is_lt() {
            "below_min"
        } else if rule.max_pct.compare_area(drawn, total).is_gt() {
            "above_max"
        } else {
            "passed"
        };
        Self {
            bbox_dbu: frame,
            density_pct: percent(drawn, total),
            window_area_dbu2: total,
            metal: drawn.into(),
            status,
        }
    }
}

pub fn check_density(request: &DensityRequest, limits: &ResourceLimits) -> Result<DensityReport> {
    let mut rules: Rules = read_json(&request.rules, limits)?;
    if rules.schema != "rustroad.density-rules.v1"
        || rules.layers.is_empty()
        || (rules.die_dbu.is_some() && rules.boundary_layer.is_some())
    {
        return Err(invalid("invalid density rules schema or die definition"));
    }
    admit(rules.layers.len(), 256, "density layers")?;
    let window_dbu = request
        .window_dbu
        .or(rules.window_dbu.map(Dimensions::axes))
        .ok_or_else(|| invalid("gds-window mode needs --window-dbu or window_dbu in the rules"))?;
    let step_dbu = request
        .step_dbu
        .or(rules.step_dbu.map(Dimensions::axes))
        .ok_or_else(|| invalid("gds-window mode needs --step-dbu or step_dbu in the rules"))?;
    if window_dbu
        .into_iter()
        .chain(step_dbu)
        .any(|n| !(1..=COORD_LIMIT).contains(&n))
    {
        return Err(invalid("window and step dimensions must be positive DBU"));
    }
    let mut names = BTreeSet::new();
    let mut purposes = BTreeSet::new();
    for layer in &mut rules.layers {
        if layer.name.is_empty() || layer.min_pct > layer.max_pct {
            return Err(invalid("invalid density layer name or limits"));
        }
        layer.purposes()?;
        if !names.insert(&layer.name) {
            return Err(invalid("duplicate density layer name"));
        }
        purposes.extend(layer.purposes.iter().copied());
    }
    purposes.extend(rules.boundary_layer);
    admit(purposes.len(), 256, "density GDS purposes")?;
    let layout = Layout::read(
        &request.gds,
        request.top.as_deref().or(rules.top.as_deref()),
        &purposes,
        limits,
    )?;
    let die = match rules.die_dbu {
        Some(frame) => checked_box(frame)?,
        None => layout.die(rules.boundary_layer)?,
    };
    let windows = window_grid(die, window_dbu, step_dbu, limits)?;
    let flattened = layout.flatten(&FlattenOptions::default(), limits)?;
    let mut layers = BTreeMap::new();
    let mut work = 0;
    for rule in rules.layers {
        let shapes = rule
            .purposes
            .iter()
            .flat_map(|&layer| flattened.layer(layer));
        let index = AreaIndex::new(shapes, limits, &mut work)?;
        let whole = index.area_in(die, limits, &mut work)?;
        let whole_die = Window::new(die, &whole, &rule);
        let mut min_window: Option<(BoxDbu, BigRational)> = None;
        let mut max_window: Option<(BoxDbu, BigRational)> = None;
        let (mut below_min_windows, mut above_max_windows) = (0, 0);
        let low = rule.min_pct.area_at(area(windows[0]));
        let high = rule.max_pct.area_at(area(windows[0]));
        // Bound scratch and check the cumulative work cap between batches.
        // Indexed collection keeps extrema and input errors in row-major order.
        for batch in windows.chunks(128) {
            let measured: Vec<_> = batch
                .par_iter()
                .map(|&frame| {
                    let mut work = 0;
                    index
                        .area_in(frame, limits, &mut work)
                        .map(|area| (area, work))
                })
                .collect();
            for (&frame, sample) in batch.iter().zip(measured) {
                let (sample, cost) = sample?;
                charge(
                    &mut work,
                    1 + cost,
                    limits.max_work,
                    "density sliding-window queries",
                )?;
                below_min_windows += usize::from(sample < low);
                above_max_windows += usize::from(sample > high);
                if min_window.as_ref().is_none_or(|(_, a)| sample < *a) {
                    min_window = Some((frame, sample.clone()));
                }
                if max_window.as_ref().is_none_or(|(_, a)| sample > *a) {
                    max_window = Some((frame, sample));
                }
            }
        }
        let (min_frame, min_area) = min_window.expect("grid always has a window");
        let (max_frame, max_area) = max_window.expect("grid always has a window");
        let status =
            if below_min_windows == 0 && above_max_windows == 0 && whole_die.status == "passed" {
                "passed"
            } else {
                "failed"
            };
        layers.insert(
            rule.name.clone(),
            LayerDensity {
                status,
                purposes: rule.purposes.clone(),
                min_pct: rule.min_pct.as_f64(),
                max_pct: rule.max_pct.as_f64(),
                whole_die,
                window_count: windows.len(),
                below_min_windows,
                above_max_windows,
                worst_min_window: Window::new(min_frame, &min_area, &rule),
                worst_max_window: Window::new(max_frame, &max_area, &rule),
            },
        );
    }
    Ok(DensityReport {
        schema: "rusteda.v1",
        command: "check-density",
        mode: "gds-window",
        status: if layers.values().all(|l| l.status == "passed") {
            "passed"
        } else {
            "failed"
        },
        top: layout.top_name().into(),
        dbu_per_micron: layout.units,
        die_dbu: die,
        window_dbu,
        step_dbu,
        layers,
    })
}

fn window_grid(
    die: BoxDbu,
    size: [i64; 2],
    step: [i64; 2],
    limits: &ResourceLimits,
) -> Result<Vec<BoxDbu>> {
    let size = [size[0].min(die[2] - die[0]), size[1].min(die[3] - die[1])];
    let last = [die[2] - size[0], die[3] - size[1]];
    let count = [0, 1].map(|i| {
        let span = last[i] - die[i];
        1 + span / step[i] + i64::from(span % step[i] != 0)
    });
    let count_total = (count[0] as usize).saturating_mul(count[1] as usize);
    admit(count_total, limits.max_windows, "sliding-window count")?;
    let mut out = Vec::with_capacity(count_total);
    for row in 0..count[1] {
        let y = (die[1] + row * step[1]).min(last[1]);
        for col in 0..count[0] {
            let x = (die[0] + col * step[0]).min(last[0]);
            out.push([x, y, x + size[0], y + size[1]]);
        }
    }
    Ok(out)
}
