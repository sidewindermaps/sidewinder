//! Cost model parameters, built-in profiles, parameter validation, and bounds.

use super::lowering::{car_priority_max, modifier_factor_max};
use crate::graph::{CH_VIBRANT, CHAR_CHANNELS, validate_channel_name};

pub const INF: f32 = f32::INFINITY;

/// Default ceiling on combined positive street-character boost.
pub const DEFAULT_CHAR_MAX_BOOST: f32 = 3.5;

/// Hard upper bound on effective positive street-character boost.
pub const MAX_CHAR_BOOST: f32 = 5.0;

/// Cyclic linear interpolation of local wall-clock time `(hour, minute)` across
/// the 4 activity period centers:
/// - `0`: morning (`08:30` = 510 min)
/// - `1`: day (`14:00` = 840 min)
/// - `2`: evening (`19:30` = 1170 min)
/// - `3`: late (`00:30` = 30 min / 1470 min)
///
/// Continuous across midnight; weights are nonnegative and sum to `1.0`.
pub fn tod_weights_for_local_time(hour: u8, minute: u8) -> [f32; 4] {
    let m = (u32::from(hour) % 24) * 60 + u32::from(minute.min(59));
    let mut w = [0.0f32; 4];
    if m < 30 {
        let t = (m + 1440 - 1170) as f32 / 300.0;
        w[2] = (1.0 - t).max(0.0);
        w[3] = t;
    } else if m < 510 {
        let t = (m - 30) as f32 / 480.0;
        w[3] = (1.0 - t).max(0.0);
        w[0] = t;
    } else if m < 840 {
        let t = (m - 510) as f32 / 330.0;
        w[0] = (1.0 - t).max(0.0);
        w[1] = t;
    } else if m < 1170 {
        let t = (m - 840) as f32 / 330.0;
        w[1] = (1.0 - t).max(0.0);
        w[2] = t;
    } else {
        let t = (m - 1170) as f32 / 300.0;
        w[2] = (1.0 - t).max(0.0);
        w[3] = t;
    }
    // Avoid -0.0 so bit-exact cache keys match JSON serialization.
    for v in &mut w {
        if *v == 0.0 {
            *v = 0.0;
        }
    }
    w
}

/// Quantizes local wall-clock `(hour, minute)` to the nearest 15-minute slot
/// and snaps period weights to exact `0.01` steps summing to `1.00`, keeping
/// custom metric cache keys compact (at most 96 buckets per day).
pub fn tod_weights_for_local_time_quantized(hour: u8, minute: u8) -> [f32; 4] {
    let total = (u32::from(hour) % 24) * 60 + u32::from(minute.min(59));
    let q = ((total + 7) / 15 * 15) % 1440;
    let raw = tod_weights_for_local_time((q / 60) as u8, (q % 60) as u8);
    // At most 2 adjacent entries are non-zero; round the larger first and assign remainder
    // to the other so the quantized weights sum to 1.00 cleanly.
    let mut non_zero = [None; 2];
    let mut count = 0usize;
    for (i, &v) in raw.iter().enumerate() {
        if v > 0.0 && count < 2 {
            non_zero[count] = Some(i);
            count += 1;
        }
    }
    let mut out = [0.0f32; 4];
    match count {
        1 => {
            out[non_zero[0].unwrap()] = 1.0;
        }
        2 => {
            let i0 = non_zero[0].unwrap();
            let i1 = non_zero[1].unwrap();
            let p0 = (raw[i0] * 100.0).round().clamp(0.0, 100.0);
            let p1 = (100.0 - p0).max(0.0);
            out[i0] = p0 / 100.0;
            out[i1] = p1 / 100.0;
        }
        _ => out[0] = 1.0,
    }
    out
}

