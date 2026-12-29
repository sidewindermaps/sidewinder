//! Planning a trip between two points: snap both, search, put the route together.

use crate::car;
use crate::cost::{self, Metric, Params};
use crate::graph::{Graph, haversine};
use crate::hierarchy::TurnTable;
use crate::hierarchy::turn_table::ParametricSpec;
use crate::route::{self, Route};
use crate::search::{Found, Search, Snap, portion};
use crate::snap::Snapper;
use anyhow::{Context, Result};
use std::ops::Deref;

mod distance;

/// How far from the nearest usable street a point may be, metres.
pub const SNAP_M: f64 = 500.0;

const NOT_NEAR: &str = "One of those points isn't near a street or path. Try moving it.";
const NO_WAY: &str = "There's no way through between those points.";

/// Whether a drive's leg is longer in a straight line than a drive plans
/// (`car::LEG_MAX_M`): 400 `too_far`, before any search.
pub fn car_leg_too_far(a: [f64; 2], b: [f64; 2]) -> bool {
    haversine(a, b) > car::LEG_MAX_M
}

/// The distance influences tried, in turn, when a leg runs past its detour cap.
pub const DETOUR_STEPS: [f32; 5] = [400.0, 800.0, 1600.0, 3200.0, 6400.0];

/// A route more than this many times its limit starts the ladder at
/// FAR_STEP: on a long leg, 400 and 800 don't close tens of kilometres, and
/// each costs a search as long as Calm's own (LA > Oceanside: 1.4 s each).
const FAR_OVER: f64 = 1.25;
const FAR_STEP: f32 = 1600.0;

/// A route at most this many times its limit climbs the ladder rung by rung:
/// 400 or 800 closes most such legs. Further over, the ladder is bisected,
/// from 1600 on the full ladder: on 77 capped Missouri legs, 13%
/// fewer junctions settled than climbing, where bisecting every leg settled
/// 11% more (a high rung's search settles more than a low one's).
const NEAR_OVER: f64 = 1.1;

/// How long a leg's route may run against a reference distance (Direct's
/// route, or the straight line, which Direct can't beat): `detour_cap` times
/// it, and no more than `detour_extra_m` longer where that's set.
pub fn detour_limit(p: &Params, reference: f64) -> f64 {
    let ratio = f64::from(p.detour_cap) * reference;
    if p.detour_extra_m > 0.0 {
        ratio.min(reference + f64::from(p.detour_extra_m))
    } else {
        ratio
    }
}

/// The model a capped leg's route is measured against (`capped`): Direct,
/// on the same sides as `m` when it walks them.
pub fn direct_params(m: &Metric) -> Option<Params> {
    let mut direct = Params::builtin(if m.sided() { "walk-direct" } else { "direct" }, None).ok()?;
    if m.sided() {
        direct.sides = true;
        direct.absent_side_factor = m.p.absent_side_factor;
    }
    Some(direct)
}

/// The distance influences a capped leg may try, lowest first: the ladder
/// above the model's own, from FAR_STEP when the route is far over its
/// limit. The first that fits is the one taken, whichever order they're
/// searched in (`capped_with`).
pub fn detour_steps(p: &Params, distance: f64, limit: f64) -> Vec<f32> {
    let first = if distance > FAR_OVER * limit { FAR_STEP } else { 0.0 };
    DETOUR_STEPS.into_iter().filter(|&d| d > p.distance_influence && d >= first).collect()
}

/// A leg's route under the model's detour cap: when
/// the route runs more than `detour_cap` times Direct's distance on the same
/// leg, or more than `detour_extra_m` past it (`detour_limit`), the model is searched again with its distance influence raised in
/// steps until the route fits, and if none does the last step's route
/// stands (still the model's rules, never Direct's). The lowest step that
/// fits is found climbing when the route is near its limit, else bisecting
/// where the searches are exact. If Direct's reference or a retry
/// runs out of work before one fits, the route so far stands (the highest
/// step tried, else the model's own), marked `cap_skipped`. Direct is only
/// searched when the route is longer than the straight-line limit and a
/// bounded, relaxed distance proof cannot rule out a shorter Direct route.
/// `metric_for` gives the metric for a model; the route is returned with the
/// metric it was found under when that's a retry's, and `settled` counts
/// every search made.
pub fn capped<'g, R: Deref<Target = Metric<'g>>>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    a: &Snap,
    b: &Snap,
    metric_for: impl FnMut(Params) -> R,
) -> Option<(Route, Option<R>)> {
    capped_inner(search, g, m, CappedLeg { a, b, single_leg: true }, metric_for, |search, m| {
        search.route(g, m, a, b)
    })
    .map(|(r, rm, _)| (r, rm))
}

/// `capped`, with each search (the model's, Direct's reference and every
/// retry) made by `find`: a leg past pass-by points searches them
/// all past the same points (`Search::route_passing`), so its route is
/// held to Direct's past them too. The straight line and the distance
/// proof still bound such a route, as any from `a` to `b`.
pub fn capped_with<'g, R: Deref<Target = Metric<'g>>>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    a: &Snap,
    b: &Snap,
    metric_for: impl FnMut(Params) -> R,
    find: impl FnMut(&mut Search, &Metric<'g>) -> Option<Found>,
) -> Option<(Route, Option<R>)> {
    capped_inner(search, g, m, CappedLeg { a, b, single_leg: false }, metric_for, find).map(|(r, rm, _)| (r, rm))
}

/// Like `capped_with`, when `find` calls `Search::route` directly (no pass-by
/// stages), so Direct's Turn-Table CCH can bypass the slower Dijkstra distance
/// lower-bound proof.
pub fn capped_single_with<'g, R: Deref<Target = Metric<'g>>>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    a: &Snap,
    b: &Snap,
    metric_for: impl FnMut(Params) -> R,
    find: impl FnMut(&mut Search, &Metric<'g>) -> Option<Found>,
) -> Option<(Route, Option<R>)> {
    capped_inner(search, g, m, CappedLeg { a, b, single_leg: true }, metric_for, find).map(|(r, rm, _)| (r, rm))
}

/// Like `capped_single_with`, also returning `Some(detour_limit_m)` whenever
/// Direct's reference route was evaluated so callers (such as alternative-route
/// generation) can reuse the exact detour cap without re-running Direct.
pub fn capped_single_with_limit<'g, R: Deref<Target = Metric<'g>>>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    a: &Snap,
    b: &Snap,
    metric_for: impl FnMut(Params) -> R,
    find: impl FnMut(&mut Search, &Metric<'g>) -> Option<Found>,
) -> Option<(Route, Option<R>, Option<f64>)> {
    capped_inner(search, g, m, CappedLeg { a, b, single_leg: true }, metric_for, find)
}

struct CappedLeg<'a> {
    a: &'a Snap,
    b: &'a Snap,
    single_leg: bool,
}

