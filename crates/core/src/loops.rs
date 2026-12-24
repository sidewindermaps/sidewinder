//! A closed ride or walk near a requested length or riding time. Candidate
//! anchors are only a search aid: the answer is one continuous route, with
//! ordinary turn instructions and turn restrictions across every join.
//!
//! A loop past places (`plan_past`, docs/API.md, "Places on a loop") is the
//! same loop with its heading given and pass-by points on its legs: each
//! point on the leg whose straight line is nearest it, in order along it.
//! The anchors still set the length, so the places fit inside it.

use crate::corridors::{BRIDGE_MAX_M, MIN_CORRIDOR_LEN_M, MIN_CORRIDOR_NIBBLE, bearing_diff_rad, bearing_rad, edge_midpoint, normalize_street_key};
use crate::cost::{Metric, Params};
use crate::geo::{haversine, unwrap_longitude, wrap_longitude};
use crate::graph::{self, Graph, NONE};
use crate::pass::{Pass, Passes};
use crate::route::{self, Route};
use crate::search::{Found, Search, SearchStopped, Snap};
use crate::snap::Snapper;
use std::collections::{BTreeMap, HashMap, HashSet};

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
///
/// When the graph carries a `.char` sidecar and `m.p` boosts at least one
/// street-character channel (`> 1.0`, including `explore` / `walk-explore`),
/// attempts to anchor the loop onto a distinct reachable high-character
/// corridor first, falling back cleanly to the plain geometric loop whenever
/// no corridor-anchored loop satisfies target/reuse bounds.
pub fn plan(g: &Graph, m: &Metric, snapper: &Snapper, search: &mut Search, start: &Snap, target: Target, seed: i64) -> Result<Option<Route>, SearchStopped> {
    plan_with_corridors(LoopEnv { g, m, snapper, search }, start, target, seed, true)
}

/// Plain geometric loop planner without corridor anchoring (used as the baseline
/// when `passPlaces` manages its own places on the loop).
pub fn plan_geometric(
    g: &Graph,
    m: &Metric,
    snapper: &Snapper,
    search: &mut Search,
    start: &Snap,
    target: Target,
    seed: i64,
) -> Result<Option<Route>, SearchStopped> {
    plan_with_corridors(LoopEnv { g, m, snapper, search }, start, target, seed, false)
}

fn plan_with_corridors(env: LoopEnv<'_, '_>, start: &Snap, target: Target, seed: i64, anchor_corridors: bool) -> Result<Option<Route>, SearchStopped> {
    let LoopEnv { g, m, snapper, search } = env;
    search.control.request_result()?;
    if search.control.max_settled == 0 {
        return Err(SearchStopped::Exhausted);
    }
    let original = search.control.clone();
    let mut anchored_settled = 0usize;
    let mut fallback_candidate: Option<Route> = None;

    if anchor_corridors && g.has_character() && has_positive_char_preference(&m.p) && target.value().is_finite() && target.value() > 0.0 {
        let corridors = discover_loop_corridors(g, m, snapper, start, target, &original)?;
        if !corridors.is_empty() {
            let k = corridors.len();
            let idx = seed.rem_euclid(k as i64) as usize;
            let round = seed.div_euclid(k as i64).unsigned_abs() as usize;
            // For rounds 0..=2, anchor onto corridor `idx` (flipping winding / swaying
            // on rounds 1..=2 so "try another" stays fresh); for round >= 3, cycle
            // smoothly into standard geometric headings.
            if round < 3 {
                let anchored = plan_corridor_anchored(
                    LoopEnv {
                        g,
                        m,
                        snapper,
                        search: &mut *search,
                    },
                    start,
                    target,
                    &corridors[idx],
                    round,
                );
                search.control = original.clone();
                match anchored {
                    Ok(AnchoredOutcome {
                        hit: Some(mut route), settled, ..
                    }) => {
                        route.settled = settled;
                        return Ok(Some(route));
                    }
                    Ok(AnchoredOutcome { hit: None, fallback, settled }) => {
                        anchored_settled = settled;
                        fallback_candidate = fallback;
                    }
                    Err(SearchStopped::Cancelled) => return Err(SearchStopped::Cancelled),
                    Err(SearchStopped::Exhausted) => return Err(SearchStopped::Exhausted),
                }
            }
        }
    }

    if original.work.exhausted() || original.max_settled <= anchored_settled {
        search.control = original;
        return if let Some(mut fb) = fallback_candidate {
            fb.settled = anchored_settled;
            Ok(Some(fb))
        } else {
            Err(SearchStopped::Exhausted)
        };
    }

    search.control = original.clone();
    search.control.max_settled = original.max_settled.saturating_sub(anchored_settled);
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
    match result {
        Ok(Some(mut best)) => {
            best.route.settled += anchored_settled;
            Ok(Some(best.route))
        }
        Ok(None) => Ok(fallback_candidate.map(|mut fb| {
            fb.settled = anchored_settled;
            fb
        })),
        Err(SearchStopped::Cancelled) => Err(SearchStopped::Cancelled),
        Err(SearchStopped::Exhausted) => {
            if let Some(mut fb) = fallback_candidate {
                fb.settled = anchored_settled;
                Ok(Some(fb))
            } else {
                Err(SearchStopped::Exhausted)
            }
        }
    }
}

