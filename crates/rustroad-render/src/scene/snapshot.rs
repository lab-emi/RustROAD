// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Copy geometry out of the memory-mapped workspace. No renderer holds a snapshot.
use super::*;
use crate::overlays::{DiagnosticMarker, DiagnosticSeverity};
use rustroad_core::{
    connectivity::{Direction, Geometry, NetClass, PinOwner, PinUse},
    power::RailPolarity,
};
use rustroad_workspace::pdk::PhysicalBundle;

fn roles(p: &PhysicalBundle) -> HashMap<&str, CellRole> {
    let mut r = HashMap::new();
    if let Some(t) = &p.clock_tree {
        for s in &t.sinks {
            r.insert(s.instance.as_str(), CellRole::Sequential);
        }
        for n in t.leaf_masters.keys() {
            r.insert(n.as_str(), CellRole::ResizerEco);
        }
    }
    for n in &p.port_buffers {
        r.insert(n, CellRole::IoBuffer);
    }
    if let Some(report) = &p.input_buffers {
        for b in &report.buffers {
            r.insert(&b.name, CellRole::IoBuffer);
        }
    }
    if let Some(t) = &p.ties {
        for b in &t.bindings {
            r.insert(&b.instance, CellRole::Tie);
        }
    }
    for n in &p.generated_fillers {
        r.insert(n, CellRole::Filler);
    }
    for n in &p.generated_taps {
        r.insert(n, CellRole::Tap);
    }
    if let Some(t) = &p.clock_tree {
        for n in &t.buffers {
            r.insert(n, CellRole::ClockBuffer);
        }
    }
    r
}

