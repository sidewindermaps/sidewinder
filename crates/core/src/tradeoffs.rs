//! Budget-constrained and approximate Pareto trade-off routing primitives.
//!
//! Finding an exact multi-criteria shortest path (RCSP) is NP-hard in general.
//! Instead, Sidewinder computes a fast, principled **approximate Pareto
//! frontier** by sweeping a curated ladder of parameterized cost profiles from
//! the fastest baseline (`alpha = 0.0`) toward strong objective preference
//! (`alpha = 1.0`), optionally bisecting around a duration budget ceiling,
//! measuring every candidate's real physical duration and exact physical
//! objective on the unpacked route, and pruning dominated or duplicate routes
//! so the returned frontier is strictly monotone in both duration and measured
//! objective.

use crate::cost::Params;
use crate::graph;
use crate::kinds::{self, RoadClass};
use crate::preferences::{Mode, Modifiers};
use crate::route::Route;
use crate::search::sides::{ABSENT, ATTACHED, LEFT, MapFacts, RIGHT, Source, UNSIDED};
use crate::summary::{RouteSummary, SummaryLeg, round4, tenth, traffic_level_of};
use serde::{Deserialize, Serialize};

/// Curated default interpolation ladder (`alpha in (0, 1]`) swept after the
/// baseline (`alpha = 0.0`).
pub const LADDER_ALPHAS: [f64; 6] = [0.15, 0.30, 0.50, 0.70, 0.85, 1.00];

/// Minimum improvement in raw objective quantity required to treat a slower
/// route as strictly better (filters floating-point noise).
pub const OBJECTIVE_EPS: f64 = 1e-3;

/// Supported trade-off optimization objectives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Objective {
    Comfort,
    Scenic,
    Flat,
    NoHighways,
    FewerTurns,
}

impl Objective {
    /// Wire name (`"comfort"`, `"scenic"`, `"flat"`, `"no-highways"`, `"fewer-turns"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Objective::Comfort => "comfort",
            Objective::Scenic => "scenic",
            Objective::Flat => "flat",
            Objective::NoHighways => "no-highways",
            Objective::FewerTurns => "fewer-turns",
        }
    }

    /// Default optimization objective for a mode when omitted (e.g. `budget` on `/v1/route`).
    pub fn default_for_mode(mode: Mode) -> Self {
        match mode {
            Mode::Bike | Mode::Walk => Objective::Comfort,
            Mode::Car => Objective::NoHighways,
        }
    }

    /// Default baseline profile id for a mode (`"direct"` for bike/walk, `"fastest"` for car).
    pub fn default_baseline_profile(mode: Mode) -> &'static str {
        match mode {
            Mode::Bike | Mode::Walk => "direct",
            Mode::Car => "fastest",
        }
    }

    /// Supported objectives for `mode`.
    pub fn allowed_for_mode(mode: Mode) -> &'static [Objective] {
        match mode {
            Mode::Bike | Mode::Walk => &[Objective::Comfort, Objective::Scenic, Objective::Flat],
            Mode::Car => &[Objective::NoHighways, Objective::FewerTurns, Objective::Flat],
        }
    }

    /// Validates that `self` is supported for `mode`.
    pub fn validate_for_mode(self, mode: Mode) -> Result<(), String> {
        if Self::allowed_for_mode(mode).contains(&self) {
            return Ok(());
        }
        let list: Vec<&str> = Self::allowed_for_mode(mode).iter().map(|o| o.as_str()).collect();
        Err(format!(
            "optimize \"{}\" isn't supported for {} (use {}).",
            self.as_str(),
            mode.as_str(),
            list.join(", ")
        ))
    }

    /// Whether this objective minimizes a non-negative physical penalty (true)
    /// rather than maximizing a bounded share (false, e.g. `Scenic`).
    pub fn is_penalty(self) -> bool {
        !matches!(self, Objective::Scenic)
    }
}

/// Baseline reference scale held constant across all candidates of one request
/// so `objective_score` is a strictly monotone bijection of the measured raw
/// objective without ever rewarding pointless detours.
#[derive(Clone, Copy, Debug)]
pub struct ObjectiveScale {
    pub base_distance_m: f64,
    pub base_ascent_m: f64,
    pub base_turns: u32,
}

impl ObjectiveScale {
    pub fn from_summary(summary: &RouteSummary) -> Self {
        Self {
            base_distance_m: summary.distance,
            base_ascent_m: summary.ascent,
            base_turns: summary.turns,
        }
    }
}

/// Measured objective-specific physical route facts returned beside each option.
/// Field names follow ASCII camelCase order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectiveMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ascent_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_road_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highway_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_sidewalk_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moderate_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motorway_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub painted_busy_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub park_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenic_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signalized_busy_crossings: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steep_climb_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trunk_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unprotected_busy_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsignalized_busy_crossings: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsignalized_moderate_crossings: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibrant_meters: Option<f64>,
}

/// Exact objective evaluation of a route candidate.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectiveEval {
    /// Higher-is-better raw objective quantity used for strict dominance tests:
    /// `-penalty` for penalty-minimization objectives, `scenic_share` for `Scenic`.
    pub raw_value: f64,
    /// Human-friendly normalized score in `0.0..=100.0` (higher is strictly better),
    /// rounded to 0.01 precision.
    pub score: f64,
    /// True when no route can improve the objective further (e.g. zero penalty).
    pub optimal: bool,
    /// Objective-specific physical metrics for display and verification.
    pub metrics: ObjectiveMetrics,
}

#[inline]
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0
}

#[inline]
fn score_from_penalty(penalty: f64, scale: f64) -> f64 {
    let p = penalty.max(0.0);
    let s = scale.max(1.0);
    round2((100.0 / (1.0 + p / s)).clamp(0.0, 100.0))
}

#[inline]
fn lerp(a: f64, b: f64, t: f64) -> f32 {
    (a + (b - a) * t) as f32
}

#[inline]
fn log_lerp(a: f64, b: f64, t: f64) -> f32 {
    (a * (b / a).powf(t)) as f32
}

