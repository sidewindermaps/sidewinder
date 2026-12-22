//! Phase 1 of streaming multifrontal Turn-Table CCH customization:
//! post-order supernodal elimination over dense port-expanded frontal matrices,
//! integrated diagonal lower-loop closure `T^*_p`, `LoopExcursionWit` extraction,
//! in-place local dominance pruning, adaptive dense-SIMD / sparse-row Schur
//! complement updates, and sharded upward spilling.

use super::super::super::Hierarchy;
use super::super::super::supernode::SupernodeTree;
use super::super::v2::V2EncodeScratch;
use super::super::{Entry, LoopEntry};
use super::front::{
    ChunkPlan, ContribBlock, FrontLayout, FrontTurnsBu, MAX_PAR_DEPTH, SchurScratch, StopLatch, TurnCache, WIT_DIRECT, WIT_NONE, bu_schur_update,
    build_child_port_map, extract_contrib_block, plan_parallel_split, scatter_contrib_block,
};
use super::spill::{
    BucketWriter, BucketWriterV2, ChunkBuilder, LocalLoops, LoopExcursionWit, LoopStore, OutputBuckets, OutputBucketsV2, SpillDiskTracker, SpillEntry,
    UpwardShardRead, UpwardShardWriter, UpwardSpillReader, WitEntry,
};
use super::{PruneScratch, pin_thresh, prune_local};
use crate::cost::Metric;
use crate::graph::Graph;
use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

/// Threshold below which a supernode reuses the worker's small frontal buffer
/// (`<= 128 × 128 × 8 B = 128 KiB`) instead of allocating a fresh `Vec`.
const SMALL_FRONT_PORTS: usize = 128;

/// Direct output sink when `perfect_prune == false` (no Phase 2).
#[derive(Clone, Copy)]
pub(crate) enum BottomUpDirectOut<'a> {
    /// Phase 1 spills upward shards for Phase 2 (`perfect_prune == true`).
    None,
    /// Write V1 plain entries directly into rank-range buckets.
    V1(&'a OutputBuckets),
    /// Encode complete `SWTTCH02` records directly into `pos`-range buckets.
    V2 {
        buckets: &'a OutputBucketsV2,
        rank_to_pos: &'a [u32],
        hot_count: usize,
    },
}

/// Result of Phase 1 bottom-up customization.
pub(crate) struct BottomUpOut {
    pub(crate) loops: LoopStore,
    /// `Some` when `perfect_prune == true`, `None` when Phase 1 wrote directly
    /// into Phase 3's output buckets.
    pub(crate) upward_spill: Option<UpwardSpillReader>,
}

/// Lock-amortized pool of reusable worker states (at most `T` workers created
/// across any number of parallel forks).
struct WorkerPool<W> {
    free: Mutex<Vec<W>>,
    next_id: AtomicU16,
}

impl<W> WorkerPool<W> {
    fn new() -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            next_id: AtomicU16::new(0),
        }
    }

    fn checkout(&self, make: impl FnOnce(u16) -> Result<W>) -> Result<WorkerGuard<'_, W>> {
        let existing = { self.free.lock().unwrap_or_else(|e| e.into_inner()).pop() };
        let worker = match existing {
            Some(w) => w,
            None => {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                make(id)?
            }
        };
        Ok(WorkerGuard {
            pool: self,
            worker: Some(worker),
        })
    }

    fn into_inner(self) -> Vec<W> {
        self.free.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

struct WorkerGuard<'a, W> {
    pool: &'a WorkerPool<W>,
    worker: Option<W>,
}

impl<W> std::ops::Deref for WorkerGuard<'_, W> {
    type Target = W;
    fn deref(&self) -> &W {
        self.worker.as_ref().unwrap()
    }
}

impl<W> std::ops::DerefMut for WorkerGuard<'_, W> {
    fn deref_mut(&mut self) -> &mut W {
        self.worker.as_mut().unwrap()
    }
}

impl<W> Drop for WorkerGuard<'_, W> {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            self.pool.free.lock().unwrap_or_else(|e| e.into_inner()).push(w);
        }
    }
}

struct BuWorker {
    shard_id: u16,
    shard: Option<UpwardShardWriter>,
    bucket_writer_v1: Option<BucketWriter>,
    bucket_writer_v2: Option<BucketWriterV2>,
    v2_enc: V2EncodeScratch,
    cur_loops: Vec<LoopEntry>,
    spill_entries: Vec<SpillEntry>,
    local_loops: LocalLoops,
    turn_cache: TurnCache,
    layout: FrontLayout,
    front_turns: FrontTurnsBu,
    schur_sc: SchurScratch,
    prune_sc: PruneScratch,
    small_val: Vec<f32>,
    small_wit: Vec<u32>,
    t_p_raw: Vec<f64>,
    t_p_star: Vec<f64>,
    l_p: Vec<f64>,
    step_mat: Vec<f64>,
    loop_dist: Vec<(f64, u32)>,
    loop_prev: Vec<usize>,
    loop_visited: Vec<bool>,
    loop_wits: Vec<LoopExcursionWit>,
    loop_wit_seen: Vec<bool>,
    up_mat: Vec<f64>,
    dn_mat: Vec<f64>,
    kept_up: Vec<Entry>,
    kept_dn: Vec<Entry>,
    up_counts: Vec<u32>,
    dn_counts: Vec<u32>,
    rank_up_wit: Vec<WitEntry>,
    rank_dn_wit: Vec<WitEntry>,
    rank_up_plain: Vec<Entry>,
    rank_dn_plain: Vec<Entry>,
    map_p: Vec<u32>,
    header_scratch: Vec<u8>,
    chunk_pool: Vec<ChunkBuilder>,
    poll_ticks: u32,
}

