//! Native alternative route generation (`POST /v1/route` `alternatives`).
//!
//! Combines two complementary, strictly unpenalized-verified phases:
//! 1. **Bounded bidirectional plateau search** (Abraham et al.): runs
//!    potential-pruned forward and backward shortest-path trees up to
//!    `max_stretch * primary_cost`, extracts maximal off-primary plateaus
//!    (single-split, locally optimal corridors with zero sawtooth wiggles),
//!    and greedily selects diverse top-ranked candidates.
//! 2. **Iterative corridor-penalty A* fallback**: when Phase 1 is skipped
//!    (long trips > 25 km), hits its per-tree settle cap, or yields fewer than
//!    `count` alternatives, penalizes interior edges of already-found routes
//!    via an additive overlay (preserving `hard: true` avoid exclusions, soft
//!    avoid penalties, admissible CCH potentials, `car::Ends`, `rider_ends`,
//!    `via_bans`, `sides`, and waypoint `heading` constraints).
//!
//! Every returned alternative is evaluated and assembled strictly under the
//! **true unpenalized profile**, verified loop/hairpin-free, and checked
//! against `max_stretch`, `max_extra_duration`, `max_overlap` (against
//! both the primary route and every earlier accepted alternative), and any
//! active profile `detour_cap` / `detour_extra_m`.

use crate::car;
use crate::compare;
use crate::cost::{Metric, Params};
use crate::geo::haversine;
use crate::graph::{Graph, NONE};
use crate::plan;
use crate::route::{self, Route};
use crate::search::{Found, Search, SearchControl, SearchStopped, Snap, Tree, portion, sides};
use crate::summary::tenth;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

pub const DEFAULT_COUNT: usize = 2;
pub const MIN_COUNT: usize = 1;
pub const MAX_COUNT: usize = 3;

pub const DEFAULT_MAX_STRETCH: f64 = 1.35;
pub const MIN_MAX_STRETCH: f64 = 1.0;
pub const MAX_MAX_STRETCH: f64 = 2.0;

pub const DEFAULT_MAX_OVERLAP: f64 = 0.75;
pub const MIN_MAX_OVERLAP: f64 = 0.05;
pub const MAX_MAX_OVERLAP: f64 = 0.95;

/// Straight-line threshold above which Phase 1 bidirectional plateau trees are
/// skipped in favor of Phase 2 potential-guided corridor-penalty A*.
const PLATEAU_MAX_STRAIGHT_M: f64 = 25_000.0;

/// Maximum settled states per direction for Phase 1 plateau trees so ellipse
/// searches stay fast on dense networks and cleanly hand off to Phase 2.
const PLATEAU_TREE_CAP: usize = 100_000;

/// Maximum total settled states spent across all alternative-generation phases
/// per request (always further bounded by `control.work.remaining()`).
const ALT_WORK_CAP: usize = 4_000_000;

/// Maximum settled states per individual Phase 2 corridor-penalty A* pass.
const PENALTY_PASS_CAP: usize = 1_500_000;

/// Maximum top-ranked plateau chains reconstructed during Phase 1.
const MAX_PLATEAU_CANDIDATES: usize = 192;

/// Maximum penalty escalation multiplier on a single physical edge.
const MAX_EDGE_PENALTY_FACTOR: f32 = 8.0;

/// Alternative-route request constraints.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// Maximum number of alternative routes to return (`1..=3`, default `2`).
    pub count: usize,
    /// Optional extra duration allowed above the primary route's duration (seconds, finite `>= 0.0`).
    pub max_extra_duration: Option<f64>,
    /// Maximum ratio of alternative generalized cost and duration to primary (`1.0..=2.0`, default `1.35`).
    pub max_stretch: f64,
    /// Maximum shared-distance fraction (`0.05..=0.95`, default `0.75`) against
    /// the primary route and any earlier accepted alternative.
    pub max_overlap: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            count: DEFAULT_COUNT,
            max_extra_duration: None,
            max_stretch: DEFAULT_MAX_STRETCH,
            max_overlap: DEFAULT_MAX_OVERLAP,
        }
    }
}

impl Config {
    /// Validates every parameter bound and finiteness constraint.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(MIN_COUNT..=MAX_COUNT).contains(&self.count) {
            return Err("alternatives.count must be an integer from 1 to 3.");
        }
        if let Some(extra) = self.max_extra_duration
            && (!extra.is_finite() || extra < 0.0)
        {
            return Err("alternatives.maxExtraDuration must be a finite number >= 0.");
        }
        if !self.max_stretch.is_finite() || !(MIN_MAX_STRETCH..=MAX_MAX_STRETCH).contains(&self.max_stretch) {
            return Err("alternatives.maxStretch must be a finite number from 1.0 to 2.0.");
        }
        if !self.max_overlap.is_finite() || !(MIN_MAX_OVERLAP..=MAX_MAX_OVERLAP).contains(&self.max_overlap) {
            return Err("alternatives.maxOverlap must be a finite number from 0.05 to 0.95.");
        }
        Ok(())
    }
}

/// Detour-cap policy inherited from the original requested profile
/// (`detour_cap` / `detour_extra_m`), together with any distance limit already
/// computed by `plan::capped_single_with_limit`.
pub struct DetourPolicy<'a, 'g> {
    pub detour_cap: f32,
    pub detour_extra_m: f32,
    /// Precomputed `plan::detour_limit(orig_p, direct_distance)` when Direct was already run.
    pub limit_m: Option<f64>,
    /// Optional factory for Direct's metric (attaching map potentials, turn-table, and overlay).
    pub direct_metric: Option<Box<dyn Fn(Params) -> Metric<'g> + 'a>>,
}

impl<'a, 'g> DetourPolicy<'a, 'g> {
    /// Derives a detour policy directly from `p` with no precomputed Direct limit.
    pub fn from_params(p: &Params) -> Self {
        Self {
            detour_cap: p.detour_cap,
            detour_extra_m: p.detour_extra_m,
            limit_m: None,
            direct_metric: None,
        }
    }

    fn cap_params(&self) -> Params {
        Params {
            detour_cap: self.detour_cap,
            detour_extra_m: self.detour_extra_m,
            ..Params::default()
        }
    }
}

/// Stateful lazy evaluator for profile `detour_cap` / `detour_extra_m` across
/// all candidate checks in one alternatives request.
struct DetourGuard<'a, 'g> {
    policy: DetourPolicy<'a, 'g>,
    cap_params: Params,
    straight_limit_m: f64,
    resolved_limit_m: Option<f64>,
    direct_unavailable: bool,
}

impl<'a, 'g> DetourGuard<'a, 'g> {
    fn new(policy: DetourPolicy<'a, 'g>, straight_m: f64) -> Self {
        let cap_params = policy.cap_params();
        let straight_limit_m = if policy.detour_cap > 0.0 {
            plan::detour_limit(&cap_params, straight_m)
        } else {
            f64::INFINITY
        };
        let resolved_limit_m = policy.limit_m;
        Self {
            policy,
            cap_params,
            straight_limit_m,
            resolved_limit_m,
            direct_unavailable: false,
        }
    }

    /// Returns `Ok(true)` if `distance` fits within the profile's detour cap,
    /// `Ok(false)` if it exceeds it (or if Direct cannot be verified), or
    /// `Err(SearchStopped::Cancelled)` on cancellation.
    #[allow(clippy::too_many_arguments)]
    fn allows(
        &mut self,
        g: &'g Graph,
        leg_m: &Metric<'g>,
        src: &Snap,
        dst: &Snap,
        distance: f64,
        control: &SearchControl,
        budget_rem: usize,
        search: &mut Search,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        if self.policy.detour_cap <= 0.0 || distance <= self.straight_limit_m + 1e-6 {
            return Ok(true);
        }
        if let Some(limit) = self.resolved_limit_m {
            return Ok(distance <= limit + 1e-6);
        }
        if self.direct_unavailable {
            return Ok(false);
        }
        let Some(direct_p) = plan::direct_params(leg_m) else {
            return Ok(true);
        };
        let rem = budget_rem.min(control.work.remaining());
        if rem == 0 {
            self.direct_unavailable = true;
            return Ok(false);
        }
        let dm = match &self.policy.direct_metric {
            Some(make) => make(direct_p),
            None => Metric::lazy(g, direct_p).with_overlay_from(leg_m),
        };
        let mut dir_ctrl = control.clone();
        dir_ctrl.max_settled = dir_ctrl.max_settled.min(PENALTY_PASS_CAP).min(rem);
        search.control = dir_ctrl;
        let found = search.route(g, &dm, src, dst);
        *settled += search.settled;
        if control.is_cancelled() || search.stopped == Some(SearchStopped::Cancelled) {
            return Err(SearchStopped::Cancelled);
        }
        let Some(df) = found else {
            self.direct_unavailable = true;
            return Ok(false);
        };
        let direct_dist = route::assembled_distance(g, &df, src, dst);
        let limit = plan::detour_limit(&self.cap_params, direct_dist);
        self.resolved_limit_m = Some(limit);
        Ok(distance <= limit + 1e-6)
    }
}

/// Output of [`find_alternatives`]: accepted routes ordered best-first plus
/// total directions settled across all alternative searches.
pub struct AlternativesResult {
    pub routes: Vec<Route>,
    pub settled: usize,
}

