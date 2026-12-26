//! Lazy incremental shared-forward-climb Turn-Table CCH for `1 × N` matrix queries.

use super::super::prefetch::{PrefetchScratch, prefetch_climb, prefetch_climb_v2, prefetch_climb_v3};
use super::super::query::{BwdParent, FwdParent, Outcome, ShortcutStep};
use super::super::unpack::{UnpackCache, UnpackCtx, UnpackCtxV2, UnpackCtxV3};
use super::super::v2::{ColdClimbBuf, V2Data};
use super::super::v3::{ColdClimbBufV3, V3Data, eval_entry_at};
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
            unpack_cache: UnpackCache::default(),
            des: Vec::new(),
            prefetch: PrefetchScratch::default(),
        }
    }
}

impl SharedForwardQuery {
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
            + self.unpack_cache.bytes()
            + self.des.capacity() * 4
            + self.prefetch.bytes()
    }

    pub fn trim(&mut self) {
        self.unpack_cache.reset();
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
                            if t.is_finite() {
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
            let Some(rec) = v3.hot_climb(x_pos) else {
                return Ok(false);
            };
            Self::advance_pair_pos1(&mut self.chains_f, x1, rec.parent_pos);
            let d = rec.deg;
            if d != f_deg {
                return Ok(false);
            }
            let t_star: &[f32] = if rec.has_loops() {
                rec.eval_loop_matrix_at(d_param, hot_t_star);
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
            if rec.tot_up_entries > 0 && min_out < max_cost {
                let ok = rec.scan_arcs_at::<true, (u32, Option<usize>), ()>(
                    d_param,
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if a >= d || !w_arc.is_finite() || w_arc < 0.0 {
                            return Err(());
                        }
                        let of = self.out_f[f_lo + a];
                        if of >= max_cost {
                            return Ok(());
                        }
                        let cand = of + w_arc;
                        if !(cand.is_finite() && cand >= 0.0 && cand < max_cost) {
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
                    let (lw, _) = eval_entry_at(&cold_rec.loop_segs[s0..s1], d_param);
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
            for q in 0..d {
                let c = self.out_f[f_lo + q];
                if c < min_out {
                    min_out = c;
                }
            }
            self.nodes_f[f_id].min_out = min_out;
            if cold_rec.tot_up_entries > 0 && min_out < max_cost {
                let ok = cold_rec.scan_arcs_at::<true, (u32, Option<usize>), ()>(
                    d_param,
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if a >= d || !w_arc.is_finite() || w_arc < 0.0 {
                            return Err(());
                        }
                        let of = self.out_f[f_lo + a];
                        if of >= max_cost {
                            return Ok(());
                        }
                        let cand = of + w_arc;
                        if !(cand.is_finite() && cand >= 0.0 && cand < max_cost) {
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
            let Some(rec) = v3.hot_climb(x_pos) else {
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
                rec.eval_loop_matrix_at(d_param, hot_t_star);
                hot_t_star
            } else {
                rec.t_raw
            };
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
                        return Ok(false);
                    }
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
                let ok = rec.scan_arcs_at::<false, (u32, Option<usize>), ()>(
                    d_param,
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if b >= d || !w_arc.is_finite() || w_arc < 0.0 {
                            return Err(());
                        }
                        let ib = self.in_b[b];
                        if ib >= max_cost {
                            return Ok(());
                        }
                        let cand = w_arc + ib;
                        if !(cand.is_finite() && cand >= 0.0 && cand < max_cost) {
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
                    let (lw, _) = eval_entry_at(&cold_rec.loop_segs[s0..s1], d_param);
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
            if self.in_b.iter().any(|&c| c < max_cost) {
                let ok = cold_rec.scan_arcs_at::<false, (u32, Option<usize>), ()>(
                    d_param,
                    |y_pos| Some((y_pos, None)),
                    |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                        if b >= d || !w_arc.is_finite() || w_arc < 0.0 {
                            return Err(());
                        }
                        let ib = self.in_b[b];
                        if ib >= max_cost {
                            return Ok(());
                        }
                        let cand = w_arc + ib;
                        if !(cand.is_finite() && cand >= 0.0 && cand < max_cost) {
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
                    let Some(par) = v3.record_parent_pos(x_pos) else {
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
                    return Err(reason);
                }
                settled += 1;
                let b_lo = self.nodes_b[b_id].dist_off as usize;
                let b_deg = self.nodes_b[b_id].deg as usize;
                let higher_fwd_possible = self.next_fwd_pos1() != 0 || x_pos > self.min_fwd_pos;
                let fwd_done = self.next_fwd_pos1() == 0;
                let min_f_pos = self.min_fwd_pos;

                if v3.is_hot(x_pos) {
                    let Some(rec) = v3.hot_climb(x_pos) else {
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
                            rec.eval_loop_matrix_at(d_param, &mut hot_t_star);
                            &hot_t_star
                        } else {
                            rec.t_raw
                        };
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
                                    corrupt = true;
                                    break;
                                }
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
                            if corrupt {
                                break;
                            }
                            self.in_b[p] = best_p;
                            self.best_out_q[p] = best_q;
                        }
                        if corrupt {
                            break;
                        }
                        if self.in_b.iter().any(|&c| c < best) {
                            let ok = rec.scan_arcs_at::<false, (u32, Option<usize>), ()>(
                                d_param,
                                |y_pos| if fwd_done && y_pos < min_f_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                    if b >= d || !w_arc.is_finite() || w_arc < 0.0 {
                                        return Err(());
                                    }
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        return Ok(());
                                    }
                                    let cand = w_arc + ib;
                                    if !(cand.is_finite() && cand >= 0.0 && cand < best) {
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
                                let (lw, _) = eval_entry_at(&cold_rec.loop_segs[s0..s1], d_param);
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
                        if self.in_b.iter().any(|&c| c < best) {
                            let ok = cold_rec.scan_arcs_at::<false, (u32, Option<usize>), ()>(
                                d_param,
                                |y_pos| if fwd_done && y_pos < min_f_pos { None } else { Some((y_pos, None)) },
                                |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                    if b >= d || !w_arc.is_finite() || w_arc < 0.0 {
                                        return Err(());
                                    }
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        return Ok(());
                                    }
                                    let cand = w_arc + ib;
                                    if !(cand.is_finite() && cand >= 0.0 && cand < best) {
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
                    let Some(par) = v3.record_parent_pos(x_pos) else {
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
                    let Some(rec) = v3.hot_climb(x_pos) else {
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
                        rec.eval_loop_matrix_at(d_param, &mut hot_t_star);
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
                            if t.is_finite() {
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
                        let ok = rec.scan_arcs_at::<true, (u32, Option<usize>), ()>(
                            d_param,
                            |y_pos| if bwd_done && y_pos < min_b_pos { None } else { Some((y_pos, None)) },
                            |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                if a >= d || !w_arc.is_finite() || w_arc < 0.0 {
                                    return Err(());
                                }
                                let of = self.out_f[a];
                                if of >= best {
                                    return Ok(());
                                }
                                let cand = of + w_arc;
                                if !(cand.is_finite() && cand >= 0.0 && cand < best) {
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
                            let (lw, _) = eval_entry_at(&cold_rec.loop_segs[s0..s1], d_param);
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

                    if can_push_up && self.out_f.iter().any(|&c| c < best) {
                        let ok = cold_rec.scan_arcs_at::<true, (u32, Option<usize>), ()>(
                            d_param,
                            |y_pos| if bwd_done && y_pos < min_b_pos { None } else { Some((y_pos, None)) },
                            |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                                if a >= d || !w_arc.is_finite() || w_arc < 0.0 {
                                    return Err(());
                                }
                                let of = self.out_f[a];
                                if of >= best {
                                    return Ok(());
                                }
                                let cand = of + w_arc;
                                if !(cand.is_finite() && cand >= 0.0 && cand < best) {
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
        drop(work);
        Ok(settled)
    }
}
