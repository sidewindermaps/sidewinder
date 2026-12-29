//! Direct Turn-Table CCH elimination-tree bidirectional query, zero-overhead
//! lower-triangle witness unpacking, and exact via-ban verification.

use super::super::rank_map::CompactRankMap;
use super::enclave::{EnclavePlan, EnclaveSeed};
use super::prefetch::{
    Coldness, PrefetchScratch, prefetch_climb, prefetch_climb_v2, prefetch_climb_v3, probe_unpack_coldness, probe_unpack_coldness_v2, probe_unpack_coldness_v3,
};
use super::unpack::{
    ShortcutTask, ShortcutTaskV2, ShortcutTaskV3, UnpackCtx, UnpackCtxV2, UnpackCtxV3, UnpackScratch, UnpackTask, public_weight_fast, run_unpack,
    run_unpack_cold, run_unpack_cold_v2, run_unpack_cold_v3, run_unpack_v2, run_unpack_v3,
};
use super::v2::{ColdClimbBuf, ColdClimbView, HotClimbView, V2Data};
use super::v3::format::{ColdClimbBufV3, ColdClimbViewV3, EvalMode, HotClimbFastV3, RelaxSink, V3Data, eval_entry_mode};
use super::{LoopEntry, TurnTable, TurnTableRepr, V1Data, WIDE_PORT, arc_count, unpack_ports};
use crate::car;
use crate::cost::{INF, Metric, MetricReader};
use crate::graph::{Graph, NONE};
use crate::search::{Found, SearchControl, SearchStopped, Snap, portion};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Outcome of attempting a Turn-Table CCH query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Answered directly by Turn-Table CCH (0 via-ban violations).
    Used,
    /// Unpacked optimal 1-junction-turn path violated a multi-edge via-ban;
    /// caller falls back to A*.
    ViaBanFallback,
    /// Query was not eligible for Turn-Table CCH (sides, private ends, missing
    /// table, car_turn_per_km, etc.) or zero-touch verification on an overlaid
    /// or penalty-modified metric touched an affected edge/turn.
    Ineligible,
    /// Car query found no public route; caller checks `car::Ends` / A*.
    NoPublicRoute,
    /// Defensive fallback if unpacking/verification ever detected an anomaly.
    UnpackFallback,
}

/// Result returned by `Query::route`.
pub enum QueryResult {
    /// Provably optimal route found.
    Found(Found),
    /// Provably disconnected on the public network (no route exists).
    NoRoute { settled: usize },
    /// Stopped by cancellation or work budget.
    Stopped { reason: SearchStopped, settled: usize },
    /// Caller must fall back to A* (with reason and nodes settled before fallback).
    Fallback { reason: Outcome, settled: usize },
}

#[derive(Clone, Copy)]
pub(crate) struct FwdParent {
    /// `NONE` for a start seed (`from_out_port` holds 0/1 selecting `sf`/`sb`).
    pub(crate) from_rank: u32,
    pub(crate) w: f32,
    pub(crate) from_in_port: u16,
    pub(crate) from_out_port: u16,
    /// Winning segment index within the `(from_out_port, in_port)` entry (`SWTTCH03`; `0` for V1/V2).
    pub(crate) seg_idx: u16,
}

