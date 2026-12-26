// SPDX-License-Identifier: Apache-2.0
//! Immutable local escape view for detailed placement. The placement command
//! has the linked LEF stack and live supplies, before a router policy exists.
//! Use the pin layer and its first two neighbours, with single-cut LEF vias.
mod neighborhood;
use super::*;
use crate::routing::{self, LayerPolicy, RoutingConfig, TrackRouterConfig, ViaPolicy};
use rustroad_core::{
    Orientation,
    place::{DetailOptions, PlaceLimits, PlaceProblem, PlaceResult, physical_detail},
    routing::{Blockage, CandidatePin, PinAccessChecker, RouteInput, RouteLimits},
};

pub(super) struct AccessModel {
    input: RouteInput,
    limits: RouteLimits,
    classes: Vec<[Vec<CandidatePin>; 4]>,
}

// A LEF pin may have concave unions or a corner next to pre-existing
// internal metal. A new escape can only use the portions clear of the
// rectangular keepouts used by the local search. Keep the full master
// geometry as blockers for every other terminal.
fn trim(
    class: &mut rustroad_core::routing::AccessClass,
    layers: &[rustroad_core::routing::RouteLayer],
) -> Result<()> {
    use rustroad_core::Rect;
    let mut next = Vec::new();
    let mut work = 0usize;
    for b in &class.blockers {
        let d = layers[b.layer as usize].spacing;
        let r = b.rect;
        let mask = Rect {
            lx: r.lx.saturating_sub(d),
            ly: r.ly.saturating_sub(d),
            ux: r.ux.saturating_add(d),
            uy: r.uy.saturating_add(d),
        };
        work = work.saturating_add(class.shapes.len());
        if work > 1_000_000 {
            return Err(Error::Budget("pin-access shape clipping".into()));
        }
        for s in class.shapes.drain(..) {
            let t = s.rect;
            if s.layer != b.layer || !rustroad_core::fixed::overlaps(t, mask) {
                next.push(s);
                continue;
            }
            let x0 = mask.lx.max(t.lx);
            let x1 = mask.ux.min(t.ux);
            for rect in [
                Rect { ux: x0, ..t },
                Rect { lx: x1, ..t },
                Rect {
                    lx: x0,
                    ux: x1,
                    uy: mask.ly,
                    ..t
                },
                Rect {
                    lx: x0,
                    ux: x1,
                    ly: mask.uy,
                    ..t
                },
            ] {
                if rect.lx < rect.ux && rect.ly < rect.uy {
                    next.push(rustroad_core::routing::LayerRect {
                        layer: s.layer,
                        rect,
                    });
                }
            }
        }
        std::mem::swap(&mut class.shapes, &mut next);
    }
    Ok(())
}

fn policy(tech: &Technology, cfg: &PhysicalConfig) -> Result<Option<RoutingConfig>> {
    let metals: Vec<_> = tech
        .layers
        .iter()
        .filter(|l| l.kind.as_deref() == Some("ROUTING"))
        .take(3)
        .collect();
    if metals.len() < 3
        || metals
            .iter()
            .any(|l| l.pitch.is_none() || l.direction.is_none() || l.width.is_none())
    {
        return Ok(None);
    }
    let mut vias = Vec::new();
    for pair in metals.windows(2) {
        let Some(via) = tech
            .vias
            .iter()
            .filter(|v| {
                v.geometries.len() == 3
                    && pair.iter().all(|l| {
                        v.geometries
                            .iter()
                            .any(|g| matches!(g,lef::LefGeometry::Rect{layer,..} if layer==&l.name))
                    })
                    && v.geometries
                        .iter()
                        .all(|g| matches!(g, lef::LefGeometry::Rect { .. }))
            })
            // Prefer the configured stack's cut where applicable. Otherwise
            // minimize the actual metal landing footprint, never the via name.
            .min_by_key(|v| {
                let mut area = 0u128;
                for g in &v.geometries {
                    if let lef::LefGeometry::Rect {
                        rect: [lx, ly, ux, uy],
                        ..
                    } = g
                    {
                        area = area.saturating_add(
                            u128::from(lx.abs_diff(*ux)) * u128::from(ly.abs_diff(*uy)),
                        );
                    }
                }
                (
                    !cfg.rail_via_stack.contains(&v.name),
                    !v.is_default,
                    area,
                    &v.name,
                )
            })
        else {
            // Older packing-only technology fixtures can lack the via
            // between a pair of adjacent metals.
            return Ok(None);
        };
        vias.push(ViaPolicy {
            name: via.name.clone(),
            cut_spacing: 0,
        });
    }
    let step = metals.iter().flat_map(|l| l.pitch.unwrap()).min().unwrap();
    if step <= 0 || step > i64::MAX / 16 {
        return Err(Error::Invalid("invalid access pitch".into()));
    }
    let layers = metals
        .iter()
        .map(|l| LayerPolicy {
            name: l.name.clone(),
            spacing: l.spacing.unwrap_or(l.width.unwrap()),
            wide_spacing: None,
        })
        .collect();
    let access_layer = metals[1].name.clone();
    let track = TrackRouterConfig {
        min_routing_layer: Some(access_layer.clone()),
        max_routing_layer: None,
        gcell: 16 * step,
        via_cost: 5 * step as u64,
        tracks: vec![],
        global_iterations: 1,
        capacity_percent: 80,
        guide_margin: 1,
        expand_margin: 1,
        max_ripups_per_net: 1,
        max_repair_rounds: 1,
        wrong_way_factor: 4,
        heuristic_weight: 1,
        repair_heuristic_weight: None,
        single_owner_repair: None,
        own_pin_index: None,
        instance_index: None,
        memory_mib: 4096,
        max_history_entries: 1024,
        area_stacks: true,
        qor: Some(routing::RouteQorConfig {
            net_aware_access: true,
            path_aware_access: true,
            ..Default::default()
        }),
    };
    Ok(Some(RoutingConfig {
        grid_step: step,
        access_layer,
        layers,
        vias,
        limits: RouteLimits {
            max_axis: 1 << 20,
            max_grid_nodes: 256_000_000,
            max_obstacles: 4_000_000,
            max_bin_entries: 48_000_000,
            ..Default::default()
        },
        max_skew_ns: 1.0,
        lef_rules: true,
        track_router: Some(track),
        batch_terminals: None,
    }))
}

