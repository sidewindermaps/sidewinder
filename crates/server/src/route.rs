//! `POST /v1/route`: a trip through its stops, past its pass-by points and
//! the places worth seeing it asks for, on each leg's map.

use crate::admission::{before_search, queue_started, run_within_limits};
use crate::cues::{Cue, Cues};
use crate::gates::Capability;
use crate::shape::{Leg, shape_legs_cued};
use crate::{
    App, Avoid, DISCONNECTED_MAPS, Map, PassPlaces, Problem, QUEUE_WAIT, Waypoint, clients, cues, gates, pass_by, pass_places, profiles, read_body, refs,
    street,
};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph;
use sidewinder_core::plan;
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, Snap};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

pub(crate) const MAX_POINTS: usize = 30;

/// A route (`POST /v1/route`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RouteBody {
    #[serde(default)]
    pub park_names: bool,
    #[serde(default)]
    pub ramp_crossings: bool,
    /// [lng, lat] each, a stop (anything after the first two numbers is
    /// ignored); or an object, a stop or a pass-by point (`pass_by`, #135).
    pub waypoints: Vec<Waypoint>,
    #[serde(default)]
    /// Walking sides (#79): absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// Places worth seeing, passed on the way (#136, `pass_places`).
    #[serde(default)]
    pub pass_places: Option<PassPlaces>,
    /// What the turn steps say beside a direction (#41, `cues`).
    #[serde(default)]
    pub cues: Vec<Cue>,
    /// The street choice, resolved (`street::read`).
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
    /// Whether a long leg with no close estimate may ask the region's
    /// customizer for its profile's own weights (#87, milestone 6): internal
    /// keys only; never read from a request's JSON.
    #[serde(skip)]
    pub customize: bool,
}

crate::street_request! { RouteBody => Route }

impl App {
    /// POST /v1/route.
    pub fn route(&self, body: &RouteBody) -> Result<Value, Problem> {
        self.route_controlled(body, &SearchControl::request())
    }

    pub(crate) fn route_controlled(&self, body: &RouteBody, control: &SearchControl) -> Result<Value, Problem> {
        self.route_for_client(body, control, true)
    }

    pub(crate) fn route_for_client(&self, body: &RouteBody, control: &SearchControl, _driving: bool) -> Result<Value, Problem> {
        self.route_with_cost(body, control).map(|(answer, _)| answer)
    }

