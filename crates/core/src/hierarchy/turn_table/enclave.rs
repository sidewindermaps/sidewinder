//! Exact car `car::Ends` enclave boundary expansion and shortcut-freedom
//! certification for direct Turn-Table CCH queries.
//!
//! When a car query starts and/or ends on a stretch listed in `g.car_ends`,
//! `Search::drive` admits all public directed edges plus the `ends_only`
//! directions belonging to `car::Ends::of(m, src.edge, dst.edge)`.
//!
//! We partition the allowed directed edge set into:
//! - `E_enc`: usable, admitted directions that are `ends_only` or lie on a
//!   stretch in `g.car_ends` belonging to `ends`.
//! - `E_pub_out`: usable public directions NOT on a stretch in `ends`.
//!
//! Because `TurnTable` covers every public direction (`E_pub_out ⊆ P`), a
//! local forward expansion from `src` through `E_enc` to `E_pub_out` and a
//! symmetric backward expansion from `dst` through `E_enc` from `E_pub_out`
//! find the exact optimal route whenever NO optimal path contains a re-entry
//! excursion `p ∈ E_pub_out -> E_enc+ -> q ∈ E_pub_out`.
//!
//! We prove shortcut-freedom soundly before trusting the Turn-Table result:
//! - If the enclave has no public entry or no public exit, or no directed path
//!   inside `E_enc` connects any entry to any exit, re-entry is impossible.
//! - If all boundary junctions satisfy `|V_in ∪ V_out| == 1` (single driveway /
//!   cul-de-sac / parking lot entrance), we verify every public turn pair
//!   `(p, q)` at that junction against `T^*_v(p, q)` (no private excursion can
//!   beat the closed public turn).
//! - If `|V_in ∪ V_out| == 2` (e.g. a two-exit `access=destination` street),
//!   by the pigeonhole principle any path with >= 2 public segments must hit
//!   one of five local boundary-junction conditions (Cases I-IV plus single-
//!   junction `T^*_v`). If all hold, re-entry is provably non-optimal.
//! - If any safety cap is exceeded, a via-ban node sits on a checked boundary
//!   junction, or shortcut-freedom cannot be proven, we return `None` so the
//!   caller falls back cleanly to A*.

use super::{TurnTable, TurnTableRepr, v2, v3};
use crate::car;
use crate::cost::{INF, Metric, MetricReader};
use crate::graph::{Graph, NONE};
use crate::kinds::{N_BLOCKS_CAR, N_CAR_BAN};
use crate::search::{SearchControl, SearchStopped, WorkBatch, portion};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Safety cap on undirected stretches in the opened `car_ends` area(s).
const MAX_ENCLAVE_EDGES: usize = 512;
/// Safety cap on directed enclave edges explored during expansion.
const MAX_ENCLAVE_DIRS: usize = MAX_ENCLAVE_EDGES * 2;
/// Safety cap on forward or backward public boundary seeds passed to TT-CCH.
const MAX_ENCLAVE_SEEDS: usize = 64;
/// Safety cap on Dijkstra pops during each local enclave expansion.
const MAX_ENCLAVE_POPS: usize = 2048;
/// Safety cap on public-graph Dijkstra pops when proving dominance / Case III.
const MAX_PUB_CERT_POPS: usize = 512;
/// Aggregate safety cap on all Dijkstra pops across certification and expansion.
const MAX_TOTAL_ENCLAVE_POPS: usize = 16_384;
/// Safety cap on boundary junctions for general `public_dominates_enclave`.
const MAX_DOM_BOUNDARIES: usize = 16;

/// Rounding margin for proving a lower bound dominates a direct turn cost.
const CERT_EPS: f64 = 1e-4;

/// Result of preparing a car enclave query with `SearchControl` accounting.
pub(crate) enum PrepareResult {
    Ready { plan: EnclavePlan, settled: usize },
    Ineligible { settled: usize },
    Stopped { reason: SearchStopped, settled: usize },
}

enum Abort {
    Ineligible,
    Stopped(SearchStopped),
}

struct Budget<'a> {
    work: WorkBatch<'a>,
    pops: usize,
}

impl<'a> Budget<'a> {
    fn new(control: &'a SearchControl) -> Self {
        Self {
            work: control.batch(),
            pops: 0,
        }
    }