/// Bump whenever a change alters any model's stretch weights or turn and
/// crossing costs. Hierarchy weight files depend on these and are stamped
/// with this version. Keep the fixture's fingerprint in sync.
/// 3: 0.13.0's ferries take their whole way's length (a new graph's weights
/// differ from what an older binary would compute on it).
/// 4: Calm rides a protected lane apart from the road's traffic
/// (`protected_as_cycleway`); an older binary must not read a newer graph's
/// regional hierarchy bounds as its own.
/// 5: restore a held track's priority in scofflaw too; version 4 scofflaw
/// tables can overestimate those newly cheaper directions.
/// 6: entering a median link adds a busy crossing; costs only rise, so
/// version 5 hierarchy bounds still bound the same graphs and models.
/// 7: busy junctions and Calm tuning only raise costs.
/// 8: chipseal rides at paved speed, cheaper on graphs built since, whose
/// hierarchy bounds are worked out anew; on older graphs only pushing
/// against a one-way without foot access changes, and it only raises costs.
/// 9: side-qualified sidewalks change rebuilt graphs; crossing-way signals
/// lower walking crossing costs on existing graphs. Older continental sets
/// still bound; older affected walking estimates do not.
/// 10: a one-way's lanes count per direction in its traffic level, on
/// graphs built since; older graphs' stored levels and weights are unchanged.
/// Also 10: graded busy riding only raises unprotected busy stretch costs;
/// version 9 hierarchy bounds still bound the same graphs.
/// 11: crossing-way signals lower bike turns and Chill/Explore walking
/// approach weights on existing graphs. Filter affected old tables.
/// Also 11: short-arc signal/stop distances can lower turn costs across the
/// date line on existing graphs. Continental stretch-only sets still bound;
/// older turn-aware estimates on seam-spanning graphs must be recalculated.
/// Rebuilt graphs also store corrected bearings and elevation/area samples.
/// Not bumped for 1.4.1's sidewalks: Chill's and Explore's lower weights sit
/// behind new fields (`sidewalk_factor`, `quiet_unmarked_crossings`) left out
/// of every other model's JSON, so no stored set, tile or weights file is
/// read as theirs, and every other model's keys stay as they were.
/// Not bumped for 3.5.0's street-character routing (`SWCHAR01`): `explore`
/// and `walk-explore` move their own profile key hashes (`char_factors`), and
/// every character-dependent profile (`depends_on_character()`) stamps
/// `char_hash` into its `.w`/`.tt` metadata, so existing v11 sidecars for
/// non-character profiles (`safer`, `direct`, `car`, `walk-direct`, `scofflaw`)
/// remain valid and load without rebuild.
pub const WEIGHTS_VERSION: u32 = 11;

/// Deprecated legacy parameter aliases accepted by `--params`: `(legacy, canonical)`.
/// Deprecated in 3.5.0; slated for removal in 4.0.0.
pub const PARAM_ALIASES: [(&str, &str); 3] = [
    ("lively_factor", "vibrant_factor"),
    ("lively_busy_factor", "vibrant_busy_factor"),
    ("places_lively", "places_vibrant"),
];

/// Entries in `Params::class_dials`: one a road class, and the alley's.
pub const CLASS_DIALS: usize = 21;
/// The alley's entry in `Params::class_dials` (a service road with `service=alley`).
pub const ALLEY: usize = 20;

/// What Chill and Explore multiply a sidewalk's priority by: enough to
/// break a tie with walking in the street beside it, and a sidewalk that
/// goes a few metres further round a corner, without sending a walk
/// blocks out of its way for one.
pub const SIDEWALK_FACTOR: f32 = 1.1;

