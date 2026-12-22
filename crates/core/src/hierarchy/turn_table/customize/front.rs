//! Dense port-expanded frontal matrices, local turn-cost caching, zero-deadlock
//! recursive memory-budget planning, and adaptive SIMD/sparse tropical kernels
//! for streaming multifrontal Turn-Table CCH customization.

use super::super::super::Hierarchy;
use super::super::super::supernode::SupernodeTree;
use super::{LoopStore, fill_closed_turns, fill_raw_turns};
use crate::cost::Metric;
use crate::graph::{Graph, NONE};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Sentinel witness indicating no finite path has been written yet.
pub(crate) const WIT_NONE: u32 = u32::MAX;
/// Sentinel witness indicating a direct original graph stretch (or direct
/// self-loop) that unpacks directly without consulting a lower triangle.
pub(crate) const WIT_DIRECT: u32 = u32::MAX - 1;

/// Default minimum subtree lower-triangle count to consider parallel subtree
/// fan-out or solo big-supernode status.
pub(crate) const DEFAULT_PAR_MIN_TRIS: u64 = 16_384;
/// Frontal vertex count above which a supernode is spilled as a solo record.
pub(crate) const DEFAULT_BIG_FRONTAL: usize = 48;
/// Maximum number of supernodes packed into a single leaf-subtree spill chunk.
pub(crate) const DEFAULT_CHUNK_MAX_SNS: usize = 512;
/// Minimum trailing port dimension `P_R` / `P_A` to parallelize rows internally
/// inside a single supernode's Schur complement / top-down solve.
pub(crate) const DEFAULT_PAR_ROW_THRESHOLD: usize = 384;
/// Maximum multi-way parallel fork depth before switching to the explicit
/// heap-stack iterative evaluator (guarantees O(1) OS thread stack).
pub(crate) const MAX_PAR_DEPTH: u32 = 64;
/// Default global frontal + contribution-block RAM budget across all workers
/// (`2 GiB`). Passed down recursion as a plain integer (zero locks/deadlocks).
pub(crate) const DEFAULT_MAX_FRONTAL_BUDGET: usize = 2 * 1024 * 1024 * 1024;

/// Tuning parameters for supernode chunking, parallelism, and memory capping.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlanConfig {
    pub(crate) max_frontal_budget: usize,
    pub(crate) par_min_tris: u64,
    pub(crate) big_frontal: usize,
    pub(crate) chunk_max_sns: usize,
    pub(crate) par_row_threshold: usize,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            max_frontal_budget: DEFAULT_MAX_FRONTAL_BUDGET,
            par_min_tris: DEFAULT_PAR_MIN_TRIS,
            big_frontal: DEFAULT_BIG_FRONTAL,
            chunk_max_sns: DEFAULT_CHUNK_MAX_SNS,
            par_row_threshold: DEFAULT_PAR_ROW_THRESHOLD,
        }
    }
}

/// Cooperative cancellation latch matching `hierarchy::multifrontal::StopLatch`:
/// serializes invocations of `stop` across threads while keeping hot-path checks
/// to a single relaxed atomic load.
pub(crate) struct StopLatch<'a> {
    stop: &'a (dyn Fn() -> bool + Sync),
    stopped: AtomicBool,
    checking: AtomicBool,
}

impl<'a> StopLatch<'a> {
    #[inline]
    pub(crate) fn new(stop: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            stop,
            stopped: AtomicBool::new(false),
            checking: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(crate) fn poll(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        if self.checking.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            struct Guard<'b>(&'b AtomicBool);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = Guard(&self.checking);
            if (self.stop)() {
                self.stopped.store(true, Ordering::Relaxed);
                return true;
            }
        }
        self.stopped.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// Precomputed memory profile for a big supernode (`subtree_tris >= par_min_tris`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BigSnMem {
    pub(crate) bu_peak_bytes: u64,
    pub(crate) bu_cb_bytes: u64,
    pub(crate) td_peak_bytes: u64,
    pub(crate) td_cb_bytes: u64,
}

/// Phase-0 chunking and memory-budget plan over [`SupernodeTree`].
///
/// Built in a single linear bottom-up pass (`O(n_sn)`, `O(1)` OS stack) using
/// only `h.up_first`, `h.up_head`, `g.out_arcs` lengths, and `SupernodeTree`.
pub(crate) struct ChunkPlan {
    is_chunk_root: Vec<u64>,
    big_mem: HashMap<u32, BigSnMem>,
    pub(crate) cfg: PlanConfig,
}

#[inline(always)]
fn set_bit(bits: &mut [u64], idx: usize) {
    bits[idx >> 6] |= 1u64 << (idx & 63);
}