    #[inline]
    fn tick(&mut self) -> Result<(), Abort> {
        if let Some(reason) = self.work.settle(self.pops) {
            return Err(Abort::Stopped(reason));
        }
        self.pops += 1;
        if self.pops > MAX_TOTAL_ENCLAVE_POPS {
            return Err(Abort::Ineligible);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PathNode {
    pub(crate) de: u32,
    pub(crate) parent: u32,
}

/// One public boundary seed discovered by expanding a car enclave (or a raw
/// public snap direction when that end is outside `car_ends`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EnclaveSeed {
    /// Public directed edge (`de ∈ E_pub_out`).
    pub(crate) de: u32,
    /// Junction rank and port in `TurnTable` where this seed sits.
    /// Forward: `(rank[head(de)], port of de^1)`.
    /// Backward: `(rank[tail(de)], port of de)`.
    pub(crate) rank: u32,
    pub(crate) port: u16,
    /// Cost from `src` through the end of `de` (forward), or from the start of
    /// `de` through `dst` (backward).
    pub(crate) seed_cost: f32,
    /// Cost strictly before `de` (forward) or strictly after `de` (backward).
    /// Zero when `enc_node == NONE`.
    pub(crate) ext_cost: f32,
    /// Index into `fwd_arena` / `bwd_arena` for the adjacent enclave directed
    /// edge, or `NONE` when this seed is the snap edge itself.
    pub(crate) enc_node: u32,
}

/// Result of preparing a car query with at least one end in `g.car_ends`.
pub(crate) struct EnclavePlan {
    pub(crate) ends: car::Ends,
    pub(crate) fwd_seeds: Vec<EnclaveSeed>,
    pub(crate) bwd_seeds: Vec<EnclaveSeed>,
    pub(crate) fwd_arena: Vec<PathNode>,
    pub(crate) bwd_arena: Vec<PathNode>,
    pub(crate) same_edge: Option<(f32, u32)>,
    pub(crate) direct_enc: Option<(f32, u32)>,
    pub(crate) single_pub: Option<(f32, usize, usize)>,
}

impl EnclavePlan {
    /// Reconstructs the enclave prefix strictly before `pub_de` (in travel order).
    pub(crate) fn prefix_edges(&self, enc_node: u32, out: &mut Vec<u32>) {
        if enc_node == NONE {
            return;
        }
        let start = out.len();
        let mut cur = enc_node;
        while cur != NONE {
            let n = self.fwd_arena[cur as usize];
            out.push(n.de);
            cur = n.parent;
        }
        out[start..].reverse();
    }

    /// Reconstructs the enclave suffix strictly after `pub_de` (in travel order).
    pub(crate) fn suffix_edges(&self, enc_node: u32, out: &mut Vec<u32>) {
        let mut cur = enc_node;
        while cur != NONE {
            let n = self.bwd_arena[cur as usize];
            out.push(n.de);
            cur = n.parent;
        }
    }
}

#[derive(Clone, Copy)]
struct HeapItem {
    cost: f32,
    de: u32,
    node: u32,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits() && self.de == other.de
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.cost.total_cmp(&self.cost).then_with(|| other.de.cmp(&self.de))
    }
}

#[inline]
fn is_enc_edge(g: &Graph, ends: &car::Ends, e: u32) -> bool {
    car::area_of(g, e).is_some_and(|a| ends.contains(a))
}

#[inline]
fn is_enc_dir(g: &Graph, ends: &car::Ends, de: u32) -> bool {
    is_enc_edge(g, ends, de >> 1) || car::way(g, de).is_some_and(|c| car::ends_only(c, de))
}

#[inline]
fn admitted_weight(g: &Graph, ends: &car::Ends, reader: &mut MetricReader<'_, '_>, de: u32) -> f32 {
    let w = reader.weight(de);
    if w.is_finite() && ends.admits(g, de) { w } else { INF }
}

/// Evaluates `T^*_v[p_port, q_port]` using direct turn cost and `TurnTable`
/// sparse lower-loop overrides (`SWTTCH01`) or embedded hot `T^*_v` / cold
/// compact loops (`SWTTCH02`).
#[inline]
fn closed_turn_at(tt: &TurnTable, g: &Graph, m: &Metric, v: u32, p_in: u32, q_out: u32) -> f32 {
    let r = tt.topology.rank[v as usize];
    match &tt.repr {
        TurnTableRepr::V1(v1) => {
            let mut best = m.turn(p_in, q_out);
            if v1.has_loop(r) {
                let arcs = g.out_arcs(v);
                let p_rev = p_in ^ 1;
                let p_port = arcs.iter().position(|&a| a == p_rev);
                let q_port = arcs.iter().position(|&a| a == q_out);
                if let (Some(pp), Some(qp)) = (p_port, q_port) {
                    let (pp, qp) = (pp as u16, qp as u16);
                    for &le in v1.loops_at(r) {
                        if le.p == pp && le.q == qp && le.w < best {
                            best = le.w;
                        }
                    }
                }
            }
            best
        }
        TurnTableRepr::V2(v2) => {
            let pos = v2.rank_to_pos(r);
            if v2.is_hot(pos) {
                let arcs = g.out_arcs(v);
                let p_rev = p_in ^ 1;
                if let (Some(pp), Some(qp)) = (arcs.iter().position(|&a| a == p_rev), arcs.iter().position(|&a| a == q_out))
                    && let Some(rec) = v2.hot_climb(pos)
                    && pp < rec.deg
                    && qp < rec.deg
                {
                    return rec.t_star[pp * rec.deg + qp];
                }
                m.turn(p_in, q_out)
            } else {
                let mut best = m.turn(p_in, q_out);
                if let Some((n_loops, loops_bytes)) = v2.cold_loops_bytes(pos) {
                    let arcs = g.out_arcs(v);
                    let p_rev = p_in ^ 1;
                    if let (Some(pp), Some(qp)) = (arcs.iter().position(|&a| a == p_rev), arcs.iter().position(|&a| a == q_out))
                        && let Some(w) = v2::find_compact_loop(loops_bytes, n_loops, pp as u16, qp as u16)
                        && w < best
                    {
                        best = w;
                    }
                }
                best
            }
        }
        TurnTableRepr::V3(v3) => {
            let d = m.p.distance_influence;
            if !v3.spec().contains(d) {
                return m.turn(p_in, q_out);
            }
            let Some(pos) = v3.rank_to_pos_checked(r) else {
                return m.turn(p_in, q_out);
            };
            let arcs = g.out_arcs(v);
            let p_rev = p_in ^ 1;
            let (Some(pp), Some(qp)) = (arcs.iter().position(|&a| a == p_rev), arcs.iter().position(|&a| a == q_out)) else {
                return m.turn(p_in, q_out);
            };
            if v3.is_hot(pos) {
                if let Some(rec) = v3.hot_climb(pos)
                    && pp < rec.deg
                    && qp < rec.deg
                {
                    let mut best = rec.t_raw[pp * rec.deg + qp];
                    if let Some(lsegs) = rec.find_loop_segs(pp as u16, qp as u16) {
                        let (w, _) = v3::eval_entry_at(lsegs, d);
                        if w < best {
                            best = w;
                        }
                    }
                    return best;
                }
                m.turn(p_in, q_out)
            } else {
                let mut best = m.turn(p_in, q_out);
                if v3.record_has_loops(pos) {
                    let mut cbuf = v3::ColdClimbBufV3::default();
                    if let Some(rec) = v3.cold_climb(pos, &mut cbuf)
                        && let Some(l) = rec.loops.iter().find(|l| usize::from(l.p) == pp && usize::from(l.q) == qp)
                    {
                        let s0 = l.seg_start as usize;
                        let s1 = s0 + usize::from(l.seg_len);
                        let (w, _) = v3::eval_entry_at(&rec.loop_segs[s0..s1], d);
                        if w < best {
                            best = w;
                        }
                    }
                }
                best
            }
        }
    }
}

/// Checks whether a car query starting on `src` and/or ending on `dst` inside
/// `g.car_ends` can be answered soundly by `TurnTable`, returning the expanded
/// boundary seeds and direct candidates, `Ineligible` to fall back to A*, or
/// `Stopped` if `control` cancels or exhausts the work budget.
pub(crate) fn prepare(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    src: &crate::search::Snap,
    dst: &crate::search::Snap,
    control: &SearchControl,
) -> PrepareResult {
    let mut budget = Budget::new(control);
    match prepare_inner(tt, g, m, reader, src, dst, &mut budget) {
        Ok(plan) => PrepareResult::Ready { plan, settled: budget.pops },
        Err(Abort::Ineligible) => PrepareResult::Ineligible { settled: budget.pops },
        Err(Abort::Stopped(reason)) => PrepareResult::Stopped { reason, settled: budget.pops },
    }
}

fn prepare_inner(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    src: &crate::search::Snap,
    dst: &crate::search::Snap,
    budget: &mut Budget<'_>,
) -> Result<EnclavePlan, Abort> {
    let src_area = car::area_of(g, src.edge);
    let dst_area = car::area_of(g, dst.edge);
    debug_assert!(src_area.is_some() || dst_area.is_some());

    // A public end inside a one-way public pocket can still unlock extra areas
    // via `car::shut_in`; require full `Ends::of == Ends::at` so no extra area
    // goes uncertified.
    let ends = car::Ends::at(g, src.edge, dst.edge);
    if car::Ends::of(m, src.edge, dst.edge) != ends {
        return Err(Abort::Ineligible);
    }

    // Collect the opened enclave edge component(s) and certify shortcut-freedom
    // independently per connected component before running expansion.
    let components = collect_enclave_components(g, &ends, src.edge, dst.edge).ok_or(Abort::Ineligible)?;
    for comp in &components {
        let src_in_c = comp.contains(&src.edge);
        let dst_in_c = comp.contains(&dst.edge);
        if !certify_no_reentry(tt, g, m, reader, &ends, comp, src_in_c, dst_in_c, budget)? {
            return Err(Abort::Ineligible);
        }
    }

    let sf = src.edge * 2;
    let sb = sf + 1;

    let mut same_edge: Option<(f32, u32)> = None;
    if src.edge == dst.edge {
        let w_sf = admitted_weight(g, &ends, reader, sf);
        if dst.frac >= src.frac && w_sf.is_finite() {
            same_edge = Some((portion(w_sf, dst.frac - src.frac), sf));
        }
        let w_sb = admitted_weight(g, &ends, reader, sb);
        if dst.frac <= src.frac && w_sb.is_finite() {
            let c = portion(w_sb, src.frac - dst.frac);
            if same_edge.is_none_or(|(b, _)| c < b) {
                same_edge = Some((c, sb));
            }
        }
    }

    let mut fwd_arena = Vec::new();
    let mut bwd_arena = Vec::new();
    let mut direct_enc: Option<(f32, u32)> = None;

    let fwd_seeds = if src_area.is_some() {
        expand_enclave_fwd(tt, g, m, reader, &ends, src, dst, &mut fwd_arena, &mut direct_enc, budget)?
    } else {
        raw_snap_seeds_fwd(tt, g, &ends, reader, src)
    };

    let bwd_seeds = if dst_area.is_some() {
        expand_enclave_bwd(tt, g, m, reader, &ends, dst, &mut bwd_arena, budget)?
    } else {
        raw_snap_seeds_bwd(tt, g, &ends, reader, dst)
    };

    if fwd_seeds.len() > MAX_ENCLAVE_SEEDS || bwd_seeds.len() > MAX_ENCLAVE_SEEDS {
        return Err(Abort::Ineligible);
    }

    // Check single-public-edge bridges (`fwd_seed.de == bwd_seed.de`) because
    // TT-CCH places forward seeds at `head(de)` and backward seeds at `tail(de)`.
    let mut single_pub: Option<(f32, usize, usize)> = None;
    for (fi, fs) in fwd_seeds.iter().enumerate() {
        for (bi, bs) in bwd_seeds.iter().enumerate() {
            if fs.de != bs.de {
                continue;
            }
            if fs.enc_node == NONE && bs.enc_node == NONE {
                // `src.edge == dst.edge`: already evaluated by `same_edge`.
                continue;
            }
            let cand = match (fs.enc_node != NONE, bs.enc_node != NONE) {
                (true, true) => {
                    let w = admitted_weight(g, &ends, reader, fs.de);
                    if !w.is_finite() {
                        continue;
                    }
                    fs.ext_cost + w + bs.ext_cost
                }
                (false, true) => fs.seed_cost + bs.ext_cost,
                (true, false) => fs.ext_cost + bs.seed_cost,
                (false, false) => unreachable!(),
            };
            if cand.is_finite() && single_pub.is_none_or(|(b, _, _)| cand < b) {
                single_pub = Some((cand, fi, bi));
            }
        }
    }

    Ok(EnclavePlan {
        ends,
        fwd_seeds,
        bwd_seeds,
        fwd_arena,
        bwd_arena,
        same_edge,
        direct_enc,
        single_pub,
    })
}

fn raw_snap_seeds_fwd(tt: &TurnTable, g: &Graph, ends: &car::Ends, reader: &mut MetricReader<'_, '_>, src: &crate::search::Snap) -> Vec<EnclaveSeed> {
    let mut out = Vec::with_capacity(2);
    let sf = src.edge * 2;
    let sb = sf + 1;
    for (de, share) in [(sf, 1.0 - src.frac), (sb, src.frac)] {
        let w = admitted_weight(g, ends, reader, de);
        if !w.is_finite() {
            continue;
        }
        let v = g.head(de);
        let Some(port) = g.out_arcs(v).iter().position(|&a| a == de ^ 1) else {
            continue;
        };
        out.push(EnclaveSeed {
            de,
            rank: tt.topology.rank[v as usize],
            port: port as u16,
            seed_cost: portion(w, share),
            ext_cost: 0.0,
            enc_node: NONE,
        });
    }
    out
}

fn raw_snap_seeds_bwd(tt: &TurnTable, g: &Graph, ends: &car::Ends, reader: &mut MetricReader<'_, '_>, dst: &crate::search::Snap) -> Vec<EnclaveSeed> {
    let mut out = Vec::with_capacity(2);
    let tf = dst.edge * 2;
    let tb = tf + 1;
    for (de, share) in [(tf, dst.frac), (tb, 1.0 - dst.frac)] {
        let w = admitted_weight(g, ends, reader, de);
        if !w.is_finite() {
            continue;
        }
        let v = g.tail(de);
        let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
            continue;
        };
        out.push(EnclaveSeed {
            de,
            rank: tt.topology.rank[v as usize],
            port: port as u16,
            seed_cost: portion(w, share),
            ext_cost: 0.0,
            enc_node: NONE,
        });
    }
    out
}

