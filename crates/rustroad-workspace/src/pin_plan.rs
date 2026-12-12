// SPDX-License-Identifier: Apache-2.0
//! Files-only macro contract negotiation. Keep the engine independent of the
//! application crate by hashing the ADR-04 projection of the JSON document.
#![deny(unsafe_code)]
mod placed;
use crate::{
    Error, Result,
    eco::write_atomic,
    pdk::{MAX_LEF_BYTES, read_input},
};
use rustroad_formats::lef::{self, LefLayer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

pub struct PinPlanRequest {
    pub def: PathBuf,
    pub lefs: Vec<PathBuf>,
    pub master: String,
    pub manifest: PathBuf,
    pub out_abstract: PathBuf,
    pub out_report: Option<PathBuf>,
}

#[derive(Serialize)]
pub struct PinPlanReport {
    pub schema: &'static str,
    pub ok: bool,
    pub master: String,
    pub instance: String,
    pub units_per_micron: u32,
    pub pins: usize,
    pub preserved: usize,
    pub connected_pins: usize,
    pub hpwl_before_dbu: i64,
    pub hpwl_after_dbu: i64,
    pub interface_rev: String,
}

type Rect = [i64; 4];

#[derive(Deserialize)]
struct Pin {
    name: String,
    layer: String,
    #[serde(rename = "use")]
    usage: String,
    rects_dbu: Vec<Rect>,
    locked: bool,
}

fn invalid(s: impl Into<String>) -> Error {
    Error::Input {
        code: "PIN_PLAN",
        message: s.into(),
    }
}
fn center([x, y, u, v]: Rect) -> [i64; 2] {
    [x.midpoint(u), y.midpoint(v)]
}
fn near(a: Rect, b: Rect, gap: i64) -> bool {
    (0..2).all(|i| a[i] < b[i + 2] + gap && b[i] < a[i + 2] + gap)
}
fn revision(doc: &Value) -> Result<String> {
    let mut projection = json!({"master":doc["master"],"pdk":doc["pdk"],"dbu_per_um":doc["dbu_per_um"],"interface":doc["interface"],"timing":doc["timing"]});
    projection.sort_all_objects();
    Ok(format!(
        "sha256:{:x}",
        Sha256::digest(serde_json::to_vec(&projection)?)
    ))
}

struct Planner {
    placed: placed::Placement,
    layers: BTreeMap<String, LefLayer>,
    grid: i64,
    size: [i64; 2],
    occupied: Vec<Rect>,
    work: usize,
}

impl Planner {
    // Primary objective is incremental net bounding-box length. Among equal
    // spans prefer the centroid, then proximity to the previous slot.
    fn choose(&mut self, pin: &Pin) -> Result<(&'static str, Rect)> {
        let layer = self
            .layers
            .get(&pin.layer)
            .ok_or_else(|| invalid(format!("unknown routing layer {}", pin.layer)))?;
        let pitch = layer
            .pitch
            .ok_or_else(|| invalid("missing routing pitch"))?;
        let offset = layer.offset.unwrap_or_default();
        let grid = self.grid;
        let width = layer
            .width
            .ok_or_else(|| invalid("missing routing width"))?;
        let spacing = layer.spacing.unwrap_or(width).max(grid);
        if pitch
            .into_iter()
            .chain([width, spacing])
            .any(|n| !(1..=100_000_000).contains(&n))
            || offset.iter().any(|v| v.unsigned_abs() > 100_000_000)
        {
            return Err(invalid("invalid LEF routing grid"));
        }
        let old = pin
            .rects_dbu
            .first()
            .copied()
            .unwrap_or([0, 0, self.size[0], self.size[1]]);
        let prev = center(old);
        let pg = matches!(pin.usage.as_str(), "POWER" | "GROUND");
        let contact = if pg && !pin.rects_dbu.is_empty() {
            (old[2] - old[0]).min(old[3] - old[1])
        } else {
            width
        };
        let half = ((contact.max(width) + grid * 2 - 1) / (grid * 2)) * grid;
        let ceil = |x: i64, y: i64| x / y + i64::from(x % y != 0);
        let area = layer.min_area.unwrap_or(0).max(0);
        if area > self.size[0] * self.size[1] {
            return Err(invalid("routing minimum area exceeds macro size"));
        }
        let depth = ceil(ceil(area, 2 * half).max(2 * half), 2 * grid) * 2 * grid;
        let mut best = None;
        for (edge, axis, high) in [
            ("W", 1, false),
            ("E", 1, true),
            ("S", 0, false),
            ("N", 0, true),
        ] {
            if depth > self.size[1 - axis] {
                continue;
            }
            let orientation = self.placed.orientation;
            let global = orientation.global_axis(axis);
            let delta = offset[global] - self.placed.origin[global];
            let phase = orientation.local(axis, delta, self.size);
            let mut slot = phase.rem_euclid(pitch[global]);
            while slot + half <= self.size[axis] {
                self.work = self.work.saturating_add(1 + self.occupied.len());
                if self.work > 100_000_000 {
                    return Err(Error::Budget("pin-plan slot comparisons".into()));
                }
                let c = slot;
                slot += pitch[global];
                if c < half || c % grid != 0 {
                    continue;
                }
                let mut r = [0; 4];
                r[axis] = c - half;
                r[axis + 2] = c + half;
                r[1 - axis] = if high { self.size[1 - axis] - depth } else { 0 };
                r[3 - axis] = r[1 - axis] + depth;
                if self.occupied.iter().any(|&b| near(r, b, spacing)) {
                    continue;
                }
                let at = center(r);
                let cost = self
                    .placed
                    .targets
                    .get(&pin.name)
                    .map(|b| b.cost(at))
                    .unwrap_or_default();
                let movement = (at[0] - prev[0]).abs() + (at[1] - prev[1]).abs();
                let score = (cost, movement, edge, r);
                if best.is_none_or(|b| score < b) {
                    best = Some(score);
                }
            }
        }
        best.map(|(_, _, e, r)| (e, r))
            .ok_or_else(|| invalid(format!("no legal track for {}", pin.name)))
    }
}

pub fn pin_plan(req: &PinPlanRequest) -> Result<PinPlanReport> {
    let outs = std::iter::once(&req.out_abstract).chain(&req.out_report);
    if req.out_report.as_ref() == Some(&req.out_abstract)
        || outs
            .into_iter()
            .any(|p| p == &req.def || p == &req.manifest || req.lefs.contains(p))
    {
        return Err(invalid("outputs must differ from each other and inputs"));
    }
    let mut doc: Value = serde_json::from_str(&read_input(&req.manifest, 16 << 20, "abstract")?.0)?;
    if doc["schema"] != "rusteda.macro-abstract.v1"
        || doc["master"] != req.master
        || !doc["views"]["gds_real"].is_null()
    {
        return Err(invalid("expected matching virtual macro abstract"));
    }
    let dbu: u32 = serde_json::from_value(doc["dbu_per_um"].clone())?;
    let size: [i64; 2] = serde_json::from_value(doc["interface"]["size_dbu"].clone())?;
    let pins: Vec<Pin> = serde_json::from_value(doc["interface"]["pins"].clone())?;
    if pins.len() > 4096
        || req.lefs.len() > 32
        || req.lefs.is_empty()
        || dbu == 0
        || size.iter().any(|n| !(1..=1_000_000_000).contains(n))
    {
        return Err(invalid("invalid macro dimensions, pin count or LEF count"));
    }
    let mut layers = BTreeMap::new();
    let mut sizes = BTreeMap::new();
    let mut grid = None;
    let mut remaining = 256 << 20;
    for path in &req.lefs {
        let text = read_input(path, MAX_LEF_BYTES.min(remaining), "lef")?.0;
        remaining -= text.len() as u64;
        let lef = lef::parse_lef(
            &text,
            dbu,
            &lef::LefLimits {
                max_input_bytes: MAX_LEF_BYTES as usize,
                ..Default::default()
            },
        )
        .map_err(|e| invalid(e.to_string()))?;
        if let Some(g) = lef.manufacturing_grid
            && (!(1..=100_000_000).contains(&g) || grid.replace(g).is_some_and(|v| v != g))
        {
            return Err(invalid("inconsistent manufacturing grid"));
        }
        for l in lef
            .layers
            .into_iter()
            .filter(|l| l.kind.as_deref() == Some("ROUTING"))
        {
            layers.insert(l.name.clone(), l);
        }
        for m in lef.macros {
            if m.size.iter().any(|v| !(1..=1_000_000_000).contains(v))
                || (m.name == req.master && m.size != size)
            {
                return Err(invalid("invalid or inconsistent LEF master size"));
            }
            sizes.insert(m.name, m.size);
        }
    }
    let grid = grid.unwrap_or(1);
    let placed = placed::parse(
        &read_input(&req.def, 128 << 20, "def")?.0,
        &req.master,
        &sizes,
        size,
        dbu,
    )?;
    if size.iter().chain(&placed.origin).any(|n| n % grid != 0) {
        return Err(invalid("off-grid macro placement or size"));
    }
    let mut planner = Planner {
        placed,
        layers,
        grid,
        size,
        occupied: Vec::new(),
        work: 0,
    };
    let mut names = BTreeSet::new();
    let mut order = Vec::new();
    let mut unchanged = 0;
    for (i, p) in pins.iter().enumerate() {
        if !names.insert(&p.name)
            || !planner.layers.contains_key(&p.layer)
            || (p.locked && p.rects_dbu.is_empty())
            || p.rects_dbu
                .iter()
                .any(|r| (0..2).any(|j| r[j] < 0 || r[j] >= r[j + 2] || r[j + 2] > size[j]))
        {
            return Err(invalid(format!("invalid pin {}", p.name)));
        }
        if p.locked {
            if let Some(bounds) = planner.placed.targets.get(&p.name) {
                unchanged += bounds.cost(center(p.rects_dbu[0])).0;
            }
            planner.occupied.extend_from_slice(&p.rects_dbu);
        } else {
            order.push(i);
        }
    }
    order.sort_by_key(|&i| {
        (
            !matches!(pins[i].usage.as_str(), "POWER" | "GROUND"),
            !planner.placed.targets.contains_key(&pins[i].name),
            i,
        )
    });
    if let Some(pin) = planner
        .placed
        .targets
        .keys()
        .find(|pin| !names.contains(pin))
    {
        return Err(invalid(format!("DEF connects unknown macro pin {pin}")));
    }
    let mut before = unchanged;
    let mut after = unchanged;
    for &i in &order {
        let pin = &pins[i];
        let (edge, r) = planner.choose(pin)?;
        planner.occupied.push(r);
        if let Some(bounds) = planner.placed.targets.get(&pin.name) {
            before += bounds
                .cost(
                    pin.rects_dbu
                        .first()
                        .copied()
                        .map(center)
                        .unwrap_or([size[0] / 2, size[1] / 2]),
                )
                .0;
            after += bounds.cost(center(r)).0;
        }
        let p = &mut doc["interface"]["pins"][i];
        p["locked"] = json!(true);
        p["edge"] = json!(edge);
        p["rects_dbu"] = json!([r]);
    }
    let interface_rev = revision(&doc)?;
    doc["revs"]["interface_rev"] = json!(interface_rev);
    doc["evidence"]["contract"] = json!({"status":"locked","interface_rev":interface_rev});
    let report = PinPlanReport {
        schema: "rustroad.pin-plan.v1",
        ok: true,
        master: req.master.clone(),
        instance: planner.placed.instance,
        units_per_micron: dbu,
        pins: pins.len(),
        preserved: pins.len() - order.len(),
        connected_pins: planner.placed.targets.len(),
        hpwl_before_dbu: before,
        hpwl_after_dbu: after,
        interface_rev,
    };
    write_atomic(&req.out_abstract, &serde_json::to_vec_pretty(&doc)?)?;
    if let Some(path) = &req.out_report {
        write_atomic(path, &serde_json::to_vec_pretty(&report)?)?;
    }
    Ok(report)
}
