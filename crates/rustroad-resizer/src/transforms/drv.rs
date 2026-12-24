// SPDX-License-Identifier: Apache-2.0
//! Electrical limits, spatial buffer trees and long-wire protection.
use super::*;
type DrvEntry = ((usize, SessionNodeKey, LimitKind), NetId);
type DrvPolicy<'a> = (
    Vec<DrvEntry>,
    Vec<&'a Variant>,
    Option<&'a Variant>,
    Option<&'a Variant>,
    usize,
);

impl Planner<'_> {
    fn fresh_name_pair(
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

    fn buffer_input_pin(&self, master_name: &str) -> Option<&str> {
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

    /// Build a spatial balanced multi-level buffer tree for a high-fanout/high-cap
    /// net in a single atomic batch of `Edit::InsertBuffer` operations.
    #[allow(clippy::too_many_arguments)]
    fn build_buffer_tree(
        &self,
        net: NetId,
        sinks: &[PlacedSink],
        variant: &Variant,
        root_variant: Option<&Variant>,
        max_fanout: usize,
        target: Target,
        existing_nets: &mut rustc_hash::FxHashSet<String>,
        sequence: &mut usize,
        budget: &mut usize,
    ) -> Vec<Proposal> {
        let initial_budget = *budget;
        if max_fanout < 2 {
            return Vec::new();
        }
        let Some(in_pin) = self.buffer_input_pin(&variant.name) else {
            return Vec::new();
        };
        let in_pin = in_pin.to_owned();
        let net_name = self.view.nl.net_label(net);
        let master = &self.model.masters[&variant.name];
        let driver_at = self.driver_location(net);

        // Current frontier items waiting to be driven by `net`: (Sink, [x, y]).
        let mut frontier: Vec<(Sink, [i64; 2])> = sinks
            .iter()
            .map(|s| {
                let info = pin_info(self.view.nl, s.pin);
                (
                    Sink::Pin {
                        instance: info.instance.to_owned(),
                        pin: info.pin.to_owned(),
                    },
                    s.at,
                )
            })
            .collect();
        let mut proposals = Vec::new();
        while frontier.len() > max_fanout && *budget > 0 {
            // Minimal partial split: whenever `frontier.len() <= max_fanout * max_fanout`,
            // `k = ceil((S - F) / (F - 1))` buffers is the exact minimum needed. Partition
            // ALL sinks spatially into `k + 1` compact clusters (avoiding hollow rings around
            // the driver!), keep the cluster closest to the driver directly on the driver
            // (trimmed to `keep_direct = F - k`), and buffer the remaining `k` compact clusters.
            if max_fanout >= 2 && frontier.len() <= max_fanout.saturating_mul(max_fanout) {
                let k = (frontier.len() - max_fanout).div_ceil(max_fanout - 1);
                if k > *budget {
                    break;
                }
                let keep_direct = max_fanout - k;
                let ref_pt = driver_at.unwrap_or_else(|| {
                    let mut xs: Vec<i64> = frontier.iter().map(|(_, at)| at[0]).collect();
                    let mut ys: Vec<i64> = frontier.iter().map(|(_, at)| at[1]).collect();
                    [
                        *xs.select_nth_unstable(frontier.len() / 2).1,
                        *ys.select_nth_unstable(frontier.len() / 2).1,
                    ]
                });
                let (mut direct_sinks, mut clusters) = if keep_direct == 0 {
                    (Vec::new(), spatial_partition_k(&frontier, k, max_fanout))
                } else {
                    let mut all_clusters = spatial_partition_k(&frontier, k + 1, max_fanout);
                    let direct_idx = all_clusters
                        .iter()
                        .enumerate()
                        .min_by_key(|&(idx, c)| {
                            let mut xs: Vec<i64> = c.iter().map(|(_, at)| at[0]).collect();
                            let mut ys: Vec<i64> = c.iter().map(|(_, at)| at[1]).collect();
                            let cx = *xs.select_nth_unstable(c.len() / 2).1;
                            let cy = *ys.select_nth_unstable(c.len() / 2).1;
                            (distance(ref_pt, [cx, cy]), c.len(), idx)
                        })
                        .map_or(0, |(idx, _)| idx);
                    let mut direct = all_clusters.remove(direct_idx);
                    if direct.len() > keep_direct {
                        direct.sort_by(|a, b| {
                            distance(ref_pt, a.1)
                                .cmp(&distance(ref_pt, b.1))
                                .then_with(|| sink_name(&a.0).cmp(&sink_name(&b.0)))
                        });
                        let overflow: Vec<_> = direct.drain(keep_direct..).collect();
                        let centroids: Vec<[i64; 2]> = all_clusters
                            .iter()
                            .map(|c| {
                                let mut xs: Vec<i64> = c.iter().map(|(_, at)| at[0]).collect();
                                let mut ys: Vec<i64> = c.iter().map(|(_, at)| at[1]).collect();
                                [
                                    *xs.select_nth_unstable(c.len() / 2).1,
                                    *ys.select_nth_unstable(c.len() / 2).1,
                                ]
                            })
                            .collect();
                        for item in overflow {
                            if let Some((best_c, _)) = all_clusters
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| c.len() < max_fanout)
                                .min_by_key(|&(ci, c)| {
                                    (distance(item.1, centroids[ci]), c.len(), ci)
                                })
                            {
                                all_clusters[best_c].push(item);
                            } else {
                                direct.push(item);
                            }
                        }
                    }
                    (direct, all_clusters)
                };
                clusters.retain(|c| !c.is_empty());
                if clusters.len() > *budget {
                    break;
                }
                for cluster in clusters {
                    let place_pos = cluster_buffer_pos(&cluster, driver_at);
                    let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                    *budget -= 1;
                    let mut sink_list: Vec<Sink> = cluster.into_iter().map(|(s, _)| s).collect();
                    sink_list.sort_by(|a, b| sink_name(a).cmp(&sink_name(b)));
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: net_name.clone(),
                            cell: variant.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: sink_list,
                        },
                        place: Some(PlaceAt {
                            instance: inst.clone(),
                            master: variant.name.clone(),
                            anchor: cell_origin(place_pos, master),
                        }),
                        kind: Kind::Buffer,
                        target,
                    });
                    direct_sinks.push((
                        Sink::Pin {
                            instance: inst,
                            pin: in_pin.clone(),
                        },
                        place_pos,
                    ));
                }
                frontier = direct_sinks;
                break;
            }
            let k = frontier.len().div_ceil(max_fanout);
            let clusters = spatial_partition_k(&frontier, k, max_fanout);
            if clusters.len() > *budget {
                break;
            }
            let mut next_frontier = Vec::with_capacity(clusters.len());
            for cluster in clusters {
                let place_pos = cluster_buffer_pos(&cluster, driver_at);
                let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                *budget -= 1;
                let mut sink_list: Vec<Sink> = cluster.into_iter().map(|(s, _)| s).collect();
                sink_list.sort_by(|a, b| sink_name(a).cmp(&sink_name(b)));
                proposals.push(Proposal {
                    edit: Edit::InsertBuffer {
                        net: net_name.clone(),
                        cell: variant.name.clone(),
                        instance: inst.clone(),
                        net_out: wire,
                        sinks: sink_list,
                    },
                    place: Some(PlaceAt {
                        instance: inst.clone(),
                        master: variant.name.clone(),
                        anchor: cell_origin(place_pos, master),
                    }),
                    kind: Kind::Buffer,
                    target,
                });
                next_frontier.push((
                    Sink::Pin {
                        instance: inst,
                        pin: in_pin.clone(),
                    },
                    place_pos,
                ));
            }
            frontier = next_frontier;
        }
        if frontier.len() > max_fanout {
            *budget = initial_budget;
            return Vec::new();
        }
        // Protect weak or primary-input roots on wide multi-branch trees:
        // - If a cell driver can simply be upsized to >= 0.6 pF drive, upsize it in place
        //   (0 extra cells, 0 extra trunk wire!).
        // - Otherwise (primary input port like reset_n, or weak un-upsizable driver on a
        //   trunk >= long_wire_dbu), insert one strong root buffer right next to the source:
        //   this gives 4x capacitance headroom AND protects primary-input ports against
        //   long metal antenna ratios by isolating the port to a short local stub.
        if !proposals.is_empty()
            && let Some(d_pos) = driver_at
            && frontier.len() >= 2
        {
            let (mut lx, mut ux, mut ly, mut uy) = (d_pos[0], d_pos[0], d_pos[1], d_pos[1]);
            for &(_, at) in &frontier {
                lx = lx.min(at[0]);
                ux = ux.max(at[0]);
                ly = ly.min(at[1]);
                uy = uy.max(at[1]);
            }
            let hpwl_dbu = ux.abs_diff(lx).saturating_add(uy.abs_diff(ly));
            if hpwl_dbu >= self.long_wire_dbu {
                let mut root_handled = false;
                if let Some(driver) = self.driver(net) {
                    let info = pin_info(self.view.nl, driver);
                    if let Some((family, rank)) = self.families.family(info.cell)
                        && (family.variants[rank].max_cap.is_some_and(|c| c >= 0.6)
                            || (self.editable(info.instance)
                                && family.variants[rank + 1..]
                                    .iter()
                                    .any(|v| v.max_cap.is_some_and(|c| c >= 0.6))))
                    {
                        // Existing cell already has >= 0.6 pF drive or can be upsized
                        // in place by `long_wire_guard_batch` (0 extra cells/wire).
                        root_handled = true;
                    }
                }
                if !root_handled
                    && *budget > 0
                    && let Some(rv) = root_variant
                {
                    let r_master = &self.model.masters[&rv.name];
                    let (inst, wire) = self.fresh_name_pair(existing_nets, sequence);
                    *budget -= 1;
                    // For primary-input ports at the die perimeter (outside core rows),
                    // clamp the port coordinate onto the frontier's core bounding box so
                    // legalization always lands inside a valid row close to the port.
                    let root_anchor = if self.driver(net).is_some() {
                        d_pos
                    } else {
                        let core = self.legal.core_area();
                        [
                            d_pos[0].clamp(core.lx, core.ux),
                            d_pos[1].clamp(core.ly, core.uy),
                        ]
                    };
                    let mut sink_list: Vec<Sink> = frontier.into_iter().map(|(s, _)| s).collect();
                    sink_list.sort_by(|a, b| sink_name(a).cmp(&sink_name(b)));
                    proposals.push(Proposal {
                        edit: Edit::InsertBuffer {
                            net: net_name,
                            cell: rv.name.clone(),
                            instance: inst.clone(),
                            net_out: wire,
                            sinks: sink_list,
                        },
                        place: Some(PlaceAt {
                            instance: inst,
                            master: rv.name.clone(),
                            anchor: cell_origin(root_anchor, r_master),
                        }),
                        kind: Kind::Buffer,
                        target,
                    });
                }
            }
        }
        proposals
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
    ) -> Option<ProposalBatch> {
        let mut existing_nets: rustc_hash::FxHashSet<String> = self
            .view
            .nl
            .nets()
            .filter_map(|(_, net)| net.name.map(|s| self.view.nl.resolve(s).to_owned()))
            .collect();
        let all_buffers: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some() && self.allowed_variant(v, Target::LongWire))
            .collect();
        let nom_cap = all_buffers
            .iter()
            .filter_map(|v| v.max_cap)
            .filter(|&c| c.is_finite() && c > 0.0)
            .fold(f64::INFINITY, f64::min);
        let nom_cap = if nom_cap.is_finite() { nom_cap } else { 0.3 };
        let buf_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 1.8))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or_else(|| {
                all_buffers
                    .iter()
                    .copied()
                    .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            });
        let strong_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 3.5))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or(buf_variant);
        let per_sink_cap = 0.008 * (nom_cap / 0.3).clamp(0.35, 1.0);
        let tree_fanout = self.default_max_fanout;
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
        for (_, net) in nets {
            let sinks = self.sinks(net);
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
                    && let Some(bv) = buf_variant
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
                                bv,
                                strong_variant,
                                tree_fanout,
                                Target::LongWire,
                                &mut existing_nets,
                                sequence,
                                &mut budget,
                            );
                            proposals.extend(tree);
                        } else {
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
                .unwrap_or(nom_cap);
            // Short low-fanout wires have negligible post-route coupling overhead
            // relative to pre-route STA, which already verified exact Liberty cap/slew.
            let slew_ratio = slew.get(&net).copied().unwrap_or_default() / 0.75;
            let flat_cap_lib = cur_cap >= 0.20;
            if slew_ratio <= 1.0
                && sinks.len() < 4
                && span_um < if flat_cap_lib { 50.0 } else { 65.0 }
            {
                continue;
            }
            let wire_pf_per_um = self.limits.long_wire_cap_ff_per_um / 1000.0;
            let est_cap_pf = span_um * wire_pf_per_um + sinks.len() as f64 * per_sink_cap;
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
            let safe_fraction = if input_count >= 3 && cur_cap >= 0.20 {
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
            if slew_ratio <= 1.0 && est_cap_pf <= safe_fraction * cur_cap {
                continue;
            }
            let needed_cap = est_cap_pf / safe_fraction;
            let buf_cap = buf_variant.and_then(|v| v.max_cap).unwrap_or(nom_cap * 2.0);
            if let Some((family, rank)) = family_info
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
                // Choose buffer drive based on actual buffer load capacity (0.62 * buf_cap),
                // NOT the weak 3-input gate's `needed_cap`, so compact 2x buffers are used
                // instead of wide 4x+ buffers whose dense internal Metal1 OBS causes congestion.
                && let Some(bv) = if est_cap_pf > 0.62 * buf_cap {
                    strong_variant
                } else {
                    buf_variant
                }
            {
                if slew_ratio > 1.0
                    || bv.max_cap.unwrap_or(nom_cap * 2.0) > cur_cap * 1.1
                    || input_count >= 3
                {
                    let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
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

    fn drv_entries_and_policy(&self) -> Option<DrvPolicy<'_>> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        if list.is_empty() {
            return None;
        }
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then(key_order(a.1).cmp(&key_order(b.1)))
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        let first_key = *list[0].0;
        let first_target = Target::Drv(first_key);
        let variants = self.buffer_variants(first_target, 0.0);
        let all_buffers: Vec<_> = self
            .families
            .buffers()
            .filter(|v| v.delay_ns.is_some() && self.allowed_variant(v, Target::LongWire))
            .collect();
        // Prefer the smallest-area buffer with >= ~2x nominal drive (e.g.
        // sg13g2_buf_2 on IHP, sky130_fd_sc_hd__buf_2 on SKY130) for fanout
        // trees, avoiding weak 1x and giant 8x/16x cells.
        let nom_cap = all_buffers
            .iter()
            .filter_map(|v| v.max_cap)
            .filter(|&c| c.is_finite() && c > 0.0)
            .fold(f64::INFINITY, f64::min);
        let nom_cap = if nom_cap.is_finite() { nom_cap } else { 0.3 };
        let tree_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 1.8))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or_else(|| variants.get(variants.len() / 2).copied())
            .or_else(|| variants.first().copied());
        let root_variant = all_buffers
            .iter()
            .copied()
            .filter(|v| v.max_cap.is_some_and(|c| c >= nom_cap * 3.5))
            .min_by(|a, b| a.area.total_cmp(&b.area).then(a.name.cmp(&b.name)))
            .or(tree_variant);
        let raw_fanout = tree_variant
            .and_then(|v| v.max_fanout)
            .filter(|&f| f.is_finite() && f >= 2.0)
            .map_or(self.default_max_fanout, |f| {
                (f.floor() as usize).min(self.default_max_fanout)
            })
            .clamp(2, 16);
        let tree_fanout = raw_fanout;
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
        for (&key, _) in list {
            let Some(net) = self.net_of(key.1) else {
                continue;
            };
            if !self.data_net(net) || seen.contains(&net) {
                continue;
            }
            if key.2 == LimitKind::MaxTransition
                && !non_slew.contains(&net)
                && let Some(driver) = self.driver(net)
                && let Ok(pin) = self.view.nl.pin(driver)
                && let Ok(inst) = self.view.nl.instance(pin.inst)
                && inst.connected.iter().any(|&p| {
                    pin_info(self.view.nl, p).direction == PinDir::Input
                        && self
                            .net_of(SessionNodeKey::Pin(p))
                            .is_some_and(|n| slow.contains(&(key.0, n)))
                })
            {
                continue;
            }
            seen.insert(net);
            net_entries.push((key, net));
        }
        if net_entries.is_empty() {
            return None;
        }
        Some((
            net_entries,
            variants,
            tree_variant,
            root_variant,
            tree_fanout,
        ))
    }

    pub(super) fn drv_combined_batch(
        &self,
        sequence: &mut usize,
        max_new_cells: usize,
    ) -> Vec<ProposalBatch> {
        let Some((net_entries, _variants, tree_variant, root_variant, tree_fanout)) =
            self.drv_entries_and_policy()
        else {
            return Vec::new();
        };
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
                if row.slack >= 0.0 || !row.kind.is_drv() {
                    continue;
                }
                if let Some(net) = self.net_of(self.view.keys[row.node.index()]) {
                    let demand = loads.entry(net).or_default();
                    match row.kind {
                        LimitKind::MaxTransition if row.limit > 0.0 => {
                            demand.slew_ratio = demand.slew_ratio.max(row.value / row.limit)
                        }
                        LimitKind::MaxCapacitance => demand.cap_pf = demand.cap_pf.max(row.value),
                        LimitKind::MaxFanout => demand.fanout = demand.fanout.max(row.value),
                        _ => {}
                    }
                }
            }
        }
        for &(key, net) in &net_entries {
            let target = Target::Drv(key);
            let sinks = self.sinks(net);
            if sinks.len() > tree_fanout
                && let Some(variant) = tree_variant
                && self.allow_new_cell
            {
                let tree = self.build_buffer_tree(
                    net,
                    &sinks,
                    variant,
                    root_variant,
                    tree_fanout,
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
                if !upsized_insts.contains(inst_name)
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
            // Buffer a low-fanout primary-port or already-max-size cap/slew net only
            // when upsizing was not available.
            if !sinks.is_empty()
                && budget > 0
                && self.allow_new_cell
                && let Some(variant) = tree_variant
            {
                let (inst, wire) = self.fresh_name_pair(&mut existing_nets, sequence);
                budget -= 1;
                let c_pos = center(&sinks);
                let place_pos = self
                    .driver_location(net)
                    .map_or(c_pos, |d| midpoint(d, c_pos));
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
        let Some((net_entries, variants, tree_variant, root_variant, tree_fanout)) =
            self.drv_entries_and_policy()
        else {
            return Vec::new();
        };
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
            if sinks.len() > tree_fanout && self.allow_new_cell {
                for variant in [tree_variant, variants.first().copied()]
                    .into_iter()
                    .flatten()
                    .take(2)
                {
                    let mut per_net_budget = max_new_cells;
                    let tree = self.build_buffer_tree(
                        net,
                        &sinks,
                        variant,
                        root_variant,
                        tree_fanout,
                        target,
                        &mut existing_nets,
                        sequence,
                        &mut per_net_budget,
                    );
                    if !tree.is_empty() {
                        batches.push(ProposalBatch {
                            proposals: tree,
                            target,
                        });
                    }
                }
            }
        }
        batches
    }

    pub(super) fn drv(&self) -> Vec<Proposal> {
        let mut list: Vec<_> = self.checks.drvs.iter().collect();
        list.sort_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then(key_order(a.1).cmp(&key_order(b.1)))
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
                spatial_sort(&mut sinks);
                if sinks.len() <= 1 {
                    self.buffers(net, &sinks, target, &mut out);
                } else {
                    let [far, near] = spatial_halves(&sinks, self.driver_location(net));
                    self.buffers(net, far, target, &mut out);
                    self.buffers(net, near, target, &mut out);
                    for half in [far, near] {
                        if half.len() > 1 {
                            self.buffers(net, &half[..half.len() / 2], target, &mut out);
                        }
                    }
                }
            }
            if out.len() >= self.limits.max_candidates_per_pass {
                break;
            }
        }
        out
    }
}
/// Steiner-friendly buffer position for a sink cluster: midpoint between the
/// driver's projection onto the cluster bounding box (minimum trunk wire with
/// zero extra cluster HPWL) and the cluster median (spreads nearby buffers).
fn cluster_buffer_pos(cluster: &[(Sink, [i64; 2])], driver_at: Option<[i64; 2]>) -> [i64; 2] {
    let mut xs: Vec<i64> = cluster.iter().map(|(_, at)| at[0]).collect();
    let mut ys: Vec<i64> = cluster.iter().map(|(_, at)| at[1]).collect();
    let (mut lx, mut ux, mut ly, mut uy) = (i64::MAX, i64::MIN, i64::MAX, i64::MIN);
    for &(_, at) in cluster {
        lx = lx.min(at[0]);
        ux = ux.max(at[0]);
        ly = ly.min(at[1]);
        uy = uy.max(at[1]);
    }
    let mid_x = *xs.select_nth_unstable(cluster.len() / 2).1;
    let mid_y = *ys.select_nth_unstable(cluster.len() / 2).1;
    let med = [mid_x, mid_y];
    match driver_at {
        Some(d) => {
            let clamped = [d[0].clamp(lx, ux), d[1].clamp(ly, uy)];
            midpoint(clamped, med)
        }
        None => med,
    }
}

