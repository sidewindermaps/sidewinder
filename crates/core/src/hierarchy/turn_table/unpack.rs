//! Iterative heap-backed shortcut and lower-loop witness unpacking for Turn-Table CCH.

use super::prefetch::{Coldness, MAX_UNPACK_WAVES, PrefetchScratch, prefetch_unpack_wave, prefetch_unpack_wave_v2, prefetch_unpack_wave_v3};
use super::v2::{self, ColdRecordDecoded, V2Data};
use super::v3::envelope::{Seg, seg_intersect};
use super::v3::format::{ColdRecordDecodedV3, SegF32, V3Data, V3DecodedEntry, V3DecodedSeg, decode_cold_record_v3, eval_entry_at_f64};
use super::{Entry, LoopEntry, TurnTable, unpack_ports};
use crate::cost::{INF, Metric, MetricReader};
use crate::graph::{Graph, NONE};

/// Shared immutable context for iterative Turn-Table CCH shortcut and loop unpacking.
#[derive(Clone, Copy)]
pub(crate) struct UnpackCtx<'a, 'g> {
    pub(crate) tt: &'a TurnTable,
    pub(crate) g: &'g Graph,
    pub(crate) m: &'a Metric<'g>,
    pub(crate) order: &'a [u32],
    pub(crate) is_car: bool,
}

impl<'a, 'g> UnpackCtx<'a, 'g> {
    #[inline]
    pub(crate) fn new(tt: &'a TurnTable, g: &'g Graph, m: &'a Metric<'g>, order: &'a [u32]) -> Self {
        Self {
            tt,
            g,
            m,
            order,
            is_car: m.is_car(),
        }
    }
}

/// Shared immutable context for iterative `SWTTCH02` `O(1)` `mid_pos` shortcut
/// and loop unpacking (zero `Pool::order`, zero `.hier` `down_*`).
#[derive(Clone, Copy)]
pub(crate) struct UnpackCtxV2<'a, 'g> {
    pub(crate) v2: &'a V2Data,
    pub(crate) g: &'g Graph,
    pub(crate) m: &'a Metric<'g>,
    pub(crate) is_car: bool,
}

impl<'a, 'g> UnpackCtxV2<'a, 'g> {
    #[inline]
    pub(crate) fn new(v2: &'a V2Data, g: &'g Graph, m: &'a Metric<'g>) -> Self {
        Self { v2, g, m, is_car: m.is_car() }
    }
}

/// Shared immutable context for iterative `SWTTCH03` parametric `O(1)` `mid_pos`
/// shortcut and loop unpacking (zero `Pool::order`, zero `.hier` `down_*`).
#[derive(Clone, Copy)]
pub(crate) struct UnpackCtxV3<'a, 'g> {
    pub(crate) v3: &'a V3Data,
    pub(crate) g: &'g Graph,
    pub(crate) m: &'a Metric<'g>,
    pub(crate) d: f32,
    pub(crate) is_car: bool,
}

impl<'a, 'g> UnpackCtxV3<'a, 'g> {
    #[inline]
    pub(crate) fn new(v3: &'a V3Data, g: &'g Graph, m: &'a Metric<'g>, d: f32) -> Self {
        Self {
            v3,
            g,
            m,
            d,
            is_car: m.is_car(),
        }
    }
}

/// Specification of a shortcut `u -> v` (`out_port a` at `u`, `in_port b` at `v`)
/// to unpack into directed graph edges.
#[derive(Clone, Copy)]
pub(crate) struct ShortcutSpec {
    pub(crate) u: u32,
    pub(crate) v: u32,
    pub(crate) a: u16,
    pub(crate) b: u16,
    pub(crate) expected_w: f32,
    pub(crate) upward: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ShortcutTask {
    pub(super) u: u32,
    pub(super) v: u32,
    pub(super) a: u16,
    pub(super) b: u16,
    pub(super) first_de: u32,
    pub(super) last_de: u32,
    pub(super) expected_w: f32,
    pub(super) upward: bool,
}

impl ShortcutTask {
    #[inline]
    pub(super) fn from_spec(g: &Graph, order: &[u32], spec: ShortcutSpec) -> Self {
        Self {
            u: spec.u,
            v: spec.v,
            a: spec.a,
            b: spec.b,
            first_de: g.out_arcs(order[spec.u as usize])[spec.a as usize],
            last_de: g.out_arcs(order[spec.v as usize])[spec.b as usize] ^ 1,
            expected_w: spec.expected_w,
            upward: spec.upward,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ShortcutTaskV2 {
    pub(crate) u_pos: u32,
    pub(crate) v_pos: u32,
    /// Exact witness position `z_pos > max(u_pos, v_pos)`, or `NONE` for direct stretches (`WIT_DIRECT`).
    pub(crate) mid_pos: u32,
    pub(crate) expected_w: f32,
    pub(crate) a: u16,
    pub(crate) b: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct ShortcutTaskV3 {
    pub(crate) u_pos: u32,
    pub(crate) v_pos: u32,
    /// Exact witness position `z_pos > max(u_pos, v_pos)`, or `NONE` for direct stretches (`WIT_DIRECT`).
    pub(crate) mid_pos: u32,
    /// Exact winning affine segment `(w0, l)` for lossless 2D witness decomposition.
    pub(crate) seg: SegF32,
    pub(crate) a: u16,
    pub(crate) b: u16,
}

#[inline(always)]
fn seg_cache_bits(seg: SegF32) -> u64 {
    (u64::from(seg.w0.to_bits()) << 32) | u64::from(seg.l.to_bits())
}

#[derive(Clone, Copy)]
pub(super) enum UnpackTask {
    EmitEdge(u32),
    Shortcut(ShortcutTask),
    TurnLoop {
        z: u32,
        p: u16,
        q: u16,
    },
    ShortcutV2(ShortcutTaskV2),
    TurnLoopV2 {
        z_pos: u32,
        p: u16,
        q: u16,
    },
    ShortcutV3(ShortcutTaskV3),
    TurnLoopV3 {
        z_pos: u32,
        p: u16,
        q: u16,
        /// Exact loop override segment when pushed by a shortcut split, or `None` when
        /// pushed by a top-level climb turn (evaluated at `ctx.d`).
        loop_seg: Option<SegF32>,
    },
    FinishCache {
        key: (u32, u32, u16, u16, u64),
        start_len: usize,
    },
}

#[derive(Clone, Copy)]
enum LoopWitness {
    None,
    SelfLoop(u32),
    Excursion { w: u32, p_w: u16, q_w: u16, w1: f32, w2: f32 },
}

#[derive(Clone, Copy)]
enum LoopWitnessV2 {
    None,
    SelfLoop(u32),
    Excursion {
        w_pos: u32,
        p_w: u16,
        q_w: u16,
        w1: f32,
        mid1: u32,
        w2: f32,
        mid2: u32,
        w_has_loops: bool,
    },
}

#[derive(Clone, Copy)]
enum LoopWitnessV3 {
    None,
    SelfLoop(u32),
    Excursion {
        w_pos: u32,
        p_w: u16,
        q_w: u16,
        s1: SegF32,
        mid1: u32,
        s2: SegF32,
        mid2: u32,
        w_loop_seg: Option<SegF32>,
    },
}

/// Reusable heap-allocated scratch space for iterative shortcut and loop unpacking.
#[derive(Default)]
pub(super) struct UnpackScratch {
    pub(super) stack: Vec<UnpackTask>,
    left: Vec<(u16, f32)>,
    right: Vec<(u16, f32)>,
    left_v2: Vec<(u16, f32, u32)>,
    right_v2: Vec<(u16, f32, u32)>,
    left_v3: Vec<(u16, SegF32, u32)>,
    right_v3: Vec<(u16, SegF32, u32)>,
    cold_unpack: ColdRecordDecoded,
    cold_loop_z: ColdRecordDecoded,
    cold_unpack_v3: ColdRecordDecodedV3,
    cold_loop_z_v3: ColdRecordDecodedV3,
    loop_t_raw: Vec<f64>,
    loop_turns: Vec<f32>,
    loop_cost: Vec<f64>,
    loop_wit: Vec<LoopWitness>,
    loop_wit_v2: Vec<LoopWitnessV2>,
    loop_wit_v3: Vec<LoopWitnessV3>,
    loop_down_entries: Vec<Entry>,
    loop_up_entries: Vec<Entry>,
    loop_dn_v2: Vec<(u16, u16, f32, u32)>,
    loop_up_v2: Vec<(u16, u16, f32, u32)>,
    loop_dn_entries_v3: Vec<V3DecodedEntry>,
    loop_dn_segs_v3: Vec<V3DecodedSeg>,
    loop_up_entries_v3: Vec<V3DecodedEntry>,
    loop_up_segs_v3: Vec<V3DecodedSeg>,
    loop_dn_eval_v3: Vec<(u16, u16, f64, SegF32, u32)>,
    loop_up_eval_v3: Vec<(u16, u16, f64, SegF32, u32)>,
    loop_dist: Vec<(f64, u32)>,
    loop_prev: Vec<usize>,
    loop_visited: Vec<bool>,
    loop_path: Vec<usize>,
}

impl UnpackScratch {
    pub(super) fn bytes(&self) -> usize {
        self.stack.capacity() * std::mem::size_of::<UnpackTask>()
            + (self.left.capacity() + self.right.capacity()) * std::mem::size_of::<(u16, f32)>()
            + (self.left_v2.capacity() + self.right_v2.capacity()) * std::mem::size_of::<(u16, f32, u32)>()
            + (self.left_v3.capacity() + self.right_v3.capacity()) * std::mem::size_of::<(u16, SegF32, u32)>()
            + self.cold_unpack.bytes()
            + self.cold_loop_z.bytes()
            + self.cold_unpack_v3.bytes()
            + self.cold_loop_z_v3.bytes()
            + (self.loop_t_raw.capacity() + self.loop_cost.capacity()) * std::mem::size_of::<f64>()
            + self.loop_turns.capacity() * std::mem::size_of::<f32>()
            + self.loop_wit.capacity() * std::mem::size_of::<LoopWitness>()
            + self.loop_wit_v2.capacity() * std::mem::size_of::<LoopWitnessV2>()
            + self.loop_wit_v3.capacity() * std::mem::size_of::<LoopWitnessV3>()
            + (self.loop_down_entries.capacity() + self.loop_up_entries.capacity()) * std::mem::size_of::<Entry>()
            + (self.loop_dn_v2.capacity() + self.loop_up_v2.capacity()) * std::mem::size_of::<(u16, u16, f32, u32)>()
            + (self.loop_dn_entries_v3.capacity() + self.loop_up_entries_v3.capacity()) * std::mem::size_of::<V3DecodedEntry>()
            + (self.loop_dn_segs_v3.capacity() + self.loop_up_segs_v3.capacity()) * std::mem::size_of::<V3DecodedSeg>()
            + (self.loop_dn_eval_v3.capacity() + self.loop_up_eval_v3.capacity()) * std::mem::size_of::<(u16, u16, f64, SegF32, u32)>()
            + self.loop_dist.capacity() * std::mem::size_of::<(f64, u32)>()
            + (self.loop_prev.capacity() + self.loop_path.capacity()) * std::mem::size_of::<usize>()
            + self.loop_visited.capacity() * std::mem::size_of::<bool>()
    }
}

/// Maximum `u32` edge IDs held in [`UnpackCache::arena`] (4 MiB).
const MAX_CACHE_ARENA: usize = 1_048_576;
/// Maximum cached shortcut keys in [`UnpackCache::index`].
const MAX_CACHE_ENTRIES: usize = 32_768;
/// Shortest unpacked slice worth caching (skips 1-edge direct leaves and tiny splits).
const MIN_CACHE_SLICE: usize = 4;
/// Longest unpacked slice cached (avoids superlinear `O(L * D)` arena blow-up).
const MAX_CACHE_SLICE: usize = 4096;
/// Hard cap on the explicit iterative unpacking work stack (handles > 80k-deep
/// elimination trees on the heap without overflowing thread stacks).
const MAX_UNPACK_STACK: usize = 262_144;

/// Bounded per-query cache mapping `(u, v, a, b)` shortcuts to their unpacked
/// directed edge slices in `arena`, amortizing repeated top-separator unpacking
/// across `1 × N` and `M × N` matrix targets.
type CacheKey = (u32, u32, u16, u16, u64);

#[derive(Default)]
pub(crate) struct UnpackCache {
    index: std::collections::HashMap<CacheKey, (u32, u32)>,
    arena: Vec<u32>,
    scratch: UnpackScratch,
}

impl UnpackCache {
    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.arena.clear();
        self.scratch.stack.clear();
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get(&self, key: (u32, u32, u16, u16)) -> Option<&[u32]> {
        cache_get(&self.index, &self.arena, (key.0, key.1, key.2, key.3, 0))
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, key: (u32, u32, u16, u16), added: &[u32]) {
        cache_insert(&mut self.index, &mut self.arena, (key.0, key.1, key.2, key.3, 0), added);
    }

    pub(crate) fn bytes(&self) -> usize {
        self.index.capacity() * std::mem::size_of::<(CacheKey, (u32, u32))>() + self.arena.capacity() * 4 + self.scratch.bytes()
    }
}

pub(super) struct CacheRef<'a> {
    index: &'a mut std::collections::HashMap<CacheKey, (u32, u32)>,
    arena: &'a mut Vec<u32>,
}

#[inline]
fn cache_get<'a>(index: &std::collections::HashMap<CacheKey, (u32, u32)>, arena: &'a [u32], key: CacheKey) -> Option<&'a [u32]> {
    let &(off, len) = index.get(&key)?;
    let start = off as usize;
    let end = start + len as usize;
    Some(&arena[start..end])
}

#[inline]
fn cache_insert(index: &mut std::collections::HashMap<CacheKey, (u32, u32)>, arena: &mut Vec<u32>, key: CacheKey, added: &[u32]) {
    let len = added.len();
    if !(MIN_CACHE_SLICE..=MAX_CACHE_SLICE).contains(&len) {
        return;
    }
    if index.len() >= MAX_CACHE_ENTRIES || index.contains_key(&key) {
        return;
    }
    let Some(new_len) = arena.len().checked_add(len) else {
        return;
    };
    if new_len > MAX_CACHE_ARENA {
        return;
    }
    let off = arena.len() as u32;
    arena.extend_from_slice(added);
    index.insert(key, (off, len as u32));
}

#[inline(always)]
pub(super) fn public_weight_fast(g: &Graph, is_car: bool, reader: &mut MetricReader<'_, '_>, de: u32) -> f32 {
    if is_car && crate::car::way(g, de).is_some_and(|c| crate::car::ends_only(c, de)) {
        return INF;
    }
    reader.weight(de)
}

/// Evaluates `T^*_z[p, q]` for a single `(p, q)` pair at rank `z`.
#[inline]
fn closed_turn_entry(tt: &TurnTable, g: &Graph, m: &Metric, z: u32, node_z: u32, p: u16, q: u16) -> f32 {
    let arcs = g.out_arcs(node_z);
    let mut best = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if tt.has_loop(z) {
        for &le in tt.loops_at(z) {
            if le.p == p && le.q == q && le.w < best {
                best = le.w;
            }
        }
    }
    best
}

/// Fast `(offset, count)` for arc `arc_idx` belonging to lower rank `x`,
/// summing from whichever end of `x`'s upward list is closer (`SWTTCH01`).
#[inline]
pub(super) fn arc_entry_range_fast(tt: &TurnTable, x: u32, arc_idx: u32, upward: bool) -> (usize, usize) {
    let v1 = tt.v1().expect("arc_entry_range_fast is V1-only");
    let h = &*tt.topology;
    let z_first = h.up_first[x as usize] as usize;
    let z_end = h.up_first[x as usize + 1] as usize;
    let idx = arc_idx as usize;
    let (node_first, arc_len, long) = if upward {
        (&*v1.up_node_first, &*v1.up_arc_len, &*v1.up_long)
    } else {
        (&*v1.down_node_first, &*v1.down_arc_len, &*v1.down_long)
    };
    if long.is_empty() {
        let cnt = usize::from(arc_len[idx]);
        let off = if idx - z_first <= z_end - idx {
            let mut o = node_first[x as usize] as usize;
            for &b in &arc_len[z_first..idx] {
                o += usize::from(b);
            }
            o
        } else {
            let mut o = node_first[x as usize + 1] as usize;
            for &b in &arc_len[idx..z_end] {
                o -= usize::from(b);
            }
            o
        };
        (off, cnt)
    } else {
        v1.arc_entry_range(h, x, arc_idx, upward)
    }
}

/// Runs the iterative heap-backed unpacker until `sc.stack` drains, enforcing
/// strict witness cost upper bounds and safety caps without OS recursion.
pub(super) fn run_unpack(
    ctx: &UnpackCtx<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    cache: Option<CacheRef<'_>>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let mut steps = 0usize;
    run_unpack_inner(ctx, reader, sc, cache, &mut steps, out)
}

fn run_unpack_inner(
    ctx: &UnpackCtx<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    mut cache: Option<CacheRef<'_>>,
    steps: &mut usize,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);