/// Forward bounded Dijkstra from `src` through `E_enc`, recording public
/// boundary exit seeds (`E_pub_out`) and any direct enclave-only arrival at `dst`.
#[allow(clippy::too_many_arguments)]
fn expand_enclave_fwd(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    src: &crate::search::Snap,
    dst: &crate::search::Snap,
    arena: &mut Vec<PathNode>,
    direct_enc: &mut Option<(f32, u32)>,
    budget: &mut Budget<'_>,
) -> Result<Vec<EnclaveSeed>, Abort> {
    let mut dist: HashMap<u32, f32> = HashMap::new();
    let mut pub_best: HashMap<u32, (f32, f32, u32)> = HashMap::new();
    let mut heap = BinaryHeap::new();
    let mut turns = Vec::new();

    let sf = src.edge * 2;
    let sb = sf + 1;
    for (de, share) in [(sf, 1.0 - src.frac), (sb, src.frac)] {
        let w = admitted_weight(g, ends, reader, de);
        if !w.is_finite() {
            continue;
        }
        let cost = portion(w, share);
        let node = arena.len() as u32;
        arena.push(PathNode { de, parent: NONE });
        dist.insert(de, cost);
        heap.push(HeapItem { cost, de, node });
    }

    let mut pops = 0usize;
    while let Some(item) = heap.pop() {
        if dist.get(&item.de).copied().is_none_or(|d| item.cost > d) {
            continue;
        }
        budget.tick()?;
        pops += 1;
        if pops > MAX_ENCLAVE_POPS || dist.len() > MAX_ENCLAVE_DIRS {
            return Err(Abort::Ineligible);
        }

        let v = g.head(item.de);
        m.turns_from(item.de, &mut turns);
        for (&next_de, &t) in g.out_arcs(v).iter().zip(&turns) {
            if !t.is_finite() {
                continue;
            }
            let w = admitted_weight(g, ends, reader, next_de);
            if !w.is_finite() {
                continue;
            }
            let ext_cost = item.cost + t;
            if is_enc_dir(g, ends, next_de) {
                if next_de >> 1 == dst.edge {
                    let share = if next_de & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
                    let arrive = ext_cost + portion(w, share);
                    if arrive.is_finite() && direct_enc.is_none_or(|(b, _)| arrive < b) {
                        let node = arena.len() as u32;
                        arena.push(PathNode {
                            de: next_de,
                            parent: item.node,
                        });
                        *direct_enc = Some((arrive, node));
                    }
                }
                let cand = ext_cost + w;
                if dist.get(&next_de).copied().is_none_or(|d| cand < d) {
                    let node = arena.len() as u32;
                    arena.push(PathNode {
                        de: next_de,
                        parent: item.node,
                    });
                    dist.insert(next_de, cand);
                    heap.push(HeapItem { cost: cand, de: next_de, node });
                }
            } else {
                let seed_cost = ext_cost + w;
                if pub_best.get(&next_de).is_none_or(|&(b, _, _)| seed_cost < b) {
                    pub_best.insert(next_de, (seed_cost, ext_cost, item.node));
                    if pub_best.len() > MAX_ENCLAVE_SEEDS {
                        return Err(Abort::Ineligible);
                    }
                }
            }
        }
    }

    let mut seeds = Vec::with_capacity(pub_best.len());
    for (de, (seed_cost, ext_cost, enc_node)) in pub_best {
        let v = g.head(de);
        let Some(port) = g.out_arcs(v).iter().position(|&a| a == de ^ 1) else {
            continue;
        };
        seeds.push(EnclaveSeed {
            de,
            rank: tt.topology.rank[v as usize],
            port: port as u16,
            seed_cost,
            ext_cost,
            enc_node,
        });
    }
    seeds.sort_unstable_by_key(|s| s.de);
    Ok(seeds)
}

