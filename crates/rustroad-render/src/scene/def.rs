// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Bounded DEF reader for placement and Manhattan routing. All coordinates remain in DEF DBU.
use super::*;
use rustroad_formats::lef::{LefLimits, LefMacro, parse_lef};
use std::collections::HashSet;
type Result<T, E = RenderError> = std::result::Result<T, E>;
fn bad(msg: &str) -> RenderError {
    RenderError::Invalid(format!("DEF: {msg}"))
}
fn budget() -> RenderError {
    RenderError::Budget("DEF/LEF input or expansion limit".into())
}

fn tokenize(mut src: &str) -> Result<Vec<&str>> {
    let mut tokens = Vec::new();
    while !src.is_empty() {
        src = src.trim_start();
        if src.is_empty() {
            break;
        }
        if src.starts_with('#') {
            src = src.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        let n = if src.starts_with(['(', ')', ';', '+']) {
            1
        } else if let Some(tail) = src.strip_prefix('"') {
            tail.find('"').ok_or_else(|| bad("unterminated string"))? + 2
        } else {
            src.find(|c: char| c.is_whitespace() || "();+".contains(c))
                .unwrap_or(src.len())
        };
        if n > 4096 || tokens.len() >= 12_000_000 {
            return Err(budget());
        }
        tokens.push(&src[..n]);
        src = &src[n..];
    }
    Ok(tokens)
}

#[derive(Clone, Copy)]
struct Tokens<'a>(&'a [&'a str]);
impl<'a> Tokens<'a> {
    fn take(&mut self) -> Result<&'a str> {
        let (tok, rest) = self
            .0
            .split_first()
            .ok_or_else(|| bad("unexpected end of statement"))?;
        self.0 = rest;
        Ok(tok)
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.0.first() == Some(&s) {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> Result<()> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(bad(&format!("expected {s}")))
        }
    }
    fn num(&mut self) -> Result<i64> {
        self.take()?
            .parse::<i64>()
            .ok()
            .filter(|x| x.unsigned_abs() <= 1 << 42)
            .ok_or_else(|| bad("invalid DBU integer"))
    }
    fn count(&mut self) -> Result<usize> {
        let n = self.num()?;
        if !(0..=2_000_000).contains(&n) {
            return Err(budget());
        }
        Ok(n as usize)
    }
    fn after(self, k: &str) -> Option<Self> {
        Some(Self(&self.0[self.0.iter().position(|&s| s == k)? + 1..]))
    }
    fn option(self, k: &str) -> Option<&'a str> {
        self.after(k)?.0.first().copied()
    }
    fn xy(&mut self, prev: Option<[i64; 2]>) -> Result<[i64; 2]> {
        self.expect("(")?;
        let mut a = [0; 2];
        for (i, val) in a.iter_mut().enumerate() {
            *val = if self.eat("*") {
                prev.ok_or_else(|| bad("leading *"))?[i]
            } else {
                self.num()?
            };
        }
        if !self.eat(")") {
            self.num()?;
            self.expect(")")?;
        }
        Ok(a)
    }
    fn rect(&mut self) -> Result<Rect> {
        let [lx, ly] = self.xy(None)?;
        let [ux, uy] = self.xy(None)?;
        if ux <= lx || uy <= ly {
            return Err(bad("non-positive rectangle"));
        }
        Ok(Rect { lx, ly, ux, uy })
    }
    fn placement(self) -> Result<([i64; 2], Orientation, bool, bool)> {
        for tag in ["FIXED", "COVER", "PLACED"] {
            if let Some(mut t) = self.after(tag) {
                let at = t.xy(None)?;
                let (orient, rotate) = orientation(t.take()?)?;
                return Ok((at, orient, rotate, tag != "PLACED"));
            }
        }
        Err(bad("missing placement"))
    }
}
fn orientation(token: &str) -> Result<(Orientation, bool)> {
    // Core supports N/FS. Preserve the vertical reflection and rotated footprint.
    match token {
        "N" | "FN" => Ok((Orientation::N, false)),
        "FS" | "S" => Ok((Orientation::FS, false)),
        "E" | "FE" => Ok((Orientation::N, true)),
        "W" | "FW" => Ok((Orientation::FS, true)),
        _ => Err(bad("invalid orientation")),
    }
}
#[derive(Default)]
struct Library {
    sizes: HashMap<String, LefMacro>,
    widths: HashMap<String, i64>,
    sites: HashMap<String, [i64; 2]>,
    vias: HashMap<String, (String, String)>,
}

