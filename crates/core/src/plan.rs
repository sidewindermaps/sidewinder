//! Planning a trip between two points: snap both, search, put the route together.

use crate::car;
use crate::cost::{Metric, Params};
use crate::graph::{Graph, haversine};
use crate::route::{self, Route};
use crate::search::{Found, Search, Snap};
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
    let bisect = steps.len() > 2
        && route_dist > NEAR_OVER * limit
        && (exactly(&m.p, a, b)
            || steps
                .iter()
                .zip(&mut rungs)
                .all(|(&d, rung)| guided(rung.insert(retry(d)), single_leg, no_dir, search.disable_turn_tables)));
    // The rungs below `lo` don't fit; `hi` and every rung above it do.
    let (mut lo, mut hi) = (0, steps.len());
    let mut fit: Option<(Found, Option<R>)> = None;
    let mut over: (Found, Option<R>) = (found, None);
    let mut over_cap_skipped = false;
    while lo < hi {
        let i = if bisect { (lo + hi) / 2 } else { lo };
        let rm = rungs[i].take().unwrap_or_else(|| retry(steps[i]));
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

/// Whether `m`'s searches are guaranteed exact on a leg of any length (so
/// detour-cap ladder bisection preserves monotonicity): either Turn-Table CCH
/// cannot fall back to unguided weighted A* (`!m.has_via_bans()` and exact at
/// `m.p.distance_influence`), or `m` has an admissible hierarchy potential.
fn guided(m: &Metric, single_leg: bool, no_dir: bool, disable_turn_tables: bool) -> bool {
    let tt_exact = turn_table_eligible(m, single_leg, no_dir, disable_turn_tables)
        && !m.has_via_bans()
        && m.turn_table
            .as_deref()
            .is_some_and(|tt| tt.parametric_spec().is_none_or(|s| s.is_pinned_exact(m.p.distance_influence)));
    tt_exact || (m.potential.is_some() && m.bounded_by_potential())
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
}