/// A model: everything that decides what a route costs. The built-in profiles are
/// models; any field can be changed per run (`--params`) to try one thing at a
/// time.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Params {
    /// Street preferences on top of the bike profile: "safer", "gh-direct",
    /// "gh-fun", or "plain" / "none".
    pub rules: String,
    /// Car styles: preference costs on top of the fastest drive, never
    /// below it, so the fastest's hierarchy bounds still bound them. None of them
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
    /// The scofflaw profile raises its own alley factor instead.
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
    /// share of the unlit price, at an all-way stop within the signal radius,
    /// and where a stop sign on the busy street's approach stops its
    /// traffic one way. 1, the default, is off.
    pub cross_stop_all_factor: f32,
    pub cross_stop_approach_factor: f32,
    /// On a leg at least long_leg_m long in a straight line, the search's bound
    /// times long_leg_weight (weighted A*): with reopening, the route costs at most that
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
    /// `WayInfo::infra_for`) rides beside the road, not in its traffic.
    /// It's priced as a cycleway, without the road's busy, moderate or
    /// class penalties; joining it isn't joining the traffic; and crossing a
    /// busy street from it is priced as from a path. Turning across the
    /// road's own traffic still is.
    pub protected_as_cycleway: bool,
    /// Multiplier on footways, sidewalks and paths not marked for bikes
    /// (riding them means pushing, or riding where people walk).
    pub footway_factor: f32,
    /// By bike: multipliers on stretches in parks and on vibrant blocks (the
    /// graph's areas, `sidewinder areas`): what makes Explore interesting.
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
    /// make them (`graph::AREA_VIBRANT_EXPLORE`, where the graph's areas have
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
    /// By bike: multiplier on the priority of unprotected four-or-more-lane
    /// tertiary roads (`lanes >= 4`, neither protected nor car-free). 1 is off
    /// and omitted from serialized JSON so other models' stored hierarchy keys
    /// stay unchanged.
    #[serde(default = "default_one", skip_serializing_if = "is_one")]
    pub wide_tertiary_factor: f32,
    /// On foot: a multiplier on a sidewalk's priority (a way tagged
    /// `footway=sidewalk`, not its crossings), so a walk takes a sidewalk
    /// mapped beside a street rather than the street's roadway.
    pub sidewalk_factor: f32,
    /// On foot, under the walking rules ("local-walk", "explore-walk"): a
    /// crosswalk tagged unmarked over a quiet street keeps its priority, as an
    /// unmarked crossing node there already does, rather than the rules' 0.4.
    pub quiet_unmarked_crossings: bool,
    /// Priority multipliers for the 6 built-in street-character channels
    /// (`[vibrant, indie, nightlife, food, culture, waterfront]`). Omitted from
    /// serialized JSON when all entries are `1.0` so non-character profile
    /// hashes remain unchanged.
    #[serde(default = "default_char_factors", skip_serializing_if = "is_all_one_char")]
    pub char_factors: [f32; CHAR_CHANNELS],
    /// Ceiling on combined positive street-character boost (default `3.5`).
    /// Omitted from serialized JSON when equal to `DEFAULT_CHAR_MAX_BOOST`.
    #[serde(default = "default_char_max_boost", skip_serializing_if = "is_default_char_max_boost")]
    pub char_max_boost: f32,
    /// Custom `.char` channel priority multipliers, sorted by channel name.
    /// Omitted from serialized JSON when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_char: Vec<(String, f32)>,
    /// Optional time-of-day activity period weights `[morning, day, evening, late]`
    /// summing to `~1.0` for modulating urban street-character channels when the
    /// graph carries `tod_periods`. Omitted from serialized JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub char_tod_weights: Option<[f32; 4]>,
    /// A custom profile (v2's preferences, or blank), not a built-in: the
    /// server keeps its metric in a bounded cache rather than for good.
    /// Never in the model's JSON, so never in a key.
    #[serde(skip)]
    pub custom: bool,
}

fn default_one() -> f32 {
    1.0
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

fn default_char_factors() -> [f32; CHAR_CHANNELS] {
    [1.0; CHAR_CHANNELS]
}

fn is_all_one_char(v: &[f32; CHAR_CHANNELS]) -> bool {
    v.iter().all(|&x| x == 1.0)
}

fn default_char_max_boost() -> f32 {
    DEFAULT_CHAR_MAX_BOOST
}

fn is_default_char_max_boost(v: &f32) -> bool {
    *v == DEFAULT_CHAR_MAX_BOOST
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
            wide_tertiary_factor: 1.0,
            sidewalk_factor: 1.0,
            quiet_unmarked_crossings: false,
            char_factors: [1.0; CHAR_CHANNELS],
            char_max_boost: DEFAULT_CHAR_MAX_BOOST,
            custom_char: Vec::new(),
            char_tod_weights: None,
            custom: false,
        }
    }
}

