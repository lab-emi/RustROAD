// SPDX-License-Identifier: Apache-2.0
//! LEF 5.8 macro abstracts and input/inout pin antenna presence checks.
#![deny(unsafe_code)]

use crate::gds::{FileIdentity, destination, identity};
use crate::geometry::{
    BoxDbu, COORD_LIMIT, Region, ResourceLimits, admit, charge, checked_box, core_box, expanded,
    intersection, invalid, polygon_slabs,
};
use crate::layout_input::{is_block, parse_lef, read_lef};
use crate::layout_output::StagedOutput;
use crate::pdk::{PhysicalBundle, read_input};
use crate::{Error, Result, Snapshot, Stage};
use rustroad_core::connectivity::{Direction, Geometry, PinOwner, PinUse};
use rustroad_core::power::RailPolarity;
use rustroad_core::routing::{Wire, wire_rect};
use rustroad_core::{Limits, Placed};
use rustroad_formats::lef::{LefDocument, LefGeometry, LefLayer, PinAntennaKind};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize)]
pub struct ExportReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub status: &'static str,
    pub revision: String,
    pub top: String,
    pub dbu_per_micron: u32,
    pub die_origin_dbu: [i64; 2],
    pub routing_status: &'static str,
    pub pins: usize,
    pub obstruction_rectangles: usize,
    pub missing_sidewall_thickness_layers: BTreeSet<String>,
    pub output: FileIdentity,
}

pub fn export_lef(
    workspace: &Path,
    out: &Path,
    workspace_limits: &Limits,
    limits: &ResourceLimits,
) -> Result<ExportReport> {
    let snapshot = crate::read(workspace, workspace_limits)?;
    let (text, mut report) = export_snapshot(&snapshot, limits)?;
    let bundle = snapshot
        .metadata()
        .physical
        .as_ref()
        .expect("checked physical export");
    let inputs: Vec<_> = bundle.sources.iter().map(|s| s.path.as_path()).collect();
    let target = destination(workspace, out, &inputs)?;
    let (staged, mut file) = StagedOutput::stage(target)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    staged.replace()?;
    report.output = identity(&staged.target, text.as_bytes());
    Ok(report)
}

type LayerBoxes<'a> = BTreeMap<&'a str, Vec<BoxDbu>>;
type LayerRegions<'a> = BTreeMap<&'a str, Region>;
type TerminalAreas<'a> = [BTreeMap<Option<&'a str>, i128>; 2];

struct AbstractPin<'a> {
    net: u32,
    direction: Direction,
    use_: PinUse,
    shapes: LayerRegions<'a>,
}

struct NetAntenna<'a> {
    areas: TerminalAreas<'a>,
    metal: BTreeMap<&'a str, (i128, Option<i128>)>,
    cut: BTreeMap<&'a str, i128>,
}

