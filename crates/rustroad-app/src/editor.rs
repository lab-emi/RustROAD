// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic interactive floorplan / macro / pin-plan editor (GUI == CLI).
//!
//! Every gesture becomes one reversible [`EditOp`] on a 512-step undo / redo stack. Edits are
//! validated live with the exact workspace rules (`rustroad_core::fixed`: macro + halo inside
//! the core, pairwise non-overlapping halos), snapped to the placement site grid, and exported
//! as a `rustroad_workspace::pdk::Floorplan` JSON that `rustroad import-pdk --floorplan`
//! consumes unchanged. [`FloorplanEditor::commit_to_workspace`] publishes the edited fixed
//! placements in place through `rustroad_workspace::commit_fixed_placements` under
//! `--base-rev` optimistic locking (a stale base surfaces `REVISION_CONFLICT`).

#![deny(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;

use rustroad_core::fixed::FixedPlacement;
use rustroad_core::{Limits, Orientation, Rect, Row, Site};
use rustroad_render::{BlockageRect, CellRole, RoadScene};
use serde::{Deserialize, Serialize};

/// Maximum undo depth (oldest steps are dropped beyond it).
pub const UNDO_LIMIT: usize = 512;
/// Macros considered by pairwise halo checks (matches the workspace's 4096 fixed-macro cap).
pub const MAX_EDITABLE_MACROS: usize = 4096;
/// Blockages accepted by the editor.
pub const MAX_BLOCKAGES: usize = 4096;
/// Pin slots accepted by the editor.
pub const MAX_PIN_SLOTS: usize = 16_384;

/// Macro edge a pin slot lives on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinEdge {
    /// Top edge (offsets along +x).
    North,
    /// Bottom edge (offsets along +x).
    South,
    /// Right edge (offsets along +y).
    East,
    /// Left edge (offsets along +y).
    West,
}

impl PinEdge {
    /// All edges in display order.
    pub const ALL: [Self; 4] = [Self::North, Self::South, Self::East, Self::West];

    /// Display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::North => "North",
            Self::South => "South",
            Self::East => "East",
            Self::West => "West",
        }
    }
}

/// Edge-slot constraint for one pin of a (virtual analog) macro.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSlotConstraint {
    /// Macro instance name.
    pub macro_name: String,
    /// Macro pin name.
    pub pin: String,
    /// Connected net (optional).
    pub net: Option<String>,
    /// Edge of the macro footprint.
    pub edge: PinEdge,
    /// Slot start offset along the edge (DBU from the edge's low corner).
    pub start_dbu: i64,
    /// Slot end offset along the edge (DBU, exclusive).
    pub end_dbu: i64,
    /// Analog (shielded / matched) pin.
    pub is_analog: bool,
}

/// Editable placement state of one macro.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroState {
    /// Lower-left x (DBU).
    pub x: i64,
    /// Lower-left y (DBU).
    pub y: i64,
    /// DEF placement orientation.
    pub orientation: Orientation,
    /// Committed as a FIXED placement (`Some(FixedPlacement)`) vs. left to the placer (`None`).
    pub fixed: bool,
    /// Keep-out halo (DBU, >= 0).
    pub halo: i64,
}

/// One macro under edit.
#[derive(Clone, Debug)]
pub struct EditableMacro {
    /// Instance name.
    pub name: String,
    /// Master name.
    pub master: String,
    /// Index into `RoadScene::cells`.
    pub cell_index: u32,
    /// Footprint width (DBU).
    pub width: i64,
    /// Footprint height (DBU).
    pub height: i64,
    /// Virtual analog abstract.
    pub is_virtual: bool,
    /// Pin count (HPWL proxy weight).
    pub pin_count: u16,
    /// Current edited state.
    pub state: MacroState,
    /// State at load / last commit.
    pub original: MacroState,
}

impl EditableMacro {
    /// Footprint rectangle of `state`.
    #[must_use]
    pub fn footprint(&self, state: &MacroState) -> Rect {
        Rect {
            lx: state.x,
            ly: state.y,
            ux: state.x.saturating_add(self.width),
            uy: state.y.saturating_add(self.height),
        }
    }

    /// Footprint + halo envelope of `state` (same arithmetic as `rustroad_core::fixed::envelope`).
    #[must_use]
    pub fn envelope(&self, state: &MacroState) -> Rect {
        let h = state.halo.max(0);
        Rect {
            lx: state.x.saturating_sub(h),
            ly: state.y.saturating_sub(h),
            ux: state.x.saturating_add(self.width).saturating_add(h),
            uy: state.y.saturating_add(self.height).saturating_add(h),
        }
    }

    /// Current footprint.
    #[must_use]
    pub fn rect(&self) -> Rect {
        self.footprint(&self.state)
    }

    /// Center of `state` footprint.
    #[must_use]
    pub fn center(&self, state: &MacroState) -> [i64; 2] {
        [state.x + self.width / 2, state.y + self.height / 2]
    }

    /// Edited since load / last commit?
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.state != self.original
    }
}

/// One reversible edit.
#[derive(Clone, Debug)]
pub enum EditOp {
    /// Macro position / orientation / fixed / halo change.
    Macro {
        /// Macro index.
        index: usize,
        /// State before.
        before: MacroState,
        /// State after.
        after: MacroState,
        /// Gesture label (`move`, `flip`, `lock`, `halo`, ...).
        label: &'static str,
    },
    /// Blockage inserted at `index`.
    BlockageAdd {
        /// Insert position.
        index: usize,
        /// Blockage.
        blockage: BlockageRect,
    },
    /// Blockage removed from `index`.
    BlockageRemove {
        /// Removal position.
        index: usize,
        /// Blockage.
        blockage: BlockageRect,
    },
    /// Blockage moved / resized.
    BlockageChange {
        /// Blockage index.
        index: usize,
        /// Rect before.
        before: Rect,
        /// Rect after.
        after: Rect,
    },
    /// Pin slot inserted at `index`.
    PinSlotAdd {
        /// Insert position.
        index: usize,
        /// Slot.
        slot: PinSlotConstraint,
    },
    /// Pin slot removed from `index`.
    PinSlotRemove {
        /// Removal position.
        index: usize,
        /// Slot.
        slot: PinSlotConstraint,
    },
    /// Pin slot edited.
    PinSlotChange {
        /// Slot index.
        index: usize,
        /// Slot before.
        before: PinSlotConstraint,
        /// Slot after.
        after: PinSlotConstraint,
    },
}

