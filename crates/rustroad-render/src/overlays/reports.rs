// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! File adapters. Parse and validate complete reports before replacing any scene data.
use super::*;
use crate::scene::{PinDirection, read_input};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

fn invalid(msg: &str) -> RenderError {
    RenderError::Invalid(msg.to_owned())
}
fn report(path: &Path) -> Result<Value, RenderError> {
    let value: Value = serde_json::from_str(&read_input(path, 64 << 20)?)?;
    if !value.is_object() {
        return Err(invalid("expected report object"));
    }
    Ok(value)
}
fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k).filter(|v| !v.is_null()))
}
fn name<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    field(v, keys).and_then(Value::as_str).unwrap_or_default()
}
fn number(v: &Value, keys: &[&str]) -> Option<f64> {
    field(v, keys)?.as_f64()
}
fn array<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a [Value]> {
    keys.iter()
        .find_map(|k| v.get(*k)?.as_array().map(Vec::as_slice))
}
fn bounds(v: &Value) -> Option<Rect> {
    let [lx, ly, ux, uy] = if v.is_array() {
        if v.as_array()?.len() != 4 {
            return None;
        }
        [
            v[0].as_i64()?,
            v[1].as_i64()?,
            v[2].as_i64()?,
            v[3].as_i64()?,
        ]
    } else {
        [
            v["lx"].as_i64()?,
            v["ly"].as_i64()?,
            v["ux"].as_i64()?,
            v["uy"].as_i64()?,
        ]
    };
    (lx <= ux && ly <= uy).then_some(Rect { lx, ly, ux, uy })
}
fn grid(kind: HeatmapKind, mut tiles: Vec<HeatmapTile>) -> Option<HeatmapGrid> {
    if tiles.is_empty() {
        return None;
    }
    let mut xs = BTreeSet::new();
    let mut ys = BTreeSet::new();
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for t in &tiles {
        xs.insert(t.rect.lx);
        ys.insert(t.rect.ly);
        min = min.min(t.value);
        max = max.max(t.value);
    }
    let em = kind == HeatmapKind::EmUtilization;
    for t in &mut tiles {
        t.normalized = if em {
            (t.value / 100.).clamp(0., 1.) as f32
        } else if max > min {
            ((t.value - min) / (max - min)) as f32
        } else {
            f32::from(max > 0.)
        };
    }
    Some(HeatmapGrid {
        kind,
        title: kind.label().into(),
        unit: if em { "%" } else { "mV" }.into(),
        cols: xs.len() as u32,
        rows: ys.len() as u32,
        min_value: min,
        max_value: max,
        threshold: em.then_some(100.),
        tiles,
    })
}

