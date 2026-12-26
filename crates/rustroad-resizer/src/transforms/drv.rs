// SPDX-License-Identifier: Apache-2.0
//! Electrical limits, spatial buffer trees and long-wire protection.
use super::*;
type DrvEntry = ((usize, SessionNodeKey, LimitKind), NetId);
fn in_window(slack: f64, worst: f64) -> bool {
    slack.is_finite() && worst.is_finite() && slack <= worst + CRITICAL_WINDOW_NS
}

/// Both factors reserve transition headroom against the same routed
/// detour. Use the tighter target once. Hard checks still use the full
/// propagated Liberty and SDC limits.
fn wire_slew_target(derate: f64) -> f64 {
    derate.min(0.75)
}

/// Output bits retain their external net. An ambiguous port alias or an
/// unplaced boundary contact cannot safely be split this way.
fn output_drive(
    ports: &[crate::model::PortTerminal],
    at: [i64; 2],
    rate: f64,
    drives: &[steiner::Drive],
) -> Option<usize> {
    let [port] = ports else {
        return None;
    };
    if port.direction != PortDir::Output {
        return None;
    }
    steiner::select(drives, distance(at, port.at?) as f64 * rate, 1)
}

// Net pins include the driver. Isolating the output adds one input
// and leaves all internal sinks (including protected ones) on this net.
fn output_fits(pins: usize, design_limit: usize, cell_limit: Option<f64>) -> bool {
    pins <= design_limit && cell_limit.is_none_or(|f| pins as f64 <= f)
}

// Isolating a port adds a receiver to the original driver. If that
// consumes the last fanout slot on a slew-violating net, also check
// whether the remaining tree can be driven at the target transition.
// The capacity already includes the Liberty slew and load reserves.
fn split_output(
    pins: usize,
    design_limit: usize,
    cell_limit: Option<f64>,
    slew_ratio: f64,
    capacity_pf: f64,
    retained_pf: impl FnOnce() -> f64,
) -> bool {
    !output_fits(pins, design_limit, cell_limit)
        || (slew_ratio > 1.0
            && !output_fits(pins.saturating_add(1), design_limit, cell_limit)
            && capacity_pf > 0.0
            && retained_pf() > capacity_pf)
}

/// An electrically overloaded branch can already meet fanout. Split it
/// spatially. When a wide tree fills the rows, reserve a diode load on
/// new branches without weakening the fanout check on existing nets.
fn branch_fanout(limit: usize, loads: usize, packed: bool) -> usize {
    if limit > 8 && loads <= limit {
        loads.div_ceil(2).max(2)
    } else if limit > 8 && packed {
        limit - 1
    } else {
        limit
    }
}

/// A wide tree on rows with no remaining padding needs room for
/// a receiver diode and low-capacitance isolation at its source.
pub(super) fn packed_tree(model: &Model<'_>, fanout: usize) -> bool {
    fanout > 8
        && model.bundle.config.as_ref().is_some_and(|cfg| {
            cfg.cell_spacing_sites == 0
                && cfg
                    .clock
                    .as_ref()
                    .is_some_and(|c| c.max_padded_utilization_milli.is_some())
        })
}

// Without row padding, detours and coupling can dominate a long branch
// even at low fanout. Allow 15% transition headroom for two-input gates.
// Deeper stacks have a weaker series path. Reserve twice that margin
// and cover a second receiver. A wide branch can also have substantial
// tree length inside a small bounding box, so use its transition directly.
fn dense_branch(packed: bool, loads: usize, inputs: usize, span_um: f64, slew_ratio: f64) -> bool {
    if !packed || inputs < 2 {
        return false;
    }
    match loads {
        1 | 2 if inputs >= 3 => span_um >= 65.0 && slew_ratio > 0.70,
        1 => span_um >= 65.0 && slew_ratio > 0.85,
        4.. => slew_ratio > 0.85,
        _ => false,
    }
}

// A distributed buffer or inverter can be near its transition target
// even while its Liberty max-cap check has ample room. When almost all
// of the projected load is wire, scale the required drive by the ratio
// of projected to nominal load. Cap the correction by the existing
// branch load reserve so it does not compound the capacitance guard.
fn distributed_slew_ratio(
    ratio: f64,
    wire_pf: f64,
    total_pf: f64,
    stage_rate: f64,
    wire_rate: f64,
    safe_fraction: f64,
) -> f64 {
    if wire_pf > 0.9 * total_pf && stage_rate > 0.0 && ratio > 0.85 {
        let nominal = total_pf - wire_pf + wire_pf * stage_rate / wire_rate;
        ratio * (total_pf / nominal).clamp(1.0, safe_fraction.recip())
    } else {
        ratio
    }
}

