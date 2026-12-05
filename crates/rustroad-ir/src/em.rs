// SPDX-License-Identifier: Apache-2.0
//! Branch-level electromigration checks in physical units.

use crate::mesh::{Bounds, Branch, BranchKind, PdnMesh, Point};
use crate::solver::Solution;
use crate::tech::IrTech;
use crate::{IrError, Result, invalid};
use serde::Serialize;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BranchCurrent {
    pub current_a: f64,
    pub time_ps: Option<f64>,
}

pub(crate) fn branch_current(branch: &Branch, drops: &[f64], ground: bool) -> f64 {
    let [u, v] = branch.nodes;
    let dv = if ground {
        drops[u] - drops[v]
    } else {
        drops[v] - drops[u]
    };
    dv / branch.resistance_ohm
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EmViolation {
    pub branch: usize,
    pub from_dbu: Point,
    pub to_dbu: Point,
    pub bbox_dbu: Bounds,
    pub current_a: f64,
    pub utilization: f64,
    pub time_ps: Option<f64>,
    #[serde(flatten)]
    pub limit: EmLimit,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmLimit {
    Metal {
        layer: String,
        width_um: f64,
        thickness_um: f64,
        density_ma_per_um: f64,
        density_a_per_m2: f64,
        em_max_ma_per_um: f64,
        em_max_a_per_m2: f64,
    },
    Via {
        cut: String,
        layers: [String; 2],
        cuts: u32,
        ma_per_cut: f64,
        em_max_ma_per_cut: f64,
    },
}

/// Check the absolute static or largest observed transient branch current.
/// Metal utilization is the larger of the width and cross-section ratios.
pub fn check_em(mesh: &PdnMesh, tech: &IrTech, solution: &Solution) -> Result<Vec<EmViolation>> {
    mesh.violations.require_connected()?;
    if solution.drops_v.len() != mesh.nodes.len()
        || solution
            .transient
            .as_ref()
            .is_some_and(|t| t.peak_branch_currents.len() != mesh.branches.len())
    {
        return Err(invalid("EM requires the solution of this mesh"));
    }
    let mut violations = Vec::new();
    for (i, branch) in mesh.branches.iter().enumerate() {
        let current = solution.transient.as_ref().map_or_else(
            || BranchCurrent {
                current_a: branch_current(branch, &solution.drops_v, mesh.is_ground),
                time_ps: None,
            },
            |transient| transient.peak_branch_currents[i],
        );
        let amps = current.current_a.abs();
        let (utilization, limit) = match branch.kind {
            BranchKind::Metal { layer, width_dbu } => {
                let name = &mesh.layers[layer];
                let rule = tech
                    .layers
                    .get(name)
                    .ok_or_else(|| invalid(format!("EM metal rule {name} is missing")))?;
                let width_um = width_dbu as f64 / f64::from(mesh.dbu_per_micron);
                let density_ma_per_um = amps / width_um * 1e3;
                let density_a_per_m2 = (amps / width_um) / rule.thickness_um * 1e12;
                let utilization = (density_ma_per_um / rule.em_max_ma_per_um)
                    .max(density_a_per_m2 / rule.em_max_a_per_m2);
                (
                    utilization,
                    (utilization > 1.0).then(|| EmLimit::Metal {
                        layer: name.clone(),
                        width_um,
                        thickness_um: rule.thickness_um,
                        density_ma_per_um,
                        density_a_per_m2,
                        em_max_ma_per_um: rule.em_max_ma_per_um,
                        em_max_a_per_m2: rule.em_max_a_per_m2,
                    }),
                )
            }
            BranchKind::Via { rule, cuts } => {
                let name = &mesh.via_rules[rule];
                let rule = tech
                    .vias
                    .get(name)
                    .ok_or_else(|| invalid(format!("EM via rule {name} is missing")))?;
                let ma_per_cut = amps / f64::from(cuts) * 1e3;
                let utilization = ma_per_cut / rule.em_max_ma_per_cut;
                (
                    utilization,
                    (utilization > 1.0).then(|| EmLimit::Via {
                        cut: name.clone(),
                        cuts,
                        layers: branch
                            .nodes
                            .map(|node| mesh.layers[mesh.nodes[node].layer].clone()),
                        ma_per_cut,
                        em_max_ma_per_cut: rule.em_max_ma_per_cut,
                    }),
                )
            }
        };
        if !current.current_a.is_finite() || !utilization.is_finite() {
            return Err(IrError::new(
                "IR_NUMERIC_RANGE",
                format!("EM current or density overflow on branch {i}"),
            ));
        }
        if let Some(limit) = limit {
            let [from, to] = branch.nodes.map(|node| mesh.nodes[node].at_dbu);
            violations.push(EmViolation {
                branch: i,
                from_dbu: from,
                to_dbu: to,
                bbox_dbu: branch.bbox_dbu,
                current_a: current.current_a,
                utilization,
                time_ps: current.time_ps,
                limit,
            });
        }
    }
    Ok(violations)
}
