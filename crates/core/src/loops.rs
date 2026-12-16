//! A closed ride or walk near a requested length or riding time. Candidate
//! anchors are only a search aid: the answer is one continuous route, with
//! ordinary turn instructions and turn restrictions across every join.
//!
//! A loop past places (`plan_past`, docs/API.md, "Places on a loop") is the
//! same loop with its heading given and pass-by points on its legs: each
//! point on the leg whose straight line is nearest it, in order along it.
//! The anchors still set the length, so the places fit inside it.

use crate::cost::Metric;
use crate::graph::{Graph, NONE};
use crate::pass::{Pass, Passes};
use crate::route::{self, Route};
use crate::search::{Found, Search, SearchStopped, Snap};
use crate::snap::Snapper;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Distance(f64),
    Time(f64),
}

impl Target {
    pub fn value(self) -> f64 {
        match self {
            Self::Distance(v) | Self::Time(v) => v,
        }
    }

    pub fn measure(self, r: &Route) -> f64 {
        match self {
            Self::Distance(_) => r.distance,
            Self::Time(_) => r.time,
        }
    }

    pub fn estimated_metres(self, foot: bool) -> f64 {
        match self {
            Self::Distance(v) => v,
            Self::Time(v) => v * if foot { 1.25 } else { 4.0 },
        }
    }
}

pub const MAX_ERROR: f64 = 0.15;
pub const MAX_REUSE: f64 = 0.15;
const ATTEMPTS: usize = 12;

/// Destination on the sphere, metres at a clockwise bearing from north.
pub fn destination(start: [f64; 2], metres: f64, bearing: f64) -> [f64; 2] {
    let (lon, lat) = (start[0].to_radians(), start[1].to_radians());
    let arc = metres / 6_371_000.0;
    let y = (lat.sin() * arc.cos() + lat.cos() * arc.sin() * bearing.cos()).asin();
    let x = lon + (bearing.sin() * arc.sin() * lat.cos()).atan2(arc.cos() - lat.sin() * y.sin());
    [(x.to_degrees() + 180.0).rem_euclid(360.0) - 180.0, y.to_degrees()]
}

/// Fraction of travelled distance on physical street portions used at least
/// twice, counting *all* traversals of those portions, in either direction.
/// The disjoint halves of the starting street do not count as reuse.
pub fn reuse(g: &Graph, r: &Route, start: &Snap) -> f64 {
    let mut intervals: BTreeMap<u32, Vec<(f64, f64)>> = BTreeMap::new();
    for (i, p) in r.pieces.iter().enumerate() {
        let mut a = 0.0;
        let mut b = 1.0;
        if i == 0 {
            if p.de & 1 == 0 {
                a = start.frac;
            } else {
                b = start.frac;
            }
        }
        if i + 1 == r.pieces.len() {
            if p.de & 1 == 0 {
                b = start.frac;
            } else {
                a = start.frac;
            }
        }
        intervals.entry(p.de >> 1).or_default().push((a, b));
    }
    let mut repeated = 0.0;
    for (e, spans) in intervals {
        if spans.len() < 2 {
            continue;
        }
        let mut events: Vec<_> = spans.iter().flat_map(|&(a, b)| [(a, 1i32), (b, -1)]).collect();
        events.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut count, mut previous) = (0, 0.0);
        for (at, delta) in events {
            if count > 1 {
                repeated += (at - previous) * count as f64 * g.edge_len(e as usize) as f64;
            }
            count += delta;
            previous = at;
        }
    }
    repeated / r.distance.max(1.0)
}

/// Join partial anchor streets. Turning back at an artificial anchor removes
/// that spur, rather than inventing a stop or riding to the end of the street.
pub(crate) fn join(des: &mut Vec<u32>, next: &[u32]) {
    if des.last() == next.first() {
        des.extend_from_slice(&next[1..]);
    } else {
        des.extend_from_slice(next);
    }
    let mut clean = Vec::with_capacity(des.len());
    for &de in des.iter() {
        // Keep the first partial street, which fixes the actual start.
        if clean.len() > 1 && clean.last() == Some(&(de ^ 1)) {
            clean.pop();
        } else {
            clean.push(de);
        }
    }
    *des = clean;
}

