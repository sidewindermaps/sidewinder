//! Standardized, deterministic route summaries computed as a pure post-pass
//! over any unpacked route (zero search overhead).
//!
//! All values are strictly measured route facts derived from the graph,
//! route pieces, turn instructions, and crossings — never cost-model scores
//! or prose heuristics.

use crate::cost::{self, Metric};
use crate::crossings::{self, Index as CrossingIndex};
use crate::graph::{self, Graph};
use crate::instructions::{self, CONTINUE_ON_STREET, U_TURN_UNKNOWN};
use crate::kinds::{self, SurfaceKind};
use crate::route::{self, Piece, Route};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A turn across busy traffic is lit when a signal is within this many metres
/// of its junction (matching Safer's `crossing_signal_radius`).
pub const TURN_SIGNAL_RADIUS_M: f32 = 25.0;

/// One leg input for summarization or route comparison.
#[derive(Clone, Copy)]
pub struct SummaryLeg<'a> {
    pub g: &'a Graph,
    pub m: &'a Metric<'a>,
    pub crossings: &'a CrossingIndex,
    pub route: &'a Route,
}

/// A distance breakdown entry in metres and share (`0.0..=1.0`) of total distance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareMetric {
    pub meters: f64,
    pub share: f64,
}

/// Measured traffic stress breakdown (mutually exclusive partition summing to total distance).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSummary {
    pub busy: ShareMetric,
    pub moderate: ShareMetric,
    pub quiet: ShareMetric,
}

/// Measured bike infrastructure breakdown (mutually exclusive partition summing to total distance).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfraSummary {
    pub other: ShareMetric,
    pub painted: ShareMetric,
    pub path: ShareMetric,
    pub protected: ShareMetric,
    pub unprotected_busy: ShareMetric,
}

/// Measured crossing counts by traffic level and signalization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossingSummary {
    pub busy_signalized: u32,
    pub busy_unsignalized: u32,
    pub moderate_signalized: u32,
    pub moderate_unsignalized: u32,
    pub signalized: u32,
    pub total: u32,
    pub unsignalized: u32,
}

/// Measured surface breakdown (mutually exclusive partition summing to total distance).
/// Unmapped OSM `surface=*` tags are reported under `unmapped`, never lumped into `unpaved`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceSummary {
    pub paved: ShareMetric,
    pub unmapped: ShareMetric,
    pub unpaved: ShareMetric,
}

/// Standardized measured summary of a route.
///
/// Field ordering follows ASCII camelCase order so direct JSON serialization
/// matches `serde_json::Value` key ordering byte-for-byte.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteSummary {
    pub ascent: f64,
    pub crossings: CrossingSummary,
    pub descent: f64,
    pub distance: f64,
    pub duration: f64,
    pub infra: InfraSummary,
    pub parks: ShareMetric,
    pub surfaces: SurfaceSummary,
    pub traffic: TrafficSummary,
    pub turns: u32,
}

/// A crossing event detected along a route (geometric crossing or turn across busy traffic),
/// carrying both signalization and crossed-street traffic level.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteCrossing {
    pub index: usize,
    pub coord: [f64; 2],
    pub street: String,
    pub light: bool,
    pub stop: Option<&'static str>,
    pub kind: &'static str,
    pub level: u8,
    pub facts: crossings::Facts,
}

#[inline]
pub(crate) fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
}

#[inline]
pub(crate) fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0 + 0.0
}

#[inline]
pub(crate) fn share_of(meters: f64, total: f64) -> f64 {
    if total > 0.0 { round4((meters / total).clamp(0.0, 1.0)) } else { 0.0 }
}

/// Largest-remainder rounding in decimetres (0.1 m) so mutually exclusive bucket
/// totals sum exactly to `total_dm / 10.0` while keeping zero buckets at `0.0`.
pub(crate) fn partition_tenths<const N: usize>(raw: [f64; N], total_dm: i64) -> [f64; N] {
    if total_dm <= 0 {
        return [0.0; N];
    }
    let mut floors = [0i64; N];
    let mut rems = [0.0f64; N];
    let mut sum_floor = 0i64;
    for i in 0..N {
        let scaled = raw[i].max(0.0) * 10.0;
        let f = scaled.floor() as i64;
        floors[i] = f;
        rems[i] = scaled - f as f64;
        sum_floor += f;
    }
    let diff = total_dm - sum_floor;
    if diff > 0 {
        let mut order: Vec<usize> = (0..N).filter(|&i| raw[i] > 0.0).collect();
        order.sort_by(|&a, &b| rems[b].total_cmp(&rems[a]).then(raw[b].total_cmp(&raw[a])).then(a.cmp(&b)));
        if !order.is_empty() {
            for k in 0..diff as usize {
                floors[order[k % order.len()]] += 1;
            }
        }
    } else if diff < 0 {
        let mut order: Vec<usize> = (0..N).filter(|&i| floors[i] > 0).collect();
        order.sort_by(|&a, &b| rems[a].total_cmp(&rems[b]).then(floors[b].cmp(&floors[a])).then(a.cmp(&b)));
        let mut rem = (-diff) as usize;
        for i in order {
            if rem == 0 {
                break;
            }
            if floors[i] > 0 {
                floors[i] -= 1;
                rem -= 1;
            }
        }
    }
    std::array::from_fn(|i| floors[i] as f64 / 10.0 + 0.0)
}

