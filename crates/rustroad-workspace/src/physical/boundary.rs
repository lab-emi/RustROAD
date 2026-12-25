// SPDX-License-Identifier: Apache-2.0
//! Resolve pad geometry from the stack and use the same rules on replay.
use super::*;
use rustroad_core::Rect;
use rustroad_core::io::{IoPlan, NetBounds};

impl PhysicalConfig {
    pub(super) fn supply_layer(&self, name: &str) -> bool {
        self.rail_layer == name
            || self.strap_layer == name
            || self
                .supply_mesh
                .as_ref()
                .is_some_and(|s| s.top_layer == name)
    }
}

fn resolve<'a>(
    tech: &'a Technology,
    cfg: &PhysicalConfig,
    direction: &str,
    requested: Option<&str>,
) -> Result<&'a lef::LefLayer> {
    if let Some(name) = requested {
        let l = layer(tech, name)?;
        if l.direction.as_deref() != Some(direction) || cfg.supply_layer(name) {
            return Err(Error::Invalid(format!(
                "invalid {direction} I/O layer {name}"
            )));
        }
        return Ok(l);
    }
    let base = layer(tech, &cfg.io_layer)?;
    let stack: Vec<_> = tech
        .layers
        .iter()
        .filter(|l| l.kind.as_deref() == Some("ROUTING"))
        .collect();
    let at = stack
        .iter()
        .position(|l| l.name == base.name)
        .ok_or_else(|| Error::Invalid("I/O layer is not a routing layer".into()))?;
    // Prefer the lower neighbour at equal distance. A minimal stack may
    // reserve every perpendicular layer for supplies. Keep its legacy pad.
    Ok(stack
        .iter()
        .enumerate()
        .filter(|(_, l)| l.direction.as_deref() == Some(direction) && !cfg.supply_layer(&l.name))
        .min_by_key(|(i, _)| i.abs_diff(at))
        .map_or(base, |(_, l)| *l))
}

fn constraints(
    design: &Design,
    bundle: &PhysicalBundle,
    cfg: &PhysicalConfig,
    io_layer: &lef::LefLayer,
    track_aligned: bool,
) -> Result<IoConstraints> {
    let grid = bundle.technology.manufacturing_grid.ok_or_else(|| {
        Error::Invalid("manufacturing grid required for physical preparation".into())
    })?;

    if grid <= 0 {
        return Err(Error::Invalid("invalid manufacturing grid".into()));
    }
    // Smallest grid-aligned square side whose area meets the LEF AREA rule.
    let area_side = match (cfg.io_min_area, io_layer.min_area) {
        (_, Some(area)) if track_aligned || cfg.io_min_area => {
            let area =
                u128::try_from(area).map_err(|_| Error::Invalid("I/O layer area rule".into()))?;
            let mut side = area.isqrt();
            if side * side < area {
                side += 1;
            }
            let g = u128::try_from(grid).map_err(|_| Error::Invalid("grid".into()))?;
            i64::try_from(side.div_ceil(g) * g)
                .map_err(|_| Error::Invalid("I/O area side overflow".into()))?
        }
        (true, None) => {
            return Err(Error::Invalid(
                "io_min_area requires a LEF AREA rule on the I/O layer".into(),
            ));
        }
        _ => 0,
    };
    let mut io_constraints = IoConstraints {
        die: design.die_area,
        core: design.core_area,
        grid,
        layer: io_layer.name.clone(),
        min_width: cfg
            .io_width
            .or(io_layer.width)
            .ok_or_else(|| Error::Invalid("I/O minimum width missing".into()))?
            .max(io_layer.width.unwrap_or(0))
            .max(area_side),
        min_spacing: cfg
            .io_spacing
            .or(io_layer.spacing)
            .ok_or_else(|| Error::Invalid("I/O minimum spacing missing".into()))?
            .max(io_layer.spacing.unwrap_or(0)),
    };

    if track_aligned {
        let pair = i128::from(grid) * 2;
        io_constraints.min_width =
            i64::try_from(((i128::from(io_constraints.min_width) + pair - 1) / pair) * pair)
                .map_err(|_| Error::Budget("I/O width overflow".into()))?;
    }
    Ok(io_constraints)
}

fn rules(
    design: &Design,
    bundle: &PhysicalBundle,
    cfg: &PhysicalConfig,
) -> Result<[IoConstraints; 2]> {
    let p = cfg.placer.as_ref();
    let h = resolve(
        &bundle.technology,
        cfg,
        "HORIZONTAL",
        p.and_then(|p| p.io_horizontal_layer.as_deref()),
    )?;
    let v = resolve(
        &bundle.technology,
        cfg,
        "VERTICAL",
        p.and_then(|p| p.io_vertical_layer.as_deref()),
    )?;
    Ok([
        constraints(design, bundle, cfg, h, true)?,
        constraints(design, bundle, cfg, v, true)?,
    ])
}