fn capped_inner<'g, R: Deref<Target = Metric<'g>>>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    leg: CappedLeg<'_>,
    mut metric_for: impl FnMut(Params) -> R,
    mut find: impl FnMut(&mut Search, &Metric<'g>) -> Option<Found>,
) -> Option<(Route, Option<R>, Option<f64>)> {
    let CappedLeg { a, b, single_leg } = leg;
    search.last_retry_rungs_eliminated = 0;
    let found = find(search, m)?;
    let mut settled = found.settled;
    let finish = |f: Found, rm: Option<R>, settled: usize, cap_skipped: bool, limit: Option<f64>| {
        let best_m = rm.as_deref().unwrap_or(m);
        let mut route = route::assemble(g, best_m, &f, a, b);
        route.settled = settled;
        route.cap_skipped = cap_skipped;
        Some((route, rm, limit))
    };
    if m.p.detour_cap <= 0.0 {
        return finish(found, None, settled, false, None);
    }
    let route_dist = route::assembled_distance(g, &found, a, b);
    if route_dist <= detour_limit(&m.p, haversine(a.point, b.point)) {
        return finish(found, None, settled, false, None);
    }
    let Some(direct) = direct_params(m) else {
        return finish(found, None, settled, false, None);
    };
    let ratio_threshold = route_dist / f64::from(m.p.detour_cap);
    let threshold = if m.p.detour_extra_m > 0.0 {
        ratio_threshold.max(route_dist - f64::from(m.p.detour_extra_m))
    } else {
        ratio_threshold
    };
    let dist_for_direct = m.dist_potential.as_deref().filter(|d| d.admits_params(&direct));
    if let Some(dist) = dist_for_direct {
        let (fits, dist_settled) = distance::longer_than(g, Some(dist), a, b, threshold, &search.control);
        settled += dist_settled;
        if fits {
            return finish(found, None, settled, false, None);
        }
    }
    // When both `m` and Direct can be answered directly by Turn-Table CCH
    // (~1-2 ms), skip the unguided Dijkstra distance lower-bound proof (~15-20 ms
    // on cross-state legs) provided Direct either has no via-bans (cannot fall
    // back to A*) or carries a valid hierarchy potential (so a rare ViaBanFallback
    // runs potential-guided Direct A*, never unguided straight-line A*).
    let no_dir = a.dir.is_none() && b.dir.is_none();
    let mut dm = if turn_table_eligible(m, single_leg, no_dir, search.disable_turn_tables) {
        Some(metric_for(direct.clone()))
    } else {
        None
    };
    let direct_fast = dm.as_deref().is_some_and(|dm| {
        turn_table_eligible(dm, single_leg, no_dir, search.disable_turn_tables) && (!dm.has_via_bans() || (dm.potential.is_some() && dm.bounded_by_potential()))
    });
    // Only the new absolute cap's extra checks need this proof when no
    // physical-distance hierarchy is loaded. A large detour already needing
    // Direct under the old ratio takes its original path, with no added work.
    if dist_for_direct.is_none() && !direct_fast && m.p.detour_extra_m > 0.0 && route_dist <= f64::from(m.p.detour_cap) * haversine(a.point, b.point) {
        let (fits, dist_settled) = distance::longer_than(g, None, a, b, threshold, &search.control);
        settled += dist_settled;
        if fits {
            return finish(found, None, settled, false, None);
        }
    }
    let dm = dm.take().unwrap_or_else(|| metric_for(direct));
    let Some(df) = find(search, &dm) else {
        return finish(found, None, settled, search.gave_up, None);
    };
    settled += df.settled;
    let limit = detour_limit(&m.p, route::assembled_distance(g, &df, a, b));
    if route_dist <= limit {
        return finish(found, None, settled, false, Some(limit));
    }
    let steps = detour_steps(&m.p, route_dist, limit);
    let mut retry = |influence| {
        metric_for(Params {
            distance_influence: influence,
            detour_cap: 0.0,
            // Its hierarchy estimates, worked out under a lower distance influence,
            // bound it looser than its own would: a long leg inflates the
            // bound as one without regional estimates does, so a retry never
            // searches more than on the straight line alone.
            tile_leg_weight: m.p.tile_leg_weight.max(m.p.long_leg_weight),
            ..m.p.clone()
        })
    };
    // Each rung's metric, made once: some are made early, to see whether
    // the ladder may be bisected.
    let mut rungs: Vec<Option<R>> = steps.iter().map(|_| None).collect();
    // Bisecting finds the rung climbing would: an exact search's route
    // runs no longer under a higher distance influence (`w0 + d·len`: if
    // P1 is best at d1 < d2 and P2 at d2, adding the two inequalities
    // gives (d2 − d1)·len(P2) ≤ (d2 − d1)·len(P1)), so the rungs that fit
    // are all those from the lowest one up. A weighted search has
    // no such order: the ladder is climbed.
    let short_exact = exactly(&m.p, a, b);
    let m_has_param_tt = !search.disable_turn_tables && single_leg && no_dir && m.turn_table.as_deref().is_some_and(|tt| tt.parametric_spec().is_some());
    let mut bisect = steps.len() > 2
        && route_dist > NEAR_OVER * limit
        && if short_exact {
            !m_has_param_tt
                || steps
                    .iter()
                    .zip(&mut rungs)
                    .all(|(&d, rung)| !uses_unpinned_parametric_tt(rung.insert(retry(d)), single_leg, no_dir, search.disable_turn_tables))
        } else {
            steps
                .iter()
                .zip(&mut rungs)
                .all(|(&d, rung)| guided(rung.insert(retry(d)), single_leg, no_dir, search.disable_turn_tables))
        };
    let mut checked_param_rungs = !short_exact || m_has_param_tt;
    // The rungs below `lo` don't fit; `hi` and every rung above it do.
    let (mut lo, mut hi) = (0, steps.len());
    let mut fit: Option<(Found, Option<R>)> = None;
    let mut over: (Found, Option<R>) = (found, None);
    let mut over_cap_skipped = false;
    let mut dual_cache: Vec<(u64, u32, Option<f32>)> = Vec::new();
    let mut delta_end: Option<f64> = None;
    while lo < hi {
        let i = if bisect { (lo + hi) / 2 } else { lo };
        let rm = rungs[i].take().unwrap_or_else(|| retry(steps[i]));
        // Even if `m` itself had no parametric turn table (e.g. `m.p.distance_influence`
        // lay outside `[d_min, d_max]`), a retry rung may attach a parametric `SWTTCH03`
        // sidecar. Verify every remaining retry rung is exact before bisecting.
        if bisect && !checked_param_rungs && rm.turn_table.as_deref().is_some_and(|tt| tt.parametric_spec().is_some()) {
            checked_param_rungs = true;
            let cur_unpinned = uses_unpinned_parametric_tt(&rm, single_leg, no_dir, search.disable_turn_tables);
            rungs[i] = Some(rm);
            let all_exact = !cur_unpinned
                && steps[lo..hi].iter().zip(&mut rungs[lo..hi]).all(|(&d, rung)| {
                    let r = rung.get_or_insert_with(|| retry(d));
                    !uses_unpinned_parametric_tt(r, single_leg, no_dir, search.disable_turn_tables)
                });
            if !all_exact {
                bisect = false;
                continue;
            }
            continue;
        }
        // Certified retry elimination: skip an exact modified-profile retry rung
        // when a pinned-exact `SWTTCH03` dual bound at `d' > d` proves no optimal
        // path at rung `d` can fit within `limit`. Never eliminate `steps.last()`
        // when `fit.is_none()` so exhaustion fallback matches baseline identically.
        if (i + 1 < steps.len() || fit.is_some())
            && can_eliminate_retry(
                search,
                g,
                m,
                &rm,
                RetryElimCtx {
                    a,
                    b,
                    single_leg,
                    no_dir,
                    prev: &over.0,
                    limit,
                },
                &mut delta_end,
                &mut dual_cache,
                &mut settled,
            )
        {
            search.last_retry_rungs_eliminated += 1;
            lo = i + 1;
            continue;
        }
        let Some(f) = find(search, &rm) else {
            // Out of work before a retry fit: the cap isn't held. A rung
            // already found to fit (bisecting) still holds it, and stands.
            over_cap_skipped = search.gave_up;
            break;
        };
        settled += f.settled;
        if route::assembled_distance(g, &f, a, b) <= limit {
            fit = Some((f, Some(rm)));
            hi = i;
        } else {
            over = (f, Some(rm));
            lo = i + 1;
        }
    }
    // The lowest rung that fits, else the highest tried.
    let (best_f, best_rm, cap_skipped) = match fit {
        Some((f, rm)) => (f, rm, false),
        None => (over.0, over.1, over_cap_skipped),
    };
    finish(best_f, best_rm, settled, cap_skipped, Some(limit))
}

/// Whether every search from `a` to `b` under `p`'s rules is exact
/// whatever its estimate: a leg under `long_leg_m` in a straight line, or
/// a model that doesn't inflate its bound on longer ones
/// (`long_leg_weight`, as `Search::route` weighs it).
fn exactly(p: &Params, a: &Snap, b: &Snap) -> bool {
    p.long_leg_weight <= 1.0 || haversine(a.point, b.point) < f64::from(p.long_leg_m)
}

/// Whether `m` can be answered directly by Turn-Table CCH in `capped_inner`.
fn turn_table_eligible(m: &Metric, single_leg: bool, no_dir: bool, disable_turn_tables: bool) -> bool {
    single_leg
        && no_dir
        && !disable_turn_tables
        && m.turn_table
            .as_deref()
            .is_some_and(|tt| tt.parametric_spec().is_none_or(|s| s.contains(m.p.distance_influence)))
        && !m.has_overlay()
        && !m.sided()
        && m.nonnegative_turns()
        && !(m.is_car() && (!m.p.car_turn_per_km.is_finite() || m.p.car_turn_per_km > 0.0))
        && m.rider_view().is_none_or(|v| !m.p.alleycat && !v.is_everywhere() && v.areas().is_empty())
}

/// Whether `m` would dispatch to an unpinned (approximate) parametric `SWTTCH03`
/// turn-table CCH in `Search::route`, breaking exactness required for bisection.
fn uses_unpinned_parametric_tt(m: &Metric, single_leg: bool, no_dir: bool, disable_turn_tables: bool) -> bool {
    turn_table_eligible(m, single_leg, no_dir, disable_turn_tables)
        && m.turn_table
            .as_deref()
            .is_some_and(|tt| tt.parametric_spec().is_some_and(|s| !s.is_pinned_exact(m.p.distance_influence)))
}

/// Whether `m`'s searches are guaranteed exact on a leg of any length (so
/// detour-cap ladder bisection preserves monotonicity): never dispatching to an
/// unpinned parametric `SWTTCH03` table, and either Turn-Table CCH cannot fall
/// back to unguided weighted A* (`!m.has_via_bans()`), or `m` has an admissible
/// hierarchy potential.
fn guided(m: &Metric, single_leg: bool, no_dir: bool, disable_turn_tables: bool) -> bool {
    if uses_unpinned_parametric_tt(m, single_leg, no_dir, disable_turn_tables) {
        return false;
    }
    let tt_exact = turn_table_eligible(m, single_leg, no_dir, disable_turn_tables) && !m.has_via_bans();
    tt_exact || (m.potential.is_some() && m.bounded_by_potential())
}

/// Whether `Search::route(g, rm, a, b)` is guaranteed to run an exact search
/// (never weighted/inflated A* or unpinned parametric TT-CCH).
fn is_exact_search(rm: &Metric, a: &Snap, b: &Snap) -> bool {
    let estimate_ok = |e: &crate::hierarchy::Estimate| {
        e.divide.is_finite()
            && e.divide >= 1.0
            && e.per_m.is_finite()
            && e.per_m >= 0.0
            && e.blend.as_ref().is_none_or(|b| b.1.is_finite() && b.1 > 0.0 && b.1 < 1.0)
    };
    if !rm.potential.as_ref().is_none_or(estimate_ok) || !rm.secondary_potential.as_ref().is_none_or(estimate_ok) {
        return false;
    }
    exactly(&rm.p, a, b) || (rm.potential.is_some() && rm.bounded_by_potential())
}

/// Resolves a dominating parametric `SWTTCH03` base `(turn_table, base_template)`
/// for a modified-profile retry metric `rm` (overlaid or penalty-only over `base`).
///
/// Fails closed (`None`) for direct TT-CCH metrics, cars, sided walks, alleycat,
/// negative turns, private rider ends, non-parametric tables, or non-dominated profiles.
fn retry_elim_base<'a, 'g>(
    m: &'a Metric<'g>,
    rm: &'a Metric<'g>,
    single_leg: bool,
    no_dir: bool,
    disable_turn_tables: bool,
) -> Option<(&'a TurnTable, &'a Metric<'g>)> {
    if !single_leg || !no_dir || disable_turn_tables {
        return None;
    }
    if turn_table_eligible(rm, single_leg, no_dir, disable_turn_tables) {
        return None;
    }
    if rm.is_car() || rm.sided() || rm.p.alleycat || !rm.nonnegative_turns() {
        return None;
    }
    let d = rm.p.distance_influence;
    if !d.is_finite() || d < 0.0 {
        return None;
    }
    if rm.rider_view().is_some_and(|v| v.is_everywhere() || !v.areas().is_empty()) {
        return None;
    }
    if let Some(tt) = rm.turn_table.as_deref()
        && tt.parametric_spec().is_some()
    {
        return Some((tt, rm));
    }
    if let Some(cert) = rm.certifying_turn_table.as_deref()
        && cert.table.parametric_spec().is_some()
        && cost::exact_dominance(&cert.base.p, &rm.p).is_some()
    {
        return Some((&cert.table, &cert.base));
    }
    if let Some(cert) = m.certifying_turn_table.as_deref()
        && cert.table.parametric_spec().is_some()
    {
        let mut base_p = cert.base.p.clone();
        base_p.distance_influence = d;
        if cost::exact_dominance(&base_p, &rm.p).is_some() {
            return Some((&cert.table, &cert.base));
        }
    }
    None
}

