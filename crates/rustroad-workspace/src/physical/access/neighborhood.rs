// SPDX-License-Identifier: Apache-2.0
//! Reuse a positive escape certificate only under translation by whole
//! routing periods, including the same local fixed metal on every layer.
use super::{HashMap, RouteInput};
use rustroad_core::Rect;

type LocalBox = (u32, [i64; 4]);
#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct Window {
    phase: [i64; 2],
    shapes: Vec<LocalBox>,
}

pub(super) struct Index<'a> {
    input: &'a RouteInput,
    period: [i64; 2],
    halo: i64,
    bin: i64,
    obstacles: HashMap<(i64, i64), Vec<usize>>,
}

fn period(a: i64, b: i64) -> Option<i64> {
    if a <= 0 || b <= 0 {
        return None;
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (a / x).checked_mul(b)
}
impl<'a> Index<'a> {
    pub(super) fn new(input: &'a RouteInput) -> Option<Self> {
        // Negative origins can change truncating midpoints at zero. Fall
        // back to the full checker on such dies and on width-dependent
        // spacing rules, which can depend on remote ends of a long rail.
        if input.die.lx < 0
            || input.die.ly < 0
            || input.layers.iter().any(|l| l.wide_spacing.is_some())
        {
            return None;
        }
        let mut phases = [input.grid; 2];
        let tracks = &input.tracks.as_ref()?.tracks;
        let mut margin = 0i64;
        for (i, l) in input.layers.iter().enumerate() {
            margin = margin.max(l.width).max(l.spacing);
            if let Some(vertical) = l.vertical {
                let (pitch, _) = tracks.get(i).copied().flatten()?;
                let d = usize::from(!vertical);
                phases[d] = period(phases[d], pitch)?;
                margin = margin.max(pitch);
            }
        }
        for via in &input.vias {
            for s in &via.shapes {
                let r = s.rect;
                for x in [r.lx, r.ly, r.ux, r.uy] {
                    margin = margin.max(x.checked_abs()?);
                }
            }
        }
        // The read-only escape lattice extends at most four steps from the
        // pin starts. Include nearest tracks, wire/via overhang and spacing
        // as well. Any unrepresentable or unusually large view is uncached.
        let halo = input
            .step
            .checked_mul(4)?
            .checked_add(margin.checked_mul(3)?)?;
        let bin = halo.checked_mul(2)?;
        if bin <= 0 {
            return None;
        }
        let mut obstacles: HashMap<_, Vec<usize>> = HashMap::new();
        let mut left = 1_000_000usize;
        for (i, b) in input.obstacles.iter().enumerate() {
            if b.net.is_some() {
                return None;
            }
            let r = b.rect;
            for x in r.lx.div_euclid(bin)..=r.ux.div_euclid(bin) {
                for y in r.ly.div_euclid(bin)..=r.uy.div_euclid(bin) {
                    left = left.checked_sub(1)?;
                    obstacles.entry((x, y)).or_default().push(i);
                }
            }
        }
        Some(Self {
            input,
            period: phases,
            halo,
            bin,
            obstacles,
        })
    }

    pub(super) fn window(&self, [x, y]: [i64; 2], bounds: Rect) -> Option<Window> {
        let h = self.halo;
        let l = x.checked_add(bounds.lx)?.checked_sub(h)?;
        let b = y.checked_add(bounds.ly)?.checked_sub(h)?;
        let r = x.checked_add(bounds.ux)?.checked_add(h)?;
        let t = y.checked_add(bounds.uy)?.checked_add(h)?;
        let die = self.input.die;
        if l <= die.lx
            || b <= die.ly
            || r >= die.ux
            || t >= die.uy
            || r - l > self.bin.saturating_mul(8)
            || t - b > self.bin.saturating_mul(8)
        {
            return None;
        }
        let mut shapes = Vec::new();
        let mut count = 0;
        for i in l / self.bin..=r / self.bin {
            for j in b / self.bin..=t / self.bin {
                for &k in self.obstacles.get(&(i, j)).into_iter().flatten() {
                    count += 1;
                    if count > 256 {
                        return None;
                    }
                    let obs = &self.input.obstacles[k];
                    let s = obs.rect;
                    if s.ux < l || s.uy < b || s.lx > r || s.ly > t {
                        continue;
                    }
                    shapes.push((
                        obs.layer,
                        [
                            s.lx.max(l) - x,
                            s.ly.max(b) - y,
                            s.ux.min(r) - x,
                            s.uy.min(t) - y,
                        ],
                    ));
                }
            }
        }
        shapes.sort_unstable();
        shapes.dedup();
        if shapes.len() > 48 {
            return None;
        }
        Some(Window {
            phase: [x.rem_euclid(self.period[0]), y.rem_euclid(self.period[1])],
            shapes,
        })
    }
}

#[test]
fn phase_is_a_common_period_or_uncacheable() {
    assert_eq!(period(4, 6), Some(12));
    assert_eq!(period(1, 0), None);
    assert_eq!(period(i64::MAX, 2), None);
}

#[test]
fn matching_an_access_window_requires_equal_phase_and_equal_local_metal() {
    use rustroad_core::routing::Blockage;
    let die = Rect {
        lx: 0,
        ly: 0,
        ux: 1000,
        uy: 1000,
    };
    let input = RouteInput {
        die,
        grid: 5,
        step: 10,
        access_layer: 1,
        layers: vec![],
        vias: vec![],
        obstacles: vec![
            Blockage {
                net: None,
                layer: 0,
                rect: Rect {
                    lx: 0,
                    ly: 200,
                    ux: 1000,
                    uy: 205,
                },
            },
            Blockage {
                net: None,
                layer: 1,
                rect: Rect {
                    lx: 300,
                    ly: 208,
                    ux: 305,
                    uy: 212,
                },
            },
        ],
        instances: None,
        terminals: vec![],
        rules: true,
        access_classes: vec![],
        tracks: None,
        ties: vec![],
        held_bytes: 0,
    };
    let mut index = Index {
        input: &input,
        period: [20, 20],
        halo: 10,
        bin: 100,
        obstacles: HashMap::new(),
    };
    for x in 0..10 {
        index.obstacles.insert((x, 2), vec![0]);
    }
    index.obstacles.get_mut(&(3, 2)).unwrap().push(1);
    let bounds = Rect {
        lx: 0,
        ly: 0,
        ux: 10,
        uy: 10,
    };
    let at = |x| index.window([x, 210], bounds);
    assert!(at(200).is_some());
    assert!(at(200) == at(240));
    assert!(at(200) != at(205));
    assert!(at(200) != at(300));
    assert!(at(0).is_none());
}