#[inline(always)]
fn get_bit(bits: &[u64], idx: usize) -> bool {
    (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
}

impl ChunkPlan {
    /// Conservative fallback peak/CB memory for small supernodes not in `big_mem`.
    const SMALL_PEAK_BYTES: u64 = 256 * 1024;
    const SMALL_CB_BYTES: u64 = 64 * 1024;

    pub(crate) fn build(g: &Graph, h: &Hierarchy, junction: &[u32], sn: &SupernodeTree, perfect_prune: bool, cfg: PlanConfig) -> Self {
        let n_sn = sn.n_supernodes();
        let mut is_chunk_root = vec![0u64; n_sn.div_ceil(64)];
        let mut chunk_cnt = vec![0u16; n_sn];
        let mut big_mem: HashMap<u32, BigSnMem> = HashMap::new();
        let cell_bytes_bu = if perfect_prune { 8u64 } else { 4u64 };

        for s in 0..n_sn {
            let su = s as u32;
            let children = sn.children(su);
            let sub_tris = sn.subtree_tris(su);
            let f_size = sn.frontal_size(h, su);
            let is_big = sub_tris >= cfg.par_min_tris;
            // Every big supernode (`sub_tris >= par_min_tris`) and every
            // large-front supernode (`f_size >= big_frontal`) is spilled as a
            // solo record, and all its children start fresh chunks so parallel
            // branches and unrolled big spines never share a ChunkBuilder or
            // LoadedChunk.
            let is_solo = is_big || f_size >= cfg.big_frontal;

            if is_solo {
                set_bit(&mut is_chunk_root, s);
                for &c in children {
                    set_bit(&mut is_chunk_root, c as usize);
                }
                chunk_cnt[s] = 1;
            } else {
                let mut cnt = 1usize;
                for &c in children {
                    if !get_bit(&is_chunk_root, c as usize) {
                        let cc = usize::from(chunk_cnt[c as usize]);
                        if cnt + cc <= cfg.chunk_max_sns {
                            cnt += cc;
                        } else {
                            set_bit(&mut is_chunk_root, c as usize);
                        }
                    }
                }
                chunk_cnt[s] = cnt as u16;
                if sn.parent(su) == NONE {
                    set_bit(&mut is_chunk_root, s);
                }
            }

            if is_big {
                let mut p_s = 0u64;
                for r in sn.rank_range(su) {
                    p_s += g.out_arcs(junction[r as usize]).len() as u64;
                }
                let mut p_u = 0u64;
                for &u in sn.separator(h, su) {
                    p_u += g.out_arcs(junction[u as usize]).len() as u64;
                }
                let p_f = p_s + p_u;
                let front_bu = p_f * p_f * cell_bytes_bu;
                let cb_bu = p_u * p_u * cell_bytes_bu;
                let front_td = p_f * p_f * 4;
                let cb_td = p_u * p_u * 4;

                // Sequential heavy-first peak across children in BU and TD.
                let mut bu_held = 0u64;
                let mut bu_peak = front_bu.saturating_add(cb_bu);
                let mut sum_child_bu_cb = 0u64;
                let mut sum_child_td_cb = 0u64;
                for &c in children {
                    let cm = big_mem.get(&c).copied().unwrap_or(BigSnMem {
                        bu_peak_bytes: Self::SMALL_PEAK_BYTES,
                        bu_cb_bytes: Self::SMALL_CB_BYTES,
                        td_peak_bytes: Self::SMALL_PEAK_BYTES,
                        td_cb_bytes: Self::SMALL_CB_BYTES,
                    });
                    bu_peak = bu_peak.max(bu_held.saturating_add(cm.bu_peak_bytes));
                    bu_held = bu_held.saturating_add(cm.bu_cb_bytes);
                    sum_child_bu_cb = sum_child_bu_cb.saturating_add(cm.bu_cb_bytes);
                    sum_child_td_cb = sum_child_td_cb.saturating_add(cm.td_cb_bytes);
                }
                bu_peak = bu_peak.max(front_bu.saturating_add(sum_child_bu_cb));

                let mut td_peak = front_td.saturating_add(cb_td).max(front_td.saturating_add(sum_child_td_cb));
                let mut rem_td_cb = sum_child_td_cb;
                for &c in children {
                    let cm = big_mem.get(&c).copied().unwrap_or(BigSnMem {
                        bu_peak_bytes: Self::SMALL_PEAK_BYTES,
                        bu_cb_bytes: Self::SMALL_CB_BYTES,
                        td_peak_bytes: Self::SMALL_PEAK_BYTES,
                        td_cb_bytes: Self::SMALL_CB_BYTES,
                    });
                    rem_td_cb = rem_td_cb.saturating_sub(cm.td_cb_bytes);
                    td_peak = td_peak.max(rem_td_cb.saturating_add(cm.td_peak_bytes));
                }

                big_mem.insert(
                    su,
                    BigSnMem {
                        bu_peak_bytes: bu_peak,
                        bu_cb_bytes: cb_bu,
                        td_peak_bytes: td_peak,
                        td_cb_bytes: cb_td,
                    },
                );
            }
        }

        Self { is_chunk_root, big_mem, cfg }
    }

    #[inline(always)]
    pub(crate) fn is_chunk_root(&self, sn: u32) -> bool {
        get_bit(&self.is_chunk_root, sn as usize)
    }

    #[inline(always)]
    pub(crate) fn is_big(&self, sn: u32) -> bool {
        self.big_mem.contains_key(&sn)
    }

    #[inline(always)]
    pub(crate) fn bu_peak(&self, sn: u32) -> u64 {
        self.big_mem.get(&sn).map_or(Self::SMALL_PEAK_BYTES, |m| m.bu_peak_bytes)
    }

    #[inline(always)]
    pub(crate) fn bu_cb(&self, sn: u32) -> u64 {
        self.big_mem.get(&sn).map_or(Self::SMALL_CB_BYTES, |m| m.bu_cb_bytes)
    }

    #[inline(always)]
    pub(crate) fn td_peak(&self, sn: u32) -> u64 {
        self.big_mem.get(&sn).map_or(Self::SMALL_PEAK_BYTES, |m| m.td_peak_bytes)
    }

    #[inline(always)]
    pub(crate) fn td_cb(&self, sn: u32) -> u64 {
        self.big_mem.get(&sn).map_or(Self::SMALL_CB_BYTES, |m| m.td_cb_bytes)
    }
}

/// Decision for splitting a slice of sibling supernodes (children or roots)
/// under a zero-deadlock recursive memory `budget`.
pub(crate) struct BudgetSplit {
    pub(crate) mid: usize,
    pub(crate) left_budget: usize,
    pub(crate) right_budget: usize,
}

/// Computes a work-balanced binary split of `nodes` if both halves fit
/// concurrently inside `budget` (and both halves carry enough triangle work to
/// amortize a `rayon::join`). Returns `None` when the slice should execute
/// sequentially (preserving the full `budget` for each child).
pub(crate) fn plan_parallel_split(nodes: &[u32], sn: &SupernodeTree, plan: &ChunkPlan, budget: usize, bottom_up: bool) -> Option<BudgetSplit> {
    if nodes.len() < 2 {
        return None;
    }
    let total_tris: u64 = nodes.iter().map(|&c| sn.subtree_tris(c)).sum();
    let min_half = (plan.cfg.par_min_tris / 4).max(1);
    if total_tris < plan.cfg.par_min_tris {
        return None;
    }

    // Choose split index `mid in 1..nodes.len()` balancing triangle work.
    let half_target = total_tris / 2;
    let mut acc = 0u64;
    let mut mid = 1usize;
    for (i, &c) in nodes.iter().enumerate() {
        acc += sn.subtree_tris(c);
        if acc >= half_target && i + 1 < nodes.len() {
            mid = i + 1;
            break;
        }
    }
    let left = &nodes[..mid];
    let right = &nodes[mid..];
    let left_tris: u64 = left.iter().map(|&c| sn.subtree_tris(c)).sum();
    let right_tris = total_tris - left_tris;
    if left_tris < min_half || right_tris < min_half {
        return None;
    }

    let group_peak = |slice: &[u32]| -> u64 {
        if bottom_up {
            let mut held = 0u64;
            let mut peak = 0u64;
            for &c in slice {
                peak = peak.max(held.saturating_add(plan.bu_peak(c)));
                held = held.saturating_add(plan.bu_cb(c));
            }
            peak.max(held)
        } else {
            let mut rem: u64 = slice.iter().map(|&c| plan.td_cb(c)).sum();
            let mut peak = rem;
            for &c in slice {
                rem = rem.saturating_sub(plan.td_cb(c));
                peak = peak.max(rem.saturating_add(plan.td_peak(c)));
            }
            peak
        }
    };

    let lp = group_peak(left);
    let rp = group_peak(right);
    let need = lp.saturating_add(rp);
    if need > budget as u64 {
        return None;
    }
    let slack = (budget as u64) - need;
    let left_share = (slack.saturating_mul(left_tris)) / total_tris.max(1);
    let left_budget = usize::try_from(lp.saturating_add(left_share)).unwrap_or(usize::MAX);
    let right_budget = usize::try_from(rp.saturating_add(slack - left_share)).unwrap_or(usize::MAX);
    Some(BudgetSplit {
        mid,
        left_budget,
        right_budget,
    })
}

/// Direct-mapped L2-resident per-worker raw turn-table cache for junctions of
/// degree `<= 4` (`~295 KB` per worker), eliminating repeated `fill_raw_turns`
/// across sibling supernodes without allocating a multi-gigabyte global table.
const TURN_CACHE_BITS: u32 = 12;
const TURN_CACHE_LEN: usize = 1 << TURN_CACHE_BITS;
const TURN_CACHE_MASK: usize = TURN_CACHE_LEN - 1;

#[derive(Clone, Copy)]
struct TurnCacheSlot {
    v: u32,
    d: u8,
    vals: [f32; 16],
}

impl Default for TurnCacheSlot {
    fn default() -> Self {
        Self {
            v: NONE,
            d: 0,
            vals: [f32::INFINITY; 16],
        }
    }
}

pub(crate) struct TurnCache {
    slots: Vec<TurnCacheSlot>,
    turns_tmp: Vec<f32>,
    mat_tmp: Vec<f64>,
}

impl Default for TurnCache {
    fn default() -> Self {
        Self {
            slots: vec![TurnCacheSlot::default(); TURN_CACHE_LEN],
            turns_tmp: Vec::new(),
            mat_tmp: Vec::new(),
        }
    }
}

impl TurnCache {
    /// Appends raw turn table `T_v` (`d * d` in `f64`) onto `out`.
    pub(crate) fn push_raw_turns(&mut self, g: &Graph, m: &Metric, dir_weights: &[f32], v: u32, d: usize, out: &mut Vec<f64>) {
        if d == 0 {
            return;
        }
        if d <= 4 {
            let idx = (v.wrapping_mul(0x9E37_79B1) >> (32 - TURN_CACHE_BITS)) as usize & TURN_CACHE_MASK;
            let dd = d * d;
            let slot = &mut self.slots[idx];
            if slot.v == v && usize::from(slot.d) == d {
                for &x in &slot.vals[..dd] {
                    out.push(f64::from(x));
                }
                return;
            }
            slot.v = v;
            slot.d = d as u8;
            slot.vals[..dd].fill(f32::INFINITY);
            let arcs = g.out_arcs(v);
            for (p, &arc_p) in arcs.iter().enumerate() {
                let in_de = arc_p ^ 1;
                if !dir_weights[in_de as usize].is_finite() {
                    continue;
                }
                m.turns_from_allowed(in_de, &mut self.turns_tmp, |_, out_de| dir_weights[out_de as usize].is_finite());
                let row = &mut slot.vals[p * d..(p + 1) * d];
                for (q, &t) in self.turns_tmp.iter().enumerate() {
                    if t.is_finite() {
                        row[q] = if t == 0.0 { 0.0 } else { t };
                    }
                }
            }
            for &x in &slot.vals[..dd] {
                out.push(f64::from(x));
            }
        } else {
            fill_raw_turns(g, m, dir_weights, v, &mut self.mat_tmp, &mut self.turns_tmp);
            out.extend_from_slice(&self.mat_tmp);
        }
    }
}

/// Reusable frontal vertex & port layout for one supernode `S`.
#[derive(Default)]
pub(crate) struct FrontLayout {
    pub(crate) first: u32,
    pub(crate) end: u32,
    pub(crate) k: usize,
    pub(crate) m: usize,
    pub(crate) f: usize,
    pub(crate) p_s: usize,
    pub(crate) p_u: usize,
    pub(crate) p_f: usize,
    /// Cumulative port offsets of length `f + 1`: `off[0] = 0`, `off[k] = p_s`, `off[f] = p_f`.
    pub(crate) off: Vec<u32>,
    /// Degree `d_a` of each frontal vertex `0..f`.
    pub(crate) deg: Vec<u16>,
    /// Ranks `F_S[0..f]` (`first..end ++ sep`).
    pub(crate) ranks: Vec<u32>,
}

impl FrontLayout {
    pub(crate) fn init(&mut self, g: &Graph, h: &Hierarchy, junction: &[u32], sn: &SupernodeTree, s: u32) {
        let first = sn.first_rank(s);
        let end = sn.end_rank(s);
        let k = (end - first) as usize;
        let sep = sn.separator(h, s);
        let m = sep.len();
        let f = k + m;

        self.first = first;
        self.end = end;
        self.k = k;
        self.m = m;
        self.f = f;
        self.off.clear();
        self.off.reserve(f + 1);
        self.deg.clear();
        self.deg.reserve(f);
        self.ranks.clear();
        self.ranks.reserve(f);

        let mut acc = 0u32;
        self.off.push(0);
        for r in first..end {
            let d = g.out_arcs(junction[r as usize]).len();
            debug_assert!(d < 0x8000, "junction degree {d} exceeds 15-bit PinReq port limit");
            self.ranks.push(r);
            self.deg.push(d as u16);
            acc += d as u32;
            self.off.push(acc);
        }
        let p_s = acc as usize;
        for &u in sep {
            let d = g.out_arcs(junction[u as usize]).len();
            debug_assert!(d < 0x8000, "junction degree {d} exceeds 15-bit PinReq port limit");
            self.ranks.push(u);
            self.deg.push(d as u16);
            acc += d as u32;
            self.off.push(acc);
        }
        self.p_s = p_s;
        self.p_f = acc as usize;
        self.p_u = self.p_f - p_s;
    }

    #[inline(always)]
    pub(crate) fn local_of_rank(&self, sep: &[u32], rank: u32) -> usize {
        if rank >= self.first && rank < self.end {
            (rank - self.first) as usize
        } else {
            let pos = if sep.len() <= 16 {
                sep.iter().position(|&v| v == rank).expect("rank missing from separator")
            } else {
                sep.binary_search(&rank).expect("rank missing from separator")
            };
            self.k + pos
        }
    }
}

/// Lazy per-supernode raw turn-table cache used during Bottom-Up elimination.
#[derive(Default)]
pub(crate) struct FrontTurnsBu {
    offsets: Vec<u32>,
    data: Vec<f64>,
}

impl FrontTurnsBu {
    pub(crate) fn reset(&mut self, f: usize) {
        self.offsets.clear();
        self.offsets.resize(f, u32::MAX);
        self.data.clear();
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_or_compute(&mut self, local_idx: usize, v: u32, d: usize, g: &Graph, m: &Metric, dir_weights: &[f32], cache: &mut TurnCache) -> &[f64] {
        let off = self.offsets[local_idx];
        let dd = d * d;
        if off != u32::MAX {
            let start = off as usize;
            return &self.data[start..start + dd];
        }
        let start = self.data.len();
        cache.push_raw_turns(g, m, dir_weights, v, d, &mut self.data);
        self.offsets[local_idx] = start as u32;
        &self.data[start..start + dd]
    }
}

/// Closed turn tables `T^*_u` forwarded top-down from parent to child supernodes.
#[derive(Default)]
pub(crate) struct FrontTurnsTd {
    /// Offset of each vertex's `d_u * d_u` block in `data` (length `n_verts`).
    pub(crate) offsets: Vec<u32>,
    /// Degrees corresponding to `offsets`.
    pub(crate) degs: Vec<u16>,
    /// Flat `f64` closed turn tables (`f64::from(f32)` exact).
    pub(crate) data: Vec<f64>,
}

impl FrontTurnsTd {
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    /// Builds `FrontTurnsTd` for supernode `S` (`F_S = [s_0..s_{k-1}] ++ U_S`):
    /// computes `T^*_{s_a}` once for `a in 0..k` and copies parent-forwarded
    /// `T^*_u` for `u in U_S` with zero recomputation of `U_S`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_for_supernode(
        layout: &FrontLayout,
        parent_turns: FrontTurnsTd,
        g: &Graph,
        m: &Metric,
        dir_weights: &[f32],
        loops: &LoopStore,
        junction: &[u32],
        mat_tmp: &mut Vec<f64>,
        turns_tmp: &mut Vec<f32>,
    ) -> Self {
        let f = layout.f;
        let k = layout.k;
        debug_assert_eq!(parent_turns.offsets.len(), layout.m);
        let mut offsets = Vec::with_capacity(f);
        let mut degs = Vec::with_capacity(f);
        let own_cells: usize = layout.deg[..k].iter().map(|&d| usize::from(d) * usize::from(d)).sum();
        let mut data = Vec::with_capacity(own_cells + parent_turns.data.len());

        for a in 0..k {
            let r = layout.first + a as u32;
            let v = junction[r as usize];
            let d = usize::from(layout.deg[a]);
            offsets.push(data.len() as u32);
            degs.push(d as u16);
            if d > 0 {
                fill_closed_turns(g, m, dir_weights, loops.loops_at(r), v, mat_tmp, turns_tmp);
                data.extend_from_slice(mat_tmp);
            }
        }
        let base = data.len() as u32;
        data.extend_from_slice(&parent_turns.data);
        for (&poff, &pdeg) in parent_turns.offsets.iter().zip(&parent_turns.degs) {
            offsets.push(base + poff);
            degs.push(pdeg);
        }
        Self { offsets, degs, data }
    }

    #[inline(always)]
    pub(crate) fn get(&self, local_idx: usize) -> &[f64] {
        let off = self.offsets[local_idx] as usize;
        let d = usize::from(self.degs[local_idx]);
        &self.data[off..off + d * d]
    }

    /// Extracts closed turn tables for a child supernode's separator `U_C`,
    /// given the mapping of `U_C` into local vertex indices of `S`.
    pub(crate) fn extract_child(&self, v_map: &ChildVertexMap, f: usize) -> Self {
        match *v_map {
            ChildVertexMap::ExactSuffix { v_base } => {
                let m_c = f - v_base;
                if m_c == 0 {
                    return Self::empty();
                }
                let start = self.offsets[v_base] as usize;
                let mut offsets = Vec::with_capacity(m_c);
                let mut degs = Vec::with_capacity(m_c);
                for idx in v_base..f {
                    offsets.push(self.offsets[idx] - start as u32);
                    degs.push(self.degs[idx]);
                }
                let data = self.data[start..].to_vec();
                Self { offsets, degs, data }
            }
            ChildVertexMap::Mapped(ref verts) => {
                let mut offsets = Vec::with_capacity(verts.len());
                let mut degs = Vec::with_capacity(verts.len());
                let total: usize = verts
                    .iter()
                    .map(|&loc| {
                        let d = usize::from(self.degs[loc as usize]);
                        d * d
                    })
                    .sum();
                let mut data = Vec::with_capacity(total);
                for &loc in verts {
                    let l = loc as usize;
                    let d = self.degs[l];
                    offsets.push(data.len() as u32);
                    degs.push(d);
                    data.extend_from_slice(self.get(l));
                }
                Self { offsets, degs, data }
            }
        }
    }
}

/// Dense contribution block passed bottom-up from a child supernode `C` to its
/// parent `S` (`P_{U_C} × P_{U_C}` row-major).
pub(crate) struct ContribBlock {
    pub(crate) p_u: usize,
    pub(crate) val: Vec<f32>,
    /// Empty when `perfect_prune == false`; otherwise `p_u * p_u` witness ranks.
    pub(crate) wit: Vec<u32>,
}

impl ContribBlock {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            p_u: 0,
            val: Vec::new(),
            wit: Vec::new(),
        }
    }
}

