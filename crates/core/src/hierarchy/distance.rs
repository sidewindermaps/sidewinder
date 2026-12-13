//! Universal symmetric physical-distance hierarchy (`SWDIST01`, `<hier>.dist`):
//! one `u16` downward-rounded physical length per arc on the shared `SWHIER04`
//! junction topology.
//!
//! Because physical street lengths are undirected (`up == down`), this sidecar
//! stores a single `len` array (2 bytes/arc, half the size of `SWWGHT04`) and
//! wraps it in [`Potentials`] sharing the same mapped slice for both `up` and
//! `down`. It provides:
//! 1. True network-distance lower bounds inside `Search::route_inner` for custom
//!    profiles and un-pooled profiles (upgrading straight-line haversine across
//!    rivers, bays, interstates, rail yards, and coastlines).
//! 2. Sub-millisecond exact distance lower-bound proofs in
//!    `plan::distance::longer_than` via bidirectional elimination-tree search.

use super::customize::{HEAVY_TRIANGLES, Potentials, TopologyPrep};
use super::weights::{self, ArcWeights};
use super::{Down, Hierarchy, Junctions};
use crate::cost::{Metric, Params};
use crate::geo::haversine;
use crate::graph::{Graph, NONE};
use crate::search::{SearchControl, Snap};
use crate::sections::{MappedSections, MappedSlice};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Instant;

/// A physical-distance hierarchy file: `graph_id` (16 bytes), `len` (`u16` per
/// arc in `SWHIER04` arc order), and `meta` JSON, as named sections.
pub const MAGIC: &[u8; 8] = b"SWDIST01";
/// Bump when a section changes shape or the encoding changes.
pub const FORMAT: u32 = 1;
/// Version of the `rider` stretch-inclusion predicate (`cost::rider_stretch_possible`).
pub const RIDER_SCOPE_VERSION: u32 = 1;

/// Conservative multiplier applied to `lower_bound` results, matching
/// `plan::distance::SCALE` to absorb any `f64` sum or haversine rounding.
pub const LOWER_BOUND_SCALE: f64 = 0.99999;

/// A junction with this many downward arcs or more is checked for parallel
/// triangle pulling, matching `customize::basic`.
const HEAVY_ARCS: usize = 32;

/// Which stretches of the graph are included in the physical-distance hierarchy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Every stretch in the graph (admissible for every mode: bike, walk, car).
    All,
    /// Only stretches usable by at least one non-car profile (bike, walk,
    /// scofflaw/alleycat, or opened private streets). Excludes car-only
    /// motorways/ramps; strictly inadmissible for `car` metrics.
    Rider,
}

impl Scope {
    /// Default scope for `sidewinder hierarchy --distance`.
    pub const DEFAULT: Scope = Scope::Rider;

    pub const fn as_str(self) -> &'static str {
        match self {
            Scope::All => "all",
            Scope::Rider => "rider",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "all" => Ok(Scope::All),
            "rider" => Ok(Scope::Rider),
            other => bail!("unknown distance hierarchy scope {other:?}: expected \"all\" or \"rider\""),
        }
    }

    /// Whether a distance hierarchy built with this scope is strictly admissible
    /// for routes under `p`.
    #[inline]
    pub fn admits_params(self, p: &Params) -> bool {
        match self {
            Scope::All => true,
            Scope::Rider => !p.is_car(),
        }
    }

    /// Whether a distance hierarchy built with this scope is strictly admissible
    /// for routes under `m`.
    #[inline]
    pub fn admits_metric(self, m: &Metric) -> bool {
        match self {
            Scope::All => true,
            Scope::Rider => !m.is_car(),
        }
    }
}

/// Where the physical-distance sidecar lives beside a hierarchy: `<hier>.dist`.
pub fn path_for(hierarchy: &Path) -> PathBuf {
    let mut p = hierarchy.as_os_str().to_owned();
    p.push(".dist");
    PathBuf::from(p)
}

/// Stamp verified when loading `<hier>.dist`: ties the sidecar to the exact
/// graph, hierarchy topology, and scope semantics.
pub fn stamp_of(g: &Graph, hierarchy_id: &str, scope: Scope) -> Value {
    let mut stamp = json!({
        "graph_id": g.graph_id_hex(),
        "hierarchy": hierarchy_id,
        "scope": scope.as_str(),
    });
    if scope == Scope::Rider {
        stamp["rider_scope_version"] = RIDER_SCOPE_VERSION.into();
        stamp["rider_ends_rules"] = crate::rider_ends::RULES.into();
    }
    stamp
}

/// Counts recorded during `u16` encoding of the undirected arc lengths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Counts {
    /// Arcs with no finite path in `scope` (`weights::NO_WAY`).
    pub none: u64,
    /// Arcs whose length exceeded `weights::MAX` (~4.29e9 m) and clamped down.
    pub saturated: u64,
    /// Stretches excluded by `scope` (always 0 for `Scope::All`).
    pub excluded_stretches: u64,
}

/// Symmetric physical-distance customization output and timing breakdown.
pub struct Customized {
    pub len: Vec<u16>,
    pub scope: Scope,
    pub counts: Counts,
    /// Seconds: `[stretch lengths, symmetric triangles, u16 rounding]`.
    pub seconds: [f64; 3],
}

