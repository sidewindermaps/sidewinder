//! Rectangular `N × M` (including `N × 1` reverse) execution for `POST /v1/matrix`.
//!
//! Groups origin-destination pairs by the loaded map covering both endpoints
//! (preferring the origin's owner, and driving-capable maps for `mode: "car"`),
//! then dispatches each map's sub-matrix symmetrically along the smaller axis
//! (`forward` when `N <= M`, `backward` when `N > M`) across Turn-Table RPHAST,
//! Turn-Table shared climbs (`one_to_many` / `many_to_one`), CCH-guided A*, and
//! forward/backward `Tree` reach searches.

use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Maximum origins or destinations per rectangular `/v1/matrix` request.
pub(crate) const MAX_MATRIX_SIDE: usize = MAX_STOPS;

/// Maximum origin-destination pairs (`origins.len() * destinations.len()`) per
/// rectangular `/v1/matrix` request.
pub(crate) const MAX_MATRIX_PAIRS: usize = 2_500;

/// Hard cap on total Safer detour-cap retries across a rectangular matrix so a
/// large batch can never trigger hundreds of extra capped searches.
const RECT_CAP_CHECKS_MAX: usize = 64;

#[derive(Clone, Copy)]
struct RectAutoAsk<'a> {
    n_nodes: usize,
    p: &'a Params,
    n_origs: usize,
    n_dests: usize,
    max_straight: f64,
    max_time: f64,
    has_tt: bool,
    pot_ok: bool,
    looseness: f32,
    available_threads: usize,
    control: &'a SearchControl,
}

fn choose_rect_auto_engine(ask: &RectAutoAsk<'_>) -> MatrixEngine {
    let RectAutoAsk {
        n_nodes,
        p,
        n_origs,
        n_dests,
        max_straight,
        max_time,
        has_tt,
        pot_ok,
        looseness,
        available_threads,
        control,
    } = *ask;
    let n_minor = n_origs.min(n_dests);
    let n_major = n_origs.max(n_dests);
    if n_minor == 1 {
        let mut picked = choose_auto_engine(&AutoEngineAsk {
            n_nodes,
            p,
            unique_targets: n_major,
            max_straight,
            max_time,
            has_tt,
            pot_ok,
            looseness,
            available_threads,
            control,
        });
        // `N × 1` reverse uses `SharedForwardQuery::many_to_one` (1 shared backward climb).
        if n_dests == 1 && picked == MatrixEngine::TurnTableRphast {
            picked = MatrixEngine::TurnTableShared;
        }
        return picked;
    }

    let dense_local = (max_straight < 1_500.0 && n_major >= 8) || (n_nodes > 2_000_000 && max_straight < 2_500.0 && n_major >= 32);
    if dense_local {
        return MatrixEngine::Tree;
    }
    if has_tt {
        // Gate Turn-Table RPHAST on `n_origs <= n_dests` (so `N >> M >= 2` like `200 × 2`
        // uses `M` lazy `SharedForwardQuery::many_to_one` climbs instead of `N` full
        // RPHAST sweeps) and `should_use_tt_rphast_rect` (amortizing target selection
        // across origins while guarding continental local roots and tight budgets).
        if should_use_tt_rphast_rect(n_nodes, n_origs, n_dests, max_straight, control) {
            return MatrixEngine::TurnTableRphast;
        }
        return MatrixEngine::TurnTableShared;
    }
    if pot_ok {
        // `rect_via_tree` also parallelizes across `n_minor` slices, so scale
        // `PotentialAstar` by its relative thread advantage over `Tree`.
        let threads = available_threads.max(1);
        let tree_threads = n_minor.min(threads);
        let rel_threads = (threads / tree_threads).max(1);
        if should_use_potential_astar(p, n_major, max_straight, max_time, rel_threads, looseness) {
            return MatrixEngine::PotentialAstar;
        }
    }
    MatrixEngine::Tree
}

struct RectGrid<'a> {
    map: &'a Map,
    m: Arc<Metric<'static>>,
    p: Params,
    unique_origs: Vec<Snap>,
    unique_dests: Vec<Snap>,
    straights: Vec<f64>,
    /// `true` when the pair is either unassigned to this map or beyond straight-line reach.
    far: Vec<bool>,
    active_origs: Vec<usize>,
    active_dests: Vec<usize>,
    max_straight: f64,
    orig_car_ends: Option<Vec<sidewinder_core::car::Ends>>,
    dest_car_ends: Option<Vec<sidewinder_core::car::Ends>>,
    orig_rider: Vec<Option<sidewinder_core::rider_ends::View>>,
    dest_rider: Vec<Option<sidewinder_core::rider_ends::View>>,
    max_time: f64,
    leg_cap: usize,
    per_pair_turns: bool,
}

impl RectGrid<'_> {
    #[inline]
    fn n_d(&self) -> usize {
        self.unique_dests.len()
    }

    #[inline]
    fn idx(&self, uo: usize, ud: usize) -> usize {
        uo * self.n_d() + ud
    }

    #[inline]
    fn is_private_orig(&self, uo: usize) -> bool {
        if self.p.is_car() {
            self.orig_car_ends.as_ref().is_some_and(|v| !v[uo].is_empty())
        } else {
            self.orig_rider[uo].is_some()
        }
    }

    #[inline]
    fn is_private_dest(&self, ud: usize) -> bool {
        if self.p.is_car() {
            self.dest_car_ends.as_ref().is_some_and(|v| !v[ud].is_empty())
        } else {
            self.dest_rider[ud].is_some()
        }
    }

    fn has_public_pair(&self) -> bool {
        for &uo in &self.active_origs {
            if self.is_private_orig(uo) {
                continue;
            }
            for &ud in &self.active_dests {
                if !self.is_private_dest(ud) && !self.far[self.idx(uo, ud)] {
                    return true;
                }
            }
        }
        false
    }
}

fn snap_subset_and_dedup(map: &Map, opened: &Metric<'static>, pts: &[[f64; 2]], indices: &[usize], sided: bool) -> (Vec<Snap>, HashMap<usize, usize>) {
    let g = map.g;
    let mut unique: Vec<Snap> = Vec::new();
    let mut to_unique: HashMap<usize, usize> = HashMap::with_capacity(indices.len());
    let mut dedup: HashMap<(u32, u64, Option<[u64; 2]>), usize> = HashMap::new();
    for &orig_i in indices {
        let pt = pts[orig_i];
        if !map.holds(pt) {
            continue;
        }
        let Some(s) = map.snapper.snap(g, opened, pt, STOP_SNAP_M) else {
            continue;
        };
        let key = snap_key(&s, sided);
        let uid = match dedup.get(&key) {
            Some(&u) => u,
            None => {
                let u = unique.len();
                dedup.insert(key, u);
                unique.push(s);
                u
            }
        };
        to_unique.insert(orig_i, uid);
    }
    (unique, to_unique)
}

/// Picks the eligible loaded map covering both `orig` and `dest`, preferring
/// the map that owns `orig`, then the map that owns `dest`, then any map holding both.
fn pick_pair_map(maps: &[Map], eligible: &[usize], orig: [f64; 2], dest: [f64; 2]) -> Option<usize> {
    eligible
        .iter()
        .copied()
        .find(|&mi| {
            let m = &maps[mi];
            m.owns(orig) && m.holds(orig) && m.holds(dest)
        })
        .or_else(|| {
            eligible.iter().copied().find(|&mi| {
                let m = &maps[mi];
                m.owns(dest) && m.holds(orig) && m.holds(dest)
            })
        })
        .or_else(|| {
            eligible.iter().copied().find(|&mi| {
                let m = &maps[mi];
                m.holds(orig) && m.holds(dest)
            })
        })
}

/// Whether a slow (`t > max_time`) matrix cell computed by a provably exact
/// non-Tree public backend can safely skip `search_capped_controlled` during
/// Safer detour-cap reconciliation without altering the cell's output.
///
/// In `plan::capped_inner`, if the uncapped route's assembled distance is at
/// most `plan::detour_limit(p, straight)`, the capped search returns that
/// exact uncapped route immediately without searching Direct or any retry rung.
/// When the uncapped route's duration is also strictly above `max_time` (past
/// `measure` vs `assemble` floating-point rounding tolerance), the matrix
/// filters the cell to `null` identically whether or not the redundant search
/// runs.
///
/// Callers MUST still include the pair in `slice_need.len()` and `*total_capped`
/// before checking `REACH_CAP_CHECKS` and `RECT_CAP_CHECKS_MAX` so slice
/// admission stays bit-identical to `Tree`.
#[inline]
fn can_skip_redundant_capped_search(p: &Params, cell: MatrixRow, straight: f64, max_time: f64) -> bool {
    let Some((_, d, t)) = cell else {
        return false;
    };
    if !(d.is_finite() && t.is_finite() && straight.is_finite() && max_time.is_finite()) {
        return false;
    }
    let lim = sidewinder_core::plan::detour_limit(p, straight);
    t > max_time * (1.0 + 1e-4) + 1.0 && d * (1.0 + 1e-4) + 1.0 <= lim
}

