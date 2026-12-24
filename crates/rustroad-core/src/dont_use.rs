// SPDX-License-Identifier: Apache-2.0
//! Cell exclusion policy shared by resizing and clock-tree synthesis.
#![deny(unsafe_code)]

use crate::{Error, Result, valid_object_name};

/// Case-sensitive whole-name globs over ASCII cell names. A star matches
/// any sequence, a question mark matches one byte. All other bytes are literal.
#[derive(Clone, Copy, Default)]
pub struct DontUse<'a>(&'a [String]);

impl<'a> DontUse<'a> {
    pub fn new(patterns: &'a [String]) -> Result<Self> {
        if patterns.len() > 4096 {
            return Err(Error::Budget("DONT_USE: more than 4096 patterns".into()));
        }
        if patterns.iter().any(|p| !valid_object_name(p)) {
            return Err(Error::Invalid(
                "DONT_USE: expected nonempty ASCII patterns up to 1024 bytes".into(),
            ));
        }
        Ok(Self(patterns))
    }

    pub fn excludes(&self, cell: &str) -> bool {
        self.0
            .iter()
            .any(|p| matches(p.as_bytes(), cell.as_bytes()))
    }

    /// Probe cells can implement a Boolean identity or inversion but lack
    /// the device-level equivalence required for a timing or clock buffer.
    pub fn excludes_buffer(&self, cell: &str) -> bool {
        cell.as_bytes()
            .windows(5)
            .any(|s| s.eq_ignore_ascii_case(b"probe"))
            || self.excludes(cell)
    }
}

// Greedy matching with one retry position at the most recent '*'. No
// recursion or exponential branching on repeated wildcards.
fn matches(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                star = Some((p, n));
            }
            Some(&c) if c == b'?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((resume, start)) = star else {
                    return false;
                };
                p = resume;
                n = start + 1;
                star = Some((resume, n));
            }
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_names_and_globs_match_only_whole_cell_names() {
        let patterns = ["sg13g2_lgcp_1", "*_lp*", "sky130_*__clkdly?", "*sdf*"].map(str::to_owned);
        let policy = DontUse::new(&patterns).unwrap();
        for cell in [
            "sg13g2_lgcp_1",
            "sky130_fd_sc_hd__lpflow",
            "sky130_fd_sc_hd__clkdly4",
            "sdf",
        ] {
            assert!(policy.excludes(cell), "{cell}");
        }
        for cell in ["sg13g2_lgcp_10", "sky130_fd_sc_hd__clkdly", "buf_4"] {
            assert!(!policy.excludes(cell), "{cell}");
        }
        assert!(DontUse::new(&[String::new()]).is_err());
    }
}
