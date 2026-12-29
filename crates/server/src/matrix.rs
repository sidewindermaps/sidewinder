//! `POST /v1/matrix`: travel times from one point to many, accelerated by
//! Turn-Table CCH / RPHAST (`SWTTCH01`) or CCH-guided A* (`SWWGHT04`) when
//! available, with automatic `Tree` fallback and Safer's distance cap checked
//! point by point.

mod rect;

use crate::admission::{queue_started, run_within_limits};
use crate::detours::{MAX_STOPS, STOP_SNAP_M};
use crate::map::Map;
use crate::{App, Avoid, Problem, QUEUE_WAIT, off_map, point, stopped, street};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::hierarchy::turn_table::{self, MatrixCell, SharedForwardQuery, TurnTable, TurnTableRphastQuery, TurnTableTargetSelection};
use sidewinder_core::search::{MAX_SETTLED, Search, SearchControl, SearchStopped, Snap, Tree, WORK_CHUNK};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::sync::OwnedSemaphorePermit;

pub(crate) const DEFAULT_MAX_TIME_S: f64 = 1800.0;
pub(crate) const MAX_TIME_S: f64 = 3600.0;

/// Maximum helper search workers borrowed for parallel `PotentialAstar` matrix
/// execution (4 threads total including the request's own worker).
const MAX_MATRIX_HELPERS: usize = 3;

/// Minimum number of unique near targets at which Turn-Table RPHAST's target
/// selection + downward sweep beats lazy shared-forward-climb TT-CCH on `1 × N`
/// (Missouri measurements show RPHAST beating shared-climb from 4+ targets).
const TT_RPHAST_MIN_TARGETS: usize = 4;

/// Maximum `Estimate::looseness()` for `SWWGHT04` CCH-guided A* matrix dispatch.
const POTENTIAL_LOOSENESS_MAX: f32 = 2.0;

/// Internal engine selection for `/v1/matrix` (publicly hidden for parity tests
/// and A/B benchmarks).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixEngine {
    /// Automatic dispatch: `SWTTCH01` (shared climb / RPHAST) -> `SWWGHT04` A* -> `Tree`.
    Auto,
    /// Legacy outward `Tree::forward_time_reach` Dijkstra.
    Tree,
    /// Per-target `SWWGHT04` CCH-guided A* (bypassing Turn-Table CCH).
    PotentialAstar,
    /// Lazy incremental shared-forward-climb Turn-Table CCH (`SWTTCH01`).
    TurnTableShared,
    /// Full Turn-Table RPHAST downward sweep (`SWTTCH01`).
    TurnTableRphast,
}

/// Deserializes an optional field that must NOT be explicit JSON `null` when present.
fn deserialize_some<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// Travel times from one point to many (`from`/`to`), or a rectangular matrix
/// (`origins`/`destinations`), on `POST /v1/matrix`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MatrixBody {
    #[serde(default, deserialize_with = "deserialize_some")]
    pub from: Option<Vec<f64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub to: Option<Vec<Vec<f64>>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub origins: Option<Vec<Vec<f64>>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub destinations: Option<Vec<Vec<f64>>>,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    #[serde(default = "default_max_time")]
    pub max_duration: f64,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
    /// Opt-in `.tt` auto-promotion access (`Off` when auto-hit thresholds are `0`).
    #[serde(skip)]
    pub customize_tt: crate::customizer::CustomizeAccess,
}

enum MatrixShape<'a> {
    Single { from: &'a [f64], to: &'a [Vec<f64>] },
    Rect { origins: &'a [Vec<f64>], destinations: &'a [Vec<f64>] },
}

impl MatrixBody {
    fn shape(&self) -> Result<MatrixShape<'_>, Problem> {
        let has_single = self.from.is_some() || self.to.is_some();
        let has_rect = self.origins.is_some() || self.destinations.is_some();
        if has_single && has_rect {
            return Err(Problem::bad(
                "Couldn't read that request: send either from and to, or origins and destinations, not both.",
            ));
        }
        if has_rect {
            match (self.origins.as_deref(), self.destinations.as_deref()) {
                (Some(origins), Some(destinations)) => Ok(MatrixShape::Rect { origins, destinations }),
                _ => Err(Problem::bad("Couldn't read that request: send both origins and destinations.")),
            }
        } else {
            match (self.from.as_deref(), self.to.as_deref()) {
                (Some(from), Some(to)) => Ok(MatrixShape::Single { from, to }),
                (None, None) => Err(Problem::bad("Couldn't read that request: send from and to, or origins and destinations.")),
                _ => Err(Problem::bad("Couldn't read that request: send both from and to.")),
            }
        }
    }
}

crate::street_request! { MatrixBody => Matrix }

pub(crate) fn default_max_time() -> f64 {
    DEFAULT_MAX_TIME_S
}

/// Conservative per-target A* settle cap for unbounded matrix legs so an
/// unreachable, via-ban-trapped, or huge-detour target cannot burn 8M–64M
/// settles and fail a `200 OK` matrix with `422 search_exhausted`.
fn astar_matrix_leg_cap(max_time: f64) -> usize {
    ((max_time / 1800.0) * 150_000.0).clamp(10_000.0, 250_000.0) as usize
}

/// Whether Turn-Table RPHAST's target selection + linear downward sweep beats
/// lazy shared-forward-climb TT-CCH (`TurnTableShared`).
///
/// On regional graphs (<= 2M nodes), RPHAST beats shared-climb from 4+ targets
/// once targets are not strictly local (`>= 2 km`). On continental graphs
/// (> 2M nodes) or local radii (`< 2 km`), early `min_dist_b >= best` pruning
/// in `TurnTableShared` avoids the top separator clique. Under tight per-search
/// `max_settled` budgets, prefer `TurnTableShared` so `G_T` does not climb to
/// the root unnecessarily.
fn should_use_tt_rphast(n_nodes: usize, unique_targets: usize, max_straight: f64, control: &SearchControl) -> bool {
    if control.max_settled < MAX_SETTLED {
        return false;
    }
    let min_targets = if n_nodes > 2_000_000 {
        if max_straight < 5_000.0 { 32 } else { 16 }
    } else if max_straight < 2_000.0 {
        16
    } else {
        TT_RPHAST_MIN_TARGETS
    };
    unique_targets >= min_targets
}

/// Whether Turn-Table RPHAST's target selection + linear downward sweep beats
/// lazy shared-forward-climb TT-CCH (`TurnTableShared`) for a rectangular
/// `n_origs × n_dests` batch.
///
/// For `n_origs >= 2 && n_origs <= n_dests`, a single `TurnTableTargetSelection`
/// (`G_T`) is amortized across all `n_origs` origins while replacing
/// `n_origs * n_dests` backward climbs with `n_origs` linear sweeps.
///
/// Guards:
/// - Tight per-search `max_settled` budgets stay on `TurnTableShared` so `G_T`
///   never climbs to the root unnecessarily.
/// - Asymmetric `n_origs > n_dests` batches stay on `TurnTableShared`
///   (`many_to_one` along the smaller axis).
/// - `1 × N` delegates unchanged to [`should_use_tt_rphast`].
/// - Continental graphs (`> 20M` nodes) keep the strict local (`< 5 km`)
///   threshold (`>= 32` targets) so local boxes avoid the deep continental top
///   separator clique.
pub(crate) fn should_use_tt_rphast_rect(n_nodes: usize, n_origs: usize, n_dests: usize, max_straight: f64, control: &SearchControl) -> bool {
    if control.max_settled < MAX_SETTLED || n_origs == 0 || n_origs > n_dests || n_dests < TT_RPHAST_MIN_TARGETS {
        return false;
    }
    if n_origs == 1 {
        return should_use_tt_rphast(n_nodes, n_dests, max_straight, control);
    }
    let pairs = n_origs.saturating_mul(n_dests);
    if n_nodes > 20_000_000 {
        if max_straight < 5_000.0 {
            n_dests >= 32
        } else {
            n_dests >= 16 || (n_dests >= 8 && pairs >= 64)
        }
    } else if n_nodes > 2_000_000 {
        if max_straight < 2_000.0 {
            n_dests >= 32
        } else if max_straight < 5_000.0 {
            n_dests >= 32 || (n_dests >= 8 && pairs >= 64)
        } else {
            n_dests >= 16 || (n_dests >= 8 && pairs >= 32)
        }
    } else if max_straight < 2_000.0 {
        n_dests >= 16 || (n_dests >= 8 && pairs >= 64)
    } else {
        n_dests >= TT_RPHAST_MIN_TARGETS
    }
}

