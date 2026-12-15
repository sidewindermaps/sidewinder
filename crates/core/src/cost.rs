// Bike/foot profile weights, elevation rules and ferry speeds:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! What a route costs: each stretch of way, each turn.
//!
//! A metric is a model applied to the whole graph once: a weight for every
//! direction of every stretch (infinite where the rider can't go). Searching
//! then only adds numbers. Models are a small set (the profiles and the riders'
//! settings), so each metric is worked out once and kept.
//!
//! Weights follow GraphHopper's custom models, so tuning done on GraphHopper carries over:
//! weight = seconds ÷ priority + metres × distance influence ÷ 1000.

use crate::geo::haversine;
use crate::graph::{self, Graph};
use crate::kinds::{self, RoadClass};
use rayon::prelude::*;
use std::sync::Arc;

pub const INF: f32 = f32::INFINITY;

/// Bump whenever a change alters any model's stretch weights or turn and
/// crossing costs. Hierarchy weight files depend on these and are stamped
/// with this version. Keep the fixture's fingerprint in sync. 3: 0.13.0's
/// ferries take their whole way's length (a new map's weights differ from
/// what an older binary would compute on it). 4: Calm rides a
/// protected lane apart from the road's traffic (`protected_as_cycleway`); an
/// older binary must not read a newer map's regional landmarks as its own.
/// 5: restore a held track's priority in Alleycat too (#45 review); version
/// 4 Alleycat tables can overestimate those newly cheaper directions.
/// 6: entering a median link adds a busy crossing (#43); costs only rise,
/// so version 5 landmarks still bound the same maps and models.
/// 7: busy junctions and Calm tuning (#50, #53) only raise costs.
/// 8: chipseal rides at paved speed (#62), cheaper on maps built since, whose
/// landmarks are worked out anew; on older maps only pushing against a
/// one-way without foot access (#55) changes, and it only raises costs.
/// 9: side-qualified sidewalks change rebuilt maps (#58); crossing-way
/// signals lower walking crossing costs on existing maps (#59). Older
/// continental sets still bound; older affected walking tiles do not.
/// 10: a one-way's lanes count per direction in its traffic level (#73), on
/// maps built since; older maps' stored levels and weights are unchanged.
/// Also 10: graded busy riding (#75) only raises unprotected busy stretch costs;
/// version 9 landmarks still bound the same maps.
/// 11: crossing-way signals lower bike turns and Local/Explore walking
/// approach weights on existing maps (#76). Filter affected old tables.
/// Also 11: short-arc signal/stop distances (#77) can lower turn costs across
/// the date line on existing maps. Continental stretch-only sets still
/// bound; older turn-aware tiles on seam-spanning maps must be recalculated.
/// Rebuilt maps also store corrected bearings and elevation/area samples.
/// Not bumped for 1.4.1's sidewalks: Chill's and Explore's lower weights sit
/// behind new fields (`sidewalk_factor`, `quiet_unmarked_crossings`) left out
/// of every other model's JSON, so no stored set, tile or weights file is
/// read as theirs, and every other model's keys stay as they were.
pub const WEIGHTS_VERSION: u32 = 11;

/// Legacy parameter aliases accepted by `--params`: `(legacy, canonical)`.
pub const PARAM_ALIASES: [(&str, &str); 3] = [
    ("lively_factor", "vibrant_factor"),
    ("lively_busy_factor", "vibrant_busy_factor"),
    ("places_lively", "places_vibrant"),
];

/// A model: everything that decides what a route costs. The built-in profiles are
/// models; any field can be changed per run (`--params`) to try one thing at a
/// time.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Params {
    /// Street preferences on top of the bike profile: "safer", "gh-direct",
    /// "gh-fun", or "plain" / "none".
    pub rules: String,
    /// Car styles (#95): preference costs on top of the fastest drive, never
    /// below it, so the fastest's landmarks still bound them. None of them
    /// enters a route's time. Extra multiples of driving time on motorways
    /// and their ramps (no-motorways).
    pub car_motorway_extra: f32,
    /// Extra multiples on trunks and their ramps; zero in the shipped styles.
    pub car_trunk_extra: f32,
    /// Preference seconds for a real turn: more than 0.8 radians at a
    /// junction of three or more car roads (a step's left, right or sharp
    /// turn), or a U-turn (fewer-turns).
    pub car_turn_extra: f32,
    /// More seconds a real turn, per kilometre of the leg in a straight line,
    /// up to car_turn_max: a turn weighs about the same share of a short
    /// drive as of a long one.
    pub car_turn_per_km: f32,
    pub car_turn_max: f32,
    /// Preference seconds for a slight bend (0.2 to 0.8 radians) at a junction.
    pub car_bend_extra: f32,
    /// Car priority multiplier on toll roads (`CAR_TOLL`). 1 is neutral; below
    /// 1 avoids tolls. Omitted from serialized JSON at 1.0 so existing profile
    /// hashes stay unchanged.
    #[serde(default = "default_one", skip_serializing_if = "is_one")]
    pub car_toll_priority: f32,
    /// Car priority multiplier on car ferries (`CAR_FERRY`). 1 is neutral; below
    /// 1 avoids ferries. Omitted from serialized JSON at 1.0 so existing profile
    /// hashes stay unchanged.
    #[serde(default = "default_one", skip_serializing_if = "is_one")]
    pub car_ferry_priority: f32,
    /// The rider's settings, stacked on the profile's rules: a new rider
    /// (Safer only), a cargo bike, and hills avoided ("avoid"), sought ("seek")
    /// or neither ("any").
    pub new_rider: bool,
    /// Ride selected shortcuts at riding speed, with a cost for each metre.
    pub alleycat: bool,
    pub alleycat_wrong_way: f32,
    pub alleycat_footway: f32,
    pub alleycat_alley: f32,
    pub alleycat_private: f32,
    pub alleycat_pedestrian: f32,
    /// Priority multiplier on secondary roads for the new-rider modifier (0.1).
    pub new_rider_secondary: f32,
    pub cargo: bool,
    /// Prefer alleys: a public alley's priority times `alley_factor`, the
    /// profile's own, so it counts about 1.2 quiet streets.
    /// Alleycat raises its own alley factor instead.
    pub prefer_alleys: bool,
    pub alley_factor: f32,
    pub hills: String,
    /// How hard the hills rules pull: each of their factors raised to this
    /// power (1 uses the base hill weights as written).
    pub hills_strength: f32,
    /// On foot rather than by bike, with `rules` one of the walking models
    /// ("direct-walk", "local-walk", "explore-walk") or "none" / "plain"
    /// for the base profile alone.
    pub foot: bool,
    /// Opt-in side-of-street walking. Bikes always use direction-only states.
    pub sides: bool,
    /// Extra stretch cost on an explicitly absent sidewalk side; unknown stays neutral.
    pub absent_side_factor: f32,
    /// Walking: keep off steps, steep ramps and rough ground (step-free walk).
    pub step_free: bool,
    /// Walking: slower up slopes and a little faster down (GraphHopper's foot_elevation.json).
    pub walk_slopes: bool,
    /// Seconds a kilometre of detour has to save (GraphHopper's distance_influence).
    pub distance_influence: f32,
    /// Turn and crossing costs, in seconds (none when `turns` is false).
    pub turns: bool,
    pub right: f32,
    pub left: f32,
    pub sharp_extra: f32,
    /// A U-turn; infinite (written `null` in JSON) where it's never allowed.
    #[serde(deserialize_with = "f32_or_never")]
    pub u_turn: f32,
    /// Turning onto or off a busy street across its traffic (left, or right
    /// where traffic drives on the left): without a light, and at one.
    pub left_across_busy: f32,
    pub left_across_busy_light: f32,
    /// Joining a busy street from a quieter way, in either turn direction.
    pub enter_busy: f32,
    /// Crossing a busy street: without a light, and at one.
    pub cross_busy: f32,
    pub cross_busy_light: f32,
    /// Crossing a moderate street without a light, from quiet streets.
    pub cross_moderate: f32,
    /// Passing a busy junction in traffic, or a busy arm while on a roundabout.
    pub through_busy: f32,
    pub through_busy_light: f32,
    /// By bike: price crossings at any angle.
    pub bike_crossings: bool,
    /// By bike: signal search radius, metres (0 uses the junction alone).
    pub crossing_signal_radius: f32,
    /// By bike: what a busy crossing or a turn across busy traffic pays, as a
    /// share of the unlit price, at an all-way stop within the signal radius
    /// (#37), and where a stop sign on the busy street's approach stops its
    /// traffic one way. 1, the default, is off.
    pub cross_stop_all_factor: f32,
    pub cross_stop_approach_factor: f32,
    /// On a leg at least long_leg_m long in a straight line, the search's bound
    /// times long_leg_weight (weighted A*, #13): with reopening, the route costs at most that
    /// many times the best, for a far smaller search. 1 is exact.
    pub long_leg_m: f32,
    pub long_leg_weight: f32,
    /// Weight applied on long legs when tighter regional estimates are available.
    pub tile_leg_weight: f32,
    /// A leg whose route runs more than this many times Direct's distance is
    /// searched again with a higher distance influence (`plan::capped`). 0 is off.
    pub detour_cap: f32,
    /// And at most this many metres longer than Direct's, where `detour_cap`
    /// would allow more (`plan::detour_limit`). 0 is no such limit.
    pub detour_extra_m: f32,
    /// Multiplier on the priority of busy streets.
    pub busy_factor: f32,
    /// Priority multiplier per traffic point above the busy line, using raw
    /// lanes and the ridden direction's posted speed. 1 is off; (0, 1] only
    /// raises costs. Protected riding stays quiet and never pays this.
    pub busy_grade: f32,
    /// Multiplier on the priority of moderate streets.
    pub moderate_factor: f32,
    /// By bike: a direction with a protected lane (a track, or paint behind
    /// something physical, mapped by the cycling-tags rules into
    /// `WayInfo::infra_for`) rides beside the road, not in its traffic
    /// (#45). It's priced as a cycleway, without the road's busy, moderate or
    /// class penalties; joining it isn't joining the traffic; and crossing a
    /// busy street from it is priced as from a path. Turning across the
    /// road's own traffic still is.
    pub protected_as_cycleway: bool,
    /// Multiplier on footways, sidewalks and paths not marked for bikes
    /// (riding them means pushing, or riding where people walk).
    pub footway_factor: f32,
    /// By bike: multipliers on stretches in parks and on vibrant blocks (the
    /// graph's map areas, `sidewinder areas`): what makes Explore interesting.
    pub park_factor: f32,
    /// Multiplier on stretches on vibrant blocks.
    #[serde(alias = "lively_factor")]
    pub vibrant_factor: f32,
    /// On foot: multiplier on stretches beside a busy street that isn't vibrant,
    pub beside_busy_factor: f32,
    /// and on those beside one that is.
    #[serde(alias = "lively_busy_factor")]
    pub vibrant_busy_factor: f32,
    /// Explore: multiplier on a stretch passing a sight worth a
    /// detour (within 40 m, `graph::sight_grade`), at the top grade
    /// (detourScore 10); a lower grade gets its share of the rise.
    pub sight_factor: f32,
    /// Explore: vibrant blocks as the region's independent places
    /// make them (`graph::AREA_VIBRANT_EXPLORE`, where the map's areas have
    /// them), not the extract's count of shops and eateries. Other
    /// models keep the extract's.
    #[serde(alias = "places_lively")]
    pub places_vibrant: bool,
    /// A custom profile's road-type preferences: a multiplier on each road
    /// class's priority, by `RoadClass`, with `ALLEY` for a service road
    /// that's an alley; a protected lane counts as a cycleway where the model
    /// rides it as one.
    pub class_dials: [f32; CLASS_DIALS],
    /// A custom profile's `fastRoads`: a multiplier on the priority of a road
    /// posted at 64 km/h or more in the ridden direction, or with four lanes
    /// or more, whatever its class (not a cycleway, nor a protected lane the
    /// model rides apart from the road).
    pub fast_road_factor: f32,
    /// On foot: a multiplier on a sidewalk's priority (a way tagged
    /// `footway=sidewalk`, not its crossings), so a walk takes a sidewalk
    /// mapped beside a street rather than the street's roadway.
    pub sidewalk_factor: f32,
    /// On foot, under the walking rules ("local-walk", "explore-walk"): a
    /// crosswalk tagged unmarked over a quiet street keeps its priority, as an
    /// unmarked crossing node there already does, rather than the rules' 0.4.
    pub quiet_unmarked_crossings: bool,
    /// A custom profile (v2's preferences, or blank), not a built-in: the
    /// server keeps its metric in a bounded cache rather than for good.
    /// Never in the model's JSON, so never in a key.
    #[serde(skip)]
    pub custom: bool,
}

/// Entries in `Params::class_dials`: one a road class, and the alley's.
pub const CLASS_DIALS: usize = 21;
/// The alley's entry in `Params::class_dials` (a service road with `service=alley`).
pub const ALLEY: usize = 20;