    while let Some(task) = sc.stack.pop() {
        *steps += 1;
        if *steps > max_steps || out.len() > max_edges || sc.stack.len() > MAX_UNPACK_STACK {
            return Err(());
        }
        match task {
            UnpackTask::EmitEdge(de) => {
                if out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
            }
            UnpackTask::FinishCache { key, start_len } => {
                if let Some(c) = cache.as_mut() {
                    cache_insert(c.index, c.arena, key, &out[start_len..]);
                }
            }
            UnpackTask::Shortcut(task) => {
                if let Some(c) = cache.as_ref()
                    && let Some(slice) = cache_get(c.index, c.arena, (task.u, task.v, task.a, task.b, 0))
                {
                    if out.len().saturating_add(slice.len()) > max_edges {
                        return Err(());
                    }
                    out.extend_from_slice(slice);
                    continue;
                }
                step_unpack_shortcut(ctx, reader, task, cache.is_some(), max_edges, sc, out)?;
            }
            UnpackTask::TurnLoop { z, p, q } => step_unpack_turn_loop(ctx, reader, z, p, q, sc)?,
            UnpackTask::ShortcutV2(_) | UnpackTask::TurnLoopV2 { .. } | UnpackTask::ShortcutV3(_) | UnpackTask::TurnLoopV3 { .. } => return Err(()),
        }
    }
    Ok(())
}

/// Level-by-level wavefront shortcut unpacker used only when the climb or
/// unpack warm-gate detected cold pages (`cold.any()`) and no unpack cache is
/// active.
///
/// Expands all shortcuts at the current tree level after issuing batched
/// `MADV_WILLNEED` prefetch waves across `down` and witness `.tt`/`.swmap`
/// entries, emitting the exact same directed edge sequence as [`run_unpack`].
pub(super) fn run_unpack_cold(
    ctx: &UnpackCtx<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    pf: &mut PrefetchScratch,
    cold: Coldness,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);
    let mut steps = 0usize;
    let mut wave = 0usize;

    pf.unpack_cur.clear();
    pf.unpack_cur.extend(sc.stack.drain(..).rev());

    while !pf.unpack_cur.is_empty() {
        // Stream leading completed edges directly into `out` so they are never
        // copied across subsequent levels.
        let mut start = 0usize;
        while start < pf.unpack_cur.len() {
            if let UnpackTask::EmitEdge(de) = pf.unpack_cur[start] {
                steps += 1;
                if steps > max_steps || out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
                start += 1;
            } else {
                break;
            }
        }
        if start == pf.unpack_cur.len() {
            break;
        }

        // After `MAX_UNPACK_WAVES` levels (e.g. pathological deep comb trees) or
        // once the per-query prefetch byte budget is exhausted, hand remaining
        // tasks straight back to ordinary DFS unpacking while carrying `steps`
        // continuously so total work enforces the exact same cap.
        if wave >= MAX_UNPACK_WAVES || pf.budget_exhausted() {
            sc.stack.clear();
            sc.stack.extend(pf.unpack_cur[start..].iter().copied().rev());
            pf.unpack_cur.clear();
            return run_unpack_inner(ctx, reader, sc, None, &mut steps, out);
        }

        // Split-borrow `pf` by taking `unpack_cur` temporarily so
        // `prefetch_unpack_wave` can reuse `pf.ranges` and `pf.unpack_witnesses`
        // with zero allocations.
        let cur = std::mem::take(&mut pf.unpack_cur);
        prefetch_unpack_wave(ctx.tt, ctx.g, ctx.m, ctx.order, cold, &cur[start..], pf);

        pf.unpack_next.clear();
        let mut pending_work = 0usize;
        let mut pending_emitted = 0usize;
        for &task in &cur[start..] {
            match task {
                UnpackTask::EmitEdge(de) => {
                    pending_emitted += 1;
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pf.unpack_next.push(UnpackTask::EmitEdge(de));
                }
                UnpackTask::FinishCache { .. } => {}
                UnpackTask::Shortcut(st) => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    pf.unpack_emitted.clear();
                    if step_unpack_shortcut(ctx, reader, st, false, max_edges, sc, &mut pf.unpack_emitted).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pending_emitted += pf.unpack_emitted.len();
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for &de in &pf.unpack_emitted {
                        pf.unpack_next.push(UnpackTask::EmitEdge(de));
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::TurnLoop { z, p, q } => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    if step_unpack_turn_loop(ctx, reader, z, p, q, sc).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::ShortcutV2(_) | UnpackTask::TurnLoopV2 { .. } | UnpackTask::ShortcutV3(_) | UnpackTask::TurnLoopV3 { .. } => {
                    pf.unpack_cur = cur;
                    return Err(());
                }
            }
            // Enforce `MAX_UNPACK_STACK` on pending work (non-`EmitEdge` tasks)
            // rather than buffered completed edges so long routes can never
            // falsely trigger `UnpackFallback` when DFS `run_unpack` succeeds.
            if pending_work > MAX_UNPACK_STACK || out.len().saturating_add(pending_emitted) > max_edges {
                pf.unpack_cur = cur;
                return Err(());
            }
        }

        pf.unpack_cur = cur;
        std::mem::swap(&mut pf.unpack_cur, &mut pf.unpack_next);
        pf.unpack_next.clear();
        wave += 1;
    }

    pf.unpack_cur.clear();
    pf.unpack_next.clear();
    Ok(())
}

struct HalfArcSlice<'a> {
    ports: &'a [u8],
    weights: &'a [f32],
    wide: &'a [[u32; 2]],
}

#[inline(always)]
fn collect_witness_half<const MATCH_A: bool>(arc: HalfArcSlice<'_>, off: usize, cnt: usize, port_target: u16, bound_w: f64, dst: &mut Vec<(u16, f32)>) {
    dst.clear();
    if arc.wide.is_empty() {
        if port_target < 16 {
            let target_u8 = port_target as u8;
            for idx in off..off + cnt {
                let c = arc.ports[idx];
                let matched = if MATCH_A { (c >> 4) == target_u8 } else { (c & 0x0F) == target_u8 };
                if matched {
                    let w = arc.weights[idx];
                    if f64::from(w) <= bound_w {
                        let other = if MATCH_A { c & 0x0F } else { c >> 4 };
                        dst.push((u16::from(other), w));
                    }
                }
            }
        }
    } else {
        for idx in off..off + cnt {
            let (ea, eb) = unpack_ports(arc.ports[idx], idx, arc.wide);
            let (matched, other) = if MATCH_A { (ea == port_target, eb) } else { (eb == port_target, ea) };
            if matched {
                let w = arc.weights[idx];
                if f64::from(w) <= bound_w {
                    dst.push((other, w));
                }
            }
        }
    }
}

#[inline]
fn is_direct_leaf(ctx: &UnpackCtx<'_, '_>, reader: &mut MetricReader<'_, '_>, first_de: u32, last_de: u32, expected_w: f32) -> bool {
    if first_de != last_de || !expected_w.is_finite() || expected_w < 0.0 {
        return false;
    }
    let w = public_weight_fast(ctx.g, ctx.is_car, reader, first_de);
    let bound = f64::from(expected_w) * (1.0 + 1e-5) + 1e-5;
    let thresh = (f64::from(expected_w) + 2.0 * f64::from(expected_w.abs() * f32::EPSILON).max(1e-7)).min(bound);
    w.is_finite() && f64::from(w) <= thresh
}

/// One non-recursive step unpacking shortcut `W_{u -> v}[a, b]` (with stored
/// cost `expected_w`) into either a direct edge or lower-triangle subtasks.
/// Enforces `best_cost <= bound_w` so missing witnesses never silently select
/// a suboptimal path or poison `UnpackCache`.
fn step_unpack_shortcut(
    ctx: &UnpackCtx<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    task: ShortcutTask,
    with_cache: bool,
    max_edges: usize,
    sc: &mut UnpackScratch,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let ShortcutTask {
        u,
        v,
        a,
        b,
        first_de,
        last_de,
        expected_w,
        upward,
    } = task;
    if !expected_w.is_finite() || expected_w < 0.0 {
        return Err(());
    }
    let (tt, g, m, is_car, order) = (ctx.tt, ctx.g, ctx.m, ctx.is_car, ctx.order);
    let start_len = out.len();
    let lo = if upward { u } else { v };
    let hi = if upward { v } else { u };
    let bound_w = f64::from(expected_w) * (1.0 + 1e-5) + 1e-5;
    let target_thresh = (f64::from(expected_w) + 2.0 * f64::from(expected_w.abs() * f32::EPSILON).max(1e-7)).min(bound_w);

    enum Choice {
        None,
        Direct(u32),
        Split {
            z: u32,
            p_z: u16,
            q_z: u16,
            left_last_de: u32,
            right_first_de: u32,
            w1: f32,
            w2: f32,
            used_loop: bool,
        },
    }

    let mut best_cost = f64::INFINITY;
    let mut choice = Choice::None;

    if first_de == last_de {
        let w = public_weight_fast(g, is_car, reader, first_de);
        if w.is_finite() {
            let wf = f64::from(w);
            if wf <= bound_w {
                best_cost = wf;
                choice = Choice::Direct(first_de);
                if best_cost <= target_thresh {
                    if out.len() >= max_edges {
                        return Err(());
                    }
                    out.push(first_de);
                    return Ok(());
                }
            }
        }
    }

    // Intersect `down.into(lo)` and `down.into(hi)` (both strictly ascending)
    // in descending rank order so high-rank separator witnesses are found first
    // with sequential L1 reads instead of random `up_head` binary searches.
    let (Some(v1), Some(down)) = (tt.v1(), tt.down.as_deref()) else {
        return Err(());
    };
    let lo_a = down.first[lo as usize] as usize;
    let lo_b = down.first[lo as usize + 1] as usize;
    let hi_a = down.first[hi as usize] as usize;
    let hi_b = down.first[hi as usize + 1] as usize;
    let lo_heads = &down.head[lo_a..lo_b];
    let lo_arcs = &down.arc[lo_a..lo_b];
    let hi_heads_all = &down.head[hi_a..hi_b];
    let hi_len = if !hi_heads_all.is_empty() && hi_heads_all[hi_heads_all.len() - 1] >= lo {
        hi_heads_all.partition_point(|&z| z < lo)
    } else {
        hi_heads_all.len()
    };
    let hi_heads = &hi_heads_all[..hi_len];
    let hi_arcs = &down.arc[hi_a..hi_a + hi_len];

    let dn_ports = &*v1.down_ports;
    let dn_weights = &*v1.down_weights;
    let dn_wide = &*v1.down_wide;
    let up_ports = &*v1.up_ports;
    let up_weights = &*v1.up_weights;
    let up_wide = &*v1.up_wide;
    let single_fast = dn_wide.is_empty() && up_wide.is_empty() && v1.down_long.is_empty() && v1.up_long.is_empty() && a < 16 && b < 16;

    let mut i = lo_heads.len();
    let mut j = hi_heads.len();
    'scan: while i > 0 && j > 0 {
        let zl = lo_heads[i - 1];
        let zh = hi_heads[j - 1];
        if zl != zh {
            if zl > zh {
                i -= 1;
                if i > 8 && i > j * 4 {
                    i = lo_heads[..i].partition_point(|&z| z <= zh);
                }
            } else {
                j -= 1;
                if j > 8 && j > i * 4 {
                    j = hi_heads[..j].partition_point(|&z| z <= zl);
                }
            }
            continue;
        }
        i -= 1;
        j -= 1;
        let z = zl;
        let z_lo = lo_arcs[i];
        let z_hi = hi_arcs[j];
        let (z_u_arc, z_v_arc) = if upward { (z_lo, z_hi) } else { (z_hi, z_lo) };
        let len_u = v1.down_arc_len[z_u_arc as usize];
        let len_v = v1.up_arc_len[z_v_arc as usize];
        if len_u == 0 || len_v == 0 {
            continue;
        }

        // Fast inline path when both witness arcs carry a single entry (~60% of candidates).
        if single_fast && len_u == 1 && len_v == 1 {
            let (off_u, _) = arc_entry_range_fast(tt, z, z_u_arc, false);
            let cu = dn_ports[off_u];
            if (cu >> 4) != a as u8 {
                continue;
            }
            let w1 = dn_weights[off_u];
            if f64::from(w1) > bound_w {
                continue;
            }
            let (off_v, _) = arc_entry_range_fast(tt, z, z_v_arc, true);
            let cv = up_ports[off_v];
            if (cv & 0x0F) != b as u8 {
                continue;
            }
            let w2 = up_weights[off_v];
            let sum_w = f64::from(w1) + f64::from(w2);
            if sum_w > bound_w || sum_w >= best_cost {
                continue;
            }
            let p_z = u16::from(cu & 0x0F);
            let q_z = u16::from(cv >> 4);
            let arcs_z = g.out_arcs(order[z as usize]);
            let left_last_de = arcs_z[p_z as usize] ^ 1;
            let right_first_de = arcs_z[q_z as usize];
            let mut best_t = m.turn(left_last_de, right_first_de);
            let mut used_loop = false;
            if tt.has_loop(z) {
                for &le in tt.loops_at(z) {
                    if le.p == p_z && le.q == q_z && le.w < best_t {
                        best_t = le.w;
                        used_loop = true;
                    }
                }
            }
            if best_t.is_finite() {
                let cand = sum_w + f64::from(best_t);
                if cand < best_cost && cand <= bound_w {
                    best_cost = cand;
                    choice = Choice::Split {
                        z,
                        p_z,
                        q_z,
                        left_last_de,
                        right_first_de,
                        w1,
                        w2,
                        used_loop,
                    };
                    if best_cost <= target_thresh {
                        break 'scan;
                    }
                }
            }
            continue;
        }

        // Scan `z_u_arc` (downward) and `z_v_arc` (upward) checking ports before weights.
        let (off_u, cnt_u) = arc_entry_range_fast(tt, z, z_u_arc, false);
        let dn_half = HalfArcSlice {
            ports: dn_ports,
            weights: dn_weights,
            wide: dn_wide,
        };
        collect_witness_half::<true>(dn_half, off_u, cnt_u, a, bound_w, &mut sc.left);
        if sc.left.is_empty() {
            continue;
        }

        let (off_v, cnt_v) = arc_entry_range_fast(tt, z, z_v_arc, true);
        let up_half = HalfArcSlice {
            ports: up_ports,
            weights: up_weights,
            wide: up_wide,
        };
        collect_witness_half::<false>(up_half, off_v, cnt_v, b, bound_w, &mut sc.right);
        if sc.right.is_empty() {
            continue;
        }

        let node_z = order[z as usize];
        let arcs_z = g.out_arcs(node_z);
        let z_has_loop = tt.has_loop(z);
        let mut loops_z: Option<&[LoopEntry]> = None;
        for &(p_z, w1) in &sc.left {
            for &(q_z, w2) in &sc.right {
                let sum_w = f64::from(w1) + f64::from(w2);
                // Turns are nonnegative, so any witness must satisfy `w1 + w2 <= bound_w`.
                if sum_w > bound_w || sum_w >= best_cost {
                    continue;
                }
                let left_last_de = arcs_z[p_z as usize] ^ 1;
                let right_first_de = arcs_z[q_z as usize];
                let mut best_t = m.turn(left_last_de, right_first_de);
                let mut used_loop = false;
                if z_has_loop {
                    let lz = *loops_z.get_or_insert_with(|| tt.loops_at(z));
                    for &le in lz {
                        if le.p == p_z && le.q == q_z && le.w < best_t {
                            best_t = le.w;
                            used_loop = true;
                        }
                    }
                }
                if best_t.is_finite() {
                    let cand = sum_w + f64::from(best_t);
                    if cand < best_cost && cand <= bound_w {
                        best_cost = cand;
                        choice = Choice::Split {
                            z,
                            p_z,
                            q_z,
                            left_last_de,
                            right_first_de,
                            w1,
                            w2,
                            used_loop,
                        };
                        if best_cost <= target_thresh {
                            break 'scan;
                        }
                    }
                }
            }
        }
    }

    if !best_cost.is_finite() || best_cost > bound_w {
        return Err(());
    }

    match choice {
        Choice::Direct(de) => {
            if out.len() >= max_edges {
                return Err(());
            }
            out.push(de);
            Ok(())
        }
        Choice::Split {
            z,
            p_z,
            q_z,
            left_last_de,
            right_first_de,
            w1,
            w2,
            used_loop,
        } => {
            // Push in reverse execution order: (u -> z), optional loop(z), (z -> v),
            // with `FinishCache` running only after all children succeed.
            if with_cache {
                sc.stack.push(UnpackTask::FinishCache {
                    key: (u, v, a, b, 0),
                    start_len,
                });
            }
            if is_direct_leaf(ctx, reader, right_first_de, last_de, w2) {
                sc.stack.push(UnpackTask::EmitEdge(last_de));
            } else {
                sc.stack.push(UnpackTask::Shortcut(ShortcutTask {
                    u: z,
                    v,
                    a: q_z,
                    b,
                    first_de: right_first_de,
                    last_de,
                    expected_w: w2,
                    upward: true,
                }));
            }
            if used_loop {
                sc.stack.push(UnpackTask::TurnLoop { z, p: p_z, q: q_z });
            }
            if is_direct_leaf(ctx, reader, first_de, left_last_de, w1) {
                if out.len() >= max_edges {
                    return Err(());
                }
                out.push(first_de);
            } else {
                sc.stack.push(UnpackTask::Shortcut(ShortcutTask {
                    u,
                    v: z,
                    a,
                    b: p_z,
                    first_de,
                    last_de: left_last_de,
                    expected_w: w1,
                    upward: false,
                }));
            }
            Ok(())
        }
        Choice::None => Err(()),
    }
}

