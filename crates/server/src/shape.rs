//! A route's answer: its legs joined into one line, simplified within
//! 1 m tolerance, with the steps, street classes, bike
//! infrastructure, crossings and liberties told along it. `/v1/route` and
//! every endpoint that answers with a route shape theirs here.

use crate::cues::{Corner, Cues};
use crate::{CrossingIndex, parks, ramps};
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::cues as turn_cues;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::instructions::{self, CONTINUE_ON_STREET, FINISH, U_TURN_UNKNOWN};
use sidewinder_core::kinds;
use sidewinder_core::route::{self, Route};
use std::collections::HashMap;
use std::sync::Arc;

/// Alleycat's liberties shorter than this aren't listed (a client's route facts skip them too).
const LIBERTY_MIN_M: f64 = 25.0;

/// Ramer-Douglas-Peucker simplification tolerance for route geometry, metres.
const SIMPLIFY_M: f64 = 1.0;

/// One answer's leg: the map it was routed on, the model, and the route.
pub struct Leg<'a> {
    pub g: &'a Graph,
    pub m: &'a Metric<'a>,
    pub crossings: &'a CrossingIndex,
    pub route: &'a Route,
}

const LEVELS: [&str; 3] = ["quiet", "moderate", "busy"];

/// The value covering most of the distance between coordinate indices a and b.
fn dominant<T: PartialEq + Clone>(spans: &[(usize, usize, T)], cum: &[f64], a: usize, b: usize) -> Option<T> {
    let mut totals: Vec<(T, f64)> = Vec::new();
    for (s, e, v) in spans {
        let (lo, hi) = ((*s).max(a), (*e).min(b));
        if hi > lo {
            let d = cum[hi] - cum[lo];
            match totals.iter_mut().find(|t| t.0 == *v) {
                Some(t) => t.1 += d,
                None => totals.push((v.clone(), d)),
            }
        } else if a == b && *s <= a && a <= *e {
            return Some(v.clone());
        }
    }
    totals.into_iter().max_by(|x, y| x.1.total_cmp(&y.1)).map(|t| t.0)
}

pub(crate) struct Crossing {
    /// Index into the leg's coords.
    pub(crate) index: usize,
    pub(crate) coord: [f64; 2],
    pub(crate) street: String,
    pub(crate) light: bool,
    /// Unlit, but the busy street's traffic stops (#37): "all" or "approach".
    pub(crate) stop: Option<&'static str>,
    /// "cross": a geometric crossing; "left": a left turn onto or off a busy
    /// street, across its traffic; "right": the same where traffic drives on the left.
    pub(crate) kind: &'static str,
    /// The crossed street's class, lanes and speed (#150).
    pub(crate) facts: sidewinder_core::crossings::Facts,
    pub(crate) ramp: Option<sidewinder_core::crossings::Ramp>,
    pub(crate) ramp_junction: bool,
}

/// A turn across busy traffic is lit when a signal is within this many metres
/// of its junction: what Calm prices as lit (its `crossing_signal_radius`), so
/// a rider is told what the route was chosen for.
const TURN_SIGNAL_RADIUS_M: f32 = 25.0;

