//! `POST /v1/matrix`: travel times from one point to many, in one shared
//! outward search, with Calm's distance cap checked point by point.

use crate::admission::run;
use crate::detours::{MAX_STOPS, STOP_SNAP_M};
use crate::{App, Avoid, Problem, off_map, point, stopped, street};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph;
use sidewinder_core::search::{SearchControl, SearchStopped, Snap, Tree};
use std::sync::Arc;
use std::time::Instant;

pub(crate) const DEFAULT_MAX_TIME_S: f64 = 1800.0;
pub(crate) const MAX_TIME_S: f64 = 3600.0;

/// Travel times from one point to many (`POST /v1/matrix`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MatrixBody {
    pub from: Vec<f64>,
    pub to: Vec<Vec<f64>>,
    #[serde(default)]
    /// Walking sides (#79): absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    #[serde(default = "default_max_time")]
    pub max_duration: f64,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

crate::street_request! { MatrixBody => Matrix }

pub(crate) fn default_max_time() -> f64 {
    DEFAULT_MAX_TIME_S
}

impl App {
    /// POST /v1/matrix: a shared outward search, with per-point cap checks.
    pub fn matrix(&self, body: &MatrixBody) -> Result<Value, Problem> {
        self.matrix_controlled(body, &SearchControl::request())
    }

    pub(crate) fn matrix_controlled(&self, body: &MatrixBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        let from = point(&body.from)?;
        if !(1..=MAX_STOPS).contains(&body.to.len()) {
            return Err(Problem::bad(format!("A matrix works with 1 to {MAX_STOPS} points at a time.")));
        }
        if !(body.max_duration >= 0.0 && body.max_duration.is_finite()) {
            return Err(Problem::bad("maxDuration is a number of seconds, 0 or more."));
        }
        // A point that can't be read is the request's fault, as on
        // `/v1/route`; one that's readable but off every map is null.
        let to = body.to.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
        let max_time = body.max_duration.min(MAX_TIME_S);
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        // The map whose own area holds the start, or else any that has it.
        let map = self
            .maps
            .iter()
            .find(|m| m.owns(from) && m.holds(from))
            .or_else(|| self.maps.iter().find(|m| m.holds(from)))
            .ok_or_else(off_map)?;
        let g = map.g;
        // Points are placed, and private streets opened at the ends, as
        // `/v1/route` does them (#86, #92).
        let resolved = body.avoid.resolve_for_route(map, &p);
        let m = resolved.metric.clone();
        let src = map.snap_point(&m, from)?;
        let opened = map.opened(&m);
        let snaps: Vec<Option<Snap>> = to
            .iter()
            .map(|&p| {
                if !map.holds(p) {
                    return None;
                }
                map.snapper.snap(g, opened.as_ref().unwrap_or(&m), p, STOP_SNAP_M)
            })
            .collect();
        // The tree opens the start's area of private streets, as a route
        // from it to a point outside every other area does. A point in
        // another area takes its route's own search instead, as its leg
        // opens that area too: a route to it never passes through another.
        let tree_m = map.leg_metric(&m, &src, &src);
        let view = |e: u32| map.rider_ends.then(|| sidewinder_core::rider_ends::View::for_leg(&m, src.edge, e)).flatten();
        let own: Vec<bool> = snaps.iter().map(|s| s.is_some_and(|s| view(s.edge) != view(src.edge))).collect();
        // A point a straight line at the mode's top speed can't reach in
        // time is null on any route, the tree's and the capped search's alike.
        // The search pauses once every other point's answer is final.
        let far: Vec<bool> = snaps
            .iter()
            .map(|s| s.as_ref().is_some_and(|s| out_of_reach(&p, graph::haversine(src.point, s.point), max_time)))
            .collect();
        // Each point in another area: its leg's uncapped search, as the
        // tree's answer would be (None: not such a point).
        let mut settled = 0;
        let mut own_rows: Vec<Option<Option<(f64, f64)>>> = vec![None; snaps.len()];
        for (i, s) in snaps.iter().enumerate() {
            let Some(s) = s.filter(|_| own[i] && !far[i]) else { continue };
            own_rows[i] = Some(match map.search(&map.leg_metric(&m, &src, &s), &src, &s, control) {
                Ok(r) => {
                    settled += r.settled;
                    Some((r.distance, r.time))
                }
                Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                Err(e) if e.code == "no_route" || e.code == "search_exhausted" => None,
                Err(e) => return Err(e),
            });
        }
        let pick = |want: bool| -> Vec<Snap> {
            snaps
                .iter()
                .zip(&far)
                .zip(&own)
                .filter(|&((_, &f), &o)| f == want && !o)
                .filter_map(|((s, _), _)| *s)
                .collect()
        };
        let (near, beyond) = (pick(false), pick(true));
        let (mut fwd, bwd) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
        fwd.control = control.clone();
        let mut paused = fwd.forward_time_reach(g, &tree_m, &src, max_time as f32, &near, &beyond);
        let answers = |fwd: &Tree, paused: bool| -> ReachRows {
            let tree: Vec<Option<(f64, f64)>> = snaps
                .iter()
                .zip(&own_rows)
                .map(|(s, own)| match own {
                    Some(row) => *row,
                    None => s
                        .as_ref()
                        .and_then(|s| fwd.to_point(g, &tree_m, s))
                        .map(|(_, d, t)| (f64::from(d), f64::from(t))),
                })
                .collect();
            // Whether each point needs /route's capped search: None for a
            // point beyond reach whose tree answer the pause left unknown.
            let needs = snaps
                .iter()
                .zip(&tree)
                .zip(&far)
                .map(|((s, t), &far)| {
                    (!(paused && far)).then(|| {
                        s.as_ref()
                            .is_some_and(|s| reach_needs_capped_search(&p, t.map(|(d, _)| d), graph::haversine(src.point, s.point), max_time))
                    })
                })
                .collect();
            (tree, needs)
        };
        let (mut tree, mut checks) = if fwd.result().is_ok() {
            answers(&fwd, paused)
        } else {
            (Vec::new(), Vec::new())
        };
        // The points beyond reach still count towards the capped searches'
        // limit when the whole search would have reached them on a route more
        // than twice the straight line. Only when they could tip the count, and
        // the count matters, does the search go on to find out.
        let certain = checks.iter().filter(|&&c| c == Some(true)).count();
        let unknown = checks.iter().filter(|c| c.is_none()).count();
        if paused && unknown > 0 && (1..=REACH_CAP_CHECKS).contains(&certain) && certain + unknown > REACH_CAP_CHECKS {
            fwd.resume(g, &tree_m);
            paused = false;
            if fwd.result().is_ok() {
                (tree, checks) = answers(&fwd, paused);
            }
        }
        if let Err(reason) = fwd.result() {
            map.return_trees(fwd, bwd);
            return Err(stopped(reason));
        }
        settled += fwd.settled;
        map.return_trees(fwd, bwd);
        control.request_result().map_err(stopped)?;
        // The points where Calm's distance cap could change the answer get
        // /route's capped search, if there are only a few. A chaser far behind
        // makes many: then every point keeps the tree's answer, as before the
        // cap reached reach, so one answer is never half one rule, half the other.
        let check = checks.iter().filter(|&&c| c == Some(true)).count() <= REACH_CAP_CHECKS;
        let mut points = Vec::with_capacity(snaps.len());
        for ((snap, tree), needs) in snaps.iter().zip(tree).zip(checks) {
            let Some(snap) = snap else {
                points.push(Value::Null);
                continue;
            };
            // Beyond reach, and paused before the tree said more: null, as
            // both the tree's answer and the capped search's would be.
            let Some(needs) = needs else {
                points.push(Value::Null);
                continue;
            };
            let row = if check && needs {
                match map.search_capped_controlled(&map.leg_metric(&m, &src, snap), &src, snap, control) {
                    Ok((r, _)) => {
                        settled += r.settled;
                        Some((r.distance, r.time))
                    }
                    Err(e) if e.code == "no_route" => None,
                    // The search's own work limit: the tree's answer stands.
                    Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                    Err(e) if e.code == "search_exhausted" => tree,
                    Err(e) => return Err(e),
                }
            } else {
                tree
            };
            points.push(
                row.filter(|&(_, t)| t <= max_time)
                    .map_or(Value::Null, |(d, t)| json!({"duration": t.round(), "distance": d.round()})),
            );
        }
        let mut out = json!({"attribution": *sidewinder_core::credit::MAP, "results": points, "meta": self.meta(started, Some(settled), &[map])});
        body.avoid.respond(&mut out, &[(&resolved, None)], false);
        Ok(out)
    }
}

