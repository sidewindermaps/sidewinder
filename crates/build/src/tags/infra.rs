//! Sidewalk resolution, directional bicycle infrastructure classification, and facility-specific facts.

use super::rules::{Implied, bike_directions, way_info_in};
use super::{INFRA_NONE, INFRA_PAINT, INFRA_PATH, INFRA_PROTECTED, INFRA_SHARROW, Rules, Tags, TrackHabit, has, is, is_roundabout, riding_speed_in};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sidewalk {
    OnRoad,
    Separate,
    Absent,
    Unknown,
}

/// Resolve each side independently: side > both > plain. A separately
/// mapped sidewalk is not on this road (GraphHopper #712); unknown keeps
/// today's untagged-road priority. One on-road side is enough for the way.
pub fn sidewalks(w: &(impl Tags + ?Sized)) -> [Sidewalk; 2] {
    [("sidewalk:left", "left"), ("sidewalk:right", "right")].map(|(key, side)| {
        match w.tag(key).or_else(|| w.tag("sidewalk:both")).or_else(|| w.tag("sidewalk")) {
            Some("yes" | "both") => Sidewalk::OnRoad,
            Some(v @ ("left" | "right")) => {
                if v == side {
                    Sidewalk::OnRoad
                } else {
                    Sidewalk::Absent
                }
            }
            Some("separate") => Sidewalk::Separate,
            Some("no" | "none") => Sidewalk::Absent,
            _ => Sidewalk::Unknown,
        }
    })
}

/// The graph's two two-bit sidewalk facts, in original OSM orientation.
pub(crate) fn way_sides(w: &(impl Tags + ?Sized)) -> u8 {
    let [left, right] = sidewalks(w).map(|side| match side {
        Sidewalk::Unknown => 0,
        Sidewalk::OnRoad => 1,
        Sidewalk::Absent | Sidewalk::Separate => 2,
    });
    left | (right << 2)
}

pub fn is_bike_designated(w: &(impl Tags + ?Sized)) -> bool {
    has(w, "bicycle", &["designated", "official"])
        || is(w, "segregated", "yes")
        || is(w, "bicycle_road", "yes")
        || is(w, "cyclestreet", "yes")
        || ["cycleway", "cycleway:left", "cycleway:both", "cycleway:right"]
            .iter()
            .any(|k| is(w, k, "track"))
        || ["cycleway:bicycle", "cycleway:both:bicycle", "cycleway:left:bicycle", "cycleway:right:bicycle"]
            .iter()
            .any(|k| is(w, k, "designated"))
}

/// The way as a whole, where the direction of travel isn't known: the better
/// of its two directions.
pub fn bike_infra(w: &(impl Tags + ?Sized)) -> u8 {
    let (along, against) = bike_infra_directions(w);
    along.max(against)
}

/// What a rider has going along the way as drawn, and going against it.
/// Each side is judged on its own tags and carries the directions `serves`
/// says; a direction takes its best side, so a track on the left and paint on
/// the right of a two-way street is protected one way and paint the other.
pub fn bike_infra_directions(w: &(impl Tags + ?Sized)) -> (u8, u8) {
    const NOT_FOR_BIKES: &[&str] = &["no", "dismount", "private"];
    let hw = w.tag("highway").unwrap_or("");
    let bicycle = w.tag("bicycle").unwrap_or("");
    if hw == "cycleway" || (matches!(hw, "path" | "footway" | "pedestrian" | "track" | "bridleway") && bicycle == "designated") {
        let access = w.tag("access").unwrap_or("");
        if NOT_FOR_BIKES.contains(&bicycle) || (NOT_FOR_BIKES.contains(&access) && !matches!(bicycle, "yes" | "designated" | "permissive")) {
            return (INFRA_NONE, INFRA_NONE);
        }
        return (INFRA_PATH, INFRA_PATH);
    }
    if hw == "path" && bicycle == "yes" {
        return (INFRA_PATH, INFRA_PATH);
    }
    let (mut along, mut against) = (INFRA_NONE, INFRA_NONE);
    for side in [Side::Right, Side::Left] {
        let Some(kind) = side_infra(w, side) else { continue };
        let (fwd, back) = serves(w, side);
        if fwd {
            along = along.max(kind);
        }
        if back {
            against = against.max(kind);
        }
    }
    // A bike street is shared at least.
    let shared = if is(w, "bicycle_road", "yes") || is(w, "cyclestreet", "yes") {
        INFRA_SHARROW
    } else {
        INFRA_NONE
    };
    (along.max(shared), against.max(shared))
}