/// Severity of a validation issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueSeverity {
    /// Blocks commit / export.
    Error,
    /// Advisory.
    Warning,
}

/// One live validation finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    /// Severity.
    pub severity: IssueSeverity,
    /// Stable code (`MACRO_OUTSIDE_CORE`, `MACRO_HALO_OVERLAP`, `MACRO_OFF_SITE`, ...).
    pub code: &'static str,
    /// Subject (macro / blockage / slot name).
    pub subject: String,
    /// Human-readable message.
    pub message: String,
}

/// Live validation result of the whole edit session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationReport {
    /// Findings (errors first).
    pub issues: Vec<ValidationIssue>,
    /// Approximate HPWL change (DBU) of the edited macros vs. their original placement.
    pub hpwl_delta_dbu: i64,
    /// Number of edited macros.
    pub dirty_macros: usize,
}

impl ValidationReport {
    /// Any blocking error?
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|i| i.severity == IssueSeverity::Error)
    }

    /// Error count.
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == IssueSeverity::Error)
            .count()
    }
}

/// Comparable snapshot of the editable state (tests / change detection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorSnapshot {
    /// Macro states in macro order.
    pub macros: Vec<MacroState>,
    /// Blockages as `(label, rect, layer)`.
    pub blockages: Vec<(String, Rect, Option<String>)>,
    /// Pin slots.
    pub pin_slots: Vec<PinSlotConstraint>,
}

/// Flyline weight used by the HPWL proxy: `(macro index, other endpoint, bits)`.
#[derive(Clone, Copy, Debug)]
enum FlyEnd {
    Macro(usize),
    Point([i64; 2]),
}

/// Deterministic floorplan / macro / blockage / pin-slot editor.
#[derive(Clone, Debug)]
pub struct FloorplanEditor {
    /// Design name.
    pub design_name: String,
    /// Revision the edits are based on (`--base-rev`).
    pub base_revision: String,
    /// DBU per micron.
    pub units_per_micron: u32,
    /// Die area.
    pub die_area: Rect,
    /// Core area.
    pub core_area: Rect,
    /// Placement site.
    pub site: Site,
    /// Placement rows (with orientation when loaded from a workspace).
    pub rows: Vec<Row>,
    /// Editable macros.
    pub macros: Vec<EditableMacro>,
    /// Placement (`layer == None`) and routing blockages.
    pub blockages: Vec<BlockageRect>,
    /// Pin slot constraints.
    pub pin_slots: Vec<PinSlotConstraint>,
    undo: VecDeque<EditOp>,
    redo: Vec<EditOp>,
    by_name: BTreeMap<String, usize>,
    flylines: Vec<(FlyEnd, FlyEnd, u32)>,
    std_centroid: Option<[i64; 2]>,
    blockage_counter: usize,
}

fn rect_valid(r: Rect) -> bool {
    r.lx < r.ux && r.ly < r.uy
}

fn rect_contains(outer: Rect, inner: Rect) -> bool {
    outer.lx <= inner.lx && outer.ly <= inner.ly && outer.ux >= inner.ux && outer.uy >= inner.uy
}

fn normalize(r: Rect) -> Rect {
    Rect {
        lx: r.lx.min(r.ux),
        ly: r.ly.min(r.uy),
        ux: r.lx.max(r.ux),
        uy: r.ly.max(r.uy),
    }
}

fn manhattan(a: [i64; 2], b: [i64; 2]) -> i64 {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs()
}

fn snap(value: i64, origin: i64, step: i64) -> i64 {
    if step <= 0 {
        return value;
    }
    let d = value - origin;
    origin + (d + step / 2).div_euclid(step) * step
}

/// Single-quote `s` for a POSIX shell when it contains anything but safe characters.
#[must_use]
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+".contains(&b))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

const fn orient_label(o: Orientation) -> &'static str {
    o.as_def_str()
}

