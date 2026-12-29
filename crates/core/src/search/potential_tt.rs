//! Port-level Turn-Table CCH potentials (`SWTTCH02` and pinned-exact `SWTTCH03`)
//! for modified-route A* searches (overlays, `newRider`, `car-no-highways`,
//! `car+avoidTolls`, heading constraints, via-ban fallbacks, and `alternatives`
//! Phase 2).
//!
//! Once per leg, `prepare_bounded` climbs start and finish seeds up the
//! elimination tree in descending `pos` order under an exact cost cutoff
//! `T = mu * scale + extra`, recording `bwd_out[w, q]` for every ancestor `w`
//! with `min_q bwd_out[w, q] < T`. Then `get_in` evaluates `pot_in[x, p]`
//! lazily top-down along the elimination-tree parent chain:
//!
//! ```text
//! pot_out[x, a] = min(bwd_out[x, a], min_{(x,a)->(y,b)} (w_up + pot_in[y, b]))
//! pot_in[x, p]  = min_q (T*_x[p, q] + pot_out[x, q])
//! ```
//!
//! Hot nodes apply their zero-copy `T*_x` matrix directly; cold nodes apply
//! the admissible lower bound `T*_x[p, q] >= 0` (`q != p`) and
//! `T*_x[p, p] >= min(u_turn, loop(p, p))` without per-junction graph turn
//! queries. All state lives in `Pages<u32>` + `O(touched)` arenas and `trim()`
//! releases idle allocations back to a compact baseline on any graph size.

use super::Pages;
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::hierarchy::rank_map::CompactRankMap;
use crate::hierarchy::turn_table::v2::{ColdClimbBuf, ColdClimbView, HotClimbView, V2Data};
use crate::hierarchy::turn_table::v3::format::{ColdClimbBufV3, ColdClimbViewV3, EvalMode, HotClimbFastV3, V3Data, eval_entry_mode};
use crate::hierarchy::turn_table::{LoopEntry, TurnTable, TurnTableRepr};
use crate::search::SearchControl;

/// Conservative downward scale on port-level Turn-Table CCH potentials to absorb
/// nearest-`f32` shortcut rounding in `SWTTCH02`/`SWTTCH03` and left-to-right
/// `f32` path accumulation drift in A* over long routes.
pub(crate) const TT_LOWER_BOUND_SCALE: f32 = 1.0 - 2e-4;

const TT_POT_MAX_BYTES_KEPT: usize = 512 * 1024;
const ABOVE_LIMIT_SENTINEL: u32 = u32::MAX - 1;
const POT_OVERFLOW_BIT: u32 = 1 << 31;
const POT_DEG_SHIFT: u32 = 27;
const POT_DEG_MASK: u32 = 0x0F;
const POT_OFF_MASK: u32 = (1 << POT_DEG_SHIFT) - 1;

/// Resolved dominating Turn-Table CCH source for TT-Potential A*.
pub(crate) struct TtPotentialSource<'a, 'g> {
    pub(crate) tt: &'a TurnTable,
    pub(crate) base_m: &'a Metric<'g>,
    pub(crate) d_param: f32,
}

/// Fail-closed eligibility gate for Turn-Table CCH potentials.
///
/// Accepts ONLY `SWTTCH02` or pinned-exact `SWTTCH03` tables with strict
/// monotone `λ == 1` domination (`m.turn_table` or `exact_dominance`-certified
/// `m.certifying_turn_table`), public-only access, unsided, non-alleycat,
/// nonnegative turns, and static car turn costs (`car_turn_per_km == 0`).
pub(crate) fn resolve_source<'a, 'g>(
    m: &'a Metric<'g>,
    allow_tt_potential: bool,
    disable_turn_tables: bool,
    disable_tt_potential: bool,
) -> Option<TtPotentialSource<'a, 'g>> {
    if disable_turn_tables || disable_tt_potential || !allow_tt_potential || m.sided() || m.p.alleycat || !m.nonnegative_turns() {
        return None;
    }
    if m.is_car() {
        if !m.p.car_turn_per_km.is_finite() || m.p.car_turn_per_km != 0.0 || !crate::car::knobs().nonnegative() {
            return None;
        }
    } else if m.rider_view().is_some_and(|v| v.is_everywhere() || !v.areas().is_empty()) {
        return None;
    }
    let (tt, base_m, d_param) = if let Some(tt) = m.turn_table.as_deref() {
        (tt, m, m.p.distance_influence)
    } else {
        let cert = m.certifying_turn_table.as_deref()?;
        crate::cost::exact_dominance(&cert.base.p, &m.p)?;
        (&*cert.table, &cert.base, cert.base.p.distance_influence)
    };
    match &tt.repr {
        TurnTableRepr::V2(_) => Some(TtPotentialSource { tt, base_m, d_param }),
        TurnTableRepr::V3(v3) if !m.is_car() && v3.spec().is_pinned_exact(d_param) => Some(TtPotentialSource { tt, base_m, d_param }),
        TurnTableRepr::V1(_) | TurnTableRepr::V3(_) => None,
    }
}

/// Cost-model dispatch between TT-Potential A* and `SWWGHT04`.
///
/// Always picks TT-Potential when `SWWGHT04` lacks an exact own-`distance_influence`
/// split-turn file (e.g. `SWTTCH03` pinned retry rungs `d = 400..6400`, or graphs
/// without a matching `.w`). When an exact same-base `.w` is already loaded, only
/// picks TT-Potential on non-short localized bike-crossing queries (`safer`
/// overlays/headings/via-bans) where exact turn/crossing bounds outweigh per-state
/// lookup cost and `prepare_bounded` overhead.
pub(crate) fn should_use_tt_potential(m: &Metric<'_>, prefer_tt_on_exact_sw: bool, straight_m: f64) -> bool {
    let sw_has_pot = m.bounded_by_potential() && m.potential.is_some();
    if sw_has_pot && straight_m < 2_000.0 {
        return false;
    }
    let sw_exact_same_base = sw_has_pot && m.potential.as_ref().is_some_and(|e| e.divide <= 1.0 && e.per_m == 0.0 && e.blend.is_none());
    !sw_exact_same_base || (prefer_tt_on_exact_sw && !m.is_car() && m.turn_table.is_some() && !m.p.foot && m.p.bike_crossings && straight_m >= 5_000.0)
}

