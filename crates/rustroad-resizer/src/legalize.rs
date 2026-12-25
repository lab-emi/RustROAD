// SPDX-License-Identifier: Apache-2.0
//! Bounded nearest-site legalization with a live row and bin occupancy index.
use crate::{ResizerLimits, Result};
use rusteda_core::names;
use rustroad_core::connectivity::Master;
use rustroad_core::{Design, Orientation, Placed, Rect, Row};
use rustroad_workspace::pdk::PhysicalBundle;
use std::collections::BTreeMap;

type Bin = [i64; 2];
pub(crate) type Access<'a> = dyn Fn(&Master, Orientation, [i64; 2]) -> Result<bool> + 'a;

/// Access is a function of master geometry and the immutable physical
/// snapshot. Row occupancy and density are checked separately at commit.
pub(crate) type SnapshotAccess<'a> =
    dyn Fn(&Master, Orientation, [i64; 2]) -> Result<bool> + Sync + 'a;

#[derive(Default)]
pub(crate) struct Probes(Vec<(Orientation, [i64; 2], bool)>);

impl Probes {
    pub(crate) fn check(&self, orientation: Orientation, point: [i64; 2]) -> Option<bool> {
        self.0
            .iter()
            .find(|&&(o, p, _)| o == orientation && p == point)
            .map(|&(_, _, ok)| ok)
    }
}

#[derive(Clone)]
struct LegalRow {
    orientation: Orientation,
    segments: Vec<(i64, i64)>,
    occupied: BTreeMap<i64, (String, i64)>,
}

