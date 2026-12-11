//! Exact turn-aware one-to-many and many-to-many matrix routing on `SWTTCH01` (#276).
//!
//! Provides two complementary exact engines over a customized [`TurnTable`]:
//!
//! 1. [`SharedForwardQuery`]: Lazy incremental shared-forward-climb bidirectional
//!    TT-CCH for `1 × N` matrices. Advances the forward upward climb from `src`
//!    only as high as the backward climbs from `dsts` actually need, sharing all
//!    forward work across targets while preserving per-target `best` early
//!    termination (`min_dist_b >= best`).
//! 2. [`TurnTableTargetSelection`] + [`TurnTableRphastQuery`]: Full Turn-Table
//!    Restricted PHAST (RPHAST) for `M × N` and large `1 × N` matrices. Packs the
//!    downward elimination-tree subgraph `G_T` and pruned closed turn tables
//!    `T^*_x` once for `N` targets, then answers each source in one forward climb
//!    plus one cache-local descending-rank linear sweep.
//!
//! Both engines unpack winning shortcut chains on demand via `SWTTCH01` lower-
//! triangle witness lookup, verify exact `Metric` cost and `(distance, duration)`,
//! and check multi-edge via-bans in `O(edges)` with automatic per-cell fallback
//! signaling (`MatrixCell::Fallback`) when a via-ban is hit.

use super::super::rphast::{RankMap, ScratchRankMap};
use super::query::{
    BwdParent, FwdParent, Outcome, ShortcutStep, UnpackCache, passes_via_bans, unpack_shortcut_with_cache, unpack_turn_loop_with_cache,
    verify_score_and_measure,
};
use super::{TurnTable, WIDE_PORT, arc_count, public_weight, unpack_ports};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::search::{MAX_BYTES_KEPT, SearchControl, SearchStopped, Snap, WorkBatch, portion};
use std::collections::HashSet;

/// One cell of an exact turn-aware matrix query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MatrixCell {
    /// Provably optimal public-network route: exact cost, distance (m), duration (s).
    Reached { cost: f32, distance: f64, duration: f64 },
    /// Provably disconnected on the public network (no route exists).
    Unreachable,
    /// Caller must fall back to A* for this `(src, dst)` pair (via-ban hit,
    /// ends-only car snap, or defensive unpack check).
    Fallback(Outcome),
}

/// Returns the metric's [`TurnTable`] if `m` satisfies all metric-level
/// soundness preconditions for direct Turn-Table CCH / RPHAST queries.
#[inline]
pub fn metric_eligible<'a>(m: &'a Metric<'_>) -> Option<&'a TurnTable> {
    let tt = m.turn_table.as_deref()?;
    if m.has_overlay() || m.sided() || !m.nonnegative_turns() {
        return None;
    }
    if m.is_car() {
        if !m.p.car_turn_per_km.is_finite() || m.p.car_turn_per_km > 0.0 {
            return None;
        }
    } else if let Some(view) = m.rider_view()
        && (m.p.alleycat || view.is_everywhere() || !view.areas().is_empty())
    {
        return None;
    }
    Some(tt)
}

#[inline]
fn snap_eligible(g: &Graph, m: &Metric, snap: &Snap) -> bool {
    !m.is_car() || crate::car::area_of(g, snap.edge).is_none()
}

/// Evaluates the direct single-stretch path when `src` and `dst` lie on the same
/// stretch, returning `(cost, direction)` if usable.
#[inline]
fn same_edge_candidate(src: &Snap, dst: &Snap, w_sf: f32, w_sb: f32) -> (f32, Option<u32>) {
    if src.edge != dst.edge {
        return (INF, None);
    }
    let sf = src.edge * 2;
    let sb = sf + 1;
    let mut best = INF;
    let mut chosen = None;
    if dst.frac >= src.frac && w_sf.is_finite() {
        best = portion(w_sf, dst.frac - src.frac);
        chosen = Some(sf);
    }
    if dst.frac <= src.frac && w_sb.is_finite() {
        let c = portion(w_sb, src.frac - dst.frac);
        if c < best {
            best = c;
            chosen = Some(sb);
        }
    }
    (best, chosen)
}

#[inline]
fn same_edge_cell(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, de: u32, cost: f32) -> MatrixCell {
    let el = g.edge_len[(de >> 1) as usize];
    let secs = m.seconds(de);
    let (dist, time) = if de & 1 == 0 {
        let s0 = 1.0 - src.frac;
        let s1 = 1.0 - dst.frac;
        ((portion(el, s0) - portion(el, s1)).max(0.0), (portion(secs, s0) - portion(secs, s1)).max(0.0))
    } else {
        (
            (portion(el, src.frac) - portion(el, dst.frac)).max(0.0),
            (portion(secs, src.frac) - portion(secs, dst.frac)).max(0.0),
        )
    };
    MatrixCell::Reached {
        cost,
        distance: f64::from(dist),
        duration: f64::from(time),
    }
}

