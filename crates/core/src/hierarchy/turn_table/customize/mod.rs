//! Streaming supernodal multifrontal customization for Turn-Table Node-Level CCH.
//!
//! 1. **Phase 0 (Chunk & Memory-Budget Plan):**
//!    - Reuses [`TopologyPrep::supernodes`] (`SupernodeTree`) without touching
//!      `.hier`'s downward topology arrays.
//!    - Partitions supernodes into solo big supernodes and `<= 512`-supernode
//!      leaf-subtree chunks, precomputing exact frontal/contribution-block peak
//!      bytes for zero-deadlock bounded-memory parallelism.
//! 2. **Phase 1 (Bottom-Up Multifrontal Post-Order):**
//!    - Eliminates supernodes over dense row-major port-expanded frontal
//!      matrices with adaptive dense-SIMD / sparse-row Schur complement updates.
//!    - Integrates diagonal lower excursions `M[p, p]` directly into `T^*_p`
//!      (re-applying `f32`-rounded `LoopEntry.w` before Schur complement) and
//!      extracts deduplicated `LoopExcursionWit`s via exact `(cost, hops)`
//!      Dijkstra.
//!    - Applies in-place `f64` local dominance pruning before each pivot's Schur
//!      complement and spills kept entries + 4-byte witness ranks into sharded
//!      temporary upward streams (or directly into Phase 3 buckets when
//!      `perfect_prune == false`).
//! 3. **Phase 2 (Top-Down Multifrontal Pre-Order, when `perfect_prune == true`):**
//!    - Computes exact `W_perf` supernode-by-supernode using parent-forwarded
//!      `T^*_u` (zero recomputation), resolves `tin`-routed transitive `PinReq`
//!      witness chains locally at each lower vertex `z`, drops dominated basic
//!      entries, streams survivors to `B = 64` rank-range buckets, and unlinks
//!      upward shards immediately.
//! 4. **Phase 3 (Direct Streaming `SWTTCH01` Assembly):**
//!    - Streams rank buckets `0..B` in ascending rank order directly into an
//!      atomic staged `SWTTCH01` file (or in-memory [`Customized`]), deleting
//!      each bucket right after reading.

use super::super::customize::TopologyPrep;
use super::super::supernode::SupernodeTree;
use super::super::{Down, Hierarchy};
use super::v2;
use super::{Counts, Entry, LoopEntry, Profile, TtFormat, public_weight};
use crate::cost::Metric;
use crate::graph::Graph;
use anyhow::Result;
use rayon::prelude::*;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub(crate) mod bottom_up;
pub(crate) mod front;
pub(crate) mod spill;
mod top_down;

use bottom_up::BottomUpDirectOut;
use front::{ChunkPlan, PlanConfig, StopLatch};
use spill::{LoopStore, OutputBuckets, OutputBucketsV2, SpillDiskTracker, SpillMode, TempSpillDir};
use top_down::TopDownOut;

/// Safety tolerance for top-down perfect pruning so 1-ULP `f32` rounding and
/// exact ties never drop a witness required during shortcut unpacking.
const PERFECT_EPS_REL: f64 = 1e-5;

/// Phase-1 direct-stretch suppression threshold: 1 ULP of `w` (conservatively
/// inside `unpack_shortcut`'s 2-ULP `target_thresh`).
#[inline(always)]
pub(crate) fn pin_thresh(w: f32) -> f64 {
    f64::from(w) + f64::from(w.abs() * f32::EPSILON).max(1e-7)
}

/// Output of turn-table CCH customization, ready to serialize (`io::write`) or
/// wrap in memory (`TurnTable::from_customized`).
pub struct Customized {
    pub up_node_first: Vec<u32>,
    pub down_node_first: Vec<u32>,
    pub up_arc_len: Vec<u8>,
    pub down_arc_len: Vec<u8>,
    pub up_ports: Vec<u8>,
    pub up_weights: Vec<f32>,
    pub down_ports: Vec<u8>,
    pub down_weights: Vec<f32>,
    pub up_long: Vec<[u32; 2]>,
    pub down_long: Vec<[u32; 2]>,
    pub up_wide: Vec<[u32; 2]>,
    pub down_wide: Vec<[u32; 2]>,
    pub loop_bits: Vec<u32>,
    pub loop_nodes: Vec<u32>,
    pub loop_first: Vec<u32>,
    pub loop_entries: Vec<LoopEntry>,
    pub counts: Counts,
    /// Seconds: `[dir_weights, bottom_up, top_down_perfect, pack]`.
    pub seconds: [f64; 4],
}

/// Summary report returned by streaming [`customize_to_file_with_prep`],
/// [`customize_to_file_with_prep_format`], [`customize_to_file_with_options`],
/// and [`customize_dry_run_with_prep`].
#[derive(Clone, Debug)]
pub struct WriteReport {
    /// Final `.tt` file size in bytes (`0` for dry-run).
    pub file_bytes: u64,
    pub counts: Counts,
    /// Seconds: `[dir_weights, bottom_up, top_down_perfect, pack_and_write]`.
    pub seconds: [f64; 4],
    /// Peak temporary spill bytes simultaneously present on disk (`0` for in-memory spill).
    pub peak_spill_bytes: u64,
    /// Sidecar format version (`1` for `SWTTCH01`, `2` for `SWTTCH02`, `3` for `SWTTCH03`).
    pub format: u8,
    /// Number of hot junctions (`0` for `SWTTCH01`).
    pub hot_count: u64,
    /// Unpadded hot-prefix byte length (`0` for `SWTTCH01`).
    pub hot_raw_bytes: u64,
    /// 4 KiB-aligned hot-prefix byte length (`0` for `SWTTCH01`).
    pub hot_bytes: u64,
}

/// Options for live-server streaming `.tt` customization via
/// [`customize_to_file_with_options`] and [`super::v3::customize_parametric_to_file_with_prep`].
#[derive(Clone)]
pub struct StreamOptions<'a> {
    /// Global frontal + contribution-block RAM budget across worker threads in
    /// bytes (builder default: `2 GiB`; live serving host default: `384 MiB`).
    pub frontal_budget_bytes: usize,
    /// Parent directory for temporary spill shards; defaults to `path.parent()`.
    pub spill_parent: Option<&'a Path>,
    /// Optional pre-populated inverse rank map (`order[rank] == junction`),
    /// borrowed from [`super::super::Pool`] to avoid a duplicate `4 * n`
    /// allocation on live serving hosts.
    pub existing_order: Option<&'a [u32]>,
    /// Whether to run top-down perfect customization pruning (default `true`).
    pub perfect_prune: bool,
    /// Target on-disk sidecar format (`TtFormat::V1` default, `TtFormat::V2 { hot_min }`,
    /// or `TtFormat::V3 { hot_min, spec }`).
    pub format: TtFormat,
    /// Optional hook invoked right before writing the `"meta"` section at the
    /// end of Phase 3 (used by live serving hosts to persist any mid-build
    /// metadata updates such as a public-to-internal promotion).
    pub finalize_meta: Option<&'a (dyn Fn(&mut Value) + Sync)>,
    /// Optional cooperative cancellation callback (returns `true` to abort).
    pub cancel: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl std::fmt::Debug for StreamOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamOptions")
            .field("frontal_budget_bytes", &self.frontal_budget_bytes)
            .field("spill_parent", &self.spill_parent)
            .field("existing_order_len", &self.existing_order.map(<[u32]>::len))
            .field("perfect_prune", &self.perfect_prune)
            .field("format", &self.format)
            .field("finalize_meta", &self.finalize_meta.is_some())
            .field("cancel", &self.cancel.is_some())
            .finish()
    }
}

impl Default for StreamOptions<'_> {
    fn default() -> Self {
        Self {
            frontal_budget_bytes: front::DEFAULT_MAX_FRONTAL_BUDGET,
            spill_parent: None,
            existing_order: None,
            perfect_prune: true,
            format: TtFormat::V1,
            finalize_meta: None,
            cancel: None,
        }
    }
}

/// Customizes `profile` on `h` with default settings (top-down perfect pruning enabled).
pub fn customize(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile) -> Customized {
    customize_with(g, h, down, profile, true, &|| false).expect("never stopped")
}

/// `customize` with cooperative cancellation check `stop`.
pub fn customize_until(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_with(g, h, down, profile, true, stop)
}

/// Full turn-table CCH customization; `perfect_prune` enables the top-down
/// perfect customization pass that drops dominated shortcuts/entries.
pub fn customize_with(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile, perfect_prune: bool, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_inner(g, h, down, profile, perfect_prune, None, SpillMode::Memory, None, PlanConfig::default(), stop)
        .expect("in-memory turn-table customization cannot fail with I/O error")
}

/// `customize_with`, reusing precomputed [`TopologyPrep`] across multiple
/// profile customizations on the same hierarchy.
pub fn customize_with_prep(
    g: &Graph,
    h: &Hierarchy,
    down: &Down,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    customize_inner(
        g,
        h,
        down,
        profile,
        perfect_prune,
        Some(prep),
        SpillMode::Memory,
        None,
        PlanConfig::default(),
        stop,
    )
    .expect("in-memory turn-table customization cannot fail with I/O error")
}

/// Customizes `profile` on `h` via the streaming multifrontal engine and writes
/// the resulting `SWTTCH01` sidecar atomically to `path`, without materializing
/// the full `Customized` vectors in RAM.
///
/// Temporary spill shards (used automatically for graphs with `>= 1M` arcs) are
/// created in `spill_dir` (defaulting to `path`'s parent directory) and deleted
/// via RAII on return, cancellation, error, or panic.
///
/// Returns `Ok(None)` if cancelled by `stop`.
#[allow(clippy::too_many_arguments)]
pub fn customize_to_file_with_prep(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    meta: &Value,
    spill_dir: Option<&Path>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    customize_to_file_with_prep_format(path, g, h, hierarchy_id, profile, perfect_prune, TtFormat::V1, prep, meta, spill_dir, stop)
}

/// Like [`customize_to_file_with_prep`], writing either `SWTTCH01` (`TtFormat::V1`)
/// or `SWTTCH02` (`TtFormat::V2 { hot_min }`).
#[allow(clippy::too_many_arguments)]
pub fn customize_to_file_with_prep_format(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    perfect_prune: bool,
    format: TtFormat,
    prep: &TopologyPrep,
    meta: &Value,
    spill_dir: Option<&Path>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let default_parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let spill_parent = spill_dir.unwrap_or(default_parent);
    customize_to_file_configured_format(
        path,
        g,
        h,
        hierarchy_id,
        profile,
        perfect_prune,
        format,
        prep,
        meta,
        SpillMode::Auto,
        spill_parent,
        PlanConfig::default(),
        stop,
    )
}

