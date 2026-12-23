//! Structured, deterministic comparison of two routes (shared stretches,
//! top-level measured deltas, and per-corridor divergences).
//!
//! Designed as a reusable core primitive for `/v1/compare`, route alternatives,
//! and trade-off/Pareto responses without duplicating diff logic.

use crate::cost::{self, Metric};
use crate::crossings::Index as CrossingIndex;
use crate::graph::{self, Graph};
use crate::kinds;
use crate::route::{self, Route};
use crate::summary::{
    self, RouteSummary, SummaryLeg, infra_bucket, park_meters_of_piece, round4, route_crossings_legs, summarize_legs, tenth, traffic_level_of,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Maximum per-edge occurrences indexed during sparse LCS alignment so
/// pathological self-looping routes stay strictly O(N log N).
const MAX_LCS_OCCURRENCES: usize = 16;

/// Ignore sub-metre snap differences when emitting divergent corridors.
const MIN_DIVERGENCE_M: f64 = 1.0;

/// Maximum primary street names reported per side of a divergent corridor.
const MAX_CORRIDOR_STREETS: usize = 5;

/// Measured top-level metric deltas (`candidate - baseline`).
/// Every field reconciles directly against `candidate.summary - baseline.summary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonDelta {
    pub ascent: f64,
    pub busy_meters: f64,
    pub descent: f64,
    pub distance: f64,
    pub duration: f64,
    pub park_meters: f64,
    pub path_meters: f64,
    pub protected_meters: f64,
    pub signalized_crossings: i32,
    pub turns: i32,
    pub unprotected_busy_meters: f64,
    pub unsignalized_busy_crossings: i32,
    pub unsignalized_crossings: i32,
}

impl ComparisonDelta {
    /// Exact delta `candidate - baseline` derived from two standardized summaries.
    pub fn between(baseline: &RouteSummary, candidate: &RouteSummary) -> Self {
        Self {
            ascent: tenth(candidate.ascent - baseline.ascent),
            busy_meters: tenth(candidate.traffic.busy.meters - baseline.traffic.busy.meters),
            descent: tenth(candidate.descent - baseline.descent),
            distance: tenth(candidate.distance - baseline.distance),
            duration: tenth(candidate.duration - baseline.duration),
            park_meters: tenth(candidate.parks.meters - baseline.parks.meters),
            path_meters: tenth(candidate.infra.path.meters - baseline.infra.path.meters),
            protected_meters: tenth(candidate.infra.protected.meters - baseline.infra.protected.meters),
            signalized_crossings: candidate.crossings.signalized as i32 - baseline.crossings.signalized as i32,
            turns: candidate.turns as i32 - baseline.turns as i32,
            unprotected_busy_meters: tenth(candidate.infra.unprotected_busy.meters - baseline.infra.unprotected_busy.meters),
            unsignalized_busy_crossings: candidate.crossings.busy_unsignalized as i32 - baseline.crossings.busy_unsignalized as i32,
            unsignalized_crossings: candidate.crossings.unsignalized as i32 - baseline.crossings.unsignalized as i32,
        }
    }
}

/// One divergent corridor where the candidate route departs from the baseline
/// route and rejoins, with coordinate spans, street names, and measured deltas.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Divergence {
    pub ascent_delta: f64,
    pub baseline_span: [usize; 2],
    pub baseline_streets: Vec<String>,
    pub busy_meters_delta: f64,
    pub candidate_span: [usize; 2],
    pub candidate_streets: Vec<String>,
    pub distance_delta: f64,
    pub duration_delta: f64,
    pub end_coord: [f64; 2],
    pub park_meters_delta: f64,
    pub signalized_crossings_delta: i32,
    pub start_coord: [f64; 2],
    pub unprotected_busy_delta: f64,
    pub unsignalized_crossings_delta: i32,
}

/// Structured comparison of a candidate route against a baseline route.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteComparison {
    pub delta: ComparisonDelta,
    pub divergences: Vec<Divergence>,
    pub shared_distance: f64,
    pub shared_share: f64,
}

impl RouteComparison {
    /// Remap raw polyline coordinate spans in `divergences` through simplified
    /// geometry index maps (from `shape_legs_*`).
    pub fn remap_spans(&mut self, baseline_at: &[usize], candidate_at: &[usize]) {
        let map = |at: &[usize], idx: usize| -> usize { if at.is_empty() { 0 } else { at[idx.min(at.len() - 1)] } };
        for div in &mut self.divergences {
            div.baseline_span = [map(baseline_at, div.baseline_span[0]), map(baseline_at, div.baseline_span[1])];
            div.candidate_span = [map(candidate_at, div.candidate_span[0]), map(candidate_at, div.candidate_span[1])];
        }
    }
}