/// Typical real-world travel speed (m/s) used to estimate `Tree::forward_time`'s
/// actual explored radius (rather than `top_speed`'s ferry upper bound).
fn typical_speed(p: &Params) -> f64 {
    if p.is_car() {
        15.0
    } else if p.foot {
        1.4
    } else {
        4.8
    }
}

/// Effective parallel throughput multiplier for per-target `PotentialAstar`
/// relative to single-threaded execution.
fn astar_thread_scale(available_threads: usize) -> f64 {
    match available_threads {
        0 | 1 => 1.0,
        2 => 1.75,
        3 => 2.4,
        4 => 3.1,
        5 => 3.6,
        _ => 4.0,
    }
}

/// Whether per-target `SWWGHT04` CCH-guided A* beats an unguided outward `Tree`
/// Dijkstra search for `unique_targets` near points spread up to `max_straight`
/// metres under `max_time` seconds, given `available_threads` workers and
/// potential `looseness`.
fn should_use_potential_astar(p: &Params, unique_targets: usize, max_straight: f64, max_time: f64, available_threads: usize, looseness: f32) -> bool {
    if unique_targets == 0
        || !max_time.is_finite()
        || !max_straight.is_finite()
        || !looseness.is_finite()
        || max_time < 120.0
        || looseness > POTENTIAL_LOOSENESS_MAX
    {
        return false;
    }
    let reach_m = typical_speed(p) * max_time;
    let tree_radius = max_straight.min(reach_m);
    if tree_radius < 500.0 {
        return false;
    }
    // Loose custom potentials at regional distances routinely hit `leg_cap`
    // and fall back to `Tree` after wasting per-target A* settles.
    if looseness > 1.35 && tree_radius >= 12_000.0 {
        return false;
    }
    if unique_targets == 1 {
        return true;
    }
    if max_time < 240.0 && unique_targets > 12 {
        return false;
    }

    // Single-worker exact-potential (`looseness == 1.0`) crossover target
    // count by profile family and effective `Tree` radius.
    let mut cap_targets = usize::MAX;
    let base_1w: f64 = if p.is_car() {
        let base = if tree_radius >= 15_000.0 {
            55.0
        } else if tree_radius >= 8_000.0 {
            24.0
        } else if tree_radius >= 3_000.0 {
            18.0
        } else {
            6.0
        };
        if p.car_motorway_extra > 0.0 || p.car_trunk_extra > 0.0 || p.car_turn_per_km > 0.0 {
            base * 0.5
        } else {
            base
        }
    } else if p.foot {
        let wide_walk = p.beside_busy_factor < 1.0 || p.park_factor > 1.0 || p.sight_factor > 1.0 || p.cross_busy > 60.0;
        if tree_radius < 1_500.0 {
            if wide_walk { 4.0 } else { 2.0 }
        } else if tree_radius < 3_500.0 {
            if wide_walk { 40.0 } else { 10.0 }
        } else {
            24.0
        }
    } else if p.detour_cap > 0.0 {
        // Detour-capped profiles (Safer and Safer-based customs): when targets
        // extend past realistic riding reach, slow-unproved points frequently
        // trigger `needs_tree_tiebreak` and run `Tree` after A*, so cap A* to
        // small batches regardless of helper count. Inside riding reach, A*
        // scales strongly with worker count while keeping 1-worker batches
        // below the `Tree` crossover so busy servers never invert latency.
        if max_straight > reach_m * 0.88 {
            cap_targets = if tree_radius >= 6_000.0 { 32 } else { 24 };
            if tree_radius >= 6_000.0 { 25.0 } else { 8.0 }
        } else if tree_radius >= 3_500.0 {
            50.0
        } else if tree_radius >= 1_500.0 {
            36.0
        } else {
            10.0
        }
    } else {
        let tight_bike = !p.bike_crossings && p.busy_factor >= 1.0 && p.park_factor <= 1.0 && p.sight_factor <= 1.0 && p.distance_influence >= 80.0;
        if tight_bike {
            if tree_radius >= 12_000.0 {
                120.0
            } else if tree_radius >= 3_500.0 {
                100.0
            } else if tree_radius >= 1_500.0 {
                55.0
            } else {
                12.0
            }
        } else if tree_radius >= 12_000.0 {
            10.0
        } else if tree_radius >= 6_000.0 {
            24.0
        } else if tree_radius >= 1_500.0 {
            45.0
        } else {
            10.0
        }
    };

    // Loose custom potentials expand A*'s search ellipse quadratically with
    // distance, lowering the crossover where per-target A* beats one `Tree`.
    let excess = f64::from((looseness - 1.0).max(0.0));
    let looseness_divisor = if excess <= 0.02 {
        1.0
    } else {
        let r_norm = tree_radius / 5_000.0;
        1.0 + 2.2 * excess * (1.0 + r_norm * r_norm)
    };

    let max_targets = ((base_1w * astar_thread_scale(available_threads) / looseness_divisor).floor() as usize).min(cap_targets);
    unique_targets <= max_targets
}

/// Whether `SWWGHT04` potentials are tight enough on a continental graph
/// (`> 2M` nodes, deep elimination tree) that `available_threads` `PotentialAstar`
/// beats single-threaded Turn-Table CCH on local radii (`< 10 km`).
///
/// Profiles with conditional crossing or stress penalties (`safer`, `explore`,
/// `walk-chill`, `walk-explore`) leave a wider turn-cost gap in node-level
/// `SWWGHT04` potentials, so TT-CCH wins even locally (`6.2 vs 6.9 ms` at 1×8
/// and `28.9 vs 56.8 ms` at 1×50 on continental `safer`). Near-shortest-path
/// profiles (`direct`, `scofflaw`, `walk-direct`) have tight node potentials,
/// so parallel A* avoids the continental elimination-tree floor (`4.1 vs 7.9 ms`
/// at 1×8 and `21.4 vs 29.4 ms` at 1×50 on continental `direct` at 4 threads),
/// whereas at 1 thread TT-CCH already wins past tiny batches.
fn prefer_continental_local_astar(n_nodes: usize, p: &Params, unique_targets: usize, max_straight: f64, available_threads: usize, looseness: f32) -> bool {
    if !(n_nodes > 2_000_000
        && max_straight < 10_000.0
        && looseness <= 1.05
        && !p.is_car()
        && p.detour_cap == 0.0
        && !p.bike_crossings
        && p.busy_factor >= 1.0
        && p.park_factor <= 1.0
        && p.sight_factor <= 1.0
        && (!p.foot || (p.beside_busy_factor >= 1.0 && p.cross_busy <= 60.0)))
    {
        return false;
    }
    let max_targets = match available_threads {
        0 | 1 => 4,
        2 => 24,
        3 => 48,
        _ => 64,
    };
    unique_targets <= max_targets
}

#[derive(Clone, Copy)]
struct AutoEngineAsk<'a> {
    n_nodes: usize,
    p: &'a Params,
    unique_targets: usize,
    max_straight: f64,
    max_time: f64,
    has_tt: bool,
    pot_ok: bool,
    looseness: f32,
    available_threads: usize,
    control: &'a SearchControl,
}

fn choose_auto_engine(ask: &AutoEngineAsk<'_>) -> MatrixEngine {
    let AutoEngineAsk {
        n_nodes,
        p,
        unique_targets,
        max_straight,
        max_time,
        has_tt,
        pot_ok,
        looseness,
        available_threads,
        control,
    } = *ask;
    // For dense nearby clusters, an outward `Tree` settles only a few hundred
    // to a couple thousand directions (~0.5–2 ms), beating per-target unpacking
    // and avoiding continental roots.
    let dense_local = (max_straight < 1_500.0 && unique_targets >= 8) || (n_nodes > 2_000_000 && max_straight < 2_500.0 && unique_targets >= 32);
    let pot_astar_ok = !dense_local && pot_ok && should_use_potential_astar(p, unique_targets, max_straight, max_time, available_threads, looseness);
    if pot_astar_ok && prefer_continental_local_astar(n_nodes, p, unique_targets, max_straight, available_threads, looseness) {
        MatrixEngine::PotentialAstar
    } else if has_tt && !dense_local {
        if should_use_tt_rphast(n_nodes, unique_targets, max_straight, control) {
            MatrixEngine::TurnTableRphast
        } else {
            MatrixEngine::TurnTableShared
        }
    } else if pot_astar_ok {
        MatrixEngine::PotentialAstar
    } else {
        MatrixEngine::Tree
    }
}