/// Vertex-level mapping of a child separator `U_C` into parent frontal indices `0..f`.
pub(crate) enum ChildVertexMap {
    ExactSuffix { v_base: usize },
    Mapped(Vec<u32>),
}

/// Maps child separator `u_c` into parent frontal vertex indices `0..f`.
pub(crate) fn map_child_vertices(first: u32, end: u32, sep: &[u32], f: usize, u_c: &[u32]) -> ChildVertexMap {
    let m_c = u_c.len();
    let m = sep.len();
    let k = (end - first) as usize;

    if m_c == 0 {
        return ChildVertexMap::ExactSuffix { v_base: f };
    }
    if m_c <= m {
        if u_c == &sep[m - m_c..] {
            return ChildVertexMap::ExactSuffix { v_base: f - m_c };
        }
    } else {
        let inside = m_c - m;
        if inside <= k {
            let expected_start = end - inside as u32;
            if u_c[0] == expected_start && u_c[inside - 1] == end - 1 && &u_c[inside..] == sep {
                return ChildVertexMap::ExactSuffix { v_base: k - inside };
            }
        }
    }

    let mut verts = Vec::with_capacity(m_c);
    let mut idx = 0usize;
    while idx < m_c && u_c[idx] < end {
        let u = u_c[idx];
        debug_assert!(u >= first, "child separator vertex {u} below parent first {first}");
        verts.push(u - first);
        idx += 1;
    }
    let rem = &u_c[idx..];
    if !rem.is_empty() {
        if rem.len() == m && rem == sep {
            for pos in k..f {
                verts.push(pos as u32);
            }
        } else if m > rem.len().saturating_mul(4) {
            let mut pos = 0usize;
            for &u in rem {
                pos += sep[pos..].partition_point(|&v| v < u);
                debug_assert!(pos < m && sep[pos] == u, "child separator vertex {u} missing from parent sep");
                verts.push((k + pos) as u32);
                pos += 1;
            }
        } else {
            let mut pos = 0usize;
            for &u in rem {
                while pos < m && sep[pos] < u {
                    pos += 1;
                }
                debug_assert!(pos < m && sep[pos] == u, "child separator vertex {u} missing from parent sep");
                verts.push((k + pos) as u32);
                pos += 1;
            }
        }
    }
    ChildVertexMap::Mapped(verts)
}

