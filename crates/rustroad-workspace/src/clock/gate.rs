// SPDX-License-Identifier: Apache-2.0
//! Structural clock-root discovery. A second receiver is allowed only
//! for a latch driving the enable of the single clock gate.
#![deny(unsafe_code)]
use super::*;

pub(super) struct Enable<'a> {
    pub pin: &'a str,
    pub latch: &'a str,
    pub control: &'a str,
    pub output: &'a str,
}

fn enable_path(
    bundle: &PhysicalBundle,
    gate: (usize, usize),
    latch: (usize, usize),
) -> Option<Enable<'_>> {
    let c = &bundle.connectivity;
    let master = |i: usize| &c.masters[c.instance_masters[i] as usize];
    let mut other = None;
    let mut driver = None;
    for pin in &c.pins {
        let PinOwner::Instance { instance, terminal } = pin.owner else {
            continue;
        };
        let i = instance as usize;
        if i != gate.0 && i != latch.0 {
            continue;
        }
        let p = &master(i).pins[terminal as usize];
        if p.use_.is_supply() {
            continue;
        }
        if i == gate.0 && terminal as usize != gate.1 && p.direction == Some(Direction::Input) {
            if other.replace((pin.net?, p.name.as_str())).is_some() {
                return None;
            }
        } else if i == latch.0
            && p.direction == Some(Direction::Output)
            && driver.replace((pin.net?, p.name.as_str())).is_some()
        {
            return None;
        }
    }
    let (enable, pin) = other?;
    let (drive, output) = driver?;
    let m = master(latch.0);
    (enable == drive).then_some(Enable {
        pin,
        latch: &m.name,
        control: &m.pins[latch.1].name,
        output,
    })
}

/// The internal wire must have a single driver and feed real clock sinks.
/// Liberty verification happens before any edit is applied.
pub(super) fn discover<'a>(
    bundle: &'a PhysicalBundle,
    cfg: &ClockConfig,
    port_root: u32,
) -> Option<RootCandidate<'a>> {
    let mut receivers = Vec::new();
    for pin in &bundle.connectivity.pins {
        if pin.net != Some(port_root) {
            continue;
        }
        let PinOwner::Instance { instance, terminal } = pin.owner else {
            continue;
        };
        let m = &bundle.connectivity.masters
            [bundle.connectivity.instance_masters[instance as usize] as usize];
        if is_passive_antenna(m) {
            continue;
        }
        let p = &m.pins[terminal as usize];
        if p.use_.is_supply() || p.direction == Some(Direction::Output) {
            continue;
        }
        if cfg.is_sink_pin(&p.name) || p.direction != Some(Direction::Input) {
            return None;
        }
        if receivers.len() == 2 {
            return None;
        }
        receivers.push((instance as usize, terminal as usize));
    }
    let ((gate_inst, in_term), enable) = match receivers.as_slice() {
        [one] => (*one, None),
        [a, b] if a.0 != b.0 => {
            if let Some(e) = enable_path(bundle, *a, *b) {
                (*a, Some(e))
            } else {
                (*b, Some(enable_path(bundle, *b, *a)?))
            }
        }
        _ => return None,
    };
    let gate_master =
        &bundle.connectivity.masters[bundle.connectivity.instance_masters[gate_inst] as usize];
    let mut input_count = 0usize;
    let mut output_term: Option<usize> = None;
    for (idx, p) in gate_master.pins.iter().enumerate() {
        if p.use_.is_supply() {
            continue;
        }
        match p.direction {
            Some(Direction::Input) => input_count += 1,
            Some(Direction::Output) => {
                if output_term.replace(idx).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if input_count != 1 + usize::from(enable.is_some()) {
        return None;
    }
    let out_term = output_term?;
    let out_net = bundle.connectivity.pins.iter().find_map(|pin| {
        matches!(
            pin.owner,
            PinOwner::Instance { instance, terminal }
                if instance as usize == gate_inst && terminal as usize == out_term
        )
        .then_some(pin.net)
        .flatten()
    })?;
    if out_net == port_root {
        return None;
    }
    let mut drivers = 0usize;
    let mut sink_count = 0usize;
    for pin in &bundle.connectivity.pins {
        if pin.net != Some(out_net) {
            continue;
        }
        let PinOwner::Instance { instance, terminal } = pin.owner else {
            return None;
        };
        let m = &bundle.connectivity.masters
            [bundle.connectivity.instance_masters[instance as usize] as usize];
        if is_passive_antenna(m) {
            continue;
        }
        let p = &m.pins[terminal as usize];
        if p.use_.is_supply() {
            continue;
        }
        if p.direction == Some(Direction::Output) {
            drivers += 1;
        } else if p.direction == Some(Direction::Input) && cfg.is_sink_pin(&p.name) {
            sink_count += 1;
        }
    }
    if drivers != 1 || sink_count == 0 {
        return None;
    }
    let wire_names: HashSet<&str> = bundle
        .netlist
        .wires
        .iter()
        .filter(|w| w.range.is_none())
        .map(|w| w.name.as_str())
        .collect();
    let net_name = bundle.connectivity.nets[out_net as usize]
        .aliases
        .iter()
        .find(|a| wire_names.contains(a.as_str()) && rustroad_core::valid_object_name(a))?
        .clone();
    Some(RootCandidate {
        enable,
        net: out_net,
        name: net_name,
        cell: &gate_master.name,
        input: &gate_master.pins[in_term].name,
        output: &gate_master.pins[out_term].name,
    })
}