    pub(crate) fn route_with_cost(&self, body: &RouteBody, control: &SearchControl) -> Result<(Value, f64), Problem> {
        let started = Instant::now();
        // The stops make the legs; pass-by points ride on them (#135).
        let (points, mut pass_bys) = pass_by::read(&body.waypoints, MAX_POINTS)?;
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        // Places worth seeing (#136): checked before anything is searched.
        let pass_places = match &body.pass_places {
            Some(ask) => {
                pass_places::refuse(p.is_car(), &pass_bys)?;
                Some(ask.check(p.foot)?)
            }
            None => None,
        };
        pass_by::refuse_drive(&pass_bys, p.is_car())?;
        let cues = Cues::of(&body.cues);
        cues::refuse(p.is_car(), cues)?;
        // A pass-by point sent with a place (#136) is passed at its outline's
        // edge, where the places index has one.
        if let Some(source) = &self.place_source {
            for pb in pass_bys.iter_mut() {
                if let Some(asked) = &pb.place
                    && let Some((point, polygons)) = source.outline(pb.point, asked)
                {
                    pb.outline = pass_places::Outline::new(point, polygons).map(Arc::new);
                }
            }
        }
        // A drive: only on maps with car facts, and no leg over 100 km in
        // a straight line unless its map's hierarchy serves the car (#87
        // 7f). Both before snapping; a far leg off every map is too far, as
        // it was before the cap could lift.
        let far = |i: usize| p.is_car() && plan::car_leg_too_far(points[i], points[i + 1]);
        let plan = match self.plan(&points) {
            Err(_) if (0..points.len() - 1).any(far) => {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            plan => plan?,
        };
        if (0..points.len() - 1).any(|i| far(i) && !plan[i].drives_far(&p)) {
            return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
        }
        if p.is_car() && plan.iter().any(|map| map.g.car_ways.is_empty()) {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        // A drive's legs share one allowance (`car::REQUEST_WORK`); other
        // trips give each leg its own.
        let drive = p.is_car().then(|| control.shared(sidewinder_core::car::REQUEST_WORK));
        // Resolve once on each searched map, even when several legs use it.
        let mut resolved = HashMap::new();
        for &map in &plan {
            resolved
                .entry(map as *const Map as usize)
                .or_insert_with(|| body.avoid.resolve_for_route(map, &p));
        }
        let resolved: Vec<_> = plan.iter().map(|&map| &resolved[&(map as *const Map as usize)]).collect();
        let metrics: Vec<_> = resolved.iter().map(|r| r.metric.clone()).collect();
        // Each leg's ends, snapped on its map: a stop where the trip changes
        // map is snapped on both.
        let mut ends: Vec<(Snap, Snap)> = Vec::with_capacity(plan.len());
        for (i, w) in points.windows(2).enumerate() {
            let (map, m) = (plan[i], &metrics[i]);
            let a = match ends.last() {
                Some(&(_, b)) if std::ptr::eq(plan[i - 1], map) => b,
                _ => map.snap_point(m, w[0])?,
            };
            if let Some(&(_, previous)) = ends.last()
                && !std::ptr::eq(plan[i - 1].g, map.g)
                && graph::haversine(previous.point, a.point) > 50.0
            {
                return Err(Problem::new(422, "disconnected_maps", DISCONNECTED_MAPS));
            }
            ends.push((a, map.snap_point(m, w[1])?));
        }
        let mut leg_controls = Vec::with_capacity(plan.len());
        let mut leg_metrics = Vec::with_capacity(plan.len());
        let mut searched = Vec::with_capacity(plan.len());
        for i in 0..plan.len() {
            let (map, m) = (plan[i], &metrics[i]);
            let mut leg = control.leg_of(drive.as_ref());
            let (a, b) = ends[i];
            if profiles::preparing_leg(map, &m.p, a.point, b.point) {
                leg.max_settled = leg.max_settled.max(profiles::PREPARING_SETTLED);
                // Its own weights, made in the background where the
                // region's customizer is on and the key may ask; this
                // leg goes on as it is.
                if body.customize {
                    map.prepare(&m.p);
                }
            }
            let passing: Vec<&pass_by::PassBy> = pass_bys.iter().filter(|x| x.leg == i).collect();
            let search = |a: &Snap, b: &Snap| {
                let leg_metric = map.leg_metric(m, a, b);
                let (found, first) = if passing.is_empty() {
                    let (found, ladder) = map.search_capped_with(&leg_metric, a, b, &leg, None, usize::MAX);
                    (found.map(|(r, m)| (r, m, Vec::new())), ladder.first)
                } else {
                    map.search_passing_counted(&leg_metric, a, b, &leg, &passing, pass_by::PASS_WORK)
                };
                (found, leg_metric, first)
            };
            let (mut found, mut leg_metric, mut first) = search(&a, &b);
            // An end shut in a small piece of the map (#99): moved to the
            // nearest street off it, within 500 m, and searched again. A
            // stop the leg before ended at stays where it ended.
            if matches!(&found, Err(e) if e.code == "no_route") && !m.is_car() {
                let move_a = i == 0 || !std::ptr::eq(plan[i - 1], map);
                let opened = map.opened(m);
                if let Some((na, nb)) = map.snapper.off_islands(map.g, opened.as_ref().unwrap_or(m), &leg_metric, &a, &b, move_a)
                    && let (again @ Ok(_), again_metric, again_first) = search(&na, &nb)
                {
                    (found, leg_metric) = (again, again_metric);
                    first = first.max(again_first);
                    ends[i] = (na, nb);
                    if i + 1 < plan.len() && std::ptr::eq(plan[i + 1], map) {
                        ends[i + 1].0 = nb;
                    }
                }
            }
            // A costly leg asks for its profile's own weights afterwards
            // (#84), so the next one like it is searched exactly; this one
            // has its answer already, or ran out, or its client went away.
            // Costly by its first search, the one its own weights speed up.
            if body.customize && profiles::costly_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first) {
                map.prepare(&m.p);
            }
            profiles::log_long_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first);
            searched.push(found?);
            leg_controls.push(leg);
            leg_metrics.push(leg_metric);
        }
        let mut routes = Vec::with_capacity(searched.len());
        let mut metrics: Vec<Arc<Metric<'static>>> = Vec::with_capacity(searched.len());
        let mut outcomes = Vec::with_capacity(searched.len());
        for (r, m, o) in searched {
            routes.push(r);
            metrics.push(m);
            outcomes.push(o);
        }
        let mut settled: usize = routes.iter().map(|r| r.settled).sum();
        // Places worth seeing (#136): the plain route above, then the route
        // past the places picked along it, where one passes the checks.
        let passed_places = match &pass_places {
            None => None,
            Some(ask) => {
                let plain: Vec<(Route, Arc<Metric<'static>>)> = routes.iter().cloned().zip(metrics.iter().cloned()).collect();
                let trip = pass_places::Trip {
                    p: &p,
                    plan: &plan,
                    metrics: &leg_metrics,
                    controls: &leg_controls,
                    ends: &ends,
                    stops: &points,
                    ramp_crossings: body.ramp_crossings,
                    work: pass_by::PASS_WORK,
                };
                let mut outcome = self.pass_places(ask, &trip, &plain)?;
                settled += outcome.work;
                if let Some(legs) = outcome.legs.take() {
                    routes.clear();
                    metrics.clear();
                    for (r, m) in legs {
                        routes.push(r);
                        metrics.push(m);
                    }
                }
                Some((ask.clone(), outcome))
            }
        };
        let legs: Vec<Leg> = plan
            .iter()
            .zip(&metrics)
            .zip(&routes)
            .map(|((map, m), route)| Leg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route,
            })
            .collect();
        let (mut out, _, corners) = shape_legs_cued(&p, &legs, body.ramp_crossings, body.park_names, cues, |out, kept| {
            if !pass_bys.is_empty() {
                out["passes"] = pass_by::answer(&pass_bys, &outcomes, &routes, kept);
            }
            if let Some((ask, outcome)) = &passed_places {
                out["passPlaces"] = outcome.answer(out, ask.within());
            }
        });
        // Landmarks at the turns' corners (#41): one read of the places along the line.
        let landmarks = cues.landmark.then(|| self.landmarks(&mut out, &corners));
        out["attribution"] = sidewinder_core::credit::ELEVATION.clone();
        out["meta"] = self.meta(started, Some(settled), &plan);
        if routes.iter().any(|r| r.cap_skipped) {
            // A leg's detour cap went unchecked or unmet for want of work.
            out["meta"]["detourCapSkipped"] = json!(true);
        }
        if let Some((_, outcome)) = &passed_places {
            // The places index consulted, as places answers say it, and the
            // credits of the places named, each credit once (OpenStreetMap's,
            // in the one shape, is the map's already).
            out["meta"]["places"] = json!(outcome.snapshot.iter().collect::<Vec<_>>());
            sidewinder_core::credit::merge(out["attribution"].as_array_mut().expect("credits"), &outcome.credits);
        }
        if let Some(landmarks) = landmarks {
            landmarks.answer(&mut out);
        }
        body.avoid.respond(
            &mut out,
            &resolved.iter().zip(&routes).map(|(r, route)| (*r, Some(route))).collect::<Vec<_>>(),
            true,
        );
        Ok((out, routes.iter().map(|r| f64::from(r.weight)).sum()))
    }
}

