// SPDX-License-Identifier: Apache-2.0
//! Structural bridge from the validated workspace connectivity to RustSTA.
use crate::legalize::{Legalizer, PlacementEdit};
use crate::{Error, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use rusteda_core::names;
use rusteda_core::netlist::{Conn, GateNetlist, InstId, NetId, PinDir, PinId, PortDir};
use rustroad_core::connectivity::{Direction, Geometry, Master, PinOwner};
use rustroad_formats::verilog::{self, Expr};
use rustroad_workspace::pdk::PhysicalBundle;
use rustroad_workspace::resize::Changes;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub(crate) struct PortTerminal {
    pub name: String,
    pub direction: PortDir,
    pub at: Option<[i64; 2]>,
    pub physical_pin: u32,
    pub bit: u32,
}

pub(crate) struct Model<'a> {
    pub bundle: &'a PhysicalBundle,
    pub masters: BTreeMap<String, Master>,
    pub initial_nets: Vec<Option<NetId>>,
    pub activity: FxHashMap<NetId, u64>,
    pub ports: BTreeMap<NetId, Vec<PortTerminal>>,
    pub physical_pin: FxHashMap<PinId, u32>,
    rewirable_pins: FxHashSet<PinId>,
    initial_pin_nets: FxHashMap<PinId, NetId>,
    wires: FxHashMap<NetId, Expr>,
    offsets: BTreeMap<String, BTreeMap<String, [i64; 2]>>,
    pub protected_cells: BTreeSet<String>,
    pub protected_nets: BTreeSet<NetId>,
    pub clock_leaves: BTreeSet<String>,
    pub(crate) reserved_names: FxHashSet<String>,
}

