// SPDX-License-Identifier: Apache-2.0
//! Generate moves along complete late paths. A move consumes all nets
//! whose driver, pin capacitance or sink set it can change.
use super::*;
use ruststa::engine::types::Tr;

struct Stage<'a> {
    lib: &'a ruststa::engine::input::libview::TimingLib,
    output: &'a str,
    source: Tr,
    dest: Tr,
    slew: f64,
    load: ruststa::engine::delay::wire::DriverLoad,
}
impl Stage<'_> {
    fn delay(&self, cell: &str, input: &str) -> Option<f64> {
        use ruststa::engine::input::libview::{PropArcKind, Sense};
        let cell = self.lib.cell(cell)?;
        let from = cell.pin(input)?;
        let to = cell.pin(self.output)?;
        cell.arcs
            .iter()
            .filter_map(|&id| {
                let arc = self.lib.arc(id);
                if arc.from != from || arc.to != to {
                    return None;
                }
                let PropArcKind::Combinational { outs } = arc.kind else {
                    return None;
                };
                if !outs[self.dest.index()]
                    || match arc.sense {
                        Sense::Positive => self.source != self.dest,
                        Sense::Negative => self.source == self.dest,
                        Sense::Non => false,
                    }
                {
                    return None;
                }
                let delay = self
                    .lib
                    .arc_delay_drive_checked(id, self.dest, self.slew, self.load, 0.)
                    .ok()?
                    .0
                    .delay;
                delay.is_finite().then_some(delay)
            })
            .max_by(f64::total_cmp)
    }
}

fn exchange_gain(slow: f64, fast: f64, critical: f64, sibling: f64) -> Option<f64> {
    let delta = slow - fast;
    (fast > 0.0 && delta > 0.005 && sibling > critical + delta + 0.05).then_some(delta)
}

fn isolatable(count: usize, has_repeater: bool) -> bool {
    count >= 2 && !has_repeater
}

fn safe_driver(buffer: bool, inputs: usize, above: usize, load: f64, limit: f64) -> bool {
    // Stacked gates have less headroom. Reserve an extra quarter of
    // their already derated limit, then check the legalized STA trial.
    buffer || (above > 1 && load < limit * if inputs >= 3 { 0.75 } else { 1.0 })
}

