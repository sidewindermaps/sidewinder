// Bike and foot profile priority, speed, elevation, and ferry rules:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! Bike, scofflaw, and foot priority/speed rules, way views, and turn-angle helpers.

use super::params::{ALLEY, Params};
use crate::geo::haversine;
use crate::graph::{self, Graph};
use crate::kinds::{self, RoadClass};

/// Zero-overhead read-only view over either a v4 `&WayInfo` or a v5 `&HotWay`
/// so `Metric::compute` never packs 32-byte `HotWay` structs on live v4 graphs.
pub(super) trait WayView: Copy {
    fn rc(self) -> RoadClass;
    fn level(self) -> u8;
    fn lanes(self) -> u8;
    fn bike_net(self) -> u8;
    fn foot_net(self) -> u8;
    fn foot(self) -> u8;
    fn foot_priority(self) -> u8;
    fn mtb(self) -> u8;
    fn sac(self) -> u8;
    fn smoothness(self) -> u8;
    fn max_width(self) -> u8;
    fn infra(self) -> u8;
    fn infra_for(self, against: bool) -> u8;
    fn infra_best(self) -> u8;
    fn has(self, flag: u8) -> bool;
    fn has2(self, flag: u8) -> bool;
    fn has3(self, flag: u8) -> bool;
    fn flags3(self) -> u8;
    fn maxspeed_fwd(self) -> f32;
    fn maxspeed_bwd(self) -> f32;
    fn maxspeed(self, backward: bool) -> Option<f32>;
    fn bike_priority(self) -> f32;
    fn bike_speed_fwd(self) -> f32;
    fn bike_speed_bwd(self) -> f32;
}

impl WayView for &graph::WayInfo {
    #[inline(always)]
    fn rc(self) -> RoadClass {
        graph::WayInfo::rc(self)
    }
    #[inline(always)]
    fn level(self) -> u8 {
        self.level
    }
    #[inline(always)]
    fn lanes(self) -> u8 {
        self.lanes
    }
    #[inline(always)]
    fn bike_net(self) -> u8 {
        self.bike_net
    }
    #[inline(always)]
    fn foot_net(self) -> u8 {
        self.foot_net
    }
    #[inline(always)]
    fn foot(self) -> u8 {
        self.foot
    }
    #[inline(always)]
    fn foot_priority(self) -> u8 {
        self.foot_priority
    }
    #[inline(always)]
    fn mtb(self) -> u8 {
        self.mtb
    }
    #[inline(always)]
    fn sac(self) -> u8 {
        self.sac
    }
    #[inline(always)]
    fn smoothness(self) -> u8 {
        self.smoothness
    }
    #[inline(always)]
    fn max_width(self) -> u8 {
        self.max_width
    }
    #[inline(always)]
    fn infra(self) -> u8 {
        self.infra
    }
    #[inline(always)]
    fn infra_for(self, against: bool) -> u8 {
        graph::WayInfo::infra_for(self, against)
    }
    #[inline(always)]
    fn infra_best(self) -> u8 {
        graph::WayInfo::infra_best(self)
    }
    #[inline(always)]
    fn has(self, flag: u8) -> bool {
        graph::WayInfo::has(self, flag)
    }
    #[inline(always)]
    fn has2(self, flag: u8) -> bool {
        graph::WayInfo::has2(self, flag)
    }
    #[inline(always)]
    fn has3(self, flag: u8) -> bool {
        graph::WayInfo::has3(self, flag)
    }
    #[inline(always)]
    fn flags3(self) -> u8 {
        self.flags3
    }
    #[inline(always)]
    fn maxspeed_fwd(self) -> f32 {
        self.maxspeed_fwd
    }
    #[inline(always)]
    fn maxspeed_bwd(self) -> f32 {
        self.maxspeed_bwd
    }
    #[inline(always)]
    fn maxspeed(self, backward: bool) -> Option<f32> {
        graph::WayInfo::maxspeed(self, backward)
    }
    #[inline(always)]
    fn bike_priority(self) -> f32 {
        self.bike_priority
    }
    #[inline(always)]
    fn bike_speed_fwd(self) -> f32 {
        self.bike_speed_fwd
    }
    #[inline(always)]
    fn bike_speed_bwd(self) -> f32 {
        self.bike_speed_bwd
    }
}

