// SPDX-License-Identifier: Apache-2.0
//! Fixed-port global placement samples live bounding boxes once per threshold.
//! The caller owns the timing graph and maps canonical nets to timing handles.
use super::{ElectrostaticReport, Failure, Meter, Model, PinRef};
use sha2::{Digest, Sha256};

/// Horizontal and vertical pin spans in DBU, in PlaceProblem net order.
/// Return absolute weights in milli-units, in that same order.
pub type TimingFeedback<'a> = dyn FnMut(&[[i64; 2]]) -> crate::Result<Vec<u32>> + 'a;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TimingUpdate {
    pub threshold_milli: u32,
    pub iteration: usize,
    pub boosted: usize,
    pub max_weight: u32,
    pub weights_sha256: String,
}

fn due(completed: usize, overflow: f64) -> Option<u32> {
    [250, 120]
        .get(completed)
        .copied()
        .filter(|&t| overflow <= f64::from(t) / 1000.)
}

pub(super) struct Feedback<'a, 'b> {
    pub callback: Option<&'a mut TimingFeedback<'b>>,
    pub error: Option<crate::Error>,
}

impl Feedback<'_, '_> {
    pub fn update(
        &mut self,
        model: &mut Model<'_>,
        positions: &[[f64; 2]],
        overflow: f64,
        meter: &mut Meter<'_>,
        report: &mut ElectrostaticReport,
    ) -> Result<bool, Failure> {
        let Some(callback) = &mut self.callback else {
            return Ok(false);
        };
        let mut changed = false;
        while let Some(threshold_milli) = due(report.timing_updates.len(), overflow) {
            meter.pins(model.total_pins as u64)?;
            meter.work((model.real + model.problem.nets.len()) as u64)?;
            let spans = model
                .problem
                .nets
                .iter()
                .enumerate()
                .map(|(k, net)| {
                    let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
                    for j in 0..net.len() {
                        let at = model.pin(k, j, positions)?;
                        for d in 0..2 {
                            lo[d] = lo[d].min(at[d]);
                            hi[d] = hi[d].max(at[d]);
                        }
                    }
                    Ok(std::array::from_fn(|d| {
                        ((hi[d] - lo[d]).max(0.) * model.domain.scale as f64).round() as i64
                    }))
                })
                .collect::<Result<Vec<_>, Failure>>()?;
            let weights = callback(&spans)
                .and_then(|w| {
                    if w.len() != spans.len()
                        || w.iter()
                            .any(|&v| !(1..=super::super::MAX_NET_WEIGHT).contains(&v))
                    {
                        return Err(crate::Error::Invalid(
                            "invalid timing feedback weights".into(),
                        ));
                    }
                    Ok(w)
                })
                .map_err(|error| {
                    self.error = Some(error);
                    Failure::Numerical("timing_feedback")
                })?;
            let mut digest = Sha256::new();
            for w in &weights {
                digest.update(w.to_le_bytes());
            }
            report.timing_updates.push(TimingUpdate {
                iteration: meter.counts.iterations,
                threshold_milli,
                boosted: weights.iter().filter(|&&w| w > 1000).count(),
                max_weight: weights.iter().copied().max().unwrap_or(1000),
                weights_sha256: format!("{:x}", digest.finalize()),
            });
            if weights
                .iter()
                .enumerate()
                .any(|(k, &w)| w != model.weight(k))
            {
                model.weights = weights;
                model.degree[..model.real].fill(0.);
                for (k, net) in model.problem.nets.iter().enumerate() {
                    if !(2..=model.max_net_pins).contains(&net.len()) {
                        continue;
                    }
                    let weight = f64::from(model.weight(k)) / 1000.;
                    for pin in net {
                        if let PinRef::Cell(c) = *pin {
                            model.degree[c as usize] += weight;
                        }
                    }
                }
                changed = true;
            }
        }
        Ok(changed)
    }
}

#[test]
fn thresholds_are_inclusive_one_shot_and_allow_crossing_both() {
    let mut updates = Vec::new();
    for x in [0.26, 0.25, 0.24, 0.27, 0.121, 0.12, 0.11] {
        while let Some(t) = due(updates.len(), x) {
            updates.push((x, t));
        }
    }
    assert_eq!(updates, [(0.25, 250), (0.12, 120)]);
    assert_eq!(due(0, 0.10), Some(250));
    assert_eq!(due(1, 0.10), Some(120));
}
