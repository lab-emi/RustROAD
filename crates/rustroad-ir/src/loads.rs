// SPDX-License-Identifier: Apache-2.0
//! Instance power, voltage source locations, and transient stimulus.

use crate::mesh::{Bounds, Instance, PadSpec, PdnMesh, Point};
use crate::{
    IrError, IrLimits, Result, charge, check_limit, check_name, invalid, nonnegative, positive,
    read_input, read_json,
};
use rustroad_formats::lef::parse_micron_dbu;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use xxhash_rust::xxh3::xxh3_64;

const POWER_MAGIC: &[u8; 8] = b"RPWR0001";

#[derive(Clone, Debug, PartialEq)]
pub struct InstancePower {
    pub name: String,
    pub internal_w: f64,
    pub switching_w: f64,
    pub leakage_w: f64,
    pub total_w: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PowerCorner {
    pub name: String,
    pub nominal_voltage_v: f64,
    pub instances: Vec<InstancePower>,
}

impl PowerCorner {
    pub fn into_power_input(self) -> PowerInput {
        PowerInput::Table(
            self.instances
                .into_iter()
                .map(|p| (p.name, p.total_w))
                .collect(),
        )
    }
}

/// Read the RustSTA `RPWR0001` file, including its little-endian XXH3 footer.
pub fn read_power_rbin(path: &Path, limits: &IrLimits) -> Result<Vec<PowerCorner>> {
    parse_power_rbin(&read_input(path, limits)?, limits)
}

/// Decode every corner and all four power components in canonical file order.
pub fn parse_power_rbin(image: &[u8], limits: &IrLimits) -> Result<Vec<PowerCorner>> {
    check_limit(image.len(), limits.max_input_bytes, "power.rbin bytes")?;
    if image.len() < 24 || !image.starts_with(POWER_MAGIC) {
        return Err(bad_power("invalid or truncated power.rbin header"));
    }
    let (body, footer) = image.split_at(image.len() - 8);
    if xxh3_64(body) != u64::from_le_bytes(footer.try_into().expect("8-byte power footer")) {
        return Err(bad_power("power.rbin checksum mismatch"));
    }
    let mut read = PowerReader {
        body: &body[POWER_MAGIC.len()..],
        limits,
    };
    if read.u32()? != 1 {
        return Err(bad_power("unsupported power.rbin version"));
    }
    let count = read.count(limits.max_corners, 17, "power.rbin corners")?;
    let mut corners = Vec::with_capacity(count);
    let mut previous = "";
    for _ in 0..count {
        let name = read.name_after(previous)?;
        previous = name;
        let nominal_voltage_v = read.number()?;
        let n = read.count(limits.max_instances, 37, "power.rbin instances")?;
        let mut instances = Vec::with_capacity(n);
        let mut last_instance = "";
        for _ in 0..n {
            let instance = read.name_after(last_instance)?;
            last_instance = instance;
            instances.push(InstancePower {
                name: instance.into(),
                internal_w: read.number()?,
                switching_w: read.number()?,
                leakage_w: read.number()?,
                total_w: read.number()?,
            });
        }
        corners.push(PowerCorner {
            name: name.into(),
            nominal_voltage_v,
            instances,
        });
    }
    if !read.body.is_empty() {
        return Err(bad_power("trailing bytes in power.rbin"));
    }
    Ok(corners)
}

fn bad_power(message: impl Into<String>) -> IrError {
    IrError::new("INVALID_POWER_TABLE", message)
}

struct PowerReader<'a> {
    body: &'a [u8],
    limits: &'a IrLimits,
}

