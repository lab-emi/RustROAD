// SPDX-License-Identifier: Apache-2.0
//! Rank horizontal V3 moves from the current antenna rows and routed geometry.
use super::{
    Candidate, Link, MAX_CANDIDATES, Point, SCHEMA, Session, ViaOffsetPlan, len, on_track, on_wire,
    path_links,
};
use crate::antenna::{AntennaPdk, CheckRow, Prepared, charge_work, overlap};
use crate::geometry::ResourceLimits;
use crate::{Error, Result};
use rustroad_core::Rect;
use rustroad_core::routing::{LayerRect, Routes, Via, shifted, wire_rect};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

struct Offer {
    candidate: Candidate,
    net: u32,
    geometry: Vec<LayerRect>,
    reduction: f64,
    projected: f64,
    length: u128,
}

fn bounds(rect: Rect, spacing: i64) -> Rect {
    Rect {
        lx: rect.lx.saturating_sub(spacing),
        ly: rect.ly.saturating_sub(spacing),
        ux: rect.ux.saturating_add(spacing),
        uy: rect.uy.saturating_add(spacing),
    }
}

fn touches(a: Rect, b: Rect) -> bool {
    let x = a.ux.min(b.ux).cmp(&a.lx.max(b.lx));
    let y = a.uy.min(b.uy).cmp(&a.ly.max(b.ly));
    !x.is_lt() && !y.is_lt() && (x.is_gt() || y.is_gt())
}

fn cut(prep: &Prepared, via: &Via, layer: u32) -> Result<Option<Rect>> {
    prep.input.vias[via.kind as usize]
        .shapes
        .iter()
        .find(|shape| shape.layer == layer)
        .map(|shape| shifted(shape.rect, via.at).map_err(Into::into))
        .transpose()
}

struct LocalShape {
    shape: LayerRect,
    anchored: bool,
}

fn retained_shapes(
    prep: &Prepared,
    local: &Routes,
    old: &Via,
    layers: [u32; 2],
) -> Result<Vec<LocalShape>> {
    let mut retained = Vec::new();
    for wire in local.wires.iter().filter(|w| layers.contains(&w.layer)) {
        retained.push(LocalShape {
            shape: LayerRect {
                layer: wire.layer,
                rect: wire_rect(wire, prep.input.layers[wire.layer as usize].width)?,
            },
            anchored: on_wire(wire, old.at),
        });
    }
    for via in local.vias.iter().filter(|via| *via != old) {
        for shape in prep.input.vias[via.kind as usize]
            .shapes
            .iter()
            .filter(|s| layers.contains(&s.layer))
        {
            retained.push(LocalShape {
                shape: LayerRect {
                    layer: shape.layer,
                    rect: shifted(shape.rect, via.at)?,
                },
                anchored: via.at == old.at,
            });
        }
    }
    retained.extend(
        local
            .patches
            .iter()
            .filter(|p| layers.contains(&p.layer))
            .map(|p| LocalShape {
                shape: LayerRect {
                    layer: p.layer,
                    rect: p.rect,
                },
                anchored: false,
            }),
    );
    Ok(retained)
}