/// Customizes `profile` on `h` via the streaming multifrontal engine with
/// explicit live-host memory/spill options ([`StreamOptions`]) and writes the
/// resulting `SWTTCH01` or `SWTTCH02` sidecar atomically to `path`.
///
/// Builds a transient [`SupernodeTree`] (and transient inverse rank table when
/// `existing_order` is `None`), dropping both before Phase 3 streaming assembly.
///
/// Returns `Ok(None)` if cancelled by `stop`.
#[allow(clippy::too_many_arguments)]
pub fn customize_to_file_with_options(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    opts: &StreamOptions<'_>,
    meta: &Value,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let combined_stop = || stop() || opts.cancel.is_some_and(|f| f());
    if combined_stop() {
        return Ok(None);
    }
    if matches!(opts.format, TtFormat::V3 { .. }) || profile.parametric.is_some() {
        let owned_order: Vec<u32>;
        let junction: &[u32] = match opts.existing_order {
            Some(order) => {
                anyhow::ensure!(order.len() == h.n_states(), "existing_order length mismatch");
                order
            }
            None => {
                owned_order = super::io::build_order(h)?;
                &owned_order
            }
        };
        let sn = SupernodeTree::new(h);
        return super::v3::customize::customize_parametric_inner(
            Some(path),
            g,
            hierarchy_id,
            h,
            junction,
            &sn,
            profile,
            meta,
            opts,
            SpillMode::Auto,
            false,
            &combined_stop,
        );
    }
    let default_parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let spill_parent = opts.spill_parent.unwrap_or(default_parent);
    let plan_cfg = PlanConfig {
        max_frontal_budget: opts.frontal_budget_bytes.max(1),
        ..PlanConfig::default()
    };
    let ready = {
        let owned_order: Vec<u32>;
        let junction: &[u32] = match opts.existing_order {
            Some(order) => {
                anyhow::ensure!(order.len() == h.n_states(), "existing_order length mismatch");
                order
            }
            None => {
                owned_order = super::io::build_order(h)?;
                &owned_order
            }
        };
        let sn = SupernodeTree::new(h);
        let Some(ready) = run_phases_0_to_2_any(
            g,
            h,
            profile,
            opts.perfect_prune,
            opts.format.clone(),
            junction,
            &sn,
            SpillMode::Auto,
            Some(spill_parent),
            false,
            plan_cfg,
            &combined_stop,
        )?
        else {
            return Ok(None);
        };
        ready
    };
    match ready {
        Phase2ReadyAny::V1(r) => spill::pack_to_swttch01_file(
            path,
            g,
            h,
            hierarchy_id,
            profile,
            r.buckets,
            r.loops,
            meta,
            opts.finalize_meta,
            r.seconds_pre,
            &combined_stop,
        ),
        Phase2ReadyAny::V2(r) => spill::pack_to_swttch02_file(
            path,
            g,
            h,
            hierarchy_id,
            profile,
            r.hot_min,
            r.hot_count,
            r.hot_ranks,
            r.hot_rank_pos,
            r.buckets,
            meta,
            opts.finalize_meta,
            r.seconds_pre,
            &combined_stop,
        ),
    }
}

/// Outputs of Phases 0–2 ready to be streamed into Phase 3 (`SWTTCH01`).
struct Phase2Ready {
    buckets: OutputBuckets,
    loops: LoopStore,
    seconds_pre: [f64; 3],
    _spill_guard: Option<TempSpillDir>,
}

/// Outputs of Phases 0–2 ready to be streamed into Phase 3 (`SWTTCH02`).
struct Phase2ReadyV2 {
    hot_min: u32,
    hot_count: usize,
    hot_ranks: Vec<u32>,
    hot_rank_pos: Vec<u32>,
    buckets: OutputBucketsV2,
    seconds_pre: [f64; 3],
    _spill_guard: Option<TempSpillDir>,
}

enum Phase2ReadyAny {
    V1(Phase2Ready),
    V2(Phase2ReadyV2),
}

/// Runs the streaming multifrontal customizer to compute exact [`Counts`] and
/// phase timings without writing a `.tt` file or materializing `Customized` in
/// RAM (used by `--dry-run`).
#[allow(clippy::too_many_arguments)]
pub fn customize_dry_run_with_prep(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    spill_dir: &Path,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    customize_dry_run_with_prep_format(g, h, profile, perfect_prune, TtFormat::V1, prep, spill_dir, stop)
}