impl FwdParent {
    pub(crate) const EMPTY: Self = Self {
        from_rank: NONE,
        w: 0.0,
        from_in_port: 0,
        from_out_port: 0,
        seg_idx: 0,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct BwdParent {
    /// `NONE` for an end seed (`to_in_port` holds 0/1 selecting `tf`/`tb`).
    pub(crate) to_rank: u32,
    pub(crate) w: f32,
    pub(crate) to_in_port: u16,
    pub(crate) to_out_port: u16,
    /// Winning segment index within the `(out_port, to_in_port)` entry (`SWTTCH03`; `0` for V1/V2).
    pub(crate) seg_idx: u16,
}

impl BwdParent {
    pub(crate) const EMPTY: Self = Self {
        to_rank: NONE,
        w: 0.0,
        to_in_port: 0,
        to_out_port: 0,
        seg_idx: 0,
    };
}

#[derive(Clone, Copy)]
struct NodeSlot {
    dist_off: u32,
    min_dist: f32,
    deg: u16,
    counted: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ShortcutStep {
    pub(crate) u: u32,
    pub(crate) v: u32,
    pub(crate) out_port: u16,
    pub(crate) in_port: u16,
    pub(crate) w: f32,
    /// Incoming port at `u` before taking `out_port` (for unpacking `T^*_u`).
    pub(crate) turn_in_u: u16,
    /// Outgoing port at `v` after arriving on `in_port` (for unpacking `T^*_v`).
    pub(crate) turn_out_v: u16,
    /// Winning segment index within the `(out_port, in_port)` entry (`SWTTCH03`; `0` for V1/V2).
    pub(crate) seg_idx: u16,
}

/// Retention budget for an idle `Query` workspace before `trim()` shrinks
/// scratch buffers back to their compact baseline.
const QUERY_MAX_BYTES_KEPT: usize = 512 * 1024;

const PACK_OFF_BITS: u32 = 17;
const PACK_OFF_MASK: u32 = (1 << PACK_OFF_BITS) - 1;
const PACK_ID_LIMIT: usize = 1 << (31 - PACK_OFF_BITS);
const PACK_OVERFLOW: u32 = 1 << 31;

#[inline(always)]
fn pack_node_ref(id: usize, dist_off: u32) -> u32 {
    debug_assert!(id < (PACK_OVERFLOW as usize - 1));
    if id < PACK_ID_LIMIT && dist_off <= PACK_OFF_MASK {
        ((id as u32) << PACK_OFF_BITS) | dist_off
    } else {
        PACK_OVERFLOW | (id as u32)
    }
}

#[inline(always)]
fn unpack_node_ref(packed: u32, nodes: &[NodeSlot]) -> (usize, usize) {
    if packed & PACK_OVERFLOW == 0 {
        ((packed >> PACK_OFF_BITS) as usize, (packed & PACK_OFF_MASK) as usize)
    } else {
        let id = (packed & !PACK_OVERFLOW) as usize;
        (id, nodes[id].dist_off as usize)
    }
}

struct DirProgress<'a> {
    best_min: &'a mut f32,
    dirty: bool,
    active: &'a mut usize,
}

struct DirState<P> {
    /// Maps rank -> packed `(id, dist_off)` in `nodes` (`NONE` when untouched).
    slot: CompactRankMap,
    nodes: Vec<NodeSlot>,
    dist: Vec<f32>,
    parent: Vec<P>,
}

impl<P> Default for DirState<P> {
    fn default() -> Self {
        Self {
            slot: CompactRankMap::default(),
            nodes: Vec::new(),
            dist: Vec::new(),
            parent: Vec::new(),
        }
    }
}

impl<P: Copy> DirState<P> {
    fn bytes(&self) -> usize {
        self.slot.bytes()
            + self.nodes.capacity() * std::mem::size_of::<NodeSlot>()
            + self.dist.capacity() * 4
            + self.parent.capacity() * std::mem::size_of::<P>()
    }

    fn clear(&mut self) {
        self.slot.clear();
        self.nodes.clear();
        self.dist.clear();
        self.parent.clear();
    }

    fn trim(&mut self) {
        self.slot.trim();
    }

    #[inline(always)]
    fn ensure(&mut self, r: u32, empty_parent: P, g: &Graph, order: &[u32]) -> (usize, usize) {
        let existing = self.slot.get(r);
        if existing != NONE {
            return unpack_node_ref(existing, &self.nodes);
        }
        self.alloc(r, empty_parent, g, order)
    }

    #[cold]
    #[inline(never)]
    fn alloc(&mut self, r: u32, empty_parent: P, g: &Graph, order: &[u32]) -> (usize, usize) {
        let deg = g.out_arcs(order[r as usize]).len();
        let id = self.nodes.len();
        debug_assert!(self.dist.len() <= u32::MAX as usize);
        let dist_off = self.dist.len() as u32;
        self.slot.insert(r, pack_node_ref(id, dist_off));
        self.nodes.push(NodeSlot {
            dist_off,
            min_dist: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist.resize(self.dist.len() + deg, INF);
        self.parent.resize(self.parent.len() + deg, empty_parent);
        (id, dist_off as usize)
    }

    #[inline(always)]
    fn ensure_with_deg(&mut self, key: u32, deg: usize, empty_parent: P) -> (usize, usize) {
        let existing = self.slot.get(key);
        if existing != NONE {
            return unpack_node_ref(existing, &self.nodes);
        }
        self.alloc_with_deg(key, deg, empty_parent)
    }

    #[inline(always)]
    fn ensure_v2(&mut self, pos: u32, empty_parent: P, v2: &V2Data) -> Option<(usize, usize)> {
        let existing = self.slot.get(pos);
        if existing != NONE {
            return Some(unpack_node_ref(existing, &self.nodes));
        }
        let deg = v2.record_deg(pos)?;
        Some(self.alloc_with_deg(pos, deg, empty_parent))
    }

    #[inline(always)]
    fn ensure_v3(&mut self, pos: u32, empty_parent: P, v3: &V3Data) -> Option<(usize, usize)> {
        let existing = self.slot.get(pos);
        if existing != NONE {
            return Some(unpack_node_ref(existing, &self.nodes));
        }
        let deg = v3.record_deg(pos)?;
        Some(self.alloc_with_deg(pos, deg, empty_parent))
    }

    #[cold]
    #[inline(never)]
    fn alloc_with_deg(&mut self, key: u32, deg: usize, empty_parent: P) -> (usize, usize) {
        let id = self.nodes.len();
        debug_assert!(self.dist.len() <= u32::MAX as usize);
        let dist_off = self.dist.len() as u32;
        self.slot.insert(key, pack_node_ref(id, dist_off));
        self.nodes.push(NodeSlot {
            dist_off,
            min_dist: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist.resize(self.dist.len() + deg, INF);
        self.parent.resize(self.parent.len() + deg, empty_parent);
        (id, dist_off as usize)
    }

    #[inline(always)]
    fn relax_slot(&mut self, y_slot: (usize, usize), port: usize, cand: f32, parent: P, progress: DirProgress<'_>) {
        let (y_id, y_off) = y_slot;
        if cand < self.dist[y_off + port] {
            self.dist[y_off + port] = cand;
            self.parent[y_off + port] = parent;
            let slot = &mut self.nodes[y_id];
            if cand < slot.min_dist {
                slot.min_dist = cand;
                if !progress.dirty && cand < *progress.best_min {
                    *progress.best_min = cand;
                }
            }
            if !slot.counted {
                slot.counted = true;
                *progress.active += 1;
            }
        }
    }

    fn refresh_active_min(&mut self, active: &mut usize, prune_if: impl Fn(f32) -> bool) -> f32 {
        let mut min_d = INF;
        for slot in &mut self.nodes {
            if slot.counted {
                if prune_if(slot.min_dist) {
                    slot.counted = false;
                    *active -= 1;
                } else if slot.min_dist < min_d {
                    min_d = slot.min_dist;
                }
            }
        }
        min_d
    }
}

struct SeedState {
    sf: u32,
    sb: u32,
    tf: u32,
    tb: u32,
    best: f32,
    same_edge_de: Option<u32>,
    chains: [u32; 4],
    fwd_seeds: [u32; 2],
    bwd_seeds: [u32; 2],
    extra_heap: BinaryHeap<Reverse<u32>>,
    last_rank: u32,
    active_f: usize,
    active_b: usize,
}

struct MeetState {
    best: f32,
    same_edge_de: Option<u32>,
    meet: Option<(u32, u16, u16)>,
    active_f: usize,
    active_b: usize,
    min_f: f32,
    min_b: f32,
    min_f_dirty: bool,
    min_b_dirty: bool,
    settled: usize,
}

#[derive(Clone, Copy)]
struct NodeCtx<'a, 'g> {
    tt: &'a TurnTable,
    v1: &'a V1Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
    order: &'a [u32],
    x: u32,
    arcs: &'a [u32],
    loops: &'a [LoopEntry],
    use_mask: bool,
    full_mask: u16,
}

#[derive(Clone, Copy)]
struct SharedTurnPrep {
    share_turns: bool,
    p_mask_b: u16,
    q_mask_b: u16,
    b_done_p_mask: u16,
}

struct FwdStepArgs {
    f_lo: usize,
    b_lo: usize,
    f_min_at_x: f32,
    b_min_at_x: f32,
    b_active: bool,
    can_meet: bool,
    up_lo: usize,
    up_hi: usize,
    prune_b: f32,
}

struct BwdStepArgs {
    b_lo: usize,
    b_min_at_x: f32,
    dn_lo: usize,
    dn_hi: usize,
    prune_f: f32,
}

enum ClimbV3Outcome {
    Ineligible {
        settled: usize,
    },
    Corrupt {
        settled: usize,
    },
    Stopped {
        reason: SearchStopped,
        settled: usize,
    },
    SameEdge {
        de: u32,
        best: f32,
        settled: usize,
    },
    NoRoute {
        settled: usize,
    },
    Meet {
        ends: [u32; 4],
        meet: (u32, u16, u16),
        best: f32,
        settled: usize,
        cold: Coldness,
    },
}

struct UnpackTarget<'a> {
    src: &'a Snap,
    dst: &'a Snap,
    ends: [u32; 4],
    meet: (u32, u16, u16),
    best: f32,
    settled: usize,
    cold: Coldness,
    enclave: Option<&'a EnclavePlan>,
}

struct ArcSlice<'a> {
    ups: &'a [u32],
    lens: &'a [u8],
    ports: &'a [u8],
    weights: &'a [f32],
    long: &'a [[u32; 2]],
    wide: &'a [[u32; 2]],
    arc_lo: usize,
    start_e_idx: usize,
}

#[inline(always)]
fn collect_port_mask<const HI_NIBBLE: bool>(ports: &[u8], wide: &[[u32; 2]], lo: usize, hi: usize, full_mask: u16) -> u16 {
    let mut mask = 0u16;
    if wide.is_empty() {
        for &code in &ports[lo..hi] {
            let port = if HI_NIBBLE { code >> 4 } else { code & 0x0F };
            mask |= 1u16 << port;
            if mask == full_mask {
                break;
            }
        }
    } else {
        for (rel, &code) in ports[lo..hi].iter().enumerate() {
            let port = if code != WIDE_PORT {
                if HI_NIBBLE { code >> 4 } else { code & 0x0F }
            } else {
                let (a, b) = unpack_ports(code, lo + rel, wide);
                (if HI_NIBBLE { a } else { b }) as u8
            };
            mask |= 1u16 << port;
            if mask == full_mask {
                break;
            }
        }
    }
    mask
}

/// Shared upward/downward arc-relaxation loop, monomorphized over `FAST`
/// (empty `long` / `wide` escape tables) with an inline `cnt == 1` fast path.
#[inline(always)]
fn relax_arcs<const FAST: bool>(arcs: ArcSlice<'_>, mut relax_entry: impl FnMut(u32, &mut Option<(usize, usize)>, usize, usize, f32)) {
    let mut e_idx = arcs.start_e_idx;
    for (k, (&y, &cnt_byte)) in arcs.ups.iter().zip(arcs.lens).enumerate() {
        if cnt_byte == 0 {
            continue;
        }
        if FAST && cnt_byte == 1 {
            let c = arcs.ports[e_idx];
            let a = usize::from(c >> 4);
            let b = usize::from(c & 0x0F);
            let mut y_slot = None;
            relax_entry(y, &mut y_slot, a, b, arcs.weights[e_idx]);
            e_idx += 1;
            continue;
        }
        let cnt = if FAST || arcs.long.is_empty() {
            usize::from(cnt_byte)
        } else {
            arc_count(cnt_byte, arcs.arc_lo + k, arcs.long)
        };
        let mut y_slot = None;
        for i in 0..cnt {
            let idx = e_idx + i;
            let (a, b) = if FAST || arcs.wide.is_empty() {
                let c = arcs.ports[idx];
                (usize::from(c >> 4), usize::from(c & 0x0F))
            } else {
                let (a, b) = unpack_ports(arcs.ports[idx], idx, arcs.wide);
                (a as usize, b as usize)
            };
            relax_entry(y, &mut y_slot, a, b, arcs.weights[idx]);
        }
        e_idx += cnt;
    }
}

#[inline]
fn pop_lowest_rank_heap(parent: &[u32], heap: &mut BinaryHeap<Reverse<u32>>, last_rank: &mut u32) -> u32 {
    let x = loop {
        let Some(Reverse(cand)) = heap.pop() else {
            return NONE;
        };
        if cand != *last_rank {
            *last_rank = cand;
            break cand;
        }
    };
    let next_p = parent[x as usize];
    if next_p != NONE {
        heap.push(Reverse(next_p));
    }
    x
}

#[inline]
fn pop_lowest_rank(parent: &[u32], chains: &mut [u32; 4]) -> u32 {
    let x = chains[0].min(chains[1]).min(chains[2]).min(chains[3]);
    if x == NONE {
        return NONE;
    }
    let next_p = parent[x as usize];
    let mut merged = false;
    for c in chains.iter_mut() {
        if *c == x {
            *c = if merged { NONE } else { next_p };
            merged = true;
        }
    }
    if next_p != NONE {
        let mut seen = false;
        for c in chains.iter_mut() {
            if *c == next_p {
                if seen {
                    *c = NONE;
                } else {
                    seen = true;
                }
            }
        }
    }
    x
}

/// Reusable scratch space for Turn-Table CCH queries (lives inside `Search`).
#[derive(Default)]
pub struct Query {
    fwd: DirState<FwdParent>,
    bwd: DirState<BwdParent>,
    out_f: Vec<f32>,
    best_in_p: Vec<u16>,
    in_b: Vec<f32>,
    best_out_q: Vec<u16>,
    turns: Vec<f32>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    cold_climb: ColdClimbBuf,
    cold_climb_v3: ColdClimbBufV3,
    hot_t_star: Vec<f32>,
    cold_loops_eval: Vec<LoopEntry>,
    unpack: UnpackScratch,
    prefetch: PrefetchScratch,
}

impl Query {
    pub fn bytes(&self) -> usize {
        self.fwd.bytes()
            + self.bwd.bytes()
            + (self.out_f.capacity() + self.in_b.capacity() + self.turns.capacity() + self.hot_t_star.capacity()) * 4
            + (self.best_in_p.capacity() + self.best_out_q.capacity()) * 2
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.cold_climb.bytes()
            + self.cold_climb_v3.bytes()
            + self.cold_loops_eval.capacity() * std::mem::size_of::<LoopEntry>()
            + self.unpack.bytes()
            + self.prefetch.bytes()
    }

    pub fn trim(&mut self) {
        self.fwd.trim();
        self.bwd.trim();
        if self.bytes() > QUERY_MAX_BYTES_KEPT {
            let slot_f = std::mem::take(&mut self.fwd.slot);
            let slot_b = std::mem::take(&mut self.bwd.slot);
            *self = Self {
                fwd: DirState {
                    slot: slot_f,
                    ..DirState::default()
                },
                bwd: DirState {
                    slot: slot_b,
                    ..DirState::default()
                },
                ..Self::default()
            };
        }
    }

    fn reset(&mut self) {
        self.fwd.clear();
        self.bwd.clear();
    }

    /// Runs a direct Turn-Table CCH query using lazy 4-way elimination-tree
    /// merging with exact `min_f + min_b >= best` lower-bound pruning and early
    /// termination, unpacks the optimal route, checks via-bans, and verifies
    /// exact `Metric` cost.
    pub fn route(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, control: &SearchControl) -> QueryResult {
        let mut climb_ns = 0u64;
        let mut unpack_ns = 0u64;
        match &tt.repr {
            TurnTableRepr::V1(v1) => self.route_v1::<false>(tt, v1, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
            TurnTableRepr::V2(v2) => self.route_v2::<false>(tt, v2, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
            TurnTableRepr::V3(v3) => self.route_v3::<false>(tt, v3, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
        }
    }

    /// Runs [`Query::route`] while recording exact `(climb_ns, unpack_ns)` wall
    /// timings for benchmarking (zero overhead on [`Query::route`]).
    #[doc(hidden)]
    pub fn route_timed(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, control: &SearchControl) -> (QueryResult, u64, u64) {
        let mut climb_ns = 0u64;
        let mut unpack_ns = 0u64;
        let res = match &tt.repr {
            TurnTableRepr::V1(v1) => self.route_v1::<true>(tt, v1, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
            TurnTableRepr::V2(v2) => self.route_v2::<true>(tt, v2, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
            TurnTableRepr::V3(v3) => self.route_v3::<true>(tt, v3, g, m, src, dst, control, &mut climb_ns, &mut unpack_ns),
        };
        (res, climb_ns, unpack_ns)
    }

    #[allow(clippy::too_many_arguments)]
    fn route_v1<const TIMED: bool>(
        &mut self,
        tt: &TurnTable,
        v1: &V1Data,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        control: &SearchControl,
        climb_ns: &mut u64,
        unpack_ns: &mut u64,
    ) -> QueryResult {
        let t_start = TIMED.then(std::time::Instant::now);
        if tt.down.is_none() {
            return QueryResult::Fallback {
                reason: Outcome::Ineligible,
                settled: 0,
            };
        }
        let h = &*tt.topology;
        let order = tt.order();
        let is_car = m.is_car();
        let mut reader = m.fast_reader();
        self.reset();

        let (enclave, enclave_settled) = if is_car && (car::area_of(g, src.edge).is_some() || car::area_of(g, dst.edge).is_some()) {
            match super::enclave::prepare(tt, g, m, &mut reader, src, dst, control) {
                super::enclave::PrepareResult::Ready { plan, settled } => (Some(plan), settled),
                super::enclave::PrepareResult::Ineligible { settled } => {
                    return QueryResult::Fallback {
                        reason: Outcome::Ineligible,
                        settled,
                    };
                }
                super::enclave::PrepareResult::Stopped { reason, settled } => {
                    return QueryResult::Stopped { reason, settled };
                }
            }
        } else {
            (None, 0)
        };

        let mut seed = if let Some(ref plan) = enclave {
            self.seed_enclave_ends(tt, g, plan, src, dst)
        } else {
            self.seed_snap_ends(tt, g, is_car, &mut reader, src, dst)
        };
        let use_heap = enclave.is_some();
        self.prefetch.reset_session();
        let cold = if seed.active_f > 0 && seed.active_b > 0 {
            if let Some(ref plan) = enclave {
                let fwd_s: Vec<u32> = plan.fwd_seeds.iter().map(|s| s.rank).collect();
                let bwd_s: Vec<u32> = plan.bwd_seeds.iter().map(|s| s.rank).collect();
                prefetch_climb(tt, g, m, order, &fwd_s, &bwd_s, &mut self.prefetch).cold
            } else {
                prefetch_climb(tt, g, m, order, &seed.fwd_seeds, &seed.bwd_seeds, &mut self.prefetch).cold
            }
        } else {
            Coldness::default()
        };
        let mut chains = seed.chains;
        let mut state = MeetState {
            best: seed.best,
            same_edge_de: seed.same_edge_de,
            meet: None,
            active_f: seed.active_f,
            active_b: seed.active_b,
            min_f: INF,
            min_b: INF,
            min_f_dirty: true,
            min_b_dirty: true,
            settled: enclave_settled,
        };

        let mut work = control.batch();
        let mut loop_cursor = 0usize;

        while state.active_f > 0 && state.active_b > 0 {
            if state.best.is_finite() {
                let best = state.best;
                if state.min_f_dirty {
                    state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d >= best);
                    state.min_f_dirty = false;
                }
                if state.min_b_dirty {
                    state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
                    state.min_b_dirty = false;
                }
                if state.active_f == 0 || state.active_b == 0 || state.min_f + state.min_b >= state.best {
                    break;
                }
            }
            let prune_b = if state.best.is_finite() { state.min_b } else { 0.0 };
            let mut prune_f = if state.best.is_finite() { state.min_f } else { 0.0 };

            let x = if use_heap {
                pop_lowest_rank_heap(&h.parent, &mut seed.extra_heap, &mut seed.last_rank)
            } else {
                pop_lowest_rank(&h.parent, &mut chains)
            };
            if x == NONE {
                break;
            }

            let f_packed = self.fwd.slot.get(x);
            let b_packed = self.bwd.slot.get(x);
            let (f_id, f_lo) = if f_packed != NONE {
                unpack_node_ref(f_packed, &self.fwd.nodes)
            } else {
                (0, 0)
            };
            let (b_id, b_lo) = if b_packed != NONE {
                unpack_node_ref(b_packed, &self.bwd.nodes)
            } else {
                (0, 0)
            };
            let mut f_min_at_x = INF;
            let f_active = if f_packed != NONE {
                let slot = &mut self.fwd.nodes[f_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_f -= 1;
                    f_min_at_x = slot.min_dist;
                    if state.best.is_finite() && f_min_at_x <= state.min_f {
                        state.min_f_dirty = true;
                    }
                    f_min_at_x + prune_b < state.best
                } else {
                    false
                }
            } else {
                false
            };
            let mut b_min_at_x = INF;
            let b_active = if b_packed != NONE {
                let slot = &mut self.bwd.nodes[b_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_b -= 1;
                    b_min_at_x = slot.min_dist;
                    if state.best.is_finite() && b_min_at_x <= state.min_b {
                        state.min_b_dirty = true;
                    }
                    b_min_at_x + prune_f < state.best
                } else {
                    false
                }
            } else {
                false
            };
            if !f_active && !b_active {
                continue;
            }
            if let Some(reason) = work.settle(state.settled) {
                return QueryResult::Stopped {
                    reason,
                    settled: state.settled,
                };
            }
            state.settled += 1;

            let can_meet = f_active && b_packed != NONE && f_min_at_x + self.bwd.nodes[b_id].min_dist < state.best;
            let (up_lo, up_hi) = if f_active {
                (v1.up_node_first[x as usize] as usize, v1.up_node_first[x as usize + 1] as usize)
            } else {
                (0, 0)
            };
            let need_f = f_active && (can_meet || up_lo < up_hi);
            let (dn_lo, dn_hi) = if b_active {
                (v1.down_node_first[x as usize] as usize, v1.down_node_first[x as usize + 1] as usize)
            } else {
                (0, 0)
            };
            let need_b = b_active && dn_lo < dn_hi;
            if !need_f && !need_b {
                continue;
            }

            let arcs = g.out_arcs(order[x as usize]);
            let d = arcs.len();
            let loops = loops_at_cursor(v1, x, &mut loop_cursor);
            let use_mask = d <= 16;
            let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
            let node = NodeCtx {
                tt,
                v1,
                g,
                m,
                order,
                x,
                arcs,
                loops,
                use_mask,
                full_mask,
            };

            let share_turns = need_f && need_b && use_mask;
            let mut shared = SharedTurnPrep {
                share_turns,
                p_mask_b: 0,
                q_mask_b: 0,
                b_done_p_mask: 0,
            };
            if share_turns {
                self.init_bwd_turn_bufs(d, loops, b_lo, prune_f, state.best);
                shared.p_mask_b = collect_port_mask::<false>(&v1.down_ports, &v1.down_wide, dn_lo, dn_hi, full_mask);
                for q in 0..d {
                    if self.bwd.dist[b_lo + q] + prune_f < state.best {
                        shared.q_mask_b |= 1u16 << q;
                    }
                }
            }

            if need_f {
                let fwd_args = FwdStepArgs {
                    f_lo,
                    b_lo,
                    f_min_at_x,
                    b_min_at_x,
                    b_active,
                    can_meet,
                    up_lo,
                    up_hi,
                    prune_b,
                };
                self.climb_forward_and_meet(&node, fwd_args, &mut shared, &mut state);
            }

            if need_b {
                if state.best.is_finite() && !state.min_f_dirty {
                    prune_f = state.min_f;
                }
                let bwd_args = BwdStepArgs {
                    b_lo,
                    b_min_at_x,
                    dn_lo,
                    dn_hi,
                    prune_f,
                };
                self.sweep_backward(&node, bwd_args, &shared, &mut state);
            }
        }

        drop(work);

        if let Some(de) = state.same_edge_de {
            return QueryResult::Found(Found {
                weight: state.best,
                des: vec![de],
                sides: Vec::new(),
                same_edge: true,
                settled: state.settled,
            });
        }

        // For enclave queries, check whether a direct enclave-only path or a
        // single-public-edge bridge won (or tied) without needing TT-CCH meet.
        if let Some(ref plan) = enclave {
            let mut best_direct: Option<(f32, bool)> = None;
            if let Some((c, _)) = plan.direct_enc
                && c <= state.best
            {
                best_direct = Some((c, true));
            }
            if let Some((c, _, _)) = plan.single_pub
                && c <= state.best
                && best_direct.is_none_or(|(b, _)| c < b)
            {
                best_direct = Some((c, false));
            }
            if let Some((cand_cost, is_enc_only)) = best_direct {
                let mut des = Vec::new();
                if is_enc_only {
                    let (_, node) = plan.direct_enc.unwrap();
                    plan.prefix_edges(node, &mut des);
                } else {
                    let (_, fi, bi) = plan.single_pub.unwrap();
                    let fs = &plan.fwd_seeds[fi];
                    let bs = &plan.bwd_seeds[bi];
                    plan.prefix_edges(fs.enc_node, &mut des);
                    des.push(fs.de);
                    plan.suffix_edges(bs.enc_node, &mut des);
                }
                if m.has_via_bans() && !passes_via_bans(g, is_car, &des) {
                    return QueryResult::Fallback {
                        reason: Outcome::ViaBanFallback,
                        settled: state.settled,
                    };
                }
                let vtarget = VerifyTarget {
                    src,
                    dst,
                    des: &des,
                    cch_cost: cand_cost,
                };
                let Some(exact_weight) = verify_and_score_inner::<false>(g, m, is_car, Some(&plan.ends), &mut reader, vtarget).map(|(c, _, _)| c) else {
                    return QueryResult::Fallback {
                        reason: Outcome::UnpackFallback,
                        settled: state.settled,
                    };
                };
                return QueryResult::Found(Found {
                    weight: exact_weight,
                    des,
                    sides: Vec::new(),
                    same_edge: false,
                    settled: state.settled,
                });
            }
        }

        let Some(meet) = state.meet else {
            if let Some(t0) = t_start {
                *climb_ns = t0.elapsed().as_nanos() as u64;
            }
            return QueryResult::NoRoute { settled: state.settled };
        };

        if let Some(t0) = t_start {
            *climb_ns = t0.elapsed().as_nanos() as u64;
        }
        let t_unpack = TIMED.then(std::time::Instant::now);
        let ctx = UnpackCtx::new(tt, g, m, order);
        let target = UnpackTarget {
            src,
            dst,
            ends: [seed.sf, seed.sb, seed.tf, seed.tb],
            meet,
            best: state.best,
            settled: state.settled,
            cold,
            enclave: enclave.as_ref(),
        };
        let res = self.unpack_best_meeting(&ctx, &mut reader, target);
        if let Some(tu) = t_unpack {
            *unpack_ns = tu.elapsed().as_nanos() as u64;
        }
        res
    }

    fn seed_snap_ends(&mut self, tt: &TurnTable, g: &Graph, is_car: bool, reader: &mut MetricReader<'_, '_>, src: &Snap, dst: &Snap) -> SeedState {
        let h = &*tt.topology;
        let order = tt.order();
        let (es, et) = (src.edge, dst.edge);
        let (sf, sb) = (es * 2, es * 2 + 1);
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_sf = public_weight_fast(g, is_car, reader, sf);
        let w_sb = public_weight_fast(g, is_car, reader, sb);
        let w_tf = public_weight_fast(g, is_car, reader, tf);
        let w_tb = public_weight_fast(g, is_car, reader, tb);

        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        if es == et {
            if dst.frac >= src.frac && w_sf.is_finite() {
                best = portion(w_sf, dst.frac - src.frac);
                same_edge_de = Some(sf);
            }
            if dst.frac <= src.frac && w_sb.is_finite() {
                let c = portion(w_sb, src.frac - dst.frac);
                if c < best {
                    best = c;
                    same_edge_de = Some(sb);
                }
            }
        }

        let mut chains = [NONE; 4];
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.head(de);
            let Some(port) = g.out_arcs(v).iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let r = h.rank[v as usize];
            let (id, off) = self.fwd.ensure(r, FwdParent::EMPTY, g, order);
            if cost < self.fwd.dist[off + port] {
                self.fwd.dist[off + port] = cost;
                self.fwd.parent[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.fwd.nodes[id].min_dist {
                    self.fwd.nodes[id].min_dist = cost;
                }
                if !self.fwd.nodes[id].counted {
                    self.fwd.nodes[id].counted = true;
                    active_f += 1;
                }
            }
            chains[idx] = r;
        }

        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.tail(de);
            let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
                continue;
            };
            let r = h.rank[v as usize];
            let (id, off) = self.bwd.ensure(r, BwdParent::EMPTY, g, order);
            if cost < self.bwd.dist[off + port] {
                self.bwd.dist[off + port] = cost;
                self.bwd.parent[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.bwd.nodes[id].min_dist {
                    self.bwd.nodes[id].min_dist = cost;
                }
                if !self.bwd.nodes[id].counted {
                    self.bwd.nodes[id].counted = true;
                    active_b += 1;
                }
            }
            chains[2 + idx] = r;
        }

        let fwd_seeds = [chains[0], chains[1]];
        let bwd_seeds = [chains[2], chains[3]];

        // Deduplicate initial cursors so coincident chains advance once.
        for i in 0..4 {
            if chains[i] != NONE && chains[..i].contains(&chains[i]) {
                chains[i] = NONE;
            }
        }

        SeedState {
            sf,
            sb,
            tf,
            tb,
            best,
            same_edge_de,
            chains,
            fwd_seeds,
            bwd_seeds,
            extra_heap: BinaryHeap::new(),
            last_rank: NONE,
            active_f,
            active_b,
        }
    }

    fn seed_enclave_ends(&mut self, tt: &TurnTable, g: &Graph, plan: &EnclavePlan, src: &Snap, dst: &Snap) -> SeedState {
        let order = tt.order();
        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        if let Some((c, de)) = plan.same_edge {
            best = c;
            same_edge_de = Some(de);
        }
        if let Some((c, _)) = plan.direct_enc
            && c < best
        {
            best = c;
            same_edge_de = None;
        }
        if let Some((c, _, _)) = plan.single_pub
            && c < best
        {
            best = c;
            same_edge_de = None;
        }

        let mut extra_heap = BinaryHeap::with_capacity(plan.fwd_seeds.len() + plan.bwd_seeds.len());
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, fs) in plan.fwd_seeds.iter().enumerate() {
            if fs.seed_cost >= best {
                continue;
            }
            let (id, off) = self.fwd.ensure(fs.rank, FwdParent::EMPTY, g, order);
            if fs.seed_cost < self.fwd.dist[off + fs.port as usize] {
                self.fwd.dist[off + fs.port as usize] = fs.seed_cost;
                self.fwd.parent[off + fs.port as usize] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if fs.seed_cost < self.fwd.nodes[id].min_dist {
                    self.fwd.nodes[id].min_dist = fs.seed_cost;
                }
                if !self.fwd.nodes[id].counted {
                    self.fwd.nodes[id].counted = true;
                    active_f += 1;
                }
            }
            extra_heap.push(Reverse(fs.rank));
        }

        for (idx, bs) in plan.bwd_seeds.iter().enumerate() {
            if bs.seed_cost >= best {
                continue;
            }
            let (id, off) = self.bwd.ensure(bs.rank, BwdParent::EMPTY, g, order);
            if bs.seed_cost < self.bwd.dist[off + bs.port as usize] {
                self.bwd.dist[off + bs.port as usize] = bs.seed_cost;
                self.bwd.parent[off + bs.port as usize] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if bs.seed_cost < self.bwd.nodes[id].min_dist {
                    self.bwd.nodes[id].min_dist = bs.seed_cost;
                }
                if !self.bwd.nodes[id].counted {
                    self.bwd.nodes[id].counted = true;
                    active_b += 1;
                }
            }
            extra_heap.push(Reverse(bs.rank));
        }

        SeedState {
            sf: src.edge * 2,
            sb: src.edge * 2 + 1,
            tf: dst.edge * 2,
            tb: dst.edge * 2 + 1,
            best,
            same_edge_de,
            chains: [NONE; 4],
            fwd_seeds: [NONE; 2],
            bwd_seeds: [NONE; 2],
            extra_heap,
            last_rank: NONE,
            active_f,
            active_b,
        }
    }

    #[inline]
    fn init_bwd_turn_bufs(&mut self, d: usize, loops: &[LoopEntry], b_lo: usize, prune_f: f32, best: f32) {
        self.in_b.clear();
        self.in_b.resize(d, INF);
        self.best_out_q.clear();
        self.best_out_q.resize(d, 0);
        for &le in loops {
            let p = le.p as usize;
            let q = le.q as usize;
            if p >= d || q >= d {
                continue;
            }
            let db = self.bwd.dist[b_lo + q];
            if db + prune_f < best {
                let c = le.w + db;
                if c < self.in_b[p] {
                    self.in_b[p] = c;
                    self.best_out_q[p] = le.q;
                }
            }
        }
    }

    fn climb_forward_and_meet(&mut self, node: &NodeCtx<'_, '_>, args: FwdStepArgs, shared: &mut SharedTurnPrep, state: &mut MeetState) {
        let d = node.arcs.len();
        let tt = node.tt;
        let v1 = node.v1;
        let h = &*tt.topology;
        let mut prune_b = args.prune_b;

        self.out_f.clear();
        self.out_f.resize(d, INF);
        self.best_in_p.clear();
        self.best_in_p.resize(d, 0);

        // Seed `out_f` from sparse loop overrides first so turn pruning
        // (`df < out_f[q]`) skips ports already dominated by a loop.
        for &le in node.loops {
            let df = self.fwd.dist[args.f_lo + le.p as usize];
            if df + prune_b < state.best {
                let c = df + le.w;
                let q = le.q as usize;
                if c < self.out_f[q] {
                    self.out_f[q] = c;
                    self.best_in_p[q] = le.p;
                }
            }
        }

        let mut q_mask = 0u16;
        if node.use_mask {
            q_mask = collect_port_mask::<true>(&v1.up_ports, &v1.up_wide, args.up_lo, args.up_hi, node.full_mask);
            if args.can_meet && q_mask != node.full_mask {
                for q in 0..d {
                    if args.f_min_at_x + self.bwd.dist[args.b_lo + q] < state.best {
                        q_mask |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask {
            // Process the lowest-cost incoming port `min_p` first so `out_f`
            // tightens immediately; higher-cost ports skip any `q` where
            // `df >= out_f[q]` (exact since all turn costs are nonnegative).
            let mut min_p = 0usize;
            let mut min_df = INF;
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df < min_df {
                    min_df = df;
                    min_p = p;
                }
            }
            for step in 0..d {
                let p = if step == 0 {
                    min_p
                } else if step <= min_p {
                    step - 1
                } else {
                    step
                };
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                let mut eff_q = 0u16;
                let mut mq = q_mask;
                while mq != 0 {
                    let q = mq.trailing_zeros() as usize;
                    mq &= mq - 1;
                    if df < self.out_f[q] {
                        eff_q |= 1u16 << q;
                    }
                }
                let do_b = shared.share_turns && (shared.p_mask_b & (1u16 << p)) != 0 && shared.q_mask_b != 0;
                let mut eff_q_b = 0u16;
                if do_b {
                    let cur_in_b = self.in_b[p];
                    let mut mb = shared.q_mask_b;
                    while mb != 0 {
                        let q = mb.trailing_zeros() as usize;
                        mb &= mb - 1;
                        if self.bwd.dist[args.b_lo + q] < cur_in_b {
                            eff_q_b |= 1u16 << q;
                        }
                    }
                    if eff_q_b == 0 {
                        shared.b_done_p_mask |= 1u16 << p;
                    }
                }
                let combined = eff_q | eff_q_b;
                if combined == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (combined & (1u16 << q)) != 0);
                if eff_q_b != 0 {
                    let mut best_p = self.in_b[p];
                    let mut best_q = self.best_out_q[p];
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            if (eff_q & (1u16 << q)) != 0 {
                                let cf = df + t;
                                if cf < self.out_f[q] {
                                    self.out_f[q] = cf;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                            if (eff_q_b & (1u16 << q)) != 0 {
                                let cb = t + self.bwd.dist[args.b_lo + q];
                                if cb < best_p {
                                    best_p = cb;
                                    best_q = q as u16;
                                }
                            }
                        }
                    }
                    self.in_b[p] = best_p;
                    self.best_out_q[p] = best_q;
                    shared.b_done_p_mask |= 1u16 << p;
                } else {
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = p as u16;
                            }
                        }
                    }
                }
            }
        } else {
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                node.m.turns_from(node.arcs[p] ^ 1, &mut self.turns);
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < self.out_f[q] {
                            self.out_f[q] = c;
                            self.best_in_p[q] = p as u16;
                        }
                    }
                }
            }
        }

        // Check meeting at common ancestor `x`.
        let mut best_improved = false;
        if args.can_meet {
            for q in 0..d {
                let of = self.out_f[q];
                let db = self.bwd.dist[args.b_lo + q];
                if of < state.best && db < state.best {
                    let total = of + db;
                    if total < state.best {
                        state.best = total;
                        state.meet = Some((node.x, self.best_in_p[q], q as u16));
                        state.same_edge_de = None;
                        best_improved = true;
                    }
                }
            }
        }
        if best_improved {
            let best = state.best;
            state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
            state.min_b_dirty = false;
            // While forward relaxes `x -> y`, `b` at `x` has not yet relaxed `x -> y`.
            prune_b = if args.b_active { state.min_b.min(args.b_min_at_x) } else { state.min_b };
            state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d + prune_b >= best);
            state.min_f_dirty = false;
        }

        // Relax upward arcs `x -> y` only for entries that can beat `best`.
        let out_f = &self.out_f[..d];
        let best_in_p = &self.best_in_p[..d];
        if args.up_lo < args.up_hi && out_f.iter().any(|&c| c + prune_b < state.best) {
            let arc_lo = h.up_first[node.x as usize] as usize;
            let ups = h.up(node.x);
            let arc_slice = ArcSlice {
                ups,
                lens: &v1.up_arc_len[arc_lo..arc_lo + ups.len()],
                ports: &v1.up_ports,
                weights: &v1.up_weights,
                long: &v1.up_long,
                wide: &v1.up_wide,
                arc_lo,
                start_e_idx: args.up_lo,
            };
            let fwd = &mut self.fwd;
            let min_f_dirty = state.min_f_dirty;
            let min_f = &mut state.min_f;
            let active_f = &mut state.active_f;
            let best = state.best;
            let relax_entry = |y: u32, y_slot: &mut Option<(usize, usize)>, a: usize, b: usize, w_arc: f32| {
                let cand = out_f[a] + w_arc;
                if cand + prune_b >= best {
                    return;
                }
                let slot = *y_slot.get_or_insert_with(|| fwd.ensure(y, FwdParent::EMPTY, node.g, node.order));
                fwd.relax_slot(
                    slot,
                    b,
                    cand,
                    FwdParent {
                        from_rank: node.x,
                        w: w_arc,
                        from_in_port: best_in_p[a],
                        from_out_port: a as u16,
                        seg_idx: 0,
                    },
                    DirProgress {
                        best_min: min_f,
                        dirty: min_f_dirty,
                        active: active_f,
                    },
                );
            };
            if v1.up_long.is_empty() && v1.up_wide.is_empty() {
                relax_arcs::<true>(arc_slice, relax_entry);
            } else {
                relax_arcs::<false>(arc_slice, relax_entry);
            }
        }
    }

    fn sweep_backward(&mut self, node: &NodeCtx<'_, '_>, args: BwdStepArgs, shared: &SharedTurnPrep, state: &mut MeetState) {
        if args.b_min_at_x + args.prune_f >= state.best {
            return;
        }
        let d = node.arcs.len();
        let tt = node.tt;
        let v1 = node.v1;
        let h = &*tt.topology;
        let mut p_mask_b = shared.p_mask_b;
        let mut q_mask_b = shared.q_mask_b;

        if !shared.share_turns {
            self.init_bwd_turn_bufs(d, node.loops, args.b_lo, args.prune_f, state.best);
            if node.use_mask {
                p_mask_b = collect_port_mask::<false>(&v1.down_ports, &v1.down_wide, args.dn_lo, args.dn_hi, node.full_mask);
                for q in 0..d {
                    if self.bwd.dist[args.b_lo + q] + args.prune_f < state.best {
                        q_mask_b |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask && q_mask_b == 0 {
            return;
        }

        let rem_p = p_mask_b & !shared.b_done_p_mask;
        for p in 0..d {
            if node.use_mask && (rem_p & (1u16 << p)) == 0 {
                continue;
            }
            let mut best_p = self.in_b[p];
            let mut best_q = self.best_out_q[p];
            if node.use_mask {
                let mut eff_q_b = 0u16;
                let mut mb = q_mask_b;
                while mb != 0 {
                    let q = mb.trailing_zeros() as usize;
                    mb &= mb - 1;
                    if self.bwd.dist[args.b_lo + q] < best_p {
                        eff_q_b |= 1u16 << q;
                    }
                }
                if eff_q_b == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (eff_q_b & (1u16 << q)) != 0);
            } else {
                node.m.turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| {
                    let db = self.bwd.dist[args.b_lo + q];
                    db < best_p && db + args.prune_f < state.best
                });
            }
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = t + self.bwd.dist[args.b_lo + q];
                    if c < best_p {
                        best_p = c;
                        best_q = q as u16;
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }

        let in_b = &self.in_b[..d];
        let best_out_q = &self.best_out_q[..d];
        if in_b.iter().any(|&c| c + args.prune_f < state.best) {
            let arc_lo = h.up_first[node.x as usize] as usize;
            let ups = h.up(node.x);
            let arc_slice = ArcSlice {
                ups,
                lens: &v1.down_arc_len[arc_lo..arc_lo + ups.len()],
                ports: &v1.down_ports,
                weights: &v1.down_weights,
                long: &v1.down_long,
                wide: &v1.down_wide,
                arc_lo,
                start_e_idx: args.dn_lo,
            };
            let bwd = &mut self.bwd;
            let min_b_dirty = state.min_b_dirty;
            let min_b = &mut state.min_b;
            let active_b = &mut state.active_b;
            let best = state.best;
            let prune_f = args.prune_f;
            let relax_entry = |y: u32, y_slot: &mut Option<(usize, usize)>, a: usize, b: usize, w_arc: f32| {
                let cand = w_arc + in_b[b];
                if cand + prune_f >= best {
                    return;
                }
                let slot = *y_slot.get_or_insert_with(|| bwd.ensure(y, BwdParent::EMPTY, node.g, node.order));
                bwd.relax_slot(
                    slot,
                    a,
                    cand,
                    BwdParent {
                        to_rank: node.x,
                        w: w_arc,
                        to_in_port: b as u16,
                        to_out_port: best_out_q[b],
                        seg_idx: 0,
                    },
                    DirProgress {
                        best_min: min_b,
                        dirty: min_b_dirty,
                        active: active_b,
                    },
                );
            };
            if v1.down_long.is_empty() && v1.down_wide.is_empty() {
                relax_arcs::<true>(arc_slice, relax_entry);
            } else {
                relax_arcs::<false>(arc_slice, relax_entry);
            }
        }
    }

    fn unpack_best_meeting(&mut self, ctx: &UnpackCtx<'_, '_>, reader: &mut MetricReader<'_, '_>, target: UnpackTarget<'_>) -> QueryResult {
        let [sf, sb, tf, tb] = target.ends;
        let (meet_rank, meet_in, meet_out) = target.meet;
        let settled = target.settled;

        // Reconstruct shortcut chain from `src` -> `meet` -> `dst`.
        self.fwd_chain.clear();
        let mut cur_r = meet_rank;
        let mut cur_in = meet_in;
        let (start_de, start_enc_node) = loop {
            let (_, off) = unpack_node_ref(self.fwd.slot.get(cur_r), &self.fwd.nodes);
            let p = self.fwd.parent[off + cur_in as usize];
            if p.from_rank == NONE {
                break if let Some(plan) = target.enclave {
                    let s: &EnclaveSeed = &plan.fwd_seeds[p.from_out_port as usize];
                    (s.de, s.enc_node)
                } else {
                    (if p.from_out_port == 0 { sf } else { sb }, NONE)
                };
            }
            self.fwd_chain.push(ShortcutStep {
                u: p.from_rank,
                v: cur_r,
                out_port: p.from_out_port,
                in_port: cur_in,
                w: p.w,
                turn_in_u: p.from_in_port,
                turn_out_v: 0,
                seg_idx: p.seg_idx,
            });
            cur_r = p.from_rank;
            cur_in = p.from_in_port;
        };
        self.fwd_chain.reverse();

        self.bwd_chain.clear();
        let mut cur_r = meet_rank;
        let mut cur_out = meet_out;
        let (end_de, end_enc_node) = loop {
            let (_, off) = unpack_node_ref(self.bwd.slot.get(cur_r), &self.bwd.nodes);
            let p = self.bwd.parent[off + cur_out as usize];
            if p.to_rank == NONE {
                break if let Some(plan) = target.enclave {
                    let s: &EnclaveSeed = &plan.bwd_seeds[p.to_in_port as usize];
                    (s.de, s.enc_node)
                } else {
                    (if p.to_in_port == 0 { tf } else { tb }, NONE)
                };
            }
            self.bwd_chain.push(ShortcutStep {
                u: cur_r,
                v: p.to_rank,
                out_port: cur_out,
                in_port: p.to_in_port,
                w: p.w,
                turn_in_u: 0,
                turn_out_v: p.to_out_port,
                seg_idx: p.seg_idx,
            });
            cur_r = p.to_rank;
            cur_out = p.to_out_port;
        };

        // Unpack all shortcuts and lower-loop turns iteratively on the heap
        // work stack (immune to stack overflow on tall elimination trees).
        let (tt, g, order) = (ctx.tt, ctx.g, ctx.order);
        let mut des = Vec::with_capacity(128);
        if let Some(plan) = target.enclave {
            plan.prefix_edges(start_enc_node, &mut des);
        }
        des.push(start_de);
        self.unpack.stack.clear();
        for step in &self.fwd_chain {
            if tt.has_loop(step.u) {
                self.unpack.stack.push(UnpackTask::TurnLoop {
                    z: step.u,
                    p: step.turn_in_u,
                    q: step.out_port,
                });
            }
            self.unpack.stack.push(UnpackTask::Shortcut(ShortcutTask {
                u: step.u,
                v: step.v,
                a: step.out_port,
                b: step.in_port,
                first_de: g.out_arcs(order[step.u as usize])[step.out_port as usize],
                last_de: g.out_arcs(order[step.v as usize])[step.in_port as usize] ^ 1,
                expected_w: step.w,
                upward: true,
            }));
        }
        if tt.has_loop(meet_rank) {
            self.unpack.stack.push(UnpackTask::TurnLoop {
                z: meet_rank,
                p: meet_in,
                q: meet_out,
            });
        }
        for step in &self.bwd_chain {
            self.unpack.stack.push(UnpackTask::Shortcut(ShortcutTask {
                u: step.u,
                v: step.v,
                a: step.out_port,
                b: step.in_port,
                first_de: g.out_arcs(order[step.u as usize])[step.out_port as usize],
                last_de: g.out_arcs(order[step.v as usize])[step.in_port as usize] ^ 1,
                expected_w: step.w,
                upward: false,
            }));
            if tt.has_loop(step.v) {
                self.unpack.stack.push(UnpackTask::TurnLoop {
                    z: step.v,
                    p: step.in_port,
                    q: step.turn_out_v,
                });
            }
        }
        self.unpack.stack.reverse();

        let unpack_cold = if target.cold.any() {
            target.cold
        } else {
            probe_unpack_coldness(tt, g, order, &self.unpack.stack)
        };
        let unpack_res = if unpack_cold.any() {
            run_unpack_cold(ctx, reader, &mut self.unpack, &mut self.prefetch, unpack_cold, &mut des)
        } else {
            run_unpack(ctx, reader, &mut self.unpack, None, &mut des)
        };
        if unpack_res.is_err() {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        }
        des.push(end_de);
        if let Some(plan) = target.enclave {
            plan.suffix_edges(end_enc_node, &mut des);
        }

        if ctx.m.has_via_bans() && !passes_via_bans(g, ctx.is_car, &des) {
            return QueryResult::Fallback {
                reason: Outcome::ViaBanFallback,
                settled,
            };
        }

        let vtarget = VerifyTarget {
            src: target.src,
            dst: target.dst,
            des: &des,
            cch_cost: target.best,
        };
        let ends = target.enclave.map(|p| &p.ends);
        let Some(exact_weight) = verify_and_score_inner::<false>(g, ctx.m, ctx.is_car, ends, reader, vtarget).map(|(c, _, _)| c) else {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        };

        QueryResult::Found(Found {
            weight: exact_weight,
            des,
            sides: Vec::new(),
            same_edge: false,
            settled,
        })
    }

    // ========================================================================
    // SWTTCH02 Bidirectional Elimination-Tree Query (`pos` descending)
    // ========================================================================

    #[allow(clippy::too_many_arguments)]
    fn route_v2<const TIMED: bool>(
        &mut self,
        tt: &TurnTable,
        v2: &V2Data,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        control: &SearchControl,
        climb_ns: &mut u64,
        unpack_ns: &mut u64,
    ) -> QueryResult {
        let t_start = TIMED.then(std::time::Instant::now);
        let is_car = m.is_car();
        let mut reader = m.fast_reader();
        self.reset();

        let (enclave, enclave_settled) = if is_car && (car::area_of(g, src.edge).is_some() || car::area_of(g, dst.edge).is_some()) {
            match super::enclave::prepare(tt, g, m, &mut reader, src, dst, control) {
                super::enclave::PrepareResult::Ready { plan, settled } => (Some(plan), settled),
                super::enclave::PrepareResult::Ineligible { settled } => {
                    return QueryResult::Fallback {
                        reason: Outcome::Ineligible,
                        settled,
                    };
                }
                super::enclave::PrepareResult::Stopped { reason, settled } => {
                    return QueryResult::Stopped { reason, settled };
                }
            }
        } else {
            (None, 0)
        };

        let mut seed = if let Some(ref plan) = enclave {
            self.seed_enclave_ends_v2(v2, g, plan, src, dst)
        } else {
            self.seed_snap_ends_v2(tt, v2, g, is_car, &mut reader, src, dst)
        };
        let use_heap = enclave.is_some();
        self.prefetch.reset_session();
        let cold = if seed.active_f > 0 && seed.active_b > 0 {
            if let Some(ref plan) = enclave {
                let fwd_s: Vec<u32> = plan.fwd_seeds.iter().map(|s| v2.rank_to_pos(s.rank)).collect();
                let bwd_s: Vec<u32> = plan.bwd_seeds.iter().map(|s| v2.rank_to_pos(s.rank)).collect();
                prefetch_climb_v2(tt, v2, g, m, &fwd_s, &bwd_s, &mut self.prefetch).cold
            } else {
                prefetch_climb_v2(tt, v2, g, m, &seed.fwd_seeds, &seed.bwd_seeds, &mut self.prefetch).cold
            }
        } else {
            Coldness::default()
        };

        let mut chains1 = seed.chains1;
        let mut state = MeetState {
            best: seed.best,
            same_edge_de: seed.same_edge_de,
            meet: None,
            active_f: seed.active_f,
            active_b: seed.active_b,
            min_f: INF,
            min_b: INF,
            min_f_dirty: true,
            min_b_dirty: true,
            settled: enclave_settled,
        };

        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb);
        let mut corrupt = false;

        while state.active_f > 0 && state.active_b > 0 {
            if state.best.is_finite() {
                let best = state.best;
                if state.min_f_dirty {
                    state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d >= best);
                    state.min_f_dirty = false;
                }
                if state.min_b_dirty {
                    state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
                    state.min_b_dirty = false;
                }
                if state.active_f == 0 || state.active_b == 0 || state.min_f + state.min_b >= state.best {
                    break;
                }
            }
            let prune_b = if state.best.is_finite() { state.min_b } else { 0.0 };
            let mut prune_f = if state.best.is_finite() { state.min_f } else { 0.0 };

            let (x_pos, x1) = if use_heap {
                let p = loop {
                    let Some(cand) = seed.extra_heap.pop() else {
                        break NONE;
                    };
                    if cand != seed.last_pos {
                        seed.last_pos = cand;
                        break cand;
                    }
                };
                if p == NONE {
                    break;
                }
                (p, p + 1)
            } else {
                let max1 = chains1[0].max(chains1[1]).max(chains1[2]).max(chains1[3]);
                if max1 == 0 {
                    break;
                }
                (max1 - 1, max1)
            };

            let f_packed = self.fwd.slot.get(x_pos);
            let b_packed = self.bwd.slot.get(x_pos);
            let (f_id, f_lo) = if f_packed != NONE {
                unpack_node_ref(f_packed, &self.fwd.nodes)
            } else {
                (0, 0)
            };
            let (b_id, b_lo) = if b_packed != NONE {
                unpack_node_ref(b_packed, &self.bwd.nodes)
            } else {
                (0, 0)
            };
            let mut f_min_at_x = INF;
            let f_active = if f_packed != NONE {
                let slot = &mut self.fwd.nodes[f_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_f -= 1;
                    f_min_at_x = slot.min_dist;
                    if state.best.is_finite() && f_min_at_x <= state.min_f {
                        state.min_f_dirty = true;
                    }
                    f_min_at_x + prune_b < state.best
                } else {
                    false
                }
            } else {
                false
            };
            let mut b_min_at_x = INF;
            let b_active = if b_packed != NONE {
                let slot = &mut self.bwd.nodes[b_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_b -= 1;
                    b_min_at_x = slot.min_dist;
                    if state.best.is_finite() && b_min_at_x <= state.min_b {
                        state.min_b_dirty = true;
                    }
                    b_min_at_x + prune_f < state.best
                } else {
                    false
                }
            } else {
                false
            };

            if !f_active && !b_active {
                let Some(parent_pos) = v2.record_parent_pos(x_pos) else {
                    corrupt = true;
                    break;
                };
                if use_heap {
                    if parent_pos != NONE {
                        seed.extra_heap.push(parent_pos);
                    }
                } else {
                    advance_chains_v2(&mut chains1, x1, parent_pos);
                }
                continue;
            }
            if let Some(reason) = work.settle(state.settled) {
                self.cold_climb = cold_buf;
                return QueryResult::Stopped {
                    reason,
                    settled: state.settled,
                };
            }
            state.settled += 1;

            let can_meet = f_active && b_packed != NONE && f_min_at_x + self.bwd.nodes[b_id].min_dist < state.best;

            if v2.is_hot(x_pos) {
                let Some(rec) = v2.hot_climb(x_pos) else {
                    corrupt = true;
                    break;
                };
                if (f_active && rec.deg != self.fwd.nodes[f_id].deg as usize) || (b_packed != NONE && rec.deg != self.bwd.nodes[b_id].deg as usize) {
                    corrupt = true;
                    break;
                }
                if use_heap {
                    if rec.parent_pos != NONE {
                        seed.extra_heap.push(rec.parent_pos);
                    }
                } else {
                    advance_chains_v2(&mut chains1, x1, rec.parent_pos);
                }
                let need_f = f_active && (can_meet || rec.tot_up > 0);
                let need_b = b_active && rec.tot_dn > 0;
                if !need_f && !need_b {
                    continue;
                }
                if need_f
                    && self
                        .climb_forward_and_meet_v2_hot(
                            v2,
                            x_pos,
                            &rec,
                            FwdStepArgs {
                                f_lo,
                                b_lo,
                                f_min_at_x,
                                b_min_at_x,
                                b_active,
                                can_meet,
                                up_lo: 0,
                                up_hi: rec.tot_up,
                                prune_b,
                            },
                            &mut state,
                        )
                        .is_err()
                {
                    corrupt = true;
                    break;
                }
                if need_b {
                    if state.best.is_finite() && !state.min_f_dirty {
                        prune_f = state.min_f;
                    }
                    if self
                        .sweep_backward_v2_hot(
                            v2,
                            x_pos,
                            &rec,
                            BwdStepArgs {
                                b_lo,
                                b_min_at_x,
                                dn_lo: 0,
                                dn_hi: rec.tot_dn,
                                prune_f,
                            },
                            &mut state,
                        )
                        .is_err()
                    {
                        corrupt = true;
                        break;
                    }
                }
            } else {
                let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                    corrupt = true;
                    break;
                };
                if use_heap {
                    if cold_rec.parent_pos != NONE {
                        seed.extra_heap.push(cold_rec.parent_pos);
                    }
                } else {
                    advance_chains_v2(&mut chains1, x1, cold_rec.parent_pos);
                }
                let need_f = f_active && (can_meet || cold_rec.tot_up > 0);
                let need_b = b_active && cold_rec.tot_dn > 0;
                if !need_f && !need_b {
                    continue;
                }
                if (cold_rec.node_id as usize) >= g.n_nodes() {
                    corrupt = true;
                    break;
                }
                let arcs = g.out_arcs(cold_rec.node_id);
                let d = arcs.len();
                if d != cold_rec.deg || (f_active && d != self.fwd.nodes[f_id].deg as usize) || (b_packed != NONE && d != self.bwd.nodes[b_id].deg as usize) {
                    corrupt = true;
                    break;
                }
                let use_mask = d <= 16;
                let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                let share_turns = need_f && need_b && use_mask;
                let mut shared = SharedTurnPrep {
                    share_turns,
                    p_mask_b: 0,
                    q_mask_b: 0,
                    b_done_p_mask: 0,
                };
                if share_turns {
                    self.init_bwd_turn_bufs(d, cold_rec.loops, b_lo, prune_f, state.best);
                    shared.p_mask_b = cold_rec.collect_port_mask::<false>(full_mask);
                    for q in 0..d {
                        if self.bwd.dist[b_lo + q] + prune_f < state.best {
                            shared.q_mask_b |= 1u16 << q;
                        }
                    }
                }
                let cold_ctx = ColdNodeCtx {
                    v2,
                    m,
                    x_pos,
                    rec: &cold_rec,
                    arcs,
                    use_mask,
                    full_mask,
                };
                if need_f
                    && self
                        .climb_forward_and_meet_v2_cold(
                            &cold_ctx,
                            FwdStepArgs {
                                f_lo,
                                b_lo,
                                f_min_at_x,
                                b_min_at_x,
                                b_active,
                                can_meet,
                                up_lo: 0,
                                up_hi: cold_rec.tot_up,
                                prune_b,
                            },
                            &mut shared,
                            &mut state,
                        )
                        .is_err()
                {
                    corrupt = true;
                    break;
                }
                if need_b {
                    if state.best.is_finite() && !state.min_f_dirty {
                        prune_f = state.min_f;
                    }
                    if self
                        .sweep_backward_v2_cold(
                            &cold_ctx,
                            BwdStepArgs {
                                b_lo,
                                b_min_at_x,
                                dn_lo: 0,
                                dn_hi: cold_rec.tot_dn,
                                prune_f,
                            },
                            &shared,
                            &mut state,
                        )
                        .is_err()
                    {
                        corrupt = true;
                        break;
                    }
                }
            }
        }

        self.cold_climb = cold_buf;
        drop(work);

        if corrupt {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled: state.settled,
            };
        }

        if let Some(de) = state.same_edge_de {
            return QueryResult::Found(Found {
                weight: state.best,
                des: vec![de],
                sides: Vec::new(),
                same_edge: true,
                settled: state.settled,
            });
        }

        if let Some(ref plan) = enclave {
            let mut best_direct: Option<(f32, bool)> = None;
            if let Some((c, _)) = plan.direct_enc
                && c <= state.best
            {
                best_direct = Some((c, true));
            }
            if let Some((c, _, _)) = plan.single_pub
                && c <= state.best
                && best_direct.is_none_or(|(b, _)| c < b)
            {
                best_direct = Some((c, false));
            }
            if let Some((cand_cost, is_enc_only)) = best_direct {
                let mut des = Vec::new();
                if is_enc_only {
                    let (_, node) = plan.direct_enc.unwrap();
                    plan.prefix_edges(node, &mut des);
                } else {
                    let (_, fi, bi) = plan.single_pub.unwrap();
                    let fs = &plan.fwd_seeds[fi];
                    let bs = &plan.bwd_seeds[bi];
                    plan.prefix_edges(fs.enc_node, &mut des);
                    des.push(fs.de);
                    plan.suffix_edges(bs.enc_node, &mut des);
                }
                if m.has_via_bans() && !passes_via_bans(g, is_car, &des) {
                    return QueryResult::Fallback {
                        reason: Outcome::ViaBanFallback,
                        settled: state.settled,
                    };
                }
                let vtarget = VerifyTarget {
                    src,
                    dst,
                    des: &des,
                    cch_cost: cand_cost,
                };
                let Some(exact_weight) = verify_and_score_inner::<false>(g, m, is_car, Some(&plan.ends), &mut reader, vtarget).map(|(c, _, _)| c) else {
                    return QueryResult::Fallback {
                        reason: Outcome::UnpackFallback,
                        settled: state.settled,
                    };
                };
                return QueryResult::Found(Found {
                    weight: exact_weight,
                    des,
                    sides: Vec::new(),
                    same_edge: false,
                    settled: state.settled,
                });
            }
        }

        let Some(meet) = state.meet else {
            if let Some(t0) = t_start {
                *climb_ns = t0.elapsed().as_nanos() as u64;
            }
            return QueryResult::NoRoute { settled: state.settled };
        };

        if let Some(t0) = t_start {
            *climb_ns = t0.elapsed().as_nanos() as u64;
        }
        let t_unpack = TIMED.then(std::time::Instant::now);
        let ctx = UnpackCtxV2::new(v2, g, m);
        let target = UnpackTarget {
            src,
            dst,
            ends: [seed.sf, seed.sb, seed.tf, seed.tb],
            meet,
            best: state.best,
            settled: state.settled,
            cold,
            enclave: enclave.as_ref(),
        };
        let res = self.unpack_best_meeting_v2(&ctx, &mut reader, target);
        if let Some(tu) = t_unpack {
            *unpack_ns = tu.elapsed().as_nanos() as u64;
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_snap_ends_v2(
        &mut self,
        tt: &TurnTable,
        v2: &V2Data,
        g: &Graph,
        is_car: bool,
        reader: &mut MetricReader<'_, '_>,
        src: &Snap,
        dst: &Snap,
    ) -> SeedStateV2 {
        let h = &*tt.topology;
        let (es, et) = (src.edge, dst.edge);
        let (sf, sb) = (es * 2, es * 2 + 1);
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_sf = public_weight_fast(g, is_car, reader, sf);
        let w_sb = public_weight_fast(g, is_car, reader, sb);
        let w_tf = public_weight_fast(g, is_car, reader, tf);
        let w_tb = public_weight_fast(g, is_car, reader, tb);

        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        if es == et {
            if dst.frac >= src.frac && w_sf.is_finite() {
                best = portion(w_sf, dst.frac - src.frac);
                same_edge_de = Some(sf);
            }
            if dst.frac <= src.frac && w_sb.is_finite() {
                let c = portion(w_sb, src.frac - dst.frac);
                if c < best {
                    best = c;
                    same_edge_de = Some(sb);
                }
            }
        }

        let mut chains1 = [0u32; 4];
        let mut fwd_seeds = [NONE; 2];
        let mut bwd_seeds = [NONE; 2];
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let pos = v2.rank_to_pos(h.rank[v as usize]);
            let (id, off) = self.fwd.ensure_with_deg(pos, arcs.len(), FwdParent::EMPTY);
            if cost < self.fwd.dist[off + port] {
                self.fwd.dist[off + port] = cost;
                self.fwd.parent[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.fwd.nodes[id].min_dist {
                    self.fwd.nodes[id].min_dist = cost;
                }
                if !self.fwd.nodes[id].counted {
                    self.fwd.nodes[id].counted = true;
                    active_f += 1;
                }
            }
            fwd_seeds[idx] = pos;
            chains1[idx] = pos + 1;
        }

        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let pos = v2.rank_to_pos(h.rank[v as usize]);
            let (id, off) = self.bwd.ensure_with_deg(pos, arcs.len(), BwdParent::EMPTY);
            if cost < self.bwd.dist[off + port] {
                self.bwd.dist[off + port] = cost;
                self.bwd.parent[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.bwd.nodes[id].min_dist {
                    self.bwd.nodes[id].min_dist = cost;
                }
                if !self.bwd.nodes[id].counted {
                    self.bwd.nodes[id].counted = true;
                    active_b += 1;
                }
            }
            bwd_seeds[idx] = pos;
            chains1[2 + idx] = pos + 1;
        }

        for i in 0..4 {
            if chains1[i] != 0 && chains1[..i].contains(&chains1[i]) {
                chains1[i] = 0;
            }
        }

        SeedStateV2 {
            sf,
            sb,
            tf,
            tb,
            best,
            same_edge_de,
            chains1,
            fwd_seeds,
            bwd_seeds,
            extra_heap: BinaryHeap::new(),
            last_pos: NONE,
            active_f,
            active_b,
        }
    }

    fn seed_enclave_ends_v2(&mut self, v2: &V2Data, g: &Graph, plan: &EnclavePlan, src: &Snap, dst: &Snap) -> SeedStateV2 {
        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        if let Some((c, de)) = plan.same_edge {
            best = c;
            same_edge_de = Some(de);
        }
        if let Some((c, _)) = plan.direct_enc
            && c < best
        {
            best = c;
            same_edge_de = None;
        }
        if let Some((c, _, _)) = plan.single_pub
            && c < best
        {
            best = c;
            same_edge_de = None;
        }

        let mut extra_heap = BinaryHeap::with_capacity(plan.fwd_seeds.len() + plan.bwd_seeds.len());
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, fs) in plan.fwd_seeds.iter().enumerate() {
            if fs.seed_cost >= best {
                continue;
            }
            let pos = v2.rank_to_pos(fs.rank);
            let deg = g.out_arcs(g.head(fs.de)).len();
            let (id, off) = self.fwd.ensure_with_deg(pos, deg, FwdParent::EMPTY);
            if fs.seed_cost < self.fwd.dist[off + fs.port as usize] {
                self.fwd.dist[off + fs.port as usize] = fs.seed_cost;
                self.fwd.parent[off + fs.port as usize] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if fs.seed_cost < self.fwd.nodes[id].min_dist {
                    self.fwd.nodes[id].min_dist = fs.seed_cost;
                }
                if !self.fwd.nodes[id].counted {
                    self.fwd.nodes[id].counted = true;
                    active_f += 1;
                }
            }
            extra_heap.push(pos);
        }

        for (idx, bs) in plan.bwd_seeds.iter().enumerate() {
            if bs.seed_cost >= best {
                continue;
            }
            let pos = v2.rank_to_pos(bs.rank);
            let deg = g.out_arcs(g.tail(bs.de)).len();
            let (id, off) = self.bwd.ensure_with_deg(pos, deg, BwdParent::EMPTY);
            if bs.seed_cost < self.bwd.dist[off + bs.port as usize] {
                self.bwd.dist[off + bs.port as usize] = bs.seed_cost;
                self.bwd.parent[off + bs.port as usize] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if bs.seed_cost < self.bwd.nodes[id].min_dist {
                    self.bwd.nodes[id].min_dist = bs.seed_cost;
                }
                if !self.bwd.nodes[id].counted {
                    self.bwd.nodes[id].counted = true;
                    active_b += 1;
                }
            }
            extra_heap.push(pos);
        }

        SeedStateV2 {
            sf: src.edge * 2,
            sb: src.edge * 2 + 1,
            tf: dst.edge * 2,
            tb: dst.edge * 2 + 1,
            best,
            same_edge_de,
            chains1: [0; 4],
            fwd_seeds: [NONE; 2],
            bwd_seeds: [NONE; 2],
            extra_heap,
            last_pos: NONE,
            active_f,
            active_b,
        }
    }

    fn climb_forward_and_meet_v2_hot(&mut self, v2: &V2Data, x_pos: u32, rec: &HotClimbView<'_>, args: FwdStepArgs, state: &mut MeetState) -> Result<(), ()> {
        let d = rec.deg;
        let t_star = rec.t_star;
        let mut prune_b = args.prune_b;

        self.out_f.clear();
        self.out_f.resize(d, INF);
        self.best_in_p.clear();
        self.best_in_p.resize(d, 0);

        // Hot junction: read closed `T^*_v` directly from contiguous aligned `&[f32]`.
        for p in 0..d {
            let df = self.fwd.dist[args.f_lo + p];
            if df + prune_b >= state.best {
                continue;
            }
            let row = &t_star[p * d..(p + 1) * d];
            for (q, &t) in row.iter().enumerate() {
                if t.is_nan() || t < 0.0 {
                    return Err(());
                }
                if t < INF {
                    let c = df + t;
                    if c < self.out_f[q] {
                        self.out_f[q] = c;
                        self.best_in_p[q] = p as u16;
                    }
                }
            }
        }

        let mut best_improved = false;
        if args.can_meet {
            for q in 0..d {
                let of = self.out_f[q];
                let db = self.bwd.dist[args.b_lo + q];
                if of < state.best && db < state.best {
                    let total = of + db;
                    if total < state.best {
                        state.best = total;
                        state.meet = Some((x_pos, self.best_in_p[q], q as u16));
                        state.same_edge_de = None;
                        best_improved = true;
                    }
                }
            }
        }
        if best_improved {
            let best = state.best;
            state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
            state.min_b_dirty = false;
            prune_b = if args.b_active { state.min_b.min(args.b_min_at_x) } else { state.min_b };
            state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d + prune_b >= best);
            state.min_f_dirty = false;
        }

        let out_f = &self.out_f[..d];
        let best_in_p = &self.best_in_p[..d];
        if rec.tot_up > 0 && out_f.iter().any(|&c| c + prune_b < state.best) {
            let fwd = &mut self.fwd;
            let min_f_dirty = state.min_f_dirty;
            let min_f = &mut state.min_f;
            let active_f = &mut state.active_f;
            let best = state.best;
            rec.scan_arcs::<true, (u32, Option<(usize, usize)>), ()>(
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), _idx, a, b, w_arc| {
                    if a >= d {
                        return Err(());
                    }
                    let cand = out_f[a] + w_arc;
                    if cand + prune_b >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = fwd.ensure_v2(y_pos, FwdParent::EMPTY, v2).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if b >= fwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    fwd.relax_slot(
                        slot,
                        b,
                        cand,
                        FwdParent {
                            from_rank: x_pos,
                            w: w_arc,
                            from_in_port: best_in_p[a],
                            from_out_port: a as u16,
                            seg_idx: 0,
                        },
                        DirProgress {
                            best_min: min_f,
                            dirty: min_f_dirty,
                            active: active_f,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn sweep_backward_v2_hot(&mut self, v2: &V2Data, x_pos: u32, rec: &HotClimbView<'_>, args: BwdStepArgs, state: &mut MeetState) -> Result<(), ()> {
        if args.b_min_at_x + args.prune_f >= state.best {
            return Ok(());
        }
        let d = rec.deg;
        let t_star = rec.t_star;

        self.in_b.clear();
        self.in_b.resize(d, INF);
        self.best_out_q.clear();
        self.best_out_q.resize(d, 0);

        for p in 0..d {
            let row = &t_star[p * d..(p + 1) * d];
            let mut best_p = INF;
            let mut best_q = 0u16;
            for (q, &t) in row.iter().enumerate() {
                if t.is_finite() {
                    let db = self.bwd.dist[args.b_lo + q];
                    if db + args.prune_f < state.best {
                        let c = t + db;
                        if c < best_p {
                            best_p = c;
                            best_q = q as u16;
                        }
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }

        let in_b = &self.in_b[..d];
        let best_out_q = &self.best_out_q[..d];
        if in_b.iter().any(|&c| c + args.prune_f < state.best) {
            let bwd = &mut self.bwd;
            let min_b_dirty = state.min_b_dirty;
            let min_b = &mut state.min_b;
            let active_b = &mut state.active_b;
            let best = state.best;
            let prune_f = args.prune_f;
            rec.scan_arcs::<false, (u32, Option<(usize, usize)>), ()>(
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), _idx, a, b, w_arc| {
                    if b >= d {
                        return Err(());
                    }
                    let cand = w_arc + in_b[b];
                    if cand + prune_f >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = bwd.ensure_v2(y_pos, BwdParent::EMPTY, v2).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if a >= bwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    bwd.relax_slot(
                        slot,
                        a,
                        cand,
                        BwdParent {
                            to_rank: x_pos,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: best_out_q[b],
                            seg_idx: 0,
                        },
                        DirProgress {
                            best_min: min_b,
                            dirty: min_b_dirty,
                            active: active_b,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn climb_forward_and_meet_v2_cold(
        &mut self,
        node: &ColdNodeCtx<'_, '_>,
        args: FwdStepArgs,
        shared: &mut SharedTurnPrep,
        state: &mut MeetState,
    ) -> Result<(), ()> {
        let d = node.arcs.len();
        let mut prune_b = args.prune_b;

        self.out_f.clear();
        self.out_f.resize(d, INF);
        self.best_in_p.clear();
        self.best_in_p.resize(d, 0);

        for &le in node.rec.loops {
            let p = le.p as usize;
            let q = le.q as usize;
            if p >= d || q >= d {
                return Err(());
            }
            let df = self.fwd.dist[args.f_lo + p];
            if df + prune_b < state.best {
                let c = df + le.w;
                if c < self.out_f[q] {
                    self.out_f[q] = c;
                    self.best_in_p[q] = le.p;
                }
            }
        }

        let mut q_mask = 0u16;
        if node.use_mask {
            q_mask = node.rec.collect_port_mask::<true>(node.full_mask);
            if args.can_meet && q_mask != node.full_mask {
                for q in 0..d {
                    if args.f_min_at_x + self.bwd.dist[args.b_lo + q] < state.best {
                        q_mask |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask {
            let mut min_p = 0usize;
            let mut min_df = INF;
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df < min_df {
                    min_df = df;
                    min_p = p;
                }
            }
            for step in 0..d {
                let p = if step == 0 {
                    min_p
                } else if step <= min_p {
                    step - 1
                } else {
                    step
                };
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                let mut eff_q = 0u16;
                let mut mq = q_mask;
                while mq != 0 {
                    let q = mq.trailing_zeros() as usize;
                    mq &= mq - 1;
                    if df < self.out_f[q] {
                        eff_q |= 1u16 << q;
                    }
                }
                let do_b = shared.share_turns && (shared.p_mask_b & (1u16 << p)) != 0 && shared.q_mask_b != 0;
                let mut eff_q_b = 0u16;
                if do_b {
                    let cur_in_b = self.in_b[p];
                    let mut mb = shared.q_mask_b;
                    while mb != 0 {
                        let q = mb.trailing_zeros() as usize;
                        mb &= mb - 1;
                        if self.bwd.dist[args.b_lo + q] < cur_in_b {
                            eff_q_b |= 1u16 << q;
                        }
                    }
                    if eff_q_b == 0 {
                        shared.b_done_p_mask |= 1u16 << p;
                    }
                }
                let combined = eff_q | eff_q_b;
                if combined == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (combined & (1u16 << q)) != 0);
                if eff_q_b != 0 {
                    let mut best_p = self.in_b[p];
                    let mut best_q = self.best_out_q[p];
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            if (eff_q & (1u16 << q)) != 0 {
                                let cf = df + t;
                                if cf < self.out_f[q] {
                                    self.out_f[q] = cf;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                            if (eff_q_b & (1u16 << q)) != 0 {
                                let cb = t + self.bwd.dist[args.b_lo + q];
                                if cb < best_p {
                                    best_p = cb;
                                    best_q = q as u16;
                                }
                            }
                        }
                    }
                    self.in_b[p] = best_p;
                    self.best_out_q[p] = best_q;
                    shared.b_done_p_mask |= 1u16 << p;
                } else {
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = p as u16;
                            }
                        }
                    }
                }
            }
        } else {
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                node.m.turns_from(node.arcs[p] ^ 1, &mut self.turns);
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < self.out_f[q] {
                            self.out_f[q] = c;
                            self.best_in_p[q] = p as u16;
                        }
                    }
                }
            }
        }

        let mut best_improved = false;
        if args.can_meet {
            for q in 0..d {
                let of = self.out_f[q];
                let db = self.bwd.dist[args.b_lo + q];
                if of < state.best && db < state.best {
                    let total = of + db;
                    if total < state.best {
                        state.best = total;
                        state.meet = Some((node.x_pos, self.best_in_p[q], q as u16));
                        state.same_edge_de = None;
                        best_improved = true;
                    }
                }
            }
        }
        if best_improved {
            let best = state.best;
            state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
            state.min_b_dirty = false;
            prune_b = if args.b_active { state.min_b.min(args.b_min_at_x) } else { state.min_b };
            state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d + prune_b >= best);
            state.min_f_dirty = false;
        }

        let out_f = &self.out_f[..d];
        let best_in_p = &self.best_in_p[..d];
        if node.rec.tot_up > 0 && out_f.iter().any(|&c| c + prune_b < state.best) {
            let fwd = &mut self.fwd;
            let min_f_dirty = state.min_f_dirty;
            let min_f = &mut state.min_f;
            let active_f = &mut state.active_f;
            let best = state.best;
            node.rec.scan_arcs::<true, (u32, Option<(usize, usize)>), ()>(
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), _idx, a, b, w_arc| {
                    if a >= d {
                        return Err(());
                    }
                    let cand = out_f[a] + w_arc;
                    if cand + prune_b >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = fwd.ensure_v2(y_pos, FwdParent::EMPTY, node.v2).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if b >= fwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    fwd.relax_slot(
                        slot,
                        b,
                        cand,
                        FwdParent {
                            from_rank: node.x_pos,
                            w: w_arc,
                            from_in_port: best_in_p[a],
                            from_out_port: a as u16,
                            seg_idx: 0,
                        },
                        DirProgress {
                            best_min: min_f,
                            dirty: min_f_dirty,
                            active: active_f,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn sweep_backward_v2_cold(&mut self, node: &ColdNodeCtx<'_, '_>, args: BwdStepArgs, shared: &SharedTurnPrep, state: &mut MeetState) -> Result<(), ()> {
        if args.b_min_at_x + args.prune_f >= state.best {
            return Ok(());
        }
        let d = node.arcs.len();
        let mut p_mask_b = shared.p_mask_b;
        let mut q_mask_b = shared.q_mask_b;

        if !shared.share_turns {
            self.init_bwd_turn_bufs(d, node.rec.loops, args.b_lo, args.prune_f, state.best);
            if node.use_mask {
                p_mask_b = node.rec.collect_port_mask::<false>(node.full_mask);
                for q in 0..d {
                    if self.bwd.dist[args.b_lo + q] + args.prune_f < state.best {
                        q_mask_b |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask && q_mask_b == 0 {
            return Ok(());
        }

        let rem_p = p_mask_b & !shared.b_done_p_mask;
        for p in 0..d {
            if node.use_mask && (rem_p & (1u16 << p)) == 0 {
                continue;
            }
            let mut best_p = self.in_b[p];
            let mut best_q = self.best_out_q[p];
            if node.use_mask {
                let mut eff_q_b = 0u16;
                let mut mb = q_mask_b;
                while mb != 0 {
                    let q = mb.trailing_zeros() as usize;
                    mb &= mb - 1;
                    if self.bwd.dist[args.b_lo + q] < best_p {
                        eff_q_b |= 1u16 << q;
                    }
                }
                if eff_q_b == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (eff_q_b & (1u16 << q)) != 0);
            } else {
                node.m.turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| {
                    let db = self.bwd.dist[args.b_lo + q];
                    db < best_p && db + args.prune_f < state.best
                });
            }
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = t + self.bwd.dist[args.b_lo + q];
                    if c < best_p {
                        best_p = c;
                        best_q = q as u16;
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }

        let in_b = &self.in_b[..d];
        let best_out_q = &self.best_out_q[..d];
        if in_b.iter().any(|&c| c + args.prune_f < state.best) {
            let bwd = &mut self.bwd;
            let min_b_dirty = state.min_b_dirty;
            let min_b = &mut state.min_b;
            let active_b = &mut state.active_b;
            let best = state.best;
            let prune_f = args.prune_f;
            node.rec.scan_arcs::<false, (u32, Option<(usize, usize)>), ()>(
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), _idx, a, b, w_arc| {
                    if b >= d {
                        return Err(());
                    }
                    let cand = w_arc + in_b[b];
                    if cand + prune_f >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = bwd.ensure_v2(y_pos, BwdParent::EMPTY, node.v2).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if a >= bwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    bwd.relax_slot(
                        slot,
                        a,
                        cand,
                        BwdParent {
                            to_rank: node.x_pos,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: best_out_q[b],
                            seg_idx: 0,
                        },
                        DirProgress {
                            best_min: min_b,
                            dirty: min_b_dirty,
                            active: active_b,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn unpack_best_meeting_v2(&mut self, ctx: &UnpackCtxV2<'_, '_>, reader: &mut MetricReader<'_, '_>, target: UnpackTarget<'_>) -> QueryResult {
        let [sf, sb, tf, tb] = target.ends;
        let (meet_pos, meet_in, meet_out) = target.meet;
        let settled = target.settled;
        let (v2, g) = (ctx.v2, ctx.g);

        self.fwd_chain.clear();
        let mut cur_p = meet_pos;
        let mut cur_in = meet_in;
        let (start_de, start_enc_node) = loop {
            let (_, off) = unpack_node_ref(self.fwd.slot.get(cur_p), &self.fwd.nodes);
            let p = self.fwd.parent[off + cur_in as usize];
            if p.from_rank == NONE {
                break if let Some(plan) = target.enclave {
                    let s: &EnclaveSeed = &plan.fwd_seeds[p.from_out_port as usize];
                    (s.de, s.enc_node)
                } else {
                    (if p.from_out_port == 0 { sf } else { sb }, NONE)
                };
            }
            self.fwd_chain.push(ShortcutStep {
                u: p.from_rank,
                v: cur_p,
                out_port: p.from_out_port,
                in_port: cur_in,
                w: p.w,
                turn_in_u: p.from_in_port,
                turn_out_v: 0,
                seg_idx: p.seg_idx,
            });
            cur_p = p.from_rank;
            cur_in = p.from_in_port;
        };
        self.fwd_chain.reverse();

        self.bwd_chain.clear();
        let mut cur_p = meet_pos;
        let mut cur_out = meet_out;
        let (end_de, end_enc_node) = loop {
            let (_, off) = unpack_node_ref(self.bwd.slot.get(cur_p), &self.bwd.nodes);
            let p = self.bwd.parent[off + cur_out as usize];
            if p.to_rank == NONE {
                break if let Some(plan) = target.enclave {
                    let s: &EnclaveSeed = &plan.bwd_seeds[p.to_in_port as usize];
                    (s.de, s.enc_node)
                } else {
                    (if p.to_in_port == 0 { tf } else { tb }, NONE)
                };
            }
            self.bwd_chain.push(ShortcutStep {
                u: cur_p,
                v: p.to_rank,
                out_port: cur_out,
                in_port: p.to_in_port,
                w: p.w,
                turn_in_u: 0,
                turn_out_v: p.to_out_port,
                seg_idx: p.seg_idx,
            });
            cur_p = p.to_rank;
            cur_out = p.to_out_port;
        };

        let mut des = Vec::with_capacity(128);
        if let Some(plan) = target.enclave {
            plan.prefix_edges(start_enc_node, &mut des);
        }
        des.push(start_de);
        self.unpack.stack.clear();

        for step in &self.fwd_chain {
            if v2.record_has_loops(step.u) {
                self.unpack.stack.push(UnpackTask::TurnLoopV2 {
                    z_pos: step.u,
                    p: step.turn_in_u,
                    q: step.out_port,
                });
            }
            let Some(mid_pos) = v2.resolve_arc_mid(step.u, step.v, step.out_port, step.in_port, step.w, true) else {
                return QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    settled,
                };
            };
            self.unpack.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
                u_pos: step.u,
                v_pos: step.v,
                mid_pos,
                expected_w: step.w,
                a: step.out_port,
                b: step.in_port,
            }));
        }
        if v2.record_has_loops(meet_pos) {
            self.unpack.stack.push(UnpackTask::TurnLoopV2 {
                z_pos: meet_pos,
                p: meet_in,
                q: meet_out,
            });
        }
        for step in &self.bwd_chain {
            let Some(mid_pos) = v2.resolve_arc_mid(step.v, step.u, step.out_port, step.in_port, step.w, false) else {
                return QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    settled,
                };
            };
            self.unpack.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
                u_pos: step.u,
                v_pos: step.v,
                mid_pos,
                expected_w: step.w,
                a: step.out_port,
                b: step.in_port,
            }));
            if v2.record_has_loops(step.v) {
                self.unpack.stack.push(UnpackTask::TurnLoopV2 {
                    z_pos: step.v,
                    p: step.in_port,
                    q: step.turn_out_v,
                });
            }
        }
        self.unpack.stack.reverse();

        let unpack_cold = if target.cold.any() {
            target.cold
        } else {
            probe_unpack_coldness_v2(v2, g, &self.unpack.stack)
        };
        let unpack_res = if unpack_cold.any() {
            run_unpack_cold_v2(ctx, reader, &mut self.unpack, &mut self.prefetch, unpack_cold, &mut des)
        } else {
            run_unpack_v2(ctx, reader, &mut self.unpack, None, &mut des)
        };
        if unpack_res.is_err() {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        }
        des.push(end_de);
        if let Some(plan) = target.enclave {
            plan.suffix_edges(end_enc_node, &mut des);
        }

        if ctx.m.has_via_bans() && !passes_via_bans(g, ctx.is_car, &des) {
            return QueryResult::Fallback {
                reason: Outcome::ViaBanFallback,
                settled,
            };
        }

        let vtarget = VerifyTarget {
            src: target.src,
            dst: target.dst,
            des: &des,
            cch_cost: target.best,
        };
        let ends = target.enclave.map(|p| &p.ends);
        let Some(exact_weight) = verify_and_score_inner::<false>(g, ctx.m, ctx.is_car, ends, reader, vtarget).map(|(c, _, _)| c) else {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        };

        QueryResult::Found(Found {
            weight: exact_weight,
            des,
            sides: Vec::new(),
            same_edge: false,
            settled,
        })
    }

    // ========================================================================
    // SWTTCH03 Parametric Bidirectional Elimination-Tree Query (`pos` descending)
    // ========================================================================

    /// Climb-only exact minimum cost for a pinned-exact `SWTTCH03` rung
    /// (`base_m.p.distance_influence`), without shortcut unpacking.
    ///
    /// Includes the same-edge direct candidate (`src.edge == dst.edge`) and
    /// fails closed (`None`) on non-V3 tables, heading-restricted snaps, unpinned
    /// `d`, cars, overlays, private rider ends, disconnect, budget stop, or
    /// corruption.
    pub(crate) fn parametric_exact_min_cost(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        base_m: &Metric,
        src: &Snap,
        dst: &Snap,
        control: &SearchControl,
    ) -> (Option<f32>, usize) {
        let TurnTableRepr::V3(v3) = &tt.repr else {
            return (None, 0);
        };
        let d_param = base_m.p.distance_influence;
        if src.dir.is_some()
            || dst.dir.is_some()
            || base_m.is_car()
            || base_m.has_overlay()
            || base_m.sided()
            || base_m.p.alleycat
            || !base_m.nonnegative_turns()
            || base_m.rider_view().is_some()
            || !v3.spec().is_pinned_exact(d_param)
        {
            return (None, 0);
        }
        let mut reader = base_m.fast_reader();
        match self.climb_v3(tt, v3, g, base_m, &mut reader, src, dst, control) {
            ClimbV3Outcome::SameEdge { best, settled, .. } | ClimbV3Outcome::Meet { best, settled, .. } => {
                if best.is_finite() && best >= 0.0 {
                    (Some(best), settled)
                } else {
                    (None, settled)
                }
            }
            ClimbV3Outcome::NoRoute { settled }
            | ClimbV3Outcome::Stopped { settled, .. }
            | ClimbV3Outcome::Corrupt { settled }
            | ClimbV3Outcome::Ineligible { settled } => (None, settled),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn climb_v3(
        &mut self,
        tt: &TurnTable,
        v3: &V3Data,
        g: &Graph,
        m: &Metric,
        reader: &mut MetricReader<'_, '_>,
        src: &Snap,
        dst: &Snap,
        control: &SearchControl,
    ) -> ClimbV3Outcome {
        let d_param = m.p.distance_influence;
        if m.is_car() || !v3.spec().contains(d_param) {
            return ClimbV3Outcome::Ineligible { settled: 0 };
        }
        let eval_mode = v3.eval_mode(d_param);
        self.reset();

        let Some(seed) = self.seed_snap_ends_v3(tt, v3, g, reader, src, dst) else {
            return ClimbV3Outcome::Corrupt { settled: 0 };
        };
        self.prefetch.reset_session();
        let cold = if seed.active_f > 0 && seed.active_b > 0 {
            prefetch_climb_v3(tt, v3, g, m, &seed.fwd_seeds, &seed.bwd_seeds, &mut self.prefetch).cold
        } else {
            Coldness::default()
        };

        let mut chains1 = seed.chains1;
        let mut state = MeetState {
            best: seed.best,
            same_edge_de: seed.same_edge_de,
            meet: None,
            active_f: seed.active_f,
            active_b: seed.active_b,
            min_f: INF,
            min_b: INF,
            min_f_dirty: true,
            min_b_dirty: true,
            settled: 0,
        };

        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb_v3);
        let mut hot_t_star = std::mem::take(&mut self.hot_t_star);
        let mut cold_loops_eval = std::mem::take(&mut self.cold_loops_eval);
        let mut corrupt = false;

        while state.active_f > 0 && state.active_b > 0 {
            if state.best.is_finite() {
                let best = state.best;
                if state.min_f_dirty {
                    state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d >= best);
                    state.min_f_dirty = false;
                }
                if state.min_b_dirty {
                    state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
                    state.min_b_dirty = false;
                }
                if state.active_f == 0 || state.active_b == 0 || state.min_f + state.min_b >= state.best {
                    break;
                }
            }
            let prune_b = if state.best.is_finite() { state.min_b } else { 0.0 };
            let mut prune_f = if state.best.is_finite() { state.min_f } else { 0.0 };

            let max1 = chains1[0].max(chains1[1]).max(chains1[2]).max(chains1[3]);
            if max1 == 0 {
                break;
            }
            let (x_pos, x1) = (max1 - 1, max1);

            let f_packed = self.fwd.slot.get(x_pos);
            let b_packed = self.bwd.slot.get(x_pos);
            let (f_id, f_lo) = if f_packed != NONE {
                unpack_node_ref(f_packed, &self.fwd.nodes)
            } else {
                (0, 0)
            };
            let (b_id, b_lo) = if b_packed != NONE {
                unpack_node_ref(b_packed, &self.bwd.nodes)
            } else {
                (0, 0)
            };
            let mut f_min_at_x = INF;
            let f_active = if f_packed != NONE {
                let slot = &mut self.fwd.nodes[f_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_f -= 1;
                    f_min_at_x = slot.min_dist;
                    if state.best.is_finite() && f_min_at_x <= state.min_f {
                        state.min_f_dirty = true;
                    }
                    f_min_at_x + prune_b < state.best
                } else {
                    false
                }
            } else {
                false
            };
            let mut b_min_at_x = INF;
            let b_active = if b_packed != NONE {
                let slot = &mut self.bwd.nodes[b_id];
                if slot.counted {
                    slot.counted = false;
                    state.active_b -= 1;
                    b_min_at_x = slot.min_dist;
                    if state.best.is_finite() && b_min_at_x <= state.min_b {
                        state.min_b_dirty = true;
                    }
                    b_min_at_x + prune_f < state.best
                } else {
                    false
                }
            } else {
                false
            };

            if !f_active && !b_active {
                let Some(parent_pos) = v3.record_parent_pos(x_pos) else {
                    corrupt = true;
                    break;
                };
                advance_chains_v2(&mut chains1, x1, parent_pos);
                continue;
            }
            if let Some(reason) = work.settle(state.settled) {
                self.cold_climb_v3 = cold_buf;
                self.hot_t_star = hot_t_star;
                self.cold_loops_eval = cold_loops_eval;
                return ClimbV3Outcome::Stopped {
                    reason,
                    settled: state.settled,
                };
            }
            state.settled += 1;

            let can_meet = f_active && b_packed != NONE && f_min_at_x + self.bwd.nodes[b_id].min_dist < state.best;

            if v3.is_hot(x_pos) {
                let Some(rec) = v3.hot_climb_fast(x_pos) else {
                    corrupt = true;
                    break;
                };
                if (f_active && rec.deg != self.fwd.nodes[f_id].deg as usize) || (b_packed != NONE && rec.deg != self.bwd.nodes[b_id].deg as usize) {
                    corrupt = true;
                    break;
                }
                advance_chains_v2(&mut chains1, x1, rec.parent_pos);
                let need_f = f_active && (can_meet || rec.tot_up_entries > 0);
                let need_b = b_active && rec.tot_dn_entries > 0;
                if !need_f && !need_b {
                    continue;
                }
                let t_star: &[f32] = if rec.has_loops() {
                    if !rec.eval_loop_matrix_mode(d_param, eval_mode, &mut hot_t_star) {
                        corrupt = true;
                        break;
                    }
                    &hot_t_star
                } else {
                    rec.t_raw
                };
                if need_f
                    && self
                        .climb_forward_and_meet_v3_hot(
                            v3,
                            x_pos,
                            &rec,
                            t_star,
                            d_param,
                            eval_mode,
                            FwdStepArgs {
                                f_lo,
                                b_lo,
                                f_min_at_x,
                                b_min_at_x,
                                b_active,
                                can_meet,
                                up_lo: 0,
                                up_hi: rec.tot_up_entries,
                                prune_b,
                            },
                            &mut state,
                        )
                        .is_err()
                {
                    corrupt = true;
                    break;
                }
                if need_b {
                    if state.best.is_finite() && !state.min_f_dirty {
                        prune_f = state.min_f;
                    }
                    if self
                        .sweep_backward_v3_hot(
                            v3,
                            x_pos,
                            &rec,
                            t_star,
                            d_param,
                            eval_mode,
                            BwdStepArgs {
                                b_lo,
                                b_min_at_x,
                                dn_lo: 0,
                                dn_hi: rec.tot_dn_entries,
                                prune_f,
                            },
                            &mut state,
                        )
                        .is_err()
                    {
                        corrupt = true;
                        break;
                    }
                }
            } else {
                let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                    corrupt = true;
                    break;
                };
                advance_chains_v2(&mut chains1, x1, cold_rec.parent_pos);
                let need_f = f_active && (can_meet || cold_rec.tot_up_entries > 0);
                let need_b = b_active && cold_rec.tot_dn_entries > 0;
                if !need_f && !need_b {
                    continue;
                }
                if (cold_rec.node_id as usize) >= g.n_nodes() {
                    corrupt = true;
                    break;
                }
                let arcs = g.out_arcs(cold_rec.node_id);
                let d = arcs.len();
                if d != cold_rec.deg || (f_active && d != self.fwd.nodes[f_id].deg as usize) || (b_packed != NONE && d != self.bwd.nodes[b_id].deg as usize) {
                    corrupt = true;
                    break;
                }
                cold_loops_eval.clear();
                for l in cold_rec.loops {
                    let s0 = l.seg_start as usize;
                    let s1 = s0 + usize::from(l.seg_len);
                    let (w, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                    if !w.is_finite() || w < 0.0 {
                        corrupt = true;
                        break;
                    }
                    cold_loops_eval.push(LoopEntry { p: l.p, q: l.q, w });
                }
                if corrupt {
                    break;
                }
                let use_mask = d <= 16;
                let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                let share_turns = need_f && need_b && use_mask;
                let mut shared = SharedTurnPrep {
                    share_turns,
                    p_mask_b: 0,
                    q_mask_b: 0,
                    b_done_p_mask: 0,
                };
                if share_turns {
                    self.init_bwd_turn_bufs(d, &cold_loops_eval, b_lo, prune_f, state.best);
                    shared.p_mask_b = cold_rec.collect_port_mask::<false>(full_mask);
                    for q in 0..d {
                        if self.bwd.dist[b_lo + q] + prune_f < state.best {
                            shared.q_mask_b |= 1u16 << q;
                        }
                    }
                }
                let cold_ctx = ColdNodeCtxV3 {
                    v3,
                    m,
                    x_pos,
                    rec: &cold_rec,
                    loops_eval: &cold_loops_eval,
                    d_param,
                    eval_mode,
                    arcs,
                    use_mask,
                    full_mask,
                };
                if need_f
                    && self
                        .climb_forward_and_meet_v3_cold(
                            &cold_ctx,
                            FwdStepArgs {
                                f_lo,
                                b_lo,
                                f_min_at_x,
                                b_min_at_x,
                                b_active,
                                can_meet,
                                up_lo: 0,
                                up_hi: cold_rec.tot_up_entries,
                                prune_b,
                            },
                            &mut shared,
                            &mut state,
                        )
                        .is_err()
                {
                    corrupt = true;
                    break;
                }
                if need_b {
                    if state.best.is_finite() && !state.min_f_dirty {
                        prune_f = state.min_f;
                    }
                    if self
                        .sweep_backward_v3_cold(
                            &cold_ctx,
                            BwdStepArgs {
                                b_lo,
                                b_min_at_x,
                                dn_lo: 0,
                                dn_hi: cold_rec.tot_dn_entries,
                                prune_f,
                            },
                            &shared,
                            &mut state,
                        )
                        .is_err()
                    {
                        corrupt = true;
                        break;
                    }
                }
            }
        }

        self.cold_climb_v3 = cold_buf;
        self.hot_t_star = hot_t_star;
        self.cold_loops_eval = cold_loops_eval;
        drop(work);

        if corrupt {
            return ClimbV3Outcome::Corrupt { settled: state.settled };
        }
        if let Some(de) = state.same_edge_de {
            return ClimbV3Outcome::SameEdge {
                de,
                best: state.best,
                settled: state.settled,
            };
        }
        let Some(meet) = state.meet else {
            return ClimbV3Outcome::NoRoute { settled: state.settled };
        };
        ClimbV3Outcome::Meet {
            ends: [seed.sf, seed.sb, seed.tf, seed.tb],
            meet,
            best: state.best,
            settled: state.settled,
            cold,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_v3<const TIMED: bool>(
        &mut self,
        tt: &TurnTable,
        v3: &V3Data,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        control: &SearchControl,
        climb_ns: &mut u64,
        unpack_ns: &mut u64,
    ) -> QueryResult {
        let d_param = m.p.distance_influence;
        if m.is_car() || !v3.spec().contains(d_param) {
            return QueryResult::Fallback {
                reason: Outcome::Ineligible,
                settled: 0,
            };
        }
        let t_start = TIMED.then(std::time::Instant::now);
        let mut reader = m.fast_reader();
        let (ends, meet, best, settled, cold) = match self.climb_v3(tt, v3, g, m, &mut reader, src, dst, control) {
            ClimbV3Outcome::Ineligible { settled } => {
                return QueryResult::Fallback {
                    reason: Outcome::Ineligible,
                    settled,
                };
            }
            ClimbV3Outcome::Corrupt { settled } => {
                return QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    settled,
                };
            }
            ClimbV3Outcome::Stopped { reason, settled } => {
                return QueryResult::Stopped { reason, settled };
            }
            ClimbV3Outcome::SameEdge { de, best, settled } => {
                return QueryResult::Found(Found {
                    weight: best,
                    des: vec![de],
                    sides: Vec::new(),
                    same_edge: true,
                    settled,
                });
            }
            ClimbV3Outcome::NoRoute { settled } => {
                if let Some(t0) = t_start {
                    *climb_ns = t0.elapsed().as_nanos() as u64;
                }
                return QueryResult::NoRoute { settled };
            }
            ClimbV3Outcome::Meet {
                ends,
                meet,
                best,
                settled,
                cold,
            } => (ends, meet, best, settled, cold),
        };

        if let Some(t0) = t_start {
            *climb_ns = t0.elapsed().as_nanos() as u64;
        }
        let t_unpack = TIMED.then(std::time::Instant::now);
        let ctx = UnpackCtxV3::new(v3, g, m, d_param);
        let target = UnpackTarget {
            src,
            dst,
            ends,
            meet,
            best,
            settled,
            cold,
            enclave: None,
        };
        let res = self.unpack_best_meeting_v3(&ctx, &mut reader, target);
        if let Some(tu) = t_unpack {
            *unpack_ns = tu.elapsed().as_nanos() as u64;
        }
        res
    }

    fn seed_snap_ends_v3(&mut self, tt: &TurnTable, v3: &V3Data, g: &Graph, reader: &mut MetricReader<'_, '_>, src: &Snap, dst: &Snap) -> Option<SeedStateV2> {
        let h = &*tt.topology;
        let (es, et) = (src.edge, dst.edge);
        let (sf, sb) = (es * 2, es * 2 + 1);
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_sf = public_weight_fast(g, false, reader, sf);
        let w_sb = public_weight_fast(g, false, reader, sb);
        let w_tf = public_weight_fast(g, false, reader, tf);
        let w_tb = public_weight_fast(g, false, reader, tb);

        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        if es == et {
            if dst.frac >= src.frac && w_sf.is_finite() {
                best = portion(w_sf, dst.frac - src.frac);
                same_edge_de = Some(sf);
            }
            if dst.frac <= src.frac && w_sb.is_finite() {
                let c = portion(w_sb, src.frac - dst.frac);
                if c < best {
                    best = c;
                    same_edge_de = Some(sb);
                }
            }
        }

        let mut chains1 = [0u32; 4];
        let mut fwd_seeds = [NONE; 2];
        let mut bwd_seeds = [NONE; 2];
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let pos = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r))?;
            let (id, off) = self.fwd.ensure_with_deg(pos, arcs.len(), FwdParent::EMPTY);
            if cost < self.fwd.dist[off + port] {
                self.fwd.dist[off + port] = cost;
                self.fwd.parent[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.fwd.nodes[id].min_dist {
                    self.fwd.nodes[id].min_dist = cost;
                }
                if !self.fwd.nodes[id].counted {
                    self.fwd.nodes[id].counted = true;
                    active_f += 1;
                }
            }
            fwd_seeds[idx] = pos;
            chains1[idx] = pos + 1;
        }

        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let pos = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r))?;
            let (id, off) = self.bwd.ensure_with_deg(pos, arcs.len(), BwdParent::EMPTY);
            if cost < self.bwd.dist[off + port] {
                self.bwd.dist[off + port] = cost;
                self.bwd.parent[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.bwd.nodes[id].min_dist {
                    self.bwd.nodes[id].min_dist = cost;
                }
                if !self.bwd.nodes[id].counted {
                    self.bwd.nodes[id].counted = true;
                    active_b += 1;
                }
            }
            bwd_seeds[idx] = pos;
            chains1[2 + idx] = pos + 1;
        }

        for i in 0..4 {
            if chains1[i] != 0 && chains1[..i].contains(&chains1[i]) {
                chains1[i] = 0;
            }
        }

        Some(SeedStateV2 {
            sf,
            sb,
            tf,
            tb,
            best,
            same_edge_de,
            chains1,
            fwd_seeds,
            bwd_seeds,
            extra_heap: BinaryHeap::new(),
            last_pos: NONE,
            active_f,
            active_b,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn climb_forward_and_meet_v3_hot(
        &mut self,
        v3: &V3Data,
        x_pos: u32,
        rec: &HotClimbFastV3<'_>,
        t_star: &[f32],
        d_param: f32,
        eval_mode: EvalMode,
        args: FwdStepArgs,
        state: &mut MeetState,
    ) -> Result<(), ()> {
        let d = rec.deg;
        let mut prune_b = args.prune_b;

        self.out_f.clear();
        self.out_f.resize(d, INF);
        self.best_in_p.clear();
        self.best_in_p.resize(d, 0);

        for p in 0..d {
            let df = self.fwd.dist[args.f_lo + p];
            if df + prune_b >= state.best {
                continue;
            }
            let row = &t_star[p * d..(p + 1) * d];
            for (q, &t) in row.iter().enumerate() {
                if t.is_nan() || t < 0.0 {
                    return Err(());
                }
                if t < INF {
                    let c = df + t;
                    if c < self.out_f[q] {
                        self.out_f[q] = c;
                        self.best_in_p[q] = p as u16;
                    }
                }
            }
        }

        let mut best_improved = false;
        if args.can_meet {
            for q in 0..d {
                let of = self.out_f[q];
                let db = self.bwd.dist[args.b_lo + q];
                if of < state.best && db < state.best {
                    let total = of + db;
                    if total < state.best {
                        state.best = total;
                        state.meet = Some((x_pos, self.best_in_p[q], q as u16));
                        state.same_edge_de = None;
                        best_improved = true;
                    }
                }
            }
        }
        if best_improved {
            let best = state.best;
            state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
            state.min_b_dirty = false;
            prune_b = if args.b_active { state.min_b.min(args.b_min_at_x) } else { state.min_b };
            state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d + prune_b >= best);
            state.min_f_dirty = false;
        }

        let out_f = &self.out_f[..d];
        let best_in_p = &self.best_in_p[..d];
        let mut active_mask = 0u64;
        let mut any_active = false;
        for (a, &c) in out_f.iter().enumerate() {
            if c + prune_b < state.best {
                any_active = true;
                if a < 64 {
                    active_mask |= 1u64 << a;
                }
            }
        }
        if rec.tot_up_entries > 0 && any_active {
            struct FwdRelaxSinkV3<'a> {
                fwd: &'a mut DirState<FwdParent>,
                v3: &'a V3Data,
                best_in_p: &'a [u16],
                x_pos: u32,
                min_f: &'a mut f32,
                min_f_dirty: bool,
                active_f: &'a mut usize,
            }
            impl RelaxSink<(usize, usize), ()> for FwdRelaxSinkV3<'_> {
                #[inline(always)]
                fn on_relax(
                    &mut self,
                    y_slot: &mut Option<(usize, usize)>,
                    y_pos: u32,
                    a: usize,
                    b: usize,
                    w_arc: f32,
                    cand: f32,
                    seg_rel: usize,
                ) -> Result<(), ()> {
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = self.fwd.ensure_v3(y_pos, FwdParent::EMPTY, self.v3).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if b >= self.fwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    self.fwd.relax_slot(
                        slot,
                        b,
                        cand,
                        FwdParent {
                            from_rank: self.x_pos,
                            w: w_arc,
                            from_in_port: self.best_in_p[a],
                            from_out_port: a as u16,
                            seg_idx: seg_rel as u16,
                        },
                        DirProgress {
                            best_min: self.min_f,
                            dirty: self.min_f_dirty,
                            active: self.active_f,
                        },
                    );
                    Ok(())
                }
            }
            let mut sink = FwdRelaxSinkV3 {
                fwd: &mut self.fwd,
                v3,
                best_in_p,
                x_pos,
                min_f: &mut state.min_f,
                min_f_dirty: state.min_f_dirty,
                active_f: &mut state.active_f,
            };
            rec.scan_arcs_relax::<true, true, (usize, usize), ()>(d_param, eval_mode, 0, out_f, prune_b, state.best, active_mask, || (), &mut sink)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_backward_v3_hot(
        &mut self,
        v3: &V3Data,
        x_pos: u32,
        rec: &HotClimbFastV3<'_>,
        t_star: &[f32],
        d_param: f32,
        eval_mode: EvalMode,
        args: BwdStepArgs,
        state: &mut MeetState,
    ) -> Result<(), ()> {
        if args.b_min_at_x + args.prune_f >= state.best {
            return Ok(());
        }
        let d = rec.deg;

        self.in_b.clear();
        self.in_b.resize(d, INF);
        self.best_out_q.clear();
        self.best_out_q.resize(d, 0);

        for p in 0..d {
            let row = &t_star[p * d..(p + 1) * d];
            let mut best_p = INF;
            let mut best_q = 0u16;
            for (q, &t) in row.iter().enumerate() {
                if t.is_nan() || t < 0.0 {
                    return Err(());
                }
                if t < INF {
                    let db = self.bwd.dist[args.b_lo + q];
                    if db + args.prune_f < state.best {
                        let c = t + db;
                        if c < best_p {
                            best_p = c;
                            best_q = q as u16;
                        }
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }

        let in_b = &self.in_b[..d];
        let best_out_q = &self.best_out_q[..d];
        let mut active_mask = 0u64;
        let mut any_active = false;
        for (b, &c) in in_b.iter().enumerate() {
            if c + args.prune_f < state.best {
                any_active = true;
                if b < 64 {
                    active_mask |= 1u64 << b;
                }
            }
        }
        if any_active {
            struct BwdRelaxSinkV3<'a> {
                bwd: &'a mut DirState<BwdParent>,
                v3: &'a V3Data,
                best_out_q: &'a [u16],
                x_pos: u32,
                min_b: &'a mut f32,
                min_b_dirty: bool,
                active_b: &'a mut usize,
            }
            impl RelaxSink<(usize, usize), ()> for BwdRelaxSinkV3<'_> {
                #[inline(always)]
                fn on_relax(
                    &mut self,
                    y_slot: &mut Option<(usize, usize)>,
                    y_pos: u32,
                    a: usize,
                    b: usize,
                    w_arc: f32,
                    cand: f32,
                    seg_rel: usize,
                ) -> Result<(), ()> {
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = self.bwd.ensure_v3(y_pos, BwdParent::EMPTY, self.v3).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if a >= self.bwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    self.bwd.relax_slot(
                        slot,
                        a,
                        cand,
                        BwdParent {
                            to_rank: self.x_pos,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: self.best_out_q[b],
                            seg_idx: seg_rel as u16,
                        },
                        DirProgress {
                            best_min: self.min_b,
                            dirty: self.min_b_dirty,
                            active: self.active_b,
                        },
                    );
                    Ok(())
                }
            }
            let mut sink = BwdRelaxSinkV3 {
                bwd: &mut self.bwd,
                v3,
                best_out_q,
                x_pos,
                min_b: &mut state.min_b,
                min_b_dirty: state.min_b_dirty,
                active_b: &mut state.active_b,
            };
            rec.scan_arcs_relax::<false, true, (usize, usize), ()>(d_param, eval_mode, 0, in_b, args.prune_f, state.best, active_mask, || (), &mut sink)?;
        }
        Ok(())
    }

    fn climb_forward_and_meet_v3_cold(
        &mut self,
        node: &ColdNodeCtxV3<'_, '_>,
        args: FwdStepArgs,
        shared: &mut SharedTurnPrep,
        state: &mut MeetState,
    ) -> Result<(), ()> {
        let d = node.arcs.len();
        let mut prune_b = args.prune_b;

        self.out_f.clear();
        self.out_f.resize(d, INF);
        self.best_in_p.clear();
        self.best_in_p.resize(d, 0);

        for &le in node.loops_eval {
            let p = le.p as usize;
            let q = le.q as usize;
            if p >= d || q >= d {
                return Err(());
            }
            let df = self.fwd.dist[args.f_lo + p];
            if df + prune_b < state.best {
                let c = df + le.w;
                if c < self.out_f[q] {
                    self.out_f[q] = c;
                    self.best_in_p[q] = le.p;
                }
            }
        }

        let mut q_mask = 0u16;
        if node.use_mask {
            q_mask = node.rec.collect_port_mask::<true>(node.full_mask);
            if args.can_meet && q_mask != node.full_mask {
                for q in 0..d {
                    if args.f_min_at_x + self.bwd.dist[args.b_lo + q] < state.best {
                        q_mask |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask {
            let mut min_p = 0usize;
            let mut min_df = INF;
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df < min_df {
                    min_df = df;
                    min_p = p;
                }
            }
            for step in 0..d {
                let p = if step == 0 {
                    min_p
                } else if step <= min_p {
                    step - 1
                } else {
                    step
                };
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                let mut eff_q = 0u16;
                let mut mq = q_mask;
                while mq != 0 {
                    let q = mq.trailing_zeros() as usize;
                    mq &= mq - 1;
                    if df < self.out_f[q] {
                        eff_q |= 1u16 << q;
                    }
                }
                let do_b = shared.share_turns && (shared.p_mask_b & (1u16 << p)) != 0 && shared.q_mask_b != 0;
                let mut eff_q_b = 0u16;
                if do_b {
                    let cur_in_b = self.in_b[p];
                    let mut mb = shared.q_mask_b;
                    while mb != 0 {
                        let q = mb.trailing_zeros() as usize;
                        mb &= mb - 1;
                        if self.bwd.dist[args.b_lo + q] < cur_in_b {
                            eff_q_b |= 1u16 << q;
                        }
                    }
                    if eff_q_b == 0 {
                        shared.b_done_p_mask |= 1u16 << p;
                    }
                }
                let combined = eff_q | eff_q_b;
                if combined == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (combined & (1u16 << q)) != 0);
                if eff_q_b != 0 {
                    let mut best_p = self.in_b[p];
                    let mut best_q = self.best_out_q[p];
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            if (eff_q & (1u16 << q)) != 0 {
                                let cf = df + t;
                                if cf < self.out_f[q] {
                                    self.out_f[q] = cf;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                            if (eff_q_b & (1u16 << q)) != 0 {
                                let cb = t + self.bwd.dist[args.b_lo + q];
                                if cb < best_p {
                                    best_p = cb;
                                    best_q = q as u16;
                                }
                            }
                        }
                    }
                    self.in_b[p] = best_p;
                    self.best_out_q[p] = best_q;
                    shared.b_done_p_mask |= 1u16 << p;
                } else {
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = p as u16;
                            }
                        }
                    }
                }
            }
        } else {
            for p in 0..d {
                let df = self.fwd.dist[args.f_lo + p];
                if df + prune_b >= state.best {
                    continue;
                }
                node.m.turns_from(node.arcs[p] ^ 1, &mut self.turns);
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < self.out_f[q] {
                            self.out_f[q] = c;
                            self.best_in_p[q] = p as u16;
                        }
                    }
                }
            }
        }

        let mut best_improved = false;
        if args.can_meet {
            for q in 0..d {
                let of = self.out_f[q];
                let db = self.bwd.dist[args.b_lo + q];
                if of < state.best && db < state.best {
                    let total = of + db;
                    if total < state.best {
                        state.best = total;
                        state.meet = Some((node.x_pos, self.best_in_p[q], q as u16));
                        state.same_edge_de = None;
                        best_improved = true;
                    }
                }
            }
        }
        if best_improved {
            let best = state.best;
            state.min_b = self.bwd.refresh_active_min(&mut state.active_b, |d| d >= best);
            state.min_b_dirty = false;
            prune_b = if args.b_active { state.min_b.min(args.b_min_at_x) } else { state.min_b };
            state.min_f = self.fwd.refresh_active_min(&mut state.active_f, |d| d + prune_b >= best);
            state.min_f_dirty = false;
        }

        let out_f = &self.out_f[..d];
        let best_in_p = &self.best_in_p[..d];
        let mut active_mask = 0u64;
        let mut any_active = false;
        for (a, &c) in out_f.iter().enumerate() {
            if c + prune_b < state.best {
                any_active = true;
                if a < 64 {
                    active_mask |= 1u64 << a;
                }
            }
        }
        if node.rec.tot_up_entries > 0 && any_active {
            let fwd = &mut self.fwd;
            let min_f_dirty = state.min_f_dirty;
            let min_f = &mut state.min_f;
            let active_f = &mut state.active_f;
            let best = state.best;
            node.rec.scan_arcs_filtered::<true, true, (u32, Option<(usize, usize)>), ()>(
                node.d_param,
                node.eval_mode,
                active_mask,
                || (),
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), a, b, w_arc, seg_rel, _| {
                    if a >= d {
                        return Err(());
                    }
                    let cand = out_f[a] + w_arc;
                    if cand + prune_b >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = fwd.ensure_v3(y_pos, FwdParent::EMPTY, node.v3).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if b >= fwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    fwd.relax_slot(
                        slot,
                        b,
                        cand,
                        FwdParent {
                            from_rank: node.x_pos,
                            w: w_arc,
                            from_in_port: best_in_p[a],
                            from_out_port: a as u16,
                            seg_idx: seg_rel as u16,
                        },
                        DirProgress {
                            best_min: min_f,
                            dirty: min_f_dirty,
                            active: active_f,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn sweep_backward_v3_cold(&mut self, node: &ColdNodeCtxV3<'_, '_>, args: BwdStepArgs, shared: &SharedTurnPrep, state: &mut MeetState) -> Result<(), ()> {
        if args.b_min_at_x + args.prune_f >= state.best {
            return Ok(());
        }
        let d = node.arcs.len();
        let mut p_mask_b = shared.p_mask_b;
        let mut q_mask_b = shared.q_mask_b;

        if !shared.share_turns {
            self.init_bwd_turn_bufs(d, node.loops_eval, args.b_lo, args.prune_f, state.best);
            if node.use_mask {
                p_mask_b = node.rec.collect_port_mask::<false>(node.full_mask);
                for q in 0..d {
                    if self.bwd.dist[args.b_lo + q] + args.prune_f < state.best {
                        q_mask_b |= 1u16 << q;
                    }
                }
            }
        }

        if node.use_mask && q_mask_b == 0 {
            return Ok(());
        }

        let rem_p = p_mask_b & !shared.b_done_p_mask;
        for p in 0..d {
            if node.use_mask && (rem_p & (1u16 << p)) == 0 {
                continue;
            }
            let mut best_p = self.in_b[p];
            let mut best_q = self.best_out_q[p];
            if node.use_mask {
                let mut eff_q_b = 0u16;
                let mut mb = q_mask_b;
                while mb != 0 {
                    let q = mb.trailing_zeros() as usize;
                    mb &= mb - 1;
                    if self.bwd.dist[args.b_lo + q] < best_p {
                        eff_q_b |= 1u16 << q;
                    }
                }
                if eff_q_b == 0 {
                    continue;
                }
                node.m
                    .turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| (eff_q_b & (1u16 << q)) != 0);
            } else {
                node.m.turns_from_allowed(node.arcs[p] ^ 1, &mut self.turns, |q, _| {
                    let db = self.bwd.dist[args.b_lo + q];
                    db < best_p && db + args.prune_f < state.best
                });
            }
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = t + self.bwd.dist[args.b_lo + q];
                    if c < best_p {
                        best_p = c;
                        best_q = q as u16;
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }

        let in_b = &self.in_b[..d];
        let best_out_q = &self.best_out_q[..d];
        let mut active_mask = 0u64;
        let mut any_active = false;
        for (b, &c) in in_b.iter().enumerate() {
            if c + args.prune_f < state.best {
                any_active = true;
                if b < 64 {
                    active_mask |= 1u64 << b;
                }
            }
        }
        if any_active {
            let bwd = &mut self.bwd;
            let min_b_dirty = state.min_b_dirty;
            let min_b = &mut state.min_b;
            let active_b = &mut state.active_b;
            let best = state.best;
            let prune_f = args.prune_f;
            node.rec.scan_arcs_filtered::<false, true, (u32, Option<(usize, usize)>), ()>(
                node.d_param,
                node.eval_mode,
                active_mask,
                || (),
                |y_pos| Some((y_pos, None)),
                |&mut (y_pos, ref mut y_slot), a, b, w_arc, seg_rel, _| {
                    if b >= d {
                        return Err(());
                    }
                    let cand = w_arc + in_b[b];
                    if cand + prune_f >= best {
                        return Ok(());
                    }
                    let slot = match *y_slot {
                        Some(s) => s,
                        None => {
                            let s = bwd.ensure_v3(y_pos, BwdParent::EMPTY, node.v3).ok_or(())?;
                            *y_slot = Some(s);
                            s
                        }
                    };
                    if a >= bwd.nodes[slot.0].deg as usize {
                        return Err(());
                    }
                    bwd.relax_slot(
                        slot,
                        a,
                        cand,
                        BwdParent {
                            to_rank: node.x_pos,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: best_out_q[b],
                            seg_idx: seg_rel as u16,
                        },
                        DirProgress {
                            best_min: min_b,
                            dirty: min_b_dirty,
                            active: active_b,
                        },
                    );
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn unpack_best_meeting_v3(&mut self, ctx: &UnpackCtxV3<'_, '_>, reader: &mut MetricReader<'_, '_>, target: UnpackTarget<'_>) -> QueryResult {
        let [sf, sb, tf, tb] = target.ends;
        let (meet_pos, meet_in, meet_out) = target.meet;
        let settled = target.settled;
        let (v3, g) = (ctx.v3, ctx.g);

        self.fwd_chain.clear();
        let mut cur_p = meet_pos;
        let mut cur_in = meet_in;
        let start_de = loop {
            let (_, off) = unpack_node_ref(self.fwd.slot.get(cur_p), &self.fwd.nodes);
            let p = self.fwd.parent[off + cur_in as usize];
            if p.from_rank == NONE {
                break if p.from_out_port == 0 { sf } else { sb };
            }
            self.fwd_chain.push(ShortcutStep {
                u: p.from_rank,
                v: cur_p,
                out_port: p.from_out_port,
                in_port: cur_in,
                w: p.w,
                turn_in_u: p.from_in_port,
                turn_out_v: 0,
                seg_idx: p.seg_idx,
            });
            cur_p = p.from_rank;
            cur_in = p.from_in_port;
        };
        self.fwd_chain.reverse();

        self.bwd_chain.clear();
        let mut cur_p = meet_pos;
        let mut cur_out = meet_out;
        let end_de = loop {
            let (_, off) = unpack_node_ref(self.bwd.slot.get(cur_p), &self.bwd.nodes);
            let p = self.bwd.parent[off + cur_out as usize];
            if p.to_rank == NONE {
                break if p.to_in_port == 0 { tf } else { tb };
            }
            self.bwd_chain.push(ShortcutStep {
                u: cur_p,
                v: p.to_rank,
                out_port: cur_out,
                in_port: p.to_in_port,
                w: p.w,
                turn_in_u: 0,
                turn_out_v: p.to_out_port,
                seg_idx: p.seg_idx,
            });
            cur_p = p.to_rank;
            cur_out = p.to_out_port;
        };

        let mut des = Vec::with_capacity(128);
        des.push(start_de);
        self.unpack.stack.clear();

        for step in &self.fwd_chain {
            if v3.record_has_loops(step.u) {
                self.unpack.stack.push(UnpackTask::TurnLoopV3 {
                    z_pos: step.u,
                    p: step.turn_in_u,
                    q: step.out_port,
                    loop_seg: None,
                });
            }
            let Some((seg, mid_pos)) = v3.lookup_witness_v3(step.u, step.v, true, step.out_port, step.in_port, step.seg_idx as usize) else {
                return QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    settled,
                };
            };
            self.unpack.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
                u_pos: step.u,
                v_pos: step.v,
                mid_pos,
                seg,
                a: step.out_port,
                b: step.in_port,
            }));
        }
        if v3.record_has_loops(meet_pos) {
            self.unpack.stack.push(UnpackTask::TurnLoopV3 {
                z_pos: meet_pos,
                p: meet_in,
                q: meet_out,
                loop_seg: None,
            });
        }
        for step in &self.bwd_chain {
            let Some((seg, mid_pos)) = v3.lookup_witness_v3(step.v, step.u, false, step.out_port, step.in_port, step.seg_idx as usize) else {
                return QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    settled,
                };
            };
            self.unpack.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
                u_pos: step.u,
                v_pos: step.v,
                mid_pos,
                seg,
                a: step.out_port,
                b: step.in_port,
            }));
            if v3.record_has_loops(step.v) {
                self.unpack.stack.push(UnpackTask::TurnLoopV3 {
                    z_pos: step.v,
                    p: step.in_port,
                    q: step.turn_out_v,
                    loop_seg: None,
                });
            }
        }
        self.unpack.stack.reverse();

        let unpack_cold = if target.cold.any() {
            target.cold
        } else {
            probe_unpack_coldness_v3(v3, g, &self.unpack.stack)
        };
        let unpack_res = if unpack_cold.any() {
            run_unpack_cold_v3(ctx, reader, &mut self.unpack, &mut self.prefetch, unpack_cold, &mut des)
        } else {
            run_unpack_v3(ctx, reader, &mut self.unpack, None, &mut des)
        };
        if unpack_res.is_err() {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        }
        des.push(end_de);

        if ctx.m.has_via_bans() && !passes_via_bans(g, ctx.is_car, &des) {
            return QueryResult::Fallback {
                reason: Outcome::ViaBanFallback,
                settled,
            };
        }

        let vtarget = VerifyTarget {
            src: target.src,
            dst: target.dst,
            des: &des,
            cch_cost: target.best,
        };
        let Some(exact_weight) = verify_and_score_inner::<false>(g, ctx.m, ctx.is_car, None, reader, vtarget).map(|(c, _, _)| c) else {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        };

        QueryResult::Found(Found {
            weight: exact_weight,
            des,
            sides: Vec::new(),
            same_edge: false,
            settled,
        })
    }
}

struct ColdNodeCtxV3<'a, 'g> {
    v3: &'a V3Data,
    m: &'a Metric<'g>,
    x_pos: u32,
    rec: &'a ColdClimbViewV3<'a>,
    loops_eval: &'a [LoopEntry],
    d_param: f32,
    eval_mode: EvalMode,
    arcs: &'a [u32],
    use_mask: bool,
    full_mask: u16,
}

struct SeedStateV2 {
    sf: u32,
    sb: u32,
    tf: u32,
    tb: u32,
    best: f32,
    same_edge_de: Option<u32>,
    chains1: [u32; 4],
    fwd_seeds: [u32; 2],
    bwd_seeds: [u32; 2],
    extra_heap: BinaryHeap<u32>,
    last_pos: u32,
    active_f: usize,
    active_b: usize,
}

struct ColdNodeCtx<'a, 'g> {
    v2: &'a V2Data,
    m: &'a Metric<'g>,
    x_pos: u32,
    rec: &'a ColdClimbView<'a>,
    arcs: &'a [u32],
    use_mask: bool,
    full_mask: u16,
}

#[inline]
fn advance_chains_v2(chains1: &mut [u32; 4], x1: u32, parent_pos: u32) {
    let next_p1 = if parent_pos == NONE { 0 } else { parent_pos + 1 };
    let mut merged = false;
    for c in chains1.iter_mut() {
        if *c == x1 {
            *c = if merged { 0 } else { next_p1 };
            merged = true;
        }
    }
    if next_p1 != 0 {
        let mut seen = false;
        for c in chains1.iter_mut() {
            if *c == next_p1 {
                if seen {
                    *c = 0;
                } else {
                    seen = true;
                }
            }
        }
    }
}

/// Monotonic-rank loop lookup using exponential galloping from `cursor`.
/// Caller must visit ranks `x` in strictly ascending order.
#[inline]
fn loops_at_cursor<'a>(v1: &'a V1Data, x: u32, cursor: &mut usize) -> &'a [LoopEntry] {
    if !v1.has_loop(x) {
        return &[];
    }
    let nodes = &*v1.loop_nodes;
    let rest = &nodes[*cursor..];
    let mut lo = 0usize;
    let mut step = 1usize;
    while step < rest.len() && rest[step] < x {
        lo = step;
        step <<= 1;
    }
    let hi = (step + 1).min(rest.len());
    match rest[lo..hi].binary_search(&x) {
        Ok(rel) => {
            let i = *cursor + lo + rel;
            *cursor = i + 1;
            let a = v1.loop_first[i] as usize;
            let b = v1.loop_first[i + 1] as usize;
            &v1.loop_entries[a..b]
        }
        Err(_) => &[],
    }
}

/// Exact `O(des.len())` check against the bike or car via-ban automaton.
#[inline]
pub fn passes_via_bans(g: &Graph, is_car: bool, des: &[u32]) -> bool {
    if des.len() < 2 {
        return true;
    }
    let via = g.via_tables(is_car);
    let mut state = des[0];
    for &next_de in &des[1..] {
        let next = via.next_state::<true>(state, next_de);
        if next == NONE {
            return false;
        }
        state = next;
    }
    true
}

struct VerifyTarget<'a> {
    src: &'a Snap,
    dst: &'a Snap,
    des: &'a [u32],
    cch_cost: f32,
}

#[inline(always)]
fn verify_edge_weight(g: &Graph, is_car: bool, ends: Option<&car::Ends>, reader: &mut MetricReader<'_, '_>, de: u32) -> f32 {
    if let Some(e) = ends {
        let w = reader.weight(de);
        if w.is_finite() && e.admits(g, de) { w } else { INF }
    } else {
        public_weight_fast(g, is_car, reader, de)
    }
}

/// Recomputes exact `f32` route cost matching `Search::route` and verifies every
/// edge, junction continuity, turn cost, and `f64` agreement with `cch_cost`.
/// When `MEASURE` is true, also accumulates exact `(distance_m, duration_s)`
/// matching `Tree::to_point` (plus `car_turn_seconds` for car profiles).
fn verify_and_score_inner<const MEASURE: bool>(
    g: &Graph,
    m: &Metric,
    is_car: bool,
    ends: Option<&car::Ends>,
    reader: &mut MetricReader<'_, '_>,
    target: VerifyTarget<'_>,
) -> Option<(f32, f64, f64)> {
    let VerifyTarget { src, dst, des, cch_cost } = target;
    if des.len() < 2 || des[0] >> 1 != src.edge || *des.last()? >> 1 != dst.edge {
        return None;
    }
    let w0 = verify_edge_weight(g, is_car, ends, reader, des[0]);
    if !w0.is_finite() {
        return None;
    }
    let s0 = if des[0] & 1 == 0 { 1.0 - src.frac } else { src.frac };
    let p0 = portion(w0, s0);
    let mut acc = p0;
    let mut acc_f64 = f64::from(p0);
    let mut dist = if MEASURE { portion(g.edge_len((des[0] >> 1) as usize), s0) } else { 0.0 };
    let mut secs = if MEASURE { portion(reader.seconds(des[0]), s0) } else { 0.0 };
    let measure_car = MEASURE && is_car;
    let last_idx = des.len() - 1;
    for i in 0..last_idx - 1 {
        let prev = des[i];
        let next = des[i + 1];
        if g.head(prev) != g.tail(next) {
            return None;
        }
        let t = m.turn(prev, next);
        let w = verify_edge_weight(g, is_car, ends, reader, next);
        if !t.is_finite() || !w.is_finite() {
            return None;
        }
        if measure_car {
            secs += m.car_turn_seconds(prev, next);
        }
        acc = acc + t + w;
        acc_f64 += f64::from(t) + f64::from(w);
        if MEASURE {
            dist += g.edge_len((next >> 1) as usize);
            secs += reader.seconds(next);
        }
    }
    {
        let prev = des[last_idx - 1];
        let next = des[last_idx];
        if g.head(prev) != g.tail(next) {
            return None;
        }
        let t = m.turn(prev, next);
        let w = verify_edge_weight(g, is_car, ends, reader, next);
        if !t.is_finite() || !w.is_finite() {
            return None;
        }
        if measure_car {
            secs += m.car_turn_seconds(prev, next);
        }
        let sk = if next & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
        let pk = portion(w, sk);
        acc = acc + t + pk;
        acc_f64 += f64::from(t) + f64::from(pk);
        if MEASURE {
            dist += portion(g.edge_len((next >> 1) as usize), sk);
            secs += portion(reader.seconds(next), sk);
        }
    }
    if !acc.is_finite() || !acc_f64.is_finite() {
        return None;
    }
    let tol = (f64::from(cch_cost.abs()) * 1e-4).max(1e-3);
    if (acc_f64 - f64::from(cch_cost)).abs() > tol {
        return None;
    }
    Some((acc, f64::from(dist), f64::from(secs)))
}

pub(crate) fn verify_score_and_measure(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, des: &[u32], cch_cost: f32) -> Option<(f32, f64, f64)> {
    let mut reader = m.fast_reader();
    verify_and_score_inner::<true>(g, m, m.is_car(), None, &mut reader, VerifyTarget { src, dst, des, cch_cost })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::hierarchy::{Junctions, junction_hierarchy, turn_table};
    use crate::test_support::Network;
    use std::sync::{Arc, OnceLock};

    #[test]
    fn pack_unpack_node_ref_inline_and_overflow() {
        let mut nodes = Vec::new();
        for i in 0..10u32 {
            nodes.push(NodeSlot {
                dist_off: i * 5,
                min_dist: INF,
                deg: 5,
                counted: false,
            });
        }
        // Inline fast path
        let packed = pack_node_ref(7, 35);
        assert_ne!(packed, NONE);
        assert_eq!(packed & PACK_OVERFLOW, 0);
        assert_eq!(unpack_node_ref(packed, &nodes), (7, 35));

        // Overflow path when dist_off exceeds 17-bit inline range
        nodes.push(NodeSlot {
            dist_off: PACK_OFF_MASK + 17,
            min_dist: INF,
            deg: 5,
            counted: false,
        });
        let ovf = pack_node_ref(10, PACK_OFF_MASK + 17);
        assert_ne!(ovf, NONE);
        assert_ne!(ovf & PACK_OVERFLOW, 0);
        assert_eq!(unpack_node_ref(ovf, &nodes), (10, (PACK_OFF_MASK + 17) as usize));
    }

    #[test]
    fn loops_at_cursor_matches_loops_at_across_ascending_ranks() {
        // Small graph with a self-loop and P-turn to exercise sparse loop overrides.
        let nodes = [[0, 0], [1000, 0], [2000, 0], [1000, 1000]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1);
        net.edge(1, 2);
        net.edge(1, 3);
        net.edge(3, 1);
        let s_loop = net.edge(1, 1);
        s_loop.shape = vec![nodes[1], [1200, 0], [1200, 200], nodes[1]];
        let g = net.build();
        let j = Junctions::of(&g);
        let order = vec![0, 2, 3, 1];
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
        let tt = TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c);

        let mut cursor = 0usize;
        for x in 0..h.n_states() as u32 {
            assert_eq!(loops_at_cursor(tt.v1().unwrap(), x, &mut cursor), tt.loops_at(x), "mismatch at rank {x}");
        }
    }
}