fn geometry(g: &Geometry) -> Option<(&str, Rect)> {
    match g {
        Geometry::Rect {
            layer,
            rect: [lx, ly, ux, uy],
        } => Some((
            layer,
            Rect {
                lx: *lx,
                ly: *ly,
                ux: *ux,
                uy: *uy,
            },
        )),
        Geometry::Polygon { layer, points } => {
            Some((layer, points.iter().copied().map(point).reduce(union)?))
        }
    }
}
fn transform(c: &CellGlyph, r: Rect) -> Result<Rect, RenderError> {
    rustroad_core::transform_rect(
        r,
        c.rect.lx,
        c.rect.ly,
        c.rect.ux - c.rect.lx,
        c.rect.uy - c.rect.ly,
        c.orientation,
    )
    .map_err(|e| RenderError::Invalid(e.to_string()))
}
/// Extract typed placement, connectivity, routes and supply geometry from one revision.
pub fn extract_scene_from_snapshot(snapshot: &Snapshot) -> Result<RoadScene, RenderError> {
    if snapshot.routes_deferred() {
        return Err(RenderError::Invalid(
            "snapshot omitted route records".into(),
        ));
    }
    let meta = snapshot.metadata();
    let d = &meta.design;
    let mut s = RoadScene::empty(d.name.clone(), d.die_area, d.units_per_micron);
    s.revision.clone_from(&meta.revision);
    s.parent_revision.clone_from(&meta.parent_revision);
    s.stage = infer_stage(meta);
    s.core_area = d.core_area;
    s.site_width = d.site.width;
    s.site_height = d.site.height;
    let mut orientations = HashMap::new();
    for row in &d.rows {
        s.rows.push(Rect {
            lx: row.x_start,
            ly: row.y,
            ux: row.x_end,
            uy: row.y + d.site.height,
        });
        orientations.insert(row.y, row.orientation);
    }
    let p = meta.physical.as_ref();
    let known = p.map(roles).unwrap_or_default();
    s.cells.reserve(d.cells.len());
    for (i, (cell, rec)) in d.cells.iter().zip(snapshot.records()).enumerate() {
        let master = p.and_then(|p| {
            p.connectivity
                .instance_masters
                .get(i)
                .and_then(|&id| p.connectivity.masters.get(id as usize))
        });
        let (x, y, orientation) = cell.fixed.map_or_else(
            || {
                (
                    rec.x,
                    rec.y,
                    orientations.get(&rec.y).copied().unwrap_or_default(),
                )
            },
            |f| (f.x, f.y, f.orientation),
        );
        let class = master.and_then(|m| m.class.as_deref()).unwrap_or_default();
        let analog = master.is_some_and(|m| m.pins.iter().any(|pin| pin.use_ == PinUse::Analog));
        let role = classify(
            &cell.name,
            &cell.master,
            class,
            analog,
            cell.fixed.is_some() || cell.height > d.site.height.saturating_mul(2),
            known.get(cell.name.as_str()).copied().or_else(|| {
                let cfg = p?.config.as_ref()?;
                [&cfg.tie_high, &cfg.tie_low]
                    .iter()
                    .any(|tie| tie.cell == cell.master && tie.rail_input.is_none())
                    .then_some(CellRole::Tie)
            }),
        );
        let halo = cell.fixed.map_or(0, |f| f.halo);
        let c = CellGlyph {
            index: i as u32,
            name: cell.name.clone(),
            master: cell.master.clone(),
            role,
            rect: Rect {
                lx: x,
                ly: y,
                ux: x + cell.width,
                uy: y + cell.height,
            },
            orientation,
            fixed: cell.fixed.is_some(),
            halo,
            pin_count: master.map_or(0, |m| m.pins.len().min(u16::MAX as usize) as u16),
            is_virtual_abstract: role == CellRole::VirtualMacro,
        };
        if halo > 0
            && let Some(rect) = rustroad_core::fixed::envelope(cell)
                .map_err(|e| RenderError::Invalid(e.to_string()))?
        {
            s.blockages.push(BlockageRect {
                label: cell.name.clone(),
                rect,
                layer: None,
                is_halo: true,
            });
        }
        if let Some(m) = master {
            for (layer, r) in m.obstructions.iter().filter_map(geometry) {
                if s.blockages.len() >= 4_000_000 {
                    return Err(RenderError::Budget("master obstruction expansion".into()));
                }
                s.blockages.push(BlockageRect {
                    label: c.name.clone(),
                    rect: transform(&c, r)?,
                    layer: Some(layer.into()),
                    is_halo: false,
                });
            }
        }
        s.cells.push(c);
    }
    let mut incidence = Vec::new();
    if let Some(p) = p {
        for l in &p.technology.layers {
            if l.kind.as_deref() == Some("ROUTING") {
                s.layer(&l.name)?;
            }
        }
        if let Some(cfg) = &p.config {
            for &rect in &cfg.placement_blockages {
                s.blockages.push(BlockageRect {
                    label: "Placement".into(),
                    rect,
                    layer: None,
                    is_halo: false,
                });
            }
        }
        for (i, diag) in p.diagnostics.iter().enumerate() {
            if diag.code.to_ascii_lowercase().contains("drc") {
                s.qor.drc_markers += diag.occurrences;
            }
            s.overlays.diagnostics.push(DiagnosticMarker {
                id: format!("workspace:{i}"),
                category: diag.code.clone(),
                severity: DiagnosticSeverity::Warning,
                label: format!("{} ({}×)", diag.message, diag.occurrences),
                rect: d.core_area,
                instance: None,
                net: None,
                value: None,
            });
        }
        connectivity(&mut s, p, &mut incidence)?;
        routes(&mut s, p)?;
        supply(&mut s, p)?;
    }
    s.finish(&incidence);
    if let Some(p) = p {
        for (i, n) in p.connectivity.nets.iter().enumerate() {
            for a in &n.aliases {
                s.net_index_by_name.entry(a.clone()).or_insert(i as u32);
            }
        }
    }
    Ok(s)
}

