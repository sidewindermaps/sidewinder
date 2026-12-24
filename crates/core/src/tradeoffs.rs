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

use crate::cost::{ALLEY, CLASS_DIALS, Params, class_dial_index};
use crate::graph::{self, CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT, CHAR_CHANNELS};
use crate::kinds::{self, RoadClass};
use crate::preferences::{Mode, Modifiers};
use crate::route::Route;
use crate::search::sides::{ABSENT, ATTACHED, LEFT, MapFacts, RIGHT, Source, UNSIDED};
use crate::summary::{RouteSummary, SummaryLeg, edge_char_builtin_active, edge_char_builtin_score, round4, tenth, traffic_level_of};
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
    Vibrant,
    Indie,
    Nightlife,
    Food,
    Culture,
    Green,
    Waterfront,
    Quiet,
    NoHighways,
    FewerTurns,
}

/// Wire objective reported on `BudgetMeta` and `TradeoffsResponse`: either a
/// named [`Objective`] (`"comfort"`, `"vibrant"`, ...) or `"custom"` when
/// optimizing caller-supplied `preferences` and/or `character` channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BudgetObjective {
    Named(Objective),
    Custom,
}

impl BudgetObjective {
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetObjective::Named(o) => o.as_str(),
            BudgetObjective::Custom => "custom",
        }
    }
}