impl BuWorker {
    fn create(shard_id: u16, perfect_prune: bool, direct_out: BottomUpDirectOut<'_>, spill_dir: Option<&Path>, tracker: Arc<SpillDiskTracker>) -> Result<Self> {
        let shard = if perfect_prune {
            Some(UpwardShardWriter::create(shard_id, spill_dir, tracker)?)
        } else {
            None
        };
        let (bucket_writer_v1, bucket_writer_v2) = match direct_out {
            BottomUpDirectOut::None => (None, None),
            BottomUpDirectOut::V1(b) => (Some(BucketWriter::new(b.num_buckets())), None),
            BottomUpDirectOut::V2 { buckets, .. } => (None, Some(BucketWriterV2::new(buckets.num_buckets()))),
        };
        Ok(Self {
            shard_id,
            shard,
            bucket_writer_v1,
            bucket_writer_v2,
            v2_enc: V2EncodeScratch::default(),
            cur_loops: Vec::new(),
            spill_entries: Vec::new(),
            local_loops: LocalLoops::default(),
            turn_cache: TurnCache::default(),
            layout: FrontLayout::default(),
            front_turns: FrontTurnsBu::default(),
            schur_sc: SchurScratch::default(),
            prune_sc: PruneScratch::default(),
            small_val: Vec::new(),
            small_wit: Vec::new(),
            t_p_raw: Vec::new(),
            t_p_star: Vec::new(),
            l_p: Vec::new(),
            step_mat: Vec::new(),
            loop_dist: Vec::new(),
            loop_prev: Vec::new(),
            loop_visited: Vec::new(),
            loop_wits: Vec::new(),
            loop_wit_seen: Vec::new(),
            up_mat: Vec::new(),
            dn_mat: Vec::new(),
            kept_up: Vec::new(),
            kept_dn: Vec::new(),
            up_counts: Vec::new(),
            dn_counts: Vec::new(),
            rank_up_wit: Vec::new(),
            rank_dn_wit: Vec::new(),
            rank_up_plain: Vec::new(),
            rank_dn_plain: Vec::new(),
            map_p: Vec::new(),
            header_scratch: Vec::new(),
            chunk_pool: Vec::new(),
            poll_ticks: 0,
        })
    }

    #[inline]
    fn pop_chunk_builder(&mut self) -> ChunkBuilder {
        let mut cb = self.chunk_pool.pop().unwrap_or_default();
        cb.clear();
        cb
    }

    #[inline]
    fn recycle_chunk_builder(&mut self, mut cb: ChunkBuilder) {
        cb.clear();
        if self.chunk_pool.len() < 16 {
            self.chunk_pool.push(cb);
        }
    }
}

struct BuCtx<'a, 'g> {
    g: &'g Graph,
    m: &'a Metric<'g>,
    dir_weights: &'a [f32],
    h: &'a Hierarchy,
    junction: &'a [u32],
    sn: &'a SupernodeTree,
    plan: &'a ChunkPlan,
    perfect_prune: bool,
    direct_out: BottomUpDirectOut<'a>,
    spill_dir: Option<&'a Path>,
    tracker: Arc<SpillDiskTracker>,
    latch: &'a StopLatch<'a>,
    workers: WorkerPool<BuWorker>,
}

impl<'a, 'g> BuCtx<'a, 'g> {
    fn checkout_worker(&self) -> Result<WorkerGuard<'_, BuWorker>> {
        self.workers
            .checkout(|id| BuWorker::create(id, self.perfect_prune, self.direct_out, self.spill_dir, Arc::clone(&self.tracker)))
    }
}

/// Runs Phase 1 multifrontal bottom-up elimination across all supernode roots.
/// Returns `Ok(None)` if cancelled via `latch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bottom_up(
    g: &Graph,
    m: &Metric<'_>,
    dir_weights: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    sn: &SupernodeTree,
    plan: &ChunkPlan,
    perfect_prune: bool,
    direct_out: BottomUpDirectOut<'_>,
    spill_dir: Option<&Path>,
    tracker: Arc<SpillDiskTracker>,
    latch: &StopLatch<'_>,
) -> Result<Option<BottomUpOut>> {
    let n = h.n_states();
    let ctx = BuCtx {
        g,
        m,
        dir_weights,
        h,
        junction,
        sn,
        plan,
        perfect_prune,
        direct_out,
        spill_dir,
        tracker,
        latch,
        workers: WorkerPool::new(),
    };

    let roots = sn.roots();
    if eval_bu_roots(&ctx, roots, plan.cfg.max_frontal_budget, 0)?.is_none() {
        return Ok(None);
    }

    let mut workers = ctx.workers.into_inner();
    workers.sort_unstable_by_key(|w| w.shard_id);

    let mut local_loops = Vec::with_capacity(workers.len());
    let mut shards: Vec<UpwardShardRead> = Vec::with_capacity(workers.len());
    let mut spill_index: Vec<SpillEntry> = Vec::new();

    for (idx, mut w) in workers.into_iter().enumerate() {
        debug_assert_eq!(w.shard_id as usize, idx);
        local_loops.push(w.local_loops);
        if let Some(mut bw) = w.bucket_writer_v1 {
            let BottomUpDirectOut::V1(out_buckets) = direct_out else {
                unreachable!("v1 bucket_writer requires BottomUpDirectOut::V1");
            };
            bw.flush_all(out_buckets)?;
        }
        if let Some(mut bw) = w.bucket_writer_v2 {
            let BottomUpDirectOut::V2 { buckets, .. } = direct_out else {
                unreachable!("v2 bucket_writer requires BottomUpDirectOut::V2");
            };
            bw.flush_all(buckets)?;
        }
        if let Some(shard) = w.shard.take() {
            shards.push(shard.finish()?);
            spill_index.extend(w.spill_entries);
        }
    }

    let loops = if matches!(direct_out, BottomUpDirectOut::V2 { .. }) {
        LoopStore::merge(0, Vec::new())
    } else {
        LoopStore::merge(n, local_loops)
    };
    let upward_spill = perfect_prune.then(|| UpwardSpillReader::new(shards, spill_index));
    Ok(Some(BottomUpOut { loops, upward_spill }))
}