impl<'a> PowerReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (used, remaining) = self
            .body
            .split_at_checked(n)
            .ok_or_else(|| bad_power("truncated power.rbin"))?;
        self.body = remaining;
        Ok(used)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4-byte field"),
        ))
    }

    fn number(&mut self) -> Result<f64> {
        let value = f64::from_le_bytes(self.take(8)?.try_into().expect("8-byte field"));
        if !value.is_finite() {
            return Err(bad_power("non-finite power.rbin value"));
        }
        Ok(value)
    }

    fn name_after(&mut self, previous: &str) -> Result<&'a str> {
        let n = self.u32()? as usize;
        check_limit(n, self.limits.max_name_bytes, "power.rbin name bytes")?;
        let name = std::str::from_utf8(self.take(n)?)
            .map_err(|_| bad_power("invalid power.rbin UTF-8 name"))?;
        if name <= previous {
            return Err(bad_power("noncanonical or duplicate name in power.rbin"));
        }
        Ok(name)
    }

    fn count(&mut self, limit: usize, record_minimum: usize, description: &str) -> Result<usize> {
        let n = self.u32()? as usize;
        check_limit(n, limit, description)?;
        if n > self.body.len() / record_minimum {
            return Err(bad_power("truncated power.rbin records"));
        }
        Ok(n)
    }
}

#[derive(Clone, Debug)]
pub enum PowerInput {
    Table(BTreeMap<String, f64>),
    /// Total watts at uniform density over the placed instance footprints.
    /// For an unplaced grid, distribute equally over its nodes.
    UniformWatts(f64),
}

impl PowerInput {
    pub fn read_json(path: &Path, limits: &IrLimits) -> Result<Self> {
        Ok(Self::Table(read_json(path, limits)?))
    }
}

#[derive(Clone, Debug)]
pub struct CurrentLoads {
    pub per_node_a: Vec<f64>,
    pub total_power_w: f64,
}

/// Divide each instance's current across its attached nodes. Standard cells
/// normally contribute to one rail tap and macros to each ring/collector tap.
pub fn attach_power(
    mesh: &PdnMesh,
    power: &PowerInput,
    vdd: f64,
    limits: &IrLimits,
) -> Result<CurrentLoads> {
    mesh.violations.require_connected()?;
    if !positive(vdd) {
        return Err(invalid("vdd must be finite and positive"));
    }
    let mut per_node_a = vec![0.0; mesh.nodes.len()];
    let mut total_power_w = 0.0;
    let mut stamp = |instance: &Instance, watts: f64| {
        total_power_w += watts;
        let each = watts / vdd / instance.nodes.len() as f64;
        for &node in &instance.nodes {
            per_node_a[node] += each;
        }
    };
    match power {
        PowerInput::Table(table) => {
            check_limit(table.len(), limits.max_instances, "power table instances")?;
            for (name, &watts) in table {
                check_name(name, limits)?;
                if !nonnegative(watts) {
                    return Err(bad_power(format!(
                        "non-finite or negative watts for {name}"
                    )));
                }
                let i = instance_index(mesh, name).ok_or_else(|| {
                    IrError::new(
                        "UNMATCHED_POWER_INSTANCE",
                        format!("power table instance {name} is absent from the mesh"),
                    )
                })?;
                stamp(&mesh.instances[i], watts);
            }
        }
        PowerInput::UniformWatts(watts) => {
            if !nonnegative(*watts) {
                return Err(bad_power("uniform watts must be finite and nonnegative"));
            }
            if mesh.instances.is_empty() {
                per_node_a.fill(*watts / vdd / mesh.nodes.len() as f64);
            } else {
                let area_sum: f64 = mesh.instances.iter().map(|i| footprint(i.bbox_dbu)).sum();
                for instance in &mesh.instances {
                    stamp(instance, watts * (footprint(instance.bbox_dbu) / area_sum));
                }
            }
            total_power_w = *watts;
        }
    }
    if !nonnegative(total_power_w) || per_node_a.iter().any(|&a| !nonnegative(a)) {
        return Err(bad_power("total power or attached current overflow"));
    }
    Ok(CurrentLoads {
        per_node_a,
        total_power_w,
    })
}

fn instance_index(mesh: &PdnMesh, name: &str) -> Option<usize> {
    mesh.instances
        .binary_search_by(|i| i.name.as_str().cmp(name))
        .ok()
}

