//! A profile's weights on the junction hierarchy as stored: every arc's
//! two weights as u16, rounded down, in a file of their own beside the
//! map, stamped with the map, the hierarchy and the profile.
//!
//! The hierarchy knows no prices: a weights file is any cost function's,
//! keyed by the hash of what it was customized for (`Profile::key`), so a
//! built-in, a custom profile, a modifier or a mode made later each get one
//! the same way.

use super::customize::{self, direction_weights_with_split};
use super::{Down, Hierarchy, Junctions};
use crate::cost::{INF, Metric, Params};
use crate::graph::Graph;
use crate::sections::{MappedSections, MappedSlice};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// A weights file: `up`, `down` (u16 an arc, in the hierarchy's arc order),
/// `graph_id` (16 bytes), and a meta JSON, as named sections (`sections.rs`).
pub const MAGIC: &[u8; 8] = b"SWWGHT04";
/// Bump when a section changes shape or the encoding changes.
pub const FORMAT: u32 = 4;

/// The code for no way at all.
pub const NO_WAY: u16 = 0xFFFF;
/// The highest finite code: what a weight too great to store is kept as
/// (still a lower bound), about 4.29 G cost units.
pub const MAX: u16 = 0xFFFE;
/// Codes below this are steps of 2^-10 from 0; from it on, an exponent of
/// 1-31 in the top five bits over an 11-bit mantissa.
const NORMAL: u16 = 2048;

/// A weight as stored, rounded down; and whether it was too great to
/// store (`MAX` then). Below 2 cost units, steps of 2^-10; from 2 to about
/// 2^32, the next lower of 2048 steps a doubling (under 2^-11 of the value
/// lost). Never negative or NaN.
#[inline]
pub fn encode(v: f64) -> (u16, bool) {
    assert!(v >= 0.0, "a weight of {v}");
    if v == f64::INFINITY {
        return (NO_WAY, false);
    }
    if v < 2.0 {
        // Exact in f64, and under 2048.
        return ((v * 1024.0).floor() as u16, false);
    }
    let bits = v.to_bits();
    let exponent = ((bits >> 52) & 0x7FF) as i64 - 1023;
    if exponent > 31 {
        return (MAX, true);
    }
    // The mantissa's top 11 bits: dropping the rest rounds down.
    let code = ((exponent as u16) << 11) | ((bits >> 41) & 0x7FF) as u16;
    if code == NO_WAY { (MAX, true) } else { (code, false) }
}

/// What a stored code stands for: exactly an f32.
#[inline(always)]
pub fn decode(c: u16) -> f32 {
    if c == NO_WAY {
        INF
    } else if c < NORMAL {
        f32::from(c) * (1.0 / 1024.0)
    } else {
        // An f32 with the code's exponent (bits 11-15) and mantissa (0-10).
        f32::from_bits((u32::from(c) << 12) + (127 << 23))
    }
}

/// `decode`, by selects rather than branches.
#[inline(always)]
pub fn decode_select(c: u16) -> f32 {
    let small = f32::from(c) * (1.0 / 1024.0);
    let normal = f32::from_bits((u32::from(c) << 12) + (127 << 23));
    let v = if c < NORMAL { small } else { normal };
    if c == NO_WAY { INF } else { v }
}

/// Per-arc convex combination of two stored u16 codes using pre-scaled
/// strictly positive coefficients (`c[0] > 0`, `c[1] > 0`). Branchless:
/// if either code is `NO_WAY`, `decode_select` returns `INF` and positive
/// coefficients keep the result `INF` (never `NaN`).
#[inline(always)]
pub fn mix2(a0: u16, a1: u16, c: [f32; 2]) -> f32 {
    decode_select(a0) * c[0] + decode_select(a1) * c[1]
}

/// The most a stored code can be under what it stands for: the step from
/// it to the next code.
pub fn step(c: u16) -> f64 {
    if c < NORMAL { 1.0 / 1024.0 } else { 2f64.powi(i32::from(c >> 11) - 11) }
}