/// Compare two single-leg routes on the same graph under possibly different metrics.
pub fn compare_routes(g: &Graph, baseline_m: &Metric, baseline: &Route, candidate_m: &Metric, candidate: &Route, crossings: &CrossingIndex) -> RouteComparison {
    let base_leg = SummaryLeg {
        g,
        m: baseline_m,
        crossings,
        route: baseline,
    };
    let cand_leg = SummaryLeg {
        g,
        m: candidate_m,
        crossings,
        route: candidate,
    };
    compare_legs(std::slice::from_ref(&base_leg), std::slice::from_ref(&cand_leg))
}

/// Compare two single-leg routes on the same graph and metric (e.g. alternatives or Pareto options).
pub fn compare_routes_same_metric(g: &Graph, m: &Metric, baseline: &Route, candidate: &Route, crossings: &CrossingIndex) -> RouteComparison {
    compare_routes(g, m, baseline, m, candidate, crossings)
}

/// Compare two multi-leg routes, computing their summaries and crossings automatically.
pub fn compare_legs(baseline: &[SummaryLeg<'_>], candidate: &[SummaryLeg<'_>]) -> RouteComparison {
    let base_crossings = route_crossings_legs(baseline);
    let cand_crossings = route_crossings_legs(candidate);
    let base_summary = summary::summarize_legs_with_overrides(
        baseline,
        0.0,
        0.0,
        None,
        Some(summary::crossing_summary_from(base_crossings.iter().map(|c| (c.light, c.level)))),
    );
    let cand_summary = summary::summarize_legs_with_overrides(
        candidate,
        0.0,
        0.0,
        None,
        Some(summary::crossing_summary_from(cand_crossings.iter().map(|c| (c.light, c.level)))),
    );
    let base_c: Vec<(usize, bool, u8)> = base_crossings.iter().map(|c| (c.index, c.light, c.level)).collect();
    let cand_c: Vec<(usize, bool, u8)> = cand_crossings.iter().map(|c| (c.index, c.light, c.level)).collect();
    compare_legs_with_summaries(baseline, &base_summary, Some(&base_c), candidate, &cand_summary, Some(&cand_c))
}

