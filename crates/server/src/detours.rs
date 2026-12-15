//! `POST /v1/detours`: how much each of a list of stops adds to a trip.

use crate::admission::{queue_started, run_within_limits};
use crate::{App, Avoid, Problem, QUEUE_WAIT, point, stopped, street, too_far};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph;
use sidewinder_core::search::{SearchControl, SearchStopped, Tree};
use std::sync::Arc;
use std::time::Instant;

/// Detours' start and finish more than this far apart, as the crow flies, are
/// refused. Routes have no distance cap since 0.25.0 (2026-10-24): the
/// search limit (8 million settled per search) bounds their work instead.
pub(crate) const MAX_STRETCH_M: f64 = 90.0 * 1609.344;

pub(crate) const MAX_STOPS: usize = 200;

/// A stop further than this from a street it could be reached by has no detour.
pub(crate) const STOP_SNAP_M: f64 = 200.0;
/// How far the detour searches reach past the trip's own cost: this much per
/// second of extra riding allowed, plus a few turns' worth. Generous for
/// ordinary streets; a stop that is only reachable along busier ones may be
/// missed, as Calm wouldn't send a rider that way anyway.
pub(crate) const DETOUR_COST_PER_S: f32 = 3.0;
pub(crate) const DETOUR_COST_TURNS: f32 = 120.0;
/// Detours' default: six minutes of extra riding.
pub const DEFAULT_MAX_EXTRA_S: f64 = 360.0;
/// More than this counts as this: the trees for a longer detour would reach
/// across a whole region.
pub(crate) const MAX_EXTRA_S: f64 = 1800.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DetoursBody {
    pub from: Vec<f64>,
    pub to: Vec<f64>,
    pub stops: Vec<Vec<f64>>,
    #[serde(default)]
    /// Walking sides (#79): absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// Leave out stops that add more than this many seconds of riding.
    #[serde(default = "default_max_extra")]
    pub max_extra_duration: f64,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

crate::street_request! { DetoursBody => Detours }

pub(crate) fn default_max_extra() -> f64 {
    DEFAULT_MAX_EXTRA_S
}

/// Bounded upper estimate on model cost per second of travel along a detour leg.
/// For plain `fastest` driving, stretch and turn costs equal travel seconds (`1.0`);
/// penalized car styles (`no-highways`, distance influence, or lowered class/toll/ferry
/// priorities) scale up to 5× so pruning stays tight without blowing search budgets
/// (just like `DETOUR_COST_PER_S` for bike `safer`: stops only reachable along heavily
/// avoided stretches such as toll roads under `avoidTolls` may be omitted as `null`).
pub(crate) fn detour_cost_per_s(p: &Params) -> f64 {
    if !p.is_car() {
        return f64::from(DETOUR_COST_PER_S);
    }
    let road_extra = f64::from(p.car_motorway_extra.max(p.car_trunk_extra).max(0.0));
    let dist_per_s = f64::from(sidewinder_core::car::MAX_KMH) / 3.6 * f64::from(p.distance_influence.max(0.0)) / 1000.0;
    let min_class = p.class_dials.iter().copied().filter(|d| d.is_finite() && *d > 0.0).fold(1.0f32, f32::min);
    let toll = if p.car_toll_priority.is_finite() && p.car_toll_priority > 0.0 {
        p.car_toll_priority.min(1.0)
    } else {
        1.0
    };
    let ferry = if p.car_ferry_priority.is_finite() && p.car_ferry_priority > 0.0 {
        p.car_ferry_priority.min(1.0)
    } else {
        1.0
    };
    let dial_scale = (1.0 / (f64::from(min_class) * f64::from(toll) * f64::from(ferry))).min(5.0);
    (1.0 + road_extra) * dial_scale + dist_per_s
}

fn detour_cost_turns(p: &Params) -> f32 {
    if !p.is_car() {
        return DETOUR_COST_TURNS;
    }
    10.0f32.max(6.0 * p.car_turn_extra.max(0.0) + 6.0 * p.car_bend_extra.max(0.0))
}

impl App {
    /// POST /v1/detours: how much each stop adds to the trip from `from` to
    /// `to`, in two searches (out from the start, back from the finish)
    /// whatever the number of stops.
    pub fn detours(&self, body: &DetoursBody) -> Result<Value, Problem> {
        self.detours_controlled(body, &SearchControl::request())
    }

    pub(crate) fn detours_controlled(&self, body: &DetoursBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        let (a, b) = (point(&body.from)?, point(&body.to)?);
        if graph::haversine(a, b) > MAX_STRETCH_M {
            return Err(Problem::new(400, "too_far", too_far(body.street().mode)));
        }
        if body.stops.len() > MAX_STOPS {
            return Err(Problem::bad(format!("Detours work with up to {MAX_STOPS} stops at a time.")));
        }
        let max_extra = body.max_extra_duration;
        if !(max_extra >= 0.0 && max_extra.is_finite()) {
            return Err(Problem::bad("maxExtraDuration is a number of seconds, 0 or more."));
        }
        let max_extra = max_extra.min(MAX_EXTRA_S);
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let far = p.is_car() && sidewinder_core::plan::car_leg_too_far(a, b);
        let map = match self.plan(&[a, b]) {
            Err(_) if far => return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR)),
            plan => plan?[0],
        };
        if far && !map.drives_far(&p) {
            return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
        }
        if p.is_car() && map.g.car_ways.is_empty() {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        let drive = p
            .is_car()
            .then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        let control = drive.as_ref().unwrap_or(control);
        let g = map.g;
        let resolved = body.avoid.resolve(map, &p);
        let m = resolved.metric.clone();
        let (sa, sb) = (map.snap(&m, a)?, map.snap(&m, b)?);
        let m = if m.p.car_turn_per_km > 0.0 {
            Arc::new(m.for_drive_leg(graph::haversine(sa.point, sb.point)))
        } else {
            m
        };
        let base = map
            .search(&m, &sa, &sb, control)
            .map_err(|e| if control.work.exhausted() { stopped(SearchStopped::Exhausted) } else { e })?;
        let limit = base.weight + (detour_cost_per_s(&m.p) * max_extra) as f32 + detour_cost_turns(&m.p);
        let (mut fwd, mut bwd) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
        fwd.control = control.clone();
        bwd.control = control.clone();
        if m.is_car() {
            let ends = sidewinder_core::car::Ends::of(&m, sa.edge, sb.edge);
            fwd.set_car_ends(ends.clone());
            bwd.set_car_ends(ends);
        }
        fwd.forward(g, &m, &sa, sb.point, limit);
        if fwd.result().is_ok() {
            bwd.backward(g, &m, &sb, sa.point, limit);
        }
        if let Err(reason) = fwd.result().and(bwd.result()) {
            map.return_trees(fwd, bwd);
            return Err(stopped(reason));
        }
        let stops: Vec<Value> = body
            .stops
            .iter()
            .map(|p| {
                let p = point(p).ok()?;
                if !map.holds(p) {
                    return None;
                }
                let s = map.snapper.snap(g, &m, p, STOP_SNAP_M)?;
                let (c1, d1, t1) = fwd.to_point(g, &m, &s)?;
                let (c2, d2, t2) = bwd.from_point(g, &m, &s)?;
                let extra_time = (f64::from(t1 + t2) - base.time).max(0.0);
                (c1 + c2 <= limit && extra_time <= max_extra).then(|| {
                    json!({
                        "extraDistance": (f64::from(d1 + d2) - base.distance).max(0.0).round(),
                        "extraDuration": extra_time.round(),
                    })
                })
            })
            .map(|row| row.unwrap_or(Value::Null))
            .collect();
        let settled = base.settled + fwd.settled + bwd.settled;
        map.return_trees(fwd, bwd);
        control.request_result().map_err(stopped)?;
        let mut out = json!({
            "attribution": *sidewinder_core::credit::MAP,
            "distance": base.distance.round(),
            "duration": base.time.round(),
            "stops": stops,
            "meta": self.meta(started, Some(settled), &[map]),
        });
        body.avoid.respond(&mut out, &[(&resolved, Some(&base))], true);
        Ok(out)
    }
}

