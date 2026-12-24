//! `passPlaces` on a loop (docs/API.md, "Places on a loop"): a loop
//! that passes a few places worth seeing, chosen by the engine, and says which.
//!
//! The loop is planned as asked first (the plain loop: exactly the answer
//! without `passPlaces`). Then the places within the loop's reach come from
//! the place source, around the start, and meet the floors (and `only`, if
//! set). Places within `within` of the start (measured to an outline's edge,
//! not merely inside it) are not planned past and don't count toward `max` or
//! the plain loop's worth, though they are still named when passed. For each
//! of `HEADINGS` headings, the places near the triangle a loop on that heading
//! starts from form that heading's pool, valued at worth less a price for how
//! far each is off it. The seed order builds one set per heading, preferring
//! unseen places and fresh subsets (when a cluster has more than `max` places
//! or places closer than `APART_M`) and then fresh directions, so "try another"
//! gives a different loop where the pool allows. The loop is planned again on
//! that set's heading, its places as pass-by points (`loops::plan_past`): the
//! same length, reuse and turn rules as any loop, so the places fit inside the
//! rider's length. Each loop the search makes within the target is checked
//! against the plain loop as the rider would see it (by bike, no more busy
//! riding than the plain loop's plus `BUSY_SLACK_M`, `LOOP_BUSY_SHARE` of its
//! length, and the union of the passed places' unavoidable busy approaches up
//! to `MAX_PLACE_BUSY_M` per place and `MAX_SET_BUSY_M` per loop, and no more
//! unlit busy crossings; on every trip, no more spurs; and more worth named
//! than the plain loop passes anyway), and one that fails sways to another
//! direction. When every place of a set is dropped, one more set is tried
//! (`SETS_TRIED` in all, including sets whose places are all unreachable) that
//! shares no place with the ones already dropped, then the plain loop. Nothing
//! here fails a request that the plain loop answers.

use super::*;
use crate::shape::{shape, traffic_level};
use sidewinder_core::kinds::BUSY;
use sidewinder_core::loops::{self, Target};
use sidewinder_core::search::{Search, SearchStopped};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

/// Places asked of the source around a loop's start: its bins spread them
/// by bearing.
const LOOP_LIMIT: usize = 60;
/// Headings a set is made for, evenly around the start.
const HEADINGS: usize = 24;
/// Sets planned past, at most, before the answer is the plain loop.
const SETS_TRIED: usize = 2;
/// A loop can bend this share of its first radius out to pass a place
/// (`pull`), within `PULL_M`.
const PULL_SHARE: f64 = 0.25;
const PULL_M: std::ops::RangeInclusive<f64> = 150.0..=1500.0;
/// Speeds that price a place's distance off a loop's triangle, m/s: the
/// loop planner's own guesses (`Target::estimated_metres`).
const BIKE_MS: f64 = 4.0;
const WALK_MS: f64 = 1.25;
/// Busy metres a loop past places may add for a place that can only be
/// reached on busy streets: at most this much per passed place, and at most
/// `MAX_SET_BUSY_M` across all passed places in the loop.
const MAX_PLACE_BUSY_M: f64 = 300.0;
const MAX_SET_BUSY_M: f64 = 600.0;
/// Straight-line distance from a place at which a non-busy stretch counts as
/// having reached the wider non-busy street network.
const APPROACH_ESCAPE_M: f64 = 400.0;
/// Travelled-distance and settled-state caps for one direction of the
/// unavoidable-busy-approach search.
const APPROACH_MAX_DIST_M: f64 = 2000.0;
const APPROACH_MAX_SETTLED: usize = 4000;

/// A loop as `/v1/loop` asked for it, and its plain answer.
pub(crate) struct LoopTrip<'a> {
    pub p: &'a Params,
    pub map: &'a Map,
    pub m: &'a Arc<Metric<'static>>,
    /// The requested start point, before snapping.
    pub from: [f64; 2],
    pub start: &'a Snap,
    pub target: Target,
    pub seed: i64,
    pub control: &'a SearchControl,
}

/// A place a loop can pass.
struct Spot {
    row: Value,
    id: String,
    name: String,
    src: u64,
    worth: f64,
    outline: Option<Arc<Outline>>,
    point: [f64; 2],
    fitter: Fitter,
}

/// One heading's candidate pool: `(value, spot index)`, best first.
#[derive(Clone, Debug)]
struct Heading {
    heading: f64,
    pool: Vec<(f64, usize)>,
}

/// One heading's set: indexes into the spots, best first.
#[derive(Clone, Debug, PartialEq)]
struct Set {
    heading: f64,
    spots: Vec<usize>,
    score: f64,
}

/// What a loop past places came to: the route to answer (None: the plain
/// loop), and its `passPlaces`.
pub(crate) struct LoopOutcome {
    pub route: Option<Route>,
    pub outcome: Outcome,
}

/// The circle's line the source is asked along: from the start, round an
/// octagon at half `reach`, so a corridor of a little over half `reach`
/// covers the whole disc, and the source's bins spread places by bearing.
fn around(start: [f64; 2], reach: f64) -> (Vec<[f64; 2]>, f64) {
    let ring = reach / 2.0;
    let mut line = vec![start];
    for k in 0..=8 {
        line.push(loops::destination(start, ring, k as f64 * std::f64::consts::FRAC_PI_4));
    }
    (line, reach * 0.54)
}

/// Spots within `pull` of a triangle's line, valued at their worth less
/// `PER_MINUTE` a minute of the way out to them and back (beyond `within`)
/// at `speed`, keeping only those worth more than their way, best first.
fn pool_for(spots: &[Spot], triangle: &[[f64; 2]], ask: &Ask, pull: f64, speed: f64) -> Vec<(f64, usize)> {
    let mut valued: Vec<(f64, usize)> = spots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let off = s.fitter.closest(triangle, 0..=triangle.len() - 1).0;
            let value = s.worth - PER_MINUTE * 2.0 * (off - ask.within).max(0.0) / speed / 60.0;
            (off <= pull && value > 0.0).then_some((value, i))
        })
        .collect();
    valued.sort_by(|a, b| b.0.total_cmp(&a.0).then(spots[a.1].id.cmp(&spots[b.1].id)));
    valued
}

/// Greedily picks up to `max` spots from `ordered` (starting cyclically at
/// `start`, optionally skipping `skip`), keeping every pair at least
/// `APART_M` apart.
fn greedy_pick(spots: &[Spot], ordered: &[(f64, usize)], max: usize, start: usize, skip: Option<usize>) -> (Vec<usize>, f64) {
    let n = ordered.len();
    let mut chosen: Vec<usize> = Vec::new();
    let mut score = 0.0;
    for k in 0..n {
        if chosen.len() == max {
            break;
        }
        let (value, i) = ordered[(start + k) % n];
        if skip == Some(i) {
            continue;
        }
        if chosen.iter().any(|&j| haversine(spots[i].point, spots[j].point) < APART_M) {
            continue;
        }
        chosen.push(i);
        score += value;
    }
    (chosen, score)
}

/// Canonical sorted spot list, for checking whether a set repeats an earlier one.
fn canonical(chosen: &[usize]) -> Vec<usize> {
    let mut c = chosen.to_vec();
    c.sort_unstable();
    c
}