/// Turns across busy traffic keep the routing junction rules.
fn left_crossings(g: &Graph, r: &Route, index: &CrossingIndex) -> Vec<Crossing> {
    let mut out = Vec::new();
    let mut near: Option<Arc<Vec<u32>>> = None;
    for k in 1..r.pieces.len() {
        let (a, b) = (r.pieces[k - 1].de, r.pieces[k].de);
        let v = g.head(a);
        let lv_in = g.way_of(a).level;
        let lv_out = g.way_of(b).level;
        let delta = sidewinder_core::cost::angle_delta(g.bearing_in(a), g.bearing_out(b));
        let left_hand = g.way_of(a).has3(graph::W3_LEFT_HAND);
        let mut crossed: Option<(&str, &'static str, u32)> = None;
        if delta.abs() > 30.0 && sidewinder_core::cost::across_traffic(delta, left_hand) && (lv_in == kinds::BUSY || lv_out == kinds::BUSY) {
            // A turn onto or off a busy street across its traffic.
            let busy = if lv_out == kinds::BUSY { b } else { a };
            crossed = Some((g.name(g.way_of(busy).name), if left_hand { "right" } else { "left" }, busy));
        }
        if let Some((street, kind, busy)) = crossed {
            let near = near.get_or_insert_with(|| sidewinder_core::cost::nearby_signals(g, TURN_SIGNAL_RADIUS_M));
            let lit = g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
                || near.get(v as usize / 32).is_some_and(|bits| bits & (1 << (v % 32)) != 0)
                || (r.pieces[k - 1].len > 0.0 && g.way_of(a).has2(graph::W2_CROSSING_SIGNALS))
                || (r.pieces[k].len > 0.0 && g.way_of(b).has2(graph::W2_CROSSING_SIGNALS));
            out.push(Crossing {
                index: r.piece_first[k],
                coord: g.coord(v),
                street: street.to_string(),
                light: lit,
                stop: if lit { None } else { index.stop_at(g, v) },
                kind,
                facts: sidewinder_core::crossings::way_facts(g, busy),
                ramp: None,
                ramp_junction: false,
            });
        }
    }
    out
}

/// An answer's object from its fields.
fn object<const N: usize>(fields: [(&str, Value); N]) -> serde_json::Map<String, Value> {
    fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub(crate) fn round5(x: f64) -> f64 {
    (x * 1e5).round() / 1e5
}

/// Points with no elevation (the map's tiles have a hole there) take one
/// from the nearest that have one, along the line: in between, in proportion
/// to distance; before the first or after the last, the same height. So a
/// line never drops to sea level and back for a hole, which a rider would
/// read as a climb; ascent and descent already pass over holes. A line with
/// no elevation anywhere is left as it is.
fn fill_elevation_holes(pts: &mut [[f64; 3]]) {
    let known: Vec<usize> = (0..pts.len()).filter(|&i| pts[i][2].is_finite()).collect();
    let (Some(&first), Some(&last)) = (known.first(), known.last()) else {
        return;
    };
    for i in 0..first {
        pts[i][2] = pts[first][2];
    }
    for i in last + 1..pts.len() {
        pts[i][2] = pts[last][2];
    }
    for w in known.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b == a + 1 {
            continue;
        }
        let along: Vec<f64> = (a..b)
            .scan(0.0, |d, i| {
                *d += graph::haversine([pts[i][0], pts[i][1]], [pts[i + 1][0], pts[i + 1][1]]);
                Some(*d)
            })
            .collect();
        let total = along[along.len() - 1];
        let (za, zb) = (pts[a][2], pts[b][2]);
        for i in a + 1..b {
            let t = if total > 0.0 { along[i - a - 1] / total } else { 0.5 };
            pts[i][2] = za + (zb - za) * t;
        }
    }
}

/// Ramer-Douglas-Peucker simplification: between each pair of
/// points that must stay, the fewest points that keep the line within `tol`
/// metres of where it was. Marks the points kept.
fn simplify(pts: &[[f64; 3]], keep: &mut [bool], tol: f64) {
    let anchors: Vec<usize> = (0..pts.len()).filter(|&i| keep[i]).collect();
    let mut stack: Vec<(usize, usize)> = anchors.windows(2).map(|w| (w[0], w[1])).collect();
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let kx = pts[a][1].to_radians().cos() * 111_320.0;
        let ky = 110_540.0;
        let xy = |p: &[f64; 3]| (sidewinder_core::geo::longitude_delta(pts[a][0], p[0]) * kx, (p[1] - pts[a][1]) * ky);
        let (bx, by) = xy(&pts[b]);
        let l2 = bx * bx + by * by;
        let (mut far, mut far_d) = (a, 0.0);
        for (i, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let (px, py) = xy(p);
            let t = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
            let d = (px - t * bx).hypot(py - t * by);
            if d > far_d {
                (far, far_d) = (i, d);
            }
        }
        if far_d > tol {
            keep[far] = true;
            stack.push((a, far));
            stack.push((far, b));
        }
    }
}

struct Step {
    distance: f64,
    time: f64,
    street: String,
    road_class: String,
    traffic: String,
    sign: i32,
    text: String,
    from: usize,
    to: usize,
    /// For a crosswalk: the street it crosses (a client's `crosses`).
    crosses: Option<String>,
    car: Option<instructions::CarStep>,
    /// With `cues.ordinal`: which opening the turn is on its side, and the
    /// name of the street it's counted from, if any.
    ordinal: Option<(turn_cues::Ordinal, String)>,
}

/// A client's paths: steps on these get a street when they're a sidewalk.
const PATH_CLASSES: [&str; 5] = ["footway", "path", "cycleway", "pedestrian", "track"];
/// A client's sidewalks.py: a crosswalk is shorter than this...
const CROSSWALK_M: f64 = 60.0;
/// ...unless it's this much beside a street and longer than a crossing.
const SURELY_BESIDE: f64 = 0.9;
const CROSSING_M: f64 = 40.0;
/// A path beside a street for this much of its length is that street's.
const SIDEWALK_SHARE: f64 = 0.6;

