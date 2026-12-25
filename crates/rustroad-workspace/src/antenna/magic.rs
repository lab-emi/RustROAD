// SPDX-License-Identifier: Apache-2.0
//! Read-only binding of independent SKY130 Magic findings to routed receiver pins.
use crate::geometry::ResourceLimits;
use crate::pdk::read_input;
use crate::{Error, Result, Snapshot, geometry};
use rustroad_core::Rect;
use rustroad_core::connectivity::{Direction, PinIndex, PinOwner};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const REPORT_BYTES: u64 = 2 << 20;
const DEVICE_BYTES: u64 = 1 << 20;
const MAX_MARKERS: usize = 4096;

#[derive(Clone, Debug)]
pub struct MagicAntennaInput {
    pub log: PathBuf,
    pub extraction: PathBuf,
    /// Number of workspace DBU in one Magic extraction coordinate unit.
    pub dbu_per_magic_unit: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MagicReceiver {
    pub instance: String,
    pub pin: String,
    pub net: String,
}

#[derive(Debug, Serialize)]
pub struct MagicFinding {
    pub plane: String,
    pub effective_ratio: f64,
    pub limit: f64,
    pub gate_rect_magic_units: [i64; 4],
    pub magic_instance: Option<String>,
    pub receiver: Option<MagicReceiver>,
}

#[derive(Debug, Serialize)]
pub struct MagicAntennaBindings {
    pub schema: &'static str,
    pub revision: String,
    pub log_sha256: String,
    pub unbound: usize,
    pub findings: Vec<MagicFinding>,
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::Input {
        code: "MAGIC_ANTENNA_BINDING",
        message: message.to_string(),
    }
}

fn findings(log: &str, cap: usize) -> Result<Vec<MagicFinding>> {
    if !(log.contains("Running antenna checks.")
        && log.contains("antennacheck finished.")
        && (log.contains("RR_ANT_DONE") || log.contains("GATE_DONE")))
    {
        return Err(invalid("Magic antenna report is incomplete"));
    }
    let mut findings = Vec::new();
    let mut instance = None;
    let mut lines = log.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix("Cell: ") {
            instance = Some(name.to_owned());
            continue;
        }
        let Some(plane) = line.strip_prefix("Antenna violation detected at plane ") else {
            instance = None;
            continue;
        };
        let (ratio, limit) = lines
            .next()
            .and_then(|line| line.strip_prefix("Effective antenna ratio "))
            .and_then(|line| line.split_once(" > limit "))
            .ok_or_else(|| invalid("missing ratio or limit"))?;
        let number = |value: &str| {
            value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or_else(|| invalid("invalid antenna ratio"))
        };
        let rect = lines
            .next()
            .and_then(|line| line.strip_prefix("Gate rect "))
            .ok_or_else(|| invalid("missing gate rectangle"))?;
        let coords: Vec<_> = rect
            .split_whitespace()
            .filter(|part| *part != "to")
            .map(|part| {
                part.trim_matches(['(', ')'])
                    .parse::<i64>()
                    .map_err(invalid)
            })
            .collect::<Result<_>>()?;
        let coords: [i64; 4] = coords
            .try_into()
            .map_err(|_| invalid("invalid gate rectangle"))?;
        if coords[0] >= coords[2] || coords[1] >= coords[3] {
            return Err(invalid("empty gate rectangle"));
        }
        if findings.len() >= cap {
            return Err(Error::Budget("Magic antenna marker count".into()));
        }
        findings.push(MagicFinding {
            plane: plane.into(),
            effective_ratio: number(ratio)?,
            limit: number(limit)?,
            gate_rect_magic_units: coords,
            magic_instance: instance.take(),
            receiver: None,
        });
    }
    if findings.len() != log.matches("Antenna violation detected").count() {
        return Err(invalid("unrecognized Magic antenna marker"));
    }
    Ok(findings)
}

