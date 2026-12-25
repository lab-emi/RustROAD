// SPDX-License-Identifier: Apache-2.0
//! Bounded, deterministic physical-design primitives. All geometry is integer DBU.
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use slotmap::{Key, SlotMap, new_key_type};
use std::collections::{HashMap, HashSet};

pub mod connectivity;
pub mod dont_use;
pub mod extract;
pub mod fixed;
mod hole_sweep;
mod instance_obstacles;
pub mod io;
pub mod jumper;
pub mod macro_place;
pub mod memory;
mod own_pins;
pub mod pdn;
pub mod place;
pub mod power;
pub mod route_batches;
mod route_graph;
mod route_queue;
pub(crate) mod route_rules;
mod route_search;
pub mod routing;
mod routing_target;
mod rule_index;
pub mod supply;
pub mod tap;
pub(crate) mod troute;
pub use troute::MemoryEstimate;

/// Maximum admitted physical instances, including fillers, taps, and clock buffers.
pub const MAX_PHYSICAL_INSTANCES: usize = 32_000_000;
pub mod wire_runs;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum Orientation {
    /// North, without reflection.
    #[default]
    N,
    /// Reflect Y about the horizontal midline.
    FS,
    /// Reflect X about the vertical midline.
    FN,
    /// Rotate 180 degrees.
    S,
}

impl Orientation {
    /// Orientations in access-table order.
    pub const ALL: [Self; 4] = [Self::N, Self::FS, Self::FN, Self::S];

    /// True when the top and bottom rails exchange positions.
    #[must_use]
    pub const fn is_flipped_y(self) -> bool {
        matches!(self, Self::FS | Self::S)
    }

    /// True when the left and right edges exchange positions.
    #[must_use]
    pub const fn is_mirrored_x(self) -> bool {
        matches!(self, Self::FN | Self::S)
    }

    /// Stable index for per-orientation tables.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::N => 0,
            Self::FS => 1,
            Self::FN => 2,
            Self::S => 3,
        }
    }

    /// Set horizontal reflection while preserving row polarity.
    #[must_use]
    pub const fn with_mirrored_x(self, mirrored_x: bool) -> Self {
        match (self.is_flipped_y(), mirrored_x) {
            (false, false) => Self::N,
            (true, false) => Self::FS,
            (false, true) => Self::FN,
            (true, true) => Self::S,
        }
    }

    /// Origin and axis signs of a layout reference whose bounding box starts
    /// at the supplied lower-left corner.
    pub fn reference_transform(self, p: &Placed) -> Result<([i64; 2], [i64; 2])> {
        let axis = |origin: i64, size: i64, flip: bool| -> Result<_> {
            if flip {
                Ok((
                    origin
                        .checked_add(size)
                        .ok_or_else(|| Error::Invalid("instance transform overflow".into()))?,
                    -1,
                ))
            } else {
                Ok((origin, 1))
            }
        };
        let (x, sx) = axis(p.x, p.width, self.is_mirrored_x())?;
        let (y, sy) = axis(p.y, p.height, self.is_flipped_y())?;
        Ok(([x, y], [sx, sy]))
    }

    /// Canonical DEF orientation token.
    #[must_use]
    pub const fn as_def_str(self) -> &'static str {
        match self {
            Self::N => "N",
            Self::FS => "FS",
            Self::FN => "FN",
            Self::S => "S",
        }
    }

    /// Parse a DEF orientation that preserves the cell axes.
    #[must_use]
    pub fn parse_def(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|o| s.eq_ignore_ascii_case(o.as_def_str()))
    }
}