impl<'a> Model<'a> {
    pub fn from_bundle(
        bundle: &'a PhysicalBundle,
        masters: BTreeMap<String, Master>,
    ) -> Result<(Self, GateNetlist)> {
        let c = &bundle.connectivity;
        let mut netlist = GateNetlist::new(&bundle.netlist.module)?;
        let classes = c.net_classes();
        // Lookup-only indices. Graph and output order follow the original
        // AST and linked terminal lists, never hash table traversal.
        let mut reserved_names = FxHashSet::default();
        let mut aliases = FxHashMap::default();
        let mut port_bit = BTreeMap::new();
        for (i, p) in bundle.netlist.ports.iter().enumerate() {
            let dir = match p.direction {
                verilog::Direction::Input => PortDir::Input,
                verilog::Direction::Output => PortDir::Output,
                // Inouts are only legal on non-digital nets. An isolated
                // inout is both driver and load in STA and would require a
                // fictitious SPEF tree even without instance connections.
                verilog::Direction::Inout => {
                    reserved_names.insert(names::escape_segment(&p.name));
                    continue;
                }
            };
            let name = names::escape_segment(&p.name);
            let port = netlist.add_port(&name, dir, range(p.range)?)?;
            let position = (port_bit.len()) as u32;
            for (j, (&id, bit)) in netlist.ports()[port]
                .bits
                .iter()
                .zip(&c.ports[i].bits)
                .enumerate()
            {
                aliases.insert(bit.clone(), (id, expression(&p.name, p.range, j)));
                port_bit.insert((i as u32, j as u32), (position + j as u32, dir));
            }
        }
        for w in &bundle.netlist.wires {
            let name = names::escape_segment(&w.name);
            match range(w.range)? {
                None => {
                    let id = netlist.add_net(Some(&name), None)?;
                    aliases.insert(w.name.clone(), (id, Expr::Ident(w.name.clone())));
                }
                Some((msb, lsb)) => {
                    let width = msb.abs_diff(lsb) + 1;
                    for k in 0..width {
                        let expr = expression(&w.name, w.range, k as usize);
                        let Expr::BitSelect { index, .. } = expr else {
                            unreachable!()
                        };
                        let id = netlist.add_net(Some(&name), Some(index as i32))?;
                        aliases.insert(format!("{}[{index}]", w.name), (id, expr));
                    }
                }
            }
        }
        let mut initial_nets = Vec::with_capacity(c.nets.len());
        let mut wires = FxHashMap::default();
        // The digital timing/repair graph ends at analog and resolved
        // terminals. finish() applies edits to the original physical AST,
        // preserving every electrical connection omitted from this graph.
        for (n, class) in c.nets.iter().zip(&classes) {
            let rep = class.is_digital().then(|| aliases.get(&n.name)).flatten();
            initial_nets.push(rep.map(|p| p.0));
            if let Some((id, expr)) = rep {
                wires.insert(*id, expr.clone());
                // Both workspace and RustSTA collapse this equivalence class.
                // Keep all declared names available for SDC object selection.
                for (other, _) in n.aliases.iter().filter_map(|a| aliases.get(a)) {
                    if id != other {
                        netlist.add_assign(*other, Conn::Net(*id))?;
                    }
                }
            }
        }

        let mut offsets = BTreeMap::new();
        for m in masters.values() {
            let mut offsets_for_master = BTreeMap::new();
            for pin in &m.pins {
                let mut bounds = None::<([i64; 2], [i64; 2])>;
                let mut extend = |at: [i64; 2]| {
                    let (lo, hi) = bounds.get_or_insert((at, at));
                    for axis in 0..2 {
                        lo[axis] = lo[axis].min(at[axis]);
                        hi[axis] = hi[axis].max(at[axis]);
                    }
                };
                for shape in pin.ports.iter().flatten() {
                    match shape {
                        Geometry::Rect {
                            rect: [lx, ly, ux, uy],
                            ..
                        } => {
                            extend([*lx, *ly]);
                            extend([*ux, *uy]);
                        }
                        Geometry::Polygon { points, .. } => {
                            points.iter().copied().for_each(&mut extend)
                        }
                    }
                }
                let xy = bounds.map_or([m.size[0] / 2, m.size[1] / 2], |(lo, hi)| {
                    std::array::from_fn(|i| lo[i].midpoint(hi[i]))
                });
                offsets_for_master.insert(pin.name.clone(), xy);
            }
            offsets.insert(m.name.clone(), offsets_for_master);
        }
        // Each physical master has one pin list. Preserve the order
        // of first occurrence and intern its cell type only once.
        let mut cell_types = vec![None; c.masters.len()];
        let mut instances = Vec::with_capacity(bundle.netlist.instances.len());
        for (i, instance) in bundle.netlist.instances.iter().enumerate() {
            let name = names::escape_segment(&instance.name);
            reserved_names.insert(name.clone());
            let m = &c.masters[c.instance_masters[i] as usize];
            if instance.connections.is_empty() {
                instances.push(None);
                continue;
            }
            let entry = &mut cell_types[c.instance_masters[i] as usize];
            let cell = if let Some(cell) = *entry {
                cell
            } else {
                let cell = netlist.add_cell_type(&instance.cell, &cell_pins(m))?;
                *entry = Some(cell);
                cell
            };
            instances.push(Some(netlist.add_instance(&name, cell)?));
        }
        let mut protected_cells: BTreeSet<_> = bundle
            .port_buffers
            .iter()
            .chain(bundle.generated_taps.iter())
            .chain(
                bundle
                    .input_buffers
                    .iter()
                    .flat_map(|r| r.buffers.iter().map(|b| &b.name)),
            )
            .chain(bundle.clock_tree.iter().flat_map(|r| &r.buffers))
            .chain(
                bundle
                    .ties
                    .iter()
                    .flat_map(|r| r.bindings.iter().map(|b| &b.instance)),
            )
            .map(|s| names::escape_segment(s))
            .collect();
        let clock_buffers: BTreeSet<_> = bundle
            .clock_tree
            .iter()
            .flat_map(|r| &r.buffers)
            .map(|s| names::escape_segment(s))
            .collect();
        let tree_sinks: FxHashSet<_> = bundle
            .clock_tree
            .iter()
            .flat_map(|r| &r.sinks)
            .map(|s| (s.instance.as_str(), s.pin.as_str()))
            .collect();
        let input_buffers: BTreeSet<_> = bundle
            .input_buffers
            .iter()
            .flat_map(|r| r.buffers.iter())
            .map(|b| b.name.as_str())
            .collect();
        let io: BTreeMap<_, _> = bundle
            .state
            .iter()
            .flat_map(|s| &s.io_pins)
            .map(|p| {
                (
                    p.name.as_str(),
                    [p.rect.lx.midpoint(p.rect.ux), p.rect.ly.midpoint(p.rect.uy)],
                )
            })
            .collect();
        let mut clock_nets = BTreeSet::new();
        let mut protected_nets = BTreeSet::new();
        let mut ports: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut physical_pin = FxHashMap::default();
        let mut rewirable_pins = FxHashSet::default();
        let mut initial_pin_nets = FxHashMap::default();
        for (i, p) in c.pins.iter().enumerate() {
            let Some(index) = p.net.map(|n| n as usize) else {
                continue;
            };
            let Some(net) = initial_nets[index] else {
                if !c.nets[index].use_.is_supply()
                    && !classes[index].is_digital()
                    && let PinOwner::Instance { instance, .. } = p.owner
                    && let Some(id) = instances[instance as usize]
                {
                    protected_cells.insert(instance_name(&netlist, id).to_owned());
                }
                continue;
            };
            match p.owner {
                PinOwner::Instance { instance, terminal } => {
                    let idx = instance as usize;
                    let Some(id) = instances[idx] else { continue };
                    let instance = &bundle.netlist.instances[idx];
                    let m = &c.masters[c.instance_masters[idx] as usize];
                    let pin = &m.pins[terminal as usize];
                    if pin.use_.is_supply() || pin.direction.is_none() {
                        continue;
                    }
                    let pin_id = netlist.connect(id, pin.name.as_str(), Conn::Net(net))?;
                    physical_pin.insert(pin_id, i as u32);
                    initial_pin_nets.insert(pin_id, net);
                    if instance.connections.iter().any(|c| c.pin == pin.name)
                        || (pin.direction == Some(Direction::Input)
                            && m.bus_for_pin(&pin.name).is_some_and(|(bus, bounds)| {
                                bounds[0].abs_diff(bounds[1]) < 65_536
                                    && instance.connections.iter().any(|c| c.pin == bus)
                            }))
                    {
                        rewirable_pins.insert(pin_id);
                    }
                    let name = instance_name(&netlist, id);
                    if tree_sinks.contains(&(instance.name.as_str(), pin.name.as_str())) {
                        clock_nets.insert(net);
                    }
                    if input_buffers.contains(instance.name.as_str())
                        || pin.use_ == rustroad_core::connectivity::PinUse::Clock
                        || clock_buffers.contains(name)
                    {
                        protected_nets.insert(net);
                    }
                    if m.class
                        .as_deref()
                        .is_some_and(|s| s.contains("ANTENNACELL"))
                    {
                        protected_cells.insert(name.to_owned());
                    }
                }
                PinOwner::Port { port, bit } => {
                    let (position, direction) = port_bit[&(port, bit)];
                    let label = &c.ports[port as usize].bits[bit as usize];
                    ports.entry(net).or_default().push(PortTerminal {
                        name: label.clone(),
                        direction,
                        at: io.get(label.as_str()).copied(),
                        physical_pin: i as u32,
                        bit: position,
                    });
                }
            }
        }
        let mut clock_leaves = BTreeSet::new();
        for net in clock_nets {
            for &pin in &netlist.net(net)?.pins {
                let info = pin_info(&netlist, pin);
                if info.direction == PinDir::Output && clock_buffers.contains(info.instance) {
                    clock_leaves.insert(info.instance.to_owned());
                }
            }
            protected_nets.insert(net);
        }
        Ok((
            Self {
                bundle,
                masters,
                initial_nets,
                activity: FxHashMap::default(),
                ports,
                physical_pin,
                rewirable_pins,
                initial_pin_nets,
                wires,
                offsets,
                protected_cells,
                protected_nets,
                clock_leaves,
                reserved_names,
            },
            netlist,
        ))
    }