impl FloorplanEditor {
    /// Build an editor over every macro / virtual macro of `scene`. `rows` and `site_name`
    /// come from the workspace design when available (row orientation is not part of the
    /// render scene); otherwise rows are rebuilt from the scene's row rectangles.
    #[must_use]
    pub fn from_scene(scene: &RoadScene, rows: Option<Vec<Row>>, site_name: Option<&str>) -> Self {
        let mut macros = Vec::new();
        for cell in &scene.cells {
            if macros.len() >= MAX_EDITABLE_MACROS {
                break;
            }
            if matches!(cell.role, CellRole::Macro | CellRole::VirtualMacro) {
                let state = MacroState {
                    x: cell.rect.lx,
                    y: cell.rect.ly,
                    orientation: cell.orientation,
                    fixed: cell.fixed,
                    halo: cell.halo.max(0),
                };
                macros.push(EditableMacro {
                    name: cell.name.clone(),
                    master: cell.master.clone(),
                    cell_index: cell.index,
                    width: cell.rect.ux - cell.rect.lx,
                    height: cell.rect.uy - cell.rect.ly,
                    is_virtual: cell.is_virtual_abstract || cell.role == CellRole::VirtualMacro,
                    pin_count: cell.pin_count,
                    state,
                    original: state,
                });
            }
        }
        let by_name = macros
            .iter()
            .enumerate()
            .map(|(i, m)| (m.name.clone(), i))
            .collect::<BTreeMap<_, _>>();
        let rows = rows.unwrap_or_else(|| {
            scene
                .rows
                .iter()
                .map(|r| Row {
                    x_start: r.lx,
                    x_end: r.ux,
                    y: r.ly,
                    orientation: Orientation::N,
                })
                .collect()
        });
        let mut flylines = Vec::new();
        for f in &scene.overlays.flylines {
            let a = by_name.get(&f.from_name).copied();
            let b = by_name.get(&f.to_name).copied();
            if a.is_none() && b.is_none() {
                continue;
            }
            let ea = a.map_or(FlyEnd::Point(f.from_dbu), FlyEnd::Macro);
            let eb = b.map_or(FlyEnd::Point(f.to_dbu), FlyEnd::Macro);
            flylines.push((ea, eb, f.bit_width.max(1)));
        }
        let (mut sx, mut sy, mut n) = (0i128, 0i128, 0i128);
        for c in &scene.cells {
            if matches!(
                c.role,
                CellRole::Logic
                    | CellRole::Sequential
                    | CellRole::ClockBuffer
                    | CellRole::ResizerEco
            ) {
                sx += i128::from(c.rect.lx + c.rect.ux) / 2;
                sy += i128::from(c.rect.ly + c.rect.uy) / 2;
                n += 1;
            }
        }
        let std_centroid = (n > 0).then(|| [(sx / n) as i64, (sy / n) as i64]);
        let blockages: Vec<BlockageRect> = scene
            .blockages
            .iter()
            .filter(|b| !b.is_halo)
            .take(MAX_BLOCKAGES)
            .cloned()
            .collect();
        Self {
            design_name: scene.design_name.clone(),
            base_revision: scene.revision.clone(),
            units_per_micron: scene.dbu_per_micron,
            die_area: scene.die_area,
            core_area: scene.core_area,
            site: Site {
                name: site_name.unwrap_or("rustroad_site").to_owned(),
                width: scene.site_width,
                height: scene.site_height,
            },
            rows,
            blockage_counter: blockages.len(),
            macros,
            blockages,
            pin_slots: Vec::new(),
            undo: VecDeque::new(),
            redo: Vec::new(),
            by_name,
            flylines,
            std_centroid,
        }
    }

    /// Macro index by instance name.
    #[must_use]
    pub fn macro_index(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// Macro by instance name.
    #[must_use]
    pub fn macro_by_name(&self, name: &str) -> Option<&EditableMacro> {
        self.macro_index(name).map(|i| &self.macros[i])
    }

    /// Undo depth.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// Redo depth.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    /// Applied ops, oldest first (at most [`UNDO_LIMIT`]).
    pub fn history(&self) -> impl Iterator<Item = &EditOp> {
        self.undo.iter()
    }

    /// Any macro / blockage / pin-slot change pending?
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.undo.is_empty() || self.macros.iter().any(EditableMacro::is_dirty)
    }

    /// Comparable snapshot of the editable state.
    #[must_use]
    pub fn snapshot(&self) -> EditorSnapshot {
        EditorSnapshot {
            macros: self.macros.iter().map(|m| m.state).collect(),
            blockages: self
                .blockages
                .iter()
                .map(|b| (b.label.clone(), b.rect, b.layer.clone()))
                .collect(),
            pin_slots: self.pin_slots.clone(),
        }
    }

    /// Snap a lower-left point to the placement site grid anchored at the core origin.
    #[must_use]
    pub fn snap_to_site(&self, x: i64, y: i64) -> (i64, i64) {
        (
            snap(x, self.core_area.lx, self.site.width),
            snap(y, self.core_area.ly, self.site.height),
        )
    }

    fn name_of(&self, index: usize) -> &str {
        self.macros.get(index).map_or("?", |m| m.name.as_str())
    }

