// SPDX-License-Identifier: Apache-2.0
//! Workspace boundaries for in-memory physical ECOs.
use crate::{Error, Result, Snapshot, Stage, pdk, physical};
use rustroad_core::connectivity::{ConnectivityLimits, Master};
use rustroad_core::{Cell, Limits, Placed};
use rustroad_formats::{lef, verilog};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn read_base(path: &Path, base: &str, limits: &Limits) -> Result<Snapshot> {
    let lock = crate::lock(path, false, false)?;
    crate::check_base(base, &crate::head(path)?)?;
    let snapshot = crate::load(path, lock, limits)?;
    if snapshot.metadata.stage != Stage::Placed || snapshot.metadata.physical.is_none() {
        return Err(Error::Invalid(
            "resize requires a placed, LEF-linked design".into(),
        ));
    }
    Ok(snapshot)
}

pub struct Catalog {
    pub masters: BTreeMap<String, Master>,
    pub layer_rc: BTreeMap<String, lef::LefLayerRc>,
}

/// Existing revisions retain the used LEF masters and pin the source files.
/// Read additional candidates and nominal RC once against those pins.
pub fn read_catalog(
    snapshot: &Snapshot,
    names: &BTreeSet<&str>,
    nominal_rc: bool,
) -> Result<Catalog> {
    read_catalog_from(&snapshot.metadata, names, nominal_rc)
}

pub(crate) fn read_catalog_from(
    metadata: &crate::Metadata,
    names: &BTreeSet<&str>,
    nominal_rc: bool,
) -> Result<Catalog> {
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| Error::Invalid("LEF-linked design required".into()))?;
    let mut masters: BTreeMap<_, _> = bundle
        .connectivity
        .masters
        .iter()
        .map(|m| (m.name.clone(), m.clone()))
        .collect();
    let mut layer_rc = BTreeMap::new();
    let need_masters = names.iter().any(|name| !masters.contains_key(*name));
    let lef_limits = lef::LefLimits {
        max_input_bytes: pdk::MAX_LEF_BYTES as usize,
        ..Default::default()
    };
    for source in bundle.sources.iter().filter(|s| match s.role.as_str() {
        "technology_lef" => need_masters || nominal_rc,
        "cell_lef" => need_masters,
        _ => false,
    }) {
        let (contents, actual) = pdk::read_input(&source.path, pdk::MAX_LEF_BYTES, &source.role)?;
        if actual.sha256 != source.sha256 || actual.bytes != source.bytes {
            return Err(Error::Input {
                code: "STALE_LEF",
                message: format!("{} differs from the imported source", source.path.display()),
            });
        }
        let document = lef::parse_lef(&contents, metadata.design.units_per_micron, &lef_limits)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        if nominal_rc {
            for (layer, rc) in document.layer_rc {
                layer_rc.entry(layer).or_insert(rc);
            }
        }
        for m in document.macros {
            if names.contains(m.name.as_str())
                && !masters.contains_key(&m.name)
                && m.origin == [0, 0]
                && m.site.as_deref() == Some(&metadata.design.site.name)
                && m.size[1] == metadata.design.site.height
                && m.size[0] > 0
                && m.size[0] % metadata.design.site.width == 0
                && let Ok(master) = pdk::materialize_master(&m, BTreeMap::new())
            {
                masters.insert(m.name, master);
            }
        }
    }
    Ok(Catalog { masters, layer_rc })
}

pub struct Changes {
    pub netlist: verilog::Netlist,
    pub positions: BTreeMap<String, [i64; 2]>,
    pub masters: BTreeMap<String, Master>,
    pub clock_leaf_masters: BTreeMap<String, String>,
}

