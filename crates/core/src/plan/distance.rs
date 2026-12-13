//! A bounded distance proof before paying for Direct's weighted search.
//!
//! Forget access, direction and turns: every route Direct could
//! return is at least as long as a path through these streets. If
//! even that relaxed graph cannot reach the target within the threshold,
//! Calm already fits. Otherwise leave Direct and the retry ladder unchanged.
use crate::{
    graph::{Graph, haversine},
    hierarchy::distance::{self, DistancePotentials},
    search::{SearchControl, Snap},
};
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    sync::atomic::Ordering as AtomicOrdering,
};

// Bound the added work on trips where this proof cannot decide. No state is
// retained by the map or the pooled weighted search.
const MAX_SETTLED: usize = 100_000;
// Keep stored f32 lengths and heuristic sums below geometric route lengths,
// including length rounding and floating-point accumulation. This only makes the proof more conservative.
const SCALE: f64 = 0.99999;

#[derive(Clone, Copy)]
struct Item {
    bound: f64,
    distance: f64,
    node: u32,
}
impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        self.bound == other.bound
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Item {
    fn cmp(&self, other: &Self) -> Ordering {
        other.bound.total_cmp(&self.bound)
    }
}

/// True proves every route is longer than `threshold`; false is inconclusive.
/// The count includes the relaxed junctions expanded, even on an inconclusive
/// proof, so route telemetry continues to account for all search work.
///
/// When `dist` (`SWDIST01`, `<hier>.dist`) is present and admissible for the
/// reference profile, answers in microseconds via bidirectional elimination-tree
/// search without running the 100k-node Dijkstra.
pub(super) fn longer_than(g: &Graph, dist: Option<&DistancePotentials>, a: &Snap, b: &Snap, threshold: f64, control: &SearchControl) -> (bool, usize) {
    // A same-stretch route need not visit either endpoint junction.
    if a.edge == b.edge || !threshold.is_finite() {
        return (false, 0);
    }
    if let Some(d) = dist {
        let (bound, settled) = distance::lower_bound(d, g, a, b, Some(control));
        return match bound {
            Some(b_m) => (b_m > threshold, settled),
            None => (false, settled),
        };
    }
    let distance = |a, b| haversine(a, b) * SCALE;
    let mut heap = BinaryHeap::new();
    let mut distances = HashMap::new();
    for node in [g.edge_from(a.edge as usize), g.edge_to(a.edge as usize)] {
        let d = distance(a.point, g.coord(node));
        let bound = d + distance(g.coord(node), b.point);
        if !bound.is_finite() {
            return (false, 0);
        }
        // Both directions are allowed, irrespective of Direct's access.
        if d < *distances.get(&node).unwrap_or(&f64::INFINITY) {
            distances.insert(node, d);
            heap.push(Item { bound, distance: d, node });
        }
    }
    let targets = [g.edge_from(b.edge as usize), g.edge_to(b.edge as usize)];
    let budget = MAX_SETTLED.min(control.max_settled);
    let mut settled = 0;
    let mut work = control.batch();
    while let Some(Item { bound, distance: d, node }) = heap.pop() {
        if control.cancelled.load(AtomicOrdering::Relaxed) {
            return (false, settled);
        }
        if d > distances[&node] {
            continue;
        }
        if bound > threshold {
            return (true, settled);
        }
        if targets.contains(&node) || settled >= budget {
            return (false, settled);
        }
        if work.settle(settled).is_some() {
            return (false, settled);
        }
        settled += 1;
        for &de in g.out_arcs(node) {
            let to = g.head(de);
            let next = d + f64::from(g.edge_len((de >> 1) as usize)) * SCALE;
            if !next.is_finite() {
                return (false, settled);
            }
            if next < *distances.get(&to).unwrap_or(&f64::INFINITY) {
                let bound = next + distance(g.coord(to), b.point);
                if !bound.is_finite() {
                    return (false, settled);
                }
                distances.insert(to, next);
                heap.push(Item {
                    bound,
                    distance: next,
                    node: to,
                });
            }
        }
    }
    // Disconnection in the relaxed graph also rules out a shorter route.
    (true, settled)
}
