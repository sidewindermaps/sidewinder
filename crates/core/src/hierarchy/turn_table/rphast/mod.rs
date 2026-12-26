//! Exact turn-aware one-to-many and many-to-many matrix routing on `SWTTCH01`.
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

use super::super::Hierarchy;
use super::query::{FwdParent, Outcome, ShortcutStep, passes_via_bans, verify_score_and_measure};
use super::unpack::{
    ShortcutSpec, ShortcutTaskV2, ShortcutTaskV3, UnpackCache, UnpackCtx, UnpackCtxV2, UnpackCtxV3, unpack_shortcut_v2_with_cache,
    unpack_shortcut_v3_with_cache, unpack_shortcut_with_cache, unpack_turn_loop_v2_with_cache, unpack_turn_loop_v3_with_cache, unpack_turn_loop_with_cache,
};
use super::{TurnTable, V1Data, WIDE_PORT, arc_count, unpack_ports};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::search::{MAX_BYTES_KEPT, Snap, portion};

mod shared;
mod target_selection;

pub use shared::SharedForwardQuery;
pub use target_selection::{TurnTableRphastQuery, TurnTableTargetSelection};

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
    if m.has_overlay() || m.sided() || m.p.alleycat || !m.nonnegative_turns() {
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
    if let Some(spec) = tt.parametric_spec()
        && (m.is_car() || !spec.contains(m.p.distance_influence))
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
    let el = g.edge_len((de >> 1) as usize);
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

struct UnpackTarget<'a> {
    src: &'a Snap,
    dst: &'a Snap,
    start_de: u32,
    end_de: u32,
    meet_rank: u32,
    meet_in: u16,
    meet_out: u16,
    cch_cost: f32,
}

/// Unpacks `fwd_chain`, the meeting turn loop, and `bwd_chain` into `des`, then
/// verifies via-bans, exact `Metric` cost, and `(distance, duration)`.
fn unpack_and_verify(
    ctx: &UnpackCtx<'_, '_>,
    target: UnpackTarget<'_>,
    fwd_chain: &[ShortcutStep],
    bwd_chain: &[ShortcutStep],
    mut cache: Option<&mut UnpackCache>,
    des: &mut Vec<u32>,
) -> MatrixCell {
    des.clear();
    des.push(target.start_de);
    let unpack_ok = (|| -> Result<(), ()> {
        for step in fwd_chain {
            unpack_turn_loop_with_cache(ctx, step.u, step.turn_in_u, step.out_port, cache.as_deref_mut(), des)?;
            unpack_shortcut_with_cache(
                ctx,
                ShortcutSpec {
                    u: step.u,
                    v: step.v,
                    a: step.out_port,
                    b: step.in_port,
                    expected_w: step.w,
                    upward: true,
                },
                cache.as_deref_mut(),
                des,
            )?;
        }
        unpack_turn_loop_with_cache(ctx, target.meet_rank, target.meet_in, target.meet_out, cache.as_deref_mut(), des)?;
        for step in bwd_chain {
            unpack_shortcut_with_cache(
                ctx,
                ShortcutSpec {
                    u: step.u,
                    v: step.v,
                    a: step.out_port,
                    b: step.in_port,
                    expected_w: step.w,
                    upward: false,
                },
                cache.as_deref_mut(),
                des,
            )?;
            unpack_turn_loop_with_cache(ctx, step.v, step.in_port, step.turn_out_v, cache.as_deref_mut(), des)?;
        }
        des.push(target.end_de);
        Ok(())
    })();

    if unpack_ok.is_err() {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    }
    if ctx.m.has_via_bans() && !passes_via_bans(ctx.g, ctx.is_car, des) {
        return MatrixCell::Fallback(Outcome::ViaBanFallback);
    }
    let Some((cost, distance, duration)) = verify_score_and_measure(ctx.g, ctx.m, target.src, target.dst, des, target.cch_cost) else {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    };
    MatrixCell::Reached { cost, distance, duration }
}