/// Backward bounded Dijkstra from `dst` through `E_enc`, recording public
/// boundary entry seeds (`E_pub_out`).
#[allow(clippy::too_many_arguments)]
fn expand_enclave_bwd(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    dst: &crate::search::Snap,
    arena: &mut Vec<PathNode>,
    budget: &mut Budget<'_>,
) -> Result<Vec<EnclaveSeed>, Abort> {
    let mut dist: HashMap<u32, f32> = HashMap::new();
    let mut pub_best: HashMap<u32, (f32, f32, u32)> = HashMap::new();
    let mut heap = BinaryHeap::new();

    let tf = dst.edge * 2;
    let tb = tf + 1;
    for (de, share) in [(tf, dst.frac), (tb, 1.0 - dst.frac)] {
        let w = admitted_weight(g, ends, reader, de);
        if !w.is_finite() {
            continue;
        }
        let cost = portion(w, share);
        let node = arena.len() as u32;
        arena.push(PathNode { de, parent: NONE });
        dist.insert(de, cost);
        heap.push(HeapItem { cost, de, node });
    }

    let mut pops = 0usize;
    while let Some(item) = heap.pop() {
        if dist.get(&item.de).copied().is_none_or(|d| item.cost > d) {
            continue;
        }
        budget.tick()?;
        pops += 1;
        if pops > MAX_ENCLAVE_POPS || dist.len() > MAX_ENCLAVE_DIRS {
            return Err(Abort::Ineligible);
        }

        let v = g.tail(item.de);
        for &arc in g.out_arcs(v) {
            let prev_de = arc ^ 1;
            let t = m.turn(prev_de, item.de);
            if !t.is_finite() {
                continue;
            }
            let w = admitted_weight(g, ends, reader, prev_de);
            if !w.is_finite() {
                continue;
            }
            let ext_cost = t + item.cost;
            if is_enc_dir(g, ends, prev_de) {
                let cand = w + ext_cost;
                if dist.get(&prev_de).copied().is_none_or(|d| cand < d) {
                    let node = arena.len() as u32;
                    arena.push(PathNode {
                        de: prev_de,
                        parent: item.node,
                    });
                    dist.insert(prev_de, cand);
                    heap.push(HeapItem { cost: cand, de: prev_de, node });
                }
            } else {
                let seed_cost = w + ext_cost;
                if pub_best.get(&prev_de).is_none_or(|&(b, _, _)| seed_cost < b) {
                    pub_best.insert(prev_de, (seed_cost, ext_cost, item.node));
                    if pub_best.len() > MAX_ENCLAVE_SEEDS {
                        return Err(Abort::Ineligible);
                    }
                }
            }
        }
    }

    let mut seeds = Vec::with_capacity(pub_best.len());
    for (de, (seed_cost, ext_cost, enc_node)) in pub_best {
        let v = g.tail(de);
        let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
            continue;
        };
        seeds.push(EnclaveSeed {
            de,
            rank: tt.topology.rank[v as usize],
            port: port as u16,
            seed_cost,
            ext_cost,
            enc_node,
        });
    }
    seeds.sort_unstable_by_key(|s| s.de);
    Ok(seeds)
}

/// Collects undirected connected components of stretches belonging to the
/// opened `car_ends` area(s) of `src_edge` and `dst_edge`, matching the build's
/// connected-component construction (`N_BLOCKS_CAR` splits components).
///
/// Certifying each component independently avoids false cross-component
/// rejections for trips between two separate driveways (`priv A -> pub -> priv B`).
fn collect_enclave_components(g: &Graph, ends: &car::Ends, src_edge: u32, dst_edge: u32) -> Option<Vec<Vec<u32>>> {
    // Since `Ends` only exposes `contains(area)`, if `shut_in` could have opened
    // a disconnected area, bail out unless `ends == Ends::at(g, src, dst)`.
    if car::Ends::at(g, src_edge, dst_edge) != *ends {
        return None;
    }
    let mut global_seen: HashSet<u32> = HashSet::new();
    let mut components: Vec<Vec<u32>> = Vec::new();
    for start in [src_edge, dst_edge] {
        if !is_enc_edge(g, ends, start) || !global_seen.insert(start) {
            continue;
        }
        let mut comp = vec![start];
        let mut idx = 0usize;
        while idx < comp.len() {
            if global_seen.len() > MAX_ENCLAVE_EDGES {
                return None;
            }
            let e = comp[idx];
            idx += 1;
            for v in [g.head(e * 2), g.tail(e * 2)] {
                if g.node_flags[v as usize] & u32::from(N_BLOCKS_CAR) != 0 {
                    continue;
                }
                for &arc in g.out_arcs(v) {
                    let ne = arc >> 1;
                    if is_enc_edge(g, ends, ne) && global_seen.insert(ne) {
                        comp.push(ne);
                        if global_seen.len() > MAX_ENCLAVE_EDGES {
                            return None;
                        }
                    }
                }
            }
        }
        components.push(comp);
    }
    Some(components)
}

/// Computes shortest costs inside `E_enc` in `f64` starting right after
/// entering `start_de` (i.e. including `w(start_de)`) to the head of every
/// reachable exit direction `e_out`.
fn enclave_dists_from(
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    start_de: u32,
    budget: &mut Budget<'_>,
) -> Result<HashMap<u32, f64>, Abort> {
    let w0 = f64::from(admitted_weight(g, ends, reader, start_de));
    if !w0.is_finite() {
        return Ok(HashMap::new());
    }
    let mut dist: HashMap<u32, f64> = HashMap::new();
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    // Use `f64::to_bits()` only for nonnegative floats (monotone with `total_cmp`).
    dist.insert(start_de, w0);
    heap.push((Reverse(w0.max(0.0).to_bits()), start_de));
    let mut turns = Vec::new();
    let mut pops = 0usize;
    while let Some((Reverse(bits), de)) = heap.pop() {
        let d = f64::from_bits(bits);
        if dist.get(&de).copied().is_none_or(|cur| d > cur) {
            continue;
        }
        budget.tick()?;
        pops += 1;
        if pops > MAX_ENCLAVE_POPS || dist.len() > MAX_ENCLAVE_DIRS {
            return Err(Abort::Ineligible);
        }
        let v = g.head(de);
        m.turns_from(de, &mut turns);
        for (&next_de, &t) in g.out_arcs(v).iter().zip(&turns) {
            if !t.is_finite() || !is_enc_dir(g, ends, next_de) {
                continue;
            }
            let w = admitted_weight(g, ends, reader, next_de);
            if !w.is_finite() {
                continue;
            }
            let cand = d + f64::from(t) + f64::from(w);
            if dist.get(&next_de).copied().is_none_or(|cur| cand < cur) {
                dist.insert(next_de, cand);
                heap.push((Reverse(cand.max(0.0).to_bits()), next_de));
            }
        }
    }
    Ok(dist)
}

