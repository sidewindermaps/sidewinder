//! `POST /v1/detours`: how much each of a list of stops adds to a trip.

use crate::admission::{queue_started, run_within_limits};
use crate::{App, Avoid, Problem, QUEUE_WAIT, point, stopped, street, too_far};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::{INF, Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::hierarchy::turn_table::{self, MatrixCell, SharedForwardQuery, TurnTable, TurnTableRphastQuery};
use sidewinder_core::search::{SearchControl, SearchStopped, Snap, Tree, WorkBudget};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
/// missed, as Safer wouldn't send a rider that way anyway.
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
    /// Walking sides: absent keeps the model's default (on for walks).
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

/// Sets a scope-abort flag if dropped before `disarm()` (on error or panic) so
/// a sibling search inside `App::join` stops promptly.
struct AbortOnErr<'a>(&'a AtomicBool);

impl Drop for AbortOnErr<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Minimum remaining budget before spawning a parallel sibling search; tiny
/// budgets stay sequential so aborted sibling work never over-charges them.
const PARALLEL_MIN_REMAINING: usize = 4096;

/// Sub-millisecond slack when comparing `extra_time` against `max_extra` so
/// `f32` accumulation differences between `Tree`, `TurnTable`, and `Route::time`
/// never drop `from`, `to`, or on-route stops at `maxExtraDuration = 0`.
const EXTRA_TIME_EPS_S: f64 = 1e-3;

/// Maximum per-side fallback legs resolved via `map.search_measured` before
/// switching to a single pruned `Tree` pass (bike/walk only).
const MAX_TT_SEARCH_FALLBACK_LEGS: usize = 8;

/// Merges two peer results from a scoped parallel pair using `scope_abort` and
/// isolated `WorkBudget`s charged back to `control.work` after join.
fn finish_pair(
    control: &SearchControl,
    r1: Result<(), SearchStopped>,
    r2: Result<(), SearchStopped>,
    settled: usize,
) -> Result<(), SearchStopped> {
    let charge = control.work.charge(settled);
    if control.is_cancelled() {
        return Err(SearchStopped::Cancelled);
    }
    if r1 == Err(SearchStopped::Exhausted) || r2 == Err(SearchStopped::Exhausted) || charge.is_err() {
        return Err(SearchStopped::Exhausted);
    }
    r1.and(r2)
}

#[derive(Clone, Copy)]
struct DetourTreeSpec<'a> {
    m: &'a Metric<'a>,
    sa: &'a Snap,
    sb: &'a Snap,
    limit: f32,
    car_ends: Option<&'a sidewinder_core::car::Ends>,
    need_fwd: bool,
    need_bwd: bool,
}

impl App {
    /// Runs `fwd.forward_to` and/or `bwd.backward_from` (in parallel via
    /// `self.join` whenever both are needed and the work budget permits
    /// deterministic execution), returning `(fwd, bwd)` on success or returning
    /// both trees to `map` on error.
    fn run_detour_trees(
        &self,
        map: &crate::map::Map,
        spec: DetourTreeSpec<'_>,
        control: &SearchControl,
    ) -> Result<(Tree, Tree), Problem> {
        let g = map.g;
        let DetourTreeSpec {
            m,
            sa,
            sb,
            limit,
            car_ends,
            need_fwd,
            need_bwd,
        } = spec;
        let (mut fwd, mut bwd) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
        if let Some(ends) = car_ends {
            if need_fwd {
                fwd.set_car_ends(ends.clone());
            }
            if need_bwd {
                bwd.set_car_ends(ends.clone());
            }
        }
        if control.is_cancelled() {
            map.return_trees(fwd, bwd);
            return Err(stopped(SearchStopped::Cancelled));
        }
        let initial_remaining = control.work.remaining();
        let res = if need_fwd && need_bwd && initial_remaining >= PARALLEL_MIN_REMAINING && control.max_settled > 0 {
            let scope_abort = Arc::new(AtomicBool::new(false));
            fwd.control = SearchControl {
                work: Arc::new(WorkBudget::new(initial_remaining)),
                ..control.with_abort(scope_abort.clone())
            };
            bwd.control = SearchControl {
                work: Arc::new(WorkBudget::new(initial_remaining)),
                ..control.with_abort(scope_abort.clone())
            };
            let (fr, br) = self.join(
                || {
                    let guard = AbortOnErr(&scope_abort);
                    fwd.forward_to(g, m, sa, sb, limit);
                    let r = fwd.result();
                    if r.is_ok() {
                        std::mem::forget(guard);
                    }
                    r
                },
                || {
                    let guard = AbortOnErr(&scope_abort);
                    bwd.backward_from(g, m, sb, sa, limit);
                    let r = bwd.result();
                    if r.is_ok() {
                        std::mem::forget(guard);
                    }
                    r
                },
            );
            finish_pair(control, fr, br, fwd.settled.saturating_add(bwd.settled))
        } else {
            let mut r = Ok(());
            if need_fwd {
                fwd.control = control.clone();
                fwd.forward_to(g, m, sa, sb, limit);
                r = fwd.result();
            } else {
                fwd.settled = 0;
            }
            if need_bwd && r.is_ok() {
                bwd.control = control.clone();
                bwd.backward_from(g, m, sb, sa, limit);
                r = bwd.result();
            } else if !need_bwd {
                bwd.settled = 0;
            }
            r
        };
        if let Err(reason) = res {
            map.return_trees(fwd, bwd);
            return Err(stopped(reason));
        }
        Ok((fwd, bwd))
    }