pub(crate) async fn detours_handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (DetoursBody, Vec<crate::gates::Capability>) = match crate::read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    let car = street.mode == "car";
    if car {
        match crate::gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    let what = street::log_line("detours", &street, body.stops.len());
    run_within_limits(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
        app.detours_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sidewinder_core::preferences::{self, Modifiers, Preferences};

    #[test]
    fn detour_cost_per_s_scales_toll_ferry_and_class_dials_without_scaling_distance() {
        let fastest = Params::builtin("car", None).unwrap();
        assert!((detour_cost_per_s(&fastest) - 1.0).abs() < 1e-6);

        let no_hw = Params::builtin("car-no-highways", None).unwrap();
        assert!((detour_cost_per_s(&no_hw) - (1.0 + f64::from(no_hw.car_motorway_extra))).abs() < 1e-6);

        let blank = Params::builtin("car-blank", None).unwrap();
        let expected_blank = 1.0 + f64::from(sidewinder_core::car::MAX_KMH) / 3.6 * f64::from(blank.distance_influence) / 1000.0;
        assert!((detour_cost_per_s(&blank) - expected_blank).abs() < 1e-6);

        let prefs = Preferences::parse(preferences::Mode::Car, r#"{"tolls": 0.2}"#).unwrap();
        let low_tolls = preferences::finish("car", "fastest", &fastest, prefs, Modifiers::default()).unwrap().params;
        assert!((detour_cost_per_s(&low_tolls) - 5.0).abs() < 1e-3);

        let avoid_tolls = preferences::finish(
            "car",
            "fastest",
            &fastest,
            Preferences::none(preferences::Mode::Car),
            Modifiers {
                avoid_tolls: true,
                ..Modifiers::default()
            },
        )
        .unwrap()
        .params;
        assert!((detour_cost_per_s(&avoid_tolls) - 5.0).abs() < 1e-6);
    }
}
