// SPDX-License-Identifier: Apache-2.0
//! A routed ECO can only replace masters. No netlist, coordinate or
//! routing payload is accepted from the optimizer.
use super::{BTreeMap, BTreeSet, ConnectivityLimits, Error, Master, ResizeSession, Result, pdk};
use crate::routing::RouteScope;

/// Both import and candidate catalog construction require LEF ORIGIN 0 0.
/// Keep the pin order too: route access records refer to terminal indices.
/// Compare every PORT, including all PG layers and complete polygon vertices.
pub fn identical_footprint(a: &Master, b: &Master) -> bool {
    a.site == b.site
        && !a.site.is_empty()
        && a.size == b.size
        && a.size.iter().all(|&s| s > 0)
        && a.class == b.class
        && a.symmetry == b.symmetry
        && a.buses == b.buses
        && a.obstruction_spacing == b.obstruction_spacing
        && a.obstructions == b.obstructions
        && !a.pins.is_empty()
        && a.pins.len() == b.pins.len()
        && a.pins.iter().zip(&b.pins).all(|(p, q)| {
            p.name == q.name
                && p.direction == q.direction
                && p.use_ == q.use_
                && p.shape == q.shape
                && p.ports == q.ports
                && p.ports.iter().any(|port| !port.is_empty())
        })
}

/// Recheck the source-pinned LEF, including antenna quantities which the
/// lighter connectivity Master does not carry. A change in the antenna
/// model would invalidate an earlier closure proof.
fn verify_lef(
    metadata: &crate::Metadata,
    pairs: &BTreeSet<(String, String)>,
) -> Result<BTreeMap<String, Master>> {
    let source = metadata
        .physical
        .as_ref()
        .and_then(|b| b.sources.iter().find(|s| s.role == "cell_lef"))
        .ok_or_else(|| Error::Invalid("post-route resize needs a pinned cell LEF".into()))?;
    let (text, actual) = pdk::read_input(&source.path, pdk::MAX_LEF_BYTES, &source.role)?;
    if actual.sha256 != source.sha256 || actual.bytes != source.bytes {
        return Err(Error::Input {
            code: "STALE_LEF",
            message: "post-route cell LEF changed".into(),
        });
    }
    let doc = rustroad_formats::lef::parse_lef(
        &text,
        metadata.design.units_per_micron,
        &rustroad_formats::lef::LefLimits {
            max_input_bytes: pdk::MAX_LEF_BYTES as usize,
            ..Default::default()
        },
    )
    .map_err(|e| Error::Invalid(e.to_string()))?;
    let names: BTreeSet<_> = pairs.iter().flat_map(|(a, b)| [a, b]).collect();
    let mut masters = BTreeMap::new();
    for m in doc.macros.iter().filter(|m| names.contains(&m.name)) {
        if m.origin != [0, 0]
            || m.foreign
                .iter()
                .any(|f| f.origin != [0, 0] || f.orientation.as_deref().is_some_and(|o| o != "N"))
            || masters
                .insert(m.name.clone(), pdk::materialize_master(m, BTreeMap::new())?)
                .is_some()
        {
            return Err(Error::Invalid(
                "ambiguous or shifted post-route master".into(),
            ));
        }
    }
    let mut antenna = BTreeMap::<_, Vec<_>>::new();
    for mut p in doc.antenna.pins {
        if names.contains(&p.macro_name) {
            antenna
                .entry(std::mem::take(&mut p.macro_name))
                .or_default()
                .push(p);
        }
    }
    for (a, b) in pairs {
        if !masters
            .get(a)
            .zip(masters.get(b))
            .is_some_and(|(x, y)| identical_footprint(x, y))
            || antenna.get(a) != antenna.get(b)
            || doc
                .antenna
                .unsupported
                .iter()
                .any(|u| u.owner.starts_with(a) || u.owner.starts_with(b))
        {
            return Err(Error::Invalid(format!(
                "incompatible post-route masters {a} and {b}"
            )));
        }
    }
    Ok(masters)
}