fn connectivity(
    s: &mut RoadScene,
    p: &PhysicalBundle,
    incidence: &mut Vec<(u32, u32)>,
) -> Result<(), RenderError> {
    let model = &p.connectivity;
    let cfg = p.config.as_ref();
    let root = p.clock_tree.as_ref().and_then(|t| t.root_net.as_ref());
    let clock = cfg.and_then(|c| c.clock.as_ref());
    for (i, (n, class)) in model.nets.iter().zip(model.net_classes()).enumerate() {
        let class = match class {
            NetClass::AnalogSignal => NetClassKind::Analog,
            NetClass::Power => NetClassKind::Power,
            NetClass::Ground => NetClassKind::Ground,
            _ if cfg.is_some_and(|c| c.power_net == n.name) => NetClassKind::Power,
            _ if cfg.is_some_and(|c| c.ground_net == n.name) => NetClassKind::Ground,
            _ if root == Some(&n.name)
                || clock
                    .is_some_and(|c| c.port == n.name || c.root_net.as_ref() == Some(&n.name)) =>
            {
                NetClassKind::Clock
            }
            _ => net_class(&n.name, n.use_.def()),
        };
        s.nets.push(NetGlyph::new(i as u32, n.name.clone(), class));
    }
    let mut io = HashMap::new();
    if let Some(state) = &p.state {
        for pin in &state.io_pins {
            let layer = s.layer(&pin.layer)?;
            io.insert(pin.name.as_str(), s.io_pins.len());
            s.io_pins.push(IoPinGlyph {
                name: pin.name.clone(),
                layer,
                rect: pin.rect,
                direction: PinDirection::Unknown,
                is_analog: false,
            });
        }
    }
    // Compute a pin's local shape bounds once per master, even for large repeated macros.
    let bounds: Vec<Vec<_>> = model
        .masters
        .iter()
        .map(|m| {
            m.pins
                .iter()
                .map(|t| {
                    t.ports
                        .iter()
                        .flatten()
                        .filter_map(geometry)
                        .map(|(_, r)| r)
                        .reduce(union)
                })
                .collect()
        })
        .collect();
    for pin in &model.pins {
        let Some(id) = pin.net else { continue };
        let n = &mut s.nets[id as usize];
        let (at, is_clock) = match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let c = &s.cells[instance as usize];
                let mi = model.instance_masters[instance as usize] as usize;
                let t = &model.masters[mi].pins[terminal as usize];
                let r = bounds[mi][terminal as usize]
                    .map(|r| transform(c, r))
                    .transpose()?
                    .unwrap_or(c.rect);
                incidence.push((id, instance));
                (
                    Some(center(r)),
                    t.use_ == PinUse::Clock
                        || c.role == CellRole::ClockBuffer
                        || (c.role == CellRole::Sequential
                            && clock.is_some_and(|k| k.is_sink_pin(&t.name))),
                )
            }
            PinOwner::Port { port, bit } => {
                let port = &model.ports[port as usize];
                let pos = io.get(port.bits[bit as usize].as_str()).map(|&i| {
                    let pin = &mut s.io_pins[i];
                    pin.direction = match port.direction {
                        Direction::Input => PinDirection::Input,
                        Direction::Output => PinDirection::Output,
                        Direction::Inout => PinDirection::Inout,
                    };
                    pin.is_analog = port.use_ == PinUse::Analog || n.is_analog;
                    center(pin.rect)
                });
                (pos, port.use_ == PinUse::Clock)
            }
        };
        if is_clock && n.class_kind == NetClassKind::Digital {
            n.class_kind = NetClassKind::Clock;
            n.is_clock = true;
        }
        n.pin(at);
    }
    Ok(())
}