/// Zero-overhead read-only view over either a v4 `&WayInfo` or a v5 `&HotWay`
/// so `Metric::compute` never packs 32-byte `HotWay` structs on live v4 graphs.
trait WayView: Copy {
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
fn class_dial_index_view<W: WayView>(wi: W, protected: bool) -> usize {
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
fn fast_road<W: WayView>(wi: W, de: u32) -> bool {
    wi.maxspeed(de & 1 == 1).is_some_and(|s| s >= 64.0) || wi.lanes() >= 4
}

fn default_one() -> f32 {
    1.0
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

/// An f32, or `null` for infinity: JSON has no infinity, and serde_json
/// writes it as null.
fn f32_or_never<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    let v: Option<f32> = serde::Deserialize::deserialize(d)?;
    Ok(v.unwrap_or(INF))
}

impl Default for Params {
    fn default() -> Self {
        Params {
            rules: "none".into(),
            car_motorway_extra: 0.0,
            car_trunk_extra: 0.0,
            car_turn_extra: 0.0,
            car_turn_per_km: 0.0,
            car_turn_max: 0.0,
            car_bend_extra: 0.0,
            car_toll_priority: 1.0,
            car_ferry_priority: 1.0,
            new_rider: false,
            alleycat: false,
            alleycat_wrong_way: 0.5,
            alleycat_footway: 0.5,
            alleycat_alley: 0.9,
            alleycat_private: 0.4,
            alleycat_pedestrian: 0.7,
            new_rider_secondary: 0.1,
            cargo: false,
            prefer_alleys: false,
            alley_factor: 1.0,
            hills: "any".into(),
            hills_strength: 1.0,
            foot: false,
            sides: false,
            absent_side_factor: 1.0,
            step_free: false,
            walk_slopes: true,
            distance_influence: 120.0,
            turns: false,
            right: 0.0,
            left: 0.0,
            sharp_extra: 0.0,
            u_turn: INF,
            left_across_busy: 0.0,
            left_across_busy_light: 0.0,
            enter_busy: 0.0,
            cross_busy: 0.0,
            cross_busy_light: 0.0,
            cross_moderate: 0.0,
            through_busy: 0.0,
            through_busy_light: 0.0,
            bike_crossings: false,
            crossing_signal_radius: 0.0,
            cross_stop_all_factor: 1.0,
            cross_stop_approach_factor: 1.0,
            long_leg_m: 25_000.0,
            long_leg_weight: 1.0,
            tile_leg_weight: 1.0,
            detour_cap: 0.0,
            detour_extra_m: 0.0,
            busy_factor: 1.0,
            busy_grade: 1.0,
            moderate_factor: 1.0,
            protected_as_cycleway: false,
            footway_factor: 1.0,
            park_factor: 1.0,
            vibrant_factor: 1.0,
            beside_busy_factor: 1.0,
            vibrant_busy_factor: 1.0,
            sight_factor: 1.0,
            places_vibrant: false,
            class_dials: [1.0; CLASS_DIALS],
            fast_road_factor: 1.0,
            sidewalk_factor: 1.0,
            quiet_unmarked_crossings: false,
            custom: false,
        }
    }
}

/// A built-in model's canonical name: historical aliases (calm, alleycat,
/// walk-local, wander, etc.) are still accepted wherever a model is named
/// (`Params::builtin`, `landmarks --models`, `hierarchy --customize`), so
/// deploy scripts and notes can follow. Any other name comes back as given.
pub fn canonical_model(name: &str) -> &str {
    match name {
        "calm" => "safer",
        "alleycat" => "scofflaw",
        "walk-local" => "walk-chill",
        "car-no-motorways" => "car-no-highways",
        other => other,
    }
}

impl Params {
    /// Whether this is the car model (`builtin("car")`).
    #[inline]
    pub fn is_car(&self) -> bool {
        self.rules == "car"
    }

    /// Whether every turn and crossing price is at least nothing, so that
    /// dropping one is a relaxation. Experimental CLI parameters may make
    /// one negative.
    pub fn nonnegative_turns(&self) -> bool {
        ((self.u_turn.is_finite() && self.u_turn >= 0.0) || self.u_turn == INF)
            && [
                self.right,
                self.left,
                self.sharp_extra,
                self.left_across_busy,
                self.left_across_busy_light,
                self.enter_busy,
                self.cross_busy,
                self.cross_busy_light,
                self.cross_moderate,
                self.through_busy,
                self.through_busy_light,
                self.cross_stop_all_factor,
                self.cross_stop_approach_factor,
                self.car_turn_extra,
                self.car_bend_extra,
            ]
            .into_iter()
            .all(|price| price.is_finite() && price >= 0.0)
    }

    /// The model for a request: its mode, profile and rider's settings.
    pub fn for_request(mode: &str, profile: &str, new_rider: bool, cargo: bool, hills: &str, step_free: bool, prefer_alleys: bool) -> anyhow::Result<Params> {
        let foot = match mode {
            "bike" => false,
            "foot" => true,
            other => anyhow::bail!("There's no {other} profile."),
        };
        // On foot: Chill, Direct and Explore walks.
        let mut p = match (foot, profile) {
            (false, "calm") => Params::builtin("safer", None)?,
            (false, "direct") => Params::builtin("direct", None)?,
            (false, "alleycat") => Params::builtin("scofflaw", None)?,
            (false, "wander" | "explore") => Params::builtin("explore", None)?,
            (true, "calm") => Params::builtin("walk-chill", None)?,
            (true, "direct") => Params::builtin("walk-direct", None)?,
            (true, "wander" | "explore") => Params::builtin("walk-explore", None)?,
            (_, other) => anyhow::bail!("There's no {other} kind of route."),
        };
        // A new rider's setting only shapes Safer by bike, and cargo is a bike's;
        // step-free is a walker's. Hills count for both.
        p.new_rider = !foot && new_rider && profile == "calm";
        p.cargo = !foot && !p.alleycat && cargo;
        p.step_free = foot && step_free;
        // Alleys are a bike's; Direct has no alley factor, and Alleycat
        // doubles its own (1.5, a little dearer than a street, to 3.0).
        p.prefer_alleys = !foot && !p.alleycat && prefer_alleys && p.alley_factor != 1.0;
        if p.alleycat && prefer_alleys {
            p.alleycat_alley = 3.0;
        }
        p.hills = match hills {
            "avoid" | "seek" => hills.to_string(),
            _ => "any".to_string(),
        };
        // Hilliness rules squared by bike: cuts steep climbing strongly for
        // minimal detour; seeking hills and walks stay at strength 1.
        if p.hills == "avoid" && !foot {
            p.hills_strength = 2.0;
        }
        Ok(p)
    }

    /// A built-in profile's model by name, with any overrides (a JSON object)
    /// applied. The old names still work: calm is safer, alleycat scofflaw,
    /// walk-local walk-chill and car-no-motorways car-no-highways.
    pub fn builtin(name: &str, overrides: Option<&str>) -> anyhow::Result<Params> {
        let base = match canonical_model(name) {
            // Safer bike profile: balances calm streets, protected bike lanes,
            // and busy-crossing / busy-junction avoidance.
            "safer" => Params {
                rules: "safer".into(),
                turns: true,
                right: 16.0,
                left: 16.0,
                sharp_extra: 5.0,
                u_turn: 120.0,
                left_across_busy: 45.0,
                left_across_busy_light: 15.0,
                enter_busy: 45.0,
                cross_busy: 80.0,
                cross_busy_light: 12.0,
                cross_moderate: 8.0,
                through_busy: 80.0,
                through_busy_light: 12.0,
                distance_influence: 200.0,
                bike_crossings: true,
                crossing_signal_radius: 25.0,
                busy_factor: 0.4,
                // #75: keep the newly busy one-ways at 0.4, then grade
                // busier riding. Stronger grades worsened old-level exposure.
                busy_grade: 0.9,
                moderate_factor: 0.75,
                // A track beside a busy road isn't riding in its traffic
                // (#45; MEASUREMENTS, "Protected lanes in Calm").
                protected_as_cycleway: true,
                footway_factor: 0.7,
                // Calm: a service road 0.35, a residential street 0.95.
                alley_factor: 3.3,
                // Long-leg heuristic inflation (#13): initially measured +0.9% at
                // worst, for a tenth of the search on most.
                long_leg_weight: 1.2,
                // With L03's tiles: within 0.002% of the best on every long
                // and dense trip measured (MEASUREMENTS, "Turn-clipped potentials").
                tile_leg_weight: 1.01,
                // At most twice Direct's distance on a leg (DECISIONS,
                // 2026-10-15): 5 of 447 bench legs, none in the US.
                detour_cap: 2.0,
                // Twice Direct is fine across town, not for a day's ride: no
                // leg runs more than 25 km past Direct (LA > Oceanside, 2026-10-18).
                detour_extra_m: 25_000.0,
                ..Params::default()
            },
            // Direct with 5 s a turn: ~10% fewer turns at no extra distance.
            "direct" => Params {
                rules: "gh-direct".into(),
                distance_influence: 100.0,
                turns: true,
                right: 5.0,
                left: 5.0,
                // Long-leg heuristic inflation (#13): initially measured +0.22% at worst.
                long_leg_weight: 1.05,
                ..Params::default()
            },
            // Saved ride legs: 262 near answers; a stronger footway preference
            // adds two answers but sends more rides off their intended line.
            // Alleys don't draw the route (#121): Direct prices a service
            // road at 0.5 and a residential street at 0.85, so 1.7 would make
            // an alley cost like a street, and 1.5 leaves it a little dearer,
            // so a tie never picks a longer line than Direct's.
            "scofflaw" => Params {
                alleycat: true,
                alleycat_wrong_way: 0.9,
                alleycat_footway: 0.9,
                alleycat_alley: 1.5,
                alleycat_private: 0.4,
                alleycat_pedestrian: 1.0,
                // Exact: not measured on long legs (#13).
                long_leg_weight: 1.0,
                ..Params::builtin("direct", None)?
            },
            // Explore: drawn to parks (x2), vibrant blocks (x1.4), and sights,
            // while pricing turns and unlit crossings of busy traffic.
            "explore" => Params {
                rules: "gh-fun".into(),
                distance_influence: 25.0,
                turns: true,
                right: 6.0,
                left: 6.0,
                busy_factor: 0.8,
                left_across_busy: 45.0,
                left_across_busy_light: 7.0,
                cross_busy: 40.0,
                cross_busy_light: 6.0,
                bike_crossings: true,
                crossing_signal_radius: 25.0,
                park_factor: 2.0,
                vibrant_factor: 1.4,
                // Past sights worth a detour (#128): x3 for a detourScore of
                // 10, x1.3 for a 4. On St. Louis's 38 rides: 307 -> 346
                // sights passed, parks 0.4-0.6 points lower, distance -0.4% / +0.3%.
                sight_factor: 3.0,
                places_vibrant: true,
                // explore_streets: a service road 1.0, a residential street 1.8.
                alley_factor: 2.2,
                ..Params::default()
            },
            // Chill and Explore keep off busy streets; Explore favours parks
            // and curbs detours for vibrant blocks. Explore prices non-vibrant busy
            // streets at 2×; Chill keeps 5×, tuned on walking benchmarks
            // while holding unlit crossing counts steady.
            //
            // Sidewinder's walks also pay a fixed cost for crossing a busy street
            // without a light (60 s, 120 for Chill), and a third of that for a
            // moderate one (Metric::walk_crossing); no other turn costs.
            // A busy street on a vibrant block costs a little too (×0.8, #36):
            // fewer walks run beside one, and South Grand's still do.
            //
            // Chill and Explore take a sidewalk mapped beside a quiet street
            // over its roadway: an unmarked crosswalk over a quiet street
            // costs nothing extra, as an unmarked crossing node there
            // doesn't, and a sidewalk counts 1.1 times its street.
            "walk-chill" => Params {
                beside_busy_factor: 0.2,
                vibrant_busy_factor: 0.8,
                ..with_sidewalks(with_walk_crossing_costs(
                    Params {
                        rules: "local-walk".into(),
                        foot: true,
                        distance_influence: 300.0,
                        park_factor: 1.3,
                        vibrant_factor: 1.3,
                        ..Params::default()
                    },
                    120.0,
                ))
            },
            "walk-direct" => with_walk_crossing_costs(
                Params {
                    rules: "direct-walk".into(),
                    foot: true,
                    distance_influence: 100.0,
                    ..Params::default()
                },
                60.0,
            ),
            "walk-explore" => Params {
                beside_busy_factor: 0.5,
                vibrant_busy_factor: 0.8,
                park_factor: 2.5,
                vibrant_factor: 1.4,
                // Past sights (#128): x4 for a detourScore of 10, x1.4 for a
                // 4. St. Louis benchmark walks pass 49 -> 91 sights with parks and
                // distance held steady.
                sight_factor: 4.0,
                places_vibrant: true,
                distance_influence: 60.0,
                ..with_sidewalks(with_walk_crossing_costs(
                    Params {
                        rules: "explore-walk".into(),
                        foot: true,
                        ..Params::default()
                    },
                    60.0,
                ))
            },
            // Blank by bike: the bike profile's own sense of streets, Direct's
            // detour and turn prices,
            // half Safer's crossing prices (each within a 0.2-5 preference of
            // every built-in's), Safer's lit and stop-sign readings of a
            // crossing and its detour cap, and protected lanes ridden as the
            // cycleways they are. What custom profiles start from.
            "bike-blank" => Params {
                rules: "none".into(),
                distance_influence: 100.0,
                turns: true,
                right: 5.0,
                left: 5.0,
                bike_crossings: true,
                crossing_signal_radius: 25.0,
                cross_busy: 40.0,
                cross_busy_light: 6.0,
                left_across_busy: 22.0,
                left_across_busy_light: 8.0,
                enter_busy: 22.0,
                through_busy: 40.0,
                through_busy_light: 6.0,
                cross_moderate: 4.0,
                protected_as_cycleway: true,
                places_vibrant: true,
                detour_cap: 2.0,
                detour_extra_m: 25_000.0,
                ..Params::default()
            },
            // Blank on foot: Direct's walk without its street table.
            "walk-blank" => Params {
                rules: "none".into(),
                ..Params::builtin("walk-direct", None)?
            },
            // The fastest drive on empty roads (#91, docs/DRIVING.md section 2):
            // a stretch's time at its stored car speed, and the turn delays,
            // waits and bans of `Metric::car_turn`. Its rules match no rider
            // model's, so no rider's landmarks or tiles are ever picked for it.
            "car" => Params {
                rules: "car".into(),
                distance_influence: 0.0,
                turns: true,
                u_turn: 20.0,
                ..Params::default()
            },
            // A motorway or its ramp costs three times its driving time: one
            // stays on a drive only where the way round takes three times as
            // long, or there's none (#95). Searched exactly, under the
            // fastest's landmarks, which bound it loosely.
            "car-no-highways" => Params {
                car_motorway_extra: 2.0,
                ..Params::builtin("car", None)?
            },
            // A real turn costs 5.5 s a kilometre of the leg as the crow
            // flies, up to 5 minutes (from 55 km): about 3% of a 5 km drive,
            // 10% of a 60 km one, whose turns are mostly at its ends (#95).
            "car-fewer-turns" => Params {
                car_turn_per_km: 5.5,
                car_turn_max: 300.0,
                ..Params::builtin("car", None)?
            },
            // Blank by car: neutral road classes, tolls and ferries, with
            // modest baseline turn and distance prices so every car preference
            // turns cleanly up and down.
            "car-blank" => Params {
                car_turn_extra: 10.0,
                distance_influence: 20.0,
                ..Params::builtin("car", None)?
            },
            other => anyhow::bail!(
                "no model called {other}: safer, direct, scofflaw, explore, bike-blank, walk-chill, walk-direct, walk-explore, walk-blank, car, car-no-highways, car-fewer-turns, car-blank (calm, alleycat, walk-local and car-no-motorways are the old names of four of them)"
            ),
        };
        let Some(o) = overrides else {
            let mut base = base;
            base.normalize_and_validate()?;
            return Ok(base);
        };
        let mut v = serde_json::to_value(&base)?;
        let o: serde_json::Value = serde_json::from_str(o)?;
        for (k, x) in o.as_object().ok_or_else(|| anyhow::anyhow!("--params must be a JSON object"))? {
            let k = PARAM_ALIASES.iter().find(|(old, _)| old == k).map_or(k.as_str(), |(_, canon)| canon);
            if v.get(k).is_none() && !matches!(k, "car_toll_priority" | "car_ferry_priority") {
                anyhow::bail!("no parameter called {k}");
            }
            v[k] = x.clone();
        }
        let mut p: Params = serde_json::from_value(v)?;
        p.normalize_and_validate()?;
        Ok(p)
    }

    /// Normalizes `-0.0` to `0.0` across all float parameters and verifies that
    /// every parameter satisfies finiteness and domain bounds.
    fn normalize_and_validate(&mut self) -> anyhow::Result<()> {
        let mut scalars: [(&str, &mut f32); 48] = [
            ("car_motorway_extra", &mut self.car_motorway_extra),
            ("car_trunk_extra", &mut self.car_trunk_extra),
            ("car_turn_extra", &mut self.car_turn_extra),
            ("car_turn_per_km", &mut self.car_turn_per_km),
            ("car_turn_max", &mut self.car_turn_max),
            ("car_bend_extra", &mut self.car_bend_extra),
            ("car_toll_priority", &mut self.car_toll_priority),
            ("car_ferry_priority", &mut self.car_ferry_priority),
            ("alleycat_wrong_way", &mut self.alleycat_wrong_way),
            ("alleycat_footway", &mut self.alleycat_footway),
            ("alleycat_alley", &mut self.alleycat_alley),
            ("alleycat_private", &mut self.alleycat_private),
            ("alleycat_pedestrian", &mut self.alleycat_pedestrian),
            ("new_rider_secondary", &mut self.new_rider_secondary),
            ("alley_factor", &mut self.alley_factor),
            ("hills_strength", &mut self.hills_strength),
            ("absent_side_factor", &mut self.absent_side_factor),
            ("distance_influence", &mut self.distance_influence),
            ("right", &mut self.right),
            ("left", &mut self.left),
            ("sharp_extra", &mut self.sharp_extra),
            ("left_across_busy", &mut self.left_across_busy),
            ("left_across_busy_light", &mut self.left_across_busy_light),
            ("enter_busy", &mut self.enter_busy),
            ("cross_busy", &mut self.cross_busy),
            ("cross_busy_light", &mut self.cross_busy_light),
            ("cross_moderate", &mut self.cross_moderate),
            ("through_busy", &mut self.through_busy),
            ("through_busy_light", &mut self.through_busy_light),
            ("crossing_signal_radius", &mut self.crossing_signal_radius),
            ("cross_stop_all_factor", &mut self.cross_stop_all_factor),
            ("cross_stop_approach_factor", &mut self.cross_stop_approach_factor),
            ("long_leg_m", &mut self.long_leg_m),
            ("long_leg_weight", &mut self.long_leg_weight),
            ("tile_leg_weight", &mut self.tile_leg_weight),
            ("detour_cap", &mut self.detour_cap),
            ("detour_extra_m", &mut self.detour_extra_m),
            ("busy_factor", &mut self.busy_factor),
            ("busy_grade", &mut self.busy_grade),
            ("moderate_factor", &mut self.moderate_factor),
            ("footway_factor", &mut self.footway_factor),
            ("park_factor", &mut self.park_factor),
            ("vibrant_factor", &mut self.vibrant_factor),
            ("beside_busy_factor", &mut self.beside_busy_factor),
            ("vibrant_busy_factor", &mut self.vibrant_busy_factor),
            ("sight_factor", &mut self.sight_factor),
            ("fast_road_factor", &mut self.fast_road_factor),
            ("sidewalk_factor", &mut self.sidewalk_factor),
        ];
        for (name, v) in &mut scalars {
            if **v == 0.0 {
                **v = 0.0;
            }
            anyhow::ensure!(v.is_finite(), "{name} must be finite");
        }
        for (i, d) in self.class_dials.iter_mut().enumerate() {
            if *d == 0.0 {
                *d = 0.0;
            }
            anyhow::ensure!(d.is_finite(), "class_dials[{i}] must be finite");
        }
        if self.u_turn == 0.0 {
            self.u_turn = 0.0;
        }
        anyhow::ensure!(self.u_turn.is_finite() || self.u_turn == INF, "u_turn must be finite or +infinity");
        anyhow::ensure!(
            [
                self.car_motorway_extra,
                self.car_trunk_extra,
                self.car_turn_extra,
                self.car_turn_per_km,
                self.car_turn_max,
                self.car_bend_extra
            ]
            .into_iter()
            .all(|v| v >= 0.0),
            "Car preference costs must be finite and nonnegative"
        );
        anyhow::ensure!(self.car_toll_priority > 0.0, "car_toll_priority must be finite and more than 0");
        anyhow::ensure!(self.car_ferry_priority > 0.0, "car_ferry_priority must be finite and more than 0");
        for factor in [
            self.alleycat_wrong_way,
            self.alleycat_footway,
            self.alleycat_alley,
            self.alleycat_private,
            self.alleycat_pedestrian,
        ] {
            anyhow::ensure!(factor >= 0.0, "Alleycat priority factors must be finite and nonnegative");
        }
        anyhow::ensure!(self.busy_grade > 0.0 && self.busy_grade <= 1.0, "busy_grade must be in (0, 1]");
        anyhow::ensure!(self.absent_side_factor >= 1.0, "absent_side_factor must be finite and at least 1");
        anyhow::ensure!(self.sidewalk_factor > 0.0, "sidewalk_factor must be finite and more than 0");
        anyhow::ensure!(
            (0.0..=500.0).contains(&self.crossing_signal_radius),
            "crossing_signal_radius must be finite and in [0, 500]"
        );
        anyhow::ensure!(self.distance_influence >= 0.0, "distance_influence must be finite and nonnegative");
        anyhow::ensure!(self.detour_cap >= 0.0, "detour_cap must be finite and nonnegative");
        anyhow::ensure!(self.detour_extra_m >= 0.0, "detour_extra_m must be finite and nonnegative");
        anyhow::ensure!(self.long_leg_m >= 0.0, "long_leg_m must be finite and nonnegative");
        anyhow::ensure!(self.long_leg_weight >= 1.0, "long_leg_weight must be finite and at least 1");
        anyhow::ensure!(self.tile_leg_weight >= 1.0, "tile_leg_weight must be finite and at least 1");
        for (name, val) in [
            ("new_rider_secondary", self.new_rider_secondary),
            ("alley_factor", self.alley_factor),
            ("hills_strength", self.hills_strength),
            ("busy_factor", self.busy_factor),
            ("moderate_factor", self.moderate_factor),
            ("footway_factor", self.footway_factor),
            ("park_factor", self.park_factor),
            ("vibrant_factor", self.vibrant_factor),
            ("beside_busy_factor", self.beside_busy_factor),
            ("vibrant_busy_factor", self.vibrant_busy_factor),
            ("sight_factor", self.sight_factor),
            ("fast_road_factor", self.fast_road_factor),
        ] {
            anyhow::ensure!(val >= 0.0, "{name} must be finite and nonnegative");
        }
        for (i, d) in self.class_dials.iter().enumerate() {
            anyhow::ensure!(*d >= 0.0, "class_dials[{i}] must be finite and nonnegative");
        }
        Ok(())
    }
}

/// A model applied to a graph: what each direction of each stretch costs.
/// Weights are worked out as the search goes (`lazy`), or all at once and
/// kept (`cached`, 4 bytes per direction: about 640 MB for the whole US),
/// where a region is busy enough to want the speed.
#[derive(Clone)]
pub struct Metric<'g> {
    pub g: &'g Graph,
    pub p: Params,
    cache: Option<Arc<[f32]>>,
    /// A lazy metric's base weights and times, kept in a shared, bounded
    /// pool as they're worked out (#274): `compute`'s own, which read only
    /// `p` fields nothing changes afterwards (as `decided`'s).
    paged: Option<crate::weight_cache::PagedWeights>,
    pub side_source: Option<Arc<dyn crate::search::sides::Source>>,
    overlay: Option<Arc<Overlay>>,
    /// Signal proximity for bike crossing costs, shared by every model on the
    /// graph; walks retain their existing rules.
    bike_signals: Arc<Vec<u32>>,
    /// Junctions near an all-way stop, and near an approach stop (#37).
    bike_stops: Arc<(Vec<u32>, Vec<u32>)>,
    /// The least weight a metre can have, for A*'s estimate.
    pub min_per_m: f32,
    /// A customized junction hierarchy's estimate: its potential,
    /// what to divide it by and what to add a metre still to go
    /// (`cost::bound`; measurements may divide by under 1 for weighted A*
    /// on it). Served through `with_potential`.
    pub potential: Option<crate::hierarchy::Estimate>,
    /// Optional second certified hierarchy lower bound for `max(b1, b2)`
    /// guidance on loose custom profiles (`hierarchy::Pool::potentials_among`).
    pub secondary_potential: Option<crate::hierarchy::Estimate>,
    /// Exact public-network turn-table CCH for direct sub-millisecond queries (#273).
    pub turn_table: Option<Arc<crate::hierarchy::TurnTable>>,
    /// Symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`) providing
    /// true network-distance lower bounds for custom profiles and detour-cap proofs.
    pub dist_potential: Option<Arc<crate::hierarchy::distance::DistancePotentials>>,
    /// The car model (`Params::is_car`), decided once.
    car: bool,
    /// Private streets open to this view (#92, `rider_ends`): a request's
    /// own, never the shared weights. None: today's network.
    ends: Option<Arc<crate::rider_ends::View>>,
    /// The least weight a metre of an opened private street has (cached
    /// metrics on maps with them), for a view's estimate.
    opened_min_per_m: f32,
    /// An Alleycat view (#92): its weights read the areas of public streets.
    alleycat_view: bool,
    /// What `p` decides for every stretch and turn, worked out once. Code
    /// that changes `p` afterwards changes only fields these don't read
    /// (sides, a sided walk's absent-side factor, a drive's turn prices).
    decided: Decided,
    /// Whether any busy or crossing price can be charged (`busy_turns`).
    busy_turns: bool,
}

/// A model's street rules (`Params::rules`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rules {
    ReferenceCalm,
    Safer,
    Direct,
    Explore,
    DirectWalk,
    LocalWalk,
    ExploreWalk,
    Other,
}

/// A model's hill setting (`Params::hills`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hills {
    Any,
    Avoid,
    Seek,
    /// Not a setting: no hill rule, but not "any" either.
    Other,
}

/// What a model's `Params` decide for every stretch's weight, decided once
/// for the metric rather than once a stretch.
#[derive(Clone)]
struct Decided {
    rules: Rules,
    hills: Hills,
    /// A rider's setting or the hills' applies (`modifier_factors`).
    modifiers: bool,
    /// Some road type's dial isn't 1 (multiplying by 1 changes nothing).
    class_dials: bool,
    /// A park, vibrant block or sight changes a ride's priority.
    areas: bool,
    /// The hill rules' factors to the `hills_strength`, in the order
    /// `modifier_factors` applies them.
    hill: [f32; 8],
    /// `busy_grade` (clamped) to each half-point severity, 0 to 8.
    busy_grade: [f32; 17],
    /// Rough surface names, learnt as stretches ask.
    rough: Arc<RoughNames>,
}

impl Decided {
    fn new(p: &Params) -> Self {
        let rules = match p.rules.as_str() {
            "gh-calm" => Rules::ReferenceCalm,
            "safer" => Rules::Safer,
            "gh-direct" => Rules::Direct,
            "gh-fun" => Rules::Explore,
            "direct-walk" => Rules::DirectWalk,
            "local-walk" => Rules::LocalWalk,
            "explore-walk" => Rules::ExploreWalk,
            _ => Rules::Other,
        };
        let hills = match p.hills.as_str() {
            "any" => Hills::Any,
            "avoid" => Hills::Avoid,
            "seek" => Hills::Seek,
            _ => Hills::Other,
        };
        let k = p.hills_strength;
        let f = |x: f32| x.powf(k);
        let hill = match hills {
            Hills::Avoid => [f(0.4), f(0.7), f(1.3), f(1.2), 1.0, 1.0, 1.0, 1.0],
            Hills::Seek => [f(2.5), f(2.0), f(1.5), f(0.5), f(1.8), f(1.4), f(0.7), f(1.3)],
            _ => [1.0; 8],
        };
        let grade = p.busy_grade.clamp(0.0, 1.0);
        Decided {
            rules,
            hills,
            modifiers: p.new_rider || p.cargo || p.prefer_alleys || hills != Hills::Any,
            class_dials: p.class_dials.iter().any(|&d| d != 1.0),
            areas: p.park_factor != 1.0 || p.vibrant_factor != 1.0 || p.sight_factor != 1.0,
            hill,
            busy_grade: std::array::from_fn(|i| grade.powf(i as f32 * 0.5)),
            rough: Arc::default(),
        }
    }

    /// `busy_grade.clamp(0, 1).powf(severity)`, to the bit: `traffic_points`
    /// moves in half points, so a severity is one of the table's.
    #[inline]
    fn busy_grade(&self, p: &Params, severity: f32) -> f32 {
        let half = severity * 2.0;
        if (0.0..=16.0).contains(&half) && half.fract() == 0.0 {
            self.busy_grade[half as usize]
        } else {
            p.busy_grade.clamp(0.0, 1.0).powf(severity)
        }
    }
}

/// Which string ids name a rough surface (`kinds::is_rough`), kept as
/// stretches ask: a map names few surfaces, so a small direct-mapped table
/// answers nearly every stretch without reading the name. The graph's
/// strings can't change while a metric borrows it.
struct RoughNames([std::sync::atomic::AtomicU64; 256]);

impl Default for RoughNames {
    fn default() -> Self {
        RoughNames(std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)))
    }
}

impl RoughNames {
    #[inline]
    fn get(&self, g: &Graph, id: u32) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        // (id + 1) << 1 | rough; 0 is empty. Each entry is whole, so a race
        // only recomputes.
        let slot = &self.0[(id.wrapping_mul(0x9e37_79b9) >> 24) as usize];
        let key = (u64::from(id) + 1) << 1;
        let kept = slot.load(Relaxed);
        if kept & !1 == key {
            return kept & 1 != 0;
        }
        let rough = kinds::is_rough(g.name(id));
        slot.store(key | u64::from(rough), Relaxed);
        rough
    }
}

/// Sparse nonnegative costs per physical stretch, shared by request views
/// and detour-cap retries. Both directions pay the same addition.
pub struct Overlay {
    penalties: std::collections::HashMap<u32, f32>,
}

impl Overlay {
    pub fn new(penalties: Vec<(u32, f32)>) -> Self {
        assert!(penalties.iter().all(|(_, p)| p.is_finite() && *p >= 0.0));
        let mut combined = std::collections::HashMap::with_capacity(penalties.len());
        for (e, p) in penalties.into_iter().filter(|&(_, p)| p > 0.0) {
            let cost = combined.entry(e).or_insert(0.0f32);
            *cost += p;
            assert!(cost.is_finite());
        }
        Self { penalties: combined }
    }

    #[inline]
    fn penalty(&self, edge: u32) -> f32 {
        self.penalties.get(&edge).copied().unwrap_or(0.0)
    }
}

/// Graphs up to this many stretches get cached metrics by default (Missouri has 2.4 M, the US about 80 M).
pub const CACHE_MAX_EDGES: usize = 30_000_000;

/// Normal bike access, also used for snapping Alleycat to ordinary bike ways.
pub fn bike_usable(g: &Graph, de: u32) -> bool {
    bike_priority(g, de).0 > 0.0
}

/// Whether a bike may use this direction of a street that's ends-only for
/// bikes, with its private access lifted (#92); false for any other stretch.
pub fn opened_bike_usable(g: &Graph, de: u32) -> bool {
    crate::rider_ends::opened_hot(g, de, false).is_some_and(|wi| bike_priority_of(&wi, de, 0.0).0 > 0.0)
}

/// Whether someone on foot may use this direction of a street that's
/// ends-only on foot, with its private access lifted (#92).
pub fn opened_foot_usable(g: &Graph, de: u32) -> bool {
    crate::rider_ends::opened_hot(g, de, true).is_some_and(|wi| foot_priority_of(&wi, de) > 0.0)
}

/// Whether someone on foot may use this direction at all (GraphHopper's foot profile).
pub fn foot_usable(g: &Graph, de: u32) -> bool {
    foot_priority(g, de) > 0.0
}

/// Whether Alleycat's own rules (`courier_own_priority_of`) could yield a positive
/// priority for `w` in direction `de` under some positive alleycat liberty factors.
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

/// Whether any non-car profile (bike, walk, scofflaw/alleycat, or opened private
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

/// GraphHopper's bike speed after its hills rules (bike_elevation.json), km/h.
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