/// One non-recursive step unpacking lower-loop excursion(s) inside `T^*_z[p, q]`
/// when a loop through lower-ranked junctions or a self-loop stretch strictly
/// beats the direct turn. Enforces `dist[goal] <= target_w * (1 + 1e-5) + 1e-5`.
fn step_unpack_turn_loop(ctx: &UnpackCtx<'_, '_>, reader: &mut MetricReader<'_, '_>, z: u32, p: u16, q: u16, sc: &mut UnpackScratch) -> Result<(), ()> {
    let (tt, g, m, is_car, order) = (ctx.tt, ctx.g, ctx.m, ctx.is_car, ctx.order);
    if !tt.has_loop(z) {
        return Ok(());
    }
    let Some(LoopEntry { w: target_w, .. }) = tt.loops_at(z).iter().copied().find(|le| le.p == p && le.q == q) else {
        return Ok(());
    };
    if !target_w.is_finite() || target_w < 0.0 {
        return Err(());
    }
    let node_z = order[z as usize];
    let arcs = g.out_arcs(node_z);
    let d = arcs.len();
    let raw_direct = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if raw_direct.is_finite() && f64::from(raw_direct) <= f64::from(target_w) {
        return Ok(());
    }

    sc.loop_t_raw.clear();
    sc.loop_t_raw.resize(d * d, f64::INFINITY);
    for (pi, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !public_weight_fast(g, is_car, reader, in_de).is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, &mut sc.loop_turns, |_, out_de| public_weight_fast(g, is_car, reader, out_de).is_finite());
        for (qi, &t) in sc.loop_turns.iter().enumerate() {
            if t.is_finite() {
                sc.loop_t_raw[pi * d + qi] = f64::from(t);
            }
        }
    }

    sc.loop_cost.clear();
    sc.loop_cost.resize(d * d, f64::INFINITY);
    sc.loop_wit.clear();
    sc.loop_wit.resize(d * d, LoopWitness::None);

    for (qi, &de) in arcs.iter().enumerate() {
        if g.head(de) == node_z {
            let w = public_weight_fast(g, is_car, reader, de);
            if w.is_finite()
                && let Some(pi) = arcs.iter().position(|&other| other == de ^ 1)
            {
                let idx = qi * d + pi;
                if f64::from(w) < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = f64::from(w);
                    sc.loop_wit[idx] = LoopWitness::SelfLoop(de);
                }
            }
        }
    }

    let (Some(v1), Some(down)) = (tt.v1(), tt.down.as_deref()) else {
        return Err(());
    };
    for (w, wz_arc) in down.into(z) {
        if w >= z || v1.down_arc_len[wz_arc as usize] == 0 || v1.up_arc_len[wz_arc as usize] == 0 {
            continue;
        }
        let node_w = order[w as usize];
        sc.loop_down_entries.clear();
        sc.loop_down_entries.extend(tt.arc_entries(w, wz_arc, false));
        sc.loop_up_entries.clear();
        sc.loop_up_entries.extend(tt.arc_entries(w, wz_arc, true));
        for &e1 in &sc.loop_down_entries {
            for &e2 in &sc.loop_up_entries {
                let t = closed_turn_entry(tt, g, m, w, node_w, e1.b, e2.a);
                if !t.is_finite() {
                    continue;
                }
                let cand = f64::from(e1.w) + f64::from(t) + f64::from(e2.w);
                let idx = e1.a as usize * d + e2.b as usize;
                if cand < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = cand;
                    sc.loop_wit[idx] = LoopWitness::Excursion {
                        w,
                        p_w: e1.b,
                        q_w: e2.a,
                        w1: e1.w,
                        w2: e2.w,
                    };
                }
            }
        }
    }

    let nv = 2 * d;
    sc.loop_dist.clear();
    sc.loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
    sc.loop_prev.clear();
    sc.loop_prev.resize(nv, usize::MAX);
    sc.loop_visited.clear();
    sc.loop_visited.resize(nv, false);
    sc.loop_dist[p as usize] = (0.0, 0);
    let goal = d + q as usize;

    for _ in 0..nv {
        let mut best_u = usize::MAX;
        let mut best_d = (f64::INFINITY, u32::MAX);
        for u in 0..nv {
            if !sc.loop_visited[u] && (sc.loop_dist[u].0 < best_d.0 || (sc.loop_dist[u].0 == best_d.0 && sc.loop_dist[u].1 < best_d.1)) {
                best_d = sc.loop_dist[u];
                best_u = u;
            }
        }
        if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
            break;
        }
        sc.loop_visited[best_u] = true;
        if best_u < d {
            let row = &sc.loop_t_raw[best_u * d..(best_u + 1) * d];
            for (qi, &t) in row.iter().enumerate() {
                if !t.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + t, best_d.1 + 1);
                let dst_v = d + qi;
                if cand.0 < sc.loop_dist[dst_v].0 || (cand.0 == sc.loop_dist[dst_v].0 && cand.1 < sc.loop_dist[dst_v].1) {
                    sc.loop_dist[dst_v] = cand;
                    sc.loop_prev[dst_v] = best_u;
                }
            }
        } else {
            let qi = best_u - d;
            let row = &sc.loop_cost[qi * d..(qi + 1) * d];
            for (pi, &l) in row.iter().enumerate() {
                if !l.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + l, best_d.1 + 1);
                if cand.0 < sc.loop_dist[pi].0 || (cand.0 == sc.loop_dist[pi].0 && cand.1 < sc.loop_dist[pi].1) {
                    sc.loop_dist[pi] = cand;
                    sc.loop_prev[pi] = best_u;
                }
            }
        }
    }

    let bound_w = f64::from(target_w) * (1.0 + 1e-5) + 1e-5;
    if !sc.loop_dist[goal].0.is_finite() || sc.loop_dist[goal].0 > bound_w {
        return Err(());
    }

    sc.loop_path.clear();
    let mut cur = goal;
    while cur != p as usize {
        sc.loop_path.push(cur);
        cur = sc.loop_prev[cur];
        if cur == usize::MAX || sc.loop_path.len() > nv {
            return Err(());
        }
    }
    sc.loop_path.push(p as usize);
    sc.loop_path.reverse();

    for win in sc.loop_path.windows(2).rev() {
        if win[0] >= d && win[1] < d {
            let qi = (win[0] - d) as u16;
            let pi = win[1] as u16;
            match sc.loop_wit[qi as usize * d + pi as usize] {
                LoopWitness::SelfLoop(de) => sc.stack.push(UnpackTask::EmitEdge(de)),
                LoopWitness::Excursion { w, p_w, q_w, w1, w2 } => {
                    // Push in reverse execution order: (z -> w), loop(w), (w -> z).
                    let arcs_w = g.out_arcs(order[w as usize]);
                    sc.stack.push(UnpackTask::Shortcut(ShortcutTask {
                        u: w,
                        v: z,
                        a: q_w,
                        b: pi,
                        first_de: arcs_w[q_w as usize],
                        last_de: arcs[pi as usize] ^ 1,
                        expected_w: w2,
                        upward: true,
                    }));
                    if tt.has_loop(w) {
                        sc.stack.push(UnpackTask::TurnLoop { z: w, p: p_w, q: q_w });
                    }
                    sc.stack.push(UnpackTask::Shortcut(ShortcutTask {
                        u: z,
                        v: w,
                        a: qi,
                        b: p_w,
                        first_de: arcs[qi as usize],
                        last_de: arcs_w[p_w as usize] ^ 1,
                        expected_w: w1,
                        upward: false,
                    }));
                }
                LoopWitness::None => return Err(()),
            }
        }
    }
    Ok(())
}

fn unpack_task_with_cache(ctx: &UnpackCtx<'_, '_>, initial: UnpackTask, cache: Option<&mut UnpackCache>, out: &mut Vec<u32>) -> Result<(), ()> {
    let mut reader = ctx.m.fast_reader();
    match cache {
        Some(c) => {
            c.scratch.stack.clear();
            c.scratch.stack.push(initial);
            run_unpack(
                ctx,
                &mut reader,
                &mut c.scratch,
                Some(CacheRef {
                    index: &mut c.index,
                    arena: &mut c.arena,
                }),
                out,
            )
        }
        None => {
            let mut sc = UnpackScratch::default();
            sc.stack.push(initial);
            run_unpack(ctx, &mut reader, &mut sc, None, out)
        }
    }
}

pub(crate) fn unpack_shortcut_with_cache(ctx: &UnpackCtx<'_, '_>, spec: ShortcutSpec, cache: Option<&mut UnpackCache>, out: &mut Vec<u32>) -> Result<(), ()> {
    let initial = UnpackTask::Shortcut(ShortcutTask::from_spec(ctx.g, ctx.order, spec));
    unpack_task_with_cache(ctx, initial, cache, out)
}

pub(crate) fn unpack_turn_loop_with_cache(
    ctx: &UnpackCtx<'_, '_>,
    z: u32,
    p: u16,
    q: u16,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_task_with_cache(ctx, UnpackTask::TurnLoop { z, p, q }, cache, out)
}

// ============================================================================
// SWTTCH02 O(1) `mid_pos` Shortcut Unpacking & Direct `loop_wits` Expansion
// ============================================================================

#[inline]
fn find_cold_arc(up_head_pos: &[u32], target_pos: u32) -> Option<usize> {
    if up_head_pos.len() <= 16 {
        up_head_pos.iter().position(|&y| y == target_pos)
    } else {
        // Strictly descending order.
        up_head_pos.binary_search_by(|&y| target_pos.cmp(&y)).ok()
    }
}

/// Runs the iterative heap-backed `SWTTCH02` unpacker until `sc.stack` drains.
pub(super) fn run_unpack_v2(
    ctx: &UnpackCtxV2<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    cache: Option<CacheRef<'_>>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let mut steps = 0usize;
    run_unpack_v2_inner(ctx, reader, sc, cache, &mut steps, out)
}

fn run_unpack_v2_inner(
    ctx: &UnpackCtxV2<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    mut cache: Option<CacheRef<'_>>,
    steps: &mut usize,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);

    while let Some(task) = sc.stack.pop() {
        *steps += 1;
        if *steps > max_steps || out.len() > max_edges || sc.stack.len() > MAX_UNPACK_STACK {
            return Err(());
        }
        match task {
            UnpackTask::EmitEdge(de) => {
                if out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
            }
            UnpackTask::FinishCache { key, start_len } => {
                if let Some(c) = cache.as_mut() {
                    cache_insert(c.index, c.arena, key, &out[start_len..]);
                }
            }
            UnpackTask::ShortcutV2(st) => {
                if st.mid_pos != NONE
                    && let Some(c) = cache.as_ref()
                    && let Some(slice) = cache_get(c.index, c.arena, (st.u_pos, st.v_pos, st.a, st.b, 0))
                {
                    if out.len().saturating_add(slice.len()) > max_edges {
                        return Err(());
                    }
                    out.extend_from_slice(slice);
                    continue;
                }
                step_unpack_shortcut_v2(ctx, st, cache.is_some(), max_edges, sc, out)?;
            }
            UnpackTask::TurnLoopV2 { z_pos, p, q } => step_unpack_turn_loop_v2(ctx, reader, z_pos, p, q, sc)?,
            UnpackTask::Shortcut(_) | UnpackTask::TurnLoop { .. } | UnpackTask::ShortcutV3(_) | UnpackTask::TurnLoopV3 { .. } => return Err(()),
        }
    }
    Ok(())
}

/// Level-by-level wavefront `SWTTCH02` unpacker used when the climb or unpack
/// warm gate detected cold pages (`cold.any()`).
pub(super) fn run_unpack_cold_v2(
    ctx: &UnpackCtxV2<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    pf: &mut PrefetchScratch,
    cold: Coldness,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);
    let mut steps = 0usize;
    let mut wave = 0usize;

    pf.unpack_cur.clear();
    pf.unpack_cur.extend(sc.stack.drain(..).rev());

    while !pf.unpack_cur.is_empty() {
        let mut start = 0usize;
        while start < pf.unpack_cur.len() {
            if let UnpackTask::EmitEdge(de) = pf.unpack_cur[start] {
                steps += 1;
                if steps > max_steps || out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
                start += 1;
            } else {
                break;
            }
        }
        if start == pf.unpack_cur.len() {
            break;
        }

        if wave >= MAX_UNPACK_WAVES || pf.budget_exhausted() {
            sc.stack.clear();
            sc.stack.extend(pf.unpack_cur[start..].iter().copied().rev());
            pf.unpack_cur.clear();
            return run_unpack_v2_inner(ctx, reader, sc, None, &mut steps, out);
        }

        let cur = std::mem::take(&mut pf.unpack_cur);
        prefetch_unpack_wave_v2(ctx.v2, ctx.g, ctx.m, cold, &cur[start..], pf);

        pf.unpack_next.clear();
        let mut pending_work = 0usize;
        let mut pending_emitted = 0usize;
        for &task in &cur[start..] {
            match task {
                UnpackTask::EmitEdge(de) => {
                    pending_emitted += 1;
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pf.unpack_next.push(UnpackTask::EmitEdge(de));
                }
                UnpackTask::FinishCache { .. } => {}
                UnpackTask::ShortcutV2(st) => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    pf.unpack_emitted.clear();
                    if step_unpack_shortcut_v2(ctx, st, false, max_edges, sc, &mut pf.unpack_emitted).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pending_emitted += pf.unpack_emitted.len();
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for &de in &pf.unpack_emitted {
                        pf.unpack_next.push(UnpackTask::EmitEdge(de));
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::TurnLoopV2 { z_pos, p, q } => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    if step_unpack_turn_loop_v2(ctx, reader, z_pos, p, q, sc).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::Shortcut(_) | UnpackTask::TurnLoop { .. } | UnpackTask::ShortcutV3(_) | UnpackTask::TurnLoopV3 { .. } => {
                    pf.unpack_cur = cur;
                    return Err(());
                }
            }
            if pending_work > MAX_UNPACK_STACK || out.len().saturating_add(pending_emitted) > max_edges {
                pf.unpack_cur = cur;
                return Err(());
            }
        }

        pf.unpack_cur = cur;
        std::mem::swap(&mut pf.unpack_cur, &mut pf.unpack_next);
        pf.unpack_next.clear();
        wave += 1;
    }

    pf.unpack_cur.clear();
    pf.unpack_next.clear();
    Ok(())
}