/// Compare two multi-leg routes using already-computed summaries and optional
/// raw-coordinate crossing lists `(raw_coord_index, light, level)`.
pub fn compare_legs_with_summaries(
    baseline: &[SummaryLeg<'_>],
    baseline_summary: &RouteSummary,
    baseline_crossings: Option<&[(usize, bool, u8)]>,
    candidate: &[SummaryLeg<'_>],
    candidate_summary: &RouteSummary,
    candidate_crossings: Option<&[(usize, bool, u8)]>,
) -> RouteComparison {
    let delta = ComparisonDelta::between(baseline_summary, candidate_summary);

    let flat_a = FlatRoute::from_legs(baseline);
    let flat_b = FlatRoute::from_legs(candidate);

    let owned_a;
    let cross_a: &[(usize, bool, u8)] = match baseline_crossings {
        Some(c) => c,
        None => {
            owned_a = route_crossings_legs(baseline)
                .into_iter()
                .map(|c| (c.index, c.light, c.level))
                .collect::<Vec<_>>();
            &owned_a
        }
    };
    let owned_b;
    let cross_b: &[(usize, bool, u8)] = match candidate_crossings {
        Some(c) => c,
        None => {
            owned_b = route_crossings_legs(candidate)
                .into_iter()
                .map(|c| (c.index, c.light, c.level))
                .collect::<Vec<_>>();
            &owned_b
        }
    };

    let mut matches = match_edges_lcs(&flat_a.pieces, &flat_b.pieces);
    if matches.is_empty() && !flat_a.pieces.is_empty() && !flat_b.pieces.is_empty() {
        let same_graph = flat_a.pieces.iter().any(|a| flat_b.pieces.iter().any(|b| a.graph_ptr == b.graph_ptr));
        if !same_graph {
            matches = match_geometry_fallback(&flat_a.pieces, &flat_b.pieces);
        }
    }

    let raw_shared: f64 = matches.iter().map(|&(ia, ib)| flat_a.pieces[ia].len.min(flat_b.pieces[ib].len)).sum();
    let max_dist = baseline_summary.distance.max(candidate_summary.distance);
    let min_dist = baseline_summary.distance.min(candidate_summary.distance);
    let shared_distance = tenth(raw_shared).min(min_dist);
    let shared_share = if max_dist > 0.0 {
        round4((shared_distance / max_dist).clamp(0.0, 1.0))
    } else {
        1.0
    };

    // Build divergent corridors from gaps between consecutive matched pieces.
    let mut gaps: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
    let (mut prev_a, mut prev_b) = (0usize, 0usize);
    for &(ma, mb) in &matches {
        if ma > prev_a || mb > prev_b {
            gaps.push((prev_a..ma, prev_b..mb));
        }
        prev_a = ma + 1;
        prev_b = mb + 1;
    }
    if prev_a < flat_a.pieces.len() || prev_b < flat_b.pieces.len() {
        gaps.push((prev_a..flat_a.pieces.len(), prev_b..flat_b.pieces.len()));
    }

    let mut divergences = Vec::new();
    for (a_range, b_range) in gaps {
        let a_len: f64 = flat_a.pieces[a_range.clone()].iter().map(|p| p.len).sum();
        let b_len: f64 = flat_b.pieces[b_range.clone()].iter().map(|p| p.len).sum();
        if a_len < MIN_DIVERGENCE_M && b_len < MIN_DIVERGENCE_M {
            continue;
        }
        let a_span = flat_a.span_for(&a_range);
        let b_span = flat_b.span_for(&b_range);

        let start_coord = if !a_range.is_empty() {
            flat_a.coord_at(a_span[0])
        } else {
            flat_b.coord_at(b_span[0])
        };
        let end_coord = if !a_range.is_empty() {
            flat_a.coord_at(a_span[1])
        } else {
            flat_b.coord_at(b_span[1])
        };

        let m_a = CorridorMetrics::measure(&flat_a, &a_range, a_span, cross_a);
        let m_b = CorridorMetrics::measure(&flat_b, &b_range, b_span, cross_b);

        divergences.push(Divergence {
            ascent_delta: tenth(m_b.ascent - m_a.ascent),
            baseline_span: a_span,
            baseline_streets: primary_streets(&flat_a.pieces[a_range.clone()]),
            busy_meters_delta: tenth(m_b.busy_meters - m_a.busy_meters),
            candidate_span: b_span,
            candidate_streets: primary_streets(&flat_b.pieces[b_range.clone()]),
            distance_delta: tenth(m_b.distance - m_a.distance),
            duration_delta: tenth(m_b.duration - m_a.duration),
            end_coord: round5_coord(end_coord),
            park_meters_delta: tenth(m_b.park_meters - m_a.park_meters),
            signalized_crossings_delta: m_b.signalized_crossings - m_a.signalized_crossings,
            start_coord: round5_coord(start_coord),
            unprotected_busy_delta: tenth(m_b.unprotected_busy_meters - m_a.unprotected_busy_meters),
            unsignalized_crossings_delta: m_b.unsignalized_crossings - m_a.unsignalized_crossings,
        });
    }

    RouteComparison {
        delta,
        divergences,
        shared_distance,
        shared_share,
    }
}

struct FlatPiece {
    graph_ptr: usize,
    de: u32,
    coord_from: usize,
    coord_to: usize,
    len: f64,
    secs: f64,
    level: u8,
    unprotected_busy: bool,
    park_meters: f64,
    street: String,
    midpoint: [f64; 2],
    bearing: f64,
}

struct FlatRoute {
    pieces: Vec<FlatPiece>,
    coords: Vec<[f64; 2]>,
    ele: Vec<f32>,
}

impl FlatRoute {
    fn from_legs(legs: &[SummaryLeg<'_>]) -> Self {
        let mut coords: Vec<[f64; 2]> = Vec::new();
        let mut ele: Vec<f32> = Vec::new();
        let mut pieces: Vec<FlatPiece> = Vec::new();
        for leg in legs {
            let (g, m, r) = (leg.g, leg.m, leg.route);
            let same_point = coords.last().zip(r.coords.first()).is_some_and(|(a, b)| a == b);
            let skip = usize::from(same_point);
            let offset = coords.len().saturating_sub(skip);
            coords.extend_from_slice(&r.coords[skip.min(r.coords.len())..]);
            ele.extend_from_slice(&r.ele[skip.min(r.ele.len())..]);

            let graph_ptr = g as *const Graph as usize;
            for (i, p) in r.pieces.iter().enumerate() {
                if p.len < 0.01 {
                    continue;
                }
                let a = offset + r.piece_first[i];
                let b = a + p.pts.len().saturating_sub(1);
                let w = g.way_of(p.de);
                let level = traffic_level_of(g, m, &w, p.de);
                let unprotected_busy = infra_bucket(m, &w, p.de, level) == 3;
                let park_meters = park_meters_of_piece(g, p);
                let name_id = if w.name != 0 {
                    w.name
                } else {
                    g.path_name(p.de >> 1).map_or(0, |pn| pn.beside)
                };
                let street = g.name(name_id).to_string();
                let first = p.pts.first().copied().unwrap_or([0.0, 0.0]);
                let last = p.pts.last().copied().unwrap_or(first);
                let midpoint = [(first[0] + last[0]) * 0.5, (first[1] + last[1]) * 0.5];
                let bearing = graph::bearing(first, last);
                pieces.push(FlatPiece {
                    graph_ptr,
                    de: p.de,
                    coord_from: a,
                    coord_to: b,
                    len: p.len,
                    secs: p.secs,
                    level,
                    unprotected_busy,
                    park_meters,
                    street,
                    midpoint,
                    bearing,
                });
            }
        }
        Self { pieces, coords, ele }
    }

    fn span_for(&self, range: &std::ops::Range<usize>) -> [usize; 2] {
        if !range.is_empty() {
            return [self.pieces[range.start].coord_from, self.pieces[range.end - 1].coord_to];
        }
        if range.start < self.pieces.len() {
            let idx = self.pieces[range.start].coord_from;
            [idx, idx]
        } else if let Some(last) = self.pieces.last() {
            [last.coord_to, last.coord_to]
        } else {
            [0, 0]
        }
    }

    fn coord_at(&self, idx: usize) -> [f64; 2] {
        if self.coords.is_empty() {
            [0.0, 0.0]
        } else {
            self.coords[idx.min(self.coords.len() - 1)]
        }
    }
}

#[derive(Default)]
struct CorridorMetrics {
    distance: f64,
    duration: f64,
    ascent: f64,
    busy_meters: f64,
    unprotected_busy_meters: f64,
    park_meters: f64,
    signalized_crossings: i32,
    unsignalized_crossings: i32,
}

impl CorridorMetrics {
    fn measure(flat: &FlatRoute, range: &std::ops::Range<usize>, span: [usize; 2], crossings: &[(usize, bool, u8)]) -> Self {
        let mut out = Self::default();
        if range.is_empty() {
            return out;
        }
        for p in &flat.pieces[range.clone()] {
            out.distance += p.len;
            out.duration += p.secs;
            if p.level == kinds::BUSY {
                out.busy_meters += p.len;
            }
            if p.unprotected_busy {
                out.unprotected_busy_meters += p.len;
            }
            out.park_meters += p.park_meters;
        }
        if !flat.ele.is_empty() && span[0] <= span[1] && span[1] < flat.ele.len() {
            out.ascent = route::climbing(&flat.ele[span[0]..=span[1]]).0;
        }
        for &(idx, light, _) in crossings {
            if idx >= span[0] && idx <= span[1] {
                if light {
                    out.signalized_crossings += 1;
                } else {
                    out.unsignalized_crossings += 1;
                }
            }
        }
        out
    }
}

fn round5_coord(p: [f64; 2]) -> [f64; 2] {
    [(p[0] * 1e5).round() / 1e5 + 0.0, (p[1] * 1e5).round() / 1e5 + 0.0]
}

/// Primary street names along a corridor, ordered by total distance descending
/// (tie-broken by first appearance), up to `MAX_CORRIDOR_STREETS`.
fn primary_streets(pieces: &[FlatPiece]) -> Vec<String> {
    let mut totals: Vec<(&str, f64, usize)> = Vec::new();
    for (order, p) in pieces.iter().enumerate() {
        if p.street.is_empty() {
            continue;
        }
        if let Some(entry) = totals.iter_mut().find(|e| e.0 == p.street.as_str()) {
            entry.1 += p.len;
        } else {
            totals.push((p.street.as_str(), p.len, order));
        }
    }
    totals.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2)));
    totals.into_iter().take(MAX_CORRIDOR_STREETS).map(|(s, _, _)| s.to_string()).collect()
}