#[derive(Default)]
struct Boundary {
    /// Public incoming directed edges `p ∈ E_pub_out` with a legal turn into some `e_in ∈ E_enc` at `v`.
    pub_in: Vec<u32>,
    /// Public outgoing directed edges `q ∈ E_pub_out` with a legal turn from some `e_out ∈ E_enc` at `v`.
    pub_out: Vec<u32>,
    /// Enclave outgoing directed edges `e_in ∈ E_enc` reachable from some `p ∈ pub_in`.
    enc_in: Vec<u32>,
    /// Enclave incoming directed edges `e_out ∈ E_enc` able to reach some `q ∈ pub_out`.
    enc_out: Vec<u32>,
}

/// Proves that no optimal path (ignoring via-bans, which are verified separately
/// on boundary junctions free of `N_CAR_BAN`) can take a re-entry excursion
/// `p ∈ E_pub_out -> E_enc+ -> q ∈ E_pub_out`.
#[allow(clippy::too_many_arguments)]
fn certify_no_reentry(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    enc_edges: &[u32],
    src_in_enc: bool,
    dst_in_enc: bool,
    budget: &mut Budget<'_>,
) -> Result<bool, Abort> {
    let mut nodes_set: HashSet<u32> = HashSet::new();
    for &e in enc_edges {
        nodes_set.insert(g.head(e * 2));
        nodes_set.insert(g.tail(e * 2));
    }

    let mut boundaries: HashMap<u32, Boundary> = HashMap::new();
    for &v in &nodes_set {
        let arcs = g.out_arcs(v);
        let mut pub_in_v = Vec::new();
        let mut pub_out_v = Vec::new();
        let mut enc_in_v = Vec::new();
        let mut enc_out_v = Vec::new();

        for &arc in arcs {
            let in_de = arc ^ 1;
            let out_de = arc;
            if is_enc_dir(g, ends, in_de) {
                if admitted_weight(g, ends, reader, in_de).is_finite() {
                    enc_out_v.push(in_de);
                }
            } else if admitted_weight(g, ends, reader, in_de).is_finite() {
                pub_in_v.push(in_de);
            }
            if is_enc_dir(g, ends, out_de) {
                if admitted_weight(g, ends, reader, out_de).is_finite() {
                    enc_in_v.push(out_de);
                }
            } else if admitted_weight(g, ends, reader, out_de).is_finite() {
                pub_out_v.push(out_de);
            }
        }

        if pub_in_v.is_empty() && pub_out_v.is_empty() {
            continue;
        }

        let mut b = Boundary::default();
        for &p in &pub_in_v {
            if enc_in_v.iter().any(|&e_in| m.turn(p, e_in).is_finite()) {
                b.pub_in.push(p);
            }
        }
        for &e_in in &enc_in_v {
            if b.pub_in.iter().any(|&p| m.turn(p, e_in).is_finite()) {
                b.enc_in.push(e_in);
            }
        }
        for &q in &pub_out_v {
            if enc_out_v.iter().any(|&e_out| m.turn(e_out, q).is_finite()) {
                b.pub_out.push(q);
            }
        }
        for &e_out in &enc_out_v {
            if b.pub_out.iter().any(|&q| m.turn(e_out, q).is_finite()) {
                b.enc_out.push(e_out);
            }
        }
        if !b.pub_in.is_empty() || !b.pub_out.is_empty() {
            boundaries.insert(v, b);
        }
    }

    let v_in: Vec<u32> = boundaries.iter().filter(|(_, b)| !b.pub_in.is_empty()).map(|(&v, _)| v).collect();
    let v_out: Vec<u32> = boundaries.iter().filter(|(_, b)| !b.pub_out.is_empty()).map(|(&v, _)| v).collect();

    // Check A: zero entry or zero exit -> re-entry is impossible.
    if v_in.is_empty() || v_out.is_empty() {
        return Ok(true);
    }

    // Compute internal enclave distances from every `e_in` at every entry junction.
    let mut enc_dists: HashMap<u32, HashMap<u32, f64>> = HashMap::new();
    let mut any_connected = false;
    for &vi in &v_in {
        for &e_in in &boundaries[&vi].enc_in {
            let dmap = enclave_dists_from(g, m, reader, ends, e_in, budget)?;
            if !any_connected {
                for &vo in &v_out {
                    if boundaries[&vo].enc_out.iter().any(|eo| dmap.contains_key(eo)) {
                        any_connected = true;
                        break;
                    }
                }
            }
            enc_dists.insert(e_in, dmap);
        }
    }
    // Check C0: no directed enclave path connects any public entry to any public exit.
    if !any_connected {
        return Ok(true);
    }

    // Multi-edge via-bans at any boundary junction could make a direct public
    // turn legal as a pair yet illegal in context; fall back cleanly.
    if m.has_via_bans() && boundaries.keys().any(|&v| g.node_flags[v as usize] & u32::from(N_CAR_BAN) != 0) {
        return Ok(false);
    }

    // Check B: single boundary junction (`V_in == V_out == {v}`).
    if v_in.len() == 1 && v_out.len() == 1 && v_in[0] == v_out[0] {
        if check_single_junction_no_shortcut(tt, g, m, v_in[0], &boundaries[&v_in[0]], &enc_dists) {
            return Ok(true);
        }
        return public_dominates_enclave(g, m, reader, ends, &boundaries, &enc_dists, budget);
    }

    // Check C: `|V_in ∪ V_out| == 2` (or single-entry / single-exit).
    let v_all: Vec<u32> = boundaries.keys().copied().collect();
    if v_all.len() == 2 {
        let mut ok = true;
        // Theorem 1 at both junctions rules out `v_b == v_c` dips into `E_enc`.
        for &v in &v_all {
            let b = &boundaries[&v];
            if !b.pub_in.is_empty() && !b.pub_out.is_empty() && !check_single_junction_no_shortcut(tt, g, m, v, b, &enc_dists) {
                ok = false;
                break;
            }
        }
        // Check Case I (`v_a == v_c`) when `src` can exit and `v_out` could repeat.
        if ok && src_in_enc && !check_case_i(g, m, &boundaries, &enc_dists, &v_all) {
            ok = false;
        }
        // Check Case II (`v_b == v_d`) when `dst` can be entered and `v_in` could repeat.
        if ok && dst_in_enc && !check_case_ii(g, m, &boundaries, &enc_dists, &v_all) {
            ok = false;
        }
        // Check Case III (`e_out -> P1 -> e_in` cycle at one junction).
        if ok && !check_case_iii(g, m, reader, ends, &boundaries, &v_all, budget)? {
            ok = false;
        }
        // Check Case IV (`v_a == v_d`, only possible when both `src` and `dst` are in `E_enc`).
        if ok && src_in_enc && dst_in_enc && !check_case_iv(g, m, reader, ends, &boundaries, &enc_dists, &v_all) {
            ok = false;
        }
        if ok {
            return Ok(true);
        }
        return public_dominates_enclave(g, m, reader, ends, &boundaries, &enc_dists, budget);
    }

    // Single-entry (with 2+ exits) or single-exit (with 2+ entries).
    if v_in.len() == 1 && !src_in_enc {
        let v = v_in[0];
        let b = &boundaries[&v];
        let ok_junc = b.pub_out.is_empty() || check_single_junction_no_shortcut(tt, g, m, v, b, &enc_dists);
        let ok_ii = !dst_in_enc || check_case_ii(g, m, &boundaries, &enc_dists, &[v]);
        if ok_junc && ok_ii {
            return Ok(true);
        }
    }
    if v_out.len() == 1 && !dst_in_enc {
        let v = v_out[0];
        let b = &boundaries[&v];
        let ok_junc = b.pub_in.is_empty() || check_single_junction_no_shortcut(tt, g, m, v, b, &enc_dists);
        let ok_i = !src_in_enc || check_case_i(g, m, &boundaries, &enc_dists, &[v]);
        if ok_junc && ok_i {
            return Ok(true);
        }
    }

    // General check for 3+ boundary enclaves (or when fast checks fail):
    // prove via tiny bounded public Dijkstra that every `p -> C+ -> q` excursion
    // is dominated by a legal public path `p -> P* -> q`.
    public_dominates_enclave(g, m, reader, ends, &boundaries, &enc_dists, budget)
}

