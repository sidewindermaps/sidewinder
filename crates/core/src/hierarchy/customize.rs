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
//! The sums are made in f64 (`exact`), in parallel by the elimination
//! tree's levels, and only then rounded down: to u16 as stored
//! (`weights::encode`), or to f32 for tests and measurements. A stored
//! weight is never more than the real cost of a path it stands for.

use super::multifrontal;
use super::supernode::SupernodeTree;
use super::weights::{self, ArcWeights};
use super::{Down, Hierarchy, Junctions};
use crate::cost::INF;
use crate::graph::NONE;
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::atomic::Ordering;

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
/// With `least_turn`, each direction also carries the least turn out of its
/// far end, over every way on (a U-turn included; INF if none is allowed).
/// Still a lower bound: every way on from a direction to the finish turns
/// once at its far end, onto the next stretch or onto the last, and pays at
/// least that; via clones turn as their direction does, with fewer ways
/// open. The search's own first turn, out of the junction it estimates
/// from, is still left out. Only for unsided metrics: a sided walk prices
/// its corners apart from `Metric::turn`.
pub fn direction_weights(m: &crate::cost::Metric, least_turn: bool) -> Vec<f32> {
    assert!(!(least_turn && m.sided()), "a sided walk's corners aren't Metric::turn's");
    (0..m.g.n_edges() as u32 * 2)
        .into_par_iter()
        .map_init(Vec::new, |turns, de| {
            let w = m.weight(de);
            if !least_turn || !w.is_finite() {
                return w;
            }
            m.turns_from(de, turns);
            let least = turns.iter().copied().fold(INF, f32::min);
            if least.is_finite() { add_down(w, least) } else { INF }
        })
        .collect()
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
/// In parallel by the elimination tree's levels, leaves first. A junction
/// `x` pulls its own upward arcs: its stretches to higher junctions, then
/// each lower triangle `z < x < y` with arcs `z-x`, `z-y` and `x-y`, every
/// `z` below `x` being in `x`'s subtree, on a lower level. A junction with
/// many triangles (the top of the tree: a level of one, with every
/// junction of its cells below) pulls them in parallel too, each task into
/// its own copy, the copies' least taken after. A least is the same in any
/// order, so the result is the same on any number of threads.
pub fn exact(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32]) -> Vec<[f64; 2]> {
    exact_with(h, down, j, weights, HEAVY_TRIANGLES)
}

/// `exact`, pulling a junction's triangles in parallel from `heavy` of them
/// on (tests: 0, every junction with any).
#[doc(hidden)]
pub fn exact_with(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize) -> Vec<[f64; 2]> {
    exact_until(h, down, j, weights, heavy, &|| false).expect("never stopped")
}

/// Topology-derived data shared across profile customizations on the same
/// [`Hierarchy`]: the elimination-tree level CSR, the inverse rank map
/// (`junction[rank] == junction_id`), and the supernodal elimination-tree
/// decomposition.
pub struct TopologyPrep {
    pub(crate) level_first: Vec<u32>,
    pub(crate) level_items: Vec<u32>,
    pub(crate) junction: Vec<u32>,
    pub(crate) supernodes: SupernodeTree,
}

impl TopologyPrep {
    /// Computes elimination-tree levels, supernodal decomposition, and the
    /// inverse rank permutation for `h`.
    pub fn new(h: &Hierarchy) -> Self {
        let n = h.n_states();
        let mut junction = vec![0u32; n];
        for (v, &r) in h.rank.iter().enumerate() {
            junction[r as usize] = v as u32;
        }
        Self::with_order(h, junction)
    }

    /// Computes elimination-tree levels and supernodal decomposition for `h`,
    /// reusing an existing inverse rank permutation (`order[rank] == junction_id`).
    pub fn with_order(h: &Hierarchy, order: Vec<u32>) -> Self {
        assert_eq!(order.len(), h.n_states(), "order length mismatch");
        debug_assert!(
            order
                .iter()
                .enumerate()
                .all(|(r, &v)| (v as usize) < h.rank.len() && h.rank[v as usize] == r as u32),
            "order is not the inverse of h.rank"
        );
        let ((level_first, level_items), supernodes) = rayon::join(|| levels(h), || SupernodeTree::new(h));
        Self {
            level_first,
            level_items,
            junction: order,
            supernodes,
        }
    }

