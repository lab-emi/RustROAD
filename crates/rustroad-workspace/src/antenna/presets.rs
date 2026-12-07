// SPDX-License-Identifier: Apache-2.0
use super::{
    AntennaRequest, AntennaStats, CheckRow, GateDamage, LayerAntenna, Prepared, RATIO_SCALE,
    ROW_SLOT_BYTES, Rows, Shape, SourceCheck, area_at, charge_work, fail, pin_antenna, rules_for,
    terminal_info,
};
use crate::{Error, Result};
use rustroad_core::{Design, connectivity::ConnectedDesign};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;

const SKY130: &str = include_str!("../../../../fixtures/pdk/sky130-antenna.json");
const IHP: &str = include_str!("../../../../fixtures/pdk/ihp-antenna.json");
const GF180: &str = include_str!("../../../../fixtures/pdk/gf180-antenna.json");
pub(super) const SKY130_AXES: &str =
    include_str!("../../../../fixtures/pdk/sky130-contact-sidewall-axes.json");

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AntennaPdk {
    #[serde(rename = "sky130A", alias = "sky130")]
    Sky130,
    #[serde(rename = "ihp-sg13g2", alias = "ihp")]
    Ihp,
    #[serde(rename = "gf180mcuD", alias = "gf180")]
    Gf180,
}

impl FromStr for AntennaPdk {
    type Err = crate::Error;

    fn from_str(pdk: &str) -> Result<Self> {
        match pdk.trim().to_ascii_lowercase().as_str() {
            "sky130" | "sky130a" | "sky130-a" | "sky130_a" => Ok(Self::Sky130),
            "ihp" | "ihp-sg13g2" | "ihp_sg13g2" | "sg13g2" => Ok(Self::Ihp),
            "gf180" | "gf180mcu" | "gf180mcud" | "gf180mcu-d" | "gf180mcu_d" => Ok(Self::Gf180),
            _ => Err(fail(
                "ANTENNA_PDK",
                format!("unknown PDK preset '{pdk}' (expected ihp-sg13g2, sky130A, or gf180mcuD)"),
            )),
        }
    }
}

