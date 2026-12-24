//! A route's answer: its legs joined into one line, simplified within
//! 1 m tolerance, with the steps, street classes, bike
//! infrastructure, crossings and liberties told along it. `/v1/route` and
//! every endpoint that answers with a route shape theirs here.

use crate::avoid::AvoidAnswer;
use crate::cues::{Corner, Cues, ShapedLandmark};
use crate::{CrossingIndex, parks, polyline, ramps};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidewinder_core::compare::RouteComparison;
use sidewinder_core::cost::{self, Metric, Params, RouteExplanation};
use sidewinder_core::cues as turn_cues;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::instructions::{self, CONTINUE_ON_STREET, FINISH, U_TURN_UNKNOWN};
use sidewinder_core::kinds;
use sidewinder_core::route::{self, Route};
use sidewinder_core::summary::{self, CrossingSummary, RouteSummary, SummaryLeg};

/// Scofflaw's liberties shorter than this aren't listed (a client's route facts skip them too).
const LIBERTY_MIN_M: f64 = 25.0;

/// Ramer-Douglas-Peucker simplification tolerance for route geometry, metres.
const SIMPLIFY_M: f64 = 1.0;

/// Requested route geometry encoding (`POST /v1/route`).
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GeometryFormat {
    #[default]
    Geojson,
    Polyline,
    Polyline6,
}

/// Controls which optional geometry/audit sections `shape_legs_typed` computes and emits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShapeOptions {
    pub geometry: GeometryFormat,
    pub steps: bool,
    pub classes: bool,
    pub infra: bool,
    pub crossings: bool,
    pub summary: bool,
    pub explain: bool,
    pub character_places: bool,
    pub ramp_crossings: bool,
    pub park_names: bool,
    pub cues: Cues,
}

impl Default for ShapeOptions {
    fn default() -> Self {
        Self {
            geometry: GeometryFormat::Geojson,
            steps: true,
            classes: true,
            infra: true,
            crossings: true,
            summary: true,
            explain: false,
            character_places: false,
            ramp_crossings: false,
            park_names: false,
            cues: Cues::NONE,
        }
    }
}

/// One answer's leg: the map it was routed on, the model, and the route.
pub struct Leg<'a> {
    pub g: &'a Graph,
    pub m: &'a Metric<'a>,
    pub crossings: &'a CrossingIndex,
    pub route: &'a Route,
}

const LEVELS: [&str; 3] = ["quiet", "moderate", "busy"];

/// Traffic level label (`"quiet"`, `"moderate"`, `"busy"`) for directed edge `de`.
pub fn piece_traffic_label(g: &Graph, m: &Metric, de: u32) -> &'static str {
    let w = g.way_of(de);
    LEVELS[traffic_level_of(g, m, &w, de) as usize]
}

/// The value covering most of the distance between coordinate indices `a` and `b`.
/// `spans` is sorted and contiguous by `(s, e)`.
fn dominant<T: PartialEq + Copy>(spans: &[(usize, usize, T)], cum: &[f64], a: usize, b: usize) -> Option<T> {
    if a > b {
        return None;
    }
    let start = spans.partition_point(|x| x.1 < a);
    let first = spans.get(start)?;
    let mut stack: [(T, f64); 16] = [(first.2, 0.0); 16];
    let mut stack_len = 0usize;
    let mut overflow: Vec<(T, f64)> = Vec::new();
    for &(s, e, v) in &spans[start..] {
        if s > b || (a < b && s >= b) {
            break;
        }
        let (lo, hi) = (s.max(a), e.min(b));
        if hi > lo {
            let d = cum[hi] - cum[lo];
            if let Some(t) = stack[..stack_len].iter_mut().find(|t| t.0 == v) {
                t.1 += d;
            } else if let Some(t) = overflow.iter_mut().find(|t| t.0 == v) {
                t.1 += d;
            } else if stack_len < stack.len() {
                stack[stack_len] = (v, d);
                stack_len += 1;
            } else {
                overflow.push((v, d));
            }
        } else if a == b && s <= a && a <= e {
            return Some(v);
        }
    }
    stack[..stack_len]
        .iter()
        .chain(overflow.iter())
        .copied()
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map(|t| t.0)
}

pub(crate) struct Crossing {
    /// Index into the leg's coords.
    pub(crate) index: usize,
    pub(crate) coord: [f64; 2],
    pub(crate) street: String,
    pub(crate) light: bool,
    /// Unlit, but the busy street's traffic stops: "all" or "approach".
    pub(crate) stop: Option<&'static str>,
    /// "cross": a geometric crossing; "left": a left turn onto or off a busy
    /// street, across its traffic; "right": the same where traffic drives on the left.
    pub(crate) kind: &'static str,
    /// Traffic level of the crossed street (`kinds::BUSY` or `kinds::MODERATE`).
    pub(crate) level: u8,
    /// The crossed street's class, lanes and speed.
    pub(crate) facts: sidewinder_core::crossings::Facts,
    pub(crate) ramp: Option<sidewinder_core::crossings::Ramp>,
    pub(crate) ramp_junction: bool,
}

/// A turn across busy traffic is lit when a signal is within this many metres
/// of its junction: what Safer prices as lit (its `crossing_signal_radius`), so
/// a rider is told what the route was chosen for.
#[cfg(test)]
const TURN_SIGNAL_RADIUS_M: f32 = summary::TURN_SIGNAL_RADIUS_M;

/// Metres along a line at each of its points.
pub(crate) fn cumulative_distances(line: &[[f64; 2]]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(line.len());
    if line.is_empty() {
        return cum;
    }
    cum.push(0.0);
    let mut acc = 0.0;
    for w in line.windows(2) {
        acc += graph::haversine(w[0], w[1]);
        cum.push(acc);
    }
    cum
}

/// Joins consecutive legs' coordinates, skipping duplicate boundary points,
/// and returns `(joined_line, leg_start_indices)`.
pub(crate) fn join_coords<'a>(legs: impl IntoIterator<Item = &'a [[f64; 2]]>) -> (Vec<[f64; 2]>, Vec<usize>) {
    let mut line: Vec<[f64; 2]> = Vec::new();
    let mut starts = Vec::new();
    for coords in legs {
        let skip = usize::from(line.last().zip(coords.first()).is_some_and(|(a, b)| a == b));
        starts.push(line.len().saturating_sub(skip));
        line.extend_from_slice(&coords[skip.min(coords.len())..]);
    }
    (line, starts)
}