#[derive(Clone)]
pub(crate) struct CellPosition {
    placed: Placed,
    orientation: Orientation,
    fixed: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct PlacementEdit {
    pub placed: Placed,
    pub orientation: Orientation,
    pub displacement: u64,
}

#[derive(Clone)]
pub(crate) struct Legalizer {
    rows: BTreeMap<i64, LegalRow>,
    // Site decisions use the ordered rows. Cell positions are queried
    // by name on every dirty pin and collected in name order at export.
    positions: rustc_hash::FxHashMap<String, CellPosition>,
    occupancy: BTreeMap<Bin, i128>,
    core: Rect,
    site: [i64; 2],
    bin: [i64; 2],
    spacing: i64,
    x_radius: i64,
    y_radius: i64,
    max_density_pct: f64,
}

/// RC estimation only needs pin coordinates. Final detail placement has
/// already been legalized, so it needs no occupancy or blockage index.
pub(crate) trait Coordinates: Sync {
    fn position(&self, name: &str) -> Option<(Placed, Orientation)>;
}

impl Coordinates for Legalizer {
    fn position(&self, name: &str) -> Option<(Placed, Orientation)> {
        self.position(name)
    }
}

pub(crate) struct FinalPlacement(rustc_hash::FxHashMap<String, (Placed, Orientation)>);

impl FinalPlacement {
    pub fn new(design: &Design, bundle: &PhysicalBundle, records: &[Placed]) -> Result<Self> {
        let mut positions = rustc_hash::FxHashMap::default();
        positions.reserve(records.len());
        visit_positions(design, bundle, records.iter().copied(), |name, p, o, _| {
            positions.insert(name, (p, o));
        })?;
        Ok(Self(positions))
    }
}

impl Coordinates for FinalPlacement {
    fn position(&self, name: &str) -> Option<(Placed, Orientation)> {
        self.0.get(name).copied()
    }
}

fn visit_positions(
    design: &Design,
    bundle: &PhysicalBundle,
    positions: impl Iterator<Item = Placed>,
    mut visit: impl FnMut(String, Placed, Orientation, bool),
) -> Result<()> {
    let fillers: rustc_hash::FxHashSet<_> = bundle
        .generated_fillers
        .iter()
        .map(String::as_str)
        .collect();
    for (c, placed) in design.cells.iter().zip(positions) {
        if fillers.contains(c.name.as_str()) {
            continue;
        }
        let orientation = rustroad_core::placed_orientation_for(design, c, &placed)?;
        let name = names::escape_segment(&c.name);
        visit(name, placed, orientation, c.fixed.is_some());
    }
    Ok(())
}

impl Legalizer {
    pub fn new(
        design: &Design,
        bundle: &PhysicalBundle,
        positions: impl Iterator<Item = Placed>,
        limits: &ResizerLimits,
    ) -> Result<Self> {
        let site = [design.site.width, design.site.height];
        let mut blockages = rustroad_workspace::resize::supply_keepouts(design, bundle)?;
        blockages.extend_from_slice(
            bundle
                .config
                .as_ref()
                .map_or(&[][..], |c| c.placement_blockages.as_slice()),
        );
        let segments = rustroad_core::fixed::row_segments(design, limits.max_row_work)?;
        if segments.len().saturating_mul(blockages.len()) > limits.max_row_work {
            return Err(crate::Error::Invalid("resizer row blockage budget".into()));
        }
        let rows = design
            .rows
            .iter()
            .map(|r| {
                (
                    r.y,
                    LegalRow {
                        orientation: r.orientation,
                        segments: Vec::new(),
                        occupied: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let mut this = Self {
            rows,
            positions: Default::default(),
            occupancy: BTreeMap::new(),
            core: design.core_area,
            site,
            bin: [site[0].saturating_mul(32), site[1].saturating_mul(4)],
            spacing: site[0].saturating_mul(i64::from(
                bundle.config.as_ref().map_or(0, |c| c.cell_spacing_sites),
            )),
            x_radius: site[0].saturating_mul(i64::from(limits.max_displacement_sites)),
            y_radius: site[1].saturating_mul(i64::from(limits.max_displacement_rows)),
            max_density_pct: limits.max_density_pct,
        };
        for r in segments {
            let open = subtract_blockages(r, site, &blockages);
            this.rows.get_mut(&r.y).unwrap().segments.extend(open);
        }
        visit_positions(
            design,
            bundle,
            positions,
            |name, placed, orientation, fixed| {
                if fixed {
                    this.positions.insert(
                        name,
                        CellPosition {
                            placed,
                            orientation,
                            fixed: true,
                        },
                    );
                } else {
                    this.apply(
                        &name,
                        PlacementEdit {
                            placed,
                            orientation,
                            displacement: 0,
                        },
                    );
                }
            },
        )?;
        Ok(this)
    }

    pub fn position(&self, name: &str) -> Option<(Placed, Orientation)> {
        self.positions.get(name).map(|p| (p.placed, p.orientation))
    }

    pub fn is_fixed(&self, name: &str) -> bool {
        self.positions.get(name).is_some_and(|p| p.fixed)
    }

    pub(crate) fn core_area(&self) -> Rect {
        self.core
    }

    pub fn positions(&self) -> impl Iterator<Item = (&str, [i64; 2])> + '_ {
        self.positions
            .iter()
            .map(|(n, p)| (n.as_str(), [p.placed.x, p.placed.y]))
    }

    /// Guess sites using this row snapshot. Retain only successful
    /// observations of the access predicate, never a placement decision.
    /// A speculative error is retried in order if the site is needed.
    pub(crate) fn probe(
        &self,
        name: &str,
        master: &Master,
        anchor: [i64; 2],
        access: &SnapshotAccess<'_>,
    ) -> Probes {
        let seen = std::cell::RefCell::new(Vec::new());
        let _ = self.plan(name, master, anchor, &|master, orientation, point| {
            let ok = access(master, orientation, point)?;
            seen.borrow_mut().push((orientation, point, ok));
            Ok(ok)
        });
        Probes(seen.into_inner())
    }

    pub fn plan(
        &self,
        name: &str,
        master: &Master,
        anchor: [i64; 2],
        access: &Access<'_>,
    ) -> Result<Option<PlacementEdit>> {
        self.plan_with_retry(name, master, anchor, access, false)
    }

    pub fn plan_with_retry(
        &self,
        name: &str,
        master: &Master,
        anchor: [i64; 2],
        access: &Access<'_>,
        expand: bool,
    ) -> Result<Option<PlacementEdit>> {
        // Preserve locality unless a dense neighborhood has no legal site.
        // The configured displacement bounds apply to both attempts.
        let local = [
            self.x_radius.min(self.site[0].saturating_mul(128)),
            self.y_radius.min(self.site[1].saturating_mul(12)),
        ];
        let full = [self.x_radius, self.y_radius];
        let nearby = self.search(name, master, anchor, access, local)?;
        if !expand || nearby.is_some() || full == local {
            return Ok(nearby);
        }
        self.search(name, master, anchor, access, full)
    }

    fn search(
        &self,
        name: &str,
        master: &Master,
        anchor: [i64; 2],
        access: &Access<'_>,
        [x_radius, y_radius]: [i64; 2],
    ) -> Result<Option<PlacementEdit>> {
        let old = self.positions.get(name);
        let [width, height] = master.size;
        if old.is_some_and(|p| p.fixed)
            || width <= 0
            || width % self.site[0] != 0
            || height != self.site[1]
        {
            return Ok(None);
        }
        let [ax, ay] = anchor;
        let x_min = ax.saturating_sub(x_radius);
        let x_max = ax.saturating_add(x_radius);
        let mut best: Option<(u64, i64, i64, Orientation)> = None;
        let mut sites = Vec::new();
        let mirrored_x = old.is_some_and(|p| p.placed.mirrored_x);
        if mirrored_x && !master.symmetry.iter().any(|s| s == "Y") {
            return Ok(None);
        }
        let flex = master.symmetry.iter().any(|s| s == "X");
        let removed = old.map(|p| self.covered_bins(p.placed));
        // A Manhattan shell is a complete prefix of the placement order,
        // including every tie on its outer boundary. Grow it geometrically
        // only if all closer sites failed. Keep one escape budget across
        // shells and never ask about the same site twice.
        let limit = x_radius as u64 + y_radius as u64;
        let mut radius = (self.site[0] as u64)
            .saturating_mul(8)
            .max(self.site[1] as u64)
            .min(limit);
        let mut first = 0;
        let mut remaining = 64;
        loop {
            let dy_max = radius.min(y_radius as u64) as i64;
            for (&y, row) in self
                .rows
                .range(ay.saturating_sub(dy_max)..=ay.saturating_add(dy_max))
            {
                let dy = ay.abs_diff(y);
                if (row.orientation.is_flipped_y() && !flex) || best.is_some_and(|b| dy > b.0) {
                    continue;
                }
                for &(start, end) in &row.segments {
                    let Some(last) = end.checked_sub(width) else {
                        continue;
                    };
                    let dx_max = (radius - dy).min(i64::MAX as u64) as i64;
                    let lo = x_min.max(start).max(ax.saturating_sub(dx_max));
                    let hi = x_max.min(last).min(ax.saturating_add(dx_max));
                    if lo > hi {
                        continue;
                    }
                    let step = i128::from(self.site[0]);
                    let origin = i128::from(start);
                    let mut x =
                        origin + (i128::from(lo) - origin + step - 1).div_euclid(step) * step;
                    while x <= i128::from(hi) {
                        let x1 = x as i64;
                        let score = ax.abs_diff(x1).saturating_add(dy);
                        if score >= first && best.is_none_or(|b| (score, y, x1) < (b.0, b.1, b.2)) {
                            let p = Placed {
                                mirrored_x,
                                id: 0,
                                x: x1,
                                y,
                                width,
                                height,
                            };
                            if let Some(after) = collision(row, p, name, self.spacing) {
                                // All sites up to the right clearance of this interval collide.
                                x = (x + step).max(
                                    origin
                                        + (i128::from(after) - origin + step - 1).div_euclid(step)
                                            * step,
                                );
                                continue;
                            }
                            if self.density_fits(p, removed.as_ref()) {
                                if old.is_some() {
                                    best = Some((
                                        score,
                                        y,
                                        x1,
                                        row.orientation.with_mirrored_x(mirrored_x),
                                    ));
                                } else {
                                    sites.push((
                                        score,
                                        y,
                                        x1,
                                        row.orientation.with_mirrored_x(mirrored_x),
                                    ));
                                }
                            }
                        }
                        x += step;
                    }
                }
            }
            // Escape queries are considerably more expensive than row checks.
            // Query in exact cost order, never accept an unchecked fallback.
            sites.sort_unstable_by_key(|s| (s.0, s.1, s.2));
            for site in sites.drain(..).take(remaining) {
                remaining -= 1;
                if access(master, site.3, [site.2, site.1])? {
                    best = Some(site);
                    break;
                }
            }
            if best.is_some() || remaining == 0 || radius == limit {
                break;
            }
            first = radius + 1;
            radius = radius.saturating_mul(3).min(limit);
        }
        Ok(best.map(|(displacement, y, x, orientation)| PlacementEdit {
            placed: Placed {
                mirrored_x,
                id: 0,
                x,
                y,
                width,
                height,
            },
            orientation,
            displacement,
        }))
    }

    pub fn apply(&mut self, name: &str, change: PlacementEdit) {
        let _ = self.apply_undoable(name, change);
    }

    /// Apply a placement edit and return the previous position (if any) so a
    /// rejected batch/group can roll back in O(k) without cloning the whole chip.
    pub(crate) fn apply_undoable(
        &mut self,
        name: &str,
        change: PlacementEdit,
    ) -> Option<CellPosition> {
        let old = self.positions.remove(name);
        if let Some(old_ref) = &old {
            let p = old_ref.placed;
            self.rows.get_mut(&p.y).unwrap().occupied.remove(&p.x);
            for (bin, area) in self.covered_bins(p) {
                let used = self.occupancy.get_mut(&bin).unwrap();
                *used -= area;
                if *used == 0 {
                    self.occupancy.remove(&bin);
                }
            }
        }
        let p = change.placed;
        self.rows
            .get_mut(&p.y)
            .unwrap()
            .occupied
            .insert(p.x, (name.to_owned(), p.x + p.width));
        for (bin, area) in self.covered_bins(p) {
            *self.occupancy.entry(bin).or_default() += area;
        }
        self.positions.insert(
            name.to_owned(),
            CellPosition {
                placed: p,
                orientation: change.orientation,
                fixed: false,
            },
        );
        old
    }

    pub(crate) fn rollback_apply(&mut self, undo: Vec<(String, Option<CellPosition>)>) {
        for (name, prior) in undo.into_iter().rev() {
            if let Some(cur) = self.positions.remove(&name) {
                let p = cur.placed;
                self.rows.get_mut(&p.y).unwrap().occupied.remove(&p.x);
                for (bin, area) in self.covered_bins(p) {
                    let used = self.occupancy.get_mut(&bin).unwrap();
                    *used -= area;
                    if *used == 0 {
                        self.occupancy.remove(&bin);
                    }
                }
            }
            if let Some(old) = prior {
                let p = old.placed;
                if !old.fixed {
                    self.rows
                        .get_mut(&p.y)
                        .unwrap()
                        .occupied
                        .insert(p.x, (name.clone(), p.x + p.width));
                    for (bin, area) in self.covered_bins(p) {
                        *self.occupancy.entry(bin).or_default() += area;
                    }
                }
                self.positions.insert(name, old);
            }
        }
    }

    fn bin_origin(&self, bin: Bin) -> [i128; 2] {
        [
            i128::from(self.core.lx) + i128::from(bin[0]) * i128::from(self.bin[0]),
            i128::from(self.core.ly) + i128::from(bin[1]) * i128::from(self.bin[1]),
        ]
    }

    fn covered_bins(&self, p: Placed) -> Vec<(Bin, i128)> {
        self.bin_areas(p).collect()
    }

    fn bin_areas(&self, p: Placed) -> impl Iterator<Item = (Bin, i128)> {
        let horizontal =
            |x: i64| ((i128::from(x) - i128::from(self.core.lx)) / i128::from(self.bin[0])) as i64;
        let vertical =
            ((i128::from(p.y) - i128::from(self.core.ly)) / i128::from(self.bin[1])) as i64;
        let last = p.x + p.width;
        (horizontal(p.x)..=horizontal(last - 1)).map(move |bx| {
            let bin = [bx, vertical];
            let [x, _] = self.bin_origin(bin);
            let area = (i128::from(last).min(x + i128::from(self.bin[0])) - i128::from(p.x).max(x))
                * i128::from(p.height);
            (bin, area)
        })
    }

    fn density_fits(&self, p: Placed, removed: Option<&Vec<(Bin, i128)>>) -> bool {
        self.bin_areas(p).all(|(bin, area)| {
            let removed = removed
                .and_then(|bins| bins.iter().find(|(b, _)| *b == bin))
                .map_or(0, |(_, area)| *area);
            if area <= removed {
                return true; // An existing overfull bin can stay level or be relieved.
            }
            let used = self.occupancy.get(&bin).copied().unwrap_or(0) - removed + area;
            let [x, y] = self.bin_origin(bin);
            let top = (y + i128::from(self.bin[1]) - 1).min(i128::from(self.core.uy));
            let right = x + i128::from(self.bin[0]);
            let open: i128 = self
                .rows
                .range(y as i64..=top as i64)
                .flat_map(|(_, r)| &r.segments)
                .map(|&(a, b)| (right.min(i128::from(b)) - x.max(i128::from(a))).max(0))
                .sum::<i128>()
                * i128::from(self.site[1]);
            used as f64 * 100.0 <= open as f64 * self.max_density_pct
        })
    }
}

fn collision(row: &LegalRow, p: Placed, name: &str, gap: i64) -> Option<i64> {
    let end = p.x + p.width;
    let before = row
        .occupied
        .range(..=p.x)
        .rev()
        .find(|(_, (n, _))| n != name);
    if let Some((_, (_, stop))) = before
        && p.x < stop.saturating_add(gap)
    {
        return Some(stop.saturating_add(gap));
    }
    let after = row.occupied.range(p.x..).find(|(_, (n, _))| n != name);
    after.and_then(|(&start, (_, stop))| {
        (end.saturating_add(gap) > start).then_some(stop.saturating_add(gap))
    })
}

fn subtract_blockages(row: Row, site: [i64; 2], blocks: &[Rect]) -> Vec<(i64, i64)> {
    let origin = i128::from(row.x_start);
    let step = i128::from(site[0]);
    let mut cuts: Vec<_> = blocks
        .iter()
        .filter(|b| b.ly < row.y + site[1] && row.y < b.uy)
        .filter_map(|b| {
            let lo = (origin + (i128::from(b.lx) - origin).div_euclid(step) * step).max(origin);
            let hi = (origin + (i128::from(b.ux) - origin + step - 1).div_euclid(step) * step)
                .min(i128::from(row.x_end));
            (lo < hi).then_some((lo as i64, hi as i64))
        })
        .collect();
    cuts.sort_unstable();
    cuts.push((row.x_end, row.x_end));
    let mut cursor = row.x_start;
    let mut open = Vec::new();
    for (lo, hi) in cuts {
        if cursor < lo {
            open.push((cursor, lo));
        }
        cursor = cursor.max(hi);
    }
    open
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    pub(crate) fn fixture() -> (Legalizer, Master) {
        let row = Row {
            x_start: -20_000,
            x_end: 20_000,
            y: 0,
            orientation: Orientation::N,
        };
        let block = Rect {
            lx: 2_500,
            ly: -100,
            ux: 4_500,
            uy: 1_000,
        };
        let segments = subtract_blockages(row, [1_000, 2_000], &[block]);
        assert_eq!(segments, [(-20_000, 2_000), (5_000, 20_000)]);
        let make_row = |orientation, segments| LegalRow {
            orientation,
            segments,
            occupied: BTreeMap::new(),
        };
        let mut legal = Legalizer {
            rows: BTreeMap::from([
                (0, make_row(Orientation::N, segments)),
                (2_000, make_row(Orientation::FS, vec![(-20_000, 20_000)])),
            ]),
            positions: Default::default(),
            occupancy: BTreeMap::new(),
            core: Rect {
                lx: -20_000,
                ly: 0,
                ux: 20_000,
                uy: 4_000,
            },
            site: [1_000, 2_000],
            bin: [32_000, 8_000],
            spacing: 1_000,
            x_radius: 64_000,
            y_radius: 4_000,
            max_density_pct: 85.0,
        };
        let master = Master {
            name: "test".into(),
            class: Some("CORE".into()),
            site: "s".into(),
            size: [4_000, 2_000],
            buses: BTreeMap::new(),
            obstruction_spacing: BTreeMap::new(),
            pins: Vec::new(),
            obstructions: Vec::new(),
            symmetry: vec!["X".to_owned()],
        };
        let occupied = Placed {
            mirrored_x: false,
            id: 1,
            x: -3_000,
            y: 0,
            width: 4_000,
            height: 2_000,
        };
        legal.apply(
            "existing",
            PlacementEdit {
                placed: occupied,
                orientation: Orientation::N,
                displacement: 0,
            },
        );
        (legal, master)
    }

    #[test]
    fn mirrored_replacement_keeps_x_polarity_on_a_different_row() {
        let (mut legal, mut master) = fixture();
        let (mut placed, _) = legal.position("existing").unwrap();
        placed.mirrored_x = true;
        legal.apply(
            "existing",
            PlacementEdit {
                placed,
                orientation: Orientation::FN,
                displacement: 0,
            },
        );
        let plan = |m: &Master| {
            legal
                .plan("existing", m, [-3_000, 2_000], &|_, _, _| Ok(true))
                .unwrap()
        };
        assert!(plan(&master).is_none());
        master.symmetry.push("Y".into());
        let change = plan(&master).unwrap();
        assert_eq!(change.orientation, Orientation::S);
        assert!(change.placed.mirrored_x);
    }

    #[test]
    fn pin_escape_rejects_nearest_row_and_respects_blockage_and_occupied_sites() {
        let (legal, master) = fixture();
        let change = legal
            .plan("new", &master, [2_000, 0], &|_, orient, at| {
                Ok(orient == Orientation::N && at[0] >= 0)
            })
            .unwrap()
            .unwrap();
        assert_eq!(change.orientation, Orientation::N);
        assert!(change.placed.x >= 5000);
        assert!(
            legal
                .plan("new", &master, [2_000, 0], &|_, _, _| Ok(false))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dense_row_retry_respects_displacement_and_access_limits() {
        let (mut legal, master) = fixture();
        legal.core.ux = 200_000;
        legal.rows.get_mut(&0).unwrap().segments = vec![(150_000, 200_000)];
        legal.y_radius = 0;
        legal.x_radius = 149_000;
        let allow = |_: &Master, _, _| Ok(true);
        assert!(
            legal
                .plan_with_retry("new", &master, [0, 0], &allow, true)
                .unwrap()
                .is_none()
        );
        legal.x_radius = 151_000;
        assert!(
            legal
                .plan("new", &master, [0, 0], &allow)
                .unwrap()
                .is_none()
        );
        let edit = legal
            .plan_with_retry(
                "new",
                &master,
                [0, 0],
                &|_, _, [x, _]| Ok(x > 150_000),
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(edit.placed.x, 151_000);
        assert!(
            legal
                .plan_with_retry("new", &master, [0, 0], &|_, _, _| Ok(false), true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn expanding_shells_visit_the_same_64_sites_as_exhaustive_search() {
        let (mut legal, master) = fixture();
        legal.core.uy = 12_000;
        legal.y_radius = 20_000;
        for i in 2..6 {
            legal.rows.insert(i * 2_000, legal.rows[&2_000].clone());
        }
        // Include anchors outside the core, off-grid points and exact
        // ties between rows, with holes, occupancy and spacing constraints.
        for anchor in [[0, 0], [1_500, 3_000], [-23_105, 10_760], [21_300, -625]] {
            let mut reference = Vec::new();
            for (&y, row) in &legal.rows {
                for &(start, end) in &row.segments {
                    for x in (start..=end - master.size[0]).step_by(legal.site[0] as usize) {
                        let p = Placed {
                            id: 0,
                            mirrored_x: false,
                            x,
                            y,
                            width: master.size[0],
                            height: master.size[1],
                        };
                        if collision(row, p, "new", legal.spacing).is_none()
                            && legal.density_fits(p, None)
                        {
                            reference.push((x.abs_diff(anchor[0]) + y.abs_diff(anchor[1]), y, x));
                        }
                    }
                }
            }
            reference.sort_unstable();
            assert!(reference.len() > 64);
            for success in [1, 21, 64, 65] {
                let visited = std::cell::RefCell::new(Vec::new());
                let edit = legal
                    .plan("new", &master, anchor, &|_, _, [x, y]| {
                        let mut seen = visited.borrow_mut();
                        seen.push((x.abs_diff(anchor[0]) + y.abs_diff(anchor[1]), y, x));
                        Ok(seen.len() == success)
                    })
                    .unwrap();
                assert_eq!(visited.into_inner(), reference[..success.min(64)]);
                assert_eq!(
                    edit.map(|site| (site.displacement, site.placed.y, site.placed.x)),
                    (success <= 64).then(|| reference[success - 1])
                );
            }
        }
    }

    #[test]
    fn bounded_row_search_avoids_blocked_sites_and_stays_below_five_ms() {
        let (legal, master) = fixture();
        let mut samples = Vec::new();
        for _ in 0..64 {
            let start = Instant::now();
            let edit = legal
                .plan("new", &master, [2_000, 0], &|_, _, _| Ok(true))
                .unwrap()
                .unwrap();
            samples.push(start.elapsed());
            assert_eq!((edit.placed.x, edit.placed.y), (2_000, 2_000));
            assert_eq!(edit.orientation, Orientation::FS);
            assert_eq!(edit.displacement, 2_000);
        }
        let worst = samples.into_iter().max().unwrap();
        eprintln!("64 local legalization batches, maximum {worst:?}");
        assert!(
            worst < Duration::from_millis(5),
            "legalizer batch {worst:?}"
        );
    }
}