/// What rounding to u16 counted, over every arc's two directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Counts {
    /// Directions with no way at all.
    pub none: u64,
    /// Directions whose weight was too great to store, kept as `MAX`.
    pub saturated: u64,
    /// Directions with a way of their own that a cheaper way through higher
    /// junctions beats, stored as no way (`customize::pruned_until`;
    /// counted in `none` too).
    pub pruned: u64,
}

/// Every arc's `[up, down]` from `customize::exact` (or `pruned_until`),
/// rounded down to u16 in a single parallel pass without extra scratch buffers.
pub fn encode_all(w: &[[f64; 2]]) -> (Vec<u16>, Vec<u16>, Counts) {
    const CHUNK: usize = 16_384;
    let n = w.len();
    let mut up = vec![0u16; n];
    let mut down = vec![0u16; n];
    let (none, saturated) = w
        .par_chunks(CHUNK)
        .zip(up.par_chunks_mut(CHUNK))
        .zip(down.par_chunks_mut(CHUNK))
        .map(|((ws, us), ds)| {
            let mut none = 0u64;
            let mut saturated = 0u64;
            for ((a, u), d) in ws.iter().zip(us.iter_mut()).zip(ds.iter_mut()) {
                let (cu, su) = encode(a[0]);
                let (cd, sd) = encode(a[1]);
                *u = cu;
                *d = cd;
                none += u64::from(cu == NO_WAY) + u64::from(cd == NO_WAY);
                saturated += u64::from(su) + u64::from(sd);
            }
            (none, saturated)
        })
        .reduce(|| (0, 0), |(n1, s1), (n2, s2)| (n1 + n2, s1 + s2));
    (up, down, Counts { none, saturated, pruned: 0 })
}

/// One direction of every arc's weights.
pub enum ArcWeights {
    /// Rounded down to f32: tests and measurements.
    F32(Vec<f32>),
    /// As stored (`encode`), in memory or safely mapped from a weights file.
    U16(MappedSlice<u16>),
    /// Per-arc convex combination of two unpruned u16 weights files on the
    /// same hierarchy: `decode_select(w0[i]) * c[0] + decode_select(w1[i]) * c[1]`.
    Mix2([MappedSlice<u16>; 2], [f32; 2]),
}

fn same_u16_backing(a: &MappedSlice<u16>, b: &MappedSlice<u16>) -> bool {
    match (a.mapping(), b.mapping()) {
        (Some(ma), Some(mb)) => Arc::ptr_eq(ma, mb) && a.as_ptr() == b.as_ptr() && a.len() == b.len(),
        (None, None) => !a.is_empty() && a.as_ptr() == b.as_ptr() && a.len() == b.len(),
        _ => false,
    }
}