/// Evaluates the exact physical objective of an unpacked multi-leg route
/// against its `RouteSummary` and fixed trip `ObjectiveScale`.
pub fn evaluate_objective(mode: Mode, objective: Objective, legs: &[SummaryLeg<'_>], summary: &RouteSummary, scale: ObjectiveScale) -> ObjectiveEval {
    match (mode, objective) {
        (Mode::Bike, Objective::Comfort) => {
            let mut painted_busy_m = 0.0f64;
            let mut fast_road_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    let w = g.way_of(piece.de);
                    let inf = w.infra_for(piece.de & 1 == 1);
                    if w.level == kinds::BUSY && inf == kinds::INFRA_PAINT {
                        painted_busy_m += len;
                    }
                    let protected = inf == kinds::INFRA_PROTECTED || inf == kinds::INFRA_PATH || w.rc() == RoadClass::Cycleway;
                    if !protected {
                        let fast_speed = w.maxspeed(piece.de & 1 == 1).is_some_and(|s| (64.0..150.0).contains(&s));
                        if fast_speed || w.lanes >= 4 {
                            fast_road_m += len;
                        }
                    }
                }
            }
            let unprotected_busy_m = summary.infra.unprotected_busy.meters;
            let moderate_m = summary.traffic.moderate.meters;
            let unsig_busy = summary.crossings.busy_unsignalized;
            let unsig_mod = summary.crossings.moderate_unsignalized;
            let sig_busy = summary.crossings.busy_signalized;
            let penalty = unprotected_busy_m
                + 0.35 * painted_busy_m
                + 0.25 * moderate_m
                + 0.50 * fast_road_m
                + 120.0 * f64::from(unsig_busy)
                + 25.0 * f64::from(unsig_mod)
                + 15.0 * f64::from(sig_busy);
            let score = score_from_penalty(penalty, scale.base_distance_m.max(500.0));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    unprotected_busy_meters: Some(tenth(unprotected_busy_m)),
                    painted_busy_meters: Some(tenth(painted_busy_m)),
                    moderate_meters: Some(tenth(moderate_m)),
                    fast_road_meters: Some(tenth(fast_road_m)),
                    unsignalized_busy_crossings: Some(unsig_busy),
                    unsignalized_moderate_crossings: Some(unsig_mod),
                    signalized_busy_crossings: Some(sig_busy),
                    penalty: Some(tenth(penalty)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Walk, Objective::Comfort) => {
            let mut missing_sidewalk_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                let side_fact = |de: u32, side: u8| -> u8 {
                    match &leg.m.side_source {
                        Some(src) => src.side(g, de, side),
                        None => MapFacts.side(g, de, side),
                    }
                };
                for (piece_idx, piece) in leg.route.pieces.iter().enumerate() {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    let w = g.way_of(piece.de);
                    let inf = w.infra_for(piece.de & 1 == 1);
                    let is_path_or_sidewalk = w.rc().is_path() || inf == kinds::INFRA_PATH || w.has2(graph::W2_SIDEWALK);
                    if is_path_or_sidewalk {
                        continue;
                    }
                    let lv = traffic_level_of(g, leg.m, &w, piece.de);
                    let chosen_side = leg.route.sides.get(piece_idx).copied().unwrap_or(UNSIDED);
                    let missing = if chosen_side != UNSIDED {
                        match side_fact(piece.de, chosen_side) {
                            ATTACHED => false,
                            ABSENT => true,
                            _ => lv >= kinds::MODERATE,
                        }
                    } else {
                        let fl = side_fact(piece.de, LEFT);
                        let fr = side_fact(piece.de, RIGHT);
                        if fl == ATTACHED || fr == ATTACHED {
                            false
                        } else if fl == ABSENT && fr == ABSENT {
                            true
                        } else {
                            lv >= kinds::MODERATE
                        }
                    };
                    if missing {
                        missing_sidewalk_m += len;
                    }
                }
            }
            let busy_m = summary.traffic.busy.meters;
            let unprotected_busy_m = summary.infra.unprotected_busy.meters;
            let moderate_m = summary.traffic.moderate.meters;
            let unsig_busy = summary.crossings.busy_unsignalized;
            let unsig_mod = summary.crossings.moderate_unsignalized;
            let penalty = 0.80 * busy_m
                + 0.70 * unprotected_busy_m
                + 0.25 * moderate_m
                + 0.40 * missing_sidewalk_m
                + 120.0 * f64::from(unsig_busy)
                + 30.0 * f64::from(unsig_mod);
            let score = score_from_penalty(penalty, scale.base_distance_m.max(250.0));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    busy_meters: Some(tenth(busy_m)),
                    unprotected_busy_meters: Some(tenth(unprotected_busy_m)),
                    moderate_meters: Some(tenth(moderate_m)),
                    missing_sidewalk_meters: Some(tenth(missing_sidewalk_m)),
                    unsignalized_busy_crossings: Some(unsig_busy),
                    unsignalized_moderate_crossings: Some(unsig_mod),
                    penalty: Some(tenth(penalty)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Bike | Mode::Walk, Objective::Scenic) => {
            let mut total_m = 0.0f64;
            let mut weighted_scenic = 0.0f64;
            let mut vibrant_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    total_m += len;
                    let area = g.area((piece.de >> 1) as usize);
                    let w = g.way_of(piece.de);
                    let inf = w.infra_for(piece.de & 1 == 1);
                    let is_park = area & graph::AREA_PARK != 0;
                    let is_vibrant = area & (graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE) != 0;
                    if is_vibrant {
                        vibrant_m += len;
                    }
                    let is_path = if mode == Mode::Walk {
                        w.rc().is_path() || inf == kinds::INFRA_PATH
                    } else {
                        inf == kinds::INFRA_PATH || inf == kinds::INFRA_PROTECTED || w.rc().is_path()
                    };
                    let lv = traffic_level_of(g, leg.m, &w, piece.de);
                    let is_unprotected_busy = if mode == Mode::Walk {
                        !w.rc().is_path() && !w.has2(graph::W2_SIDEWALK) && lv == kinds::BUSY
                    } else {
                        !matches!(inf, kinds::INFRA_PROTECTED | kinds::INFRA_PATH | kinds::INFRA_PAINT) && lv == kinds::BUSY
                    };
                    let q = if is_park {
                        1.0
                    } else if is_vibrant {
                        0.75
                    } else if is_path {
                        0.65
                    } else if is_unprotected_busy {
                        -0.30
                    } else {
                        0.0
                    };
                    weighted_scenic += len * q;
                }
            }
            let scenic_share = if total_m > 0.0 { (weighted_scenic / total_m).clamp(0.0, 1.0) } else { 0.0 };
            let score = round2(scenic_share * 100.0);
            ObjectiveEval {
                raw_value: scenic_share,
                score,
                optimal: scenic_share >= 1.0 - 1e-4,
                metrics: ObjectiveMetrics {
                    scenic_share: Some(round4(scenic_share)),
                    park_meters: Some(summary.parks.meters),
                    vibrant_meters: Some(tenth(vibrant_m)),
                    path_meters: Some(summary.infra.path.meters),
                    unprotected_busy_meters: Some(summary.infra.unprotected_busy.meters),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Bike, Objective::Flat) => {
            let mut steep_climb_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    let edge_len = f64::from(g.edge_len((piece.de >> 1) as usize));
                    let frac = if edge_len > 0.0 { (len / edge_len).clamp(0.0, 1.0) } else { 0.0 };
                    let (up, _, slope, _) = g.climb(piece.de);
                    if slope > 6.0 && up > 0.0 {
                        steep_climb_m += f64::from(up) * frac;
                    }
                }
            }
            let ascent_m = summary.ascent;
            let penalty = ascent_m + 0.25 * steep_climb_m;
            let score = score_from_penalty(penalty, scale.base_ascent_m.max(25.0));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    ascent_meters: Some(ascent_m),
                    steep_climb_meters: Some(tenth(steep_climb_m)),
                    penalty: Some(tenth(penalty)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Walk | Mode::Car, Objective::Flat) => {
            let ascent_m = summary.ascent;
            let penalty = ascent_m;
            let score = score_from_penalty(penalty, scale.base_ascent_m.max(25.0));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    ascent_meters: Some(ascent_m),
                    penalty: Some(tenth(penalty)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Car, Objective::NoHighways) => {
            let mut motorway_m = 0.0f64;
            let mut trunk_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    match g.way_rc_of(piece.de) {
                        RoadClass::Motorway => motorway_m += len,
                        RoadClass::Trunk => trunk_m += len,
                        _ => {}
                    }
                }
            }
            let penalty = motorway_m + 0.60 * trunk_m;
            let highway_share = if summary.distance > 0.0 {
                round4(((motorway_m + trunk_m) / summary.distance).clamp(0.0, 1.0))
            } else {
                0.0
            };
            let score = score_from_penalty(penalty, scale.base_distance_m.max(500.0));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    motorway_meters: Some(tenth(motorway_m)),
                    trunk_meters: Some(tenth(trunk_m)),
                    highway_share: Some(highway_share),
                    penalty: Some(tenth(penalty)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Car, Objective::FewerTurns) => {
            let turns = summary.turns;
            let penalty = f64::from(turns);
            let score = score_from_penalty(penalty, f64::from(scale.base_turns.max(4)));
            ObjectiveEval {
                raw_value: -penalty,
                score,
                optimal: turns == 0,
                metrics: ObjectiveMetrics {
                    turns: Some(turns),
                    penalty: Some(penalty),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        // Unreachable after `Objective::validate_for_mode`.
        _ => ObjectiveEval {
            raw_value: 0.0,
            score: 0.0,
            optimal: true,
            metrics: ObjectiveMetrics::default(),
        },
    }
}

/// Applies caller bike/walk modifiers onto a freshly constructed ladder rung
/// `Params` (car and flat rungs clone `base`, which already carries modifiers).
fn apply_modifiers(p: &mut Params, mode: Mode, modifiers: Modifiers, custom: bool) {
    match mode {
        Mode::Bike => {
            p.new_rider = modifiers.new_rider && (p.rules == "safer" || custom) && !p.alleycat;
            p.cargo = !p.alleycat && modifiers.cargo;
        }
        Mode::Walk => {
            p.step_free = modifiers.step_free;
        }
        Mode::Car => {}
    }
}

/// Builds a parameterized cost model for interpolation weight `alpha in [0.0, 1.0]`.
///
/// - `alpha <= 0.0` returns `base` unchanged (preserving built-in metric and
///   turn-table CCH hits when the baseline is a standard built-in profile).
/// - `alpha > 0.0` interpolates smoothly toward strong objective preference,
///   anchored at or stronger than `base`'s own preference parameters so rungs
///   never weaken `relativeTo`, while preserving caller `modifiers` and walking
///   `sides`.
pub fn params_for_alpha(base: &Params, mode: Mode, modifiers: Modifiers, objective: Objective, alpha: f64) -> Params {
    let t = alpha.clamp(0.0, 1.0);
    if t <= 0.0 {
        return base.clone();
    }
    let t15 = t * t.sqrt();
    let t2 = t * t;
    match (mode, objective) {
        (Mode::Bike, Objective::Comfort) => {
            let mut p = Params::builtin("safer", None).expect("builtin safer");
            let di_start = f64::from(base.distance_influence).clamp(80.0, 450.0);
            p.distance_influence = log_lerp(di_start, 20.0, t);
            p.busy_factor = log_lerp(0.85, 0.06, t).min(base.busy_factor);
            p.busy_grade = lerp(0.98, 0.80, t).min(base.busy_grade);
            p.moderate_factor = log_lerp(0.95, 0.45, t).min(base.moderate_factor);
            p.fast_road_factor = log_lerp(0.95, 0.20, t).min(base.fast_road_factor);
            p.cross_busy = lerp(15.0, 220.0, t15).max(base.cross_busy);
            p.cross_busy_light = lerp(4.0, 25.0, t).max(base.cross_busy_light);
            p.left_across_busy = lerp(10.0, 140.0, t15).max(base.left_across_busy);
            p.left_across_busy_light = lerp(4.0, 25.0, t).max(base.left_across_busy_light);
            p.enter_busy = lerp(10.0, 140.0, t15).max(base.enter_busy);
            p.through_busy = lerp(15.0, 200.0, t15).max(base.through_busy);
            p.through_busy_light = lerp(4.0, 20.0, t).max(base.through_busy_light);
            p.cross_moderate = lerp(2.0, 25.0, t15).max(base.cross_moderate);
            p.class_dials[RoadClass::Cycleway as usize] = log_lerp(1.0, 1.8, t).max(base.class_dials[RoadClass::Cycleway as usize]);
            p.protected_as_cycleway = true;
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Bike, Objective::Scenic) => {
            let mut p = Params::builtin("explore", None).expect("builtin explore");
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 5.0, t);
            p.park_factor = log_lerp(1.15, 5.0, t).max(base.park_factor);
            p.vibrant_factor = log_lerp(1.10, 3.0, t).max(base.vibrant_factor);
            p.sight_factor = log_lerp(1.15, 4.0, t).max(base.sight_factor);
            p.class_dials[RoadClass::Cycleway as usize] = log_lerp(1.05, 2.5, t).max(base.class_dials[RoadClass::Cycleway as usize]);
            p.class_dials[RoadClass::Path as usize] = log_lerp(1.0, 1.8, t).max(base.class_dials[RoadClass::Path as usize]);
            p.busy_factor = log_lerp(0.95, 0.35, t).min(base.busy_factor);
            p.cross_busy = lerp(10.0, 60.0, t).max(base.cross_busy);
            p.left_across_busy = lerp(10.0, 60.0, t).max(base.left_across_busy);
            p.protected_as_cycleway = true;
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Bike, Objective::Flat) => {
            let mut p = base.clone();
            let base_h = if base.hills == "avoid" { base.hills_strength } else { 0.0 };
            let di_start = f64::from(base.distance_influence).clamp(25.0, 200.0);
            p.hills = "avoid".into();
            p.hills_strength = lerp(0.5, 4.5, t).max(base_h);
            p.distance_influence = log_lerp(di_start, 10.0, t);
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.custom = true;
            p
        }
        (Mode::Walk, Objective::Comfort) => {
            let mut p = Params::builtin("walk-chill", None).expect("builtin walk-chill");
            p.sides = base.sides;
            let di_start = f64::from(base.distance_influence).clamp(60.0, 400.0);
            p.distance_influence = log_lerp(di_start, 20.0, t);
            p.beside_busy_factor = log_lerp(0.85, 0.05, t).min(base.beside_busy_factor);
            p.vibrant_busy_factor = log_lerp(0.95, 0.45, t).min(base.vibrant_busy_factor);
            p.cross_busy = lerp(60.0, 300.0, t15).max(base.cross_busy.max(60.0));
            p.cross_moderate = lerp(20.0, 100.0, t15).max(base.cross_moderate.max(20.0));
            p.absent_side_factor = lerp(1.5, 3.0, t).max(base.absent_side_factor.max(1.5));
            p.sidewalk_factor = lerp(1.1, 1.5, t).max(base.sidewalk_factor);
            p.park_factor = lerp(1.0, 1.3, t).max(base.park_factor);
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Walk, Objective::Scenic) => {
            let mut p = Params::builtin("walk-explore", None).expect("builtin walk-explore");
            p.sides = base.sides;
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 5.0, t);
            p.park_factor = log_lerp(1.2, 5.0, t).max(base.park_factor);
            p.vibrant_factor = log_lerp(1.1, 3.0, t).max(base.vibrant_factor);
            p.sight_factor = log_lerp(1.15, 4.0, t).max(base.sight_factor);
            p.beside_busy_factor = log_lerp(0.9, 0.3, t).min(base.beside_busy_factor);
            p.cross_busy = p.cross_busy.max(base.cross_busy);
            p.cross_moderate = p.cross_moderate.max(base.cross_moderate);
            p.absent_side_factor = p.absent_side_factor.max(base.absent_side_factor);
            p.class_dials[RoadClass::Footway as usize] = log_lerp(1.0, 1.6, t).max(base.class_dials[RoadClass::Footway as usize]);
            p.class_dials[RoadClass::Path as usize] = log_lerp(1.0, 1.8, t).max(base.class_dials[RoadClass::Path as usize]);
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Walk, Objective::Flat) => {
            let mut p = base.clone();
            let base_h = if base.hills == "avoid" { base.hills_strength } else { 0.0 };
            let di_start = f64::from(base.distance_influence).clamp(25.0, 200.0);
            p.hills = "avoid".into();
            p.hills_strength = lerp(0.5, 4.5, t).max(base_h);
            p.distance_influence = log_lerp(di_start, 10.0, t);
            p.custom = true;
            p
        }
        (Mode::Car, Objective::NoHighways) => {
            let mut p = base.clone();
            p.car_motorway_extra = p.car_motorway_extra.max(lerp(0.25, 12.0, t2));
            p.car_trunk_extra = p.car_trunk_extra.max(lerp(0.10, 6.0, t2));
            p.custom = true;
            p
        }
        (Mode::Car, Objective::FewerTurns) => {
            let mut p = base.clone();
            p.car_turn_extra = p.car_turn_extra.max(lerp(4.0, 180.0, t2));
            p.car_bend_extra = p.car_bend_extra.max(lerp(1.0, 20.0, t2));
            p.car_turn_per_km = p.car_turn_per_km.max(lerp(0.0, 8.0, t2));
            p.car_turn_max = p.car_turn_max.max(lerp(180.0, 480.0, t2));
            p.custom = true;
            p
        }
        (Mode::Car, Objective::Flat) => {
            let mut p = base.clone();
            let base_h = if base.hills == "avoid" { base.hills_strength } else { 0.0 };
            p.hills = "avoid".into();
            p.hills_strength = lerp(1.5, 80.0, t2).max(base_h);
            p.custom = true;
            p
        }
        _ => base.clone(),
    }
}