fn export_snapshot(snapshot: &Snapshot, limits: &ResourceLimits) -> Result<(String, ExportReport)> {
    snapshot.require_routes()?;
    let meta = snapshot.metadata();
    let design = &meta.design;
    let bundle = meta
        .physical
        .as_ref()
        .filter(|b| b.state.is_some() && meta.stage == Stage::Placed)
        .ok_or_else(|| invalid("export-lef needs a placed PDK workspace with physical ports"))?;
    let die = checked_box(core_box(design.die_area))?;
    let units = design.units_per_micron;
    let technology = pinned_lef(bundle, "technology_lef", units, limits)?;
    let cells = pinned_lef(bundle, "cell_lef", units, limits)?;
    let thickness: BTreeMap<_, _> = [&technology, &cells]
        .into_iter()
        .flat_map(|d| &d.antenna.layers)
        .filter_map(|a| a.thickness.map(|t| (a.layer.as_str(), t)))
        .collect();
    let layer_table: HashMap<_, _> = bundle
        .technology
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l))
        .collect();

    let mut collector = Collector::new(limits);
    let mut pins = collect_pins(bundle, &mut collector)?;
    collector.collect_routes(bundle, &layer_table)?;
    collector.collect_cells(bundle, design, snapshot.records())?;
    let Collector {
        obs,
        per_net,
        mut work,
        ..
    } = collector;
    let mut signals = BTreeMap::new();
    for pin in pins.values_mut().filter(|pin| !pin.use_.is_supply()) {
        // With separate ports on one net, retain the original independent
        // access shapes to avoid assigning one landing to several pins.
        signals
            .entry(pin.net)
            .and_modify(|p| *p = None)
            .or_insert(Some(pin));
    }
    let mut net_antenna = BTreeMap::new();
    let terminal_areas = terminal_areas(bundle, [&technology, &cells], per_net.keys().copied());
    let mut missing_thickness = BTreeSet::new();
    for (net, layers) in per_net {
        let mut antenna = NetAntenna {
            areas: terminal_areas.get(&net).cloned().unwrap_or_default(),
            metal: BTreeMap::new(),
            cut: BTreeMap::new(),
        };
        for (name, boxes) in layers {
            let layer = find_layer(&layer_table, name)?;
            let union = Region::from_rects(&boxes, limits)?;
            let area = union.area();
            if let Some(Some(pin)) = signals.get_mut(&net)
                && let Some(port) = pin.shapes.get_mut(name)
            {
                *port = pin_landing(port, &union, layer, limits, &mut work)?;
            }
            match layer.kind.as_deref() {
                Some("CUT") => {
                    antenna.cut.insert(name, area);
                }
                Some("ROUTING") => {
                    let side = if let Some(&t) = thickness.get(name) {
                        Some(union.perimeter() * i128::from(t))
                    } else {
                        missing_thickness.insert(name.to_string());
                        None
                    };
                    antenna.metal.insert(name, (area, side));
                }
                _ => {}
            }
        }
        net_antenna.insert(net, antenna);
    }

    let access_regions = port_regions(&pins, limits)?;

    let origin = [die[0], die[1]];
    let mut out = BoundedLef::new(limits.max_text_bytes as usize);
    let result = (|| -> Result<usize> {
        let top = lef_name(&design.name)?;
        writeln!(
            out,
            "VERSION 5.8 ;\nBUSBITCHARS \"[]\" ;\nDIVIDERCHAR \"/\" ;"
        )?;
        writeln!(out, "UNITS\n  DATABASE MICRONS {units} ;\nEND UNITS")?;
        writeln!(
            out,
            "MACRO {top}\n  CLASS BLOCK ;\n  FOREIGN {top} 0 0 ;\n  ORIGIN 0 0 ;"
        )?;
        let w = decimal(i128::from(die[2] - die[0]), i128::from(units))?;
        let h = decimal(i128::from(die[3] - die[1]), i128::from(units))?;
        writeln!(out, "  SIZE {w} BY {h} ;\n  SYMMETRY X Y R90 ;")?;
        for (&name, pin) in &pins {
            let name = lef_name(name)?;
            writeln!(
                out,
                "  PIN {name}\n    DIRECTION {} ;\n    USE {} ;",
                pin.direction.def(),
                pin.use_.def()
            )?;
            if let Some(data) = net_antenna.get(&pin.net) {
                write_antenna(&mut out, data, units)?;
            }
            writeln!(out, "    PORT")?;
            for (&layer, region) in &pin.shapes {
                writeln!(out, "      LAYER {} ;", lef_name(layer)?)?;
                for rect in region.rectangles() {
                    out.rect(rect, origin, units)?;
                }
            }
            writeln!(out, "    END\n  END {name}")?;
        }
        let mut count = 0;
        writeln!(out, "  OBS")?;
        for (layer, boxes) in obs {
            let mut r = Region::from_rects(&boxes, limits)?;
            if let Some(p) = access_regions.get(layer) {
                r = r.subtract(p, limits, &mut work)?;
            }
            if r.is_empty() {
                continue;
            }
            writeln!(out, "      LAYER {} ;", lef_name(layer)?)?;
            let rects = r.rectangles();
            charge(
                &mut count,
                rects.len(),
                limits.max_region_items,
                "LEF obstruction rectangles",
            )?;
            for rect in rects {
                out.rect(rect, origin, units)?;
            }
        }
        writeln!(out, "  END\nEND {top}\nEND LIBRARY")?;
        Ok(count)
    })();

    let obstruction_rectangles = result?;
    // Use the ordinary reader's limits before publishing. Any geometry or
    // antenna value that the reader cannot consume is an export error.
    let parsed = parse_lef(&out.text, units, limits)?;
    if !parsed.antenna.unsupported.is_empty() {
        return Err(invalid(
            "exported LEF has antenna properties outside the supported LEF representation",
        ));
    }
    let report = ExportReport {
        schema: "rusteda.v1",
        command: "export-lef",
        status: "written",
        revision: meta.revision.clone(),
        top: design.name.clone(),
        dbu_per_micron: units,
        die_origin_dbu: origin,
        routing_status: match bundle.routing.as_ref().map(|r| r.scope) {
            None => "placed",
            Some(crate::routing::RouteScope::Clock) => "clock_only",
            Some(crate::routing::RouteScope::All) => "routed",
        },
        pins: pins.len(),
        obstruction_rectangles,
        missing_sidewall_thickness_layers: missing_thickness,
        output: FileIdentity {
            path: PathBuf::new(),
            sha256: String::new(),
            bytes: 0,
        },
    };
    Ok((out.text, report))
}