impl WayView for &graph::HotWay {
    #[inline(always)]
    fn rc(self) -> RoadClass {
        (*self).rc()
    }
    #[inline(always)]
    fn level(self) -> u8 {
        (*self).level()
    }
    #[inline(always)]
    fn lanes(self) -> u8 {
        self.lanes
    }
    #[inline(always)]
    fn bike_net(self) -> u8 {
        (*self).bike_net()
    }
    #[inline(always)]
    fn foot_net(self) -> u8 {
        (*self).foot_net()
    }
    #[inline(always)]
    fn foot(self) -> u8 {
        (*self).foot()
    }
    #[inline(always)]
    fn foot_priority(self) -> u8 {
        self.foot_priority
    }
    #[inline(always)]
    fn mtb(self) -> u8 {
        (*self).mtb()
    }
    #[inline(always)]
    fn sac(self) -> u8 {
        (*self).sac()
    }
    #[inline(always)]
    fn smoothness(self) -> u8 {
        (*self).smoothness()
    }
    #[inline(always)]
    fn max_width(self) -> u8 {
        self.max_width
    }
    #[inline(always)]
    fn infra(self) -> u8 {
        self.infra
    }
    #[inline(always)]
    fn infra_for(self, against: bool) -> u8 {
        (*self).infra_for(against)
    }
    #[inline(always)]
    fn infra_best(self) -> u8 {
        (*self).infra_best()
    }
    #[inline(always)]
    fn has(self, flag: u8) -> bool {
        (*self).has(flag)
    }
    #[inline(always)]
    fn has2(self, flag: u8) -> bool {
        (*self).has2(flag)
    }
    #[inline(always)]
    fn has3(self, flag: u8) -> bool {
        (*self).has3(flag)
    }
    #[inline(always)]
    fn flags3(self) -> u8 {
        self.flags3
    }
    #[inline(always)]
    fn maxspeed_fwd(self) -> f32 {
        self.maxspeed_fwd
    }
    #[inline(always)]
    fn maxspeed_bwd(self) -> f32 {
        self.maxspeed_bwd
    }
    #[inline(always)]
    fn maxspeed(self, backward: bool) -> Option<f32> {
        (*self).maxspeed(backward)
    }
    #[inline(always)]
    fn bike_priority(self) -> f32 {
        self.bike_priority
    }
    #[inline(always)]
    fn bike_speed_fwd(self) -> f32 {
        self.bike_speed_fwd
    }
    #[inline(always)]
    fn bike_speed_bwd(self) -> f32 {
        self.bike_speed_bwd
    }
}

/// A stretch's entry in `class_dials`: its class's, the alley's for a service
/// road that's an alley, or the cycleway's for a protected lane ridden as one.
#[inline]
pub fn class_dial_index(wi: &graph::WayInfo, protected: bool) -> usize {
    class_dial_index_view(wi, protected)
}

#[inline(always)]
pub(super) fn class_dial_index_view<W: WayView>(wi: W, protected: bool) -> usize {
    let rc = wi.rc();
    if protected {
        RoadClass::Cycleway as usize
    } else if rc == RoadClass::Service && wi.has3(graph::W3_ALLEY) {
        ALLEY
    } else {
        rc as usize
    }
}

/// Whether a direction is a fast road (`Params::fast_road_factor`): posted at
/// 64 km/h or more that way, or four lanes or more.
#[inline(always)]
pub(super) fn fast_road<W: WayView>(wi: W, de: u32) -> bool {
    wi.maxspeed(de & 1 == 1).is_some_and(|s| s >= 64.0) || wi.lanes() >= 4
}

/// Normal bike access, also used for snapping scofflaw to ordinary bike ways.
pub fn bike_usable(g: &Graph, de: u32) -> bool {
    bike_priority(g, de).0 > 0.0
}

/// Whether a bike may use this direction of a street that's ends-only for
/// bikes, with its private access lifted; false for any other stretch.
pub fn opened_bike_usable(g: &Graph, de: u32) -> bool {
    crate::rider_ends::opened_hot(g, de, false).is_some_and(|wi| bike_priority_of(&wi, de, 0.0).0 > 0.0)
}

/// Whether someone on foot may use this direction of a street that's
/// ends-only on foot, with its private access lifted.
pub fn opened_foot_usable(g: &Graph, de: u32) -> bool {
    crate::rider_ends::opened_hot(g, de, true).is_some_and(|wi| foot_priority_of(&wi, de) > 0.0)
}

/// Whether someone on foot may use this direction at all (GraphHopper's foot profile).
pub fn foot_usable(g: &Graph, de: u32) -> bool {
    foot_priority(g, de) > 0.0
}

/// Whether scofflaw's own rules (`courier_own_priority_of`) could yield a positive
/// priority for `w` in direction `de` under some positive scofflaw liberty factors.
#[inline]
fn courier_own_possible<W: WayView>(w: W, de: u32) -> bool {
    if w.has3(graph::W3_CLOSED) || w.rc() == RoadClass::Motorway || w.mtb() > 2 || w.sac() > 1 {
        return false;
    }
    if w.rc() == RoadClass::Steps {
        return bike_priority_of(w, de, 0.0).0 > 0.0;
    }
    if wrong_way(w, de) && (w.level() != kinds::QUIET || w.rc() == RoadClass::Cycleway || w.infra_best() == kinds::INFRA_PATH) {
        return false;
    }
    let opened = alleycat_opens_view(w);
    if !w.has(graph::W_BIKE) && !opened {
        return false;
    }
    if w.has(graph::W_BIKE) && !w.has(graph::W_BIKE_FWD | graph::W_BIKE_BWD) && !opened {
        return false;
    }
    directional_priority(w, de & 1 == 1) > 0.0
}