fn footprint([x0, y0, x1, y1]: Bounds) -> f64 {
    x1.abs_diff(x0) as f64 * y1.abs_diff(y0) as f64
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SourceFile {
    Pads(Vec<PadSpec>),
    Object { schema: String, pads: Vec<PadSpec> },
}

/// Read exact DBU-based JSON or `x_um y_um layer` VSRC locations. Decimal
/// micron coordinates go through the same exact converter used for LEF.
pub fn read_voltage_sources(
    path: &Path,
    dbu_per_micron: u32,
    limits: &IrLimits,
) -> Result<Vec<PadSpec>> {
    let bytes = read_input(path, limits)?;
    let text =
        std::str::from_utf8(&bytes).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    let pads = if text.trim_start().starts_with(['{', '[']) {
        match serde_json::from_slice::<SourceFile>(&bytes)
            .map_err(|e| invalid(format!("{}: {e}", path.display())))?
        {
            SourceFile::Pads(pads) => pads,
            SourceFile::Object { schema, pads } if schema == "rustroad.vsrc.v1" => pads,
            SourceFile::Object { .. } => return Err(invalid("invalid voltage source JSON schema")),
        }
    } else {
        let mut pads = Vec::new();
        for (i, line) in text.lines().enumerate() {
            let input = line.split('#').next().unwrap_or("").trim();
            if input.is_empty() {
                continue;
            }
            check_limit(pads.len() + 1, limits.max_pads, "voltage sources")?;
            let mut fields = input.split_whitespace();
            let err = || {
                invalid(format!(
                    "{}:{}: expected x_um y_um layer",
                    path.display(),
                    i + 1
                ))
            };
            let (Some(x), Some(y), Some(layer), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(err());
            };
            let convert = |c: &str| {
                parse_micron_dbu(c, dbu_per_micron)
                    .map_err(|e| invalid(format!("{}:{}: {e}", path.display(), i + 1)))
            };
            check_name(layer, limits)?;
            pads.push(PadSpec {
                at_dbu: [convert(x)?, convert(y)?],
                layer: layer.into(),
                voltage_v: None,
                r_pkg_ohm: 0.0,
            });
        }
        pads
    };
    check_limit(pads.len(), limits.max_pads, "voltage sources")?;
    Ok(pads)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CurrentPulse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default, alias = "region", skip_serializing_if = "Option::is_none")]
    pub bbox_dbu: Option<Bounds>,
    pub start_step: usize,
    pub end_step: usize,
    pub current_a: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Waveform {
    #[serde(default)]
    pub schema: Option<String>,
    pub dt_ps: f64,
    pub steps: usize,
    #[serde(default)]
    pub pulses: Vec<CurrentPulse>,
    #[serde(default)]
    pub decap_f_per_um2: f64,
    #[serde(default, alias = "C_decap")]
    pub decap_f: BTreeMap<String, f64>,
}

impl Waveform {
    pub fn read(path: &Path, limits: &IrLimits) -> Result<Self> {
        read_json(path, limits)
    }