/// Canonical directed-edge signature across all legs for exact deduplication.
pub fn route_edge_signature(routes: &[Route]) -> Vec<u32> {
    let cap: usize = routes.iter().map(|r| r.pieces.len() + 1).sum();
    let mut sig = Vec::with_capacity(cap);
    for (li, r) in routes.iter().enumerate() {
        if li > 0 {
            sig.push(u32::MAX);
        }
        for p in &r.pieces {
            if p.len > 0.0 {
                sig.push(p.de);
            }
        }
    }
    sig
}

/// Generic candidate entry for strict Pareto dominance pruning.
#[derive(Clone, Debug)]
pub struct ParetoEntry<T> {
    /// Emitted duration (`summary.duration`, rounded to 0.1 s).
    pub duration: f64,
    /// Exact unrounded physical duration (seconds).
    pub raw_duration: f64,
    /// Measured objective evaluation.
    pub eval: ObjectiveEval,
    /// Canonical edge sequence for deduplication.
    pub signature: Vec<u32>,
    /// Interpolation parameter `alpha` that produced this candidate.
    pub alpha: f64,
    /// Caller payload (e.g. routed legs).
    pub payload: T,
}

/// Filters candidates to a strictly non-dominated, strictly monotone Pareto
/// frontier ordered by `duration` ascending and `eval.score` ascending.
///
/// Invariants guaranteed on the returned slice:
/// - No two entries share the same `signature`.
/// - Every `i < j` satisfies `out[i].duration < out[j].duration`,
///   `out[i].eval.score < out[j].eval.score`, and
///   `out[j].eval.raw_value > out[i].eval.raw_value + OBJECTIVE_EPS`.
pub fn prune_pareto<T>(mut candidates: Vec<ParetoEntry<T>>) -> Vec<ParetoEntry<T>> {
    // Sort by emitted duration ascending, then higher score / better raw objective first,
    // then lower raw duration, then lower alpha for determinism.
    candidates.sort_by(|a, b| {
        a.duration
            .total_cmp(&b.duration)
            .then(b.eval.score.total_cmp(&a.eval.score))
            .then(b.eval.raw_value.total_cmp(&a.eval.raw_value))
            .then(a.raw_duration.total_cmp(&b.raw_duration))
            .then(a.alpha.total_cmp(&b.alpha))
    });

    // Deduplicate identical edge sequences (keeping the best-ranked occurrence).
    let mut seen: std::collections::HashSet<Vec<u32>> = std::collections::HashSet::with_capacity(candidates.len());
    let mut unique = Vec::with_capacity(candidates.len());
    for c in candidates {
        if seen.insert(c.signature.clone()) {
            unique.push(c);
        }
    }

    // Strict dominance sweep.
    let mut frontier: Vec<ParetoEntry<T>> = Vec::with_capacity(unique.len());
    for c in unique {
        match frontier.last() {
            None => frontier.push(c),
            Some(prev) => {
                if c.duration > prev.duration && c.eval.score > prev.eval.score && c.eval.raw_value > prev.eval.raw_value + OBJECTIVE_EPS {
                    frontier.push(c);
                }
            }
        }
    }
    frontier
}

