// SPDX-License-Identifier: Apache-2.0
//! Check the complete candidate, including trees from earlier iterations,
//! guard repeaters, and independent setup/hold edits.
use super::*;

pub(super) fn parents(
    nl: &GateNetlist,
    model: &Model<'_>,
    families: &Families,
) -> FxHashMap<NetId, NetId> {
    let mut parent = FxHashMap::default();
    for (_, inst) in nl.instances() {
        let master = nl.resolve(nl.cell(inst.cell).unwrap().name);
        if !families
            .family(master)
            .is_some_and(|(f, _)| matches!(f.kind, CellKind::Buffer | CellKind::Delay))
            || model.reserved_names.contains(nl.resolve(inst.name))
        {
            continue;
        }
        let (mut input, mut output) = (None, None);
        for &pin in &inst.connected {
            if let Some(Conn::Net(net)) = nl.pin(pin).unwrap().conn {
                match pin_info(nl, pin).direction {
                    PinDir::Input => input = Some(net),
                    PinDir::Output => output = Some(net),
                    _ => {}
                }
            }
        }
        if let Some((a, b)) = output.zip(input) {
            parent.insert(a, b);
        }
    }
    parent
}

pub(super) fn allowed(
    nl: &GateNetlist,
    model: &Model<'_>,
    families: &Families,
    limit: usize,
) -> bool {
    within(&parents(nl, model, families), limit)
}

/// Long wire repair must leave the deepest existing paths intact. Mark
/// every net on those paths, including the original driver's output.
pub(super) fn saturated(plan: &Planner<'_>) -> BTreeSet<NetId> {
    let parent = parents(plan.view.nl, plan.model, plan.families);
    let mut full = BTreeSet::new();
    let mut path = Vec::new();
    for &net in parent.keys() {
        path.clear();
        path.push(net);
        while let Some(&next) = parent.get(path.last().unwrap()) {
            path.push(next);
            if path.len() > plan.limits.max_depth {
                full.extend(path.iter().copied());
                break;
            }
        }
    }
    full
}

fn within<T: Copy + Eq + std::hash::Hash>(parent: &FxHashMap<T, T>, limit: usize) -> bool {
    parent.keys().all(|&start| {
        let mut node = start;
        for _ in 0..limit {
            let Some(&next) = parent.get(&node) else {
                return true;
            };
            node = next;
        }
        !parent.contains_key(&node)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn later_guard_and_hold_cannot_extend_a_full_tree() {
        let mut paths: FxHashMap<_, _> = (1..=6).map(|i| (i, i - 1)).collect();
        paths.insert(9, 4);
        assert!(within(&paths, 6));
        assert!(!within(&paths, 5));
        paths.insert(7, 6);
        assert!(!within(&paths, 6));
        paths.insert(0, 7);
        assert!(!within(&paths, 64));
    }
}
