// SPDX-License-Identifier: Apache-2.0
//! Recover surplus area after the final electrical pass.
use super::*;

impl Planner<'_> {
    pub(super) fn area_batches(&self, blocked: &BTreeSet<String>) -> Vec<ProposalBatch> {
        let mut candidates: Vec<(f64, f64, String, Proposal)> = Vec::new();
        for (_, i) in self.view.nl.instances() {
            let name = self.view.nl.resolve(i.name);
            if blocked.contains(name) || !self.editable(name) {
                continue;
            }
            let master = self
                .view
                .nl
                .resolve(self.view.nl.cell(i.cell).unwrap().name);
            let Some((family, rank)) = self.families.family(master) else {
                continue;
            };
            let before = &family.variants[rank];
            let mut outputs = i
                .connected
                .iter()
                .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Output)
                .peekable();
            let mut required_pf = 0_f64;
            let is_noncritical = outputs.peek().is_some()
                && outputs.all(|&p| {
                    let n = self.nodes[&SessionNodeKey::Pin(p)];
                    let Some(net) = self.net_of(SessionNodeKey::Pin(p)) else {
                        return false;
                    };
                    if !self.data_net(net) {
                        return false;
                    }
                    // Reserve wire headroom with the same distributed estimate
                    // used for drive sizing. Exclude unknown boundary loads.
                    if self.model.ports.contains_key(&net) {
                        return false;
                    }
                    let sinks = self.sinks(net);
                    if sinks.is_empty() || sinks.len() > self.default_max_fanout {
                        return false;
                    }
                    let Some(at) = self.driver_location(net) else {
                        return false;
                    };
                    let rate = self.wire_rate();
                    required_pf = required_pf.max(steiner::load_pf(at, &self.loads(&sinks), rate));
                    self.view.backward.iter().all(|s| {
                        s.pin_slack[n.index()]
                            .iter()
                            .map(|p| p[An::Late.index()])
                            .filter(|x| x.is_finite())
                            .reduce(f64::min)
                            .is_some_and(|slack| slack > self.limits.area_margin_ns)
                    })
                });
            if !is_noncritical {
                continue;
            }
            let best = family.variants[..rank]
                .iter()
                .filter(|v| {
                    v.max_cap
                        .is_none_or(|cap| cap * self.limits.slew_derate > required_pf)
                })
                .filter(|v| {
                    (v.area < before.area - EPSILON
                        && v.leakage
                            .zip(before.leakage)
                            .is_none_or(|(a, b)| a <= b + EPSILON))
                        || ((v.area - before.area).abs() <= EPSILON
                            && v.leakage
                                .zip(before.leakage)
                                .is_some_and(|(a, b)| a + EPSILON < b))
                })
                .min_by(|a, b| {
                    a.area
                        .total_cmp(&b.area)
                        .then_with(|| {
                            a.leakage
                                .unwrap_or(f64::INFINITY)
                                .total_cmp(&b.leakage.unwrap_or(f64::INFINITY))
                        })
                        .then(a.name.cmp(&b.name))
                });
            if let Some(v) = best
                && let Some(prop) = self.resize(name, v, Kind::Down, Target::Area)
            {
                let area_gain = (before.area - v.area).max(0.0);
                let leak_gain = before
                    .leakage
                    .zip(v.leakage)
                    .map_or(0.0, |(b, a)| (b - a).max(0.0));
                candidates.push((area_gain, leak_gain, name.to_owned(), prop));
            }
        }
        candidates.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.total_cmp(&a.1))
                .then(a.2.cmp(&b.2))
        });
        if candidates.is_empty() {
            return Vec::new();
        }
        let batch_size = 256.min(candidates.len());
        let proposals: Vec<Proposal> = candidates
            .into_iter()
            .take(batch_size)
            .map(|(_, _, _, p)| p)
            .collect();
        vec![ProposalBatch {
            proposals,
            target: Target::Area,
        }]
    }

    pub(super) fn area(&self) -> Vec<Proposal> {
        let mut cells: Vec<_> = self.view.nl.instances().collect();
        cells.sort_unstable_by_key(|(_, i)| self.view.nl.resolve(i.name));
        let mut out = Vec::new();
        for (_, i) in cells {
            let name = self.view.nl.resolve(i.name);
            if !self.editable(name) {
                continue;
            }
            let master = self
                .view
                .nl
                .resolve(self.view.nl.cell(i.cell).unwrap().name);
            let Some((family, rank)) = self.families.family(master) else {
                continue;
            };
            let before = &family.variants[rank];
            let mut outputs = i
                .connected
                .iter()
                .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Output)
                .peekable();
            let is_noncritical = outputs.peek().is_some()
                && outputs.all(|&p| {
                    let n = self.nodes[&SessionNodeKey::Pin(p)];
                    let Some(net) = self.net_of(SessionNodeKey::Pin(p)) else {
                        return false;
                    };
                    if !self.data_net(net) {
                        return false;
                    }
                    // Preserve drive strength on multi-load or long-span nets so
                    // post-route 3D coupled wire capacitance never triggers cap/slew DRVs.
                    let sinks = self.sinks(net);
                    if sinks.len() >= 5 {
                        return false;
                    }
                    if let Some(d_pos) = self.location(SessionNodeKey::Pin(p)) {
                        let (mut lx, mut ux, mut ly, mut uy) =
                            (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
                        for s in &sinks {
                            lx = lx.min(s.at[0]);
                            ux = ux.max(s.at[0]);
                            ly = ly.min(s.at[1]);
                            uy = uy.max(s.at[1]);
                        }
                        let span_dbu = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly));
                        let limit_dbu = self.long_wire_dbu / 2;
                        if span_dbu >= limit_dbu {
                            return false;
                        }
                    }
                    self.view.backward.iter().all(|s| {
                        s.pin_slack[n.index()]
                            .iter()
                            .map(|p| p[An::Late.index()])
                            .filter(|x| x.is_finite())
                            .reduce(f64::min)
                            .is_some_and(|slack| slack > self.limits.area_margin_ns)
                    })
                });
            if is_noncritical {
                for v in family.variants[..rank].iter().filter(|v| {
                    v.area < before.area
                        && v.leakage.zip(before.leakage).is_none_or(|(a, b)| a <= b)
                }) {
                    out.extend(self.resize(name, v, Kind::Down, Target::Area));
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}

// A resized register shares the clock and reset nets with many
// unrelated edits. Attribute an electrical veto to the driver of the
// offending net, never to the full input cone of a register.
pub(super) fn retry_area(
    mut batch: ProposalBatch,
    nl: &GateNetlist,
    violations: impl Iterator<Item = SessionNodeKey>,
    blocked: &mut BTreeSet<String>,
) -> Option<ProposalBatch> {
    for key in violations {
        let SessionNodeKey::Pin(pin) = key else {
            continue;
        };
        if let Some(Conn::Net(n)) = nl.pin(pin).ok()?.conn {
            for &p in &nl.net(n).ok()?.pins {
                let info = pin_info(nl, p);
                if info.direction == PinDir::Output {
                    blocked.insert(info.instance.to_owned());
                }
            }
        }
    }
    let old_len = batch.proposals.len();
    batch
        .proposals
        .retain(|p| !matches!(&p.edit,Edit::Resize{instance,..} if blocked.contains(instance)));
    (!batch.proposals.is_empty() && batch.proposals.len() < old_len).then_some(batch)
}