    pub fn can_rewire(&self, pin: PinId) -> bool {
        self.rewirable_pins.contains(&pin) || !self.initial_pin_nets.contains_key(&pin)
    }

    pub fn pin_location(
        &self,
        nl: &GateNetlist,
        pin: PinId,
        legal: &impl crate::legalize::Coordinates,
        change: Option<(&str, PlacementEdit)>,
    ) -> Option<[i64; 2]> {
        let info = pin_info(nl, pin);
        let (p, orient) = match change {
            Some((name, e)) if name == info.instance => (e.placed, e.orientation),
            _ => legal.position(info.instance)?,
        };
        let [dx, dy] = *self.offsets.get(info.cell)?.get(info.pin)?;
        let dx = if orient.is_mirrored_x() {
            p.width.checked_sub(dx)?
        } else {
            dx
        };
        let dy = if orient.is_flipped_y() {
            p.height.checked_sub(dy)?
        } else {
            dy
        };
        Some([p.x.checked_add(dx)?, p.y.checked_add(dy)?])
    }

    pub fn names(&self, nl: &GateNetlist, sequence: &mut usize) -> (String, String) {
        loop {
            let i = format!("rr_resize_{}", *sequence);
            let n = format!("rr_resize_net_{}", *sequence);
            *sequence += 1;
            if !self.reserved_names.contains(&i)
                && nl.find_instance(&i).is_none()
                && nl.find_port(&n).is_none()
                && !nl
                    .nets()
                    .any(|(_, net)| net.name.is_some_and(|s| nl.resolve(s) == n))
            {
                return (i, n);
            }
        }
    }

