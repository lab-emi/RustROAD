// SPDX-License-Identifier: Apache-2.0
//! Slow-corner slack feedback for the fixed-port global placement solve.
use crate::model::Model;
use crate::rc::{RcTable, WireModel};
use crate::session::Timing;
use crate::{Error, ResizerLimits, Result, read_libraries, read_sdc};
use rusteda_core::netlist::NetId;
use rusteda_formats::sdc::CmdKind;
use rustroad_workspace::pdk::PhysicalBundle;
use ruststa::engine::incr::SessionNodeKey;
use ruststa::engine::types::An;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct Sample {
    timing: Timing,
    nets: Vec<Option<NetId>>,
    rates: WireModel,
    rc: RcTable,
    period: f64,
}

fn boost(slack: f64, period: f64, alpha: u32) -> u32 {
    if !slack.is_finite() {
        return 1000;
    }
    // A soft knee keeps the many paths with a full period of positive
    // headroom neutral. Bound the pull even on overloaded pre-CTS drivers.
    let criticality = (0.25 - slack / period).clamp(0., 1.);
    1000 + (f64::from(alpha) * criticality.powi(2)).round() as u32
}

impl Sample {
    fn weights(&self, alpha: u32) -> Result<Vec<u32>> {
        let v = self.timing.view();
        self.nets
            .iter()
            .map(|&id| {
                let Some(net) = id.filter(|n| !v.clocks.contains(n)) else {
                    return Ok(1000);
                };
                let slack =
                    v.nl.net(net)?
                        .pins
                        .iter()
                        .filter_map(|&p| v.ids.get(&SessionNodeKey::Pin(p)))
                        .flat_map(|node| v.backward[0].pin_slack[node.index()].iter())
                        .map(|pair| pair[An::Late.index()])
                        .filter(|s| s.is_finite())
                        .fold(f64::INFINITY, f64::min);
                Ok(boost(slack, self.period, alpha))
            })
            .collect()
    }
}

/// Hold a single STA session for both samples. No timing data crosses
/// the workspace boundary except the ordered spans and integer weights.
pub fn feedback(
    sdc: &Path,
    libs: &[PathBuf],
    profile: &Path,
    alpha: u32,
) -> Result<Box<rustroad_workspace::physical::PlacementTiming<'static>>> {
    if alpha > 4000 {
        return Err(Error::Invalid("placement alpha exceeds 4000 milli".into()));
    }
    let constraints = read_sdc(sdc)?;
    let period = constraints
        .cmds
        .iter()
        .filter_map(|cmd| match &cmd.kind {
            CmdKind::CreateClock { period, .. } if period.is_finite() && *period > 0. => {
                Some(*period)
            }
            _ => None,
        })
        .reduce(f64::min)
        .ok_or_else(|| Error::Invalid("placement needs a positive clock period".into()))?;
    let libraries = read_libraries(&BTreeMap::from([("ss".into(), libs.to_vec())]))?;
    let mut inputs = Some((libraries, constraints));
    let profile = profile.to_owned();
    let mut sample: Option<Sample> = None;
    Ok(Box::new(
        move |bundle: &PhysicalBundle, order: &[usize], spans: &[[i64; 2]]| {
            let mut evaluate = || -> Result<Vec<u32>> {
                if let Some((libraries, constraints)) = inputs.take() {
                    let masters = bundle
                        .connectivity
                        .masters
                        .iter()
                        .map(|m| (m.name.clone(), m.clone()))
                        .collect();
                    let (model, nl) = Model::from_bundle(bundle, masters)?;
                    let nets: Vec<_> = order.iter().map(|&i| model.initial_nets[i]).collect();
                    let rates =
                        WireModel::new(bundle, Some(&profile), None, &BTreeMap::new(), None)?;
                    let mut rc = RcTable::placement(&model, &nl, &rates, &nets)?;
                    rc.set_spans(&rates, &nets, spans);
                    let timing = Timing::new_with_device(
                        nl,
                        libraries,
                        constraints,
                        &mut rc,
                        &ResizerLimits::default(),
                        rusteda_compute::device::DeviceChoice::Cpu,
                        true,
                    )?;
                    sample = Some(Sample {
                        timing,
                        nets,
                        rates,
                        rc,
                        period,
                    });
                } else if let Some(s) = &mut sample {
                    s.rc.set_spans(&s.rates, &s.nets, spans);
                    s.timing.update_wires(&mut s.rc)?;
                }
                sample
                    .as_ref()
                    .ok_or_else(|| Error::Invalid("missing placement session".into()))?
                    .weights(alpha)
            };
            evaluate().map_err(|e| rustroad_core::Error::Invalid(format!("placement timing: {e}")))
        },
    ))
}

#[test]
fn bounded_and_monotone() {
    let slacks = [f64::INFINITY, 5., 1., 0.4, 0., -1., -5., -100.];
    let w = slacks.map(|s| boost(s, 4., 2000));
    assert_eq!(w[0], 1000);
    assert_eq!(w[2], 1000);
    assert!(w[3] < w[4] && w[4] < w[5]);
    assert!(w.windows(2).all(|p| p[0] <= p[1]));
    assert_eq!(w[7], 3000);
    assert_eq!(boost(f64::NAN, 1., 2000), 1000);
}