pub fn commit_routed(
    session: ResizeSession<'_>,
    swaps: &BTreeMap<String, String>,
    limits: &ConnectivityLimits,
) -> Result<crate::Summary> {
    let ResizeSession {
        path,
        base,
        snapshot,
        ..
    } = session;
    crate::check_base(base, &crate::head(path)?)?;
    let metadata = snapshot.metadata();
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| Error::Invalid("missing physical design".into()))?;
    if bundle
        .routing
        .as_ref()
        .is_none_or(|r| r.scope != RouteScope::All)
        || snapshot.routes_deferred()
    {
        return Err(Error::Invalid(
            "post-route resize requires complete signal routing".into(),
        ));
    }
    if swaps.is_empty() {
        return Ok(snapshot.summary());
    }
    let mut pairs = BTreeSet::new();
    let mut edits = Vec::new();
    for (index, cell) in metadata.design.cells.iter().enumerate() {
        let Some(new) = swaps.get(&cell.name) else {
            continue;
        };
        if cell.fixed.is_some()
            || cell.master == *new
            || bundle.netlist.instances[index].connections.is_empty()
        {
            return Err(Error::Invalid(
                "post-route ECO cannot change a fixed or physical-only cell".into(),
            ));
        }
        pairs.insert((cell.master.clone(), new.clone()));
        edits.push((index, new));
    }
    if edits.len() != swaps.len() {
        return Err(Error::Invalid("unknown post-route instance".into()));
    }
    let mut masters = verify_lef(metadata, &pairs)?;
    let records: Vec<_> = snapshot.records().collect();
    let (_lock, mut metadata) = snapshot.into_metadata();
    let bundle = metadata.physical.as_mut().unwrap();
    let c = &mut bundle.connectivity;
    let mut indices: BTreeMap<_, _> = c
        .masters
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name.clone(), i as u32))
        .collect();
    for (i, new) in edits {
        let id = match indices.get(new) {
            Some(&id) => id,
            None => {
                let id = u32::try_from(c.masters.len())
                    .map_err(|_| Error::Budget("master count".into()))?;
                c.masters.push(
                    masters
                        .remove(new)
                        .ok_or_else(|| Error::Invalid("missing ECO master".into()))?,
                );
                indices.insert(new.clone(), id);
                id
            }
        };
        if !identical_footprint(
            &c.masters[c.instance_masters[i] as usize],
            &c.masters[id as usize],
        ) {
            return Err(Error::Invalid("routed footprint mismatch".into()));
        }
        c.instance_masters[i] = id;
        metadata.design.cells[i].master.clone_from(new);
        bundle.netlist.instances[i].cell.clone_from(new);
    }
    // Rail geometry is identical, but the cached rail validation work
    // counters depend on how many distinct masters are now in use.
    if let Some(state) = &bundle.state {
        let checked =
            crate::physical::layout(&metadata.design, bundle, &records, state.supply.clone())?;
        bundle.state.as_mut().unwrap().rails = checked.rails;
        crate::physical::validate_state(&metadata.design, bundle, &records)?;
    }
    pdk::validate_bundle(bundle, &metadata.design, limits)?;
    metadata.parent_revision = base.to_owned();
    crate::commit(path, metadata, &records)
}

#[test]
fn pin_pg_and_obstacle_geometry_must_be_identical() {
    use rustroad_core::connectivity::{Direction, Geometry, MasterPin, PinUse};
    let rect = Geometry::Rect {
        layer: "M1".into(),
        rect: [0, 1, 2, 3],
    };
    let poly = Geometry::Polygon {
        layer: "M2".into(),
        points: vec![[0, 0], [1, 0], [1, 1], [0, 1]],
    };
    let pin = MasterPin {
        name: "A".into(),
        direction: Some(Direction::Input),
        use_: PinUse::Signal,
        shape: None,
        ports: vec![vec![rect.clone()]],
    };
    let pg = MasterPin {
        name: "VSS".into(),
        direction: Some(Direction::Inout),
        use_: PinUse::Ground,
        shape: None,
        ports: vec![vec![poly]],
    };
    let a = Master {
        name: "a".into(),
        class: Some("CORE".into()),
        size: [4, 8],
        site: "s".into(),
        symmetry: vec![],
        buses: BTreeMap::new(),
        obstruction_spacing: BTreeMap::new(),
        pins: vec![pin, pg],
        obstructions: vec![rect.clone()],
    };
    let mut b = a.clone();
    b.name = "b".into();
    assert!(identical_footprint(&a, &b));
    let reject = |modify: fn(&mut Master)| {
        let mut changed = b.clone();
        modify(&mut changed);
        assert!(!identical_footprint(&a, &changed));
    };
    reject(|m| m.size[0] += 1);
    reject(|m| m.size[1] += 1);
    reject(|m| m.site.push('x'));
    reject(|m| m.pins[0].name.push('x'));
    reject(|m| m.pins[0].direction = Some(Direction::Output));
    reject(|m| m.pins[1].use_ = PinUse::Power);
    reject(|m| {
        m.pins.pop();
    });
    reject(|m| {
        if let Geometry::Rect { rect, .. } = &mut m.pins[0].ports[0][0] {
            rect[0] += 1
        }
    });
    reject(|m| {
        if let Geometry::Rect { layer, .. } = &mut m.pins[0].ports[0][0] {
            *layer = "M3".into()
        }
    });
    reject(|m| {
        if let Geometry::Polygon { points, .. } = &mut m.pins[1].ports[0][0] {
            points[0][1] += 1
        }
    });
    reject(|m| m.obstructions.push(m.obstructions[0].clone()));
    reject(|m| {
        if let Geometry::Rect { layer, .. } = &mut m.obstructions[0] {
            *layer = "M3".into()
        }
    });
    reject(|m| {
        m.obstruction_spacing.insert("M1".into(), 3);
    });
}