/// Which directions the street's own tracks (exact `track`, the value
/// GraphHopper's priority credits) carry: (along, against), by `serves`.
pub(super) fn track_directions(w: &(impl Tags + ?Sized)) -> (bool, bool) {
    let mut out = (false, false);
    for side in [Side::Right, Side::Left] {
        if side_value(w, side) == "track" {
            let (fwd, back) = serves(w, side);
            out = (out.0 || fwd, out.1 || back);
        }
    }
    out
}

/// A track that carries only one direction of travel: GraphHopper's
/// priority credits it to the whole way, so the way's priority is worked
/// out without it, and the direction it protects gets it back as it's
/// searched (`INFRA_TRACK_HELD`).
pub(super) fn track_held(w: &(impl Tags + ?Sized)) -> bool {
    let (along, against) = track_directions(w);
    along != against
}

/// The way's tags with its tracks left out of the street's own cycleway keys.
pub(super) struct WithoutTracks<'a, W: Tags + ?Sized>(pub(super) &'a W);
impl<W: Tags + ?Sized> WithoutTracks<'_, W> {
    fn hides(k: &str, v: &str) -> bool {
        v == "track" && matches!(k, "cycleway" | "cycleway:left" | "cycleway:right" | "cycleway:both")
    }
}
impl<W: Tags + ?Sized> Tags for WithoutTracks<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        self.0.tag(k).filter(|v| !Self::hides(k, v))
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.0.each(&mut |k, v| {
            if !Self::hides(k, v) {
                f(k, v);
            }
        });
    }
    forward_tags!(0);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Side {
    Left,
    Right,
}

impl Side {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    const fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    const fn cycleway(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left",
            Self::Right => "cycleway:right",
        }
    }

    const fn oneway(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left:oneway",
            Self::Right => "cycleway:right:oneway",
        }
    }

    const fn lane(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left:lane",
            Self::Right => "cycleway:right:lane",
        }
    }
}

/// The most specific facility direction, shared by classification and access.
pub(super) fn side_oneway(w: &(impl Tags + ?Sized), side: Side) -> Option<&str> {
    w.tag(side.oneway())
        .or_else(|| w.tag("cycleway:both:oneway"))
        .or_else(|| w.tag("cycleway:oneway"))
}

/// Which directions a side's lane carries: (along the way as drawn, against
/// it). On a two-way street the near side (the right, or the left where
/// traffic drives on the left) carries travel along the way and the far side
/// travel against it. On a one-way, sides carry the flow, except `opposite_*`
/// and a lone track where bikes may ride both ways: by country habit, that
/// track carries its side's direction or both.
/// A side's explicit `:oneway` wins; `no` means both directions.
pub(super) fn serves(w: &(impl Tags + ?Sized), side: Side) -> (bool, bool) {
    const ONEWAY: &[&str] = &["yes", "1", "true"];
    match side_oneway(w, side) {
        Some("no") => return (true, true),
        Some("-1") => return (false, true),
        Some(v) if ONEWAY.contains(&v) => return (true, false),
        _ => {}
    }
    // A roundabout with no `oneway` runs one way, as its riding permission does.
    let oneway = w.tag("oneway").unwrap_or(if is_roundabout(w) { "yes" } else { "" });
    let flow = if ONEWAY.contains(&oneway) {
        (true, false)
    } else if oneway == "-1" {
        (false, true)
    } else {
        // A two-way street with no :oneway on the side: a one-sided track is
        // two-way when nothing is painted or built opposite; with a lane
        // opposite, each side carries the traffic beside it. A painted lane
        // carries the traffic beside it. A cycleway drawn as its own way
        // opposite (`separate`) counts as a facility on that side too.
        const OPPOSITE: &[&str] = &["track", "opposite_track", "lane", "opposite_lane", "buffered_lane", "separate"];
        let other = side.other();
        if side_value(w, side) == "track" && !OPPOSITE.contains(&side_value(w, other)) {
            return (true, true);
        }
        let near = if w.drives_on_left() { Side::Left } else { Side::Right };
        return if side == near { (true, false) } else { (false, true) };
    };
    // Lone tracks on streets open to bikes both ways follow the local
    // mapping habit: two-way ciclovías, or each side's own direction.
    const OPPOSITE: &[&str] = &[
        "track",
        "opposite_track",
        "lane",
        "opposite_lane",
        "buffered_lane",
        "separate",
        "opposite",
        "share_busway",
        "opposite_share_busway",
    ];
    let other = side.other();
    if side_value(w, side) == "track" && !OPPOSITE.contains(&side_value(w, other)) && bike_directions(w) == (true, true) {
        if w.one_way_tracks() == TrackHabit::TwoWay {
            return (true, true);
        }
        let near = if w.drives_on_left() != flow.1 { Side::Left } else { Side::Right };
        return if side == near { flow } else { (flow.1, flow.0) };
    }
    if side_value(w, side).starts_with("opposite") {
        (flow.1, flow.0)
    } else {
        flow
    }
}