fn read_library(paths: &[PathBuf], s: &mut RoadScene) -> Result<Library> {
    let mut lib = Library::default();
    let mut remaining = 96usize << 20;
    if paths.len() > 64 {
        return Err(budget());
    }
    for path in paths {
        let text = read_input(path, remaining.min(32 << 20) as u64)?;
        remaining -= text.len();
        let doc = parse_lef(&text, s.dbu_per_micron, &LefLimits::default())
            .map_err(|e| RenderError::Invalid(format!("LEF: {e}")))?;
        if doc.macros.is_empty()
            && doc.layers.is_empty()
            && doc.sites.is_empty()
            && doc.vias.is_empty()
        {
            return Err(bad("empty LEF library"));
        }
        for m in doc.macros {
            lib.sizes.insert(m.name.clone(), m);
        }
        for l in doc.layers {
            if l.kind.as_deref() == Some("ROUTING") {
                s.layer(&l.name)?;
            }
            if let Some(w) = l.width {
                lib.widths.insert(l.name, w);
            }
        }
        // In a connected DEF trail the next point after a via belongs to
        // the opposite routing layer. LEF fixed vias list lower, cut, upper.
        for via in doc.vias {
            let mut layers = via.geometries.iter().map(|g| match g {
                rustroad_formats::lef::LefGeometry::Rect { layer, .. }
                | rustroad_formats::lef::LefGeometry::Polygon { layer, .. } => layer,
            });
            if let (Some(a), Some(b)) = (layers.next(), layers.next_back())
                && a != b
            {
                lib.vias.insert(via.name, (a.clone(), b.clone()));
            }
        }
        for site in doc.sites {
            lib.sites.insert(site.name, site.size);
        }
    }
    Ok(lib)
}

fn row(s: &mut RoadScene, lib: &Library, mut t: Tokens) -> Result<()> {
    t.take()?;
    let site = t.take()?;
    let (x, y) = (t.num()?, t.num()?);
    orientation(t.take()?)?;
    let mut repeat = 1;
    let mut count = 1;
    let mut dx = 0;
    let mut dy = 0;
    if t.eat("DO") {
        count = t.count()?;
        t.expect("BY")?;
        repeat = t.count()?;
        if t.eat("STEP") {
            dx = t.num()?;
            dy = t.num()?;
        }
    }
    if count == 0 || repeat == 0 || dx < 0 || dy < 0 {
        return Err(bad("invalid ROW repeat"));
    }
    if s.rows.len() + repeat > 100_000 {
        return Err(budget());
    }
    let [w, h] = lib
        .sites
        .get(site)
        .copied()
        .unwrap_or([dx.max(1), if dy > 0 { dy } else { s.site_height }]);
    if s.rows.is_empty() {
        s.site_width = w;
        s.site_height = h;
    }
    let dx = if dx > 0 { dx } else { w };
    let dy = if dy > 0 { dy } else { h };
    let ux = x
        .checked_add(dx.checked_mul(count as i64 - 1).ok_or_else(budget)?)
        .and_then(|u| u.checked_add(w))
        .ok_or_else(budget)?;
    for i in 0..repeat {
        let ly = y
            .checked_add(dy.checked_mul(i as i64).ok_or_else(budget)?)
            .ok_or_else(budget)?;
        let uy = ly.checked_add(h).ok_or_else(budget)?;
        if x < s.die_area.lx || ux > s.die_area.ux || ly < s.die_area.ly || uy > s.die_area.uy {
            return Err(bad("row outside die"));
        }
        s.rows.push(Rect { lx: x, ly, ux, uy });
    }
    Ok(())
}