/// A built-in model's canonical name: historical aliases (calm, alleycat,
/// walk-local, car-no-motorways) are still accepted wherever a model is named
/// (`Params::builtin`, `hierarchy --customize`), so existing scripts and configs
/// continue to work. Any other name comes back as given.
pub fn canonical_model(name: &str) -> &str {
    match name {
        "calm" => "safer",
        "alleycat" => "scofflaw",
        "walk-local" => "walk-chill",
        "car-no-motorways" => "car-no-highways",
        other => other,
    }
}

/// A walking model with a fixed cost for crossing a busy street without a
/// light, a third of it for a moderate one, and no other turn costs. It walks
/// one side of a moderate or busy street and pays where it crosses, and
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

/// Finite `f32` equality matching JSON number semantics (`-0.0 == 0.0`);
/// any non-finite value compares unequal.
#[inline]
pub(super) fn finite_f32_eq(a: f32, b: f32) -> bool {
    a.is_finite() && b.is_finite() && a == b
}

/// `u_turn` equality: finite values match as JSON numbers (`-0.0 == 0.0`),
/// and `+inf` ("never allowed", serialized as JSON `null`) matches `+inf`.
#[inline]
fn u_turn_eq(a: f32, b: f32) -> bool {
    (a == INF && b == INF) || finite_f32_eq(a, b)
}

impl Params {
    /// Whether this is the car model (`builtin("car")`).
    #[inline]
    pub fn is_car(&self) -> bool {
        self.rules == "car"
    }

    /// Whether any street-character channel multiplier (built-in or custom) is non-neutral.
    #[inline]
    pub fn uses_character(&self) -> bool {
        self.char_factors.iter().any(|&f| f != 1.0) || !self.custom_char.is_empty()
    }

    /// Whether any urban (non-waterfront) street-character channel multiplier is
    /// non-neutral, so `char_tod_weights` would actually alter edge weights.
    /// Non-character profiles (`safer`, `direct`, `car`, `walk-direct`,
    /// `scofflaw`) and pure `waterfront` profiles return `false`.
    #[inline]
    pub fn uses_urban_character(&self) -> bool {
        !self.is_car()
            && ((self.effective_vibrant_factor() - 1.0).abs() > 1e-6
                || self
                    .char_factors
                    .iter()
                    .enumerate()
                    .skip(1)
                    .any(|(b, &f)| b != crate::graph::CH_WATERFRONT && (f - 1.0).abs() > 1e-6)
                || self.custom_char.iter().any(|(_, f)| (*f - 1.0).abs() > 1e-6))
    }

    /// Whether this model's weights depend on a graph's `.char` sidecar
    /// (for conditional hierarchy/turn-table `char_hash` stamping).
    /// Non-character profiles (`safer`, `direct`, `car`, `walk-direct`,
    /// `scofflaw`, `bike-blank`, `walk-blank`) return `false`.
    #[inline]
    pub fn depends_on_character(&self) -> bool {
        !self.is_car()
            && (self.uses_character()
                || self.vibrant_factor != 1.0
                || (self.foot && self.beside_busy_factor != self.vibrant_busy_factor)
                || self.char_tod_weights.is_some())
    }

    /// Combined multiplier for the `vibrant` channel (`vibrant_factor * char_factors[CH_VIBRANT]`)
    /// so `vibrant_factor` and `char_factors[CH_VIBRANT]` never double-count.
    #[inline]
    pub fn effective_vibrant_factor(&self) -> f32 {
        self.vibrant_factor * self.char_factors[CH_VIBRANT]
    }

