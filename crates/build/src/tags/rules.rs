// Bike and foot access, priority, and width/duration parsing:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! Access rules, priorities, width/duration parsing, country defaults, and `way_info` construction.

use super::infra::{Side, Sidewalk, WithoutTracks, side_infra, side_oneway, side_value, sidewalks, track_held};
use super::speeds::{OpenBike, bike_speed, maxspeed};
use super::{
    BIKE_RESTRICTED, FOOT_RESTRICTED, INFRA_BY_DIRECTION, INFRA_NONE, INFRA_TRACK_HELD, INTENDED, ONEWAYS, QUIET, RoadClass, Tags, bike_infra_directions,
    first_value, has, is, is_bike_designated, traffic_level,
};
use sidewinder_core::graph::{
    FOOT_BWD, FOOT_FWD, NO_WIDTH, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_BRIDGE, W_FERRY, W_FOOT, W_ROUNDABOUT, W_TUNNEL, W2_AREA, W2_CROSSING, W2_CROSSING_MARKED,
    W2_CROSSING_SIGNALS, W2_CROSSING_UNMARKED, W2_LIT, W2_SIDEWALK, W3_ALLEY, W3_CLOSED, W3_FOOTWAY, W3_LEFT_HAND, W3_PEDESTRIAN, W3_PRIVATE, W3_WRONG_BWD,
    W3_WRONG_FWD, WF_BUS_BIKE, WF_CAR_FREE, WayInfo,
};

/// The lane count, when it's tagged (the total, both ways).
pub fn lanes(w: &(impl Tags + ?Sized)) -> Option<u8> {
    let t = w.tag("lanes")?.trim();
    let len = t.bytes().take_while(u8::is_ascii_digit).count();
    t[..len].parse::<u8>().ok().filter(|&n| n > 0)
}

/// The lanes for a street's traffic level, which counts them as on a two-way
/// street: every lane of a one-way carries the rider's direction, so two lanes
/// one way count as four, as Furth's tables read lanes per direction.
/// A divided road's carriageways are one-ways too, and count the same way.
pub fn traffic_lanes(w: &(impl Tags + ?Sized)) -> Option<u8> {
    let n = lanes(w)?;
    Some(if has(w, "oneway", ONEWAYS) { n.saturating_mul(2) } else { n })
}

pub fn is_roundabout(w: &(impl Tags + ?Sized)) -> bool {
    has(w, "junction", &["roundabout", "circular"])
}

// ---------------------------------------------------------------- GraphHopper's bike access
/// Highways GraphHopper's bike profile considers at all.
const BIKE_HIGHWAYS: &[&str] = &[
    "living_street",
    "steps",
    "cycleway",
    "path",
    "footway",
    "platform",
    "pedestrian",
    "track",
    "service",
    "residential",
    "unclassified",
    "road",
    "bridleway",
    "motorway",
    "motorway_link",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
];

/// Whether a bike may use the way at all (GraphHopper's getAccess).
pub fn bike_way_access(w: &(impl Tags + ?Sized)) -> bool {
    let hw = w.tag("highway").unwrap_or("");
    if hw == "busway" {
        return has(w, "bicycle", &["yes", "designated", "permissive"]);
    }
    if !BIKE_HIGHWAYS.contains(&hw) {
        return false;
    }
    if first_value(w, &["bicycle"]).is_some_and(|v| BIKE_RESTRICTED.contains(&v)) {
        return false;
    }
    if is(w, "bicycle", "dismount") {
        return true;
    }
    // A cycleway is for bikes, unless its general access closes it and
    // nothing opens it to bikes (`access=private`, no `bicycle=yes`), whereas
    // GraphHopper lets any cycleway through.
    if hw == "cycleway" {
        return first_value(w, &["bicycle"]).is_some_and(|v| INTENDED.contains(&v))
            || !first_value(w, &["access"]).is_some_and(|v| BIKE_RESTRICTED.contains(&v));
    }
    if let Some(v) = first_value(w, &["bicycle", "access"]) {
        if BIKE_RESTRICTED.contains(&v) {
            return false;
        }
        if INTENDED.contains(&v) {
            return true;
        }
    }
    !(hw == "motorway" || hw == "motorway_link" || is(w, "motorroad", "yes"))
}

/// Which ways along the way a bike may ride: (forward, backward), after oneways.
pub fn bike_directions(w: &(impl Tags + ?Sized)) -> (bool, bool) {
    let r = BIKE_RESTRICTED;
    let oneway = (has(w, "oneway", ONEWAYS) && !is(w, "oneway", "-1") && !has(w, "bicycle:backward", INTENDED))
        || (is(w, "oneway", "-1") && !has(w, "bicycle:forward", INTENDED))
        || has(w, "oneway:bicycle", ONEWAYS)
        || (has(w, "vehicle:backward", r) && !has(w, "bicycle:forward", INTENDED))
        || (has(w, "vehicle:forward", r) && !has(w, "bicycle:backward", INTENDED))
        || has(w, "bicycle:forward", r)
        || has(w, "bicycle:backward", r);
    // A contraflow lane or track lifts the one-way, however it's said: an
    // `opposite_*` value on any key, or a lane whose own `:oneway` runs
    // against the street's flow or both ways. GraphHopper also lifts it for
    // any `cycleway:both` (lanes with the flow on both sides of a one-way
    // street included) and lets a side's `:oneway=-1` reverse the whole
    // street; neither is what the tags say (docs/TAGS.md, Differences).
    let opp = &["opposite", "opposite_lane", "opposite_track", "opposite_share_busway"];
    let flow_back = is(w, "oneway", "-1") || is(w, "oneway:bicycle", "-1");
    let contraflow = |side: Side| match side_oneway(w, side) {
        Some("no") => true,
        Some("-1") => !flow_back,
        Some(v) => flow_back && ONEWAYS.contains(&v),
        None => false,
    };
    let lifted = is(w, "oneway:bicycle", "no")
        || ["cycleway", "cycleway:both", "cycleway:left", "cycleway:right"].iter().any(|k| has(w, k, opp))
        || [Side::Left, Side::Right]
            .into_iter()
            .any(|side| !matches!(side_value(w, side), "" | "no" | "separate") && contraflow(side));
    if (oneway || is_roundabout(w)) && !lifted {
        let backward = flow_back || has(w, "vehicle:forward", r) || has(w, "bicycle:forward", r);
        if backward { (false, true) } else { (true, false) }
    } else {
        (true, true)
    }
}

/// Highways GraphHopper lets someone on foot use (FootAccessParser).
const FOOT_HIGHWAYS: &[&str] = &[
    "footway",
    "path",
    "steps",
    "pedestrian",
    "living_street",
    "track",
    "residential",
    "service",
    "platform",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
    "cycleway",
    "unclassified",
    "road",
    "bridleway",
];

