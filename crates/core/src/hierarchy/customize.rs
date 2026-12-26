//! A profile's weights on the junction hierarchy: the node-based
//! CCH-potentials' half that is per profile.
//!
//! The junction hierarchy (`junction_hierarchy`) has no turns: its arcs join
//! junctions, and a stretch is an arc either way. Customizing it with a
//! profile's stretch weights gives every arc the cheapest way between its
//! ends through lower junctions, each way (Dibbelt, Strasser and Wagner's
//! basic customization). The search's estimate is then the cheapest way on
//! to the finish over junctions and stretches alone (`search::potential`):
//! never more than the real cost, since turn and crossing prices are never
//! negative, and exact but for them.
//!
//! A second pass back down the tree (`pruned_until`) can then drop
//! every arc's direction that a cheaper way through higher junctions
//! beats (a fifth to a third of them on Missouri): a query finds the same
//! least without them. Optional (`weights::customize_with`).
//!
//! The sums are made in f64 (`exact`), via supernodal multifrontal
//! elimination in parallel across independent elimination-tree subtrees, and
//! only then rounded down: to u16 as stored (`weights::encode`), or to f32
//! for tests and measurements. A stored weight is never more than the real
//! cost of a path it stands for.

use super::multifrontal;
use super::supernode::SupernodeTree;
use super::weights::{self, ArcWeights};
use super::{Down, Hierarchy, Junctions};
use crate::cost::INF;
use crate::graph::NONE;
use rayon::prelude::*;
use std::sync::Arc;
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `a + b`, rounded down to the f32 below the exact sum.
#[inline]
pub(crate) fn add_down(a: f32, b: f32) -> f32 {
    let s = f64::from(a) + f64::from(b);
    let r = s as f32;
    if f64::from(r) > s { r.next_down() } else { r }
}

/// `v` rounded down to an f32.
#[inline]
pub fn f32_down(v: f64) -> f32 {
    let r = v as f32;
    if f64::from(r) > v { r.next_down() } else { r }
}

/// Each direction's weight under `m`, worked out in parallel: what the
/// customization takes.
///
/// With `least_turn`, every usable finite turn `i -> o` is decomposed as
/// `turn(i, o) >= a[i] + b[o]` with `a[i] >= 0` and `b[o] >= 0`, folding
/// `a[de] + b[de]` into each direction `de`'s weight:
/// - `a[i]` is the least turn out of `i`'s far end onto any usable direction `o`
///   (`w[o].is_finite()`).
/// - `b[o]` is the minimum exact lower-bounded residual `turn(i, o) - a[i]`
///   over all usable incoming directions `i` with finite `a[i]` and `turn(i, o)`
///   (`0.0` if none exists).
///
/// On any remaining path `e_0 -> e_1 -> ... -> e_k` from frontier direction `e_0`
/// to target direction `e_k`, every interior edge `e_j` (`1 <= j < k`) pays
/// `w(e_j) + a(e_j) + b(e_j)` while the boundary pieces `a(e_0) >= 0` and
/// `b(e_k) >= 0` are dropped, so the telescoping sum never exceeds
/// `sum_{j=0}^{k-1} turn(e_j, e_{j+1}) + sum_{j=1}^{k-1} w(e_j)`. Via clones
/// turn as their physical direction with fewer ways open, and target profiles
/// bounded by `m` (`cost::bound`) keep `w_s == INF => w_t == INF` and
/// `turn_s == INF => turn_t == INF`. Only for unsided metrics with nonnegative
/// turn prices: a sided walk prices its corners apart from `Metric::turn`.
pub fn direction_weights(m: &crate::cost::Metric, least_turn: bool) -> Vec<f32> {
    direction_weights_with_split(m, least_turn, least_turn)
}

/// [`direction_weights`], with explicit control over split-turn residual (`a + b`)
/// vs legacy `a`-only folding (`turn_split == false`).
pub(crate) fn direction_weights_with_split(m: &crate::cost::Metric, least_turn: bool, turn_split: bool) -> Vec<f32> {
    assert!(!(least_turn && m.sided()), "a sided walk's corners aren't Metric::turn's");
    assert!(!least_turn || m.nonnegative_turns(), "least turns require nonnegative turn prices");
    assert!(!turn_split || least_turn, "turn_split requires least_turn");
    let g = m.g;
    let n_dirs = g.n_edges() * 2;
    if !least_turn {
        return (0..n_dirs as u32).into_par_iter().map(|de| m.weight(de)).collect();
    }
    if !turn_split {
        return (0..n_dirs as u32)
            .into_par_iter()
            .map_init(Vec::new, |turns, de| {
                let w = m.weight(de);
                if !w.is_finite() {
                    return w;
                }
                m.turns_from(de, turns);
                let least = turns.iter().copied().fold(INF, f32::min);
                if least.is_finite() { add_down(w, least) } else { INF }
            })
            .collect();
    }
    // Pass 0: base stretch weights in parallel.
    let mut w: Vec<f32> = (0..n_dirs as u32).into_par_iter().map(|de| m.weight(de)).collect();
    // Pass 1: compute per-direction `a[de]` over usable departures and scatter
    // exact lower-bounded residuals `b[o] = min_i (turn(i, o) - a[i])` atomically.
    // Every `b_cand` is finite and `>= +0.0` (with `-0.0` normalized to `+0.0`),
    // so IEEE-754 `u32` bit order matches numeric order identically (`0 <= x < INF`).
    let b: Vec<AtomicU32> = (0..n_dirs).map(|_| AtomicU32::new(INF.to_bits())).collect();
    let a: Vec<f32> = (0..n_dirs as u32)
        .into_par_iter()
        .map_init(Vec::new, |turns, de| {
            if !w[de as usize].is_finite() {
                return INF;
            }
            m.turns_from_allowed(de, turns, |_, o| w[o as usize].is_finite());
            let least = turns.iter().copied().fold(INF, f32::min);
            if !least.is_finite() {
                return INF;
            }
            let a_de = if least <= 0.0 { 0.0f32 } else { least };
            let a64 = f64::from(a_de);
            let arcs = g.out_arcs(g.head(de));
            debug_assert_eq!(arcs.len(), turns.len());
            for (&o, &t) in arcs.iter().zip(turns.iter()) {
                if t.is_finite() {
                    let rem = (f64::from(t) - a64).max(0.0);
                    let b_cand = if rem > 0.0 {
                        let c = f32_down(rem);
                        if c <= 0.0 { 0.0f32 } else { c }
                    } else {
                        0.0f32
                    };
                    let bits = b_cand.to_bits();
                    debug_assert!(bits < INF.to_bits(), "non-finite or negative b_cand {b_cand}");
                    let slot = &b[o as usize];
                    if bits < slot.load(Ordering::Relaxed) {
                        slot.fetch_min(bits, Ordering::Relaxed);
                    }
                }
            }
            a_de
        })
        .collect();
    // Pass 2: combine `w[de] + a[de] + b[de]` in f64 and round down once to f32.
    w.par_iter_mut().enumerate().for_each(|(de, w_de)| {
        let a_de = a[de];
        if !w_de.is_finite() || !a_de.is_finite() {
            *w_de = INF;
        } else {
            let b_de = f32::from_bits(b[de].load(Ordering::Relaxed));
            let b_de = if b_de.is_finite() { b_de } else { 0.0 };
            *w_de = f32_down(f64::from(*w_de) + f64::from(a_de) + f64::from(b_de));
        }
    });
    w
}

/// The elimination tree's levels, leaves first: `items[first[l]..first[l +
/// 1]]` are the hierarchy ids of height `l` (the longest way down to a
/// leaf), by id. No id is another's ancestor within a level.
pub fn levels(h: &Hierarchy) -> (Vec<u32>, Vec<u32>) {
    let n = h.n_states();
    let mut height = vec![0u32; n];
    for x in 0..n {
        let p = h.parent[x];
        if p != NONE {
            height[p as usize] = height[p as usize].max(height[x] + 1);
        }
    }
    let top = height.iter().copied().max().map_or(0, |t| t as usize + 1);
    let mut first = vec![0u32; top + 1];
    for &l in &height {
        first[l as usize + 1] += 1;
    }
    for l in 0..top {
        first[l + 1] += first[l];
    }
    let mut at = first.clone();
    let mut items = vec![0u32; n];
    for (x, &l) in height.iter().enumerate() {
        items[at[l as usize] as usize] = x as u32;
        at[l as usize] += 1;
    }
    (first, items)
}

