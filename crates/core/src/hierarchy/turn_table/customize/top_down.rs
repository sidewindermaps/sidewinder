//! Phase 2 of streaming multifrontal Turn-Table CCH customization:
//! pre-order supernodal perfect customization, `tin`-routed transitive witness
//! pinning (`PinReq`), dominated-entry pruning, and rank-range bucket output.

use super::super::super::Hierarchy;
use super::super::super::supernode::SupernodeTree;
use super::super::Entry;
use super::super::v2::V2EncodeScratch;
use super::PERFECT_EPS_REL;
use super::front::{
    ChunkPlan, FrontLayout, FrontTurnsTd, MAX_PAR_DEPTH, StopLatch, WIT_DIRECT, extract_child_perf, map_child_vertices, plan_parallel_split, td_relax_downward,
    td_relax_upward,
};
use super::spill::{BucketWriter, BucketWriterV2, LoadedChunk, LoopStore, OutputBuckets, OutputBucketsV2, RankSpillBuf, UpwardSpillReader, WitEntry};
use crate::cost::Metric;
use crate::graph::Graph;
use anyhow::{Result, ensure};
use std::rc::Rc;
use std::sync::Mutex;

/// Threshold below which a supernode reuses the worker's small `m_perf` buffer
/// (`<= 128 × 128 × 4 B = 64 KiB`) instead of allocating a fresh `Vec`.
const SMALL_FRONT_PORTS: usize = 128;

const PIN_UP_BIT: u16 = 0x8000;
const PIN_PORT_MASK: u16 = 0x7FFF;

/// Subtree-routed witness pin request (`24 bytes`, `#[repr(C)]`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PinReq {
    /// Target lower vertex rank `< x`.
    z: u32,
    /// DFS pre-order timestamp `tin[supernode_of(z)]` for O(1) subtree routing.
    z_tin: u32,
    /// Lower higher-endpoint rank (`x > z`).
    x: u32,
    /// Upper higher-endpoint rank (`y > x` for shortcut; `y == x` for loop excursion).
    y: u32,
    /// Expected shortcut or loop-excursion weight.
    w: f32,
    /// Bit 15: `1` = upward (`x -> z -> y` or loop `x -> z -> x`), `0` = downward (`y -> z -> x`);
    /// bits 0..15: start port `a`.
    a_dir: u16,
    /// Arrival port `b`.
    b: u16,
}

/// Computes DFS pre-order timestamps `tin[0..n_sn]` visiting `sn.roots()` and
/// `sn.children(s)` in exact stored order using an explicit heap stack (`O(1)`
/// OS stack, zero `tout` array).
fn build_tin(sn: &SupernodeTree) -> Vec<u32> {
    let n_sn = sn.n_supernodes();
    let mut tin = vec![0u32; n_sn];
    let mut stack: Vec<u32> = Vec::with_capacity(64);
    for &r in sn.roots().iter().rev() {
        stack.push(r);
    }
    let mut clock = 0u32;
    while let Some(s) = stack.pop() {
        tin[s as usize] = clock;
        clock += 1;
        for &c in sn.children(s).iter().rev() {
            stack.push(c);
        }
    }
    debug_assert_eq!(clock as usize, n_sn);
    tin
}

#[inline(always)]
fn pin_verify_thresh(w: f32) -> f64 {
    f64::from(w) + 1.5 * f64::from(w.abs() * f32::EPSILON).max(1e-7)
}

/// Phase 2 output sink selector (`SWTTCH01` rank buckets vs `SWTTCH02` pos buckets).
#[derive(Clone, Copy)]
pub(crate) enum TopDownOut<'a> {
    V1(&'a OutputBuckets),
    V2 {
        buckets: &'a OutputBucketsV2,
        rank_to_pos: &'a [u32],
        hot_count: usize,
    },
}

/// Reusable worker pool for Top-Down Phase 2.
struct TdWorkerPool {
    free: Mutex<Vec<TdWorker>>,
    num_buckets: usize,
    is_v2: bool,
}

impl TdWorkerPool {
    fn new(num_buckets: usize, is_v2: bool) -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            num_buckets,
            is_v2,
        }
    }

    fn checkout(&self) -> TdWorkerGuard<'_> {
        let existing = { self.free.lock().unwrap_or_else(|e| e.into_inner()).pop() };
        let worker = existing.unwrap_or_else(|| TdWorker::new(self.num_buckets, self.is_v2));
        TdWorkerGuard {
            pool: self,
            worker: Some(worker),
        }
    }

    fn into_inner(self) -> Vec<TdWorker> {
        self.free.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

struct TdWorkerGuard<'a> {
    pool: &'a TdWorkerPool,
    worker: Option<TdWorker>,
}

impl std::ops::Deref for TdWorkerGuard<'_> {
    type Target = TdWorker;
    fn deref(&self) -> &TdWorker {
        self.worker.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for TdWorkerGuard<'_> {
    fn deref_mut(&mut self) -> &mut TdWorker {
        self.worker.as_mut().unwrap()
    }
}

impl Drop for TdWorkerGuard<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            self.pool.free.lock().unwrap_or_else(|e| e.into_inner()).push(w);
        }
    }
}

struct TdWorker {
    bucket_writer_v1: Option<BucketWriter>,
    bucket_writer_v2: Option<BucketWriterV2>,
    v2_enc: V2EncodeScratch,
    layout: FrontLayout,
    rank_buf: RankSpillBuf,
    turns_tmp: Vec<f32>,
    mat_tmp: Vec<f64>,
    small_m_perf: Vec<f32>,
    xu_rows: Vec<Vec<(u32, f32)>>,
    xu_off: Vec<u32>,
    xu_pairs: Vec<(u32, f32)>,
    u_in_to_x_by_k: Vec<f32>,
    u_in_to_x_t: Vec<f32>,
    active_k: Vec<u32>,
    acc_f64: Vec<f64>,
    a_pb: Vec<f64>,
    m_perf_f64: Vec<f64>,
    pin_up: Vec<bool>,
    pin_dn: Vec<bool>,
    kept_up_counts: Vec<u32>,
    kept_dn_counts: Vec<u32>,
    kept_up_plain: Vec<Entry>,
    kept_dn_plain: Vec<Entry>,
    kept_up_wit: Vec<WitEntry>,
    kept_dn_wit: Vec<WitEntry>,
    kept_up_all_wit: Vec<WitEntry>,
    kept_dn_all_wit: Vec<WitEntry>,
    poll_ticks: u32,
}

impl TdWorker {
    fn new(num_buckets: usize, is_v2: bool) -> Self {
        Self {
            bucket_writer_v1: (!is_v2).then(|| BucketWriter::new(num_buckets)),
            bucket_writer_v2: is_v2.then(|| BucketWriterV2::new(num_buckets)),
            v2_enc: V2EncodeScratch::default(),
            layout: FrontLayout::default(),
            rank_buf: RankSpillBuf::default(),
            turns_tmp: Vec::new(),
            mat_tmp: Vec::new(),
            small_m_perf: Vec::new(),
            xu_rows: Vec::new(),
            xu_off: Vec::new(),
            xu_pairs: Vec::new(),
            u_in_to_x_by_k: Vec::new(),
            u_in_to_x_t: Vec::new(),
            active_k: Vec::new(),
            acc_f64: Vec::new(),
            a_pb: Vec::new(),
            m_perf_f64: Vec::new(),
            pin_up: Vec::new(),
            pin_dn: Vec::new(),
            kept_up_counts: Vec::new(),
            kept_dn_counts: Vec::new(),
            kept_up_plain: Vec::new(),
            kept_dn_plain: Vec::new(),
            kept_up_wit: Vec::new(),
            kept_dn_wit: Vec::new(),
            kept_up_all_wit: Vec::new(),
            kept_dn_all_wit: Vec::new(),
            poll_ticks: 0,
        }
    }
}

