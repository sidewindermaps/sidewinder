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
use super::super::{Down, Hierarchy};
use super::{Counts, Entry, LoopEntry, Profile, public_weight};
use crate::cost::Metric;
use crate::graph::Graph;
use anyhow::Result;
use rayon::prelude::*;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

mod bottom_up;
mod front;
mod spill;
mod top_down;

use front::{ChunkPlan, PlanConfig, StopLatch};
use spill::{LoopStore, OutputBuckets, SpillDiskTracker, SpillMode, TempSpillDir};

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

/// Summary report returned by streaming [`customize_to_file_with_prep`] and
/// [`customize_dry_run_with_prep`].
#[derive(Clone, Debug)]
pub struct WriteReport {
    /// Final `SWTTCH01` file size in bytes (`0` for dry-run).
    pub file_bytes: u64,
    pub counts: Counts,
    /// Seconds: `[dir_weights, bottom_up, top_down_perfect, pack_and_write]`.
    pub seconds: [f64; 4],
    /// Peak temporary spill bytes simultaneously present on disk (`0` for in-memory spill).
    pub peak_spill_bytes: u64,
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
    let default_parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let spill_parent = spill_dir.unwrap_or(default_parent);
    customize_to_file_configured(
        path,
        g,
        h,
        hierarchy_id,
        profile,
        perfect_prune,
        prep,
        meta,
        SpillMode::Auto,
        spill_parent,
        PlanConfig::default(),
        stop,
    )
}

/// Outputs of Phases 0–2 ready to be streamed into Phase 3.
struct Phase2Ready {
    buckets: OutputBuckets,
    loops: LoopStore,
    seconds_pre: [f64; 3],
    _spill_guard: Option<TempSpillDir>,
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
    let Some(ready) = run_phases_0_to_2(
        g,
        h,
        profile,
        perfect_prune,
        prep,
        SpillMode::Auto,
        Some(spill_dir),
        PlanConfig::default(),
        stop,
    )?
    else {
        return Ok(None);
    };
    spill::pack_to_discard(h, ready.buckets, ready.loops, ready.seconds_pre, stop)
}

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
    let Some(ready) = run_phases_0_to_2(g, h, profile, perfect_prune, prep, spill_mode, Some(spill_parent), plan_cfg, stop)? else {
        return Ok(None);
    };
    spill::pack_to_swttch01_file(path, g, h, hierarchy_id, profile, ready.buckets, ready.loops, meta, ready.seconds_pre, stop)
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
    let Some(ready) = run_phases_0_to_2(g, h, profile, perfect_prune, prep, spill_mode, spill_parent, plan_cfg, stop)? else {
        return Ok(None);
    };
    spill::pack_to_customized(h, ready.buckets, ready.loops, ready.seconds_pre, stop)
}

/// Runs Phases 0, 1, and 2, returning Phase-3 inputs plus the RAII
/// [`TempSpillDir`] guard (if disk spill is active) that stays alive until
/// Phase 3 finishes consuming and deleting all output buckets.
#[allow(clippy::too_many_arguments)]
fn run_phases_0_to_2(
    g: &Graph,
    h: &Hierarchy,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    spill_mode: SpillMode,
    spill_parent: Option<&Path>,
    plan_cfg: PlanConfig,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Phase2Ready>> {
    let n = h.n_states();
    let num_arcs = h.n_arcs();
    assert_eq!(n, g.n_nodes(), "hierarchy size mismatch");
    assert_eq!(prep.junction.len(), n, "topology prep size mismatch");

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
    let sn = prep.supernodes();
    let plan = ChunkPlan::build(g, h, &prep.junction, sn, perfect_prune, plan_cfg);

    let use_disk = spill_mode.use_disk(num_arcs);
    let temp_dir = if use_disk {
        let parent = spill_parent.unwrap_or_else(|| Path::new("."));
        Some(TempSpillDir::create_in(parent)?)
    } else {
        None
    };
    let spill_path = temp_dir.as_ref().map(TempSpillDir::path);
    let tracker = Arc::new(SpillDiskTracker::default());
    let out_buckets = OutputBuckets::create(n, spill_path, Arc::clone(&tracker))?;

    // Phase 1: Bottom-Up supernodal multifrontal elimination.
    let t1 = Instant::now();
    let bu_buckets = (!perfect_prune).then_some(&out_buckets);
    let Some(bu_out) = bottom_up::run_bottom_up(
        g,
        &m,
        &dir_weights,
        h,
        &prep.junction,
        sn,
        &plan,
        perfect_prune,
        bu_buckets,
        spill_path,
        Arc::clone(&tracker),
        &latch,
    )?
    else {
        return Ok(None);
    };
    let bottom_s = t1.elapsed().as_secs_f64();

    // Phase 2: Top-Down supernodal perfect customization & witness pinning.
    let t2 = Instant::now();
    let loops = bu_out.loops;
    if let Some(upward_spill) = bu_out.upward_spill {
        let res = top_down::run_top_down(g, &m, &dir_weights, h, &prep.junction, sn, &plan, &loops, &upward_spill, &out_buckets, &latch)?;
        // Immediately unlink all upward spill shards before Phase 3 begins!
        upward_spill.unlink_all();
        if res.is_none() {
            return Ok(None);
        }
    }
    let perfect_s = if perfect_prune { t2.elapsed().as_secs_f64() } else { 0.0 };

    // Explicitly release Phase-0/1/2 working memory before Phase 3 packing.
    drop(plan);
    drop(dir_weights);

    Ok(Some(Phase2Ready {
        buckets: out_buckets,
        loops,
        seconds_pre: [weights_s, bottom_s, perfect_s],
        _spill_guard: temp_dir,
    }))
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
            io::load_verified(&p_stream, &g, &id, Arc::clone(&h), Arc::clone(&down), Arc::new(std::sync::OnceLock::new())).unwrap();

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
                    let loaded = io::load_verified(&tt_path, &g_t, &id, Arc::clone(&h_t), Arc::clone(&d_t), Arc::new(std::sync::OnceLock::new())).unwrap();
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
}