    pub fn finish(
        self,
        nl: &GateNetlist,
        legal: &Legalizer,
        clock_leaf_masters: BTreeMap<String, String>,
    ) -> Result<Changes> {
        let mut ast = self.bundle.netlist.clone();
        let fills: BTreeSet<_> = self
            .bundle
            .generated_fillers
            .iter()
            .map(String::as_str)
            .collect();
        ast.instances.retain(|i| !fills.contains(i.name.as_str()));
        let mut original = FxHashSet::default();
        let expr = |net: NetId| -> Result<Expr> {
            if let Some(e) = self.wires.get(&net) {
                return Ok(e.clone());
            }
            let n = nl.net(net)?;
            let name = n
                .name
                .ok_or_else(|| Error::Invalid("ECO net is unnamed".into()))?;
            Ok(Expr::Ident(names::unescape(nl.resolve(name))))
        };
        let ports: BTreeSet<_> = self.bundle.port_buffers.iter().collect();
        let mut port_buffer_masters = BTreeMap::new();
        for inst in &mut ast.instances {
            let name = names::escape_segment(&inst.name);
            original.insert(name.clone());
            let Some(id) = nl.find_instance(&name) else {
                continue;
            };
            let cell = nl.resolve(nl.cell(nl.instance(id)?.cell)?.name);
            if inst.cell != cell && ports.contains(&inst.name) {
                port_buffer_masters.insert(inst.name.clone(), cell.to_owned());
            }
            inst.cell = cell.to_owned();
            let master = &self.masters[cell];
            for c in &mut inst.connections {
                // A macro port can be a slice, a whole signal or an arbitrary
                // concatenation. Rebuild only edited ports, in the declared
                // Verilog order, from the linked scalar connections. Never
                // interpret a LEF pin's numeric order as the port direction.
                if let Some(&[msb, lsb]) = master.buses.get(&c.pin) {
                    let mut changed = false;
                    let mut bits = Vec::new();
                    for i in bus_indices(msb, lsb)? {
                        let bit = format!("{}[{i}]", c.pin);
                        let net = nl.find_pin(id, bit.as_str()).ok().and_then(|pin| {
                            let Conn::Net(n) = nl.pin(pin).ok()?.conn? else {
                                return None;
                            };
                            changed |= self.initial_pin_nets.get(&pin) != Some(&n);
                            Some(n)
                        });
                        bits.push(net);
                    }
                    if changed {
                        c.signal = Expr::Concat(
                            bits.into_iter()
                                .map(|n| {
                                    expr(n.ok_or_else(|| {
                                        Error::Invalid(format!(
                                            "incomplete macro bus {}.{}",
                                            inst.name, c.pin
                                        ))
                                    })?)
                                })
                                .collect::<Result<_>>()?,
                        );
                    }
                    continue;
                }
                if let Ok(pin) = nl.find_pin(id, c.pin.as_str())
                    && let Some(Conn::Net(net)) = nl.pin(pin)?.conn
                    && self.initial_pin_nets.get(&pin) != Some(&net)
                {
                    c.signal = expr(net)?;
                }
            }
        }
        for (id, instance) in nl.instances() {
            if original.contains(nl.resolve(instance.name)) {
                continue;
            }
            let mut connections = Vec::new();
            for &pin in &instance.connected {
                let signal = match nl.pin(pin)?.conn {
                    Some(Conn::Net(n)) => expr(n)?,
                    Some(Conn::Const(b)) => Expr::Constant(format!("1'b{}", u8::from(b))),
                    None => continue,
                };
                connections.push(verilog::Connection {
                    pin: pin_info(nl, pin).pin.to_owned(),
                    signal,
                });
            }
            ast.instances.push(verilog::Instance {
                name: names::unescape(instance_name(nl, id)),
                cell: nl.resolve(nl.cell(instance.cell)?.name).to_owned(),
                connections,
            });
        }
        // Every newly created net is a scalar with a stable generated name.
        let known: FxHashSet<_> = self.initial_nets.iter().flatten().copied().collect();
        for (id, n) in nl.nets() {
            if !known.contains(&id)
                && let Some(name) = n.name
                && n.index.is_none()
                && !n.pins.is_empty()
            {
                ast.wires.push(verilog::Wire {
                    name: names::unescape(nl.resolve(name)),
                    range: None,
                });
            }
        }
        let positions = legal
            .positions()
            .map(|(n, xy)| (names::unescape(n), xy))
            .collect();
        Ok(Changes {
            netlist: ast,
            positions,
            masters: self.masters,
            clock_leaf_masters,
            port_buffer_masters,
        })
    }
}