/// Deduplication key for target snaps: identical edge + fraction (plus original
/// coordinates on sided walks) produce identical routes.
fn snap_key(s: &Snap, sided: bool) -> (u32, u64, Option<[u64; 2]>) {
    let orig = if sided { s.original.map(|p| [p[0].to_bits(), p[1].to_bits()]) } else { None };
    (s.edge, s.frac.to_bits(), orig)
}

impl App {
    /// POST /v1/matrix: travel times and distances from one point to many,
    /// with per-point cap checks.
    pub fn matrix(&self, body: &MatrixBody) -> Result<Value, Problem> {
        self.matrix_controlled(body, &SearchControl::request())
    }

    /// Runs `/v1/matrix` with an explicit engine backend (for parity tests and
    /// controlled A/B benchmarks).
    #[doc(hidden)]
    pub fn matrix_with_engine(&self, body: &MatrixBody, engine: MatrixEngine) -> Result<Value, Problem> {
        self.matrix_controlled_with_engine(body, &SearchControl::request(), engine)
    }

    #[doc(hidden)]
    pub fn matrix_with_engine_controlled(&self, body: &MatrixBody, control: &SearchControl, engine: MatrixEngine) -> Result<Value, Problem> {
        self.matrix_controlled_with_engine(body, control, engine)
    }

    pub(crate) fn matrix_controlled(&self, body: &MatrixBody, control: &SearchControl) -> Result<Value, Problem> {
        self.matrix_controlled_with_engine(body, control, MatrixEngine::Auto)
    }

