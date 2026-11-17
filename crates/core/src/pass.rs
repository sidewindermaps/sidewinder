//! Pass-by points (#135, design notes): a point a route goes
//! past, near enough to see it, without stopping, turning back or a step
//! for it.
//!
//! A route passes a point once its line comes within `within` metres of
//! it. Which stretches can pass it, and which parts of each, are found when
//! the request comes, from the snapping index (`Snapper::passing`): no map
//! build. A leg's points, in order, are stages for its route search
//! (`Search::route_passing`): a search state is a direction and how many
//! points the way to it has passed, riding a stretch that passes the next
//! point moves it on a stage at no cost, and only the last stage may
//! finish. Turns and their history carry across, as on any stretch.
//!
//! The estimate at a stage with points still ahead is the greater of the
//! leg's own (to its finish, which every stage must still reach) and one
//! through the points left (`Machine::bound`): to each the straight line
//! at the least a metre costs, or the hierarchy's estimate to its
//! stretches where the leg has the hierarchy's, and from the last on the
//! leg's own. Both are lower bounds, so the route is still the cheapest
//! the model knows.

use crate::cost::{INF, Metric};
use crate::geo::haversine;
use crate::graph::Graph;
use crate::hierarchy::Estimate;
use crate::hierarchy::customize::Potentials;
use crate::search::potential::Query;
use crate::search::{Machine, Snap};
use crate::snap::Snapper;
use std::cell::RefCell;
use std::sync::Arc;

/// How far a passing route's point can be from the pass-by point on the
/// sphere, for `within` on the snapping index's local flat measure: well
/// under 1% more at 200 m, and a metre for rounding.
fn reach(within: f64) -> f64 {
    within * 1.01 + 1.0
}

/// One pass-by point: the stretches whose line comes within `within`
/// metres of it, and the shares of each that do.
#[derive(Clone)]
pub struct Pass {
    pub point: [f64; 2],
    pub within: f64,
    /// Sorted.
    edges: Vec<u32>,
    /// Per stretch, the shares (as `Snap::frac` counts) within reach, in order.
    spans: Vec<Vec<(f64, f64)>>,
}

impl Pass {
    /// The stretches the model can pass `point` on (`Snapper::passing`).
    pub fn near(snapper: &Snapper, g: &Graph, m: &Metric, point: [f64; 2], within: f64) -> Pass {
        let (edges, spans) = snapper.passing(g, m, point, within).into_iter().unzip();
        Pass { point, within, edges, spans }
    }

    /// A point whose stretches the caller found itself: sorted by stretch,
    /// each with the shares of it within `within` (as `Snap::frac`
    /// counts), never more. The estimate counts on every listed share being
    /// within reach of `point`.
    pub fn from_stretches(point: [f64; 2], within: f64, mut stretches: Vec<(u32, Vec<(f64, f64)>)>) -> Pass {
        stretches.sort_by_key(|x| x.0);
        let (edges, spans) = stretches.into_iter().unzip();
        Pass { point, within, edges, spans }
    }