/// Pinned-exact `distance_influence` rungs `d' > d` available on `spec`, in ascending order.
fn pinned_duals_above(spec: &ParametricSpec, d: f32) -> Vec<f32> {
    let mut out: Vec<f32> = spec.pin_rungs.iter().copied().filter(|&r| r > d && spec.is_pinned_exact(r)).collect();
    if spec.td_eps == 0.0 && spec.online_eps == 0.0 {
        for &step in &DETOUR_STEPS {
            if step > d && spec.is_pinned_exact(step) {
                out.push(step);
            }
        }
        if spec.d_max > d && spec.is_pinned_exact(spec.d_max) {
            out.push(spec.d_max);
        }
        out.sort_by(f32::total_cmp);
        out.dedup();
    }
    out
}

/// Exact upper bound on `L_graph(P) - route::assembled_distance(g, P, a, b)`
/// across every legal path `P` from `a` to `b`.
///
/// Interior stretches contribute `f64::from(g.edge_len(e))` identically to both
/// sums, so any difference arises solely on the start and end partial stretches.
fn end_length_excess(g: &Graph, a: &Snap, b: &Snap) -> f64 {
    let len_a = f64::from(g.edge_len(a.edge as usize));
    let len_b = f64::from(g.edge_len(b.edge as usize));
    let (sf, sb) = (a.edge * 2, a.edge * 2 + 1);
    let (tf, tb) = (b.edge * 2, b.edge * 2 + 1);
    let src_f = (len_a * (1.0 - a.frac) - route::partial_distance(g, sf, Some(a), None)).max(0.0);
    let src_b = (len_a * a.frac - route::partial_distance(g, sb, Some(a), None)).max(0.0);
    let dst_f = (len_b * b.frac - route::partial_distance(g, tf, None, Some(b))).max(0.0);
    let dst_b = (len_b * (1.0 - b.frac) - route::partial_distance(g, tb, None, Some(b))).max(0.0);
    let multi = src_f.max(src_b) + dst_f.max(dst_b);
    if a.edge == b.edge {
        let span = len_a * (b.frac - a.frac).abs();
        let same_f = (span - route::partial_distance(g, sf, Some(a), Some(b))).max(0.0);
        let same_b = (span - route::partial_distance(g, sb, Some(a), Some(b))).max(0.0);
        multi.max(same_f).max(same_b)
    } else {
        multi
    }
}

/// Re-prices an already-found legal directed-edge path `found` under `rm`,
/// returning `Some(max(acc_f64, acc_f32))` or `None` if any edge/turn is
/// non-finite, discontinuous, or negative.
fn reprice_path(g: &Graph, rm: &Metric, found: &Found, src: &Snap, dst: &Snap) -> Option<f64> {
    if !found.sides.is_empty() || rm.sided() || rm.is_car() || rm.p.alleycat || !rm.nonnegative_turns() {
        return None;
    }
    let des = &found.des;
    if des.is_empty() {
        return None;
    }
    let mut reader = rm.fast_reader();
    if des.len() == 1 {
        let de = des[0];
        if de >> 1 != src.edge || src.edge != dst.edge || !src.allows(de) || !dst.allows(de) {
            return None;
        }
        let dir_ok = if de & 1 == 0 { dst.frac >= src.frac } else { dst.frac <= src.frac };
        if !dir_ok {
            return None;
        }
        let w = reader.weight(de);
        if !w.is_finite() || w < 0.0 {
            return None;
        }
        let share = (dst.frac - src.frac).abs();
        let c_f32 = portion(w, share);
        let c_f64 = f64::from(w) * share;
        if !c_f32.is_finite() || !c_f64.is_finite() || c_f32 < 0.0 || c_f64 < 0.0 {
            return None;
        }
        return Some(c_f64.max(f64::from(c_f32)));
    }
    let first = des[0];
    let last = *des.last()?;
    if first >> 1 != src.edge || last >> 1 != dst.edge || !src.allows(first) || !dst.allows(last) {
        return None;
    }
    let w0 = reader.weight(first);
    if !w0.is_finite() || w0 < 0.0 {
        return None;
    }
    let s0 = if first & 1 == 0 { 1.0 - src.frac } else { src.frac };
    let mut acc_f32 = portion(w0, s0);
    let mut acc_f64 = f64::from(w0) * s0;
    let last_idx = des.len() - 1;
    for i in 0..last_idx - 1 {
        let prev = des[i];
        let next = des[i + 1];
        if g.head(prev) != g.tail(next) {
            return None;
        }
        let t = rm.turn(prev, next);
        let w = reader.weight(next);
        if !t.is_finite() || t < 0.0 || !w.is_finite() || w < 0.0 {
            return None;
        }
        acc_f32 = acc_f32 + t + w;
        acc_f64 += f64::from(t) + f64::from(w);
    }
    {
        let prev = des[last_idx - 1];
        let next = last;
        if g.head(prev) != g.tail(next) {
            return None;
        }
        let t = rm.turn(prev, next);
        let w = reader.weight(next);
        if !t.is_finite() || t < 0.0 || !w.is_finite() || w < 0.0 {
            return None;
        }
        let sk = if next & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
        let pk = portion(w, sk);
        acc_f32 = acc_f32 + t + pk;
        acc_f64 += f64::from(t) + f64::from(w) * sk;
    }
    if !acc_f32.is_finite() || !acc_f64.is_finite() || acc_f32 < 0.0 || acc_f64 < 0.0 {
        return None;
    }
    Some(acc_f64.max(f64::from(acc_f32)))
}

/// Conservative relative/additive safety slack applied to each side of the
/// Lagrangian dual inequality (`u_hi` rounded up, `q_lo` rounded down), giving
/// `>= 1e-3` combined relative slack + `2e-2` additive slack to safely dominate
/// both `SWTTCH03`'s `1e-4` segment quantization tolerance and worst-case `f32`
/// `g`-cost accumulation drift across continental paths (`~1e-4`–`3e-4`).
const DUAL_REL_SLACK: f64 = 5e-4;
const DUAL_ABS_SLACK: f64 = 1e-2;

/// Conservative Lagrangian dual lower bound on `C_base(P; d)` for every legal
/// path `P` with `L_assembled(P) <= limit`, evaluated from pinned-exact
/// `q_base = Q_base(d')` at `d' > d`.
fn dual_lower_bound(q_base: f32, d: f32, d_prime: f32, limit: f64, delta_end: f64) -> Option<f64> {
    if !q_base.is_finite()
        || q_base < 0.0
        || !d.is_finite()
        || d < 0.0
        || !d_prime.is_finite()
        || d_prime <= d
        || !limit.is_finite()
        || limit < 0.0
        || !delta_end.is_finite()
        || delta_end < 0.0
    {
        return None;
    }
    let q_lo = f64::from(q_base) * (1.0 - DUAL_REL_SLACK) - DUAL_ABS_SLACK;
    let b_hi = (limit + delta_end) * (1.0 + 1e-5) + 1e-2;
    Some(q_lo - ((f64::from(d_prime) - f64::from(d)) / 1000.0) * b_hi)
}

/// Evaluates the conservative Lagrangian dual inequality proving no legal path
/// `P` with `L_assembled(P) <= limit` can achieve cost `<= u` at rung `d`.
///
/// Exact equality (`u == q_base - ((d' - d) / 1000) * limit`) never eliminates.
#[cfg(test)]
fn dual_bound_eliminates(u: f64, q_base: f32, d: f32, d_prime: f32, limit: f64, delta_end: f64) -> bool {
    if !u.is_finite() || u < 0.0 {
        return false;
    }
    let Some(dual_lb) = dual_lower_bound(q_base, d, d_prime, limit, delta_end) else {
        return false;
    };
    let u_hi = u * (1.0 + DUAL_REL_SLACK) + DUAL_ABS_SLACK;
    u_hi < dual_lb
}

struct RetryElimCtx<'a> {
    a: &'a Snap,
    b: &'a Snap,
    single_leg: bool,
    no_dir: bool,
    prev: &'a Found,
    limit: f64,
}

#[allow(clippy::too_many_arguments)]
fn can_eliminate_retry<'g>(
    search: &mut Search,
    g: &'g Graph,
    m: &Metric<'g>,
    rm: &Metric<'g>,
    ctx: RetryElimCtx<'_>,
    delta_end: &mut Option<f64>,
    dual_cache: &mut Vec<(u64, u32, Option<f32>)>,
    settled: &mut usize,
) -> bool {
    if search.disable_retry_elim || search.disable_turn_tables || !ctx.single_leg || !ctx.no_dir {
        return false;
    }
    if !ctx.limit.is_finite()
        || ctx.limit < 0.0
        || !ctx.a.frac.is_finite()
        || !(0.0..=1.0).contains(&ctx.a.frac)
        || !ctx.b.frac.is_finite()
        || !(0.0..=1.0).contains(&ctx.b.frac)
    {
        return false;
    }
    if !is_exact_search(rm, ctx.a, ctx.b) {
        return false;
    }
    let Some((tt, base_template)) = retry_elim_base(m, rm, ctx.single_leg, ctx.no_dir, search.disable_turn_tables) else {
        return false;
    };
    let Some(v3) = tt.v3() else {
        return false;
    };
    let d = rm.p.distance_influence;
    let duals = pinned_duals_above(v3.spec(), d);
    if duals.is_empty() {
        return false;
    }
    let Some(u) = reprice_path(g, rm, ctx.prev, ctx.a, ctx.b) else {
        return false;
    };
    if !u.is_finite() || u < 0.0 {
        return false;
    }
    let u_hi = u * (1.0 + DUAL_REL_SLACK) + DUAL_ABS_SLACK;
    let d_end = *delta_end.get_or_insert_with(|| end_length_excess(g, ctx.a, ctx.b));
    let inst = v3.instance_id;

    // Fast pass: check already-memoized pinned dual bounds before doing any climb work.
    for &d_prime in &duals {
        let bits = d_prime.to_bits();
        if let Some(&(_, _, opt_q)) = dual_cache.iter().find(|&&(id, b, _)| id == inst && b == bits)
            && let Some(q_base) = opt_q
            && dual_lower_bound(q_base, d, d_prime, ctx.limit, d_end).is_some_and(|lb| u_hi < lb)
        {
            return true;
        }
    }

    // Compute uncached pinned-exact base costs `Q_base(d')` lazily in ascending order.
    // Since `Q_base(d') - ((d' - d)/1000) * B` is concave in `d'`, once the dual lower
    // bound drops strictly below its peak (beyond f32 quantization noise), higher `d'`
    // rungs can only decrease further and need not be climbed.
    let mut best_lb: Option<f64> = None;
    for &d_prime in &duals {
        let bits = d_prime.to_bits();
        let opt_q = if let Some(&(_, _, cached)) = dual_cache.iter().find(|&&(id, b, _)| id == inst && b == bits) {
            cached
        } else {
            let base_dp = base_template.base_at_distance_influence(d_prime);
            let (q, climb_settled) = search.parametric_exact_min_cost(tt, g, &base_dp, ctx.a, ctx.b);
            *settled += climb_settled;
            dual_cache.push((inst, bits, q));
            if search.control.is_cancelled() || search.control.work.exhausted() {
                return false;
            }
            q
        };
        if let Some(q_base) = opt_q
            && let Some(lb) = dual_lower_bound(q_base, d, d_prime, ctx.limit, d_end)
        {
            if u_hi < lb {
                return true;
            }
            let noise = f64::from(q_base) * (2.0 * DUAL_REL_SLACK) + 1.0;
            if let Some(prev) = best_lb
                && lb < prev - noise
            {
                break;
            }
            best_lb = Some(best_lb.map_or(lb, |p| p.max(lb)));
        }
    }
    false
}