/// Active directed-edge slice after dropping zero-length junction-snap endpoint
/// pieces, plus flags indicating whether `src` / `dst` sit at the endpoint
/// junctions of `active`.
struct ActiveSlice<'a> {
    active: &'a [u32],
    at_start_junction: bool,
    at_end_junction: bool,
}

fn active_slice<'a>(g: &Graph, des: &'a [u32], src: &Snap, dst: &Snap) -> Option<ActiveSlice<'a>> {
    let n = des.len();
    if n == 0 {
        return None;
    }
    let first_zero = n > 1 && {
        let de = des[0];
        let share = if de & 1 == 0 { 1.0 - src.frac } else { src.frac };
        f64::from(g.edge_len((de >> 1) as usize)) * share < 0.01
    };
    let last_zero = n > 1 + usize::from(first_zero) && {
        let de = des[n - 1];
        let share = if de & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
        f64::from(g.edge_len((de >> 1) as usize)) * share < 0.01
    };
    let active = &des[usize::from(first_zero)..n - usize::from(last_zero)];
    if active.is_empty() {
        return None;
    }
    let a0 = active[0];
    let al = active[active.len() - 1];
    let at_start_junction = first_zero || (a0 & 1 == 0 && src.frac <= 1e-6) || (a0 & 1 == 1 && src.frac >= 1.0 - 1e-6);
    let at_end_junction = last_zero || (al & 1 == 0 && dst.frac >= 1.0 - 1e-6) || (al & 1 == 1 && dst.frac <= 1e-6);
    Some(ActiveSlice {
        active,
        at_start_junction,
        at_end_junction,
    })
}

/// Precomputed structural facts about the primary route used to reject loops,
/// hairpins, out-and-back spurs, and near-duplicate candidates cleanly.
struct PrimaryFacts {
    weight: f64,
    time: f64,
    time_tenth: f64,
    distance: f64,
    edge_counts: HashMap<u32, usize>,
    edge_set: HashSet<u32>,
    junction_counts: HashMap<u32, usize>,
    reversals: HashSet<(u32, u32)>,
    sig: u64,
}

impl PrimaryFacts {
    fn of(g: &Graph, primary: &Route, src: &Snap, dst: &Snap) -> Self {
        let des: Vec<u32> = primary.pieces.iter().map(|p| p.de).collect();
        let mut edge_counts: HashMap<u32, usize> = HashMap::with_capacity(des.len());
        let mut edge_set: HashSet<u32> = HashSet::with_capacity(des.len());
        let mut junction_counts: HashMap<u32, usize> = HashMap::with_capacity(des.len() + 2);
        let mut reversals: HashSet<(u32, u32)> = HashSet::new();

        if let Some(slice) = active_slice(g, &des, src, dst) {
            for &de in slice.active {
                let e = de >> 1;
                *edge_counts.entry(e).or_insert(0) += 1;
                edge_set.insert(e);
            }
            if slice.at_start_junction {
                *junction_counts.entry(g.tail(slice.active[0])).or_insert(0) += 1;
            }
            if slice.at_end_junction {
                *junction_counts.entry(g.head(slice.active[slice.active.len() - 1])).or_insert(0) += 1;
            }
            for w in slice.active.windows(2) {
                if w[1] == w[0] ^ 1 {
                    reversals.insert((w[0], w[1]));
                }
                *junction_counts.entry(g.head(w[0])).or_insert(0) += 1;
            }
        }
        Self {
            weight: f64::from(primary.weight),
            time: primary.time,
            time_tenth: tenth(primary.time),
            distance: primary.distance,
            edge_counts,
            edge_set,
            junction_counts,
            reversals,
            sig: candidate_signature(&des, &primary.sides),
        }
    }
}

fn candidate_signature(des: &[u32], chosen_sides: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    des.hash(&mut h);
    chosen_sides.hash(&mut h);
    h.finish()
}

fn has_interior_edges(primary: &Route, src: &Snap, dst: &Snap) -> bool {
    primary.pieces.iter().any(|p| {
        let e = p.de >> 1;
        e != src.edge && e != dst.edge
    })
}

/// Generates up to `config.count` distinct, high-quality alternative routes
/// from `src` to `dst` under the true unpenalized metric `m`.
///
/// Shares `control.work` with the caller (never exceeding `control.work` or
/// `car::REQUEST_WORK`), enforces `detour_policy` (or `m.p`'s detour cap),
/// propagates `SearchStopped::Cancelled`, and returns honest cardinality
/// (`0..=config.count`) when no further distinct corridor fits within `config`
/// or when the alternative search budget is exhausted.
#[allow(clippy::too_many_arguments)]
pub fn find_alternatives<'a, 'g>(
    g: &'g Graph,
    m: &Metric<'g>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    config: Config,
    detour: DetourPolicy<'a, 'g>,
    control: &SearchControl,
    search: &mut Search,
    fwd: &mut Tree,
    bwd: &mut Tree,
) -> Result<AlternativesResult, SearchStopped> {
    if control.is_cancelled() {
        return Err(SearchStopped::Cancelled);
    }
    if config.count == 0
        || primary.pieces.is_empty()
        || primary.distance < 1.0
        || !primary.weight.is_finite()
        || primary.weight <= 0.0
        || !primary.time.is_finite()
        || primary.time <= 0.0
    {
        return Ok(AlternativesResult {
            routes: Vec::new(),
            settled: 0,
        });
    }

    // Match Search::drive's leg-local `car_turn_extra` for `fewer-turns` so
    // plateau trees, penalty passes, and true-cost evaluation all share one metric.
    let straight_m = haversine(src.point, dst.point);
    let drive_leg;
    let leg_m = if m.is_car() && m.p.car_turn_per_km > 0.0 {
        drive_leg = m.for_drive_leg(straight_m);
        &drive_leg
    } else {
        m
    };
    let car_ends = leg_m.is_car().then(|| car::Ends::of(leg_m, src.edge, dst.edge));
    let facts = PrimaryFacts::of(g, primary, src, dst);
    let mut detour_guard = DetourGuard::new(detour, straight_m);

    let mut accepted: Vec<Route> = Vec::with_capacity(config.count);
    let mut accepted_edges: Vec<HashMap<u32, f64>> = Vec::with_capacity(config.count + 1);
    accepted_edges.push(route_interior_edge_lengths(primary, src, dst));
    let mut seen_sigs: HashSet<u64> = HashSet::with_capacity(16);
    seen_sigs.insert(facts.sig);

    let mut alt_settled = 0usize;
    let total_alt_budget = ALT_WORK_CAP.min(control.work.remaining());

    // Phase 1: Bounded bidirectional plateau search (local/city scale, or
    // 1-/2-edge trips with no interior edges to penalize in Phase 2).
    if (straight_m <= PLATEAU_MAX_STRAIGHT_M || !has_interior_edges(primary, src, dst)) && total_alt_budget.saturating_sub(alt_settled) >= 4 {
        let phase1_settled = run_plateau_phase(
            g,
            leg_m,
            car_ends.as_ref(),
            src,
            dst,
            primary,
            &facts,
            config,
            &mut detour_guard,
            control,
            total_alt_budget.saturating_sub(alt_settled),
            search,
            fwd,
            bwd,
            &mut accepted,
            &mut accepted_edges,
            &mut seen_sigs,
        )?;
        alt_settled += phase1_settled;
    }

    // Phase 2: Iterative corridor-penalty A* fallback (long trips or remaining slots).
    if accepted.len() < config.count && !control.work.exhausted() && alt_settled < total_alt_budget {
        let phase2_settled = run_penalty_phase(
            g,
            leg_m,
            car_ends.as_ref(),
            src,
            dst,
            primary,
            &facts,
            config,
            &mut detour_guard,
            control,
            total_alt_budget.saturating_sub(alt_settled),
            search,
            &mut accepted,
            &mut accepted_edges,
            &mut seen_sigs,
        )?;
        alt_settled += phase2_settled;
    }

    // Sort deterministically best-first by generalized cost, then duration, then distance.
    accepted.sort_by(|a, b| {
        a.weight
            .total_cmp(&b.weight)
            .then_with(|| a.time.total_cmp(&b.time))
            .then_with(|| a.distance.total_cmp(&b.distance))
    });

    Ok(AlternativesResult {
        routes: accepted,
        settled: alt_settled,
    })
}

/// Undirected lengths of interior edges (excluding `src.edge` and `dst.edge`)
/// so `fast_undirected_overlap` is strictly a lower bound on true overlap even
/// when partial endpoint pieces cover disjoint halves of `src.edge`/`dst.edge`.
fn route_interior_edge_lengths(r: &Route, src: &Snap, dst: &Snap) -> HashMap<u32, f64> {
    let mut map = HashMap::with_capacity(r.pieces.len());
    for p in &r.pieces {
        let e = p.de >> 1;
        if p.len >= 0.01 && e != src.edge && e != dst.edge {
            *map.entry(e).or_insert(0.0) += p.len;
        }
    }
    map
}

