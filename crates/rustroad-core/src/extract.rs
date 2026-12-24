// SPDX-License-Identifier: Apache-2.0
//! Adapter delegating `RustROAD` native RC extraction to the standalone
//! `rustrcx-core` crate while preserving zero-copy virtual cell geometry and
//! exact API compatibility.

use crate::instance_obstacles::InstanceObstacles;
use crate::routing::{RouteLayer, RouteVia, Routes, Terminal};
use crate::{Error, Rect, Result};

pub use rustrcx_core::extract::{
    CANDIDATE_SCRATCH_BYTES, CANDIDATE_SCRATCH_CEILING_BYTES, ExtractLimits, ExtractMemory,
    ExtractStats, MAX_CANDIDATES_CEILING, MAX_TILE_UNITS, PassiveOwner, RcContext, RcCoupling,
    RcLayer, RcNet, RcNetwork, RcNode, RcTech, RouteCalibration,
};

#[inline]
fn to_rcx_rect(r: Rect) -> rustrcx_core::Rect {
    rustrcx_core::Rect::new(r.lx, r.ly, r.ux, r.uy)
}

#[inline]
fn from_rcx_rect(r: rustrcx_core::Rect) -> Rect {
    Rect {
        lx: r.lx,
        ly: r.ly,
        ux: r.ux,
        uy: r.uy,
    }
}

fn from_rcx_err(e: rustrcx_core::Error) -> Error {
    match e {
        rustrcx_core::Error::Invalid(s) => Error::Invalid(s),
        rustrcx_core::Error::Budget(s) => Error::Budget(s),
        rustrcx_core::Error::Io(io) => Error::Invalid(io.to_string()),
    }
}

fn to_rcx_err(e: Error) -> rustrcx_core::Error {
    match e {
        Error::Invalid(s) => rustrcx_core::Error::Invalid(s),
        Error::Budget(s) => rustrcx_core::Error::Budget(s),
        other => rustrcx_core::Error::Invalid(other.to_string()),
    }
}

/// Zero-copy [`rustrcx_core::PassiveInstanceSource`] wrapper around [`InstanceObstacles`].
struct ObstaclesAdapter<'a>(&'a InstanceObstacles);

impl rustrcx_core::PassiveInstanceSource for ObstaclesAdapter<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn virtual_shapes(&self) -> u64 {
        self.0.virtual_shapes()
    }

    fn has_pin_ids(&self) -> bool {
        self.0.has_pin_ids()
    }

    fn shape_count(&self, instance: usize) -> Option<usize> {
        self.0.shape_count(instance)
    }

    fn shape(
        &self,
        instance: usize,
        ordinal: usize,
    ) -> rustrcx_core::Result<(rustrcx_core::ir::Blockage, Option<u32>)> {
        let (b, pin) = self.0.shape(instance, ordinal).map_err(to_rcx_err)?;
        Ok((
            rustrcx_core::ir::Blockage {
                layer: b.layer,
                rect: to_rcx_rect(b.rect),
                net: b.net,
            },
            pin,
        ))
    }

    fn bounds(&self, instance: usize) -> rustrcx_core::Result<Option<rustrcx_core::Rect>> {
        Ok(self
            .0
            .bounds(instance)
            .map_err(to_rcx_err)?
            .map(to_rcx_rect))
    }

    fn has_layer(&self, layer: u32) -> bool {
        self.0.has_layer(layer)
    }

    fn instance_layer_mask(&self, instance: usize) -> u64 {
        self.0.instance_layers(instance).fold(0u64, |mask, layer| {
            mask | rustrcx_core::ir::layer_bit(layer)
        })
    }

    fn validate(&self, layer_count: usize, max_obstacles: usize) -> rustrcx_core::Result<()> {
        let limits = crate::routing::RouteLimits {
            max_obstacles,
            ..Default::default()
        };
        self.0.validate(layer_count, &limits).map_err(to_rcx_err)
    }

    fn visit_near(
        &self,
        instance: usize,
        layer: u32,
        query: rustrcx_core::Rect,
        probe: &mut dyn FnMut() -> rustrcx_core::Result<()>,
        visitor: &mut dyn FnMut(
            usize,
            rustrcx_core::ir::Blockage,
            Option<u32>,
        ) -> rustrcx_core::Result<bool>,
    ) -> rustrcx_core::Result<bool> {
        self.0
            .visit_near(
                instance,
                layer,
                from_rcx_rect(query),
                || probe().map_err(from_rcx_err),
                |ordinal, b, pin| {
                    visitor(
                        ordinal,
                        rustrcx_core::ir::Blockage {
                            layer: b.layer,
                            rect: to_rcx_rect(b.rect),
                            net: b.net,
                        },
                        pin,
                    )
                    .map_err(from_rcx_err)
                },
            )
            .map_err(to_rcx_err)
    }
}