fn component(s: &mut RoadScene, lib: &Library, mut t: Tokens) -> Result<()> {
    let name = t.take()?;
    let master = t.take()?;
    let m = lib.sizes.get(master);
    let ([x, y], orientation, rotated, fixed) = t.placement()?;
    let [mut w, mut h] = m.map_or([s.site_width, s.site_height], |m| m.size);
    if rotated {
        std::mem::swap(&mut w, &mut h)
    }
    let class = m.and_then(|m| m.class.as_deref()).unwrap_or_default();
    let analog = m.is_some_and(|m| m.pins.iter().any(|p| p.use_.as_deref() == Some("ANALOG")));
    let role = classify(
        name,
        master,
        class,
        analog,
        fixed || h > s.site_height.saturating_mul(2),
        None,
    );
    let rect = Rect {
        lx: x,
        ly: y,
        ux: x.checked_add(w).ok_or_else(budget)?,
        uy: y.checked_add(h).ok_or_else(budget)?,
    };
    let mut halo = 0;
    if let Some(mut t) = t.after("HALO") {
        t.eat("SOFT");
        let (l, b, r, u) = (t.num()?, t.num()?, t.num()?, t.num()?);
        if [l, b, r, u].into_iter().min().unwrap_or(0) < 0 {
            return Err(bad("negative halo"));
        }
        halo = l.max(b).max(r).max(u);
        s.blockages.push(BlockageRect {
            label: name.into(),
            rect: Rect {
                lx: x - l,
                ly: y - b,
                ux: rect.ux + r,
                uy: rect.uy + u,
            },
            layer: None,
            is_halo: true,
        });
    }
    let index = s.cells.len() as u32;
    if s.cell_index_by_name.insert(name.into(), index).is_some() {
        return Err(bad("duplicate component"));
    }
    s.cells.push(CellGlyph {
        index,
        name: name.into(),
        master: master.into(),
        role,
        rect,
        orientation,
        fixed,
        halo,
        pin_count: m.map_or(0, |m| m.pins.len().min(u16::MAX as usize) as u16),
        is_virtual_abstract: role == CellRole::VirtualMacro,
    });
    Ok(())
}
fn pin(s: &mut RoadScene, mut t: Tokens) -> Result<()> {
    let name = t.take()?;
    let direction = match t.option("DIRECTION") {
        Some("INPUT") => PinDirection::Input,
        Some("OUTPUT") => PinDirection::Output,
        Some("INOUT") => PinDirection::Inout,
        _ => PinDirection::Unknown,
    };
    let mut shape = t.after("LAYER").ok_or_else(|| bad("pin has no layer"))?;
    let layer = s.layer(shape.take()?)?;
    let mut rect = shape.rect()?;
    if let Ok(([x, y], _, _, _)) = t.placement() {
        rect.lx += x;
        rect.ux += x;
        rect.ly += y;
        rect.uy += y;
    } else if t.0.contains(&"PLACED") || t.0.contains(&"FIXED") {
        return Err(bad("invalid pin placement"));
    }
    s.io_pins.push(IoPinGlyph {
        name: name.into(),
        direction,
        layer,
        rect,
        is_analog: t.option("USE") == Some("ANALOG"),
    });
    Ok(())
}