/// Theorem 1 at junction `v`: no excursion `p ∈ pub_in -> E_enc+ -> q ∈ pub_out`
/// may strictly beat the closed public turn `T^*_v(p, q)`.
fn check_single_junction_no_shortcut(tt: &TurnTable, g: &Graph, m: &Metric, v: u32, b: &Boundary, enc_dists: &HashMap<u32, HashMap<u32, f64>>) -> bool {
    for &p in &b.pub_in {
        for &q in &b.pub_out {
            let mut min_enc = f64::INFINITY;
            for &e_in in &b.enc_in {
                let t_in = m.turn(p, e_in);
                if !t_in.is_finite() {
                    continue;
                }
                let dmap = &enc_dists[&e_in];
                for &e_out in &b.enc_out {
                    let Some(&dc) = dmap.get(&e_out) else {
                        continue;
                    };
                    let t_out = m.turn(e_out, q);
                    if !t_out.is_finite() {
                        continue;
                    }
                    let c = f64::from(t_in) + dc + f64::from(t_out);
                    if c < min_enc {
                        min_enc = c;
                    }
                }
            }
            if !min_enc.is_finite() {
                continue;
            }
            let pub_turn = if m.has_via_bans() { m.turn(p, q) } else { closed_turn_at(tt, g, m, v, p, q) };
            if !pub_turn.is_finite() || min_enc < f64::from(pub_turn) + CERT_EPS {
                return false;
            }
        }
    }
    true
}