#[allow(clippy::too_many_arguments)]
fn bike_speed<W: WayView>(
    g: &Graph,
    de: u32,
    way: u32,
    len: f32,
    wi: W,
    pushing_against_oneway: bool,
    riding: bool,
    facility: Option<&graph::FacilityFacts>,
) -> f32 {
    if wi.has(graph::W_FERRY) {
        return ferry_speed(g, way, len, 2.0, 30.0);
    }
    // Alleycat may fall back to pushing a busy one-way. Its opened speed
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
fn bike_priority(g: &Graph, de: u32) -> (f32, bool) {
    bike_priority_at_least(g, de, 0.0)
}

/// `bike_priority`, with the way's own priority at least `floor` before the
/// route network, pushing and access rules: a protected direction in Calm
/// starts from a track's priority, as the cycleway it's priced as would
/// (#45: a lane behind bollards on a primary stored 0.6, `opposite_track`
/// GraphHopper's lane step).
fn bike_priority_at_least(g: &Graph, de: u32, floor: f32) -> (f32, bool) {
    let e = (de >> 1) as usize;
    match g.layout {
        graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => bike_priority_of(&ways_hot[edges_hot[e].way as usize], de, floor),
        graph::GraphLayout::V4 { edge_way, ways, .. } => bike_priority_of(&ways[edge_way[e] as usize], de, floor),
    }
}

/// `bike_priority_at_least` for a given way: the stretch's own, or its
/// opened facts on a private street (`rider_ends::opened_hot`).
#[inline]
fn bike_priority_of<W: WayView>(wi: W, de: u32, floor: f32) -> (f32, bool) {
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
        // goes that way only where nothing else reaches (the cycling-tags
        // guide keeps riders off a cycleway the wrong way; refusing it
        // outright left a few places reachable one way only, #45).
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
fn liberties_of_view<W: WayView>(w: W, de: u32) -> impl Iterator<Item = Liberty> + use<W> {
    liberties_iter(liberties_flags(w, de))
}

/// Alleycat is never stricter than an ordinary bike route: where its own
/// rules refuse a direction a bike may use (a public driveway, a busy
/// one-way, a one-way bikeway the wrong way), it rides or pushes as Direct
/// does.
fn courier_priority_of<W: WayView>(w: W, de: u32, p: &Params) -> (f32, bool) {
    let own = courier_own_priority_of(w, de, p);
    if own.0 > 0.0 { own } else { bike_priority_of(w, de, 0.0) }
}

/// Whether Alleycat can open a way without ordinary bike access. Directional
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
fn reference_calm_streets<W: WayView>(wi: W, de: u32) -> f32 {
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
fn direct_streets<W: WayView>(wi: W, de: u32) -> f32 {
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
fn explore_streets<W: WayView>(wi: W) -> f32 {
    let rc = wi.rc();
    let walking_route = wi.foot_net() != 0;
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
    if matches!(rc, RoadClass::Primary | RoadClass::Trunk) {
        p *= 0.2;
    }
    if rc == RoadClass::Secondary && !walking_route {
        p *= 0.6;
    }
    if rc == RoadClass::Tertiary && !walking_route {
        p *= 0.8;
    }
    p
}

/// GraphHopper's foot priority (foot.json over FootPriorityParser): 0 where
/// someone on foot can't go, or the trail's too hard (hike_rating 2 and up).
fn foot_priority(g: &Graph, de: u32) -> f32 {
    let e = (de >> 1) as usize;
    match g.layout {
        graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => foot_priority_of(&ways_hot[edges_hot[e].way as usize], de),
        graph::GraphLayout::V4 { edge_way, ways, .. } => foot_priority_of(&ways[edge_way[e] as usize], de),
    }
}

#[inline]
fn foot_priority_of<W: WayView>(wi: W, de: u32) -> f32 {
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
fn foot_speed<W: WayView>(g: &Graph, de: u32, way: u32, len: f32, wi: W, slopes: bool) -> f32 {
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
fn walk_direct_streets<W: WayView>(wi: W) -> f32 {
    match wi.rc() {
        RoadClass::Service => 0.6,
        RoadClass::Residential | RoadClass::Unclassified | RoadClass::LivingStreet => 0.9,
        RoadClass::Tertiary => 1.15,
        RoadClass::Secondary | RoadClass::Primary => 1.35,
        _ => 1.0,
    }
}

/// What Local and Explore share: walking routes, tunnels and unmarked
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

/// Map-area rules for walking: in a park, on a vibrant block, and beside a busy
/// street, which counts for less on a vibrant block.
fn walk_area_priority(g: &Graph, de: u32, p: &Params) -> f32 {
    let (park, vibrant, busy) = (p.park_factor, p.vibrant_factor, p.beside_busy_factor);
    let a = g.area((de >> 1) as usize);
    let mut f = 1.0;
    if a & graph::AREA_PARK != 0 {
        f *= park;
    }
    if a & vibrant_flag(g, p) != 0 {
        f *= vibrant;
        if a & graph::AREA_BUSY != 0 {
            f *= p.vibrant_busy_factor;
        }
    } else if a & graph::AREA_BUSY != 0 {
        f *= busy;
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
fn walk_calm_streets<W: WayView>(g: &Graph, de: u32, wi: W, quiet_unmarked: bool) -> f32 {
    let p = match wi.rc() {
        RoadClass::Pedestrian | RoadClass::LivingStreet => 1.4,
        RoadClass::Path => 1.2,
        RoadClass::Service => 0.6,
        _ => 1.0,
    };
    p * walk_route_and_crossing_priority(g, de, wi, 1.3, 0.6, quiet_unmarked)
}

/// Explore walking street rules.
fn walk_explore_streets<W: WayView>(g: &Graph, de: u32, wi: W, quiet_unmarked: bool) -> f32 {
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
fn step_free_priority<W: WayView>(g: &Graph, de: u32, wi: W, rough: bool) -> f32 {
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

/// A walking model with a fixed cost for crossing a busy street without a
/// light, a third of it for a moderate one, and no other turn costs. It walks
/// one side of a moderate or busy street and pays where it crosses (#79), and
/// a side whose sidewalk is mapped as absent costs half again.
fn with_walk_crossing_costs(p: Params, busy: f32) -> Params {
    Params {
        sides: true,
        absent_side_factor: 1.5,
        turns: true,
        right: 0.0,
        left: 0.0,
        sharp_extra: 0.0,
        left_across_busy: 0.0,
        left_across_busy_light: 0.0,
        cross_busy: busy,
        cross_busy_light: 0.0,
        cross_moderate: busy / 3.0,
        ..p
    }
}

/// A walking model that prefers a mapped sidewalk to walking in its street:
/// a sidewalk's priority times `SIDEWALK_FACTOR`, and an unmarked crosswalk
/// over a quiet street at its own priority (`quiet_unmarked_crossings`).
fn with_sidewalks(p: Params) -> Params {
    Params {
        sidewalk_factor: SIDEWALK_FACTOR,
        quiet_unmarked_crossings: true,
        ..p
    }
}

/// What Chill and Explore multiply a sidewalk's priority by: enough to
/// break a tie with walking in the street beside it, and a sidewalk that
/// goes a few metres further round a corner, without sending a walk
/// blocks out of its way for one.
pub const SIDEWALK_FACTOR: f32 = 1.1;

/// Sidewinder's Safer bike rules: missing speed or lane tags stay unknown. A street with
/// no posted speed is judged by its class, not as infinitely fast; a missing
/// lanes tag is unknown, not one lane. A protected lane (`protected`) is a
/// cycleway beside the road, whatever the road, as the same track drawn as
/// its own way would be.
fn calm_streets<W: WayView>(de: u32, wi: W, protected: bool) -> f32 {
    if protected {
        return if wi.bike_net() != 0 { 1.4 * 1.6 } else { 1.4 };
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
    // Bike routes pull only where the street itself is calm (Chouteau is a
    // national route at 35 mph).
    if wi.bike_net() != 0 && wi.level() == kinds::QUIET {
        p *= 1.6;
    }
    p
}

const MAX_CUSTOM_NEARBY: usize = 8;

fn cached_nearby<T>(cache: &std::sync::Mutex<Vec<(u32, Arc<T>)>>, key: u32, compute: impl FnOnce() -> T) -> Arc<T> {
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|e| e.0 == key) {
            let entry = guard.remove(pos);
            let bits = entry.1.clone();
            guard.push(entry);
            return bits;
        }
    }
    let computed = Arc::new(compute());
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|e| e.0 == key) {
        let entry = guard.remove(pos);
        let bits = entry.1.clone();
        guard.push(entry);
        return bits;
    }
    if guard.len() >= MAX_CUSTOM_NEARBY {
        guard.remove(0);
    }
    guard.push((key, computed.clone()));
    computed
}

/// A bit per junction: a signal within `radius` metres. Cached per graph
/// and radius so every model on the same graph shares the scan.
pub fn nearby_signals(g: &Graph, radius: f32) -> Arc<Vec<u32>> {
    if !radius.is_finite() || radius <= 0.0 {
        return Arc::new(Vec::new());
    }
    let key = radius.to_bits();
    if key == SIGNAL_RADIUS_M.to_bits() {
        return g
            .default_nearby_signals
            .get_or_init(|| Arc::new(stored_signals(g, radius).unwrap_or_else(|| signals_within(g, radius))))
            .clone();
    }
    cached_nearby(&g.custom_nearby_signals, key, || {
        stored_signals(g, radius).unwrap_or_else(|| signals_within(g, radius))
    })
}

/// The map's own signals-near-junctions bits, when they were worked out
/// for this radius under these rules: no pass over every junction's
/// stretches at the first metric.
fn stored_signals(g: &Graph, radius: f32) -> Option<Vec<u32>> {
    let meta = g.meta();
    let made = &meta["near_signals"];
    let fits = made["radius"].as_f64() == Some(f64::from(radius))
        && made["rules"].as_u64() == Some(u64::from(SIGNAL_RULES))
        && g.near_signals.len() == g.n_nodes().div_ceil(32);
    fits.then(|| g.near_signals.to_vec())
}

/// Junctions near a stop that halts a busy street's traffic, one bit each,
/// cached per graph like `nearby_signals`.
fn nearby_stops(g: &Graph, radius: f32) -> Arc<(Vec<u32>, Vec<u32>)> {
    if !radius.is_finite() || radius <= 0.0 {
        return Arc::new((Vec::new(), Vec::new()));
    }
    let key = radius.to_bits();
    if key == SIGNAL_RADIUS_M.to_bits() {
        return g
            .default_nearby_stops
            .get_or_init(|| Arc::new((stops_within(g, radius, true), stops_within(g, radius, false))))
            .clone();
    }
    cached_nearby(&g.custom_nearby_stops, key, || (stops_within(g, radius, true), stops_within(g, radius, false)))
}

fn bit(bits: &[u32], v: u32) -> bool {
    bits.get(v as usize / 32).is_some_and(|w| w & (1 << (v % 32)) != 0)
}

/// Longitude step in the rounded crossing coordinates (1e-5 degrees).
fn rounded_longitude_delta(from: i32, to: i32) -> f64 {
    let d = f64::from(to) - f64::from(from);
    // Keep normal distance calculations bit-for-bit, without a unit round trip.
    if d > 18_000_000.0 {
        d - 36_000_000.0
    } else if d <= -18_000_000.0 {
        d + 36_000_000.0
    } else {
        d
    }
}

/// Stop-sign crossing rule: an all-way stop within the radius,
/// or a stop sign on the busy street (a node whose every stretch is busy)
/// 3 m to the radius away (an approach stop: `all` false). A bare stop sign
/// on the junction itself doesn't say whose traffic stops.
fn stops_within(g: &Graph, radius: f32, all_way: bool) -> Vec<u32> {
    if !radius.is_finite() || radius <= 0.0 {
        return Vec::new();
    }
    let rounded = |v: u32| g.node_coord[v as usize].map(|x| (x as f64 / 100.0).round() as i32);
    let mut stops: Vec<(i32, i32, bool)> = (0..g.n_nodes() as u32)
        .filter_map(|v| {
            let f = g.node_flags[v as usize];
            if f & u32::from(kinds::N_STOP) == 0 {
                return None;
            }
            let all = f & u32::from(kinds::N_STOP_ALL) != 0;
            let arcs = g.out_arcs(v);
            let on_busy = !arcs.is_empty() && arcs.iter().all(|&a| g.way_level_of(a) == kinds::BUSY);
            (if all_way { all } else { on_busy && !all }).then(|| {
                let p = rounded(v);
                (p[1], p[0], all)
            })
        })
        .collect();
    stops.sort_unstable();
    let pad = (f64::from(radius) / 1.1054).ceil() as i64;
    let (radius2, own2) = ((radius as f64).powi(2), 3.0f64.powi(2));
    (0..g.n_nodes().div_ceil(32))
        .into_par_iter()
        .map(|word| {
            let mut bits = 0;
            for v in word * 32..((word + 1) * 32).min(g.n_nodes()) {
                if !g.out_arcs(v as u32).iter().any(|&a| g.way_level_of(a) == kinds::BUSY) {
                    continue;
                }
                let [x, y] = rounded(v as u32);
                let kx = (y as f64 * 1e-5).to_radians().cos() * 1.1132;
                let lo_y = i64::from(y).saturating_sub(pad);
                let hi_y = i64::from(y).saturating_add(pad);
                let lo = stops.partition_point(|p| i64::from(p.0) < lo_y);
                let hi = stops.partition_point(|p| i64::from(p.0) <= hi_y);
                if stops[lo..hi].iter().any(|&(sy, sx, all)| {
                    let dx = rounded_longitude_delta(x, sx) * kx;
                    let dy = (i64::from(sy) - i64::from(y)) as f64 * 1.1054;
                    let d2 = dx * dx + dy * dy;
                    d2 <= radius2 && (all || d2 >= own2)
                }) {
                    bits |= 1 << (v % 32);
                }
            }
            bits
        })
        .collect()
}

/// Keep the lookup out of the search loop. Coordinates are rounded as in
/// crossing-data; signals can be on a neighbouring crosswalk or a separate
/// carriageway. A bit per junction adds no graph-format or sidecar dependency.
/// The radius maps store `signals_within` for (#39): Calm's
/// `crossing_signal_radius`.
pub const SIGNAL_RADIUS_M: f32 = 25.0;
/// The rules `signals_within` bakes into a map's stored `near_signals`,
/// recorded in its meta beside the radius. Bump it with any change to them
/// (what counts as busy, as a signal, the distance): a map built under
/// other rules is then scanned instead of trusted. Measuring the short arc
/// across ±180° (#77) changed no label: older bits differ only within 25 m
/// of the date line, and a label would rescan every map's junctions at its
/// first trip until the weekly rebuild.
pub const SIGNAL_RULES: u32 = 1;

/// A bit per junction (u32 words): a signal within `radius` metres.
pub fn signals_within(g: &Graph, radius: f32) -> Vec<u32> {
    if !radius.is_finite() || radius <= 0.0 {
        return Vec::new();
    }
    let rounded = |v: u32| g.node_coord[v as usize].map(|x| (x as f64 / 100.0).round() as i32);
    let mut lights: Vec<_> = (0..g.n_nodes() as u32)
        .filter(|&v| g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0)
        .map(|v| {
            let p = rounded(v);
            (p[1], p[0])
        })
        .collect();
    lights.sort_unstable();
    let pad = (f64::from(radius) / 1.1054).ceil() as i64;
    let radius2 = (radius as f64).powi(2);
    (0..g.n_nodes().div_ceil(32))
        .into_par_iter()
        .map(|word| {
            let mut bits = 0;
            for v in word * 32..((word + 1) * 32).min(g.n_nodes()) {
                if !g.out_arcs(v as u32).iter().any(|&a| g.way_level_of(a) >= kinds::MODERATE) {
                    continue;
                }
                let [x, y] = rounded(v as u32);
                let kx = (y as f64 * 1e-5).to_radians().cos() * 1.1132;
                let lo_y = i64::from(y).saturating_sub(pad);
                let hi_y = i64::from(y).saturating_add(pad);
                let lo = lights.partition_point(|p| i64::from(p.0) < lo_y);
                let hi = lights.partition_point(|p| i64::from(p.0) <= hi_y);
                if lights[lo..hi].iter().any(|&(ly, lx)| {
                    let dx = rounded_longitude_delta(x, lx) * kx;
                    let dy = (i64::from(ly) - i64::from(y)) as f64 * 1.1054;
                    dx * dx + dy * dy <= radius2
                }) {
                    bits |= 1 << (v % 32);
                }
            }
            bits
        })
        .collect()
}

/// The incoming travel direction and outgoing ray must cross the street's
/// line, rather than turn round its corner or run along it.
fn crosses_busy_line(incoming: f32, turn: f32) -> bool {
    let outgoing = angle_delta(turn as f64, incoming as f64);
    (25.0..=155.0).contains(&incoming.abs()) && (25.0..=155.0).contains(&outgoing.abs()) && incoming.is_sign_positive() == outgoing.is_sign_positive()
}

/// A junction as a ride arriving by `de_in` meets it, read once for every
/// turn out of it (`Metric::turns_from_allowed`).
struct Arrival<'a> {
    de_in: u32,
    v: u32,
    arcs: &'a [u32],
    /// Each arm's heading off ours (`bearing_delta`) and its road's level.
    info: &'a [(f32, u8)],
    ring_in: bool,
    protected_in: bool,
    /// The traffic we ride in (`Metric::riding_level`).
    lv_in: u8,
}

/// Whether any busy or crossing price of a turn could be other than +0.0:
/// with none, `busy_price`, `walk_crossing`, `median_crossing` and
/// `busy_junction` all price +0.0, and a turn costs its angle alone.
fn busy_turns(p: &Params) -> bool {
    let zero = |x: f32| x.to_bits() == 0;
    // An unlit crossing's +0.0 times a stop's factor stays +0.0.
    let stays = |f: f32| zero(0.0 * f);
    ![
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.through_busy,
        p.through_busy_light,
    ]
    .into_iter()
    .all(zero)
        || !stays(p.cross_stop_all_factor)
        || !stays(p.cross_stop_approach_factor)
}

/// A junction as a drive arriving by one direction meets it (`Metric::car_junction`).
struct CarJunction {
    flags: u32,
    /// The wait at a light (once per junction), a stop sign or a give way.
    wait: f32,
    /// Three or more car roads meet here.
    junction: bool,
    ring_in: bool,
    left_hand: bool,
    bearing_in: f64,
    turn: f32,
    oncoming: f32,
}

impl CarJunction {
    /// Closed at a car barrier except for turning back there (as car
    /// islands are built), and at a car ban; otherwise the wait, then a
    /// U-turn's price or OSRM's turn delay where three or more car roads meet.
    ///
    /// With PREFER, fewer-turns' price on top (#95): a real turn, more than
    /// 0.8 radians where three or more car roads meet (the steps' left,
    /// right and sharp turns), or a U-turn, pays car_turn_extra; a slight
    /// bend at such a junction car_bend_extra; going straight on, and a bend
    /// where only the road itself goes on, nothing.
    #[inline]
    fn turn<const PREFER: bool>(&self, m: &Metric, de_in: u32, de_out: u32) -> f32 {
        let g = m.g;
        let back = de_out == de_in ^ 1;
        if self.flags & u32::from(kinds::N_BLOCKS_CAR) != 0 && !back {
            return INF;
        }
        if self.flags & u32::from(kinds::N_CAR_BAN) != 0 && g.car_turn_bans.binary_search(&[de_in, de_out]).is_ok() {
            return INF;
        }
        if back {
            return self.wait + m.p.u_turn + if PREFER { m.p.car_turn_extra } else { 0.0 };
        }
        if !self.junction {
            return self.wait;
        }
        let delta = angle_delta(self.bearing_in, g.bearing_out(de_out));
        // A roundabout only spares the wait across oncoming traffic.
        let across = across_traffic(delta, self.left_hand);
        let ring = across && (self.ring_in || g.way_has_flag_of(de_out, graph::W_ROUNDABOUT));
        let physical = self.wait + crate::car::osrm_turn(delta, self.left_hand, self.turn, self.oncoming, ring);
        if !PREFER {
            return physical;
        }
        let angle = delta.abs().to_radians();
        physical
            + if angle > 0.8 {
                m.p.car_turn_extra
            } else if angle > 0.2 {
                m.p.car_bend_extra
            } else {
                0.0
            }
    }
}

impl<'g> Metric<'g> {
    /// Cached where the graph is small enough, worked out as the search goes beyond that.
    pub fn new(g: &'g Graph, p: Params) -> Metric<'g> {
        if g.n_edges() <= CACHE_MAX_EDGES {
            Metric::cached(g, p)
        } else {
            Metric::lazy(g, p)
        }
    }

    /// Weights worked out as the search goes: nothing kept, any size of graph.
    pub fn lazy(g: &'g Graph, p: Params) -> Metric<'g> {
        let min_per_m = min_weight_per_m(&p);
        let bike_signals = if p.crossing_signal_radius > 0.0 && !p.foot {
            nearby_signals(g, p.crossing_signal_radius)
        } else {
            Arc::new(Vec::new())
        };
        let bike_stops = if (p.cross_stop_all_factor != 1.0 || p.cross_stop_approach_factor != 1.0) && p.crossing_signal_radius > 0.0 && !p.foot {
            nearby_stops(g, p.crossing_signal_radius)
        } else {
            Arc::new((Vec::new(), Vec::new()))
        };
        let car = p.is_car();
        let decided = Decided::new(&p);
        let busy_turns = busy_turns(&p);
        Metric {
            decided,
            busy_turns,
            car,
            g,
            p,
            cache: None,
            paged: None,
            side_source: None,
            overlay: None,
            bike_signals,
            bike_stops,
            min_per_m,
            potential: None,
            secondary_potential: None,
            turn_table: None,
            dist_potential: None,
            ends: None,
            opened_min_per_m: f32::INFINITY,
            alleycat_view: false,
        }
    }

    /// Attach side evidence without changing stretch caches or access.
    pub fn with_side_source(mut self, source: Arc<dyn crate::search::sides::Source>) -> Self {
        self.side_source = Some(source);
        self
    }

    #[inline]
    pub fn sided(&self) -> bool {
        self.p.foot && self.p.sides
    }

    /// A drive's leg of `straight_m` metres, as the crow flies: fewer-turns'
    /// price of a real turn grows with it (`car_turn_per_km`, up to
    /// `car_turn_max`). Only ever more than the model's own price, so the
    /// landmarks still bound it.
    pub fn for_drive_leg(&self, straight_m: f64) -> Metric<'g> {
        let mut leg = self.clone();
        let more = (f64::from(self.p.car_turn_per_km) * straight_m / 1000.0) as f32;
        let price = self.p.car_turn_extra + more;
        leg.p.car_turn_extra = if self.p.car_turn_max > 0.0 {
            price.min(self.p.car_turn_max.max(self.p.car_turn_extra))
        } else {
            price
        };
        leg.p.car_turn_per_km = 0.0;
        leg.turn_table = None;
        leg
    }

    /// Exact turn-table CCH for direct queries (`hierarchy::Pool::turn_table_for`).
    pub fn with_turn_table(mut self, table: Option<Arc<crate::hierarchy::TurnTable>>) -> Self {
        if let Some(tt) = table
            && self.nonnegative_turns()
            && !self.sided()
            && !(self.car && (!self.p.car_turn_per_km.is_finite() || self.p.car_turn_per_km > 0.0))
        {
            self.turn_table = Some(tt);
        }
        self
    }

    /// Whether this metric carries an overlay (avoid areas, penalties).
    #[inline]
    pub fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    /// The hierarchy's estimate for this model (`hierarchy::Pool::potential_for`):
    /// its potential, divisor and weight a metre. Long legs are searched exactly.
    /// None, a divisor under 1 or not finite, a weight a metre below nothing, or
    /// a model the potential can't bound (`bounded_by_potential`), leaves the
    /// model as it was.
    pub fn with_potential(mut self, potential: Option<crate::hierarchy::Estimate>) -> Self {
        if let Some(e) = potential
            && e.divide.is_finite()
            && e.divide >= 1.0
            && e.per_m.is_finite()
            && e.per_m >= 0.0
            && e.blend.as_ref().is_none_or(|b| b.1.is_finite() && b.1 > 0.0 && b.1 < 1.0)
            && self.bounded_by_potential()
        {
            self.potential = Some(e);
            self.secondary_potential = None;
        }
        self
    }

    /// Optional second certified hierarchy lower bound for `max(b1, b2)`
    /// guidance on loose custom profiles (`hierarchy::Pool::potentials_among`).
    /// Ignored unless a non-blended primary potential is already attached and
    /// the secondary bound is valid and non-blended.
    pub fn with_secondary_potential(mut self, secondary: Option<crate::hierarchy::Estimate>) -> Self {
        if let Some(e) = secondary
            && self.potential.as_ref().is_some_and(|p| p.blend.is_none())
            && e.blend.is_none()
            && e.divide.is_finite()
            && e.divide >= 1.0
            && e.per_m.is_finite()
            && e.per_m >= 0.0
            && self.bounded_by_potential()
        {
            self.secondary_potential = Some(e);
        }
        self
    }

    /// Attach a primary and optional secondary certified hierarchy estimate
    /// (`hierarchy::Pool::potentials_for` / `potentials_among`).
    pub fn with_potentials(self, pair: Option<(crate::hierarchy::Estimate, Option<crate::hierarchy::Estimate>)>) -> Self {
        match pair {
            Some((primary, secondary)) => self.with_potential(Some(primary)).with_secondary_potential(secondary),
            None => self,
        }
    }

    /// Attach a symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`)
    /// when its scope strictly admits this metric and turn/side relaxation holds.
    /// A `rider`-scoped distance hierarchy is never attached to a car metric.
    pub fn with_dist_potential(mut self, dist: Option<Arc<crate::hierarchy::distance::DistancePotentials>>) -> Self {
        if let Some(d) = dist
            && d.admits_metric(&self)
            && self.nonnegative_turns()
            && (!self.sided() || self.p.absent_side_factor >= 1.0)
        {
            self.dist_potential = Some(d);
        }
        self
    }

    /// Whether a potential worked out with turns left out (or their least
    /// folded in) can bound this model: no turn or crossing price below
    /// nothing (the 1b review's second finding), and on a sided walk no
    /// side cheaper than its street.
    pub fn bounded_by_potential(&self) -> bool {
        self.p.nonnegative_turns() && (!self.sided() || self.p.absent_side_factor >= 1.0)
    }

    /// Every weight worked out once and kept.
    pub fn cached(g: &'g Graph, p: Params) -> Metric<'g> {
        let mut m = Metric::lazy(g, p);
        let w: Vec<f32> = (0..g.n_edges() as u32 * 2).into_par_iter().map(|de| m.compute(de).0).collect();
        // Every positive-length stretch counts, including short connectors:
        // skipping a cheap one can make A* stop before the cheapest route.
        let bound = (0..g.n_edges() * 2)
            .into_par_iter()
            .filter_map(|de| {
                let len = g.edge_len(de >> 1);
                (len > 0.0 && w[de].is_finite()).then(|| w[de] / len)
            })
            .reduce(|| f32::INFINITY, f32::min);
        // Empty, inaccessible or zero-length graphs keep the model's finite
        // bound, rather than putting infinities and NaNs in the search heap.
        if bound.is_finite() {
            m.min_per_m = bound;
        }
        m.cache = Some(w.into());
        // A view that opens private streets needs their least weight a metre
        // too: the least of every way a view can price a stretch in an area.
        if !m.car {
            let rows = if m.p.foot { g.foot_ends } else { g.bike_ends };
            if !rows.is_empty() {
                m.opened_min_per_m = rows
                    .par_iter()
                    .filter(|r| g.edge_len(r[0] as usize) > 0.0)
                    .flat_map_iter(|r| [r[0] * 2, r[0] * 2 + 1])
                    .map(|de| {
                        let (way, len) = g.edge_way_len((de >> 1) as usize);
                        let own = g.way_hot(way);
                        m.view_variants(de)
                            .into_iter()
                            .map(|wi| m.compute_on(de, way, len, &own, &wi, true).0)
                            .filter(|w| w.is_finite())
                            .fold(f32::INFINITY, |least, w| least.min(w / len))
                    })
                    .reduce(|| f32::INFINITY, f32::min);
            }
        }
        m
    }

    /// Every way a view may see a direction of a stretch in an area: an
    /// ends-only street opened, in its leg's own area and in another's
    /// (Alleycat's `Private` liberty); for Alleycat, a public street behind
    /// private gates in another's. Only for the cached bound.
    fn view_variants(&self, de: u32) -> Vec<graph::HotWay> {
        let (g, foot) = (self.g, self.p.foot);
        match crate::rider_ends::opened_hot(g, de, foot) {
            Some(wi) => {
                let mut home = wi;
                home.flags3 &= !graph::W3_PRIVATE;
                vec![wi, home]
            }
            None if self.p.alleycat && !crate::rider_ends::ends_only(g, de >> 1, foot) => {
                let mut wi = g.way_hot_of(de);
                wi.flags3 |= graph::W3_PRIVATE;
                vec![wi]
            }
            None => Vec::new(),
        }
    }

    /// This model with private streets open as `view` says: a cheap
    /// request view, as `with_overlay`'s. Never for the car, whose
    /// ends-only rule is its own (`car::Ends`).
    pub fn with_rider_view(&self, view: crate::rider_ends::View) -> Self {
        if self.car {
            return self.clone();
        }
        Self {
            ends: Some(Arc::new(view)),
            alleycat_view: self.p.alleycat,
            min_per_m: self.min_per_m.min(self.opened_min_per_m),
            ..self.clone()
        }
    }

    /// This view's private streets, if it opens any.
    pub fn rider_view(&self) -> Option<&crate::rider_ends::View> {
        self.ends.as_deref()
    }

    /// Whether this view may use an ends-only area: Alleycat anywhere.
    #[inline]
    fn admits(&self, area: u32) -> bool {
        self.ends.as_ref().is_some_and(|v| self.p.alleycat || v.admits(area))
    }

    /// (weight, seconds) of an ends-only direction this view admits, with
    /// its private access lifted; INF otherwise.
    #[cold]
    fn opened(&self, de: u32) -> (f32, f32) {
        match self.opened_way(de) {
            // Alleycat rides an opened street, at its own speed: in its own
            // areas without the liberty's price, in another's with it.
            Some(wi) => {
                let (way, len) = self.g.edge_way_len((de >> 1) as usize);
                let own = self.g.way_hot(way);
                self.compute_on(de, way, len, &own, &wi, true)
            }
            None => (INF, INF),
        }
    }

    /// Alleycat on a public stretch behind private gates, in an area its
    /// leg doesn't start or end in: priced as the liberty it lists, as a
    /// private street there is. None anywhere else.
    #[cold]
    fn behind_gates(&self, de: u32) -> Option<(f32, f32)> {
        let (g, view) = (self.g, self.ends.as_ref()?);
        let e = de >> 1;
        if !crate::rider_ends::in_bike_area(g, e) || crate::rider_ends::area_of(g, e, false).is_none_or(|a| view.admits(a)) {
            return None;
        }
        let (way, len) = g.edge_way_len((de >> 1) as usize);
        let own = g.way_hot(way);
        let mut wi = own;
        wi.flags3 |= graph::W3_PRIVATE;
        Some(self.compute_on(de, way, len, &own, &wi, true))
    }

    /// An ends-only direction's way as this view opens it, if it does. In
    /// its leg's own areas Alleycat rides it as any route there may, without
    /// the `Private` liberty; elsewhere it takes that liberty.
    fn opened_way(&self, de: u32) -> Option<graph::HotWay> {
        let (g, foot) = (self.g, self.p.foot);
        let e = de >> 1;
        let view = self.ends.as_ref()?;
        if self.car || !crate::rider_ends::ends_only(g, e, foot) {
            return None;
        }
        let area = crate::rider_ends::area_of(g, e, foot).filter(|&a| self.admits(a))?;
        let mut wi = crate::rider_ends::opened_hot(g, de, foot)?;
        if self.p.alleycat && view.admits(area) {
            wi.flags3 &= !graph::W3_PRIVATE;
        }
        Some(wi)
    }

    /// The liberties a direction uses under this view (#92). Alleycat uses
    /// `Private` on any stretch in an area its leg doesn't start or end in,
    /// a private street or a public piece behind private gates alike: no
    /// other route may go there. Its leg's own areas are any route's.
    pub fn liberties(&self, de: u32) -> Vec<Liberty> {
        let mut out: Vec<Liberty> = match self
            .ends
            .as_ref()
            .and_then(|_| (self.compute(de).0 == INF).then(|| self.opened_way(de)).flatten())
        {
            Some(wi) => liberties_of_view(&wi, de).collect(),
            None => liberties(self.g, de).collect(),
        };
        if self.p.alleycat
            && let Some(view) = &self.ends
            && crate::rider_ends::area_of(self.g, de >> 1, false).is_some_and(|a| !view.admits(a))
            && !out.contains(&Liberty::Private)
        {
            let at = out.iter().position(|l| matches!(l, Liberty::Pedestrian | Liberty::Stairs)).unwrap_or(out.len());
            out.insert(at, Liberty::Private);
        }
        out
    }

    /// Whether a barrier closed to this traveller lets this movement through:
    /// a gate that's only private, into or out of an ends-only area this
    /// view admits (#92). Never on a map without the facts, or without a view.
    #[inline]
    pub(crate) fn gate_opens(&self, v: u32, de_in: u32, de_out: u32) -> bool {
        if self.ends.is_none() || self.car {
            return false;
        }
        let (g, foot) = (self.g, self.p.foot);
        let private = u32::from(if foot { kinds::N_PRIVATE_FOOT } else { kinds::N_PRIVATE_BIKE });
        g.node_flags[v as usize] & private != 0
            && [de_in >> 1, de_out >> 1]
                .iter()
                .any(|&e| crate::rider_ends::area_of(g, e, foot).is_some_and(|a| self.admits(a)))
    }

    /// Whether a junction lets this traveller through for some movement:
    /// it has no barrier closed to them, or a private gate this view opens.
    pub fn passable(&self, v: u32) -> bool {
        let g = self.g;
        if g.node_flags[v as usize] & self.blocks() == 0 {
            return true;
        }
        g.out_arcs(v).iter().any(|&a| self.gate_opens(v, a, a))
    }

    /// Whether every weight was worked out at once and kept (`cached`);
    /// not for weights kept in a pool as they're worked out.
    pub fn is_cached(&self) -> bool {
        self.cache.is_some()
    }

    /// Keep this lazy metric's weights in `pool` as they're worked out
    /// (#274), for it and every view made from it. A cached metric keeps
    /// its own.
    pub fn with_weight_pool(mut self, pool: &Arc<crate::weight_cache::WeightPool>) -> Self {
        if self.cache.is_none() {
            self.paged = Some(crate::weight_cache::PagedWeights::new(pool));
        }
        self
    }

    /// Whether this metric keeps its weights in a pool.
    pub fn is_paged(&self) -> bool {
        self.paged.is_some()
    }

    /// `compute`, from the pool where this metric keeps its weights there.
    #[inline]
    fn base(&self, de: u32) -> (f32, f32) {
        match &self.paged {
            Some(paged) => paged.get_or(de, || self.compute(de)),
            None => self.compute(de),
        }
    }

    /// A cheap request view: cached weights, indexes and bounds stay shared.
    pub fn with_overlay(&self, overlay: Arc<Overlay>) -> Self {
        Self {
            overlay: Some(overlay),
            ..self.clone()
        }
    }

    /// A different base model used by the same request (Calm's cap retries).
    /// It keeps the request's private streets too (#92).
    pub fn with_overlay_from(mut self, base: &Metric) -> Self {
        self.overlay = base.overlay.clone();
        self.side_source = base.side_source.clone();
        if let Some(view) = &base.ends
            && !self.car
        {
            self.ends = Some(view.clone());
            self.alleycat_view = self.p.alleycat;
            self.min_per_m = self.min_per_m.min(self.opened_min_per_m);
        }
        self
    }

    /// The weight of travelling a direction; INF where it can't be used.
    #[inline]
    pub fn weight(&self, de: u32) -> f32 {
        let base = match &self.cache {
            Some(c) => c[de as usize],
            None => {
                #[cfg(feature = "lazy-profile")]
                crate::search::lazy_profile::compute(de, false);
                self.base(de).0
            }
        };
        // A private street this request's view opens (#92); for Alleycat's
        // views, a public one behind private gates priced as its liberty.
        let base = if base == INF {
            if self.ends.is_some() { self.opened(de).0 } else { base }
        } else if self.alleycat_view {
            self.behind_gates(de).map_or(base, |c| c.0)
        } else {
            base
        };
        match &self.overlay {
            Some(o) => base + o.penalty(de >> 1),
            None => base,
        }
    }

    /// Riding time for a direction, seconds.
    pub fn seconds(&self, de: u32) -> f32 {
        #[cfg(feature = "lazy-profile")]
        crate::search::lazy_profile::compute(de, true);
        let secs = self.base(de).1;
        if secs == INF {
            if self.ends.is_some() { self.opened(de).1 } else { secs }
        } else if self.alleycat_view {
            self.behind_gates(de).map_or(secs, |c| c.1)
        } else {
            secs
        }
    }

    /// `weight` and `seconds` together, each to the bit, from one working
    /// out of the direction: what a tree asks of every street it reaches.
    pub fn weight_and_seconds(&self, de: u32) -> (f32, f32) {
        let (computed, secs) = self.base(de);
        let base = match &self.cache {
            Some(c) => c[de as usize],
            None => computed,
        };
        let opened = if (base == INF || secs == INF) && self.ends.is_some() {
            Some(self.opened(de))
        } else {
            None
        };
        let gated = if self.alleycat_view && (base != INF || secs != INF) {
            self.behind_gates(de)
        } else {
            None
        };
        let base = if base == INF {
            opened.map_or(base, |c| c.0)
        } else {
            gated.map_or(base, |c| c.0)
        };
        let secs = if secs == INF {
            opened.map_or(secs, |c| c.1)
        } else {
            gated.map_or(secs, |c| c.1)
        };
        match &self.overlay {
            Some(o) => (base + o.penalty(de >> 1), secs),
            None => (base, secs),
        }
    }

    #[inline]
    pub fn usable(&self, de: u32) -> bool {
        self.weight(de).is_finite()
    }

    /// Make every stretch `keep` says no to unusable (for laying another
    /// engine's line onto the graph). Caches the metric if it wasn't.
    pub fn restrict(&mut self, keep: impl Fn(usize) -> bool + Sync) {
        if self.cache.is_none() {
            let w: Vec<f32> = (0..self.g.n_edges() as u32 * 2).into_par_iter().map(|de| self.compute(de).0).collect();
            self.cache = Some(w.into());
            self.paged = None;
        }
        let c = Arc::make_mut(self.cache.as_mut().unwrap());
        self.turn_table = None;
        for e in 0..self.g.n_edges() {
            if !keep(e) {
                c[e * 2] = INF;
                c[e * 2 + 1] = INF;
            }
        }
    }

    /// Whether this metric is the car model's.
    #[inline]
    pub fn is_car(&self) -> bool {
        self.car
    }

    /// Whether a search under this model reads via-way bans: the car's own,
    /// or the bike's (walkers ignore bans).
    pub fn has_via_bans(&self) -> bool {
        if self.car {
            !self.g.car_via_turns.is_empty()
        } else {
            !self.p.foot && self.g.has_via_bans()
        }
    }

    /// (weight, seconds) for a direction under this model.
    fn compute(&self, de: u32) -> (f32, f32) {
        if self.car {
            return self.compute_car(de);
        }
        let e = (de >> 1) as usize;
        if self.p.foot {
            match self.g.layout {
                graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                    let he = edges_hot[e];
                    let own = &ways_hot[he.way as usize];
                    self.compute_foot(de, he.way, he.len, own, own)
                }
                graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                    let way = edge_way[e];
                    let own = &ways[way as usize];
                    let dir = if de & 1 == 1 { graph::FOOT_BWD } else { graph::FOOT_FWD };
                    if own.foot & dir == 0 {
                        return (INF, INF);
                    }
                    self.compute_foot(de, way, edge_len[e], own, own)
                }
            }
        } else {
            match self.g.layout {
                graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                    let he = edges_hot[e];
                    let own = &ways_hot[he.way as usize];
                    self.compute_bike(de, he.way, he.len, own, own, false)
                }
                graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                    let way = edge_way[e];
                    let own = &ways[way as usize];
                    if !self.p.alleycat && !own.has(graph::W_BIKE) {
                        return (INF, INF);
                    }
                    self.compute_bike(de, way, edge_len[e], own, own, false)
                }
            }
        }
    }

    /// (weight, seconds) for a rider's direction with the way's access facts
    /// taken from `wi`: the stretch's own, or a private street's opened
    /// facts (`rider_ends::opened_hot`), which differ from them in access alone.
    /// `opened`: an opened private street, or a street behind private gates,
    /// which Alleycat rides at its riding speed whether or not it lists it.
    fn compute_on<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W, opened: bool) -> (f32, f32) {
        if self.p.foot {
            self.compute_foot(de, way, len, own, wi)
        } else {
            self.compute_bike(de, way, len, own, wi, opened)
        }
    }

    #[inline(never)]
    fn compute_bike<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W, opened: bool) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
        let protected = self.protected_on(own, de);
        let (gp, pushing) = if p.alleycat {
            courier_priority_of(wi, de, p)
        } else {
            bike_priority_of(wi, de, if protected { kinds::TRACK_PRIORITY } else { 0.0 })
        };
        if gp <= 0.0 {
            return (INF, INF);
        }
        let mut pr = gp
            * match d.rules {
                Rules::ReferenceCalm => reference_calm_streets(own, de),
                Rules::Safer => calm_streets(de, own, protected),
                Rules::Direct => direct_streets(own, de),
                Rules::Explore => explore_streets(own),
                _ => 1.0,
            };
        // A custom profile's road types and fast roads (all 1 in a built-in:
        // multiplying by 1 changes no weight).
        if d.class_dials {
            pr *= p.class_dials[class_dial_index_view(wi, protected)];
        }
        if p.fast_road_factor != 1.0 && !protected && wi.rc() != RoadClass::Cycleway && fast_road(wi, de) {
            pr *= p.fast_road_factor;
        }
        let facility = if pushing { None } else { g.facility_of(way, own.infra(), de) };
        let (setting, speed_factor) = self.modifier_factors(de, way, own, protected, facility);
        pr *= setting;
        // `riding_level`.
        match if protected { kinds::QUIET } else { own.level() } {
            kinds::BUSY => {
                pr *= p.busy_factor;
                if p.busy_grade != 1.0 {
                    let speed = if de & 1 == 0 { wi.maxspeed_fwd() } else { wi.maxspeed_bwd() };
                    let severity = (kinds::traffic_points(wi.rc(), Some(speed), Some(wi.lanes())) - 2.0).max(0.0);
                    // Clamp here too: Params can be constructed without builtin's
                    // validation. Grading must never make a stretch cheaper.
                    pr *= d.busy_grade(p, severity);
                }
            }
            kinds::MODERATE => pr *= p.moderate_factor,
            _ => {}
        }
        if matches!(
            wi.rc(),
            RoadClass::Footway | RoadClass::Pedestrian | RoadClass::Path | RoadClass::Steps | RoadClass::Platform
        ) && wi.infra_best() != kinds::INFRA_PATH
        {
            pr *= p.footway_factor;
        }
        // Each factor of 1 changes nothing.
        if d.areas {
            let area = g.area((de >> 1) as usize);
            if area & graph::AREA_PARK != 0 {
                pr *= p.park_factor;
            }
            if area & vibrant_flag(g, p) != 0 {
                pr *= p.vibrant_factor;
            }
            pr *= sight_priority(area, p.sight_factor);
        }
        if pr <= 0.0 {
            return (INF, INF);
        }
        let riding = p.alleycat && wi.rc() != RoadClass::Steps && (opened || liberties_of_view(wi, de).next().is_some());
        let v = bike_speed(g, de, way, len, own, pushing, riding, facility) * speed_factor;
        let secs = len / (v / 3.6);
        let w = secs / pr + len * p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// (weight, seconds) for a direction by car: its length at the way's
    /// stored speed (a ferry's comes from its duration), scaled by road extras,
    /// road-class dials, and toll/ferry priorities. Ends-only directions keep
    /// their weight: the search admits them only in a drive's own areas
    /// (`car::Ends`), never in the shared weights.
    fn compute_car(&self, de: u32) -> (f32, f32) {
        let e = (de >> 1) as usize;
        let has_extra = self.p.car_motorway_extra != 0.0 || self.p.car_trunk_extra != 0.0;
        let has_priority = self.decided.class_dials || self.p.car_toll_priority != 1.0 || self.p.car_ferry_priority != 1.0;
        let need_rc = has_extra || self.decided.class_dials;
        let (v, flags, len, rc) = match self.g.layout {
            graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let he = edges_hot[e];
                let Some(c) = self.g.car_ways.get(he.way as usize) else {
                    return (INF, INF);
                };
                let v = if de & 1 == 0 { c.fwd } else { c.bwd };
                if v == 0 {
                    return (INF, INF);
                }
                let rc = if need_rc { ways_hot[he.way as usize].rc() } else { RoadClass::Other };
                (v, c.flags, he.len, rc)
            }
            graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                let way = edge_way[e];
                let Some(c) = self.g.car_ways.get(way as usize) else {
                    return (INF, INF);
                };
                let v = if de & 1 == 0 { c.fwd } else { c.bwd };
                if v == 0 {
                    return (INF, INF);
                }
                let rc = if need_rc { ways[way as usize].rc() } else { RoadClass::Other };
                (v, c.flags, edge_len[e], rc)
            }
        };
        let secs = len / (f32::from(v) / 3.6);
        let extra = if has_extra {
            match rc {
                RoadClass::Motorway => self.p.car_motorway_extra,
                RoadClass::Trunk => self.p.car_trunk_extra,
                _ => 0.0,
            }
        } else {
            0.0
        };
        if !has_priority {
            return (secs + secs * extra + len * self.p.distance_influence / 1000.0, secs);
        }
        let mut pr = if self.decided.class_dials { self.p.class_dials[rc as usize] } else { 1.0 };
        if flags & crate::car::CAR_TOLL != 0 {
            pr *= self.p.car_toll_priority;
        }
        if flags & crate::car::CAR_FERRY != 0 {
            pr *= self.p.car_ferry_priority;
        }
        if pr <= 0.0 {
            return (INF, INF);
        }
        let base = if extra != 0.0 { secs + secs * extra } else { secs };
        let w = base / pr + len * self.p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// A turn by car, seconds (docs/DRIVING.md section 2). Closed at a car
    /// barrier except for turning back there (as car islands are built),
    /// and at a car ban. Otherwise a wait at a light, once per junction (a
    /// light at the start of the stretch just driven, under 40 m back, was
    /// this one's: divided roads map one on each carriageway), a stop sign
    /// or a give way; then a U-turn's price, or OSRM's turn delay where
    /// three or more car roads meet, plus the style's preference costs.
    pub(crate) fn car_turn(&self, de_in: u32, de_out: u32) -> f32 {
        let j = self.car_junction(de_in);
        if self.prefers_turns() {
            j.turn::<true>(self, de_in, de_out)
        } else {
            j.turn::<false>(self, de_in, de_out)
        }
    }

    /// fewer-turns prices turns (#95).
    #[inline]
    fn prefers_turns(&self) -> bool {
        self.p.car_turn_extra != 0.0 || self.p.car_bend_extra != 0.0
    }

    /// Physical turn and junction delay, excluding style preferences.
    pub(crate) fn car_turn_seconds(&self, de_in: u32, de_out: u32) -> f32 {
        self.car_junction(de_in).turn::<false>(self, de_in, de_out)
    }

    /// What a drive arriving by `de_in` meets at its junction, read once
    /// for all the turns out of it.
    fn car_junction(&self, de_in: u32) -> CarJunction {
        let g = self.g;
        let v = g.head(de_in);
        let flags = g.node_flags[v as usize];
        let k = crate::car::knobs();
        let wait = if flags & u32::from(kinds::N_SIGNALS) != 0 {
            let short = g.edge_len((de_in >> 1) as usize) < k.signal_cluster_m;
            if short && g.node_flags[g.tail(de_in) as usize] & u32::from(kinds::N_SIGNALS) != 0 {
                0.0
            } else {
                k.signal
            }
        } else if flags & u32::from(kinds::N_STOP | kinds::N_STOP_ALL) != 0 {
            k.stop
        } else if flags & u32::from(kinds::N_GIVE_WAY) != 0 {
            k.give_way
        } else {
            0.0
        };
        let arcs = g.out_arcs(v);
        // Three or more car roads, either way along them (a stretch's two directions share one way).
        let junction = arcs.len() > 2
            && arcs
                .iter()
                .filter(|&&a| crate::car::way(g, a).is_some_and(|c| c.fwd > 0 || c.bwd > 0))
                .take(3)
                .count()
                > 2;
        let (ring_in, left_hand) = if junction {
            let (wf, wf3) = g.way_car_turn_in_of(de_in);
            (wf & graph::W_ROUNDABOUT != 0, wf3 & graph::W3_LEFT_HAND != 0)
        } else {
            (false, false)
        };
        CarJunction {
            flags,
            wait,
            junction,
            ring_in,
            left_hand,
            bearing_in: if junction { g.bearing_in(de_in) } else { 0.0 },
            turn: k.turn,
            oncoming: k.oncoming,
        }
    }

    /// Rider settings (new rider, cargo bike, hill preference) and preferAlleys:
    /// (priority factor, speed factor). A protected lane (`protected`) counts
    /// as the cycleway it's priced as: a new rider's secondary and a cargo
    /// bike's main road are about riding in their traffic.
    fn modifier_factors<W: WayView>(&self, de: u32, way: u32, wi: W, protected: bool, facility: Option<&graph::FacilityFacts>) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
        if !d.modifiers {
            return (1.0, 1.0);
        }
        let (rc, ms) = if protected {
            (RoadClass::Cycleway, f32::INFINITY)
        } else {
            (wi.rc(), wi.maxspeed(de & 1 == 1).unwrap_or(f32::INFINITY))
        };
        let (_, _, slope, steepest) = g.climb(de);
        let rough = || match facility {
            Some(f) => d.rough.get(g, f.surface),
            None => g.way_is_rough_baked(way).unwrap_or_else(|| d.rough.get(g, g.way_surface(way))),
        };
        let width = facility.map_or(wi.max_width(), |f| f.max_width);
        let (mut pr, mut speed) = (1.0f32, 1.0f32);
        if p.new_rider && !p.alleycat && rc == RoadClass::Secondary {
            pr *= p.new_rider_secondary;
        }
        if p.prefer_alleys && !p.alleycat && wi.has3(graph::W3_ALLEY) {
            pr *= p.alley_factor;
        }
        if p.cargo && !p.alleycat {
            if rc == RoadClass::Steps {
                pr *= 0.01;
            }
            if width != graph::NO_WIDTH && width < 20 {
                pr *= 0.1;
            }
            if rc == RoadClass::Cycleway {
                pr *= 2.2;
            }
            if wi.bike_net() != 0 {
                pr *= 1.9;
            }
            if slope > 4.0 {
                pr *= 0.3;
            }
            if slope > 2.0 {
                pr *= 0.6;
            }
            if rc == RoadClass::Residential && ms <= 30.0 {
                pr *= 1.6;
            }
            if rc == RoadClass::Primary || (ms > 50.0 && ms < 150.0) {
                pr *= 0.2;
            }
            if rough() {
                pr *= 0.3;
            }
            if slope > 3.0 {
                speed *= 0.6;
            }
        }
        // Each factor to the hills' strength (`Decided::hill`).
        let f = &d.hill;
        match d.hills {
            Hills::Avoid => {
                if slope > 6.0 {
                    pr *= f[0];
                }
                if slope > 4.0 {
                    pr *= f[1];
                }
                if slope <= 2.0 {
                    pr *= f[2];
                }
                if matches!(rc, RoadClass::Residential | RoadClass::Cycleway) {
                    pr *= f[3];
                }
            }
            Hills::Seek => {
                if slope > 6.0 {
                    pr *= f[0];
                }
                if slope > 4.0 {
                    pr *= f[1];
                }
                if slope > 2.0 {
                    pr *= f[2];
                }
                if (-1.0..=1.0).contains(&slope) {
                    pr *= f[3];
                }
                if steepest > 10.0 {
                    pr *= f[4];
                }
                if rc == RoadClass::Cycleway || wi.bike_net() != 0 {
                    pr *= f[5];
                }
                if rough() {
                    pr *= f[6];
                }
                if rc == RoadClass::Residential {
                    pr *= f[7];
                }
            }
            Hills::Any | Hills::Other => {}
        }
        (pr, speed)
    }

    /// (weight, seconds) for a direction on foot, its access from `wi`.
    #[inline(never)]
    fn compute_foot<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
        let mut pr = foot_priority_of(wi, de);
        if pr <= 0.0 {
            return (INF, INF);
        }
        pr *= match d.rules {
            Rules::DirectWalk => walk_direct_streets(own),
            Rules::LocalWalk => walk_calm_streets(g, de, own, p.quiet_unmarked_crossings),
            Rules::ExploreWalk => walk_explore_streets(g, de, own, p.quiet_unmarked_crossings),
            _ => 1.0,
        };
        if wi.has2(graph::W2_SIDEWALK) {
            pr *= p.sidewalk_factor;
        }
        // A dial of 1 changes nothing.
        if d.class_dials {
            pr *= p.class_dials[class_dial_index_view(wi, false)];
        }
        pr *= walk_area_priority(g, de, p);
        if p.step_free {
            let rough = g.way_is_rough_baked(way).unwrap_or_else(|| d.rough.get(g, g.way_surface(way)));
            pr *= step_free_priority(g, de, own, rough);
        }
        // The hills setting, as for bikes.
        let (setting, _) = self.modifier_factors(de, way, own, false, None);
        pr *= setting;
        if pr <= 0.0 {
            return (INF, INF);
        }
        let secs = len / (foot_speed(g, de, way, len, own, p.walk_slopes) / 3.6);
        let w = secs / pr + len * p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// Whether this model rides a direction on a protected lane, apart from
    /// the road's traffic (`Params::protected_as_cycleway`).
    #[inline(always)]
    fn protected_on<W: WayView>(&self, own: W, de: u32) -> bool {
        self.protected_infra(own.infra(), de)
    }

    /// Like `protected_on`, using a raw `infra` byte without packing `HotWay`.
    #[inline(always)]
    fn protected_infra(&self, infra: u8, de: u32) -> bool {
        self.p.protected_as_cycleway && !self.p.foot && {
            let inf = if infra & kinds::INFRA_BY_DIRECTION == 0 {
                infra
            } else if de & 1 == 1 {
                (infra >> 3) & 7
            } else {
                infra & 7
            };
            inf == kinds::INFRA_PROTECTED
        }
    }

    /// How busy the traffic a direction rides in is: its road's, or quiet on
    /// a protected lane the model rides apart from it. A street being
    /// crossed, or turned across, is judged by its road's level.
    #[inline]
    fn riding_level(&self, de: u32) -> u8 {
        let (lv, infra, _, _) = self.g.way_turn_arm_of(de);
        if self.protected_infra(infra, de) { kinds::QUIET } else { lv }
    }

    /// The barrier flag that closes a junction to this model's traveller.
    pub(crate) fn blocks(&self) -> u32 {
        u32::from(if self.car {
            kinds::N_BLOCKS_CAR
        } else if self.p.foot {
            kinds::N_BLOCKS_FOOT
        } else {
            kinds::N_BLOCKS_BIKE
        })
    }

    /// Whether dropping a nonnegative turn cost is a valid relaxation.
    /// Experimental CLI parameters may contain negative prices; retain their
    /// existing search behavior instead of applying the dominance shortcut.
    pub(crate) fn nonnegative_turns(&self) -> bool {
        self.p.nonnegative_turns() && (!self.car || crate::car::knobs().nonnegative())
    }

    /// A conservative upper bound on any finite cost `turns_from_allowed` can
    /// produce for this metric, or `INF` when unbounded / cars / negative turns.
    pub(crate) fn max_finite_turn(&self) -> f32 {
        if self.car || !self.nonnegative_turns() {
            return INF;
        }
        let t = &self.p;
        let u = if t.u_turn.is_finite() { t.u_turn } else { 0.0 };
        if !t.turns {
            return u;
        }
        let sf = 1.0f32.max(t.cross_stop_all_factor).max(t.cross_stop_approach_factor);
        let busy = |lit: f32, unlit: f32| lit.max(unlit * sf);
        let non_u = busy(t.cross_busy_light, t.cross_busy)
            + t.cross_moderate
            + t.enter_busy
            + t.right.max(t.left)
            + t.sharp_extra
            + busy(t.left_across_busy_light, t.left_across_busy)
            + busy(t.cross_busy_light, t.cross_busy)
            + busy(t.through_busy_light, t.through_busy);
        let bound = non_u.max(u);
        if bound.is_finite() { bound * (1.0 + 1e-5) } else { INF }
    }

    /// A search-local fast reader for `(weight, seconds)` on this metric.
    /// When the metric uses a `WeightPool`, avoids TLS lookups and RefCell
    /// borrows on every direction; otherwise falls back to the metric directly.
    #[allow(clippy::needless_lifetimes)]
    pub(crate) fn fast_reader<'a>(&'a self) -> MetricReader<'a, 'g> {
        #[cfg(not(feature = "lazy-profile"))]
        if let Some(paged) = &self.paged
            && self.cache.is_none()
            && !self.alleycat_view
        {
            return MetricReader::Paged {
                m: self,
                reader: paged.reader(),
                has_ends: self.ends.is_some(),
                has_overlay: self.overlay.is_some(),
            };
        }
        MetricReader::Direct(self)
    }

    /// The cost of turning from `de_in` onto each direction leaving its end,
    /// in `out_arcs` order: `turn` for all of them, reading each street at
    /// the junction once rather than once per turn.
    pub fn turns_from(&self, de_in: u32, out: &mut Vec<f32>) {
        self.turns_from_allowed(de_in, out, |_, _| true);
    }
    /// Price only departures the caller may relax: `allowed` is asked once
    /// for each, with its place in `out_arcs`. Omitted arms still count as
    /// crossing traffic, and output retains the ordinary adjacency order.
    pub(crate) fn turns_from_allowed(&self, de_in: u32, out: &mut Vec<f32>, mut allowed: impl FnMut(usize, u32) -> bool) {
        let g = self.g;
        let v = g.head(de_in);
        let arcs = g.out_arcs(v);
        out.clear();
        if self.car {
            let j = self.car_junction(de_in);
            if self.prefers_turns() {
                out.extend(
                    arcs.iter()
                        .enumerate()
                        .map(|(i, &a)| if allowed(i, a) { j.turn::<true>(self, de_in, a) } else { INF }),
                );
            } else {
                out.extend(
                    arcs.iter()
                        .enumerate()
                        .map(|(i, &a)| if allowed(i, a) { j.turn::<false>(self, de_in, a) } else { INF }),
                );
            }
            return;
        }
        if g.node_flags[v as usize] & self.blocks() != 0 {
            // A private gate this view may open: price each movement on its own.
            if self.ends.is_some() && g.node_flags[v as usize] & u32::from(kinds::N_PRIVATE_BIKE | kinds::N_PRIVATE_FOOT) != 0 {
                out.extend(arcs.iter().enumerate().map(|(i, &a)| if allowed(i, a) { self.turn(de_in, a) } else { INF }));
            } else {
                out.resize(arcs.len(), INF);
            }
            return;
        }
        let t = &self.p;
        if !t.turns || arcs.len() > 16 {
            let bans = !t.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0;
            out.extend(arcs.iter().enumerate().map(|(i, &a)| {
                if !allowed(i, a) {
                    INF
                } else if !t.turns && !bans && a != de_in ^ 1 {
                    0.0
                } else {
                    self.turn(de_in, a)
                }
            }));
            return;
        }
        // Ask once a departure; with none to price, read nothing more.
        let mut mask = 0u16;
        for (i, &a) in arcs.iter().enumerate() {
            if allowed(i, a) {
                mask |= 1 << i;
            }
        }
        if mask == 0 {
            out.resize(arcs.len(), INF);
            return;
        }
        let allowed = |i: usize| mask & (1 << i) != 0;
        debug_assert_eq!(self.busy_turns, busy_turns(t), "Metric::p changed a price after construction");
        let b_in = g.de_bearing[de_in as usize][1];
        let context_in = if t.alleycat { None } else { g.street_context_id(de_in) };
        if !self.busy_turns {
            // Nothing busy or crossed costs anything: every busy price and
            // crossing below adds +0.0, and the cost they'd add to starts at
            // +0.0, so is never -0.0 and adding +0.0 leaves it as it is.
            // Only the turn's own angle and the street it stays on count.
            for (i, &a) in arcs.iter().enumerate() {
                if !allowed(i) {
                    out.push(INF);
                } else if a == de_in ^ 1 {
                    out.push(t.u_turn);
                } else if context_in.is_some() && g.street_context_id(a) == context_in {
                    out.push(0.0);
                } else {
                    let delta = bearing_delta(b_in, g.de_bearing[a as usize][0]);
                    let mut cost = 0.0;
                    if delta.abs() >= 30.0 {
                        cost += if delta > 0.0 { t.right } else { t.left };
                        if delta.abs() >= 120.0 {
                            cost += t.sharp_extra;
                        }
                    }
                    out.push(cost);
                }
            }
            self.ban_turns(de_in, v, arcs, out);
            return;
        }
        // The traffic we ride in, and the road's own, which a turn across it crosses.
        let (road_in, infra_in, flags_in, flags2_in, flags3_in) = g.way_turn_in_of(de_in);
        let protected_in = self.protected_infra(infra_in, de_in);
        let lv_in = if protected_in { kinds::QUIET } else { road_in };
        let left_hand = flags3_in & graph::W3_LEFT_HAND != 0;
        let in_signals = flags2_in & graph::W2_CROSSING_SIGNALS != 0;
        // Each street's heading off ours, how busy its road is, and its hot flags
        // (read once per arm instead of re-indexing edges/ways below).
        let crossing = arcs.len() > 2;
        let mut info = [(0.0f32, 0u8); 16];
        let mut arm_flags = [[0u8; 4]; 16]; // [infra, flags, flags2, 0]
        let mut any_busy_arm = false;
        match g.layout {
            graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                if crossing {
                    for (i, &a) in arcs.iter().enumerate() {
                        let w = &ways_hot[edges_hot[(a >> 1) as usize].way as usize];
                        let lv = w.level();
                        arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                        if lv == kinds::BUSY {
                            any_busy_arm = true;
                        }
                        info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), lv);
                    }
                } else {
                    for (i, &a) in arcs.iter().enumerate() {
                        if allowed(i) && a != de_in ^ 1 {
                            let w = &ways_hot[edges_hot[(a >> 1) as usize].way as usize];
                            arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                            info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), w.level());
                        }
                    }
                }
            }
            graph::GraphLayout::V4 { edge_way, ways, .. } => {
                if crossing {
                    for (i, &a) in arcs.iter().enumerate() {
                        let w = &ways[edge_way[(a >> 1) as usize] as usize];
                        let lv = w.level;
                        arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                        if lv == kinds::BUSY {
                            any_busy_arm = true;
                        }
                        info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), lv);
                    }
                } else {
                    for (i, &a) in arcs.iter().enumerate() {
                        if allowed(i) && a != de_in ^ 1 {
                            let w = &ways[edge_way[(a >> 1) as usize] as usize];
                            arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                            info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), w.level);
                        }
                    }
                }
            }
        }
        let info = &info[..arcs.len()];
        let arm_flags = &arm_flags[..arcs.len()];
        // At a node of two streets, no other is crossed or passed: the scans
        // over a junction's other arms below would find none.
        let bike_crossings = crossing && t.bike_crossings && !t.foot && lv_in != kinds::BUSY && any_busy_arm;
        let din = de_in >> 1;
        let at = Arrival {
            de_in,
            v,
            arcs,
            info,
            ring_in: flags_in & graph::W_ROUNDABOUT != 0,
            protected_in,
            lv_in,
        };
        for (i, &a) in arcs.iter().enumerate() {
            if !allowed(i) {
                out.push(INF);
                continue;
            }
            if a == de_in ^ 1 {
                out.push(t.u_turn);
                continue;
            }
            let [infra_out, flags_out, flags2_out, _] = arm_flags[i];
            // The movement's lights, read only where a price depends on them,
            // reusing flags2 already loaded for de_in and arm `a`.
            let lit = std::cell::OnceCell::new();
            let signals = || {
                *lit.get_or_init(|| {
                    in_signals
                        || flags2_out & graph::W2_CROSSING_SIGNALS != 0
                        || if t.foot {
                            g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
                        } else {
                            self.crossing_signals(v)
                        }
                })
            };
            let protected_out = self.protected_infra(infra_out, a);
            let ring_out = flags_out & graph::W_ROUNDABOUT != 0;
            let (delta, road_out) = info[i];
            let lv_out = if protected_out { kinds::QUIET } else { road_out };
            if context_in.is_some() && g.street_context_id(a) == context_in {
                out.push(
                    self.median_crossing_level(de_in, a, lv_out, signals) + self.busy_junction_at(&at, i, ring_out, arm_flags, protected_out, lv_out, signals),
                );
                continue;
            }
            let abs = delta.abs();
            let walked = self.walk_crossing(v, de_in, a);
            if walked > 0.0 {
                out.push(walked);
                continue;
            }
            let crosses = bike_crossings
                && lv_out != kinds::BUSY
                && arcs
                    .iter()
                    .zip(info)
                    .any(|(&b, &(off, lv))| lv == kinds::BUSY && b >> 1 != din && b >> 1 != a >> 1 && crosses_busy_line(off, delta));
            let mut cost = if crosses {
                self.busy_price(v, signals(), t.cross_busy_light, t.cross_busy)
            } else {
                0.0
            };
            if !t.foot && lv_in != kinds::BUSY && lv_out == kinds::BUSY {
                cost += t.enter_busy;
            }
            if abs >= 30.0 {
                cost += if delta > 0.0 { t.right } else { t.left };
                if abs >= 120.0 {
                    cost += t.sharp_extra;
                }
                if across_traffic(delta, left_hand) && (road_in == kinds::BUSY || road_out == kinds::BUSY) {
                    cost += self.busy_price(v, signals(), t.left_across_busy_light, t.left_across_busy);
                }
            } else if crossing {
                let (mut left, mut right) = (kinds::QUIET, kinds::QUIET);
                for (&b, &(off, lv)) in arcs.iter().zip(info) {
                    let e = b >> 1;
                    if e == din || e == a >> 1 {
                        continue;
                    }
                    if (45.0..=135.0).contains(&off) {
                        right = right.max(lv);
                    } else if (-135.0..=-45.0).contains(&off) {
                        left = left.max(lv);
                    }
                }
                let worst = left.min(right);
                if worst == kinds::BUSY && lv_in != kinds::BUSY && lv_out != kinds::BUSY && (!t.bike_crossings || t.foot) {
                    cost += self.busy_price(v, signals(), t.cross_busy_light, t.cross_busy);
                } else if worst == kinds::MODERATE && lv_in == kinds::QUIET && lv_out == kinds::QUIET && cost == 0.0 && !signals() {
                    cost += t.cross_moderate;
                }
            }
            out.push(
                cost + self.median_crossing_level(de_in, a, lv_out, signals)
                    + self.busy_junction_at(&at, i, ring_out, arm_flags, protected_out, lv_out, signals),
            );
        }
        self.ban_turns(de_in, v, arcs, out);
    }

    /// Close the banned turns out of `de_in` at `v` (bikes only).
    #[inline]
    fn ban_turns(&self, de_in: u32, v: u32, arcs: &[u32], out: &mut [f32]) {
        let g = self.g;
        if !self.p.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0 {
            for (&a, cost) in arcs.iter().zip(out) {
                if g.turn_bans.binary_search(&[de_in, a]).is_ok() {
                    *cost = INF;
                }
            }
        }
    }

    /// On foot, crossing a street at a mapped crossing: from a path to a path
    /// through a crossing node on a moderate or busy street, at whatever
    /// angle (a sidewalk often meets its crosswalk at a right angle). The
    /// cost is a fixed one, so a walk doesn't cross without a light unless
    /// it saves real distance; a crosswalk's own length is too short for a
    /// multiplier on it to matter.
    fn walk_crossing(&self, v: u32, de_in: u32, de_out: u32) -> f32 {
        let (g, t) = (self.g, &self.p);
        if !t.foot {
            return 0.0;
        }
        let flags = g.node_flags[v as usize];
        let is_path = |rc: RoadClass, f2: u8| rc.is_path() || f2 & graph::W2_CROSSING != 0;
        let (rc_in, lv_in, f2_in) = g.way_walk_facts_of(de_in);
        let (rc_out, lv_out, f2_out) = g.way_walk_facts_of(de_out);
        let crossed = if is_path(rc_in, f2_in) && is_path(rc_out, f2_out) {
            if flags & u32::from(kinds::N_CROSSING) == 0 {
                return 0.0;
            }
            g.out_arcs(v)
                .iter()
                .filter_map(|&a| {
                    let (rc, lv, f2) = g.way_walk_facts_of(a);
                    (!is_path(rc, f2)).then_some(lv)
                })
                .max()
                .unwrap_or(kinds::QUIET)
        } else {
            // Stepping off a path or a quieter street onto a busier street's
            // carriageway is crossing it, or walking in its traffic: walks
            // reach across a divided street, or a corner with no crosswalk,
            // this way.
            let before = if is_path(rc_in, f2_in) { kinds::QUIET } else { lv_in };
            if is_path(rc_out, f2_out) || lv_out <= before {
                return 0.0;
            }
            lv_out
        };
        let signals = f2_in & graph::W2_CROSSING_SIGNALS != 0 || f2_out & graph::W2_CROSSING_SIGNALS != 0 || flags & u32::from(kinds::N_SIGNALS) != 0;
        match crossed {
            kinds::BUSY => {
                if signals {
                    t.cross_busy_light
                } else {
                    t.cross_busy
                }
            }
            kinds::MODERATE if !signals => t.cross_moderate,
            _ => 0.0,
        }
    }

    /// Control belongs to this movement: the node or either traversed
    /// crossing way. Bikes also retain their existing nearby-node rule;
    /// way signals never enter that shared radius lookup.
    pub fn turn_signals(&self, v: u32, de_in: u32, de_out: u32) -> bool {
        self.g.way_has2_of(de_in, graph::W2_CROSSING_SIGNALS)
            || self.g.way_has2_of(de_out, graph::W2_CROSSING_SIGNALS)
            || if self.p.foot {
                self.g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
            } else {
                self.crossing_signals(v)
            }
    }

    /// The bike rule uses the same 25 m signal radius as the crossing ruler.
    fn crossing_signals(&self, v: u32) -> bool {
        self.g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
            || self.bike_signals.get(v as usize / 32).is_some_and(|bits| bits & (1 << (v % 32)) != 0)
    }

    /// Crossing a divided road through its median link (#43): a busy
    /// crossing's price on entering the link, added after all existing turn
    /// costs. A link ridden on a protected lane is quiet to ride, so the
    /// straight-on rule already prices each carriageway it crosses.
    #[inline]
    fn median_crossing(&self, de_in: u32, de_out: u32, signals: impl FnOnce() -> bool) -> f32 {
        self.median_crossing_level(de_in, de_out, self.riding_level(de_out), signals)
    }

    #[inline]
    fn median_crossing_level(&self, de_in: u32, de_out: u32, lv_out: u8, signals: impl FnOnce() -> bool) -> f32 {
        let t = &self.p;
        if !t.foot
            && t.turns
            && (t.cross_busy != 0.0 || t.cross_busy_light != 0.0)
            && lv_out == kinds::BUSY
            && crate::median_links::is_entry(self.g, de_in, de_out)
        {
            self.busy_price(self.g.head(de_in), signals(), t.cross_busy_light, t.cross_busy)
        } else {
            0.0
        }
    }

    /// A through junction uses the existing straight crossing's arm angles.
    /// On a roundabout, count a busy non-roundabout arm at any angle, once
    /// per node, only while continuing on the ring. Entry and exit never
    /// qualify. Protected directions ride apart from the junction's traffic.
    #[inline]
    fn busy_junction(&self, incoming: u32, outgoing: u32, signals: bool) -> f32 {
        let (g, p) = (self.g, &self.p);
        if p.foot || !p.turns || (p.through_busy == 0.0 && p.through_busy_light == 0.0) {
            return 0.0;
        }
        let (lv_in, infra_in, flags_in, _) = g.way_turn_arm_of(incoming);
        let (lv_out, infra_out, flags_out, _) = g.way_turn_arm_of(outgoing);
        if self.protected_infra(infra_in, incoming) || self.protected_infra(infra_out, outgoing) {
            return 0.0;
        }
        let ring_in = flags_in & graph::W_ROUNDABOUT != 0;
        let ring_out = flags_out & graph::W_ROUNDABOUT != 0;
        if ring_in != ring_out {
            return 0.0;
        }
        let ring = ring_in && ring_out;
        let before = g.bearing_in(incoming);
        if !ring && (lv_in != kinds::BUSY || lv_out != kinds::BUSY || angle_delta(before, g.bearing_out(outgoing)).abs() >= 30.0) {
            return 0.0;
        }
        let v = g.head(incoming);
        let (mut left, mut right) = (false, false);
        for &arc in g.out_arcs(v) {
            if arc >> 1 == incoming >> 1 || arc >> 1 == outgoing >> 1 {
                continue;
            }
            let (lv_arc, _, flags_arc, _) = g.way_turn_arm_of(arc);
            if lv_arc != kinds::BUSY {
                continue;
            }
            if ring {
                if flags_arc & graph::W_ROUNDABOUT == 0 {
                    return self.busy_price(v, signals, p.through_busy_light, p.through_busy);
                }
            } else {
                let off = angle_delta(before, g.bearing_out(arc));
                right |= (45.0..=135.0).contains(&off);
                left |= (-135.0..=-45.0).contains(&off);
            }
        }
        if left && right {
            self.busy_price(v, signals, p.through_busy_light, p.through_busy)
        } else {
            0.0
        }
    }

    /// `busy_junction` for departure `i` of a junction `turns_from_allowed`
    /// has read (`Arrival`): the same price to the bit, from the arms'
    /// headings and levels already worked out, reading the lights only
    /// where it charges.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn busy_junction_at(
        &self,
        at: &Arrival,
        i: usize,
        ring_out: bool,
        arm_flags: &[[u8; 4]],
        protected_out: bool,
        lv_out: u8,
        signals: impl FnOnce() -> bool,
    ) -> f32 {
        let p = &self.p;
        if at.arcs.len() <= 2 || p.foot || !p.turns || (p.through_busy == 0.0 && p.through_busy_light == 0.0) || at.protected_in || protected_out {
            return 0.0;
        }
        let outgoing = at.arcs[i];
        if at.ring_in != ring_out {
            return 0.0;
        }
        let ring = at.ring_in;
        // `info`'s heading is `angle_delta` of the stored bearings, to the bit
        // (`bearing_delta`), and protected directions have returned above,
        // so each level is the direction's riding level.
        if !ring && (at.lv_in != kinds::BUSY || lv_out != kinds::BUSY || at.info[i].0.abs() >= 30.0) {
            return 0.0;
        }
        let (mut left, mut right) = (false, false);
        for (k, (&arc, &(off, lv))) in at.arcs.iter().zip(at.info).enumerate() {
            if arc >> 1 == at.de_in >> 1 || arc >> 1 == outgoing >> 1 || lv != kinds::BUSY {
                continue;
            }
            if ring {
                if arm_flags[k][1] & graph::W_ROUNDABOUT == 0 {
                    return self.busy_price(at.v, signals(), p.through_busy_light, p.through_busy);
                }
            } else {
                right |= (45.0..=135.0).contains(&off);
                left |= (-135.0..=-45.0).contains(&off);
            }
        }
        if left && right {
            self.busy_price(at.v, signals(), p.through_busy_light, p.through_busy)
        } else {
            0.0
        }
    }

    /// A busy crossing's price at junction v: lit, stopped (#37), or neither.
    fn busy_price(&self, v: u32, signals: bool, lit: f32, unlit: f32) -> f32 {
        if signals {
            lit
        } else if bit(&self.bike_stops.0, v) {
            unlit * self.p.cross_stop_all_factor
        } else if bit(&self.bike_stops.1, v) {
            unlit * self.p.cross_stop_approach_factor
        } else {
            unlit
        }
    }

    /// A street's line separates the approach and departure, even at an
    /// oblique junction, a T, or where a path meets its crosswalk. Joining or
    /// leaving the busy carriageway keeps the separate across-traffic cost.
    fn bike_crossing(&self, v: u32, de_in: u32, de_out: u32) -> f32 {
        let (g, t) = (self.g, &self.p);
        let lv_in = self.riding_level(de_in);
        let lv_out = self.riding_level(de_out);
        if lv_in == kinds::BUSY || lv_out == kinds::BUSY {
            return 0.0;
        }
        let before = g.bearing_in(de_in);
        let turn = angle_delta(before, g.bearing_out(de_out));
        let crossed = g
            .out_arcs(v)
            .iter()
            .filter_map(|&a| {
                if a >> 1 == de_in >> 1 || a >> 1 == de_out >> 1 {
                    return None;
                }
                let lv = g.way_level_of(a);
                if lv != kinds::BUSY {
                    return None;
                }
                let b = g.bearing_out(a);
                let incoming = angle_delta(before, b);
                crosses_busy_line(incoming, turn).then_some(lv)
            })
            .max()
            .unwrap_or(kinds::QUIET);
        let signals = self.turn_signals(v, de_in, de_out);
        match crossed {
            kinds::BUSY => self.busy_price(v, signals, t.cross_busy_light, t.cross_busy),
            _ => 0.0,
        }
    }

    /// Motorway arms responsible for an actual junction crossing charge.
    /// Sided walks use search::sides::crossed_arms instead.
    pub fn ramp_crossing_arms(&self, incoming: u32, outgoing: u32) -> Vec<u32> {
        let (g, p) = (self.g, &self.p);
        if !g.car_roads || !p.turns || outgoing == incoming ^ 1 {
            return Vec::new();
        }
        let v = g.head(incoming);
        let signals = self.turn_signals(v, incoming, outgoing);
        let before = g.bearing_in(incoming);
        let delta = angle_delta(before, g.bearing_out(outgoing));
        let context = !p.alleycat && g.same_street_context(incoming, outgoing);
        let bike = !context && !p.foot && p.bike_crossings && self.bike_crossing(v, incoming, outgoing) > 0.0;
        let walked = if context { 0.0 } else { self.walk_crossing(v, incoming, outgoing) };
        let path = |a| {
            let w = g.way_hot_of(a);
            w.rc().is_path() || w.has2(graph::W2_CROSSING)
        };
        let walk = walked > 0.0 && path(incoming) && path(outgoing);
        let through = self.busy_junction(incoming, outgoing, signals) > 0.0;
        let straight = !context
            && walked <= 0.0
            && delta.abs() < 30.0
            && (p.foot || !p.bike_crossings)
            && self.riding_level(incoming) != kinds::BUSY
            && self.riding_level(outgoing) != kinds::BUSY
            && [-1.0, 1.0].iter().all(|side| {
                g.out_arcs(v).iter().any(|&a| {
                    let off = angle_delta(before, g.bearing_out(a)) * side;
                    a >> 1 != incoming >> 1 && a >> 1 != outgoing >> 1 && g.way_level_of(a) == kinds::BUSY && (45.0..=135.0).contains(&off)
                })
            });
        let ring_in = g.way_has_flag_of(incoming, graph::W_ROUNDABOUT);
        g.out_arcs(v)
            .iter()
            .copied()
            .filter(|&a| {
                if g.way_rc_of(a) != kinds::RoadClass::Motorway || a >> 1 == incoming >> 1 || a >> 1 == outgoing >> 1 {
                    return false;
                }
                let off = angle_delta(before, g.bearing_out(a));
                (bike && crosses_busy_line(off, delta)) || walk || ((through || straight) && (ring_in || (45.0..=135.0).contains(&off.abs())))
            })
            .collect()
    }

    pub fn turn(&self, de_in: u32, de_out: u32) -> f32 {
        if self.car {
            return self.car_turn(de_in, de_out);
        }
        let g = self.g;
        let v = g.head(de_in);
        if g.node_flags[v as usize] & self.blocks() != 0 && !self.gate_opens(v, de_in, de_out) {
            return INF;
        }
        let t = &self.p;
        if !t.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0 && g.turn_bans.binary_search(&[de_in, de_out]).is_ok() {
            return INF;
        }
        if de_out == de_in ^ 1 {
            return t.u_turn;
        }
        if !t.turns {
            return 0.0;
        }
        if !t.alleycat && g.same_street_context(de_in, de_out) {
            let signals = self.turn_signals(v, de_in, de_out);
            return self.median_crossing(de_in, de_out, || signals) + self.busy_junction(de_in, de_out, signals);
        }
        let walked = self.walk_crossing(v, de_in, de_out);
        if walked > 0.0 {
            return walked;
        }
        let delta = angle_delta(g.bearing_in(de_in), g.bearing_out(de_out)); // + is right
        let a = delta.abs();
        let signals = self.turn_signals(v, de_in, de_out);
        // The traffic we ride in, and the roads', which a turn across them crosses.
        let (road_in, infra_in, _, _, flags3_in) = g.way_turn_in_of(de_in);
        let (road_out, infra_out, _, _) = g.way_turn_arm_of(de_out);
        let lv_in = if self.protected_infra(infra_in, de_in) { kinds::QUIET } else { road_in };
        let lv_out = if self.protected_infra(infra_out, de_out) { kinds::QUIET } else { road_out };
        let mut cost = if t.bike_crossings && !t.foot {
            self.bike_crossing(v, de_in, de_out)
        } else {
            0.0
        };
        if !t.foot && lv_in != kinds::BUSY && lv_out == kinds::BUSY {
            cost += t.enter_busy;
        }
        if a >= 30.0 {
            cost += if delta > 0.0 { t.right } else { t.left };
            if a >= 120.0 {
                cost += t.sharp_extra;
            }
            // Across traffic (left, or right where traffic drives on the
            // left): onto a busy street, or off one.
            if across_traffic(delta, flags3_in & graph::W3_LEFT_HAND != 0) && (road_in == kinds::BUSY || road_out == kinds::BUSY) {
                cost += self.busy_price(v, signals, t.left_across_busy_light, t.left_across_busy);
            }
        } else {
            // Straight on: is there a busy street across our way here? Across
            // means on both sides: passing the end of one (a T) isn't crossing it.
            let (mut left, mut right) = (kinds::QUIET, kinds::QUIET);
            let din = de_in >> 1;
            let dout = de_out >> 1;
            for &arc in g.out_arcs(v) {
                let e = arc >> 1;
                if e == din || e == dout {
                    continue;
                }
                let lv = g.way_level_of(arc);
                let off = angle_delta(g.bearing_in(de_in), g.bearing_out(arc));
                if (45.0..=135.0).contains(&off) {
                    right = right.max(lv);
                } else if (-135.0..=-45.0).contains(&off) {
                    left = left.max(lv);
                }
            }
            let worst = left.min(right);
            if worst == kinds::BUSY && lv_in != kinds::BUSY && lv_out != kinds::BUSY && (!t.bike_crossings || t.foot) {
                cost += self.busy_price(v, signals, t.cross_busy_light, t.cross_busy);
            } else if worst == kinds::MODERATE && lv_in == kinds::QUIET && lv_out == kinds::QUIET && !signals && cost == 0.0 {
                cost += t.cross_moderate;
            }
        }
        cost + self.median_crossing_level(de_in, de_out, lv_out, || signals) + self.busy_junction(de_in, de_out, signals)
    }
}