    fn matrix_controlled_with_engine(&self, body: &MatrixBody, control: &SearchControl, engine: MatrixEngine) -> Result<Value, Problem> {
        let (raw_from, raw_to) = match body.shape()? {
            MatrixShape::Single { from, to } => (from, to),
            MatrixShape::Rect { origins, destinations } => {
                return self.matrix_rectangular_controlled_with_engine(body, origins, destinations, control, engine);
            }
        };
        let started = Instant::now();
        let from = point(raw_from)?;
        if !(1..=MAX_STOPS).contains(&raw_to.len()) {
            return Err(Problem::bad(format!("A matrix works with 1 to {MAX_STOPS} points at a time.")));
        }
        if !(body.max_duration >= 0.0 && body.max_duration.is_finite()) {
            return Err(Problem::bad("maxDuration is a number of seconds, 0 or more."));
        }
        // A point that can't be read is the request's fault, as on
        // `/v1/route`; one that's readable but off every map is null.
        let to = raw_to.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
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
        if p.is_car() && map.g.car_ways.is_empty() {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        match body.customize_tt {
            crate::customizer::CustomizeAccess::Off => {}
            crate::customizer::CustomizeAccess::Internal => {
                map.record_tt_auto_hit(&p, crate::customizer::Origin::Internal);
            }
            crate::customizer::CustomizeAccess::Public => {
                map.record_tt_auto_hit(&p, crate::customizer::Origin::Public);
            }
        }
        let drive = p
            .is_car()
            .then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        let control = drive.as_ref().unwrap_or(control);
        let g = map.g;
        // Points are placed, and private streets opened at the ends, as
        // `/v1/route` does them.
        let resolved = body.avoid.resolve_for_route_controlled(map, &p, control)?;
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
        let per_pair_turns = p.is_car() && p.car_turn_per_km > 0.0;
        let src_car_ends = p.is_car().then(|| sidewinder_core::car::Ends::from(&m, src.edge));
        let src_car_area = p.is_car().then(|| sidewinder_core::car::area_of(g, src.edge)).flatten();
        let view = |e: u32| map.rider_ends.then(|| sidewinder_core::rider_ends::View::for_leg(&m, src.edge, e)).flatten();
        let own: Vec<bool> = if p.is_car() {
            if per_pair_turns {
                // `fewer-turns` routes every near target per-pair via `matrix_via_potential_astar`,
                // where `Search::drive` computes both `for_drive_leg` and `car::Ends::of`.
                vec![false; snaps.len()]
            } else {
                let ends = src_car_ends.as_ref().unwrap();
                snaps
                    .iter()
                    .map(|s| s.is_some_and(|s| sidewinder_core::car::area_of(g, s.edge).is_some_and(|a| !ends.contains(a))))
                    .collect()
            }
        } else {
            snaps.iter().map(|s| s.is_some_and(|s| view(s.edge) != view(src.edge))).collect()
        };
        // A point a straight line at the mode's top speed can't reach in
        // time is null on any route, the tree's and the capped search's alike.
        // The search pauses once every other point's answer is final.
        let straights: Vec<f64> = snaps.iter().map(|s| s.as_ref().map_or(0.0, |s| graph::haversine(src.point, s.point))).collect();
        let far: Vec<bool> = snaps
            .iter()
            .zip(&straights)
            .map(|(s, &straight)| s.is_some() && out_of_reach(&p, straight, max_time))
            .collect();
        // Each point in another area: its leg's uncapped search, as the
        // tree's answer would be (None: not such a point).
        let mut settled = 0;
        let mut own_rows: Vec<Option<Option<(f64, f64)>>> = vec![None; snaps.len()];
        for (i, s) in snaps.iter().enumerate() {
            let Some(s) = s.filter(|_| own[i] && !far[i]) else { continue };
            own_rows[i] = Some(if p.is_car() {
                match map.search_measured(&m, &src, &s, control, false) {
                    Ok((found, s_work)) => {
                        settled += s_work;
                        found.map(|(_, d, t)| (d, t))
                    }
                    Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                    Err(SearchStopped::Exhausted) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                    Err(SearchStopped::Exhausted) => None,
                }
            } else {
                match map.search(&map.leg_metric(&m, &src, &s), &src, &s, control) {
                    Ok(r) => {
                        settled += r.settled;
                        Some((r.distance, r.time))
                    }
                    Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                    Err(e) if e.code == "no_route" || e.code == "search_exhausted" => None,
                    Err(e) => return Err(e),
                }
            });
        }

        // Deduplicate near targets so identical snaps are routed once.
        let sided = tree_m.sided();
        let mut near_indices: Vec<usize> = Vec::new();
        let mut unique_snaps: Vec<Snap> = Vec::new();
        let mut near_to_unique: Vec<usize> = Vec::new();
        let mut dedup: HashMap<(u32, u64, Option<[u64; 2]>), usize> = HashMap::new();
        let mut max_straight = 0.0f64;
        for (i, s) in snaps.iter().enumerate() {
            let Some(s) = *s else { continue };
            if own[i] || far[i] {
                continue;
            }
            near_indices.push(i);
            max_straight = max_straight.max(straights[i]);
            let key = snap_key(&s, sided);
            let uid = match dedup.get(&key) {
                Some(&u) => u,
                None => {
                    let u = unique_snaps.len();
                    dedup.insert(key, u);
                    unique_snaps.push(s);
                    u
                }
            };
            near_to_unique.push(uid);
        }

        let tt_opt = turn_table::metric_eligible(&tree_m);
        let looseness = tree_m.potential.as_ref().map_or(f32::INFINITY, |e| e.looseness());
        let pot_ok = !tree_m.has_overlay() && tree_m.bounded_by_potential() && looseness <= POTENTIAL_LOOSENESS_MAX;
        let leg_cap = astar_matrix_leg_cap(max_time);
        let n_unique = unique_snaps.len();
        // Borrow up to `MAX_MATRIX_HELPERS` idle search workers only when the
        // shared work budget comfortably covers concurrent `WorkBatch`
        // reservations without hoarding-induced exhaustion non-determinism, and
        // stay single-threaded under tight per-search `max_settled` budgets.
        let max_helpers = if n_unique >= 2 {
            let min_parallel_budget = n_unique.min(4).saturating_mul(leg_cap).max(4 * WORK_CHUNK * 4);
            if control.max_settled >= MAX_SETTLED && control.work.remaining() >= min_parallel_budget {
                (n_unique - 1).min(MAX_MATRIX_HELPERS).min(self.admission.workers().saturating_sub(1))
            } else {
                0
            }
        } else {
            0
        };

        let (chosen, helpers) = if per_pair_turns {
            // `car-fewer-turns` prices turns by each pair's straight-line distance
            // (`for_drive_leg`), so every target must be routed per-pair rather than
            // sharing one outward `Tree` with `car_turn_extra == 0`.
            let helpers = if max_helpers > 0 {
                self.admission.try_helpers(max_helpers)
            } else {
                Vec::new()
            };
            (MatrixEngine::PotentialAstar, helpers)
        } else {
            match engine {
                MatrixEngine::Tree => (MatrixEngine::Tree, Vec::new()),
                MatrixEngine::TurnTableShared => (
                    if tt_opt.is_some() {
                        MatrixEngine::TurnTableShared
                    } else {
                        MatrixEngine::Tree
                    },
                    Vec::new(),
                ),
                MatrixEngine::TurnTableRphast => (
                    if tt_opt.is_some() {
                        MatrixEngine::TurnTableRphast
                    } else {
                        MatrixEngine::Tree
                    },
                    Vec::new(),
                ),
                MatrixEngine::PotentialAstar => {
                    if pot_ok {
                        let helpers = if max_helpers > 0 {
                            self.admission.try_helpers(max_helpers)
                        } else {
                            Vec::new()
                        };
                        (MatrixEngine::PotentialAstar, helpers)
                    } else {
                        (MatrixEngine::Tree, Vec::new())
                    }
                }
                MatrixEngine::Auto => {
                    let tt_auto = tt_opt.is_some() && !(p.is_car() && src_car_area.is_some());
                    // Only borrow helper permits when `PotentialAstar` could win at
                    // full helper parallelism; then re-evaluate with the exact
                    // granted worker count and immediately release permits if
                    // `Tree` or Turn-Table CCH beats `PotentialAstar`.
                    let mut auto_ask = AutoEngineAsk {
                        n_nodes: g.n_nodes(),
                        p: &p,
                        unique_targets: n_unique,
                        max_straight,
                        max_time,
                        has_tt: tt_auto,
                        pot_ok,
                        looseness,
                        available_threads: 1 + max_helpers,
                        control,
                    };
                    let optimistic = choose_auto_engine(&auto_ask);
                    if optimistic == MatrixEngine::PotentialAstar && max_helpers > 0 {
                        let helpers = self.admission.try_helpers(max_helpers);
                        auto_ask.available_threads = 1 + helpers.len();
                        let chosen = choose_auto_engine(&auto_ask);
                        if chosen == MatrixEngine::PotentialAstar {
                            (chosen, helpers)
                        } else {
                            drop(helpers);
                            (chosen, Vec::new())
                        }
                    } else {
                        (optimistic, Vec::new())
                    }
                }
            }
        };

        let tree_ctx = TreeReachCtx {
            map,
            tree_m: &tree_m,
            p: &p,
            src: &src,
            src_car_ends: src_car_ends.as_ref(),
            max_time,
            control,
        };
        let reach_targets = ReachTargets {
            snaps: &snaps,
            straights: &straights,
            far: &far,
            own: &own,
            own_rows: &own_rows,
        };
        let batch_ctx = MatrixBatchCtx {
            map,
            tree_m: &tree_m,
            src: &src,
            unique_snaps: &unique_snaps,
            per_pair_turns,
            max_time,
            leg_cap,
            control,
        };

        let (tree, checks) = if chosen == MatrixEngine::Tree {
            drop(helpers);
            self.matrix_via_tree(&tree_ctx, &reach_targets, &mut settled)?
        } else {
            let batch = if unique_snaps.is_empty() {
                drop(helpers);
                if let Some(reason) = control.stop(0) {
                    return Err(stopped(reason));
                }
                MatrixBatch::Rows(Vec::new())
            } else {
                match chosen {
                    MatrixEngine::TurnTableShared => {
                        drop(helpers);
                        self.matrix_via_turn_table(&batch_ctx, tt_opt.unwrap(), false, &mut settled)?
                    }
                    MatrixEngine::TurnTableRphast => {
                        drop(helpers);
                        self.matrix_via_turn_table(&batch_ctx, tt_opt.unwrap(), true, &mut settled)?
                    }
                    MatrixEngine::PotentialAstar => {
                        // Bypass Turn-Table CCH inside per-target A* whenever `PotentialAstar`
                        // was selected (explicitly or by `Auto` for continental local direct).
                        self.matrix_via_potential_astar(&batch_ctx, true, helpers, &mut settled)?
                    }
                    MatrixEngine::Auto | MatrixEngine::Tree => unreachable!(),
                }
            };

            match batch {
                MatrixBatch::FallbackToTree => self.matrix_via_tree(&tree_ctx, &reach_targets, &mut settled)?,
                MatrixBatch::Rows(unique_rows) => {
                    let max_time_tree = f64::from(max_time as f32).min(max_time);
                    let top_dist = top_speed(&p) * max_time;
                    let mut rows: Vec<Option<(f64, f64)>> = snaps.iter().zip(&own_rows).map(|(_, own_row)| own_row.flatten()).collect();
                    let mut costs: Vec<f32> = vec![sidewinder_core::cost::INF; snaps.len()];
                    let mut max_in_time_cost = 0.0f32;
                    for (&i, &uid) in near_indices.iter().zip(&near_to_unique) {
                        if let Some((c, d, t)) = unique_rows[uid] {
                            rows[i] = Some((d, t));
                            costs[i] = c;
                            if t <= max_time_tree && c > max_in_time_cost {
                                max_in_time_cost = c;
                            }
                        }
                    }

                    let checks: Vec<Option<bool>> = snaps
                        .iter()
                        .zip(&rows)
                        .zip(&straights)
                        .zip(&far)
                        .map(|(((s, r), &straight), &is_far)| {
                            (!is_far).then(|| s.as_ref().is_some_and(|_| reach_needs_capped_search(&p, r.map(|(d, _)| d), straight, max_time)))
                        })
                        .collect();

                    // Exact parity guard for Safer's `REACH_CAP_CHECKS` cutoff:
                    // every in-time near target proves `Tree::forward_time`'s
                    // cost limit is at least `max_in_time_cost`, so any target
                    // strictly cheaper than `proved_limit` is provably settled
                    // by `Tree`. We track both:
                    // - `maybe_extra`: `far` points or slow near points
                    //   (`straight <= top_dist`) that `Tree` could leave
                    //   unsettled (`None` -> `true`), plus borderline distance
                    //   tolerance for `measure` vs `assemble` polyline length;
                    // - `maybe_false`: slack-band points
                    //   (`top_dist < straight <= out_of_reach`) whose unbounded
                    //   detour yields `Some(true)` here but `Some(false)` if
                    //   `Tree` leaves them unsettled.
                    let needs_tree_tiebreak = if p.detour_cap > 0.0 {
                        let definite_yes = checks.iter().filter(|&&c| c == Some(true)).count();
                        let proved_limit = max_in_time_cost * (1.0 - 1e-4);
                        let mut maybe_extra = 0usize;
                        let mut maybe_false = 0usize;
                        let mut borderline_slow = false;
                        for (i, s) in snaps.iter().enumerate() {
                            if s.is_none() || own[i] {
                                continue;
                            }
                            if far[i] {
                                maybe_extra += 1;
                                continue;
                            }
                            let slow_unproved = rows[i].is_some_and(|(_, t)| t > max_time_tree) && costs[i] >= proved_limit;
                            if checks[i] == Some(true) {
                                if straights[i] > top_dist && slow_unproved {
                                    maybe_false += 1;
                                }
                            } else if checks[i] == Some(false) && slow_unproved && straights[i] <= top_dist {
                                maybe_extra += 1;
                                if let Some((d, _)) = rows[i] {
                                    let lim = sidewinder_core::plan::detour_limit(&p, straights[i]);
                                    if d >= lim * 0.999 - 1.0 {
                                        borderline_slow = true;
                                    }
                                }
                            }
                        }
                        let min_yes = definite_yes.saturating_sub(maybe_false);
                        let max_yes = definite_yes + maybe_extra;
                        let crosses_cap = definite_yes > 0 && min_yes <= REACH_CAP_CHECKS && max_yes > REACH_CAP_CHECKS;
                        let slack_band_check = definite_yes <= REACH_CAP_CHECKS && maybe_false > 0;
                        let borderline_check = min_yes <= REACH_CAP_CHECKS && borderline_slow;
                        crosses_cap || slack_band_check || borderline_check
                    } else {
                        false
                    };

                    if needs_tree_tiebreak {
                        self.matrix_via_tree(&tree_ctx, &reach_targets, &mut settled)?
                    } else {
                        (rows, checks)
                    }
                }
            }
        };

        control.request_result().map_err(stopped)?;
        // The points where Safer's distance cap could change the answer get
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

    fn matrix_via_tree(&self, ctx: &TreeReachCtx<'_>, targets: &ReachTargets<'_>, settled: &mut usize) -> Result<ReachRows, Problem> {
        let TreeReachCtx {
            map,
            tree_m,
            p,
            src,
            src_car_ends,
            max_time,
            control,
        } = *ctx;
        let ReachTargets {
            snaps,
            straights,
            far,
            own,
            own_rows,
        } = *targets;
        let g = map.g;
        let pick = |want: bool| -> Vec<Snap> {
            snaps
                .iter()
                .zip(far)
                .zip(own)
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
        if let Some(ends) = src_car_ends {
            fwd.set_car_ends(ends.clone());
        }
        let mut paused = fwd.forward_time_reach(g, tree_m, src, max_time as f32, &near, &beyond);
        let answers = |fwd: &Tree, paused: bool| -> ReachRows {
            let tree: Vec<Option<(f64, f64)>> = snaps
                .iter()
                .zip(own_rows)
                .map(|(s, own)| match own {
                    Some(row) => *row,
                    None => s
                        .as_ref()
                        .and_then(|s| fwd.to_point(g, tree_m, s))
                        .map(|(_, d, t)| (f64::from(d), f64::from(t))),
                })
                .collect();
            // Whether each point needs /route's capped search: None for a
            // point beyond reach whose tree answer the pause left unknown.
            let needs = snaps
                .iter()
                .zip(&tree)
                .zip(straights)
                .zip(far)
                .map(|(((s, t), &straight), &is_far)| {
                    (!(paused && is_far)).then(|| s.as_ref().is_some_and(|_| reach_needs_capped_search(p, t.map(|(d, _)| d), straight, max_time)))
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
            fwd.resume(g, tree_m);
            paused = false;
            if fwd.result().is_ok() {
                (tree, checks) = answers(&fwd, paused);
            }
        }
        if let Err(reason) = fwd.result() {
            map.return_trees(fwd, bwd);
            return Err(stopped(reason));
        }
        *settled += fwd.settled;
        map.return_trees(fwd, bwd);
        // Reconcile per-pair `car::Ends` whenever a destination differs from
        // `src_ends`: either a backward shut-in target the tree couldn't reach,
        // or (when `src` itself opened shut-in escape lots) a reached target
        // inside `src`'s own public area where `/v1/route` wouldn't cut through
        // those lots. Zero overhead when `src_ends` is empty and `tree[i]` hit.
        if p.is_car()
            && !g.car_ends.is_empty()
            && let Some(src_ends) = src_car_ends
        {
            let src_has_ends = !src_ends.is_empty();
            for (i, s) in snaps.iter().enumerate() {
                let Some(s) = s.filter(|_| !far[i] && !own[i] && (tree[i].is_none() || src_has_ends)) else {
                    continue;
                };
                if sidewinder_core::car::Ends::of(tree_m, src.edge, s.edge) != *src_ends {
                    match map.search_measured(tree_m, src, &s, control, false) {
                        Ok((found, s_work)) => {
                            *settled += s_work;
                            tree[i] = found.map(|(_, d, t)| (d, t));
                        }
                        Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                        Err(SearchStopped::Exhausted) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                        Err(SearchStopped::Exhausted) => {}
                    }
                }
            }
        }
        Ok((tree, checks))
    }

    fn matrix_via_turn_table(&self, ctx: &MatrixBatchCtx<'_>, tt: &TurnTable, use_rphast: bool, settled: &mut usize) -> Result<MatrixBatch, Problem> {
        let MatrixBatchCtx {
            map,
            tree_m,
            src,
            unique_snaps,
            leg_cap,
            control,
            ..
        } = *ctx;
        let g = map.g;
        let (mut shared, mut rphast) = map
            .tt_matrices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));

        let mut batch_settled = 0usize;
        let mut cells = vec![MatrixCell::Unreachable; unique_snaps.len()];
        let tt_res = if use_rphast {
            let sel = match TurnTableTargetSelection::new(tt, g, tree_m, unique_snaps, control) {
                Ok(sel) => sel,
                Err(SearchStopped::Cancelled) => {
                    map.return_tt_matrix(shared, rphast);
                    return Err(stopped(SearchStopped::Cancelled));
                }
                Err(SearchStopped::Exhausted) => {
                    map.return_tt_matrix(shared, rphast);
                    if control.work.exhausted() {
                        return Err(stopped(SearchStopped::Exhausted));
                    }
                    return Ok(MatrixBatch::FallbackToTree);
                }
            };
            let sel_work = sel.setup_work();
            batch_settled += sel_work;
            let mut q_control = control.clone();
            if q_control.max_settled < MAX_SETTLED {
                q_control.max_settled = q_control.max_settled.saturating_sub(sel_work);
            }
            rphast.one_to_many(tt, g, tree_m, &sel, src, &q_control, &mut cells)
        } else {
            shared.one_to_many(tt, g, tree_m, src, unique_snaps, control, &mut cells)
        };
        map.return_tt_matrix(shared, rphast);
        let tt_settled = match tt_res {
            Ok(s) => s,
            Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
            Err(SearchStopped::Exhausted) => {
                if control.work.exhausted() {
                    return Err(stopped(SearchStopped::Exhausted));
                }
                return Ok(MatrixBatch::FallbackToTree);
            }
        };
        batch_settled += tt_settled;
        *settled += batch_settled;

        let mode = crate::mode_of(&tree_m.p);
        let mut rows = Vec::with_capacity(unique_snaps.len());
        for (cell, dst) in cells.into_iter().zip(unique_snaps) {
            match cell {
                MatrixCell::Reached { cost, distance, duration } => {
                    map.telemetry
                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                    rows.push(Some((cost, distance, duration)));
                }
                MatrixCell::Unreachable => {
                    map.telemetry
                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                    rows.push(None);
                }
                MatrixCell::Fallback(reason) => {
                    map.telemetry.record_matrix_turn_table(mode, reason);
                    let mut leg_control = control.clone();
                    if leg_control.max_settled < MAX_SETTLED {
                        leg_control.max_settled = leg_control.max_settled.saturating_sub(batch_settled);
                    }
                    leg_control.max_settled = leg_control.max_settled.min(leg_cap);
                    match map.search_measured(tree_m, src, dst, &leg_control, true) {
                        Ok((found, s)) => {
                            batch_settled += s;
                            *settled += s;
                            rows.push(found);
                        }
                        Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                        Err(SearchStopped::Exhausted) => {
                            if control.work.exhausted() {
                                return Err(stopped(SearchStopped::Exhausted));
                            }
                            return Ok(MatrixBatch::FallbackToTree);
                        }
                    }
                }
            }
        }
        Ok(MatrixBatch::Rows(rows))
    }

    fn matrix_via_potential_astar(
        &self,
        ctx: &MatrixBatchCtx<'_>,
        bypass_tt: bool,
        helpers: Vec<OwnedSemaphorePermit>,
        settled: &mut usize,
    ) -> Result<MatrixBatch, Problem> {
        let MatrixBatchCtx {
            map,
            tree_m,
            src,
            unique_snaps,
            per_pair_turns,
            max_time,
            leg_cap,
            control,
        } = *ctx;
        let g = map.g;
        let n = unique_snaps.len();
        // Time-bounded single-target `Tree` fallback for `fewer-turns` when A*
        // hits `leg_cap` (unreachable or far-detour target on a graph without
        // potentials): uses the exact per-pair `for_drive_leg` metric and ends.
        let single_leg_tree = |dst: &Snap, tree_control: &SearchControl| -> Result<(MatrixRow, usize), SearchStopped> {
            let leg_m = tree_m.for_drive_leg(graph::haversine(src.point, dst.point));
            let (mut tree, aux) = map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
            tree.control = tree_control.clone();
            tree.set_car_ends(sidewinder_core::car::Ends::of(&leg_m, src.edge, dst.edge));
            tree.forward_time_to(g, &leg_m, src, max_time as f32, std::slice::from_ref(dst));
            let res = tree.result();
            let row = res
                .is_ok()
                .then(|| tree.to_point(g, &leg_m, dst).map(|(c, d, t)| (c, f64::from(d), f64::from(t))))
                .flatten();
            let work = tree.settled;
            map.return_trees(tree, aux);
            res?;
            Ok((row, work))
        };

        if helpers.is_empty() {
            let mut search = map
                .searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| Search::new(g));
            search.disable_turn_tables = bypass_tt;
            let mut rows = Vec::with_capacity(n);
            let mut batch_settled = 0usize;
            let mut fallback = false;
            let res: Result<(), SearchStopped> = (|| {
                for dst in unique_snaps {
                    let mut leg_control = control.clone();
                    if leg_control.max_settled < MAX_SETTLED {
                        leg_control.max_settled = leg_control.max_settled.saturating_sub(batch_settled);
                    }
                    let caller_cap = leg_control.max_settled;
                    leg_control.max_settled = caller_cap.min(leg_cap);
                    search.control = leg_control;
                    let found = search.route(g, tree_m, src, dst);
                    batch_settled += search.settled;
                    if control.is_cancelled() || search.stopped == Some(SearchStopped::Cancelled) {
                        return Err(SearchStopped::Cancelled);
                    }
                    if found.is_none() && (search.gave_up || search.stopped == Some(SearchStopped::Exhausted) || control.work.exhausted()) {
                        if control.work.exhausted() {
                            return Err(SearchStopped::Exhausted);
                        }
                        if per_pair_turns {
                            if caller_cap <= leg_cap {
                                return Err(SearchStopped::Exhausted);
                            }
                            let mut tree_ctrl = control.clone();
                            if tree_ctrl.max_settled < MAX_SETTLED {
                                tree_ctrl.max_settled = tree_ctrl.max_settled.saturating_sub(batch_settled);
                            }
                            let (row, s) = single_leg_tree(dst, &tree_ctrl)?;
                            batch_settled += s;
                            rows.push(row);
                            continue;
                        }
                        fallback = true;
                        return Ok(());
                    }
                    rows.push(found.map(|f| {
                        let (d, t) = sidewinder_core::route::measure(g, tree_m, &f, src, dst);
                        (f.weight, d, t)
                    }));
                }
                Ok(())
            })();
            search.disable_turn_tables = false;
            map.return_search(search);
            res.map_err(stopped)?;
            *settled += batch_settled;
            if fallback {
                return Ok(MatrixBatch::FallbackToTree);
            }
            return Ok(MatrixBatch::Rows(rows));
        }

        let next = AtomicUsize::new(0);
        let batch_cancel = Arc::new(AtomicBool::new(false));
        let need_tree_fallback = AtomicBool::new(false);
        let slots: Vec<std::sync::Mutex<Option<MatrixRow>>> = (0..n).map(|_| std::sync::Mutex::new(None)).collect();
        let worker_base_control = control.with_abort(batch_cancel.clone());
        let worker_control = {
            let mut c = worker_base_control.clone();
            c.max_settled = c.max_settled.min(leg_cap);
            c
        };
        let run_worker = || -> Result<usize, SearchStopped> {
            let mut search = map
                .searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| Search::new(g));
            search.disable_turn_tables = bypass_tt;
            let mut local_settled = 0usize;
            let res: Result<(), SearchStopped> = (|| {
                loop {
                    if batch_cancel.load(Ordering::Relaxed) || control.is_cancelled() {
                        return Ok(());
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= n {
                        return Ok(());
                    }
                    let dst = &unique_snaps[idx];
                    search.control = worker_control.clone();
                    let found = search.route(g, tree_m, src, dst);
                    local_settled += search.settled;
                    if control.is_cancelled() {
                        batch_cancel.store(true, Ordering::Relaxed);
                        return Err(SearchStopped::Cancelled);
                    }
                    if search.stopped == Some(SearchStopped::Cancelled) {
                        // Peer worker tripped `batch_cancel` after exhaustion or fallback.
                        return Ok(());
                    }
                    let val = if found.is_none() && (search.gave_up || search.stopped == Some(SearchStopped::Exhausted) || control.work.exhausted()) {
                        if control.work.exhausted() {
                            batch_cancel.store(true, Ordering::Relaxed);
                            return Err(SearchStopped::Exhausted);
                        }
                        if per_pair_turns {
                            if control.max_settled <= leg_cap {
                                batch_cancel.store(true, Ordering::Relaxed);
                                return Err(SearchStopped::Exhausted);
                            }
                            match single_leg_tree(dst, &worker_base_control) {
                                Ok((row, s)) => {
                                    local_settled += s;
                                    row
                                }
                                Err(SearchStopped::Cancelled) if !control.is_cancelled() => return Ok(()),
                                Err(e) => {
                                    batch_cancel.store(true, Ordering::Relaxed);
                                    return Err(e);
                                }
                            }
                        } else {
                            batch_cancel.store(true, Ordering::Relaxed);
                            need_tree_fallback.store(true, Ordering::Relaxed);
                            return Ok(());
                        }
                    } else {
                        found.map(|f| {
                            let (d, t) = sidewinder_core::route::measure(g, tree_m, &f, src, dst);
                            (f.weight, d, t)
                        })
                    };
                    *slots[idx].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(val);
                }
            })();
            search.disable_turn_tables = false;
            map.return_search(search);
            res.map(|()| local_settled)
        };

        let mut worker_results: Vec<Result<usize, SearchStopped>> = Vec::with_capacity(1 + helpers.len());
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(helpers.len());
            for permit in helpers {
                handles.push(s.spawn(|| {
                    let _permit = permit;
                    run_worker()
                }));
            }
            worker_results.push(run_worker());
            for h in handles {
                match h.join() {
                    Ok(r) => worker_results.push(r),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
        });

        let mut batch_settled = 0usize;
        let mut first_err: Option<SearchStopped> = None;
        for r in worker_results {
            match r {
                Ok(s) => batch_settled += s,
                Err(e) => {
                    if first_err.is_none() || e == SearchStopped::Cancelled {
                        first_err = Some(e);
                    }
                }
            }
        }
        if control.is_cancelled() {
            return Err(stopped(SearchStopped::Cancelled));
        }
        if let Some(reason) = first_err {
            return Err(stopped(reason));
        }
        *settled += batch_settled;
        if need_tree_fallback.load(Ordering::Relaxed) {
            return Ok(MatrixBatch::FallbackToTree);
        }
        let rows = slots
            .into_iter()
            .map(|slot| slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).unwrap_or(None))
            .collect();
        Ok(MatrixBatch::Rows(rows))
    }
}

/// A reach checks Safer's distance cap point by point for at most this many
/// points; past that, every point keeps the outward search's answer.
pub(crate) const REACH_CAP_CHECKS: usize = 8;

struct TreeReachCtx<'a> {
    map: &'a Map,
    tree_m: &'a Metric<'static>,
    p: &'a Params,
    src: &'a Snap,
    src_car_ends: Option<&'a sidewinder_core::car::Ends>,
    max_time: f64,
    control: &'a SearchControl,
}

