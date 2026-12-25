// Turn-decision rules and instruction sign constants:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! Turn instructions: where a rider has a decision to make.
//!
//! A port of GraphHopper's rules (InstructionsFromEdges, 11.1), so turns follow
//! GraphHopper's sign vocabulary and decision rules consistently across clients.

use crate::cost::Metric;
use crate::graph::{self, Graph};
use crate::kinds::RoadClass;
use crate::route::{Piece, Route};

pub const U_TURN_UNKNOWN: i32 = -98;
pub const U_TURN_LEFT: i32 = -8;
pub const U_TURN_RIGHT: i32 = 8;
pub const KEEP_LEFT: i32 = -7;
pub const KEEP_RIGHT: i32 = 7;
pub const TURN_SHARP_LEFT: i32 = -3;
pub const TURN_LEFT: i32 = -2;
pub const TURN_SLIGHT_LEFT: i32 = -1;
pub const CONTINUE_ON_STREET: i32 = 0;
pub const TURN_SLIGHT_RIGHT: i32 = 1;
pub const TURN_RIGHT: i32 = 2;
pub const TURN_SHARP_RIGHT: i32 = 3;
pub const FINISH: i32 = 4;
/// Boarding a ferry (GraphHopper's Instruction.FERRY).
pub const FERRY: i32 = 9;
pub const USE_ROUNDABOUT: i32 = 6;
/// A stop on the way (the answer's `waypoint` maneuver).
pub const WAYPOINT: i32 = 5;

/// A step's maneuver as the API names it (docs/API.md, "Maneuvers"): one
/// name for each of the signs above.
pub fn maneuver(sign: i32) -> &'static str {
    match sign {
        CONTINUE_ON_STREET => "continue",
        TURN_SLIGHT_LEFT => "slightLeft",
        TURN_LEFT => "left",
        TURN_SHARP_LEFT => "sharpLeft",
        TURN_SLIGHT_RIGHT => "slightRight",
        TURN_RIGHT => "right",
        TURN_SHARP_RIGHT => "sharpRight",
        KEEP_LEFT => "keepLeft",
        KEEP_RIGHT => "keepRight",
        FINISH => "arrive",
        WAYPOINT => "waypoint",
        USE_ROUNDABOUT => "roundabout",
        U_TURN_UNKNOWN => "uTurn",
        U_TURN_LEFT => "uTurnLeft",
        U_TURN_RIGHT => "uTurnRight",
        FERRY => "ferry",
        _ => "continue",
    }
}

/// Whether an instruction sign represents a significant turn decision
/// (excludes initial/straight `continue`, `arrive`, `waypoint`, and `ferry`).
pub fn is_turn(sign: i32) -> bool {
    matches!(
        sign,
        TURN_SLIGHT_LEFT
            | TURN_LEFT
            | TURN_SHARP_LEFT
            | TURN_SLIGHT_RIGHT
            | TURN_RIGHT
            | TURN_SHARP_RIGHT
            | KEEP_LEFT
            | KEEP_RIGHT
            | USE_ROUNDABOUT
            | U_TURN_UNKNOWN
            | U_TURN_LEFT
            | U_TURN_RIGHT
    )
}

const IGNORE: i32 = i32::MIN;
const MAX_U_TURN_DISTANCE: f64 = 35.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ferry {
    Board,
    Leave,
}

#[derive(Debug, Clone)]
pub struct Instr {
    /// Present only for driving; roundabout exit counts remain in `exit`.
    pub car: Option<CarStep>,
    pub sign: i32,
    pub name: String,
    pub distance: f64,
    pub time: f64,
    /// Indices into the route's coords.
    pub from: usize,
    pub to: usize,
    pub exit: u32,
    /// Ferry wording: boarding has GraphHopper's ferry sign, leaving continues.
    pub ferry: Option<Ferry>,
    /// A merged crossing names the road crossed, rather than the path followed.
    pub crossing: bool,
    /// Former instruction boundaries, retained by API geometry simplification.
    pub via: Vec<usize>,
}

impl Instr {
    pub fn text(&self) -> String {
        if let Some(ferry) = self.ferry {
            return match (ferry, self.name.is_empty()) {
                (Ferry::Board, true) => "Take the ferry".into(),
                (Ferry::Board, false) => format!("Take the ferry {}", self.name),
                (Ferry::Leave, true) => "Leave the ferry".into(),
                (Ferry::Leave, false) => format!("Leave the ferry onto {}", self.name),
            };
        }
        if self.crossing {
            return format!("Cross {}", self.name);
        }
        let onto = if self.name.is_empty() {
            String::new()
        } else {
            let toward = self.car.as_ref().and_then(|c| c.destination.as_deref()) == Some(self.name.as_str());
            format!(" {} {}", if toward { "toward" } else { "onto" }, self.name)
        };
        if let Some(car) = &self.car
            && self.sign != USE_ROUNDABOUT
        {
            if car.leaving {
                let number = car.exit.as_deref().map_or(String::new(), |n| format!(" {n}"));
                let toward = car.destination.as_deref().map_or(onto.clone(), |d| format!(" toward {d}"));
                return format!("Take exit{number}{toward}");
            }
            if car.merge {
                return format!("Merge{onto}");
            }
            if matches!(self.sign, KEEP_LEFT | KEEP_RIGHT)
                && let Some(d) = &car.destination
            {
                let side = if self.sign == KEEP_LEFT { "left" } else { "right" };
                let onto = if self.name == *d { "" } else { &onto };
                return format!("Keep {side}{onto} toward {d}");
            }
        }
        let text = match self.sign {
            CONTINUE_ON_STREET => format!("Continue{onto}"),
            TURN_SLIGHT_LEFT => format!("Turn slight left{onto}"),
            TURN_LEFT => format!("Turn left{onto}"),
            TURN_SHARP_LEFT => format!("Turn sharp left{onto}"),
            TURN_SLIGHT_RIGHT => format!("Turn slight right{onto}"),
            TURN_RIGHT => format!("Turn right{onto}"),
            TURN_SHARP_RIGHT => format!("Turn sharp right{onto}"),
            KEEP_LEFT => format!("Keep left{onto}"),
            KEEP_RIGHT => format!("Keep right{onto}"),
            U_TURN_LEFT | U_TURN_RIGHT | U_TURN_UNKNOWN => format!("Make a U-turn{onto}"),
            USE_ROUNDABOUT => format!("At roundabout, take exit {}{onto}", self.exit.max(1)),
            FINISH => "Arrive at destination".into(),
            _ => String::new(),
        };
        if let Some(d) = self.car.as_ref().and_then(|c| c.destination.as_ref())
            && !text.contains(d)
            && self.sign != FINISH
        {
            format!("{text} toward {d}")
        } else {
            text
        }
    }
}