#[derive(Clone, Copy)]
enum TableRef<'a> {
    V2(&'a V2Data),
    V3 { v3: &'a V3Data, d: f32, mode: EvalMode },
}

enum NodeRec<'a> {
    V2Hot(HotClimbView<'a>),
    V2Cold(ColdClimbView<'a>),
    V3Hot { rec: HotClimbFastV3<'a>, d: f32, mode: EvalMode },
    V3Cold { rec: ColdClimbViewV3<'a>, d: f32, mode: EvalMode },
}

enum TurnData<'a> {
    Hot(&'a [f32]),
    Cold(&'a [LoopEntry]),
}

impl<'a> TableRef<'a> {
    #[inline]
    fn from_source(src: &TtPotentialSource<'a, '_>) -> Option<Self> {
        match &src.tt.repr {
            TurnTableRepr::V2(v2) => Some(Self::V2(v2)),
            TurnTableRepr::V3(v3) if v3.spec().is_pinned_exact(src.d_param) => Some(Self::V3 {
                v3,
                d: src.d_param,
                mode: v3.eval_mode(src.d_param),
            }),
            TurnTableRepr::V1(_) | TurnTableRepr::V3(_) => None,
        }
    }

    #[inline(always)]
    fn rank_to_pos(self, r: u32) -> Option<u32> {
        match self {
            Self::V2(v2) => ((r as usize) < v2.n).then(|| v2.rank_to_pos(r)),
            Self::V3 { v3, .. } => v3.rank_to_pos_checked(r),
        }
    }

    #[inline(always)]
    fn record_deg(self, pos: u32) -> Option<usize> {
        match self {
            Self::V2(v2) => v2.record_deg(pos),
            Self::V3 { v3, .. } => v3.record_deg(pos),
        }
    }

    #[inline(always)]
    fn record_parent_pos(self, pos: u32) -> Option<u32> {
        match self {
            Self::V2(v2) => v2.record_parent_pos(pos),
            Self::V3 { v3, .. } => v3.record_parent_pos(pos),
        }
    }

    #[inline]
    fn decode<'b>(self, pos: u32, cold: &'b mut ColdBufs) -> Option<NodeRec<'b>>
    where
        'a: 'b,
    {
        match self {
            Self::V2(v2) => {
                if v2.is_hot(pos) {
                    v2.hot_climb(pos).map(NodeRec::V2Hot)
                } else {
                    v2.cold_climb(pos, &mut cold.v2).map(NodeRec::V2Cold)
                }
            }
            Self::V3 { v3, d, mode } => {
                if v3.is_hot(pos) {
                    v3.hot_climb_fast(pos).map(|rec| NodeRec::V3Hot { rec, d, mode })
                } else {
                    v3.cold_climb(pos, &mut cold.v3).map(|rec| NodeRec::V3Cold { rec, d, mode })
                }
            }
        }
    }
}

impl<'a> NodeRec<'a> {
    #[inline(always)]
    fn meta(&self) -> (usize, u32, usize, usize) {
        match self {
            Self::V2Hot(r) => (r.deg, r.parent_pos, r.tot_up, r.tot_dn),
            Self::V2Cold(r) => (r.deg, r.parent_pos, r.tot_up, r.tot_dn),
            Self::V3Hot { rec, .. } => (rec.deg, rec.parent_pos, rec.tot_up_entries, rec.tot_dn_entries),
            Self::V3Cold { rec, .. } => (rec.deg, rec.parent_pos, rec.tot_up_entries, rec.tot_dn_entries),
        }
    }

    #[inline]
    fn turns<'b>(&'a self, hot_buf: &'b mut Vec<f32>, loop_buf: &'b mut Vec<LoopEntry>) -> Option<TurnData<'b>>
    where
        'a: 'b,
    {
        match self {
            Self::V2Hot(r) => Some(TurnData::Hot(r.t_star)),
            Self::V2Cold(r) => Some(TurnData::Cold(r.loops)),
            Self::V3Hot { rec, d, mode } => Some(TurnData::Hot(if rec.has_loops() {
                rec.eval_loop_matrix_mode(*d, *mode, hot_buf).then_some(hot_buf.as_slice())?
            } else {
                rec.t_raw
            })),
            Self::V3Cold { rec, d, mode } => {
                loop_buf.clear();
                for l in rec.loops {
                    let s0 = l.seg_start as usize;
                    let (w, _) = eval_entry_mode(rec.loop_segs.get(s0..s0 + usize::from(l.seg_len))?, *d, *mode);
                    if !w.is_finite() || w < 0.0 {
                        return None;
                    }
                    loop_buf.push(LoopEntry { p: l.p, q: l.q, w });
                }
                Some(TurnData::Cold(loop_buf.as_slice()))
            }
        }
    }

    #[inline(always)]
    fn scan_arcs<const UP: bool, const MASK: bool, S>(
        &self,
        active_mask: u64,
        init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, f32) -> Result<(), ()>,
    ) -> Result<(), ()> {
        match self {
            Self::V2Hot(r) => r.scan_arcs::<UP, S, ()>(init_arc, |s, _, a, b, w| on_entry(s, a, b, w)),
            Self::V2Cold(r) => r.scan_arcs::<UP, S, ()>(init_arc, |s, _, a, b, w| on_entry(s, a, b, w)),
            Self::V3Hot { rec, d, mode } => {
                rec.scan_arcs_filtered::<UP, MASK, S, ()>(*d, *mode, active_mask, || (), init_arc, |s, a, b, w, _, _| on_entry(s, a, b, w))
            }
            Self::V3Cold { rec, d, mode } => {
                rec.scan_arcs_filtered::<UP, MASK, S, ()>(*d, *mode, active_mask, || (), init_arc, |s, a, b, w, _, _| on_entry(s, a, b, w))
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ClimbSlot {
    pos: u32,
    dist_off: u32,
    min_dist: f32,
    deg: u16,
    counted: bool,
}

#[derive(Default)]
struct ClimbDir {
    slot: CompactRankMap,
    nodes: Vec<ClimbSlot>,
    dist: Vec<f32>,
}

impl ClimbDir {
    fn clear(&mut self) {
        self.slot.clear();
        self.nodes.clear();
        self.dist.clear();
    }

    fn trim(&mut self) {
        self.clear();
        self.slot.trim();
        if self.nodes.capacity() > 1024 {
            self.nodes.shrink_to(1024);
        }
        if self.dist.capacity() > 4096 {
            self.dist.shrink_to(4096);
        }
    }

    fn bytes(&self) -> usize {
        self.slot.bytes() + self.nodes.capacity() * std::mem::size_of::<ClimbSlot>() + self.dist.capacity() * 4
    }

    #[inline(always)]
    fn ensure(&mut self, pos: u32, deg: usize) -> (usize, usize) {
        let ex = self.slot.get(pos);
        if ex != NONE {
            return (ex as usize, self.nodes[ex as usize].dist_off as usize);
        }
        let (id, dist_off) = (self.nodes.len(), self.dist.len() as u32);
        self.slot.insert(pos, id as u32);
        self.nodes.push(ClimbSlot {
            pos,
            dist_off,
            min_dist: INF,
            deg: deg as u16,
            counted: false,
        });
        self.dist.resize(self.dist.len() + deg, INF);
        (id, dist_off as usize)
    }

    #[inline(always)]
    fn relax(&mut self, (id, off): (usize, usize), port: usize, cand: f32, active: &mut usize) {
        if cand < self.dist[off + port] {
            self.dist[off + port] = cand;
            let node = &mut self.nodes[id];
            node.min_dist = node.min_dist.min(cand);
            if !node.counted {
                node.counted = true;
                *active += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed(&mut self, g: &Graph, rank: &[u32], tbl: TableRef<'_>, v: u32, match_arc: u32, cost: f32, active: &mut usize) -> Option<u32> {
        let arcs = g.out_arcs(v);
        let Some(port) = arcs.iter().position(|&a| a == match_arc) else {
            return Some(0);
        };
        let pos = rank.get(v as usize).copied().and_then(|r| tbl.rank_to_pos(r))?;
        let slot = self.ensure(pos, arcs.len());
        self.relax(slot, port, cost, active);
        Some(pos + 1)
    }

    #[inline(always)]
    fn take_active(&mut self, id: u32, limit: f32, active: &mut usize) -> (bool, usize, usize) {
        if id == NONE {
            return (false, 0, 0);
        }
        let s = &mut self.nodes[id as usize];
        let (lo, deg) = (s.dist_off as usize, s.deg as usize);
        let was = s.counted && {
            s.counted = false;
            *active -= 1;
            s.min_dist < limit
        };
        (was, lo, deg)
    }

    fn relax_arcs<const UP: bool>(&mut self, rec: &NodeRec<'_>, tbl: TableRef<'_>, vals: &[f32], limit: f32, active: &mut usize) -> Option<()> {
        let (mut any, mut mask) = (false, 0u64);
        for (i, &c) in vals.iter().enumerate() {
            if c < limit {
                any = true;
                if i < 64 {
                    mask |= 1u64 << i;
                }
            }
        }
        if !any {
            return Some(());
        }
        let mut step = |&mut (y, ref mut ys): &mut (u32, Option<(usize, usize)>), a: usize, b: usize, w: f32| -> Result<(), ()> {
            let (src_p, dst_p) = if UP { (a, b) } else { (b, a) };
            if src_p >= vals.len() || !w.is_finite() || w < 0.0 {
                return Err(());
            }
            let cand = vals[src_p] + w;
            if cand >= limit {
                return Ok(());
            }
            let s = match *ys {
                Some(s) => s,
                None => {
                    let ex = self.slot.get(y);
                    let s = if ex != NONE {
                        (ex as usize, self.nodes[ex as usize].dist_off as usize)
                    } else {
                        self.ensure(y, tbl.record_deg(y).ok_or(())?)
                    };
                    *ys = Some(s);
                    s
                }
            };
            if dst_p >= self.nodes[s.0].deg as usize {
                return Err(());
            }
            self.relax(s, dst_p, cand, active);
            Ok(())
        };
        if vals.len() <= 64 {
            rec.scan_arcs::<UP, true, _>(mask, |y| Some((y, None)), &mut step).ok()
        } else {
            rec.scan_arcs::<UP, false, _>(0, |y| Some((y, None)), &mut step).ok()
        }
    }

    fn prune_active(&mut self, active: &mut usize, limit: f32) {
        for node in &mut self.nodes {
            if node.counted && node.min_dist >= limit {
                node.counted = false;
                *active -= 1;
            }
        }
    }
}

#[derive(Default)]
struct ColdBufs {
    v2: ColdClimbBuf,
    v3: ColdClimbBufV3,
}

#[derive(Default)]
struct WorkBufs {
    chain: Vec<u32>,
    pot_out: Vec<f32>,
    work: Vec<f32>,
    hot_t_star: Vec<f32>,
    cold_loops: Vec<LoopEntry>,
}

impl WorkBufs {
    fn bytes(&self) -> usize {
        (self.chain.capacity() + self.pot_out.capacity() + self.work.capacity() + self.hot_t_star.capacity()) * 4
            + self.cold_loops.capacity() * std::mem::size_of::<LoopEntry>()
    }
}

/// Reusable scratch space for Turn-Table CCH potentials (lives inside `Search`).
pub struct Query {
    bwd: ClimbDir,
    fwd: ClimbDir,
    pot_pages: Pages<u32>,
    node_pages: Pages<u32>,
    pot_vals: Vec<f32>,
    pot_overflow: Vec<(u32, u16)>,
    cold: ColdBufs,
    work: WorkBufs,
    cutoff: f32,
    min_bwd_pos: u32,
    /// Number of hierarchy nodes evaluated by `get_in` in the last leg.
    pub evaluated: usize,
    /// Number of elimination-tree ancestors touched by `prepare` in the last leg.
    pub ancestors: usize,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            bwd: ClimbDir::default(),
            fwd: ClimbDir::default(),
            pot_pages: Pages::new(0, NONE),
            node_pages: Pages::new(0, NONE),
            pot_vals: Vec::new(),
            pot_overflow: Vec::new(),
            cold: ColdBufs::default(),
            work: WorkBufs::default(),
            cutoff: INF,
            min_bwd_pos: NONE,
            evaluated: 0,
            ancestors: 0,
        }
    }
}

impl Query {
    pub fn bytes(&self) -> usize {
        self.bwd.bytes()
            + self.fwd.bytes()
            + self.pot_pages.bytes()
            + self.node_pages.bytes()
            + self.pot_vals.capacity() * 4
            + self.pot_overflow.capacity() * std::mem::size_of::<(u32, u16)>()
            + self.cold.v2.bytes()
            + self.cold.v3.bytes()
            + self.work.bytes()
    }

    pub fn trim(&mut self) {
        self.bwd.trim();
        self.fwd.trim();
        self.pot_vals.clear();
        self.pot_overflow.clear();
        if self.bytes() > TT_POT_MAX_BYTES_KEPT {
            self.pot_pages.release();
            self.node_pages.release();
            self.pot_vals = Vec::new();
            self.pot_overflow = Vec::new();
            self.cold = ColdBufs::default();
            self.work = WorkBufs::default();
        }
    }

    #[inline]
    pub(crate) fn cutoff(&self) -> f32 {
        self.cutoff
    }

    fn reset_leg(&mut self, n: usize) {
        self.bwd.clear();
        self.fwd.clear();
        self.pot_pages.ensure(n);
        self.pot_pages.reset();
        self.node_pages.ensure(n);
        self.node_pages.reset();
        self.pot_vals.clear();
        self.pot_overflow.clear();
        self.cutoff = INF;
        self.min_bwd_pos = NONE;
        self.evaluated = 0;
        self.ancestors = 0;
    }

    #[inline(always)]
    fn pack_pot_ref(&mut self, off: usize, deg: usize) -> u32 {
        if deg <= POT_DEG_MASK as usize && off <= POT_OFF_MASK as usize {
            ((deg as u32) << POT_DEG_SHIFT) | (off as u32)
        } else {
            let idx = self.pot_overflow.len() as u32;
            self.pot_overflow.push((off as u32, deg as u16));
            POT_OVERFLOW_BIT | idx
        }
    }

    #[inline(always)]
    fn lookup_port(&self, g: &Graph, v: u32, de: u32, packed: u32) -> f32 {
        if packed == ABOVE_LIMIT_SENTINEL {
            return self.cutoff;
        }
        let Some(port) = g.out_arcs(v).iter().position(|&a| a == de ^ 1) else {
            return 0.0;
        };
        let (off, deg) = unpack_pot_ref(&self.pot_overflow, packed);
        if port < deg { self.pot_vals[off + port] } else { 0.0 }
    }

    /// Cost-bounded backward + forward climb under `T = mu * scale + extra`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_bounded(
        &mut self,
        src: &TtPotentialSource<'_, '_>,
        g: &Graph,
        src_edge: u32,
        src_allowed: [bool; 2],
        dst_edge: u32,
        dst_seeds: [f32; 2],
        scale: f32,
        extra: f32,
        control: &SearchControl,
    ) -> bool {
        debug_assert!(scale >= 1.0 && extra >= 0.0);
        self.prepare_inner::<true>(src, g, (src_edge, src_allowed, scale, extra), dst_edge, dst_seeds, control)
    }

    /// Unbounded backward climb from `dst_edge`.
    pub(crate) fn prepare_unbounded(
        &mut self,
        src: &TtPotentialSource<'_, '_>,
        g: &Graph,
        dst_edge: u32,
        dst_seeds: [f32; 2],
        control: &SearchControl,
    ) -> bool {
        self.prepare_inner::<false>(src, g, (0, [false, false], 1.0, 0.0), dst_edge, dst_seeds, control)
    }

    fn prepare_inner<const BOUNDED: bool>(
        &mut self,
        src: &TtPotentialSource<'_, '_>,
        g: &Graph,
        (src_edge, src_allowed, scale, extra): (u32, [bool; 2], f32, f32),
        dst_edge: u32,
        dst_seeds: [f32; 2],
        control: &SearchControl,
    ) -> bool {
        let Some(tbl) = TableRef::from_source(src) else { return false };
        let (rank, u_turn) = (&src.tt.topology.rank, src.base_m.p.u_turn);
        self.reset_leg(src.tt.topology.n_states());
        let (mut chains1, mut active_f, mut active_b) = ([0u32; 4], 0usize, 0usize);
        for (i, (de, cost)) in [(dst_edge * 2, dst_seeds[0]), (dst_edge * 2 + 1, dst_seeds[1])].into_iter().enumerate() {
            if cost.is_finite() && cost >= 0.0 {
                let Some(p1) = self.bwd.seed(g, rank, tbl, g.tail(de), de, cost, &mut active_b) else {
                    return false;
                };
                chains1[2 + i] = p1;
            }
        }
        if active_b == 0 {
            return true;
        }
        if BOUNDED {
            for (i, de) in [src_edge * 2, src_edge * 2 + 1].into_iter().enumerate() {
                if src_allowed[i] {
                    let Some(p1) = self.fwd.seed(g, rank, tbl, g.head(de), de ^ 1, 0.0, &mut active_f) else {
                        return false;
                    };
                    chains1[i] = p1;
                }
            }
        }
        advance_chains(&mut chains1, 0, NONE);

        let (mut mu, mut t) = (INF, INF);
        let (mut cold, mut work) = (std::mem::take(&mut self.cold), std::mem::take(&mut self.work));
        let ok = (|| -> Option<()> {
            while active_b > 0 {
                if control.is_cancelled() {
                    return None;
                }
                let max1 = chains1[0].max(chains1[1]).max(chains1[2]).max(chains1[3]);
                if max1 == 0 {
                    break;
                }
                let x_pos = max1 - 1;
                let f_id = if BOUNDED { self.fwd.slot.get(x_pos) } else { NONE };
                let b_id = self.bwd.slot.get(x_pos);
                let (f_active, f_lo, f_deg) = self.fwd.take_active(f_id, mu, &mut active_f);
                let (b_active, b_lo, b_deg) = self.bwd.take_active(b_id, t, &mut active_b);
                if !f_active && !b_active {
                    advance_chains(&mut chains1, max1, tbl.record_parent_pos(x_pos)?);
                    continue;
                }
                let rec = tbl.decode(x_pos, &mut cold)?;
                let (d, parent_pos, tot_up, tot_dn) = rec.meta();
                advance_chains(&mut chains1, max1, parent_pos);
                if (f_active && f_deg != d) || (b_id != NONE && b_deg != d) {
                    return None;
                }
                let turns = rec.turns(&mut work.hot_t_star, &mut work.cold_loops)?;
                if BOUNDED && f_active && apply_turns::<true>(&self.fwd.dist[f_lo..f_lo + d], &turns, d, u_turn, mu, &mut work.work)? {
                    if b_id != NONE {
                        let mut improved = false;
                        for (q, &of) in work.work[..d].iter().enumerate() {
                            if of < mu && of + self.bwd.dist[b_lo + q] < mu {
                                mu = of + self.bwd.dist[b_lo + q];
                                improved = true;
                            }
                        }
                        if improved {
                            t = (mu * scale + extra).min(INF);
                            self.fwd.prune_active(&mut active_f, mu);
                            self.bwd.prune_active(&mut active_b, t);
                        }
                    }
                    if tot_up > 0 {
                        self.fwd.relax_arcs::<true>(&rec, tbl, &work.work[..d], mu, &mut active_f)?;
                    }
                }
                if b_active
                    && self.bwd.nodes[b_id as usize].min_dist < t
                    && tot_dn > 0
                    && apply_turns::<false>(&self.bwd.dist[b_lo..b_lo + d], &turns, d, u_turn, t, &mut work.work)?
                {
                    self.bwd.relax_arcs::<false>(&rec, tbl, &work.work[..d], t, &mut active_b)?;
                }
            }
            Some(())
        })()
        .is_some();
        (self.cold, self.work) = (cold, work);
        if !ok {
            self.cutoff = INF;
            self.min_bwd_pos = NONE;
            return false;
        }
        self.cutoff = if BOUNDED { t } else { INF };
        self.min_bwd_pos = self.bwd.nodes.iter().filter(|n| n.min_dist < self.cutoff).map(|n| n.pos).min().unwrap_or(NONE);
        self.ancestors = self.bwd.nodes.len();
        true
    }

    /// Port-level lower bound on remaining cost from arriving at junction `v`
    /// via physical directed edge `de` (`g.head(de) == v`) to the prepared finish.
    #[inline]
    pub(crate) fn get_in(&mut self, src: &TtPotentialSource<'_, '_>, g: &Graph, v: u32, de: u32) -> f32 {
        if self.min_bwd_pos == NONE {
            return self.cutoff;
        }
        let cached = self.node_pages.get(v);
        if cached != NONE {
            return self.lookup_port(g, v, de, cached);
        }
        self.get_in_miss(src, g, v, de)
    }

    #[cold]
    fn get_in_miss(&mut self, src: &TtPotentialSource<'_, '_>, g: &Graph, v: u32, de: u32) -> f32 {
        let Some(tbl) = TableRef::from_source(src) else { return 0.0 };
        let Some(pos) = src.tt.topology.rank.get(v as usize).copied().and_then(|r| tbl.rank_to_pos(r)) else {
            return 0.0;
        };
        if pos < self.min_bwd_pos {
            self.node_pages.set(v, ABOVE_LIMIT_SENTINEL);
            return self.cutoff;
        }
        let Some(packed) = self.ensure_node(src.base_m.p.u_turn, tbl, pos) else {
            return 0.0;
        };
        self.node_pages.set(v, packed);
        self.lookup_port(g, v, de, packed)
    }

    fn ensure_node(&mut self, u_turn: f32, tbl: TableRef<'_>, pos: u32) -> Option<u32> {
        let existing = self.pot_pages.get(pos);
        if existing != NONE {
            return Some(existing);
        }
        let min_bwd = self.min_bwd_pos;
        let (mut cold, mut work) = (std::mem::take(&mut self.cold), std::mem::take(&mut self.work));
        let ok = (|| -> Option<()> {
            let rec = tbl.decode(pos, &mut cold)?;
            let parent_pos = rec.meta().1;
            if parent_pos == NONE || parent_pos < min_bwd || self.pot_pages.get(parent_pos) != NONE {
                self.evaluated += 1;
                self.fill_decoded_node(u_turn, pos, &rec, &mut work)?;
            } else {
                work.chain.clear();
                work.chain.push(pos);
                let mut cur = parent_pos;
                while cur != NONE && cur >= min_bwd && self.pot_pages.get(cur) == NONE {
                    work.chain.push(cur);
                    cur = tbl.record_parent_pos(cur)?;
                }
                self.evaluated += work.chain.len();
                while let Some(u_pos) = work.chain.pop() {
                    let u_rec = tbl.decode(u_pos, &mut cold)?;
                    self.fill_decoded_node(u_turn, u_pos, &u_rec, &mut work)?;
                }
            }
            Some(())
        })()
        .is_some();
        (self.cold, self.work) = (cold, work);
        ok.then(|| self.pot_pages.get(pos)).filter(|&r| r != NONE)
    }

    fn fill_decoded_node(&mut self, u_turn: f32, u_pos: u32, rec: &NodeRec<'_>, work: &mut WorkBufs) -> Option<()> {
        let (cutoff, min_bwd) = (self.cutoff, self.min_bwd_pos);
        let (d, _, tot_up, _) = rec.meta();
        work.pot_out.clear();
        let b_id = self.bwd.slot.get(u_pos);
        if b_id != NONE {
            let node = self.bwd.nodes[b_id as usize];
            if node.deg as usize != d {
                return None;
            }
            let b_off = node.dist_off as usize;
            work.pot_out.extend(self.bwd.dist[b_off..b_off + d].iter().map(|&c| c.min(cutoff)));
        } else {
            work.pot_out.resize(d, cutoff);
        }
        if tot_up > 0 {
            let (pot_pages, pot_vals, pot_overflow) = (&self.pot_pages, &self.pot_vals, &self.pot_overflow);
            rec.scan_arcs::<true, false, _>(
                0,
                |y_pos| {
                    if y_pos < min_bwd {
                        return None;
                    }
                    let y_packed = pot_pages.get(y_pos);
                    if y_packed == ABOVE_LIMIT_SENTINEL {
                        return None;
                    }
                    Some(if y_packed == NONE {
                        (usize::MAX, 0)
                    } else {
                        unpack_pot_ref(pot_overflow, y_packed)
                    })
                },
                |&mut (y_off, y_deg), a, b, w| {
                    if y_off == usize::MAX || a >= d || b >= y_deg || !w.is_finite() || w < 0.0 {
                        return Err(());
                    }
                    work.pot_out[a] = work.pot_out[a].min(w + pot_vals[y_off + b]);
                    Ok(())
                },
            )
            .ok()?;
        }
        let turns = rec.turns(&mut work.hot_t_star, &mut work.cold_loops)?;
        if !apply_turns::<false>(&work.pot_out, &turns, d, u_turn, cutoff, &mut work.work)? {
            self.pot_pages.set(u_pos, ABOVE_LIMIT_SENTINEL);
            return Some(());
        }
        let off = self.pot_vals.len();
        self.pot_vals.extend_from_slice(&work.work[..d]);
        let packed = self.pack_pot_ref(off, d);
        self.pot_pages.set(u_pos, packed);
        Some(())
    }
}

#[inline(always)]
fn unpack_pot_ref(overflow: &[(u32, u16)], packed: u32) -> (usize, usize) {
    if packed & POT_OVERFLOW_BIT == 0 {
        ((packed & POT_OFF_MASK) as usize, ((packed >> POT_DEG_SHIFT) & POT_DEG_MASK) as usize)
    } else {
        let (off, deg) = overflow[(packed & !POT_OVERFLOW_BIT) as usize];
        (off as usize, deg as usize)
    }
}

#[inline(always)]
fn advance_chains(chains1: &mut [u32; 4], x1: u32, parent_pos: u32) {
    if x1 != 0 {
        let next1 = if parent_pos == NONE { 0 } else { parent_pos + 1 };
        for c in chains1.iter_mut() {
            if *c == x1 {
                *c = next1;
            }
        }
    }
    for i in 1..4 {
        if chains1[i] != 0 && chains1[..i].contains(&chains1[i]) {
            chains1[i] = 0;
        }
    }
}

/// Applies `turns` (exact `T*_u` at hot nodes, admissible `min(u_turn, loop)`
/// U-turn / `0` non-U-turn lower bound at cold nodes) to `src[..d]`, writing
/// port outputs clamped at `limit` into `out[..d]`. Returns `None` on corrupt
/// data, `Some(false)` if every output is `>= limit`, or `Some(true)` otherwise.
fn apply_turns<const FWD: bool>(src: &[f32], turns: &TurnData<'_>, d: usize, u_turn: f32, limit: f32, out: &mut Vec<f32>) -> Option<bool> {
    out.clear();
    out.resize(d, limit);
    match turns {
        TurnData::Hot(t_star) => {
            let mut any = false;
            for p in 0..d {
                if FWD && src[p] >= limit {
                    continue;
                }
                for (q, &t) in t_star[p * d..(p + 1) * d].iter().enumerate() {
                    if t.is_nan() || t < 0.0 {
                        return None;
                    }
                    let (s, o) = if FWD { (p, q) } else { (q, p) };
                    if src[s] < limit {
                        let c = src[s] + t;
                        if c < out[o] {
                            out[o] = c;
                            any = true;
                        }
                    }
                }
            }
            Some(any)
        }
        TurnData::Cold(loops) => {
            let (mut min1, mut arg1, mut min2) = (limit, usize::MAX, limit);
            for (q, &v) in src.iter().enumerate() {
                if v < min1 {
                    (min2, min1, arg1) = (min1, v, q);
                } else if v < min2 {
                    min2 = v;
                }
            }
            if min1 >= limit {
                return Some(false);
            }
            let mut u_arg1 = u_turn;
            for &le in *loops {
                let (p, q) = (le.p as usize, le.q as usize);
                if p >= d || q >= d || !le.w.is_finite() || le.w < 0.0 {
                    return None;
                }
                if p == arg1 && q == arg1 && le.w < u_arg1 {
                    u_arg1 = le.w;
                }
            }
            out.fill(min1);
            out[arg1] = (min1 + u_arg1).min(min2);
            Some(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::car::{CAR_TOLL, CarWay};
    use crate::cost::{CertifyingTurnTable, Overlay, Params};
    use crate::hierarchy::customize::TopologyPrep;
    use crate::hierarchy::turn_table::{
        self, ParametricSpec, StreamOptions, TtFormat, customize_parametric_to_file_with_prep, customize_to_file_with_prep_format,
    };
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order};
    use crate::kinds::{BUSY, N_CAR_BAN, N_SIGNALS, N_TURN_BAN, RoadClass};
    use crate::preferences::{Modifiers, Preferences, finish, start};
    use crate::search::{Snap, portion};
    use crate::test_support::{Network, at};
    use std::cmp::Ordering;
    use std::collections::BinaryHeap;
    use std::sync::{Arc, OnceLock};

    #[derive(Clone, Copy)]
    struct RevEdge(f32, u32);
    impl PartialEq for RevEdge {
        fn eq(&self, o: &Self) -> bool {
            self.0.to_bits() == o.0.to_bits() && self.1 == o.1
        }
    }
    impl Eq for RevEdge {}
    impl PartialOrd for RevEdge {
        fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
            Some(self.cmp(o))
        }
    }
    impl Ord for RevEdge {
        fn cmp(&self, o: &Self) -> Ordering {
            o.0.total_cmp(&self.0).then_with(|| o.1.cmp(&self.1))
        }
    }

    /// Exact backward directed-edge Dijkstra from `dst` under `m` (up to `max_cost`).
    /// `rem[de]` is the exact minimum remaining cost from arriving at `g.head(de)` via `de`
    /// to finishing at `dst` (including the final turn onto `tf`/`tb` and partial target edge).
    fn exact_backward_rem(g: &Graph, m: &Metric, dst: &Snap, max_cost: f32) -> Vec<f32> {
        let n_de = g.n_edges() * 2;
        let mut rem = vec![INF; n_de];
        let mut heap = BinaryHeap::new();
        let eff_w = |de: u32| {
            let w = m.weight(de);
            if m.is_car() && !crate::car::Ends::empty().admits(g, de) { INF } else { w }
        };
        let (tf, tb) = (dst.edge * 2, dst.edge * 2 + 1);
        let seeds = [
            (
                tf,
                if dst.allows(tf) && eff_w(tf).is_finite() {
                    portion(eff_w(tf), dst.frac)
                } else {
                    INF
                },
            ),
            (
                tb,
                if dst.allows(tb) && eff_w(tb).is_finite() {
                    portion(eff_w(tb), 1.0 - dst.frac)
                } else {
                    INF
                },
            ),
        ];
        // Any directed edge `de_prev` arriving at `g.tail(target_de)` can finish by turning onto `target_de`.
        for (t_de, seed_cost) in seeds {
            if !seed_cost.is_finite() {
                continue;
            }
            let u = g.tail(t_de);
            for &out_arc in g.out_arcs(u) {
                let de_prev = out_arc ^ 1;
                if !eff_w(de_prev).is_finite() {
                    continue;
                }
                let t = m.turn(de_prev, t_de);
                if !t.is_finite() {
                    continue;
                }
                let c = t + seed_cost;
                if c < rem[de_prev as usize] && c <= max_cost {
                    rem[de_prev as usize] = c;
                    heap.push(RevEdge(c, de_prev));
                }
            }
        }
        while let Some(RevEdge(d_cur, de_cur)) = heap.pop() {
            if d_cur > rem[de_cur as usize] {
                continue;
            }
            let w_cur = eff_w(de_cur);
            if !w_cur.is_finite() {
                continue;
            }
            let u = g.tail(de_cur);
            for &out_arc in g.out_arcs(u) {
                let de_prev = out_arc ^ 1;
                if !eff_w(de_prev).is_finite() {
                    continue;
                }
                let t = m.turn(de_prev, de_cur);
                if !t.is_finite() {
                    continue;
                }
                let cand = t + w_cur + d_cur;
                if cand < rem[de_prev as usize] && cand <= max_cost {
                    rem[de_prev as usize] = cand;
                    heap.push(RevEdge(cand, de_prev));
                }
            }
        }
        rem
    }

    fn build_rich_test_graph() -> Graph {
        // 5x5 grid (25 nodes, 200m spacing) + 1 dead-end spur node (25)
        let mut pts = Vec::with_capacity(26);
        for r in 0..5 {
            for c in 0..5 {
                pts.push([-90_200_000 + c * 20_000, 38_600_000 + r * 20_000]);
            }
        }
        pts.push([-90_200_000 + 5 * 20_000, 38_600_000 + 2 * 20_000]); // dead-end spur 25
        let mut net = Network::new(&pts);
        // Traffic signals at central intersections
        for &n in &[6usize, 7, 8, 12, 17] {
            net.flags[n] |= N_SIGNALS;
        }
        // Horizontal streets
        let mut car_ways = Vec::new();
        for r in 0..5u32 {
            for c in 0..4u32 {
                let e = net.edge(r * 5 + c, r * 5 + c + 1);
                let mut cw = CarWay {
                    fwd: 40,
                    bwd: 40,
                    flags: 0,
                    _pad: 0,
                };
                if r == 2 {
                    // Busy primary arterial across the middle
                    e.way.road_class = RoadClass::Primary as u8;
                    e.way.level = BUSY;
                    e.way.lanes = 4;
                    e.way.bike_priority = 0.25;
                    e.way.maxspeed_fwd = 55.0;
                    e.way.maxspeed_bwd = 55.0;
                    cw.fwd = 55;
                    cw.bwd = 55;
                } else if r == 0 && c == 1 {
                    // One-way street
                    e.way.bike_speed_bwd = 0.0;
                    cw.bwd = 0;
                } else if r == 4 {
                    // Motorway + toll on top row (for car-no-highways & avoidTolls)
                    e.way.road_class = RoadClass::Motorway as u8;
                    e.way.level = BUSY;
                    e.way.lanes = 4;
                    e.way.bike_speed_fwd = 0.0;
                    e.way.bike_speed_bwd = 0.0;
                    e.way.maxspeed_fwd = 100.0;
                    e.way.maxspeed_bwd = 100.0;
                    cw.fwd = 100;
                    cw.bwd = 100;
                    if c == 2 {
                        cw.flags |= CAR_TOLL;
                    }
                }
                car_ways.push(cw);
            }
        }
        // Vertical streets
        for r in 0..4u32 {
            for c in 0..5u32 {
                let e = net.edge(r * 5 + c, (r + 1) * 5 + c);
                let mut cw = CarWay {
                    fwd: 40,
                    bwd: 40,
                    flags: 0,
                    _pad: 0,
                };
                if c == 2 {
                    e.way.road_class = RoadClass::Secondary as u8;
                    e.way.level = BUSY;
                    e.way.lanes = 2;
                    e.way.bike_priority = 0.5;
                    cw.fwd = 45;
                    cw.bwd = 45;
                }
                car_ways.push(cw);
            }
        }
        // Dead-end spur from node 14 -> 25
        net.edge(14, 25);
        car_ways.push(CarWay {
            fwd: 30,
            bwd: 30,
            flags: 0,
            _pad: 0,
        });
        let mut g = net.build();
        g.car_ways = Box::leak(car_ways.into_boxed_slice());
        // Add a bike turn ban and a car turn ban at node 12
        let arcs12 = g.out_arcs(12).to_vec();
        if arcs12.len() >= 2 {
            let de_in = arcs12[0] ^ 1;
            let de_out = arcs12[1];
            let mut nf = g.node_flags.to_vec();
            nf[12] |= u32::from(N_TURN_BAN | N_CAR_BAN);
            g.node_flags = Box::leak(nf.into_boxed_slice());
            g.turn_bans = Box::leak(vec![[de_in, de_out]].into_boxed_slice());
            g.car_turn_bans = Box::leak(vec![[de_in, de_out]].into_boxed_slice());
        }
        g
    }

    fn build_tables(g: &Graph, tag: &str) -> (Arc<TurnTable>, Arc<TurnTable>, Arc<TurnTable>, Arc<TurnTable>, std::path::PathBuf) {
        let j = Junctions::of(g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 2,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let prep = TopologyPrep::with_order(&h, ord);
        let id = h.id();
        let dir = std::env::temp_dir().join(format!("sw-tt-pot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p_direct = Params::builtin("direct", None).unwrap();
        let p_car = Params::builtin("car", None).unwrap();
        let p_safer = Params::builtin("safer", None).unwrap();
        let spec = ParametricSpec::safer_default();

        let path_v1 = dir.join("direct.v1.tt");
        let prof_direct = turn_table::Profile::of(g, "direct", &p_direct).unwrap();
        customize_to_file_with_prep_format(
            &path_v1,
            g,
            &h,
            &id,
            &prof_direct,
            true,
            TtFormat::V1,
            &prep,
            &serde_json::json!({}),
            None,
            &|| false,
        )
        .unwrap()
        .unwrap();
        let down = Arc::new(h.down());
        let tt_v1 = turn_table::load(&path_v1, g, &id, Arc::clone(&h), Some(down), Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        let path_direct = dir.join("direct.v2.tt");
        customize_to_file_with_prep_format(
            &path_direct,
            g,
            &h,
            &id,
            &prof_direct,
            true,
            TtFormat::V2 { hot_min: 3 },
            &prep,
            &serde_json::json!({}),
            None,
            &|| false,
        )
        .unwrap()
        .unwrap();
        let tt_direct = turn_table::load(&path_direct, g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        let path_car = dir.join("car.v2.tt");
        let prof_car = turn_table::Profile::of(g, "car", &p_car).unwrap();
        customize_to_file_with_prep_format(
            &path_car,
            g,
            &h,
            &id,
            &prof_car,
            true,
            TtFormat::V2 { hot_min: 3 },
            &prep,
            &serde_json::json!({}),
            None,
            &|| false,
        )
        .unwrap()
        .unwrap();
        let tt_car = turn_table::load(&path_car, g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        let path_safer = dir.join("safer.v3.tt");
        let prof_safer = turn_table::Profile::of_parametric(g, "safer-param", &p_safer, spec.clone()).unwrap();
        customize_parametric_to_file_with_prep(
            &path_safer,
            g,
            &id,
            &h,
            &prep,
            &prof_safer,
            &serde_json::json!({}),
            &StreamOptions {
                format: TtFormat::V3 { hot_min: 3, spec },
                ..StreamOptions::default()
            },
        )
        .unwrap()
        .unwrap();
        let tt_safer = turn_table::load(&path_safer, g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
            .unwrap()
            .table;

        (tt_v1, tt_direct, tt_car, tt_safer, dir)
    }

    fn assert_oracle_case(label: &str, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, q_unb: &mut Query, q_bnd: &mut Query) {
        let ts = resolve_source(m, true, false, false).unwrap_or_else(|| panic!("{label}: expected eligible TT source"));
        let (tf, tb) = (dst.edge * 2, dst.edge * 2 + 1);
        let dst_seeds = [
            if dst.allows(tf) && m.weight(tf).is_finite() {
                portion(m.weight(tf), dst.frac)
            } else {
                INF
            },
            if dst.allows(tb) && m.weight(tb).is_finite() {
                portion(m.weight(tb), 1.0 - dst.frac)
            } else {
                INF
            },
        ];
        let (sf, sb) = (src.edge * 2, src.edge * 2 + 1);
        let src_ok = [src.allows(sf) && m.weight(sf).is_finite(), src.allows(sb) && m.weight(sb).is_finite()];
        let ctrl = SearchControl::default();
        assert!(q_unb.prepare_unbounded(&ts, g, dst.edge, dst_seeds, &ctrl), "{label}: prepare_unbounded failed");
        assert!(
            q_bnd.prepare_bounded(&ts, g, src.edge, src_ok, dst.edge, dst_seeds, 1.5, 20.0, &ctrl),
            "{label}: prepare_bounded failed"
        );
        let cutoff = q_bnd.cutoff();
        let rem = exact_backward_rem(g, m, dst, INF);
        for de in 0..(g.n_edges() * 2) as u32 {
            let v = g.head(de);
            let pu = q_unb.get_in(&ts, g, v, de);
            let pb = q_bnd.get_in(&ts, g, v, de);
            let exact = rem[de as usize];
            if exact.is_finite() {
                assert!(
                    pu * TT_LOWER_BOUND_SCALE <= exact + 1e-4,
                    "{label}: UNBOUNDED overestimation at de={de} v={v}: pot={pu} scaled={} > exact={exact}",
                    pu * TT_LOWER_BOUND_SCALE
                );
                assert!(
                    pb * TT_LOWER_BOUND_SCALE <= exact + 1e-4,
                    "{label}: BOUNDED overestimation at de={de} v={v}: pot={pb} scaled={} > exact={exact}",
                    pb * TT_LOWER_BOUND_SCALE
                );
            }
            let expected_bnd = pu.min(cutoff);
            assert!(
                (pb - expected_bnd).abs() <= 1e-3 || (pb.is_infinite() && expected_bnd.is_infinite()),
                "{label}: bounded/unbounded mismatch at de={de}: pb={pb} vs min(pu={pu}, cutoff={cutoff})={expected_bnd}"
            );
        }
    }

    #[test]
    fn admissibility_oracle_v2_and_v3_exhaustive() {
        let g = build_rich_test_graph();
        let (_tt_v1, tt_direct, tt_car, tt_safer, dir) = build_tables(&g, "oracle");
        let p_direct = Params::builtin("direct", None).unwrap();
        let p_car = Params::builtin("car", None).unwrap();
        let p_car_nohw = Params::builtin("car-no-highways", None).unwrap();
        let p_car_notolls = {
            let (m, s, base) = start("car", Some("fastest")).unwrap();
            let p = Preferences::parse(crate::preferences::Mode::from_name(m).unwrap(), "{}").unwrap();
            finish(
                m,
                s,
                &base,
                p,
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params
        };
        let p_safer = Params::builtin("safer", None).unwrap();
        let p_safer_nr = {
            let (m, s, base) = start("bike", Some("safer")).unwrap();
            let p = Preferences::parse(crate::preferences::Mode::from_name(m).unwrap(), "{}").unwrap();
            finish(
                m,
                s,
                &base,
                p,
                Modifiers {
                    new_rider: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params
        };

        let mut q_unb = Query::default();
        let mut q_bnd = Query::default();
        let a = at(&g, 0, 0.35);
        let b = at(&g, 14, 0.65);
        let mut b_hdg0 = b;
        b_hdg0.dir = Some(0);
        let mut b_hdg1 = b;
        b_hdg1.dir = Some(1);
        let mut a_hdg0 = a;
        a_hdg0.dir = Some(0);
        let b_same = at(&g, 0, 0.8);
        let b_spur = at(&g, g.n_edges() as u32 - 1, 0.5);

        // SWTTCH02 direct & car (incl. certifying car-no-highways & car+avoidTolls)
        let m_direct = Metric::lazy(&g, p_direct).with_turn_table(Some(Arc::clone(&tt_direct)));
        assert_oracle_case("direct-v2", &g, &m_direct, &a, &b, &mut q_unb, &mut q_bnd);
        assert_oracle_case("direct-v2-same-edge", &g, &m_direct, &a, &b_same, &mut q_unb, &mut q_bnd);
        assert_oracle_case("direct-v2-spur", &g, &m_direct, &a, &b_spur, &mut q_unb, &mut q_bnd);
        assert_oracle_case("direct-v2-b-hdg0", &g, &m_direct, &a_hdg0, &b_hdg0, &mut q_unb, &mut q_bnd);
        assert_oracle_case("direct-v2-b-hdg1", &g, &m_direct, &a, &b_hdg1, &mut q_unb, &mut q_bnd);

        let m_car = Metric::lazy(&g, p_car.clone()).with_turn_table(Some(Arc::clone(&tt_car)));
        assert_oracle_case("car-v2", &g, &m_car, &a, &b, &mut q_unb, &mut q_bnd);
        assert_oracle_case("car-v2-b-hdg0", &g, &m_car, &a, &b_hdg0, &mut q_unb, &mut q_bnd);

        let m_car_nohw = Metric::lazy(&g, p_car_nohw).with_certifying_turn_table(Some((Arc::clone(&tt_car), p_car.clone())));
        assert_oracle_case("car-nohw-cert-v2", &g, &m_car_nohw, &a, &b, &mut q_unb, &mut q_bnd);
        let m_car_notolls = Metric::lazy(&g, p_car_notolls).with_certifying_turn_table(Some((Arc::clone(&tt_car), p_car)));
        assert_oracle_case("car-notolls-cert-v2", &g, &m_car_notolls, &a, &b, &mut q_unb, &mut q_bnd);

        // Pinned SWTTCH03 safer across all 6 pinned rungs + soft/hard overlays + newRider
        let soft_ov = Arc::new(Overlay::new(vec![(5, 300.0), (10, 500.0), (14, 100.0)]));
        let hard_ov = Arc::new(Overlay::with_blocked(Vec::new(), vec![6, 11]));
        for d in [200.0f32, 400.0, 800.0, 1600.0, 3200.0, 6400.0] {
            let p_d = Params {
                distance_influence: d,
                ..p_safer.clone()
            };
            let m_d = Metric::lazy(&g, p_d.clone()).with_turn_table(Some(Arc::clone(&tt_safer)));
            assert_oracle_case(&format!("safer-v3-d{d}"), &g, &m_d, &a, &b, &mut q_unb, &mut q_bnd);
            let m_soft = m_d.with_overlay(Arc::clone(&soft_ov));
            assert_oracle_case(&format!("safer-v3-soft-d{d}"), &g, &m_soft, &a, &b, &mut q_unb, &mut q_bnd);
            let m_hard = Metric::lazy(&g, p_d.clone())
                .with_turn_table(Some(Arc::clone(&tt_safer)))
                .with_overlay(Arc::clone(&hard_ov));
            assert_oracle_case(&format!("safer-v3-hard-d{d}"), &g, &m_hard, &a, &b, &mut q_unb, &mut q_bnd);

            let p_nr_d = Params {
                distance_influence: d,
                ..p_safer_nr.clone()
            };
            let m_nr = Metric::lazy(&g, p_nr_d).with_certifying_turn_table(Some((Arc::clone(&tt_safer), p_d)));
            assert_oracle_case(&format!("safer-v3-newRider-d{d}"), &g, &m_nr, &a, &b, &mut q_unb, &mut q_bnd);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_source_fail_closed_gates() {
        let g = build_rich_test_graph();
        let (tt_v1, tt_direct, tt_car, tt_safer, dir) = build_tables(&g, "gates");
        let p_direct = Params::builtin("direct", None).unwrap();
        let p_car = Params::builtin("car", None).unwrap();
        let p_safer = Params::builtin("safer", None).unwrap();

        // Valid V2 and pinned V3 accepted
        let m_v2 = Metric::lazy(&g, p_direct.clone()).with_turn_table(Some(Arc::clone(&tt_direct)));
        assert!(resolve_source(&m_v2, true, false, false).is_some());
        assert!(resolve_source(&m_v2, false, false, false).is_none(), "allow_tt_potential=false");
        assert!(resolve_source(&m_v2, true, true, false).is_none(), "disable_turn_tables=true");
        assert!(resolve_source(&m_v2, true, false, true).is_none(), "disable_tt_potential=true");

        // V1 rejected
        let m_v1 = Metric::lazy(&g, p_direct.clone()).with_turn_table(Some(tt_v1));
        assert!(resolve_source(&m_v1, true, false, false).is_none(), "SWTTCH01 V1 must be rejected");

        // Unpinned V3 rejected, pinned V3 accepted
        let m_v3_pin = Metric::lazy(
            &g,
            Params {
                distance_influence: 800.0,
                ..p_safer.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_safer)));
        assert!(resolve_source(&m_v3_pin, true, false, false).is_some(), "pinned V3 d=800 must be accepted");
        let m_v3_unpin = Metric::lazy(
            &g,
            Params {
                distance_influence: 300.0,
                ..p_safer.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_safer)));
        assert!(resolve_source(&m_v3_unpin, true, false, false).is_none(), "unpinned V3 d=300 must be rejected");

        // Sided, alleycat, negative turns rejected
        let m_sided = Metric::lazy(
            &g,
            Params {
                foot: true,
                sides: true,
                ..p_direct.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_direct)));
        assert!(resolve_source(&m_sided, true, false, false).is_none(), "sided must be rejected");
        let m_alley = Metric::lazy(
            &g,
            Params {
                alleycat: true,
                ..p_direct.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_direct)));
        assert!(resolve_source(&m_alley, true, false, false).is_none(), "alleycat must be rejected");
        let m_neg = Metric::lazy(
            &g,
            Params {
                left: -1.0,
                ..p_direct.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_direct)));
        assert!(resolve_source(&m_neg, true, false, false).is_none(), "negative turn must be rejected");

        // Car dynamic turn-per-km rejected, static car accepted
        let m_car_ok = Metric::lazy(&g, p_car.clone()).with_turn_table(Some(Arc::clone(&tt_car)));
        assert!(resolve_source(&m_car_ok, true, false, false).is_some());
        let m_car_dyn = Metric::lazy(
            &g,
            Params {
                car_turn_per_km: 1.0,
                ..p_car.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_car)));
        assert!(resolve_source(&m_car_dyn, true, false, false).is_none(), "car_turn_per_km>0 must be rejected");
        let m_car_nan = Metric::lazy(
            &g,
            Params {
                car_turn_per_km: f32::NAN,
                ..p_car.clone()
            },
        )
        .with_turn_table(Some(Arc::clone(&tt_car)));
        assert!(resolve_source(&m_car_nan, true, false, false).is_none(), "car_turn_per_km=NaN must be rejected");

        // Non-empty rider_view rejected
        let m_priv = Metric::lazy(&g, p_direct.clone())
            .with_turn_table(Some(Arc::clone(&tt_direct)))
            .with_rider_view(crate::rider_ends::View::everywhere());
        assert!(resolve_source(&m_priv, true, false, false).is_none(), "non-empty rider_view must be rejected");

        // Non-dominating certifying table (discount/boost violating exact_dominance) rejected
        let mut p_boost = p_safer.clone();
        p_boost.u_turn = 0.0;
        let mut m_boost = Metric::lazy(&g, p_boost);
        m_boost.certifying_turn_table = Some(Arc::new(CertifyingTurnTable {
            table: Arc::clone(&tt_safer),
            base: Metric::lazy(&g, p_safer),
        }));
        assert!(
            resolve_source(&m_boost, true, false, false).is_none(),
            "discount profile must fail exact_dominance"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_trim_releases_oversized_scratch() {
        let g = build_rich_test_graph();
        let (_tt_v1, tt_direct, _tt_car, _tt_safer, dir) = build_tables(&g, "trim");
        let p_direct = Params::builtin("direct", None).unwrap();
        let m = Metric::lazy(&g, p_direct).with_turn_table(Some(tt_direct));
        let ts = resolve_source(&m, true, false, false).unwrap();
        let b = at(&g, 14, 0.8);
        let (tf, tb) = (b.edge * 2, b.edge * 2 + 1);
        let seeds = [portion(m.weight(tf), b.frac), portion(m.weight(tb), 1.0 - b.frac)];
        let ctrl = SearchControl::default();

        let mut q = Query::default();
        assert!(q.prepare_unbounded(&ts, &g, b.edge, seeds, &ctrl));
        let before: Vec<f32> = (0..(g.n_edges() * 2) as u32).map(|de| q.get_in(&ts, &g, g.head(de), de)).collect();
        // Inflate pot_vals past TT_POT_MAX_BYTES_KEPT to exercise oversized release path
        q.pot_vals.reserve(200_000);
        assert!(q.bytes() > TT_POT_MAX_BYTES_KEPT);
        q.trim();
        assert!(q.bytes() <= TT_POT_MAX_BYTES_KEPT, "trim() must shrink bytes below budget (got {})", q.bytes());

        // Subsequent query must still return exact identical potentials
        assert!(q.prepare_unbounded(&ts, &g, b.edge, seeds, &ctrl));
        let after: Vec<f32> = (0..(g.n_edges() * 2) as u32).map(|de| q.get_in(&ts, &g, g.head(de), de)).collect();
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires local Missouri .swmap stack via SIDEWINDER_BENCH_GRAPH"]
    fn missouri_sampled_admissibility_oracle() {
        let graph_path = std::path::PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH"));
        let hier_path = crate::hierarchy::path_for(&graph_path);
        let g = crate::graph::load(&graph_path).expect("load graph");
        let pool = Arc::new(crate::hierarchy::Pool::load(&hier_path, &g).expect("load pool"));
        let snapper = crate::snap::Snapper::new(&g);

        let build_m = |p: &Params| {
            let tt = pool.turn_table_for(&g, p);
            let cert = if tt.is_none() { pool.certifying_turn_table_for(&g, p) } else { None };
            Metric::lazy(&g, p.clone()).with_turn_table(tt).with_certifying_turn_table(cert)
        };
        let p_safer = Params::builtin("safer", None).unwrap();
        let p_direct = Params::builtin("direct", None).unwrap();
        let p_car = Params::builtin("car", None).unwrap();
        let p_car_nohw = Params::builtin("car-no-highways", None).unwrap();
        let p_safer_nr = {
            let (m, s, base) = start("bike", Some("safer")).unwrap();
            let p = Preferences::parse(crate::preferences::Mode::from_name(m).unwrap(), "{}").unwrap();
            finish(
                m,
                s,
                &base,
                p,
                Modifiers {
                    new_rider: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params
        };

        let samples: &[(&str, [f64; 2], [f64; 2])] = &[
            ("stl", [-90.2615, 38.6442], [-90.1994, 38.6270]),
            ("kc", [-94.5786, 39.0997], [-94.5910, 39.0410]),
            ("columbia", [-92.3341, 38.9517], [-92.3280, 38.9400]),
            ("springfield", [-93.2923, 37.2090], [-93.2750, 37.1950]),
            ("jefferson_city", [-92.1735, 38.5767], [-92.1600, 38.5650]),
        ];

        let mut q_unb = Query::default();
        let mut q_bnd = Query::default();
        let ctrl = SearchControl::default();
        let mut total_checked = 0usize;

        let check_mo = |label: &str, m: &Metric, sa: &Snap, sb: &Snap, max_cost: f32, q_unb: &mut Query, q_bnd: &mut Query, total_checked: &mut usize| {
            let ts = resolve_source(m, true, false, false).unwrap_or_else(|| panic!("{label}: expected eligible source"));
            let (tf, tb) = (sb.edge * 2, sb.edge * 2 + 1);
            let dst_seeds = [
                if sb.allows(tf) && m.weight(tf).is_finite() {
                    portion(m.weight(tf), sb.frac)
                } else {
                    INF
                },
                if sb.allows(tb) && m.weight(tb).is_finite() {
                    portion(m.weight(tb), 1.0 - sb.frac)
                } else {
                    INF
                },
            ];
            let (sf, sb_de) = (sa.edge * 2, sa.edge * 2 + 1);
            let src_ok = [sa.allows(sf) && m.weight(sf).is_finite(), sa.allows(sb_de) && m.weight(sb_de).is_finite()];
            assert!(q_unb.prepare_unbounded(&ts, &g, sb.edge, dst_seeds, &ctrl));
            assert!(q_bnd.prepare_bounded(&ts, &g, sa.edge, src_ok, sb.edge, dst_seeds, 2.0, 200.0, &ctrl));
            let rem = exact_backward_rem(&g, m, sb, max_cost);
            let mut local = 0usize;
            for (de_idx, &exact) in rem.iter().enumerate() {
                if !exact.is_finite() {
                    continue;
                }
                let de = de_idx as u32;
                let v = g.head(de);
                let pu = q_unb.get_in(&ts, &g, v, de);
                let pb = q_bnd.get_in(&ts, &g, v, de);
                assert!(
                    pu * TT_LOWER_BOUND_SCALE <= exact + 1e-3,
                    "{label}: MO unbounded overest de={de}: {pu} -> {} > {exact}",
                    pu * TT_LOWER_BOUND_SCALE
                );
                assert!(
                    pb * TT_LOWER_BOUND_SCALE <= exact + 1e-3,
                    "{label}: MO bounded overest de={de}: {pb} -> {} > {exact}",
                    pb * TT_LOWER_BOUND_SCALE
                );
                local += 1;
            }
            assert!(local > 100, "{label}: expected >100 reached edges, got {local}");
            *total_checked += local;
        };

        for &(city, a_pt, b_pt) in samples {
            for d in [200.0f32, 800.0, 1600.0] {
                let m = build_m(&Params {
                    distance_influence: d,
                    ..p_safer.clone()
                });
                let sa = snapper.snap(&g, &m, a_pt, 500.0).unwrap();
                let sb = snapper.snap(&g, &m, b_pt, 500.0).unwrap();
                let ov = Arc::new(Overlay::new(vec![(sb.edge, 50.0)]));
                let lim = 500.0 + d;
                check_mo(
                    &format!("{city}-safer-d{d}-ov"),
                    &m.with_overlay(ov),
                    &sa,
                    &sb,
                    lim,
                    &mut q_unb,
                    &mut q_bnd,
                    &mut total_checked,
                );
                let m_nr = build_m(&Params {
                    distance_influence: d,
                    ..p_safer_nr.clone()
                });
                check_mo(
                    &format!("{city}-newRider-d{d}"),
                    &m_nr,
                    &sa,
                    &sb,
                    lim,
                    &mut q_unb,
                    &mut q_bnd,
                    &mut total_checked,
                );
            }
            let m_dir = build_m(&p_direct);
            let sa_d = snapper.snap(&g, &m_dir, a_pt, 500.0).unwrap();
            let sb_d = snapper.snap(&g, &m_dir, b_pt, 500.0).unwrap();
            check_mo(
                &format!("{city}-direct"),
                &m_dir,
                &sa_d,
                &sb_d,
                400.0,
                &mut q_unb,
                &mut q_bnd,
                &mut total_checked,
            );

            let m_car = build_m(&p_car);
            let sa_c = snapper.snap(&g, &m_car, a_pt, 500.0).unwrap();
            let mut sb_c = snapper.snap(&g, &m_car, b_pt, 500.0).unwrap();
            sb_c.dir = Some(0);
            if crate::car::Ends::of(&m_car, sa_c.edge, sb_c.edge).is_empty() {
                check_mo(
                    &format!("{city}-car-hdg0"),
                    &m_car,
                    &sa_c,
                    &sb_c,
                    250.0,
                    &mut q_unb,
                    &mut q_bnd,
                    &mut total_checked,
                );
                let m_nohw = build_m(&p_car_nohw);
                check_mo(
                    &format!("{city}-car-nohw"),
                    &m_nohw,
                    &sa_c,
                    &sb_c,
                    250.0,
                    &mut q_unb,
                    &mut q_bnd,
                    &mut total_checked,
                );
            }
        }
        eprintln!("Missouri sampled admissibility oracle PASSED: {total_checked} directed-edge checks, 0 violations");
    }
}
