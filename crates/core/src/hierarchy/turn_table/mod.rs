//! Turn-table node-level customizable contraction hierarchies:
//! direct exact queries and shortcut unpacking on top of the existing
//! junction-level `.hier` topology (`SWHIER04`), with zero topology expansion.
//!
//! Each directed CCH arc `u -> v` stores only the non-dominated `(out_port_u,
//! in_port_v, weight)` entries of valley paths between `u` and `v` (excluding
//! turns at `u` and `v`). Junction turn costs `T_v` are evaluated on the fly
//! from `Metric`, while the sparse lower-loop turn closures `T^*_v < T_v`
//! (self-loops and P-turns / block loops through lower-ranked junctions) are
//! stored compactly in the sidecar. Shortcut unpacking uses on-the-fly lower-
//! triangle witness lookup with zero extra disk storage.

use super::{Down, Hierarchy};
use crate::cost::{INF, Metric, Params};
use crate::graph::{Graph, NONE};
use crate::sections::MappedSlice;
use bytemuck::{Pod, Zeroable};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub mod customize;
pub(crate) mod enclave;
pub mod io;
pub mod prefetch;
pub mod query;
pub mod rphast;
pub(crate) mod unpack;
pub(crate) mod v2;
pub mod v3;

pub use customize::{
    Customized, StreamOptions, WriteReport, customize, customize_dry_run_with_prep, customize_dry_run_with_prep_format, customize_to_file_with_options,
    customize_to_file_with_prep, customize_to_file_with_prep_format, customize_until, customize_with,
};
pub use io::{Loaded, load, load_verified, write};
pub use query::{Outcome, Query, QueryResult};
pub use rphast::{MatrixCell, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, metric_eligible, trim_pair};
pub use v2::V2PinRanges;
pub use v3::{
    DEFAULT_PARAM_ONLINE_EPS, DEFAULT_PARAM_ONLINE_MIN_SEGS, DEFAULT_PARAM_ONLINE_MIN_SUB, DEFAULT_PARAM_TD_EPS, DEFAULT_SAFER_PIN_RUNGS, FORMAT_V3, MAGIC_V3,
    ParametricSpec, customize_parametric_dry_run_with_prep, customize_parametric_to_file_with_prep,
};

/// The legacy turn-table CCH sidecar magic (`<graph>.hier.<key_hash>.tt`).
pub const MAGIC: &[u8; 8] = b"SWTTCH01";
/// The hybrid hot/cold turn-table CCH sidecar magic (`<graph>.hier.<key_hash>.tt`).
pub const MAGIC_V2: &[u8; 8] = b"SWTTCH02";
/// Legacy sidecar format version (`SWTTCH01`).
pub const FORMAT: u32 = 1;
/// Hybrid hot/cold sidecar format version (`SWTTCH02`).
pub const FORMAT_V2: u32 = 2;
/// Default elimination-tree subtree size threshold for the `SWTTCH02` hot prefix.
pub const DEFAULT_HOT_MIN: u32 = 512;

/// Target on-disk format for turn-table CCH customization.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum TtFormat {
    /// Column-oriented 18-section format (`SWTTCH01`).
    #[default]
    V1,
    /// Hybrid hot/cold junction-grouped record format (`SWTTCH02`).
    V2 {
        /// Elimination-tree subtree size threshold (`>= 1`) for the hot prefix.
        hot_min: u32,
    },
    /// Parametric hybrid hot/cold junction-grouped record format (`SWTTCH03`).
    V3 {
        /// Elimination-tree subtree size threshold (`>= 1`) for the hot prefix.
        hot_min: u32,
        /// Parametric `distance_influence` range, thinning bounds, and pinned rungs.
        spec: ParametricSpec,
    },
}

impl TtFormat {
    /// Returns `1` for `SWTTCH01`, `2` for `SWTTCH02`, or `3` for `SWTTCH03`.
    #[inline]
    pub fn version(&self) -> u8 {
        match self {
            Self::V1 => 1,
            Self::V2 { .. } => 2,
            Self::V3 { .. } => 3,
        }
    }
}

