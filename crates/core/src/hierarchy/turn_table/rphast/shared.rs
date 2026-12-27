//! Lazy incremental shared-forward-climb Turn-Table CCH for `1 × N` matrix queries.

use super::super::prefetch::{PrefetchScratch, prefetch_climb, prefetch_climb_v2, prefetch_climb_v3};
use super::super::query::{BwdParent, FwdParent, Outcome, ShortcutStep};
use super::super::unpack::{UnpackCache, UnpackCtx, UnpackCtxV2, UnpackCtxV3};
use super::super::v2::{ColdClimbBuf, V2Data};
use super::super::v3::format::{EvalMode, FnRelaxSink, PORT_VALUE_MASK, eval_entry_multi_outline, is_nonneg_finite};
use super::super::v3::{ColdClimbBufV3, V3Data, eval_entry_mode};
use super::super::{TurnTable, TurnTableRepr, V1Data, public_weight};
use super::{
    DirArcTables, MatrixCell, UnpackTarget, reconstruct_fwd_chain, same_edge_candidate, same_edge_cell, snap_eligible, unpack_and_verify, unpack_and_verify_v2,
    unpack_and_verify_v3,
};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::hierarchy::rank_map::ScratchRankMap;
use crate::search::{MAX_BYTES_KEPT, SearchControl, SearchStopped, Snap, WorkBatch, portion};

#[derive(Clone, Copy)]
struct SharedFwdNode {
    off: u32,
    min_dist: f32,
    min_out: f32,
    deg: u16,
    counted: bool,
}

#[derive(Clone, Copy)]
struct SharedBwdNode {
    dist_off: u32,
    min_dist: f32,
    deg: u16,
    counted: bool,
}

struct SharedQueryCtx<'a, 'g> {
    tt: &'a TurnTable,
    v1: &'a V1Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
}

struct SharedQueryCtxV2<'a, 'g> {
    tt: &'a TurnTable,
    v2: &'a V2Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
}

struct SharedQueryCtxV3<'a, 'g> {
    tt: &'a TurnTable,
    v3: &'a V3Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
    d: f32,
}

const V3_HOT_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const V3_HOT_CACHE_SEEN: u32 = u32::MAX - 1;

#[derive(Clone, Copy)]
struct CachedHotNodeV3 {
    parent_pos: u32,
    deg: u16,
    t_off: u32,
    arc_lo: u32,
    arc_hi: u32,
    entry_lo: u32,
}

#[derive(Clone, Copy)]
struct CachedHotArcV3 {
    y_pos: u32,
    entry_hi: u32,
    y_deg: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CachedHotEdgeV3 {
    a: u8,
    b: u8,
    seg_rel: u16,
    w: f32,
}

/// Strictly per-request / per-batch flat `f32` evaluation cache for `SWTTCH03`
/// hot nodes visited repeatedly during `SharedForwardQuery` climbs (`1 × N`,
/// `N × 1`, detours, and rectangular matrices).
///
/// Uses 2nd-visit admission (`V3_HOT_CACHE_SEEN`) so single-visit private hot
/// tails pay zero materialization cost while shared ancestors get compact
/// L2-resident flat `f32` sweeps with zero per-arc `record_deg` lookups.
#[derive(Default)]
struct V3HotDirCache {
    v3_id: u64,
    d_bits: u32,
    upward: bool,
    valid: bool,
    slot: ScratchRankMap,
    nodes: Vec<CachedHotNodeV3>,
    t_star: Vec<f32>,
    arcs: Vec<CachedHotArcV3>,
    entries: Vec<CachedHotEdgeV3>,
}

impl V3HotDirCache {
    #[inline]
    fn bytes(&self) -> usize {
        self.slot.bytes()
            + self.nodes.capacity() * std::mem::size_of::<CachedHotNodeV3>()
            + self.t_star.capacity() * 4
            + self.arcs.capacity() * std::mem::size_of::<CachedHotArcV3>()
            + self.entries.capacity() * std::mem::size_of::<CachedHotEdgeV3>()
    }

    #[inline]
    fn used_bytes(&self) -> usize {
        self.nodes.len() * std::mem::size_of::<CachedHotNodeV3>()
            + self.t_star.len() * 4
            + self.arcs.len() * std::mem::size_of::<CachedHotArcV3>()
            + self.entries.len() * std::mem::size_of::<CachedHotEdgeV3>()
    }

    #[inline]
    fn clear(&mut self) {
        self.valid = false;
        if self.slot.bytes() > MAX_BYTES_KEPT {
            self.slot = ScratchRankMap::default();
        } else {
            self.slot.clear();
        }
        self.nodes.clear();
        self.t_star.clear();
        self.arcs.clear();
        self.entries.clear();
    }

    #[inline]
    fn prepare(&mut self, v3_id: u64, d_bits: u32, upward: bool, retain: bool) {
        if !retain || !self.valid || self.v3_id != v3_id || self.d_bits != d_bits || self.upward != upward {
            self.clear();
            self.v3_id = v3_id;
            self.d_bits = d_bits;
            self.upward = upward;
            self.valid = true;
        }
    }

    #[inline]
    fn cached_parent_pos(&self, x_pos: u32) -> Option<u32> {
        let cid = self.slot.get(x_pos);
        (cid < V3_HOT_CACHE_SEEN).then(|| self.nodes[cid as usize].parent_pos)
    }

    /// Cache probe/admission:
    /// - When `admit_first` is true (multi-row batch), materializes on 1st visit.
    /// - When `admit_first` is false (single 1×N / N×1 call), uses 2nd-visit
    ///   admission (`V3_HOT_CACHE_SEEN`) so private 1-visit tails pay zero
    ///   materialization cost.
    /// - Materialization is strictly sequential (zero eager `v3.record_deg(y_pos)`
    ///   calls); `arc.y_deg` is populated lazily on the first relaxation of each arc.
    #[inline]
    fn probe_or_admit<const UP: bool>(
        &mut self,
        v3: &V3Data,
        x_pos: u32,
        d_param: f32,
        eval_mode: EvalMode,
        admit_first: bool,
        hot_t_star: &mut Vec<f32>,
    ) -> Result<Option<usize>, ()> {
        let existing = self.slot.get(x_pos);
        if existing < V3_HOT_CACHE_SEEN {
            return Ok(Some(existing as usize));
        }
        if existing == NONE && !admit_first {
            if self.used_bytes() < V3_HOT_CACHE_MAX_BYTES {
                self.slot.insert(x_pos, V3_HOT_CACHE_SEEN);
            }
            return Ok(None);
        }
        if self.used_bytes() >= V3_HOT_CACHE_MAX_BYTES {
            return Ok(None);
        }
        self.insert_node_cold::<UP>(v3, x_pos, d_param, eval_mode, hot_t_star)
    }

