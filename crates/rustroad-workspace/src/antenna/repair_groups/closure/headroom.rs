// SPDX-License-Identifier: Apache-2.0
//! Bound reroute load and fanout, and honor revision-bound electrical margins.
use super::fail;
use crate::antenna::{AntennaPdk, Prepared, charge_work};
use crate::pdk::{PhysicalBundle, read_input};
use crate::{Error, Result};
use rustroad_core::routing::{Routes, wire_rect};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

const DIODE_ESCAPE_CAP_PF: f64 = 0.002;
const CAP_MARGIN_FRACTION: f64 = 0.035;
const TRANSITION_MARGIN_NS: f64 = 0.030;
const FALLBACK_FANOUT: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadroomFile {
    schema: String,
    source_sha256: String,
    nets: BTreeMap<String, Margin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Margin {
    capacitance_slack_pf: f64,
    capacitance_limit_pf: f64,
    transition_slack_ns: f64,
    fanout_slack: f64,
}

#[derive(Clone, Copy, Default)]
struct Load {
    cap_pf: f64,
    wire_ohm: f64,
    sinks: usize,
}

struct Rate {
    area: f64,
    edge: f64,
    sheet: f64,
    cut: f64,
}

fn rate(value: Option<&str>, fallback: f64) -> Result<f64> {
    value.map_or(Ok(fallback), |value| {
        value
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| fail("ANTENNA_DRV", format!("invalid LEF RC coefficient {value}")))
    })
}

pub(super) struct Headroom {
    baseline: BTreeMap<String, Load>,
    margins: Option<HeadroomFile>,
    rates: Vec<Rate>,
    fallback_fanout: usize,
}