/// Like [`customize_dry_run_with_prep`], targeting `SWTTCH01`, `SWTTCH02`, or `SWTTCH03`.
#[allow(clippy::too_many_arguments)]
pub fn customize_dry_run_with_prep_format(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    perfect_prune: bool,
    format: TtFormat,
    prep: &TopologyPrep,
    spill_dir: &Path,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    if matches!(format, TtFormat::V3 { .. }) || profile.parametric.is_some() {
        let opts = StreamOptions {
            spill_parent: Some(spill_dir),
            existing_order: Some(&prep.junction),
            perfect_prune,
            format,
            ..StreamOptions::default()
        };
        return super::v3::customize::customize_parametric_inner(
            None,
            g,
            "",
            h,
            &prep.junction,
            prep.supernodes(),
            profile,
            &Value::Null,
            &opts,
            SpillMode::Auto,
            true,
            stop,
        );
    }
    let Some(ready) = run_phases_0_to_2_any(
        g,
        h,
        profile,
        perfect_prune,
        format,
        &prep.junction,
        prep.supernodes(),
        SpillMode::Auto,
        Some(spill_dir),
        true,
        PlanConfig::default(),
        stop,
    )?
    else {
        return Ok(None);
    };
    match ready {
        Phase2ReadyAny::V1(r) => spill::pack_to_discard(h, r.buckets, r.loops, r.seconds_pre, stop),
        Phase2ReadyAny::V2(r) => spill::pack_v2_to_discard(h, r.hot_count, r.buckets, r.seconds_pre, stop),
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn customize_to_file_configured(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    meta: &Value,
    spill_mode: SpillMode,
    spill_parent: &Path,
    plan_cfg: PlanConfig,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    customize_to_file_configured_format(
        path,
        g,
        h,
        hierarchy_id,
        profile,
        perfect_prune,
        TtFormat::V1,
        prep,
        meta,
        spill_mode,
        spill_parent,
        plan_cfg,
        stop,
    )
}

#[allow(clippy::too_many_arguments)]
fn customize_to_file_configured_format(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    perfect_prune: bool,
    format: TtFormat,
    prep: &TopologyPrep,
    meta: &Value,
    spill_mode: SpillMode,
    spill_parent: &Path,
    plan_cfg: PlanConfig,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    if matches!(format, TtFormat::V3 { .. }) || profile.parametric.is_some() {
        let opts = StreamOptions {
            frontal_budget_bytes: plan_cfg.max_frontal_budget,
            spill_parent: Some(spill_parent),
            existing_order: Some(&prep.junction),
            perfect_prune,
            format,
            finalize_meta: None,
            cancel: None,
        };
        return super::v3::customize::customize_parametric_inner(
            Some(path),
            g,
            hierarchy_id,
            h,
            &prep.junction,
            prep.supernodes(),
            profile,
            meta,
            &opts,
            spill_mode,
            false,
            stop,
        );
    }
    let Some(ready) = run_phases_0_to_2_any(
        g,
        h,
        profile,
        perfect_prune,
        format,
        &prep.junction,
        prep.supernodes(),
        spill_mode,
        Some(spill_parent),
        false,
        plan_cfg,
        stop,
    )?
    else {
        return Ok(None);
    };
    match ready {
        Phase2ReadyAny::V1(r) => spill::pack_to_swttch01_file(path, g, h, hierarchy_id, profile, r.buckets, r.loops, meta, None, r.seconds_pre, stop),
        Phase2ReadyAny::V2(r) => spill::pack_to_swttch02_file(
            path,
            g,
            h,
            hierarchy_id,
            profile,
            r.hot_min,
            r.hot_count,
            r.hot_ranks,
            r.hot_rank_pos,
            r.buckets,
            meta,
            None,
            r.seconds_pre,
            stop,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn customize_inner(
    g: &Graph,
    h: &Hierarchy,
    _down: &Down,
    profile: &Profile,
    perfect_prune: bool,
    prep: Option<&TopologyPrep>,
    spill_mode: SpillMode,
    spill_parent: Option<&Path>,
    plan_cfg: PlanConfig,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Customized>> {
    let owned_prep;
    let prep = match prep {
        Some(p) => p,
        None => {
            owned_prep = TopologyPrep::new(h);
            &owned_prep
        }
    };
    let Some(Phase2ReadyAny::V1(ready)) = run_phases_0_to_2_any(
        g,
        h,
        profile,
        perfect_prune,
        TtFormat::V1,
        &prep.junction,
        prep.supernodes(),
        spill_mode,
        spill_parent,
        false,
        plan_cfg,
        stop,
    )?
    else {
        return Ok(None);
    };
    spill::pack_to_customized(h, ready.buckets, ready.loops, ready.seconds_pre, stop)
}

/// Runs Phases 0, 1, and 2 for either `SWTTCH01` or `SWTTCH02`, releasing all
/// Phase-0/1/2 working structures (`plan`, `dir_weights`, `upward_spill`, and
/// for V2 `rank_to_pos` + `loops`) before returning Phase-3 inputs.
#[allow(clippy::too_many_arguments)]
fn run_phases_0_to_2_any(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    perfect_prune: bool,
    format: TtFormat,
    junction: &[u32],
    sn: &SupernodeTree,
    spill_mode: SpillMode,
    spill_parent: Option<&Path>,
    fallback_temp_dir: bool,
    plan_cfg: PlanConfig,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Phase2ReadyAny>> {
    let n = h.n_states();
    let num_arcs = h.n_arcs();
    assert_eq!(n, g.n_nodes(), "hierarchy size mismatch");
    assert_eq!(junction.len(), n, "topology prep size mismatch");
    anyhow::ensure!(profile.parametric.is_none(), "parametric Profile requires SWTTCH03 streaming customization");

    let latch = StopLatch::new(stop);
    if latch.poll() {
        return Ok(None);
    }

    // Phase 0a: directed stretch weights (normalizing `-0.0` to `+0.0`).
    let t0 = Instant::now();
    let m = profile.metric(g);
    let dir_weights: Vec<f32> = (0..g.n_edges() as u32 * 2)
        .into_par_iter()
        .map(|de| {
            let w = public_weight(g, &m, de);
            if w == 0.0 { 0.0 } else { w }
        })
        .collect();
    let weights_s = t0.elapsed().as_secs_f64();

    if latch.poll() {
        return Ok(None);
    }

    // Phase 0b: supernode chunking & memory-budget plan (zero `.hier` `down_*` reads!).
    let record_wit = perfect_prune || matches!(format, TtFormat::V2 { .. });
    let plan = ChunkPlan::build(g, h, junction, sn, record_wit, plan_cfg);

    let use_disk = spill_mode.use_disk(num_arcs);
    let temp_dir = if use_disk {
        let parent = spill_parent.unwrap_or_else(|| Path::new("."));
        let dir = if fallback_temp_dir {
            TempSpillDir::create_in_or_temp(parent)?
        } else {
            TempSpillDir::create_in(parent)?
        };
        Some(dir)
    } else {
        None
    };
    let spill_path = temp_dir.as_ref().map(TempSpillDir::path);
    let tracker = Arc::new(SpillDiskTracker::default());

    match format {
        TtFormat::V1 => {
            let out_buckets = OutputBuckets::create(n, spill_path, Arc::clone(&tracker))?;
            let t1 = Instant::now();
            let direct_out = if perfect_prune {
                BottomUpDirectOut::None
            } else {
                BottomUpDirectOut::V1(&out_buckets)
            };
            let Some(bu_out) = bottom_up::run_bottom_up(
                g,
                &m,
                &dir_weights,
                h,
                junction,
                sn,
                &plan,
                perfect_prune,
                direct_out,
                spill_path,
                Arc::clone(&tracker),
                &latch,
            )?
            else {
                return Ok(None);
            };
            let bottom_s = t1.elapsed().as_secs_f64();

            let t2 = Instant::now();
            let loops = bu_out.loops;
            if let Some(upward_spill) = bu_out.upward_spill {
                let res = top_down::run_top_down(
                    g,
                    &m,
                    &dir_weights,
                    h,
                    junction,
                    sn,
                    &plan,
                    &loops,
                    &upward_spill,
                    TopDownOut::V1(&out_buckets),
                    &latch,
                )?;
                upward_spill.unlink_all();
                if res.is_none() {
                    return Ok(None);
                }
            }
            let perfect_s = if perfect_prune { t2.elapsed().as_secs_f64() } else { 0.0 };

            drop(plan);
            drop(dir_weights);

            Ok(Some(Phase2ReadyAny::V1(Phase2Ready {
                buckets: out_buckets,
                loops,
                seconds_pre: [weights_s, bottom_s, perfect_s],
                _spill_guard: temp_dir,
            })))
        }
        TtFormat::V2 { hot_min } => {
            anyhow::ensure!(hot_min >= 1, "SWTTCH02 hot_min must be at least 1");
            if perfect_prune {
                // Phase 1 runs BEFORE allocating `rank_to_pos` (0 B Phase-1 heap overhead!).
                let t1 = Instant::now();
                let Some(bu_out) = bottom_up::run_bottom_up(
                    g,
                    &m,
                    &dir_weights,
                    h,
                    junction,
                    sn,
                    &plan,
                    true,
                    BottomUpDirectOut::None,
                    spill_path,
                    Arc::clone(&tracker),
                    &latch,
                )?
                else {
                    return Ok(None);
                };
                let bottom_s = t1.elapsed().as_secs_f64();

                if latch.poll() {
                    if let Some(upward_spill) = bu_out.upward_spill {
                        upward_spill.unlink_all();
                    }
                    return Ok(None);
                }

                // Build hybrid order (`sub_size` dropped before allocating `rank_to_pos`).
                let t2 = Instant::now();
                let layout = v2::compute_v2_layout(h, hot_min);
                let out_buckets_v2 = OutputBucketsV2::create(g, h, junction, &layout.rank_to_pos, layout.hot_count, spill_path, Arc::clone(&tracker))?;
                let loops = bu_out.loops;
                let upward_spill = bu_out.upward_spill.expect("upward_spill required for perfect_prune");
                let res = top_down::run_top_down(
                    g,
                    &m,
                    &dir_weights,
                    h,
                    junction,
                    sn,
                    &plan,
                    &loops,
                    &upward_spill,
                    TopDownOut::V2 {
                        buckets: &out_buckets_v2,
                        rank_to_pos: &layout.rank_to_pos,
                        hot_count: layout.hot_count,
                    },
                    &latch,
                )?;
                upward_spill.unlink_all();
                if res.is_none() {
                    return Ok(None);
                }
                let perfect_s = t2.elapsed().as_secs_f64();

                // Reclaim `plan`, `dir_weights`, `loops`, and `rank_to_pos` BEFORE Phase 3!
                drop(plan);
                drop(dir_weights);
                drop(loops);
                let v2::V2Layout {
                    hot_min,
                    hot_count,
                    rank_to_pos,
                    hot_ranks,
                    hot_rank_pos,
                } = layout;
                drop(rank_to_pos);

                Ok(Some(Phase2ReadyAny::V2(Phase2ReadyV2 {
                    hot_min,
                    hot_count,
                    hot_ranks,
                    hot_rank_pos,
                    buckets: out_buckets_v2,
                    seconds_pre: [weights_s, bottom_s, perfect_s],
                    _spill_guard: temp_dir,
                })))
            } else {
                // `--no-perfect-prune` + V2: build hybrid order before Phase 1 and encode
                // complete V2 records directly from bottom-up pivot elimination.
                let t1 = Instant::now();
                let layout = v2::compute_v2_layout(h, hot_min);
                let out_buckets_v2 = OutputBucketsV2::create(g, h, junction, &layout.rank_to_pos, layout.hot_count, spill_path, Arc::clone(&tracker))?;
                let Some(bu_out) = bottom_up::run_bottom_up(
                    g,
                    &m,
                    &dir_weights,
                    h,
                    junction,
                    sn,
                    &plan,
                    false,
                    BottomUpDirectOut::V2 {
                        buckets: &out_buckets_v2,
                        rank_to_pos: &layout.rank_to_pos,
                        hot_count: layout.hot_count,
                    },
                    spill_path,
                    Arc::clone(&tracker),
                    &latch,
                )?
                else {
                    return Ok(None);
                };
                let bottom_s = t1.elapsed().as_secs_f64();

                drop(bu_out);
                drop(plan);
                drop(dir_weights);
                let v2::V2Layout {
                    hot_min,
                    hot_count,
                    rank_to_pos,
                    hot_ranks,
                    hot_rank_pos,
                } = layout;
                drop(rank_to_pos);

                Ok(Some(Phase2ReadyAny::V2(Phase2ReadyV2 {
                    hot_min,
                    hot_count,
                    hot_ranks,
                    hot_rank_pos,
                    buckets: out_buckets_v2,
                    seconds_pre: [weights_s, bottom_s, 0.0],
                    _spill_guard: temp_dir,
                })))
            }
        }
        TtFormat::V3 { .. } => unreachable!("SWTTCH03 dispatches directly to v3::customize"),
    }
}

/// Fills `mat` (`d * d` in `f64`) with raw turn costs `T_v[p, q]`, masking out
/// unusable incoming or outgoing directions to `INF`.
pub(crate) fn fill_raw_turns(g: &Graph, m: &Metric, dir_weights: &[f32], v: u32, mat: &mut Vec<f64>, turns: &mut Vec<f32>) {
    let arcs = g.out_arcs(v);
    let d = arcs.len();
    mat.clear();
    mat.resize(d * d, f64::INFINITY);
    for (p, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !dir_weights[in_de as usize].is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, turns, |_, out_de| dir_weights[out_de as usize].is_finite());
        let row = &mut mat[p * d..(p + 1) * d];
        for (q, &t) in turns.iter().enumerate() {
            if t.is_finite() {
                row[q] = if t == 0.0 { 0.0 } else { f64::from(t) };
            }
        }
    }
}

/// Same as `fill_raw_turns`, then applies stored strict lower-loop overrides `T^*_x`.
pub(crate) fn fill_closed_turns(g: &Graph, m: &Metric, dir_weights: &[f32], loops: &[LoopEntry], node_x: u32, mat: &mut Vec<f64>, turns: &mut Vec<f32>) {
    fill_raw_turns(g, m, dir_weights, node_x, mat, turns);
    if !loops.is_empty() {
        let d = g.out_arcs(node_x).len();
        for &le in loops {
            let idx = le.p as usize * d + le.q as usize;
            mat[idx] = mat[idx].min(f64::from(le.w));
        }
    }
}

#[derive(Default)]
pub(crate) struct PruneScratch {
    finite: Vec<(u16, u16, f64)>,
    finite_bi: Vec<usize>,
    active_b: Vec<u16>,
    best_cost: Vec<f64>,
    best_a: Vec<u16>,
    needed: Vec<bool>,
}

/// Dominance-prunes dense `mat` (`d_u * d_v`) with respect to `(t_u, t_v)` and
/// appends surviving `Entry`s to `out`.
///
/// When `mat` has at most 1 finite entry, `t_v` may be `None`; only `t_u`
/// reachability is checked to skip computing `T_y` for 1-entry arcs.
pub(crate) fn prune_local(mat: &[f64], d_u: usize, d_v: usize, t_u: &[f64], t_v: Option<&[f64]>, sc: &mut PruneScratch, out: &mut Vec<Entry>) {
    sc.finite.clear();
    for a in 0..d_u {
        let row = &mat[a * d_v..(a + 1) * d_v];
        for (b, &w) in row.iter().enumerate() {
            if w.is_finite() {
                sc.finite.push((a as u16, b as u16, w));
            }
        }
    }
    let t_v = match (sc.finite.len(), t_v) {
        (0, _) => return,
        (1, tv_opt) => {
            let (a, b, w) = sc.finite[0];
            if !(0..d_u).any(|p| t_u[p * d_u + a as usize].is_finite()) {
                return;
            }
            if let Some(tv) = tv_opt
                && !(0..d_v).any(|q| tv[b as usize * d_v + q].is_finite())
            {
                return;
            }
            out.push(Entry { a, b, w: w as f32 });
            return;
        }
        (_, Some(tv)) => tv,
        (_, None) => {
            debug_assert!(false, "t_v required when >= 2 finite entries");
            for &(a, b, w) in &sc.finite {
                if (0..d_u).any(|p| t_u[p * d_u + a as usize].is_finite()) {
                    out.push(Entry { a, b, w: w as f32 });
                }
            }
            return;
        }
    };
    // Identify active `b` columns.
    sc.active_b.clear();
    for &(_, b, _) in &sc.finite {
        if !sc.active_b.contains(&b) {
            sc.active_b.push(b);
        }
    }
    sc.active_b.sort_unstable();
    let nb = sc.active_b.len();
    sc.finite_bi.clear();
    sc.finite_bi.extend(sc.finite.iter().map(|&(_, b, _)| sc.active_b.binary_search(&b).unwrap()));

    // Step A: `best_cost[p * nb + bi] = min_a (t_u[p, a] + W[a, b])`.
    sc.best_cost.clear();
    sc.best_cost.resize(d_u * nb, f64::INFINITY);
    sc.best_a.clear();
    sc.best_a.resize(d_u * nb, u16::MAX);

    for p in 0..d_u {
        let tu_row = &t_u[p * d_u..(p + 1) * d_u];
        let bc_row = &mut sc.best_cost[p * nb..(p + 1) * nb];
        let ba_row = &mut sc.best_a[p * nb..(p + 1) * nb];
        for (&(a, _, w), &bi) in sc.finite.iter().zip(&sc.finite_bi) {
            let tu = tu_row[a as usize];
            if !tu.is_finite() {
                continue;
            }
            let c = tu + w;
            if c < bc_row[bi] {
                bc_row[bi] = c;
                ba_row[bi] = a;
            }
        }
    }

    // Step B: for each `(p, q)`, mark the winning `(a, b)` entry needed.
    sc.needed.clear();
    sc.needed.resize(d_u * d_v, false);
    for p in 0..d_u {
        let bc_row = &sc.best_cost[p * nb..(p + 1) * nb];
        let ba_row = &sc.best_a[p * nb..(p + 1) * nb];
        for q in 0..d_v {
            let mut best_tot = f64::INFINITY;
            let mut win_a = u16::MAX;
            let mut win_b = u16::MAX;
            for (bi, &b) in sc.active_b.iter().enumerate() {
                let bc = bc_row[bi];
                if !bc.is_finite() {
                    continue;
                }
                let tv = t_v[b as usize * d_v + q];
                if !tv.is_finite() {
                    continue;
                }
                let tot = bc + tv;
                if tot < best_tot {
                    best_tot = tot;
                    win_a = ba_row[bi];
                    win_b = b;
                }
            }
            if best_tot.is_finite() {
                sc.needed[win_a as usize * d_v + win_b as usize] = true;
            }
        }
    }

    for &(a, b, w) in &sc.finite {
        if sc.needed[a as usize * d_v + b as usize] {
            out.push(Entry { a, b, w: w as f32 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{Junctions, OrderParams, junction_hierarchy, junction_order};
    use super::super::io;
    use super::*;
    use crate::cost::Params;
    use crate::test_support::Network;

    #[test]
    fn customize_with_prep_is_bit_identical_to_customize_with() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-899_990_000, 380_010_000],
            [-899_980_000, 380_010_000],
        ]);
        for &(a, b) in &[(0, 1), (1, 2), (3, 4), (4, 5), (0, 3), (1, 4), (2, 5), (0, 4)] {
            net.edge(a, b);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::with_order(&h, order);
        let params = Params::builtin("safer", None).unwrap();
        let profile = Profile::of(&g, "safer", &params).unwrap();

        for perfect_prune in [false, true] {
            let a = customize_with(&g, &h, &down, &profile, perfect_prune, &|| false).unwrap();
            let b = customize_with_prep(&g, &h, &down, &profile, perfect_prune, &prep, &|| false).unwrap();
            assert_eq!(a.counts, b.counts);
            assert_eq!(a.up_node_first, b.up_node_first);
            assert_eq!(a.down_node_first, b.down_node_first);
            assert_eq!(a.up_arc_len, b.up_arc_len);
            assert_eq!(a.down_arc_len, b.down_arc_len);
            assert_eq!(a.up_ports, b.up_ports);
            assert_eq!(a.down_ports, b.down_ports);
            assert_eq!(
                a.up_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>(),
                b.up_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(
                a.down_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>(),
                b.down_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(a.up_long, b.up_long);
            assert_eq!(a.down_long, b.down_long);
            assert_eq!(a.up_wide, b.up_wide);
            assert_eq!(a.down_wide, b.down_wide);
            assert_eq!(a.loop_bits, b.loop_bits);
            assert_eq!(a.loop_nodes, b.loop_nodes);
            assert_eq!(a.loop_first, b.loop_first);
            assert_eq!(a.loop_entries, b.loop_entries);
        }
    }

    #[test]
    fn memory_vs_forced_disk_and_streaming_file_are_byte_identical() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-899_990_000, 380_010_000],
            [-899_980_000, 380_010_000],
            [-900_000_000, 380_020_000],
            [-899_990_000, 380_020_000],
            [-899_980_000, 380_020_000],
        ]);
        for &(a, b) in &[
            (0, 1),
            (1, 2),
            (3, 4),
            (4, 5),
            (6, 7),
            (7, 8),
            (0, 3),
            (1, 4),
            (2, 5),
            (3, 6),
            (4, 7),
            (5, 8),
            (0, 4),
            (4, 8),
        ] {
            net.edge(a, b);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 2,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order);
        let params = Params::builtin("safer", None).unwrap();
        let profile = Profile::of(&g, "safer", &params).unwrap();

        let dir = std::env::temp_dir().join(format!("sw-tt-stream-eq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fixed_meta = serde_json::json!({"seconds": null});
        for perfect_prune in [false, true] {
            let mem_c = customize_inner(
                &g,
                &h,
                &down,
                &profile,
                perfect_prune,
                Some(&prep),
                SpillMode::Memory,
                None,
                PlanConfig::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();
            let disk_c = customize_inner(
                &g,
                &h,
                &down,
                &profile,
                perfect_prune,
                Some(&prep),
                SpillMode::Disk,
                Some(&dir),
                PlanConfig::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();

            let p_mem = dir.join(format!("mem-{perfect_prune}.tt"));
            let p_disk = dir.join(format!("disk-{perfect_prune}.tt"));
            let p_stream = dir.join(format!("stream-{perfect_prune}.tt"));

            io::write(&p_mem, &g, &id, &profile, &mem_c, &fixed_meta).unwrap();
            io::write(&p_disk, &g, &id, &profile, &disk_c, &fixed_meta).unwrap();
            let report = customize_to_file_configured(
                &p_stream,
                &g,
                &h,
                &id,
                &profile,
                perfect_prune,
                &prep,
                &fixed_meta,
                SpillMode::Disk,
                &dir,
                PlanConfig::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();

            assert_eq!(report.counts, mem_c.counts);
            assert!(report.peak_spill_bytes > 0, "forced Disk mode must report non-zero peak spill bytes");
            let b_mem = std::fs::read(&p_mem).unwrap();
            let b_disk = std::fs::read(&p_disk).unwrap();
            let b_stream = std::fs::read(&p_stream).unwrap();
            assert_eq!(b_mem, b_disk, "Memory vs forced-Disk spill must be byte-identical (perfect={perfect_prune})");
            assert_eq!(
                b_mem, b_stream,
                "streaming SWTTCH01 writer must be byte-identical to io::write (perfect={perfect_prune})"
            );
            io::load_verified(
                &p_stream,
                &g,
                &id,
                Arc::clone(&h),
                Some(Arc::clone(&down)),
                Arc::new(std::sync::OnceLock::new()),
            )
            .unwrap();

            // Verify zero leaked spill directories or partial files!
            let leaked = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).any(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.contains(".sw-tt-spill-") || name.contains(".partial.")
            });
            assert!(!leaked, "no temp spill dirs or partial files may remain");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_test_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("sw-tt-adv-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn assert_no_leaks(dir: &Path) {
        let leaked: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".sw-tt-spill-") || n.contains(".partial."))
            .collect();
        assert!(leaked.is_empty(), "leaked temporary spill/partial files: {leaked:?}");
    }

    fn keep_static<T>(v: Vec<T>) -> &'static [T] {
        Box::leak(v.into_boxed_slice())
    }

    fn set_unit_bike(s: &mut crate::test_support::Street) {
        s.way.bike_speed_fwd = 3.6;
        s.way.bike_speed_bwd = 3.6;
        s.way.bike_priority = 1.0;
    }

    fn assert_route_matches_astar(g: &Graph, h: Arc<Hierarchy>, down: Arc<Down>, c: Customized, p: Params, sa: crate::search::Snap, sb: crate::search::Snap) {
        use super::super::{Outcome, TurnTable};
        use crate::search::Search;
        use std::sync::OnceLock;

        let tt = Arc::new(TurnTable::from_customized(h, down, Arc::new(OnceLock::new()), c));
        let m_base = Metric::lazy(g, p);
        let m_tt = m_base.clone().with_turn_table(Some(tt));
        let mut s_astar = Search::new(g);
        let mut s_tt = Search::new(g);
        let want = s_astar.route(g, &m_base, &sa, &sb).expect("A* must find route");
        let got = s_tt.route(g, &m_tt, &sa, &sb).expect("TT-CCH must find route");
        assert_eq!(s_tt.last_turn_table, Outcome::Used, "expected Outcome::Used with 0 UnpackFallback");
        let rel = (f64::from(got.weight) - f64::from(want.weight)).abs() / f64::from(want.weight).max(1.0);
        assert!(rel < 1e-4, "weight mismatch: tt={} vs astar={} (rel={rel})", got.weight, want.weight);
    }

    #[test]
    fn deep_20k_chain_runs_on_2mb_stack_without_overflow() {
        // Hazard #5: 20,004-node comb elimination tree (depth > 20,000, triggering
        // both iterative leaf chunking AND big single-child spine unrolling)
        // must complete cleanly on a 2 MiB OS thread stack.
        const N: usize = 20_004;
        let nodes: Vec<[i32; 2]> = (0..N).map(|i| [i as i32 * 50, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..(N - 1) as u32 {
            set_unit_bike(net.edge(i, i + 1));
        }
        let mut g = net.build();
        // Use exact power-of-two stretch weights (`1.0_f32` each) so summing
        // 20,000 sequential edges in a comb stays exact in f32 (`20,000 < 2^24`).
        let mut p_base = Params::builtin("direct", None).unwrap();
        p_base.distance_influence = 0.0;
        let probe = Metric::lazy(&g, p_base.clone());
        let per_m = probe.weight(0) / g.edge_len(0);
        let mut unit_len = 1.0 / per_m;
        g.set_v4_edge_len(keep_static(vec![unit_len; N - 1]));
        while Metric::lazy(&g, p_base.clone()).weight(0) > 1.0 {
            unit_len = unit_len.next_down();
            g.set_v4_edge_len(keep_static(vec![unit_len; N - 1]));
        }
        while Metric::lazy(&g, p_base.clone()).weight(0) < 1.0 {
            unit_len = unit_len.next_up();
            g.set_v4_edge_len(keep_static(vec![unit_len; N - 1]));
        }
        g.graph_id = crate::graph::compute_graph_id(&g);
        let g = Arc::new(g);
        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(N);
        order.push(0);
        order.push((N - 1) as u32);
        order.extend(2..(N - 2) as u32);
        order.push(1);
        order.push((N - 2) as u32);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let prep = Arc::new(TopologyPrep::with_order(&h, order));
        assert!(prep.supernodes().max_depth() >= 20_000, "expected depth >= 20,000");

        let g_t = Arc::clone(&g);
        let h_t = Arc::clone(&h);
        let d_t = Arc::clone(&down);
        let prep_t = Arc::clone(&prep);
        let handle = std::thread::Builder::new()
            .name("deep-20k-custom-2mb".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let dir = temp_test_dir("deep20k");
                let id = h_t.id();
                let p = p_base;
                let prof = Profile::of(&g_t, "direct", &p).unwrap();
                let pool = rayon::ThreadPoolBuilder::new().num_threads(2).stack_size(2 * 1024 * 1024).build().unwrap();
                for perfect_prune in [false, true] {
                    let tt_path = dir.join(format!("deep-{perfect_prune}.tt"));
                    let rep = pool
                        .install(|| {
                            customize_to_file_configured(
                                &tt_path,
                                &g_t,
                                &h_t,
                                &id,
                                &prof,
                                perfect_prune,
                                &prep_t,
                                &serde_json::json!({}),
                                SpillMode::Disk,
                                &dir,
                                PlanConfig::default(),
                                &|| false,
                            )
                        })
                        .unwrap()
                        .unwrap();
                    assert!(rep.file_bytes > 0);
                    let loaded = io::load_verified(
                        &tt_path,
                        &g_t,
                        &id,
                        Arc::clone(&h_t),
                        Some(Arc::clone(&d_t)),
                        Arc::new(std::sync::OnceLock::new()),
                    )
                    .unwrap();
                    // Verify top shortcut unpacks cleanly across all 20,000+ levels.
                    let m_base = Metric::lazy(&g_t, p.clone());
                    let m_tt = m_base.clone().with_turn_table(Some(loaded.table));
                    let sa = crate::test_support::at(&g_t, 0, 0.25);
                    let sb = crate::test_support::at(&g_t, (N - 2) as u32, 0.75);
                    let mut s_tt = crate::search::Search::new(&g_t);
                    let got = s_tt.route(&g_t, &m_tt, &sa, &sb).unwrap();
                    assert_eq!(s_tt.last_turn_table, super::super::Outcome::Used);
                    assert_eq!(got.des.len(), N - 1);
                    assert_no_leaks(&dir);
                }
                let _ = std::fs::remove_dir_all(&dir);
            })
            .unwrap();
        handle.join().expect("20k-deep chain must not overflow 2 MiB thread stack");
    }

    #[test]
    fn cancellation_leaves_zero_leaked_spill_files_across_all_phases() {
        let side = 10usize;
        let mut coords = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                coords.push([-900_000_000 + x as i32 * 10_000, 380_000_000 + y as i32 * 10_000]);
            }
        }
        let mut net = Network::new(&coords);
        for y in 0..side {
            for x in 0..side {
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    net.edge(v, v + 1);
                }
                if y + 1 < side {
                    net.edge(v, v + side as u32);
                }
            }
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order);
        let p = Params::builtin("safer", None).unwrap();
        let prof = Profile::of(&g, "safer", &p).unwrap();

        let dir = temp_test_dir("cancel");
        let cfg = PlanConfig {
            max_frontal_budget: 256 * 1024,
            par_min_tris: 16,
            big_frontal: 8,
            chunk_max_sns: 4,
            par_row_threshold: 8,
        };

        for limit in [0usize, 1, 2, 5, 15, 40] {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let dst = dir.join(format!("cancelled-{limit}.tt"));
            let res = customize_to_file_configured(
                &dst,
                &g,
                &h,
                &id,
                &prof,
                true,
                &prep,
                &serde_json::json!({}),
                SpillMode::Disk,
                &dir,
                cfg,
                &|| calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= limit,
            )
            .unwrap();
            if res.is_none() {
                assert!(!dst.exists(), "cancelled run must not publish destination file");
            }
            assert_no_leaks(&dir);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn determinism_1_2_4_8_threads_and_low_budget_row_parallelism() {
        let side = 10usize;
        let mut coords = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                coords.push([-900_000_000 + x as i32 * 8_000, 380_000_000 + y as i32 * 8_000]);
            }
        }
        let mut net = Network::new(&coords);
        for y in 0..side {
            for x in 0..side {
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    net.edge(v, v + 1);
                }
                if y + 1 < side {
                    net.edge(v, v + side as u32);
                }
                if x + 1 < side && y + 1 < side && (x + y) % 3 == 0 {
                    net.edge(v, v + side as u32 + 1);
                }
            }
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order);
        let p = Params::builtin("safer", None).unwrap();
        let prof = Profile::of(&g, "safer", &p).unwrap();

        let dir = temp_test_dir("det-budget");
        let fixed_meta = serde_json::json!({"seconds": null});

        for perfect_prune in [false, true] {
            let run_once = |threads: usize, mode: SpillMode, cfg: PlanConfig, tag: &str| -> Vec<u8> {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let dst = dir.join(format!("{tag}-{perfect_prune}.tt"));
                pool.install(|| customize_to_file_configured(&dst, &g, &h, &id, &prof, perfect_prune, &prep, &fixed_meta, mode, &dir, cfg, &|| false))
                    .unwrap()
                    .unwrap();
                assert_no_leaks(&dir);
                std::fs::read(&dst).unwrap()
            };

            let b1 = run_once(1, SpillMode::Memory, PlanConfig::default(), "t1-mem");
            let low_budget = PlanConfig {
                max_frontal_budget: 64 * 1024, // 64 KiB cap exercises throttled top-level + row parallelism
                par_min_tris: 16,
                big_frontal: 8,
                chunk_max_sns: 8,
                par_row_threshold: 4,
            };
            for threads in [1usize, 2, 4, 8] {
                let bd = run_once(threads, SpillMode::Disk, PlanConfig::default(), &format!("t{threads}-disk"));
                assert_eq!(b1, bd, "disk output must be bit-identical at {threads} threads (perfect={perfect_prune})");
                let bl = run_once(threads, SpillMode::Disk, low_budget, &format!("t{threads}-low"));
                assert_eq!(
                    b1, bl,
                    "low-budget row-parallel output must be bit-identical at {threads} threads (perfect={perfect_prune})"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adversarial_hazards_du_lt_2_direct_tie_zero_cycle_f32_loop_and_intra_supernode_pins() {
        use crate::kinds::N_TURN_BAN;
        use crate::test_support::at;

        // ------------------------------------------------------------------
        // A. Hazard #3 (`du == 0` P-turn loop pinning + `du == 1` shortcut pinning)
        //    AND Hazard #1 (zero-weight self-loop + P-turn excursion).
        // ------------------------------------------------------------------
        {
            // Node 1 is top-ranked (du == 0) with a banned direct turn (0->1->2)
            // bypassed via lower nodes 3->4->5->1 (where node 4 has du >= 2 and
            // a higher shortcut through 5->3 would dominate if unpinned).
            let mut net = Network::new(&[
                [-900_010_000, 380_000_000], // 0: W
                [-900_000_000, 380_000_000], // 1: Center (rank 6, du == 0!)
                [-900_000_000, 380_010_000], // 2: N (rank 5, du == 1!)
                [-899_990_000, 380_000_000], // 3: E
                [-899_990_000, 379_990_000], // 4: SE
                [-900_000_000, 379_990_000], // 5: S
                [-899_980_000, 379_995_000], // 6: Detour node creating upper bypass for 4
            ]);
            for &(u, v) in &[(0, 1), (1, 2), (1, 3), (3, 4), (4, 5), (5, 1), (3, 6), (6, 5), (0, 2)] {
                set_unit_bike(net.edge(u, v));
            }
            // Add a zero-weight self-loop at node 4 to verify `(cost, hops)` Dijkstra
            // terminates cleanly on 0-weight loops without cycling.
            {
                let n4 = net.nodes[4];
                let sl = net.edge(4, 4);
                set_unit_bike(sl);
                sl.shape = vec![n4, [-899_988_000, 379_990_000], [-899_988_000, 379_988_000], n4];
            }
            let mut g = net.build();
            let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
            lens[8] = 500_000.0; // e8 (0-2) slow so 0->1->(P-turn)->2 wins!
            lens[9] = 0.0; // zero-weight self-loop at node 4!
            g.set_v4_edge_len(keep_static(lens));
            let mut flags = g.node_flags.to_vec();
            flags[1] |= u32::from(N_TURN_BAN);
            g.node_flags = keep_static(flags);
            g.turn_bans = keep_static(vec![[0, 2]]);
            g.graph_id = crate::graph::compute_graph_id(&g);

            let j = Junctions::of(&g);
            // Node 1 has rank 6 (du == 0), node 2 has rank 5 (du == 1 -> only up neighbor is 1!).
            let order = vec![4u32, 6, 3, 5, 0, 2, 1];
            let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
            assert_eq!(h.up(h.rank[1]).len(), 0, "node 1 must have du == 0");
            assert_eq!(h.up(h.rank[2]).len(), 1, "node 2 must have du == 1");
            let down = Arc::new(h.down());
            let mut p = Params::builtin("direct", None).unwrap();
            p.distance_influence = 0.0;
            let prof = Profile::of(&g, "direct", &p).unwrap();
            let c = customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
            assert!(!c.loop_entries.is_empty(), "expected du==0 P-turn loop entry at node 1");
            assert_route_matches_astar(&g, h, down, c, p, at(&g, 0, 0.2), at(&g, 1, 0.8));
        }

        // ------------------------------------------------------------------
        // B. Hazard #2 (Direct stretch vs lower-triangle tie -> WIT_DIRECT)
        //    AND Hazard #4 (non-dyadic f32 LoopEntry.w re-applied before Schur)
        //    AND Intra-supernode pinning (`s_i < s_j` inside a K5 supernode).
        // ------------------------------------------------------------------
        {
            // Complete K5 on nodes 0..5 plus feeders 5->0 and 4->6:
            // nodes 0..5 contract in order 0,1,2,3,4 forming ONE contiguous supernode
            // of width 5 (testing intra-supernode `own_pins` for both shortcuts and loops!).
            let mut net = Network::new(&[
                [-900_020_000, 380_000_000], // 0
                [-900_010_000, 380_005_000], // 1
                [-900_000_000, 380_000_000], // 2
                [-899_990_000, 380_005_000], // 3
                [-899_980_000, 380_000_000], // 4
                [-900_030_000, 380_000_000], // 5: feeder into 0
                [-899_970_000, 380_000_000], // 6: exit out of 4
            ]);
            // K5 edges among 0..5 (10 edges), plus feeders (5,0) and (4,6), plus a self-loop at node 1.
            let mut edge_pairs = Vec::new();
            for u in 0..5u32 {
                for v in (u + 1)..5u32 {
                    set_unit_bike(net.edge(u, v));
                    edge_pairs.push((u, v));
                }
            }
            set_unit_bike(net.edge(5, 0));
            set_unit_bike(net.edge(4, 6));
            {
                // Self-loop at node 1 with non-dyadic length (e.g. 3.3333333 m) so f64->f32 rounds.
                let n1 = net.nodes[1];
                let sl = net.edge(1, 1);
                set_unit_bike(sl);
                sl.shape = vec![n1, [-900_010_000, 380_009_000], [-900_006_000, 380_009_000], n1];
            }
            let mut g = net.build();
            let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
            // Make (0, 2) equal to (0, 1) + (1, 2) to force a direct-stretch vs lower-triangle tie!
            let idx_01 = edge_pairs.iter().position(|&p| p == (0, 1)).unwrap();
            let idx_12 = edge_pairs.iter().position(|&p| p == (1, 2)).unwrap();
            let idx_02 = edge_pairs.iter().position(|&p| p == (0, 2)).unwrap();
            lens[idx_01] = 100.0;
            lens[idx_12] = 100.0;
            lens[idx_02] = 200.0;
            // Make self-loop at node 1 tiny & non-dyadic (beats steep turns at node 1).
            let sl_idx = g.n_edges() - 1;
            lens[sl_idx] = 3.333_333_3;
            g.set_v4_edge_len(keep_static(lens));
            g.graph_id = crate::graph::compute_graph_id(&g);

            let j = Junctions::of(&g);
            let order = vec![5u32, 6, 0, 1, 2, 3, 4];
            let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
            let prep = TopologyPrep::with_order(&h, order);
            let sn = prep.supernodes();
            assert!(
                (0..sn.n_supernodes() as u32).any(|s| sn.width(s) >= 4),
                "expected a multi-rank K5 supernode exercising intra-supernode own_pins"
            );
            let down = Arc::new(h.down());
            let mut p = Params::builtin("direct", None).unwrap();
            p.distance_influence = 0.0;
            p.turns = true;
            p.left = 45.0;
            p.right = 45.0;
            p.u_turn = 100.0;
            let prof = Profile::of(&g, "direct", &p).unwrap();

            for perfect_prune in [false, true] {
                let c = customize_with_prep(&g, &h, &down, &prof, perfect_prune, &prep, &|| false).unwrap();
                let tt = Arc::new(super::super::TurnTable::from_customized(
                    Arc::clone(&h),
                    Arc::clone(&down),
                    Arc::new(std::sync::OnceLock::new()),
                    c,
                ));
                let m_base = Metric::lazy(&g, p.clone());
                let m_tt = m_base.clone().with_turn_table(Some(tt));
                let mut s_astar = crate::search::Search::new(&g);
                let mut s_tt = crate::search::Search::new(&g);
                for e_a in 0..g.n_edges() as u32 {
                    for e_b in 0..g.n_edges() as u32 {
                        if e_a == e_b {
                            continue;
                        }
                        let sa = at(&g, e_a, 0.3);
                        let sb = at(&g, e_b, 0.7);
                        let want = s_astar.route(&g, &m_base, &sa, &sb).expect("A* must find route");
                        let got = s_tt.route(&g, &m_tt, &sa, &sb).expect("TT-CCH must find route");
                        assert_eq!(s_tt.last_turn_table, super::super::Outcome::Used);
                        let rel = (f64::from(got.weight) - f64::from(want.weight)).abs() / f64::from(want.weight).max(1.0);
                        assert!(rel < 1e-4, "weight mismatch on ({e_a}->{e_b}): tt={} vs astar={}", got.weight, want.weight);
                    }
                }
            }
        }

        // ------------------------------------------------------------------
        // C. Transitive multi-level witness chain (`z0 < z1 < x < y`) AND
        //    `du == 1` node owning a non-direct shortcut whose lower witness
        //    `z1` (`du >= 2`) would be pruned by a higher bypass `w` unless
        //    pinned from the `du == 1` fast path!
        // ------------------------------------------------------------------
        {
            // Nodes: 0: s_in, 1: x (du == 1, up=[y]), 2: z0, 3: z1 (du >= 2), 4: y (du == 0), 5: t_out, 6: w (bypass for x->z1)
            // Chain: x -> z0 (5.002) -> z1 (5.001) -> y (100_000.0) = 100_010.003_f64 -> rounds to 100_010.0_f32!
            // Bypass: x -> w (5.0) -> z1 (5.0) = 10.0_f64 strictly beats x -> z0 -> z1 (10.003_f64)!
            // Order: s_in(0), t_out(1), z0(2), z1(3), w(4), x(5), y(6)
            // -> x has rank 5 (`du == 1`, up = [6=y]!), wait: for w to be > z1 and < x?
            // Put w at rank 6 (y at rank 5, x at rank 4? No, to make x have du == 1, x MUST have only 1 higher neighbor!).
            // Put w at rank 6 (`du=0`), y at rank 5 (`up=[w]` -> `du=1`!), x at rank 4 (`up=[y, w]` -> `du=2`).
            // Even better: y has `du == 1` (`up=[w]`), and non-direct shortcut `y -> w` goes through `z1` (`z1 < y < w`),
            // while `z1 -> w` goes through `z0` (`z0 < z1 < w`)!
            let mut net = Network::new(&[
                [-900_030_000, 380_000_000], // 0: s_in
                [-900_020_000, 380_000_000], // 1: y (rank 5, du == 1 -> up=[w]!)
                [-900_010_000, 380_000_000], // 2: z1 (rank 3, du >= 2)
                [-900_000_000, 380_000_000], // 3: z0 (rank 2, du >= 2)
                [-899_990_000, 380_000_000], // 4: w (rank 6, du == 0)
                [-899_980_000, 380_000_000], // 5: t_out
                [-900_015_000, 380_000_300], // 6: hi (rank 4, creates upper bypass y -> hi -> z1!)
            ]);
            set_unit_bike(net.edge(0, 1)); // e0: s_in - y
            set_unit_bike(net.edge(1, 2)); // e1: y - z1 (10.003)
            set_unit_bike(net.edge(2, 3)); // e2: z1 - z0 (50_000.0)
            set_unit_bike(net.edge(3, 4)); // e3: z0 - w (50_000.0)
            set_unit_bike(net.edge(4, 5)); // e4: w - t_out
            set_unit_bike(net.edge(1, 6)); // e5: y - hi (5.0)
            set_unit_bike(net.edge(6, 2)); // e6: hi - z1 (5.0)
            let mut g = net.build();
            let probe = Metric::lazy(&g, {
                let mut p = Params::builtin("direct", None).unwrap();
                p.distance_influence = 0.0;
                p
            });
            let per_m = probe.weight(2) / g.edge_len(1);
            let lens = vec![
                1.0 / per_m,
                10.003 / per_m,
                50_000.0 / per_m,
                50_000.0 / per_m,
                1.0 / per_m,
                5.0 / per_m,
                5.0 / per_m,
            ];
            g.set_v4_edge_len(keep_static(lens));
            g.graph_id = crate::graph::compute_graph_id(&g);

            let j = Junctions::of(&g);
            // Order: s_in(0), t_out(1), z0(2), z1(3), hi(4), y(5), w(6).
            // Check: y(rank 5) has ONLY w(rank 6) above it -> `du(y) == 1`!
            // Shortcut y -> w (through z1, which itself unpacks z1 -> z0 -> w!) is owned by a `du == 1` node!
            let order = vec![0u32, 5, 3, 2, 6, 1, 4];
            let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
            assert_eq!(h.up(h.rank[1]).len(), 1, "y must have du == 1");
            assert!(h.up(h.rank[2]).len() >= 2, "z1 must have du >= 2");
            let down = Arc::new(h.down());
            let mut p = Params::builtin("direct", None).unwrap();
            p.distance_influence = 0.0;
            let prof = Profile::of(&g, "direct", &p).unwrap();
            let c = customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
            assert_route_matches_astar(&g, h, down, c, p, at(&g, 0, 0.5), at(&g, 4, 0.5));
        }
    }

    #[test]
    fn deep_4k_comb_with_pendants_on_2mb_stack() {
        // Regression test for spines where every big node has 1 heavy spine child
        // PLUS a light pendant sibling (or 2 big children with sequential fallback).
        // Must complete cleanly on an explicit 2 MiB OS thread stack + 2 MiB Rayon
        // pool with `perfect_prune = true` and forced `SpillMode::Disk`.
        const CHAIN: usize = 4_100;
        let n_pendants = CHAIN - 5; // attached at chain nodes 3..(CHAIN - 2)
        let total_nodes = CHAIN + 2 * n_pendants;
        let mut nodes: Vec<[i32; 2]> = Vec::with_capacity(total_nodes);
        for i in 0..CHAIN {
            nodes.push([i as i32 * 100, 0]);
        }
        for i in 3..(CHAIN - 2) {
            nodes.push([i as i32 * 100 - 20, 100]); // a_i
            nodes.push([i as i32 * 100 + 20, 100]); // b_i
        }
        let mut net = Network::new(&nodes);
        for i in 0..(CHAIN - 1) as u32 {
            set_unit_bike(net.edge(i, i + 1));
        }
        for k in 0..n_pendants {
            let i = (3 + k) as u32;
            let a = (CHAIN + 2 * k) as u32;
            let b = a + 1;
            set_unit_bike(net.edge(i, a));
            set_unit_bike(net.edge(a, b));
            set_unit_bike(net.edge(b, i));
        }
        let mut g = net.build();
        let mut p_base = Params::builtin("direct", None).unwrap();
        p_base.distance_influence = 0.0;
        let probe = Metric::lazy(&g, p_base.clone());
        let per_m = probe.weight(0) / g.edge_len(0);
        let mut unit_len = 1.0 / per_m;
        let n_edges = g.n_edges();
        g.set_v4_edge_len(keep_static(vec![unit_len; n_edges]));
        while Metric::lazy(&g, p_base.clone()).weight(0) > 1.0 {
            unit_len = unit_len.next_down();
            g.set_v4_edge_len(keep_static(vec![unit_len; n_edges]));
        }
        while Metric::lazy(&g, p_base.clone()).weight(0) < 1.0 {
            unit_len = unit_len.next_up();
            g.set_v4_edge_len(keep_static(vec![unit_len; n_edges]));
        }
        // Keep pendant triangle edges slightly heavier than chain unit edges so
        // shortest path along the chain stays exact while still exercising
        // pendant elimination and loop excursions at every spine node.
        let mut lens = vec![unit_len; n_edges];
        for l in &mut lens[(CHAIN - 1)..] {
            *l = unit_len * 4.0;
        }
        g.set_v4_edge_len(keep_static(lens));
        g.graph_id = crate::graph::compute_graph_id(&g);
        let g = Arc::new(g);
        let j = Junctions::of(&g);

        // Contraction order:
        // - chain endpoints 0 and CHAIN-1
        // - every pendant pair (a_i, b_i) -> 2-rank leaf supernode with subtree_tris == 16
        // - chain interior 2..(CHAIN-2) -> comb spine where each i >= 3 has 2 children
        //   [sn(i-1), sn(a_i..=b_i)]
        // - top anchors 1 and CHAIN-2
        let mut order: Vec<u32> = Vec::with_capacity(total_nodes);
        order.push(0);
        order.push((CHAIN - 1) as u32);
        for k in 0..n_pendants {
            let a = (CHAIN + 2 * k) as u32;
            order.push(a);
            order.push(a + 1);
        }
        order.extend(2..(CHAIN - 2) as u32);
        order.push(1);
        order.push((CHAIN - 2) as u32);

        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let prep = Arc::new(TopologyPrep::with_order(&h, order));
        let sn = prep.supernodes();

        // Mode 1: single-heavy-child + light pendant sibling unrolling.
        let cfg_unroll = PlanConfig {
            par_min_tris: 64,
            ..PlanConfig::default()
        };
        let plan_unroll = ChunkPlan::build(&g, &h, &prep.junction, sn, true, cfg_unroll);
        let unroll_nodes = (0..sn.n_supernodes() as u32)
            .filter(|&s| {
                if !plan_unroll.is_big(s) {
                    return false;
                }
                let ch = sn.children(s);
                ch.len() == 2 && ch.partition_point(|&c| plan_unroll.is_big(c)) == 1
            })
            .count();
        assert!(
            unroll_nodes > 3_500,
            "expected > 3,500 big spine nodes with 1 heavy + 1 light pendant child, got {unroll_nodes}"
        );

        // Mode 2: both children big + tiny budget forcing sequential fallback
        // to hit `par_depth == MAX_PAR_DEPTH` backstop cleanly.
        let cfg_backstop = PlanConfig {
            par_min_tris: 16,
            max_frontal_budget: 1,
            ..PlanConfig::default()
        };
        let plan_backstop = ChunkPlan::build(&g, &h, &prep.junction, sn, true, cfg_backstop);
        let backstop_nodes = (0..sn.n_supernodes() as u32)
            .filter(|&s| {
                if !plan_backstop.is_big(s) {
                    return false;
                }
                let ch = sn.children(s);
                ch.len() == 2 && ch.partition_point(|&c| plan_backstop.is_big(c)) == 2
            })
            .count();
        assert!(
            backstop_nodes > 3_500,
            "expected > 3,500 big spine nodes with 2 big children for sequential fallback test, got {backstop_nodes}"
        );

        let g_t = Arc::clone(&g);
        let h_t = Arc::clone(&h);
        let d_t = Arc::clone(&down);
        let prep_t = Arc::clone(&prep);
        let handle = std::thread::Builder::new()
            .name("comb-pendants-2mb".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let dir = temp_test_dir("comb-pendants");
                let id = h_t.id();
                let prof = Profile::of(&g_t, "direct", &p_base).unwrap();
                let pool = rayon::ThreadPoolBuilder::new().num_threads(2).stack_size(2 * 1024 * 1024).build().unwrap();
                let m_base = Metric::lazy(&g_t, p_base.clone());
                let sa = crate::test_support::at(&g_t, 0, 0.25);
                let sb = crate::test_support::at(&g_t, (CHAIN - 2) as u32, 0.75);
                let mut s_astar = crate::search::Search::new(&g_t);
                let want = s_astar.route(&g_t, &m_base, &sa, &sb).expect("A* must find route");

                for (tag, cfg) in [("unroll", cfg_unroll), ("backstop", cfg_backstop)] {
                    let tt_path = dir.join(format!("comb-{tag}.tt"));
                    let rep = pool
                        .install(|| {
                            customize_to_file_configured(
                                &tt_path,
                                &g_t,
                                &h_t,
                                &id,
                                &prof,
                                true,
                                &prep_t,
                                &serde_json::json!({}),
                                SpillMode::Disk,
                                &dir,
                                cfg,
                                &|| false,
                            )
                        })
                        .unwrap()
                        .unwrap();
                    assert!(rep.file_bytes > 0);
                    assert!(rep.peak_spill_bytes > 0);
                    let loaded = io::load_verified(
                        &tt_path,
                        &g_t,
                        &id,
                        Arc::clone(&h_t),
                        Some(Arc::clone(&d_t)),
                        Arc::new(std::sync::OnceLock::new()),
                    )
                    .unwrap();
                    let m_tt = m_base.clone().with_turn_table(Some(loaded.table));
                    let mut s_tt = crate::search::Search::new(&g_t);
                    let got = s_tt.route(&g_t, &m_tt, &sa, &sb).expect("TT-CCH must find route");
                    assert_eq!(s_tt.last_turn_table, super::super::Outcome::Used);
                    assert_eq!(got.des.len(), CHAIN - 1);
                    let rel = (f64::from(got.weight) - f64::from(want.weight)).abs() / f64::from(want.weight).max(1.0);
                    assert!(rel < 1e-4, "{tag}: weight mismatch tt={} vs astar={}", got.weight, want.weight);
                    assert_no_leaks(&dir);
                }
                let _ = std::fs::remove_dir_all(&dir);
            })
            .unwrap();
        handle.join().expect("4k comb-with-pendants must not overflow 2 MiB stack");
    }

    #[test]
    fn forced_disk_streaming_exercises_wide_port_and_long_arc() {
        use crate::kinds::N_TURN_BAN;
        use crate::test_support::at;

        // 17 parallel spokes u <-> z and 17 parallel spokes z <-> v, plus 17
        // feeders at u and 17 exits at v, with turn bans coupling feeder_i ->
        // spoke_i at u and spoke_j -> exit_j at v. Contracting z before u and v
        // yields 17 * 17 = 289 surviving entries (>= LONG_ARC = 255) on BOTH
        // upward u -> v and downward v -> u, with port indices >= 16 exercising
        // WIDE_PORT in both directions.
        const K: usize = 17;
        let z = 0u32;
        let u = 1u32;
        let v = 2u32;
        let mut nodes = vec![[0, 0], [-10_000, 0], [10_000, 0]];
        for i in 0..K {
            nodes.push([-20_000, (i as i32 - 8) * 1_000]); // feeder f_i
        }
        for j in 0..K {
            nodes.push([20_000, (j as i32 - 8) * 1_000]); // exit e_j
        }
        let mut net = Network::new(&nodes);
        // Edges 0..K: u <-> z
        for i in 0..K {
            let s = net.edge(u, z);
            set_unit_bike(s);
            s.shape = vec![nodes[u as usize], [-5_000, (i as i32 - 8) * 200], nodes[z as usize]];
        }
        // Edges K..2*K: z <-> v
        for j in 0..K {
            let s = net.edge(z, v);
            set_unit_bike(s);
            s.shape = vec![nodes[z as usize], [5_000, (j as i32 - 8) * 200], nodes[v as usize]];
        }
        // Edges 2*K..3*K: f_i <-> u
        for i in 0..K {
            let fi = 3 + i as u32;
            set_unit_bike(net.edge(fi, u));
        }
        // Edges 3*K..4*K: v <-> e_j
        for j in 0..K {
            let ej = 3 + (K + j) as u32;
            set_unit_bike(net.edge(v, ej));
        }

        let mut g = net.build();
        // Give each spoke a distinct weight so no ties collapse ambiguity.
        let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
        for i in 0..K {
            lens[i] = 100.0 + i as f32 * 3.0;
            lens[K + i] = 100.0 + i as f32 * 5.0;
        }
        g.set_v4_edge_len(keep_static(lens));

        // Turn bans at u and v: couple feeder_i <-> spoke_i at u and spoke_j <-> exit_j at v.
        let mut flags = g.node_flags.to_vec();
        flags[u as usize] |= u32::from(N_TURN_BAN);
        flags[v as usize] |= u32::from(N_TURN_BAN);
        g.node_flags = keep_static(flags);

        let mut bans: Vec<[u32; 2]> = Vec::new();
        let u_outs = g.out_arcs(u).to_vec();
        for i in 0..K {
            let fi_in = 2 * (2 * K + i) as u32; // f_i -> u
            let fi_out = fi_in ^ 1; // u -> f_i
            let sp_out = 2 * i as u32; // u -> z
            let sp_in = sp_out ^ 1; // z -> u
            for &out_de in &u_outs {
                if out_de != sp_out {
                    bans.push([fi_in, out_de]);
                }
                if out_de != fi_out {
                    bans.push([sp_in, out_de]);
                }
            }
        }
        let v_outs = g.out_arcs(v).to_vec();
        for j in 0..K {
            let sp_in = 2 * (K + j) as u32; // z -> v
            let sp_out = sp_in ^ 1; // v -> z
            let ej_out = 2 * (3 * K + j) as u32; // v -> e_j
            let ej_in = ej_out ^ 1; // e_j -> v
            for &out_de in &v_outs {
                if out_de != ej_out {
                    bans.push([sp_in, out_de]);
                }
                if out_de != sp_out {
                    bans.push([ej_in, out_de]);
                }
            }
        }
        bans.sort_unstable();
        bans.dedup();
        g.turn_bans = keep_static(bans);
        g.graph_id = crate::graph::compute_graph_id(&g);

        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(nodes.len());
        order.extend(3..nodes.len() as u32);
        order.push(z);
        order.push(u);
        order.push(v);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order);
        let mut p = Params::builtin("direct", None).unwrap();
        p.distance_influence = 0.0;
        let prof = Profile::of(&g, "direct", &p).unwrap();

        let dir = temp_test_dir("wide-long");
        let fixed_meta = serde_json::json!({"seconds": null});
        let p_disk = dir.join("disk.tt");
        let p_mem = dir.join("mem.tt");
        let p_inmem = dir.join("inmem.tt");
        let rep_disk = customize_to_file_configured(
            &p_disk,
            &g,
            &h,
            &id,
            &prof,
            true,
            &prep,
            &fixed_meta,
            SpillMode::Disk,
            &dir,
            PlanConfig::default(),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let rep_mem = customize_to_file_configured(
            &p_mem,
            &g,
            &h,
            &id,
            &prof,
            true,
            &prep,
            &fixed_meta,
            SpillMode::Memory,
            &dir,
            PlanConfig::default(),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let c_inmem = customize_inner(&g, &h, &down, &prof, true, Some(&prep), SpillMode::Memory, None, PlanConfig::default(), &|| {
            false
        })
        .unwrap()
        .unwrap();
        io::write(&p_inmem, &g, &id, &prof, &c_inmem, &fixed_meta).unwrap();

        assert!(rep_disk.counts.long_arcs >= 2, "expected >= 2 LONG_ARC dirs, got {}", rep_disk.counts.long_arcs);
        assert!(
            rep_disk.counts.wide_ports >= 64,
            "expected >= 64 WIDE_PORT entries, got {}",
            rep_disk.counts.wide_ports
        );
        assert!(rep_disk.peak_spill_bytes > 0, "expected forced Disk spill bytes > 0");
        assert_eq!(rep_disk.counts, rep_mem.counts);
        assert_eq!(rep_disk.counts, c_inmem.counts);
        let b_disk = std::fs::read(&p_disk).unwrap();
        assert_eq!(b_disk, std::fs::read(&p_mem).unwrap());
        assert_eq!(b_disk, std::fs::read(&p_inmem).unwrap());
        assert_no_leaks(&dir);

        let loaded = io::load_verified(&p_disk, &g, &id, Arc::clone(&h), Some(Arc::clone(&down)), Arc::new(std::sync::OnceLock::new())).unwrap();
        let m_base = Metric::lazy(&g, p);
        let m_tt = m_base.clone().with_turn_table(Some(loaded.table));
        let mut s_astar = crate::search::Search::new(&g);
        let mut s_tt = crate::search::Search::new(&g);
        // Verify routes hitting low, boundary (15), and WIDE_PORT (16) ports in both directions.
        for i in [0usize, 7, 15, 16] {
            for j in [0usize, 8, 15, 16] {
                let fe = (2 * K + i) as u32;
                let ee = (3 * K + j) as u32;
                for (sa, sb) in [(at(&g, fe, 0.3), at(&g, ee, 0.7)), (at(&g, ee, 0.3), at(&g, fe, 0.7))] {
                    let want = s_astar.route(&g, &m_base, &sa, &sb).expect("A* must find route");
                    let got = s_tt.route(&g, &m_tt, &sa, &sb).expect("TT-CCH must find route");
                    assert_eq!(s_tt.last_turn_table, super::super::Outcome::Used);
                    let rel = (f64::from(got.weight) - f64::from(want.weight)).abs() / f64::from(want.weight).max(1.0);
                    assert!(rel < 1e-4, "mismatch ({i},{j}): tt={} vs astar={}", got.weight, want.weight);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn customize_to_file_with_options_reuses_order_and_matches_with_prep_byte_for_byte() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-899_990_000, 380_010_000],
            [-899_980_000, 380_010_000],
        ]);
        for &(a, b) in &[(0, 1), (1, 2), (3, 4), (4, 5), (0, 3), (1, 4), (2, 5), (0, 4)] {
            net.edge(a, b);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order.clone());
        let params = Params::builtin("safer", None).unwrap();
        let profile = Profile::of(&g, "safer", &params).unwrap();
        let dir = temp_test_dir("stream-opts");
        let fixed_meta = serde_json::json!({"seconds": null});

        let p_prep = dir.join("prep.tt");
        let p_opts = dir.join("opts.tt");
        let r_prep = customize_to_file_with_prep(&p_prep, &g, &h, &id, &profile, true, &prep, &fixed_meta, Some(&dir), &|| false)
            .unwrap()
            .unwrap();
        let opts = StreamOptions {
            frontal_budget_bytes: 64 << 20,
            spill_parent: Some(&dir),
            existing_order: Some(&order),
            perfect_prune: true,
            format: TtFormat::V1,
            finalize_meta: None,
            cancel: None,
        };
        let r_opts = customize_to_file_with_options(&p_opts, &g, &h, &id, &profile, &opts, &fixed_meta, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(r_prep.counts, r_opts.counts);
        assert_eq!(std::fs::read(&p_prep).unwrap(), std::fs::read(&p_opts).unwrap());
        assert_no_leaks(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swttch02_streaming_memory_disk_determinism_cancellation_and_edge_hot_mins() {
        use crate::kinds::N_TURN_BAN;

        // 10x10 grid with chords, a turn ban, and a self-loop so V2 exercises
        // shortcuts, WIT_DIRECT, loops, loop_wits, du==0, du==1, and hot+cold records.
        let side = 10usize;
        let mut coords = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                coords.push([-900_000_000 + x as i32 * 8_000, 380_000_000 + y as i32 * 8_000]);
            }
        }
        let mut net = Network::new(&coords);
        for y in 0..side {
            for x in 0..side {
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    net.edge(v, v + 1);
                }
                if y + 1 < side {
                    net.edge(v, v + side as u32);
                }
                if x + 1 < side && y + 1 < side && (x + y) % 3 == 0 {
                    net.edge(v, v + side as u32 + 1);
                }
            }
        }
        // Self-loop at center node (5, 5) = 55.
        let c55 = coords[55];
        let sl = net.edge(55, 55);
        sl.shape = vec![c55, [c55[0] + 1_500, c55[1]], [c55[0] + 1_500, c55[1] + 1_500], c55];
        let mut g = net.build();
        let outs_44 = g.out_arcs(44).to_vec();
        if outs_44.len() >= 2 {
            let mut flags = g.node_flags.to_vec();
            flags[44] |= u32::from(N_TURN_BAN);
            g.node_flags = keep_static(flags);
            g.turn_bans = keep_static(vec![[outs_44[0] ^ 1, outs_44[1]]]);
            g.graph_id = crate::graph::compute_graph_id(&g);
        }

        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order.clone());
        let p = Params::builtin("safer", None).unwrap();
        let prof = Profile::of(&g, "safer", &p).unwrap();

        let dir = temp_test_dir("v2-stream");
        let fixed_meta = serde_json::json!({"seconds": null});

        // 1. Memory vs Disk & 1/2/4/8-thread determinism across perfect_prune in [false, true]
        //    and hot_min in [1 (all hot), 4 (mixed), 10_000 (all cold)].
        for hot_min in [1u32, 4, 10_000] {
            let fmt = TtFormat::V2 { hot_min };
            for perfect_prune in [false, true] {
                let run_v2 = |threads: usize, mode: SpillMode, tag: &str| -> (WriteReport, Vec<u8>, std::path::PathBuf) {
                    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                    let dst = dir.join(format!("v2-hm{hot_min}-pp{perfect_prune}-{tag}.tt"));
                    let rep = pool
                        .install(|| {
                            customize_to_file_configured_format(
                                &dst,
                                &g,
                                &h,
                                &id,
                                &prof,
                                perfect_prune,
                                fmt.clone(),
                                &prep,
                                &fixed_meta,
                                mode,
                                &dir,
                                PlanConfig::default(),
                                &|| false,
                            )
                        })
                        .unwrap()
                        .unwrap();
                    assert_no_leaks(&dir);
                    let bytes = std::fs::read(&dst).unwrap();
                    (rep, bytes, dst)
                };

                let (r_mem, b_mem, p_mem) = run_v2(1, SpillMode::Memory, "t1-mem");
                assert_eq!(r_mem.format, 2);
                assert_eq!(r_mem.file_bytes, b_mem.len() as u64);
                if hot_min == 1 {
                    assert_eq!(r_mem.hot_count as usize, h.n_states());
                    assert!(r_mem.hot_bytes > 0 && (r_mem.hot_bytes & 4095) == 0);
                } else if hot_min == 10_000 {
                    assert_eq!(r_mem.hot_count, 0);
                    assert_eq!(r_mem.hot_raw_bytes, 0);
                    assert_eq!(r_mem.hot_bytes, 0);
                } else {
                    assert!(r_mem.hot_count > 0 && (r_mem.hot_count as usize) < h.n_states());
                    assert!((r_mem.hot_bytes & 4095) == 0 && r_mem.hot_bytes >= r_mem.hot_raw_bytes);
                }

                // Determinism across 1, 2, 4, 8 threads in forced Disk spill mode.
                for threads in [1usize, 2, 4, 8] {
                    let (r_disk, b_disk, _) = run_v2(threads, SpillMode::Disk, &format!("t{threads}-disk"));
                    assert_eq!(r_disk.counts, r_mem.counts);
                    assert_eq!(r_disk.hot_count, r_mem.hot_count);
                    assert_eq!(r_disk.hot_raw_bytes, r_mem.hot_raw_bytes);
                    assert_eq!(r_disk.hot_bytes, r_mem.hot_bytes);
                    assert!(r_disk.peak_spill_bytes > 0, "forced Disk spill must record spill bytes");
                    assert_eq!(b_disk, b_mem, "V2 output mismatch at {threads} threads (hm={hot_min}, pp={perfect_prune})");
                }

                // `customize_to_file_with_options` (without pre-built order) must match byte-for-byte.
                let p_opts = dir.join(format!("v2-opts-hm{hot_min}-pp{perfect_prune}.tt"));
                let opts = StreamOptions {
                    frontal_budget_bytes: 64 << 20,
                    spill_parent: Some(&dir),
                    existing_order: None,
                    perfect_prune,
                    format: fmt.clone(),
                    finalize_meta: None,
                    cancel: None,
                };
                let r_opts = customize_to_file_with_options(&p_opts, &g, &h, &id, &prof, &opts, &fixed_meta, &|| false)
                    .unwrap()
                    .unwrap();
                assert_eq!(r_opts.counts, r_mem.counts);
                assert_eq!(std::fs::read(&p_opts).unwrap(), b_mem);

                // Dry-run matches exact counts and hot stats without writing files.
                let r_dry = customize_dry_run_with_prep_format(&g, &h, &prof, perfect_prune, fmt.clone(), &prep, &dir, &|| false)
                    .unwrap()
                    .unwrap();
                assert_eq!(r_dry.file_bytes, 0);
                assert_eq!(r_dry.format, 2);
                assert_eq!(r_dry.counts, r_mem.counts);
                assert_eq!(r_dry.hot_count, r_mem.hot_count);
                assert_eq!(r_dry.hot_raw_bytes, r_mem.hot_raw_bytes);
                assert_eq!(r_dry.hot_bytes, r_mem.hot_bytes);

                // `load_verified` succeeds with BOTH `down = None` and `down = Some(...)`,
                // without populating `order`, and checks `hot_pin_ranges` + `is_mapping_shared`.
                let ord_lock = Arc::new(std::sync::OnceLock::new());
                let loaded_no_down = io::load_verified(&p_mem, &g, &id, Arc::clone(&h), None, Arc::clone(&ord_lock)).unwrap();
                assert!(ord_lock.get().is_none(), "V2 load_verified must not populate order");
                assert_eq!(loaded_no_down.table.format_version(), 2);
                assert_eq!(loaded_no_down.table.hot_count(), Some(r_mem.hot_count as usize));
                assert_eq!(loaded_no_down.table.hot_bytes(), Some(r_mem.hot_bytes as usize));
                let pin = loaded_no_down.table.hot_pin_ranges().expect("V2 must provide hot_pin_ranges");
                assert_eq!(pin.records.len(), r_mem.hot_bytes as usize);
                if !pin.records.is_empty() {
                    assert_eq!(pin.records.as_ptr() as usize & 4095, 0, "hot records slice must be 4 KiB page-aligned");
                }
                assert!(!loaded_no_down.table.is_mapping_shared());
                let extra_map = Arc::clone(loaded_no_down.table.mapping().expect("mapped V2 file"));
                assert!(loaded_no_down.table.is_mapping_shared());
                drop(extra_map);
                assert!(!loaded_no_down.table.is_mapping_shared());

                let _loaded_with_down =
                    io::load_verified(&p_mem, &g, &id, Arc::clone(&h), Some(Arc::clone(&down)), Arc::new(std::sync::OnceLock::new())).unwrap();
            }
        }

        // 2. Cancellation across all phases leaves 0 leaked spill/partial files.
        let cfg = PlanConfig {
            max_frontal_budget: 256 * 1024,
            par_min_tris: 16,
            big_frontal: 8,
            chunk_max_sns: 4,
            par_row_threshold: 8,
        };
        for limit in [0usize, 1, 2, 5, 15, 40] {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let dst = dir.join(format!("v2-cancelled-{limit}.tt"));
            let res = customize_to_file_configured_format(
                &dst,
                &g,
                &h,
                &id,
                &prof,
                true,
                TtFormat::V2 { hot_min: 4 },
                &prep,
                &fixed_meta,
                SpillMode::Disk,
                &dir,
                cfg,
                &|| calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= limit,
            )
            .unwrap();
            if res.is_none() {
                assert!(!dst.exists(), "cancelled V2 run must not publish destination file");
            }
            assert_no_leaks(&dir);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swttch02_forced_disk_streaming_exercises_wide_port_and_long_arc() {
        use crate::kinds::N_TURN_BAN;

        // Same 17-spoke WIDE_PORT + LONG_ARC topology as V1 test, built in V2
        // across both all-hot (`hot_min = 1`) and all-cold (`hot_min = 1000`).
        const K: usize = 17;
        let z = 0u32;
        let u = 1u32;
        let v = 2u32;
        let mut nodes = vec![[0, 0], [-10_000, 0], [10_000, 0]];
        for i in 0..K {
            nodes.push([-20_000, (i as i32 - 8) * 1_000]);
        }
        for j in 0..K {
            nodes.push([20_000, (j as i32 - 8) * 1_000]);
        }
        let mut net = Network::new(&nodes);
        for i in 0..K {
            let s = net.edge(u, z);
            set_unit_bike(s);
            s.shape = vec![nodes[u as usize], [-5_000, (i as i32 - 8) * 200], nodes[z as usize]];
        }
        for j in 0..K {
            let s = net.edge(z, v);
            set_unit_bike(s);
            s.shape = vec![nodes[z as usize], [5_000, (j as i32 - 8) * 200], nodes[v as usize]];
        }
        for i in 0..K {
            set_unit_bike(net.edge(3 + i as u32, u));
        }
        for j in 0..K {
            set_unit_bike(net.edge(v, 3 + (K + j) as u32));
        }
        let mut g = net.build();
        let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
        for i in 0..K {
            lens[i] = 100.0 + i as f32 * 3.0;
            lens[K + i] = 100.0 + i as f32 * 5.0;
        }
        g.set_v4_edge_len(keep_static(lens));
        let mut flags = g.node_flags.to_vec();
        flags[u as usize] |= u32::from(N_TURN_BAN);
        flags[v as usize] |= u32::from(N_TURN_BAN);
        g.node_flags = keep_static(flags);
        let mut bans: Vec<[u32; 2]> = Vec::new();
        let u_outs = g.out_arcs(u).to_vec();
        for i in 0..K {
            let fi_in = 2 * (2 * K + i) as u32;
            let fi_out = fi_in ^ 1;
            let sp_out = 2 * i as u32;
            let sp_in = sp_out ^ 1;
            for &out_de in &u_outs {
                if out_de != sp_out {
                    bans.push([fi_in, out_de]);
                }
                if out_de != fi_out {
                    bans.push([sp_in, out_de]);
                }
            }
        }
        let v_outs = g.out_arcs(v).to_vec();
        for j in 0..K {
            let sp_in = 2 * (K + j) as u32;
            let sp_out = sp_in ^ 1;
            let ej_out = 2 * (3 * K + j) as u32;
            let ej_in = ej_out ^ 1;
            for &out_de in &v_outs {
                if out_de != ej_out {
                    bans.push([sp_in, out_de]);
                }
                if out_de != sp_out {
                    bans.push([ej_in, out_de]);
                }
            }
        }
        bans.sort_unstable();
        bans.dedup();
        g.turn_bans = keep_static(bans);
        g.graph_id = crate::graph::compute_graph_id(&g);

        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(nodes.len());
        order.extend(3..nodes.len() as u32);
        order.push(z);
        order.push(u);
        order.push(v);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let id = h.id();
        let prep = TopologyPrep::with_order(&h, order);
        let mut p = Params::builtin("direct", None).unwrap();
        p.distance_influence = 0.0;
        let prof = Profile::of(&g, "direct", &p).unwrap();

        let dir = temp_test_dir("v2-wide-long");
        let fixed_meta = serde_json::json!({"seconds": null});

        for hot_min in [1u32, 1_000] {
            let fmt = TtFormat::V2 { hot_min };
            let p_disk = dir.join(format!("disk-{hot_min}.tt"));
            let p_mem = dir.join(format!("mem-{hot_min}.tt"));
            let rep_disk = customize_to_file_configured_format(
                &p_disk,
                &g,
                &h,
                &id,
                &prof,
                true,
                fmt.clone(),
                &prep,
                &fixed_meta,
                SpillMode::Disk,
                &dir,
                PlanConfig::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();
            let rep_mem = customize_to_file_configured_format(
                &p_mem,
                &g,
                &h,
                &id,
                &prof,
                true,
                fmt,
                &prep,
                &fixed_meta,
                SpillMode::Memory,
                &dir,
                PlanConfig::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();
            assert!(rep_disk.counts.long_arcs >= 2, "expected >= 2 LONG_ARC dirs (hm={hot_min})");
            assert!(rep_disk.counts.wide_ports >= 64, "expected >= 64 WIDE_PORT entries (hm={hot_min})");
            assert_eq!(rep_disk.counts, rep_mem.counts);
            assert_eq!(std::fs::read(&p_disk).unwrap(), std::fs::read(&p_mem).unwrap());
            io::load_verified(&p_disk, &g, &id, Arc::clone(&h), None, Arc::new(std::sync::OnceLock::new())).unwrap();
            assert_no_leaks(&dir);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