/// Strict lower bound on overlap using interior edges only (skipping `src.edge`
/// and `dst.edge` so opposite-direction partial endpoints are never falsely
/// rejected before exact `compare::route_overlap` runs).
fn fast_undirected_overlap(g: &Graph, des: &[u32], src: &Snap, dst: &Snap, existing_interior: &HashMap<u32, f64>, existing_dist: f64) -> f64 {
    let n = des.len();
    let mut cand_dist = 0.0f64;
    let mut shared = 0.0f64;
    for (i, &de) in des.iter().enumerate() {
        let e = de >> 1;
        let full = f64::from(g.edge_len(e as usize));
        let len = if n == 1 {
            full * (dst.frac - src.frac).abs()
        } else if i == 0 {
            full * if de & 1 == 0 { 1.0 - src.frac } else { src.frac }
        } else if i == n - 1 {
            full * if de & 1 == 0 { dst.frac } else { 1.0 - dst.frac }
        } else {
            full
        };
        if len < 0.01 {
            continue;
        }
        cand_dist += len;
        if e != src.edge
            && e != dst.edge
            && let Some(&other_len) = existing_interior.get(&e)
        {
            shared += len.min(other_len);
        }
    }
    let denom = cand_dist.max(existing_dist);
    if denom > 0.0 { (shared / denom).clamp(0.0, 1.0) } else { 1.0 }
}

/// Checks whether a candidate edge sequence is clean: no spurious immediate
/// U-turns, no repeated undirected edges (except disjoint endpoint sub-intervals
/// when `src.edge == dst.edge`), and no repeated junctions (including endpoint
/// junctions when `src` or `dst` is snapped to a junction) beyond what the
/// primary route itself already requires.
fn is_clean_path(g: &Graph, des: &[u32], src: &Snap, dst: &Snap, facts: &PrimaryFacts) -> bool {
    let Some(slice) = active_slice(g, des, src, dst) else {
        return false;
    };
    let active = slice.active;

    // When `src` and `dst` lie on the same physical edge, a valid bypass departs
    // opposite the direct direction and re-enters in that same direction, covering
    // two strictly disjoint partial sub-intervals of `src.edge`.
    let same_edge_disjoint_bypass = src.edge == dst.edge
        && active.len() >= 2
        && active[0] >> 1 == src.edge
        && active[active.len() - 1] >> 1 == dst.edge
        && active[0] == active[active.len() - 1]
        && ((src.frac < dst.frac && active[0] & 1 == 1) || (src.frac > dst.frac && active[0] & 1 == 0));

    let mut edge_counts: HashMap<u32, usize> = HashMap::with_capacity(active.len());
    let mut junction_counts: HashMap<u32, usize> = HashMap::with_capacity(active.len() + 2);

    for &de in active {
        let e = de >> 1;
        let c = edge_counts.entry(e).or_insert(0);
        *c += 1;
        let allowed = facts
            .edge_counts
            .get(&e)
            .copied()
            .unwrap_or(1)
            .max(if same_edge_disjoint_bypass && e == src.edge { 2 } else { 1 });
        if *c > allowed {
            return false;
        }
    }

    let mut visit_junction = |v: u32| -> bool {
        let c = junction_counts.entry(v).or_insert(0);
        *c += 1;
        let allowed = facts.junction_counts.get(&v).copied().unwrap_or(1).max(1);
        *c <= allowed
    };
    if slice.at_start_junction && !visit_junction(g.tail(active[0])) {
        return false;
    }
    if slice.at_end_junction && !visit_junction(g.head(active[active.len() - 1])) {
        return false;
    }
    for w in active.windows(2) {
        if w[1] == w[0] ^ 1 && !facts.reversals.contains(&(w[0], w[1])) {
            return false;
        }
        if !visit_junction(g.head(w[0])) {
            return false;
        }
    }
    true
}

/// Checks whether a candidate route has excessive tiny sawtooth oscillations
/// (splitting and rejoining the primary route many times with very short
/// diversions), typical of heavily penalized searches on sparse grids.
fn has_sawtooth_wiggles(g: &Graph, cand: &Route, primary_edges: &HashSet<u32>) -> bool {
    let mut divergences = 0usize;
    let mut div_len_m = 0.0f64;
    let mut in_div = false;
    for p in &cand.pieces {
        if p.len < 0.01 {
            continue;
        }
        let off = !primary_edges.contains(&(p.de >> 1));
        if off {
            if !in_div {
                divergences += 1;
                in_div = true;
            }
            div_len_m += f64::from(g.edge_len((p.de >> 1) as usize)).min(p.len);
        } else {
            in_div = false;
        }
    }
    divergences >= 5 && (div_len_m / divergences as f64) < 150.0
}

