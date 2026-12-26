//! Production streaming multifrontal builder for `SWTTCH03` Parametric Turn-Table CCH.
//!
//! - **Phase 0:** Base (`distance_influence = 0.0`) directed stretch weights,
//!   compact `sn_is_large` online-guard bitset, and memory-budgeted `ChunkPlan`
//!   (native `--no-down` support — zero `.hier` `down_*` reads).
//! - **Phase 1 (Bottom-Up):** Port-expanded `f64` frontal matrices with witnessed
//!   lower envelopes, parametric Floyd-Warshall loop closure + lower excursion
//!   witness extraction, exact local dominance pruning, and compact `f32` chunked
//!   upward spill shards (unlinked on create on Unix).
//! - **Phase 2 (Top-Down):** Hybrid `SWTTCH02/03` topological ordering (`V2Layout`),
//!   exact `M_perf` relaxation with 3-point zero-pointer-chase concave dominance
//!   rejection, rung-pinned `td_eps` thinning BEFORE transitive `ParamPinReq`
//!   emission, fail-closed `missing_witnesses == 0` check, and direct `SWTTCH03`
//!   hot/cold record streaming into byte-balanced `OutputBucketsV3`.
//! - **Phase 3:** Single-pass streaming assembly directly into an atomic staged
//!   `SWTTCH03` file with a 4 KiB-aligned `records` section.

use super::super::super::Hierarchy;
use super::super::super::customize::TopologyPrep;
use super::super::super::supernode::SupernodeTree;
use super::super::customize::front::{
    ChildPortMap, ChildVertexMap, ChunkPlan, FrontLayout, FrontTurnsBu, MAX_PAR_DEPTH, PlanConfig, StopLatch, TurnCache, WIT_DIRECT, WIT_NONE,
    build_child_port_map, map_child_vertices, plan_parallel_split,
};
use super::super::customize::spill::{SpillDiskTracker, SpillMode, TempSpillDir};
use super::super::customize::{StreamOptions, WriteReport, fill_raw_turns};
use super::super::v2::{V2Layout, compute_v2_layout};
use super::super::{DEFAULT_HOT_MIN, Profile, TtFormat, public_weight};
use super::ParametricSpec;
use super::envelope::{
    EPS_NUM_REL, Env, OnlineGuard, Seg, TaggedSeg, ThinScratch, WitEnv, WitSeg, WitSegF32, build_envelope, build_tagged_envelope, env_add_const,
    env_add_seg_and_wit, env_add_slices, env_add_untagged_to_tagged, env_add_wit_and_seg, env_add_wit_const, env_bounds_lb, env_dom_ub, env_min_assign_one,
    env_min_assign_slice, env_min_assign_wit_new_slice, env_min_assign_wit_one, env_min_assign_wit_slice, env_thin_rel_pinned_indices, eval_slice,
    eval_wit_slice_f32, is_dominated_by_env_3pt, is_dominated_by_wit_env, norm_f32, pack_tag, quantize_wit_envelope_f32, seg_intersect, thin_env_deferred,
    thin_wit_env_deferred, unpack_tag,
};
use super::format::{SegF32, V3EncodeScratch, VertexV3DirStats};
use super::spill::{
    BucketWriterV3, DecodedRankFlat, FlatEntryMeta, LocalParamLoops, OutputBucketsV3, ParamChunkBuilder, ParamLoadedChunk, ParamLoopExcursionWit,
    ParamLoopStore, ParamShardWriter, ParamSpillReader, pack_to_swttch03_file, pack_v3_to_discard,
};
use crate::cost::Metric;
use crate::graph::{Graph, NONE};
use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde_json::Value;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Phase-2 tolerance for testing whether a basic segment matches `M_perf`.
const PHASE2_MATCH_REL: f64 = 1e-6;

/// Threshold below which supernodes reuse worker-local frontal matrices (`<= 128 × 128`).
const SMALL_FRONT_PORTS: usize = 128;

/// Arc-count threshold above which parametric `SpillMode::Auto` uses disk-backed spill shards.
const PARAM_DISK_SPILL_ARCS: usize = 200_000;

/// Bit 15 in `ParamPinReq::a_dir`: `1` = upward (`x -> z -> y` or loop `x -> z -> x`),
/// `0` = downward (`y -> z -> x`).
const PIN_UP_BIT: u16 = 0x8000;
const PIN_PORT_MASK: u16 = 0x7FFF;

/// Directed edge physical length in km (zero heap allocation; reads `Graph::edge_len`).
#[inline(always)]
fn dir_len_km(g: &Graph, de: u32) -> f64 {
    f64::from(g.edge_len((de >> 1) as usize)) * 1e-3
}

/// Resolves `(hot_min, spec)` from `(profile, format)` enforcing consistency.
pub(crate) fn resolve_parametric_format<'a>(profile: &'a Profile, format: &'a TtFormat) -> Result<(u32, &'a ParametricSpec)> {
    let Some(prof_spec) = profile.parametric.as_ref() else {
        bail!("SWTTCH03 parametric customization requires a Profile built via Profile::of_parametric");
    };
    prof_spec.validate()?;
    ensure!(!profile.params.is_car(), "SWTTCH03 parametric customization is not supported for car profiles");
    ensure!(
        profile.params.distance_influence == 0.0,
        "SWTTCH03 parametric Profile must normalize params.distance_influence == 0.0 (got {})",
        profile.params.distance_influence
    );
    let hot_min = match format {
        TtFormat::V3 { hot_min, spec } => {
            spec.validate()?;
            ensure!(spec == prof_spec, "TtFormat::V3 parametric spec does not match Profile::parametric");
            *hot_min
        }
        TtFormat::V2 { hot_min } => *hot_min,
        TtFormat::V1 => DEFAULT_HOT_MIN,
    };
    ensure!(hot_min >= 1, "SWTTCH03 hot_min must be at least 1");
    Ok((hot_min, prof_spec))
}

/// Customizes a parametric `profile` on `h` reusing precomputed [`TopologyPrep`]
/// and streams the resulting `SWTTCH03` sidecar atomically to `path`.
///
/// Supports cooperative cancellation via [`StreamOptions::cancel`] (returning
/// `Ok(None)` if cancelled).
#[allow(clippy::too_many_arguments)]
pub fn customize_parametric_to_file_with_prep(
    path: &Path,
    g: &Graph,
    hierarchy_id: &str,
    h: &Hierarchy,
    prep: &TopologyPrep,
    profile: &Profile,
    meta: &Value,
    opts: &StreamOptions<'_>,
) -> Result<Option<WriteReport>> {
    let stop_fn = || opts.cancel.is_some_and(|f| f());
    customize_parametric_inner(
        Some(path),
        g,
        hierarchy_id,
        h,
        &prep.junction,
        prep.supernodes(),
        profile,
        meta,
        opts,
        SpillMode::Auto,
        false,
        &stop_fn,
    )
}

/// Runs parametric customization in dry-run mode (computes exact [`Counts`],
/// timings, and hot-prefix bytes without writing a `.tt` file).
#[allow(clippy::too_many_arguments)]
pub fn customize_parametric_dry_run_with_prep(
    g: &Graph,
    h: &Hierarchy,
    prep: &TopologyPrep,
    profile: &Profile,
    opts: &StreamOptions<'_>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let combined_stop = || stop() || opts.cancel.is_some_and(|f| f());
    customize_parametric_inner(
        None,
        g,
        "",
        h,
        &prep.junction,
        prep.supernodes(),
        profile,
        &Value::Null,
        opts,
        SpillMode::Auto,
        true,
        &combined_stop,
    )
}

/// Internal dispatcher shared by `customize_parametric_to_file_with_prep`,
/// `customize_to_file_with_options`, `customize_to_file_with_prep_format`,
/// and `customize_dry_run_with_prep_format`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn customize_parametric_inner(
    path: Option<&Path>,
    g: &Graph,
    hierarchy_id: &str,
    h: &Hierarchy,
    junction: &[u32],
    sn: &SupernodeTree,
    profile: &Profile,
    meta: &Value,
    opts: &StreamOptions<'_>,
    spill_mode: SpillMode,
    fallback_temp_dir: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let (hot_min, spec) = resolve_parametric_format(profile, &opts.format)?;
    let n = h.n_states();
    let num_arcs = h.n_arcs();
    ensure!(n == g.n_nodes(), "hierarchy size mismatch ({n} != {})", g.n_nodes());
    ensure!(junction.len() == n, "topology junction permutation length mismatch");
    for v in 0..n as u32 {
        let deg = g.out_arcs(v).len();
        ensure!(
            deg <= usize::from(PIN_PORT_MASK),
            "junction {v} has degree {deg} exceeding SWTTCH03 maximum port count {PIN_PORT_MASK}"
        );
    }

    let latch = StopLatch::new(stop);
    if latch.poll() {
        return Ok(None);
    }

    // Phase 0a: base (`distance_influence = 0.0`) directed stretch weights.
    let t0 = Instant::now();
    let m0 = profile.metric(g);
    let dir_w0: Vec<f32> = (0..g.n_edges() as u32 * 2)
        .into_par_iter()
        .map(|de| {
            let w = public_weight(g, &m0, de);
            if w == 0.0 { 0.0 } else { w }
        })
        .collect();
    let weights_s = t0.elapsed().as_secs_f64();

    if latch.poll() {
        return Ok(None);
    }

    // Phase 0b: compact `sn_is_large` online-guard bitset (free `sub_size` right away!).
    let n_sn = sn.n_supernodes();
    let sn_is_large = {
        let mut bits = vec![0u64; n_sn.div_ceil(64)];
        if spec.online_eps > 0.0 {
            let mut sub_size = vec![1u32; n];
            for r in 0..n {
                let p = h.parent[r];
                if p != NONE {
                    sub_size[p as usize] = sub_size[p as usize].saturating_add(sub_size[r]);
                }
            }
            for s in 0..n_sn {
                let top_r = sn.end_rank(s as u32) - 1;
                if sub_size[top_r as usize] >= spec.online_min_sub {
                    bits[s >> 6] |= 1u64 << (s & 63);
                }
            }
        }
        bits
    };

    // Derive safe scalar `ChunkPlan` budgets from `opts.frontal_budget_bytes`
    // accounting for parametric frontal inflation (~18x BU, ~34x TD).
    let front_budget = opts.frontal_budget_bytes.max(1);
    let bu_scalar_budget = (front_budget / 18).max(1);
    let td_scalar_budget = (front_budget / 34).max(1);
    let plan_cfg = PlanConfig {
        max_frontal_budget: bu_scalar_budget,
        ..PlanConfig::default()
    };
    let plan = ChunkPlan::build(g, h, junction, sn, true, plan_cfg);

    let default_parent = path
        .and_then(|p| p.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let spill_parent = opts.spill_parent.unwrap_or(default_parent);
    let use_disk = match spill_mode {
        SpillMode::Auto => num_arcs >= PARAM_DISK_SPILL_ARCS,
        SpillMode::Memory => false,
        #[cfg(test)]
        SpillMode::Disk => true,
    };
    let temp_dir = if use_disk {
        let dir = if fallback_temp_dir {
            TempSpillDir::create_in_or_temp(spill_parent)?
        } else {
            TempSpillDir::create_in(spill_parent)?
        };
        Some(dir)
    } else {
        None
    };
    let spill_path = temp_dir.as_ref().map(TempSpillDir::path);
    let tracker = Arc::new(SpillDiskTracker::default());

    let d_min = f64::from(spec.d_min);
    let d_max = f64::from(spec.d_max);
    let td_eps = f64::from(spec.td_eps);
    let online_eps = f64::from(spec.online_eps);
    let online_min_segs = spec.online_min_segs as usize;
    let pin_rungs = spec.pin_rungs_f64();

    // Phase 1: Bottom-up multifrontal parametric elimination (BEFORE allocating `rank_to_pos`).
    let t1 = Instant::now();
    let Some(bu) = run_param_bottom_up(
        g,
        &m0,
        &dir_w0,
        h,
        junction,
        sn,
        &plan,
        bu_scalar_budget,
        &sn_is_large,
        d_min,
        d_max,
        online_eps,
        online_min_segs,
        &pin_rungs,
        spill_path,
        Arc::clone(&tracker),
        &latch,
    )?
    else {
        return Ok(None);
    };
    let bottom_s = t1.elapsed().as_secs_f64();
    if num_arcs >= PARAM_DISK_SPILL_ARCS {
        eprintln!(
            "hierarchy: {} parametric phase 1 done in {:.1} s (spill {:.2} GB, {} loop nodes, peak RSS {:.1} GiB)",
            profile.name,
            bottom_s,
            tracker.peak() as f64 / 1e9,
            bu.loops.n_loop_nodes(),
            crate::memory::peak_rss_bytes() as f64 / (1024.0 * 1024.0 * 1024.0),
        );
    }

    if latch.poll() {
        bu.spill.unlink_all();
        return Ok(None);
    }

    // Phase 2: Hybrid topological order + Top-Down perfect customization, rung-pinned
    // thinning, witness pinning, and direct V3 record streaming into `OutputBucketsV3`.
    let t2 = Instant::now();
    let layout = compute_v2_layout(h, hot_min);
    let out_buckets = OutputBucketsV3::create(g, h, junction, &layout.rank_to_pos, layout.hot_count, spill_path, Arc::clone(&tracker))?;
    let td_res = run_param_top_down(
        g,
        &m0,
        &dir_w0,
        h,
        junction,
        sn,
        &plan,
        td_scalar_budget,
        &sn_is_large,
        &bu.loops,
        &bu.spill,
        &layout.rank_to_pos,
        layout.hot_count,
        d_min,
        d_max,
        td_eps,
        online_eps,
        online_min_segs,
        &pin_rungs,
        opts.perfect_prune,
        &out_buckets,
        &latch,
    );
    bu.spill.unlink_all();
    let Some(missing_witnesses) = td_res? else {
        out_buckets.drop_all_buckets();
        return Ok(None);
    };
    if missing_witnesses > 0 {
        out_buckets.drop_all_buckets();
        bail!("SWTTCH03 witness integrity failure: {missing_witnesses} missing lower witness(es)");
    }
    let perfect_s = t2.elapsed().as_secs_f64();
    if num_arcs >= PARAM_DISK_SPILL_ARCS {
        eprintln!(
            "hierarchy: {} parametric phase 2 done in {:.1} s (peak spill {:.2} GB, peak RSS {:.1} GiB)",
            profile.name,
            perfect_s,
            tracker.peak() as f64 / 1e9,
            crate::memory::peak_rss_bytes() as f64 / (1024.0 * 1024.0 * 1024.0),
        );
    }

    // Reclaim Phase-0/1/2 heap BEFORE Phase-3 streaming assembly!
    drop(plan);
    drop(dir_w0);
    drop(sn_is_large);
    drop(bu.loops);
    let V2Layout {
        hot_min,
        hot_count,
        rank_to_pos,
        hot_ranks,
        hot_rank_pos,
    } = layout;
    drop(rank_to_pos);

    let seconds_pre = [weights_s, bottom_s, perfect_s];
    let report = match path {
        Some(out_path) => pack_to_swttch03_file(
            out_path,
            g,
            h,
            hierarchy_id,
            profile,
            spec,
            hot_min,
            hot_count,
            hot_ranks,
            hot_rank_pos,
            out_buckets,
            meta,
            opts.finalize_meta,
            seconds_pre,
            stop,
        )?,
        None => pack_v3_to_discard(h, hot_count, out_buckets, seconds_pre, stop)?,
    };
    drop(temp_dir);
    Ok(report)
}

// ============================================================================
// Parametric Lower-Loop Closure & Witness Extraction (Phase 1)
// ============================================================================

#[derive(Default)]
struct LoopCloseScratch {
    l_p_off: Vec<u32>,
    l_p_segs: Vec<WitSegF32>,
    step_mat: Vec<Env>,
    q_tmp: Vec<WitSeg>,
    q_hull: Vec<WitSeg>,
    s_tmp: Vec<Seg>,
    add_buf: Vec<Seg>,
    min_buf: Vec<Seg>,
    thin_sc: ThinScratch,
    ov_meta: Vec<(u16, u16, u32, u16)>,
    ov_segs: Vec<SegF32>,
    l_d_cost: Vec<f64>,
    l_d_wit: Vec<WitSegF32>,
    dist: Vec<(f64, u32)>,
    prev: Vec<usize>,
    visited: Vec<bool>,
}