impl ArcWeights {
    #[inline(always)]
    pub fn get(&self, i: usize) -> f32 {
        match self {
            ArcWeights::F32(w) => w[i],
            ArcWeights::U16(w) => decode(w[i]),
            ArcWeights::Mix2([w0, w1], c) => mix2(w0[i], w1[i], *c),
        }
    }
    pub fn len(&self) -> usize {
        match self {
            ArcWeights::F32(w) => w.len(),
            ArcWeights::U16(w) => w.len(),
            ArcWeights::Mix2([w0, _], _) => w0.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn bytes(&self) -> usize {
        match self {
            ArcWeights::F32(w) => w.len() * 4,
            ArcWeights::U16(w) => w.len() * 2,
            ArcWeights::Mix2([w0, w1], _) => (w0.len() + w1.len()) * 2,
        }
    }
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        match self {
            ArcWeights::F32(_) => None,
            ArcWeights::U16(w) => w.mapping(),
            ArcWeights::Mix2([w0, w1], _) => w0.mapping().or_else(|| w1.mapping()),
        }
    }
    /// All underlying `Arc<Mmap>` handles owned by these weights (up to 2 for `Mix2`).
    pub fn mappings(&self) -> [Option<&Arc<memmap2::Mmap>>; 2] {
        match self {
            ArcWeights::F32(_) => [None, None],
            ArcWeights::U16(w) => [w.mapping(), None],
            ArcWeights::Mix2([w0, w1], _) => [w0.mapping(), w1.mapping()],
        }
    }
    pub fn is_mix2(&self) -> bool {
        matches!(self, ArcWeights::Mix2(..))
    }
    pub fn mix2_coeffs(&self) -> Option<[f32; 2]> {
        match self {
            ArcWeights::Mix2(_, c) => Some(*c),
            _ => None,
        }
    }
    pub(crate) fn shares_u16_slice(&self, other: &ArcWeights) -> bool {
        let ArcWeights::U16(target) = other else {
            return false;
        };
        match self {
            ArcWeights::U16(w) => same_u16_backing(w, target),
            ArcWeights::Mix2([w0, w1], _) => same_u16_backing(w0, target) || same_u16_backing(w1, target),
            ArcWeights::F32(_) => false,
        }
    }
    pub(crate) fn shares_first_u16_slice(&self, other: &ArcWeights) -> bool {
        let ArcWeights::U16(target) = other else {
            return false;
        };
        match self {
            ArcWeights::Mix2([w0, _], _) => same_u16_backing(w0, target),
            _ => false,
        }
    }
}

/// What a weights file is customized for: a profile's lower-bound metric.
#[derive(Clone, Debug)]
pub struct Profile {
    /// The built-in's name, for people; the key doesn't hold it.
    pub name: String,
    /// The profile's parameters with the search's own settings and walking
    /// sides left out, which never change a stretch's or a turn's weight.
    pub params: Params,
    /// Each direction carries folded turn costs (by bike and by car, with no
    /// turn priced below nothing).
    pub least_turn: bool,
    /// Split-turn residual (`a + b`) folding: every usable finite turn is
    /// decomposed as `turn(i, o) >= a[i] + b[o]` with `a[i]` folded into `i`
    /// and `b[o]` folded into `o`. Always `true` for newly customized
    /// `least_turn` profiles; `false` when decoding legacy `a`-only files.
    pub turn_split: bool,
    /// Private streets and gates open everywhere: a request that
    /// opens its own ends can't find a way the estimate calls dearer.
    pub opened: bool,
    /// Car delay knobs baked into folded car turns (`Some` iff
    /// `params.is_car() && least_turn`).
    pub car_knobs: Option<crate::car::Knobs>,
}

impl Profile {
    /// `p`'s lower-bound profile on `g`, called `name`.
    pub fn of(_g: &Graph, name: &str, p: &Params) -> Profile {
        let params = Params {
            // Search settings, not weights.
            long_leg_m: 25_000.0,
            long_leg_weight: 1.0,
            tile_leg_weight: 1.0,
            detour_cap: 0.0,
            detour_extra_m: 0.0,
            // The potential is unsided: sides only ever raise a walk's cost.
            sides: false,
            absent_side_factor: 1.0,
            ..p.clone()
        };
        let car = params.is_car();
        let knobs = crate::car::knobs();
        let least_turn = !params.foot && params.nonnegative_turns() && (!car || knobs.nonnegative());
        let turn_split = least_turn;
        let car_knobs = (car && least_turn).then_some(*knobs);
        Profile {
            name: name.to_string(),
            least_turn,
            turn_split,
            opened: !car,
            car_knobs,
            params,
        }
    }

    /// The metric customized: lazy, opened where the map has the facts.
    pub fn metric<'g>(&self, g: &'g Graph) -> Metric<'g> {
        let m = Metric::lazy(g, self.params.clone());
        if self.opened {
            m.with_rider_view(crate::rider_ends::View::everywhere())
        } else {
            m
        }
    }

    /// What the weights are a function of, besides the map and hierarchy.
    ///
    /// `"turn_split"` is emitted only when `true` and `"car_knobs"` only when
    /// `Some`, so legacy `SWWGHT04` files without those keys decode cleanly to
    /// their exact legacy keys while new split-turn and car `least_turn` files
    /// receive distinct keys and hashes.
    pub fn key(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("params".into(), serde_json::to_value(&self.params).expect("Params serializes"));
        map.insert("least_turn".into(), Value::Bool(self.least_turn));
        map.insert("opened".into(), Value::Bool(self.opened));
        if self.turn_split {
            map.insert("turn_split".into(), Value::Bool(true));
        }
        if let Some(k) = self.car_knobs {
            map.insert("car_knobs".into(), serde_json::to_value(k).expect("Knobs serializes"));
        }
        Value::Object(map)
    }

    /// Canonical SHA-256 prefix (16 lowercase hex digits) of the normalized key,
    /// deterministic regardless of `serde_json/preserve_order`.
    pub fn key_hash(&self) -> String {
        let bytes = crate::sha256::canonical_json_bytes(&self.key());
        let digest = crate::sha256::digest(&bytes);
        crate::sha256::hex(&digest[..8])
    }
}