/// Publish once after optimization. A concurrent mutation wins if it has
/// already advanced HEAD. Failed validation is handled before publication.
pub fn commit(
    path: &Path,
    base: &str,
    changes: Option<Changes>,
    limits: &Limits,
    connection_limits: &ConnectivityLimits,
) -> Result<crate::Summary> {
    let lock = crate::lock(path, false, true)?;
    crate::check_base(base, &crate::head(path)?)?;
    let snapshot = crate::load(path, lock, limits)?;
    let mut records: Vec<Placed> = snapshot.records().collect();
    let (_lock, mut metadata) = snapshot.into_metadata();
    let bundle = metadata
        .physical
        .as_mut()
        .ok_or_else(|| Error::Invalid("mapped design required".into()))?;
    if metadata.stage != Stage::Placed {
        return Err(Error::Invalid("placed design required".into()));
    }
    if let Some(changes) = changes {
        let design = &mut metadata.design;
        if changes.netlist.module != bundle.netlist.module
            || changes.netlist.ports != bundle.netlist.ports
            || changes.netlist.assigns != bundle.netlist.assigns
        {
            return Err(Error::Invalid(
                "physical ECO changed the module interface or aliases".into(),
            ));
        }
        let fillers: BTreeSet<_> = bundle
            .generated_fillers
            .iter()
            .map(String::as_str)
            .collect();
        let original: BTreeMap<_, _> = design
            .cells
            .iter()
            .zip(&records)
            .filter(|(cell, _)| !fillers.contains(cell.name.as_str()))
            .map(|(cell, p)| (cell.name.as_str(), (cell, [p.x, p.y])))
            .collect();
        let mut missing: BTreeSet<_> = original.keys().copied().collect();
        let mut known: BTreeSet<_> = bundle
            .connectivity
            .masters
            .iter()
            .map(|m| m.name.clone())
            .collect();
        let mut cells = Vec::new();
        let mut placed = Vec::new();
        for instance in &changes.netlist.instances {
            let master = changes
                .masters
                .get(&instance.cell)
                .ok_or_else(|| Error::Invalid(format!("resize master {} absent", instance.cell)))?;
            if known.insert(master.name.clone()) {
                bundle.connectivity.masters.push(master.clone());
            }
            missing.remove(instance.name.as_str());
            let fixed = original
                .get(instance.name.as_str())
                .and_then(|(c, _)| c.fixed);
            let &[x, y] = changes.positions.get(&instance.name).ok_or_else(|| {
                Error::Invalid(format!("resize position {} absent", instance.name))
            })?;
            if let Some((c, xy)) = original.get(instance.name.as_str())
                && c.fixed.is_some()
                && (c.master != instance.cell || *xy != [x, y])
            {
                return Err(Error::Invalid("physical ECO changed a fixed cell".into()));
            }
            let [width, height] = master.size;
            cells.push(Cell {
                name: instance.name.clone(),
                master: instance.cell.clone(),
                width,
                height,
                fixed,
            });
            placed.push(Placed {
                id: 0,
                x,
                y,
                width,
                height,
            });
        }
        if !missing.is_empty() {
            return Err(Error::Invalid(
                "physical ECO removed an existing logical or tap cell".into(),
            ));
        }
        if cells.len() > limits.max_cells || cells.len() > connection_limits.max_instances {
            return Err(Error::Budget(
                "physical ECO instance budget exceeded".into(),
            ));
        }
        design.cells = cells;
        bundle.netlist = changes.netlist;
        bundle.generated_fillers.clear();
        bundle.routing = None;
        bundle.placement = None;
        if !changes.clock_leaf_masters.is_empty() {
            let tree = bundle
                .clock_tree
                .as_mut()
                .ok_or_else(|| Error::Invalid("clock ECO requires a clock tree".into()))?;
            tree.leaf_masters.extend(changes.clock_leaf_masters);
        }
        if bundle.config.is_some() {
            let rows = rustroad_core::fixed::row_segments(design, limits.max_expansions)?;
            let supply = bundle
                .state
                .take()
                .ok_or_else(|| Error::Invalid("missing pre-placement supply".into()))?
                .supply;
            (records, metadata.expansions) =
                physical::finish_placement(design, bundle, placed, limits, &rows, 0, supply)?;
            if metadata.expansions > limits.max_expansions {
                return Err(Error::Budget("physical ECO placement work exceeded".into()));
            }
        } else {
            records = rustroad_core::snapshot_records(design, limits)?;
            for (record, p) in records.iter_mut().zip(placed) {
                record.x = p.x;
                record.y = p.y;
            }
            physical::relink(bundle)?;
        }
        design.validate(limits)?;
        rustroad_core::validate_placement(design, &records, limits)?;
        pdk::validate_bundle(bundle, design, connection_limits)?;
    }
    metadata.parent_revision = base.to_owned();
    crate::commit(path, metadata, &records)
}