/// Balanced `k`-way KD-tree spatial partition into exactly `k` clusters,
/// each of size at most `max_chunk` (eliminates power-of-2 cluster inflation).
fn spatial_partition_k(
    items: &[(Sink, [i64; 2])],
    k: usize,
    max_chunk: usize,
) -> Vec<Vec<(Sink, [i64; 2])>> {
    if k <= 1 || items.len() <= max_chunk {
        return vec![items.to_vec()];
    }
    let mut work = items.to_vec();
    let spans = [0, 1].map(|axis| {
        let (lo, hi) = work
            .iter()
            .map(|(_, at)| at[axis])
            .fold((i64::MAX, i64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        hi.abs_diff(lo)
    });
    let axis = usize::from(spans[1] > spans[0]);
    work.sort_by(|a, b| {
        a.1[axis]
            .cmp(&b.1[axis])
            .then(a.1[1 - axis].cmp(&b.1[1 - axis]))
            .then_with(|| sink_name(&a.0).cmp(&sink_name(&b.0)))
    });
    let left_k = k / 2;
    let right_k = k - left_k;
    let lo_mid = work
        .len()
        .saturating_sub(right_k.saturating_mul(max_chunk))
        .max(1);
    let hi_mid = left_k.saturating_mul(max_chunk).min(work.len() - 1);
    let mid = ((work.len() * left_k) / k).clamp(lo_mid, hi_mid);
    let right = work.split_off(mid);
    let mut out = spatial_partition_k(&work, left_k, max_chunk);
    out.extend(spatial_partition_k(&right, right_k, max_chunk));
    out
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