/// Encodes symmetric `f64` arc distances down to `u16` (`weights::encode`) in
/// parallel, returning `(codes, none_count, saturated_count)`.
fn encode_symmetric(w: &[AtomicU64]) -> (Vec<u16>, u64, u64) {
    const CHUNK: usize = 16_384;
    let n = w.len();
    let mut len = vec![0u16; n];
    let (none, saturated) = w
        .par_chunks(CHUNK)
        .zip(len.par_chunks_mut(CHUNK))
        .map(|(ws, out)| {
            let mut none = 0u64;
            let mut saturated = 0u64;
            for (src, dst) in ws.iter().zip(out.iter_mut()) {
                let v = f64::from_bits(src.load(AtomicOrdering::Relaxed));
                let (code, sat) = weights::encode(v);
                debug_assert!(code == weights::NO_WAY || f64::from(weights::decode(code)) <= v);
                *dst = code;
                none += u64::from(code == weights::NO_WAY);
                saturated += u64::from(sat);
            }
            (none, saturated)
        })
        .reduce(|| (0, 0), |(n1, s1), (n2, s2)| (n1 + n2, s1 + s2));
    (len, none, saturated)
}

/// Symmetric basic CCH customization: one `AtomicU64` per arc (half the builder
/// RAM of directed `customize::basic`), pulling lower triangles `z < x < y`
/// level by level from leaves to roots.
fn basic_symmetric(
    h: &Hierarchy,
    down: &Down,
    j: &Junctions,
    stretch_len: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<AtomicU64>> {
    let n = h.n_states();
    assert_eq!(n, j.n_junctions(), "a hierarchy of {n} for {} junctions", j.n_junctions());
    assert_eq!(prep.junction.len(), n, "topology prep size mismatch");
    assert_eq!(prep.level_items.len(), n, "topology prep level items mismatch");
    assert!(
        !prep.level_first.is_empty() && prep.level_first[0] == 0 && *prep.level_first.last().unwrap() as usize == n,
        "topology prep level bounds mismatch"
    );
    assert_eq!(stretch_len.len(), j.n_stretches());

    let junction = &prep.junction;
    let first = &prep.level_first;
    let items = &prep.level_items;
    let inf_bits = f64::INFINITY.to_bits();
    let w: Vec<AtomicU64> = (0..h.n_arcs()).map(|_| AtomicU64::new(inf_bits)).collect();
    let load = |idx: usize| -> f64 { f64::from_bits(w[idx].load(AtomicOrdering::Relaxed)) };

    let pull = |up: &[u32], z: u32, zx: u32, into: &mut [f64]| {
        let z_x = load(zx as usize);
        if z_x == f64::INFINITY {
            return;
        }
        let end = h.up_first[z as usize + 1] as usize;
        let mut k = 0;
        for zy in zx as usize + 1..end {
            let y = h.up_head[zy];
            k += up[k..].partition_point(|&t| t < y);
            if k >= up.len() || up[k] != y {
                continue;
            }
            let z_y = load(zy);
            into[k] = into[k].min(z_x + z_y);
        }
    };

    for l in 0..first.len() - 1 {
        if stop() {
            return None;
        }
        let level = &items[first[l] as usize..first[l + 1] as usize];
        level.par_iter().for_each_init(Vec::new, |own, &x| {
            let (lo, hi) = (h.up_first[x as usize] as usize, h.up_first[x as usize + 1] as usize);
            own.clear();
            own.resize(hi - lo, f64::INFINITY);
            let up = h.up(x);
            let v = junction[x as usize];
            for &de in j.out_arcs(v) {
                let r = h.rank[j.head(de) as usize];
                if r > x {
                    let len = stretch_len[(de >> 1) as usize];
                    if len.is_finite() {
                        let i = up.binary_search(&r).expect("a stretch missing from the hierarchy");
                        own[i] = own[i].min(f64::from(len));
                    }
                }
            }
            let (dl, dh) = (down.first[x as usize] as usize, down.first[x as usize + 1] as usize);
            let work: usize = if dh - dl < HEAVY_ARCS.min(heavy) {
                0
            } else {
                (dl..dh)
                    .map(|i| h.up_first[down.head[i] as usize + 1] as usize - down.arc[i] as usize - 1)
                    .sum()
            };
            if dh == dl || work < heavy {
                for i in dl..dh {
                    pull(up, down.head[i], down.arc[i], own);
                }
            } else {
                let least = (dl..dh)
                    .into_par_iter()
                    .with_min_len(16)
                    .fold(
                        || vec![f64::INFINITY; up.len()],
                        |mut acc, i| {
                            pull(up, down.head[i], down.arc[i], &mut acc);
                            acc
                        },
                    )
                    .reduce(
                        || vec![f64::INFINITY; up.len()],
                        |mut a, b| {
                            for (a, b) in a.iter_mut().zip(&b) {
                                *a = a.min(*b);
                            }
                            a
                        },
                    );
                for (a, b) in own.iter_mut().zip(&least) {
                    *a = a.min(*b);
                }
            }
            for (dst, &val) in w[lo..hi].iter().zip(own.iter()) {
                dst.store(val.to_bits(), AtomicOrdering::Relaxed);
            }
        });
    }
    Some(w)
}

/// Computes undirected stretch lengths in metres for `scope` (`INF` where excluded).
fn stretch_lengths(g: &Graph, scope: Scope) -> (Vec<f32>, u64) {
    let n = g.n_edges();
    match scope {
        Scope::All => {
            let lens: Vec<f32> = (0..n)
                .into_par_iter()
                .map(|e| {
                    let l = g.edge_len(e);
                    assert!(l.is_finite() && l >= 0.0, "stretch {e} has invalid length {l}");
                    l
                })
                .collect();
            (lens, 0)
        }
        Scope::Rider => {
            let excluded = AtomicU64::new(0);
            let lens: Vec<f32> = (0..n)
                .into_par_iter()
                .map(|e| {
                    if crate::cost::rider_stretch_possible(g, e) {
                        let l = g.edge_len(e);
                        assert!(l.is_finite() && l >= 0.0, "stretch {e} has invalid length {l}");
                        l
                    } else {
                        excluded.fetch_add(1, AtomicOrdering::Relaxed);
                        f32::INFINITY
                    }
                })
                .collect();
            (lens, excluded.into_inner())
        }
    }
}

/// Customizes physical distances on `h` for `scope`.
pub fn customize(g: &Graph, h: &Hierarchy, down: &Down, scope: Scope) -> Customized {
    customize_until(g, h, down, scope, &|| false).expect("never stopped")
}

/// Customizes physical distances on `h` for `scope`, polling `stop` before each level.
pub fn customize_until(g: &Graph, h: &Hierarchy, down: &Down, scope: Scope, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    let prep = TopologyPrep::new(h);
    customize_with_prep(g, h, down, &prep, scope, stop)
}

/// Customizes physical distances on `h` for `scope`, reusing precomputed [`TopologyPrep`].
pub fn customize_with_prep(g: &Graph, h: &Hierarchy, down: &Down, prep: &TopologyPrep, scope: Scope, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_with_heavy(g, h, down, prep, scope, HEAVY_TRIANGLES, stop)
}

#[doc(hidden)]
pub fn customize_with_heavy(
    g: &Graph,
    h: &Hierarchy,
    down: &Down,
    prep: &TopologyPrep,
    scope: Scope,
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    let t = Instant::now();
    let (lens, excluded_stretches) = stretch_lengths(g, scope);
    let weights_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let j = Junctions::of(g);
    let exact = basic_symmetric(h, down, &j, &lens, heavy, prep, stop)?;
    drop(lens);
    let triangles_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let (len, none, saturated) = encode_symmetric(&exact);
    drop(exact);
    let rounding_s = t.elapsed().as_secs_f64();

    Some(Customized {
        len,
        scope,
        counts: Counts {
            none,
            saturated,
            excluded_stretches,
        },
        seconds: [weights_s, triangles_s, rounding_s],
    })
}

/// Atomically writes a `SWDIST01` sidecar file (`<hier>.dist`); returns its size in bytes.
pub fn write(path: &Path, g: &Graph, hierarchy_id: &str, c: &Customized, meta: &Value) -> Result<u64> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT.into();
    meta["scope"] = c.scope.as_str().into();
    meta["hierarchy_id"] = hierarchy_id.into();
    meta["stamp"] = stamp_of(g, hierarchy_id, c.scope);
    meta["encoding"] = "u16 rounded down (metres): steps of 2^-10 below 2, then 5-bit exponent over 11-bit mantissa; 65535 no way".into();
    meta["arcs"] = c.len.len().into();
    meta["counts"] = serde_json::to_value(c.counts)?;
    if meta.get("seconds").is_none() {
        meta["seconds"] = json!({"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2]});
    }
    if meta.get("version").is_none() {
        meta["version"] = env!("CARGO_PKG_VERSION").into();
    }
    let meta_bytes = serde_json::to_vec(&meta)?;
    crate::sections::write_atomic(
        path,
        MAGIC,
        &[("graph_id", &g.graph_id), ("len", bytemuck::cast_slice(&c.len)), ("meta", &meta_bytes)],
    )
}

/// A loaded physical-distance CCH sidecar, sharing a single mapped `u16` length
/// slice for both `up` and `down` inside [`Potentials`].
pub struct DistancePotentials {
    pub scope: Scope,
    pub potentials: Arc<Potentials>,
}

impl DistancePotentials {
    /// Builds an in-memory [`DistancePotentials`] from a [`Customized`] result.
    pub fn from_customized(topology: Arc<Hierarchy>, c: Customized) -> Self {
        assert_eq!(c.len.len(), topology.n_arcs(), "distance weights length mismatch");
        let slice = MappedSlice::from_vec(c.len);
        Self {
            scope: c.scope,
            potentials: Arc::new(Potentials {
                topology,
                up: ArcWeights::U16(slice.clone()),
                down: ArcWeights::U16(slice),
            }),
        }
    }

    /// Whether this distance hierarchy is strictly admissible for `p`.
    #[inline]
    pub fn admits_params(&self, p: &Params) -> bool {
        self.scope.admits_params(p)
    }

    /// Whether this distance hierarchy is strictly admissible for `m`.
    #[inline]
    pub fn admits_metric(&self, m: &Metric) -> bool {
        self.scope.admits_metric(m)
    }

    /// Mapped/owned weight bytes (counts the shared `len` array once: `2 * arcs`).
    pub fn bytes(&self) -> usize {
        self.potentials.up.bytes()
    }

    /// Underlying `Arc<Mmap>` if memory-mapped.
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        self.potentials.up.mapping()
    }
}

/// Loaded `SWDIST01` sidecar and its metadata JSON.
pub struct Loaded {
    pub distance: Arc<DistancePotentials>,
    pub meta: Value,
}

/// Opens, validates, and memory-maps a `SWDIST01` file (`<hier>.dist`).
/// Refuses any file with mismatched magic, `graph_id`, format, `hierarchy_id`,
/// scope, stamp, or arc count.
pub fn load(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>) -> Result<Loaded> {
    let secs = MappedSections::open(path, MAGIC)?;
    let graph_id = secs.get("graph_id").context("no graph_id")?;
    ensure!(
        graph_id == g.graph_id,
        "{} was built for another graph (graph_id mismatch); run `sidewinder hierarchy --distance` again",
        path.display()
    );
    let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?)?;
    if meta["format"] != FORMAT {
        bail!("{} is distance format {}, not {FORMAT}", path.display(), meta["format"]);
    }
    let scope_str = meta["scope"].as_str().with_context(|| format!("{}: missing scope in meta", path.display()))?;
    let scope = Scope::parse(scope_str).with_context(|| format!("{}", path.display()))?;
    if meta["hierarchy_id"].as_str() != Some(hierarchy_id) {
        bail!(
            "{} was built for another hierarchy (hierarchy_id mismatch); run `sidewinder hierarchy --distance` again",
            path.display()
        );
    }
    if meta["stamp"] != stamp_of(g, hierarchy_id, scope) {
        bail!(
            "{} was built for another graph, hierarchy, or scope; run `sidewinder hierarchy --distance` again",
            path.display()
        );
    }
    let len = secs.slice::<u16>("len").with_context(|| format!("reading {}", path.display()))?;
    let arcs = topology.n_arcs();
    ensure!(
        len.len() == arcs && meta["arcs"] == arcs,
        "{}: distance weights of the wrong size ({}, expected {arcs})",
        path.display(),
        len.len()
    );
    let potentials = Arc::new(Potentials {
        topology,
        up: ArcWeights::U16(len.clone()),
        down: ArcWeights::U16(len),
    });
    Ok(Loaded {
        distance: Arc::new(DistancePotentials { scope, potentials }),
        meta,
    })
}