#[inline]
fn has_positive_char_preference(p: &Params) -> bool {
    !p.is_car() && p.all_char_factors().any(|f| f.is_finite() && f > 1.0)
}

/// Positive character channel slots `(slot, ln(factor), is_waterfront)` requested by `p`.
fn positive_char_slots(g: &Graph, p: &Params) -> Vec<(usize, f64, bool)> {
    let mut out = Vec::new();
    let eff_vib = p.effective_vibrant_factor();
    if eff_vib.is_finite()
        && eff_vib > 1.0
        && let Some(slot) = g.char_builtin_slot(graph::CH_VIBRANT)
    {
        out.push((slot, f64::from(eff_vib).ln(), false));
    }
    for (b, &f) in p.char_factors.iter().enumerate().skip(1) {
        if f.is_finite()
            && f > 1.0
            && let Some(slot) = g.char_builtin_slot(b)
        {
            out.push((slot, f64::from(f).ln(), b == graph::CH_WATERFRONT));
        }
    }
    for (name, f) in &p.custom_char {
        if f.is_finite()
            && *f > 1.0
            && let Some(slot) = g.char_channel_slot(name)
        {
            out.push((slot, f64::from(*f).ln(), false));
        }
    }
    out
}

/// Positive request-weighted character score for stretch `e`, returning
/// `(base_score, is_waterfront_only)` where `base_score > 0.0` only when at least
/// one requested positive channel has nibble `>= MIN_CORRIDOR_NIBBLE`.
fn edge_positive_char_score(g: &Graph, e: usize, pos_slots: &[(usize, f64, bool)]) -> (f64, bool) {
    let Some(packed) = g.char_scores_packed(e) else {
        return (0.0, false);
    };
    let mut max_b = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut any_qualifies = false;
    let mut any_urban = false;
    let mut any_wf = false;
    for &(slot, ln_f, is_wf) in pos_slots {
        let byte = packed[slot >> 1];
        let nib = if slot & 1 == 0 { byte & 0x0f } else { byte >> 4 };
        if nib >= MIN_CORRIDOR_NIBBLE {
            any_qualifies = true;
            if is_wf {
                any_wf = true;
            } else {
                any_urban = true;
            }
        }
        if nib > 0 {
            let b = (f64::from(nib) / 15.0) * ln_f;
            if b > max_b {
                max_b = b;
            }
            sum_b += b;
        }
    }
    if !any_qualifies || sum_b <= 0.0 {
        return (0.0, false);
    }
    let score = max_b + 0.35 * (sum_b - max_b);
    (score, any_wf && !any_urban)
}

#[derive(Clone)]
struct LoopCorridor {
    center: [f64; 2],
    anchor_pt: [f64; 2],
    end_a: [f64; 2],
    end_b: [f64; 2],
    bearing: f64,
    dist: f64,
    rank_score: f64,
    edge_set: HashSet<u32>,
    min_edge: u32,
}

const MAX_DISTINCT_CORRIDORS: usize = 8;
const MAX_CORRIDOR_SCAN_M: f64 = 6_000.0;
const MAX_CORRIDOR_MIN_DIST_M: f64 = 5_000.0;
const MAX_VISITED_EDGES: usize = 250_000;
const MAX_ACTIVE_EDGES: usize = 16_384;
const DISTINCT_SECTOR_RAD: f64 = 35.0 * std::f64::consts::PI / 180.0;

#[inline]
fn edge_name_id(g: &Graph, e: u32) -> u32 {
    let w = g.way_of(e * 2);
    if w.name != 0 { w.name } else { g.path_name(e).map_or(0, |pn| pn.beside) }
}