/// Sign fields shared by CLI and future car API steps. Empty values are omitted.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CarStep {
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    #[serde(skip)]
    pub leaving: bool,
    #[serde(skip)]
    pub merge: bool,
}

fn label(s: &str) -> Option<String> {
    let parts: Vec<_> = s.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join(" / "))
}

fn car_sign(g: &Graph, de: u32) -> CarStep {
    let way = g.edge_way((de >> 1) as usize);
    let mut info = CarStep {
        ref_: label(g.name(g.way_of(de).ref_)),
        ..CarStep::default()
    };
    if let Ok(i) = g.car_signs.binary_search_by_key(&way, |s| s.way) {
        let s = &g.car_signs[i];
        info.destination = label(
            &[g.name(s.destination_ref), g.name(s.destination)]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(";"),
        );
        info.exit = label(g.name(s.junction_ref));
    }
    info
}

fn car_name(g: &Graph, de: u32) -> String {
    let w = g.way_of(de);
    let sign = car_sign(g, de);
    let name = label(g.name(w.name));
    let road = if w.rc() == RoadClass::Motorway && w.link == 0 {
        sign.ref_.or(name)
    } else {
        name.or(sign.ref_)
    };
    road.or_else(|| (w.link != 0).then_some(sign.destination).flatten()).unwrap_or_default()
}

/// A forward fork between motorway or ramp branches, excluding turns back,
/// duplicate arms to the same junction, and branches the car cannot take.
pub fn car_fork(g: &Graph, m: &Metric, r: &Route, k: usize) -> Option<i32> {
    if k == 0 {
        return None;
    }
    let p = &r.pieces[k];
    let prev = &r.pieces[k - 1];
    let w = g.way_of(p.de);
    if w.link == 0 && w.rc() != RoadClass::Motorway {
        return None;
    }
    let at = p.pts[0];
    let heading = orientation(prev.pts[prev.pts.len() - 2], at);
    let d = delta(at, p.pts[1], heading);
    if d.abs() > 0.8 {
        return None;
    }
    g.out_arcs(g.tail(p.de)).iter().find_map(|&a| {
        let aw = g.way_of(a);
        if a == p.de
            || a == prev.de ^ 1
            || g.head(a) == g.head(p.de)
            || aw.link != w.link
            || aw.road_class != w.road_class
            || !m.usable(a)
            || !m.turn(prev.de, a).is_finite()
        {
            return None;
        }
        let other = delta(at, second_point(g, a), heading);
        (other.abs() <= 0.8 && (other - d).abs() > 0.01).then_some(if other < d { KEEP_LEFT } else { KEEP_RIGHT })
    })
}

/// Facts at the start of a piece, also exposed by the CLI for the steps audit.
pub fn car_step(g: &Graph, r: &Route, k: usize) -> CarStep {
    let p = &r.pieces[k];
    let w = g.way_of(p.de);
    let mut info = car_sign(g, p.de);
    if k == 0 {
        info.exit = None;
        return info;
    }
    let prev = &r.pieces[k - 1];
    let pw = g.way_of(prev.de);
    info.leaving = pw.rc() == RoadClass::Motorway && pw.link == 0 && w.link != 0;
    info.merge = pw.link != 0 && w.link == 0 && w.rc() == RoadClass::Motorway;
    if info.leaving {
        let node = g.node_osm[g.tail(p.de) as usize];
        let exit = g.car_exits.binary_search_by_key(&node, |e| e.node).ok().map(|i| &g.car_exits[i]);
        // A geometry-only exit on the approach belongs to this departure,
        // only if the route actually passed its point. Prefer the last one.
        let exit = exit.or_else(|| {
            let index = g.car_exit_index.get_or_init(|| {
                let mut index: Vec<_> = (0..g.car_exits.len()).filter(|&i| g.car_exits[i].point != graph::NONE).collect();
                index.sort_unstable_by_key(|&i| (g.car_exits[i].location, i));
                index
            });
            let edge = prev.de >> 1;
            let start = index.partition_point(|&i| g.car_exits[i].location < edge);
            index[start..]
                .iter()
                .map(|&i| &g.car_exits[i])
                .take_while(|e| e.location == edge)
                .filter_map(|e| {
                    let pt = g.edge_points(e.location as usize).get(e.point as usize)?;
                    let xy = [crate::geo::to_deg(pt[0]), crate::geo::to_deg(pt[1])];
                    prev.pts.iter().position(|p| *p == xy).map(|i| (i, e))
                })
                .max_by_key(|(i, _)| *i)
                .map(|(_, e)| e)
        });
        if let Some(e) = exit {
            info.exit = label(g.name(e.ref_)).or(info.exit);
            if info.destination.is_none() {
                info.destination = label(g.name(e.name));
            }
        }
    } else {
        info.exit = None;
    }
    info
}