/// The most a rider's settings can multiply a stretch's priority by, so a
/// cost under the settings is never below the profile's own divided by this.
/// (A new rider's setting only ever raises costs.)
pub fn modifier_factor_max(p: &Params) -> f32 {
    let mut most = 1.0f32;
    if p.step_free {
        most *= 2.0 * 1.8; // a pedestrian street, smooth
    }
    if p.cargo && !p.alleycat {
        most *= 2.2 * 1.9; // a cycleway, on a bike route
    }
    if p.prefer_alleys && !p.alleycat {
        most *= p.alley_factor.max(1.0);
    }
    most *= match p.hills.as_str() {
        "avoid" => (1.3f32 * 1.2).powf(p.hills_strength.max(0.0)),
        // Over 6% all three slope rules apply, then max_slope, a bike route and a residential street.
        "seek" => (2.5f32 * 2.0 * 1.5 * 1.8 * 1.4 * 1.3).powf(p.hills_strength.max(0.0)),
        _ => 1.0,
    };
    most
}

/// Whether a model carries any of a rider's settings (`profile_only` drops them).
fn has_modifiers(p: &Params) -> bool {
    p.new_rider || p.cargo || p.prefer_alleys || p.hills != "any" || p.step_free
}

/// λ for a potential estimate: the most model
/// `t` can make any cost cheaper than model `s` does, from their
/// parameters alone, so a lower bound worked out under `s` and divided by
/// λ never overestimates a cost under `t`.
///
/// `turns`: the bound carries turn and crossing prices (a bike's weights
/// with each direction's least turn folded in, `hierarchy::customize`), so
/// a price `t` lowers raises λ too (the 1b review's fourth finding);
/// without, prices are left out of both. Walking sides only ever raise a
/// walk's cost (`search::sides`), so neither model's count. A rider's
/// settings in `t` alone divide by the most they lower a stretch
/// (`modifier_factor_max`; none of them prices a turn); settings in `s` must
/// be `t`'s exactly. A drive's extras on motorways and trunks only raise.
///
/// None where no finite λ holds: another mode or rules, a fact `t` reads
/// differently, a price cut to nothing, a busy grade eased, a drive's
/// extra lowered, or a setting `s` has that `t` doesn't.
pub fn lowering(s: &Params, t: &Params, turns: bool) -> Option<f32> {
    lowering_parts(s, t, turns).map(|l| l.lambda)
}