pub fn attach_ir_overlay_json(scene: &mut RoadScene, path: &Path) -> Result<(), RenderError> {
    let v = report(path)?;
    if v["schema"] != "rustlayout.overlay.v1" {
        return Err(invalid("unsupported IR overlay schema"));
    }
    if let Some(scale) = v["dbu_per_micron"].as_u64()
        && scale != u64::from(scene.dbu_per_micron)
    {
        return Err(invalid("IR overlay DBU scale differs from scene"));
    }
    let mut ir = Vec::new();
    let mut em = Vec::new();
    let mut markers = Vec::new();
    let mut peak = None::<f64>;
    let is_em = matches!(
        v["kind"].as_str(),
        Some("em_utilization" | "em_util" | "em")
    );
    for (heat, electro) in [
        (&v["heatmap"], is_em),
        (&v["em_util"], true),
        (&v["em_heatmap"], true),
    ] {
        if heat.is_null() {
            continue;
        }
        for t in array(heat, &["tiles"]).ok_or_else(|| invalid("missing heatmap tiles"))? {
            let rect = bounds(&t["bbox_dbu"]).ok_or_else(|| invalid("invalid tile bbox_dbu"))?;
            let mut value = number(t, &["value", "utilization"])
                .ok_or_else(|| invalid("missing tile value"))?;
            let electro =
                electro || t["kind"] == "em_utilization" || t["category"] == "em_violation";
            if electro && heat["unit"] != "%" {
                value *= 100.;
            }
            if !electro && heat["unit"] == "V" {
                value *= 1000.;
            }
            if !value.is_finite() {
                return Err(invalid("heatmap value overflow"));
            }
            let tile = HeatmapTile {
                rect,
                value,
                normalized: 0.,
            };
            if electro {
                em.push(tile);
            } else {
                ir.push(tile);
                peak = Some(peak.map_or(value, |x| x.max(value)));
            }
        }
    }
    for (i, m) in array(&v, &["markers"])
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let rect = bounds(&m["bbox_dbu"]).ok_or_else(|| invalid("invalid marker bbox_dbu"))?;
        let category = name(m, &["category"]);
        let value = number(m, &["value", "utilization"]);
        if let Some(value) = value {
            if category == "em_violation" {
                em.push(HeatmapTile {
                    rect,
                    value: value * 100.,
                    normalized: 0.,
                });
            }
            if category == "ir_hotspot" {
                peak = Some(peak.map_or(value, |x| x.max(value)));
            }
        }
        markers.push(DiagnosticMarker {
            id: format!("ir:{i}"),
            category: category.into(),
            severity: match m["severity"].as_str() {
                Some("error") => DiagnosticSeverity::Error,
                Some("warning") => DiagnosticSeverity::Warning,
                _ => DiagnosticSeverity::Info,
            },
            label: name(m, &["label"]).into(),
            rect,
            value,
            net: m["net"].as_str().map(Into::into),
            instance: m["instance"].as_str().map(Into::into),
        });
    }
    if v["heatmap"].is_null() && markers.is_empty() && em.is_empty() {
        return Err(invalid("empty IR report"));
    }
    if !is_em {
        scene.overlays.ir_drop = grid(HeatmapKind::IrDrop, ir);
        scene.qor.max_ir_mv = peak;
    }
    scene.overlays.em_util = grid(HeatmapKind::EmUtilization, em);
    scene
        .overlays
        .diagnostics
        .retain(|d| !d.id.starts_with("ir:") || (is_em && d.category != "em_violation"));
    scene.overlays.diagnostics.extend(markers);
    Ok(())
}

fn instance(pin: &str) -> &str {
    pin.rsplit_once(['/', '.', ':']).map_or(pin, |(i, _)| i)
}