/// Where a profile's weights go: beside the hierarchy's file, as
/// `<hierarchy>.<key hash>` (`<graph>.hier.<key hash>` beside a graph).
pub fn path_for(hierarchy: &Path, profile: &Profile) -> PathBuf {
    let mut p = hierarchy.as_os_str().to_owned();
    p.push(format!(".{}", profile.key_hash()));
    PathBuf::from(p)
}

/// What a weights file is checked against when it's read: the map's
/// canonical `graph_id`, weights version, areas digest, and the hierarchy id.
/// Non-character profiles keep this exact stamp so `.char` refreshes never
/// invalidate `safer`/`direct`/`car`/`walk-direct` sidecars.
pub fn stamp_of(g: &Graph, hierarchy_id: &str) -> Value {
    stamp_for_profile(g, hierarchy_id, false)
}

/// Profile-aware weights/turn-table stamp: identical to [`stamp_of`] when
/// `uses_character` is false or when no `.char` sidecar is loaded on `g`, and
/// includes `"char_hash"` (the graph's 32-char hex `char_id`) whenever
/// `uses_character` is true and a `.char` sidecar is loaded.
///
/// Omitting `"char_hash"` when no `.char` sidecar is loaded preserves
/// compatibility with pre-3.5.0 v11 `.w`/`.tt` files on graphs without `.char`
/// while still invalidating them the moment a `.char` sidecar is added or
/// refreshed (and invalidating `.char`-built files if `.char` is removed).
pub fn stamp_for_profile(g: &Graph, hierarchy_id: &str, uses_character: bool) -> Value {
    let area_hash = g.edge_area_hash();
    if uses_character && let Some(char_hash) = g.char_id_hex() {
        json!({
            "graph_id": g.graph_id_hex(),
            "weights_version": crate::cost::WEIGHTS_VERSION,
            "areas_hash": area_hash,
            "hierarchy": hierarchy_id,
            "char_hash": char_hash,
        })
    } else {
        json!({
            "graph_id": g.graph_id_hex(),
            "weights_version": crate::cost::WEIGHTS_VERSION,
            "areas_hash": area_hash,
            "hierarchy": hierarchy_id,
        })
    }
}

/// A profile customized: its weights as stored, and what it took.
pub struct Customized {
    pub up: Vec<u16>,
    pub down: Vec<u16>,
    pub counts: Counts,
    /// Seconds: each direction's weight, the triangles (both passes when
    /// pruned), the rounding.
    pub seconds: [f64; 3],
}

/// Customizes `profile` on `h` in the current rayon pool, and rounds down to
/// u16. Does not require downward topology (`Down`).
pub fn customize_basic(g: &Graph, h: &Hierarchy, profile: &Profile) -> Customized {
    customize_basic_until(g, h, profile, &|| false).expect("never stopped")
}

/// [`customize_basic`], polling `stop` cooperatively during customization:
/// `None` once it says stop (the server's customizer).
pub fn customize_basic_until(g: &Graph, h: &Hierarchy, profile: &Profile, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_inner(g, h, profile, false, None, stop)
}

/// [`customize_basic_until`], reusing precomputed [`customize::TopologyPrep`]
/// across multiple profiles on the same hierarchy, with optional dominance
/// pruning (`prune`).
pub fn customize_basic_with_prep(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    prune: bool,
    prep: &customize::TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    customize_inner(g, h, profile, prune, Some(prep), stop)
}

/// Customizes `profile` on `h` (with its downward lists) in the current
/// rayon pool, and rounds down to u16.
pub fn customize(g: &Graph, h: &Hierarchy, _down: &Down, profile: &Profile) -> Customized {
    customize_basic(g, h, profile)
}