/// Escape sentinel in `up_arc_len` / `down_arc_len` for arcs with >= 255 entries.
pub(crate) const LONG_ARC: u8 = u8::MAX;
/// Escape sentinel in `up_ports` / `down_ports` when `(a, b)` does not fit inline
/// in a single byte (`a < 16 && b < 16 && !(a == 15 && b == 15)`).
pub(crate) const WIDE_PORT: u8 = u8::MAX;

/// One sparse shortcut entry on a directed CCH arc `u -> v`:
/// starts on outgoing port `a` of `u`, arrives on incoming port `b` of `v`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Entry {
    pub a: u16,
    pub b: u16,
    pub w: f32,
}

/// One sparse lower-loop override at a junction `x`: transitioning from
/// incoming port `p` to outgoing port `q` via lower-ranked junctions (or a
/// self-loop stretch) is strictly cheaper than the direct turn `T_x[p, q]`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq)]
pub struct LoopEntry {
    pub p: u16,
    pub q: u16,
    pub w: f32,
}

/// Summary statistics recorded during customization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Counts {
    pub arcs: u64,
    pub empty_dirs: u64,
    pub single_dirs: u64,
    pub multi_dirs: u64,
    pub up_entries: u64,
    pub down_entries: u64,
    pub loop_nodes: u64,
    pub loop_entries: u64,
    pub pruned_dirs: u64,
    pub pruned_entries: u64,
    pub wide_ports: u64,
    pub long_arcs: u64,
    #[serde(default)]
    pub up_segments: u64,
    #[serde(default)]
    pub down_segments: u64,
    #[serde(default)]
    pub loop_segments: u64,
}

/// Exact public-network profile identity for a turn-table CCH sidecar.
///
/// Unlike `weights::Profile` (which opens private streets so A* potentials are
/// lower bounds for any leg), a direct turn-table CCH MUST be built on the
/// **public network only** (`opened: false`) so it never routes through a
/// private gated area that the request did not open.
#[derive(Clone, Debug)]
pub struct Profile {
    pub name: String,
    pub params: Params,
    pub car_knobs: Option<crate::car::Knobs>,
    pub parametric: Option<ParametricSpec>,
}

/// Why a profile's [`Params`] cannot use a direct Turn-Table CCH sidecar (`.tt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IneligibleReason {
    /// Walking profile with `sides == true` (per-side sidewalk state space).
    SidedWalk,
    /// Driving profile with leg-length-dependent turn cost (`car_turn_per_km > 0` or non-finite).
    DynamicCarTurns,
    /// Scofflaw (`alleycat == true`) opens private/liberty ways incompatible with
    /// public-only (`opened: false`) turn-table CCH.
    Alleycat,
    /// Negative or non-finite turn/crossing cost (or negative car knobs).
    NegativeTurns,
}

impl IneligibleReason {
    /// Stable machine-readable reason code for HTTP responses.
    pub fn code(self) -> &'static str {
        match self {
            Self::SidedWalk => "sided_walk",
            Self::DynamicCarTurns => "dynamic_car_turns",
            Self::Alleycat => "alleycat",
            Self::NegativeTurns => "negative_turns",
        }
    }

    /// Human-readable explanation for riders and developers.
    pub fn message(self) -> &'static str {
        match self {
            Self::SidedWalk => "Turn-table acceleration isn't available for sided walks. Send sides: false for an unsided walk.",
            Self::DynamicCarTurns => "Turn-table acceleration isn't available for driving profiles with leg-length-dependent turn penalties.",
            Self::Alleycat => "Turn-table acceleration isn't available for scofflaw profiles.",
            Self::NegativeTurns => "Turn-table acceleration isn't available for profiles with negative or non-finite turn costs.",
        }
    }
}

/// Checks whether `p` is eligible for direct Turn-Table CCH lookup and customization.
pub fn check_eligible(p: &Params) -> Result<(), IneligibleReason> {
    if p.sides {
        return Err(IneligibleReason::SidedWalk);
    }
    if p.alleycat {
        return Err(IneligibleReason::Alleycat);
    }
    if !p.nonnegative_turns() || (p.is_car() && !crate::car::knobs().nonnegative()) {
        return Err(IneligibleReason::NegativeTurns);
    }
    if p.is_car() && (!p.car_turn_per_km.is_finite() || p.car_turn_per_km > 0.0) {
        return Err(IneligibleReason::DynamicCarTurns);
    }
    Ok(())
}

