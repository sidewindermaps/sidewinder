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
pub mod query;
pub mod rphast;
pub(crate) mod unpack;

pub use customize::{Customized, WriteReport, customize, customize_to_file_with_prep, customize_until, customize_with};
pub use io::{Loaded, load, load_verified, write};
pub use query::{Outcome, Query, QueryResult};
pub use rphast::{MatrixCell, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, metric_eligible, trim_pair};

/// The turn-table CCH sidecar magic (`<graph>.hier.<key_hash>.tt`).
pub const MAGIC: &[u8; 8] = b"SWTTCH01";
/// Sidecar format version; bumped when any section layout or semantics change.
pub const FORMAT: u32 = 1;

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
}

impl Profile {
    /// Returns the turn-table profile key for `p`, or `None` if `p` cannot be
    /// represented by a fixed turn-table CCH (negative turn costs or leg-length-
    /// dependent car turn penalties).
    pub fn of(_g: &Graph, name: &str, p: &Params) -> Option<Profile> {
        if !p.nonnegative_turns() {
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
        })
    }

    /// Public-network lazy metric customized for this profile (`ends: None`).
    pub fn metric<'g>(&self, g: &'g Graph) -> Metric<'g> {
        Metric::lazy(g, self.params.clone())
    }

    /// Canonical JSON key distinguishing every parameter affecting weights/turns.
    pub fn key(&self) -> Value {
        match self.car_knobs {
            Some(k) => json!({
                "params": self.params,
                "opened": false,
                "car_knobs": k,
            }),
            None => json!({
                "params": self.params,
                "opened": false,
            }),
        }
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

/// One customized profile's turn-table CCH, memory-mapped or owned.
pub struct TurnTable {
    pub topology: Arc<Hierarchy>,
    pub down: Arc<Down>,
    /// Inverse rank map: `order[rank] == graph junction id`, shared across tables.
    order: Arc<OnceLock<Vec<u32>>>,
    /// Per-rank starting offset into `up_ports` / `up_weights` (len `n + 1`).
    pub up_node_first: MappedSlice<u32>,
    /// Per-rank starting offset into `down_ports` / `down_weights` (len `n + 1`).
    pub down_node_first: MappedSlice<u32>,
    /// Per-arc entry count for upward direction `x -> y` (len `m`).
    pub up_arc_len: MappedSlice<u8>,
    /// Per-arc entry count for downward direction `y -> x` (len `m`).
    pub down_arc_len: MappedSlice<u8>,
    pub up_ports: MappedSlice<u8>,
    pub up_weights: MappedSlice<f32>,
    pub down_ports: MappedSlice<u8>,
    pub down_weights: MappedSlice<f32>,
    /// Sparse escapes for arcs with >= 255 entries: sorted `[arc_idx, len]`.
    pub up_long: MappedSlice<[u32; 2]>,
    pub down_long: MappedSlice<[u32; 2]>,
    /// Sparse escapes for ports not fitting in 4+4 bits: sorted `[entry_idx, (a<<16)|b]`.
    pub up_wide: MappedSlice<[u32; 2]>,
    pub down_wide: MappedSlice<[u32; 2]>,
    /// 1 bit per rank `x`: set iff `x` has any strict lower-loop override `T^*_x < T_x`.
    pub loop_bits: MappedSlice<u32>,
    /// Sorted ranks `x` having overrides.
    pub loop_nodes: MappedSlice<u32>,
    /// CSR offsets into `loop_entries` (len `loop_nodes.len() + 1`).
    pub loop_first: MappedSlice<u32>,
    pub loop_entries: MappedSlice<LoopEntry>,
}

impl TurnTable {
    /// Builds a `TurnTable` directly from an in-memory `Customized` result.
    pub fn from_customized(topology: Arc<Hierarchy>, down: Arc<Down>, order: Arc<OnceLock<Vec<u32>>>, c: Customized) -> Self {
        TurnTable {
            topology,
            down,
            order,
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

    /// Whether rank `x` has any strict lower-loop override `T^*_x < T_x`.
    #[inline(always)]
    pub fn has_loop(&self, x: u32) -> bool {
        let word = (x >> 5) as usize;
        self.loop_bits.get(word).is_some_and(|w| w & (1u32 << (x & 31)) != 0)
    }

    /// Sparse lower-loop overrides for rank `x` (empty if `!has_loop(x)`).
    #[inline]
    pub fn loops_at(&self, x: u32) -> &[LoopEntry] {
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

    /// Entry slice `(ports_range_start, count)` for arc `arc_idx` belonging to
    /// lower rank `x` (`upward == true` for `x -> y`, `false` for `y -> x`).
    #[inline]
    pub(crate) fn arc_entry_range(&self, x: u32, arc_idx: u32, upward: bool) -> (usize, usize) {
        let lo = self.topology.up_first[x as usize] as usize;
        let idx = arc_idx as usize;
        debug_assert!(idx >= lo && idx < self.topology.up_first[x as usize + 1] as usize);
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

    /// Iterates `(a, b, w)` entries for arc `arc_idx` belonging to lower rank `x`.
    #[inline]
    pub(crate) fn arc_entries(&self, x: u32, arc_idx: u32, upward: bool) -> impl Iterator<Item = Entry> + '_ {
        let (off, count) = self.arc_entry_range(x, arc_idx, upward);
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

    /// Total bytes in the turn-table sections (excluding shared topology/down/order;
    /// see [`Self::order_bytes`] and [`super::Pool::bytes`]).
    pub fn bytes(&self) -> usize {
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

    /// Heap bytes held by the shared inverse rank table (`order[rank] -> junction`).
    pub fn order_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| o.capacity() * std::mem::size_of::<u32>())
    }

    /// Underlying `Arc<Mmap>` if memory-mapped.
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        self.up_node_first.mapping().or_else(|| self.up_weights.mapping())
    }
}