/// Case I (`v_a == v_c = v`): `e1 -> p1 -> P1 -> e_in -> C_mid -> e2 -> q`
/// cannot beat the direct turn `e1 -> q` at `v`.
fn check_case_i(_g: &Graph, m: &Metric, boundaries: &HashMap<u32, Boundary>, enc_dists: &HashMap<u32, HashMap<u32, f64>>, check_vs: &[u32]) -> bool {
    for &v in check_vs {
        let bv = &boundaries[&v];
        if bv.pub_out.is_empty() || bv.enc_out.is_empty() {
            continue;
        }
        // Minimum cost to leave `v` onto a public road from `e1`, plus minimum
        // enclave entry+traversal cost to arrive at `e2` at `v`.
        for &e2 in &bv.enc_out {
            let mut min_entry_to_e2 = f64::INFINITY;
            for b_any in boundaries.values() {
                for &e_in in &b_any.enc_in {
                    let Some(&dc) = enc_dists[&e_in].get(&e2) else {
                        continue;
                    };
                    let min_tin = b_any.pub_in.iter().map(|&p| f64::from(m.turn(p, e_in))).fold(f64::INFINITY, f64::min);
                    let c = min_tin + dc;
                    if c < min_entry_to_e2 {
                        min_entry_to_e2 = c;
                    }
                }
            }
            if !min_entry_to_e2.is_finite() {
                continue;
            }
            for &e1 in &bv.enc_out {
                if e1 == e2 {
                    continue;
                }
                let min_t_leave = bv.pub_out.iter().map(|&p1| f64::from(m.turn(e1, p1))).fold(f64::INFINITY, f64::min);
                for &q in &bv.pub_out {
                    let t_e2_q = m.turn(e2, q);
                    if !t_e2_q.is_finite() {
                        continue;
                    }
                    let t_e1_q = m.turn(e1, q);
                    let lb = min_t_leave + min_entry_to_e2 + f64::from(t_e2_q);
                    if !t_e1_q.is_finite() || f64::from(t_e1_q) + CERT_EPS > lb {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Case II (`v_b == v_d = v`): `p -> e_in1 -> C_mid -> e_out -> P2 -> p2 -> e_in2`
/// cannot beat the direct turn `p -> e_in2` at `v`.
fn check_case_ii(_g: &Graph, m: &Metric, boundaries: &HashMap<u32, Boundary>, enc_dists: &HashMap<u32, HashMap<u32, f64>>, check_vs: &[u32]) -> bool {
    for &v in check_vs {
        let bv = &boundaries[&v];
        if bv.pub_in.is_empty() || bv.enc_in.is_empty() {
            continue;
        }
        for &e_in1 in &bv.enc_in {
            let mut min_e1_to_exit = f64::INFINITY;
            for b_any in boundaries.values() {
                for &e_out in &b_any.enc_out {
                    let Some(&dc) = enc_dists[&e_in1].get(&e_out) else {
                        continue;
                    };
                    let min_tout = b_any.pub_out.iter().map(|&q| f64::from(m.turn(e_out, q))).fold(f64::INFINITY, f64::min);
                    let c = dc + min_tout;
                    if c < min_e1_to_exit {
                        min_e1_to_exit = c;
                    }
                }
            }
            if !min_e1_to_exit.is_finite() {
                continue;
            }
            for &e_in2 in &bv.enc_in {
                if e_in1 == e_in2 {
                    continue;
                }
                let min_t_reenter = bv.pub_in.iter().map(|&p2| f64::from(m.turn(p2, e_in2))).fold(f64::INFINITY, f64::min);
                for &p in &bv.pub_in {
                    let t_p_e1 = m.turn(p, e_in1);
                    if !t_p_e1.is_finite() {
                        continue;
                    }
                    let t_p_e2 = m.turn(p, e_in2);
                    let lb = f64::from(t_p_e1) + min_e1_to_exit + min_t_reenter;
                    if !t_p_e2.is_finite() || f64::from(t_p_e2) + CERT_EPS > lb {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Case III (`v_a == v_b = v`): `e_out -> q -> ... -> p -> e_in` public cycle
/// at `v` cannot beat the direct turn `e_out -> e_in` inside `E_enc`.
/// When the quick 1-edge lower bound isn't enough (typically a 20 s U-turn at a
/// 2-exit street), verifies via a bounded public Dijkstra from `q` to `pub_in(v)`.
fn check_case_iii(
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    boundaries: &HashMap<u32, Boundary>,
    check_vs: &[u32],
    budget: &mut Budget<'_>,
) -> Result<bool, Abort> {
    for &v in check_vs {
        let bv = &boundaries[&v];
        if bv.pub_in.is_empty() || bv.pub_out.is_empty() {
            continue;
        }
        // Compute tightest `e_out -> pub_in(v)` bound needed per `e_out`.
        let mut need_exact = false;
        let mut max_budget: HashMap<u32, f64> = HashMap::new();
        for &e_out in &bv.enc_out {
            let min_leave = bv
                .pub_out
                .iter()
                .map(|&q| f64::from(m.turn(e_out, q)) + f64::from(admitted_weight(g, ends, reader, q)))
                .fold(f64::INFINITY, f64::min);
            if !min_leave.is_finite() {
                continue;
            }
            for &e_in in &bv.enc_in {
                let min_enter = bv.pub_in.iter().map(|&p| f64::from(m.turn(p, e_in))).fold(f64::INFINITY, f64::min);
                if !min_enter.is_finite() {
                    continue;
                }
                let direct = m.turn(e_out, e_in);
                if !direct.is_finite() {
                    return Ok(false);
                }
                if f64::from(direct) + CERT_EPS > min_leave + min_enter {
                    need_exact = true;
                    let entry = max_budget.entry(e_out).or_insert(0.0);
                    *entry = entry.max(f64::from(direct) + CERT_EPS);
                }
            }
        }
        if !need_exact {
            continue;
        }
        // Run a bounded public Dijkstra from each `q ∈ pub_out(v)` (skipping
        // `E_enc`, NOT `N_CAR_BAN`, since ignoring multi-edge via-bans in a
        // non-existence check is conservatively sound) to prove no public cycle
        // `e_out -> q -> ... -> p -> e_in` beats `m.turn(e_out, e_in)`.
        let pub_in_set: HashSet<u32> = bv.pub_in.iter().copied().collect();
        for (&e_out, &limit) in &max_budget {
            let Some(arrivals) = bounded_public_arrivals(g, m, reader, ends, e_out, &bv.pub_out, &pub_in_set, limit, budget)? else {
                return Ok(false);
            };
            for &e_in in &bv.enc_in {
                let direct = m.turn(e_out, e_in);
                if !direct.is_finite() {
                    return Ok(false);
                }
                for (&p, &dist_to_p) in &arrivals {
                    let t_in = m.turn(p, e_in);
                    if t_in.is_finite() && dist_to_p + f64::from(t_in) < f64::from(direct) + CERT_EPS {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Runs a bounded Dijkstra strictly on public edges (`!is_enc_dir`) starting at
/// `start_de` (cost `0.0` at `head(start_de)`), recording the shortest cost up to
/// finishing each `target ∈ targets` whose total cost is `< limit`.
/// Returns `Ok(None)` if the per-search pop cap is hit before exhausting `< limit`.
#[allow(clippy::too_many_arguments)]
fn bounded_public_arrivals(
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    start_de: u32,
    allowed_first: &[u32],
    targets: &HashSet<u32>,
    limit: f64,
    budget: &mut Budget<'_>,
) -> Result<Option<HashMap<u32, f64>>, Abort> {
    let mut dist: HashMap<u32, f64> = HashMap::new();
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    let mut hits: HashMap<u32, f64> = HashMap::new();
    let mut turns = Vec::new();

    for &first in allowed_first {
        if is_enc_dir(g, ends, first) {
            continue;
        }
        let t = m.turn(start_de, first);
        let w = admitted_weight(g, ends, reader, first);
        if !t.is_finite() || !w.is_finite() {
            continue;
        }
        let c = f64::from(t) + f64::from(w);
        if c >= limit {
            continue;
        }
        if targets.contains(&first) && hits.get(&first).is_none_or(|&b| c < b) {
            hits.insert(first, c);
        }
        if dist.get(&first).is_none_or(|&b| c < b) {
            dist.insert(first, c);
            heap.push((Reverse(c.max(0.0).to_bits()), first));
        }
    }

    let mut pops = 0usize;
    while let Some((Reverse(bits), de)) = heap.pop() {
        let d = f64::from_bits(bits);
        if dist.get(&de).copied().is_none_or(|cur| d > cur) {
            continue;
        }
        if d >= limit {
            break;
        }
        budget.tick()?;
        pops += 1;
        if pops > MAX_PUB_CERT_POPS {
            return Ok(None);
        }
        let v = g.head(de);
        m.turns_from(de, &mut turns);
        for (&next_de, &t) in g.out_arcs(v).iter().zip(&turns) {
            if !t.is_finite() || is_enc_dir(g, ends, next_de) {
                continue;
            }
            let w = admitted_weight(g, ends, reader, next_de);
            if !w.is_finite() {
                continue;
            }
            let c = d + f64::from(t) + f64::from(w);
            if c >= limit {
                continue;
            }
            if targets.contains(&next_de) && hits.get(&next_de).is_none_or(|&b| c < b) {
                hits.insert(next_de, c);
            }
            if dist.get(&next_de).is_none_or(|&b| c < b) {
                dist.insert(next_de, c);
                heap.push((Reverse(c.max(0.0).to_bits()), next_de));
            }
        }
    }
    Ok(Some(hits))
}

/// Proves via bounded public-graph Dijkstra that every enclave excursion
/// `p ∈ pub_in -> E_enc+ -> q ∈ pub_out` is dominated by a legal public path
/// `p -> P* -> q` (never crossing `N_CAR_BAN` nodes when via-bans exist).
fn public_dominates_enclave(
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    boundaries: &HashMap<u32, Boundary>,
    enc_dists: &HashMap<u32, HashMap<u32, f64>>,
    budget: &mut Budget<'_>,
) -> Result<bool, Abort> {
    if boundaries.len() > MAX_DOM_BOUNDARIES {
        return Ok(false);
    }
    let check_ban = m.has_via_bans();
    let mut turns = Vec::new();

    for bi in boundaries.values() {
        for &p in &bi.pub_in {
            // Compute tightest enclave cost from right after `p` to right before each `q`.
            let mut targets: HashMap<u32, f64> = HashMap::new();
            let mut max_need = 0.0f64;
            for bo in boundaries.values() {
                for &q in &bo.pub_out {
                    let mut best_enc = f64::INFINITY;
                    for &e_in in &bi.enc_in {
                        let t_in = m.turn(p, e_in);
                        if !t_in.is_finite() {
                            continue;
                        }
                        let dmap = &enc_dists[&e_in];
                        for &e_out in &bo.enc_out {
                            let Some(&dc) = dmap.get(&e_out) else {
                                continue;
                            };
                            let t_out = m.turn(e_out, q);
                            if !t_out.is_finite() {
                                continue;
                            }
                            let c = f64::from(t_in) + dc + f64::from(t_out);
                            if c < best_enc {
                                best_enc = c;
                            }
                        }
                    }
                    if best_enc.is_finite() {
                        let need = best_enc - CERT_EPS;
                        if need < 0.0 {
                            return Ok(false);
                        }
                        targets.insert(q, need);
                        if need > max_need {
                            max_need = need;
                        }
                    }
                }
            }
            if targets.is_empty() {
                continue;
            }
            // Bounded Dijkstra strictly on public edges starting right after `p`,
            // measuring cost strictly before each target `q`.
            let mut remaining = targets.len();
            let mut dist: HashMap<u32, f64> = HashMap::new();
            let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();

            let v_p = g.head(p);
            m.turns_from(p, &mut turns);
            for (&first, &t) in g.out_arcs(v_p).iter().zip(&turns) {
                if !t.is_finite() || is_enc_dir(g, ends, first) {
                    continue;
                }
                let tf = f64::from(t);
                if let Some(&need) = targets.get(&first)
                    && tf <= need
                {
                    targets.remove(&first);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
                if tf > max_need {
                    continue;
                }
                let w = admitted_weight(g, ends, reader, first);
                if !w.is_finite() {
                    continue;
                }
                let c = tf + f64::from(w);
                if c <= max_need && dist.get(&first).is_none_or(|&b| c < b) {
                    dist.insert(first, c);
                    heap.push((Reverse(c.max(0.0).to_bits()), first));
                }
            }

            let mut pops = 0usize;
            while remaining > 0 {
                let Some((Reverse(bits), de)) = heap.pop() else {
                    break;
                };
                let d = f64::from_bits(bits);
                if dist.get(&de).copied().is_none_or(|cur| d > cur) {
                    continue;
                }
                if d > max_need {
                    break;
                }
                budget.tick()?;
                pops += 1;
                if pops > MAX_PUB_CERT_POPS {
                    return Ok(false);
                }
                let v = g.head(de);
                if check_ban && g.node_flags[v as usize] & u32::from(N_CAR_BAN) != 0 {
                    continue;
                }
                m.turns_from(de, &mut turns);
                for (&next_de, &t) in g.out_arcs(v).iter().zip(&turns) {
                    if !t.is_finite() || is_enc_dir(g, ends, next_de) {
                        continue;
                    }
                    let arrival = d + f64::from(t);
                    if let Some(&need) = targets.get(&next_de)
                        && arrival <= need
                    {
                        targets.remove(&next_de);
                        remaining -= 1;
                        if remaining == 0 {
                            break;
                        }
                    }
                    if arrival > max_need {
                        continue;
                    }
                    let w = admitted_weight(g, ends, reader, next_de);
                    if !w.is_finite() {
                        continue;
                    }
                    let c = arrival + f64::from(w);
                    if c <= max_need && dist.get(&next_de).is_none_or(|&b| c < b) {
                        dist.insert(next_de, c);
                        heap.push((Reverse(c.max(0.0).to_bits()), next_de));
                    }
                }
            }
            if remaining > 0 {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Case IV (`v_a == v_d = v`): `e_out -> P1 -> C_mid -> P2 -> e_in` cannot beat
/// the direct turn `e_out -> e_in` at `v`.
fn check_case_iv(
    g: &Graph,
    m: &Metric,
    reader: &mut MetricReader<'_, '_>,
    ends: &car::Ends,
    boundaries: &HashMap<u32, Boundary>,
    enc_dists: &HashMap<u32, HashMap<u32, f64>>,
    check_vs: &[u32],
) -> bool {
    // Lower bound on any `P1` exit-to-entry `C_mid` traversal.
    let mut min_c_mid = f64::INFINITY;
    for b_in in boundaries.values() {
        for &e_in in &b_in.enc_in {
            let min_tin = b_in.pub_in.iter().map(|&p| f64::from(m.turn(p, e_in))).fold(f64::INFINITY, f64::min);
            for b_out in boundaries.values() {
                for &e_out in &b_out.enc_out {
                    let Some(&dc) = enc_dists[&e_in].get(&e_out) else {
                        continue;
                    };
                    let min_tout = b_out.pub_out.iter().map(|&q| f64::from(m.turn(e_out, q))).fold(f64::INFINITY, f64::min);
                    let c = min_tin + dc + min_tout;
                    if c < min_c_mid {
                        min_c_mid = c;
                    }
                }
            }
        }
    }
    if !min_c_mid.is_finite() {
        return true;
    }
    for &v in check_vs {
        let bv = &boundaries[&v];
        if bv.pub_in.is_empty() || bv.pub_out.is_empty() {
            continue;
        }
        for &e_out in &bv.enc_out {
            let min_leave = bv
                .pub_out
                .iter()
                .map(|&q| f64::from(m.turn(e_out, q)) + f64::from(admitted_weight(g, ends, reader, q)))
                .fold(f64::INFINITY, f64::min);
            if !min_leave.is_finite() {
                continue;
            }
            for &e_in in &bv.enc_in {
                let min_enter = bv
                    .pub_in
                    .iter()
                    .map(|&p| f64::from(admitted_weight(g, ends, reader, p)) + f64::from(m.turn(p, e_in)))
                    .fold(f64::INFINITY, f64::min);
                if !min_enter.is_finite() {
                    continue;
                }
                let direct = m.turn(e_out, e_in);
                let lb = min_leave + min_c_mid + min_enter;
                if !direct.is_finite() || f64::from(direct) + CERT_EPS > lb {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::car::{CAR_ENDS_ONLY, CarWay};
    use crate::cost::Params;
    use crate::hierarchy::{Junctions, junction_hierarchy, turn_table};
    use crate::test_support::Network;
    use std::sync::{Arc, OnceLock};

    #[test]
    fn cert_eps_sign_rejects_ties_and_near_ties() {
        // Single-boundary parking loop 1-3-1 (area 1) meeting public road 0-1-2.
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_990_000, 380_001_000],
        ]);
        net.edge(0, 1); // e0 pub
        net.edge(1, 2); // e1 pub
        net.edge(1, 3); // e2 priv
        let mut g = net.build();
        g.car_ways = Box::leak(
            vec![
                CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 30,
                    bwd: 30,
                    flags: CAR_ENDS_ONLY,
                    _pad: 0,
                },
            ]
            .into_boxed_slice(),
        );
        g.car_ends = Box::leak(vec![[2, 1]].into_boxed_slice());
        let j = Junctions::of(&g);
        let order: Vec<u32> = (0..g.n_nodes() as u32).collect();
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("car", None).unwrap();
        let prof = turn_table::Profile::of(&g, "car", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
        let tt = TurnTable::from_customized(h, down, Arc::new(OnceLock::new()), c);
        let m = Metric::lazy(&g, p);

        // Public straight turn e0_fwd(0) -> e1_fwd(2) at junction 1.
        let p_in = 0u32;
        let q_out = 2u32;
        let e_in = 4u32; // e2_fwd (1->3)
        let e_out = 5u32; // e2_bwd (3->1)
        let pub_t = f64::from(m.turn(p_in, q_out));
        let t_in = f64::from(m.turn(p_in, e_in));
        let t_out = f64::from(m.turn(e_out, q_out));
        let b = Boundary {
            pub_in: vec![p_in],
            pub_out: vec![q_out],
            enc_in: vec![e_in],
            enc_out: vec![e_out],
        };

        let make_dists = |dc: f64| {
            let mut inner = HashMap::new();
            inner.insert(e_out, dc);
            let mut outer = HashMap::new();
            outer.insert(e_in, inner);
            outer
        };

        // Exact tie (`min_enc == pub_t`) must be rejected.
        let tie_dc = pub_t - t_in - t_out;
        assert!(!check_single_junction_no_shortcut(&tt, &g, &m, 1, &b, &make_dists(tie_dc)));
        // Near-tie (`min_enc == pub_t + 0.5 * CERT_EPS`) must be rejected.
        assert!(!check_single_junction_no_shortcut(&tt, &g, &m, 1, &b, &make_dists(tie_dc + 0.5 * CERT_EPS)));
        // Strictly more expensive (`min_enc == pub_t + 2.0 * CERT_EPS`) must pass.
        assert!(check_single_junction_no_shortcut(&tt, &g, &m, 1, &b, &make_dists(tie_dc + 2.0 * CERT_EPS)));
    }
}