fn routes(s: &mut RoadScene, p: &PhysicalBundle) -> Result<(), RenderError> {
    let Some(r) = &p.routing else { return Ok(()) };
    // The router appends rail-tied signal inputs after logical net IDs.
    // Reconstruct that order so every glyph references a real scene net.
    let model = &p.connectivity;
    let ties: Vec<_> = model
        .pins
        .iter()
        .filter_map(|pin| {
            let id = pin.net?;
            let PinOwner::Instance { instance, terminal } = pin.owner else {
                return None;
            };
            let m = &model.masters[model.instance_masters[instance as usize] as usize];
            (model.nets[id as usize].use_.is_supply()
                && !m.pins[terminal as usize].use_.is_supply())
            .then_some(id)
        })
        .collect();
    let owner = |id: u32| -> Result<u32, RenderError> {
        if (id as usize) < model.nets.len() {
            Ok(id)
        } else {
            ties.get(id as usize - model.nets.len())
                .copied()
                .ok_or_else(|| RenderError::Invalid("invalid routed net id".into()))
        }
    };
    let mut layers = Vec::new();
    for name in &r.layers {
        let width = p
            .technology
            .layers
            .iter()
            .find(|l| &l.name == name)
            .and_then(|l| l.width)
            .unwrap_or(s.site_width / 4)
            .max(1);
        layers.push((s.layer(name)?, width));
    }
    let layer = |idx: u32| {
        layers
            .get(idx as usize)
            .copied()
            .ok_or_else(|| RenderError::Invalid("invalid routing layer".into()))
    };
    for &id in &r.routes.nets {
        s.nets[owner(id)? as usize].routed = true;
    }
    for w in &r.routes.wires {
        let (l, width) = layer(w.layer)?;
        s.wire(owner(w.net)?, l, w.start, w.end, width);
    }
    for w in &r.routes.patches {
        s.metal(owner(w.net)?, layer(w.layer)?.0, w.rect);
    }
    for v in &r.routes.vias {
        let lower = r
            .via_lower_layers
            .get(v.kind as usize)
            .ok_or_else(|| RenderError::Invalid("invalid routing via".into()))?;
        let (l, width) = layer(*lower)?;
        s.via(owner(v.net)?, l, segment(v.at, v.at, width));
    }
    Ok(())
}

fn supply(s: &mut RoadScene, p: &PhysicalBundle) -> Result<(), RenderError> {
    let Some(state) = &p.state else { return Ok(()) };
    let net = |polarity| match polarity {
        RailPolarity::Power => p.config.as_ref().map_or("VDD", |c| c.power_net.as_str()),
        RailPolarity::Ground => p.config.as_ref().map_or("VSS", |c| c.ground_net.as_str()),
    };
    let rail = s.layer(&state.rails.rail_layer)?;
    for r in &state.rails.row_rails {
        s.power(
            net(r.polarity),
            rail,
            Rect {
                lx: r.x_start,
                ly: r.y_min,
                ux: r.x_end,
                uy: r.y_max,
            },
            false,
        )?;
    }
    for (i, d) in state.rails.diagnostics.iter().enumerate() {
        let mut rect = d
            .row
            .and_then(|i| s.rows.get(i as usize).copied())
            .unwrap_or(s.core_area);
        if let Some([l, h]) = d.x_range {
            rect.lx = l;
            rect.ux = h;
        }
        s.overlays.diagnostics.push(DiagnosticMarker {
            id: format!("rail:{i}"),
            category: d.code.clone(),
            label: d.message.clone(),
            rect,
            instance: d
                .instance
                .and_then(|i| s.cells.get(i as usize))
                .map(|c| c.name.clone()),
            severity: DiagnosticSeverity::Warning,
            net: None,
            value: None,
        });
    }
    for w in &state.supply.wires {
        let l = s.layer(&w.layer)?;
        s.power(net(w.polarity), l, segment(w.start, w.end, w.width), false)?;
    }
    for v in &state.supply.vias {
        let geom = p
            .technology
            .vias
            .iter()
            .find(|via| via.name == v.name)
            .and_then(|via| via.geometries.first());
        let (l, r) = if let Some(rustroad_formats::lef::LefGeometry::Rect {
            layer,
            rect: [lx, ly, ux, uy],
        }) = geom
        {
            (
                s.layer(layer)?,
                Rect {
                    lx: v.at[0] + lx,
                    ly: v.at[1] + ly,
                    ux: v.at[0] + ux,
                    uy: v.at[1] + uy,
                },
            )
        } else {
            (rail, segment(v.at, v.at, s.site_width / 4))
        };
        s.power(net(v.polarity), l, r, true)?;
    }
    Ok(())
}
