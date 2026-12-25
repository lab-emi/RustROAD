//! Bounded read-only placement seeds for a fresh workspace after logical ECOs.

use crate::physical::{MAX_WEIGHTED_NETS, PLACEMENT_SEED_SCHEMA, PlacementSeed};
use crate::{Error, Result, Snapshot, Stage};
use std::collections::{BTreeMap, HashSet};

/// Maximum encoded seed, matching the `place --seed` input limit.
pub const MAX_OUTPUT_BYTES: usize = 64 << 20;

/// Capture placed logical cells, omitting generated filler and tap instances,
/// the leaf order of the clock tree when the source has one, and the sinks of
/// every buffer that tree's `regroup_prefixes` regrouped.
///
/// The source records the current revision and imported netlist identity.
/// Coordinates use the source design's integer DBU. The returned seed is a
/// starting point for legalization, rather than a fixed-placement constraint.
/// Additional state is bounded by one million cells and a conservative 64 MiB
/// JSON-size estimate before cloning names into the ordered output table.
///
/// # Errors
/// Returns an error for an unplaced snapshot or an exhausted output budget.
pub fn from_snapshot(snapshot: &Snapshot) -> Result<PlacementSeed> {
    let metadata = snapshot.metadata();
    if metadata.stage != Stage::Placed {
        return Err(Error::Invalid(
            "place the design before exporting a placement seed".into(),
        ));
    }
    let design = &metadata.design;
    if design.cells.len() > MAX_WEIGHTED_NETS {
        return Err(Error::Budget("placement seed: too many cells".into()));
    }
    let mut excluded = HashSet::new();
    if let Some(bundle) = &metadata.physical {
        for name in bundle
            .generated_fillers
            .iter()
            .chain(&bundle.generated_taps)
        {
            excluded.insert(name.as_str());
        }
    }
    // Six output bytes per input byte bounds JSON escaping. The fixed allowance
    // includes indentation, two signed i64 coordinates and object delimiters.
    let mut encoded = 1024usize.saturating_add(design.name.len().saturating_mul(6));
    for cell in &design.cells {
        if !excluded.contains(cell.name.as_str()) {
            encoded = encoded.saturating_add(cell.name.len().saturating_mul(6) + 128);
            if encoded > MAX_OUTPUT_BYTES {
                return Err(Error::Budget(format!(
                    "placement seed needs at most {encoded} encoded bytes, limit {MAX_OUTPUT_BYTES}"
                )));
            }
        }
    }
    let tree = metadata
        .physical
        .as_ref()
        .and_then(|bundle| bundle.clock_tree.as_ref());
    for sink in tree.map_or(&[][..], |t| &t.sinks) {
        encoded = encoded.saturating_add(sink.instance.len().saturating_mul(6) + 16);
        if encoded > MAX_OUTPUT_BYTES {
            return Err(Error::Budget(format!(
                "placement seed needs at most {encoded} encoded bytes, limit {MAX_OUTPUT_BYTES}"
            )));
        }
    }
    let mut cells = BTreeMap::new();
    let mut mirrored_x = std::collections::BTreeSet::new();
    for (cell, placed) in design.cells.iter().zip(snapshot.records()) {
        if !excluded.contains(cell.name.as_str()) {
            if placed.mirrored_x && cell.fixed.is_none() {
                encoded = encoded.saturating_add(cell.name.len().saturating_mul(6) + 16);
                if encoded > MAX_OUTPUT_BYTES {
                    return Err(Error::Budget(
                        "placement seed mirrors exceed output limit".into(),
                    ));
                }
                mirrored_x.insert(cell.name.clone());
            }
            cells.insert(cell.name.clone(), [placed.x, placed.y]);
        }
    }
    let clock_sinks = tree.map_or_else(Vec::new, |t| {
        t.sinks.iter().map(|s| s.instance.clone()).collect()
    });
    let mut regroup = BTreeMap::new();
    if let (Some(tree), Some(bundle)) = (tree, metadata.physical.as_ref())
        && !tree.regrouped.is_empty()
    {
        let buffers: HashSet<&str> = tree.regrouped.iter().map(String::as_str).collect();
        // Output net of each regrouped buffer, then every other connection on it.
        let mut nets: BTreeMap<&str, &str> = BTreeMap::new();
        for (i, instance) in bundle.netlist.instances.iter().enumerate() {
            if !buffers.contains(instance.name.as_str()) {
                continue;
            }
            let m = &bundle.connectivity.masters[bundle.connectivity.instance_masters[i] as usize];
            for c in &instance.connections {
                let output = m.pins.iter().any(|p| {
                    p.name == c.pin
                        && p.direction == Some(rustroad_core::connectivity::Direction::Output)
                });
                if let (true, rustroad_formats::verilog::Expr::Ident(net)) = (output, &c.signal) {
                    nets.insert(net.as_str(), instance.name.as_str());
                }
            }
        }
        for instance in &bundle.netlist.instances {
            for c in &instance.connections {
                if let rustroad_formats::verilog::Expr::Ident(net) = &c.signal
                    && let Some(&buffer) = nets.get(net.as_str())
                    && buffer != instance.name
                {
                    encoded = encoded
                        .saturating_add((instance.name.len() + c.pin.len()).saturating_mul(6) + 16);
                    if encoded > MAX_OUTPUT_BYTES {
                        return Err(Error::Budget(format!(
                            "placement seed needs at most {encoded} encoded bytes, limit {MAX_OUTPUT_BYTES}"
                        )));
                    }
                    regroup
                        .entry(buffer.to_owned())
                        .or_insert_with(Vec::new)
                        .push([instance.name.clone(), c.pin.clone()]);
                }
            }
        }
    }
    let imported_netlist = metadata.physical.as_ref().and_then(|bundle| {
        bundle
            .sources
            .iter()
            .find(|source| source.role == "mapped_verilog")
    });
    let seed = PlacementSeed {
        schema: PLACEMENT_SEED_SCHEMA.into(),
        source: serde_json::json!({
            "revision": metadata.revision,
            "design": design.name,
            "units_per_micron": design.units_per_micron,
            "imported_netlist_sha256": imported_netlist.map(|source| &source.sha256),
            "excluded_generated_cells": excluded.len(),
        }),
        cells,
        mirrored_x,
        clock_sinks,
        regroup,
    };
    seed.validate()?;
    Ok(seed)
}