impl Planner<'_> {
    pub(super) fn fresh_name_pair(
        &self,
        existing_nets: &mut rustc_hash::FxHashSet<String>,
        sequence: &mut usize,
    ) -> (String, String) {
        loop {
            let inst = format!("rr_resize_{}", *sequence);
            let wire = format!("rr_resize_net_{}", *sequence);
            *sequence += 1;
            if !self.model.reserved_names.contains(&inst)
                && self.view.nl.find_instance(&inst).is_none()
                && self.view.nl.find_port(&wire).is_none()
                && !existing_nets.contains(&wire)
            {
                existing_nets.insert(wire.clone());
                return (inst, wire);
            }
        }
    }

    fn can_add_load(&self, net: NetId, driver: PinId, removed: usize) -> bool {
        let limit = self
            .families
            .family(pin_info(self.view.nl, driver).cell)
            .and_then(|(f, i)| f.variants[i].max_fanout);
        self.view.nl.net(net).is_ok_and(|n| {
            output_fits(
                n.pins.len().saturating_sub(removed),
                self.default_max_fanout,
                limit,
            )
        })
    }

    fn isolate_output(
        &self,
        net: NetId,
        at: [i64; 2],
        v: &Variant,
        (inst, wire): (String, String),
        target: Target,
    ) -> Proposal {
        let label = self.view.nl.net_label(net);
        Proposal {
            edit: Edit::InsertBuffer {
                net: label.clone(),
                cell: v.name.clone(),
                instance: inst.clone(),
                net_out: wire,
                sinks: vec![Sink::Port { port: label }],
            },
            place: Some(PlaceAt {
                instance: inst,
                master: v.name.clone(),
                anchor: cell_origin(at, &self.model.masters[&v.name]),
            }),
            kind: Kind::Buffer,
            target,
        }
    }

    pub(super) fn buffer_input_pin(&self, master_name: &str) -> Option<&str> {
        self.model
            .masters
            .get(master_name)?
            .pins
            .iter()
            .find_map(|p| {
                (!p.use_.is_supply()
                    && p.direction == Some(rustroad_core::connectivity::Direction::Input))
                .then_some(p.name.as_str())
            })
    }

    pub(super) fn loads(&self, sinks: &[PlacedSink]) -> Vec<steiner::Load> {
        sinks
            .iter()
            .enumerate()
            .map(|(id, s)| {
                let p = pin_info(self.view.nl, s.pin);
                steiner::Load {
                    id,
                    at: s.at,
                    pin_pf: self.families.input(p.cell, p.pin).cap_pf,
                    depth: 0,
                    critical: false,
                    violating: false,
                }
            })
            .collect()
    }

    fn drives(&self, variants: &[&Variant]) -> Vec<steiner::Drive> {
        variants
            .iter()
            .map(|v| steiner::Drive {
                input_pf: self
                    .buffer_input_pin(&v.name)
                    .map_or(0.0, |p| self.families.input(&v.name, p).cap_pf),
                capacity_pf: self.families.capacity(v),
                fanout: v
                    .max_fanout
                    .map_or(self.default_max_fanout, |f| f.floor() as usize)
                    .min(self.default_max_fanout),
            })
            .collect()
    }

    pub(super) fn wire_rate(&self) -> f64 {
        self.limits.long_wire_cap_ff_per_um * 1e-3
            / f64::from(self.model.bundle.technology.dbu_per_micron)
    }

    /// Distinguish the near-critical window from an actual setup
    /// violation. If the driver has spare fanout, leave violating
    /// endpoints on the driver and buffer only their siblings.
    fn classify_loads(&self, sinks: &[PlacedSink], loads: &mut [steiner::Load]) -> bool {
        let mut critical = false;
        for (b, c) in self.view.backward.iter().zip(&self.checks.corners) {
            let Some(worst) = c.worst_setup_slack_ns else {
                continue;
            };
            for (sink, load) in sinks.iter().zip(loads.iter_mut()) {
                let Some(n) = self.nodes.get(&SessionNodeKey::Pin(sink.pin)) else {
                    continue;
                };
                for p in &b.pin_slack[n.index()] {
                    let slack = p[An::Late.index()];
                    // A distant overload can dominate the global worst.
                    // Give absolute violations a depth bound even before
                    // electrical cleanup, without flattening every branch.
                    let relative = in_window(slack, worst);
                    if relative || slack.is_finite() && slack < self.limits.setup_margin_ns + 0.5 {
                        critical |= relative
                            || self.checks.drvs.is_empty()
                            || packed_tree(self.model, self.default_max_fanout);
                        load.critical = true;
                        load.violating |= slack < 0.
                            || (self.checks.drvs.is_empty() && slack < self.limits.setup_margin_ns);
                    }
                }
            }
        }
        critical
    }

    /// The topology is planned entirely before allocating generated names.
    /// Each parent consumes its children's input pins on the original net.
    #[allow(clippy::too_many_arguments)]
    fn build_buffer_tree(
        &self,
        net: NetId,
        sinks: &[PlacedSink],
        variants: &[&Variant],
        target: Target,
        existing_nets: &mut rustc_hash::FxHashSet<String>,
        sequence: &mut usize,
        budget: &mut usize,
    ) -> Vec<Proposal> {
        let packed = packed_tree(self.model, self.default_max_fanout);
        let f = branch_fanout(self.default_max_fanout, sinks.len(), packed);
        if f < 2 || *budget == 0 || sinks.len() <= f || sinks.len() > self.limits.max_row_work / 32
        {
            return Vec::new();
        }
        let root = self.driver_location(net).unwrap_or_else(|| center(sinks));
        let mut loads = self.loads(sinks);
        let drives = self.drives(variants);
        let mut rules = steiner::Policy {
            fanout: f,
            wire_pf_per_dbu: self.stage_cap_per_dbu,
            max_depth: self.limits.max_depth,
            budget: *budget,
            drives: &drives,
            critical: self.classify_loads(sinks, &mut loads),
            asynchronous: sinks.iter().any(|s| {
                let p = pin_info(self.view.nl, s.pin);
                self.families.input(p.cell, p.pin).asynchronous
            }),
            isolate_root: self.driver(net).is_none()
                || packed
                // Even two full levels cannot absorb this load. Isolate
                // the source before placing its long shared trunks.
                || self.default_max_fanout > 8 && sinks.len() > self.default_max_fanout.pow(2),
        };
        // A wide spatial group can fit fanout while exceeding every
        // drive's wire capacity. Repartition before falling back to
        // downstream slew fixes. No failed plan consumes names or budget.
        let stages = loop {
            if let Some(tree) = rules.plan(root, &loads) {
                break tree;
            }
            if rules.fanout <= 2 {
                return Vec::new();
            }
            rules.fanout = rules.fanout.div_ceil(2);
        };
        let net = self.view.nl.net_label(net);
        let mut pins: Vec<_> = sinks
            .iter()
            .map(|s| {
                let p = pin_info(self.view.nl, s.pin);
                Sink::Pin {
                    instance: p.instance.to_owned(),
                    pin: p.pin.to_owned(),
                }
            })
            .collect();
        let mut proposals = Vec::with_capacity(stages.len());
        let core = self.legal.core_area();
        for stage in stages {
            let variant = variants[stage.drive];
            let Some(pin) = self.buffer_input_pin(&variant.name) else {
                return Vec::new();
            };
            let mut sinks: Vec<_> = stage.loads.iter().map(|&i| pins[i].clone()).collect();
            sinks.sort_unstable_by(|a, b| sink_name(a).cmp(&sink_name(b)));
            let (instance, net_out) = self.fresh_name_pair(existing_nets, sequence);
            pins.push(Sink::Pin {
                instance: instance.clone(),
                pin: pin.to_owned(),
            });
            let point = [
                stage.at[0].clamp(core.lx, core.ux),
                stage.at[1].clamp(core.ly, core.uy),
            ];
            proposals.push(Proposal {
                edit: Edit::InsertBuffer {
                    net: net.clone(),
                    cell: variant.name.clone(),
                    instance: instance.clone(),
                    net_out,
                    sinks,
                },
                place: Some(PlaceAt {
                    instance,
                    master: variant.name.clone(),
                    anchor: cell_origin(point, &self.model.masters[&variant.name]),
                }),
                kind: Kind::Buffer,
                target,
            });
        }
        *budget -= proposals.len();
        proposals
    }

    pub(super) fn sized_buffer<'v>(
        &self,
        variants: &[&'v Variant],
        sinks: &[PlacedSink],
        at: [i64; 2],
    ) -> Option<&'v Variant> {
        let pf = steiner::load_pf(at, &self.loads(sinks), self.wire_rate());
        steiner::select(&self.drives(variants), pf, sinks.len()).map(|i| variants[i])
    }

    /// Protect cell drivers on high-load pre-route nets against 3D coupled
    /// post-route capacitance/slew DRVs using a coupled wire + pin load
    /// estimate: upsize cells in place when a stronger variant exists (zero
    /// extra cells/wire), or place one strong buffer right next to an already
    /// max-size driver so the weak gate only sees a local stub.
    pub(super) fn long_wire_guard_batch(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
        dbu_per_um: f64,
        wire_upgrades: &mut Vec<(String, Proposal)>,
    ) -> Option<ProposalBatch> {
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let all_buffers = self.buffer_variants(Target::LongWire, 0.0);
        let nom_cap = all_buffers
            .iter()
            .filter_map(|v| v.max_cap)
            .filter(|&c| c.is_finite() && c > 0.0)
            .fold(f64::INFINITY, f64::min);
        let nom_cap = if nom_cap.is_finite() { nom_cap } else { 0.3 };
        let tight = self.checks.corners.iter().any(|c| {
            c.worst_setup_slack_ns
                .is_some_and(|s| s < self.limits.setup_margin_ns)
        });
        let tree_fanout = self.default_max_fanout;
        let saturated = depth::saturated(self);
        let packed = packed_tree(self.model, self.default_max_fanout);
        let mut budget = max_new_cells;
        let mut proposals = Vec::new();
        let mut upsized_insts: rustc_hash::FxHashSet<String> = Default::default();
        let mut nets: Vec<(String, NetId)> = self
            .view
            .nl
            .nets()
            .filter(|&(net, _)| self.data_net(net))
            .map(|(net, _)| (self.view.nl.net_label(net), net))
            .collect();
        nets.sort_unstable();
        let inv_dbu = if dbu_per_um > 0.0 {
            1.0 / dbu_per_um
        } else {
            1e-3
        };
        // The slowest corner can hit its transition limit long before a
        // flat family max_cap. Leave headroom for routed detours/coupling.
        let mut slew: FxHashMap<NetId, f64> = Default::default();
        for corner in self.view.corners {
            for row in &corner.limits.rows {
                if row.kind == LimitKind::MaxTransition
                    && row.limit > 0.0
                    && let Some(n) = self.net_of(self.view.keys[row.node.index()])
                {
                    let ratio = slew.entry(n).or_default();
                    *ratio = ratio.max(row.value / row.limit);
                }
            }
        }
        let drives = self.drives(&all_buffers);
        for (_, net) in nets {
            let sinks = self.sinks(net);
            // Sink pins exclude the boundary contact. Buffering only the
            // internal loads of a long output leaves the entire external
            // branch and its load on the original gate.
            if self.allow_new_cell
                && budget > 0
                && !saturated.contains(&net)
                && !sinks.is_empty()
                && let Some(ports) = self.model.ports.get(&net)
                && let Some(driver) = self.driver(net)
                && self.model.can_rewire(driver)
                && self.editable(pin_info(self.view.nl, driver).instance)
                && let Some(at) = self.driver_location(net)
                && let Some(index) = output_drive(ports, at, self.wire_rate(), &drives)
                // A flat max_cap does not bound transition on an output
                // with external load. The propagated slew already accounts
                // for this load, even after the interior branch was split.
                && ports[0].at.is_some_and(|p| distance(p, at) >= self.long_wire_dbu)
                && slew.get(&net).copied().unwrap_or_default()
                    > wire_slew_target(self.limits.slew_derate)
            {
                let Ok(source) = self.view.nl.net(net) else {
                    continue;
                };
                let variant = self
                    .families
                    .family(pin_info(self.view.nl, driver).cell)
                    .map(|(family, rank)| &family.variants[rank]);
                if split_output(
                    source.pins.len(),
                    self.default_max_fanout,
                    variant.and_then(|v| v.max_fanout),
                    slew[&net],
                    variant.map_or(0.0, |v| self.families.capacity(v)),
                    || {
                        steiner::load_pf(at, &self.loads(&sinks), self.stage_cap_per_dbu)
                            + drives[index].input_pf
                    },
                ) {
                    // Collect the interior pins before isolating the port.
                    // Both edits stay together through legalization and retry.
                    if budget < 2
                        || sinks.len() < 2
                        || !self.can_add_load(net, driver, sinks.len() - 1)
                    {
                        continue;
                    }
                    let Some(interior) = self.sized_buffer(&all_buffers, &sinks, at) else {
                        continue;
                    };
                    let names = self.fresh_name_pair(&mut existing_nets, sequence);
                    proposals.push(self.named_buffer(
                        net,
                        self.sink_pins(&sinks),
                        cell_origin(at, &self.model.masters[&interior.name]),
                        interior,
                        Target::LongWire,
                        &names,
                    ));
                    budget -= 1;
                }
                let names = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                proposals.push(self.isolate_output(
                    net,
                    at,
                    all_buffers[index],
                    names,
                    Target::LongWire,
                ));
                continue;
            }
            if sinks.is_empty() {
                continue;
            }
            let Some(driver) = self.driver(net) else {
                // Primary input ports carry no output diffusion diode and cannot be
                // upsized; buffer long primary-input wires right beside the die edge
                // so the port-to-buffer stub stays tiny (< 200 antenna ratio) and the
                // buffer's output diffusion protects the long downstream route.
                if self.allow_new_cell
                    && budget > 0
                    && let Some(d_pos) = self.driver_location(net)
                    && !saturated.contains(&net)
                    && !all_buffers.is_empty()
                {
                    let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
                    for s in &sinks {
                        lx = lx.min(s.at[0]);
                        ux = ux.max(s.at[0]);
                        ly = ly.min(s.at[1]);
                        uy = uy.max(s.at[1]);
                    }
                    let span_um = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly)) as f64 * inv_dbu;
                    if span_um >= 145.0 {
                        if sinks.len() > tree_fanout {
                            let tree = self.build_buffer_tree(
                                net,
                                &sinks,
                                &all_buffers,
                                Target::LongWire,
                                &mut existing_nets,
                                sequence,
                                &mut budget,
                            );
                            proposals.extend(tree);
                        } else if let Some(bv) = self.sized_buffer(&all_buffers, &sinks, d_pos) {
                            let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                            budget -= 1;
                            // Clamp perimeter port onto core area so legalization lands right
                            // inside the nearest row beside the die edge (short port stub).
                            let core = self.legal.core_area();
                            let anchor_pt = [
                                d_pos[0].clamp(core.lx, core.ux),
                                d_pos[1].clamp(core.ly, core.uy),
                            ];
                            proposals.push(Proposal {
                                edit: Edit::InsertBuffer {
                                    net: self.view.nl.net_label(net),
                                    cell: bv.name.clone(),
                                    instance: inst.clone(),
                                    net_out: wire,
                                    sinks: self.sink_pins(&sinks),
                                },
                                place: Some(PlaceAt {
                                    instance: inst,
                                    master: bv.name.clone(),
                                    anchor: cell_origin(anchor_pt, &self.model.masters[&bv.name]),
                                }),
                                kind: Kind::Buffer,
                                target: Target::LongWire,
                            });
                        }
                    }
                }
                continue;
            };
            let info = pin_info(self.view.nl, driver);
            if upsized_insts.contains(info.instance) {
                continue;
            }
            let family_info = self
                .editable(info.instance)
                .then(|| self.families.family(info.cell))
                .flatten();
            let Some(d_pos) = self.location(SessionNodeKey::Pin(driver)) else {
                continue;
            };
            let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
            for s in &sinks {
                lx = lx.min(s.at[0]);
                ux = ux.max(s.at[0]);
                ly = ly.min(s.at[1]);
                uy = uy.max(s.at[1]);
            }
            let span_um = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly)) as f64 * inv_dbu;
            let cur_cap = family_info
                .and_then(|(f, r)| f.variants[r].max_cap)
                .or_else(|| self.families.macro_cap(info.cell, info.pin))
                .unwrap_or(nom_cap);
            // Short low-fanout wires have negligible post-route coupling overhead
            // relative to pre-route STA, which already verified exact Liberty cap/slew.
            // Reserve margin for the routed detour and floating fill only
            // when sizing the guard, never by relaxing a reported limit.
            let slew_ratio = slew.get(&net).copied().unwrap_or_default()
                / wire_slew_target(self.limits.slew_derate);
            let flat_cap_lib = cur_cap >= 0.20;
            if slew_ratio <= 1.0
                && sinks.len() < 4
                && span_um < if flat_cap_lib { 50.0 } else { 65.0 }
            {
                continue;
            }
            let wire_pf_per_um = self.limits.long_wire_cap_ff_per_um / 1000.0;
            let est_cap_pf =
                span_um * wire_pf_per_um + self.loads(&sinks).iter().map(|l| l.pin_pf).sum::<f64>();
            let input_count = self
                .view
                .nl
                .find_instance(info.instance)
                .and_then(|id| self.view.nl.instance(id).ok())
                .map_or(1, |inst| {
                    inst.connected
                        .iter()
                        .filter(|&&p| pin_info(self.view.nl, p).direction == PinDir::Input)
                        .count()
                });
            // Tight paths can pull several sinks apart during setup
            // legalization. Reserve actual branch length on stacked gates
            // instead of counting only the bounding box of the tree.
            let est_cap_pf =
                if tight && input_count >= 3 && sinks.len() >= 2 && sinks.len() <= tree_fanout {
                    est_cap_pf.max(steiner::load_pf(
                        d_pos,
                        &self.loads(&sinks),
                        self.wire_rate(),
                    ))
                } else {
                    est_cap_pf
                };
            let safe_fraction: f64 = if input_count >= 3 && cur_cap >= 0.20 {
                if cur_cap <= 0.35 && sinks.len() >= 2 && span_um >= 130.0 {
                    0.26
                } else {
                    0.32
                }
            } else if sinks.len() >= 5 {
                0.50
            } else {
                0.62
            };
            // A flat max_cap may substantially overstate the usable load
            // of series stacks. Use their characterized transition limit
            // when the critical cone will be rewired during setup.
            let safe_fraction = if tight
                && input_count >= 3
                && sinks.len() >= 3
                && cur_cap > 0.0
                && let Some((family, rank)) = family_info
            {
                let cap = self.families.capacity(&family.variants[rank]);
                safe_fraction.min((cap / cur_cap).clamp(0.10, 0.50))
            } else {
                safe_fraction
            };
            let slew_ratio = if input_count == 1 && sinks.len() >= 2 {
                distributed_slew_ratio(
                    slew_ratio,
                    span_um * wire_pf_per_um,
                    est_cap_pf,
                    self.stage_cap_per_dbu,
                    self.wire_rate(),
                    safe_fraction,
                )
            } else {
                slew_ratio
            };
            // Long point-to-point routes from stacked gates have little
            // margin for a detour or an antenna diode. When the estimated
            // load consumes half the driver's capacitance budget, splitting
            // the wire also protects a driver with no stronger variant.
            let dense = dense_branch(packed, sinks.len(), input_count, span_um, slew_ratio)
                && family_info.is_some_and(|(f, _)| !f.sequential);
            // Prefer a stronger driver for a distributed branch. Inserting a
            // source buffer is useful primarily for a long low-fanout stem.
            let isolate = dense && sinks.len() <= 2
                || est_cap_pf >= 0.50 * cur_cap
                    && input_count >= 3
                    && sinks.len() == 1
                    && span_um >= 145.0
                    && family_info.is_some_and(|(f, _)| !f.sequential);
            if !isolate && !dense && slew_ratio <= 1.0 && est_cap_pf <= safe_fraction * cur_cap {
                continue;
            }
            let needed_cap = est_cap_pf / safe_fraction;

            if !isolate
                && let Some((family, rank)) = family_info
                && let Some(up_v) = family.variants[rank + 1..].iter().find(|v| {
                    v.max_cap.is_some_and(|c| c >= needed_cap)
                        && v.drive
                            .zip(family.variants[rank].drive)
                            .is_none_or(|(new, prev)| new >= prev * slew_ratio)
                })
                && let Some(prop) = self.resize(info.instance, up_v, Kind::Up, Target::LongWire)
            {
                upsized_insts.insert(info.instance.to_owned());
                proposals.push(prop);
            } else if self.allow_new_cell
                && budget > 0
                && !saturated.contains(&net)
                && sinks.len() <= tree_fanout
                && let Some(bv) = self.sized_buffer(&all_buffers, &sinks, d_pos)
            {
                if dense
                    || slew_ratio > 1.0
                    || bv.max_cap.unwrap_or(nom_cap * 2.0) > cur_cap * 1.1
                    || input_count >= 3
                {
                    let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                    // A dense distributed net may need transition headroom even
                    // though the previous DRV pass met the hard limit. If this
                    // repeater cannot be placed, keep a single-output upsize
                    // available. Require twice the estimated load capacity and
                    // enough measured drive to reach the wire slew target.
                    if dense
                        && !isolate
                        && slew_ratio > 1.0
                        && slew.get(&net).is_some_and(|&ratio| ratio <= 1.0)
                        && let Some((family, rank)) = family_info
                        && family.outputs == 1
                        && let Some(prev) = family.variants[rank].drive
                        && let Some(up) = family.variants[rank + 1..].iter().find(|v| {
                            v.max_cap.is_some_and(|c| c >= 2.0 * est_cap_pf)
                                && v.drive.is_some_and(|d| d > prev && d >= prev * slew_ratio)
                        })
                        && let Some(prop) =
                            self.resize(info.instance, up, Kind::Up, Target::LongWire)
                    {
                        wire_upgrades.push((inst.clone(), prop));
                    }
                    budget -= 1;
                    let c_pos = center(&sinks);
                    let place_pos = [
                        d_pos[0] + (c_pos[0] - d_pos[0]) / 4,
                        d_pos[1] + (c_pos[1] - d_pos[1]) / 4,
                    ];
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: self.view.nl.net_label(net),
                            cell: bv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: self.sink_pins(&sinks),
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: bv.name.clone(),
                            anchor: cell_origin(place_pos, &self.model.masters[&bv.name]),
                        }),
                        kind: Kind::Buffer,
                        target: Target::LongWire,
                    });
                } else if sinks.len() >= 2 && est_cap_pf > 0.72 * cur_cap {
                    // Driver is already at/above buffer cap: split the farthest half
                    // of sinks onto a buffer to cut both driver and buffer load in half.
                    let mut ordered = sinks.clone();
                    ordered.sort_by_key(|s| std::cmp::Reverse(distance(d_pos, s.at)));
                    let split_n = (ordered.len() / 2).max(1);
                    let far = &ordered[..split_n];
                    let place_pos = midpoint(d_pos, center(far));
                    let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                    budget -= 1;
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: self.view.nl.net_label(net),
                            cell: bv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: self.sink_pins(far),
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: bv.name.clone(),
                            anchor: cell_origin(place_pos, &self.model.masters[&bv.name]),
                        }),
                        kind: Kind::Buffer,
                        target: Target::LongWire,
                    });
                }
            }
        }
        (!proposals.is_empty()).then_some(ProposalBatch {
            proposals,
            target: Target::LongWire,
        })
    }

    fn drv_entries(&self, reserve: f64) -> Option<Vec<DrvEntry>> {
        // Margin is a sizing objective. Compute it from the propagated
        // transition at each corner without changing the SDC, Liberty
        // limits or the hard violations used in acceptance and reporting.
        let mut demand = self.checks.drvs.clone();
        if reserve < 1.0 {
            demand.extend(&self.checks.slew_goals);
        }
        let mut list: Vec<_> = demand.iter().collect();

        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then_with(|| self.node_name(a.1).cmp(&self.node_name(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let mut seen = BTreeSet::new();
        let mut net_entries = Vec::new();
        // One driver edit per net across all corners and all three rules.
        // A slow input can propagate a transition through thousands of gates.
        // Defer those downstream-only symptoms until the source is retimed.
        let mut non_slew = BTreeSet::new();
        let mut slow = BTreeSet::new();
        for &(&(corner, key, kind), _) in &list {
            if let Some(net) = self.net_of(key) {
                if kind == LimitKind::MaxTransition {
                    slow.insert((corner, net));
                } else {
                    non_slew.insert(net);
                }
            }
        }
        // A propagated input can be close to the hard transition limit
        // even after its source is repaired. Keep the last quarter of the
        // derating band available for changes in the following stage.
        let mut urgent = BTreeSet::new();
        if self.checks.drvs.is_empty() && reserve < 1. {
            for (i, c) in self.view.corners.iter().enumerate() {
                for row in &c.limits.rows {
                    if row.kind == LimitKind::MaxTransition
                        && row.limit > 0.
                        && row.value > (0.75 + 0.25 * reserve) * row.limit
                        && let Some(n) = self.net_of(self.view.keys[row.node.index()])
                    {
                        urgent.insert((i, n));
                    }
                }
            }
        }
        // If a non-editable upstream transition stays slow, its downstream
        // drivers must still be considered on the next repair pass.
        for (&key, _) in list {
            let Some(net) = self.net_of(key.1) else {
                continue;
            };
            if !self.data_net(net) || seen.contains(&net) {
                continue;
            }
            if key.2 == LimitKind::MaxTransition
                && !non_slew.contains(&net)
                && !urgent.contains(&(key.0, net))
                && let Some(driver) = self.driver(net)
                && let Ok(pin) = self.view.nl.pin(driver)
                && let Ok(inst) = self.view.nl.instance(pin.inst)
                && inst.connected.iter().any(|&p| {
                    pin_info(self.view.nl, p).direction == PinDir::Input
                        && self.net_of(SessionNodeKey::Pin(p)).is_some_and(|n| {
                            slow.contains(&(key.0, n))
                                && self.data_net(n)
                                && self.driver(n).is_some_and(|pin| {
                                    self.editable(pin_info(self.view.nl, pin).instance)
                                })
                        })
                })
            {
                continue;
            }
            seen.insert(net);
            net_entries.push((key, net));
        }
        // Liberty output checks do not necessarily include SDC input
        // drivers. Count actual rewirable loads on the port as well.
        for (&net, ports) in &self.model.ports {
            if let Some(port) = ports.iter().find(|p| p.direction == PortDir::Input)
                && self.data_net(net)
                && !seen.contains(&net)
                && self
                    .view
                    .nl
                    .net(net)
                    .is_ok_and(|n| n.pins.len() > self.default_max_fanout)
                && self.sinks(net).len() > self.default_max_fanout
            {
                net_entries.push((
                    (0, SessionNodeKey::PortBit(port.bit), LimitKind::MaxFanout),
                    net,
                ));
            }
        }
        if net_entries.is_empty() {
            return None;
        }
        Some(net_entries)
    }

    pub(super) fn drv_combined_batch(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
        guarded: bool,
    ) -> Vec<ProposalBatch> {
        // Resolve remaining hard violations after the wire pass before
        // consuming legal sites for purely preventive sizing.
        let reserve = if guarded && !self.checks.drvs.is_empty() {
            1.0
        } else {
            self.limits.slew_derate
        };
        let mut net_entries = self.drv_entries(reserve).unwrap_or_default();
        // A block output has fixed drive and can face a long detour
        // around obstructions. Isolate that load at the boundary, leaving
        // headroom for the wire between the pin and its first legal site.
        let mut stubs = BTreeSet::new();
        if !guarded && self.families.has_macros() && self.allow_new_cell {
            let present = net_entries.iter().map(|e| e.1).collect::<BTreeSet<_>>();
            for (net, _) in self.view.nl.nets() {
                if !self.data_net(net) || present.contains(&net) {
                    continue;
                }
                let Some(at) = self.driver_location(net) else {
                    continue;
                };
                let (key, cap) = if let Some(pin) = self.driver(net) {
                    let p = pin_info(self.view.nl, pin);
                    let Some(cap) = self.families.macro_cap(p.cell, p.pin) else {
                        continue;
                    };
                    (SessionNodeKey::Pin(pin), cap * 0.65)
                } else if let Some(port) = self
                    .model
                    .ports
                    .get(&net)
                    .and_then(|v| v.iter().find(|p| p.direction == PortDir::Input))
                {
                    (
                        SessionNodeKey::PortBit(port.bit),
                        self.long_wire_dbu as f64 * self.wire_rate(),
                    )
                } else {
                    continue;
                };
                let sinks = self.sinks(net);
                if sinks.is_empty() || sinks.len() > self.default_max_fanout {
                    continue;
                }
                let demand = steiner::load_pf(at, &self.loads(&sinks), self.wire_rate());
                if demand >= cap {
                    stubs.insert(net);
                    net_entries.push(((0, key, LimitKind::MaxCapacitance), net));
                }
            }
        }
        if net_entries.is_empty() {
            return Vec::new();
        };
        let variants = self.buffer_variants(Target::Drv(net_entries[0].0), 0.);
        let tree_fanout = self.default_max_fanout;
        let packed = packed_tree(self.model, tree_fanout);
        let wide = packed || tree_fanout > 8 && guarded;
        let electrical = !self.checks.drvs.is_empty();
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let mut batches = Vec::new();
        // 1. Try one combined batch fixing all disjoint violating nets simultaneously.
        let mut combined = Vec::new();
        let mut budget = max_new_cells;
        let first_target = Target::Drv(net_entries[0].0);
        let mut upsized_insts: rustc_hash::FxHashSet<String> = Default::default();
        let mut loads: FxHashMap<NetId, Demand> = Default::default();
        for corner in self.view.corners {
            for row in &corner.limits.rows {
                let slew_limit = row.limit * reserve;
                if !row.kind.is_drv()
                    || (row.slack >= 0.0
                        && (row.kind != LimitKind::MaxTransition || row.value <= slew_limit))
                {
                    continue;
                }
                if let Some(net) = self.net_of(self.view.keys[row.node.index()]) {
                    let demand = loads.entry(net).or_default();
                    match row.kind {
                        LimitKind::MaxTransition if row.limit > 0.0 => {
                            demand.slew_ratio = demand.slew_ratio.max(row.value / slew_limit)
                        }
                        LimitKind::MaxCapacitance => demand.cap_pf = demand.cap_pf.max(row.value),
                        LimitKind::MaxFanout => demand.fanout = demand.fanout.max(row.value),
                        _ => {}
                    }
                }
            }
        }
        let chains = guarded.then(|| {
            setup::chains::Chains::new(
                self.view.nl,
                self.model,
                self.families,
                self.limits.max_depth,
            )
        });
        for &(key, net) in &net_entries {
            let target = Target::Drv(key);
            let sinks = self.sinks(net);
            let headroom = |extra| {
                chains
                    .as_ref()
                    .is_none_or(|c| c.can_extend_branch(net, self.limits.max_depth, extra))
            };
            let split_load = wide
                && headroom(2)
                && (3..=tree_fanout).contains(&sinks.len())
                && self
                    .sized_buffer(
                        &variants,
                        &sinks,
                        self.driver_location(net).unwrap_or_else(|| center(&sinks)),
                    )
                    .is_none();
            if (sinks.len() > tree_fanout || split_load) && self.allow_new_cell {
                let tree = self.build_buffer_tree(
                    net,
                    &sinks,
                    &variants,
                    target,
                    &mut existing_nets,
                    sequence,
                    &mut budget,
                );
                if !tree.is_empty() {
                    combined.extend(tree);
                    continue;
                }
            }
            if let Some(driver) = self.driver(net) {
                let inst_name = pin_info(self.view.nl, driver).instance;
                let info = pin_info(self.view.nl, driver);
                // Upsizing a stacked gate can overload its predecessor.
                // Isolate the source on residual wide-tree violations.
                let isolate = guarded
                    && headroom(1)
                    && (electrical || packed && sinks.len() == 1)
                    && wide
                    && !sinks.is_empty()
                    && self.families.input_count(info.cell) >= 2;
                if !isolate
                    && !upsized_insts.contains(inst_name)
                    && self.editable(inst_name)
                    && let Some((family, rank)) = self.families.family(info.cell)
                    && let Some(up) = loads.get(&net).and_then(|d| {
                        d.sufficient(&family.variants[rank], &family.variants[rank + 1..])
                    })
                    && let Some(proposal) = self.resize(inst_name, up, Kind::Up, target)
                {
                    upsized_insts.insert(inst_name.to_owned());
                    combined.push(proposal);
                    continue;
                }
            }
            if !headroom(1) {
                continue;
            }
            // A top-level output cannot move to another net. After the first
            // wire pass, isolate a persistently overloaded output branch at
            // its driver. Re-buffering just the internal loads leaves the
            // entire wire to the boundary on the same weak cell.
            if guarded
                && budget > 0
                && self.allow_new_cell
                && self.limits.max_depth > 0
                && key.2 == LimitKind::MaxTransition
                && let Some(driver) = self.driver(net)
                && self.model.can_rewire(driver)
                // Port isolation leaves every internal load on the source
                // and adds the new buffer input. If full, split the internal
                // branch first. Count protected pins as well.
                && self.can_add_load(net, driver, 0)
                && self.editable(pin_info(self.view.nl, driver).instance)
                && let Some(ports) = self.model.ports.get(&net)
                && let Some(at) = self.driver_location(net)
                && let Some(index) =
                    output_drive(ports, at, self.wire_rate(), &self.drives(&variants))
            {
                let names = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                combined.push(self.isolate_output(net, at, variants[index], names, target));
                continue;
            }
            // Buffer a low-fanout primary-port or already-max-size cap/slew net only
            // when upsizing was not available.
            if !sinks.is_empty()
                && budget > 0
                && self.allow_new_cell
                && sinks.len() <= tree_fanout
                && let Some(variant) = self.sized_buffer(
                    &variants,
                    &sinks,
                    self.driver_location(net).unwrap_or_else(|| center(&sinks)),
                )
            {
                // Limit the first branch on a stacked driver. With no
                // padding, anchor a preventive edit at the driver so
                // legalizer displacement alone sets its stub length.
                let single = sinks.len() == 1
                    && wide
                    && (packed || guarded && electrical)
                    && self.driver(net).is_some_and(|p| {
                        self.families.input_count(pin_info(self.view.nl, p).cell) >= 3
                    });
                let variant = if single { variants[0] } else { variant };
                let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                let c_pos = center(&sinks);
                let place_pos = self.driver_location(net).map_or(c_pos, |d| {
                    if packed && single && electrical {
                        [d[0] + (c_pos[0] - d[0]) / 4, d[1] + (c_pos[1] - d[1]) / 4]
                    } else if stubs.contains(&net)
                        || wide && electrical && !single
                        || packed && single
                    {
                        d
                    } else {
                        midpoint(d, c_pos)
                    }
                });
                combined.push(Proposal {
                    edit: Edit::InsertBuffer {
                        net: self.view.nl.net_label(net),
                        cell: variant.name.clone(),
                        instance: inst.clone(),
                        net_out: wire,
                        sinks: self.sink_pins(&sinks),
                    },
                    place: Some(PlaceAt {
                        instance: inst,
                        master: variant.name.clone(),
                        anchor: cell_origin(place_pos, &self.model.masters[&variant.name]),
                    }),
                    kind: Kind::Buffer,
                    target,
                });
            }
        }
        if !combined.is_empty() {
            batches.push(ProposalBatch {
                proposals: combined,
                target: first_target,
            });
        }
        batches
    }

    pub(super) fn drv_fallback_batches(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
    ) -> Vec<ProposalBatch> {
        let Some(net_entries) = self.drv_entries(1.0) else {
            return Vec::new();
        };
        let variants = self.buffer_variants(Target::Drv(net_entries[0].0), 0.);
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let mut batches = Vec::new();
        // 2. Fallback: per-net spatial buffer trees for each high-fanout violating net.
        for &(key, net) in net_entries.iter().take(8) {
            let target = Target::Drv(key);
            let sinks = self.sinks(net);
            if sinks.len() > self.default_max_fanout && self.allow_new_cell {
                let tree = self.build_buffer_tree(
                    net,
                    &sinks,
                    &variants,
                    target,
                    &mut existing_nets,
                    sequence,
                    &mut max_new_cells.clone(),
                );
                if !tree.is_empty() {
                    batches.push(ProposalBatch {
                        proposals: tree,
                        target,
                    });
                }
            }
        }
        batches
    }

    pub(super) fn drv(&self) -> Vec<Proposal> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then_with(|| self.node_name(a.1).cmp(&self.node_name(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (&key, _) in list {
            let Some(net) = self
                .net_of(key.1)
                .filter(|&n| self.data_net(n) && seen.insert(n))
            else {
                continue;
            };
            let target = Target::Drv(key);
            if let Some(driver) = self.driver(net) {
                out.extend(self.upsizes(driver, target));
            }
            if self.allow_new_cell {
                let mut sinks = self.sinks(net);
                if sinks.len() <= self.default_max_fanout {
                    spatial_sort(&mut sinks);
                    self.buffers(net, &sinks, target, &mut out);
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}
fn sink_name(sink: &Sink) -> (&str, &str) {
    match sink {
        Sink::Pin { instance, pin } => (instance, pin),
        Sink::Port { port } => ("", port),
    }
}

#[derive(Default)]
struct Demand {
    cap_pf: f64,
    fanout: f64,
    slew_ratio: f64,
}

impl Demand {
    /// Family order is increasing Liberty drive. Use the worst load and
    /// slew ratio across corners, then validate the proposed size by STA.
    fn sufficient<'a>(&self, old: &Variant, larger: &'a [Variant]) -> Option<&'a Variant> {
        larger.iter().find(|v| {
            v.max_cap.is_none_or(|c| c >= self.cap_pf)
                && v.max_fanout.is_none_or(|f| f >= self.fanout)
                && v.drive
                    .zip(old.drive)
                    .is_none_or(|(new, prev)| new >= prev * self.slew_ratio)
        })
    }
}

pub(super) fn retry_guard(
    mut batch: ProposalBatch,
    nl: &GateNetlist,
    after: &Checks,
    before: &Checks,
) -> Option<ProposalBatch> {
    let mut bad = BTreeSet::new();
    let mut rejected = BTreeSet::new();
    for (&key, &slack) in &after.drvs {
        if before.drvs.get(&key).is_some_and(|&old| slack >= old) {
            continue;
        }
        if let SessionNodeKey::Pin(pin) = key.1
            && let Ok(p) = nl.pin(pin)
            && let Ok(inst) = nl.instance(p.inst)
        {
            rejected.insert(nl.resolve(inst.name));
            for &ip in &inst.connected {
                if let Some(Conn::Net(n)) = nl.pin(ip).ok()?.conn {
                    bad.insert(nl.net_label(n));
                }
            }
        }
    }
    for p in &batch.proposals {
        if let Edit::InsertBuffer {
            net,
            instance,
            net_out,
            ..
        } = &p.edit
            && (bad.contains(net_out) || rejected.contains(instance.as_str()))
        {
            bad.insert(net.clone());
        }
    }
    let old_len = batch.proposals.len();
    batch.proposals.retain(|p| match &p.edit {
        Edit::InsertBuffer { net,.. } => !bad.contains(net),
        Edit::Resize { instance,.. } => !rejected.contains(instance.as_str()) &&
            nl.find_instance(instance).and_then(|id| nl.instance(id).ok()).is_some_and(|inst| {
                !inst.connected.iter().any(|&ip| nl.pin(ip).ok().is_some_and(|p| matches!(p.conn, Some(Conn::Net(n)) if bad.contains(&nl.net_label(n)))))
            }),
        _ => true,
    });
    (!batch.proposals.is_empty() && batch.proposals.len() < old_len).then_some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_isolation_checks_transition_load_at_legal_fanout() {
        // Three sinks and the source pin become four loads on isolation.
        // The isolator input pushes the retained tree over its slew budget.
        let split = |pins, limit, slew, isolator| {
            split_output(pins, 6, limit, slew, 0.050, || 0.048 + isolator)
        };
        assert!(output_fits(4, 6, Some(4.0)));
        assert!(split(4, Some(4.0), 1.2, 0.003));
        assert!(split(6, None, 1.2, 0.003));
        assert!(!split(4, Some(4.0), 1.2, 0.001));
        assert!(!split(4, Some(4.0), 1.0, 0.003));
        assert!(!split(4, Some(5.0), 1.2, 0.003));
        assert!(split(5, Some(4.0), 0.9, 0.001));
    }

    #[test]
    fn overloaded_branch_splits_and_packed_trees_keep_diode_headroom() {
        assert_eq!(branch_fanout(16, 11, false), 6);
        assert_eq!(branch_fanout(16, 32, true), 15);
        assert_eq!(branch_fanout(16, 32, false), 16);
        assert_eq!(branch_fanout(8, 32, true), 8);
        assert_eq!(branch_fanout(1, 2, true), 1);
    }

    #[test]
    fn congested_wire_reserve_targets_long_single_load_stacks() {
        assert!(dense_branch(true, 1, 2, 65.0, 0.86));
        assert!(!dense_branch(true, 1, 2, 65.0, 0.85));
        assert!(!dense_branch(true, 1, 2, 64.9, 0.9));
        assert!(!dense_branch(true, 2, 2, 100.0, 0.9));
        assert!(!dense_branch(false, 1, 2, 100.0, 0.9));
        assert!(!dense_branch(true, 1, 1, 100.0, 0.9));
    }

    #[test]
    fn dense_stacks_reserve_transition_margin_for_one_or_two_receivers() {
        assert!(dense_branch(true, 1, 3, 100.0, 0.74));
        assert!(dense_branch(true, 2, 4, 150.0, 0.98));
        assert!(!dense_branch(true, 2, 3, 100.0, 0.70));
        assert!(!dense_branch(true, 2, 3, 64.9, 0.98));
        assert!(!dense_branch(true, 3, 4, 150.0, 0.98));
        assert!(!dense_branch(true, 0, 4, 150.0, 0.98));
        assert!(!dense_branch(false, 1, 3, 100.0, 0.98));
        assert!(!dense_branch(false, 2, 4, 150.0, 0.98));
        assert!(dense_branch(true, 6, 2, 25.0, 0.96));
        assert!(!dense_branch(true, 6, 2, 25.0, 0.85));
        assert!(!dense_branch(false, 6, 2, 25.0, 0.96));
        assert!(!dense_branch(true, 6, 1, 25.0, 0.96));
    }

    #[test]
    fn distributed_drive_estimate_is_bounded_and_never_relaxes_the_target() {
        let ratio =
            |slew, wire, nominal| distributed_slew_ratio(slew, wire, 1., nominal, 0.35, 0.62);
        assert_eq!(ratio(0.90, 0.90, 0.18), 0.90);
        assert_eq!(ratio(0.85, 0.94, 0.18), 0.85);
        assert_eq!(ratio(0.93, 0.94, 0.40), 0.93);
        assert_eq!(ratio(0.93, 0.94, 0.0), 0.93);
        assert!((ratio(0.93, 0.94, 0.18) - 0.93 / 0.62).abs() < 1e-12);
    }

    #[test]
    fn wire_margin_is_not_compounded_with_transition_derating() {
        assert_eq!(wire_slew_target(1.0), 0.75);
        assert_eq!(wire_slew_target(0.81), 0.75);
        assert_eq!(wire_slew_target(0.65), 0.65);
    }

    #[test]
    fn output_isolation_reserves_one_local_fanout_slot() {
        assert!(!output_fits(9, 8, None));
        assert!(output_fits(8, 8, Some(8.)));
        assert!(!output_fits(8, 16, Some(7.)));
    }

    #[test]
    fn output_branch_needs_a_single_located_output_and_adequate_drive() {
        let mut port = crate::model::PortTerminal {
            name: "z".into(),
            direction: PortDir::Output,
            at: Some([10, 20]),
            physical_pin: 0,
            bit: 0,
        };
        let drives = [0.02, 0.04].map(|capacity_pf| steiner::Drive {
            input_pf: 0.001,
            capacity_pf,
            fanout: 4,
        });
        let pick = |p: &[_]| output_drive(p, [0, 0], 0.001, &drives);
        assert_eq!(pick(&[port.clone()]), Some(1));
        assert_eq!(pick(&[port.clone(), port.clone()]), None);
        port.at = Some([40, 40]);
        assert_eq!(pick(&[port.clone()]), None);
        port.at = None;
        assert_eq!(pick(&[port.clone()]), None);
        port.at = Some([0, 5]);
        port.direction = PortDir::Input;
        assert_eq!(pick(&[port]), None);
    }

    #[test]
    fn selects_smallest_drive_meeting_all_three_limits() {
        let cell = |drive: f64| Variant {
            name: format!("buf_{drive}"),
            area: drive,
            leakage: None,
            drive: Some(drive),
            delay_ns: None,
            max_cap: Some(0.1 * drive),
            max_fanout: Some(2.0 * drive),
        };
        let larger = [cell(2.0), cell(4.0), cell(8.0)];
        for demand in [
            Demand {
                cap_pf: 0.21,
                ..Default::default()
            },
            Demand {
                fanout: 5.0,
                ..Default::default()
            },
            Demand {
                slew_ratio: 2.1,
                ..Default::default()
            },
        ] {
            assert_eq!(
                demand.sufficient(&cell(1.0), &larger).unwrap().drive,
                Some(4.0)
            );
        }
    }
}

#[test]
fn live_worst_slack_window_includes_boundary_and_excludes_unconstrained_pins() {
    assert!(in_window(-0.2, -0.5));
    assert!(!in_window(-0.199, -0.5));
    assert!(in_window(1.2, 1.0));
    assert!(!in_window(1.2, 0.8));
    assert!(!in_window(f64::INFINITY, 0.0));
    assert!(!in_window(0.0, f64::INFINITY));
}