pub fn attach_timing_report_json(scene: &mut RoadScene, path: &Path) -> Result<(), RenderError> {
    let v = report(path)?;
    let paths = array(&v, &["paths", "critical_paths", "setup_paths"])
        .ok_or_else(|| invalid("missing timing paths"))?;
    let mut parsed = Vec::new();
    let mut worst = None::<f64>;
    let mut endpoint_slacks = BTreeMap::<&str, f64>::new();
    let mut unnamed_tns = 0.;
    let io: HashMap<_, _> = scene
        .io_pins
        .iter()
        .map(|p| (p.name.as_str(), center(p.rect)))
        .collect();
    for (i, p) in paths.iter().enumerate() {
        let slack =
            number(p, &["slack_ns", "slack"]).ok_or_else(|| invalid("missing path slack"))?;
        let start = name(p, &["startpoint", "startpoint_name", "from"]);
        let end = name(p, &["endpoint", "endpoint_name", "to"]);
        worst = Some(worst.map_or(slack, |x| x.min(slack)));
        if end.is_empty() {
            unnamed_tns += slack.min(0.)
        } else {
            endpoint_slacks
                .entry(end)
                .and_modify(|s| *s = s.min(slack))
                .or_insert(slack);
        }
        let mut points = Vec::new();
        let endpoints = [Value::from(start), Value::from(end)];
        for stage in array(p, &["points", "stages"]).unwrap_or(&endpoints) {
            let pin = stage
                .as_str()
                .unwrap_or_else(|| name(stage, &["pin", "pin_name", "name"]));
            let inst = name(
                stage,
                &["inst_name", "instance", "inst", "cell_name", "cell"],
            );
            let cell = [inst, instance(pin), pin]
                .into_iter()
                .find_map(|n| scene.find_cell_by_name(n));
            let (inst_name, pos_dbu) = if let Some(c) = cell {
                (c.name.clone(), center(c.rect))
            } else if let Some(&pos) = io.get(pin) {
                (pin.into(), pos)
            } else if let Some(pos) = coord(&stage["pos_dbu"]) {
                (inst.into(), pos)
            } else {
                continue;
            };
            points.push(TimingPathPoint {
                inst_name,
                pos_dbu,
                pin_name: pin.into(),
                net_name: field(stage, &["net", "net_name"])
                    .and_then(Value::as_str)
                    .map(Into::into),
                incr_delay_ns: number(stage, &["incr_delay_ns", "incr_delay", "incr", "delay_ns"])
                    .unwrap_or_default(),
                arrival_ns: number(stage, &["arrival_ns", "arrival"]).unwrap_or_default(),
            });
        }
        parsed.push(TimingPathOverlay {
            id: field(p, &["id", "handle"])
                .and_then(Value::as_str)
                .map_or_else(|| format!("path{i}"), Into::into),
            startpoint: start.into(),
            endpoint: end.into(),
            clock: name(p, &["clock", "capture_clock", "launch_clock"]).into(),
            slack_ns: slack,
            points,
        });
    }
    let metric = |keys: &[&str]| {
        [&v, &v["setup"], &v["summary"]]
            .into_iter()
            .find_map(|v| number(v, keys))
    };
    scene.qor.wns_ns = metric(&["wns_ns", "wns"]).or(worst);
    scene.qor.tns_ns = metric(&["tns_ns", "tns"]).or_else(|| {
        worst.map(|_| unnamed_tns + endpoint_slacks.values().map(|s| s.min(0.)).sum::<f64>())
    });
    scene.overlays.timing_paths = parsed;
    Ok(())
}

fn coord(v: &Value) -> Option<[i64; 2]> {
    if let Some(r) = bounds(v) {
        return Some(center(r));
    }
    if v.is_array() {
        return Some([v[0].as_i64()?, v[1].as_i64()?]);
    }
    if let Some(r) = bounds(&v["bbox_dbu"]) {
        return Some(center(r));
    }
    if let Some(xy) = field(v, &["pos_dbu", "at_dbu", "xy_dbu", "center_dbu"]) {
        return coord(xy);
    }
    Some([
        field(v, &["x", "x_dbu"])?.as_i64()?,
        field(v, &["y", "y_dbu"])?.as_i64()?,
    ])
}