/// Turns across busy traffic keep the routing junction rules.
fn left_crossings(g: &Graph, r: &Route, index: &CrossingIndex) -> Vec<Crossing> {
    summary::left_crossings(g, r, index)
        .into_iter()
        .map(|c| Crossing {
            index: c.index,
            coord: c.coord,
            street: c.street,
            light: c.light,
            stop: c.stop,
            kind: c.kind,
            level: c.level,
            facts: c.facts,
            ramp: None,
            ramp_junction: false,
        })
        .collect()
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
    if pts.iter().all(|p| p[2].is_finite()) {
        return;
    }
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
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut prev: Option<usize> = None;
    for (i, &k) in keep.iter().enumerate().take(pts.len()) {
        if k {
            if let Some(a) = prev
                && i > a + 1
            {
                stack.push((a, i));
            }
            prev = Some(i);
        }
    }
    let tol2 = tol * tol;
    while let Some((a, b)) = stack.pop() {
        let kx = pts[a][1].to_radians().cos() * 111_320.0;
        let ky = 110_540.0;
        let xy = |p: &[f64; 3]| (sidewinder_core::geo::longitude_delta(pts[a][0], p[0]) * kx, (p[1] - pts[a][1]) * ky);
        let (bx, by) = xy(&pts[b]);
        let l2 = bx * bx + by * by;
        let (mut far, mut far_d2) = (a, 0.0);
        for (i, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let (px, py) = xy(p);
            let t = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
            let (dx, dy) = (px - t * bx, py - t * by);
            let d2 = dx * dx + dy * dy;
            if d2 > far_d2 {
                (far, far_d2) = (i, d2);
            }
        }
        if far_d2 > tol2 {
            keep[far] = true;
            if far > a + 1 {
                stack.push((a, far));
            }
            if b > far + 1 {
                stack.push((far, b));
            }
        }
    }
}

struct Step {
    distance: f64,
    time: f64,
    street: String,
    road_class: &'static str,
    traffic: &'static str,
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
    let end = r.pieces.len() - tail;
    // `r.piece_first` is monotonically non-decreasing, and each piece ends at
    // `piece_first[k] + pts.len().saturating_sub(1)`, which is also monotonic.
    let mut lo = head;
    let mut hi = end;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let b = r.piece_first[mid] + r.pieces[mid].pts.len().saturating_sub(1);
        if b <= from {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut by_name: Vec<(u32, f64)> = Vec::new();
    let mut crosses = 0;
    for k in lo..end {
        let a = r.piece_first[k];
        if a >= to {
            break;
        }
        let p = &r.pieces[k];
        let b = a + p.pts.len().saturating_sub(1);
        if b <= from {
            continue;
        }
        let e = p.de >> 1;
        if let Some(pn) = g.path_name(e) {
            let share = (p.len / f64::from(g.edge_len(e as usize)).max(1e-9)).min(1.0);
            if pn.beside != 0 {
                let d = f64::from(pn.beside_dm) / 10.0 * share;
                if let Some(entry) = by_name.iter_mut().find(|x| x.0 == pn.beside) {
                    entry.1 += d;
                } else {
                    by_name.push((pn.beside, d));
                }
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
    summary::traffic_level(g, m, de)
}

#[inline]
fn traffic_level_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> u8 {
    summary::traffic_level_of(g, m, w, de)
}

/// A stretch's road class in the answer; a ferry says so (it has no highway tag).
#[inline]
fn class_name(w: &graph::WayInfo) -> &'static str {
    if w.has(graph::W_FERRY) { "ferry" } else { w.rc().name() }
}

// ---------------------------------------------------------------- typed JSON response
// Struct fields are ordered in ASCII key order so direct `serde_json::to_writer`
// output is byte-for-byte identical to `serde_json::Value`'s BTreeMap ordering.

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum RouteGeometry {
    GeoJson {
        coordinates: Vec<(f64, f64, i64)>,
        #[serde(rename = "type")]
        kind: &'static str,
    },
    Polyline(String),
}

#[derive(Serialize)]
pub(crate) struct ShapedOrdinal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    pub counts: &'static str,
    pub n: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShapedStep {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crosses: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub distance: f64,
    pub duration: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    pub from: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landmark: Option<ShapedLandmark>,
    pub maneuver: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<ShapedOrdinal>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    pub road_class: &'static str,
    pub street: String,
    pub text: String,
    pub to: usize,
    pub traffic: &'static str,
}

pub(crate) struct ShapedClass<'a> {
    pub from: usize,
    pub to: usize,
    pub road_class: &'static str,
    pub traffic: &'static str,
    pub rough: &'a str,
}

impl Serialize for ShapedClass<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let len = if self.rough.is_empty() { 4 } else { 5 };
        let mut seq = s.serialize_seq(Some(len))?;
        seq.serialize_element(&self.from)?;
        seq.serialize_element(&self.to)?;
        seq.serialize_element(self.road_class)?;
        seq.serialize_element(self.traffic)?;
        if !self.rough.is_empty() {
            seq.serialize_element(self.rough)?;
        }
        seq.end()
    }
}

pub(crate) struct ShapedInfra<'a> {
    pub from: usize,
    pub to: usize,
    pub kind: &'static str,
    pub name: &'a str,
}

impl Serialize for ShapedInfra<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(4))?;
        seq.serialize_element(&self.from)?;
        seq.serialize_element(&self.to)?;
        seq.serialize_element(self.kind)?;
        seq.serialize_element(self.name)?;
        seq.end()
    }
}

#[derive(Serialize)]
pub(crate) struct ShapedCrossing {
    pub class: &'static str,
    pub coord: [f64; 2],
    pub index: usize,
    pub kind: &'static str,
    pub lanes: Option<u16>,
    pub light: bool,
    pub maxspeed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ramp: Option<&'static str>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub road: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<&'static str>,
    pub street: String,
}

#[derive(Serialize)]
pub(crate) struct ShapedAreas {
    pub busy: f64,
    pub lively: f64,
    pub park: f64,
    pub vibrant: f64,
}

#[derive(Serialize)]
pub(crate) struct ShapedLiberty {
    pub distance: f64,
    pub from: usize,
    pub kind: sidewinder_core::cost::Liberty,
    pub street: String,
    pub to: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MapStamp<'a> {
    pub built_at: Option<&'a str>,
    pub osm_as_of: &'a Value,
    pub region: &'a str,
}

pub(crate) struct ShapedMeta<'a> {
    pub engine: &'static str,
    pub version: &'static str,
    pub ms: f64,
    pub work: Option<usize>,
    pub maps: Option<Vec<MapStamp<'a>>>,
    pub detour_cap_skipped: Option<bool>,
    pub places: Option<Vec<Value>>,
    pub places_error: Option<&'static str>,
    pub extra: serde_json::Map<String, Value>,
}

