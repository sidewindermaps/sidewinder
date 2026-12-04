//! `POST /v1/detours`: how much each of a list of stops adds to a trip.

use crate::admission::run;
use crate::{App, Avoid, Problem, point, stopped, street, too_far};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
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
        let map = self.plan(&[a, b])?[0];
        let g = map.g;
        let resolved = body.avoid.resolve(map, &p);
        let m = resolved.metric.clone();
        let (sa, sb) = (map.snap(&m, a)?, map.snap(&m, b)?);
        let base = map
            .search(&m, &sa, &sb, control)
            .map_err(|e| if control.work.exhausted() { stopped(SearchStopped::Exhausted) } else { e })?;
        let limit = base.weight + DETOUR_COST_PER_S * max_extra as f32 + DETOUR_COST_TURNS;
        let (mut fwd, mut bwd) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
        fwd.control = control.clone();
        bwd.control = control.clone();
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
    let body: DetoursBody = match crate::read_gated(&app, &grant, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    let what = street::log_line("detours", &street, body.stops.len());
    run(app, what, move |app, control| {
        app.detours_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
    })
    .await
}