/// GraphHopper's orientation: radians, east 0, counterclockwise positive (left).
fn orientation(a: [f64; 2], b: [f64; 2]) -> f64 {
    let shrink = ((a[1] + b[1]) / 2.0).to_radians().cos();
    (b[1] - a[1]).atan2(shrink * crate::geo::longitude_delta(a[0], b[0]))
}

fn align(base: f64, o: f64) -> f64 {
    use std::f64::consts::PI;
    if base >= 0.0 {
        if o < -PI + base { o + 2.0 * PI } else { o }
    } else if o > PI + base {
        o - 2.0 * PI
    } else {
        o
    }
}

fn delta(prev: [f64; 2], p: [f64; 2], prev_orientation: f64) -> f64 {
    align(prev_orientation, orientation(prev, p)) - prev_orientation
}

fn sign_of(prev: [f64; 2], p: [f64; 2], prev_orientation: f64) -> i32 {
    let d = delta(prev, p, prev_orientation);
    let a = d.abs();
    if a < 0.2 {
        CONTINUE_ON_STREET
    } else if a < 0.8 {
        if d > 0.0 { TURN_SLIGHT_LEFT } else { TURN_SLIGHT_RIGHT }
    } else if a < 1.8 {
        if d > 0.0 { TURN_LEFT } else { TURN_RIGHT }
    } else if d > 0.0 {
        TURN_SHARP_LEFT
    } else {
        TURN_SHARP_RIGHT
    }
}

fn same_name(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && a == b
}

fn name_of(g: &Graph, m: &Metric, de: u32) -> std::borrow::Cow<'static, str> {
    if m.is_car() {
        car_name(g, de).into()
    } else {
        g.name(g.way_of(de).name).into()
    }
}

/// The second point of a direction's line: what its orientation is judged by.
fn second_point(g: &Graph, de: u32) -> [f64; 2] {
    let pts = g.edge_points((de >> 1) as usize);
    let p = if de & 1 == 0 { pts[1] } else { pts[pts.len() - 2] };
    [crate::geo::to_deg(p[0]), crate::geo::to_deg(p[1])]
}

/// GraphHopper's getSpeed: the posted speed, or the rider's speed.
fn speed(g: &Graph, m: &Metric, de: u32) -> f64 {
    if let Some(s) = g.way_of(de).maxspeed(de & 1 == 1) {
        return s as f64;
    }
    let secs = m.seconds(de) as f64;
    if secs.is_finite() && secs > 0.0 {
        g.edge_len((de >> 1) as usize) as f64 / secs * 3.6
    } else {
        0.0
    }
}

fn lanes(g: &Graph, de: u32) -> i32 {
    let l = g.way_of(de).lanes;
    if l == 0 { 1 } else { l as i32 }
}

struct Junction<'a> {
    g: &'a Graph,
    m: &'a Metric<'a>,
    cur: u32,
    prev: u32,
    allowed: Vec<u32>,
    visible: usize,
}

impl Junction<'_> {
    fn new<'a>(g: &'a Graph, m: &'a Metric<'a>, cur: u32, prev: u32, prev_node: Option<u32>, base: u32, adj: Option<u32>) -> Junction<'a> {
        let mut allowed = Vec::new();
        let mut visible = 0;
        for &arc in g.out_arcs(base) {
            let e = arc >> 1;
            if e == cur >> 1 || e == prev >> 1 {
                continue;
            }
            let h = g.head(arc);
            if Some(h) == prev_node || Some(h) == adj {
                continue;
            }
            if m.usable(arc) && m.turn(prev, arc).is_finite() {
                allowed.push(arc);
                visible += 1;
            } else if m.usable(arc) || m.usable(arc ^ 1) {
                visible += 1;
            }
        }
        Junction {
            g,
            m,
            cur,
            prev,
            allowed,
            visible,
        }
    }

    fn slower_by(&self, factor: f64) -> bool {
        let tmp = speed(self.g, self.m, self.cur);
        let path = speed(self.g, self.m, self.prev);
        if (path - tmp).abs() >= 1.0 {
            return false;
        }
        let max = self.allowed.iter().map(|&a| speed(self.g, self.m, a)).fold(-1.0, f64::max);
        (max * factor).round() < path.round()
    }

    fn same_class(&self, a: u32, b: u32) -> bool {
        let (wa, wb) = (self.g.way_of(a), self.g.way_of(b));
        wa.road_class == wb.road_class && wa.link == wb.link
    }

    fn leaving_current_street(&self, prev_name: &str, name: &str) -> bool {
        if same_name(name, prev_name) {
            return false;
        }
        let change = !self.same_class(self.prev, self.cur);
        for &a in &self.allowed {
            let n = name_of(self.g, self.m, a);
            if same_name(prev_name, &n) || (change && self.same_class(self.prev, a)) {
                return true;
            }
            if same_name(name, &n) || (change && self.same_class(self.cur, a)) {
                return true;
            }
        }
        false
    }

    fn merged_or_split(&self, base: u32) -> bool {
        let (g, m) = (self.g, self.m);
        let name = name_of(g, m, self.cur);
        let rc = g.way_of(self.cur).road_class;
        if !same_name(&name, &name_of(g, m, self.prev)) || rc != g.way_of(self.prev).road_class {
            return false;
        }
        let mut other = None;
        for &arc in g.out_arcs(base) {
            let e = arc >> 1;
            if e != self.cur >> 1
                && e != self.prev >> 1
                && g.way_of(arc).road_class == rc
                && same_name(&name, &name_of(g, m, arc))
                && (m.usable(arc) || m.usable(arc ^ 1))
            {
                if other.is_some() {
                    return false;
                }
                other = Some(arc);
            }
        }
        let Some(o) = other else { return false };
        if m.usable(self.cur ^ 1) {
            if m.usable(self.prev ^ 1) || !m.usable(o) || m.usable(o ^ 1) {
                return false;
            }
            (lanes(g, self.prev) + lanes(g, o) - lanes(g, self.cur)).abs() <= 1
        } else {
            if !m.usable(self.prev ^ 1) || m.usable(o) || !m.usable(o ^ 1) {
                return false;
            }
            lanes(g, self.prev) - (lanes(g, self.cur) + lanes(g, o)) <= 1
        }
    }
}