fn net(
    s: &mut RoadScene,
    lib: &Library,
    mut t: Tokens,
    special: bool,
    io: &HashMap<String, usize>,
    pins: &mut Vec<(u32, u32)>,
) -> Result<()> {
    let name = t.take()?;
    // A special net name is copied into every PDN glyph, so bound the
    // expanded storage separately from the token and input byte limits.
    if special && (name.len() > 1024 || s.pdn.len().saturating_add(t.0.len() / 4) > 1_000_000) {
        return Err(budget());
    }
    let id = s.nets.len() as u32;
    let mut n = NetGlyph::new(
        id,
        name.into(),
        net_class(name, t.option("USE").unwrap_or_default()),
    );
    while t.eat("(") {
        let inst = t.take()?;
        let terminal = t.take()?;
        t.expect(")")?;
        let pos = if inst == "PIN" {
            let i = *io.get(terminal).ok_or_else(|| bad("unknown IO pin"))?;
            let p = &s.io_pins[i];
            if p.is_analog {
                n.is_analog = true;
                n.class_kind = NetClassKind::Analog;
            }
            Some(center(p.rect))
        } else if special && inst == "*" {
            None
        } else {
            let idx = *s
                .cell_index_by_name
                .get(inst)
                .ok_or_else(|| bad("unknown component in net"))?;
            if !special {
                pins.push((id, idx));
            }
            Some(center(s.cells[idx as usize].rect))
        };
        n.pin(pos);
    }
    if !special {
        if s.net_index_by_name.insert(name.into(), id).is_some() {
            return Err(bad("duplicate net"));
        }
        s.nets.push(n);
    }
    while !t.0.is_empty() {
        let keyword = t.take()?;
        if keyword == "RECT" && special {
            let l = s.layer(t.take()?)?;
            s.power(name, l, t.rect()?, false)?;
            continue;
        }
        if !matches!(keyword, "ROUTED" | "FIXED" | "COVER" | "NEW") {
            continue;
        }
        let layer = t.take()?;
        let mut l = s.layer(layer)?;
        let mut width = lib
            .widths
            .get(layer)
            .copied()
            .unwrap_or(s.site_width / 4)
            .max(1);
        if t.0.first().is_some_and(|v| v.parse::<i64>().is_ok()) {
            let w = t.num()?;
            if w < 0 {
                return Err(bad("negative wire width"));
            }
            if w > 0 {
                width = w;
            }
        }
        if t.eat("+") {
            t.expect("SHAPE")?;
            t.take()?;
        }
        if t.eat("MASK") {
            t.num()?;
        }
        let mut a = t.xy(None)?;
        let mut drawn = false;
        while !t.0.is_empty() && !matches!(t.0[0], "+" | "NEW") {
            if t.0[0] == "(" {
                let b = t.xy(Some(a))?;
                if b[0] != a[0] && b[1] != a[1] {
                    return Err(bad("non-Manhattan route"));
                }
                if special {
                    s.power(name, l, segment(a, b, width), false)?;
                } else {
                    s.wire(id, l, a, b, width);
                }
                a = b;
            } else if t.eat("RECT") {
                t.expect("(")?;
                let r = Rect {
                    lx: a[0] + t.num()?,
                    ly: a[1] + t.num()?,
                    ux: a[0] + t.num()?,
                    uy: a[1] + t.num()?,
                };
                t.expect(")")?;
                if r.lx >= r.ux || r.ly >= r.uy {
                    return Err(bad("non-positive route RECT"));
                }
                if special {
                    s.power(name, l, r, false)?;
                } else {
                    s.metal(id, l, r);
                }
            } else {
                let via = t.take()?;
                if matches!(via, ")" | "-" | "*") {
                    return Err(bad("invalid via"));
                }
                let rect = segment(a, a, width);
                if special {
                    s.power(name, l, rect, true)?;
                } else {
                    s.via(id, l, rect);
                }
                if let Some((lower, upper)) = lib.vias.get(via) {
                    let current = &s.layers[l as usize].name;
                    let next = if current == lower {
                        upper
                    } else if current == upper {
                        lower
                    } else {
                        return Err(bad("via does not touch current layer"));
                    };
                    l = s.layer(next)?;
                    width = lib
                        .widths
                        .get(next)
                        .copied()
                        .unwrap_or(s.site_width / 4)
                        .max(1);
                }
            }
            drawn = true;
        }
        if !drawn {
            return Err(bad("route has no segment or via"));
        }
    }
    Ok(())
}

