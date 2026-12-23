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
//! against `max_stretch`, `max_extra_duration`, and `max_overlap` (against
//! both the primary route and every earlier accepted alternative).

use crate::car;
use crate::compare;
use crate::cost::Metric;
use crate::geo::haversine;
use crate::graph::{Graph, NONE};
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

/// Output of [`find_alternatives`]: accepted routes ordered best-first plus
/// total directions settled across all alternative searches.
pub struct AlternativesResult {
    pub routes: Vec<Route>,
    pub settled: usize,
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
    fn of(g: &Graph, primary: &Route) -> Self {
        let mut edge_counts: HashMap<u32, usize> = HashMap::with_capacity(primary.pieces.len());
        let mut edge_set: HashSet<u32> = HashSet::with_capacity(primary.pieces.len());
        let mut junction_counts: HashMap<u32, usize> = HashMap::with_capacity(primary.pieces.len());
        let mut reversals: HashSet<(u32, u32)> = HashSet::new();
        let active: Vec<u32> = primary.pieces.iter().filter(|p| p.len >= 0.01).map(|p| p.de).collect();
        for &de in &active {
            let e = de >> 1;
            *edge_counts.entry(e).or_insert(0) += 1;
            edge_set.insert(e);
        }
        for w in active.windows(2) {
            if w[1] == w[0] ^ 1 {
                reversals.insert((w[0], w[1]));
            }
            *junction_counts.entry(g.head(w[0])).or_insert(0) += 1;
        }
        let des: Vec<u32> = primary.pieces.iter().map(|p| p.de).collect();
        Self {
            weight: f64::from(primary.weight),
            time: primary.time,
            time_tenth: tenth(primary.time),
            distance: primary.distance,
            edge_counts,
            edge_set,
            junction_counts,
            reversals,
            sig: des_signature(&des),
        }
    }
}

fn des_signature(des: &[u32]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    des.hash(&mut h);
    h.finish()
}