/// `SWTTCH02` mirror of [`unpack_and_verify`]: resolves `mid_pos` for each
/// top-level shortcut step and unpacks in `O(1)` without `.hier` `down_*` or `Pool::order`.
fn unpack_and_verify_v2(
    ctx: &UnpackCtxV2<'_, '_>,
    target: UnpackTarget<'_>,
    fwd_chain: &[ShortcutStep],
    bwd_chain: &[ShortcutStep],
    mut cache: Option<&mut UnpackCache>,
    des: &mut Vec<u32>,
) -> MatrixCell {
    let v2 = ctx.v2;
    des.clear();
    des.push(target.start_de);
    let unpack_ok = (|| -> Result<(), ()> {
        for step in fwd_chain {
            if v2.record_has_loops(step.u) {
                unpack_turn_loop_v2_with_cache(ctx, step.u, step.turn_in_u, step.out_port, cache.as_deref_mut(), des)?;
            }
            let mid_pos = v2.resolve_arc_mid(step.u, step.v, step.out_port, step.in_port, step.w, true).ok_or(())?;
            unpack_shortcut_v2_with_cache(
                ctx,
                ShortcutTaskV2 {
                    u_pos: step.u,
                    v_pos: step.v,
                    mid_pos,
                    expected_w: step.w,
                    a: step.out_port,
                    b: step.in_port,
                },
                cache.as_deref_mut(),
                des,
            )?;
        }
        if v2.record_has_loops(target.meet_rank) {
            unpack_turn_loop_v2_with_cache(ctx, target.meet_rank, target.meet_in, target.meet_out, cache.as_deref_mut(), des)?;
        }
        for step in bwd_chain {
            let mid_pos = v2.resolve_arc_mid(step.v, step.u, step.out_port, step.in_port, step.w, false).ok_or(())?;
            unpack_shortcut_v2_with_cache(
                ctx,
                ShortcutTaskV2 {
                    u_pos: step.u,
                    v_pos: step.v,
                    mid_pos,
                    expected_w: step.w,
                    a: step.out_port,
                    b: step.in_port,
                },
                cache.as_deref_mut(),
                des,
            )?;
            if v2.record_has_loops(step.v) {
                unpack_turn_loop_v2_with_cache(ctx, step.v, step.in_port, step.turn_out_v, cache.as_deref_mut(), des)?;
            }
        }
        des.push(target.end_de);
        Ok(())
    })();

    if unpack_ok.is_err() {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    }
    if ctx.m.has_via_bans() && !passes_via_bans(ctx.g, ctx.is_car, des) {
        return MatrixCell::Fallback(Outcome::ViaBanFallback);
    }
    let Some((cost, distance, duration)) = verify_score_and_measure(ctx.g, ctx.m, target.src, target.dst, des, target.cch_cost) else {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    };
    MatrixCell::Reached { cost, distance, duration }
}

/// `SWTTCH03` mirror of [`unpack_and_verify_v2`]: resolves each top-level
/// winning segment `(seg, mid_pos)` via `lookup_witness_v3` using `step.seg_idx`
/// and unpacks without `.hier` `down_*` or `Pool::order`.
fn unpack_and_verify_v3(
    ctx: &UnpackCtxV3<'_, '_>,
    target: UnpackTarget<'_>,
    fwd_chain: &[ShortcutStep],
    bwd_chain: &[ShortcutStep],
    mut cache: Option<&mut UnpackCache>,
    des: &mut Vec<u32>,
) -> MatrixCell {
    let v3 = ctx.v3;
    des.clear();
    des.push(target.start_de);
    let unpack_ok = (|| -> Result<(), ()> {
        for step in fwd_chain {
            if v3.record_has_loops(step.u) {
                unpack_turn_loop_v3_with_cache(ctx, step.u, step.turn_in_u, step.out_port, cache.as_deref_mut(), des)?;
            }
            let (seg, mid_pos) = v3
                .lookup_witness_v3(step.u, step.v, true, step.out_port, step.in_port, step.seg_idx as usize)
                .ok_or(())?;
            unpack_shortcut_v3_with_cache(
                ctx,
                ShortcutTaskV3 {
                    u_pos: step.u,
                    v_pos: step.v,
                    mid_pos,
                    seg,
                    a: step.out_port,
                    b: step.in_port,
                },
                cache.as_deref_mut(),
                des,
            )?;
        }
        if v3.record_has_loops(target.meet_rank) {
            unpack_turn_loop_v3_with_cache(ctx, target.meet_rank, target.meet_in, target.meet_out, cache.as_deref_mut(), des)?;
        }
        for step in bwd_chain {
            let (seg, mid_pos) = v3
                .lookup_witness_v3(step.v, step.u, false, step.out_port, step.in_port, step.seg_idx as usize)
                .ok_or(())?;
            unpack_shortcut_v3_with_cache(
                ctx,
                ShortcutTaskV3 {
                    u_pos: step.u,
                    v_pos: step.v,
                    mid_pos,
                    seg,
                    a: step.out_port,
                    b: step.in_port,
                },
                cache.as_deref_mut(),
                des,
            )?;
            if v3.record_has_loops(step.v) {
                unpack_turn_loop_v3_with_cache(ctx, step.v, step.in_port, step.turn_out_v, cache.as_deref_mut(), des)?;
            }
        }
        des.push(target.end_de);
        Ok(())
    })();

    if unpack_ok.is_err() {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    }
    if ctx.m.has_via_bans() && !passes_via_bans(ctx.g, ctx.is_car, des) {
        return MatrixCell::Fallback(Outcome::ViaBanFallback);
    }
    let Some((cost, distance, duration)) = verify_score_and_measure(ctx.g, ctx.m, target.src, target.dst, des, target.cch_cost) else {
        return MatrixCell::Fallback(Outcome::UnpackFallback);
    };
    MatrixCell::Reached { cost, distance, duration }
}