/// Read a bounded DEF design and optional LEF libraries at the DEF unit scale.
pub fn load_scene_from_def_lef(def: &Path, lefs: &[PathBuf]) -> Result<RoadScene> {
    let input = read_input(def, 128 << 20)?;
    let tokens = tokenize(&input)?;
    let mut t = Tokens(&tokens);
    let mut units = t.after("UNITS").ok_or_else(|| bad("missing UNITS"))?;
    units.expect("DISTANCE")?;
    units.expect("MICRONS")?;
    let dbu = u32::try_from(units.num()?)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| bad("invalid units"))?;
    units.expect(";")?;
    let mut area = t.after("DIEAREA").ok_or_else(|| bad("missing DIEAREA"))?;
    let die = area.rect()?;
    area.expect(";")?;
    let design = t
        .option("DESIGN")
        .filter(|n| *n != ";")
        .ok_or_else(|| bad("missing DESIGN"))?;
    let mut s = RoadScene::empty(design.into(), die, dbu);
    s.revision = "DEF".into();
    s.site_width = (i64::from(dbu) / 2).max(1).min(die.ux - die.lx);
    s.site_height = (i64::from(dbu) * 2).min(die.uy - die.ly);
    let lib = read_library(lefs, &mut s)?;
    // Without a matching LEF SITE, use row pitch where the DEF provides it.
    let mut ys: Vec<i64> = tokens
        .windows(5)
        .filter(|w| w[0] == "ROW")
        .filter_map(|w| w[4].parse().ok())
        .collect();
    ys.sort_unstable();
    ys.dedup();
    if let Some(h) = ys.windows(2).filter_map(|w| w[1].checked_sub(w[0])).min() {
        s.site_height = h;
    }
    let mut seen = HashSet::new();
    let mut io = HashMap::new();
    let mut pins = Vec::new();
    loop {
        let word = t.take()?;
        if word == "END" {
            t.expect("DESIGN")?;
            t.eat(";");
            if !t.0.is_empty() {
                return Err(bad("trailing data"));
            }
            break;
        }
        if matches!(
            word,
            "COMPONENTS"
                | "PINS"
                | "NETS"
                | "SPECIALNETS"
                | "BLOCKAGES"
                | "VIAS"
                | "REGIONS"
                | "GROUPS"
                | "FILLS"
                | "NONDEFAULTRULES"
        ) {
            if !seen.insert(word) {
                return Err(bad("duplicate section"));
            }
            let count = t.count()?;
            t.expect(";")?;
            for _ in 0..count {
                t.expect("-")?;
                let row = statement(&mut t)?;
                match word {
                    "COMPONENTS" => component(&mut s, &lib, row)?,
                    "PINS" => {
                        pin(&mut s, row)?;
                        let i = s.io_pins.len() - 1;
                        if io.insert(s.io_pins[i].name.clone(), i).is_some() {
                            return Err(bad("duplicate pin"));
                        }
                    }
                    "NETS" | "SPECIALNETS" => {
                        net(&mut s, &lib, row, word == "SPECIALNETS", &io, &mut pins)?
                    }
                    "BLOCKAGES" => {
                        let layer = row.option("LAYER");
                        let mut shape = row
                            .after("RECT")
                            .ok_or_else(|| bad("missing blockage RECT"))?;
                        loop {
                            s.blockages.push(BlockageRect {
                                rect: shape.rect()?,
                                is_halo: false,
                                layer: layer.map(Into::into),
                                label: layer.unwrap_or("Placement").into(),
                            });
                            if !shape.eat("RECT") {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            t.expect("END")?;
            t.expect(word)?;
        } else {
            let stmt = statement(&mut t)?;
            if matches!(word, "DESIGN" | "DIEAREA" | "UNITS") && !seen.insert(word) {
                return Err(bad("duplicate DEF header"));
            }
            if word == "DESIGN" && stmt.0.len() != 1 {
                return Err(bad("invalid DESIGN"));
            }
            match word {
                "ROW" => row(&mut s, &lib, stmt)?,
                "VERSION" | "BUSBITCHARS" | "DIVIDERCHAR" | "DESIGN" | "DIEAREA" | "UNITS"
                | "TRACKS" | "GCELLGRID" | "HISTORY" | "NAMESCASESENSITIVE" | "TECHNOLOGY" => {}
                _ => return Err(bad(&format!("unsupported statement {word}"))),
            }
        }
    }
    if !["DESIGN", "DIEAREA", "UNITS"]
        .iter()
        .all(|k| seen.contains(k))
    {
        return Err(bad("incomplete DEF header"));
    }
    if let Some(core) = s.rows.iter().copied().reduce(union) {
        s.core_area = core;
    }
    s.stage = if !s.wires.is_empty() || !s.vias.is_empty() {
        StageKind::Route
    } else if !s.cells.is_empty() {
        StageKind::Place
    } else {
        StageKind::Floorplan
    };
    s.finish(&pins);
    Ok(s)
}
fn statement<'a>(t: &mut Tokens<'a>) -> Result<Tokens<'a>> {
    let end =
        t.0.iter()
            .position(|&v| v == ";")
            .ok_or_else(|| bad("missing ;"))?;
    let row = Tokens(&t.0[..end]);
    t.0 = &t.0[end + 1..];
    Ok(row)
}
