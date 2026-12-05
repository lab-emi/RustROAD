// SPDX-License-Identifier: Apache-2.0
//! Bounded integer-DBU geometry shared by physical verification and streamout.
#![deny(unsafe_code)]

mod polygon;
mod region;

pub use polygon::{AreaIndex, Shape, polygon_slabs};
pub use region::Region;

use crate::{Error, Result};
use num_rational::BigRational;
use num_traits::ToPrimitive;
use rustroad_formats::gds::GdsLimits;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

pub type Point = [i64; 2];
pub type BoxDbu = [i64; 4];

/// Coordinates stay in i64. The admission ceiling leaves headroom for exact
/// products, grid arithmetic, and origin shifts.
pub const COORD_LIMIT: i64 = 1 << 50;

#[derive(Clone, Debug)]
pub struct ResourceLimits {
    pub gds: GdsLimits,
    pub max_output_bytes: u64,
    pub max_output_records: u64,
    pub max_text_bytes: u64,
    pub max_rules_bytes: u64,
    pub max_input_files: usize,
    pub max_instances: usize,
    pub max_shapes: usize,
    pub max_vertices: usize,
    pub max_region_items: usize,
    pub max_sloped_items: usize,
    pub max_work: usize,
    pub max_windows: usize,
    pub max_phases: usize,
    pub max_tiles_per_phase: usize,
    pub max_output_tiles: usize,
    pub max_domains: usize,
    pub max_bin_entries: usize,
    pub max_anchors: usize,
    pub max_candidates: usize,
    pub max_boxes: usize,
    pub max_pending: usize,
    pub max_depth: usize,
    pub max_rational_bits: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            gds: GdsLimits {
                max_bytes: 128 << 20,
                max_structures: 16_384,
                max_retained_points: 8_000_000,
                max_depth: 64,
                ..GdsLimits::default()
            },
            max_output_bytes: 256 << 20,
            max_output_records: 16_000_000,
            max_text_bytes: 64 << 20,
            max_rules_bytes: 1 << 20,
            max_input_files: 64,
            max_instances: 4_000_000,
            max_shapes: 2_000_000,
            max_vertices: 8_000_000,
            max_region_items: 8_000_000,
            max_sloped_items: 250_000,
            max_work: 200_000_000,
            max_windows: 100_000,
            max_phases: 64,
            max_tiles_per_phase: 1_000_000,
            max_output_tiles: 1_700_000,
            max_domains: 4096,
            max_bin_entries: 1_000_000,
            max_anchors: 250_000,
            max_candidates: 4096,
            max_boxes: 16_000_000,
            max_pending: 64,
            max_depth: 32,
            max_rational_bits: 16_384,
        }
    }
}

pub(crate) fn charge(used: &mut usize, amount: usize, limit: usize, name: &str) -> Result<()> {
    *used = used
        .checked_add(amount)
        .filter(|&n| n <= limit)
        .ok_or_else(|| Error::Budget(name.into()))?;
    Ok(())
}

pub(crate) fn admit(amount: usize, limit: usize, name: &str) -> Result<()> {
    charge(&mut 0, amount, limit, name)
}

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Input {
        code: "INVALID_LAYOUT",
        message: message.into(),
    }
}

pub fn valid(b: BoxDbu) -> bool {
    b[0] < b[2] && b[1] < b[3]
}

pub fn checked_box(b: BoxDbu) -> Result<BoxDbu> {
    if !valid(b)
        || b.iter()
            .any(|&v| !(-COORD_LIMIT..=COORD_LIMIT).contains(&v))
    {
        return Err(invalid(format!(
            "invalid or out-of-range DBU rectangle {b:?}"
        )));
    }
    Ok(b)
}

pub fn intersection(a: BoxDbu, b: BoxDbu) -> Option<BoxDbu> {
    let c = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    valid(c).then_some(c)
}

pub fn bounds_union(a: BoxDbu, b: BoxDbu) -> BoxDbu {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

pub fn bounds(points: &[Point]) -> Option<BoxDbu> {
    points
        .iter()
        .map(|&[x, y]| [x, y, x, y])
        .reduce(bounds_union)
}

pub fn area(b: BoxDbu) -> i128 {
    (i128::from(b[2]) - i128::from(b[0])) * (i128::from(b[3]) - i128::from(b[1]))
}

pub fn expanded(b: BoxDbu, halo: i64) -> BoxDbu {
    [b[0] - halo, b[1] - halo, b[2] + halo, b[3] + halo]
}

pub fn span(a: Point, b: Point) -> BoxDbu {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[0].max(b[0]),
        a[1].max(b[1]),
    ]
}

pub(crate) fn core_box(b: rustroad_core::Rect) -> BoxDbu {
    [b.lx, b.ly, b.ux, b.uy]
}

/// Exact percentages to a millionth of a percentage point. Reject excess
/// precision up front so threshold decisions never use binary floating point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Percent(i64);

impl Percent {
    const SCALE: i64 = 1_000_000;

    pub fn from_whole(value: u8) -> Option<Self> {
        (value <= 100).then_some(Self(i64::from(value) * Self::SCALE))
    }

    pub fn as_f64(self) -> f64 {
        self.0 as f64 / Self::SCALE as f64
    }

    pub(crate) fn area_at(self, total: i128) -> BigRational {
        BigRational::from_integer(total.into())
            * BigRational::new(self.0.into(), (100 * Self::SCALE).into())
    }

    pub(crate) fn compare_area(self, covered: &BigRational, total: i128) -> std::cmp::Ordering {
        covered.cmp(&self.area_at(total))
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let value = rustroad_formats::lef::parse_micron_dbu(raw.get(), Self::SCALE as u32)
            .map_err(serde::de::Error::custom)?;
        if !(0..=100 * Self::SCALE).contains(&value) {
            return Err(serde::de::Error::custom(
                "percentage must be within 0..=100",
            ));
        }
        Ok(Self(value))
    }
}