fn preserves_neighbors(
    old: &[LayerRect],
    additions: &[LayerRect],
    retained: &[LocalShape],
    work: &mut usize,
    limit: usize,
) -> Result<bool> {
    for other in retained.iter().filter(|s| !s.anchored) {
        let hits = |shapes: &[LayerRect]| {
            shapes
                .iter()
                .any(|s| s.layer == other.shape.layer && touches(s.rect, other.shape.rect))
        };
        charge_work(work, old.len() + additions.len(), limit)?;
        if hits(old) == hits(additions) {
            continue;
        }
        charge_work(work, retained.len(), limit)?;
        if !retained.iter().any(|s| {
            s.anchored
                && s.shape.layer == other.shape.layer
                && touches(s.shape.rect, other.shape.rect)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn offers_for_net(
    prep: &Prepared,
    local: &Routes,
    net: u32,
    row: &CheckRow,
    offers: &mut Vec<Offer>,
    work: &mut usize,
    limits: &ResourceLimits,
    retry: bool,
) -> Result<()> {
    let (Some(model), Some(tracks)) = (&prep.cut_area, &prep.input.tracks) else {
        return Ok(());
    };
    let (lo, hi) = prep.cut_adjacent[&model.lower];
    let Some((pitch, _)) = tracks.tracks[hi as usize] else {
        return Ok(());
    };
    if prep.input.layers[lo as usize].vertical != Some(false)
        || prep.input.layers[hi as usize].vertical != Some(true)
    {
        return Ok(());
    }
    let mut upper = Vec::new();
    let mut lower = Vec::new();
    for v in &local.vias {
        if let Some(rect) = cut(prep, v, model.upper)? {
            upper.push(rect);
        }
        if let Some(rect) = cut(prep, v, model.lower)? {
            lower.push((v, rect));
        }
    }
    for &(old, rectangle) in &lower {
        charge_work(
            work,
            upper.len() + lower.len() + local.access.len(),
            limits.max_work,
        )?;
        if lower.iter().filter(|(via, _)| via.at == old.at).count() != 1
            || local
                .access
                .iter()
                .any(|access| [lo, hi].contains(&access.layer) && access.at == old.at)
            || ![lo, hi]
                .iter()
                .all(|&layer| on_track(&prep.input, layer, old.at))
        {
            continue;
        }
        let mut supported = upper.iter().filter_map(|&up| {
            model
                .support_weight(rectangle, up)
                .filter(|&w| w > 1)
                .map(|w| (w, up))
        });
        let Some((weight, upper_rect)) = supported.next() else {
            continue;
        };
        if supported.next().is_some() {
            continue;
        }
        charge_work(
            work,
            local.wires.len() + local.vias.len() + local.patches.len(),
            limits.max_work,
        )?;
        let retained = retained_shapes(prep, local, old, [lo, hi])?;
        let kind = &prep.input.vias[old.kind as usize];
        let old_shapes = placed_shapes(kind, old.at)?;
        let shifts: &[i64] = if retry {
            &[-3, 3, -4, 4, -5, 5, -6, 6]
        } else {
            &[-2, -1, 1, 2]
        };
        for &displacement in shifts {
            let new_at = [
                old.at[0]
                    .checked_add(
                        pitch
                            .checked_mul(displacement)
                            .ok_or_else(coordinate_error)?,
                    )
                    .ok_or_else(coordinate_error)?,
                old.at[1],
            ];
            let replacement = Via {
                at: new_at,
                ..old.clone()
            };
            let Some(new_cut) = cut(prep, &replacement, model.lower)? else {
                continue;
            };
            charge_work(
                work,
                upper.len() + lower.len() + 2 * local.wires.len(),
                limits.max_work,
            )?;
            if upper
                .iter()
                .any(|&up| model.support_weight(new_cut, up) != Some(1))
                || lower.iter().any(|(via, cut)| {
                    *via != old
                        && overlap(
                            bounds(new_cut, prep.input.layers[model.lower as usize].spacing),
                            *cut,
                        )
                })
            {
                continue;
            }
            let links = [lo, hi]
                .into_iter()
                .filter(|&layer| {
                    !local
                        .wires
                        .iter()
                        .any(|w| w.layer == layer && on_wire(w, old.at) && on_wire(w, new_at))
                })
                .map(|layer| Link {
                    layer: prep.input.layers[layer as usize].name.clone(),
                    start: old.at,
                    end: new_at,
                })
                .collect();
            let candidate = Candidate {
                net: row.net.clone(),
                via: kind.name.clone(),
                old_at: old.at,
                new_at,
                links,
            };
            let Ok(wires) = path_links(prep, local, old, &candidate, model.lower) else {
                continue;
            };
            let mut geometry = placed_shapes(kind, new_at)?;
            for wire in &wires {
                geometry.push(LayerRect {
                    layer: wire.layer,
                    rect: wire_rect(wire, prep.input.layers[wire.layer as usize].width)?,
                });
            }
            if !preserves_neighbors(&old_shapes, &geometry, &retained, work, limits.max_work)? {
                continue;
            }
            if offers.len() >= limits.max_candidates {
                return Err(Error::Budget("ANTENNA_VIA_SCOUT: candidate limit".into()));
            }
            let area = (i128::from(upper_rect.ux) - i128::from(upper_rect.lx))
                * (i128::from(upper_rect.uy) - i128::from(upper_rect.ly));
            let reduction =
                f64::from(weight - 1) * area as f64 / prep.dbu2 / row.denominator_um2 / row.limit;
            offers.push(Offer {
                reduction,
                projected: row.ratio / row.limit - reduction,
                length: wires.iter().map(|w| len(w.start, w.end)).sum(),
                candidate,
                net,
                geometry,
            });
        }
    }
    Ok(())
}

fn placed_shapes(kind: &rustroad_core::routing::RouteVia, at: Point) -> Result<Vec<LayerRect>> {
    kind.shapes
        .iter()
        .map(|shape| {
            Ok(LayerRect {
                layer: shape.layer,
                rect: shifted(shape.rect, at)?,
            })
        })
        .collect()
}

fn coordinate_error() -> Error {
    crate::antenna::fail("ANTENNA_VIA_SCOUT", "track displacement overflow")
}

type Bin = (u32, i64, i64);
fn bins(layer: u32, rect: Rect, step: i64) -> impl Iterator<Item = Bin> {
    (rect.lx.div_euclid(step)..=rect.ux.div_euclid(step)).flat_map(move |x| {
        (rect.ly.div_euclid(step)..=rect.uy.div_euclid(step)).map(move |y| (layer, x, y))
    })
}

fn spacing(prep: &Prepared, layer: u32) -> i64 {
    let layer = &prep.input.layers[layer as usize];
    layer
        .wide_spacing
        .map_or(layer.spacing, |rule| rule.spacing.max(layer.spacing))
}

fn macro_boxes(session: &Session) -> Result<Vec<Rect>> {
    let design = &session.metadata.design;
    let model = session.model()?;
    design
        .cells
        .iter()
        .zip(&session.placed)
        .zip(&model.instance_masters)
        .filter(|&((_, _), &master)| {
            model.masters[master as usize]
                .class
                .as_deref()
                .is_some_and(|class| class.split_whitespace().next() == Some("BLOCK"))
        })
        .map(|((_, placed), _)| {
            Ok(Rect {
                lx: placed.x,
                ly: placed.y,
                ux: placed
                    .x
                    .checked_add(placed.width)
                    .ok_or_else(coordinate_error)?,
                uy: placed
                    .y
                    .checked_add(placed.height)
                    .ok_or_else(coordinate_error)?,
            })
        })
        .collect()
}

fn screen(
    session: &Session,
    prep: &Prepared,
    offers: &mut Vec<Offer>,
    work: &mut usize,
    limits: &ResourceLimits,
) -> Result<()> {
    let macros = macro_boxes(session)?;
    let halo = i64::from(prep.dbu) * 2 / 5;
    let die = prep.input.die;
    charge_work(
        work,
        offers
            .iter()
            .map(|o| o.geometry.len().saturating_mul(1 + macros.len()))
            .sum(),
        limits.max_work,
    )?;
    offers.retain(|offer| {
        offer.geometry.iter().all(|s| {
            let r = s.rect;
            r.lx >= die.lx
                && r.ly >= die.ly
                && r.ux <= die.ux
                && r.uy <= die.uy
                && !macros.iter().any(|b| overlap(bounds(r, halo), *b))
        })
    });
    if offers.is_empty() {
        return Ok(());
    }
    let step = i64::from(prep.dbu) * 8;
    let mut index = BTreeMap::<Bin, Vec<(Option<u32>, Rect)>>::new();
    for offer in offers.iter() {
        for s in &offer.geometry {
            for key in bins(s.layer, bounds(s.rect, spacing(prep, s.layer)), step) {
                charge_work(work, 1, limits.max_work)?;
                index.entry(key).or_default();
                if index.len() > limits.max_bin_entries {
                    return Err(Error::Budget("ANTENNA_VIA_SCOUT: obstruction bins".into()));
                }
            }
        }
    }
    let relevant: BTreeSet<_> = index.keys().map(|key| key.0).collect();
    let routes = session.routes()?;
    let mut refs = 0;
    let mut add = |layer, rect, net| -> Result<()> {
        charge_work(work, 1, limits.max_work)?;
        if relevant.contains(&layer) {
            for key in bins(layer, rect, step) {
                charge_work(work, 1, limits.max_work)?;
                if let Some(boxes) = index.get_mut(&key) {
                    refs += 1;
                    if refs > limits.max_bin_entries {
                        return Err(Error::Budget(
                            "ANTENNA_VIA_SCOUT: obstruction references".into(),
                        ));
                    }
                    boxes.push((net, rect));
                }
            }
        }
        Ok(())
    };
    for obs in &prep.input.obstacles {
        add(obs.layer, obs.rect, obs.net)?;
    }
    for wire in &routes.wires {
        if relevant.contains(&wire.layer) {
            add(
                wire.layer,
                wire_rect(wire, prep.input.layers[wire.layer as usize].width)?,
                Some(wire.net),
            )?;
        }
    }
    for via in &routes.vias {
        for s in &prep.input.vias[via.kind as usize].shapes {
            if relevant.contains(&s.layer) {
                add(s.layer, shifted(s.rect, via.at)?, Some(via.net))?;
            }
        }
    }
    for patch in &routes.patches {
        add(patch.layer, patch.rect, Some(patch.net))?;
    }
    let mut accepted = Vec::new();
    'offer: for offer in offers.drain(..) {
        for s in &offer.geometry {
            let query = bounds(s.rect, spacing(prep, s.layer));
            for key in bins(s.layer, query, step) {
                if let Some(blockers) = index.get(&key) {
                    charge_work(work, blockers.len() + 1, limits.max_work)?;
                    if blockers
                        .iter()
                        .any(|&(net, rect)| net != Some(offer.net) && overlap(query, rect))
                    {
                        continue 'offer;
                    }
                }
            }
        }
        accepted.push(offer);
    }
    *offers = accepted;
    Ok(())
}

pub(in super::super) fn scout(
    session: &Session,
    prep: &Prepared,
    rows: impl Iterator<Item = (u32, CheckRow)>,
    pdk: Option<AntennaPdk>,
    model_path: &Path,
    limits: &ResourceLimits,
    retry: bool,
) -> Result<(Option<ViaOffsetPlan>, usize)> {
    let Some(model) = &prep.cut_area else {
        return Ok((None, 0));
    };
    let upper = &prep.input.layers[model.upper as usize].name;
    let mut by_net = BTreeMap::<u32, CheckRow>::new();
    for (net, row) in rows.filter(|(_, row)| {
        row.violated && &row.layer == upper && row.kind == "area" && row.diffusions.is_empty()
    }) {
        let entry = by_net.entry(net).or_insert_with(|| row.clone());
        if row.ratio / row.limit > entry.ratio / entry.limit {
            *entry = row;
        }
    }
    let mut work = 0;
    let mut offers = Vec::new();
    let routes = session.routes()?;
    for (net, row) in by_net {
        let local = session.index.local(routes, net)?;
        if local.wires.len() + local.vias.len() + local.patches.len() + local.access.len()
            <= super::MAX_COMPONENT_RECORDS
        {
            offers_for_net(
                prep,
                &local,
                net,
                &row,
                &mut offers,
                &mut work,
                limits,
                retry,
            )?;
        }
    }
    screen(session, prep, &mut offers, &mut work, limits)?;
    offers.sort_by(|a, b| {
        b.reduction
            .total_cmp(&a.reduction)
            .then_with(|| a.projected.total_cmp(&b.projected))
            .then(a.length.cmp(&b.length))
            .then(a.candidate.net.cmp(&b.candidate.net))
            .then(a.candidate.old_at.cmp(&b.candidate.old_at))
            .then(a.candidate.new_at.cmp(&b.candidate.new_at))
            .then(a.candidate.via.cmp(&b.candidate.via))
    });
    let mut sites = BTreeSet::new();
    let candidates: Vec<_> = offers
        .into_iter()
        .filter(|o| sites.insert((o.net, o.candidate.old_at)))
        .take(MAX_CANDIDATES)
        .map(|o| o.candidate)
        .collect();
    let plan = (!candidates.is_empty()).then(|| ViaOffsetPlan {
        schema: SCHEMA.into(),
        source_sha256: session.source.clone(),
        cut_area_model: model_path.to_owned(),
        pdk,
        move_lower_support_cut: true,
        fill_aligned_pad_notch: true,
        eager_lower_pad_gap_fill: true,
        candidates,
    });
    Ok((plan, work))
}