impl Profile {
    /// Returns the turn-table profile key for `p`, or `None` if `p` cannot be
    /// represented by a fixed turn-table CCH (scofflaw/alleycat, negative turn
    /// costs, or leg-length-dependent car turn penalties).
    ///
    /// Walking `sides` is normalized to `false` here so offline builders can
    /// customize the unsided table for a walking preset; live queries and
    /// [`check_eligible`] enforce `!p.sides`.
    pub fn of(_g: &Graph, name: &str, p: &Params) -> Option<Profile> {
        if p.alleycat || !p.nonnegative_turns() {
            return None;
        }
        if p.is_car() && (!p.car_turn_per_km.is_finite() || p.car_turn_per_km > 0.0 || !crate::car::knobs().nonnegative()) {
            return None;
        }
        let params = Params {
            // Search-only settings that do not affect stretch or turn costs.
            long_leg_m: 25_000.0,
            long_leg_weight: 1.0,
            tile_leg_weight: 1.0,
            detour_cap: 0.0,
            detour_extra_m: 0.0,
            // Direct turn-table CCH serves unsided queries only.
            sides: false,
            absent_side_factor: 1.0,
            custom: false,
            ..p.clone()
        };
        let car_knobs = params.is_car().then(|| *crate::car::knobs());
        Some(Profile {
            name: name.to_string(),
            params,
            car_knobs,
            parametric: None,
        })
    }

    /// Builds a parametric turn-table CCH profile over `distance_influence` (`SWTTCH03`).
    ///
    /// Enforces `spec.validate()`, `Profile::of` eligibility, and strict affine cost
    /// linearity + turn invariance over `distance_influence`:
    /// - Rejects car profiles (car turn costs/rules are out of scope for parametric CCH).
    /// - Rejects scofflaw (`alleycat`) and negative/non-finite turn costs.
    /// - For bike (`compute_bike`) and walk (`compute_foot`) metrics, `distance_influence`
    ///   enters strictly linearly as `w(d) = w(0) + len_m * d / 1000.0`, while `turn()` and
    ///   `turns_from_allowed()` are completely independent of `distance_influence`.
    /// - Normalizes `params.distance_influence = 0.0` (canonical base) and stores `parametric: Some(spec)`.
    pub fn of_parametric(g: &Graph, name: &str, p: &Params, spec: ParametricSpec) -> anyhow::Result<Profile> {
        spec.validate()?;
        if p.is_car() {
            anyhow::bail!("parametric turn-table CCH is not supported for car profiles");
        }
        if p.alleycat {
            anyhow::bail!("parametric turn-table CCH is not supported for scofflaw/alleycat profiles");
        }
        if !p.nonnegative_turns() {
            anyhow::bail!("parametric turn-table CCH requires finite nonnegative turn costs");
        }
        let mut prof = Self::of(g, name, p).ok_or_else(|| anyhow::anyhow!("profile '{name}' is ineligible for turn-table CCH"))?;
        prof.params.distance_influence = 0.0;
        prof.parametric = Some(spec);
        Ok(prof)
    }

    /// Public-network lazy metric customized for this profile (`ends: None`).
    pub fn metric<'g>(&self, g: &'g Graph) -> Metric<'g> {
        Metric::lazy(g, self.params.clone())
    }

    /// Canonical JSON key distinguishing every parameter affecting weights/turns.
    pub fn key(&self) -> Value {
        let mut key = match self.car_knobs {
            Some(k) => json!({
                "params": self.params,
                "opened": false,
                "car_knobs": k,
            }),
            None => json!({
                "params": self.params,
                "opened": false,
            }),
        };
        if let Some(spec) = &self.parametric {
            key["parametric_distance_influence"] = json!({
                "d_min": spec.d_min,
                "d_max": spec.d_max,
                "pin_rungs": spec.pin_rungs,
                "td_eps": spec.td_eps,
                "online_eps": spec.online_eps,
                "online_min_sub": spec.online_min_sub,
                "online_min_segs": spec.online_min_segs,
            });
        }
        key
    }

    /// Deterministic 16-hex-digit SHA-256 prefix of the canonical key.
    pub fn key_hash(&self) -> String {
        let bytes = crate::sha256::canonical_json_bytes(&self.key());
        let digest = crate::sha256::digest(&bytes);
        crate::sha256::hex(&digest[..8])
    }
}

