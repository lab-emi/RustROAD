// SPDX-License-Identifier: Apache-2.0
//! Liberty Boolean equivalence and LEF footprint compatibility.
use rusteda_core::liberty::{Cell, Direction, Func, Library, Table};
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