/// One `O(1)` non-recursive step unpacking a `SWTTCH02` shortcut `(u_pos -> v_pos)`
/// using its stored witness `mid_pos` (`NONE` => direct graph stretch, zero
/// `down_*` scans, zero `.swmap` reads on hot loop-free witnesses).
fn step_unpack_shortcut_v2(
    ctx: &UnpackCtxV2<'_, '_>,
    task: ShortcutTaskV2,
    with_cache: bool,
    max_edges: usize,
    sc: &mut UnpackScratch,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    if !task.expected_w.is_finite() || task.expected_w < 0.0 {
        return Err(());
    }
    let (v2, g, m) = (ctx.v2, ctx.g, ctx.m);

    // Case 1: Direct graph stretch (`WIT_DIRECT`).
    if task.mid_pos == NONE {
        let node_u = v2.record_node_id(task.u_pos).ok_or(())?;
        let node_v = v2.record_node_id(task.v_pos).ok_or(())?;
        let first_de = *g.out_arcs(node_u).get(task.a as usize).ok_or(())?;
        if g.head(first_de) != node_v {
            return Err(());
        }
        let expected_first = *g.out_arcs(node_v).get(task.b as usize).ok_or(())? ^ 1;
        if first_de != expected_first {
            return Err(());
        }
        if out.len() >= max_edges {
            return Err(());
        }
        out.push(first_de);
        return Ok(());
    }

    // Case 2: Shortcut through witness `z_pos = task.mid_pos` (strict descendant: `z_pos > max(u_pos, v_pos)`).
    let z_pos = task.mid_pos;
    if z_pos <= task.u_pos || z_pos <= task.v_pos || (z_pos as usize) >= v2.n {
        return Err(());
    }
    let start_len = out.len();
    let bound_w = f64::from(task.expected_w) * (1.0 + 1e-5) + 1e-5;

    let mut best_cost = f64::INFINITY;
    let mut best: Option<(u16, u16, f32, u32, f32, u32, bool)> = None;

    if v2.is_hot(z_pos) {
        let rec_z = v2.hot_climb(z_pos).ok_or(())?;
        let tail = rec_z.unpack_tail().ok_or(())?;
        let arc_u = rec_z.find_arc(task.u_pos).ok_or(())?;
        let arc_v = rec_z.find_arc(task.v_pos).ok_or(())?;
        rec_z.collect_witness_arc::<true>(&tail, arc_u, task.a, bound_w, &mut sc.left_v2).ok_or(())?;
        if sc.left_v2.is_empty() {
            return Err(());
        }
        rec_z.collect_witness_arc::<false>(&tail, arc_v, task.b, bound_w, &mut sc.right_v2).ok_or(())?;
        if sc.right_v2.is_empty() {
            return Err(());
        }
        let d = rec_z.deg;
        let t_star = rec_z.t_star;
        let mut best_hot: Option<(u16, u16, f32, u32, f32, u32)> = None;
        for &(p_z, w1, mid1) in &sc.left_v2 {
            let p_idx = p_z as usize;
            if p_idx >= d {
                return Err(());
            }
            let row = &t_star[p_idx * d..(p_idx + 1) * d];
            for &(q_z, w2, mid2) in &sc.right_v2 {
                let sum_w = f64::from(w1) + f64::from(w2);
                if sum_w > bound_w || sum_w >= best_cost {
                    continue;
                }
                let q_idx = q_z as usize;
                if q_idx >= d {
                    return Err(());
                }
                let t = row[q_idx];
                if t.is_finite() {
                    let cand = sum_w + f64::from(t);
                    if cand < best_cost && cand <= bound_w {
                        best_cost = cand;
                        best_hot = Some((p_z, q_z, w1, mid1, w2, mid2));
                    }
                }
            }
        }
        if let Some((p_z, q_z, w1, mid1, w2, mid2)) = best_hot {
            let used_loop = if rec_z.has_loops() {
                if let Some(loop_w) = v2::find_compact_loop(tail.loops_bytes, rec_z.n_loops, p_z, q_z) {
                    let arcs_z = g.out_arcs(rec_z.node_id);
                    let left_last_de = *arcs_z.get(p_z as usize).ok_or(())? ^ 1;
                    let right_first_de = *arcs_z.get(q_z as usize).ok_or(())?;
                    loop_w < m.turn(left_last_de, right_first_de)
                } else {
                    false
                }
            } else {
                false
            };
            best = Some((p_z, q_z, w1, mid1, w2, mid2, used_loop));
        }
    } else {
        let slice = v2.record_bytes_checked(z_pos).ok_or(())?;
        v2::decode_cold_record(z_pos, slice, &mut sc.cold_unpack).map_err(|_| ())?;
        let arc_u = find_cold_arc(&sc.cold_unpack.up_head_pos, task.u_pos).ok_or(())?;
        let arc_v = find_cold_arc(&sc.cold_unpack.up_head_pos, task.v_pos).ok_or(())?;

        let mut u_dn_off = 0usize;
        let mut u_dn_cnt = 0usize;
        let mut v_up_off = 0usize;
        let mut v_up_cnt = 0usize;
        let mut up_cur = 0usize;
        let mut dn_cur = 0usize;
        for (k, &(uc, dc)) in sc.cold_unpack.arc_lens.iter().enumerate() {
            if k == arc_u {
                u_dn_off = dn_cur;
                u_dn_cnt = dc;
            }
            if k == arc_v {
                v_up_off = up_cur;
                v_up_cnt = uc;
            }
            up_cur += uc;
            dn_cur += dc;
        }

        sc.left_v2.clear();
        for idx in u_dn_off..u_dn_off + u_dn_cnt {
            let (ea, eb, _) = sc.cold_unpack.dn_ports[idx];
            if ea == task.a {
                let w1 = sc.cold_unpack.dn_weights[idx];
                if f64::from(w1) <= bound_w {
                    sc.left_v2.push((eb, w1, sc.cold_unpack.dn_mids[idx]));
                }
            }
        }
        if sc.left_v2.is_empty() {
            return Err(());
        }

        sc.right_v2.clear();
        for idx in v_up_off..v_up_off + v_up_cnt {
            let (ea, eb, _) = sc.cold_unpack.up_ports[idx];
            if eb == task.b {
                let w2 = sc.cold_unpack.up_weights[idx];
                if f64::from(w2) <= bound_w {
                    sc.right_v2.push((ea, w2, sc.cold_unpack.up_mids[idx]));
                }
            }
        }
        if sc.right_v2.is_empty() {
            return Err(());
        }

        if (sc.cold_unpack.node_id as usize) >= g.n_nodes() {
            return Err(());
        }
        let arcs_z = g.out_arcs(sc.cold_unpack.node_id);
        let loops = &sc.cold_unpack.loops;
        for &(p_z, w1, mid1) in &sc.left_v2 {
            let left_last_de = *arcs_z.get(p_z as usize).ok_or(())? ^ 1;
            for &(q_z, w2, mid2) in &sc.right_v2 {
                let sum_w = f64::from(w1) + f64::from(w2);
                if sum_w > bound_w || sum_w >= best_cost {
                    continue;
                }
                let right_first_de = *arcs_z.get(q_z as usize).ok_or(())?;
                let mut best_t = m.turn(left_last_de, right_first_de);
                let mut used_loop = false;
                for &le in loops {
                    if le.p == p_z && le.q == q_z && le.w < best_t {
                        best_t = le.w;
                        used_loop = true;
                    }
                }
                if best_t.is_finite() {
                    let cand = sum_w + f64::from(best_t);
                    if cand < best_cost && cand <= bound_w {
                        best_cost = cand;
                        best = Some((p_z, q_z, w1, mid1, w2, mid2, used_loop));
                    }
                }
            }
        }
    }

    let Some((p_z, q_z, w1, mid1, w2, mid2, used_loop)) = best else {
        return Err(());
    };
    if !best_cost.is_finite() || best_cost > bound_w {
        return Err(());
    }

    // Push children in reverse execution order: (u -> z), optional loop(z), (z -> v).
    if with_cache {
        sc.stack.push(UnpackTask::FinishCache {
            key: (task.u_pos, task.v_pos, task.a, task.b, 0),
            start_len,
        });
    }
    sc.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
        u_pos: z_pos,
        v_pos: task.v_pos,
        mid_pos: mid2,
        expected_w: w2,
        a: q_z,
        b: task.b,
    }));
    if used_loop {
        sc.stack.push(UnpackTask::TurnLoopV2 { z_pos, p: p_z, q: q_z });
    }
    sc.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
        u_pos: task.u_pos,
        v_pos: z_pos,
        mid_pos: mid1,
        expected_w: w1,
        a: task.a,
        b: p_z,
    }));
    Ok(())
}

/// One non-recursive step unpacking lower-loop excursion(s) inside `T^*_{z_pos}[p, q]`
/// directly from `records[z_pos].loop_wits` (zero `.hier` `down_*` scans).
fn step_unpack_turn_loop_v2(
    ctx: &UnpackCtxV2<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    z_pos: u32,
    p: u16,
    q: u16,
    sc: &mut UnpackScratch,
) -> Result<(), ()> {
    let (v2, g, m, is_car) = (ctx.v2, ctx.g, ctx.m, ctx.is_car);
    let hot_z = v2.is_hot(z_pos);
    let (node_z, target_w, hot_loop_wits) = if hot_z {
        let rec_z = v2.hot_climb(z_pos).ok_or(())?;
        if !rec_z.has_loops() {
            return Ok(());
        }
        let tail = rec_z.unpack_tail().ok_or(())?;
        let Some(tw) = v2::find_compact_loop(tail.loops_bytes, rec_z.n_loops, p, q) else {
            return Ok(());
        };
        (rec_z.node_id, tw, Some(tail.loop_wits))
    } else {
        if !v2.record_has_loops(z_pos) {
            return Ok(());
        }
        let slice = v2.record_bytes_checked(z_pos).ok_or(())?;
        v2::decode_cold_record(z_pos, slice, &mut sc.cold_loop_z).map_err(|_| ())?;
        let Some(le) = sc.cold_loop_z.loops.iter().copied().find(|le| le.p == p && le.q == q) else {
            return Ok(());
        };
        (sc.cold_loop_z.node_id, le.w, None)
    };
    if !target_w.is_finite() || target_w < 0.0 || (node_z as usize) >= g.n_nodes() {
        return Err(());
    }

    let arcs = g.out_arcs(node_z);
    let d = arcs.len();
    if (p as usize) >= d || (q as usize) >= d {
        return Err(());
    }
    let raw_direct = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if raw_direct.is_finite() && f64::from(raw_direct) <= f64::from(target_w) {
        return Ok(());
    }

    sc.loop_t_raw.clear();
    sc.loop_t_raw.resize(d * d, f64::INFINITY);
    for (pi, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !public_weight_fast(g, is_car, reader, in_de).is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, &mut sc.loop_turns, |_, out_de| public_weight_fast(g, is_car, reader, out_de).is_finite());
        for (qi, &t) in sc.loop_turns.iter().enumerate() {
            if t.is_finite() {
                sc.loop_t_raw[pi * d + qi] = f64::from(t);
            }
        }
    }

    sc.loop_cost.clear();
    sc.loop_cost.resize(d * d, f64::INFINITY);
    sc.loop_wit_v2.clear();
    sc.loop_wit_v2.resize(d * d, LoopWitnessV2::None);

    // 1. Direct self-loop stretches at `node_z`.
    for (qi, &de) in arcs.iter().enumerate() {
        if g.head(de) == node_z {
            let w = public_weight_fast(g, is_car, reader, de);
            if w.is_finite()
                && let Some(pi) = arcs.iter().position(|&other| other == de ^ 1)
            {
                let idx = qi * d + pi;
                if f64::from(w) < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = f64::from(w);
                    sc.loop_wit_v2[idx] = LoopWitnessV2::SelfLoop(de);
                }
            }
        }
    }

    // 2. Lower-vertex loop excursions through stored `loop_wits` (`w_pos > z_pos`).
    let loop_wits: &[u32] = match hot_loop_wits {
        Some(sl) => sl,
        None => &sc.cold_loop_z.loop_wits,
    };
    for &w_pos in loop_wits {
        if w_pos <= z_pos || (w_pos as usize) >= v2.n {
            continue;
        }
        if v2.is_hot(w_pos) {
            let Some(rec_w) = v2.hot_climb(w_pos) else { continue };
            let Some(arc_z) = rec_w.find_arc(z_pos) else { continue };
            let Some(tail_w) = rec_w.unpack_tail() else { continue };
            if rec_w.collect_arc_entries(&tail_w, arc_z, false, &mut sc.loop_dn_v2).is_none()
                || rec_w.collect_arc_entries(&tail_w, arc_z, true, &mut sc.loop_up_v2).is_none()
            {
                continue;
            }
            if sc.loop_dn_v2.is_empty() || sc.loop_up_v2.is_empty() {
                continue;
            }
            let d_w = rec_w.deg;
            let t_w = rec_w.t_star;
            let w_has_loops = rec_w.has_loops();
            for &(qi, p_w, w1, mid1) in &sc.loop_dn_v2 {
                if (qi as usize) >= d || (p_w as usize) >= d_w {
                    continue;
                }
                let row = &t_w[p_w as usize * d_w..(p_w as usize + 1) * d_w];
                for &(q_w, pi, w2, mid2) in &sc.loop_up_v2 {
                    if (pi as usize) >= d || (q_w as usize) >= d_w {
                        continue;
                    }
                    let t = row[q_w as usize];
                    if !t.is_finite() {
                        continue;
                    }
                    let cand = f64::from(w1) + f64::from(t) + f64::from(w2);
                    let idx = qi as usize * d + pi as usize;
                    if cand < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = cand;
                        sc.loop_wit_v2[idx] = LoopWitnessV2::Excursion {
                            w_pos,
                            p_w,
                            q_w,
                            w1,
                            mid1,
                            w2,
                            mid2,
                            w_has_loops,
                        };
                    }
                }
            }
        } else {
            let Some(w_slice) = v2.record_bytes_checked(w_pos) else { continue };
            if v2::decode_cold_record(w_pos, w_slice, &mut sc.cold_unpack).is_err() {
                continue;
            }
            let Some(arc_z) = find_cold_arc(&sc.cold_unpack.up_head_pos, z_pos) else {
                continue;
            };
            let mut up_off = 0usize;
            let mut dn_off = 0usize;
            for &(uc, dc) in &sc.cold_unpack.arc_lens[..arc_z] {
                up_off += uc;
                dn_off += dc;
            }
            let (uc, dc) = sc.cold_unpack.arc_lens[arc_z];
            if uc == 0 || dc == 0 {
                continue;
            }
            sc.loop_dn_v2.clear();
            for idx in dn_off..dn_off + dc {
                let (ea, eb, _) = sc.cold_unpack.dn_ports[idx];
                sc.loop_dn_v2.push((ea, eb, sc.cold_unpack.dn_weights[idx], sc.cold_unpack.dn_mids[idx]));
            }
            sc.loop_up_v2.clear();
            for idx in up_off..up_off + uc {
                let (ea, eb, _) = sc.cold_unpack.up_ports[idx];
                sc.loop_up_v2.push((ea, eb, sc.cold_unpack.up_weights[idx], sc.cold_unpack.up_mids[idx]));
            }
            if (sc.cold_unpack.node_id as usize) >= g.n_nodes() {
                continue;
            }
            let arcs_w = g.out_arcs(sc.cold_unpack.node_id);
            let loops_w = &sc.cold_unpack.loops;
            let w_has_loops = !loops_w.is_empty();
            for &(qi, p_w, w1, mid1) in &sc.loop_dn_v2 {
                if (qi as usize) >= d || (p_w as usize) >= arcs_w.len() {
                    continue;
                }
                let in_w = arcs_w[p_w as usize] ^ 1;
                for &(q_w, pi, w2, mid2) in &sc.loop_up_v2 {
                    if (pi as usize) >= d || (q_w as usize) >= arcs_w.len() {
                        continue;
                    }
                    let mut t = m.turn(in_w, arcs_w[q_w as usize]);
                    for &le in loops_w {
                        if le.p == p_w && le.q == q_w && le.w < t {
                            t = le.w;
                        }
                    }
                    if !t.is_finite() {
                        continue;
                    }
                    let cand = f64::from(w1) + f64::from(t) + f64::from(w2);
                    let idx = qi as usize * d + pi as usize;
                    if cand < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = cand;
                        sc.loop_wit_v2[idx] = LoopWitnessV2::Excursion {
                            w_pos,
                            p_w,
                            q_w,
                            w1,
                            mid1,
                            w2,
                            mid2,
                            w_has_loops,
                        };
                    }
                }
            }
        }
    }

    // 3. Exact `(cost, hops)` lexicographic Dijkstra on `2 * d` vertices (immune to 0-weight cycles).
    let nv = 2 * d;
    sc.loop_dist.clear();
    sc.loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
    sc.loop_prev.clear();
    sc.loop_prev.resize(nv, usize::MAX);
    sc.loop_visited.clear();
    sc.loop_visited.resize(nv, false);
    sc.loop_dist[p as usize] = (0.0, 0);
    let goal = d + q as usize;

    for _ in 0..nv {
        let mut best_u = usize::MAX;
        let mut best_d = (f64::INFINITY, u32::MAX);
        for u in 0..nv {
            if !sc.loop_visited[u] && (sc.loop_dist[u].0 < best_d.0 || (sc.loop_dist[u].0 == best_d.0 && sc.loop_dist[u].1 < best_d.1)) {
                best_d = sc.loop_dist[u];
                best_u = u;
            }
        }
        if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
            break;
        }
        sc.loop_visited[best_u] = true;
        if best_u < d {
            let row = &sc.loop_t_raw[best_u * d..(best_u + 1) * d];
            for (qi, &t) in row.iter().enumerate() {
                if !t.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + t, best_d.1 + 1);
                let dst_v = d + qi;
                if cand.0 < sc.loop_dist[dst_v].0 || (cand.0 == sc.loop_dist[dst_v].0 && cand.1 < sc.loop_dist[dst_v].1) {
                    sc.loop_dist[dst_v] = cand;
                    sc.loop_prev[dst_v] = best_u;
                }
            }
        } else {
            let qi = best_u - d;
            let row = &sc.loop_cost[qi * d..(qi + 1) * d];
            for (pi, &l) in row.iter().enumerate() {
                if !l.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + l, best_d.1 + 1);
                if cand.0 < sc.loop_dist[pi].0 || (cand.0 == sc.loop_dist[pi].0 && cand.1 < sc.loop_dist[pi].1) {
                    sc.loop_dist[pi] = cand;
                    sc.loop_prev[pi] = best_u;
                }
            }
        }
    }

    let bound_w = f64::from(target_w) * (1.0 + 1e-5) + 1e-5;
    if !sc.loop_dist[goal].0.is_finite() || sc.loop_dist[goal].0 > bound_w {
        return Err(());
    }

    sc.loop_path.clear();
    let mut cur = goal;
    while cur != p as usize {
        sc.loop_path.push(cur);
        cur = sc.loop_prev[cur];
        if cur == usize::MAX || sc.loop_path.len() > nv {
            return Err(());
        }
    }
    sc.loop_path.push(p as usize);
    sc.loop_path.reverse();

    for win in sc.loop_path.windows(2).rev() {
        if win[0] >= d && win[1] < d {
            let qi = (win[0] - d) as u16;
            let pi = win[1] as u16;
            match sc.loop_wit_v2[qi as usize * d + pi as usize] {
                LoopWitnessV2::SelfLoop(de) => sc.stack.push(UnpackTask::EmitEdge(de)),
                LoopWitnessV2::Excursion {
                    w_pos,
                    p_w,
                    q_w,
                    w1,
                    mid1,
                    w2,
                    mid2,
                    w_has_loops,
                } => {
                    // Push in reverse execution order: (z -> w), loop(w), (w -> z).
                    sc.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
                        u_pos: w_pos,
                        v_pos: z_pos,
                        mid_pos: mid2,
                        expected_w: w2,
                        a: q_w,
                        b: pi,
                    }));
                    if w_has_loops {
                        sc.stack.push(UnpackTask::TurnLoopV2 { z_pos: w_pos, p: p_w, q: q_w });
                    }
                    sc.stack.push(UnpackTask::ShortcutV2(ShortcutTaskV2 {
                        u_pos: z_pos,
                        v_pos: w_pos,
                        mid_pos: mid1,
                        expected_w: w1,
                        a: qi,
                        b: p_w,
                    }));
                }
                LoopWitnessV2::None => return Err(()),
            }
        }
    }
    Ok(())
}