/// A reach checks Calm's distance cap point by point for at most this many
/// points; past that, every point keeps the outward search's answer.
pub(crate) const REACH_CAP_CHECKS: usize = 8;

/// The reach tree's answer for each point, (metres, seconds), and whether each
/// needs /route's capped search (None: unknown when the search paused).
type ReachRows = (Vec<Option<(f64, f64)>>, Vec<Option<bool>>);

/// Whether a reach point needs /route's capped search rather than the tree's
/// answer (`tree_distance`, metres, when the tree reached it). Under the cap's
/// limit against the straight line (`plan::detour_limit`), it can't apply. A point the tree didn't
/// reach can't be reached in time on the model's own route, but a capped,
/// more direct one might: unless even a straight line at the mode's top
/// speed (a ferry's: 30 km/h by bike, 15 on foot) takes longer than allowed.
pub(crate) fn reach_needs_capped_search(p: &Params, tree_distance: Option<f64>, straight: f64, max_time: f64) -> bool {
    if p.detour_cap <= 0.0 {
        return false;
    }
    match tree_distance {
        Some(d) => d > sidewinder_core::plan::detour_limit(p, straight),
        None => straight <= top_speed(p) * max_time,
    }
}

/// The fastest a traveller can go on any stretch, metres a second: a ferry's
/// 30 km/h by bike and 15 on foot (bikes ride 18 km/h at most, 10% faster
/// downhill; walkers 5). A test holds every profile's stretches to it.
pub fn top_speed(p: &Params) -> f64 {
    if p.foot { 15.0 / 3.6 } else { 30.0 / 3.6 }
}