/// Port-level mapping of a child separator `U_C` into parent port indices `0..p_f`.
pub(crate) enum ChildPortMap<'a> {
    ExactSuffix { p_base: usize },
    Mapped(&'a [u32]),
}

/// Populates `map_p` if needed and returns the [`ChildPortMap`] for `u_c`.
pub(crate) fn build_child_port_map<'a>(layout: &FrontLayout, sep: &[u32], u_c: &[u32], map_p: &'a mut Vec<u32>) -> ChildPortMap<'a> {
    match map_child_vertices(layout.first, layout.end, sep, layout.f, u_c) {
        ChildVertexMap::ExactSuffix { v_base } => ChildPortMap::ExactSuffix {
            p_base: layout.off[v_base] as usize,
        },
        ChildVertexMap::Mapped(verts) => {
            map_p.clear();
            for loc in verts {
                let lo = layout.off[loc as usize];
                let hi = layout.off[loc as usize + 1];
                map_p.extend(lo..hi);
            }
            ChildPortMap::Mapped(map_p.as_slice())
        }
    }
}

/// Scatters child contribution block `cb` into parent frontal matrix `(val, wit)`
/// using element-wise min (strict `<` preserves canonical child order).
pub(crate) fn scatter_contrib_block(front_val: &mut [f32], front_wit: &mut [u32], p_f: usize, cb: &ContribBlock, port_map: ChildPortMap<'_>, record_wit: bool) {
    let p_u_c = cb.p_u;
    if p_u_c == 0 {
        return;
    }
    match port_map {
        ChildPortMap::ExactSuffix { p_base } => {
            debug_assert_eq!(p_base + p_u_c, p_f);
            if record_wit {
                for i_c in 0..p_u_c {
                    let dst_off = (p_base + i_c) * p_f + p_base;
                    let src_off = i_c * p_u_c;
                    let dv = &mut front_val[dst_off..dst_off + p_u_c];
                    let dw = &mut front_wit[dst_off..dst_off + p_u_c];
                    let sv = &cb.val[src_off..src_off + p_u_c];
                    let sw = &cb.wit[src_off..src_off + p_u_c];
                    for (((d, d_w), &v), &w) in dv.iter_mut().zip(dw.iter_mut()).zip(sv.iter()).zip(sw.iter()) {
                        if v < *d {
                            *d = v;
                            *d_w = w;
                        }
                    }
                }
            } else {
                for i_c in 0..p_u_c {
                    let dst_off = (p_base + i_c) * p_f + p_base;
                    let src_off = i_c * p_u_c;
                    let dv = &mut front_val[dst_off..dst_off + p_u_c];
                    let sv = &cb.val[src_off..src_off + p_u_c];
                    for (d, &v) in dv.iter_mut().zip(sv.iter()) {
                        if v < *d {
                            *d = v;
                        }
                    }
                }
            }
        }
        ChildPortMap::Mapped(map_p) => {
            debug_assert_eq!(map_p.len(), p_u_c);
            if record_wit {
                for (i_c, &dst_i) in map_p.iter().enumerate() {
                    let dst_row = dst_i as usize * p_f;
                    let src_row = i_c * p_u_c;
                    let sv = &cb.val[src_row..src_row + p_u_c];
                    let sw = &cb.wit[src_row..src_row + p_u_c];
                    for ((&dst_j, &v), &w) in map_p.iter().zip(sv.iter()).zip(sw.iter()) {
                        let dj = dst_row + dst_j as usize;
                        if v < front_val[dj] {
                            front_val[dj] = v;
                            front_wit[dj] = w;
                        }
                    }
                }
            } else {
                for (i_c, &dst_i) in map_p.iter().enumerate() {
                    let dst_row = dst_i as usize * p_f;
                    let src_row = i_c * p_u_c;
                    let sv = &cb.val[src_row..src_row + p_u_c];
                    for (&dst_j, &v) in map_p.iter().zip(sv.iter()) {
                        let dj = dst_row + dst_j as usize;
                        if v < front_val[dj] {
                            front_val[dj] = v;
                        }
                    }
                }
            }
        }
    }
}