fn unpack_task_v2_with_cache(ctx: &UnpackCtxV2<'_, '_>, initial: UnpackTask, cache: Option<&mut UnpackCache>, out: &mut Vec<u32>) -> Result<(), ()> {
    let mut reader = ctx.m.fast_reader();
    match cache {
        Some(c) => {
            c.scratch.stack.clear();
            c.scratch.stack.push(initial);
            run_unpack_v2(
                ctx,
                &mut reader,
                &mut c.scratch,
                Some(CacheRef {
                    index: &mut c.index,
                    arena: &mut c.arena,
                }),
                out,
            )
        }
        None => {
            let mut sc = UnpackScratch::default();
            sc.stack.push(initial);
            run_unpack_v2(ctx, &mut reader, &mut sc, None, out)
        }
    }
}

pub(crate) fn unpack_shortcut_v2_with_cache(
    ctx: &UnpackCtxV2<'_, '_>,
    task: ShortcutTaskV2,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_task_v2_with_cache(ctx, UnpackTask::ShortcutV2(task), cache, out)
}

pub(crate) fn unpack_turn_loop_v2_with_cache(
    ctx: &UnpackCtxV2<'_, '_>,
    z_pos: u32,
    p: u16,
    q: u16,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_task_v2_with_cache(ctx, UnpackTask::TurnLoopV2 { z_pos, p, q }, cache, out)
}

// ============================================================================
// SWTTCH03 Lossless Parametric `O(1)` `mid_pos` Shortcut & Loop Unpacking
// ============================================================================

/// Runs the iterative heap-backed `SWTTCH03` lossless unpacker until `sc.stack` drains.
pub(super) fn run_unpack_v3(
    ctx: &UnpackCtxV3<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    cache: Option<CacheRef<'_>>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let mut steps = 0usize;
    run_unpack_v3_inner(ctx, reader, sc, cache, &mut steps, out)
}

fn run_unpack_v3_inner(
    ctx: &UnpackCtxV3<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    mut cache: Option<CacheRef<'_>>,
    steps: &mut usize,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);

    while let Some(task) = sc.stack.pop() {
        *steps += 1;
        if *steps > max_steps || out.len() > max_edges || sc.stack.len() > MAX_UNPACK_STACK {
            return Err(());
        }
        match task {
            UnpackTask::EmitEdge(de) => {
                if out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
            }
            UnpackTask::FinishCache { key, start_len } => {
                if let Some(c) = cache.as_mut() {
                    cache_insert(c.index, c.arena, key, &out[start_len..]);
                }
            }
            UnpackTask::ShortcutV3(st) => {
                if st.mid_pos != NONE
                    && let Some(c) = cache.as_ref()
                    && let Some(slice) = cache_get(c.index, c.arena, (st.u_pos, st.v_pos, st.a, st.b, seg_cache_bits(st.seg)))
                {
                    if out.len().saturating_add(slice.len()) > max_edges {
                        return Err(());
                    }
                    out.extend_from_slice(slice);
                    continue;
                }
                step_unpack_shortcut_v3(ctx, st, cache.is_some(), max_edges, sc, out)?;
            }
            UnpackTask::TurnLoopV3 { z_pos, p, q, loop_seg } => step_unpack_turn_loop_v3(ctx, reader, z_pos, p, q, loop_seg, sc)?,
            UnpackTask::Shortcut(_) | UnpackTask::TurnLoop { .. } | UnpackTask::ShortcutV2(_) | UnpackTask::TurnLoopV2 { .. } => return Err(()),
        }
    }
    Ok(())
}