/// Picks a set from one heading's `pool`, preferring less-shown spots first
/// and varying the subset when the primary pick already appeared in `used`
/// (as happens in a small cluster with more than `max` places or places closer
/// than `APART_M`). Returns `(chosen, score, shown_sum, is_repeat)`.
fn pick_from_pool(spots: &[Spot], pool: &[(f64, usize)], max: usize, shown: &[usize], used: &[Vec<usize>]) -> (Vec<usize>, f64, usize, bool) {
    let mut ordered: Vec<(f64, usize)> = pool.to_vec();
    ordered.sort_by(|a, b| shown[a.1].cmp(&shown[b.1]).then(b.0.total_cmp(&a.0)).then(spots[a.1].id.cmp(&spots[b.1].id)));
    let (primary, primary_score) = greedy_pick(spots, &ordered, max, 0, None);
    let primary_shown: usize = primary.iter().map(|&i| shown[i]).sum();
    let primary_canon = canonical(&primary);
    if !used.contains(&primary_canon) {
        return (primary, primary_score, primary_shown, false);
    }
    // Primary set already appeared: look for a fresh subset of at least the
    // same size by rotating the start or leaving out one place of `primary`.
    let mut best_alt: Option<(usize, f64, Vec<usize>)> = None;
    let mut consider = |cand: Vec<usize>, score: f64| {
        if cand.len() < primary.len() {
            return;
        }
        let canon = canonical(&cand);
        if used.contains(&canon) {
            return;
        }
        let s_sum: usize = cand.iter().map(|&i| shown[i]).sum();
        let better = match &best_alt {
            None => true,
            Some((b_sum, b_score, _)) => s_sum < *b_sum || (s_sum == *b_sum && score > *b_score + 1e-9),
        };
        if better {
            best_alt = Some((s_sum, score, cand));
        }
    };
    let rot_cap = ordered.len().min(max * 3);
    for start in 1..rot_cap {
        let (cand, score) = greedy_pick(spots, &ordered, max, start, None);
        consider(cand, score);
    }
    if ordered.len() > primary.len() {
        let sub_starts = if ordered.len() <= 12 { ordered.len() } else { 1 };
        for &drop_i in &primary {
            for start in 0..sub_starts {
                let (cand, score) = greedy_pick(spots, &ordered, max, start, Some(drop_i));
                consider(cand, score);
            }
        }
    }
    match best_alt {
        Some((s_sum, score, cand)) => (cand, score, s_sum, false),
        None => (primary, primary_score, primary_shown, true),
    }
}

/// The sets in the order seeds take them: the best first, then each time a
/// heading with a fresh set (varying which places and subset when a cluster
/// has more than `max` or spaced-apart alternatives), sharing the fewest
/// previously shown places, then the heading farthest round from those before
/// it, then the best score.
fn seed_order(spots: &[Spot], mut headings: Vec<Heading>, max: usize) -> Vec<Set> {
    let mut order: Vec<Set> = Vec::new();
    let mut shown = vec![0usize; spots.len()];
    let mut used: Vec<Vec<usize>> = Vec::new();
    while !headings.is_empty() {
        let gap = |heading: f64| {
            order
                .iter()
                .map(|o| {
                    let d = (heading - o.heading).rem_euclid(std::f64::consts::TAU);
                    d.min(std::f64::consts::TAU - d)
                })
                .fold(std::f64::consts::PI, f64::min)
        };
        struct Choice {
            idx: usize,
            key: (bool, usize, i64),
            score: f64,
            chosen: Vec<usize>,
        }
        let mut best: Option<Choice> = None;
        for (idx, h) in headings.iter().enumerate() {
            let (chosen, score, shown_sum, repeat) = pick_from_pool(spots, &h.pool, max, &shown, &used);
            if chosen.is_empty() {
                continue;
            }
            // Headings in steps of 15 degrees, so near-equal gaps fall to the score.
            let key = (repeat, shown_sum, -(gap(h.heading).to_degrees() / 15.0).round() as i64);
            let better = match &best {
                None => true,
                Some(b) => key.cmp(&b.key).then(b.score.total_cmp(&score)).then(idx.cmp(&b.idx)).is_lt(),
            };
            if better {
                best = Some(Choice { idx, key, score, chosen });
            }
        }
        let Some(Choice { idx, score, chosen, .. }) = best else { break };
        let heading = headings.remove(idx).heading;
        for &i in &chosen {
            shown[i] += 1;
        }
        let canon = canonical(&chosen);
        if !used.contains(&canon) {
            used.push(canon);
        }
        order.push(Set { heading, spots: chosen, score });
    }
    order
}

/// Picks a retry set that shares no place with `failed`: first scans `order`
/// starting half the order on from `first` (so the next seed doesn't get the
/// same loop when several disjoint sets exist); if every set in `order` shares
/// a failed place, rebuilds sets from `headings` without `failed`.
fn next_disjoint_set(spots: &[Spot], order: &[Set], headings: &[Heading], first: usize, seed: i64, max: usize, failed: &[usize]) -> Option<Set> {
    let n = order.len();
    let stride = (n / 2).max(1);
    for k in 0..n {
        let idx = (first + stride + k) % n;
        if idx == first {
            continue;
        }
        let set = &order[idx];
        if !set.spots.iter().any(|i| failed.contains(i)) {
            return Some(set.clone());
        }
    }
    let remaining: Vec<Heading> = headings
        .iter()
        .filter_map(|h| {
            let pool: Vec<(f64, usize)> = h.pool.iter().copied().filter(|(_, i)| !failed.contains(i)).collect();
            (!pool.is_empty()).then_some(Heading { heading: h.heading, pool })
        })
        .collect();
    let fresh = seed_order(spots, remaining, max);
    if fresh.is_empty() {
        return None;
    }
    Some(fresh[seed.rem_euclid(fresh.len() as i64) as usize].clone())
}

/// Whether `de` counts as busy riding in the answer.
fn is_busy(g: &Graph, m: &Metric, de: u32) -> bool {
    traffic_level(g, m, de) == BUSY
}

/// A place's least-busy approach: the busy stretches (undirected edge ids) it
/// uses, and its own capped allowance (`<= MAX_PLACE_BUSY_M`).
#[derive(Clone, Debug, Default)]
struct Approach {
    edges: Vec<u32>,
    capped_m: f64,
}

impl Approach {
    fn none() -> Self {
        Self::default()
    }
}

/// Combined busy-approach allowance for a set of passed places: each busy
/// stretch in the union of their approaches is counted once (capped at
/// `MAX_PLACE_BUSY_M`), and the total is capped by both the sum of the places'
/// own caps (`MAX_PLACE_BUSY_M` each) and `MAX_SET_BUSY_M`.
fn approach_allowance(g: &Graph, approaches: &[&Approach]) -> f64 {
    let mut edges: Vec<u32> = Vec::new();
    let mut cap_sum = 0.0;
    for a in approaches {
        if a.capped_m <= 0.0 {
            continue;
        }
        edges.extend_from_slice(&a.edges);
        cap_sum += a.capped_m;
    }
    edges.sort_unstable();
    edges.dedup();
    let union_m: f64 = edges.iter().map(|&e| f64::from(g.edge_len(e as usize)).min(MAX_PLACE_BUSY_M)).sum();
    union_m.min(cap_sum).min(MAX_SET_BUSY_M)
}