/// Extracts the trailing `p_u × p_u` contribution block from a completed
/// frontal matrix (`p_u = p_f - p_s`).
pub(crate) fn extract_contrib_block(front_val: &[f32], front_wit: &[u32], p_s: usize, p_f: usize, record_wit: bool) -> ContribBlock {
    let p_u = p_f - p_s;
    if p_u == 0 {
        return ContribBlock::empty();
    }
    let mut val = vec![f32::INFINITY; p_u * p_u];
    for i in 0..p_u {
        let src = (p_s + i) * p_f + p_s;
        val[i * p_u..(i + 1) * p_u].copy_from_slice(&front_val[src..src + p_u]);
    }
    let wit = if record_wit {
        let mut w = vec![WIT_NONE; p_u * p_u];
        for i in 0..p_u {
            let src = (p_s + i) * p_f + p_s;
            w[i * p_u..(i + 1) * p_u].copy_from_slice(&front_wit[src..src + p_u]);
        }
        w
    } else {
        Vec::new()
    };
    ContribBlock { p_u, val, wit }
}

/// Extracts the `P_{U_C} × P_{U_C}` submatrix of `m_perf` for a child supernode
/// in Top-Down, preserving `INF` on all diagonal blocks `M_perf[u, u]`.
pub(crate) fn extract_child_perf(m_perf: &[f32], layout: &FrontLayout, v_map: &ChildVertexMap) -> Vec<f32> {
    let p_f = layout.p_f;
    match *v_map {
        ChildVertexMap::ExactSuffix { v_base } => {
            let p_base = layout.off[v_base] as usize;
            let p_u_c = p_f - p_base;
            if p_u_c == 0 {
                return Vec::new();
            }
            let mut out = vec![f32::INFINITY; p_u_c * p_u_c];
            for i in 0..p_u_c {
                let src = (p_base + i) * p_f + p_base;
                out[i * p_u_c..(i + 1) * p_u_c].copy_from_slice(&m_perf[src..src + p_u_c]);
            }
            out
        }
        ChildVertexMap::Mapped(ref verts) => {
            let mut map_p = Vec::new();
            for &loc in verts {
                let lo = layout.off[loc as usize];
                let hi = layout.off[loc as usize + 1];
                map_p.extend(lo..hi);
            }
            let p_u_c = map_p.len();
            if p_u_c == 0 {
                return Vec::new();
            }
            let mut out = vec![f32::INFINITY; p_u_c * p_u_c];
            for (i_c, &src_i) in map_p.iter().enumerate() {
                let src_row = src_i as usize * p_f;
                let dst_row = &mut out[i_c * p_u_c..(i_c + 1) * p_u_c];
                for (j_c, &src_j) in map_p.iter().enumerate() {
                    dst_row[j_c] = m_perf[src_row + src_j as usize];
                }
            }
            out
        }
    }
}

// ============================================================================
// Bottom-Up Tropical Schur Complement (Adaptive Dense-SIMD / Sparse-Row)
// ============================================================================

enum PivotRowKind {
    Empty,
    Sparse(usize), // index into sparse_rows
    Dense,
}

/// Reusable scratch buffers for pivot-row sparsity classification in BU Schur update.
#[derive(Default)]
pub(crate) struct SchurScratch {
    kinds: Vec<PivotRowKind>,
    sparse_rows: Vec<Vec<(u32, f32)>>,
    active_q_all: Vec<usize>,
}

#[inline(always)]
fn relax_dense_1_wit(dst_val: &mut [f32], dst_wit: &mut [u32], c0: f32, r0: &[f32], pivot_rank: u32) {
    for ((dv, dw), &s0) in dst_val.iter_mut().zip(dst_wit.iter_mut()).zip(r0.iter()) {
        let cand = c0 + s0;
        let better = cand < *dv;
        *dv = if better { cand } else { *dv };
        *dw = if better { pivot_rank } else { *dw };
    }
}

#[inline(always)]
fn relax_dense_2_wit(dst_val: &mut [f32], dst_wit: &mut [u32], c: [f32; 2], r: [&[f32]; 2], pivot_rank: u32) {
    let [c0, c1] = c;
    let [r0, r1] = r;
    for (((dv, dw), &s0), &s1) in dst_val.iter_mut().zip(dst_wit.iter_mut()).zip(r0.iter()).zip(r1.iter()) {
        let a0 = c0 + s0;
        let a1 = c1 + s1;
        let cand = if a0 < a1 { a0 } else { a1 };
        let better = cand < *dv;
        *dv = if better { cand } else { *dv };
        *dw = if better { pivot_rank } else { *dw };
    }
}

