// SPDX-License-Identifier: Apache-2.0
//! Canonical indices for the numerical problem. Keep the persisted net IDs
//! intact: they also identify routed nets and timing annotations.
use super::{Design, Error, PinOwner, Result};
use rustroad_core::connectivity::ConnectedDesign;
use std::collections::VecDeque;

pub(super) fn signal_depth(
    model: &ConnectedDesign,
    exclude: impl Fn(u32) -> bool,
) -> Result<Vec<usize>> {
    let n = model.instance_masters.len();
    let count = n
        .checked_add(model.nets.len())
        .ok_or_else(|| Error::Budget("placement graph size".into()))?;
    // Each validated signal pin contributes at most two arcs. No clique
    // expansion, including for clock, reset and other high-fanout nets.
    let mut edges = vec![Vec::new(); count];
    let mut roots = Vec::new();
    for pin in &model.pins {
        let Some(net) = pin.net.map(|k| k as usize) else {
            continue;
        };
        if model.nets[net].use_.is_supply() || exclude(net as u32) {
            continue;
        }
        let node = n + net;
        match pin.owner {
            PinOwner::Port { port, bit } => {
                let port = &model.ports[port as usize];
                roots.push((port.bits[bit as usize].as_str(), node));
            }
            PinOwner::Instance { instance, .. } => {
                let i = instance as usize;
                edges[i].push(node);
                edges[node].push(i);
            }
        }
    }
    roots.sort_unstable_by_key(|r| r.0);
    Ok(distances(&edges, roots.into_iter().map(|r| r.1)))
}

pub(super) fn order(design: &Design, model: &ConnectedDesign) -> Result<(Vec<usize>, Vec<usize>)> {
    let n = design.cells.len();
    let distance = signal_depth(model, |_| false)?;
    let mut cells: Vec<_> = (0..n)
        .filter(|&i| design.cells[i].fixed.is_none())
        .collect();
    let mut nets: Vec<_> = (0..model.nets.len()).collect();
    cells.sort_unstable_by_key(|&i| (distance[i], design.cells[i].name.as_str()));
    nets.sort_unstable_by_key(|&i| (distance[n + i], model.nets[i].name.as_str()));
    Ok((cells, nets))
}

fn distances(edges: &[Vec<usize>], roots: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut depth = vec![usize::MAX; edges.len()];
    let mut queue = VecDeque::new();
    for i in roots {
        if depth[i] != 0 {
            depth[i] = 0;
            queue.push_back(i);
        }
    }
    while let Some(i) = queue.pop_front() {
        for &j in &edges[i] {
            if depth[j] == usize::MAX {
                depth[j] = depth[i] + 1;
                queue.push_back(j);
            }
        }
    }
    depth
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multi_source_distance_is_independent_of_edge_order_and_aliases() {
        let mut edges = vec![vec![3, 4], vec![4, 5], vec![], vec![0], vec![0, 1], vec![1]];
        let expected = vec![1, 1, usize::MAX, 0, 2, 0];
        assert_eq!(distances(&edges, [3, 3, 5].into_iter()), expected);
        for list in &mut edges {
            list.reverse();
        }
        assert_eq!(distances(&edges, [5, 3].into_iter()), expected);
    }
}
