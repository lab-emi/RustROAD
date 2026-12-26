// SPDX-License-Identifier: Apache-2.0
//! Workspace boundaries for in-memory physical ECOs.
mod routed;
use crate::pdk::PhysicalBundle;
use crate::routing::{self, RoutingConfig};
use crate::{Error, Result, Snapshot, Stage, pdk, physical};
pub use routed::{commit_routed, identical_footprint};
use rustroad_core::connectivity::{ConnectivityLimits, Master};
use rustroad_core::routing::{CandidatePin, RouteInput};
use rustroad_core::{Cell, Limits, Placed};
use rustroad_core::{Design, Orientation};
use rustroad_formats::{lef, verilog};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn read_routing_config(path: &Path) -> Result<RoutingConfig> {
    let (text, _) = pdk::read_input(path, 1024 * 1024, "routing_config")?;
    Ok(serde_json::from_str(&text)?)
}

/// Immutable local escape model. New buffers have no geometry in this
/// snapshot. Distinct synthetic nets disallow sharing either pin's escape.
pub struct BufferAccess {
    pub input: RouteInput,
    pub pins: BTreeMap<String, [Vec<CandidatePin>; 4]>,
}

pub fn buffer_access<'a>(
    snapshot: &Snapshot,
    config: &RoutingConfig,
    buffers: impl Iterator<Item = &'a Master>,
) -> Result<BufferAccess> {
    let design = &snapshot.metadata.design;
    let bundle = snapshot
        .metadata
        .physical
        .as_ref()
        .ok_or_else(|| Error::Invalid("missing physical design".into()))?;
    let mut input = routing::buffer_input(
        design,
        bundle,
        &snapshot.records().collect::<Vec<_>>(),
        config,
    )?;
    let (_, _, indices) = routing::route_technology(bundle, config)?;
    let mut pins = BTreeMap::new();
    for m in buffers {
        let mut classes = std::array::from_fn(|_| Vec::new());
        for orientation in Orientation::ALL {
            for (i, pin) in m
                .pins
                .iter()
                .enumerate()
                .filter(|(_, p)| !p.use_.is_supply())
            {
                let class = routing::access_class(m, orientation, i, &indices, &input.layers)?;
                if class.shapes.is_empty() {
                    return Err(Error::Invalid(format!(
                        "no routing geometry for {}.{}",
                        m.name, pin.name
                    )));
                }
                let id = u32::try_from(input.access_classes.len())
                    .map_err(|_| Error::Budget("access class count".into()))?;
                input.access_classes.push(class);
                classes[orientation.index()].push(CandidatePin {
                    class: id,
                    net: u32::MAX - 1 - i as u32,
                });
            }
        }
        pins.insert(m.name.clone(), classes);
    }
    Ok(BufferAccess { input, pins })
}

/// Use exactly the placement keepouts produced by the supply planner.
pub fn supply_keepouts(
    design: &Design,
    bundle: &PhysicalBundle,
) -> Result<Vec<rustroad_core::Rect>> {
    match &bundle.state {
        Some(state) => crate::segmented_supply::placement_keepouts(design, bundle, &state.supply),
        None => Ok(Vec::new()),
    }
}

pub fn read_base(path: &Path, base: &str, limits: &Limits) -> Result<Snapshot> {
    checked_base(path, base, limits, false)
}

fn checked_base(path: &Path, base: &str, limits: &Limits, exclusive: bool) -> Result<Snapshot> {
    let lock = crate::lock(path, false, exclusive)?;
    crate::check_base(base, &crate::head(path)?)?;
    let snapshot = crate::load(path, lock, limits)?;
    if snapshot.metadata.stage != Stage::Placed || snapshot.metadata.physical.is_none() {
        return Err(Error::Invalid(
            "resize requires a placed, LEF-linked design".into(),
        ));
    }
    Ok(snapshot)
}

/// A resize keeps one validated revision under the writer lock from
/// import through timing and publication. Dropping it aborts the edit.
pub struct ResizeSession<'a> {
    path: &'a Path,
    base: &'a str,
    limits: &'a Limits,
    snapshot: Snapshot,
}

