// SPDX-License-Identifier: Apache-2.0
//! Unified case-insensitive `--pdk` parser shared across CLI subcommands.

use rustroad_workspace::antenna::AntennaPdk;
use rustroad_workspace::latchup_density::LatchupPdk;
use std::fmt;
use std::str::FromStr;

/// Canonical open-source PDKs supported across RustROAD subcommands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PdkChoice {
    IhpSg13g2,
    Sky130A,
    Gf180mcuD,
}

impl PdkChoice {
    /// Canonical PDK identifier (`ihp-sg13g2`, `sky130A`, `gf180mcuD`).
    pub(crate) const fn canonical_name(self) -> &'static str {
        match self {
            Self::IhpSg13g2 => "ihp-sg13g2",
            Self::Sky130A => "sky130A",
            Self::Gf180mcuD => "gf180mcuD",
        }
    }

    /// Short key expected by `rustroad_flow::steps::rc_profile`.
    pub(crate) const fn rc_profile_key(self) -> &'static str {
        match self {
            Self::IhpSg13g2 => "ihp",
            Self::Sky130A => "sky130",
            Self::Gf180mcuD => "gf180",
        }
    }

    pub(crate) const fn into_antenna(self) -> AntennaPdk {
        match self {
            Self::IhpSg13g2 => AntennaPdk::Ihp,
            Self::Sky130A => AntennaPdk::Sky130,
            Self::Gf180mcuD => AntennaPdk::Gf180,
        }
    }

    pub(crate) const fn into_latchup(self) -> LatchupPdk {
        match self {
            Self::IhpSg13g2 => LatchupPdk::IhpSg13g2,
            Self::Sky130A => LatchupPdk::Sky130a,
            Self::Gf180mcuD => LatchupPdk::Gf180mcuD,
        }
    }
}

impl fmt::Display for PdkChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical_name())
    }
}

impl FromStr for PdkChoice {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "ihp" | "ihp-sg13g2" | "ihp_sg13g2" | "sg13g2" => Ok(Self::IhpSg13g2),
            "sky130" | "sky130a" | "sky130-a" | "sky130_a" => Ok(Self::Sky130A),
            "gf180" | "gf180mcu" | "gf180mcud" | "gf180mcu-d" | "gf180mcu_d" => Ok(Self::Gf180mcuD),
            _ => Err(format!(
                "unknown PDK '{text}': expected ihp-sg13g2 (sg13g2, ihp), sky130A (sky130), or gf180mcuD (gf180, gf180mcu-d)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_and_common_aliases_case_insensitively() {
        for alias in ["ihp-sg13g2", "IHP-SG13G2", "sg13g2", "SG13G2", "ihp"] {
            assert_eq!(alias.parse::<PdkChoice>().unwrap(), PdkChoice::IhpSg13g2);
        }
        for alias in ["sky130A", "sky130a", "SKY130", "sky130"] {
            assert_eq!(alias.parse::<PdkChoice>().unwrap(), PdkChoice::Sky130A);
        }
        for alias in [
            "gf180mcuD",
            "gf180mcud",
            "gf180mcu-d",
            "GF180",
            "gf180",
            "gf180mcu",
        ] {
            assert_eq!(alias.parse::<PdkChoice>().unwrap(), PdkChoice::Gf180mcuD);
        }
        assert!("unknown-pdk".parse::<PdkChoice>().is_err());
    }
}