impl Serialize for ShapedMeta<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        if self.extra.is_empty() {
            // Fast path: emit fields in exact ASCII key order.
            if let Some(skipped) = self.detour_cap_skipped {
                map.serialize_entry("detourCapSkipped", &skipped)?;
            }
            map.serialize_entry("engine", self.engine)?;
            if let Some(maps) = &self.maps {
                map.serialize_entry("maps", maps)?;
            }
            map.serialize_entry("ms", &self.ms)?;
            if let Some(places) = &self.places {
                map.serialize_entry("places", places)?;
            }
            if let Some(err) = self.places_error {
                map.serialize_entry("placesError", err)?;
            }
            map.serialize_entry("version", self.version)?;
            if let Some(work) = self.work {
                map.serialize_entry("work", &work)?;
            }
            return map.end();
        }
        // Merge-emit sorted with `self.extra` (BTreeMap) when `refs` added metadata.
        let mut extra = self.extra.iter().peekable();
        macro_rules! flush_before {
            ($key:expr) => {
                while let Some(&(k, v)) = extra.peek() {
                    if k.as_str() < $key {
                        map.serialize_entry(k, v)?;
                        extra.next();
                    } else {
                        break;
                    }
                }
            };
        }
        if let Some(skipped) = self.detour_cap_skipped {
            flush_before!("detourCapSkipped");
            if !self.extra.contains_key("detourCapSkipped") {
                map.serialize_entry("detourCapSkipped", &skipped)?;
            }
        }
        flush_before!("engine");
        if !self.extra.contains_key("engine") {
            map.serialize_entry("engine", self.engine)?;
        }
        if let Some(maps) = &self.maps {
            flush_before!("maps");
            if !self.extra.contains_key("maps") {
                map.serialize_entry("maps", maps)?;
            }
        }
        flush_before!("ms");
        if !self.extra.contains_key("ms") {
            map.serialize_entry("ms", &self.ms)?;
        }
        if let Some(places) = &self.places {
            flush_before!("places");
            if !self.extra.contains_key("places") {
                map.serialize_entry("places", places)?;
            }
        }
        if let Some(err) = self.places_error {
            flush_before!("placesError");
            if !self.extra.contains_key("placesError") {
                map.serialize_entry("placesError", err)?;
            }
        }
        flush_before!("version");
        if !self.extra.contains_key("version") {
            map.serialize_entry("version", self.version)?;
        }
        if let Some(work) = self.work {
            flush_before!("work");
            if !self.extra.contains_key("work") {
                map.serialize_entry("work", &work)?;
            }
        }
        for (k, v) in extra {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

pub(crate) enum Attribution {
    Static(&'static Value),
    Owned(Vec<Value>),
}

impl Attribution {
    pub(crate) fn merge(&mut self, credits: &[Value]) {
        if credits.is_empty() {
            return;
        }
        let owned = match self {
            Attribution::Static(v) => {
                let mut vec = v.as_array().cloned().unwrap_or_default();
                sidewinder_core::credit::merge(&mut vec, credits);
                vec
            }
            Attribution::Owned(vec) => {
                sidewinder_core::credit::merge(vec, credits);
                return;
            }
        };
        *self = Attribution::Owned(owned);
    }
}

impl Serialize for Attribution {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Attribution::Static(v) => v.serialize(s),
            Attribution::Owned(v) => v.serialize(s),
        }
    }
}

/// One alternative route embedded in `RouteAnswer.alternatives[]`: carries the
/// shaped route fields plus its structured `comparison` against the primary
/// route, omitting hoisted top-level `attribution`, `meta`, `profile`, and `refs`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AlternativeAnswer<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub areas: Option<ShapedAreas>,
    pub ascent: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avoid: Option<AvoidAnswer<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<Vec<ShapedClass<'a>>>,
    pub comparison: RouteComparison,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crossings: Option<Vec<ShapedCrossing>>,
    pub descent: i64,
    pub distance: i64,
    pub duration: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<RouteExplanation>,
    pub geometry: RouteGeometry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infra: Option<Vec<ShapedInfra<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liberties: Option<Vec<ShapedLiberty>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parks: Option<Vec<(usize, usize, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<ShapedStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<RouteSummary>,
}

impl AlternativeAnswer<'_> {
    pub(crate) fn estimated_json_bytes(&self) -> usize {
        let geom = match &self.geometry {
            RouteGeometry::GeoJson { coordinates, .. } => coordinates.len() * 32 + 64,
            RouteGeometry::Polyline(s) => s.len() + 32,
        };
        let steps = self.steps.as_ref().map_or(0, |v| v.len() * 180);
        let classes = self.classes.as_ref().map_or(0, |v| v.len() * 36);
        let infra = self.infra.as_ref().map_or(0, |v| v.len() * 44);
        let crossings = self.crossings.as_ref().map_or(0, |v| v.len() * 170);
        let summary = if self.summary.is_some() { 512 } else { 0 };
        let explanation = if self.explanation.is_some() { 1024 } else { 0 };
        geom + steps + classes + infra + crossings + summary + explanation + 1024
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteAnswer<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<AlternativeAnswer<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub areas: Option<ShapedAreas>,
    pub ascent: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avoid: Option<AvoidAnswer<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_comparison: Option<sidewinder_core::compare::RouteComparison>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::tradeoffs::BudgetMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<Vec<ShapedClass<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crossings: Option<Vec<ShapedCrossing>>,
    pub descent: i64,
    pub distance: i64,
    pub duration: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<RouteExplanation>,
    pub geometry: RouteGeometry,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infra: Option<Vec<ShapedInfra<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liberties: Option<Vec<ShapedLiberty>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<ShapedMeta<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parks: Option<Vec<(usize, usize, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_places: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refs: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<ShapedStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<RouteSummary>,
}

impl<'a> RouteAnswer<'a> {
    /// Converts a shaped route into an embedded `AlternativeAnswer` paired with
    /// its comparison against the primary route.
    pub(crate) fn into_alternative(self, comparison: RouteComparison) -> AlternativeAnswer<'a> {
        AlternativeAnswer {
            areas: self.areas,
            ascent: self.ascent,
            avoid: self.avoid,
            classes: self.classes,
            comparison,
            crossings: self.crossings,
            descent: self.descent,
            distance: self.distance,
            duration: self.duration,
            explanation: self.explanation,
            geometry: self.geometry,
            infra: self.infra,
            liberties: self.liberties,
            parks: self.parks,
            steps: self.steps,
            summary: self.summary,
        }
    }

    /// Conservative pre-size estimate for direct JSON byte serialization so
    /// `serde_json::to_writer` avoids repeated buffer reallocations.
    pub(crate) fn estimated_json_bytes(&self) -> usize {
        let geom = match &self.geometry {
            RouteGeometry::GeoJson { coordinates, .. } => coordinates.len() * 32 + 64,
            RouteGeometry::Polyline(s) => s.len() + 32,
        };
        let steps = self.steps.as_ref().map_or(0, |v| v.len() * 180);
        let classes = self.classes.as_ref().map_or(0, |v| v.len() * 36);
        let infra = self.infra.as_ref().map_or(0, |v| v.len() * 44);
        let crossings = self.crossings.as_ref().map_or(0, |v| v.len() * 170);
        let summary = if self.summary.is_some() { 512 } else { 0 };
        let explanation = if self.explanation.is_some() { 1024 } else { 0 };
        let budget = if self.budget.is_some() { 512 } else { 0 };
        let baseline_comparison = if self.baseline_comparison.is_some() { 1024 } else { 0 };
        let alts = self
            .alternatives
            .as_ref()
            .map_or(0, |v| v.iter().map(AlternativeAnswer::estimated_json_bytes).sum::<usize>() + 32);
        geom + steps + classes + infra + crossings + summary + explanation + budget + baseline_comparison + alts + 2048
    }

    pub(crate) fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut buf = Vec::with_capacity(self.estimated_json_bytes());
        serde_json::to_writer(&mut buf, self)?;
        Ok(buf)
    }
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
    shape_cued_with_summary(g, m, legs, crossings, cues, true)
}