/// Whether any active pair in a non-Tree batch sits on the floating-point
/// boundary of `max_time_tree` or `detour_limit` where `Tree` (`f32`) and
/// `measure` (`f64`) could disagree on `reach_needs_capped_search`, slice
/// admission (`REACH_CAP_CHECKS`), or cumulative budget (`RECT_CAP_CHECKS_MAX`).
fn rect_needs_tree_tiebreak(grid: &RectGrid<'_>, cells: &[MatrixRow], max_time_tree: f64, existing_total_capped: usize, has_more_maps: bool) -> bool {
    if grid.p.detour_cap <= 0.0 {
        return false;
    }
    let row_wise = grid.active_origs.len() <= grid.active_dests.len();
    let slice_bounds = |pairs: &[(usize, usize)]| -> (usize, usize) {
        let mut cur_yes = 0usize;
        let mut yes_to_no = 0usize;
        let mut no_to_yes = 0usize;
        for &(uo, ud) in pairs {
            let idx = grid.idx(uo, ud);
            if grid.far[idx] {
                continue;
            }
            let straight = grid.straights[idx];
            let Some((_, d, t)) = cells[idx] else {
                if reach_needs_capped_search(&grid.p, None, straight, grid.max_time) {
                    cur_yes += 1;
                }
                continue;
            };
            // Exact same-snap zero-distance/zero-time pairs produce `(0.0, 0.0)`
            // in every backend (`0.0 <= max_time_tree` and `0.0 <= detour_limit(0.0)`),
            // so `reach_needs_capped_search` is provably `false` and cannot flip.
            let orig = &grid.unique_origs[uo];
            let dst = &grid.unique_dests[ud];
            if orig.edge == dst.edge && orig.frac == dst.frac && d == 0.0 && t == 0.0 {
                continue;
            }
            let cur_in_time = t <= max_time_tree;
            let cur = reach_needs_capped_search(&grid.p, cur_in_time.then_some(d), straight, grid.max_time);
            if cur {
                cur_yes += 1;
            }
            let near_time = (t - max_time_tree).abs() <= max_time_tree * 1e-4 + 1e-2;
            let flippable = if !near_time && !cur_in_time {
                // Definitely over `max_time_tree` in every backend: `in_time_dist`
                // is normalized to `None`, so `reach_needs_capped_search` depends
                // only on `straight <= top_speed * max_time` and ignores `d`.
                false
            } else {
                let lim = sidewinder_core::plan::detour_limit(&grid.p, straight);
                let near_detour = (d - lim).abs() <= lim * 1e-3 + 1.0;
                if !near_time {
                    near_detour
                } else {
                    let needs_out = reach_needs_capped_search(&grid.p, None, straight, grid.max_time);
                    let can_be_true = needs_out || d > lim || near_detour;
                    let can_be_false = !needs_out || d <= lim || near_detour;
                    can_be_true && can_be_false
                }
            };
            if flippable {
                if cur {
                    yes_to_no += 1;
                } else {
                    no_to_yes += 1;
                }
            }
        }
        (cur_yes - yes_to_no, cur_yes + no_to_yes)
    };
    let mut any_admitted_flippable = false;
    let mut total_possible_max = existing_total_capped;
    let mut inspect = |pairs: &[(usize, usize)]| -> bool {
        let (min_yes, max_yes) = slice_bounds(pairs);
        if min_yes <= REACH_CAP_CHECKS && max_yes > REACH_CAP_CHECKS {
            return true;
        }
        if max_yes <= REACH_CAP_CHECKS {
            if min_yes < max_yes {
                any_admitted_flippable = true;
            }
            total_possible_max = total_possible_max.saturating_add(max_yes);
        }
        false
    };
    if row_wise {
        for &uo in &grid.active_origs {
            let pairs: Vec<_> = grid.active_dests.iter().map(|&ud| (uo, ud)).collect();
            if inspect(&pairs) {
                return true;
            }
        }
    } else {
        for &ud in &grid.active_dests {
            let pairs: Vec<_> = grid.active_origs.iter().map(|&uo| (uo, ud)).collect();
            if inspect(&pairs) {
                return true;
            }
        }
    }
    any_admitted_flippable && (has_more_maps || total_possible_max > RECT_CAP_CHECKS_MAX)
}

impl App {
    pub(super) fn matrix_rectangular_controlled_with_engine(
        &self,
        body: &MatrixBody,
        origins: &[Vec<f64>],
        destinations: &[Vec<f64>],
        control: &SearchControl,
        engine: MatrixEngine,
    ) -> Result<Value, Problem> {
        let started = Instant::now();
        if !(1..=MAX_MATRIX_SIDE).contains(&origins.len()) {
            return Err(Problem::bad(format!("A matrix works with 1 to {MAX_MATRIX_SIDE} origins at a time.")));
        }
        if !(1..=MAX_MATRIX_SIDE).contains(&destinations.len()) {
            return Err(Problem::bad(format!("A matrix works with 1 to {MAX_MATRIX_SIDE} destinations at a time.")));
        }
        if origins.len().saturating_mul(destinations.len()) > MAX_MATRIX_PAIRS {
            return Err(Problem::bad(format!(
                "A matrix works with up to {MAX_MATRIX_PAIRS} origin-destination pairs at a time."
            )));
        }
        if !(body.max_duration >= 0.0 && body.max_duration.is_finite()) {
            return Err(Problem::bad("maxDuration is a number of seconds, 0 or more."));
        }
        let orig_pts = origins.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
        let dest_pts = destinations.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
        let max_time = body.max_duration.min(MAX_TIME_S);
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }

        // Check coverage across all loaded maps, filtering to driving-capable maps for car mode.
        let any_map_holds = orig_pts.iter().chain(&dest_pts).any(|&pt| self.maps.iter().any(|m| m.holds(pt)));
        if !any_map_holds {
            return Err(off_map());
        }
        let eligible_maps: Vec<usize> = self
            .maps
            .iter()
            .enumerate()
            .filter(|(_, m)| !p.is_car() || !m.g.car_ways.is_empty())
            .map(|(i, _)| i)
            .collect();
        let any_eligible_holds = orig_pts
            .iter()
            .chain(&dest_pts)
            .any(|&pt| eligible_maps.iter().any(|&mi| self.maps[mi].holds(pt)));
        if !any_eligible_holds {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }

        let drive = p
            .is_car()
            .then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        let control = drive.as_ref().unwrap_or(control);

        // Assign each `(i, j)` pair to the eligible map covering both endpoints.
        let mut by_map: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
        for (i, &op) in orig_pts.iter().enumerate() {
            for (j, &dp) in dest_pts.iter().enumerate() {
                if let Some(mi) = pick_pair_map(&self.maps, &eligible_maps, op, dp) {
                    by_map.entry(mi).or_default().push((i, j));
                }
            }
        }

        let mut durations = vec![vec![Value::Null; destinations.len()]; origins.len()];
        let mut distances = vec![vec![Value::Null; destinations.len()]; origins.len()];
        let mut used_maps: Vec<&Map> = Vec::new();
        let mut resolved_avoids: Vec<crate::avoid::Resolved> = Vec::new();
        let mut total_settled = 0usize;
        let mut total_capped = 0usize;

        if by_map.is_empty() {
            // Points live on disjoint regions: no cross-region pair exists, return all-null.
            if let Some(reason) = control.stop(0) {
                return Err(stopped(reason));
            }
            for &pt in orig_pts.iter().chain(&dest_pts) {
                if let Some(&mi) = eligible_maps
                    .iter()
                    .find(|&&mi| self.maps[mi].owns(pt) && self.maps[mi].holds(pt))
                    .or_else(|| eligible_maps.iter().find(|&&mi| self.maps[mi].holds(pt)))
                {
                    let map = &self.maps[mi];
                    if !used_maps.iter().any(|m| std::ptr::eq(*m, map)) {
                        used_maps.push(map);
                        resolved_avoids.push(body.avoid.resolve_for_route_controlled(map, &p, control)?);
                    }
                }
            }
            let avoid_refs: Vec<_> = resolved_avoids.iter().map(|r| (r, None)).collect();
            let mut out = json!({
                "attribution": *sidewinder_core::credit::MAP,
                "durations": durations,
                "distances": distances,
                "meta": self.meta(started, Some(0), &used_maps),
            });
            body.avoid.respond(&mut out, &avoid_refs, false);
            return Ok(out);
        }