pub struct Planner<'a> {
    pub g: &'a Graph,
    pub m: &'a Metric<'a>,
    pub snapper: &'a Snapper,
    pub search: Search,
    /// Private streets for riders on this graph: set only where the
    /// graph's hierarchy weights allow it (`rider_ends::RULES`).
    pub rider_ends: bool,
    /// The view the last route was found under when private streets were
    /// open to it (its leg's); its steps are told under the same view.
    pub leg: Option<Metric<'a>>,
    /// The graph's hierarchy: the estimate for a capped leg's Direct
    /// reference, as the server gives it. The model's own comes with `m`.
    pub hierarchy: Option<std::sync::Arc<crate::hierarchy::Pool>>,
}

impl<'a> Planner<'a> {
    pub fn new(g: &'a Graph, m: &'a Metric<'a>, snapper: &'a Snapper) -> Self {
        Planner {
            g,
            m,
            snapper,
            search: Search::new(g),
            rider_ends: false,
            leg: None,
            hierarchy: None,
        }
    }

    /// With the graph's hierarchy, for the Direct reference of a capped leg.
    pub fn with_hierarchy(mut self, pool: Option<std::sync::Arc<crate::hierarchy::Pool>>) -> Self {
        self.hierarchy = pool;
        self
    }

    /// With private streets for riders.
    pub fn with_rider_ends(mut self, on: bool) -> Self {
        self.rider_ends = on && !self.m.is_car();
        self
    }

    fn snaps(&self, a: [f64; 2], b: [f64; 2]) -> Result<(Snap, Snap)> {
        // With private streets, a point inside a gate snaps to its street.
        let opened = self.rider_ends.then(|| self.m.with_rider_view(crate::rider_ends::View::everywhere()));
        let m = opened.as_ref().unwrap_or(self.m);
        let sa = self
            .snapper
            .snap(self.g, m, a, SNAP_M)
            .context("One of those points isn't near a street or path. Try moving it.")?;
        let sb = self
            .snapper
            .snap(self.g, m, b, SNAP_M)
            .context("One of those points isn't near a street or path. Try moving it.")?;
        Ok((sa, sb))
    }