enum Escape {
    /// Escaped to `start_edge` or a non-busy stretch `APPROACH_ESCAPE_M` away.
    Found { origin: u32, busy: f64, edges: Vec<u32> },
    /// Every path reached `limit` busy metres without escaping; carries the
    /// busy stretches on the cheapest path that crossed `limit`.
    Capped(Vec<u32>),
    /// No path reached an escape or `limit` (dead end or distance cap).
    None,
}

struct EscapeCtx<'a, 'b> {
    g: &'a Graph,
    m: &'a Metric<'b>,
    place_point: [f64; 2],
    start_edge: u32,
    control: &'a SearchControl,
}

/// Multi-source Dijkstra from `seeds` (`(directed_edge, initial_busy_m)`) in
/// one direction (`forward`: leaving `head`; backward: entering `tail`)
/// without U-turns, until reaching `start_edge` or a non-busy stretch at least
/// `APPROACH_ESCAPE_M` from `place_point`, capped at `limit` busy metres and
/// `APPROACH_MAX_SETTLED` settled states. Charges every settled state to
/// `control`.
fn escape_busy(ctx: &EscapeCtx<'_, '_>, seeds: &[(u32, f64)], forward: bool, limit: f64) -> Result<Escape, SearchStopped> {
    let (g, m, place_point, start_edge, control) = (ctx.g, ctx.m, ctx.place_point, ctx.start_edge, ctx.control);
    if limit <= 0.0 || seeds.is_empty() {
        return Ok(Escape::None);
    }
    let mut heap: BinaryHeap<Reverse<(u64, u64, u32)>> = BinaryHeap::new();
    let mut best: HashMap<u32, (f64, f64)> = HashMap::new();
    let mut parent: HashMap<u32, u32> = HashMap::new();
    let mut capped_at: Option<(f64, u32, Option<u32>)> = None;
    let mut note_cap = |nbusy: f64, next: u32, prev: Option<u32>| {
        let better = match capped_at {
            None => true,
            Some((b, e, _)) => nbusy.total_cmp(&b).then(next.cmp(&e)).is_lt(),
        };
        if better {
            capped_at = Some((nbusy, next, prev));
        }
    };
    for &(de, init_busy) in seeds {
        if init_busy >= limit {
            note_cap(init_busy, de, None);
            continue;
        }
        if best.get(&de).is_none_or(|&(bb, bd)| (init_busy, 0.0) < (bb, bd)) {
            best.insert(de, (init_busy, 0.0));
            heap.push(Reverse((init_busy.to_bits(), 0.0f64.to_bits(), de)));
        }
    }
    let trace = |end_de: u32, extra_de: Option<u32>, parent: &HashMap<u32, u32>| -> (u32, Vec<u32>) {
        let mut edges = Vec::new();
        if let Some(de) = extra_de
            && (de >> 1) != start_edge
            && is_busy(g, m, de)
        {
            edges.push(de >> 1);
        }
        let mut cur = end_de;
        loop {
            if (cur >> 1) != start_edge && is_busy(g, m, cur) {
                edges.push(cur >> 1);
            }
            match parent.get(&cur) {
                Some(&prev) => cur = prev,
                None => return (cur, edges),
            }
        }
    };
    let mut settled = 0usize;
    while let Some(Reverse((b_bits, d_bits, cur))) = heap.pop() {
        let busy = f64::from_bits(b_bits);
        let dist = f64::from_bits(d_bits);
        if best.get(&cur).is_some_and(|&(bb, bd)| (bb, bd) < (busy, dist)) {
            continue;
        }
        if let Some(reason) = control.settle(settled) {
            return Err(reason);
        }
        settled += 1;
        if (cur >> 1) == start_edge {
            let (origin, edges) = trace(cur, None, &parent);
            return Ok(Escape::Found { origin, busy, edges });
        }
        if !is_busy(g, m, cur) {
            let far = if forward { g.head(cur) } else { g.tail(cur) };
            if haversine(place_point, g.coord(far)) >= APPROACH_ESCAPE_M {
                let (origin, edges) = trace(cur, None, &parent);
                return Ok(Escape::Found { origin, busy, edges });
            }
        }
        if settled >= APPROACH_MAX_SETTLED {
            return Err(SearchStopped::Exhausted);
        }
        let v = if forward { g.head(cur) } else { g.tail(cur) };
        for &arc in g.out_arcs(v) {
            let next = if forward { arc } else { arc ^ 1 };
            if next == cur ^ 1 || !m.usable(next) {
                continue;
            }
            let legal_turn = if forward { m.turn(cur, next) } else { m.turn(next, cur) };
            if !legal_turn.is_finite() {
                continue;
            }
            let len = f64::from(g.edge_len((next >> 1) as usize));
            let ndist = dist + len;
            if ndist > APPROACH_MAX_DIST_M {
                continue;
            }
            let nbusy = busy + if (next >> 1) != start_edge && is_busy(g, m, next) { len } else { 0.0 };
            if nbusy >= limit {
                note_cap(nbusy, next, Some(cur));
                continue;
            }
            if best.get(&next).is_none_or(|&(bb, bd)| (nbusy, ndist) < (bb, bd)) {
                best.insert(next, (nbusy, ndist));
                parent.insert(next, cur);
                heap.push(Reverse((nbusy.to_bits(), ndist.to_bits(), next)));
            }
        }
    }
    Ok(match capped_at {
        Some((_, next, Some(prev))) => Escape::Capped(trace(prev, Some(next), &parent).1),
        Some((_, de, None)) => {
            let mut edges = Vec::new();
            if (de >> 1) != start_edge && is_busy(g, m, de) {
                edges.push(de >> 1);
            }
            Escape::Capped(edges)
        }
        None => Escape::None,
    })
}

/// Least-busy through-approach into and out of `pass` (one multi-source search
/// backward and one forward from all passing stretches at once), capped at
/// `cap` and charged to `control`. Returns empty (`0 m`) whenever a non-busy
/// stretch passing the place connects to the non-busy network.
fn approach_busy(g: &Graph, m: &Metric, pass: &Pass, start_edge: u32, cap: f64, control: &SearchControl) -> Result<Approach, SearchStopped> {
    control.request_result()?;
    let mut dirs: Vec<(bool, u32)> = Vec::new();
    for &e in pass.edges() {
        for de in [e * 2, e * 2 + 1] {
            if m.usable(de) {
                dirs.push((is_busy(g, m, de), de));
            }
        }
    }
    if dirs.is_empty() {
        return Ok(Approach::none());
    }
    let self_busy = |de: u32, busy: bool| -> f64 {
        if busy && (de >> 1) != start_edge {
            f64::from(g.edge_len((de >> 1) as usize))
        } else {
            0.0
        }
    };
    let ctx = EscapeCtx {
        g,
        m,
        place_point: pass.point,
        start_edge,
        control,
    };
    let in_seeds: Vec<(u32, f64)> = dirs.iter().map(|&(busy, de)| (de, self_busy(de, busy))).collect();
    let (origin_in, in_busy, mut edges) = match escape_busy(&ctx, &in_seeds, false, cap)? {
        Escape::Found { origin, busy, edges } => (origin, busy, edges),
        Escape::Capped(mut edges) => {
            edges.sort_unstable();
            edges.dedup();
            return Ok(Approach { edges, capped_m: cap });
        }
        Escape::None => return Ok(Approach::none()),
    };
    let rem = cap - in_busy;
    let out_seeds: Vec<(u32, f64)> = dirs
        .iter()
        .filter(|&&(_, de)| de != origin_in ^ 1)
        .map(|&(busy, de)| {
            let init = if de == origin_in || edges.contains(&(de >> 1)) {
                0.0
            } else {
                self_busy(de, busy)
            };
            (de, init)
        })
        .collect();
    match escape_busy(&ctx, &out_seeds, true, rem)? {
        Escape::Found { edges: out_edges, .. } => {
            edges.extend(out_edges);
            edges.sort_unstable();
            edges.dedup();
            let sum_m: f64 = edges.iter().map(|&e| f64::from(g.edge_len(e as usize))).sum();
            Ok(Approach {
                edges,
                capped_m: sum_m.min(cap),
            })
        }
        Escape::Capped(out_edges) => {
            edges.extend(out_edges);
            edges.sort_unstable();
            edges.dedup();
            Ok(Approach { edges, capped_m: cap })
        }
        Escape::None => Ok(Approach::none()),
    }
}