fn checked_path(dir: &Path, master: &str) -> Result<PathBuf> {
    if master.is_empty()
        || master.len() > 255
        || !master
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(invalid("unsupported Magic extraction cell name"));
    }
    let path = dir.join(format!("{master}.ext")).canonicalize()?;
    if path.parent() != Some(dir) {
        return Err(invalid("extraction leaves its directory"));
    }
    Ok(path)
}

#[derive(Clone, Copy)]
struct Use<'a> {
    master: &'a str,
    at: [i64; 2],
    x_sign: i64,
    y_sign: i64,
}

fn transforms<'a>(top: &'a str, limits: &ResourceLimits) -> Result<BTreeMap<&'a str, Use<'a>>> {
    let mut out = BTreeMap::new();
    for line in top.lines().filter_map(|line| line.strip_prefix("use ")) {
        let fields: Vec<_> = line.split_whitespace().take(9).collect();
        let [
            master,
            label,
            x_sign @ ("1" | "-1"),
            "0",
            x,
            "0",
            sign @ ("1" | "-1"),
            y,
        ] = fields.as_slice()
        else {
            continue;
        };
        let coordinate = |value: &str| value.parse::<i64>().map_err(invalid);
        let site = Use {
            master,
            at: [coordinate(x)?, coordinate(y)?],
            x_sign: coordinate(x_sign)?,
            y_sign: coordinate(sign)?,
        };
        if out.len() >= limits.max_instances {
            return Err(Error::Budget("Magic extracted instances".into()));
        }
        if out.insert(*label, site).is_some() {
            return Err(invalid("duplicate extraction instance"));
        }
    }
    Ok(out)
}

fn scale(value: i64, units: i64) -> Result<i64> {
    value
        .checked_mul(units)
        .ok_or_else(|| invalid("Magic coordinate overflow"))
}