    /// Check a candidate state of macro `index` against the workspace rules.
    ///
    /// # Errors
    /// `NEGATIVE_HALO`, `MACRO_OUTSIDE_CORE`, or `MACRO_HALO_OVERLAP` (fixed macros only, like
    /// `rustroad_core::fixed::validate`).
    pub fn check_macro_state(&self, index: usize, state: &MacroState) -> Result<(), String> {
        let m = self
            .macros
            .get(index)
            .ok_or_else(|| format!("MACRO_UNKNOWN: macro index {index}"))?;
        if state.halo < 0 {
            return Err(format!("NEGATIVE_HALO: {} halo {} < 0", m.name, state.halo));
        }
        let env = m.envelope(state);
        if !rect_contains(self.core_area, env) {
            return Err(format!(
                "MACRO_OUTSIDE_CORE: {} footprint+halo [{}, {}, {}, {}] leaves core [{}, {}, {}, {}]",
                m.name,
                env.lx,
                env.ly,
                env.ux,
                env.uy,
                self.core_area.lx,
                self.core_area.ly,
                self.core_area.ux,
                self.core_area.uy
            ));
        }
        if state.fixed {
            for (j, other) in self.macros.iter().enumerate() {
                if j == index || !other.state.fixed {
                    continue;
                }
                if rustroad_core::fixed::overlaps(env, other.envelope(&other.state)) {
                    return Err(format!(
                        "MACRO_HALO_OVERLAP: {} halo overlaps {}",
                        m.name, other.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// Snapped candidate state and its live validation for a drag preview of `name` to `(x, y)`.
    #[must_use]
    pub fn preview_move(
        &self,
        name: &str,
        x: i64,
        y: i64,
    ) -> Option<(MacroState, Result<(), String>)> {
        let i = self.macro_index(name)?;
        let (sx, sy) = self.snap_to_site(x, y);
        let state = MacroState {
            x: sx,
            y: sy,
            ..self.macros[i].state
        };
        Some((state, self.check_macro_state(i, &state)))
    }

    fn push(&mut self, op: EditOp) {
        self.apply(&op, true);
        self.undo.push_back(op);
        while self.undo.len() > UNDO_LIMIT {
            self.undo.pop_front();
        }
        self.redo.clear();
    }

    fn apply(&mut self, op: &EditOp, forward: bool) {
        match op {
            EditOp::Macro {
                index,
                before,
                after,
                ..
            } => {
                if let Some(m) = self.macros.get_mut(*index) {
                    m.state = if forward { *after } else { *before };
                }
            }
            EditOp::BlockageAdd { index, blockage } => {
                if forward {
                    let at = (*index).min(self.blockages.len());
                    self.blockages.insert(at, blockage.clone());
                } else if *index < self.blockages.len() {
                    self.blockages.remove(*index);
                }
            }
            EditOp::BlockageRemove { index, blockage } => {
                if forward {
                    if *index < self.blockages.len() {
                        self.blockages.remove(*index);
                    }
                } else {
                    let at = (*index).min(self.blockages.len());
                    self.blockages.insert(at, blockage.clone());
                }
            }
            EditOp::BlockageChange {
                index,
                before,
                after,
            } => {
                if let Some(b) = self.blockages.get_mut(*index) {
                    b.rect = if forward { *after } else { *before };
                }
            }
            EditOp::PinSlotAdd { index, slot } => {
                if forward {
                    let at = (*index).min(self.pin_slots.len());
                    self.pin_slots.insert(at, slot.clone());
                } else if *index < self.pin_slots.len() {
                    self.pin_slots.remove(*index);
                }
            }
            EditOp::PinSlotRemove { index, slot } => {
                if forward {
                    if *index < self.pin_slots.len() {
                        self.pin_slots.remove(*index);
                    }
                } else {
                    let at = (*index).min(self.pin_slots.len());
                    self.pin_slots.insert(at, slot.clone());
                }
            }
            EditOp::PinSlotChange {
                index,
                before,
                after,
            } => {
                if let Some(s) = self.pin_slots.get_mut(*index) {
                    *s = if forward {
                        after.clone()
                    } else {
                        before.clone()
                    };
                }
            }
        }
    }

    /// Undo the last op. Returns `false` when nothing is left to undo.
    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo.pop_back() else {
            return false;
        };
        self.apply(&op, false);
        self.redo.push(op);
        true
    }

    /// Redo the last undone op. Returns `false` when nothing is left to redo.
    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo.pop() else {
            return false;
        };
        self.apply(&op, true);
        self.undo.push_back(op);
        while self.undo.len() > UNDO_LIMIT {
            self.undo.pop_front();
        }
        true
    }

    fn set_macro_state(
        &mut self,
        name: &str,
        label: &'static str,
        f: impl FnOnce(&mut MacroState),
    ) -> Result<(), String> {
        let index = self
            .macro_index(name)
            .ok_or_else(|| format!("MACRO_UNKNOWN: {name}"))?;
        let before = self.macros[index].state;
        let mut after = before;
        f(&mut after);
        if after == before {
            return Ok(());
        }
        self.check_macro_state(index, &after)?;
        self.push(EditOp::Macro {
            index,
            before,
            after,
            label,
        });
        Ok(())
    }

    /// Move macro `name` so its lower-left corner is at `(x, y)`, snapped to the site grid.
    ///
    /// # Errors
    /// Unknown macro or a validation failure (see [`Self::check_macro_state`]).
    pub fn move_macro(&mut self, name: &str, x: i64, y: i64) -> Result<(), String> {
        let (sx, sy) = self.snap_to_site(x, y);
        self.set_macro_state(name, "move", |s| {
            s.x = sx;
            s.y = sy;
        })
    }

    /// Move macro `name` by `(dx, dy)` DBU (snapped).
    ///
    /// # Errors
    /// As [`Self::move_macro`].
    pub fn move_macro_by(&mut self, name: &str, dx: i64, dy: i64) -> Result<(), String> {
        let m = self
            .macro_by_name(name)
            .ok_or_else(|| format!("MACRO_UNKNOWN: {name}"))?;
        let (x, y) = (m.state.x + dx, m.state.y + dy);
        self.move_macro(name, x, y)
    }

    /// Set the orientation of macro `name`.
    ///
    /// # Errors
    /// Unknown macro or validation failure.
    pub fn set_orientation(&mut self, name: &str, orientation: Orientation) -> Result<(), String> {
        self.set_macro_state(name, "orient", |s| s.orientation = orientation)
    }

    /// Flip macro `name` vertically, preserving its horizontal reflection.
    ///
    /// # Errors
    /// Unknown macro or validation failure.
    pub fn flip_macro(&mut self, name: &str) -> Result<(), String> {
        self.set_macro_state(name, "flip", |s| {
            s.orientation = match s.orientation {
                Orientation::N => Orientation::FS,
                Orientation::FS => Orientation::N,
                Orientation::FN => Orientation::S,
                Orientation::S => Orientation::FN,
            };
        })
    }

    /// Set the FIXED lock of macro `name`.
    ///
    /// # Errors
    /// Unknown macro, or locking a macro whose halo overlaps another fixed macro.
    pub fn set_fixed(&mut self, name: &str, fixed: bool) -> Result<(), String> {
        self.set_macro_state(name, "lock", |s| s.fixed = fixed)
    }

    /// Toggle the FIXED lock of macro `name`.
    ///
    /// # Errors
    /// As [`Self::set_fixed`].
    pub fn toggle_fixed(&mut self, name: &str) -> Result<(), String> {
        let fixed = self
            .macro_by_name(name)
            .ok_or_else(|| format!("MACRO_UNKNOWN: {name}"))?
            .state
            .fixed;
        self.set_fixed(name, !fixed)
    }

    /// Set the keep-out halo of macro `name` (DBU).
    ///
    /// # Errors
    /// Unknown macro, negative halo, or a halo that leaves the core / overlaps another macro.
    pub fn set_halo(&mut self, name: &str, halo: i64) -> Result<(), String> {
        self.set_macro_state(name, "halo", |s| s.halo = halo)
    }

    fn check_blockage_rect(&self, rect: Rect) -> Result<Rect, String> {
        let rect = normalize(rect);
        if !rect_valid(rect) {
            return Err("BLOCKAGE_EMPTY: blockage must have positive width and height".into());
        }
        if !rect_contains(self.die_area, rect) {
            return Err(format!(
                "BLOCKAGE_OUTSIDE_DIE: [{}, {}, {}, {}] leaves the die",
                rect.lx, rect.ly, rect.ux, rect.uy
            ));
        }
        Ok(rect)
    }

    /// Add a placement (`layer == None`) or routing blockage. Returns its index.
    ///
    /// # Errors
    /// Empty rectangle, outside the die, or more than [`MAX_BLOCKAGES`].
    pub fn add_blockage(&mut self, rect: Rect, layer: Option<String>) -> Result<usize, String> {
        if self.blockages.len() >= MAX_BLOCKAGES {
            return Err(format!(
                "BUDGET_EXCEEDED: at most {MAX_BLOCKAGES} blockages"
            ));
        }
        let rect = self.check_blockage_rect(rect)?;
        self.blockage_counter += 1;
        let prefix = if layer.is_some() { "RBLK" } else { "PBLK" };
        let blockage = BlockageRect {
            label: format!("{prefix}_{}", self.blockage_counter),
            rect,
            layer: layer.filter(|l| !l.trim().is_empty()),
            is_halo: false,
        };
        let index = self.blockages.len();
        self.push(EditOp::BlockageAdd { index, blockage });
        Ok(index)
    }

    /// Replace blockage `index`'s rectangle (move / resize).
    ///
    /// # Errors
    /// Unknown index, empty or out-of-die rectangle.
    pub fn resize_blockage(&mut self, index: usize, rect: Rect) -> Result<(), String> {
        let before = self
            .blockages
            .get(index)
            .ok_or_else(|| format!("BLOCKAGE_UNKNOWN: {index}"))?
            .rect;
        let after = self.check_blockage_rect(rect)?;
        if after != before {
            self.push(EditOp::BlockageChange {
                index,
                before,
                after,
            });
        }
        Ok(())
    }

    /// Move blockage `index` by `(dx, dy)` DBU.
    ///
    /// # Errors
    /// Unknown index or a move that leaves the die.
    pub fn move_blockage(&mut self, index: usize, dx: i64, dy: i64) -> Result<(), String> {
        let r = self
            .blockages
            .get(index)
            .ok_or_else(|| format!("BLOCKAGE_UNKNOWN: {index}"))?
            .rect;
        self.resize_blockage(
            index,
            Rect {
                lx: r.lx + dx,
                ly: r.ly + dy,
                ux: r.ux + dx,
                uy: r.uy + dy,
            },
        )
    }

    /// Delete blockage `index`.
    ///
    /// # Errors
    /// Unknown index.
    pub fn delete_blockage(&mut self, index: usize) -> Result<(), String> {
        let blockage = self
            .blockages
            .get(index)
            .cloned()
            .ok_or_else(|| format!("BLOCKAGE_UNKNOWN: {index}"))?;
        self.push(EditOp::BlockageRemove { index, blockage });
        Ok(())
    }

    /// Length (DBU) of `edge` of macro `name`.
    #[must_use]
    pub fn edge_length(&self, name: &str, edge: PinEdge) -> Option<i64> {
        let m = self.macro_by_name(name)?;
        Some(match edge {
            PinEdge::North | PinEdge::South => m.width,
            PinEdge::East | PinEdge::West => m.height,
        })
    }

    fn check_slot(&self, slot: &PinSlotConstraint) -> Result<(), String> {
        if !rustroad_core::valid_object_name(&slot.pin) {
            return Err(format!("PIN_SLOT_INVALID: invalid pin name `{}`", slot.pin));
        }
        let len = self
            .edge_length(&slot.macro_name, slot.edge)
            .ok_or_else(|| format!("PIN_SLOT_INVALID: unknown macro `{}`", slot.macro_name))?;
        if slot.start_dbu < 0 || slot.start_dbu >= slot.end_dbu || slot.end_dbu > len {
            return Err(format!(
                "PIN_SLOT_INVALID: {}/{} slot [{}, {}) must lie within the {} edge [0, {len}]",
                slot.macro_name,
                slot.pin,
                slot.start_dbu,
                slot.end_dbu,
                slot.edge.label()
            ));
        }
        Ok(())
    }

    /// Add a pin slot constraint. Returns its index.
    ///
    /// # Errors
    /// Unknown macro, invalid pin name, or a slot outside the edge.
    pub fn add_pin_slot(&mut self, slot: PinSlotConstraint) -> Result<usize, String> {
        if self.pin_slots.len() >= MAX_PIN_SLOTS {
            return Err(format!(
                "BUDGET_EXCEEDED: at most {MAX_PIN_SLOTS} pin slots"
            ));
        }
        self.check_slot(&slot)?;
        let index = self.pin_slots.len();
        self.push(EditOp::PinSlotAdd { index, slot });
        Ok(index)
    }

    /// Replace pin slot `index`.
    ///
    /// # Errors
    /// Unknown index or invalid slot.
    pub fn edit_pin_slot(&mut self, index: usize, slot: PinSlotConstraint) -> Result<(), String> {
        let before = self
            .pin_slots
            .get(index)
            .cloned()
            .ok_or_else(|| format!("PIN_SLOT_UNKNOWN: {index}"))?;
        self.check_slot(&slot)?;
        if before != slot {
            self.push(EditOp::PinSlotChange {
                index,
                before,
                after: slot,
            });
        }
        Ok(())
    }

    /// Delete pin slot `index`.
    ///
    /// # Errors
    /// Unknown index.
    pub fn delete_pin_slot(&mut self, index: usize) -> Result<(), String> {
        let slot = self
            .pin_slots
            .get(index)
            .cloned()
            .ok_or_else(|| format!("PIN_SLOT_UNKNOWN: {index}"))?;
        self.push(EditOp::PinSlotRemove { index, slot });
        Ok(())
    }

    /// Absolute DBU segment of a pin slot on its macro's current footprint.
    #[must_use]
    pub fn slot_segment(&self, slot: &PinSlotConstraint) -> Option<Rect> {
        let m = self.macro_by_name(&slot.macro_name)?;
        let r = m.rect();
        Some(match slot.edge {
            PinEdge::North => Rect {
                lx: r.lx + slot.start_dbu,
                ly: r.uy,
                ux: r.lx + slot.end_dbu,
                uy: r.uy,
            },
            PinEdge::South => Rect {
                lx: r.lx + slot.start_dbu,
                ly: r.ly,
                ux: r.lx + slot.end_dbu,
                uy: r.ly,
            },
            PinEdge::East => Rect {
                lx: r.ux,
                ly: r.ly + slot.start_dbu,
                ux: r.ux,
                uy: r.ly + slot.end_dbu,
            },
            PinEdge::West => Rect {
                lx: r.lx,
                ly: r.ly + slot.start_dbu,
                ux: r.lx,
                uy: r.ly + slot.end_dbu,
            },
        })
    }

    fn fly_point(&self, end: FlyEnd, original: bool) -> [i64; 2] {
        match end {
            FlyEnd::Macro(i) => {
                let m = &self.macros[i];
                m.center(if original { &m.original } else { &m.state })
            }
            FlyEnd::Point(p) => p,
        }
    }

    /// Approximate HPWL change (DBU) of the edited macros: macro-to-macro / macro-to-pin
    /// flylines weighted by bit width when present, otherwise each moved macro's pin-count
    /// weighted Manhattan distance to the standard-cell centroid.
    #[must_use]
    pub fn hpwl_delta_dbu(&self) -> i64 {
        let mut delta = 0i64;
        let mut covered = vec![false; self.macros.len()];
        for &(a, b, bits) in &self.flylines {
            let moved = |e: FlyEnd| matches!(e, FlyEnd::Macro(i) if self.macros[i].is_dirty());
            for e in [a, b] {
                if let FlyEnd::Macro(i) = e {
                    covered[i] = true;
                }
            }
            if !(moved(a) || moved(b)) {
                continue;
            }
            let now = manhattan(self.fly_point(a, false), self.fly_point(b, false));
            let was = manhattan(self.fly_point(a, true), self.fly_point(b, true));
            delta = delta.saturating_add((now - was).saturating_mul(i64::from(bits)));
        }
        if let Some(c) = self.std_centroid {
            for (i, m) in self.macros.iter().enumerate() {
                if covered[i] || !m.is_dirty() {
                    continue;
                }
                let w = i64::from(m.pin_count.max(1));
                let now = manhattan(m.center(&m.state), c);
                let was = manhattan(m.center(&m.original), c);
                delta = delta.saturating_add((now - was).saturating_mul(w));
            }
        }
        delta
    }

    /// Full live validation of the edit session.
    #[must_use]
    pub fn validate(&self) -> ValidationReport {
        let mut issues = Vec::new();
        let mut push = |severity, code, subject: &str, message: String| {
            issues.push(ValidationIssue {
                severity,
                code,
                subject: subject.to_owned(),
                message,
            });
        };
        for (i, m) in self.macros.iter().enumerate() {
            let s = &m.state;
            if s.halo < 0 {
                push(
                    IssueSeverity::Error,
                    "NEGATIVE_HALO",
                    &m.name,
                    format!("{} halo {} < 0", m.name, s.halo),
                );
            }
            let env = m.envelope(s);
            if (s.fixed || m.is_dirty()) && !rect_contains(self.core_area, env) {
                push(
                    IssueSeverity::Error,
                    "MACRO_OUTSIDE_CORE",
                    &m.name,
                    format!("{} footprint + halo leaves the core area", m.name),
                );
            }
            if s.fixed {
                for other in self.macros[..i].iter().filter(|o| o.state.fixed) {
                    if rustroad_core::fixed::overlaps(env, other.envelope(&other.state)) {
                        push(
                            IssueSeverity::Error,
                            "MACRO_HALO_OVERLAP",
                            &m.name,
                            format!("{} halo overlaps {}", m.name, other.name),
                        );
                    }
                }
            }
            if m.is_dirty()
                && ((s.x - self.core_area.lx) % self.site.width.max(1) != 0
                    || (s.y - self.core_area.ly) % self.site.height.max(1) != 0)
            {
                push(
                    IssueSeverity::Warning,
                    "MACRO_OFF_SITE",
                    &m.name,
                    format!(
                        "{} origin ({}, {}) is not on the {}x{} site grid",
                        m.name, s.x, s.y, self.site.width, self.site.height
                    ),
                );
            }
        }
        for b in &self.blockages {
            if !rect_valid(b.rect) {
                push(
                    IssueSeverity::Error,
                    "BLOCKAGE_EMPTY",
                    &b.label,
                    format!("{} is empty", b.label),
                );
            } else if !rect_contains(self.die_area, b.rect) {
                push(
                    IssueSeverity::Error,
                    "BLOCKAGE_OUTSIDE_DIE",
                    &b.label,
                    format!("{} leaves the die", b.label),
                );
            }
        }
        let mut by_edge: BTreeMap<(&str, PinEdge), Vec<&PinSlotConstraint>> = BTreeMap::new();
        for slot in &self.pin_slots {
            let subject = format!("{}/{}", slot.macro_name, slot.pin);
            if let Err(e) = self.check_slot(slot) {
                push(IssueSeverity::Error, "PIN_SLOT_INVALID", &subject, e);
            }
            by_edge
                .entry((slot.macro_name.as_str(), slot.edge))
                .or_default()
                .push(slot);
        }
        for ((name, edge), slots) in &by_edge {
            for (i, a) in slots.iter().enumerate() {
                for b in &slots[..i] {
                    if a.start_dbu < b.end_dbu && b.start_dbu < a.end_dbu {
                        push(
                            IssueSeverity::Warning,
                            "PIN_SLOT_OVERLAP",
                            &format!("{name}/{}", a.pin),
                            format!(
                                "{name} {} slots of {} and {} overlap",
                                edge.label(),
                                a.pin,
                                b.pin
                            ),
                        );
                    }
                }
            }
        }
        issues.sort_by_key(|i| i.severity != IssueSeverity::Error);
        ValidationReport {
            issues,
            hpwl_delta_dbu: self.hpwl_delta_dbu(),
            dirty_macros: self.macros.iter().filter(|m| m.is_dirty()).count(),
        }
    }

    /// The edited floorplan as a `rustroad_workspace::pdk::Floorplan` (every FIXED macro goes
    /// to `macro_placements`).
    #[must_use]
    pub fn to_floorplan(&self) -> rustroad_workspace::pdk::Floorplan {
        let macro_placements = self
            .macros
            .iter()
            .filter(|m| m.state.fixed)
            .map(|m| {
                (
                    m.name.clone(),
                    FixedPlacement {
                        x: m.state.x,
                        y: m.state.y,
                        orientation: m.state.orientation,
                        halo: m.state.halo,
                    },
                )
            })
            .collect();
        rustroad_workspace::pdk::Floorplan {
            name: self.design_name.clone(),
            units_per_micron: self.units_per_micron,
            die_area: self.die_area,
            core_area: self.core_area,
            site: self.site.clone(),
            rows: self.rows.clone(),
            macro_placements,
            pin_buses: BTreeMap::new(),
            net_classes: BTreeMap::new(),
            cut_rows: Vec::new(),
            macro_ring_halos: Vec::new(),
        }
    }

    /// Pretty JSON of [`Self::to_floorplan`] (round-trips into `Floorplan`).
    ///
    /// # Errors
    /// `FLOORPLAN_INVALID` when live validation has errors, or a serialization error.
    pub fn export_floorplan_json(&self) -> Result<String, String> {
        let report = self.validate();
        if report.has_errors() {
            return Err(format!(
                "FLOORPLAN_INVALID: {} validation error(s): {}",
                report.error_count(),
                report
                    .issues
                    .iter()
                    .filter(|i| i.severity == IssueSeverity::Error)
                    .map(|i| i.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        let mut json =
            serde_json::to_string_pretty(&self.to_floorplan()).map_err(|e| e.to_string())?;
        json.push('\n');
        Ok(json)
    }

    /// `rustroad.pin-constraints.v1` JSON of every pin slot (with absolute DBU segments).
    ///
    /// # Errors
    /// `PIN_SLOT_INVALID` when a slot fails validation, or a serialization error.
    pub fn export_pin_constraints_json(&self) -> Result<String, String> {
        let mut slots = Vec::with_capacity(self.pin_slots.len());
        for slot in &self.pin_slots {
            self.check_slot(slot)?;
            let m = self
                .macro_by_name(&slot.macro_name)
                .ok_or_else(|| format!("PIN_SLOT_INVALID: unknown macro {}", slot.macro_name))?;
            let seg = self.slot_segment(slot);
            slots.push(serde_json::json!({
                "macro": slot.macro_name,
                "master": m.master,
                "virtual": m.is_virtual,
                "pin": slot.pin,
                "net": slot.net,
                "edge": slot.edge,
                "start_dbu": slot.start_dbu,
                "end_dbu": slot.end_dbu,
                "is_analog": slot.is_analog,
                "segment_dbu": seg.map(|r| [r.lx, r.ly, r.ux, r.uy]),
            }));
        }
        let doc = serde_json::json!({
            "schema": "rustroad.pin-constraints.v1",
            "design": self.design_name,
            "base_revision": self.base_revision,
            "units_per_micron": self.units_per_micron,
            "slots": slots,
        });
        let mut json = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        json.push('\n');
        Ok(json)
    }

    /// `rustroad.blockages.v1` JSON of every placement / routing blockage.
    ///
    /// # Errors
    /// Serialization error.
    pub fn export_blockages_json(&self) -> Result<String, String> {
        let items: Vec<_> = self
            .blockages
            .iter()
            .map(|b| {
                serde_json::json!({
                    "label": b.label,
                    "kind": if b.layer.is_some() { "routing" } else { "placement" },
                    "layer": b.layer,
                    "rect_dbu": [b.rect.lx, b.rect.ly, b.rect.ux, b.rect.uy],
                })
            })
            .collect();
        let doc = serde_json::json!({
            "schema": "rustroad.blockages.v1",
            "design": self.design_name,
            "base_revision": self.base_revision,
            "units_per_micron": self.units_per_micron,
            "blockages": items,
        });
        let mut json = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        json.push('\n');
        Ok(json)
    }

    fn describe_op(&self, op: &EditOp) -> String {
        match op {
            EditOp::Macro {
                index,
                before,
                after,
                label,
            } => format!(
                "{label} {}: ({}, {}) {} {} halo {} -> ({}, {}) {} {} halo {}",
                self.name_of(*index),
                before.x,
                before.y,
                orient_label(before.orientation),
                if before.fixed { "FIXED" } else { "PLACED" },
                before.halo,
                after.x,
                after.y,
                orient_label(after.orientation),
                if after.fixed { "FIXED" } else { "PLACED" },
                after.halo
            ),
            EditOp::BlockageAdd { blockage, .. } => format!(
                "add blockage {} [{}, {}, {}, {}]{}",
                blockage.label,
                blockage.rect.lx,
                blockage.rect.ly,
                blockage.rect.ux,
                blockage.rect.uy,
                blockage
                    .layer
                    .as_deref()
                    .map_or_else(String::new, |l| format!(" layer {l}"))
            ),
            EditOp::BlockageRemove { blockage, .. } => {
                format!("delete blockage {}", blockage.label)
            }
            EditOp::BlockageChange { index, after, .. } => format!(
                "reshape blockage #{index} -> [{}, {}, {}, {}]",
                after.lx, after.ly, after.ux, after.uy
            ),
            EditOp::PinSlotAdd { slot, .. } | EditOp::PinSlotChange { after: slot, .. } => format!(
                "pin slot {}/{} {} [{}, {}){}",
                slot.macro_name,
                slot.pin,
                slot.edge.label(),
                slot.start_dbu,
                slot.end_dbu,
                if slot.is_analog { " analog" } else { "" }
            ),
            EditOp::PinSlotRemove { slot, .. } => {
                format!("delete pin slot {}/{}", slot.macro_name, slot.pin)
            }
        }
    }

    /// Exact equivalent `rustroad ...` command sequence of this edit session (GUI == CLI).
    ///
    /// The in-place GUI commit is `rustroad_workspace::commit_fixed_placements --base-rev`; the
    /// file-based CLI equivalent re-imports the exported `floorplan.json` (identical
    /// `macro_placements`) and re-places. `<TECH_LEF>` / `<CELL_LEF>` / `<NETLIST>` are the
    /// original import inputs.
    #[must_use]
    pub fn cli_replay_commands(&self, workspace_path: &Path) -> Vec<String> {
        let ws = shell_quote(&workspace_path.display().to_string());
        let eco_ws = shell_quote(&format!("{}-eco", workspace_path.display()));
        let base = shell_quote(&self.base_revision);
        let next_rev = self
            .base_revision
            .strip_prefix("rev")
            .and_then(|n| n.parse::<u64>().ok())
            .map_or_else(|| "<NEXT_REV>".to_owned(), |n| format!("rev{}", n + 1));
        let mut out = Vec::new();
        out.push(format!(
            "# RustROAD floorplan ECO replay: {} op(s) on {} (base {})",
            self.undo.len(),
            self.design_name,
            self.base_revision
        ));
        for (i, op) in self.undo.iter().enumerate() {
            out.push(format!("#   op {}: {}", i + 1, self.describe_op(op)));
        }
        let fixed = self.macros.iter().filter(|m| m.state.fixed).count();
        out.push(format!(
            "# 1) inspect the base revision (must still be HEAD for --base-rev {base})"
        ));
        out.push(format!("rustroad -w {ws} --format json inspect"));
        out.push(format!(
            "# 2) GUI \"Commit to Workspace\" == commit_fixed_placements(--base-rev {base}) -> {next_rev}; re-place it:"
        ));
        out.push(format!("rustroad -w {ws} place --base-rev {next_rev}"));
        out.push(format!(
            "# 3) file-based equivalent: floorplan.json (ECO > Export floorplan.json, {fixed} FIXED macro(s)) re-imported into a fresh workspace"
        ));
        out.push(format!(
            "rustroad -w {eco_ws} import-pdk --base-rev rev0 --tech-lef <TECH_LEF> --cell-lef <CELL_LEF> --netlist <NETLIST> --floorplan floorplan.json"
        ));
        out.push(format!("rustroad -w {eco_ws} place --base-rev rev2"));
        out.push(format!(
            "rustroad -w {ws} render --rev {next_rev} --diff-rev {base} --overlay delta --out floorplan_eco.png"
        ));
        if !self.pin_slots.is_empty() {
            let mut masters: Vec<&str> = self
                .pin_slots
                .iter()
                .filter_map(|s| self.macro_by_name(&s.macro_name).map(|m| m.master.as_str()))
                .collect();
            masters.sort_unstable();
            masters.dedup();
            out.push(format!(
                "# 4) virtual-macro pin planning ({} slot(s), constraints in pin_constraints.json)",
                self.pin_slots.len()
            ));
            for master in masters {
                let mut line = String::new();
                let _ = write!(
                    line,
                    "rustroad pin-plan --def <PLACED_DEF> --lef <TECH_LEF> --master {} --manifest <{}.abstract.json> --out-abstract {}.planned.json",
                    shell_quote(master),
                    master,
                    shell_quote(master)
                );
                out.push(line);
            }
        }
        if !self.blockages.is_empty() {
            out.push(format!(
                "# blockages: {} (ECO > Export blockages.json, rustroad.blockages.v1)",
                self.blockages.len()
            ));
        }
        out
    }

    /// Updates for `commit_fixed_placements`: every edited macro, FIXED -> `Some`, else `None`.
    #[must_use]
    pub fn pending_updates(&self) -> BTreeMap<String, Option<FixedPlacement>> {
        self.macros
            .iter()
            .filter(|m| m.is_dirty())
            .map(|m| {
                (
                    m.name.clone(),
                    m.state.fixed.then_some(FixedPlacement {
                        x: m.state.x,
                        y: m.state.y,
                        orientation: m.state.orientation,
                        halo: m.state.halo,
                    }),
                )
            })
            .collect()
    }

    /// Publish the edited fixed placements into workspace `ws` under `--base-rev base_rev`.
    ///
    /// On success the edited state becomes the new baseline and `base_revision` advances.
    ///
    /// # Errors
    /// `NO_CHANGES`, `FLOORPLAN_INVALID`, or the workspace error text (`REVISION_CONFLICT:
    /// expected revN, workspace HEAD is revM` when the base is stale).
    pub fn commit_to_workspace(
        &mut self,
        ws: &Path,
        base_rev: &str,
        limits: &Limits,
    ) -> Result<rustroad_workspace::Summary, String> {
        let updates = self.pending_updates();
        if updates.is_empty() {
            return Err("NO_CHANGES: no macro edits to commit".into());
        }
        let report = self.validate();
        if report.has_errors() {
            return Err(format!(
                "FLOORPLAN_INVALID: {} validation error(s)",
                report.error_count()
            ));
        }
        let summary = rustroad_workspace::commit_fixed_placements(ws, base_rev, &updates, limits)
            .map_err(|e| e.to_string())?;
        for m in &mut self.macros {
            m.original = m.state;
        }
        self.base_revision.clone_from(&summary.revision);
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_rounds_to_nearest_site() {
        assert_eq!(snap(149, 100, 100), 100);
        assert_eq!(snap(150, 100, 100), 200);
        assert_eq!(snap(51, 100, 100), 100);
        assert_eq!(snap(-60, 0, 100), -100);
    }

    #[test]
    fn shell_quote_quotes_only_when_needed() {
        assert_eq!(shell_quote("ws/a-b_1"), "ws/a-b_1");
        assert_eq!(shell_quote("my ws"), "'my ws'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
