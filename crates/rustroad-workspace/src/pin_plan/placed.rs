// SPDX-License-Identifier: Apache-2.0
//! Bounded projection of placed DEF onto the macro-local coordinate frame.
//! Net wiring after the first '+' is immaterial, including routed DEF paths.
use super::{Error, Result, invalid};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Placement {
    pub instance: String,
    pub origin: [i64; 2],
    pub orientation: Orientation,
    pub targets: BTreeMap<String, Bounds>,
}

#[derive(Clone, Copy)]
pub(super) struct Bounds {
    lo: [i64; 2],
    hi: [i64; 2],
    sum: [i64; 2],
    count: i64,
}

impl Bounds {
    fn new(at: [i64; 2]) -> Self {
        Self {
            lo: at,
            hi: at,
            sum: [0; 2],
            count: 0,
        }
    }
    fn add(&mut self, at: [i64; 2]) {
        for (i, p) in at.into_iter().enumerate() {
            self.lo[i] = self.lo[i].min(p);
            self.hi[i] = self.hi[i].max(p);
            self.sum[i] += p;
        }
        self.count += 1;
    }
    pub fn cost(&self, at: [i64; 2]) -> (i64, i64) {
        let span = (0..2)
            .map(|i| self.hi[i].max(at[i]) - self.lo[i].min(at[i]))
            .sum();
        let distance = (0..2)
            .map(|i| (at[i] - self.sum[i] / self.count).abs())
            .sum();
        (span, distance)
    }
}

/// Map local macro axes to global DEF axes, accounting for the translation
/// of the transformed bounding box back to its lower-left placement point.
#[derive(Clone, Copy, Default)]
pub(super) struct Orientation {
    swap: bool,
    reflect: [bool; 2],
}
impl Orientation {
    pub fn global_axis(self, axis: usize) -> usize {
        axis ^ usize::from(self.swap)
    }
    pub fn local(self, axis: usize, delta: i64, size: [i64; 2]) -> i64 {
        if self.reflect[axis] {
            size[axis] - delta
        } else {
            delta
        }
    }
}

fn location(t: &[&str]) -> Result<Option<([i64; 2], Orientation)>> {
    let Some(i) = t
        .iter()
        .position(|v| matches!(*v, "FIXED" | "PLACED" | "COVER"))
    else {
        return Ok(None);
    };
    let [_, "(", x, y, ")", orient, ..] = &t[i..] else {
        return Err(invalid("malformed DEF placement"));
    };
    let coord = |s: &str| {
        s.parse::<i64>()
            .ok()
            .filter(|v| v.unsigned_abs() <= 10_000_000_000)
            .ok_or_else(|| invalid("invalid DEF coordinate"))
    };
    let (swap, reflect) = match *orient {
        "N" => (false, [false, false]),
        "S" => (false, [true, true]),
        "FS" => (false, [false, true]),
        "FN" => (false, [true, false]),
        "W" => (true, [false, true]),
        "E" => (true, [true, false]),
        "FW" => (true, [true, true]),
        "FE" => (true, [false, false]),
        _ => return Err(invalid("invalid DEF orientation")),
    };
    Ok(Some((
        [coord(x)?, coord(y)?],
        Orientation { swap, reflect },
    )))
}