/// Spots within `within` of a loop's line: (index, metres along).
fn passed_on(spots: &[Spot], line: &[[f64; 2]], cum: &[f64], within: f64) -> Vec<(usize, f64)> {
    spots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let (at, off, _) = s.fitter.on_line(line, cum);
            (off <= within).then_some((i, at))
        })
        .collect()
}

/// Places a loop names: (index into the spots, whether planned past), and
/// their worth together.
type Naming = (Vec<(usize, bool)>, f64);

/// The places a loop names: those it was planned past first, then the
/// others it passes anyway by worth, `APART_M` apart, at most `max`; and
/// their worth.
fn named_on(spots: &[Spot], planned: &[usize], anyway: &[(usize, f64)], max: usize) -> Naming {
    let mut named: Vec<(usize, bool)> = planned.iter().map(|&i| (i, true)).collect();
    let mut rest: Vec<usize> = anyway.iter().map(|a| a.0).filter(|i| !planned.contains(i)).collect();
    rest.sort_by(|&a, &b| spots[b].worth.total_cmp(&spots[a].worth).then(spots[a].id.cmp(&spots[b].id)));
    for i in rest {
        if named.len() >= max {
            break;
        }
        if named.iter().any(|&(j, _)| haversine(spots[i].point, spots[j].point) < APART_M) {
            continue;
        }
        named.push((i, false));
    }
    named.truncate(max);
    let worth = named.iter().map(|&(i, _)| spots[i].worth).sum();
    (named, worth)
}