    /// Iterates over all effective character multipliers: `[effective_vibrant, indie,
    /// nightlife, food, culture, waterfront, custom...]`.
    #[inline]
    pub(crate) fn all_char_factors(&self) -> impl Iterator<Item = f32> + '_ {
        std::iter::once(self.effective_vibrant_factor())
            .chain(self.char_factors[1..].iter().copied())
            .chain(self.custom_char.iter().map(|(_, f)| *f))
    }

    /// Effective ceiling on combined positive character boost: `1.0` when no
    /// channel factor exceeds `1.0`, otherwise
    /// `char_max_boost.max(max_single_positive_factor).min(5.0)`.
    #[inline]
    pub fn char_effective_cap(&self) -> f32 {
        let max_pos = self.all_char_factors().filter(|&f| f.is_finite() && f > 1.0).fold(1.0f32, f32::max);
        if max_pos <= 1.0 {
            return 1.0;
        }
        let base_cap = if self.char_max_boost.is_finite() {
            self.char_max_boost.max(1.0)
        } else {
            DEFAULT_CHAR_MAX_BOOST
        };
        base_cap.max(max_pos).min(MAX_CHAR_BOOST)
    }

    /// Tight certified upper bound on `char_priority(e)` over any edge `e`
    /// (both with `.char` loaded and on `.areas`-only fallback): `1.0` when no
    /// positive factor exceeds `1.0`, otherwise `exp(B_max).min(char_effective_cap()) <= 5.0`.
    pub fn char_max(&self) -> f32 {
        let mut pos_count = 0usize;
        let mut max_pos = 1.0f32;
        let mut max_ln = 0.0f64;
        let mut sum_ln = 0.0f64;
        for f in self.all_char_factors() {
            if f.is_finite() && f > 1.0 {
                pos_count += 1;
                if f > max_pos {
                    max_pos = f;
                }
                let l = f64::from(f).ln();
                if l > max_ln {
                    max_ln = l;
                }
                sum_ln += l;
            }
        }
        if pos_count == 0 {
            return 1.0;
        }
        let cap = self.char_effective_cap();
        if pos_count == 1 {
            return max_pos.min(cap);
        }
        let b_max = max_ln + 0.35 * (sum_ln - max_ln);
        let cap64 = f64::from(cap);
        let raw = b_max.exp();
        if raw >= cap64 { cap } else { (raw * (1.0 + 1e-6)).min(cap64) as f32 }
    }

    /// Tight certified lower bound on `char_priority(e)` over any edge `e`:
    /// product of all active character factors `< 1.0` (`1.0` when none).
    pub fn char_min(&self) -> f32 {
        let mut neg_count = 0usize;
        let mut single = 1.0f32;
        let mut prod = 1.0f64;
        for f in self.all_char_factors() {
            if f.is_finite() && f < 1.0 {
                if f <= 0.0 {
                    return 0.0;
                }
                neg_count += 1;
                single = f;
                prod *= f64::from(f);
            }
        }
        match neg_count {
            0 => 1.0,
            1 => single,
            _ => (prod * (1.0 - 1e-6)) as f32,
        }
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
        // Alleys are a bike's; Direct has no alley factor, and scofflaw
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
                // Keep newly busy one-ways at 0.4, then grade busier riding.
                busy_grade: 0.9,
                moderate_factor: 0.75,
                // Multi-lane (4+) unprotected tertiaries: drops effective
                // tertiary priority from 1.3 to ~0.70, avoiding 4-lane downtown
                // arterials tagged tertiary at 25 mph without disturbing 2-lane
                // neighbourhood connectors.
                wide_tertiary_factor: 0.54,
                // A track beside a busy road isn't riding in its traffic.
                protected_as_cycleway: true,
                footway_factor: 0.7,
                // Calm: a service road 0.35, a residential street 0.95.
                alley_factor: 3.3,
                // Long-leg heuristic inflation for faster large-region search.
                long_leg_weight: 1.2,
                // Tighter regional estimate inflation with turn-clipped potentials.
                tile_leg_weight: 1.01,
                // At most twice Direct's distance on a leg.
                detour_cap: 2.0,
                // Twice Direct is fine across town, not for a day's ride: no
                // leg runs more than 25 km past Direct.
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
                long_leg_weight: 1.05,
                ..Params::default()
            },
            // Saved ride legs: 262 near answers; a stronger footway preference
            // adds two answers but sends more rides off their intended line.
            // Alleys don't draw the route: Direct prices a service road at 0.5
            // and a residential street at 0.85, so 1.7 would make an alley cost
            // like a street, and 1.5 leaves it a little dearer, so a tie never
            // picks a longer line than Direct's.
            "scofflaw" => Params {
                alleycat: true,
                alleycat_wrong_way: 0.9,
                alleycat_footway: 0.9,
                alleycat_alley: 1.5,
                alleycat_private: 0.4,
                alleycat_pedestrian: 1.0,
                long_leg_weight: 1.0,
                ..Params::builtin("direct", None)?
            },
            // Explore: drawn to parks (x2), sights (x3), and graded street character
            // (vibrant x1.5, culture x1.25, waterfront x1.6), while pricing turns and
            // unlit crossings of busy traffic.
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
                vibrant_factor: 1.0,
                char_factors: [1.5, 1.0, 1.0, 1.0, 1.25, 1.6],
                char_max_boost: DEFAULT_CHAR_MAX_BOOST,
                // Past sights worth a detour: x3 for a detourScore of 10, x1.3 for a 4.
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
            // moderate one (`Metric::walk_crossing`); no other turn costs.
            // A busy street on a vibrant block costs a little too (×0.8).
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
                park_factor: 2.0,
                vibrant_factor: 1.0,
                char_factors: [1.6, 1.0, 1.0, 1.0, 1.35, 1.7],
                char_max_boost: DEFAULT_CHAR_MAX_BOOST,
                // Past sights: x4 for a detourScore of 10, x1.4 for a 4.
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
            // detour and turn prices, half Safer's crossing prices (each within
            // a 0.2-5 preference of every built-in's), Safer's lit and
            // stop-sign readings of a crossing and its detour cap, and
            // protected lanes ridden as the cycleways they are. What custom
            // profiles start from.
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
            // The fastest drive on empty roads: a stretch's time at its stored
            // car speed, and the turn delays, waits and bans of
            // `Metric::car_turn`. Its rules match no rider model's, so no
            // rider's hierarchy bounds are ever picked for it.
            "car" => Params {
                rules: "car".into(),
                distance_influence: 0.0,
                turns: true,
                u_turn: 20.0,
                ..Params::default()
            },
            // A motorway or its ramp costs three times its driving time: one
            // stays on a drive only where the way round takes three times as
            // long, or there's none. Searched exactly, under the fastest's
            // hierarchy bounds, which bound it loosely.
            "car-no-highways" => Params {
                car_motorway_extra: 2.0,
                ..Params::builtin("car", None)?
            },
            // A real turn costs 5.5 s a kilometre of the leg as the crow
            // flies, up to 5 minutes (from 55 km): about 3% of a 5 km drive,
            // 10% of a 60 km one, whose turns are mostly at its ends.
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
            if v.get(k).is_none()
                && !matches!(
                    k,
                    "car_toll_priority"
                        | "car_ferry_priority"
                        | "wide_tertiary_factor"
                        | "char_factors"
                        | "char_max_boost"
                        | "custom_char"
                        | "char_tod_weights"
                )
            {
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
        let mut scalars: [(&str, &mut f32); 49] = [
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
            ("wide_tertiary_factor", &mut self.wide_tertiary_factor),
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
        anyhow::ensure!(
            self.new_rider_secondary.is_finite() && (0.0..=1.0).contains(&self.new_rider_secondary),
            "new_rider_secondary must be finite and in [0, 1]"
        );
        for (name, val) in [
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
            ("wide_tertiary_factor", self.wide_tertiary_factor),
        ] {
            anyhow::ensure!(val >= 0.0, "{name} must be finite and nonnegative");
        }
        for (i, d) in self.class_dials.iter().enumerate() {
            anyhow::ensure!(*d >= 0.0, "class_dials[{i}] must be finite and nonnegative");
        }
        anyhow::ensure!(
            self.char_max_boost.is_finite() && (1.0..=MAX_CHAR_BOOST).contains(&self.char_max_boost),
            "char_max_boost must be finite and in 1..={MAX_CHAR_BOOST}"
        );
        for (i, f) in self.char_factors.iter().enumerate() {
            anyhow::ensure!(f.is_finite() && *f > 0.0, "char_factors[{i}] must be finite and more than 0");
        }
        anyhow::ensure!(self.effective_vibrant_factor().is_finite(), "vibrant_factor * char_factors[0] must be finite");
        self.custom_char.sort_by(|a, b| a.0.cmp(&b.0));
        for w in self.custom_char.windows(2) {
            anyhow::ensure!(w[0].0 != w[1].0, "duplicate custom_char channel {:?}", w[0].0);
        }
        for (name, val) in &self.custom_char {
            anyhow::ensure!(
                crate::graph::builtin_channel_index(name).is_none(),
                "custom_char cannot contain built-in channel {name:?}; use char_factors instead"
            );
            validate_channel_name(name)?;
            anyhow::ensure!(val.is_finite() && *val > 0.0, "custom_char[{name:?}] must be finite and more than 0");
        }
        if let Some(tw) = self.char_tod_weights.as_mut() {
            let mut sum = 0.0f64;
            for (i, w) in tw.iter_mut().enumerate() {
                if *w == 0.0 {
                    *w = 0.0;
                }
                anyhow::ensure!(w.is_finite() && (0.0..=1.0).contains(w), "char_tod_weights[{i}] must be finite and in [0, 1]");
                sum += f64::from(*w);
            }
            anyhow::ensure!((sum - 1.0).abs() <= 0.02, "char_tod_weights must sum to ~1.0 (got {sum})");
        }
        Ok(())
    }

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
            wide_tertiary_factor,
            sidewalk_factor,
            quiet_unmarked_crossings,
            char_factors,
            char_max_boost,
            custom_char,
            char_tod_weights,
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
            wide_tertiary_factor: o_wide_tertiary_factor,
            sidewalk_factor: o_sidewalk_factor,
            quiet_unmarked_crossings: o_quiet_unmarked_crossings,
            char_factors: o_char_factors,
            char_max_boost: o_char_max_boost,
            custom_char: o_custom_char,
            char_tod_weights: o_char_tod_weights,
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
            && finite_f32_eq(*wide_tertiary_factor, *o_wide_tertiary_factor)
            && finite_f32_eq(*sidewalk_factor, *o_sidewalk_factor)
            && quiet_unmarked_crossings == o_quiet_unmarked_crossings
            && char_factors.iter().zip(o_char_factors).all(|(&a, &b)| finite_f32_eq(a, b))
            && finite_f32_eq(*char_max_boost, *o_char_max_boost)
            && custom_char.len() == o_custom_char.len()
            && custom_char
                .iter()
                .zip(o_custom_char)
                .all(|((ka, va), (kb, vb))| ka == kb && finite_f32_eq(*va, *vb))
            && match (char_tod_weights, o_char_tod_weights) {
                (None, None) => true,
                (Some(a), Some(b)) => a.iter().zip(b).all(|(&x, &y)| finite_f32_eq(x, y)),
                _ => false,
            }
    }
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
pub(super) fn min_weight_per_m(p: &Params) -> f32 {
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
        // UNCHANGED foot priority and no street-class bonus,
        // but OSM relations can put them on a walking route. Area and rider
        // factors still apply to both kinds of travel.
        let ferry_bonus = match p.rules.as_str() {
            "local-walk" => 1.3,
            "explore-walk" => 1.6,
            _ => 1.0,
        };
        let fastest = (5.0_f32 * 1.05 / 3.6 * 1.2 * rules_max).max(15.0 / 3.6 * ferry_bonus);
        let areas = p.park_factor.max(1.0)
            * p.char_max()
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
        * p.char_max()
        * p.sight_factor.max(1.0)
        * class_dial_max(p)
        * p.fast_road_factor.max(1.0)
        * p.wide_tertiary_factor.max(1.0)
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

#[cfg(test)]
mod validation_tests {
    use super::Params;

    #[test]
    fn new_rider_secondary_must_be_in_unit_interval() {
        for ok in [0.0f32, 0.1, 1.0] {
            let mut p = Params::builtin("safer", None).unwrap();
            p.new_rider_secondary = ok;
            assert!(p.normalize_and_validate().is_ok(), "expected {ok} to be valid");
        }
        for bad in [-0.1f32, 1.01, 2.0, f32::NAN, f32::INFINITY] {
            let mut p = Params::builtin("safer", None).unwrap();
            p.new_rider_secondary = bad;
            assert!(p.normalize_and_validate().is_err(), "expected {bad} to be rejected");
        }
    }
}