/// Add the connected metal in one local routing-width/spacing neighborhood
/// to the signal landing. The adjoining segment belongs to the pin's net and
/// would otherwise be an anonymous spacing obstacle to a parent route.
fn pin_landing(
    port: &Region,
    metal: &Region,
    layer: &LefLayer,
    limits: &ResourceLimits,
    work: &mut usize,
) -> Result<Region> {
    let margin = layer
        .width
        .unwrap_or(0)
        .saturating_add(layer.spacing.unwrap_or(0))
        .clamp(0, COORD_LIMIT);
    let bounds = expanded(port.bounding_box().expect("nonempty port"), margin)
        .map(|x| x.clamp(-COORD_LIMIT, COORD_LIMIT));
    let local = Region::from_rects(&[bounds], limits)?.intersect(metal, limits, work)?;
    let mut boxes = Vec::new();
    for piece in local.components(false, limits, work)? {
        if !piece.intersect(port, limits, work)?.is_empty() {
            boxes.extend(piece.strips());
        }
    }
    Region::from_rects(&boxes, limits)
}

fn port_regions<'a>(
    pins: &BTreeMap<&str, AbstractPin<'a>>,
    limits: &ResourceLimits,
) -> Result<LayerRegions<'a>> {
    let mut used = 0;
    let mut by_layer = BTreeMap::<_, (Vec<BoxDbu>, i128)>::new();
    for pin in pins.values() {
        for (&layer, region) in &pin.shapes {
            let (boxes, area) = by_layer.entry(layer).or_default();
            let rects = region.rectangles();
            charge(
                &mut used,
                rects.len(),
                limits.max_shapes,
                "LEF output pin rectangles",
            )?;
            boxes.extend(rects);
            *area += region.area();
        }
    }
    let mut access = BTreeMap::new();
    for (layer, (boxes, total)) in by_layer {
        let union = Region::from_rects(&boxes, limits)?;
        if union.area() != total {
            return Err(invalid(format!(
                "top-level port rectangles collide on {layer}"
            )));
        }
        access.insert(layer, union);
    }
    Ok(access)
}

fn pinned_lef(
    bundle: &PhysicalBundle,
    role: &str,
    units: u32,
    limits: &ResourceLimits,
) -> Result<LefDocument> {
    let pin = bundle
        .sources
        .iter()
        .find(|s| s.role == role)
        .ok_or_else(|| invalid(format!("workspace has no imported {role}")))?;
    let (text, read) = read_input(&pin.path, limits.max_text_bytes, role)?;
    if pin.sha256 != read.sha256 {
        return Err(invalid(format!(
            "{} no longer matches imported LEF",
            pin.path.display()
        )));
    }
    parse_lef(&text, units, limits)
}

fn find_layer<'a>(table: &HashMap<&str, &'a LefLayer>, name: &str) -> Result<&'a LefLayer> {
    table
        .get(name)
        .copied()
        .ok_or_else(|| invalid(format!("physical layer {name} has no LEF definition")))
}

struct Collector<'a, 'l> {
    limits: &'l ResourceLimits,
    used: usize,
    work: usize,
    obs: LayerBoxes<'a>,
    per_net: BTreeMap<u32, LayerBoxes<'a>>,
}

impl<'a, 'l> Collector<'a, 'l> {
    fn new(limits: &'l ResourceLimits) -> Self {
        Self {
            limits,
            used: 0,
            work: 0,
            obs: BTreeMap::new(),
            per_net: BTreeMap::new(),
        }
    }