/// `customize`, polling `stop` cooperatively during customization: None once
/// it says stop (the server's customizer).
pub fn customize_until(g: &Graph, h: &Hierarchy, _down: &Down, profile: &Profile, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_basic_until(g, h, profile, stop)
}

/// `customize_until`; with `prune`, every direction a cheaper way through
/// higher junctions beats is stored as no way (`customize::pruned_until`),
/// polling `stop` cooperatively on the pass back down too.
///
/// Off by default: on Missouri it drops 20-30% of the finite directions
/// for about 1.85 times the triangles' time, but the potentials and routes
/// are the same and a query is no faster for it. A query still reads every
/// upward arc of each junction it climbs through (their potentials just
/// worked out, in cache), so a direction stored as no way saves only an
/// add and a compare. What it is for: a format that leaves dropped arcs out.
pub fn customize_with(g: &Graph, h: &Hierarchy, _down: &Down, profile: &Profile, prune: bool, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_inner(g, h, profile, prune, None, stop)
}

/// `customize_with`, reusing precomputed [`customize::TopologyPrep`] across
/// multiple profiles on the same hierarchy.
pub fn customize_with_prep(
    g: &Graph,
    h: &Hierarchy,
    _down: &Down,
    profile: &Profile,
    prune: bool,
    prep: &customize::TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    customize_inner(g, h, profile, prune, Some(prep), stop)
}

fn customize_inner(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    prune: bool,
    prep: Option<&customize::TopologyPrep>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    assert!(!profile.turn_split || profile.least_turn, "turn_split requires least_turn");
    assert!(
        !(profile.params.is_car() && profile.least_turn) || profile.car_knobs == Some(*crate::car::knobs()),
        "car least_turn profile car_knobs must match active car::knobs()"
    );
    let t = Instant::now();
    let w = direction_weights_with_split(&profile.metric(g), profile.least_turn, profile.turn_split);
    let weights_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let j = Junctions::of(g);
    let (exact, pruned) = {
        let owned_prep;
        let prep = match prep {
            Some(p) => p,
            None => {
                owned_prep = customize::TopologyPrep::new(h);
                &owned_prep
            }
        };
        if prune {
            customize::pruned_basic_until_with_prep(h, &j, &w, customize::HEAVY_TRIANGLES, prep, stop)?
        } else {
            (customize::exact_basic_until_with_prep(h, &j, &w, customize::HEAVY_TRIANGLES, prep, stop)?, 0)
        }
    };
    drop(w);
    let triangles_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let (up, down, mut counts) = encode_all(&exact);
    counts.pruned = pruned;
    drop(exact);
    Some(Customized {
        up,
        down,
        counts,
        seconds: [weights_s, triangles_s, t.elapsed().as_secs_f64()],
    })
}

/// Writes a weights file; returns its size in bytes. `meta` gains the
/// format, the profile and its key, the stamp and the counts.
pub fn write(path: &Path, g: &Graph, hierarchy_id: &str, profile: &Profile, c: &Customized, meta: &Value) -> Result<u64> {
    ensure!(c.up.len() == c.down.len(), "up and down of different lengths");
    let mut meta = meta.clone();
    meta["format"] = FORMAT.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["stamp"] = stamp_for_profile(g, hierarchy_id, profile.params.depends_on_character());
    // The private-street rule customized under, for `rider_ends::rule`.
    meta["rider_ends"] = if profile.opened {
        json!({"rules": crate::rider_ends::RULES})
    } else {
        Value::Null
    };
    meta["encoding"] = "u16 rounded down: steps of 2^-10 below 2, then 5-bit exponent over 11-bit mantissa; 65535 no way".into();
    meta["arcs"] = c.up.len().into();
    meta["counts"] = serde_json::to_value(c.counts)?;
    let meta = serde_json::to_vec(&meta)?;
    crate::sections::write_atomic(
        path,
        MAGIC,
        &[
            ("graph_id", &g.graph_id),
            ("up", bytemuck::cast_slice(&c.up)),
            ("down", bytemuck::cast_slice(&c.down)),
            ("meta", &meta),
        ],
    )
}

/// A weights file, safely mapped (each `ArcWeights` owns its `Arc<Mmap>`).
pub struct Loaded {
    pub up: ArcWeights,
    pub down: ArcWeights,
    pub meta: Value,
}