/// GraphHopper's foot access (FootAccessParser): which ways along the way
/// someone on foot may go, (forward, backward), or None when not at all.
pub fn foot_access(w: &(impl Tags + ?Sized)) -> Option<(bool, bool)> {
    let hw = w.tag("highway")?;
    if hw == "via_ferrata" || (hw == "busway" && !has(w, "foot", &["yes", "designated", "permissive"])) {
        return None;
    }
    // Directional foot tags override general foot/access values independently.
    // As in GraphHopper's foot parser, any intended semicolon item wins.
    let permission = |value: &str| {
        if value.split(';').any(|v| INTENDED.contains(&v.trim())) {
            Some(true)
        } else if value.split(';').any(|v| FOOT_RESTRICTED.contains(&v.trim())) {
            Some(false)
        } else {
            None
        }
    };
    let allowed = ["foot", "access"]
        .iter()
        .find_map(|k| w.tag(k))
        .and_then(permission)
        .unwrap_or_else(|| sidewalks(w).contains(&Sidewalk::OnRoad) || (FOOT_HIGHWAYS.contains(&hw) && !is(w, "motorroad", "yes")));
    // GraphHopper reads a way's own oneway on foot only on steps. Sidewinder reads
    // it on footways too: there the traffic is walkers, as at a border's
    // inspection lanes. Not on paths (often a mountain bike's direction) or
    // pedestrian streets (their delivery traffic's).
    let walkers_oneway = matches!(hw, "steps" | "footway") && has(w, "oneway", ONEWAYS) && !is(w, "oneway:foot", "no");
    let one_way = has(w, "oneway:foot", ONEWAYS) || walkers_oneway;
    let reverse = is(w, "oneway:foot", "-1") || (walkers_oneway && !has(w, "oneway:foot", ONEWAYS) && is(w, "oneway", "-1"));
    let forward = w.tag("foot:forward").and_then(permission).unwrap_or(allowed && (!one_way || !reverse));
    let backward = w.tag("foot:backward").and_then(permission).unwrap_or(allowed && (!one_way || reverse));
    (forward || backward).then_some((forward, backward))
}

/// Stack-allocated weight -> priority-code map (at most a handful of distinct weights).
struct PriorityMap {
    entries: [(u32, i32); 8],
    len: usize,
}

impl PriorityMap {
    fn new() -> Self {
        let mut entries = [(0, 0); 8];
        entries[0] = (0, UNCHANGED);
        Self { entries, len: 1 }
    }

    fn put(&mut self, k: u32, c: i32) {
        if let Some(e) = self.entries[..self.len].iter_mut().find(|e| e.0 == k) {
            e.1 = c;
            return;
        }
        assert!(self.len < self.entries.len(), "PriorityMap capacity exceeded");
        self.entries[self.len] = (k, c);
        self.len += 1;
        self.entries[..self.len].sort_by_key(|e| e.0);
    }

    fn last(&self) -> i32 {
        self.entries[self.len - 1].1
    }

    fn get_mut(&mut self, k: u32) -> Option<&mut (u32, i32)> {
        self.entries[..self.len].iter_mut().find(|e| e.0 == k)
    }
}

/// GraphHopper's foot_priority (FootPriorityParser) as its code, for the way
/// off any walking route. On one, GraphHopper makes it UNCHANGED whatever
/// this says, which the cost model applies.
pub fn foot_priority(w: &(impl Tags + ?Sized)) -> u8 {
    let hw = w.tag("highway").unwrap_or("");
    // weight → code; the highest weight wins, a later put overwrites.
    let mut map = PriorityMap::new();
    if is(w, "foot", "designated") {
        map.put(100, PREFER);
    }
    if is(w, "foot", "use_sidepath") {
        map.put(100, VERY_BAD);
    }
    let ms = match (maxspeed(w, false), maxspeed(w, true)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None, // GraphHopper: a missing speed is infinite, and max() keeps it missing
    };
    let safe = matches!(
        hw,
        "footway" | "path" | "steps" | "pedestrian" | "living_street" | "track" | "residential" | "service" | "platform"
    );
    let avoid = match hw {
        "motorway" | "motorway_link" | "trunk" | "trunk_link" => Some(REACH_DESTINATION),
        "primary" | "primary_link" | "secondary" | "secondary_link" => Some(BAD),
        "tertiary" | "tertiary_link" => Some(AVOID),
        _ => None,
    };
    let sides = sidewalks(w);
    let no_sidewalk = !sides.contains(&Sidewalk::OnRoad) && sides.iter().any(|s| matches!(s, Sidewalk::Absent | Sidewalk::Separate));
    if safe || ms.is_some_and(|s| s <= 20.0) {
        map.put(40, PREFER);
        if has(w, "tunnel", INTENDED) {
            map.put(40, if no_sidewalk { AVOID } else { UNCHANGED });
        }
    } else if ms.is_some_and(|s| s > 50.0) || avoid.is_some() {
        if no_sidewalk {
            map.put(40, avoid.unwrap_or(BAD));
        } else {
            map.put(40, avoid.map_or(AVOID, |c| better(better(c))));
        }
    } else if no_sidewalk {
        map.put(40, AVOID);
    }
    if has(w, "bicycle", &["official", "designated"]) {
        map.put(44, SLIGHT_AVOID);
    }
    map.last() as u8
}

/// Stack-backed normalization buffer for `metres` with heap spill only for unusually long strings.
enum NormBuf {
    Stack { buf: [u8; 128], len: usize },
    Heap(String),
}

impl NormBuf {
    fn new() -> Self {
        Self::Stack { buf: [0u8; 128], len: 0 }
    }

    fn push_str(&mut self, s: &str) {
        match self {
            Self::Stack { buf, len } => {
                if *len + s.len() <= buf.len() {
                    buf[*len..*len + s.len()].copy_from_slice(s.as_bytes());
                    *len += s.len();
                } else {
                    let mut out = String::with_capacity(*len + s.len());
                    out.push_str(std::str::from_utf8(&buf[..*len]).expect("NormBuf holds valid UTF-8"));
                    out.push_str(s);
                    *self = Self::Heap(out);
                }
            }
            Self::Heap(out) => out.push_str(s),
        }
    }

    fn push_byte(&mut self, b: u8) {
        debug_assert!(b.is_ascii());
        match self {
            Self::Stack { buf, len } if *len < buf.len() => {
                buf[*len] = b;
                *len += 1;
            }
            _ => {
                let slice = [b];
                self.push_str(std::str::from_utf8(&slice).expect("ASCII byte is valid UTF-8"));
            }
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Stack { buf, len } => std::str::from_utf8(&buf[..*len]).expect("NormBuf holds valid UTF-8"),
            Self::Heap(s) => s.as_str(),
        }
    }