pub(super) fn build(
    design: &Design,
    bundle: &PhysicalBundle,
    moving: &[usize],
    supply: &SupplyGrid,
) -> Result<Option<AccessModel>> {
    let Some(config) = policy(
        &bundle.technology,
        bundle
            .config
            .as_ref()
            .ok_or_else(|| Error::Invalid("access needs a physical configuration".into()))?,
    )?
    else {
        return Ok(None);
    };
    let (layers, vias, indices) = routing::route_technology(bundle, &config)?;
    let tracks = routing::track_plan(bundle, config.track_router.as_ref().unwrap(), &layers)?;
    let mut obstacles = Vec::new();
    for (layer, rect) in boundary::obstructions(design, bundle, supply)? {
        if let Some(&layer) = indices.get(layer.as_str()) {
            obstacles.push(Blockage {
                layer,
                rect,
                net: None,
            });
        }
    }
    let mut input = RouteInput {
        die: design.die_area,
        grid: bundle
            .technology
            .manufacturing_grid
            .ok_or_else(|| Error::Invalid("missing grid".into()))?,
        step: config.grid_step,
        access_layer: indices[config.access_layer.as_str()],
        layers,
        vias,
        obstacles,
        instances: None,
        terminals: vec![],
        rules: true,
        access_classes: vec![],
        tracks: Some(tracks),
        ties: vec![],
        held_bytes: 0,
    };
    let model = &bundle.connectivity;
    let mut classes: Vec<[Vec<CandidatePin>; 4]> = (0..model.masters.len())
        .map(|_| Default::default())
        .collect();
    let masters: std::collections::BTreeSet<_> = moving
        .iter()
        .map(|&i| model.instance_masters[i] as usize)
        .collect();
    for id in masters {
        let master = &model.masters[id];
        for o in Orientation::ALL {
            for (j, pin) in master
                .pins
                .iter()
                .enumerate()
                .filter(|(_, p)| !p.use_.is_supply())
            {
                let mut class = routing::access_class(master, o, j, &indices, &input.layers)?;
                trim(&mut class, &input.layers)?;
                if class.shapes.is_empty() {
                    return Err(Error::Invalid(format!(
                        "no access geometry for {}.{}",
                        master.name, pin.name
                    )));
                }
                let index = u32::try_from(input.access_classes.len())
                    .map_err(|_| Error::Budget("placement access classes".into()))?;
                input.access_classes.push(class);
                classes[id][o.index()].push(CandidatePin {
                    class: index,
                    net: u32::MAX - 1 - j as u32,
                });
            }
        }
    }
    Ok(Some(AccessModel {
        input,
        limits: config.limits,
        classes,
    }))
}

