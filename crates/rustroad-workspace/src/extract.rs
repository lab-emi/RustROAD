// SPDX-License-Identifier: Apache-2.0
//! Read-only native RC extraction of a routed revision to detailed SPEF.
//!
//! The workspace is opened under its shared lock and never written. The SPEF
//! is written atomically next to `--out` (temporary file, fsync, rename) and is
//! refused inside the workspace directory. Model: docs/extraction.md.
use crate::pdk::read_input;
use crate::routing::{ObstacleOwner, build_compact_input_with_owners};
use crate::{Error, Result};
use rustroad_core::connectivity::{Direction, PinOwner};
use rustroad_core::extract::{
    self, ExtractLimits, ExtractStats, PassiveOwner, PassiveShape, RcContext, RcLayer, RcNode,
    RcTech, RouteCalibration,
};
use rustroad_core::{Limits, Rect};
use rustroad_formats::spef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

pub const RC_PROFILE_SCHEMA: &str = "rustroad.rc-profile.v1";
const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_MAX_SPEF_BYTES: u64 = 32 * 1024 * 1024;
const HARD_MAX_SPEF_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUnits {
    pub length: String,
    pub capacitance: String,
    pub resistance: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSource {
    pub role: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileContext {
    pub over: u32,
    pub under: Option<u32>,
    pub rows: Vec<[f64; 3]>,
}
/// Area capacitance of a layer's face over metal of a lower layer where that
/// metal is not a calibration plate (stacked, offset or barely wider metal).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileOverlap {
    /// Calibration metal index of the lower layer.
    pub over: u32,
    pub pf_per_um2: f64,
    pub magic_nominal_af_per_um2: f64,
    pub table_corner_ratio: f64,
    pub table_corner_ratio_source: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileLayer {
    pub name: String,
    pub rules_metal: u32,
    pub width_um: f64,
    pub sheet_resistance_ohm_per_square: f64,
    pub contexts: Vec<ProfileContext>,
    /// Face-to-substrate area capacitance (absent in older profiles: the
    /// overlap-area term is then off and reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area_cap_pf_per_um2: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap_area: Vec<ProfileOverlap>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileCut {
    pub name: String,
    pub lower: String,
    pub upper: String,
    pub resistance_ohm_per_cut: f64,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lef_resistance_ohm_nominal: Option<f64>,
}
/// `rustroad.rc-profile.v1`, produced by scripts/build_rc_profile.py.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcProfile {
    pub schema: String,
    pub pdk: String,
    pub library: String,
    pub corner: String,
    pub pdk_version: String,
    pub technology_lef_sha256: String,
    pub units: ProfileUnits,
    pub magic_variant: String,
    pub lef_parasitics: String,
    pub sources: Vec<ProfileSource>,
    pub model: serde_json::Value,
    pub layers: Vec<ProfileLayer>,
    pub cuts: Vec<ProfileCut>,
    pub cross_checks: serde_json::Value,
    pub diagnostics: Vec<String>,
    pub generator: String,
}

impl RcProfile {
    /// Match the routed conductor and resistance model to the pinned deck.
    pub fn calibration(&self) -> RouteCalibration {
        RouteCalibration::for_profile(
            &self.pdk,
            &self.corner,
            self.sources
                .iter()
                .find(|s| s.role == "capacitance_calibration_table")
                .map(|s| s.sha256.as_str()),
        )
    }
}

#[derive(Clone, Debug)]
pub struct ExtractRequest {
    pub profile: PathBuf,
    pub fills: Option<PathBuf>,
    pub corner: String,
    pub out: PathBuf,
    pub max_spef_bytes: u64,
    pub limits: ExtractLimits,
}

#[derive(Debug, Serialize)]
pub struct ArtifactPin {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}
#[derive(Debug, Serialize)]
pub struct ExtractScope {
    pub corner: String,
    pub pdk: String,
    pub wire_model: &'static str,
    pub coupling: &'static str,
    pub coupling_reason: &'static str,
    pub supply_nets: &'static str,
    pub pin_capacitance: &'static str,
    pub via_capacitance: &'static str,
    pub wire_ends: &'static str,
    pub metal_union: &'static str,
    pub diagonal_coupling: &'static str,
    pub passive_conductors: &'static str,
    pub crossings: &'static str,
    pub parallel_overlap: &'static str,
    pub cell_internal_metal: &'static str,
    /// Hard-macro OBS shapes are abstract routing keepouts, not conductor polygons.
    pub macro_obstructions: &'static str,
    pub routing_patches: &'static str,
    pub max_segment_length_dbu: i64,
    /// Candidate shapes per wire run and the upfront scratch estimate of
    /// the per-run candidate buffers (bytes).
    pub max_candidates_per_run: usize,
    pub candidate_scratch_bytes: usize,
    pub drc_status: &'static str,
    pub lvs_status: &'static str,
}
#[derive(Debug, Serialize)]
pub struct ExtractReport {
    pub status: &'static str,
    pub schema: &'static str,
    pub workspace_revision: String,
    pub design: String,
    pub output: ArtifactPin,
    pub rc_profile: ArtifactPin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fills: Option<ArtifactPin>,
    pub fill_rectangles: usize,
    pub scope: ExtractScope,
    pub stats: ExtractStats,
    /// Sum of signal SPEF D_NET totals divided by routed centerline length.
    /// No average exists for a via-only design.
    pub avg_signal_cap_ff_per_um: Option<f64>,
    pub routed_nets: usize,
    pub unannotated_signal_nets: Vec<String>,
    /// Declared signal nets with no connection at all (nothing to extract).
    pub pinless_signal_nets: Vec<String>,
    /// Signal nets with exactly one pin (unused input port, unloaded output
    /// pin): not routed, no wire to extract, no D_NET.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub single_pin_signal_nets: Vec<String>,
    pub diagnostics: Vec<String>,
}

fn fail(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}

fn signal_capacitance(
    pdk: &str,
    stats: &ExtractStats,
    dbu_per_um: f64,
    routed_nets: usize,
) -> Result<Option<f64>> {
    if stats.wire_length_dbu == 0 {
        return Ok(None);
    }
    let length_um = stats.wire_length_dbu as f64 / dbu_per_um;
    // The extractor counts each cross-net capacitor once. SPEF charges it
    // to both endpoints, including when a small coupling is grounded.
    let avg = (stats.ground_pf + 2.0 * stats.coupling_pf) * 1000.0 / length_um;
    if RouteCalibration::is_ihp(pdk) && length_um >= 100.0 {
        // Sparse routes can have long isolated sections with little coupling.
        // Require the coupled-wire floor only when both size thresholds hold.
        let floor = if routed_nets >= 256 && length_um >= 10_000.0 {
            0.14
        } else {
            0.08
        };
        if !(floor..=0.22).contains(&avg) {
            return Err(Error::Input {
                code: "IHP_SIGNAL_CAP_OUT_OF_RANGE",
                message: format!(
                    "{avg:.6} fF/um over {length_um:.3} um on {routed_nets} routed signal nets, expected {floor:.2}..=0.22 fF/um (check IHP_rcx_patterns.rules)"
                ),
            });
        }
    }
    Ok(Some(avg))
}

/// The parts of a snapshot an extraction reads once its input is built,
/// with the workspace lock held until they are dropped.
struct Retained {
    _lock: File,
    revision: String,
    design_name: String,
    cells: Vec<rustroad_core::Cell>,
    model: rustroad_core::connectivity::ConnectedDesign,
    routes: rustroad_core::routing::Routes,
}
impl Retained {
    /// Moves the design's name and cells, the connectivity and the routes
    /// out of `snapshot`; the rest (the parsed metadata and the mapped
    /// tables) is returned to be released.
    fn split(snapshot: crate::Snapshot) -> Result<(Self, Box<dyn Send>)> {
        let crate::Snapshot {
            _lock,
            mut metadata,
            map,
            _connections,
            _layout,
            _routing,
            ..
        } = snapshot;
        let physical = metadata
            .physical
            .as_mut()
            .ok_or_else(|| fail("NO_PHYSICAL: import a PDK design first"))?;
        let empty = rustroad_core::connectivity::ConnectedDesign {
            layers: Vec::new(),
            masters: Vec::new(),
            instance_masters: Vec::new(),
            ports: Vec::new(),
            nets: Vec::new(),
            pins: Vec::new(),
        };
        let model = std::mem::replace(&mut physical.connectivity, empty);
        let routing = physical
            .routing
            .as_mut()
            .ok_or_else(|| fail("NO_ROUTING: route before extraction"))?;
        let routes = std::mem::replace(
            &mut routing.routes,
            rustroad_core::routing::Routes {
                wires: Vec::new(),
                vias: Vec::new(),
                access: Vec::new(),
                patches: Vec::new(),
                nets: Vec::new(),
                stats: Default::default(),
            },
        );
        let retained = Self {
            _lock,
            revision: metadata.revision.clone(),
            design_name: std::mem::take(&mut metadata.design.name),
            cells: std::mem::take(&mut metadata.design.cells),
            model,
            routes,
        };
        Ok((
            retained,
            Box::new((metadata, map, _connections, _layout, _routing)),
        ))
    }
}

/// Private wall-clock and resident-memory marks of the command's phases,
/// one JSON line on stderr when `RUSTROAD_EXTRACT_PROFILE` is set (like the
/// core's phase profile); never changes results.
struct Timeline {
    start: Option<std::time::Instant>,
    marks: Vec<(&'static str, u128, Option<u64>)>,
}
impl Timeline {
    fn new() -> Self {
        Self {
            start: std::env::var_os("RUSTROAD_EXTRACT_PROFILE")
                .is_some()
                .then(std::time::Instant::now),
            marks: Vec::new(),
        }
    }
    fn mark(&mut self, what: &'static str) {
        if let Some(start) = self.start {
            let rss = rustroad_core::memory::rss_bytes();
            self.marks.push((what, start.elapsed().as_nanos(), rss));
        }
    }
    fn report(&self) {
        if self.start.is_some() {
            let marks: Vec<_> = self
                .marks
                .iter()
                .map(|(what, ns, rss)| serde_json::json!({"phase": what, "end_ns": ns, "rss_bytes": rss}))
                .collect();
            eprintln!(
                "{}",
                serde_json::json!({
                    "schema": "rustroad.extract-command-profile.v1",
                    "marks": marks,
                    "peak_rss_bytes": rustroad_core::memory::peak_rss_bytes(),
                })
            );
        }
    }
}

/// Two incidence ids per coupling, preserving original per-net insertion order.
/// No second copy of the RC network or per-pin names is retained.
struct CouplingIndex {
    rows: Vec<u32>,
    offsets: Vec<usize>,
    entries: Vec<u32>,
}
impl CouplingIndex {
    fn new(network: &extract::RcNetwork, nets: usize, limits: &ExtractLimits) -> Result<Self> {
        if nets > 64_000_000
            || network.couplings.len() > limits.max_couplings
            || network.couplings.len() > u32::MAX as usize
            || network.nets.len() > limits.max_nodes
            || network.nets.len() >= u32::MAX as usize
        {
            return Err(Error::Budget("SPEF coupling index counts".into()));
        }
        let mut rows = vec![u32::MAX; nets];
        let mut offsets = vec![0usize; network.nets.len() + 1];
        for (row, net) in network.nets.iter().enumerate() {
            let entry = rows
                .get_mut(net.net as usize)
                .ok_or_else(|| fail("SPEF net index"))?;
            if *entry != u32::MAX {
                return Err(fail("duplicate SPEF net"));
            }
            *entry = row as u32;
        }
        let row_of = |net: u32| -> Result<usize> {
            rows.get(net as usize)
                .copied()
                .filter(|&r| r != u32::MAX)
                .map(|r| r as usize)
                .ok_or_else(|| fail("SPEF coupling net absent"))
        };
        for c in &network.couplings {
            for net in [c.a.0, c.b.0] {
                let row = row_of(net)?;
                offsets[row + 1] = offsets[row + 1]
                    .checked_add(1)
                    .ok_or_else(|| fail("SPEF coupling count"))?;
            }
        }
        for i in 1..offsets.len() {
            offsets[i] = offsets[i]
                .checked_add(offsets[i - 1])
                .ok_or_else(|| fail("SPEF coupling prefix"))?;
        }
        let mut entries = vec![0; offsets.last().copied().unwrap_or(0)];
        let mut cursor = offsets[..network.nets.len()].to_vec();
        for (id, c) in network.couplings.iter().enumerate() {
            for net in [c.a.0, c.b.0] {
                let row = row_of(net)?;
                entries[cursor[row]] = id as u32;
                cursor[row] += 1;
            }
        }
        Ok(Self {
            rows,
            offsets,
            entries,
        })
    }
}

pub fn load_profile(path: &Path) -> Result<(RcProfile, ArtifactPin)> {
    let (text, source) = read_input(path, MAX_PROFILE_BYTES, "rc_profile")?;
    let profile: RcProfile = serde_json::from_str(&text)?;
    if profile.schema != RC_PROFILE_SCHEMA
        || profile.units.length != "um"
        || profile.units.capacitance != "pF"
        || profile.units.resistance != "ohm"
    {
        return Err(fail("RC_PROFILE: unsupported schema or units"));
    }
    Ok((
        profile,
        ArtifactPin {
            path: source.path,
            sha256: source.sha256,
            bytes: source.bytes as u64,
        },
    ))
}

/// Writer that enforces a byte cap and hashes everything it forwards.
struct Capped<W: Write> {
    inner: W,
    written: u64,
    cap: u64,
    hash: Sha256,
}
impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.saturating_add(buf.len() as u64);
        if next > self.cap {
            return Err(io::Error::other("BUDGET_EXCEEDED: SPEF byte cap"));
        }
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn output_outside_workspace(workspace: &Path, out: &Path) -> Result<PathBuf> {
    let name = out
        .file_name()
        .ok_or_else(|| fail("OUTPUT_PATH: --out must name a file"))?;
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let parent = fs::canonicalize(&parent)
        .map_err(|e| fail(format!("OUTPUT_PATH: output directory: {e}")))?;
    let root = fs::canonicalize(workspace)?;
    if parent.starts_with(&root) {
        return Err(fail(
            "OUTPUT_IN_WORKSPACE: extraction is read-only; write the SPEF outside the workspace",
        ));
    }
    Ok(parent.join(name))
}

/// Extract the HEAD revision of a routed workspace into detailed SPEF.
pub fn extract(
    workspace: &Path,
    request: &ExtractRequest,
    limits: &Limits,
) -> Result<ExtractReport> {
    extract_impl(workspace, request, limits, None)
}

/// CLI length conversion under the same snapshot lock as extraction. This
/// avoids loading a large workspace once for units and again for the graph.
pub fn extract_with_segment_um(
    workspace: &Path,
    request: &ExtractRequest,
    limits: &Limits,
    segment_um: f64,
) -> Result<ExtractReport> {
    if !segment_um.is_finite() || !(0.1..=10_000.0).contains(&segment_um) {
        return Err(fail("segment length must be within 0.1..=10000 um"));
    }
    extract_impl(workspace, request, limits, Some(segment_um))
}

fn extract_impl(
    workspace: &Path,
    request: &ExtractRequest,
    limits: &Limits,
    segment_um: Option<f64>,
) -> Result<ExtractReport> {
    if request.max_spef_bytes == 0 || request.max_spef_bytes > HARD_MAX_SPEF_BYTES {
        return Err(Error::Budget("SPEF byte cap outside hard bounds".into()));
    }
    let mut timeline = Timeline::new();
    let out = output_outside_workspace(workspace, &request.out)?;
    let (profile, profile_pin) = load_profile(&request.profile)?;
    if profile.corner != request.corner {
        return Err(fail(format!(
            "CORNER_MISMATCH: --corner {} but the RC profile describes corner {}",
            request.corner, profile.corner
        )));
    }
    let snapshot = crate::read(workspace, limits)?;
    timeline.mark("workspace_read");
    let metadata = snapshot.metadata();
    let design = &metadata.design;
    let mut effective = request.clone();
    if let Some(um) = segment_um {
        effective.limits.max_segment_length =
            (um * f64::from(design.units_per_micron)).round() as i64;
    }
    let request = &effective;
    let bundle = metadata
        .physical
        .as_ref()
        .ok_or_else(|| fail("NO_PHYSICAL: import a PDK design first"))?;
    let state = bundle
        .routing
        .as_ref()
        .ok_or_else(|| fail("NO_ROUTING: route before extraction"))?;
    let tech_lef = bundle
        .sources
        .iter()
        .find(|s| s.role == "technology_lef")
        .ok_or_else(|| fail("RC_PROFILE: workspace has no technology LEF identity"))?;
    if tech_lef.sha256 != profile.technology_lef_sha256 {
        return Err(fail(format!(
            "RC_PROFILE: profile is for technology LEF {} but the workspace imported {}",
            profile.technology_lef_sha256, tech_lef.sha256
        )));
    }
    let placed: Vec<_> = snapshot.records().collect();
    let (mut input, owners) =
        build_compact_input_with_owners(design, bundle, &placed, &state.config, state.scope)?;
    // Bind the profile to the routing layers by name.
    let dbu = f64::from(design.units_per_micron);
    let by_name: HashMap<_, _> = profile
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l))
        .collect();
    let calibration = profile.calibration();
    let cuts: HashMap<_, _> = profile.cuts.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut layers = Vec::with_capacity(input.layers.len());
    for l in &input.layers {
        if l.vertical.is_none() {
            layers.push(None);
            continue;
        }
        let p = by_name.get(l.name.as_str()).ok_or_else(|| {
            fail(format!(
                "RC_PROFILE: routing layer {} absent from profile",
                l.name
            ))
        })?;
        let width = p.width_um * dbu;
        if (width - width.round()).abs() > 1e-6 {
            return Err(fail("RC_PROFILE: calibrated width is not an integer DBU"));
        }
        layers.push(Some(RcLayer {
            metal: p.rules_metal,
            width: width.round() as i64,
            sheet_ohm: calibration.sheet_ohm(
                &p.name,
                p.width_um,
                p.sheet_resistance_ohm_per_square,
            ),
            contexts: p
                .contexts
                .iter()
                .map(|c| RcContext {
                    over: c.over,
                    under: c.under,
                    rows: c.rows.clone(),
                })
                .collect(),
            area_cap: p.area_cap_pf_per_um2,
            overlap: p
                .overlap_area
                .iter()
                .map(|o| (o.over, o.pf_per_um2))
                .collect(),
        }));
    }
    let mut via_ohm = Vec::with_capacity(input.vias.len());
    for v in &input.vias {
        let cut_layers: Vec<_> = v
            .shapes
            .iter()
            .filter(|s| input.layers[s.layer as usize].vertical.is_none())
            .collect();
        let first = cut_layers
            .first()
            .ok_or_else(|| fail("RC_PROFILE: via without a cut shape"))?;
        if cut_layers.iter().any(|s| s.layer != first.layer) {
            return Err(fail("RC_PROFILE: multi-layer cut vias are unsupported"));
        }
        let name = &input.layers[first.layer as usize].name;
        let cut = cuts
            .get(name.as_str())
            .ok_or_else(|| fail(format!("RC_PROFILE: cut layer {name} absent from profile")))?;
        let lower = &input.layers[v.lower as usize].name;
        let upper = &input.layers[v.upper as usize].name;
        if &cut.lower != lower || &cut.upper != upper {
            return Err(fail(format!(
                "RC_PROFILE: cut {name} joins {}/{} but via {} joins {lower}/{upper}",
                cut.lower, cut.upper, v.name
            )));
        }
        let resistance = calibration
            .via_ohm(
                cut.resistance_ohm_per_cut,
                cut.lef_resistance_ohm_nominal,
                cut_layers.len(),
            )
            .ok_or_else(|| fail(format!("RC_PROFILE: invalid via resistance for {name}")))?;
        via_ohm.push(resistance);
    }
    let tech = RcTech {
        calibration,
        dbu_per_um: dbu,
        layers,
        via_ohm,
    };
    let model = &bundle.connectivity;
    let supply: Vec<bool> = model.nets.iter().map(|n| n.use_.is_supply()).collect();
    let signal_nets: Vec<bool> = supply.iter().map(|s| !s).collect();
    // Rail-tie router nets (ids past the connectivity nets) are supply
    // metal: their pins and routed shapes are grounded passive conductors,
    // not extracted nets.
    let signal = |net: u32| (net as usize) < supply.len() && !supply[net as usize];
    let mut passive: Vec<PassiveShape> = input
        .obstacles
        .iter()
        .zip(&owners)
        .map(|(b, o)| PassiveShape {
            layer: b.layer,
            rect: b.rect,
            owner: match (o, b.net) {
                (ObstacleOwner::InstancePin(pin) | ObstacleOwner::PortPin(pin), Some(net))
                    if signal(net) =>
                {
                    PassiveOwner::Pin { net, pin: *pin }
                }
                _ => PassiveOwner::Ground,
            },
        })
        .collect();
    // Records and owners only serve the passive list.
    drop((owners, placed));
    let mut fill_rectangles = 0;
    let fill_pin = if let Some(path) = &request.fills {
        let bytes = (request.limits.memory_mib.saturating_mul(1 << 20) / 4).min(256 << 20);
        let (text, pin) = read_input(path, bytes, "DEF fills")?;
        let routing: HashMap<_, _> = input
            .layers
            .iter()
            .enumerate()
            .filter(|(_, l)| l.vertical.is_some())
            .map(|(i, l)| (l.name.as_str(), i as u32))
            .collect();
        fill_rectangles = crate::layout_input::visit_def_fills(
            &text,
            &design.name,
            design.units_per_micron,
            request
                .limits
                .max_shapes
                .saturating_sub(passive.len())
                .min(bytes as usize / std::mem::size_of::<PassiveShape>()),
            |name, [lx, ly, ux, uy]| {
                let layer = *routing
                    .get(name)
                    .ok_or_else(|| fail(format!("unknown fill routing layer {name}")))?;
                passive.push(PassiveShape {
                    layer,
                    rect: Rect { lx, ly, ux, uy },
                    owner: PassiveOwner::Ground,
                });
                Ok(())
            },
        )?;
        Some(ArtifactPin {
            path: pin.path,
            sha256: pin.sha256,
            bytes: pin.bytes as u64,
        })
    } else {
        None
    };
    let has_ties = state.routes.nets.iter().any(|&n| !signal(n));
    if has_ties {
        // Rail-tie metal is grounded passive metal; the extractor skips
        // every routed record of a non-signal net (no filtered copy of the
        // routing table or terminals is made).
        let r = &state.routes;
        let mut ground = |layer: u32, rect: Rect| {
            passive.push(PassiveShape {
                layer,
                rect,
                owner: PassiveOwner::Ground,
            });
        };
        for w in r.wires.iter().filter(|w| !signal(w.net)) {
            let width = input.layers[w.layer as usize].width;
            ground(w.layer, rustroad_core::routing::wire_rect(w, width)?);
        }
        for v in r.vias.iter().filter(|v| !signal(v.net)) {
            for sh in &input.vias[v.kind as usize].shapes {
                ground(sh.layer, rustroad_core::routing::shifted(sh.rect, v.at)?);
            }
        }
        for patch in r.patches.iter().filter(|p| !signal(p.net)) {
            ground(patch.layer, patch.rect);
        }
    }
    // From here on the extraction reads the input's layers, vias, terminals
    // and cell geometry and the snapshot's routes; the SPEF reads the
    // design and the connectivity. Everything else is released before the
    // extraction's peak (the workspace lock stays held to the end).
    drop(std::mem::take(&mut input.obstacles));
    drop(std::mem::take(&mut input.access_classes));
    drop(input.tracks.take());
    let (retained, rest) = Retained::split(snapshot)?;
    // Freeing the rest takes a pool thread a moment; the extraction starts
    // meanwhile.
    rayon::spawn(move || drop(rest));
    let Retained {
        _lock,
        revision,
        design_name,
        cells,
        model: kept_model,
        routes,
    } = retained;
    let model = &kept_model;
    timeline.mark("extraction_input");
    let network = extract::extract_cpu_ref(
        &extract::ExtractInput {
            held_bytes: rustroad_core::memory::live_bytes()
                .unwrap_or(crate::routing::revision_bytes(workspace, &revision)?.saturating_mul(3)),
            instances: input
                .instances
                .as_ref()
                .map(|geometry| extract::InstancedPassive {
                    geometry,
                    signal_nets: &signal_nets,
                }),
            layers: &input.layers,
            vias: &input.vias,
            routes: &routes,
            nets: has_ties.then_some(signal_nets.as_slice()),
            terminals: &input.terminals,
            passive: &passive,
            tech: &tech,
        },
        &request.limits,
    )?;
    // Reject a bad deck before creating a temporary file or replacing --out.
    let routed_nets = network.nets.len();
    let avg_signal_cap_ff_per_um =
        signal_capacitance(&profile.pdk, &network.stats, dbu, routed_nets)?;
    // The passive copy and the routes are no longer needed while the SPEF
    // is written.
    drop((passive, routes));
    // Names: nets by connectivity name, pins as instance/pin, ports by bit.
    let pin_label = |pin: u32| -> Result<(spef::Node, spef::Direction, Option<String>)> {
        let c = model
            .pins
            .get(pin as usize)
            .ok_or_else(|| fail("pin index outside connectivity"))?;
        Ok(match c.owner {
            PinOwner::Instance { instance, terminal } => {
                let master = &model.masters[model.instance_masters[instance as usize] as usize];
                let mp = &master.pins[terminal as usize];
                (
                    spef::Node::Pin {
                        instance: cells[instance as usize].name.clone(),
                        pin: mp.name.clone(),
                    },
                    match mp.direction {
                        Some(Direction::Input) => spef::Direction::Input,
                        Some(Direction::Output) => spef::Direction::Output,
                        _ => spef::Direction::Bidirectional,
                    },
                    Some(master.name.clone()),
                )
            }
            PinOwner::Port { port, bit } => {
                let p = &model.ports[port as usize];
                (
                    spef::Node::Port(p.bits[bit as usize].clone()),
                    match p.direction {
                        Direction::Input => spef::Direction::Input,
                        Direction::Output => spef::Direction::Output,
                        Direction::Inout => spef::Direction::Bidirectional,
                    },
                    None,
                )
            }
        })
    };
    timeline.mark("extraction");
    let coupling_index = CouplingIndex::new(&network, model.nets.len(), &request.limits)?;
    let mut ports = BTreeMap::<u32, (String, spef::Direction)>::new();
    for rc in &network.nets {
        for node in &rc.nodes {
            if let RcNode::Pin(pin) = *node
                && matches!(model.pins[pin as usize].owner, PinOwner::Port { .. })
            {
                let (spef::Node::Port(name), direction, _) = pin_label(pin)? else {
                    unreachable!()
                };
                ports.insert(pin, (name, direction));
            }
        }
    }
    // A declared signal net without any connection (no driver, no load: e.g.
    // a dangling wire of the synthesized netlist) has nothing to extract or
    // time; it is listed separately. So is a net with exactly one pin (an
    // unused input port, an unloaded output pin): the router routes nets of
    // two or more terminals only, and one terminal has no wire to extract.
    // Every net with two or more pins and no routed tree stays unannotated.
    let mut pins_per_net = vec![0usize; model.nets.len()];
    for c in &model.pins {
        if let Some(n) = c.net
            && let Some(slot) = pins_per_net.get_mut(n as usize)
        {
            *slot += 1;
        }
    }
    let mut unannotated = Vec::new();
    let mut pinless = Vec::new();
    let mut single = Vec::new();
    for (i, n) in model.nets.iter().enumerate() {
        if n.use_.is_supply() || coupling_index.rows[i] != u32::MAX {
            continue;
        }
        match pins_per_net[i] {
            0 => pinless.push(n.name.clone()),
            1 => single.push(n.name.clone()),
            _ => unannotated.push(n.name.clone()),
        }
    }
    let header = spef::Header {
        design: design_name.clone(),
        vendor: "RustROAD".into(),
        program: "rustroad extract".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        date: "1970-01-01 00:00:00 (fixed for byte reproducibility)".into(),
    };
    let ports: Vec<_> = ports.into_values().collect();
    // Atomic, capped write.
    let temp = out.with_file_name(format!(
        ".{}.tmp-{}",
        out.file_name().and_then(|n| n.to_str()).unwrap_or("spef"),
        std::process::id()
    ));
    let written = (|| -> Result<(u64, String, File)> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let mut capped = Capped {
            inner: BufWriter::with_capacity(256 * 1024, file),
            written: 0,
            cap: request.max_spef_bytes,
            hash: Sha256::new(),
        };
        let names: Vec<&str> = network
            .nets
            .iter()
            .map(|n| model.nets[n.net as usize].name.as_str())
            .collect();
        let instances = network.nets.iter().flat_map(|n| &n.nodes).filter_map(|n| {
            let RcNode::Pin(pin) = *n else { return None };
            let PinOwner::Instance { instance, .. } = model.pins[pin as usize].owner else {
                return None;
            };
            Some(cells[instance as usize].name.as_str())
        });
        let label = |pin| pin_label(pin).map_err(|e| spef::SpefError::Invalid(e.to_string()));
        // A coupling endpoint needs only the node name (no master clone).
        let node_label = |pin: u32| -> std::result::Result<spef::Node, spef::SpefError> {
            let c = model.pins.get(pin as usize).ok_or_else(|| {
                spef::SpefError::Invalid(fail("pin index outside connectivity").to_string())
            })?;
            Ok(match c.owner {
                PinOwner::Instance { instance, terminal } => {
                    let master = &model.masters[model.instance_masters[instance as usize] as usize];
                    spef::Node::Pin {
                        instance: cells[instance as usize].name.clone(),
                        pin: master.pins[terminal as usize].name.clone(),
                    }
                }
                PinOwner::Port { port, bit } => {
                    spef::Node::Port(model.ports[port as usize].bits[bit as usize].clone())
                }
            })
        };
        spef::write_streamed_parallel(
            &header,
            &ports,
            &names,
            instances,
            |row| {
                let rc = &network.nets[row];
                let mut nodes = Vec::with_capacity(rc.nodes.len());
                let mut connections = Vec::new();
                for (i, node) in rc.nodes.iter().enumerate() {
                    match *node {
                        RcNode::Pin(pin) => {
                            let (n, direction, cell) = label(pin)?;
                            nodes.push(n);
                            connections.push(spef::Connection {
                                node: i as u32,
                                direction,
                                cell,
                            });
                        }
                        RcNode::Internal(k) => nodes.push(spef::Node::Internal(k)),
                    }
                }
                let couplings = coupling_index.entries
                    [coupling_index.offsets[row]..coupling_index.offsets[row + 1]]
                    .iter()
                    .map(|&id| {
                        let c = network.couplings[id as usize];
                        let (own, other) = if c.a.0 == rc.net {
                            (c.a, c.b)
                        } else {
                            (c.b, c.a)
                        };
                        (
                            own.1,
                            coupling_index.rows[other.0 as usize] as usize,
                            other.1,
                            c.pf,
                        )
                    })
                    .collect();
                Ok(spef::Net {
                    name: names[row].into(),
                    nodes,
                    connections,
                    ground: rc.ground.clone(),
                    couplings,
                    resistors: rc.resistors.clone(),
                })
            },
            |row, node| match network
                .nets
                .get(row)
                .and_then(|n| n.nodes.get(node as usize))
            {
                Some(RcNode::Pin(pin)) => node_label(*pin),
                Some(RcNode::Internal(k)) => Ok(spef::Node::Internal(*k)),
                None => Err(spef::SpefError::Invalid("coupling node index".into())),
            },
            &mut capped,
        )
        .map_err(|e| match e {
            spef::SpefError::Io(io) if io.to_string().contains("BUDGET_EXCEEDED") => {
                Error::Budget("SPEF byte cap".into())
            }
            spef::SpefError::Io(io) => Error::Io(io),
            spef::SpefError::Invalid(s) => fail(format!("INVALID_SPEF: {s}")),
        })?;
        capped.flush()?;
        let digest = format!("{:x}", capped.hash.clone().finalize());
        let bytes = capped.written;
        let file: File = capped
            .inner
            .into_inner()
            .map_err(|e| Error::Io(e.into_error()))?;
        Ok((bytes, digest, file))
    })();
    let (bytes, sha256, file) = match written {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
    };
    // Nothing reads the network tables, the design or the connectivity
    // from here on: they are released while the SPEF is synced to disk.
    let extract::RcNetwork {
        nets,
        couplings,
        stats,
    } = network;
    let (synced, ()) = rayon::join(
        || file.sync_all(),
        move || drop((nets, couplings, coupling_index, cells, kept_model)),
    );
    timeline.mark("spef_write");
    if let Err(e) = synced {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&temp, &out) {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    let mut diagnostics = profile.diagnostics.clone();
    if stats.opened_loop_resistors > 0 {
        diagnostics.push(format!(
            "RC_LOOP_OPENED: {} loop-closing conductors kept their capacitance but not their resistance",
            stats.opened_loop_resistors
        ));
    }
    if stats.context_fallback_intervals > 0 {
        diagnostics.push(format!(
            "RC_CONTEXT_FALLBACK: {} intervals used a reduced over/under calibration context",
            stats.context_fallback_intervals
        ));
    }
    if stats.foreign_overlaps > 0 {
        diagnostics.push(format!(
            "RC_FOREIGN_OVERLAP: {} interval checks found a different-net shape overlapping a wire",
            stats.foreign_overlaps
        ));
    }
    let without_area: Vec<&str> = profile
        .layers
        .iter()
        .filter(|l| l.area_cap_pf_per_um2.is_none())
        .map(|l| l.name.as_str())
        .collect();
    if !without_area.is_empty() {
        diagnostics.push(format!(
            "OVERLAP_AREA_UNAVAILABLE: profile has no overlap-area data for {}; non-plate \
             overlaps on those layers are not extracted",
            without_area.join(", ")
        ));
    }
    if stats.overlap_pairs_without_data > 0 {
        diagnostics.push(format!(
            "OVERLAP_PAIR_UNAVAILABLE: {} non-plate overlaps have no layer-pair overlap data and \
             are not extracted",
            stats.overlap_pairs_without_data
        ));
    }
    if !unannotated.is_empty() {
        diagnostics.push(format!(
            "RC_UNROUTED_NETS: {} signal nets have no routed RC tree and no D_NET",
            unannotated.len()
        ));
    }
    if !pinless.is_empty() {
        diagnostics.push(format!(
            "RC_PINLESS_NETS: {} declared signal nets have no pin (no driver, no load) and no D_NET",
            pinless.len()
        ));
    }
    if !single.is_empty() {
        diagnostics.push(format!(
            "RC_SINGLE_PIN_NETS: {} signal nets have exactly one pin (nothing to route) and no D_NET",
            single.len()
        ));
    }
    let calibre = calibration == RouteCalibration::Sky130CalibreNominal;
    if calibre {
        diagnostics.push("RC_CALIBRE: nominal SKY130 RESOVER wire resistance; pin and via landing metal excluded from capacitance".into());
    }
    if calibration == RouteCalibration::IhpNominal
        && profile.cuts.iter().any(|c| {
            c.lef_resistance_ohm_nominal
                .is_some_and(|r| r != c.resistance_ohm_per_cut)
        })
    {
        diagnostics.push(
            "RC_IHP_LEF_CUT: using nominal technology LEF cut resistance where available".into(),
        );
    }
    let report = ExtractReport {
        status: "ok",
        schema: "rustroad.extract.v1",
        workspace_revision: revision,
        design: design_name,
        output: ArtifactPin {
            path: out,
            sha256,
            bytes,
        },
        rc_profile: profile_pin,
        fills: fill_pin,
        fill_rectangles,
        scope: ExtractScope {
            corner: profile.corner.clone(),
            pdk: profile.pdk.clone(),
            wire_model: "rc_tree_per_net",
            coupling: "cross_net_spef",
            coupling_reason: "listed in both nets so totals and SPEF consumers see the same \
                              capacitance; the timing engine grounds coupling at factor 1",
            supply_nets: "excluded",
            pin_capacitance: "excluded (Liberty pin capacitance)",
            via_capacitance: if calibre {
                "cut and landing capacitance excluded; landing geometry retained for patch attachment"
            } else {
                "landing pads extracted (pad metal outside the wires is a capacitance-only piece at the via node); cut capacitance unmodeled"
            },
            passive_conductors: if calibre {
                "obstructions and supply metal retained; signal pins excluded as coupling partners"
            } else {
                "pins, obstructions and supply metal that a routed conductor crosses count their own cross-section toward it (the second cut of a crossing); their ground and lateral sides are counted from the routed side"
            },
            wire_ends: "half-width end extensions (DEF default) extracted as capacitance-only \
                        pieces at the run end node",
            metal_union: "wire bodies and pieces (end extensions, via pads, patches) tile the \
                          routed metal without overlap; sides inside or touching same-net metal \
                          (including the net's own pins) are not exposed",
            diagonal_coupling: "unmodeled",
            crossings: "a conductor is a calibration plate where its layer covers the strip and \
                        reaches one strip width beyond both edges; a plate below shields the \
                        substrate; both wires of a crossing count their own cross-section",
            parallel_overlap: "narrower, offset or barely wider metal on other layers is not a \
                               plate: the covered face of the upper conductor couples by the \
                               profile's overlap-area capacitance (counted once) and loses its \
                               face-to-substrate area capacitance; fringe of such overlaps \
                               unmodeled",
            cell_internal_metal: if calibre {
                "signal pins excluded from calibrated wire sections; obstructions are passive"
            } else {
                "pins and obstructions are neighbours, plates and overlap partners; their own metal is not extracted"
            },
            macro_obstructions: "CLASS BLOCK OBS excluded from RC geometry; declared macro pin and supply geometry retained",
            routing_patches: "extracted: each piece not covered by same-net metal adds ground and \
                              coupling on all four edges at the RC node of the same-net conductor \
                              it overlaps (no new node or resistor)",
            max_segment_length_dbu: request.limits.max_segment_length,
            max_candidates_per_run: request.limits.max_candidates,
            candidate_scratch_bytes: request.limits.candidate_scratch_bytes(),
            drc_status: "unchecked",
            lvs_status: "unchecked",
        },
        stats,
        avg_signal_cap_ff_per_um,
        routed_nets,
        unannotated_signal_nets: unannotated,
        pinless_signal_nets: pinless,
        single_pin_signal_nets: single,
        diagnostics,
    };
    timeline.mark("report");
    timeline.report();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ihp_guard_uses_both_coupling_endpoints_and_exempts_tiny_routes() {
        let mut stats = ExtractStats {
            wire_length_dbu: 100_000,
            ground_pf: 0.010,
            coupling_pf: 0.004,
            ..Default::default()
        };
        for pdk in ["ihp", "ihp-sg13g2", "sg13g2"] {
            let avg = signal_capacitance(pdk, &stats, 1000.0, 2).unwrap().unwrap();
            assert!((avg - 0.18).abs() < 1e-12);
        }
        stats.coupling_pf = 0.0;
        stats.ground_pf = 0.050;
        assert!(signal_capacitance("sky130", &stats, 1000.0, 2).is_ok());
        stats.wire_length_dbu = 99_999;
        assert!(signal_capacitance("ihp", &stats, 1000.0, 2).is_ok());
        stats.wire_length_dbu = 0;
        assert_eq!(signal_capacitance("ihp", &stats, 1000.0, 0).unwrap(), None);
    }

    #[test]
    fn ihp_guard_uses_the_coupled_floor_only_at_both_size_thresholds() {
        let check = |nets, wire_length_dbu, ground_pf| {
            let stats = ExtractStats {
                wire_length_dbu,
                ground_pf,
                ..Default::default()
            };
            signal_capacitance("sg13g2", &stats, 1000.0, nets)
        };
        // At exactly 100 um the sparse limits apply, including both endpoints.
        for pf in [0.008, 0.013, 0.022] {
            assert!(check(2, 100_000, pf).is_ok());
        }
        // Below either threshold, 0.13 fF/um is valid even if the other
        // threshold has been reached. The strict bounds include both endpoints.
        assert!(check(255, 10_000_000, 1.3).is_ok());
        assert!(check(256, 9_999_999, 1.3).is_ok());
        for pf in [1.4, 2.2] {
            assert!(check(256, 10_000_000, pf).is_ok());
        }
        for (nets, dbu, pf, range) in [
            (2, 100_000, 0.0079, "0.08..=0.22"),
            (2, 100_000, 0.0446, "0.08..=0.22"),
            (256, 10_000_000, 1.3, "0.14..=0.22"),
            (256, 10_000_000, 2.21, "0.14..=0.22"),
        ] {
            assert!(matches!(
                check(nets, dbu, pf),
                Err(Error::Input { code: "IHP_SIGNAL_CAP_OUT_OF_RANGE", message })
                    if message.contains(range)
            ));
        }
    }

    #[test]
    fn coupling_incidence_preserves_order_and_rejects_absent_nets() {
        let net = |id| extract::RcNet {
            net: id,
            nodes: vec![],
            ground: vec![],
            resistors: vec![],
        };
        let mut network = extract::RcNetwork {
            nets: vec![net(8), net(2), net(5)],
            couplings: vec![
                extract::RcCoupling {
                    a: (2, 0),
                    b: (5, 0),
                    pf: 1.0,
                },
                extract::RcCoupling {
                    a: (8, 0),
                    b: (2, 0),
                    pf: 2.0,
                },
                extract::RcCoupling {
                    a: (5, 0),
                    b: (8, 0),
                    pf: 3.0,
                },
            ],
            stats: Default::default(),
        };
        let index = CouplingIndex::new(&network, 9, &ExtractLimits::default()).unwrap();
        assert_eq!(index.offsets, vec![0, 2, 4, 6]);
        assert_eq!(index.entries, vec![1, 2, 0, 1, 0, 2]);
        assert_eq!(index.rows[8], 0);
        assert_eq!(index.rows[0], u32::MAX);
        network.couplings[0].a.0 = 6;
        assert!(CouplingIndex::new(&network, 9, &ExtractLimits::default()).is_err());
    }
}