/// Level-by-level wavefront `SWTTCH03` unpacker used when the climb or unpack
/// warm gate detected cold pages (`cold.any()`).
pub(super) fn run_unpack_cold_v3(
    ctx: &UnpackCtxV3<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    sc: &mut UnpackScratch,
    pf: &mut PrefetchScratch,
    cold: Coldness,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = ctx.g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);
    let mut steps = 0usize;
    let mut wave = 0usize;

    pf.unpack_cur.clear();
    pf.unpack_cur.extend(sc.stack.drain(..).rev());

    while !pf.unpack_cur.is_empty() {
        let mut start = 0usize;
        while start < pf.unpack_cur.len() {
            if let UnpackTask::EmitEdge(de) = pf.unpack_cur[start] {
                steps += 1;
                if steps > max_steps || out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
                start += 1;
            } else {
                break;
            }
        }
        if start == pf.unpack_cur.len() {
            break;
        }

        if wave >= MAX_UNPACK_WAVES || pf.budget_exhausted() {
            sc.stack.clear();
            sc.stack.extend(pf.unpack_cur[start..].iter().copied().rev());
            pf.unpack_cur.clear();
            return run_unpack_v3_inner(ctx, reader, sc, None, &mut steps, out);
        }

        let cur = std::mem::take(&mut pf.unpack_cur);
        prefetch_unpack_wave_v3(ctx.v3, ctx.g, ctx.m, cold, &cur[start..], pf);

        pf.unpack_next.clear();
        let mut pending_work = 0usize;
        let mut pending_emitted = 0usize;
        for &task in &cur[start..] {
            match task {
                UnpackTask::EmitEdge(de) => {
                    pending_emitted += 1;
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pf.unpack_next.push(UnpackTask::EmitEdge(de));
                }
                UnpackTask::FinishCache { .. } => {}
                UnpackTask::ShortcutV3(st) => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    pf.unpack_emitted.clear();
                    if step_unpack_shortcut_v3(ctx, st, false, max_edges, sc, &mut pf.unpack_emitted).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    pending_emitted += pf.unpack_emitted.len();
                    if out.len().saturating_add(pending_emitted) > max_edges {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for &de in &pf.unpack_emitted {
                        pf.unpack_next.push(UnpackTask::EmitEdge(de));
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::TurnLoopV3 { z_pos, p, q, loop_seg } => {
                    steps += 1;
                    if steps > max_steps {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    sc.stack.clear();
                    if step_unpack_turn_loop_v3(ctx, reader, z_pos, p, q, loop_seg, sc).is_err() {
                        pf.unpack_cur = cur;
                        return Err(());
                    }
                    for child in sc.stack.drain(..).rev() {
                        if matches!(child, UnpackTask::EmitEdge(_)) {
                            pending_emitted += 1;
                        } else {
                            pending_work += 1;
                        }
                        pf.unpack_next.push(child);
                    }
                }
                UnpackTask::Shortcut(_) | UnpackTask::TurnLoop { .. } | UnpackTask::ShortcutV2(_) | UnpackTask::TurnLoopV2 { .. } => {
                    pf.unpack_cur = cur;
                    return Err(());
                }
            }
            if pending_work > MAX_UNPACK_STACK || out.len().saturating_add(pending_emitted) > max_edges {
                pf.unpack_cur = cur;
                return Err(());
            }
        }

        pf.unpack_cur = cur;
        std::mem::swap(&mut pf.unpack_cur, &mut pf.unpack_next);
        pf.unpack_next.clear();
        wave += 1;
    }

    pf.unpack_cur.clear();
    pf.unpack_next.clear();
    Ok(())
}

/// One lossless `O(1)` non-recursive step unpacking a `SWTTCH03` parametric
/// shortcut `(u_pos -> v_pos)` using its stored witness `mid_pos` and exact
/// winning segment `(w0, l)` (2D `(w0, l)` match first, falling back to `d`
/// evaluation).
fn step_unpack_shortcut_v3(
    ctx: &UnpackCtxV3<'_, '_>,
    task: ShortcutTaskV3,
    with_cache: bool,
    max_edges: usize,
    sc: &mut UnpackScratch,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    if !task.seg.w0.is_finite() || task.seg.w0 < 0.0 || !task.seg.l.is_finite() || task.seg.l < 0.0 {
        return Err(());
    }
    let (v3, g, m) = (ctx.v3, ctx.g, ctx.m);

    // Case 1: Direct graph stretch (`WIT_DIRECT`).
    if task.mid_pos == NONE {
        let node_u = v3.record_node_id(task.u_pos).ok_or(())?;
        let node_v = v3.record_node_id(task.v_pos).ok_or(())?;
        let first_de = *g.out_arcs(node_u).get(task.a as usize).ok_or(())?;
        if g.head(first_de) != node_v {
            return Err(());
        }
        let expected_first = *g.out_arcs(node_v).get(task.b as usize).ok_or(())? ^ 1;
        if first_de != expected_first {
            return Err(());
        }
        if out.len() >= max_edges {
            return Err(());
        }
        out.push(first_de);
        return Ok(());
    }

    // Case 2: Shortcut through witness `z_pos = task.mid_pos > max(u_pos, v_pos)`.
    let z_pos = task.mid_pos;
    if z_pos <= task.u_pos || z_pos <= task.v_pos || (z_pos as usize) >= v3.n {
        return Err(());
    }
    let start_len = out.len();
    let d64 = f64::from(ctx.d);
    let req_w0 = f64::from(task.seg.w0);
    let req_l = f64::from(task.seg.l);
    let w0_scale = req_w0.abs().max(1.0);
    let l_scale = req_l.abs().max(1e-4);
    let tol_w0 = 5e-5 * w0_scale;
    let tol_l = 5e-5 * l_scale;
    let expected_w = task.seg.eval_f64(d64);
    let bound_w = expected_w * (1.0 + 1e-5) + 1e-5;

    type SplitChoice = (u16, u16, SegF32, u32, SegF32, u32, Option<SegF32>);
    let mut best_2d: Option<(f64, f64, SplitChoice)> = None;
    let mut best_eval: Option<(f64, SplitChoice)> = None;

    let mut consider = |p_z: u16, q_z: u16, s1: SegF32, mid1: u32, s2: SegF32, mid2: u32, t_w0: f64, t_l: f64, loop_seg: Option<SegF32>| {
        let sum_w0 = f64::from(s1.w0) + t_w0 + f64::from(s2.w0);
        let sum_l = f64::from(s1.l) + t_l + f64::from(s2.l);
        let cand_d = sum_w0 + sum_l * d64;
        let ew0 = (sum_w0 - req_w0).abs();
        let el = (sum_l - req_l).abs();
        if ew0 <= tol_w0 && el <= tol_l {
            let sc_val = ew0 / w0_scale + el / l_scale;
            let better = best_2d.as_ref().is_none_or(|b| sc_val < b.0 || (sc_val == b.0 && cand_d < b.1));
            if better {
                best_2d = Some((sc_val, cand_d, (p_z, q_z, s1, mid1, s2, mid2, loop_seg)));
            }
        }
        if cand_d <= bound_w && best_eval.as_ref().is_none_or(|b| cand_d < b.0) {
            best_eval = Some((cand_d, (p_z, q_z, s1, mid1, s2, mid2, loop_seg)));
        }
    };

    if v3.is_hot(z_pos) {
        let rec_z = v3.hot_climb(z_pos).ok_or(())?;
        let tail = rec_z.unpack_tail().ok_or(())?;
        let arc_u = rec_z.find_arc(task.u_pos).ok_or(())?;
        let arc_v = rec_z.find_arc(task.v_pos).ok_or(())?;
        rec_z.collect_witness_arc::<true>(&tail, arc_u, task.a, &mut sc.left_v3).ok_or(())?;
        if sc.left_v3.is_empty() {
            return Err(());
        }
        rec_z.collect_witness_arc::<false>(&tail, arc_v, task.b, &mut sc.right_v3).ok_or(())?;
        if sc.right_v3.is_empty() {
            return Err(());
        }
        let d_z = rec_z.deg;
        let t_raw = rec_z.t_raw;
        let has_loops = rec_z.has_loops();
        for &(p_z, s1, mid1) in &sc.left_v3 {
            let p_idx = p_z as usize;
            if p_idx >= d_z {
                return Err(());
            }
            let row = &t_raw[p_idx * d_z..(p_idx + 1) * d_z];
            for &(q_z, s2, mid2) in &sc.right_v3 {
                let q_idx = q_z as usize;
                if q_idx >= d_z {
                    return Err(());
                }
                let raw = row[q_idx];
                if raw.is_finite() {
                    consider(p_z, q_z, s1, mid1, s2, mid2, f64::from(raw), 0.0, None);
                }
                if has_loops && let Some(lsegs) = rec_z.find_loop_segs(p_z, q_z) {
                    for &ls in lsegs {
                        consider(p_z, q_z, s1, mid1, s2, mid2, f64::from(ls.w0), f64::from(ls.l), Some(ls));
                    }
                }
            }
        }
    } else {
        let slice = v3.record_bytes_checked(z_pos).ok_or(())?;
        decode_cold_record_v3(z_pos, slice, &mut sc.cold_unpack_v3).map_err(|_| ())?;
        let arc_u = find_cold_arc(&sc.cold_unpack_v3.up_head_pos, task.u_pos).ok_or(())?;
        let arc_v = find_cold_arc(&sc.cold_unpack_v3.up_head_pos, task.v_pos).ok_or(())?;

        let mut u_dn_off = 0usize;
        let mut u_dn_cnt = 0usize;
        let mut v_up_off = 0usize;
        let mut v_up_cnt = 0usize;
        let mut up_cur = 0usize;
        let mut dn_cur = 0usize;
        for (k, &(uc, dc)) in sc.cold_unpack_v3.arc_lens.iter().enumerate() {
            if k == arc_u {
                u_dn_off = dn_cur;
                u_dn_cnt = dc;
            }
            if k == arc_v {
                v_up_off = up_cur;
                v_up_cnt = uc;
            }
            up_cur += uc;
            dn_cur += dc;
        }

        sc.left_v3.clear();
        for e in &sc.cold_unpack_v3.dn_entries[u_dn_off..u_dn_off + u_dn_cnt] {
            if e.a == task.a {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                for k in s0..s1 {
                    sc.left_v3.push((e.b, sc.cold_unpack_v3.dn_segs[k], sc.cold_unpack_v3.dn_mids[k]));
                }
            }
        }
        if sc.left_v3.is_empty() {
            return Err(());
        }

        sc.right_v3.clear();
        for e in &sc.cold_unpack_v3.up_entries[v_up_off..v_up_off + v_up_cnt] {
            if e.b == task.b {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                for k in s0..s1 {
                    sc.right_v3.push((e.a, sc.cold_unpack_v3.up_segs[k], sc.cold_unpack_v3.up_mids[k]));
                }
            }
        }
        if sc.right_v3.is_empty() {
            return Err(());
        }

        if (sc.cold_unpack_v3.node_id as usize) >= g.n_nodes() {
            return Err(());
        }
        let arcs_z = g.out_arcs(sc.cold_unpack_v3.node_id);
        let loops = &sc.cold_unpack_v3.loops;
        let loop_segs = &sc.cold_unpack_v3.loop_segs;
        for &(p_z, s1, mid1) in &sc.left_v3 {
            let left_last_de = *arcs_z.get(p_z as usize).ok_or(())? ^ 1;
            for &(q_z, s2, mid2) in &sc.right_v3 {
                let right_first_de = *arcs_z.get(q_z as usize).ok_or(())?;
                let raw = m.turn(left_last_de, right_first_de);
                if raw.is_finite() {
                    consider(p_z, q_z, s1, mid1, s2, mid2, f64::from(raw), 0.0, None);
                }
                if !loops.is_empty()
                    && let Some(l) = loops.iter().find(|l| l.p == p_z && l.q == q_z)
                {
                    let s0 = l.seg_start as usize;
                    let s1_end = s0 + usize::from(l.seg_len);
                    for &ls in &loop_segs[s0..s1_end] {
                        consider(p_z, q_z, s1, mid1, s2, mid2, f64::from(ls.w0), f64::from(ls.l), Some(ls));
                    }
                }
            }
        }
    }

    let Some((p_z, q_z, s1, mid1, s2, mid2, loop_seg)) = best_2d.map(|x| x.2).or_else(|| best_eval.map(|x| x.1)) else {
        return Err(());
    };

    // Push children in reverse execution order: (u -> z), optional loop(z), (z -> v).
    if with_cache {
        sc.stack.push(UnpackTask::FinishCache {
            key: (task.u_pos, task.v_pos, task.a, task.b, seg_cache_bits(task.seg)),
            start_len,
        });
    }
    sc.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
        u_pos: z_pos,
        v_pos: task.v_pos,
        mid_pos: mid2,
        seg: s2,
        a: q_z,
        b: task.b,
    }));
    if let Some(ls) = loop_seg {
        sc.stack.push(UnpackTask::TurnLoopV3 {
            z_pos,
            p: p_z,
            q: q_z,
            loop_seg: Some(ls),
        });
    }
    sc.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
        u_pos: task.u_pos,
        v_pos: z_pos,
        mid_pos: mid1,
        seg: s1,
        a: task.a,
        b: p_z,
    }));
    Ok(())
}

/// Computes the evaluation point `d_eval ∈ [d_min, d_max]` inside `lsegs[si]`'s
/// active interval so loop-excursion Dijkstra recovers the exact witness matching
/// `target_seg` even if `d_query` lies outside `lsegs[si]`'s own active range.
#[inline]
fn choose_loop_eval_d(lsegs: &[SegF32], target_seg: SegF32, raw_direct: f32, d_min: f64, d_max: f64, d_query: f64) -> f64 {
    if lsegs.is_empty() {
        return d_query.clamp(d_min, d_max);
    }
    let mut best_si = 0usize;
    let mut best_err = f64::INFINITY;
    let w0_scale = f64::from(target_seg.w0).abs().max(1.0);
    let l_scale = f64::from(target_seg.l).abs().max(1e-4);
    for (i, &s) in lsegs.iter().enumerate() {
        if s.w0.to_bits() == target_seg.w0.to_bits() && s.l.to_bits() == target_seg.l.to_bits() {
            best_si = i;
            break;
        }
        let err = (f64::from(s.w0) - f64::from(target_seg.w0)).abs() / w0_scale + (f64::from(s.l) - f64::from(target_seg.l)).abs() / l_scale;
        if err < best_err {
            best_err = err;
            best_si = i;
        }
    }
    let s_cur = lsegs[best_si].to_f64();
    let d_lo = if best_si == 0 {
        d_min
    } else {
        let prev = lsegs[best_si - 1].to_f64();
        if prev.l > s_cur.l {
            seg_intersect(prev, s_cur).clamp(d_min, d_max)
        } else {
            d_min
        }
    };
    let mut d_hi = if best_si + 1 < lsegs.len() {
        let next = lsegs[best_si + 1].to_f64();
        if s_cur.l > next.l {
            seg_intersect(s_cur, next).clamp(d_lo, d_max)
        } else {
            d_max
        }
    } else {
        d_max
    };
    if raw_direct.is_finite() && s_cur.l > 0.0 {
        let raw_seg = Seg {
            w0: f64::from(raw_direct),
            l: 0.0,
        };
        let bp = seg_intersect(s_cur, raw_seg);
        if bp.is_finite() {
            d_hi = d_hi.min(bp.clamp(d_lo, d_max));
        }
    }
    if d_query >= d_lo && d_query <= d_hi { d_query } else { 0.5 * (d_lo + d_hi) }
}