pub(super) struct Detail<'a> {
    pub design: &'a Design,
    pub bundle: &'a PhysicalBundle,
    pub moving: &'a [usize],
    pub placed: &'a mut [Placed],
    pub limits: &'a PlaceLimits,
    pub access: &'a AccessModel,
}
impl Detail<'_> {
    pub fn run(
        &mut self,
        problem: &mut PlaceProblem,
        result: &mut PlaceResult,
        anchors: Option<&[[f64; 2]]>,
        passes: usize,
    ) -> Result<usize> {
        let checker = PinAccessChecker::new(&self.access.input, &self.access.limits)?;
        let model = &self.bundle.connectivity;
        let mut mirrored: Vec<_> = self
            .moving
            .iter()
            .map(|&i| self.placed[i].mirrored_x)
            .collect();
        let masters: Vec<_> = self
            .moving
            .iter()
            .map(|&i| model.instance_masters[i] as usize)
            .collect();
        let symmetry: Vec<_> = masters
            .iter()
            .map(|&m| model.masters[m].symmetry.iter().any(|s| s == "Y"))
            .collect();
        let pc = self
            .bundle
            .config
            .as_ref()
            .unwrap()
            .placer
            .as_ref()
            .unwrap();
        let mut opts = DetailOptions {
            mirrored: &mut mirrored,
            symmetry_y: &symmetry,
            anchors,
            max_net_pins: pc.max_net_pins,
            passes,
            max_work: self.limits.max_work.saturating_sub(result.work),
        };
        let rows = &self.design.rows;
        let index = neighborhood::Index::new(&self.access.input);
        let mut certificates = std::collections::HashSet::new();
        let bounds: Vec<_> = self
            .access
            .classes
            .iter()
            .map(|classes| {
                classes.each_ref().map(|pins| {
                    let mut r = rustroad_core::Rect {
                        lx: 0,
                        ly: 0,
                        ux: 0,
                        uy: 0,
                    };
                    for pin in pins {
                        for s in &self.access.input.access_classes[pin.class as usize].shapes {
                            r.lx = r.lx.min(s.rect.lx);
                            r.ly = r.ly.min(s.rect.ly);
                            r.ux = r.ux.max(s.rect.ux);
                            r.uy = r.uy.max(s.rect.uy);
                        }
                    }
                    r
                })
            })
            .collect();
        let probe = |pins: &[CandidatePin], at| -> rustroad_core::Result<bool> {
            let mut ok = checker.pins_accessible_at(pins, at)?;
            // A greedy escape for one terminal can consume a neighbour's
            // only landing. Try bounded alternative orders, always requiring
            // a single simultaneous reservation for the full pin set.
            if !ok && pins.len() > 1 {
                let mut perm = pins.to_vec();
                for _ in 0..pins.len().min(4) {
                    perm.rotate_left(1);
                    if checker.pins_accessible_at(&perm, at)? {
                        ok = true;
                        break;
                    }
                    perm.reverse();
                    if checker.pins_accessible_at(&perm, at)? {
                        ok = true;
                        break;
                    }
                    perm.reverse();
                }
            }
            Ok(ok)
        };
        let locate = |c: usize, at: [i64; 2], mirror: bool| -> rustroad_core::Result<_> {
            let row = rows
                .binary_search_by_key(&at[1], |r| r.y)
                .map_err(|_| rustroad_core::Error::Invalid("candidate outside rows".into()))?;
            let o = rows[row].orientation.with_mirrored_x(mirror);
            Ok((masters[c], o, at))
        };
        let window = |id: usize, o: rustroad_core::Orientation, at| {
            index
                .as_ref()
                .and_then(|i| i.window(at, bounds[id][o.index()]))
                .map(|w| (id, o, w))
        };
        // With anchors the core changes positions only, never pin offsets
        // or mirror flags. Collect a tentative sweep on scratch positions,
        // then certify every requested access against the immutable model.
        // On any miss replay in order, charging both sweeps and reusing only
        // exact, successful probes. Speculative errors cannot decide a move.
        use rayon::prelude::*;
        let mut cache = HashMap::new();
        let mut work = 0;
        let mut certified = false;
        if anchors.is_some() && passes > 0 {
            let mut candidate = result.positions.clone();
            let mut requests = Vec::new();
            let mut complete = true;
            work = physical_detail(
                problem,
                &mut candidate,
                DetailOptions {
                    mirrored: opts.mirrored,
                    ..opts
                },
                |c, at, mirror| {
                    if requests.len() == 65_536 {
                        complete = false;
                        return Ok(false);
                    }
                    requests.push(locate(c, at, mirror)?);
                    Ok(true)
                },
            )?;
            let replies = requests
                .par_iter()
                .with_min_len(8)
                .map(|&(id, o, at)| {
                    let pins = &self.access.classes[id][o.index()];
                    pins.is_empty() || matches!(probe(pins, at), Ok(true))
                })
                .collect::<Vec<_>>();
            for (key, ok) in requests.into_iter().zip(replies) {
                if ok {
                    cache.insert(key, true);
                } else {
                    complete = false;
                }
            }
            if complete {
                result.positions = candidate;
                certified = true;
            } else {
                opts.max_work -= work;
            }
        }
        let mut allowed = |c: usize, at: [i64; 2], mirror: bool| {
            let key @ (id, o, _) = locate(c, at, mirror)?;
            let pins = &self.access.classes[id][o.index()];
            if pins.is_empty() {
                return Ok(true);
            }
            if let Some(&ok) = cache.get(&key) {
                return Ok(ok);
            }
            let local = window(id, o, at);
            if local.as_ref().is_some_and(|k| certificates.contains(k)) {
                return Ok(true);
            }
            let ok = probe(pins, at)?;
            if ok
                && certificates.len() < 8192
                && let Some(view) = local
            {
                certificates.insert(view);
            }
            if cache.len() < 131_072 {
                cache.insert(key, ok);
            }
            Ok(ok)
        };
        if !certified {
            work += physical_detail(problem, &mut result.positions, opts, &mut allowed)?;
        }
        // The placement is now immutable. Speculate only on independent
        // pin escapes in bounded chunks. Consume answers in instance order,
        // rechecking the caches before observing even a speculative error.
        // Earlier positions may have established a translation certificate.
        let mut blocked = 0;
        for (start, chunk) in result.positions.chunks(1024).enumerate() {
            let check = |(offset, &at): (usize, &[i64; 2])| -> rustroad_core::Result<_> {
                let i = start * 1024 + offset;
                let key @ (id, o, _) = locate(i, at, mirrored[i])?;
                let pins = &self.access.classes[id][o.index()];
                if pins.is_empty() {
                    return Ok(None);
                }
                if let Some(&ok) = cache.get(&key) {
                    return Ok(Some((key, None, Ok(ok))));
                }
                let local = window(id, o, at);
                if local.as_ref().is_some_and(|k| certificates.contains(k)) {
                    return Ok(None);
                }
                Ok(Some((key, local, probe(pins, at))))
            };
            let replies = chunk
                .par_iter()
                .enumerate()
                .with_min_len(8)
                .map(check)
                .collect::<Vec<_>>();
            for reply in replies {
                let Some((key, local, answer)) = reply? else {
                    continue;
                };
                if let Some(&ok) = cache.get(&key) {
                    blocked += usize::from(!ok);
                    continue;
                }
                if local.as_ref().is_some_and(|k| certificates.contains(k)) {
                    continue;
                }
                let ok = answer?;
                if ok
                    && certificates.len() < 8192
                    && let Some(view) = local
                {
                    certificates.insert(view);
                }
                if cache.len() < 131_072 {
                    cache.insert(key, ok);
                }
                blocked += usize::from(!ok);
            }
        }
        result.work += work;
        result.hpwl = rustroad_core::place::hpwl(problem, &result.positions);
        for (&i, flag) in self.moving.iter().zip(mirrored) {
            self.placed[i].mirrored_x = flag;
        }
        Ok(blocked)
    }
}