fn discover_loop_corridors(
    g: &Graph,
    m: &Metric,
    snapper: &Snapper,
    start: &Snap,
    target: Target,
    control: &crate::search::SearchControl,
) -> Result<Vec<LoopCorridor>, SearchStopped> {
    control.request_result()?;
    let pos_slots = positive_char_slots(g, &m.p);
    if pos_slots.is_empty() {
        return Ok(Vec::new());
    }
    let target_m = target.estimated_metres(m.p.foot);
    let min_dist = 0.12 * target_m;
    if min_dist >= MAX_CORRIDOR_MIN_DIST_M {
        // Long endurance loops (> ~40 km) stay geometric rather than scanning mega-city discs.
        return Ok(Vec::new());
    }
    let max_dist = (0.45 * target_m).min(MAX_CORRIDOR_SCAN_M);
    let ideal_r = target_m / 3.8;
    let scan_r = (max_dist * 1.15).min(MAX_CORRIDOR_SCAN_M);

    struct ActiveEdge {
        edge: u32,
        len: f64,
        mid: [f64; 2],
        score: f64,
        wf_only: bool,
        name_group: u32,
    }

    // Intern normalized street keys by `name_id: u32` so we never allocate per edge or arc.
    let mut name_id_to_group: HashMap<u32, u32> = HashMap::new();
    let mut norm_to_group: HashMap<String, u32> = HashMap::new();
    let mut next_group = 1u32;
    let mut intern_name = |name_id: u32| -> u32 {
        if name_id == 0 {
            return 0;
        }
        if let Some(&gid) = name_id_to_group.get(&name_id) {
            return gid;
        }
        let norm = normalize_street_key(g.name(name_id).trim());
        let gid = if norm.is_empty() {
            0
        } else if let Some(&existing) = norm_to_group.get(&norm) {
            existing
        } else {
            let id = next_group;
            next_group = next_group.saturating_add(1);
            norm_to_group.insert(norm, id);
            id
        };
        name_id_to_group.insert(name_id, gid);
        gid
    };

    let mut active: Vec<ActiveEdge> = Vec::new();
    let mut visited = 0usize;
    let mut cancelled = false;
    snapper.visit_edges_near_until(start.point, scan_r, |e| {
        visited += 1;
        if visited & 4095 == 0 && control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled = true;
            return false;
        }
        if visited > MAX_VISITED_EDGES || active.len() >= MAX_ACTIVE_EDGES {
            return false;
        }
        // Cheap checks first to avoid touching lazy `WeightPool` for non-character/blocked/islanded streets.
        if g.char_active_index(e as usize).is_none() || m.is_blocked(e) {
            return true;
        }
        let (score, wf_only) = edge_positive_char_score(g, e as usize, &pos_slots);
        if score <= 0.0 {
            return true;
        }
        let len = f64::from(g.edge_len(e as usize));
        if len <= 0.0 {
            return true;
        }
        let mid = edge_midpoint(g, e);
        let d = haversine(start.point, mid);
        if d > max_dist * 1.15 || d < min_dist * 0.4 {
            return true;
        }
        if snapper.islanded(g, m, e) {
            return true;
        }
        if !m.usable(e * 2) && !m.usable(e * 2 + 1) {
            return true;
        }
        let name_group = intern_name(edge_name_id(g, e));
        active.push(ActiveEdge {
            edge: e,
            len,
            mid,
            score,
            wf_only,
            name_group,
        });
        active.len() < MAX_ACTIVE_EDGES
    });
    if cancelled {
        return Err(SearchStopped::Cancelled);
    }
    if active.is_empty() {
        return Ok(Vec::new());
    }
    active.sort_unstable_by_key(|a| a.edge);

    // Cluster connected active edges (same normalized street name with <= 40 m unnamed
    // intersection bridges, or connected unnamed active edges).
    let mut parent: Vec<usize> = (0..active.len()).collect();
    fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            let p = parent[x];
            parent[x] = parent[p];
            x = p;
        }
        x
    }
    fn uf_union(parent: &mut [usize], a: usize, b: usize) {
        let ra = uf_find(parent, a);
        let rb = uf_find(parent, b);
        if ra != rb {
            if ra < rb {
                parent[rb] = ra;
            } else {
                parent[ra] = rb;
            }
        }
    }

    let mut by_vertex: HashMap<u32, Vec<usize>> = HashMap::new();
    for (idx, a) in active.iter().enumerate() {
        let u = g.edge_from(a.edge as usize);
        let v = g.edge_to(a.edge as usize);
        by_vertex.entry(u).or_default().push(idx);
        if v != u {
            by_vertex.entry(v).or_default().push(idx);
        }
    }
    for inc in by_vertex.values() {
        for i in 0..inc.len() {
            for j in (i + 1)..inc.len() {
                let (ia, ib) = (inc[i], inc[j]);
                if active[ia].name_group == active[ib].name_group {
                    uf_union(&mut parent, ia, ib);
                }
            }
        }
    }
    for (ia, a) in active.iter().enumerate() {
        if a.name_group == 0 {
            continue;
        }
        let e = a.edge as usize;
        for u in [g.edge_from(e), g.edge_to(e)] {
            for &arc in g.out_arcs(u) {
                let bridge = arc >> 1;
                if bridge == a.edge || f64::from(g.edge_len(bridge as usize)) > BRIDGE_MAX_M {
                    continue;
                }
                let bgroup = intern_name(edge_name_id(g, bridge));
                if bgroup != 0 && bgroup != a.name_group {
                    continue;
                }
                let far = g.head(arc);
                if let Some(far_inc) = by_vertex.get(&far) {
                    for &ib in far_inc {
                        if active[ib].name_group == a.name_group {
                            uf_union(&mut parent, ia, ib);
                        }
                    }
                }
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..active.len() {
        groups.entry(uf_find(&mut parent, idx)).or_default().push(idx);
    }

    let has_tod = m.p.char_tod_weights.is_some() && g.has_tod();
    let mut ranked: Vec<LoopCorridor> = Vec::new();
    for members in groups.into_values() {
        let mut total_len = 0.0f64;
        let mut score_sum = 0.0f64;
        let mut act_sum = 0.0f64;
        let mut first_lon: Option<f64> = None;
        let mut sum_lon = 0.0f64;
        let mut sum_lat = 0.0f64;
        let mut edge_set = HashSet::with_capacity(members.len());
        let mut min_edge = u32::MAX;

        for &idx in &members {
            let a = &active[idx];
            total_len += a.len;
            score_sum += a.len * a.score;
            let base_lon = *first_lon.get_or_insert(a.mid[0]);
            sum_lon += unwrap_longitude(base_lon, a.mid[0]) * a.len;
            sum_lat += a.mid[1] * a.len;
            edge_set.insert(a.edge);
            min_edge = min_edge.min(a.edge);

            let edge_act_mod = if let Some(tw) = m.p.char_tod_weights
                && has_tod
            {
                if a.wf_only {
                    1.0
                } else {
                    0.35 + 0.65 * f64::from(g.char_tod_activity(a.edge as usize, tw))
                }
            } else {
                1.0
            };
            act_sum += a.len * edge_act_mod;
        }
        if total_len < MIN_CORRIDOR_LEN_M {
            continue;
        }
        let center = [wrap_longitude(sum_lon / total_len), sum_lat / total_len];
        let dist = haversine(start.point, center);
        if dist < min_dist || dist > max_dist {
            continue;
        }
        let mean_score = score_sum / total_len;
        let corridor_score = mean_score * (total_len / 200.0).sqrt().clamp(0.6, 2.5);
        let activity_mod = (act_sum / total_len).clamp(0.35, 1.0);
        let rel = ((dist - ideal_r) / ideal_r.max(1.0)).abs();
        let distance_fit = 1.0 / (1.0 + 1.5 * rel * rel);
        let rank_score = corridor_score * (0.5 + 0.5 * activity_mod) * distance_fit;

        // Pick anchor_pt on the active edge closest to centroid.
        let anchor_pt = members
            .iter()
            .map(|&idx| active[idx].mid)
            .min_by(|a, b| haversine(*a, center).total_cmp(&haversine(*b, center)))
            .unwrap_or(center);

        // Pick two extreme endpoints along the corridor (by two-pass farthest point).
        let mut pts: Vec<[f64; 2]> = Vec::with_capacity(members.len() * 2);
        for &idx in &members {
            let e = active[idx].edge as usize;
            pts.push(g.coord(g.edge_from(e)));
            pts.push(g.coord(g.edge_to(e)));
        }
        let p0 = pts[0];
        let end_a = pts
            .iter()
            .copied()
            .max_by(|a, b| haversine(*a, p0).total_cmp(&haversine(*b, p0)))
            .unwrap_or(anchor_pt);
        let end_b = pts
            .iter()
            .copied()
            .max_by(|a, b| haversine(*a, end_a).total_cmp(&haversine(*b, end_a)))
            .unwrap_or(anchor_pt);

        ranked.push(LoopCorridor {
            center,
            anchor_pt,
            end_a,
            end_b,
            bearing: bearing_rad(start.point, center),
            dist,
            rank_score,
            edge_set,
            min_edge,
        });
    }

    ranked.sort_by(|a, b| b.rank_score.total_cmp(&a.rank_score).then_with(|| a.min_edge.cmp(&b.min_edge)));

    let min_sep = 200.0_f64.max(target_m / 8.0);
    let mut distinct: Vec<LoopCorridor> = Vec::with_capacity(MAX_DISTINCT_CORRIDORS);
    for cand in ranked {
        if distinct.len() >= MAX_DISTINCT_CORRIDORS {
            break;
        }
        let is_distinct = distinct
            .iter()
            .all(|sel| haversine(cand.center, sel.center) >= min_sep || bearing_diff_rad(cand.bearing, sel.bearing) >= DISTINCT_SECTOR_RAD);
        if is_distinct {
            distinct.push(cand);
        }
    }
    Ok(distinct)
}

struct AnchoredOutcome {
    hit: Option<Route>,
    fallback: Option<Route>,
    settled: usize,
}

fn route_char_score(g: &Graph, m: &Metric, r: &Route) -> f64 {
    let pos_slots = positive_char_slots(g, &m.p);
    if pos_slots.is_empty() {
        return 0.0;
    }
    r.pieces
        .iter()
        .map(|p| {
            let (s, _) = edge_positive_char_score(g, (p.de >> 1) as usize, &pos_slots);
            p.len * s
        })
        .sum()
}

/// Attempts up to 9 corridor-anchored loop triangles guiding the far leg past
/// `corridor`, returning exact settled work plus any hit or valid fallback route.
fn plan_corridor_anchored(env: LoopEnv<'_, '_>, start: &Snap, target: Target, corridor: &LoopCorridor, round: usize) -> Result<AnchoredOutcome, SearchStopped> {
    let LoopEnv { g, m, snapper, search } = env;
    let request_control = search.control.clone();
    let total_budget = search
        .control
        .max_settled
        .min((target.estimated_metres(m.p.foot) * 180.0).clamp(500_000.0, 8_000_000.0) as usize);
    if total_budget == 0 {
        return Err(SearchStopped::Exhausted);
    }
    let anchored_budget = total_budget / 2;
    if anchored_budget == 0 {
        return Ok(AnchoredOutcome {
            hit: None,
            fallback: None,
            settled: 0,
        });
    }
    let leg_budget = (anchored_budget / 3).clamp(50_000, 750_000);

    let pass = {
        let centered = Pass::near(snapper, g, m, corridor.center, 65.0);
        if centered.is_empty() {
            Pass::near(snapper, g, m, corridor.anchor_pt, 65.0)
        } else {
            centered
        }
    };
    let places_buf = if pass.is_empty() { Vec::new() } else { vec![pass] };
    let target_m = target.estimated_metres(m.p.foot);
    let initial_radius = target_m / 3.8;
    let base_radius = initial_radius.max(corridor.dist / 0.866).clamp(0.75 * initial_radius, 1.30 * initial_radius);
    let flip = round % 2 == 1;
    let offsets = if flip { [0.52, -0.52] } else { [-0.52, 0.52] };
    let base_sway = match round {
        1 => 0.18,
        2 => -0.18,
        _ => 0.0,
    };
    let sways = [base_sway, base_sway + 0.25, base_sway - 0.25];

    let mut settled = 0usize;
    let mut exhausted = false;
    let mut best_hit: Option<(f64, Route)> = None;
    let mut best_any: Option<(f64, Route)> = None;

    // Order corridor endpoints to match the requested winding around `start`.
    let (mut ea, mut eb) = (corridor.end_a, corridor.end_b);
    let ba = bearing_rad(start.point, ea);
    let bb = bearing_rad(start.point, eb);
    let cw = (bb - ba).rem_euclid(std::f64::consts::TAU) <= std::f64::consts::PI;
    if cw == flip {
        std::mem::swap(&mut ea, &mut eb);
    }
    let end_sep = haversine(ea, eb);
    let end_perim = haversine(start.point, ea) + end_sep + haversine(eb, start.point);
    let try_direct_ends = end_sep >= 120.0 && (0.65 * target_m..=1.05 * target_m).contains(&end_perim);

    let mut radius = base_radius;
    let mut sway_idx = 0usize;
    let mut retries_in_sway = 0usize;

    for attempt in 0..9 {
        if search.control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SearchStopped::Cancelled);
        }
        if settled >= anchored_budget {
            exhausted = true;
            break;
        }

        let anchors: Option<[Snap; 2]> = if attempt == 0 && try_direct_ends {
            let sa = snapper.snap(g, m, ea, 180.0);
            let sb = snapper.snap(g, m, eb, 180.0);
            match (sa, sb) {
                (Some(a), Some(b)) => Some([a, b]),
                _ => None,
            }
        } else {
            if retries_in_sway == 3 {
                sway_idx = (sway_idx + 1) % sways.len();
                retries_in_sway = 0;
                radius = base_radius;
            }
            retries_in_sway += 1;
            let angle = corridor.bearing + sways[sway_idx];
            let snap_r = (radius * 0.3).clamp(200.0, 1500.0);
            let a = snapper.snap(g, m, destination(start.point, radius, angle + offsets[0]), snap_r);
            let b = snapper.snap(g, m, destination(start.point, radius, angle + offsets[1]), snap_r);
            match (a, b) {
                (Some(a), Some(b)) => Some([a, b]),
                _ => {
                    radius *= 0.9;
                    None
                }
            }
        };

        let Some([a0, a1]) = anchors else {
            continue;
        };

        let points = [*start, a0, a1, *start];
        let on_legs = legs_for([start.point, a0.point, a1.point], &places_buf);
        let mut used = HashSet::new();
        let mut des = Vec::new();
        for (leg, pair) in points.windows(2).enumerate() {
            search.control = request_control.for_leg();
            search.control.max_settled = anchored_budget.saturating_sub(settled).min(leg_budget);
            let passing: Vec<Pass> = on_legs[leg]
                .iter()
                .map(|&i| places_buf[i].clone().through(g, m, &pair[0], &pair[1]))
                .filter(|p| !p.is_empty())
                .collect();
            let mut found = if passing.is_empty() {
                search.route_penalized(g, m, &pair[0], &pair[1], &used)
            } else {
                search.route_passing_penalized(g, m, &pair[0], &pair[1], &Passes::new(passing.clone()), &used)
            };
            settled += search.settled;
            if !passing.is_empty() && found.is_none() && !matches!(search.stopped, Some(SearchStopped::Cancelled)) && settled < anchored_budget {
                search.control = request_control.for_leg();
                search.control.max_settled = anchored_budget.saturating_sub(settled).min(leg_budget);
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
        let mut found = sided.unwrap_or(Found {
            sides: Vec::new(),
            des,
            weight: 0.0,
            same_edge: false,
            settled,
        });
        found.settled = settled;
        let mut r = route::assemble(g, m, &found, start, start);
        if !m.sided() {
            r.weight = r
                .pieces
                .iter()
                .map(|p| m.weight(p.de) * (p.len / (g.edge_len((p.de >> 1) as usize) as f64).max(1e-9)) as f32)
                .sum::<f32>()
                + r.pieces.windows(2).map(|p| m.turn(p[0].de, p[1].de)).sum::<f32>();
        }
        let ratio = target.measure(&r) / target.value();
        let r_reuse = reuse(g, &r, start);
        if (ratio - 1.0).abs() <= MAX_ERROR && r_reuse <= MAX_REUSE {
            let hits = r.pieces.iter().any(|p| corridor.edge_set.contains(&(p.de >> 1)));
            let c_score = route_char_score(g, m, &r);
            let busy = r
                .pieces
                .iter()
                .filter(|p| g.way_of(p.de).level == crate::kinds::BUSY)
                .map(|p| p.len)
                .sum::<f64>()
                / r.distance.max(1.0);
            let explore = matches!(m.p.rules.as_str(), "gh-fun" | "explore-walk");
            let quality = if explore { busy * 10.0 } else { 0.0 } + (ratio - 1.0).abs() * 0.01 + r_reuse * 0.05 - c_score / r.distance.max(1.0);
            if hits && c_score > 0.0 {
                if best_hit.as_ref().is_none_or(|b| quality < b.0) {
                    best_hit = Some((quality, r));
                }
                break;
            } else if best_any.as_ref().is_none_or(|b| quality < b.0) {
                best_any = Some((quality, r));
            }
            if !(attempt == 0 && try_direct_ends) && ratio > 0.0 {
                radius *= (1.0 / ratio).clamp(0.65, 1.5);
            }
        } else if !(attempt == 0 && try_direct_ends) && ratio > 0.0 {
            radius *= (1.0 / ratio).clamp(0.65, 1.5);
        }
    }

    if search.control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(SearchStopped::Cancelled);
    }
    let _ = exhausted;
    Ok(AnchoredOutcome {
        hit: best_hit.map(|(_, r)| r),
        fallback: best_any.map(|(_, r)| r),
        settled,
    })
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

    /// Builds a clean 7×7 residential grid centered at `(0, 0)` with 200 m blocks
    /// (total 1200 m × 1200 m, plenty of loops around 2000 m) and returns
    /// `(graph, east_corridor_edges, west_corridor_edges)`.
    fn grid_for_corridor_loops() -> (Graph, Vec<u32>, Vec<u32>) {
        let pt = |ix: i32, iy: i32| -> [i32; 2] {
            let x_m = f64::from(ix - 3) * 200.0;
            let y_m = f64::from(iy - 3) * 200.0;
            [(x_m / 111_320.0 * 1e7).round() as i32, (y_m / 110_540.0 * 1e7).round() as i32]
        };
        let mut nodes = Vec::new();
        for iy in 0..7 {
            for ix in 0..7 {
                nodes.push(pt(ix, iy));
            }
        }
        let id = |ix: i32, iy: i32| (iy * 7 + ix) as u32;
        let mut net = support::Network::new(&nodes);
        let mut east_edges = Vec::new();
        let mut west_edges = Vec::new();
        for iy in 0..7 {
            for ix in 0..7 {
                if ix + 1 < 7 {
                    let e = net.edge(id(ix, iy), id(ix + 1, iy));
                    e.way.name = (iy + 1) as u32;
                }
                if iy + 1 < 7 {
                    let idx = net.streets.len() as u32;
                    let e = net.edge(id(ix, iy), id(ix, iy + 1));
                    e.way.name = (10 + ix) as u32;
                    // East corridor along column ix=5 (x=+400 m, y in [-200..+200])
                    if ix == 5 && (2..=3).contains(&iy) {
                        east_edges.push(idx);
                    }
                    // West corridor along column ix=1 (x=-400 m, y in [-200..+200])
                    if ix == 1 && (2..=3).contains(&iy) {
                        west_edges.push(idx);
                    }
                }
            }
        }
        // Attach a tail so Snapper's MIN_NETWORK_EDGES keeps the grid component.
        let mut prev = 0u32;
        for k in 0..crate::snap::MIN_NETWORK_EDGES {
            let next = net.nodes.len() as u32;
            net.nodes.push([(-700.0 - f64::from(k) * 5.0) as i32 * 100, -700_000]);
            net.flags.push(0);
            net.edge(prev, next);
            prev = next;
        }
        let mut g = net.build();
        let names = [
            "",
            "Row 0",
            "Row 1",
            "Row 2",
            "Center Ave",
            "Row 4",
            "Row 5",
            "Row 6",
            "Unused8",
            "Unused9",
            "Col 0",
            "West Market St",
            "Col 2",
            "Col 3",
            "Col 4",
            "East Arts Ave",
            "Col 6",
        ];
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for s in names {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
        (g, east_edges, west_edges)
    }

    #[test]
    fn corridor_anchored_loop_anchors_to_east_corridor_and_seed_switches_distinct_corridors() {
        let (base_g, east_edges, west_edges) = grid_for_corridor_loops();
        assert_eq!(east_edges.len(), 2);
        assert_eq!(west_edges.len(), 2);

        // 1. Single corridor to the East -> explore loop anchors onto the Eastern corridor!
        let mut g_east = base_g.clone();
        let east_entries: Vec<(u32, &[u8])> = east_edges.iter().map(|&e| (e, &[15u8, 15, 15, 14, 12, 0][..])).collect();
        support::attach_character(&mut g_east, &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"], &east_entries);
        let snapper = Snapper::new(&g_east);
        let m = Metric::new(&g_east, Params::builtin("explore", None).unwrap());
        let start = snapper.snap(&g_east, &m, [0.0, 0.0], 100.0).unwrap();
        let r = plan(&g_east, &m, &snapper, &mut Search::new(&g_east), &start, Target::Distance(2000.0), 0)
            .unwrap()
            .expect("anchored loop must succeed");
        assert!((r.distance / 2000.0 - 1.0).abs() <= MAX_ERROR, "dist={}", r.distance);
        assert!(reuse(&g_east, &r, &start) <= MAX_REUSE);
        assert!(
            r.pieces.iter().any(|p| east_edges.contains(&(p.de >> 1))),
            "expected explore loop to visit East Arts Ave corridor"
        );

        // 2. Two distinct corridors (East & West) -> seed=0 and seed=1 visit two distinct corridors!
        let mut g_two = base_g.clone();
        let mut both_entries: Vec<(u32, &[u8])> = east_edges.iter().map(|&e| (e, &[15u8, 15, 15, 14, 12, 0][..])).collect();
        both_entries.extend(west_edges.iter().map(|&e| (e, &[14u8, 14, 14, 13, 11, 0][..])));
        both_entries.sort_by_key(|&(e, _)| e);
        support::attach_character(&mut g_two, &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"], &both_entries);
        let snapper_two = Snapper::new(&g_two);
        let m_two = Metric::new(&g_two, Params::builtin("explore", None).unwrap());
        let start_two = snapper_two.snap(&g_two, &m_two, [0.0, 0.0], 100.0).unwrap();
        let r0 = plan(&g_two, &m_two, &snapper_two, &mut Search::new(&g_two), &start_two, Target::Distance(2000.0), 0)
            .unwrap()
            .expect("seed 0 loop");
        let r1 = plan(&g_two, &m_two, &snapper_two, &mut Search::new(&g_two), &start_two, Target::Distance(2000.0), 1)
            .unwrap()
            .expect("seed 1 loop");
        let r0_east = r0.pieces.iter().any(|p| east_edges.contains(&(p.de >> 1)));
        let r1_west = r1.pieces.iter().any(|p| west_edges.contains(&(p.de >> 1)));
        assert!(r0_east, "seed 0 should visit higher-ranked East corridor");
        assert!(r1_west, "seed 1 should visit second distinct West corridor");

        // 3. Fallback gracefully when no `.char` is loaded!
        let snapper_plain = Snapper::new(&base_g);
        let m_plain = Metric::new(&base_g, Params::builtin("explore", None).unwrap());
        let start_plain = snapper_plain.snap(&base_g, &m_plain, [0.0, 0.0], 100.0).unwrap();
        let r_plain = plan(
            &base_g,
            &m_plain,
            &snapper_plain,
            &mut Search::new(&base_g),
            &start_plain,
            Target::Distance(2000.0),
            0,
        )
        .unwrap()
        .expect("plain fallback loop without .char must succeed");
        assert!((r_plain.distance / 2000.0 - 1.0).abs() <= MAX_ERROR);

        // 4. Time-of-day weights shift seed=0 from morning cafe corridor (East) to late-night bar corridor (West).
        let mut g_tod = base_g.clone();
        let mut score_entries: Vec<(u32, &[u8])> = east_edges.iter().map(|&e| (e, &[14u8, 12, 12, 14, 8, 0][..])).collect();
        score_entries.extend(west_edges.iter().map(|&e| (e, &[14u8, 12, 12, 14, 8, 0][..])));
        score_entries.sort_by_key(|&(e, _)| e);
        let mut tod_entries: Vec<(u32, [u8; 4])> = east_edges.iter().map(|&e| (e, [15u8, 12, 2, 0])).collect();
        tod_entries.extend(west_edges.iter().map(|&e| (e, [0u8, 2, 14, 15])));
        tod_entries.sort_by_key(|&(e, _)| e);
        support::attach_character_with_tod(
            &mut g_tod,
            &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"],
            &score_entries,
            &tod_entries,
        );
        let snapper_tod = Snapper::new(&g_tod);

        let mut p_morning = Params::builtin("explore", None).unwrap();
        p_morning.char_tod_weights = Some(crate::cost::tod_weights_for_local_time_quantized(9, 0));
        let m_morning = Metric::new(&g_tod, p_morning);
        let start_m = snapper_tod.snap(&g_tod, &m_morning, [0.0, 0.0], 100.0).unwrap();
        let r_morning = plan(
            &g_tod,
            &m_morning,
            &snapper_tod,
            &mut Search::new(&g_tod),
            &start_m,
            Target::Distance(2000.0),
            0,
        )
        .unwrap()
        .expect("morning loop");
        assert!(
            r_morning.pieces.iter().any(|p| east_edges.contains(&(p.de >> 1))),
            "09:00 seed=0 loop should pick morning-active East corridor"
        );

        let mut p_late = Params::builtin("explore", None).unwrap();
        p_late.char_tod_weights = Some(crate::cost::tod_weights_for_local_time_quantized(23, 30));
        let m_late = Metric::new(&g_tod, p_late);
        let start_l = snapper_tod.snap(&g_tod, &m_late, [0.0, 0.0], 100.0).unwrap();
        let r_late = plan(&g_tod, &m_late, &snapper_tod, &mut Search::new(&g_tod), &start_l, Target::Distance(2000.0), 0)
            .unwrap()
            .expect("late loop");
        assert!(
            r_late.pieces.iter().any(|p| west_edges.contains(&(p.de >> 1))),
            "23:30 seed=0 loop should switch to late-night West corridor"
        );

        // 5. CRITICAL-1 & HIGH-2: `max_settled == 0` returns Exhausted, cancelled returns Cancelled,
        //    and disconnected high-character islands are excluded by `snapper.islanded`.
        let mut s_zero = Search::new(&g_east);
        s_zero.control.max_settled = 0;
        assert!(matches!(
            plan(&g_east, &m, &snapper, &mut s_zero, &start, Target::Distance(2000.0), 0),
            Err(SearchStopped::Exhausted)
        ));

        let mut s_cancel = Search::new(&g_east);
        s_cancel.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            plan(&g_east, &m, &snapper, &mut s_cancel, &start, Target::Distance(2000.0), 0),
            Err(SearchStopped::Cancelled)
        ));

        // Disconnected 2-edge island (`< MIN_NETWORK_EDGES`) at North `(0, +420 m)` with higher
        // character score than East must be ignored by `discover_loop_corridors`!
        let pt_m = |x_m: f64, y_m: f64| -> [i32; 2] { [(x_m / 111_320.0 * 1e7).round() as i32, (y_m / 110_540.0 * 1e7).round() as i32] };
        let mut nodes = Vec::new();
        for iy in 0..7 {
            for ix in 0..7 {
                nodes.push(pt_m(f64::from(ix - 3) * 200.0, f64::from(iy - 3) * 200.0));
            }
        }
        let isl0 = nodes.len() as u32;
        nodes.push(pt_m(-200.0, 420.0));
        let isl1 = nodes.len() as u32;
        nodes.push(pt_m(0.0, 420.0));
        let isl2 = nodes.len() as u32;
        nodes.push(pt_m(200.0, 420.0));
        let id = |ix: i32, iy: i32| (iy * 7 + ix) as u32;
        let mut net = support::Network::new(&nodes);
        let mut east_isl = Vec::new();
        for iy in 0..7 {
            for ix in 0..7 {
                if ix + 1 < 7 {
                    net.edge(id(ix, iy), id(ix + 1, iy)).way.name = (iy + 1) as u32;
                }
                if iy + 1 < 7 {
                    let idx = net.streets.len() as u32;
                    net.edge(id(ix, iy), id(ix, iy + 1)).way.name = (10 + ix) as u32;
                    if ix == 5 && (2..=3).contains(&iy) {
                        east_isl.push(idx);
                    }
                }
            }
        }
        let isl_e1 = net.streets.len() as u32;
        net.edge(isl0, isl1).way.name = 17;
        let isl_e2 = net.streets.len() as u32;
        net.edge(isl1, isl2).way.name = 17;
        let mut prev = 0u32;
        for k in 0..crate::snap::MIN_NETWORK_EDGES {
            let next = net.nodes.len() as u32;
            net.nodes.push([(-700 - (k as i32) * 5) * 100, -700_000]);
            net.flags.push(0);
            net.edge(prev, next);
            prev = next;
        }
        let mut g_isl = net.build();
        let names = [
            "",
            "Row 0",
            "Row 1",
            "Row 2",
            "Center Ave",
            "Row 4",
            "Row 5",
            "Row 6",
            "Unused8",
            "Unused9",
            "Col 0",
            "West Market St",
            "Col 2",
            "Col 3",
            "Col 4",
            "East Arts Ave",
            "Col 6",
            "Island Promenade",
        ];
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for s in names {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g_isl.str_offsets = Box::leak(offsets.into_boxed_slice());
        g_isl.str_bytes = Box::leak(bytes.into_boxed_slice());
        let mut isl_entries: Vec<(u32, &[u8])> = east_isl.iter().map(|&e| (e, &[12u8, 12, 12, 12, 10, 0][..])).collect();
        isl_entries.push((isl_e1, &[15u8, 15, 15, 15, 15, 0][..]));
        isl_entries.push((isl_e2, &[15u8, 15, 15, 15, 15, 0][..]));
        isl_entries.sort_by_key(|&(e, _)| e);
        support::attach_character(&mut g_isl, &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"], &isl_entries);
        let snapper_isl = Snapper::new(&g_isl);
        let m_isl = Metric::new(&g_isl, Params::builtin("explore", None).unwrap());
        let start_isl = snapper_isl.snap(&g_isl, &m_isl, [0.0, 0.0], 100.0).unwrap();
        let found_corrs = discover_loop_corridors(&g_isl, &m_isl, &snapper_isl, &start_isl, Target::Distance(2000.0), &Default::default()).unwrap();
        assert_eq!(found_corrs.len(), 1, "island corridor must be filtered out: len={}", found_corrs.len());
        assert!(found_corrs[0].edge_set.contains(&east_isl[0]));
    }
}
