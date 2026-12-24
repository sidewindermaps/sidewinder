//! Budget-constrained routing (`POST /v1/route` with `budget`) and Pareto
//! trade-off frontier sweeps (`POST /v1/tradeoffs`).
//!
//! Both surfaces share one approximate Pareto sweep engine: evaluate the
//! baseline route (`direct` for bike/walk, `fastest` for car) to establish
//! exact duration and objective reference scales, sweep a curated ladder of
//! parameterized profiles (`tradeoffs::LADDER_ALPHAS`) with optional
//! binary-search refinement near the duration ceiling, measure every candidate
//! on the unpacked route, and strictly prune duplicates and dominated options.

use crate::admission::{JsonBytes, before_search, queue_started, run_within_limits_bytes};
use crate::cues::{Cue, Cues};
use crate::customizer::CustomizeAccess;
use crate::gates::Capability;
use crate::route::RouteBody;
use crate::shape::{Attribution, GeometryFormat, Leg, RouteAnswer, ShapeOptions, ShapedMeta, shape_legs_full, summary_for_tradeoff};
use crate::{App, Avoid, DISCONNECTED_MAPS, Map, Problem, QUEUE_WAIT, Waypoint, cues, gates, pass_by, profiles, refs, street};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sidewinder_core::compare::{self, RouteComparison};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::plan;
use sidewinder_core::preferences::{Mode, Modifiers, Resolved};
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, Snap};
use sidewinder_core::summary::{RouteSummary, SummaryLeg};
use sidewinder_core::tradeoffs::{
    BudgetObjective, LADDER_ALPHAS, Objective, ObjectiveEval, ObjectiveMetrics, ObjectiveScale, ParetoEntry, downsample_frontier,
    evaluate_custom_preferences_at, evaluate_objective_at, params_for_alpha, params_for_custom_alpha, prune_pareto, route_edge_signature,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

const MAX_EXTRA_DURATION_S: f64 = 7200.0;
const MIN_MAX_DURATION_S: f64 = 1.0;
const MAX_MAX_DURATION_S: f64 = 86400.0;
const DEFAULT_MAX_OPTIONS: usize = 5;
const MIN_OPTIONS: usize = 2;
const MAX_OPTIONS: usize = 6;
const DEFAULT_FRONTIER_MIN_EXTRA_S: f64 = 60.0;
const DEFAULT_FRONTIER_MAX_EXTRA_S: f64 = 600.0;

#[inline]
fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
}

#[inline]
fn floor_tenth(x: f64) -> f64 {
    ((x + 1e-9) * 10.0).floor() / 10.0 + 0.0
}

fn default_true() -> bool {
    true
}

/// Deserializes an optional field while rejecting explicit JSON `null` values
/// with a `400 bad_request`.
pub(crate) fn optional_some<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Duration-budget constraint for `POST /v1/route`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BudgetRequest {
    /// Baseline profile id (defaults to `"direct"` for bike/walk, `"fastest"` for car).
    #[serde(default, deserialize_with = "optional_some")]
    pub relative_to: Option<String>,
    /// Allowed extra duration above the baseline route, in seconds (`0..=7200`).
    #[serde(default, deserialize_with = "optional_some")]
    pub extra_duration: Option<f64>,
    /// Absolute duration ceiling, in seconds (`1..=86400`).
    #[serde(default, deserialize_with = "optional_some")]
    pub max_duration: Option<f64>,
    /// Include structured `baselineComparison` against the baseline route (default `true`).
    #[serde(default = "default_true")]
    pub compare_baseline: bool,
}

impl BudgetRequest {
    pub fn validate(&self) -> Result<(), Problem> {
        if self.extra_duration.is_none() && self.max_duration.is_none() {
            return Err(Problem::bad("budget requires extraDuration, maxDuration, or both."));
        }
        if let Some(extra) = self.extra_duration
            && (!extra.is_finite() || !(0.0..=MAX_EXTRA_DURATION_S).contains(&extra))
        {
            return Err(Problem::bad(format!(
                "budget.extraDuration must be a finite number from 0 to {MAX_EXTRA_DURATION_S} seconds."
            )));
        }
        if let Some(max_d) = self.max_duration
            && (!max_d.is_finite() || !(MIN_MAX_DURATION_S..=MAX_MAX_DURATION_S).contains(&max_d))
        {
            return Err(Problem::bad(format!(
                "budget.maxDuration must be a finite number from {MIN_MAX_DURATION_S} to {MAX_MAX_DURATION_S} seconds."
            )));
        }
        Ok(())
    }
}

/// Metadata attached to `POST /v1/route` responses when `budget` is requested.
/// Fields follow ASCII camelCase order.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetMeta {
    pub baseline_duration: f64,
    pub baseline_objective_score: f64,
    pub budget_duration: f64,
    pub evaluated: usize,
    pub extra_duration: f64,
    pub frontier_size: usize,
    pub metrics: ObjectiveMetrics,
    pub objective_score: f64,
    pub optimize: BudgetObjective,
    pub relative_to: String,
}

/// Target swept by `sweep_pareto`: either a named `Objective` or a caller's
/// custom `preferences` / `character` profile interpolated from the baseline.
#[derive(Clone, Debug)]
pub(crate) enum SweepGoal {
    Named(Objective),
    Custom { target: Box<Resolved> },
}

impl SweepGoal {
    pub(crate) fn budget_objective(&self) -> BudgetObjective {
        match self {
            Self::Named(obj) => BudgetObjective::Named(*obj),
            Self::Custom { .. } => BudgetObjective::Custom,
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        self.budget_objective().as_str()
    }
}

/// Validated budget specification for `POST /v1/route` with `budget`.
pub(crate) struct RouteBudgetSpec {
    pub(crate) goal: SweepGoal,
    pub(crate) base_resolved: Resolved,
    pub(crate) custom_char: Vec<(String, i32)>,
}

impl RouteBudgetSpec {
    pub(crate) fn echo_resolved(&self) -> &Resolved {
        match &self.goal {
            SweepGoal::Named(_) => &self.base_resolved,
            SweepGoal::Custom { target } => target,
        }
    }
}

/// Request body for `POST /v1/tradeoffs`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TradeoffsBody {
    pub waypoints: Vec<Waypoint>,
    #[serde(default, deserialize_with = "optional_some")]
    pub optimize: Option<Objective>,
    #[serde(default, deserialize_with = "optional_some")]
    pub relative_to: Option<String>,
    #[serde(default, deserialize_with = "optional_some")]
    pub max_extra_duration: Option<f64>,
    #[serde(default, deserialize_with = "optional_some")]
    pub max_duration: Option<f64>,
    #[serde(default, deserialize_with = "optional_some")]
    pub max_options: Option<usize>,
    #[serde(default, deserialize_with = "optional_some")]
    pub sides: Option<bool>,
    #[serde(default, deserialize_with = "optional_some")]
    pub at: Option<String>,
    #[serde(default)]
    pub avoid: Avoid,
    #[serde(default)]
    pub park_names: bool,
    #[serde(default)]
    pub ramp_crossings: bool,
    #[serde(default)]
    pub geometry: GeometryFormat,
    #[serde(default = "default_true")]
    pub steps: bool,
    #[serde(default = "default_true")]
    pub classes: bool,
    #[serde(default = "default_true")]
    pub infra: bool,
    #[serde(default = "default_true")]
    pub crossings: bool,
    #[serde(default = "default_true")]
    pub summary: bool,
    #[serde(default)]
    pub explain: bool,
    #[serde(default)]
    pub cues: Vec<Cue>,
    /// Resolved baseline street choice (set by `tradeoffs::read`).
    #[serde(skip)]
    pub street: Option<Resolved>,
    /// Resolved sweep goal (`Named` or custom `character`, set by `tradeoffs::read`).
    #[serde(skip)]
    pub(crate) goal: Option<SweepGoal>,
    /// Validated custom `.char` channels requested on `/v1/tradeoffs`.
    #[serde(skip)]
    pub(crate) custom_char: Vec<(String, i32)>,
    #[serde(skip)]
    pub customize: CustomizeAccess,
    #[serde(skip)]
    pub customize_tt: CustomizeAccess,
}

impl TradeoffsBody {
    pub fn street(&self) -> &Resolved {
        street::of(&self.street)
    }

    pub(crate) fn goal(&self) -> &SweepGoal {
        self.goal.as_ref().expect("tradeoffs body read via tradeoffs::read")
    }
}

/// Parse and strictly validate a `POST /v1/tradeoffs` JSON body.
pub fn read(body: Value) -> Result<TradeoffsBody, Problem> {
    read_tuned(body, None)
}