#[allow(clippy::too_many_arguments)]
fn close_turn_table_param(
    g: &Graph,
    v_p: u32,
    dir_w0: &[f32],
    t_raw: &[f64],
    front: &[WitEnv],
    off_a: usize,
    p_f: usize,
    d: usize,
    d_min: f64,
    d_max: f64,
    sc: &mut LoopCloseScratch,
    t_star_out: &mut Vec<Env>,
    loop_wits_out: &mut Vec<ParamLoopExcursionWit>,
) -> Result<bool> {
    sc.ov_meta.clear();
    sc.ov_segs.clear();
    loop_wits_out.clear();
    if d == 0 {
        return Ok(false);
    }

    let mut has_ex = false;
    'scan: for qi in 0..d {
        let row_base = (off_a + qi) * p_f + off_a;
        for pi in 0..d {
            if front[row_base + pi].is_finite() {
                has_ex = true;
                break 'scan;
            }
        }
    }
    if !has_ex {
        return Ok(false);
    }

    let arcs_p = g.out_arcs(v_p);
    sc.l_p_off.clear();
    sc.l_p_segs.clear();
    sc.l_p_off.reserve(d * d + 1);
    sc.l_p_off.push(0);
    for qi in 0..d {
        let row_base = (off_a + qi) * p_f + off_a;
        let out_de = arcs_p[qi];
        let is_self_loop_out = g.head(out_de) == v_p;
        let self_w0 = if is_self_loop_out { dir_w0[out_de as usize] } else { f32::INFINITY };
        let self_l = if is_self_loop_out { dir_len_km(g, out_de) } else { 0.0 };
        for pi in 0..d {
            let cell = &front[row_base + pi];
            if cell.is_finite() {
                let s_start = sc.l_p_segs.len();
                quantize_wit_envelope_f32(cell.as_slice(), d_min, d_max, &mut sc.q_tmp, &mut sc.q_hull, &mut sc.l_p_segs);
                if is_self_loop_out && self_w0.is_finite() && arcs_p[pi] == (out_de ^ 1) {
                    for s in &mut sc.l_p_segs[s_start..] {
                        if (f64::from(s.w0) - f64::from(self_w0)).abs() <= 1e-5 * f64::from(s.w0).abs().max(1.0)
                            && (f64::from(s.l) - self_l).abs() <= 1e-5 * f64::from(s.l).abs().max(1e-4)
                        {
                            s.z = WIT_DIRECT;
                        }
                    }
                }
            }
            sc.l_p_off.push(sc.l_p_segs.len() as u32);
        }
    }

    let no_guard = OnlineGuard::disabled();
    sc.step_mat.clear();
    sc.step_mat.resize(d * d, Env::Inf);
    for p in 0..d {
        sc.step_mat[p * d + p] = Env::One(Seg { w0: 0.0, l: 0.0 });
        for q in 0..d {
            let t = t_raw[p * d + q];
            if !t.is_finite() {
                continue;
            }
            for p2 in 0..d {
                let cidx = q * d + p2;
                let lo = sc.l_p_off[cidx] as usize;
                let hi = sc.l_p_off[cidx + 1] as usize;
                if lo == hi {
                    continue;
                }
                sc.add_buf.clear();
                for s in &sc.l_p_segs[lo..hi] {
                    sc.add_buf.push(Seg {
                        w0: f64::from(s.w0) + t,
                        l: f64::from(s.l),
                    });
                }
                env_min_assign_slice(
                    &mut sc.step_mat[p * d + p2],
                    &sc.add_buf,
                    d_min,
                    d_max,
                    no_guard,
                    &mut sc.min_buf,
                    &mut sc.thin_sc,
                );
            }
        }
    }

    for k in 0..d {
        for i in 0..d {
            if sc.step_mat[i * d + k].is_inf() {
                continue;
            }
            for j in 0..d {
                if sc.step_mat[k * d + j].is_inf() {
                    continue;
                }
                env_add_slices(
                    sc.step_mat[i * d + k].as_slice(),
                    sc.step_mat[k * d + j].as_slice(),
                    d_min,
                    d_max,
                    &mut sc.add_buf,
                );
                env_min_assign_slice(
                    &mut sc.step_mat[i * d + j],
                    &sc.add_buf,
                    d_min,
                    d_max,
                    no_guard,
                    &mut sc.min_buf,
                    &mut sc.thin_sc,
                );
            }
        }
    }

    t_star_out.clear();
    t_star_out.reserve(d * d);
    for &t in t_raw {
        t_star_out.push(if t.is_finite() { Env::One(Seg { w0: t, l: 0.0 }) } else { Env::Inf });
    }

    let mut any_override = false;
    for p in 0..d {
        for q in 0..d {
            let raw = t_raw[p * d + q];
            let mut best = if raw.is_finite() { Env::One(Seg { w0: raw, l: 0.0 }) } else { Env::Inf };
            for p2 in 0..d {
                let e_env = &sc.step_mat[p * d + p2];
                let t = t_raw[p2 * d + q];
                if e_env.is_finite() && t.is_finite() {
                    env_add_const(e_env.as_slice(), t, &mut sc.add_buf);
                    env_min_assign_slice(&mut best, &sc.add_buf, d_min, d_max, no_guard, &mut sc.min_buf, &mut sc.thin_sc);
                }
            }
            if best.is_inf() {
                continue;
            }
            sc.s_tmp.clear();
            for &s in best.as_slice() {
                let w0_f = norm_f32(s.w0.max(0.0));
                let l_f = norm_f32(s.l.max(0.0));
                let sf = Seg {
                    w0: f64::from(w0_f),
                    l: f64::from(l_f),
                };
                if raw.is_finite() && sf.eval(d_min) >= raw - EPS_NUM_REL * raw.max(1.0) {
                    continue;
                }
                sc.s_tmp.push(sf);
            }
            if sc.s_tmp.is_empty() {
                continue;
            }
            build_envelope(&mut sc.s_tmp, d_min, d_max, &mut sc.min_buf);
            let seg_start = u32::try_from(sc.ov_segs.len()).context("loop override segments overflow u32")?;
            for &s in &sc.min_buf {
                if !raw.is_finite() || s.eval(d_min) < raw - EPS_NUM_REL * raw.max(1.0) {
                    sc.ov_segs.push(SegF32 {
                        w0: norm_f32(s.w0.max(0.0)),
                        l: norm_f32(s.l.max(0.0)),
                    });
                }
            }
            let seg_len = u16::try_from(sc.ov_segs.len() - seg_start as usize).context("loop override segment count exceeds u16::MAX")?;
            if seg_len == 0 {
                continue;
            }
            any_override = true;
            sc.ov_meta.push((p as u16, q as u16, seg_start, seg_len));

            sc.add_buf.clear();
            for s in &sc.ov_segs[seg_start as usize..seg_start as usize + usize::from(seg_len)] {
                sc.add_buf.push(s.to_f64());
            }
            env_min_assign_slice(
                &mut t_star_out[p * d + q],
                &sc.add_buf,
                d_min,
                d_max,
                no_guard,
                &mut sc.min_buf,
                &mut sc.thin_sc,
            );
        }
    }

    if !any_override {
        return Ok(false);
    }

    extract_param_loop_wits(d, t_raw, t_star_out, d_min, d_max, sc, loop_wits_out);
    Ok(true)
}

fn extract_param_loop_wits(d: usize, t_raw: &[f64], t_star: &[Env], d_min: f64, d_max: f64, sc: &mut LoopCloseScratch, out: &mut Vec<ParamLoopExcursionWit>) {
    let nv = 2 * d;
    let n_ov = sc.ov_meta.len();
    for oi in 0..n_ov {
        let (p_u16, q_u16, _, _) = sc.ov_meta[oi];
        let p = usize::from(p_u16);
        let q = usize::from(q_u16);
        let raw = t_raw[p * d + q];
        let sl = t_star[p * d + q].as_slice();
        let ns = sl.len();

        let mut d_lo = d_min;
        for si in 0..ns {
            let d_hi = if si + 1 < ns {
                seg_intersect(sl[si], sl[si + 1]).clamp(d_lo, d_max)
            } else {
                d_max
            };
            let s = sl[si];
            let is_raw_seg = raw.is_finite() && s.l == 0.0 && (s.w0 - raw).abs() <= EPS_NUM_REL * raw.max(1.0);
            if !is_raw_seg {
                let d_mid = 0.5 * (d_lo + d_hi);
                sc.l_d_cost.clear();
                sc.l_d_cost.resize(d * d, f64::INFINITY);
                sc.l_d_wit.clear();
                sc.l_d_wit.resize(
                    d * d,
                    WitSegF32 {
                        w0: f32::INFINITY,
                        l: 0.0,
                        z: WIT_NONE,
                    },
                );
                for cell in 0..d * d {
                    let lo = sc.l_p_off[cell] as usize;
                    let hi = sc.l_p_off[cell + 1] as usize;
                    if lo < hi {
                        let (cost, best_s) = eval_wit_slice_f32(&sc.l_p_segs[lo..hi], d_mid);
                        sc.l_d_cost[cell] = cost;
                        sc.l_d_wit[cell] = best_s;
                    }
                }

                sc.dist.clear();
                sc.dist.resize(nv, (f64::INFINITY, u32::MAX));
                sc.prev.clear();
                sc.prev.resize(nv, usize::MAX);
                sc.visited.clear();
                sc.visited.resize(nv, false);
                sc.dist[p] = (0.0, 0);
                let goal = d + q;

                for _ in 0..nv {
                    let mut best_u = usize::MAX;
                    let mut best_d = (f64::INFINITY, u32::MAX);
                    for u in 0..nv {
                        if !sc.visited[u] && (sc.dist[u].0 < best_d.0 || (sc.dist[u].0 == best_d.0 && sc.dist[u].1 < best_d.1)) {
                            best_d = sc.dist[u];
                            best_u = u;
                        }
                    }
                    if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
                        break;
                    }
                    sc.visited[best_u] = true;
                    if best_u < d {
                        let row = &t_raw[best_u * d..(best_u + 1) * d];
                        for (qi, &t) in row.iter().enumerate() {
                            if !t.is_finite() {
                                continue;
                            }
                            let cand = (best_d.0 + t, best_d.1 + 1);
                            let dst_v = d + qi;
                            if cand.0 < sc.dist[dst_v].0 || (cand.0 == sc.dist[dst_v].0 && cand.1 < sc.dist[dst_v].1) {
                                sc.dist[dst_v] = cand;
                                sc.prev[dst_v] = best_u;
                            }
                        }
                    } else {
                        let qi = best_u - d;
                        let row = &sc.l_d_cost[qi * d..(qi + 1) * d];
                        for (pi, &l) in row.iter().enumerate() {
                            if !l.is_finite() {
                                continue;
                            }
                            let cand = (best_d.0 + l, best_d.1 + 1);
                            if cand.0 < sc.dist[pi].0 || (cand.0 == sc.dist[pi].0 && cand.1 < sc.dist[pi].1) {
                                sc.dist[pi] = cand;
                                sc.prev[pi] = best_u;
                            }
                        }
                    }
                }

                let mut cur = goal;
                let mut hops = 0usize;
                while cur != p && cur != usize::MAX && hops <= nv {
                    let pr = sc.prev[cur];
                    if pr == usize::MAX {
                        break;
                    }
                    if pr >= d && cur < d {
                        let qi = (pr - d) as u16;
                        let pi = cur as u16;
                        let ws = sc.l_d_wit[usize::from(qi) * d + usize::from(pi)];
                        if ws.z != WIT_DIRECT && ws.z != WIT_NONE {
                            let dup = out
                                .iter()
                                .any(|e| e.z == ws.z && e.qi == qi && e.pi == pi && e.w0.to_bits() == ws.w0.to_bits() && e.l.to_bits() == ws.l.to_bits());
                            if !dup {
                                out.push(ParamLoopExcursionWit {
                                    z: ws.z,
                                    qi,
                                    pi,
                                    w0: ws.w0,
                                    l: ws.l,
                                });
                            }
                        }
                    }
                    cur = pr;
                    hops += 1;
                }
            }
            d_lo = d_hi;
        }
    }
}

// ============================================================================
// Flat CSR Phase-1 Local Dominance Pruning
// ============================================================================

#[derive(Clone, Copy)]
enum TurnMatRef<'a> {
    Closed(&'a [Env]),
    Raw(&'a [f64]),
}

impl<'a> TurnMatRef<'a> {
    #[inline]
    fn is_finite(&self, idx: usize) -> bool {
        match self {
            TurnMatRef::Closed(v) => v[idx].is_finite(),
            TurnMatRef::Raw(v) => v[idx].is_finite(),
        }
    }

    #[inline]
    fn as_slice<'b>(&'a self, idx: usize, one_buf: &'b mut Seg) -> &'b [Seg]
    where
        'a: 'b,
    {
        match self {
            TurnMatRef::Closed(v) => v[idx].as_slice(),
            TurnMatRef::Raw(v) => {
                let t = v[idx];
                if t.is_finite() {
                    *one_buf = Seg { w0: t, l: 0.0 };
                    std::slice::from_ref(one_buf)
                } else {
                    &[]
                }
            }
        }
    }
}

#[derive(Default)]
struct ParamPruneScratch {
    finite_cells: Vec<(u16, u16)>,
    active_b: Vec<u16>,
    tagged_w: Vec<TaggedSeg>,
    cands: Vec<TaggedSeg>,
    a_pb: Vec<Vec<TaggedSeg>>,
    m_pq: Vec<TaggedSeg>,
    needed: Vec<Vec<bool>>,
    kept_f64: Vec<WitSeg>,
    q_tmp: Vec<WitSeg>,
    q_hull: Vec<WitSeg>,
}

#[allow(clippy::too_many_arguments)]
fn prune_local_param_flat(
    g: &Graph,
    dir_w0: &[f32],
    arcs_u: &[u32],
    arcs_v: &[u32],
    front: &[WitEnv],
    p_f: usize,
    row_off: usize,
    col_off: usize,
    d_u: usize,
    d_v: usize,
    t_u: TurnMatRef<'_>,
    t_v: Option<TurnMatRef<'_>>,
    d_min: f64,
    d_max: f64,
    sc: &mut ParamPruneScratch,
    out_meta: &mut Vec<FlatEntryMeta>,
    out_segs: &mut Vec<WitSegF32>,
) -> Result<()> {
    out_meta.clear();
    out_segs.clear();
    sc.finite_cells.clear();
    for a in 0..d_u {
        let base = (row_off + a) * p_f + col_off;
        for b in 0..d_v {
            if front[base + b].is_finite() {
                sc.finite_cells.push((a as u16, b as u16));
            }
        }
    }
    let n_fin = sc.finite_cells.len();
    if n_fin == 0 {
        return Ok(());
    }

    let push_quantized_entry = |a: u16,
                                b: u16,
                                kept: &[WitSeg],
                                q_tmp: &mut Vec<WitSeg>,
                                q_hull: &mut Vec<WitSeg>,
                                out_meta: &mut Vec<FlatEntryMeta>,
                                out_segs: &mut Vec<WitSegF32>|
     -> Result<()> {
        let seg_start = u32::try_from(out_segs.len()).context("BU arc segments overflow u32")?;
        quantize_wit_envelope_f32(kept, d_min, d_max, q_tmp, q_hull, out_segs);
        let seg_len = u16::try_from(out_segs.len() - seg_start as usize).context("BU arc segment count exceeds u16::MAX")?;
        if seg_len == 0 {
            return Ok(());
        }
        let first_de = arcs_u[usize::from(a)];
        let last_de = arcs_v[usize::from(b)] ^ 1;
        if first_de == last_de {
            let dw0 = dir_w0[first_de as usize];
            if dw0.is_finite() {
                let dl = dir_len_km(g, first_de);
                for s in &mut out_segs[seg_start as usize..seg_start as usize + usize::from(seg_len)] {
                    if (f64::from(s.w0) - f64::from(dw0)).abs() <= 1e-5 * f64::from(s.w0).abs().max(1.0)
                        && (f64::from(s.l) - dl).abs() <= 1e-5 * f64::from(s.l).abs().max(1e-4)
                    {
                        s.z = WIT_DIRECT;
                    }
                }
            }
        }
        out_meta.push(FlatEntryMeta { a, b, seg_start, seg_len });
        Ok(())
    };

    if n_fin == 1 {
        let (a, b) = sc.finite_cells[0];
        if !(0..d_u).any(|p| t_u.is_finite(p * d_u + usize::from(a))) {
            return Ok(());
        }
        if let Some(tv) = t_v
            && !(0..d_v).any(|q| tv.is_finite(usize::from(b) * d_v + q))
        {
            return Ok(());
        }
        let orig = front[(row_off + usize::from(a)) * p_f + (col_off + usize::from(b))].as_slice();
        push_quantized_entry(a, b, orig, &mut sc.q_tmp, &mut sc.q_hull, out_meta, out_segs)?;
        return Ok(());
    }
    let tv = t_v.ok_or_else(|| anyhow::anyhow!("t_v required when >= 2 finite cells"))?;

    sc.active_b.clear();
    for &(_, b) in &sc.finite_cells {
        if !sc.active_b.contains(&b) {
            sc.active_b.push(b);
        }
    }
    sc.active_b.sort_unstable();
    let nb = sc.active_b.len();

    let need_a = d_u * nb;
    if sc.a_pb.len() < need_a {
        sc.a_pb.resize_with(need_a, Vec::new);
    }

    let mut one_buf = Seg { w0: 0.0, l: 0.0 };
    for p in 0..d_u {
        for (bi, &b) in sc.active_b.iter().enumerate() {
            sc.cands.clear();
            for &(a, fb) in &sc.finite_cells {
                if fb != b {
                    continue;
                }
                let tu_sl = t_u.as_slice(p * d_u + usize::from(a), &mut one_buf);
                if tu_sl.is_empty() {
                    continue;
                }
                let w_sl = front[(row_off + usize::from(a)) * p_f + (col_off + usize::from(b))].as_slice();
                sc.tagged_w.clear();
                for (si, &wseg) in w_sl.iter().enumerate() {
                    let si_u16 = u16::try_from(si).context("BU envelope segment count exceeds u16::MAX")?;
                    sc.tagged_w.push(TaggedSeg {
                        seg: wseg.seg(),
                        tag: pack_tag(a, b, si_u16),
                    });
                }
                env_add_untagged_to_tagged(tu_sl, &sc.tagged_w, d_min, d_max, &mut sc.cands);
            }
            build_tagged_envelope(&mut sc.cands, d_min, d_max, &mut sc.a_pb[p * nb + bi]);
        }
    }

    if sc.needed.len() < d_u * d_v {
        sc.needed.resize_with(d_u * d_v, Vec::new);
    }
    for &(a, b) in &sc.finite_cells {
        let len = front[(row_off + usize::from(a)) * p_f + (col_off + usize::from(b))].len();
        let nv = &mut sc.needed[usize::from(a) * d_v + usize::from(b)];
        nv.clear();
        nv.resize(len, false);
    }

    for p in 0..d_u {
        for q in 0..d_v {
            sc.cands.clear();
            for (bi, &b) in sc.active_b.iter().enumerate() {
                let a_sl = &sc.a_pb[p * nb + bi];
                if a_sl.is_empty() {
                    continue;
                }
                let tv_sl = tv.as_slice(usize::from(b) * d_v + q, &mut one_buf);
                if tv_sl.is_empty() {
                    continue;
                }
                env_add_untagged_to_tagged(tv_sl, a_sl, d_min, d_max, &mut sc.cands);
            }
            build_tagged_envelope(&mut sc.cands, d_min, d_max, &mut sc.m_pq);
            for &ts in &sc.m_pq {
                let (a, b, si) = unpack_tag(ts.tag);
                sc.needed[usize::from(a) * d_v + usize::from(b)][usize::from(si)] = true;
            }
        }
    }

    for &(a, b) in &sc.finite_cells {
        let flags = &sc.needed[usize::from(a) * d_v + usize::from(b)];
        if !flags.iter().any(|&f| f) {
            continue;
        }
        let orig = front[(row_off + usize::from(a)) * p_f + (col_off + usize::from(b))].as_slice();
        sc.kept_f64.clear();
        for (&wseg, &f) in orig.iter().zip(flags.iter()) {
            if f {
                sc.kept_f64.push(wseg);
            }
        }
        push_quantized_entry(a, b, &sc.kept_f64, &mut sc.q_tmp, &mut sc.q_hull, out_meta, out_segs)?;
    }
    Ok(())
}

// ============================================================================
// Flat CSR Contribution Blocks (`FlatWitEnvMat` for BU, `FlatEnvMat` for TD)
// ============================================================================

struct FlatWitEnvMat {
    p_u: usize,
    off: Vec<u32>,
    segs: Vec<WitSeg>,
}

impl FlatWitEnvMat {
    fn empty() -> Self {
        Self {
            p_u: 0,
            off: Vec::new(),
            segs: Vec::new(),
        }
    }

    fn bytes(&self) -> usize {
        self.off.len() * 4 + self.segs.len() * std::mem::size_of::<WitSeg>()
    }

    fn extract_trailing(front: &[WitEnv], p_s: usize, p_f: usize) -> Result<Self> {
        let p_u = p_f - p_s;
        if p_u == 0 {
            return Ok(Self::empty());
        }
        let mut off = Vec::with_capacity(p_u * p_u + 1);
        let mut segs = Vec::new();
        off.push(0);
        for i in 0..p_u {
            let row = (p_s + i) * p_f + p_s;
            for j in 0..p_u {
                segs.extend_from_slice(front[row + j].as_slice());
                off.push(u32::try_from(segs.len()).context("FlatWitEnvMat segs overflow u32")?);
            }
        }
        Ok(Self { p_u, off, segs })
    }

    #[inline]
    fn cell(&self, i: usize, j: usize) -> &[WitSeg] {
        let idx = i * self.p_u + j;
        &self.segs[self.off[idx] as usize..self.off[idx + 1] as usize]
    }
}

#[allow(clippy::too_many_arguments)]
fn scatter_flat_wit_cb(
    front: &mut [WitEnv],
    p_f: usize,
    cb: &FlatWitEnvMat,
    port_map: ChildPortMap<'_>,
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<WitSeg>,
    thin_sc: &mut ThinScratch,
) {
    let p_u = cb.p_u;
    if p_u == 0 {
        return;
    }
    match port_map {
        ChildPortMap::ExactSuffix { p_base } => {
            for i in 0..p_u {
                let dst_row = (p_base + i) * p_f + p_base;
                for j in 0..p_u {
                    let sl = cb.cell(i, j);
                    if !sl.is_empty() {
                        env_min_assign_wit_slice(&mut front[dst_row + j], sl, d_min, d_max, guard, scratch, thin_sc);
                    }
                }
            }
        }
        ChildPortMap::Mapped(map_p) => {
            for (i, &di) in map_p.iter().enumerate() {
                let dst_row = di as usize * p_f;
                for (j, &dj) in map_p.iter().enumerate() {
                    let sl = cb.cell(i, j);
                    if !sl.is_empty() {
                        env_min_assign_wit_slice(&mut front[dst_row + dj as usize], sl, d_min, d_max, guard, scratch, thin_sc);
                    }
                }
            }
        }
    }
}

struct FlatEnvMat {
    p_u: usize,
    off: Vec<u32>,
    segs: Vec<Seg>,
}

impl FlatEnvMat {
    fn empty() -> Self {
        Self {
            p_u: 0,
            off: Vec::new(),
            segs: Vec::new(),
        }
    }

    fn bytes(&self) -> usize {
        self.off.len() * 4 + self.segs.len() * std::mem::size_of::<Seg>()
    }

    fn extract_trailing(front: &[Env], p_s: usize, p_f: usize) -> Result<Self> {
        let p_u = p_f - p_s;
        if p_u == 0 {
            return Ok(Self::empty());
        }
        let mut off = Vec::with_capacity(p_u * p_u + 1);
        let mut segs = Vec::new();
        off.push(0);
        for i in 0..p_u {
            let row = (p_s + i) * p_f + p_s;
            for j in 0..p_u {
                segs.extend_from_slice(front[row + j].as_slice());
                off.push(u32::try_from(segs.len()).context("FlatEnvMat segs overflow u32")?);
            }
        }
        Ok(Self { p_u, off, segs })
    }

    fn extract_child_perf(m_perf: &[Env], layout: &FrontLayout, v_map: &ChildVertexMap) -> Result<Self> {
        if m_perf.is_empty() {
            return Ok(Self::empty());
        }
        let p_f = layout.p_f;
        match *v_map {
            ChildVertexMap::ExactSuffix { v_base } => {
                let p_base = layout.off[v_base] as usize;
                Self::extract_trailing(m_perf, p_base, p_f)
            }
            ChildVertexMap::Mapped(ref verts) => {
                let mut map_p = Vec::new();
                for &loc in verts {
                    let lo = layout.off[loc as usize];
                    let hi = layout.off[loc as usize + 1];
                    map_p.extend(lo..hi);
                }
                let p_u = map_p.len();
                if p_u == 0 {
                    return Ok(Self::empty());
                }
                let mut off = Vec::with_capacity(p_u * p_u + 1);
                let mut segs = Vec::new();
                off.push(0);
                for &si in &map_p {
                    let row = si as usize * p_f;
                    for &sj in &map_p {
                        segs.extend_from_slice(m_perf[row + sj as usize].as_slice());
                        off.push(u32::try_from(segs.len()).context("FlatEnvMat child segs overflow u32")?);
                    }
                }
                Ok(Self { p_u, off, segs })
            }
        }
    }

    #[inline]
    fn cell(&self, i: usize, j: usize) -> &[Seg] {
        let idx = i * self.p_u + j;
        &self.segs[self.off[idx] as usize..self.off[idx + 1] as usize]
    }
}

// ============================================================================
// Worker Pool & Phase 1 (Bottom-Up Multifrontal Parametric Elimination)
// ============================================================================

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

struct ParamBuWorker {
    shard_id: u16,
    shard: ParamShardWriter,
    local_loops: LocalParamLoops,
    turn_cache: TurnCache,
    layout: FrontLayout,
    front_turns: FrontTurnsBu,
    prune_sc: ParamPruneScratch,
    loop_sc: LoopCloseScratch,
    small_front: Vec<WitEnv>,
    t_p_raw: Vec<f64>,
    t_p_star: Vec<Env>,
    loop_wits: Vec<ParamLoopExcursionWit>,
    kept_up_meta: Vec<FlatEntryMeta>,
    kept_up_segs: Vec<WitSegF32>,
    kept_dn_meta: Vec<FlatEntryMeta>,
    kept_dn_segs: Vec<WitSegF32>,
    map_p: Vec<u32>,
    wit_min_buf: Vec<WitSeg>,
    thin_sc: ThinScratch,
    chunk_pool: Vec<ParamChunkBuilder>,
}

impl ParamBuWorker {
    fn create(shard_id: u16, spill_dir: Option<&Path>, tracker: Arc<SpillDiskTracker>) -> Result<Self> {
        Ok(Self {
            shard_id,
            shard: ParamShardWriter::create(shard_id, spill_dir, tracker)?,
            local_loops: LocalParamLoops::default(),
            turn_cache: TurnCache::default(),
            layout: FrontLayout::default(),
            front_turns: FrontTurnsBu::default(),
            prune_sc: ParamPruneScratch::default(),
            loop_sc: LoopCloseScratch::default(),
            small_front: Vec::new(),
            t_p_raw: Vec::new(),
            t_p_star: Vec::new(),
            loop_wits: Vec::new(),
            kept_up_meta: Vec::new(),
            kept_up_segs: Vec::new(),
            kept_dn_meta: Vec::new(),
            kept_dn_segs: Vec::new(),
            map_p: Vec::new(),
            wit_min_buf: Vec::new(),
            thin_sc: ThinScratch::default(),
            chunk_pool: Vec::new(),
        })
    }

    #[inline]
    fn pop_chunk(&mut self) -> ParamChunkBuilder {
        let mut cb = self.chunk_pool.pop().unwrap_or_default();
        cb.clear();
        cb
    }

    #[inline]
    fn recycle_chunk(&mut self, mut cb: ParamChunkBuilder) {
        const MAX_RECYCLED_CHUNK_CAP: usize = 4 * 1024 * 1024;
        if cb.payload_capacity() > MAX_RECYCLED_CHUNK_CAP || self.chunk_pool.len() >= 16 {
            drop(cb);
            return;
        }
        cb.clear();
        self.chunk_pool.push(cb);
    }
}

struct ParamBuCtx<'a, 'g> {
    g: &'g Graph,
    m0: &'a Metric<'g>,
    dir_w0: &'a [f32],
    h: &'a Hierarchy,
    junction: &'a [u32],
    sn: &'a SupernodeTree,
    plan: &'a ChunkPlan,
    sn_is_large: &'a [u64],
    d_min: f64,
    d_max: f64,
    online_eps: f64,
    online_min_segs: usize,
    pin_rungs: &'a [f64],
    spill_dir: Option<&'a Path>,
    tracker: Arc<SpillDiskTracker>,
    latch: &'a StopLatch<'a>,
    workers: WorkerPool<ParamBuWorker>,
}

impl ParamBuCtx<'_, '_> {
    #[inline(always)]
    fn guard_for_sn(&self, sn_id: u32) -> OnlineGuard<'_> {
        let s = sn_id as usize;
        let large_front = (self.sn_is_large[s >> 6] & (1u64 << (s & 63))) != 0;
        OnlineGuard {
            eps: self.online_eps,
            large_front,
            min_segs: self.online_min_segs,
            pin_rungs: self.pin_rungs,
        }
    }
}