/// Evaluates an exact [`Found`] on the true unpenalized metric `m`, verifying
/// graph connectivity, endpoint heading constraints, `car::Ends`, `via_bans`,
/// and `sides` validity. Returns `None` if any edge or turn is invalid/forbidden.
fn evaluate_true_found(g: &Graph, m: &Metric, car_ends: Option<&car::Ends>, src: &Snap, dst: &Snap, des: Vec<u32>, chosen_sides: Vec<u8>) -> Option<Found> {
    let n = des.len();
    if n == 0 {
        return None;
    }
    let sided = m.sided();
    if sided && chosen_sides.len() != n {
        return None;
    }
    if !sided && !chosen_sides.is_empty() {
        return None;
    }

    let first = des[0];
    let last = des[n - 1];
    if first >> 1 != src.edge || last >> 1 != dst.edge {
        return None;
    }
    if !src.allows(first) || !dst.allows(last) {
        return None;
    }
    // Reject phantom U-turns at exact zero-length heading-constrained endpoint snaps.
    if n >= 2 {
        let zero_src = src.dir.is_some() && ((first & 1 == 0 && src.frac >= 1.0 - 1e-9) || (first & 1 == 1 && src.frac <= 1e-9));
        if zero_src && des[1] == first ^ 1 {
            return None;
        }
        let zero_dst = dst.dir.is_some() && ((last & 1 == 0 && dst.frac <= 1e-9) || (last & 1 == 1 && dst.frac >= 1.0 - 1e-9));
        if zero_dst && des[n - 2] == last ^ 1 {
            return None;
        }
    }

    let is_car = m.is_car();
    let has_via = !sided && m.has_via_bans();
    let via = has_via.then(|| g.via_tables(is_car));
    let mut reader = m.fast_reader();

    let edge_weight = |reader: &mut crate::cost::MetricReader<'_, '_>, idx: usize| -> Option<f32> {
        let de = des[idx];
        if let Some(ends) = car_ends
            && !ends.admits(g, de)
        {
            return None;
        }
        let base_w = reader.weight(de);
        if !base_w.is_finite() {
            return None;
        }
        let w = if sided { base_w * sides::factor(m, de, chosen_sides[idx]) } else { base_w };
        w.is_finite().then_some(w)
    };

    if n == 1 {
        let ok_dir = (first & 1 == 0 && dst.frac >= src.frac) || (first & 1 == 1 && dst.frac <= src.frac);
        if !ok_dir {
            return None;
        }
        if sided {
            let s0 = chosen_sides[0];
            let src_ok = sides::snap_sides(g, src, src.original.unwrap_or(src.point), first).contains(&s0);
            let dst_ok = sides::snap_sides(g, dst, dst.original.unwrap_or(dst.point), first).contains(&s0);
            if !src_ok || !dst_ok {
                return None;
            }
        }
        let w0 = edge_weight(&mut reader, 0)?;
        let weight = portion(w0, (dst.frac - src.frac).abs());
        return weight.is_finite().then_some(Found {
            weight,
            des,
            sides: chosen_sides,
            same_edge: true,
            settled: 0,
        });
    }

    if sided {
        if !sides::snap_sides(g, src, src.original.unwrap_or(src.point), first).contains(&chosen_sides[0]) {
            return None;
        }
        if !sides::snap_sides(g, dst, dst.original.unwrap_or(dst.point), last).contains(&chosen_sides[n - 1]) {
            return None;
        }
    }

    let w0 = edge_weight(&mut reader, 0)?;
    let share0 = if first & 1 == 0 { 1.0 - src.frac } else { src.frac };
    let mut total = portion(w0, share0);
    let mut via_state = first;

    for i in 0..n - 1 {
        let a = des[i];
        let b = des[i + 1];
        if g.head(a) != g.tail(b) {
            return None;
        }
        if let Some(vt) = via {
            via_state = vt.next_state::<true>(via_state, b);
            if via_state == NONE {
                return None;
            }
        }
        let turn = if sided {
            sides::turn(g, m, a, chosen_sides[i], b, chosen_sides[i + 1])
        } else {
            m.turn(a, b)
        };
        if !turn.is_finite() {
            return None;
        }
        let wb = edge_weight(&mut reader, i + 1)?;
        let eb = if i + 1 == n - 1 {
            let share_last = if b & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
            portion(wb, share_last)
        } else {
            wb
        };
        total += turn + eb;
        if !total.is_finite() {
            return None;
        }
    }

    Some(Found {
        weight: total,
        des,
        sides: chosen_sides,
        same_edge: false,
        settled: 0,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateOutcome {
    Accepted,
    OverStretchOrDuration,
    TooMuchOverlap,
    InvalidOrLoop,
}

/// Validates a candidate `(des, sides)` strictly under the true unpenalized
/// metric `m` (including any active profile detour cap) and appends it to
/// `accepted` if every constraint holds.
#[allow(clippy::too_many_arguments)]
fn try_accept_candidate<'a, 'g>(
    g: &'g Graph,
    m: &Metric<'g>,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
    detour_guard: &mut DetourGuard<'a, 'g>,
    control: &SearchControl,
    budget_rem: usize,
    search: &mut Search,
    settled: &mut usize,
    des: Vec<u32>,
    chosen_sides: Vec<u8>,
    check_sawtooth: bool,
    accepted: &mut Vec<Route>,
    accepted_edges: &mut Vec<HashMap<u32, f64>>,
) -> Result<CandidateOutcome, SearchStopped> {
    if !is_clean_path(g, &des, src, dst, facts) {
        return Ok(CandidateOutcome::InvalidOrLoop);
    }

    let Some(found) = evaluate_true_found(g, m, car_ends, src, dst, des, chosen_sides) else {
        return Ok(CandidateOutcome::InvalidOrLoop);
    };

    // Strict generalized-cost stretch check on the true unpenalized metric.
    if f64::from(found.weight) > facts.weight * config.max_stretch * (1.0 + 1e-6) {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }

    // Fast pre-assembly duration check.
    let (_, est_time) = route::measure(g, m, &found, src, dst);
    if est_time > facts.time * config.max_stretch * 1.02 + 0.5 {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }
    if let Some(max_extra) = config.max_extra_duration
        && est_time - facts.time > max_extra + 2.0
    {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }

    // Fast pre-assembly lower-bound overlap filter (interior edges only).
    for (idx, edge_map) in accepted_edges.iter().enumerate() {
        let other_dist = if idx == 0 { facts.distance } else { accepted[idx - 1].distance };
        if fast_undirected_overlap(g, &found.des, src, dst, edge_map, other_dist) > config.max_overlap + 0.08 {
            return Ok(CandidateOutcome::TooMuchOverlap);
        }
    }

    // Assemble full true-metric route and enforce exact duration, detour cap,
    // overlap, and quality checks.
    let route = route::assemble(g, m, &found, src, dst);
    if route.distance < 1.0 || !route.time.is_finite() {
        return Ok(CandidateOutcome::InvalidOrLoop);
    }
    if route.time > facts.time * config.max_stretch * (1.0 + 1e-6) || tenth(route.time) > facts.time_tenth * config.max_stretch + 1e-9 {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }
    if let Some(max_extra) = config.max_extra_duration
        && (route.time - facts.time > max_extra + 1e-6 || (tenth(route.time) - facts.time_tenth) > max_extra + 1e-9)
    {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }
    if check_sawtooth && has_sawtooth_wiggles(g, &route, &facts.edge_set) {
        return Ok(CandidateOutcome::InvalidOrLoop);
    }

    // Exact overlap check against primary and every earlier accepted alternative,
    // matching `RouteComparison.shared_share` and preventing reverse-street cheating.
    let (dir_p, undir_p) = compare::route_overlap(g, primary, &route);
    if dir_p > config.max_overlap + 1e-9 || undir_p > config.max_overlap + 1e-9 {
        return Ok(CandidateOutcome::TooMuchOverlap);
    }
    for prev in accepted.iter() {
        let (dir_a, undir_a) = compare::route_overlap(g, prev, &route);
        if dir_a > config.max_overlap + 1e-9 || undir_a > config.max_overlap + 1e-9 {
            return Ok(CandidateOutcome::TooMuchOverlap);
        }
    }

    // Profile detour-cap enforcement (`detour_cap` / `detour_extra_m`): checked
    // last so lazy Direct evaluation only runs if a candidate actually survives
    // stretch, duration, and overlap filtering.
    if !detour_guard.allows(g, m, src, dst, route.distance, control, budget_rem, search, settled)? {
        return Ok(CandidateOutcome::OverStretchOrDuration);
    }

    accepted_edges.push(route_interior_edge_lengths(&route, src, dst));
    accepted.push(route);
    Ok(CandidateOutcome::Accepted)
}

struct Plateau {
    rep: u32,
    cost: f32,
    plateau_len_m: f64,
    score: f64,
}

#[allow(clippy::too_many_arguments)]
fn run_plateau_phase<'a, 'g>(
    g: &'g Graph,
    m: &Metric<'g>,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
    detour_guard: &mut DetourGuard<'a, 'g>,
    control: &SearchControl,
    budget_rem: usize,
    search: &mut Search,
    fwd: &mut Tree,
    bwd: &mut Tree,
    accepted: &mut Vec<Route>,
    accepted_edges: &mut Vec<HashMap<u32, f64>>,
    seen_sigs: &mut HashSet<u64>,
) -> Result<usize, SearchStopped> {
    let per_tree_cap = PLATEAU_TREE_CAP.min(budget_rem / 2);
    if per_tree_cap < 2 {
        return Ok(0);
    }

    let cost_limit = ((facts.weight * config.max_stretch * 1.002) as f32).max(primary.weight);

    // Forward tree with parent pointers.
    let mut fwd_ctrl = control.clone();
    fwd_ctrl.max_settled = fwd_ctrl.max_settled.min(per_tree_cap);
    fwd.control = fwd_ctrl;
    if let Some(ends) = car_ends {
        fwd.set_car_ends(ends.clone());
    }
    fwd.forward_to_parents(g, m, src, dst, cost_limit);
    let mut settled = fwd.settled;
    if control.is_cancelled() || fwd.result() == Err(SearchStopped::Cancelled) {
        return Err(SearchStopped::Cancelled);
    }
    if fwd.result().is_err() {
        // Hit per-tree cap or work budget before finishing ellipse; hand off cleanly.
        return Ok(settled);
    }

    // Backward tree with parent pointers.
    let mut bwd_ctrl = control.clone();
    bwd_ctrl.max_settled = bwd_ctrl.max_settled.min(per_tree_cap);
    bwd.control = bwd_ctrl;
    if let Some(ends) = car_ends {
        bwd.set_car_ends(ends.clone());
    }
    bwd.backward_from_parents(g, m, dst, src, cost_limit);
    settled += bwd.settled;
    if control.is_cancelled() || bwd.result() == Err(SearchStopped::Cancelled) {
        return Err(SearchStopped::Cancelled);
    }
    if bwd.result().is_err() {
        return Ok(settled);
    }

    let sided = m.sided();
    let is_car = m.is_car();
    let has_via = !sided && m.has_via_bans();
    let via = g.via_tables(is_car);
    let mut reader = m.fast_reader();

    let decode_state = |s: u32| -> (u32, u8) {
        if sided {
            sides::decode(g, s)
        } else if has_via {
            (via.physical::<true>(s), sides::UNSIDED)
        } else {
            (s, sides::UNSIDED)
        }
    };

    // Collect off-primary states settled in BOTH trees within stretch & duration slack.
    let max_cost_f32 = (facts.weight * config.max_stretch * 1.003) as f32;
    let max_time_slack = {
        let by_stretch = facts.time * config.max_stretch * 1.02 + 5.0;
        match config.max_extra_duration {
            Some(extra) => by_stretch.min(facts.time + extra + 5.0),
            None => by_stretch,
        }
    };
    let mut eligible: HashMap<u32, f32> = HashMap::new();
    for (s, (df, _, tf)) in fwd.reached() {
        let db = bwd.state_cost(s);
        if !db.is_finite() {
            continue;
        }
        let (de, side) = decode_state(s);
        let e = de >> 1;
        if e == src.edge || e == dst.edge || facts.edge_set.contains(&e) {
            continue;
        }
        let base_w = reader.weight(de);
        if !base_w.is_finite() {
            continue;
        }
        let ws = if sided { base_w * sides::factor(m, de, side) } else { base_w };
        let total_cost = df + db - ws;
        if !total_cost.is_finite() || total_cost > max_cost_f32 {
            continue;
        }
        let (_, tb) = bwd.state_meta(s);
        let est_time = f64::from(tf + tb - reader.seconds(de));
        if est_time > max_time_slack {
            continue;
        }
        eligible.insert(s, total_cost);
    }

    if eligible.is_empty() {
        return Ok(settled);
    }

    // Extract maximal plateau chains: `fwd.parent(v) == u && bwd.parent(u) == v`.
    let mut plateaus: Vec<Plateau> = Vec::new();
    let max_chain_steps = g.n_edges().min(50_000) + 16;
    for (&s, &cost_s) in &eligible {
        let pf = fwd.parent(s);
        let is_start = pf == NONE || !eligible.contains_key(&pf) || bwd.parent(pf) != s;
        if !is_start {
            continue;
        }
        let mut plateau_len_m = 0.0f64;
        let mut cur = s;
        let mut steps = 0usize;
        while steps < max_chain_steps {
            let (de, _) = decode_state(cur);
            plateau_len_m += f64::from(g.edge_len((de >> 1) as usize));
            let next = bwd.parent(cur);
            if next == NONE || next == cur || !eligible.contains_key(&next) || fwd.parent(next) != cur {
                break;
            }
            cur = next;
            steps += 1;
        }
        let plateau_ratio = (plateau_len_m / facts.distance.max(1.0)).clamp(0.0, 1.0);
        let stretch_excess = (f64::from(cost_s) / facts.weight - 1.0).max(0.0);
        let score = plateau_ratio / (0.15 + stretch_excess);
        plateaus.push(Plateau {
            rep: s,
            cost: cost_s,
            plateau_len_m,
            score,
        });
    }

    // Rank highest-quality plateaus first with deterministic tie-breaking.
    plateaus.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.cost.total_cmp(&b.cost))
            .then_with(|| a.rep.cmp(&b.rep))
    });

    let max_hops = g.n_edges().min(200_000) + 16;
    let mut prefix: Vec<u32> = Vec::new();
    let mut suffix: Vec<u32> = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();

    for cand in plateaus.into_iter().take(MAX_PLATEAU_CANDIDATES) {
        if accepted.len() >= config.count {
            break;
        }
        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        // Skip degenerate tiny single-junction kinks on long routes.
        if facts.distance > 400.0 && cand.plateau_len_m < 15.0 {
            continue;
        }

        // Reconstruct prefix (`src -> ... -> rep`) and suffix (`rep -> ... -> dst`).
        prefix.clear();
        suffix.clear();
        visited.clear();

        let mut cur = cand.rep;
        let mut ok = true;
        while cur != NONE {
            if prefix.len() >= max_hops || !visited.insert(cur) {
                ok = false;
                break;
            }
            prefix.push(cur);
            cur = fwd.parent(cur);
        }
        if !ok || prefix.is_empty() {
            continue;
        }
        prefix.reverse();

        let mut cur = bwd.parent(cand.rep);
        while cur != NONE {
            let next = bwd.parent(cur);
            let same_edge_end = next == NONE && src.edge == dst.edge && prefix.first().copied() == Some(cur);
            if prefix.len() + suffix.len() >= max_hops || (!same_edge_end && !visited.insert(cur)) {
                ok = false;
                break;
            }
            suffix.push(cur);
            cur = next;
        }
        if !ok {
            continue;
        }

        let total_len = prefix.len() + suffix.len();
        let mut des = Vec::with_capacity(total_len);
        let mut chosen_sides = if sided { Vec::with_capacity(total_len) } else { Vec::new() };
        for &s in prefix.iter().chain(&suffix) {
            let (de, side) = decode_state(s);
            des.push(de);
            if sided {
                chosen_sides.push(side);
            }
        }

        let sig = candidate_signature(&des, &chosen_sides);
        if !seen_sigs.insert(sig) {
            continue;
        }

        try_accept_candidate(
            g,
            m,
            car_ends,
            src,
            dst,
            primary,
            facts,
            config,
            detour_guard,
            control,
            budget_rem.saturating_sub(settled),
            search,
            &mut settled,
            des,
            chosen_sides,
            false,
            accepted,
            accepted_edges,
        )?;
    }

    Ok(settled)
}