pub(crate) fn read_tuned(body: Value, walk: Option<&HashMap<String, Params>>) -> Result<TradeoffsBody, Problem> {
    let Value::Object(mut v) = body else {
        return Err(Problem::bad("Couldn't read that request: it isn't a JSON object."));
    };
    let mode = match v.remove("mode") {
        None => "bike".to_string(),
        Some(Value::String(m)) => m,
        Some(_) => return Err(Problem::bad("mode is bike, walk or car.")),
    };
    let Some(pref_mode) = Mode::from_name(&mode) else {
        return Err(Problem::bad(format!("There's no {mode} mode.")));
    };
    let modifiers = match v.remove("modifiers") {
        None => Modifiers::default(),
        Some(Value::Null) => return Err(Problem::bad("modifiers is an object, like {\"newRider\": true}.")),
        Some(raw) => street::modifiers(Some(raw))?,
    };
    modifiers.validate(&mode).map_err(Problem::bad)?;
    let raw_character = v.remove("character");
    let character_sent = raw_character.is_some();
    let custom_char = match raw_character {
        None => Vec::new(),
        Some(raw) => street::parse_character(Some(raw), true)?,
    };
    if character_sent && pref_mode == Mode::Car {
        return Err(Problem::bad("character is for trips by bike and on foot."));
    }

    let mut parsed: TradeoffsBody = street::fields(Value::Object(v), "tradeoffs")?;
    if parsed.optimize.is_some() && character_sent {
        return Err(Problem::bad("tradeoffs with custom character cannot be combined with optimize."));
    }
    if parsed.optimize.is_none() && !custom_char.iter().any(|(_, k)| *k != 0) {
        return Err(Problem::bad(
            "A tradeoffs request requires optimize or at least one non-neutral character channel (not 1.0).",
        ));
    }
    if let Some(opt) = parsed.optimize {
        opt.validate_for_mode(pref_mode).map_err(Problem::bad)?;
    }
    if let Some(extra) = parsed.max_extra_duration
        && (!extra.is_finite() || !(0.0..=MAX_EXTRA_DURATION_S).contains(&extra))
    {
        return Err(Problem::bad(format!(
            "maxExtraDuration must be a finite number from 0 to {MAX_EXTRA_DURATION_S} seconds."
        )));
    }
    if let Some(max_d) = parsed.max_duration
        && (!max_d.is_finite() || !(MIN_MAX_DURATION_S..=MAX_MAX_DURATION_S).contains(&max_d))
    {
        return Err(Problem::bad(format!(
            "maxDuration must be a finite number from {MIN_MAX_DURATION_S} to {MAX_MAX_DURATION_S} seconds."
        )));
    }
    if let Some(max_opts) = parsed.max_options
        && !(MIN_OPTIONS..=MAX_OPTIONS).contains(&max_opts)
    {
        return Err(Problem::bad(format!("maxOptions must be an integer from {MIN_OPTIONS} to {MAX_OPTIONS}.")));
    }

    let baseline_profile = parsed.relative_to.as_deref().unwrap_or_else(|| Objective::default_baseline_profile(pref_mode));
    let resolved = street::resolve(&mode, baseline_profile, None, modifiers, street::Endpoint::Tradeoffs, walk)?;
    if resolved.params.alleycat
        && parsed.optimize.is_some_and(|opt| {
            matches!(
                opt,
                Objective::Vibrant | Objective::Indie | Objective::Nightlife | Objective::Food | Objective::Culture | Objective::Waterfront
            )
        })
    {
        return Err(Problem::bad(
            "Scofflaw doesn't support character optimization objectives; use direct, safer, explore or blank as relativeTo.",
        ));
    }
    if parsed.sides == Some(true) && !resolved.params.foot {
        return Err(Problem::bad("Sides is a walking setting."));
    }
    street::parse_at_param(parsed.at.as_deref(), pref_mode == Mode::Car)?;
    let goal = match parsed.optimize {
        Some(opt) => SweepGoal::Named(opt),
        None => {
            let mut target = resolved.clone();
            target.apply_custom_character(custom_char.clone()).map_err(Problem::bad)?;
            SweepGoal::Custom { target: Box::new(target) }
        }
    };
    parsed.street = Some(resolved);
    parsed.goal = Some(goal);
    parsed.custom_char = custom_char;
    Ok(parsed)
}

/// Validates `optimize` / `budget` on `POST /v1/route` and resolves the baseline spec.
pub(crate) fn validate_route_budget(body: &RouteBody, walk: Option<&HashMap<String, Params>>) -> Result<Option<RouteBudgetSpec>, Problem> {
    match (&body.optimize, &body.budget) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(Problem::bad("optimize on /v1/route requires budget (or use POST /v1/tradeoffs).")),
        (opt, Some(budget)) => {
            budget.validate()?;
            if body.explicit_profile {
                return Err(Problem::bad("budget cannot be combined with profile; send budget.relativeTo instead."));
            }
            if body.pass_places.is_some() {
                return Err(Problem::bad("budget cannot be combined with passPlaces."));
            }
            let st = body.street();
            let has_custom_input = !st.preferences.is_empty() || st.has_non_neutral_character();
            if opt.is_some() && has_custom_input {
                return Err(Problem::bad("budget with custom preferences/character cannot be combined with optimize."));
            }
            let only_detour = !st.preferences.is_empty() && st.preferences.names().iter().all(|&n| n == "detour" || st.preferences.step(n) == 0);
            if opt.is_none() && only_detour && !st.has_non_neutral_character() {
                return Err(Problem::bad(
                    "budget controls detour allowance via extraDuration/maxDuration; include another preference, character channel, or optimize objective.",
                ));
            }
            let mode = Mode::of(&st.params);
            let baseline_profile = budget.relative_to.as_deref().unwrap_or_else(|| Objective::default_baseline_profile(mode));
            let base_resolved = street::resolve(mode.as_str(), baseline_profile, None, st.modifiers, street::Endpoint::Route, walk)?;
            let goal = if opt.is_none() && has_custom_input {
                let mut target = street::resolve_with_preferences(
                    mode.as_str(),
                    baseline_profile,
                    st.preferences.clone(),
                    st.modifiers,
                    street::Endpoint::Route,
                    walk,
                )?;
                if !st.custom_char.is_empty() {
                    target.apply_custom_character(st.custom_char.clone()).map_err(Problem::bad)?;
                }
                SweepGoal::Custom { target: Box::new(target) }
            } else {
                let objective = opt.unwrap_or_else(|| Objective::default_for_mode(mode));
                objective.validate_for_mode(mode).map_err(Problem::bad)?;
                if base_resolved.params.alleycat
                    && matches!(
                        objective,
                        Objective::Vibrant | Objective::Indie | Objective::Nightlife | Objective::Food | Objective::Culture | Objective::Waterfront
                    )
                {
                    return Err(Problem::bad(
                        "Scofflaw doesn't support character optimization objectives; use direct, safer, explore or blank as budget.relativeTo.",
                    ));
                }
                SweepGoal::Named(objective)
            };
            Ok(Some(RouteBudgetSpec {
                goal,
                base_resolved,
                custom_char: st.custom_char.clone(),
            }))
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TradeoffOption<'a> {
    comparison: RouteComparison,
    extra_duration: f64,
    metrics: ObjectiveMetrics,
    objective_score: f64,
    #[serde(flatten)]
    route: RouteAnswer<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TradeoffsAnswer<'a> {
    attribution: Attribution,
    baseline: RouteAnswer<'a>,
    meta: ShapedMeta<'a>,
    optimize: BudgetObjective,
    options: Vec<TradeoffOption<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refs: Option<&'a [Value]>,
    relative_to: &'a str,
}

struct RoutedCandidate {
    params: Params,
    routes: Vec<Route>,
    metrics: Vec<Arc<Metric<'static>>>,
    outcomes: Vec<Vec<pass_by::Outcome>>,
    resolved_avoid: HashMap<usize, crate::avoid::Resolved>,
    summary: RouteSummary,
    raw_duration: f64,
    settled: usize,
    cap_skipped: bool,
}

struct CandidateRun {
    candidate: RoutedCandidate,
    initial_ends: Vec<(Snap, Snap)>,
    relocated_island: bool,
}

#[derive(Clone, Copy)]
struct ReuseContext<'a> {
    base_params: &'a Params,
    ends: &'a [(Snap, Snap)],
    avoid: &'a HashMap<usize, crate::avoid::Resolved>,
}

struct SweepResult {
    baseline: RoutedCandidate,
    baseline_eval: ObjectiveEval,
    frontier: Vec<ParetoEntry<RoutedCandidate>>,
    evaluated: usize,
    total_settled: usize,
    any_cap_skipped: bool,
    budget_duration: f64,
}

fn make_legs<'a>(plan: &[&'a Map], cand: &'a RoutedCandidate) -> Vec<Leg<'a>> {
    plan.iter()
        .zip(&cand.metrics)
        .zip(&cand.routes)
        .map(|((map, m), route)| Leg {
            g: map.g,
            m: m.as_ref(),
            crossings: &map.crossings,
            route,
        })
        .collect()
}

fn to_summary_legs<'a>(legs: &[Leg<'a>]) -> Vec<SummaryLeg<'a>> {
    legs.iter()
        .map(|l| SummaryLeg {
            g: l.g,
            m: l.m,
            crossings: l.crossings,
            route: l.route,
        })
        .collect()
}

fn seam_gaps(routes: &[Route]) -> (f64, f64) {
    let mut gap_m = 0.0;
    for w in routes.windows(2) {
        if let (Some(&a), Some(&b)) = (w[0].coords.last(), w[1].coords.first())
            && a != b
        {
            gap_m += graph::haversine(a, b);
        }
    }
    (gap_m, gap_m / 1.4)
}

