// SPDX-License-Identifier: Apache-2.0
//! Lower a validated physical workspace snapshot into the common PDN geometry.

use super::geometry::{center, clamp, union, valid_box};
use super::{
    Bounds, InstanceSpec, MESH_SCHEMA, MeshSpec, MetalRect, PadSpec, PdnMesh, PinTap, Point,
    SegmentSpec, SupplyPinSpec, ViaSpec, extract_mesh,
};
use crate::tech::IrTech;
use crate::{IrLimits, Result, charge, check_limit, invalid};
use rustroad_core::connectivity::{Geometry, PinUse};
use rustroad_core::power::RailPolarity;
use rustroad_core::{Rect, placed_orientation_for, transform_rect};
use rustroad_formats::lef::{LefGeometry, LefVia};
use rustroad_workspace::geometry::{ResourceLimits, polygon_slabs};
use rustroad_workspace::pdk::PhysicalBundle;
use rustroad_workspace::{Snapshot, Stage};
use std::collections::{BTreeMap, BTreeSet};

/// Read the retained special-net geometry and placed pin shapes from a single
/// locked HEAD. Both placed and routed revisions retain the same supply state.
pub fn extract_workspace_pdn(
    snapshot: &Snapshot,
    net: &str,
    tech: &IrTech,
    source_override: Option<&[PadSpec]>,
    limits: &IrLimits,
) -> Result<PdnMesh> {
    let metadata = snapshot.metadata();
    let design = &metadata.design;
    let bundle = metadata
        .physical
        .as_ref()
        .filter(|_| metadata.stage == Stage::Placed)
        .ok_or_else(|| {
            invalid("IR analysis requires a placed workspace with physical supply geometry")
        })?;
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| invalid("workspace has no supply configuration"))?;
    let state = bundle
        .state
        .as_ref()
        .ok_or_else(|| invalid("workspace has no placed supply grid"))?;
    let ground = if net == cfg.power_net {
        false
    } else if net == cfg.ground_net {
        true
    } else {
        match net {
            "VDD" => false,
            "VSS" => true,
            _ => {
                return Err(invalid(format!(
                    "{net} is not a configured workspace supply net"
                )));
            }
        }
    };
    let (polarity, pin_use, primary, actual_net) = if ground {
        (
            RailPolarity::Ground,
            PinUse::Ground,
            &cfg.ground_pin,
            &cfg.ground_net,
        )
    } else {
        (
            RailPolarity::Power,
            PinUse::Power,
            &cfg.power_pin,
            &cfg.power_net,
        )
    };
    check_limit(design.cells.len(), limits.max_instances, "placed instances")?;
    check_limit(
        state.supply.wires.len(),
        limits.max_shapes.saturating_mul(2),
        "workspace supply wires",
    )?;
    check_limit(
        state.supply.vias.len(),
        limits.max_vias.saturating_mul(2),
        "workspace supply vias",
    )?;
    let segments = state
        .supply
        .wires
        .iter()
        .filter(|w| w.polarity == polarity)
        .map(|w| SegmentSpec {
            layer: w.layer.clone(),
            start: w.start,
            end: w.end,
            width_dbu: w.width,
        })
        .collect();
    let via_defs: BTreeMap<_, _> = bundle
        .technology
        .vias
        .iter()
        .map(|via| (via.name.as_str(), via))
        .collect();
    let layer_types: BTreeMap<_, _> = bundle
        .technology
        .layers
        .iter()
        .map(|layer| (layer.name.as_str(), layer.kind.as_deref()))
        .collect();
    let mut vias = Vec::new();
    let mut definitions = BTreeMap::new();
    let mut via_taps: BTreeMap<&str, Vec<Point>> = BTreeMap::new();
    for via in state
        .supply
        .vias
        .iter()
        .filter(|via| via.polarity == polarity)
    {
        let definition = via_defs
            .get(via.name.as_str())
            .ok_or_else(|| invalid(format!("workspace via {} lacks a LEF definition", via.name)))?;
        let fixed = match definitions.entry(via.name.as_str()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(fixed_via(definition, &layer_types, tech)?)
            }
        };
        let [lower, upper] = fixed.metals;
        via_taps.entry(lower).or_default().push(via.at);
        via_taps.entry(upper).or_default().push(via.at);
        vias.push(ViaSpec {
            at_dbu: via.at,
            lower: lower.into(),
            upper: upper.into(),
            cut: fixed.rule.into(),
            cuts: fixed.cuts,
            bbox_dbu: Some(translate(fixed.cut_bounds, via.at)?),
        });
    }
    for taps in via_taps.values_mut() {
        taps.sort_unstable();
        taps.dedup();
    }
    let mut rectangles = Vec::new();
    let mut pads = Vec::new();
    for port in state.supply.ports.iter().filter(|p| p.polarity == polarity) {
        let bbox_dbu = bounds(port.rect);
        rectangles.push(MetalRect {
            layer: port.layer.clone(),
            bbox_dbu,
        });
        pads.push(PadSpec {
            at_dbu: center(bbox_dbu),
            layer: port.layer.clone(),
            voltage_v: None,
            r_pkg_ohm: 0.0,
        });
    }
    let mut builder = PinGeometry {
        tech,
        via_taps,
        rectangles: &mut rectangles,
        limits,
        work: 0,
        polygon_limits: ResourceLimits {
            max_work: limits.max_geometry_work,
            max_region_items: limits.max_shapes,
            ..ResourceLimits::default()
        },
    };
    let instances =
        builder.placed_instances(snapshot, bundle, pin_use, primary, &cfg.rail_layer)?;
    let spec = MeshSpec {
        schema: MESH_SCHEMA.into(),
        net: actual_net.clone(),
        is_ground: ground,
        dbu_per_micron: design.units_per_micron,
        segments,
        rectangles,
        vias,
        pads,
        instances,
    };
    extract_mesh(&spec, tech, source_override, limits)
}