/// What one side of the street has: its own key, else `both`, else the plain key.
pub(super) fn side_value(w: &(impl Tags + ?Sized), side: Side) -> &str {
    w.tag(side.cycleway())
        .or_else(|| w.tag("cycleway:both"))
        .or_else(|| w.tag("cycleway"))
        .unwrap_or("")
}

/// What one side of the street has: its own key, else `both`, else the plain key.
pub(super) fn side_infra(w: &(impl Tags + ?Sized), side: Side) -> Option<u8> {
    match side_value(w, side) {
        "track" | "opposite_track" => Some(INFRA_PROTECTED),
        "lane" | "opposite_lane" | "buffered_lane" => {
            // The side's own marking, else both sides', else the plain key's.
            let marking = w.tag(side.lane()).or_else(|| w.tag("cycleway:both:lane")).or_else(|| w.tag("cycleway:lane"));
            Some(if marking == Some("pictogram") {
                INFRA_SHARROW
            } else if separated(w, side) {
                INFRA_PROTECTED
            } else {
                INFRA_PAINT
            })
        }
        "shared_lane" | "share_busway" | "opposite_share_busway" => Some(INFRA_SHARROW),
        _ => None,
    }
}

/// Something physical between that side's lane and the traffic, however the
/// separation is tagged. Paint, a buffer or studs don't count.
fn separated(w: &(impl Tags + ?Sized), side: Side) -> bool {
    const BARRIERS: &[&str] = &[
        "kerb",
        "separation_kerb",
        "bollard",
        "flex_post",
        "vertical_panel",
        "planter",
        "jersey_barrier",
        "guard_rail",
        "fence",
        "railing",
        "wall",
        "hedge",
        "structure",
        "parking_lane",
        "grass_verge",
        "tree_row",
        "ditch",
        "bump",
        "curb",
        "greenery",
    ];
    // What the side's own keys say, else both sides', else the keys that
    // name no side: a side's `separation=no` isn't overruled by a general one.
    let (mut own, mut both, mut all) = (None, None, None);
    w.each(&mut |k, v| {
        let mut parts = k.split(':');
        if parts.next() != Some("cycleway") {
            return;
        }
        let Some(second) = parts.next() else { return };
        if second != "separation" && !parts.any(|p| p == "separation") {
            return;
        }
        let place = match second {
            p if p == side.as_str() => &mut own,
            "both" => &mut both,
            "right" | "left" => return,
            _ => &mut all,
        };
        let physical = v.split(';').any(|x| BARRIERS.contains(&x.trim()));
        *place = Some(place.unwrap_or(false) || physical);
    });
    own.or(both).or(all).unwrap_or(false)
}

/// Transient facility facts until route-network membership is known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildFacility {
    pub facts: sidewinder_core::graph::FacilityFacts,
    pub network_speed: f32,
    pub riding: [f32; 2],
}

#[derive(Clone, Copy)]
enum FacilityFact {
    Surface,
    Smoothness,
    Width,
}

impl FacilityFact {
    const fn keys(self, side: Side) -> (&'static str, &'static str, &'static str) {
        match (side, self) {
            (Side::Left, Self::Surface) => ("cycleway:left:surface", "cycleway:both:surface", "cycleway:surface"),
            (Side::Right, Self::Surface) => ("cycleway:right:surface", "cycleway:both:surface", "cycleway:surface"),
            (Side::Left, Self::Smoothness) => ("cycleway:left:smoothness", "cycleway:both:smoothness", "cycleway:smoothness"),
            (Side::Right, Self::Smoothness) => ("cycleway:right:smoothness", "cycleway:both:smoothness", "cycleway:smoothness"),
            (Side::Left, Self::Width) => ("cycleway:left:width", "cycleway:both:width", "cycleway:width"),
            (Side::Right, Self::Width) => ("cycleway:right:width", "cycleway:both:width", "cycleway:width"),
        }
    }
}