fn notify_customizer(
    customize: CustomizeAccess,
    map: &Map,
    p: &Params,
    internal_hit_recorded: &mut Vec<*const Map>,
    public_hit_recorded: &mut Vec<*const Map>,
) {
    match customize {
        CustomizeAccess::Off => {}
        CustomizeAccess::Internal => {
            let ptr = map as *const Map;
            if !internal_hit_recorded.contains(&ptr) {
                internal_hit_recorded.push(ptr);
                map.prepare(p);
            }
        }
        CustomizeAccess::Public => {
            let ptr = map as *const Map;
            if !public_hit_recorded.contains(&ptr) {
                public_hit_recorded.push(ptr);
                map.record_public_hit(p);
            }
        }
    }
}

fn same_avoid_domain(a: &Params, b: &Params) -> bool {
    a.is_car() == b.is_car() && a.foot == b.foot && a.alleycat == b.alleycat
}

fn can_reuse_ends(base_p: &Params, cand_p: &Params, ends: &[(Snap, Snap)], metrics: &[Arc<Metric<'static>>]) -> bool {
    if !same_avoid_domain(base_p, cand_p) || base_p.sides != cand_p.sides {
        return false;
    }
    let snap_ok = |m: &Metric, s: &Snap| match s.dir {
        Some(0) => m.usable(s.edge * 2),
        Some(1) => m.usable(s.edge * 2 + 1),
        _ => m.usable(s.edge * 2) || m.usable(s.edge * 2 + 1),
    };
    metrics.iter().zip(ends).all(|(m, (a, b))| snap_ok(m, a) && snap_ok(m, b))
}

struct SweepRequest<'a> {
    mode: Mode,
    goal: &'a SweepGoal,
    base_resolved: &'a Resolved,
    sides: Option<bool>,
    tod_weights: Option<[f32; 4]>,
    points: &'a [[f64; 2]],
    headings: &'a [Option<sidewinder_core::snap::HeadingFilter>],
    pass_bys: &'a [pass_by::PassBy],
    avoid: &'a Avoid,
    plan: &'a [&'a Map],
    shape_opts: ShapeOptions,
    extra_duration: Option<f64>,
    max_duration: Option<f64>,
    default_extra_for_frontier: bool,
    target_options: Option<usize>,
    customize: CustomizeAccess,
    customize_tt: CustomizeAccess,
}

impl App {
    /// POST /v1/tradeoffs.
    pub fn tradeoffs(&self, body: &TradeoffsBody) -> Result<Value, Problem> {
        self.tradeoffs_controlled(body, &SearchControl::request())
    }

    pub(crate) fn tradeoffs_controlled(&self, body: &TradeoffsBody, control: &SearchControl) -> Result<Value, Problem> {
        self.tradeoffs_run(body, control, None, false, |answer| Ok(serde_json::to_value(answer).expect("tradeoffs answer")))
    }

