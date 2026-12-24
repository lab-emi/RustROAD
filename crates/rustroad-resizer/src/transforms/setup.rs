// SPDX-License-Identifier: Apache-2.0
//! Critical path setup repair.
use super::*;
impl Planner<'_> {
    pub(super) fn setup(&self) -> Vec<Proposal> {
        let mut out = Vec::new();
        let mut drivers = BTreeSet::new();
        let mut swapped = BTreeSet::new();
        for (corner, key, _) in self.ranked(false) {
            let c = &self.view.corners[corner];
            let Some(rec) = c.endpoint(self.nodes[&key]).and_then(|r| r.setup.as_ref()) else {
                continue;
            };
            let path = self.timing_path(corner, rec);
            for (i, &node) in path.iter().enumerate() {
                let SessionNodeKey::Pin(pin) = self.view.keys[node.index()] else {
                    continue;
                };
                let info = pin_info(self.view.nl, pin);
                let Some(net) = self
                    .net_of(SessionNodeKey::Pin(pin))
                    .filter(|&n| self.data_net(n))
                else {
                    continue;
                };
                if info.direction == PinDir::Output && drivers.insert(pin) {
                    out.extend(self.upsizes(pin, Target::Setup));
                    let prev = i.checked_sub(1).map(|k| self.view.keys[path[k].index()]);
                    self.setup_split(pin, net, prev, &mut out);
                } else if info.direction == PinDir::Input && swapped.insert(pin) {
                    self.swap(pin, &mut out);
                }
                if out.len() >= self.limits.max_candidates_per_pass {
                    return out;
                }
            }
        }
        out
    }

    fn swap(&self, pin: PinId, out: &mut Vec<Proposal>) {
        let info = pin_info(self.view.nl, pin);
        let Some((family, _)) = self.families.family(info.cell).filter(|(f, _)| {
            self.editable(info.instance) && allowed_cell(info.cell, f.kind, Target::Setup)
        }) else {
            return;
        };
        let Some(group) = family
            .symmetric_inputs
            .iter()
            .find(|g| g.iter().any(|p| p == info.pin))
        else {
            return;
        };
        let id = self.view.nl.pin(pin).unwrap().inst;
        for other in group.iter().filter(|p| p.as_str() != info.pin) {
            let Ok(pb) = self.view.nl.find_pin(id, other.as_str()) else {
                continue;
            };
            let n = self.net_of(SessionNodeKey::Pin(pb));
            if n.is_none_or(|n| !self.data_net(n)) || n == self.net_of(SessionNodeKey::Pin(pin)) {
                continue;
            }
            out.push(Proposal {
                edit: Edit::SwapPins {
                    instance: info.instance.to_owned(),
                    pin_a: info.pin.to_owned(),
                    pin_b: other.clone(),
                },
                place: None,
                kind: Kind::Swap,
                target: Target::Setup,
            });
        }
    }

    fn setup_split(
        &self,
        driver: PinId,
        net: NetId,
        path_sink: Option<SessionNodeKey>,
        out: &mut Vec<Proposal>,
    ) {
        if !self.allow_new_cell {
            return;
        }
        let mut sinks = self.sinks(net);
        spatial_sort(&mut sinks);
        let Some(at) = self.driver_location(net) else {
            return;
        };
        if sinks.len() >= 4
            && distance(sinks[0].at, sinks[sinks.len() - 1].at) >= self.long_wire_dbu / 4
        {
            let info = pin_info(self.view.nl, driver);
            if self.editable(info.instance)
                && self.families.family(info.cell).is_some_and(|(f, _)| {
                    !f.sequential
                        && f.outputs == 1
                        && allowed_cell(info.cell, f.kind, Target::Setup)
                })
                && self
                    .view
                    .nl
                    .find_instance(info.instance)
                    .and_then(|id| self.view.nl.instance(id).ok())
                    .is_some_and(|inst| {
                        inst.connected.iter().all(|&pin| {
                            self.net_of(SessionNodeKey::Pin(pin))
                                .is_none_or(|net| self.data_net(net))
                        })
                    })
            {
                let [split, _] = spatial_halves(&sinks, Some(at));
                self.clone_group(info.instance, info.cell, split, out);
                if let Some(SessionNodeKey::Pin(critical)) = path_sink
                    && let Some(critical) = sinks.iter().find(|s| s.pin == critical)
                {
                    self.clone_group(
                        info.instance,
                        info.cell,
                        std::slice::from_ref(critical),
                        out,
                    );
                }
            }
        }
        let best_sink = match path_sink {
            Some(SessionNodeKey::Pin(pin)) => sinks.iter().find(|s| s.pin == pin),
            _ => sinks.iter().min_by_key(|s| {
                let p = pin_info(self.view.nl, s.pin);
                (std::cmp::Reverse(distance(at, s.at)), p.instance, p.pin)
            }),
        };
        if let Some(s) = best_sink
            && distance(at, s.at) >= self.long_wire_dbu
        {
            self.buffers(net, std::slice::from_ref(s), Target::Setup, out);
            if sinks.len() > 2 {
                let [group, _] = spatial_halves(&sinks, Some(at));
                self.buffers(net, group, Target::Setup, out);
            }
        }
    }

    fn clone_group(
        &self,
        instance: &str,
        master: &str,
        group: &[PlacedSink],
        out: &mut Vec<Proposal>,
    ) {
        let (clone, net) = &self.generated;
        out.push(Proposal {
            edit: Edit::Clone {
                instance: instance.to_owned(),
                new_instance: clone.clone(),
                new_net: net.clone(),
                sinks: self.sink_pins(group),
            },
            place: Some(PlaceAt {
                instance: clone.clone(),
                master: master.to_owned(),
                anchor: cell_origin(center(group), &self.model.masters[master]),
            }),
            kind: Kind::Clone,
            target: Target::Setup,
        });
    }
}
