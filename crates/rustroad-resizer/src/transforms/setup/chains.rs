// SPDX-License-Identifier: Apache-2.0
//! After the initial depth check only changed repeater links can introduce
//! a path longer than the limit. Setup and hold never remove a repeater.

use super::*;
use rusteda_core::netlist::InstId;

#[derive(Default)]
pub(in crate::transforms) struct Chains {
    parent: FxHashMap<NetId, NetId>,
    children: FxHashMap<NetId, rustc_hash::FxHashSet<NetId>>,
    undo: Vec<(NetId, Option<NetId>)>,
    valid: bool,
}

impl Chains {
    pub(in crate::transforms) fn new(
        nl: &GateNetlist,
        model: &Model<'_>,
        families: &Families,
        max: usize,
    ) -> Self {
        let mut chains = Self::default();
        for (out, input) in depth::parents(nl, model, families) {
            chains.set(out, Some(input));
        }
        chains.valid = chains
            .parent
            .keys()
            .all(|&net| chains.depth(net, max).is_some());
        chains
    }

    fn set(&mut self, out: NetId, input: Option<NetId>) {
        if let Some(old) = self.parent.remove(&out) {
            self.children.get_mut(&old).unwrap().remove(&out);
        }
        if let Some(n) = input {
            self.parent.insert(out, n);
            self.children.entry(n).or_default().insert(out);
        }
    }

    fn depth(&self, mut n: NetId, limit: usize) -> Option<usize> {
        let mut d = 0;
        while let Some(&next) = self.parent.get(&n) {
            if d == limit {
                return None;
            }
            d += 1;
            n = next;
        }
        Some(d)
    }

    fn update(&mut self, nl: &GateNetlist, id: InstId, model: &Model<'_>, families: &Families) {
        let inst = nl.instance(id).unwrap();
        let master = nl.resolve(nl.cell(inst.cell).unwrap().name);
        if !families
            .family(master)
            .is_some_and(|(f, _)| matches!(f.kind, CellKind::Buffer | CellKind::Delay))
            || model.reserved_names.contains(nl.resolve(inst.name))
        {
            return;
        }
        let mut input = None;
        let mut output = None;
        for &p in &inst.connected {
            if let Some(Conn::Net(net)) = nl.pin(p).unwrap().conn {
                match pin_info(nl, p).direction {
                    PinDir::Input => input = Some(net),
                    PinDir::Output => output = Some(net),
                    _ => {}
                }
            }
        }
        if let Some((out, n)) = output.zip(input)
            && self.parent.get(&out) != Some(&n)
        {
            self.undo.push((out, self.parent.get(&out).copied()));
            self.set(out, Some(n));
        }
    }

    pub(in crate::transforms) fn trial(
        &mut self,
        nl: &GateNetlist,
        model: &Model<'_>,
        families: &Families,
        edits: &[Edit],
        moves: &[(PinId, NetId)],
        max: usize,
    ) -> bool {
        for &(pin, _) in moves {
            self.update(nl, nl.pin(pin).unwrap().inst, model, families);
        }
        for edit in edits {
            let sinks = match edit {
                Edit::InsertBuffer {
                    instance, sinks, ..
                } => {
                    self.update(nl, nl.find_instance(instance).unwrap(), model, families);
                    sinks
                }
                Edit::Clone { sinks, .. } => sinks,
                // Sizing preserves function. A symmetric input swap cannot
                // affect the single-input repeater forest.
                _ => continue,
            };
            for sink in sinks {
                if let Sink::Pin { instance, .. } = sink {
                    self.update(nl, nl.find_instance(instance).unwrap(), model, families);
                }
            }
        }
        let mut stack = Vec::new();
        if !self.valid {
            return self.parent.keys().all(|&n| self.depth(n, max).is_some());
        }
        for &(out, _) in &self.undo {
            let Some(d) = self.depth(out, max) else {
                return false;
            };
            stack.push((out, d));
        }
        while let Some((n, d)) = stack.pop() {
            if d > max {
                return false;
            }
            if let Some(kids) = self.children.get(&n) {
                stack.extend(kids.iter().map(|&k| (k, d + 1)));
            }
        }
        true
    }

    pub(in crate::transforms) fn finish(&mut self, accepted: bool) {
        if accepted {
            self.undo.clear();
            self.valid = true;
        }
        while let Some((n, old)) = self.undo.pop() {
            self.set(n, old);
        }
    }
}