pub(crate) fn legal(g: &Graph, m: &Metric, des: &[u32]) -> bool {
    let Some(&first) = des.first() else { return false };
    let mut state = first;
    for pair in des.windows(2) {
        if g.head(pair[0]) != g.tail(pair[1]) || !m.turn(pair[0], pair[1]).is_finite() {
            return false;
        }
        state = if m.p.foot { pair[1] } else { g.next_state::<true>(state, pair[1]) };
        if state == NONE {
            return false;
        }
    }
    true
}

/// Candidate anchor and search state for loop planning.
struct LoopEnv<'a, 'g> {
    g: &'a Graph,
    m: &'a Metric<'g>,
    snapper: &'a Snapper,
    search: &'a mut Search,
}

/// At most 12 triangles (three ordinary A* searches each), each with its own
/// work budget. Time matching uses the route's own unpenalized speeds.
/// None means no candidate met both quality bounds, never a disguised out/back.
pub fn plan(g: &Graph, m: &Metric, snapper: &Snapper, search: &mut Search, start: &Snap, target: Target, seed: i64) -> Result<Option<Route>, SearchStopped> {
    let original = search.control.clone();
    let result = plan_inner(
        LoopEnv {
            g,
            m,
            snapper,
            search: &mut *search,
        },
        start,
        target,
        &Shape::Seeded(seed),
        None,
    );
    search.control = original;
    result.map(|best| best.map(|b| b.route))
}

/// The heading a seed gives a loop's anchors, radians clockwise from north.
pub fn seed_heading(seed: i64) -> f64 {
    (seed.rem_euclid(1_000_003) as f64 * 2.399963229728653).rem_euclid(std::f64::consts::TAU)
}

/// How far from the start a loop's anchors are first put, metres: the
/// triangle's side, for a loop of `target` on foot or not.
pub fn first_radius(target: Target, foot: bool) -> f64 {
    target.estimated_metres(foot) / 3.8
}

/// Where a loop's two anchors are first put, on `heading`: about 60
/// degrees apart, each `first_radius` from the start.
pub fn first_anchors(start: [f64; 2], target: Target, foot: bool, heading: f64) -> [[f64; 2]; 2] {
    let r = first_radius(target, foot);
    ANCHOR_OFFSETS.map(|offset| destination(start, r, heading + offset))
}

/// The anchors' bearings either side of the heading, radians.
const ANCHOR_OFFSETS: [f64; 2] = [-0.52, 0.52];

/// A loop past places: its route, and which of the points it passes.
pub struct Past {
    pub route: Route,
    pub passed: Vec<bool>,
}

/// A loop past `points` (docs/API.md, "Places on a loop"): `plan`'s loop
/// with its anchors on `heading` rather than a seed's, each point passed as
/// a pass-by point (`Search::route_passing_penalized`) on the leg whose
/// straight line is nearest it. The length, reuse and turn rules are
/// `plan`'s, so the points fit inside the loop's length. A direction that
/// fails sways a little either side of the heading, never round to
/// another side of the start. A loop within both bounds that passes at
/// least one point is put to `accept` (the caller's own checks, as the
/// rider would see the loop), and counts only if it says yes. Among those,
/// the first that passes them all is taken; failing that, the one that
/// passes the most, then `plan`'s own order. None, as for `plan`, when no
/// candidate met both bounds and `accept`.
#[allow(clippy::too_many_arguments)]
pub fn plan_past(
    g: &Graph,
    m: &Metric,
    snapper: &Snapper,
    search: &mut Search,
    start: &Snap,
    target: Target,
    heading: f64,
    points: &[Pass],
    accept: &mut dyn FnMut(&Route) -> bool,
) -> Result<Option<Past>, SearchStopped> {
    let original = search.control.clone();
    let result = plan_inner(
        LoopEnv {
            g,
            m,
            snapper,
            search: &mut *search,
        },
        start,
        target,
        &Shape::Past { heading, points },
        Some(accept),
    );
    search.control = original;
    result
}