struct PinGeometry<'a> {
    tech: &'a IrTech,
    via_taps: BTreeMap<&'a str, Vec<Point>>,
    rectangles: &'a mut Vec<MetalRect>,
    limits: &'a IrLimits,
    polygon_limits: ResourceLimits,
    work: usize,
}

impl PinGeometry<'_> {
    fn placed_instances(
        &mut self,
        snapshot: &Snapshot,
        bundle: &PhysicalBundle,
        use_: PinUse,
        primary: &str,
        rail_layer: &str,
    ) -> Result<Vec<InstanceSpec>> {
        let design = &snapshot.metadata().design;
        let mut instances = Vec::with_capacity(design.cells.len());
        for (i, (cell, placed)) in design.cells.iter().zip(snapshot.records()).enumerate() {
            let master =
                &bundle.connectivity.masters[bundle.connectivity.instance_masters[i] as usize];
            let is_macro = cell.fixed.is_some();
            let orientation = placed_orientation_for(design, cell, &placed)
                .map_err(|e| invalid(e.to_string()))?;
            let bbox_dbu = translate([0, 0, placed.width, placed.height], [placed.x, placed.y])?;
            let mut pins = Vec::new();
            for pin in master
                .pins
                .iter()
                .filter(|p| p.use_ == use_ && (is_macro || p.name == primary))
            {
                let mut taps = Vec::new();
                for shape in pin.ports.iter().flatten() {
                    charge(
                        &mut self.work,
                        1,
                        self.limits.max_geometry_work,
                        "workspace supply shapes",
                    )?;
                    let (layer, shape_rects) = match shape {
                        Geometry::Rect { layer, rect }
                            if self.uses_layer(layer, is_macro, rail_layer) =>
                        {
                            (layer, vec![*rect])
                        }
                        Geometry::Polygon { layer, points }
                            if self.uses_layer(layer, is_macro, rail_layer) =>
                        {
                            let rects = polygon_slabs(points, &self.polygon_limits, &mut self.work)
                                .map_err(|e| invalid(format!("{}.{}: {e}", cell.name, pin.name)))?;
                            (layer, rects)
                        }
                        _ => continue,
                    };
                    for b in shape_rects {
                        let r = transform_rect(
                            Rect {
                                lx: b[0],
                                ly: b[1],
                                ux: b[2],
                                uy: b[3],
                            },
                            placed.x,
                            placed.y,
                            placed.width,
                            placed.height,
                            orientation,
                        )
                        .map_err(|e| invalid(e.to_string()))?;
                        let bbox = bounds(r);
                        if is_macro {
                            check_limit(
                                self.rectangles.len() + 1,
                                self.limits.max_shapes,
                                "macro supply rectangles",
                            )?;
                            self.rectangles.push(MetalRect {
                                layer: layer.clone(),
                                bbox_dbu: bbox,
                            });
                        }
                        let at_dbu = clamp(center(bbox_dbu), bbox);
                        taps.push(PinTap {
                            layer: layer.clone(),
                            at_dbu,
                            bbox_dbu: Some(bbox),
                        });
                    }
                }
                if is_macro {
                    // A fixed macro can have multiple observed straps on its
                    // supply pin. Assign current to those physical accesses.
                    let mut physical_taps = BTreeSet::new();
                    for tap in &taps {
                        let r = tap.bbox_dbu.expect("workspace pin rectangle");
                        if let Some(points) = self.via_taps.get(tap.layer.as_str()) {
                            let lo = points.partition_point(|p| p[0] < r[0]);
                            let hi = points.partition_point(|p| p[0] <= r[2]);
                            charge(
                                &mut self.work,
                                hi - lo,
                                self.limits.max_geometry_work,
                                "macro via access lookup",
                            )?;
                            for &xy in &points[lo..hi] {
                                if clamp(xy, r) == xy {
                                    physical_taps.insert((tap.layer.as_str(), xy));
                                }
                            }
                        }
                    }
                    if !physical_taps.is_empty() {
                        taps = physical_taps
                            .into_iter()
                            .map(|(layer, at_dbu)| PinTap {
                                layer: layer.into(),
                                at_dbu,
                                bbox_dbu: None,
                            })
                            .collect();
                    }
                }
                pins.push(SupplyPinSpec {
                    name: pin.name.clone(),
                    taps,
                });
            }
            if pins.is_empty() && !is_macro {
                pins.push(SupplyPinSpec {
                    name: primary.into(),
                    taps: Vec::new(),
                });
            }
            instances.push(InstanceSpec {
                name: cell.name.clone(),
                bbox_dbu,
                pins,
                is_macro,
                is_decap: master.name.to_ascii_lowercase().contains("decap"),
                decap_f: None,
            });
        }
        Ok(instances)
    }

    fn uses_layer(&self, layer: &str, is_macro: bool, rail_layer: &str) -> bool {
        if is_macro {
            self.tech.layers.contains_key(layer)
        } else {
            layer == rail_layer
        }
    }
}