/// Alias for [`load`] (always performs full header, stamp, scope, and length verification).
pub fn load_verified(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>) -> Result<Loaded> {
    load(path, g, hierarchy_id, topology)
}

/// Collects strictly ascending, deduplicated elimination-tree ancestors of the
/// two endpoints of a stretch. In a chordal hierarchy, the higher-ranked
/// endpoint of any original stretch is already an ancestor of the lower-ranked
/// endpoint, so a single parent walk yields the full sorted set with no sort.
fn collect_ancestors(h: &Hierarchy, seeds: [u32; 2]) -> Vec<u32> {
    let (lo, hi) = if seeds[0] <= seeds[1] { (seeds[0], seeds[1]) } else { (seeds[1], seeds[0]) };
    let mut nodes = Vec::with_capacity(256);
    let mut saw_hi = lo == hi;
    let mut x = lo;
    while x != NONE {
        if x == hi {
            saw_hi = true;
        }
        nodes.push(x);
        x = h.parent[x as usize];
    }
    if !saw_hi {
        let mut x = hi;
        while x != NONE {
            nodes.push(x);
            x = h.parent[x as usize];
        }
        nodes.sort_unstable();
        nodes.dedup();
    }
    nodes
}

/// Galloping lower-bound lookup for `target` in sorted `slice[start..]`.
#[inline]
fn gallop(slice: &[u32], start: usize, target: u32) -> usize {
    let n = slice.len();
    if start >= n || slice[start] >= target {
        return start;
    }
    let mut lo = start;
    let mut step = 1usize;
    let mut hi = lo + step;
    while hi < n && slice[hi] < target {
        lo = hi;
        step <<= 1;
        hi = lo.saturating_add(step);
    }
    let end = hi.min(n);
    lo + slice[lo..end].partition_point(|&v| v < target)
}