    fn truncate(&mut self, new_len: usize) {
        match self {
            Self::Stack { len, .. } => *len = (*len).min(new_len),
            Self::Heap(s) => s.truncate(new_len),
        }
    }

    fn replace(&mut self, from: &str, to: &str) {
        debug_assert!(from.is_ascii() && to.is_ascii());
        let Some(first) = self.as_str().find(from) else {
            return;
        };
        if let Self::Heap(s) = self {
            *s = s.replace(from, to);
            return;
        }
        let Self::Stack { buf, len } = self else { unreachable!() };
        if to.len() <= from.len() {
            let mut w = first;
            let mut r = first;
            while r < *len {
                if buf[r..*len].starts_with(from.as_bytes()) {
                    buf[w..w + to.len()].copy_from_slice(to.as_bytes());
                    w += to.len();
                    r += from.len();
                } else {
                    buf[w] = buf[r];
                    w += 1;
                    r += 1;
                }
            }
            *len = w;
            return;
        }
        let mut tmp = [0u8; 128];
        tmp[..first].copy_from_slice(&buf[..first]);
        let mut w = first;
        let mut r = first;
        while r < *len {
            if buf[r..*len].starts_with(from.as_bytes()) {
                if w + to.len() > tmp.len() {
                    let mut out = String::with_capacity(*len + to.len());
                    out.push_str(std::str::from_utf8(&tmp[..w]).expect("NormBuf holds valid UTF-8"));
                    out.push_str(&std::str::from_utf8(&buf[r..*len]).expect("NormBuf holds valid UTF-8").replace(from, to));
                    *self = Self::Heap(out);
                    return;
                }
                tmp[w..w + to.len()].copy_from_slice(to.as_bytes());
                w += to.len();
                r += from.len();
            } else {
                let ch_len = match buf[r] {
                    0x00..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                if w + ch_len > tmp.len() {
                    let mut out = String::with_capacity(*len + to.len());
                    out.push_str(std::str::from_utf8(&tmp[..w]).expect("NormBuf holds valid UTF-8"));
                    out.push_str(&std::str::from_utf8(&buf[r..*len]).expect("NormBuf holds valid UTF-8").replace(from, to));
                    *self = Self::Heap(out);
                    return;
                }
                tmp[w..w + ch_len].copy_from_slice(&buf[r..r + ch_len]);
                w += ch_len;
                r += ch_len;
            }
        }
        buf[..w].copy_from_slice(&tmp[..w]);
        *len = w;
    }
}

/// A length as GraphHopper reads one (OSMValueExtractor.stringToMeter): "2.5",
/// "2.5 m", "8'6\"", "250 cm", "~3 m" (read as 80% of it). None when it can't be read.
pub(super) fn metres(raw: &str) -> Option<f64> {
    let mut v = NormBuf::new();
    if raw.is_ascii() {
        for &b in raw.as_bytes() {
            if !matches!(b, b' ' | b'\t'..=b'\r') {
                v.push_byte(b.to_ascii_lowercase());
            }
        }
    } else {
        for c in raw.chars().filter(|c| !c.is_whitespace()) {
            if c.is_ascii() {
                v.push_byte((c as u8).to_ascii_lowercase());
            } else {
                let mut utf8 = [0u8; 4];
                for lc in c.to_lowercase() {
                    v.push_str(lc.encode_utf8(&mut utf8));
                }
            }
        }
    }
    for unit in ["meters", "meter", "mtrs", "mtr", "mt", "m."] {
        v.replace(unit, "m");
    }
    v.replace("\"", "in");
    v.replace("''", "in");
    v.replace("'", "ft");
    v.replace("feet", "ft");
    let s = v.as_str();
    let invalid = s.is_empty()
        || s.starts_with("default")
        || ["none", "unknown", "unsigned", "fixme", "small"].contains(&s)
        || s.contains("unrestricted")
        || s.contains("narrow")
        || s.starts_with('〜')
        || s.contains([';', ':', '(', '>', '<', '-', ',']);
    if invalid {
        return None;
    }
    let mut factor = 1.0;
    let mut offset = 0.0;
    if s.starts_with('~') || s.contains("approx") {
        v.replace("~", "");
        v.replace("approx", "");
        factor = 0.8;
    }
    let s = v.as_str();
    if s.ends_with("in") {
        let start = s.find("ft").map_or(0, |i| i + 2);
        offset = s.get(start..s.len() - 2)?.parse::<f64>().ok()? * 0.0254;
        v.truncate(start);
    }
    let mut s = v.as_str();
    if let Some(n) = s.strip_suffix("ft") {
        s = n;
        factor *= 0.3048;
    } else if let Some(n) = s.strip_suffix("cm") {
        s = n;
        factor *= 0.01;
    } else if let Some(n) = s.strip_suffix('m') {
        s = n;
    }
    if s.is_empty() {
        return Some(offset);
    }
    s.parse::<f64>().ok().map(|x| x * factor + offset)
}

/// GraphHopper's max_width in decimetres, from maxwidth, maxwidth:physical or
/// width (the first tagged); NO_WIDTH when there's none, or it's 12.7 m or more.
pub fn max_width_dm(w: &(impl Tags + ?Sized)) -> u8 {
    let Some(v) = ["maxwidth", "maxwidth:physical", "width"].iter().find_map(|k| w.tag(k)) else {
        return NO_WIDTH;
    };
    match metres(v) {
        Some(m) if m.is_finite() && m >= 0.0 && (m * 10.0).round() < 127.0 => (m * 10.0).round() as u8,
        _ => NO_WIDTH,
    }
}

// ---------------------------------------------------------------- GraphHopper's bike priority
// PriorityCode values ×10: EXCLUDE 0, REACH_DESTINATION 1, VERY_BAD 3, BAD 5, AVOID_MORE 6,
// AVOID 8, SLIGHT_AVOID 9, UNCHANGED 10, SLIGHT_PREFER 11, PREFER 12, VERY_NICE 13, BEST 15.
const CODES: [i32; 12] = [0, 1, 3, 5, 6, 8, 9, 10, 11, 12, 13, 15];
pub(super) const REACH_DESTINATION: i32 = 1;
pub(super) const VERY_BAD: i32 = 3;
pub(super) const BAD: i32 = 5;
const AVOID_MORE: i32 = 6;
pub(super) const AVOID: i32 = 8;
pub(super) const SLIGHT_AVOID: i32 = 9;
pub(super) const UNCHANGED: i32 = 10;
const SLIGHT_PREFER: i32 = 11;
pub(super) const PREFER: i32 = 12;
const VERY_NICE: i32 = 13;
const BEST: i32 = 15;

fn worse(c: i32) -> i32 {
    CODES.iter().rev().find(|&&x| x < c).copied().unwrap_or(0)
}
fn better(c: i32) -> i32 {
    CODES.iter().find(|&&x| x > c).copied().unwrap_or(BEST)
}

fn class_value(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(3) => BEST,
        Ok(2) => VERY_NICE,
        Ok(1) => PREFER,
        Ok(-1) => AVOID,
        Ok(-2) => BAD,
        Ok(-3) => REACH_DESTINATION,
        _ => UNCHANGED,
    }
}