    pub(crate) fn tradeoffs_bytes(&self, body: &TradeoffsBody, control: &SearchControl, resolved_refs: Option<&refs::Refs>) -> Result<JsonBytes, Problem> {
        self.tradeoffs_run(body, control, resolved_refs, true, |answer| {
            let mut cap = answer.baseline.estimated_json_bytes() + 2048;
            for opt in &answer.options {
                cap += opt.route.estimated_json_bytes() + 1024;
            }
            let mut buf = Vec::with_capacity(cap);
            serde_json::to_writer(&mut buf, answer).map_err(|_| Problem::new(500, "internal", "Couldn't compute trade-offs. Try again in a moment."))?;
            let max_dist = answer.options.iter().map(|o| o.route.distance).fold(answer.baseline.distance, i64::max);
            Ok(JsonBytes {
                bytes: buf,
                distance: Some(max_dist),
                work: answer.meta.work,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn route_candidate<'a>(
        &'a self,
        p: Params,
        avoid: &Avoid,
        points: &[[f64; 2]],
        headings: &[Option<sidewinder_core::snap::HeadingFilter>],
        pass_bys: &[pass_by::PassBy],
        plan: &[&'a Map],
        shape_opts: ShapeOptions,
        control: &SearchControl,
        sweep_budget: &SearchControl,
        customize: CustomizeAccess,
        customize_tt: CustomizeAccess,
        internal_hit_recorded: &mut Vec<*const Map>,
        public_hit_recorded: &mut Vec<*const Map>,
        tt_hit_recorded: &mut Vec<*const Map>,
        reuse_from: Option<ReuseContext<'_>>,
    ) -> Result<CandidateRun, Problem> {
        let mut resolved_avoid = HashMap::new();
        for &map in plan {
            let key = map as *const Map as usize;
            if let std::collections::hash_map::Entry::Vacant(e) = resolved_avoid.entry(key) {
                let res = match reuse_from {
                    Some(reuse) if same_avoid_domain(reuse.base_params, &p) => {
                        if let Some(prev) = reuse.avoid.get(&key) {
                            prev.reapply(map, &p)
                        } else {
                            avoid.resolve_for_route_controlled(map, &p, control)?
                        }
                    }
                    _ => avoid.resolve_for_route_controlled(map, &p, control)?,
                };
                e.insert(res);
            }
        }
        let metrics: Vec<Arc<Metric<'static>>> = plan.iter().map(|&map| resolved_avoid[&(map as *const Map as usize)].metric.clone()).collect();

        let mut ends: Vec<(Snap, Snap)> = match reuse_from {
            Some(reuse) if can_reuse_ends(reuse.base_params, &p, reuse.ends, &metrics) => reuse.ends.to_vec(),
            _ => {
                let mut ends: Vec<(Snap, Snap)> = Vec::with_capacity(plan.len());
                for (i, w) in points.windows(2).enumerate() {
                    let (map, m) = (plan[i], &metrics[i]);
                    let a = match ends.last() {
                        Some(&(_, b)) if std::ptr::eq(plan[i - 1], map) => b,
                        _ => map.snap_point_heading(m, w[0], headings[i])?,
                    };
                    if let Some(&(_, previous)) = ends.last()
                        && !std::ptr::eq(plan[i - 1].g, map.g)
                        && graph::haversine(previous.point, a.point) > 50.0
                    {
                        return Err(Problem::new(422, "disconnected_maps", DISCONNECTED_MAPS));
                    }
                    ends.push((a, map.snap_point_heading(m, w[1], headings[i + 1])?));
                }
                ends
            }
        };
        let initial_ends = ends.clone();
        let mut relocated_island = false;

        if customize_tt != CustomizeAccess::Off {
            let origin = match customize_tt {
                CustomizeAccess::Internal => crate::customizer::Origin::Internal,
                CustomizeAccess::Public => crate::customizer::Origin::Public,
                CustomizeAccess::Off => unreachable!(),
            };
            for &map in plan {
                let ptr = map as *const Map;
                if !tt_hit_recorded.contains(&ptr) {
                    tt_hit_recorded.push(ptr);
                    map.record_tt_auto_hit(&p, origin);
                }
            }
        }

        let mut routes = Vec::with_capacity(plan.len());
        let mut final_metrics = Vec::with_capacity(plan.len());
        let mut outcomes = Vec::with_capacity(plan.len());

        for i in 0..plan.len() {
            let (map, m) = (plan[i], &metrics[i]);
            let mut leg = control.leg_of(Some(sweep_budget));
            let (a, b) = ends[i];
            if profiles::preparing_leg(map, &m.p, a.point, b.point) {
                leg.max_settled = leg.max_settled.max(profiles::PREPARING_SETTLED);
                notify_customizer(customize, map, &m.p, internal_hit_recorded, public_hit_recorded);
            }
            let passing: Vec<&pass_by::PassBy> = pass_bys.iter().filter(|x| x.leg == i).collect();
            let search = |a: &Snap, b: &Snap| {
                let leg_metric = map.leg_metric(m, a, b);
                let (found, first) = if passing.is_empty() {
                    let (found, ladder) = map.search_capped_with(&leg_metric, a, b, &leg, None, usize::MAX);
                    (found.map(|(r, m)| (r, m, Vec::new())), ladder.first)
                } else {
                    map.search_passing_shared_counted(&leg_metric, a, b, &leg, &passing, pass_by::PASS_WORK)
                };
                (found, leg_metric, first)
            };
            let (mut found, mut _leg_metric, mut first) = search(&a, &b);
            if matches!(&found, Err(e) if e.code == "no_route") && !m.is_car() {
                let move_a = i == 0 || !std::ptr::eq(plan[i - 1], map);
                let opened = map.opened(m);
                if let Some((na, nb)) =
                    map.snapper
                        .off_islands_with_heading(map.g, opened.as_ref().unwrap_or(m), &_leg_metric, &a, &b, move_a, headings[i], headings[i + 1])
                    && let (again @ Ok(_), again_metric, again_first) = search(&na, &nb)
                {
                    (found, _leg_metric) = (again, again_metric);
                    first = first.max(again_first);
                    ends[i] = (na, nb);
                    relocated_island = true;
                    if i + 1 < plan.len() && std::ptr::eq(plan[i + 1], map) {
                        ends[i + 1].0 = nb;
                    }
                }
            }
            if customize != CustomizeAccess::Off && profiles::costly_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first) {
                notify_customizer(customize, map, &m.p, internal_hit_recorded, public_hit_recorded);
            }
            profiles::log_long_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first);
            let (r, m_out, o) = found?;
            routes.push(r);
            final_metrics.push(m_out);
            outcomes.push(o);
        }

        let (_, gap_s) = seam_gaps(&routes);
        let raw_duration = routes.iter().map(|r| r.time).sum::<f64>() + gap_s;
        let legs: Vec<Leg<'_>> = plan
            .iter()
            .zip(&final_metrics)
            .zip(&routes)
            .map(|((map, m), route)| Leg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route,
            })
            .collect();
        // Compute summary through the exact same simplified-line crossing & turn pipeline
        // as `shape_legs_full` (including `rampCrossings` when enabled) so objective
        // metrics always reconcile with emitted `summary.crossings` and `comparison.delta`.
        let summary = summary_for_tradeoff(&p, &legs, shape_opts);
        let settled = routes.iter().map(|r| r.settled).sum();
        let cap_skipped = routes.iter().any(|r| r.cap_skipped);

        Ok(CandidateRun {
            candidate: RoutedCandidate {
                params: p,
                routes,
                metrics: final_metrics,
                outcomes,
                resolved_avoid,
                summary,
                raw_duration,
                settled,
                cap_skipped,
            },
            initial_ends,
            relocated_island,
        })
    }

    fn sweep_pareto(&self, req: &SweepRequest<'_>, control: &SearchControl) -> Result<SweepResult, Problem> {
        let mut base_params = req.base_resolved.params.clone();
        if let Some(sides) = req.sides {
            base_params.sides = sides;
        }
        street::apply_tod_weights_for_maps(&mut base_params, req.tod_weights, req.plan);
        let target_params = match req.goal {
            SweepGoal::Named(_) => None,
            SweepGoal::Custom { target } => {
                let mut tp = target.params.clone();
                if let Some(sides) = req.sides {
                    tp.sides = sides;
                }
                street::apply_tod_weights_for_maps(&mut tp, req.tod_weights, req.plan);
                Some(tp)
            }
        };
        let modifiers = req.base_resolved.modifiers;

        // One shared work budget across baseline + all sweep + refinement searches for ALL modes.
        let sweep_limit = if base_params.is_car() {
            sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())
        } else {
            control.work.remaining()
        };
        let sweep_budget = control.shared(sweep_limit);
        let mut internal_hit_recorded: Vec<*const Map> = Vec::new();
        let mut public_hit_recorded: Vec<*const Map> = Vec::new();
        let mut tt_hit_recorded: Vec<*const Map> = Vec::new();

        // 1. Baseline search (alpha = 0.0; uses fast prebuilt `.tt` when loaded and
        // is the only profile allowed to notify the background customizer; never
        // enqueues background builds for ephemeral `at` time-of-day buckets).
        let base_customize = if base_params.char_tod_weights.is_some() {
            CustomizeAccess::Off
        } else {
            req.customize
        };
        let base_customize_tt = if base_params.char_tod_weights.is_some() {
            CustomizeAccess::Off
        } else {
            req.customize_tt
        };
        let CandidateRun {
            candidate: baseline,
            initial_ends: base_ends,
            relocated_island: relocated,
        } = self.route_candidate(
            base_params.clone(),
            req.avoid,
            req.points,
            req.headings,
            req.pass_bys,
            req.plan,
            req.shape_opts,
            control,
            &sweep_budget,
            base_customize,
            base_customize_tt,
            &mut internal_hit_recorded,
            &mut public_hit_recorded,
            &mut tt_hit_recorded,
            None,
        )?;

        let scale = ObjectiveScale::from_summary(&baseline.summary);
        let eval_candidate = |cand: &RoutedCandidate| -> ObjectiveEval {
            let slegs: Vec<SummaryLeg<'_>> = req
                .plan
                .iter()
                .zip(&cand.metrics)
                .zip(&cand.routes)
                .map(|((map, m), route)| SummaryLeg {
                    g: map.g,
                    m: m.as_ref(),
                    crossings: &map.crossings,
                    route,
                })
                .collect();
            match req.goal {
                SweepGoal::Named(obj) => evaluate_objective_at(req.mode, *obj, &slegs, &cand.summary, scale, req.tod_weights),
                SweepGoal::Custom { .. } => evaluate_custom_preferences_at(
                    req.mode,
                    &base_params,
                    target_params.as_ref().expect("target_params present for Custom goal"),
                    &slegs,
                    &cand.summary,
                    scale,
                    req.tod_weights,
                ),
            }
        };
        let baseline_eval = eval_candidate(&baseline);
        let base_sig = route_edge_signature(&baseline.routes);

        // Compute exact budget ceiling without upward tenth-rounding so fractional
        // extraDuration / maxDuration ceilings are never exceeded by emitted values.
        let effective_extra = match (req.extra_duration, req.max_duration) {
            (Some(e), _) => Some(e),
            (None, None) if req.default_extra_for_frontier => {
                Some((baseline.summary.duration * 0.5).clamp(DEFAULT_FRONTIER_MIN_EXTRA_S, DEFAULT_FRONTIER_MAX_EXTRA_S))
            }
            (None, _) => None,
        };
        let mut raw_ceiling = f64::INFINITY;
        let mut emitted_ceiling = f64::INFINITY;
        if let Some(extra) = effective_extra {
            raw_ceiling = raw_ceiling.min(baseline.raw_duration + extra);
            emitted_ceiling = emitted_ceiling.min(baseline.summary.duration + extra);
        }
        if let Some(max_d) = req.max_duration {
            raw_ceiling = raw_ceiling.min(max_d);
            emitted_ceiling = emitted_ceiling.min(max_d);
        }
        let fits = |cand: &RoutedCandidate| -> bool {
            cand.raw_duration <= raw_ceiling + 1e-9
                && cand.summary.duration <= emitted_ceiling + 1e-9
                && effective_extra.is_none_or(|extra| tenth(cand.summary.duration - baseline.summary.duration) <= extra + 1e-9)
                && req.max_duration.is_none_or(|max_d| cand.summary.duration <= max_d + 1e-9)
        };

        let mut total_settled = baseline.settled;
        let mut any_cap_skipped = baseline.cap_skipped;
        let mut evaluated = 1usize;

        let mut sweep_entries: Vec<ParetoEntry<Option<RoutedCandidate>>> = Vec::new();
        let baseline_fits = fits(&baseline);
        sweep_entries.push(ParetoEntry {
            duration: baseline.summary.duration,
            raw_duration: baseline.raw_duration,
            eval: baseline_eval.clone(),
            signature: base_sig,
            alpha: 0.0,
            payload: None, // Sentinel representing `baseline`.
        });

        let reuse_snap_and_avoid = (!relocated).then_some(ReuseContext {
            base_params: &base_params,
            ends: base_ends.as_slice(),
            avoid: &baseline.resolved_avoid,
        });
        let mut evaluated_alphas: Vec<(f64, f64)> = vec![(0.0, baseline.summary.duration)];

        // Synthetic ladder rungs and bisection midpoints never touch the background
        // customizer (`CustomizeAccess::Off`) so ephemeral parameter sets cannot
        // flood the customizer queue or cache.
        let mut run_alpha = |alpha: f64,
                             p: Params,
                             entries: &mut Vec<ParetoEntry<Option<RoutedCandidate>>>,
                             evaluated: &mut usize,
                             total_settled: &mut usize,
                             any_cap_skipped: &mut bool,
                             evaluated_alphas: &mut Vec<(f64, f64)>|
         -> Result<Option<(f64, bool, bool)>, Problem> {
            let res = self.route_candidate(
                p,
                req.avoid,
                req.points,
                req.headings,
                req.pass_bys,
                req.plan,
                req.shape_opts,
                control,
                &sweep_budget,
                CustomizeAccess::Off,
                CustomizeAccess::Off,
                &mut internal_hit_recorded,
                &mut public_hit_recorded,
                &mut tt_hit_recorded,
                reuse_snap_and_avoid,
            );
            let cand = match res {
                Ok(run) => run.candidate,
                // Skip an isolated ladder rung that cannot route when baseline succeeded
                // (still propagate `search_exhausted`, cancellation, etc.).
                Err(e) if e.code == "no_route" => return Ok(None),
                Err(e) => return Err(e),
            };
            *evaluated += 1;
            *total_settled += cand.settled;
            *any_cap_skipped |= cand.cap_skipped;
            let ev = eval_candidate(&cand);
            let dur = cand.summary.duration;
            let ok = fits(&cand);
            let opt = ev.optimal;
            let sig = route_edge_signature(&cand.routes);
            evaluated_alphas.push((alpha, dur));
            entries.push(ParetoEntry {
                duration: dur,
                raw_duration: cand.raw_duration,
                eval: ev,
                signature: sig,
                alpha,
                payload: Some(cand),
            });
            Ok(Some((dur, ok, opt)))
        };

        // Track the sweep's base parameters and feasibility state. When an absolute
        // `maxDuration` is tighter than a non-fastest `relativeTo` baseline, fall back
        // to the mode's fastest profile (`direct`/`fastest`) and sweep upward from it.
        let mut sweep_base = base_params.clone();
        let mut sweep_target = target_params.clone();
        let mut has_feasible = baseline_fits;
        let mut last_feasible_alpha = 0.0f64;
        let mut last_feasible_dur = baseline.summary.duration;
        let mut fallback_optimal = false;

        let fastest_id = Objective::default_baseline_profile(req.mode);
        if !baseline_fits && req.max_duration.is_some() && req.base_resolved.start != fastest_id {
            let fastest_res = street::resolve(
                req.mode.as_str(),
                fastest_id,
                None,
                modifiers,
                street::Endpoint::Tradeoffs,
                self.walk_params.as_ref(),
            )?;
            let mut fp = fastest_res.params;
            if let Some(sides) = req.sides {
                fp.sides = sides;
            }
            street::apply_tod_weights_for_maps(&mut fp, req.tod_weights, req.plan);
            if let Some((fdur, fok, fopt)) = run_alpha(
                0.0,
                fp.clone(),
                &mut sweep_entries,
                &mut evaluated,
                &mut total_settled,
                &mut any_cap_skipped,
                &mut evaluated_alphas,
            )? {
                sweep_base = fp;
                if let SweepGoal::Custom { target } = req.goal
                    && let Ok(mut re_target) = street::resolve_with_preferences(
                        req.mode.as_str(),
                        fastest_id,
                        target.preferences.clone(),
                        modifiers,
                        street::Endpoint::Route,
                        self.walk_params.as_ref(),
                    )
                    && (target.custom_char.is_empty() || re_target.apply_custom_character(target.custom_char.clone()).is_ok())
                {
                    if let Some(sides) = req.sides {
                        re_target.params.sides = sides;
                    }
                    street::apply_tod_weights_for_maps(&mut re_target.params, req.tod_weights, req.plan);
                    sweep_target = Some(re_target.params);
                }
                if fok {
                    has_feasible = true;
                    last_feasible_alpha = 0.0;
                    last_feasible_dur = fdur;
                    fallback_optimal = fopt;
                }
            }
        }

        let build_alpha_params = |sweep_base: &Params, alpha: f64| -> Params {
            let mut p = match req.goal {
                SweepGoal::Named(obj) => params_for_alpha(sweep_base, req.mode, modifiers, *obj, alpha),
                SweepGoal::Custom { .. } => params_for_custom_alpha(
                    sweep_base,
                    sweep_target.as_ref().expect("sweep_target present for Custom goal"),
                    req.mode,
                    modifiers,
                    alpha,
                ),
            };
            street::apply_tod_weights_for_maps(&mut p, req.tod_weights, req.plan);
            p
        };

        // 2. Curated ladder sweep (skip if baseline is already optimal & within budget,
        // if zero extra duration was allowed and baseline already fits, or if the
        // fastest fallback is already feasible and optimal).
        let skip_ladder = (baseline_fits && (baseline_eval.optimal || effective_extra == Some(0.0))) || (has_feasible && fallback_optimal);
        if !skip_ladder {
            let mut first_over: Option<f64> = None;

            for &alpha in &LADDER_ALPHAS {
                let p = build_alpha_params(&sweep_base, alpha);
                let Some((dur, ok, opt)) = run_alpha(
                    alpha,
                    p,
                    &mut sweep_entries,
                    &mut evaluated,
                    &mut total_settled,
                    &mut any_cap_skipped,
                    &mut evaluated_alphas,
                )?
                else {
                    continue;
                };
                if ok {
                    has_feasible = true;
                    last_feasible_alpha = alpha;
                    last_feasible_dur = dur;
                    if opt {
                        break;
                    }
                } else {
                    first_over = Some(alpha);
                    break;
                }
            }

            // 3. Adaptive binary-search refinement (1–2 steps) around the budget ceiling
            // when a meaningful duration gap remains between the last feasible rung and
            // the first over-budget rung.
            if let Some(mut hi) = first_over
                && has_feasible
                && hi > last_feasible_alpha + 1e-4
            {
                let mut lo = last_feasible_alpha;
                let mut best_dur = last_feasible_dur;
                let total_allowance = (emitted_ceiling - last_feasible_dur.min(baseline.summary.duration)).max(1.0);
                for _ in 0..2 {
                    let gap = emitted_ceiling - best_dur;
                    if gap <= 5.0 || gap <= 0.05 * total_allowance || (hi - lo) <= 0.02 {
                        break;
                    }
                    let mid = 0.5 * (lo + hi);
                    if evaluated_alphas.iter().any(|&(a, _)| (a - mid).abs() <= 1e-4) {
                        break;
                    }
                    let p = build_alpha_params(&sweep_base, mid);
                    let Some((dur, ok, opt)) = run_alpha(
                        mid,
                        p,
                        &mut sweep_entries,
                        &mut evaluated,
                        &mut total_settled,
                        &mut any_cap_skipped,
                        &mut evaluated_alphas,
                    )?
                    else {
                        hi = mid;
                        continue;
                    };
                    if ok {
                        lo = mid;
                        best_dur = dur;
                        if opt {
                            break;
                        }
                    } else {
                        hi = mid;
                    }
                }
            } else if let Some(target) = req.target_options {
                // Frontier mode with no budget overflow: if the frontier has fewer than `target`
                // distinct feasible points and a large duration jump between two adjacent points,
                // bisect the tightest evaluated-alpha bracket spanning the jump.
                let mut feasible_preview: Vec<(f64, f64, f64)> = sweep_entries
                    .iter()
                    .filter(|e| {
                        e.raw_duration <= raw_ceiling + 1e-9
                            && e.duration <= emitted_ceiling + 1e-9
                            && (e.payload.is_none()
                                || !baseline_fits
                                || (e.eval.score >= baseline_eval.score && e.eval.raw_value >= baseline_eval.raw_value - 1e-9))
                    })
                    .map(|e| (e.duration, e.eval.score, e.alpha))
                    .collect();
                feasible_preview.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.1.total_cmp(&a.1)));
                let mut dedup_preview: Vec<(f64, f64, f64)> = Vec::new();
                for (d, s, a) in feasible_preview {
                    match dedup_preview.last() {
                        None => dedup_preview.push((d, s, a)),
                        Some(&(pd, ps, _)) if d > pd && s > ps => dedup_preview.push((d, s, a)),
                        _ => {}
                    }
                }
                if dedup_preview.len() >= 2 && dedup_preview.len() < target {
                    let best_gap = dedup_preview
                        .windows(2)
                        .filter(|w| (w[1].0 - w[0].0) > 10.0)
                        .max_by(|a, b| (a[1].0 - a[0].0).total_cmp(&(b[1].0 - b[0].0)));
                    if let Some(w) = best_gap {
                        let (d0, d1) = (w[0].0, w[1].0);
                        let (a0, a1) = (w[0].2.min(w[1].2), w[0].2.max(w[1].2));
                        let bracket_lo = evaluated_alphas
                            .iter()
                            .filter(|&&(a, d)| a >= a0 - 1e-4 && a <= a1 + 1e-4 && d <= d0 + 1e-6)
                            .map(|&(a, _)| a)
                            .fold(a0, f64::max);
                        let bracket_hi = evaluated_alphas
                            .iter()
                            .filter(|&&(a, d)| a >= bracket_lo - 1e-4 && a <= a1 + 1e-4 && d >= d1 - 1e-6)
                            .map(|&(a, _)| a)
                            .fold(a1, f64::min);
                        let mid = 0.5 * (bracket_lo + bracket_hi);
                        if bracket_hi - bracket_lo > 0.02 && !evaluated_alphas.iter().any(|&(a, _)| (a - mid).abs() <= 1e-4) {
                            let p = build_alpha_params(&sweep_base, mid);
                            let _ = run_alpha(
                                mid,
                                p,
                                &mut sweep_entries,
                                &mut evaluated,
                                &mut total_settled,
                                &mut any_cap_skipped,
                                &mut evaluated_alphas,
                            )?;
                        }
                    }
                }
            }
        }