        let n_maps = by_map.len();
        for (map_pos, (mi, pairs)) in by_map.into_iter().enumerate() {
            let has_more_maps = map_pos + 1 < n_maps;
            let map = &self.maps[mi];
            used_maps.push(map);
            match body.customize_tt {
                crate::customizer::CustomizeAccess::Off => {}
                crate::customizer::CustomizeAccess::Internal => {
                    map.record_tt_auto_hit(&p, crate::customizer::Origin::Internal);
                }
                crate::customizer::CustomizeAccess::Public => {
                    map.record_tt_auto_hit(&p, crate::customizer::Origin::Public);
                }
            }
            let resolved = body.avoid.resolve_for_route_controlled(map, &p, control)?;
            let m = resolved.metric.clone();
            resolved_avoids.push(resolved);

            let mut map_orig_idx: Vec<usize> = pairs.iter().map(|&(i, _)| i).collect();
            map_orig_idx.sort_unstable();
            map_orig_idx.dedup();
            let mut map_dest_idx: Vec<usize> = pairs.iter().map(|&(_, j)| j).collect();
            map_dest_idx.sort_unstable();
            map_dest_idx.dedup();

            let opened = map.opened(&m);
            let snap_m = opened.as_ref().unwrap_or(&m);
            let sided = m.sided();
            let (unique_origs, orig_to_u) = snap_subset_and_dedup(map, snap_m, &orig_pts, &map_orig_idx, sided);
            let (unique_dests, dest_to_u) = snap_subset_and_dedup(map, snap_m, &dest_pts, &map_dest_idx, sided);
            if unique_origs.is_empty() || unique_dests.is_empty() {
                if let Some(reason) = control.stop(0) {
                    return Err(stopped(reason));
                }
                continue;
            }

            let n_o = unique_origs.len();
            let n_d = unique_dests.len();
            let mut assigned = vec![false; n_o * n_d];
            for &(i, j) in &pairs {
                if let (Some(&uo), Some(&ud)) = (orig_to_u.get(&i), dest_to_u.get(&j)) {
                    assigned[uo * n_d + ud] = true;
                }
            }

            let mut straights = vec![0.0f64; n_o * n_d];
            let mut far = vec![true; n_o * n_d];
            let mut orig_active = vec![false; n_o];
            let mut dest_active = vec![false; n_d];
            let mut active_pairs = 0usize;
            let mut max_straight = 0.0f64;
            for (uo, os) in unique_origs.iter().enumerate() {
                for (ud, ds) in unique_dests.iter().enumerate() {
                    let idx = uo * n_d + ud;
                    if !assigned[idx] {
                        continue;
                    }
                    let d = graph::haversine(os.point, ds.point);
                    straights[idx] = d;
                    if !out_of_reach(&p, d, max_time) {
                        far[idx] = false;
                        orig_active[uo] = true;
                        dest_active[ud] = true;
                        active_pairs += 1;
                        max_straight = max_straight.max(d);
                    }
                }
            }
            if active_pairs == 0 {
                if let Some(reason) = control.stop(0) {
                    return Err(stopped(reason));
                }
                continue;
            }

            let active_origs: Vec<usize> = (0..n_o).filter(|&i| orig_active[i]).collect();
            let active_dests: Vec<usize> = (0..n_d).filter(|&j| dest_active[j]).collect();
            let orig_car_ends = p
                .is_car()
                .then(|| unique_origs.iter().map(|s| sidewinder_core::car::Ends::from(&m, s.edge)).collect());
            let dest_car_ends = p
                .is_car()
                .then(|| unique_dests.iter().map(|s| sidewinder_core::car::Ends::to(&m, s.edge)).collect());
            let orig_rider: Vec<_> = unique_origs
                .iter()
                .map(|s| map.rider_ends.then(|| sidewinder_core::rider_ends::View::for_leg(&m, s.edge, s.edge)).flatten())
                .collect();
            let dest_rider: Vec<_> = unique_dests
                .iter()
                .map(|s| map.rider_ends.then(|| sidewinder_core::rider_ends::View::for_leg(&m, s.edge, s.edge)).flatten())
                .collect();
            let per_pair_turns = p.is_car() && p.car_turn_per_km > 0.0;
            let leg_cap = astar_matrix_leg_cap(max_time);

            let grid = RectGrid {
                map,
                m,
                p: p.clone(),
                unique_origs,
                unique_dests,
                straights,
                far,
                active_origs,
                active_dests,
                max_straight,
                orig_car_ends,
                dest_car_ends,
                orig_rider,
                dest_rider,
                max_time,
                leg_cap,
                per_pair_turns,
            };

            let mut map_control = control.clone();
            if map_control.max_settled < MAX_SETTLED {
                map_control.max_settled = map_control.max_settled.saturating_sub(total_settled);
            }
            let (cells, map_settled) = self.solve_rect_map(&grid, active_pairs, &map_control, engine, &mut total_capped, has_more_maps)?;
            total_settled += map_settled;

            for &(i, j) in &pairs {
                if let (Some(&uo), Some(&ud)) = (orig_to_u.get(&i), dest_to_u.get(&j)) {
                    let idx = grid.idx(uo, ud);
                    if !grid.far[idx]
                        && let Some((_, d, t)) = cells[idx].filter(|&(_, _, t)| t <= max_time)
                    {
                        durations[i][j] = json!(t.round());
                        distances[i][j] = json!(d.round());
                    }
                }
            }
        }

        control.request_result().map_err(stopped)?;