const CAR_FREE_STREETS: &[&str] = &[
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
    "unclassified",
    "residential",
    "living_street",
    "road",
    "busway",
];

/// Extended per-way flags for streets closed to private motor vehicles (`WF_CAR_FREE`)
/// and car-free streets shared with transit (`WF_BUS_BIKE`).
///
/// Only bike-accessible streets qualify, excluding motorways, trunks, service roads,
/// paths, areas, impassable ways, `bicycle=dismount` / `use_sidepath`, and high-speed
/// dedicated BRT busways (`highway=busway` with posted `maxspeed > 50 km/h`).
pub fn car_free_flags(w: &(impl Tags + ?Sized)) -> u32 {
    let hw = w.tag("highway").unwrap_or("");
    if !CAR_FREE_STREETS.contains(&hw) {
        return 0;
    }
    if is(w, "impassable", "yes") || is(w, "status", "impassable") || is(w, "area", "yes") {
        return 0;
    }
    if !bike_way_access(w) || is(w, "bicycle", "dismount") || is(w, "bicycle", "use_sidepath") {
        return 0;
    }
    if hw == "busway" && [maxspeed(w, false), maxspeed(w, true)].into_iter().flatten().any(|s| s > 50.0) {
        return 0;
    }
    let no_private_cars = hw == "busway" || first_value(w, &["motorcar", "motor_vehicle", "vehicle", "access"]) == Some("no");
    if !no_private_cars {
        return 0;
    }
    let transit = hw == "busway"
        || ["bus", "psv", "taxi"]
            .iter()
            .any(|k| first_value(w, &[k]).is_some_and(|v| INTENDED.contains(&v)))
        || ["busway", "busway:both", "busway:left", "busway:right"]
            .iter()
            .any(|k| w.tag(k).is_some_and(|v| v != "no"))
        || ["cycleway", "cycleway:both", "cycleway:left", "cycleway:right"]
            .iter()
            .any(|k| has(w, k, &["share_busway", "opposite_share_busway"]));
    if transit { WF_CAR_FREE | WF_BUS_BIKE } else { WF_CAR_FREE }
}

/// Extended per-way flags stored in `Graph::way_flags` for a way under its country
/// and access rules, once `info` has settled bike access (including dated closures).
pub(crate) fn way_flags_in(w: &(impl Tags + ?Sized), rules: Rules, info: &WayInfo) -> u32 {
    if !info.has(W_BIKE) {
        return 0;
    }
    if rules.is_default() {
        car_free_flags(w)
    } else {
        car_free_flags(&Implied::new(w, rules))
    }
}

/// GraphHopper's bike_priority for a way (BikePriorityParser: the bike profile's
/// preferences), as a factor: 1.0 is neutral.
pub fn bike_priority(w: &(impl Tags + ?Sized)) -> f32 {
    let hw = w.tag("highway").unwrap_or("");
    // weight → code; the highest weight wins, a later put overwrites.
    let mut map = PriorityMap::new();
    let designated = is_bike_designated(w);
    if designated {
        let good_surface = is(w, "tracktype", "grade1") || has(w, "surface", &["paved", "asphalt", "concrete"]);
        if hw == "path" || (hw == "track" && good_surface) {
            map.put(100, VERY_NICE);
        } else {
            map.put(100, PREFER);
        }
    }
    let ms = match (maxspeed(w, false), maxspeed(w, true)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None, // GraphHopper: a missing speed is infinite, and max() keeps it missing
    };
    let high_speed = ms.is_some_and(|s| s >= 71.0);
    let prefer = matches!(hw, "service" | "residential" | "unclassified" | "cycleway");
    let avoid = match hw {
        "motorway" | "motorway_link" | "trunk" | "trunk_link" => Some(REACH_DESTINATION),
        "secondary" | "secondary_link" | "bridleway" => Some(AVOID),
        "primary" | "primary_link" => Some(BAD),
        _ => None,
    };
    let tunnel = has(w, "tunnel", INTENDED);
    if hw == "cycleway" {
        if has(w, "foot", INTENDED) && !is(w, "segregated", "yes") {
            map.put(100, PREFER);
        } else {
            map.put(100, VERY_NICE);
        }
    } else if prefer || ms.is_some_and(|s| s <= 30.0) {
        if !high_speed {
            map.put(40, if tunnel { UNCHANGED } else { SLIGHT_PREFER });
        }
    } else if avoid.is_some() || (high_speed && hw != "track") {
        let code = avoid.unwrap_or(AVOID);
        if tunnel {
            let wc = worse(worse(code));
            map.put(50, if wc == 0 { REACH_DESTINATION } else { wc });
        } else {
            map.put(50, code);
        }
    }
    if is(w, "bicycle", "use_sidepath") {
        map.put(100, REACH_DESTINATION);
    } else if is(w, "bicycle", "optional_sidepath") {
        map.put(100, AVOID);
    }
    let cw = ["cycleway", "cycleway:left", "cycleway:both", "cycleway:right"].map(|k| w.tag(k));
    let pushing = matches!(hw, "footway" | "pedestrian" | "steps" | "platform" | "path") || is(w, "service", "parking_aisle");
    if cw.contains(&Some("track")) {
        map.put(100, VERY_NICE);
    } else if ["lane", "opposite_track", "shared_lane", "share_busway", "shoulder"]
        .iter()
        .any(|v| cw.contains(&Some(*v)))
    {
        let current = map.last();
        if current < PREFER {
            map.put(100, better(current));
        }
    } else if pushing {
        let mut p = SLIGHT_AVOID;
        if hw == "steps" {
            p = BAD;
        } else if has(w, "bicycle", &["yes", "permissive"]) {
            p = PREFER;
        } else if designated {
            p = VERY_NICE;
        }
        if is(w, "foot", "yes") && !is(w, "segregated", "yes") {
            p = worse(p);
        }
        map.put(100, p);
    }
    if is(w, "railway", "tram") {
        map.put(50, AVOID_MORE);
    }
    // A street closed to private motor vehicles does not carry arterial car traffic:
    // keep its base priority at least PREFER (or VERY_NICE when pure car-free and
    // bike-designated), unless an explicit optional_sidepath discourages the roadway.
    let cf = car_free_flags(w);
    if cf != 0 && !is(w, "bicycle", "optional_sidepath") {
        let floor = if cf & WF_BUS_BIKE == 0 && designated { VERY_NICE } else { PREFER };
        if map.last() < floor {
            map.put(100, floor);
        }
    }
    if let Some(v) = w.tag("class:bicycle:touring").or_else(|| w.tag("class:bicycle")) {
        let p = class_value(v);
        match map.get_mut(100) {
            Some(e) if e.1 >= p => {}
            Some(e) => e.1 = p,
            None => map.put(100, p),
        }
    }
    map.last() as f32 / 10.0
}