/// Reads a weights file made for `g` and the hierarchy with id
/// `hierarchy_id` and `arcs` arcs, mapped in place; refuses one of another
/// format, map or hierarchy, with the reason. A file made under older
/// weights is never used as a looser bound: a stale one can overestimate.
pub fn load(path: &Path, g: &Graph, hierarchy_id: &str, arcs: usize) -> Result<Loaded> {
    let secs = MappedSections::open(path, MAGIC)?;
    let graph_id = secs.get("graph_id").context("no graph_id")?;
    ensure!(
        graph_id == g.graph_id,
        "{} was customized for another map or hierarchy (graph_id mismatch); run `sidewinder hierarchy --customize` again",
        path.display()
    );
    let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?)?;
    if meta["format"] != FORMAT {
        bail!("{} is weights format {}, not {FORMAT}", path.display(), meta["format"]);
    }
    let params: Params = serde_json::from_value(meta["key"]["params"].clone()).context("weights meta key has no parameters")?;
    if meta["stamp"] != stamp_for_profile(g, hierarchy_id, params.depends_on_character()) {
        bail!(
            "{} was customized for another map or hierarchy (or weights version, areas, or character sidecar changed); run `sidewinder hierarchy --customize` again",
            path.display()
        );
    }
    let up = secs.slice::<u16>("up").with_context(|| format!("reading {}", path.display()))?;
    let down = secs.slice::<u16>("down").with_context(|| format!("reading {}", path.display()))?;
    let a = arcs;
    ensure!(
        up.len() == a && down.len() == a && meta["arcs"] == a,
        "{}: weights of the wrong sizes",
        path.display()
    );
    Ok(Loaded {
        up: ArcWeights::U16(up),
        down: ArcWeights::U16(down),
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every code stands for a value no greater than what it was made from
    /// and within its step; codes rise with values; the ends hold.
    #[test]
    fn u16_rounds_down_within_a_step() {
        let mut values = vec![
            0.0,
            1e-9,
            0.25,
            1.0 / 1024.0,
            1.999,
            2.0,
            2.0005,
            3.7,
            1000.0,
            65_535.9,
            1e6,
            3.3e7,
            4.0e9,
            4.29e9,
        ];
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // Log-uniform from 2^-12 to 2^32.
            values.push(2f64.powf((x >> 11) as f64 / (1u64 << 53) as f64 * 44.0 - 12.0));
        }
        let mut last = (0.0f64, 0u16);
        values.sort_by(f64::total_cmp);
        for v in values {
            let (c, saturated) = encode(v);
            let d = f64::from(decode(c));
            assert!(!saturated && c != NO_WAY, "{v}");
            assert!(d <= v && v - d < step(c), "{v}: {c} stands for {d}");
            assert!(c >= last.1, "{v} after {}", last.0);
            last = (v, c);
            // The code for exactly what a code stands for is that code.
            assert_eq!(encode(d).0, c, "{v}");
        }
        assert_eq!(encode(f64::INFINITY), (NO_WAY, false));
        assert_eq!(decode(NO_WAY), INF);
        assert_eq!(encode(1e10), (MAX, true));
        assert_eq!(encode(f64::from(decode(MAX)) * 1.0001), (MAX, false));
        assert_eq!(encode(f64::from(decode(MAX)) * 1.001), (MAX, true));
        assert!(f64::from(decode(MAX)) > 4.2e9);
        assert_eq!(decode(0), 0.0);
        assert_eq!(decode(2048), 2.0);
    }

    /// Decoding by selects is decoding, every code.
    #[test]
    fn decode_select_is_decode() {
        for c in 0..=u16::MAX {
            assert_eq!(decode_select(c).to_bits(), decode(c).to_bits(), "{c}");
        }
    }

    #[test]
    fn mix2_rounds_down_and_never_produces_nan() {
        let less = 1.0 - 1e-4;
        for c in [1e-6f64, 0.01, 1.0 / 7.0, 0.333_333_333, 0.5, 0.857_142_857, 1.0 - 1e-6] {
            let c0 = super::super::customize::f32_down((1.0 - c) * less);
            let c1 = super::super::customize::f32_down(c * less);
            assert!(c0 > 1e-30 && c1 > 1e-30);
            // NO_WAY handling: never NaN, always INF.
            assert_eq!(mix2(NO_WAY, NO_WAY, [c0, c1]), INF);
            assert_eq!(mix2(NO_WAY, 0, [c0, c1]), INF);
            assert_eq!(mix2(0, NO_WAY, [c0, c1]), INF);
            assert_eq!(mix2(NO_WAY, MAX, [c0, c1]), INF);
            assert_eq!(mix2(MAX, NO_WAY, [c0, c1]), INF);
            // Zero and MAX boundary codes.
            assert_eq!(mix2(0, 0, [c0, c1]), 0.0);
            let max_mix = mix2(MAX, MAX, [c0, c1]);
            assert!(max_mix.is_finite() && f64::from(max_mix) <= f64::from(decode(MAX)));
            // Sweeping diverse pairs: mix2 <= exact f64 convex combination.
            let sample_codes = [0u16, 1, 10, 512, 2047, 2048, 2049, 4096, 10_000, 30_000, 60_000, MAX];
            for &a0 in &sample_codes {
                for &a1 in &sample_codes {
                    let got = f64::from(mix2(a0, a1, [c0, c1]));
                    let exact = (1.0 - c) * f64::from(decode(a0)) + c * f64::from(decode(a1));
                    assert!(got <= exact, "c={c} a0={a0} a1={a1}: got {got} > exact {exact}");
                }
            }
        }
    }

    #[test]
    fn encode_all_matches_scalar_reference() {
        // Empty input.
        let (up, down, counts) = encode_all(&[]);
        assert!(up.is_empty() && down.is_empty());
        assert_eq!(counts, Counts::default());

        // Multi-chunk input spanning zero, sub-2, normal, MAX, saturated, and INF.
        let samples = [0.0, 1e-9, 0.5, 1.9999, 2.0, 42.75, 1e6, 4.29e9, 1e10, f64::INFINITY];
        let n = 16_384 * 2 + 777;
        let w: Vec<[f64; 2]> = (0..n).map(|i| [samples[i % samples.len()], samples[(i * 3 + 1) % samples.len()]]).collect();
        let (up, down, counts) = encode_all(&w);
        let mut ref_up = Vec::with_capacity(n);
        let mut ref_down = Vec::with_capacity(n);
        let mut ref_none = 0u64;
        let mut ref_sat = 0u64;
        for a in &w {
            let (cu, su) = encode(a[0]);
            let (cd, sd) = encode(a[1]);
            ref_up.push(cu);
            ref_down.push(cd);
            ref_none += u64::from(cu == NO_WAY) + u64::from(cd == NO_WAY);
            ref_sat += u64::from(su) + u64::from(sd);
        }
        assert_eq!(up, ref_up);
        assert_eq!(down, ref_down);
        assert_eq!(
            counts,
            Counts {
                none: ref_none,
                saturated: ref_sat,
                pruned: 0,
            }
        );
    }

    #[test]
    fn stamp_of_caches_and_matches_raw_edge_area_digest() {
        let mut g = Graph::empty();
        g.edge_area = &[1u8, 2, 3, 4, 5];
        let expected = crate::sha256::hex(&crate::sha256::digest(g.edge_area)[..16]);
        let h1 = g.edge_area_hash();
        assert_eq!(h1.as_ref(), expected);
        assert!(matches!(h1, std::borrow::Cow::Borrowed(_)));

        let s1 = stamp_of(&g, "hier-id");
        let s2 = stamp_of(&g, "hier-id");
        assert_eq!(s1["areas_hash"], expected);
        assert_eq!(s1, s2);
        assert!(matches!(g.edge_area_hash(), std::borrow::Cow::Borrowed(_)));

        // Direct replacement of `edge_area` never serves a stale digest.
        g.edge_area = &[9u8, 8, 7];
        let expected2 = crate::sha256::hex(&crate::sha256::digest(g.edge_area)[..16]);
        assert_ne!(expected, expected2);
        assert_eq!(stamp_of(&g, "hier-id")["areas_hash"], expected2);
        assert!(matches!(g.edge_area_hash(), std::borrow::Cow::Owned(_)));
    }
}