#[inline]
fn relax_node<W: Copy>(h: &Hierarchy, weights_slice: &[W], decode_w: impl Fn(W) -> Option<f64>, nodes: &[u32], dist: &mut [f64], i: usize, d: f64) {
    let x = nodes[i];
    let first = h.up_first[x as usize] as usize;
    let ups = h.up(x);
    let ws = &weights_slice[first..first + ups.len()];
    let mut j = i + 1;
    for (&y, &w) in ups.iter().zip(ws) {
        let Some(len) = decode_w(w) else {
            continue;
        };
        j = gallop(nodes, j, y);
        if j < nodes.len() && nodes[j] == y {
            let cand = d + len;
            if cand < dist[j] {
                dist[j] = cand;
            }
            j += 1;
        }
    }
}

/// Bidirectional lockstep elimination-tree search in ascending rank order:
/// once both sides meet at `best`, any ancestor with `d >= best` is pruned
/// without scanning its high-degree upward arcs.
#[allow(clippy::too_many_arguments)]
fn meet_bidirectional<W: Copy>(
    h: &Hierarchy,
    weights_slice: &[W],
    decode_w: impl Fn(W) -> Option<f64> + Copy,
    fwd_nodes: &[u32],
    fwd_dist: &mut [f64],
    bwd_nodes: &[u32],
    bwd_dist: &mut [f64],
    settled: &mut usize,
    mut work: Option<&mut crate::search::WorkBatch<'_>>,
) -> Option<f64> {
    let (mut fi, mut bi) = (0usize, 0usize);
    let mut best = f64::INFINITY;
    while fi < fwd_nodes.len() || bi < bwd_nodes.len() {
        let fn_rank = fwd_nodes.get(fi).copied().unwrap_or(u32::MAX);
        let bn_rank = bwd_nodes.get(bi).copied().unwrap_or(u32::MAX);
        let rank = fn_rank.min(bn_rank);
        let on_fwd = fn_rank == rank;
        let on_bwd = bn_rank == rank;
        if on_fwd && on_bwd {
            let sum = fwd_dist[fi] + bwd_dist[bi];
            if sum < best {
                best = sum;
            }
        }
        if on_fwd {
            let d = fwd_dist[fi];
            if d < best {
                if let Some(ref mut w) = work
                    && w.settle(*settled).is_some()
                {
                    return None;
                }
                *settled += 1;
                relax_node(h, weights_slice, decode_w, fwd_nodes, fwd_dist, fi, d);
            }
            fi += 1;
        }
        if on_bwd {
            let d = bwd_dist[bi];
            if d < best {
                if let Some(ref mut w) = work
                    && w.settle(*settled).is_some()
                {
                    return None;
                }
                *settled += 1;
                relax_node(h, weights_slice, decode_w, bwd_nodes, bwd_dist, bi, d);
            }
            bi += 1;
        }
    }
    Some(best)
}