/// One non-recursive step unpacking parametric lower-loop excursion(s) inside
/// `T^*_{z_pos}(d)[p, q]` directly from `records[z_pos].loop_wits`.
fn step_unpack_turn_loop_v3(
    ctx: &UnpackCtxV3<'_, '_>,
    reader: &mut MetricReader<'_, '_>,
    z_pos: u32,
    p: u16,
    q: u16,
    loop_seg_opt: Option<SegF32>,
    sc: &mut UnpackScratch,
) -> Result<(), ()> {
    let (v3, g, m, is_car) = (ctx.v3, ctx.g, ctx.m, ctx.is_car);
    let d64 = f64::from(ctx.d);
    let d_min = f64::from(v3.spec().d_min);
    let d_max = f64::from(v3.spec().d_max);
    let hot_z = v3.is_hot(z_pos);

    let (node_z, target_seg, d_eval, hot_loop_wits) = if hot_z {
        let rec_z = v3.hot_climb(z_pos).ok_or(())?;
        if !rec_z.has_loops() {
            return Ok(());
        }
        let Some(lsegs) = rec_z.find_loop_segs(p, q) else {
            return Ok(());
        };
        if (p as usize) >= rec_z.deg || (q as usize) >= rec_z.deg {
            return Err(());
        }
        let raw_direct = rec_z.t_raw[p as usize * rec_z.deg + q as usize];
        let (target_seg, d_eval) = match loop_seg_opt {
            Some(ts) => (ts, choose_loop_eval_d(lsegs, ts, raw_direct, d_min, d_max, d64)),
            None => {
                let (w_d, best_i) = eval_entry_at_f64(lsegs, d64);
                if raw_direct.is_finite() && f64::from(raw_direct) <= w_d {
                    return Ok(());
                }
                (lsegs[best_i], d64)
            }
        };
        let tail = rec_z.unpack_tail().ok_or(())?;
        (rec_z.node_id, target_seg, d_eval, Some(tail.loop_wits))
    } else {
        if !v3.record_has_loops(z_pos) {
            return Ok(());
        }
        let slice = v3.record_bytes_checked(z_pos).ok_or(())?;
        decode_cold_record_v3(z_pos, slice, &mut sc.cold_loop_z_v3).map_err(|_| ())?;
        let Some(lspan) = sc.cold_loop_z_v3.loops.iter().copied().find(|l| l.p == p && l.q == q) else {
            return Ok(());
        };
        let node_z = sc.cold_loop_z_v3.node_id;
        if (node_z as usize) >= g.n_nodes() {
            return Err(());
        }
        let arcs_z = g.out_arcs(node_z);
        if (p as usize) >= arcs_z.len() || (q as usize) >= arcs_z.len() {
            return Err(());
        }
        let raw_direct = m.turn(arcs_z[p as usize] ^ 1, arcs_z[q as usize]);
        let s0 = lspan.seg_start as usize;
        let s1 = s0 + usize::from(lspan.seg_len);
        let lsegs = &sc.cold_loop_z_v3.loop_segs[s0..s1];
        let (target_seg, d_eval) = match loop_seg_opt {
            Some(ts) => (ts, choose_loop_eval_d(lsegs, ts, raw_direct, d_min, d_max, d64)),
            None => {
                let (w_d, best_i) = eval_entry_at_f64(lsegs, d64);
                if raw_direct.is_finite() && f64::from(raw_direct) <= w_d {
                    return Ok(());
                }
                (lsegs[best_i], d64)
            }
        };
        (node_z, target_seg, d_eval, None)
    };

    let target_w = target_seg.eval_f64(d_eval);
    if !target_w.is_finite() || target_w < 0.0 || (node_z as usize) >= g.n_nodes() {
        return Err(());
    }

    let arcs = g.out_arcs(node_z);
    let d = arcs.len();
    if (p as usize) >= d || (q as usize) >= d {
        return Err(());
    }

    sc.loop_t_raw.clear();
    sc.loop_t_raw.resize(d * d, f64::INFINITY);
    for (pi, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !public_weight_fast(g, is_car, reader, in_de).is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, &mut sc.loop_turns, |_, out_de| public_weight_fast(g, is_car, reader, out_de).is_finite());
        for (qi, &t) in sc.loop_turns.iter().enumerate() {
            if t.is_finite() {
                sc.loop_t_raw[pi * d + qi] = f64::from(t);
            }
        }
    }

    sc.loop_cost.clear();
    sc.loop_cost.resize(d * d, f64::INFINITY);
    sc.loop_wit_v3.clear();
    sc.loop_wit_v3.resize(d * d, LoopWitnessV3::None);

    // 1. Direct self-loop stretches at `node_z` (adjusted from `ctx.d` to `d_eval` if they differ).
    let delta_d = d_eval - d64;
    for (qi, &de) in arcs.iter().enumerate() {
        if g.head(de) == node_z {
            let w_q = public_weight_fast(g, is_car, reader, de);
            if w_q.is_finite()
                && let Some(pi) = arcs.iter().position(|&other| other == de ^ 1)
            {
                let w_eval = f64::from(w_q) + f64::from(g.edge_len((de >> 1) as usize)) * 1e-3 * delta_d;
                let idx = qi * d + pi;
                if w_eval < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = w_eval;
                    sc.loop_wit_v3[idx] = LoopWitnessV3::SelfLoop(de);
                }
            }
        }
    }

    // 2. Lower-vertex loop excursions through stored `loop_wits` (`w_pos > z_pos`).
    let loop_wits: &[u32] = match hot_loop_wits {
        Some(sl) => sl,
        None => &sc.cold_loop_z_v3.loop_wits,
    };
    for &w_pos in loop_wits {
        if w_pos <= z_pos || (w_pos as usize) >= v3.n {
            continue;
        }
        if v3.is_hot(w_pos) {
            let Some(rec_w) = v3.hot_climb(w_pos) else { continue };
            let Some(arc_z) = rec_w.find_arc(z_pos) else { continue };
            let Some(tail_w) = rec_w.unpack_tail() else { continue };
            if rec_w
                .collect_arc_entries(&tail_w, arc_z, false, &mut sc.loop_dn_entries_v3, &mut sc.loop_dn_segs_v3)
                .is_none()
                || rec_w
                    .collect_arc_entries(&tail_w, arc_z, true, &mut sc.loop_up_entries_v3, &mut sc.loop_up_segs_v3)
                    .is_none()
            {
                continue;
            }
            if sc.loop_dn_entries_v3.is_empty() || sc.loop_up_entries_v3.is_empty() {
                continue;
            }
            sc.loop_dn_eval_v3.clear();
            for e in &sc.loop_dn_entries_v3 {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                let mut best_w = f64::INFINITY;
                let mut best_ds = sc.loop_dn_segs_v3[s0];
                for &ds in &sc.loop_dn_segs_v3[s0..s1] {
                    let w = ds.seg.eval_f64(d_eval);
                    if w < best_w {
                        best_w = w;
                        best_ds = ds;
                    }
                }
                if best_w.is_finite() {
                    sc.loop_dn_eval_v3.push((e.a, e.b, best_w, best_ds.seg, best_ds.mid_pos));
                }
            }
            sc.loop_up_eval_v3.clear();
            for e in &sc.loop_up_entries_v3 {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                let mut best_w = f64::INFINITY;
                let mut best_ds = sc.loop_up_segs_v3[s0];
                for &ds in &sc.loop_up_segs_v3[s0..s1] {
                    let w = ds.seg.eval_f64(d_eval);
                    if w < best_w {
                        best_w = w;
                        best_ds = ds;
                    }
                }
                if best_w.is_finite() {
                    sc.loop_up_eval_v3.push((e.a, e.b, best_w, best_ds.seg, best_ds.mid_pos));
                }
            }
            let d_w = rec_w.deg;
            let t_raw_w = rec_w.t_raw;
            let w_has_loops = rec_w.has_loops();
            for &(qi, p_w, w1, s1, mid1) in &sc.loop_dn_eval_v3 {
                if (qi as usize) >= d || (p_w as usize) >= d_w {
                    continue;
                }
                let row = &t_raw_w[p_w as usize * d_w..(p_w as usize + 1) * d_w];
                for &(q_w, pi, w2, s2, mid2) in &sc.loop_up_eval_v3 {
                    if (pi as usize) >= d || (q_w as usize) >= d_w {
                        continue;
                    }
                    let mut best_t = f64::from(row[q_w as usize]);
                    let mut w_loop_seg = None;
                    if w_has_loops && let Some(lsegs) = rec_w.find_loop_segs(p_w, q_w) {
                        let (lw, li) = eval_entry_at_f64(lsegs, d_eval);
                        if lw < best_t {
                            best_t = lw;
                            w_loop_seg = Some(lsegs[li]);
                        }
                    }
                    if !best_t.is_finite() {
                        continue;
                    }
                    let cand = w1 + best_t + w2;
                    let idx = qi as usize * d + pi as usize;
                    if cand < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = cand;
                        sc.loop_wit_v3[idx] = LoopWitnessV3::Excursion {
                            w_pos,
                            p_w,
                            q_w,
                            s1,
                            mid1,
                            s2,
                            mid2,
                            w_loop_seg,
                        };
                    }
                }
            }
        } else {
            let Some(w_slice) = v3.record_bytes_checked(w_pos) else { continue };
            if decode_cold_record_v3(w_pos, w_slice, &mut sc.cold_unpack_v3).is_err() {
                continue;
            }
            let Some(arc_z) = find_cold_arc(&sc.cold_unpack_v3.up_head_pos, z_pos) else {
                continue;
            };
            let mut up_off = 0usize;
            let mut dn_off = 0usize;
            for &(uc, dc) in &sc.cold_unpack_v3.arc_lens[..arc_z] {
                up_off += uc;
                dn_off += dc;
            }
            let (uc, dc) = sc.cold_unpack_v3.arc_lens[arc_z];
            if uc == 0 || dc == 0 {
                continue;
            }
            sc.loop_dn_eval_v3.clear();
            for e in &sc.cold_unpack_v3.dn_entries[dn_off..dn_off + dc] {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                let (best_w, best_rel) = eval_entry_at_f64(&sc.cold_unpack_v3.dn_segs[s0..s1], d_eval);
                if best_w.is_finite() {
                    let best_k = s0 + best_rel;
                    sc.loop_dn_eval_v3
                        .push((e.a, e.b, best_w, sc.cold_unpack_v3.dn_segs[best_k], sc.cold_unpack_v3.dn_mids[best_k]));
                }
            }
            sc.loop_up_eval_v3.clear();
            for e in &sc.cold_unpack_v3.up_entries[up_off..up_off + uc] {
                let s0 = e.seg_start as usize;
                let s1 = s0 + usize::from(e.seg_len);
                let (best_w, best_rel) = eval_entry_at_f64(&sc.cold_unpack_v3.up_segs[s0..s1], d_eval);
                if best_w.is_finite() {
                    let best_k = s0 + best_rel;
                    sc.loop_up_eval_v3
                        .push((e.a, e.b, best_w, sc.cold_unpack_v3.up_segs[best_k], sc.cold_unpack_v3.up_mids[best_k]));
                }
            }
            if (sc.cold_unpack_v3.node_id as usize) >= g.n_nodes() {
                continue;
            }
            let arcs_w = g.out_arcs(sc.cold_unpack_v3.node_id);
            let loops_w = &sc.cold_unpack_v3.loops;
            let loop_segs_w = &sc.cold_unpack_v3.loop_segs;
            for &(qi, p_w, w1, s1, mid1) in &sc.loop_dn_eval_v3 {
                if (qi as usize) >= d || (p_w as usize) >= arcs_w.len() {
                    continue;
                }
                let in_w = arcs_w[p_w as usize] ^ 1;
                for &(q_w, pi, w2, s2, mid2) in &sc.loop_up_eval_v3 {
                    if (pi as usize) >= d || (q_w as usize) >= arcs_w.len() {
                        continue;
                    }
                    let mut best_t = f64::from(m.turn(in_w, arcs_w[q_w as usize]));
                    let mut w_loop_seg = None;
                    if !loops_w.is_empty()
                        && let Some(l) = loops_w.iter().find(|l| l.p == p_w && l.q == q_w)
                    {
                        let s0 = l.seg_start as usize;
                        let s1_end = s0 + usize::from(l.seg_len);
                        let lsegs = &loop_segs_w[s0..s1_end];
                        let (lw, li) = eval_entry_at_f64(lsegs, d_eval);
                        if lw < best_t {
                            best_t = lw;
                            w_loop_seg = Some(lsegs[li]);
                        }
                    }
                    if !best_t.is_finite() {
                        continue;
                    }
                    let cand = w1 + best_t + w2;
                    let idx = qi as usize * d + pi as usize;
                    if cand < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = cand;
                        sc.loop_wit_v3[idx] = LoopWitnessV3::Excursion {
                            w_pos,
                            p_w,
                            q_w,
                            s1,
                            mid1,
                            s2,
                            mid2,
                            w_loop_seg,
                        };
                    }
                }
            }
        }
    }

    // 3. Exact `(cost, hops)` lexicographic Dijkstra on `2 * d` vertices.
    let nv = 2 * d;
    sc.loop_dist.clear();
    sc.loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
    sc.loop_prev.clear();
    sc.loop_prev.resize(nv, usize::MAX);
    sc.loop_visited.clear();
    sc.loop_visited.resize(nv, false);
    sc.loop_dist[p as usize] = (0.0, 0);
    let goal = d + q as usize;

    for _ in 0..nv {
        let mut best_u = usize::MAX;
        let mut best_d = (f64::INFINITY, u32::MAX);
        for u in 0..nv {
            if !sc.loop_visited[u] && (sc.loop_dist[u].0 < best_d.0 || (sc.loop_dist[u].0 == best_d.0 && sc.loop_dist[u].1 < best_d.1)) {
                best_d = sc.loop_dist[u];
                best_u = u;
            }
        }
        if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
            break;
        }
        sc.loop_visited[best_u] = true;
        if best_u < d {
            let row = &sc.loop_t_raw[best_u * d..(best_u + 1) * d];
            for (qi, &t) in row.iter().enumerate() {
                if !t.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + t, best_d.1 + 1);
                let dst_v = d + qi;
                if cand.0 < sc.loop_dist[dst_v].0 || (cand.0 == sc.loop_dist[dst_v].0 && cand.1 < sc.loop_dist[dst_v].1) {
                    sc.loop_dist[dst_v] = cand;
                    sc.loop_prev[dst_v] = best_u;
                }
            }
        } else {
            let qi = best_u - d;
            let row = &sc.loop_cost[qi * d..(qi + 1) * d];
            for (pi, &l) in row.iter().enumerate() {
                if !l.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + l, best_d.1 + 1);
                if cand.0 < sc.loop_dist[pi].0 || (cand.0 == sc.loop_dist[pi].0 && cand.1 < sc.loop_dist[pi].1) {
                    sc.loop_dist[pi] = cand;
                    sc.loop_prev[pi] = best_u;
                }
            }
        }
    }

    let bound_w = target_w * (1.0 + 1e-5) + 1e-5;
    if !sc.loop_dist[goal].0.is_finite() || sc.loop_dist[goal].0 > bound_w {
        return Err(());
    }

    sc.loop_path.clear();
    let mut cur = goal;
    while cur != p as usize {
        sc.loop_path.push(cur);
        cur = sc.loop_prev[cur];
        if cur == usize::MAX || sc.loop_path.len() > nv {
            return Err(());
        }
    }
    sc.loop_path.push(p as usize);
    sc.loop_path.reverse();

    for win in sc.loop_path.windows(2).rev() {
        if win[0] >= d && win[1] < d {
            let qi = (win[0] - d) as u16;
            let pi = win[1] as u16;
            match sc.loop_wit_v3[qi as usize * d + pi as usize] {
                LoopWitnessV3::SelfLoop(de) => sc.stack.push(UnpackTask::EmitEdge(de)),
                LoopWitnessV3::Excursion {
                    w_pos,
                    p_w,
                    q_w,
                    s1,
                    mid1,
                    s2,
                    mid2,
                    w_loop_seg,
                } => {
                    sc.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
                        u_pos: w_pos,
                        v_pos: z_pos,
                        mid_pos: mid2,
                        seg: s2,
                        a: q_w,
                        b: pi,
                    }));
                    if let Some(wls) = w_loop_seg {
                        sc.stack.push(UnpackTask::TurnLoopV3 {
                            z_pos: w_pos,
                            p: p_w,
                            q: q_w,
                            loop_seg: Some(wls),
                        });
                    }
                    sc.stack.push(UnpackTask::ShortcutV3(ShortcutTaskV3 {
                        u_pos: z_pos,
                        v_pos: w_pos,
                        mid_pos: mid1,
                        seg: s1,
                        a: qi,
                        b: p_w,
                    }));
                }
                LoopWitnessV3::None => return Err(()),
            }
        }
    }
    Ok(())
}

fn unpack_task_v3_with_cache(ctx: &UnpackCtxV3<'_, '_>, initial: UnpackTask, cache: Option<&mut UnpackCache>, out: &mut Vec<u32>) -> Result<(), ()> {
    let mut reader = ctx.m.fast_reader();
    match cache {
        Some(c) => {
            c.scratch.stack.clear();
            c.scratch.stack.push(initial);
            run_unpack_v3(
                ctx,
                &mut reader,
                &mut c.scratch,
                Some(CacheRef {
                    index: &mut c.index,
                    arena: &mut c.arena,
                }),
                out,
            )
        }
        None => {
            let mut sc = UnpackScratch::default();
            sc.stack.push(initial);
            run_unpack_v3(ctx, &mut reader, &mut sc, None, out)
        }
    }
}

pub(crate) fn unpack_shortcut_v3_with_cache(
    ctx: &UnpackCtxV3<'_, '_>,
    task: ShortcutTaskV3,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_task_v3_with_cache(ctx, UnpackTask::ShortcutV3(task), cache, out)
}

pub(crate) fn unpack_turn_loop_v3_with_cache(
    ctx: &UnpackCtxV3<'_, '_>,
    z_pos: u32,
    p: u16,
    q: u16,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_task_v3_with_cache(ctx, UnpackTask::TurnLoopV3 { z_pos, p, q, loop_seg: None }, cache, out)
}

#[cfg(test)]
mod tests {
    use super::super::query::verify_score_and_measure;
    use super::*;
    use crate::cost::{Metric, Params};
    use crate::hierarchy::{Junctions, junction_hierarchy, turn_table};
    use crate::test_support::{Network, at};
    use std::sync::{Arc, OnceLock};