    /// Number of levels in the elimination tree.
    pub fn n_levels(&self) -> usize {
        self.level_first.len().saturating_sub(1)
    }

    /// Supernodal elimination-tree decomposition for `h`.
    pub fn supernodes(&self) -> &SupernodeTree {
        &self.supernodes
    }
}

/// `exact`, asking `stop` cooperatively during customization: None
/// once it says stop (the server's customizer, cancelled by a shutdown).
/// What was done is dropped.
pub fn exact_until(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize, stop: &(dyn Fn() -> bool + Sync)) -> Option<Vec<[f64; 2]>> {
    let prep = TopologyPrep::new(h);
    exact_until_with_prep(h, down, j, weights, heavy, &prep, stop)
}

/// `exact_until`, reusing precomputed [`TopologyPrep`] across profiles.
pub fn exact_until_with_prep(
    h: &Hierarchy,
    down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[f64; 2]>> {
    let w = basic(h, down, j, weights, heavy, prep, stop)?;
    Some(
        w.into_iter()
            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
            .collect(),
    )
}

/// `exact`'s weights as they're worked out: f64 bits, each arc's own.
type Shared = Vec<[AtomicU64; 2]>;

/// Basic customization into `Shared`, using precomputed supernodal topology data.
fn basic(h: &Hierarchy, _down: &Down, j: &Junctions, weights: &[f32], heavy: usize, prep: &TopologyPrep, stop: &(dyn Fn() -> bool + Sync)) -> Option<Shared> {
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
    assert_eq!(prep.level_items.len(), n, "topology prep level items mismatch");
    assert!(
        !prep.level_first.is_empty() && prep.level_first[0] == 0 && *prep.level_first.last().unwrap() as usize == n,
        "topology prep level bounds mismatch"
    );
    let junction = &prep.junction;
    let first = &prep.level_first;
    let items = &prep.level_items;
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
pub(crate) const HEAVY_ARCS: usize = 32;
pub const HEAVY_TRIANGLES: usize = 1 << 12;

/// Perfect customization (Dibbelt, Strasser and Wagner's section
/// 3.3): every arc's weight each way is the cheapest way between its ends
/// through any junctions at all (`[up, down]`, INF where there is none).
/// `exact`, then a multifrontal pass back down the supernode tree, root first.
#[doc(hidden)]
pub fn perfect_with(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize) -> Vec<[f64; 2]> {
    let prep = TopologyPrep::new(h);
    let w = basic(h, down, j, weights, heavy, &prep, &|| false).expect("never stopped");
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
    down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec<[f64; 2]>, u64)> {
    let prep = TopologyPrep::new(h);
    pruned_until_with_prep(h, down, j, weights, heavy, &prep, stop)
}

/// `pruned_until`, reusing precomputed [`TopologyPrep`] across profiles.
pub fn pruned_until_with_prep(
    h: &Hierarchy,
    down: &Down,
    j: &Junctions,
    weights: &[f32],
    heavy: usize,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(Vec<[f64; 2]>, u64)> {
    let w = basic(h, down, j, weights, heavy, prep, stop)?;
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

    /// How much looser than the model's own weights: 1 for its own or a
    /// blend (whose parts add up to the model's weights), else the
    /// divisor. What search work limits and detour thresholds read.
    pub fn looseness(&self) -> f32 {
        if self.blend.is_some() { 1.0 } else { self.divide }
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
        let w = exact(&topology, &topology.down(), j, weights);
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

    /// Whether any external owner holds a handle to the underlying weights mapping.
    pub fn is_mapping_shared(&self) -> bool {
        let Some(m) = self.mapping() else { return false };
        let internal = usize::from(self.up.mapping().is_some_and(|u| Arc::ptr_eq(u, m))) + usize::from(self.down.mapping().is_some_and(|d| Arc::ptr_eq(d, m)));
        Arc::strong_count(m) > internal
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
        assert_eq!(prep_from_rank.level_first, prep_from_order.level_first);
        assert_eq!(prep_from_rank.level_items, prep_from_order.level_items);
        assert_eq!(prep_from_rank.junction, prep_from_order.junction);
        assert_eq!(prep_from_rank.n_levels(), levels(&hier).0.len() - 1);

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
        let dropped = perfect_level_parallel(h, &w, HEAVY_TRIANGLES, &prep.level_first, &prep.level_items, &|| false).unwrap();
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
}