    pub(crate) fn prepare(&self, mesh: &PdnMesh, limits: &IrLimits) -> Result<WaveformPlan> {
        if self
            .schema
            .as_deref()
            .is_some_and(|s| s != "rustroad.ir-waveform.v1")
            || !positive(self.dt_ps * 1.0e-12)
            || !(self.dt_ps * self.steps as f64).is_finite()
            || self.steps == 0
            || !nonnegative(self.decap_f_per_um2)
        {
            return Err(invalid(
                "invalid waveform schema, time step, step count, or decap density",
            ));
        }
        check_limit(self.steps, limits.max_transient_steps, "transient steps")?;
        check_limit(self.pulses.len(), limits.max_pulses, "transient pulses")?;
        check_limit(
            self.decap_f.len(),
            limits.max_instances,
            "transient explicit decaps",
        )?;
        let mut work = mesh
            .nodes
            .len()
            .saturating_add(mesh.branches.len())
            .saturating_mul(self.steps);
        check_limit(
            work,
            limits.max_transient_work,
            "transient nodal and branch updates",
        )?;
        let mut capacitance_f = vec![0.0; mesh.nodes.len()];
        let dbu = f64::from(mesh.dbu_per_micron);
        for (name, &c) in &self.decap_f {
            if instance_index(mesh, name).is_none() || !nonnegative(c) {
                return Err(invalid(format!("invalid decap or unknown instance {name}")));
            }
        }
        for instance in &mesh.instances {
            let capacitance = self
                .decap_f
                .get(&instance.name)
                .copied()
                .or(instance.decap_f)
                .unwrap_or_else(|| {
                    if instance.is_decap {
                        self.decap_f_per_um2 * (footprint(instance.bbox_dbu) / (dbu * dbu))
                    } else {
                        0.0
                    }
                });
            let each = capacitance / instance.nodes.len() as f64;
            for &node in &instance.nodes {
                capacitance_f[node] += each;
            }
        }
        if capacitance_f.iter().any(|&c| !nonnegative(c)) {
            return Err(invalid("transient capacitance overflow"));
        }

        let mut events = vec![Vec::new(); self.steps];
        let mut pulses = Vec::with_capacity(self.pulses.len());
        for pulse in &self.pulses {
            if pulse.start_step >= pulse.end_step
                || pulse.end_step > self.steps
                || !pulse.current_a.is_finite()
            {
                return Err(invalid("invalid pulse current or step range"));
            }
            let (mut taps, count) = match (&pulse.instance, pulse.bbox_dbu) {
                (Some(name), None) => {
                    let i = instance_index(mesh, name)
                        .ok_or_else(|| invalid(format!("unknown pulse instance {name}")))?;
                    (
                        mesh.instances[i]
                            .nodes
                            .iter()
                            .map(|&node| {
                                (node, pulse.current_a / mesh.instances[i].nodes.len() as f64)
                            })
                            .collect(),
                        1,
                    )
                }
                (None, Some(region)) if region[0] <= region[2] && region[1] <= region[3] => {
                    region_taps(mesh, region, pulse.current_a, &mut work, limits)?
                }
                _ => {
                    return Err(invalid(
                        "each pulse requires exactly one instance or bbox_dbu",
                    ));
                }
            };
            if count == 0 {
                return Err(invalid("pulse region contains no load locations"));
            }
            charge(
                &mut work,
                taps.len().saturating_mul(pulse.end_step - pulse.start_step),
                limits.max_transient_work,
                "transient pulse updates",
            )?;
            taps.sort_by_key(|&(node, _)| node);
            let id = pulses.len();
            pulses.push(taps);
            events[pulse.start_step].push((id, true));
            if pulse.end_step < self.steps {
                events[pulse.end_step].push((id, false));
            }
        }
        Ok(WaveformPlan {
            capacitance_f,
            events,
            pulses,
        })
    }
}

type NodalCurrent = (usize, f64);

pub(crate) struct WaveformPlan {
    pub capacitance_f: Vec<f64>,
    pub events: Vec<Vec<(usize, bool)>>,
    pub pulses: Vec<Vec<NodalCurrent>>,
}

fn region_taps(
    mesh: &PdnMesh,
    region: Bounds,
    current: f64,
    work: &mut usize,
    limits: &IrLimits,
) -> Result<(Vec<NodalCurrent>, usize)> {
    let within =
        |[x, y]: Point| region[0] <= x && x <= region[2] && region[1] <= y && y <= region[3];
    if mesh.instances.is_empty() {
        charge(
            work,
            mesh.nodes.len(),
            limits.max_transient_work,
            "waveform region lookup",
        )?;
        let mut taps: Vec<_> = mesh
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| within(n.at_dbu))
            .map(|(i, _)| (i, 0.0))
            .collect();
        let count = taps.len();
        let share = current / count as f64;
        for (_, value) in &mut taps {
            *value = share;
        }
        Ok((taps, count))
    } else {
        charge(
            work,
            mesh.instances.len(),
            limits.max_transient_work,
            "waveform region lookup",
        )?;
        let matching: Vec<_> = mesh
            .instances
            .iter()
            .filter(|i| {
                let [x0, y0, x1, y1] = i.bbox_dbu;
                within([x0.midpoint(x1), y0.midpoint(y1)])
            })
            .collect();
        let count = matching.len();
        let share = current / count as f64;
        let taps = matching
            .into_iter()
            .flat_map(|i| {
                i.nodes
                    .iter()
                    .map(move |&node| (node, share / i.nodes.len() as f64))
            })
            .collect();
        Ok((taps, count))
    }
}
