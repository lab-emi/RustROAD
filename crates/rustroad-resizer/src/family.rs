// SPDX-License-Identifier: Apache-2.0
//! Liberty Boolean equivalence and LEF footprint compatibility.
use rusteda_core::liberty::{Cell, Direction, Func, Library, Table, TimingType};
use rustroad_core::connectivity::{Direction as PhysicalDirection, Master};
use rustroad_core::dont_use::DontUse;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    pub area: f64,
    pub leakage: Option<f64>,
    pub drive: Option<f64>,
    pub delay_ns: Option<f64>,
    pub(crate) max_cap: Option<f64>,
    pub(crate) max_fanout: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Family {
    pub variants: Vec<Variant>,
    pub symmetric_inputs: Vec<Vec<String>>,
    pub kind: CellKind,
    pub sequential: bool,
    pub outputs: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Logic,
    Buffer,
    Inverter,
    Delay,
}

#[derive(Debug, Default)]
pub struct Families {
    families: Vec<Family>,
    index: BTreeMap<String, (usize, usize)>,
    inputs: BTreeMap<String, BTreeMap<String, Input>>,
    macro_outputs: BTreeMap<String, BTreeMap<String, f64>>,
    capacity: BTreeMap<String, f64>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Signature {
    site: String,
    height: i64,
    physical: Vec<(String, Option<u8>, u8)>,
    inputs: Vec<String>,
    outputs: Vec<(String, Vec<u64>)>,
    state: String,
    power_down: Vec<(String, String)>,
}

fn signature(cell: &Cell, master: &Master) -> Option<Signature> {
    if cell.dont_use
        || cell.dont_touch
        || cell.is_macro_cell
        || cell.pad_cell
        || cell.has_statetable
        || cell.has_bus
        || cell.is_clock_gating
        || cell.has_test_cell
        || cell.always_on
        || cell.is_isolation_cell
        || cell.is_level_shifter
        || cell.switch_cell_type.is_some()
        || cell.retention_cell.is_some()
        || cell.antenna_diode_type.is_some()
        || master.site.is_empty()
        || !master.buses.is_empty()
        || master.class.as_deref().is_none_or(|class| {
            let mut words = class.split_whitespace();
            words.next() != Some("CORE")
                || words.any(|w| {
                    matches!(
                        w,
                        "SPACER" | "WELLTAP" | "TIEHIGH" | "TIELOW" | "ANTENNACELL" | "ENDCAP"
                    )
                })
        })
    {
        return None;
    }
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut physical = Vec::new();
    let mut power_down = Vec::new();
    for pin in &master.pins {
        physical.push((
            pin.name.clone(),
            pin.direction.map(|d| d as u8),
            pin.use_ as u8,
        ));
        if pin.use_.is_supply() {
            continue;
        }
        let p = cell.pin(&pin.name)?;
        match (pin.direction, p.direction) {
            (Some(PhysicalDirection::Input), Direction::Input) => inputs.push(pin.name.clone()),
            (Some(PhysicalDirection::Output), Direction::Output) => {
                if p.three_state.is_some() || p.state_function.is_some() {
                    return None;
                }
                if let Some(power) = &p.power_down_function {
                    power_down.push((pin.name.clone(), power.split_whitespace().collect()));
                }
                outputs.push((pin.name.clone(), p.function.as_ref()?));
            }
            _ => return None,
        }
    }
    if inputs.is_empty()
        || outputs.is_empty()
        || cell.pins.iter().any(|p| {
            !master
                .pins
                .iter()
                .any(|lp| lp.name == p.name && !lp.use_.is_supply())
        })
    {
        return None;
    }
    inputs.sort_unstable();
    outputs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    physical.sort_unstable();
    power_down.sort_unstable();
    let mut vars: Vec<_> = inputs.iter().map(String::as_str).collect();
    for seq in &cell.sequentials {
        vars.extend([seq.state.as_str(), seq.state_n.as_str()]);
    }
    // Bound the cost of certifying Boolean equivalence on unusual large cells.
    if vars.len() > 10 {
        return None;
    }
    let outputs = outputs
        .into_iter()
        .map(|(name, f)| {
            let table = truth(f, &vars)?;
            let assignments = (1 << vars.len()) as u32;
            let ones: u32 = table.iter().map(|w| w.count_ones()).sum();
            // Constant-output cells are not timing transforms.
            (ones != 0 && ones != assignments).then_some((name, table))
        })
        .collect::<Option<_>>()?;
    Some(Signature {
        site: master.site.clone(),
        height: master.size[1],
        physical,
        inputs,
        outputs,
        state: format!("{:?}", cell.sequentials),
        power_down,
    })
}

fn truth(f: &Func, vars: &[&str]) -> Option<Vec<u64>> {
    if vars.len() <= 6 {
        return Some(vec![f.truth_table(vars)?]);
    }
    let mut table = vec![0; (1 << vars.len()) / 64];
    for i in 0..1 << vars.len() {
        let value = f.eval(&|name| {
            vars.iter()
                .position(|v| *v == name)
                .map(|k| i & (1 << k) != 0)
        })?;
        table[i / 64] |= u64::from(value) << (i % 64);
    }
    Some(table)
}

fn symmetric_inputs(signature: &Signature) -> Vec<Vec<String>> {
    let n = signature.inputs.len();
    let symmetric = |a: usize, b: usize| {
        let mask = (1 << a) | (1 << b);
        signature.outputs.iter().all(|(_, f)| {
            let bit = |i: usize| (f[i / 64] >> (i % 64)) & 1;
            (0..1 << n)
                .filter(|i| i & mask == 1 << a)
                .all(|i| bit(i) == bit(i ^ mask))
        })
    };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for i in 0..n {
        if let Some(group) = groups
            .iter_mut()
            .find(|g| g.iter().all(|&j| symmetric(i, j)))
        {
            group.push(i);
        } else {
            groups.push(vec![i]);
        }
    }
    groups
        .into_iter()
        .filter(|g| g.len() > 1)
        .map(|g| g.into_iter().map(|i| signature.inputs[i].clone()).collect())
        .collect()
}

fn table_drive(table: &Table) -> Option<(f64, Option<f64>)> {
    if !table.is_consistent() {
        return None;
    }
    let load_axis = if table
        .variable_1
        .as_deref()
        .is_some_and(|s| s.contains("capacitance"))
    {
        &table.index_1
    } else {
        &table.index_2
    };
    let lo = load_axis.first().copied().unwrap_or(0.0);
    let hi = load_axis.last().copied().unwrap_or(lo);
    let low_delay = table.lookup_slew_load(table.mid_slew(), lo);
    let slope = (table.lookup_slew_load(table.mid_slew(), hi) - low_delay) / (hi - lo);
    low_delay.is_finite().then_some((
        low_delay.max(0.0),
        (slope.is_finite() && slope > 0.0).then_some(slope),
    ))
}

fn variant(cell: &Cell, lib: &Library, master: &Master) -> Variant {
    let metrics: Vec<_> = cell
        .outputs()
        .flat_map(|p| &p.arcs)
        .flat_map(|a| [a.cell_rise.as_ref(), a.cell_fall.as_ref()])
        .flatten()
        .filter_map(table_drive)
        .collect();
    let delay_ns = metrics
        .iter()
        .map(|&(d, _)| d * lib.time_unit_ns)
        .reduce(f64::max);
    let drive = metrics
        .iter()
        .filter_map(|&(_, r)| r)
        .reduce(f64::max)
        .map(|r| lib.cap_unit_pf / (r * lib.time_unit_ns));
    let max_cap = cell
        .outputs()
        .filter_map(|p| p.max_capacitance)
        .filter(|c| *c > 0.0)
        .map(|c| c * lib.cap_unit_pf)
        .reduce(f64::min);
    let max_fanout = cell
        .outputs()
        .filter_map(|p| p.max_fanout)
        .filter(|f| *f > 0.0)
        .reduce(f64::min)
        .or(lib.default_max_fanout);
    Variant {
        name: cell.name.clone(),
        area: master.size[0] as f64 * master.size[1] as f64,
        leakage: cell
            .leakage_power
            .map(|v| v * lib.units.leakage_power.scale),
        drive,
        delay_ns,
        max_cap,
        max_fanout,
    }
}

impl Families {
    pub fn classify(
        corners: &[(String, Vec<Library>)],
        masters: &BTreeMap<String, Master>,
    ) -> Self {
        Self::classify_with_dont_use(corners, masters, DontUse::default())
    }

