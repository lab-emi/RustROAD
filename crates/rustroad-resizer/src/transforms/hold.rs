// SPDX-License-Identifier: Apache-2.0
//! Hold repair with delay-matched buffers.
use super::*;
impl Planner<'_> {
    pub(super) fn hold(&self) -> Vec<Proposal> {
        self.hold_choices(None, self.limits.max_candidates_per_pass)
    }

    pub(super) fn hold_batch(
        &self,
        sequence: &mut usize,
        remaining: usize,
    ) -> Option<ProposalBatch> {
        let budget = remaining.min(self.limits.max_candidates_per_pass);
        if budget < 2 {
            return None;
        }
        let proposals = self.hold_choices(Some(sequence), budget);
        (proposals.len() > 1).then(|| ProposalBatch {
            target: proposals[0].target,
            proposals,
        })
    }

    fn hold_choices(&self, mut sequence: Option<&mut usize>, budget: usize) -> Vec<Proposal> {
        let mut out = Vec::new();
        if !self.allow_new_cell || budget == 0 {
            return out;
        }
        let mut nets = rustc_hash::FxHashSet::default();
        let mut names = rustc_hash::FxHashSet::default();
        // The global ranking includes removal on async control pins.
        // Consume each endpoint once at its worst corner so that a fast
        // removal path cannot be masked by a less restrictive hold check.
        for (_, key, slack) in self.ranked(true) {
            let Some(n) = self.net_of(key).filter(|&n| self.data_net(n)) else {
                continue;
            };
            let Some((sink, at)) = (match key {
                SessionNodeKey::Pin(p) => {
                    let info = pin_info(self.view.nl, p);
                    (info.direction == PinDir::Input
                        && self.model.can_rewire(p)
                        && !self.model.protected_cells.contains(info.instance))
                    .then(|| {
                        (
                            Sink::Pin {
                                instance: info.instance.to_owned(),
                                pin: info.pin.to_owned(),
                            },
                            self.location(key),
                        )
                    })
                }
                SessionNodeKey::PortBit(bit) => self
                    .model
                    .ports
                    .get(&n)
                    .filter(|ports| ports.len() == 1)
                    .and_then(|ports| {
                        ports
                            .iter()
                            .find(|p| p.bit == bit && p.direction == PortDir::Output)
                    })
                    .map(|p| {
                        (
                            Sink::Port {
                                port: self.view.nl.net_label(n),
                            },
                            p.at,
                        )
                    }),
            }) else {
                continue;
            };
            let Some(at) = at.or_else(|| self.driver_location(n)) else {
                continue;
            };
            let target = Target::Hold(key);
            let variants = self.buffer_variants(target, self.limits.hold_margin_ns - slack);
            if variants.is_empty() {
                continue;
            }
            // The ranking has one entry per endpoint. In a batch, also
            // split a net at most once to keep sink rewrites independent.
            let fresh;
            let (generated, count) = if let Some(seq) = sequence.as_deref_mut() {
                if !nets.insert(n) {
                    continue;
                }
                if names.is_empty() {
                    names.extend(self.view.nl.nets().filter_map(|(_, net)| {
                        net.name.map(|s| self.view.nl.resolve(s).to_owned())
                    }));
                }
                fresh = self.fresh_name_pair(&mut names, seq);
                (&fresh, 1)
            } else {
                (&self.generated, budget - out.len())
            };
            for variant in variants.into_iter().take(count) {
                out.push(self.named_buffer(
                    n,
                    vec![sink.clone()],
                    cell_origin(at, &self.model.masters[&variant.name]),
                    variant,
                    target,
                    generated,
                ));
            }
            if out.len() >= budget {
                break;
            }
        }
        out
    }
}

/// Preserve each live setup, electrical and non-target hold constraint.
/// Positive slack above the requested reserve is available for repair.
pub(super) fn improves(
    before: &Checks,
    after: &Checks,
    pins: impl Iterator<Item = SessionNodeKey>,
    margin: f64,
) -> bool {
    if before.corners.len() != after.corners.len()
        || before
            .corners
            .iter()
            .zip(&after.corners)
            .any(|(a, b)| a.corner != b.corner)
        || after
            .drvs
            .iter()
            .any(|(key, &slack)| slack + EPSILON < before.drvs.get(key).copied().unwrap_or(0.0))
        || after.setup.iter().any(|(key, &slack)| {
            slack + EPSILON < before.setup.get(key).copied().unwrap_or(0.0).min(0.0)
        })
    {
        return false;
    }
    let mut worst: FxHashMap<_, _> = pins.map(|k| (k, (f64::INFINITY, f64::INFINITY))).collect();
    for (key, &old) in &before.hold {
        let Some(&new) = after.hold.get(key) else {
            return false;
        };
        if let Some((a, b)) = worst.get_mut(&key.1) {
            *a = a.min(old);
            *b = b.min(new);
        } else if new + EPSILON < old.min(margin) {
            return false;
        }
    }
    !worst.is_empty() && worst.values().all(|&(a, b)| a < margin && b > a + EPSILON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_hold_target_must_improve_without_spending_other_reserves() {
        let [a, b, sibling] = [1, 2, 3].map(SessionNodeKey::PortBit);
        let sample = |sa, sb, sc| Checks {
            hold: FxHashMap::from_iter([((0, a), sa), ((0, b), sb), ((0, sibling), sc)]),
            ..Default::default()
        };
        let before = sample(0.01, 0.02, 0.04);
        let ok = |after: &Checks| improves(&before, after, [a, b].into_iter(), 0.05);
        assert!(ok(&sample(0.07, 0.06, 0.04)));
        // A better global minimum must not hide a stalled or missing target.
        assert!(!ok(&sample(0.07, 0.02, 0.04)));
        assert!(!ok(&sample(0.07, 0.06, 0.03)));
        let mut after = sample(0.07, 0.06, 0.04);
        after.setup.insert((0, b), -0.01);
        assert!(!ok(&after));
        after.setup.clear();
        after.drvs.insert((0, b, LimitKind::MaxTransition), -0.01);
        assert!(!ok(&after));
        after.drvs.clear();
        after.hold.remove(&(0, b));
        assert!(!ok(&after));
    }
}