/// Sidecar path beside `hierarchy`: `<hierarchy>.<key_hash>.tt`.
pub fn path_for(hierarchy: &Path, profile: &Profile) -> PathBuf {
    let mut p = hierarchy.as_os_str().to_owned();
    p.push(format!(".{}.tt", profile.key_hash()));
    PathBuf::from(p)
}

/// Public-network stretch weight for direction `de`.
///
/// For bike/walk metrics with `ends == None`, `m.weight(de)` already excludes
/// private streets. For car metrics, `m.weight(de)` keeps ends-only streets
/// finite so `Search::drive` can filter them via `car::Ends`; here we exclude
/// every ends-only car direction so the turn-table CCH is strictly public-only.
#[inline]
pub fn public_weight(g: &Graph, m: &Metric, de: u32) -> f32 {
    if m.is_car() && crate::car::way(g, de).is_some_and(|c| crate::car::ends_only(c, de)) {
        return INF;
    }
    m.weight(de)
}

/// Packs `(a, b)` into one byte if inlineable, else `WIDE_PORT`.
#[inline]
pub(crate) fn pack_ports(a: u16, b: u16) -> u8 {
    if a < 16 && b < 16 && !(a == 15 && b == 15) {
        ((a as u8) << 4) | (b as u8)
    } else {
        WIDE_PORT
    }
}

/// Unpacks `(a, b)` from a packed port byte, consulting `wide` on `WIDE_PORT`.
#[inline]
pub(crate) fn unpack_ports(code: u8, entry_idx: usize, wide: &[[u32; 2]]) -> (u16, u16) {
    if code != WIDE_PORT {
        (u16::from(code >> 4), u16::from(code & 0x0F))
    } else {
        let i = wide.binary_search_by_key(&(entry_idx as u32), |r| r[0]).expect("wide port entry missing");
        let packed = wide[i][1];
        ((packed >> 16) as u16, (packed & 0xFFFF) as u16)
    }
}

/// Decodes one arc's entry count from `arc_len`, consulting `long` on `LONG_ARC`.
#[inline]
pub(crate) fn arc_count(len_byte: u8, arc_idx: usize, long: &[[u32; 2]]) -> usize {
    if len_byte != LONG_ARC {
        usize::from(len_byte)
    } else {
        let i = long.binary_search_by_key(&(arc_idx as u32), |r| r[0]).expect("long arc entry missing");
        long[i][1] as usize
    }
}

/// Column-oriented `SWTTCH01` section slices.
pub(crate) struct V1Data {
    /// Per-rank starting offset into `up_ports` / `up_weights` (len `n + 1`).
    pub(crate) up_node_first: MappedSlice<u32>,
    /// Per-rank starting offset into `down_ports` / `down_weights` (len `n + 1`).
    pub(crate) down_node_first: MappedSlice<u32>,
    /// Per-arc entry count for upward direction `x -> y` (len `m`).
    pub(crate) up_arc_len: MappedSlice<u8>,
    /// Per-arc entry count for downward direction `y -> x` (len `m`).
    pub(crate) down_arc_len: MappedSlice<u8>,
    pub(crate) up_ports: MappedSlice<u8>,
    pub(crate) up_weights: MappedSlice<f32>,
    pub(crate) down_ports: MappedSlice<u8>,
    pub(crate) down_weights: MappedSlice<f32>,
    /// Sparse escapes for arcs with >= 255 entries: sorted `[arc_idx, len]`.
    pub(crate) up_long: MappedSlice<[u32; 2]>,
    pub(crate) down_long: MappedSlice<[u32; 2]>,
    /// Sparse escapes for ports not fitting in 4+4 bits: sorted `[entry_idx, (a<<16)|b]`.
    pub(crate) up_wide: MappedSlice<[u32; 2]>,
    pub(crate) down_wide: MappedSlice<[u32; 2]>,
    /// 1 bit per rank `x`: set iff `x` has any strict lower-loop override `T^*_x < T_x`.
    pub(crate) loop_bits: MappedSlice<u32>,
    /// Sorted ranks `x` having overrides.
    pub(crate) loop_nodes: MappedSlice<u32>,
    /// CSR offsets into `loop_entries` (len `loop_nodes.len() + 1`).
    pub(crate) loop_first: MappedSlice<u32>,
    pub(crate) loop_entries: MappedSlice<LoopEntry>,
}

