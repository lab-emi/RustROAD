// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic stress fixture. Reserve two banks outside the standard-cell rows.
use super::*;

struct SplitMix64(u64);
impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

/// Generate a placed and routed benchmark. Limit routing to 150k local two-segment nets.
pub fn build_synthetic_stress_scene(cell_count: usize, macro_count: usize, seed: u64) -> RoadScene {
    let mut rng = SplitMix64(seed);
    let sw = 480;
    let sh = 3780;
    let cols = ((cell_count as f64 * 2.7).sqrt().ceil() as i64)
        .max(16)
        .max(macro_count as i64 * 2);
    let rows = (cell_count.div_ceil(cols as usize) as i64).max(8);
    let margin = sh * 2;
    let bank = if macro_count == 0 {
        0
    } else {
        (rows / 9).max(4) * sh
    };
    let core = Rect {
        lx: margin,
        ly: margin,
        ux: margin + cols * sw * 5,
        uy: margin + rows * sh + 2 * bank,
    };
    let die = Rect {
        lx: 0,
        ly: 0,
        ux: core.ux + margin,
        uy: core.uy + margin,
    };
    let mut s = RoadScene::empty(format!("synthetic_{cell_count}c_{macro_count}m"), die, 1000);
    s.revision = "rev1".into();
    s.parent_revision = "rev0".into();
    s.stage = StageKind::Route;
    s.core_area = core;
    s.site_width = sw;
    s.site_height = sh;
    s.cells.reserve(cell_count + macro_count);
    for l in 1..=5 {
        s.layer(&format!("M{l}")).expect("five layers");
    }
    for i in 0..macro_count {
        let pitch = (core.ux - core.lx) / macro_count.div_ceil(2) as i64;
        let x = core.lx + (i / 2) as i64 * pitch;
        let y = if i % 2 == 0 { core.ly } else { core.uy - bank };
        let halo = 2 * sw;
        let rect = Rect {
            lx: x + 2 * halo,
            ly: y + 2 * halo,
            ux: x + pitch - 2 * halo,
            uy: y + bank - 2 * halo,
        };
        let analog = i >= macro_count.saturating_sub(if macro_count >= 8 { 2 } else { 1 });
        let name = format!("U_MACRO_{i}");
        s.blockages.push(BlockageRect {
            label: name.clone(),
            rect: Rect {
                lx: rect.lx - halo,
                ly: rect.ly - halo,
                ux: rect.ux + halo,
                uy: rect.uy + halo,
            },
            layer: None,
            is_halo: true,
        });
        s.cells.push(CellGlyph {
            index: i as u32,
            name,
            master: if analog { "ADC_ABSTRACT" } else { "SRAM_MACRO" }.into(),
            role: if analog {
                CellRole::VirtualMacro
            } else {
                CellRole::Macro
            },
            rect,
            orientation: Orientation::N,
            fixed: true,
            halo,
            pin_count: 64,
            is_virtual_abstract: analog,
        });
    }
    for j in 0..rows {
        let y = core.ly + bank + j * sh;
        s.rows.push(Rect {
            lx: core.lx,
            ly: y,
            ux: core.ux,
            uy: y + sh,
        });
    }
    use CellRole::*;
    for i in 0..cell_count {
        let r = i as i64 / cols;
        let x = core.lx + (i as i64 % cols) * 5 * sw;
        let y = s.rows[r as usize].ly;
        let z = rng.next();
        let (role, master, width) = match (i % 512, z % 100) {
            (0, _) => (ClockBuffer, "CLKBUF_X8", 4),
            (1, _) | (_, 0..=10) => (Sequential, "DFF_X1", 5),
            (2, _) | (_, 11..=13) => (ResizerEco, "BUF_X4", 3),
            (3, _) | (_, 14..=16) => (Tap, "WELLTAP", 1),
            (4, _) | (_, 17..=24) => (Filler, "FILL_X3", 3),
            (5, _) => (Tie, "TIEHI", 2),
            (6, _) => (IoBuffer, "IOBUF", 4),
            _ => (Logic, "NAND2_X1", 2 + ((z >> 32) % 3) as i64),
        };
        s.cells.push(CellGlyph {
            index: s.cells.len() as u32,
            name: format!("U{i}"),
            master: master.into(),
            role,
            rect: Rect {
                lx: x,
                ly: y,
                ux: x + width * sw,
                uy: y + sh,
            },
            orientation: if r % 2 == 0 {
                Orientation::N
            } else {
                Orientation::FS
            },
            fixed: false,
            halo: 0,
            pin_count: 3,
            is_virtual_abstract: false,
        });
    }
    let count = cell_count.min(150_000);
    let mut incidence = Vec::new();
    s.nets.reserve(count);
    s.wires.reserve(2 * count);
    for i in 0..count {
        let z = rng.next();
        let src = macro_count + i * cell_count / count;
        let dst = if i < macro_count * 8 {
            i % macro_count
        } else {
            let dr = ((z >> 24) % 7) as i64 - 3;
            let dx = ((z >> 32) % 17) as i64 - 8;
            let offset = (src - macro_count) as i64 + dr * cols + dx;
            macro_count + offset.clamp(0, cell_count as i64 - 1) as usize
        };
        let a = center(s.cells[src].rect);
        let b = center(s.cells[dst].rect);
        let class = if s.cells[dst].is_virtual_abstract {
            NetClassKind::Analog
        } else if s.cells[src].role == ClockBuffer || i % 127 == 0 {
            NetClassKind::Clock
        } else {
            NetClassKind::Digital
        };
        let id = i as u32;
        let mut n = NetGlyph::new(
            id,
            if class == NetClassKind::Clock {
                format!("clk_{i}")
            } else {
                format!("n{i}")
            },
            class,
        );
        n.pin(Some(a));
        n.pin(Some(b));
        s.nets.push(n);
        if dst < macro_count {
            incidence.extend([(id, src as u32), (id, dst as u32)]);
        }
        let mid = [b[0], a[1]];
        let l = (z % 4) as u16;
        let width = if class == NetClassKind::Clock {
            240
        } else {
            120
        };
        s.wire(id, l, a, mid, width);
        s.wire(id, l + 1, mid, b, width);
        s.via(id, l, segment(mid, mid, 240));
    }
    let domains = ["VSS", "VDD", "VDD_CORE", "VDD_AON", "AVDD", "DVDD"];
    for i in 1..=24 {
        let x = core.lx + (core.ux - core.lx) * i / 25;
        let y = core.ly + (core.uy - core.ly) * i / 25;
        let net = domains[(i as usize - 1) % domains.len()];
        for (l, a, b) in [
            (3, [x, core.ly], [x, core.uy]),
            (4, [core.lx, y], [core.ux, y]),
        ] {
            s.power(net, l, segment(a, b, sw * 2), false)
                .expect("six domains");
        }
        s.power(net, 3, segment([x, y], [x, y], sw * 3), true)
            .expect("six domains");
        for (x, direction) in [
            (margin / 2, PinDirection::Input),
            (die.ux - margin / 2, PinDirection::Output),
        ] {
            s.io_pins.push(IoPinGlyph {
                name: format!("{direction:?}_{i}"),
                layer: 2,
                rect: segment([x, y], [x, y], sh),
                direction,
                is_analog: i % 7 == 0,
            });
        }
    }
    s.finish(&incidence);
    s
}