/// A stretch's traffic level in the answer. On foot, a sidewalk or path
/// beside a busy street (`AREA_BUSY`) is as busy as the street; crosswalks keep
/// their own. Bikes read the way's own level.
#[inline]
pub fn traffic_level(g: &Graph, m: &Metric, de: u32) -> u8 {
    let w = g.way_of(de);
    traffic_level_of(g, m, &w, de)
}

#[inline]
pub fn traffic_level_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> u8 {
    let beside =
        m.p.foot && (w.rc().is_path() || w.has2(graph::W2_SIDEWALK)) && !w.has2(graph::W2_CROSSING) && g.area((de >> 1) as usize) & graph::AREA_BUSY != 0;
    if beside { kinds::BUSY.max(w.level) } else { w.level }
}

/// Classify a piece's infrastructure category:
/// 0 = protected, 1 = path, 2 = painted, 3 = unprotected_busy, 4 = other.
///
/// - On `car` routes, bike infrastructure does not apply and highways are not
///   unprotected bike exposure: every stretch reports under `other` (`4`).
/// - On `walk` routes, pedestrians are not credited with bike-only lanes
///   (`protected`/`painted`), and dedicated sidewalks or off-street paths are
///   never classified as `unprotectedBusy`.
#[inline]
pub(crate) fn infra_bucket(m: &Metric, w: &graph::WayInfo, de: u32, level: u8) -> usize {
    if m.is_car() {
        return 4;
    }
    let inf = w.infra_for(de & 1 == 1);
    if m.p.foot {
        if w.rc().is_path() || inf == kinds::INFRA_PATH {
            return 1;
        }
        if w.has2(graph::W2_SIDEWALK) {
            return 4;
        }
        return if level == kinds::BUSY { 3 } else { 4 };
    }
    match inf {
        kinds::INFRA_PROTECTED => 0,
        kinds::INFRA_PATH => 1,
        kinds::INFRA_PAINT => 2,
        _ if level == kinds::BUSY => 3,
        _ => 4,
    }
}

/// Classify a piece's surface into `Paved`, `Unpaved`, or `Unmapped`.
#[inline]
pub(crate) fn surface_kind_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> SurfaceKind {
    let surface_id = if !m.is_car() && !m.p.foot {
        let way = g.edge_way((de >> 1) as usize);
        g.facility_of(way, w.infra, de)
            .filter(|f| f.surface != 0 && !g.name(f.surface).is_empty())
            .map_or(w.surface, |f| f.surface)
    } else {
        w.surface
    };
    kinds::classify_surface(g.name(surface_id))
}

/// Metres of `piece` inside parks, from the graph's area flags (`AREA_PARK`).
#[inline]
pub(crate) fn park_meters_of_piece(g: &Graph, piece: &Piece) -> f64 {
    if piece.len > 0.0 && g.area((piece.de >> 1) as usize) & graph::AREA_PARK != 0 {
        piece.len
    } else {
        0.0
    }
}