pub(crate) async fn route_handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let access = grant.access;
    let (mut body, mut uses): (RouteBody, Vec<Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let street = body.street().clone();
    let car = street.mode == "car";
    if car {
        match gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return r,
        }
    }
    // The request gates (design 3.1): pass-by points, places passed, and a
    // long leg between two stops. Points the route can't read are its own
    // checks' to refuse.
    if body.waypoints.iter().any(|w| matches!(w, Waypoint::Object(o) if o.pass)) {
        uses.push(Capability::PASS_BY);
    }
    if body.pass_places.is_some() {
        uses.push(Capability::PASS_PLACES);
    }
    // Stops given by ref (`refs`): what the ids need of the plan checked
    // first, so a key that can't look them up never does; then each made
    // the point its trip ends at, under the route's own model, before the
    // long-leg gate measures the legs.
    let refs = if refs::asked(&body.waypoints).next().is_some() {
        let what = street::log_line("route", &street, body.waypoints.len());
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
            return r;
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
            Some((read, Ok(refs))) => {
                body = read;
                Some(refs)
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
        return r;
    }
    body.customize = access == clients::Access::Internal;
    let what = street::log_line("route", &street, body.waypoints.len());
    run_within_limits(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
        app.route_for_client(&body, control, car).map(|mut out| {
            if let Some(refs) = &refs {
                refs.answer(&mut out);
            }
            street::with_profile(app, out, &street)
        })
    })
    .await
}

#[cfg(test)]
mod island_tests;
#[cfg(test)]
mod private_street_tests;