    fn obstacle(&mut self, layer: &'a str, rect: BoxDbu, net: Option<u32>) -> Result<()> {
        charge(
            &mut self.used,
            1,
            self.limits.max_shapes,
            "LEF physical source shapes",
        )?;
        let rect = checked_box(rect)?;
        self.obs.entry(layer).or_default().push(rect);
        if let Some(shapes) = net.and_then(|n| self.per_net.get_mut(&n)) {
            shapes.entry(layer).or_default().push(rect);
        }
        Ok(())
    }

    fn pin_shape(&mut self, layer: &'a str, region: &Region, net: u32) -> Result<()> {
        let rects = region.rectangles();
        charge(
            &mut self.used,
            rects.len(),
            self.limits.max_shapes,
            "LEF pin shapes",
        )?;
        self.per_net
            .entry(net)
            .or_default()
            .entry(layer)
            .or_default()
            .extend(rects);
        Ok(())
    }

    fn collect_routes(
        &mut self,
        bundle: &'a PhysicalBundle,
        layers: &HashMap<&str, &'a LefLayer>,
    ) -> Result<()> {
        let vias: HashMap<_, _> = bundle
            .technology
            .vias
            .iter()
            .map(|v| (v.name.as_str(), v))
            .collect();
        let via =
            |collector: &mut Self, name: &str, at: [i64; 2], net: Option<u32>| -> Result<()> {
                let v = vias
                    .get(name)
                    .ok_or_else(|| invalid(format!("missing fixed LEF via {name}")))?;
                for g in &v.geometries {
                    let (layer, rects) = match g {
                        LefGeometry::Rect { layer, rect } => (layer, vec![*rect]),
                        LefGeometry::Polygon { layer, points } => (
                            layer,
                            polygon_slabs(points, collector.limits, &mut collector.work)?,
                        ),
                    };
                    for rect in rects {
                        let r = crate::gds::rect_of(rect);
                        let shifted = rustroad_core::routing::shifted(r, at)?;
                        collector.obstacle(layer, core_box(shifted), net)?;
                    }
                }
                Ok(())
            };
        if let Some(state) = &bundle.routing {
            let net = crate::routing::ExportNets::new(bundle);
            let resolved: Vec<_> = state
                .layers
                .iter()
                .map(|n| find_layer(layers, n))
                .collect::<Result<_>>()?;
            for wire in &state.routes.wires {
                let layer = resolved[wire.layer as usize];
                let width = layer
                    .width
                    .ok_or_else(|| invalid(format!("{} has no routing WIDTH", layer.name)))?;
                self.obstacle(
                    &layer.name,
                    core_box(wire_rect(wire, width)?),
                    Some(net.of(wire.net)?),
                )?;
            }
            for patch in &state.routes.patches {
                let layer = resolved[patch.layer as usize];
                self.obstacle(&layer.name, core_box(patch.rect), Some(net.of(patch.net)?))?;
            }
            for v in &state.routes.vias {
                via(
                    self,
                    &state.via_names[v.kind as usize],
                    v.at,
                    Some(net.of(v.net)?),
                )?;
            }
        }
        let supply_net = |name: &str| {
            bundle
                .connectivity
                .nets
                .iter()
                .position(|n| n.name == name)
                .map(|i| i as u32)
        };
        let (power, ground) = bundle.config.as_ref().map_or((None, None), |c| {
            (supply_net(&c.power_net), supply_net(&c.ground_net))
        });
        let supply = |polarity| match polarity {
            RailPolarity::Power => power,
            RailPolarity::Ground => ground,
        };
        let state = bundle.state.as_ref().expect("placed physical state");
        for wire in &state.supply.wires {
            let w = Wire {
                net: 0,
                layer: 0,
                start: wire.start,
                end: wire.end,
            };
            self.obstacle(
                &wire.layer,
                core_box(wire_rect(&w, wire.width)?),
                supply(wire.polarity),
            )?;
        }
        for v in &state.supply.vias {
            via(self, &v.name, v.at, supply(v.polarity))?;
        }
        Ok(())
    }