#[derive(Clone, Copy)]
struct TurnQuery<'a> {
    cur: &'a Piece,
    prev: &'a Piece,
    prev_node: Option<u32>,
    base: u32,
    adj: Option<u32>,
    prev_name: &'a str,
    prev_pt: [f64; 2],
    prev_orientation: f64,
}

/// GraphHopper's getTurn: the sign of the turn at a junction, or IGNORE when
/// following the way is the obvious thing to do.
fn get_turn(g: &Graph, m: &Metric, q: &TurnQuery<'_>) -> i32 {
    let TurnQuery {
        cur,
        prev,
        prev_node,
        base,
        adj,
        prev_name,
        prev_pt,
        prev_orientation,
    } = *q;
    if cur.de >> 1 == prev.de >> 1 {
        return U_TURN_UNKNOWN;
    }
    let name = name_of(g, m, cur.de);
    let point = cur.pts[1];
    let sign = sign_of(prev_pt, point, prev_orientation);
    let j = Junction::new(g, m, cur.de, prev.de, prev_node, base, adj);
    let merged = j.merged_or_split(base);
    if j.allowed.is_empty() {
        if sign.abs() > 1 && j.visible >= 1 && !merged {
            return sign;
        }
        return IGNORE;
    }
    if sign.abs() > 1 {
        if (same_name(&name, prev_name) && j.slower_by(2.0)) || merged {
            return IGNORE;
        }
        return sign;
    }
    let slower = j.slower_by(1.0);
    let d = delta(prev_pt, point, prev_orientation);
    let (w, pw) = (g.way_of(cur.de), g.way_of(prev.de));
    let same_road = same_name(&name, prev_name);
    let is_major = |rc: RoadClass| {
        matches!(
            rc,
            RoadClass::Motorway | RoadClass::Trunk | RoadClass::Primary | RoadClass::Secondary | RoadClass::Tertiary
        )
    };
    let other = j
        .allowed
        .iter()
        .copied()
        .filter(|&a| sign_of(prev_pt, second_point(g, a), prev_orientation).abs() <= 1)
        .min_by(|&a, &b| {
            let (wa, wb) = (g.way_of(a), g.way_of(b));
            let same_a = wa.road_class == pw.road_class && wa.link == pw.link;
            let same_b = wb.road_class == pw.road_class && wb.link == pw.link;
            same_b.cmp(&same_a).then_with(|| {
                let da = delta(prev_pt, second_point(g, a), prev_orientation).abs();
                let db = delta(prev_pt, second_point(g, b), prev_orientation).abs();
                da.total_cmp(&db)
            })
        });
    if let Some(o) = other
        && (!same_road || same_name(&name_of(g, m, o), prev_name) || !slower)
    {
        let ow = g.way_of(o);
        let rc = w.rc();
        let leaving_named_street = !same_road && same_name(&name_of(g, m, o), prev_name);
        if !leaving_named_street
            && is_major(rc)
            && w.road_class == pw.road_class
            && w.link == pw.link
            && (ow.road_class != pw.road_class || ow.link != pw.link)
            && (ow.link != 0 || ow.road_class > pw.road_class)
        {
            return IGNORE;
        }
        // Staying on a named major road across an OSM class shift (e.g. primary <-> trunk)
        // past a minor side street or link ramp is not a fork.
        if same_road && w.link == 0 && pw.link == 0 && is_major(rc) && is_major(pw.rc()) && (ow.link != 0 || !is_major(ow.rc())) {
            return IGNORE;
        }
        let od = delta(prev_pt, second_point(g, o), prev_orientation);
        if d.abs() < 0.1 && od.abs() > 0.15 && same_road {
            return IGNORE;
        }
        return if od < d { KEEP_LEFT } else { KEEP_RIGHT };
    }
    if !slower && !merged && (d.abs() > 0.6 || j.leaving_current_street(prev_name, &name)) {
        return sign;
    }
    IGNORE
}