/// Whether any non-car profile (bike, walk, scofflaw, or opened private
/// streets, under any valid `Params`) can ever assign a finite weight to stretch `e`
/// in either direction.
///
/// Every stretch returning `false` is provably unusable by every bike and walk
/// metric (`!p.is_car()`), regardless of preferences, modifiers, sides, overlays,
/// or `rider_ends` views.
pub fn rider_stretch_possible(g: &Graph, e: usize) -> bool {
    let base = (e as u32) * 2;
    for de in [base, base + 1] {
        let own = g.way_hot_of(de);
        if foot_priority_of(&own, de) > 0.0 {
            return true;
        }
        let back = de & 1 == 1;
        let floor = if own.infra_for(back) == kinds::INFRA_PROTECTED {
            kinds::TRACK_PRIORITY
        } else {
            0.0
        };
        if bike_priority_of(&own, de, floor).0 > 0.0 || courier_own_possible(&own, de) {
            return true;
        }
        if crate::rider_ends::opened_hot(g, de, true).is_some_and(|wi| foot_priority_of(&wi, de) > 0.0) {
            return true;
        }
        if crate::rider_ends::opened_hot(g, de, false).is_some_and(|wi| bike_priority_of(&wi, de, floor).0 > 0.0 || courier_own_possible(&wi, de)) {
            return true;
        }
    }
    false
}

/// A ferry's speed, km/h, as GraphHopper works it out (FerrySpeedCalculator):
/// its length over its tagged duration, slowed by 1.4 for the wait; 6 km/h
/// without a duration (1 under 500 m); within the profile's range. Duration
/// and whole-way length live in `Graph::ferries`.
fn ferry_speed(g: &Graph, way: u32, edge_len: f32, lo: f32, hi: f32) -> f32 {
    let (secs, len) = match g.ferry(way) {
        Some(f) => (f.duration_s, if f.length_m.is_finite() && f.length_m > 0.0 { f.length_m } else { edge_len }),
        None => (0.0, edge_len),
    };
    let from_duration = (secs.is_finite() && secs > 0.0).then(|| len / 1000.0 / (secs / 3600.0)).filter(|&v| v >= 0.1);
    let v = match from_duration {
        Some(v) => (v / 1.4).round(),
        None if len < 500.0 => 1.0,
        None => 6.0,
    };
    v.clamp(lo, hi)
}

pub(super) struct BikeSpeedArgs<'a, W: WayView> {
    pub(super) de: u32,
    pub(super) way: u32,
    pub(super) len: f32,
    pub(super) wi: W,
    pub(super) pushing_against_oneway: bool,
    pub(super) riding: bool,
    pub(super) facility: Option<&'a graph::FacilityFacts>,
}

/// GraphHopper's bike speed after its hills rules (bike_elevation.json), km/h.
pub(super) fn bike_speed<W: WayView>(g: &Graph, args: BikeSpeedArgs<'_, W>) -> f32 {
    let BikeSpeedArgs {
        de,
        way,
        len,
        wi,
        pushing_against_oneway,
        riding,
        facility,
    } = args;
    if wi.has(graph::W_FERRY) {
        return ferry_speed(g, way, len, 2.0, 30.0);
    }
    // Scofflaw may fall back to pushing a busy one-way. Its opened speed
    // section can include facility facts, which must not price that push.
    let mut v = if riding && (!pushing_against_oneway || g.facility_of(way, wi.infra(), de).is_none()) {
        g.riding_speed_of(way, wi.infra(), wi.bike_speed_fwd(), wi.bike_speed_bwd(), de)
    } else if let Some(f) = facility {
        f.speed
    } else if de & 1 == 1 {
        wi.bike_speed_bwd()
    } else {
        wi.bike_speed_fwd()
    };
    if pushing_against_oneway {
        v = v.min(6.0);
    }
    let slope = g.avg_slope(de);
    if slope >= 15.0 {
        v = v.min(3.0);
    } else if slope >= 12.0 {
        v = v.min(6.0);
    } else if slope >= 8.0 {
        v *= 0.6;
    } else if slope >= 4.0 {
        v *= 0.9;
    } else if slope <= -4.0 {
        v *= 1.1;
    }
    v
}

/// The stored priority, restoring a held track bonus for its direction.
#[inline(always)]
fn directional_priority<W: WayView>(wi: W, back: bool) -> f32 {
    if wi.infra() & kinds::INFRA_TRACK_HELD != 0 && wi.infra_for(back) == kinds::INFRA_PROTECTED {
        wi.bike_priority().max(kinds::TRACK_PRIORITY)
    } else {
        wi.bike_priority()
    }
}

/// GraphHopper's bike profile priority for a direction (bike.json), and
/// whether it means pushing against a oneway. 0 means it can't be used.
pub(super) fn bike_priority(g: &Graph, de: u32) -> (f32, bool) {
    bike_priority_at_least(g, de, 0.0)
}

/// `bike_priority`, with the way's own priority at least `floor` before the
/// route network, pushing and access rules: a protected direction in Calm
/// starts from a track's priority, as the cycleway it's priced as would.
pub(super) fn bike_priority_at_least(g: &Graph, de: u32, floor: f32) -> (f32, bool) {
    let e = (de >> 1) as usize;
    match g.layout {
        graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => bike_priority_of(&ways_hot[edges_hot[e].way as usize], de, floor),
        graph::GraphLayout::V4 { edge_way, ways, .. } => bike_priority_of(&ways[edge_way[e] as usize], de, floor),
    }
}