    fn collect_cells(
        &mut self,
        bundle: &'a PhysicalBundle,
        design: &rustroad_core::Design,
        records: impl Iterator<Item = Placed>,
    ) -> Result<()> {
        // Decompose once per master, even when thousands of instances share it.
        let mut templates = Vec::new();
        let mut items = 0;
        for m in &bundle.connectivity.masters {
            let mut rects = Vec::new();
            for g in &m.obstructions {
                let (layer, pieces) = match g {
                    Geometry::Rect { layer, rect } => (layer, vec![*rect]),
                    Geometry::Polygon { layer, points } => {
                        (layer, polygon_slabs(points, self.limits, &mut self.work)?)
                    }
                };
                charge(
                    &mut items,
                    pieces.len(),
                    self.limits.max_shapes,
                    "LEF obstruction templates",
                )?;
                rects.extend(pieces.into_iter().map(|r| (layer.as_str(), r)));
            }
            templates.push(rects);
        }
        for (i, p) in records.enumerate() {
            let orientation = rustroad_core::placed_orientation_for(design, &design.cells[i], &p)?;
            for &(layer, rect) in &templates[bundle.connectivity.instance_masters[i] as usize] {
                let r = rustroad_core::transform_rect(
                    crate::gds::rect_of(rect),
                    p.x,
                    p.y,
                    p.width,
                    p.height,
                    orientation,
                )?;
                self.obstacle(layer, core_box(r), None)?;
            }
        }
        Ok(())
    }
}

fn collect_pins<'a>(
    bundle: &'a PhysicalBundle,
    collector: &mut Collector<'a, '_>,
) -> Result<BTreeMap<&'a str, AbstractPin<'a>>> {
    let state = bundle.state.as_ref().expect("placed physical state");
    let model = &bundle.connectivity;
    let signal: HashMap<_, _> = state.io_pins.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut pins = BTreeMap::new();
    for connection in &model.pins {
        let PinOwner::Port { port, bit } = connection.owner else {
            continue;
        };
        let p = &model.ports[port as usize];
        let name = p.bits[bit as usize].as_str();
        let net = connection
            .net
            .ok_or_else(|| invalid(format!("top-level port {name} has no net")))?;
        let mut layers = LayerBoxes::new();
        if p.use_.is_supply() {
            let polarity = if p.use_ == PinUse::Power {
                RailPolarity::Power
            } else {
                RailPolarity::Ground
            };
            for s in state.supply.ports.iter().filter(|s| s.polarity == polarity) {
                layers.entry(&s.layer).or_default().push(core_box(s.rect));
            }
            // Every mesh crossing is a source. Expose each top stripe once
            // rather than rescanning the entire grid for every landing.
            let mesh = bundle
                .config
                .as_ref()
                .is_some_and(|c| c.supply_mesh.is_some());
            for wire in state.supply.wires.iter().filter(|w| w.polarity == polarity) {
                let Some(boxes) = layers.get_mut(wire.layer.as_str()) else {
                    continue;
                };
                let line = Wire {
                    net,
                    layer: 0,
                    start: wire.start,
                    end: wire.end,
                };
                let r = core_box(wire_rect(&line, wire.width)?);
                if mesh || intersection(boxes[0], r).is_some() {
                    boxes.push(r);
                }
            }
        } else if let Some(s) = signal.get(name) {
            layers.entry(&s.layer).or_default().push(core_box(s.rect));
        }
        if layers.is_empty() {
            return Err(invalid(format!(
                "top-level port {name} has no physical geometry"
            )));
        }
        let mut shapes = LayerRegions::new();
        for (layer, rects) in layers {
            let region = Region::from_rects(&rects, collector.limits)?;
            collector.pin_shape(layer, &region, net)?;
            shapes.insert(layer, region);
        }
        if pins
            .insert(
                name,
                AbstractPin {
                    net,
                    direction: p.direction,
                    use_: model.nets[net as usize].effective_use(),
                    shapes,
                },
            )
            .is_some()
        {
            return Err(invalid(format!("duplicate top-level port {name}")));
        }
    }
    if pins.len() != model.ports.iter().map(|p| p.bits.len()).sum::<usize>() {
        return Err(invalid("top-level port and connection counts differ"));
    }
    Ok(pins)
}