/// Collapse only short, unnamed footway instructions around tagged crosswalks.
/// The 120 m corridor includes island links and approaches; a long path, a
/// second road, a backward leg, or a turn after the last crosswalk ends it.
fn merge_crossings(g: &Graph, r: &Route, raw: Vec<Instr>) -> Vec<Instr> {
    let pieces: Vec<_> = raw
        .iter()
        .map(|s| {
            let a = r.piece_first.partition_point(|&i| i < s.from);
            let b = r.piece_first.partition_point(|&i| i < s.to);
            a..b
        })
        .collect();
    let eligible = |i: usize| {
        let s = &raw[i];
        s.ferry.is_none()
            && s.sign != FINISH
            && s.name.is_empty()
            && s.distance > 0.0
            && s.distance < 40.0
            && !pieces[i].is_empty()
            && pieces[i].clone().all(|k| {
                let p = &r.pieces[k];
                let w = g.way_of(p.de);
                (w.rc() == RoadClass::Footway || w.has2(graph::W2_CROSSING))
                    && !w.has(graph::W_FERRY | graph::W_ROUNDABOUT)
                    && w.name == 0
                    && g.edge_len((p.de >> 1) as usize) < 40.0
            })
    };
    let tagged = |i: usize| pieces[i].clone().any(|k| g.way_of(r.pieces[k].de).has2(graph::W2_CROSSING));
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        if !eligible(i) {
            out.push(raw[i].clone());
            i += 1;
            continue;
        }
        let start = i;
        while i < raw.len() && eligible(i) {
            i += 1;
        }
        let end = i;
        // A departure, even another short footway, keeps its own instruction.
        let Some(last_crossing) = (start..end).rfind(|&j| tagged(j)) else {
            out.extend_from_slice(&raw[start..end]);
            continue;
        };
        let stop = last_crossing + 1;
        let length: f64 = raw[start..stop].iter().map(|s| s.distance).sum();
        let mut road = None;
        let mut conflict = false;
        let mut axis = None;
        for range in &pieces[start..stop] {
            for k in range.clone() {
                let p = &r.pieces[k];
                if !g.way_of(p.de).has2(graph::W2_CROSSING) {
                    continue;
                }
                let heading = orientation(p.pts[0], *p.pts.last().unwrap());
                axis.get_or_insert(heading);
                for node in [p.tail_real.then(|| g.tail(p.de)), p.head_real.then(|| g.head(p.de))].into_iter().flatten() {
                    for &arc in g.out_arcs(node) {
                        let w = g.way_of(arc);
                        if w.rc().is_path() || w.has(graph::W_FERRY) || w.name == 0 || (g.car_roads && w.is_car_only_non_trunk()) {
                            continue;
                        }
                        // A street met along its length is not the street crossed.
                        let angle = align(heading, orientation(g.coord(node), second_point(g, arc))) - heading;
                        if angle.sin().abs() < std::f64::consts::FRAC_1_SQRT_2 {
                            continue;
                        }
                        let name = g.name(w.name);
                        if road.is_some_and(|old| old != name) {
                            conflict = true;
                        }
                        road = Some(name);
                    }
                }
            }
        }
        // Small sideways island links are fine; no leg may double back.
        let forward = axis.is_some_and(|axis| {
            (start..stop).all(|j| {
                pieces[j].clone().all(|k| {
                    let p = &r.pieces[k];
                    let angle = align(axis, orientation(p.pts[0], *p.pts.last().unwrap())) - axis;
                    angle.cos() >= -0.1
                })
            })
        });
        let Some(road) = road else {
            out.extend_from_slice(&raw[start..end]);
            continue;
        };
        if stop - start < 2 || length > 120.0 || conflict || !forward {
            out.extend_from_slice(&raw[start..end]);
            continue;
        }
        let mut merged = raw[start].clone();
        merged.crossing = true;
        merged.name = road.to_string();
        merged.distance = length;
        merged.time = raw[start..stop].iter().map(|s| s.time).sum();
        merged.to = raw[stop - 1].to;
        merged.via = raw[start..stop].iter().flat_map(|s| [s.from, s.to]).collect();
        // The net crossing direction describes the manoeuvre, not island bends.
        merged.sign = if merged.from == 0 {
            CONTINUE_ON_STREET
        } else {
            sign_of(
                r.coords[merged.from],
                r.coords[merged.to],
                orientation(r.coords[merged.from - 1], r.coords[merged.from]),
            )
        };
        out.push(merged);
        out.extend_from_slice(&raw[stop..end]);
    }
    out
}

/// The route's steps, told without a no-length piece where it starts or
/// ends on a junction (`route::steps_view`). The first step still starts at
/// the line's first point and the last ends at its last, and a drive's wait
/// at a finishing junction stays in the steps' time.
pub fn instructions(g: &Graph, m: &Metric, r: &Route) -> Vec<Instr> {
    let Some(v) = crate::route::steps_view(r) else {
        return steps(g, m, r);
    };
    let mut out = steps(g, m, &v);
    let dropped = r.pieces.iter().map(|p| p.secs).sum::<f64>() - v.pieces.iter().map(|p| p.secs).sum::<f64>();
    if let Some(first) = out.first_mut() {
        first.from = 0;
    }
    if let [.., last, _] = &mut out[..] {
        last.to = r.coords.len() - 1;
        last.time += dropped;
    }
    out
}

fn ring_way_eligible(g: &Graph, m: &Metric, de: u32) -> bool {
    if !m.usable(de) {
        return false;
    }
    let w = g.way_of(de);
    !w.has(graph::W_FERRY) && w.link == 0 && !w.rc().is_path() && !matches!(w.rc(), RoadClass::Motorway | RoadClass::Service | RoadClass::Track)
}

fn has_oneway_touch(g: &Graph, m: &Metric, de: u32) -> bool {
    if !m.usable(de ^ 1) {
        return true;
    }
    for v in [g.tail(de), g.head(de)] {
        for &a in g.out_arcs(v) {
            if a >> 1 != de >> 1 && m.usable(a) && !m.usable(a ^ 1) {
                return true;
            }
        }
    }
    false
}

fn edge_end_orientation(g: &Graph, de: u32) -> f64 {
    let pts = g.edge_points((de >> 1) as usize);
    let (a, b) = if de & 1 == 0 {
        (pts[pts.len() - 2], pts[pts.len() - 1])
    } else {
        (pts[1], pts[0])
    };
    orientation(
        [crate::geo::to_deg(a[0]), crate::geo::to_deg(a[1])],
        [crate::geo::to_deg(b[0]), crate::geo::to_deg(b[1])],
    )
}