    /// A leg's own view of private streets: its ends' areas.
    fn leg_view(&self, a: &Snap, b: &Snap) -> Option<Metric<'a>> {
        if !self.rider_ends {
            return None;
        }
        crate::rider_ends::View::for_leg(self.m, a.edge, b.edge).map(|view| self.m.with_rider_view(view))
    }

    /// The model's best route, uncapped (for a restricted metric, say).
    pub fn plan(&mut self, a: [f64; 2], b: [f64; 2]) -> Result<Route> {
        let (sa, sb) = self.snaps(a, b)?;
        let leg = self.leg_view(&sa, &sb);
        let m = leg.as_ref().unwrap_or(self.m);
        let found = self.search.route(self.g, m, &sa, &sb);
        let found = found.with_context(|| self.no_route())?;
        let route = route::assemble(self.g, m, &found, &sa, &sb);
        self.leg = leg;
        Ok(route)
    }

    /// The route the server would answer: under the model's detour cap, or
    /// for a drive, under its cap and work budget (`plan_drive`).
    pub fn plan_capped(&mut self, a: [f64; 2], b: [f64; 2]) -> Result<Route> {
        if self.m.is_car() {
            return Ok(self.plan_drive(&[a, b])?.remove(0));
        }
        let (sa, sb) = self.snaps(a, b)?;
        match self.plan_capped_from(sa, sb) {
            Err(e) if !self.search.gave_up => {
                // An end shut in a small piece of the graph, as the server moves it.
                let opened = self.rider_ends.then(|| self.m.with_rider_view(crate::rider_ends::View::everywhere()));
                let leg = self.leg_view(&sa, &sb);
                let moved = self
                    .snapper
                    .off_islands(self.g, opened.as_ref().unwrap_or(self.m), leg.as_ref().unwrap_or(self.m), &sa, &sb, true);
                match moved {
                    Some((na, nb)) => self.plan_capped_from(na, nb).or(Err(e)),
                    None => Err(e),
                }
            }
            r => r,
        }
    }

    fn plan_capped_from(&mut self, sa: Snap, sb: Snap) -> Result<Route> {
        let leg = self.leg_view(&sa, &sb);
        let (g, m) = (self.g, leg.as_ref().unwrap_or(self.m));
        // With the graph's hierarchy, each retry and Direct's reference gets
        // the estimate the server gives its model (a retry's adds its higher
        // distance influence a metre); without, a retry keeps the leg's.
        let pool = self.hierarchy.clone();
        let found = capped(&mut self.search, g, m, &sa, &sb, |p| {
            let same = p.rules == m.p.rules;
            let potential = match &pool {
                Some(pool) => pool.potential_for(g, &p),
                None if same => m.potential.clone(),
                None => None,
            };
            let turn_table = pool.as_ref().and_then(|pool| pool.turn_table_for(g, &p));
            let cert_turn_table = if turn_table.is_none() {
                pool.as_ref().and_then(|pool| pool.certifying_turn_table_for(g, &p))
            } else {
                None
            };
            let dist_potential = pool.as_ref().and_then(|pool| pool.distance_for(&p)).or_else(|| m.dist_potential.clone());
            let r = Metric::lazy(g, p).with_overlay_from(m);
            Box::new(
                r.with_potential(potential)
                    .with_turn_table(turn_table)
                    .with_certifying_turn_table(cert_turn_table)
                    .with_dist_potential(dist_potential),
            )
        });
        let (route, _) = found.with_context(|| self.no_route())?;
        self.leg = leg;
        Ok(route)
    }

    /// A drive through `points`, one route per leg: no leg over
    /// `car::LEG_MAX_M` in a straight line, and every leg drawing on one
    /// `car::REQUEST_WORK` allowance beside each search's own limit. A stop
    /// is snapped once, for the leg it ends and the one it starts.
    pub fn plan_drive(&mut self, points: &[[f64; 2]]) -> Result<Vec<Route>> {
        anyhow::ensure!(self.m.is_car(), "plan_drive is for the car model");
        anyhow::ensure!(!self.g.car_ways.is_empty(), car::NO_DRIVING);
        anyhow::ensure!(points.len() >= 2, "A route needs a start and a finish.");
        if points.windows(2).any(|w| car_leg_too_far(w[0], w[1])) {
            anyhow::bail!(car::TOO_FAR);
        }
        let request = self.search.control.clone();
        let shared = request.shared(car::REQUEST_WORK);
        let mut routes = Vec::with_capacity(points.len() - 1);
        let mut from: Option<Snap> = None;
        let result = (|| {
            for w in points.windows(2) {
                let snap = |p| self.snapper.snap(self.g, self.m, p, SNAP_M).context(NOT_NEAR);
                let a = match from {
                    Some(s) => s,
                    None => snap(w[0])?,
                };
                let b = snap(w[1])?;
                self.search.control = request.leg_of(Some(&shared));
                let found = self.search.route(self.g, self.m, &a, &b);
                let found = found.with_context(|| if self.search.gave_up { car::TOO_FAR } else { NO_WAY })?;
                routes.push(route::assemble(self.g, self.m, &found, &a, &b));
                from = Some(b);
            }
            Ok(())
        })();
        self.search.control = request;
        result.map(|()| routes)
    }

    /// Why the last search found nothing: no way, or too much work.
    fn no_route(&self) -> &'static str {
        if self.search.gave_up {
            "The search gave up before finding a way: the trip is too far for it."
        } else {
            "There's no way through between those points."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, turn_table, weights};
    use crate::kinds::N_VIA_BAN;
    use crate::test_support::Network;
    use crate::via_bans;
    use std::sync::{Arc, OnceLock};

    #[test]
    fn guided_requires_no_via_bans_or_potential_for_bisection() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_970_000, 380_000_000],
        ]);
        net.edge(0, 1);
        net.edge(1, 2);
        net.edge(2, 3);
        let g_plain = net.build();

        let build_tt_and_pot = |g: &Graph, p: &Params| {
            let j = Junctions::of(g);
            let ord = junction_order(
                &j,
                &OrderParams {
                    leaf: 2,
                    ..OrderParams::default()
                },
            );
            let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
            let down = Arc::new(h.down());
            let tp = turn_table::Profile::of(g, "safer", p).unwrap();
            let tc = turn_table::customize(g, &h, &down, &tp);
            let tt = Arc::new(crate::hierarchy::TurnTable::from_customized(
                h.clone(),
                down.clone(),
                Arc::new(OnceLock::new()),
                tc,
            ));
            let wp = weights::Profile::of(g, "safer", p);
            let wc = weights::customize(g, &h, &down, &wp);
            let pot = crate::hierarchy::Estimate::exact(Arc::new(crate::hierarchy::Potentials {
                topology: h,
                up: crate::hierarchy::weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.up)),
                down: crate::hierarchy::weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.down)),
            }));
            (tt, pot)
        };

        let p = Params::builtin("safer", None).unwrap();
        let (tt_plain, _) = build_tt_and_pot(&g_plain, &p);
        let m_plain_tt = Metric::lazy(&g_plain, p.clone()).with_turn_table(Some(tt_plain));
        assert!(!m_plain_tt.has_via_bans());
        assert!(guided(&m_plain_tt, true, true, false), "tt without via-bans is exact");
        assert!(!guided(&m_plain_tt, true, false, false), "heading-restricted snap is not tt-guided");
        assert!(!guided(&m_plain_tt, false, true, false), "multi-leg is not tt-guided");
        assert!(!guided(&m_plain_tt, true, true, true), "disabled tt is not tt-guided");

        // Now add a via-ban to the graph: without a hierarchy potential, a
        // ViaBanFallback on a long leg would run weighted A*, so `guided` MUST be false.
        let mut g_via = g_plain;
        let expanded = via_bans::expand(
            &[vec![0, 2, 4]],
            g_via.n_edges() * 2,
            |de| g_via.head(de),
            |de| g_via.out_arcs(g_via.head(de)).to_vec(),
        );
        let mut flags = g_via.node_flags.to_vec();
        for &v in &expanded.junctions {
            flags[v as usize] |= u32::from(N_VIA_BAN);
        }
        g_via.node_flags = Box::leak(flags.into_boxed_slice());
        g_via.via_states = Box::leak(expanded.states.into_boxed_slice());
        g_via.via_turns = Box::leak(expanded.turns.into_boxed_slice());
        g_via.via_back = Box::leak(expanded.back.into_boxed_slice());
        g_via.via_clones = Box::leak(expanded.clones.into_boxed_slice());

        let (tt_via, pot_via) = build_tt_and_pot(&g_via, &p);
        let m_via_tt_only = Metric::lazy(&g_via, p.clone()).with_turn_table(Some(tt_via.clone()));
        assert!(m_via_tt_only.has_via_bans());
        assert!(
            !guided(&m_via_tt_only, true, true, false),
            "tt-only metric with via-bans must not allow bisection without potential"
        );
        let m_via_both = Metric::lazy(&g_via, p).with_potential(Some(pot_via)).with_turn_table(Some(tt_via));
        assert!(
            !turn_table_eligible(&m_via_both, true, false, false),
            "heading-restricted snap must not be eligible for TT-CCH"
        );
        assert!(
            guided(&m_via_both, true, false, false),
            "heading-restricted snap backed by admissible potential keeps bisection enabled via A*"
        );
        assert!(
            guided(&m_via_both, true, true, false),
            "tt metric backed by admissible potential keeps bisection enabled"
        );
    }

    #[test]
    fn capped_inner_does_not_bisect_over_unpinned_parametric_tt_on_short_leg() {
        use crate::hierarchy::turn_table::{ParametricSpec, StreamOptions, TtFormat, customize_parametric_to_file_with_prep};
        use crate::hierarchy::weights;
        use crate::test_support::at;

        // Short (< 25 km, so `exactly(&m.p, a, b) == true`) parallel busy vs long quiet
        // detour network so Safer at d=200 exceeds `NEAR_OVER * limit` with 5 retry rungs.
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_900_000, 380_000_000],
            [-899_890_000, 380_000_000],
            [-899_990_000, 380_100_000],
            [-899_900_000, 380_100_000],
        ]);
        net.edge(0, 1);
        {
            let busy = net.edge(1, 2);
            busy.way.road_class = crate::kinds::RoadClass::Primary as u8;
            busy.way.level = crate::kinds::BUSY;
            busy.way.maxspeed_fwd = 60.0;
            busy.way.maxspeed_bwd = 60.0;
        }
        net.edge(2, 3);
        net.edge(1, 4);
        net.edge(4, 5);
        net.edge(5, 2);
        let g = net.build();

        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 2,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = Arc::new(h.down());
        let prep = crate::hierarchy::customize::TopologyPrep::with_order(&h, ord);
        let id = h.id();

        let safer = Params::builtin("safer", None).unwrap();
        let wp = weights::Profile::of(&g, "safer", &safer);
        let wc = weights::customize(&g, &h, &down, &wp);
        let pot = crate::hierarchy::Estimate::exact(Arc::new(crate::hierarchy::Potentials {
            topology: Arc::clone(&h),
            up: weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.up)),
            down: weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.down)),
        }));

        let dir = std::env::temp_dir().join(format!("sw-plan-unpinned-v3-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // Build an unpinned SWTTCH03 sidecar (`pin_rungs = [200, 6400]`, so 400/800/1600/3200 are unpinned).
        let unpinned_spec = ParametricSpec {
            d_min: 200.0,
            d_max: 6400.0,
            td_eps: 0.001,
            online_eps: 1e-5,
            online_min_sub: 32_768,
            online_min_segs: 16,
            pin_rungs: vec![200.0, 6400.0],
        };
        let unpinned_prof = turn_table::Profile::of_parametric(&g, "safer-unpinned", &safer, unpinned_spec.clone()).unwrap();
        let unpinned_path = dir.join("unpinned.tt");
        customize_parametric_to_file_with_prep(
            &unpinned_path,
            &g,
            &id,
            &h,
            &prep,
            &unpinned_prof,
            &serde_json::json!({}),
            &StreamOptions {
                format: TtFormat::V3 {
                    hot_min: 2,
                    spec: unpinned_spec,
                },
                ..StreamOptions::default()
            },
        )
        .unwrap()
        .unwrap();
        let tt_unpinned = turn_table::load(&unpinned_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        // Build a fully pinned SWTTCH03 sidecar (`safer_default`, all 6 rungs pinned exact).
        let pinned_spec = ParametricSpec::safer_default();
        let pinned_prof = turn_table::Profile::of_parametric(&g, "safer-pinned", &safer, pinned_spec.clone()).unwrap();
        let pinned_path = dir.join("pinned.tt");
        customize_parametric_to_file_with_prep(
            &pinned_path,
            &g,
            &id,
            &h,
            &prep,
            &pinned_prof,
            &serde_json::json!({}),
            &StreamOptions {
                format: TtFormat::V3 { hot_min: 2, spec: pinned_spec },
                ..StreamOptions::default()
            },
        )
        .unwrap()
        .unwrap();
        let tt_pinned = turn_table::load(&pinned_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        let a = at(&g, 0, 0.5);
        let b = at(&g, 2, 0.5);
        assert!(exactly(&safer, &a, &b), "test leg must be short (< long_leg_m)");

        // Even with an admissible potential attached, `guided` MUST reject an unpinned SWTTCH03 rung.
        let mut p_800 = safer.clone();
        p_800.distance_influence = 800.0;
        let m_unpinned_800 = Metric::lazy(&g, p_800.clone())
            .with_potential(Some(pot.clone()))
            .with_turn_table(Some(Arc::clone(&tt_unpinned)));
        assert!(
            !guided(&m_unpinned_800, true, true, false),
            "unpinned SWTTCH03 rung must not be marked guided even with potential"
        );
        let m_pinned_800 = Metric::lazy(&g, p_800).with_turn_table(Some(Arc::clone(&tt_pinned)));
        assert!(guided(&m_pinned_800, true, true, false), "pinned SWTTCH03 rung must be guided");

        // Run `capped_single_with` on the short leg with cap tight enough that `route_dist > NEAR_OVER * limit`
        // AND `<= FAR_OVER * limit` so all 5 rungs `[400, 800, 1600, 3200, 6400]` are eligible.
        let direct_m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let direct_f = Search::new(&g).route(&g, &direct_m, &a, &b).unwrap();
        let direct_dist = route::assembled_distance(&g, &direct_f, &a, &b);
        let base_f = Search::new(&g).route(&g, &Metric::lazy(&g, safer.clone()), &a, &b).unwrap();
        let base_dist = route::assembled_distance(&g, &base_f, &a, &b);
        assert!(base_dist > direct_dist * 1.2, "base Safer route must take the quiet detour");
        // Choose `detour_cap` so `base_dist / limit ≈ 1.18` (strictly inside `(NEAR_OVER=1.1, FAR_OVER=1.25)`).
        let cap = (base_dist / (1.18 * direct_dist)) as f32;
        let base_p = Params {
            detour_cap: cap,
            detour_extra_m: 0.0,
            ..safer.clone()
        };

        let run_order = |tt: Arc<crate::hierarchy::TurnTable>| -> Vec<f32> {
            let m_base = Metric::lazy(&g, base_p.clone())
                .with_potential(Some(pot.clone()))
                .with_turn_table(Some(Arc::clone(&tt)));
            let mut search = Search::new(&g);
            let mut calls = 0usize;
            let mut tried = Vec::new();
            let _ = capped_single_with(
                &mut search,
                &g,
                &m_base,
                &a,
                &b,
                |p| {
                    let is_direct = p.rules == "gh-direct";
                    let mut m = Metric::lazy(&g, p);
                    if !is_direct {
                        m = m.with_potential(Some(pot.clone())).with_turn_table(Some(Arc::clone(&tt)));
                    }
                    Box::new(m)
                },
                |s, sm| {
                    calls += 1;
                    if calls > 2 {
                        tried.push(sm.p.distance_influence);
                    }
                    s.route(&g, sm, &a, &b)
                },
            );
            tried
        };

        let tried_unpinned = run_order(tt_unpinned);
        assert!(!tried_unpinned.is_empty(), "expected detour-cap retries on short leg");
        assert_eq!(
            tried_unpinned[0], 400.0,
            "unpinned SWTTCH03 on short leg MUST climb from 400.0 (not bisect); tried={tried_unpinned:?}"
        );

        let tried_pinned = run_order(tt_pinned);
        assert!(!tried_pinned.is_empty(), "expected detour-cap retries with pinned table");
        assert_eq!(
            tried_pinned[0], 1600.0,
            "pinned SWTTCH03 on short leg SHOULD bisect starting at midpoint 1600.0; tried={tried_pinned:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Helper building a 3-branch synthetic bike graph (short busy secondary,
    /// medium moderate secondary, long quiet residential detour) plus its pinned
    /// `SWTTCH03` Safer table and exact Safer hierarchy potential.
    fn build_retry_elim_fixture(tag: &str, spec: ParametricSpec) -> (Graph, Arc<TurnTable>, crate::hierarchy::Estimate, Snap, Snap, std::path::PathBuf) {
        use crate::hierarchy::turn_table::{StreamOptions, TtFormat, customize_parametric_to_file_with_prep};
        use crate::test_support::at;

        // Coordinates are in 1e-7 deg: Δlon = 600_000 ≈ 0.06° ≈ 5.2 km at 38°N.
        // 0 -- 1 --(busy secondary, ~5.2 km)-- 2 -- 3
        //      |                                ^
        //      +--(moderate secondary, ~7.6 km)-6-+
        //      |                                ^
        //      +--(quiet residential, ~12.4 km)-4 -- 5 --+
        let mut net = Network::new(&[
            [-900_050_000, 380_000_000], // 0
            [-900_000_000, 380_000_000], // 1
            [-899_400_000, 380_000_000], // 2
            [-899_350_000, 380_000_000], // 3
            [-900_000_000, 380_360_000], // 4
            [-899_400_000, 380_360_000], // 5
            [-899_700_000, 380_300_000], // 6
        ]);
        net.edge(0, 1); // edge 0
        {
            let busy = net.edge(1, 2); // edge 1 (short busy primary: Direct takes it, Safer strongly avoids)
            busy.way.road_class = crate::kinds::RoadClass::Primary as u8;
            busy.way.level = crate::kinds::BUSY;
            busy.way.lanes = 2;
            busy.way.bike_priority = 0.7;
            busy.way.maxspeed_fwd = 50.0;
            busy.way.maxspeed_bwd = 50.0;
        }
        net.edge(2, 3); // edge 2
        net.edge(1, 4); // edge 3 (quiet branch)
        net.edge(4, 5); // edge 4 (quiet branch)
        net.edge(5, 2); // edge 5 (quiet branch)
        {
            let sec1 = net.edge(1, 6); // edge 6 (medium busy secondary branch)
            sec1.way.road_class = crate::kinds::RoadClass::Secondary as u8;
            sec1.way.level = crate::kinds::BUSY;
            sec1.way.lanes = 4;
            sec1.way.bike_priority = 0.6;
            sec1.way.maxspeed_fwd = 45.0;
            sec1.way.maxspeed_bwd = 45.0;
        }
        {
            let sec2 = net.edge(6, 2); // edge 7 (medium busy secondary branch)
            sec2.way.road_class = crate::kinds::RoadClass::Secondary as u8;
            sec2.way.level = crate::kinds::BUSY;
            sec2.way.lanes = 4;
            sec2.way.bike_priority = 0.6;
            sec2.way.maxspeed_fwd = 45.0;
            sec2.way.maxspeed_bwd = 45.0;
        }
        let g = net.build();

        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 2,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = Arc::new(h.down());
        let prep = crate::hierarchy::customize::TopologyPrep::with_order(&h, ord);
        let id = h.id();

        let safer = Params::builtin("safer", None).unwrap();
        let wp = weights::Profile::of(&g, "safer", &safer);
        let wc = weights::customize(&g, &h, &down, &wp);
        let pot = crate::hierarchy::Estimate::exact(Arc::new(crate::hierarchy::Potentials {
            topology: Arc::clone(&h),
            up: weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.up)),
            down: weights::ArcWeights::U16(crate::sections::MappedSlice::from_vec(wc.down)),
        }));

        let dir = std::env::temp_dir().join(format!("sw-retry-elim-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prof = turn_table::Profile::of_parametric(&g, "safer-param", &safer, spec.clone()).unwrap();
        let path = dir.join("safer.tt");
        customize_parametric_to_file_with_prep(
            &path,
            &g,
            &id,
            &h,
            &prep,
            &prof,
            &serde_json::json!({}),
            &StreamOptions {
                format: TtFormat::V3 { hot_min: 2, spec },
                ..StreamOptions::default()
            },
        )
        .unwrap()
        .unwrap();
        let tt = turn_table::load(&path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap().table;
        let a = at(&g, 0, 0.5);
        let b = at(&g, 2, 0.5);
        (g, tt, pot, a, b, dir)
    }

    #[test]
    fn dual_bound_eliminates_strict_boundary() {
        let d = 400.0f32;
        let d_prime = 1600.0f32;
        let limit = 10_000.0f64; // 10 km
        let q_base = 20_000.0f32;
        // Exact dual lower bound without margins: 20_000 - (1200 / 1000) * 10_000 = 8_000.
        let exact_rhs = f64::from(q_base) - ((f64::from(d_prime) - f64::from(d)) / 1000.0) * limit;
        assert!((exact_rhs - 8_000.0).abs() < 1e-9);

        // Exact equality MUST NOT skip.
        assert!(!dual_bound_eliminates(exact_rhs, q_base, d, d_prime, limit, 0.0));
        // Slightly above equality MUST NOT skip.
        assert!(!dual_bound_eliminates(exact_rhs + 0.01, q_base, d, d_prime, limit, 0.0));
        // Within conservative safety margin (`5e-4` relative on each side) MUST NOT skip.
        assert!(!dual_bound_eliminates(exact_rhs - 10.0, q_base, d, d_prime, limit, 0.0));
        // Strictly below conservative safety margin MUST skip.
        assert!(dual_bound_eliminates(exact_rhs - 25.0, q_base, d, d_prime, limit, 0.0));

        // Fail closed on degenerate / invalid inputs.
        assert!(!dual_bound_eliminates(100.0, q_base, 1600.0, 1600.0, limit, 0.0));
        assert!(!dual_bound_eliminates(100.0, q_base, 3200.0, 1600.0, limit, 0.0));
        assert!(!dual_bound_eliminates(f64::NAN, q_base, d, d_prime, limit, 0.0));
        assert!(!dual_bound_eliminates(100.0, f32::INFINITY, d, d_prime, limit, 0.0));
        assert!(!dual_bound_eliminates(-1.0, q_base, d, d_prime, limit, 0.0));
        assert!(!dual_bound_eliminates(100.0, q_base, d, d_prime, limit, -0.5));
    }

    #[test]
    fn capped_retry_elim_never_eliminates_last_rung_on_exhaustion() {
        let (g, tt, pot, a, b, dir) = build_retry_elim_fixture("exhaust", ParametricSpec::safer_default());
        let safer = Params::builtin("safer", None).unwrap();
        let direct_m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let direct_f = Search::new(&g).route(&g, &direct_m, &a, &b).unwrap();
        let direct_dist = route::assembled_distance(&g, &direct_f, &a, &b);

        // Hard-block the short busy primary (edge 1) and add a tiny penalty on edge 3 so
        // `m` has an overlay and even at d=6400 the shortest legal path (secondary, ~12 km)
        // exceeds a super-tight detour cap of 1.05 * direct_dist (~9 km).
        let overlay = Arc::new(cost::Overlay::with_blocked(vec![(3, 5.0)], vec![1]));
        let base_p = Params {
            detour_cap: 1.05,
            detour_extra_m: 0.0,
            ..safer.clone()
        };
        let m_base = Metric::lazy(&g, base_p.clone())
            .with_potential(Some(pot.clone()))
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&overlay));

        let run = |disable_elim: bool| {
            let mut s = Search::new(&g);
            s.disable_retry_elim = disable_elim;
            let mut tried = Vec::new();
            let mut calls = 0usize;
            let (route, rm) = capped_single_with(
                &mut s,
                &g,
                &m_base,
                &a,
                &b,
                |p| {
                    let is_direct = p.rules == "gh-direct";
                    let mut mm = Metric::lazy(&g, p);
                    if !is_direct {
                        mm = mm
                            .with_potential(Some(pot.clone()))
                            .with_turn_table(Some(Arc::clone(&tt)))
                            .with_overlay(Arc::clone(&overlay));
                    }
                    Box::new(mm)
                },
                |search, sm| {
                    calls += 1;
                    if calls > 2 {
                        tried.push(sm.p.distance_influence);
                    }
                    search.route(&g, sm, &a, &b)
                },
            )
            .unwrap();
            (route, rm.map(|r| r.p.distance_influence), tried, s.last_retry_rungs_eliminated)
        };

        let (r_base, d_base, tried_base, elim_base) = run(true);
        let (r_opt, d_opt, tried_opt, elim_opt) = run(false);
        assert_eq!(elim_base, 0);
        assert!(r_base.distance > 1.05 * direct_dist, "exhaustion fixture must exceed cap even at 6400");
        assert_eq!(d_base, Some(6400.0));
        assert_eq!(d_opt, Some(6400.0), "steps.last() MUST still run when fit is None");
        assert!(tried_opt.contains(&6400.0), "6400.0 fallback rung must be executed");
        assert!(
            elim_opt > 0 && tried_opt.len() < tried_base.len(),
            "earlier rungs should be eliminated (elim={elim_opt}, tried_opt={tried_opt:?}, tried_base={tried_base:?})"
        );
        let des_base: Vec<u32> = r_base.pieces.iter().map(|p| p.de).collect();
        let des_opt: Vec<u32> = r_opt.pieces.iter().map(|p| p.de).collect();
        assert_eq!(des_opt, des_base, "exact route parity on exhaustion");
        assert_eq!(r_opt.cap_skipped, r_base.cap_skipped);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_retry_elim_parity_overlay_new_rider_and_custom() {
        let (g, tt, pot, a, b, dir) = build_retry_elim_fixture("workloads", ParametricSpec::safer_default());
        let safer = Params::builtin("safer", None).unwrap();

        let make_cert = |p: &Params| -> Option<(Arc<TurnTable>, Params)> {
            let mut b_p = safer.clone();
            b_p.distance_influence = p.distance_influence;
            cost::exact_dominance(&b_p, p).map(|_| (Arc::clone(&tt), b_p))
        };

        // 1. Soft avoid overlay on edge 1 (busy primary) & edge 6 (secondary).
        let soft_ov = Arc::new(cost::Overlay::new(vec![(1, 200.0), (6, 150.0)]));
        // 2. Hard avoid overlay blocking edge 6 (secondary).
        let hard_ov = Arc::new(cost::Overlay::with_blocked(Vec::new(), vec![6]));
        // 3. new_rider = true (penalizes secondary roads).
        let mut p_new_rider = safer.clone();
        p_new_rider.new_rider = true;
        // 4. Penalty-only custom Safer profile (stricter busy & moderate factors).
        let mut p_custom = safer.clone();
        p_custom.custom = true;
        p_custom.busy_factor *= 0.5;
        p_custom.moderate_factor *= 0.5;
        p_custom.cross_busy += 30.0;

        let cases: Vec<(&str, Params, Option<Arc<cost::Overlay>>, bool)> = vec![
            ("soft-avoid", safer.clone(), Some(soft_ov), true),
            ("hard-avoid", safer.clone(), Some(hard_ov), true),
            ("new-rider", p_new_rider, None, false),
            ("custom-penalty", p_custom, None, false),
        ];

        // Cap at 2.0x Direct (~11.4 km): Branch B (~9.1 km) fits the cap, while Branch C
        // (~13.7 km) exceeds it within `(NEAR_OVER, FAR_OVER)`, starting bisection at 1600
        // where `Q_base(3200)` eliminates 1600 across all 4 workloads.
        for (label, mut p, overlay, attach_direct_tt) in cases {
            p.detour_cap = 2.0;
            p.detour_extra_m = 0.0;
            let build_metric = |params: Params| {
                let is_direct = params.rules == "gh-direct";
                let mut mm = Metric::lazy(&g, params);
                if !is_direct {
                    mm = mm.with_potential(Some(pot.clone()));
                    if attach_direct_tt {
                        mm = mm.with_turn_table(Some(Arc::clone(&tt)));
                    } else {
                        let cert = make_cert(&mm.p);
                        mm = mm.with_certifying_turn_table(cert);
                    }
                    if let Some(ref ov) = overlay {
                        mm = mm.with_overlay(Arc::clone(ov));
                    }
                }
                mm
            };

            let m_base = build_metric(p.clone());
            let mut s_ref = Search::new(&g);
            s_ref.disable_retry_elim = true;
            let (r_ref, rm_ref) = capped(&mut s_ref, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();

            let mut s_opt = Search::new(&g);
            let (r_opt, rm_opt) = capped(&mut s_opt, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();

            let des_ref: Vec<u32> = r_ref.pieces.iter().map(|pc| pc.de).collect();
            let des_opt: Vec<u32> = r_opt.pieces.iter().map(|pc| pc.de).collect();
            assert_eq!(des_opt, des_ref, "{label}: route diff");
            assert_eq!(
                rm_opt.map(|r| r.p.distance_influence),
                rm_ref.map(|r| r.p.distance_influence),
                "{label}: rung diff"
            );
            assert_eq!(r_opt.cap_skipped, r_ref.cap_skipped, "{label}: cap_skipped diff");
            assert!(s_opt.last_retry_rungs_eliminated > 0, "{label}: expected at least one eliminated retry rung");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_retry_elim_fails_closed_on_ineligible_cases() {
        let (g, tt, pot, a, b, dir) = build_retry_elim_fixture("failclosed", ParametricSpec::safer_default());
        let safer = Params::builtin("safer", None).unwrap();
        let soft_ov = Arc::new(cost::Overlay::new(vec![(1, 200.0)]));

        // 1. Discount / non-dominated custom profile (`hills = "avoid"` boosts flat roads).
        let mut p_hills = safer.clone();
        p_hills.hills = "avoid".into();
        p_hills.hills_strength = 1.0;
        let mut b_400 = safer.clone();
        b_400.distance_influence = 400.0;
        let mut p_hills_400 = p_hills.clone();
        p_hills_400.distance_influence = 400.0;
        assert!(cost::exact_dominance(&b_400, &p_hills_400).is_none());
        let m_hills = Metric::lazy(&g, p_hills_400).with_certifying_turn_table(Some((Arc::clone(&tt), b_400.clone())));
        assert!(m_hills.certifying_turn_table.is_none());
        assert!(retry_elim_base(&m_hills, &m_hills, true, true, false).is_none());

        // 2. Private rider ends (`View::everywhere()`): MUST fail closed.
        let m_priv = Metric::lazy(&g, b_400.clone())
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&soft_ov))
            .with_rider_view(crate::rider_ends::View::everywhere());
        assert!(retry_elim_base(&m_priv, &m_priv, true, true, false).is_none());

        // 3. Weighted / inflated A* (`!is_exact_search`): MUST fail closed.
        let mut p_weighted = b_400.clone();
        p_weighted.long_leg_m = 1.0; // force haversine >= long_leg_m
        p_weighted.long_leg_weight = 1.2;
        let m_weighted = Metric::lazy(&g, p_weighted)
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&soft_ov));
        assert!(!is_exact_search(&m_weighted, &a, &b));

        // Also inflated potential (`divide < 1.0`) or invalid blend weight MUST fail closed even on short leg.
        let mut m_inflated_pot = Metric::lazy(&g, b_400.clone())
            .with_potential(Some(pot.clone()))
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&soft_ov));
        m_inflated_pot.potential.as_mut().unwrap().divide = 0.85;
        assert!(!is_exact_search(&m_inflated_pot, &a, &b));

        let mut m_bad_blend = Metric::lazy(&g, b_400.clone())
            .with_potential(Some(pot.clone()))
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&soft_ov));
        m_bad_blend.potential.as_mut().unwrap().blend = Some((Arc::clone(&pot.potentials), 1.5));
        assert!(!is_exact_search(&m_bad_blend, &a, &b));

        // 4. Multi-leg (`single_leg = false`) and heading-restricted (`no_dir = false`): fail closed,
        //    including directly on `Search::parametric_exact_min_cost`.
        let m_ov = Metric::lazy(&g, b_400.clone())
            .with_potential(Some(pot.clone()))
            .with_turn_table(Some(Arc::clone(&tt)))
            .with_overlay(Arc::clone(&soft_ov));
        assert!(retry_elim_base(&m_ov, &m_ov, false, true, false).is_none());
        assert!(retry_elim_base(&m_ov, &m_ov, true, false, false).is_none());
        assert!(retry_elim_base(&m_ov, &m_ov, true, true, true).is_none());
        let mut a_dir = a;
        a_dir.dir = Some(0);
        let m_base_6400_dir = Metric::lazy(
            &g,
            Params {
                distance_influence: 6400.0,
                ..safer.clone()
            },
        );
        assert_eq!(Search::new(&g).parametric_exact_min_cost(&tt, &g, &m_base_6400_dir, &a_dir, &b), (None, 0));
        let mut b_dir = b;
        b_dir.dir = Some(1);
        assert_eq!(Search::new(&g).parametric_exact_min_cost(&tt, &g, &m_base_6400_dir, &a, &b_dir), (None, 0));

        // 5. Unpinned `d'` table (`pin_rungs = [200.0]`, `td_eps = 0.001`): no pinned `d' > 400`.
        let unpinned_spec = ParametricSpec {
            d_min: 200.0,
            d_max: 6400.0,
            td_eps: 0.001,
            online_eps: 1e-4,
            online_min_sub: 32_768,
            online_min_segs: 2,
            pin_rungs: vec![200.0],
        };
        assert!(pinned_duals_above(&unpinned_spec, 400.0).is_empty());

        // 6. Same-edge direct route (`a.edge == b.edge`): `parametric_exact_min_cost` and `reprice_path`
        //    match exact cost and `capped` produces exact parity.
        let a_same = crate::test_support::at(&g, 0, 0.2);
        let b_same = crate::test_support::at(&g, 0, 0.8);
        let m_base_6400 = Metric::lazy(
            &g,
            Params {
                distance_influence: 6400.0,
                ..safer.clone()
            },
        );
        let mut s_same = Search::new(&g);
        let direct_same = s_same.route(&g, &m_base_6400, &a_same, &b_same).unwrap();
        assert!(direct_same.same_edge);
        let (q_same, _) = s_same.parametric_exact_min_cost(&tt, &g, &m_base_6400, &a_same, &b_same);
        let q_same = q_same.expect("same-edge min cost must succeed");
        assert!(
            (q_same - direct_same.weight).abs() <= 1e-4 * direct_same.weight.max(1.0),
            "same-edge Q_base={q_same} must match exact same-edge weight={}",
            direct_same.weight
        );
        let repriced = reprice_path(&g, &m_base_6400, &direct_same, &a_same, &b_same).expect("reprice same-edge");
        assert!((repriced - f64::from(direct_same.weight)).abs() <= 1e-4 * repriced.max(1.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_retry_elim_does_not_falsely_eliminate_under_f32_drift() {
        use crate::hierarchy::turn_table::{StreamOptions, TtFormat, customize_parametric_to_file_with_prep};
        use crate::test_support::at;

        // Reproduce adversarial sequential `f32` accumulation drift:
        // `P_fit` starts with a heavy edge (`w_0 ~ 530_000`, where `0.5 ULP(f32) = 0.03125`),
        // followed by `K = 6_000` tiny cycleway edges (`w(400) ~ 0.022 < 0.03125`) whose
        // weights round to 0 in `Search::route`'s sequential `f32` sum while contributing
        // `+~130` (`~2.4e-4` relative) in `f64` / `SWTTCH03` Phase-1 accumulation.
        //
        // `P_over` is slightly longer (`> limit`, `< NEAR_OVER * limit` so climbing tries
        // `d = 400` first) and tuned via a small nonnegative overlay so:
        //   - at d = 200: `P_over` beats `P_fit`,
        //   - at d = 400: `C_f32(P_fit; 400) < C_f32(P_over; 400) < C_f64(P_fit; 400)`,
        //     so `Search::route` at d = 400 genuinely returns `P_fit` (which fits `limit`),
        //   - at d' = 800: `Q_base(800)` takes `P_fit`, so exact `Q_base(800) - 0.4 * limit`
        //     exceeds `C_f32(P_over; 400)` by `~1.3e-4` relative — which would have falsely
        //     eliminated `d = 400` under `5e-5` slack, but MUST NOT eliminate under `5e-4`.
        const K: usize = 6_000;
        let start_lon = -900_050_000i32;
        let j1_lon = -900_000_000i32;
        let heavy_end_lon = -899_310_000i32; // ~6.0 km east of j1
        let chain_end_lon = heavy_end_lon;
        let dst_lon = chain_end_lon + 50_000;

        let mut coords = Vec::with_capacity(K + 6);
        coords.push([start_lon, 380_000_000]); // 0: start
        coords.push([j1_lon, 380_000_000]); // 1: split junction
        // Place the K tiny edges along a tight ~0.55 m radius polygon (3.6 deg/step < 30 deg,
        // so turn cost is 0.0 and straight-line `h(v)` stays bounded by the end stub, letting
        // exact A* expand the chain and accumulate the full sequential `f32` rounding drift).
        for i in 0..=K {
            let theta = (i as f64) * (2.0 * std::f64::consts::PI / 100.0);
            let dx = (60.0 * theta.cos()).round() as i32;
            let dy = (60.0 * theta.sin()).round() as i32;
            coords.push([heavy_end_lon + dx, 380_000_000 + dy]); // 2 ..= 2+K
        }
        let end_node = (2 + K) as u32;
        let dst_node = (3 + K) as u32;
        coords.push([dst_lon, 380_000_000]); // 3+K: finish
        let det_mid = (4 + K) as u32;
        // Detour ~7.2 km (`1 -> det_mid -> end_node`, ~1.08x `P_fit`, within `NEAR_OVER = 1.1`).
        coords.push([(j1_lon + chain_end_lon) / 2, 380_125_000]);

        let mut net = Network::new(&coords);
        net.edge(0, 1); // edge 0: start stub
        {
            let heavy = net.edge(1, 2); // edge 1: heavy primary (~6.0 km, w_0 ~ 530_000)
            heavy.way.road_class = crate::kinds::RoadClass::Primary as u8;
            heavy.way.level = crate::kinds::BUSY;
            heavy.way.lanes = 2;
            heavy.way.bike_priority = 0.056;
            heavy.way.maxspeed_fwd = 50.0;
            heavy.way.maxspeed_bwd = 50.0;
        }
        for i in 0..K {
            let tiny = net.edge((2 + i) as u32, (3 + i) as u32);
            tiny.way.road_class = crate::kinds::RoadClass::Cycleway as u8;
            tiny.way.level = crate::kinds::QUIET;
            tiny.way.bike_priority = 1.0;
        }
        let end_stub_edge = net.streets.len() as u32;
        net.edge(end_node, dst_node); // end stub
        let det_e1 = net.streets.len() as u32;
        {
            let d1 = net.edge(1, det_mid);
            d1.way.road_class = crate::kinds::RoadClass::Primary as u8;
            d1.way.level = crate::kinds::BUSY;
            d1.way.lanes = 2;
            d1.way.bike_priority = 0.06165;
            d1.way.maxspeed_fwd = 50.0;
            d1.way.maxspeed_bwd = 50.0;
        }
        let det_e2 = net.streets.len() as u32;
        {
            let d2 = net.edge(det_mid, end_node);
            d2.way.road_class = crate::kinds::RoadClass::Primary as u8;
            d2.way.level = crate::kinds::BUSY;
            d2.way.lanes = 2;
            d2.way.bike_priority = 0.06165;
            d2.way.maxspeed_fwd = 50.0;
            d2.way.maxspeed_bwd = 50.0;
        }
        let g = net.build();

        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let prep = crate::hierarchy::customize::TopologyPrep::with_order(&h, ord);
        let id = h.id();

        let safer = Params::builtin("safer", None).unwrap();
        let spec = ParametricSpec::safer_default();
        let dir = std::env::temp_dir().join(format!("sw-retry-elim-f32-drift-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prof = turn_table::Profile::of_parametric(&g, "safer-param", &safer, spec.clone()).unwrap();
        let path = dir.join("safer.tt");
        customize_parametric_to_file_with_prep(
            &path,
            &g,
            &id,
            &h,
            &prep,
            &prof,
            &serde_json::json!({}),
            &StreamOptions {
                format: TtFormat::V3 { hot_min: 2, spec },
                ..StreamOptions::default()
            },
        )
        .unwrap()
        .unwrap();
        let tt = turn_table::load(&path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap().table;

        let a = at(&g, 0, 0.5);
        let b = at(&g, end_stub_edge, 0.5);

        // Compute exact f32 and f64 costs of `P_fit` and `P_over` at d = 400 without overlay.
        let p400 = Params {
            distance_influence: 400.0,
            ..safer.clone()
        };
        let m400 = Metric::lazy(&g, p400);
        let mut fit_des = Vec::with_capacity(K + 3);
        fit_des.push(0); // edge 0 fwd
        fit_des.push(2); // edge 1 fwd (heavy)
        for i in 0..K {
            fit_des.push(((2 + i) as u32) * 2);
        }
        fit_des.push(end_stub_edge * 2);
        let over_des = vec![0, det_e1 * 2, det_e2 * 2, end_stub_edge * 2];

        let score_f32_f64 = |m: &Metric, des: &[u32]| -> (f32, f64) {
            let s0 = 1.0 - a.frac;
            let sk = b.frac;
            let w0 = m.weight(des[0]);
            let mut acc32 = portion(w0, s0);
            let mut acc64 = f64::from(w0) * s0;
            for i in 0..des.len() - 2 {
                let t = m.turn(des[i], des[i + 1]);
                let w = m.weight(des[i + 1]);
                acc32 = acc32 + t + w;
                acc64 += f64::from(t) + f64::from(w);
            }
            let t = m.turn(des[des.len() - 2], *des.last().unwrap());
            let wk = m.weight(*des.last().unwrap());
            acc32 = acc32 + t + portion(wk, sk);
            acc64 += f64::from(t) + f64::from(wk) * sk;
            (acc32, acc64)
        };

        let (fit_f32_400, fit_f64_400) = score_f32_f64(&m400, &fit_des);
        let (over_f32_400, _over_f64_400) = score_f32_f64(&m400, &over_des);
        let drift = fit_f64_400 - f64::from(fit_f32_400);
        assert!(
            drift > 80.0 && drift / fit_f64_400 > 1.2e-4,
            "fixture must exhibit >1.2e-4 relative f32 drift (got drift={drift:.2}, rel={:.2e})",
            drift / fit_f64_400
        );

        // Place a nonnegative overlay penalty on `det_e1` so at d = 400:
        //   `fit_f32_400 < over_with_ov_400 < fit_f64_400`
        // (midway inside the f32 drift window).
        let target_over_400 = f64::from(fit_f32_400) + drift * 0.45;
        let penalty = (target_over_400 - f64::from(over_f32_400)) as f32;
        assert!(penalty > 0.0, "expected positive tuning penalty (got {penalty})");
        let ov = Arc::new(cost::Overlay::new(vec![(det_e1, penalty)]));

        let m400_ov = m400.with_overlay(Arc::clone(&ov));
        let (over_ov_f32_400, _) = score_f32_f64(&m400_ov, &over_des);
        assert!(
            f64::from(fit_f32_400) < f64::from(over_ov_f32_400) && f64::from(over_ov_f32_400) < fit_f64_400,
            "must place P_over strictly inside f32 drift window: fit_f32={fit_f32_400}, over_ov={over_ov_f32_400}, fit_f64={fit_f64_400}"
        );

        // Compute `P_fit` and Direct distances to set a detour cap that `P_fit` satisfies
        // and `P_over` exceeds (within `NEAR_OVER = 1.1` so `d = 400` is tried first).
        let direct_m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let direct_f = Search::new(&g).route(&g, &direct_m, &a, &b).unwrap();
        let direct_dist = route::assembled_distance(&g, &direct_f, &a, &b);
        let fit_dist = route::assembled_distance(
            &g,
            &Found {
                weight: fit_f32_400,
                des: fit_des.clone(),
                sides: Vec::new(),
                same_edge: false,
                settled: 0,
            },
            &a,
            &b,
        );
        let over_dist = route::assembled_distance(
            &g,
            &Found {
                weight: over_ov_f32_400,
                des: over_des.clone(),
                sides: Vec::new(),
                same_edge: false,
                settled: 0,
            },
            &a,
            &b,
        );
        assert!(fit_dist < over_dist && over_dist / fit_dist < NEAR_OVER);
        let cap = ((fit_dist + 20.0) / direct_dist) as f32;
        let limit = detour_limit(
            &Params {
                detour_cap: cap,
                detour_extra_m: 0.0,
                ..safer.clone()
            },
            direct_dist,
        );
        assert!(fit_dist <= limit && over_dist > limit && over_dist <= NEAR_OVER * limit);

        // Confirm that `Q_base(800) - 0.4 * limit` genuinely exceeds `over_ov_f32_400`
        // (and would have falsely eliminated `d = 400` without the widened `5e-4` margin!).
        let m800_base = Metric::lazy(
            &g,
            Params {
                distance_influence: 800.0,
                ..safer.clone()
            },
        );
        let (q_800, _) = Search::new(&g).parametric_exact_min_cost(&tt, &g, &m800_base, &a, &b);
        let q_800 = q_800.expect("Q_base(800) must succeed");
        let raw_dual_lb_400 = f64::from(q_800) - 0.4 * limit;
        assert!(
            f64::from(over_ov_f32_400) < raw_dual_lb_400,
            "unmargined dual bound must exceed P_over to exercise f32-drift guard: over={over_ov_f32_400}, raw_lb={raw_dual_lb_400}"
        );

        let base_p = Params {
            detour_cap: cap,
            detour_extra_m: 0.0,
            ..safer.clone()
        };
        let build_metric = |params: Params| {
            let is_direct = params.rules == "gh-direct";
            let mut mm = Metric::lazy(&g, params);
            if !is_direct {
                mm = mm.with_turn_table(Some(Arc::clone(&tt))).with_overlay(Arc::clone(&ov));
            }
            mm
        };
        let m_base = build_metric(base_p);

        // Disable TT-Potential to preserve the straight-line `h(v) ≈ 0` setup that
        // induces left-to-right `f32` accumulation underflow along the 4,000-edge spiral.
        let mut s_ref = Search::new(&g);
        s_ref.disable_retry_elim = true;
        s_ref.disable_tt_potential = true;
        let (r_ref, rm_ref) = capped(&mut s_ref, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();

        let mut s_opt = Search::new(&g);
        s_opt.disable_tt_potential = true;
        let (r_opt, rm_opt) = capped(&mut s_opt, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();

        assert_eq!(rm_ref.as_ref().map(|r| r.p.distance_influence), Some(400.0), "baseline must fit at d=400");
        assert_eq!(
            rm_opt.as_ref().map(|r| r.p.distance_influence),
            Some(400.0),
            "retry elimination must NOT falsely skip d=400 under f32 accumulation drift"
        );
        assert_eq!(s_opt.last_retry_rungs_eliminated, 0);
        let des_ref: Vec<u32> = r_ref.pieces.iter().map(|pc| pc.de).collect();
        let des_opt: Vec<u32> = r_opt.pieces.iter().map(|pc| pc.de).collect();
        assert_eq!(des_opt, des_ref, "exact route parity under f32 drift");
        assert_eq!(r_opt.cap_skipped, r_ref.cap_skipped);

        // With TT-Potential enabled, retry elimination also maintains exact route parity.
        let mut s_tt_ref = Search::new(&g);
        s_tt_ref.disable_retry_elim = true;
        let (r_tt_ref, rm_tt_ref) = capped(&mut s_tt_ref, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();
        let mut s_tt_opt = Search::new(&g);
        let (r_tt_opt, rm_tt_opt) = capped(&mut s_tt_opt, &g, &m_base, &a, &b, |q| Box::new(build_metric(q))).unwrap();
        assert_eq!(
            rm_tt_opt.as_ref().map(|r| r.p.distance_influence),
            rm_tt_ref.as_ref().map(|r| r.p.distance_influence)
        );
        let des_tt_ref: Vec<u32> = r_tt_ref.pieces.iter().map(|pc| pc.de).collect();
        let des_tt_opt: Vec<u32> = r_tt_opt.pieces.iter().map(|pc| pc.de).collect();
        assert_eq!(des_tt_opt, des_tt_ref, "exact route parity with TT-Potential");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