/// GraphHopper's bike priority for the way as stored: without a track that
/// carries only one direction (`track_held`).
pub fn stored_bike_priority(w: &(impl Tags + ?Sized)) -> f32 {
    if track_held(w) { bike_priority(&WithoutTracks(w)) } else { bike_priority(w) }
}

fn alleycat_flags(w: &(impl Tags + ?Sized)) -> u8 {
    let hw = w.tag("highway").unwrap_or("");
    let service = hw == "service";
    let private = has(w, "access", &["private"]) || has(w, "bicycle", &["private"]);
    let closed = hw == "motorway"
        || hw == "motorway_link"
        || (is(w, "motorroad", "yes") && !bike_way_access(w))
        || (service && is(w, "service", "driveway"))
        || (!service && (is(w, "access", "no") || (private && !bike_way_access(w))))
        || (!bike_way_access(w) && foot_access(w).is_none() && !(service && private));
    if closed {
        // Reuse liberty bits only where no bike, walker (including pushing),
        // or scofflaw rider can ever travel. W3_CLOSED alone does not deny bikes.
        let direction = if matches!(hw, "motorway" | "motorway_link") && !bike_way_access(w) && foot_access(w).is_none() {
            match w.tag("oneway") {
                Some("yes" | "1" | "true") => W3_WRONG_BWD,
                Some("-1" | "reverse") => W3_WRONG_FWD,
                _ => 0,
            }
        } else {
            0
        };
        return W3_CLOSED | direction;
    }
    let mut flags = 0;
    if service && private {
        flags |= W3_PRIVATE;
    }
    if service && is(w, "service", "alley") && !private && !has(w, "access", BIKE_RESTRICTED) {
        flags |= W3_ALLEY;
    }
    let sidewalk = w.tag("footway").or(w.tag("cycleway")).or(w.tag("path")) == Some("sidewalk");
    if (matches!(hw, "footway" | "path" | "platform") || (hw == "cycleway" && sidewalk))
        && (!bike_way_access(w) || !has(w, "bicycle", INTENDED) || is(w, "bicycle", "dismount"))
    {
        // Only bicycle=no opens a refusal; other restricted uses stay closed.
        if bike_way_access(w) || is(w, "bicycle", "no") {
            flags |= W3_FOOTWAY;
        }
    }
    if hw == "pedestrian" && (bike_way_access(w) || is(w, "bicycle", "no")) {
        flags |= W3_PEDESTRIAN;
    }
    let (fwd, bwd) = bike_directions(w);
    if !fwd {
        flags |= W3_WRONG_FWD;
    }
    if !bwd {
        flags |= W3_WRONG_BWD;
    }
    flags
}

// ---------------------------------------------------------------- what the graph keeps
fn sac_rank(v: &str) -> u8 {
    match v {
        "hiking" => 1,
        "mountain_hiking" => 2,
        "demanding_mountain_hiking" => 3,
        "alpine_hiking" => 4,
        "demanding_alpine_hiking" => 5,
        "difficult_alpine_hiking" => 6,
        _ => 0,
    }
}

fn smoothness_rank(v: &str) -> u8 {
    match v {
        "excellent" => 1,
        "good" => 2,
        "intermediate" => 3,
        "bad" => 4,
        "very_bad" => 5,
        "horrible" => 6,
        "very_horrible" => 7,
        "impassable" => 8,
        _ => 9,
    }
}

/// The name a step tells: the way's own, else its bridge's (`bridge:name`), so
/// a path over a named bridge isn't a bare "Turn slight left".
pub fn street_name(w: &(impl Tags + ?Sized)) -> &str {
    match w.tag("name").map(str::trim) {
        Some(n) if !n.is_empty() => n,
        _ => w.tag("bridge:name").unwrap_or("").trim(),
    }
}

/// A ferry, or a shuttle train, as GraphHopper sees one (FerrySpeedCalculator.isFerry).
pub fn is_ferry(w: &(impl Tags + ?Sized)) -> bool {
    (is(w, "route", "ferry") && !is(w, "ferry", "no")) || (is(w, "route", "shuttle_train") && !is(w, "shuttle_train", "no"))
}

/// A duration tag in seconds, as GraphHopper reads one (OSMReaderUtility.parseDuration):
/// "PT1H30M" (ISO 8601), "1:30", "1:30:15", or minutes ("45").
pub fn parse_duration(v: &str) -> Option<u32> {
    let v = v.trim();
    if let Some(rest) = v.strip_prefix('P') {
        // Days, then hours, minutes and seconds after the T.
        let (days, time) = rest.split_once('T').unwrap_or((rest, ""));
        let mut secs = 0.0_f64;
        if let Some(n) = days.strip_suffix('D') {
            let d = n.parse::<f64>().ok()?;
            if !d.is_finite() || d < 0.0 {
                return None;
            }
            secs += d * 86_400.0;
        } else if !days.is_empty() {
            return None;
        }
        let mut start = 0;
        for (i, c) in time.char_indices() {
            if c.is_ascii_digit() || c == '.' {
                continue;
            }
            let n: f64 = time[start..i].parse().ok()?;
            secs += n * match c {
                'H' => 3600.0,
                'M' => 60.0,
                'S' => 1.0,
                _ => return None,
            };
            start = i + c.len_utf8();
        }
        if !secs.is_finite() || secs < 0.0 || secs > f64::from(u32::MAX) {
            return None;
        }
        return Some(secs as u32);
    }
    let mut parts = v.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), None, None, None) => m.parse::<u32>().ok()?.checked_mul(60),
        (Some(h), Some(m), None, None) => {
            let hs = h.parse::<u32>().ok()?.checked_mul(3600)?;
            let ms = m.parse::<u32>().ok()?.checked_mul(60)?;
            hs.checked_add(ms)
        }
        (Some(h), Some(m), Some(s), None) => {
            let hs = h.parse::<u32>().ok()?.checked_mul(3600)?;
            let ms = m.parse::<u32>().ok()?.checked_mul(60)?;
            let secs = s.get(..2.min(s.len()))?.parse::<u32>().ok()?;
            hs.checked_add(ms)?.checked_add(secs)
        }
        _ => None,
    }
}