/// Detect a compact, smooth, predominantly one-way traffic circle in the graph
/// when OSM omits `junction=roundabout` / `junction=circular` on all or part of
/// the ring (e.g. urban glorietas, partially tagged roundabouts, or rings with
/// partial `oneway=alternating` segments).
/// Strict geometric and topological checks exclude rectangular city blocks,
/// signalized square gyratories, two-way loops, cul-de-sacs, motorway ramps,
/// and long ring roads.
fn trace_untagged_ring(g: &Graph, m: &Metric, start_de: u32) -> Option<Vec<u32>> {
    const MAX_RING_EDGES: usize = 48;
    const MIN_RING_LEN_M: f64 = 45.0;
    const MAX_RING_LEN_M: f64 = 500.0;
    const MIN_ONEWAY_SHARE: f64 = 0.40;
    const MIN_CIRCULARITY: f64 = 0.72;

    if !ring_way_eligible(g, m, start_de) {
        return None;
    }
    let expected = if g.way_of(start_de).has3(graph::W3_LEFT_HAND) { -1.0 } else { 1.0 };
    let start_node = g.tail(start_de);
    let mut edges = vec![start_de];
    let mut visited_nodes = vec![start_node];
    let start_len = g.edge_len((start_de >> 1) as usize) as f64;
    let mut len = start_len;
    let mut oneway_len = if !m.usable(start_de ^ 1) { start_len } else { 0.0 };
    if len > MAX_RING_LEN_M {
        return None;
    }
    let mut cur = start_de;
    loop {
        let v = g.head(cur);
        if v == start_node {
            break;
        }
        if edges.len() >= MAX_RING_EDGES || visited_nodes.contains(&v) {
            return None;
        }
        visited_nodes.push(v);
        let cur_end = edge_end_orientation(g, cur);
        let v_pt = g.coord(v);
        let cw = g.way_of(cur);
        let mut best: Option<(u32, f64, bool, bool)> = None;
        for &a in g.out_arcs(v) {
            if a == cur ^ 1 || !ring_way_eligible(g, m, a) || !m.turn(cur, a).is_finite() {
                continue;
            }
            let signed = delta(v_pt, second_point(g, a), cur_end) * expected;
            if !(-0.22..=1.05).contains(&signed) {
                continue;
            }
            let aw = g.way_of(a);
            let same_cls = aw.road_class == cw.road_class;
            let same_nm = cw.name != 0 && aw.name == cw.name;
            let better = match best {
                None => true,
                Some((_, bs, bcls, bnm)) => {
                    if (signed - bs).abs() > 0.05 {
                        signed > bs
                    } else {
                        (same_nm, same_cls, signed) > (bnm, bcls, bs)
                    }
                }
            };
            if better {
                best = Some((a, signed, same_cls, same_nm));
            }
        }
        let (next, _, _, _) = best?;
        let step_len = g.edge_len((next >> 1) as usize) as f64;
        len += step_len;
        if !m.usable(next ^ 1) {
            oneway_len += step_len;
        }
        if len > MAX_RING_LEN_M {
            return None;
        }
        edges.push(next);
        cur = next;
    }
    if len < MIN_RING_LEN_M || oneway_len < len * MIN_ONEWAY_SHARE {
        return None;
    }

    // Collect closed polyline points (invariant to degree-2 edge splits).
    let mut pts: Vec<[f64; 2]> = Vec::new();
    let mut push_pt = |p: &[i32; 2]| {
        let xy = [crate::geo::to_deg(p[0]), crate::geo::to_deg(p[1])];
        if pts.last().is_none_or(|&prev| (prev[0] - xy[0]).abs() > 1e-9 || (prev[1] - xy[1]).abs() > 1e-9) {
            pts.push(xy);
        }
    };
    for &de in &edges {
        let raw = g.edge_points((de >> 1) as usize);
        if de & 1 == 0 {
            for p in raw {
                push_pt(p);
            }
        } else {
            for p in raw.iter().rev() {
                push_pt(p);
            }
        }
    }
    if pts.len() >= 2 && (pts[0][0] - pts[pts.len() - 1][0]).abs() <= 1e-9 && (pts[0][1] - pts[pts.len() - 1][1]).abs() <= 1e-9 {
        pts.pop();
    }
    if pts.len() < 6 {
        return None;
    }

    // Check smooth consistent curvature (no sharp corners like rectangular blocks)
    // and simple 360-degree winding.
    let n = pts.len();
    let mut total_turn = 0.0;
    for i in 0..n {
        let prev = pts[(i + n - 1) % n];
        let at = pts[i];
        let next = pts[(i + 1) % n];
        let o_in = orientation(prev, at);
        let bend = delta(at, next, o_in);
        let signed = bend * expected;
        if !(-0.25..=1.05).contains(&signed) {
            return None;
        }
        total_turn += bend;
    }
    if (total_turn - expected * std::f64::consts::TAU).abs() > 0.35 {
        return None;
    }

    // Check circularity (isoperimetric quotient 4*pi*A / P^2) in local metres.
    let lat0 = pts.iter().map(|p| p[1]).sum::<f64>() / n as f64;
    let lon0 = pts[0][0];
    let cos_lat = lat0.to_radians().cos();
    let mut area2 = 0.0;
    let mut perim = 0.0;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        let ax = crate::geo::longitude_delta(lon0, a[0]) * cos_lat * 111_320.0;
        let ay = (a[1] - lat0) * 111_320.0;
        let bx = crate::geo::longitude_delta(lon0, b[0]) * cos_lat * 111_320.0;
        let by = (b[1] - lat0) * 111_320.0;
        area2 += ax * by - bx * ay;
        perim += (bx - ax).hypot(by - ay);
    }
    let area = 0.5 * area2;
    if area * expected <= 0.0 || perim < MIN_RING_LEN_M || perim > MAX_RING_LEN_M {
        return None;
    }
    let circularity = 4.0 * std::f64::consts::PI * area.abs() / (perim * perim);
    if circularity < MIN_CIRCULARITY {
        return None;
    }

    // Require at least 3 distinct external road arms connected at >= 3 ring junctions
    // (excludes cul-de-sac loops and 2-arm boulevard islands).
    let mut ext_edges: Vec<u32> = Vec::new();
    let mut arm_nodes: usize = 0;
    for &v in &visited_nodes {
        let mut has_arm = false;
        for &arc in g.out_arcs(v) {
            if edges.contains(&arc) || edges.contains(&(arc ^ 1)) {
                continue;
            }
            if !m.usable(arc) && !m.usable(arc ^ 1) {
                continue;
            }
            let aw = g.way_of(arc);
            if aw.rc().is_path() || matches!(aw.rc(), RoadClass::Service | RoadClass::Track) {
                continue;
            }
            let e = arc >> 1;
            if !ext_edges.contains(&e) {
                ext_edges.push(e);
            }
            has_arm = true;
        }
        if has_arm {
            arm_nodes += 1;
        }
    }
    if ext_edges.len() < 3 || arm_nodes < 3 {
        return None;
    }

    Some(edges)
}