impl App {
    /// `passPlaces` on a loop whose plain answer is `plain`.
    pub(crate) fn loop_past_places(&self, ask: &Ask, trip: &LoopTrip, plain: &Route) -> Result<LoopOutcome, Problem> {
        let (map, m) = (trip.map, trip.m);
        let mut out = Outcome {
            legs: None,
            named: Vec::new(),
            dropped: Vec::new(),
            budget: 0.0,
            plain: (plain.distance, plain.time),
            unknown: Vec::new(),
            error: None,
            snapshot: None,
            credits: Vec::new(),
            work: 0,
            duration: plain.time,
            for_loop: true,
        };
        let done = |out: Outcome| Ok(LoopOutcome { route: None, outcome: out });
        let Some(source) = &self.place_source else { return done(out) };

        // Places within the loop's reach, around the start.
        let foot = trip.p.foot;
        let first = loops::first_radius(trip.target, foot);
        let pull = (first * PULL_SHARE).clamp(*PULL_M.start(), *PULL_M.end());
        let (line, corridor) = around(trip.start.point, first + pull);
        let along = AlongAsk {
            corridor,
            limit: LOOP_LIMIT,
            filter: &ask.filter,
            exclude: &ask.exclude,
            only: ask.only.as_deref(),
            open_at: ask.open_at.as_deref(),
            open_filter: ask.open_filter,
        };
        let along = match source.along(&line, &along) {
            Ok(Some(a)) => a,
            Ok(None) => return done(out),
            Err(code) => {
                out.error = Some(code);
                return done(out);
            }
        };
        out.snapshot = Some(along.stamp);
        let found = match along.found {
            Ok(found) => found,
            Err(code) => {
                out.error = Some(code);
                return done(out);
            }
        };
        out.unknown = found.unknown;
        let credits = found.credits;
        let stops = [trip.from, trip.start.point];
        let mut stop_spots: Vec<Spot> = Vec::new();
        let mut spots: Vec<Spot> = Vec::new();
        for p in found.places {
            // Keep `only` even if a source ignores the field.
            if let Some(only) = &ask.only
                && !only.iter().any(|id| id == &p.id)
            {
                continue;
            }
            let outline = p.outline.and_then(|o| Outline::new(p.point, o)).map(Arc::new);
            let fitter = Fitter::new(p.point, outline.as_deref());
            let spot = Spot {
                worth: ask.worth(&p.scores),
                id: p.id,
                name: p.name,
                src: p.sources,
                outline,
                point: p.point,
                fitter,
                row: p.row,
            };
            // A place within `within` of the loop's start (measured to an
            // outline's edge, not merely inside it) is not planned past and
            // doesn't count toward `max` or `plain_worth`, but is still named
            // when passed.
            if stops.iter().any(|&q| spot.fitter.to_edge(q, ask.within) <= ask.within) {
                stop_spots.push(spot);
            } else {
                spots.push(spot);
            }
        }
        spots.sort_by(|a, b| b.worth.total_cmp(&a.worth).then(a.id.cmp(&b.id)));

        // What the plain loop passes anyway.
        let plain_shaped = shape(map.g, m, std::slice::from_ref(plain), &map.crossings);
        let plain_measures = measure(&plain_shaped);
        let anyway = passed_on(&spots, &plain_measures.line, &plain_measures.cum, ask.within);
        let (plain_named, plain_worth) = named_on(&spots, &[], &anyway, ask.max);
        let finish = |out: &mut Outcome, named: &[(usize, bool)], dropped: &[(usize, &'static str)], ans: &Measures| {
            out.named = named
                .iter()
                .map(|&(i, planned)| Named {
                    row: spots[i].row.clone(),
                    outline: spots[i].outline.clone(),
                    point: spots[i].point,
                    planned,
                    extra: 0.0,
                })
                .collect();
            let mut src = named.iter().fold(0u64, |s, &(i, _)| s | spots[i].src);
            for (i, _) in passed_on(&stop_spots, &ans.line, &ans.cum, ask.within) {
                out.named.push(Named {
                    row: stop_spots[i].row.clone(),
                    outline: stop_spots[i].outline.clone(),
                    point: stop_spots[i].point,
                    planned: false,
                    extra: 0.0,
                });
                src |= stop_spots[i].src;
            }
            // Each place let go once, for the first reason, and none named.
            let mut seen: Vec<usize> = named.iter().map(|n| n.0).collect();
            out.dropped = dropped
                .iter()
                .filter(|d| {
                    let fresh = !seen.contains(&d.0);
                    seen.push(d.0);
                    fresh
                })
                .map(|&(i, why)| json!({"id": spots[i].id, "name": spots[i].name, "reason": why}))
                .collect();
            out.credits = credits(src);
        };
        if plain_named.len() >= ask.max {
            finish(&mut out, &plain_named, &[], &plain_measures);
            return done(out);
        }

        // A pool for each heading, ordered so seeds vary places, subsets and directions.
        let speed = if foot { WALK_MS } else { BIKE_MS };
        let mut headings: Vec<Heading> = Vec::new();
        for k in 0..HEADINGS {
            let heading = k as f64 * std::f64::consts::TAU / HEADINGS as f64;
            let [a, b] = loops::first_anchors(trip.start.point, trip.target, foot, heading);
            let triangle = [trip.start.point, a, b, trip.start.point];
            let pool = pool_for(&spots, &triangle, ask, pull, speed);
            if !pool.is_empty() {
                headings.push(Heading { heading, pool });
            }
        }
        let order = seed_order(&spots, headings.clone(), ask.max);
        if order.is_empty() {
            finish(&mut out, &plain_named, &[], &plain_measures);
            return done(out);
        }

        let mut dropped: Vec<(usize, &'static str)> = Vec::new();
        let mut failed: Vec<usize> = Vec::new();
        let first_idx = trip.seed.rem_euclid(order.len() as i64) as usize;
        let mut next_set: Option<Set> = Some(order[first_idx].clone());
        let mut tried = 0;
        while let Some(set) = next_set.take() {
            tried += 1;
            // Each place as a pass-by point, at its outline's edge where it has one.
            let within = ask.within - PLANNED_MARGIN_M;
            let mut planned: Vec<usize> = Vec::new();
            let mut points: Vec<Pass> = Vec::new();
            for &i in &set.spots {
                let s = &spots[i];
                let pass = map.holds(s.point).then(|| match s.outline.as_deref() {
                    Some(o) => outline_pass(&map.snapper, map.g, m, o, within),
                    None => Pass::near(&map.snapper, map.g, m, s.point, within),
                });
                match pass.filter(|p| !p.is_empty()) {
                    Some(p) => {
                        planned.push(i);
                        points.push(p);
                    }
                    None => dropped.push((i, pass_by::UNREACHABLE)),
                }
            }
            if points.is_empty() {
                failed.extend_from_slice(&set.spots);
                if tried < SETS_TRIED {
                    next_set = next_disjoint_set(&spots, &order, &headings, first_idx, trip.seed, ask.max, &failed);
                }
                continue;
            }
            let before_approach = trip.control.work.used();
            let approaches: Vec<Approach> = if ask.guard {
                let mut found_approaches = Vec::with_capacity(points.len());
                for p in &points {
                    match approach_busy(map.g, m, p, trip.start.edge, MAX_PLACE_BUSY_M, trip.control) {
                        Ok(a) => found_approaches.push(a),
                        Err(SearchStopped::Cancelled) => {
                            out.work += trip.control.work.used().saturating_sub(before_approach);
                            return Err(crate::stopped(SearchStopped::Cancelled));
                        }
                        Err(SearchStopped::Exhausted) => found_approaches.push(Approach::none()),
                    }
                }
                found_approaches
            } else {
                vec![Approach::none(); points.len()]
            };
            out.work += trip.control.work.used().saturating_sub(before_approach);
            // A loop is judged as the rider will see it: the guard against
            // the plain loop (allowing the union of the passed places'
            // unavoidable busy approaches, capped), then what it names against
            // the plain loop's.
            let judge = |route: &Route| -> Result<(Naming, Measures), Option<&'static str>> {
                let measures = measure(&shape(map.g, m, std::slice::from_ref(route), &map.crossings));
                let on_line = passed_on(&spots, &measures.line, &measures.cum, ask.within);
                let kept: Vec<usize> = planned.iter().copied().filter(|i| on_line.iter().any(|o| o.0 == *i)).collect();
                if kept.is_empty() {
                    return Err(None);
                }
                let kept_approaches: Vec<&Approach> = planned.iter().zip(&approaches).filter(|(i, _)| kept.contains(i)).map(|(_, a)| a).collect();
                let approach_m = approach_allowance(map.g, &kept_approaches);
                if let Some(why) = guard(ask, &plain_measures, &measures, plain.distance, approach_m) {
                    return Err(Some(why));
                }
                let naming = named_on(&spots, &kept, &on_line, ask.max);
                if naming.1 <= plain_worth { Err(None) } else { Ok((naming, measures)) }
            };
            // Why the last loop that kept to the length was turned down.
            let mut last_why: Option<&'static str> = None;
            let mut accept = |route: &Route| match judge(route) {
                Ok(_) => true,
                Err(why) => {
                    last_why = why.or(last_why);
                    false
                }
            };
            let before = trip.control.work.used();
            let mut search = map
                .searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| Search::new(map.g));
            search.control = trip.control.clone();
            let result = loops::plan_past(map.g, m, &map.snapper, &mut search, trip.start, trip.target, set.heading, &points, &mut accept);
            map.return_search(search);
            out.work += trip.control.work.used().saturating_sub(before);
            let past = match result {
                Err(SearchStopped::Cancelled) => return Err(crate::stopped(SearchStopped::Cancelled)),
                Err(SearchStopped::Exhausted) => {
                    dropped.extend(planned.iter().map(|&i| (i, WORK)));
                    break;
                }
                Ok(None) => {
                    // No loop of the length asked passes them, or none passed the guard.
                    dropped.extend(planned.iter().map(|&i| (i, last_why.unwrap_or(pass_by::TOO_COSTLY))));
                    failed.extend_from_slice(&set.spots);
                    if tried < SETS_TRIED {
                        next_set = next_disjoint_set(&spots, &order, &headings, first_idx, trip.seed, ask.max, &failed);
                    }
                    continue;
                }
                Ok(Some(past)) => past,
            };
            let Ok(((named, _), measures)) = judge(&past.route) else {
                // `accept` said yes to it.
                continue;
            };
            dropped.extend(planned.iter().filter(|i| !named.iter().any(|n| n.0 == **i)).map(|&i| (i, pass_by::UNREACHABLE)));
            finish(&mut out, &named, &dropped, &measures);
            out.duration = past.route.time;
            return Ok(LoopOutcome {
                route: Some(past.route),
                outcome: out,
            });
        }
        finish(&mut out, &plain_named, &dropped, &plain_measures);
        done(out)
    }
}

/// Why a loop past places fails against the plain loop, if it does: by
/// bike (`busyGuard`), more busy riding than the plain loop's plus
/// `BUSY_SLACK_M`, `LOOP_BUSY_SHARE` of its length and the passed places'
/// unavoidable busy approach (`approach_m`), or more unlit busy crossings; on
/// every trip, more spurs.
fn guard(ask: &Ask, plain: &Measures, route: &Measures, plain_distance: f64, approach_m: f64) -> Option<&'static str> {
    if ask.guard && route.busy_m > plain.busy_m + BUSY_SLACK_M + LOOP_BUSY_SHARE * plain_distance + approach_m {
        return Some(BUSY_STREETS);
    }
    if ask.guard && route.unlit.len() > plain.unlit.len() {
        return Some(UNLIT_CROSSINGS);
    }
    if route.spurs.len() > plain.spurs.len() {
        return Some(SPUR);
    }
    None
}