/// A ferry's facts. GraphHopper lets bikes on when neither bicycle nor foot
/// is tagged, or bicycle allows it, and walkers unless foot says no. Its
/// speed comes from its duration and length, so the duration (seconds, NaN
/// when untagged) is kept in bike_speed_fwd and bike_speed_bwd.
fn ferry_info(w: &(impl Tags + ?Sized), osm_id: i64, string_id: &mut impl FnMut(&str) -> u32) -> Option<(WayInfo, (f32, f32))> {
    if !is_ferry(w) {
        return None;
    }
    // The most specific key tagged decides, as OSM's access rules and
    // GraphHopper's first-value lookup have it: bicycle=yes over vehicle=no
    // (Hong Kong's Star Ferry), foot=yes over access=no.
    let restricted = |keys: &[&str], values: &[&str]| keys.iter().find_map(|k| w.tag(k)).is_some_and(|v| values.contains(&v));
    let bike_tag = w.tag("bicycle");
    let bike = ((bike_tag.is_none() && w.tag("foot").is_none()) || bike_tag.is_some_and(|v| INTENDED.contains(&v)))
        && !restricted(&["bicycle", "vehicle", "access"], BIKE_RESTRICTED);
    let foot = w.tag("foot").is_none_or(|v| INTENDED.contains(&v)) && !restricted(&["foot", "access"], FOOT_RESTRICTED);
    if !bike && !foot && !crate::car::car_way(w) {
        return None;
    }
    let secs = w.tag("duration").and_then(parse_duration).filter(|&s| s > 0).map_or(f32::NAN, |s| s as f32);
    let mut flags = W_FERRY;
    if bike {
        flags |= W_BIKE | W_BIKE_FWD | W_BIKE_BWD;
    }
    if foot {
        flags |= W_FOOT;
    }
    let info = WayInfo {
        osm_id,
        name: string_id(w.tag("name").unwrap_or("").trim()),
        ref_: string_id(w.tag("ref").unwrap_or("").trim()),
        surface: string_id(""),
        maxspeed_fwd: f32::NAN,
        maxspeed_bwd: f32::NAN,
        // GraphHopper's bike priority for a ferry: SLIGHT_AVOID.
        bike_priority: if bike { SLIGHT_AVOID as f32 / 10.0 } else { 0.0 },
        bike_speed_fwd: secs,
        bike_speed_bwd: secs,
        road_class: RoadClass::Other as u8,
        link: 0,
        lanes: 0,
        bike_net: 0,
        foot_net: 0,
        flags,
        flags2: 0,
        infra: INFRA_NONE,
        level: QUIET,
        mtb: 0,
        sac: 0,
        smoothness: 0,
        foot: if foot { FOOT_FWD | FOOT_BWD } else { 0 },
        foot_priority: if foot { UNCHANGED as u8 } else { 0 },
        max_width: NO_WIDTH,
        flags3: if !bike && !foot { W3_CLOSED } else { 0 },
    };
    Some((info, (secs, secs)))
}

/// What a way is, once, shared by all its stretches: None when neither a
/// bike nor a walker may use it, except private service roads for scofflaw
/// profiles and car-only roads retained as junction arms.
/// Names, refs and surfaces become ids through `string_id`.
///
/// The route networks a way is on come from relations, which a file lists
/// after its ways, so they're left at none here and filled in once the
/// relations are read. GraphHopper's bike speed is the one fact that depends
/// on them, so it comes back a second time: as it is on a bike network.
pub fn way_info(w: &(impl Tags + ?Sized), osm_id: i64, string_id: &mut impl FnMut(&str) -> u32) -> Option<(WayInfo, (f32, f32))> {
    // Construction on an ordinary highway can mean work beside an open road.
    if has(w, "highway", &["construction", "proposed"]) {
        return None;
    }
    let Some(hw) = w.tag("highway") else {
        return ferry_info(w, osm_id, string_id);
    };
    let bike = bike_way_access(w);
    let foot_dirs = foot_access(w);
    let foot = foot_dirs.is_some();
    let flags3 = alleycat_flags(w);
    // Keep ways only a car may use too,
    // closed to everyone else, as a country's closed trunks are kept.
    if !bike && !foot && flags3 & W3_PRIVATE == 0 && !crate::car::car_way(w) {
        return None;
    }
    let (rc, link) = RoadClass::from_highway(hw);
    let (bf, bb) = if bike { bike_directions(w) } else { (false, false) };
    let msf = maxspeed(w, false);
    let msb = maxspeed(w, true);
    let lanes = lanes(w);
    let (sf, sb) = bike_speed(w, false);
    let posted = match (msf, msb) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let mut flags = 0u8;
    if bike {
        flags |= W_BIKE;
        if bf {
            flags |= W_BIKE_FWD;
        }
        if bb {
            flags |= W_BIKE_BWD;
        }
    }
    if foot {
        flags |= W_FOOT;
    }
    if is_roundabout(w) {
        flags |= W_ROUNDABOUT;
    }
    let yes = |k: &str| w.tag(k).is_some_and(|v| v != "no");
    if yes("tunnel") || w.tag("covered") == Some("yes") {
        flags |= W_TUNNEL;
    }
    if yes("bridge") {
        flags |= W_BRIDGE;
    }
    let mut flags2 = 0u8;
    match w.tag("footway").or(w.tag("cycleway")).or(w.tag("path")) {
        Some("sidewalk") => flags2 |= W2_SIDEWALK,
        Some("crossing") => flags2 |= W2_CROSSING,
        _ => {}
    }
    if let Some(c) = w.tag("crossing") {
        flags2 |= W2_CROSSING;
        match c {
            "traffic_signals" => flags2 |= W2_CROSSING_SIGNALS | W2_CROSSING_MARKED,
            "marked" | "zebra" | "uncontrolled" => flags2 |= W2_CROSSING_MARKED,
            "unmarked" | "no" => flags2 |= W2_CROSSING_UNMARKED,
            _ => {}
        }
    }
    if w.tag("crossing:signals") == Some("yes") {
        flags2 |= W2_CROSSING_SIGNALS;
    }
    if w.tag("lit").is_some_and(|v| v != "no") {
        flags2 |= W2_LIT;
    }
    if w.tag("area") == Some("yes") {
        flags2 |= W2_AREA;
    }
    let mtb = w
        .tag("mtb:scale")
        .and_then(|v| v.trim_end_matches(['+', '-']).parse::<u8>().ok())
        .map_or(0, |v| v.min(14) + 1);
    let info = WayInfo {
        osm_id,
        name: string_id(street_name(w)),
        ref_: string_id(w.tag("ref").unwrap_or("").trim()),
        surface: string_id(w.tag("surface").unwrap_or("")),
        maxspeed_fwd: msf.unwrap_or(f32::NAN),
        maxspeed_bwd: msb.unwrap_or(f32::NAN),
        bike_priority: if bike || flags3 & (W3_PRIVATE | W3_FOOTWAY | W3_PEDESTRIAN | W3_ALLEY) != 0 {
            stored_bike_priority(w)
        } else {
            0.0
        },
        bike_speed_fwd: sf,
        bike_speed_bwd: sb,
        road_class: rc as u8,
        link: link as u8,
        lanes: lanes.unwrap_or(0),
        bike_net: 0,
        foot_net: 0,
        flags,
        flags2,
        infra: {
            let (along, against) = bike_infra_directions(w);
            let held = if track_held(w) { INFRA_TRACK_HELD } else { 0 };
            INFRA_BY_DIRECTION | held | along | (against << 3)
        },
        level: if car_free_flags(w) != 0 {
            QUIET
        } else {
            traffic_level(rc, link, posted, traffic_lanes(w))
        },
        mtb,
        sac: w.tag("sac_scale").map_or(0, sac_rank),
        smoothness: w.tag("smoothness").map_or(0, smoothness_rank),
        foot: foot_dirs.map_or(0, |(f, b)| if f { FOOT_FWD } else { 0 } | if b { FOOT_BWD } else { 0 }),
        foot_priority: if foot { foot_priority(w) } else { 0 },
        max_width: max_width_dm(w),
        flags3,
    };
    Some((info, bike_speed(w, true)))
}

