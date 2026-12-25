// SPDX-License-Identifier: Apache-2.0
//! Hold repair with delay-matched buffers.
use super::*;
impl Planner<'_> {
    pub(super) fn hold(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        if !self.allow_new_cell {
            return out;
        }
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
            for variant in self.buffer_variants(target, -slack + self.limits.hold_margin_ns) {
                out.push(self.named_buffer(
                    n,
                    vec![sink.clone()],
                    cell_origin(at, &self.model.masters[&variant.name]),
                    variant,
                    target,
                ));
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}