/// Adds tapered multiplicative corridor penalties on the interior physical
/// edges of `des` into `penalties`, skipping `src.edge` and `dst.edge`.
fn add_corridor_penalties(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, des: &[u32], factor: f32, penalties: &mut HashMap<u32, f32>) {
    let mut total_m = 0.0f64;
    let mut cum: Vec<f64> = Vec::with_capacity(des.len());
    for &de in des {
        let len = f64::from(g.edge_len((de >> 1) as usize));
        cum.push(total_m + len * 0.5);
        total_m += len;
    }
    let mut reader = m.fast_reader();
    for (i, &de) in des.iter().enumerate() {
        let e = de >> 1;
        if e == src.edge || e == dst.edge {
            continue;
        }
        let base_w = reader.weight(de);
        if !base_w.is_finite() || base_w <= 0.0 {
            continue;
        }
        let taper = if total_m > 0.0 && des.len() >= 6 {
            let frac = (cum[i] / total_m).clamp(0.0, 1.0);
            let edge_dist = frac.min(1.0 - frac);
            if edge_dist < 0.10 { (0.25 + 7.5 * edge_dist) as f32 } else { 1.0f32 }
        } else {
            1.0f32
        };
        let add = base_w * factor * taper;
        if !add.is_finite() || add <= 0.0 {
            continue;
        }
        let max_pen = (base_w * MAX_EDGE_PENALTY_FACTOR).min(1e9);
        let entry = penalties.entry(e).or_insert(0.0);
        let next = *entry + add;
        *entry = if next.is_finite() { next.min(max_pen) } else { max_pen };
    }
}

