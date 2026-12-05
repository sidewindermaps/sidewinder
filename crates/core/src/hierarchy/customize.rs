//! A profile's weights on the junction hierarchy (#87, milestones 1b and
//! 2): the node-based CCH-potentials' half that is per profile.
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
//! The sums are made in f64 (`exact`), in parallel by the elimination
//! tree's levels, and only then rounded down: to u16 as stored
//! (`weights::encode`), or to f32 for tests and measurements. A stored
//! weight is never more than the real cost of a path it stands for.

use super::weights::{self, ArcWeights};
use super::{Down, Hierarchy, Junctions};
use crate::cost::INF;
use crate::graph::NONE;
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// `exact`, asking `stop` before each level of the elimination tree: None
/// once it says stop (the server's customizer, cancelled by a shutdown).
/// What was done is dropped.
pub fn exact_until(h: &Hierarchy, down: &Down, j: &Junctions, weights: &[f32], heavy: usize, stop: &(dyn Fn() -> bool + Sync)) -> Option<Vec<[f64; 2]>> {
    let n = h.n_states();
    assert_eq!(n, j.n_junctions(), "a hierarchy of {n} for {} junctions", j.n_junctions());
    assert_eq!(weights.len(), j.n_stretches() * 2);
    let mut junction = vec![0u32; n];
    for (v, &r) in h.rank.iter().enumerate() {
        junction[r as usize] = v as u32;
    }
    let inf_bits = f64::INFINITY.to_bits();
    let w: Vec<[AtomicU64; 2]> = (0..h.n_arcs()).map(|_| [AtomicU64::new(inf_bits), AtomicU64::new(inf_bits)]).collect();
    let load = |idx: usize| -> [f64; 2] {
        let pair = &w[idx];
        [f64::from_bits(pair[0].load(Ordering::Relaxed)), f64::from_bits(pair[1].load(Ordering::Relaxed))]
    };
    // The triangles through each arc z-x into `into`, `x`'s arcs by `up`.
    // Every `z` is in `x`'s subtree on a lower level whose Rayon barrier has
    // already published its relaxed stores.
    let pull = |up: &[u32], z: u32, zx: u32, into: &mut [[f64; 2]]| {
        let [z_to_x, x_to_z] = load(zx as usize);
        if z_to_x == f64::INFINITY && x_to_z == f64::INFINITY {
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
            let [z_to_y, y_to_z] = load(zy);
            let a = &mut into[k];
            a[0] = a[0].min(x_to_z + z_to_y);
            a[1] = a[1].min(y_to_z + z_to_x);
        }
    };
    let (first, items) = levels(h);
    for l in 0..first.len() - 1 {
        if stop() {
            return None;
        }
        let level = &items[first[l] as usize..first[l + 1] as usize];
        level.par_iter().for_each_init(Vec::new, |own, &x| {
            let (lo, hi) = (h.up_first[x as usize] as usize, h.up_first[x as usize + 1] as usize);
            own.clear();
            own.resize(hi - lo, [f64::INFINITY; 2]);
            let up = h.up(x);
            // Its stretches to higher junctions: up is from `x`.
            let v = junction[x as usize];
            for &de in j.out_arcs(v) {
                let r = h.rank[j.head(de) as usize];
                if r > x {
                    let i = up.binary_search(&r).expect("a stretch missing from the hierarchy");
                    let back = de ^ 1;
                    own[i][0] = own[i][0].min(f64::from(weights[de as usize]));
                    own[i][1] = own[i][1].min(f64::from(weights[back as usize]));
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
                        || vec![[f64::INFINITY; 2]; up.len()],
                        |mut acc, i| {
                            pull(up, down.head[i], down.arc[i], &mut acc);
                            acc
                        },
                    )
                    .reduce(
                        || vec![[f64::INFINITY; 2]; up.len()],
                        |mut a, b| {
                            for (a, b) in a.iter_mut().zip(&b) {
                                a[0] = a[0].min(b[0]);
                                a[1] = a[1].min(b[1]);
                            }
                            a
                        },
                    );
                for (a, b) in own.iter_mut().zip(&least) {
                    a[0] = a[0].min(b[0]);
                    a[1] = a[1].min(b[1]);
                }
            }
            for (dst, &[a, b]) in w[lo..hi].iter().zip(own.iter()) {
                dst[0].store(a.to_bits(), Ordering::Relaxed);
                dst[1].store(b.to_bits(), Ordering::Relaxed);
            }
        });
    }
    Some(
        w.into_iter()
            .map(|[a, b]| [f64::from_bits(a.into_inner()), f64::from_bits(b.into_inner())])
            .collect(),
    )
}

/// A junction with this many arcs below it or more is weighed for pulling
/// in parallel; with this many lower triangles or more, it is.
const HEAVY_ARCS: usize = 32;
pub const HEAVY_TRIANGLES: usize = 1 << 12;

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

/// A model's estimate from a profile's potentials (#87): the potential
/// divided by `divide`, plus `per_m` for every metre a way on must still
/// go (`cost::bound`). The profile's own: divided by 1, nothing added.
#[derive(Clone)]
pub struct Estimate {
    pub potentials: Arc<Potentials>,
    pub divide: f32,
    pub per_m: f32,
    /// A second profile's potentials and what they're multiplied by, added
    /// (#17): for a model between two profiles that differ from it only in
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
    /// divisor. What the landmarks' threshold and the work limit read.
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

    /// From `exact`'s weights, rounded down.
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