/// Basic customization, exactly: for every arc (`h.up_head` order), the
/// cheapest way from its lower junction to its upper one through junctions
/// below both, then back (`[up, down]`), INF where there is none. `weights`
/// is each direction's weight, INF where the profile can't go; a loop
/// stretch is no arc.
///
/// Computed via supernodal multifrontal elimination over dense packed upper-
/// triangular frontal matrices (`multifrontal::basic_directed`), running
/// independent subtrees in parallel without global level barriers and splitting
/// large frontal elimination steps across threads from `heavy` trailing work
/// on. Because `f64::min` on non-negative weights (with `-0.0` normalized to
/// `+0.0`) is associative and commutative, the result is bit-identical on any
/// number of threads.
pub fn exact(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32]) -> Vec<[f64; 2]> {
    exact_with(h, down, j, weights, HEAVY_TRIANGLES)
}

/// `exact`, splitting large frontal elimination steps in parallel from `heavy`
/// trailing operations on (tests: 0 exercises intra-frontal parallelism even on
/// small graphs).
#[doc(hidden)]
pub fn exact_with(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize) -> Vec<[f64; 2]> {
    exact_until(h, down, j, weights, heavy, &|| false).expect("never stopped")
}

/// Topology-derived data shared across profile customizations on the same
/// [`Hierarchy`]: the inverse rank map (`junction[rank] == junction_id`) and
/// the supernodal elimination-tree decomposition.
pub struct TopologyPrep {
    #[cfg(test)]
    levels: OnceLock<(Vec<u32>, Vec<u32>)>,
    pub(crate) junction: Vec<u32>,
    pub(crate) supernodes: SupernodeTree,
}

impl TopologyPrep {
    /// Computes the supernodal decomposition and the inverse rank permutation
    /// for `h`.
    pub fn new(h: &Hierarchy) -> Self {
        let n = h.n_states();
        let mut junction = vec![0u32; n];
        for (v, &r) in h.rank.iter().enumerate() {
            junction[r as usize] = v as u32;
        }
        Self::with_order(h, junction)
    }

    /// Computes the supernodal decomposition for `h`, reusing an existing
    /// inverse rank permutation (`order[rank] == junction_id`).
    pub fn with_order(h: &Hierarchy, order: Vec<u32>) -> Self {
        assert_eq!(order.len(), h.n_states(), "order length mismatch");
        debug_assert!(
            order
                .iter()
                .enumerate()
                .all(|(r, &v)| (v as usize) < h.rank.len() && h.rank[v as usize] == r as u32),
            "order is not the inverse of h.rank"
        );
        let supernodes = SupernodeTree::new(h);
        Self {
            #[cfg(test)]
            levels: OnceLock::new(),
            junction: order,
            supernodes,
        }
    }

    /// Number of levels in the elimination tree (equals maximum tree depth).
    pub fn n_levels(&self) -> usize {
        self.supernodes.max_depth() as usize
    }

    /// Supernodal elimination-tree decomposition for `h`.
    pub fn supernodes(&self) -> &SupernodeTree {
        &self.supernodes
    }

    /// Lazily computes and caches `(level_first, level_items)` for `h`.
    #[cfg(test)]
    pub(crate) fn levels(&self, h: &Hierarchy) -> &(Vec<u32>, Vec<u32>) {
        self.levels.get_or_init(|| levels(h))
    }
}

/// `exact`, asking `stop` cooperatively during customization: None
/// once it says stop (the server's customizer, cancelled by a shutdown).
/// What was done is dropped.
pub fn exact_until(h: &Hierarchy, _down: &Down, j: &Junctions, weights: &[f32], heavy: usize, stop: &(dyn Fn() -> bool + Sync)) -> Option<Vec<[f64; 2]>> {
    exact_basic_until(h, j, weights, heavy, stop)
}

/// Like [`exact_until`], without requiring downward topology (`Down`).
pub fn exact_basic_until(h: &Hierarchy, j: &Junctions, weights: &[f32], heavy: usize, stop: &(dyn Fn() -> bool + Sync)) -> Option<Vec<[f64; 2]>> {
    let prep = TopologyPrep::new(h);
    exact_basic_until_with_prep(h, j, weights, heavy, &prep, stop)
}