/// Unpacks `fwd_chain`, the meeting turn loop, and `bwd_chain` into `des`, then
/// verifies via-bans, exact `Metric` cost, and `(distance, duration)`.
#[allow(clippy::too_many_arguments)]
fn unpack_and_verify(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    src: &Snap,
    dst: &Snap,
    start_de: u32,
    end_de: u32,
    meet_rank: u32,
    meet_in: u16,
    meet_out: u16,
    cch_cost: f32,
    fwd_chain: &[ShortcutStep],
    bwd_chain: &[ShortcutStep],
    mut cache: Option<&mut UnpackCache>,
    des: &mut Vec<u32>,
) -> MatrixCell {
    des.clear();
    des.push(start_de);
    let unpack_ok = (|| -> Result<(), ()> {
        for step in fwd_chain {
            unpack_turn_loop_with_cache(tt, g, m, order, step.u, step.turn_in_u, step.out_port, cache.as_deref_mut(), des)?;
            unpack_shortcut_with_cache(
                tt,
                g,
                m,
                order,
                step.u,
                step.v,
                step.out_port,
                step.in_port,
                step.w,
                true,
                cache.as_deref_mut(),
                des,
            )?;
        }
        unpack_turn_loop_with_cache(tt, g, m, order, meet_rank, meet_in, meet_out, cache.as_deref_mut(), des)?;
        for step in bwd_chain {
            unpack_shortcut_with_cache(
                tt,
                g,
                m,
                order,
                step.u,
                step.v,
                step.out_port,
                step.in_port,
                step.w,
                false,
                cache.as_deref_mut(),
                des,
            )?;
            unpack_turn_loop_with_cache(tt, g, m, order, step.v, step.in_port, step.turn_out_v, cache.as_deref_mut(), des)?;
        }
        des.push(end_de);
        Ok(())
    })();

    if unpack_ok.is_err() {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    }
    if m.has_via_bans() && !passes_via_bans(g, m.is_car(), des) {
        return MatrixCell::Fallback(Outcome::ViaBanFallback);
    }
    let Some((cost, distance, duration)) = verify_score_and_measure(g, m, src, dst, des, cch_cost) else {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    };
    MatrixCell::Reached { cost, distance, duration }
}

// ---------------------------------------------------------------------------
// Engine 1: Lazy Incremental Shared-Forward-Climb TT-CCH (`1 × N`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SharedFwdNode {
    off: u32,
    min_dist: f32,
    min_out: f32,
}

#[derive(Clone, Copy)]
struct SharedBwdNode {
    dist_off: u32,
    min_dist: f32,
    counted: bool,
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
    fwd_has_any: bool,
    dist_b: Vec<f32>,
    parent_b: Vec<BwdParent>,
    in_b: Vec<f32>,
    best_out_q: Vec<u16>,
    turns: Vec<f32>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    unpack_cache: UnpackCache,
    des: Vec<u32>,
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
            fwd_has_any: false,
            dist_b: Vec::new(),
            parent_b: Vec::new(),
            in_b: Vec::new(),
            best_out_q: Vec::new(),
            turns: Vec::new(),
            fwd_chain: Vec::new(),
            bwd_chain: Vec::new(),
            unpack_cache: UnpackCache::default(),
            des: Vec::new(),
        }
    }
}