/// Access conditions are evaluated once, before building the network and its
/// snapping islands. Scofflaw profiles cannot lift a dated closure.
pub fn way_info_on(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    string_id: &mut impl FnMut(&str) -> u32,
) -> Option<(WayInfo, (f32, f32))> {
    use crate::conditional::{KEYS, override_for};
    if !KEYS.iter().any(|k| w.tag(k).is_some()) {
        return way_info(w, osm_id, string_id);
    }
    struct Access<'a, W: Tags + ?Sized> {
        tags: &'a W,
        bike: Option<&'a str>,
        foot: Option<&'a str>,
    }
    impl<W: Tags + ?Sized> Tags for Access<'_, W> {
        fn tag(&self, k: &str) -> Option<&str> {
            match k {
                "bicycle" => self.bike.or_else(|| self.tags.tag(k)),
                "foot" => self.foot.or_else(|| self.tags.tag(k)),
                _ => self.tags.tag(k),
            }
        }
        forward_tags!(tags, each);
    }
    let access = Access {
        tags: w,
        bike: override_for(w, date, false),
        foot: override_for(w, date, true),
    };
    let (mut info, speeds) = way_info(&access, osm_id, string_id)?;
    info.flags2 |= sidewinder_core::graph::W2_CONDITIONAL;
    if access.bike.is_some_and(|v| BIKE_RESTRICTED.contains(&v) || v == "permit") {
        info.flags &= !(W_BIKE | W_BIKE_FWD | W_BIKE_BWD);
        info.flags3 |= W3_CLOSED;
    }
    if access.foot.is_some_and(|v| FOOT_RESTRICTED.contains(&v) || v == "permit") {
        info.flags &= !W_FOOT;
        info.foot = 0;
    }
    // A private road stays for scofflaw profiles, unless the date closes it to bikes too.
    if !info.has(W_BIKE | W_FOOT) && (info.flags3 & W3_PRIVATE == 0 || info.flags3 & W3_CLOSED != 0) {
        if !crate::car::car_way(w) {
            return None;
        }
        info.flags3 = (info.flags3 & !W3_PRIVATE) | W3_CLOSED;
        info.bike_priority = 0.0;
        info.foot_priority = 0;
    }
    Some((info, speeds))
}

// ---------------------------------------------------------------- private streets for riders
/// Highways whose `private` access a rider's ends-only rule lifts: streets.
/// Service roads keep their existing scofflaw rules, driveways and tracks out.
const PRIVATE_STREETS: &[&str] = &[
    "residential",
    "unclassified",
    "living_street",
    "road",
    "tertiary",
    "tertiary_link",
    "secondary",
    "secondary_link",
    "primary",
    "primary_link",
];

/// What `private` reads as once lifted: neither a restriction nor a
/// permission, so each access chain falls through to its defaults.
const LIFTED: &str = "private (lifted at a trip's ends)";

/// A way's tags with `access`, `bicycle` and `foot` of exactly `private`
/// lifted. Directional keys, `vehicle` and conditions stay as tagged.
struct PrivateLifted<'a, W: Tags + ?Sized>(&'a W);
impl<W: Tags + ?Sized> PrivateLifted<'_, W> {
    fn lift<'v>(k: &str, v: &'v str) -> &'v str {
        if matches!(k, "access" | "bicycle" | "foot") && v.trim() == "private" {
            LIFTED
        } else {
            v
        }
    }
}
impl<W: Tags + ?Sized> Tags for PrivateLifted<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        self.0.tag(k).map(|v| Self::lift(k, v))
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.0.each(&mut |k, v| f(k, Self::lift(k, v)));
    }
    forward_tags!(0);
}

/// A street's rider facts with its `private` access lifted, for the modes
/// whose only bar it is: the deciding value of the bike's access chain
/// (`bike_way_access`), or of the foot's (`foot_access`). `bicycle=no` or
/// `foot=no` keeps it closed to that mode, and so does a dated closure in
/// force. `info` is the way as kept, which stays closed to those modes.
/// `destination`, `customers` and `residents` were open already.
pub fn rider_way_in(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    rules: Rules,
    info: &WayInfo,
) -> Option<sidewinder_core::rider_ends::RiderWay> {
    use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT, RiderWay};
    let bike_closed = !info.has(W_BIKE);
    let foot_closed = !info.has(W_FOOT) && info.foot == 0;
    if (!bike_closed && !foot_closed) || !w.tag("highway").is_some_and(|h| PRIVATE_STREETS.contains(&h)) {
        return None;
    }
    if !["access", "bicycle", "foot"].iter().any(|k| w.tag(k).is_some_and(|v| v.trim() == "private")) {
        return None;
    }
    let (opened, _) = way_info_in(&PrivateLifted(w), osm_id, date, rules, &mut |_| 0)?;
    let bike = bike_closed && opened.has(W_BIKE) && opened.has(W_BIKE_FWD | W_BIKE_BWD);
    let foot = foot_closed && opened.has(W_FOOT) && opened.foot != 0;
    if !bike && !foot {
        return None;
    }
    let mut r = RiderWay::default();
    if bike {
        r.modes |= RIDER_BIKE;
        r.flags |= opened.flags & (W_BIKE | W_BIKE_FWD | W_BIKE_BWD);
        r.bike_priority = opened.bike_priority;
        r.flags3 = (opened.flags3 & !W3_CLOSED) | W3_PRIVATE;
    }
    if foot {
        r.modes |= RIDER_FOOT;
        r.flags |= W_FOOT;
        r.foot = opened.foot;
        r.foot_priority = opened.foot_priority;
    }
    Some(r)
}