fn local_gate(rect: [i64; 4], site: Use<'_>) -> Result<[i64; 4]> {
    let [lx, ly, ux, uy] = rect;
    let rel = |a: i64, b: i64| {
        a.checked_sub(b)
            .ok_or_else(|| invalid("Magic coordinate overflow"))
    };
    let [x0, x1] = [
        scale(rel(lx, site.at[0])?, site.x_sign)?,
        scale(rel(ux, site.at[0])?, site.x_sign)?,
    ];
    let [y0, y1] = [
        scale(rel(ly, site.at[1])?, site.y_sign)?,
        scale(rel(uy, site.at[1])?, site.y_sign)?,
    ];
    Ok([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
}

type DeviceGates = BTreeMap<[i64; 4], BTreeSet<String>>;
fn devices(contents: &str, limits: &ResourceLimits) -> Result<DeviceGates> {
    let mut gates = DeviceGates::new();
    for line in contents
        .lines()
        .filter(|line| line.starts_with("device msubckt "))
    {
        let fields: Vec<_> = line.split_whitespace().take(11).collect();
        let [_, _, _, x, y, _, _, length, width, _, pin] = fields.as_slice() else {
            continue;
        };
        let (Some(length), Some(width)) = (length.strip_prefix("l="), width.strip_prefix("w="))
        else {
            continue;
        };
        let coordinate = |v: &str| v.parse::<i64>().map_err(invalid);
        let (x, y) = (coordinate(x)?, coordinate(y)?);
        let end = |at: i64, size: &str| {
            at.checked_add(coordinate(size)?)
                .ok_or_else(|| invalid("extracted MOS dimensions overflow"))
        };
        gates
            .entry([x, y, end(x, length)?, end(y, width)?])
            .or_default()
            .insert(pin.trim_matches('"').into());
        if gates.len() > limits.max_shapes {
            return Err(Error::Budget("Magic device gates".into()));
        }
    }
    Ok(gates)
}

struct PlacedInputs<'a> {
    // The reference origin alone cannot distinguish reflected neighbours.
    sites: BTreeMap<(&'a str, i64, i64, i64, i64), u32>,
    rows: BTreeMap<i64, Vec<(i64, i64, u32)>>,
    records: Vec<rustroad_core::Placed>,
}

impl<'a> PlacedInputs<'a> {
    fn new(snapshot: &'a Snapshot, limits: &ResourceLimits) -> Result<Self> {
        let design = &snapshot.metadata().design;
        let model = snapshot
            .connectivity()
            .ok_or_else(|| invalid("workspace has no linked cells"))?;
        if design.cells.len() > limits.max_instances {
            return Err(Error::Budget("Magic binding placement cells".into()));
        }
        let mut this = Self {
            sites: BTreeMap::new(),
            rows: BTreeMap::new(),
            records: snapshot.records().collect(),
        };
        for (i, (cell, place)) in design.cells.iter().zip(&this.records).enumerate() {
            let master = &model.masters[model.instance_masters[i] as usize];
            if cell.fixed.is_some()
                || !master
                    .class
                    .as_deref()
                    .is_some_and(|class| class.split_whitespace().next() == Some("CORE"))
            {
                continue;
            }
            let orientation = rustroad_core::placed_orientation_for(design, cell, place)?;
            let ([x, y], [sx, sy]) = orientation.reference_transform(place)?;
            if this
                .sites
                .insert((master.name.as_str(), x, y, sx, sy), i as u32)
                .is_some()
            {
                return Err(invalid("duplicate placed instance transform"));
            }
            this.rows
                .entry(place.y)
                .or_default()
                .push((place.x, place.x + place.width, i as u32));
        }
        for row in this.rows.values_mut() {
            row.sort_unstable();
        }
        Ok(this)
    }

    fn spatial(&self, gate: Rect) -> Option<u32> {
        let (_, row) = self.rows.range(..=gate.ly).next_back()?;
        let at = row
            .partition_point(|(left, _, _)| *left <= gate.lx)
            .checked_sub(1)?;
        let (_, right, index) = row[at];
        let p = self.records[index as usize];
        (gate.ux <= right && gate.uy <= p.y + p.height).then_some(index)
    }
}

/// Bind an already completed Magic run using exact GDS extraction transforms
/// and the routed workspace's placed cells and signal connectivity.
/// Missing or ambiguous device/terminal evidence stays explicit in the result.
pub fn bind_sky130_magic_antenna(
    snapshot: &Snapshot,
    request: &MagicAntennaInput,
    limits: &ResourceLimits,
) -> Result<MagicAntennaBindings> {
    let design = &snapshot.metadata().design;
    if !(1..=i64::from(design.units_per_micron)).contains(&request.dbu_per_magic_unit) {
        return Err(invalid("Magic unit falls outside workspace DBU"));
    }
    let (log, log_id) = read_input(
        &request.log,
        REPORT_BYTES.min(limits.max_text_bytes),
        "magic_antenna_log",
    )?;
    let mut findings = findings(&log, MAX_MARKERS.min(limits.max_candidates))?;
    let dir = request.extraction.canonicalize()?;
    let top = checked_path(&dir, &design.name)?;
    geometry::admit(2, limits.max_input_files, "Magic extraction file count")?;
    let (contents, _) = read_input(
        &top,
        (64 << 20).min(limits.max_text_bytes),
        "magic_antenna_top",
    )?;
    let mut work = contents
        .len()
        .saturating_add(log.len())
        .saturating_add(design.cells.len());
    geometry::admit(work, limits.max_work, "Magic binding input work")?;
    let uses = transforms(&contents, limits)?;
    let model = snapshot
        .connectivity()
        .ok_or_else(|| invalid("workspace has no linked cells"))?;
    let pins = PinIndex::new(model, &crate::pdk::connection_limits(design)?)?;
    let placed = PlacedInputs::new(snapshot, limits)?;
    let units = request.dbu_per_magic_unit;
    let mut by_site = BTreeMap::<u32, Option<Use<'_>>>::new();
    let mut by_label = BTreeMap::new();
    for (name, site) in uses {
        let key = (
            site.master,
            scale(site.at[0], units)?,
            scale(site.at[1], units)?,
            site.x_sign,
            site.y_sign,
        );
        if let Some(&instance) = placed.sites.get(&key) {
            by_label.insert(name, instance);
            by_site
                .entry(instance)
                .and_modify(|previous| *previous = None)
                .or_insert(Some(site));
        }
    }
    let mut cache = BTreeMap::<&str, DeviceGates>::new();
    for finding in &mut findings {
        let [lx, ly, ux, uy] = finding.gate_rect_magic_units;
        let gate = Rect {
            lx: scale(lx, units)?,
            ly: scale(ly, units)?,
            ux: scale(ux, units)?,
            uy: scale(uy, units)?,
        };
        let tagged = finding
            .magic_instance
            .as_deref()
            .and_then(|label| by_label.get(label))
            .copied();
        let spatial = placed.spatial(gate);
        if let (Some(a), Some(b)) = (tagged, spatial)
            && a != b
        {
            return Err(invalid("tagged and spatial receiver instances disagree"));
        }
        let Some(instance) = tagged.or(spatial) else {
            continue;
        };
        let Some(Some(site)) = by_site.get(&instance).copied() else {
            continue;
        };
        if !cache.contains_key(site.master) {
            geometry::admit(
                cache.len() + 3,
                limits.max_input_files,
                "Magic extraction file count",
            )?;
            let path = checked_path(&dir, site.master)?;
            let (text, _) = read_input(
                &path,
                DEVICE_BYTES.min(limits.max_text_bytes),
                "magic_antenna_device",
            )?;
            geometry::charge(
                &mut work,
                text.len(),
                limits.max_work,
                "Magic binding device work",
            )?;
            cache.insert(site.master, devices(&text, limits)?);
        }
        let rect = local_gate(finding.gate_rect_magic_units, site)?;
        let Some(labels) = cache[site.master].get(&rect).filter(|pins| pins.len() == 1) else {
            continue;
        };
        let master = &model.masters[model.instance_masters[instance as usize] as usize];
        let Some((terminal, pin)) = master.pins.iter().enumerate().find(|(_, pin)| {
            pin.direction == Some(Direction::Input)
                && !pin.use_.is_supply()
                && labels.contains(&pin.name)
        }) else {
            continue;
        };
        let id = pins.get(PinOwner::Instance {
            instance,
            terminal: terminal as u32,
        })?;
        if let Some(net) = model.pins[id as usize].net {
            finding.receiver = Some(MagicReceiver {
                instance: design.cells[instance as usize].name.clone(),
                pin: pin.name.clone(),
                net: model.nets[net as usize].name.clone(),
            });
        }
    }
    Ok(MagicAntennaBindings {
        schema: "rustroad.antenna-magic-binding.v1",
        revision: snapshot.metadata().revision.clone(),
        log_sha256: log_id.sha256,
        unbound: findings
            .iter()
            .filter(|finding| finding.receiver.is_none())
            .count(),
        findings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inverse_gate_uses_both_extracted_axis_signs() {
        let uses = transforms(
            "use inv n 1 0 10 0 1 20
use inv fs 1 0 10 0 -1 20
use inv fn -1 0 10 0 1 20
use inv s -1 0 10 0 -1 20",
            &ResourceLimits::default(),
        )
        .unwrap();
        for (label, world) in [
            ("n", [11, 22, 14, 25]),
            ("fs", [11, 15, 14, 18]),
            ("fn", [6, 22, 9, 25]),
            ("s", [6, 15, 9, 18]),
        ] {
            assert_eq!(local_gate(world, uses[label]).unwrap(), [1, 2, 4, 5]);
        }
    }
}