struct TdCtx<'a, 'g> {
    g: &'g Graph,
    m: &'a Metric<'g>,
    dir_weights: &'a [f32],
    h: &'a Hierarchy,
    junction: &'a [u32],
    sn: &'a SupernodeTree,
    plan: &'a ChunkPlan,
    tin: &'a [u32],
    loops: &'a LoopStore,
    upward_spill: &'a UpwardSpillReader,
    out: TopDownOut<'a>,
    latch: &'a StopLatch<'a>,
    workers: TdWorkerPool,
}

/// Inputs handed down from a parent supernode `S` to one child supernode `C`.
struct TdChildInput {
    perf: Vec<f32>,
    turns: FrontTurnsTd,
    pins: Vec<PinReq>,
}

/// Runs Phase 2 top-down supernodal perfect customization and witness pinning
/// across all supernode roots, streaming surviving entries into `out_buckets`.
/// Returns `Ok(None)` if cancelled via `latch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_top_down(
    g: &Graph,
    m: &Metric<'_>,
    dir_weights: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    sn: &SupernodeTree,
    plan: &ChunkPlan,
    loops: &LoopStore,
    upward_spill: &UpwardSpillReader,
    out: TopDownOut<'_>,
    latch: &StopLatch<'_>,
) -> Result<Option<()>> {
    if latch.poll() {
        return Ok(None);
    }
    let (num_buckets, is_v2) = match out {
        TopDownOut::V1(b) => (b.num_buckets(), false),
        TopDownOut::V2 { buckets, .. } => (buckets.num_buckets(), true),
    };
    let tin = build_tin(sn);
    let ctx = TdCtx {
        g,
        m,
        dir_weights,
        h,
        junction,
        sn,
        plan,
        tin: &tin,
        loops,
        upward_spill,
        out,
        latch,
        workers: TdWorkerPool::new(num_buckets, is_v2),
    };

    let roots = sn.roots();
    if eval_td_roots(&ctx, roots, plan.cfg.max_frontal_budget, 0)?.is_none() {
        return Ok(None);
    }

    for mut w in ctx.workers.into_inner() {
        match out {
            TopDownOut::V1(out_buckets) => {
                w.bucket_writer_v1.as_mut().expect("v1 bucket_writer").flush_all(out_buckets)?;
            }
            TopDownOut::V2 { buckets, .. } => {
                w.bucket_writer_v2.as_mut().expect("v2 bucket_writer").flush_all(buckets)?;
            }
        }
    }
    Ok(Some(()))
}