/// `bike_priority_at_least` for a given way: the stretch's own, or its
/// opened facts on a private street (`rider_ends::opened_hot`).
#[inline]
pub(super) fn bike_priority_of<W: WayView>(wi: W, de: u32, floor: f32) -> (f32, bool) {
    if !wi.has(graph::W_BIKE) {
        return (0.0, false);
    }
    let back = de & 1 == 1;
    let this_way = wi.has(if back { graph::W_BIKE_BWD } else { graph::W_BIKE_FWD });
    let other_way = wi.has(if back { graph::W_BIKE_FWD } else { graph::W_BIKE_BWD });
    let mut p = directional_priority(wi, back).max(floor);
    p *= match wi.bike_net() {
        3 | 4 => 1.4,
        1 | 2 => 1.2,
        _ => 1.0,
    };
    if wi.mtb() > 2 || wi.sac() > 1 {
        return (0.0, false);
    }
    let mut pushing = false;
    if !this_way {
        let foot_dir = if back { graph::FOOT_BWD } else { graph::FOOT_FWD };
        if !other_way || wi.has(graph::W_ROUNDABOUT) || wi.foot() & foot_dir == 0 {
            return (0.0, false);
        }
        p *= 0.5;
        // Up a one-way cycleway, into the riders coming down it, walking the
        // bike costs twice that: dearer than a footway beside it, so a route
        // goes that way only where nothing else reaches.
        if wi.rc() == RoadClass::Cycleway {
            p *= 0.5;
        }
        pushing = true;
    }
    (p, pushing)
}

/// Each warning is also a separate priority factor. A private one-way may
/// carry both warnings, and pay both costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Liberty {
    WrongWay,
    Footway,
    Alley,
    Private,
    Pedestrian,
    Stairs,
}

impl Liberty {
    fn factor(self, p: &Params) -> f32 {
        match self {
            Self::WrongWay => p.alleycat_wrong_way,
            Self::Footway => p.alleycat_footway,
            Self::Alley => p.alleycat_alley,
            Self::Private => p.alleycat_private,
            Self::Pedestrian => p.alleycat_pedestrian,
            Self::Stairs => 1.0,
        }
    }
}

#[inline(always)]
fn wrong_way<W: WayView>(w: W, de: u32) -> bool {
    w.has3(if de & 1 == 1 { graph::W3_WRONG_BWD } else { graph::W3_WRONG_FWD })
        || (w.has(graph::W_BIKE) && !w.has(if de & 1 == 1 { graph::W_BIKE_BWD } else { graph::W_BIKE_FWD }))
}

/// The liberties a direction uses. Older graphs have no alley/private flags
/// or riding-speed section; their already-open paths still carry warnings.
pub fn liberties(g: &Graph, de: u32) -> impl Iterator<Item = Liberty> {
    let w = g.way_hot_of(de);
    liberties_iter(liberties_flags(&w, de))
}

/// `liberties` for a given way: the stretch's own, or a private street's
/// opened facts, which use `Private`.
pub fn liberties_of(w: &graph::WayInfo, de: u32) -> impl Iterator<Item = Liberty> + use<> {
    liberties_iter(liberties_flags(w, de))
}

#[inline]
fn liberties_iter(flags: [(Liberty, bool); 6]) -> impl Iterator<Item = Liberty> + use<> {
    flags.into_iter().filter_map(|(kind, used)| used.then_some(kind))
}

#[inline]
fn liberties_flags<W: WayView>(w: W, de: u32) -> [(Liberty, bool); 6] {
    let footway = w.has3(graph::W3_FOOTWAY)
        || (w.flags3() & !graph::W3_LEFT_HAND == 0
            && w.has(graph::W_BIKE)
            && matches!(w.rc(), RoadClass::Footway | RoadClass::Path | RoadClass::Platform)
            && w.bike_speed_fwd() <= 6.0
            && w.infra_best() != kinds::INFRA_PATH);
    [
        (Liberty::WrongWay, wrong_way(w, de)),
        (Liberty::Footway, footway),
        (Liberty::Alley, w.has3(graph::W3_ALLEY)),
        (Liberty::Private, w.has3(graph::W3_PRIVATE)),
        (Liberty::Pedestrian, w.rc() == RoadClass::Pedestrian),
        (Liberty::Stairs, w.rc() == RoadClass::Steps),
    ]
}

#[inline]
pub(super) fn liberties_of_view<W: WayView>(w: W, de: u32) -> impl Iterator<Item = Liberty> + use<W> {
    liberties_iter(liberties_flags(w, de))
}

/// Scofflaw is never stricter than an ordinary bike route: where its own
/// rules refuse a direction a bike may use (a public driveway, a busy
/// one-way, a one-way bikeway the wrong way), it rides or pushes as Direct
/// does.
pub(super) fn courier_priority_of<W: WayView>(w: W, de: u32, p: &Params) -> (f32, bool) {
    let own = courier_own_priority_of(w, de, p);
    if own.0 > 0.0 { own } else { bike_priority_of(w, de, 0.0) }
}