/// Whether a point `straight` metres from the start, as the crow flies, is
/// out of reach in `max_time` seconds on any route at all: every route is at
/// least that long, and no stretch is faster than `top_speed`. The slack
/// covers rounding in lengths and times.
pub(crate) fn out_of_reach(p: &Params, straight: f64, max_time: f64) -> bool {
    straight > top_speed(p) * max_time * 1.001 + 1.0
}

pub(crate) async fn matrix_handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body: MatrixBody = match crate::read_gated(&app, &grant, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // A plan's own most points, before any search; the engine's own limit
    // (`MAX_STOPS`) is checked with the rest of the request.
    if let Err(r) = crate::gates::size(&app, &grant, crate::gates::Size::MATRIX_POINTS, body.to.len(), |most| {
        format!("Your plan's matrix takes up to {most} points at a time.")
    }) {
        return *r;
    }
    let street = body.street().clone();
    let what = street::log_line("matrix", &street, body.to.len());
    run(app, what, move |app, control| {
        app.matrix_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_app() -> App {
        let mut n = crate::support::shortcut_network(2000.0);
        let mut previous = 0;
        for k in 0..200 {
            let mut point = n.nodes[0];
            point[0] -= (k + 1) * 100;
            let next = n.nodes.len() as u32;
            n.nodes.push(point);
            n.flags.push(0);
            n.edge(previous, next);
            previous = next;
        }
        App::new(Box::leak(Box::new(n.build())))
    }

    fn ends(app: &App) -> ([f64; 2], [f64; 2]) {
        let g = app.maps[0].g;
        (crate::support::at(g, 0, 0.5).point, crate::support::at(g, 2, 0.5).point)
    }

    #[test]
    fn reach_searches_only_points_a_capped_route_could_change() {
        let calm = Params::builtin("safer", None).unwrap();
        assert_eq!(calm.detour_cap, 2.0);
        assert!(!reach_needs_capped_search(&calm, Some(1900.0), 1000.0, 600.0), "under the cap");
        assert!(reach_needs_capped_search(&calm, Some(2100.0), 1000.0, 600.0), "over it");
        assert!(reach_needs_capped_search(&calm, None, 4900.0, 600.0), "30 km/h could make it");
        assert!(!reach_needs_capped_search(&calm, None, 5100.0, 600.0), "nothing could");
        let walk = Params { foot: true, ..calm.clone() };
        assert!(reach_needs_capped_search(&walk, None, 2400.0, 600.0));
        assert!(!reach_needs_capped_search(&walk, None, 2600.0, 600.0));
        let uncapped = Params { detour_cap: 0.0, ..calm };
        assert!(!reach_needs_capped_search(&uncapped, None, 10.0, 600.0));
    }

    #[test]
    fn many_capped_reach_points_keep_the_trees_answers() {
        let app = cap_app();
        let (a, b) = ends(&app);
        let reach = |n: usize| {
            let points: Vec<_> = (0..n).map(|_| b).collect();
            app.matrix(&crate::street::read(json!({"from": a, "to": points, "maxDuration": 3600.0})).unwrap())
                .unwrap()
        };
        let r = app.route(&crate::street::read(json!({"waypoints": [a, b]})).unwrap()).unwrap();
        let few = reach(REACH_CAP_CHECKS);
        let many = reach(REACH_CAP_CHECKS + 1);
        for p in few["results"].as_array().unwrap() {
            assert_eq!(
                (p["duration"].as_f64(), p["distance"].as_f64()),
                (r["duration"].as_f64(), r["distance"].as_f64()),
                "{few}"
            );
        }
        let first = &many["results"][0];
        assert!(first["distance"].as_f64() > r["distance"].as_f64(), "the tree's own, uncapped route: {many}");
        assert!(many["results"].as_array().unwrap().iter().all(|p| p == first), "{many}");
        let tree = app
            .matrix(&crate::street::read(json!({"from": a, "to": [b], "maxDuration": 3600.0, "profile": "safer"})).unwrap())
            .unwrap();
        assert!(
            many["meta"]["work"].as_u64() < tree["meta"]["work"].as_u64(),
            "no per-point searches: {many} {tree}"
        );
    }

    #[test]
    fn exhausted_trees_are_errors_instead_of_null_points_or_stops() {
        let app = cap_app();
        let (a, b) = ends(&app);
        let control = SearchControl {
            max_settled: 3,
            ..SearchControl::default()
        };
        let err = app
            .matrix_controlled(
                &crate::street::read(json!({"from": a, "to": [b], "profile": "direct", "maxDuration": 10000})).unwrap(),
                &control,
            )
            .unwrap_err();
        assert_eq!(err.code, "search_exhausted");
        let err = app
            .detours_controlled(
                &crate::street::read(json!({"from": a, "to": a, "stops": [b], "maxExtraDuration": 10000})).unwrap(),
                &control,
            )
            .unwrap_err();
        assert_eq!(err.code, "search_exhausted");
    }
}