/// Busy riding a loop past places may add, as a share of the plain loop's
/// length, beside `BUSY_SLACK_M`: two loops of one length differ by more
/// than one route and the same route bent.
const LOOP_BUSY_SHARE: f64 = 0.01;

#[cfg(test)]
mod tests {
    use super::*;
    use sidewinder_core::kinds::{QUIET, RoadClass};

    fn spot(id: &str, point: [f64; 2], worth: f64) -> Spot {
        Spot {
            row: json!({"id": id}),
            id: id.into(),
            name: id.into(),
            src: 0,
            worth,
            outline: None,
            point,
            fitter: Fitter::new(point, None),
        }
    }

    fn at_m(x: f64, y: f64) -> [f64; 2] {
        let k = 1.0 / (111_320.0 * 38.6f64.to_radians().cos());
        [-90.0 + x * k, 38.6 + y / 110_540.0]
    }

    #[test]
    fn seeds_take_fresh_places_first_then_fresh_directions() {
        let spots = vec![
            spot("a", at_m(0.0, 0.0), 8.0),
            spot("b", at_m(500.0, 0.0), 7.0),
            spot("c", at_m(1000.0, 0.0), 7.0),
            spot("d", at_m(1500.0, 0.0), 6.0),
        ];
        let h = |heading: f64, pool: Vec<(f64, usize)>| Heading { heading, pool };
        let order = seed_order(
            &spots,
            vec![
                h(0.0, vec![(8.0, 0), (7.0, 1)]),
                h(0.3, vec![(7.5, 0), (6.5, 1)]),
                h(3.0, vec![(7.0, 2)]),
                h(1.5, vec![(7.0, 1), (6.0, 3)]),
            ],
            3,
        );
        let headings: Vec<f64> = order.iter().map(|s| s.heading).collect();
        // The best; then the one with no place shown; then one place shown;
        // then the same places, the farthest round first.
        assert_eq!(headings, vec![0.0, 3.0, 1.5, 0.3]);
    }

    #[test]
    fn seeds_vary_subsets_and_directions_in_a_small_cluster() {
        // Five spaced places in one cluster, visible from 6 headings, max 3:
        // every seed gets a different subset (not the same top 3) and spreads headings.
        let spots: Vec<Spot> = (0..5)
            .map(|i| spot(&format!("p{i}"), at_m(i as f64 * 300.0, 0.0), 10.0 - i as f64 * 0.5))
            .collect();
        let pool: Vec<(f64, usize)> = (0..5).map(|i| (10.0 - i as f64 * 0.5, i)).collect();
        let headings: Vec<Heading> = (0..6)
            .map(|k| Heading {
                heading: k as f64 * 15f64.to_radians(),
                pool: pool.clone(),
            })
            .collect();
        let order = seed_order(&spots, headings, 3);
        let sets: std::collections::BTreeSet<Vec<usize>> = order.iter().map(|s| canonical(&s.spots)).collect();
        assert_eq!(sets.len(), 6, "all 6 seeds pick distinct subsets: {order:?}");
        // Consecutive headings aren't adjacent 15-degree neighbours on the first jump.
        let first_gap = (order[1].heading - order[0].heading).abs().to_degrees();
        assert!(first_gap >= 45.0, "spreads directions too: {first_gap}");
        // When a cluster has places closer than APART_M (max 5), alternate spaced picks appear too.
        let tight = vec![
            spot("a1", at_m(0.0, 0.0), 9.0),
            spot("a2", at_m(50.0, 0.0), 8.5),
            spot("b1", at_m(300.0, 0.0), 8.0),
            spot("b2", at_m(350.0, 0.0), 7.5),
        ];
        let tight_pool = vec![(9.0, 0), (8.5, 1), (8.0, 2), (7.5, 3)];
        let headings: Vec<Heading> = (0..4)
            .map(|k| Heading {
                heading: k as f64 * 15f64.to_radians(),
                pool: tight_pool.clone(),
            })
            .collect();
        let order = seed_order(&tight, headings, 5);
        let sets: std::collections::BTreeSet<Vec<usize>> = order.iter().map(|s| canonical(&s.spots)).collect();
        assert_eq!(sets.len(), 4, "all 4 spaced combinations covered: {order:?}");
    }

    #[test]
    fn retry_skips_sets_sharing_failed_places_and_rebuilds_when_needed() {
        let spots = vec![
            spot("h1", at_m(0.0, 0.0), 9.0),
            spot("h2", at_m(300.0, 0.0), 8.5),
            spot("c1", at_m(600.0, 0.0), 8.0),
            spot("c2", at_m(900.0, 0.0), 7.5),
        ];
        let set = |heading: f64, s: Vec<usize>, score: f64| Set { heading, spots: s, score };
        // In order, half-way on (`idx = 2`) repeats {h1, h2}, while `idx = 1` has {c1, c2}.
        let order = vec![
            set(0.0, vec![0, 1], 17.5),
            set(1.0, vec![2, 3], 15.5),
            set(0.3, vec![0, 1], 17.0),
            set(0.6, vec![0, 2], 16.5),
        ];
        let picked = next_disjoint_set(&spots, &order, &[], 0, 0, 2, &[0, 1]).unwrap();
        assert_eq!(picked.spots, vec![2, 3]);
        // Even when every set in `order` includes a failed spot, rebuild from remaining pool.
        let all_overlap = vec![set(0.0, vec![0, 1], 17.5), set(0.3, vec![0, 2], 16.5)];
        let headings = vec![Heading {
            heading: 0.0,
            pool: vec![(9.0, 0), (8.5, 1), (8.0, 2), (7.5, 3)],
        }];
        let rebuilt = next_disjoint_set(&spots, &all_overlap, &headings, 0, 0, 2, &[0, 1]).unwrap();
        assert_eq!(canonical(&rebuilt.spots), vec![2, 3]);
        // When every spot has failed, there's nothing left to try.
        assert!(next_disjoint_set(&spots, &all_overlap, &headings, 0, 0, 2, &[0, 1, 2, 3]).is_none());
    }