#[inline(always)]
fn relax_dense_4_wit(dst_val: &mut [f32], dst_wit: &mut [u32], c: [f32; 4], r: [&[f32]; 4], pivot_rank: u32) {
    let [c0, c1, c2, c3] = c;
    let [r0, r1, r2, r3] = r;
    for (((((dv, dw), &s0), &s1), &s2), &s3) in dst_val
        .iter_mut()
        .zip(dst_wit.iter_mut())
        .zip(r0.iter())
        .zip(r1.iter())
        .zip(r2.iter())
        .zip(r3.iter())
    {
        let a0 = c0 + s0;
        let a1 = c1 + s1;
        let a2 = c2 + s2;
        let a3 = c3 + s3;
        let m01 = if a0 < a1 { a0 } else { a1 };
        let m23 = if a2 < a3 { a2 } else { a3 };
        let cand = if m01 < m23 { m01 } else { m23 };
        let better = cand < *dv;
        *dv = if better { cand } else { *dv };
        *dw = if better { pivot_rank } else { *dw };
    }
}

#[inline(always)]
pub(crate) fn relax_dense_1_novit(dst_val: &mut [f32], c0: f32, r0: &[f32]) {
    for (dv, &s0) in dst_val.iter_mut().zip(r0.iter()) {
        let cand = c0 + s0;
        *dv = if cand < *dv { cand } else { *dv };
    }
}

#[inline(always)]
pub(crate) fn relax_dense_2_novit(dst_val: &mut [f32], c: [f32; 2], r: [&[f32]; 2]) {
    let [c0, c1] = c;
    let [r0, r1] = r;
    for ((dv, &s0), &s1) in dst_val.iter_mut().zip(r0.iter()).zip(r1.iter()) {
        let a0 = c0 + s0;
        let a1 = c1 + s1;
        let cand = if a0 < a1 { a0 } else { a1 };
        *dv = if cand < *dv { cand } else { *dv };
    }
}

#[inline(always)]
pub(crate) fn relax_dense_4_novit(dst_val: &mut [f32], c: [f32; 4], r: [&[f32]; 4]) {
    let [c0, c1, c2, c3] = c;
    let [r0, r1, r2, r3] = r;
    for ((((dv, &s0), &s1), &s2), &s3) in dst_val.iter_mut().zip(r0.iter()).zip(r1.iter()).zip(r2.iter()).zip(r3.iter()) {
        let a0 = c0 + s0;
        let a1 = c1 + s1;
        let a2 = c2 + s2;
        let a3 = c3 + s3;
        let m01 = if a0 < a1 { a0 } else { a1 };
        let m23 = if a2 < a3 { a2 } else { a3 };
        let cand = if m01 < m23 { m01 } else { m23 };
        *dv = if cand < *dv { cand } else { *dv };
    }
}

/// Applies one row's Schur complement update for pivot `pivot_rank`.
#[allow(clippy::too_many_arguments)]
#[inline]
fn schur_update_row(
    row_val: &mut [f32],
    row_wit: Option<&mut [u32]>,
    pivot_above: &[f32],
    p_f: usize,
    off_a: usize,
    d_p: usize,
    r_start: usize,
    t_p_star: &[f64],
    pivot_rank: u32,
    kinds: &[PivotRowKind],
    sparse_rows: &[Vec<(u32, f32)>],
    active_q_all: &[usize],
) {
    let (left_part, dst_val) = row_val.split_at_mut(r_start);
    let col_p = &left_part[off_a..off_a + d_p];
    // Fast skip: if no finite incoming path from this row to pivot `p`, do nothing.
    if !col_p.iter().any(|w| w.is_finite()) {
        return;
    }

    // Compute `c[q] = min_r (f64(col_p[r]) + t_p_star[r, q]) as f32` for non-empty `q`.
    let mut c_stack = [f64::INFINITY; 16];
    let mut c_heap;
    let c_acc: &mut [f64] = if d_p <= 16 {
        &mut c_stack[..d_p]
    } else {
        c_heap = vec![f64::INFINITY; d_p];
        &mut c_heap
    };
    for (r, &w1) in col_p.iter().enumerate() {
        if !w1.is_finite() {
            continue;
        }
        let w1_f64 = f64::from(w1);
        let t_row = &t_p_star[r * d_p..(r + 1) * d_p];
        for &q in active_q_all {
            let t = t_row[q];
            if t.is_finite() {
                let cand = w1_f64 + t;
                if cand < c_acc[q] {
                    c_acc[q] = cand;
                }
            }
        }
    }

    // Collect dense active `(q, c_iq)` pairs (stack fast path for <= 16) and run
    // sparse active `q` updates immediately.
    let mut dense_stack = [(0usize, 0.0f32); 16];
    let mut dense_len = 0usize;
    let mut dense_heap: Vec<(usize, f32)> = Vec::new();

    if let Some(rw) = row_wit {
        let dst_wit = &mut rw[r_start..];
        for &q in active_q_all {
            let cf = c_acc[q];
            if !cf.is_finite() {
                continue;
            }
            let c_iq = cf as f32;
            match kinds[q] {
                PivotRowKind::Empty => {}
                PivotRowKind::Sparse(si) => {
                    for &(j, w2) in &sparse_rows[si] {
                        let cand = c_iq + w2;
                        let ju = j as usize;
                        if cand < dst_val[ju] {
                            dst_val[ju] = cand;
                            dst_wit[ju] = pivot_rank;
                        }
                    }
                }
                PivotRowKind::Dense => {
                    if dense_len < 16 && dense_heap.is_empty() {
                        dense_stack[dense_len] = (q, c_iq);
                        dense_len += 1;
                    } else {
                        if dense_heap.is_empty() {
                            dense_heap.extend_from_slice(&dense_stack[..dense_len]);
                        }
                        dense_heap.push((q, c_iq));
                    }
                }
            }
        }
        let dense: &[(usize, f32)] = if dense_heap.is_empty() { &dense_stack[..dense_len] } else { &dense_heap };
        let mut idx = 0usize;
        while idx + 4 <= dense.len() {
            let (q0, c0) = dense[idx];
            let (q1, c1) = dense[idx + 1];
            let (q2, c2) = dense[idx + 2];
            let (q3, c3) = dense[idx + 3];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            let r1 = &pivot_above[(off_a + q1) * p_f + r_start..(off_a + q1 + 1) * p_f];
            let r2 = &pivot_above[(off_a + q2) * p_f + r_start..(off_a + q2 + 1) * p_f];
            let r3 = &pivot_above[(off_a + q3) * p_f + r_start..(off_a + q3 + 1) * p_f];
            relax_dense_4_wit(dst_val, dst_wit, [c0, c1, c2, c3], [r0, r1, r2, r3], pivot_rank);
            idx += 4;
        }
        if idx + 2 <= dense.len() {
            let (q0, c0) = dense[idx];
            let (q1, c1) = dense[idx + 1];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            let r1 = &pivot_above[(off_a + q1) * p_f + r_start..(off_a + q1 + 1) * p_f];
            relax_dense_2_wit(dst_val, dst_wit, [c0, c1], [r0, r1], pivot_rank);
            idx += 2;
        }
        if idx < dense.len() {
            let (q0, c0) = dense[idx];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            relax_dense_1_wit(dst_val, dst_wit, c0, r0, pivot_rank);
        }
    } else {
        for &q in active_q_all {
            let cf = c_acc[q];
            if !cf.is_finite() {
                continue;
            }
            let c_iq = cf as f32;
            match kinds[q] {
                PivotRowKind::Empty => {}
                PivotRowKind::Sparse(si) => {
                    for &(j, w2) in &sparse_rows[si] {
                        let cand = c_iq + w2;
                        let ju = j as usize;
                        if cand < dst_val[ju] {
                            dst_val[ju] = cand;
                        }
                    }
                }
                PivotRowKind::Dense => {
                    if dense_len < 16 && dense_heap.is_empty() {
                        dense_stack[dense_len] = (q, c_iq);
                        dense_len += 1;
                    } else {
                        if dense_heap.is_empty() {
                            dense_heap.extend_from_slice(&dense_stack[..dense_len]);
                        }
                        dense_heap.push((q, c_iq));
                    }
                }
            }
        }
        let dense: &[(usize, f32)] = if dense_heap.is_empty() { &dense_stack[..dense_len] } else { &dense_heap };
        let mut idx = 0usize;
        while idx + 4 <= dense.len() {
            let (q0, c0) = dense[idx];
            let (q1, c1) = dense[idx + 1];
            let (q2, c2) = dense[idx + 2];
            let (q3, c3) = dense[idx + 3];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            let r1 = &pivot_above[(off_a + q1) * p_f + r_start..(off_a + q1 + 1) * p_f];
            let r2 = &pivot_above[(off_a + q2) * p_f + r_start..(off_a + q2 + 1) * p_f];
            let r3 = &pivot_above[(off_a + q3) * p_f + r_start..(off_a + q3 + 1) * p_f];
            relax_dense_4_novit(dst_val, [c0, c1, c2, c3], [r0, r1, r2, r3]);
            idx += 4;
        }
        if idx + 2 <= dense.len() {
            let (q0, c0) = dense[idx];
            let (q1, c1) = dense[idx + 1];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            let r1 = &pivot_above[(off_a + q1) * p_f + r_start..(off_a + q1 + 1) * p_f];
            relax_dense_2_novit(dst_val, [c0, c1], [r0, r1]);
            idx += 2;
        }
        if idx < dense.len() {
            let (q0, c0) = dense[idx];
            let r0 = &pivot_above[(off_a + q0) * p_f + r_start..(off_a + q0 + 1) * p_f];
            relax_dense_1_novit(dst_val, c0, r0);
        }
    }
}