/// As `shape_cued`, allowing callers (`/v1/loop`, `/v1/sketch`) to opt out of `summary`.
pub(crate) fn shape_cued_with_summary(g: &Graph, m: &Metric, legs: &[Route], crossings: &CrossingIndex, cues: Cues, summary: bool) -> (Value, Vec<Corner>) {
    let legs: Vec<Leg> = legs.iter().map(|route| Leg { g, m, crossings, route }).collect();
    let opts = ShapeOptions {
        cues,
        summary,
        ..ShapeOptions::default()
    };
    let (answer, _, corners, _) = shape_legs_typed(&m.p, &legs, opts, false, |_, _, _| {});
    (serde_json::to_value(&answer).expect("shaped route"), corners)
}

/// The answer for a trip's legs under the parameters `p`, each leg routed on
/// its own map (one map, for almost every trip).
pub fn shape_legs(p: &Params, legs: &[Leg]) -> Value {
    shape_legs_kept(p, legs, false).0
}

/// As `shape_legs`, with the index into the legs' joined line of each kept
/// answer coordinate (the legs' points in order, a shared stop once).
pub fn shape_legs_kept(p: &Params, legs: &[Leg], ramp_crossings: bool) -> (Value, Vec<usize>) {
    let (v, kept, _) = shape_legs_kept_with_levels(p, legs, ramp_crossings);
    (v, kept)
}

/// As `shape_legs_kept`, also returning `(raw_coord_index, light, level)` aligned
/// 1:1 with `answer.crossings` so callers can build exact `AuditCrossing` entries.
pub fn shape_legs_kept_with_levels(p: &Params, legs: &[Leg], ramp_crossings: bool) -> (Value, Vec<usize>, Vec<(usize, bool, u8)>) {
    let opts = ShapeOptions {
        ramp_crossings,
        ..ShapeOptions::default()
    };
    let full = shape_legs_full(p, legs, opts, false, &[], false, |_, _, _| {});
    let raw_crossings = full.raw_crossings.unwrap_or_default();
    (serde_json::to_value(&full.answer).expect("shaped route"), full.kept, raw_crossings)
}

/// Full output from `shape_legs_full` for callers (like `/v1/compare`) that need
/// both the shaped `RouteAnswer` and the raw-to-simplified coordinate index map,
/// summary, and raw-coordinate crossings.
pub(crate) struct ShapedFull<'a> {
    pub answer: RouteAnswer<'a>,
    pub kept: Vec<usize>,
    pub at: Vec<usize>,
    pub corners: Vec<Corner>,
    pub line: Vec<[f64; 2]>,
    pub summary: Option<RouteSummary>,
    pub raw_crossings: Option<Vec<(usize, bool, u8)>>,
    pub turn_count: Option<u32>,
    /// Raw unsimplified `[lng, lat]` polylines aligned 1:1 with
    /// `answer.summary.character.highlights` (populated only when
    /// `opts.character_places && opts.summary`).
    pub character_highlight_lines: Vec<Vec<[f64; 2]>>,
}