    #[cold]
    #[inline(never)]
    fn insert_node_cold<const UP: bool>(
        &mut self,
        v3: &V3Data,
        x_pos: u32,
        d_param: f32,
        eval_mode: EvalMode,
        hot_t_star: &mut Vec<f32>,
    ) -> Result<Option<usize>, ()> {
        let rec = v3.hot_climb_fast(x_pos).ok_or(())?;
        let d = rec.deg;
        if d > 255 {
            return Ok(None);
        }
        let tot_dir = if UP { rec.tot_up_entries } else { rec.tot_dn_entries };
        let saved_t = self.t_star.len();
        let saved_arcs = self.arcs.len();
        let saved_entries = self.entries.len();

        let t_off = saved_t as u32;
        if UP || tot_dir > 0 {
            let t_slice: &[f32] = if rec.has_loops() {
                if !rec.eval_loop_matrix_mode(d_param, eval_mode, hot_t_star) {
                    return Err(());
                }
                hot_t_star
            } else {
                rec.t_raw
            };
            if t_slice.len() != d * d {
                return Err(());
            }
            for &t in t_slice {
                if t.is_nan() || t < 0.0 {
                    return Err(());
                }
            }
            self.t_star.extend_from_slice(t_slice);
        }

        let arc_lo = saved_arcs as u32;
        let entry_lo = saved_entries as u32;
        if tot_dir > 0 {
            if let Some((seg_lens, true)) = rec.fast_dir_seg_lens::<UP>() {
                static ONE_SEG_SENTINEL: [u8; 1] = [1];
                let (ports, segs) = if UP { (rec.up_ports, rec.up_segs) } else { (rec.down_ports, rec.down_segs) };
                let sl_len = seg_lens.len();
                let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
                let sl_last = sl_slice.len() - 1;
                let mut sl_cur = 0usize;
                let mut seg_cur = 0usize;
                let mut e_idx = 0usize;
                self.entries.reserve(tot_dir);

                if eval_mode == EvalMode::DMin {
                    for (&y_pos, &b_len) in rec.up_head_pos.iter().zip(rec.arc_lens) {
                        let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                        if cnt == 0 {
                            continue;
                        }
                        if y_pos >= x_pos {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        let next_e = e_idx + cnt;
                        if next_e > ports.len() {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        for &code in &ports[e_idx..next_e] {
                            let multi = usize::from(code >> 7);
                            let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                            let ns = if multi != 0 { sl_byte } else { 1 };
                            sl_cur += multi;
                            let seg_start = seg_cur;
                            seg_cur += ns;
                            if seg_cur > segs.len() {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let val = code & PORT_VALUE_MASK;
                            if val >= 0x40 {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let a = usize::from(val >> 3);
                            let b = usize::from(val & 0x07);
                            if (if UP { a } else { b }) >= d {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let w = segs[seg_start].eval_f32(d_param);
                            if !is_nonneg_finite(w) {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            self.entries.push(CachedHotEdgeV3 {
                                a: a as u8,
                                b: b as u8,
                                seg_rel: 0,
                                w,
                            });
                        }
                        if sl_cur > sl_len {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        self.arcs.push(CachedHotArcV3 {
                            y_pos,
                            entry_hi: self.entries.len() as u32,
                            y_deg: 0,
                        });
                        e_idx = next_e;
                    }
                } else {
                    for (&y_pos, &b_len) in rec.up_head_pos.iter().zip(rec.arc_lens) {
                        let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                        if cnt == 0 {
                            continue;
                        }
                        if y_pos >= x_pos {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        let next_e = e_idx + cnt;
                        if next_e > ports.len() {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        for &code in &ports[e_idx..next_e] {
                            let multi = usize::from(code >> 7);
                            let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                            let ns = if multi != 0 { sl_byte } else { 1 };
                            sl_cur += multi;
                            let seg_start = seg_cur;
                            seg_cur += ns;
                            if seg_cur > segs.len() {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let val = code & PORT_VALUE_MASK;
                            if val >= 0x40 {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let a = usize::from(val >> 3);
                            let b = usize::from(val & 0x07);
                            if (if UP { a } else { b }) >= d {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            let (w, best_rel) = if eval_mode == EvalMode::DMax {
                                let rel = ns - 1;
                                (segs[seg_start + rel].eval_f32(d_param), rel)
                            } else if ns == 1 {
                                (segs[seg_start].eval_f32(d_param), 0)
                            } else {
                                eval_entry_multi_outline(&segs[seg_start..seg_cur], d_param)
                            };
                            if !is_nonneg_finite(w) {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Err(());
                            }
                            if best_rel > u16::MAX as usize {
                                self.rollback(saved_t, saved_arcs, saved_entries);
                                return Ok(None);
                            }
                            self.entries.push(CachedHotEdgeV3 {
                                a: a as u8,
                                b: b as u8,
                                seg_rel: best_rel as u16,
                                w,
                            });
                        }
                        if sl_cur > sl_len {
                            self.rollback(saved_t, saved_arcs, saved_entries);
                            return Err(());
                        }
                        self.arcs.push(CachedHotArcV3 {
                            y_pos,
                            entry_hi: self.entries.len() as u32,
                            y_deg: 0,
                        });
                        e_idx = next_e;
                    }
                }
            } else {
                self.rollback(saved_t, saved_arcs, saved_entries);
                return Ok(None);
            }
        }

        let arc_hi = self.arcs.len() as u32;
        let id = self.nodes.len();
        self.nodes.push(CachedHotNodeV3 {
            parent_pos: rec.parent_pos,
            deg: d as u16,
            t_off,
            arc_lo,
            arc_hi,
            entry_lo,
        });
        self.slot.insert(x_pos, id as u32);
        Ok(Some(id))
    }

    #[inline]
    fn rollback(&mut self, saved_t: usize, saved_arcs: usize, saved_entries: usize) {
        self.t_star.truncate(saved_t);
        self.arcs.truncate(saved_arcs);
        self.entries.truncate(saved_entries);
    }
}

/// Reusable scratch space for lazy shared-forward-climb `1 × N` Turn-Table CCH
/// queries.
pub struct SharedForwardQuery {
    slot_f: ScratchRankMap,
    slot_b: ScratchRankMap,
    nodes_f: Vec<SharedFwdNode>,
    nodes_b: Vec<SharedBwdNode>,
    dist_f: Vec<f32>,
    out_f: Vec<f32>,
    best_in_p: Vec<u16>,
    parent_f: Vec<FwdParent>,
    chains_f: [u32; 2],
    max_fwd_rank: u32,
    min_fwd_pos: u32,
    fwd_has_any: bool,
    dist_b: Vec<f32>,
    parent_b: Vec<BwdParent>,
    chains_b: [u32; 2],
    max_bwd_rank: u32,
    min_bwd_pos: u32,
    bwd_has_any: bool,
    in_b: Vec<f32>,
    best_out_q: Vec<u16>,
    turns: Vec<f32>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    cold_climb: ColdClimbBuf,
    cold_climb_v3: ColdClimbBufV3,
    hot_t_star: Vec<f32>,
    v3_hot_cache: V3HotDirCache,
    v3_batch_active: bool,
    unpack_cache: UnpackCache,
    des: Vec<u32>,
    prefetch: PrefetchScratch,
}

impl Default for SharedForwardQuery {
    fn default() -> Self {
        Self {
            slot_f: ScratchRankMap::default(),
            slot_b: ScratchRankMap::default(),
            nodes_f: Vec::new(),
            nodes_b: Vec::new(),
            dist_f: Vec::new(),
            out_f: Vec::new(),
            best_in_p: Vec::new(),
            parent_f: Vec::new(),
            chains_f: [NONE; 2],
            max_fwd_rank: 0,
            min_fwd_pos: NONE,
            fwd_has_any: false,
            dist_b: Vec::new(),
            parent_b: Vec::new(),
            chains_b: [NONE; 2],
            max_bwd_rank: 0,
            min_bwd_pos: NONE,
            bwd_has_any: false,
            in_b: Vec::new(),
            best_out_q: Vec::new(),
            turns: Vec::new(),
            fwd_chain: Vec::new(),
            bwd_chain: Vec::new(),
            cold_climb: ColdClimbBuf::default(),
            cold_climb_v3: ColdClimbBufV3::default(),
            hot_t_star: Vec::new(),
            v3_hot_cache: V3HotDirCache::default(),
            v3_batch_active: false,
            unpack_cache: UnpackCache::default(),
            des: Vec::new(),
            prefetch: PrefetchScratch::default(),
        }
    }
}

impl SharedForwardQuery {
    /// Runs `f` with a strictly per-batch `SWTTCH03` evaluated hot-node cache
    /// retained across repeated `one_to_many` / `many_to_one` calls on the same
    /// request (e.g. rectangular matrix rows), unconditionally clearing the cache
    /// when `f` returns or unwinds.
    pub fn with_v3_batch<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        struct ResetGuard<'a> {
            q: &'a mut SharedForwardQuery,
            prev: bool,
        }
        impl Drop for ResetGuard<'_> {
            fn drop(&mut self) {
                self.q.v3_batch_active = self.prev;
                if !self.prev {
                    self.q.v3_hot_cache.clear();
                }
            }
        }
        let prev = self.v3_batch_active;
        if !prev {
            self.v3_hot_cache.clear();
        }
        self.v3_batch_active = true;
        let guard = ResetGuard { q: self, prev };
        f(guard.q)
    }

    pub fn bytes(&self) -> usize {
        self.slot_f.bytes()
            + self.slot_b.bytes()
            + self.nodes_f.capacity() * std::mem::size_of::<SharedFwdNode>()
            + self.nodes_b.capacity() * std::mem::size_of::<SharedBwdNode>()
            + (self.dist_f.capacity()
                + self.out_f.capacity()
                + self.dist_b.capacity()
                + self.in_b.capacity()
                + self.turns.capacity()
                + self.hot_t_star.capacity())
                * 4
            + (self.best_in_p.capacity() + self.best_out_q.capacity()) * 2
            + self.parent_f.capacity() * std::mem::size_of::<FwdParent>()
            + self.parent_b.capacity() * std::mem::size_of::<BwdParent>()
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.cold_climb.bytes()
            + self.cold_climb_v3.bytes()
            + self.v3_hot_cache.bytes()
            + self.unpack_cache.bytes()
            + self.des.capacity() * 4
            + self.prefetch.bytes()
    }

    pub fn trim(&mut self) {
        self.unpack_cache.reset();
        self.v3_hot_cache.clear();
        self.v3_batch_active = false;
        if self.bytes() > MAX_BYTES_KEPT {
            *self = Self::default();
        }
    }

    fn reset_forward(&mut self) {
        if self.slot_f.bytes() + self.slot_b.bytes() > MAX_BYTES_KEPT {
            self.slot_f = ScratchRankMap::default();
            self.slot_b = ScratchRankMap::default();
        } else {
            self.slot_f.clear();
            self.slot_b.clear();
        }
        self.nodes_f.clear();
        self.nodes_b.clear();
        self.dist_f.clear();
        self.out_f.clear();
        self.best_in_p.clear();
        self.parent_f.clear();
        self.dist_b.clear();
        self.parent_b.clear();
        self.chains_f = [NONE; 2];
        self.max_fwd_rank = 0;
        self.min_fwd_pos = NONE;
        self.fwd_has_any = false;
        self.chains_b = [NONE; 2];
        self.max_bwd_rank = 0;
        self.min_bwd_pos = NONE;
        self.bwd_has_any = false;
    }

    fn reset_forward_only(&mut self) {
        if self.slot_f.bytes() > MAX_BYTES_KEPT {
            self.slot_f = ScratchRankMap::default();
        } else {
            self.slot_f.clear();
        }
        self.nodes_f.clear();
        self.dist_f.clear();
        self.out_f.clear();
        self.best_in_p.clear();
        self.parent_f.clear();
    }

    fn reset_backward(&mut self) {
        if self.slot_b.bytes() > MAX_BYTES_KEPT {
            self.slot_b = ScratchRankMap::default();
        } else {
            self.slot_b.clear();
        }
        self.nodes_b.clear();
        self.dist_b.clear();
        self.parent_b.clear();
    }

    #[inline]
    fn ensure_fwd_node(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_f.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_f.len();
        let off = self.dist_f.len() as u32;
        self.slot_f.insert(r, id as u32);
        self.nodes_f.push(SharedFwdNode {
            off,
            min_dist: INF,
            min_out: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist_f.resize(self.dist_f.len() + deg, INF);
        self.out_f.resize(self.out_f.len() + deg, INF);
        self.best_in_p.resize(self.best_in_p.len() + deg, 0);
        self.parent_f.resize(self.parent_f.len() + deg, FwdParent::EMPTY);
        if !self.fwd_has_any || r > self.max_fwd_rank {
            self.max_fwd_rank = r;
            self.fwd_has_any = true;
        }
        id
    }

    #[inline]
    fn ensure_bwd_node(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_b.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_b.len();
        let dist_off = self.dist_b.len() as u32;
        self.slot_b.insert(r, id as u32);
        self.nodes_b.push(SharedBwdNode {
            dist_off,
            min_dist: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist_b.resize(self.dist_b.len() + deg, INF);
        self.parent_b.resize(self.parent_b.len() + deg, BwdParent::EMPTY);
        if !self.bwd_has_any || r > self.max_bwd_rank {
            self.max_bwd_rank = r;
            self.bwd_has_any = true;
        }
        id
    }

    #[inline(always)]
    fn next_fwd_rank(&self) -> u32 {
        self.chains_f[0].min(self.chains_f[1])
    }

    #[inline(always)]
    fn next_bwd_rank(&self) -> u32 {
        self.chains_b[0].min(self.chains_b[1])
    }

    /// Expands the next rank along the shared forward elimination-tree climb.
    fn step_forward(
        &mut self,
        ctx: &SharedQueryCtx<'_, '_>,
        order: &[u32],
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(), SearchStopped> {
        let (tt, g, m) = (ctx.tt, ctx.g, ctx.m);
        let h = &*tt.topology;
        let x = self.next_fwd_rank();
        debug_assert_ne!(x, NONE);
        let next_p = h.parent[x as usize];
        let mut merged = false;
        for c in &mut self.chains_f {
            if *c == x {
                *c = if merged { NONE } else { next_p };
                merged = true;
            }
        }
        if self.chains_f[0] != NONE && self.chains_f[0] == self.chains_f[1] {
            self.chains_f[1] = NONE;
        }

        let f_id = self.slot_f.get(x);
        if f_id == NONE {
            return Ok(());
        }
        let f_id = f_id as usize;
        if self.nodes_f[f_id].min_dist >= max_cost {
            return Ok(());
        }
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;

        let v = order[x as usize];
        let arcs = g.out_arcs(v);
        let d = arcs.len();
        let f_lo = self.nodes_f[f_id].off as usize;
        let loops = tt.loops_at(x);

        for p in 0..d {
            let df = self.dist_f[f_lo + p];
            if df >= max_cost {
                continue;
            }
            m.turns_from(arcs[p] ^ 1, &mut self.turns);
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = df + t;
                    if c < max_cost && c < self.out_f[f_lo + q] {
                        self.out_f[f_lo + q] = c;
                        self.best_in_p[f_lo + q] = p as u16;
                    }
                }
            }
        }
        if !loops.is_empty() {
            for &le in loops {
                let df = self.dist_f[f_lo + le.p as usize];
                if df < max_cost {
                    let c = df + le.w;
                    let q = le.q as usize;
                    if c < max_cost && c < self.out_f[f_lo + q] {
                        self.out_f[f_lo + q] = c;
                        self.best_in_p[f_lo + q] = le.p;
                    }
                }
            }
        }
        let mut min_out = INF;
        for q in 0..d {
            let c = self.out_f[f_lo + q];
            if c < min_out {
                min_out = c;
            }
        }
        self.nodes_f[f_id].min_out = min_out;

        let v1 = ctx.v1;
        let up_lo = v1.up_node_first[x as usize] as usize;
        let up_hi = v1.up_node_first[x as usize + 1] as usize;
        if up_lo < up_hi && min_out < max_cost {
            DirArcTables::up(v1).scan_arcs_each(
                h,
                x,
                up_lo,
                |_| Some(None),
                |y_id_cache, y, _idx, a, b, w_arc| {
                    let of = self.out_f[f_lo + a];
                    if of >= max_cost {
                        return;
                    }
                    let cand = of + w_arc;
                    if cand >= max_cost {
                        return;
                    }
                    let y_id = match *y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_fwd_node(y, g.out_arcs(order[y as usize]).len());
                            *y_id_cache = Some(id);
                            id
                        }
                    };
                    let y_off = self.nodes_f[y_id].off as usize;
                    if cand < self.dist_f[y_off + b] {
                        self.dist_f[y_off + b] = cand;
                        self.parent_f[y_off + b] = FwdParent {
                            from_rank: x,
                            w: w_arc,
                            from_in_port: self.best_in_p[f_lo + a],
                            from_out_port: a as u16,
                            seg_idx: 0,
                        };
                        if cand < self.nodes_f[y_id].min_dist {
                            self.nodes_f[y_id].min_dist = cand;
                        }
                    }
                },
            );
        }
        Ok(())
    }

    /// Expands the next rank along the shared backward elimination-tree climb.
    fn step_backward(
        &mut self,
        ctx: &SharedQueryCtx<'_, '_>,
        order: &[u32],
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(), SearchStopped> {
        let (tt, g, m) = (ctx.tt, ctx.g, ctx.m);
        let h = &*tt.topology;
        let x = self.next_bwd_rank();
        debug_assert_ne!(x, NONE);
        let next_p = h.parent[x as usize];
        let mut merged = false;
        for c in &mut self.chains_b {
            if *c == x {
                *c = if merged { NONE } else { next_p };
                merged = true;
            }
        }
        if self.chains_b[0] != NONE && self.chains_b[0] == self.chains_b[1] {
            self.chains_b[1] = NONE;
        }

        let b_id = self.slot_b.get(x);
        if b_id == NONE {
            return Ok(());
        }
        let b_id = b_id as usize;
        if self.nodes_b[b_id].min_dist >= max_cost {
            return Ok(());
        }
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;

        let v1 = ctx.v1;
        let dn_lo = v1.down_node_first[x as usize] as usize;
        let dn_hi = v1.down_node_first[x as usize + 1] as usize;
        if dn_lo >= dn_hi {
            return Ok(());
        }

        let v = order[x as usize];
        let arcs = g.out_arcs(v);
        let d = arcs.len();
        let b_lo = self.nodes_b[b_id].dist_off as usize;
        let dn_tables = DirArcTables::down(v1);

        self.in_b.clear();
        self.in_b.resize(d, INF);
        self.best_out_q.clear();
        self.best_out_q.resize(d, 0);

        let use_mask = d <= 16;
        let p_mask = if use_mask { dn_tables.collect_port_mask::<false>(dn_lo, dn_hi) } else { 0 };
        for p in 0..d {
            if use_mask && (p_mask & (1u16 << p)) == 0 {
                continue;
            }
            m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < max_cost);
            let mut best_p = INF;
            let mut best_q = 0u16;
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = t + self.dist_b[b_lo + q];
                    if c < best_p {
                        best_p = c;
                        best_q = q as u16;
                    }
                }
            }
            self.in_b[p] = best_p;
            self.best_out_q[p] = best_q;
        }
        let loops = tt.loops_at(x);
        if !loops.is_empty() {
            for &le in loops {
                let db = self.dist_b[b_lo + le.q as usize];
                if db < max_cost {
                    let c = le.w + db;
                    let p = le.p as usize;
                    if c < self.in_b[p] {
                        self.in_b[p] = c;
                        self.best_out_q[p] = le.q;
                    }
                }
            }
        }

        if self.in_b.iter().any(|&c| c < max_cost) {
            dn_tables.scan_arcs_each(
                h,
                x,
                dn_lo,
                |_| Some(None),
                |y_id_cache, y, _idx, a, b, w_arc| {
                    let ib = self.in_b[b];
                    if ib >= max_cost {
                        return;
                    }
                    let cand = w_arc + ib;
                    if cand >= max_cost {
                        return;
                    }
                    let y_id = match *y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_bwd_node(y, g.out_arcs(order[y as usize]).len());
                            *y_id_cache = Some(id);
                            id
                        }
                    };
                    let y_off = self.nodes_b[y_id].dist_off as usize;
                    if cand < self.dist_b[y_off + a] {
                        self.dist_b[y_off + a] = cand;
                        self.parent_b[y_off + a] = BwdParent {
                            to_rank: x,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: self.best_out_q[b],
                            seg_idx: 0,
                        };
                        if cand < self.nodes_b[y_id].min_dist {
                            self.nodes_b[y_id].min_dist = cand;
                        }
                    }
                },
            );
        }
        Ok(())
    }

    /// Computes exact turn-aware `(cost, distance, duration)` from `src` to each
    /// snap in `dsts`, returning total settled hierarchy nodes across the shared
    /// forward climb and all per-target backward climbs.
    #[allow(clippy::too_many_arguments)]
    pub fn one_to_many(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dsts: &[Snap],
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        self.one_to_many_bounded(tt, g, m, src, dsts, INF, control, out)
    }

    /// `one_to_many`, pruning any path whose public cost is `>= max_cost`
    /// (reporting `MatrixCell::Unreachable` for pruned targets).
    #[allow(clippy::too_many_arguments)]
    pub fn one_to_many_bounded(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dsts: &[Snap],
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let res = match &tt.repr {
            TurnTableRepr::V1(v1) => {
                if tt.down.is_none() {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    return Ok(0);
                }
                let ctx = SharedQueryCtx { tt, v1, g, m };
                self.one_to_many_inner(&ctx, src, dsts, max_cost, control, out)
            }
            TurnTableRepr::V2(v2) => {
                let ctx = SharedQueryCtxV2 { tt, v2, g, m };
                self.one_to_many_v2_inner(&ctx, src, dsts, max_cost, control, out)
            }
            TurnTableRepr::V3(v3) => {
                let d = m.p.distance_influence;
                if m.is_car() || !v3.spec().contains(d) {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    Ok(0)
                } else {
                    let ctx = SharedQueryCtxV3 { tt, v3, g, m, d };
                    self.one_to_many_v3_inner(&ctx, src, dsts, max_cost, control, out)
                }
            }
        };
        self.unpack_cache.clear();
        res
    }

    /// Symmetric mirror of [`Self::one_to_many`]: computes exact turn-aware
    /// `(cost, distance, duration)` from each snap in `srcs` to `dst`, sharing
    /// the backward elimination-tree climb from `dst`.
    #[allow(clippy::too_many_arguments)]
    pub fn many_to_one(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        srcs: &[Snap],
        dst: &Snap,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        self.many_to_one_bounded(tt, g, m, srcs, dst, INF, control, out)
    }

    /// `many_to_one`, pruning any path whose public cost is `>= max_cost`
    /// (reporting `MatrixCell::Unreachable` for pruned sources).
    #[allow(clippy::too_many_arguments)]
    pub fn many_to_one_bounded(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        srcs: &[Snap],
        dst: &Snap,
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let res = match &tt.repr {
            TurnTableRepr::V1(v1) => {
                if tt.down.is_none() {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    return Ok(0);
                }
                let ctx = SharedQueryCtx { tt, v1, g, m };
                self.many_to_one_inner(&ctx, srcs, dst, max_cost, control, out)
            }
            TurnTableRepr::V2(v2) => {
                let ctx = SharedQueryCtxV2 { tt, v2, g, m };
                self.many_to_one_v2_inner(&ctx, srcs, dst, max_cost, control, out)
            }
            TurnTableRepr::V3(v3) => {
                let d = m.p.distance_influence;
                if m.is_car() || !v3.spec().contains(d) {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    Ok(0)
                } else {
                    let ctx = SharedQueryCtxV3 { tt, v3, g, m, d };
                    self.many_to_one_v3_inner(&ctx, srcs, dst, max_cost, control, out)
                }
            }
        };
        self.unpack_cache.clear();
        res
    }

    fn one_to_many_inner(
        &mut self,
        ctx: &SharedQueryCtx<'_, '_>,
        src: &Snap,
        dsts: &[Snap],
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, g, m) = (ctx.tt, ctx.g, ctx.m);
        assert_eq!(dsts.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if dsts.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let order = tt.order();
        let unpack_ctx = UnpackCtx::new(tt, g, m, order);
        self.reset_forward();
        self.unpack_cache.clear();
        let use_cache = dsts.len() >= 4;

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_fwd_node(r, arcs.len());
            let off = self.nodes_f[id].off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                self.parent_f[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.nodes_f[id].min_dist {
                    self.nodes_f[id].min_dist = cost;
                }
            }
            self.chains_f[idx] = r;
        }
        if self.chains_f[0] != NONE && self.chains_f[0] == self.chains_f[1] {
            self.chains_f[1] = NONE;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb(tt, g, m, order, &self.chains_f, &[], &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();

        for (dst, cell) in dsts.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, dst) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_backward();

            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let w_tf = public_weight(g, m, tf);
            let w_tb = public_weight(g, m, tb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_b = [NONE; 2];
            let mut active_b = 0usize;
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
                let r = h.rank[v as usize];
                let id = self.ensure_bwd_node(r, arcs.len());
                let off = self.nodes_b[id].dist_off as usize;
                if cost < self.dist_b[off + port] {
                    self.dist_b[off + port] = cost;
                    self.parent_b[off + port] = BwdParent {
                        to_rank: NONE,
                        w: 0.0,
                        to_in_port: idx as u16,
                        to_out_port: 0,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_b[id].min_dist {
                        self.nodes_b[id].min_dist = cost;
                    }
                    if !self.nodes_b[id].counted {
                        self.nodes_b[id].counted = true;
                        active_b += 1;
                    }
                }
                chains_b[idx] = r;
            }
            if chains_b[0] != NONE && chains_b[0] == chains_b[1] {
                chains_b[1] = NONE;
            }
            if active_b > 0 {
                let _ = prefetch_climb(tt, g, m, order, &[], &chains_b, &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;

            while active_b > 0 {
                let x = chains_b[0].min(chains_b[1]);
                if x == NONE {
                    break;
                }
                let next_p = h.parent[x as usize];
                let mut merged = false;
                for c in &mut chains_b {
                    if *c == x {
                        *c = if merged { NONE } else { next_p };
                        merged = true;
                    }
                }
                if chains_b[0] != NONE && chains_b[0] == chains_b[1] {
                    chains_b[1] = NONE;
                }

                // Lazily advance the shared forward climb up through rank `x`.
                while self.next_fwd_rank() <= x {
                    self.step_forward(ctx, order, max_cost, &mut work, &mut settled)?;
                }

                // Once the forward climb has ended and we are strictly past its
                // highest reached node, no higher rank can ever meet `src`.
                if self.next_fwd_rank() == NONE && (!self.fwd_has_any || x > self.max_fwd_rank) {
                    break;
                }

                let b_id = self.slot_b.get(x);
                if b_id == NONE {
                    continue;
                }
                let b_id = b_id as usize;
                let b_active = {
                    let slot = &mut self.nodes_b[b_id];
                    if slot.counted {
                        slot.counted = false;
                        active_b -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                };
                if !b_active {
                    continue;
                }
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;

                let v = order[x as usize];
                let arcs = g.out_arcs(v);
                let d = arcs.len();
                let b_lo = self.nodes_b[b_id].dist_off as usize;

                // Check meeting against the already-computed shared forward state at `x`.
                let f_id = self.slot_f.get(x);
                if f_id != NONE {
                    let f_slot = self.nodes_f[f_id as usize];
                    if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                        let f_lo = f_slot.off as usize;
                        let mut best_improved = false;
                        for q in 0..d {
                            let of = self.out_f[f_lo + q];
                            let db = self.dist_b[b_lo + q];
                            if of < best && db < best {
                                let total = of + db;
                                if total < best {
                                    best = total;
                                    meet = Some((x, self.best_in_p[f_lo + q], q as u16));
                                    same_edge_de = None;
                                    best_improved = true;
                                }
                            }
                        }
                        if best_improved {
                            for slot in &mut self.nodes_b {
                                if slot.counted && slot.min_dist >= best {
                                    slot.counted = false;
                                    active_b -= 1;
                                }
                            }
                        }
                    }
                }

                // Relax downward arcs `y -> x` only if higher ranks can still meet `src`.
                let higher_fwd_possible = self.next_fwd_rank() != NONE || x < self.max_fwd_rank;
                if higher_fwd_possible && self.nodes_b[b_id].min_dist < best {
                    let v1 = ctx.v1;
                    let dn_lo = v1.down_node_first[x as usize] as usize;
                    let dn_hi = v1.down_node_first[x as usize + 1] as usize;
                    if dn_lo < dn_hi {
                        let dn_tables = DirArcTables::down(v1);
                        self.in_b.clear();
                        self.in_b.resize(d, INF);
                        self.best_out_q.clear();
                        self.best_out_q.resize(d, 0);

                        let use_mask = d <= 16;
                        let p_mask = if use_mask { dn_tables.collect_port_mask::<false>(dn_lo, dn_hi) } else { 0 };
                        for p in 0..d {
                            if use_mask && (p_mask & (1u16 << p)) == 0 {
                                continue;
                            }
                            m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < best);
                            let mut best_p = INF;
                            let mut best_q = 0u16;
                            for (q, &t) in self.turns.iter().enumerate() {
                                if t.is_finite() {
                                    let c = t + self.dist_b[b_lo + q];
                                    if c < best_p {
                                        best_p = c;
                                        best_q = q as u16;
                                    }
                                }
                            }
                            self.in_b[p] = best_p;
                            self.best_out_q[p] = best_q;
                        }
                        let loops = tt.loops_at(x);
                        if !loops.is_empty() {
                            for &le in loops {
                                let db = self.dist_b[b_lo + le.q as usize];
                                if db < best {
                                    let c = le.w + db;
                                    let p = le.p as usize;
                                    if c < self.in_b[p] {
                                        self.in_b[p] = c;
                                        self.best_out_q[p] = le.q;
                                    }
                                }
                            }
                        }

                        if self.in_b.iter().any(|&c| c < best) {
                            let fwd_done = self.next_fwd_rank() == NONE;
                            let max_r = self.max_fwd_rank;
                            dn_tables.scan_arcs_each(
                                h,
                                x,
                                dn_lo,
                                |y| if fwd_done && y > max_r { None } else { Some(None) },
                                |y_id_cache, y, _idx, a, b, w_arc| {
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        return;
                                    }
                                    let cand = w_arc + ib;
                                    if cand >= best {
                                        return;
                                    }
                                    let y_id = match *y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let id = self.ensure_bwd_node(y, g.out_arcs(order[y as usize]).len());
                                            *y_id_cache = Some(id);
                                            id
                                        }
                                    };
                                    let y_off = self.nodes_b[y_id].dist_off as usize;
                                    if cand < self.dist_b[y_off + a] {
                                        self.dist_b[y_off + a] = cand;
                                        self.parent_b[y_off + a] = BwdParent {
                                            to_rank: x,
                                            w: w_arc,
                                            to_in_port: b as u16,
                                            to_out_port: self.best_out_q[b],
                                            seg_idx: 0,
                                        };
                                        let slot = &mut self.nodes_b[y_id];
                                        if cand < slot.min_dist {
                                            slot.min_dist = cand;
                                        }
                                        if !slot.counted {
                                            slot.counted = true;
                                            active_b += 1;
                                        }
                                    }
                                },
                            );
                        }
                    }
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_rank, meet_in, meet_out)) = meet else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, dst.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_rank, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |r| {
                let id = self.slot_f.get(r) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_r = meet_rank;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_r) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
                if p.to_rank == NONE {
                    break if p.to_in_port == 0 { tf } else { tb };
                }
                self.bwd_chain.push(ShortcutStep {
                    u: cur_r,
                    v: p.to_rank,
                    out_port: cur_out,
                    in_port: p.to_in_port,
                    w: p.w,
                    turn_in_u: 0,
                    turn_out_v: p.to_out_port,
                    seg_idx: 0,
                });
                cur_r = p.to_rank;
                cur_out = p.to_out_port;
            };

            *cell = unpack_and_verify(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        drop(work);
        Ok(settled)
    }

    fn many_to_one_inner(
        &mut self,
        ctx: &SharedQueryCtx<'_, '_>,
        srcs: &[Snap],
        dst: &Snap,
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, g, m) = (ctx.tt, ctx.g, ctx.m);
        assert_eq!(srcs.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if srcs.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, dst) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let order = tt.order();
        let unpack_ctx = UnpackCtx::new(tt, g, m, order);
        self.reset_forward();
        self.unpack_cache.clear();
        let use_cache = srcs.len() >= 4;

        let et = dst.edge;
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_tf = public_weight(g, m, tf);
        let w_tb = public_weight(g, m, tb);

        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_bwd_node(r, arcs.len());
            let off = self.nodes_b[id].dist_off as usize;
            if cost < self.dist_b[off + port] {
                self.dist_b[off + port] = cost;
                self.parent_b[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.nodes_b[id].min_dist {
                    self.nodes_b[id].min_dist = cost;
                }
            }
            self.chains_b[idx] = r;
        }
        if self.chains_b[0] != NONE && self.chains_b[0] == self.chains_b[1] {
            self.chains_b[1] = NONE;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb(tt, g, m, order, &[], &self.chains_b, &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();
        let up_tables = DirArcTables::up(ctx.v1);

        for (src, cell) in srcs.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, src) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_forward_only();

            let es = src.edge;
            let (sf, sb) = (es * 2, es * 2 + 1);
            let w_sf = public_weight(g, m, sf);
            let w_sb = public_weight(g, m, sb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_f = [NONE; 2];
            let mut active_f = 0usize;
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
                let r = h.rank[v as usize];
                let id = self.ensure_fwd_node(r, arcs.len());
                let off = self.nodes_f[id].off as usize;
                if cost < self.dist_f[off + port] {
                    self.dist_f[off + port] = cost;
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_f[id].min_dist {
                        self.nodes_f[id].min_dist = cost;
                    }
                    if !self.nodes_f[id].counted {
                        self.nodes_f[id].counted = true;
                        active_f += 1;
                    }
                }
                chains_f[idx] = r;
            }
            if chains_f[0] != NONE && chains_f[0] == chains_f[1] {
                chains_f[1] = NONE;
            }
            if active_f > 0 {
                let _ = prefetch_climb(tt, g, m, order, &chains_f, &[], &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;

            while active_f > 0 {
                let x = chains_f[0].min(chains_f[1]);
                if x == NONE {
                    break;
                }
                let next_p = h.parent[x as usize];
                let mut merged = false;
                for c in &mut chains_f {
                    if *c == x {
                        *c = if merged { NONE } else { next_p };
                        merged = true;
                    }
                }
                if chains_f[0] != NONE && chains_f[0] == chains_f[1] {
                    chains_f[1] = NONE;
                }

                // Lazily advance the shared backward climb up through rank `x`.
                while self.next_bwd_rank() <= x {
                    self.step_backward(ctx, order, max_cost, &mut work, &mut settled)?;
                }

                if self.next_bwd_rank() == NONE && (!self.bwd_has_any || x > self.max_bwd_rank) {
                    break;
                }

                let f_id = self.slot_f.get(x);
                if f_id == NONE {
                    continue;
                }
                let f_id = f_id as usize;
                let f_active = {
                    let slot = &mut self.nodes_f[f_id];
                    if slot.counted {
                        slot.counted = false;
                        active_f -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                };
                if !f_active {
                    continue;
                }
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;

                let v1 = ctx.v1;
                let b_id = self.slot_b.get(x);
                let up_lo = v1.up_node_first[x as usize] as usize;
                let up_hi = v1.up_node_first[x as usize + 1] as usize;
                let higher_bwd_possible = self.next_bwd_rank() != NONE || x < self.max_bwd_rank;
                let can_push_up = higher_bwd_possible && up_lo < up_hi && self.nodes_f[f_id].min_dist < best;
                if b_id == NONE && !can_push_up {
                    continue;
                }

                let v = order[x as usize];
                let arcs = g.out_arcs(v);
                let d = arcs.len();
                let f_lo = self.nodes_f[f_id].off as usize;

                self.out_f.clear();
                self.out_f.resize(d, INF);
                self.best_in_p.clear();
                self.best_in_p.resize(d, 0);

                for p in 0..d {
                    let df = self.dist_f[f_lo + p];
                    if df >= best {
                        continue;
                    }
                    m.turns_from(arcs[p] ^ 1, &mut self.turns);
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < best && c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = p as u16;
                            }
                        }
                    }
                }
                let loops = tt.loops_at(x);
                if !loops.is_empty() {
                    for &le in loops {
                        let df = self.dist_f[f_lo + le.p as usize];
                        if df < best {
                            let c = df + le.w;
                            let q = le.q as usize;
                            if c < best && c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = le.p;
                            }
                        }
                    }
                }

                if b_id != NONE {
                    let b_slot = self.nodes_b[b_id as usize];
                    if b_slot.min_dist < best {
                        let b_lo = b_slot.dist_off as usize;
                        let mut best_improved = false;
                        for q in 0..d {
                            let of = self.out_f[q];
                            let db = self.dist_b[b_lo + q];
                            if of < best && db < best {
                                let total = of + db;
                                if total < best {
                                    best = total;
                                    meet = Some((x, self.best_in_p[q], q as u16));
                                    same_edge_de = None;
                                    best_improved = true;
                                }
                            }
                        }
                        if best_improved {
                            for slot in &mut self.nodes_f {
                                if slot.counted && slot.min_dist >= best {
                                    slot.counted = false;
                                    active_f -= 1;
                                }
                            }
                        }
                    }
                }

                if can_push_up && self.out_f.iter().any(|&c| c < best) {
                    let bwd_done = self.next_bwd_rank() == NONE;
                    let max_r = self.max_bwd_rank;
                    up_tables.scan_arcs_each(
                        h,
                        x,
                        up_lo,
                        |y| if bwd_done && y > max_r { None } else { Some(None) },
                        |y_id_cache, y, _idx, a, b, w_arc| {
                            let of = self.out_f[a];
                            if of >= best {
                                return;
                            }
                            let cand = of + w_arc;
                            if cand >= best {
                                return;
                            }
                            let y_id = match *y_id_cache {
                                Some(id) => id,
                                None => {
                                    let id = self.ensure_fwd_node(y, g.out_arcs(order[y as usize]).len());
                                    *y_id_cache = Some(id);
                                    id
                                }
                            };
                            let y_off = self.nodes_f[y_id].off as usize;
                            if cand < self.dist_f[y_off + b] {
                                self.dist_f[y_off + b] = cand;
                                self.parent_f[y_off + b] = FwdParent {
                                    from_rank: x,
                                    w: w_arc,
                                    from_in_port: self.best_in_p[a],
                                    from_out_port: a as u16,
                                    seg_idx: 0,
                                };
                                let slot = &mut self.nodes_f[y_id];
                                if cand < slot.min_dist {
                                    slot.min_dist = cand;
                                }
                                if !slot.counted {
                                    slot.counted = true;
                                    active_f += 1;
                                }
                            }
                        },
                    );
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_rank, meet_in, meet_out)) = meet else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, dst.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_rank, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |r| {
                let id = self.slot_f.get(r) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_r = meet_rank;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_r) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
                if p.to_rank == NONE {
                    break if p.to_in_port == 0 { tf } else { tb };
                }
                self.bwd_chain.push(ShortcutStep {
                    u: cur_r,
                    v: p.to_rank,
                    out_port: cur_out,
                    in_port: p.to_in_port,
                    w: p.w,
                    turn_in_u: 0,
                    turn_out_v: p.to_out_port,
                    seg_idx: 0,
                });
                cur_r = p.to_rank;
                cur_out = p.to_out_port;
            };

            *cell = unpack_and_verify(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        drop(work);
        Ok(settled)
    }

    // ========================================================================
    // SWTTCH02 Lazy Shared-Climb Matrix (`pos` descending, `pos1 = pos + 1`)
    // ========================================================================

    #[inline]
    fn ensure_fwd_node_v2(&mut self, pos: u32, deg: usize) -> usize {
        let existing = self.slot_f.get(pos);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_f.len();
        let off = self.dist_f.len() as u32;
        self.slot_f.insert(pos, id as u32);
        self.nodes_f.push(SharedFwdNode {
            off,
            min_dist: INF,
            min_out: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist_f.resize(self.dist_f.len() + deg, INF);
        self.out_f.resize(self.out_f.len() + deg, INF);
        self.best_in_p.resize(self.best_in_p.len() + deg, 0);
        self.parent_f.resize(self.parent_f.len() + deg, FwdParent::EMPTY);
        if !self.fwd_has_any || pos < self.min_fwd_pos {
            self.min_fwd_pos = pos;
            self.fwd_has_any = true;
        }
        id
    }

    #[inline]
    fn ensure_bwd_node_v2(&mut self, pos: u32, deg: usize) -> usize {
        let existing = self.slot_b.get(pos);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_b.len();
        let dist_off = self.dist_b.len() as u32;
        self.slot_b.insert(pos, id as u32);
        self.nodes_b.push(SharedBwdNode {
            dist_off,
            min_dist: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist_b.resize(self.dist_b.len() + deg, INF);
        self.parent_b.resize(self.parent_b.len() + deg, BwdParent::EMPTY);
        if !self.bwd_has_any || pos < self.min_bwd_pos {
            self.min_bwd_pos = pos;
            self.bwd_has_any = true;
        }
        id
    }

    #[inline(always)]
    fn ensure_fwd_node_v3(&mut self, pos: u32, v3: &V3Data) -> Option<usize> {
        let existing = self.slot_f.get(pos);
        if existing != NONE {
            return Some(existing as usize);
        }
        self.ensure_fwd_node_v3_cold(pos, v3)
    }

    #[cold]
    #[inline(never)]
    fn ensure_fwd_node_v3_cold(&mut self, pos: u32, v3: &V3Data) -> Option<usize> {
        let deg = v3.record_deg(pos)?;
        Some(self.ensure_fwd_node_v2(pos, deg))
    }

    #[inline(always)]
    fn ensure_fwd_node_v3_cached_deg(&mut self, pos: u32, y_deg: &mut u16, v3: &V3Data) -> Option<usize> {
        let existing = self.slot_f.get(pos);
        if existing != NONE {
            return Some(existing as usize);
        }
        let deg = if *y_deg != 0 {
            usize::from(*y_deg)
        } else {
            let d = v3.record_deg(pos)?;
            if d > 0 && d <= u16::MAX as usize {
                *y_deg = d as u16;
            }
            d
        };
        Some(self.ensure_fwd_node_v2(pos, deg))
    }

    #[inline(always)]
    fn ensure_bwd_node_v3(&mut self, pos: u32, v3: &V3Data) -> Option<usize> {
        let existing = self.slot_b.get(pos);
        if existing != NONE {
            return Some(existing as usize);
        }
        self.ensure_bwd_node_v3_cold(pos, v3)
    }

    #[cold]
    #[inline(never)]
    fn ensure_bwd_node_v3_cold(&mut self, pos: u32, v3: &V3Data) -> Option<usize> {
        let deg = v3.record_deg(pos)?;
        Some(self.ensure_bwd_node_v2(pos, deg))
    }

    #[inline(always)]
    fn ensure_bwd_node_v3_cached_deg(&mut self, pos: u32, y_deg: &mut u16, v3: &V3Data) -> Option<usize> {
        let existing = self.slot_b.get(pos);
        if existing != NONE {
            return Some(existing as usize);
        }
        let deg = if *y_deg != 0 {
            usize::from(*y_deg)
        } else {
            let d = v3.record_deg(pos)?;
            if d > 0 && d <= u16::MAX as usize {
                *y_deg = d as u16;
            }
            d
        };
        Some(self.ensure_bwd_node_v2(pos, deg))
    }

    #[inline(always)]
    fn next_fwd_pos1(&self) -> u32 {
        self.chains_f[0].max(self.chains_f[1])
    }

    #[inline(always)]
    fn next_bwd_pos1(&self) -> u32 {
        self.chains_b[0].max(self.chains_b[1])
    }

    #[inline]
    fn advance_pair_pos1(chains: &mut [u32; 2], x1: u32, parent_pos: u32) {
        let next_p1 = if parent_pos == NONE { 0 } else { parent_pos + 1 };
        let mut merged = false;
        for c in chains.iter_mut() {
            if *c == x1 {
                *c = if merged { 0 } else { next_p1 };
                merged = true;
            }
        }
        if chains[0] != 0 && chains[0] == chains[1] {
            chains[1] = 0;
        }
    }

    /// Expands the next `pos` (descending) along the shared forward `SWTTCH02` climb.
    /// Returns `Ok(true)` normally, `Ok(false)` if a corrupt record is encountered.
    fn step_forward_v2(
        &mut self,
        ctx: &SharedQueryCtxV2<'_, '_>,
        cold_buf: &mut ColdClimbBuf,
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        let (v2, g, m) = (ctx.v2, ctx.g, ctx.m);
        let x1 = self.next_fwd_pos1();
        debug_assert_ne!(x1, 0);
        let x_pos = x1 - 1;

        let f_id = self.slot_f.get(x_pos);
        if f_id == NONE || self.nodes_f[f_id as usize].min_dist >= max_cost {
            let Some(par) = v2.record_parent_pos(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, par);
            return Ok(true);
        }
        let f_id = f_id as usize;
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;
        let f_lo = self.nodes_f[f_id].off as usize;
        let f_deg = self.nodes_f[f_id].deg as usize;

        if v2.is_hot(x_pos) {
            let Some(rec) = v2.hot_climb(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, rec.parent_pos);
            let d = rec.deg;
            if d != f_deg {
                return Ok(false);
            }
            let t_star = rec.t_star;
            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if df >= max_cost {
                    continue;
                }
                let row = &t_star[p * d..(p + 1) * d];
                for (q, &t) in row.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < max_cost && c < self.out_f[f_lo + q] {
                            self.out_f[f_lo + q] = c;
                            self.best_in_p[f_lo + q] = p as u16;
                        }
                    }
                }
            }
            let mut min_out = INF;
            for q in 0..d {
                let c = self.out_f[f_lo + q];
                if c < min_out {
                    min_out = c;
                }
            }
            self.nodes_f[f_id].min_out = min_out;
            if rec.tot_up > 0 && min_out < max_cost {
                let ok = rec.scan_arcs::<true, (u32, Option<usize>), ()>(
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                        if a >= d {
                            return Err(());
                        }
                        let of = self.out_f[f_lo + a];
                        if of >= max_cost {
                            return Ok(());
                        }
                        let cand = of + w_arc;
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if b >= self.nodes_f[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_f[y_id].off as usize;
                        if cand < self.dist_f[y_off + b] {
                            self.dist_f[y_off + b] = cand;
                            self.parent_f[y_off + b] = FwdParent {
                                from_rank: x_pos,
                                w: w_arc,
                                from_in_port: self.best_in_p[f_lo + a],
                                from_out_port: a as u16,
                                seg_idx: 0,
                            };
                            if cand < self.nodes_f[y_id].min_dist {
                                self.nodes_f[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        } else {
            let Some(cold_rec) = v2.cold_climb(x_pos, cold_buf) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, cold_rec.parent_pos);
            if (cold_rec.node_id as usize) >= g.n_nodes() {
                return Ok(false);
            }
            let arcs = g.out_arcs(cold_rec.node_id);
            let d = arcs.len();
            if d != cold_rec.deg || d != f_deg {
                return Ok(false);
            }
            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if df >= max_cost {
                    continue;
                }
                m.turns_from(arcs[p] ^ 1, &mut self.turns);
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < max_cost && c < self.out_f[f_lo + q] {
                            self.out_f[f_lo + q] = c;
                            self.best_in_p[f_lo + q] = p as u16;
                        }
                    }
                }
            }
            for &le in cold_rec.loops {
                let p = le.p as usize;
                let q = le.q as usize;
                if p >= d || q >= d {
                    return Ok(false);
                }
                let df = self.dist_f[f_lo + p];
                if df < max_cost {
                    let c = df + le.w;
                    if c < max_cost && c < self.out_f[f_lo + q] {
                        self.out_f[f_lo + q] = c;
                        self.best_in_p[f_lo + q] = le.p;
                    }
                }
            }
            let mut min_out = INF;
            for q in 0..d {
                let c = self.out_f[f_lo + q];
                if c < min_out {
                    min_out = c;
                }
            }
            self.nodes_f[f_id].min_out = min_out;
            if cold_rec.tot_up > 0 && min_out < max_cost {
                let ok = cold_rec.scan_arcs::<true, (u32, Option<usize>), ()>(
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                        if a >= d {
                            return Err(());
                        }
                        let of = self.out_f[f_lo + a];
                        if of >= max_cost {
                            return Ok(());
                        }
                        let cand = of + w_arc;
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if b >= self.nodes_f[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_f[y_id].off as usize;
                        if cand < self.dist_f[y_off + b] {
                            self.dist_f[y_off + b] = cand;
                            self.parent_f[y_off + b] = FwdParent {
                                from_rank: x_pos,
                                w: w_arc,
                                from_in_port: self.best_in_p[f_lo + a],
                                from_out_port: a as u16,
                                seg_idx: 0,
                            };
                            if cand < self.nodes_f[y_id].min_dist {
                                self.nodes_f[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Expands the next `pos` (descending) along the shared backward `SWTTCH02` climb.
    fn step_backward_v2(
        &mut self,
        ctx: &SharedQueryCtxV2<'_, '_>,
        cold_buf: &mut ColdClimbBuf,
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        let (v2, g, m) = (ctx.v2, ctx.g, ctx.m);
        let x1 = self.next_bwd_pos1();
        debug_assert_ne!(x1, 0);
        let x_pos = x1 - 1;

        let b_id = self.slot_b.get(x_pos);
        if b_id == NONE || self.nodes_b[b_id as usize].min_dist >= max_cost {
            let Some(par) = v2.record_parent_pos(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, par);
            return Ok(true);
        }
        let b_id = b_id as usize;
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;
        let b_lo = self.nodes_b[b_id].dist_off as usize;
        let b_deg = self.nodes_b[b_id].deg as usize;

        if v2.is_hot(x_pos) {
            let Some(rec) = v2.hot_climb(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, rec.parent_pos);
            let d = rec.deg;
            if d != b_deg {
                return Ok(false);
            }
            if rec.tot_dn == 0 {
                return Ok(true);
            }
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
                        let db = self.dist_b[b_lo + q];
                        if db < max_cost {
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
            if self.in_b.iter().any(|&c| c < max_cost) {
                let ok = rec.scan_arcs::<false, (u32, Option<usize>), ()>(
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                        if b >= d {
                            return Err(());
                        }
                        let ib = self.in_b[b];
                        if ib >= max_cost {
                            return Ok(());
                        }
                        let cand = w_arc + ib;
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if a >= self.nodes_b[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_b[y_id].dist_off as usize;
                        if cand < self.dist_b[y_off + a] {
                            self.dist_b[y_off + a] = cand;
                            self.parent_b[y_off + a] = BwdParent {
                                to_rank: x_pos,
                                w: w_arc,
                                to_in_port: b as u16,
                                to_out_port: self.best_out_q[b],
                                seg_idx: 0,
                            };
                            if cand < self.nodes_b[y_id].min_dist {
                                self.nodes_b[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        } else {
            let Some(cold_rec) = v2.cold_climb(x_pos, cold_buf) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, cold_rec.parent_pos);
            if (cold_rec.node_id as usize) >= g.n_nodes() {
                return Ok(false);
            }
            let arcs = g.out_arcs(cold_rec.node_id);
            let d = arcs.len();
            if d != cold_rec.deg || d != b_deg {
                return Ok(false);
            }
            if cold_rec.tot_dn == 0 {
                return Ok(true);
            }
            self.in_b.clear();
            self.in_b.resize(d, INF);
            self.best_out_q.clear();
            self.best_out_q.resize(d, 0);

            let use_mask = d <= 16;
            let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
            let p_mask = if use_mask { cold_rec.collect_port_mask::<false>(full_mask) } else { 0 };
            for p in 0..d {
                if use_mask && (p_mask & (1u16 << p)) == 0 {
                    continue;
                }
                m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < max_cost);
                let mut best_p = INF;
                let mut best_q = 0u16;
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = t + self.dist_b[b_lo + q];
                        if c < best_p {
                            best_p = c;
                            best_q = q as u16;
                        }
                    }
                }
                self.in_b[p] = best_p;
                self.best_out_q[p] = best_q;
            }
            for &le in cold_rec.loops {
                let p = le.p as usize;
                let q = le.q as usize;
                if p >= d || q >= d {
                    return Ok(false);
                }
                let db = self.dist_b[b_lo + q];
                if db < max_cost {
                    let c = le.w + db;
                    if c < self.in_b[p] {
                        self.in_b[p] = c;
                        self.best_out_q[p] = le.q;
                    }
                }
            }
            if self.in_b.iter().any(|&c| c < max_cost) {
                let ok = cold_rec.scan_arcs::<false, (u32, Option<usize>), ()>(
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                        if b >= d {
                            return Err(());
                        }
                        let ib = self.in_b[b];
                        if ib >= max_cost {
                            return Ok(());
                        }
                        let cand = w_arc + ib;
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if a >= self.nodes_b[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_b[y_id].dist_off as usize;
                        if cand < self.dist_b[y_off + a] {
                            self.dist_b[y_off + a] = cand;
                            self.parent_b[y_off + a] = BwdParent {
                                to_rank: x_pos,
                                w: w_arc,
                                to_in_port: b as u16,
                                to_out_port: self.best_out_q[b],
                                seg_idx: 0,
                            };
                            if cand < self.nodes_b[y_id].min_dist {
                                self.nodes_b[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn one_to_many_v2_inner(
        &mut self,
        ctx: &SharedQueryCtxV2<'_, '_>,
        src: &Snap,
        dsts: &[Snap],
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, v2, g, m) = (ctx.tt, ctx.v2, ctx.g, ctx.m);
        assert_eq!(dsts.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if dsts.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let unpack_ctx = UnpackCtxV2::new(v2, g, m);
        self.reset_forward();
        self.chains_f = [0; 2];
        self.unpack_cache.clear();
        let use_cache = dsts.len() >= 4;

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut fwd_seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let pos = v2.rank_to_pos(h.rank[v as usize]);
            let id = self.ensure_fwd_node_v2(pos, arcs.len());
            let off = self.nodes_f[id].off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                self.parent_f[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.nodes_f[id].min_dist {
                    self.nodes_f[id].min_dist = cost;
                }
            }
            fwd_seed_pos[idx] = pos;
            self.chains_f[idx] = pos + 1;
        }
        if self.chains_f[0] != 0 && self.chains_f[0] == self.chains_f[1] {
            self.chains_f[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v2(tt, v2, g, m, &fwd_seed_pos, &[], &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb);

        for (dst, cell) in dsts.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, dst) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_backward();

            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let w_tf = public_weight(g, m, tf);
            let w_tb = public_weight(g, m, tb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_b1 = [0u32; 2];
            let mut bwd_seed_pos = [NONE; 2];
            let mut active_b = 0usize;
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
                let id = self.ensure_bwd_node_v2(pos, arcs.len());
                let off = self.nodes_b[id].dist_off as usize;
                if cost < self.dist_b[off + port] {
                    self.dist_b[off + port] = cost;
                    self.parent_b[off + port] = BwdParent {
                        to_rank: NONE,
                        w: 0.0,
                        to_in_port: idx as u16,
                        to_out_port: 0,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_b[id].min_dist {
                        self.nodes_b[id].min_dist = cost;
                    }
                    if !self.nodes_b[id].counted {
                        self.nodes_b[id].counted = true;
                        active_b += 1;
                    }
                }
                bwd_seed_pos[idx] = pos;
                chains_b1[idx] = pos + 1;
            }
            if chains_b1[0] != 0 && chains_b1[0] == chains_b1[1] {
                chains_b1[1] = 0;
            }
            if active_b > 0 {
                let _ = prefetch_climb_v2(tt, v2, g, m, &[], &bwd_seed_pos, &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;
            let mut corrupt = false;

            while active_b > 0 {
                let x1 = chains_b1[0].max(chains_b1[1]);
                if x1 == 0 {
                    break;
                }
                let x_pos = x1 - 1;

                // Lazily advance the shared forward climb up through `x_pos` (`pos1 >= x1`).
                while self.next_fwd_pos1() >= x1 {
                    match self.step_forward_v2(ctx, &mut cold_buf, max_cost, &mut work, &mut settled) {
                        Ok(true) => {}
                        Ok(false) => {
                            corrupt = true;
                            break;
                        }
                        Err(stopped) => {
                            self.cold_climb = cold_buf;
                            return Err(stopped);
                        }
                    }
                }
                if corrupt {
                    break;
                }
                if self.next_fwd_pos1() == 0 && (!self.fwd_has_any || x_pos < self.min_fwd_pos) {
                    break;
                }

                let b_id = self.slot_b.get(x_pos);
                let b_active = if b_id != NONE {
                    let slot = &mut self.nodes_b[b_id as usize];
                    if slot.counted {
                        slot.counted = false;
                        active_b -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !b_active {
                    let Some(par) = v2.record_parent_pos(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, par);
                    continue;
                }
                let b_id = b_id as usize;
                if let Some(reason) = work.settle(settled) {
                    self.cold_climb = cold_buf;
                    return Err(reason);
                }
                settled += 1;
                let b_lo = self.nodes_b[b_id].dist_off as usize;
                let b_deg = self.nodes_b[b_id].deg as usize;
                let higher_fwd_possible = self.next_fwd_pos1() != 0 || x_pos > self.min_fwd_pos;
                let fwd_done = self.next_fwd_pos1() == 0;
                let min_f_pos = self.min_fwd_pos;

                if v2.is_hot(x_pos) {
                    let Some(rec) = v2.hot_climb(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, rec.parent_pos);
                    let d = rec.deg;
                    if d != b_deg {
                        corrupt = true;
                        break;
                    }

                    // Check meeting against shared forward state at `x_pos`.
                    let f_id = self.slot_f.get(x_pos);
                    if f_id != NONE {
                        let f_slot = self.nodes_f[f_id as usize];
                        if f_slot.deg as usize != d {
                            corrupt = true;
                            break;
                        }
                        if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                            let f_lo = f_slot.off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[f_lo + q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[f_lo + q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_b {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_b -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if higher_fwd_possible && rec.tot_dn > 0 && self.nodes_b[b_id].min_dist < best {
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
                                    let db = self.dist_b[b_lo + q];
                                    if db < best {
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
                        if self.in_b.iter().any(|&c| c < best) {
                            let ok = rec.scan_arcs::<false, (u32, Option<usize>), ()>(
                                |y_pos| if fwd_done && y_pos < min_f_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                                    if b >= d {
                                        return Err(());
                                    }
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        return Ok(());
                                    }
                                    let cand = w_arc + ib;
                                    if cand >= best {
                                        return Ok(());
                                    }
                                    let y_id = match *y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                            let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                            *y_id_cache = Some(id);
                                            id
                                        }
                                    };
                                    if a >= self.nodes_b[y_id].deg as usize {
                                        return Err(());
                                    }
                                    let y_off = self.nodes_b[y_id].dist_off as usize;
                                    if cand < self.dist_b[y_off + a] {
                                        self.dist_b[y_off + a] = cand;
                                        self.parent_b[y_off + a] = BwdParent {
                                            to_rank: x_pos,
                                            w: w_arc,
                                            to_in_port: b as u16,
                                            to_out_port: self.best_out_q[b],
                                            seg_idx: 0,
                                        };
                                        let slot = &mut self.nodes_b[y_id];
                                        if cand < slot.min_dist {
                                            slot.min_dist = cand;
                                        }
                                        if !slot.counted {
                                            slot.counted = true;
                                            active_b += 1;
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                } else {
                    let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, cold_rec.parent_pos);
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        corrupt = true;
                        break;
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    let d = arcs.len();
                    if d != cold_rec.deg || d != b_deg {
                        corrupt = true;
                        break;
                    }

                    let f_id = self.slot_f.get(x_pos);
                    if f_id != NONE {
                        let f_slot = self.nodes_f[f_id as usize];
                        if f_slot.deg as usize != d {
                            corrupt = true;
                            break;
                        }
                        if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                            let f_lo = f_slot.off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[f_lo + q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[f_lo + q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_b {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_b -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if higher_fwd_possible && cold_rec.tot_dn > 0 && self.nodes_b[b_id].min_dist < best {
                        self.in_b.clear();
                        self.in_b.resize(d, INF);
                        self.best_out_q.clear();
                        self.best_out_q.resize(d, 0);
                        let use_mask = d <= 16;
                        let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                        let p_mask = if use_mask { cold_rec.collect_port_mask::<false>(full_mask) } else { 0 };
                        for p in 0..d {
                            if use_mask && (p_mask & (1u16 << p)) == 0 {
                                continue;
                            }
                            m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < best);
                            let mut best_p = INF;
                            let mut best_q = 0u16;
                            for (q, &t) in self.turns.iter().enumerate() {
                                if t.is_finite() {
                                    let c = t + self.dist_b[b_lo + q];
                                    if c < best_p {
                                        best_p = c;
                                        best_q = q as u16;
                                    }
                                }
                            }
                            self.in_b[p] = best_p;
                            self.best_out_q[p] = best_q;
                        }
                        for &le in cold_rec.loops {
                            let p = le.p as usize;
                            let q = le.q as usize;
                            if p >= d || q >= d {
                                corrupt = true;
                                break;
                            }
                            let db = self.dist_b[b_lo + q];
                            if db < best {
                                let c = le.w + db;
                                if c < self.in_b[p] {
                                    self.in_b[p] = c;
                                    self.best_out_q[p] = le.q;
                                }
                            }
                        }
                        if corrupt {
                            break;
                        }
                        if self.in_b.iter().any(|&c| c < best) {
                            let ok = cold_rec.scan_arcs::<false, (u32, Option<usize>), ()>(
                                |y_pos| if fwd_done && y_pos < min_f_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                                    if b >= d {
                                        return Err(());
                                    }
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        return Ok(());
                                    }
                                    let cand = w_arc + ib;
                                    if cand >= best {
                                        return Ok(());
                                    }
                                    let y_id = match *y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                            let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                            *y_id_cache = Some(id);
                                            id
                                        }
                                    };
                                    if a >= self.nodes_b[y_id].deg as usize {
                                        return Err(());
                                    }
                                    let y_off = self.nodes_b[y_id].dist_off as usize;
                                    if cand < self.dist_b[y_off + a] {
                                        self.dist_b[y_off + a] = cand;
                                        self.parent_b[y_off + a] = BwdParent {
                                            to_rank: x_pos,
                                            w: w_arc,
                                            to_in_port: b as u16,
                                            to_out_port: self.best_out_q[b],
                                            seg_idx: 0,
                                        };
                                        let slot = &mut self.nodes_b[y_id];
                                        if cand < slot.min_dist {
                                            slot.min_dist = cand;
                                        }
                                        if !slot.counted {
                                            slot.counted = true;
                                            active_b += 1;
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                }
            }

            if corrupt {
                *cell = MatrixCell::Fallback(Outcome::UnpackFallback);
                continue;
            }
            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_pos, meet_in, meet_out)) = meet else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, dst.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_p = meet_pos;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_p) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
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
                    seg_idx: 0,
                });
                cur_p = p.to_rank;
                cur_out = p.to_out_port;
            };

            *cell = unpack_and_verify_v2(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        self.cold_climb = cold_buf;
        drop(work);
        Ok(settled)
    }

    fn many_to_one_v2_inner(
        &mut self,
        ctx: &SharedQueryCtxV2<'_, '_>,
        srcs: &[Snap],
        dst: &Snap,
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, v2, g, m) = (ctx.tt, ctx.v2, ctx.g, ctx.m);
        assert_eq!(srcs.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if srcs.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, dst) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let unpack_ctx = UnpackCtxV2::new(v2, g, m);
        self.reset_forward();
        self.chains_b = [0; 2];
        self.unpack_cache.clear();
        let use_cache = srcs.len() >= 4;

        let et = dst.edge;
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_tf = public_weight(g, m, tf);
        let w_tb = public_weight(g, m, tb);

        let mut bwd_seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let pos = v2.rank_to_pos(h.rank[v as usize]);
            let id = self.ensure_bwd_node_v2(pos, arcs.len());
            let off = self.nodes_b[id].dist_off as usize;
            if cost < self.dist_b[off + port] {
                self.dist_b[off + port] = cost;
                self.parent_b[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.nodes_b[id].min_dist {
                    self.nodes_b[id].min_dist = cost;
                }
            }
            bwd_seed_pos[idx] = pos;
            self.chains_b[idx] = pos + 1;
        }
        if self.chains_b[0] != 0 && self.chains_b[0] == self.chains_b[1] {
            self.chains_b[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v2(tt, v2, g, m, &[], &bwd_seed_pos, &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb);

        for (src, cell) in srcs.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, src) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_forward_only();

            let es = src.edge;
            let (sf, sb) = (es * 2, es * 2 + 1);
            let w_sf = public_weight(g, m, sf);
            let w_sb = public_weight(g, m, sb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_f1 = [0u32; 2];
            let mut fwd_seed_pos = [NONE; 2];
            let mut active_f = 0usize;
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
                let id = self.ensure_fwd_node_v2(pos, arcs.len());
                let off = self.nodes_f[id].off as usize;
                if cost < self.dist_f[off + port] {
                    self.dist_f[off + port] = cost;
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_f[id].min_dist {
                        self.nodes_f[id].min_dist = cost;
                    }
                    if !self.nodes_f[id].counted {
                        self.nodes_f[id].counted = true;
                        active_f += 1;
                    }
                }
                fwd_seed_pos[idx] = pos;
                chains_f1[idx] = pos + 1;
            }
            if chains_f1[0] != 0 && chains_f1[0] == chains_f1[1] {
                chains_f1[1] = 0;
            }
            if active_f > 0 {
                let _ = prefetch_climb_v2(tt, v2, g, m, &fwd_seed_pos, &[], &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;
            let mut corrupt = false;

            while active_f > 0 {
                let x1 = chains_f1[0].max(chains_f1[1]);
                if x1 == 0 {
                    break;
                }
                let x_pos = x1 - 1;

                // Lazily advance the shared backward climb up through `x_pos` (`pos1 >= x1`).
                while self.next_bwd_pos1() >= x1 {
                    match self.step_backward_v2(ctx, &mut cold_buf, max_cost, &mut work, &mut settled) {
                        Ok(true) => {}
                        Ok(false) => {
                            corrupt = true;
                            break;
                        }
                        Err(stopped) => {
                            self.cold_climb = cold_buf;
                            return Err(stopped);
                        }
                    }
                }
                if corrupt {
                    break;
                }
                if self.next_bwd_pos1() == 0 && (!self.bwd_has_any || x_pos < self.min_bwd_pos) {
                    break;
                }

                let f_id = self.slot_f.get(x_pos);
                let f_active = if f_id != NONE {
                    let slot = &mut self.nodes_f[f_id as usize];
                    if slot.counted {
                        slot.counted = false;
                        active_f -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !f_active {
                    let Some(par) = v2.record_parent_pos(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, par);
                    continue;
                }
                let f_id = f_id as usize;
                if let Some(reason) = work.settle(settled) {
                    self.cold_climb = cold_buf;
                    return Err(reason);
                }
                settled += 1;
                let f_lo = self.nodes_f[f_id].off as usize;
                let f_deg = self.nodes_f[f_id].deg as usize;
                let b_id = self.slot_b.get(x_pos);
                let higher_bwd_possible = self.next_bwd_pos1() != 0 || x_pos > self.min_bwd_pos;
                let bwd_done = self.next_bwd_pos1() == 0;
                let min_b_pos = self.min_bwd_pos;

                if v2.is_hot(x_pos) {
                    let Some(rec) = v2.hot_climb(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, rec.parent_pos);
                    let can_push_up = higher_bwd_possible && rec.tot_up > 0 && self.nodes_f[f_id].min_dist < best;
                    if b_id == NONE && !can_push_up {
                        continue;
                    }
                    let d = rec.deg;
                    if d != f_deg || (b_id != NONE && self.nodes_b[b_id as usize].deg as usize != d) {
                        corrupt = true;
                        break;
                    }
                    let t_star = rec.t_star;

                    self.out_f.clear();
                    self.out_f.resize(d, INF);
                    self.best_in_p.clear();
                    self.best_in_p.resize(d, 0);
                    for p in 0..d {
                        let df = self.dist_f[f_lo + p];
                        if df >= best {
                            continue;
                        }
                        let row = &t_star[p * d..(p + 1) * d];
                        for (q, &t) in row.iter().enumerate() {
                            if t.is_nan() || t < 0.0 {
                                corrupt = true;
                                break;
                            }
                            if t < INF {
                                let c = df + t;
                                if c < best && c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                        }
                        if corrupt {
                            break;
                        }
                    }
                    if corrupt {
                        break;
                    }

                    if b_id != NONE {
                        let b_slot = self.nodes_b[b_id as usize];
                        if b_slot.min_dist < best {
                            let b_lo = b_slot.dist_off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_f {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_f -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if can_push_up && self.out_f.iter().any(|&c| c < best) {
                        let ok = rec.scan_arcs::<true, (u32, Option<usize>), ()>(
                            |y_pos| if bwd_done && y_pos < min_b_pos { None } else { Some((y_pos, None)) },
                            |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                                if a >= d {
                                    return Err(());
                                }
                                let of = self.out_f[a];
                                if of >= best {
                                    return Ok(());
                                }
                                let cand = of + w_arc;
                                if cand >= best {
                                    return Ok(());
                                }
                                let y_id = match *y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                        let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                        *y_id_cache = Some(id);
                                        id
                                    }
                                };
                                if b >= self.nodes_f[y_id].deg as usize {
                                    return Err(());
                                }
                                let y_off = self.nodes_f[y_id].off as usize;
                                if cand < self.dist_f[y_off + b] {
                                    self.dist_f[y_off + b] = cand;
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_p[a],
                                        from_out_port: a as u16,
                                        seg_idx: 0,
                                    };
                                    let slot = &mut self.nodes_f[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_f += 1;
                                    }
                                }
                                Ok(())
                            },
                        );
                        if ok.is_err() {
                            corrupt = true;
                            break;
                        }
                    }
                } else {
                    let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, cold_rec.parent_pos);
                    let can_push_up = higher_bwd_possible && cold_rec.tot_up > 0 && self.nodes_f[f_id].min_dist < best;
                    if b_id == NONE && !can_push_up {
                        continue;
                    }
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        corrupt = true;
                        break;
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    let d = arcs.len();
                    if d != cold_rec.deg || d != f_deg || (b_id != NONE && self.nodes_b[b_id as usize].deg as usize != d) {
                        corrupt = true;
                        break;
                    }

                    self.out_f.clear();
                    self.out_f.resize(d, INF);
                    self.best_in_p.clear();
                    self.best_in_p.resize(d, 0);
                    for p in 0..d {
                        let df = self.dist_f[f_lo + p];
                        if df >= best {
                            continue;
                        }
                        m.turns_from(arcs[p] ^ 1, &mut self.turns);
                        for (q, &t) in self.turns.iter().enumerate() {
                            if t.is_finite() {
                                let c = df + t;
                                if c < best && c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                        }
                    }
                    for &le in cold_rec.loops {
                        let p = le.p as usize;
                        let q = le.q as usize;
                        if p >= d || q >= d {
                            corrupt = true;
                            break;
                        }
                        let df = self.dist_f[f_lo + p];
                        if df < best {
                            let c = df + le.w;
                            if c < best && c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = le.p;
                            }
                        }
                    }
                    if corrupt {
                        break;
                    }

                    if b_id != NONE {
                        let b_slot = self.nodes_b[b_id as usize];
                        if b_slot.min_dist < best {
                            let b_lo = b_slot.dist_off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_f {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_f -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if can_push_up && self.out_f.iter().any(|&c| c < best) {
                        let ok = cold_rec.scan_arcs::<true, (u32, Option<usize>), ()>(
                            |y_pos| if bwd_done && y_pos < min_b_pos { None } else { Some((y_pos, None)) },
                            |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                                if a >= d {
                                    return Err(());
                                }
                                let of = self.out_f[a];
                                if of >= best {
                                    return Ok(());
                                }
                                let cand = of + w_arc;
                                if cand >= best {
                                    return Ok(());
                                }
                                let y_id = match *y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                        let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                        *y_id_cache = Some(id);
                                        id
                                    }
                                };
                                if b >= self.nodes_f[y_id].deg as usize {
                                    return Err(());
                                }
                                let y_off = self.nodes_f[y_id].off as usize;
                                if cand < self.dist_f[y_off + b] {
                                    self.dist_f[y_off + b] = cand;
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_p[a],
                                        from_out_port: a as u16,
                                        seg_idx: 0,
                                    };
                                    let slot = &mut self.nodes_f[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_f += 1;
                                    }
                                }
                                Ok(())
                            },
                        );
                        if ok.is_err() {
                            corrupt = true;
                            break;
                        }
                    }
                }
            }

            if corrupt {
                *cell = MatrixCell::Fallback(Outcome::UnpackFallback);
                continue;
            }
            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_pos, meet_in, meet_out)) = meet else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, dst.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_p = meet_pos;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_p) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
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
                    seg_idx: 0,
                });
                cur_p = p.to_rank;
                cur_out = p.to_out_port;
            };

            *cell = unpack_and_verify_v2(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        self.cold_climb = cold_buf;
        drop(work);
        Ok(settled)
    }

    // ========================================================================
    // SWTTCH03 Parametric Lazy Shared-Climb Matrix (`pos` descending, `pos1 = pos + 1`)
    // ========================================================================

    /// Expands the next `pos` (descending) along the shared forward `SWTTCH03` climb,
    /// evaluating shortcut envelopes and loop overrides at `ctx.d`.
    fn step_forward_v3(
        &mut self,
        ctx: &SharedQueryCtxV3<'_, '_>,
        cold_buf: &mut ColdClimbBufV3,
        hot_t_star: &mut Vec<f32>,
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        let (v3, g, m, d_param) = (ctx.v3, ctx.g, ctx.m, ctx.d);
        let eval_mode = v3.eval_mode(d_param);
        let x1 = self.next_fwd_pos1();
        debug_assert_ne!(x1, 0);
        let x_pos = x1 - 1;

        let f_id = self.slot_f.get(x_pos);
        if f_id == NONE || self.nodes_f[f_id as usize].min_dist >= max_cost {
            let Some(par) = v3.record_parent_pos(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, par);
            return Ok(true);
        }
        let f_id = f_id as usize;
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;
        let f_lo = self.nodes_f[f_id].off as usize;
        let f_deg = self.nodes_f[f_id].deg as usize;

        if v3.is_hot(x_pos) {
            let Some(rec) = v3.hot_climb_fast(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, rec.parent_pos);
            let d = rec.deg;
            if d != f_deg {
                return Ok(false);
            }
            let t_star: &[f32] = if rec.has_loops() {
                if !rec.eval_loop_matrix_mode(d_param, eval_mode, hot_t_star) {
                    return Ok(false);
                }
                hot_t_star
            } else {
                rec.t_raw
            };
            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if df >= max_cost {
                    continue;
                }
                let row = &t_star[p * d..(p + 1) * d];
                for (q, &t) in row.iter().enumerate() {
                    if t.is_nan() || t < 0.0 {
                        return Ok(false);
                    }
                    if t < INF {
                        let c = df + t;
                        if c < max_cost && c < self.out_f[f_lo + q] {
                            self.out_f[f_lo + q] = c;
                            self.best_in_p[f_lo + q] = p as u16;
                        }
                    }
                }
            }
            let mut min_out = INF;
            let mut active_mask = 0u64;
            for q in 0..d {
                let c = self.out_f[f_lo + q];
                if c < min_out {
                    min_out = c;
                }
                if c < max_cost && q < 64 {
                    active_mask |= 1u64 << q;
                }
            }
            self.nodes_f[f_id].min_out = min_out;
            if rec.tot_up_entries > 0 && min_out < max_cost {
                let mut stack_base = [INF; 16];
                let heap_base: Vec<f32>;
                let base_slice: &[f32] = if d <= 16 {
                    stack_base[..d].copy_from_slice(&self.out_f[f_lo..f_lo + d]);
                    &stack_base[..d]
                } else {
                    heap_base = self.out_f[f_lo..f_lo + d].to_vec();
                    &heap_base
                };
                let mut sink = FnRelaxSink(|y_id_cache: &mut Option<usize>, y_pos, a, b, w_arc, cand, seg_rel| {
                    let y_id = match *y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_fwd_node_v3(y_pos, v3).ok_or(())?;
                            *y_id_cache = Some(id);
                            id
                        }
                    };
                    if b >= self.nodes_f[y_id].deg as usize {
                        return Err(());
                    }
                    let y_off = self.nodes_f[y_id].off as usize;
                    if cand < self.dist_f[y_off + b] {
                        self.dist_f[y_off + b] = cand;
                        self.parent_f[y_off + b] = FwdParent {
                            from_rank: x_pos,
                            w: w_arc,
                            from_in_port: self.best_in_p[f_lo + a],
                            from_out_port: a as u16,
                            seg_idx: seg_rel as u16,
                        };
                        if cand < self.nodes_f[y_id].min_dist {
                            self.nodes_f[y_id].min_dist = cand;
                        }
                    }
                    Ok(())
                });
                let ok = rec.scan_arcs_relax::<true, false, usize, ()>(d_param, eval_mode, 0, base_slice, 0.0, max_cost, active_mask, || (), &mut sink);
                if ok.is_err() {
                    return Ok(false);
                }
            }
        } else {
            let Some(cold_rec) = v3.cold_climb(x_pos, cold_buf) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, cold_rec.parent_pos);
            if (cold_rec.node_id as usize) >= g.n_nodes() {
                return Ok(false);
            }
            let arcs = g.out_arcs(cold_rec.node_id);
            let d = arcs.len();
            if d != cold_rec.deg || d != f_deg {
                return Ok(false);
            }
            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if df >= max_cost {
                    continue;
                }
                m.turns_from(arcs[p] ^ 1, &mut self.turns);
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < max_cost && c < self.out_f[f_lo + q] {
                            self.out_f[f_lo + q] = c;
                            self.best_in_p[f_lo + q] = p as u16;
                        }
                    }
                }
            }
            for l in cold_rec.loops {
                let p = l.p as usize;
                let q = l.q as usize;
                if p >= d || q >= d {
                    return Ok(false);
                }
                let df = self.dist_f[f_lo + p];
                if df < max_cost {
                    let s0 = l.seg_start as usize;
                    let s1 = s0 + usize::from(l.seg_len);
                    let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                    if !lw.is_finite() || lw < 0.0 {
                        return Ok(false);
                    }
                    let c = df + lw;
                    if c < max_cost && c < self.out_f[f_lo + q] {
                        self.out_f[f_lo + q] = c;
                        self.best_in_p[f_lo + q] = l.p;
                    }
                }
            }
            let mut min_out = INF;
            let mut active_mask = 0u64;
            for q in 0..d {
                let c = self.out_f[f_lo + q];
                if c < min_out {
                    min_out = c;
                }
                if c < max_cost && q < 64 {
                    active_mask |= 1u64 << q;
                }
            }
            self.nodes_f[f_id].min_out = min_out;
            if cold_rec.tot_up_entries > 0 && min_out < max_cost {
                let ok = cold_rec.scan_arcs_filtered::<true, true, (u32, Option<usize>), ()>(
                    d_param,
                    eval_mode,
                    active_mask,
                    || (),
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if a >= d {
                            return Err(());
                        }
                        let of = self.out_f[f_lo + a];
                        let cand = of + w_arc;
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v3.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if b >= self.nodes_f[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_f[y_id].off as usize;
                        if cand < self.dist_f[y_off + b] {
                            self.dist_f[y_off + b] = cand;
                            self.parent_f[y_off + b] = FwdParent {
                                from_rank: x_pos,
                                w: w_arc,
                                from_in_port: self.best_in_p[f_lo + a],
                                from_out_port: a as u16,
                                seg_idx: seg_rel as u16,
                            };
                            if cand < self.nodes_f[y_id].min_dist {
                                self.nodes_f[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Expands the next `pos` (descending) along the shared backward `SWTTCH03` climb,
    /// evaluating shortcut envelopes and loop overrides at `ctx.d`.
    fn step_backward_v3(
        &mut self,
        ctx: &SharedQueryCtxV3<'_, '_>,
        cold_buf: &mut ColdClimbBufV3,
        hot_t_star: &mut Vec<f32>,
        max_cost: f32,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        let (v3, g, m, d_param) = (ctx.v3, ctx.g, ctx.m, ctx.d);
        let eval_mode = v3.eval_mode(d_param);
        let x1 = self.next_bwd_pos1();
        debug_assert_ne!(x1, 0);
        let x_pos = x1 - 1;

        let b_id = self.slot_b.get(x_pos);
        if b_id == NONE || self.nodes_b[b_id as usize].min_dist >= max_cost {
            let Some(par) = v3.record_parent_pos(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, par);
            return Ok(true);
        }
        let b_id = b_id as usize;
        if let Some(reason) = work.settle(*settled) {
            return Err(reason);
        }
        *settled += 1;
        let b_lo = self.nodes_b[b_id].dist_off as usize;
        let b_deg = self.nodes_b[b_id].deg as usize;

        if v3.is_hot(x_pos) {
            let Some(rec) = v3.hot_climb_fast(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, rec.parent_pos);
            let d = rec.deg;
            if d != b_deg {
                return Ok(false);
            }
            if rec.tot_dn_entries == 0 {
                return Ok(true);
            }
            let t_star: &[f32] = if rec.has_loops() {
                if !rec.eval_loop_matrix_mode(d_param, eval_mode, hot_t_star) {
                    return Ok(false);
                }
                hot_t_star
            } else {
                rec.t_raw
            };
            self.in_b.clear();
            self.in_b.resize(d, INF);
            self.best_out_q.clear();
            self.best_out_q.resize(d, 0);
            let mut active_mask = 0u64;
            let mut any_active = false;
            for p in 0..d {
                let row = &t_star[p * d..(p + 1) * d];
                let mut best_p = INF;
                let mut best_q = 0u16;
                for (q, &t) in row.iter().enumerate() {
                    if t.is_nan() || t < 0.0 {
                        return Ok(false);
                    }
                    if t < INF {
                        let db = self.dist_b[b_lo + q];
                        if db < max_cost {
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
                if best_p < max_cost {
                    any_active = true;
                    if p < 64 {
                        active_mask |= 1u64 << p;
                    }
                }
            }
            if any_active {
                let in_b_slice = std::mem::take(&mut self.in_b);
                let mut sink = FnRelaxSink(|y_id_cache: &mut Option<usize>, y_pos, a, b, w_arc, cand, seg_rel| {
                    let y_id = match *y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_bwd_node_v3(y_pos, v3).ok_or(())?;
                            *y_id_cache = Some(id);
                            id
                        }
                    };
                    if a >= self.nodes_b[y_id].deg as usize {
                        return Err(());
                    }
                    let y_off = self.nodes_b[y_id].dist_off as usize;
                    if cand < self.dist_b[y_off + a] {
                        self.dist_b[y_off + a] = cand;
                        self.parent_b[y_off + a] = BwdParent {
                            to_rank: x_pos,
                            w: w_arc,
                            to_in_port: b as u16,
                            to_out_port: self.best_out_q[b],
                            seg_idx: seg_rel as u16,
                        };
                        if cand < self.nodes_b[y_id].min_dist {
                            self.nodes_b[y_id].min_dist = cand;
                        }
                    }
                    Ok(())
                });
                let ok = rec.scan_arcs_relax::<false, false, usize, ()>(d_param, eval_mode, 0, &in_b_slice, 0.0, max_cost, active_mask, || (), &mut sink);
                self.in_b = in_b_slice;
                if ok.is_err() {
                    return Ok(false);
                }
            }
        } else {
            let Some(cold_rec) = v3.cold_climb(x_pos, cold_buf) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_b, x1, cold_rec.parent_pos);
            if (cold_rec.node_id as usize) >= g.n_nodes() {
                return Ok(false);
            }
            let arcs = g.out_arcs(cold_rec.node_id);
            let d = arcs.len();
            if d != cold_rec.deg || d != b_deg {
                return Ok(false);
            }
            if cold_rec.tot_dn_entries == 0 {
                return Ok(true);
            }
            self.in_b.clear();
            self.in_b.resize(d, INF);
            self.best_out_q.clear();
            self.best_out_q.resize(d, 0);

            let use_mask = d <= 16;
            let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
            let p_mask = if use_mask { cold_rec.collect_port_mask::<false>(full_mask) } else { 0 };
            for p in 0..d {
                if use_mask && (p_mask & (1u16 << p)) == 0 {
                    continue;
                }
                m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < max_cost);
                let mut best_p = INF;
                let mut best_q = 0u16;
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = t + self.dist_b[b_lo + q];
                        if c < best_p {
                            best_p = c;
                            best_q = q as u16;
                        }
                    }
                }
                self.in_b[p] = best_p;
                self.best_out_q[p] = best_q;
            }
            for l in cold_rec.loops {
                let p = l.p as usize;
                let q = l.q as usize;
                if p >= d || q >= d {
                    return Ok(false);
                }
                let db = self.dist_b[b_lo + q];
                if db < max_cost {
                    let s0 = l.seg_start as usize;
                    let s1 = s0 + usize::from(l.seg_len);
                    let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                    if !lw.is_finite() || lw < 0.0 {
                        return Ok(false);
                    }
                    let c = lw + db;
                    if c < self.in_b[p] {
                        self.in_b[p] = c;
                        self.best_out_q[p] = l.q;
                    }
                }
            }
            let mut active_mask = 0u64;
            let mut any_active = false;
            for (b, &c) in self.in_b.iter().enumerate() {
                if c < max_cost {
                    any_active = true;
                    if b < 64 {
                        active_mask |= 1u64 << b;
                    }
                }
            }
            if any_active {
                let ok = cold_rec.scan_arcs_filtered::<false, true, (u32, Option<usize>), ()>(
                    d_param,
                    eval_mode,
                    active_mask,
                    || (),
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if b >= d {
                            return Err(());
                        }
                        let cand = w_arc + self.in_b[b];
                        if cand >= max_cost {
                            return Ok(());
                        }
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let deg_y = v3.record_deg(y_pos).ok_or(())?;
                                let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if a >= self.nodes_b[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.nodes_b[y_id].dist_off as usize;
                        if cand < self.dist_b[y_off + a] {
                            self.dist_b[y_off + a] = cand;
                            self.parent_b[y_off + a] = BwdParent {
                                to_rank: x_pos,
                                w: w_arc,
                                to_in_port: b as u16,
                                to_out_port: self.best_out_q[b],
                                seg_idx: seg_rel as u16,
                            };
                            if cand < self.nodes_b[y_id].min_dist {
                                self.nodes_b[y_id].min_dist = cand;
                            }
                        }
                        Ok(())
                    },
                );
                if ok.is_err() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn one_to_many_v3_inner(
        &mut self,
        ctx: &SharedQueryCtxV3<'_, '_>,
        src: &Snap,
        dsts: &[Snap],
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, v3, g, m, d_param) = (ctx.tt, ctx.v3, ctx.g, ctx.m, ctx.d);
        let eval_mode = v3.eval_mode(d_param);
        assert_eq!(dsts.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if dsts.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let unpack_ctx = UnpackCtxV3::new(v3, g, m, d_param);
        self.reset_forward();
        self.chains_f = [0; 2];
        self.unpack_cache.clear();
        let use_cache = dsts.len() >= 4;

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut fwd_seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let Some(pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
                return Ok(0);
            };
            let id = self.ensure_fwd_node_v2(pos, arcs.len());
            let off = self.nodes_f[id].off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                self.parent_f[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                    seg_idx: 0,
                };
                if cost < self.nodes_f[id].min_dist {
                    self.nodes_f[id].min_dist = cost;
                }
            }
            fwd_seed_pos[idx] = pos;
            self.chains_f[idx] = pos + 1;
        }
        if self.chains_f[0] != 0 && self.chains_f[0] == self.chains_f[1] {
            self.chains_f[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v3(tt, v3, g, m, &fwd_seed_pos, &[], &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb_v3);
        let mut hot_t_star = std::mem::take(&mut self.hot_t_star);
        let use_v3_hot_cache = self.v3_batch_active || dsts.len() >= 2;
        let mut hot_cache = std::mem::take(&mut self.v3_hot_cache);
        if use_v3_hot_cache {
            hot_cache.prepare(v3.instance_id, d_param.to_bits(), false, self.v3_batch_active);
        }

        for (dst, cell) in dsts.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, dst) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_backward();

            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let w_tf = public_weight(g, m, tf);
            let w_tb = public_weight(g, m, tb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_b1 = [0u32; 2];
            let mut bwd_seed_pos = [NONE; 2];
            let mut active_b = 0usize;
            let mut corrupt = false;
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
                let Some(pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                    corrupt = true;
                    break;
                };
                let id = self.ensure_bwd_node_v2(pos, arcs.len());
                let off = self.nodes_b[id].dist_off as usize;
                if cost < self.dist_b[off + port] {
                    self.dist_b[off + port] = cost;
                    self.parent_b[off + port] = BwdParent {
                        to_rank: NONE,
                        w: 0.0,
                        to_in_port: idx as u16,
                        to_out_port: 0,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_b[id].min_dist {
                        self.nodes_b[id].min_dist = cost;
                    }
                    if !self.nodes_b[id].counted {
                        self.nodes_b[id].counted = true;
                        active_b += 1;
                    }
                }
                bwd_seed_pos[idx] = pos;
                chains_b1[idx] = pos + 1;
            }
            if chains_b1[0] != 0 && chains_b1[0] == chains_b1[1] {
                chains_b1[1] = 0;
            }
            if !corrupt && active_b > 0 {
                let _ = prefetch_climb_v3(tt, v3, g, m, &[], &bwd_seed_pos, &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;

            while !corrupt && active_b > 0 {
                let x1 = chains_b1[0].max(chains_b1[1]);
                if x1 == 0 {
                    break;
                }
                let x_pos = x1 - 1;

                while self.next_fwd_pos1() >= x1 {
                    match self.step_forward_v3(ctx, &mut cold_buf, &mut hot_t_star, max_cost, &mut work, &mut settled) {
                        Ok(true) => {}
                        Ok(false) => {
                            corrupt = true;
                            break;
                        }
                        Err(stopped) => {
                            self.cold_climb_v3 = cold_buf;
                            self.hot_t_star = hot_t_star;
                            if !self.v3_batch_active {
                                hot_cache.clear();
                            }
                            self.v3_hot_cache = hot_cache;
                            return Err(stopped);
                        }
                    }
                }
                if corrupt {
                    break;
                }
                if self.next_fwd_pos1() == 0 && (!self.fwd_has_any || x_pos < self.min_fwd_pos) {
                    break;
                }

                let b_id = self.slot_b.get(x_pos);
                let b_active = if b_id != NONE {
                    let slot = &mut self.nodes_b[b_id as usize];
                    if slot.counted {
                        slot.counted = false;
                        active_b -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !b_active {
                    let par = if use_v3_hot_cache && v3.is_hot(x_pos) {
                        hot_cache.cached_parent_pos(x_pos).or_else(|| v3.record_parent_pos(x_pos))
                    } else {
                        v3.record_parent_pos(x_pos)
                    };
                    let Some(par) = par else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, par);
                    continue;
                }
                let b_id = b_id as usize;
                if let Some(reason) = work.settle(settled) {
                    self.cold_climb_v3 = cold_buf;
                    self.hot_t_star = hot_t_star;
                    if !self.v3_batch_active {
                        hot_cache.clear();
                    }
                    self.v3_hot_cache = hot_cache;
                    return Err(reason);
                }
                settled += 1;
                let b_lo = self.nodes_b[b_id].dist_off as usize;
                let b_deg = self.nodes_b[b_id].deg as usize;
                let higher_fwd_possible = self.next_fwd_pos1() != 0 || x_pos > self.min_fwd_pos;
                let fwd_done = self.next_fwd_pos1() == 0;
                let min_f_pos = self.min_fwd_pos;

                if v3.is_hot(x_pos) {
                    let cached_id = if use_v3_hot_cache {
                        match hot_cache.probe_or_admit::<false>(v3, x_pos, d_param, eval_mode, self.v3_batch_active, &mut hot_t_star) {
                            Ok(id) => id,
                            Err(()) => {
                                corrupt = true;
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(cid) = cached_id {
                        let cnode = hot_cache.nodes[cid];
                        Self::advance_pair_pos1(&mut chains_b1, x1, cnode.parent_pos);
                        let d = usize::from(cnode.deg);
                        if d != b_deg {
                            corrupt = true;
                            break;
                        }
                        let f_id = self.slot_f.get(x_pos);
                        if f_id != NONE {
                            let f_slot = self.nodes_f[f_id as usize];
                            if f_slot.deg as usize != d {
                                corrupt = true;
                                break;
                            }
                            if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                                let f_lo = f_slot.off as usize;
                                let mut best_improved = false;
                                for q in 0..d {
                                    let of = self.out_f[f_lo + q];
                                    let db = self.dist_b[b_lo + q];
                                    if of < best && db < best {
                                        let total = of + db;
                                        if total < best {
                                            best = total;
                                            meet = Some((x_pos, self.best_in_p[f_lo + q], q as u16));
                                            same_edge_de = None;
                                            best_improved = true;
                                        }
                                    }
                                }
                                if best_improved {
                                    for slot in &mut self.nodes_b {
                                        if slot.counted && slot.min_dist >= best {
                                            slot.counted = false;
                                            active_b -= 1;
                                        }
                                    }
                                }
                            }
                        }
                        if higher_fwd_possible && cnode.arc_lo < cnode.arc_hi && self.nodes_b[b_id].min_dist < best {
                            let t_lo = cnode.t_off as usize;
                            let t_star = &hot_cache.t_star[t_lo..t_lo + d * d];
                            self.in_b.clear();
                            self.in_b.resize(d, INF);
                            self.best_out_q.clear();
                            self.best_out_q.resize(d, 0);
                            let mut any_active = false;
                            for p in 0..d {
                                let row = &t_star[p * d..(p + 1) * d];
                                let mut best_p = INF;
                                let mut best_q = 0u16;
                                for (q, &t) in row.iter().enumerate() {
                                    if t < INF {
                                        let db = self.dist_b[b_lo + q];
                                        if db < best {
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
                                if best_p < best {
                                    any_active = true;
                                }
                            }
                            if any_active {
                                let in_b_local = std::mem::take(&mut self.in_b);
                                let best_q_local = std::mem::take(&mut self.best_out_q);
                                let mut e_lo = cnode.entry_lo as usize;
                                for arc in &mut hot_cache.arcs[cnode.arc_lo as usize..cnode.arc_hi as usize] {
                                    let e_hi = arc.entry_hi as usize;
                                    if fwd_done && arc.y_pos < min_f_pos {
                                        e_lo = e_hi;
                                        continue;
                                    }
                                    let mut y_id_cache: Option<usize> = None;
                                    for e in &hot_cache.entries[e_lo..e_hi] {
                                        let b = e.b as usize;
                                        let cand = e.w + in_b_local[b];
                                        if cand < best {
                                            let y_id = match y_id_cache {
                                                Some(id) => id,
                                                None => {
                                                    let Some(id) = self.ensure_bwd_node_v3_cached_deg(arc.y_pos, &mut arc.y_deg, v3) else {
                                                        corrupt = true;
                                                        break;
                                                    };
                                                    y_id_cache = Some(id);
                                                    id
                                                }
                                            };
                                            let a = e.a as usize;
                                            if a >= self.nodes_b[y_id].deg as usize {
                                                corrupt = true;
                                                break;
                                            }
                                            let y_off = self.nodes_b[y_id].dist_off as usize;
                                            if cand < self.dist_b[y_off + a] {
                                                self.dist_b[y_off + a] = cand;
                                                self.parent_b[y_off + a] = BwdParent {
                                                    to_rank: x_pos,
                                                    w: e.w,
                                                    to_in_port: b as u16,
                                                    to_out_port: best_q_local[b],
                                                    seg_idx: e.seg_rel,
                                                };
                                                let slot = &mut self.nodes_b[y_id];
                                                if cand < slot.min_dist {
                                                    slot.min_dist = cand;
                                                }
                                                if !slot.counted {
                                                    slot.counted = true;
                                                    active_b += 1;
                                                }
                                            }
                                        }
                                    }
                                    if corrupt {
                                        break;
                                    }
                                    e_lo = e_hi;
                                }
                                self.in_b = in_b_local;
                                self.best_out_q = best_q_local;
                                if corrupt {
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    let Some(rec) = v3.hot_climb_fast(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, rec.parent_pos);
                    let d = rec.deg;
                    if d != b_deg {
                        corrupt = true;
                        break;
                    }

                    let f_id = self.slot_f.get(x_pos);
                    if f_id != NONE {
                        let f_slot = self.nodes_f[f_id as usize];
                        if f_slot.deg as usize != d {
                            corrupt = true;
                            break;
                        }
                        if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                            let f_lo = f_slot.off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[f_lo + q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[f_lo + q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_b {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_b -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if higher_fwd_possible && rec.tot_dn_entries > 0 && self.nodes_b[b_id].min_dist < best {
                        let t_star: &[f32] = if rec.has_loops() {
                            if !rec.eval_loop_matrix_mode(d_param, eval_mode, &mut hot_t_star) {
                                corrupt = true;
                                break;
                            }
                            &hot_t_star
                        } else {
                            rec.t_raw
                        };
                        self.in_b.clear();
                        self.in_b.resize(d, INF);
                        self.best_out_q.clear();
                        self.best_out_q.resize(d, 0);
                        let mut active_mask = 0u64;
                        let mut any_active = false;
                        for p in 0..d {
                            let row = &t_star[p * d..(p + 1) * d];
                            let mut best_p = INF;
                            let mut best_q = 0u16;
                            for (q, &t) in row.iter().enumerate() {
                                if t.is_nan() || t < 0.0 {
                                    corrupt = true;
                                    break;
                                }
                                if t < INF {
                                    let db = self.dist_b[b_lo + q];
                                    if db < best {
                                        let c = t + db;
                                        if c < best_p {
                                            best_p = c;
                                            best_q = q as u16;
                                        }
                                    }
                                }
                            }
                            if corrupt {
                                break;
                            }
                            self.in_b[p] = best_p;
                            self.best_out_q[p] = best_q;
                            if best_p < best {
                                any_active = true;
                                if p < 64 {
                                    active_mask |= 1u64 << p;
                                }
                            }
                        }
                        if corrupt {
                            break;
                        }
                        if any_active {
                            let in_b_slice = std::mem::take(&mut self.in_b);
                            let min_y = if fwd_done { min_f_pos } else { 0 };
                            let mut sink = FnRelaxSink(|y_id_cache: &mut Option<usize>, y_pos, a, b, w_arc, cand, seg_rel| {
                                let y_id = match *y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let id = self.ensure_bwd_node_v3(y_pos, v3).ok_or(())?;
                                        *y_id_cache = Some(id);
                                        id
                                    }
                                };
                                if a >= self.nodes_b[y_id].deg as usize {
                                    return Err(());
                                }
                                let y_off = self.nodes_b[y_id].dist_off as usize;
                                if cand < self.dist_b[y_off + a] {
                                    self.dist_b[y_off + a] = cand;
                                    self.parent_b[y_off + a] = BwdParent {
                                        to_rank: x_pos,
                                        w: w_arc,
                                        to_in_port: b as u16,
                                        to_out_port: self.best_out_q[b],
                                        seg_idx: seg_rel as u16,
                                    };
                                    let slot = &mut self.nodes_b[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_b += 1;
                                    }
                                }
                                Ok(())
                            });
                            let ok = rec.scan_arcs_relax::<false, false, usize, ()>(
                                d_param,
                                eval_mode,
                                min_y,
                                &in_b_slice,
                                0.0,
                                best,
                                active_mask,
                                || (),
                                &mut sink,
                            );
                            self.in_b = in_b_slice;
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                } else {
                    let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_b1, x1, cold_rec.parent_pos);
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        corrupt = true;
                        break;
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    let d = arcs.len();
                    if d != cold_rec.deg || d != b_deg {
                        corrupt = true;
                        break;
                    }

                    let f_id = self.slot_f.get(x_pos);
                    if f_id != NONE {
                        let f_slot = self.nodes_f[f_id as usize];
                        if f_slot.deg as usize != d {
                            corrupt = true;
                            break;
                        }
                        if f_slot.min_out + self.nodes_b[b_id].min_dist < best {
                            let f_lo = f_slot.off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[f_lo + q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[f_lo + q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_b {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_b -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if higher_fwd_possible && cold_rec.tot_dn_entries > 0 && self.nodes_b[b_id].min_dist < best {
                        self.in_b.clear();
                        self.in_b.resize(d, INF);
                        self.best_out_q.clear();
                        self.best_out_q.resize(d, 0);
                        let use_mask = d <= 16;
                        let full_mask = if use_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                        let p_mask = if use_mask { cold_rec.collect_port_mask::<false>(full_mask) } else { 0 };
                        for p in 0..d {
                            if use_mask && (p_mask & (1u16 << p)) == 0 {
                                continue;
                            }
                            m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < best);
                            let mut best_p = INF;
                            let mut best_q = 0u16;
                            for (q, &t) in self.turns.iter().enumerate() {
                                if t.is_finite() {
                                    let c = t + self.dist_b[b_lo + q];
                                    if c < best_p {
                                        best_p = c;
                                        best_q = q as u16;
                                    }
                                }
                            }
                            self.in_b[p] = best_p;
                            self.best_out_q[p] = best_q;
                        }
                        for l in cold_rec.loops {
                            let p = l.p as usize;
                            let q = l.q as usize;
                            if p >= d || q >= d {
                                corrupt = true;
                                break;
                            }
                            let db = self.dist_b[b_lo + q];
                            if db < best {
                                let s0 = l.seg_start as usize;
                                let s1 = s0 + usize::from(l.seg_len);
                                let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                                if !lw.is_finite() || lw < 0.0 {
                                    corrupt = true;
                                    break;
                                }
                                let c = lw + db;
                                if c < self.in_b[p] {
                                    self.in_b[p] = c;
                                    self.best_out_q[p] = l.q;
                                }
                            }
                        }
                        if corrupt {
                            break;
                        }
                        let mut active_mask = 0u64;
                        let mut any_active = false;
                        for (b, &c) in self.in_b.iter().enumerate() {
                            if c < best {
                                any_active = true;
                                if b < 64 {
                                    active_mask |= 1u64 << b;
                                }
                            }
                        }
                        if any_active {
                            let ok = cold_rec.scan_arcs_filtered::<false, true, (u32, Option<usize>), ()>(
                                d_param,
                                eval_mode,
                                active_mask,
                                || (),
                                |y_pos| if fwd_done && y_pos < min_f_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                    if b >= d {
                                        return Err(());
                                    }
                                    let cand = w_arc + self.in_b[b];
                                    if cand >= best {
                                        return Ok(());
                                    }
                                    let y_id = match *y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let deg_y = v3.record_deg(y_pos).ok_or(())?;
                                            let id = self.ensure_bwd_node_v2(y_pos, deg_y);
                                            *y_id_cache = Some(id);
                                            id
                                        }
                                    };
                                    if a >= self.nodes_b[y_id].deg as usize {
                                        return Err(());
                                    }
                                    let y_off = self.nodes_b[y_id].dist_off as usize;
                                    if cand < self.dist_b[y_off + a] {
                                        self.dist_b[y_off + a] = cand;
                                        self.parent_b[y_off + a] = BwdParent {
                                            to_rank: x_pos,
                                            w: w_arc,
                                            to_in_port: b as u16,
                                            to_out_port: self.best_out_q[b],
                                            seg_idx: seg_rel as u16,
                                        };
                                        let slot = &mut self.nodes_b[y_id];
                                        if cand < slot.min_dist {
                                            slot.min_dist = cand;
                                        }
                                        if !slot.counted {
                                            slot.counted = true;
                                            active_b += 1;
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                }
            }

            if corrupt {
                *cell = MatrixCell::Fallback(Outcome::UnpackFallback);
                continue;
            }
            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_pos, meet_in, meet_out)) = meet else {
                *cell = MatrixCell::Unreachable;
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_p = meet_pos;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_p) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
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

            *cell = unpack_and_verify_v3(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        self.cold_climb_v3 = cold_buf;
        self.hot_t_star = hot_t_star;
        if !self.v3_batch_active {
            hot_cache.clear();
        }
        self.v3_hot_cache = hot_cache;
        drop(work);
        Ok(settled)
    }

    fn many_to_one_v3_inner(
        &mut self,
        ctx: &SharedQueryCtxV3<'_, '_>,
        srcs: &[Snap],
        dst: &Snap,
        max_cost: f32,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, v3, g, m, d_param) = (ctx.tt, ctx.v3, ctx.g, ctx.m, ctx.d);
        let eval_mode = v3.eval_mode(d_param);
        assert_eq!(srcs.len(), out.len());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if srcs.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, dst) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let h = &*tt.topology;
        let unpack_ctx = UnpackCtxV3::new(v3, g, m, d_param);
        self.reset_forward();
        self.chains_b = [0; 2];
        self.unpack_cache.clear();
        let use_cache = srcs.len() >= 4;

        let et = dst.edge;
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_tf = public_weight(g, m, tf);
        let w_tb = public_weight(g, m, tb);

        let mut bwd_seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= max_cost {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let Some(pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
                return Ok(0);
            };
            let id = self.ensure_bwd_node_v2(pos, arcs.len());
            let off = self.nodes_b[id].dist_off as usize;
            if cost < self.dist_b[off + port] {
                self.dist_b[off + port] = cost;
                self.parent_b[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                    seg_idx: 0,
                };
                if cost < self.nodes_b[id].min_dist {
                    self.nodes_b[id].min_dist = cost;
                }
            }
            bwd_seed_pos[idx] = pos;
            self.chains_b[idx] = pos + 1;
        }
        if self.chains_b[0] != 0 && self.chains_b[0] == self.chains_b[1] {
            self.chains_b[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v3(tt, v3, g, m, &[], &bwd_seed_pos, &mut self.prefetch);

        let mut settled = 0usize;
        let mut work = control.batch();
        let mut cold_buf = std::mem::take(&mut self.cold_climb_v3);
        let mut hot_t_star = std::mem::take(&mut self.hot_t_star);
        let use_v3_hot_cache = self.v3_batch_active || srcs.len() >= 2;
        let mut hot_cache = std::mem::take(&mut self.v3_hot_cache);
        if use_v3_hot_cache {
            hot_cache.prepare(v3.instance_id, d_param.to_bits(), true, self.v3_batch_active);
        }

        for (src, cell) in srcs.iter().zip(out.iter_mut()) {
            if !snap_eligible(g, m, src) {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            self.reset_forward_only();

            let es = src.edge;
            let (sf, sb) = (es * 2, es * 2 + 1);
            let w_sf = public_weight(g, m, sf);
            let w_sb = public_weight(g, m, sb);

            let (mut best, mut same_edge_de) = same_edge_candidate(src, dst, w_sf, w_sb);
            if best >= max_cost {
                best = max_cost;
                same_edge_de = None;
            }

            let mut chains_f1 = [0u32; 2];
            let mut fwd_seed_pos = [NONE; 2];
            let mut active_f = 0usize;
            let mut corrupt = false;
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
                let Some(pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                    corrupt = true;
                    break;
                };
                let id = self.ensure_fwd_node_v2(pos, arcs.len());
                let off = self.nodes_f[id].off as usize;
                if cost < self.dist_f[off + port] {
                    self.dist_f[off + port] = cost;
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                    if cost < self.nodes_f[id].min_dist {
                        self.nodes_f[id].min_dist = cost;
                    }
                    if !self.nodes_f[id].counted {
                        self.nodes_f[id].counted = true;
                        active_f += 1;
                    }
                }
                fwd_seed_pos[idx] = pos;
                chains_f1[idx] = pos + 1;
            }
            if chains_f1[0] != 0 && chains_f1[0] == chains_f1[1] {
                chains_f1[1] = 0;
            }
            if !corrupt && active_f > 0 {
                let _ = prefetch_climb_v3(tt, v3, g, m, &fwd_seed_pos, &[], &mut self.prefetch);
            }

            let mut meet: Option<(u32, u16, u16)> = None;

            while !corrupt && active_f > 0 {
                let x1 = chains_f1[0].max(chains_f1[1]);
                if x1 == 0 {
                    break;
                }
                let x_pos = x1 - 1;

                while self.next_bwd_pos1() >= x1 {
                    match self.step_backward_v3(ctx, &mut cold_buf, &mut hot_t_star, max_cost, &mut work, &mut settled) {
                        Ok(true) => {}
                        Ok(false) => {
                            corrupt = true;
                            break;
                        }
                        Err(stopped) => {
                            self.cold_climb_v3 = cold_buf;
                            self.hot_t_star = hot_t_star;
                            if !self.v3_batch_active {
                                hot_cache.clear();
                            }
                            self.v3_hot_cache = hot_cache;
                            return Err(stopped);
                        }
                    }
                }
                if corrupt {
                    break;
                }
                if self.next_bwd_pos1() == 0 && (!self.bwd_has_any || x_pos < self.min_bwd_pos) {
                    break;
                }

                let f_id = self.slot_f.get(x_pos);
                let f_active = if f_id != NONE {
                    let slot = &mut self.nodes_f[f_id as usize];
                    if slot.counted {
                        slot.counted = false;
                        active_f -= 1;
                        slot.min_dist < best
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !f_active {
                    let par = if use_v3_hot_cache && v3.is_hot(x_pos) {
                        hot_cache.cached_parent_pos(x_pos).or_else(|| v3.record_parent_pos(x_pos))
                    } else {
                        v3.record_parent_pos(x_pos)
                    };
                    let Some(par) = par else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, par);
                    continue;
                }
                let f_id = f_id as usize;
                if let Some(reason) = work.settle(settled) {
                    self.cold_climb_v3 = cold_buf;
                    self.hot_t_star = hot_t_star;
                    if !self.v3_batch_active {
                        hot_cache.clear();
                    }
                    self.v3_hot_cache = hot_cache;
                    return Err(reason);
                }
                settled += 1;
                let f_lo = self.nodes_f[f_id].off as usize;
                let f_deg = self.nodes_f[f_id].deg as usize;
                let b_id = self.slot_b.get(x_pos);
                let higher_bwd_possible = self.next_bwd_pos1() != 0 || x_pos > self.min_bwd_pos;
                let bwd_done = self.next_bwd_pos1() == 0;
                let min_b_pos = self.min_bwd_pos;

                if v3.is_hot(x_pos) {
                    let cached_id = if use_v3_hot_cache {
                        match hot_cache.probe_or_admit::<true>(v3, x_pos, d_param, eval_mode, self.v3_batch_active, &mut hot_t_star) {
                            Ok(id) => id,
                            Err(()) => {
                                corrupt = true;
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(cid) = cached_id {
                        let cnode = hot_cache.nodes[cid];
                        Self::advance_pair_pos1(&mut chains_f1, x1, cnode.parent_pos);
                        let can_push_up = higher_bwd_possible && cnode.arc_lo < cnode.arc_hi && self.nodes_f[f_id].min_dist < best;
                        if b_id == NONE && !can_push_up {
                            continue;
                        }
                        let d = usize::from(cnode.deg);
                        if d != f_deg || (b_id != NONE && self.nodes_b[b_id as usize].deg as usize != d) {
                            corrupt = true;
                            break;
                        }
                        let t_lo = cnode.t_off as usize;
                        let t_star = &hot_cache.t_star[t_lo..t_lo + d * d];

                        self.out_f.clear();
                        self.out_f.resize(d, INF);
                        self.best_in_p.clear();
                        self.best_in_p.resize(d, 0);
                        for p in 0..d {
                            let df = self.dist_f[f_lo + p];
                            if df >= best {
                                continue;
                            }
                            let row = &t_star[p * d..(p + 1) * d];
                            for (q, &t) in row.iter().enumerate() {
                                if t < INF {
                                    let c = df + t;
                                    if c < best && c < self.out_f[q] {
                                        self.out_f[q] = c;
                                        self.best_in_p[q] = p as u16;
                                    }
                                }
                            }
                        }

                        if b_id != NONE {
                            let b_slot = self.nodes_b[b_id as usize];
                            if b_slot.min_dist < best {
                                let b_lo = b_slot.dist_off as usize;
                                let mut best_improved = false;
                                for q in 0..d {
                                    let of = self.out_f[q];
                                    let db = self.dist_b[b_lo + q];
                                    if of < best && db < best {
                                        let total = of + db;
                                        if total < best {
                                            best = total;
                                            meet = Some((x_pos, self.best_in_p[q], q as u16));
                                            same_edge_de = None;
                                            best_improved = true;
                                        }
                                    }
                                }
                                if best_improved {
                                    for slot in &mut self.nodes_f {
                                        if slot.counted && slot.min_dist >= best {
                                            slot.counted = false;
                                            active_f -= 1;
                                        }
                                    }
                                }
                            }
                        }

                        if can_push_up && self.out_f.iter().any(|&c| c < best) {
                            let out_f_local = std::mem::take(&mut self.out_f);
                            let best_p_local = std::mem::take(&mut self.best_in_p);
                            let mut e_lo = cnode.entry_lo as usize;
                            for arc in &mut hot_cache.arcs[cnode.arc_lo as usize..cnode.arc_hi as usize] {
                                let e_hi = arc.entry_hi as usize;
                                if bwd_done && arc.y_pos < min_b_pos {
                                    e_lo = e_hi;
                                    continue;
                                }
                                let mut y_id_cache: Option<usize> = None;
                                for e in &hot_cache.entries[e_lo..e_hi] {
                                    let a = e.a as usize;
                                    let cand = out_f_local[a] + e.w;
                                    if cand < best {
                                        let y_id = match y_id_cache {
                                            Some(id) => id,
                                            None => {
                                                let Some(id) = self.ensure_fwd_node_v3_cached_deg(arc.y_pos, &mut arc.y_deg, v3) else {
                                                    corrupt = true;
                                                    break;
                                                };
                                                y_id_cache = Some(id);
                                                id
                                            }
                                        };
                                        let b = e.b as usize;
                                        if b >= self.nodes_f[y_id].deg as usize {
                                            corrupt = true;
                                            break;
                                        }
                                        let y_off = self.nodes_f[y_id].off as usize;
                                        if cand < self.dist_f[y_off + b] {
                                            self.dist_f[y_off + b] = cand;
                                            self.parent_f[y_off + b] = FwdParent {
                                                from_rank: x_pos,
                                                w: e.w,
                                                from_in_port: best_p_local[a],
                                                from_out_port: a as u16,
                                                seg_idx: e.seg_rel,
                                            };
                                            let slot = &mut self.nodes_f[y_id];
                                            if cand < slot.min_dist {
                                                slot.min_dist = cand;
                                            }
                                            if !slot.counted {
                                                slot.counted = true;
                                                active_f += 1;
                                            }
                                        }
                                    }
                                }
                                if corrupt {
                                    break;
                                }
                                e_lo = e_hi;
                            }
                            self.out_f = out_f_local;
                            self.best_in_p = best_p_local;
                            if corrupt {
                                break;
                            }
                        }
                        continue;
                    }
                    let Some(rec) = v3.hot_climb_fast(x_pos) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, rec.parent_pos);
                    let can_push_up = higher_bwd_possible && rec.tot_up_entries > 0 && self.nodes_f[f_id].min_dist < best;
                    if b_id == NONE && !can_push_up {
                        continue;
                    }
                    let d = rec.deg;
                    if d != f_deg || (b_id != NONE && self.nodes_b[b_id as usize].deg as usize != d) {
                        corrupt = true;
                        break;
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

                    self.out_f.clear();
                    self.out_f.resize(d, INF);
                    self.best_in_p.clear();
                    self.best_in_p.resize(d, 0);
                    for p in 0..d {
                        let df = self.dist_f[f_lo + p];
                        if df >= best {
                            continue;
                        }
                        let row = &t_star[p * d..(p + 1) * d];
                        for (q, &t) in row.iter().enumerate() {
                            if t.is_nan() || t < 0.0 {
                                corrupt = true;
                                break;
                            }
                            if t < INF {
                                let c = df + t;
                                if c < best && c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                        }
                        if corrupt {
                            break;
                        }
                    }
                    if corrupt {
                        break;
                    }

                    if b_id != NONE {
                        let b_slot = self.nodes_b[b_id as usize];
                        if b_slot.min_dist < best {
                            let b_lo = b_slot.dist_off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_f {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_f -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if can_push_up {
                        let mut active_mask = 0u64;
                        let mut any_active = false;
                        for (a, &c) in self.out_f.iter().enumerate() {
                            if c < best {
                                any_active = true;
                                if a < 64 {
                                    active_mask |= 1u64 << a;
                                }
                            }
                        }
                        if any_active {
                            let out_f_slice = std::mem::take(&mut self.out_f);
                            let min_y = if bwd_done { min_b_pos } else { 0 };
                            let mut sink = FnRelaxSink(|y_id_cache: &mut Option<usize>, y_pos, a, b, w_arc, cand, seg_rel| {
                                let y_id = match *y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let id = self.ensure_fwd_node_v3(y_pos, v3).ok_or(())?;
                                        *y_id_cache = Some(id);
                                        id
                                    }
                                };
                                if b >= self.nodes_f[y_id].deg as usize {
                                    return Err(());
                                }
                                let y_off = self.nodes_f[y_id].off as usize;
                                if cand < self.dist_f[y_off + b] {
                                    self.dist_f[y_off + b] = cand;
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_p[a],
                                        from_out_port: a as u16,
                                        seg_idx: seg_rel as u16,
                                    };
                                    let slot = &mut self.nodes_f[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_f += 1;
                                    }
                                }
                                Ok(())
                            });
                            let ok = rec.scan_arcs_relax::<true, false, usize, ()>(
                                d_param,
                                eval_mode,
                                min_y,
                                &out_f_slice,
                                0.0,
                                best,
                                active_mask,
                                || (),
                                &mut sink,
                            );
                            self.out_f = out_f_slice;
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                } else {
                    let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                        corrupt = true;
                        break;
                    };
                    Self::advance_pair_pos1(&mut chains_f1, x1, cold_rec.parent_pos);
                    let can_push_up = higher_bwd_possible && cold_rec.tot_up_entries > 0 && self.nodes_f[f_id].min_dist < best;
                    if b_id == NONE && !can_push_up {
                        continue;
                    }
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        corrupt = true;
                        break;
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    let d = arcs.len();
                    if d != cold_rec.deg || d != f_deg || (b_id != NONE && self.nodes_b[b_id as usize].deg as usize != d) {
                        corrupt = true;
                        break;
                    }

                    self.out_f.clear();
                    self.out_f.resize(d, INF);
                    self.best_in_p.clear();
                    self.best_in_p.resize(d, 0);
                    for p in 0..d {
                        let df = self.dist_f[f_lo + p];
                        if df >= best {
                            continue;
                        }
                        m.turns_from(arcs[p] ^ 1, &mut self.turns);
                        for (q, &t) in self.turns.iter().enumerate() {
                            if t.is_finite() {
                                let c = df + t;
                                if c < best && c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                        }
                    }
                    for l in cold_rec.loops {
                        let p = l.p as usize;
                        let q = l.q as usize;
                        if p >= d || q >= d {
                            corrupt = true;
                            break;
                        }
                        let df = self.dist_f[f_lo + p];
                        if df < best {
                            let s0 = l.seg_start as usize;
                            let s1 = s0 + usize::from(l.seg_len);
                            let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                            if !lw.is_finite() || lw < 0.0 {
                                corrupt = true;
                                break;
                            }
                            let c = df + lw;
                            if c < best && c < self.out_f[q] {
                                self.out_f[q] = c;
                                self.best_in_p[q] = l.p;
                            }
                        }
                    }
                    if corrupt {
                        break;
                    }

                    if b_id != NONE {
                        let b_slot = self.nodes_b[b_id as usize];
                        if b_slot.min_dist < best {
                            let b_lo = b_slot.dist_off as usize;
                            let mut best_improved = false;
                            for q in 0..d {
                                let of = self.out_f[q];
                                let db = self.dist_b[b_lo + q];
                                if of < best && db < best {
                                    let total = of + db;
                                    if total < best {
                                        best = total;
                                        meet = Some((x_pos, self.best_in_p[q], q as u16));
                                        same_edge_de = None;
                                        best_improved = true;
                                    }
                                }
                            }
                            if best_improved {
                                for slot in &mut self.nodes_f {
                                    if slot.counted && slot.min_dist >= best {
                                        slot.counted = false;
                                        active_f -= 1;
                                    }
                                }
                            }
                        }
                    }

                    if can_push_up {
                        let mut active_mask = 0u64;
                        let mut any_active = false;
                        for (a, &c) in self.out_f.iter().enumerate() {
                            if c < best {
                                any_active = true;
                                if a < 64 {
                                    active_mask |= 1u64 << a;
                                }
                            }
                        }
                        if any_active {
                            let ok = cold_rec.scan_arcs_filtered::<true, true, (u32, Option<usize>), ()>(
                                d_param,
                                eval_mode,
                                active_mask,
                                || (),
                                |y_pos| if bwd_done && y_pos < min_b_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                    if a >= d {
                                        return Err(());
                                    }
                                    let cand = self.out_f[a] + w_arc;
                                    if cand >= best {
                                        return Ok(());
                                    }
                                    let y_id = match *y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let deg_y = v3.record_deg(y_pos).ok_or(())?;
                                            let id = self.ensure_fwd_node_v2(y_pos, deg_y);
                                            *y_id_cache = Some(id);
                                            id
                                        }
                                    };
                                    if b >= self.nodes_f[y_id].deg as usize {
                                        return Err(());
                                    }
                                    let y_off = self.nodes_f[y_id].off as usize;
                                    if cand < self.dist_f[y_off + b] {
                                        self.dist_f[y_off + b] = cand;
                                        self.parent_f[y_off + b] = FwdParent {
                                            from_rank: x_pos,
                                            w: w_arc,
                                            from_in_port: self.best_in_p[a],
                                            from_out_port: a as u16,
                                            seg_idx: seg_rel as u16,
                                        };
                                        let slot = &mut self.nodes_f[y_id];
                                        if cand < slot.min_dist {
                                            slot.min_dist = cand;
                                        }
                                        if !slot.counted {
                                            slot.counted = true;
                                            active_f += 1;
                                        }
                                    }
                                    Ok(())
                                },
                            );
                            if ok.is_err() {
                                corrupt = true;
                                break;
                            }
                        }
                    }
                }
            }

            if corrupt {
                *cell = MatrixCell::Fallback(Outcome::UnpackFallback);
                continue;
            }
            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, dst, de, best);
                continue;
            }
            let Some((meet_pos, meet_in, meet_out)) = meet else {
                *cell = MatrixCell::Unreachable;
                continue;
            };

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].off as usize
            });

            self.bwd_chain.clear();
            let mut cur_p = meet_pos;
            let mut cur_out = meet_out;
            let end_de = loop {
                let id = self.slot_b.get(cur_p) as usize;
                let off = self.nodes_b[id].dist_off as usize;
                let p = self.parent_b[off + cur_out as usize];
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

            *cell = unpack_and_verify_v3(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst,
                    start_de,
                    end_de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        self.cold_climb_v3 = cold_buf;
        self.hot_t_star = hot_t_star;
        if !self.v3_batch_active {
            hot_cache.clear();
        }
        self.v3_hot_cache = hot_cache;
        drop(work);
        Ok(settled)
    }
}