    /// Without the stretches a leg from `src` to `dst` can't ride past the
    /// point without turning back: down a dead end, or a cul-de-sac's tree
    /// of them, a route can come in but never out (or out but never in)
    /// with no U-turn, unless it starts or finishes there. Searching for a
    /// way past such a point would search everything else first.
    pub fn through(mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> Pass {
        let keep: Vec<bool> = self
            .edges
            .iter()
            .map(|&e| {
                e == src.edge
                    || e == dst.edge
                    || [e * 2, e * 2 + 1]
                        .into_iter()
                        .any(|de| m.usable(de) && open(g, m, de, dst.edge, true) && open(g, m, de, src.edge, false))
            })
            .collect();
        let mut k = keep.iter();
        self.edges.retain(|_| *k.next().unwrap());
        let mut k = keep.iter();
        self.spans.retain(|_| *k.next().unwrap());
        self
    }

    /// No stretch passes it: no route can.
    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub fn edges(&self) -> &[u32] {
        &self.edges
    }

    /// Whether riding `edge` from share `lo` to share `hi` passes the point.
    #[inline]
    pub fn passes(&self, edge: u32, lo: f64, hi: f64) -> bool {
        match self.edges.binary_search(&edge) {
            Ok(i) => self.spans[i].iter().any(|&(a, b)| a <= hi && b >= lo),
            Err(_) => false,
        }
    }
}

/// More directions than this reached without a U-turn is open country, not
/// a dead end's tree.
const OPEN: usize = 256;

/// Whether a route can go on from riding `de` (`ahead`), or come to it
/// (behind), without a U-turn, to more than `OPEN` other directions or to
/// the stretch `end` (the leg's finish ahead, its start behind). Turn bans
/// and barriers are left out, so only a way that truly ends is closed.
fn open(g: &Graph, m: &Metric, de: u32, end: u32, ahead: bool) -> bool {
    let mut seen = std::collections::HashSet::from([de]);
    let mut queue = vec![de];
    while let Some(x) = queue.pop() {
        if x >> 1 == end {
            return true;
        }
        // Ahead: the directions out of x's far end. Behind: those into its
        // near end, each as the direction ridden (`a ^ 1`).
        let v = if ahead { g.head(x) } else { g.tail(x) };
        for &a in g.out_arcs(v) {
            let next = if ahead { a } else { a ^ 1 };
            if next == x ^ 1 || !m.usable(next) || !seen.insert(next) {
                continue;
            }
            if seen.len() > OPEN {
                return true;
            }
            queue.push(next);
        }
    }
    false
}

/// A leg's pass-by points, in the order the route passes them.
pub struct Passes {
    points: Vec<Pass>,
    /// What the search under way bounds the rest of the leg with (`Machine::prepare`).
    prepared: RefCell<Prepared>,
    /// Directions the search may not ride (`ban`), sorted.
    banned: Vec<u32>,
}

/// A search's bounds past the points: per point, the hierarchy's estimate
/// to its stretches' junctions where the search has the hierarchy's, and
/// for each stage, the least cost from passing its next point to the finish.
#[derive(Default)]
struct Prepared {
    potentials: Option<(Arc<Potentials>, f32)>,
    queries: Vec<Query>,
    rest: Vec<f32>,
}

impl Passes {
    /// At most 255 points (the server takes 10 a request).
    pub fn new(points: Vec<Pass>) -> Passes {
        assert!(points.len() < 256, "at most 255 pass-by points a leg");
        Passes {
            points,
            prepared: RefCell::new(Prepared::default()),
            banned: Vec::new(),
        }
    }

    /// Keep the search off these directions too: a caller that finds the
    /// route rode back along its way to pass a point bans the way back and
    /// searches again (the server's `search_passing`).
    pub fn ban(&mut self, directions: &[u32]) {
        self.banned.extend_from_slice(directions);
        self.banned.sort_unstable();
        self.banned.dedup();
    }

    pub fn points(&self) -> &[Pass] {
        &self.points
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Where a route passes each point, as the search counts it: the index
    /// in `des` of the stretch it's passed on, or None for a point the route
    /// doesn't pass (after the points before it, in order). `des` is a
    /// route's directions from `src` to `dst` (`Found::des`); the first and
    /// last are partial.
    pub fn locate(&self, des: &[u32], src: &Snap, dst: &Snap) -> Vec<Option<usize>> {
        let n = des.len();
        let mut at = vec![None; self.points.len()];
        let mut s = 0u8;
        for (i, &de) in des.iter().enumerate() {
            let forward = de & 1 == 0;
            let (lo, hi) = if n == 1 {
                if forward { (src.frac, dst.frac) } else { (dst.frac, src.frac) }
            } else if i == 0 {
                if forward { (src.frac, 1.0) } else { (0.0, src.frac) }
            } else if i == n - 1 {
                if forward { (0.0, dst.frac) } else { (dst.frac, 1.0) }
            } else {
                (0.0, 1.0)
            };
            let next = self.after(s, de, lo, hi);
            for slot in &mut at[s as usize..next as usize] {
                *slot = Some(i);
            }
            s = next;
        }
        at
    }
}

/// The junctions a route enters a point's stretches by, or leaves them by.
fn ends<'a>(g: &'a Graph, pass: &'a Pass) -> impl Iterator<Item = u32> + 'a {
    pass.edges.iter().flat_map(|&e| [g.edge_from[e as usize], g.edge_to[e as usize]])
}

impl Machine for Passes {
    type S = u8;
    const STAGED: bool = true;