struct FixedVia<'a> {
    metals: [&'a str; 2],
    rule: &'a str,
    cuts: u32,
    cut_bounds: Bounds,
}

fn fixed_via<'a>(
    via: &'a LefVia,
    layer_types: &BTreeMap<&str, Option<&str>>,
    tech: &IrTech,
) -> Result<FixedVia<'a>> {
    let mut metals = BTreeSet::new();
    let mut cut_layers = BTreeSet::new();
    let mut cut_shapes = BTreeSet::new();
    for shape in &via.geometries {
        let layer = match shape {
            LefGeometry::Rect { layer, .. } | LefGeometry::Polygon { layer, .. } => layer.as_str(),
        };
        match layer_types.get(layer).copied().flatten() {
            Some("ROUTING") => {
                metals.insert(layer);
            }
            Some("CUT") => {
                cut_layers.insert(layer);
                let cut = match shape {
                    LefGeometry::Rect { rect, .. } => *rect,
                    LefGeometry::Polygon { points, .. } => {
                        rustroad_workspace::geometry::bounds(points)
                            .ok_or_else(|| invalid("empty LEF via cut"))?
                    }
                };
                if !valid_box(cut) {
                    return Err(invalid(format!(
                        "via {} has invalid cut geometry",
                        via.name
                    )));
                }
                cut_shapes.insert(cut);
            }
            _ => {}
        }
    }
    if metals.len() != 2 || cut_layers.len() != 1 || cut_shapes.is_empty() {
        return Err(invalid(format!(
            "via {} needs two routing layers and one cut layer",
            via.name
        )));
    }
    let mut metals = metals.into_iter();
    let metal_pair = [metals.next().unwrap(), metals.next().unwrap()];
    let cut = cut_layers.pop_first().unwrap();
    let rule = if tech.vias.contains_key(via.name.as_str()) {
        &via.name
    } else {
        cut
    };
    let cuts =
        u32::try_from(cut_shapes.len()).map_err(|_| invalid("LEF via cut count overflow"))?;
    let cut_bounds = cut_shapes
        .into_iter()
        .reduce(union)
        .expect("nonempty via cuts");
    Ok(FixedVia {
        metals: metal_pair,
        rule,
        cuts,
        cut_bounds,
    })
}

fn bounds(rect: Rect) -> Bounds {
    [rect.lx, rect.ly, rect.ux, rect.uy]
}

fn translate(mut b: Bounds, [x, y]: Point) -> Result<Bounds> {
    for (coord, delta) in b.iter_mut().zip([x, y, x, y]) {
        *coord = coord
            .checked_add(delta)
            .ok_or_else(|| invalid("workspace coordinate overflow"))?;
    }
    Ok(b)
}