/// An unnamed path step's street, or the street it crosses, by a client's
/// sidewalks.py rules, from the stretches under it (Graph::path_name).
fn path_street(g: &Graph, r: &Route, from: usize, to: usize, length: f64) -> (u32, u32) {
    let Some((first, last)) = route::told_ends(r) else {
        return (0, 0);
    };
    let head = usize::from(!std::ptr::eq(first, &r.pieces[0]));
    let tail = usize::from(!std::ptr::eq(last, &r.pieces[r.pieces.len() - 1]));
    let mut by_name: HashMap<u32, f64> = HashMap::new();
    let mut crosses = 0;
    for k in head..r.pieces.len() - tail {
        let p = &r.pieces[k];
        let (a, b) = (r.piece_first[k], r.piece_first[k] + p.pts.len().saturating_sub(1));
        if b <= from || a >= to {
            continue;
        }
        let e = p.de >> 1;
        if let Some(pn) = g.path_name(e) {
            let share = (p.len / f64::from(g.edge_len(e as usize)).max(1e-9)).min(1.0);
            if pn.beside != 0 {
                *by_name.entry(pn.beside).or_default() += f64::from(pn.beside_dm) / 10.0 * share;
            }
            if crosses == 0 {
                crosses = pn.crosses;
            }
        }
    }
    let (name, metres) = by_name.into_iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap_or((0, 0.0));
    let share = if length > 0.0 { metres / length } else { 0.0 };
    if crosses != 0 && length < CROSSWALK_M && !(share >= SURELY_BESIDE && length >= CROSSING_M) {
        (0, crosses)
    } else if name != 0 && share >= SIDEWALK_SHARE {
        (name, 0)
    } else {
        (0, 0)
    }
}

/// A stretch's traffic level in the answer. On foot, a sidewalk or path
/// beside a busy street (the map's busy area: within 13 m of its line for
/// half its length) is as busy as the street; crosswalks keep their own,
/// as crossings are said separately. A bike on a sidepath really is off the
/// road, so bikes read the way's own level.
pub(crate) fn traffic_level(g: &Graph, m: &Metric, de: u32) -> u8 {
    let w = g.way_of(de);
    let beside =
        m.p.foot && (w.rc().is_path() || w.has2(graph::W2_SIDEWALK)) && !w.has2(graph::W2_CROSSING) && g.area((de >> 1) as usize) & graph::AREA_BUSY != 0;
    if beside { kinds::BUSY.max(w.level) } else { w.level }
}

/// A stretch's road class in the answer; a ferry says so (it has no highway tag).
fn class_name(w: &graph::WayInfo) -> &'static str {
    if w.has(graph::W_FERRY) { "ferry" } else { w.rc().name() }
}

/// The legs of a trip, joined into one answer in the route response shape,
/// simplified within 1 m tolerance. Every index in the answer counts points on
/// the simplified line.
pub fn shape(g: &Graph, m: &Metric, legs: &[Route], crossings: &CrossingIndex) -> Value {
    shape_cued(g, m, legs, crossings, Cues::NONE).0
}

/// A one-leg route's answer with its turn steps' `cues`, as `/v1/route`
/// gives it, its landmarks read from `places` (none without): for tools
/// and benches.
pub fn shape_with_cues(
    g: &Graph,
    m: &Metric,
    route: &Route,
    crossings: &CrossingIndex,
    cues: Cues,
    places: Option<&dyn crate::place_source::PlaceSource>,
) -> Value {
    let (mut out, corners) = shape_cued(g, m, std::slice::from_ref(route), crossings, cues);
    if cues.landmark
        && let Some(source) = places
    {
        crate::cues::landmarks(source, &mut out, &corners).answer(&mut out);
    }
    out
}

/// As `shape`, with the turn steps' `cues`, and the corners a landmark can
/// be picked for (`App::landmarks`).
pub(crate) fn shape_cued(g: &Graph, m: &Metric, legs: &[Route], crossings: &CrossingIndex, cues: Cues) -> (Value, Vec<Corner>) {
    let legs: Vec<Leg> = legs.iter().map(|route| Leg { g, m, crossings, route }).collect();
    let (out, _, corners) = shape_legs_cued(&m.p, &legs, false, false, cues, |_, _| {});
    (out, corners)
}

/// The answer for a trip's legs under the parameters `p`, each leg routed on
/// its own map (one map, for almost every trip).
pub fn shape_legs(p: &Params, legs: &[Leg]) -> Value {
    shape_legs_kept(p, legs, false, false, |_, _| {}).0
}