    #[test]
    fn unpack_cache_enforces_bounds_and_slice_limits() {
        let mut cache = UnpackCache::default();
        // Slices shorter than MIN_CACHE_SLICE or longer than MAX_CACHE_SLICE are rejected.
        cache.insert((0, 1, 0, 0), &[10]);
        cache.insert((0, 2, 0, 0), &[10, 11, 12]);
        assert!(cache.get((0, 1, 0, 0)).is_none());
        assert!(cache.get((0, 2, 0, 0)).is_none());
        let huge = vec![7u32; MAX_CACHE_SLICE + 1];
        cache.insert((0, 3, 0, 0), &huge);
        assert!(cache.get((0, 3, 0, 0)).is_none());
        assert_eq!(cache.arena.len(), 0);

        // Valid slice is cached and returned verbatim.
        cache.insert((1, 2, 0, 1), &[1, 2, 3, 4]);
        assert_eq!(cache.get((1, 2, 0, 1)), Some(&[1, 2, 3, 4][..]));

        // Duplicate key does not duplicate arena storage.
        let arena_before = cache.arena.len();
        cache.insert((1, 2, 0, 1), &[9, 9, 9, 9]);
        assert_eq!(cache.arena.len(), arena_before);
        assert_eq!(cache.get((1, 2, 0, 1)), Some(&[1, 2, 3, 4][..]));

        // Arena cap prevents OOM growth.
        let chunk = vec![42u32; 512];
        for k in 0..40_000u32 {
            cache.insert((k, k + 1, 0, 0), &chunk);
        }
        assert!(cache.arena.len() <= MAX_CACHE_ARENA);
        assert!(cache.index.len() <= MAX_CACHE_ENTRIES);

        // Entry cap enforced independently of arena cap.
        cache.clear();
        let tiny = [1u32, 2, 3, 4];
        for k in 0..(MAX_CACHE_ENTRIES as u32 + 100) {
            cache.insert((k, k + 1, 0, 0), &tiny);
        }
        assert_eq!(cache.index.len(), MAX_CACHE_ENTRIES);
        assert!(cache.arena.len() <= MAX_CACHE_ARENA);

        cache.reset();
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn rejected_witness_does_not_poison_unpack_cache_and_tolerance_is_tight() {
        // 8-node chain: 0 - 1 - 2 - 3 - 4 - 5 - 6 - 7, where nodes 1 and 6 have
        // degree 2 (finite straight-through turns) and sit at the top of the order.
        let nodes: Vec<[i32; 2]> = (0..8).map(|i| [i * 1000, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..7u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = vec![0, 7, 2, 3, 4, 5, 1, 6];
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
        let tt = TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c);
        let m = Metric::lazy(&g, p);

        let r1 = h.rank[1];
        let r6 = h.rank[6];
        let arc_idx = h.up_first[r1 as usize] + h.up(r1).iter().position(|&y| y == r6).unwrap() as u32;
        let entry = tt.arc_entries(r1, arc_idx, true).next().unwrap();

        let mut cache = UnpackCache::default();
        let mut out = Vec::new();
        let ctx = UnpackCtx::new(&tt, &g, &m, tt.order());
        // Passing a too-small expected weight must fail and leave the cache clean.
        assert!(
            unpack_shortcut_with_cache(
                &ctx,
                ShortcutSpec {
                    u: r1,
                    v: r6,
                    a: entry.a,
                    b: entry.b,
                    expected_w: entry.w * 0.5,
                    upward: true,
                },
                Some(&mut cache),
                &mut out,
            )
            .is_err()
        );
        assert!(cache.get((r1, r6, entry.a, entry.b)).is_none(), "failed unpack must not poison cache");

        // Now unpacking with the true stored weight succeeds and populates cache.
        out.clear();
        unpack_shortcut_with_cache(
            &ctx,
            ShortcutSpec {
                u: r1,
                v: r6,
                a: entry.a,
                b: entry.b,
                expected_w: entry.w,
                upward: true,
            },
            Some(&mut cache),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vec![2, 4, 6, 8, 10]);
        assert_eq!(cache.get((r1, r6, entry.a, entry.b)), Some(&[2, 4, 6, 8, 10][..]));

        // Verify tightened tolerance in `verify_score_and_measure`: 0.05% error is rejected.
        let src = at(&g, 1, 0.25);
        let dst = at(&g, 5, 0.75);
        assert!(verify_score_and_measure(&g, &m, &src, &dst, &out, 0.0).is_none());
        let mut astar = crate::search::Search::new(&g);
        let found = astar.route(&g, &m, &src, &dst).unwrap();
        assert!(verify_score_and_measure(&g, &m, &src, &dst, &out, found.weight).is_some());
        assert!(
            verify_score_and_measure(&g, &m, &src, &dst, &out, found.weight * 1.0005).is_none(),
            "0.05% cost error must be rejected by tightened 1e-4 verification tolerance"
        );
    }

    #[test]
    fn iterative_unpack_handles_deep_5500_level_chain_on_small_thread_stack() {
        // Comb elimination order on a 5,502-node chain (degree-2 endpoints 1 and
        // 5,500 at top rank) produces a 5,498-level deep shortcut tree that would
        // overflow a 2 MiB OS thread stack if recursive.
        const N: usize = 5_502;
        let nodes: Vec<[i32; 2]> = (0..N).map(|i| [i as i32 * 50, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..(N - 1) as u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(N);
        order.push(0);
        order.push((N - 1) as u32);
        order.extend(2..(N - 2) as u32);
        order.push(1);
        order.push((N - 2) as u32);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, false, &|| false).unwrap();
        let tt = Arc::new(TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c));
        let g = Arc::new(g);

        let r_start = h.rank[1];
        let r_end = h.rank[N - 2];
        let arc_idx = h.up_first[r_start as usize] + h.up(r_start).iter().position(|&y| y == r_end).unwrap() as u32;
        let entry = tt.arc_entries(r_start, arc_idx, true).next().unwrap();

        let tt_t = tt.clone();
        let g_t = g.clone();
        let handle = std::thread::Builder::new()
            .name("deep-unpack-1mb".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let m = Metric::lazy(&g_t, Params::builtin("direct", None).unwrap());
                let mut cache = UnpackCache::default();
                let mut out = Vec::new();
                let ctx = UnpackCtx::new(&tt_t, &g_t, &m, tt_t.order());
                unpack_shortcut_with_cache(
                    &ctx,
                    ShortcutSpec {
                        u: r_start,
                        v: r_end,
                        a: entry.a,
                        b: entry.b,
                        expected_w: entry.w,
                        upward: true,
                    },
                    Some(&mut cache),
                    &mut out,
                )
                .unwrap();
                assert_eq!(out.len(), N - 3);
                for (i, &de) in out.iter().enumerate() {
                    assert_eq!(de, ((i + 1) as u32) * 2);
                }
                assert!(cache.arena.len() <= MAX_CACHE_ARENA);
                assert!(cache.index.len() <= MAX_CACHE_ENTRIES);
            })
            .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn step_unpack_shortcut_prefers_sub_eps_loop_over_direct_turn() {
        // Exercises both the `single_fast` (`len_u == 1 && len_v == 1`) and general
        // (`len_u > 1`) paths in `step_unpack_shortcut` when a lower-loop excursion at
        // witness `z` strictly beats a finite direct turn by less than
        // `2 * expected_w * f32::EPSILON` (so `sum_w + raw_t <= target_thresh`).
        for add_parallel in [false, true] {
            let mut net = Network::new(&[
                [-900_010_000, 380_000_000], // 0: West
                [-900_000_000, 380_000_000], // 1: Center (contracted before 0 and 2 -> witness z)
                [-900_000_000, 380_010_000], // 2: North (left turn from West = +100.0 s)
                [-900_020_000, 380_000_000], // 3: Far West (feeder so node 0 has straight-through turn)
                [-900_000_000, 380_020_000], // 4: Far North (exit so node 2 has straight-through turn)
            ]);
            let set_unit = |s: &mut crate::test_support::Street| {
                s.way.bike_speed_fwd = 3.6;
                s.way.bike_speed_bwd = 3.6;
                s.way.bike_priority = 1.0;
            };
            set_unit(net.edge(0, 1)); // e0: de 0 (0->1), 1 (1->0)
            set_unit(net.edge(1, 2)); // e1: de 2 (1->2), 3 (2->1)
            {
                let n1 = net.nodes[1];
                let sl = net.edge(1, 1); // e2: de 4 (fwd self-loop), 5 (bwd)
                set_unit(sl);
                sl.shape = vec![
                    n1,
                    [-899_995_000, 380_000_000], // leave straight East (0 s turn from West)
                    [-899_995_000, 379_995_000],
                    [-900_000_000, 379_995_000], // return straight from South (0 s turn to North)
                    n1,
                ];
            }
            set_unit(net.edge(3, 0)); // e3: feeder into 0
            set_unit(net.edge(2, 4)); // e4: exit out of 2
            if add_parallel {
                let (n0, n1) = (net.nodes[0], net.nodes[1]);
                let alt = net.edge(0, 1); // e5: parallel 0->1 forces `len_u >= 2` (general path)
                set_unit(alt);
                alt.shape = vec![n0, [-900_005_000, 380_003_000], n1];
            }

            let mut g = net.build();
            let mut p = Params::builtin("direct", None).unwrap();
            p.distance_influence = 0.0;
            p.turns = true;
            p.left = 100.0;
            p.right = 100.0;
            p.sharp_extra = 0.0;

            let probe = Metric::lazy(&g, p.clone());
            let raw_t = probe.turn(0, 2);
            assert!(raw_t.is_finite() && raw_t >= 50.0, "expected large left turn, got {raw_t}");
            let per_m = probe.weight(4) / g.edge_len(2);
            // Make the self-loop beat `raw_t` by ~0.04 s, well inside `2 * 400_100 * f32::EPSILON` (~0.095 s).
            let loop_len = (raw_t - 0.04) / per_m;
            let mut lens = vec![200_000.0f32, 200_000.0, loop_len, 10.0, 10.0];
            if add_parallel {
                lens.push(205_000.0);
            }
            g.set_v4_edge_len(Box::leak(lens.into_boxed_slice()));
            g.graph_id = crate::graph::compute_graph_id(&g);

            let m = Metric::lazy(&g, p.clone());
            let w1 = m.weight(0);
            let w2 = m.weight(2);
            let loop_w = m.weight(4);
            assert!(loop_w < raw_t, "loop_w={loop_w} must strictly beat raw_t={raw_t}");

            let j = Junctions::of(&g);
            let order = vec![3, 4, 1, 0, 2]; // rank(1)=2 contracted before 0 (3) and 2 (4)
            let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
            let down = Arc::new(h.down());
            let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
            let c = turn_table::customize_with(&g, &h, &down, &prof, false, &|| false).unwrap();
            let tt = TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c);

            let r_u = h.rank[0];
            let r_v = h.rank[2];
            let z = h.rank[1];
            assert!(z < r_u && r_u < r_v);
            assert!(tt.has_loop(z), "witness z must carry the self-loop override");

            // Verify we hit the intended code path (`single_fast` vs general).
            let z_u_arc = h.up_first[z as usize] + h.up(z).iter().position(|&y| y == r_u).unwrap() as u32;
            let z_v_arc = h.up_first[z as usize] + h.up(z).iter().position(|&y| y == r_v).unwrap() as u32;
            let v1 = tt.v1().unwrap();
            if add_parallel {
                assert!(v1.down_arc_len[z_u_arc as usize] >= 2, "expected general path with len_u >= 2");
            } else {
                assert_eq!(v1.down_arc_len[z_u_arc as usize], 1, "expected single_fast len_u == 1");
                assert_eq!(v1.up_arc_len[z_v_arc as usize], 1, "expected single_fast len_v == 1");
            }

            let a = g.out_arcs(0).iter().position(|&de| de == 0).unwrap() as u16;
            let b = g.out_arcs(2).iter().position(|&de| de == 3).unwrap() as u16;
            let uv_arc = h.up_first[r_u as usize] + h.up(r_u).iter().position(|&y| y == r_v).unwrap() as u32;
            let entry = tt
                .arc_entries(r_u, uv_arc, true)
                .find(|e| e.a == a && e.b == b)
                .expect("shortcut (0->2)[a, b] present");

            // Confirm `w1 + w2 + raw_t` falls inside `target_thresh`, which is the exact
            // condition where breaking on `raw_t` before checking loops drops the loop.
            let bound_w = f64::from(entry.w) * (1.0 + 1e-5) + 1e-5;
            let target_thresh = (f64::from(entry.w) + 2.0 * f64::from(entry.w.abs() * f32::EPSILON).max(1e-7)).min(bound_w);
            assert!(
                f64::from(w1) + f64::from(w2) + f64::from(raw_t) <= target_thresh,
                "expected direct turn inside target_thresh (add_parallel={add_parallel})"
            );

            let mut out = Vec::new();
            let ctx = UnpackCtx::new(&tt, &g, &m, tt.order());
            unpack_shortcut_with_cache(
                &ctx,
                ShortcutSpec {
                    u: r_u,
                    v: r_v,
                    a,
                    b,
                    expected_w: entry.w,
                    upward: true,
                },
                None,
                &mut out,
            )
            .unwrap();
            assert_eq!(
                out,
                vec![0, 4, 2],
                "shortcut must unpack the strictly cheaper self-loop excursion (add_parallel={add_parallel})"
            );
        }
    }

    #[test]
    fn run_unpack_cold_matches_run_unpack_across_loops_and_deep_handoff() {
        // 1. Deep comb chain (> MAX_UNPACK_WAVES = 32) verifying wavefront-to-DFS
        //    handoff produces bit-for-bit identical directed edges.
        const N: usize = 96;
        let nodes: Vec<[i32; 2]> = (0..N).map(|i| [i as i32 * 50, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..(N - 1) as u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(N);
        order.push(0);
        order.push((N - 1) as u32);
        order.extend(2..(N - 2) as u32);
        order.push(1);
        order.push((N - 2) as u32);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, false, &|| false).unwrap();
        let tt = TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c);
        let m = Metric::lazy(&g, p);
        let ctx = UnpackCtx::new(&tt, &g, &m, tt.order());

        let r_start = h.rank[1];
        let r_end = h.rank[N - 2];
        let arc_idx = h.up_first[r_start as usize] + h.up(r_start).iter().position(|&y| y == r_end).unwrap() as u32;
        let entry = tt.arc_entries(r_start, arc_idx, true).next().unwrap();
        let task = UnpackTask::Shortcut(ShortcutTask::from_spec(
            &g,
            tt.order(),
            ShortcutSpec {
                u: r_start,
                v: r_end,
                a: entry.a,
                b: entry.b,
                expected_w: entry.w,
                upward: true,
            },
        ));

        let mut reader = m.fast_reader();
        let mut sc_dfs = UnpackScratch::default();
        let mut out_dfs = Vec::new();
        sc_dfs.stack.push(task);
        run_unpack(&ctx, &mut reader, &mut sc_dfs, None, &mut out_dfs).unwrap();

        let mut sc_cold = UnpackScratch::default();
        let mut pf = PrefetchScratch::default();
        let mut out_cold = Vec::new();
        sc_cold.stack.push(task);
        run_unpack_cold(
            &ctx,
            &mut reader,
            &mut sc_cold,
            &mut pf,
            Coldness { hier_or_tt: true, swmap: true },
            &mut out_cold,
        )
        .unwrap();

        assert_eq!(out_cold.len(), N - 3);
        assert_eq!(out_cold, out_dfs, "cold wavefront unpack + DFS handoff must match run_unpack bit-for-bit");

        // 1b. Exhausted per-query budget must immediately hand off to DFS on wave 0
        //     without entering `prefetch_unpack_wave` while emitting bit-for-bit identical edges.
        let mut out_exhausted = Vec::new();
        sc_cold.stack.clear();
        sc_cold.stack.push(task);
        pf.unpack_witnesses.clear();
        pf.exhaust_budget_for_test();
        run_unpack_cold(
            &ctx,
            &mut reader,
            &mut sc_cold,
            &mut pf,
            Coldness { hier_or_tt: true, swmap: true },
            &mut out_exhausted,
        )
        .unwrap();
        assert!(
            pf.unpack_witnesses.is_empty(),
            "budget-exhausted run_unpack_cold must hand off to DFS before running prefetch_unpack_wave"
        );
        assert_eq!(
            out_exhausted, out_dfs,
            "budget-exhausted cold unpack must hand off to DFS and match bit-for-bit"
        );
        pf.reset_session();

        // 2. Self-loop + parallel-edge TurnLoop/Shortcut graph verifying exact parity.
        let mut lnet = Network::new(&[
            [-900_010_000, 380_000_000],
            [-900_000_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-900_020_000, 380_000_000],
            [-900_000_000, 380_020_000],
        ]);
        let set_u = |s: &mut crate::test_support::Street| {
            s.way.bike_speed_fwd = 3.6;
            s.way.bike_speed_bwd = 3.6;
            s.way.bike_priority = 1.0;
        };
        set_u(lnet.edge(0, 1));
        set_u(lnet.edge(1, 2));
        {
            let n1 = lnet.nodes[1];
            let sl = lnet.edge(1, 1);
            set_u(sl);
            sl.shape = vec![n1, [-899_995_000, 380_000_000], [-899_995_000, 379_995_000], [-900_000_000, 379_995_000], n1];
        }
        set_u(lnet.edge(3, 0));
        set_u(lnet.edge(2, 4));
        let mut lg = lnet.build();
        let mut lp = Params::builtin("direct", None).unwrap();
        lp.distance_influence = 0.0;
        lp.turns = true;
        lp.left = 100.0;
        lp.right = 100.0;
        lp.sharp_extra = 0.0;
        let lprobe = Metric::lazy(&lg, lp.clone());
        let lper_m = lprobe.weight(4) / lg.edge_len(2);
        let loop_len = (lprobe.turn(0, 2) - 5.0) / lper_m;
        lg.set_v4_edge_len(Box::leak(vec![200.0f32, 200.0, loop_len, 10.0, 10.0].into_boxed_slice()));
        lg.graph_id = crate::graph::compute_graph_id(&lg);

        let lm = Metric::lazy(&lg, lp.clone());
        let lj = Junctions::of(&lg);
        let lh = Arc::new(junction_hierarchy(&lj, &[3, 4, 1, 0, 2]).unwrap());
        let ldown = Arc::new(lh.down());
        let lprof = turn_table::Profile::of(&lg, "direct", &lp).unwrap();
        let lc = turn_table::customize_with(&lg, &lh, &ldown, &lprof, false, &|| false).unwrap();
        let ltt = TurnTable::from_customized(lh.clone(), ldown, Arc::new(OnceLock::new()), lc);
        let lctx = UnpackCtx::new(&ltt, &lg, &lm, ltt.order());

        let ru = lh.rank[0];
        let rv = lh.rank[2];
        let a = lg.out_arcs(0).iter().position(|&de| de == 0).unwrap() as u16;
        let b = lg.out_arcs(2).iter().position(|&de| de == 3).unwrap() as u16;
        let uv_arc = lh.up_first[ru as usize] + lh.up(ru).iter().position(|&y| y == rv).unwrap() as u32;
        let le = ltt.arc_entries(ru, uv_arc, true).find(|e| e.a == a && e.b == b).unwrap();
        let ltask = UnpackTask::Shortcut(ShortcutTask::from_spec(
            &lg,
            ltt.order(),
            ShortcutSpec {
                u: ru,
                v: rv,
                a,
                b,
                expected_w: le.w,
                upward: true,
            },
        ));
        let mut lreader = lm.fast_reader();
        let mut lout_dfs = Vec::new();
        sc_dfs.stack.clear();
        sc_dfs.stack.push(ltask);
        run_unpack(&lctx, &mut lreader, &mut sc_dfs, None, &mut lout_dfs).unwrap();

        let mut lout_cold = Vec::new();
        sc_cold.stack.clear();
        sc_cold.stack.push(ltask);
        run_unpack_cold(
            &lctx,
            &mut lreader,
            &mut sc_cold,
            &mut pf,
            Coldness { hier_or_tt: true, swmap: true },
            &mut lout_cold,
        )
        .unwrap();
        assert_eq!(lout_cold, vec![0, 4, 2]);
        assert_eq!(lout_cold, lout_dfs);
    }
}