/// Runs pivot `pivot_rank`'s tropical Schur complement update on `M[R, R]`,
/// switching adaptively between compact sparse-row scatter (`density < 1/8`)
/// and unit-stride 4-way SIMD dense updates, and parallelizing across rows
/// via `par_chunks_mut` when `P_R >= par_row_threshold`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bu_schur_update(
    front_val: &mut [f32],
    front_wit: &mut [u32],
    p_f: usize,
    off_a: usize,
    d_p: usize,
    r_start: usize,
    t_p_star: &[f64],
    pivot_rank: u32,
    record_wit: bool,
    par_row_threshold: usize,
    sc: &mut SchurScratch,
) {
    let p_r = p_f - r_start;
    if d_p == 0 || p_r == 0 {
        return;
    }

    sc.kinds.clear();
    sc.active_q_all.clear();
    let mut sparse_used = 0usize;

    let (pivot_above, trailing_val) = front_val.split_at_mut(r_start * p_f);
    for q in 0..d_p {
        let row_q = &pivot_above[(off_a + q) * p_f + r_start..(off_a + q + 1) * p_f];
        let nnz = row_q.iter().filter(|w| w.is_finite()).count();
        if nnz == 0 {
            sc.kinds.push(PivotRowKind::Empty);
        } else if nnz * 8 < p_r {
            if sparse_used == sc.sparse_rows.len() {
                sc.sparse_rows.push(Vec::with_capacity(nnz));
            }
            let buf = &mut sc.sparse_rows[sparse_used];
            buf.clear();
            for (j, &w) in row_q.iter().enumerate() {
                if w.is_finite() {
                    buf.push((j as u32, w));
                }
            }
            sc.kinds.push(PivotRowKind::Sparse(sparse_used));
            sc.active_q_all.push(q);
            sparse_used += 1;
        } else {
            sc.kinds.push(PivotRowKind::Dense);
            sc.active_q_all.push(q);
        }
    }
    if sc.active_q_all.is_empty() {
        return;
    }

    let kinds = &sc.kinds;
    let sparse_rows = &sc.sparse_rows;
    let active_q_all = &sc.active_q_all;
    let use_par = p_r >= par_row_threshold;

    if record_wit {
        let (_, trailing_wit) = front_wit.split_at_mut(r_start * p_f);
        if use_par {
            trailing_val
                .par_chunks_mut(p_f)
                .zip(trailing_wit.par_chunks_mut(p_f))
                .with_min_len(16)
                .for_each(|(rv, rw)| {
                    schur_update_row(
                        rv,
                        Some(rw),
                        pivot_above,
                        p_f,
                        off_a,
                        d_p,
                        r_start,
                        t_p_star,
                        pivot_rank,
                        kinds,
                        sparse_rows,
                        active_q_all,
                    );
                });
        } else {
            for (rv, rw) in trailing_val.chunks_exact_mut(p_f).zip(trailing_wit.chunks_exact_mut(p_f)) {
                schur_update_row(
                    rv,
                    Some(rw),
                    pivot_above,
                    p_f,
                    off_a,
                    d_p,
                    r_start,
                    t_p_star,
                    pivot_rank,
                    kinds,
                    sparse_rows,
                    active_q_all,
                );
            }
        }
    } else if use_par {
        trailing_val.par_chunks_mut(p_f).with_min_len(16).for_each(|rv| {
            schur_update_row(
                rv,
                None,
                pivot_above,
                p_f,
                off_a,
                d_p,
                r_start,
                t_p_star,
                pivot_rank,
                kinds,
                sparse_rows,
                active_q_all,
            );
        });
    } else {
        for rv in trailing_val.chunks_exact_mut(p_f) {
            schur_update_row(
                rv,
                None,
                pivot_above,
                p_f,
                off_a,
                d_p,
                r_start,
                t_p_star,
                pivot_rank,
                kinds,
                sparse_rows,
                active_q_all,
            );
        }
    }
}

// ============================================================================
// Top-Down Dense-Sparse Tropical Matrix-Vector Relaxation Kernels
// ============================================================================