/// `exact_until`, reusing precomputed [`TopologyPrep`] across profiles.
pub fn exact_until_with_prep(
    h: &Hierarchy,
    _down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[f64; 2]>> {
    exact_basic_until_with_prep(h, j, weights, heavy, prep, stop)
}

/// Like [`exact_until_with_prep`], without requiring downward topology (`Down`).
pub fn exact_basic_until_with_prep(
    h: &Hierarchy,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[f64; 2]>> {
    let w = basic(h, j, weights, heavy, prep, stop)?;
    Some(
        w.into_iter()
            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
            .collect(),
    )
}

/// `exact`'s weights as they're worked out: f64 bits, each arc's own.
type Shared = Vec<[AtomicU64; 2]>;

/// Basic customization into `Shared`, using precomputed supernodal topology data.
fn basic(h: &Hierarchy, j: &Junctions, weights: &[f32], heavy: usize, prep: &TopologyPrep, stop: &(dyn Fn() -> bool + Sync)) -> Option<Shared> {
    multifrontal::basic_directed(h, j, weights, &prep.junction, &prep.supernodes, heavy, stop)
}

/// Legacy level-by-level cell storage abstraction kept for bit-exact parity tests.
#[cfg(test)]
pub(crate) trait BasicCell: Copy + Send + Sync {
    type Atomic: Send + Sync;
    const INF: Self;
    fn new_atomic() -> Self::Atomic;
    fn load(a: &Self::Atomic) -> Self;
    fn store(a: &Self::Atomic, v: Self);
    fn min_assign(dst: &mut Self, rhs: Self);
    fn relax_triangle(dst: &mut Self, zx: Self, zy: Self);
    fn is_inf(self) -> bool;
}

#[cfg(test)]
impl BasicCell for [f64; 2] {
    type Atomic = [AtomicU64; 2];
    const INF: Self = [f64::INFINITY; 2];

    #[inline(always)]
    fn new_atomic() -> Self::Atomic {
        let inf = f64::INFINITY.to_bits();
        [AtomicU64::new(inf), AtomicU64::new(inf)]
    }

    #[inline(always)]
    fn load(a: &Self::Atomic) -> Self {
        [f64::from_bits(a[0].load(Ordering::Relaxed)), f64::from_bits(a[1].load(Ordering::Relaxed))]
    }

    #[inline(always)]
    fn store(a: &Self::Atomic, v: Self) {
        a[0].store(v[0].to_bits(), Ordering::Relaxed);
        a[1].store(v[1].to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    fn min_assign(dst: &mut Self, rhs: Self) {
        dst[0] = dst[0].min(rhs[0]);
        dst[1] = dst[1].min(rhs[1]);
    }

    #[inline(always)]
    fn relax_triangle(dst: &mut Self, zx: Self, zy: Self) {
        dst[0] = dst[0].min(zx[1] + zy[0]);
        dst[1] = dst[1].min(zy[1] + zx[0]);
    }

    #[inline(always)]
    fn is_inf(self) -> bool {
        self[0] == f64::INFINITY && self[1] == f64::INFINITY
    }
}

#[cfg(test)]
impl BasicCell for f64 {
    type Atomic = AtomicU64;
    const INF: Self = f64::INFINITY;

    #[inline(always)]
    fn new_atomic() -> Self::Atomic {
        AtomicU64::new(f64::INFINITY.to_bits())
    }

    #[inline(always)]
    fn load(a: &Self::Atomic) -> Self {
        f64::from_bits(a.load(Ordering::Relaxed))
    }

    #[inline(always)]
    fn store(a: &Self::Atomic, v: Self) {
        a.store(v.to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    fn min_assign(dst: &mut Self, rhs: Self) {
        *dst = dst.min(rhs);
    }

    #[inline(always)]
    fn relax_triangle(dst: &mut Self, zx: Self, zy: Self) {
        *dst = dst.min(zx + zy);
    }

    #[inline(always)]
    fn is_inf(self) -> bool {
        self == f64::INFINITY
    }
}

/// Legacy level-parallel bottom-up basic CCH triangle-pulling reference kept
/// under `#[cfg(test)]` to prove bit-exact parity of the multifrontal engine.
#[cfg(test)]
pub(crate) fn basic_level_parallel<W: BasicCell>(
    h: &Hierarchy,
    down: &Down,
    j: &Junctions,
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
    seed_arc: impl Fn(u32) -> Option<W> + Sync,
) -> Option<Vec<W::Atomic>> {
    let n = h.n_states();
    assert_eq!(n, j.n_junctions(), "a hierarchy of {n} for {} junctions", j.n_junctions());
    assert_eq!(prep.junction.len(), n, "topology prep size mismatch");
    let junction = &prep.junction;
    let (first, items) = prep.levels(h);
    assert_eq!(items.len(), n, "topology prep level items mismatch");
    assert!(
        !first.is_empty() && first[0] == 0 && *first.last().unwrap() as usize == n,
        "topology prep level bounds mismatch"
    );
    let w: Vec<W::Atomic> = (0..h.n_arcs()).map(|_| W::new_atomic()).collect();

    // The triangles through each arc z-x into `into`, `x`'s arcs by `up`.
    // Every `z` is in `x`'s subtree on a lower level whose Rayon barrier has
    // already published its relaxed stores.
    let pull = |up: &[u32], z: u32, zx: u32, into: &mut [W]| {
        let w_zx = W::load(&w[zx as usize]);
        if w_zx.is_inf() {
            return;
        }
        let end = h.up_first[z as usize + 1] as usize;
        let mut k = 0;
        // z's higher neighbours above x are all x's (a clique).
        for zy in zx as usize + 1..end {
            let y = h.up_head[zy];
            k += up[k..].partition_point(|&t| t < y);
            if k >= up.len() || up[k] != y {
                continue;
            }
            let w_zy = W::load(&w[zy]);
            W::relax_triangle(&mut into[k], w_zx, w_zy);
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
            own.resize(hi - lo, W::INF);
            let up = h.up(x);
            // Its stretches to higher junctions: up is from `x`.
            let v = junction[x as usize];
            for &de in j.out_arcs(v) {
                let r = h.rank[j.head(de) as usize];
                if r > x
                    && let Some(val) = seed_arc(de)
                {
                    let i = up.binary_search(&r).expect("a stretch missing from the hierarchy");
                    W::min_assign(&mut own[i], val);
                }
            }
            // Lower triangles: x -> z -> y and back, for every arc z-x.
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
                        || vec![W::INF; up.len()],
                        |mut acc, i| {
                            pull(up, down.head[i], down.arc[i], &mut acc);
                            acc
                        },
                    )
                    .reduce(
                        || vec![W::INF; up.len()],
                        |mut a, b| {
                            for (a, b) in a.iter_mut().zip(&b) {
                                W::min_assign(a, *b);
                            }
                            a
                        },
                    );
                for (a, b) in own.iter_mut().zip(&least) {
                    W::min_assign(a, *b);
                }
            }
            for (dst, &val) in w[lo..hi].iter().zip(own.iter()) {
                W::store(dst, val);
            }
        });
    }
    Some(w)
}

/// A junction with this many arcs below it or more is weighed for pulling
/// in parallel; with this many lower triangles or more, it is.
#[cfg(test)]
pub(crate) const HEAVY_ARCS: usize = 32;
pub const HEAVY_TRIANGLES: usize = 1 << 12;

/// Perfect customization (Dibbelt, Strasser and Wagner's section
/// 3.3): every arc's weight each way is the cheapest way between its ends
/// through any junctions at all (`[up, down]`, INF where there is none).
/// `exact`, then a multifrontal pass back down the supernode tree, root first.
#[doc(hidden)]
pub fn perfect_with(h: &Hierarchy, _down: &Down, j: &Junctions, weights: &[f32], heavy: usize) -> Vec<[f64; 2]> {
    let prep = TopologyPrep::new(h);
    let w = basic(h, j, weights, heavy, &prep, &|| false).expect("never stopped");
    multifrontal::perfect_directed(h, &prep.supernodes, &w, false, heavy, &|| false).expect("never stopped");
    w.into_iter()
        .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
        .collect()
}

/// `exact`'s weights with every direction a cheaper way through higher
/// junctions beats dropped (INF), and how many finite ones were: what is
/// stored. A query finds the same least as on `exact`'s weights.
///
/// An arc each way is kept with its weight from `exact`, which is then its
/// perfect one too, or dropped when that is strictly less. Every dropped
/// direction `x`-`v` has a way through a first higher junction `u`, its
/// first part `x`-`u` from `exact` and the rest perfect, that is less than
/// `exact`'s `x`-`v`; f64 sums of weights that are never negative never
/// fall below a part, so `exact`'s `x`-`u` is less again, and following
/// such firsts down always ends at a kept arc, the rest being made of kept
/// arcs above (by the same, a level up). So no direction is dropped for a
/// way only as cheap (a tie, or ways of nothing), and every pair keeps a
/// way up and down at the least `exact`'s weights find: the same
/// potentials, but for rounding (a potential is then never less than on
/// `exact`'s, rounded alike, and still a lower bound).
pub fn pruned_until(
    h: &Hierarchy,
    _down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec<[f64; 2]>, u64)> {
    let prep = TopologyPrep::new(h);
    pruned_basic_until_with_prep(h, j, weights, heavy, &prep, stop)
}

/// `pruned_until`, reusing precomputed [`TopologyPrep`] across profiles.
pub fn pruned_until_with_prep(
    h: &Hierarchy,
    _down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec<[f64; 2]>, u64)> {
    pruned_basic_until_with_prep(h, j, weights, heavy, prep, stop)
}

/// Like [`pruned_until_with_prep`], without requiring downward topology (`Down`).
pub fn pruned_basic_until_with_prep(
    h: &Hierarchy,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec<[f64; 2]>, u64)> {
    let w = basic(h, j, weights, heavy, prep, stop)?;
    let dropped = multifrontal::perfect_directed(h, &prep.supernodes, &w, true, heavy, stop)?;
    Some((
        w.into_iter()
            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
            .collect(),
        dropped,
    ))
}

/// `pruned_until`, never stopped.
pub fn pruned_with(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize) -> (Vec<[f64; 2]>, u64) {
    pruned_until(h, down, j, weights, heavy, &|| false).expect("never stopped")
}

/// The f64 sign bit: weights are never negative, so in the legacy `perfect`
/// reference it marks a direction beaten through higher junctions.
#[cfg(test)]
const SIGN: u64 = 1 << 63;

/// A weight from the legacy `perfect` reference's bits, marked or not.
#[cfg(test)]
#[inline(always)]
fn unmarked(bits: u64) -> f64 {
    f64::from_bits(bits & !SIGN)
}

/// Legacy level-by-level top-down perfect customization reference kept under
/// `#[cfg(test)]` to prove bit-exact parity of the multifrontal engine.
#[cfg(test)]
fn perfect_level_parallel(h: &Hierarchy, w: &[[AtomicU64; 2]], heavy: usize, first: &[u32], items: &[u32], stop: &(dyn Fn() -> bool + Sync)) -> Option<u64> {
    let load = |idx: usize| -> [f64; 2] {
        let pair = &w[idx];
        [unmarked(pair[0].load(Ordering::Relaxed)), unmarked(pair[1].load(Ordering::Relaxed))]
    };
    // The triangles from `x`'s `i`th upper neighbour `u` to each above it,
    // `v`, into `into`; `own` is `x`'s arcs from `exact`.
    let pull = |up: &[u32], own: &[[f64; 2]], i: usize, into: &mut [[f64; 2]]| {
        let u = up[i];
        let ([x_to_u, u_to_x], lo) = (own[i], h.up_first[u as usize] as usize);
        let ups = h.up(u);
        let mut k = 0;
        for (jv, &v) in up.iter().enumerate().skip(i + 1) {
            let [x_to_v, v_to_x] = own[jv];
            if x_to_u == f64::INFINITY && u_to_x == f64::INFINITY && x_to_v == f64::INFINITY && v_to_x == f64::INFINITY {
                continue;
            }
            // `x`'s upper neighbours above `u` are all `u`'s.
            k += ups[k..].partition_point(|&t| t < v);
            if k >= ups.len() || ups[k] != v {
                continue;
            }
            let [u_to_v, v_to_u] = load(lo + k);
            let b = &mut into[jv];
            b[0] = b[0].min(x_to_u + u_to_v);
            b[1] = b[1].min(v_to_u + u_to_x);
            let a = &mut into[i];
            a[0] = a[0].min(x_to_v + v_to_u);
            a[1] = a[1].min(u_to_v + v_to_x);
        }
    };
    let mut dropped = 0;
    for l in (0..first.len() - 1).rev() {
        if stop() {
            return None;
        }
        let level = &items[first[l] as usize..first[l + 1] as usize];
        dropped += level
            .par_iter()
            .map_init(
                || (Vec::new(), Vec::new()),
                |(own, best), &x| {
                    let up = h.up(x);
                    let d = up.len();
                    if d < 2 {
                        return 0;
                    }
                    let lo = h.up_first[x as usize] as usize;
                    // Its own arcs: no one else writes them, and no lower
                    // level's pass has read them yet.
                    own.clear();
                    own.extend((lo..lo + d).map(load));
                    best.clear();
                    best.extend_from_slice(own);
                    if d * (d - 1) / 2 < heavy {
                        for i in 0..d - 1 {
                            pull(up, own, i, best);
                        }
                    } else {
                        let least = (0..d - 1)
                            .into_par_iter()
                            .with_min_len(16)
                            .fold(
                                || vec![[f64::INFINITY; 2]; d],
                                |mut acc, i| {
                                    pull(up, own, i, &mut acc);
                                    acc
                                },
                            )
                            .reduce(
                                || vec![[f64::INFINITY; 2]; d],
                                |mut a, b| {
                                    for (a, b) in a.iter_mut().zip(&b) {
                                        a[0] = a[0].min(b[0]);
                                        a[1] = a[1].min(b[1]);
                                    }
                                    a
                                },
                            );
                        for (a, b) in best.iter_mut().zip(&least) {
                            a[0] = a[0].min(b[0]);
                            a[1] = a[1].min(b[1]);
                        }
                    }
                    let mut changed = 0u64;
                    for ((dst, was), now) in w[lo..lo + d].iter().zip(own.iter()).zip(best.iter()) {
                        for k in 0..2 {
                            if now[k] < was[k] {
                                changed += u64::from(was[k].is_finite());
                                dst[k].store(now[k].to_bits() | SIGN, Ordering::Relaxed);
                            }
                        }
                    }
                    changed
                },
            )
            .sum::<u64>();
    }
    Some(dropped)
}

/// The junction hierarchy with one profile's weights on it.
pub struct Potentials {
    /// The node-based hierarchy: junctions by rank, shared by every profile.
    pub topology: Arc<Hierarchy>,
    /// Per arc (`topology.up_head` order): the cheapest way from its lower
    /// junction to its upper one, then back. Any underlying `Arc<Mmap>` is
    /// owned safely inside `ArcWeights`.
    pub up: ArcWeights,
    pub down: ArcWeights,
}

/// A model's estimate from a profile's potentials: the potential
/// divided by `divide`, plus `per_m` for every metre a way on must still
/// go (`cost::bound`). The profile's own: divided by 1, nothing added.
#[derive(Clone)]
pub struct Estimate {
    pub potentials: Arc<Potentials>,
    pub divide: f32,
    pub per_m: f32,
    /// A second profile's potentials and what they're multiplied by, added:
    /// for a model between two profiles that differ from it only in
    /// their distance influence, whose weights are a blend of theirs
    /// (`hierarchy::Pool::potential_among`). `potentials` divided by
    /// `divide` is then the other part of the blend.
    pub blend: Option<(Arc<Potentials>, f32)>,
}

impl Estimate {
    /// The profile's own potential, as it is.
    pub fn exact(potentials: Arc<Potentials>) -> Estimate {
        Estimate {
            potentials,
            divide: 1.0,
            per_m: 0.0,
            blend: None,
        }
    }

    /// Whether this estimate blends two profiles across distance influence,
    /// either per-arc (`ArcWeights::Mix2`) or at the vertex level (`blend`).
    pub fn is_blended(&self) -> bool {
        self.blend.is_some() || self.potentials.is_mix2()
    }

    /// The upper profile's share when blended (`c * (1 - 1e-4)`), whether
    /// mixed per-arc or at the vertex level.
    pub fn blend_share(&self) -> Option<f32> {
        self.blend.as_ref().map(|b| b.1).or_else(|| self.potentials.mix2_coeffs().map(|c| c[1]))
    }

    /// How much looser than the model's own weights: 1 for its own or a
    /// blend (whose parts add up to the model's weights), else the
    /// divisor. What search work limits and detour thresholds read.
    pub fn looseness(&self) -> f32 {
        if self.is_blended() { 1.0 } else { self.divide }
    }
}

/// How a customization's weights are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// Rounded down to f32: tests and measurements.
    F32,
    /// Rounded down to u16 (`weights::encode`): as stored.
    U16,
}

impl Potentials {
    /// Basic customization from each direction's weight (`weights[de]`, INF
    /// where the profile can't go), kept as `encoding` says.
    pub fn customize(topology: Arc<Hierarchy>, j: &Junctions, weights: &[f32], encoding: Encoding) -> Potentials {
        let w = exact_basic_until(&topology, j, weights, HEAVY_TRIANGLES, &|| false).expect("never stopped");
        Potentials::of_exact(topology, &w, encoding)
    }

    /// From `exact`'s weights (or `pruned_until`'s), rounded down.
    pub fn of_exact(topology: Arc<Hierarchy>, w: &[[f64; 2]], encoding: Encoding) -> Potentials {
        let (up, down) = match encoding {
            Encoding::F32 => (
                ArcWeights::F32(w.par_iter().map(|a| f32_down(a[0])).collect()),
                ArcWeights::F32(w.par_iter().map(|a| f32_down(a[1])).collect()),
            ),
            Encoding::U16 => {
                let (up, down, _) = weights::encode_all(w);
                (ArcWeights::U16(up.into()), ArcWeights::U16(down.into()))
            }
        };
        Potentials { topology, up, down }
    }

    /// Underlying `Arc<Mmap>` if these weights are memory-mapped.
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        self.up.mapping().or_else(|| self.down.mapping())
    }

    /// All distinct underlying `Arc<Mmap>` handles owned by these weights
    /// (up to 2 for `ArcWeights::Mix2`).
    pub fn mappings(&self) -> [Option<&Arc<memmap2::Mmap>>; 2] {
        let mut out: [Option<&Arc<memmap2::Mmap>>; 2] = [None, None];
        let mut n = 0;
        for m in self.up.mappings().into_iter().chain(self.down.mappings()).flatten() {
            if n < out.len() && !out[..n].iter().any(|s| s.is_some_and(|x| Arc::ptr_eq(x, m))) {
                out[n] = Some(m);
                n += 1;
            }
        }
        out
    }

    /// Whether these potentials mix two profiles per arc (`ArcWeights::Mix2`).
    pub fn is_mix2(&self) -> bool {
        self.up.is_mix2() || self.down.is_mix2()
    }

    /// Per-arc mix coefficients `[c0, c1]` when backed by `ArcWeights::Mix2`.
    pub fn mix2_coeffs(&self) -> Option<[f32; 2]> {
        self.up.mix2_coeffs()
    }

    /// Whether `self` is `other` or mixes `other`'s underlying weight slices
    /// (used by cache eviction and LRU touch tracking).
    pub fn references(&self, other: &Arc<Potentials>) -> bool {
        std::ptr::eq(self, Arc::as_ptr(other)) || self.up.shares_u16_slice(&other.up) || self.down.shares_u16_slice(&other.down)
    }

    /// Whether `self` is `other` or has `other` as the first (lower) endpoint
    /// of a `Mix2` blend.
    pub(crate) fn references_primary(&self, other: &Arc<Potentials>) -> bool {
        std::ptr::eq(self, Arc::as_ptr(other)) || (self.up.shares_first_u16_slice(&other.up) && self.down.shares_first_u16_slice(&other.down))
    }

    /// Whether any external owner holds a handle to any underlying weights mapping.
    pub fn is_mapping_shared(&self) -> bool {
        let all = [self.up.mappings(), self.down.mappings()];
        let mut seen: [Option<&Arc<memmap2::Mmap>>; 4] = [None; 4];
        let mut n = 0;
        for m in all.iter().flatten().flatten() {
            if !seen[..n].iter().any(|s| s.is_some_and(|x| Arc::ptr_eq(x, m))) {
                seen[n] = Some(m);
                n += 1;
            }
        }
        for m in seen[..n].iter().flatten() {
            let internal = all.iter().flatten().flatten().filter(|x| Arc::ptr_eq(x, m)).count();
            if Arc::strong_count(m) > internal {
                return true;
            }
        }
        false
    }

    /// Bytes a query reads: the topology without the downward lists
    /// (rank, upward arcs, parent) and these weights.
    pub fn bytes(&self) -> usize {
        let h = &*self.topology;
        4 * (h.rank.len() + h.up_first.len() + h.up_head.len() + h.parent.len()) + self.up.bytes() + self.down.bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{JunctionEdges, OrderParams, junction_hierarchy, junction_order};
    use super::*;

    #[test]
    fn topology_prep_matches_standalone_exact_and_pruned() {
        let (w, h_grid) = (6usize, 6usize);
        let mut coords = Vec::with_capacity(w * h_grid);
        for y in 0..h_grid {
            for x in 0..w {
                coords.push([(x as i32) * 1000, (y as i32) * 1000]);
            }
        }
        let mut edge_from = Vec::new();
        let mut edge_to = Vec::new();
        let mut lists = vec![Vec::new(); w * h_grid];
        let mut add = |a: u32, b: u32| {
            let e = edge_from.len() as u32;
            edge_from.push(a);
            edge_to.push(b);
            lists[a as usize].push(e * 2);
            lists[b as usize].push(e * 2 + 1);
        };
        for y in 0..h_grid {
            for x in 0..w {
                let v = (y * w + x) as u32;
                if x + 1 < w {
                    add(v, v + 1);
                }
                if y + 1 < h_grid {
                    add(v, v + w as u32);
                }
            }
        }
        let mut first_out = vec![0u32];
        let mut arc_de = Vec::new();
        for l in lists {
            arc_de.extend(l);
            first_out.push(arc_de.len() as u32);
        }
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let hier = junction_hierarchy(&j, &order).unwrap();
        let down = hier.down();
        let prep_from_rank = TopologyPrep::new(&hier);
        let prep_from_order = TopologyPrep::with_order(&hier, order);
        assert_eq!(prep_from_rank.junction, prep_from_order.junction);
        assert_eq!(prep_from_rank.supernodes, prep_from_order.supernodes);
        assert_eq!(prep_from_rank.n_levels(), levels(&hier).0.len() - 1);
        // Scalar customization must not eagerly materialize `levels`.
        assert!(prep_from_rank.levels.get().is_none());
        assert!(prep_from_order.levels.get().is_none());

        let dir_w: Vec<f32> = (0..edge_from.len() * 2)
            .map(|i| if i % 11 == 0 { INF } else { 1.0 + (i % 7) as f32 * 0.5 })
            .collect();
        for heavy in [0usize, HEAVY_TRIANGLES] {
            let e1 = exact_until(&hier, &down, &j, &dir_w, heavy, &|| false).unwrap();
            let e2 = exact_until_with_prep(&hier, &down, &j, &dir_w, heavy, &prep_from_order, &|| false).unwrap();
            assert_eq!(e1.len(), e2.len());
            for (a, b) in e1.iter().zip(&e2) {
                assert_eq!([a[0].to_bits(), a[1].to_bits()], [b[0].to_bits(), b[1].to_bits()]);
            }
            let (p1, d1) = pruned_until(&hier, &down, &j, &dir_w, heavy, &|| false).unwrap();
            let (p2, d2) = pruned_until_with_prep(&hier, &down, &j, &dir_w, heavy, &prep_from_order, &|| false).unwrap();
            assert_eq!(d1, d2);
            for (a, b) in p1.iter().zip(&p2) {
                assert_eq!([a[0].to_bits(), a[1].to_bits()], [b[0].to_bits(), b[1].to_bits()]);
            }
        }
        assert!(prep_from_order.levels.get().is_none(), "scalar passes must leave levels uninitialized");
        assert_eq!(prep_from_rank.levels(&hier), prep_from_order.levels(&hier));
        assert!(prep_from_order.levels.get().is_some());
    }

    fn legacy_exact(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], prep: &TopologyPrep) -> Vec<[f64; 2]> {
        let w = basic_level_parallel(h, down, j, HEAVY_TRIANGLES, prep, &|| false, |de| {
            Some([f64::from(weights[de as usize]), f64::from(weights[(de ^ 1) as usize])])
        })
        .unwrap();
        w.into_iter()
            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
            .collect()
    }

    fn legacy_perfect_and_pruned(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], prep: &TopologyPrep) -> (Vec<[f64; 2]>, Vec<[f64; 2]>, u64) {
        let w = basic_level_parallel(h, down, j, HEAVY_TRIANGLES, prep, &|| false, |de| {
            Some([f64::from(weights[de as usize]), f64::from(weights[(de ^ 1) as usize])])
        })
        .unwrap();
        let (first, items) = prep.levels(h);
        let dropped = perfect_level_parallel(h, &w, HEAVY_TRIANGLES, first, items, &|| false).unwrap();
        let kept = |bits: u64| if bits & SIGN != 0 { f64::INFINITY } else { f64::from_bits(bits) };
        let mut perf = Vec::with_capacity(w.len());
        let mut pruned = Vec::with_capacity(w.len());
        for [a, b] in w {
            let (ab, bb) = (a.into_inner(), b.into_inner());
            perf.push([unmarked(ab), unmarked(bb)]);
            pruned.push([kept(ab), kept(bb)]);
        }
        (perf, pruned, dropped)
    }

    fn legacy_symmetric(h: &Hierarchy, down: &Down, j: &Junctions, stretch_len: &[f32], prep: &TopologyPrep) -> Vec<f64> {
        let w = basic_level_parallel(h, down, j, HEAVY_TRIANGLES, prep, &|| false, |de| {
            let len = stretch_len[(de >> 1) as usize];
            len.is_finite().then(|| f64::from(len))
        })
        .unwrap();
        w.into_iter().map(|a| f64::from_bits(a.into_inner())).collect()
    }

    fn assert_dir_bit_equal(a: &[[f64; 2]], b: &[[f64; 2]], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: length mismatch");
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            assert_eq!(
                [x[0].to_bits(), x[1].to_bits()],
                [y[0].to_bits(), y[1].to_bits()],
                "{ctx}: arc {i} mismatch: got {x:?} vs ref {y:?}"
            );
        }
    }

    fn assert_sym_bit_equal(a: &[f64], b: &[f64], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: length mismatch");
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            assert_eq!(x.to_bits(), y.to_bits(), "{ctx}: arc {i} mismatch: got {x} vs ref {y}");
        }
    }

    struct OwnedJunctions {
        coord: Vec<[i32; 2]>,
        first_out: Vec<u32>,
        arc_de: Vec<u32>,
        from: Vec<u32>,
        to: Vec<u32>,
    }

    impl OwnedJunctions {
        fn build(n: usize, edges: &[(u32, u32)], coords: Option<Vec<[i32; 2]>>) -> Self {
            let coord = coords.unwrap_or_else(|| (0..n).map(|i| [(i as i32) * 100, ((i * 7) % 13) as i32 * 100]).collect());
            let mut from = Vec::with_capacity(edges.len());
            let mut to = Vec::with_capacity(edges.len());
            let mut lists = vec![Vec::new(); n];
            for &(a, b) in edges {
                let e = from.len() as u32;
                from.push(a);
                to.push(b);
                lists[a as usize].push(e * 2);
                lists[b as usize].push(e * 2 + 1);
            }
            let mut first_out = vec![0u32];
            let mut arc_de = Vec::new();
            for l in lists {
                arc_de.extend(l);
                first_out.push(arc_de.len() as u32);
            }
            Self {
                coord,
                first_out,
                arc_de,
                from,
                to,
            }
        }

        fn as_junctions(&self) -> Junctions<'_> {
            Junctions {
                coord: &self.coord,
                first_out: &self.first_out,
                arc_de: &self.arc_de,
                edges: JunctionEdges::V4 {
                    from: &self.from,
                    to: &self.to,
                },
            }
        }
    }

    fn check_all_modes_parity(j: &Junctions<'_>, order: &[u32], dir_w: &[f32], sym_len: &[f32], tag: &str) {
        let h = junction_hierarchy(j, order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::new(&h);

        let ref_ex = legacy_exact(&h, &down, j, dir_w, &prep);
        let (ref_perf, ref_pruned, ref_dropped) = legacy_perfect_and_pruned(&h, &down, j, dir_w, &prep);
        let ref_sym = legacy_symmetric(&h, &down, j, sym_len, &prep);

        for threads in [1usize, 2, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            for heavy in [0usize, HEAVY_TRIANGLES, usize::MAX] {
                let ctx = format!("{tag} threads={threads} heavy={heavy}");
                let (got_ex, got_perf, (got_pruned, got_dropped), got_sym) = pool.install(|| {
                    let ex = exact_until_with_prep(&h, &down, j, dir_w, heavy, &prep, &|| false).unwrap();
                    let perf = perfect_with(&h, &down, j, dir_w, heavy);
                    let pr = pruned_until_with_prep(&h, &down, j, dir_w, heavy, &prep, &|| false).unwrap();
                    let sym_atoms = multifrontal::basic_symmetric(&h, j, sym_len, &prep.junction, &prep.supernodes, heavy, &|| false).unwrap();
                    let sym: Vec<f64> = sym_atoms.into_iter().map(|a| f64::from_bits(a.into_inner())).collect();
                    (ex, perf, pr, sym)
                });
                assert_dir_bit_equal(&got_ex, &ref_ex, &format!("{ctx} exact"));
                assert_dir_bit_equal(&got_perf, &ref_perf, &format!("{ctx} perfect"));
                assert_eq!(got_dropped, ref_dropped, "{ctx} pruned dropped count");
                assert_dir_bit_equal(&got_pruned, &ref_pruned, &format!("{ctx} pruned"));
                assert_sym_bit_equal(&got_sym, &ref_sym, &format!("{ctx} symmetric"));
            }
        }
    }

    #[test]
    fn multifrontal_edge_cases_bit_exact_vs_reference() {
        // 1. Empty graph.
        {
            let oj = OwnedJunctions::build(0, &[], None);
            check_all_modes_parity(&oj.as_junctions(), &[], &[], &[], "empty");
        }

        // 2. Single node (with a self-loop).
        {
            let oj = OwnedJunctions::build(1, &[(0, 0)], None);
            check_all_modes_parity(&oj.as_junctions(), &[0], &[3.5, 4.5], &[3.5], "single-self-loop");
        }

        // 3. Disconnected multi-component graph with parallel stretches, self-loops,
        //    asymmetric one-ways, INF weights, and 0.0 weights.
        {
            let edges = vec![
                // Component A: K5 with parallel stretches and self-loops
                (0, 1),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 4),
                (1, 2),
                (1, 3),
                (1, 4),
                (2, 3),
                (2, 4),
                (3, 4),
                (2, 2),
                // Component B: isolated vertex 5
                // Component C: asymmetric chain with parallel zero-weight edge
                (6, 7),
                (7, 8),
                (7, 8),
                (8, 9),
                (6, 9),
                // Component D: single edge
                (10, 11),
            ];
            let oj = OwnedJunctions::build(12, &edges, None);
            let order: Vec<u32> = (0..12).collect();
            let dir_w: Vec<f32> = (0..edges.len() * 2)
                .map(|i| match i % 7 {
                    0 => INF,
                    1 => 0.0,
                    2 => 0.125,
                    3 => 17.75,
                    4 => INF,
                    5 => 1.333_333_4,
                    _ => 42.0 + (i as f32) * 0.1,
                })
                .collect();
            let sym_len: Vec<f32> = (0..edges.len())
                .map(|i| match i % 5 {
                    0 => INF,
                    1 => 0.0,
                    _ => 5.25 + (i as f32) * 1.1,
                })
                .collect();
            check_all_modes_parity(&oj.as_junctions(), &order, &dir_w, &sym_len, "disconnected-parallel-oneway-zero-inf");
        }

        // 4. Larger grid with wide supernodes (exercises 4-pivot blocking & side children).
        {
            let side = 18usize;
            let mut coords = Vec::with_capacity(side * side);
            let mut edges = Vec::new();
            for y in 0..side {
                for x in 0..side {
                    coords.push([(x as i32) * 1000, (y as i32) * 1000]);
                    let v = (y * side + x) as u32;
                    if x + 1 < side {
                        edges.push((v, v + 1));
                    }
                    if y + 1 < side {
                        edges.push((v, v + side as u32));
                    }
                    if x + 1 < side && y + 1 < side && (x + y) % 5 == 0 {
                        edges.push((v, v + side as u32 + 1));
                    }
                }
            }
            let oj = OwnedJunctions::build(side * side, &edges, Some(coords));
            let j = oj.as_junctions();
            let order = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
            let mut state = 0x1234_5678u64;
            let mut next_w = || -> f32 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                match state % 13 {
                    0 => INF,
                    1 => 0.0,
                    _ => ((state % 997) as f32) * 0.37 + 0.1,
                }
            };
            let dir_w: Vec<f32> = (0..edges.len() * 2).map(|_| next_w()).collect();
            let sym_len: Vec<f32> = (0..edges.len()).map(|_| next_w()).collect();
            check_all_modes_parity(&j, &order, &dir_w, &sym_len, "grid-18x18");
        }
    }

    #[test]
    fn multifrontal_cancellation_returns_none() {
        let side = 12usize;
        let mut coords = Vec::with_capacity(side * side);
        let mut edges = Vec::new();
        for y in 0..side {
            for x in 0..side {
                coords.push([(x as i32) * 1000, (y as i32) * 1000]);
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    edges.push((v, v + 1));
                }
                if y + 1 < side {
                    edges.push((v, v + side as u32));
                }
            }
        }
        let oj = OwnedJunctions::build(side * side, &edges, Some(coords));
        let j = oj.as_junctions();
        let order = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::with_order(&h, order);
        let dir_w = vec![1.5f32; edges.len() * 2];
        let sym_len = vec![10.0f32; edges.len()];

        assert!(exact_until_with_prep(&h, &down, &j, &dir_w, 0, &prep, &|| true).is_none());
        assert!(pruned_until_with_prep(&h, &down, &j, &dir_w, 0, &prep, &|| true).is_none());
        assert!(multifrontal::basic_symmetric(&h, &j, &sym_len, &prep.junction, &prep.supernodes, 0, &|| true).is_none());
    }

    #[test]
    fn multifrontal_parallel_branches_bit_exact_vs_reference() {
        // Build a multi-component graph whose main component has a shared top
        // separator with 4 heavy clique branches plus 2 light leaf branches,
        // guaranteeing that `(2, Some)`, `>= 3` heavy children `(_, true)` /
        // `(_, false)`, `heavy_seps.into_par_iter()`, and multi-root dispatch
        // are all directly exercised at thresholds 0, 1, 16, and 64.
        let mut edges = Vec::new();
        // Top separator: ranks 32..36 (4 nodes).
        let sep_start = 32u32;
        for a in sep_start..sep_start + 4 {
            for b in a + 1..sep_start + 4 {
                edges.push((a, b));
            }
        }
        // 4 heavy branches (each a 7-node clique attached to the separator -> many triangles).
        for branch in 0..4u32 {
            let base = branch * 7;
            for a in base..base + 7 {
                for b in a + 1..base + 7 {
                    edges.push((a, b));
                }
                edges.push((a, sep_start + (branch % 2)));
                edges.push((a, sep_start + 2));
                edges.push((a, sep_start + 3));
            }
        }
        // 2 light leaf branches (nodes 28, 29) attached to separator with 0 triangles each.
        edges.push((28, sep_start));
        edges.push((29, sep_start + 1));
        // 2 small 1-triangle side branches (nodes 30, 31) -> exercises mixed light + >=3 heavy at threshold 64.
        edges.push((30, sep_start));
        edges.push((30, sep_start + 1));
        edges.push((31, sep_start + 2));
        edges.push((31, sep_start + 3));
        // Second connected component (nodes 36..43, K7 -> second heavy root).
        for a in 36u32..43 {
            for b in a + 1..43 {
                edges.push((a, b));
            }
        }
        // Third connected component (nodes 43..45, single edge -> light root).
        edges.push((43, 44));

        let n = 45usize;
        let oj = OwnedJunctions::build(n, &edges, None);
        let j = oj.as_junctions();
        let order: Vec<u32> = (0..n as u32).collect();
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::with_order(&h, order);
        let sn = prep.supernodes();

        // Confirm the supernode tree actually hits >= 3 heavy children + light siblings and multi-roots.
        let has_3plus_heavy_and_light = (0..sn.n_supernodes() as u32).any(|s| {
            let ch = sn.children(s);
            let n_heavy = ch.partition_point(|&c| sn.subtree_tris(c) >= 16);
            n_heavy >= 3 && n_heavy < ch.len()
        });
        assert!(has_3plus_heavy_and_light, "test graph must exercise >=3 heavy children + light siblings");
        assert!(sn.roots().len() >= 3, "test graph must have multiple roots");

        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_w = || -> f32 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            match state % 11 {
                0 => INF,
                1 => 0.0,
                _ => ((state % 509) as f32) * 0.25 + 0.5,
            }
        };
        let dir_w: Vec<f32> = (0..edges.len() * 2).map(|_| next_w()).collect();
        let sym_len: Vec<f32> = (0..edges.len()).map(|_| next_w()).collect();

        let ref_ex = legacy_exact(&h, &down, &j, &dir_w, &prep);
        let (ref_perf, ref_pruned, ref_dropped) = legacy_perfect_and_pruned(&h, &down, &j, &dir_w, &prep);
        let ref_sym = legacy_symmetric(&h, &down, &j, &sym_len, &prep);

        for threads in [1usize, 2, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            for par_thresh in [0u64, 1, 16, 64] {
                for heavy in [0usize, HEAVY_TRIANGLES] {
                    let ctx = format!("multi-branch threads={threads} par_thresh={par_thresh} heavy={heavy}");
                    let (got_ex, got_perf, got_pruned, got_dropped, got_sym) = pool.install(|| {
                        let w_ex = multifrontal::basic_directed_with_par(&h, &j, &dir_w, &prep.junction, sn, heavy, par_thresh, &|| false).unwrap();
                        let ex: Vec<[f64; 2]> = w_ex
                            .into_iter()
                            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
                            .collect();

                        let w_perf = multifrontal::basic_directed_with_par(&h, &j, &dir_w, &prep.junction, sn, heavy, par_thresh, &|| false).unwrap();
                        multifrontal::perfect_directed_with_par(&h, sn, &w_perf, false, heavy, par_thresh, &|| false).unwrap();
                        let perf: Vec<[f64; 2]> = w_perf
                            .into_iter()
                            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
                            .collect();

                        let w_pr = multifrontal::basic_directed_with_par(&h, &j, &dir_w, &prep.junction, sn, heavy, par_thresh, &|| false).unwrap();
                        let dropped = multifrontal::perfect_directed_with_par(&h, sn, &w_pr, true, heavy, par_thresh, &|| false).unwrap();
                        let pruned: Vec<[f64; 2]> = w_pr
                            .into_iter()
                            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
                            .collect();

                        let w_sym = multifrontal::basic_symmetric_with_par(&h, &j, &sym_len, &prep.junction, sn, heavy, par_thresh, &|| false).unwrap();
                        let sym: Vec<f64> = w_sym.into_iter().map(|a| f64::from_bits(a.into_inner())).collect();

                        (ex, perf, pruned, dropped, sym)
                    });
                    assert_dir_bit_equal(&got_ex, &ref_ex, &format!("{ctx} exact"));
                    assert_dir_bit_equal(&got_perf, &ref_perf, &format!("{ctx} perfect"));
                    assert_eq!(got_dropped, ref_dropped, "{ctx} dropped");
                    assert_dir_bit_equal(&got_pruned, &ref_pruned, &format!("{ctx} pruned"));
                    assert_sym_bit_equal(&got_sym, &ref_sym, &format!("{ctx} symmetric"));
                }
            }
        }
    }

    #[test]
    fn negative_zero_weights_normalize_to_positive_zero_bit_identically() {
        let edges = vec![(0, 1), (0, 2), (1, 2), (1, 3), (2, 3), (0, 3)];
        let oj = OwnedJunctions::build(4, &edges, None);
        let j = oj.as_junctions();
        let order = vec![0u32, 1, 2, 3];
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::with_order(&h, order);

        let pos_dir = vec![0.0f32, 0.0, 1.0, 0.0, 0.0, INF, 0.0, 2.0, 0.0, 0.0, INF, 0.0];
        let neg_dir: Vec<f32> = pos_dir
            .iter()
            .enumerate()
            .map(|(i, &w)| if w == 0.0 && i % 2 == 0 { -0.0 } else { w })
            .collect();
        let pos_sym = vec![0.0f32, 1.0, 0.0, 0.0, 0.0, INF];
        let neg_sym: Vec<f32> = pos_sym
            .iter()
            .enumerate()
            .map(|(i, &w)| if w == 0.0 && i % 2 == 0 { -0.0 } else { w })
            .collect();

        let ref_ex = legacy_exact(&h, &down, &j, &pos_dir, &prep);
        let (ref_perf, ref_pruned, ref_dropped) = legacy_perfect_and_pruned(&h, &down, &j, &pos_dir, &prep);
        let ref_sym = legacy_symmetric(&h, &down, &j, &pos_sym, &prep);

        for threads in [1usize, 2, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            let (got_ex, got_perf, (got_pruned, got_dropped), got_sym) = pool.install(|| {
                let ex = exact_until_with_prep(&h, &down, &j, &neg_dir, 0, &prep, &|| false).unwrap();
                let perf = perfect_with(&h, &down, &j, &neg_dir, 0);
                let pr = pruned_until_with_prep(&h, &down, &j, &neg_dir, 0, &prep, &|| false).unwrap();
                let sym_a = multifrontal::basic_symmetric(&h, &j, &neg_sym, &prep.junction, &prep.supernodes, 0, &|| false).unwrap();
                let sym: Vec<f64> = sym_a.into_iter().map(|a| f64::from_bits(a.into_inner())).collect();
                (ex, perf, pr, sym)
            });
            assert_dir_bit_equal(&got_ex, &ref_ex, &format!("-0.0 exact threads={threads}"));
            assert_dir_bit_equal(&got_perf, &ref_perf, &format!("-0.0 perfect threads={threads}"));
            assert_eq!(got_dropped, ref_dropped);
            assert_dir_bit_equal(&got_pruned, &ref_pruned, &format!("-0.0 pruned threads={threads}"));
            assert_sym_bit_equal(&got_sym, &ref_sym, &format!("-0.0 symmetric threads={threads}"));
            // Verify zero entries have sign bit cleared (+0.0, never -0.0).
            for &[u, d] in &got_ex {
                assert_ne!(u.to_bits(), (-0.0f64).to_bits());
                assert_ne!(d.to_bits(), (-0.0f64).to_bits());
            }
            for &v in &got_sym {
                assert_ne!(v.to_bits(), (-0.0f64).to_bits());
            }
        }
    }

    #[test]
    fn deep_100k_path_and_ladder_do_not_overflow_2mib_stack() {
        let handle = std::thread::Builder::new()
            .name("deep-2mib-stack".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(4).stack_size(2 * 1024 * 1024).build().unwrap();

                // 1. 100,000-node path graph in identity order -> depth 100,000, 100,000 supernodes.
                let n = 100_000usize;
                let edges: Vec<(u32, u32)> = (0..n as u32 - 1).map(|i| (i, i + 1)).collect();
                let oj = OwnedJunctions::build(n, &edges, None);
                let j = oj.as_junctions();
                let rank: Vec<u32> = (0..n as u32).collect();
                let up_first: Vec<u32> = (0..n as u32).chain(std::iter::once((n - 1) as u32)).collect();
                let up_head: Vec<u32> = (1..n as u32).collect();
                let mut parent: Vec<u32> = (1..n as u32).collect();
                parent.push(NONE);
                let h = Hierarchy {
                    rank: rank.clone().into(),
                    up_first: up_first.into(),
                    up_head: up_head.into(),
                    parent: parent.into(),
                    original_arcs: n - 1,
                };
                let down = Down {
                    first: vec![0u32; n + 1].into(),
                    head: Vec::new().into(),
                    arc: Vec::new().into(),
                };
                let prep = TopologyPrep::with_order(&h, rank);
                // Ranks 99_998 and 99_999 merge (`up(99_998)[1..] == [] == up(99_999)`), giving n - 1 supernodes.
                assert_eq!(prep.supernodes().n_supernodes(), n - 1);
                assert_eq!(prep.n_levels(), n);

                let dir_w = vec![2.0f32; edges.len() * 2];
                let sym_len = vec![3.0f32; edges.len()];

                pool.install(|| {
                    let ex = exact_until_with_prep(&h, &down, &j, &dir_w, HEAVY_TRIANGLES, &prep, &|| false).unwrap();
                    assert_eq!(ex.len(), n - 1);
                    assert!(ex.iter().all(|&[u, d]| u == 2.0 && d == 2.0));

                    let (pr, dropped) = pruned_until_with_prep(&h, &down, &j, &dir_w, HEAVY_TRIANGLES, &prep, &|| false).unwrap();
                    assert_eq!(dropped, 0);
                    assert!(pr.iter().all(|&[u, d]| u == 2.0 && d == 2.0));

                    let sym = multifrontal::basic_symmetric(&h, &j, &sym_len, &prep.junction, &prep.supernodes, HEAVY_TRIANGLES, &|| false).unwrap();
                    assert_eq!(sym.len(), n - 1);
                    assert!(sym.iter().all(|a| f64::from_bits(a.load(Ordering::Relaxed)) == 3.0));

                    // Also exercise par_subtree_tris = 0 (forces the parallel spine unroller across all 100k nodes).
                    let w0 = multifrontal::basic_directed_with_par(&h, &j, &dir_w, &prep.junction, &prep.supernodes, HEAVY_TRIANGLES, 0, &|| false).unwrap();
                    multifrontal::perfect_directed_with_par(&h, &prep.supernodes, &w0, true, HEAVY_TRIANGLES, 0, &|| false).unwrap();
                    assert!(w0.iter().all(|a| f64::from_bits(a[0].load(Ordering::Relaxed)) == 2.0));
                });

                // 2. 20,000-node 2-ladder (up(x) = [x+1, x+2]): depth 20,000 with non-empty CBs & triangles at every level.
                let m = 20_000usize;
                let mut lad_edges = Vec::with_capacity(2 * m - 3);
                for i in 0..m as u32 - 1 {
                    lad_edges.push((i, i + 1));
                    if (i as usize) + 2 < m {
                        lad_edges.push((i, i + 2));
                    }
                }
                let oj2 = OwnedJunctions::build(m, &lad_edges, None);
                let j2 = oj2.as_junctions();
                let rank2: Vec<u32> = (0..m as u32).collect();
                let mut uf2 = Vec::with_capacity(m + 1);
                let mut uh2 = Vec::with_capacity(2 * m - 3);
                let mut par2 = Vec::with_capacity(m);
                uf2.push(0u32);
                for x in 0..m as u32 {
                    if (x as usize) + 1 < m {
                        uh2.push(x + 1);
                        par2.push(x + 1);
                    } else {
                        par2.push(NONE);
                    }
                    if (x as usize) + 2 < m {
                        uh2.push(x + 2);
                    }
                    uf2.push(uh2.len() as u32);
                }
                let h2 = Hierarchy {
                    rank: rank2.clone().into(),
                    up_first: uf2.into(),
                    up_head: uh2.into(),
                    parent: par2.into(),
                    original_arcs: lad_edges.len(),
                };
                let prep2 = TopologyPrep::with_order(&h2, rank2);
                assert_eq!(prep2.n_levels(), m);
                // Give (i, i+1) weight 1.0 and (i, i+2) weight 10.0 so every triangle relaxes (i, i+2) to 2.0!
                let mut lad_dir_w = Vec::with_capacity(lad_edges.len() * 2);
                let mut lad_sym_w = Vec::with_capacity(lad_edges.len());
                for &(a, b) in &lad_edges {
                    let w = if b - a == 1 { 1.0f32 } else { 10.0f32 };
                    lad_dir_w.push(w);
                    lad_dir_w.push(w);
                    lad_sym_w.push(w);
                }
                pool.install(|| {
                    let ex2 = exact_until_with_prep(&h2, &down, &j2, &lad_dir_w, HEAVY_TRIANGLES, &prep2, &|| false).unwrap();
                    // Every (i, i+1) has weight 1.0; every (i, i+2) relaxed via i+1 (or top-down) —
                    // in basic bottom-up, (0,2) has no lower vertex (stays 10.0), while (i, i+1) is 1.0.
                    assert_eq!(ex2[0], [1.0, 1.0]);
                    let (pr2, dropped2) = pruned_until_with_prep(&h2, &down, &j2, &lad_dir_w, HEAVY_TRIANGLES, &prep2, &|| false).unwrap();
                    assert!(dropped2 > 0, "top-down must prune beaten length-10 arcs across deep 2-ladder");
                    assert_eq!(pr2[0], [1.0, 1.0]);
                    assert!(pr2[1][0].is_infinite(), "arc (0,2) of weight 10 is beaten by 0->1->2 of weight 2");
                    let sym2 = multifrontal::basic_symmetric(&h2, &j2, &lad_sym_w, &prep2.junction, &prep2.supernodes, HEAVY_TRIANGLES, &|| false).unwrap();
                    assert_eq!(f64::from_bits(sym2[0].load(Ordering::Relaxed)), 1.0);

                    // Also run the 20k 2-ladder through the parallel spine unroller (`par_subtree_tris = 0` and `1`).
                    for pt in [0u64, 1] {
                        let wp =
                            multifrontal::basic_directed_with_par(&h2, &j2, &lad_dir_w, &prep2.junction, &prep2.supernodes, HEAVY_TRIANGLES, pt, &|| false)
                                .unwrap();
                        let dp = multifrontal::perfect_directed_with_par(&h2, &prep2.supernodes, &wp, true, HEAVY_TRIANGLES, pt, &|| false).unwrap();
                        assert_eq!(dp, dropped2);
                        assert_eq!(f64::from_bits(wp[0][0].load(Ordering::Relaxed)), 1.0);
                        assert!(f64::from_bits(wp[1][0].load(Ordering::Relaxed)).is_infinite());
                        let sp =
                            multifrontal::basic_symmetric_with_par(&h2, &j2, &lad_sym_w, &prep2.junction, &prep2.supernodes, HEAVY_TRIANGLES, pt, &|| false)
                                .unwrap();
                        assert_eq!(f64::from_bits(sp[0].load(Ordering::Relaxed)), 1.0);
                    }
                });
            })
            .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn split_turn_direction_weights_are_tighter_thread_deterministic_and_nonnegative() {
        use crate::car::CarWay;
        use crate::cost::{Metric, Params};
        use crate::kinds::{BUSY, N_GIVE_WAY, N_SIGNALS, N_STOP, RoadClass};
        use crate::test_support::Network;

        let side = 7u32;
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| {
                let (x, y) = ((i % side) as i32, (i / side) as i32);
                // Mix short (< 40 m) and normal blocks so `signal_cluster_m` triggers.
                let dx = if x == 2 { 220 } else { 3_500 };
                [-900_000_000 + x * dx, 380_000_000 + y * 3_200]
            })
            .collect();
        let mut net = Network::new(&nodes);
        for (v, flag) in net.flags.iter_mut().enumerate().take((side * side) as usize) {
            *flag = match v % 5 {
                0 => N_SIGNALS,
                1 => N_STOP,
                2 => N_GIVE_WAY,
                _ => 0,
            };
        }
        for y in 0..side {
            for x in 0..side {
                let a = y * side + x;
                if x + 1 < side {
                    let s = net.edge(a, a + 1);
                    if y % 3 == 0 {
                        s.way.road_class = RoadClass::Primary as u8;
                        s.way.level = BUSY;
                    } else if x == 3 && y % 2 == 1 {
                        // Footway adjacent to car roads.
                        s.way.road_class = RoadClass::Footway as u8;
                    }
                }
                if y + 1 < side {
                    let s = net.edge(a, a + side);
                    if x % 3 == 1 {
                        s.way.road_class = RoadClass::Secondary as u8;
                        s.way.level = BUSY;
                    }
                }
            }
        }
        let mut g = net.build();
        let mut car_ways = Vec::with_capacity(g.n_ways());
        for i in 0..g.n_ways() {
            let rc = g.way_hot(i as u32).rc();
            if rc == RoadClass::Footway {
                car_ways.push(CarWay {
                    fwd: 0,
                    bwd: 0,
                    flags: 0,
                    _pad: 0,
                });
            } else if i % 7 == 0 {
                // One-way car street.
                car_ways.push(CarWay {
                    fwd: 50,
                    bwd: 0,
                    flags: 0,
                    _pad: 0,
                });
            } else {
                car_ways.push(CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: 0,
                    _pad: 0,
                });
            }
        }
        g.car_ways = car_ways.leak();

        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());

        for model in ["safer", "direct", "car"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            let w_base = direction_weights_with_split(&m, false, false);
            let w_old = direction_weights_with_split(&m, true, false);
            let w_split = direction_weights(&m, true);

            // Bit-identical across 1, 2, and 8 Rayon threads.
            let ref_bits: Vec<u32> = w_split.iter().map(|v| v.to_bits()).collect();
            for threads in [1usize, 2, 8] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let got = pool.install(|| direction_weights(&m, true));
                let got_bits: Vec<u32> = got.iter().map(|v| v.to_bits()).collect();
                assert_eq!(got_bits, ref_bits, "{model}: non-deterministic on {threads} threads");
            }

            // Every split weight is >= old a-only weight, preserves INF on unusable
            // directions, and never produces -0.0 or negative values.
            let mut strictly_tighter = 0usize;
            for de in 0..w_split.len() {
                if !w_base[de].is_finite() {
                    assert!(!w_split[de].is_finite(), "{model} dir {de}: unusable dir became finite");
                    continue;
                }
                if w_split[de].is_finite() {
                    assert!(w_split[de] >= 0.0 && w_split[de].to_bits() != (-0.0f32).to_bits(), "{model} dir {de}");
                    assert!(w_split[de] >= w_old[de], "{model} dir {de}: split {} < old {}", w_split[de], w_old[de]);
                    if w_split[de] > w_old[de] {
                        strictly_tighter += 1;
                    }
                }
            }
            assert!(strictly_tighter > 0, "{model}: expected split-turn weights strictly tighter on some directions");

            // Potentials from split-turn weights dominate old potentials at every junction.
            let pot_old_base = if model == "car" { &w_base } else { &w_old };
            for enc in [Encoding::F32, Encoding::U16] {
                let p_old = Potentials::customize(h.clone(), &j, pot_old_base, enc);
                let p_new = Potentials::customize(h.clone(), &j, &w_split, enc);
                let mut q_old = crate::search::potential::Query::default();
                let mut q_new = crate::search::potential::Query::default();
                for target in [0u32, side * side - 1, side * 3 + 3] {
                    q_old.prepare(&p_old, &[(target, 0.0)]);
                    q_new.prepare(&p_new, &[(target, 0.0)]);
                    for v in 0..side * side {
                        let o = q_old.get(&p_old, v);
                        let n = q_new.get(&p_new, v);
                        assert!(n >= o, "{model} {enc:?} target {target} junction {v}: split pot {n} < old pot {o}");
                    }
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "nonnegative turn prices")]
    fn direction_weights_rejects_negative_turns() {
        use crate::cost::{Metric, Params};
        use crate::test_support::Network;
        let mut net = Network::new(&[[0, 0], [1000, 0]]);
        net.edge(0, 1);
        let g = net.build();
        let mut p = Params::builtin("safer", None).unwrap();
        p.left = -2.0;
        let m = Metric::lazy(&g, p);
        let _ = direction_weights(&m, true);
    }
}