/// Whether scofflaw can open a way without ordinary bike access. Directional
/// limits still apply in the model; the importer uses this for node bans.
/// The liberty flags come from `tags::alleycat_flags` at build time.
pub fn alleycat_opens_way(w: &graph::WayInfo) -> bool {
    alleycat_opens_view(w)
}

#[inline(always)]
fn alleycat_opens_view<W: WayView>(w: W) -> bool {
    !w.has3(graph::W3_CLOSED)
        && !matches!(w.rc(), RoadClass::Motorway | RoadClass::Steps)
        && w.mtb() <= 2
        && w.sac() <= 1
        && w.has3(graph::W3_PRIVATE | graph::W3_FOOTWAY | graph::W3_ALLEY | graph::W3_PEDESTRIAN)
}

fn courier_own_priority_of<W: WayView>(w: W, de: u32, p: &Params) -> (f32, bool) {
    if w.has3(graph::W3_CLOSED) || w.rc() == RoadClass::Motorway || w.mtb() > 2 || w.sac() > 1 {
        return (0.0, false);
    }
    // Stairs keep the bike model's access, speed and pushing cost.
    if w.rc() == RoadClass::Steps {
        return bike_priority_of(w, de, 0.0);
    }
    // Wrong way only on a quiet street: not on a busier one, and not up a
    // one-way bikeway into the riders coming down it.
    if wrong_way(w, de) && (w.level() != kinds::QUIET || w.rc() == RoadClass::Cycleway || w.infra_best() == kinds::INFRA_PATH) {
        return (0.0, false);
    }
    let opened = alleycat_opens_view(w);
    if !w.has(graph::W_BIKE) && !opened {
        return (0.0, false);
    }
    if w.has(graph::W_BIKE) && !w.has(graph::W_BIKE_FWD | graph::W_BIKE_BWD) && !opened {
        return (0.0, false);
    }
    let network = match w.bike_net() {
        3 | 4 => 1.4,
        1 | 2 => 1.2,
        _ => 1.0,
    };
    let priority = liberties_of_view(w, de).fold(directional_priority(w, de & 1 == 1) * network, |pr, kind| pr * kind.factor(p));
    (priority, false)
}

/// Reference Calm model as written for GraphHopper, including its reading of
/// missing tags: no posted speed is infinitely fast, no lanes tag is one lane.
pub(super) fn reference_calm_streets<W: WayView>(wi: W, de: u32) -> f32 {
    let rc = wi.rc();
    let ms = wi.maxspeed(de & 1 == 1).unwrap_or(f32::INFINITY);
    let lanes = if wi.lanes() == 0 { 1 } else { wi.lanes() };
    let mut p = match rc {
        RoadClass::Primary => 0.1,
        RoadClass::Secondary if (55.0..150.0).contains(&ms) || lanes >= 4 => 0.25,
        RoadClass::Secondary if ms <= 50.0 => 1.0,
        RoadClass::Secondary => 0.6,
        RoadClass::Tertiary => 1.3,
        RoadClass::Residential | RoadClass::Unclassified | RoadClass::LivingStreet => 0.95,
        RoadClass::Service => 0.35,
        RoadClass::Cycleway => 1.4,
        _ => 1.0,
    };
    if (64.0..150.0).contains(&ms) && rc != RoadClass::Cycleway {
        p *= 0.3;
    }
    if wi.bike_net() != 0 && rc != RoadClass::Primary && rc != RoadClass::Secondary {
        p *= 1.6;
    }
    p
}

/// Reference Direct bike model: prefers faster direct arterials and secondary
/// streets using GraphHopper's reading of missing tags.
pub(super) fn direct_streets<W: WayView>(wi: W, de: u32) -> f32 {
    let ms = wi.maxspeed(de & 1 == 1).unwrap_or(f32::INFINITY);
    let lanes = if wi.lanes() == 0 { 1 } else { wi.lanes() };
    let mut p = match wi.rc() {
        RoadClass::Service => 0.5,
        RoadClass::Residential | RoadClass::Unclassified | RoadClass::LivingStreet => 0.85,
        RoadClass::Tertiary => 1.1,
        RoadClass::Secondary => 1.4,
        RoadClass::Primary if lanes >= 4 => 0.6,
        _ => 1.0,
    };
    if (64.0..150.0).contains(&ms) {
        p *= 0.5;
    }
    p
}

/// Explore bike street rules: favours paths, side streets and walking routes.
pub(super) fn explore_streets<W: WayView>(wi: W, way_flags: u32) -> f32 {
    let rc = wi.rc();
    let walking_route = wi.foot_net() != 0;
    let car_free = way_flags & graph::WF_CAR_FREE != 0;
    let mut p = 1.0;
    if matches!(rc, RoadClass::Path | RoadClass::Footway) {
        p *= 2.2;
    }
    if rc == RoadClass::Pedestrian {
        p *= 2.0;
    }
    if matches!(rc, RoadClass::Residential | RoadClass::LivingStreet) {
        p *= 1.8;
    }
    if rc == RoadClass::Cycleway {
        p *= 1.2;
    }
    if walking_route {
        p *= 1.5;
    }
    if !car_free {
        if matches!(rc, RoadClass::Primary | RoadClass::Trunk) {
            p *= 0.2;
        }
        if rc == RoadClass::Secondary && !walking_route {
            p *= 0.6;
        }
        if rc == RoadClass::Tertiary && !walking_route {
            p *= 0.8;
        }
    }
    p
}