/// Transform a local cell rectangle into world coordinates.
///
/// # Errors
/// Returns `Error::Invalid` for invalid geometry, non-positive dimensions,
/// or a final coordinate outside the signed 64-bit DBU range.
#[inline]
pub fn transform_rect(
    rect: Rect,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    orientation: Orientation,
) -> Result<Rect> {
    if !rect.valid() || width <= 0 || height <= 0 {
        return Err(Error::Invalid("invalid rectangle transform input".into()));
    }
    // A rail can extend outside the master. Only narrow the final coordinates.
    let axis = |lo: i64, hi: i64, origin: i64, size: i64, flip: bool| {
        let start = i128::from(origin);
        if flip {
            let end = start + i128::from(size);
            (end - i128::from(hi), end - i128::from(lo))
        } else {
            (start + i128::from(lo), start + i128::from(hi))
        }
    };
    let (lx, ux) = axis(rect.lx, rect.ux, x, width, orientation.is_mirrored_x());
    let (ly, uy) = axis(rect.ly, rect.uy, y, height, orientation.is_flipped_y());
    let convert = |v: i128| {
        i64::try_from(v).map_err(|_| Error::Invalid("rectangle transform overflow".into()))
    };
    Ok(Rect {
        lx: convert(lx)?,
        ly: convert(ly)?,
        ux: convert(ux)?,
        uy: convert(uy)?,
    })
}