/// What `lowering` works out, in parts.
struct Lowering {
    /// λ itself.
    lambda: f32,
    /// The most `t` raises a stretch's priority over `s`'s, the rider's
    /// settings included, and the most it lowers a turn's price: the
    /// divisor before the distance influence is weighed.
    priority: f32,
    /// Each model's distance influence, weight a metre.
    per_m: (f32, f32),
}

/// Finite `f32` equality matching JSON number semantics (`-0.0 == 0.0`);
/// any non-finite value compares unequal.
#[inline]
fn finite_f32_eq(a: f32, b: f32) -> bool {
    a.is_finite() && b.is_finite() && a == b
}

/// `u_turn` equality: finite values match as JSON numbers (`-0.0 == 0.0`),
/// and `+inf` ("never allowed", serialized as JSON `null`) matches `+inf`.
#[inline]
fn u_turn_eq(a: f32, b: f32) -> bool {
    (a == INF && b == INF) || finite_f32_eq(a, b)
}

impl Params {
    /// Zero-allocation structural equality over every serialized field of
    /// `Params` (all fields except `#[serde(skip)]` `custom`). Matches JSON
    /// value semantics on valid parameters (`-0.0 == 0.0`, `u_turn == INF`),
    /// and returns `false` if any compared float is non-finite (other than
    /// `u_turn == +inf`).
    pub fn same_serialized(&self, other: &Self) -> bool {
        self.same_serialized_inner(other, false)
    }