/// As `shape_legs`, with the point of the legs' joined line each answer
/// coordinate is (the legs' points in order, a shared stop once). `add`
/// adds to the answer before park names insert their points, given the same
/// points, so its indexes into `coords` are moved with every other's.
pub(crate) fn shape_legs_kept(p: &Params, legs: &[Leg], ramp_crossings: bool, park_names: bool, add: impl FnOnce(&mut Value, &[usize])) -> (Value, Vec<usize>) {
    let (out, kept, _) = shape_legs_cued(p, legs, ramp_crossings, park_names, Cues::NONE, add);
    (out, kept)
}

/// As `shape_legs_kept`, with the turn steps' `cues`: an `ordinal` where
/// one is sure (and the words for it where the street has no name), and,
/// with `cues.landmark`, the corners a landmark can be picked for.
pub(crate) fn shape_legs_cued(
    p: &Params,
    legs: &[Leg],
    ramp_crossings: bool,
    park_names: bool,
    cues: Cues,
    add: impl FnOnce(&mut Value, &[usize]),
) -> (Value, Vec<usize>, Vec<Corner>) {
    let mut corners: Vec<Corner> = Vec::new();
    let mut pts: Vec<[f64; 3]> = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut instruction_points = Vec::new();
    let mut classes: Vec<(usize, usize, (String, String, String))> = Vec::new();
    let mut infra: Vec<(usize, usize, &str, String)> = Vec::new();
    let mut cross: Vec<Crossing> = Vec::new();
    // Per-leg spans, so signals cannot leak across maps or repeated visits.
    let mut signal_spans: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut liberties: Vec<(sidewinder_core::cost::Liberty, usize, usize, f64, String)> = Vec::new();
    let (mut distance, mut time, mut ascent, mut descent) = (0.0, 0.0, 0.0, 0.0);
    // Where each leg starts and ends on the line.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (li, leg) in legs.iter().enumerate() {
        let (g, m, r) = (leg.g, leg.m, leg.route);
        let same_point = pts.last().zip(r.coords.first()).is_some_and(|(a, b)| a[0] == b[0] && a[1] == b[1]);
        let skip = usize::from(same_point);
        let offset = pts.len().saturating_sub(skip);
        // Where the trip changes map at a stop and the two maps' snaps differ
        // (50 m at most), the short way between them belongs to the next
        // leg's first step: its distance, its time at walking pace, its line.
        let mut gap = None;
        if let Some(previous) = pts.last()
            && !same_point
            && let Some(&start) = r.coords.first()
        {
            let metres = graph::haversine([previous[0], previous[1]], start);
            let seconds = metres / 1.4;
            distance += metres;
            time += seconds;
            gap = Some((metres, seconds));
        }
        let classes_before = classes.len();
        for (c, z) in r.coords.iter().zip(&r.ele).skip(skip) {
            pts.push([c[0], c[1], f64::from(*z)]);
        }
        signal_spans.push(
            route::details(r, |piece| piece.len > 0.0 && g.way_of(piece.de).has2(graph::W2_CROSSING_SIGNALS))
                .into_iter()
                .filter_map(|(a, b, signals)| (signals && a < b).then_some((a + offset, b + offset)))
                .collect(),
        );
        let mut cum = vec![0.0];
        for w in r.coords.windows(2) {
            cum.push(cum.last().unwrap() + graph::haversine(w[0], w[1]));
        }
        if m.p.alleycat {
            for (i, piece) in r.pieces.iter().enumerate().filter(|(_, p)| p.len > 0.0) {
                let from = offset + r.piece_first[i];
                let to = from + piece.pts.len().saturating_sub(1);
                let w = g.way_of(piece.de);
                let name = if w.name != 0 {
                    w.name
                } else {
                    g.path_name(piece.de >> 1).map_or(0, |p| p.beside)
                };
                let street = g.name(name);
                for kind in m.liberties(piece.de) {
                    match liberties.iter_mut().rev().find(|l| l.0 == kind) {
                        Some(last) if last.2 == from && last.4 == street => {
                            last.2 = to;
                            last.3 += piece.len;
                        }
                        _ => liberties.push((kind, from, to, piece.len, street.to_string())),
                    }
                }
            }
        }
        let rc = route::details(r, |p| class_name(&g.way_of(p.de)).to_string());
        let lv = route::details(r, |p| LEVELS[traffic_level(g, m, p.de) as usize].to_string());
        let full = route::details(r, |p| {
            let w = g.way_of(p.de);
            let surface = g.name(w.surface);
            (
                class_name(&w).to_string(),
                LEVELS[traffic_level(g, m, p.de) as usize].to_string(),
                if kinds::is_rough(surface) { surface.to_string() } else { String::new() },
            )
        });
        for (a, b, v) in full {
            match classes.last_mut() {
                Some(last) if last.2 == v && last.1 == a + offset => last.1 = b + offset,
                _ => classes.push((a + offset, b + offset, v)),
            }
        }
        if gap.is_some()
            && let Some(first) = classes.get_mut(classes_before)
        {
            first.0 = offset - 1;
        }
        if !p.is_car() {
            for (a, b, kind) in route::details(r, |p| {
                let w = g.way_of(p.de);
                (w.infra_for(p.de & 1 == 1), w.name)
            }) {
                if kind.0 != kinds::INFRA_NONE {
                    infra.push((a + offset, b + offset, kinds::INFRA_NAMES[kind.0 as usize], g.name(kind.1).to_string()));
                }
            }
            cross.extend(
                left_crossings(g, r, leg.crossings)
                    .into_iter()
                    .map(|c| Crossing { index: c.index + offset, ..c }),
            );
            if ramp_crossings && g.car_roads {
                cross.extend(
                    ramps::junctions(g, m, r, leg.crossings)
                        .into_iter()
                        .map(|c| Crossing { index: c.index + offset, ..c }),
                );
            }
        }
        let mut ins = instructions::instructions(g, m, r);
        // A leg that sets off back the way the last one came turns around at the stop.
        let back = li > 0
            && std::ptr::eq(legs[li - 1].g, g)
            && route::told_ends(legs[li - 1].route)
                .zip(route::told_ends(r))
                .is_some_and(|((_, p), (q, _))| p.de ^ 1 == q.de);
        if back && ins[0].sign == CONTINUE_ON_STREET {
            ins[0].sign = U_TURN_UNKNOWN;
        }
        let turns = if cues.any() { turn_cues::turns(g, m, r, &ins) } else { Vec::new() };
        for (i, ins) in ins.into_iter().enumerate() {
            instruction_points.extend(ins.via.iter().map(|&i| i + offset));
            if ins.sign == FINISH && li + 1 < legs.len() {
                // An intermediate waypoint stop on the route.
                steps.push(Step {
                    distance: 0.0,
                    time: 0.0,
                    street: String::new(),
                    road_class: String::new(),
                    traffic: "quiet".into(),
                    sign: 5,
                    text: format!("Waypoint {}", li + 1),
                    from: ins.from + offset,
                    to: ins.from + offset,
                    crosses: None,
                    car: None,
                    ordinal: None,
                });
                continue;
            }
            let road_class = dominant(&rc, &cum, ins.from, ins.to).unwrap_or_default();
            let mut ins = ins;
            let mut crosses = ins.crossing.then(|| ins.name.clone());
            // An unnamed sidewalk takes its street's name; a crosswalk says what it crosses.
            if !p.is_car() && ins.name.is_empty() && ins.to > ins.from && PATH_CLASSES.contains(&road_class.as_str()) {
                match path_street(g, r, ins.from, ins.to, ins.distance) {
                    (street, 0) if street != 0 => ins.name = g.name(street).to_string(),
                    (0, crossed) if crossed != 0 => crosses = Some(g.name(crossed).to_string()),
                    _ => {}
                }
            }
            let (extra_m, extra_s, from) = match gap.take() {
                Some((metres, seconds)) => (metres, seconds, offset - 1),
                None => (0.0, 0.0, ins.from + offset),
            };
            // Cues (#41): a turn's ordinal, and its words where its way has no name.
            let mut text = ins.text();
            let mut ordinal = None;
            if let Some(turn) = turns.get(i).and_then(Option::as_ref) {
                let unnamed = ins.name.is_empty() && crosses.is_none();
                ordinal = cues
                    .ordinal
                    .then(|| turn_cues::ordinal(turn))
                    .flatten()
                    .map(|o| (o, o.after.map_or(String::new(), |n| g.name(n).to_string())));
                let plain = text.clone();
                if unnamed && let Some((o, after)) = &ordinal {
                    text = turn_cues::text(ins.sign, &plain, Some(o), after, None).unwrap_or(text);
                }
                if cues.landmark {
                    corners.push(Corner::of(steps.len(), ins.sign, plain, unnamed, ordinal.clone(), turn));
                }
            }
            steps.push(Step {
                distance: ins.distance + extra_m,
                time: ins.time + extra_s,
                road_class,
                traffic: dominant(&lv, &cum, ins.from, ins.to).unwrap_or_else(|| "quiet".into()),
                sign: ins.sign,
                text,
                from,
                to: ins.to + offset,
                street: ins.name.clone(),
                crosses,
                car: ins.car.clone(),
                ordinal,
            });
        }
        distance += r.distance;
        time += r.time;
        ascent += r.ascent;
        descent += r.descent;
        spans.push((offset, pts.len().saturating_sub(1)));
    }

    if p.is_car() {
        // Round cumulative time, preserving the trip total across legs.
        let mut elapsed = 0.0_f64;
        for step in &mut steps {
            let before = elapsed.round();
            elapsed += step.time;
            step.time = elapsed.round() - before;
        }
        // Route and instruction accumulation can differ at a floating-point tie.
        if let Some(last) = steps.iter_mut().rev().find(|s| s.time > 0.0) {
            last.time += time.round() - elapsed.round();
        }
    }

    // Every point an index refers to stays; the rest are simplified away.
    let mut keep = vec![false; pts.len()];
    if let Some(last) = pts.len().checked_sub(1) {
        (keep[0], keep[last]) = (true, true);
    }
    for i in instruction_points {
        keep[i] = true;
    }
    for s in &steps {
        (keep[s.from], keep[s.to]) = (true, true);
    }
    for (a, b, _) in &classes {
        (keep[*a], keep[*b]) = (true, true);
    }
    for (a, b, _, _) in &infra {
        (keep[*a], keep[*b]) = (true, true);
    }
    for c in &cross {
        if c.ramp.is_none() {
            keep[c.index] = true;
        }
    }
    for (_, from, to, _, _) in &liberties {
        (keep[*from], keep[*to]) = (true, true);
    }
    fill_elevation_holes(&mut pts);
    simplify(&pts, &mut keep, SIMPLIFY_M);
    let mut at = vec![0usize; pts.len()];
    let count = keep.iter().filter(|&&k| k).count();
    let mut coords = Vec::with_capacity(count);
    let mut line = Vec::with_capacity(count);
    let mut kept = Vec::with_capacity(count);
    for (i, p) in pts.iter().enumerate() {
        if !keep[i] {
            at[i] = coords.len().saturating_sub(1);
            continue;
        }
        at[i] = coords.len();
        kept.push(i);
        line.push([round5(p[0]), round5(p[1])]);
        coords.push(json!([round5(p[0]), round5(p[1]), if p[2].is_finite() { p[2].round() as i64 } else { 0 }]));
    }

    for c in &mut cross {
        c.index = at[c.index];
        if c.ramp.is_some() && c.index + 1 < line.len() && graph::haversine(c.coord, line[c.index + 1]) < graph::haversine(c.coord, line[c.index]) {
            c.index += 1;
        }
    }
    // The streets a line crosses, from each map's own index along the legs
    // routed on it.
    let mut k = 0;
    while !p.is_car() && k < legs.len() {
        let mut end = k;
        while end + 1 < legs.len() && std::ptr::eq(legs[end + 1].g, legs[k].g) {
            end += 1;
        }
        let (a, b) = (at[spans[k].0], at[spans[end].1]);
        if b < line.len() {
            // Locate each original way boundary along the existing
            // simplified line. Retaining extra points here would change
            // geometric crossing detection, even for already-lit nodes.
            let kx = (line[a..=b].iter().map(|p| p[1]).sum::<f64>() / (b - a + 1) as f64).to_radians().cos() * 111320.0;
            let position = |i: usize| {
                let j = at[i];
                if keep[i] || j >= b {
                    return (j - a) as f64;
                }
                let (start, end) = (line[j], line[j + 1]);
                let (dx, dy) = (sidewinder_core::geo::longitude_delta(start[0], end[0]) * kx, (end[1] - start[1]) * 110540.0);
                let (x, y) = (
                    sidewinder_core::geo::longitude_delta(start[0], round5(pts[i][0])) * kx,
                    (round5(pts[i][1]) - start[1]) * 110540.0,
                );
                let length2 = dx * dx + dy * dy;
                let frac = if length2 > 0.0 { ((x * dx + y * dy) / length2).clamp(0.0, 1.0) } else { 0.0 };
                (j - a) as f64 + frac
            };
            let signals: Vec<_> = signal_spans[k..=end]
                .iter()
                .flatten()
                .map(|&(from, to)| (position(from), position(to)))
                .collect();
            if ramp_crossings {
                cross.extend(
                    legs[k]
                        .crossings
                        .ramp_crossings(legs[k].g, &line[a..=b], &signals)
                        .into_iter()
                        .map(|c| Crossing {
                            index: c.index + a,
                            coord: c.coord,
                            street: c.street,
                            light: c.light,
                            stop: c.stop,
                            kind: "cross",
                            facts: c.facts,
                            ramp: c.ramp,
                            ramp_junction: false,
                        }),
                );
            }
            cross.extend(legs[k].crossings.crossings_on(legs[k].g, &line[a..=b], &signals).into_iter().map(|c| Crossing {
                index: c.index + a,
                coord: c.coord,
                street: c.street,
                light: c.light,
                stop: c.stop,
                kind: "cross",
                facts: c.facts,
                ramp: c.ramp,
                ramp_junction: false,
            }));
        }
        k = end + 1;
    }
    cross.sort_by_key(|c| c.index);
    if ramp_crossings {
        cross = ramps::group(cross, &line);
    }

    // The answer's arrays are moved into it, not copied (as `json!` would):
    // their numbers are written as before, by `json!`.
    let steps: Vec<Value> = steps
        .into_iter()
        .map(|s| {
            let mut v = object([
                ("distance", json!((s.distance * 10.0).round() / 10.0)),
                ("duration", json!(s.time.round() as i64)),
                ("street", Value::String(s.street)),
                ("roadClass", Value::String(s.road_class)),
                ("traffic", Value::String(s.traffic)),
                ("maneuver", json!(instructions::maneuver(s.sign))),
                ("text", Value::String(s.text)),
                ("from", json!(at[s.from])),
                ("to", json!(at[s.to])),
            ]);
            if let Some(car) = &s.car {
                let Value::Object(car) = serde_json::to_value(car).unwrap() else {
                    unreachable!("a car step is an object")
                };
                v.extend(car);
            }
            if let Some(c) = s.crosses {
                v.insert("crosses".into(), Value::String(c));
            }
            if let Some((o, after)) = s.ordinal {
                let mut ordinal = object([("n", json!(o.n)), ("counts", json!(o.counts.name()))]);
                if o.after.is_some() {
                    ordinal.insert("after".into(), Value::String(after));
                }
                v.insert("ordinal".into(), Value::Object(ordinal));
            }
            Value::Object(v)
        })
        .collect();
    let classes: Vec<Value> = classes
        .into_iter()
        .map(|(a, b, (rc, lv, rough))| {
            let mut v = vec![json!(at[a]), json!(at[b]), Value::String(rc), Value::String(lv)];
            if !rough.is_empty() {
                v.push(Value::String(rough));
            }
            Value::Array(v)
        })
        .collect();
    let infra: Vec<Value> = infra
        .into_iter()
        .map(|(a, b, kind, name)| Value::Array(vec![json!(at[a]), json!(at[b]), json!(kind), Value::String(name)]))
        .collect();
    let crossings: Vec<Value> = cross
        .into_iter()
        .map(|c| {
            let mut v = object([
                ("index", json!(c.index)),
                ("coord", json!(if c.kind == "cross" { c.coord } else { c.coord.map(round5) })),
                ("street", Value::String(c.street)),
                ("light", json!(c.light)),
                ("kind", json!(c.kind)),
                ("class", json!(c.facts.class)),
                ("lanes", json!(c.facts.lanes)),
                ("maxspeed", json!(c.facts.maxspeed)),
            ]);
            if let Some(ramp) = &c.ramp {
                let Value::Object(ramp) = serde_json::to_value(ramp).unwrap() else {
                    unreachable!("a ramp is an object")
                };
                v.extend(ramp);
            }
            if let Some(stop) = c.stop {
                v.insert("stop".into(), json!(stop));
            }
            Value::Object(v)
        })
        .collect();
    let mut out = Value::Object(object([
        ("distance", json!(distance.round() as i64)),
        ("duration", json!(time.round() as i64)),
        ("ascent", json!(ascent.round() as i64)),
        ("descent", json!(descent.round() as i64)),
        (
            "geometry",
            Value::Object(object([("type", json!("LineString")), ("coordinates", Value::Array(coords))])),
        ),
        ("steps", Value::Array(steps)),
        ("classes", Value::Array(classes)),
        ("infra", Value::Array(infra)),
        ("crossings", Value::Array(crossings)),
    ]));
    if p.foot && !legs.is_empty() && legs.iter().all(|l| !l.g.edge_area.is_empty()) {
        let metres = |flag| {
            let length: f64 = legs
                .iter()
                .flat_map(|l| l.route.pieces.iter().map(move |p| (l.g, p)))
                .filter(|(g, p)| g.area((p.de >> 1) as usize) & flag != 0)
                .map(|(_, p)| p.len)
                .sum();
            // An empty sum is -0.0; + 0.0 keeps "-0.0" out of the answer.
            (length * 10.0).round() / 10.0 + 0.0
        };
        let vibrant = metres(graph::AREA_VIBRANT);
        // `lively`, vibrant's name before 1.2.0, beside it until clients switch (#150).
        out["areas"] = json!({"busy": metres(graph::AREA_BUSY), "park": metres(graph::AREA_PARK), "vibrant": vibrant, "lively": vibrant});
    }
    if p.alleycat {
        // A few metres of corner sidewalk or one-way aren't worth telling a
        // rider about; a private road or a stair always is.
        liberties.retain(|l| l.3 >= LIBERTY_MIN_M || matches!(l.0, sidewinder_core::cost::Liberty::Private | sidewinder_core::cost::Liberty::Stairs));
        liberties.sort_by_key(|l| l.1);
        out["liberties"] = Value::Array(
            liberties
                .into_iter()
                .map(|(kind, from, to, distance, street)| {
                    Value::Object(object([
                        ("kind", json!(kind)),
                        ("from", json!(at[from])),
                        ("to", json!(at[to])),
                        ("distance", json!((distance * 10.0).round() / 10.0)),
                        ("street", Value::String(street)),
                    ]))
                })
                .collect(),
        );
    }
    add(&mut out, &kept);
    if park_names {
        let maps: Vec<_> = legs
            .iter()
            .zip(&spans)
            .filter_map(|(leg, &(a, b))| leg.g.parks.as_deref().map(|parks| (parks, at[a], at[b])))
            .collect();
        parks::annotate(&mut out, &maps);
    }
    (out, kept, corners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplifies_within_one_metre_tolerance() {
        // East for 430 m, wobbling by under half a metre, then north for 550 m.
        let mut pts: Vec<[f64; 3]> = (0..=50)
            .map(|i| [-90.25 + f64::from(i) * 0.0001, 38.6 + if i % 2 == 1 { 0.000004 } else { 0.0 }, 150.0])
            .collect();
        pts.extend((1..=50).map(|i| [-90.245, 38.6 + f64::from(i) * 0.0001, 150.0]));
        let mut keep = vec![false; pts.len()];
        // The ends stay, and so does a point an instruction starts at.
        (keep[0], keep[10], keep[100]) = (true, true, true);
        simplify(&pts, &mut keep, SIMPLIFY_M);
        let kept: Vec<usize> = (0..pts.len()).filter(|&i| keep[i]).collect();
        assert_eq!(kept, [0, 10, 50, 100], "the corner stays; the wobble goes");
    }

    #[test]
    fn simplification_keeps_the_same_points_across_the_seam() {
        let base = [[-0.002, 0.0, 0.0], [-0.001, 0.000001, 0.0], [0.001, 0.0, 0.0], [0.002, 0.001, 0.0]];
        let seam = base.map(|p| [sidewinder_core::geo::wrap_longitude(179.9999 + p[0]), p[1], p[2]]);
        let (mut a, mut b) = ([true, false, false, true], [true, false, false, true]);
        simplify(&base, &mut a, SIMPLIFY_M);
        simplify(&seam, &mut b, SIMPLIFY_M);
        assert_eq!(a, [true, false, true, true]);
        assert_eq!(a, b);
    }

    #[test]
    fn turn_lights_use_calms_signal_radius() {
        let calm = sidewinder_core::cost::Params::builtin("safer", None).unwrap();
        assert_eq!(calm.crossing_signal_radius, TURN_SIGNAL_RADIUS_M);
    }

    #[test]
    fn elevation_holes_take_their_neighbours_heights() {
        let nan = f64::NAN;
        // Evenly spaced east: a hole at the start, one between 100 and 130,
        // and one at the end.
        let z = [nan, 100.0, nan, nan, 130.0, 120.0, nan];
        let mut pts: Vec<[f64; 3]> = z.iter().enumerate().map(|(i, &z)| [-90.25 + i as f64 * 0.001, 38.6, z]).collect();
        fill_elevation_holes(&mut pts);
        let got: Vec<f64> = pts.iter().map(|p| (p[2] * 10.0).round() / 10.0).collect();
        assert_eq!(got, [100.0, 100.0, 110.0, 120.0, 130.0, 120.0, 120.0]);
        // No elevation anywhere: left alone (written as 0).
        let mut flat = vec![[-90.25, 38.6, nan], [-90.24, 38.6, nan]];
        fill_elevation_holes(&mut flat);
        assert!(flat.iter().all(|p| p[2].is_nan()));
    }
}