/// Passive conductor shape in `RustROAD` coordinates.
#[derive(Clone, Debug)]
pub struct PassiveShape {
    pub layer: u32,
    pub rect: Rect,
    pub owner: PassiveOwner,
}

/// Virtual cell passive geometry handle for `RustROAD` extraction.
#[derive(Clone, Copy)]
pub struct InstancedPassive<'a> {
    pub geometry: &'a InstanceObstacles,
    /// True for signal net ids; supply and synthetic rail-tie nets are ground.
    pub signal_nets: &'a [bool],
}

/// Input bundle for [`extract_cpu_ref`].
pub struct ExtractInput<'a> {
    pub layers: &'a [RouteLayer],
    pub vias: &'a [RouteVia],
    pub routes: &'a Routes,
    pub nets: Option<&'a [bool]>,
    pub terminals: &'a [Terminal],
    pub passive: &'a [PassiveShape],
    pub instances: Option<InstancedPassive<'a>>,
    pub held_bytes: u64,
    pub tech: &'a RcTech,
}

/// Run bounded per-net RC-tree extraction via `rustrcx-core`.
pub fn extract_cpu_ref(input: &ExtractInput<'_>, limits: &ExtractLimits) -> Result<RcNetwork> {
    let layers: Vec<rustrcx_core::ir::RouteLayer> = input
        .layers
        .iter()
        .map(|l| rustrcx_core::ir::RouteLayer {
            name: l.name.clone(),
            width: l.width,
            spacing: l.spacing,
            vertical: l.vertical,
        })
        .collect();
    let vias: Vec<rustrcx_core::ir::RouteVia> = input
        .vias
        .iter()
        .map(|v| rustrcx_core::ir::RouteVia {
            name: v.name.clone(),
            lower: v.lower,
            upper: v.upper,
            shapes: v
                .shapes
                .iter()
                .map(|s| rustrcx_core::ir::LayerRect {
                    layer: s.layer,
                    rect: to_rcx_rect(s.rect),
                })
                .collect(),
        })
        .collect();
    let routes = rustrcx_core::ir::Routes {
        wires: input
            .routes
            .wires
            .iter()
            .map(|w| rustrcx_core::ir::Wire {
                net: w.net,
                layer: w.layer,
                start: w.start,
                end: w.end,
            })
            .collect(),
        vias: input
            .routes
            .vias
            .iter()
            .map(|v| rustrcx_core::ir::Via {
                net: v.net,
                kind: v.kind,
                at: v.at,
            })
            .collect(),
        access: input
            .routes
            .access
            .iter()
            .map(|a| rustrcx_core::ir::Access {
                net: a.net,
                pin: a.pin,
                layer: a.layer,
                at: a.at,
            })
            .collect(),
        patches: input
            .routes
            .patches
            .iter()
            .map(|p| rustrcx_core::ir::Patch {
                net: p.net,
                layer: p.layer,
                rect: to_rcx_rect(p.rect),
            })
            .collect(),
        nets: input.routes.nets.clone(),
    };
    let terminals: Vec<rustrcx_core::ir::Terminal> = input
        .terminals
        .iter()
        .map(|t| rustrcx_core::ir::Terminal {
            pin: t.pin,
            net: t.net,
            driver: t.driver,
        })
        .collect();
    let passive: Vec<rustrcx_core::extract::PassiveShape> = input
        .passive
        .iter()
        .map(|p| rustrcx_core::extract::PassiveShape {
            layer: p.layer,
            rect: to_rcx_rect(p.rect),
            owner: p.owner,
        })
        .collect();

    let adapter = input.instances.map(|inst| ObstaclesAdapter(inst.geometry));
    let instances = match (&adapter, input.instances) {
        (Some(a), Some(inst)) => Some(rustrcx_core::extract::InstancedPassive {
            geometry: a,
            signal_nets: inst.signal_nets,
        }),
        _ => None,
    };

    let rcx_input = rustrcx_core::extract::ExtractInput {
        layers: &layers,
        vias: &vias,
        routes: &routes,
        nets: input.nets,
        terminals: &terminals,
        passive: &passive,
        instances,
        held_bytes: input.held_bytes,
        tech: input.tech,
    };

    rustrcx_core::extract::extract_cpu_ref(&rcx_input, limits).map_err(from_rcx_err)
}