/// Upward relaxation in Top-Down:
/// `M_perf[I_x, A_j] <- min(..., X_to_U_out ⊗ M_perf[A_j, A_j])`.
///
/// `xu_off[a_x]..xu_off[a_x + 1]` indexes the finite `(k_col, c)` pairs for
/// outgoing port `a_x` of `x` in `xu_pairs`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn td_relax_upward(
    m_perf: &mut [f32],
    p_f: usize,
    off_j: usize,
    d_x: usize,
    r_start: usize,
    xu_off: &[u32],
    xu_pairs: &[(u32, f32)],
    par_row_threshold: usize,
) {
    let p_a = p_f - r_start;
    if d_x == 0 || p_a == 0 || xu_pairs.is_empty() {
        return;
    }
    let (top_part, a_rows) = m_perf.split_at_mut(r_start * p_f);
    let x_rows = &mut top_part[off_j * p_f..r_start * p_f];

    let relax_one = |a_x: usize, x_row_full: &mut [f32]| {
        let lo = xu_off[a_x] as usize;
        let hi = xu_off[a_x + 1] as usize;
        if lo == hi {
            return;
        }
        let pairs = &xu_pairs[lo..hi];
        let dst = &mut x_row_full[r_start..p_f];
        let mut idx = 0usize;
        while idx + 4 <= pairs.len() {
            let (k0, c0) = pairs[idx];
            let (k1, c1) = pairs[idx + 1];
            let (k2, c2) = pairs[idx + 2];
            let (k3, c3) = pairs[idx + 3];
            let r0 = &a_rows[k0 as usize * p_f + r_start..(k0 as usize + 1) * p_f];
            let r1 = &a_rows[k1 as usize * p_f + r_start..(k1 as usize + 1) * p_f];
            let r2 = &a_rows[k2 as usize * p_f + r_start..(k2 as usize + 1) * p_f];
            let r3 = &a_rows[k3 as usize * p_f + r_start..(k3 as usize + 1) * p_f];
            relax_dense_4_novit(dst, [c0, c1, c2, c3], [r0, r1, r2, r3]);
            idx += 4;
        }
        if idx + 2 <= pairs.len() {
            let (k0, c0) = pairs[idx];
            let (k1, c1) = pairs[idx + 1];
            let r0 = &a_rows[k0 as usize * p_f + r_start..(k0 as usize + 1) * p_f];
            let r1 = &a_rows[k1 as usize * p_f + r_start..(k1 as usize + 1) * p_f];
            relax_dense_2_novit(dst, [c0, c1], [r0, r1]);
            idx += 2;
        }
        if idx < pairs.len() {
            let (k0, c0) = pairs[idx];
            let r0 = &a_rows[k0 as usize * p_f + r_start..(k0 as usize + 1) * p_f];
            relax_dense_1_novit(dst, c0, r0);
        }
    };

    if p_a >= par_row_threshold && d_x >= 2 && xu_pairs.len() >= 16 {
        x_rows.par_chunks_mut(p_f).enumerate().for_each(|(a_x, x_row)| relax_one(a_x, x_row));
    } else {
        for (a_x, x_row) in x_rows.chunks_exact_mut(p_f).enumerate() {
            relax_one(a_x, x_row);
        }
    }
}

#[inline(always)]
fn dot_min_1(a: &[f32], u0: &[f32], mut acc0: f32) -> f32 {
    for (&mv, &v0) in a.iter().zip(u0.iter()) {
        let s = mv + v0;
        acc0 = if s < acc0 { s } else { acc0 };
    }
    acc0
}

#[inline(always)]
fn dot_min_2(a: &[f32], u0: &[f32], u1: &[f32], mut acc0: f32, mut acc1: f32) -> (f32, f32) {
    for ((&mv, &v0), &v1) in a.iter().zip(u0.iter()).zip(u1.iter()) {
        let s0 = mv + v0;
        let s1 = mv + v1;
        acc0 = if s0 < acc0 { s0 } else { acc0 };
        acc1 = if s1 < acc1 { s1 } else { acc1 };
    }
    (acc0, acc1)
}

#[inline(always)]
fn dot_min_4(a: &[f32], u: [&[f32]; 4], mut acc: [f32; 4]) -> [f32; 4] {
    let [u0, u1, u2, u3] = u;
    for ((((&mv, &v0), &v1), &v2), &v3) in a.iter().zip(u0.iter()).zip(u1.iter()).zip(u2.iter()).zip(u3.iter()) {
        let s0 = mv + v0;
        let s1 = mv + v1;
        let s2 = mv + v2;
        let s3 = mv + v3;
        acc[0] = if s0 < acc[0] { s0 } else { acc[0] };
        acc[1] = if s1 < acc[1] { s1 } else { acc[1] };
        acc[2] = if s2 < acc[2] { s2 } else { acc[2] };
        acc[3] = if s3 < acc[3] { s3 } else { acc[3] };
    }
    acc
}

/// Downward relaxation in Top-Down:
/// `M_perf[A_j, I_x] <- min(..., M_perf[A_j, A_j] ⊗ U_in_to_X)`.
///
/// Switches adaptively between:
/// - **Dense branchless SIMD dot-min** (reusing each load of `a_part[k]` across
///   4 ports of `x` simultaneously with zero branches!) when `active_k` density
///   is `>= 1/8`.
/// - **Compact sparse dot-min** (iterating only finite `(k_col, u)` pairs) when
///   `active_k` density is `< 1/8`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn td_relax_downward(
    m_perf: &mut [f32],
    p_f: usize,
    off_j: usize,
    d_x: usize,
    r_start: usize,
    active_k: &[u32],
    u_in_to_x_by_k: &[f32],
    u_in_to_x_t: &[f32],
    par_row_threshold: usize,
) {
    let p_a = p_f - r_start;
    if d_x == 0 || p_a == 0 || active_k.is_empty() {
        return;
    }
    let (_, a_rows) = m_perf.split_at_mut(r_start * p_f);
    let use_dense = active_k.len() * 8 >= p_a;

    if use_dense {
        let relax_row = |row: &mut [f32]| {
            let (left_part, a_part) = row.split_at_mut(r_start);
            let dst_x = &mut left_part[off_j..r_start];
            let mut b = 0usize;
            while b + 4 <= d_x {
                let res = dot_min_4(
                    a_part,
                    [
                        &u_in_to_x_t[b * p_a..(b + 1) * p_a],
                        &u_in_to_x_t[(b + 1) * p_a..(b + 2) * p_a],
                        &u_in_to_x_t[(b + 2) * p_a..(b + 3) * p_a],
                        &u_in_to_x_t[(b + 3) * p_a..(b + 4) * p_a],
                    ],
                    [dst_x[b], dst_x[b + 1], dst_x[b + 2], dst_x[b + 3]],
                );
                dst_x[b] = res[0];
                dst_x[b + 1] = res[1];
                dst_x[b + 2] = res[2];
                dst_x[b + 3] = res[3];
                b += 4;
            }
            if b + 2 <= d_x {
                let (r0, r1) = dot_min_2(
                    a_part,
                    &u_in_to_x_t[b * p_a..(b + 1) * p_a],
                    &u_in_to_x_t[(b + 1) * p_a..(b + 2) * p_a],
                    dst_x[b],
                    dst_x[b + 1],
                );
                dst_x[b] = r0;
                dst_x[b + 1] = r1;
                b += 2;
            }
            if b < d_x {
                dst_x[b] = dot_min_1(a_part, &u_in_to_x_t[b * p_a..(b + 1) * p_a], dst_x[b]);
            }
        };

        if p_a >= par_row_threshold {
            a_rows.par_chunks_mut(p_f).with_min_len(16).for_each(relax_row);
        } else {
            for row in a_rows.chunks_exact_mut(p_f) {
                relax_row(row);
            }
        }
    } else {
        let relax_row = |row: &mut [f32]| {
            let (left_part, a_part) = row.split_at_mut(r_start);
            let dst_x = &mut left_part[off_j..r_start];
            for (ki, &k_col) in active_k.iter().enumerate() {
                let mv = a_part[k_col as usize];
                let u_row = &u_in_to_x_by_k[ki * d_x..(ki + 1) * d_x];
                for (dst, &u) in dst_x.iter_mut().zip(u_row.iter()) {
                    let cand = mv + u;
                    *dst = if cand < *dst { cand } else { *dst };
                }
            }
        };

        if p_a >= par_row_threshold && active_k.len() >= 16 {
            a_rows.par_chunks_mut(p_f).with_min_len(16).for_each(relax_row);
        } else {
            for row in a_rows.chunks_exact_mut(p_f) {
                relax_row(row);
            }
        }
    }
}
