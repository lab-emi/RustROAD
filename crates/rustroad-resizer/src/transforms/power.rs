// SPDX-License-Identifier: Apache-2.0
//! Minimize annotated input switching load on noncritical data paths.
//! Missing annotations never imply zero activity.
use super::*;

fn saving(ra: u64, ca: f64, rb: u64, cb: f64) -> Option<f64> {
    let gain = (ra as f64 - rb as f64) * (ca - cb);
    (ca > 0. && cb > 0. && gain.is_finite() && gain > 0.).then_some(gain)
}

impl Planner<'_> {
    pub(super) fn downsize_gain(&self, pins: &[PinId], cell: &str) -> f64 {
        if self.model.activity.is_empty() {
            return 0.;
        }
        let mut gain = 0.;
        for &pin in pins {
            let info = pin_info(self.view.nl, pin);
            if info.direction != PinDir::Input {
                continue;
            }
            if let Some(net) = self.net_of(SessionNodeKey::Pin(pin))
                && self.data_net(net)
                && let Some(&rate) = self.model.activity.get(&net)
            {
                let old = self.families.input(info.cell, info.pin).cap_pf;
                let new = self.families.input(cell, info.pin).cap_pf;
                if old > 0. && new > 0. {
                    gain += rate as f64 * (old - new);
                }
            }
        }
        gain
    }

    fn annotated_input(&self, pin: PinId) -> Option<(u64, f64)> {
        let key = SessionNodeKey::Pin(pin);
        let net = self.net_of(key)?;
        let rate = *self.model.activity.get(&net)?;
        if !self.model.can_rewire(pin) || !self.data_net(net) {
            return None;
        }
        let node = self.nodes.get(&key)?;
        let floor = self.limits.area_margin_ns.max(self.limits.setup_margin_ns);
        for corner in self.view.backward {
            let late = corner.pin_slack[node.index()]
                .iter()
                .map(|s| s[An::Late.index()])
                .filter(|s| s.is_finite())
                .reduce(f64::min)?;
            if late <= floor {
                return None;
            }
        }
        let info = pin_info(self.view.nl, pin);
        let input = self.families.input(info.cell, info.pin);
        (!input.asynchronous).then_some((rate, input.cap_pf))
    }

    pub(super) fn power_swaps(&self) -> Vec<Edit> {
        if self.model.activity.is_empty() {
            return vec![];
        }
        let nl = self.view.nl;
        let mut ranked = Vec::new();
        for (id, inst) in nl.instances() {
            let name = nl.resolve(inst.name);
            let cell = nl.resolve(nl.cell(inst.cell).unwrap().name);
            let Some((family, _)) = self.families.family(cell) else {
                continue;
            };
            if family.sequential || family.symmetric_inputs.is_empty() || !self.editable(name) {
                continue;
            }
            // One transposition per instance. Symmetry was proved across
            // all outputs and corners when the Liberty family was built.
            let mut best = None;
            for group in &family.symmetric_inputs {
                for (i, a) in group.iter().enumerate() {
                    let Some((ra, ca)) = nl
                        .find_pin(id, a.as_str())
                        .ok()
                        .and_then(|p| self.annotated_input(p))
                    else {
                        continue;
                    };
                    for b in &group[i + 1..] {
                        let Some((rb, cb)) = nl
                            .find_pin(id, b.as_str())
                            .ok()
                            .and_then(|p| self.annotated_input(p))
                        else {
                            continue;
                        };
                        if let Some(gain) = saving(ra, ca, rb, cb)
                            && best.is_none_or(|(g, _, _)| gain > g)
                        {
                            best = Some((gain, a, b));
                        }
                    }
                }
            }
            if let Some((gain, a, b)) = best {
                ranked.push((gain, name, a, b));
            }
        }
        ranked.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        ranked
            .into_iter()
            .take(self.limits.max_candidates_per_pass)
            .map(|(_, name, a, b)| Edit::SwapPins {
                instance: name.to_owned(),
                pin_a: a.clone(),
                pin_b: b.clone(),
            })
            .collect()
    }
}

pub(super) fn safe(before: &Checks, after: &Checks, limits: &ResizerLimits, fixed: bool) -> bool {
    after.hold.iter().all(|(key, &s)| {
        before
            .hold
            .get(key)
            .is_some_and(|old| s + EPSILON >= old.min(limits.hold_margin_ns))
    }) && after.setup.iter().all(|(key, &s)| {
        before.setup.get(key).is_some_and(|old| {
            s + EPSILON >= old.min(limits.setup_margin_ns.max(limits.area_margin_ns))
        })
    }) && accept_candidate(
        before,
        after,
        Target::Area,
        &[],
        limits,
        false,
        false,
        fixed,
        &area::Reserve::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_swap_cannot_spend_another_endpoints_hold_or_setup_reserve() {
        let limits = ResizerLimits {
            setup_margin_ns: 0.3,
            hold_margin_ns: 0.1,
            ..Default::default()
        };
        let sample = |setup, hold| Checks {
            setup: FxHashMap::from_iter([((0, SessionNodeKey::PortBit(1)), setup)]),
            hold: FxHashMap::from_iter([((0, SessionNodeKey::PortBit(1)), hold)]),
            ..Default::default()
        };
        let before = sample(0.6, 0.2);
        assert!(safe(&before, &sample(0.3, 0.1), &limits, true));
        assert!(!safe(&before, &sample(0.29, 0.1), &limits, true));
        assert!(!safe(&before, &sample(0.3, 0.09), &limits, true));
    }

    #[test]
    fn only_a_hotter_net_on_a_larger_input_benefits() {
        assert_eq!(saving(3, 0.5, 1, 0.25), Some(0.5));
        assert_eq!(saving(1, 0.25, 3, 0.5), Some(0.5));
        for (rate, cap) in [(1, 0.5), (4, 0.125), (4, 0.), (4, 0.25)] {
            assert!(saving(rate, cap, 1, 0.25).is_none());
        }
    }
}