impl V1Data {
    #[inline(always)]
    pub(crate) fn has_loop(&self, x: u32) -> bool {
        let word = (x >> 5) as usize;
        self.loop_bits.get(word).is_some_and(|w| w & (1u32 << (x & 31)) != 0)
    }

    #[inline]
    pub(crate) fn loops_at(&self, x: u32) -> &[LoopEntry] {
        if !self.has_loop(x) {
            return &[];
        }
        match self.loop_nodes.binary_search(&x) {
            Ok(i) => {
                let lo = self.loop_first[i] as usize;
                let hi = self.loop_first[i + 1] as usize;
                &self.loop_entries[lo..hi]
            }
            Err(_) => &[],
        }
    }

    #[inline]
    pub(crate) fn arc_entry_range(&self, h: &Hierarchy, x: u32, arc_idx: u32, upward: bool) -> (usize, usize) {
        let lo = h.up_first[x as usize] as usize;
        let idx = arc_idx as usize;
        debug_assert!(idx >= lo && idx < h.up_first[x as usize + 1] as usize);
        let (node_first, arc_len, long) = if upward {
            (&self.up_node_first, &self.up_arc_len, &self.up_long)
        } else {
            (&self.down_node_first, &self.down_arc_len, &self.down_long)
        };
        let mut off = node_first[x as usize] as usize;
        if long.is_empty() {
            for &b in &arc_len[lo..idx] {
                off += usize::from(b);
            }
            (off, usize::from(arc_len[idx]))
        } else {
            for (k, &b) in arc_len[lo..idx].iter().enumerate() {
                off += arc_count(b, lo + k, long);
            }
            (off, arc_count(arc_len[idx], idx, long))
        }
    }

    #[inline]
    pub(crate) fn arc_entries(&self, h: &Hierarchy, x: u32, arc_idx: u32, upward: bool) -> impl Iterator<Item = Entry> + '_ {
        let (off, count) = self.arc_entry_range(h, x, arc_idx, upward);
        let (ports, weights, wide) = if upward {
            (&self.up_ports, &self.up_weights, &self.up_wide)
        } else {
            (&self.down_ports, &self.down_weights, &self.down_wide)
        };
        (0..count).map(move |i| {
            let e = off + i;
            let (a, b) = unpack_ports(ports[e], e, wide);
            Entry { a, b, w: weights[e] }
        })
    }

    pub(crate) fn bytes(&self) -> usize {
        self.up_node_first.len() * 4
            + self.down_node_first.len() * 4
            + self.up_arc_len.len()
            + self.down_arc_len.len()
            + self.up_ports.len()
            + self.up_weights.len() * 4
            + self.down_ports.len()
            + self.down_weights.len() * 4
            + self.up_long.len() * 8
            + self.down_long.len() * 8
            + self.up_wide.len() * 8
            + self.down_wide.len() * 8
            + self.loop_bits.len() * 4
            + self.loop_nodes.len() * 4
            + self.loop_first.len() * 4
            + self.loop_entries.len() * std::mem::size_of::<LoopEntry>()
    }

    pub(crate) fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        self.up_node_first.mapping().or_else(|| self.up_weights.mapping())
    }

    pub(crate) fn is_mapping_shared(&self) -> bool {
        let Some(m) = self.mapping() else { return false };
        let internal = usize::from(self.up_node_first.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_node_first.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.up_arc_len.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_arc_len.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.up_ports.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.up_weights.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_ports.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_weights.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.up_long.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_long.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.up_wide.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.down_wide.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.loop_bits.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.loop_nodes.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.loop_first.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.loop_entries.mapping().is_some_and(|x| Arc::ptr_eq(x, m)));
        Arc::strong_count(m) > internal
    }
}

pub(crate) enum TurnTableRepr {
    V1(Box<V1Data>),
    V2(Box<v2::V2Data>),
    V3(Box<v3::V3Data>),
}