    /// `same_serialized`, ignoring `distance_influence` (used by
    /// `hierarchy::Pool::blend` to find profiles that differ only in
    /// distance influence).
    pub fn same_except_distance_influence(&self, other: &Self) -> bool {
        self.same_serialized_inner(other, true)
    }

    fn same_serialized_inner(&self, other: &Self, ignore_distance_influence: bool) -> bool {
        // Exhaustive destructuring (no `..`): adding a field to `Params`
        // forces updating this comparison.
        let Params {
            rules,
            car_motorway_extra,
            car_trunk_extra,
            car_turn_extra,
            car_turn_per_km,
            car_turn_max,
            car_bend_extra,
            car_toll_priority,
            car_ferry_priority,
            new_rider,
            alleycat,
            alleycat_wrong_way,
            alleycat_footway,
            alleycat_alley,
            alleycat_private,
            alleycat_pedestrian,
            new_rider_secondary,
            cargo,
            prefer_alleys,
            alley_factor,
            hills,
            hills_strength,
            foot,
            sides,
            absent_side_factor,
            step_free,
            walk_slopes,
            distance_influence,
            turns,
            right,
            left,
            sharp_extra,
            u_turn,
            left_across_busy,
            left_across_busy_light,
            enter_busy,
            cross_busy,
            cross_busy_light,
            cross_moderate,
            through_busy,
            through_busy_light,
            bike_crossings,
            crossing_signal_radius,
            cross_stop_all_factor,
            cross_stop_approach_factor,
            long_leg_m,
            long_leg_weight,
            tile_leg_weight,
            detour_cap,
            detour_extra_m,
            busy_factor,
            busy_grade,
            moderate_factor,
            protected_as_cycleway,
            footway_factor,
            park_factor,
            vibrant_factor,
            beside_busy_factor,
            vibrant_busy_factor,
            sight_factor,
            places_vibrant,
            class_dials,
            fast_road_factor,
            sidewalk_factor,
            quiet_unmarked_crossings,
            custom: _,
        } = self;
        let Params {
            rules: o_rules,
            car_motorway_extra: o_car_motorway_extra,
            car_trunk_extra: o_car_trunk_extra,
            car_turn_extra: o_car_turn_extra,
            car_turn_per_km: o_car_turn_per_km,
            car_turn_max: o_car_turn_max,
            car_bend_extra: o_car_bend_extra,
            car_toll_priority: o_car_toll_priority,
            car_ferry_priority: o_car_ferry_priority,
            new_rider: o_new_rider,
            alleycat: o_alleycat,
            alleycat_wrong_way: o_alleycat_wrong_way,
            alleycat_footway: o_alleycat_footway,
            alleycat_alley: o_alleycat_alley,
            alleycat_private: o_alleycat_private,
            alleycat_pedestrian: o_alleycat_pedestrian,
            new_rider_secondary: o_new_rider_secondary,
            cargo: o_cargo,
            prefer_alleys: o_prefer_alleys,
            alley_factor: o_alley_factor,
            hills: o_hills,
            hills_strength: o_hills_strength,
            foot: o_foot,
            sides: o_sides,
            absent_side_factor: o_absent_side_factor,
            step_free: o_step_free,
            walk_slopes: o_walk_slopes,
            distance_influence: o_distance_influence,
            turns: o_turns,
            right: o_right,
            left: o_left,
            sharp_extra: o_sharp_extra,
            u_turn: o_u_turn,
            left_across_busy: o_left_across_busy,
            left_across_busy_light: o_left_across_busy_light,
            enter_busy: o_enter_busy,
            cross_busy: o_cross_busy,
            cross_busy_light: o_cross_busy_light,
            cross_moderate: o_cross_moderate,
            through_busy: o_through_busy,
            through_busy_light: o_through_busy_light,
            bike_crossings: o_bike_crossings,
            crossing_signal_radius: o_crossing_signal_radius,
            cross_stop_all_factor: o_cross_stop_all_factor,
            cross_stop_approach_factor: o_cross_stop_approach_factor,
            long_leg_m: o_long_leg_m,
            long_leg_weight: o_long_leg_weight,
            tile_leg_weight: o_tile_leg_weight,
            detour_cap: o_detour_cap,
            detour_extra_m: o_detour_extra_m,
            busy_factor: o_busy_factor,
            busy_grade: o_busy_grade,
            moderate_factor: o_moderate_factor,
            protected_as_cycleway: o_protected_as_cycleway,
            footway_factor: o_footway_factor,
            park_factor: o_park_factor,
            vibrant_factor: o_vibrant_factor,
            beside_busy_factor: o_beside_busy_factor,
            vibrant_busy_factor: o_vibrant_busy_factor,
            sight_factor: o_sight_factor,
            places_vibrant: o_places_vibrant,
            class_dials: o_class_dials,
            fast_road_factor: o_fast_road_factor,
            sidewalk_factor: o_sidewalk_factor,
            quiet_unmarked_crossings: o_quiet_unmarked_crossings,
            custom: _,
        } = other;

        rules == o_rules
            && finite_f32_eq(*car_motorway_extra, *o_car_motorway_extra)
            && finite_f32_eq(*car_trunk_extra, *o_car_trunk_extra)
            && finite_f32_eq(*car_turn_extra, *o_car_turn_extra)
            && finite_f32_eq(*car_turn_per_km, *o_car_turn_per_km)
            && finite_f32_eq(*car_turn_max, *o_car_turn_max)
            && finite_f32_eq(*car_bend_extra, *o_car_bend_extra)
            && finite_f32_eq(*car_toll_priority, *o_car_toll_priority)
            && finite_f32_eq(*car_ferry_priority, *o_car_ferry_priority)
            && new_rider == o_new_rider
            && alleycat == o_alleycat
            && finite_f32_eq(*alleycat_wrong_way, *o_alleycat_wrong_way)
            && finite_f32_eq(*alleycat_footway, *o_alleycat_footway)
            && finite_f32_eq(*alleycat_alley, *o_alleycat_alley)
            && finite_f32_eq(*alleycat_private, *o_alleycat_private)
            && finite_f32_eq(*alleycat_pedestrian, *o_alleycat_pedestrian)
            && finite_f32_eq(*new_rider_secondary, *o_new_rider_secondary)
            && cargo == o_cargo
            && prefer_alleys == o_prefer_alleys
            && finite_f32_eq(*alley_factor, *o_alley_factor)
            && hills == o_hills
            && finite_f32_eq(*hills_strength, *o_hills_strength)
            && foot == o_foot
            && sides == o_sides
            && finite_f32_eq(*absent_side_factor, *o_absent_side_factor)
            && step_free == o_step_free
            && walk_slopes == o_walk_slopes
            && (ignore_distance_influence || finite_f32_eq(*distance_influence, *o_distance_influence))
            && turns == o_turns
            && finite_f32_eq(*right, *o_right)
            && finite_f32_eq(*left, *o_left)
            && finite_f32_eq(*sharp_extra, *o_sharp_extra)
            && u_turn_eq(*u_turn, *o_u_turn)
            && finite_f32_eq(*left_across_busy, *o_left_across_busy)
            && finite_f32_eq(*left_across_busy_light, *o_left_across_busy_light)
            && finite_f32_eq(*enter_busy, *o_enter_busy)
            && finite_f32_eq(*cross_busy, *o_cross_busy)
            && finite_f32_eq(*cross_busy_light, *o_cross_busy_light)
            && finite_f32_eq(*cross_moderate, *o_cross_moderate)
            && finite_f32_eq(*through_busy, *o_through_busy)
            && finite_f32_eq(*through_busy_light, *o_through_busy_light)
            && bike_crossings == o_bike_crossings
            && finite_f32_eq(*crossing_signal_radius, *o_crossing_signal_radius)
            && finite_f32_eq(*cross_stop_all_factor, *o_cross_stop_all_factor)
            && finite_f32_eq(*cross_stop_approach_factor, *o_cross_stop_approach_factor)
            && finite_f32_eq(*long_leg_m, *o_long_leg_m)
            && finite_f32_eq(*long_leg_weight, *o_long_leg_weight)
            && finite_f32_eq(*tile_leg_weight, *o_tile_leg_weight)
            && finite_f32_eq(*detour_cap, *o_detour_cap)
            && finite_f32_eq(*detour_extra_m, *o_detour_extra_m)
            && finite_f32_eq(*busy_factor, *o_busy_factor)
            && finite_f32_eq(*busy_grade, *o_busy_grade)
            && finite_f32_eq(*moderate_factor, *o_moderate_factor)
            && protected_as_cycleway == o_protected_as_cycleway
            && finite_f32_eq(*footway_factor, *o_footway_factor)
            && finite_f32_eq(*park_factor, *o_park_factor)
            && finite_f32_eq(*vibrant_factor, *o_vibrant_factor)
            && finite_f32_eq(*beside_busy_factor, *o_beside_busy_factor)
            && finite_f32_eq(*vibrant_busy_factor, *o_vibrant_busy_factor)
            && finite_f32_eq(*sight_factor, *o_sight_factor)
            && places_vibrant == o_places_vibrant
            && class_dials.iter().zip(o_class_dials).all(|(&a, &b)| finite_f32_eq(a, b))
            && finite_f32_eq(*fast_road_factor, *o_fast_road_factor)
            && finite_f32_eq(*sidewalk_factor, *o_sidewalk_factor)
            && quiet_unmarked_crossings == o_quiet_unmarked_crossings
    }
}

fn lowering_parts(s: &Params, t: &Params, turns: bool) -> Option<Lowering> {
    if s.is_car() || t.is_car() {
        if !s.is_car() || !t.is_car() {
            return None;
        }
        let (rise, stretch, turn) = car_lowering_parts(s, t, turns, true, !turns)?;
        let lambda = stretch.max(turn);
        let priority = rise.max(turn);
        return (lambda.is_finite() && lambda >= 1.0 && priority.is_finite() && priority >= 1.0).then_some(Lowering {
            lambda,
            priority,
            per_m: (s.distance_influence / 1000.0, t.distance_influence / 1000.0),
        });
    }
    if !s.car_motorway_extra.is_finite()
        || !t.car_motorway_extra.is_finite()
        || !s.car_trunk_extra.is_finite()
        || !t.car_trunk_extra.is_finite()
        || t.car_motorway_extra < s.car_motorway_extra
        || t.car_trunk_extra < s.car_trunk_extra
    {
        return None;
    }
    let modifiers = if !has_modifiers(s) {
        modifier_factor_max(t)
    } else if s.new_rider == t.new_rider
        && s.cargo == t.cargo
        && s.prefer_alleys == t.prefer_alleys
        && finite_f32_eq(s.alley_factor, t.alley_factor)
        && s.hills == t.hills
        && finite_f32_eq(s.hills_strength, t.hills_strength)
        && s.step_free == t.step_free
    {
        1.0
    } else {
        return None;
    };
    let (rise, stretch, turn) = profile_lowering_parts_with(s, t, turns, true, true, !turns)?;
    let lambda = (stretch * modifiers).max(turn);
    let priority = (rise * modifiers).max(turn);
    (lambda.is_finite() && lambda >= 1.0 && priority.is_finite() && priority >= 1.0).then_some(Lowering {
        lambda,
        priority,
        per_m: (s.distance_influence / 1000.0, t.distance_influence / 1000.0),
    })
}

/// A bound worked out under model `s` as an estimate for model `t`
/// (#87): divide it by the first number and add the second for every
/// metre still to go. Every stretch's weight is its riding time over its
/// priority plus its length times the distance influence; `t` raises a
/// priority by at most Λ (the factors, the rider's settings, and with
/// `turns` the turn prices, as `lowering` has them), so a weight under
/// `t` is at least `s`'s divided by Λ plus (`t`'s distance influence less
/// `s`'s divided by Λ) a metre. Where that's more than nothing (a detour
/// cap's retry, a rider's setting, a dial that only raises the distance
/// influence), it's (Λ, that); otherwise (`lowering`'s λ, 0), the
/// distance influence folded into the divisor. None as `lowering`.
pub fn bound(s: &Params, t: &Params, turns: bool) -> Option<(f32, f32)> {
    let l = lowering_parts(s, t, turns)?;
    let (bs, bt) = l.per_m;
    // A little less, for the f32 sums the search makes of it.
    let more = (bt - bs / l.priority) * (1.0 - 1e-4);
    Some(if more > 0.0 { (l.priority, more) } else { (l.lambda, 0.0) })
}

/// Zero-allocation structural check matching what `comparable` leaves fixed:
/// every serialized field of `Params` not compared individually by
/// `profile_lowering_parts_with` must agree exactly.
#[allow(clippy::too_many_arguments)]
fn same_comparable(
    s: &Params,
    t: &Params,
    with_turns: bool,
    ignore_sides: bool,
    ignore_car_road_extras: bool,
    ignore_car_turns: bool,
    ignore_turns_flag: bool,
    ignore_crossings: bool,
) -> bool {
    // Exhaustive destructuring (no `..`): adding a field to `Params`
    // forces deciding here whether lowering compares or requires equality on it.
    let Params {
        rules: _,
        car_motorway_extra,
        car_trunk_extra,
        car_turn_extra,
        car_turn_per_km,
        car_turn_max,
        car_bend_extra,
        car_toll_priority,
        car_ferry_priority,
        new_rider: _,
        alleycat,
        alleycat_wrong_way,
        alleycat_footway,
        alleycat_alley,
        alleycat_private,
        alleycat_pedestrian,
        new_rider_secondary,
        cargo: _,
        prefer_alleys: _,
        alley_factor: _,
        hills: _,
        hills_strength: _,
        foot,
        sides,
        absent_side_factor,
        step_free: _,
        walk_slopes,
        distance_influence: _,
        turns,
        right: _,
        left: _,
        sharp_extra: _,
        u_turn: _,
        left_across_busy: _,
        left_across_busy_light: _,
        enter_busy: _,
        cross_busy: _,
        cross_busy_light: _,
        cross_moderate: _,
        through_busy: _,
        through_busy_light: _,
        bike_crossings,
        crossing_signal_radius,
        cross_stop_all_factor,
        cross_stop_approach_factor,
        long_leg_m: _,
        long_leg_weight: _,
        tile_leg_weight: _,
        detour_cap: _,
        detour_extra_m: _,
        busy_factor: _,
        busy_grade: _,
        moderate_factor: _,
        protected_as_cycleway,
        footway_factor: _,
        park_factor: _,
        vibrant_factor: _,
        beside_busy_factor: _,
        vibrant_busy_factor: _,
        sight_factor: _,
        places_vibrant: _,
        class_dials: _,
        fast_road_factor: _,
        sidewalk_factor: _,
        quiet_unmarked_crossings: _,
        custom: _,
    } = s;
    let Params {
        rules: _,
        car_motorway_extra: t_car_motorway_extra,
        car_trunk_extra: t_car_trunk_extra,
        car_turn_extra: t_car_turn_extra,
        car_turn_per_km: t_car_turn_per_km,
        car_turn_max: t_car_turn_max,
        car_bend_extra: t_car_bend_extra,
        car_toll_priority: t_car_toll_priority,
        car_ferry_priority: t_car_ferry_priority,
        new_rider: _,
        alleycat: t_alleycat,
        alleycat_wrong_way: t_alleycat_wrong_way,
        alleycat_footway: t_alleycat_footway,
        alleycat_alley: t_alleycat_alley,
        alleycat_private: t_alleycat_private,
        alleycat_pedestrian: t_alleycat_pedestrian,
        new_rider_secondary: t_new_rider_secondary,
        cargo: _,
        prefer_alleys: _,
        alley_factor: _,
        hills: _,
        hills_strength: _,
        foot: t_foot,
        sides: t_sides,
        absent_side_factor: t_absent_side_factor,
        step_free: _,
        walk_slopes: t_walk_slopes,
        distance_influence: _,
        turns: t_turns,
        right: _,
        left: _,
        sharp_extra: _,
        u_turn: _,
        left_across_busy: _,
        left_across_busy_light: _,
        enter_busy: _,
        cross_busy: _,
        cross_busy_light: _,
        cross_moderate: _,
        through_busy: _,
        through_busy_light: _,
        bike_crossings: t_bike_crossings,
        crossing_signal_radius: t_crossing_signal_radius,
        cross_stop_all_factor: t_cross_stop_all_factor,
        cross_stop_approach_factor: t_cross_stop_approach_factor,
        long_leg_m: _,
        long_leg_weight: _,
        tile_leg_weight: _,
        detour_cap: _,
        detour_extra_m: _,
        busy_factor: _,
        busy_grade: _,
        moderate_factor: _,
        protected_as_cycleway: t_protected_as_cycleway,
        footway_factor: _,
        park_factor: _,
        vibrant_factor: _,
        beside_busy_factor: _,
        vibrant_busy_factor: _,
        sight_factor: _,
        places_vibrant: _,
        class_dials: _,
        fast_road_factor: _,
        sidewalk_factor: _,
        quiet_unmarked_crossings: _,
        custom: _,
    } = t;

    (ignore_car_road_extras || (finite_f32_eq(*car_motorway_extra, *t_car_motorway_extra) && finite_f32_eq(*car_trunk_extra, *t_car_trunk_extra)))
        && finite_f32_eq(*car_toll_priority, *t_car_toll_priority)
        && finite_f32_eq(*car_ferry_priority, *t_car_ferry_priority)
        && (ignore_car_turns
            || (finite_f32_eq(*car_turn_extra, *t_car_turn_extra)
                && finite_f32_eq(*car_turn_per_km, *t_car_turn_per_km)
                && finite_f32_eq(*car_turn_max, *t_car_turn_max)
                && finite_f32_eq(*car_bend_extra, *t_car_bend_extra)))
        && alleycat == t_alleycat
        && finite_f32_eq(*alleycat_wrong_way, *t_alleycat_wrong_way)
        && finite_f32_eq(*alleycat_footway, *t_alleycat_footway)
        && finite_f32_eq(*alleycat_alley, *t_alleycat_alley)
        && finite_f32_eq(*alleycat_private, *t_alleycat_private)
        && finite_f32_eq(*alleycat_pedestrian, *t_alleycat_pedestrian)
        && finite_f32_eq(*new_rider_secondary, *t_new_rider_secondary)
        && foot == t_foot
        && walk_slopes == t_walk_slopes
        && protected_as_cycleway == t_protected_as_cycleway
        && (!with_turns
            || ((ignore_sides || (sides == t_sides && finite_f32_eq(*absent_side_factor, *t_absent_side_factor)))
                && (ignore_turns_flag || turns == t_turns)
                && (ignore_crossings
                    || (bike_crossings == t_bike_crossings
                        && finite_f32_eq(*crossing_signal_radius, *t_crossing_signal_radius)
                        && finite_f32_eq(*cross_stop_all_factor, *t_cross_stop_all_factor)
                        && finite_f32_eq(*cross_stop_approach_factor, *t_cross_stop_approach_factor)))))
}

fn prices(p: &Params) -> [f32; 12] {
    [
        p.right,
        p.left,
        p.sharp_extra,
        p.u_turn,
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.through_busy,
        p.through_busy_light,
    ]
}

/// The profiles' half of `lowering`, rider's settings aside: (the most `t`
/// lowers a stretch's weight below `s`'s, the most it lowers a turn's or
/// crossing's price, 1 when `with_turns` is off). None when the two differ
/// in more than the fields compared one by one, or where no finite λ
/// holds (a price cut to nothing, a busy grade eased).
///
/// A stretch weight is seconds ÷ priority + metres × distance influence.
/// Priorities raised by at most λp (the product of the factors' rises, since
/// one stretch can be in a park, on a vibrant block and busy at once) cut the
/// first term by at most λp; a lower distance influence cuts the second.
/// Their ratio is largest on the cheapest-to-ride metre (`min_secs_per_m`).
pub fn profile_lowering(s: &Params, t: &Params, with_turns: bool) -> Option<(f32, f32)> {
    profile_lowering_parts(s, t, with_turns).map(|(_, stretch, turn)| (stretch, turn))
}