/// Downsamples a strictly monotone Pareto frontier to at most `max_options`
/// points, always preserving the fastest (`0`) and highest-objective (`len - 1`)
/// endpoints and selecting intermediate options that maximize normalized spacing
/// in `(duration, objectiveScore)` space.
pub fn downsample_frontier<T>(frontier: Vec<ParetoEntry<T>>, max_options: usize) -> Vec<ParetoEntry<T>> {
    if frontier.len() <= max_options || max_options < 2 {
        return frontier;
    }
    let n = frontier.len();
    let d_min = frontier[0].duration;
    let d_span = (frontier[n - 1].duration - d_min).max(1e-9);
    let s_min = frontier[0].eval.score;
    let s_span = (frontier[n - 1].eval.score - s_min).max(1e-9);

    let norm = |i: usize| -> (f64, f64) { ((frontier[i].duration - d_min) / d_span, (frontier[i].eval.score - s_min) / s_span) };

    let mut chosen = vec![false; n];
    chosen[0] = true;
    chosen[n - 1] = true;
    let mut count = 2usize;

    while count < max_options {
        let mut best_idx = None;
        let mut best_dist = -1.0f64;
        for i in 1..n - 1 {
            if chosen[i] {
                continue;
            }
            let (xi, yi) = norm(i);
            let min_d = (0..n)
                .filter(|&j| chosen[j])
                .map(|j| {
                    let (xj, yj) = norm(j);
                    ((xi - xj).powi(2) + (yi - yj).powi(2)).sqrt()
                })
                .fold(f64::INFINITY, f64::min);
            if min_d > best_dist {
                best_dist = min_d;
                best_idx = Some(i);
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        chosen[idx] = true;
        count += 1;
    }

    frontier.into_iter().enumerate().filter_map(|(i, e)| chosen[i].then_some(e)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::car::CarWay;
    use crate::cost::{self, Metric};
    use crate::crossings::Index as CrossingIndex;
    use crate::kinds::Climb;
    use crate::route;
    use crate::search::Search;
    use crate::summary::summarize_route;
    use crate::test_support::{Network, at};

    #[test]
    fn objective_mode_validation_rejects_cross_mode_combos() {
        for obj in [Objective::Comfort, Objective::Scenic, Objective::Flat] {
            assert!(obj.validate_for_mode(Mode::Bike).is_ok());
            assert!(obj.validate_for_mode(Mode::Walk).is_ok());
        }
        for obj in [Objective::NoHighways, Objective::FewerTurns] {
            assert!(obj.validate_for_mode(Mode::Bike).is_err());
            assert!(obj.validate_for_mode(Mode::Walk).is_err());
            assert!(obj.validate_for_mode(Mode::Car).is_ok());
        }
        for obj in [Objective::Comfort, Objective::Scenic] {
            assert!(obj.validate_for_mode(Mode::Car).is_err());
        }
        assert!(Objective::Flat.validate_for_mode(Mode::Car).is_ok());
    }

    #[test]
    fn prune_pareto_enforces_strict_monotonicity_and_dedup() {
        let mk = |dur: f64, score: f64, raw: f64, sig: Vec<u32>, alpha: f64| ParetoEntry {
            duration: dur,
            raw_duration: dur,
            eval: ObjectiveEval {
                raw_value: raw,
                score,
                optimal: false,
                metrics: ObjectiveMetrics::default(),
            },
            signature: sig,
            alpha,
            payload: (),
        };
        let entries = vec![
            mk(100.0, 40.0, -600.0, vec![0, 2], 0.0),
            // Duplicate edge signature with slower time -> pruned
            mk(110.0, 50.0, -500.0, vec![0, 2], 0.2),
            // Same duration, better score -> wins over (100, 40)
            mk(100.0, 45.0, -550.0, vec![0, 4], 0.1),
            // Slower and worse score -> dominated
            mk(120.0, 42.0, -580.0, vec![0, 6], 0.3),
            // Slower and equal score -> dominated
            mk(130.0, 45.0, -549.0, vec![0, 8], 0.4),
            // Strictly slower and strictly better -> kept
            mk(140.0, 70.0, -250.0, vec![0, 10], 0.6),
            // Strictly slower and strictly better -> kept
            mk(180.0, 95.0, -20.0, vec![0, 12], 1.0),
        ];
        let frontier = prune_pareto(entries);
        assert_eq!(frontier.len(), 3);
        assert_eq!(frontier[0].signature, vec![0, 4]);
        assert_eq!(frontier[1].signature, vec![0, 10]);
        assert_eq!(frontier[2].signature, vec![0, 12]);
        for w in frontier.windows(2) {
            assert!(w[0].duration < w[1].duration);
            assert!(w[0].eval.score < w[1].eval.score);
            assert!(w[0].eval.raw_value < w[1].eval.raw_value);
        }
    }

    #[test]
    fn downsample_preserves_endpoints_and_monotonicity() {
        let entries: Vec<ParetoEntry<usize>> = (0..8)
            .map(|i| ParetoEntry {
                duration: 100.0 + i as f64 * 20.0,
                raw_duration: 100.0 + i as f64 * 20.0,
                eval: ObjectiveEval {
                    raw_value: -1000.0 + i as f64 * 120.0,
                    score: 10.0 + i as f64 * 12.0,
                    optimal: false,
                    metrics: ObjectiveMetrics::default(),
                },
                signature: vec![i as u32],
                alpha: i as f64 / 7.0,
                payload: i,
            })
            .collect();
        let down = downsample_frontier(entries, 4);
        assert_eq!(down.len(), 4);
        assert_eq!(down[0].payload, 0);
        assert_eq!(down[3].payload, 7);
        for w in down.windows(2) {
            assert!(w[0].duration < w[1].duration);
            assert!(w[0].eval.score < w[1].eval.score);
        }
    }

    #[test]
    fn car_flat_lowering_remains_bounded_by_fastest() {
        let fastest = Params::builtin("car", None).unwrap();
        let flat = params_for_alpha(&fastest, Mode::Car, Modifiers::default(), Objective::Flat, 0.8);
        assert_eq!(flat.hills, "avoid");
        assert!(flat.hills_strength > 0.0);
        // `fastest` bounds `car-flat` at lambda = 1.0 (zero over-bounding!).
        let bound = cost::bound(&fastest, &flat, false).expect("fastest must bound car-flat");
        assert!((bound.0 - 1.0).abs() < 1e-4, "expected lambda ~ 1.0, got {bound:?}");
        // Reverse must NOT bound: a hilly car profile cannot bound plain fastest.
        assert!(cost::bound(&flat, &fastest, false).is_none());
    }

    #[test]
    fn car_flat_sweep_finds_flatter_longer_corridor_on_hilly_graph() {
        // Direct corridor: 0 -> 1 -> 3 (1000 m, steep 50 m hill).
        // Flat bypass:     0 -> 2 -> 3 (1600 m, completely flat).
        let nodes = [[0, 0], [50_000, 0], [50_000, 60_000], [100_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.climb = Climb {
                up: 50.0,
                down: 0.0,
                avg_slope: 10.0,
                max_up_fwd: 10.0,
                max_up_bwd: 0.0,
            };
        }
        {
            let e = net.edge(1, 3);
            e.climb = Climb {
                up: 0.0,
                down: 50.0,
                avg_slope: -10.0,
                max_up_fwd: 0.0,
                max_up_bwd: 10.0,
            };
        }
        net.edge(0, 2);
        net.edge(2, 3);
        let mut g = net.build();
        // Set car_ways (50 km/h everywhere) and point elevations matching the 50 m hill at node 1.
        let car_ways = vec![
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            };
            4
        ];
        g.car_ways = Box::leak(car_ways.into_boxed_slice());
        // Edge 0 (0->1): ele 100.0 m -> 150.0 m (decimetres); Edge 1 (1->3): 150.0 m -> 100.0 m; Edges 2,3: 100.0 m flat.
        let geom_ele: Vec<i16> = vec![1000, 1500, 1500, 1000, 1000, 1000, 1000, 1000];
        g.geom_ele = Box::leak(geom_ele.into_boxed_slice());

        let idx = CrossingIndex::new(&g);
        let base_p = Params::builtin("car", None).unwrap();
        let m_base = Metric::new(&g, base_p.clone());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 1, 1.0);
        let found_base = Search::new(&g).route(&g, &m_base, &src, &dst).unwrap();
        let r_base = route::assemble(&g, &m_base, &found_base, &src, &dst);
        let s_base = summarize_route(&g, &m_base, &r_base, &idx);
        let scale = ObjectiveScale::from_summary(&s_base);
        let eval_base = evaluate_objective(
            Mode::Car,
            Objective::Flat,
            &[SummaryLeg {
                g: &g,
                m: &m_base,
                crossings: &idx,
                route: &r_base,
            }],
            &s_base,
            scale,
        );
        assert!(s_base.ascent >= 45.0, "baseline should climb the hill: {s_base:?}");

        let flat_p = params_for_alpha(&base_p, Mode::Car, Modifiers::default(), Objective::Flat, 1.0);
        let m_flat = Metric::new(&g, flat_p);
        let found_flat = Search::new(&g).route(&g, &m_flat, &src, &dst).unwrap();
        let r_flat = route::assemble(&g, &m_flat, &found_flat, &src, &dst);
        let s_flat = summarize_route(&g, &m_flat, &r_flat, &idx);
        let eval_flat = evaluate_objective(
            Mode::Car,
            Objective::Flat,
            &[SummaryLeg {
                g: &g,
                m: &m_flat,
                crossings: &idx,
                route: &r_flat,
            }],
            &s_flat,
            scale,
        );
        assert!(s_flat.ascent < 1.0, "car-flat should take the flat bypass: {s_flat:?}");
        assert!(s_flat.duration > s_base.duration);
        assert!(eval_flat.score > eval_base.score);

        // Verify explain_legs reconciles exact car climb cost into `factors.hills`.
        let exp = cost::explain_legs(&[(&g, &m_flat, &r_base)]);
        assert!(exp.factors.hills > 100.0, "car explain should report hill penalty: {exp:?}");
        assert!(
            (exp.physical_duration + exp.total_penalty - exp.generalized_cost).abs() < 0.2,
            "explain identity failed: {exp:?}"
        );
    }

    #[test]
    fn car_hills_avoid_lowering_bound_admissibility_matrix() {
        use crate::car::{CAR_FERRY, CAR_TOLL};
        use crate::cost::Overlay;
        use crate::hierarchy::distance::Scope;
        use std::sync::Arc;

        // Build a graph covering motorway, primary, toll, ferry, flat, uphill, and downhill stretches.
        let nodes = [[0, 0], [50_000, 0], [100_000, 0], [150_000, 0], [200_000, 0], [250_000, 0]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.road_class = RoadClass::Motorway as u8;
        {
            let e = net.edge(1, 2);
            e.way.road_class = RoadClass::Primary as u8;
            e.climb = Climb {
                up: 40.0,
                down: 0.0,
                avg_slope: 8.0,
                max_up_fwd: 8.0,
                max_up_bwd: 0.0,
            };
        }
        {
            let e = net.edge(2, 3);
            e.way.road_class = RoadClass::Primary as u8;
            e.climb = Climb {
                up: 0.0,
                down: 35.0,
                avg_slope: -7.0,
                max_up_fwd: 0.0,
                max_up_bwd: 7.0,
            };
        }
        net.edge(3, 4).way.road_class = RoadClass::Secondary as u8;
        net.edge(4, 5).way.road_class = RoadClass::Residential as u8;
        let mut g = net.build();
        g.car_ways = Box::leak(
            vec![
                CarWay {
                    fwd: 110,
                    bwd: 110,
                    flags: CAR_TOLL,
                    _pad: 0,
                },
                CarWay {
                    fwd: 70,
                    bwd: 70,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 70,
                    bwd: 70,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: CAR_FERRY,
                    _pad: 0,
                },
                CarWay {
                    fwd: 35,
                    bwd: 35,
                    flags: 0,
                    _pad: 0,
                },
            ]
            .into_boxed_slice(),
        );

        let sources = [
            Params::builtin("car", None).unwrap(),
            Params::builtin("car-no-highways", None).unwrap(),
            Params::builtin("car-blank", None).unwrap(),
        ];

        // Construct targets combining hills_strength with avoidTolls, avoidFerries, car_motorway_extra, car-blank, and avoid overlay.
        let mut targets: Vec<(Params, Option<Arc<Overlay>>)> = Vec::new();
        for base in [
            Params::builtin("car", None).unwrap(),
            Params::builtin("car-no-highways", None).unwrap(),
            Params::builtin("car-blank", None).unwrap(),
        ] {
            for (tolls, ferries) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut b = base.clone();
                if tolls {
                    b.car_toll_priority *= crate::preferences::AVOID_TOLLS_FACTOR;
                }
                if ferries {
                    b.car_ferry_priority *= crate::preferences::AVOID_FERRIES_FACTOR;
                }
                let t = params_for_alpha(&b, Mode::Car, Modifiers::default(), Objective::Flat, 0.75);
                targets.push((t.clone(), None));
                let ov = Arc::new(Overlay::new(vec![(1, 90.0), (3, 120.0)]));
                targets.push((t, Some(ov)));
            }
        }

        for s in &sources {
            let ms = Metric::new(&g, s.clone());
            for (t, ov) in &targets {
                let mut mt = Metric::new(&g, t.clone());
                if let Some(ov) = ov {
                    mt = mt.with_overlay(ov.clone());
                }
                // Check SWDIST01 scope admissibility: Rider refuses all car models, All admits car-flat.
                assert!(!Scope::Rider.admits_params(t));
                assert!(Scope::All.admits_params(t));
                assert!(Scope::All.admits_metric(&mt));

                if let Some((div, per_m)) = cost::bound(s, t, false) {
                    assert!(div >= 1.0 && per_m >= 0.0, "invalid bound ({div}, {per_m})");
                    for de in 0..(g.n_edges() * 2) as u32 {
                        let ws = ms.weight(de);
                        let wt = mt.weight(de);
                        if ws.is_finite() && wt.is_finite() {
                            let len = g.edge_len((de >> 1) as usize);
                            let lb = ws / div + len * per_m;
                            assert!(
                                lb <= wt * (1.0 + 1e-4) + 1e-4,
                                "inadmissible lower bound on de={de}: lb={lb} > wt={wt} (ws={ws}, div={div}, per_m={per_m})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn walk_comfort_sidewalk_evidence_respects_attached_absent_w2_sidewalk_and_infra_path() {
        // 4 separate edges with different sidewalk/path tagging on a busy street:
        // e0: road with Side::Attached (sidewalk=both in way_sides) -> 0 missingSidewalkMeters
        // e1: road with Side::Absent (sidewalk=no in way_sides) -> full length in missingSidewalkMeters
        // e2: dedicated sidewalk (W2_SIDEWALK) -> 0 missingSidewalkMeters
        // e3: way with INFRA_PATH -> 0 missingSidewalkMeters
        let nodes = [[0, 0], [20_000, 0], [40_000, 0], [60_000, 0], [80_000, 0]];
        let mut net = Network::new(&nodes);
        for &(a, b) in &[(0, 1), (1, 2)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
        }
        {
            let e = net.edge(2, 3);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
            e.way.flags2 = graph::W2_SIDEWALK;
        }
        {
            let e = net.edge(3, 4);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
            e.way.infra = kinds::INFRA_PATH;
        }
        let mut g = net.build();
        // way_sides encoding: bits 0..2 = left, bits 2..4 = right; 1 = Attached, 2 = Absent.
        let attached_both: u8 = 0b0000_0101;
        let absent_both: u8 = 0b0000_1010;
        g.way_sides = Box::leak(vec![attached_both, absent_both, 0, 0].into_boxed_slice());

        let idx = CrossingIndex::new(&g);
        for sided in [false, true] {
            let mut p = Params::builtin("walk-direct", None).unwrap();
            p.sides = sided;
            let m = Metric::new(&g, p);
            let eval_edge = |edge: u32| {
                let src = at(&g, edge, 0.0);
                let dst = at(&g, edge, 1.0);
                let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
                let r = route::assemble(&g, &m, &found, &src, &dst);
                let s = summarize_route(&g, &m, &r, &idx);
                let ev = evaluate_objective(
                    Mode::Walk,
                    Objective::Comfort,
                    &[SummaryLeg {
                        g: &g,
                        m: &m,
                        crossings: &idx,
                        route: &r,
                    }],
                    &s,
                    ObjectiveScale::from_summary(&s),
                );
                ev.metrics.missing_sidewalk_meters.unwrap()
            };
            assert_eq!(eval_edge(0), 0.0, "Side::Attached must not be missing (sided={sided})");
            assert!(eval_edge(1) > 150.0, "Side::Absent must count as missing (sided={sided})");
            assert_eq!(eval_edge(2), 0.0, "W2_SIDEWALK must not be missing (sided={sided})");
            assert_eq!(eval_edge(3), 0.0, "INFRA_PATH must not be missing (sided={sided})");
        }
    }

    #[test]
    fn bike_flat_does_not_flip_new_rider_and_walk_comfort_never_weakens_baseline() {
        let direct = Params::builtin("direct", None).unwrap();
        let mods = Modifiers {
            new_rider: true,
            ..Modifiers::default()
        };
        let flat = params_for_alpha(&direct, Mode::Bike, mods, Objective::Flat, 0.5);
        assert_eq!(flat.new_rider, direct.new_rider, "Flat must not flip new_rider on direct");

        let walk_direct = Params::builtin("walk-direct", None).unwrap();
        let walk_mild = params_for_alpha(&walk_direct, Mode::Walk, Modifiers::default(), Objective::Comfort, 0.15);
        assert!(walk_mild.cross_busy >= walk_direct.cross_busy);
        assert!(walk_mild.cross_moderate >= walk_direct.cross_moderate);
        assert!(walk_mild.absent_side_factor >= walk_direct.absent_side_factor);

        let fewer = Params::builtin("car-fewer-turns", None).unwrap();
        let car_rung = params_for_alpha(&fewer, Mode::Car, Modifiers::default(), Objective::FewerTurns, 0.5);
        assert!(car_rung.car_turn_per_km >= fewer.car_turn_per_km);
        assert!(car_rung.car_turn_max >= fewer.car_turn_max);
    }

    #[test]
    fn bike_comfort_and_scenic_ladders_produce_monotone_tradeoffs() {
        // Two corridors between 0 and 3:
        // Direct:    0 -> 1 -> 3 (~1100 m, busy secondary, no bike infra, no park)
        // Calm/Park: 0 -> 2 -> 3 (~2500 m, quiet cycleway inside park)
        let nodes = [[0, 0], [50_000, 0], [50_000, 110_000], [100_000, 0]];
        let mut net = Network::new(&nodes);
        for &(a, b) in &[(0, 1), (1, 3)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
            e.way.infra = kinds::INFRA_NONE;
            e.way.maxspeed_fwd = 70.0;
            e.way.maxspeed_bwd = 70.0;
        }
        for &(a, b) in &[(0, 2), (2, 3)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.area = graph::AREA_PARK;
        }
        let g = net.build();
        let idx = CrossingIndex::new(&g);
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 1, 1.0);

        for obj in [Objective::Comfort, Objective::Scenic] {
            let base_p = Params::builtin("direct", None).unwrap();
            let mut entries = Vec::new();
            let mut scale = None;
            for &alpha in std::iter::once(&0.0).chain(LADDER_ALPHAS.iter()) {
                let p = params_for_alpha(&base_p, Mode::Bike, Modifiers::default(), obj, alpha);
                let m = Metric::new(&g, p);
                let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
                let r = route::assemble(&g, &m, &found, &src, &dst);
                let s = summarize_route(&g, &m, &r, &idx);
                let sc = *scale.get_or_insert_with(|| ObjectiveScale::from_summary(&s));
                let eval = evaluate_objective(
                    Mode::Bike,
                    obj,
                    &[SummaryLeg {
                        g: &g,
                        m: &m,
                        crossings: &idx,
                        route: &r,
                    }],
                    &s,
                    sc,
                );
                entries.push(ParetoEntry {
                    duration: s.duration,
                    raw_duration: r.time,
                    eval,
                    signature: route_edge_signature(std::slice::from_ref(&r)),
                    alpha,
                    payload: (),
                });
            }
            let frontier = prune_pareto(entries);
            assert_eq!(frontier.len(), 2, "{obj:?} should yield both direct and calm/park options: {frontier:?}");
            assert!(frontier[0].duration < frontier[1].duration);
            assert!(frontier[0].eval.score < frontier[1].eval.score);
        }
    }
}