/// One customized profile's turn-table CCH (`SWTTCH01`, `SWTTCH02`, or `SWTTCH03`), memory-mapped or owned.
pub struct TurnTable {
    pub topology: Arc<Hierarchy>,
    /// Downward topology (`Some` for `SWTTCH01`; optional / `None` allowed for `SWTTCH02` and `SWTTCH03`).
    pub down: Option<Arc<Down>>,
    /// Inverse rank map: `order[rank] == graph junction id`, shared across V1 tables
    /// (never populated on pure-V2/V3 pools).
    order: Arc<OnceLock<Vec<u32>>>,
    pub(crate) counts: Counts,
    pub(crate) repr: TurnTableRepr,
}

impl TurnTable {
    /// Builds a `SWTTCH01` `TurnTable` directly from an in-memory `Customized` result.
    pub fn from_customized(topology: Arc<Hierarchy>, down: Arc<Down>, order: Arc<OnceLock<Vec<u32>>>, c: Customized) -> Self {
        TurnTable {
            topology,
            down: Some(down),
            order,
            counts: c.counts,
            repr: TurnTableRepr::V1(Box::new(V1Data {
                up_node_first: MappedSlice::from_vec(c.up_node_first),
                down_node_first: MappedSlice::from_vec(c.down_node_first),
                up_arc_len: MappedSlice::from_vec(c.up_arc_len),
                down_arc_len: MappedSlice::from_vec(c.down_arc_len),
                up_ports: MappedSlice::from_vec(c.up_ports),
                up_weights: MappedSlice::from_vec(c.up_weights),
                down_ports: MappedSlice::from_vec(c.down_ports),
                down_weights: MappedSlice::from_vec(c.down_weights),
                up_long: MappedSlice::from_vec(c.up_long),
                down_long: MappedSlice::from_vec(c.down_long),
                up_wide: MappedSlice::from_vec(c.up_wide),
                down_wide: MappedSlice::from_vec(c.down_wide),
                loop_bits: MappedSlice::from_vec(c.loop_bits),
                loop_nodes: MappedSlice::from_vec(c.loop_nodes),
                loop_first: MappedSlice::from_vec(c.loop_first),
                loop_entries: MappedSlice::from_vec(c.loop_entries),
            })),
        }
    }

    #[inline(always)]
    pub(crate) fn v1(&self) -> Option<&V1Data> {
        match &self.repr {
            TurnTableRepr::V1(v1) => Some(v1),
            TurnTableRepr::V2(_) | TurnTableRepr::V3(_) => None,
        }
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub(crate) fn v2(&self) -> Option<&v2::V2Data> {
        match &self.repr {
            TurnTableRepr::V2(v2) => Some(v2),
            TurnTableRepr::V1(_) | TurnTableRepr::V3(_) => None,
        }
    }

    /// Returns the mapped `SWTTCH03` payload if this is a parametric turn-table.
    #[inline(always)]
    pub fn v3(&self) -> Option<&v3::V3Data> {
        match &self.repr {
            TurnTableRepr::V3(v3) => Some(v3),
            TurnTableRepr::V1(_) | TurnTableRepr::V2(_) => None,
        }
    }

    /// Returns the parametric `distance_influence` specification (`Some` for `SWTTCH03`, `None` for V1/V2).
    #[inline]
    pub fn parametric_spec(&self) -> Option<&ParametricSpec> {
        self.v3().map(v3::V3Data::spec)
    }

    /// Format version (`1` for `SWTTCH01`, `2` for `SWTTCH02`, `3` for `SWTTCH03`).
    #[inline]
    pub fn format_version(&self) -> u8 {
        match &self.repr {
            TurnTableRepr::V1(_) => 1,
            TurnTableRepr::V2(_) => 2,
            TurnTableRepr::V3(_) => 3,
        }
    }

    /// Customization statistics recorded in this table's metadata.
    #[inline]
    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Hot-prefix byte ranges for `sidewinder pin` (`Some` for `SWTTCH02`/`SWTTCH03`, `None` for `SWTTCH01`).
    pub fn hot_pin_ranges(&self) -> Option<V2PinRanges<'_>> {
        match &self.repr {
            TurnTableRepr::V1(_) => None,
            TurnTableRepr::V2(v2) => Some(v2.hot_pin_ranges()),
            TurnTableRepr::V3(v3) => Some(v3.hot_pin_ranges()),
        }
    }

    /// `SWTTCH02`/`SWTTCH03` `hot_min` threshold (`None` for `SWTTCH01`).
    pub fn hot_min(&self) -> Option<u32> {
        match &self.repr {
            TurnTableRepr::V1(_) => None,
            TurnTableRepr::V2(v2) => Some(v2.hot_min),
            TurnTableRepr::V3(v3) => Some(v3.hot_min),
        }
    }