    pub fn classify_with_dont_use(
        corners: &[(String, Vec<Library>)],
        masters: &BTreeMap<String, Master>,
        dont_use: DontUse<'_>,
    ) -> Self {
        Self::with_slew(corners, masters, dont_use, f64::INFINITY)
    }

    pub(crate) fn input(&self, cell: &str, pin: &str) -> Input {
        self.inputs
            .get(cell)
            .and_then(|pins| pins.get(pin))
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn input_count(&self, cell: &str) -> usize {
        self.inputs.get(cell).map_or(usize::MAX, BTreeMap::len)
    }

    pub(crate) fn macro_cap(&self, cell: &str, pin: &str) -> Option<f64> {
        self.macro_outputs.get(cell)?.get(pin).copied()
    }

    pub(crate) fn has_macros(&self) -> bool {
        !self.macro_outputs.is_empty()
    }

    pub(crate) fn capacity(&self, variant: &Variant) -> f64 {
        self.capacity.get(&variant.name).copied().unwrap_or(0.0)
    }

    pub(crate) fn with_slew(
        corners: &[(String, Vec<Library>)],
        masters: &BTreeMap<String, Master>,
        dont_use: DontUse<'_>,
        slew_ns: f64,
    ) -> Self {
        let mut grouped: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let indices: Vec<BTreeMap<_, _>> = corners
            .iter()
            .map(|(_, libs)| {
                libs.iter()
                    .flat_map(|lib| {
                        lib.cells
                            .iter()
                            .map(move |cell| (cell.name.as_str(), (cell, lib)))
                    })
                    .collect()
            })
            .collect();
        let Some(first) = indices.first() else {
            return Self::default();
        };
        for (&name, &(cell, lib)) in first {
            let Some(master) = masters.get(name) else {
                continue;
            };
            let Some(key) = signature(cell, master) else {
                continue;
            };
            let unary = key.state == "[]" && key.inputs.len() == 1 && key.outputs.len() == 1;
            let excluded = if unary {
                dont_use.excludes_buffer(name)
            } else {
                dont_use.excludes(name)
            };
            if excluded {
                continue;
            }
            if indices[1..].iter().all(|other| {
                other
                    .get(name)
                    .and_then(|(c, _)| signature(c, master))
                    .as_ref()
                    == Some(&key)
            }) {
                grouped
                    .entry(key)
                    .or_default()
                    .push(variant(cell, lib, master));
            }
        }
        // Classify slow identity cells by measured intrinsic delay relative
        // to the fastest identity on the same row site.
        let mut fastest = BTreeMap::new();
        for (sig, variants) in &grouped {
            if is_identity(sig) {
                for delay in variants
                    .iter()
                    .filter_map(|v| v.delay_ns)
                    .filter(|&t| t > 0.0)
                {
                    let best = fastest.entry(sig.site.clone()).or_insert(delay);
                    *best = best.min(delay);
                }
            }
        }
        let mut out = Self::default();
        // Loads can be sequential, protected, or excluded for new use.
        // Characterize them independently of replacement eligibility.
        for index in &indices {
            for (&name, &(cell, lib)) in index {
                if !masters.contains_key(name) {
                    continue;
                }
                let master = &masters[name];
                // Fixed blocks have no interchangeable family. Retain the
                // strictest driven-pin load limit across all supplied corners.
                if cell.is_macro_cell
                    || master
                        .class
                        .as_deref()
                        .is_some_and(|s| s.split_whitespace().next() == Some("BLOCK"))
                {
                    let outputs = out.macro_outputs.entry(name.to_owned()).or_default();
                    for pin in cell.outputs() {
                        if let Some(cap) = lib
                            .pin_max_capacitance(pin)
                            .map(|v| v * lib.cap_unit_pf)
                            .filter(|v| v.is_finite() && *v > 0.0)
                        {
                            let limit = outputs.entry(pin.name.clone()).or_insert(cap);
                            *limit = limit.min(cap);
                        }
                    }
                }
                let inputs = out.inputs.entry(name.to_owned()).or_default();
                for pin in cell.inputs() {
                    let entry = inputs.entry(pin.name.clone()).or_default();
                    let cap = pin
                        .rise_capacitance
                        .into_iter()
                        .chain(pin.fall_capacitance)
                        .fold(lib.pin_capacitance(pin), f64::max)
                        * lib.cap_unit_pf;
                    entry.cap_pf = entry.cap_pf.max(cap);
                    if let Some(delay) = input_delay(cell, &pin.name, lib.time_unit_ns) {
                        entry.arc_delay_ns = entry.arc_delay_ns.max(delay);
                    }
                    entry.asynchronous |= async_pin(cell, &pin.name);
                }
            }
        }
        for (sig, variants) in grouped {
            let sequential = sig.state != "[]";
            let kind = if is_identity(&sig) {
                CellKind::Buffer
            } else if !sequential
                && sig.inputs.len() == 1
                && sig.outputs.len() == 1
                && sig.outputs[0].1 == [1]
            {
                CellKind::Inverter
            } else {
                CellKind::Logic
            };
            let (slow, regular): (Vec<_>, Vec<_>) = variants.into_iter().partition(|v| {
                kind == CellKind::Buffer
                    && fastest
                        .get(&sig.site)
                        .zip(v.delay_ns)
                        .is_some_and(|(fast, delay)| delay >= 2.0 * fast)
            });
            for (kind, mut variants) in [(kind, regular), (CellKind::Delay, slow)] {
                if variants.is_empty() {
                    continue;
                }
                let all_drive = variants.iter().all(|v| v.drive.is_some());
                let all_cap = variants.iter().all(|v| v.max_cap.is_some());
                let strength = |v: &Variant| {
                    if all_drive {
                        v.drive.unwrap()
                    } else if all_cap {
                        v.max_cap.unwrap()
                    } else {
                        v.area
                    }
                };
                variants.sort_by(|a, b| {
                    strength(a)
                        .total_cmp(&strength(b))
                        .then(a.area.total_cmp(&b.area))
                        .then(a.name.cmp(&b.name))
                });
                let family = Family {
                    variants,
                    symmetric_inputs: if sequential {
                        Vec::new()
                    } else {
                        symmetric_inputs(&sig)
                    },
                    kind,
                    sequential,
                    outputs: sig.outputs.len(),
                };
                for (rank, v) in family.variants.iter().enumerate() {
                    if !family.sequential || family.kind == CellKind::Buffer {
                        let cap = indices
                            .iter()
                            .map(|idx| {
                                let (cell, lib) = idx[v.name.as_str()];
                                load_limit(cell, lib, slew_ns)
                            })
                            .fold(f64::INFINITY, f64::min);
                        out.capacity.insert(v.name.clone(), cap);
                    }
                    out.index.insert(v.name.clone(), (out.families.len(), rank));
                }
                out.families.push(family);
            }
        }
        out
    }

    pub fn family(&self, cell: &str) -> Option<(&Family, usize)> {
        self.index
            .get(cell)
            .map(|&(i, rank)| (&self.families[i], rank))
    }

    pub fn buffers(&self) -> impl Iterator<Item = &Variant> {
        self.families
            .iter()
            .filter(|f| matches!(f.kind, CellKind::Buffer | CellKind::Delay))
            .flat_map(|f| &f.variants)
    }
}

fn is_identity(sig: &Signature) -> bool {
    sig.state == "[]" && sig.inputs.len() == 1 && sig.outputs.len() == 1 && sig.outputs[0].1 == [2]
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Input {
    pub cap_pf: f64,
    pub arc_delay_ns: f64,
    pub asynchronous: bool,
}

/// Worst characterized propagation delay at the table's middle slew
/// and lowest load. Never substitute the delay of a different related pin.
fn input_delay(cell: &Cell, pin: &str, time_ns: f64) -> Option<f64> {
    cell.outputs()
        .flat_map(|out| &out.arcs)
        .filter(|arc| arc.related_pin.split_whitespace().any(|name| name == pin))
        .flat_map(|arc| [arc.cell_rise.as_ref(), arc.cell_fall.as_ref()])
        .flatten()
        .filter_map(table_drive)
        .map(|(delay, _)| delay * time_ns)
        .reduce(f64::max)
}

fn async_pin(cell: &Cell, name: &str) -> bool {
    // Recovery/removal checks reside on the asynchronous input. Clear
    // and preset propagation arcs reside on the output instead.
    cell.pin(name).is_some_and(|p| {
        p.arcs.iter().any(|a| {
            matches!(
                a.kind(),
                TimingType::RecoveryRising
                    | TimingType::RecoveryFalling
                    | TimingType::RemovalRising
                    | TimingType::RemovalFalling
            )
        })
    }) || cell.outputs().flat_map(|p| &p.arcs).any(|a| {
        matches!(a.kind(), TimingType::Clear | TimingType::Preset)
            && a.related_pin.split_whitespace().any(|s| s == name)
    })
}

/// Bound the routed load by the worst transition and delay slopes of
/// both polarities. R is in ns/pF, a first-order 10-90% rise takes 2.2 RC.
fn load_limit(cell: &Cell, lib: &Library, slew_ns: f64) -> f64 {
    let mut limit = f64::INFINITY;
    for pin in cell.outputs() {
        let slew =
            slew_ns.min(lib.pin_max_transition(pin).unwrap_or(f64::INFINITY) * lib.time_unit_ns);
        if let Some(cap) = lib.pin_max_capacitance(pin) {
            limit = limit.min(cap * lib.cap_unit_pf);
        }
        for a in &pin.arcs {
            for t in [a.rise_transition.as_ref(), a.fall_transition.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some((base, Some(r))) = table_drive(t) {
                    limit = limit
                        .min(((slew / lib.time_unit_ns - base) / r).max(0.0) * lib.cap_unit_pf);
                }
            }
            for t in [a.cell_rise.as_ref(), a.cell_fall.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some((_, Some(r))) = table_drive(t) {
                    limit = limit.min(slew * lib.cap_unit_pf / (2.2 * r * lib.time_unit_ns));
                }
            }
        }
    }
    limit * 0.80
}

#[test]
fn async_classification_requires_liberty_timing_arcs() {
    let source = r#"library (test) {
        time_unit : "1ns"; capacitive_load_unit (1,pf);
        cell (seq) {
            ff (IQ, IQN) {clocked_on:"CK"; next_state:"RESET_B"; clear:"!kill"; preset:"force";}
            pin (CK) { direction : input; }
            pin (kill) { direction : input; }
            pin (force) { direction : input; }
            pin (low) { direction : input; }
            pin (hi) { direction : input; }
            pin (unusual) { direction : input;
                timing () {related_pin:"CK"; timing_type:removal_rising;}
            }
            pin (RESET_B) { direction : input; }
            pin (output) { direction : output; function : "IQ";
                timing () {related_pin:"low";timing_type:clear;}
                timing () {related_pin:"hi";timing_type:preset;}
            }
        }
    }"#;
    let lib = rusteda_formats::liberty::read_text(source, "test").unwrap();
    let cell = lib.cell("seq").unwrap();
    for pin in ["low", "hi", "unusual"] {
        assert!(async_pin(cell, pin), "{pin}");
    }
    assert!(!async_pin(cell, "kill"));
    assert!(!async_pin(cell, "force"));
    assert!(!async_pin(cell, "RESET_B"));
    assert!(!async_pin(cell, "CK"));
}

#[test]
fn input_delay_uses_related_pin_polarity_and_liberty_time_units() {
    let source = r#"library (test) {
      time_unit : "1ps"; capacitive_load_unit (1,pf);
      lu_table_template (delay) { variable_1 : input_net_transition; variable_2 : total_output_net_capacitance;
        index_1 ("1,2"); index_2 ("0.1,0.2"); }
      cell (and2) {
        pin (A) {direction: input;}
        pin (B) {direction: input;}
        pin (Y) {direction:output; function:"A & B";
          timing () {related_pin:"A";
            cell_rise (delay) {values ("80,90","80,90");}
            cell_fall (delay) {values ("63,75","63,75");}
          }
          timing () {related_pin:"B";
            cell_rise (delay) {values ("46,55","46,55");}
            cell_fall (delay) {values ("50,63","50,63");}
          }
        }
      }
    }"#;
    let lib = rusteda_formats::liberty::read_text(source, "test").unwrap();
    let cell = lib.cell("and2").unwrap();
    let delay = |name| input_delay(cell, name, lib.time_unit_ns);
    assert_eq!(delay("A"), Some(0.08));
    assert_eq!(delay("B"), Some(0.05));
    assert_eq!(delay("absent"), None);
}

impl Families {
    /// Liberty equivalence across *all* libraries is necessary but does not
    /// imply routing compatibility. Do this intersection once per master.
    pub(crate) fn routed_variants(
        &self,
        masters: &BTreeMap<String, Master>,
    ) -> BTreeMap<String, Vec<(String, bool)>> {
        let mut result = BTreeMap::new();
        for f in self.families.iter().filter(|f| !f.sequential) {
            for (i, a) in f.variants.iter().enumerate() {
                for (j, b) in f.variants.iter().enumerate() {
                    if i != j
                        && rustroad_workspace::resize::identical_footprint(
                            &masters[&a.name],
                            &masters[&b.name],
                        )
                    {
                        result
                            .entry(a.name.clone())
                            .or_insert_with(Vec::new)
                            .push((b.name.clone(), j > i));
                    }
                }
            }
        }
        result
    }
}
