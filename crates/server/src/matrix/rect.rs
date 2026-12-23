//! Rectangular `N × M` (including `N × 1` reverse) execution for `POST /v1/matrix`.
//!
//! Dispatches symmetrically along the smaller axis (`forward` when `N <= M`,
//! `backward` when `N > M`) across Turn-Table RPHAST (`TurnTableTargetSelection`
//! and `TurnTableRphastQuery`), Turn-Table shared climbs (`one_to_many` /
//! `many_to_one`), CCH-guided A*, and forward/backward `Tree` reach searches.

use super::*;
use std::sync::Mutex;

/// Maximum origins or destinations per rectangular `/v1/matrix` request.
pub(crate) const MAX_MATRIX_SIDE: usize = MAX_STOPS;

/// Maximum origin-destination pairs (`origins.len() * destinations.len()`) per
/// rectangular `/v1/matrix` request.
pub(crate) const MAX_MATRIX_PAIRS: usize = 2_500;

/// Hard cap on total Safer detour-cap retries across a rectangular matrix so a
/// large batch can never trigger hundreds of extra capped searches.
const RECT_CAP_CHECKS_MAX: usize = 64;

struct RectGrid<'a> {
    map: &'a Map,
    m: Arc<Metric<'static>>,
    p: Params,
    unique_origs: Vec<Snap>,
    unique_dests: Vec<Snap>,
    straights: Vec<f64>,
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
}