#[test]
fn clipping_preserves_every_clear_pin_fragment_and_sibling_blocker() {
    use rustroad_core::Rect;
    use rustroad_core::routing::{AccessClass, LayerRect, RouteLayer};
    let layer = RouteLayer {
        name: "pin".into(),
        width: 10,
        spacing: 10,
        vertical: Some(true),
        min_area: None,
        min_step: None,
        wide_spacing: None,
    };
    let pin = LayerRect {
        layer: 0,
        rect: Rect {
            lx: 0,
            ly: 0,
            ux: 100,
            uy: 100,
        },
    };
    let obs = LayerRect {
        layer: 0,
        rect: Rect {
            lx: 90,
            ly: 80,
            ux: 120,
            uy: 120,
        },
    };
    let mut class = AccessClass {
        shapes: vec![pin],
        blockers: vec![obs.clone()],
    };
    trim(&mut class, &[layer]).unwrap();
    assert_eq!(class.blockers, vec![obs]);
    let area = class
        .shapes
        .iter()
        .map(|p| {
            let r = p.rect;
            assert!(r.ux <= 80 || r.uy <= 70);
            (r.ux - r.lx) * (r.uy - r.ly)
        })
        .sum::<i64>();
    assert_eq!(area, 100 * 100 - 20 * 30);
}