// ---------------------------------------------------------------- country rules
/// The rules of the country a way is in (`countries.rs`): which side traffic
/// drives on, and the access a way has when its tags don't say. The default is
/// right-hand traffic and GraphHopper's access.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    pub left_hand: bool,
    pub defaults: Defaults,
    pub one_way_tracks: TrackHabit,
}

/// Which direction a rider has protection on a lone, undirected track beside
/// a one-way street open to bikes both ways: its side's, or both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackHabit {
    #[default]
    BySide,
    TwoWay,
}

/// National access defaults where they differ from GraphHopper's, from the
/// OSM wiki's per-country tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Defaults {
    /// GraphHopper's, as in the US.
    #[default]
    Standard,
    /// England and Wales's public rights of way (`designation`): a public
    /// footpath is closed to bikes, pushing included; bridleways and byways
    /// may be ridden.
    EnglandWales,
    /// Japan: a `highway=cycleway` is for bikes only.
    Japan,
    /// A trunk is an expressway, closed to bikes and walkers (Austria,
    /// Belgium, Croatia, Denmark, France, Hungary, Slovakia, Switzerland).
    TrunkClosed,
    /// Anyone may ride on a footpath (most of Australia): an unsigned footway
    /// off the street (not a sidewalk) is ridden at a bike's pace rather than
    /// pushed, though it's no more wanted than before (its priority and Calm's
    /// footway factor stand).
    FootpathRiding,
}

impl Rules {
    pub fn is_default(&self) -> bool {
        *self == Rules::default()
    }
}

/// A way's tags with its country's defaults filled in where the way says
/// nothing for itself.
pub(super) struct Implied<'a, W: Tags + ?Sized> {
    tags: &'a W,
    left_hand: bool,
    one_way_tracks: TrackHabit,
    bicycle: Option<&'static str>,
    foot: Option<&'static str>,
}

impl<'a, W: Tags + ?Sized> Implied<'a, W> {
    pub(super) fn new(tags: &'a W, rules: Rules) -> Self {
        let w = tags;
        let hw = w.tag("highway").unwrap_or("");
        let untagged = |k: &str| w.tag(k).is_none();
        let (bicycle, foot) = match rules.defaults {
            Defaults::Standard => (None, None),
            Defaults::EnglandWales => match w.tag("designation") {
                Some("public_footpath") => (Some("no"), None),
                Some("public_bridleway" | "restricted_byway" | "byway_open_to_all_traffic") if untagged("access") => (Some("yes"), None),
                _ => (None, None),
            },
            Defaults::Japan => (None, (hw == "cycleway" && untagged("access")).then_some("no")),
            Defaults::FootpathRiding => (None, None),
            Defaults::TrunkClosed => {
                let trunk = matches!(hw, "trunk" | "trunk_link") && untagged("access");
                // A lane or a sidewalk says the road isn't an expressway, for that traveller.
                let lane = side_infra(w, Side::Right).is_some() || side_infra(w, Side::Left).is_some();
                let sidewalk = sidewalks(w).contains(&Sidewalk::OnRoad);
                ((trunk && !lane).then_some("no"), (trunk && !sidewalk).then_some("no"))
            }
        };
        Implied {
            tags,
            left_hand: rules.left_hand,
            one_way_tracks: rules.one_way_tracks,
            bicycle: bicycle.filter(|_| untagged("bicycle")),
            foot: foot.filter(|_| untagged("foot")),
        }
    }
}

impl<W: Tags + ?Sized> Tags for Implied<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        match k {
            "bicycle" => self.tags.tag(k).or(self.bicycle),
            "foot" => self.tags.tag(k).or(self.foot),
            _ => self.tags.tag(k),
        }
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.tags.each(f);
        if let Some(v) = self.bicycle {
            f("bicycle", v);
        }
        if let Some(v) = self.foot {
            f("foot", v);
        }
    }
    fn drives_on_left(&self) -> bool {
        self.left_hand
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.one_way_tracks
    }
}

/// What a way is, under its country's rules: `way_info_on` with the
/// country's access defaults filled in, lanes read for its side of the road,
/// and `W3_LEFT_HAND` where it drives on the left. Under the default rules
/// it is `way_info_on` exactly.
pub fn way_info_in(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    rules: Rules,
    string_id: &mut impl FnMut(&str) -> u32,
) -> Option<(WayInfo, (f32, f32))> {
    if rules.is_default() {
        return way_info_on(w, osm_id, date, string_id);
    }
    let implied = Implied::new(w, rules);
    let (mut info, mut speeds) = way_info_on(&implied, osm_id, date, string_id)?;
    if rules.left_hand {
        info.flags3 |= W3_LEFT_HAND;
    }
    // Where anyone may ride on a footpath, an unsigned one is ridden at the
    // pace a footway with bicycle=yes gets, not pushed; nothing else changes.
    if rules.defaults == Defaults::FootpathRiding && rides_footpath(w) {
        (info.bike_speed_fwd, info.bike_speed_bwd) = bike_speed(&OpenBike(&implied), false);
        speeds = bike_speed(&OpenBike(&implied), true);
    }
    Some((info, speeds))
}

/// A footway that says nothing of bikes or access, and isn't a sidewalk: a
/// path through a park or a cut-through. A sidewalk is ridden legally too,
/// but riding along one isn't what any profile wants (Explore rode sidewalks for
/// 15% of the way with them in), so it stays pushed and the road beside it is
/// the way, as before.
fn rides_footpath(w: &(impl Tags + ?Sized)) -> bool {
    is(w, "highway", "footway") && !is(w, "footway", "sidewalk") && w.tag("bicycle").is_none() && w.tag("access").is_none() && w.tag("vehicle").is_none()
}