    #[test]
    fn approach_busy_measures_unavoidable_busy_metres_and_caps_long_roads() {
        // Horizontal line: node 0 (0 m) --[quiet 500 m]-- 1 (500 m) --[busy 180 m]-- 2 (680 m)
        // --[quiet 500 m]-- 3 (1180 m) --[busy 600 m]-- 4 (1780 m) --[quiet 500 m]-- 5 (2280 m).
        // Coordinates in 1e-7 deg along equator (~11.132 m per 1000 units).
        let x = |m: f64| (m / 111_320.0 * 1e7).round() as i32;
        let nodes = vec![[x(0.0), 0], [x(500.0), 0], [x(680.0), 0], [x(1180.0), 0], [x(1780.0), 0], [x(2280.0), 0]];
        let mut n = crate::support::Network::new(&nodes);
        for (a, b, level, rc) in [
            (0, 1, QUIET, RoadClass::Residential),
            (1, 2, BUSY, RoadClass::Primary),
            (2, 3, QUIET, RoadClass::Residential),
            (3, 4, BUSY, RoadClass::Primary),
            (4, 5, QUIET, RoadClass::Residential),
        ] {
            let s = n.edge(a, b);
            s.way.level = level;
            s.way.road_class = rc as u8;
        }
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let map = Map::new(g);
        let p = Params::builtin("explore", None).unwrap();
        let m = map.metric(&p);
        let start_edge = 0; // quiet 0..500 m
        let ctl = SearchControl::request();
        // Quiet place on edge 0 (at 250 m): 0 m busy approach.
        let quiet_pass = Pass::from_stretches([250.0 / 111_320.0, 0.0], 40.0, vec![(0, vec![(0.4, 0.6)])]);
        let quiet = approach_busy(g, &m, &quiet_pass, start_edge, MAX_PLACE_BUSY_M, &ctl).unwrap();
        assert_eq!(approach_allowance(g, &[&quiet]), 0.0);
        // Place in the middle of the 180 m busy block (edge 1, at 590 m): ~180 m busy approach.
        let short_busy = Pass::from_stretches([590.0 / 111_320.0, 0.0], 40.0, vec![(1, vec![(0.4, 0.6)])]);
        let before = ctl.work.used();
        let short = approach_busy(g, &m, &short_busy, start_edge, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let got = approach_allowance(g, &[&short]);
        assert!((got - 180.0).abs() < 5.0, "expected ~180 m, got {got}");
        assert!(ctl.work.used() > before, "settled states must be charged to control.work");
        // Place in the middle of the 600 m busy block (edge 3, at 1480 m): capped at MAX_PLACE_BUSY_M (300 m).
        let long_busy = Pass::from_stretches([1480.0 / 111_320.0, 0.0], 40.0, vec![(3, vec![(0.4, 0.6)])]);
        let long = approach_busy(g, &m, &long_busy, start_edge, MAX_PLACE_BUSY_M, &ctl).unwrap();
        assert_eq!(approach_allowance(g, &[&long]), MAX_PLACE_BUSY_M);
        // Two places on the same 600 m busy stretch still cap at 300 m together (stretch counted once).
        assert_eq!(approach_allowance(g, &[&long, &long]), MAX_PLACE_BUSY_M);
    }

    #[test]
    fn approach_busy_sees_a_quiet_pocket_ringed_by_busy_streets_and_ignores_dead_ends() {
        // 0 --[quiet 500m]-- 1 --[busy 100m]-- 2 --[quiet 80m]-- 3 --[busy 110m]-- 4 --[quiet 500m]-- 5
        // Plus a quiet dead-end stub off node 2 (so node 2..6 is a dead end, not an escape).
        let x = |m: f64| (m / 111_320.0 * 1e7).round() as i32;
        let y = |m: f64| (m / 110_540.0 * 1e7).round() as i32;
        let nodes = vec![
            [x(0.0), 0],
            [x(500.0), 0],
            [x(600.0), 0],
            [x(680.0), 0],
            [x(790.0), 0],
            [x(1290.0), 0],
            [x(600.0), y(60.0)],
        ];
        let mut n = crate::support::Network::new(&nodes);
        for (a, b, level, rc) in [
            (0, 1, QUIET, RoadClass::Residential),
            (1, 2, BUSY, RoadClass::Primary),
            (2, 3, QUIET, RoadClass::Residential),
            (3, 4, BUSY, RoadClass::Primary),
            (4, 5, QUIET, RoadClass::Residential),
            (2, 6, QUIET, RoadClass::Residential),
        ] {
            let s = n.edge(a, b);
            s.way.level = level;
            s.way.road_class = rc as u8;
        }
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let map = Map::new(g);
        let p = Params::builtin("explore", None).unwrap();
        let m = map.metric(&p);
        let ctl = SearchControl::request();
        // Place in the middle of the 80 m quiet pocket (edge 2, at 640 m): must ride 100 m busy in and 110 m busy out.
        let pocket = Pass::from_stretches([640.0 / 111_320.0, 0.0], 30.0, vec![(2, vec![(0.4, 0.6)])]);
        let a = approach_busy(g, &m, &pocket, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let got = approach_allowance(g, &[&a]);
        assert!((got - 210.0).abs() < 5.0, "expected ~210 m, got {got}");
    }

    #[test]
    fn shared_busy_approach_is_counted_once_across_the_set() {
        // Two murals 100 m apart on a 300 m busy block (split into two 150 m stretches 1 and 2),
        // plus two separate 250 m busy blocks (stretches 4 and 6) and a third (stretch 8).
        // 0 --[q 500]-- 1 --[b 150]-- 2 --[b 150]-- 3 --[q 500]-- 4 --[b 250]-- 5 --[q 500]-- 6 --[b 250]-- 7 --[q 500]-- 8 --[b 250]-- 9 --[q 500]-- 10
        let x = |m: f64| (m / 111_320.0 * 1e7).round() as i32;
        let xs = [0.0, 500.0, 650.0, 800.0, 1300.0, 1550.0, 2050.0, 2300.0, 2800.0, 3050.0, 3550.0];
        let nodes: Vec<[i32; 2]> = xs.iter().map(|&m| [x(m), 0]).collect();
        let mut n = crate::support::Network::new(&nodes);
        for (a, b, level, rc) in [
            (0, 1, QUIET, RoadClass::Residential),
            (1, 2, BUSY, RoadClass::Primary),
            (2, 3, BUSY, RoadClass::Primary),
            (3, 4, QUIET, RoadClass::Residential),
            (4, 5, BUSY, RoadClass::Primary),
            (5, 6, QUIET, RoadClass::Residential),
            (6, 7, BUSY, RoadClass::Primary),
            (7, 8, QUIET, RoadClass::Residential),
            (8, 9, BUSY, RoadClass::Primary),
            (9, 10, QUIET, RoadClass::Residential),
        ] {
            let s = n.edge(a, b);
            s.way.level = level;
            s.way.road_class = rc as u8;
        }
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let map = Map::new(g);
        let p = Params::builtin("explore", None).unwrap();
        let m = map.metric(&p);
        let ctl = SearchControl::request();
        // Two murals 100 m apart (at 600 m on edge 1, and 700 m on edge 2) on one 300 m busy block:
        let m1 = Pass::from_stretches([600.0 / 111_320.0, 0.0], 30.0, vec![(1, vec![(0.6, 0.8)])]);
        let m2 = Pass::from_stretches([700.0 / 111_320.0, 0.0], 30.0, vec![(2, vec![(0.2, 0.4)])]);
        let a1 = approach_busy(g, &m, &m1, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let a2 = approach_busy(g, &m, &m2, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let one = approach_allowance(g, &[&a1]);
        let both = approach_allowance(g, &[&a1, &a2]);
        assert!((one - 300.0).abs() < 5.0, "one mural on 300 m block: {one}");
        assert!((both - 300.0).abs() < 5.0, "two murals sharing 300 m block must get 300 m, not 600 m: {both}");
        // Two places on two separate 250 m busy blocks get ~500 m; three cap at 600 m.
        let s1 = Pass::from_stretches([1425.0 / 111_320.0, 0.0], 30.0, vec![(4, vec![(0.4, 0.6)])]);
        let s2 = Pass::from_stretches([2175.0 / 111_320.0, 0.0], 30.0, vec![(6, vec![(0.4, 0.6)])]);
        let s3 = Pass::from_stretches([2925.0 / 111_320.0, 0.0], 30.0, vec![(8, vec![(0.4, 0.6)])]);
        let b1 = approach_busy(g, &m, &s1, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let b2 = approach_busy(g, &m, &s2, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let b3 = approach_busy(g, &m, &s3, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        let two_sep = approach_allowance(g, &[&b1, &b2]);
        assert!((two_sep - 500.0).abs() < 5.0, "two separate 250 m blocks: {two_sep}");
        assert_eq!(approach_allowance(g, &[&b1, &b2, &b3]), MAX_SET_BUSY_M);
    }

    #[test]
    fn approach_busy_honours_cancellation_budget_and_runs_multi_source() {
        // 0 --[q 500]-- 1 --[b 50]-- 2 --[b 50]-- ... -- 11 (500 m of 10 busy segments) --[q 500]-- 12
        let x = |m: f64| (m / 111_320.0 * 1e7).round() as i32;
        let mut xs = vec![0.0, 500.0];
        for i in 1..=10 {
            xs.push(500.0 + i as f64 * 50.0);
        }
        xs.push(1500.0);
        let nodes: Vec<[i32; 2]> = xs.iter().map(|&m| [x(m), 0]).collect();
        let mut n = crate::support::Network::new(&nodes);
        for i in 0..nodes.len() as u32 - 1 {
            let s = n.edge(i, i + 1);
            if i == 0 || i == nodes.len() as u32 - 2 {
                s.way.level = QUIET;
                s.way.road_class = RoadClass::Residential as u8;
            } else {
                s.way.level = BUSY;
                s.way.road_class = RoadClass::Primary as u8;
            }
        }
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let map = Map::new(g);
        let p = Params::builtin("explore", None).unwrap();
        let m = map.metric(&p);
        // A place whose Pass spans all 10 busy stretches (20 directions): multi-source settles far
        // fewer states than running 2 * 20 independent searches.
        let many = Pass::from_stretches([750.0 / 111_320.0, 0.0], 250.0, (1..=10u32).map(|e| (e, vec![(0.0, 1.0)])).collect());
        let ctl = SearchControl::request();
        let _ = approach_busy(g, &m, &many, 0, MAX_PLACE_BUSY_M, &ctl).unwrap();
        assert!(ctl.work.used() > 0 && ctl.work.used() <= 40, "multi-source settled {}", ctl.work.used());
        // Cancelled control stops immediately without settling.
        let cancelled = SearchControl::request();
        cancelled.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            approach_busy(g, &m, &many, 0, MAX_PLACE_BUSY_M, &cancelled).unwrap_err(),
            SearchStopped::Cancelled
        );
        assert_eq!(cancelled.work.used(), 0);
        // Exhausted work budget stops with Exhausted (caller gives 0 m allowance, the safe side).
        let tiny = SearchControl::request().shared(1);
        assert_eq!(approach_busy(g, &m, &many, 0, MAX_PLACE_BUSY_M, &tiny).unwrap_err(), SearchStopped::Exhausted);
        assert_eq!(tiny.work.used(), 1);
    }

    #[test]
    fn loop_past_places_charges_approach_work_and_still_answers_when_budget_exhausts() {
        let g = crate::town::town();
        let start_pt = crate::support::at(g, 3, 0.4).point;
        let spot_pt = crate::support::at(g, 50, 0.5).point;
        let fc = json!({
            "type": "FeatureCollection",
            "features": [
                {"type": "Feature", "properties": {"id": "s1", "name": "Spot 1", "sightseeing": 9.0, "tags": ["sight"]},
                 "geometry": {"type": "Point", "coordinates": spot_pt}}
            ]
        });
        let list = crate::place_list::PlaceList::parse(&fc.to_string(), "t").unwrap();
        let app = App::of(Map::new(g)).with_place_source(Arc::new(list));
        let map = &app.maps[0];
        let p = app.builtin("bike", "explore");
        let m = map.metric(&p);
        let start = map.snap_point(&m, start_pt).unwrap();
        let target = Target::Distance(1500.0);
        let mut search = Search::new(g);
        let plain = loops::plan(g, &m, &map.snapper, &mut search, &start, target, 0).unwrap().unwrap();
        let ask = PassPlaces::default().check_loop(false).unwrap();
        // With a tiny budget of 1 settled state, approach search exhausts on the safe side,
        // charges its work, and `loop_past_places` still answers `Ok` with the plain loop.
        let tiny = SearchControl::request().shared(1);
        let trip = LoopTrip {
            p: &p,
            map,
            m: &m,
            from: start_pt,
            start: &start,
            target,
            seed: 0,
            control: &tiny,
        };
        let res = app.loop_past_places(&ask, &trip, &plain).expect("exhausted budget still answers");
        assert!(res.route.is_none());
        assert!(
            res.outcome.work >= 1 && res.outcome.work == tiny.work.used(),
            "work={} used={}",
            res.outcome.work,
            tiny.work.used()
        );
        // Cancelled request propagates cancellation immediately during the approach search.
        let cancelled = SearchControl::request();
        cancelled.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let trip_cancel = LoopTrip { control: &cancelled, ..trip };
        let err = app.loop_past_places(&ask, &trip_cancel, &plain).err().expect("cancelled stops");
        assert_eq!(err.code, "cancelled");
        assert_eq!(cancelled.work.used(), 0);
    }

    #[test]
    fn a_set_keeps_to_the_triangle_worth_and_spacing() {
        // A triangle east and north-east of the start, 1 km sides.
        let triangle = [at_m(0.0, 0.0), at_m(1000.0, 0.0), at_m(500.0, 866.0), at_m(0.0, 0.0)];
        let spots = vec![
            spot("on", at_m(500.0, 10.0), 7.0),
            spot("near-on", at_m(560.0, 20.0), 9.0),
            spot("off", at_m(500.0, -400.0), 9.0),
            spot("far", at_m(300.0, -100.0), 6.0),
            spot("corner", at_m(1000.0, 30.0), 6.0),
        ];
        let ask = PassPlaces::default().check(false).unwrap();
        let pool = pool_for(&spots, &triangle, &ask, 250.0, BIKE_MS);
        let (chosen, score) = greedy_pick(&spots, &pool, ask.max, 0, None);
        let ids: Vec<&str> = chosen.iter().map(|&i| spots[i].id.as_str()).collect();
        // "off" is beyond the pull; "on" is under 180 m from "near-on", which is worth more.
        // Best first: "far", 60 m beyond `within`, is worth a little less than its 6.
        assert_eq!(ids, vec!["near-on", "corner", "far"]);
        assert!(score < 9.0 + 6.0 + 6.0 && score > 9.0 + 6.0);
    }

    #[test]
    fn the_circle_asked_covers_the_disc() {
        let start = [-90.25, 38.6];
        let (line, corridor) = around(start, 2000.0);
        assert_eq!(line[0], start);
        let f = |p: [f64; 2]| Fitter::new(p, None).closest(&line, 0..=line.len() - 1).0;
        for bearing in 0..36 {
            for r in [0.0, 500.0, 1000.0, 1500.0, 1990.0] {
                let p = loops::destination(start, r, bearing as f64 * 10f64.to_radians());
                assert!(f(p) <= corridor, "{bearing} {r}: {}", f(p));
            }
        }
    }
}