    /// Number of hot junctions in `SWTTCH02`/`SWTTCH03` (`None` for `SWTTCH01`).
    pub fn hot_count(&self) -> Option<usize> {
        match &self.repr {
            TurnTableRepr::V1(_) => None,
            TurnTableRepr::V2(v2) => Some(v2.hot_count),
            TurnTableRepr::V3(v3) => Some(v3.hot_count),
        }
    }

    /// Page-aligned hot-prefix length in bytes for `SWTTCH02`/`SWTTCH03` (`None` for `SWTTCH01`).
    pub fn hot_bytes(&self) -> Option<usize> {
        match &self.repr {
            TurnTableRepr::V1(_) => None,
            TurnTableRepr::V2(v2) => Some(v2.hot_bytes),
            TurnTableRepr::V3(v3) => Some(v3.hot_bytes),
        }
    }

    /// Returns `order[rank] -> graph junction id`, computing it once on demand.
    #[inline]
    pub fn order(&self) -> &[u32] {
        self.order.get_or_init(|| {
            let n = self.topology.n_states();
            let mut order = vec![NONE; n];
            for (v, &r) in self.topology.rank.iter().enumerate() {
                order[r as usize] = v as u32;
            }
            order
        })
    }

    /// Whether rank `x` has any strict lower-loop override `T^*_x < T_x` (`SWTTCH01`).
    #[inline(always)]
    pub fn has_loop(&self, x: u32) -> bool {
        self.v1().is_some_and(|v1| v1.has_loop(x))
    }

    /// Sparse lower-loop overrides for rank `x` (`SWTTCH01`; empty if `!has_loop(x)`).
    #[inline]
    pub fn loops_at(&self, x: u32) -> &[LoopEntry] {
        self.v1().map_or(&[], |v1| v1.loops_at(x))
    }

    /// Entry slice `(ports_range_start, count)` for arc `arc_idx` belonging to
    /// lower rank `x` (`SWTTCH01`).
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn arc_entry_range(&self, x: u32, arc_idx: u32, upward: bool) -> (usize, usize) {
        self.v1()
            .expect("arc_entry_range is V1-only")
            .arc_entry_range(&self.topology, x, arc_idx, upward)
    }

    /// Iterates `(a, b, w)` entries for arc `arc_idx` belonging to lower rank `x` (`SWTTCH01`).
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn arc_entries(&self, x: u32, arc_idx: u32, upward: bool) -> impl Iterator<Item = Entry> + '_ {
        self.v1().expect("arc_entries is V1-only").arc_entries(&self.topology, x, arc_idx, upward)
    }

    /// Total bytes in the turn-table sections (excluding shared topology/down/order;
    /// see [`Self::order_bytes`] and [`super::Pool::bytes`]).
    pub fn bytes(&self) -> usize {
        match &self.repr {
            TurnTableRepr::V1(v1) => v1.bytes(),
            TurnTableRepr::V2(v2) => v2.bytes(),
            TurnTableRepr::V3(v3) => v3.bytes(),
        }
    }

    /// Heap bytes held by the shared inverse rank table (`order[rank] -> junction`).
    pub fn order_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| o.capacity() * std::mem::size_of::<u32>())
    }

    /// Underlying `Arc<Mmap>` if memory-mapped.
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        match &self.repr {
            TurnTableRepr::V1(v1) => v1.mapping(),
            TurnTableRepr::V2(v2) => v2.mapping(),
            TurnTableRepr::V3(v3) => v3.mapping(),
        }
    }

    /// Whether any external owner holds a handle to the underlying `.tt` mapping.
    ///
    /// Counts every internal `MappedSlice` backed by the same `Arc<Mmap>` (16
    /// slices for `SWTTCH01`, 5 slices for `SWTTCH02`/`SWTTCH03`) so internal
    /// section references are never mistaken for an external in-flight owner.
    pub fn is_mapping_shared(&self) -> bool {
        match &self.repr {
            TurnTableRepr::V1(v1) => v1.is_mapping_shared(),
            TurnTableRepr::V2(v2) => v2.is_mapping_shared(),
            TurnTableRepr::V3(v3) => v3.is_mapping_shared(),
        }
    }
}