    /// Turn-table CCH fast path for `POST /v1/detours` on eligible public-network
    /// metrics: runs `one_to_many_bounded` (`sa -> stops`) and
    /// `many_to_one_bounded` (`stops -> sb`) in parallel, resolving any
    /// `Fallback` stops via `map.search_measured` (few bike/walk legs) or a
    /// single pruned `Tree` pass (exact parity for car/many fallbacks).
    #[allow(clippy::too_many_arguments)]
    fn detours_via_turn_table(
        &self,
        map: &crate::map::Map,
        tt: &TurnTable,
        m: &Metric,
        sa: &Snap,
        sb: &Snap,
        base: &sidewinder_core::route::Route,
        raw_stops: &[Vec<f64>],
        limit: f32,
        max_extra: f64,
        control: &SearchControl,
    ) -> Result<(Vec<Value>, usize), Problem> {
        let g = map.g;
        let is_car = m.is_car();
        let mut stops = vec![Value::Null; raw_stops.len()];
        let mut valid_idx = Vec::with_capacity(raw_stops.len());
        let mut snaps = Vec::with_capacity(raw_stops.len());
        for (i, raw) in raw_stops.iter().enumerate() {
            let Ok(p) = point(raw) else { continue };
            if !map.holds(p) {
                continue;
            }
            let Some(s) = map.snapper.snap(g, m, p, STOP_SNAP_M) else { continue };
            // Precondition: for car, `car::Ends::of(m, sa.edge, sb.edge)` is empty,
            // so any private/ends-only car stop is provably unreachable.
            if is_car && sidewinder_core::car::area_of(g, s.edge).is_some() {
                continue;
            }
            valid_idx.push(i);
            snaps.push(s);
        }
        if valid_idx.is_empty() {
            return Ok((stops, 0));
        }
        if control.is_cancelled() {
            return Err(stopped(SearchStopped::Cancelled));
        }

        // Strict slack above `limit` so boundary paths `c1 + c2 <= limit` are
        // never pruned by float rounding while rejecting far stops early.
        let tt_limit = if limit.is_finite() {
            (limit * (1.0 + 1e-4) + 1e-2).min(INF)
        } else {
            INF
        };

        let (mut fwd_q, mut fwd_rphast) = map
            .tt_matrices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));
        let (mut bwd_q, bwd_rphast) = map
            .tt_matrices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));

        let mut fwd_cells = vec![MatrixCell::Unreachable; snaps.len()];
        let mut bwd_cells = vec![MatrixCell::Unreachable; snaps.len()];
        let initial_remaining = control.work.remaining();
        let (fwd_res, bwd_res) = if initial_remaining >= PARALLEL_MIN_REMAINING && control.max_settled > 0 {
            let scope_abort = Arc::new(AtomicBool::new(false));
            let c_fwd = SearchControl {
                work: Arc::new(WorkBudget::new(initial_remaining)),
                ..control.with_abort(scope_abort.clone())
            };
            let c_bwd = SearchControl {
                work: Arc::new(WorkBudget::new(initial_remaining)),
                ..control.with_abort(scope_abort.clone())
            };
            let (fr, br) = self.join(
                || {
                    let guard = AbortOnErr(&scope_abort);
                    let r = fwd_q.one_to_many_bounded(tt, g, m, sa, &snaps, tt_limit, &c_fwd, &mut fwd_cells);
                    if r.is_ok() {
                        std::mem::forget(guard);
                    }
                    r
                },
                || {
                    let guard = AbortOnErr(&scope_abort);
                    let r = bwd_q.many_to_one_bounded(tt, g, m, &snaps, sb, tt_limit, &c_bwd, &mut bwd_cells);
                    if r.is_ok() {
                        std::mem::forget(guard);
                    }
                    r
                },
            );
            let s_fwd = fr.as_ref().copied().unwrap_or(0);
            let s_bwd = br.as_ref().copied().unwrap_or(0);
            let merged = finish_pair(control, fr.map(|_| ()), br.map(|_| ()), s_fwd.saturating_add(s_bwd));
            (merged.map(|()| s_fwd), Ok(s_bwd))
        } else {
            let fr = fwd_q.one_to_many_bounded(tt, g, m, sa, &snaps, tt_limit, control, &mut fwd_cells);
            let br = if fr.is_ok() {
                bwd_q.many_to_one_bounded(tt, g, m, &snaps, sb, tt_limit, control, &mut bwd_cells)
            } else {
                Ok(0)
            };
            (fr, br)
        };

        // Return both pooled query buffers cleanly before any fallback or error return.
        map.return_tt_matrix(fwd_q, std::mem::take(&mut fwd_rphast));
        map.return_tt_matrix(bwd_q, bwd_rphast);

        let mut settled = match (fwd_res, bwd_res) {
            (Ok(sf), Ok(sb_w)) => sf.saturating_add(sb_w),
            (Err(reason), _) | (_, Err(reason)) => return Err(stopped(reason)),
        };

        // Resolve legs: exact TT hits complete inline; fallbacks (via-bans,
        // defensive unpack checks) are batched so surviving stops stay exact.
        let mut fwd_vals: Vec<Option<(f32, f64, f64)>> = Vec::with_capacity(snaps.len());
        let mut bwd_vals: Vec<Option<(f32, f64, f64)>> = Vec::with_capacity(snaps.len());
        let mut need_fwd_fb = Vec::new();
        let mut need_bwd_fb = Vec::new();

        for (k, (&fc, &bc)) in fwd_cells.iter().zip(&bwd_cells).enumerate() {
            let f_val = match fc {
                MatrixCell::Reached { cost, distance, duration } => Some((cost, distance, duration)),
                MatrixCell::Unreachable => None,
                MatrixCell::Fallback(_) => None,
            };
            let b_val = match bc {
                MatrixCell::Reached { cost, distance, duration } => Some((cost, distance, duration)),
                MatrixCell::Unreachable => None,
                MatrixCell::Fallback(_) => None,
            };
            fwd_vals.push(f_val);
            bwd_vals.push(b_val);

            // If either leg is provably unreachable (or exceeds limit), no fallback is needed.
            if matches!(fc, MatrixCell::Unreachable) || matches!(bc, MatrixCell::Unreachable) {
                continue;
            }
            let f_fb = matches!(fc, MatrixCell::Fallback(_));
            let b_fb = matches!(bc, MatrixCell::Fallback(_));
            if f_fb {
                need_fwd_fb.push(k);
            }
            if b_fb {
                need_bwd_fb.push(k);
            }
        }

        let total_fb = need_fwd_fb.len() + need_bwd_fb.len();
        if total_fb > 0 {
            if !is_car && m.potential.is_some() && total_fb <= MAX_TT_SEARCH_FALLBACK_LEGS {
                for &k in &need_fwd_fb {
                    if let Some((c2, _, _)) = bwd_vals[k]
                        && c2 > limit
                    {
                        continue;
                    }
                    match map.search_measured(m, sa, &snaps[k], control, true) {
                        Ok((found, s)) => {
                            settled = settled.saturating_add(s);
                            fwd_vals[k] = found;
                        }
                        Err(reason) => return Err(stopped(reason)),
                    }
                }
                for &k in &need_bwd_fb {
                    // Skip leg 2 when leg 1 failed to reach the stop or already blew `limit`.
                    let Some((c1, _, _)) = fwd_vals[k] else { continue };
                    if c1 > limit {
                        continue;
                    }
                    match map.search_measured(m, &snaps[k], sb, control, true) {
                        Ok((found, s)) => {
                            settled = settled.saturating_add(s);
                            bwd_vals[k] = found;
                        }
                        Err(reason) => return Err(stopped(reason)),
                    }
                }
            } else {
                let empty_ends = is_car.then(sidewinder_core::car::Ends::empty);
                let (fwd_tree, bwd_tree) = self.run_detour_trees(
                    map,
                    DetourTreeSpec {
                        m,
                        sa,
                        sb,
                        limit,
                        car_ends: empty_ends.as_ref(),
                        need_fwd: !need_fwd_fb.is_empty(),
                        need_bwd: !need_bwd_fb.is_empty(),
                    },
                    control,
                )?;
                for &k in &need_fwd_fb {
                    fwd_vals[k] = fwd_tree.to_point(g, m, &snaps[k]).map(|(c, d, t)| (c, f64::from(d), f64::from(t)));
                }
                for &k in &need_bwd_fb {
                    bwd_vals[k] = bwd_tree.from_point(g, m, &snaps[k]).map(|(c, d, t)| (c, f64::from(d), f64::from(t)));
                }
                settled = settled.saturating_add(fwd_tree.settled + bwd_tree.settled);
                map.return_trees(fwd_tree, bwd_tree);
            }
        }

        for (k, &orig_i) in valid_idx.iter().enumerate() {
            let (Some((c1, d1, t1)), Some((c2, d2, t2))) = (fwd_vals[k], bwd_vals[k]) else {
                continue;
            };
            let extra_time = (t1 + t2 - base.time).max(0.0);
            if c1 + c2 <= limit && extra_time <= max_extra + EXTRA_TIME_EPS_S {
                stops[orig_i] = json!({
                    "extraDistance": (d1 + d2 - base.distance).max(0.0).round(),
                    "extraDuration": extra_time.round(),
                });
            }
        }
        Ok((stops, settled))
    }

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
        let car_ends = m.is_car().then(|| sidewinder_core::car::Ends::of(&m, sa.edge, sb.edge));
        let tt_eligible = turn_table::metric_eligible(&m).filter(|_| car_ends.as_ref().is_none_or(sidewinder_core::car::Ends::is_empty));
        let (stops, search_settled) = if let Some(tt) = tt_eligible {
            self.detours_via_turn_table(map, tt, &m, &sa, &sb, &base, &body.stops, limit, max_extra, control)?
        } else {
            let (fwd, bwd) = self.run_detour_trees(
                map,
                DetourTreeSpec {
                    m: &m,
                    sa: &sa,
                    sb: &sb,
                    limit,
                    car_ends: car_ends.as_ref(),
                    need_fwd: true,
                    need_bwd: true,
                },
                control,
            )?;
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
                    (c1 + c2 <= limit && extra_time <= max_extra + EXTRA_TIME_EPS_S).then(|| {
                        json!({
                            "extraDistance": (f64::from(d1 + d2) - base.distance).max(0.0).round(),
                            "extraDuration": extra_time.round(),
                        })
                    })
                })
                .map(|row| row.unwrap_or(Value::Null))
                .collect();
            let s = fwd.settled + bwd.settled;
            map.return_trees(fwd, bwd);
            (stops, s)
        };
        let settled = base.settled + search_settled;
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

    #[test]
    fn detours_budget_exhaustion_fails_cleanly_on_both_paths() {
        use sidewinder_core::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, turn_table, weights};
        use sidewinder_core::test_support::{Network, at};

        let side = 18usize;
        let mut nodes = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                nodes.push([-900_000_000 + x as i32 * 5000, 380_000_000 + y as i32 * 5000]);
            }
        }
        let mut net = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = (y * side + x) as u32;
                if x + 1 < side {
                    net.edge(a, a + 1);
                }
                if y + 1 < side {
                    net.edge(a, a + side as u32);
                }
            }
        }
        let g: &'static sidewinder_core::graph::Graph = Box::leak(Box::new(net.build()));
        let dir = std::env::temp_dir().join(format!("sw-detours-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let j = Junctions::of(g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let id = h.id();
        let hier_path = dir.join("b.swmap.hier");
        h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
        let p = Params::builtin("direct", None).unwrap();
        let wp = weights::Profile::of(g, "direct", &p);
        let wc = weights::customize(g, &h, &down, &wp);
        weights::write(&weights::path_for(&hier_path, &wp), g, &id, &wp, &wc, &json!({})).unwrap();
        let pool_w = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier_path, g).unwrap());
        let tp = turn_table::Profile::of(g, "direct", &p).unwrap();
        let tc = turn_table::customize(g, &h, &down, &tp);
        turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();
        let pool_tt = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier_path, g).unwrap());

        let app_w = crate::App::of(crate::Map::new(g).with_hierarchy(Some(pool_w))).with_workers(4);
        let app_tt = crate::App::of(crate::Map::new(g).with_hierarchy(Some(pool_tt))).with_workers(4);
        let a = at(g, 0, 0.2).point;
        let b = at(g, (g.n_edges() - 1) as u32, 0.8).point;
        let s = at(g, (g.n_edges() / 2) as u32, 0.5).point;
        let body: DetoursBody = crate::street::read(json!({"from": a, "to": b, "stops": [s], "profile": "direct", "maxExtraDuration": 600})).unwrap();

        let tight = SearchControl {
            max_settled: 2,
            ..SearchControl::default()
        };
        assert_eq!(app_w.detours_controlled(&body, &tight).unwrap_err().code, "search_exhausted");
        assert_eq!(app_tt.detours_controlled(&body, &tight).unwrap_err().code, "search_exhausted");
        assert_eq!(app_w.admission().search.available_permits(), 4);
        assert_eq!(app_tt.admission().search.available_permits(), 4);

        let tight_work = SearchControl {
            work: Arc::new(WorkBudget::new(3)),
            ..SearchControl::default()
        };
        assert_eq!(app_w.detours_controlled(&body, &tight_work).unwrap_err().code, "search_exhausted");
        assert_eq!(app_tt.detours_controlled(&body, &tight_work).unwrap_err().code, "search_exhausted");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