impl SharedForwardQuery {
    pub fn bytes(&self) -> usize {
        self.slot_f.bytes()
            + self.slot_b.bytes()
            + self.nodes_f.capacity() * std::mem::size_of::<SharedFwdNode>()
            + self.nodes_b.capacity() * std::mem::size_of::<SharedBwdNode>()
            + (self.dist_f.capacity() + self.out_f.capacity() + self.dist_b.capacity() + self.in_b.capacity() + self.turns.capacity()) * 4
            + (self.best_in_p.capacity() + self.best_out_q.capacity()) * 2
            + self.parent_f.capacity() * std::mem::size_of::<FwdParent>()
            + self.parent_b.capacity() * std::mem::size_of::<BwdParent>()
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.unpack_cache.bytes()
            + self.des.capacity() * 4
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
        self.fwd_has_any = false;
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
            counted: false,
        });
        self.dist_b.resize(self.dist_b.len() + deg, INF);
        self.parent_b.resize(self.parent_b.len() + deg, BwdParent::EMPTY);
        id
    }

    #[inline(always)]
    fn next_fwd_rank(&self) -> u32 {
        self.chains_f[0].min(self.chains_f[1])
    }

    /// Expands the next rank along the shared forward elimination-tree climb.
    fn step_forward(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        order: &[u32],
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(), SearchStopped> {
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
        if !self.nodes_f[f_id].min_dist.is_finite() {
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
            if !df.is_finite() {
                continue;
            }
            m.turns_from(arcs[p] ^ 1, &mut self.turns);
            for (q, &t) in self.turns.iter().enumerate() {
                if t.is_finite() {
                    let c = df + t;
                    if c < self.out_f[f_lo + q] {
                        self.out_f[f_lo + q] = c;
                        self.best_in_p[f_lo + q] = p as u16;
                    }
                }
            }
        }
        if !loops.is_empty() {
            for &le in loops {
                let df = self.dist_f[f_lo + le.p as usize];
                if df.is_finite() {
                    let c = df + le.w;
                    let q = le.q as usize;
                    if c < self.out_f[f_lo + q] {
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

        let up_lo = tt.up_node_first[x as usize] as usize;
        let up_hi = tt.up_node_first[x as usize + 1] as usize;
        if up_lo < up_hi && min_out.is_finite() {
            let arc_lo = h.up_first[x as usize] as usize;
            let ups = h.up(x);
            let lens = &tt.up_arc_len[arc_lo..arc_lo + ups.len()];
            let up_ports = &*tt.up_ports;
            let up_weights = &*tt.up_weights;
            let up_long = &*tt.up_long;
            let up_wide = &*tt.up_wide;
            let mut e_idx = up_lo;
            for (k, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                if cnt_byte == 0 {
                    continue;
                }
                let arc_idx = (arc_lo + k) as u32;
                let cnt = if up_long.is_empty() {
                    usize::from(cnt_byte)
                } else {
                    arc_count(cnt_byte, arc_idx as usize, up_long)
                };
                let mut y_id_cache: Option<usize> = None;
                for i in 0..cnt {
                    let idx = e_idx + i;
                    let (a, b) = if up_wide.is_empty() {
                        let c = up_ports[idx];
                        (usize::from(c >> 4), usize::from(c & 0x0F))
                    } else {
                        let (a, b) = unpack_ports(up_ports[idx], idx, up_wide);
                        (a as usize, b as usize)
                    };
                    let of = self.out_f[f_lo + a];
                    if !of.is_finite() {
                        continue;
                    }
                    let w_arc = up_weights[idx];
                    let cand = of + w_arc;
                    if !cand.is_finite() {
                        continue;
                    }
                    let y_id = match y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_fwd_node(y, g.out_arcs(order[y as usize]).len());
                            y_id_cache = Some(id);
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
                        };
                        if cand < self.nodes_f[y_id].min_dist {
                            self.nodes_f[y_id].min_dist = cand;
                        }
                    }
                }
                e_idx += cnt;
            }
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
        let res = self.one_to_many_inner(tt, g, m, src, dsts, control, out);
        self.unpack_cache.clear();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn one_to_many_inner(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dsts: &[Snap],
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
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
                    self.step_forward(tt, g, m, order, &mut work, &mut settled)?;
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
                    let dn_lo = tt.down_node_first[x as usize] as usize;
                    let dn_hi = tt.down_node_first[x as usize + 1] as usize;
                    if dn_lo < dn_hi {
                        self.in_b.clear();
                        self.in_b.resize(d, INF);
                        self.best_out_q.clear();
                        self.best_out_q.resize(d, 0);

                        let dn_ports = &*tt.down_ports;
                        let dn_wide = &*tt.down_wide;
                        let mut p_mask = 0u16;
                        let use_mask = d <= 16;
                        if use_mask {
                            for (idx, &code) in (dn_lo..dn_hi).zip(&dn_ports[dn_lo..dn_hi]) {
                                let b = if code != WIDE_PORT {
                                    usize::from(code & 0x0F)
                                } else {
                                    unpack_ports(code, idx, dn_wide).1 as usize
                                };
                                p_mask |= 1u16 << b;
                            }
                        }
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
                            let arc_lo = h.up_first[x as usize] as usize;
                            let ups = h.up(x);
                            let lens = &tt.down_arc_len[arc_lo..arc_lo + ups.len()];
                            let dn_weights = &*tt.down_weights;
                            let dn_long = &*tt.down_long;
                            let fwd_done = self.next_fwd_rank() == NONE;
                            let max_r = self.max_fwd_rank;
                            let mut e_idx = dn_lo;
                            for (k, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                                if cnt_byte == 0 {
                                    continue;
                                }
                                let arc_idx = (arc_lo + k) as u32;
                                let cnt = if dn_long.is_empty() {
                                    usize::from(cnt_byte)
                                } else {
                                    arc_count(cnt_byte, arc_idx as usize, dn_long)
                                };
                                if fwd_done && y > max_r {
                                    e_idx += cnt;
                                    continue;
                                }
                                let mut y_id_cache: Option<usize> = None;
                                for i in 0..cnt {
                                    let idx = e_idx + i;
                                    let (a, b) = if dn_wide.is_empty() {
                                        let c = dn_ports[idx];
                                        (usize::from(c >> 4), usize::from(c & 0x0F))
                                    } else {
                                        let (a, b) = unpack_ports(dn_ports[idx], idx, dn_wide);
                                        (a as usize, b as usize)
                                    };
                                    let ib = self.in_b[b];
                                    if ib >= best {
                                        continue;
                                    }
                                    let w_arc = dn_weights[idx];
                                    let cand = w_arc + ib;
                                    if cand >= best {
                                        continue;
                                    }
                                    let y_id = match y_id_cache {
                                        Some(id) => id,
                                        None => {
                                            let id = self.ensure_bwd_node(y, g.out_arcs(order[y as usize]).len());
                                            y_id_cache = Some(id);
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
                                e_idx += cnt;
                            }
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

            self.fwd_chain.clear();
            let mut cur_r = meet_rank;
            let mut cur_in = meet_in;
            let start_de = loop {
                let id = self.slot_f.get(cur_r) as usize;
                let off = self.nodes_f[id].off as usize;
                let p = self.parent_f[off + cur_in as usize];
                if p.from_rank == NONE {
                    break if p.from_out_port == 0 { sf } else { sb };
                }
                self.fwd_chain.push(ShortcutStep {
                    u: p.from_rank,
                    v: cur_r,
                    out_port: p.from_out_port,
                    in_port: cur_in,
                    w: p.w,
                    turn_in_u: p.from_in_port,
                    turn_out_v: 0,
                });
                cur_r = p.from_rank;
                cur_in = p.from_in_port;
            };
            self.fwd_chain.reverse();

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
                });
                cur_r = p.to_rank;
                cur_out = p.to_out_port;
            };

            *cell = unpack_and_verify(
                tt,
                g,
                m,
                order,
                src,
                dst,
                start_de,
                end_de,
                meet_rank,
                meet_in,
                meet_out,
                best,
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        drop(work);
        Ok(settled)
    }
}

// ---------------------------------------------------------------------------
// Engine 2: Full Turn-Table RPHAST (`M × N` and large `1 × N`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct TargetEnd {
    /// Dense node index in `TurnTableTargetSelection::ranks`.
    node: u32,
    /// Flat port index `port_off[node] + local_port` in `dist_out`.
    flat_port: u32,
    /// Local port index `0..deg(node)`.
    local_port: u16,
    /// Directed edge `tf` or `tb`.
    de: u32,
    /// Partial stretch cost onto the target snap.
    cost: f32,
}

#[derive(Clone, Copy)]
struct TargetSpec {
    snap: Snap,
    eligible: bool,
    fwd: Option<TargetEnd>,
    bwd: Option<TargetEnd>,
}

/// Precomputed downward subgraph `G_T` and pruned closed turn tables `T^*_x`
/// for a fixed set of `N` target snaps on a [`TurnTable`].
pub struct TurnTableTargetSelection {
    /// Selected CCH ranks in strictly descending order (`0..K`).
    ranks: Vec<u32>,
    /// Maps selected rank -> dense node index `0..K` (`NONE` if absent).
    rank_pos: RankMap,
    /// Flat port offset per dense node (len `K + 1`).
    port_off: Vec<u32>,
    /// Incoming downward edge CSR offsets per dense node (len `K + 1`).
    first_edge: Vec<u32>,
    /// Flat source port index in `dist_out` (at higher node `from_node < i`).
    edge_src_port: Vec<u32>,
    /// Flat destination port index in `dist_in` (at node `i`).
    edge_dst_port: Vec<u32>,
    /// Downward shortcut weight `w` (`from_node -> i`).
    edge_weight: Vec<f32>,
    /// Dense node index `from_node < i` (read only during shortcut unpacking).
    edge_from_node: Vec<u32>,
    /// Compact closed turn transition CSR offsets per dense node (len `K + 1`).
    first_turn: Vec<u32>,
    /// Flat incoming port index in `dist_in`.
    turn_in_port: Vec<u32>,
    /// Flat outgoing port index in `dist_out`.
    turn_out_port: Vec<u32>,
    /// Closed turn cost `T^*_x[p, q]`.
    turn_weight: Vec<f32>,
    /// Per-target finishing descriptors (len `N`).
    targets: Vec<TargetSpec>,
    /// Settled work units charged to `control` while constructing this selection.
    setup_work: usize,
}

impl TurnTableTargetSelection {
    /// Builds the restricted downward subgraph and pruned closed turn tables
    /// for target snaps `dsts`, honouring cancellation and work limits in `control`.
    pub fn new(tt: &TurnTable, g: &Graph, m: &Metric, dsts: &[Snap], control: &SearchControl) -> Result<Self, SearchStopped> {
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        let h = &*tt.topology;
        let order = tt.order();
        if dsts.is_empty() {
            return Ok(Self {
                ranks: Vec::new(),
                rank_pos: RankMap::with_capacity(0),
                port_off: vec![0],
                first_edge: vec![0],
                edge_src_port: Vec::new(),
                edge_dst_port: Vec::new(),
                edge_weight: Vec::new(),
                edge_from_node: Vec::new(),
                first_turn: vec![0],
                turn_in_port: Vec::new(),
                turn_out_port: Vec::new(),
                turn_weight: Vec::new(),
                targets: Vec::new(),
                setup_work: 0,
            });
        }

        let mut settled = 0usize;
        let mut work = control.batch();

        // Collect all finite target entry ranks and their elimination-tree ancestors.
        let mut seen = HashSet::with_capacity(dsts.len().saturating_mul(24).min(h.n_states()));
        let mut ranks = Vec::with_capacity(dsts.len().saturating_mul(24).min(h.n_states()));

        struct RawEnd {
            rank: u32,
            local_port: u16,
            de: u32,
            cost: f32,
        }
        let mut raw_targets: Vec<(Snap, bool, Option<RawEnd>, Option<RawEnd>)> = Vec::with_capacity(dsts.len());

        for &dst in dsts {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            let eligible = snap_eligible(g, m, &dst);
            if !eligible {
                raw_targets.push((dst, false, None, None));
                continue;
            }
            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let mut resolve_end = |de: u32, share: f64| -> Result<Option<RawEnd>, SearchStopped> {
                let w = public_weight(g, m, de);
                if !w.is_finite() {
                    return Ok(None);
                }
                let v = g.tail(de);
                let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
                    return Ok(None);
                };
                let r = h.rank[v as usize];
                let mut x = r;
                while x != NONE && seen.insert(x) {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    ranks.push(x);
                    x = h.parent[x as usize];
                }
                Ok(Some(RawEnd {
                    rank: r,
                    local_port: port as u16,
                    de,
                    cost: portion(w, share),
                }))
            };
            let fwd = resolve_end(tf, dst.frac)?;
            let bwd = resolve_end(tb, 1.0 - dst.frac)?;
            raw_targets.push((dst, true, fwd, bwd));
        }
        drop(seen);

        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }

        ranks.sort_unstable_by(|a, b| b.cmp(a));
        let k = ranks.len();
        let mut rank_pos = RankMap::with_capacity(k);
        for (i, &r) in ranks.iter().enumerate() {
            rank_pos.insert(r, i as u32);
        }

        let mut port_off = Vec::with_capacity(k + 1);
        port_off.push(0u32);
        for &r in &ranks {
            let v = order[r as usize];
            let next = port_off.last().unwrap() + g.out_arcs(v).len() as u32;
            port_off.push(next);
        }
        let total_ports = *port_off.last().unwrap() as usize;
        let mut needed_out = vec![false; total_ports];

        let mut targets = Vec::with_capacity(raw_targets.len());
        for (snap, eligible, fwd, bwd) in raw_targets {
            let mut map_end = |raw: Option<RawEnd>| -> Option<TargetEnd> {
                let raw = raw?;
                let node = rank_pos.get(raw.rank);
                let flat_port = port_off[node as usize] + u32::from(raw.local_port);
                needed_out[flat_port as usize] = true;
                Some(TargetEnd {
                    node,
                    flat_port,
                    local_port: raw.local_port,
                    de: raw.de,
                    cost: raw.cost,
                })
            };
            let fwd = map_end(fwd);
            let bwd = map_end(bwd);
            targets.push(TargetSpec { snap, eligible, fwd, bwd });
        }

        // Pass 1: Pack all finite downward shortcut entries into `G_T` and mark
        // every higher-node outgoing port referenced by a downward edge.
        let mut first_edge = Vec::with_capacity(k + 1);
        first_edge.push(0u32);
        let mut edge_src_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_dst_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_weight = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_from_node = Vec::with_capacity(k.saturating_mul(8));

        let dn_ports = &*tt.down_ports;
        let dn_weights = &*tt.down_weights;
        let dn_long = &*tt.down_long;
        let dn_wide = &*tt.down_wide;

        for (i, &x) in ranks.iter().enumerate() {
            let dn_lo = tt.down_node_first[x as usize] as usize;
            let dn_hi = tt.down_node_first[x as usize + 1] as usize;
            if dn_lo < dn_hi {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                let dst_base = port_off[i];
                let arc_lo = h.up_first[x as usize] as usize;
                let ups = h.up(x);
                let lens = &tt.down_arc_len[arc_lo..arc_lo + ups.len()];
                let mut e_idx = dn_lo;
                for (k_arc, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                    if cnt_byte == 0 {
                        continue;
                    }
                    let arc_idx = arc_lo + k_arc;
                    let cnt = if dn_long.is_empty() {
                        usize::from(cnt_byte)
                    } else {
                        arc_count(cnt_byte, arc_idx, dn_long)
                    };
                    let from_node = rank_pos.get(y);
                    debug_assert!(from_node != NONE && (from_node as usize) < i);
                    let src_base = port_off[from_node as usize];
                    for off in 0..cnt {
                        let idx = e_idx + off;
                        if (idx - dn_lo) & 63 == 63 {
                            if let Some(reason) = work.settle(settled) {
                                return Err(reason);
                            }
                            settled += 1;
                        }
                        let (a, b) = if dn_wide.is_empty() {
                            let c = dn_ports[idx];
                            (u32::from(c >> 4), u32::from(c & 0x0F))
                        } else {
                            let (a, b) = unpack_ports(dn_ports[idx], idx, dn_wide);
                            (u32::from(a), u32::from(b))
                        };
                        let sp = src_base + a;
                        needed_out[sp as usize] = true;
                        edge_src_port.push(sp);
                        edge_dst_port.push(dst_base + b);
                        edge_weight.push(dn_weights[idx]);
                        edge_from_node.push(from_node);
                    }
                    e_idx += cnt;
                }
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_edge.push(edge_src_port.len() as u32);
        }

        // Pass 2: Precompute compact closed turn matrices `T^*_x` only for
        // outgoing ports actually needed by downward arcs or targets.
        let mut first_turn = Vec::with_capacity(k + 1);
        first_turn.push(0u32);
        let mut turn_in_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_out_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_weight = Vec::with_capacity(k.saturating_mul(6));
        let mut turns = Vec::new();
        let mut mat = Vec::new();

        for (i, &x) in ranks.iter().enumerate() {
            let p_lo = port_off[i] as usize;
            let p_hi = port_off[i + 1] as usize;
            let d = p_hi - p_lo;
            if needed_out[p_lo..p_hi].iter().any(|&need| need) {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                let v = order[x as usize];
                let arcs = g.out_arcs(v);
                let loops = tt.loops_at(x);
                if loops.is_empty() {
                    for (p, &arc) in arcs.iter().enumerate() {
                        m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                        let in_p = (p_lo + p) as u32;
                        for (q, &t) in turns.iter().enumerate() {
                            if t.is_finite() {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                } else {
                    mat.clear();
                    mat.resize(d * d, INF);
                    for (p, &arc) in arcs.iter().enumerate() {
                        m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                        for (q, &t) in turns.iter().enumerate() {
                            if t.is_finite() {
                                mat[p * d + q] = t;
                            }
                        }
                    }
                    for &le in loops {
                        let q = le.q as usize;
                        if needed_out[p_lo + q] {
                            let idx = le.p as usize * d + q;
                            if le.w < mat[idx] {
                                mat[idx] = le.w;
                            }
                        }
                    }
                    for p in 0..d {
                        let in_p = (p_lo + p) as u32;
                        let row = &mat[p * d..(p + 1) * d];
                        for (q, &t) in row.iter().enumerate() {
                            if t.is_finite() {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                }
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_turn.push(turn_in_port.len() as u32);
        }

        drop(work);
        Ok(Self {
            ranks,
            rank_pos,
            port_off,
            first_edge,
            edge_src_port,
            edge_dst_port,
            edge_weight,
            edge_from_node,
            first_turn,
            turn_in_port,
            turn_out_port,
            turn_weight,
            targets,
            setup_work: settled,
        })
    }

    /// Unbounded convenience wrapper around [`Self::new`] for offline tools and tests.
    pub fn new_uncontrolled(tt: &TurnTable, g: &Graph, m: &Metric, dsts: &[Snap]) -> Self {
        Self::new(tt, g, m, dsts, &SearchControl::unlimited()).expect("uncontrolled target selection never stops")
    }

    /// Work units charged while building this selection.
    pub fn setup_work(&self) -> usize {
        self.setup_work
    }

    pub fn n_targets(&self) -> usize {
        self.targets.len()
    }

    pub fn n_selected_nodes(&self) -> usize {
        self.ranks.len()
    }

    pub fn n_selected_edges(&self) -> usize {
        self.edge_src_port.len()
    }

    pub fn n_selected_turns(&self) -> usize {
        self.turn_in_port.len()
    }

    pub fn bytes(&self) -> usize {
        self.ranks.capacity() * 4
            + self.rank_pos.bytes()
            + self.port_off.capacity() * 4
            + self.first_edge.capacity() * 4
            + (self.edge_src_port.capacity() + self.edge_dst_port.capacity() + self.edge_weight.capacity() + self.edge_from_node.capacity()) * 4
            + self.first_turn.capacity() * 4
            + (self.turn_in_port.capacity() + self.turn_out_port.capacity() + self.turn_weight.capacity()) * 4
            + self.targets.capacity() * std::mem::size_of::<TargetSpec>()
    }
}

#[derive(Clone, Copy)]
struct RphastFwdNode {
    rank: u32,
    dist_off: u32,
}

/// Reusable scratch space for Turn-Table RPHAST one-to-many and many-to-many queries.
#[derive(Default)]
pub struct TurnTableRphastQuery {
    slot_f: ScratchRankMap,
    nodes_f: Vec<RphastFwdNode>,
    dist_f: Vec<f32>,
    parent_f: Vec<FwdParent>,
    out_f_tmp: Vec<f32>,
    best_in_tmp: Vec<u16>,
    turns: Vec<f32>,
    dist_in: Vec<f32>,
    dist_out: Vec<f32>,
    down_parent_edge: Vec<u32>,
    best_in_port: Vec<u32>,
    node_seeded: Vec<bool>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    unpack_cache: UnpackCache,
    des: Vec<u32>,
}

impl TurnTableRphastQuery {
    pub fn bytes(&self) -> usize {
        self.slot_f.bytes()
            + self.nodes_f.capacity() * std::mem::size_of::<RphastFwdNode>()
            + (self.dist_f.capacity()
                + self.out_f_tmp.capacity()
                + self.turns.capacity()
                + self.dist_in.capacity()
                + self.dist_out.capacity()
                + self.down_parent_edge.capacity()
                + self.best_in_port.capacity()
                + self.des.capacity())
                * 4
            + self.best_in_tmp.capacity() * 2
            + self.parent_f.capacity() * std::mem::size_of::<FwdParent>()
            + self.node_seeded.capacity()
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.unpack_cache.bytes()
    }

    pub fn trim(&mut self) {
        self.unpack_cache.reset();
        if self.bytes() > MAX_BYTES_KEPT {
            *self = Self::default();
        }
    }

    fn reset_forward(&mut self) {
        if self.slot_f.bytes() > MAX_BYTES_KEPT {
            self.slot_f = ScratchRankMap::default();
        } else {
            self.slot_f.clear();
        }
        self.nodes_f.clear();
        self.dist_f.clear();
        self.parent_f.clear();
    }

    #[inline]
    fn ensure_fwd_node<const TRACK_PARENTS: bool>(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_f.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_f.len();
        let dist_off = self.dist_f.len() as u32;
        self.slot_f.insert(r, id as u32);
        self.nodes_f.push(RphastFwdNode { rank: r, dist_off });
        self.dist_f.resize(self.dist_f.len() + deg, INF);
        if TRACK_PARENTS {
            self.parent_f.resize(self.parent_f.len() + deg, FwdParent::EMPTY);
        }
        id
    }

    /// Runs the upward forward climb from `src` along its elimination-tree
    /// ancestors, returning `(w_sf, w_sb)`.
    #[allow(clippy::too_many_arguments)]
    fn climb_forward<const TRACK_PARENTS: bool>(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        order: &[u32],
        src: &Snap,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(f32, f32), SearchStopped> {
        let h = &*tt.topology;
        self.reset_forward();

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut chains = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_fwd_node::<TRACK_PARENTS>(r, arcs.len());
            let off = self.nodes_f[id].dist_off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                if TRACK_PARENTS {
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                    };
                }
            }
            chains[idx] = r;
        }
        if chains[0] != NONE && chains[0] == chains[1] {
            chains[1] = NONE;
        }

        let up_ports = &*tt.up_ports;
        let up_weights = &*tt.up_weights;
        let up_long = &*tt.up_long;
        let up_wide = &*tt.up_wide;

        loop {
            let x = chains[0].min(chains[1]);
            if x == NONE {
                break;
            }
            let next_p = h.parent[x as usize];
            let mut merged = false;
            for c in &mut chains {
                if *c == x {
                    *c = if merged { NONE } else { next_p };
                    merged = true;
                }
            }
            if chains[0] != NONE && chains[0] == chains[1] {
                chains[1] = NONE;
            }

            let f_id = self.slot_f.get(x);
            if f_id == NONE {
                continue;
            }
            if let Some(reason) = work.settle(*settled) {
                return Err(reason);
            }
            *settled += 1;

            let up_lo = tt.up_node_first[x as usize] as usize;
            let up_hi = tt.up_node_first[x as usize + 1] as usize;
            if up_lo >= up_hi {
                continue;
            }

            let v = order[x as usize];
            let arcs = g.out_arcs(v);
            let d = arcs.len();
            let f_lo = self.nodes_f[f_id as usize].dist_off as usize;

            self.out_f_tmp.clear();
            self.out_f_tmp.resize(d, INF);
            if TRACK_PARENTS {
                self.best_in_tmp.clear();
                self.best_in_tmp.resize(d, 0);
            }

            let mut q_mask = 0u16;
            let use_q_mask = d <= 16;
            if use_q_mask {
                for (idx, &code) in (up_lo..up_hi).zip(&up_ports[up_lo..up_hi]) {
                    let a = if code != WIDE_PORT {
                        usize::from(code >> 4)
                    } else {
                        unpack_ports(code, idx, up_wide).0 as usize
                    };
                    q_mask |= 1u16 << a;
                }
            }

            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if !df.is_finite() {
                    continue;
                }
                if use_q_mask {
                    m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| (q_mask & (1u16 << q)) != 0);
                } else {
                    m.turns_from(arcs[p] ^ 1, &mut self.turns);
                }
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = p as u16;
                            }
                        }
                    }
                }
            }
            let loops = tt.loops_at(x);
            if !loops.is_empty() {
                for &le in loops {
                    let df = self.dist_f[f_lo + le.p as usize];
                    if df.is_finite() {
                        let c = df + le.w;
                        let q = le.q as usize;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = le.p;
                            }
                        }
                    }
                }
            }

            if !self.out_f_tmp.iter().any(|c| c.is_finite()) {
                continue;
            }

            let arc_lo = h.up_first[x as usize] as usize;
            let ups = h.up(x);
            let lens = &tt.up_arc_len[arc_lo..arc_lo + ups.len()];
            let mut e_idx = up_lo;
            for (k_arc, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                if cnt_byte == 0 {
                    continue;
                }
                let arc_idx = arc_lo + k_arc;
                let cnt = if up_long.is_empty() {
                    usize::from(cnt_byte)
                } else {
                    arc_count(cnt_byte, arc_idx, up_long)
                };
                let mut y_id_cache: Option<usize> = None;
                for i in 0..cnt {
                    let idx = e_idx + i;
                    let (a, b) = if up_wide.is_empty() {
                        let c = up_ports[idx];
                        (usize::from(c >> 4), usize::from(c & 0x0F))
                    } else {
                        let (a, b) = unpack_ports(up_ports[idx], idx, up_wide);
                        (a as usize, b as usize)
                    };
                    let of = self.out_f_tmp[a];
                    if !of.is_finite() {
                        continue;
                    }
                    let w_arc = up_weights[idx];
                    let cand = of + w_arc;
                    if !cand.is_finite() {
                        continue;
                    }
                    let y_id = match y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_fwd_node::<TRACK_PARENTS>(y, g.out_arcs(order[y as usize]).len());
                            y_id_cache = Some(id);
                            id
                        }
                    };
                    let y_off = self.nodes_f[y_id].dist_off as usize;
                    if cand < self.dist_f[y_off + b] {
                        self.dist_f[y_off + b] = cand;
                        if TRACK_PARENTS {
                            self.parent_f[y_off + b] = FwdParent {
                                from_rank: x,
                                w: w_arc,
                                from_in_port: self.best_in_tmp[a],
                                from_out_port: a as u16,
                            };
                        }
                    }
                }
                e_idx += cnt;
            }
        }

        Ok((w_sf, w_sb))
    }

    /// Runs the descending-rank linear downward sweep over `sel` using the
    /// forward climb results in `self.nodes_f` / `self.dist_f`.
    fn sweep_down<const TRACK_PARENTS: bool>(
        &mut self,
        sel: &TurnTableTargetSelection,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(), SearchStopped> {
        let k = sel.ranks.len();
        let total_ports = *sel.port_off.last().unwrap_or(&0) as usize;
        self.dist_in.clear();
        self.dist_in.resize(total_ports, INF);
        self.dist_out.clear();
        self.dist_out.resize(total_ports, INF);
        self.node_seeded.clear();
        self.node_seeded.resize(k, false);
        if TRACK_PARENTS {
            self.down_parent_edge.clear();
            self.down_parent_edge.resize(total_ports, NONE);
            self.best_in_port.clear();
            self.best_in_port.resize(total_ports, 0);
        }

        let mut min_active = k;
        for slot in &self.nodes_f {
            let pos = sel.rank_pos.get(slot.rank);
            if pos == NONE {
                continue;
            }
            let idx = pos as usize;
            let p_lo = sel.port_off[idx] as usize;
            let p_hi = sel.port_off[idx + 1] as usize;
            let f_lo = slot.dist_off as usize;
            let mut any = false;
            for p in 0..(p_hi - p_lo) {
                let df = self.dist_f[f_lo + p];
                if df.is_finite() {
                    self.dist_in[p_lo + p] = df;
                    any = true;
                }
            }
            if any {
                self.node_seeded[idx] = true;
                if idx < min_active {
                    min_active = idx;
                }
            }
        }

        if min_active >= k {
            return Ok(());
        }

        let first_edge = &sel.first_edge;
        let edge_src = &sel.edge_src_port;
        let edge_dst = &sel.edge_dst_port;
        let edge_w = &sel.edge_weight;
        let first_turn = &sel.first_turn;
        let turn_in = &sel.turn_in_port;
        let turn_out = &sel.turn_out_port;
        let turn_w = &sel.turn_weight;

        for i in min_active..k {
            let mut active = self.node_seeded[i];
            let e_lo = first_edge[i] as usize;
            let e_hi = first_edge[i + 1] as usize;
            for e in e_lo..e_hi {
                let d_from = self.dist_out[edge_src[e] as usize];
                if d_from < INF {
                    let cand = d_from + edge_w[e];
                    let dst = edge_dst[e] as usize;
                    if cand < self.dist_in[dst] {
                        self.dist_in[dst] = cand;
                        if TRACK_PARENTS {
                            self.down_parent_edge[dst] = e as u32;
                        }
                    }
                    active = true;
                }
            }
            if !active {
                continue;
            }
            if TRACK_PARENTS {
                if let Some(reason) = work.settle(*settled) {
                    return Err(reason);
                }
                *settled += 1;
            }
            let t_lo = first_turn[i] as usize;
            let t_hi = first_turn[i + 1] as usize;
            for t in t_lo..t_hi {
                let in_p = turn_in[t] as usize;
                let di = self.dist_in[in_p];
                if di < INF {
                    let cand = di + turn_w[t];
                    let out_p = turn_out[t] as usize;
                    if cand < self.dist_out[out_p] {
                        self.dist_out[out_p] = cand;
                        if TRACK_PARENTS {
                            self.best_in_port[out_p] = in_p as u32;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Computes exact public-network 1-junction-turn shortest-path costs from
    /// `src` to all targets in `sel` without unpacking paths.
    ///
    /// Strictly public-network only: does not evaluate multi-edge via-bans or
    /// car ends-only areas, returning `INF` for any ineligible ends-only snap.
    pub fn one_to_many_costs(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, sel: &TurnTableTargetSelection, src: &Snap, out: &mut [f32]) {
        assert_eq!(out.len(), sel.n_targets());
        if sel.targets.is_empty() {
            return;
        }
        if !snap_eligible(g, m, src) {
            out.fill(INF);
            return;
        }
        let order = tt.order();
        let control = SearchControl::unlimited();
        let mut work = control.batch();
        let mut settled = 0usize;
        let (w_sf, w_sb) = self
            .climb_forward::<false>(tt, g, m, order, src, &mut work, &mut settled)
            .expect("uncontrolled query never stops");
        self.sweep_down::<false>(sel, &mut work, &mut settled).expect("uncontrolled query never stops");
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if !spec.eligible {
                *cell = INF;
                continue;
            }
            let (mut best, _) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            if let Some(end) = spec.fwd {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    best = best.min(d + end.cost);
                }
            }
            if let Some(end) = spec.bwd {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    best = best.min(d + end.cost);
                }
            }
            *cell = best;
        }
    }

    /// Computes the row-major `M × N` exact public-network 1-junction-turn cost
    /// matrix from `srcs` to `sel` without unpacking paths (returns `INF` for
    /// ineligible ends-only car snaps).
    pub fn many_to_many_costs(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, sel: &TurnTableTargetSelection, srcs: &[Snap]) -> Vec<f32> {
        let n = sel.n_targets();
        let mut out = vec![INF; srcs.len() * n];
        if n == 0 {
            return out;
        }
        for (row, src) in srcs.iter().enumerate() {
            self.one_to_many_costs(tt, g, m, sel, src, &mut out[row * n..(row + 1) * n]);
        }
        out
    }

    /// Computes exact, unpacked, via-ban-verified `(cost, distance, duration)`
    /// cells from `src` to every target in `sel`.
    #[allow(clippy::too_many_arguments)]
    pub fn one_to_many(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        self.unpack_cache.clear();
        let use_cache = sel.targets.len() >= 4;
        let res = self.one_to_many_inner(tt, g, m, sel, src, control, use_cache, out);
        self.unpack_cache.clear();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn one_to_many_inner(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        use_cache: bool,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        assert_eq!(out.len(), sel.n_targets());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if sel.targets.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let order = tt.order();
        let (sf, sb) = (src.edge * 2, src.edge * 2 + 1);
        let mut settled = 0usize;
        let mut work = control.batch();
        let (w_sf, w_sb) = self.climb_forward::<true>(tt, g, m, order, src, &mut work, &mut settled)?;
        self.sweep_down::<true>(sel, &mut work, &mut settled)?;
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            if !spec.eligible {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            let (mut best, mut same_edge_de) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            let mut best_end: Option<TargetEnd> = None;

            for end in [spec.fwd, spec.bwd].into_iter().flatten() {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    let cand = d + end.cost;
                    if cand < best {
                        best = cand;
                        same_edge_de = None;
                        best_end = Some(end);
                    }
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, &spec.snap, de, best);
                continue;
            }
            let Some(end) = best_end else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, spec.snap.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            // Reconstruct downward chain from `end` up to the meeting peak.
            self.bwd_chain.clear();
            let mut cur_node = end.node as usize;
            let mut cur_out_local = end.local_port;
            let (meet_rank, meet_in, meet_out) = loop {
                let p_off = sel.port_off[cur_node] as usize;
                let out_flat = p_off + cur_out_local as usize;
                let in_flat = self.best_in_port[out_flat] as usize;
                let cur_in_local = (in_flat - p_off) as u16;
                let edge_idx = self.down_parent_edge[in_flat];
                if edge_idx == NONE {
                    break (sel.ranks[cur_node], cur_in_local, cur_out_local);
                }
                let e = edge_idx as usize;
                let from_node = sel.edge_from_node[e] as usize;
                let from_out_local = (sel.edge_src_port[e] - sel.port_off[from_node]) as u16;
                self.bwd_chain.push(ShortcutStep {
                    u: sel.ranks[from_node],
                    v: sel.ranks[cur_node],
                    out_port: from_out_local,
                    in_port: cur_in_local,
                    w: sel.edge_weight[e],
                    turn_in_u: 0,
                    turn_out_v: cur_out_local,
                });
                cur_node = from_node;
                cur_out_local = from_out_local;
            };
            self.bwd_chain.reverse();

            // Reconstruct upward chain from the meeting peak down to `src`.
            self.fwd_chain.clear();
            let mut cur_r = meet_rank;
            let mut cur_in = meet_in;
            let start_de = loop {
                let id = self.slot_f.get(cur_r) as usize;
                let off = self.nodes_f[id].dist_off as usize;
                let p = self.parent_f[off + cur_in as usize];
                if p.from_rank == NONE {
                    break if p.from_out_port == 0 { sf } else { sb };
                }
                self.fwd_chain.push(ShortcutStep {
                    u: p.from_rank,
                    v: cur_r,
                    out_port: p.from_out_port,
                    in_port: cur_in,
                    w: p.w,
                    turn_in_u: p.from_in_port,
                    turn_out_v: 0,
                });
                cur_r = p.from_rank;
                cur_in = p.from_in_port;
            };
            self.fwd_chain.reverse();

            *cell = unpack_and_verify(
                tt,
                g,
                m,
                order,
                src,
                &spec.snap,
                start_de,
                end.de,
                meet_rank,
                meet_in,
                meet_out,
                best,
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        Ok(settled)
    }

    /// Computes the row-major `M × N` exact, unpacked, via-ban-verified matrix
    /// from `srcs` to `sel`, returning `(cells, total_settled)`.
    pub fn many_to_many(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        sel: &TurnTableTargetSelection,
        srcs: &[Snap],
        control: &SearchControl,
    ) -> Result<(Vec<MatrixCell>, usize), SearchStopped> {
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        let n = sel.n_targets();
        let mut out = vec![MatrixCell::Unreachable; srcs.len() * n];
        let mut total_settled = 0usize;
        if n == 0 {
            return Ok((out, 0));
        }
        self.unpack_cache.clear();
        let use_cache = srcs.len().saturating_mul(n) >= 4;
        let res = (|| {
            for (row, src) in srcs.iter().enumerate() {
                let mut row_control = control.clone();
                if row_control.max_settled < crate::search::MAX_SETTLED {
                    row_control.max_settled = row_control.max_settled.saturating_sub(total_settled);
                }
                total_settled += self.one_to_many_inner(tt, g, m, sel, src, &row_control, use_cache, &mut out[row * n..(row + 1) * n])?;
            }
            Ok((out, total_settled))
        })();
        self.unpack_cache.clear();
        res
    }
}

/// Trims a pooled `(SharedForwardQuery, TurnTableRphastQuery)` pair so its
/// combined retained scratch stays within `MAX_BYTES_KEPT`.
pub fn trim_pair(shared: &mut SharedForwardQuery, rphast: &mut TurnTableRphastQuery) {
    shared.trim();
    rphast.trim();
    if shared.bytes() + rphast.bytes() > MAX_BYTES_KEPT {
        *shared = SharedForwardQuery::default();
        *rphast = TurnTableRphastQuery::default();
    }
}