/// Computes a candidate's `RouteSummary` using the exact same simplified-line
/// crossing detection (including `rampCrossings` and ramp grouping) and turn
/// counts as `shape_legs_full`, without computing `explain`, `cues`, or
/// `park_names`.
pub(crate) fn summary_for_tradeoff(p: &Params, legs: &[Leg<'_>], opts: ShapeOptions) -> RouteSummary {
    let lean = ShapeOptions {
        explain: false,
        character_places: false,
        park_names: false,
        cues: Cues::NONE,
        ..opts
    };
    shape_legs_full(p, legs, lean, true, &[], false, |_, _, _| {})
        .summary
        .expect("always_compute_summary is true")
}

/// Core typed route shaper used by `/v1/route` (direct JSON serialization) and
/// all `Value`-returning helpers.
///
/// Returns `(answer, kept, corners, line)` where `line` is populated whenever
/// `opts.cues.landmark` (or `need_line_for_add` / `opts.park_names` /
/// crossings) requested it, including any park boundary points inserted when
/// `opts.park_names` is true.
pub(crate) fn shape_legs_typed<'a>(
    p: &Params,
    legs: &[Leg<'a>],
    opts: ShapeOptions,
    need_line_for_add: bool,
    add: impl FnOnce(&mut RouteAnswer<'a>, &[usize], &[[f64; 2]]),
) -> (RouteAnswer<'a>, Vec<usize>, Vec<Corner>, Vec<[f64; 2]>) {
    let full = shape_legs_full(p, legs, opts, false, &[], need_line_for_add, add);
    (full.answer, full.kept, full.corners, full.line)
}

pub(crate) fn shape_legs_full<'a>(
    p: &Params,
    legs: &[Leg<'a>],
    opts: ShapeOptions,
    always_compute_summary: bool,
    extra_pins: &[usize],
    need_line_for_add: bool,
    add: impl FnOnce(&mut RouteAnswer<'a>, &[usize], &[[f64; 2]]),
) -> ShapedFull<'a> {
    let total_pts: usize = legs.iter().map(|l| l.route.coords.len()).sum();
    let mut corners: Vec<Corner> = Vec::new();
    let mut pts: Vec<[f64; 3]> = Vec::with_capacity(total_pts);
    let mut steps: Vec<Step> = Vec::new();
    let mut instruction_points: Vec<usize> = Vec::new();
    let mut classes: Vec<ShapedClass<'a>> = Vec::new();
    let mut infra: Vec<ShapedInfra<'a>> = Vec::new();
    let mut cross: Vec<Crossing> = Vec::new();
    // Per-leg spans, so signals cannot leak across maps or repeated visits.
    let mut signal_spans: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut liberties: Vec<(sidewinder_core::cost::Liberty, usize, usize, f64, String)> = Vec::new();
    let (mut distance, mut time, mut ascent, mut descent) = (0.0, 0.0, 0.0, 0.0);
    let (mut total_gap_m, mut total_gap_s) = (0.0, 0.0);
    // Where each leg starts and ends on the line.
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(legs.len());

    let need_signals = !p.is_car() && (opts.crossings || opts.summary || always_compute_summary);
    let need_infra = !p.is_car() && opts.infra;
    let need_piece_scan = need_signals || opts.steps || opts.classes || need_infra;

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
            total_gap_m += metres;
            total_gap_s += seconds;
            gap = Some((metres, seconds));
        }
        let classes_before = classes.len();
        for (c, z) in r.coords.iter().zip(&r.ele).skip(skip) {
            pts.push([c[0], c[1], f64::from(*z)]);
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

        // Single fused pass over the leg's pieces: extracts signal spans,
        // road-class and traffic-level spans for step dominance, full class
        // spans, and bike infrastructure spans with zero heap String allocs.
        let mut leg_signals: Vec<(usize, usize)> = Vec::new();
        let mut cur_sig: Option<(usize, usize)> = None;
        let mut rc: Vec<(usize, usize, &'static str)> = Vec::new();
        let mut lv: Vec<(usize, usize, u8)> = Vec::new();
        let mut cur_infra: Option<(usize, usize, u8, u32)> = None;
        if need_piece_scan {
            for (i, piece) in r.pieces.iter().enumerate() {
                let a = r.piece_first[i];
                let b = a + piece.pts.len() - 1;
                let w = g.way_of(piece.de);
                if need_signals {
                    let sig = piece.len > 0.0 && w.has2(graph::W2_CROSSING_SIGNALS);
                    if sig {
                        match cur_sig {
                            Some((_, ref mut end)) if *end == a => *end = b,
                            Some((sa, sb)) => {
                                if sa < sb {
                                    leg_signals.push((sa + offset, sb + offset));
                                }
                                cur_sig = Some((a, b));
                            }
                            None => cur_sig = Some((a, b)),
                        }
                    } else if let Some((sa, sb)) = cur_sig.take()
                        && sa < sb
                    {
                        leg_signals.push((sa + offset, sb + offset));
                    }
                }
                if opts.steps || opts.classes {
                    let c = class_name(&w);
                    let level = traffic_level_of(g, m, &w, piece.de);
                    if opts.steps {
                        if let Some(last) = rc.last_mut()
                            && last.2 == c
                            && last.1 == a
                        {
                            last.1 = b;
                        } else {
                            rc.push((a, b, c));
                        }
                        if let Some(last) = lv.last_mut()
                            && last.2 == level
                            && last.1 == a
                        {
                            last.1 = b;
                        } else {
                            lv.push((a, b, level));
                        }
                    }
                    if opts.classes {
                        let rough = if w.surface == 0 {
                            ""
                        } else {
                            let s = g.name(w.surface);
                            if kinds::is_rough(s) { s } else { "" }
                        };
                        let traffic = LEVELS[level as usize];
                        let (oa, ob) = (a + offset, b + offset);
                        if let Some(last) = classes.last_mut()
                            && last.road_class == c
                            && last.traffic == traffic
                            && last.rough == rough
                            && last.to == oa
                        {
                            last.to = ob;
                        } else {
                            classes.push(ShapedClass {
                                from: oa,
                                to: ob,
                                road_class: c,
                                traffic,
                                rough,
                            });
                        }
                    }
                }
                if need_infra {
                    let kind = w.infra_for(piece.de & 1 == 1);
                    let name_id = w.name;
                    match cur_infra {
                        Some((_, ref mut end, k, n)) if k == kind && n == name_id && *end == a => *end = b,
                        Some((ia, ib, k, n)) => {
                            if k != kinds::INFRA_NONE {
                                infra.push(ShapedInfra {
                                    from: ia + offset,
                                    to: ib + offset,
                                    kind: kinds::INFRA_NAMES[k as usize],
                                    name: g.name(n),
                                });
                            }
                            cur_infra = Some((a, b, kind, name_id));
                        }
                        None => cur_infra = Some((a, b, kind, name_id)),
                    }
                }
            }
            if let Some((sa, sb)) = cur_sig
                && sa < sb
            {
                leg_signals.push((sa + offset, sb + offset));
            }
            if let Some((ia, ib, k, n)) = cur_infra
                && k != kinds::INFRA_NONE
            {
                infra.push(ShapedInfra {
                    from: ia + offset,
                    to: ib + offset,
                    kind: kinds::INFRA_NAMES[k as usize],
                    name: g.name(n),
                });
            }
        }
        if need_signals {
            signal_spans.push(leg_signals);
        }
        if opts.classes
            && gap.is_some()
            && let Some(first) = classes.get_mut(classes_before)
        {
            first.from = offset - 1;
        }
        if need_signals {
            cross.extend(
                left_crossings(g, r, leg.crossings)
                    .into_iter()
                    .map(|c| Crossing { index: c.index + offset, ..c }),
            );
            if opts.ramp_crossings && g.car_roads {
                cross.extend(
                    ramps::junctions(g, m, r, leg.crossings)
                        .into_iter()
                        .map(|c| Crossing { index: c.index + offset, ..c }),
                );
            }
        }
        if opts.steps {
            let cum = cumulative_distances(&r.coords);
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
            let turns = if opts.cues.any() { turn_cues::turns(g, m, r, &ins) } else { Vec::new() };
            for (i, ins) in ins.into_iter().enumerate() {
                instruction_points.extend(ins.via.iter().map(|&i| i + offset));
                if ins.sign == FINISH && li + 1 < legs.len() {
                    // An intermediate waypoint stop on the route.
                    steps.push(Step {
                        distance: 0.0,
                        time: 0.0,
                        street: String::new(),
                        road_class: "",
                        traffic: "quiet",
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
                let road_class = dominant(&rc, &cum, ins.from, ins.to).unwrap_or("");
                let mut ins = ins;
                let mut crosses = ins.crossing.then(|| ins.name.clone());
                // An unnamed sidewalk takes its street's name; a crosswalk says what it crosses.
                if !p.is_car() && ins.name.is_empty() && ins.to > ins.from && PATH_CLASSES.contains(&road_class) {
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
                // Cues: a turn's ordinal, and its words where its way has no name.
                let mut text = ins.text();
                let mut ordinal = None;
                if let Some(turn) = turns.get(i).and_then(Option::as_ref) {
                    let unnamed = ins.name.is_empty() && crosses.is_none();
                    ordinal = opts
                        .cues
                        .ordinal
                        .then(|| turn_cues::ordinal(turn))
                        .flatten()
                        .map(|o| (o, o.after.map_or(String::new(), |n| g.name(n).to_string())));
                    let plain = text.clone();
                    if unnamed && let Some((o, after)) = &ordinal {
                        text = turn_cues::text(ins.sign, &plain, Some(o), after, None).unwrap_or(text);
                    }
                    if opts.cues.landmark {
                        corners.push(Corner::of(steps.len(), ins.sign, plain, unnamed, ordinal.clone(), turn));
                    }
                }
                let traffic = dominant(&lv, &cum, ins.from, ins.to).map_or("quiet", |l| LEVELS[l as usize]);
                steps.push(Step {
                    distance: ins.distance + extra_m,
                    time: ins.time + extra_s,
                    road_class,
                    traffic,
                    sign: ins.sign,
                    text,
                    from,
                    to: ins.to + offset,
                    street: ins.name,
                    crosses,
                    car: ins.car,
                    ordinal,
                });
            }
        }
        distance += r.distance;
        time += r.time;
        ascent += r.ascent;
        descent += r.descent;
        spans.push((offset, pts.len().saturating_sub(1)));
    }

    if opts.steps && p.is_car() {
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

    // Compute optional cost-model explanation BEFORE simplification so every
    // `topStretches[].from/to` anchor is pinned in `keep` and never collapses on
    // straight collinear streets.
    let mut explanation = opts.explain.then(|| {
        let exp_legs: Vec<_> = legs.iter().map(|l| (l.g, l.m, l.route)).collect();
        cost::explain_legs(&exp_legs)
    });

    // Every point an index refers to stays; the rest are simplified away.
    let mut keep = vec![false; pts.len()];
    if let Some(last) = pts.len().checked_sub(1) {
        (keep[0], keep[last]) = (true, true);
    }
    if !opts.steps {
        // Without step endpoints, explicitly pin every leg/map boundary so
        // simplification cannot collapse a leg span before crossings or park
        // boundary annotation slice `line[at[a]..=at[b]]`.
        for &(a, b) in &spans {
            if a < keep.len() {
                keep[a] = true;
            }
            if b < keep.len() {
                keep[b] = true;
            }
        }
    }
    for i in instruction_points {
        keep[i] = true;
    }
    for s in &steps {
        (keep[s.from], keep[s.to]) = (true, true);
    }
    for c in &classes {
        (keep[c.from], keep[c.to]) = (true, true);
    }
    for inf in &infra {
        (keep[inf.from], keep[inf.to]) = (true, true);
    }
    if opts.crossings {
        for c in &cross {
            if c.ramp.is_none() {
                keep[c.index] = true;
            }
        }
    }
    for (_, from, to, _, _) in &liberties {
        (keep[*from], keep[*to]) = (true, true);
    }
    if let Some(exp) = &explanation {
        for s in &exp.top_stretches {
            if s.from < keep.len() {
                keep[s.from] = true;
            }
            if s.to < keep.len() {
                keep[s.to] = true;
            }
        }
    }
    for &pin in extra_pins {
        if pin < keep.len() {
            keep[pin] = true;
        }
    }
    if opts.geometry == GeometryFormat::Geojson {
        fill_elevation_holes(&mut pts);
    }
    simplify(&pts, &mut keep, SIMPLIFY_M);

    let mut at = vec![0usize; pts.len()];
    let count = keep.iter().filter(|&&k| k).count();
    let need_line = need_signals || opts.park_names || opts.cues.landmark || need_line_for_add;
    let is_geojson = opts.geometry == GeometryFormat::Geojson;

    let mut kept = Vec::with_capacity(count);
    let mut line = if need_line { Vec::with_capacity(count) } else { Vec::new() };
    let mut coords = if is_geojson && !opts.park_names {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut ele = if is_geojson && opts.park_names {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut raw_pts = if !is_geojson && opts.park_names {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };

    for (i, p) in pts.iter().enumerate() {
        if !keep[i] {
            at[i] = kept.len().saturating_sub(1);
            continue;
        }
        at[i] = kept.len();
        kept.push(i);
        if need_line {
            line.push([round5(p[0]), round5(p[1])]);
        }
        if is_geojson {
            let z = if p[2].is_finite() { p[2].round() as i64 } else { 0 };
            if opts.park_names {
                ele.push(z);
            } else {
                coords.push((round5(p[0]), round5(p[1]), z));
            }
        } else if opts.park_names {
            raw_pts.push([p[0], p[1]]);
        }
    }

    if need_signals {
        for c in &mut cross {
            c.index = at[c.index];
            if c.ramp.is_some() && c.index + 1 < line.len() && graph::haversine(c.coord, line[c.index + 1]) < graph::haversine(c.coord, line[c.index]) {
                c.index += 1;
            }
        }
        // The streets a line crosses, from each map's own index along the legs
        // routed on it.
        let mut k = 0;
        while k < legs.len() {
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
                if opts.ramp_crossings {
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
                                level: c.level,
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
                    level: c.level,
                    facts: c.facts,
                    ramp: c.ramp,
                    ramp_junction: false,
                }));
            }
            k = end + 1;
        }
        cross.sort_by_key(|c| c.index);
        if opts.ramp_crossings {
            cross = ramps::group(cross, &line);
        }
    }

    let step_turn_count = opts.steps.then(|| steps.iter().filter(|s| instructions::is_turn(s.sign)).count() as u32);
    let raw_crossings = need_signals.then(|| {
        cross
            .iter()
            .map(|c| {
                let raw_idx = kept.get(c.index).copied().unwrap_or(0);
                (raw_idx, c.light, c.level)
            })
            .collect::<Vec<_>>()
    });
    let mut computed_summary = (opts.summary || always_compute_summary).then(|| {
        let sum_legs: Vec<SummaryLeg<'_>> = legs
            .iter()
            .map(|l| SummaryLeg {
                g: l.g,
                m: l.m,
                crossings: l.crossings,
                route: l.route,
            })
            .collect();
        let crossings_override = if p.is_car() {
            Some(CrossingSummary::default())
        } else if need_signals {
            Some(summary::crossing_summary_from(cross.iter().map(|c| (c.light, c.level))))
        } else {
            None
        };
        summary::summarize_legs_with_overrides(&sum_legs, total_gap_m, total_gap_s, step_turn_count, crossings_override)
    });

    // Capture raw unsimplified highlight polylines BEFORE remapping spans through RDP
    // so `characterPlaces` always queries the full corridor without perturbing plain RDP geometry.
    let character_highlight_lines: Vec<Vec<[f64; 2]>> = if opts.character_places && opts.summary {
        computed_summary
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .map(|c| {
                c.highlights
                    .iter()
                    .map(|h| {
                        if h.from <= h.to && h.to < pts.len() {
                            pts[h.from..=h.to].iter().map(|p| [p[0], p[1]]).collect()
                        } else {
                            Vec::new()
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if let Some(sum) = &mut computed_summary {
        sum.remap_spans(&at);
    }

    if let Some(exp) = &mut explanation {
        exp.remap_spans(&at);
    }

    let shaped_steps = opts.steps.then(|| {
        steps
            .into_iter()
            .map(|s| {
                let (ref_, destination, exit) = match s.car {
                    Some(instructions::CarStep {
                        ref_,
                        destination,
                        exit,
                        leaving: _,
                        merge: _,
                    }) => (ref_, destination, exit),
                    None => (None, None, None),
                };
                let ordinal = s.ordinal.map(|(o, after)| ShapedOrdinal {
                    n: o.n,
                    counts: o.counts.name(),
                    after: o.after.map(|_| after),
                });
                ShapedStep {
                    distance: (s.distance * 10.0).round() / 10.0,
                    duration: s.time.round() as i64,
                    street: s.street,
                    road_class: s.road_class,
                    traffic: s.traffic,
                    maneuver: instructions::maneuver(s.sign),
                    text: s.text,
                    from: at[s.from],
                    to: at[s.to],
                    ref_,
                    destination,
                    exit,
                    crosses: s.crosses,
                    ordinal,
                    landmark: None,
                }
            })
            .collect()
    });

    let shaped_classes = opts.classes.then(|| {
        for c in &mut classes {
            c.from = at[c.from];
            c.to = at[c.to];
        }
        classes
    });

    let shaped_infra = opts.infra.then(|| {
        for inf in &mut infra {
            inf.from = at[inf.from];
            inf.to = at[inf.to];
        }
        infra
    });

    let shaped_crossings = opts.crossings.then(|| {
        cross
            .into_iter()
            .map(|c| {
                let (road, ref_, ramp) = match c.ramp {
                    Some(sidewinder_core::crossings::Ramp { way: _, road, ref_, ramp }) => (Some(road), ref_, ramp),
                    None => (None, None, None),
                };
                ShapedCrossing {
                    index: c.index,
                    coord: if c.kind == "cross" { c.coord } else { c.coord.map(round5) },
                    street: c.street,
                    light: c.light,
                    kind: c.kind,
                    class: c.facts.class,
                    lanes: c.facts.lanes,
                    maxspeed: c.facts.maxspeed,
                    road,
                    ref_,
                    ramp,
                    stop: c.stop,
                }
            })
            .collect()
    });

    let areas = if p.foot && !legs.is_empty() && legs.iter().all(|l| !l.g.edge_area.is_empty()) {
        let (mut busy, mut park, mut vibrant) = (0.0_f64, 0.0_f64, 0.0_f64);
        for l in legs {
            for piece in &l.route.pieces {
                let a = l.g.area((piece.de >> 1) as usize);
                if a & graph::AREA_BUSY != 0 {
                    busy += piece.len;
                }
                if a & graph::AREA_PARK != 0 {
                    park += piece.len;
                }
                if a & graph::AREA_VIBRANT != 0 {
                    vibrant += piece.len;
                }
            }
        }
        // An empty sum is -0.0; + 0.0 keeps "-0.0" out of the answer.
        let tenth = |x: f64| (x * 10.0).round() / 10.0 + 0.0;
        let v = tenth(vibrant);
        // `lively` kept beside `vibrant` for backwards compatibility.
        Some(ShapedAreas {
            busy: tenth(busy),
            park: tenth(park),
            vibrant: v,
            lively: v,
        })
    } else {
        None
    };

    let shaped_liberties = p.alleycat.then(|| {
        // A few metres of corner sidewalk or one-way aren't worth telling a
        // rider about; a private road or a stair always is.
        liberties.retain(|l| l.3 >= LIBERTY_MIN_M || matches!(l.0, sidewinder_core::cost::Liberty::Private | sidewinder_core::cost::Liberty::Stairs));
        liberties.sort_by_key(|l| l.1);
        liberties
            .into_iter()
            .map(|(kind, from, to, dist, street)| ShapedLiberty {
                kind,
                from: at[from],
                to: at[to],
                distance: (dist * 10.0).round() / 10.0,
                street,
            })
            .collect()
    });

    // Placeholder geometry; finalized after `add` and optional `park_names` boundary insertion.
    let mut answer = RouteAnswer {
        alternatives: None,
        distance: distance.round() as i64,
        duration: time.round() as i64,
        ascent: ascent.round() as i64,
        descent: descent.round() as i64,
        explanation,
        geometry: RouteGeometry::Polyline(String::new()),
        steps: shaped_steps,
        summary: if opts.summary { computed_summary.clone() } else { None },
        classes: shaped_classes,
        infra: shaped_infra,
        crossings: shaped_crossings,
        areas,
        liberties: shaped_liberties,
        parks: None,
        passes: None,
        pass_places: None,
        avoid: None,
        baseline_comparison: None,
        budget: None,
        refs: None,
        attribution: None,
        meta: None,
        profile: None,
    };

    add(&mut answer, &kept, &line);

    if opts.park_names {
        let maps: Vec<_> = legs
            .iter()
            .zip(&spans)
            .filter_map(|(leg, &(a, b))| leg.g.parks.as_deref().map(|parks| (parks, at[a], at[b])))
            .collect();
        let mut target = parks::AnnotateTarget {
            line: &mut line,
            raw_pts: (!is_geojson).then_some(&mut raw_pts),
            ele: is_geojson.then_some(&mut ele),
            steps: answer.steps.as_deref_mut(),
            liberties: answer.liberties.as_deref_mut(),
            classes: answer.classes.as_deref_mut(),
            infra: answer.infra.as_deref_mut(),
            crossings: answer.crossings.as_deref_mut(),
            explanation_stretches: answer.explanation.as_mut().map(|e| e.top_stretches.as_mut_slice()),
            character_highlights: answer.summary.as_mut().and_then(|s| s.character.as_mut()).map(|c| c.highlights.as_mut_slice()),
            raw_at: Some(&mut at),
            passes: answer.passes.as_mut(),
            pass_places: answer.pass_places.as_mut(),
        };
        let park_spans = parks::annotate_typed(&mut target, &maps);
        answer.parks = Some(park_spans);
    }

    answer.geometry = match opts.geometry {
        GeometryFormat::Geojson => {
            if opts.park_names {
                coords = line.iter().zip(ele).map(|(p, z)| (p[0], p[1], z)).collect();
            }
            RouteGeometry::GeoJson {
                kind: "LineString",
                coordinates: coords,
            }
        }
        GeometryFormat::Polyline | GeometryFormat::Polyline6 => {
            let prec = if opts.geometry == GeometryFormat::Polyline6 { 6 } else { 5 };
            let encoded = if opts.park_names {
                polyline::encode(raw_pts.iter().copied(), prec)
            } else {
                polyline::encode(kept.iter().map(|&i| [pts[i][0], pts[i][1]]), prec)
            };
            RouteGeometry::Polyline(encoded)
        }
    };

    ShapedFull {
        answer,
        kept,
        at,
        corners,
        line,
        summary: computed_summary,
        raw_crossings,
        turn_count: step_turn_count,
        character_highlight_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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

    #[test]
    fn dominant_matches_linear_scan_including_zero_length_and_boundaries() {
        let spans = vec![
            (0usize, 3usize, "residential"),
            (3, 5, "primary"),
            (5, 8, "residential"),
            (8, 8, "service"),
            (8, 12, "footway"),
        ];
        let cum: Vec<f64> = (0..=12).map(|i| i as f64 * 10.0).collect();
        let linear = |a: usize, b: usize| -> Option<&'static str> {
            let mut totals: Vec<(&'static str, f64)> = Vec::new();
            for &(s, e, v) in &spans {
                let (lo, hi) = (s.max(a), e.min(b));
                if hi > lo {
                    let d = cum[hi] - cum[lo];
                    match totals.iter_mut().find(|t| t.0 == v) {
                        Some(t) => t.1 += d,
                        None => totals.push((v, d)),
                    }
                } else if a == b && s <= a && a <= e {
                    return Some(v);
                }
            }
            totals.into_iter().max_by(|x, y| x.1.total_cmp(&y.1)).map(|t| t.0)
        };
        for a in 0..=13 {
            for b in 0..=13 {
                assert_eq!(dominant(&spans, &cum, a, b), linear(a, b), "a={a} b={b}");
            }
        }
    }

    #[test]
    fn cross_map_straight_route_pins_leg_boundaries_when_steps_omitted() {
        use sidewinder_core::parks::{Park, Parks};
        use sidewinder_core::search::Search;

        // Leg 0 on Graph A: straight west->mid residential street (0.0 -> 0.01 E)
        // crossed by a busy primary road at x = 0.005, plus a named park over x in [0.002, 0.004].
        let mut net_a = crate::support::Network::new(&[[0, 0], [100_000, 0], [50_000, -50_000], [50_000, 50_000]]);
        net_a.edge(0, 1);
        let cross_way = net_a.edge(2, 3);
        cross_way.way.road_class = kinds::RoadClass::Primary as u8;
        cross_way.way.level = kinds::BUSY;
        cross_way.way.lanes = 4;
        cross_way.way.maxspeed_fwd = 60.0;
        cross_way.way.maxspeed_bwd = 60.0;
        let mut g_a = net_a.build();
        g_a.parks = Some(Arc::new(Parks::new(vec![Park {
            name: "West Park".into(),
            outer: vec![[0.002, -0.002], [0.004, -0.002], [0.004, 0.002], [0.002, 0.002], [0.002, -0.002]],
            holes: vec![],
        }])));
        let idx_a = CrossingIndex::new(&g_a);

        // Leg 1 on Graph B (distinct graph pointer): collinear continuation mid->east (0.01 -> 0.02 E).
        let mut net_b = crate::support::Network::new(&[[100_000, 0], [200_000, 0]]);
        net_b.edge(0, 1);
        let g_b = net_b.build();
        let idx_b = CrossingIndex::new(&g_b);

        let p = Params::builtin("safer", None).unwrap();
        let m_a = Metric::new(&g_a, p.clone());
        let m_b = Metric::new(&g_b, p.clone());
        let (sa, ea) = (crate::support::at(&g_a, 0, 0.0), crate::support::at(&g_a, 0, 1.0));
        let (sb, eb) = (crate::support::at(&g_b, 0, 0.0), crate::support::at(&g_b, 0, 1.0));
        let found_a = Search::new(&g_a).route(&g_a, &m_a, &sa, &ea).unwrap();
        let found_b = Search::new(&g_b).route(&g_b, &m_b, &sb, &eb).unwrap();
        let r_a = route::assemble(&g_a, &m_a, &found_a, &sa, &ea);
        let r_b = route::assemble(&g_b, &m_b, &found_b, &sb, &eb);
        let legs = [
            Leg {
                g: &g_a,
                m: &m_a,
                crossings: &idx_a,
                route: &r_a,
            },
            Leg {
                g: &g_b,
                m: &m_b,
                crossings: &idx_b,
                route: &r_b,
            },
        ];

        let with_steps = shape_legs_typed(
            &p,
            &legs,
            ShapeOptions {
                park_names: true,
                ..ShapeOptions::default()
            },
            false,
            |_, _, _| {},
        )
        .0;
        let without_steps = shape_legs_typed(
            &p,
            &legs,
            ShapeOptions {
                steps: false,
                classes: false,
                infra: false,
                crossings: true,
                park_names: true,
                ..ShapeOptions::default()
            },
            false,
            |_, _, _| {},
        )
        .0;

        let cross_full = with_steps.crossings.as_ref().unwrap();
        let cross_slim = without_steps.crossings.as_ref().unwrap();
        assert!(!cross_full.is_empty(), "fixture must produce a crossing on leg 0");
        assert_eq!(cross_slim.len(), cross_full.len(), "leg 0 crossing must not be dropped");
        assert_eq!(cross_slim[0].coord, cross_full[0].coord);
        assert_eq!(without_steps.parks, with_steps.parks, "leg 0 park span must not be dropped");
        assert!(!without_steps.parks.as_ref().unwrap().is_empty());
    }
}
