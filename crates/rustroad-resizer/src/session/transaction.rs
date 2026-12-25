// SPDX-License-Identifier: Apache-2.0
//! In-place setup transactions. Only accepted trials replace the timing
//! state. The journal undoes rewires, cell replacements and inserted logic
//! in reverse order without copying the complete netlist per trial.
use super::*;
use rusteda_core::netlist::{CellId, InstId};
use rusteda_workspace::edits::Sink;

pub(crate) struct SetupTrial<'a> {
    pub primary: usize,
    pub concurrent: bool,
    pub accept: &'a dyn Fn(&Checks, TrialChecks<'_>, Option<usize>) -> bool,
    pub stats: &'a mut crate::SetupStats,
}

pub(super) fn work(record: &PropagationRecord) -> (u64, u64, u64) {
    (
        record.lowered.iter().map(|l| l.rc_evaluated as u64).sum(),
        record.evaluated.iter().sum(),
        record.lowered.iter().map(|l| l.csr.nodes() as u64).sum(),
    )
}

impl SetupTrial<'_> {
    pub(super) fn charge(&mut self, (wave, forward, nodes): (u64, u64, u64)) {
        self.stats.waveform_nodes += wave;
        self.stats.forward_nodes += forward;
        self.stats.corner_nodes += nodes;
    }
}

enum Undo {
    Cell(InstId, CellId),
    Move(PinId, Conn),
    Buffer(String),
    Clone(InstId, NetId),
}

fn rollback(nl: &mut GateNetlist, journal: Vec<Undo>) -> Result<()> {
    for op in journal.into_iter().rev() {
        match op {
            Undo::Cell(inst, cell) => nl.swap_cell(inst, cell)?,
            Undo::Move(pin, from) => {
                nl.move_pin(pin, from)?;
            }
            Undo::Buffer(instance) => {
                // Inserting on an output port creates a new *input*
                // net. Preserve the immutable port bit on removal.
                edits::apply(nl, &Edit::RemoveBuffer { instance }, &|_| None)?;
            }
            Undo::Clone(inst, net) => {
                nl.remove_instance(inst)?;
                nl.remove_net(net)?;
            }
        }
    }
    Ok(())
}

fn remember_pin(nl: &GateNetlist, inst: InstId, name: &str) -> Result<Undo> {
    let pin = nl.find_pin(inst, name)?;
    Ok(Undo::Move(
        pin,
        nl.pin(pin)?
            .conn
            .ok_or_else(|| Error::Invalid("unconnected setup sink".into()))?,
    ))
}

fn apply(
    nl: &mut GateNetlist,
    pins: &impl Fn(&str) -> Option<Vec<(String, rusteda_core::netlist::PinDir)>>,
    edits: &[Edit],
    moves: &[(PinId, NetId)],
    journal: &mut Vec<Undo>,
) -> Result<BTreeSet<NetId>> {
    let mut touched = BTreeSet::new();
    for &(pin, to) in moves {
        let from = nl.move_pin(pin, Conn::Net(to))?;
        journal.push(Undo::Move(pin, from));
        if let Conn::Net(net) = from {
            touched.insert(net);
        }
        touched.insert(to);
    }
    for edit in edits {
        let id = |name: &str| {
            nl.find_instance(name)
                .ok_or_else(|| Error::Invalid(format!("missing setup instance {name}")))
        };
        let mut undo = Vec::new();
        match edit {
            Edit::Resize { instance, .. } => {
                let inst = id(instance)?;
                undo.push(Undo::Cell(inst, nl.instance(inst)?.cell));
            }
            Edit::SwapPins {
                instance,
                pin_a,
                pin_b,
            } => {
                for pin in [pin_a, pin_b] {
                    undo.push(remember_pin(nl, id(instance)?, pin)?);
                }
            }
            Edit::Clone { sinks, .. } => {
                for sink in sinks {
                    let Sink::Pin { instance, pin } = sink else {
                        return Err(Error::Invalid("setup clone requires pin sinks".into()));
                    };
                    undo.push(remember_pin(nl, id(instance)?, pin)?);
                }
            }
            Edit::InsertBuffer { .. } => {}
            Edit::RemoveBuffer { .. } => {
                return Err(Error::Invalid("unsupported setup removal".into()));
            }
        }
        let applied = edits::apply(nl, edit, pins)?;
        match edit {
            Edit::InsertBuffer { instance, .. } => journal.push(Undo::Buffer(instance.clone())),
            Edit::Clone {
                new_instance,
                new_net,
                ..
            } => journal.push(Undo::Clone(
                nl.find_instance(new_instance).expect("applied clone"),
                nl.find_net(new_net, None).expect("applied clone net"),
            )),
            _ => {}
        }
        journal.extend(undo);
        touched.extend(applied.nets);
        if matches!(edit, Edit::Resize { .. } | Edit::Clone { .. }) {
            for inst in applied.instances {
                for &pin in &nl.instance(inst)?.connected {
                    if let Some(Conn::Net(n)) = nl.pin(pin)?.conn {
                        touched.insert(n);
                    }
                }
            }
        }
    }
    Ok(touched)
}