#[allow(clippy::too_many_arguments)]
fn run_penalty_phase<'a, 'g>(
    g: &'g Graph,
    m: &Metric<'g>,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
    detour_guard: &mut DetourGuard<'a, 'g>,
    control: &SearchControl,
    budget_rem: usize,
    search: &mut Search,
    accepted: &mut Vec<Route>,
    accepted_edges: &mut Vec<HashMap<u32, f64>>,
    seen_sigs: &mut HashSet<u64>,
) -> Result<usize, SearchStopped> {
    let mut penalties: HashMap<u32, f32> = HashMap::new();
    let base_factor = ((config.max_stretch - 1.0).clamp(0.15, 0.50) * 1.4) as f32;

    let primary_des: Vec<u32> = primary.pieces.iter().map(|p| p.de).collect();
    add_corridor_penalties(g, m, src, dst, &primary_des, base_factor, &mut penalties);
    for r in accepted.iter() {
        let r_des: Vec<u32> = r.pieces.iter().map(|p| p.de).collect();
        add_corridor_penalties(g, m, src, dst, &r_des, base_factor, &mut penalties);
    }
    if penalties.is_empty() {
        return Ok(0);
    }

    let remaining_slots = config.count - accepted.len();
    let max_iters = (remaining_slots * 3 + 3).min(10);
    let mut settled = 0usize;
    let mut streak = 0usize;
    let mut backoffs = 0usize;

    for _ in 0..max_iters {
        if accepted.len() >= config.count {
            break;
        }
        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        let rem = budget_rem.saturating_sub(settled).min(control.work.remaining());
        if rem == 0 {
            break;
        }

        let penalized_m = m.with_extra_overlay(penalties.iter().map(|(&e, &p)| (e, p)));
        let mut pass_ctrl = control.clone();
        pass_ctrl.max_settled = pass_ctrl.max_settled.min(PENALTY_PASS_CAP).min(rem);
        search.control = pass_ctrl;
        // Penalty passes always penalize edges on the primary corridor, so a
        // zero-touch TT-CCH attempt would deterministically fail and waste
        // search budget.
        let prev_disable_tt = search.disable_turn_tables;
        search.disable_turn_tables = true;
        let found = search.route(g, &penalized_m, src, dst);
        search.disable_turn_tables = prev_disable_tt;
        settled += search.settled;

        if control.is_cancelled() || search.stopped == Some(SearchStopped::Cancelled) {
            return Err(SearchStopped::Cancelled);
        }
        let Some(found) = found else {
            break;
        };

        let sig = candidate_signature(&found.des, &found.sides);
        if !seen_sigs.insert(sig) {
            streak += 1;
            if streak >= 3 {
                break;
            }
            let esc = base_factor * (1.2 + 0.8 * streak as f32);
            add_corridor_penalties(g, m, src, dst, &found.des, esc, &mut penalties);
            continue;
        }

        let touched_penalized = found.des.iter().any(|&de| penalties.contains_key(&(de >> 1)));
        let cand_des = found.des;
        let cand_sides = found.sides;
        let cand_des_copy = cand_des.clone();

        match try_accept_candidate(
            g,
            m,
            car_ends,
            src,
            dst,
            primary,
            facts,
            config,
            detour_guard,
            control,
            budget_rem.saturating_sub(settled),
            search,
            &mut settled,
            cand_des,
            cand_sides,
            true,
            accepted,
            accepted_edges,
        )? {
            CandidateOutcome::Accepted => {
                streak = 0;
                backoffs = 0;
                add_corridor_penalties(g, m, src, dst, &cand_des_copy, base_factor, &mut penalties);
            }
            CandidateOutcome::TooMuchOverlap => {
                streak += 1;
                if streak >= 4 {
                    break;
                }
                let esc = base_factor * (1.0 + 0.6 * streak as f32);
                add_corridor_penalties(g, m, src, dst, &cand_des_copy, esc, &mut penalties);
            }
            CandidateOutcome::OverStretchOrDuration => {
                streak += 1;
                if !touched_penalized {
                    // Penalties may have pushed past a valid partially-overlapping
                    // corridor onto an overly long disjoint detour: halve penalties
                    // up to twice before giving up.
                    if backoffs >= 2 {
                        break;
                    }
                    backoffs += 1;
                    penalties.retain(|_, p| {
                        *p *= 0.5;
                        *p >= 1e-4
                    });
                    if penalties.is_empty() {
                        break;
                    }
                } else {
                    if streak >= 3 {
                        break;
                    }
                    // Steer away from off-primary edges of the overly long candidate
                    // without further over-penalizing the shared primary trunk.
                    let off_primary: Vec<u32> = cand_des_copy.into_iter().filter(|&de| !facts.edge_set.contains(&(de >> 1))).collect();
                    if off_primary.is_empty() {
                        break;
                    }
                    add_corridor_penalties(g, m, src, dst, &off_primary, base_factor, &mut penalties);
                }
            }
            CandidateOutcome::InvalidOrLoop => {
                streak += 1;
                if streak >= 3 {
                    break;
                }
                let off_primary: Vec<u32> = cand_des_copy.into_iter().filter(|&de| !facts.edge_set.contains(&(de >> 1))).collect();
                if off_primary.is_empty() {
                    break;
                }
                add_corridor_penalties(g, m, src, dst, &off_primary, base_factor * 1.5, &mut penalties);
            }
        }
    }

    Ok(settled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Overlay;
    use crate::graph;
    use crate::kinds;
    use crate::search::WorkBudget;
    use crate::test_support::{Network, at};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn add_car_ways(g: &mut Graph, speed: u8) {
        let ways: Vec<car::CarWay> = (0..g.n_ways())
            .map(|_| car::CarWay {
                fwd: speed,
                bwd: speed,
                flags: 0,
                _pad: 0,
            })
            .collect();
        g.car_ways = Box::leak(ways.into_boxed_slice());
    }

    /// Multi-corridor network: shared short stems (0-1 and 2-3) with 4 parallel
    /// middle corridors of increasing lengths between junctions 1 and 2.
    fn four_corridor_graph() -> Graph {
        let nodes = [
            [0, 0],            // 0: start
            [20_000, 0],       // 1: split
            [120_000, 0],      // 2: rejoin
            [140_000, 0],      // 3: end
            [70_000, 18_000],  // 4: north-inner apex (~1.06x middle)
            [70_000, -28_000], // 5: south-inner apex (~1.14x middle)
            [70_000, 42_000],  // 6: north-outer apex (~1.30x middle)
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1); // 0: start stem
        net.edge(1, 2); // 1: straight middle (primary)
        net.edge(2, 3); // 2: end stem
        net.edge(1, 4); // 3: corridor 1a
        net.edge(4, 2); // 4: corridor 1b
        net.edge(1, 5); // 5: corridor 2a
        net.edge(5, 2); // 6: corridor 2b
        net.edge(1, 6); // 7: corridor 3a
        net.edge(6, 2); // 8: corridor 3b
        let mut g = net.build();
        add_car_ways(&mut g, 50);
        g
    }

    /// Single-corridor bridge graph where only one corridor exists between start and end.
    fn single_bridge_graph() -> Graph {
        let nodes = [[0, 0], [30_000, 0], [60_000, 0], [90_000, 0]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1);
        net.edge(1, 2);
        net.edge(2, 3);
        let mut g = net.build();
        add_car_ways(&mut g, 50);
        g
    }

    #[test]
    fn finds_three_distinct_ordered_corridors_across_bike_walk_and_car() {
        let g = four_corridor_graph();
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        let cfg = Config {
            count: 3,
            max_stretch: 1.5,
            max_overlap: 0.75,
            max_extra_duration: None,
        };

        for name in ["direct", "safer", "walk-direct", "walk-chill", "car", "car-fewer-turns"] {
            let p = Params::builtin(name, None).unwrap();
            let m = Metric::new(&g, p);
            let mut search = Search::new(&g);
            let mut fwd = Tree::new(&g);
            let mut bwd = Tree::new(&g);
            let found = search.route(&g, &m, &src, &dst).unwrap();
            let primary = route::assemble(&g, &m, &found, &src, &dst);
            let res = find_alternatives(
                &g,
                &m,
                &src,
                &dst,
                &primary,
                cfg,
                DetourPolicy::from_params(&m.p),
                &SearchControl::default(),
                &mut search,
                &mut fwd,
                &mut bwd,
            )
            .unwrap();
            assert_eq!(res.routes.len(), 3, "{name}: expected 3 distinct corridors, got {}", res.routes.len());

            // Ordered best-first by generalized cost, and mutually distinct within max_overlap.
            for w in res.routes.windows(2) {
                assert!(w[0].weight <= w[1].weight + 1e-4, "{name}: not sorted by weight");
            }
            for (i, r) in res.routes.iter().enumerate() {
                assert!(f64::from(r.weight) <= f64::from(primary.weight) * cfg.max_stretch * (1.0 + 1e-5));
                assert!(r.time <= primary.time * cfg.max_stretch * (1.0 + 1e-5));
                let (d_p, u_p) = compare::route_overlap(&g, &primary, r);
                assert!(d_p <= cfg.max_overlap && u_p <= cfg.max_overlap, "{name}[{i}] overlap vs primary: {d_p}/{u_p}");
                for (j, prev) in res.routes[..i].iter().enumerate() {
                    let (d_a, u_a) = compare::route_overlap(&g, prev, r);
                    assert!(d_a <= cfg.max_overlap && u_a <= cfg.max_overlap, "{name}[{i}] vs [{j}] overlap: {d_a}/{u_a}");
                }
            }
        }
    }

    #[test]
    fn single_corridor_bridge_returns_zero_alternatives_honestly() {
        let g = single_bridge_graph();
        let src = at(&g, 0, 0.2);
        let dst = at(&g, 2, 0.8);
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 2.0,
                max_overlap: 0.95,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(res.routes.is_empty(), "single corridor must return 0 alternatives, got {}", res.routes.len());
    }

    #[test]
    fn junction_snapped_lollipop_loop_is_rejected_on_single_bridge() {
        // Single bridge 0 -> 1 -> 2 with a small 3-edge closed block loop at junction 0 (0-3-4-0)
        // and another at junction 2 (2-5-6-2). Origin is snapped exactly to junction 0 (frac=0.0)
        // and destination to junction 2 (frac=1.0). Neither loop may produce an alternative.
        let nodes = [
            [0, 0],           // 0: src junction
            [50_000, 0],      // 1: bridge midpoint
            [100_000, 0],     // 2: dst junction
            [-5_000, 5_000],  // 3: start loop A
            [-10_000, 0],     // 4: start loop B
            [105_000, 5_000], // 5: end loop A
            [110_000, 0],     // 6: end loop B
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1); // 0
        net.edge(1, 2); // 1
        net.edge(0, 3); // 2
        net.edge(3, 4); // 3
        net.edge(4, 0); // 4
        net.edge(2, 5); // 5
        net.edge(5, 6); // 6
        net.edge(6, 2); // 7
        let g = net.build();

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 1, 1.0);
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 2.0,
                max_overlap: 0.95,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(res.routes.is_empty(), "endpoint lollipop loops must be rejected, got {} alts", res.routes.len());
    }

    #[test]
    fn opposite_direction_departure_on_long_endpoint_edges_is_not_falsely_rejected() {
        // Two long endpoint blocks (edges 0 and 1, each ~1.1 km) connected by two corridors:
        // - Direct east: src (edge 0 @ 0.5) -> node 1 -> node 2 -> dst (edge 1 @ 0.5)
        // - Opposite-direction west loop: src (edge 0 @ 0.5) -> node 0 -> node 4 -> node 3 -> dst (edge 1 @ 0.5)
        // They share ZERO metres of road (0% true overlap!), even though both touch edges 0 and 1.
        let nodes = [
            [0, 0],           // 0: west end of src edge
            [100_000, 0],     // 1: east end of src edge
            [110_000, 0],     // 2: west end of dst edge
            [210_000, 0],     // 3: east end of dst edge
            [105_000, 5_000], // 4: parallel north connector from node 0 to node 3
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1); // 0: src edge (~1110 m)
        net.edge(2, 3); // 1: dst edge (~1110 m)
        net.edge(1, 2); // 2: short center bridge (~110 m)
        net.edge(0, 4); // 3: west-north bypass
        net.edge(4, 3); // 4: north-east bypass
        let g = net.build();

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.25);
        let dst = at(&g, 1, 0.75);
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        // Even with very tight maxOverlap=0.10, the 0%-overlap opposite-direction route must be accepted!
        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 2,
                max_stretch: 2.0,
                max_overlap: 0.10,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(res.routes.len(), 1, "0%-overlap opposite-direction alternative must not be falsely dropped");
        let (dir_ov, undir_ov) = compare::route_overlap(&g, &primary, &res.routes[0]);
        assert!(dir_ov < 0.01 && undir_ov < 0.01, "expected ~0% overlap, got {dir_ov}/{undir_ov}");
    }

    #[test]
    fn same_edge_endpoints_find_parallel_bypass_corridor() {
        // `src` (frac 0.15) and `dst` (frac 0.85) lie on the SAME edge 0 (0 -> 1),
        // with a parallel bypass 0 -> 2 -> 1 slightly longer than the direct segment.
        let nodes = [
            [0, 0],          // 0
            [100_000, 0],    // 1
            [50_000, 5_000], // 2: bypass apex
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1); // 0: shared src/dst edge
        net.edge(0, 2); // 1: bypass a
        net.edge(2, 1); // 2: bypass b
        let g = net.build();

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.15);
        let dst = at(&g, 0, 0.85);
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);
        assert_eq!(primary.pieces.len(), 1);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 2,
                max_stretch: 2.0,
                max_overlap: 0.25,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(res.routes.len(), 1, "same-edge trip should find the parallel bypass corridor");
        let (dir_ov, undir_ov) = compare::route_overlap(&g, &primary, &res.routes[0]);
        assert!(
            dir_ov < 0.01 && undir_ov < 0.01,
            "expected disjoint sub-intervals (0% overlap), got {dir_ov}/{undir_ov}"
        );
    }

    #[test]
    fn sided_walk_absent_side_does_not_poison_valid_opposite_side_via_seen_sigs() {
        // Primary: quiet middle street (1->2). Alternative corridor: busy street (1->4->2)
        // whose left side has NO sidewalk (`absent_side_factor = 1.5`) and whose right side
        // has an attached sidewalk (`factor = 1.0`). Under a tight `max_stretch`, ONLY the
        // attached side fits while the absent side exceeds `max_stretch`.
        let nodes = [
            [0, 0],          // 0
            [20_000, 0],     // 1
            [120_000, 0],    // 2
            [140_000, 0],    // 3
            [70_000, 6_000], // 4: slight north bow
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.level = kinds::QUIET;
        net.edge(1, 2).way.level = kinds::QUIET;
        net.edge(2, 3).way.level = kinds::QUIET;
        for (u, v) in [(1, 4), (4, 2)] {
            let e = net.edge(u, v);
            e.way.road_class = kinds::RoadClass::Tertiary as u8;
            e.way.level = kinds::MODERATE;
            e.way.flags = graph::W_FOOT | graph::W_BIKE;
        }
        let g = net.build();

        // Mark physical left side (side 0) absent on ways 3 & 4 (edges 3 & 4), right side attached.
        let mut way_facts = vec![0u8; g.n_ways()];
        for e in [3usize, 4usize] {
            let way = g.edge_way(e) as usize;
            // bits 0..2 = physical left (ABSENT=2), bits 2..4 = physical right (ATTACHED=1).
            way_facts[way] = sides::ABSENT | (sides::ATTACHED << 2);
        }
        let mut p = Params::builtin("walk-direct", None).unwrap();
        p.sides = true;
        p.absent_side_factor = 1.5;
        let m = Metric::new(&g, p).with_side_source(Arc::new(sides::Facts { ways: way_facts }));

        let mut src = at(&g, 0, 0.1);
        src.original = Some([src.point[0], src.point[1] - 0.00005]); // 5 m south (off-centerline)
        let mut dst = at(&g, 2, 0.9);
        dst.original = Some([dst.point[0], dst.point[1] - 0.00005]);

        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        // Tight max_stretch=1.25: attached-side corridor (~1.01x) fits, absent-side (~1.42x) does not.
        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 2,
                max_stretch: 1.25,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(
            res.routes.len(),
            1,
            "attached-side corridor must be accepted without being poisoned by absent side"
        );
        // Verify chosen sides on edges 3 & 4 use RIGHT (attached), not LEFT (absent).
        for (piece, &side) in res.routes[0].pieces.iter().zip(&res.routes[0].sides) {
            if matches!(piece.de >> 1, 3 | 4) {
                assert_eq!(side, sides::RIGHT, "must pick attached RIGHT side on moderate street");
            }
        }
    }

    #[test]
    fn safer_detour_cap_enforced_on_uncapped_near_cap_and_capped_retry_legs() {
        // Direct road (1 -> 2, 1000 m, busy primary so Safer hates it) vs:
        // - Quiet inner corridor (1 -> 4 -> 2, ~1800 m <= 2.0x Direct): valid under Safer's 2.0x cap
        // - Quiet outer corridor (1 -> 5 -> 2, ~2300 m > 2.0x Direct): within 1.35x of 1800 m primary
        //   (2300 / 1800 = 1.28x!) YET violates Safer's `detour_cap = 2.0` against 1000 m Direct!
        let nodes = [
            [0, 0],             // 0: start
            [10_000, 0],        // 1: split
            [110_000, 0],       // 2: rejoin (Direct middle = ~1110 m)
            [120_000, 0],       // 3: end (total Direct = ~1330 m, 2.0x cap = ~2660 m)
            [60_000, 80_000],   // 4: inner quiet apex (total ~2280 m <= 2660 m)
            [60_000, -110_000], // 5: outer quiet apex (total ~2900 m > 2660 m, yet 1.27x inner!)
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.level = kinds::QUIET;
        {
            let e = net.edge(1, 2);
            e.way.road_class = kinds::RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.maxspeed_fwd = 60.0;
            e.way.maxspeed_bwd = 60.0;
        }
        net.edge(2, 3).way.level = kinds::QUIET;
        for (u, v) in [(1, 4), (4, 2), (1, 5), (5, 2)] {
            let e = net.edge(u, v);
            e.way.road_class = kinds::RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
        }
        let g = net.build();

        let src = at(&g, 0, 0.0);
        let dst = at(&g, 2, 1.0);
        let p = Params::builtin("safer", None).unwrap();
        assert_eq!(p.detour_cap, 2.0);
        let m = Metric::new(&g, p.clone());
        let dm = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);

        let direct_dist = route::assemble(&g, &dm, &search.route(&g, &dm, &src, &dst).unwrap(), &src, &dst).distance;
        assert!(direct_dist < 1400.0, "Direct must take the 1335 m arterial, got {direct_dist}");
        let cap_limit = plan::detour_limit(&p, direct_dist);

        // Case 1: Uncapped primary (inner quiet route ~2320 m <= ~2670 m cap), lazy Direct check in alternatives.
        let (primary, retry_m, precomputed_limit) = plan::capped_single_with_limit(
            &mut search,
            &g,
            &m,
            &src,
            &dst,
            |rp| Box::new(Metric::lazy(&g, rp)),
            |s, rm| s.route(&g, rm, &src, &dst),
        )
        .unwrap();
        assert!(retry_m.is_none(), "Case 1 primary should fit without retry");
        assert!(primary.distance > 2000.0 && primary.distance <= cap_limit + 1e-6);
        let active_m = retry_m.as_deref().unwrap_or(&m);

        let res = find_alternatives(
            &g,
            active_m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 1.5,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy {
                detour_cap: p.detour_cap,
                detour_extra_m: p.detour_extra_m,
                limit_m: precomputed_limit,
                direct_metric: None,
            },
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        for alt in &res.routes {
            assert!(
                alt.distance <= cap_limit + 1e-6,
                "alternative distance {:.1} violated Safer detour_cap limit {:.1}",
                alt.distance,
                cap_limit
            );
        }

        // Case 2: Capped-primary retry leg (tighter `detour_extra_m = 500.0` triggers retry rung
        // where `retry_m.p.detour_cap == 0.0`, while original `p.detour_cap` must still cap alts!).
        let mut p_tight = p.clone();
        p_tight.detour_extra_m = 500.0;
        let tight_limit = plan::detour_limit(&p_tight, direct_dist);
        let m_tight = Metric::new(&g, p_tight.clone());
        let (prim2, retry2, limit2) = plan::capped_single_with_limit(
            &mut search,
            &g,
            &m_tight,
            &src,
            &dst,
            |rp| Box::new(Metric::lazy(&g, rp)),
            |s, rm| s.route(&g, rm, &src, &dst),
        )
        .unwrap();
        assert!(retry2.is_some(), "expected retry rung when detour_extra_m=500");
        assert!(limit2.is_some(), "capped_single_with_limit must return resolved limit_m");
        let active2 = retry2.as_deref().unwrap();
        assert_eq!(active2.p.detour_cap, 0.0, "retry rung clears detour_cap on its own Params");

        let res2 = find_alternatives(
            &g,
            active2,
            &src,
            &dst,
            &prim2,
            Config {
                count: 3,
                max_stretch: 1.8,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy {
                detour_cap: p_tight.detour_cap,
                detour_extra_m: p_tight.detour_extra_m,
                limit_m: limit2,
                direct_metric: None,
            },
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        for alt in &res2.routes {
            assert!(
                alt.distance <= tight_limit + 1e-6,
                "retry-leg alternative distance {:.1} violated detour_extra_m limit {:.1}",
                alt.distance,
                tight_limit
            );
        }
    }

    #[test]
    fn zero_length_heading_snap_with_tiny_positive_share_forbids_phantom_uturn() {
        // Origin on edge 0 (0 -> 1) at frac = 1.0 - 5e-10 (0 < share <= 1e-9!) heading east (`dir = Some(0)`).
        // Going west via a phantom U-turn onto `de ^ 1` (1 -> 0) and north around 0 -> 3 -> 2 would be a bug;
        // both primary and every alternative must depart eastbound from node 1 without turning back on edge 0.
        let nodes = [
            [0, 0],            // 0
            [50_000, 0],       // 1 (src is 5e-10 shy of node 1, heading east)
            [150_000, 0],      // 2 (dst)
            [50_000, 15_000],  // 3 (north detour from node 0 — only reachable via forbidden phantom U-turn)
            [100_000, 15_000], // 4 (valid eastbound north corridor from node 1)
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1); // 0: src edge
        net.edge(1, 2); // 1: straight east (primary)
        net.edge(0, 3); // 2: west-loop edge (requires U-turn on edge 0)
        net.edge(3, 2); // 3
        net.edge(1, 4); // 4: legal eastbound alternative
        net.edge(4, 2); // 5
        let g = net.build();

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut src = at(&g, 0, 1.0 - 5e-10);
        src.dir = Some(0);
        let dst = at(&g, 1, 0.9);
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 2.0,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(res.routes.len(), 1, "only the legal eastbound alternative should be returned");
        for r in &res.routes {
            assert_eq!(r.pieces[0].de, 0, "must start on forward edge 0");
            assert_ne!(r.pieces[1].de, 1, "must never make a phantom U-turn onto backward edge 0");
        }
    }

    #[test]
    fn strict_stretch_extra_duration_and_overlap_filter_candidates() {
        let g = four_corridor_graph();
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        // Tight max_stretch (1.10) admits only the inner north corridor (~1.06x).
        let tight = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 1.10,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(tight.routes.len(), 1, "expected 1 alt under 1.10x stretch, got {}", tight.routes.len());

        // Zero maxExtraDuration rejects all longer alternatives on Direct.
        let zero_extra = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 2.0,
                max_overlap: 0.75,
                max_extra_duration: Some(0.0),
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(zero_extra.routes.is_empty(), "maxExtraDuration=0 should reject slower corridors");

        // Tight maxOverlap below the shared stem share rejects every corridor sharing both stems.
        let (stem_overlap, _) = compare::route_overlap(&g, &primary, &tight.routes[0]);
        assert!(stem_overlap > 0.10, "expected shared stem overlap > 0.10, got {stem_overlap}");
        let below_stem = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 2.0,
                max_overlap: (stem_overlap - 0.05).max(0.05),
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(below_stem.routes.is_empty(), "overlap below shared stems must return []");
    }

    #[test]
    fn hard_avoid_and_heading_constraints_are_preserved_across_all_alternatives() {
        let g = four_corridor_graph();
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        // Hard-block north-inner corridor (edge 3) and south-inner corridor (edge 5).
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap()).with_overlay(Arc::new(Overlay::with_blocked(vec![], vec![3, 5])));
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 3,
                max_stretch: 1.6,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(res.routes.len(), 1, "only north-outer corridor remains unblocked");
        for r in &res.routes {
            for p in &r.pieces {
                let e = p.de >> 1;
                assert!(e != 3 && e != 5, "alternative entered hard-blocked edge {e}");
            }
        }

        // Heading restriction on src/dst (`dir = Some(0)` forward east only).
        let mut src_h = src;
        src_h.dir = Some(0);
        let mut dst_h = dst;
        dst_h.dir = Some(0);
        let res_h = find_alternatives(
            &g,
            &m,
            &src_h,
            &dst_h,
            &primary,
            Config {
                count: 3,
                max_stretch: 1.6,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert_eq!(res_h.routes.len(), 1);
        assert_eq!(res_h.routes[0].pieces[0].de & 1, 0);
        assert_eq!(res_h.routes[0].pieces.last().unwrap().de & 1, 0);
    }

    #[test]
    fn walk_with_sides_true_generates_valid_sided_alternatives() {
        // Busy straight road flanked by two quiet residential corridors.
        let nodes = [
            [0, 0],            // 0
            [20_000, 0],       // 1
            [120_000, 0],      // 2
            [140_000, 0],      // 3
            [70_000, 20_000],  // 4
            [70_000, -25_000], // 5
        ];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.level = kinds::QUIET;
        {
            let e = net.edge(1, 2);
            e.way.road_class = kinds::RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
            e.way.flags = graph::W_FOOT | graph::W_BIKE;
        }
        net.edge(2, 3).way.level = kinds::QUIET;
        net.edge(1, 4).way.level = kinds::QUIET;
        net.edge(4, 2).way.level = kinds::QUIET;
        net.edge(1, 5).way.level = kinds::QUIET;
        net.edge(5, 2).way.level = kinds::QUIET;
        let g = net.build();

        let p = Params::builtin("walk-chill", None).unwrap();
        assert!(p.sides);
        let m = Metric::new(&g, p);
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config {
                count: 2,
                max_stretch: 1.8,
                max_overlap: 0.75,
                max_extra_duration: None,
            },
            DetourPolicy::from_params(&m.p),
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(!res.routes.is_empty(), "expected sided walk alternative");
        for r in &res.routes {
            assert_eq!(r.sides.len(), r.pieces.len(), "sided walk alternative must populate sides");
        }
    }

    #[test]
    fn cancellation_and_shared_work_budget_are_strictly_honored() {
        let g = four_corridor_graph();
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut search = Search::new(&g);
        let mut fwd = Tree::new(&g);
        let mut bwd = Tree::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);

        // Cancelled control returns Err(SearchStopped::Cancelled) immediately with 0 work.
        let cancelled = SearchControl::default();
        cancelled.cancelled.store(true, Ordering::Relaxed);
        let err = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config::default(),
            DetourPolicy::from_params(&m.p),
            &cancelled,
            &mut search,
            &mut fwd,
            &mut bwd,
        );
        assert!(matches!(err, Err(SearchStopped::Cancelled)));

        // Tight budget is never exceeded.
        let tight = SearchControl {
            work: Arc::new(WorkBudget::new(6)),
            ..SearchControl::default()
        };
        let res = find_alternatives(
            &g,
            &m,
            &src,
            &dst,
            &primary,
            Config::default(),
            DetourPolicy::from_params(&m.p),
            &tight,
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(tight.work.used() <= 6, "budget exceeded: {}", tight.work.used());
        assert!(res.settled <= 6);
    }

    #[test]
    fn penalty_phase_alone_returns_exact_unpenalized_weights_and_durations() {
        let g = four_corridor_graph();
        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let mut search = Search::new(&g);
        let found = search.route(&g, &m, &src, &dst).unwrap();
        let primary = route::assemble(&g, &m, &found, &src, &dst);
        let facts = PrimaryFacts::of(&g, &primary, &src, &dst);
        let mut detour_guard = DetourGuard::new(DetourPolicy::from_params(&m.p), haversine(src.point, dst.point));

        let mut accepted = Vec::new();
        let mut accepted_edges = vec![route_interior_edge_lengths(&primary, &src, &dst)];
        let mut seen_sigs = HashSet::from([facts.sig]);
        let cfg = Config {
            count: 3,
            max_stretch: 1.5,
            max_overlap: 0.75,
            max_extra_duration: None,
        };
        run_penalty_phase(
            &g,
            &m,
            None,
            &src,
            &dst,
            &primary,
            &facts,
            cfg,
            &mut detour_guard,
            &SearchControl::default(),
            100_000,
            &mut search,
            &mut accepted,
            &mut accepted_edges,
            &mut seen_sigs,
        )
        .unwrap();
        assert_eq!(accepted.len(), 3, "penalty phase should find all 3 distinct corridors");
        for r in &accepted {
            let des: Vec<u32> = r.pieces.iter().map(|p| p.de).collect();
            let eval = evaluate_true_found(&g, &m, None, &src, &dst, des, r.sides.clone()).unwrap();
            assert!((r.weight - eval.weight).abs() < 1e-4, "weight must match true unpenalized metric");
            let reassembled = route::assemble(&g, &m, &eval, &src, &dst);
            assert!((r.time - reassembled.time).abs() < 1e-6, "duration must match true unpenalized metric");
        }
    }

    #[test]
    fn via_way_turn_bans_are_never_violated_by_alternatives() {
        let mut g = four_corridor_graph();
        // Edge 0 = (0->1) [de 0], Edge 3 = (1->4) [de 6], Edge 4 = (4->2) [de 8].
        // Ban sequence [0, 6, 8] (north-inner corridor) for both bike and car.
        let bike_ex = crate::via_bans::expand(&[vec![0, 6, 8]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let car_ex = crate::via_bans::expand(&[vec![0, 6, 8]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let mut flags = g.node_flags.to_vec();
        for &v in &bike_ex.junctions {
            flags[v as usize] |= u32::from(kinds::N_VIA_BAN);
        }
        for &v in &car_ex.junctions {
            flags[v as usize] |= u32::from(kinds::N_CAR_BAN);
        }
        g.node_flags = Box::leak(flags.into_boxed_slice());
        g.via_states = Box::leak(bike_ex.states.into_boxed_slice());
        g.via_turns = Box::leak(bike_ex.turns.into_boxed_slice());
        g.via_back = Box::leak(bike_ex.back.into_boxed_slice());
        g.via_clones = Box::leak(bike_ex.clones.into_boxed_slice());
        g.car_via_states = Box::leak(car_ex.states.into_boxed_slice());
        g.car_via_turns = Box::leak(car_ex.turns.into_boxed_slice());
        g.car_via_back = Box::leak(car_ex.back.into_boxed_slice());
        g.car_via_clones = Box::leak(car_ex.clones.into_boxed_slice());

        let src = at(&g, 0, 0.1);
        let dst = at(&g, 2, 0.9);
        for name in ["direct", "car"] {
            let m = Metric::new(&g, Params::builtin(name, None).unwrap());
            let mut search = Search::new(&g);
            let mut fwd = Tree::new(&g);
            let mut bwd = Tree::new(&g);
            let found = search.route(&g, &m, &src, &dst).unwrap();
            let primary = route::assemble(&g, &m, &found, &src, &dst);
            let res = find_alternatives(
                &g,
                &m,
                &src,
                &dst,
                &primary,
                Config {
                    count: 3,
                    max_stretch: 1.5,
                    max_overlap: 0.75,
                    max_extra_duration: None,
                },
                DetourPolicy::from_params(&m.p),
                &SearchControl::default(),
                &mut search,
                &mut fwd,
                &mut bwd,
            )
            .unwrap();
            // Only south-inner and north-outer remain legal (2 alternatives, never the banned [0, 6, 8]).
            assert_eq!(res.routes.len(), 2, "{name}: expected 2 legal alternatives");
            for r in &res.routes {
                let des: Vec<u32> = r.pieces.iter().map(|p| p.de).collect();
                assert!(!des.windows(3).any(|w| w == [0, 6, 8]), "{name}: alternative violated via-ban: {des:?}");
            }
        }
    }
}