/// Turns across busy traffic along a route (same junction rules as `/v1/route`).
pub fn left_crossings(g: &Graph, r: &Route, index: &CrossingIndex) -> Vec<RouteCrossing> {
    let mut out = Vec::new();
    let mut near: Option<Arc<Vec<u32>>> = None;
    for k in 1..r.pieces.len() {
        let (a, b) = (r.pieces[k - 1].de, r.pieces[k].de);
        let v = g.head(a);
        let lv_in = g.way_of(a).level;
        let lv_out = g.way_of(b).level;
        let delta = cost::angle_delta(g.bearing_in(a), g.bearing_out(b));
        let left_hand = g.way_of(a).has3(graph::W3_LEFT_HAND);
        let mut crossed: Option<(&str, &'static str, u32)> = None;
        if delta.abs() > 30.0 && cost::across_traffic(delta, left_hand) && (lv_in == kinds::BUSY || lv_out == kinds::BUSY) {
            let busy = if lv_out == kinds::BUSY { b } else { a };
            crossed = Some((g.name(g.way_of(busy).name), if left_hand { "right" } else { "left" }, busy));
        }
        if let Some((street, kind, busy)) = crossed {
            let near = near.get_or_insert_with(|| cost::nearby_signals(g, TURN_SIGNAL_RADIUS_M));
            let lit = g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
                || near.get(v as usize / 32).is_some_and(|bits| bits & (1 << (v % 32)) != 0)
                || (r.pieces[k - 1].len > 0.0 && g.way_of(a).has2(graph::W2_CROSSING_SIGNALS))
                || (r.pieces[k].len > 0.0 && g.way_of(b).has2(graph::W2_CROSSING_SIGNALS));
            out.push(RouteCrossing {
                index: r.piece_first[k],
                coord: g.coord(v),
                street: street.to_string(),
                light: lit,
                stop: if lit { None } else { index.stop_at(g, v) },
                kind,
                level: kinds::BUSY,
                facts: crossings::way_facts(g, busy),
            });
        }
    }
    out
}

/// Computes geometric and turn-across-traffic crossings for a sequence of legs,
/// indexed into the legs' raw joined coordinates.
pub fn route_crossings_legs(legs: &[SummaryLeg<'_>]) -> Vec<RouteCrossing> {
    if legs.is_empty() || legs[0].m.is_car() {
        return Vec::new();
    }
    let mut line: Vec<[f64; 2]> = Vec::new();
    let mut last_raw: Option<[f64; 2]> = None;
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(legs.len());
    let mut signal_spans: Vec<Vec<(f64, f64)>> = Vec::with_capacity(legs.len());
    let mut out = Vec::new();

    for leg in legs {
        let (g, r) = (leg.g, leg.route);
        let same_point = last_raw.zip(r.coords.first()).is_some_and(|(a, &b)| a == b);
        let skip = usize::from(same_point);
        let offset = line.len().saturating_sub(skip);
        line.extend(r.coords.iter().skip(skip).map(|c| [(c[0] * 1e5).round() / 1e5, (c[1] * 1e5).round() / 1e5]));
        if let Some(&last) = r.coords.last() {
            last_raw = Some(last);
        }

        let mut leg_sigs = Vec::new();
        let mut cur: Option<(usize, usize)> = None;
        for (i, piece) in r.pieces.iter().enumerate() {
            let a = r.piece_first[i];
            let b = a + piece.pts.len().saturating_sub(1);
            let sig = piece.len > 0.0 && g.way_has2_of(piece.de, graph::W2_CROSSING_SIGNALS);
            if sig {
                match cur {
                    Some((_, ref mut end)) if *end == a => *end = b,
                    Some((sa, sb)) => {
                        if sa < sb {
                            leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
                        }
                        cur = Some((a, b));
                    }
                    None => cur = Some((a, b)),
                }
            } else if let Some((sa, sb)) = cur.take()
                && sa < sb
            {
                leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
            }
        }
        if let Some((sa, sb)) = cur
            && sa < sb
        {
            leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
        }
        signal_spans.push(leg_sigs);

        out.extend(left_crossings(g, r, leg.crossings).into_iter().map(|mut c| {
            c.index += offset;
            c
        }));
        spans.push((offset, line.len().saturating_sub(1)));
    }

    let mut k = 0;
    while k < legs.len() {
        let mut end = k;
        while end + 1 < legs.len() && std::ptr::eq(legs[end + 1].g, legs[k].g) {
            end += 1;
        }
        let (a, b) = (spans[k].0, spans[end].1);
        if b < line.len() && a <= b {
            let signals: Vec<(f64, f64)> = signal_spans[k..=end].iter().flatten().map(|&(s, e)| (s - a as f64, e - a as f64)).collect();
            out.extend(
                legs[k]
                    .crossings
                    .crossings_on(legs[k].g, &line[a..=b], &signals)
                    .into_iter()
                    .map(|c| RouteCrossing {
                        index: c.index + a,
                        coord: c.coord,
                        street: c.street,
                        light: c.light,
                        stop: c.stop,
                        kind: "cross",
                        level: c.level,
                        facts: c.facts,
                    }),
            );
        }
        k = end + 1;
    }
    out.sort_by_key(|c| c.index);
    out
}

/// Builds a `CrossingSummary` from `(light, traffic_level)` pairs.
pub fn crossing_summary_from(items: impl IntoIterator<Item = (bool, u8)>) -> CrossingSummary {
    let mut s = CrossingSummary::default();
    for (light, level) in items {
        if level == kinds::MODERATE {
            if light {
                s.moderate_signalized += 1;
            } else {
                s.moderate_unsignalized += 1;
            }
        } else if light {
            s.busy_signalized += 1;
        } else {
            s.busy_unsignalized += 1;
        }
    }
    s.signalized = s.busy_signalized + s.moderate_signalized;
    s.unsignalized = s.busy_unsignalized + s.moderate_unsignalized;
    s.total = s.signalized + s.unsignalized;
    s
}

/// Counts significant turns across legs using the same instruction rules as `/v1/route`.
pub fn turn_count_legs(legs: &[SummaryLeg<'_>]) -> u32 {
    let mut turns = 0u32;
    for (li, leg) in legs.iter().enumerate() {
        let mut ins = instructions::instructions(leg.g, leg.m, leg.route);
        let back = li > 0
            && std::ptr::eq(legs[li - 1].g, leg.g)
            && route::told_ends(legs[li - 1].route)
                .zip(route::told_ends(leg.route))
                .is_some_and(|((_, p), (q, _))| p.de ^ 1 == q.de);
        if back && !ins.is_empty() && ins[0].sign == CONTINUE_ON_STREET {
            ins[0].sign = U_TURN_UNKNOWN;
        }
        for step in &ins {
            if step.sign == instructions::FINISH && li + 1 < legs.len() {
                continue;
            }
            if instructions::is_turn(step.sign) {
                turns += 1;
            }
        }
    }
    turns
}

/// Summarize a single-leg route on `g` under metric `m`.
pub fn summarize_route(g: &Graph, m: &Metric, route: &Route, crossings: &CrossingIndex) -> RouteSummary {
    let leg = SummaryLeg { g, m, crossings, route };
    summarize_legs(std::slice::from_ref(&leg))
}

/// Summarize one or more route legs.
pub fn summarize_legs(legs: &[SummaryLeg<'_>]) -> RouteSummary {
    summarize_legs_with_overrides(legs, 0.0, 0.0, None, None)
}

/// Summarize one or more route legs, optionally reusing precomputed turn counts
/// and crossing summaries (and accounting for any cross-map snap gap).
pub fn summarize_legs_with_overrides(
    legs: &[SummaryLeg<'_>],
    gap_meters: f64,
    gap_seconds: f64,
    turns_override: Option<u32>,
    crossings_override: Option<CrossingSummary>,
) -> RouteSummary {
    let mut raw_distance = gap_meters.max(0.0);
    let mut raw_duration = gap_seconds.max(0.0);
    let mut raw_ascent = 0.0f64;
    let mut raw_descent = 0.0f64;
    // Cross-map snap gaps (<=50 m walking connector) count as quiet/other/unmapped
    // so partition sums match total distance even across regional seams.
    let mut traffic_raw = [gap_meters.max(0.0), 0.0, 0.0]; // quiet, moderate, busy
    let mut infra_raw = [0.0, 0.0, 0.0, 0.0, gap_meters.max(0.0)]; // protected, path, painted, unprotected_busy, other
    let mut surface_raw = [0.0, 0.0, gap_meters.max(0.0)]; // paved, unpaved, unmapped
    let mut park_raw = 0.0f64;

    for leg in legs {
        let (g, m, r) = (leg.g, leg.m, leg.route);
        raw_duration += r.time;
        raw_ascent += r.ascent;
        raw_descent += r.descent;
        for piece in &r.pieces {
            let len = piece.len.max(0.0);
            if len == 0.0 {
                continue;
            }
            raw_distance += len;
            let w = g.way_of(piece.de);
            let lv = traffic_level_of(g, m, &w, piece.de);
            match lv {
                kinds::BUSY => traffic_raw[2] += len,
                kinds::MODERATE => traffic_raw[1] += len,
                _ => traffic_raw[0] += len,
            }
            infra_raw[infra_bucket(m, &w, piece.de, lv)] += len;
            match surface_kind_of(g, m, &w, piece.de) {
                SurfaceKind::Paved => surface_raw[0] += len,
                SurfaceKind::Unpaved => surface_raw[1] += len,
                SurfaceKind::Unmapped => surface_raw[2] += len,
            }
            park_raw += park_meters_of_piece(g, piece);
        }
    }

    let total_dm = (raw_distance * 10.0).round() as i64;
    let distance = total_dm as f64 / 10.0 + 0.0;
    let duration = tenth(raw_duration);
    let ascent = tenth(raw_ascent);
    let descent = tenth(raw_descent);

    let [quiet_m, moderate_m, busy_m] = partition_tenths(traffic_raw, total_dm);
    let [protected_m, path_m, painted_m, unprotected_busy_m, other_m] = partition_tenths(infra_raw, total_dm);
    let [paved_m, unpaved_m, unmapped_m] = partition_tenths(surface_raw, total_dm);
    let parks_m = tenth(park_raw.min(raw_distance)).min(distance);

    let metric = |meters: f64| ShareMetric {
        meters,
        share: share_of(meters, distance),
    };

    let turns = turns_override.unwrap_or_else(|| turn_count_legs(legs));
    let crossings = crossings_override.unwrap_or_else(|| {
        let found = route_crossings_legs(legs);
        crossing_summary_from(found.into_iter().map(|c| (c.light, c.level)))
    });

    RouteSummary {
        ascent,
        crossings,
        descent,
        distance,
        duration,
        infra: InfraSummary {
            other: metric(other_m),
            painted: metric(painted_m),
            path: metric(path_m),
            protected: metric(protected_m),
            unprotected_busy: metric(unprotected_busy_m),
        },
        parks: metric(parks_m),
        surfaces: SurfaceSummary {
            paved: metric(paved_m),
            unmapped: metric(unmapped_m),
            unpaved: metric(unpaved_m),
        },
        traffic: TrafficSummary {
            busy: metric(busy_m),
            moderate: metric(moderate_m),
            quiet: metric(quiet_m),
        },
        turns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::search::Search;
    use crate::test_support::{Network, at};

    #[test]
    fn surface_classification_keeps_unmapped_distinct_from_unpaved() {
        assert_eq!(kinds::classify_surface(""), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("   "), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("unknown"), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("yes"), SurfaceKind::Unmapped);

        for s in [
            "paved",
            "asphalt",
            "Asphalt",
            "ASPHALT",
            "concrete",
            "Concrete:Plates",
            "chipseal",
            "paving_stones",
            "cobblestone",
            "wood",
        ] {
            assert_eq!(kinds::classify_surface(s), SurfaceKind::Paved, "{s}");
        }
        for s in [
            "unpaved",
            "UNPAVED",
            "gravel",
            "Gravel",
            "Fine_Gravel",
            "compacted",
            "dirt",
            "ground",
            "sand",
            "grass",
        ] {
            assert_eq!(kinds::classify_surface(s), SurfaceKind::Unpaved, "{s}");
        }
    }

    #[test]
    fn car_and_walk_sidewalk_infra_classification_never_misreports_unprotected_busy() {
        // Walk along a dedicated sidewalk beside a busy road (`AREA_BUSY` + `W2_SIDEWALK`):
        // traffic reports `busy` (beside busy street), but infra does NOT report `unprotectedBusy`.
        let nodes = [[0, 0], [50_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.road_class = kinds::RoadClass::Footway as u8;
            e.way.flags = graph::W_FOOT;
            e.way.flags2 = graph::W2_SIDEWALK;
            e.way.level = kinds::QUIET;
            e.area = graph::AREA_BUSY;
        }
        let g = net.build();
        let idx = CrossingIndex::new(&g);
        let m_walk = Metric::new(&g, Params::builtin("walk-chill", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 0, 1.0);
        let found = Search::new(&g).route(&g, &m_walk, &src, &dst).unwrap();
        let r = route::assemble(&g, &m_walk, &found, &src, &dst);
        let s = summarize_route(&g, &m_walk, &r, &idx);
        assert!(s.traffic.busy.meters > 400.0, "sidewalk beside busy street reports busy traffic: {s:?}");
        assert_eq!(s.infra.unprotected_busy.meters, 0.0, "dedicated sidewalk must not be unprotectedBusy: {s:?}");
        assert!(s.infra.path.meters > 400.0, "footway sidewalk reports under path: {s:?}");
    }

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

    #[test]
    fn summary_invariants_hold_on_synthetic_route() {
        // Nodes 0..=4 form the main route; nodes 5, 6 are side-street stubs at junctions 2 and 3
        // so GraphHopper instruction rules emit real turns at both 90-degree corners.
        let nodes = [
            [0, 0],
            [50_000, 0],
            [100_000, 0],
            [100_000, 50_000],
            [150_000, 50_000],
            [150_000, 0],
            [100_000, 100_000],
        ];
        let mut net = Network::new(&nodes);
        // String ids: 0="", 1="asphalt", 2="gravel", 3="paved", 4="Oak St", 5="Grand Ave", 6="Park Trail", 7="Greenway"
        // Edge 0: quiet residential, unmapped surface ("").
        {
            let e = net.edge(0, 1);
            e.way.name = 4;
            e.way.level = kinds::QUIET;
            e.way.road_class = kinds::RoadClass::Residential as u8;
            e.way.surface = 0;
        }
        // Edge 1: busy primary with protected bike lane, asphalt surface.
        {
            let e = net.edge(1, 2);
            e.way.name = 5;
            e.way.level = kinds::BUSY;
            e.way.road_class = kinds::RoadClass::Primary as u8;
            e.way.infra = kinds::INFRA_PROTECTED;
            e.way.surface = 1;
        }
        // Edge 2: busy secondary, no bike infra, gravel surface, inside park.
        {
            let e = net.edge(2, 3);
            e.way.name = 6;
            e.way.level = kinds::BUSY;
            e.way.road_class = kinds::RoadClass::Secondary as u8;
            e.way.infra = kinds::INFRA_NONE;
            e.way.surface = 2;
            e.area = graph::AREA_PARK;
        }
        // Edge 3: quiet cycleway path, paved surface, inside park.
        {
            let e = net.edge(3, 4);
            e.way.name = 7;
            e.way.level = kinds::QUIET;
            e.way.road_class = kinds::RoadClass::Cycleway as u8;
            e.way.infra = kinds::INFRA_PATH;
            e.way.surface = 3;
            e.area = graph::AREA_PARK;
        }
        // Side-street stubs at nodes 2 and 3.
        net.edge(2, 5).way.name = 5;
        net.edge(3, 6).way.name = 6;
        let mut g = net.build();
        attach_strings(&mut g, &["", "asphalt", "gravel", "paved", "Oak St", "Grand Ave", "Park Trail", "Greenway"]);

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 3, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let route = route::assemble(&g, &m, &found, &src, &dst);
        let idx = CrossingIndex::new(&g);
        let s = summarize_route(&g, &m, &route, &idx);

        // Partition sums equal total distance exactly.
        let traffic_sum = s.traffic.quiet.meters + s.traffic.moderate.meters + s.traffic.busy.meters;
        assert!((traffic_sum - s.distance).abs() < 1e-9, "traffic {traffic_sum} != {}", s.distance);
        let infra_sum = s.infra.protected.meters + s.infra.path.meters + s.infra.painted.meters + s.infra.unprotected_busy.meters + s.infra.other.meters;
        assert!((infra_sum - s.distance).abs() < 1e-9, "infra {infra_sum} != {}", s.distance);
        let surf_sum = s.surfaces.paved.meters + s.surfaces.unpaved.meters + s.surfaces.unmapped.meters;
        assert!((surf_sum - s.distance).abs() < 1e-9, "surfaces {surf_sum} != {}", s.distance);

        // Unmapped stays unmapped, gravel stays unpaved, asphalt+paved stay paved.
        assert!(s.surfaces.unmapped.meters > 400.0, "unmapped: {:?}", s.surfaces);
        assert!(s.surfaces.unpaved.meters > 400.0, "unpaved: {:?}", s.surfaces);
        assert!(s.surfaces.paved.meters > 800.0, "paved: {:?}", s.surfaces);

        // Protected, path, unprotected_busy, and other all populated cleanly.
        assert!(s.infra.protected.meters > 400.0);
        assert!(s.infra.path.meters > 400.0);
        assert!(s.infra.unprotected_busy.meters > 400.0);
        assert!(s.infra.other.meters > 400.0);

        // Parks cover edges 2 and 3.
        assert!(s.parks.meters > 800.0 && s.parks.share > 0.4 && s.parks.share < 0.6);
        // Two 90-degree turns (at node 2 and node 3).
        assert_eq!(s.turns, 2);
        // Crossing summary invariants.
        assert_eq!(s.crossings.signalized, s.crossings.busy_signalized + s.crossings.moderate_signalized);
        assert_eq!(s.crossings.unsignalized, s.crossings.busy_unsignalized + s.crossings.moderate_unsignalized);
        assert_eq!(s.crossings.total, s.crossings.signalized + s.crossings.unsignalized);
    }
}