/// Reconstructs the forward shortcut chain from `meet_rank` back to the start
/// snap edge, returning `start_de`.
#[inline]
fn reconstruct_fwd_chain(
    meet_rank: u32,
    meet_in: u16,
    sf: u32,
    sb: u32,
    parent_f: &[FwdParent],
    fwd_chain: &mut Vec<ShortcutStep>,
    mut node_off: impl FnMut(u32) -> usize,
) -> u32 {
    fwd_chain.clear();
    let mut cur_r = meet_rank;
    let mut cur_in = meet_in;
    let start_de = loop {
        let off = node_off(cur_r);
        let p = parent_f[off + cur_in as usize];
        if p.from_rank == NONE {
            break if p.from_out_port == 0 { sf } else { sb };
        }
        fwd_chain.push(ShortcutStep {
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
    fwd_chain.reverse();
    start_de
}

/// View over one direction (`up` or `down`) of a [`TurnTable`]'s arc tables,
/// unifying upward/downward arc scanning and port-bitmask collection across
/// `SharedForwardQuery`, `TurnTableTargetSelection`, and `TurnTableRphastQuery`.
struct DirArcTables<'a> {
    arc_len: &'a [u8],
    ports: &'a [u8],
    weights: &'a [f32],
    long: &'a [[u32; 2]],
    wide: &'a [[u32; 2]],
}

impl<'a> DirArcTables<'a> {
    #[inline]
    fn up(v1: &'a V1Data) -> Self {
        Self {
            arc_len: &v1.up_arc_len,
            ports: &v1.up_ports,
            weights: &v1.up_weights,
            long: &v1.up_long,
            wide: &v1.up_wide,
        }
    }

    #[inline]
    fn down(v1: &'a V1Data) -> Self {
        Self {
            arc_len: &v1.down_arc_len,
            ports: &v1.down_ports,
            weights: &v1.down_weights,
            long: &v1.down_long,
            wide: &v1.down_wide,
        }
    }

    #[inline]
    fn collect_port_mask<const HI_NIBBLE: bool>(&self, lo: usize, hi: usize) -> u16 {
        let mut mask = 0u16;
        if self.wide.is_empty() {
            for &code in &self.ports[lo..hi] {
                let port = if HI_NIBBLE { code >> 4 } else { code & 0x0F };
                mask |= 1u16 << port;
            }
        } else {
            for (idx, &code) in (lo..hi).zip(&self.ports[lo..hi]) {
                let port = if code != WIDE_PORT {
                    if HI_NIBBLE { code >> 4 } else { code & 0x0F }
                } else {
                    let (a, b) = unpack_ports(code, idx, self.wide);
                    (if HI_NIBBLE { a } else { b }) as u8
                };
                mask |= 1u16 << port;
            }
        }
        mask
    }

    #[inline(always)]
    fn scan_arcs_each<S>(
        &self,
        h: &Hierarchy,
        x: u32,
        start_off: usize,
        init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, u32, usize, usize, usize, f32),
    ) {
        match self.scan_arcs::<S, std::convert::Infallible>(h, x, start_off, init_arc, |state, y, idx, a, b, w| {
            on_entry(state, y, idx, a, b, w);
            Ok(())
        }) {
            Ok(()) => {}
            Err(e) => match e {},
        }
    }

    #[inline(always)]
    fn scan_arcs<S, E>(
        &self,
        h: &Hierarchy,
        x: u32,
        start_off: usize,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, u32, usize, usize, usize, f32) -> Result<(), E>,
    ) -> Result<(), E> {
        let arc_lo = h.up_first[x as usize] as usize;
        let ups = h.up(x);
        let lens = &self.arc_len[arc_lo..arc_lo + ups.len()];
        let mut e_idx = start_off;
        for (k, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
            if cnt_byte == 0 {
                continue;
            }
            let cnt = if self.long.is_empty() {
                usize::from(cnt_byte)
            } else {
                arc_count(cnt_byte, arc_lo + k, self.long)
            };
            let Some(mut state) = init_arc(y) else {
                e_idx += cnt;
                continue;
            };
            for i in 0..cnt {
                let idx = e_idx + i;
                let (a, b) = if self.wide.is_empty() {
                    let c = self.ports[idx];
                    (usize::from(c >> 4), usize::from(c & 0x0F))
                } else {
                    let (a, b) = unpack_ports(self.ports[idx], idx, self.wide);
                    (a as usize, b as usize)
                };
                on_entry(&mut state, y, idx, a, b, self.weights[idx])?;
            }
            e_idx += cnt;
        }
        Ok(())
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
