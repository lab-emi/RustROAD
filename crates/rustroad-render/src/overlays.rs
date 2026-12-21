// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Seven P&R analysis overlays and multi-revision delta calculations.

#![deny(unsafe_code)]

use crate::scene::{RenderError, RoadScene};
use rustroad_core::Rect;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeatmapKind {
    #[default]
    None,
    PlacementDensity,
    RoutingCongestion,
    IrDrop,
    EmUtilization,
}

impl HeatmapKind {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::PlacementDensity,
        Self::RoutingCongestion,
        Self::IrDrop,
        Self::EmUtilization,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Off",
            Self::PlacementDensity => "Placement Density",
            Self::RoutingCongestion => "Routing Congestion",
            Self::IrDrop => "IR-Drop (mV)",
            Self::EmUtilization => "EM Utilization (%)",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct HeatmapTile {
    pub rect: Rect,
    pub value: f64,
    pub normalized: f32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HeatmapGrid {
    pub kind: HeatmapKind,
    pub title: String,
    pub unit: String,
    pub cols: u32,
    pub rows: u32,
    pub min_value: f64,
    pub max_value: f64,
    pub threshold: Option<f64>,
    pub tiles: Vec<HeatmapTile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CtsEdge {
    pub from_dbu: [i64; 2],
    pub to_dbu: [i64; 2],
    pub depth: u16,
    pub arrival_proxy: f32,
    pub is_sink: bool,
    pub target_name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CtsOverlay {
    pub root_name: String,
    pub root_dbu: Option<[i64; 2]>,
    pub levels: usize,
    pub buffer_count: usize,
    pub sink_count: usize,
    pub max_skew_proxy: f64,
    pub edges: Vec<CtsEdge>,
    pub arrival_histogram: Vec<(f64, u32)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimingPathPoint {
    pub inst_name: String,
    pub pin_name: String,
    pub net_name: Option<String>,
    pub pos_dbu: [i64; 2],
    pub incr_delay_ns: f64,
    pub arrival_ns: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimingPathOverlay {
    pub id: String,
    pub startpoint: String,
    pub endpoint: String,
    pub clock: String,
    pub slack_ns: f64,
    pub points: Vec<TimingPathPoint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlylineBundle {
    pub from_name: String,
    pub to_name: String,
    pub from_dbu: [i64; 2],
    pub to_dbu: [i64; 2],
    pub bit_width: u32,
    pub is_analog: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinMigrationArrow {
    pub macro_name: String,
    pub pin_name: String,
    pub from_dbu: [i64; 2],
    pub to_dbu: [i64; 2],
    pub delta_hpwl_dbu: i64,
    pub is_analog: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticMarker {
    pub id: String,
    pub category: String,
    pub severity: DiagnosticSeverity,
    pub label: String,
    pub rect: Rect,
    pub net: Option<String>,
    pub instance: Option<String>,
    pub value: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisplacementVec {
    pub cell_name: String,
    pub from_dbu: [i64; 2],
    pub to_dbu: [i64; 2],
    pub manhattan_dbu: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaChangeKind {
    AddedCts,
    AddedEco,
    AddedTap,
    AddedFiller,
    AddedOther,
    Resized,
    Moved,
    Removed,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RevisionDelta {
    pub rev_a: String,
    pub rev_b: String,
    pub displacements: Vec<DisplacementVec>,
    pub changed_cells: Vec<(String, Rect, DeltaChangeKind)>,
    pub max_displacement_dbu: i64,
    pub mean_displacement_dbu: f64,
    pub added_count: usize,
    pub resized_count: usize,
    pub removed_count: usize,
    pub hpwl_delta_dbu: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AnalysisOverlays {
    pub density: Option<HeatmapGrid>,
    pub congestion: Option<HeatmapGrid>,
    pub ir_drop: Option<HeatmapGrid>,
    pub em_util: Option<HeatmapGrid>,
    pub cts: Option<CtsOverlay>,
    pub timing_paths: Vec<TimingPathOverlay>,
    pub flylines: Vec<FlylineBundle>,
    pub pin_migrations: Vec<PinMigrationArrow>,
    pub diagnostics: Vec<DiagnosticMarker>,
    pub delta: Option<RevisionDelta>,
}

impl AnalysisOverlays {
    pub fn heatmap(&self, kind: HeatmapKind) -> Option<&HeatmapGrid> {
        match kind {
            HeatmapKind::None => None,
            HeatmapKind::PlacementDensity => self.density.as_ref(),
            HeatmapKind::RoutingCongestion => self.congestion.as_ref(),
            HeatmapKind::IrDrop => self.ir_drop.as_ref(),
            HeatmapKind::EmUtilization => self.em_util.as_ref(),
        }
    }
}

mod reports;
mod spatial;
use crate::scene::{CellRole, NetClassKind, center};
pub use reports::{
    attach_antenna_report_json, attach_ir_overlay_json, attach_pin_plan_json,
    attach_timing_report_json,
};
pub(crate) use spatial::bundles;

/// Refresh intrinsic overlays without discarding attached reports or revision annotations.
pub fn recompute_builtin_overlays(scene: &mut RoadScene) {
    let (density, congestion) = spatial::grids(scene);
    scene.overlays.density = Some(density);
    scene.overlays.congestion = Some(congestion);
    scene.overlays.cts = spatial::clock(scene);
    // Loaders compute bundles while exact pin ownership is available.
    // Preserve the aggregate centroid through redraws and refresh moved macros.
    if scene.overlays.flylines.is_empty() {
        scene.overlays.flylines = spatial::estimated_bundles(scene);
    } else {
        let macros: std::collections::HashMap<_, _> = scene
            .cells
            .iter()
            .filter(|c| c.role.is_macro())
            .map(|c| (c.name.as_str(), center(c.rect)))
            .collect();
        scene.overlays.flylines.retain_mut(|f| {
            let Some(&from) = macros.get(f.from_name.as_str()) else {
                return false;
            };
            f.from_dbu = from;
            if f.to_name != "Standard cells" {
                let Some(&to) = macros.get(f.to_name.as_str()) else {
                    return false;
                };
                f.to_dbu = to;
            }
            true
        });
    }
    let diagnostics = &mut scene.overlays.diagnostics;
    diagnostics.retain(|d| !d.id.starts_with("connectivity:"));
    let mut omitted = 0;
    for n in &scene.nets {
        if matches!(n.class_kind, NetClassKind::Power | NetClassKind::Ground) {
            continue;
        }
        let category = if n.pin_count < 2 {
            "floating"
        } else if !n.routed {
            "unrouted"
        } else {
            continue;
        };
        if diagnostics.len() >= 16_384 {
            omitted += 1;
            continue;
        }
        diagnostics.push(DiagnosticMarker {
            id: format!("connectivity:{}", n.id),
            category: category.into(),
            severity: if category == "floating" {
                DiagnosticSeverity::Warning
            } else {
                DiagnosticSeverity::Info
            },
            label: format!("{} · {category}", n.name),
            rect: n.bbox.unwrap_or(scene.core_area),
            net: Some(n.name.clone()),
            instance: None,
            value: None,
        });
    }
    if omitted > 0 {
        diagnostics.push(DiagnosticMarker {
            id: "connectivity:truncated".into(),
            category: "truncated".into(),
            severity: DiagnosticSeverity::Warning,
            label: format!("{omitted} more connectivity markers"),
            rect: scene.core_area,
            net: None,
            instance: None,
            value: Some(omitted as f64),
        });
    }
}

/// Measure motion at placement origins so resizing alone does not count as a move.
pub fn compute_revision_delta(scene_a: &RoadScene, scene_b: &RoadScene) -> RevisionDelta {
    use DeltaChangeKind::*;
    let mut d = RevisionDelta {
        rev_a: scene_a.revision.clone(),
        rev_b: scene_b.revision.clone(),
        hpwl_delta_dbu: scene_b
            .qor
            .total_hpwl_dbu
            .saturating_sub(scene_a.qor.total_hpwl_dbu),
        ..RevisionDelta::default()
    };
    let mut by_name: std::collections::HashMap<_, _> =
        scene_a.cells.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut total = 0u128;
    for b in &scene_b.cells {
        let change = if let Some(a) = by_name.remove(b.name.as_str()) {
            let dx = a.rect.lx.abs_diff(b.rect.lx);
            let dy = a.rect.ly.abs_diff(b.rect.ly);
            let dist = dx.saturating_add(dy).min(i64::MAX as u64) as i64;
            if dist > 0 {
                total += dist as u128;
                d.max_displacement_dbu = d.max_displacement_dbu.max(dist);
                d.displacements.push(DisplacementVec {
                    cell_name: b.name.clone(),
                    from_dbu: [a.rect.lx, a.rect.ly],
                    to_dbu: [b.rect.lx, b.rect.ly],
                    manhattan_dbu: dist,
                });
            }
            let size = |r: Rect| [r.ux.abs_diff(r.lx), r.uy.abs_diff(r.ly)];
            if a.master != b.master || size(a.rect) != size(b.rect) {
                d.resized_count += 1;
                Resized
            } else if dist > 0 {
                Moved
            } else {
                continue;
            }
        } else {
            d.added_count += 1;
            match b.role {
                CellRole::ClockBuffer => AddedCts,
                CellRole::ResizerEco => AddedEco,
                CellRole::Tap => AddedTap,
                CellRole::Filler => AddedFiller,
                _ => AddedOther,
            }
        };
        d.changed_cells.push((b.name.clone(), b.rect, change));
    }
    for a in &scene_a.cells {
        if by_name.contains_key(a.name.as_str()) {
            d.removed_count += 1;
            d.changed_cells.push((a.name.clone(), a.rect, Removed));
        }
    }
    d.mean_displacement_dbu = total as f64 / d.displacements.len().max(1) as f64;
    d
}