impl Timing {
    /// Apply a legalized single edit or a disjoint batch (DRV, hold, area).
    /// The caller owns legalization. A false validity or acceptance predicate
    /// leaves connectivity, parasitics and the timing checkpoint unchanged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_batch(
        &mut self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edits: &[Edit],
        placement: Option<(&str, PlacementEdit)>,
        before: &mut Checks,
        valid: impl FnOnce(&GateNetlist) -> bool,
        primary: Option<usize>,
        accept: impl FnMut(&GateNetlist, &Checks, TrialChecks<'_>, Option<usize>) -> bool,
    ) -> Result<bool> {
        self.transact(
            estimate,
            rc,
            edits,
            &[],
            placement,
            before,
            valid,
            primary,
            accept,
            None,
        )
    }

    /// The setup variant adds reversible load transfers before the edits, and
    /// allows the primary corner to reject a batch before the other corners.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_setup(
        &mut self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edits: &[Edit],
        moves: &[(PinId, NetId)],
        before: &mut Checks,
        trial: &mut SetupTrial<'_>,
        valid: impl FnOnce(&GateNetlist) -> bool,
    ) -> Result<bool> {
        self.transact(
            estimate,
            rc,
            edits,
            moves,
            None,
            before,
            valid,
            Some(trial.primary),
            |_, _, _, _| true,
            Some(trial),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn transact(
        &mut self,
        estimate: &Estimate<'_>,
        rc: &mut RcTable,
        edits: &[Edit],
        moves: &[(PinId, NetId)],
        placement: Option<(&str, PlacementEdit)>,
        before: &mut Checks,
        valid: impl FnOnce(&GateNetlist) -> bool,
        primary: Option<usize>,
        mut accept: impl FnMut(&GateNetlist, &Checks, TrialChecks<'_>, Option<usize>) -> bool,
        mut trial: Option<&mut SetupTrial<'_>>,
    ) -> Result<bool> {
        self.prepare_patch();
        let mut journal = Vec::new();
        let mut patch = None;
        let result = (|| {
            let touched = apply(
                &mut self.current.netlist,
                &|name| estimate.model.masters.get(name).map(cell_pins),
                edits,
                moves,
                &mut journal,
            )?;
            let nl = &self.current.netlist;
            if !valid(nl) {
                return Ok(false);
            }
            let (undo, bindings) = rc.replace(
                estimate.model,
                nl,
                estimate.legal,
                placement,
                estimate.rates,
                &touched,
            )?;
            patch = Some(undo);
            if bindings.len() == touched.len() {
                let mut veto = false;
                let screening = match trial.as_ref() {
                    Some(t) if t.concurrent => Screening::Concurrent(t.primary),
                    _ => Screening::Sequential(primary),
                };
                let decision =
                    self.patch(&bindings, before, screening, |nl, before, checks, only| {
                        let ok = match &trial {
                            Some(t) => (t.accept)(before, checks, only),
                            None => accept(nl, before, checks, only),
                        };
                        veto = only.is_some() && !ok;
                        ok
                    })?;
                if let Decision::Accepted(work) | Decision::Rejected(work) = decision {
                    if let Some(t) = trial.as_mut() {
                        t.charge((work.wave, work.forward, work.nodes));
                        t.stats.primary_rejected += usize::from(veto);
                    }
                    return Ok(matches!(decision, Decision::Accepted(_)));
                }
            }
            self.profile.full_trials += 1;
            let nl = &self.current.netlist;
            let dirty = dirty_keys(nl, &touched, estimate.model)?;
            let screened = trial.is_some();
            let Some((state, checks)) =
                self.analyze_state(nl, rc, Some(dirty), trial.map(|t| (&*before, t)), true)?
            else {
                return Ok(false);
            };
            if !screened && !accept(nl, before, TrialChecks::Full(&checks), None) {
                return Ok(false);
            }
            self.current.state = state;
            *before = checks;
            Ok(true)
        })();
        if let Ok(true) = result {
            self.checkpoint(rc, before)?;
            return Ok(true);
        }
        if let Some(undo) = patch {
            rc.rollback(undo);
        }
        rollback(&mut self.current.netlist, journal)?;
        result
    }
}

#[test]
fn rollback_returns_cloned_sink_and_topology_to_original_driver() {
    use rusteda_core::netlist::PinDir;
    let pins = vec![("A".into(), PinDir::Input), ("Y".into(), PinDir::Output)];
    let mut nl = GateNetlist::new("eco").unwrap();
    let cell = nl.add_cell_type("gate", &pins).unwrap();
    let input = nl.add_net(Some("in"), None).unwrap();
    let branch = nl.add_net(Some("out"), None).unwrap();
    let driver = nl.add_instance("src", cell).unwrap();
    nl.connect(driver, "A", Conn::Net(input)).unwrap();
    nl.connect(driver, "Y", Conn::Net(branch)).unwrap();
    let mut sinks = Vec::new();
    for name in ["critical", "spare", "late"] {
        let sink = nl.add_instance(name, cell).unwrap();
        sinks.push(nl.connect(sink, "A", Conn::Net(branch)).unwrap());
    }
    let edit = Edit::Clone {
        instance: "src".into(),
        new_instance: "copy".into(),
        new_net: "fork".into(),
        sinks: vec![Sink::Pin {
            instance: "critical".into(),
            pin: "A".into(),
        }],
    };
    let mut journal = Vec::new();
    let touched = apply(&mut nl, &|_| Some(pins.clone()), &[edit], &[], &mut journal).unwrap();
    let fork = nl.find_net("fork", None).unwrap();
    assert!(touched.is_superset(&BTreeSet::from([input, branch, fork])));
    assert_eq!(nl.pin(sinks[0]).unwrap().conn, Some(Conn::Net(fork)));
    rollback(&mut nl, journal).unwrap();
    assert!(nl.find_net("fork", None).is_none() && nl.find_instance("copy").is_none());
    assert!(
        sinks
            .into_iter()
            .all(|p| nl.pin(p).unwrap().conn == Some(Conn::Net(branch)))
    );
}

#[test]
fn rejected_output_isolation_restores_the_original_port_net() {
    use rusteda_core::netlist::{PinDir, PortDir};
    let pins = vec![("A".into(), PinDir::Input), ("Y".into(), PinDir::Output)];
    let mut nl = GateNetlist::new("boundary").unwrap();
    let cell = nl.add_cell_type("buf", &pins).unwrap();
    nl.add_port("out", PortDir::Output, None).unwrap();
    let out = nl.find_net("out", None).unwrap();
    let driver = nl.add_instance("src", cell).unwrap();
    let sink = nl.add_instance("load", cell).unwrap();
    let p = nl.connect(driver, "Y", Conn::Net(out)).unwrap();
    let q = nl.connect(sink, "A", Conn::Net(out)).unwrap();
    let edit = Edit::InsertBuffer {
        net: "out".into(),
        cell: "buf".into(),
        instance: "iso".into(),
        net_out: "internal".into(),
        sinks: vec![Sink::Port { port: "out".into() }],
    };
    let mut journal = Vec::new();
    apply(&mut nl, &|_| Some(pins.clone()), &[edit], &[], &mut journal).unwrap();
    let internal = nl.find_net("internal", None).unwrap();
    assert_eq!(nl.pin(p).unwrap().conn, Some(Conn::Net(internal)));
    rollback(&mut nl, journal).unwrap();
    assert!(nl.find_net("internal", None).is_none());
    assert!(nl.find_instance("iso").is_none());
    assert_eq!(nl.find_net("out", None), Some(out));
    for pin in [p, q] {
        assert_eq!(nl.pin(pin).unwrap().conn, Some(Conn::Net(out)));
    }
}