pub(crate) fn percent(covered: &BigRational, total: i128) -> f64 {
    (covered / BigRational::from_integer(total.into()) * BigRational::from_integer(100.into()))
        .to_f64()
        .expect("bounded density ratio")
}

#[derive(Debug, Serialize)]
pub(crate) struct ExactArea {
    pub area_dbu2: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fractional_area_dbu2: Option<String>,
}

impl From<&BigRational> for ExactArea {
    fn from(area: &BigRational) -> Self {
        Self {
            area_dbu2: area
                .is_integer()
                .then(|| area.to_integer().to_i128())
                .flatten(),
            fractional_area_dbu2: (!area.is_integer()).then(|| area.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn cells(r: &Region) -> BTreeSet<Point> {
        r.rectangles()
            .into_iter()
            .flat_map(|[lx, ly, ux, uy]| (lx..ux).flat_map(move |x| (ly..uy).map(move |y| [x, y])))
            .collect()
    }

    #[test]
    fn manhattan_booleans_and_perimeter_match_integer_cell_oracle() {
        let limits = ResourceLimits::default();
        let a = Region::from_rects(&[[1, 0, 4, 3], [0, 2, 2, 6], [1, 2, 3, 5]], &limits).unwrap();
        let b = Region::from_rects(&[[0, 0, 3, 1], [1, 1, 2, 4], [2, 2, 5, 6]], &limits).unwrap();
        let (ac, bc) = (cells(&a), cells(&b));
        assert_eq!(
            cells(&a.union(&b, &limits, &mut 0).unwrap()),
            ac.union(&bc).copied().collect()
        );
        assert_eq!(
            cells(&a.intersect(&b, &limits, &mut 0).unwrap()),
            ac.intersection(&bc).copied().collect()
        );
        assert_eq!(
            cells(&a.subtract(&b, &limits, &mut 0).unwrap()),
            ac.difference(&bc).copied().collect()
        );
        assert_eq!(a.area(), ac.len() as i128);
        let edge_count: usize = ac
            .iter()
            .map(|&[x, y]| {
                [[x - 1, y], [x + 1, y], [x, y - 1], [x, y + 1]]
                    .iter()
                    .filter(|p| !ac.contains(*p))
                    .count()
            })
            .sum();
        assert_eq!(a.perimeter(), edge_count as i128);
    }

    #[test]
    fn corner_components_and_closed_boundaries_are_distinguished() {
        let limits = ResourceLimits::default();
        let a = Region::from_rects(&[[0, 0, 1, 1], [1, 1, 2, 2], [2, 2, 3, 3]], &limits).unwrap();
        assert_eq!(a.components(true, &limits, &mut 0).unwrap().len(), 1);
        assert_eq!(a.components(false, &limits, &mut 0).unwrap().len(), 3);
        assert!(a.contains_point([1, 1]));
        assert!(!a.contains_point([3, 1]));
    }

    #[test]
    fn sloped_union_crossings_and_window_clips_keep_fractional_area() {
        let limits = ResourceLimits::default();
        let a = Shape::from_polygon(&[[0, 0], [4, 0], [0, 4]], &limits, &mut 0).unwrap();
        let b = Shape::from_polygon(&[[0, 0], [4, 0], [4, 4]], &limits, &mut 0).unwrap();
        let both = AreaIndex::new(a.iter().chain(&b), &limits, &mut 0).unwrap();
        assert_eq!(
            both.area_in([0, 0, 4, 4], &limits, &mut 0).unwrap(),
            BigRational::from_integer(12.into())
        );
        assert!(!a[0].overlaps_box([3, 1, 5, 3], &limits, &mut 0).unwrap());
        assert!(a[0].overlaps_box([2, 1, 5, 3], &limits, &mut 0).unwrap());
        let c = Shape::from_polygon(&[[0, 0], [3, 0], [0, 2]], &limits, &mut 0).unwrap();
        let c = AreaIndex::new(&c, &limits, &mut 0).unwrap();
        assert_eq!(
            c.area_in([0, 0, 1, 2], &limits, &mut 0).unwrap(),
            BigRational::new(5.into(), 3.into())
        );
    }

    #[test]
    fn rectilinear_decomposition_preserves_l_shapes_and_bridged_holes() {
        let limits = ResourceLimits::default();
        let points = [
            [0, 0],
            [6, 0],
            [6, 6],
            [0, 6],
            [0, 2],
            [2, 2],
            [2, 4],
            [4, 4],
            [4, 2],
            [2, 2],
            [0, 2],
        ];
        let pieces = polygon_slabs(&points, &limits, &mut 0).unwrap();
        let region = Region::from_rects(&pieces, &limits).unwrap();
        assert_eq!(region.area(), 32);
        assert!(!region.contains_point([3, 3]));
        assert!(region.contains_point([1, 3]));
        let points = [[0, 0], [6, 0], [6, 2], [2, 2], [2, 6], [0, 6]];
        let pieces = polygon_slabs(&points, &limits, &mut 0).unwrap();
        assert_eq!(Region::from_rects(&pieces, &limits).unwrap().area(), 20);
    }

    #[test]
    fn geometry_limit_fails_before_additional_output() {
        let limits = ResourceLimits {
            max_region_items: 1,
            ..ResourceLimits::default()
        };
        let result = Region::from_rects(&[[0, 0, 1, 1], [1, 1, 2, 2]], &limits);
        assert!(matches!(result, Err(Error::Budget(_))));
    }
}