fn terminal_areas<'a>(
    bundle: &PhysicalBundle,
    docs: [&'a LefDocument; 2],
    nets: impl Iterator<Item = u32>,
) -> BTreeMap<u32, TerminalAreas<'a>> {
    let model = &bundle.connectivity;
    let mut areas: BTreeMap<_, TerminalAreas<'a>> = nets.map(|n| (n, Default::default())).collect();
    let mut attrs = HashMap::<_, HashMap<_, _>>::new();
    for d in docs {
        for p in &d.antenna.pins {
            attrs
                .entry(p.macro_name.as_str())
                .or_default()
                .insert(p.pin.as_str(), &p.values);
        }
    }
    for p in &model.pins {
        let Some(sums) = p.net.and_then(|n| areas.get_mut(&n)) else {
            continue;
        };
        let PinOwner::Instance { instance, terminal } = p.owner else {
            continue;
        };
        let master = &model.masters[model.instance_masters[instance as usize] as usize];
        let pin = &master.pins[terminal as usize].name;
        if let Some(values) = attrs
            .get(master.name.as_str())
            .and_then(|p| p.get(pin.as_str()))
        {
            for v in *values {
                let kind = match v.kind {
                    PinAntennaKind::GateArea => 0,
                    PinAntennaKind::DiffArea => 1,
                    _ => continue,
                };
                *sums[kind].entry(v.layer.as_deref()).or_default() += i128::from(v.value);
            }
        }
    }
    areas
}

fn write_antenna(out: &mut BoundedLef, antenna: &NetAntenna<'_>, units: u32) -> Result<()> {
    let dbu2 = i128::from(units).pow(2);
    let mut statement = |key: &str, value: i128, layer: Option<&str>| -> Result<()> {
        i64::try_from(value)
            .map_err(|_| Error::Budget("LEF pin antenna area exceeds i64 DBU²".into()))?;
        let area = decimal(value, dbu2)?;
        if let Some(layer) = layer {
            writeln!(out, "    {key} {area} LAYER {} ;", lef_name(layer)?)?;
        } else {
            writeln!(out, "    {key} {area} ;")?;
        }
        Ok(())
    };
    for (key, values) in ["ANTENNAGATEAREA", "ANTENNADIFFAREA"]
        .into_iter()
        .zip(&antenna.areas)
    {
        for (&layer, &area) in values {
            statement(key, area, layer)?;
        }
    }
    for (&name, &(area, side)) in &antenna.metal {
        statement("ANTENNAPARTIALMETALAREA", area, Some(name))?;
        if let Some(side) = side {
            statement("ANTENNAPARTIALMETALSIDEAREA", side, Some(name))?;
        }
    }
    for (&name, &area) in &antenna.cut {
        statement("ANTENNAPARTIALCUTAREA", area, Some(name))?;
    }
    Ok(())
}

fn lef_name(name: &str) -> Result<Cow<'_, str>> {
    if !rustroad_core::valid_object_name(name) {
        return Err(invalid(format!("invalid LEF identifier {name:?}")));
    }
    let needs_escape = |c: char| matches!(c, '\\' | ';' | '#' | '"');
    if !name.chars().any(needs_escape) {
        return Ok(Cow::Borrowed(name));
    }
    let mut escaped = String::with_capacity(name.len() * 2);
    for c in name.chars() {
        if needs_escape(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    Ok(Cow::Owned(escaped))
}

fn decimal(value: i128, scale: i128) -> Result<String> {
    let magnitude = value.abs();
    let sign = if value < 0 { "-" } else { "" };
    let mut result = format!("{sign}{}", magnitude / scale);
    let mut remainder = magnitude % scale;
    if remainder != 0 {
        result.push('.');
        for _ in 0..38 {
            remainder *= 10;
            result.push(char::from(b'0' + (remainder / scale) as u8));
            remainder %= scale;
            if remainder == 0 {
                return Ok(result);
            }
        }
        return Err(invalid(
            "LEF DBU quantity has no finite decimal representation",
        ));
    }
    Ok(result)
}

struct BoundedLef {
    text: String,
    cap: usize,
}

impl BoundedLef {
    fn new(cap: usize) -> Self {
        Self {
            text: String::new(),
            cap,
        }
    }

    fn rect(&mut self, b: BoxDbu, origin: [i64; 2], units: u32) -> Result<()> {
        let f = |i: usize| {
            decimal(
                i128::from(b[i]) - i128::from(origin[i % 2]),
                i128::from(units),
            )
        };
        writeln!(
            self,
            "        RECT {} {} {} {} ;",
            f(0)?,
            f(1)?,
            f(2)?,
            f(3)?
        )?;
        Ok(())
    }
}

impl std::fmt::Write for BoundedLef {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.text.len().saturating_add(s.len()) > self.cap {
            return Err(std::fmt::Error);
        }
        self.text.push_str(s);
        Ok(())
    }
}

impl From<std::fmt::Error> for Error {
    fn from(_: std::fmt::Error) -> Self {
        Self::Budget("LEF output bytes".into())
    }
}