struct ReachTargets<'a> {
    snaps: &'a [Option<Snap>],
    straights: &'a [f64],
    far: &'a [bool],
    own: &'a [bool],
    own_rows: &'a [Option<Option<(f64, f64)>>],
}

struct MatrixBatchCtx<'a> {
    map: &'a Map,
    tree_m: &'a Metric<'static>,
    src: &'a Snap,
    unique_snaps: &'a [Snap],
    per_pair_turns: bool,
    max_time: f64,
    leg_cap: usize,
    control: &'a SearchControl,
}

/// One resolved matrix target: `(cost, distance_m, duration_s)`, or `None` if unreachable.
type MatrixRow = Option<(f32, f64, f64)>;

/// Outcome of an accelerated matrix backend before applying `detour_cap` checks.
enum MatrixBatch {
    Rows(Vec<MatrixRow>),
    /// A leg hit its conservative settle cap (unreachable / blocked / huge
    /// detour); cleanly fall back to `matrix_via_tree`.
    FallbackToTree,
}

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

/// The fastest a traveller can go on any stretch, metres a second: 150 km/h
/// by car (`car::MAX_KMH`), or a ferry's 30 km/h by bike and 15 on foot (bikes
/// ride 18 km/h at most, 10% faster downhill; walkers 5). A test holds every
/// profile's stretches to it.
pub fn top_speed(p: &Params) -> f64 {
    if p.is_car() {
        f64::from(sidewinder_core::car::MAX_KMH) / 3.6
    } else if p.foot {
        15.0 / 3.6
    } else {
        30.0 / 3.6
    }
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
    let (mut body, mut uses): (MatrixBody, Vec<crate::gates::Capability>) = match crate::read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let (plan_points, log_items, is_rect) = match body.shape() {
        Ok(MatrixShape::Single { to, .. }) => (to.len(), to.len(), false),
        Ok(MatrixShape::Rect { origins, destinations }) => (origins.len().max(destinations.len()), origins.len().saturating_mul(destinations.len()), true),
        Err(p) => return crate::answer(Err(p)),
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
    // A plan's own most points, before any search; the engine's own limits
    // (`MAX_STOPS` per axis, `MAX_MATRIX_PAIRS` pairs) are checked with the rest of the request.
    if let Err(r) = crate::gates::size(&app, &grant, crate::gates::Size::MATRIX_POINTS, plan_points, |most| {
        if is_rect {
            format!("Your plan's matrix takes up to {most} origins or destinations at a time.")
        } else {
            format!("Your plan's matrix takes up to {most} points at a time.")
        }
    }) {
        return *r;
    }
    body.customize_tt = crate::profiles::customize_tt_auto_access(&app, &grant);
    let what = street::log_line("matrix", &street, log_items);
    run_within_limits(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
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

    #[test]
    fn auto_dispatch_guards_local_and_continental_queries() {
        let direct = Params::builtin("direct", None).unwrap();
        // #4: Never dispatch PotentialAstar for tiny max_time or tiny radius, even for 1 target.
        assert!(!should_use_potential_astar(&direct, 1, 2_000.0, 60.0, 4, 1.0));
        assert!(!should_use_potential_astar(&direct, 1, 300.0, 1800.0, 4, 1.0));
        assert!(should_use_potential_astar(&direct, 1, 2_000.0, 1800.0, 1, 1.0));

        // #5: RPHAST vs SharedForwardQuery scales with radius, graph size, and max_settled.
        let req = SearchControl::request();
        let tight = SearchControl {
            max_settled: 500,
            ..SearchControl::request()
        };
        assert!(!should_use_tt_rphast(500_000, 10, 5_000.0, &tight));
        assert!(should_use_tt_rphast(500_000, 4, 3_000.0, &req));
        assert!(!should_use_tt_rphast(500_000, 4, 1_000.0, &req));
        assert!(should_use_tt_rphast(500_000, 16, 1_000.0, &req));
        // Continental graph (> 2M nodes): avoid RPHAST for small or local queries.
        assert!(!should_use_tt_rphast(30_000_000, 4, 100.0, &req));
        assert!(!should_use_tt_rphast(30_000_000, 12, 10_000.0, &req));
        assert!(should_use_tt_rphast(30_000_000, 16, 10_000.0, &req));
        assert!(!should_use_tt_rphast(30_000_000, 20, 3_000.0, &req));
        assert!(should_use_tt_rphast(30_000_000, 32, 3_000.0, &req));

        // Continental local direct/walk-direct prefers parallel PotentialAstar over TT-CCH,
        // while safer/explore/car, >= 10 km radii, and busy 1-worker calls stay on TT-CCH.
        let safer = Params::builtin("safer", None).unwrap();
        let explore = Params::builtin("explore", None).unwrap();
        let walk_direct = Params::builtin("walk-direct", None).unwrap();
        let walk_chill = Params::builtin("walk-chill", None).unwrap();
        let car = Params::builtin("car", None).unwrap();

        let continental = AutoEngineAsk {
            n_nodes: 100_000_000,
            p: &direct,
            unique_targets: 8,
            max_straight: 5_000.0,
            max_time: 1800.0,
            has_tt: true,
            pot_ok: true,
            looseness: 1.0,
            available_threads: 4,
            control: &req,
        };
        assert_eq!(choose_auto_engine(&continental), MatrixEngine::PotentialAstar);
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 50,
                max_straight: 8_000.0,
                ..continental
            }),
            MatrixEngine::PotentialAstar
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &walk_direct,
                max_straight: 3_000.0,
                ..continental
            }),
            MatrixEngine::PotentialAstar
        );
        // At 1 worker on continental graphs with TT-CCH, only tiny batches beat TT-CCH locally.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 4,
                available_threads: 1,
                ..continental
            }),
            MatrixEngine::PotentialAstar
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                available_threads: 1,
                ..continental
            }),
            MatrixEngine::TurnTableShared
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 50,
                max_straight: 8_000.0,
                available_threads: 1,
                ..continental
            }),
            MatrixEngine::TurnTableRphast
        );
        // At 2 workers, small local direct batches still beat TT-CCH while 50-target falls back to RPHAST.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                available_threads: 2,
                ..continental
            }),
            MatrixEngine::PotentialAstar
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 50,
                max_straight: 8_000.0,
                available_threads: 2,
                ..continental
            }),
            MatrixEngine::TurnTableRphast
        );
        // Without SWWGHT04 potentials, continental local direct still uses TT-CCH.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                pot_ok: false,
                looseness: f32::INFINITY,
                ..continental
            }),
            MatrixEngine::TurnTableShared
        );
        // Regional (>= 10 km) direct on continental graphs uses TT-CCH / RPHAST.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                max_straight: 15_000.0,
                ..continental
            }),
            MatrixEngine::TurnTableShared
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 20,
                max_straight: 15_000.0,
                ..continental
            }),
            MatrixEngine::TurnTableRphast
        );
        // Dense local clusters stay on Tree.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 50,
                max_straight: 2_000.0,
                ..continental
            }),
            MatrixEngine::Tree
        );
        // Safer, explore, walk-chill, car stay on TT-CCH even locally on continental graphs.
        assert_eq!(choose_auto_engine(&AutoEngineAsk { p: &safer, ..continental }), MatrixEngine::TurnTableShared);
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &safer,
                unique_targets: 50,
                max_straight: 8_000.0,
                ..continental
            }),
            MatrixEngine::TurnTableRphast
        );
        assert_eq!(choose_auto_engine(&AutoEngineAsk { p: &explore, ..continental }), MatrixEngine::TurnTableShared);
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &walk_chill,
                max_straight: 3_000.0,
                ..continental
            }),
            MatrixEngine::TurnTableShared
        );
        assert_eq!(choose_auto_engine(&AutoEngineAsk { p: &car, ..continental }), MatrixEngine::TurnTableShared);
        // Regional graphs (<= 2M nodes) keep TT-CCH even for local direct.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                n_nodes: 500_000,
                ..continental
            }),
            MatrixEngine::TurnTableRphast
        );

        // Worker-aware & looseness-aware PotentialAstar vs Tree dispatch (no TT-CCH):
        // 1-worker 65-target Safer urban falls back to Tree (no 1-worker inversion),
        // while 4-worker 65-target and 128-target Safer urban use parallel PotentialAstar.
        let no_tt = AutoEngineAsk {
            n_nodes: 2_066_000,
            p: &safer,
            unique_targets: 65,
            has_tt: false,
            ..continental
        };
        assert_eq!(choose_auto_engine(&AutoEngineAsk { available_threads: 1, ..no_tt }), MatrixEngine::Tree);
        assert_eq!(choose_auto_engine(&no_tt), MatrixEngine::PotentialAstar);
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk { unique_targets: 128, ..no_tt }),
            MatrixEngine::PotentialAstar
        );
        // Detour-capped Safer beyond realistic riding reach avoids A* + Tree tiebreak past small batches.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 8,
                max_straight: 10_000.0,
                available_threads: 1,
                ..no_tt
            }),
            MatrixEngine::PotentialAstar
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 50,
                max_straight: 10_000.0,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        // Loose custom potentials sharply cut the A* target ceiling, especially at 1 worker or regional radius.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 25,
                looseness: 1.65,
                available_threads: 1,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 25,
                looseness: 1.65,
                ..no_tt
            }),
            MatrixEngine::PotentialAstar
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                unique_targets: 8,
                max_straight: 25_000.0,
                max_time: 3600.0,
                looseness: 1.65,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        // Short-duration walks stay on Tree since actual walking reach is tiny.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &walk_direct,
                unique_targets: 25,
                max_time: 600.0,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &walk_direct,
                unique_targets: 25,
                available_threads: 1,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &walk_direct,
                unique_targets: 25,
                ..no_tt
            }),
            MatrixEngine::PotentialAstar
        );
        // Car urban avoids 1-worker A* blowup while keeping 4-worker parallel speedup.
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &car,
                unique_targets: 50,
                available_threads: 1,
                ..no_tt
            }),
            MatrixEngine::Tree
        );
        assert_eq!(
            choose_auto_engine(&AutoEngineAsk {
                p: &car,
                unique_targets: 50,
                ..no_tt
            }),
            MatrixEngine::PotentialAstar
        );
        // Defensive non-finite guards for direct callers.
        assert!(!should_use_potential_astar(&direct, 1, f64::NAN, 1800.0, 4, 1.0));
        assert!(!should_use_potential_astar(&direct, 1, 5_000.0, f64::NAN, 4, 1.0));
        assert!(!should_use_potential_astar(&direct, 1, 5_000.0, 1800.0, 4, f32::NAN));
        assert!(!should_use_potential_astar(&direct, 1, f64::INFINITY, 1800.0, 4, 1.0));

        // Monotonicity invariants:
        // 1) Worker count: if `t` workers select PotentialAstar, `t + 1` never downgrades it.
        // 2) Target count: if `n >= 1` targets fall back to Tree, `n + 1` never switches back to PotentialAstar.
        for prof in [&direct, &safer, &explore, &walk_direct, &walk_chill, &car] {
            for &r in &[1_000.0, 3_000.0, 5_000.0, 10_000.0, 25_000.0] {
                for &max_t in &[180.0, 600.0, 1800.0, 3600.0] {
                    for &loose in &[1.0f32, 1.25, 1.3, 1.7] {
                        for &n in &[1usize, 2, 4, 8, 25, 50, 65, 128] {
                            let mut saw_astar = false;
                            for t in 1..=6 {
                                let ok = should_use_potential_astar(prof, n, r, max_t, t, loose);
                                if saw_astar {
                                    assert!(ok, "non-monotone in threads for {prof:?} n={n} r={r} max_t={max_t} loose={loose} t={t}");
                                }
                                saw_astar = ok;
                            }
                        }
                        for t in 1..=6 {
                            let mut saw_tree = false;
                            for n in 1..=256 {
                                let ok = should_use_potential_astar(prof, n, r, max_t, t, loose);
                                if saw_tree {
                                    assert!(!ok, "non-monotone in targets for {prof:?} n={n} r={r} max_t={max_t} loose={loose} t={t}");
                                }
                                saw_tree = !ok;
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rect_rphast_dispatch_thresholds_and_monotonicity() {
        let req = SearchControl::request();
        let tight = SearchControl {
            max_settled: 500,
            ..SearchControl::request()
        };

        // Missouri-sized state graph (2.07M nodes): 10×10 dispatches to RPHAST,
        // while 1×10, tiny rectangular batches, asymmetric N > M, and tight budgets stay on Shared.
        let mo_nodes = 2_066_438;
        assert!(should_use_tt_rphast_rect(mo_nodes, 10, 10, 12_000.0, &req));
        assert!(should_use_tt_rphast_rect(mo_nodes, 10, 10, 2_400.0, &req));
        assert!(should_use_tt_rphast_rect(mo_nodes, 4, 8, 6_000.0, &req));
        assert!(should_use_tt_rphast_rect(mo_nodes, 5, 20, 12_000.0, &req));
        assert!(!should_use_tt_rphast_rect(mo_nodes, 2, 5, 10_000.0, &req));
        assert!(!should_use_tt_rphast_rect(mo_nodes, 1, 10, 12_000.0, &req));
        assert!(should_use_tt_rphast_rect(mo_nodes, 1, 16, 12_000.0, &req));
        assert!(!should_use_tt_rphast_rect(mo_nodes, 20, 5, 12_000.0, &req));
        assert!(!should_use_tt_rphast_rect(mo_nodes, 200, 1, 12_000.0, &req));
        assert!(!should_use_tt_rphast_rect(mo_nodes, 10, 10, 12_000.0, &tight));

        // Continental (> 20M nodes): strict local (< 5 km) guard prevents RPHAST on 4×10 and 10×10,
        // while allowing >= 32 local targets and >= 8×8 regional boxes.
        let cont_nodes = 50_000_000;
        assert!(!should_use_tt_rphast_rect(cont_nodes, 4, 10, 3_000.0, &req));
        assert!(!should_use_tt_rphast_rect(cont_nodes, 10, 10, 3_000.0, &req));
        assert!(should_use_tt_rphast_rect(cont_nodes, 10, 32, 3_000.0, &req));
        assert!(!should_use_tt_rphast_rect(cont_nodes, 2, 10, 10_000.0, &req));
        assert!(should_use_tt_rphast_rect(cont_nodes, 10, 10, 10_000.0, &req));
        assert!(should_use_tt_rphast_rect(cont_nodes, 50, 50, 15_000.0, &req));
        assert!(!should_use_tt_rphast_rect(cont_nodes, 50, 10, 15_000.0, &req));

        // `1 × N` delegates identically to `should_use_tt_rphast`.
        for &n_nodes in &[500_000, 2_066_438, 50_000_000] {
            for &n_dests in &[1, 3, 4, 8, 10, 15, 16, 20, 31, 32, 50] {
                for &r in &[1_000.0, 2_500.0, 6_000.0, 15_000.0] {
                    assert_eq!(
                        should_use_tt_rphast_rect(n_nodes, 1, n_dests, r, &req),
                        should_use_tt_rphast(n_nodes, n_dests, r, &req),
                        "1xN mismatch at n_nodes={n_nodes} n_dests={n_dests} r={r}"
                    );
                }
            }
        }

        // Monotonicity across all 4 axes (for `n_origs <= n_dests`):
        // 1) increasing `n_origs` never flips true -> false
        // 2) increasing `n_dests` never flips true -> false
        // 3) increasing `max_straight` never flips true -> false
        // 4) increasing `n_nodes` never flips false -> true (decreasing `n_nodes` never flips true -> false)
        let node_tiers = [500_000usize, 2_000_000, 2_066_438, 20_000_000, 50_000_000];
        let radii = [500.0, 1_500.0, 1_999.0, 2_000.0, 3_000.0, 4_999.0, 5_000.0, 10_000.0, 25_000.0];
        let sizes = [1usize, 2, 3, 4, 7, 8, 10, 15, 16, 20, 31, 32, 50];

        for &r in &radii {
            for &n_nodes in &node_tiers {
                for &n_dests in &sizes {
                    let mut saw_true = false;
                    for n_origs in 1..=n_dests {
                        let ok = should_use_tt_rphast_rect(n_nodes, n_origs, n_dests, r, &req);
                        if saw_true {
                            assert!(ok, "non-monotone in n_origs at n_nodes={n_nodes} {n_origs}x{n_dests} r={r}");
                        }
                        saw_true = ok;
                    }
                }
                for &n_origs in &sizes {
                    let mut saw_true = false;
                    for &n_dests in sizes.iter().filter(|&&d| d >= n_origs) {
                        let ok = should_use_tt_rphast_rect(n_nodes, n_origs, n_dests, r, &req);
                        if saw_true {
                            assert!(ok, "non-monotone in n_dests at n_nodes={n_nodes} {n_origs}x{n_dests} r={r}");
                        }
                        saw_true = ok;
                    }
                }
            }
        }
        for &n_nodes in &node_tiers {
            for &n_origs in &sizes {
                for &n_dests in sizes.iter().filter(|&&d| d >= n_origs) {
                    let mut saw_true = false;
                    for &r in &radii {
                        let ok = should_use_tt_rphast_rect(n_nodes, n_origs, n_dests, r, &req);
                        if saw_true {
                            assert!(ok, "non-monotone in max_straight at n_nodes={n_nodes} {n_origs}x{n_dests} r={r}");
                        }
                        saw_true = ok;
                    }
                }
            }
        }
        for &r in &radii {
            for &n_origs in &sizes {
                for &n_dests in sizes.iter().filter(|&&d| d >= n_origs) {
                    let mut saw_false = false;
                    for &n_nodes in &node_tiers {
                        let ok = should_use_tt_rphast_rect(n_nodes, n_origs, n_dests, r, &req);
                        if saw_false {
                            assert!(!ok, "non-monotone in n_nodes at n_nodes={n_nodes} {n_origs}x{n_dests} r={r}");
                        }
                        saw_false = !ok;
                    }
                }
            }
        }
    }
}
