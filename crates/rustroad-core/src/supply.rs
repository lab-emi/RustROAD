// SPDX-License-Identifier: Apache-2.0
//! Bounded, exact-DBU grid shared by placement, routing and verification.
//! Supply wires have square endcaps extending half the width beyond each end.

use crate::Rect;
use crate::power::RailPolarity;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyLimits {
    pub max_rails: usize,
    pub max_wires: usize,
    pub max_vias: usize,
    pub max_work: usize,
    pub max_via_shapes: usize,
}
impl Default for SupplyLimits {
    fn default() -> Self {
        Self {
            max_rails: 200_000,
            max_wires: 500_000,
            max_vias: 2_000_000,
            max_work: 20_000_000,
            max_via_shapes: 256,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupplyWire {
    pub polarity: RailPolarity,
    pub layer: String,
    pub width: i64,
    pub start: [i64; 2],
    pub end: [i64; 2],
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupplyVia {
    pub polarity: RailPolarity,
    pub name: String,
    pub at: [i64; 2],
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupplyPort {
    pub polarity: RailPolarity,
    pub layer: String,
    pub rect: Rect,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupplyGrid {
    pub wires: Vec<SupplyWire>,
    pub vias: Vec<SupplyVia>,
    pub ports: Vec<SupplyPort>,
    pub work_units: usize,
    pub scope: String,
    pub drc_status: String,
}
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct SupplyError {
    pub code: &'static str,
    pub message: String,
}
type Result<T> = std::result::Result<T, SupplyError>;
fn failure(code: &'static str, message: impl Into<String>) -> SupplyError {
    SupplyError {
        code,
        message: message.into(),
    }
}
fn invalid(message: impl Into<String>) -> SupplyError {
    failure("INVALID_SUPPLY_INPUT", message)
}
fn overflow() -> SupplyError {
    failure("SUPPLY_GEOMETRY_OVERFLOW", "integer coordinate overflow")
}
fn bounded_i64(value: i128) -> Result<i64> {
    i64::try_from(value).map_err(|_| overflow())
}
/// Square-capped metal extent used both for construction and independent export.
pub fn wire_bounds(wire: &SupplyWire) -> Result<Rect> {
    if wire.width <= 0 || wire.width % 2 != 0 {
        return Err(invalid("wire width must be positive and even"));
    }
    if wire.start[0] != wire.end[0] && wire.start[1] != wire.end[1] {
        return Err(invalid("supply wire is not orthogonal"));
    }
    let half = i128::from(wire.width / 2);
    Ok(Rect {
        lx: bounded_i64(i128::from(wire.start[0].min(wire.end[0])) - half)?,
        ly: bounded_i64(i128::from(wire.start[1].min(wire.end[1])) - half)?,
        ux: bounded_i64(i128::from(wire.start[0].max(wire.end[0])) + half)?,
        uy: bounded_i64(i128::from(wire.start[1].max(wire.end[1])) + half)?,
    })
}