/// Sidewinder's Safer bike rules: missing speed or lane tags stay unknown. A street with
/// no posted speed is judged by its class, not as infinitely fast; a missing
/// lanes tag is unknown, not one lane. A protected lane (`protected`) is a
/// cycleway beside the road, whatever the road, as the same track drawn as
/// its own way would be. A car-free street (`WF_CAR_FREE`) rides apart from
/// private motor traffic: as a cycleway when pure car-free, and at 1.25 when
/// shared with transit (`WF_BUS_BIKE`).
pub(super) fn calm_streets<W: WayView>(de: u32, wi: W, protected: bool, way_flags: u32) -> f32 {
    if protected {
        return if wi.bike_net() != 0 { 1.4 * 1.6 } else { 1.4 };
    }
    if way_flags & graph::WF_CAR_FREE != 0 {
        let base = if way_flags & graph::WF_BUS_BIKE != 0 { 1.25 } else { 1.4 };
        return if wi.bike_net() != 0 && wi.level() == kinds::QUIET { base * 1.6 } else { base };
    }
    let rc = wi.rc();
    let ms = wi.maxspeed(de & 1 == 1);
    let lanes = (wi.lanes() > 0).then_some(wi.lanes());
    let mut p = match rc {
        RoadClass::Primary | RoadClass::Trunk => 0.1,
        RoadClass::Secondary if ms.is_some_and(|s| s >= 55.0) || lanes.is_some_and(|l| l >= 4) => 0.25,
        RoadClass::Secondary if ms.is_some_and(|s| s <= 50.0) => 1.0,
        RoadClass::Secondary => 0.6,
        RoadClass::Tertiary => 1.3,
        RoadClass::Residential | RoadClass::Unclassified | RoadClass::LivingStreet => 0.95,
        RoadClass::Service => 0.35,
        RoadClass::Cycleway => 1.4,
        _ => 1.0,
    };
    if ms.is_some_and(|s| s >= 64.0) && rc != RoadClass::Cycleway {
        p *= 0.3;
    }
    // Bike routes pull only where the street itself is calm.
    if wi.bike_net() != 0 && wi.level() == kinds::QUIET {
        p *= 1.6;
    }
    p
}

/// GraphHopper's foot priority (foot.json over FootPriorityParser): 0 where
/// someone on foot can't go, or the trail's too hard (hike_rating 2 and up).
pub(super) fn foot_priority(g: &Graph, de: u32) -> f32 {
    let e = (de >> 1) as usize;
    match g.layout {
        graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => foot_priority_of(&ways_hot[edges_hot[e].way as usize], de),
        graph::GraphLayout::V4 { edge_way, ways, .. } => foot_priority_of(&ways[edge_way[e] as usize], de),
    }
}

#[inline]
pub(super) fn foot_priority_of<W: WayView>(wi: W, de: u32) -> f32 {
    let dir = if de & 1 == 1 { graph::FOOT_BWD } else { graph::FOOT_FWD };
    if wi.foot() & dir == 0 || wi.sac() >= 2 {
        return 0.0;
    }
    // On a walking route, GraphHopper keeps the way's priority UNCHANGED.
    let code = if wi.foot_net() != 0 { 10 } else { wi.foot_priority() };
    let mut p = f32::from(code) / 10.0;
    if wi.mtb() > 3 {
        p *= 0.7;
    }
    p
}

/// GraphHopper's foot speed, km/h: 5, 3 on steps, 2 on mountain trails, then
/// foot_elevation.json's slopes.
pub(super) fn foot_speed<W: WayView>(g: &Graph, de: u32, way: u32, len: f32, wi: W, slopes: bool) -> f32 {
    if wi.has(graph::W_FERRY) {
        return ferry_speed(g, way, len, 1.0, 15.0);
    }
    let mut v: f32 = match (wi.sac(), wi.rc()) {
        (1, _) => 5.0,
        (s, _) if s > 1 => 2.0,
        (_, RoadClass::Steps) => 3.0,
        _ => 5.0,
    };
    if !slopes {
        return v;
    }
    let slope = g.avg_slope(de);
    if slope >= 15.0 {
        v = v.min(1.5);
    } else if slope >= 7.0 {
        v = v.min(2.5);
    } else if slope >= 4.0 {
        v *= 0.85;
    } else if slope <= -4.0 {
        v *= 1.05;
    }
    v
}