fn names(bundle: &PhysicalBundle) -> Vec<String> {
    bundle
        .connectivity
        .ports
        .iter()
        .filter(|p| !p.use_.is_supply())
        .flat_map(|p| p.bits.iter().cloned())
        .collect()
}

pub(crate) fn io_pins(design: &Design, bundle: &PhysicalBundle) -> Result<Vec<IoPin>> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let names = names(bundle);
    let limits = IoLimits::default();
    if let Some(p) = cfg.placer.as_ref().filter(|p| !p.fixed_io.is_empty()) {
        return fixed(design, bundle, cfg, &p.fixed_io, &names);
    }
    match &cfg.io_plan {
        Some(plan) => {
            let [h, v] = rules(design, bundle, cfg)?;
            h.with_vertical(&v).place(&names, plan, &limits)
        }
        None => {
            let [h, v] = rules(design, bundle, cfg)?;
            if h.layer != v.layer {
                let [x_track, y_track] = tracks(bundle, &h, &v)?;
                return h
                    .with_vertical(&v)
                    .balanced(&names, [x_track, y_track], &limits)
                    .map_err(|e| Error::Invalid(e.to_string()));
            }
            let base = layer(&bundle.technology, &cfg.io_layer)?;
            place_boundary_io(
                &names,
                &constraints(design, bundle, cfg, base, false)?,
                &limits,
            )
        }
    }
    .map_err(|e| Error::Invalid(e.to_string()))
}

pub(super) fn obstructions(
    design: &Design,
    bundle: &PhysicalBundle,
    supply: &SupplyGrid,
) -> Result<Vec<(String, Rect)>> {
    let mut result = Vec::new();
    for wire in &supply.wires {
        let r =
            rustroad_core::supply::wire_bounds(wire).map_err(|e| Error::Invalid(e.to_string()))?;
        result.push((wire.layer.clone(), r));
    }
    result.extend(supply.ports.iter().map(|p| (p.layer.clone(), p.rect)));
    let vias: HashMap<_, _> = bundle
        .technology
        .vias
        .iter()
        .map(|v| (&v.name, v))
        .collect();
    for v in &supply.vias {
        let def = vias
            .get(&v.name)
            .ok_or_else(|| Error::Invalid("unknown supply via".into()))?;
        for g in &def.geometries {
            let lef::LefGeometry::Rect {
                layer,
                rect: [lx, ly, ux, uy],
            } = g
            else {
                return Err(Error::Invalid("unsupported supply via polygon".into()));
            };
            let add = |a: i64, b: i64| {
                a.checked_add(b)
                    .ok_or_else(|| Error::Invalid("supply via coordinate overflow".into()))
            };
            result.push((
                layer.clone(),
                Rect {
                    lx: add(v.at[0], *lx)?,
                    ly: add(v.at[1], *ly)?,
                    ux: add(v.at[0], *ux)?,
                    uy: add(v.at[1], *uy)?,
                },
            ));
        }
    }
    for r in rustroad_core::fixed::envelopes(design)? {
        for l in &bundle.technology.layers {
            if l.kind.as_deref() == Some("ROUTING") {
                result.push((l.name.clone(), r));
            }
        }
    }
    Ok(result)
}

fn tracks(
    bundle: &PhysicalBundle,
    h: &IoConstraints,
    v: &IoConstraints,
) -> Result<[Option<[i64; 2]>; 2]> {
    let track = |rule: &IoConstraints, d: usize| -> Result<Option<[i64; 2]>> {
        let l = layer(&bundle.technology, &rule.layer)?;
        Ok(l.pitch.map(|p| [p[d], l.offset.unwrap_or_default()[d]]))
    };
    Ok([track(v, 0)?, track(h, 1)?])
}

/// Use the same perpendicular track families as boundary assignment.
/// Older layer descriptions without an orthogonal grid retain the
/// original area-only spreading model.
pub(super) fn preferred_pitch(design: &Design, bundle: &PhysicalBundle) -> Option<[i64; 2]> {
    let [h, v] = rules(design, bundle, bundle.config.as_ref()?).ok()?;
    let [x, y] = tracks(bundle, &h, &v).ok()?;
    Some([x?[0], y?[0]])
}