/// Computes a provably conservative lower bound (in metres) on the shortest
/// path length between `a` and `b` in `dist.scope`, using bidirectional
/// elimination-tree search on the symmetric `SWDIST01` hierarchy.
///
/// Returns `(Some(bound_m), settled)` on completion (`bound_m == f64::INFINITY`
/// when `a` and `b` are disconnected in `dist.scope`), or `(None, settled)` when
/// `a.edge == b.edge`, coordinates are non-finite, or `control` stops the search.
pub fn lower_bound(dist: &DistancePotentials, g: &Graph, a: &Snap, b: &Snap, control: Option<&SearchControl>) -> (Option<f64>, usize) {
    if a.edge == b.edge {
        return (None, 0);
    }
    if let Some(c) = control
        && c.stop(0).is_some()
    {
        return (None, 0);
    }
    let (fa, ta) = (g.edge_from(a.edge as usize), g.edge_to(a.edge as usize));
    let (fb, tb) = (g.edge_from(b.edge as usize), g.edge_to(b.edge as usize));
    let da_f = haversine(a.point, g.coord(fa));
    let da_t = haversine(a.point, g.coord(ta));
    let db_f = haversine(b.point, g.coord(fb));
    let db_t = haversine(b.point, g.coord(tb));
    if !(da_f.is_finite() && da_t.is_finite() && db_f.is_finite() && db_t.is_finite()) {
        return (None, 0);
    }

    let h = &*dist.potentials.topology;
    let fwd_nodes = collect_ancestors(h, [h.rank[fa as usize], h.rank[ta as usize]]);
    let bwd_nodes = collect_ancestors(h, [h.rank[fb as usize], h.rank[tb as usize]]);
    let mut fwd_dist = vec![f64::INFINITY; fwd_nodes.len()];
    let mut bwd_dist = vec![f64::INFINITY; bwd_nodes.len()];
    for (v, d0) in [(fa, da_f), (ta, da_t)] {
        if let Ok(idx) = fwd_nodes.binary_search(&h.rank[v as usize]) {
            fwd_dist[idx] = fwd_dist[idx].min(d0);
        }
    }
    for (v, d0) in [(fb, db_f), (tb, db_t)] {
        if let Ok(idx) = bwd_nodes.binary_search(&h.rank[v as usize]) {
            bwd_dist[idx] = bwd_dist[idx].min(d0);
        }
    }

    let mut settled = 0usize;
    let mut batch = control.map(SearchControl::batch);
    let best = match &dist.potentials.up {
        ArcWeights::U16(codes) => {
            let s = codes.as_slice();
            let dec = |c: u16| (c != weights::NO_WAY).then(|| f64::from(weights::decode(c)));
            meet_bidirectional(h, s, dec, &fwd_nodes, &mut fwd_dist, &bwd_nodes, &mut bwd_dist, &mut settled, batch.as_mut())
        }
        ArcWeights::F32(vals) => {
            let dec = |v: f32| v.is_finite().then(|| f64::from(v));
            meet_bidirectional(h, vals, dec, &fwd_nodes, &mut fwd_dist, &bwd_nodes, &mut bwd_dist, &mut settled, batch.as_mut())
        }
    };
    drop(batch);
    let Some(best) = best else {
        return (None, settled);
    };
    let bound = if best.is_finite() { best * LOWER_BOUND_SCALE } else { f64::INFINITY };
    (Some(bound), settled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{OrderParams, junction_hierarchy, junction_order, stamp_of as hier_stamp_of};
    use crate::kinds::RoadClass;
    use crate::search::potential::Query;
    use crate::test_support::Network;
    use std::cmp::Ordering;
    use std::collections::BinaryHeap;

    struct Rng(u32);
    impl Rng {
        fn next(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 % n
        }
    }

    fn grid_with_motorway(seed: u32, side: u32) -> Graph {
        let mut rng = Rng(seed);
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| {
                let (x, y) = ((i % side) as i32, (i / side) as i32);
                [-900_000_000 + x * 4500 + rng.next(900) as i32, 380_000_000 + y * 3500 + rng.next(900) as i32]
            })
            .collect();
        let mut n = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = y * side + x;
                if x + 1 < side && rng.next(9) != 0 {
                    let s = n.edge(a, a + 1);
                    // Car-only motorway bridge across the middle column.
                    if x == side / 2 && y > 0 && y + 1 < side {
                        s.way.road_class = RoadClass::Motorway as u8;
                        s.way.flags = 0;
                        s.way.foot = 0;
                        s.way.bike_priority = 0.0;
                    }
                }
                if y + 1 < side && rng.next(9) != 0 {
                    n.edge(a, a + side);
                }
            }
        }
        n.build()
    }

    fn dijkstra_dist(g: &Graph, scope: Scope, a: &Snap, b: &Snap) -> f64 {
        #[derive(Clone, Copy)]
        struct Entry(f64, u32);
        impl PartialEq for Entry {
            fn eq(&self, o: &Self) -> bool {
                self.0 == o.0
            }
        }
        impl Eq for Entry {}
        impl PartialOrd for Entry {
            fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
                Some(self.cmp(o))
            }
        }
        impl Ord for Entry {
            fn cmp(&self, o: &Self) -> Ordering {
                o.0.total_cmp(&self.0)
            }
        }
        let mut dist = vec![f64::INFINITY; g.n_nodes()];
        let mut heap = BinaryHeap::new();
        for v in [g.edge_from(a.edge as usize), g.edge_to(a.edge as usize)] {
            let d = haversine(a.point, g.coord(v));
            if d < dist[v as usize] {
                dist[v as usize] = d;
                heap.push(Entry(d, v));
            }
        }
        while let Some(Entry(d, v)) = heap.pop() {
            if d > dist[v as usize] {
                continue;
            }
            for &de in g.out_arcs(v) {
                let e = (de >> 1) as usize;
                if scope == Scope::Rider && !crate::cost::rider_stretch_possible(g, e) {
                    continue;
                }
                let u = g.head(de);
                let nd = d + f64::from(g.edge_len(e));
                if nd < dist[u as usize] {
                    dist[u as usize] = nd;
                    heap.push(Entry(nd, u));
                }
            }
        }
        let fb = g.edge_from(b.edge as usize);
        let tb = g.edge_to(b.edge as usize);
        (dist[fb as usize] + haversine(b.point, g.coord(fb))).min(dist[tb as usize] + haversine(b.point, g.coord(tb)))
    }

    fn snap_at(g: &Graph, edge: u32, frac: f64) -> Snap {
        let a = g.coord(g.edge_from(edge as usize));
        let b = g.coord(g.edge_to(edge as usize));
        Snap {
            edge,
            frac,
            point: [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac],
            seg: 0,
            dist_m: 0.0,
            original: None,
        }
    }

    #[test]
    fn roundtrip_and_admissibility_for_all_and_rider_scopes() {
        let g = grid_with_motorway(0x1357_2468, 10);
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = h.down();
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, ord);

        let dir = std::env::temp_dir().join(format!("sidewinder-dist-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hier = dir.join("town.swmap.hier");
        h.write_with_down(&down, &hier, &json!({"graph": hier_stamp_of(&g)})).unwrap();

        let mut rng = Rng(0x9876_5432);
        let pairs: Vec<(Snap, Snap)> = (0..100)
            .map(|_| {
                let e1 = rng.next(g.n_edges() as u32);
                let mut e2 = rng.next(g.n_edges() as u32);
                if e2 == e1 {
                    e2 = (e1 + 1) % g.n_edges() as u32;
                }
                (snap_at(&g, e1, rng.next(11) as f64 / 10.0), snap_at(&g, e2, rng.next(11) as f64 / 10.0))
            })
            .collect();

        for scope in [Scope::All, Scope::Rider] {
            let c_heavy = customize_with_heavy(&g, &h, &down, &prep, scope, 0, &|| false).unwrap();
            let c_norm = customize_with_prep(&g, &h, &down, &prep, scope, &|| false).unwrap();
            assert_eq!(c_heavy.len, c_norm.len, "heavy parallel path matches scalar path ({scope:?})");
            if scope == Scope::Rider {
                assert!(c_norm.counts.excluded_stretches > 0, "motorway stretches must be excluded in rider scope");
            } else {
                assert_eq!(c_norm.counts.excluded_stretches, 0);
            }

            let path = path_for(&hier);
            let bytes = write(&path, &g, &id, &c_norm, &json!({})).unwrap();
            assert!(bytes > (c_norm.len.len() * 2) as u64);

            let loaded = load_verified(&path, &g, &id, h.clone()).unwrap();
            assert_eq!(loaded.distance.scope, scope);
            assert_eq!(loaded.distance.bytes(), h.n_arcs() * 2);

            // Wrong hierarchy id is refused.
            assert!(load_verified(&path, &g, "0000000000000000", h.clone()).is_err());

            // Verify lower_bound <= exact Dijkstra distance and within 0.1% on all 100 pairs.
            for (idx, (a, b)) in pairs.iter().enumerate() {
                let exact = dijkstra_dist(&g, scope, a, b);
                let (got, settled) = lower_bound(&loaded.distance, &g, a, b, None);
                let got = got.expect("distinct edges");
                assert!(settled > 0);
                if exact.is_finite() {
                    assert!(got <= exact, "{scope:?} pair {idx}: lower_bound {got} > exact {exact}");
                    assert!(got >= exact * 0.998 - 0.1, "{scope:?} pair {idx}: lower_bound {got} too loose vs exact {exact}");
                } else {
                    assert!(!got.is_finite(), "{scope:?} pair {idx}: disconnected must return INF, got {got}");
                }
            }

            // Verify Query::prepare / get via shared Potentials matches symmetric distances.
            let mut q = Query::default();
            let target = 0u32;
            q.prepare(&loaded.distance.potentials, &[(target, 0.0)]);
            assert_eq!(q.get(&loaded.distance.potentials, target), 0.0);
        }

        // Scope enforcement on Metric::with_dist_potential.
        let dist_rider = Arc::new(DistancePotentials::from_customized(
            h.clone(),
            customize_with_prep(&g, &h, &down, &prep, Scope::Rider, &|| false).unwrap(),
        ));
        let dist_all = Arc::new(DistancePotentials::from_customized(
            h.clone(),
            customize_with_prep(&g, &h, &down, &prep, Scope::All, &|| false).unwrap(),
        ));
        let m_car = Metric::lazy(&g, Params::builtin("car", None).unwrap());
        let m_bike = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
        assert!(m_car.clone().with_dist_potential(Some(dist_rider.clone())).dist_potential.is_none());
        assert!(m_car.with_dist_potential(Some(dist_all.clone())).dist_potential.is_some());
        assert!(m_bike.clone().with_dist_potential(Some(dist_rider.clone())).dist_potential.is_some());
        assert!(m_bike.with_dist_potential(Some(dist_all.clone())).dist_potential.is_some());

        // Corrupt/mismatched file checks: bad magic, wrong format, wrong scope, wrong arcs.
        let bad_path = dir.join("bad.hier.dist");
        std::fs::write(&bad_path, b"NOTADIST12345678").unwrap();
        assert!(load(&bad_path, &g, &id, h.clone()).is_err());

        let bad_meta = serde_json::to_vec(&json!({
            "format": 99,
            "scope": "rider",
            "hierarchy_id": id,
            "stamp": stamp_of(&g, &id, Scope::Rider),
            "arcs": h.n_arcs(),
        }))
        .unwrap();
        let zeros = vec![0u16; h.n_arcs()];
        crate::sections::write_atomic(
            &bad_path,
            MAGIC,
            &[("graph_id", &g.graph_id), ("len", bytemuck::cast_slice(&zeros)), ("meta", &bad_meta)],
        )
        .unwrap();
        assert!(load(&bad_path, &g, &id, h.clone()).is_err());

        let bad_scope = serde_json::to_vec(&json!({
            "format": FORMAT,
            "scope": "unknown",
            "hierarchy_id": id,
            "stamp": stamp_of(&g, &id, Scope::Rider),
            "arcs": h.n_arcs(),
        }))
        .unwrap();
        crate::sections::write_atomic(
            &bad_path,
            MAGIC,
            &[("graph_id", &g.graph_id), ("len", bytemuck::cast_slice(&zeros)), ("meta", &bad_scope)],
        )
        .unwrap();
        assert!(load(&bad_path, &g, &id, h.clone()).is_err());

        let mut wrong_gid = g.graph_id;
        wrong_gid[0] ^= 0xFF;
        let ok_meta = serde_json::to_vec(&json!({
            "format": FORMAT,
            "scope": "rider",
            "hierarchy_id": id,
            "stamp": stamp_of(&g, &id, Scope::Rider),
            "arcs": h.n_arcs(),
        }))
        .unwrap();
        crate::sections::write_atomic(
            &bad_path,
            MAGIC,
            &[("graph_id", &wrong_gid), ("len", bytemuck::cast_slice(&zeros)), ("meta", &ok_meta)],
        )
        .unwrap();
        assert!(load(&bad_path, &g, &id, h.clone()).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_integration_widening_staged_and_capped_stay_exact() {
        use crate::cost::Overlay;
        use crate::hierarchy::Pool;
        use crate::pass::Passes;
        use crate::plan;
        use crate::preferences;
        use crate::search::Search;

        let g = grid_with_motorway(0x4242_1337, 10);
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = h.down();
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, ord);

        let dir = std::env::temp_dir().join(format!("sidewinder-dist-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hier = dir.join("town.swmap.hier");
        h.write_with_down(&down, &hier, &json!({"graph": hier_stamp_of(&g)})).unwrap();

        let safer = Params::builtin("safer", None).unwrap();
        let direct = Params::builtin("direct", None).unwrap();
        for (name, p) in [("safer", &safer), ("direct", &direct)] {
            let prof = weights::Profile::of(&g, name, p);
            let c = weights::customize_with_prep(&g, &h, &down, &prof, false, &prep, &|| false).unwrap();
            weights::write(&weights::path_for(&hier, &prof), &g, &id, &prof, &c, &json!({})).unwrap();
        }
        let dc = customize_with_prep(&g, &h, &down, &prep, Scope::Rider, &|| false).unwrap();
        write(&path_for(&hier), &g, &id, &dc, &json!({})).unwrap();

        // Pool automatically loads `<hier>.dist` and enforces scope.
        let pool = Pool::load(&hier, &g).unwrap();
        assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);
        let dist = pool.distance.as_ref().expect("distance sidecar loaded").clone();
        assert_eq!(dist.scope, Scope::Rider);
        assert!(pool.distance_for(&safer).is_some());
        assert!(pool.distance_for(&Params::builtin("car", None).unwrap()).is_none());

        // Tight built-in skips `dist_potential` completely (0 scratch allocated, identical settled).
        let m_tight_base = Metric::cached(&g, safer.clone()).with_potential(pool.potential_for(&g, &safer));
        let m_tight_dist = m_tight_base.clone().with_dist_potential(Some(dist.clone()));
        let mut s1 = Search::new(&g);
        let mut s2 = Search::new(&g);
        let usable_edges: Vec<u32> = (0..g.n_edges() as u32)
            .filter(|&e| crate::cost::bike_usable(&g, e * 2) || crate::cost::bike_usable(&g, e * 2 + 1))
            .collect();
        let a = snap_at(&g, usable_edges[0], 0.3);
        let b = snap_at(&g, *usable_edges.last().unwrap(), 0.7);
        let r1 = s1.route(&g, &m_tight_base, &a, &b).unwrap();
        let r2 = s2.route(&g, &m_tight_dist, &a, &b).unwrap();
        assert_eq!(r1.settled, r2.settled);
        assert_eq!(r1.weight.to_bits(), r2.weight.to_bits());
        assert_eq!(s2.dist.bytes(), 0, "tight built-in must not allocate dist scratch");

        // Custom loose profile with primary + secondary + dist, plus forced overlay widening,
        // plus pot=None with dist, plus staged route_passing.
        let mut p_custom = preferences::on(&safer, "Safer", r#"{"detour": 0.25, "parks": 1.8, "primary": 2.0}"#).unwrap();
        p_custom.custom = true;
        let pair = pool.potentials_for(&g, &p_custom).unwrap();
        let barrier = Arc::new(Overlay::new((0..g.n_edges() as u32).step_by(2).map(|e| (e, 5000.0)).collect()));

        let m_plain = Metric::cached(&g, p_custom.clone());
        let m_dist_only = m_plain.clone().with_dist_potential(Some(dist.clone()));
        let m_full = m_plain.clone().with_potentials(Some(pair.clone())).with_dist_potential(Some(dist.clone()));
        let m_plain_bar = m_plain.clone().with_overlay(barrier.clone());
        let m_dist_bar = m_dist_only.clone().with_overlay(barrier.clone());
        let m_full_bar = m_full.clone().with_overlay(barrier);

        let mut rng = Rng(0xface_b00c);
        let mut search = Search::new(&g);
        // When `pot=None` (no secondary), `dist` reuses `blend` scratch and keeps `search.dist` empty.
        let _ = search.route(&g, &m_dist_only, &a, &b);
        assert_eq!(search.dist.bytes(), 0, "pot=None must reuse blend scratch instead of allocating dist");

        for i in 0..20 {
            let e1 = usable_edges[rng.next(usable_edges.len() as u32) as usize];
            let e2 = usable_edges[rng.next(usable_edges.len() as u32) as usize];
            let sa = snap_at(&g, e1, rng.next(11) as f64 / 10.0);
            let sb = snap_at(&g, e2, rng.next(11) as f64 / 10.0);
            for (tag, ref_m, test_m) in [
                ("dist_only", &m_plain, &m_dist_only),
                ("full", &m_plain, &m_full),
                ("dist_only_barrier", &m_plain_bar, &m_dist_bar),
                ("full_barrier", &m_plain_bar, &m_full_bar),
            ] {
                let exp = search.route(&g, ref_m, &sa, &sb);
                let got = search.route(&g, test_m, &sa, &sb);
                assert_eq!(got.is_some(), exp.is_some(), "{tag} pair {i}");
                if let (Some(r), Some(m)) = (exp, got) {
                    let tol = 1e-4 * f64::from(r.weight).max(1.0);
                    assert!(
                        (f64::from(m.weight) - f64::from(r.weight)).abs() <= tol,
                        "{tag} pair {i}: {} vs {}",
                        m.weight,
                        r.weight
                    );
                }
            }
            // Staged route_passing parity with dist_potential.
            if i < 5 {
                let snapper = crate::snap::Snapper::new(&g);
                let mid = usable_edges[rng.next(usable_edges.len() as u32) as usize];
                let pass = crate::pass::Pass::near(&snapper, &g, &m_plain, g.coord(g.edge_from(mid as usize)), 80.0);
                let passes = Passes::new(vec![pass]);
                let exp = search.route_passing(&g, &m_plain, &sa, &sb, &passes);
                let got = search.route_passing(&g, &m_full, &sa, &sb, &passes);
                assert_eq!(got.is_some(), exp.is_some(), "staged pair {i}");
                if let (Some(r), Some(m)) = (exp, got) {
                    let tol = 1e-4 * f64::from(r.weight).max(1.0);
                    assert!((f64::from(m.weight) - f64::from(r.weight)).abs() <= tol, "staged pair {i}");
                }
            }
            // plan::capped parity with dist_potential (fast CCH longer_than path).
            if i < 10 {
                let mut p_cap = safer.clone();
                p_cap.detour_cap = 1.5;
                p_cap.detour_extra_m = 500.0;
                let mc_base = Metric::lazy(&g, p_cap.clone()).with_potential(pool.potential_for(&g, &p_cap));
                let mc_dist = mc_base.clone().with_dist_potential(Some(dist.clone()));
                let r_base = plan::capped(&mut search, &g, &mc_base, &sa, &sb, |p| {
                    Box::new(Metric::lazy(&g, p.clone()).with_potential(pool.potential_for(&g, &p)))
                });
                let r_dist = plan::capped(&mut search, &g, &mc_dist, &sa, &sb, |p| {
                    Box::new(
                        Metric::lazy(&g, p.clone())
                            .with_potential(pool.potential_for(&g, &p))
                            .with_dist_potential(Some(dist.clone())),
                    )
                });
                assert_eq!(r_base.is_some(), r_dist.is_some(), "capped pair {i}");
                if let (Some((rb, _)), Some((rd, _))) = (r_base, r_dist) {
                    let tol = 1e-4 * f64::from(rb.weight).max(1.0);
                    assert!((f64::from(rd.weight) - f64::from(rb.weight)).abs() <= tol, "capped pair {i}");
                    assert!((rd.distance - rb.distance).abs() <= 1e-3 * rb.distance.max(1.0), "capped dist pair {i}");
                }
            }
        }

        // Corrupt `<hier>.dist` beside valid `.hier` is refused cleanly into `pool.refused` without failing `Pool::load`.
        std::fs::write(path_for(&hier), b"CORRUPT_DIST_FILE").unwrap();
        let degraded = Pool::load(&hier, &g).unwrap();
        assert!(degraded.distance.is_none());
        assert!(!degraded.profiles.is_empty());
        assert!(degraded.refused.iter().any(|r| r.contains(".dist")), "refused: {:?}", degraded.refused);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