pub struct MacroAntennaRequest {
    pub lefs: Vec<PathBuf>,
    pub design_lef: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct MacroAntennaReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub status: &'static str,
    pub block_macros_checked: usize,
    pub pins_checked: usize,
    pub missing_properties: Vec<MissingProperty>,
}

#[derive(Debug, Serialize)]
pub struct MissingProperty {
    pub source: PathBuf,
    pub scope: &'static str,
    pub macro_name: String,
    pub pin: String,
    pub direction: String,
}

pub fn check_macro_antenna(
    workspace: Option<&Path>,
    request: &MacroAntennaRequest,
    workspace_limits: &Limits,
    limits: &ResourceLimits,
) -> Result<MacroAntennaReport> {
    admit(
        request.lefs.len() + usize::from(request.design_lef.is_some()),
        limits.max_input_files,
        "antenna LEF input files",
    )?;
    let mut report = MacroAntennaReport {
        schema: "rusteda.v1",
        command: "check-macro-antenna",
        status: "passed",
        block_macros_checked: 0,
        pins_checked: 0,
        missing_properties: Vec::new(),
    };
    // A micron grid for standalone LEFs that preserves typical sub-DBU
    // antenna areas even when the source's declared placement grid is coarser.
    let units = 1_000_000;
    if request.lefs.is_empty() {
        if let Some(path) = workspace {
            let snapshot =
                crate::read_with(path, workspace_limits, crate::ReadOptions { routes: false })?;
            let bundle = snapshot
                .metadata()
                .physical
                .as_ref()
                .ok_or_else(|| invalid("workspace has no imported cell LEF"))?;
            let source = bundle
                .sources
                .iter()
                .find(|s| s.role == "cell_lef")
                .ok_or_else(|| invalid("workspace has no imported cell LEF"))?;
            let doc = pinned_lef(bundle, "cell_lef", units, limits)?;
            check_document(&doc, &source.path, false, &mut report, limits)?;
        } else if request.design_lef.is_none() {
            return Err(invalid(
                "specify --lef, --design-lef, or a workspace with an imported cell LEF",
            ));
        }
    } else {
        for path in &request.lefs {
            check_document(
                &read_lef(path, units, limits)?,
                path,
                false,
                &mut report,
                limits,
            )?;
        }
    }
    if let Some(path) = &request.design_lef {
        check_document(
            &read_lef(path, units, limits)?,
            path,
            true,
            &mut report,
            limits,
        )?;
    }
    report.missing_properties.sort_unstable_by(|a, b| {
        (&a.source, a.scope, &a.macro_name, &a.pin).cmp(&(
            &b.source,
            b.scope,
            &b.macro_name,
            &b.pin,
        ))
    });
    if !report.missing_properties.is_empty() {
        report.status = "failed";
    }
    Ok(report)
}

fn check_document(
    doc: &LefDocument,
    source: &Path,
    design: bool,
    report: &mut MacroAntennaReport,
    limits: &ResourceLimits,
) -> Result<()> {
    if design && (doc.macros.len() != 1 || !is_block(doc.macros[0].class.as_deref())) {
        return Err(invalid("--design-lef needs exactly one CLASS BLOCK macro"));
    }
    let properties: BTreeSet<_> = doc
        .antenna
        .pins
        .iter()
        .filter(|p| {
            p.values
                .iter()
                .any(|v| matches!(v.kind, PinAntennaKind::GateArea | PinAntennaKind::DiffArea))
        })
        .map(|p| (p.macro_name.as_str(), p.pin.as_str()))
        .collect();
    for m in doc.macros.iter().filter(|m| is_block(m.class.as_deref())) {
        report.block_macros_checked += 1;
        for p in &m.pins {
            let Some(direction @ ("INPUT" | "INOUT")) = p.direction.as_deref() else {
                continue;
            };
            if matches!(p.use_.as_deref(), Some("POWER" | "GROUND")) {
                continue;
            }
            charge(
                &mut report.pins_checked,
                1,
                limits.max_shapes,
                "macro antenna pins checked",
            )?;
            if !properties.contains(&(m.name.as_str(), p.name.as_str())) {
                report.missing_properties.push(MissingProperty {
                    source: source.into(),
                    scope: if design { "design" } else { "library" },
                    macro_name: m.name.clone(),
                    pin: p.name.clone(),
                    direction: direction.into(),
                });
            }
        }
    }
    Ok(())
}