/// `profile_lowering`, with the priorities' rise (λp) first.
fn profile_lowering_parts(s: &Params, t: &Params, with_turns: bool) -> Option<(f32, f32, f32)> {
    profile_lowering_parts_with(s, t, with_turns, false, false, false)
}

#[inline]
fn car_road_extra(p: &Params, rc: usize) -> f32 {
    if rc == RoadClass::Motorway as usize {
        p.car_motorway_extra
    } else if rc == RoadClass::Trunk as usize {
        p.car_trunk_extra
    } else {
        0.0
    }
}

/// The highest effective priority multiplier any car stretch can reach under `p`.
fn car_priority_max(p: &Params) -> f32 {
    let mut best_class = 1.0f32;
    for rc in 0..20usize {
        let extra = car_road_extra(p, rc).max(0.0);
        best_class = best_class.max(p.class_dials[rc] / (1.0 + extra));
    }
    best_class * p.car_toll_priority.max(1.0) * p.car_ferry_priority.max(1.0)
}

/// Car half of `lowering_parts` / `profile_lowering_parts_with`: exact
/// certified `(lp, stretch, turn)` between two car models.
fn car_lowering_parts(s: &Params, t: &Params, with_turns: bool, allow_extra_change: bool, ignore_car_turns: bool) -> Option<(f32, f32, f32)> {
    if !s.is_car() || !t.is_car() || s.foot || t.foot {
        return None;
    }
    for v in [
        s.car_motorway_extra,
        t.car_motorway_extra,
        s.car_trunk_extra,
        t.car_trunk_extra,
        s.car_turn_extra,
        t.car_turn_extra,
        s.car_bend_extra,
        t.car_bend_extra,
        s.car_turn_per_km,
        t.car_turn_per_km,
        s.car_turn_max,
        t.car_turn_max,
    ] {
        if !v.is_finite() || v < 0.0 {
            return None;
        }
    }
    if !allow_extra_change {
        if !finite_f32_eq(s.car_motorway_extra, t.car_motorway_extra) || !finite_f32_eq(s.car_trunk_extra, t.car_trunk_extra) {
            return None;
        }
    } else if !t.custom && (t.car_motorway_extra < s.car_motorway_extra || t.car_trunk_extra < s.car_trunk_extra) {
        return None;
    }
    if !s.class_dials[ALLEY].is_finite() || !t.class_dials[ALLEY].is_finite() {
        return None;
    }
    let mut class_rise = 1.0f32;
    for rc in 0..20usize {
        let (ds, dt) = (s.class_dials[rc], t.class_dials[rc]);
        if !(ds.is_finite() && dt.is_finite() && ds > 0.0 && dt >= 0.0) {
            return None;
        }
        let (es, et) = (car_road_extra(s, rc), car_road_extra(t, rc));
        if es == et {
            if dt > ds {
                class_rise = class_rise.max(dt / ds);
            }
        } else if dt > ds || et < es {
            // Effective priority on `rc` is `d / (1 + extra)`. When `dt > ds`
            // partially cancels `et > es`, guard against 1-ULP f32 rounding.
            let r = (f64::from(dt) / f64::from(ds)) * ((1.0 + f64::from(es)) / (1.0 + f64::from(et)));
            if r > 0.99999 {
                class_rise = class_rise.max((r.max(1.0) * (1.0 + 1e-6)) as f32);
            }
        }
    }
    let rise = |a: f32, b: f32| (a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0).then(|| (b / a).max(1.0));
    let lp = class_rise * rise(s.car_toll_priority, t.car_toll_priority)? * rise(s.car_ferry_priority, t.car_ferry_priority)?;
    let (bs, bt) = (s.distance_influence / 1000.0, t.distance_influence / 1000.0);
    if !(bs.is_finite() && bt.is_finite() && bs >= 0.0 && bt >= 0.0) {
        return None;
    }
    let stretch = if bt * lp >= bs {
        lp
    } else {
        let a = min_secs_per_m(s) * (1.0 - 1e-4);
        if a <= 0.0 && bt <= 0.0 {
            return None;
        }
        lp.max((a + bs) / (a / lp + bt))
    };
    let mut turn = 1.0f32;
    if with_turns {
        if s.u_turn.is_nan() || t.u_turn.is_nan() || s.u_turn < 0.0 || t.u_turn < 0.0 {
            return None;
        }
        if t.u_turn < s.u_turn {
            if t.u_turn <= 0.0 || !s.u_turn.is_finite() {
                return None;
            }
            turn = turn.max(s.u_turn / t.u_turn);
        }
        if !ignore_car_turns {
            for (a, b) in [
                (s.car_turn_extra, t.car_turn_extra),
                (s.car_bend_extra, t.car_bend_extra),
                (s.car_turn_per_km, t.car_turn_per_km),
            ] {
                if b < a {
                    if b <= 0.0 {
                        return None;
                    }
                    turn = turn.max(a / b);
                }
            }
            if s.car_turn_per_km > 0.0 && t.car_turn_max > 0.0 {
                if s.car_turn_max == 0.0 {
                    return None;
                }
                if t.car_turn_max < s.car_turn_max {
                    turn = turn.max(s.car_turn_max / t.car_turn_max);
                }
            }
        }
    }
    Some((lp, stretch, turn))
}

fn profile_lowering_parts_with(
    s: &Params,
    t: &Params,
    with_turns: bool,
    ignore_sides: bool,
    ignore_car_road_extras: bool,
    ignore_car_turns: bool,
) -> Option<(f32, f32, f32)> {
    if s.is_car() || t.is_car() {
        return car_lowering_parts(s, t, with_turns, ignore_car_road_extras, ignore_car_turns);
    }
    // Any pair (#84) for a custom profile; a built-in's model is bounded only
    // by its own table and vibrant count, as before v2, so v1's estimates,
    // and its answers' work, stay exactly as they were.
    let any_pair = t.custom;
    if !any_pair && (s.rules != t.rules || s.places_vibrant != t.places_vibrant) {
        return None;
    }
    // Without turns `s` charges only U-turns, whatever `t` does at a junction.
    let ignore_turns_flag = with_turns && any_pair && !s.turns;
    // `s` prices no crossings (Direct): how `t` finds and prices its
    // crossings only adds to what `s` charges.
    let ignore_crossings = with_turns && any_pair && crossing_prices(s).iter().all(|&c| c == 0.0);
    if !same_comparable(
        s,
        t,
        with_turns,
        ignore_sides,
        ignore_car_road_extras,
        ignore_car_turns,
        ignore_turns_flag,
        ignore_crossings,
    ) {
        return None;
    }
    if !s.busy_grade.is_finite() || !t.busy_grade.is_finite() || t.busy_grade > s.busy_grade {
        return None;
    }
    // The factors a stretch's priority can take together. On foot a busy
    // street's factor is one of two: beside a vibrant block or not.
    let rise = |a: f32, b: f32| (a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0).then(|| (b / a).max(1.0));
    let vibrant = if s.places_vibrant == t.places_vibrant {
        rise(s.vibrant_factor, t.vibrant_factor)?
    } else if s.foot {
        // On foot a vibrant block also changes which busy factor applies.
        return None;
    } else {
        // Two counts of vibrant blocks: a stretch may be vibrant under either alone.
        rise(1.0, t.vibrant_factor)? * rise(s.vibrant_factor, 1.0)?
    };
    let mut lp = rise(s.park_factor, t.park_factor)? * vibrant * rise(s.sight_factor, t.sight_factor)?;
    lp *= street_rise(s, t)? * rise(s.fast_road_factor, t.fast_road_factor)?;
    if s.foot {
        lp *= rise(s.beside_busy_factor, t.beside_busy_factor)?.max(rise(s.vibrant_busy_factor, t.vibrant_busy_factor)?);
        // A sidewalk's factor, and an unmarked crosswalk over a quiet street
        // spared the walking rules' 0.4 (both flags can co-occur on one way).
        let quiet_cross = if t.quiet_unmarked_crossings && !s.quiet_unmarked_crossings {
            1.0 / 0.4
        } else {
            1.0
        };
        lp *= rise(s.sidewalk_factor, t.sidewalk_factor)? * quiet_cross;
    } else {
        // A stretch is ridden in busy, moderate or quiet traffic: one factor
        // at most (a custom profile's; a built-in's takes both, as before v2).
        let (busy, moderate) = (rise(s.busy_factor, t.busy_factor)?, rise(s.moderate_factor, t.moderate_factor)?);
        lp *= if any_pair { busy.max(moderate) } else { busy * moderate } * rise(s.footway_factor, t.footway_factor)?;
    }
    let (bs, bt) = (s.distance_influence / 1000.0, t.distance_influence / 1000.0);
    if !(bs.is_finite() && bt.is_finite() && bs >= 0.0 && bt >= 0.0) {
        return None;
    }
    let stretch = if bt * lp >= bs {
        lp
    } else {
        // The least riding time a metre costs under s, a little less for rounding.
        let a = min_secs_per_m(s) * (1.0 - 1e-4);
        if a <= 0.0 && bt <= 0.0 {
            return None;
        }
        lp.max((a + bs) / (a / lp + bt))
    };
    let mut turn = 1.0f32;
    if with_turns {
        for (a, b) in prices(s).into_iter().zip(prices(t)) {
            if a.is_nan() || b.is_nan() || a < 0.0 || b < 0.0 {
                return None;
            }
            if b < a {
                if b <= 0.0 {
                    return None;
                }
                turn = turn.max(a / b);
            }
        }
    }
    Some((lp, stretch, turn))
}

/// The eight crossing prices (the rest of `prices` are the turns').
fn crossing_prices(p: &Params) -> [f32; 8] {
    [
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.through_busy,
        p.through_busy_light,
    ]
}

/// The least and the most a model's street table (its `rules`) can multiply
/// a stretch's priority by, on a stretch whose `class_dials` entry is
/// `index` (`class_dial_index`), whatever its speed, lanes, routes, tunnels
/// or crossings. `protected`: the model rides protected lanes as cycleways,
/// so the cycleway's entry also holds protected lanes on any road. None for
/// a table this doesn't know.
fn street_range(p: &Params, index: usize, protected: bool) -> Option<(f32, f32)> {
    let is = |c: RoadClass| index == c as usize || (index == ALLEY && c == RoadClass::Service);
    let any = |c: &[RoadClass]| c.iter().any(|&c| is(c));
    let r = match p.rules.as_str() {
        // A protected lane is priced as a cycleway, the same as one.
        "safer" => {
            if is(RoadClass::Cycleway) {
                return Some((1.4, 1.4 * 1.6));
            }
            let (lo, hi) = if any(&[RoadClass::Primary, RoadClass::Trunk]) {
                (0.1, 0.1)
            } else if is(RoadClass::Secondary) {
                (0.25, 1.0)
            } else if is(RoadClass::Tertiary) {
                (1.3, 1.3)
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                (0.95, 0.95)
            } else if is(RoadClass::Service) {
                (0.35, 0.35)
            } else {
                (1.0, 1.0)
            };
            // Fast roads ×0.3; a bike route on a quiet street ×1.6.
            (lo * 0.3, hi * 1.6)
        }
        "gh-direct" | "gh-fun" if protected && is(RoadClass::Cycleway) => {
            // These tables read a protected lane's road, whatever it is.
            let mut range = (f32::INFINITY, 0.0f32);
            for i in 0..CLASS_DIALS {
                let (lo, hi) = street_range(p, i, false)?;
                range = (range.0.min(lo), range.1.max(hi));
            }
            return Some(range);
        }
        "gh-direct" => {
            let (lo, hi) = if is(RoadClass::Service) {
                (0.5, 0.5)
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                (0.85, 0.85)
            } else if is(RoadClass::Tertiary) {
                (1.1, 1.1)
            } else if is(RoadClass::Secondary) {
                (1.4, 1.4)
            } else if is(RoadClass::Primary) {
                (0.6, 1.0)
            } else {
                (1.0, 1.0)
            };
            // Fast roads ×0.5.
            (lo * 0.5, hi)
        }
        // A walking route ×1.5, and spared the secondary and tertiary cuts.
        "gh-fun" => {
            if any(&[RoadClass::Path, RoadClass::Footway]) {
                (2.2, 2.2 * 1.5)
            } else if is(RoadClass::Pedestrian) {
                (2.0, 2.0 * 1.5)
            } else if any(&[RoadClass::Residential, RoadClass::LivingStreet]) {
                (1.8, 1.8 * 1.5)
            } else if is(RoadClass::Cycleway) {
                (1.2, 1.2 * 1.5)
            } else if any(&[RoadClass::Primary, RoadClass::Trunk]) {
                (0.2, 0.2 * 1.5)
            } else if is(RoadClass::Secondary) {
                (0.6, 1.5)
            } else if is(RoadClass::Tertiary) {
                (0.8, 1.5)
            } else {
                (1.0, 1.5)
            }
        }
        "direct-walk" => {
            let v = if is(RoadClass::Service) {
                0.6
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                0.9
            } else if is(RoadClass::Tertiary) {
                1.15
            } else if any(&[RoadClass::Secondary, RoadClass::Primary]) {
                1.35
            } else {
                1.0
            };
            (v, v)
        }
        // A walking route, a tunnel and an unmarked crossing multiply in.
        "local-walk" => {
            let v = if any(&[RoadClass::Pedestrian, RoadClass::LivingStreet]) {
                1.4
            } else if is(RoadClass::Path) {
                1.2
            } else if is(RoadClass::Service) {
                0.6
            } else {
                1.0
            };
            (v * 0.6 * 0.4, v * 1.3)
        }
        "explore-walk" => {
            let (lo, hi) = if any(&[RoadClass::Pedestrian, RoadClass::LivingStreet]) {
                (1.8, 1.8)
            } else if is(RoadClass::Path) {
                (1.4, 1.4)
            } else if is(RoadClass::Footway) {
                (1.0, 1.4)
            } else if is(RoadClass::Service) {
                (0.5, 0.5)
            } else {
                (1.0, 1.0)
            };
            (lo * 0.5 * 0.4, hi * 1.6)
        }
        // No table: the mode's own profile alone.
        "none" | "plain" => (1.0, 1.0),
        _ => return None,
    };
    Some(r)
}

/// The most `t`'s street table and road-type preferences together raise a
/// stretch's priority over `s`'s (#84): on one table, the largest ratio of
/// their preferences for one entry (a stretch takes one entry); on two, the
/// most `t`'s table can give a stretch over the least `s`'s can, entry by
/// entry, times the preferences' ratio. None where the two read protected
/// lanes differently, or for a table `street_range` doesn't know.
fn street_rise(s: &Params, t: &Params) -> Option<f32> {
    if s.protected_as_cycleway != t.protected_as_cycleway || s.foot != t.foot {
        return None;
    }
    let protected = s.protected_as_cycleway && !s.foot;
    let mut most = 1.0f32;
    for i in 0..CLASS_DIALS {
        let (a, b) = (s.class_dials[i], t.class_dials[i]);
        if !(a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0) {
            return None;
        }
        let tables = if s.rules == t.rules {
            1.0
        } else {
            let ((lo, _), (_, hi)) = (street_range(s, i, protected)?, street_range(t, i, protected)?);
            hi / lo
        };
        most = most.max(tables * b / a);
    }
    Some(most)
}

/// The profile without the rider's settings.
pub fn profile_only(p: &Params) -> Params {
    Params {
        new_rider: false,
        cargo: false,
        prefer_alleys: false,
        hills: "any".into(),
        hills_strength: 1.0,
        step_free: false,
        ..p.clone()
    }
}

/// The least riding time a metre can cost under a model, before its
/// distance influence: `lower_bound` without it (`preferences::lowering`).
pub fn min_secs_per_m(p: &Params) -> f32 {
    min_weight_per_m(p) - p.distance_influence / 1000.0
}

/// The least weight a metre can have under a model, from its rules: the
/// highest priority any stretch can reach, at its highest travel speed.
fn min_weight_per_m(p: &Params) -> f32 {
    if p.is_car() {
        // The fastest a car's stored speed can be, divided by the highest
        // effective priority any stretch can reach.
        return 1.0 / (crate::car::MAX_KMH / 3.6 * car_priority_max(p)) + p.distance_influence / 1000.0;
    }
    if p.foot {
        // PREFER at most, 5 km/h and 5% faster downhill, and the walking model's best.
        let rules_max = match p.rules.as_str() {
            "direct-walk" => 1.35,       // a primary or secondary in town
            "local-walk" => 1.4 * 1.3,   // a pedestrian street on a walking route
            "explore-walk" => 1.8 * 1.6, // the same, for Explore
            _ => 1.0,
        };
        // A walker can also take a ferry at up to 15 km/h. Ferry ways have
        // UNCHANGED foot priority and no street-class bonus (ferry_info),
        // but OSM relations can put them on a walking route. Area and rider
        // factors still apply to both kinds of travel.
        let ferry_bonus = match p.rules.as_str() {
            "local-walk" => 1.3,
            "explore-walk" => 1.6,
            _ => 1.0,
        };
        let fastest = (5.0_f32 * 1.05 / 3.6 * 1.2 * rules_max).max(15.0 / 3.6 * ferry_bonus);
        let areas = p.park_factor.max(1.0)
            * p.vibrant_factor.max(1.0)
            * p.beside_busy_factor.max(1.0)
            * p.vibrant_busy_factor.max(1.0)
            * p.sight_factor.max(1.0)
            * p.sidewalk_factor.max(1.0);
        return 1.0 / (fastest * areas * modifier_factor_max(p) * class_dial_max(p)) + p.distance_influence / 1000.0;
    }
    let best_bike_priority = 1.5 * 1.4; // BEST, on an international or national route
    let rules_max = match p.rules.as_str() {
        "gh-calm" | "safer" => 1.4 * 1.6, // a cycleway, on a bike route
        "gh-direct" => 1.4,               // a secondary
        "gh-fun" => 2.2 * 1.5,            // a path, on a walking route
        _ => 1.0,
    };
    let factors = p.busy_factor.max(1.0)
        * p.moderate_factor.max(1.0)
        * p.footway_factor.max(1.0)
        * p.park_factor.max(1.0)
        * p.vibrant_factor.max(1.0)
        * p.sight_factor.max(1.0)
        * class_dial_max(p)
        * p.fast_road_factor.max(1.0)
        * modifier_factor_max(p);
    let shortcuts = if p.alleycat {
        p.alleycat_wrong_way.max(1.0) * p.alleycat_footway.max(1.0) * p.alleycat_alley.max(1.0) * p.alleycat_private.max(1.0) * p.alleycat_pedestrian.max(1.0)
    } else {
        1.0
    };
    let factors = factors * shortcuts;
    let v_max = 18.0 * 1.1 / 3.6;
    1.0 / (v_max * best_bike_priority * rules_max * factors) + p.distance_influence / 1000.0
}

/// The most a custom profile's road-type preferences raise a stretch's
/// priority: 1 for a built-in.
fn class_dial_max(p: &Params) -> f32 {
    p.class_dials.iter().fold(1.0f32, |m, &d| m.max(d))
}

/// Whether a turn by `delta` (`angle_delta`, positive is right) crosses the
/// oncoming traffic: a left turn, or a right one where traffic drives on the left.
pub fn across_traffic(delta: f32, left_hand: bool) -> bool {
    if left_hand { delta > 0.0 } else { delta < 0.0 }
}

/// `angle_delta` for two stored bearings (hundredths of a degree): the same
/// value to the bit for every pair (the test below tries them all). Two
/// bearings of 0 to 360 degrees differ by a full turn at most, and the
/// remainder of anything less is itself, so it's left out.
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

/// A search-local fast reader for `(weight, seconds)` on one `Metric`.
#[allow(clippy::large_enum_variant)]
pub(crate) enum MetricReader<'a, 'g> {
    #[cfg(not(feature = "lazy-profile"))]
    Paged {
        m: &'a Metric<'g>,
        reader: crate::weight_cache::PageReader<'a>,
        has_ends: bool,
        has_overlay: bool,
    },
    Direct(&'a Metric<'g>),
}

impl<'a, 'g> MetricReader<'a, 'g> {
    #[inline(always)]
    pub(crate) fn is_paged(&self) -> bool {
        #[cfg(not(feature = "lazy-profile"))]
        {
            matches!(self, MetricReader::Paged { .. })
        }
        #[cfg(feature = "lazy-profile")]
        {
            false
        }
    }