pub(super) fn reoptimize_io_plan_from_placed(
    design: &Design,
    bundle: &PhysicalBundle,
    placed: &[Placed],
    supply: &SupplyGrid,
) -> Result<IoPlan> {
    let cfg = bundle
        .config
        .as_ref()
        .ok_or_else(|| Error::Invalid("physical config absent".into()))?;
    let names = names(bundle);
    let [h, v] = rules(design, bundle, cfg)?;
    let tracks = tracks(bundle, &h, &v)?;
    let model = &bundle.connectivity;
    let bit_index: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut io_net_bits: Vec<Vec<usize>> = vec![Vec::new(); model.nets.len()];
    let mut bounds: Vec<Option<NetBounds>> = vec![None; model.nets.len()];
    for pin in &model.pins {
        let Some(n) = pin.net else { continue };
        let ni = n as usize;
        if model.nets[ni].use_.is_supply() {
            continue;
        }
        match pin.owner {
            PinOwner::Instance { instance, terminal } => {
                let m = &model.masters[model.instance_masters[instance as usize] as usize];
                if m.pins[terminal as usize].use_.is_supply() {
                    continue;
                }
                if (instance as usize) < placed.len() {
                    let p = &placed[instance as usize];
                    let at = fixed_pin_centre(
                        design,
                        &design.cells[instance as usize],
                        p,
                        &m.pins[terminal as usize],
                    )?;
                    bounds[ni].get_or_insert(NetBounds::point(at)).include(at);
                }
            }
            PinOwner::Port { port, bit } => {
                let name = &model.ports[port as usize].bits[bit as usize];
                if let Some(&b) = bit_index.get(name.as_str()) {
                    io_net_bits[ni].push(b);
                }
            }
        }
    }

    let mut nets = vec![None; names.len()];
    for (bits, b) in io_net_bits.into_iter().zip(bounds) {
        for i in bits {
            nets[i] = b;
        }
    }
    h.with_vertical(&v)
        .assign(
            &names,
            &nets,
            tracks,
            &obstructions(design, bundle, supply)?,
            &IoLimits::default(),
        )
        .map_err(|e| Error::Invalid(e.to_string()))
}

// An imported boundary can have rectangular pads of different lengths.
// Validate the actual shape, including asymmetric odd-grid half widths.
fn fixed(
    design: &Design,
    bundle: &PhysicalBundle,
    cfg: &PhysicalConfig,
    pins: &[IoPin],
    names: &[String],
) -> Result<Vec<IoPin>> {
    use rustroad_core::io::IoSide;
    let [h, v] = rules(design, bundle, cfg)?;
    let mut by_name = HashMap::new();
    let mut spans = Vec::new();
    let die = design.die_area;
    let core = design.core_area;
    let invalid = || Error::Invalid("invalid fixed I/O geometry or coverage".into());
    if names.len() != pins.len() {
        return Err(invalid());
    }
    for p in pins {
        let r = p.rect;
        let (rule, edge, lo, hi, room) = match p.side {
            IoSide::West => (&h, r.lx == die.lx, r.ly, r.uy, core.lx.checked_sub(r.ux)),
            IoSide::East => (&h, r.ux == die.ux, r.ly, r.uy, r.lx.checked_sub(core.ux)),
            IoSide::South => (&v, r.ly == die.ly, r.lx, r.ux, core.ly.checked_sub(r.uy)),
            IoSide::North => (&v, r.uy == die.uy, r.lx, r.ux, r.ly.checked_sub(core.uy)),
        };
        let l = layer(&bundle.technology, &p.layer)?;
        let w = i128::from(r.ux) - i128::from(r.lx);
        let height = i128::from(r.uy) - i128::from(r.ly);
        if p.layer != rule.layer
            || !edge
            || rule.grid <= 0
            || room.is_none_or(|x| x < rule.min_spacing)
            || r.lx < die.lx
            || r.ly < die.ly
            || r.ux > die.ux
            || r.uy > die.uy
            || [r.lx, r.ly, r.ux, r.uy].iter().any(|a| a % rule.grid != 0)
            || w.min(height) < i128::from(l.width.unwrap_or(1).max(cfg.io_width.unwrap_or(1)))
            || w.checked_mul(height)
                .is_none_or(|area| area < i128::from(l.min_area.unwrap_or(0)))
            || !rustroad_core::valid_object_name(&p.name)
            || by_name.insert(&p.name, p).is_some()
        {
            return Err(invalid());
        }
        spans.push((p.side as u8, lo, hi, rule.min_spacing));
    }
    spans.sort_unstable();
    for pair in spans.windows(2) {
        if pair[0].0 == pair[1].0
            && i128::from(pair[0].2) + i128::from(pair[0].3) > i128::from(pair[1].1)
        {
            return Err(invalid());
        }
    }
    names
        .iter()
        .map(|n| by_name.get(n).map(|p| (*p).clone()).ok_or_else(invalid))
        .collect()
}