        let avoid_refs: Vec<_> = resolved_avoids.iter().map(|r| (r, None)).collect();
        let mut out = json!({
            "attribution": *sidewinder_core::credit::MAP,
            "durations": durations,
            "distances": distances,
            "meta": self.meta(started, Some(total_settled), &used_maps),
        });
        body.avoid.respond(&mut out, &avoid_refs, false);
        Ok(out)
    }

    fn solve_rect_map(
        &self,
        grid: &RectGrid<'_>,
        active_pairs: usize,
        control: &SearchControl,
        engine: MatrixEngine,
        total_capped: &mut usize,
        has_more_maps: bool,
    ) -> Result<(Vec<MatrixRow>, usize), Problem> {
        let map = grid.map;
        let max_time = grid.max_time;
        let tt_opt = turn_table::metric_eligible(&grid.m);
        let looseness = grid.m.potential.as_ref().map_or(f32::INFINITY, |e| e.looseness());
        let pot_ok = !grid.m.has_overlay() && grid.m.bounded_by_potential() && looseness <= POTENTIAL_LOOSENESS_MAX;
        let max_pair_helpers = if active_pairs >= 2 {
            let min_parallel_budget = active_pairs.min(4).saturating_mul(grid.leg_cap).max(4 * WORK_CHUNK * 4);
            if control.max_settled >= MAX_SETTLED && control.work.remaining() >= min_parallel_budget {
                (active_pairs - 1).min(MAX_MATRIX_HELPERS).min(self.admission.workers().saturating_sub(1))
            } else {
                0
            }
        } else {
            0
        };

        let (chosen, helpers) = if grid.per_pair_turns {
            let helpers = if max_pair_helpers > 0 {
                self.admission.try_helpers(max_pair_helpers)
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
                        let helpers = if max_pair_helpers > 0 {
                            self.admission.try_helpers(max_pair_helpers)
                        } else {
                            Vec::new()
                        };
                        (MatrixEngine::PotentialAstar, helpers)
                    } else {
                        (MatrixEngine::Tree, Vec::new())
                    }
                }
                MatrixEngine::Auto => {
                    let tt_auto = tt_opt.is_some() && grid.has_public_pair();
                    let mut ask = RectAutoAsk {
                        n_nodes: map.g.n_nodes(),
                        p: &grid.p,
                        n_origs: grid.active_origs.len(),
                        n_dests: grid.active_dests.len(),
                        max_straight: grid.max_straight,
                        max_time,
                        has_tt: tt_auto,
                        pot_ok,
                        looseness,
                        available_threads: 1 + max_pair_helpers,
                        control,
                    };
                    let optimistic = choose_rect_auto_engine(&ask);
                    if optimistic == MatrixEngine::PotentialAstar && max_pair_helpers > 0 {
                        let h = self.admission.try_helpers(max_pair_helpers);
                        ask.available_threads = 1 + h.len();
                        let picked = choose_rect_auto_engine(&ask);
                        if picked == MatrixEngine::PotentialAstar {
                            (picked, h)
                        } else {
                            drop(h);
                            (picked, Vec::new())
                        }
                    } else {
                        (optimistic, Vec::new())
                    }
                }
            }
        };

        let mut settled = 0usize;
        let mut used_tree = chosen == MatrixEngine::Tree;
        let mut tt_had_fallback = false;
        let mut cells = match chosen {
            MatrixEngine::Tree => {
                drop(helpers);
                self.rect_via_tree(grid, control, &mut settled)?
            }
            MatrixEngine::TurnTableShared => {
                drop(helpers);
                match self.rect_via_turn_table(grid, tt_opt.unwrap(), false, control, &mut settled)? {
                    Some((c, had_fb)) => {
                        tt_had_fallback = had_fb;
                        c
                    }
                    None => {
                        used_tree = true;
                        self.rect_via_tree(grid, control, &mut settled)?
                    }
                }
            }
            MatrixEngine::TurnTableRphast => {
                drop(helpers);
                match self.rect_via_turn_table(grid, tt_opt.unwrap(), true, control, &mut settled)? {
                    Some((c, had_fb)) => {
                        tt_had_fallback = had_fb;
                        c
                    }
                    None => {
                        used_tree = true;
                        self.rect_via_tree(grid, control, &mut settled)?
                    }
                }
            }
            MatrixEngine::PotentialAstar => match self.rect_via_potential_astar(grid, true, helpers, control, &mut settled)? {
                Some(c) => c,
                None => {
                    used_tree = true;
                    self.rect_via_tree(grid, control, &mut settled)?
                }
            },
            MatrixEngine::Auto => unreachable!(),
        };

        control.request_result().map_err(stopped)?;

        let max_time_tree = f64::from(max_time as f32).min(max_time);
        if !used_tree && rect_needs_tree_tiebreak(grid, &cells, max_time_tree, *total_capped, has_more_maps) {
            used_tree = true;
            cells = self.rect_via_tree(grid, control, &mut settled)?;
            control.request_result().map_err(stopped)?;
        }

        // Safer's distance-cap reconciliation: normalize slow routes (`t > max_time_tree`)
        // to `None` before `reach_needs_capped_search` so all backends see identical
        // `slice_need` sets, and evaluate each slice atomically against `RECT_CAP_CHECKS_MAX`
        // so no slice is ever half-capped. When a non-Tree exact backend already proved
        // the public uncapped route is strictly slower than `max_time` and safely within
        // `plan::detour_limit`, skip the redundant `search_capped_controlled` invocation
        // while keeping `slice_need.len()` and `*total_capped` accounting unchanged.
        if grid.p.detour_cap > 0.0 {
            let tt_pinned_exact = tt_opt.is_some_and(|tt| tt.parametric_spec().is_none_or(|spec| spec.is_pinned_exact(grid.p.distance_influence)));
            let fallback_exact = (grid.m.potential.is_some() && grid.m.bounded_by_potential())
                || grid.p.long_leg_weight <= 1.0
                || grid.max_straight < f64::from(grid.p.long_leg_m);
            let exact_cap_skip = !used_tree
                && !grid.p.is_car()
                && !grid.p.alleycat
                && !grid.m.has_overlay()
                && control.max_settled >= MAX_SETTLED
                && match chosen {
                    MatrixEngine::TurnTableShared | MatrixEngine::TurnTableRphast => tt_pinned_exact && (!tt_had_fallback || fallback_exact),
                    MatrixEngine::PotentialAstar => pot_ok && (tt_opt.is_none() || tt_pinned_exact),
                    MatrixEngine::Tree | MatrixEngine::Auto => false,
                };
            let reconcile_pair = |uo: usize, ud: usize, cells: &mut [MatrixRow], settled: &mut usize, total_capped: &mut usize| -> Result<(), Problem> {
                let idx = grid.idx(uo, ud);
                if exact_cap_skip
                    && !grid.is_private_orig(uo)
                    && !grid.is_private_dest(ud)
                    && can_skip_redundant_capped_search(&grid.p, cells[idx], grid.straights[idx], max_time)
                {
                    *total_capped += 1;
                    return Ok(());
                }
                let leg_m = map.leg_metric(&grid.m, &grid.unique_origs[uo], &grid.unique_dests[ud]);
                match map.search_capped_controlled(&leg_m, &grid.unique_origs[uo], &grid.unique_dests[ud], control) {
                    Ok((r, _)) => {
                        *settled += r.settled;
                        cells[idx] = Some((r.weight, r.distance, r.time));
                    }
                    Err(e) if e.code == "no_route" => {
                        cells[idx] = None;
                    }
                    Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                    Err(e) if e.code == "search_exhausted" => {}
                    Err(e) => return Err(e),
                }
                *total_capped += 1;
                Ok(())
            };
            let row_wise = grid.active_origs.len() <= grid.active_dests.len();
            if row_wise {
                for &uo in &grid.active_origs {
                    let mut slice_need: Vec<usize> = Vec::new();
                    for &ud in &grid.active_dests {
                        let idx = grid.idx(uo, ud);
                        let in_time_dist = cells[idx].filter(|&(_, _, t)| t <= max_time_tree).map(|(_, d, _)| d);
                        if !grid.far[idx] && reach_needs_capped_search(&grid.p, in_time_dist, grid.straights[idx], max_time) {
                            slice_need.push(ud);
                        }
                    }
                    if slice_need.is_empty() || slice_need.len() > REACH_CAP_CHECKS || *total_capped + slice_need.len() > RECT_CAP_CHECKS_MAX {
                        continue;
                    }
                    for ud in slice_need {
                        reconcile_pair(uo, ud, &mut cells, &mut settled, total_capped)?;
                    }
                }
            } else {
                for &ud in &grid.active_dests {
                    let mut slice_need: Vec<usize> = Vec::new();
                    for &uo in &grid.active_origs {
                        let idx = grid.idx(uo, ud);
                        let in_time_dist = cells[idx].filter(|&(_, _, t)| t <= max_time_tree).map(|(_, d, _)| d);
                        if !grid.far[idx] && reach_needs_capped_search(&grid.p, in_time_dist, grid.straights[idx], max_time) {
                            slice_need.push(uo);
                        }
                    }
                    if slice_need.is_empty() || slice_need.len() > REACH_CAP_CHECKS || *total_capped + slice_need.len() > RECT_CAP_CHECKS_MAX {
                        continue;
                    }
                    for uo in slice_need {
                        reconcile_pair(uo, ud, &mut cells, &mut settled, total_capped)?;
                    }
                }
            }
        }

        Ok((cells, settled))
    }

    fn resolve_single_pair(&self, grid: &RectGrid<'_>, uo: usize, ud: usize, control: &SearchControl, settled: &mut usize) -> Result<MatrixRow, Problem> {
        let map = grid.map;
        let orig = &grid.unique_origs[uo];
        let dest = &grid.unique_dests[ud];
        if grid.p.is_car() {
            match map.search_measured(&grid.m, orig, dest, control, false) {
                Ok((found, s_work)) => {
                    *settled += s_work;
                    Ok(found)
                }
                Err(reason) => Err(stopped(reason)),
            }
        } else {
            let leg_m = map.leg_metric(&grid.m, orig, dest);
            match map.search(&leg_m, orig, dest, control) {
                Ok(r) => {
                    *settled += r.settled;
                    Ok(Some((r.weight, r.distance, r.time)))
                }
                Err(_) if control.work.exhausted() => Err(stopped(SearchStopped::Exhausted)),
                Err(e) if e.code == "no_route" => Ok(None),
                Err(e) => Err(e),
            }
        }
    }

    /// Runs `Tree` reach searches along the smaller axis: forward from each
    /// active origin when `active_origs.len() <= active_dests.len()`, or
    /// backward into each active destination when `active_origs.len() > active_dests.len()`.
    fn rect_via_tree(&self, grid: &RectGrid<'_>, control: &SearchControl, settled: &mut usize) -> Result<Vec<MatrixRow>, Problem> {
        let n_o = grid.unique_origs.len();
        let n_d = grid.unique_dests.len();
        let forward = grid.active_origs.len() <= grid.active_dests.len();
        let slices: &[usize] = if forward { &grid.active_origs } else { &grid.active_dests };
        let n_slices = slices.len();

        let helpers = if n_slices >= 2 && control.max_settled >= MAX_SETTLED && control.work.remaining() >= 4 * WORK_CHUNK * 4 && self.admission.workers() > 1 {
            let want = (n_slices - 1).min(MAX_MATRIX_HELPERS).min(self.admission.workers().saturating_sub(1));
            self.admission.try_helpers(want)
        } else {
            Vec::new()
        };

        let run_slice = |slice_id: usize, tree: &mut Tree, slice_control: &SearchControl| -> Result<(Vec<(usize, MatrixRow)>, usize), Problem> {
            let map = grid.map;
            let g = map.g;
            let mut local_settled = 0usize;
            let mut out_cells = Vec::new();
            if forward {
                let uo = slice_id;
                let src = &grid.unique_origs[uo];
                let tree_m = map.leg_metric(&grid.m, src, src);
                let src_car_ends = grid.orig_car_ends.as_ref().map(|v| &v[uo]);
                let mut near_uds = Vec::new();
                let mut near_snaps = Vec::new();
                let mut own_uds = Vec::new();
                for &ud in &grid.active_dests {
                    if grid.far[grid.idx(uo, ud)] {
                        continue;
                    }
                    let dst = &grid.unique_dests[ud];
                    let is_own = if grid.p.is_car() {
                        let ends = src_car_ends.unwrap();
                        sidewinder_core::car::area_of(g, dst.edge).is_some_and(|a| !ends.contains(a))
                    } else {
                        map.rider_ends && sidewinder_core::rider_ends::View::for_leg(&grid.m, src.edge, dst.edge) != grid.orig_rider[uo]
                    };
                    if is_own {
                        own_uds.push(ud);
                    } else {
                        near_uds.push(ud);
                        near_snaps.push(*dst);
                    }
                }
                for ud in own_uds {
                    let row = self.resolve_single_pair(grid, uo, ud, slice_control, &mut local_settled)?;
                    out_cells.push((grid.idx(uo, ud), row));
                }
                if !near_snaps.is_empty() {
                    tree.control = slice_control.clone();
                    if let Some(ends) = src_car_ends {
                        tree.set_car_ends(ends.clone());
                    }
                    tree.forward_time_reach(g, &tree_m, src, grid.max_time as f32, &near_snaps, &[]);
                    if let Err(reason) = tree.result() {
                        return Err(stopped(reason));
                    }
                    local_settled += tree.settled;
                    for (&ud, dst) in near_uds.iter().zip(&near_snaps) {
                        let mut cell = tree.to_point(g, &tree_m, dst).map(|(c, d, t)| (c, f64::from(d), f64::from(t)));
                        if grid.p.is_car()
                            && !g.car_ends.is_empty()
                            && let Some(src_ends) = src_car_ends
                            && (cell.is_none() || !src_ends.is_empty())
                            && sidewinder_core::car::Ends::of(&tree_m, src.edge, dst.edge) != *src_ends
                        {
                            match map.search_measured(&tree_m, src, dst, slice_control, false) {
                                Ok((found, s_work)) => {
                                    local_settled += s_work;
                                    cell = found;
                                }
                                Err(reason) => return Err(stopped(reason)),
                            }
                        }
                        out_cells.push((grid.idx(uo, ud), cell));
                    }
                }
            } else {
                let ud = slice_id;
                let dst = &grid.unique_dests[ud];
                let tree_m = map.leg_metric(&grid.m, dst, dst);
                let dst_car_ends = grid.dest_car_ends.as_ref().map(|v| &v[ud]);
                let mut near_uos = Vec::new();
                let mut near_snaps = Vec::new();
                let mut own_uos = Vec::new();
                for &uo in &grid.active_origs {
                    if grid.far[grid.idx(uo, ud)] {
                        continue;
                    }
                    let src = &grid.unique_origs[uo];
                    let is_own = if grid.p.is_car() {
                        let ends = dst_car_ends.unwrap();
                        sidewinder_core::car::area_of(g, src.edge).is_some_and(|a| !ends.contains(a))
                    } else {
                        map.rider_ends && sidewinder_core::rider_ends::View::for_leg(&grid.m, src.edge, dst.edge) != grid.dest_rider[ud]
                    };
                    if is_own {
                        own_uos.push(uo);
                    } else {
                        near_uos.push(uo);
                        near_snaps.push(*src);
                    }
                }
                for uo in own_uos {
                    let row = self.resolve_single_pair(grid, uo, ud, slice_control, &mut local_settled)?;
                    out_cells.push((grid.idx(uo, ud), row));
                }
                if !near_snaps.is_empty() {
                    tree.control = slice_control.clone();
                    if let Some(ends) = dst_car_ends {
                        tree.set_car_ends(ends.clone());
                    }
                    tree.backward_time_reach(g, &tree_m, dst, grid.max_time as f32, &near_snaps, &[]);
                    if let Err(reason) = tree.result() {
                        return Err(stopped(reason));
                    }
                    local_settled += tree.settled;
                    for (&uo, src) in near_uos.iter().zip(&near_snaps) {
                        let mut cell = tree.from_point(g, &tree_m, src).map(|(c, d, t)| (c, f64::from(d), f64::from(t)));
                        if grid.p.is_car()
                            && !g.car_ends.is_empty()
                            && let Some(dst_ends) = dst_car_ends
                            && (cell.is_none() || !dst_ends.is_empty())
                            && sidewinder_core::car::Ends::of(&tree_m, src.edge, dst.edge) != *dst_ends
                        {
                            match map.search_measured(&tree_m, src, dst, slice_control, false) {
                                Ok((found, s_work)) => {
                                    local_settled += s_work;
                                    cell = found;
                                }
                                Err(reason) => return Err(stopped(reason)),
                            }
                        }
                        out_cells.push((grid.idx(uo, ud), cell));
                    }
                }
            }
            Ok((out_cells, local_settled))
        };

        let mut cells: Vec<MatrixRow> = vec![None; n_o * n_d];
        if helpers.is_empty() {
            let (mut tree, aux) = grid
                .map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(grid.map.g), Tree::new(grid.map.g)));
            let mut batch_settled = 0usize;
            let res: Result<(), Problem> = (|| {
                for &slice_id in slices {
                    let mut slice_ctrl = control.clone();
                    if slice_ctrl.max_settled < MAX_SETTLED {
                        slice_ctrl.max_settled = slice_ctrl.max_settled.saturating_sub(batch_settled);
                    }
                    let (entries, s) = run_slice(slice_id, &mut tree, &slice_ctrl)?;
                    batch_settled += s;
                    for (idx, val) in entries {
                        cells[idx] = val;
                    }
                }
                Ok(())
            })();
            grid.map.return_trees(tree, aux);
            res?;
            *settled += batch_settled;
            return Ok(cells);
        }

        let next = AtomicUsize::new(0);
        let batch_cancel = Arc::new(AtomicBool::new(false));
        let worker_control = control.with_abort(batch_cancel.clone());
        let results_out: Mutex<Vec<(usize, MatrixRow)>> = Mutex::new(Vec::new());
        let run_worker = || -> Result<usize, Problem> {
            let (mut tree, aux) = grid
                .map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(grid.map.g), Tree::new(grid.map.g)));
            let mut local_settled = 0usize;
            let mut local_entries = Vec::new();
            let res: Result<(), Problem> = (|| {
                loop {
                    if batch_cancel.load(Ordering::Relaxed) || control.is_cancelled() {
                        return Ok(());
                    }
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= n_slices {
                        return Ok(());
                    }
                    match run_slice(slices[k], &mut tree, &worker_control) {
                        Ok((entries, s)) => {
                            local_settled += s;
                            local_entries.extend(entries);
                        }
                        Err(e) => {
                            if e.code == "cancelled" && !control.is_cancelled() {
                                return Ok(());
                            }
                            batch_cancel.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                    }
                }
            })();
            grid.map.return_trees(tree, aux);
            if res.is_ok() && !local_entries.is_empty() {
                results_out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(local_entries);
            }
            res.map(|()| local_settled)
        };

        let mut worker_results: Vec<Result<usize, Problem>> = Vec::with_capacity(1 + helpers.len());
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
        let mut first_err: Option<Problem> = None;
        for r in worker_results {
            match r {
                Ok(s) => batch_settled += s,
                Err(e) => {
                    if first_err.is_none() || e.code == "cancelled" {
                        first_err = Some(e);
                    }
                }
            }
        }
        if control.is_cancelled() {
            return Err(stopped(SearchStopped::Cancelled));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        *settled += batch_settled;
        for (idx, val) in results_out.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
            cells[idx] = val;
        }
        Ok(cells)
    }

    /// Runs Turn-Table CCH (`TurnTableRphastQuery` or `SharedForwardQuery` in
    /// `one_to_many` / `many_to_one` direction) on all public pairs first, then
    /// resolves private-end pairs only after the public phase succeeds (avoiding
    /// wasted/double-charged private searches if TT falls back to `Tree`).
    fn rect_via_turn_table(
        &self,
        grid: &RectGrid<'_>,
        tt: &TurnTable,
        use_rphast: bool,
        control: &SearchControl,
        settled: &mut usize,
    ) -> Result<Option<(Vec<MatrixRow>, bool)>, Problem> {
        let map = grid.map;
        let g = map.g;
        let n_o = grid.unique_origs.len();
        let n_d = grid.unique_dests.len();
        let mode = crate::mode_of(&grid.p);
        let mut cells: Vec<MatrixRow> = vec![None; n_o * n_d];

        let pub_origs: Vec<usize> = grid.active_origs.iter().copied().filter(|&uo| !grid.is_private_orig(uo)).collect();
        let pub_dests: Vec<usize> = grid.active_dests.iter().copied().filter(|&ud| !grid.is_private_dest(ud)).collect();

        let mut fallbacks: Vec<(usize, usize)> = Vec::new();
        let mut had_fallback = false;
        let mut tt_settled = 0usize;

        if !pub_origs.is_empty() && !pub_dests.is_empty() {
            if use_rphast && pub_dests.len() >= 2 {
                let pub_dest_snaps: Vec<Snap> = pub_dests.iter().map(|&ud| grid.unique_dests[ud]).collect();
                let sel = match TurnTableTargetSelection::new(tt, g, &grid.m, &pub_dest_snaps, control) {
                    Ok(sel) => sel,
                    Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                    Err(SearchStopped::Exhausted) => {
                        if control.work.exhausted() {
                            return Err(stopped(SearchStopped::Exhausted));
                        }
                        return Ok(None);
                    }
                };
                let sel_work = sel.setup_work();
                tt_settled += sel_work;

                let helpers = if pub_origs.len() >= 4
                    && control.max_settled >= MAX_SETTLED
                    && control.work.remaining() >= 4 * WORK_CHUNK * 4
                    && self.admission.workers() > 1
                {
                    let want = (pub_origs.len() - 1).min(MAX_MATRIX_HELPERS).min(self.admission.workers().saturating_sub(1));
                    self.admission.try_helpers(want)
                } else {
                    Vec::new()
                };

                if helpers.is_empty() {
                    let (shared, mut rphast) = map
                        .tt_matrices
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop()
                        .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));
                    let mut row_cells = vec![MatrixCell::Unreachable; pub_dests.len()];
                    let mut hit_exhaust = false;
                    let res: Result<(), SearchStopped> = (|| {
                        for &uo in &pub_origs {
                            let mut q_control = control.clone();
                            if q_control.max_settled < MAX_SETTLED {
                                q_control.max_settled = q_control.max_settled.saturating_sub(tt_settled);
                            }
                            match rphast.one_to_many(tt, g, &grid.m, &sel, &grid.unique_origs[uo], &q_control, &mut row_cells) {
                                Ok(s) => {
                                    tt_settled += s;
                                    for (&ud, &cell) in pub_dests.iter().zip(&row_cells) {
                                        let idx = grid.idx(uo, ud);
                                        if grid.far[idx] {
                                            continue;
                                        }
                                        match cell {
                                            MatrixCell::Reached { cost, distance, duration } => {
                                                map.telemetry
                                                    .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                                cells[idx] = Some((cost, distance, duration));
                                            }
                                            MatrixCell::Unreachable => {
                                                map.telemetry
                                                    .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                            }
                                            MatrixCell::Fallback(reason) => {
                                                map.telemetry.record_matrix_turn_table(mode, reason);
                                                fallbacks.push((uo, ud));
                                            }
                                        }
                                    }
                                }
                                Err(SearchStopped::Cancelled) => return Err(SearchStopped::Cancelled),
                                Err(SearchStopped::Exhausted) => {
                                    if control.work.exhausted() {
                                        return Err(SearchStopped::Exhausted);
                                    }
                                    hit_exhaust = true;
                                    return Ok(());
                                }
                            }
                        }
                        Ok(())
                    })();
                    map.return_tt_matrix(shared, rphast);
                    res.map_err(stopped)?;
                    *settled += tt_settled;
                    if hit_exhaust {
                        return Ok(None);
                    }
                } else {
                    let next = AtomicUsize::new(0);
                    let batch_cancel = Arc::new(AtomicBool::new(false));
                    let need_tree = AtomicBool::new(false);
                    let worker_control = control.with_abort(batch_cancel.clone());
                    let out_cells_mu: Mutex<Vec<(usize, MatrixRow)>> = Mutex::new(Vec::new());
                    let out_fb_mu: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

                    let run_worker = || -> Result<usize, SearchStopped> {
                        let (shared, mut rphast) = map
                            .tt_matrices
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .pop()
                            .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));
                        let mut row_cells = vec![MatrixCell::Unreachable; pub_dests.len()];
                        let mut local_settled = 0usize;
                        let mut local_cells = Vec::new();
                        let mut local_fb = Vec::new();
                        let res: Result<(), SearchStopped> = (|| {
                            loop {
                                if batch_cancel.load(Ordering::Relaxed) || control.is_cancelled() {
                                    return Ok(());
                                }
                                let k = next.fetch_add(1, Ordering::Relaxed);
                                if k >= pub_origs.len() {
                                    return Ok(());
                                }
                                let uo = pub_origs[k];
                                match rphast.one_to_many(tt, g, &grid.m, &sel, &grid.unique_origs[uo], &worker_control, &mut row_cells) {
                                    Ok(s) => {
                                        local_settled += s;
                                        for (&ud, &cell) in pub_dests.iter().zip(&row_cells) {
                                            let idx = grid.idx(uo, ud);
                                            if grid.far[idx] {
                                                continue;
                                            }
                                            match cell {
                                                MatrixCell::Reached { cost, distance, duration } => {
                                                    map.telemetry
                                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                                    local_cells.push((idx, Some((cost, distance, duration))));
                                                }
                                                MatrixCell::Unreachable => {
                                                    map.telemetry
                                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                                }
                                                MatrixCell::Fallback(reason) => {
                                                    map.telemetry.record_matrix_turn_table(mode, reason);
                                                    local_fb.push((uo, ud));
                                                }
                                            }
                                        }
                                    }
                                    Err(SearchStopped::Cancelled) if !control.is_cancelled() => return Ok(()),
                                    Err(SearchStopped::Cancelled) => {
                                        batch_cancel.store(true, Ordering::Relaxed);
                                        return Err(SearchStopped::Cancelled);
                                    }
                                    Err(SearchStopped::Exhausted) => {
                                        batch_cancel.store(true, Ordering::Relaxed);
                                        if control.work.exhausted() {
                                            return Err(SearchStopped::Exhausted);
                                        }
                                        need_tree.store(true, Ordering::Relaxed);
                                        return Ok(());
                                    }
                                }
                            }
                        })();
                        map.return_tt_matrix(shared, rphast);
                        if res.is_ok() {
                            if !local_cells.is_empty() {
                                out_cells_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(local_cells);
                            }
                            if !local_fb.is_empty() {
                                out_fb_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(local_fb);
                            }
                        }
                        res.map(|()| local_settled)
                    };

                    let mut worker_results = Vec::with_capacity(1 + helpers.len());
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

                    let mut first_err: Option<SearchStopped> = None;
                    for r in worker_results {
                        match r {
                            Ok(s) => tt_settled += s,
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
                    if let Some(err) = first_err {
                        return Err(stopped(err));
                    }
                    *settled += tt_settled;
                    if need_tree.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    for (idx, val) in out_cells_mu.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
                        cells[idx] = val;
                    }
                    fallbacks = out_fb_mu.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            } else {
                // Shared climb along the smaller axis: `one_to_many` when `P_o <= P_d`,
                // `many_to_one` when `P_o > P_d` (including `N × 1` and `200 × 2` reverse matrices).
                let forward = pub_origs.len() <= pub_dests.len();
                let slices: &[usize] = if forward { &pub_origs } else { &pub_dests };
                let helpers = if slices.len() >= 4
                    && control.max_settled >= MAX_SETTLED
                    && control.work.remaining() >= 4 * WORK_CHUNK * 4
                    && self.admission.workers() > 1
                {
                    let want = (slices.len() - 1).min(MAX_MATRIX_HELPERS).min(self.admission.workers().saturating_sub(1));
                    self.admission.try_helpers(want)
                } else {
                    Vec::new()
                };

                let run_shared_slice = |slice_id: usize,
                                        shared: &mut SharedForwardQuery,
                                        slice_control: &SearchControl,
                                        local_cells: &mut Vec<(usize, MatrixRow)>,
                                        local_fb: &mut Vec<(usize, usize)>|
                 -> Result<usize, SearchStopped> {
                    if forward {
                        let uo = slice_id;
                        let mut target_uds = Vec::new();
                        let mut target_snaps = Vec::new();
                        for &ud in &pub_dests {
                            if !grid.far[grid.idx(uo, ud)] {
                                target_uds.push(ud);
                                target_snaps.push(grid.unique_dests[ud]);
                            }
                        }
                        if target_snaps.is_empty() {
                            return Ok(0);
                        }
                        let mut slice_out = vec![MatrixCell::Unreachable; target_snaps.len()];
                        let s = shared.one_to_many(tt, g, &grid.m, &grid.unique_origs[uo], &target_snaps, slice_control, &mut slice_out)?;
                        for (&ud, &cell) in target_uds.iter().zip(&slice_out) {
                            let idx = grid.idx(uo, ud);
                            match cell {
                                MatrixCell::Reached { cost, distance, duration } => {
                                    map.telemetry
                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                    local_cells.push((idx, Some((cost, distance, duration))));
                                }
                                MatrixCell::Unreachable => {
                                    map.telemetry
                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                }
                                MatrixCell::Fallback(reason) => {
                                    map.telemetry.record_matrix_turn_table(mode, reason);
                                    local_fb.push((uo, ud));
                                }
                            }
                        }
                        Ok(s)
                    } else {
                        let ud = slice_id;
                        let mut src_uos = Vec::new();
                        let mut src_snaps = Vec::new();
                        for &uo in &pub_origs {
                            if !grid.far[grid.idx(uo, ud)] {
                                src_uos.push(uo);
                                src_snaps.push(grid.unique_origs[uo]);
                            }
                        }
                        if src_snaps.is_empty() {
                            return Ok(0);
                        }
                        let mut slice_out = vec![MatrixCell::Unreachable; src_snaps.len()];
                        let s = shared.many_to_one(tt, g, &grid.m, &src_snaps, &grid.unique_dests[ud], slice_control, &mut slice_out)?;
                        for (&uo, &cell) in src_uos.iter().zip(&slice_out) {
                            let idx = grid.idx(uo, ud);
                            match cell {
                                MatrixCell::Reached { cost, distance, duration } => {
                                    map.telemetry
                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                    local_cells.push((idx, Some((cost, distance, duration))));
                                }
                                MatrixCell::Unreachable => {
                                    map.telemetry
                                        .record_matrix_turn_table(mode, sidewinder_core::hierarchy::turn_table::Outcome::Used);
                                }
                                MatrixCell::Fallback(reason) => {
                                    map.telemetry.record_matrix_turn_table(mode, reason);
                                    local_fb.push((uo, ud));
                                }
                            }
                        }
                        Ok(s)
                    }
                };

                if helpers.is_empty() {
                    let (mut shared, rphast) = map
                        .tt_matrices
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop()
                        .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));
                    let mut local_cells = Vec::new();
                    let mut hit_exhaust = false;
                    let res: Result<(), SearchStopped> = shared.with_v3_batch(|shared| {
                        for &slice_id in slices {
                            let mut q_control = control.clone();
                            if q_control.max_settled < MAX_SETTLED {
                                q_control.max_settled = q_control.max_settled.saturating_sub(tt_settled);
                            }
                            match run_shared_slice(slice_id, shared, &q_control, &mut local_cells, &mut fallbacks) {
                                Ok(s) => tt_settled += s,
                                Err(SearchStopped::Cancelled) => return Err(SearchStopped::Cancelled),
                                Err(SearchStopped::Exhausted) => {
                                    if control.work.exhausted() {
                                        return Err(SearchStopped::Exhausted);
                                    }
                                    hit_exhaust = true;
                                    return Ok(());
                                }
                            }
                        }
                        Ok(())
                    });
                    map.return_tt_matrix(shared, rphast);
                    res.map_err(stopped)?;
                    *settled += tt_settled;
                    if hit_exhaust {
                        return Ok(None);
                    }
                    for (idx, val) in local_cells {
                        cells[idx] = val;
                    }
                } else {
                    let next = AtomicUsize::new(0);
                    let batch_cancel = Arc::new(AtomicBool::new(false));
                    let need_tree = AtomicBool::new(false);
                    let worker_control = control.with_abort(batch_cancel.clone());
                    let out_cells_mu: Mutex<Vec<(usize, MatrixRow)>> = Mutex::new(Vec::new());
                    let out_fb_mu: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

                    let run_worker = || -> Result<usize, SearchStopped> {
                        let (mut shared, rphast) = map
                            .tt_matrices
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .pop()
                            .unwrap_or_else(|| (SharedForwardQuery::default(), TurnTableRphastQuery::default()));
                        let mut local_settled = 0usize;
                        let mut local_cells = Vec::new();
                        let mut local_fb = Vec::new();
                        let res: Result<(), SearchStopped> = shared.with_v3_batch(|shared| {
                            loop {
                                if batch_cancel.load(Ordering::Relaxed) || control.is_cancelled() {
                                    return Ok(());
                                }
                                let k = next.fetch_add(1, Ordering::Relaxed);
                                if k >= slices.len() {
                                    return Ok(());
                                }
                                match run_shared_slice(slices[k], shared, &worker_control, &mut local_cells, &mut local_fb) {
                                    Ok(s) => local_settled += s,
                                    Err(SearchStopped::Cancelled) if !control.is_cancelled() => return Ok(()),
                                    Err(SearchStopped::Cancelled) => {
                                        batch_cancel.store(true, Ordering::Relaxed);
                                        return Err(SearchStopped::Cancelled);
                                    }
                                    Err(SearchStopped::Exhausted) => {
                                        batch_cancel.store(true, Ordering::Relaxed);
                                        if control.work.exhausted() {
                                            return Err(SearchStopped::Exhausted);
                                        }
                                        need_tree.store(true, Ordering::Relaxed);
                                        return Ok(());
                                    }
                                }
                            }
                        });
                        map.return_tt_matrix(shared, rphast);
                        if res.is_ok() {
                            if !local_cells.is_empty() {
                                out_cells_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(local_cells);
                            }
                            if !local_fb.is_empty() {
                                out_fb_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(local_fb);
                            }
                        }
                        res.map(|()| local_settled)
                    };

                    let mut worker_results = Vec::with_capacity(1 + helpers.len());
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

                    let mut first_err: Option<SearchStopped> = None;
                    for r in worker_results {
                        match r {
                            Ok(s) => tt_settled += s,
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
                    if let Some(err) = first_err {
                        return Err(stopped(err));
                    }
                    *settled += tt_settled;
                    if need_tree.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    for (idx, val) in out_cells_mu.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
                        cells[idx] = val;
                    }
                    fallbacks = out_fb_mu.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }

            // Resolve any `MatrixCell::Fallback` pairs (e.g. via-bans or defensive unpack checks).
            had_fallback = !fallbacks.is_empty();
            let mut fb_settled = tt_settled;
            for (uo, ud) in fallbacks {
                let mut leg_control = control.clone();
                if leg_control.max_settled < MAX_SETTLED {
                    leg_control.max_settled = leg_control.max_settled.saturating_sub(fb_settled);
                }
                leg_control.max_settled = leg_control.max_settled.min(grid.leg_cap);
                match map.search_measured(&grid.m, &grid.unique_origs[uo], &grid.unique_dests[ud], &leg_control, true) {
                    Ok((found, s)) => {
                        fb_settled += s;
                        *settled += s;
                        cells[grid.idx(uo, ud)] = found;
                    }
                    Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                    Err(SearchStopped::Exhausted) => {
                        if control.work.exhausted() {
                            return Err(stopped(SearchStopped::Exhausted));
                        }
                        return Ok(None);
                    }
                }
            }
        }

        // Public phase succeeded: now resolve any private-end pairs cleanly without
        // double-charging them if the public phase had fallen back to `rect_via_tree`.
        for &uo in &grid.active_origs {
            for &ud in &grid.active_dests {
                let idx = grid.idx(uo, ud);
                if grid.far[idx] {
                    continue;
                }
                if grid.is_private_orig(uo) || grid.is_private_dest(ud) {
                    let mut pair_control = control.clone();
                    if pair_control.max_settled < MAX_SETTLED {
                        pair_control.max_settled = pair_control.max_settled.saturating_sub(*settled);
                    }
                    let row = self.resolve_single_pair(grid, uo, ud, &pair_control, settled)?;
                    cells[idx] = row;
                }
            }
        }

        Ok(Some((cells, had_fallback)))
    }

    /// Runs per-pair `Search::route` across all reachable pairs (used for
    /// `PotentialAstar` and `car` `fewer-turns`). Returns `Ok(None)` when a
    /// non-`fewer-turns` leg hits `leg_cap` so the caller can fall back to `Tree`.
    fn rect_via_potential_astar(
        &self,
        grid: &RectGrid<'_>,
        bypass_tt: bool,
        helpers: Vec<OwnedSemaphorePermit>,
        control: &SearchControl,
        settled: &mut usize,
    ) -> Result<Option<Vec<MatrixRow>>, Problem> {
        let map = grid.map;
        let g = map.g;
        let n_o = grid.unique_origs.len();
        let n_d = grid.unique_dests.len();
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for &uo in &grid.active_origs {
            for &ud in &grid.active_dests {
                if !grid.far[grid.idx(uo, ud)] {
                    pairs.push((uo, ud));
                }
            }
        }
        let n_pairs = pairs.len();

        let single_leg_tree = |orig: &Snap, dst: &Snap, tree_control: &SearchControl| -> Result<(MatrixRow, usize), SearchStopped> {
            let leg_m = grid.m.for_drive_leg(graph::haversine(orig.point, dst.point));
            let (mut tree, aux) = map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
            tree.control = tree_control.clone();
            tree.set_car_ends(sidewinder_core::car::Ends::of(&leg_m, orig.edge, dst.edge));
            tree.forward_time_to(g, &leg_m, orig, grid.max_time as f32, std::slice::from_ref(dst));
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

        let mut cells: Vec<MatrixRow> = vec![None; n_o * n_d];
        if helpers.is_empty() {
            let mut search = map
                .searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| Search::new(g));
            search.disable_turn_tables = bypass_tt;
            let mut batch_settled = 0usize;
            let mut fallback = false;
            let res: Result<(), SearchStopped> = (|| {
                for &(uo, ud) in &pairs {
                    let orig = &grid.unique_origs[uo];
                    let dst = &grid.unique_dests[ud];
                    let leg_m = map.leg_metric(&grid.m, orig, dst);
                    let mut leg_control = control.clone();
                    if leg_control.max_settled < MAX_SETTLED {
                        leg_control.max_settled = leg_control.max_settled.saturating_sub(batch_settled);
                    }
                    let caller_cap = leg_control.max_settled;
                    leg_control.max_settled = caller_cap.min(grid.leg_cap);
                    search.control = leg_control;
                    let found = search.route(g, &leg_m, orig, dst);
                    batch_settled += search.settled;
                    if control.is_cancelled() || search.stopped == Some(SearchStopped::Cancelled) {
                        return Err(SearchStopped::Cancelled);
                    }
                    if found.is_none() && (search.gave_up || search.stopped == Some(SearchStopped::Exhausted) || control.work.exhausted()) {
                        if control.work.exhausted() {
                            return Err(SearchStopped::Exhausted);
                        }
                        if grid.per_pair_turns {
                            if caller_cap <= grid.leg_cap {
                                return Err(SearchStopped::Exhausted);
                            }
                            let mut tree_ctrl = control.clone();
                            if tree_ctrl.max_settled < MAX_SETTLED {
                                tree_ctrl.max_settled = tree_ctrl.max_settled.saturating_sub(batch_settled);
                            }
                            let (row, s) = single_leg_tree(orig, dst, &tree_ctrl)?;
                            batch_settled += s;
                            cells[grid.idx(uo, ud)] = row;
                            continue;
                        }
                        fallback = true;
                        return Ok(());
                    }
                    cells[grid.idx(uo, ud)] = found.map(|f| {
                        let (d, t) = sidewinder_core::route::measure(g, &leg_m, &f, orig, dst);
                        (f.weight, d, t)
                    });
                }
                Ok(())
            })();
            search.disable_turn_tables = false;
            map.return_search(search);
            res.map_err(stopped)?;
            *settled += batch_settled;
            if fallback {
                return Ok(None);
            }
            return Ok(Some(cells));
        }

        let next = AtomicUsize::new(0);
        let batch_cancel = Arc::new(AtomicBool::new(false));
        let need_tree_fallback = AtomicBool::new(false);
        let slots: Vec<Mutex<Option<MatrixRow>>> = (0..n_pairs).map(|_| Mutex::new(None)).collect();
        let worker_base_control = control.with_abort(batch_cancel.clone());
        let worker_control = {
            let mut c = worker_base_control.clone();
            c.max_settled = c.max_settled.min(grid.leg_cap);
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
                    if idx >= n_pairs {
                        return Ok(());
                    }
                    let (uo, ud) = pairs[idx];
                    let orig = &grid.unique_origs[uo];
                    let dst = &grid.unique_dests[ud];
                    let leg_m = map.leg_metric(&grid.m, orig, dst);
                    search.control = worker_control.clone();
                    let found = search.route(g, &leg_m, orig, dst);
                    local_settled += search.settled;
                    if control.is_cancelled() {
                        batch_cancel.store(true, Ordering::Relaxed);
                        return Err(SearchStopped::Cancelled);
                    }
                    if search.stopped == Some(SearchStopped::Cancelled) {
                        return Ok(());
                    }
                    let val = if found.is_none() && (search.gave_up || search.stopped == Some(SearchStopped::Exhausted) || control.work.exhausted()) {
                        if control.work.exhausted() {
                            batch_cancel.store(true, Ordering::Relaxed);
                            return Err(SearchStopped::Exhausted);
                        }
                        if grid.per_pair_turns {
                            if control.max_settled <= grid.leg_cap {
                                batch_cancel.store(true, Ordering::Relaxed);
                                return Err(SearchStopped::Exhausted);
                            }
                            match single_leg_tree(orig, dst, &worker_base_control) {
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
                            let (d, t) = sidewinder_core::route::measure(g, &leg_m, &f, orig, dst);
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
            return Ok(None);
        }
        for ((uo, ud), slot) in pairs.into_iter().zip(slots) {
            cells[grid.idx(uo, ud)] = slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).unwrap_or(None);
        }
        Ok(Some(cells))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_auto_dispatch_guards_asymmetric_continental_and_thread_scaling() {
        let direct = Params::builtin("direct", None).unwrap();
        let safer = Params::builtin("safer", None).unwrap();
        let req = SearchControl::request();

        // Asymmetric `200 × 2` (`N >> M >= 2`) must use `TurnTableShared` (`many_to_one` × 2),
        // NOT `TurnTableRphast` (which would run 200 forward climbs + sweeps).
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 500_000,
                p: &direct,
                n_origs: 200,
                n_dests: 2,
                max_straight: 8_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableShared
        );

        // `2 × 200` (`N <= M` with large `M`) uses `TurnTableRphast`.
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 500_000,
                p: &direct,
                n_origs: 2,
                n_dests: 200,
                max_straight: 8_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableRphast
        );

        // `200 × 1` reverse uses `TurnTableShared` (`many_to_one`).
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 500_000,
                p: &direct,
                n_origs: 200,
                n_dests: 1,
                max_straight: 8_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableShared
        );

        // Continental (`> 2M` nodes) local `4 × 10` (3 km) avoids RPHAST's top separator clique.
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 50_000_000,
                p: &safer,
                n_origs: 4,
                n_dests: 10,
                max_straight: 3_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableShared
        );

        // Continental regional `50 × 50` (15 km) uses `TurnTableRphast`.
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 50_000_000,
                p: &safer,
                n_origs: 50,
                n_dests: 50,
                max_straight: 15_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableRphast
        );

        // Without TT-CCH, `n_minor >= available_threads` gives `PotentialAstar` relative
        // thread scaling of `1` (since `Tree` parallelizes across slices too), so a 4 × 60
        // `safer` matrix picks `Tree` instead of 240 A* searches.
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 500_000,
                p: &safer,
                n_origs: 4,
                n_dests: 60,
                max_straight: 5_000.0,
                max_time: 1800.0,
                has_tt: false,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::Tree
        );

        // State-sized graph (2.07M nodes): `10 × 10` amortizes `G_T` selection across
        // origins and dispatches to `TurnTableRphast`, while continental (`> 20M`) local
        // `10 × 10` (3 km) and tight `max_settled` budgets stay on `TurnTableShared`.
        let tight = SearchControl {
            max_settled: 500,
            ..SearchControl::request()
        };
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 2_066_438,
                p: &safer,
                n_origs: 10,
                n_dests: 10,
                max_straight: 12_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableRphast
        );
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 50_000_000,
                p: &safer,
                n_origs: 10,
                n_dests: 10,
                max_straight: 3_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &req,
            }),
            MatrixEngine::TurnTableShared
        );
        assert_eq!(
            choose_rect_auto_engine(&RectAutoAsk {
                n_nodes: 2_066_438,
                p: &safer,
                n_origs: 10,
                n_dests: 10,
                max_straight: 12_000.0,
                max_time: 1800.0,
                has_tt: true,
                pot_ok: true,
                looseness: 1.0,
                available_threads: 4,
                control: &tight,
            }),
            MatrixEngine::TurnTableShared
        );
    }

    #[test]
    fn can_skip_redundant_capped_search_respects_detour_and_time_margins() {
        let safer = Params::builtin("safer", None).unwrap();
        // `straight = 4000m`, `detour_limit = 8000m`, `max_time = 900s`.
        assert!(can_skip_redundant_capped_search(&safer, Some((2500.0, 5000.0, 1200.0)), 4000.0, 900.0));
        // Near `detour_limit` (inside `1e-4 * d + 1.0` safety margin): must NOT skip.
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 7999.0, 1200.0)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 8000.0, 1200.0)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 8100.0, 1200.0)), 4000.0, 900.0));
        // Just safely below `detour_limit`: skips.
        assert!(can_skip_redundant_capped_search(&safer, Some((2500.0, 7990.0, 1200.0)), 4000.0, 900.0));
        // Near or under `max_time` (inside `max_time * 1e-4 + 1.0` margin): must NOT skip.
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 5000.0, 900.5)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 5000.0, 850.0)), 4000.0, 900.0));
        // Missing or non-finite values: must NOT skip.
        assert!(!can_skip_redundant_capped_search(&safer, None, 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, f64::NAN, 1200.0)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&safer, Some((2500.0, 5000.0, f64::INFINITY)), 4000.0, 900.0));

        // Absolute `detour_extra_m` cap tightens `detour_limit` to `min(2*4000, 4000+2000) = 6000m`.
        let tight_extra = Params {
            detour_extra_m: 2000.0,
            ..safer
        };
        assert!(can_skip_redundant_capped_search(&tight_extra, Some((2500.0, 5500.0, 1200.0)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&tight_extra, Some((2500.0, 5999.0, 1200.0)), 4000.0, 900.0));
        assert!(!can_skip_redundant_capped_search(&tight_extra, Some((2500.0, 6100.0, 1200.0)), 4000.0, 900.0));
    }

    #[test]
    fn rect_needs_tree_tiebreak_ignores_self_pairs_and_catches_real_crossings() {
        let g = Box::leak(Box::new(crate::support::shortcut_network(2000.0).build()));
        let map = Map::new(g);
        let p = Params::builtin("safer", None).unwrap();
        let m = map.metric(&p);
        let snap_for = |edge: u32, frac: f64| Snap {
            edge,
            frac,
            point: [0.0, 0.0],
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };
        let make_grid = |n_o: usize, n_d: usize, straights: Vec<f64>| RectGrid {
            map: &map,
            m: m.clone(),
            p: p.clone(),
            unique_origs: (0..n_o).map(|i| snap_for(0, i as f64 * 0.05)).collect(),
            unique_dests: (0..n_d).map(|j| snap_for(0, j as f64 * 0.05)).collect(),
            straights,
            far: vec![false; n_o * n_d],
            active_origs: (0..n_o).collect(),
            active_dests: (0..n_d).collect(),
            max_straight: 5000.0,
            orig_car_ends: None,
            dest_car_ends: None,
            orig_rider: vec![None; n_o],
            dest_rider: vec![None; n_d],
            max_time: 900.0,
            leg_cap: 100_000,
            per_pair_turns: false,
        };

        // 1. Diagonal self-pair `(0, 0)` with 7 slow over-time pairs (`slice_need == 7 <= 8`):
        // must NOT falsely flag the self-pair as `near_detour` and trigger `rect_via_tree`.
        let mut straights = vec![4000.0; 10];
        straights[0] = 0.0;
        let grid = make_grid(1, 10, straights);
        let mut cells: Vec<MatrixRow> = vec![Some((2500.0, 5000.0, 1200.0)); 10];
        cells[0] = Some((0.0, 0.0, 0.0)); // diagonal self-pair
        cells[8] = Some((1000.0, 3000.0, 600.0)); // in-time non-detour
        cells[9] = Some((1000.0, 3000.0, 600.0)); // in-time non-detour
        assert!(
            !rect_needs_tree_tiebreak(&grid, &cells, 900.0, 0, false),
            "diagonal self-pair + 7 slow pairs must not trigger Tree tiebreak"
        );

        // 2. Over-time pair sitting right on `detour_limit` (`d == 8000.0`, `t == 1200.0 > 900.0`):
        // `in_time_dist` is `None` in every backend, so `near_detour` is irrelevant.
        cells[1] = Some((2500.0, 8000.0, 1200.0));
        assert!(!rect_needs_tree_tiebreak(&grid, &cells, 900.0, 0, false));

        // 3. Isolated borderline in-time pair well below `REACH_CAP_CHECKS` and `RECT_CAP_CHECKS_MAX`:
        // does not cross either threshold on a single-map matrix, but DOES tiebreak when
        // `has_more_maps == true` so subsequent maps see the exact `total_capped` budget.
        let mut cells_iso = vec![Some((1000.0, 3000.0, 600.0)); 10];
        cells_iso[0] = Some((0.0, 0.0, 0.0));
        cells_iso[1] = Some((2000.0, 8000.0, 600.0)); // borderline `d == lim`, `min_yes=0, max_yes=1`
        assert!(!rect_needs_tree_tiebreak(&grid, &cells_iso, 900.0, 0, false));
        assert!(rect_needs_tree_tiebreak(&grid, &cells_iso, 900.0, 0, true));

        // 4. Genuine `REACH_CAP_CHECKS` (8 -> 9) crossing: 8 definite slow pairs + 1 borderline
        // in-time pair (`min_yes = 8 <= 8`, `max_yes = 9 > 8`) MUST trigger Tree tiebreak.
        let mut cells_cross = vec![Some((2500.0, 5000.0, 1200.0)); 10];
        cells_cross[0] = Some((0.0, 0.0, 0.0)); // self-pair (false)
        cells_cross[9] = Some((2000.0, 8000.0, 600.0)); // borderline in-time (`min=8, max=9`)
        assert!(rect_needs_tree_tiebreak(&grid, &cells_cross, 900.0, 0, false));

        // 5. Scaled `near_time` tolerance (`max_time_tree * 1e-4 + 1e-2`): at `max_time_tree = 900.0`,
        // tolerance is `0.10 s`, so `t = 900.05` on the 9th pair triggers a `REACH_CAP_CHECKS` tiebreak.
        let mut cells_near_time = vec![Some((2500.0, 5000.0, 1200.0)); 10];
        cells_near_time[0] = Some((0.0, 0.0, 0.0));
        cells_near_time[9] = Some((2000.0, 5000.0, 900.05));
        assert!(rect_needs_tree_tiebreak(&grid, &cells_near_time, 900.0, 0, false));

        // 6. Cumulative `RECT_CAP_CHECKS_MAX` (64 -> 65) crossing with `existing_total_capped = 60`:
        // slice has `min_yes = 4, max_yes = 5`, pushing `total_possible_max = 65 > 64`, MUST tiebreak.
        let mut cells_cum = vec![Some((1000.0, 3000.0, 600.0)); 10];
        cells_cum[0] = Some((0.0, 0.0, 0.0));
        for c in cells_cum.iter_mut().take(5).skip(1) {
            *c = Some((2500.0, 5000.0, 1200.0)); // 4 definite slow
        }
        cells_cum[5] = Some((2000.0, 8000.0, 600.0)); // 1 borderline -> min=4, max=5
        assert!(!rect_needs_tree_tiebreak(&grid, &cells_cum, 900.0, 59, false)); // 59 + 5 = 64 <= 64
        assert!(rect_needs_tree_tiebreak(&grid, &cells_cum, 900.0, 59, true)); // multi-map must tiebreak
        assert!(rect_needs_tree_tiebreak(&grid, &cells_cum, 900.0, 60, false)); // 60 + 5 = 65 > 64
    }
}