struct ParamBuOut {
    loops: ParamLoopStore,
    spill: ParamSpillReader,
}

#[allow(clippy::too_many_arguments)]
fn run_param_bottom_up(
    g: &Graph,
    m0: &Metric<'_>,
    dir_w0: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    sn: &SupernodeTree,
    plan: &ChunkPlan,
    bu_scalar_budget: usize,
    sn_is_large: &[u64],
    d_min: f64,
    d_max: f64,
    online_eps: f64,
    online_min_segs: usize,
    pin_rungs: &[f64],
    spill_dir: Option<&Path>,
    tracker: Arc<SpillDiskTracker>,
    latch: &StopLatch<'_>,
) -> Result<Option<ParamBuOut>> {
    let ctx = ParamBuCtx {
        g,
        m0,
        dir_w0,
        h,
        junction,
        sn,
        plan,
        sn_is_large,
        d_min,
        d_max,
        online_eps,
        online_min_segs,
        pin_rungs,
        spill_dir,
        tracker,
        latch,
        workers: WorkerPool::new(),
    };

    eval_bu_roots(&ctx, sn.roots(), bu_scalar_budget, 0)?;

    let mut workers = ctx.workers.into_inner();
    workers.sort_unstable_by_key(|w| w.shard_id);

    let mut local_loops = Vec::with_capacity(workers.len());
    let mut shards = Vec::with_capacity(workers.len());
    let mut locs = Vec::new();

    for (idx, w) in workers.into_iter().enumerate() {
        debug_assert_eq!(w.shard_id as usize, idx);
        local_loops.push(w.local_loops);
        let (sr, w_idx) = w.shard.finish()?;
        shards.push(sr);
        locs.extend(w_idx);
    }
    let spill = ParamSpillReader::new(shards, locs);
    if latch.is_stopped() {
        spill.unlink_all();
        return Ok(None);
    }
    let loops = ParamLoopStore::merge(h.n_states(), local_loops)?;

    Ok(Some(ParamBuOut { loops, spill }))
}