/// How straight a stretch is: as the crow flies over its length (GraphHopper's curvature).
fn curvature(g: &Graph, de: u32) -> f32 {
    let e = (de >> 1) as usize;
    let he = g.hot_edge(e);
    let len = he.len;
    if len <= 0.0 {
        return 1.0;
    }
    if !g.street_context.is_empty() {
        let points = g.street_points(e);
        if points.len() != g.edge_points(e).len() {
            let point = |p: &[i32; 2]| [crate::geo::to_deg(p[0]), crate::geo::to_deg(p[1])];
            let length = points.windows(2).map(|p| haversine(point(&p[0]), point(&p[1]))).sum::<f64>() as f32;
            return (haversine(point(&points[0]), point(points.last().unwrap())) as f32 / length.max(1e-9)).min(1.0);
        }
    }
    (haversine(g.coord(he.from), g.coord(he.to)) as f32 / len).min(1.0)
}

/// Direct walking street rules.
pub(super) fn walk_direct_streets<W: WayView>(wi: W) -> f32 {
    match wi.rc() {
        RoadClass::Service => 0.6,
        RoadClass::Residential | RoadClass::Unclassified | RoadClass::LivingStreet => 0.9,
        RoadClass::Tertiary => 1.15,
        RoadClass::Secondary | RoadClass::Primary => 1.35,
        _ => 1.0,
    }
}

/// What Chill and Explore share: walking routes, tunnels and unmarked
/// crossings. A crossing is read from its node, as GraphHopper reads it,
/// and falls on the crosswalk or path that meets the street there (crossing
/// nodes are junctions here, so that's a path stretch with one at either
/// end), where that street is moderate or busy. Unlike GraphHopper, the
/// street's own stretches either side don't get it (walking along a street
/// with a crosswalk at every corner isn't crossing it), and nor does a quiet
/// side street's. A crosswalk way tagged unmarked counts too: wherever it
/// is in GraphHopper's models, and with `quiet_unmarked_crossings` only over
/// a street with traffic, or one it can't tell (the way doesn't meet a
/// street at either end), so a sidewalk round the block costs no more than
/// walking in the quiet street beside it.
fn walk_route_and_crossing_priority<W: WayView>(g: &Graph, de: u32, wi: W, route: f32, tunnel: f32, quiet_unmarked: bool) -> f32 {
    let mut p = 1.0;
    if wi.foot_net() != 0 {
        p *= route;
    }
    if wi.has(graph::W_TUNNEL) {
        p *= tunnel;
    }
    if wi.has2(graph::W2_CROSSING_SIGNALS) {
        return p;
    }
    let path = wi.rc().is_path() || wi.has2(graph::W2_CROSSING);
    let unmarked_flag = wi.has2(graph::W2_CROSSING_UNMARKED);
    if !unmarked_flag && !path {
        return p;
    }
    if unmarked_flag && !quiet_unmarked {
        return p * 0.4;
    }
    let (tail, head) = g.endpoints(de);
    // Across a street with traffic: an unmarked crossing of a quiet side
    // street is how a sidewalk goes round the block.
    let across_traffic = |v: u32| {
        g.node_flags[v as usize] & u32::from(kinds::N_CROSSING_UNMARKED) != 0
            && g.out_arcs(v).iter().any(|&a| {
                let (rc, lv, _) = g.way_walk_facts_of(a);
                !rc.is_path() && lv >= kinds::MODERATE
            })
    };
    // A signal on this crossing way controls its approach; another arm's
    // signals do not. Keep the node flags intact for those other movements.
    // The most traffic on a street meeting this crosswalk at either end.
    let crossed = || {
        [tail, head]
            .into_iter()
            .flat_map(|v| {
                g.out_arcs(v).iter().filter_map(|&a| {
                    let (rc, lv, f2) = g.way_walk_facts_of(a);
                    (!rc.is_path() && f2 & graph::W2_CROSSING == 0).then_some(lv)
                })
            })
            .max()
    };
    let unmarked_way = unmarked_flag && crossed().is_none_or(|level| level >= kinds::MODERATE);
    if unmarked_way || (path && (across_traffic(tail) || across_traffic(head))) {
        p *= 0.4;
    }
    p
}

/// Whether stretch `e` qualifies for `vibrant_busy_factor` (instead of the
/// harsher arterial `beside_busy_factor`) when walking beside a busy street.
/// Uses graded `.char` scores when loaded (`vibrant >= 0.40 || max(indie,
/// nightlife, food) >= 0.50`), falling back to `AREA_VIBRANT*` when `.char` is absent.
#[inline]
pub(super) fn walk_is_vibrant_busy(g: &Graph, e: usize, p: &Params) -> bool {
    if let Some(ch) = g.character.as_ref() {
        let Some(packed) = g.char_scores_packed(e) else {
            return false;
        };
        let score = |builtin: usize| -> f32 {
            let Some(slot) = ch.builtin_slots[builtin] else {
                return 0.0;
            };
            let s = usize::from(slot);
            let byte = packed[s >> 1];
            let nib = if s & 1 == 0 { byte & 0x0f } else { byte >> 4 };
            f32::from(nib) / 15.0
        };
        score(graph::CH_VIBRANT) >= 0.40 || score(graph::CH_INDIE) >= 0.50 || score(graph::CH_NIGHTLIFE) >= 0.50 || score(graph::CH_FOOD) >= 0.50
    } else {
        g.area(e) & vibrant_flag(g, p) != 0
    }
}