fn bus_indices(msb: i64, lsb: i64) -> Result<impl Iterator<Item = i64>> {
    let span = msb.abs_diff(lsb);
    if span >= 65_536 {
        return Err(Error::Invalid(
            "macro bus exceeds connection edit budget".into(),
        ));
    }
    Ok((0..=span as i64).map(move |bit| if msb > lsb { msb - bit } else { msb + bit }))
}

#[test]
fn macro_connections_follow_declared_bit_order() {
    assert_eq!(bus_indices(5, 2).unwrap().collect::<Vec<_>>(), [5, 4, 3, 2]);
    assert_eq!(
        bus_indices(-2, 1).unwrap().collect::<Vec<_>>(),
        [-2, -1, 0, 1]
    );
    assert!(bus_indices(i64::MAX, i64::MIN).is_err());
}

fn range(r: Option<verilog::Range>) -> Result<Option<(i32, i32)>> {
    r.map(|r| {
        let bounds =
            i32::try_from(r.msb).and_then(|msb| i32::try_from(r.lsb).map(|lsb| (msb, lsb)));
        bounds.map_err(|_| Error::Invalid("bus index exceeds RustSTA's i32 range".into()))
    })
    .transpose()
}

fn expression(name: &str, r: Option<verilog::Range>, bit: usize) -> Expr {
    match r {
        None => Expr::Ident(name.to_owned()),
        Some(r) => Expr::BitSelect {
            name: name.to_owned(),
            index: if r.msb <= r.lsb {
                r.msb + bit as i64
            } else {
                r.msb - bit as i64
            },
        },
    }
}

pub(crate) fn cell_pins(m: &Master) -> Vec<(String, PinDir)> {
    m.pins
        .iter()
        .filter(|p| !p.use_.is_supply())
        .filter_map(|p| {
            let d = match p.direction? {
                Direction::Input => PinDir::Input,
                Direction::Output => PinDir::Output,
                Direction::Inout => PinDir::Inout,
            };
            Some((p.name.clone(), d))
        })
        .collect()
}

pub(crate) fn instance_name(nl: &GateNetlist, id: InstId) -> &str {
    nl.resolve(nl.instance(id).expect("live instance").name)
}

pub(crate) struct PinInfo<'a> {
    pub instance: &'a str,
    pub cell: &'a str,
    pub pin: &'a str,
    pub direction: PinDir,
}

pub(crate) fn pin_info(nl: &GateNetlist, id: PinId) -> PinInfo<'_> {
    let pin = nl.pin(id).expect("live pin");
    let inst = nl.instance(pin.inst).expect("live instance");
    let cell = nl.cell(inst.cell).expect("live cell");
    let cp = &cell.pins[pin.cell_pin as usize];
    PinInfo {
        instance: nl.resolve(inst.name),
        cell: nl.resolve(cell.name),
        pin: nl.resolve(cp.name),
        direction: cp.dir,
    }
}