fn snap_and_dedup(map: &Map, opened: &Metric<'static>, pts: &[[f64; 2]], sided: bool) -> (Vec<Snap>, Vec<Option<usize>>) {
    let g = map.g;
    let mut unique: Vec<Snap> = Vec::new();
    let mut to_unique: Vec<Option<usize>> = Vec::with_capacity(pts.len());
    let mut dedup: HashMap<(u32, u64, Option<[u64; 2]>), usize> = HashMap::new();
    for &pt in pts {
        if !map.holds(pt) {
            to_unique.push(None);
            continue;
        }
        let Some(s) = map.snapper.snap(g, opened, pt, STOP_SNAP_M) else {
            to_unique.push(None);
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
        to_unique.push(Some(uid));
    }
    (unique, to_unique)
}

fn empty_rect_response(app: &App, body: &MatrixBody, resolved: &crate::avoid::Resolved, map: &Map, started: Instant, n_rows: usize, n_cols: usize) -> Value {
    let nulls = vec![vec![Value::Null; n_cols]; n_rows];
    let mut out = json!({
        "attribution": *sidewinder_core::credit::MAP,
        "durations": nulls.clone(),
        "distances": nulls,
        "meta": app.meta(started, Some(0), &[map]),
    });
    body.avoid.respond(&mut out, &[(resolved, None)], false);
    out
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
        let map = orig_pts
            .iter()
            .find_map(|&pt| self.maps.iter().find(|m| m.owns(pt) && m.holds(pt)))
            .or_else(|| orig_pts.iter().find_map(|&pt| self.maps.iter().find(|m| m.holds(pt))))
            .or_else(|| dest_pts.iter().find_map(|&pt| self.maps.iter().find(|m| m.owns(pt) && m.holds(pt))))
            .or_else(|| dest_pts.iter().find_map(|&pt| self.maps.iter().find(|m| m.holds(pt))))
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
        let resolved = body.avoid.resolve_for_route(map, &p);
        let m = resolved.metric.clone();
        let opened = map.opened(&m);
        let snap_m = opened.as_ref().unwrap_or(&m);
        let sided = m.sided();
        let (unique_origs, orig_to_u) = snap_and_dedup(map, snap_m, &orig_pts, sided);
        let (unique_dests, dest_to_u) = snap_and_dedup(map, snap_m, &dest_pts, sided);
        if unique_origs.is_empty() || unique_dests.is_empty() {
            if let Some(reason) = control.stop(0) {
                return Err(stopped(reason));
            }
            return Ok(empty_rect_response(self, body, &resolved, map, started, origins.len(), destinations.len()));
        }

        let n_o = unique_origs.len();
        let n_d = unique_dests.len();
        let mut straights = vec![0.0f64; n_o * n_d];
        let mut far = vec![false; n_o * n_d];
        let mut orig_active = vec![false; n_o];
        let mut dest_active = vec![false; n_d];
        let mut active_pairs = 0usize;
        let mut max_straight = 0.0f64;
        for (uo, os) in unique_origs.iter().enumerate() {
            for (ud, ds) in unique_dests.iter().enumerate() {
                let d = graph::haversine(os.point, ds.point);
                let idx = uo * n_d + ud;
                straights[idx] = d;
                if out_of_reach(&p, d, max_time) {
                    far[idx] = true;
                } else {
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
            return Ok(empty_rect_response(self, body, &resolved, map, started, origins.len(), destinations.len()));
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
            p,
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

        let tt_opt = turn_table::metric_eligible(&grid.m);
        let looseness = grid.m.potential.as_ref().map_or(f32::INFINITY, |e| e.looseness());
        let pot_ok = !grid.m.has_overlay() && grid.m.bounded_by_potential() && looseness <= POTENTIAL_LOOSENESS_MAX;
        let n_minor = grid.active_origs.len().min(grid.active_dests.len());
        let n_major = grid.active_origs.len().max(grid.active_dests.len());
        let max_pair_helpers = if active_pairs >= 2 {
            let min_parallel_budget = active_pairs.min(4).saturating_mul(leg_cap).max(4 * WORK_CHUNK * 4);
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
                    let has_public_pair =
                        grid.active_origs.iter().any(|&uo| !grid.is_private_orig(uo)) && grid.active_dests.iter().any(|&ud| !grid.is_private_dest(ud));
                    let tt_auto = tt_opt.is_some() && has_public_pair;
                    if n_minor == 1 {
                        let mut ask = AutoEngineAsk {
                            n_nodes: map.g.n_nodes(),
                            p: &grid.p,
                            unique_targets: n_major,
                            max_straight: grid.max_straight,
                            max_time,
                            has_tt: tt_auto,
                            pot_ok,
                            looseness,
                            available_threads: 1 + max_pair_helpers,
                            control,
                        };
                        let optimistic = choose_auto_engine(&ask);
                        let (mut picked, h) = if optimistic == MatrixEngine::PotentialAstar && max_pair_helpers > 0 {
                            let h = self.admission.try_helpers(max_pair_helpers);
                            ask.available_threads = 1 + h.len();
                            let c = choose_auto_engine(&ask);
                            if c == MatrixEngine::PotentialAstar {
                                (c, h)
                            } else {
                                drop(h);
                                (c, Vec::new())
                            }
                        } else {
                            (optimistic, Vec::new())
                        };
                        // `N × 1` reverse uses `SharedForwardQuery::many_to_one` (1 shared backward climb).
                        if grid.active_dests.len() == 1 && picked == MatrixEngine::TurnTableRphast {
                            picked = MatrixEngine::TurnTableShared;
                        }
                        (picked, h)
                    } else {
                        let dense_local =
                            (grid.max_straight < 1_500.0 && n_major >= 8) || (map.g.n_nodes() > 2_000_000 && grid.max_straight < 2_500.0 && n_major >= 32);
                        if dense_local {
                            (MatrixEngine::Tree, Vec::new())
                        } else if tt_auto {
                            let use_rphast = control.max_settled >= MAX_SETTLED
                                && (grid.active_dests.len() >= 4 || (grid.active_origs.len() >= 4 && grid.active_dests.len() >= 2));
                            (
                                if use_rphast {
                                    MatrixEngine::TurnTableRphast
                                } else {
                                    MatrixEngine::TurnTableShared
                                },
                                Vec::new(),
                            )
                        } else if pot_ok && should_use_potential_astar(&grid.p, n_major, grid.max_straight, max_time, 1 + max_pair_helpers, looseness) {
                            let h = if max_pair_helpers > 0 {
                                self.admission.try_helpers(max_pair_helpers)
                            } else {
                                Vec::new()
                            };
                            if should_use_potential_astar(&grid.p, n_major, grid.max_straight, max_time, 1 + h.len(), looseness) {
                                (MatrixEngine::PotentialAstar, h)
                            } else {
                                drop(h);
                                (MatrixEngine::Tree, Vec::new())
                            }
                        } else {
                            (MatrixEngine::Tree, Vec::new())
                        }
                    }
                }
            }
        };

        let mut settled = 0usize;
        let mut cells = match chosen {
            MatrixEngine::Tree => {
                drop(helpers);
                self.rect_via_tree(&grid, control, &mut settled)?
            }
            MatrixEngine::TurnTableShared => {
                drop(helpers);
                match self.rect_via_turn_table(&grid, tt_opt.unwrap(), false, control, &mut settled)? {
                    Some(c) => c,
                    None => self.rect_via_tree(&grid, control, &mut settled)?,
                }
            }
            MatrixEngine::TurnTableRphast => {
                drop(helpers);
                match self.rect_via_turn_table(&grid, tt_opt.unwrap(), true, control, &mut settled)? {
                    Some(c) => c,
                    None => self.rect_via_tree(&grid, control, &mut settled)?,
                }
            }
            MatrixEngine::PotentialAstar => match self.rect_via_potential_astar(&grid, true, helpers, control, &mut settled)? {
                Some(c) => c,
                None => self.rect_via_tree(&grid, control, &mut settled)?,
            },
            MatrixEngine::Auto => unreachable!(),
        };

        control.request_result().map_err(stopped)?;

        // Safer's distance-cap reconciliation, bounded per slice and overall.
        if grid.p.detour_cap > 0.0 {
            let mut total_capped = 0usize;
            let row_wise = grid.active_origs.len() <= grid.active_dests.len();
            if row_wise {
                'outer_row: for &uo in &grid.active_origs {
                    let mut slice_need: Vec<usize> = Vec::new();
                    for &ud in &grid.active_dests {
                        let idx = grid.idx(uo, ud);
                        if !grid.far[idx] && reach_needs_capped_search(&grid.p, cells[idx].map(|(_, d, _)| d), grid.straights[idx], max_time) {
                            slice_need.push(ud);
                        }
                    }
                    if slice_need.is_empty() || slice_need.len() > REACH_CAP_CHECKS {
                        continue;
                    }
                    for ud in slice_need {
                        if total_capped >= RECT_CAP_CHECKS_MAX {
                            break 'outer_row;
                        }
                        let idx = grid.idx(uo, ud);
                        let leg_m = map.leg_metric(&grid.m, &grid.unique_origs[uo], &grid.unique_dests[ud]);
                        match map.search_capped_controlled(&leg_m, &grid.unique_origs[uo], &grid.unique_dests[ud], control) {
                            Ok((r, _)) => {
                                settled += r.settled;
                                cells[idx] = Some((r.weight, r.distance, r.time));
                            }
                            Err(e) if e.code == "no_route" => {
                                cells[idx] = None;
                            }
                            Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                            Err(e) if e.code == "search_exhausted" => {}
                            Err(e) => return Err(e),
                        }
                        total_capped += 1;
                    }
                }
            } else {
                'outer_col: for &ud in &grid.active_dests {
                    let mut slice_need: Vec<usize> = Vec::new();
                    for &uo in &grid.active_origs {
                        let idx = grid.idx(uo, ud);
                        if !grid.far[idx] && reach_needs_capped_search(&grid.p, cells[idx].map(|(_, d, _)| d), grid.straights[idx], max_time) {
                            slice_need.push(uo);
                        }
                    }
                    if slice_need.is_empty() || slice_need.len() > REACH_CAP_CHECKS {
                        continue;
                    }
                    for uo in slice_need {
                        if total_capped >= RECT_CAP_CHECKS_MAX {
                            break 'outer_col;
                        }
                        let idx = grid.idx(uo, ud);
                        let leg_m = map.leg_metric(&grid.m, &grid.unique_origs[uo], &grid.unique_dests[ud]);
                        match map.search_capped_controlled(&leg_m, &grid.unique_origs[uo], &grid.unique_dests[ud], control) {
                            Ok((r, _)) => {
                                settled += r.settled;
                                cells[idx] = Some((r.weight, r.distance, r.time));
                            }
                            Err(e) if e.code == "no_route" => {
                                cells[idx] = None;
                            }
                            Err(_) if control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                            Err(e) if e.code == "search_exhausted" => {}
                            Err(e) => return Err(e),
                        }
                        total_capped += 1;
                    }
                }
            }
        }

        control.request_result().map_err(stopped)?;

        let mut durations = Vec::with_capacity(origins.len());
        let mut distances = Vec::with_capacity(origins.len());
        for &ou in &orig_to_u {
            let mut dur_row = Vec::with_capacity(destinations.len());
            let mut dist_row = Vec::with_capacity(destinations.len());
            for &du in &dest_to_u {
                let row = match (ou, du) {
                    (Some(uo), Some(ud)) => {
                        let idx = grid.idx(uo, ud);
                        if grid.far[idx] { None } else { cells[idx].filter(|&(_, _, t)| t <= max_time) }
                    }
                    _ => None,
                };
                match row {
                    Some((_, d, t)) => {
                        dur_row.push(json!(t.round()));
                        dist_row.push(json!(d.round()));
                    }
                    None => {
                        dur_row.push(Value::Null);
                        dist_row.push(Value::Null);
                    }
                }
            }
            durations.push(dur_row);
            distances.push(dist_row);
        }

        let mut out = json!({
            "attribution": *sidewinder_core::credit::MAP,
            "durations": durations,
            "distances": distances,
            "meta": self.meta(started, Some(settled), &[map]),
        });
        body.avoid.respond(&mut out, &[(&resolved, None)], false);
        Ok(out)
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
                Err(SearchStopped::Cancelled) => Err(stopped(SearchStopped::Cancelled)),
                Err(SearchStopped::Exhausted) if control.work.exhausted() => Err(stopped(SearchStopped::Exhausted)),
                Err(SearchStopped::Exhausted) => Ok(None),
            }
        } else {
            let leg_m = map.leg_metric(&grid.m, orig, dest);
            match map.search(&leg_m, orig, dest, control) {
                Ok(r) => {
                    *settled += r.settled;
                    Ok(Some((r.weight, r.distance, r.time)))
                }
                Err(_) if control.work.exhausted() => Err(stopped(SearchStopped::Exhausted)),
                Err(e) if e.code == "no_route" || e.code == "search_exhausted" => Ok(None),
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
                                Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                                Err(SearchStopped::Exhausted) if slice_control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                                Err(SearchStopped::Exhausted) => {}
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
                                Err(SearchStopped::Cancelled) => return Err(stopped(SearchStopped::Cancelled)),
                                Err(SearchStopped::Exhausted) if slice_control.work.exhausted() => return Err(stopped(SearchStopped::Exhausted)),
                                Err(SearchStopped::Exhausted) => {}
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
    /// `one_to_many` / `many_to_one` direction) on all public pairs, and
    /// resolves private-end pairs per pair. Returns `Ok(None)` if a leg hits
    /// its conservative settle cap so the caller can cleanly fall back to `Tree`.
    fn rect_via_turn_table(
        &self,
        grid: &RectGrid<'_>,
        tt: &TurnTable,
        use_rphast: bool,
        control: &SearchControl,
        settled: &mut usize,
    ) -> Result<Option<Vec<MatrixRow>>, Problem> {
        let map = grid.map;
        let g = map.g;
        let n_o = grid.unique_origs.len();
        let n_d = grid.unique_dests.len();
        let mode = crate::mode_of(&grid.p);
        let mut cells: Vec<MatrixRow> = vec![None; n_o * n_d];

        let pub_origs: Vec<usize> = grid.active_origs.iter().copied().filter(|&uo| !grid.is_private_orig(uo)).collect();
        let pub_dests: Vec<usize> = grid.active_dests.iter().copied().filter(|&ud| !grid.is_private_dest(ud)).collect();

        // Resolve any private-end pairs first via exact per-pair searches.
        for &uo in &grid.active_origs {
            for &ud in &grid.active_dests {
                let idx = grid.idx(uo, ud);
                if grid.far[idx] {
                    continue;
                }
                if grid.is_private_orig(uo) || grid.is_private_dest(ud) {
                    let row = self.resolve_single_pair(grid, uo, ud, control, settled)?;
                    cells[idx] = row;
                }
            }
        }

        if pub_origs.is_empty() || pub_dests.is_empty() {
            return Ok(Some(cells));
        }

        let mut fallbacks: Vec<(usize, usize)> = Vec::new();
        let mut tt_settled = 0usize;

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

            let helpers =
                if pub_origs.len() >= 4 && control.max_settled >= MAX_SETTLED && control.work.remaining() >= 4 * WORK_CHUNK * 4 && self.admission.workers() > 1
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
            // `many_to_one` when `P_o > P_d` (including `N × 1` reverse matrices!).
            let forward = pub_origs.len() <= pub_dests.len();
            let slices: &[usize] = if forward { &pub_origs } else { &pub_dests };
            let helpers =
                if slices.len() >= 4 && control.max_settled >= MAX_SETTLED && control.work.remaining() >= 4 * WORK_CHUNK * 4 && self.admission.workers() > 1 {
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
                let res: Result<(), SearchStopped> = (|| {
                    for &slice_id in slices {
                        let mut q_control = control.clone();
                        if q_control.max_settled < MAX_SETTLED {
                            q_control.max_settled = q_control.max_settled.saturating_sub(tt_settled);
                        }
                        match run_shared_slice(slice_id, &mut shared, &q_control, &mut local_cells, &mut fallbacks) {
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
                })();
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
                    let res: Result<(), SearchStopped> = (|| {
                        loop {
                            if batch_cancel.load(Ordering::Relaxed) || control.is_cancelled() {
                                return Ok(());
                            }
                            let k = next.fetch_add(1, Ordering::Relaxed);
                            if k >= slices.len() {
                                return Ok(());
                            }
                            match run_shared_slice(slices[k], &mut shared, &worker_control, &mut local_cells, &mut local_fb) {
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
        }

        // Resolve any `MatrixCell::Fallback` pairs (e.g. via-bans or defensive unpack checks).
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

        Ok(Some(cells))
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