fn eval_td_roots(ctx: &TdCtx<'_, '_>, roots: &[u32], budget: usize, par_depth: u32) -> Result<Option<()>> {
    if ctx.latch.poll() {
        return Ok(None);
    }
    if roots.is_empty() {
        return Ok(Some(()));
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(roots, ctx.sn, ctx.plan, budget, false)
    {
        let (l, r) = rayon::join(
            || eval_td_roots(ctx, &roots[..split.mid], split.left_budget, par_depth + 1),
            || eval_td_roots(ctx, &roots[split.mid..], split.right_budget, par_depth + 1),
        );
        return match (l?, r?) {
            (Some(()), Some(())) => Ok(Some(())),
            _ => Ok(None),
        };
    }

    for &r in roots {
        if eval_td_subtree(ctx, r, Vec::new(), FrontTurnsTd::empty(), Vec::new(), budget, par_depth + 1)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(()))
}

fn eval_td_children(ctx: &TdCtx<'_, '_>, children: &[u32], mut inputs: Vec<TdChildInput>, budget: usize, par_depth: u32) -> Result<Option<()>> {
    debug_assert_eq!(children.len(), inputs.len());
    if ctx.latch.poll() {
        return Ok(None);
    }
    if children.is_empty() {
        return Ok(Some(()));
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(children, ctx.sn, ctx.plan, budget, false)
    {
        let right_inputs = inputs.split_off(split.mid);
        let left_inputs = inputs;
        let (l, r) = rayon::join(
            || eval_td_children(ctx, &children[..split.mid], left_inputs, split.left_budget, par_depth + 1),
            || eval_td_children(ctx, &children[split.mid..], right_inputs, split.right_budget, par_depth + 1),
        );
        return match (l?, r?) {
            (Some(()), Some(())) => Ok(Some(())),
            _ => Ok(None),
        };
    }

    let mut rem_bytes: usize = inputs.iter().map(|inp| inp.perf.len() * 4).sum();
    for (&c, inp) in children.iter().zip(inputs) {
        rem_bytes = rem_bytes.saturating_sub(inp.perf.len() * 4);
        let child_budget = budget.saturating_sub(rem_bytes);
        if eval_td_subtree(ctx, c, inp.perf, inp.turns, inp.pins, child_budget, par_depth + 1)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(()))
}

/// Evaluates one supernode subtree top-down, tail-looping along spines with
/// a single heavy child (including arbitrary pendant light siblings) and
/// switching to the explicit heap-stack iterative evaluator for small subtrees
/// or when `par_depth >= MAX_PAR_DEPTH`.
fn eval_td_subtree(
    ctx: &TdCtx<'_, '_>,
    mut sn_id: u32,
    mut parent_perf: Vec<f32>,
    mut parent_turns: FrontTurnsTd,
    mut incoming_pins: Vec<PinReq>,
    budget: usize,
    par_depth: u32,
) -> Result<Option<()>> {
    // Check out one worker for the entire spine (zero mutex churn), dropping it
    // before any multi-way child recursion or `rayon::join`.
    let mut worker = ctx.workers.checkout();
    loop {
        if ctx.latch.is_stopped() {
            return Ok(None);
        }
        if !ctx.plan.is_big(sn_id) || par_depth >= MAX_PAR_DEPTH {
            return eval_td_iterative(ctx, &mut worker, sn_id, parent_perf, parent_turns, incoming_pins);
        }
        if ctx.latch.poll() {
            return Ok(None);
        }

        // Every big supernode is a solo chunk root (`n_records == 1`) and all
        // its children are chunk roots, so load and drop the solo chunk cleanly.
        debug_assert!(ctx.plan.is_chunk_root(sn_id));
        let chunk = ctx.upward_spill.load_chunk(sn_id)?;
        let Some(mut child_inputs) = solve_supernode(ctx, &mut worker, sn_id, parent_perf, parent_turns, incoming_pins, &chunk)? else {
            return Ok(None);
        };
        drop(chunk);

        let children = ctx.sn.children(sn_id);
        if children.is_empty() {
            return Ok(Some(()));
        }
        let n_big = children.partition_point(|&c| ctx.plan.is_big(c));
        let light_tris: u64 = if children.len() > 1 && n_big == 1 {
            children[1..].iter().map(|&c| ctx.sn.subtree_tris(c)).sum()
        } else {
            0
        };
        if children.len() == 1 || (n_big == 1 && light_tris < ctx.plan.cfg.par_min_tris) {
            // Evaluate any light pendant siblings iteratively on this worker
            // before tail-looping into the single heavy child (`children[0]`),
            // freeing each light child's input immediately.
            for (&light_c, inp) in children[1..].iter().zip(child_inputs.drain(1..)) {
                if eval_td_iterative(ctx, &mut worker, light_c, inp.perf, inp.turns, inp.pins)?.is_none() {
                    return Ok(None);
                }
            }
            let heavy = child_inputs.pop().unwrap();
            sn_id = children[0];
            parent_perf = heavy.perf;
            parent_turns = heavy.turns;
            incoming_pins = heavy.pins;
            continue;
        }
        drop(worker);
        return eval_td_children(ctx, children, child_inputs, budget, par_depth);
    }
}

struct TdIterTask {
    sn: u32,
    perf: Vec<f32>,
    turns: FrontTurnsTd,
    pins: Vec<PinReq>,
    chunk: Option<Rc<LoadedChunk>>,
}

/// Explicit heap-stack iterative pre-order evaluator (`O(1)` OS call stack).
/// Non-chunk-root children share their parent's `Rc<LoadedChunk>` and run
/// before chunk-root children so at most one chunk (`<= 80 KB`) stays live.
fn eval_td_iterative(
    ctx: &TdCtx<'_, '_>,
    worker: &mut TdWorker,
    root_sn: u32,
    root_perf: Vec<f32>,
    root_turns: FrontTurnsTd,
    root_pins: Vec<PinReq>,
) -> Result<Option<()>> {
    debug_assert!(ctx.plan.is_chunk_root(root_sn));
    let mut stack: Vec<TdIterTask> = Vec::with_capacity(64);
    stack.push(TdIterTask {
        sn: root_sn,
        perf: root_perf,
        turns: root_turns,
        pins: root_pins,
        chunk: None,
    });

    while let Some(task) = stack.pop() {
        worker.poll_ticks = worker.poll_ticks.wrapping_add(1);
        if (worker.poll_ticks & 255) == 0 && ctx.latch.poll() {
            return Ok(None);
        }

        let chunk: Rc<LoadedChunk> = match task.chunk {
            Some(c) => c,
            None => Rc::new(ctx.upward_spill.load_chunk(task.sn)?),
        };
        let Some(mut child_inputs) = solve_supernode(ctx, worker, task.sn, task.perf, task.turns, task.pins, &chunk)? else {
            return Ok(None);
        };
        let children = ctx.sn.children(task.sn);
        debug_assert_eq!(children.len(), child_inputs.len());

        // Fast path for single child (most common): zero intermediate Vecs!
        if children.len() == 1 {
            let c = children[0];
            let inp = child_inputs.pop().unwrap();
            let c_chunk = (!ctx.plan.is_chunk_root(c)).then_some(chunk);
            stack.push(TdIterTask {
                sn: c,
                perf: inp.perf,
                turns: inp.turns,
                pins: inp.pins,
                chunk: c_chunk,
            });
            continue;
        }

        // Push chunk-root children FIRST (with `chunk: None`), then in-chunk
        // children LAST (sharing `Rc<LoadedChunk>`), so in-chunk descendants
        // finish and drop `chunk` before any chunk-root child loads a new chunk.
        let mut opts: Vec<Option<TdChildInput>> = child_inputs.into_iter().map(Some).collect();
        for i in (0..children.len()).rev() {
            let c = children[i];
            if ctx.plan.is_chunk_root(c) {
                let inp = opts[i].take().unwrap();
                stack.push(TdIterTask {
                    sn: c,
                    perf: inp.perf,
                    turns: inp.turns,
                    pins: inp.pins,
                    chunk: None,
                });
            }
        }
        for i in (0..children.len()).rev() {
            if let Some(inp) = opts[i].take() {
                stack.push(TdIterTask {
                    sn: children[i],
                    perf: inp.perf,
                    turns: inp.turns,
                    pins: inp.pins,
                    chunk: Some(Rc::clone(&chunk)),
                });
            }
        }
    }

    Ok(Some(()))
}

/// Solves one supernode `S = [s_0 .. s_{k-1}]` in descending rank order,
/// resolving incoming pins locally, pruning basic entries against `M_perf`,
/// streaming survivors into `OutputBuckets`, routing outgoing `PinReq`s, and
/// extracting child inputs before dropping `M_perf` and `FrontTurnsTd`.
#[allow(clippy::too_many_arguments)]
fn solve_supernode(
    ctx: &TdCtx<'_, '_>,
    worker: &mut TdWorker,
    sn_id: u32,
    parent_perf: Vec<f32>,
    parent_turns: FrontTurnsTd,
    incoming_pins: Vec<PinReq>,
    chunk: &LoadedChunk,
) -> Result<Option<Vec<TdChildInput>>> {
    worker.layout.init(ctx.g, ctx.h, ctx.junction, ctx.sn, sn_id);
    let k = worker.layout.k;
    let f = worker.layout.f;
    let p_s = worker.layout.p_s;
    let p_u = worker.layout.p_u;
    let p_f = worker.layout.p_f;
    let first = worker.layout.first;
    let end = worker.layout.end;
    let sep = ctx.sn.separator(ctx.h, sn_id);
    let tin_s = ctx.tin[sn_id as usize];

    // Step 1: Allocate `m_perf` (`p_f × p_f`), seed trailing `parent_perf`, drop `parent_perf`.
    let use_small = p_f <= SMALL_FRONT_PORTS;
    let cells = p_f * p_f;
    let mut big_m_perf = if use_small { Vec::new() } else { vec![f32::INFINITY; cells] };
    let m_perf: &mut [f32] = if use_small {
        worker.small_m_perf.clear();
        worker.small_m_perf.resize(cells, f32::INFINITY);
        &mut worker.small_m_perf
    } else {
        &mut big_m_perf
    };
    if p_u > 0 {
        debug_assert_eq!(parent_perf.len(), p_u * p_u);
        for i in 0..p_u {
            let dst = (p_s + i) * p_f + p_s;
            m_perf[dst..dst + p_u].copy_from_slice(&parent_perf[i * p_u..(i + 1) * p_u]);
        }
    }
    drop(parent_perf);

    // Build closed turn tables `FrontTurnsTd` once for `S` (forwarding `parent_turns` for `U_S`).
    let front_turns = FrontTurnsTd::build_for_supernode(
        &worker.layout,
        parent_turns,
        ctx.g,
        ctx.m,
        ctx.dir_weights,
        ctx.loops,
        ctx.junction,
        &mut worker.mat_tmp,
        &mut worker.turns_tmp,
    );

    // Partition `incoming_pins` into `own_pins[0..k]` and `desc_pins`.
    let mut own_pins: Vec<Vec<PinReq>> = Vec::new();
    let mut desc_pins: Vec<PinReq> = Vec::new();
    if !incoming_pins.is_empty() {
        for req in incoming_pins {
            if req.z_tin == tin_s {
                if own_pins.is_empty() {
                    own_pins.resize_with(k, Vec::new);
                }
                let idx = (req.z - first) as usize;
                debug_assert!(idx < k);
                own_pins[idx].push(req);
            } else {
                desc_pins.push(req);
            }
        }
    }

    let sn_bytes = chunk.supernode_record(sn_id);

    // Step 2: Solve `s_{k-1}, ..., s_0` in descending rank order.
    for j in (0..k).rev() {
        if p_f >= 128 && (j & 15) == 0 && ctx.latch.poll() {
            return Ok(None);
        }
        let x = first + j as u32;
        let d_x = usize::from(worker.layout.deg[j]);
        let off_j = worker.layout.off[j] as usize;
        let r_start = worker.layout.off[j + 1] as usize;
        let du = f - (j + 1);
        let p_a = p_f - r_start;

        worker.rank_buf.decode(sn_bytes, k, j, du);

        // 2.1 Resolve incoming witness pins for `x`.
        let t_x_star = front_turns.get(j);
        worker.pin_up.clear();
        worker.pin_dn.clear();
        let has_own_pins = !own_pins.is_empty() && !own_pins[j].is_empty();
        if has_own_pins {
            worker.pin_up.resize(worker.rank_buf.up_entries.len(), false);
            worker.pin_dn.resize(worker.rank_buf.down_entries.len(), false);
            let pins_for_x = std::mem::take(&mut own_pins[j]);
            for req in pins_for_x {
                debug_assert_eq!(req.z, x);
                let ix = pos_in_up_of_rank(x, end, sep, req.x);
                let iy = if req.y == req.x { ix } else { pos_in_up_of_rank(x, end, sep, req.y) };
                let upward = (req.a_dir & PIN_UP_BIT) != 0;
                let a = req.a_dir & PIN_PORT_MASK;
                let b = req.b;
                let (i_dn, i_up) = if upward { (ix, iy) } else { (iy, ix) };

                let dn_lo = worker.rank_buf.down_off[i_dn] as usize;
                let dn_hi = worker.rank_buf.down_off[i_dn + 1] as usize;
                let up_lo = worker.rank_buf.up_off[i_up] as usize;
                let up_hi = worker.rank_buf.up_off[i_up + 1] as usize;
                let dn_slice = &worker.rank_buf.down_entries[dn_lo..dn_hi];
                let up_slice = &worker.rank_buf.up_entries[up_lo..up_hi];

                let mut best_cost = f64::INFINITY;
                let mut best_i1 = usize::MAX;
                let mut best_i2 = usize::MAX;
                for (i1, &e1) in dn_slice.iter().enumerate() {
                    if e1.a != a {
                        continue;
                    }
                    let w1 = f64::from(e1.w);
                    let t_row = &t_x_star[e1.b as usize * d_x..(e1.b as usize + 1) * d_x];
                    for (i2, &e2) in up_slice.iter().enumerate() {
                        if e2.b != b {
                            continue;
                        }
                        let t = t_row[e2.a as usize];
                        if !t.is_finite() {
                            continue;
                        }
                        let cost = w1 + t + f64::from(e2.w);
                        if cost < best_cost {
                            best_cost = cost;
                            best_i1 = i1;
                            best_i2 = i2;
                        }
                    }
                }
                ensure!(
                    best_i1 != usize::MAX && best_cost.is_finite() && best_cost <= pin_verify_thresh(req.w),
                    "missing lower witness at z={x} for ({}->{}, upward={upward}, a={a}, b={b}, w={}): best={best_cost}",
                    req.x,
                    req.y,
                    req.w
                );
                worker.pin_dn[dn_lo + best_i1] = true;
                worker.pin_up[up_lo + best_i2] = true;
            }
        }

        // 2.2 Fast path when `du < 2`: no upper triangles exist (`W_perf == W_basic`),
        // keep all entries unpruned, seed `m_perf` if `du == 1`, and STILL emit
        // outgoing `PinReq`s for all non-direct entries and `LoopExcursionWit`s!
        if du < 2 {
            if du == 1 {
                let off_u = worker.layout.off[j + 1] as usize;
                let u_rank = worker.layout.ranks[j + 1];
                let bu = &worker.rank_buf.up_entries;
                let bd = &worker.rank_buf.down_entries;
                let is_v1 = matches!(ctx.out, TopDownOut::V1(_));
                if is_v1 {
                    worker.kept_up_counts.clear();
                    worker.kept_dn_counts.clear();
                    worker.kept_up_plain.clear();
                    worker.kept_dn_plain.clear();
                    worker.kept_up_counts.push(bu.len() as u32);
                    worker.kept_dn_counts.push(bd.len() as u32);
                }

                for &e in bu {
                    m_perf[(off_j + e.a as usize) * p_f + (off_u + e.b as usize)] = e.w;
                    if is_v1 {
                        worker.kept_up_plain.push(Entry { a: e.a, b: e.b, w: e.w });
                    }
                    if e.z != WIT_DIRECT {
                        push_pin_req(
                            e.z,
                            x,
                            u_rank,
                            e.w,
                            e.a | PIN_UP_BIT,
                            e.b,
                            ctx.sn,
                            ctx.tin,
                            tin_s,
                            first,
                            k,
                            j,
                            &mut own_pins,
                            &mut desc_pins,
                        );
                    }
                }
                for &e in bd {
                    m_perf[(off_u + e.a as usize) * p_f + (off_j + e.b as usize)] = e.w;
                    if is_v1 {
                        worker.kept_dn_plain.push(Entry { a: e.a, b: e.b, w: e.w });
                    }
                    if e.z != WIT_DIRECT {
                        push_pin_req(
                            e.z,
                            x,
                            u_rank,
                            e.w,
                            e.a,
                            e.b,
                            ctx.sn,
                            ctx.tin,
                            tin_s,
                            first,
                            k,
                            j,
                            &mut own_pins,
                            &mut desc_pins,
                        );
                    }
                }
                match ctx.out {
                    TopDownOut::V1(out_buckets) => {
                        worker.bucket_writer_v1.as_mut().expect("v1 bucket_writer").write_vertex(
                            x,
                            &worker.kept_up_counts,
                            &worker.kept_dn_counts,
                            &worker.kept_up_plain,
                            &worker.kept_dn_plain,
                            out_buckets,
                        )?;
                    }
                    TopDownOut::V2 {
                        buckets,
                        rank_to_pos,
                        hot_count,
                    } => {
                        let up_c = [bu.len() as u32];
                        let dn_c = [bd.len() as u32];
                        let (x_pos, is_hot, dir_stats) = worker.v2_enc.encode_vertex(
                            x,
                            ctx.junction[x as usize],
                            d_x,
                            ctx.h.parent[x as usize],
                            &[u_rank],
                            &up_c,
                            &dn_c,
                            bu,
                            bd,
                            t_x_star,
                            ctx.loops.loops_at(x),
                            &worker.rank_buf.loop_wits,
                            rank_to_pos,
                            hot_count,
                        )?;
                        worker
                            .bucket_writer_v2
                            .as_mut()
                            .expect("v2 bucket_writer")
                            .write_record(x_pos, is_hot, &worker.v2_enc.rec_buf, dir_stats, buckets)?;
                    }
                }
            } else if let TopDownOut::V2 {
                buckets,
                rank_to_pos,
                hot_count,
            } = ctx.out
            {
                // `du == 0` (root): SWTTCH02 still requires a complete record carrying
                // `node_id`, `deg`, `t_star` (hot), `loops`, and `loop_wits`.
                let (x_pos, is_hot, dir_stats) = worker.v2_enc.encode_vertex(
                    x,
                    ctx.junction[x as usize],
                    d_x,
                    ctx.h.parent[x as usize],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    t_x_star,
                    ctx.loops.loops_at(x),
                    &worker.rank_buf.loop_wits,
                    rank_to_pos,
                    hot_count,
                )?;
                worker
                    .bucket_writer_v2
                    .as_mut()
                    .expect("v2 bucket_writer")
                    .write_record(x_pos, is_hot, &worker.v2_enc.rec_buf, dir_stats, buckets)?;
            }

            // Emit outgoing PinReqs for loop excursions even when `du == 0` or `du == 1`!
            for &lw in &worker.rank_buf.loop_wits {
                if lw.z != WIT_DIRECT {
                    push_pin_req(
                        lw.z,
                        x,
                        x,
                        lw.w,
                        lw.qi | PIN_UP_BIT,
                        lw.pi,
                        ctx.sn,
                        ctx.tin,
                        tin_s,
                        first,
                        k,
                        j,
                        &mut own_pins,
                        &mut desc_pins,
                    );
                }
            }
            continue;
        }

        // 2.3 Dense-sparse tropical matrix-vector solve (`du >= 2`).
        if worker.xu_rows.len() < d_x {
            worker.xu_rows.resize_with(d_x, Vec::new);
        }
        for row in &mut worker.xu_rows[..d_x] {
            row.clear();
        }
        worker.active_k.clear();
        worker.u_in_to_x_by_k.clear();

        for arc_i in 0..du {
            let u_local = j + 1 + arc_i;
            let d_u = usize::from(worker.layout.deg[u_local]);
            if d_x == 0 || d_u == 0 {
                continue;
            }
            let off_u = worker.layout.off[u_local] as usize;
            let u_rel = off_u - r_start;
            let t_u = front_turns.get(u_local);

            let u_lo = worker.rank_buf.up_off[arc_i] as usize;
            let u_hi = worker.rank_buf.up_off[arc_i + 1] as usize;
            let bu = &worker.rank_buf.up_entries[u_lo..u_hi];
            if bu.len() == 1 {
                let e = bu[0];
                debug_assert!(e.w.is_finite());
                m_perf[(off_j + e.a as usize) * p_f + (off_u + e.b as usize)] = e.w;
                let w1 = f64::from(e.w);
                let t_row = &t_u[e.b as usize * d_u..(e.b as usize + 1) * d_u];
                let dst_vec = &mut worker.xu_rows[e.a as usize];
                for (q_u, &tv) in t_row.iter().enumerate() {
                    if tv.is_finite() {
                        dst_vec.push(((u_rel + q_u) as u32, (w1 + tv) as f32));
                    }
                }
            } else if !bu.is_empty() {
                worker.acc_f64.clear();
                worker.acc_f64.resize(d_x * d_u, f64::INFINITY);
                for &e in bu {
                    m_perf[(off_j + e.a as usize) * p_f + (off_u + e.b as usize)] = e.w;
                    let w1 = f64::from(e.w);
                    let t_row = &t_u[e.b as usize * d_u..(e.b as usize + 1) * d_u];
                    let dst_row = &mut worker.acc_f64[e.a as usize * d_u..(e.a as usize + 1) * d_u];
                    for (acc_c, &tv) in dst_row.iter_mut().zip(t_row.iter()) {
                        if tv.is_finite() {
                            let c = w1 + tv;
                            if c < *acc_c {
                                *acc_c = c;
                            }
                        }
                    }
                }
                for a_x in 0..d_x {
                    let src = &worker.acc_f64[a_x * d_u..(a_x + 1) * d_u];
                    let dst_vec = &mut worker.xu_rows[a_x];
                    for (q_u, &v) in src.iter().enumerate() {
                        if v.is_finite() {
                            dst_vec.push(((u_rel + q_u) as u32, v as f32));
                        }
                    }
                }
            }

            let d_lo = worker.rank_buf.down_off[arc_i] as usize;
            let d_hi = worker.rank_buf.down_off[arc_i + 1] as usize;
            let bd = &worker.rank_buf.down_entries[d_lo..d_hi];
            if bd.len() == 1 {
                let e = bd[0];
                debug_assert!(e.w.is_finite());
                m_perf[(off_u + e.a as usize) * p_f + (off_j + e.b as usize)] = e.w;
                let w2 = f64::from(e.w);
                let q_u = e.a as usize;
                let b_x = e.b as usize;
                for p_u in 0..d_u {
                    let tv = t_u[p_u * d_u + q_u];
                    if tv.is_finite() {
                        worker.active_k.push((u_rel + p_u) as u32);
                        let val = (tv + w2) as f32;
                        for b in 0..d_x {
                            worker.u_in_to_x_by_k.push(if b == b_x { val } else { f32::INFINITY });
                        }
                    }
                }
            } else if !bd.is_empty() {
                worker.acc_f64.clear();
                worker.acc_f64.resize(d_u * d_x, f64::INFINITY);
                for &e in bd {
                    m_perf[(off_u + e.a as usize) * p_f + (off_j + e.b as usize)] = e.w;
                    let w2 = f64::from(e.w);
                    let q_u = e.a as usize;
                    let b_x = e.b as usize;
                    for p_u in 0..d_u {
                        let tv = t_u[p_u * d_u + q_u];
                        if tv.is_finite() {
                            let c = tv + w2;
                            let idx = p_u * d_x + b_x;
                            if c < worker.acc_f64[idx] {
                                worker.acc_f64[idx] = c;
                            }
                        }
                    }
                }
                for p_u in 0..d_u {
                    let row = &worker.acc_f64[p_u * d_x..(p_u + 1) * d_x];
                    if row.iter().any(|v| v.is_finite()) {
                        worker.active_k.push((u_rel + p_u) as u32);
                        for &v in row {
                            worker.u_in_to_x_by_k.push(v as f32);
                        }
                    }
                }
            }
        }

        // Flatten per-port sparse `X_to_U_out` pairs.
        worker.xu_off.clear();
        worker.xu_pairs.clear();
        worker.xu_off.push(0);
        for row in &worker.xu_rows[..d_x] {
            worker.xu_pairs.extend_from_slice(row);
            worker.xu_off.push(worker.xu_pairs.len() as u32);
        }

        // Populate transposed dense `u_in_to_x_t` ONLY when density >= 1/8 triggers the
        // branchless 4-way SIMD dot-min path.
        if worker.active_k.len() * 8 >= p_a && !worker.active_k.is_empty() {
            worker.u_in_to_x_t.clear();
            worker.u_in_to_x_t.resize(d_x * p_a, f32::INFINITY);
            for (ki, &k_col) in worker.active_k.iter().enumerate() {
                let k = k_col as usize;
                let src = &worker.u_in_to_x_by_k[ki * d_x..(ki + 1) * d_x];
                for (b_x, &v) in src.iter().enumerate() {
                    worker.u_in_to_x_t[b_x * p_a + k] = v;
                }
            }
        }

        let par_row = ctx.plan.cfg.par_row_threshold;
        td_relax_upward(m_perf, p_f, off_j, d_x, r_start, &worker.xu_off, &worker.xu_pairs, par_row);
        td_relax_downward(
            m_perf,
            p_f,
            off_j,
            d_x,
            r_start,
            &worker.active_k,
            &worker.u_in_to_x_by_k,
            &worker.u_in_to_x_t,
            par_row,
        );

        // 2.4 Filter basic entries against `m_perf` under `(T^*_x, T^*_u)`,
        // retaining every pinned witness unconditionally.
        let is_v2 = matches!(ctx.out, TopDownOut::V2 { .. });
        worker.kept_up_counts.clear();
        worker.kept_dn_counts.clear();
        if is_v2 {
            worker.kept_up_all_wit.clear();
            worker.kept_dn_all_wit.clear();
        } else {
            worker.kept_up_plain.clear();
            worker.kept_dn_plain.clear();
        }
        worker.kept_up_counts.reserve(du);
        worker.kept_dn_counts.reserve(du);

        let mut pruned_e = 0u64;
        let mut pruned_d = 0u64;

        for arc_i in 0..du {
            let u_local = j + 1 + arc_i;
            let u_rank = worker.layout.ranks[u_local];
            let d_u = usize::from(worker.layout.deg[u_local]);
            let off_u = worker.layout.off[u_local] as usize;
            let t_u = front_turns.get(u_local);

            let u_lo = worker.rank_buf.up_off[arc_i] as usize;
            let u_hi = worker.rank_buf.up_off[arc_i + 1] as usize;
            let bu = &worker.rank_buf.up_entries[u_lo..u_hi];

            worker.kept_up_wit.clear();
            if !bu.is_empty() {
                let pin_slice = if has_own_pins { Some(&worker.pin_up[u_lo..u_hi]) } else { None };
                if pin_slice.is_some_and(|ps| ps.iter().all(|&b| b)) {
                    worker.kept_up_wit.extend_from_slice(bu);
                } else {
                    let (de, dd) = filter_basic_against_perfect_block(
                        bu,
                        pin_slice,
                        m_perf,
                        p_f,
                        off_j,
                        off_u,
                        d_x,
                        d_u,
                        t_x_star,
                        t_u,
                        &mut worker.a_pb,
                        &mut worker.m_perf_f64,
                        &mut worker.kept_up_wit,
                    );
                    pruned_e += de;
                    pruned_d += dd;
                }
            }
            worker.kept_up_counts.push(worker.kept_up_wit.len() as u32);
            if is_v2 {
                worker.kept_up_all_wit.extend_from_slice(&worker.kept_up_wit);
            }
            for &e in &worker.kept_up_wit {
                if !is_v2 {
                    worker.kept_up_plain.push(Entry { a: e.a, b: e.b, w: e.w });
                }
                if e.z != WIT_DIRECT {
                    push_pin_req(
                        e.z,
                        x,
                        u_rank,
                        e.w,
                        e.a | PIN_UP_BIT,
                        e.b,
                        ctx.sn,
                        ctx.tin,
                        tin_s,
                        first,
                        k,
                        j,
                        &mut own_pins,
                        &mut desc_pins,
                    );
                }
            }

            let d_lo = worker.rank_buf.down_off[arc_i] as usize;
            let d_hi = worker.rank_buf.down_off[arc_i + 1] as usize;
            let bd = &worker.rank_buf.down_entries[d_lo..d_hi];

            worker.kept_dn_wit.clear();
            if !bd.is_empty() {
                let pin_slice = if has_own_pins { Some(&worker.pin_dn[d_lo..d_hi]) } else { None };
                if pin_slice.is_some_and(|ps| ps.iter().all(|&b| b)) {
                    worker.kept_dn_wit.extend_from_slice(bd);
                } else {
                    let (de, dd) = filter_basic_against_perfect_block(
                        bd,
                        pin_slice,
                        m_perf,
                        p_f,
                        off_u,
                        off_j,
                        d_u,
                        d_x,
                        t_u,
                        t_x_star,
                        &mut worker.a_pb,
                        &mut worker.m_perf_f64,
                        &mut worker.kept_dn_wit,
                    );
                    pruned_e += de;
                    pruned_d += dd;
                }
            }
            worker.kept_dn_counts.push(worker.kept_dn_wit.len() as u32);
            if is_v2 {
                worker.kept_dn_all_wit.extend_from_slice(&worker.kept_dn_wit);
            }
            for &e in &worker.kept_dn_wit {
                if !is_v2 {
                    worker.kept_dn_plain.push(Entry { a: e.a, b: e.b, w: e.w });
                }
                if e.z != WIT_DIRECT {
                    push_pin_req(
                        e.z,
                        x,
                        u_rank,
                        e.w,
                        e.a,
                        e.b,
                        ctx.sn,
                        ctx.tin,
                        tin_s,
                        first,
                        k,
                        j,
                        &mut own_pins,
                        &mut desc_pins,
                    );
                }
            }
        }

        match ctx.out {
            TopDownOut::V1(out_buckets) => {
                let bw = worker.bucket_writer_v1.as_mut().expect("v1 bucket_writer");
                bw.add_pruned(pruned_e, pruned_d);
                bw.write_vertex(
                    x,
                    &worker.kept_up_counts,
                    &worker.kept_dn_counts,
                    &worker.kept_up_plain,
                    &worker.kept_dn_plain,
                    out_buckets,
                )?;
            }
            TopDownOut::V2 {
                buckets,
                rank_to_pos,
                hot_count,
            } => {
                let (x_pos, is_hot, dir_stats) = worker.v2_enc.encode_vertex(
                    x,
                    ctx.junction[x as usize],
                    d_x,
                    ctx.h.parent[x as usize],
                    &worker.layout.ranks[j + 1..f],
                    &worker.kept_up_counts,
                    &worker.kept_dn_counts,
                    &worker.kept_up_all_wit,
                    &worker.kept_dn_all_wit,
                    t_x_star,
                    ctx.loops.loops_at(x),
                    &worker.rank_buf.loop_wits,
                    rank_to_pos,
                    hot_count,
                )?;
                let bw = worker.bucket_writer_v2.as_mut().expect("v2 bucket_writer");
                bw.add_pruned(pruned_e, pruned_d);
                bw.write_record(x_pos, is_hot, &worker.v2_enc.rec_buf, dir_stats, buckets)?;
            }
        }

        // 2.5 Emit outgoing PinReqs for `x`'s `LoopExcursionWit`s.
        for &lw in &worker.rank_buf.loop_wits {
            if lw.z != WIT_DIRECT {
                push_pin_req(
                    lw.z,
                    x,
                    x,
                    lw.w,
                    lw.qi | PIN_UP_BIT,
                    lw.pi,
                    ctx.sn,
                    ctx.tin,
                    tin_s,
                    first,
                    k,
                    j,
                    &mut own_pins,
                    &mut desc_pins,
                );
            }
        }
    }

    // Step 3: Partition `desc_pins` to children via `tin`, extract `child_perf`
    // and `child_turns`, and DROP `m_perf` and `front_turns` before returning!
    let children = ctx.sn.children(sn_id);
    let r = children.len();
    if r == 0 {
        debug_assert!(desc_pins.is_empty(), "leaf supernode {sn_id} emitted descendant pins");
        return Ok(Some(Vec::new()));
    }

    let mut per_child_pins: Vec<Vec<PinReq>> = if desc_pins.is_empty() {
        (0..r).map(|_| Vec::new()).collect()
    } else if r == 1 {
        vec![desc_pins]
    } else if r == 2 {
        let split_tin = ctx.tin[children[1] as usize];
        let mut b0 = Vec::new();
        let mut b1 = Vec::new();
        for req in desc_pins {
            if req.z_tin < split_tin {
                b0.push(req);
            } else {
                b1.push(req);
            }
        }
        vec![b0, b1]
    } else {
        let mut buckets: Vec<Vec<PinReq>> = (0..r).map(|_| Vec::new()).collect();
        for req in desc_pins {
            let ci = children.partition_point(|&c| ctx.tin[c as usize] <= req.z_tin);
            debug_assert!(ci > 0 && ci <= r, "PinReq z={} z_tin={} fell outside children of sn={sn_id}", req.z, req.z_tin);
            buckets[ci - 1].push(req);
        }
        buckets
    };

    let mut out = Vec::with_capacity(r);
    for (ci, &c) in children.iter().enumerate() {
        let u_c = ctx.sn.separator(ctx.h, c);
        let v_map = map_child_vertices(first, end, sep, f, u_c);
        let c_perf = extract_child_perf(m_perf, &worker.layout, &v_map);
        let c_turns = front_turns.extract_child(&v_map, f);
        let c_pins = std::mem::take(&mut per_child_pins[ci]);
        out.push(TdChildInput {
            perf: c_perf,
            turns: c_turns,
            pins: c_pins,
        });
    }

    drop(front_turns);
    drop(big_m_perf);
    Ok(Some(out))
}

#[inline(always)]
fn pos_in_up_of_rank(z: u32, end: u32, sep: &[u32], target: u32) -> usize {
    debug_assert!(target > z);
    if target < end {
        (target - z - 1) as usize
    } else {
        let inside_after = (end - z - 1) as usize;
        let sep_pos = if sep.len() <= 16 {
            sep.iter().position(|&v| v == target).expect("PinReq target missing from separator")
        } else {
            sep.binary_search(&target).expect("PinReq target missing from separator")
        };
        inside_after + sep_pos
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn push_pin_req(
    z: u32,
    x: u32,
    y: u32,
    w: f32,
    a_dir: u16,
    b: u16,
    sn: &SupernodeTree,
    tin: &[u32],
    tin_s: u32,
    first: u32,
    k: usize,
    cur_j: usize,
    own_pins: &mut Vec<Vec<PinReq>>,
    desc_pins: &mut Vec<PinReq>,
) {
    debug_assert!(z < x, "witness rank {z} must be strictly below {x}");
    let z_tin = tin[sn.supernode_of(z) as usize];
    let req = PinReq { z, z_tin, x, y, w, a_dir, b };
    if z_tin == tin_s {
        if own_pins.is_empty() {
            own_pins.resize_with(k, Vec::new);
        }
        let target_j = (z - first) as usize;
        debug_assert!(target_j < cur_j, "intra-supernode pin must target strictly lower rank");
        own_pins[target_j].push(req);
    } else {
        desc_pins.push(req);
    }
}

/// Filters `basic` entries directly against block `m_perf[row_off..row_off+d_u, col_off..col_off+d_v]`
/// under `(t_u, t_v)` with tolerance `PERFECT_EPS_REL`, unconditionally retaining any
/// entry marked in `pins`. Uses stack scratch when `d_u * d_v <= 16`.
#[allow(clippy::too_many_arguments)]
fn filter_basic_against_perfect_block(
    basic: &[WitEntry],
    pins: Option<&[bool]>,
    m_perf_full: &[f32],
    p_f: usize,
    row_off: usize,
    col_off: usize,
    d_u: usize,
    d_v: usize,
    t_u: &[f64],
    t_v: &[f64],
    a_pb_heap: &mut Vec<f64>,
    m_perf_heap: &mut Vec<f64>,
    out: &mut Vec<WitEntry>,
) -> (u64, u64) {
    if basic.is_empty() {
        return (0, 0);
    }
    if d_u == 0 || d_v == 0 {
        debug_assert!(basic.is_empty(), "non-empty basic entries with zero-degree endpoint");
        return (0, 0);
    }
    let cells = d_u * d_v;
    // Zero-init stack arrays and overwrite on the first pass (`a = 0` / `b = 0`)
    // so Darwin/ARM64 avoids two unconditional 128-byte `_memset_pattern16` calls per arc.
    let mut a_pb_stack = [0.0f64; 16];
    let mut m_perf_stack = [0.0f64; 16];
    let (a_pb, m_perf): (&mut [f64], &mut [f64]) = if cells <= 16 {
        (&mut a_pb_stack[..cells], &mut m_perf_stack[..cells])
    } else {
        a_pb_heap.clear();
        a_pb_heap.resize(cells, 0.0);
        m_perf_heap.clear();
        m_perf_heap.resize(cells, 0.0);
        (a_pb_heap.as_mut_slice(), m_perf_heap.as_mut_slice())
    };

    let row0 = &m_perf_full[row_off * p_f + col_off..row_off * p_f + col_off + d_v];
    for p in 0..d_u {
        let tu = t_u[p * d_u];
        let dst = &mut a_pb[p * d_v..(p + 1) * d_v];
        for (dc, &wf) in dst.iter_mut().zip(row0.iter()) {
            *dc = tu + f64::from(wf);
        }
    }
    for a in 1..d_u {
        let p_row = &m_perf_full[(row_off + a) * p_f + col_off..(row_off + a) * p_f + col_off + d_v];
        for p in 0..d_u {
            let tu = t_u[p * d_u + a];
            if !tu.is_finite() {
                continue;
            }
            let dst = &mut a_pb[p * d_v..(p + 1) * d_v];
            for (dc, &wf) in dst.iter_mut().zip(p_row.iter()) {
                let c = tu + f64::from(wf);
                if c < *dc {
                    *dc = c;
                }
            }
        }
    }
    let tv0 = &t_v[..d_v];
    for p in 0..d_u {
        let a_row = &a_pb[p * d_v..(p + 1) * d_v];
        let mp_row = &mut m_perf[p * d_v..(p + 1) * d_v];
        let apb0 = a_row[0];
        for (mp, &tv) in mp_row.iter_mut().zip(tv0.iter()) {
            *mp = apb0 + tv;
        }
        for (b, &apb) in a_row.iter().enumerate().skip(1) {
            if !apb.is_finite() {
                continue;
            }
            let tv_row = &t_v[b * d_v..(b + 1) * d_v];
            for (mp, &tv) in mp_row.iter_mut().zip(tv_row.iter()) {
                let c = apb + tv;
                if c < *mp {
                    *mp = c;
                }
            }
        }
    }

    let before = out.len();
    for (idx, &e) in basic.iter().enumerate() {
        if pins.is_some_and(|p| p[idx]) {
            out.push(e);
            continue;
        }
        let a = e.a as usize;
        let b = e.b as usize;
        let w = f64::from(e.w);
        let tv_row = &t_v[b * d_v..(b + 1) * d_v];
        let mut keep = false;
        'outer: for p in 0..d_u {
            let tu = t_u[p * d_u + a];
            if !tu.is_finite() {
                continue;
            }
            let base = tu + w;
            let mp_row = &m_perf[p * d_v..(p + 1) * d_v];
            for (q, &tv) in tv_row.iter().enumerate() {
                if !tv.is_finite() {
                    continue;
                }
                let mp = mp_row[q];
                let eps = PERFECT_EPS_REL * mp.max(1.0);
                if base + tv <= mp + eps {
                    keep = true;
                    break 'outer;
                }
            }
        }
        if keep {
            out.push(e);
        }
    }
    let kept = out.len() - before;
    let dropped_entries = (basic.len() - kept) as u64;
    let dropped_dir = u64::from(kept == 0);
    (dropped_entries, dropped_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_u32(state: &mut u64) -> u32 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (*state >> 32) as u32
    }

    fn gen_f64_turn(state: &mut u64) -> f64 {
        match next_u32(state) % 4 {
            0 => f64::INFINITY,
            1 => 0.0,
            _ => f64::from((next_u32(state) % 40) as f32 * 0.5),
        }
    }

    fn gen_f32_weight(state: &mut u64) -> f32 {
        match next_u32(state) % 4 {
            0 => f32::INFINITY,
            1 => 0.0,
            _ => (next_u32(state) % 60) as f32 * 0.25,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_filter_basic(
        basic: &[WitEntry],
        pins: Option<&[bool]>,
        m_perf_full: &[f32],
        p_f: usize,
        row_off: usize,
        col_off: usize,
        d_u: usize,
        d_v: usize,
        t_u: &[f64],
        t_v: &[f64],
    ) -> (Vec<WitEntry>, u64, u64) {
        let mut a_pb = vec![f64::INFINITY; d_u * d_v];
        let mut m_perf = vec![f64::INFINITY; d_u * d_v];
        for a in 0..d_u {
            for b in 0..d_v {
                let wf = m_perf_full[(row_off + a) * p_f + col_off + b];
                if !wf.is_finite() {
                    continue;
                }
                let w = f64::from(wf);
                for p in 0..d_u {
                    let tu = t_u[p * d_u + a];
                    if tu.is_finite() {
                        let c = tu + w;
                        if c < a_pb[p * d_v + b] {
                            a_pb[p * d_v + b] = c;
                        }
                    }
                }
            }
        }
        for p in 0..d_u {
            for b in 0..d_v {
                let apb = a_pb[p * d_v + b];
                if !apb.is_finite() {
                    continue;
                }
                for q in 0..d_v {
                    let tv = t_v[b * d_v + q];
                    if tv.is_finite() {
                        let c = apb + tv;
                        if c < m_perf[p * d_v + q] {
                            m_perf[p * d_v + q] = c;
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (idx, &e) in basic.iter().enumerate() {
            if pins.is_some_and(|p| p[idx]) {
                out.push(e);
                continue;
            }
            let a = e.a as usize;
            let b = e.b as usize;
            let w = f64::from(e.w);
            let mut keep = false;
            'outer: for p in 0..d_u {
                let tu = t_u[p * d_u + a];
                if !tu.is_finite() {
                    continue;
                }
                for q in 0..d_v {
                    let tv = t_v[b * d_v + q];
                    if !tv.is_finite() {
                        continue;
                    }
                    let mp = m_perf[p * d_v + q];
                    let eps = PERFECT_EPS_REL * mp.max(1.0);
                    if tu + w + tv <= mp + eps {
                        keep = true;
                        break 'outer;
                    }
                }
            }
            if keep {
                out.push(e);
            }
        }
        let de = (basic.len() - out.len()) as u64;
        let dd = u64::from(out.is_empty());
        (out, de, dd)
    }

    #[test]
    fn filter_basic_against_perfect_block_matches_reference_stack_and_heap() {
        let mut rng = 0xF117_E120_u64;
        let mut a_pb_heap = Vec::new();
        let mut m_perf_heap = Vec::new();
        let mut got = Vec::new();

        for d_u in 1..=6 {
            for d_v in 1..=6 {
                let p_f = d_u + d_v + 3;
                let row_off = 1;
                let col_off = 2;
                for case in 0..10 {
                    let t_u: Vec<f64> = if case == 0 {
                        vec![f64::INFINITY; d_u * d_u]
                    } else {
                        (0..d_u * d_u).map(|_| gen_f64_turn(&mut rng)).collect()
                    };
                    let t_v: Vec<f64> = if case == 1 {
                        vec![f64::INFINITY; d_v * d_v]
                    } else {
                        (0..d_v * d_v).map(|_| gen_f64_turn(&mut rng)).collect()
                    };
                    let m_perf_full: Vec<f32> = if case == 2 {
                        vec![f32::INFINITY; p_f * p_f]
                    } else {
                        (0..p_f * p_f).map(|_| gen_f32_weight(&mut rng)).collect()
                    };
                    let mut basic = Vec::new();
                    for a in 0..d_u {
                        for b in 0..d_v {
                            let w = m_perf_full[(row_off + a) * p_f + col_off + b];
                            if w.is_finite() {
                                basic.push(WitEntry {
                                    a: a as u16,
                                    b: b as u16,
                                    w: w + (next_u32(&mut rng) % 3) as f32 * 0.5,
                                    z: (a * d_v + b) as u32,
                                });
                            }
                        }
                    }
                    if basic.is_empty() {
                        basic.push(WitEntry { a: 0, b: 0, w: 3.0, z: 7 });
                    }
                    let pin_flags: Vec<bool> = (0..basic.len()).map(|_| next_u32(&mut rng).is_multiple_of(5)).collect();
                    let pins = (case % 2 == 0).then_some(pin_flags.as_slice());

                    let (exp, exp_de, exp_dd) = ref_filter_basic(&basic, pins, &m_perf_full, p_f, row_off, col_off, d_u, d_v, &t_u, &t_v);
                    got.clear();
                    let (got_de, got_dd) = filter_basic_against_perfect_block(
                        &basic,
                        pins,
                        &m_perf_full,
                        p_f,
                        row_off,
                        col_off,
                        d_u,
                        d_v,
                        &t_u,
                        &t_v,
                        &mut a_pb_heap,
                        &mut m_perf_heap,
                        &mut got,
                    );
                    assert_eq!((got_de, got_dd), (exp_de, exp_dd), "d_u={d_u} d_v={d_v} case={case}");
                    assert_eq!(got.len(), exp.len(), "d_u={d_u} d_v={d_v} case={case}");
                    for (g, e) in got.iter().zip(exp.iter()) {
                        assert_eq!((g.a, g.b, g.w.to_bits(), g.z), (e.a, e.b, e.w.to_bits(), e.z));
                    }
                }
            }
        }

        // Edge cases: empty `basic`, `d_u == 0`, `d_v == 0`
        for (d_u, d_v) in [(0, 0), (0, 3), (3, 0), (3, 3)] {
            got.clear();
            let res = filter_basic_against_perfect_block(&[], None, &[], 0, 0, 0, d_u, d_v, &[], &[], &mut a_pb_heap, &mut m_perf_heap, &mut got);
            assert_eq!(res, (0, 0));
            assert!(got.is_empty());
        }
    }
}