/// What steers a loop's anchors.
enum Shape<'a> {
    /// A heading from the seed, turned a quarter after a direction fails.
    Seeded(i64),
    /// A heading given, and the points to pass on the way.
    Past { heading: f64, points: &'a [Pass] },
}

/// How far a loop past places sways from its heading, in turn, radians.
const SWAY: [f64; 5] = [0.0, 0.3, -0.3, 0.6, -0.6];
/// Loops past every point compared before the best is taken: the first,
/// since the caller's checks already hold it to the plain loop (evaluating
/// two adds roughly 40 ms at the median in city benchmarks).
const PAST_CANDIDATES: usize = 1;

/// Each point's leg on the triangle `corners` (start, anchor, anchor), and
/// how far along that leg's straight line it is: per leg, the points'
/// indexes in order along it.
fn legs_for(corners: [[f64; 2]; 3], points: &[Pass]) -> [Vec<usize>; 3] {
    let origin = corners[0];
    let k = origin[1].to_radians().cos();
    let xy = |p: [f64; 2]| [(p[0] - origin[0]) * k * 111_320.0, (p[1] - origin[1]) * 110_540.0];
    let c = corners.map(xy);
    let mut legs: [Vec<(f64, usize)>; 3] = Default::default();
    for (i, p) in points.iter().enumerate() {
        let q = xy(p.point);
        let mut best = (f64::INFINITY, 0, 0.0);
        for leg in 0..3 {
            let (a, b) = (c[leg], c[(leg + 1) % 3]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let len2 = dx * dx + dy * dy;
            let t = if len2 > 0.0 {
                (((q[0] - a[0]) * dx + (q[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let d = (a[0] + t * dx - q[0]).hypot(a[1] + t * dy - q[1]);
            if d < best.0 {
                best = (d, leg, t);
            }
        }
        legs[best.1].push((best.2, i));
    }
    legs.map(|mut l| {
        l.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        l.into_iter().map(|x| x.1).collect()
    })
}

/// Whether a loop's directions from `start` back to it pass `pass`.
fn passes(des: &[u32], start: &Snap, pass: &Pass) -> bool {
    Passes::new(vec![pass.clone()]).locate(des, start, start)[0].is_some()
}

fn plan_inner(
    env: LoopEnv<'_, '_>,
    start: &Snap,
    target: Target,
    shape: &Shape,
    mut accept: Option<&mut dyn FnMut(&Route) -> bool>,
) -> Result<Option<Past>, SearchStopped> {
    let LoopEnv { g, m, snapper, search } = env;
    if !target.value().is_finite() || target.value() <= 0.0 {
        return Ok(None);
    }
    let request_control = search.control.clone();
    let budget = search
        .control
        .max_settled
        .min((target.estimated_metres(m.p.foot) * 180.0).clamp(500_000.0, 8_000_000.0) as usize);
    let leg_budget = (budget / 4).clamp(100_000, 1_000_000);
    let mut settled = 0;
    let mut exhausted = false;
    let initial_radius = target.estimated_metres(m.p.foot) / 3.8;
    let mut radius = initial_radius;
    let mut best: Option<(f64, Route, Vec<bool>)> = None;
    let mut candidates = 0;
    let mut direction = 0;
    let mut retries = 0;
    let (heading, places, enough) = match *shape {
        Shape::Seeded(seed) => (seed_heading(seed), &[][..], 4),
        Shape::Past { heading, points } => (heading, points, PAST_CANDIDATES),
    };
    let past = matches!(shape, Shape::Past { .. });
    for _ in 0..ATTEMPTS {
        if search.control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SearchStopped::Cancelled);
        }
        if settled >= budget {
            exhausted = true;
            break;
        }
        if retries == 3 {
            direction += 1;
            retries = 0;
            radius = initial_radius;
        }
        retries += 1;
        let angle = if past {
            heading + SWAY[direction % SWAY.len()]
        } else {
            heading + direction as f64 * std::f64::consts::FRAC_PI_2
        };
        let anchors: Option<Vec<_>> = ANCHOR_OFFSETS
            .into_iter()
            .map(|offset| snapper.snap(g, m, destination(start.point, radius, angle + offset), (radius * 0.3).clamp(200.0, 1500.0)))
            .collect();
        let Some(anchors) = anchors else {
            radius *= 0.9;
            continue;
        };
        let points = [*start, anchors[0], anchors[1], *start];
        let on_legs = legs_for([start.point, anchors[0].point, anchors[1].point], places);
        let mut used = HashSet::new();
        let mut des = Vec::new();
        for (leg, pair) in points.windows(2).enumerate() {
            search.control = request_control.for_leg();
            search.control.max_settled = budget.saturating_sub(settled).min(leg_budget);
            // The leg's points that some stretch it can ride passes.
            let passing: Vec<Pass> = on_legs[leg]
                .iter()
                .map(|&i| places[i].clone().through(g, m, &pair[0], &pair[1]))
                .filter(|p| !p.is_empty())
                .collect();
            let mut found = if passing.is_empty() {
                search.route_penalized(g, m, &pair[0], &pair[1], &used)
            } else {
                search.route_passing_penalized(g, m, &pair[0], &pair[1], &Passes::new(passing.clone()), &used)
            };
            settled += search.settled;
            if !passing.is_empty() && found.is_none() && !matches!(search.stopped, Some(SearchStopped::Cancelled)) && settled < budget {
                // No way past them on this leg within its work: the leg
                // without them, so the loop can still be made.
                search.control = request_control.for_leg();
                search.control.max_settled = budget.saturating_sub(settled).min(leg_budget);
                found = search.route_penalized(g, m, &pair[0], &pair[1], &used);
                settled += search.settled;
            }
            match search.stopped {
                Some(SearchStopped::Cancelled) => return Err(SearchStopped::Cancelled),
                Some(SearchStopped::Exhausted) => {
                    exhausted = true;
                    des.clear();
                    break;
                }
                None => {}
            }
            let Some(found) = found else {
                des.clear();
                break;
            };
            used.extend(found.des.iter().map(|de| de >> 1));
            join(&mut des, &found.des);
        }
        if des.len() < 3 || des[0] >> 1 != start.edge || des.last().unwrap() >> 1 != start.edge || (!m.sided() && !legal(g, m, &des)) {
            continue;
        }
        let sided = if m.sided() {
            let Some(found) = crate::search::sides::along(g, m, &des, start, start) else {
                continue;
            };
            Some(found)
        } else {
            None
        };
        let found = Found {
            sides: Vec::new(),
            des,
            weight: 0.0,
            same_edge: false,
            settled,
        };
        let mut found = sided.unwrap_or(found);
        found.settled = settled;
        let mut r = route::assemble(g, m, &found, start, start);
        // Joining can remove spurs; price the continuous route again without
        // the reuse penalties, including its two partial start/end pieces.
        if !m.sided() {
            r.weight = r
                .pieces
                .iter()
                .map(|p| m.weight(p.de) * (p.len / (g.edge_len((p.de >> 1) as usize) as f64).max(1e-9)) as f32)
                .sum::<f32>()
                + r.pieces.windows(2).map(|p| m.turn(p[0].de, p[1].de)).sum::<f32>();
        }
        let ratio = target.measure(&r) / target.value();
        let reuse = reuse(g, &r, start);
        if (ratio - 1.0).abs() <= MAX_ERROR && reuse <= MAX_REUSE {
            let busy = r
                .pieces
                .iter()
                .filter(|p| g.way_of(p.de).level == crate::kinds::BUSY)
                .map(|p| p.len)
                .sum::<f64>()
                / r.distance;
            let explore = matches!(m.p.rules.as_str(), "gh-fun" | "explore-walk");
            let score = if explore { busy * 10.0 } else { 0.0 } + (ratio - 1.0).abs() * 0.01 + reuse * 0.05 + r.weight as f64 / r.distance * 0.001;
            // A loop past places: each point it misses outweighs any score.
            let des: Vec<u32> = r.pieces.iter().map(|p| p.de).collect();
            let passed: Vec<bool> = places.iter().map(|p| passes(&des, start, p)).collect();
            let missed = passed.iter().filter(|&&x| !x).count();
            let score = score + missed as f64 * 100.0;
            // Past places: none passed, or the caller's checks failed, is no
            // loop; its length was right, so the next sways instead.
            if let Some(accept) = accept.as_mut()
                && (missed == places.len() || !accept(&r))
            {
                direction += 1;
                retries = 0;
                radius = initial_radius;
                continue;
            }
            if best.as_ref().is_none_or(|b| score < b.0) {
                best = Some((score, r, passed));
            }
            if missed == 0 {
                candidates += 1;
                if candidates >= enough {
                    break;
                }
                direction += 1;
                retries = 0;
                radius = initial_radius;
            } else if ratio > 0.0 {
                radius *= (1.0 / ratio).clamp(0.65, 1.5);
            }
        } else if ratio > 0.0 {
            radius *= (1.0 / ratio).clamp(0.65, 1.5);
        }
    }
    if search.control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(SearchStopped::Cancelled);
    }
    if let Some((_, mut route, passed)) = best {
        route.settled = settled;
        Ok(Some(Past { route, passed }))
    } else if exhausted {
        Err(SearchStopped::Exhausted)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support as support;

    #[test]
    fn places_go_on_the_nearest_leg_in_order_along_it() {
        let k = 1.0 / (111_320.0 * 38.6f64.to_radians().cos());
        let at = |x: f64, y: f64| [-90.0 + x * k, 38.6 + y / 110_540.0];
        // Start, an anchor 1 km east, one 1 km north-east.
        let corners = [at(0.0, 0.0), at(1000.0, 0.0), at(500.0, 866.0)];
        let pass = |x: f64, y: f64| Pass::from_stretches(at(x, y), 40.0, Vec::new());
        let points = [
            pass(700.0, -50.0), // out east, late
            pass(200.0, 30.0),  // out east, early
            pass(800.0, 400.0), // across, between the anchors
            pass(200.0, 400.0), // home
        ];
        assert_eq!(legs_for(corners, &points), [vec![1, 0], vec![2], vec![3]]);
        // A heading's first anchors are 60 degrees apart, a triangle's side from the start.
        let target = Target::Distance(3800.0);
        let [a, b] = first_anchors(corners[0], target, false, 0.0);
        let r = first_radius(target, false);
        assert!((crate::geo::haversine(corners[0], a) - r).abs() < 1.0 && (crate::geo::haversine(a, b) / r - 1.0).abs() < 0.01);
        assert!(a[0] < corners[0][0] && b[0] > corners[0][0], "north, either side");
    }

    #[test]
    fn joining_drops_anchor_spurs_but_keeps_the_start() {
        let mut des = vec![0, 2, 4];
        join(&mut des, &[4, 6, 8]);
        assert_eq!(des, [0, 2, 4, 6, 8]);
        let mut des = vec![0, 2, 4];
        join(&mut des, &[5, 3, 6, 8]);
        assert_eq!(des, [0, 6, 8]);
    }

    #[test]
    fn a_join_cannot_reset_turn_restriction_history() {
        let mut n = support::Network::new(&[
            [-900000000, 380000000],
            [-899990000, 380000000],
            [-899980000, 380000000],
            [-899970000, 380000000],
        ]);
        for (a, b) in [(0, 1), (1, 2), (2, 3)] {
            n.edge(a, b);
        }
        let mut g = n.build();
        let ex = crate::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let mut flags = g.node_flags.to_vec();
        for node in ex.junctions {
            flags[node as usize] |= u32::from(crate::kinds::N_VIA_BAN);
        }
        g.node_flags = flags.leak();
        g.via_states = ex.states.leak();
        g.via_turns = ex.turns.leak();
        g.via_back = ex.back.leak();
        g.via_clones = ex.clones.leak();
        let bike = Metric::cached(&g, support::plain());
        assert!(legal(&g, &bike, &[0, 2]));
        assert!(legal(&g, &bike, &[2, 4]));
        let mut joined = vec![0, 2];
        join(&mut joined, &[2, 4]);
        assert!(!legal(&g, &bike, &joined), "a banned sequence across the anchor must be rejected");
        let foot = Metric::cached(&g, crate::cost::Params::builtin("walk-explore", None).unwrap());
        assert!(legal(&g, &foot, &joined), "walkers ignore bike turn bans");
    }
}
