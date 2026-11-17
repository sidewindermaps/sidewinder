//! A closed ride or walk near a requested length or riding time. Candidate
//! anchors are only a search aid: the answer is one continuous route, with
//! ordinary turn instructions and turn restrictions across every join.

use crate::cost::Metric;
use crate::graph::{Graph, NONE};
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
                repeated += (at - previous) * count as f64 * g.edge_len[e as usize] as f64;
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

/// At most 12 triangles (three ordinary A* searches each), each with its own
/// work budget. Time matching uses the route's own unpenalized speeds.
/// None means no candidate met both quality bounds, never a disguised out/back.
#[allow(clippy::too_many_arguments)]
pub fn plan(g: &Graph, m: &Metric, snapper: &Snapper, search: &mut Search, start: &Snap, target: Target, seed: i64) -> Result<Option<Route>, SearchStopped> {
    let original = search.control.clone();
    let result = plan_inner(g, m, snapper, search, start, target, seed);
    search.control = original;
    result
}

#[allow(clippy::too_many_arguments)]
fn plan_inner(g: &Graph, m: &Metric, snapper: &Snapper, search: &mut Search, start: &Snap, target: Target, seed: i64) -> Result<Option<Route>, SearchStopped> {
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
    let mut best: Option<(f64, Route)> = None;
    let mut candidates = 0;
    let mut direction = 0;
    let mut retries = 0;
    let heading = (seed.rem_euclid(1_000_003) as f64 * 2.399963229728653).rem_euclid(std::f64::consts::TAU);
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
        let angle = heading + direction as f64 * std::f64::consts::FRAC_PI_2;
        let anchors: Option<Vec<_>> = [-0.52, 0.52]
            .into_iter()
            .map(|offset| snapper.snap(g, m, destination(start.point, radius, angle + offset), (radius * 0.3).clamp(200.0, 1500.0)))
            .collect();
        let Some(anchors) = anchors else {
            radius *= 0.9;
            continue;
        };
        let points = [*start, anchors[0], anchors[1], *start];
        let mut used = HashSet::new();
        let mut des = Vec::new();
        for pair in points.windows(2) {
            search.control = request_control.for_leg();
            search.control.max_settled = budget.saturating_sub(settled).min(leg_budget);
            let found = search.route_penalized(g, m, &pair[0], &pair[1], &used);
            settled += search.settled;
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
                .map(|p| m.weight(p.de) * (p.len / (g.edge_len[(p.de >> 1) as usize] as f64).max(1e-9)) as f32)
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
            candidates += 1;
            if best.as_ref().is_none_or(|b| score < b.0) {
                best = Some((score, r));
            }
            if candidates >= 4 {
                break;
            }
            direction += 1;
            retries = 0;
            radius = initial_radius;
        } else if ratio > 0.0 {
            radius *= (1.0 / ratio).clamp(0.65, 1.5);
        }
    }
    if search.control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(SearchStopped::Cancelled);
    }
    if let Some((_, mut r)) = best {
        r.settled = settled;
        Ok(Some(r))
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
            flags[node as usize] |= crate::kinds::N_VIA_BAN;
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