    /// Direction weight, bit-for-bit identical to `Metric::weight`.
    #[inline(always)]
    pub(crate) fn weight(&mut self, de: u32) -> f32 {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged {
                m,
                reader,
                has_ends,
                has_overlay,
            } => {
                let mut w = reader.get_or(de, || m.compute(de)).0;
                if *has_ends && w == INF {
                    w = m.opened(de).0;
                }
                if *has_overlay && let Some(o) = &m.overlay {
                    w += o.penalty(de >> 1);
                }
                w
            }
            MetricReader::Direct(m) => m.weight(de),
        }
    }

    /// `(weight, seconds)` bit-for-bit identical to `Metric::weight_and_seconds`.
    #[inline(always)]
    pub(crate) fn weight_and_seconds(&mut self, de: u32) -> (f32, f32) {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged {
                m,
                reader,
                has_ends,
                has_overlay,
            } => {
                let (mut w, mut s) = reader.get_or(de, || m.compute(de));
                if *has_ends && (w == INF || s == INF) {
                    let opened = m.opened(de);
                    if w == INF {
                        w = opened.0;
                    }
                    if s == INF {
                        s = opened.1;
                    }
                }
                if *has_overlay && let Some(o) = &m.overlay {
                    w += o.penalty(de >> 1);
                }
                (w, s)
            }
            MetricReader::Direct(m) => m.weight_and_seconds(de),
        }
    }

    #[inline(always)]
    pub(crate) fn usable(&mut self, de: u32) -> bool {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged { .. } => self.weight_and_seconds(de).0.is_finite(),
            MetricReader::Direct(m) => m.usable(de),
        }
    }

    #[inline(always)]
    pub(crate) fn seconds(&mut self, de: u32) -> f32 {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged { m, reader, has_ends, .. } => {
                let s = reader.get_or(de, || m.compute(de)).1;
                if *has_ends && s == INF { m.opened(de).1 } else { s }
            }
            MetricReader::Direct(m) => m.seconds(de),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stored_bearings_turn_as_their_degrees_do() {
        use rayon::prelude::*;
        // Every pair of stored bearings, 0 to 360.00 degrees.
        let differ = (0..=36000u16)
            .into_par_iter()
            .map(|a| {
                (0..=36000u16)
                    .filter(|&b| super::bearing_delta(a, b).to_bits() != super::angle_delta(f64::from(a) / 100.0, f64::from(b) / 100.0).to_bits())
                    .count()
            })
            .sum::<usize>();
        assert_eq!(differ, 0);
    }

    use super::*;

    #[test]
    fn filtered_turns_keep_crossing_arms_and_scalar_prices() {
        use crate::test_support::Network;
        for extra in [0, 15] {
            let mut nodes = vec![[-1000, 0], [0, 0], [1000, 0], [0, -1000], [0, 1000]];
            nodes.extend((0..extra).map(|i| [1000, 100 + i * 100]));
            for flags in [0, kinds::N_TURN_BAN, kinds::N_BLOCKS_BIKE | kinds::N_BLOCKS_FOOT] {
                let mut n = Network::new(&nodes);
                n.edge(0, 1);
                n.edge(1, 2);
                for v in 3..nodes.len() {
                    n.edge(1, v as u32).way.level = kinds::BUSY;
                }
                n.flags[1] = flags;
                let mut g = n.build();
                g.turn_bans = &[[0, 4]];
                for model in ["safer", "direct", "walk-chill", "bike-blank"] {
                    let p = Params::builtin(model, None).unwrap();
                    for m in [Metric::lazy(&g, p.clone()), Metric::cached(&g, p)] {
                        if model == "safer" && flags == 0 {
                            assert!(m.turn(0, 2) > 0.0, "excluded busy arms still price crossing them");
                        }
                        for keep in [None, Some(2), Some(4), Some(1)] {
                            let mut costs = vec![123.0];
                            let mut asked = Vec::new();
                            m.turns_from_allowed(0, &mut costs, |i, a| {
                                asked.push((i, a));
                                Some(a) == keep
                            });
                            assert!(asked.iter().all(|&(i, a)| g.out_arcs(1)[i] == a));
                            assert!(asked.windows(2).all(|w| w[0].0 < w[1].0), "each departure asked once, in order");
                            assert_eq!(costs.len(), g.out_arcs(1).len());
                            for (&a, &price) in g.out_arcs(1).iter().zip(&costs) {
                                let expected = if Some(a) == keep { m.turn(0, a) } else { INF };
                                assert_eq!(price.to_bits(), expected.to_bits(), "{model}: 0 -> {a}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn junction_turns_match_each_turn_to_the_bit() {
        use crate::test_support::Network;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut models: Vec<Params> = [
            "safer",
            "direct",
            "scofflaw",
            "explore",
            "walk-chill",
            "walk-direct",
            "walk-explore",
            "bike-blank",
            "walk-blank",
        ]
        .iter()
        .map(|m| Params::builtin(m, None).unwrap())
        .collect();
        for (m, ov) in [
            ("direct", r#"{"right":-1.0,"sharp_extra":-3.0}"#),
            ("walk-direct", r#"{"cross_busy":0.0,"cross_moderate":0.0}"#),
            ("safer", r#"{"through_busy":0.0,"through_busy_light":0.0,"bike_crossings":false}"#),
            ("bike-blank", r#"{"cross_stop_all_factor":0.5,"cross_stop_approach_factor":2.0}"#),
        ] {
            models.push(Params::builtin(m, Some(ov)).unwrap());
        }
        // A price of -0.0, or a stop's factor that can't keep +0.0, is busy.
        for p in [
            Params {
                cross_moderate: -0.0,
                ..Params::builtin("direct", None).unwrap()
            },
            Params {
                cross_stop_all_factor: f32::INFINITY,
                crossing_signal_radius: 25.0,
                ..Params::builtin("direct", None).unwrap()
            },
        ] {
            assert!(busy_turns(&p));
            models.push(p);
        }
        let busy: Vec<bool> = models.iter().map(busy_turns).collect();
        assert_eq!(
            busy,
            [true, false, false, true, true, true, true, true, true, false, false, true, true, true, true]
        );
        for _ in 0..300 {
            // A junction of 2 to 7 arms at random headings, levels and controls.
            let arms = 1 + rnd(6) as usize;
            let mut nodes = vec![[0, 0], [-1000, rnd(400) as i32 - 200]];
            nodes.extend((0..arms).map(|_| [rnd(2000) as i32 - 1000, rnd(2000) as i32 - 1000]));
            let mut n = Network::new(&nodes);
            for v in 1..nodes.len() as u32 {
                let s = if rnd(2) == 0 { n.edge(v, 0) } else { n.edge(0, v) };
                s.way.level = rnd(3) as u8;
                if rnd(5) == 0 {
                    s.way.flags |= graph::W_ROUNDABOUT;
                }
                if rnd(6) == 0 {
                    s.way.flags2 |= graph::W2_CROSSING_SIGNALS;
                }
                if rnd(6) == 0 {
                    s.way.flags3 |= graph::W3_LEFT_HAND;
                }
                if rnd(4) == 0 {
                    s.way.infra = kinds::INFRA_PROTECTED;
                }
            }
            n.flags[0] = [0, kinds::N_SIGNALS, kinds::N_STOP, kinds::N_CROSSING][rnd(4) as usize];
            let mut g = n.build();
            if rnd(3) == 0 {
                // Two arms split from one street (`street_context_id`).
                g.street_context = Box::leak(vec![[0, 0, 0], [1, 0, 0]].into_boxed_slice());
            }
            for p in &models {
                let m = Metric::lazy(&g, p.clone());
                for &de_in in g.out_arcs(0) {
                    let de_in = de_in ^ 1;
                    let mut costs = Vec::new();
                    m.turns_from(de_in, &mut costs);
                    for (&a, &price) in g.out_arcs(0).iter().zip(&costs) {
                        assert_eq!(price.to_bits(), m.turn(de_in, a).to_bits(), "{}: {de_in} -> {a}", p.rules);
                    }
                }
            }
        }
    }

    #[test]
    fn decided_tables_match_their_formulas_to_the_bit() {
        for grade in [0.9f32, 0.5, 0.0, 1.0, 1.5, -0.25, f32::NAN] {
            let p = Params {
                busy_grade: grade,
                ..Params::default()
            };
            let d = Decided::new(&p);
            for severity in (0..=20).map(|i| i as f32 * 0.25).chain([-0.0, 0.1, 100.0, f32::NAN]) {
                assert_eq!(
                    d.busy_grade(&p, severity).to_bits(),
                    grade.clamp(0.0, 1.0).powf(severity).to_bits(),
                    "{grade} {severity}"
                );
            }
        }
        for (hills, k) in [("avoid", 2.0f32), ("seek", 1.0), ("seek", 0.5)] {
            let p = Params {
                hills: hills.into(),
                hills_strength: k,
                ..Params::default()
            };
            let d = Decided::new(&p);
            let bases: &[f32] = if hills == "avoid" {
                &[0.4, 0.7, 1.3, 1.2]
            } else {
                &[2.5, 2.0, 1.5, 0.5, 1.8, 1.4, 0.7, 1.3]
            };
            for (f, b) in d.hill.iter().zip(bases) {
                assert_eq!(f.to_bits(), b.powf(k).to_bits());
            }
        }
        let p = Params {
            hills: "flat".into(),
            ..Params::default()
        };
        assert!(Decided::new(&p).modifiers && !Decided::new(&Params::default()).modifiers);
    }

    #[test]
    fn rough_names_answer_as_the_names_do() {
        let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
        n.edge(0, 1);
        let mut g = n.build();
        let names = ["", "gravel", "asphalt", "sand", "fine_gravel", "cobblestone", "paved"];
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for name in names {
            bytes.extend_from_slice(name.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        bytes.extend_from_slice(&[b'g', 0xff]);
        offsets.push(bytes.len() as u32);
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
        let rough = RoughNames::default();
        for _ in 0..2 {
            for id in 0..=names.len() as u32 {
                assert_eq!(rough.get(&g, id), kinds::is_rough(g.name(id)));
                assert_eq!(g.name_is_empty(id), g.name(id).is_empty());
            }
        }
    }

    #[test]
    fn experimental_negative_turn_prices_disable_dominance() {
        let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
        n.edge(0, 1);
        let g = n.build();
        for model in ["safer", "direct", "walk-chill", "bike-blank"] {
            assert!(Metric::lazy(&g, Params::builtin(model, None).unwrap()).nonnegative_turns());
        }
        for field in [
            "right",
            "left",
            "sharp_extra",
            "u_turn",
            "left_across_busy",
            "left_across_busy_light",
            "enter_busy",
            "cross_busy",
            "cross_busy_light",
            "cross_moderate",
            "through_busy",
            "through_busy_light",
            "cross_stop_all_factor",
            "cross_stop_approach_factor",
        ] {
            let change = serde_json::json!({field: -1.0}).to_string();
            let p = Params::builtin("safer", Some(&change)).unwrap();
            assert!(!Metric::lazy(&g, p).nonnegative_turns(), "{field}");
        }
        let mut p = Params::builtin("safer", None).unwrap();
        p.cross_busy = f32::NAN;
        assert!(!Metric::lazy(&g, p).nonnegative_turns());
        for bad in [
            Params {
                car_turn_extra: -1.0,
                ..Params::builtin("car", None).unwrap()
            },
            Params {
                car_bend_extra: -1.0,
                ..Params::builtin("car", None).unwrap()
            },
            Params {
                car_turn_extra: f32::INFINITY,
                ..Params::builtin("car", None).unwrap()
            },
            Params {
                car_bend_extra: f32::NAN,
                ..Params::builtin("car", None).unwrap()
            },
        ] {
            assert!(!Metric::lazy(&g, bad).nonnegative_turns());
        }
    }

    #[test]
    fn overlay_views_share_weights_and_restriction_copies_before_writing() {
        let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
        n.edge(0, 1);
        let g = n.build();
        let base = Metric::cached(&g, crate::test_support::plain());
        let mut view = base.with_overlay(Arc::new(Overlay::new(vec![(0, 120.0)])));
        assert!(Arc::ptr_eq(base.cache.as_ref().unwrap(), view.cache.as_ref().unwrap()));
        let retry = Metric::lazy(&g, base.p.clone()).with_overlay_from(&view);
        assert!(Arc::ptr_eq(view.overlay.as_ref().unwrap(), retry.overlay.as_ref().unwrap()));
        view.restrict(|_| false);
        assert!(!view.usable(0));
        assert!(base.usable(0));
        assert_eq!(retry.weight(0), base.weight(0) + 120.0);
    }

    #[test]
    fn turns_are_signed_right_positive() {
        assert_eq!(angle_delta(350.0, 10.0), 20.0);
        assert_eq!(angle_delta(10.0, 350.0), -20.0);
        assert_eq!(angle_delta(0.0, 90.0), 90.0);
        assert_eq!(angle_delta(90.0, 0.0), -90.0);
        assert_eq!(angle_delta(0.0, 180.0), 180.0);
    }

    /// The four names naming.md renamed still name the same models, so a
    /// deploy script or a note that says calm or alleycat keeps working.
    #[test]
    fn the_old_model_names_are_aliases() {
        for (old, new) in [
            ("calm", "safer"),
            ("alleycat", "scofflaw"),
            ("walk-local", "walk-chill"),
            ("car-no-motorways", "car-no-highways"),
        ] {
            assert_eq!(canonical_model(old), new);
            assert_eq!(canonical_model(new), new);
            let (a, b) = (Params::builtin(old, None).unwrap(), Params::builtin(new, None).unwrap());
            assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::to_value(&b).unwrap(), "{old}");
            let changed = r#"{"right": 3}"#;
            assert_eq!(Params::builtin(old, Some(changed)).unwrap().right, 3.0, "{old} with changes");
        }
        assert_eq!(canonical_model("direct"), "direct");
        assert!(Params::builtin("gh-calm", None).is_err());
        assert!(Params::builtin("calm-ish", None).is_err());
    }

    #[test]
    fn builtins_and_changes() {
        let calm = Params::builtin("safer", None).unwrap();
        assert!(calm.turns && calm.busy_factor < 1.0 && calm.footway_factor < 1.0);
        let plain = crate::test_support::plain();
        assert!(!plain.turns && plain.u_turn.is_infinite());
        let tuned = Params::builtin("safer", Some(r#"{"right": 3, "busy_factor": 0.5}"#)).unwrap();
        assert_eq!((tuned.right, tuned.busy_factor), (3.0, 0.5));
        assert!(Params::builtin("safer", Some(r#"{"no_such_knob": 1}"#)).is_err());
        let blank = Params::builtin("bike-blank", Some(r#"{"new_rider": true}"#)).unwrap();
        assert!(blank.new_rider && blank.u_turn.is_infinite(), "a model that never U-turns survives a change");
        assert!(Params::builtin("no-such-model", None).is_err());
    }

    #[test]
    fn requests_map_to_models() {
        let avoid = Params::for_request("bike", "calm", false, false, "avoid", false, false).unwrap();
        assert_eq!((avoid.rules.as_str(), avoid.hills.as_str(), avoid.hills_strength), ("safer", "avoid", 2.0));
        let seek = Params::for_request("bike", "wander", false, false, "seek", false, false).unwrap();
        assert_eq!((seek.rules.as_str(), seek.hills_strength), ("gh-fun", 1.0));
        let direct = Params::for_request("bike", "direct", true, true, "any", true, false).unwrap();
        assert!(
            !direct.new_rider && direct.cargo && !direct.step_free,
            "a new rider's setting only shapes Calm; step-free is for walks"
        );
        let walk = Params::for_request("foot", "calm", true, true, "avoid", true, false).unwrap();
        assert!(walk.foot && walk.rules == "local-walk" && walk.step_free && !walk.cargo && !walk.new_rider);
        assert_eq!(walk.hills_strength, 1.0, "walks avoid hills at strength 1");
        assert!(Params::for_request("car", "calm", false, false, "any", false, false).is_err());
        assert!(Params::for_request("bike", "scenic", false, false, "any", false, false).is_err());
    }

    #[test]
    fn explore_walks_mind_busy_streets_less_than_local() {
        for (profile, model, beside, vibrant) in [
            ("wander", "walk-explore", 0.5, 0.8),
            ("explore", "walk-explore", 0.5, 0.8),
            ("calm", "walk-chill", 0.2, 0.8),
            ("direct", "walk-direct", 1.0, 1.0),
        ] {
            let request = Params::for_request("foot", profile, false, false, "any", false, false).unwrap();
            let builtin = Params::builtin(model, None).unwrap();
            for p in [request, builtin] {
                assert!(p.foot);
                assert_eq!((p.beside_busy_factor, p.vibrant_busy_factor), (beside, vibrant), "{profile}");
            }
        }
        for profile in ["calm", "direct", "wander", "explore", "alleycat"] {
            let p = Params::for_request("bike", profile, false, false, "any", false, false).unwrap();
            assert!(!p.foot);
            assert_eq!((p.beside_busy_factor, p.vibrant_busy_factor), (1.0, 1.0), "{profile}");
        }
    }

    #[test]
    fn alleys_are_preferred_by_bike_in_calm_explore_and_alleycat() {
        let alleys = |mode, profile| Params::for_request(mode, profile, false, false, "any", false, true).unwrap();
        let (calm, explore) = (alleys("bike", "calm"), alleys("bike", "explore"));
        assert!(calm.prefer_alleys && calm.alley_factor == 3.3);
        assert!(explore.prefer_alleys && explore.alley_factor == 2.2);
        assert!(!alleys("bike", "direct").prefer_alleys, "Direct is unchanged");
        assert!(!alleys("foot", "calm").prefer_alleys, "walks ignore it");
        let alleycat = alleys("bike", "alleycat");
        assert!(!alleycat.prefer_alleys && alleycat.alleycat_alley == 3.0);
        assert_eq!(
            Params::for_request("bike", "alleycat", false, false, "any", false, false)
                .unwrap()
                .alleycat_alley,
            1.5
        );
        assert_eq!(modifier_factor_max(&calm), 3.3, "the bound is divided by the alley factor");
        let plain = Params::for_request("bike", "calm", false, false, "any", false, false).unwrap();
        assert_eq!(serde_json::to_value(profile_only(&calm)).unwrap(), serde_json::to_value(plain).unwrap());
    }

    #[test]
    fn sights_are_graded_by_score_in_explore_and_wander_only() {
        use crate::graph::{AREA_PARK, AREA_SIGHT_SHIFT, AREA_VIBRANT, grade_of_score};
        assert_eq!(
            [3.9, 4.0, 4.9, 5.0, 6.5, 9.9, 10.0, 12.0, f32::NAN].map(grade_of_score),
            [0, 1, 1, 2, 3, 6, 7, 7, 0]
        );
        let area = |score: f32| grade_of_score(score) << AREA_SIGHT_SHIFT;
        let explore = Params::for_request("bike", "wander", false, false, "any", false, false).unwrap();
        assert_eq!(sight_priority(area(10.0), explore.sight_factor), 3.0);
        assert!((sight_priority(area(4.0), explore.sight_factor) - (1.0 + 2.0 / 7.0)).abs() < 1e-6);
        assert_eq!(sight_priority(0, explore.sight_factor), 1.0);
        // Graded: a better sight is always worth more, and none less than none.
        let grades: Vec<f32> = (0..=7).map(|g| sight_priority(g << AREA_SIGHT_SHIFT, explore.sight_factor)).collect();
        assert!(grades.windows(2).all(|w| w[1] > w[0]), "{grades:?}");
        // The other flags don't read as a sight, nor a sight as them.
        assert_eq!(sight_priority(AREA_PARK | AREA_VIBRANT, explore.sight_factor), 1.0);
        let wander = Params::for_request("foot", "wander", false, false, "any", false, false).unwrap();
        assert_eq!(wander.sight_factor, 4.0);
        for (mode, profile) in [("bike", "calm"), ("bike", "direct"), ("bike", "alleycat"), ("foot", "calm"), ("foot", "direct")] {
            let p = Params::for_request(mode, profile, false, false, "any", false, false).unwrap();
            assert_eq!(p.sight_factor, 1.0, "{mode} {profile}");
            assert_eq!(sight_priority(area(10.0), p.sight_factor), 1.0);
        }
        // The search's bound allows for the cheapest stretch, past a sight.
        assert!(
            min_weight_per_m(&explore)
                < min_weight_per_m(&Params {
                    sight_factor: 1.0,
                    ..explore.clone()
                })
        );
    }

    #[test]
    fn stops_within_handles_huge_and_nonpositive_radii_and_lru_evicts_oldest() {
        let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
        n.flags[1] = kinds::N_STOP | kinds::N_STOP_ALL | kinds::N_SIGNALS;
        n.edge(0, 1).way.level = kinds::BUSY;
        let g = n.build();

        assert!(stops_within(&g, 0.0, true).is_empty());
        assert!(stops_within(&g, -1.0, false).is_empty());
        assert!(stops_within(&g, f32::NAN, true).is_empty());
        assert!(stops_within(&g, f32::INFINITY, true).is_empty());
        assert!(!stops_within(&g, 1e12, true).is_empty());
        assert!(!stops_within(&g, 1e12, false).is_empty());

        for r in 1..=8 {
            let _ = nearby_signals(&g, r as f32);
        }
        // Touch radius 1.0 so radius 2.0 becomes least recently used, then insert 9.0.
        let _ = nearby_signals(&g, 1.0);
        let _ = nearby_signals(&g, 9.0);
        let keys: Vec<u32> = g.custom_nearby_signals.lock().unwrap().iter().map(|e| e.0).collect();
        assert_eq!(keys.len(), MAX_CUSTOM_NEARBY);
        assert!(keys.contains(&1.0f32.to_bits()));
        assert!(!keys.contains(&2.0f32.to_bits()));
    }

    #[test]
    fn params_reject_negative_weights_caps_and_compute_on_guards_bad_outputs() {
        for bad in [
            r#"{"distance_influence": -1.0}"#,
            r#"{"detour_cap": -0.5}"#,
            r#"{"detour_extra_m": -1.0}"#,
            r#"{"long_leg_m": -10.0}"#,
            r#"{"long_leg_weight": 0.99}"#,
            r#"{"tile_leg_weight": 0.5}"#,
            r#"{"park_factor": -1.0}"#,
            r#"{"hills_strength": -0.1}"#,
            r#"{"class_dials": [-0.5, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]}"#,
        ] {
            assert!(Params::builtin("safer", Some(bad)).is_err(), "expected Err for {bad}");
        }

        // Valid zero-length stretch remains zero weight/seconds, while negative or zero-speed
        // corrupt inputs are clamped to (INF, INF) by compute_on.
        let mut n = crate::test_support::Network::new(&[[0, 0], [0, 0]]);
        n.edge(0, 1);
        let mut g = n.build();
        let m_zero = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
        assert_eq!(m_zero.weight_and_seconds(0), (0.0, 0.0));

        let set_len = |g: &mut Graph, len: &'static [f32]| {
            if let graph::GraphLayout::V4 { edge_len, .. } = &mut g.layout {
                *edge_len = len;
            }
        };
        set_len(&mut g, &[-10.0]);
        let m_neg = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
        assert_eq!(m_neg.weight_and_seconds(0), (INF, INF));

        set_len(&mut g, &[100.0]);
        let mut bad_way = g.way_of(0);
        bad_way.bike_speed_fwd = -5.0;
        g.set_v4_ways(Box::leak(vec![bad_way].into_boxed_slice()));
        let m_neg_speed = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
        assert_eq!(m_neg_speed.weight_and_seconds(0), (INF, INF));
    }

    #[test]
    fn max_finite_turn_bounds_every_finite_turn() {
        // 4-way crossroads mixing busy, moderate, and quiet roads, both lit and unlit.
        let mut n = crate::test_support::Network::new(&[[0, 0], [0, 1000], [1000, 0], [0, -1000], [-1000, 0]]);
        n.edge(0, 1).way.level = kinds::BUSY;
        n.edge(0, 3).way.level = kinds::BUSY;
        n.edge(0, 2).way.level = kinds::QUIET;
        n.edge(0, 4).way.level = kinds::MODERATE;
        let base = n.build();
        for flags in [0u32, u32::from(kinds::N_SIGNALS), u32::from(kinds::N_CROSSING)] {
            let mut g = base.clone();
            g.node_flags = Box::leak(vec![flags; g.n_nodes()].into_boxed_slice());
            for name in ["direct", "safer", "explore", "walk-direct", "walk-chill", "walk-explore"] {
                let m = Metric::lazy(&g, Params::builtin(name, None).unwrap());
                let bound = m.max_finite_turn();
                for de_in in 0..(g.n_edges() * 2) as u32 {
                    let v = g.head(de_in);
                    for &de_out in g.out_arcs(v) {
                        let t = m.turn(de_in, de_out);
                        if t.is_finite() {
                            assert!(t <= bound + 1e-4, "{name} turn {de_in}->{de_out} = {t} > max_finite_turn {bound}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn metric_reader_paged_seconds_matches_metric_with_overlay() {
        let mut n = crate::test_support::Network::new(&[[0, 0], [0, 1000], [1000, 1000]]);
        n.edge(0, 1);
        n.edge(1, 2);
        let g = n.build();
        let pool = crate::weight_cache::WeightPool::with_pages(4).unwrap();
        let base = Metric::lazy(&g, Params::builtin("safer", None).unwrap())
            .with_weight_pool(&pool)
            .with_overlay(Arc::new(Overlay::new(vec![(0, 1000.0), (1, 500.0)])));
        let mut reader = base.fast_reader();
        assert!(reader.is_paged());
        for de in 0..(g.n_edges() * 2) as u32 {
            assert_eq!(reader.weight(de).to_bits(), base.weight(de).to_bits());
            assert_eq!(reader.seconds(de).to_bits(), base.seconds(de).to_bits());
            assert_eq!(reader.weight_and_seconds(de).0.to_bits(), base.weight_and_seconds(de).0.to_bits());
            assert_eq!(reader.weight_and_seconds(de).1.to_bits(), base.weight_and_seconds(de).1.to_bits());
            assert_eq!(reader.usable(de), base.usable(de));
        }
    }

    #[test]
    fn params_same_serialized_matches_json_value_and_edge_cases() {
        let names = [
            "safer",
            "direct",
            "explore",
            "scofflaw",
            "bike-blank",
            "walk-chill",
            "walk-direct",
            "walk-explore",
            "walk-blank",
            "car",
            "car-no-highways",
            "car-fewer-turns",
            "car-blank",
        ];
        let models: Vec<Params> = names.iter().map(|n| Params::builtin(n, None).unwrap()).collect();
        for a in &models {
            for b in &models {
                let json_eq = serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap();
                assert_eq!(a.same_serialized(b), json_eq, "{} vs {}", a.rules, b.rules);
                let mut a_no_di = a.clone();
                let mut b_no_di = b.clone();
                a_no_di.distance_influence = 0.0;
                b_no_di.distance_influence = 0.0;
                let json_no_di_eq = serde_json::to_value(&a_no_di).unwrap() == serde_json::to_value(&b_no_di).unwrap();
                assert_eq!(a.same_except_distance_influence(b), json_no_di_eq);
            }
        }
        // Negative zero equals positive zero (matching JSON number semantics).
        let mut neg_zero = Params {
            right: -0.0,
            distance_influence: -0.0,
            ..Params::default()
        };
        neg_zero.class_dials[0] = -0.0;
        let mut pos_zero = Params {
            right: 0.0,
            distance_influence: 0.0,
            ..Params::default()
        };
        pos_zero.class_dials[0] = 0.0;
        assert!(neg_zero.same_serialized(&pos_zero));
        assert_eq!(serde_json::to_value(&neg_zero).unwrap(), serde_json::to_value(&pos_zero).unwrap());

        // `u_turn = INF` ("never allowed") equals `u_turn = INF`, not finite or NaN.
        let direct = Params::builtin("direct", None).unwrap();
        assert_eq!(direct.u_turn, INF);
        assert!(direct.same_serialized(&direct));
        let mut finite_u = direct.clone();
        finite_u.u_turn = 120.0;
        assert!(!direct.same_serialized(&finite_u));
        let mut nan_u = direct.clone();
        nan_u.u_turn = f32::NAN;
        assert!(!nan_u.same_serialized(&nan_u));
        assert!(!direct.same_serialized(&nan_u));
        let mut neg_inf_u = direct.clone();
        neg_inf_u.u_turn = f32::NEG_INFINITY;
        assert!(!neg_inf_u.same_serialized(&neg_inf_u));

        // `custom` is `#[serde(skip)]` so toggling it never changes serialized equality.
        let mut custom = direct.clone();
        custom.custom = true;
        assert!(direct.same_serialized(&custom));
        assert_eq!(serde_json::to_value(&direct).unwrap(), serde_json::to_value(&custom).unwrap());

        // Any non-finite value on a normal float field rejects equality (never matches NaN/Inf).
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let p = Params {
                right: bad,
                ..Params::default()
            };
            assert!(!p.same_serialized(&p), "non-finite right {bad} must compare false");
            let mut q = Params::default();
            q.class_dials[7] = bad;
            assert!(!q.same_serialized(&q), "non-finite class_dials {bad} must compare false");
            let mut r = Params::builtin("safer", None).unwrap();
            r.crossing_signal_radius = bad;
            assert_eq!(lowering(&r, &r, true), None);
        }

        // `same_except_distance_influence` ignores distance_influence only.
        let mut rung = Params::builtin("safer", None).unwrap();
        rung.distance_influence = 1600.0;
        assert!(Params::builtin("safer", None).unwrap().same_except_distance_influence(&rung));
        assert!(!Params::builtin("safer", None).unwrap().same_serialized(&rung));
        rung.park_factor = 1.5;
        assert!(!Params::builtin("safer", None).unwrap().same_except_distance_influence(&rung));

        // Mutating individual fields flips equality, matching JSON.
        let base = Params::builtin("safer", None).unwrap();
        let mut diff_dial = base.clone();
        diff_dial.class_dials[ALLEY] = 1.25;
        assert!(!base.same_serialized(&diff_dial));
        let mut diff_quiet = base.clone();
        diff_quiet.quiet_unmarked_crossings = !base.quiet_unmarked_crossings;
        assert!(!base.same_serialized(&diff_quiet));
        let mut diff_sidewalk = base.clone();
        diff_sidewalk.sidewalk_factor = 1.3;
        assert!(!base.same_serialized(&diff_sidewalk));
    }
}

#[cfg(feature = "lazy-profile")]
mod profile;