impl Serialize for BudgetObjective {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Objective {
    /// Wire name (`"comfort"`, `"scenic"`, `"flat"`, `"vibrant"`, `"indie"`,
    /// `"nightlife"`, `"food"`, `"culture"`, `"green"`, `"waterfront"`,
    /// `"quiet"`, `"no-highways"`, `"fewer-turns"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Objective::Comfort => "comfort",
            Objective::Scenic => "scenic",
            Objective::Flat => "flat",
            Objective::Vibrant => "vibrant",
            Objective::Indie => "indie",
            Objective::Nightlife => "nightlife",
            Objective::Food => "food",
            Objective::Culture => "culture",
            Objective::Green => "green",
            Objective::Waterfront => "waterfront",
            Objective::Quiet => "quiet",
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
            Mode::Bike | Mode::Walk => &[
                Objective::Comfort,
                Objective::Scenic,
                Objective::Flat,
                Objective::Vibrant,
                Objective::Indie,
                Objective::Nightlife,
                Objective::Food,
                Objective::Culture,
                Objective::Green,
                Objective::Waterfront,
                Objective::Quiet,
            ],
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
    /// rather than maximizing a bounded share (false).
    pub fn is_penalty(self) -> bool {
        matches!(
            self,
            Objective::Comfort | Objective::Flat | Objective::Quiet | Objective::NoHighways | Objective::FewerTurns
        )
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
    pub culture_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub culture_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_road_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub food_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub food_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub green_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highway_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indie_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indie_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_sidewalk_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moderate_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motorway_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nightlife_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nightlife_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub painted_busy_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub park_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenic_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sight_meters: Option<f64>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibrant_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waterfront_meters: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waterfront_share: Option<f64>,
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

/// Whether walking piece `piece_idx` lacks a sidewalk under `leg`'s side-source
/// and chosen side facts (shared by `Objective::Comfort` and `evaluate_custom_preferences`).
fn piece_missing_sidewalk(leg: &SummaryLeg<'_>, piece_idx: usize, piece: &crate::route::Piece) -> bool {
    let g = leg.g;
    let w = g.way_of(piece.de);
    let inf = w.infra_for(piece.de & 1 == 1);
    if w.rc().is_path() || inf == kinds::INFRA_PATH || w.has2(graph::W2_SIDEWALK) {
        return false;
    }
    let side_fact = |de: u32, side: u8| -> u8 {
        match &leg.m.side_source {
            Some(src) => src.side(g, de, side),
            None => MapFacts.side(g, de, side),
        }
    };
    let lv = traffic_level_of(g, leg.m, &w, piece.de);
    let chosen_side = leg.route.sides.get(piece_idx).copied().unwrap_or(UNSIDED);
    if chosen_side != UNSIDED {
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
    }
}

#[inline]
fn tod_urban_mod(g: &graph::Graph, e: usize, tw: Option<[f32; 4]>, is_waterfront: bool) -> f64 {
    if !is_waterfront
        && let Some(w) = tw
        && g.has_tod()
    {
        0.35 + 0.65 * f64::from(g.char_tod_activity(e, w))
    } else {
        1.0
    }
}

/// Evaluates the exact physical objective of an unpacked multi-leg route
/// against its `RouteSummary` and fixed trip `ObjectiveScale`.
pub fn evaluate_objective(mode: Mode, objective: Objective, legs: &[SummaryLeg<'_>], summary: &RouteSummary, scale: ObjectiveScale) -> ObjectiveEval {
    let tod_weights = legs.first().and_then(|l| l.m.p.char_tod_weights);
    evaluate_objective_at(mode, objective, legs, summary, scale, tod_weights)
}

/// Evaluates the exact physical objective with an explicit optional time-of-day
/// weight vector so a `.tt`-accelerated non-character baseline (`direct`) and
/// time-modulated character ladder rungs share the exact same scoring scale.
pub fn evaluate_objective_at(
    mode: Mode,
    objective: Objective,
    legs: &[SummaryLeg<'_>],
    summary: &RouteSummary,
    scale: ObjectiveScale,
    tod_weights: Option<[f32; 4]>,
) -> ObjectiveEval {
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
                for (piece_idx, piece) in leg.route.pieces.iter().enumerate() {
                    let len = piece.len.max(0.0);
                    if len > 0.0 && piece_missing_sidewalk(leg, piece_idx, piece) {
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
            let mut waterfront_m = 0.0f64;
            let mut sight_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    total_m += len;
                    let e = (piece.de >> 1) as usize;
                    let area = g.area(e);
                    let w = g.way_of(piece.de);
                    let inf = w.infra_for(piece.de & 1 == 1);
                    let is_park = area & graph::AREA_PARK != 0;
                    let wf = edge_char_builtin_score(g, e, CH_WATERFRONT);
                    let umod = tod_urban_mod(g, e, tod_weights.or(leg.m.p.char_tod_weights), false);
                    let vib = edge_char_builtin_score(g, e, CH_VIBRANT) * umod;
                    let cul = edge_char_builtin_score(g, e, CH_CULTURE) * umod;
                    let grade = graph::sight_grade(area);
                    if edge_char_builtin_active(g, e, CH_VIBRANT) {
                        vibrant_m += len;
                    }
                    if edge_char_builtin_active(g, e, CH_WATERFRONT) {
                        waterfront_m += len;
                    }
                    let sight_q = if grade > 0 {
                        sight_m += len;
                        0.50 + 0.50 * f64::from(grade - 1) / 6.0
                    } else {
                        0.0
                    };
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
                    let pos = (if is_park { 1.0f64 } else { 0.0 })
                        .max(0.95 * wf)
                        .max(sight_q)
                        .max(0.75 * vib.max(cul))
                        .max(if is_path { 0.65 } else { 0.0 });
                    let q = if pos > 0.0 {
                        pos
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
                    waterfront_meters: Some(tenth(waterfront_m)),
                    sight_meters: Some(tenth(sight_m)),
                    vibrant_meters: Some(tenth(vibrant_m)),
                    path_meters: Some(summary.infra.path.meters),
                    unprotected_busy_meters: Some(summary.infra.unprotected_busy.meters),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Bike | Mode::Walk, Objective::Vibrant | Objective::Indie | Objective::Nightlife | Objective::Food | Objective::Waterfront) => {
            let ch = match objective {
                Objective::Vibrant => CH_VIBRANT,
                Objective::Indie => CH_INDIE,
                Objective::Nightlife => CH_NIGHTLIFE,
                Objective::Food => CH_FOOD,
                Objective::Waterfront => CH_WATERFRONT,
                _ => unreachable!(),
            };
            let mut total_m = 0.0f64;
            let mut weighted = 0.0f64;
            let mut active_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    total_m += len;
                    let e = (piece.de >> 1) as usize;
                    let umod = tod_urban_mod(g, e, tod_weights.or(leg.m.p.char_tod_weights), ch == CH_WATERFRONT);
                    weighted += len * edge_char_builtin_score(g, e, ch) * umod;
                    if edge_char_builtin_active(g, e, ch) {
                        active_m += len;
                    }
                }
            }
            let mean = if total_m > 0.0 { (weighted / total_m).clamp(0.0, 1.0) } else { 0.0 };
            let score = round2(mean * 100.0);
            let mut metrics = ObjectiveMetrics::default();
            match objective {
                Objective::Vibrant => {
                    metrics.vibrant_meters = Some(tenth(active_m));
                    metrics.vibrant_share = Some(round4(mean));
                }
                Objective::Indie => {
                    metrics.indie_meters = Some(tenth(active_m));
                    metrics.indie_share = Some(round4(mean));
                }
                Objective::Nightlife => {
                    metrics.nightlife_meters = Some(tenth(active_m));
                    metrics.nightlife_share = Some(round4(mean));
                }
                Objective::Food => {
                    metrics.food_meters = Some(tenth(active_m));
                    metrics.food_share = Some(round4(mean));
                }
                Objective::Waterfront => {
                    metrics.waterfront_meters = Some(tenth(active_m));
                    metrics.waterfront_share = Some(round4(mean));
                }
                _ => unreachable!(),
            }
            ObjectiveEval {
                raw_value: mean,
                score,
                optimal: mean >= 1.0 - 1e-4,
                metrics,
            }
        }
        (Mode::Bike | Mode::Walk, Objective::Culture) => {
            let mut total_m = 0.0f64;
            let mut weighted = 0.0f64;
            let mut culture_m = 0.0f64;
            let mut sight_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    total_m += len;
                    let e = (piece.de >> 1) as usize;
                    let cul = edge_char_builtin_score(g, e, CH_CULTURE) * tod_urban_mod(g, e, tod_weights.or(leg.m.p.char_tod_weights), false);
                    if edge_char_builtin_active(g, e, CH_CULTURE) {
                        culture_m += len;
                    }
                    let grade = graph::sight_grade(g.area(e));
                    let sight_norm = if grade > 0 {
                        sight_m += len;
                        0.50 + 0.50 * f64::from(grade - 1) / 6.0
                    } else {
                        0.0
                    };
                    weighted += len * cul.max(sight_norm);
                }
            }
            let mean = if total_m > 0.0 { (weighted / total_m).clamp(0.0, 1.0) } else { 0.0 };
            ObjectiveEval {
                raw_value: mean,
                score: round2(mean * 100.0),
                optimal: mean >= 1.0 - 1e-4,
                metrics: ObjectiveMetrics {
                    culture_meters: Some(tenth(culture_m)),
                    culture_share: Some(round4(mean)),
                    sight_meters: Some(tenth(sight_m)),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Bike | Mode::Walk, Objective::Green) => {
            let mut total_m = 0.0f64;
            let mut weighted = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    total_m += len;
                    let e = (piece.de >> 1) as usize;
                    let area = g.area(e);
                    let w = g.way_of(piece.de);
                    let inf = w.infra_for(piece.de & 1 == 1);
                    let is_park = area & graph::AREA_PARK != 0;
                    let is_path = if mode == Mode::Walk {
                        w.rc().is_path() || inf == kinds::INFRA_PATH
                    } else {
                        inf == kinds::INFRA_PATH || inf == kinds::INFRA_PROTECTED || w.rc().is_path()
                    };
                    let lv = traffic_level_of(g, leg.m, &w, piece.de);
                    let q = if is_park {
                        1.0
                    } else if is_path {
                        0.65
                    } else if lv == kinds::BUSY {
                        -0.35
                    } else {
                        0.0
                    };
                    weighted += len * q;
                }
            }
            let green_share = if total_m > 0.0 { (weighted / total_m).clamp(0.0, 1.0) } else { 0.0 };
            ObjectiveEval {
                raw_value: green_share,
                score: round2(green_share * 100.0),
                optimal: green_share >= 1.0 - 1e-4,
                metrics: ObjectiveMetrics {
                    green_share: Some(round4(green_share)),
                    park_meters: Some(summary.parks.meters),
                    path_meters: Some(summary.infra.path.meters),
                    busy_meters: Some(summary.traffic.busy.meters),
                    ..ObjectiveMetrics::default()
                },
            }
        }
        (Mode::Bike | Mode::Walk, Objective::Quiet) => {
            let mut commercial_m = 0.0f64;
            let mut vibrant_m = 0.0f64;
            let mut nightlife_m = 0.0f64;
            for leg in legs {
                let g = leg.g;
                for piece in &leg.route.pieces {
                    let len = piece.len.max(0.0);
                    if len == 0.0 {
                        continue;
                    }
                    let e = (piece.de >> 1) as usize;
                    let umod = tod_urban_mod(g, e, tod_weights.or(leg.m.p.char_tod_weights), false);
                    let vib = edge_char_builtin_score(g, e, CH_VIBRANT) * umod;
                    let night = edge_char_builtin_score(g, e, CH_NIGHTLIFE) * umod;
                    commercial_m += len * vib.max(night);
                    if edge_char_builtin_active(g, e, CH_VIBRANT) {
                        vibrant_m += len;
                    }
                    if edge_char_builtin_active(g, e, CH_NIGHTLIFE) {
                        nightlife_m += len;
                    }
                }
            }
            let busy_m = summary.traffic.busy.meters;
            let unprotected_busy_m = summary.infra.unprotected_busy.meters;
            let moderate_m = summary.traffic.moderate.meters;
            let unsig_busy = summary.crossings.busy_unsignalized;
            let unsig_mod = summary.crossings.moderate_unsignalized;
            let penalty = 0.90 * busy_m
                + 0.60 * unprotected_busy_m
                + 0.30 * moderate_m
                + 0.70 * commercial_m
                + 100.0 * f64::from(unsig_busy)
                + 25.0 * f64::from(unsig_mod);
            let ref_scale = scale.base_distance_m.max(if mode == Mode::Walk { 250.0 } else { 500.0 });
            ObjectiveEval {
                raw_value: -penalty,
                score: score_from_penalty(penalty, ref_scale),
                optimal: penalty <= OBJECTIVE_EPS,
                metrics: ObjectiveMetrics {
                    busy_meters: Some(tenth(busy_m)),
                    unprotected_busy_meters: Some(tenth(unprotected_busy_m)),
                    moderate_meters: Some(tenth(moderate_m)),
                    vibrant_meters: Some(tenth(vibrant_m)),
                    nightlife_meters: Some(tenth(nightlife_m)),
                    unsignalized_busy_crossings: Some(unsig_busy),
                    unsignalized_moderate_crossings: Some(unsig_mod),
                    penalty: Some(tenth(penalty)),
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
    let mut out = match (mode, objective) {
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
            p.vibrant_factor = 1.0;
            p.char_factors[CH_VIBRANT] = log_lerp(1.15, 2.5, t).max(base.effective_vibrant_factor());
            p.char_factors[CH_CULTURE] = log_lerp(1.10, 2.5, t).max(base.char_factors[CH_CULTURE]);
            p.char_factors[CH_WATERFRONT] = log_lerp(1.20, 4.0, t).max(base.char_factors[CH_WATERFRONT]);
            p.char_max_boost = 4.0f32.max(base.char_max_boost);
            p.custom_char = base.custom_char.clone();
            p.sight_factor = log_lerp(1.20, 4.5, t).max(base.sight_factor);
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
        (Mode::Bike | Mode::Walk, Objective::Vibrant | Objective::Indie | Objective::Nightlife | Objective::Food | Objective::Waterfront) => {
            let ch = match objective {
                Objective::Vibrant => CH_VIBRANT,
                Objective::Indie => CH_INDIE,
                Objective::Nightlife => CH_NIGHTLIFE,
                Objective::Food => CH_FOOD,
                Objective::Waterfront => CH_WATERFRONT,
                _ => unreachable!(),
            };
            let mut p = base.clone();
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 8.0, t);
            if ch == CH_VIBRANT {
                let cur = base.effective_vibrant_factor();
                p.vibrant_factor = 1.0;
                p.char_factors[CH_VIBRANT] = log_lerp(1.20, 5.0, t).max(cur);
            } else {
                p.char_factors[ch] = log_lerp(1.20, 5.0, t).max(base.char_factors[ch]);
            }
            p.char_max_boost = 5.0;
            if mode == Mode::Walk && matches!(objective, Objective::Vibrant | Objective::Indie | Objective::Nightlife | Objective::Food) {
                p.vibrant_busy_factor = p.vibrant_busy_factor.max(0.85);
            }
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Bike | Mode::Walk, Objective::Culture) => {
            let mut p = base.clone();
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 8.0, t);
            p.char_factors[CH_CULTURE] = log_lerp(1.20, 5.0, t).max(base.char_factors[CH_CULTURE]);
            p.sight_factor = log_lerp(1.20, 4.5, t).max(base.sight_factor);
            p.char_max_boost = 5.0;
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Bike, Objective::Green) => {
            let mut p = Params::builtin("safer", None).expect("builtin safer");
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 8.0, t);
            p.park_factor = log_lerp(1.30, 5.0, t).max(base.park_factor);
            p.vibrant_factor = 1.0;
            p.class_dials[RoadClass::Cycleway as usize] = log_lerp(1.10, 2.2, t).max(base.class_dials[RoadClass::Cycleway as usize]);
            p.class_dials[RoadClass::Path as usize] = log_lerp(1.10, 2.0, t).max(base.class_dials[RoadClass::Path as usize]);
            p.busy_factor = log_lerp(0.85, 0.20, t).min(base.busy_factor);
            p.moderate_factor = log_lerp(0.95, 0.55, t).min(base.moderate_factor);
            p.protected_as_cycleway = true;
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Walk, Objective::Green) => {
            let mut p = Params::builtin("walk-chill", None).expect("builtin walk-chill");
            p.sides = base.sides;
            let di_start = f64::from(base.distance_influence).clamp(25.0, 300.0);
            p.distance_influence = log_lerp(di_start, 8.0, t);
            p.park_factor = log_lerp(1.30, 5.0, t).max(base.park_factor);
            p.vibrant_factor = 1.0;
            p.beside_busy_factor = log_lerp(0.70, 0.10, t).min(base.beside_busy_factor);
            p.vibrant_busy_factor = log_lerp(0.85, 0.35, t).min(base.vibrant_busy_factor);
            p.class_dials[RoadClass::Path as usize] = log_lerp(1.10, 2.0, t).max(base.class_dials[RoadClass::Path as usize]);
            p.class_dials[RoadClass::Footway as usize] = log_lerp(1.05, 1.6, t).max(base.class_dials[RoadClass::Footway as usize]);
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Bike, Objective::Quiet) => {
            let mut p = Params::builtin("safer", None).expect("builtin safer");
            let di_start = f64::from(base.distance_influence).clamp(60.0, 400.0);
            p.distance_influence = log_lerp(di_start, 15.0, t);
            p.busy_factor = log_lerp(0.70, 0.06, t).min(base.busy_factor);
            p.busy_grade = lerp(0.95, 0.80, t).min(base.busy_grade);
            p.moderate_factor = log_lerp(0.90, 0.40, t).min(base.moderate_factor);
            p.fast_road_factor = log_lerp(0.90, 0.20, t).min(base.fast_road_factor);
            p.cross_busy = lerp(20.0, 200.0, t15).max(base.cross_busy);
            p.cross_moderate = lerp(5.0, 25.0, t15).max(base.cross_moderate);
            p.vibrant_factor = 1.0;
            p.char_factors[CH_VIBRANT] = log_lerp(0.85, 0.25, t).min(base.effective_vibrant_factor());
            p.char_factors[CH_NIGHTLIFE] = log_lerp(0.85, 0.20, t).min(base.char_factors[CH_NIGHTLIFE]);
            p.protected_as_cycleway = true;
            p.detour_cap = 0.0;
            p.detour_extra_m = 0.0;
            p.hills = base.hills.clone();
            p.hills_strength = base.hills_strength;
            p.custom = true;
            apply_modifiers(&mut p, mode, modifiers, true);
            p
        }
        (Mode::Walk, Objective::Quiet) => {
            let mut p = Params::builtin("walk-chill", None).expect("builtin walk-chill");
            p.sides = base.sides;
            let di_start = f64::from(base.distance_influence).clamp(60.0, 400.0);
            p.distance_influence = log_lerp(di_start, 15.0, t);
            p.beside_busy_factor = log_lerp(0.60, 0.05, t).min(base.beside_busy_factor);
            p.vibrant_busy_factor = log_lerp(0.75, 0.20, t).min(base.vibrant_busy_factor);
            p.cross_busy = lerp(60.0, 260.0, t15).max(base.cross_busy.max(60.0));
            p.cross_moderate = lerp(20.0, 80.0, t15).max(base.cross_moderate.max(20.0));
            p.vibrant_factor = 1.0;
            p.char_factors[CH_VIBRANT] = log_lerp(0.85, 0.25, t).min(base.effective_vibrant_factor());
            p.char_factors[CH_NIGHTLIFE] = log_lerp(0.85, 0.20, t).min(base.char_factors[CH_NIGHTLIFE]);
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
            p.vibrant_factor = 1.0;
            p.char_factors[CH_VIBRANT] = log_lerp(1.15, 2.5, t).max(base.effective_vibrant_factor());
            p.char_factors[CH_CULTURE] = log_lerp(1.10, 2.5, t).max(base.char_factors[CH_CULTURE]);
            p.char_factors[CH_WATERFRONT] = log_lerp(1.20, 4.0, t).max(base.char_factors[CH_WATERFRONT]);
            p.char_max_boost = 4.0f32.max(base.char_max_boost);
            p.custom_char = base.custom_char.clone();
            p.sight_factor = log_lerp(1.20, 4.5, t).max(base.sight_factor);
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
    };
    if mode != Mode::Car {
        out.char_tod_weights = base.char_tod_weights;
    }
    out
}

#[inline]
fn interp_pos_factor(a: f32, b: f32, t: f64) -> f32 {
    if a > 0.0 && b > 0.0 {
        log_lerp(f64::from(a), f64::from(b), t)
    } else {
        lerp(f64::from(a), f64::from(b), t)
    }
}

/// Log-space interpolation between `base` (`alpha = 0.0`) and a custom
/// preference / character `target` (`alpha = 1.0`), ramping `distance_influence`
/// down so the sweep explores detours within the caller's duration budget.
pub fn params_for_custom_alpha(base: &Params, target: &Params, mode: Mode, modifiers: Modifiers, alpha: f64) -> Params {
    let t = alpha.clamp(0.0, 1.0);
    if t <= 0.0 {
        return base.clone();
    }
    let mut p = base.clone();
    p.custom = true;
    p.detour_cap = 0.0;
    p.detour_extra_m = 0.0;
    // When sweeping from a fastest-profile fallback toward a structurally richer
    // target (e.g. `direct` -> `safer` with `crossings`), carry the target's
    // structural routing flags so interpolated crossing/busy weights actually apply.
    if base.rules != target.rules {
        p.rules = target.rules.clone();
        p.protected_as_cycleway = target.protected_as_cycleway;
        p.bike_crossings = target.bike_crossings;
        p.crossing_signal_radius = target.crossing_signal_radius;
        p.cross_stop_all_factor = target.cross_stop_all_factor;
        p.cross_stop_approach_factor = target.cross_stop_approach_factor;
        p.quiet_unmarked_crossings = target.quiet_unmarked_crossings;
        p.places_vibrant = target.places_vibrant;
        p.busy_grade = lerp(f64::from(base.busy_grade), f64::from(target.busy_grade), t);
    }
    p.sidewalk_factor = interp_pos_factor(base.sidewalk_factor, target.sidewalk_factor, t);

    // Ramp distance_influence down so detours toward custom preferences are explored,
    // unless the caller explicitly tightened `detour` (`target.distance_influence > base.distance_influence`).
    if mode == Mode::Car {
        p.distance_influence = if base.distance_influence > 0.0 && target.distance_influence > 0.0 {
            log_lerp(f64::from(base.distance_influence), f64::from(target.distance_influence), t)
        } else {
            lerp(f64::from(base.distance_influence), f64::from(target.distance_influence), t)
        };
    } else {
        let di_start = f64::from(base.distance_influence).max(10.0);
        let di_end = if target.distance_influence > base.distance_influence {
            f64::from(target.distance_influence)
        } else {
            f64::from(target.distance_influence).clamp(5.0, 12.0)
        };
        p.distance_influence = log_lerp(di_start, di_end, t);
    }

    for i in 0..CLASS_DIALS {
        if base.class_dials[i] != target.class_dials[i] {
            p.class_dials[i] = interp_pos_factor(base.class_dials[i], target.class_dials[i], t);
        }
    }
    p.fast_road_factor = interp_pos_factor(base.fast_road_factor, target.fast_road_factor, t);
    p.park_factor = interp_pos_factor(base.park_factor, target.park_factor, t);
    p.sight_factor = interp_pos_factor(base.sight_factor, target.sight_factor, t);
    p.busy_factor = interp_pos_factor(base.busy_factor, target.busy_factor, t);
    p.moderate_factor = interp_pos_factor(base.moderate_factor, target.moderate_factor, t);
    p.beside_busy_factor = interp_pos_factor(base.beside_busy_factor, target.beside_busy_factor, t);
    p.vibrant_busy_factor = interp_pos_factor(base.vibrant_busy_factor, target.vibrant_busy_factor, t);
    p.footway_factor = interp_pos_factor(base.footway_factor, target.footway_factor, t);
    p.sidewalk_factor = interp_pos_factor(base.sidewalk_factor, target.sidewalk_factor, t);
    p.car_toll_priority = interp_pos_factor(base.car_toll_priority, target.car_toll_priority, t);
    p.car_ferry_priority = interp_pos_factor(base.car_ferry_priority, target.car_ferry_priority, t);
    p.alleycat_alley = interp_pos_factor(base.alleycat_alley, target.alleycat_alley, t);

    let base_vib = base.effective_vibrant_factor();
    let target_vib = target.effective_vibrant_factor();
    if base_vib != target_vib {
        p.vibrant_factor = 1.0;
        p.char_factors[CH_VIBRANT] = interp_pos_factor(base_vib, target_vib, t);
    }
    for i in 1..CHAR_CHANNELS {
        if base.char_factors[i] != target.char_factors[i] {
            p.char_factors[i] = interp_pos_factor(base.char_factors[i], target.char_factors[i], t);
        }
    }
    p.char_max_boost = lerp(f64::from(base.char_max_boost), f64::from(target.char_max_boost), t);

    if !base.custom_char.is_empty() || !target.custom_char.is_empty() {
        let mut names: Vec<&str> = base.custom_char.iter().chain(target.custom_char.iter()).map(|(k, _)| k.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let lookup = |list: &[(String, f32)], name: &str| list.iter().find(|(k, _)| k == name).map_or(1.0, |(_, f)| *f);
        p.custom_char = names
            .into_iter()
            .filter_map(|name| {
                let v = interp_pos_factor(lookup(&base.custom_char, name), lookup(&target.custom_char, name), t);
                (v != 1.0).then(|| (name.to_string(), v))
            })
            .collect();
    }

    p.right = interp_pos_factor(base.right, target.right, t);
    p.left = interp_pos_factor(base.left, target.left, t);
    p.sharp_extra = interp_pos_factor(base.sharp_extra, target.sharp_extra, t);
    p.left_across_busy = interp_pos_factor(base.left_across_busy, target.left_across_busy, t);
    p.left_across_busy_light = interp_pos_factor(base.left_across_busy_light, target.left_across_busy_light, t);
    p.enter_busy = interp_pos_factor(base.enter_busy, target.enter_busy, t);
    p.cross_busy = interp_pos_factor(base.cross_busy, target.cross_busy, t);
    p.cross_busy_light = interp_pos_factor(base.cross_busy_light, target.cross_busy_light, t);
    p.cross_moderate = interp_pos_factor(base.cross_moderate, target.cross_moderate, t);
    p.through_busy = interp_pos_factor(base.through_busy, target.through_busy, t);
    p.through_busy_light = interp_pos_factor(base.through_busy_light, target.through_busy_light, t);
    p.car_motorway_extra = lerp(f64::from(base.car_motorway_extra), f64::from(target.car_motorway_extra), t);
    p.car_trunk_extra = lerp(f64::from(base.car_trunk_extra), f64::from(target.car_trunk_extra), t);
    p.car_turn_extra = interp_pos_factor(base.car_turn_extra, target.car_turn_extra, t);
    p.car_turn_per_km = interp_pos_factor(base.car_turn_per_km, target.car_turn_per_km, t);
    p.car_turn_max = interp_pos_factor(base.car_turn_max, target.car_turn_max, t);
    p.car_bend_extra = interp_pos_factor(base.car_bend_extra, target.car_bend_extra, t);
    p.absent_side_factor = lerp(f64::from(base.absent_side_factor), f64::from(target.absent_side_factor), t);

    if target.hills != base.hills || target.hills_strength != base.hills_strength {
        if target.hills != "any" {
            let start_h = if base.hills == target.hills { f64::from(base.hills_strength) } else { 0.0 };
            p.hills = target.hills.clone();
            p.hills_strength = lerp(start_h, f64::from(target.hills_strength), t);
        } else {
            p.hills = base.hills.clone();
            p.hills_strength = lerp(f64::from(base.hills_strength), 0.0, t);
        }
    }

    apply_modifiers(&mut p, mode, modifiers, true);
    p
}

/// Deterministic preference utility in `[0, 1]` for a route candidate under
/// caller-supplied `preferences` and/or `character` channels (`target` relative
/// to `base`). Evaluated identically across all sweep candidates so Pareto
/// pruning guarantees strict monotonicity in `(duration, preferenceScore)`.
pub fn evaluate_custom_preferences(
    mode: Mode,
    base: &Params,
    target: &Params,
    legs: &[SummaryLeg<'_>],
    summary: &RouteSummary,
    scale: ObjectiveScale,
) -> ObjectiveEval {
    evaluate_custom_preferences_at(mode, base, target, legs, summary, scale, base.char_tod_weights.or(target.char_tod_weights))
}

/// Evaluates custom preference utility with an explicit optional time-of-day
/// weight vector so `.tt`-accelerated baselines and timed rungs stay consistent.
pub fn evaluate_custom_preferences_at(
    mode: Mode,
    base: &Params,
    target: &Params,
    legs: &[SummaryLeg<'_>],
    summary: &RouteSummary,
    scale: ObjectiveScale,
    tod_weights: Option<[f32; 4]>,
) -> ObjectiveEval {
    let mut total_m = 0.0f64;
    let mut char_weighted = [0.0f64; CHAR_CHANNELS];
    let mut char_active_m = [0.0f64; CHAR_CHANNELS];
    let mut park_m = 0.0f64;
    let mut sight_weighted = 0.0f64;
    let mut class_m = [0.0f64; CLASS_DIALS];
    let mut fast_m = 0.0f64;
    let mut busy_weighted = 0.0f64;
    let mut missing_sidewalk_m = 0.0f64;
    let mut toll_m = 0.0f64;
    let mut ferry_m = 0.0f64;

    // Collect union of custom character channel names that differ between base and target.
    let mut custom_dials: Vec<(&str, f64, f64)> = Vec::new(); // (name, log_weight, weighted_len)
    {
        let mut names: Vec<&str> = base.custom_char.iter().chain(target.custom_char.iter()).map(|(k, _)| k.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let lookup = |list: &[(String, f32)], name: &str| list.iter().find(|(k, _)| k == name).map_or(1.0, |(_, f)| *f);
        for name in names {
            let bf = f64::from(lookup(&base.custom_char, name));
            let tf = f64::from(lookup(&target.custom_char, name));
            if bf > 0.0 && tf > 0.0 && (tf / bf - 1.0).abs() > 1e-4 {
                custom_dials.push((name, (tf / bf).ln(), 0.0));
            }
        }
    }

    for leg in legs {
        let g = leg.g;
        for (piece_idx, piece) in leg.route.pieces.iter().enumerate() {
            let len = piece.len.max(0.0);
            if len == 0.0 {
                continue;
            }
            total_m += len;
            let e = (piece.de >> 1) as usize;
            let area = g.area(e);
            let w = g.way_of(piece.de);
            let inf = w.infra_for(piece.de & 1 == 1);

            if mode != Mode::Car {
                let tw = tod_weights.or(base.char_tod_weights).or(target.char_tod_weights);
                let umod = tod_urban_mod(g, e, tw, false);
                for b in 0..CHAR_CHANNELS {
                    let mult = if b == CH_WATERFRONT { 1.0 } else { umod };
                    char_weighted[b] += len * edge_char_builtin_score(g, e, b) * mult;
                    if edge_char_builtin_active(g, e, b) {
                        char_active_m[b] += len;
                    }
                }
                for (name, _, acc) in &mut custom_dials {
                    if let Some(slot) = g.char_channel_slot(name) {
                        *acc += len * f64::from(g.char_score(e, slot)) * umod;
                    }
                }
                if area & graph::AREA_PARK != 0 {
                    park_m += len;
                }
                let grade = graph::sight_grade(area);
                if grade > 0 {
                    sight_weighted += len * (f64::from(grade) / f64::from(graph::SIGHT_GRADES));
                }
            }

            let protected = mode == Mode::Bike && target.protected_as_cycleway && inf == kinds::INFRA_PROTECTED;
            let dial_idx = class_dial_index(&w, protected);
            class_m[dial_idx] += len;

            if mode == Mode::Bike && !protected && w.rc() != RoadClass::Cycleway {
                let fast_speed = w.maxspeed(piece.de & 1 == 1).is_some_and(|s| s >= 64.0);
                if fast_speed || w.lanes >= 4 {
                    fast_m += len;
                }
            }
            if mode == Mode::Walk && piece_missing_sidewalk(leg, piece_idx, piece) {
                missing_sidewalk_m += len;
            }
            if mode != Mode::Car {
                let lv = traffic_level_of(g, leg.m, &w, piece.de);
                if lv == kinds::BUSY {
                    busy_weighted += len;
                } else if lv == kinds::MODERATE {
                    busy_weighted += 0.5 * len;
                }
            } else if let Some(cw) = g.car_ways.get(g.edge_way(e) as usize) {
                if cw.flags & crate::car::CAR_TOLL != 0 {
                    toll_m += len;
                }
                if cw.flags & crate::car::CAR_FERRY != 0 {
                    ferry_m += len;
                }
            }
        }
    }

    struct DialAcc {
        total_w: f64,
        score_acc: f64,
        total_m: f64,
        ref_dist: f64,
    }
    impl DialAcc {
        #[inline]
        fn avoid_rational(x: f64, ref_s: f64) -> f64 {
            1.0 / (1.0 + x.max(0.0) / ref_s.max(1e-6))
        }
        #[inline]
        fn seek_rational(x: f64, ref_s: f64) -> f64 {
            let x = x.max(0.0);
            x / (x + ref_s.max(1e-6))
        }
        #[inline]
        fn add_score(&mut self, weight_mag: f64, dial_score: f64) {
            if !weight_mag.is_finite() || weight_mag <= 1e-4 {
                return;
            }
            self.total_w += weight_mag;
            self.score_acc += weight_mag * dial_score.clamp(0.0, 1.0);
        }
        // Seeking (`weight > 0`) maximizes length share in `[0, 1]`; avoiding
        // (`weight < 0`) penalizes absolute exposed meters against fixed baseline
        // `ref_dist` so extra quiet detour distance can never dilute avoidance.
        #[inline]
        fn add_meters(&mut self, weight: f64, exposed_m: f64) {
            if !weight.is_finite() || weight.abs() <= 1e-4 {
                return;
            }
            let s = if weight > 0.0 {
                if self.total_m > 0.0 {
                    (exposed_m / self.total_m).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            } else {
                Self::avoid_rational(exposed_m, self.ref_dist)
            };
            self.add_score(weight.abs(), s);
        }
        // Smooth non-saturating rational scoring for unbounded counts/ascent/sidewalk meters:
        // baseline sits near 0.5 (never prematurely optimal on seek dials), and every
        // reduction or increase registers smoothly at any magnitude.
        #[inline]
        fn add_rational(&mut self, weight: f64, val: f64, ref_s: f64) {
            if !weight.is_finite() || weight.abs() <= 1e-4 {
                return;
            }
            let s = if weight > 0.0 {
                Self::seek_rational(val, ref_s)
            } else {
                Self::avoid_rational(val, ref_s)
            };
            self.add_score(weight.abs(), s);
        }
    }

    let ref_dist = scale.base_distance_m.max(250.0);
    let mut acc = DialAcc {
        total_w: 0.0,
        score_acc: 0.0,
        total_m,
        ref_dist,
    };

    let mut metrics = ObjectiveMetrics::default();

    // Built-in character channels.
    if mode != Mode::Car {
        let ratios = [
            f64::from(target.effective_vibrant_factor()) / f64::from(base.effective_vibrant_factor()).max(1e-6),
            f64::from(target.char_factors[CH_INDIE]) / f64::from(base.char_factors[CH_INDIE]).max(1e-6),
            f64::from(target.char_factors[CH_NIGHTLIFE]) / f64::from(base.char_factors[CH_NIGHTLIFE]).max(1e-6),
            f64::from(target.char_factors[CH_FOOD]) / f64::from(base.char_factors[CH_FOOD]).max(1e-6),
            f64::from(target.char_factors[CH_CULTURE]) / f64::from(base.char_factors[CH_CULTURE]).max(1e-6),
            f64::from(target.char_factors[CH_WATERFRONT]) / f64::from(base.char_factors[CH_WATERFRONT]).max(1e-6),
        ];
        for (b, r) in ratios.into_iter().enumerate() {
            if r > 0.0 && (r - 1.0).abs() > 1e-4 {
                acc.add_meters(r.ln(), char_weighted[b]);
                match b {
                    CH_VIBRANT => metrics.vibrant_meters = Some(tenth(char_active_m[b])),
                    CH_INDIE => metrics.indie_meters = Some(tenth(char_active_m[b])),
                    CH_NIGHTLIFE => metrics.nightlife_meters = Some(tenth(char_active_m[b])),
                    CH_FOOD => metrics.food_meters = Some(tenth(char_active_m[b])),
                    CH_CULTURE => metrics.culture_meters = Some(tenth(char_active_m[b])),
                    CH_WATERFRONT => metrics.waterfront_meters = Some(tenth(char_active_m[b])),
                    _ => {}
                }
            }
        }
        for &(_, w, weighted) in &custom_dials {
            acc.add_meters(w, weighted);
        }
        let park_r = f64::from(target.park_factor) / f64::from(base.park_factor).max(1e-6);
        if park_r > 0.0 && (park_r - 1.0).abs() > 1e-4 {
            acc.add_meters(park_r.ln(), park_m);
            metrics.park_meters = Some(summary.parks.meters);
        }
        let sight_r = f64::from(target.sight_factor) / f64::from(base.sight_factor).max(1e-6);
        if sight_r > 0.0 && (sight_r - 1.0).abs() > 1e-4 {
            acc.add_meters(sight_r.ln(), sight_weighted);
        }
        let busy_r = if mode == Mode::Walk {
            f64::from(target.beside_busy_factor) / f64::from(base.beside_busy_factor).max(1e-6)
        } else {
            f64::from(target.busy_factor) / f64::from(base.busy_factor).max(1e-6)
        };
        if busy_r > 0.0 && (busy_r - 1.0).abs() > 1e-4 {
            acc.add_meters(busy_r.ln(), busy_weighted);
            metrics.busy_meters = Some(summary.traffic.busy.meters);
        }
        if mode == Mode::Bike {
            let fast_r = f64::from(target.fast_road_factor) / f64::from(base.fast_road_factor).max(1e-6);
            if fast_r > 0.0 && (fast_r - 1.0).abs() > 1e-4 {
                acc.add_meters(fast_r.ln(), fast_m);
                metrics.fast_road_meters = Some(tenth(fast_m));
            }
            // Scofflaw `alleys` preference scales `alleycat_alley` instead of `class_dials[ALLEY]`.
            if target.alleycat && base.alleycat && base.alleycat_alley > 0.0 && target.alleycat_alley > 0.0 {
                let alley_r = f64::from(target.alleycat_alley) / f64::from(base.alleycat_alley);
                if (alley_r - 1.0).abs() > 1e-4 {
                    acc.add_meters(alley_r.ln(), class_m[ALLEY]);
                }
            }
        }
        // Walk `sidewalks` preference scales `absent_side_factor = 1 + (base - 1) * pref`.
        if mode == Mode::Walk && base.absent_side_factor > 1.0 && target.absent_side_factor > 1.0 {
            let sw_r = f64::from(target.absent_side_factor - 1.0) / f64::from(base.absent_side_factor - 1.0);
            if sw_r > 0.0 && (sw_r - 1.0).abs() > 1e-4 {
                // Higher `sidewalks` preference (`sw_r > 1`) avoids missing-sidewalk meters (`weight < 0`).
                acc.add_rational(-sw_r.ln(), missing_sidewalk_m, ref_dist);
                metrics.missing_sidewalk_meters = Some(tenth(missing_sidewalk_m));
            }
        }
    } else {
        let toll_r = f64::from(target.car_toll_priority) / f64::from(base.car_toll_priority).max(1e-6);
        if toll_r > 0.0 && (toll_r - 1.0).abs() > 1e-4 {
            acc.add_meters(toll_r.ln(), toll_m);
        }
        let ferry_r = f64::from(target.car_ferry_priority) / f64::from(base.car_ferry_priority).max(1e-6);
        if ferry_r > 0.0 && (ferry_r - 1.0).abs() > 1e-4 {
            acc.add_meters(ferry_r.ln(), ferry_m);
        }
    }

    // Road-class dials aggregated by user preference family (so multi-class
    // preferences such as `paths` (5-7 classes), `residential` (4 classes), and
    // `primary` (2 classes) contribute once per preference instead of skewing
    // total weight and capping seek scores at 1/k).
    let mut covered = [false; CLASS_DIALS];
    for &pref_name in crate::preferences::class_preference_names(mode) {
        let members = crate::preferences::classes(pref_name, mode);
        if members.is_empty() {
            continue;
        }
        let mut family_ratio: Option<f64> = None;
        let mut uniform = true;
        for &rc in members {
            let i = rc as usize;
            covered[i] = true;
            let r = f64::from(target.class_dials[i]) / f64::from(base.class_dials[i]).max(1e-6);
            match family_ratio {
                None => family_ratio = Some(r),
                Some(prev) if (prev - r).abs() > 1e-4 => uniform = false,
                _ => {}
            }
        }
        if uniform {
            if let Some(r) = family_ratio
                && r > 0.0
                && (r - 1.0).abs() > 1e-4
            {
                let family_m: f64 = members.iter().map(|&rc| class_m[rc as usize]).sum();
                acc.add_meters(r.ln(), family_m);
            }
        } else {
            for &rc in members {
                let i = rc as usize;
                let r = f64::from(target.class_dials[i]) / f64::from(base.class_dials[i]).max(1e-6);
                if r > 0.0 && (r - 1.0).abs() > 1e-4 {
                    acc.add_meters(r.ln(), class_m[i]);
                }
            }
        }
    }
    // Score `ALLEY` and any remaining class dial slot modified outside standard families.
    for (i, &cm) in class_m.iter().enumerate() {
        if covered[i] {
            continue;
        }
        let r = f64::from(target.class_dials[i]) / f64::from(base.class_dials[i]).max(1e-6);
        if r > 0.0 && (r - 1.0).abs() > 1e-4 {
            acc.add_meters(r.ln(), cm);
        }
    }

    // Crossings dial (higher `crossings` pref -> lower `cross_busy` price).
    if mode != Mode::Car && base.cross_busy > 0.0 && target.cross_busy > 0.0 && (base.cross_busy / target.cross_busy - 1.0).abs() > 1e-4 {
        let r = f64::from(base.cross_busy) / f64::from(target.cross_busy);
        let x = f64::from(summary.crossings.busy_unsignalized) + 0.3 * f64::from(summary.crossings.moderate_unsignalized);
        let ref_c = (scale.base_distance_m / 500.0).max(2.0);
        acc.add_rational(r.ln(), x, ref_c);
        metrics.unsignalized_busy_crossings = Some(summary.crossings.busy_unsignalized);
    }

    // Turns dial (higher `turns` pref -> lower turn price).
    let turn_ratio = if mode == Mode::Car {
        if base.car_turn_extra > 0.0 && target.car_turn_extra > 0.0 {
            f64::from(base.car_turn_extra) / f64::from(target.car_turn_extra)
        } else if base.car_turn_per_km > 0.0 && target.car_turn_per_km > 0.0 {
            f64::from(base.car_turn_per_km) / f64::from(target.car_turn_per_km)
        } else {
            1.0
        }
    } else if mode == Mode::Bike && base.right > 0.0 && target.right > 0.0 {
        f64::from(base.right) / f64::from(target.right)
    } else {
        1.0
    };
    if turn_ratio > 0.0 && (turn_ratio - 1.0).abs() > 1e-4 {
        let ref_t = f64::from(scale.base_turns.max(4));
        acc.add_rational(turn_ratio.ln(), f64::from(summary.turns), ref_t);
        metrics.turns = Some(summary.turns);
    }

    // Hills dial.
    if target.hills != base.hills || (target.hills_strength - base.hills_strength).abs() > 1e-4 {
        let hill_w = match target.hills.as_str() {
            "avoid" => -f64::from(target.hills_strength).max(0.5),
            "seek" => f64::from(target.hills_strength).max(0.5),
            _ => 0.0,
        };
        if hill_w != 0.0 {
            let ref_a = scale.base_ascent_m.max(25.0);
            acc.add_rational(hill_w, summary.ascent, ref_a);
            metrics.ascent_meters = Some(summary.ascent);
        }
    }

    let u = if acc.total_w > 0.0 {
        (acc.score_acc / acc.total_w).clamp(0.0, 1.0)
    } else {
        0.0
    };
    metrics.preference_score = Some(round4(u));
    ObjectiveEval {
        raw_value: u,
        score: round2(u * 100.0),
        optimal: acc.total_w == 0.0 || u >= 1.0 - 1e-4,
        metrics,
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

    #[test]
    fn new_character_objectives_scenic_sights_and_custom_preferences() {
        use crate::test_support::attach_character;

        // Wire names and mode validation for all 8 new objectives + BudgetObjective::Custom.
        for (obj, name, is_pen) in [
            (Objective::Vibrant, "vibrant", false),
            (Objective::Indie, "indie", false),
            (Objective::Nightlife, "nightlife", false),
            (Objective::Food, "food", false),
            (Objective::Culture, "culture", false),
            (Objective::Green, "green", false),
            (Objective::Waterfront, "waterfront", false),
            (Objective::Quiet, "quiet", true),
        ] {
            assert_eq!(obj.as_str(), name);
            assert_eq!(obj.is_penalty(), is_pen, "{name}");
            assert!(obj.validate_for_mode(Mode::Bike).is_ok());
            assert!(obj.validate_for_mode(Mode::Walk).is_ok());
            assert!(obj.validate_for_mode(Mode::Car).is_err());
            assert_eq!(serde_json::to_string(&BudgetObjective::Named(obj)).unwrap(), format!("\"{name}\""));
        }
        assert_eq!(serde_json::to_string(&BudgetObjective::Custom).unwrap(), "\"custom\"");

        // Diamond graph: direct edge 0 (~1.1 km), scenic/character detour edges 1+2 (~1.7 km)
        // carrying parks, sights, all 6 character channels, and custom channel `street_art`.
        let nodes = [[0, 0], [100_000, 0], [50_000, 60_000]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
        }
        for &(a, b) in &[(0, 2), (2, 1)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.area = graph::AREA_PARK | (graph::SIGHT_GRADES << graph::AREA_SIGHT_SHIFT);
        }
        let mut g = net.build();
        attach_character(
            &mut g,
            &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art"],
            &[
                (0, &[15, 0, 15, 0, 0, 0, 0]), // direct arm is busy + commercial/nightlife
                (1, &[12, 14, 15, 13, 15, 15, 15]),
                (2, &[12, 14, 15, 13, 15, 15, 15]),
            ],
        );
        let idx = CrossingIndex::new(&g);
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 0, 1.0);
        let base_p = Params::builtin("direct", None).unwrap();
        let m_base = Metric::new(&g, base_p.clone());
        let r_direct = route::assemble(&g, &m_base, &Search::new(&g).route(&g, &m_base, &src, &dst).unwrap(), &src, &dst);
        let s_direct = summarize_route(&g, &m_base, &r_direct, &idx);
        let scale = ObjectiveScale::from_summary(&s_direct);

        // Route over the upper detour arm using a strongly scenic/green metric.
        let p_detour = params_for_alpha(&base_p, Mode::Bike, Modifiers::default(), Objective::Scenic, 1.0);
        let m_detour = Metric::new(&g, p_detour);
        let r_detour = route::assemble(&g, &m_detour, &Search::new(&g).route(&g, &m_detour, &src, &dst).unwrap(), &src, &dst);
        let s_detour = summarize_route(&g, &m_detour, &r_detour, &idx);
        assert!(r_detour.distance > r_direct.distance);

        let eval_pair = |obj: Objective| {
            let e0 = evaluate_objective(
                Mode::Bike,
                obj,
                &[SummaryLeg {
                    g: &g,
                    m: &m_base,
                    crossings: &idx,
                    route: &r_direct,
                }],
                &s_direct,
                scale,
            );
            let e1 = evaluate_objective(
                Mode::Bike,
                obj,
                &[SummaryLeg {
                    g: &g,
                    m: &m_detour,
                    crossings: &idx,
                    route: &r_detour,
                }],
                &s_detour,
                scale,
            );
            (e0, e1)
        };

        // Scenic must include sight_meters and waterfront_meters, and beat direct arm.
        let (sc0, sc1) = eval_pair(Objective::Scenic);
        assert!(sc1.score > sc0.score, "scenic: {sc0:?} vs {sc1:?}");
        assert!(sc1.metrics.sight_meters.unwrap_or(0.0) > 1000.0);
        assert!(sc1.metrics.waterfront_meters.unwrap_or(0.0) > 1000.0);

        for obj in [
            Objective::Indie,
            Objective::Food,
            Objective::Culture,
            Objective::Green,
            Objective::Waterfront,
            Objective::Quiet,
        ] {
            let (e0, e1) = eval_pair(obj);
            assert!(e1.score > e0.score, "{obj:?}: detour {e1:?} should beat busy direct {e0:?}");
        }

        // Custom preferences + custom `.char` interpolation & evaluation (`street_art: 4.0`).
        let mut target_p = base_p.clone();
        target_p.custom_char = vec![("street_art".into(), 4.0)];
        target_p.custom = true;
        let mid_p = params_for_custom_alpha(&base_p, &target_p, Mode::Bike, Modifiers::default(), 0.5);
        assert_eq!(mid_p.custom_char.len(), 1);
        assert!(
            (mid_p.custom_char[0].1 - 2.0).abs() < 1e-4,
            "log midpoint of 1..4 is 2: {:?}",
            mid_p.custom_char
        );
        let ce0 = evaluate_custom_preferences(
            Mode::Bike,
            &base_p,
            &target_p,
            &[SummaryLeg {
                g: &g,
                m: &m_base,
                crossings: &idx,
                route: &r_direct,
            }],
            &s_direct,
            scale,
        );
        let ce1 = evaluate_custom_preferences(
            Mode::Bike,
            &base_p,
            &target_p,
            &[SummaryLeg {
                g: &g,
                m: &m_detour,
                crossings: &idx,
                route: &r_detour,
            }],
            &s_detour,
            scale,
        );
        assert!(ce1.score > ce0.score, "custom street_art detour should outscore direct: {ce0:?} vs {ce1:?}");
        assert!(ce1.metrics.preference_score.unwrap() > ce0.metrics.preference_score.unwrap());
    }

    #[test]
    fn custom_preferences_scoring_avoids_detour_dilution_saturation_and_measures_sidewalks_and_alleys() {
        use crate::preferences::{Preferences, resolve};
        use crate::test_support::attach_character;

        // Build a graph with:
        // - edge 0: 500 m busy primary + maxed nightlife + missing sidewalks (no sidewalk flag)
        // - edge 1: 1000 m quiet residential (extra detour leg)
        // - edge 2: 200 m busy primary + maxed nightlife
        // - edge 3: 500 m service alley (`W3_ALLEY`)
        // - edge 4: 500 m footway/sidewalk (`W2_SIDEWALK`)
        let nodes = [[0, 0], [45_000, 0], [135_000, 0], [153_000, 0], [198_000, 0], [243_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.maxspeed_fwd = 60.0;
            e.way.maxspeed_bwd = 60.0;
        }
        {
            let e = net.edge(1, 2);
            e.way.road_class = RoadClass::Residential as u8;
            e.way.level = kinds::QUIET;
            e.way.flags2 |= graph::W2_SIDEWALK;
        }
        {
            let e = net.edge(2, 3);
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
        }
        {
            let e = net.edge(3, 4);
            e.way.road_class = RoadClass::Service as u8;
            e.way.level = kinds::QUIET;
            e.way.flags3 |= graph::W3_ALLEY;
        }
        {
            let e = net.edge(4, 5);
            e.way.road_class = RoadClass::Footway as u8;
            e.way.level = kinds::QUIET;
            e.way.flags2 |= graph::W2_SIDEWALK;
        }
        let mut g = net.build();
        attach_character(&mut g, &["vibrant", "nightlife"], &[(0, &[15, 15]), (2, &[15, 15])]);
        let idx = CrossingIndex::new(&g);

        let route_over = |m: &Metric<'_>, edges: &[u32]| -> (Route, RouteSummary) {
            let des: Vec<u32> = edges.iter().map(|&e| e * 2).collect();
            let src = at(&g, edges[0], 0.0);
            let dst = at(&g, *edges.last().unwrap(), 1.0);
            let r = route::assemble(
                &g,
                m,
                &crate::search::Found {
                    weight: 100.0,
                    des,
                    sides: Vec::new(),
                    same_edge: edges.len() == 1,
                    settled: 0,
                },
                &src,
                &dst,
            );
            let s = summarize_route(&g, m, &r, &idx);
            (r, s)
        };

        // (a) No detour dilution on avoidance dials (`busy: 0.2`, `nightlife: 0.2`):
        // Adding 1000 m of quiet street (edges [0, 1]) on top of edge 0 must NOT beat edge [0]!
        let base_bike = Params::builtin("direct", None).unwrap();
        let avoid_bike = Preferences::from_value(Mode::Bike, &serde_json::json!({"busy": 0.2, "nightlife": 0.2}))
            .unwrap()
            .apply(&base_bike, "direct")
            .unwrap();
        let m_bike = Metric::new(&g, base_bike.clone());
        let (r_busy, s_busy) = route_over(&m_bike, &[0]);
        let (r_diluted, s_diluted) = route_over(&m_bike, &[0, 1]);
        let (r_less_busy, s_less_busy) = route_over(&m_bike, &[2]);
        let scale = ObjectiveScale::from_summary(&s_busy);

        let eval_bike = |target: &Params, r: &Route, s: &RouteSummary| {
            evaluate_custom_preferences(
                Mode::Bike,
                &base_bike,
                target,
                &[SummaryLeg {
                    g: &g,
                    m: &m_bike,
                    crossings: &idx,
                    route: r,
                }],
                s,
                scale,
            )
        };
        let e_busy = eval_bike(&avoid_bike, &r_busy, &s_busy);
        let e_diluted = eval_bike(&avoid_bike, &r_diluted, &s_diluted);
        let e_less = eval_bike(&avoid_bike, &r_less_busy, &s_less_busy);
        assert!(
            (e_diluted.raw_value - e_busy.raw_value).abs() < 1e-9,
            "extra quiet detour must not dilute avoidance score: {} vs {}",
            e_diluted.raw_value,
            e_busy.raw_value
        );
        assert!(e_less.score > e_busy.score, "fewer busy/nightlife meters must strictly improve score");

        // (b) No premature `optimal = true` on `hills: 5` or `turns: 5`:
        let seek_hills = Preferences::from_value(Mode::Bike, &serde_json::json!({"hills": 5.0}))
            .unwrap()
            .apply(&base_bike, "direct")
            .unwrap();
        let seek_turns = Preferences::from_value(Mode::Bike, &serde_json::json!({"turns": 5.0}))
            .unwrap()
            .apply(&base_bike, "direct")
            .unwrap();
        let mut s_base_ht = s_busy.clone();
        s_base_ht.ascent = 80.0;
        s_base_ht.turns = 8;
        let ht_scale = ObjectiveScale::from_summary(&s_base_ht);
        let mut s_more_ht = s_base_ht.clone();
        s_more_ht.ascent = 200.0;
        s_more_ht.turns = 16;

        let leg = [SummaryLeg {
            g: &g,
            m: &m_bike,
            crossings: &idx,
            route: &r_busy,
        }];
        let eh_base = evaluate_custom_preferences(Mode::Bike, &base_bike, &seek_hills, &leg, &s_base_ht, ht_scale);
        let eh_more = evaluate_custom_preferences(Mode::Bike, &base_bike, &seek_hills, &leg, &s_more_ht, ht_scale);
        assert!(
            !eh_base.optimal && eh_base.score < 60.0,
            "hills:5 baseline must not short-circuit optimal: {eh_base:?}"
        );
        assert!(
            eh_more.score > eh_base.score,
            "more ascent must strictly outscore baseline: {eh_more:?} vs {eh_base:?}"
        );

        let et_base = evaluate_custom_preferences(Mode::Bike, &base_bike, &seek_turns, &leg, &s_base_ht, ht_scale);
        let et_more = evaluate_custom_preferences(Mode::Bike, &base_bike, &seek_turns, &leg, &s_more_ht, ht_scale);
        assert!(
            !et_base.optimal && et_base.score < 60.0,
            "turns:5 baseline must not short-circuit optimal: {et_base:?}"
        );
        assert!(
            et_more.score > et_base.score,
            "more turns must strictly outscore baseline: {et_more:?} vs {et_base:?}"
        );

        // (c) `crossings: 0.2` distinguishes 8 vs 3 unsignalized busy crossings without saturating:
        let base_safer = Params::builtin("safer", None).unwrap();
        let avoid_cross = Preferences::from_value(Mode::Bike, &serde_json::json!({"crossings": 0.2}))
            .unwrap()
            .apply(&base_safer, "safer")
            .unwrap();
        let mut s_8x = s_busy.clone();
        s_8x.crossings.busy_unsignalized = 8;
        let mut s_3x = s_busy.clone();
        s_3x.crossings.busy_unsignalized = 3;
        let ec_8 = evaluate_custom_preferences(Mode::Bike, &base_safer, &avoid_cross, &leg, &s_8x, scale);
        let ec_3 = evaluate_custom_preferences(Mode::Bike, &base_safer, &avoid_cross, &leg, &s_3x, scale);
        assert!(ec_3.score > ec_8.score + 5.0, "3 crossings must clearly beat 8 crossings: {ec_3:?} vs {ec_8:?}");

        // (d) Walk `sidewalks: 5` rewards dropping missing-sidewalk meters, and Scofflaw `alleys: 4` rewards alleys:
        let base_walk = Params::builtin("walk-direct", None).unwrap();
        let pref_sw = resolve("walk", Some("direct"), Some(&serde_json::json!({"sidewalks": 5.0})), Modifiers::default())
            .unwrap()
            .params;
        let m_walk = Metric::new(&g, base_walk.clone());
        let (rw_nosw, sw_nosw) = route_over(&m_walk, &[0]); // busy road with no sidewalk -> missing_sidewalk_m > 400
        let (rw_sw, sw_sw) = route_over(&m_walk, &[4]); // footway with sidewalk -> missing_sidewalk_m == 0
        let w_scale = ObjectiveScale::from_summary(&sw_nosw);
        let ew_nosw = evaluate_custom_preferences(
            Mode::Walk,
            &base_walk,
            &pref_sw,
            &[SummaryLeg {
                g: &g,
                m: &m_walk,
                crossings: &idx,
                route: &rw_nosw,
            }],
            &sw_nosw,
            w_scale,
        );
        let ew_sw = evaluate_custom_preferences(
            Mode::Walk,
            &base_walk,
            &pref_sw,
            &[SummaryLeg {
                g: &g,
                m: &m_walk,
                crossings: &idx,
                route: &rw_sw,
            }],
            &sw_sw,
            w_scale,
        );
        assert!(ew_nosw.metrics.missing_sidewalk_meters.unwrap() > 400.0);
        assert_eq!(ew_sw.metrics.missing_sidewalk_meters.unwrap(), 0.0);
        assert!(
            ew_sw.score > ew_nosw.score + 20.0,
            "sidewalks:5 must reward sidewalk route: {ew_sw:?} vs {ew_nosw:?}"
        );

        let base_scoff = Params::builtin("scofflaw", None).unwrap();
        let pref_alley = resolve("bike", Some("scofflaw"), Some(&serde_json::json!({"alleys": 4.0})), Modifiers::default())
            .unwrap()
            .params;
        let m_scoff = Metric::new(&g, base_scoff.clone());
        let (rs_road, ss_road) = route_over(&m_scoff, &[1]);
        let (rs_alley, ss_alley) = route_over(&m_scoff, &[3]);
        let es_road = evaluate_custom_preferences(
            Mode::Bike,
            &base_scoff,
            &pref_alley,
            &[SummaryLeg {
                g: &g,
                m: &m_scoff,
                crossings: &idx,
                route: &rs_road,
            }],
            &ss_road,
            scale,
        );
        let es_alley = evaluate_custom_preferences(
            Mode::Bike,
            &base_scoff,
            &pref_alley,
            &[SummaryLeg {
                g: &g,
                m: &m_scoff,
                crossings: &idx,
                route: &rs_alley,
            }],
            &ss_alley,
            scale,
        );
        assert!(
            es_alley.score > es_road.score + 50.0,
            "scofflaw alleys:4 must reward alley route: {es_alley:?} vs {es_road:?}"
        );

        // (e) Structural flag preservation when sweeping from `direct` fallback toward `safer` target:
        let mid = params_for_custom_alpha(&base_bike, &avoid_cross, Mode::Bike, Modifiers::default(), 0.5);
        assert_eq!(mid.rules, "safer");
        assert!(mid.bike_crossings);
        assert!(mid.protected_as_cycleway);
        assert_eq!(mid.crossing_signal_radius, base_safer.crossing_signal_radius);
    }

    #[test]
    fn custom_preferences_aggregates_multi_class_families_without_skew() {
        use crate::preferences::Preferences;
        use crate::test_support::attach_character;

        // Edges:
        // 0: 500 m Footway (waterfront=0)
        // 1: 500 m Path (waterfront=0)
        // 2: 500 m Secondary road (waterfront=15)
        // 3: 500 m Residential road
        // 4: 1500 m Footway (3x ref_dist to test avoidance drop below 50)
        let nodes = [[0, 0], [45_000, 0], [90_000, 0], [135_000, 0], [180_000, 0], [315_000, 0]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.road_class = RoadClass::Footway as u8;
        net.edge(1, 2).way.road_class = RoadClass::Path as u8;
        net.edge(2, 3).way.road_class = RoadClass::Secondary as u8;
        net.edge(3, 4).way.road_class = RoadClass::Residential as u8;
        net.edge(4, 5).way.road_class = RoadClass::Footway as u8;
        let mut g = net.build();
        attach_character(&mut g, &["waterfront"], &[(2, &[15])]);
        let idx = CrossingIndex::new(&g);

        let route_over = |m: &Metric<'_>, edges: &[u32]| -> (Route, RouteSummary) {
            let des: Vec<u32> = edges.iter().map(|&e| e * 2).collect();
            let src = at(&g, edges[0], 0.0);
            let dst = at(&g, *edges.last().unwrap(), 1.0);
            let r = route::assemble(
                &g,
                m,
                &crate::search::Found {
                    weight: 100.0,
                    des,
                    sides: Vec::new(),
                    same_edge: edges.len() == 1,
                    settled: 0,
                },
                &src,
                &dst,
            );
            let s = summarize_route(&g, m, &r, &idx);
            (r, s)
        };

        let base_walk = Params::builtin("walk-direct", None).unwrap();
        let m_walk = Metric::new(&g, base_walk.clone());
        let (r_foot, s_foot) = route_over(&m_walk, &[0]);
        let (r_mixed_paths, s_mixed_paths) = route_over(&m_walk, &[0, 1]);
        let (r_wf_road, s_wf_road) = route_over(&m_walk, &[2]);
        let (r_long_foot, s_long_foot) = route_over(&m_walk, &[4]);
        let scale = ObjectiveScale::from_summary(&s_foot);

        let eval_walk = |prefs: serde_json::Value, r: &Route, s: &RouteSummary| {
            let target = Preferences::from_value(Mode::Walk, &prefs).unwrap().apply(&base_walk, "direct").unwrap();
            evaluate_custom_preferences(
                Mode::Walk,
                &base_walk,
                &target,
                &[SummaryLeg {
                    g: &g,
                    m: &m_walk,
                    crossings: &idx,
                    route: r,
                }],
                s,
                scale,
            )
        };

        // 1. Walk `paths: 5.0` reaches 100.0 and `optimal = true` on 100% Footway and mixed Footway+Path!
        let seek_foot = eval_walk(serde_json::json!({"paths": 5.0}), &r_foot, &s_foot);
        assert_eq!(seek_foot.score, 100.0, "{seek_foot:?}");
        assert!(seek_foot.optimal, "{seek_foot:?}");
        let seek_mixed = eval_walk(serde_json::json!({"paths": 5.0}), &r_mixed_paths, &s_mixed_paths);
        assert_eq!(seek_mixed.score, 100.0, "{seek_mixed:?}");
        assert!(seek_mixed.optimal, "{seek_mixed:?}");

        // 2. Walk `paths: 0.2` on 100% Footway scores 50.0 (avoid_rational(ref_dist, ref_dist) = 0.5),
        // matching single-class `secondary: 0.2` on 100% Secondary (NOT inflated to 92.86 by 6 empty subclasses!).
        let avoid_foot = eval_walk(serde_json::json!({"paths": 0.2}), &r_foot, &s_foot);
        let avoid_sec = eval_walk(serde_json::json!({"secondary": 0.2}), &r_wf_road, &s_wf_road);
        assert!(
            (avoid_foot.score - 50.0).abs() < 0.05,
            "100%-footway paths:0.2 must match single-class avoidance (50.0), got {avoid_foot:?}"
        );
        assert!((avoid_foot.score - avoid_sec.score).abs() < 0.05, "{avoid_foot:?} vs {avoid_sec:?}");
        // 0% path route achieves 100.0; 3x ref_dist footway route drops to 25.0.
        let avoid_none = eval_walk(serde_json::json!({"paths": 0.2}), &r_wf_road, &s_wf_road);
        assert_eq!(avoid_none.score, 100.0, "{avoid_none:?}");
        let avoid_long = eval_walk(serde_json::json!({"paths": 0.2}), &r_long_foot, &s_long_foot);
        assert!(avoid_long.score < 30.0, "3x footway exposure should score ~25, got {avoid_long:?}");

        // 3. Equal weights `{"paths": 5.0, "waterfront": 5.0}` give exact 1:1 weighting (50.0 each, not 7:1!).
        let combo_path_only = eval_walk(serde_json::json!({"paths": 5.0, "waterfront": 5.0}), &r_foot, &s_foot);
        let combo_wf_only = eval_walk(serde_json::json!({"paths": 5.0, "waterfront": 5.0}), &r_wf_road, &s_wf_road);
        assert!((combo_path_only.score - 50.0).abs() < 0.05, "{combo_path_only:?}");
        assert!((combo_wf_only.score - 50.0).abs() < 0.05, "{combo_wf_only:?}");

        // 4. Multi-class `residential: 5.0` reaches 100.0 on bike and car as well.
        let base_car = Params::builtin("car", None).unwrap();
        let m_car = Metric::new(&g, base_car.clone());
        let (r_res, s_res) = route_over(&m_car, &[3]);
        let target_car_res = Preferences::from_value(Mode::Car, &serde_json::json!({"residential": 5.0}))
            .unwrap()
            .apply(&base_car, "fastest")
            .unwrap();
        let ev_car = evaluate_custom_preferences(
            Mode::Car,
            &base_car,
            &target_car_res,
            &[SummaryLeg {
                g: &g,
                m: &m_car,
                crossings: &idx,
                route: &r_res,
            }],
            &s_res,
            ObjectiveScale::from_summary(&s_res),
        );
        assert_eq!(ev_car.score, 100.0, "{ev_car:?}");
        assert!(ev_car.optimal, "{ev_car:?}");
    }
}