#[cfg(test)]
mod eligibility_and_mapping_tests {
    use super::*;
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, stamp_of};
    use crate::test_support::Network;

    #[test]
    fn check_eligible_and_profile_of_enforce_all_invariants() {
        let mut net = Network::new(&[[-900_000_000, 380_000_000], [-899_990_000, 380_000_000]]);
        net.edge(0, 1);
        let g = net.build();

        let bike = Params::builtin("safer", None).unwrap();
        assert_eq!(check_eligible(&bike), Ok(()));
        assert!(Profile::of(&g, "safer", &bike).is_some());

        let walk_sided = Params::builtin("walk-chill", None).unwrap();
        assert!(walk_sided.sides);
        assert_eq!(check_eligible(&walk_sided), Err(IneligibleReason::SidedWalk));
        assert_eq!(IneligibleReason::SidedWalk.code(), "sided_walk");
        // Offline builders still normalize sides: false via Profile::of.
        assert!(Profile::of(&g, "walk-chill", &walk_sided).is_some());

        let mut walk_unsided = walk_sided.clone();
        walk_unsided.sides = false;
        assert_eq!(check_eligible(&walk_unsided), Ok(()));

        let scofflaw = Params::builtin("scofflaw", None).unwrap();
        assert!(scofflaw.alleycat);
        assert_eq!(check_eligible(&scofflaw), Err(IneligibleReason::Alleycat));
        assert_eq!(IneligibleReason::Alleycat.code(), "alleycat");
        assert!(Profile::of(&g, "scofflaw", &scofflaw).is_none(), "Profile::of must reject alleycat");

        let mut car = Params::builtin("car", None).unwrap();
        assert_eq!(check_eligible(&car), Ok(()));
        car.car_turn_per_km = 5.0;
        assert_eq!(check_eligible(&car), Err(IneligibleReason::DynamicCarTurns));
        assert_eq!(IneligibleReason::DynamicCarTurns.code(), "dynamic_car_turns");
        assert!(Profile::of(&g, "car", &car).is_none());

        car.car_turn_per_km = f32::NAN;
        assert_eq!(check_eligible(&car), Err(IneligibleReason::DynamicCarTurns));

        let mut neg = bike.clone();
        neg.left = -1.0;
        assert_eq!(check_eligible(&neg), Err(IneligibleReason::NegativeTurns));
        assert_eq!(IneligibleReason::NegativeTurns.code(), "negative_turns");
        assert!(Profile::of(&g, "neg", &neg).is_none());
    }

    #[test]
    fn is_mapping_shared_counts_all_16_slices_accurately() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-899_990_000, 380_010_000],
            [-899_980_000, 380_010_000],
        ]);
        for &(a, b) in &[(0, 1), (1, 2), (3, 4), (4, 5), (0, 3), (1, 4), (2, 5)] {
            net.edge(a, b);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = Arc::new(h.down());
        let id = h.id();
        let p = Params::builtin("safer", None).unwrap();
        let prof = Profile::of(&g, "safer", &p).unwrap();
        let c = customize(&g, &h, &down, &prof);

        // Owned (non-mmap) table is never mapping-shared.
        let owned = TurnTable::from_customized(h.clone(), down.clone(), Arc::new(OnceLock::new()), c);
        assert!(owned.mapping().is_none());
        assert!(!owned.is_mapping_shared());

        // Mapped `.tt` file holds up to 16 internal clones of the same Arc<Mmap>.
        let dir = std::env::temp_dir().join(format!("sw-tt-map-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("safer.tt");
        let c2 = customize(&g, &h, &down, &prof);
        io::write(&path, &g, &id, &prof, &c2, &json!({"graph": stamp_of(&g)})).unwrap();
        let loaded = io::load(&path, &g, &id, h, Some(down), Arc::new(OnceLock::new())).unwrap();
        let table = loaded.table;
        assert!(table.mapping().is_some());
        assert!(!table.is_mapping_shared(), "only internal 16 slices hold the mmap");
        let external = table.mapping().unwrap().clone();
        assert!(table.is_mapping_shared(), "external Arc<Mmap> clone must be detected");
        drop(external);
        assert!(!table.is_mapping_shared(), "dropping external clone restores unshared state");
        drop(table);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