        // 4. Filter strictly to budget-compliant candidates. When baseline fits, drop
        // non-baseline rungs with a worse objective than `relativeTo` (while still
        // keeping any candidate that dominates baseline).
        let feasible: Vec<ParetoEntry<Option<RoutedCandidate>>> = sweep_entries
            .into_iter()
            .filter(|e| {
                let within_budget = e.raw_duration <= raw_ceiling + 1e-9
                    && e.duration <= emitted_ceiling + 1e-9
                    && effective_extra.is_none_or(|extra| tenth(e.duration - baseline.summary.duration) <= extra + 1e-9)
                    && req.max_duration.is_none_or(|max_d| e.duration <= max_d + 1e-9);
                if !within_budget {
                    return false;
                }
                if baseline_fits && e.payload.is_some() {
                    return e.eval.score >= baseline_eval.score && e.eval.raw_value >= baseline_eval.raw_value - 1e-9;
                }
                true
            })
            .collect();

        if feasible.is_empty() {
            let cap_s = floor_tenth(req.max_duration.unwrap_or(emitted_ceiling));
            return Err(Problem::new(422, "no_route", format!("No route fits within the {cap_s} s duration budget.")));
        }

        let pruned = prune_pareto(feasible);
        let frontier: Vec<ParetoEntry<RoutedCandidate>> = pruned
            .into_iter()
            .map(|e| {
                let payload = match e.payload {
                    Some(c) => c,
                    None => RoutedCandidate {
                        params: baseline.params.clone(),
                        routes: baseline.routes.clone(),
                        metrics: baseline.metrics.clone(),
                        outcomes: baseline.outcomes.clone(),
                        resolved_avoid: baseline.resolved_avoid.iter().map(|(&k, v)| (k, v.clone())).collect(),
                        summary: baseline.summary.clone(),
                        raw_duration: baseline.raw_duration,
                        settled: baseline.settled,
                        cap_skipped: baseline.cap_skipped,
                    },
                };
                ParetoEntry {
                    duration: e.duration,
                    raw_duration: e.raw_duration,
                    eval: e.eval,
                    signature: e.signature,
                    alpha: e.alpha,
                    payload,
                }
            })
            .collect();