/// Hunt-Szymanski sparse LCS over `(graph_ptr, de)`, returning strictly
/// increasing matched `(a_index, b_index)` pairs in O((N + M) log N) time.
fn match_edges_lcs(a: &[FlatPiece], b: &[FlatPiece]) -> Vec<(usize, usize)> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut b_positions: HashMap<(usize, u32), Vec<usize>> = HashMap::with_capacity(b.len());
    for (j, p) in b.iter().enumerate() {
        let list = b_positions.entry((p.graph_ptr, p.de)).or_default();
        if list.len() < MAX_LCS_OCCURRENCES {
            list.push(j);
        }
    }
    // Patience / Hunt-Szymanski LIS over candidate pairs `(i, j)`.
    // For each `i`, iterate `j` in descending order so each `a[i]` can match at most once.
    let mut tails_b: Vec<usize> = Vec::new();
    let mut tails_node: Vec<usize> = Vec::new();
    let mut nodes: Vec<(usize, usize, Option<usize>)> = Vec::new();

    for (i, pa) in a.iter().enumerate() {
        let Some(js) = b_positions.get(&(pa.graph_ptr, pa.de)) else {
            continue;
        };
        for &j in js.iter().rev() {
            let pos = tails_b.partition_point(|&x| x < j);
            let prev = pos.checked_sub(1).map(|p| tails_node[p]);
            let node_id = nodes.len();
            nodes.push((i, j, prev));
            if pos == tails_b.len() {
                tails_b.push(j);
                tails_node.push(node_id);
            } else {
                tails_b[pos] = j;
                tails_node[pos] = node_id;
            }
        }
    }

    let mut out = Vec::with_capacity(tails_node.len());
    let mut cur = tails_node.last().copied();
    while let Some(id) = cur {
        let (i, j, prev) = nodes[id];
        out.push((i, j));
        cur = prev;
    }
    out.reverse();
    out
}