/// Graph-area rules for walking: in a park, beside a busy street (softer when
/// the street is vibrant), and passing sights. Street-character channels
/// (including `vibrant`) are evaluated separately by `Metric::char_priority`.
pub(super) fn walk_area_priority(g: &Graph, de: u32, p: &Params) -> f32 {
    let e = (de >> 1) as usize;
    let a = g.area(e);
    let mut f = 1.0;
    if a & graph::AREA_PARK != 0 {
        f *= p.park_factor;
    }
    if a & graph::AREA_BUSY != 0 {
        if p.beside_busy_factor == p.vibrant_busy_factor {
            f *= p.beside_busy_factor;
        } else if walk_is_vibrant_busy(g, e, p) {
            f *= p.vibrant_busy_factor;
        } else {
            f *= p.beside_busy_factor;
        }
    }
    f * sight_priority(a, p.sight_factor)
}

/// The area flag a model reads for a vibrant block (`Params::places_vibrant`).
#[inline]
pub fn vibrant_flag(_g: &Graph, p: &Params) -> u8 {
    if p.places_vibrant { graph::AREA_VIBRANT_EXPLORE } else { graph::AREA_VIBRANT }
}

/// A stretch's sight factor: `top` at the highest grade, its share of the
/// rise below, 1 without a sight.
#[inline]
pub fn sight_priority(area: u8, top: f32) -> f32 {
    let grade = graph::sight_grade(area);
    if grade == 0 || top == 1.0 {
        return 1.0;
    }
    1.0 + (top - 1.0) * f32::from(grade) / f32::from(graph::SIGHT_GRADES)
}

/// Chill walking street rules.
pub(super) fn walk_calm_streets<W: WayView>(g: &Graph, de: u32, wi: W, quiet_unmarked: bool) -> f32 {
    let p = match wi.rc() {
        RoadClass::Pedestrian | RoadClass::LivingStreet => 1.4,
        RoadClass::Path => 1.2,
        RoadClass::Service => 0.6,
        _ => 1.0,
    };
    p * walk_route_and_crossing_priority(g, de, wi, 1.3, 0.6, quiet_unmarked)
}

/// Explore walking street rules.
pub(super) fn walk_explore_streets<W: WayView>(g: &Graph, de: u32, wi: W, quiet_unmarked: bool) -> f32 {
    let rc = wi.rc();
    let p = match rc {
        RoadClass::Pedestrian | RoadClass::LivingStreet => 1.8,
        RoadClass::Path => 1.4,
        RoadClass::Footway if curvature(g, de) < 0.9 => 1.4,
        RoadClass::Service => 0.5,
        _ => 1.0,
    };
    p * walk_route_and_crossing_priority(g, de, wi, 1.6, 0.5, quiet_unmarked)
}

/// Step-free walking rules: penalize steps, steep slopes, rough ground, and narrow ways.
pub(super) fn step_free_priority<W: WayView>(g: &Graph, de: u32, wi: W, rough: bool) -> f32 {
    let slope = g.avg_slope(de);
    let mut p = 1.0;
    if wi.rc() == RoadClass::Steps {
        p *= 0.01;
    }
    if slope.abs() > 5.0 {
        p *= 0.1;
    }
    if slope.abs() > 3.0 {
        p *= 0.3;
    }
    if rough {
        p *= 0.2;
    }
    match wi.smoothness() {
        1 | 2 => p *= 1.8,
        4..=8 => p *= 0.1,
        _ => {}
    }
    if wi.rc() == RoadClass::Pedestrian {
        p *= 2.0;
    }
    if wi.max_width() != graph::NO_WIDTH && wi.max_width() < 15 {
        p *= 0.3;
    }
    p
}

/// The incoming travel direction and outgoing ray must cross the street's
/// line, rather than turn round its corner or run along it.
pub(super) fn crosses_busy_line(incoming: f32, turn: f32) -> bool {
    let outgoing = angle_delta(turn as f64, incoming as f64);
    (25.0..=155.0).contains(&incoming.abs()) && (25.0..=155.0).contains(&outgoing.abs()) && incoming.is_sign_positive() == outgoing.is_sign_positive()
}

/// Whether a turn by `delta` (`angle_delta`, positive is right) crosses the
/// oncoming traffic: a left turn, or a right one where traffic drives on the left.
pub fn across_traffic(delta: f32, left_hand: bool) -> bool {
    if left_hand { delta > 0.0 } else { delta < 0.0 }
}

/// `angle_delta` for two stored bearings (hundredths of a degree): the same
/// value to the bit for every pair. Two bearings of 0 to 360 degrees differ
/// by a full turn at most, and the remainder of anything less is itself, so
/// it's left out.
#[inline]
pub fn bearing_delta(a: u16, b: u16) -> f32 {
    let mut d = f64::from(b) / 100.0 - f64::from(a) / 100.0;
    if d.abs() >= 360.0 {
        d %= 360.0;
    }
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    d as f32
}

/// The signed change of heading from `a` to `b`, degrees in (-180, 180]: positive is right.
pub fn angle_delta(a: f64, b: f64) -> f32 {
    let mut d = (b - a) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    d as f32
}