    #[inline]
    fn after(&self, s: u8, de: u32, lo: f64, hi: f64) -> u8 {
        let mut s = s as usize;
        while s < self.points.len() && self.points[s].passes(de >> 1, lo, hi) {
            s += 1;
        }
        s as u8
    }

    #[inline]
    fn done(&self, s: u8) -> bool {
        s as usize == self.points.len()
    }

    #[inline]
    fn allows(&self, de: u32) -> bool {
        self.banned.is_empty() || self.banned.binary_search(&de).is_err()
    }

    /// From `v`, a route at stage `s` runs on to pass the next point (at
    /// least the straight line to within its reach, at the least a metre
    /// costs, or the hierarchy's estimate to its stretches' junctions,
    /// whichever is more), and from there past the rest to the finish
    /// (`rest`).
    #[inline]
    fn bound(&self, s: u8, g: &Graph, v: u32, per_m: f32) -> f32 {
        let Some(next) = self.points.get(s as usize) else { return 0.0 };
        let mut prepared = self.prepared.borrow_mut();
        let Prepared { potentials, queries, rest } = &mut *prepared;
        let straight = (haversine(g.coord(v), next.point) - reach(next.within)).max(0.0) as f32 * per_m;
        let to_next = match potentials {
            Some((p, divide)) => straight.max(queries[s as usize].get(p, v) / *divide),
            None => straight,
        };
        to_next + rest[s as usize]
    }

    /// For each stage, the least cost from passing its next point to the
    /// finish: from point to point, the straight line between their reaches
    /// or the hierarchy's estimate from the one's stretches' junctions to
    /// the other's (a route leaves a stretch by one and enters the next by
    /// one), whichever is more; and from the last, the straight line to the
    /// finish or the search's own bound `h` from its stretches' junctions
    /// (or nothing on the finish's own stretch), whichever is more. Each
    /// part bounds a separate part of the route, so their sum bounds the
    /// whole. The hierarchy's estimate, divided as the leg's is, without
    /// its blend's or its distance's parts (both at least nothing), is a
    /// lower bound on the leg's costs.
    fn prepare(&self, g: &Graph, dst: &Snap, per_m: f32, h: &dyn Fn(u32) -> f32, estimate: Option<&Estimate>) {
        let mut prepared = self.prepared.borrow_mut();
        let Prepared { potentials, queries, rest } = &mut *prepared;
        let k = self.points.len();
        *potentials = estimate.map(|e| (e.potentials.clone(), e.divide));
        if let Some((p, _)) = potentials {
            queries.resize_with(k, Query::default);
            for (q, pass) in queries.iter_mut().zip(&self.points) {
                let seeds: Vec<(u32, f32)> = ends(g, pass).map(|v| (v, 0.0)).collect();
                q.prepare(p, &seeds);
            }
        }
        rest.clear();
        rest.resize(k, 0.0);
        let Some(last) = self.points.last() else { return };
        let straight = (haversine(last.point, dst.point) - reach(last.within)).max(0.0) as f32 * per_m;
        let on = last
            .edges
            .iter()
            .map(|&e| {
                if e == dst.edge {
                    0.0
                } else {
                    h(g.edge_from[e as usize]).min(h(g.edge_to[e as usize]))
                }
            })
            .fold(INF, f32::min);
        rest[k - 1] = if last.edges.is_empty() { straight } else { straight.max(on) };
        for i in (0..k - 1).rev() {
            let (a, b) = (&self.points[i], &self.points[i + 1]);
            let straight = (haversine(a.point, b.point) - reach(a.within) - reach(b.within)).max(0.0) as f32 * per_m;
            let between = match potentials {
                Some((p, divide)) => ends(g, a).map(|v| queries[i + 1].get(p, v)).fold(INF, f32::min) / *divide,
                None => 0.0,
            };
            rest[i] = rest[i + 1] + straight.max(between);
        }
    }
}