impl Planner<'_> {
    fn pin_slack(&self, pin: PinId) -> f64 {
        let Some(n) = self.nodes.get(&SessionNodeKey::Pin(pin)) else {
            return f64::INFINITY;
        };
        self.view
            .backward
            .iter()
            .flat_map(|b| b.pin_slack[n.index()].iter().map(|p| p[An::Late.index()]))
            .filter(|s| s.is_finite())
            .fold(f64::INFINITY, f64::min)
    }

    fn key(&self, action: Action, pin: PinId, other: Option<PinId>, cell: &str) -> Key {
        let info = pin_info(self.view.nl, pin);
        let (i, p) = other.map_or(("", cell), |x| {
            let v = pin_info(self.view.nl, x);
            (v.instance, v.pin)
        });
        (
            action,
            info.instance.to_owned(),
            info.pin.to_owned(),
            i.to_owned(),
            p.to_owned(),
        )
    }

    fn incident(&self, pin: PinId) -> Vec<NetId> {
        let nl = self.view.nl;
        nl.instance(nl.pin(pin).unwrap().inst)
            .unwrap()
            .connected
            .iter()
            .filter_map(|&p| self.net_of(SessionNodeKey::Pin(p)))
            .collect()
    }

    fn swap_moves(&self, pin: PinId, stage: &Stage<'_>, out: &mut Vec<SetupMove>) {
        let nl = self.view.nl;
        let info = pin_info(nl, pin);
        if !self.editable(info.instance) || !self.model.can_rewire(pin) {
            return;
        }
        let Some((f, _)) = self
            .families
            .family(info.cell)
            .filter(|(f, _)| allowed_cell(info.cell, f.kind, Target::Setup))
        else {
            return;
        };
        let Some(group) = f
            .symmetric_inputs
            .iter()
            .find(|g| g.iter().any(|name| name == info.pin))
        else {
            return;
        };
        let id = nl.pin(pin).unwrap().inst;
        let Some(slow) = stage.delay(info.cell, info.pin) else {
            return;
        };
        for other in group.iter().filter(|name| *name != info.pin) {
            let Ok(pb) = nl.find_pin(id, other.as_str()) else {
                continue;
            };
            let net = self.net_of(SessionNodeKey::Pin(pb));
            if !self.model.can_rewire(pb)
                || net.is_none_or(|n| !self.data_net(n))
                || net == self.net_of(SessionNodeKey::Pin(pin))
            {
                continue;
            }
            let Some(fast) = stage.delay(info.cell, other) else {
                continue;
            };
            let Some(gain) = exchange_gain(slow, fast, self.pin_slack(pin), self.pin_slack(pb))
            else {
                continue;
            };
            out.push(SetupMove {
                key: self.key(Action::PinSwap, pin, Some(pb), ""),
                nets: self.incident(pin),
                gain,
                moves: vec![],
                proposal: Some(Proposal {
                    edit: Edit::SwapPins {
                        instance: info.instance.to_owned(),
                        pin_a: info.pin.to_owned(),
                        pin_b: other.clone(),
                    },
                    place: None,
                    kind: Kind::Swap,
                    target: Target::Setup,
                }),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hoist(
        &self,
        driver: PinId,
        input: PinId,
        critical: PlacedSink,
        net: NetId,
        up: NetId,
        delay: f64,
        up_r: f64,
    ) -> Option<SetupMove> {
        let info = pin_info(self.view.nl, driver);
        if !info.instance.starts_with("rr_resize_")
            || self.model.reserved_names.contains(info.instance)
            || !self.editable(info.instance)
            || !self.data_net(up)
            || up == net
        {
            return None;
        }
        let mut above = self.sinks(up);
        let at = self.driver_location(up)?;
        let mut moves = vec![(critical.pin, up)];
        let old_count = above.len();
        let mut fanout = self.default_max_fanout;
        let mut buffer = true;
        let mut inputs = 1;
        let mut limit = f64::INFINITY;
        if let Some(pin) = self.driver(up) {
            let parent = pin_info(self.view.nl, pin);
            let (f, rank) = self.families.family(parent.cell)?;
            let v = &f.variants[rank];
            buffer = f.kind == CellKind::Buffer;
            inputs = self.families.input_count(parent.cell);
            if let Some(fo) = v.max_fanout {
                fanout = fanout.min(fo.floor() as usize);
            }
            limit = v.max_cap.unwrap_or(f64::INFINITY) * if old_count >= 4 { 0.50 } else { 0.62 };
            limit = limit.min(self.families.capacity(v));
        }
        let count = self
            .view
            .nl
            .net(up)
            .ok()?
            .pins
            .len()
            .saturating_sub(usize::from(self.driver(up).is_some()))
            + self.model.ports.get(&up).map_or(0, |ports| {
                ports
                    .iter()
                    .filter(|p| p.direction == PortDir::Output)
                    .count()
            });
        // Bypass a singleton by exchanging it with a genuinely cold
        // sibling. This keeps the repeater useful and avoids dangling nets.
        let singleton = self.view.nl.net(net).ok()?.pins.len() == 2;
        if count >= fanout || singleton {
            let mine = self.pin_slack(critical.pin);
            let other = above
                .iter()
                .filter(|s| s.pin != input)
                .filter(|s| self.pin_slack(s.pin) > mine + delay + 0.10)
                .max_by(|a, b| {
                    self.pin_slack(a.pin)
                        .total_cmp(&self.pin_slack(b.pin))
                        .then_with(|| {
                            self.node_name(SessionNodeKey::Pin(a.pin))
                                .cmp(&self.node_name(SessionNodeKey::Pin(b.pin)))
                        })
                })?
                .pin;
            moves.push((other, net));
            above.retain(|s| s.pin != other);
        }
        above.push(critical);
        if !buffer
            && (old_count != count
                || !safe_driver(
                    buffer,
                    inputs,
                    old_count,
                    steiner::load_pf(at, &self.loads(&above), self.wire_rate()),
                    limit,
                ))
        {
            return None;
        }
        let sink = pin_info(self.view.nl, critical.pin);
        let cost = self.families.input(sink.cell, sink.pin).cap_pf
            + 0.7 * distance(at, critical.at) as f64 * self.stage_cap_per_dbu;
        Some(SetupMove {
            key: self.key(Action::Hoist, driver, Some(critical.pin), ""),
            gain: 0.9 * (delay - up_r * cost),
            nets: vec![net, up],
            proposal: None,
            moves,
        })
    }

    pub(super) fn setup_moves(
        &self,
        sequence: &mut usize,
        worst: f64,
        existing: &mut rustc_hash::FxHashSet<String>,
    ) -> Vec<SetupMove> {
        let nl = self.view.nl;
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        let variants = self.buffer_variants(Target::Setup, 0.);
        // Score every characterized arc at the path's actual load and
        // slew. Do not extrapolate launch strength across failing corners.
        let multiple = self
            .checks
            .corners
            .iter()
            .filter(|c| c.setup_violations > 0)
            .nth(1)
            .is_some();
        for (corner, key, slack) in self.ranked(false) {
            if endpoints.len() >= self.limits.max_critical_paths.min(16) {
                break;
            }
            if !endpoints.insert(self.node_name(key)) {
                continue;
            }
            let c = &self.view.corners[corner];
            let Some(rec) = c
                .endpoint(self.nodes[&key])
                .and_then(|e| e.setup.as_ref().or(e.recovery.as_ref()))
            else {
                continue;
            };
            let path = self.timing_path(corner, rec);
            // Recover the transitions of the winning path, including
            // inverting gates. The pin with the worst nominal table entry
            // need not be the slow pin for this waveform and RC load.
            let mut transition = rec.data_tr;
            let edges: Vec<_> = path
                .iter()
                .map(|n| {
                    let tr = transition;
                    if let Some((_, src_tr)) = pred_source(c.node_values.predecessor(
                        n.index(),
                        rec.tag.index(),
                        tr.index(),
                        An::Late.index(),
                    )) {
                        transition = Tr::ALL[src_tr];
                    }
                    tr
                })
                .collect();
            let stage = |i: usize| -> Option<Stage<'_>> {
                let output = *path.get(i)?;
                let input = *path.get(i + 1)?;
                let SessionNodeKey::Pin(p) = self.view.keys[output.index()] else {
                    return None;
                };
                let SessionNodeKey::Pin(q) = self.view.keys[input.index()] else {
                    return None;
                };
                if nl.pin(p).ok()?.inst != nl.pin(q).ok()?.inst {
                    return None;
                }
                let slew = c.slew(input, edges[i + 1], An::Late);
                Some(Stage {
                    lib: &c.lib,
                    output: pin_info(nl, p).pin,
                    source: edges[i + 1],
                    dest: edges[i],
                    slew,
                    load: self.view.driver_load(corner, output, edges[i])?,
                })
            };
            let arrival = |node| {
                Tr::ALL
                    .into_iter()
                    .map(|tr| c.arrival(node, rec.tag, tr, An::Late))
                    .filter(|x| x.is_finite())
                    .fold(f64::NEG_INFINITY, f64::max)
            };
            // Roughly halve the priority one critical window behind the
            // limiting endpoint, without starving the next path group.
            let weight = 1. / (1. + 3. * (slack - worst).max(0.));
            for (i, &node) in path.iter().enumerate() {
                let key = self.view.keys[node.index()];
                let SessionNodeKey::Pin(pin) = key else {
                    continue;
                };
                let Some(net) = self.net_of(key).filter(|&n| self.data_net(n)) else {
                    continue;
                };
                if !seen.insert(pin) {
                    continue;
                }
                let info = pin_info(nl, pin);
                if info.direction == PinDir::Input {
                    if let Some(arc) = i.checked_sub(1).and_then(stage) {
                        self.swap_moves(pin, &arc, &mut out);
                    }
                    continue;
                }
                if info.direction != PinDir::Output {
                    continue;
                }
                let Some((f, rank)) = self.families.family(info.cell) else {
                    continue;
                };
                let v = &f.variants[rank];
                let prior = path.get(i + 1).map(|p| self.view.keys[p.index()]);
                let up = prior.and_then(|k| self.net_of(k));
                let up_r = up
                    .and_then(|n| self.driver(n))
                    .and_then(|p| self.families.family(pin_info(nl, p).cell))
                    .and_then(|(f, r)| f.variants[r].drive)
                    .map_or(0., |d| d.recip().min(20.));
                let base = v.delay_ns.unwrap_or(0.);
                // Launch pins have no data predecessor. Only charge their
                // output effort, never their propagated clock latency.
                let delay = path.get(i + 1).map_or_else(
                    || {
                        if multiple {
                            return 0.;
                        }
                        self.view
                            .driver_load(corner, node, edges[i])
                            .zip(v.drive)
                            .filter(|(_, drive)| *drive > 0.)
                            .map_or(0., |(load, drive)| base + load.total() / drive)
                    },
                    |&p| arrival(node) - arrival(p),
                );
                let effort = (delay - base).max(0.0);
                // Output isolation cells are protected against rewiring. A
                // same-signature stronger identity may still drive the port.
                let output_buffer =
                    f.kind == CellKind::Buffer
                        && !self.legal.is_fixed(info.instance)
                        && self
                            .model
                            .bundle
                            .port_buffers
                            .iter()
                            .any(|name| names::escape_segment(name) == info.instance)
                        && self.model.ports.get(&net).is_some_and(|ports| {
                            ports.iter().any(|p| p.direction == PortDir::Output)
                        });
                if self.editable(info.instance) || output_buffer {
                    for larger in &f.variants[rank + 1..] {
                        let Some(p) = self.resize(info.instance, larger, Kind::Up, Target::Setup)
                        else {
                            continue;
                        };
                        let extra = if let Some(SessionNodeKey::Pin(input)) = prior {
                            let name = pin_info(nl, input).pin;
                            (self.families.input(&larger.name, name).cap_pf
                                - self.families.input(info.cell, name).cap_pf)
                                .max(0.)
                        } else {
                            0.
                        };
                        let fraction = v.drive.zip(larger.drive).map_or(0.4, |(a, b)| 1. - a / b);
                        let arc_gain = || {
                            let arc = stage(i)?;
                            let SessionNodeKey::Pin(p) = prior? else {
                                return None;
                            };
                            let input = pin_info(nl, p).pin;
                            Some(arc.delay(info.cell, input)? - arc.delay(&larger.name, input)?)
                        };
                        let saved = arc_gain().unwrap_or_else(|| {
                            effort * fraction + base - larger.delay_ns.unwrap_or(base)
                        });
                        // Prefer a characterized substitution over a topology
                        // change whose wire cost is still a placement estimate.
                        let gain = 2.0 * weight * (saved - up_r * extra);
                        out.push(SetupMove {
                            key: self.key(Action::Upsize, pin, None, &larger.name),
                            gain,
                            nets: self.incident(pin),
                            proposal: Some(p),
                            moves: vec![],
                        });
                    }
                }
                let Some(SessionNodeKey::Pin(critical)) =
                    i.checked_sub(1).map(|k| self.view.keys[path[k].index()])
                else {
                    continue;
                };
                let sinks = self.sinks(net);
                let Some(&sink) = sinks.iter().find(|s| s.pin == critical) else {
                    continue;
                };
                if f.kind == CellKind::Buffer
                    && let Some(SessionNodeKey::Pin(input)) = prior
                    && let Some(up) = up
                    && let Some(mut m) = self.hoist(pin, input, sink, net, up, delay, up_r)
                {
                    m.gain *= weight;
                    out.push(m);
                }
                if !self.allow_new_cell || delay <= 0.10 || sinks.len() > self.default_max_fanout {
                    continue;
                }
                let Some(at) = self.driver_location(net) else {
                    continue;
                };
                let mine = self.pin_slack(critical);
                let (rest, kept): (Vec<_>, Vec<_>) = sinks
                    .iter()
                    .copied()
                    .partition(|s| s.pin != critical && self.pin_slack(s.pin) > mine + 0.20);
                let load =
                    steiner::load_pf(at, &self.loads(&sinks), self.stage_cap_per_dbu).max(1e-6);
                if sinks.len() >= 3
                    && !rest.is_empty()
                    && f.kind == CellKind::Logic
                    && !f.sequential
                    && f.outputs == 1
                    && self.editable(info.instance)
                    && self.allowed_variant(v, Target::Setup)
                    && self.incident(pin).iter().all(|&n| self.data_net(n))
                    && (rank + 1 == f.variants.len() || rest.len() * 2 >= sinks.len())
                {
                    let (clone, wire) = self.fresh_name_pair(existing, sequence);
                    let edit = Edit::Clone {
                        instance: info.instance.to_owned(),
                        new_instance: clone.clone(),
                        new_net: wire,
                        sinks: self.sink_pins(&[sink]),
                    };
                    let place = PlaceAt {
                        instance: clone,
                        master: info.cell.to_owned(),
                        anchor: cell_origin(midpoint(at, sink.at), &self.model.masters[info.cell]),
                    };
                    let gain = weight * effort * 0.6 * rest.len() as f64 / sinks.len() as f64;
                    out.push(SetupMove {
                        key: self.key(Action::Clone, pin, Some(critical), ""),
                        gain,
                        nets: self.incident(pin),
                        proposal: Some(Proposal {
                            edit,
                            place: Some(place),
                            kind: Kind::Clone,
                            target: Target::Setup,
                        }),
                        moves: vec![],
                    });
                }
                for (action, group) in [(Action::Isolate, &rest), (Action::StrongBuffer, &sinks)] {
                    if group.is_empty()
                        || action == Action::Isolate
                            && !isolatable(
                                group.len(),
                                group.iter().any(|s| {
                                    self.families
                                        .family(pin_info(nl, s.pin).cell)
                                        .is_some_and(|(family, _)| family.kind == CellKind::Buffer)
                                }),
                            )
                        || (action == Action::StrongBuffer
                            && (f.kind == CellKind::Buffer || load < 0.025))
                    {
                        continue;
                    }
                    let mid = center(group);
                    let pos = [0, 1].map(|a| at[a] + (mid[a] - at[a]) / 5);
                    let demand = steiner::load_pf(
                        pos,
                        &self.loads(group),
                        self.wire_rate().max(self.stage_cap_per_dbu),
                    );
                    let Some(buf) = variants.iter().copied().find(|buf| {
                        self.families.capacity(buf) > demand
                            && buf.max_fanout.is_none_or(|f| f >= group.len() as f64)
                            && (action != Action::Isolate
                                || buf.delay_ns.unwrap_or_default()
                                    + demand / buf.drive.unwrap_or(1.)
                                    < group
                                        .iter()
                                        .map(|s| self.pin_slack(s.pin) - mine)
                                        .fold(f64::INFINITY, f64::min))
                    }) else {
                        continue;
                    };
                    let Some(input) = self.buffer_input_pin(&buf.name) else {
                        continue;
                    };
                    let cap = self.families.input(&buf.name, input).cap_pf;
                    let residual = if action == Action::Isolate {
                        steiner::load_pf(at, &self.loads(&kept), self.stage_cap_per_dbu)
                    } else {
                        0.
                    };
                    let penalty = if action == Action::StrongBuffer {
                        buf.delay_ns.unwrap_or_default() + load / buf.drive.unwrap_or(1.)
                    } else {
                        0.
                    };
                    let gain = weight * (effort * (1. - (residual + cap) / load) * 0.9 - penalty);
                    if gain <= 0.002 {
                        continue;
                    }
                    let names = self.fresh_name_pair(existing, sequence);
                    let p = self.named_buffer(
                        net,
                        self.sink_pins(group),
                        cell_origin(pos, &self.model.masters[&buf.name]),
                        buf,
                        Target::Setup,
                        &names,
                    );
                    out.push(SetupMove {
                        key: self.key(action, pin, Some(critical), ""),
                        gain,
                        nets: vec![net],
                        proposal: Some(p),
                        moves: vec![],
                    });
                }
            }
        }
        out
    }
}

#[test]
fn isolation_never_wraps_a_single_sink_or_a_repeater() {
    assert!(!isolatable(1, false));
    assert!(!isolatable(2, true));
    assert!(isolatable(2, false));
}

#[test]
fn hoist_preserves_weak_gate_and_single_guard_stub() {
    assert!(safe_driver(false, 4, 4, 0.01, 0.15));
    assert!(!safe_driver(false, 4, 4, 0.12, 0.15));
    assert!(!safe_driver(false, 2, 1, 0.01, 0.15));
    assert!(!safe_driver(false, 2, 2, 0.16, 0.15));
    assert!(safe_driver(false, 2, 2, 0.14, 0.15));
    assert!(safe_driver(true, 1, 1, 0.01, 0.15));
}

#[test]
fn pin_swap_needs_a_characterized_faster_arc_and_sibling_reserve() {
    assert!(exchange_gain(0.08, 0.05, -0.1, 0.0).is_some());
    assert!(exchange_gain(0.08, 0.05, -0.1, -0.03).is_none());
    assert!(exchange_gain(0.08, 0.076, -0.1, 0.1).is_none());
    assert!(exchange_gain(0.08, 0.0, -0.1, 0.1).is_none());
    assert!(exchange_gain(0.08, 0.09, -0.1, 0.1).is_none());
}