        let budget_duration = if emitted_ceiling.is_finite() {
            floor_tenth(emitted_ceiling)
        } else {
            baseline.summary.duration
        };

        Ok(SweepResult {
            baseline,
            baseline_eval,
            frontier,
            evaluated,
            total_settled,
            any_cap_skipped,
            budget_duration,
        })
    }

    fn plan_for_tradeoffs<'a>(&'a self, points: &[[f64; 2]], p: &Params) -> Result<Vec<&'a Map>, Problem> {
        let far = |i: usize| p.is_car() && plan::car_leg_too_far(points[i], points[i + 1]);
        let plan = match self.plan(points) {
            Err(_) if (0..points.len() - 1).any(far) => {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            plan => plan?,
        };
        if p.is_car() {
            if (0..points.len() - 1).any(|i| plan::car_leg_too_far(points[i], points[i + 1]) && !plan[i].drives_far(p)) {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            if plan.iter().any(|map| map.g.car_ways.is_empty()) {
                return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
            }
        }
        Ok(plan)
    }

    /// `POST /v1/route` when `budget` is specified: returns a single standard
    /// `RouteAnswer` for the highest-objective non-dominated route within budget,
    /// carrying `budget` metadata and optional `baselineComparison`.
    pub(crate) fn route_budget_run<T>(
        &self,
        body: &RouteBody,
        control: &SearchControl,
        resolved_refs: Option<&refs::Refs>,
        with_profile: bool,
        finish: impl FnOnce(&RouteAnswer<'_>, f64) -> Result<T, Problem>,
    ) -> Result<T, Problem> {
        let started = Instant::now();
        let Some(spec) = validate_route_budget(body, self.walk_params.as_ref())? else {
            unreachable!("route_budget_run called without budget or optimize");
        };
        let base_resolved = &spec.base_resolved;
        let budget = body.budget.as_ref().expect("validated budget");

        let pass_by::ReadWaypoints {
            stops: points,
            headings,
            passes: mut pass_bys,
        } = pass_by::read(&body.waypoints, crate::route::MAX_POINTS)?;

        if body.sides == Some(true) && !base_resolved.params.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        let tod_weights = street::parse_at_param(body.at.as_deref(), base_resolved.params.is_car())?;
        pass_by::refuse_drive(&pass_bys, base_resolved.params.is_car())?;
        let cues = Cues::of(&body.cues);
        cues::refuse(base_resolved.params.is_car(), cues)?;
        if !body.steps && !body.cues.is_empty() {
            return Err(Problem::bad("cues requires steps: true."));
        }
        if !body.crossings && body.ramp_crossings {
            return Err(Problem::bad("rampCrossings requires crossings: true."));
        }
        if body.character_places {
            if base_resolved.params.is_car() {
                return Err(Problem::bad("characterPlaces is for trips by bike and on foot."));
            }
            if !body.summary {
                return Err(Problem::bad("characterPlaces requires summary: true."));
            }
        }

        if let Some(source) = &self.place_source {
            for pb in pass_bys.iter_mut() {
                if let Some(asked) = &pb.place
                    && let Some((point, polygons)) = source.outline(pb.point, asked)
                {
                    pb.outline = crate::pass_places::Outline::new(point, polygons).map(Arc::new);
                }
            }
        }

        let plan = self.plan_for_tradeoffs(&points, &base_resolved.params)?;
        street::validate_character_on_maps(&spec.custom_char, &plan)?;
        let mode = Mode::of(&base_resolved.params);

        let opts = ShapeOptions {
            geometry: body.geometry,
            steps: body.steps,
            classes: body.classes,
            infra: body.infra,
            crossings: body.crossings,
            summary: body.summary,
            explain: body.explain,
            character_places: body.character_places,
            ramp_crossings: body.ramp_crossings,
            park_names: body.park_names,
            cues,
        };

        let sweep = self.sweep_pareto(
            &SweepRequest {
                mode,
                goal: &spec.goal,
                base_resolved,
                sides: body.sides,
                tod_weights,
                points: &points,
                headings: &headings,
                pass_bys: &pass_bys,
                avoid: &body.avoid,
                plan: &plan,
                shape_opts: opts,
                extra_duration: budget.extra_duration,
                max_duration: budget.max_duration,
                default_extra_for_frontier: false,
                target_options: None,
                customize: body.customize,
                customize_tt: body.customize_tt,
            },
            control,
        )?;

        let frontier_size = sweep.frontier.len();
        let best_entry = sweep.frontier.last().expect("non-empty feasible frontier");
        let best = &best_entry.payload;

        let legs_best = make_legs(&plan, best);
        let summary_legs_best = to_summary_legs(&legs_best);

        let (mut full_best, baseline_comparison) = if budget.compare_baseline {
            let legs_base = make_legs(&plan, &sweep.baseline);
            let summary_legs_base = to_summary_legs(&legs_base);
            let (pins_base, pins_best) = compare::divergence_pin_indices(&summary_legs_base, &summary_legs_best);

            // Disable explain, cues, and park_names on discarded baseline shaping.
            let base_opts = ShapeOptions {
                explain: false,
                character_places: false,
                cues: Cues::NONE,
                park_names: false,
                ..opts
            };
            let full_base = shape_legs_full(&sweep.baseline.params, &legs_base, base_opts, true, &pins_base, false, |_, _, _| {});
            let full_best = shape_legs_full(&best.params, &legs_best, opts, true, &pins_best, false, |answer, kept, _| {
                if !pass_bys.is_empty() {
                    answer.passes = Some(pass_by::answer(&pass_bys, &best.outcomes, &best.routes, kept));
                }
            });
            let sum_base = full_base.summary.as_ref().expect("always_compute_summary");
            let sum_best = full_best.summary.as_ref().expect("always_compute_summary");
            let mut cmp = compare::compare_legs_with_summaries(
                &summary_legs_base,
                sum_base,
                full_base.raw_crossings.as_deref(),
                &summary_legs_best,
                sum_best,
                full_best.raw_crossings.as_deref(),
            );
            cmp.remap_spans(&full_base.at, &full_best.at);
            (full_best, Some(cmp))
        } else {
            let full_best = shape_legs_full(&best.params, &legs_best, opts, true, &[], false, |answer, kept, _| {
                if !pass_bys.is_empty() {
                    answer.passes = Some(pass_by::answer(&pass_bys, &best.outcomes, &best.routes, kept));
                }
            });
            (full_best, None)
        };

        if cues.landmark && control.is_cancelled() {
            return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
        }
        let landmarks = cues.landmark.then(|| {
            let steps = full_best.answer.steps.as_deref_mut().unwrap_or(&mut []);
            self.landmarks_typed(&full_best.line, steps, &full_best.corners)
        });

        let mut attribution = Attribution::Static(crate::elevation_attribution_ref(&plan));
        let mut meta = self.meta_typed(started, Some(sweep.total_settled), &plan);
        if sweep.any_cap_skipped {
            meta.detour_cap_skipped = Some(true);
        }
        if let Some(landmarks) = landmarks {
            landmarks.apply(&mut meta, &mut attribution);
        }
        if body.character_places {
            let at_open_filter = body.at.as_ref().map(|_| crate::place_source::OpenFilter::OpenOrUnknown);
            let mut char_places_budget = crate::route::CharacterPlacesBudget::new();
            self.attach_character_places(
                &mut full_best.answer,
                &full_best.character_highlight_lines,
                &mut meta,
                &mut attribution,
                body.at.as_deref(),
                at_open_filter,
                control,
                &mut char_places_budget,
            );
        }

        let resolved_refs_vec: Vec<_> = plan
            .iter()
            .zip(&best.routes)
            .map(|(&map, r)| (&best.resolved_avoid[&(map as *const Map as usize)], Some(r)))
            .collect();
        full_best.answer.avoid = body.avoid.response(&resolved_refs_vec, true);
        full_best.answer.attribution = Some(attribution);
        full_best.answer.meta = Some(meta);
        full_best.answer.baseline_comparison = baseline_comparison;
        full_best.answer.budget = Some(BudgetMeta {
            baseline_duration: sweep.baseline.summary.duration,
            baseline_objective_score: sweep.baseline_eval.score,
            budget_duration: sweep.budget_duration,
            evaluated: sweep.evaluated,
            extra_duration: tenth(best.summary.duration - sweep.baseline.summary.duration),
            frontier_size,
            metrics: best_entry.eval.metrics.clone(),
            objective_score: best_entry.eval.score,
            optimize: spec.goal.budget_objective(),
            relative_to: base_resolved.start.to_string(),
        });

        if let Some(refs) = resolved_refs {
            refs.apply(&mut full_best.answer);
        }
        if with_profile {
            let regions: Vec<String> = full_best
                .answer
                .meta
                .as_ref()
                .and_then(|m| m.maps.as_ref())
                .into_iter()
                .flatten()
                .map(|m| m.region.to_string())
                .collect();
            full_best.answer.profile = Some(street::echo_for_params(self, spec.echo_resolved(), &best.params, &regions));
        }

        let cost = best.routes.iter().map(|r| f64::from(r.weight)).sum();
        finish(&full_best.answer, cost)
    }

    fn tradeoffs_run<T>(
        &self,
        body: &TradeoffsBody,
        control: &SearchControl,
        resolved_refs: Option<&refs::Refs>,
        with_profiles: bool,
        finish: impl FnOnce(&TradeoffsAnswer<'_>) -> Result<T, Problem>,
    ) -> Result<T, Problem> {
        let started = Instant::now();
        let pass_by::ReadWaypoints {
            stops: points,
            headings,
            passes: mut pass_bys,
        } = pass_by::read(&body.waypoints, crate::route::MAX_POINTS)?;
        let base_resolved = body.street();
        let base_p = &base_resolved.params;

        if body.sides == Some(true) && !base_p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        let tod_weights = street::parse_at_param(body.at.as_deref(), base_p.is_car())?;
        pass_by::refuse_drive(&pass_bys, base_p.is_car())?;
        let cues = Cues::of(&body.cues);
        cues::refuse(base_p.is_car(), cues)?;
        if !body.steps && !body.cues.is_empty() {
            return Err(Problem::bad("cues requires steps: true."));
        }
        if !body.crossings && body.ramp_crossings {
            return Err(Problem::bad("rampCrossings requires crossings: true."));
        }

        if let Some(source) = &self.place_source {
            for pb in pass_bys.iter_mut() {
                if let Some(asked) = &pb.place
                    && let Some((point, polygons)) = source.outline(pb.point, asked)
                {
                    pb.outline = crate::pass_places::Outline::new(point, polygons).map(Arc::new);
                }
            }
        }

        let plan = self.plan_for_tradeoffs(&points, base_p)?;
        street::validate_character_on_maps(&body.custom_char, &plan)?;
        let mode = Mode::of(base_p);
        let max_options = body.max_options.unwrap_or(DEFAULT_MAX_OPTIONS);

        let opts = ShapeOptions {
            geometry: body.geometry,
            steps: body.steps,
            classes: body.classes,
            infra: body.infra,
            crossings: body.crossings,
            summary: body.summary,
            explain: body.explain,
            character_places: false,
            ramp_crossings: body.ramp_crossings,
            park_names: body.park_names,
            cues,
        };

        let sweep = self.sweep_pareto(
            &SweepRequest {
                mode,
                goal: body.goal(),
                base_resolved,
                sides: body.sides,
                tod_weights,
                points: &points,
                headings: &headings,
                pass_bys: &pass_bys,
                avoid: &body.avoid,
                plan: &plan,
                shape_opts: opts,
                extra_duration: body.max_extra_duration,
                max_duration: body.max_duration,
                default_extra_for_frontier: true,
                target_options: Some(max_options),
                customize: body.customize,
                customize_tt: body.customize_tt,
            },
            control,
        )?;

        let selected = downsample_frontier(sweep.frontier, max_options);

        let legs_base = make_legs(&plan, &sweep.baseline);
        let summary_legs_base = to_summary_legs(&legs_base);

        // Compute pre-RDP divergence pin indices for every option against baseline,
        // and pin the union on baseline so every option's `baselineSpan` stays exact.
        let mut all_base_pins: Vec<usize> = Vec::new();
        let mut per_opt_pins: Vec<Vec<usize>> = Vec::with_capacity(selected.len());
        let opt_legs_list: Vec<Vec<Leg<'_>>> = selected.iter().map(|e| make_legs(&plan, &e.payload)).collect();
        let opt_summary_legs_list: Vec<Vec<SummaryLeg<'_>>> = opt_legs_list.iter().map(|l| to_summary_legs(l)).collect();

        for slegs in &opt_summary_legs_list {
            let (pb, po) = compare::divergence_pin_indices(&summary_legs_base, slegs);
            all_base_pins.extend_from_slice(&pb);
            per_opt_pins.push(po);
        }
        all_base_pins.sort_unstable();
        all_base_pins.dedup();

        let mut full_base = shape_legs_full(&sweep.baseline.params, &legs_base, opts, true, &all_base_pins, false, |answer, kept, _| {
            if !pass_bys.is_empty() {
                answer.passes = Some(pass_by::answer(&pass_bys, &sweep.baseline.outcomes, &sweep.baseline.routes, kept));
            }
        });
        let sum_base = full_base.summary.as_ref().expect("always_compute_summary");

        let mut landmark_outcomes = Vec::new();
        if cues.landmark {
            if control.is_cancelled() {
                return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
            }
            landmark_outcomes.push(self.landmarks_typed(&full_base.line, full_base.answer.steps.as_deref_mut().unwrap_or(&mut []), &full_base.corners));
        }

        let base_avoid_refs: Vec<_> = plan
            .iter()
            .zip(&sweep.baseline.routes)
            .map(|(&map, r)| (&sweep.baseline.resolved_avoid[&(map as *const Map as usize)], Some(r)))
            .collect();
        full_base.answer.avoid = body.avoid.response(&base_avoid_refs, true);

        let mut regions: Vec<String> = Vec::new();
        for &map in &plan {
            if !regions.iter().any(|r| r == &map.region) {
                regions.push(map.region.clone());
            }
        }
        if let Some(r) = resolved_refs {
            full_base.answer.refs = Some(r.entries());
        }
        if with_profiles {
            full_base.answer.profile = Some(street::echo_for_params(self, base_resolved, &sweep.baseline.params, &regions));
        }

        let mut options = Vec::with_capacity(selected.len());
        for (idx, entry) in selected.iter().enumerate() {
            let cand = &entry.payload;
            let mut full_opt = shape_legs_full(&cand.params, &opt_legs_list[idx], opts, true, &per_opt_pins[idx], false, |answer, kept, _| {
                if !pass_bys.is_empty() {
                    answer.passes = Some(pass_by::answer(&pass_bys, &cand.outcomes, &cand.routes, kept));
                }
            });
            let sum_opt = full_opt.summary.as_ref().expect("always_compute_summary");
            let mut cmp = compare::compare_legs_with_summaries(
                &summary_legs_base,
                sum_base,
                full_base.raw_crossings.as_deref(),
                &opt_summary_legs_list[idx],
                sum_opt,
                full_opt.raw_crossings.as_deref(),
            );
            cmp.remap_spans(&full_base.at, &full_opt.at);

            if cues.landmark {
                if control.is_cancelled() {
                    return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
                }
                landmark_outcomes.push(self.landmarks_typed(&full_opt.line, full_opt.answer.steps.as_deref_mut().unwrap_or(&mut []), &full_opt.corners));
            }

            let opt_avoid_refs: Vec<_> = plan
                .iter()
                .zip(&cand.routes)
                .map(|(&map, r)| (&cand.resolved_avoid[&(map as *const Map as usize)], Some(r)))
                .collect();
            full_opt.answer.avoid = body.avoid.response(&opt_avoid_refs, true);
            if let Some(r) = resolved_refs {
                full_opt.answer.refs = Some(r.entries());
            }
            if with_profiles {
                let opt_resolved = match body.goal() {
                    SweepGoal::Custom { target } if entry.alpha > 0.0 => target.as_ref(),
                    _ => base_resolved,
                };
                full_opt.answer.profile = Some(street::echo_for_params(self, opt_resolved, &cand.params, &regions));
            }

            options.push(TradeoffOption {
                comparison: cmp,
                extra_duration: tenth(sum_opt.duration - sum_base.duration),
                metrics: entry.eval.metrics.clone(),
                objective_score: entry.eval.score,
                route: full_opt.answer,
            });
        }

        // Compute `meta.ms` AFTER shaping baseline and all options so latency reflects end-to-end work.
        let mut attribution = Attribution::Static(crate::elevation_attribution_ref(&plan));
        let mut meta = self.meta_typed(started, Some(sweep.total_settled), &plan);
        if sweep.any_cap_skipped {
            meta.detour_cap_skipped = Some(true);
        }
        for lm in landmark_outcomes {
            lm.apply(&mut meta, &mut attribution);
        }
        let top_refs = if let Some(r) = resolved_refs {
            r.apply_top(&mut meta, &mut attribution);
            Some(r.entries())
        } else {
            None
        };

        let answer = TradeoffsAnswer {
            attribution,
            baseline: full_base.answer,
            meta,
            optimize: body.goal().budget_objective(),
            options,
            refs: top_refs,
            relative_to: base_resolved.start,
        };
        finish(&answer)
    }
}

pub(crate) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let raw = match crate::json_body(body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let mut uses = gates::street_uses(&raw);
    let mut body = match read_tuned(raw, app.walk_params.as_ref()) {
        Ok(b) => b,
        Err(p) => return crate::answer(Err(p)),
    };
    let street = body.street().clone();
    let car = street.mode == "car";
    if car {
        match gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if body.waypoints.iter().any(|w| matches!(w, Waypoint::Object(o) if o.pass)) {
        uses.push(Capability::PASS_BY);
    }
    if app.place_source.is_some() && Cues::of(&body.cues).landmark && !uses.contains(&Capability::PLACES) {
        uses.push(Capability::PLACES);
    }
    let what = format!(
        "tradeoffs {}/{} {} {} items",
        street.mode,
        street.start,
        body.goal().label(),
        body.waypoints.len()
    );
    let resolved_refs = if refs::asked(&body.waypoints).next().is_some() {
        let more = match app.ref_uses(&body.waypoints) {
            Ok(more) => more,
            Err(p) => return refs::refused(&what, p),
        };
        for c in more {
            if !uses.contains(&c) {
                uses.push(c);
            }
        }
        if let Err(r) = gates::check(&app, &grant, &uses) {
            return *r;
        }
        let mut p = street.params.clone();
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let looking = app.clone();
        let resolved = before_search(move || {
            let refs = looking.resolve_refs(&mut body.waypoints, &p);
            (body, refs)
        })
        .await;
        match resolved {
            Some((read, Ok(r))) => {
                body = read;
                Some(r)
            }
            Some((_, Err(p))) => return refs::refused(&what, p),
            None => return refs::refused(&what, refs::fault()),
        }
    } else {
        None
    };
    let stops: Vec<[f64; 2]> = body
        .waypoints
        .iter()
        .filter(|w| !matches!(w, Waypoint::Object(o) if o.pass))
        .filter_map(|w| crate::point(w.coords()).ok())
        .collect();
    if gates::long_leg(&stops, &street.params) {
        uses.push(Capability::LONG_TRIPS);
    }
    if let Err(r) = gates::check(&app, &grant, &uses) {
        return *r;
    }
    body.customize = crate::profiles::customize_access(&app, &grant);
    body.customize_tt = crate::profiles::customize_tt_auto_access(&app, &grant);
    run_within_limits_bytes(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
        app.tradeoffs_bytes(&body, control, resolved_refs.as_ref())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture_graph;
    use serde_json::json;
    use sidewinder_core::search::WorkBudget;

    #[test]
    fn tradeoffs_honors_single_shared_work_budget_for_all_modes() {
        let app = App::new(fixture_graph());
        for (mode, optimize) in [("bike", "comfort"), ("walk", "comfort"), ("car", "fewer-turns")] {
            let body = read(json!({
                "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
                "mode": mode,
                "optimize": optimize
            }))
            .unwrap();
            let full = app.tradeoffs(&body).unwrap();
            let total_work = full["meta"]["work"].as_u64().unwrap() as usize;
            assert!(total_work >= 20, "expected meaningful {mode} search work: {total_work}");

            let limit = total_work / 2;
            let control = SearchControl {
                work: Arc::new(WorkBudget::new(limit)),
                ..SearchControl::default()
            };
            let err = app.tradeoffs_controlled(&body, &control).unwrap_err();
            assert_eq!(err.code, "search_exhausted", "{mode}/{optimize}");
            assert!(
                control.work.used() <= limit,
                "{mode} shared budget exceeded: used {} > limit {}",
                control.work.used(),
                limit
            );
        }
    }

    #[test]
    fn notify_customizer_caps_both_internal_and_public_per_map() {
        // Synthetic ladder rungs pass CustomizeAccess::Off; even on baseline multi-leg
        // routes, each map is recorded at most once per request for Internal and Public.
        let map = Map::new(fixture_graph());
        let p = Params::builtin("safer", None).unwrap();
        let mut internal_seen = Vec::new();
        let mut public_seen = Vec::new();
        notify_customizer(CustomizeAccess::Internal, &map, &p, &mut internal_seen, &mut public_seen);
        notify_customizer(CustomizeAccess::Internal, &map, &p, &mut internal_seen, &mut public_seen);
        assert_eq!(internal_seen.len(), 1);
        assert!(public_seen.is_empty());

        notify_customizer(CustomizeAccess::Public, &map, &p, &mut internal_seen, &mut public_seen);
        notify_customizer(CustomizeAccess::Public, &map, &p, &mut internal_seen, &mut public_seen);
        assert_eq!(public_seen.len(), 1);

        notify_customizer(CustomizeAccess::Off, &map, &p, &mut internal_seen, &mut public_seen);
        assert_eq!(internal_seen.len(), 1);
        assert_eq!(public_seen.len(), 1);
    }

    #[test]
    fn tradeoffs_with_pass_by_shares_sweep_budget_and_reports_linear_work() {
        let app = App::new(fixture_graph());
        let body = read(json!({
            "waypoints": [
                [-90.2640, 38.6095],
                {"point": [-90.2555, 38.6075], "pass": true, "within": 100, "maxExtraDuration": 600},
                [-90.2425, 38.6032]
            ],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600
        }))
        .unwrap();
        let full_ctrl = SearchControl::request();
        let full = app.tradeoffs_controlled(&body, &full_ctrl).unwrap();
        let reported_work = full["meta"]["work"].as_u64().unwrap() as usize;
        let actual_used = full_ctrl.work.used();
        assert!(reported_work >= 20, "expected pass-by sweep work: {reported_work}");
        // Work must NOT double-count quadratically across candidates/legs:
        // reported work stays within actual root WorkBudget usage.
        assert!(
            reported_work <= actual_used,
            "meta.work ({reported_work}) exceeded actual WorkBudget used ({actual_used}) — double-counting regression"
        );

        // A tighter WorkBudget must fail with search_exhausted and NEVER allow
        // pass-by legs to escape the shared sweep_budget via `beside()`.
        let limit = (actual_used / 2).max(10);
        let tight = SearchControl {
            work: Arc::new(WorkBudget::new(limit)),
            ..SearchControl::default()
        };
        let err = app.tradeoffs_controlled(&body, &tight).unwrap_err();
        assert_eq!(err.code, "search_exhausted");
        assert!(
            tight.work.used() <= limit,
            "pass-by inside sweep_budget exceeded limit: used {} > limit {}",
            tight.work.used(),
            limit
        );
    }

    #[test]
    fn budget_rejects_detour_only_preferences_and_scofflaw_character_objectives() {
        // 1. `detour`-only preferences with `budget` (no other pref / character / optimize) -> 400.
        let detour_only: RouteBody = street::read(json!({
            "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
            "mode": "bike",
            "preferences": {"detour": 3.0},
            "budget": {"relativeTo": "safer", "extraDuration": 300}
        }))
        .unwrap();
        let err = validate_route_budget(&detour_only, None).err().expect("detour-only budget must fail");
        assert_eq!(err.code, "bad_request");

        // Combining `detour` with a real preference (`parks`) still succeeds.
        let detour_and_parks: RouteBody = street::read(json!({
            "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
            "mode": "bike",
            "preferences": {"detour": 3.0, "parks": 3.0},
            "budget": {"relativeTo": "safer", "extraDuration": 300}
        }))
        .unwrap();
        assert!(validate_route_budget(&detour_and_parks, None).is_ok());

        // 2. `relativeTo: "scofflaw"` refuses all 6 character optimization objectives
        // on both `/v1/tradeoffs` and `/v1/route` (`budget`), while allowing `comfort`/`flat`.
        for obj in ["vibrant", "indie", "nightlife", "food", "culture", "waterfront"] {
            let err_tf = read(json!({
                "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
                "mode": "bike",
                "relativeTo": "scofflaw",
                "optimize": obj
            }))
            .err()
            .unwrap_or_else(|| panic!("tradeoffs relativeTo=scofflaw optimize={obj} should fail"));
            assert_eq!(err_tf.code, "bad_request");

            let rb: RouteBody = street::read(json!({
                "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
                "mode": "bike",
                "optimize": obj,
                "budget": {"relativeTo": "scofflaw", "extraDuration": 300}
            }))
            .unwrap();
            let err_rb = validate_route_budget(&rb, None)
                .err()
                .unwrap_or_else(|| panic!("budget relativeTo=scofflaw optimize={obj} should fail"));
            assert_eq!(err_rb.code, "bad_request");
        }
        assert!(
            read(json!({
                "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
                "mode": "bike",
                "relativeTo": "scofflaw",
                "optimize": "flat"
            }))
            .is_ok()
        );
    }
}