new_key_type! { pub struct InstId; }

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("INVALID_DESIGN: {0}")]
    Invalid(String),
    /// A pin cannot escape the current fixed geometry; includes consumed search work.
    #[error(
        "INVALID_DESIGN: NO_ROUTE: pin {pin} net {net} has no legal access (hint: check pin clearance, increase floorplan utilization margin, expand routing layers, or adjust --config search limits)"
    )]
    PinAccess {
        pin: u32,
        net: u32,
        region: Rect,
        comparisons: usize,
        expansions: usize,
    },
    #[error("BUDGET_EXCEEDED: {0}")]
    Budget(String),
    #[error("PLACEMENT_CAPACITY: no legal row remains for instance {0}")]
    Capacity(String),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_cells: usize,
    pub max_rows: usize,
    pub max_expansions: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_cells: 1_000_000,
            max_rows: 100_000,
            max_expansions: 350_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub lx: i64,
    pub ly: i64,
    pub ux: i64,
    pub uy: i64,
}
impl Rect {
    fn valid(self) -> bool {
        self.lx < self.ux && self.ly < self.uy
    }
    fn contains(self, other: Self) -> bool {
        self.lx <= other.lx && self.ly <= other.ly && self.ux >= other.ux && self.uy >= other.uy
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    #[serde(default = "default_site_name")]
    pub name: String,
    pub width: i64,
    pub height: i64,
}
fn default_site_name() -> String {
    "rustroad_site".into()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub x_start: i64,
    pub x_end: i64,
    pub y: i64,
    #[serde(default)]
    pub orientation: Orientation,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    pub name: String,
    pub master: String,
    pub width: i64,
    pub height: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<fixed::FixedPlacement>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    pub name: String,
    pub units_per_micron: u32,
    pub die_area: Rect,
    pub core_area: Rect,
    pub site: Site,
    pub rows: Vec<Row>,
    pub cells: Vec<Cell>,
}

/// Accepted names are also safe DEF tokens and shell-safe CLI handles.
pub fn valid_handle(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// Logical/physical object names are not CLI handles. Preserve escaped Verilog
/// identifiers while forbidding controls, whitespace, and unbounded names.
pub fn valid_object_name(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && value.bytes().all(|b| b.is_ascii_graphic())
}

/// DEF escaping is independent of shell-safe revision/object handles.
pub fn def_name(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for c in value.chars() {
        if !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '/' | '[' | ']' | '-' | '!') {
            result.push('\\');
        }
        result.push(c);
    }
    result
}

impl Design {
    pub fn validate(&self, limits: &Limits) -> Result<()> {
        if self.cells.len() > limits.max_cells || self.rows.len() > limits.max_rows {
            return Err(Error::Budget(
                "cell/row count exceeds configured limit".into(),
            ));
        }
        if self.cells.is_empty() || self.rows.is_empty() {
            return Err(Error::Invalid("at least one cell and row required".into()));
        }
        if !valid_object_name(&self.name) || self.units_per_micron == 0 {
            return Err(Error::Invalid("invalid design name or DBU scale".into()));
        }
        if !self.die_area.valid()
            || !self.core_area.valid()
            || !self.die_area.contains(self.core_area)
        {
            return Err(Error::Invalid(
                "core must be a nonempty rectangle inside die".into(),
            ));
        }
        if !valid_object_name(&self.site.name) || self.site.width <= 0 || self.site.height <= 0 {
            return Err(Error::Invalid("site dimensions must be positive".into()));
        }
        let mut previous_top = None;
        for row in &self.rows {
            let top = row
                .y
                .checked_add(self.site.height)
                .ok_or_else(|| Error::Invalid("row coordinate overflow".into()))?;
            let rect = Rect {
                lx: row.x_start,
                ly: row.y,
                ux: row.x_end,
                uy: top,
            };
            if !rect.valid()
                || !self.core_area.contains(rect)
                || (i128::from(row.x_start) - i128::from(self.core_area.lx))
                    % i128::from(self.site.width)
                    != 0
                || (i128::from(row.x_end) - i128::from(row.x_start)) % i128::from(self.site.width)
                    != 0
                || (i128::from(row.y) - i128::from(self.core_area.ly))
                    % i128::from(self.site.height)
                    != 0
                || previous_top.is_some_and(|y| y > row.y)
            {
                return Err(Error::Invalid(
                    "rows must be sorted, disjoint, site-aligned and inside core".into(),
                ));
            }
            previous_top = Some(top);
        }
        let mut names = HashSet::with_capacity(self.cells.len());
        let mut masters = HashMap::new();
        for cell in &self.cells {
            if !valid_object_name(&cell.name)
                || !valid_object_name(&cell.master)
                || !names.insert(cell.name.as_str())
            {
                return Err(Error::Invalid("invalid or duplicate instance name".into()));
            }
            if cell.width <= 0
                || cell.height <= 0
                || (cell.fixed.is_none()
                    && (cell.width % self.site.width != 0 || cell.height != self.site.height))
            {
                return Err(Error::Invalid(format!(
                    "{} is not a single-height, site-aligned cell",
                    cell.name
                )));
            }
            if let Some(dimensions) =
                masters.insert(cell.master.as_str(), (cell.width, cell.height))
                && dimensions != (cell.width, cell.height)
            {
                return Err(Error::Invalid(format!(
                    "master {} has inconsistent dimensions",
                    cell.master
                )));
            }
        }
        fixed::validate(self, limits.max_expansions)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Symbol(u32);
#[derive(Default)]
pub struct SymbolInterner {
    values: Vec<String>,
    index: HashMap<String, Symbol>,
}
impl SymbolInterner {
    fn intern(&mut self, value: &str) -> Symbol {
        if let Some(symbol) = self.index.get(value) {
            return *symbol;
        }
        // Input and unique symbols have already been bounded below u32 capacity.
        let symbol = Symbol(self.values.len() as u32);
        self.values.push(value.to_owned());
        self.index.insert(value.to_owned(), symbol);
        symbol
    }
    pub fn resolve(&self, symbol: Symbol) -> &str {
        &self.values[symbol.0 as usize]
    }
}
pub struct Instance {
    pub name: Symbol,
    pub master: Symbol,
    pub width: i64,
    pub height: i64,
    pub fixed: Option<fixed::FixedPlacement>,
}
pub struct DesignDb {
    symbols: SymbolInterner,
    instances: SlotMap<InstId, Instance>,
    order: Vec<InstId>,
    rows: Vec<Row>,
}
impl DesignDb {
    pub fn new(design: &Design, limits: &Limits) -> Result<Self> {
        design.validate(limits)?;
        if design.cells.len() > (u32::MAX as usize - 1) / 2 {
            return Err(Error::Budget("interner index capacity".into()));
        }
        let mut db = Self {
            symbols: SymbolInterner::default(),
            instances: SlotMap::with_key(),
            order: Vec::with_capacity(design.cells.len()),
            rows: fixed::row_segments(design, limits.max_expansions)?,
        };
        for cell in &design.cells {
            let name = db.symbols.intern(&cell.name);
            let master = db.symbols.intern(&cell.master);
            db.order.push(db.instances.insert(Instance {
                name,
                master,
                width: cell.width,
                height: cell.height,
                fixed: cell.fixed,
            }));
        }
        Ok(db)
    }
    /// Ephemeral contiguous CPU view; the mutable arena remains separate.
    pub fn lower_cpu_ref(&self) -> ComputeView {
        let widths = self
            .order
            .par_iter()
            .map(|id| self.instances[*id].width)
            .collect();
        ComputeView {
            ids: self.order.clone(),
            widths,
            rows: self.rows.clone(),
        }
    }
    pub fn unplaced_records(&self) -> Vec<Placed> {
        self.order
            .iter()
            .map(|id| {
                let inst = &self.instances[*id];
                Placed {
                    mirrored_x: false,
                    id: id.data().as_ffi(),
                    x: inst.fixed.map_or(0, |p| p.x),
                    y: inst.fixed.map_or(0, |p| p.y),
                    width: inst.width,
                    height: inst.height,
                }
            })
            .collect()
    }
}
/// Flat immutable records with the same fresh generational IDs as DesignDb,
/// without rebuilding its strings and mutable instance payloads.
pub fn snapshot_records(design: &Design, limits: &Limits) -> Result<Vec<Placed>> {
    design.validate(limits)?;
    if design.cells.len() >= u32::MAX as usize {
        return Err(Error::Budget("snapshot instance identity capacity".into()));
    }
    let mut ids: SlotMap<InstId, ()> = SlotMap::with_capacity_and_key(design.cells.len());
    let mut records = Vec::new();
    records
        .try_reserve_exact(design.cells.len())
        .map_err(|_| Error::Budget("snapshot record allocation".into()))?;
    for cell in &design.cells {
        records.push(Placed {
            mirrored_x: false,
            id: ids.insert(()).data().as_ffi(),
            x: cell.fixed.map_or(0, |p| p.x),
            y: cell.fixed.map_or(0, |p| p.y),
            width: cell.width,
            height: cell.height,
        });
    }
    Ok(records)
}

pub struct ComputeView {
    ids: Vec<InstId>,
    widths: Vec<i64>,
    rows: Vec<Row>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    /// Horizontal reflection of a movable instance. The row determines Y.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mirrored_x: bool,
    pub id: u64,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}
#[derive(Debug)]
pub struct Placement {
    pub cells: Vec<Placed>,
    pub expansions: usize,
}

/// Fixed-order row packing in O(cells + rows), not global placement optimization.
/// Each candidate consumes one expansion; exhausted budgets produce no partial result.
pub fn place_cpu_ref(db: &DesignDb, limits: &Limits) -> Result<Placement> {
    if db.order.len() > limits.max_cells || db.rows.len() > limits.max_rows {
        return Err(Error::Budget(
            "compute view exceeds configured limit".into(),
        ));
    }
    if db.order.iter().any(|id| db.instances[*id].fixed.is_some()) {
        let fixed: Vec<_> = db
            .order
            .iter()
            .map(|id| db.instances[*id].fixed.is_some())
            .collect();
        return pack_records(db.unplaced_records(), &db.rows, &fixed, limits, |i| {
            db.symbols.resolve(db.instances[db.order[i]].name).into()
        });
    }
    let view = db.lower_cpu_ref();
    let mut cells = Vec::with_capacity(view.ids.len());
    let mut row_index = 0;
    let mut x = view
        .rows
        .first()
        .ok_or_else(|| Error::Invalid("placement requires at least one row".into()))?
        .x_start;
    let mut expansions = 0usize;
    for (id, width) in view.ids.iter().zip(&view.widths) {
        loop {
            if expansions >= limits.max_expansions {
                return Err(Error::Budget(
                    "max_expansions reached during placement".into(),
                ));
            }
            expansions += 1;
            let row = view.rows[row_index];
            if let Some(right) = x.checked_add(*width).filter(|right| *right <= row.x_end) {
                cells.push(Placed {
                    mirrored_x: false,
                    id: id.data().as_ffi(),
                    x,
                    y: row.y,
                    width: *width,
                    height: db.instances[*id].height,
                });
                x = right;
                break;
            }
            row_index += 1;
            if row_index == view.rows.len() {
                return Err(Error::Capacity(
                    db.symbols.resolve(db.instances[*id].name).into(),
                ));
            }
            x = view.rows[row_index].x_start;
        }
    }
    Ok(Placement { cells, expansions })
}

/// Fixed-order packing directly from a validated immutable design snapshot.
pub fn place_design_cpu_ref(design: &Design, limits: &Limits) -> Result<Placement> {
    pack_records(
        snapshot_records(design, limits)?,
        &fixed::row_segments(design, limits.max_expansions)?,
        &design
            .cells
            .iter()
            .map(|c| c.fixed.is_some())
            .collect::<Vec<_>>(),
        limits,
        |i| design.cells[i].name.clone(),
    )
}

fn pack_records(
    mut cells: Vec<Placed>,
    rows: &[Row],
    fixed: &[bool],
    limits: &Limits,
    name: impl Fn(usize) -> String,
) -> Result<Placement> {
    if cells.len() > limits.max_cells || rows.len() > limits.max_rows {
        return Err(Error::Budget(
            "compute view exceeds configured limit".into(),
        ));
    }
    if rows.is_empty() {
        return Err(Error::Invalid("placement requires at least one row".into()));
    }
    let mut row_index = 0;
    let mut x = rows[0].x_start;
    let mut expansions = 0;
    for (i, cell) in cells.iter_mut().enumerate() {
        if fixed[i] {
            continue;
        }
        loop {
            if expansions >= limits.max_expansions {
                return Err(Error::Budget(
                    "max_expansions reached during placement".into(),
                ));
            }
            expansions += 1;
            let row = rows[row_index];
            if let Some(right) = x
                .checked_add(cell.width)
                .filter(|right| *right <= row.x_end)
            {
                cell.x = x;
                cell.y = row.y;
                x = right;
                break;
            }
            row_index += 1;
            if row_index == rows.len() {
                return Err(Error::Capacity(name(i)));
            }
            x = rows[row_index].x_start;
        }
    }
    Ok(Placement { cells, expansions })
}

impl Orientation {
    pub const fn def(self) -> &'static str {
        self.as_def_str()
    }
}

pub fn placed_orientation_for(
    design: &Design,
    spec: &Cell,
    placed: &Placed,
) -> Result<Orientation> {
    if let Some(fixed) = spec.fixed {
        return Ok(fixed.orientation);
    }
    placed_orientation(design, placed)
}

pub fn placed_orientation(design: &Design, placed: &Placed) -> Result<Orientation> {
    let index = design
        .rows
        .binary_search_by_key(&placed.y, |r| r.y)
        .map_err(|_| Error::Invalid("instance outside rows".into()))?;
    Ok(design.rows[index]
        .orientation
        .with_mirrored_x(placed.mirrored_x))
}

/// Bounded order-independent validation permits physical-only filler instances
/// to be appended after logical cells without changing their IDs/order.
pub fn validate_placement(design: &Design, cells: &[Placed], limits: &Limits) -> Result<()> {
    design.validate(limits)?;
    if cells.len() != design.cells.len() {
        return Err(Error::Invalid("placement length mismatch".into()));
    }
    let mut intervals = Vec::with_capacity(cells.len());
    let blocked = fixed::envelopes(design)?;
    let mut work = 0usize;
    for (cell, spec) in cells.iter().zip(&design.cells) {
        if let Some(fixed) = spec.fixed {
            if cell.x != fixed.x
                || cell.y != fixed.y
                || cell.width != spec.width
                || cell.height != spec.height
            {
                return Err(Error::Invalid("fixed macro moved or resized".into()));
            }
            continue;
        }
        let rect = Rect {
            lx: cell.x,
            ly: cell.y,
            ux: cell
                .x
                .checked_add(cell.width)
                .ok_or_else(|| Error::Invalid("cell coordinate overflow".into()))?,
            uy: cell
                .y
                .checked_add(cell.height)
                .ok_or_else(|| Error::Invalid("cell coordinate overflow".into()))?,
        };
        for &b in &blocked {
            work += 1;
            if work > limits.max_expansions {
                return Err(Error::Budget("fixed macro placement overlap work".into()));
            }
            if fixed::overlaps(rect, b) {
                return Err(Error::Invalid("cell intersects fixed macro halo".into()));
            }
        }
        let index = design
            .rows
            .binary_search_by_key(&cell.y, |r| r.y)
            .map_err(|_| Error::Invalid("illegal placement: instance outside rows".into()))?;
        let row = design.rows[index];
        let right = cell
            .x
            .checked_add(cell.width)
            .ok_or_else(|| Error::Invalid("coordinate overflow".into()))?;
        if cell.width != spec.width
            || cell.height != spec.height
            || cell.x < row.x_start
            || right > row.x_end
            || (i128::from(cell.x) - i128::from(row.x_start)) % i128::from(design.site.width) != 0
        {
            return Err(Error::Invalid(
                "illegal placement: dimensions/bounds/grid".into(),
            ));
        }
        intervals.push((index, cell.x, right));
    }
    intervals.sort_unstable();
    if intervals
        .windows(2)
        .any(|w| w[0].0 == w[1].0 && w[0].2 > w[1].1)
    {
        return Err(Error::Invalid(
            "illegal placement: overlapping cells".into(),
        ));
    }
    Ok(())
}

/// Serialize fixed-order placement only. Nets, pin geometry, routing and signoff
/// are absent. Validate even when called outside the workspace API.
pub fn write_def(
    design: &Design,
    cells: &[Placed],
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    write_def_components(design, cells, output)?;
    writeln!(output, "END DESIGN")
}

pub fn write_def_components(
    design: &Design,
    cells: &[Placed],
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    write_def_components_with(design, cells, &[], output)
}

/// `write_def_components` with `extra` statements (each one complete DEF
/// line, e.g. `TRACKS`) written after the rows and before `COMPONENTS`, where
/// DEF 5.8 places the track and GCell grids.
pub fn write_def_components_with(
    design: &Design,
    cells: &[Placed],
    extra: &[String],
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    validate_placement(
        design,
        cells,
        &Limits {
            max_cells: cells.len(),
            max_rows: design.rows.len(),
            max_expansions: 64_000_000,
        },
    )
    .map_err(std::io::Error::other)?;
    writeln!(
        output,
        "VERSION 5.8 ;\nDIVIDERCHAR \"/\" ;\nBUSBITCHARS \"[]\" ;\nDESIGN {} ;\nUNITS DISTANCE MICRONS {} ;",
        def_name(&design.name),
        design.units_per_micron
    )?;
    let die = design.die_area;
    writeln!(
        output,
        "DIEAREA ( {} {} ) ( {} {} ) ;",
        die.lx, die.ly, die.ux, die.uy
    )?;
    let rows = fixed::row_segments(design, 64_000_000).map_err(std::io::Error::other)?;
    for (i, row) in rows.iter().enumerate() {
        let count =
            (i128::from(row.x_end) - i128::from(row.x_start)) / i128::from(design.site.width);
        writeln!(
            output,
            "ROW row{i} {} {} {} {} DO {count} BY 1 STEP {} 0 ;",
            def_name(&design.site.name),
            row.x_start,
            row.y,
            row.orientation.def(),
            design.site.width
        )?;
    }
    for line in extra {
        writeln!(output, "{line}")?;
    }
    writeln!(output, "COMPONENTS {} ;", cells.len())?;
    for (cell, placed) in design.cells.iter().zip(cells) {
        writeln!(
            output,
            "- {} {} + {} ( {} {} ) {} ;",
            def_name(&cell.name),
            def_name(&cell.master),
            if cell.fixed.is_some() {
                "FIXED"
            } else {
                "PLACED"
            },
            placed.x,
            placed.y,
            placed_orientation_for(design, cell, placed)
                .map_err(std::io::Error::other)?
                .def()
        )?;
    }
    writeln!(output, "END COMPONENTS")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_records_preserve_arena_identity_and_fixed_placement() {
        let d = design();
        let limits = Limits::default();
        let db = DesignDb::new(&d, &limits).unwrap();
        assert_eq!(
            snapshot_records(&d, &limits).unwrap(),
            db.unplaced_records()
        );
        let from_db = place_cpu_ref(&db, &limits).unwrap();
        let from_snapshot = place_design_cpu_ref(&d, &limits).unwrap();
        assert_eq!(from_snapshot.cells, from_db.cells);
        assert_eq!(from_snapshot.expansions, from_db.expansions);
        let small = Limits {
            max_cells: 1,
            ..limits
        };
        assert!(snapshot_records(&d, &small).is_err());
        assert!(place_cpu_ref(&db, &small).is_err());
    }

    fn design() -> Design {
        Design {
            name: "tiny".into(),
            units_per_micron: 1000,
            die_area: Rect {
                lx: 0,
                ly: 0,
                ux: 100,
                uy: 40,
            },
            core_area: Rect {
                lx: 0,
                ly: 0,
                ux: 100,
                uy: 40,
            },
            site: Site {
                name: default_site_name(),
                width: 10,
                height: 20,
            },
            rows: vec![
                Row {
                    x_start: 0,
                    x_end: 100,
                    y: 0,
                    orientation: Orientation::N,
                },
                Row {
                    x_start: 0,
                    x_end: 100,
                    y: 20,
                    orientation: Orientation::N,
                },
            ],
            cells: (0..3)
                .map(|i| Cell {
                    fixed: None,
                    name: format!("u{i}"),
                    master: "BUF".into(),
                    width: 40,
                    height: 20,
                })
                .collect(),
        }
    }
    #[test]
    fn packs_in_fixed_order_and_is_repeatable() {
        let db = DesignDb::new(&design(), &Limits::default()).unwrap();
        let first = place_cpu_ref(&db, &Limits::default()).unwrap();
        assert_eq!(
            first.cells.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>(),
            [(0, 0), (40, 0), (0, 20)]
        );
        assert_eq!(first.expansions, 4);
        assert_eq!(
            first.cells,
            place_cpu_ref(&db, &Limits::default()).unwrap().cells
        );
    }
    #[test]
    fn work_budget_and_capacity_fail_explicitly() {
        let d = design();
        let db = DesignDb::new(&d, &Limits::default()).unwrap();
        let limits = Limits {
            max_expansions: 3,
            ..Limits::default()
        };
        assert!(matches!(place_cpu_ref(&db, &limits), Err(Error::Budget(_))));
        let mut d = d;
        d.cells.extend((3..5).map(|i| Cell {
            fixed: None,
            name: format!("u{i}"),
            master: "BUF".into(),
            width: 40,
            height: 20,
        }));
        assert!(matches!(
            place_cpu_ref(
                &DesignDb::new(&d, &Limits::default()).unwrap(),
                &Limits::default()
            ),
            Err(Error::Capacity(_))
        ));
    }
    #[test]
    fn rejects_overlap_overflow_and_unknown_shapes() {
        let mut d = design();
        d.rows[1].y = 10;
        assert!(d.validate(&Limits::default()).is_err());
        d.rows[1].y = i64::MAX;
        assert!(d.validate(&Limits::default()).is_err());
        d = design();
        d.cells[0].height = 40;
        assert!(d.validate(&Limits::default()).is_err());
        d = design();
        d.cells[0].width = 30;
        assert!(d.validate(&Limits::default()).is_err()); // Inconsistent master dimensions.
    }
    #[test]
    fn symbols_and_generation_belong_to_the_database() {
        let mut db = DesignDb::new(&design(), &Limits::default()).unwrap();
        let old = db.order[0];
        let instance = db.instances.remove(old).unwrap();
        let new = db.instances.insert(instance);
        assert_ne!(old, new);
        assert!(db.instances.get(old).is_none());
        assert!(!valid_handle("rev#1"));
        assert!(!valid_handle("rev 1"));
    }
    #[test]
    fn export_rejects_invalid_public_inputs_without_panicking() {
        let mut d = design();
        let db = DesignDb::new(&d, &Limits::default()).unwrap();
        let mut cells = place_cpu_ref(&db, &Limits::default()).unwrap().cells;
        d.site.width = 0;
        assert!(write_def(&d, &cells, &mut Vec::new()).is_err());
        d = design();
        cells[1].x = 0;
        assert!(write_def(&d, &cells, &mut Vec::new()).is_err());
    }
}