/// A facility's own key, else both sides', else the plain cycleway key.
fn side_fact(w: &(impl Tags + ?Sized), side: Side, fact: FacilityFact) -> Option<&str> {
    let (own, both, plain) = fact.keys(side);
    w.tag(own).or_else(|| w.tag(both)).or_else(|| w.tag(plain))
}

/// Replace only mapped facility facts. A width replaces the road's entire
/// width chain, including maxwidth; missing facts keep the road's defaults.
struct OnFacility<'a, W: Tags + ?Sized> {
    road: &'a W,
    surface: Option<&'a str>,
    smoothness: Option<&'a str>,
    width: Option<&'a str>,
}
impl<W: Tags + ?Sized> Tags for OnFacility<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        match k {
            "surface" => self.surface.or_else(|| self.road.tag(k)),
            "smoothness" => self.smoothness.or_else(|| self.road.tag(k)),
            "maxwidth" | "maxwidth:physical" if self.width.is_some() => None,
            "width" => self.width.or_else(|| self.road.tag(k)),
            _ => self.road.tag(k),
        }
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.road.each(&mut |k, v| {
            if !matches!(k, "surface" | "smoothness" | "width" | "maxwidth" | "maxwidth:physical") {
                f(k, v);
            }
        });
        for k in ["surface", "smoothness", "width", "maxwidth", "maxwidth:physical"] {
            if let Some(v) = self.tag(k) {
                f(k, v);
            }
        }
    }
    forward_tags!(road);
}

pub(crate) fn facility_facts_in(
    w: &(impl Tags + ?Sized),
    date: crate::conditional::Date,
    rules: Rules,
    string_id: &mut impl FnMut(&str) -> u32,
) -> [Option<BuildFacility>; 2] {
    // Most ways have none. Do not allocate keys or classify their sides again.
    let mut own = false;
    w.each(&mut |k, _| {
        own |= k.starts_with("cycleway:") && [":surface", ":smoothness", ":width"].iter().any(|s| k.ends_with(s));
    });
    if !own {
        return [None, None];
    }
    let implied = Implied::new(w, rules);
    let kinds = bike_infra_directions(&implied);
    std::array::from_fn(|direction| {
        let best = if direction == 0 { kinds.0 } else { kinds.1 };
        if !matches!(best, INFRA_PAINT | INFRA_PROTECTED) {
            return None;
        }
        // Among equally classified facilities, use the kerb on the rider's
        // traffic side first. Never borrow facts from a lesser or unused side.
        let near = if rules.left_hand != (direction == 1) { Side::Left } else { Side::Right };
        let far = near.other();
        let side = [near, far].into_iter().find(|&side| {
            let serves = serves(&implied, side);
            side_infra(&implied, side) == Some(best) && if direction == 0 { serves.0 } else { serves.1 }
        })?;
        let surface = side_fact(w, side, FacilityFact::Surface);
        let smoothness = side_fact(w, side, FacilityFact::Smoothness);
        let width = side_fact(w, side, FacilityFact::Width);
        if surface.is_none() && smoothness.is_none() && width.is_none() {
            return None;
        }
        let facility = OnFacility {
            road: w,
            surface,
            smoothness,
            width,
        };
        let (info, network) = way_info_in(&facility, 0, date, rules, string_id)?;
        let select = |s: (f32, f32)| if direction == 0 { s.0 } else { s.1 };
        Some(BuildFacility {
            facts: sidewinder_core::graph::FacilityFacts {
                way: 0,
                surface: info.surface,
                speed: select((info.bike_speed_fwd, info.bike_speed_bwd)),
                smoothness: info.smoothness,
                max_width: info.max_width,
                against: direction as u8,
                _pad: 0,
            },
            network_speed: select(network),
            riding: [
                select(riding_speed_in(&facility, rules, false)),
                select(riding_speed_in(&facility, rules, true)),
            ],
        })
    })
}