/// Evaluates a slice of root supernodes (which return empty CBs) with bounded
/// recursive concurrency.
fn eval_bu_roots(ctx: &BuCtx<'_, '_>, roots: &[u32], budget: usize, par_depth: u32) -> Result<Option<()>> {
    if ctx.latch.poll() {
        return Ok(None);
    }
    if roots.is_empty() {
        return Ok(Some(()));
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(roots, ctx.sn, ctx.plan, budget, true)
    {
        let (l, r) = rayon::join(
            || eval_bu_roots(ctx, &roots[..split.mid], split.left_budget, par_depth + 1),
            || eval_bu_roots(ctx, &roots[split.mid..], split.right_budget, par_depth + 1),
        );
        return match (l?, r?) {
            (Some(()), Some(())) => Ok(Some(())),
            _ => Ok(None),
        };
    }

    for &r in roots {
        if eval_bu_subtree(ctx, r, budget, par_depth + 1)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(()))
}

/// Evaluates a slice of child supernodes in deterministic canonical order,
/// optionally splitting into two parallel halves when within `budget`.
fn eval_bu_children(ctx: &BuCtx<'_, '_>, children: &[u32], budget: usize, par_depth: u32) -> Result<Option<Vec<ContribBlock>>> {
    if ctx.latch.poll() {
        return Ok(None);
    }
    if children.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(children, ctx.sn, ctx.plan, budget, true)
    {
        let (l, r) = rayon::join(
            || eval_bu_children(ctx, &children[..split.mid], split.left_budget, par_depth + 1),
            || eval_bu_children(ctx, &children[split.mid..], split.right_budget, par_depth + 1),
        );
        let (Some(mut left_cbs), Some(right_cbs)) = (l?, r?) else {
            return Ok(None);
        };
        left_cbs.extend(right_cbs);
        return Ok(Some(left_cbs));
    }

    let mut out = Vec::with_capacity(children.len());
    let mut held_bytes = 0usize;
    for &c in children {
        let child_budget = budget.saturating_sub(held_bytes);
        let Some(cb) = eval_bu_subtree(ctx, c, child_budget, par_depth + 1)? else {
            return Ok(None);
        };
        held_bytes = held_bytes.saturating_add(cb.val.len() * 4 + cb.wit.len() * 4);
        out.push(cb);
    }
    Ok(Some(out))
}

/// Evaluates one supernode subtree bottom-up, iteratively unrolling spines with
/// a single heavy child (including arbitrary pendant light siblings) and
/// switching to the explicit heap-stack evaluator for small subtrees or when
/// `par_depth >= MAX_PAR_DEPTH`.
fn eval_bu_subtree(ctx: &BuCtx<'_, '_>, sn_id: u32, budget: usize, par_depth: u32) -> Result<Option<ContribBlock>> {
    if ctx.latch.is_stopped() {
        return Ok(None);
    }
    if !ctx.plan.is_big(sn_id) || par_depth >= MAX_PAR_DEPTH {
        let mut worker = ctx.checkout_worker()?;
        return eval_bu_iterative(ctx, &mut worker, sn_id);
    }

    // Unroll single-heavy-child spines (with any number of light pendant
    // siblings whose combined work stays below `par_min_tris`) iteratively on
    // the heap so arbitrary comb/pendant trees consume O(1) OS stack.
    let mut spine: Vec<u32> = Vec::new();
    let mut cur = sn_id;
    while ctx.plan.is_big(cur) {
        let ch = ctx.sn.children(cur);
        let n_big = ch.partition_point(|&c| ctx.plan.is_big(c));
        if n_big == 1 {
            let light_tris: u64 = ch[1..].iter().map(|&c| ctx.sn.subtree_tris(c)).sum();
            if ch.len() == 1 || light_tris < ctx.plan.cfg.par_min_tris {
                spine.push(cur);
                cur = ch[0];
                continue;
            }
        }
        break;
    }

    let children = ctx.sn.children(cur);
    let Some(mut child_cbs) = eval_bu_children(ctx, children, budget, par_depth)? else {
        return Ok(None);
    };
    let mut worker = ctx.checkout_worker()?;
    let Some(mut cur_cb) = eliminate_solo_big(ctx, &mut worker, cur, &mut child_cbs)? else {
        return Ok(None);
    };
    drop(child_cbs);

    // Unwind the spine bottom-up using the SAME checked-out worker, evaluating
    // any pendant light siblings iteratively in exact canonical child order.
    while let Some(anc) = spine.pop() {
        if ctx.latch.poll() {
            return Ok(None);
        }
        let ch = ctx.sn.children(anc);
        if ch.len() == 1 {
            let mut one = [cur_cb];
            let Some(next_cb) = eliminate_solo_big(ctx, &mut worker, anc, &mut one)? else {
                return Ok(None);
            };
            cur_cb = next_cb;
        } else {
            let mut all_cbs = Vec::with_capacity(ch.len());
            all_cbs.push(cur_cb);
            for &light_c in &ch[1..] {
                let Some(lcb) = eval_bu_iterative(ctx, &mut worker, light_c)? else {
                    return Ok(None);
                };
                all_cbs.push(lcb);
            }
            let Some(next_cb) = eliminate_solo_big(ctx, &mut worker, anc, &mut all_cbs)? else {
                return Ok(None);
            };
            cur_cb = next_cb;
        }
    }

    Ok(Some(cur_cb))
}

/// Eliminates a solo big supernode (`is_chunk_root == true`, `n_records == 1`)
/// and flushes its solo upward spill record immediately.
fn eliminate_solo_big(ctx: &BuCtx<'_, '_>, worker: &mut BuWorker, sn_id: u32, child_cbs: &mut [ContribBlock]) -> Result<Option<ContribBlock>> {
    debug_assert!(ctx.plan.is_chunk_root(sn_id));
    if ctx.perfect_prune {
        let mut chunk_builder = worker.pop_chunk_builder();
        let Some(cb) = eliminate_supernode(ctx, worker, sn_id, child_cbs, Some(&mut chunk_builder))? else {
            worker.recycle_chunk_builder(chunk_builder);
            return Ok(None);
        };
        chunk_builder.flush_to_shard(
            sn_id,
            worker.shard.as_mut().expect("shard required for perfect_prune"),
            &mut worker.spill_entries,
            &mut worker.header_scratch,
        )?;
        worker.recycle_chunk_builder(chunk_builder);
        Ok(Some(cb))
    } else {
        eliminate_supernode(ctx, worker, sn_id, child_cbs, None)
    }
}

struct BuFrame {
    sn: u32,
    next_child: usize,
    cb_mark: usize,
    started_chunk: bool,
}

/// Explicit heap-stack iterative post-order evaluator (`O(1)` OS call stack),
/// handling arbitrary tree depths and chunk boundaries (`<= 512` supernodes).
fn eval_bu_iterative(ctx: &BuCtx<'_, '_>, worker: &mut BuWorker, root_sn: u32) -> Result<Option<ContribBlock>> {
    debug_assert!(ctx.plan.is_chunk_root(root_sn));
    let mut frames: Vec<BuFrame> = Vec::with_capacity(64);
    let mut cb_stack: Vec<ContribBlock> = Vec::with_capacity(64);
    let mut chunk_stack: Vec<ChunkBuilder> = Vec::with_capacity(8);

    if ctx.perfect_prune {
        chunk_stack.push(worker.pop_chunk_builder());
    }
    frames.push(BuFrame {
        sn: root_sn,
        next_child: 0,
        cb_mark: 0,
        started_chunk: true,
    });

    while let Some(top) = frames.last_mut() {
        worker.poll_ticks = worker.poll_ticks.wrapping_add(1);
        if (worker.poll_ticks & 255) == 0 && ctx.latch.poll() {
            for cb in chunk_stack {
                worker.recycle_chunk_builder(cb);
            }
            return Ok(None);
        }

        let children = ctx.sn.children(top.sn);
        if top.next_child < children.len() {
            let c = children[top.next_child];
            top.next_child += 1;
            let c_starts = ctx.plan.is_chunk_root(c);
            if c_starts && ctx.perfect_prune {
                chunk_stack.push(worker.pop_chunk_builder());
            }
            frames.push(BuFrame {
                sn: c,
                next_child: 0,
                cb_mark: cb_stack.len(),
                started_chunk: c_starts,
            });
        } else {
            let frame = frames.pop().unwrap();
            let Some(cb) = eliminate_supernode(ctx, worker, frame.sn, &mut cb_stack[frame.cb_mark..], chunk_stack.last_mut())? else {
                for builder in chunk_stack {
                    worker.recycle_chunk_builder(builder);
                }
                return Ok(None);
            };
            cb_stack.truncate(frame.cb_mark);

            if frame.started_chunk && ctx.perfect_prune {
                let mut builder = chunk_stack.pop().unwrap();
                builder.flush_to_shard(
                    frame.sn,
                    worker.shard.as_mut().expect("shard required for perfect_prune"),
                    &mut worker.spill_entries,
                    &mut worker.header_scratch,
                )?;
                worker.recycle_chunk_builder(builder);
            }

            if frames.is_empty() {
                return Ok(Some(cb));
            }
            cb_stack.push(cb);
        }
    }

    Ok(Some(ContribBlock::empty()))
}

/// Core per-supernode bottom-up elimination:
/// 1. Scatter children's contribution blocks in canonical order (dropping each immediately).
/// 2. Seed direct original stretches and self-loops (`<=` + `WIT_DIRECT`).
/// 3. Eliminate pivots `s_0 .. s_{k-1}` in ascending order:
///    - Close `T^*_p` on diagonal block `M[p, p]` + re-apply `f32`-rounded `LoopEntry.w`.
///    - Extract deduplicated `LoopExcursionWit`s via exact `(cost, hops)` Dijkstra.
///    - In-place `prune_local` on `M[p, y]` and `M[y, p]` BEFORE Schur complement, spilling kept entries.
///    - Adaptive dense-SIMD / sparse-row Schur complement update on `M[R, R]`.
/// 4. Extract `CB_S` (`P_U × P_U`) and drop frontal matrix.
fn eliminate_supernode(
    ctx: &BuCtx<'_, '_>,
    worker: &mut BuWorker,
    sn_id: u32,
    child_cbs: &mut [ContribBlock],
    mut chunk_builder: Option<&mut ChunkBuilder>,
) -> Result<Option<ContribBlock>> {
    worker.layout.init(ctx.g, ctx.h, ctx.junction, ctx.sn, sn_id);
    let k = worker.layout.k;
    let f = worker.layout.f;
    let p_s = worker.layout.p_s;
    let p_f = worker.layout.p_f;
    let first = worker.layout.first;
    let sep = ctx.sn.separator(ctx.h, sn_id);
    let direct_v2 = matches!(ctx.direct_out, BottomUpDirectOut::V2 { .. });
    let record_wit = ctx.perfect_prune || direct_v2;

    // Reuse worker's small scratch buffer for small fronts; allocate fresh for
    // large fronts so memory is reclaimed immediately on return.
    let use_small = p_f <= SMALL_FRONT_PORTS;
    let cells = p_f * p_f;
    let mut big_val;
    let mut big_wit;
    let (front_val, front_wit): (&mut [f32], &mut [u32]) = if use_small {
        worker.small_val.clear();
        worker.small_val.resize(cells, f32::INFINITY);
        if record_wit {
            worker.small_wit.clear();
            worker.small_wit.resize(cells, WIT_NONE);
        }
        (&mut worker.small_val, &mut worker.small_wit)
    } else {
        big_val = vec![f32::INFINITY; cells];
        big_wit = if record_wit { vec![WIT_NONE; cells] } else { Vec::new() };
        (&mut big_val, &mut big_wit)
    };

    // Step 1: Scatter child contribution blocks in fixed canonical order and drop each immediately.
    let children = ctx.sn.children(sn_id);
    debug_assert_eq!(children.len(), child_cbs.len());
    for (ci, cb) in child_cbs.iter_mut().enumerate() {
        if cb.p_u > 0 {
            let u_c = ctx.sn.separator(ctx.h, children[ci]);
            let pmap = build_child_port_map(&worker.layout, sep, u_c, &mut worker.map_p);
            scatter_contrib_block(front_val, front_wit, p_f, cb, pmap, record_wit);
        }
        cb.val = Vec::new();
        cb.wit = Vec::new();
        cb.p_u = 0;
    }

    // Step 2: Seed direct stretches and direct self-loops of `S` (`<=` gives direct priority on ties).
    for a in 0..k {
        let x = first + a as u32;
        let v_x = ctx.junction[x as usize];
        let arcs_x = ctx.g.out_arcs(v_x);
        let off_a = worker.layout.off[a] as usize;
        for (port_a, &de) in arcs_x.iter().enumerate() {
            let head_v = ctx.g.head(de);
            if head_v == v_x {
                let w = ctx.dir_weights[de as usize];
                if w.is_finite()
                    && let Some(port_p) = arcs_x.iter().position(|&other| other == de ^ 1)
                {
                    let idx = (off_a + port_a) * p_f + (off_a + port_p);
                    if w <= front_val[idx] {
                        front_val[idx] = w;
                        if record_wit {
                            front_wit[idx] = WIT_DIRECT;
                        }
                    }
                }
                continue;
            }
            let r = ctx.h.rank[head_v as usize];
            if r > x {
                let b = worker.layout.local_of_rank(sep, r);
                let off_b = worker.layout.off[b] as usize;
                let arcs_y = ctx.g.out_arcs(head_v);
                let port_b = arcs_y.iter().position(|&other| other == de ^ 1).expect("reverse arc missing");
                let wf = ctx.dir_weights[de as usize];
                if wf.is_finite() {
                    let idx = (off_a + port_a) * p_f + (off_b + port_b);
                    if wf <= front_val[idx] {
                        front_val[idx] = wf;
                        if record_wit {
                            front_wit[idx] = WIT_DIRECT;
                        }
                    }
                }
                let wb = ctx.dir_weights[(de ^ 1) as usize];
                if wb.is_finite() {
                    let idx = (off_b + port_b) * p_f + (off_a + port_a);
                    if wb <= front_val[idx] {
                        front_val[idx] = wb;
                        if record_wit {
                            front_wit[idx] = WIT_DIRECT;
                        }
                    }
                }
            }
        }
    }

    // Step 3: Eliminate pivots `s_0 .. s_{k-1}` in ascending order.
    worker.front_turns.reset(f);
    if let Some(cb_b) = chunk_builder.as_deref_mut() {
        cb_b.begin_supernode(sn_id, k);
    }

    for a in 0..k {
        if p_f >= 128 && (a & 15) == 0 && ctx.latch.poll() {
            return Ok(None);
        }
        let p = first + a as u32;
        let v_p = ctx.junction[p as usize];
        let arcs_p = ctx.g.out_arcs(v_p);
        let d_p = usize::from(worker.layout.deg[a]);
        let off_a = worker.layout.off[a] as usize;
        let r_start = worker.layout.off[a + 1] as usize;
        let du = f - (a + 1);

        // 3.1 Lower-loop turn closure `T^*_p` on diagonal block `M[p, p]`.
        worker.t_p_raw.clear();
        if d_p > 0 {
            let raw_slice = worker
                .front_turns
                .get_or_compute(a, v_p, d_p, ctx.g, ctx.m, ctx.dir_weights, &mut worker.turn_cache);
            worker.t_p_raw.extend_from_slice(raw_slice);
        }
        let mut has_loop_ex = false;
        if d_p > 0 {
            'scan_diag: for qi in 0..d_p {
                let row = &front_val[(off_a + qi) * p_f + off_a..(off_a + qi) * p_f + off_a + d_p];
                if row.iter().any(|v| v.is_finite()) {
                    has_loop_ex = true;
                    break 'scan_diag;
                }
            }
        }

        worker.loop_wits.clear();
        worker.cur_loops.clear();
        let has_closed_overrides = if has_loop_ex {
            worker.l_p.clear();
            worker.l_p.resize(d_p * d_p, f64::INFINITY);
            for qi in 0..d_p {
                let row = &front_val[(off_a + qi) * p_f + off_a..(off_a + qi) * p_f + off_a + d_p];
                let dst = &mut worker.l_p[qi * d_p..(qi + 1) * d_p];
                for (d_cell, &v) in dst.iter_mut().zip(row.iter()) {
                    *d_cell = f64::from(v);
                }
            }

            let loops_p = close_turn_table(&worker.t_p_raw, &worker.l_p, d_p, &mut worker.t_p_star, &mut worker.step_mat);
            if !loops_p.is_empty() {
                // Critical f32-rounding invariant: re-materialize `t_p_star` from raw +
                // `f32`-rounded `LoopEntry.w` before local pruning and Schur complement
                // so Phase 1 matches `fill_closed_turns` and `unpack.rs` bit-for-bit.
                worker.t_p_star.clear();
                worker.t_p_star.extend_from_slice(&worker.t_p_raw);
                for &le in &loops_p {
                    let idx = le.p as usize * d_p + le.q as usize;
                    worker.t_p_star[idx] = worker.t_p_star[idx].min(f64::from(le.w));
                }
                if !direct_v2 {
                    worker.local_loops.push(p, &loops_p);
                }
                if record_wit {
                    extract_loop_excursion_wits(
                        d_p,
                        off_a,
                        p_f,
                        front_val,
                        front_wit,
                        &worker.t_p_raw,
                        &worker.l_p,
                        &loops_p,
                        &mut worker.loop_dist,
                        &mut worker.loop_prev,
                        &mut worker.loop_visited,
                        &mut worker.loop_wit_seen,
                        &mut worker.loop_wits,
                    );
                }
                if direct_v2 {
                    worker.cur_loops = loops_p;
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        let t_p_eff: &[f64] = if has_closed_overrides { &worker.t_p_star } else { &worker.t_p_raw };

        // 3.2 In-place local dominance pruning of `p`'s arcs BEFORE Schur complement.
        worker.up_counts.clear();
        worker.dn_counts.clear();
        worker.up_counts.reserve(du);
        worker.dn_counts.reserve(du);
        if record_wit {
            worker.rank_up_wit.clear();
            worker.rank_dn_wit.clear();
        } else {
            worker.rank_up_plain.clear();
            worker.rank_dn_plain.clear();
        }

        for b in (a + 1)..f {
            let y = worker.layout.ranks[b];
            let v_y = ctx.junction[y as usize];
            let d_y = usize::from(worker.layout.deg[b]);
            let off_b = worker.layout.off[b] as usize;

            if d_p == 0 || d_y == 0 {
                worker.up_counts.push(0);
                worker.dn_counts.push(0);
                continue;
            }

            worker.up_mat.clear();
            worker.up_mat.resize(d_p * d_y, f64::INFINITY);
            let mut up_fin = 0usize;
            for i_p in 0..d_p {
                let src = &front_val[(off_a + i_p) * p_f + off_b..(off_a + i_p) * p_f + off_b + d_y];
                let dst = &mut worker.up_mat[i_p * d_y..(i_p + 1) * d_y];
                for (dc, &v) in dst.iter_mut().zip(src.iter()) {
                    if v.is_finite() {
                        *dc = f64::from(v);
                        up_fin += 1;
                    }
                }
            }

            worker.dn_mat.clear();
            worker.dn_mat.resize(d_y * d_p, f64::INFINITY);
            let mut dn_fin = 0usize;
            for i_y in 0..d_y {
                let src = &front_val[(off_b + i_y) * p_f + off_a..(off_b + i_y) * p_f + off_a + d_p];
                let dst = &mut worker.dn_mat[i_y * d_p..(i_y + 1) * d_p];
                for (dc, &v) in dst.iter_mut().zip(src.iter()) {
                    if v.is_finite() {
                        *dc = f64::from(v);
                        dn_fin += 1;
                    }
                }
            }

            if up_fin == 0 && dn_fin == 0 {
                worker.up_counts.push(0);
                worker.dn_counts.push(0);
                continue;
            }

            let need_ty = up_fin >= 2 || dn_fin >= 1;
            let ty_opt: Option<&[f64]> = if need_ty {
                Some(
                    worker
                        .front_turns
                        .get_or_compute(b, v_y, d_y, ctx.g, ctx.m, ctx.dir_weights, &mut worker.turn_cache),
                )
            } else {
                None
            };

            worker.kept_up.clear();
            if up_fin > 0 {
                prune_local(&worker.up_mat, d_p, d_y, t_p_eff, ty_opt, &mut worker.prune_sc, &mut worker.kept_up);
                if worker.kept_up.len() < up_fin {
                    for i_p in 0..d_p {
                        front_val[(off_a + i_p) * p_f + off_b..(off_a + i_p) * p_f + off_b + d_y].fill(f32::INFINITY);
                    }
                    for &e in &worker.kept_up {
                        front_val[(off_a + e.a as usize) * p_f + (off_b + e.b as usize)] = e.w;
                    }
                }
            }

            worker.kept_dn.clear();
            if dn_fin > 0 {
                let t_y = ty_opt.expect("need_ty is true when dn_fin >= 1");
                prune_local(&worker.dn_mat, d_y, d_p, t_y, Some(t_p_eff), &mut worker.prune_sc, &mut worker.kept_dn);
                if worker.kept_dn.len() < dn_fin {
                    for i_y in 0..d_y {
                        front_val[(off_b + i_y) * p_f + off_a..(off_b + i_y) * p_f + off_a + d_p].fill(f32::INFINITY);
                    }
                    for &e in &worker.kept_dn {
                        front_val[(off_b + e.a as usize) * p_f + (off_a + e.b as usize)] = e.w;
                    }
                }
            }

            worker.up_counts.push(worker.kept_up.len() as u32);
            worker.dn_counts.push(worker.kept_dn.len() as u32);

            if record_wit {
                let arcs_y = ctx.g.out_arcs(v_y);
                for &e in &worker.kept_up {
                    let first_de = arcs_p[e.a as usize];
                    let last_de = arcs_y[e.b as usize] ^ 1;
                    let is_direct = first_de == last_de
                        && ctx.dir_weights[first_de as usize].is_finite()
                        && f64::from(ctx.dir_weights[first_de as usize]) <= pin_thresh(e.w);
                    let z = if is_direct {
                        WIT_DIRECT
                    } else {
                        let wz = front_wit[(off_a + e.a as usize) * p_f + (off_b + e.b as usize)];
                        debug_assert_ne!(wz, WIT_NONE, "finite upward cell missing witness at p={p} y={y}");
                        wz
                    };
                    worker.rank_up_wit.push(WitEntry { a: e.a, b: e.b, w: e.w, z });
                }
                for &e in &worker.kept_dn {
                    let first_de = arcs_y[e.a as usize];
                    let last_de = arcs_p[e.b as usize] ^ 1;
                    let is_direct = first_de == last_de
                        && ctx.dir_weights[first_de as usize].is_finite()
                        && f64::from(ctx.dir_weights[first_de as usize]) <= pin_thresh(e.w);
                    let z = if is_direct {
                        WIT_DIRECT
                    } else {
                        let wz = front_wit[(off_b + e.a as usize) * p_f + (off_a + e.b as usize)];
                        debug_assert_ne!(wz, WIT_NONE, "finite downward cell missing witness at p={p} y={y}");
                        wz
                    };
                    worker.rank_dn_wit.push(WitEntry { a: e.a, b: e.b, w: e.w, z });
                }
            } else {
                worker.rank_up_plain.extend_from_slice(&worker.kept_up);
                worker.rank_dn_plain.extend_from_slice(&worker.kept_dn);
            }
        }

        if let Some(cb_b) = chunk_builder.as_deref_mut() {
            cb_b.write_rank(
                &worker.up_counts,
                &worker.dn_counts,
                &worker.rank_up_wit,
                &worker.rank_dn_wit,
                &worker.loop_wits,
            );
        } else {
            match ctx.direct_out {
                BottomUpDirectOut::V1(out_buckets) => {
                    worker.bucket_writer_v1.as_mut().expect("v1 bucket_writer required").write_vertex(
                        p,
                        &worker.up_counts,
                        &worker.dn_counts,
                        &worker.rank_up_plain,
                        &worker.rank_dn_plain,
                        out_buckets,
                    )?;
                }
                BottomUpDirectOut::V2 {
                    buckets,
                    rank_to_pos,
                    hot_count,
                } => {
                    let (x_pos, is_hot, dir_stats) = worker.v2_enc.encode_vertex(
                        p,
                        v_p,
                        d_p,
                        ctx.h.parent[p as usize],
                        &worker.layout.ranks[a + 1..f],
                        &worker.up_counts,
                        &worker.dn_counts,
                        &worker.rank_up_wit,
                        &worker.rank_dn_wit,
                        t_p_eff,
                        &worker.cur_loops,
                        &worker.loop_wits,
                        rank_to_pos,
                        hot_count,
                    )?;
                    worker.bucket_writer_v2.as_mut().expect("v2 bucket_writer required").write_record(
                        x_pos,
                        is_hot,
                        &worker.v2_enc.rec_buf,
                        dir_stats,
                        buckets,
                    )?;
                }
                BottomUpDirectOut::None => unreachable!("direct_out required when !perfect_prune"),
            }
        }

        // 3.3 Adaptive dense-SIMD / sparse-row Schur complement update on `M[R, R]`.
        bu_schur_update(
            front_val,
            front_wit,
            p_f,
            off_a,
            d_p,
            r_start,
            t_p_eff,
            p,
            record_wit,
            ctx.plan.cfg.par_row_threshold,
            &mut worker.schur_sc,
        );
    }

    if let Some(cb_b) = chunk_builder {
        cb_b.finish_supernode();
    }

    // Step 4: Extract `CB_S` (`P_U × P_U`) and drop frontal matrix (`big_val`/`big_wit`).
    Ok(Some(extract_contrib_block(front_val, front_wit, p_s, p_f, record_wit)))
}

/// Computes `T^*_x` from raw `T_x` and lower excursions `loop_ex`, returning
/// only strict overrides `(closed as f32) < (raw as f32)`.
pub(crate) fn close_turn_table(t_raw: &[f64], loop_ex: &[f64], d: usize, t_star: &mut Vec<f64>, step_mat: &mut Vec<f64>) -> Vec<LoopEntry> {
    t_star.clear();
    t_star.extend_from_slice(t_raw);
    if d == 0 || !loop_ex.iter().any(|w| w.is_finite()) {
        return Vec::new();
    }
    // `e[p, p']` = min cost from arriving `p` to arriving `p'` via >= 0 excursions.
    step_mat.clear();
    step_mat.resize(d * d, f64::INFINITY);
    for p in 0..d {
        step_mat[p * d + p] = 0.0;
        for q in 0..d {
            let t = t_raw[p * d + q];
            if !t.is_finite() {
                continue;
            }
            let l_row = &loop_ex[q * d..(q + 1) * d];
            for (p2, &l) in l_row.iter().enumerate() {
                if l.is_finite() {
                    let c = t + l;
                    let idx = p * d + p2;
                    if c < step_mat[idx] {
                        step_mat[idx] = c;
                    }
                }
            }
        }
    }
    for k in 0..d {
        for i in 0..d {
            let e_ik = step_mat[i * d + k];
            if !e_ik.is_finite() {
                continue;
            }
            for j in 0..d {
                let c = e_ik + step_mat[k * d + j];
                if c < step_mat[i * d + j] {
                    step_mat[i * d + j] = c;
                }
            }
        }
    }
    let mut overrides = Vec::new();
    for p in 0..d {
        for q in 0..d {
            let mut best = t_raw[p * d + q];
            for p2 in 0..d {
                let e = step_mat[p * d + p2];
                let t = t_raw[p2 * d + q];
                if e.is_finite() && t.is_finite() {
                    let c = e + t;
                    if c < best {
                        best = c;
                    }
                }
            }
            t_star[p * d + q] = best;
            let raw = t_raw[p * d + q];
            if best.is_finite() && (!raw.is_finite() || (best as f32) < (raw as f32)) {
                let mut w = best as f32;
                if w == 0.0 {
                    w = 0.0;
                }
                overrides.push(LoopEntry { p: p as u16, q: q as u16, w });
            }
        }
    }
    overrides
}

/// Runs the exact `(cost, hops)` `2 * d_p`-node Dijkstra matching
/// `unpack::step_unpack_turn_loop` to extract deduplicated non-direct lower
/// excursion witnesses `(z, qi, pi, w)` needed to unpack every `LoopEntry` at `p`.
#[allow(clippy::too_many_arguments)]
fn extract_loop_excursion_wits(
    d_p: usize,
    off_a: usize,
    p_f: usize,
    front_val: &[f32],
    front_wit: &[u32],
    t_raw: &[f64],
    l_p: &[f64],
    loops_p: &[LoopEntry],
    loop_dist: &mut Vec<(f64, u32)>,
    loop_prev: &mut Vec<usize>,
    loop_visited: &mut Vec<bool>,
    seen: &mut Vec<bool>,
    out: &mut Vec<LoopExcursionWit>,
) {
    let nv = 2 * d_p;
    seen.clear();
    seen.resize(d_p * d_p, false);

    let mut i = 0usize;
    while i < loops_p.len() {
        let p = loops_p[i].p as usize;
        let mut j = i + 1;
        while j < loops_p.len() && loops_p[j].p as usize == p {
            j += 1;
        }

        loop_dist.clear();
        loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
        loop_prev.clear();
        loop_prev.resize(nv, usize::MAX);
        loop_visited.clear();
        loop_visited.resize(nv, false);
        loop_dist[p] = (0.0, 0);

        for _ in 0..nv {
            let mut best_u = usize::MAX;
            let mut best_d = (f64::INFINITY, u32::MAX);
            for u in 0..nv {
                if !loop_visited[u] && (loop_dist[u].0 < best_d.0 || (loop_dist[u].0 == best_d.0 && loop_dist[u].1 < best_d.1)) {
                    best_d = loop_dist[u];
                    best_u = u;
                }
            }
            if best_u == usize::MAX || !best_d.0.is_finite() {
                break;
            }
            loop_visited[best_u] = true;
            if best_u < d_p {
                let row = &t_raw[best_u * d_p..(best_u + 1) * d_p];
                for (qi, &t) in row.iter().enumerate() {
                    if !t.is_finite() {
                        continue;
                    }
                    let cand = (best_d.0 + t, best_d.1 + 1);
                    let dst_v = d_p + qi;
                    if cand.0 < loop_dist[dst_v].0 || (cand.0 == loop_dist[dst_v].0 && cand.1 < loop_dist[dst_v].1) {
                        loop_dist[dst_v] = cand;
                        loop_prev[dst_v] = best_u;
                    }
                }
            } else {
                let qi = best_u - d_p;
                let row = &l_p[qi * d_p..(qi + 1) * d_p];
                for (pi, &l) in row.iter().enumerate() {
                    if !l.is_finite() {
                        continue;
                    }
                    let cand = (best_d.0 + l, best_d.1 + 1);
                    if cand.0 < loop_dist[pi].0 || (cand.0 == loop_dist[pi].0 && cand.1 < loop_dist[pi].1) {
                        loop_dist[pi] = cand;
                        loop_prev[pi] = best_u;
                    }
                }
            }
        }

        for le in &loops_p[i..j] {
            let mut cur = d_p + le.q as usize;
            let mut hops = 0usize;
            while cur != p && cur != usize::MAX && hops <= nv {
                let prev = loop_prev[cur];
                if prev == usize::MAX {
                    break;
                }
                if prev >= d_p && cur < d_p {
                    let qi = prev - d_p;
                    let pi = cur;
                    let flat = qi * d_p + pi;
                    if !seen[flat] {
                        seen[flat] = true;
                        let cell = (off_a + qi) * p_f + (off_a + pi);
                        let z = front_wit[cell];
                        if z != WIT_DIRECT {
                            debug_assert_ne!(z, WIT_NONE, "loop excursion missing witness");
                            out.push(LoopExcursionWit {
                                z,
                                qi: qi as u16,
                                pi: pi as u16,
                                w: front_val[cell],
                            });
                        }
                    }
                }
                cur = prev;
                hops += 1;
            }
        }
        i = j;
    }
}