impl<'a> ResizeSession<'a> {
    pub fn begin(path: &'a Path, base: &'a str, limits: &'a Limits) -> Result<Self> {
        Ok(Self {
            path,
            base,
            limits,
            snapshot: checked_base(path, base, limits, true)?,
        })
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }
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
    pub port_buffer_masters: BTreeMap<String, String>,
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
    commit_with_detail(
        path,
        base,
        changes,
        limits,
        connection_limits,
        0,
        |_, _, _| Ok(()),
    )
}

/// Run the final timing check on the rebuilt connectivity and actual
/// coordinates under the same lock, before publishing any revision.
pub fn commit_with_detail(
    path: &Path,
    base: &str,
    changes: Option<Changes>,
    limits: &Limits,
    connection_limits: &ConnectivityLimits,
    passes: usize,
    retime: impl FnOnce(&Design, &PhysicalBundle, &[Placed]) -> Result<()>,
) -> Result<crate::Summary> {
    commit_session(
        ResizeSession::begin(path, base, limits)?,
        changes,
        connection_limits,
        passes,
        retime,
    )
}

/// Consume the same locked input, without reopening or decoding it again.
/// Base identity and all checks on the rebuilt design precede publication.
pub fn commit_session(
    session: ResizeSession<'_>,
    changes: Option<Changes>,
    connection_limits: &ConnectivityLimits,
    passes: usize,
    retime: impl FnOnce(&Design, &PhysicalBundle, &[Placed]) -> Result<()>,
) -> Result<crate::Summary> {
    let ResizeSession {
        path,
        base,
        limits,
        snapshot,
    } = session;
    crate::check_base(base, &crate::head(path)?)?;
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
            .map(|(cell, p)| (cell.name.as_str(), (cell, p)))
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
            if let Some((c, old)) = original.get(instance.name.as_str())
                && c.fixed.is_some()
                && (c.master != instance.cell || [old.x, old.y] != [x, y])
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
                mirrored_x: original
                    .get(instance.name.as_str())
                    .is_some_and(|(_, p)| p.mirrored_x),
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
        bundle
            .port_buffer_masters
            .extend(changes.port_buffer_masters);
        bundle.routing = None;
        bundle.placement = None;
        if !changes.clock_leaf_masters.is_empty() {
            let tree = bundle
                .clock_tree
                .as_mut()
                .ok_or_else(|| Error::Invalid("clock ECO requires a clock tree".into()))?;
            tree.leaf_masters.extend(changes.clock_leaf_masters);
        }
        if passes > 0 && bundle.config.is_none() {
            return Err(Error::Invalid(
                "post-resize detail requires physical configuration".into(),
            ));
        }
        if bundle.config.is_some() {
            let rows = rustroad_core::fixed::row_segments(design, limits.max_expansions)?;
            let detail_work = if passes > 0 {
                physical::relink(bundle)?;
                physical::post_resize_detail(design, bundle, &mut placed, limits, passes)?
            } else {
                0
            };
            let supply = bundle
                .state
                .take()
                .ok_or_else(|| Error::Invalid("missing pre-placement supply".into()))?
                .supply;
            (records, metadata.expansions) = physical::finish_placement(
                design,
                bundle,
                placed,
                limits,
                &rows,
                detail_work,
                supply,
            )?;
            if metadata.expansions > limits.max_expansions {
                return Err(Error::Budget("physical ECO placement work exceeded".into()));
            }
        } else {
            records = rustroad_core::snapshot_records(design, limits)?;
            for (record, p) in records.iter_mut().zip(placed) {
                record.mirrored_x = p.mirrored_x;
                record.x = p.x;
                record.y = p.y;
            }
            physical::relink(bundle)?;
        }
        design.validate(limits)?;
        let (placement, connectivity) = rayon::join(
            || rustroad_core::validate_placement(design, &records, limits),
            || pdk::validate_bundle(bundle, design, connection_limits),
        );
        placement?;
        connectivity?;
        if passes > 0 {
            retime(design, bundle, &records)?;
        }
    }
    metadata.parent_revision = base.to_owned();
    crate::commit(path, metadata, &records)
}
