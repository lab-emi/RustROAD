// SPDX-License-Identifier: Apache-2.0
//! Resistance and current limits for a named BEOL stack.

use crate::{IrLimits, Result, check_limit, check_name, invalid, positive, read_json};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const SCHEMA: &str = "rustroad.ir-tech.v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LayerRule {
    pub r_sheet_ohm_per_sq: f64,
    pub thickness_um: f64,
    pub em_max_ma_per_um: f64,
    pub em_max_a_per_m2: f64,
    #[serde(default)]
    pub corner_squares: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ViaRule {
    pub r_cut_ohm: f64,
    pub em_max_ma_per_cut: f64,
    #[serde(default)]
    pub layers: Option<[String; 2]>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IrTech {
    pub schema: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default = "default_corner_squares")]
    pub corner_squares: f64,
    pub layers: BTreeMap<String, LayerRule>,
    #[serde(default)]
    pub vias: BTreeMap<String, ViaRule>,
}

fn default_corner_squares() -> f64 {
    0.56
}

impl IrTech {
    pub fn read(path: &Path, limits: &IrLimits) -> Result<Self> {
        let tech: Self = read_json(path, limits)?;
        tech.validate(limits)?;
        Ok(tech)
    }

    pub fn validate(&self, limits: &IrLimits) -> Result<()> {
        check_limit(self.layers.len(), limits.max_tech_rules, "metal rules")?;
        check_limit(self.vias.len(), limits.max_tech_rules, "via rules")?;
        let valid_corner = |v| positive(v) && v <= 1.0;
        if self.schema != SCHEMA || self.layers.is_empty() || !valid_corner(self.corner_squares) {
            return Err(invalid(
                "invalid IR technology schema, layers, or corner_squares",
            ));
        }
        for (name, rule) in &self.layers {
            check_name(name, limits)?;
            if ![
                rule.r_sheet_ohm_per_sq,
                rule.thickness_um,
                rule.em_max_ma_per_um,
                rule.em_max_a_per_m2,
            ]
            .into_iter()
            .all(positive)
                || !valid_corner(rule.corner_squares.unwrap_or(self.corner_squares))
            {
                return Err(invalid(format!("invalid metal rule for {name}")));
            }
        }
        for (name, rule) in &self.vias {
            check_name(name, limits)?;
            if !positive(rule.r_cut_ohm)
                || !positive(rule.em_max_ma_per_cut)
                || rule.layers.as_ref().is_some_and(|[a, b]| {
                    a == b || !self.layers.contains_key(a) || !self.layers.contains_key(b)
                })
            {
                return Err(invalid(format!("invalid via rule for {name}")));
            }
        }
        Ok(())
    }
}