pub(super) fn parse(
    text: &str,
    master: &str,
    sizes: &BTreeMap<String, [i64; 2]>,
    size: [i64; 2],
    dbu: u32,
) -> Result<Placement> {
    // Bound the token vector to a statement, including very long routed nets.
    let mut section = "";
    let mut cells = BTreeMap::new();
    let mut ios = BTreeMap::new();
    let mut placed = Placement::default();
    let mut units = false;
    let mut clean = String::with_capacity(text.len());
    for line in text.lines() {
        for c in line.split('#').next().unwrap_or("").chars() {
            match c {
                '(' => clean.push_str(" ( "),
                ')' => clean.push_str(" ) "),
                _ => clean.push(c),
            }
        }
        clean.push(' ');
    }
    for line in clean.split(';') {
        let tokens: Vec<_> = line.split_whitespace().take(1_000_001).collect();
        if tokens.len() > 1_000_000 {
            return Err(Error::Budget("DEF statement tokens".into()));
        }
        let mut t = tokens.as_slice();
        while let ["END", _, rest @ ..] = t {
            section = "";
            t = rest;
        }
        match t {
            ["UNITS", "DISTANCE", "MICRONS", n] => {
                if n.parse::<u32>() != Ok(dbu) {
                    return Err(invalid("DEF and abstract DBU differ"));
                }
                units = true;
            }
            [s @ ("COMPONENTS" | "PINS" | "NETS" | "SPECIALNETS"), _] => section = s,
            ["-", name, cell, rest @ ..] if section == "COMPONENTS" => {
                let Some((at, orientation)) = location(rest)? else {
                    continue;
                };
                let id = name.replace('\\', "");
                if *cell == master {
                    if !placed.instance.is_empty() {
                        return Err(invalid(
                            "ambiguous macro master: expected one placed instance",
                        ));
                    }
                    placed.instance = id.clone();
                    placed.origin = at;
                    placed.orientation = orientation;
                }
                let dims = sizes.get(*cell).copied().unwrap_or_default();
                let [w, h] = if orientation.swap {
                    [dims[1], dims[0]]
                } else {
                    dims
                };
                if cells.insert(id, [at[0] + w / 2, at[1] + h / 2]).is_some() {
                    return Err(invalid("duplicate DEF instance"));
                }
            }
            ["-", name, rest @ ..] if section == "PINS" => {
                if let Some((at, _)) = location(rest)? {
                    ios.insert(name.replace('\\', ""), at);
                }
            }
            ["-", _, rest @ ..] if section == "NETS" => {
                let mut pins = Vec::new();
                let mut bounds = None;
                let mut rest = rest;
                while let ["(", id, pin, ")", more @ ..] = rest {
                    rest = more;
                    let id = id.replace('\\', "");
                    let pin = pin.replace('\\', "");
                    if id == placed.instance {
                        pins.push(pin);
                        continue;
                    }
                    let at = if id == "PIN" {
                        ios.get(&pin)
                    } else {
                        cells.get(&id)
                    };
                    if let Some(&[x, y]) = at {
                        let local = std::array::from_fn(|i| {
                            let j = placed.orientation.global_axis(i);
                            placed
                                .orientation
                                .local(i, [x, y][j] - placed.origin[j], size)
                        });
                        bounds.get_or_insert_with(|| Bounds::new(local)).add(local);
                    }
                }
                if let Some(b) = bounds {
                    for pin in pins {
                        if placed.targets.insert(pin, b).is_some() {
                            return Err(invalid("macro pin connected to multiple nets"));
                        }
                    }
                }
            }
            _ => {}
        }
        if cells.len() + ios.len() > 1_000_000 {
            return Err(Error::Budget("DEF placements".into()));
        }
    }
    if !units || placed.instance.is_empty() {
        return Err(invalid("missing DEF units or placed macro"));
    }
    Ok(placed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotated_cell_centers_are_projected_into_local_coordinates() {
        let def = "UNITS DISTANCE MICRONS 1000 ; COMPONENTS 2 ;
          - m AMP + PLACED (100 200) W ; - u BUF + PLACED (110 230) E ;
          END COMPONENTS NETS 1 ; - a ( m A ) ( u Q ) ; END NETS";
        let sizes = BTreeMap::from([("BUF".to_owned(), [20, 10])]);
        let placed = parse(def, "AMP", &sizes, [60, 50], 1000).unwrap();
        assert_eq!(placed.targets["A"].cost([40, 35]), (0, 0));
        assert!(parse(def, "AMP", &sizes, [60, 50], 2000).is_err());
    }
}