impl Headroom {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        prep: &Prepared,
        bundle: &PhysicalBundle,
        routes: &Routes,
        pdk: Option<AntennaPdk>,
        bindings: Option<&Path>,
        source: &str,
        work: &mut usize,
        work_cap: usize,
    ) -> Result<Self> {
        let fallback_fanout = match pdk {
            // Both qualified diode input pins inherit default_fanout_load=1.
            // SKY130 has no Liberty maximum, so use the flow SDC ceiling.
            Some(AntennaPdk::Ihp) => 8,
            Some(AntennaPdk::Sky130) => 16,
            _ => FALLBACK_FANOUT,
        };
        let rates = prep
            .input
            .layers
            .iter()
            .map(|layer| {
                let rc = prep.layer_rc.get(&layer.name);
                Ok(Rate {
                    area: rate(rc.and_then(|r| r.area_pf_per_um2.as_deref()), 0.00015)?,
                    edge: rate(rc.and_then(|r| r.edge_pf_per_um.as_deref()), 0.0001)?,
                    sheet: rate(rc.and_then(|r| r.sheet_ohm.as_deref()), 1.0)?,
                    cut: rate(rc.and_then(|r| r.cut_ohm.as_deref()), 10.0)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let margins = bindings
            .map(|path| {
                let (text, _) = read_input(path, 8 << 20, "antenna_drv_headroom")?;
                let data: HeadroomFile =
                    serde_json::from_str(&text).map_err(|error| fail("ANTENNA_DRV", error))?;
                if data.schema != "rustroad.antenna-drv-headroom.v1" || data.source_sha256 != source
                {
                    return Err(fail(
                        "STALE_REPORT",
                        "DRV headroom does not bind to the base antenna source",
                    ));
                }
                if data.nets.len() > bundle.connectivity.nets.len()
                    || data.nets.values().any(|m| {
                        m.capacitance_limit_pf <= 0.0
                            || [
                                m.capacitance_slack_pf,
                                m.capacitance_limit_pf,
                                m.transition_slack_ns,
                                m.fanout_slack,
                            ]
                            .iter()
                            .any(|v| !v.is_finite())
                    })
                {
                    return Err(fail("ANTENNA_DRV", "invalid headroom limits"));
                }
                Ok::<_, Error>(data)
            })
            .transpose()?;
        let baseline = measure(prep, bundle, routes, &rates, work, work_cap)?;
        if margins
            .as_ref()
            .is_some_and(|m| m.nets.keys().any(|net| !baseline.contains_key(net)))
        {
            return Err(fail("ANTENNA_DRV", "headroom names an unknown routed net"));
        }
        Ok(Self {
            baseline,
            margins,
            rates,
            fallback_fanout,
        })
    }

    pub(super) fn max_sinks_for(&self, name: &str) -> usize {
        let Some(base) = self.baseline.get(name) else {
            return 0;
        };
        let mut limit = self.fallback_fanout;
        if let Some(m) = self.margins.as_ref().and_then(|r| r.nets.get(name)) {
            if m.fanout_slack < 1.0
                || m.capacitance_slack_pf
                    < DIODE_ESCAPE_CAP_PF + CAP_MARGIN_FRACTION * m.capacitance_limit_pf
                || m.transition_slack_ns < TRANSITION_MARGIN_NS
            {
                return 0;
            }
            limit = limit.min(
                base.sinks
                    .saturating_add(m.fanout_slack.floor().max(0.0) as usize),
            );
        }
        limit
    }

    pub(super) fn allows_diode(&self, name: &str) -> bool {
        self.baseline
            .get(name)
            .is_some_and(|net| self.fits_diode(name, net.sinks, 0))
    }

    pub(super) fn fits_diode(&self, name: &str, existing: usize, pending: usize) -> bool {
        existing.saturating_add(pending) < self.max_sinks_for(name)
    }

    pub(super) fn accepts(
        &self,
        prep: &Prepared,
        bundle: &PhysicalBundle,
        routes: &Routes,
        work: &mut usize,
        work_cap: usize,
    ) -> Result<bool> {
        Ok(self
            .rejected_nets(prep, bundle, routes, work, work_cap)?
            .is_empty())
    }

    pub(super) fn rejected_nets(
        &self,
        prep: &Prepared,
        bundle: &PhysicalBundle,
        routes: &Routes,
        work: &mut usize,
        work_cap: usize,
    ) -> Result<Vec<String>> {
        let after = measure(prep, bundle, routes, &self.rates, work, work_cap)?;
        if after.len() != self.baseline.len() {
            return Err(fail(
                "ANTENNA_DRV",
                "route changed the routed-net inventory",
            ));
        }
        let mut rejected = Vec::new();
        for (name, b) in &after {
            let Some(a) = self.baseline.get(name) else {
                return Err(fail(
                    "ANTENNA_DRV",
                    format!("route changed net identity {name}"),
                ));
            };
            let fanout = b.sinks.saturating_sub(a.sinks);
            let cap = (b.cap_pf - a.cap_pf + fanout as f64 * DIODE_ESCAPE_CAP_PF).max(0.0);
            let r = (b.wire_ohm - a.wire_ohm).max(0.0);
            let slew = 2.2
                * (r * (b.cap_pf + fanout as f64 * DIODE_ESCAPE_CAP_PF) + b.wire_ohm * cap)
                / 1000.0;
            if fanout > 0 && b.sinks > self.fallback_fanout {
                rejected.push(name.clone());
                continue;
            }
            if let Some(m) = self
                .margins
                .as_ref()
                .and_then(|report| report.nets.get(name))
            {
                if (fanout > 0 && fanout as f64 > m.fanout_slack)
                    || (cap > 0.0
                        && cap + CAP_MARGIN_FRACTION * m.capacitance_limit_pf
                            > m.capacitance_slack_pf)
                    || (slew > 0.0 && slew + TRANSITION_MARGIN_NS > m.transition_slack_ns)
                {
                    rejected.push(name.clone());
                }
            } else if cap > 0.030 + 0.20 * a.cap_pf || slew > 0.250 {
                rejected.push(name.clone());
            }
        }
        Ok(rejected)
    }
}

fn measure(
    prep: &Prepared,
    bundle: &PhysicalBundle,
    routes: &Routes,
    rates: &[Rate],
    work: &mut usize,
    cap: usize,
) -> Result<BTreeMap<String, Load>> {
    let mut loads = vec![Load::default(); bundle.connectivity.nets.len()];
    let dbu = f64::from(prep.dbu);
    charge_work(
        work,
        prep.input.terminals.len() + routes.wires.len() + routes.vias.len() + routes.patches.len(),
        cap,
    )?;
    for t in prep.input.terminals.iter().filter(|t| !t.driver) {
        if let Some(net) = loads.get_mut(t.net as usize) {
            net.sinks += 1;
        }
    }
    for w in &routes.wires {
        let Some(net) = loads.get_mut(w.net as usize) else {
            continue;
        };
        let layer = w.layer as usize;
        let width = prep.input.layers[layer].width;
        let rect = wire_rect(w, width)?;
        let x = (rect.ux - rect.lx) as f64 / dbu;
        let y = (rect.uy - rect.ly) as f64 / dbu;
        net.cap_pf += rates[layer].area * x * y + 2.0 * rates[layer].edge * (x + y);
        net.wire_ohm += rates[layer].sheet
            * (w.start[0].abs_diff(w.end[0]) + w.start[1].abs_diff(w.end[1])) as f64
            / width as f64;
    }
    for v in &routes.vias {
        let Some(net) = loads.get_mut(v.net as usize) else {
            continue;
        };
        let via = &prep.input.vias[v.kind as usize];
        charge_work(work, via.shapes.len(), cap)?;
        for s in &via.shapes {
            if prep.input.layers[s.layer as usize].vertical.is_none() {
                net.wire_ohm += rates[s.layer as usize].cut;
            } else {
                let x = (s.rect.ux - s.rect.lx) as f64 / dbu;
                let y = (s.rect.uy - s.rect.ly) as f64 / dbu;
                net.cap_pf += rates[s.layer as usize].area * x * y
                    + 2.0 * rates[s.layer as usize].edge * (x + y);
            }
        }
    }
    for p in &routes.patches {
        let Some(net) = loads.get_mut(p.net as usize) else {
            continue;
        };
        let x = (p.rect.ux - p.rect.lx) as f64 / dbu;
        let y = (p.rect.uy - p.rect.ly) as f64 / dbu;
        net.cap_pf +=
            rates[p.layer as usize].area * x * y + 2.0 * rates[p.layer as usize].edge * (x + y);
    }
    Ok(routes
        .nets
        .iter()
        .filter_map(|&id| {
            loads
                .get(id as usize)
                .map(|load| (bundle.connectivity.nets[id as usize].name.clone(), *load))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diode_load_counts_previous_rounds_and_pending_siblings() {
        for limit in [8, 16] {
            let guard = Headroom {
                baseline: BTreeMap::from([(
                    "n".into(),
                    Load {
                        sinks: limit - 1,
                        ..Default::default()
                    },
                )]),
                margins: None,
                rates: vec![],
                fallback_fanout: limit,
            };
            assert!(guard.allows_diode("n"));
            assert!(!guard.fits_diode("n", limit - 1, 1));
            assert!(!guard.fits_diode("n", limit, 0));
            assert!(!guard.fits_diode("unknown", 0, 0));
        }
    }
}