impl AntennaPdk {
    pub fn name(self) -> &'static str {
        match self {
            Self::Sky130 => "sky130A",
            Self::Ihp => "ihp-sg13g2",
            Self::Gf180 => "gf180mcuD",
        }
    }

    pub(super) fn model_path(self) -> PathBuf {
        PathBuf::from(format!("builtin:{}", self.name()))
    }

    pub(super) fn from_model_path(path: &Path) -> Result<Option<Self>> {
        path.to_str()
            .and_then(|path| path.strip_prefix("builtin:"))
            .map(str::parse)
            .transpose()
    }

    pub(super) fn detect(technology: &crate::pdk::Technology) -> Result<Option<Self>> {
        for (marker, pdk) in [
            ("li1", Self::Sky130),
            ("TopMetal1", Self::Ihp),
            ("Metal1", Self::Gf180),
        ] {
            if technology.layers.iter().any(|layer| layer.name == marker) {
                let (profile, _) = pdk.profile()?;
                if profile
                    .routing_layers
                    .iter()
                    .all(|name| technology.layers.iter().any(|layer| &layer.name == name))
                {
                    return Ok(Some(pdk));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn profile(self) -> Result<(Profile, SourceCheck)> {
        let text = match self {
            Self::Sky130 => SKY130,
            Self::Ihp => IHP,
            Self::Gf180 => GF180,
        };
        let profile: Profile = serde_json::from_str(text)?;
        if profile.schema != "rustroad.antenna-pdk.v1" || profile.pdk != self.name() {
            return Err(fail("ANTENNA_PDK", "invalid built-in profile identity"));
        }
        Ok((
            profile,
            SourceCheck {
                role: "antenna_pdk_profile".into(),
                path: self.model_path(),
                sha256: format!("{:x}", Sha256::digest(text)),
            },
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    schema: String,
    pdk: String,
    pub routing_layers: Vec<String>,
    pub default_diode: String,
    pub pin_contact: Option<PinContact>,
    layer_rules: Vec<LayerRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PinContact {
    pub layer: String,
    pub area_ratio: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerRule {
    layers: Vec<String>,
    area_ratio: Option<i64>,
    sidewall_ratio: Option<i64>,
    #[serde(default)]
    diff_sidewall_linear: Option<[i64; 2]>,
    thickness_um: Option<String>,
    #[serde(default)]
    cumulative: bool,
}

/// Conservative lower envelope of an optional LEF PWL curve and a foundry linear
/// diode rule `intercept + slope_per_um2 * diff_um2`, preserving exact compliance
/// with both the technology LEF and the foundry GDS antenna deck.
fn cap_ratio_with_linear(
    existing: Option<&rustroad_formats::lef::AntennaRatio>,
    intercept: i64,
    slope_per_um2: i64,
    dbu2: i64,
) -> rustroad_formats::lef::AntennaRatio {
    use rustroad_formats::lef::AntennaRatio;
    let s = RATIO_SCALE as f64;
    let d2 = dbu2.max(1) as f64;
    let lin = |x_dbu2: f64| -> f64 { intercept as f64 + slope_per_um2 as f64 * (x_dbu2 / d2) };
    let lef_pts: Vec<[f64; 2]> = match existing {
        Some(AntennaRatio::Pwl(pts)) if !pts.is_empty() => {
            pts.iter().map(|q| [q[0] as f64, q[1] as f64 / s]).collect()
        }
        Some(AntennaRatio::Value(v)) => vec![[0.0, *v as f64 / s]],
        _ => {
            let max_x = dbu2.saturating_mul(25);
            return AntennaRatio::Pwl(vec![
                [0, intercept * RATIO_SCALE],
                [max_x, (intercept + 25 * slope_per_um2) * RATIO_SCALE],
            ]);
        }
    };
    let eval_lef = |x: f64| -> f64 {
        if x <= lef_pts[0][0] {
            return lef_pts[0][1];
        }
        for w in lef_pts.windows(2) {
            if x <= w[1][0] {
                let span = (w[1][0] - w[0][0]).max(1e-12);
                return w[0][1] + (w[1][1] - w[0][1]) * ((x - w[0][0]) / span);
            }
        }
        lef_pts[lef_pts.len() - 1][1]
    };
    let mut xs: Vec<f64> = lef_pts.iter().map(|p| p[0]).collect();
    if xs[0] > 0.0 {
        xs.insert(0, 0.0);
    }
    let last_x = *xs.last().unwrap_or(&0.0);
    let cap_y = lef_pts[lef_pts.len() - 1][1];
    for w in lef_pts.windows(2) {
        let dx = w[1][0] - w[0][0];
        if dx <= 0.0 {
            continue;
        }
        let m_lef = (w[1][1] - w[0][1]) / dx;
        let m_lin = slope_per_um2 as f64 / d2;
        let denom = m_lef - m_lin;
        if denom.abs() > 1e-18 {
            let xi = (intercept as f64 - (w[0][1] - m_lef * w[0][0])) / denom;
            if xi > w[0][0] && xi < w[1][0] {
                xs.push(xi);
            }
        }
    }
    if slope_per_um2 > 0 {
        let x_cap = (cap_y - intercept as f64) * d2 / (slope_per_um2 as f64);
        if x_cap > last_x && x_cap.is_finite() {
            xs.push(x_cap);
        }
    }
    xs.sort_by(f64::total_cmp);
    let mut out: Vec<[i64; 2]> = Vec::with_capacity(xs.len());
    for x in xs {
        let xi = x.round() as i64;
        if out.last().is_some_and(|p| p[0] == xi) {
            continue;
        }
        let y = eval_lef(x).min(lin(x));
        out.push([xi, (y * s).round() as i64]);
    }
    AntennaRatio::Pwl(out)
}

impl Profile {
    /// Use the imported LEF's PWL diffusion curves and any explicit rules.
    /// Fill the unprotected ratios and missing rules from the PDK deck.
    pub(super) fn add_rules(
        &self,
        rules: &mut HashMap<String, LayerAntenna>,
        dbu2: i64,
    ) -> Result<HashMap<String, i64>> {
        let mut thickness = HashMap::new();
        for rule in &self.layer_rules {
            let scaled = |ratio: i64| ratio * RATIO_SCALE;
            let thickness_1e4 = rule
                .thickness_um
                .as_deref()
                .map(|value| rustroad_formats::lef::parse_micron_dbu(value, 10_000))
                .transpose()
                .map_err(|error| fail("ANTENNA_PDK", error))?;
            for name in &rule.layers {
                let layer = rules.entry(name.clone()).or_insert_with(|| LayerAntenna {
                    layer: name.clone(),
                    ..LayerAntenna::default()
                });
                if let Some(area_ratio) = rule.area_ratio {
                    let slot = if rule.cumulative {
                        &mut layer.cum_area_ratio
                    } else {
                        &mut layer.area_ratio
                    };
                    slot.get_or_insert_with(|| scaled(area_ratio));
                }
                if let Some(sidewall_ratio) = rule.sidewall_ratio {
                    layer
                        .side_area_ratio
                        .get_or_insert_with(|| scaled(sidewall_ratio));
                }
                if let Some([intercept, slope_per_um2]) = rule.diff_sidewall_linear {
                    layer.diff_side_area_ratio = Some(cap_ratio_with_linear(
                        layer.diff_side_area_ratio.as_ref(),
                        intercept,
                        slope_per_um2,
                        dbu2,
                    ));
                }
                if let Some(value) = thickness_1e4 {
                    thickness.insert(name.clone(), value);
                }
            }
        }
        Ok(thickness)
    }
}

/// Contacts below the first routed layer belong to individual cell pins at
/// their process stage. Only declared pin area or explicit LEF contact
/// geometry is charged here.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_pin_contacts(
    prep: &Prepared,
    design: &Design,
    model: &ConnectedDesign,
    net: &str,
    shapes: &[Shape],
    request: &AntennaRequest,
    stats: &mut AntennaStats,
    rows: &mut Rows,
    damage: &mut HashMap<usize, GateDamage>,
) -> Result<()> {
    let Some((contact, rank)) = &prep.pin_contact else {
        return Ok(());
    };
    charge_work(&mut stats.work, shapes.len(), request.max_work)?;
    let rule = LayerAntenna {
        area_ratio: Some(contact.area_ratio * RATIO_SCALE),
        ..LayerAntenna::default()
    };
    for terminal in shapes
        .iter()
        .filter_map(|s| s.terminal)
        .collect::<BTreeSet<_>>()
    {
        let Some(pin) = pin_antenna(prep, model, terminal) else {
            continue;
        };
        let (gate, diffusion, _) = area_at(pin, *rank);
        if gate <= 0 || pin.contact_area <= 0 {
            continue;
        }
        let label = terminal_info(prep, design, model, terminal, None).0;
        let gate_area_um2 = gate as f64 / prep.dbu2;
        let diff_area_um2 = diffusion as f64 / prep.dbu2;
        let metal_um2 = pin.contact_area as f64 / prep.dbu2;
        let ratio = metal_um2 / gate_area_um2;
        let limit = contact.area_ratio as f64;
        let effective_limit = limit * (1.0 - request.safety_margin);
        if rows.data.len() >= request.max_rows {
            return Err(Error::Budget("ANTENNA: max_rows".into()));
        }
        rows.charge_row(ROW_SLOT_BYTES + 512 + net.len() + 2 * label.len(), stats)?;
        damage.entry(terminal).or_default().cut += ratio;
        stats.partial_nets_checked += 1;
        stats.cumulative_gate_updates += 1;
        rows.data.push(CheckRow {
            net: net.into(),
            layer: contact.layer.clone(),
            kind: "area".into(),
            gates: vec![label.clone()],
            diffusions: if diffusion > 0 {
                vec![label]
            } else {
                Vec::new()
            },
            gate_area_um2,
            diff_area_um2,
            metal_um2,
            effective_metal_um2: None,
            denominator_um2: gate_area_um2,
            ratio,
            limit,
            effective_limit,
            rule: "PDK_CONTACT_AREA_RATIO".into(),
            rules: rules_for(&rule, prep.dbu2, false, false),
            violated: ratio > effective_limit,
            exceeds_lef_limit: ratio > limit,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustroad_formats::lef::AntennaRatio;

    #[test]
    fn deck_presets_supply_unprotected_rules_and_preserve_lef_diffusion() {
        let pwl = AntennaRatio::Pwl(vec![[0, 3 * RATIO_SCALE], [400_000, 20 * RATIO_SCALE]]);
        let mut rules = HashMap::from([(
            "mcon".into(),
            LayerAntenna {
                diff_area_ratio: Some(pwl.clone()),
                ..LayerAntenna::default()
            },
        )]);
        let (sky, source) = AntennaPdk::Sky130.profile().unwrap();
        let thickness = sky.add_rules(&mut rules, 1_000_000).unwrap();
        let contact = sky.pin_contact.unwrap();
        assert_eq!((contact.layer.as_str(), contact.area_ratio), ("licon", 3));
        assert_eq!(rules["mcon"].diff_area_ratio, Some(pwl));
        assert_eq!(rules["mcon"].area_ratio, Some(3 * RATIO_SCALE));
        assert_eq!(rules["via4"].area_ratio, Some(6 * RATIO_SCALE));
        assert_eq!(thickness["met3"], 8450);
        assert_eq!(source.path, PathBuf::from("builtin:sky130A"));

        let mut rules = HashMap::new();
        AntennaPdk::Ihp
            .profile()
            .unwrap()
            .0
            .add_rules(&mut rules, 1_000_000)
            .unwrap();
        assert_eq!(rules["TopMetal2"].cum_area_ratio, Some(200 * RATIO_SCALE));
        assert_eq!(rules["TopVia2"].cum_area_ratio, Some(20 * RATIO_SCALE));

        let mut rules = HashMap::new();
        let thickness = AntennaPdk::Gf180
            .profile()
            .unwrap()
            .0
            .add_rules(&mut rules, 1_000_000)
            .unwrap();
        assert_eq!(rules["Metal5"].side_area_ratio, Some(400 * RATIO_SCALE));
        assert_eq!(rules["Via4"].area_ratio, Some(20 * RATIO_SCALE));
        assert_eq!(thickness["Metal5"], 10025);
        assert_eq!(
            format!("{:x}", Sha256::digest(SKY130_AXES)),
            "17a51dd593c66c8fc6ff3e1d32f9c9c86e32c98f288a652b0a27cebd6571dd8e",
        );
    }
}
