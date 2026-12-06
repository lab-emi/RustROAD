// SPDX-License-Identifier: Apache-2.0
#![deny(unsafe_code)]

//! Deterministic analysis of a single on-chip power or ground network.

use serde::de::DeserializeOwned;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

pub mod em;
pub mod loads;
pub mod mesh;
pub mod overlay;
pub mod pdn;
pub mod solver;
pub mod tech;

#[derive(Clone, Debug)]
pub struct IrLimits {
    pub max_input_bytes: usize,
    pub max_name_bytes: usize,
    pub max_tech_rules: usize,
    pub max_corners: usize,
    pub max_shapes: usize,
    pub max_vias: usize,
    pub max_pads: usize,
    pub max_instances: usize,
    pub max_nodes: usize,
    pub max_branches: usize,
    pub max_geometry_work: usize,
    pub max_direct_nodes: usize,
    pub max_pcg_iterations: usize,
    pub max_pulses: usize,
    pub max_transient_steps: usize,
    pub max_transient_work: usize,
}

impl Default for IrLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 1 << 30,
            max_name_bytes: 16 << 10,
            max_tech_rules: 1_024,
            max_corners: 64,
            max_shapes: 2_000_000,
            max_vias: 2_000_000,
            max_pads: 250_000,
            max_instances: 4_000_000,
            max_nodes: 2_000_000,
            max_branches: 6_000_000,
            max_geometry_work: 250_000_000,
            max_direct_nodes: 250_000,
            max_pcg_iterations: 20_000,
            max_pulses: 100_000,
            max_transient_steps: 20_000,
            max_transient_work: 300_000_000,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct IrError {
    pub code: &'static str,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, IrError>;

impl IrError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn invalid(message: impl Into<String>) -> IrError {
    IrError::new("INVALID_PDN", message)
}

fn check_limit(count: usize, limit: usize, what: &str) -> Result<()> {
    if count > limit {
        return Err(IrError::new("IR_BUDGET_EXCEEDED", what));
    }
    Ok(())
}

fn charge(work: &mut usize, amount: usize, limit: usize, what: &str) -> Result<()> {
    *work = work.saturating_add(amount);
    check_limit(*work, limit, what)
}

fn check_name(name: &str, limits: &IrLimits) -> Result<()> {
    check_limit(name.len(), limits.max_name_bytes, "name length")?;
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(invalid("empty name or control character in name"));
    }
    Ok(())
}

pub(crate) fn read_input(path: &Path, limits: &IrLimits) -> Result<Vec<u8>> {
    let read = || -> std::io::Result<Vec<u8>> {
        let file = File::open(path)?;
        let mut bytes = Vec::new();
        BufReader::new(file)
            .take((limits.max_input_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes =
        read().map_err(|error| IrError::new("IR_IO", format!("{}: {error}", path.display())))?;
    check_limit(bytes.len(), limits.max_input_bytes, "input bytes")?;
    Ok(bytes)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path, limits: &IrLimits) -> Result<T> {
    serde_json::from_slice(&read_input(path, limits)?)
        .map_err(|error| invalid(format!("{}: {error}", path.display())))
}

pub(crate) fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

pub(crate) fn nonnegative(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}