/// Geometry fallback alignment when routes come from distinct `Graph` instances
/// (e.g. comparing routes built on different graph snapshots).
fn match_geometry_fallback(a: &[FlatPiece], b: &[FlatPiece]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut b_cursor = 0usize;
    for (i, pa) in a.iter().enumerate() {
        let mut best: Option<(usize, f64)> = None;
        for (j, pb) in b.iter().enumerate().skip(b_cursor) {
            let d = graph::haversine(pa.midpoint, pb.midpoint);
            if d > 5.0 {
                continue;
            }
            if cost::angle_delta(pa.bearing, pb.bearing).abs() > 35.0 {
                continue;
            }
            if !pa.street.is_empty() && !pb.street.is_empty() && pa.street != pb.street {
                continue;
            }
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some((j, d));
                if d < 0.5 {
                    break;
                }
            }
        }
        if let Some((j, _)) = best {
            out.push((i, j));
            b_cursor = j + 1;
        }
    }
    out
}

/// Convenience helper for comparing two single-leg routes and also returning both summaries.
pub fn compare_with_summaries(
    g: &Graph,
    baseline_m: &Metric,
    baseline: &Route,
    candidate_m: &Metric,
    candidate: &Route,
    crossings: &CrossingIndex,
) -> (RouteSummary, RouteSummary, RouteComparison) {
    let base_leg = SummaryLeg {
        g,
        m: baseline_m,
        crossings,
        route: baseline,
    };
    let cand_leg = SummaryLeg {
        g,
        m: candidate_m,
        crossings,
        route: candidate,
    };
    let base_summary = summarize_legs(std::slice::from_ref(&base_leg));
    let cand_summary = summarize_legs(std::slice::from_ref(&cand_leg));
    let cmp = compare_legs_with_summaries(
        std::slice::from_ref(&base_leg),
        &base_summary,
        None,
        std::slice::from_ref(&cand_leg),
        &cand_summary,
        None,
    );
    (base_summary, cand_summary, cmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::search::Search;
    use crate::test_support::{Network, at};

    fn attach_strings(g: &mut Graph, strings: &[&str]) {
        let mut offsets = Vec::with_capacity(strings.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in strings {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
    }

    /// Builds a diamond network with shared start/end trunk and two parallel
    /// middle corridors:
    /// - South (direct): busy arterial, shorter
    /// - North (safer): quiet residential + protected cycleway through a park, slightly longer
    fn diamond_graph() -> Graph {
        // 0 --(trunk)-- 1 --(busy south)-- 2 --(trunk)-- 3
        //               \--(quiet north)-- 4 --(quiet)-- 2
        // String ids: 0="", 1="Main St", 2="Busy Blvd", 3="Park Greenway", 4="asphalt"
        let nodes = [
            [0, 0],             // 0: start
            [50_000, 0],        // 1: split
            [150_000, 0],       // 2: rejoin
            [200_000, 0],       // 3: end
            [100_000, 120_000], // 4: north detour apex (~2.6x middle distance)
        ];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        {
            let e = net.edge(1, 2);
            e.way.name = 2;
            e.way.road_class = kinds::RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
            e.way.lanes = 4;
            e.way.maxspeed_fwd = 65.0;
            e.way.maxspeed_bwd = 65.0;
            e.way.surface = 4;
        }
        {
            let e = net.edge(2, 3);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        {
            let e = net.edge(1, 4);
            e.way.name = 3;
            e.way.road_class = kinds::RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.way.surface = 4;
            e.area = graph::AREA_PARK;
        }
        {
            let e = net.edge(4, 2);
            e.way.name = 3;
            e.way.road_class = kinds::RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.way.surface = 4;
            e.area = graph::AREA_PARK;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Main St", "Busy Blvd", "Park Greenway", "asphalt"]);
        g
    }

    #[test]
    fn identical_routes_have_zero_deltas_and_no_divergences() {
        let g = diamond_graph();
        let idx = CrossingIndex::new(&g);
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 2, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let r = route::assemble(&g, &m, &found, &src, &dst);

        let cmp = compare_routes_same_metric(&g, &m, &r, &r, &idx);
        assert!(cmp.divergences.is_empty(), "expected no divergences: {cmp:?}");
        assert_eq!(cmp.shared_share, 1.0);
        assert_eq!(cmp.delta, ComparisonDelta::default());
    }

    #[test]
    fn diamond_direct_vs_safer_identifies_shared_trunks_and_one_divergence() {
        let g = diamond_graph();
        let idx = CrossingIndex::new(&g);
        let m_direct = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let m_safer = Metric::new(&g, Params::builtin("safer", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 2, 1.0);

        let found_a = Search::new(&g).route(&g, &m_direct, &src, &dst).unwrap();
        let found_b = Search::new(&g).route(&g, &m_safer, &src, &dst).unwrap();
        let r_a = route::assemble(&g, &m_direct, &found_a, &src, &dst);
        let r_b = route::assemble(&g, &m_safer, &found_b, &src, &dst);

        let (sum_a, sum_b, cmp) = compare_with_summaries(&g, &m_direct, &r_a, &m_safer, &r_b, &idx);

        // Shared trunks (edges 0 and 2) are ~1.1 km out of ~4.0 km candidate.
        assert!(cmp.shared_distance > 800.0, "shared_distance: {}", cmp.shared_distance);
        assert!(cmp.shared_share > 0.2 && cmp.shared_share < 0.7, "shared_share: {}", cmp.shared_share);
        assert_eq!(cmp.divergences.len(), 1, "expected 1 divergence: {:?}", cmp.divergences);

        let div = &cmp.divergences[0];
        assert_eq!(div.baseline_streets, vec!["Busy Blvd"]);
        assert_eq!(div.candidate_streets, vec!["Park Greenway"]);
        assert!(div.busy_meters_delta < -500.0, "safer leaves Busy Blvd: {div:?}");
        assert!(div.unprotected_busy_delta < -500.0, "safer drops unprotected busy: {div:?}");
        assert!(div.park_meters_delta > 500.0, "safer enters park: {div:?}");
        assert!(div.distance_delta > 0.0, "detour is slightly longer: {div:?}");

        // Exact delta reconciliation against candidate.summary - baseline.summary.
        assert_eq!(cmp.delta.distance, tenth(sum_b.distance - sum_a.distance));
        assert_eq!(cmp.delta.duration, tenth(sum_b.duration - sum_a.duration));
        assert_eq!(cmp.delta.busy_meters, tenth(sum_b.traffic.busy.meters - sum_a.traffic.busy.meters));
        assert_eq!(cmp.delta.park_meters, tenth(sum_b.parks.meters - sum_a.parks.meters));
        assert_eq!(
            cmp.delta.unprotected_busy_meters,
            tenth(sum_b.infra.unprotected_busy.meters - sum_a.infra.unprotected_busy.meters)
        );
    }
}