fn eval_bu_roots(ctx: &ParamBuCtx<'_, '_>, roots: &[u32], budget: usize, par_depth: u32) -> Result<()> {
    if roots.is_empty() || ctx.latch.poll() {
        return Ok(());
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(roots, ctx.sn, ctx.plan, budget, true)
    {
        let (l, r) = rayon::join(
            || eval_bu_roots(ctx, &roots[..split.mid], split.left_budget, par_depth + 1),
            || eval_bu_roots(ctx, &roots[split.mid..], split.right_budget, par_depth + 1),
        );
        l?;
        r?;
        return Ok(());
    }
    for &r in roots {
        if ctx.latch.poll() {
            return Ok(());
        }
        let _ = eval_bu_subtree(ctx, r, budget, par_depth + 1)?;
    }
    Ok(())
}

fn eval_bu_children(ctx: &ParamBuCtx<'_, '_>, children: &[u32], budget: usize, par_depth: u32) -> Result<Vec<FlatWitEnvMat>> {
    if children.is_empty() || ctx.latch.poll() {
        return Ok(Vec::new());
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(children, ctx.sn, ctx.plan, budget, true)
    {
        let (l, r) = rayon::join(
            || eval_bu_children(ctx, &children[..split.mid], split.left_budget, par_depth + 1),
            || eval_bu_children(ctx, &children[split.mid..], split.right_budget, par_depth + 1),
        );
        let mut left_cbs = l?;
        left_cbs.extend(r?);
        return Ok(left_cbs);
    }
    let mut out = Vec::with_capacity(children.len());
    let mut held_scalar = 0usize;
    for &c in children {
        if ctx.latch.poll() {
            return Ok(Vec::new());
        }
        let cb = eval_bu_subtree(ctx, c, budget.saturating_sub(held_scalar), par_depth + 1)?;
        held_scalar = held_scalar.saturating_add((cb.bytes() / 16).max(ctx.plan.bu_cb(c) as usize));
        out.push(cb);
    }
    Ok(out)
}

fn eliminate_solo_big_param(ctx: &ParamBuCtx<'_, '_>, worker: &mut ParamBuWorker, sn_id: u32, child_cbs: &mut [FlatWitEnvMat]) -> Result<FlatWitEnvMat> {
    debug_assert!(ctx.plan.is_chunk_root(sn_id));
    if ctx.latch.poll() {
        return Ok(FlatWitEnvMat::empty());
    }
    let mut chunk_b = worker.pop_chunk();
    let cb = eliminate_supernode_param(ctx, worker, sn_id, child_cbs, &mut chunk_b)?;
    if !ctx.latch.is_stopped() {
        chunk_b.flush_to_shard(sn_id, &mut worker.shard)?;
    }
    worker.recycle_chunk(chunk_b);
    Ok(cb)
}

fn eval_bu_subtree(ctx: &ParamBuCtx<'_, '_>, sn_id: u32, budget: usize, par_depth: u32) -> Result<FlatWitEnvMat> {
    if ctx.latch.poll() {
        return Ok(FlatWitEnvMat::empty());
    }
    if !ctx.plan.is_big(sn_id) || par_depth >= MAX_PAR_DEPTH {
        let mut worker = ctx.workers.checkout(|id| ParamBuWorker::create(id, ctx.spill_dir, Arc::clone(&ctx.tracker)))?;
        return eval_bu_iterative(ctx, &mut worker, sn_id);
    }
    let mut spine = Vec::new();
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
    let mut child_cbs = eval_bu_children(ctx, children, budget, par_depth)?;
    if ctx.latch.is_stopped() {
        return Ok(FlatWitEnvMat::empty());
    }
    let mut worker = ctx.workers.checkout(|id| ParamBuWorker::create(id, ctx.spill_dir, Arc::clone(&ctx.tracker)))?;
    let mut cur_cb = eliminate_solo_big_param(ctx, &mut worker, cur, &mut child_cbs)?;
    drop(child_cbs);

    while let Some(anc) = spine.pop() {
        if ctx.latch.poll() {
            return Ok(FlatWitEnvMat::empty());
        }
        let ch = ctx.sn.children(anc);
        if ch.len() == 1 {
            let mut one = [cur_cb];
            cur_cb = eliminate_solo_big_param(ctx, &mut worker, anc, &mut one)?;
        } else {
            let mut all_cbs = Vec::with_capacity(ch.len());
            all_cbs.push(cur_cb);
            for &lc in &ch[1..] {
                all_cbs.push(eval_bu_iterative(ctx, &mut worker, lc)?);
                if ctx.latch.is_stopped() {
                    return Ok(FlatWitEnvMat::empty());
                }
            }
            cur_cb = eliminate_solo_big_param(ctx, &mut worker, anc, &mut all_cbs)?;
        }
    }
    Ok(cur_cb)
}

struct BuFrame {
    sn: u32,
    next_child: usize,
    cb_mark: usize,
    started_chunk: bool,
}

fn eval_bu_iterative(ctx: &ParamBuCtx<'_, '_>, worker: &mut ParamBuWorker, root_sn: u32) -> Result<FlatWitEnvMat> {
    debug_assert!(ctx.plan.is_chunk_root(root_sn));
    let mut frames = Vec::with_capacity(64);
    let mut cb_stack = Vec::with_capacity(64);
    let mut chunk_stack = Vec::with_capacity(8);
    chunk_stack.push(worker.pop_chunk());
    frames.push(BuFrame {
        sn: root_sn,
        next_child: 0,
        cb_mark: 0,
        started_chunk: true,
    });
    let mut iter_count = 0u32;
    while let Some(top) = frames.last_mut() {
        iter_count = iter_count.wrapping_add(1);
        if (iter_count & 255) == 0 && ctx.latch.poll() {
            while let Some(cb) = chunk_stack.pop() {
                worker.recycle_chunk(cb);
            }
            return Ok(FlatWitEnvMat::empty());
        }
        let ch = ctx.sn.children(top.sn);
        if top.next_child < ch.len() {
            let c = ch[top.next_child];
            top.next_child += 1;
            let c_starts = ctx.plan.is_chunk_root(c);
            if c_starts {
                chunk_stack.push(worker.pop_chunk());
            }
            frames.push(BuFrame {
                sn: c,
                next_child: 0,
                cb_mark: cb_stack.len(),
                started_chunk: c_starts,
            });
        } else {
            let frame = frames.pop().unwrap();
            let cb = eliminate_supernode_param(ctx, worker, frame.sn, &mut cb_stack[frame.cb_mark..], chunk_stack.last_mut().unwrap())?;
            cb_stack.truncate(frame.cb_mark);
            if frame.started_chunk {
                let mut builder = chunk_stack.pop().unwrap();
                if !ctx.latch.is_stopped() {
                    builder.flush_to_shard(frame.sn, &mut worker.shard)?;
                }
                worker.recycle_chunk(builder);
            }
            if frames.is_empty() || ctx.latch.is_stopped() {
                while let Some(cb_rem) = chunk_stack.pop() {
                    worker.recycle_chunk(cb_rem);
                }
                return Ok(cb);
            }
            cb_stack.push(cb);
        }
    }
    Ok(FlatWitEnvMat::empty())
}

fn eliminate_supernode_param(
    ctx: &ParamBuCtx<'_, '_>,
    worker: &mut ParamBuWorker,
    sn_id: u32,
    child_cbs: &mut [FlatWitEnvMat],
    chunk_b: &mut ParamChunkBuilder,
) -> Result<FlatWitEnvMat> {
    worker.layout.init(ctx.g, ctx.h, ctx.junction, ctx.sn, sn_id);
    let k = worker.layout.k;
    let f = worker.layout.f;
    let p_s = worker.layout.p_s;
    let p_f = worker.layout.p_f;
    let first = worker.layout.first;
    let sep = ctx.sn.separator(ctx.h, sn_id);
    let guard = ctx.guard_for_sn(sn_id);

    let use_small = p_f <= SMALL_FRONT_PORTS;
    let cells = p_f * p_f;
    let mut big_front: Vec<WitEnv>;
    let front: &mut [WitEnv] = if use_small {
        worker.small_front.clear();
        worker.small_front.resize(cells, WitEnv::Inf);
        &mut worker.small_front
    } else {
        big_front = vec![WitEnv::Inf; cells];
        &mut big_front
    };

    // Step 1: Scatter child contribution blocks and drop each immediately.
    let children = ctx.sn.children(sn_id);
    for (ci, cb) in child_cbs.iter_mut().enumerate() {
        if cb.p_u > 0 {
            let u_c = ctx.sn.separator(ctx.h, children[ci]);
            let pmap = build_child_port_map(&worker.layout, sep, u_c, &mut worker.map_p);
            scatter_flat_wit_cb(front, p_f, cb, pmap, ctx.d_min, ctx.d_max, guard, &mut worker.wit_min_buf, &mut worker.thin_sc);
        }
        *cb = FlatWitEnvMat::empty();
    }

    // Step 2: Seed direct stretches and direct self-loops of `S` (`WIT_DIRECT` priority on ties).
    for a in 0..k {
        let x = first + a as u32;
        let v_x = ctx.junction[x as usize];
        let arcs_x = ctx.g.out_arcs(v_x);
        let off_a = worker.layout.off[a] as usize;
        for (port_a, &de) in arcs_x.iter().enumerate() {
            let head_v = ctx.g.head(de);
            if head_v == v_x {
                let w0 = ctx.dir_w0[de as usize];
                if w0.is_finite()
                    && let Some(port_p) = arcs_x.iter().position(|&other| other == de ^ 1)
                {
                    let seg = WitSeg {
                        w0: f64::from(w0),
                        l: dir_len_km(ctx.g, de),
                        z: WIT_DIRECT,
                    };
                    let idx = (off_a + port_a) * p_f + (off_a + port_p);
                    env_min_assign_wit_one(&mut front[idx], seg, ctx.d_min, ctx.d_max, guard, &mut worker.wit_min_buf, &mut worker.thin_sc);
                }
                continue;
            }
            let r = ctx.h.rank[head_v as usize];
            if r > x {
                let b = worker.layout.local_of_rank(sep, r);
                let off_b = worker.layout.off[b] as usize;
                let arcs_y = ctx.g.out_arcs(head_v);
                let port_b = arcs_y.iter().position(|&other| other == de ^ 1).expect("reverse arc missing");
                let l_km = dir_len_km(ctx.g, de);
                let wf = ctx.dir_w0[de as usize];
                if wf.is_finite() {
                    let seg = WitSeg {
                        w0: f64::from(wf),
                        l: l_km,
                        z: WIT_DIRECT,
                    };
                    let idx = (off_a + port_a) * p_f + (off_b + port_b);
                    env_min_assign_wit_one(&mut front[idx], seg, ctx.d_min, ctx.d_max, guard, &mut worker.wit_min_buf, &mut worker.thin_sc);
                }
                let wb = ctx.dir_w0[(de ^ 1) as usize];
                if wb.is_finite() {
                    let seg = WitSeg {
                        w0: f64::from(wb),
                        l: l_km,
                        z: WIT_DIRECT,
                    };
                    let idx = (off_b + port_b) * p_f + (off_a + port_a);
                    env_min_assign_wit_one(&mut front[idx], seg, ctx.d_min, ctx.d_max, guard, &mut worker.wit_min_buf, &mut worker.thin_sc);
                }
            }
        }
    }

    // Step 3: Eliminate pivots `a = 0..k`.
    worker.front_turns.reset(f);
    chunk_b.begin_supernode(sn_id, k);

    for a in 0..k {
        if !use_small && (a & 15) == 0 && ctx.latch.poll() {
            return Ok(FlatWitEnvMat::empty());
        }
        let p = first + a as u32;
        let v_p = ctx.junction[p as usize];
        let arcs_p = ctx.g.out_arcs(v_p);
        let d_p = usize::from(worker.layout.deg[a]);
        let off_a = worker.layout.off[a] as usize;
        let r_start = worker.layout.off[a + 1] as usize;

        worker.t_p_raw.clear();
        if d_p > 0 {
            let raw_sl = worker
                .front_turns
                .get_or_compute(a, v_p, d_p, ctx.g, ctx.m0, ctx.dir_w0, &mut worker.turn_cache);
            worker.t_p_raw.extend_from_slice(raw_sl);
        }

        let has_loop_ov = close_turn_table_param(
            ctx.g,
            v_p,
            ctx.dir_w0,
            &worker.t_p_raw,
            front,
            off_a,
            p_f,
            d_p,
            ctx.d_min,
            ctx.d_max,
            &mut worker.loop_sc,
            &mut worker.t_p_star,
            &mut worker.loop_wits,
        )?;
        if has_loop_ov {
            worker.local_loops.push_rank(p, &worker.loop_sc.ov_meta, &worker.loop_sc.ov_segs)?;
        }

        chunk_b.begin_rank();

        for b in (a + 1)..f {
            let y = worker.layout.ranks[b];
            let v_y = ctx.junction[y as usize];
            let arcs_y = ctx.g.out_arcs(v_y);
            let d_y = usize::from(worker.layout.deg[b]);
            let off_b = worker.layout.off[b] as usize;

            if d_p == 0 || d_y == 0 {
                chunk_b.push_arc_flat(p, &[], &[]);
                chunk_b.push_arc_flat(p, &[], &[]);
                continue;
            }

            let mut up_fin = 0usize;
            for ip in 0..d_p {
                let base = (off_a + ip) * p_f + off_b;
                for iy in 0..d_y {
                    up_fin += usize::from(front[base + iy].is_finite());
                }
            }
            let mut dn_fin = 0usize;
            for iy in 0..d_y {
                let base = (off_b + iy) * p_f + off_a;
                for ip in 0..d_p {
                    dn_fin += usize::from(front[base + ip].is_finite());
                }
            }

            if up_fin == 0 && dn_fin == 0 {
                chunk_b.push_arc_flat(p, &[], &[]);
                chunk_b.push_arc_flat(p, &[], &[]);
                continue;
            }

            let need_ty = up_fin >= 2 || dn_fin >= 1;
            let ty_opt = if need_ty {
                Some(
                    worker
                        .front_turns
                        .get_or_compute(b, v_y, d_y, ctx.g, ctx.m0, ctx.dir_w0, &mut worker.turn_cache),
                )
            } else {
                None
            };

            let tp_ref = if has_loop_ov {
                TurnMatRef::Closed(&worker.t_p_star)
            } else {
                TurnMatRef::Raw(&worker.t_p_raw)
            };

            worker.kept_up_meta.clear();
            worker.kept_up_segs.clear();
            if up_fin > 0 {
                prune_local_param_flat(
                    ctx.g,
                    ctx.dir_w0,
                    arcs_p,
                    arcs_y,
                    front,
                    p_f,
                    off_a,
                    off_b,
                    d_p,
                    d_y,
                    tp_ref,
                    ty_opt.map(TurnMatRef::Raw),
                    ctx.d_min,
                    ctx.d_max,
                    &mut worker.prune_sc,
                    &mut worker.kept_up_meta,
                    &mut worker.kept_up_segs,
                )?;
                for ip in 0..d_p {
                    let base = (off_a + ip) * p_f + off_b;
                    for iy in 0..d_y {
                        front[base + iy] = WitEnv::Inf;
                    }
                }
                for e in &worker.kept_up_meta {
                    let lo = e.seg_start as usize;
                    let hi = lo + usize::from(e.seg_len);
                    let cell = &mut front[(off_a + usize::from(e.a)) * p_f + (off_b + usize::from(e.b))];
                    if e.seg_len == 1 {
                        *cell = WitEnv::One(worker.kept_up_segs[lo].to_wit_f64());
                    } else {
                        *cell = WitEnv::Many(worker.kept_up_segs[lo..hi].iter().map(|s| s.to_wit_f64()).collect());
                    }
                }
            }

            worker.kept_dn_meta.clear();
            worker.kept_dn_segs.clear();
            if dn_fin > 0 {
                let ty_raw = ty_opt.ok_or_else(|| anyhow::anyhow!("need_ty when dn_fin >= 1"))?;
                prune_local_param_flat(
                    ctx.g,
                    ctx.dir_w0,
                    arcs_y,
                    arcs_p,
                    front,
                    p_f,
                    off_b,
                    off_a,
                    d_y,
                    d_p,
                    TurnMatRef::Raw(ty_raw),
                    Some(tp_ref),
                    ctx.d_min,
                    ctx.d_max,
                    &mut worker.prune_sc,
                    &mut worker.kept_dn_meta,
                    &mut worker.kept_dn_segs,
                )?;
                for iy in 0..d_y {
                    let base = (off_b + iy) * p_f + off_a;
                    for ip in 0..d_p {
                        front[base + ip] = WitEnv::Inf;
                    }
                }
                for e in &worker.kept_dn_meta {
                    let lo = e.seg_start as usize;
                    let hi = lo + usize::from(e.seg_len);
                    let cell = &mut front[(off_b + usize::from(e.a)) * p_f + (off_a + usize::from(e.b))];
                    if e.seg_len == 1 {
                        *cell = WitEnv::One(worker.kept_dn_segs[lo].to_wit_f64());
                    } else {
                        *cell = WitEnv::Many(worker.kept_dn_segs[lo..hi].iter().map(|s| s.to_wit_f64()).collect());
                    }
                }
            }

            chunk_b.push_arc_flat(p, &worker.kept_up_meta, &worker.kept_up_segs);
            chunk_b.push_arc_flat(p, &worker.kept_dn_meta, &worker.kept_dn_segs);
        }

        chunk_b.push_loop_wits(&worker.loop_wits);

        bu_schur_update_param(
            front,
            p_f,
            off_a,
            d_p,
            r_start,
            p,
            &worker.t_p_star,
            has_loop_ov,
            &worker.t_p_raw,
            ctx.d_min,
            ctx.d_max,
            guard,
        );
    }

    chunk_b.finish_supernode();
    FlatWitEnvMat::extract_trailing(front, p_s, p_f)
}

#[allow(clippy::too_many_arguments)]
fn bu_schur_update_param(
    front: &mut [WitEnv],
    p_f: usize,
    off_a: usize,
    d_p: usize,
    r_start: usize,
    pivot_rank: u32,
    t_p_star: &[Env],
    has_loop_ov: bool,
    t_p_raw: &[f64],
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
) {
    let p_r = p_f - r_start;
    if d_p == 0 || p_r == 0 {
        return;
    }
    let inv_span = 1.0 / (d_max - d_min);
    let (pivot_above, trailing) = front.split_at_mut(r_start * p_f);
    type PivotEntry<'a> = (usize, f64, f64, &'a [WitSeg]);
    let mut pivot_sparse: Vec<Vec<PivotEntry<'_>>> = Vec::with_capacity(d_p);
    let mut active_q: Vec<usize> = Vec::with_capacity(d_p);
    for q in 0..d_p {
        let row_q = &pivot_above[(off_a + q) * p_f + r_start..(off_a + q + 1) * p_f];
        let mut sp = Vec::new();
        for (j, cell) in row_q.iter().enumerate() {
            let sl = cell.as_slice();
            if !sl.is_empty() {
                sp.push((j, sl[0].eval(d_min), sl[sl.len() - 1].eval(d_max), sl));
            }
        }
        if !sp.is_empty() {
            active_q.push(q);
        }
        pivot_sparse.push(sp);
    }
    if active_q.is_empty() {
        return;
    }

    struct RowScratch {
        c_q: Vec<Env>,
        add_buf: Vec<Seg>,
        min_buf: Vec<Seg>,
        wit_buf: Vec<WitSeg>,
        thin_sc: ThinScratch,
        dirty_j: Vec<usize>,
        dirty_bits: Vec<u64>,
    }

    let track_dirty = guard.large_front && guard.eps > 0.0;
    let dirty_words = if track_dirty { p_r.div_ceil(64) } else { 0 };

    let update_row = |sc: &mut RowScratch, row: &mut [WitEnv]| {
        let (left_part, dst) = row.split_at_mut(r_start);
        let col_p = &left_part[off_a..off_a + d_p];
        if !col_p.iter().any(WitEnv::is_finite) {
            return;
        }
        sc.c_q.clear();
        sc.c_q.resize(d_p, Env::Inf);

        for (r, col_env) in col_p.iter().enumerate() {
            let col_sl = col_env.as_slice();
            if col_sl.is_empty() {
                continue;
            }
            for &q in &active_q {
                if !has_loop_ov {
                    let t = t_p_raw[r * d_p + q];
                    if !t.is_finite() {
                        continue;
                    }
                    if col_sl.len() == 1 {
                        let s = Seg {
                            w0: col_sl[0].w0 + t,
                            l: col_sl[0].l,
                        };
                        env_min_assign_one(&mut sc.c_q[q], s, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    } else {
                        env_add_wit_const(col_sl, t, &mut sc.add_buf);
                        env_min_assign_slice(&mut sc.c_q[q], &sc.add_buf, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    }
                } else {
                    let t_sl = t_p_star[r * d_p + q].as_slice();
                    if t_sl.is_empty() {
                        continue;
                    }
                    if col_sl.len() == 1 && t_sl.len() == 1 {
                        let s = Seg {
                            w0: col_sl[0].w0 + t_sl[0].w0,
                            l: col_sl[0].l + t_sl[0].l,
                        };
                        env_min_assign_one(&mut sc.c_q[q], s, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    } else {
                        env_add_wit_and_seg(col_sl, t_sl, d_min, d_max, &mut sc.add_buf);
                        env_min_assign_slice(&mut sc.c_q[q], &sc.add_buf, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    }
                }
            }
        }

        for &q in &active_q {
            if track_dirty {
                thin_env_deferred(&mut sc.c_q[q], d_min, d_max, guard, &mut sc.thin_sc);
            }
            let cq_sl = sc.c_q[q].as_slice();
            if cq_sl.is_empty() {
                continue;
            }
            let cq_lo = cq_sl[0].eval(d_min);
            let cq_hi = cq_sl[cq_sl.len() - 1].eval(d_max);
            if cq_sl.len() == 1 {
                let cq0 = cq_sl[0];
                for &(j, w2_lo, w2_hi, w2_sl) in &pivot_sparse[q] {
                    if is_dominated_by_wit_env(cq_lo + w2_lo, cq_hi + w2_hi, &dst[j], d_min, d_max, inv_span) {
                        continue;
                    }
                    let changed = if w2_sl.len() == 1 {
                        let ws = WitSeg {
                            w0: cq0.w0 + w2_sl[0].w0,
                            l: cq0.l + w2_sl[0].l,
                            z: pivot_rank,
                        };
                        env_min_assign_wit_one(&mut dst[j], ws, d_min, d_max, guard, &mut sc.wit_buf, &mut sc.thin_sc)
                    } else {
                        env_add_seg_and_wit(cq_sl, w2_sl, d_min, d_max, &mut sc.add_buf);
                        env_min_assign_wit_new_slice(&mut dst[j], &sc.add_buf, pivot_rank, d_min, d_max, guard, &mut sc.wit_buf, &mut sc.thin_sc)
                    };
                    if track_dirty && changed {
                        let word = j >> 6;
                        let bit = 1u64 << (j & 63);
                        if (sc.dirty_bits[word] & bit) == 0 {
                            sc.dirty_bits[word] |= bit;
                            sc.dirty_j.push(j);
                        }
                    }
                }
            } else {
                for &(j, w2_lo, w2_hi, w2_sl) in &pivot_sparse[q] {
                    if is_dominated_by_wit_env(cq_lo + w2_lo, cq_hi + w2_hi, &dst[j], d_min, d_max, inv_span) {
                        continue;
                    }
                    env_add_seg_and_wit(cq_sl, w2_sl, d_min, d_max, &mut sc.add_buf);
                    let changed = env_min_assign_wit_new_slice(&mut dst[j], &sc.add_buf, pivot_rank, d_min, d_max, guard, &mut sc.wit_buf, &mut sc.thin_sc);
                    if track_dirty && changed {
                        let word = j >> 6;
                        let bit = 1u64 << (j & 63);
                        if (sc.dirty_bits[word] & bit) == 0 {
                            sc.dirty_bits[word] |= bit;
                            sc.dirty_j.push(j);
                        }
                    }
                }
            }
        }
        if track_dirty && !sc.dirty_j.is_empty() {
            for &j in &sc.dirty_j {
                thin_wit_env_deferred(&mut dst[j], d_min, d_max, guard, &mut sc.thin_sc);
                sc.dirty_bits[j >> 6] = 0;
            }
            sc.dirty_j.clear();
        }
    };

    if p_r >= 192 {
        trailing.par_chunks_mut(p_f).with_min_len(16).for_each_init(
            || RowScratch {
                c_q: Vec::with_capacity(d_p),
                add_buf: Vec::new(),
                min_buf: Vec::new(),
                wit_buf: Vec::new(),
                thin_sc: ThinScratch::default(),
                dirty_j: Vec::new(),
                dirty_bits: vec![0u64; dirty_words],
            },
            update_row,
        );
    } else {
        let mut sc = RowScratch {
            c_q: Vec::with_capacity(d_p),
            add_buf: Vec::new(),
            min_buf: Vec::new(),
            wit_buf: Vec::new(),
            thin_sc: ThinScratch::default(),
            dirty_j: Vec::new(),
            dirty_bits: vec![0u64; dirty_words],
        };
        for row in trailing.chunks_exact_mut(p_f) {
            update_row(&mut sc, row);
        }
    }
}

// ============================================================================
// Phase 2: Dual Raw/Loop `ParamFrontTurnsTd`, `ParamPinReq`, & Fast Top-Down
// ============================================================================

#[derive(Default)]
struct ParamFrontTurnsTd {
    raw_offsets: Vec<u32>,
    degs: Vec<u16>,
    raw_data: Vec<f64>,
    closed_base: Vec<u32>,
    closed_cell_off: Vec<u32>,
    closed_segs: Vec<Seg>,
}

impl ParamFrontTurnsTd {
    fn empty() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    fn build_for_supernode(
        layout: &FrontLayout,
        parent: ParamFrontTurnsTd,
        g: &Graph,
        m0: &Metric,
        dir_w0: &[f32],
        loops: &ParamLoopStore,
        junction: &[u32],
        d_min: f64,
        d_max: f64,
        mat_tmp: &mut Vec<f64>,
        turns_tmp: &mut Vec<f32>,
        env_tmp: &mut Vec<Env>,
        add_tmp: &mut Vec<Seg>,
        min_tmp: &mut Vec<Seg>,
        thin_sc: &mut ThinScratch,
    ) -> Self {
        let f = layout.f;
        let k = layout.k;
        let mut raw_offsets = Vec::with_capacity(f);
        let mut degs = Vec::with_capacity(f);
        let own_cells: usize = layout.deg[..k].iter().map(|&d| usize::from(d) * usize::from(d)).sum();
        let mut raw_data = Vec::with_capacity(own_cells + parent.raw_data.len());
        let mut closed_base = Vec::with_capacity(f);
        let mut closed_cell_off = Vec::new();
        let mut closed_segs = Vec::new();
        closed_cell_off.push(0);
        let no_guard = OnlineGuard::disabled();

        for a in 0..k {
            let r = layout.first + a as u32;
            let v = junction[r as usize];
            let d = usize::from(layout.deg[a]);
            raw_offsets.push(raw_data.len() as u32);
            degs.push(d as u16);
            if d > 0 {
                fill_raw_turns(g, m0, dir_w0, v, mat_tmp, turns_tmp);
                raw_data.extend_from_slice(mat_tmp);
                let loop_iter = loops.entries(r);
                if loop_iter.len() > 0 {
                    closed_base.push((closed_cell_off.len() - 1) as u32);
                    env_tmp.clear();
                    env_tmp.reserve(d * d);
                    for &t in mat_tmp.iter() {
                        env_tmp.push(if t.is_finite() { Env::One(Seg { w0: t, l: 0.0 }) } else { Env::Inf });
                    }
                    for (p, q, lsegs) in loop_iter {
                        add_tmp.clear();
                        for s in lsegs {
                            add_tmp.push(s.to_f64());
                        }
                        env_min_assign_slice(
                            &mut env_tmp[usize::from(p) * d + usize::from(q)],
                            add_tmp,
                            d_min,
                            d_max,
                            no_guard,
                            min_tmp,
                            thin_sc,
                        );
                    }
                    for cell in env_tmp.iter() {
                        closed_segs.extend_from_slice(cell.as_slice());
                        closed_cell_off.push(closed_segs.len() as u32);
                    }
                } else {
                    closed_base.push(u32::MAX);
                }
            } else {
                closed_base.push(u32::MAX);
            }
        }

        let base_raw = raw_data.len() as u32;
        raw_data.extend_from_slice(&parent.raw_data);
        for (&po, &pd) in parent.raw_offsets.iter().zip(&parent.degs) {
            raw_offsets.push(base_raw + po);
            degs.push(pd);
        }
        let base_ccell = (closed_cell_off.len() - 1) as u32;
        let base_cseg = closed_segs.len() as u32;
        if parent.closed_cell_off.len() > 1 {
            closed_segs.extend_from_slice(&parent.closed_segs);
            for &co in &parent.closed_cell_off[1..] {
                closed_cell_off.push(base_cseg + co);
            }
        }
        for &pb in &parent.closed_base {
            if pb == u32::MAX {
                closed_base.push(u32::MAX);
            } else {
                closed_base.push(base_ccell + pb);
            }
        }

        Self {
            raw_offsets,
            degs,
            raw_data,
            closed_base,
            closed_cell_off,
            closed_segs,
        }
    }

    #[inline(always)]
    fn has_loops(&self, local_idx: usize) -> bool {
        self.closed_base[local_idx] != u32::MAX
    }

    #[inline(always)]
    fn raw_turns(&self, local_idx: usize) -> &[f64] {
        let off = self.raw_offsets[local_idx] as usize;
        let d = usize::from(self.degs[local_idx]);
        &self.raw_data[off..off + d * d]
    }

    #[inline(always)]
    fn closed_cell(&self, local_idx: usize, p: usize, q: usize) -> &[Seg] {
        let base = self.closed_base[local_idx] as usize;
        debug_assert_ne!(base, u32::MAX as usize);
        let d = usize::from(self.degs[local_idx]);
        let ci = base + p * d + q;
        &self.closed_segs[self.closed_cell_off[ci] as usize..self.closed_cell_off[ci + 1] as usize]
    }

    #[inline(always)]
    fn cell_slice<'a>(&'a self, local_idx: usize, p: usize, q: usize, one_buf: &'a mut Seg) -> &'a [Seg] {
        if self.has_loops(local_idx) {
            self.closed_cell(local_idx, p, q)
        } else {
            let d = usize::from(self.degs[local_idx]);
            let t = self.raw_data[self.raw_offsets[local_idx] as usize + p * d + q];
            if t.is_finite() {
                *one_buf = Seg { w0: t, l: 0.0 };
                std::slice::from_ref(one_buf)
            } else {
                &[]
            }
        }
    }

    fn extract_child(&self, v_map: &ChildVertexMap, f: usize) -> Self {
        let verts: Vec<usize> = match *v_map {
            ChildVertexMap::ExactSuffix { v_base } => (v_base..f).collect(),
            ChildVertexMap::Mapped(ref vs) => vs.iter().map(|&u| u as usize).collect(),
        };
        if verts.is_empty() {
            return Self::empty();
        }
        let mut raw_offsets = Vec::with_capacity(verts.len());
        let mut degs = Vec::with_capacity(verts.len());
        let mut raw_data = Vec::new();
        let mut closed_base = Vec::with_capacity(verts.len());
        let mut closed_cell_off = Vec::new();
        let mut closed_segs = Vec::new();
        closed_cell_off.push(0);

        for l in verts {
            let d = usize::from(self.degs[l]);
            raw_offsets.push(raw_data.len() as u32);
            degs.push(d as u16);
            raw_data.extend_from_slice(self.raw_turns(l));
            if self.has_loops(l) {
                closed_base.push((closed_cell_off.len() - 1) as u32);
                let start_c = self.closed_base[l] as usize;
                for c in start_c..start_c + d * d {
                    closed_segs.extend_from_slice(&self.closed_segs[self.closed_cell_off[c] as usize..self.closed_cell_off[c + 1] as usize]);
                    closed_cell_off.push(closed_segs.len() as u32);
                }
            } else {
                closed_base.push(u32::MAX);
            }
        }
        Self {
            raw_offsets,
            degs,
            raw_data,
            closed_base,
            closed_cell_off,
            closed_segs,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct ParamPinReq {
    z: u32,
    z_tin: u32,
    x: u32,
    y: u32,
    w0: f32,
    l: f32,
    a_dir: u16,
    b: u16,
}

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
fn push_param_pin_req(
    z: u32,
    x: u32,
    y: u32,
    w0: f32,
    l: f32,
    a_dir: u16,
    b: u16,
    sn: &SupernodeTree,
    tin: &[u32],
    tin_s: u32,
    first: u32,
    k: usize,
    cur_j: usize,
    own_pins: &mut Vec<Vec<ParamPinReq>>,
    desc_pins: &mut Vec<ParamPinReq>,
) {
    debug_assert!(z < x, "witness rank {z} must be strictly below {x}");
    let z_tin = tin[sn.supernode_of(z) as usize];
    let req = ParamPinReq {
        z,
        z_tin,
        x,
        y,
        w0,
        l,
        a_dir,
        b,
    };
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

#[inline]
#[allow(clippy::too_many_arguments)]
fn seg_matches_mperf_raw(tu: f64, seg: Seg, tv: f64, mp: &[Seg], d_lo: f64, d_hi: f64, d_min: f64, d_max: f64, pin_rungs: &[f64]) -> bool {
    if mp.is_empty() {
        return false;
    }
    let line = Seg {
        w0: tu + seg.w0 + tv,
        l: seg.l,
    };
    let min_width = 1e-12 * (d_hi - d_lo).max(1e-12);
    let nm = mp.len();
    if nm == 1 {
        let m0 = mp[0];
        let d_mid = 0.5 * (d_lo + d_hi);
        let mv = m0.eval(d_mid);
        if line.eval(d_mid) <= mv + PHASE2_MATCH_REL * mv.max(1.0) {
            return true;
        }
        let mv_lo = m0.eval(d_lo);
        if line.eval(d_lo) <= mv_lo + PHASE2_MATCH_REL * mv_lo.max(1.0) {
            return true;
        }
        let mv_hi = m0.eval(d_hi);
        return line.eval(d_hi) <= mv_hi + PHASE2_MATCH_REL * mv_hi.max(1.0);
    }

    for &r in pin_rungs {
        if r >= d_lo - 1e-9 && r <= d_hi + 1e-9 {
            let mv = eval_slice(mp, r);
            if line.eval(r) <= mv + PHASE2_MATCH_REL * mv.max(1.0) {
                return true;
            }
        }
    }

    let mut m_lo = d_min;
    for mi in 0..nm {
        let m_hi = if mi + 1 < nm { seg_intersect(mp[mi], mp[mi + 1]) } else { d_max };
        let u = d_lo.max(m_lo);
        let v = d_hi.min(m_hi);
        if v > u + min_width {
            let d_mid = 0.5 * (u + v);
            let mv = mp[mi].eval(d_mid);
            if line.eval(d_mid) <= mv + PHASE2_MATCH_REL * mv.max(1.0) {
                return true;
            }
        }
        if m_hi >= d_hi {
            break;
        }
        m_lo = m_hi;
    }
    false
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn seg_matches_mperf_general(
    tu: &[Seg],
    seg: Seg,
    tv: &[Seg],
    mp: &[Seg],
    d_lo: f64,
    d_hi: f64,
    d_min: f64,
    d_max: f64,
    pin_rungs: &[f64],
    tuv_buf: &mut Vec<Seg>,
) -> bool {
    if tu.is_empty() || tv.is_empty() || mp.is_empty() {
        return false;
    }
    if tu.len() == 1 && tv.len() == 1 {
        let line = Seg {
            w0: tu[0].w0 + seg.w0 + tv[0].w0,
            l: tu[0].l + seg.l + tv[0].l,
        };
        return seg_matches_mperf_raw(0.0, line, 0.0, mp, d_lo, d_hi, d_min, d_max, pin_rungs);
    }
    env_add_slices(tu, tv, d_min, d_max, tuv_buf);
    for s in tuv_buf.iter_mut() {
        *s = s.add(seg);
    }
    for &r in pin_rungs {
        if r >= d_lo - 1e-9 && r <= d_hi + 1e-9 {
            let mv = eval_slice(mp, r);
            if eval_slice(tuv_buf, r) <= mv + PHASE2_MATCH_REL * mv.max(1.0) {
                return true;
            }
        }
    }
    let min_width = 1e-12 * (d_hi - d_lo).max(1e-12);
    let nt = tuv_buf.len();
    let nm = mp.len();
    let mut ti = 0usize;
    let mut mi = 0usize;
    let mut cur = d_min;
    while ti < nt && mi < nm && cur < d_hi {
        let t_hi = if ti + 1 < nt { seg_intersect(tuv_buf[ti], tuv_buf[ti + 1]) } else { d_max };
        let m_hi = if mi + 1 < nm { seg_intersect(mp[mi], mp[mi + 1]) } else { d_max };
        let next = t_hi.min(m_hi);
        let u = d_lo.max(cur);
        let v = d_hi.min(next);
        if v > u + min_width {
            let d_mid = 0.5 * (u + v);
            let mv = mp[mi].eval(d_mid);
            if tuv_buf[ti].eval(d_mid) <= mv + PHASE2_MATCH_REL * mv.max(1.0) {
                return true;
            }
        }
        cur = next;
        if t_hi <= m_hi + 1e-12 {
            ti += 1;
        }
        if m_hi <= t_hi + 1e-12 {
            mi += 1;
        }
    }
    false
}

#[derive(Default)]
struct TdFilterScratch {
    a_pb: Vec<Env>,
    m_perf_blk: Vec<Env>,
    add_buf: Vec<Seg>,
    min_buf: Vec<Seg>,
    tuv_buf: Vec<Seg>,
    thin_sc: ThinScratch,
    kept_tmp: Vec<WitSegF32>,
    kept_pin_tmp: Vec<bool>,
    thin_segs_tmp: Vec<Seg>,
}

/// Phase-2 perfect pruning + rung-pinned `td_eps` thinning BEFORE emitting `PinReq`s.
/// Returns `pruned_entries`.
#[allow(clippy::too_many_arguments)]
fn filter_and_thin_arc_flat(
    basic_meta: &[FlatEntryMeta],
    basic_segs: &[WitSegF32],
    pin_segs: Option<&[bool]>,
    can_skip_filter: bool,
    m_perf_full: &[Env],
    p_f: usize,
    row_off: usize,
    col_off: usize,
    d_u: usize,
    d_v: usize,
    front_turns: &ParamFrontTurnsTd,
    u_local: usize,
    v_local: usize,
    d_min: f64,
    d_max: f64,
    td_eps: f64,
    pin_rungs: &[f64],
    guard: OnlineGuard<'_>,
    sc: &mut TdFilterScratch,
    out_meta: &mut Vec<FlatEntryMeta>,
    out_segs: &mut Vec<WitSegF32>,
) -> Result<u64> {
    if basic_meta.is_empty() || d_u == 0 || d_v == 0 {
        return Ok(0);
    }

    let mut pruned_e = 0u64;

    let emit_thinned = |a: u16,
                        b: u16,
                        kept: &[WitSegF32],
                        kept_pin: &[bool],
                        thin_segs_tmp: &mut Vec<Seg>,
                        thin_sc: &mut ThinScratch,
                        out_meta: &mut Vec<FlatEntryMeta>,
                        out_segs: &mut Vec<WitSegF32>|
     -> Result<()> {
        if kept.is_empty() {
            return Ok(());
        }
        let seg_start = u32::try_from(out_segs.len()).context("TD arc segments overflow u32")?;
        if td_eps > 0.0 && kept.len() > 1 {
            thin_segs_tmp.clear();
            thin_segs_tmp.reserve(kept.len());
            for s in kept {
                thin_segs_tmp.push(s.seg());
            }
            let mask = kept_pin.iter().any(|&p| p).then_some(kept_pin);
            env_thin_rel_pinned_indices(thin_segs_tmp, d_min, d_max, td_eps, pin_rungs, mask, thin_sc);
            for &ci in &thin_sc.chosen {
                out_segs.push(kept[ci]);
            }
        } else {
            out_segs.extend_from_slice(kept);
        }
        let seg_len = u16::try_from(out_segs.len() - seg_start as usize).context("TD arc segment count exceeds u16::MAX")?;
        out_meta.push(FlatEntryMeta { a, b, seg_start, seg_len });
        Ok(())
    };

    if can_skip_filter {
        for e in basic_meta {
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            let segs = &basic_segs[lo..hi];
            if td_eps <= 0.0 || segs.len() <= 1 {
                let seg_start = u32::try_from(out_segs.len()).context("TD arc segments overflow u32")?;
                out_segs.extend_from_slice(segs);
                out_meta.push(FlatEntryMeta {
                    a: e.a,
                    b: e.b,
                    seg_start,
                    seg_len: e.seg_len,
                });
            } else {
                sc.kept_pin_tmp.clear();
                if let Some(ps) = pin_segs {
                    sc.kept_pin_tmp.extend_from_slice(&ps[lo..hi]);
                } else {
                    sc.kept_pin_tmp.resize(segs.len(), false);
                }
                emit_thinned(e.a, e.b, segs, &sc.kept_pin_tmp, &mut sc.thin_segs_tmp, &mut sc.thin_sc, out_meta, out_segs)?;
            }
        }
        return Ok(0);
    }

    if let Some(ps) = pin_segs {
        let mut all_pinned = true;
        'chk: for e in basic_meta {
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            if !ps[lo..hi].iter().all(|&p| p) {
                all_pinned = false;
                break 'chk;
            }
        }
        if all_pinned {
            for e in basic_meta {
                let lo = e.seg_start as usize;
                let hi = lo + usize::from(e.seg_len);
                let seg_start = u32::try_from(out_segs.len()).context("TD arc segments overflow u32")?;
                out_segs.extend_from_slice(&basic_segs[lo..hi]);
                out_meta.push(FlatEntryMeta {
                    a: e.a,
                    b: e.b,
                    seg_start,
                    seg_len: e.seg_len,
                });
            }
            return Ok(0);
        }
    }

    let u_loops = front_turns.has_loops(u_local);
    let v_loops = front_turns.has_loops(v_local);
    let cells = d_u * d_v;
    sc.a_pb.clear();
    sc.a_pb.resize(cells, Env::Inf);
    sc.m_perf_blk.clear();
    sc.m_perf_blk.resize(cells, Env::Inf);

    if !u_loops && !v_loops {
        let tu_raw = front_turns.raw_turns(u_local);
        let tv_raw = front_turns.raw_turns(v_local);

        for a in 0..d_u {
            let base = (row_off + a) * p_f + col_off;
            for b in 0..d_v {
                let w_sl = m_perf_full[base + b].as_slice();
                if w_sl.is_empty() {
                    continue;
                }
                if w_sl.len() == 1 {
                    let w0 = w_sl[0];
                    for p in 0..d_u {
                        let tu = tu_raw[p * d_u + a];
                        if !tu.is_finite() {
                            continue;
                        }
                        let cand = Seg { w0: w0.w0 + tu, l: w0.l };
                        env_min_assign_one(&mut sc.a_pb[p * d_v + b], cand, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    }
                } else {
                    for p in 0..d_u {
                        let tu = tu_raw[p * d_u + a];
                        if !tu.is_finite() {
                            continue;
                        }
                        env_add_const(w_sl, tu, &mut sc.add_buf);
                        env_min_assign_slice(&mut sc.a_pb[p * d_v + b], &sc.add_buf, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    }
                }
            }
        }

        for p in 0..d_u {
            for b in 0..d_v {
                let a_sl = sc.a_pb[p * d_v + b].as_slice();
                if a_sl.is_empty() {
                    continue;
                }
                let tv_row = &tv_raw[b * d_v..(b + 1) * d_v];
                if a_sl.len() == 1 {
                    let a0 = a_sl[0];
                    for (q, &tv) in tv_row.iter().enumerate() {
                        if !tv.is_finite() {
                            continue;
                        }
                        let cand = Seg { w0: a0.w0 + tv, l: a0.l };
                        env_min_assign_one(&mut sc.m_perf_blk[p * d_v + q], cand, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                    }
                } else {
                    for (q, &tv) in tv_row.iter().enumerate() {
                        if !tv.is_finite() {
                            continue;
                        }
                        env_add_const(a_sl, tv, &mut sc.add_buf);
                        env_min_assign_slice(
                            &mut sc.m_perf_blk[p * d_v + q],
                            &sc.add_buf,
                            d_min,
                            d_max,
                            guard,
                            &mut sc.min_buf,
                            &mut sc.thin_sc,
                        );
                    }
                }
            }
        }

        for e in basic_meta {
            let a = usize::from(e.a);
            let b = usize::from(e.b);
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            let segs = &basic_segs[lo..hi];
            let ns = segs.len();
            let tv_row = &tv_raw[b * d_v..(b + 1) * d_v];

            sc.kept_tmp.clear();
            sc.kept_pin_tmp.clear();
            let mut d_lo = d_min;
            for si in 0..ns {
                let s = segs[si];
                let s64 = s.seg();
                let d_hi = if si + 1 < ns {
                    seg_intersect(s64, segs[si + 1].seg()).clamp(d_lo, d_max)
                } else {
                    d_max
                };
                let is_pinned = pin_segs.is_some_and(|ps| ps[lo + si]);
                let keep = if is_pinned {
                    true
                } else {
                    let mut matched = false;
                    'pq: for p in 0..d_u {
                        let tu = tu_raw[p * d_u + a];
                        if !tu.is_finite() {
                            continue;
                        }
                        for (q, &tv) in tv_row.iter().enumerate() {
                            if !tv.is_finite() {
                                continue;
                            }
                            let mp = sc.m_perf_blk[p * d_v + q].as_slice();
                            if seg_matches_mperf_raw(tu, s64, tv, mp, d_lo, d_hi, d_min, d_max, pin_rungs) {
                                matched = true;
                                break 'pq;
                            }
                        }
                    }
                    matched
                };
                if keep {
                    sc.kept_tmp.push(s);
                    sc.kept_pin_tmp.push(is_pinned);
                }
                d_lo = d_hi;
            }
            if sc.kept_tmp.is_empty() {
                pruned_e += 1;
            } else {
                emit_thinned(
                    e.a,
                    e.b,
                    &sc.kept_tmp,
                    &sc.kept_pin_tmp,
                    &mut sc.thin_segs_tmp,
                    &mut sc.thin_sc,
                    out_meta,
                    out_segs,
                )?;
            }
        }
    } else {
        let mut one_u = Seg { w0: 0.0, l: 0.0 };
        let mut one_v = Seg { w0: 0.0, l: 0.0 };

        for a in 0..d_u {
            let base = (row_off + a) * p_f + col_off;
            for b in 0..d_v {
                let w_sl = m_perf_full[base + b].as_slice();
                if w_sl.is_empty() {
                    continue;
                }
                for p in 0..d_u {
                    let tu = front_turns.cell_slice(u_local, p, a, &mut one_u);
                    if tu.is_empty() {
                        continue;
                    }
                    env_add_slices(tu, w_sl, d_min, d_max, &mut sc.add_buf);
                    env_min_assign_slice(&mut sc.a_pb[p * d_v + b], &sc.add_buf, d_min, d_max, guard, &mut sc.min_buf, &mut sc.thin_sc);
                }
            }
        }
        for p in 0..d_u {
            for b in 0..d_v {
                let a_sl = sc.a_pb[p * d_v + b].as_slice();
                if a_sl.is_empty() {
                    continue;
                }
                for q in 0..d_v {
                    let tv = front_turns.cell_slice(v_local, b, q, &mut one_v);
                    if tv.is_empty() {
                        continue;
                    }
                    env_add_slices(a_sl, tv, d_min, d_max, &mut sc.add_buf);
                    env_min_assign_slice(
                        &mut sc.m_perf_blk[p * d_v + q],
                        &sc.add_buf,
                        d_min,
                        d_max,
                        guard,
                        &mut sc.min_buf,
                        &mut sc.thin_sc,
                    );
                }
            }
        }

        for e in basic_meta {
            let a = usize::from(e.a);
            let b = usize::from(e.b);
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            let segs = &basic_segs[lo..hi];
            let ns = segs.len();

            sc.kept_tmp.clear();
            sc.kept_pin_tmp.clear();
            let mut d_lo = d_min;
            for si in 0..ns {
                let s = segs[si];
                let s64 = s.seg();
                let d_hi = if si + 1 < ns {
                    seg_intersect(s64, segs[si + 1].seg()).clamp(d_lo, d_max)
                } else {
                    d_max
                };
                let is_pinned = pin_segs.is_some_and(|ps| ps[lo + si]);
                let keep = if is_pinned {
                    true
                } else {
                    let mut matched = false;
                    'pq: for p in 0..d_u {
                        let tu = front_turns.cell_slice(u_local, p, a, &mut one_u);
                        if tu.is_empty() {
                            continue;
                        }
                        for q in 0..d_v {
                            let tv = front_turns.cell_slice(v_local, b, q, &mut one_v);
                            if tv.is_empty() {
                                continue;
                            }
                            let mp = sc.m_perf_blk[p * d_v + q].as_slice();
                            if seg_matches_mperf_general(tu, s64, tv, mp, d_lo, d_hi, d_min, d_max, pin_rungs, &mut sc.tuv_buf) {
                                matched = true;
                                break 'pq;
                            }
                        }
                    }
                    matched
                };
                if keep {
                    sc.kept_tmp.push(s);
                    sc.kept_pin_tmp.push(is_pinned);
                }
                d_lo = d_hi;
            }
            if sc.kept_tmp.is_empty() {
                pruned_e += 1;
            } else {
                emit_thinned(
                    e.a,
                    e.b,
                    &sc.kept_tmp,
                    &sc.kept_pin_tmp,
                    &mut sc.thin_segs_tmp,
                    &mut sc.thin_sc,
                    out_meta,
                    out_segs,
                )?;
            }
        }
    }

    Ok(pruned_e)
}

struct ParamTdWorker {
    layout: FrontLayout,
    rank_basic: DecodedRankFlat,
    small_m_perf: Vec<Env>,
    small_m_bounds: Vec<[f32; 3]>,
    mat_tmp: Vec<f64>,
    turns_tmp: Vec<f32>,
    env_tmp: Vec<Env>,
    add_buf: Vec<Seg>,
    min_buf: Vec<Seg>,
    thin_sc: ThinScratch,
    xu_rows: Vec<Vec<(usize, Env)>>,
    ux_k: Vec<usize>,
    ux_col_off: Vec<u32>,
    ux_cols: Vec<(usize, Env)>,
    acc_env: Vec<Env>,
    pin_up_seg: Vec<bool>,
    pin_dn_seg: Vec<bool>,
    filter_sc: TdFilterScratch,
    kept_up_meta: Vec<FlatEntryMeta>,
    kept_up_segs: Vec<WitSegF32>,
    kept_dn_meta: Vec<FlatEntryMeta>,
    kept_dn_segs: Vec<WitSegF32>,
    encode_sc: V3EncodeScratch,
    bucket_writer: BucketWriterV3,
    missing_witnesses: u64,
}

impl ParamTdWorker {
    fn new(num_buckets: usize) -> Self {
        Self {
            layout: FrontLayout::default(),
            rank_basic: DecodedRankFlat::default(),
            small_m_perf: Vec::new(),
            small_m_bounds: Vec::new(),
            mat_tmp: Vec::new(),
            turns_tmp: Vec::new(),
            env_tmp: Vec::new(),
            add_buf: Vec::new(),
            min_buf: Vec::new(),
            thin_sc: ThinScratch::default(),
            xu_rows: Vec::new(),
            ux_k: Vec::new(),
            ux_col_off: Vec::new(),
            ux_cols: Vec::new(),
            acc_env: Vec::new(),
            pin_up_seg: Vec::new(),
            pin_dn_seg: Vec::new(),
            filter_sc: TdFilterScratch::default(),
            kept_up_meta: Vec::new(),
            kept_up_segs: Vec::new(),
            kept_dn_meta: Vec::new(),
            kept_dn_segs: Vec::new(),
            encode_sc: V3EncodeScratch::default(),
            bucket_writer: BucketWriterV3::new(num_buckets),
            missing_witnesses: 0,
        }
    }
}

struct ParamTdCtx<'a, 'g> {
    g: &'g Graph,
    m0: &'a Metric<'g>,
    dir_w0: &'a [f32],
    h: &'a Hierarchy,
    junction: &'a [u32],
    sn: &'a SupernodeTree,
    plan: &'a ChunkPlan,
    tin: &'a [u32],
    sn_is_large: &'a [u64],
    loops: &'a ParamLoopStore,
    spill: &'a ParamSpillReader,
    rank_to_pos: &'a [u32],
    hot_count: usize,
    d_min: f64,
    d_max: f64,
    td_eps: f64,
    online_eps: f64,
    online_min_segs: usize,
    pin_rungs: &'a [f64],
    perfect_prune: bool,
    out_buckets: &'a OutputBucketsV3,
    latch: &'a StopLatch<'a>,
    workers: WorkerPool<ParamTdWorker>,
}

impl ParamTdCtx<'_, '_> {
    #[inline(always)]
    fn guard_for_sn(&self, sn_id: u32) -> OnlineGuard<'_> {
        let s = sn_id as usize;
        let large_front = (self.sn_is_large[s >> 6] & (1u64 << (s & 63))) != 0;
        OnlineGuard {
            eps: self.online_eps,
            large_front,
            min_segs: self.online_min_segs,
            pin_rungs: self.pin_rungs,
        }
    }
}

struct ParamTdChildInput {
    perf: FlatEnvMat,
    turns: ParamFrontTurnsTd,
    pins: Vec<ParamPinReq>,
}

/// Returns `Ok(None)` if cancelled, else `Ok(Some(missing_witnesses))`.
#[allow(clippy::too_many_arguments)]
fn run_param_top_down(
    g: &Graph,
    m0: &Metric<'_>,
    dir_w0: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    sn: &SupernodeTree,
    plan: &ChunkPlan,
    td_scalar_budget: usize,
    sn_is_large: &[u64],
    loops: &ParamLoopStore,
    spill: &ParamSpillReader,
    rank_to_pos: &[u32],
    hot_count: usize,
    d_min: f64,
    d_max: f64,
    td_eps: f64,
    online_eps: f64,
    online_min_segs: usize,
    pin_rungs: &[f64],
    perfect_prune: bool,
    out_buckets: &OutputBucketsV3,
    latch: &StopLatch<'_>,
) -> Result<Option<u64>> {
    let tin = build_tin(sn);
    let ctx = ParamTdCtx {
        g,
        m0,
        dir_w0,
        h,
        junction,
        sn,
        plan,
        tin: &tin,
        sn_is_large,
        loops,
        spill,
        rank_to_pos,
        hot_count,
        d_min,
        d_max,
        td_eps,
        online_eps,
        online_min_segs,
        pin_rungs,
        perfect_prune,
        out_buckets,
        latch,
        workers: WorkerPool::new(),
    };

    eval_td_roots(&ctx, sn.roots(), td_scalar_budget, 0)?;

    let mut missing = 0u64;
    for mut w in ctx.workers.into_inner() {
        missing += w.missing_witnesses;
        if !latch.is_stopped() {
            w.bucket_writer.flush_all(out_buckets)?;
        }
    }
    if latch.is_stopped() {
        return Ok(None);
    }
    Ok(Some(missing))
}

fn eval_td_roots(ctx: &ParamTdCtx<'_, '_>, roots: &[u32], budget: usize, par_depth: u32) -> Result<()> {
    if roots.is_empty() || ctx.latch.poll() {
        return Ok(());
    }
    if par_depth < MAX_PAR_DEPTH
        && let Some(split) = plan_parallel_split(roots, ctx.sn, ctx.plan, budget, false)
    {
        let (l, r) = rayon::join(
            || eval_td_roots(ctx, &roots[..split.mid], split.left_budget, par_depth + 1),
            || eval_td_roots(ctx, &roots[split.mid..], split.right_budget, par_depth + 1),
        );
        l?;
        r?;
        return Ok(());
    }
    for &r in roots {
        if ctx.latch.poll() {
            return Ok(());
        }
        eval_td_subtree(ctx, r, FlatEnvMat::empty(), ParamFrontTurnsTd::empty(), Vec::new(), budget, par_depth + 1)?;
    }
    Ok(())
}

fn eval_td_children(ctx: &ParamTdCtx<'_, '_>, children: &[u32], mut inputs: Vec<ParamTdChildInput>, budget: usize, par_depth: u32) -> Result<()> {
    if children.is_empty() || ctx.latch.poll() {
        return Ok(());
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
        l?;
        r?;
        return Ok(());
    }
    let mut rem_scalar: usize = inputs
        .iter()
        .zip(children.iter())
        .map(|(i, &c)| (i.perf.bytes() / 24).max(ctx.plan.td_cb(c) as usize))
        .sum();
    for (&c, inp) in children.iter().zip(inputs) {
        if ctx.latch.poll() {
            return Ok(());
        }
        let cb_est = (inp.perf.bytes() / 24).max(ctx.plan.td_cb(c) as usize);
        rem_scalar = rem_scalar.saturating_sub(cb_est);
        eval_td_subtree(ctx, c, inp.perf, inp.turns, inp.pins, budget.saturating_sub(rem_scalar), par_depth + 1)?;
    }
    Ok(())
}

fn eval_td_subtree(
    ctx: &ParamTdCtx<'_, '_>,
    mut sn_id: u32,
    mut parent_perf: FlatEnvMat,
    mut parent_turns: ParamFrontTurnsTd,
    mut incoming_pins: Vec<ParamPinReq>,
    budget: usize,
    par_depth: u32,
) -> Result<()> {
    if ctx.latch.poll() {
        return Ok(());
    }
    let num_buckets = ctx.out_buckets.num_buckets();
    let mut worker = ctx.workers.checkout(|_| Ok(ParamTdWorker::new(num_buckets)))?;
    loop {
        if ctx.latch.poll() {
            return Ok(());
        }
        if !ctx.plan.is_big(sn_id) || par_depth >= MAX_PAR_DEPTH {
            return eval_td_iterative(ctx, &mut worker, sn_id, parent_perf, parent_turns, incoming_pins);
        }
        debug_assert!(ctx.plan.is_chunk_root(sn_id));
        let chunk = ctx.spill.load_chunk(sn_id)?;
        let mut child_inputs = solve_supernode_param(ctx, &mut worker, sn_id, parent_perf, parent_turns, incoming_pins, &chunk)?;
        drop(chunk);
        if ctx.latch.is_stopped() {
            return Ok(());
        }
        let ch = ctx.sn.children(sn_id);
        if ch.is_empty() {
            return Ok(());
        }
        let n_big = ch.partition_point(|&c| ctx.plan.is_big(c));
        let light_tris: u64 = if ch.len() > 1 && n_big == 1 {
            ch[1..].iter().map(|&c| ctx.sn.subtree_tris(c)).sum()
        } else {
            0
        };
        if ch.len() == 1 || (n_big == 1 && light_tris < ctx.plan.cfg.par_min_tris) {
            for (&lc, inp) in ch[1..].iter().zip(child_inputs.drain(1..)) {
                eval_td_iterative(ctx, &mut worker, lc, inp.perf, inp.turns, inp.pins)?;
                if ctx.latch.is_stopped() {
                    return Ok(());
                }
            }
            let heavy = child_inputs.pop().unwrap();
            sn_id = ch[0];
            parent_perf = heavy.perf;
            parent_turns = heavy.turns;
            incoming_pins = heavy.pins;
            continue;
        }
        drop(worker);
        return eval_td_children(ctx, ch, child_inputs, budget, par_depth);
    }
}

struct TdIterTask {
    sn: u32,
    perf: FlatEnvMat,
    turns: ParamFrontTurnsTd,
    pins: Vec<ParamPinReq>,
    chunk: Option<Rc<ParamLoadedChunk>>,
}

fn eval_td_iterative(
    ctx: &ParamTdCtx<'_, '_>,
    worker: &mut ParamTdWorker,
    root_sn: u32,
    root_perf: FlatEnvMat,
    root_turns: ParamFrontTurnsTd,
    root_pins: Vec<ParamPinReq>,
) -> Result<()> {
    debug_assert!(ctx.plan.is_chunk_root(root_sn));
    let mut stack = Vec::with_capacity(64);
    stack.push(TdIterTask {
        sn: root_sn,
        perf: root_perf,
        turns: root_turns,
        pins: root_pins,
        chunk: None,
    });
    let mut iter_count = 0u32;
    while let Some(task) = stack.pop() {
        iter_count = iter_count.wrapping_add(1);
        if (iter_count & 255) == 0 && ctx.latch.poll() {
            return Ok(());
        }
        let chunk = match task.chunk {
            Some(c) => c,
            None => Rc::new(ctx.spill.load_chunk(task.sn)?),
        };
        let mut child_inputs = solve_supernode_param(ctx, worker, task.sn, task.perf, task.turns, task.pins, &chunk)?;
        if ctx.latch.is_stopped() {
            return Ok(());
        }
        let ch = ctx.sn.children(task.sn);
        if ch.len() == 1 {
            let c = ch[0];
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
        let mut opts: Vec<Option<ParamTdChildInput>> = child_inputs.into_iter().map(Some).collect();
        for i in (0..ch.len()).rev() {
            let c = ch[i];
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
        for i in (0..ch.len()).rev() {
            if let Some(inp) = opts[i].take() {
                stack.push(TdIterTask {
                    sn: ch[i],
                    perf: inp.perf,
                    turns: inp.turns,
                    pins: inp.pins,
                    chunk: Some(Rc::clone(&chunk)),
                });
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn solve_supernode_param(
    ctx: &ParamTdCtx<'_, '_>,
    worker: &mut ParamTdWorker,
    sn_id: u32,
    parent_perf: FlatEnvMat,
    parent_turns: ParamFrontTurnsTd,
    incoming_pins: Vec<ParamPinReq>,
    chunk: &ParamLoadedChunk,
) -> Result<Vec<ParamTdChildInput>> {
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
    let guard = ctx.guard_for_sn(sn_id);

    let use_small = p_f <= SMALL_FRONT_PORTS;
    let cells = if ctx.perfect_prune { p_f * p_f } else { 0 };
    let d_gm = (ctx.d_min * ctx.d_max).sqrt();
    let d_q1 = (ctx.d_min * d_gm).sqrt();
    let d_q3 = (d_gm * ctx.d_max).sqrt();
    let inv_lo = 1.0 / (d_gm - ctx.d_min);
    let inv_hi = 1.0 / (ctx.d_max - d_gm);
    let mut big_m_perf: Vec<Env>;
    let mut big_m_bounds: Vec<[f32; 3]> = if ctx.perfect_prune && !use_small {
        vec![[f32::INFINITY; 3]; cells]
    } else {
        Vec::new()
    };
    let m_perf: &mut [Env] = if !ctx.perfect_prune {
        &mut []
    } else if use_small {
        worker.small_m_perf.clear();
        worker.small_m_perf.resize(cells, Env::Inf);
        &mut worker.small_m_perf
    } else {
        big_m_perf = vec![Env::Inf; cells];
        &mut big_m_perf
    };
    let m_bounds: &mut [[f32; 3]] = if !ctx.perfect_prune {
        &mut []
    } else if use_small {
        worker.small_m_bounds.clear();
        worker.small_m_bounds.resize(cells, [f32::INFINITY; 3]);
        &mut worker.small_m_bounds
    } else {
        &mut big_m_bounds
    };
    if ctx.perfect_prune && p_u > 0 {
        debug_assert_eq!(parent_perf.p_u, p_u);
        for i in 0..p_u {
            let dst = (p_s + i) * p_f + p_s;
            for j in 0..p_u {
                let sl = parent_perf.cell(i, j);
                if !sl.is_empty() {
                    let e = Env::from_slice(sl);
                    m_bounds[dst + j] = env_bounds_lb(&e, ctx.d_min, d_gm, ctx.d_max);
                    m_perf[dst + j] = e;
                }
            }
        }
    }
    drop(parent_perf);

    let front_turns = ParamFrontTurnsTd::build_for_supernode(
        &worker.layout,
        parent_turns,
        ctx.g,
        ctx.m0,
        ctx.dir_w0,
        ctx.loops,
        ctx.junction,
        ctx.d_min,
        ctx.d_max,
        &mut worker.mat_tmp,
        &mut worker.turns_tmp,
        &mut worker.env_tmp,
        &mut worker.add_buf,
        &mut worker.min_buf,
        &mut worker.thin_sc,
    );

    let mut own_pins: Vec<Vec<ParamPinReq>> = Vec::new();
    let mut desc_pins: Vec<ParamPinReq> = Vec::new();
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
    let mut up_col_dirty: Vec<AtomicU8> = Vec::new();
    let mut dn_row_dirty: Vec<AtomicU8> = Vec::new();

    for j in (0..k).rev() {
        if !use_small && (j & 15) == 0 && ctx.latch.poll() {
            return Ok(Vec::new());
        }
        let x = first + j as u32;
        let node_id = ctx.junction[x as usize];
        let parent_rank = ctx.h.parent[x as usize];
        let d_x = usize::from(worker.layout.deg[j]);
        let off_j = worker.layout.off[j] as usize;
        let r_start = worker.layout.off[j + 1] as usize;
        let du = f - (j + 1);
        let p_a = p_f - r_start;

        worker.rank_basic.decode_rank(sn_bytes, k, j, x, du);

        // 2.1 Resolve incoming witness `ParamPinReq`s for `x` at exact segment granularity.
        worker.pin_up_seg.clear();
        worker.pin_dn_seg.clear();
        let has_own_pins = !own_pins.is_empty() && !own_pins[j].is_empty();
        if has_own_pins {
            worker.pin_up_seg.resize(worker.rank_basic.up_segs.len(), false);
            worker.pin_dn_seg.resize(worker.rank_basic.dn_segs.len(), false);
            let pins_for_x = std::mem::take(&mut own_pins[j]);
            let x_has_loops = front_turns.has_loops(j);
            let tx_raw = front_turns.raw_turns(j);
            let mut one_t = Seg { w0: 0.0, l: 0.0 };

            for req in pins_for_x {
                debug_assert_eq!(req.z, x);
                let ix = pos_in_up_of_rank(x, end, sep, req.x);
                let iy = if req.y == req.x { ix } else { pos_in_up_of_rank(x, end, sep, req.y) };
                let upward = (req.a_dir & PIN_UP_BIT) != 0;
                let a = req.a_dir & PIN_PORT_MASK;
                let b = req.b;
                let (i_dn, i_up) = if upward { (ix, iy) } else { (iy, ix) };

                let dn_elo = worker.rank_basic.dn_arc_off[i_dn] as usize;
                let dn_ehi = worker.rank_basic.dn_arc_off[i_dn + 1] as usize;
                let up_elo = worker.rank_basic.up_arc_off[i_up] as usize;
                let up_ehi = worker.rank_basic.up_arc_off[i_up + 1] as usize;

                let req_w0 = f64::from(req.w0);
                let req_l = f64::from(req.l);
                let w0_scale = req_w0.abs().max(1.0);
                let l_scale = req_l.abs().max(1e-4);
                let tol_w0 = 5e-5 * w0_scale;
                let tol_l = 5e-5 * l_scale;

                let mut best_score = f64::INFINITY;
                let mut best_s1 = usize::MAX;
                let mut best_s2 = usize::MAX;

                for e1 in &worker.rank_basic.dn_entries[dn_elo..dn_ehi] {
                    if e1.a != a {
                        continue;
                    }
                    let p_z = usize::from(e1.b);
                    let s1_lo = e1.seg_start as usize;
                    let s1_hi = s1_lo + usize::from(e1.seg_len);
                    for e2 in &worker.rank_basic.up_entries[up_elo..up_ehi] {
                        if e2.b != b {
                            continue;
                        }
                        let q_z = usize::from(e2.a);
                        let s2_lo = e2.seg_start as usize;
                        let s2_hi = s2_lo + usize::from(e2.seg_len);

                        if !x_has_loops {
                            let t = tx_raw[p_z * d_x + q_z];
                            if !t.is_finite() {
                                continue;
                            }
                            for (o1, s1) in worker.rank_basic.dn_segs[s1_lo..s1_hi].iter().enumerate() {
                                let w1 = f64::from(s1.w0) + t;
                                let l1 = f64::from(s1.l);
                                for (o2, s2) in worker.rank_basic.up_segs[s2_lo..s2_hi].iter().enumerate() {
                                    let ew0 = (w1 + f64::from(s2.w0) - req_w0).abs();
                                    if ew0 > tol_w0 {
                                        continue;
                                    }
                                    let el = (l1 + f64::from(s2.l) - req_l).abs();
                                    if el > tol_l {
                                        continue;
                                    }
                                    let sc_val = ew0 / w0_scale + el / l_scale;
                                    if sc_val < best_score {
                                        best_score = sc_val;
                                        best_s1 = s1_lo + o1;
                                        best_s2 = s2_lo + o2;
                                    }
                                }
                            }
                        } else {
                            let t_sl = front_turns.cell_slice(j, p_z, q_z, &mut one_t);
                            if t_sl.is_empty() {
                                continue;
                            }
                            for (o1, s1) in worker.rank_basic.dn_segs[s1_lo..s1_hi].iter().enumerate() {
                                let s1_w0 = f64::from(s1.w0);
                                let s1_l = f64::from(s1.l);
                                for &ts in t_sl {
                                    let w1 = s1_w0 + ts.w0;
                                    let l1 = s1_l + ts.l;
                                    for (o2, s2) in worker.rank_basic.up_segs[s2_lo..s2_hi].iter().enumerate() {
                                        let ew0 = (w1 + f64::from(s2.w0) - req_w0).abs();
                                        if ew0 > tol_w0 {
                                            continue;
                                        }
                                        let el = (l1 + f64::from(s2.l) - req_l).abs();
                                        if el > tol_l {
                                            continue;
                                        }
                                        let sc_val = ew0 / w0_scale + el / l_scale;
                                        if sc_val < best_score {
                                            best_score = sc_val;
                                            best_s1 = s1_lo + o1;
                                            best_s2 = s2_lo + o2;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if best_s1 != usize::MAX {
                    worker.pin_dn_seg[best_s1] = true;
                    worker.pin_up_seg[best_s2] = true;
                } else {
                    worker.missing_witnesses += 1;
                }
            }
        }

        // Seed `m_perf` and `m_bounds` with basic entries for `x` when `perfect_prune` is active.
        if ctx.perfect_prune {
            for arc_i in 0..du {
                let u_local = j + 1 + arc_i;
                let off_u = worker.layout.off[u_local] as usize;
                let u_elo = worker.rank_basic.up_arc_off[arc_i] as usize;
                let u_ehi = worker.rank_basic.up_arc_off[arc_i + 1] as usize;
                for e in &worker.rank_basic.up_entries[u_elo..u_ehi] {
                    let lo = e.seg_start as usize;
                    let idx = (off_j + usize::from(e.a)) * p_f + (off_u + usize::from(e.b));
                    let cell = match e.seg_len {
                        1 => Env::One(worker.rank_basic.up_segs[lo].seg()),
                        2 => Env::Two([worker.rank_basic.up_segs[lo].seg(), worker.rank_basic.up_segs[lo + 1].seg()]),
                        _ => {
                            let hi = lo + usize::from(e.seg_len);
                            Env::Many(worker.rank_basic.up_segs[lo..hi].iter().map(|s| s.seg()).collect())
                        }
                    };
                    m_bounds[idx] = env_bounds_lb(&cell, ctx.d_min, d_gm, ctx.d_max);
                    m_perf[idx] = cell;
                }
                let d_elo = worker.rank_basic.dn_arc_off[arc_i] as usize;
                let d_ehi = worker.rank_basic.dn_arc_off[arc_i + 1] as usize;
                for e in &worker.rank_basic.dn_entries[d_elo..d_ehi] {
                    let lo = e.seg_start as usize;
                    let idx = (off_u + usize::from(e.a)) * p_f + (off_j + usize::from(e.b));
                    let cell = match e.seg_len {
                        1 => Env::One(worker.rank_basic.dn_segs[lo].seg()),
                        2 => Env::Two([worker.rank_basic.dn_segs[lo].seg(), worker.rank_basic.dn_segs[lo + 1].seg()]),
                        _ => {
                            let hi = lo + usize::from(e.seg_len);
                            Env::Many(worker.rank_basic.dn_segs[lo..hi].iter().map(|s| s.seg()).collect())
                        }
                    };
                    m_bounds[idx] = env_bounds_lb(&cell, ctx.d_min, d_gm, ctx.d_max);
                    m_perf[idx] = cell;
                }
            }
        }

        // 2.2 Upper triangle relaxation (`perfect_prune && du >= 2 && d_x > 0`).
        let mut ran_relax = false;
        if ctx.perfect_prune && du >= 2 && d_x > 0 {
            ran_relax = true;
            if up_col_dirty.len() < p_a {
                up_col_dirty.resize_with(p_a, || AtomicU8::new(0));
            }
            for c in &up_col_dirty[..p_a] {
                c.store(0, Ordering::Relaxed);
            }
            if dn_row_dirty.len() < p_a {
                dn_row_dirty.resize_with(p_a, || AtomicU8::new(0));
            }
            for r in &dn_row_dirty[..p_a] {
                r.store(0, Ordering::Relaxed);
            }

            if worker.xu_rows.len() < d_x {
                worker.xu_rows.resize_with(d_x, Vec::new);
            }
            for row in &mut worker.xu_rows[..d_x] {
                row.clear();
            }
            worker.ux_k.clear();
            worker.ux_col_off.clear();
            worker.ux_cols.clear();
            worker.ux_col_off.push(0);

            let mut one_tv = Seg { w0: 0.0, l: 0.0 };
            for arc_i in 0..du {
                let u_local = j + 1 + arc_i;
                let d_u = usize::from(worker.layout.deg[u_local]);
                if d_u == 0 {
                    continue;
                }
                let off_u = worker.layout.off[u_local] as usize;
                let u_rel = off_u - r_start;
                let u_has_loops = front_turns.has_loops(u_local);
                let tu_raw = front_turns.raw_turns(u_local);

                let u_elo = worker.rank_basic.up_arc_off[arc_i] as usize;
                let u_ehi = worker.rank_basic.up_arc_off[arc_i + 1] as usize;
                let bu = &worker.rank_basic.up_entries[u_elo..u_ehi];
                if bu.len() == 1 && !u_has_loops {
                    let e = bu[0];
                    let lo = e.seg_start as usize;
                    let hi = lo + usize::from(e.seg_len);
                    let t_row = &tu_raw[usize::from(e.b) * d_u..(usize::from(e.b) + 1) * d_u];
                    let dst_vec = &mut worker.xu_rows[usize::from(e.a)];
                    if e.seg_len == 1 {
                        let s0 = worker.rank_basic.up_segs[lo].seg();
                        for (q_u, &tv) in t_row.iter().enumerate() {
                            if tv.is_finite() {
                                dst_vec.push((u_rel + q_u, Env::One(Seg { w0: s0.w0 + tv, l: s0.l })));
                            }
                        }
                    } else if e.seg_len == 2 {
                        let s0 = worker.rank_basic.up_segs[lo].seg();
                        let s1 = worker.rank_basic.up_segs[lo + 1].seg();
                        for (q_u, &tv) in t_row.iter().enumerate() {
                            if tv.is_finite() {
                                dst_vec.push((u_rel + q_u, Env::Two([Seg { w0: s0.w0 + tv, l: s0.l }, Seg { w0: s1.w0 + tv, l: s1.l }])));
                            }
                        }
                    } else {
                        for (q_u, &tv) in t_row.iter().enumerate() {
                            if tv.is_finite() {
                                let v: Vec<Seg> = worker.rank_basic.up_segs[lo..hi]
                                    .iter()
                                    .map(|s| Seg {
                                        w0: f64::from(s.w0) + tv,
                                        l: f64::from(s.l),
                                    })
                                    .collect();
                                dst_vec.push((u_rel + q_u, Env::Many(v)));
                            }
                        }
                    }
                } else if !bu.is_empty() {
                    worker.acc_env.clear();
                    worker.acc_env.resize(d_x * d_u, Env::Inf);
                    for e in bu {
                        let lo = e.seg_start as usize;
                        let hi = lo + usize::from(e.seg_len);
                        let e_segs = &worker.rank_basic.up_segs[lo..hi];
                        for q_u in 0..d_u {
                            if !u_has_loops {
                                let tv = tu_raw[usize::from(e.b) * d_u + q_u];
                                if !tv.is_finite() {
                                    continue;
                                }
                                if e_segs.len() == 1 {
                                    let s = Seg {
                                        w0: f64::from(e_segs[0].w0) + tv,
                                        l: f64::from(e_segs[0].l),
                                    };
                                    env_min_assign_one(
                                        &mut worker.acc_env[usize::from(e.a) * d_u + q_u],
                                        s,
                                        ctx.d_min,
                                        ctx.d_max,
                                        guard,
                                        &mut worker.min_buf,
                                        &mut worker.thin_sc,
                                    );
                                } else {
                                    worker.add_buf.clear();
                                    for s in e_segs {
                                        worker.add_buf.push(Seg {
                                            w0: f64::from(s.w0) + tv,
                                            l: f64::from(s.l),
                                        });
                                    }
                                    env_min_assign_slice(
                                        &mut worker.acc_env[usize::from(e.a) * d_u + q_u],
                                        &worker.add_buf,
                                        ctx.d_min,
                                        ctx.d_max,
                                        guard,
                                        &mut worker.min_buf,
                                        &mut worker.thin_sc,
                                    );
                                }
                            } else {
                                let tv_sl = front_turns.cell_slice(u_local, usize::from(e.b), q_u, &mut one_tv);
                                if tv_sl.is_empty() {
                                    continue;
                                }
                                worker.min_buf.clear();
                                for s in e_segs {
                                    worker.min_buf.push(s.seg());
                                }
                                env_add_slices(&worker.min_buf, tv_sl, ctx.d_min, ctx.d_max, &mut worker.add_buf);
                                env_min_assign_slice(
                                    &mut worker.acc_env[usize::from(e.a) * d_u + q_u],
                                    &worker.add_buf,
                                    ctx.d_min,
                                    ctx.d_max,
                                    guard,
                                    &mut worker.min_buf,
                                    &mut worker.thin_sc,
                                );
                            }
                        }
                    }
                    for a_x in 0..d_x {
                        for q_u in 0..d_u {
                            let cell = std::mem::take(&mut worker.acc_env[a_x * d_u + q_u]);
                            if cell.is_finite() {
                                worker.xu_rows[a_x].push((u_rel + q_u, cell));
                            }
                        }
                    }
                }

                let d_elo = worker.rank_basic.dn_arc_off[arc_i] as usize;
                let d_ehi = worker.rank_basic.dn_arc_off[arc_i + 1] as usize;
                let bd = &worker.rank_basic.dn_entries[d_elo..d_ehi];
                if bd.len() == 1 && !u_has_loops {
                    let e = bd[0];
                    let lo = e.seg_start as usize;
                    let hi = lo + usize::from(e.seg_len);
                    let q_u = usize::from(e.a);
                    let b_x = usize::from(e.b);
                    for p_u in 0..d_u {
                        let tv = tu_raw[p_u * d_u + q_u];
                        if !tv.is_finite() {
                            continue;
                        }
                        let cell = match e.seg_len {
                            1 => {
                                let s0 = worker.rank_basic.dn_segs[lo].seg();
                                Env::One(Seg { w0: tv + s0.w0, l: s0.l })
                            }
                            2 => {
                                let s0 = worker.rank_basic.dn_segs[lo].seg();
                                let s1 = worker.rank_basic.dn_segs[lo + 1].seg();
                                Env::Two([Seg { w0: tv + s0.w0, l: s0.l }, Seg { w0: tv + s1.w0, l: s1.l }])
                            }
                            _ => Env::Many(
                                worker.rank_basic.dn_segs[lo..hi]
                                    .iter()
                                    .map(|s| Seg {
                                        w0: tv + f64::from(s.w0),
                                        l: f64::from(s.l),
                                    })
                                    .collect(),
                            ),
                        };
                        worker.ux_k.push(u_rel + p_u);
                        worker.ux_cols.push((b_x, cell));
                        worker.ux_col_off.push(worker.ux_cols.len() as u32);
                    }
                } else if !bd.is_empty() {
                    worker.acc_env.clear();
                    worker.acc_env.resize(d_u * d_x, Env::Inf);
                    for e in bd {
                        let lo = e.seg_start as usize;
                        let hi = lo + usize::from(e.seg_len);
                        let e_segs = &worker.rank_basic.dn_segs[lo..hi];
                        for p_u in 0..d_u {
                            if !u_has_loops {
                                let tv = tu_raw[p_u * d_u + usize::from(e.a)];
                                if !tv.is_finite() {
                                    continue;
                                }
                                if e_segs.len() == 1 {
                                    let s = Seg {
                                        w0: tv + f64::from(e_segs[0].w0),
                                        l: f64::from(e_segs[0].l),
                                    };
                                    env_min_assign_one(
                                        &mut worker.acc_env[p_u * d_x + usize::from(e.b)],
                                        s,
                                        ctx.d_min,
                                        ctx.d_max,
                                        guard,
                                        &mut worker.min_buf,
                                        &mut worker.thin_sc,
                                    );
                                } else {
                                    worker.add_buf.clear();
                                    for s in e_segs {
                                        worker.add_buf.push(Seg {
                                            w0: tv + f64::from(s.w0),
                                            l: f64::from(s.l),
                                        });
                                    }
                                    env_min_assign_slice(
                                        &mut worker.acc_env[p_u * d_x + usize::from(e.b)],
                                        &worker.add_buf,
                                        ctx.d_min,
                                        ctx.d_max,
                                        guard,
                                        &mut worker.min_buf,
                                        &mut worker.thin_sc,
                                    );
                                }
                            } else {
                                let tv_sl = front_turns.cell_slice(u_local, p_u, usize::from(e.a), &mut one_tv);
                                if tv_sl.is_empty() {
                                    continue;
                                }
                                worker.min_buf.clear();
                                for s in e_segs {
                                    worker.min_buf.push(s.seg());
                                }
                                env_add_slices(tv_sl, &worker.min_buf, ctx.d_min, ctx.d_max, &mut worker.add_buf);
                                env_min_assign_slice(
                                    &mut worker.acc_env[p_u * d_x + usize::from(e.b)],
                                    &worker.add_buf,
                                    ctx.d_min,
                                    ctx.d_max,
                                    guard,
                                    &mut worker.min_buf,
                                    &mut worker.thin_sc,
                                );
                            }
                        }
                    }
                    for p_u in 0..d_u {
                        let before = worker.ux_cols.len();
                        for b_x in 0..d_x {
                            let cell = std::mem::take(&mut worker.acc_env[p_u * d_x + b_x]);
                            if cell.is_finite() {
                                worker.ux_cols.push((b_x, cell));
                            }
                        }
                        if worker.ux_cols.len() > before {
                            worker.ux_k.push(u_rel + p_u);
                            worker.ux_col_off.push(worker.ux_cols.len() as u32);
                        }
                    }
                }
            }

            let (top_part, a_rows) = m_perf.split_at_mut(r_start * p_f);
            let x_rows = &mut top_part[off_j * p_f..r_start * p_f];
            let (top_b, a_bounds) = m_bounds.split_at_mut(r_start * p_f);
            let x_bounds = &mut top_b[off_j * p_f..r_start * p_f];
            let dirty_up = &up_col_dirty[..p_a];
            let xu_rows_ref = &worker.xu_rows[..d_x];

            const UP_TILE: usize = 32;
            type PairSum<'s> = (usize, [f32; 3], [f64; 3], &'s [Seg]);
            let relax_up_tile =
                |bufs: &mut (Vec<Seg>, Vec<Seg>, ThinScratch), pairs_sum: &[PairSum<'_>], c_base: usize, dst_tile: &mut [Env], dst_b_tile: &mut [[f32; 3]]| {
                    let (ab, mb, tsc) = bufs;
                    let tile_len = dst_tile.len();
                    let mut dst_dom = [[f32::INFINITY; 3]; UP_TILE];
                    for ci in 0..tile_len {
                        dst_dom[ci] = env_dom_ub(&dst_tile[ci], ctx.d_min, d_q1, d_gm, d_q3, ctx.d_max);
                    }
                    let mut tile_dirty = 0u32;
                    for &(k_col, xu_f, xu_d, xu_sl) in pairs_sum {
                        let src_off = k_col * p_f + r_start + c_base;
                        let src_b_tile = &a_bounds[src_off..src_off + tile_len];
                        let src_tile = &a_rows[src_off..src_off + tile_len];
                        if xu_sl.len() == 1 {
                            let xu0 = xu_sl[0];
                            for ci in 0..tile_len {
                                let [mb_lo, mb_gm, mb_hi] = src_b_tile[ci];
                                if mb_lo == f32::INFINITY {
                                    continue;
                                }
                                let [d_lo, d_gm_u, d_hi] = dst_dom[ci];
                                if xu_f[0] + mb_lo >= d_lo && xu_f[1] + mb_gm >= d_gm_u && xu_f[2] + mb_hi >= d_hi {
                                    continue;
                                }
                                let m_sl = src_tile[ci].as_slice();
                                let cand_lo = xu_d[0] + m_sl[0].eval(ctx.d_min);
                                let cand_gm = xu_d[1] + eval_slice(m_sl, d_gm);
                                let cand_hi = xu_d[2] + m_sl[m_sl.len() - 1].eval(ctx.d_max);
                                if is_dominated_by_env_3pt(cand_lo, cand_gm, cand_hi, &dst_tile[ci], ctx.d_min, d_gm, ctx.d_max, inv_lo, inv_hi) {
                                    continue;
                                }
                                let changed = if m_sl.len() == 1 {
                                    env_min_assign_one(&mut dst_tile[ci], xu0.add(m_sl[0]), ctx.d_min, ctx.d_max, guard, mb, tsc)
                                } else {
                                    env_add_slices(xu_sl, m_sl, ctx.d_min, ctx.d_max, ab);
                                    env_min_assign_slice(&mut dst_tile[ci], ab, ctx.d_min, ctx.d_max, guard, mb, tsc)
                                };
                                if changed {
                                    dst_dom[ci] = env_dom_ub(&dst_tile[ci], ctx.d_min, d_q1, d_gm, d_q3, ctx.d_max);
                                    tile_dirty |= 1u32 << ci;
                                }
                            }
                        } else {
                            for ci in 0..tile_len {
                                let [mb_lo, mb_gm, mb_hi] = src_b_tile[ci];
                                if mb_lo == f32::INFINITY {
                                    continue;
                                }
                                let [d_lo, d_gm_u, d_hi] = dst_dom[ci];
                                if xu_f[0] + mb_lo >= d_lo && xu_f[1] + mb_gm >= d_gm_u && xu_f[2] + mb_hi >= d_hi {
                                    continue;
                                }
                                let m_sl = src_tile[ci].as_slice();
                                let cand_lo = xu_d[0] + m_sl[0].eval(ctx.d_min);
                                let cand_gm = xu_d[1] + eval_slice(m_sl, d_gm);
                                let cand_hi = xu_d[2] + m_sl[m_sl.len() - 1].eval(ctx.d_max);
                                if is_dominated_by_env_3pt(cand_lo, cand_gm, cand_hi, &dst_tile[ci], ctx.d_min, d_gm, ctx.d_max, inv_lo, inv_hi) {
                                    continue;
                                }
                                env_add_slices(xu_sl, m_sl, ctx.d_min, ctx.d_max, ab);
                                if env_min_assign_slice(&mut dst_tile[ci], ab, ctx.d_min, ctx.d_max, guard, mb, tsc) {
                                    dst_dom[ci] = env_dom_ub(&dst_tile[ci], ctx.d_min, d_q1, d_gm, d_q3, ctx.d_max);
                                    tile_dirty |= 1u32 << ci;
                                }
                            }
                        }
                    }
                    if tile_dirty != 0 {
                        for ci in 0..tile_len {
                            if (tile_dirty & (1u32 << ci)) != 0 {
                                if guard.large_front && guard.eps > 0.0 {
                                    thin_env_deferred(&mut dst_tile[ci], ctx.d_min, ctx.d_max, guard, tsc);
                                }
                                dst_b_tile[ci] = env_bounds_lb(&dst_tile[ci], ctx.d_min, d_gm, ctx.d_max);
                                dirty_up[c_base + ci].store(1, Ordering::Relaxed);
                            }
                        }
                    }
                };

            const LB_F: f64 = 1.0 - 1e-6;
            let all_pairs_sum: Vec<Vec<PairSum<'_>>> = (0..d_x)
                .map(|a_x| {
                    xu_rows_ref[a_x]
                        .iter()
                        .map(|(k_col, e)| {
                            let sl = e.as_slice();
                            let lo = sl[0].eval(ctx.d_min);
                            let gm = eval_slice(sl, d_gm);
                            let hi = sl[sl.len() - 1].eval(ctx.d_max);
                            (*k_col, [(lo * LB_F) as f32, (gm * LB_F) as f32, (hi * LB_F) as f32], [lo, gm, hi], sl)
                        })
                        .collect()
                })
                .collect();

            if p_a >= 256 {
                x_rows
                    .par_chunks_mut(p_f)
                    .zip(x_bounds.par_chunks_mut(p_f))
                    .enumerate()
                    .for_each(|(a_x, (x_row, x_b_row))| {
                        let pairs_sum = &all_pairs_sum[a_x];
                        if pairs_sum.is_empty() {
                            return;
                        }
                        let dst = &mut x_row[r_start..p_f];
                        let dst_b = &mut x_b_row[r_start..p_f];
                        dst.par_chunks_mut(UP_TILE).zip(dst_b.par_chunks_mut(UP_TILE)).enumerate().for_each_init(
                            || (Vec::new(), Vec::new(), ThinScratch::default()),
                            |bufs, (ti, (dt, dbt))| {
                                relax_up_tile(bufs, pairs_sum, ti * UP_TILE, dt, dbt);
                            },
                        );
                    });
            } else {
                let mut bufs = (Vec::new(), Vec::new(), ThinScratch::default());
                for (a_x, (x_row, x_b_row)) in x_rows.chunks_exact_mut(p_f).zip(x_bounds.chunks_exact_mut(p_f)).enumerate() {
                    let pairs_sum = &all_pairs_sum[a_x];
                    if pairs_sum.is_empty() {
                        continue;
                    }
                    let dst = &mut x_row[r_start..p_f];
                    let dst_b = &mut x_b_row[r_start..p_f];
                    for (ti, (dt, dbt)) in dst.chunks_mut(UP_TILE).zip(dst_b.chunks_mut(UP_TILE)).enumerate() {
                        relax_up_tile(&mut bufs, pairs_sum, ti * UP_TILE, dt, dbt);
                    }
                }
            }

            if !worker.ux_k.is_empty() {
                let ux_k_ref = &worker.ux_k;
                let ux_off_ref = &worker.ux_col_off;
                let ux_cols_sum: Vec<PairSum<'_>> = worker
                    .ux_cols
                    .iter()
                    .map(|(b_x, e)| {
                        let sl = e.as_slice();
                        let lo = sl[0].eval(ctx.d_min);
                        let gm = eval_slice(sl, d_gm);
                        let hi = sl[sl.len() - 1].eval(ctx.d_max);
                        (*b_x, [(lo * LB_F) as f32, (gm * LB_F) as f32, (hi * LB_F) as f32], [lo, gm, hi], sl)
                    })
                    .collect();
                let dirty_dn = &dn_row_dirty[..p_a];
                let relax_dn_row = |bufs: &mut (Vec<Seg>, Vec<Seg>, ThinScratch, Vec<[f32; 3]>),
                                    (row_i, (a_row, a_b_row)): (usize, (&mut [Env], &mut [[f32; 3]]))| {
                    let (left_part, right_part) = a_row.split_at_mut(r_start);
                    let (left_b, right_b) = a_b_row.split_at_mut(r_start);
                    let dst = &mut left_part[off_j..off_j + d_x];
                    let dst_b = &mut left_b[off_j..off_j + d_x];
                    let (ab, mb, tsc, dst_dom) = bufs;
                    dst_dom.clear();
                    for cell in dst.iter() {
                        dst_dom.push(env_dom_ub(cell, ctx.d_min, d_q1, d_gm, d_q3, ctx.d_max));
                    }
                    let mut row_dirty_lo = 0u64;
                    let mut row_dirty_hi = false;
                    for (ui, &k_col) in ux_k_ref.iter().enumerate() {
                        let [mb_lo, mb_gm, mb_hi] = right_b[k_col];
                        if mb_lo == f32::INFINITY {
                            continue;
                        }
                        let cols = &ux_cols_sum[ux_off_ref[ui] as usize..ux_off_ref[ui + 1] as usize];
                        let mut m_loaded = false;
                        let mut m_sl: &[Seg] = &[];
                        let mut m_lo = 0.0f64;
                        let mut m_gm = 0.0f64;
                        let mut m_hi = 0.0f64;
                        for &(b_x, ux_f, ux_d, ux_sl) in cols {
                            let [d_lo, d_gm_u, d_hi] = dst_dom[b_x];
                            if mb_lo + ux_f[0] >= d_lo && mb_gm + ux_f[1] >= d_gm_u && mb_hi + ux_f[2] >= d_hi {
                                continue;
                            }
                            if !m_loaded {
                                m_sl = right_part[k_col].as_slice();
                                m_lo = m_sl[0].eval(ctx.d_min);
                                m_gm = eval_slice(m_sl, d_gm);
                                m_hi = m_sl[m_sl.len() - 1].eval(ctx.d_max);
                                m_loaded = true;
                            }
                            if is_dominated_by_env_3pt(
                                m_lo + ux_d[0],
                                m_gm + ux_d[1],
                                m_hi + ux_d[2],
                                &dst[b_x],
                                ctx.d_min,
                                d_gm,
                                ctx.d_max,
                                inv_lo,
                                inv_hi,
                            ) {
                                continue;
                            }
                            let ch = if m_sl.len() == 1 && ux_sl.len() == 1 {
                                env_min_assign_one(&mut dst[b_x], m_sl[0].add(ux_sl[0]), ctx.d_min, ctx.d_max, guard, mb, tsc)
                            } else {
                                env_add_slices(m_sl, ux_sl, ctx.d_min, ctx.d_max, ab);
                                env_min_assign_slice(&mut dst[b_x], ab, ctx.d_min, ctx.d_max, guard, mb, tsc)
                            };
                            if ch {
                                dst_dom[b_x] = env_dom_ub(&dst[b_x], ctx.d_min, d_q1, d_gm, d_q3, ctx.d_max);
                                if b_x < 64 {
                                    row_dirty_lo |= 1u64 << b_x;
                                } else {
                                    row_dirty_hi = true;
                                }
                            }
                        }
                    }
                    if row_dirty_lo != 0 || row_dirty_hi {
                        for b_x in 0..d_x {
                            if (b_x < 64 && (row_dirty_lo & (1u64 << b_x)) == 0) || (b_x >= 64 && !row_dirty_hi) {
                                continue;
                            }
                            if guard.large_front && guard.eps > 0.0 {
                                thin_env_deferred(&mut dst[b_x], ctx.d_min, ctx.d_max, guard, tsc);
                            }
                            dst_b[b_x] = env_bounds_lb(&dst[b_x], ctx.d_min, d_gm, ctx.d_max);
                        }
                        dirty_dn[row_i].store(1, Ordering::Relaxed);
                    }
                };
                if p_a >= 256 {
                    a_rows
                        .par_chunks_mut(p_f)
                        .zip(a_bounds.par_chunks_mut(p_f))
                        .enumerate()
                        .with_min_len(16)
                        .for_each_init(|| (Vec::new(), Vec::new(), ThinScratch::default(), Vec::new()), relax_dn_row);
                } else {
                    let mut bufs = (Vec::new(), Vec::new(), ThinScratch::default(), Vec::new());
                    for pair in a_rows.chunks_exact_mut(p_f).zip(a_bounds.chunks_exact_mut(p_f)).enumerate() {
                        relax_dn_row(&mut bufs, pair);
                    }
                }
            }
        }

        // 2.3 Filter basic entries against `m_perf`, apply rung-pinned `td_eps` thinning BEFORE
        // emitting `ParamPinReq`s, and encode complete `SWTTCH03` record into `BucketWriterV3`.
        let pin_up_opt = has_own_pins.then_some(worker.pin_up_seg.as_slice());
        let pin_dn_opt = has_own_pins.then_some(worker.pin_dn_seg.as_slice());

        let mut dir_stats = VertexV3DirStats::default();
        let mut pruned_e = 0u64;
        let mut pruned_d = 0u64;
        worker.encode_sc.begin_vertex();

        for arc_i in 0..du {
            let u_local = j + 1 + arc_i;
            let u_rank = worker.layout.ranks[u_local];
            let d_u = usize::from(worker.layout.deg[u_local]);
            let off_u = worker.layout.off[u_local] as usize;
            let u_rel = off_u - r_start;
            let u_has_loops = front_turns.has_loops(u_local);

            let up_dirty = ran_relax && (u_rel..u_rel + d_u).any(|c| up_col_dirty[c].load(Ordering::Relaxed) != 0);
            let dn_dirty = ran_relax && (u_rel..u_rel + d_u).any(|r| dn_row_dirty[r].load(Ordering::Relaxed) != 0);

            let u_elo = worker.rank_basic.up_arc_off[arc_i] as usize;
            let u_ehi = worker.rank_basic.up_arc_off[arc_i + 1] as usize;
            let bu = &worker.rank_basic.up_entries[u_elo..u_ehi];
            worker.kept_up_meta.clear();
            worker.kept_up_segs.clear();
            if !bu.is_empty() {
                pruned_e += filter_and_thin_arc_flat(
                    bu,
                    &worker.rank_basic.up_segs,
                    pin_up_opt,
                    !ran_relax || (!u_has_loops && !up_dirty),
                    m_perf,
                    p_f,
                    off_j,
                    off_u,
                    d_x,
                    d_u,
                    &front_turns,
                    j,
                    u_local,
                    ctx.d_min,
                    ctx.d_max,
                    ctx.td_eps,
                    ctx.pin_rungs,
                    guard,
                    &mut worker.filter_sc,
                    &mut worker.kept_up_meta,
                    &mut worker.kept_up_segs,
                )?;
                if worker.kept_up_meta.is_empty() {
                    pruned_d += 1;
                }
            }

            let d_elo = worker.rank_basic.dn_arc_off[arc_i] as usize;
            let d_ehi = worker.rank_basic.dn_arc_off[arc_i + 1] as usize;
            let bd = &worker.rank_basic.dn_entries[d_elo..d_ehi];
            worker.kept_dn_meta.clear();
            worker.kept_dn_segs.clear();
            if !bd.is_empty() {
                pruned_e += filter_and_thin_arc_flat(
                    bd,
                    &worker.rank_basic.dn_segs,
                    pin_dn_opt,
                    !ran_relax || (!u_has_loops && !dn_dirty),
                    m_perf,
                    p_f,
                    off_u,
                    off_j,
                    d_u,
                    d_x,
                    &front_turns,
                    u_local,
                    j,
                    ctx.d_min,
                    ctx.d_max,
                    ctx.td_eps,
                    ctx.pin_rungs,
                    guard,
                    &mut worker.filter_sc,
                    &mut worker.kept_dn_meta,
                    &mut worker.kept_dn_segs,
                )?;
                if worker.kept_dn_meta.is_empty() {
                    pruned_d += 1;
                }
            }

            let uc = worker.kept_up_meta.len();
            let dc = worker.kept_dn_meta.len();
            match uc {
                0 => dir_stats.empty_dirs += 1,
                1 => dir_stats.single_dirs += 1,
                _ => dir_stats.multi_dirs += 1,
            }
            match dc {
                0 => dir_stats.empty_dirs += 1,
                1 => dir_stats.single_dirs += 1,
                _ => dir_stats.multi_dirs += 1,
            }
            if uc + dc == 0 {
                continue;
            }

            // Emit outgoing `ParamPinReq`s ONLY for post-thinning surviving segments.
            for e in &worker.kept_up_meta {
                let lo = e.seg_start as usize;
                let hi = lo + usize::from(e.seg_len);
                for s in &worker.kept_up_segs[lo..hi] {
                    if s.z != WIT_DIRECT {
                        push_param_pin_req(
                            s.z,
                            x,
                            u_rank,
                            s.w0,
                            s.l,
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
            }
            for e in &worker.kept_dn_meta {
                let lo = e.seg_start as usize;
                let hi = lo + usize::from(e.seg_len);
                for s in &worker.kept_dn_segs[lo..hi] {
                    if s.z != WIT_DIRECT {
                        push_param_pin_req(
                            s.z,
                            x,
                            u_rank,
                            s.w0,
                            s.l,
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

            let y_pos = ctx.rank_to_pos[u_rank as usize];
            worker.encode_sc.push_live_arc(
                y_pos,
                &worker.kept_up_meta,
                &worker.kept_up_segs,
                &worker.kept_dn_meta,
                &worker.kept_dn_segs,
                ctx.rank_to_pos,
            );
        }

        // 2.4 Emit outgoing `ParamPinReq`s for `x`'s `loop_wits`.
        for &lw in &worker.rank_basic.loop_wits {
            if lw.z != WIT_DIRECT {
                push_param_pin_req(
                    lw.z,
                    x,
                    x,
                    lw.w0,
                    lw.l,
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

        // 2.5 Encode complete `SWTTCH03` record for `x` and stream to `OutputBucketsV3`.
        let (x_pos, is_hot, final_stats) = worker.encode_sc.finish_vertex(
            x,
            node_id,
            d_x,
            parent_rank,
            front_turns.raw_turns(j),
            ctx.loops,
            &worker.rank_basic.loop_wits,
            ctx.rank_to_pos,
            ctx.hot_count,
            dir_stats,
        )?;
        worker.bucket_writer.add_pruned(pruned_e, pruned_d);
        worker
            .bucket_writer
            .write_record(x_pos, is_hot, &worker.encode_sc.rec_buf, final_stats, ctx.out_buckets)?;
    }

    // Reclaim large TD bounds matrix immediately before allocating child inputs.
    drop(big_m_bounds);

    let ch = ctx.sn.children(sn_id);
    let r = ch.len();
    if r == 0 {
        debug_assert!(desc_pins.is_empty(), "leaf supernode {sn_id} emitted descendant pins");
        return Ok(Vec::new());
    }

    let mut per_child_pins: Vec<Vec<ParamPinReq>> = if desc_pins.is_empty() {
        (0..r).map(|_| Vec::new()).collect()
    } else if r == 1 {
        vec![desc_pins]
    } else if r == 2 {
        let split_tin = ctx.tin[ch[1] as usize];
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
        let mut buckets: Vec<Vec<ParamPinReq>> = (0..r).map(|_| Vec::new()).collect();
        for req in desc_pins {
            let ci = ch.partition_point(|&c| ctx.tin[c as usize] <= req.z_tin);
            debug_assert!(ci > 0 && ci <= r, "ParamPinReq z={} fell outside children of sn={sn_id}", req.z);
            buckets[ci - 1].push(req);
        }
        buckets
    };

    let mut out = Vec::with_capacity(r);
    for (ci, &c) in ch.iter().enumerate() {
        let u_c = ctx.sn.separator(ctx.h, c);
        let v_map = map_child_vertices(first, end, sep, f, u_c);
        let c_perf = FlatEnvMat::extract_child_perf(m_perf, &worker.layout, &v_map)?;
        let c_turns = front_turns.extract_child(&v_map, f);
        let c_pins = std::mem::take(&mut per_child_pins[ci]);
        out.push(ParamTdChildInput {
            perf: c_perf,
            turns: c_turns,
            pins: c_pins,
        });
    }
    Ok(out)
}