fn untagged_roundabout_edges(g: &Graph, m: &Metric, r: &Route) -> Vec<u32> {
    let mut rings: Vec<u32> = Vec::new();
    let mut checked: Vec<u32> = Vec::new();
    for p in &r.pieces {
        if g.way_of(p.de).has(graph::W_ROUNDABOUT)
            || !ring_way_eligible(g, m, p.de)
            || g.edge_len((p.de >> 1) as usize) as f64 > 500.0
            || !has_oneway_touch(g, m, p.de)
            || rings.contains(&p.de)
            || checked.contains(&p.de)
        {
            continue;
        }
        checked.push(p.de);
        if let Some(cycle) = trace_untagged_ring(g, m, p.de) {
            for de in cycle {
                if !rings.contains(&de) {
                    rings.push(de);
                }
                if !checked.contains(&de) {
                    checked.push(de);
                }
            }
        }
    }
    rings
}

fn steps(g: &Graph, m: &Metric, r: &Route) -> Vec<Instr> {
    let untagged_rings = untagged_roundabout_edges(g, m, r);
    let is_ring_dir = |de: u32| g.way_of(de).has(graph::W_ROUNDABOUT) || untagged_rings.contains(&de);
    let is_ring_edge = |de: u32| g.way_of(de).has(graph::W_ROUNDABOUT) || untagged_rings.contains(&de) || untagged_rings.contains(&(de ^ 1));
    let mut out: Vec<Instr> = Vec::new();
    let mut prev_name = String::new();
    let mut prev_instr_name = String::new();
    let mut prev_orientation = f64::NAN;
    let mut prev_instr_prev_orientation = f64::NAN;
    let mut prev_in_roundabout = false;
    let mut prev_in_ferry = false;
    let mut prev_pt = [0.0, 0.0];
    let mut double_prev = [0.0, 0.0];
    for (k, p) in r.pieces.iter().enumerate() {
        let wi = g.way_of(p.de);
        let name = name_of(g, m, p.de).into_owned();
        let car = m.is_car().then(|| car_step(g, r, k));
        let roundabout = is_ring_dir(p.de);
        let ferry = wi.has(graph::W_FERRY);
        let from = r.piece_first[k];
        let base = g.tail(p.de);
        let adj = p.head_real.then(|| g.head(p.de));
        let prev_node = if k >= 1 && r.pieces[k - 1].tail_real {
            Some(g.tail(r.pieces[k - 1].de))
        } else {
            None
        };
        if ferry || prev_in_ferry {
            // A crossing may span several ways. Its bends are not turns.
            if k == 0 || ferry != prev_in_ferry {
                out.push(Instr {
                    sign: if ferry { FERRY } else { CONTINUE_ON_STREET },
                    name: name.clone(),
                    distance: 0.0,
                    time: 0.0,
                    from,
                    to: from,
                    exit: 0,
                    ferry: Some(if ferry { Ferry::Board } else { Ferry::Leave }),
                    crossing: false,
                    via: Vec::new(),
                    car: None,
                });
            }
            prev_instr_prev_orientation = f64::NAN;
            prev_instr_name.clear();
            prev_name = name;
        } else if k == 0 && !roundabout {
            out.push(Instr {
                sign: CONTINUE_ON_STREET,
                name: name.clone(),
                distance: 0.0,
                time: 0.0,
                from,
                to: from,
                exit: 0,
                ferry: None,
                crossing: false,
                via: Vec::new(),
                car: None,
            });
            prev_name = name;
        } else if roundabout {
            if !prev_in_roundabout {
                let mut ins = Instr {
                    sign: USE_ROUNDABOUT,
                    name: name.clone(),
                    distance: 0.0,
                    time: 0.0,
                    from,
                    to: from,
                    exit: 0,
                    ferry: None,
                    crossing: false,
                    via: Vec::new(),
                    car: None,
                };
                prev_instr_prev_orientation = prev_orientation;
                if k > 0 {
                    let in_orient = orientation(double_prev, prev_pt);
                    // An exit at the node where the roundabout was entered:
                    // a way out other than back the way the route came (including
                    // an opposing split carriageway leaving the entry vertex),
                    // even when it came from partway along it.
                    let back = r.pieces[k - 1].de ^ 1;
                    if g.out_arcs(base).iter().any(|&a| {
                        a != back
                            && Some(g.head(a)) != prev_node
                            && m.usable(a)
                            && (!m.is_car() || m.turn(back ^ 1, a).is_finite())
                            && !is_ring_edge(a)
                            && delta(prev_pt, second_point(g, a), in_orient).abs() < 2.4
                    }) {
                        ins.exit += 1;
                    }
                    prev_orientation = in_orient;
                } else {
                    prev_orientation = orientation(p.pts[0], p.pts[1]);
                    prev_name = name.clone();
                }
                out.push(ins);
            }
            // Each node passed with a way out the traveller may take is an
            // exit (GraphHopper counts only edges its weighting can use): an
            // entry-only slip road isn't one.
            if let Some(a) = adj
                && g.out_arcs(a)
                    .iter()
                    .any(|&arc| m.usable(arc) && (!m.is_car() || m.turn(p.de, arc).is_finite()) && !is_ring_edge(arc))
            {
                out.last_mut().unwrap().exit += 1;
            }
        } else if prev_in_roundabout {
            let last = out.last_mut().unwrap();
            last.name = name.clone();
            if last.exit == 0 {
                last.exit = 1;
            }
            prev_instr_prev_orientation = prev_orientation;
            prev_orientation = orientation(prev_pt, p.pts[1]);
            prev_instr_name = prev_name.clone();
            prev_name = name;
        } else {
            let prev = &r.pieces[k - 1];
            prev_orientation = orientation(double_prev, prev_pt);
            let mut sign = get_turn(
                g,
                m,
                &TurnQuery {
                    cur: p,
                    prev,
                    prev_node,
                    base,
                    adj,
                    prev_name: &prev_name,
                    prev_pt,
                    prev_orientation,
                },
            );
            if let Some(c) = &car {
                if c.merge && !matches!(sign, KEEP_LEFT | KEEP_RIGHT) {
                    sign = CONTINUE_ON_STREET;
                }
                if c.leaving && sign == IGNORE {
                    sign = sign_of(prev_pt, p.pts[1], prev_orientation);
                }
                if sign == IGNORE
                    && c.destination.is_some()
                    && let Some(fork) = car_fork(g, m, r, k)
                {
                    sign = fork;
                }
            }
            if sign != IGNORE {
                let last = out.last().unwrap();
                let mut u_turn = None;
                if !prev_instr_prev_orientation.is_nan()
                    && last.distance < MAX_U_TURN_DISTANCE
                    && (sign < 0) == (last.sign < 0)
                    && matches!(sign.abs(), 1..=3)
                    && matches!(last.sign.abs(), 1..=3)
                    && m.usable(p.de) != m.usable(p.de ^ 1)
                    && same_name(&prev_instr_name, &name)
                {
                    let o = orientation(prev_pt, p.pts[1]);
                    let diff = (prev_instr_prev_orientation - o).abs();
                    if diff > std::f64::consts::PI * 0.9 && diff < std::f64::consts::PI * 1.1 {
                        u_turn = Some(if sign < 0 { U_TURN_LEFT } else { U_TURN_RIGHT });
                    }
                }
                if let Some(u) = u_turn {
                    let last = out.last_mut().unwrap();
                    last.sign = u;
                    last.name = name.clone();
                } else {
                    out.push(Instr {
                        sign,
                        name: name.clone(),
                        distance: 0.0,
                        time: 0.0,
                        from,
                        to: from,
                        exit: 0,
                        ferry: None,
                        crossing: false,
                        via: Vec::new(),
                        car: None,
                    });
                    prev_instr_prev_orientation = prev_orientation;
                    prev_instr_name = prev_name.clone();
                }
            }
            prev_name = name;
        }
        let last = out.last_mut().unwrap();
        if m.is_car() && last.ferry.is_none() && (last.from == from || prev_in_roundabout && !roundabout) {
            last.car = car;
        }
        last.distance += p.len;
        last.time += p.secs;
        last.to = from + p.pts.len() - 1;
        let n = p.pts.len();
        double_prev = p.pts[n - 2];
        prev_pt = p.pts[n - 1];
        prev_in_roundabout = roundabout;
        prev_in_ferry = ferry;
    }
    let end = r.coords.len().saturating_sub(1);
    out.push(Instr {
        sign: FINISH,
        name: String::new(),
        distance: 0.0,
        time: 0.0,
        from: end,
        to: end,
        exit: 0,
        ferry: None,
        crossing: false,
        via: Vec::new(),
        car: None,
    });
    if m.is_car() { out } else { merge_crossings(g, r, out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Heading east along a street, then leaving the junction at (0, 0).
    fn sign_to(to: [f64; 2]) -> i32 {
        let prev = [-0.001, 0.0];
        let at = [0.0, 0.0];
        sign_of(at, to, orientation(prev, at))
    }

    #[test]
    fn graphhopper_signs() {
        assert_eq!(sign_to([0.001, 0.0]), CONTINUE_ON_STREET);
        assert_eq!(sign_to([0.0, 0.001]), TURN_LEFT, "north from east is a left");
        assert_eq!(sign_to([0.0, -0.001]), TURN_RIGHT);
        assert_eq!(sign_to([0.001, 0.0005]), TURN_SLIGHT_LEFT);
        assert_eq!(sign_to([-0.001, -0.0002]), TURN_SHARP_RIGHT);
    }

    #[test]
    fn names_are_the_same_only_when_both_are_there() {
        assert!(same_name("Arsenal Street", "Arsenal Street"));
        assert!(!same_name("", ""));
        assert!(!same_name("Arsenal Street", "Grand Boulevard"));
    }
}