pub fn attach_pin_plan_json(scene: &mut RoadScene, path: &Path) -> Result<(), RenderError> {
    let v = report(path)?;
    let mut arrows = Vec::new();
    let key = |p: &Value| name(p, &["pin_name", "pin", "name"]).to_owned();
    let mut before = HashMap::new();
    for p in array(&v, &["before"]).unwrap_or_default() {
        before.insert(key(p), p);
    }
    let entries = array(&v, &["pins", "assignments", "after"]);
    if entries.is_none()
        && v["pins"].is_u64()
        && v["hpwl_before_dbu"].is_number()
        && v["hpwl_after_dbu"].is_number()
    {
        // RustROAD's aggregate report carries no individual pin positions.
        scene.overlays.pin_migrations.clear();
        return Ok(());
    }
    for p in entries.ok_or_else(|| invalid("missing pin assignments"))? {
        let pin_name = key(p);
        let from = field(p, &["before", "before_dbu", "from_dbu", "from", "old_dbu"])
            .or_else(|| before.get(&pin_name).copied())
            .or_else(|| v["before"].get(&pin_name));
        let to = field(p, &["after", "after_dbu", "to_dbu", "to", "new_dbu"])
            .or_else(|| v["after"].get(&pin_name))
            .unwrap_or(p);
        let from_dbu = from
            .and_then(coord)
            .ok_or_else(|| invalid("missing pin origin"))?;
        let to_dbu = coord(to).ok_or_else(|| invalid("missing pin destination"))?;
        let macro_name =
            |p: &Value| name(p, &["macro_name", "macro", "instance", "master"]).to_owned();
        let mut owner = macro_name(p);
        if owner.is_empty() {
            owner = macro_name(&v);
        }
        let delta = |p: &Value| {
            field(p, &["delta_hpwl_dbu", "hpwl_delta_dbu"])
                .and_then(Value::as_i64)
                .or_else(|| {
                    Some(
                        p["hpwl_after_dbu"]
                            .as_i64()?
                            .saturating_sub(p["hpwl_before_dbu"].as_i64()?),
                    )
                })
        };
        arrows.push(PinMigrationArrow {
            macro_name: owner,
            pin_name,
            from_dbu,
            to_dbu,
            delta_hpwl_dbu: delta(p).or_else(|| delta(&v)).unwrap_or_default(),
            is_analog: p["is_analog"] == true
                || name(p, &["use", "class"]).eq_ignore_ascii_case("analog"),
        });
    }
    scene.overlays.pin_migrations = arrows;
    Ok(())
}

pub fn attach_antenna_report_json(scene: &mut RoadScene, path: &Path) -> Result<(), RenderError> {
    let report = report(path)?;
    // The native closure command publishes only before/after counts.
    // Never invent a physical location when the report has none.
    if let Some(count) = report["violations_after"].as_u64()
        && !report["violations"].is_array()
        && !report["checks"].is_array()
    {
        scene.qor.antenna_violations = count as usize;
        scene
            .overlays
            .diagnostics
            .retain(|d| !d.id.starts_with("antenna:"));
        return Ok(());
    }
    let v = [
        &report,
        &report["after"],
        &report["final"],
        &report["check"],
    ]
    .into_iter()
    .find(|v| array(v, &["violations", "checks"]).is_some())
    .ok_or_else(|| invalid("missing antenna violations"))?;
    let mut markers = Vec::new();
    for row in array(v, &["violations", "checks"]).unwrap_or_default() {
        if row["violated"] == false {
            continue;
        }
        let net = name(row, &["net", "net_name"]);
        let layer = name(row, &["layer"]);
        let pin = row["pin"]
            .as_str()
            .or_else(|| row["gates"].get(0)?.as_str())
            .unwrap_or_default();
        let cell = scene.find_cell_by_name(instance(pin));
        let rect = bounds(&row["bbox_dbu"])
            .or_else(|| cell.map(|c| c.rect))
            .or_else(|| scene.find_net_by_name(net)?.bbox)
            .or_else(|| {
                scene
                    .io_pins
                    .iter()
                    .find(|p| p.name == pin && p.direction != PinDirection::Unknown)
                    .map(|p| p.rect)
            })
            .unwrap_or(scene.core_area);
        let ratio = number(row, &["ratio"]).ok_or_else(|| invalid("missing antenna ratio"))?;
        let limit = number(row, &["effective_limit", "limit"])
            .ok_or_else(|| invalid("missing antenna limit"))?;
        markers.push(DiagnosticMarker {
            id: format!("antenna:{}", markers.len()),
            category: "antenna".into(),
            severity: DiagnosticSeverity::Error,
            label: format!("{net} · {layer} · {ratio:.2} / {limit:.2}"),
            rect,
            net: Some(net.into()),
            instance: cell.map(|c| c.name.clone()),
            value: Some(ratio),
        });
    }
    scene.qor.antenna_violations = v["violations"]
        .as_u64()
        .map_or(markers.len(), |n| n as usize);
    scene
        .overlays
        .diagnostics
        .retain(|d| !d.id.starts_with("antenna:"));
    scene.overlays.diagnostics.extend(markers);
    Ok(())
}