/// Generates up to `config.count` distinct, high-quality alternative routes
/// from `src` to `dst` under the true unpenalized metric `m`.
///
/// Shares `control.work` with the caller (never exceeding `control.work` or
/// `car::REQUEST_WORK`), propagates `SearchStopped::Cancelled`, and returns
/// honest cardinality (`0..=config.count`) when no further distinct corridor
/// fits within `config` or when the alternative search budget is exhausted.
#[allow(clippy::too_many_arguments)]
pub fn find_alternatives(
    g: &Graph,
    m: &Metric,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    config: Config,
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
    let drive_leg;
    let leg_m = if m.is_car() && m.p.car_turn_per_km > 0.0 {
        drive_leg = m.for_drive_leg(haversine(src.point, dst.point));
        &drive_leg
    } else {
        m
    };
    let car_ends = leg_m.is_car().then(|| car::Ends::of(leg_m, src.edge, dst.edge));
    let facts = PrimaryFacts::of(g, primary);

    let mut accepted: Vec<Route> = Vec::with_capacity(config.count);
    let mut accepted_edges: Vec<HashMap<u32, f64>> = Vec::with_capacity(config.count + 1);
    accepted_edges.push(route_undirected_edge_lengths(primary));
    let mut seen_sigs: HashSet<u64> = HashSet::with_capacity(16);
    seen_sigs.insert(facts.sig);

    let mut alt_settled = 0usize;
    let total_alt_budget = ALT_WORK_CAP.min(control.work.remaining());

    // Phase 1: Bounded bidirectional plateau search (local / city scale).
    let straight_m = haversine(src.point, dst.point);
    if straight_m <= PLATEAU_MAX_STRAIGHT_M && total_alt_budget.saturating_sub(alt_settled) >= 4 {
        let phase1_settled = run_plateau_phase(
            g,
            leg_m,
            car_ends.as_ref(),
            src,
            dst,
            primary,
            &facts,
            config,
            control,
            total_alt_budget.saturating_sub(alt_settled),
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

fn route_undirected_edge_lengths(r: &Route) -> HashMap<u32, f64> {
    let mut map = HashMap::with_capacity(r.pieces.len());
    for p in &r.pieces {
        if p.len >= 0.01 {
            *map.entry(p.de >> 1).or_insert(0.0) += p.len;
        }
    }
    map
}

fn fast_undirected_overlap(g: &Graph, des: &[u32], src: &Snap, dst: &Snap, existing: &HashMap<u32, f64>, existing_dist: f64) -> f64 {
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
        if let Some(&other_len) = existing.get(&e) {
            shared += len.min(other_len);
        }
    }
    let denom = cand_dist.max(existing_dist);
    if denom > 0.0 { (shared / denom).clamp(0.0, 1.0) } else { 1.0 }
}

/// Checks whether a candidate edge sequence is clean: no spurious immediate
/// U-turns, no repeated undirected edges, and no repeated interior junctions
/// beyond what the primary route itself already requires.
fn is_clean_path(g: &Graph, des: &[u32], src: &Snap, dst: &Snap, facts: &PrimaryFacts) -> bool {
    if des.is_empty() {
        return false;
    }
    let n = des.len();
    // Exclude zero-length junction-snap pieces at start/end (same rule as `route::empty_ends`).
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
        return false;
    }

    let mut edge_counts: HashMap<u32, usize> = HashMap::with_capacity(active.len());
    let mut junction_counts: HashMap<u32, usize> = HashMap::with_capacity(active.len());

    for &de in active {
        let e = de >> 1;
        let c = edge_counts.entry(e).or_insert(0);
        *c += 1;
        if *c > 1 && *c > facts.edge_counts.get(&e).copied().unwrap_or(0) {
            return false;
        }
    }
    for w in active.windows(2) {
        if w[1] == w[0] ^ 1 && !facts.reversals.contains(&(w[0], w[1])) {
            return false;
        }
        let v = g.head(w[0]);
        let c = junction_counts.entry(v).or_insert(0);
        *c += 1;
        if *c > 1 && *c > facts.junction_counts.get(&v).copied().unwrap_or(0) {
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
/// metric `m` and appends it to `accepted` if every constraint holds.
#[allow(clippy::too_many_arguments)]
fn try_accept_candidate(
    g: &Graph,
    m: &Metric,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
    des: Vec<u32>,
    chosen_sides: Vec<u8>,
    check_sawtooth: bool,
    accepted: &mut Vec<Route>,
    accepted_edges: &mut Vec<HashMap<u32, f64>>,
) -> CandidateOutcome {
    if !is_clean_path(g, &des, src, dst, facts) {
        return CandidateOutcome::InvalidOrLoop;
    }

    let Some(found) = evaluate_true_found(g, m, car_ends, src, dst, des, chosen_sides) else {
        return CandidateOutcome::InvalidOrLoop;
    };

    // Strict generalized-cost stretch check on the true unpenalized metric.
    if f64::from(found.weight) > facts.weight * config.max_stretch * (1.0 + 1e-6) {
        return CandidateOutcome::OverStretchOrDuration;
    }

    // Fast pre-assembly duration check.
    let (_, est_time) = route::measure(g, m, &found, src, dst);
    if est_time > facts.time * config.max_stretch * 1.02 + 0.5 {
        return CandidateOutcome::OverStretchOrDuration;
    }
    if let Some(max_extra) = config.max_extra_duration
        && est_time - facts.time > max_extra + 2.0
    {
        return CandidateOutcome::OverStretchOrDuration;
    }

    // Fast pre-assembly overlap filter against primary and already-accepted alternatives.
    for (idx, edge_map) in accepted_edges.iter().enumerate() {
        let other_dist = if idx == 0 { facts.distance } else { accepted[idx - 1].distance };
        if fast_undirected_overlap(g, &found.des, src, dst, edge_map, other_dist) > config.max_overlap + 0.08 {
            return CandidateOutcome::TooMuchOverlap;
        }
    }

    // Assemble full true-metric route and enforce exact duration, overlap, and quality checks.
    let route = route::assemble(g, m, &found, src, dst);
    if route.distance < 1.0 || !route.time.is_finite() {
        return CandidateOutcome::InvalidOrLoop;
    }
    if route.time > facts.time * config.max_stretch * (1.0 + 1e-6) {
        return CandidateOutcome::OverStretchOrDuration;
    }
    if let Some(max_extra) = config.max_extra_duration
        && (route.time - facts.time > max_extra + 1e-6 || (tenth(route.time) - facts.time_tenth) > max_extra + 1e-9)
    {
        return CandidateOutcome::OverStretchOrDuration;
    }
    if check_sawtooth && has_sawtooth_wiggles(g, &route, &facts.edge_set) {
        return CandidateOutcome::InvalidOrLoop;
    }

    // Exact overlap check against primary and every earlier accepted alternative,
    // matching `RouteComparison.shared_share` and preventing reverse-street cheating.
    let (dir_p, undir_p) = compare::route_overlap(g, primary, &route);
    if dir_p > config.max_overlap + 1e-9 || undir_p > config.max_overlap + 1e-9 {
        return CandidateOutcome::TooMuchOverlap;
    }
    for prev in accepted.iter() {
        let (dir_a, undir_a) = compare::route_overlap(g, prev, &route);
        if dir_a > config.max_overlap + 1e-9 || undir_a > config.max_overlap + 1e-9 {
            return CandidateOutcome::TooMuchOverlap;
        }
    }

    accepted_edges.push(route_undirected_edge_lengths(&route));
    accepted.push(route);
    CandidateOutcome::Accepted
}

struct Plateau {
    rep: u32,
    cost: f32,
    plateau_len_m: f64,
    score: f64,
}

#[allow(clippy::too_many_arguments)]
fn run_plateau_phase(
    g: &Graph,
    m: &Metric,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
    control: &SearchControl,
    budget_rem: usize,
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
            if prefix.len() + suffix.len() >= max_hops || !visited.insert(cur) {
                ok = false;
                break;
            }
            suffix.push(cur);
            cur = bwd.parent(cur);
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

        let sig = des_signature(&des);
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
            des,
            chosen_sides,
            false,
            accepted,
            accepted_edges,
        );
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
fn run_penalty_phase(
    g: &Graph,
    m: &Metric,
    car_ends: Option<&car::Ends>,
    src: &Snap,
    dst: &Snap,
    primary: &Route,
    facts: &PrimaryFacts,
    config: Config,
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
    let max_iters = (remaining_slots * 3 + 2).min(8);
    let mut settled = 0usize;
    let mut streak = 0usize;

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
        let found = search.route(g, &penalized_m, src, dst);
        settled += search.settled;

        if control.is_cancelled() || search.stopped == Some(SearchStopped::Cancelled) {
            return Err(SearchStopped::Cancelled);
        }
        let Some(found) = found else {
            break;
        };

        let sig = des_signature(&found.des);
        if !seen_sigs.insert(sig) {
            streak += 1;
            if streak >= 2 {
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
            cand_des,
            cand_sides,
            true,
            accepted,
            accepted_edges,
        ) {
            CandidateOutcome::Accepted => {
                streak = 0;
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
                // A route touching zero penalized edges is already optimal outside the
                // penalized corridors: if it exceeds maxStretch, no disjoint route fits.
                if !touched_penalized && accepted.is_empty() {
                    break;
                }
                if streak >= 2 {
                    break;
                }
                add_corridor_penalties(g, m, src, dst, &cand_des_copy, base_factor, &mut penalties);
            }
            CandidateOutcome::InvalidOrLoop => {
                streak += 1;
                if streak >= 3 {
                    break;
                }
                // Steer away from non-primary edges of the rejected kink/loop.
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
    use crate::cost::{Overlay, Params};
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
            let res = find_alternatives(&g, &m, &src, &dst, &primary, cfg, &SearchControl::default(), &mut search, &mut fwd, &mut bwd).unwrap();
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
            &SearchControl::default(),
            &mut search,
            &mut fwd,
            &mut bwd,
        )
        .unwrap();
        assert!(res.routes.is_empty(), "single corridor must return 0 alternatives, got {}", res.routes.len());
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
        let err = find_alternatives(&g, &m, &src, &dst, &primary, Config::default(), &cancelled, &mut search, &mut fwd, &mut bwd);
        assert!(matches!(err, Err(SearchStopped::Cancelled)));

        // Tight budget is never exceeded.
        let tight = SearchControl {
            work: Arc::new(WorkBudget::new(6)),
            ..SearchControl::default()
        };
        let res = find_alternatives(&g, &m, &src, &dst, &primary, Config::default(), &tight, &mut search, &mut fwd, &mut bwd).unwrap();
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
        let facts = PrimaryFacts::of(&g, &primary);

        let mut accepted = Vec::new();
        let mut accepted_edges = vec![route_undirected_edge_lengths(&primary)];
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
