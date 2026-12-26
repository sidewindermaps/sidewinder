use super::super::customize::spill::SpillMode;
use super::super::customize::{StreamOptions, customize_to_file_with_options};
use super::super::io::{self, LoadContext, load_inner};
use super::super::v2::V2_PAGE_ALIGN;
use super::super::{Profile, TtFormat, customize_to_file_with_prep_format};
use super::customize::{customize_parametric_dry_run_with_prep, customize_parametric_inner, customize_parametric_to_file_with_prep};
use super::envelope::{
    Env, OnlineGuard, Seg, ThinScratch, WitSeg, build_envelope, env_add_slices, env_min_assign_slice, env_thin_rel_pinned, eval_slice, push_hull_wit,
};
use super::format::{
    ColdClimbBufV3, ColdClimbViewV3, ColdRecordDecodedV3, HotClimbViewV3, HotRecordV3, SegF32, V3ArcRange, V3EntryMeta, V3LoopSpan, assert_v2_v3_weight_parity,
    decode_cold_record_v3, encode_cold_record_v3, encode_hot_record_v3, eval_entry_at, validate_v3_deep,
};
use super::{
    DEFAULT_PARAM_ONLINE_EPS, DEFAULT_PARAM_ONLINE_MIN_SEGS, DEFAULT_PARAM_ONLINE_MIN_SUB, DEFAULT_PARAM_TD_EPS, DEFAULT_SAFER_PIN_RUNGS, FORMAT_V3, MAGIC_V3,
    ParametricSpec,
};
use crate::cost::{Metric, Params};
use crate::graph::{Graph, NONE};
use crate::hierarchy::customize::TopologyPrep;
use crate::hierarchy::order::{OrderParams, junction_order};
use crate::hierarchy::{Junctions, junction_hierarchy};
use crate::kinds::{BUSY, N_TURN_BAN, QUIET};
use crate::sections::{MappedSections, Writer};
use crate::test_support::{Network, Street};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

fn keep_static<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

fn temp_test_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sw-tt3-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_no_leaks(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".tt-spill-") && !name.contains(".part.") && !name.ends_with(".tmp"),
            "leaked temporary artifact in {}: {name}",
            dir.display()
        );
    }
}

fn set_quiet_bike(s: &mut Street) {
    s.way.level = QUIET;
    s.way.bike_speed_fwd = 18.0;
    s.way.bike_speed_bwd = 18.0;
    s.way.bike_priority = 1.25;
}

fn set_busy_bike(s: &mut Street) {
    s.way.level = BUSY;
    s.way.bike_speed_fwd = 18.0;
    s.way.bike_speed_bwd = 18.0;
    s.way.bike_priority = 0.40;
}

/// Builds a 6x6 busy/quiet grid (36 junctions) WITH P-turn `turn_bans` and a
/// local low-rank detour so:
/// - different `distance_influence` rungs pick genuinely distinct shortest paths
///   (exercising multi-segment parametric envelopes `seg_len >= 2`),
/// - `loop_nodes > 0` and `loop_segments > 0`,
/// - `hot_min = 4` splits junctions across both hot and cold records.
fn build_busy_quiet_pturn_grid() -> Graph {
    const W: usize = 6;
    const H: usize = 6;
    let mut coords = Vec::with_capacity(W * H + 1);
    for y in 0..H {
        for x in 0..W {
            // ~200 m spacing per cell
            coords.push([x as i32 * 2_200, y as i32 * 1_800]);
        }
    }
    // Extra lower-rank loop vertex attached to (2, 2) via two parallel edges
    // forming a short excursion loop when direct turns at (2, 2) are banned.
    let loop_v = (W * H) as u32;
    coords.push([2 * 2_200 + 400, 2 * 1_800 + 400]);

    let mut net = Network::new(&coords);
    let idx = |x: usize, y: usize| -> u32 { (y * W + x) as u32 };

    // Horizontal edges: rows 1 and 4 are direct busy arterials; other rows are quiet.
    for y in 0..H {
        for x in 0..W - 1 {
            let s = net.edge(idx(x, y), idx(x + 1, y));
            if y == 1 || y == 4 {
                set_busy_bike(s);
            } else {
                set_quiet_bike(s);
            }
        }
    }
    // Vertical edges: cols 1 and 4 are busy arterials; other cols are quiet.
    for y in 0..H - 1 {
        for x in 0..W {
            let s = net.edge(idx(x, y), idx(x, y + 1));
            if x == 1 || x == 4 {
                set_busy_bike(s);
            } else {
                set_quiet_bike(s);
            }
        }
    }

    // Short diagonal quiet bypasses that trade extra length for high bike priority,
    // plus a loop excursion off (2, 2) -> loop_v -> (2, 3) and loop_v -> (3, 2).
    let d1 = net.edge(idx(0, 0), idx(2, 1));
    set_quiet_bike(d1);
    d1.shape = vec![coords[0], [1_000, 1_900], coords[idx(2, 1) as usize]];

    let d2 = net.edge(idx(2, 2), loop_v);
    set_quiet_bike(d2);
    let d3 = net.edge(loop_v, idx(2, 3));
    set_quiet_bike(d3);
    let d4 = net.edge(loop_v, idx(3, 2));
    set_quiet_bike(d4);
    // Second parallel edge between (2, 2) and loop_v for a true self-loop excursion.
    let d5 = net.edge(idx(2, 2), loop_v);
    set_quiet_bike(d5);
    d5.shape = vec![coords[idx(2, 2) as usize], [2 * 2_200 + 600, 2 * 1_800 + 100], coords[loop_v as usize]];

    let mut g = net.build();

    // Add P-turn bans at (2, 2) and (3, 3) to force non-trivial closed turn matrices
    // `T^*_x` (`loop_nodes > 0`).
    let mut nflags = g.node_flags.to_vec();
    let center = idx(2, 2);
    let center2 = idx(3, 3);
    nflags[center as usize] |= u32::from(N_TURN_BAN);
    nflags[center2 as usize] |= u32::from(N_TURN_BAN);
    g.node_flags = keep_static(nflags);

    let mut bans: Vec<[u32; 2]> = Vec::new();
    for v in [center, center2] {
        let outs = g.out_arcs(v);
        if outs.len() >= 3 {
            // Ban direct turns from port 0 to port 1 and port 1 to port 2, forcing P-turn loops.
            bans.push([outs[0] ^ 1, outs[1]]);
            bans.push([outs[1] ^ 1, outs[2]]);
        }
    }
    bans.sort_unstable();
    bans.dedup();
    g.turn_bans = keep_static(bans);
    g.graph_id = crate::graph::compute_graph_id(&g);
    g
}

// ============================================================================
// 1. ParametricSpec Validation & Helpers
// ============================================================================

#[test]
fn parametric_spec_validation_and_helpers() {
    let def = ParametricSpec::safer_default();
    def.validate().unwrap();
    assert_eq!(def.d_min, 200.0);
    assert_eq!(def.d_max, 6400.0);
    assert_eq!(def.td_eps, DEFAULT_PARAM_TD_EPS);
    assert_eq!(def.online_eps, DEFAULT_PARAM_ONLINE_EPS);
    assert_eq!(def.online_min_sub, DEFAULT_PARAM_ONLINE_MIN_SUB);
    assert_eq!(def.online_min_segs, DEFAULT_PARAM_ONLINE_MIN_SEGS as u32);
    assert_eq!(def.pin_rungs, DEFAULT_SAFER_PIN_RUNGS.to_vec());

    // `contains` & `is_pinned_exact` (strict 1e-6 relative tolerance)
    for &r in &DEFAULT_SAFER_PIN_RUNGS {
        assert!(def.contains(r));
        assert!(def.is_pinned_exact(r));
        let nudged_ok = if r == def.d_max { r * (1.0 - 5e-7) } else { r * (1.0 + 5e-7) };
        assert!(def.is_pinned_exact(nudged_ok));
        let nudged_bad = if r == def.d_max { r * (1.0 - 5e-5) } else { r * (1.0 + 5e-5) };
        assert!(!def.is_pinned_exact(nudged_bad), "5e-5 drift from {r} must not certify exact");
    }
    assert!(!def.is_pinned_exact(6399.4), "6399.4 must not pass is_pinned_exact");
    assert!(!def.is_pinned_exact(800.07), "800.07 must not pass is_pinned_exact");
    assert!(def.contains(300.0));
    assert!(!def.is_pinned_exact(300.0));
    assert!(def.contains(1000.0));
    assert!(!def.is_pinned_exact(1000.0));
    assert!(!def.contains(199.9));
    assert!(!def.contains(6400.1));
    assert!(!def.contains(f32::NAN));
    assert!(!def.is_pinned_exact(199.9));

    // Exact (zero-eps) spec marks every point in [d_min, d_max] as exact.
    let exact_spec = ParametricSpec {
        td_eps: 0.0,
        online_eps: 0.0,
        pin_rungs: vec![200.0, 6400.0],
        ..def.clone()
    };
    exact_spec.validate().unwrap();
    assert!(exact_spec.is_pinned_exact(1234.5));
    assert!(!exact_spec.is_pinned_exact(100.0));

    // `for_range` pins endpoints, base.distance_influence, and DETOUR_STEPS inside range.
    let safer = Params::builtin("safer", None).unwrap();
    let custom = ParametricSpec::for_range(&safer, 150.0, 2000.0).unwrap();
    assert_eq!(custom.d_min, 150.0);
    assert_eq!(custom.d_max, 2000.0);
    assert!(custom.pin_rungs.contains(&150.0));
    assert!(custom.pin_rungs.contains(&2000.0));
    assert!(custom.pin_rungs.contains(&safer.distance_influence));
    for &step in &crate::plan::DETOUR_STEPS {
        if (150.0..=2000.0).contains(&step) {
            assert!(custom.pin_rungs.contains(&step), "missing DETOUR_STEP {step}");
        }
    }
    assert!(custom.pin_rungs.windows(2).all(|w| w[0] < w[1]));

    // Reject invalid specs.
    let mut bad = def.clone();
    bad.d_min = 0.0;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.d_min = -10.0;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.d_max = bad.d_min;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.d_max = f32::INFINITY;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.d_min = f32::NAN;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.td_eps = -1e-4;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.td_eps = 0.051;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.online_eps = bad.td_eps + 1e-4;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.td_eps = 0.0;
    bad.online_eps = 1e-5;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.online_min_segs = 1;
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.pin_rungs = vec![200.0, 800.0, 800.0, 6400.0];
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.pin_rungs = vec![200.0, 1600.0, 800.0, 6400.0];
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.pin_rungs = vec![100.0, 400.0];
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.pin_rungs = vec![200.0, 7000.0];
    assert!(bad.validate().is_err());

    let mut bad = def.clone();
    bad.pin_rungs = vec![200.0, f32::NAN];
    assert!(bad.validate().is_err());

    assert!(ParametricSpec::for_range(&safer, 0.0, 1000.0).is_err());
    assert!(ParametricSpec::for_range(&safer, 1000.0, 500.0).is_err());
}

// ============================================================================
// 2. Profile::of_parametric Eligibility & Key Isolation
// ============================================================================

#[test]
fn profile_of_parametric_eligibility_and_key_isolation() {
    let g = build_busy_quiet_pturn_grid();
    let spec = ParametricSpec::safer_default();

    // Accepts bike (`safer`, `direct`) and walk (`walk-chill`).
    for name in ["safer", "direct", "walk-chill"] {
        let p = Params::builtin(name, None).unwrap();
        let scalar = Profile::of(&g, name, &p).unwrap();
        let param = Profile::of_parametric(&g, name, &p, spec.clone()).unwrap();

        assert_eq!(param.params.distance_influence, 0.0, "{name}: must normalize distance_influence=0");
        assert!(!param.params.sides, "{name}: must normalize sides=false");
        assert_eq!(param.parametric.as_ref(), Some(&spec));
        assert!(scalar.parametric.is_none());

        // Scalar V1/V2 key must NEVER contain `"parametric_distance_influence"`.
        assert!(scalar.key().get("parametric_distance_influence").is_none());
        // Parametric V3 key MUST contain `"parametric_distance_influence"` and hash distinctly.
        let pkey = param.key();
        assert!(pkey.get("parametric_distance_influence").is_some());
        assert_ne!(param.key_hash(), scalar.key_hash());

        // Independent of input `distance_influence`!
        let mut p_alt = p.clone();
        p_alt.distance_influence = 3200.0;
        let param_alt = Profile::of_parametric(&g, name, &p_alt, spec.clone()).unwrap();
        assert_eq!(param.key(), param_alt.key());
        assert_eq!(param.key_hash(), param_alt.key_hash());

        // Distinct `online_min_sub` or `online_min_segs` MUST produce distinct keys/hashes.
        let mut spec_sub = spec.clone();
        spec_sub.online_min_sub += 1;
        let param_sub = Profile::of_parametric(&g, name, &p, spec_sub).unwrap();
        assert_ne!(param.key(), param_sub.key());
        assert_ne!(param.key_hash(), param_sub.key_hash());

        let mut spec_segs = spec.clone();
        spec_segs.online_min_segs += 1;
        let param_segs = Profile::of_parametric(&g, name, &p, spec_segs).unwrap();
        assert_ne!(param.key(), param_segs.key());
        assert_ne!(param.key_hash(), param_segs.key_hash());
    }

    // Rejects `car`.
    let car = Params::builtin("car", None).unwrap();
    assert!(Profile::of_parametric(&g, "car", &car, spec.clone()).is_err());

    // Rejects `scofflaw` (`alleycat == true`).
    let scofflaw = Params::builtin("scofflaw", None).unwrap();
    assert!(Profile::of_parametric(&g, "scofflaw", &scofflaw, spec.clone()).is_err());

    // Rejects negative turns.
    let mut neg_turn = Params::builtin("safer", None).unwrap();
    neg_turn.left = -5.0;
    assert!(Profile::of_parametric(&g, "safer", &neg_turn, spec.clone()).is_err());

    // Rejects invalid spec.
    let mut bad_spec = spec.clone();
    bad_spec.d_min = 0.0;
    let safer = Params::builtin("safer", None).unwrap();
    assert!(Profile::of_parametric(&g, "safer", &safer, bad_spec).is_err());

    // TtFormat::version()
    assert_eq!(TtFormat::V1.version(), 1);
    assert_eq!(TtFormat::V2 { hot_min: 512 }.version(), 2);
    assert_eq!(TtFormat::V3 { hot_min: 512, spec }.version(), 3);
}

// ============================================================================
// 3. Envelope Arithmetic & Rung-Pinned Thinning
// ============================================================================

#[test]
fn envelope_math_and_rung_pinned_thinning_invariants() {
    let d_min = 200.0f64;
    let d_max = 6400.0f64;
    let rungs: Vec<f64> = DEFAULT_SAFER_PIN_RUNGS.iter().map(|&r| f64::from(r)).collect();

    // Construct 80 strictly convex trade-off lines tangent to a smooth concave curve:
    // f(d) = 1000 * sqrt(d / 200) -> tangent at d_k has slope l_k = 500 / sqrt(200 * d_k),
    // intercept w0_k = 500 * sqrt(d_k / 200). Every line is non-dominated on [200, 6400],
    // while dense enough that skipping adjacent tangents stays well inside eps = 0.001.
    let mut raw_segs = Vec::new();
    for k in 0..80 {
        let t = k as f64 / 79.0;
        let dk = d_min * (d_max / d_min).powf(t);
        let l = 500.0 / (200.0 * dk).sqrt();
        let w0 = 500.0 * (dk / 200.0).sqrt();
        raw_segs.push(Seg { w0, l });
    }
    // Shuffle slightly and inject a dominated line to verify lower-hull pruning.
    let mut shuffled = raw_segs.clone();
    shuffled.reverse();
    shuffled.push(Seg { w0: 99999.0, l: 1.0 });

    let mut hull = Vec::new();
    build_envelope(&mut shuffled, d_min, d_max, &mut hull);
    assert_eq!(hull.len(), 80, "all 80 tangent lines should survive on lower hull");
    assert!(hull.windows(2).all(|w| w[0].l > w[1].l && w[0].w0 < w[1].w0));

    // Verify Minkowski sum (`env_add_slices`) and `env_min_assign_slice` against direct evaluation.
    let a = &hull[0..5];
    let b = vec![Seg { w0: 100.0, l: 0.8 }, Seg { w0: 400.0, l: 0.2 }, Seg { w0: 900.0, l: 0.05 }];
    let mut sum_out = Vec::new();
    env_add_slices(a, &b, d_min, d_max, &mut sum_out);

    let mut min_env = Env::from_slice(a);
    let mut min_buf = Vec::new();
    let mut scratch = ThinScratch::default();
    env_min_assign_slice(&mut min_env, &b, d_min, d_max, OnlineGuard::disabled(), &mut min_buf, &mut scratch);

    for step in 0..=100 {
        let d = d_min + (d_max - d_min) * (step as f64 / 100.0);
        let ea = eval_slice(a, d);
        let eb = eval_slice(&b, d);
        assert!((eval_slice(&sum_out, d) - (ea + eb)).abs() <= 1e-8 * (ea + eb).max(1.0));
        assert!((eval_slice(min_env.as_slice(), d) - ea.min(eb)).abs() <= 1e-8 * ea.min(eb).max(1.0));
    }

    // Verify `env_thin_rel_pinned`:
    // 1. Exact (`0.0` rel err) at all 6 pinned rungs.
    // 2. Bounded by `(1 + eps)` across 1000 sample points in `[200, 6400]`.
    // 3. Preserves `forced_keep_mask` segments even under aggressive `eps = 0.05`.
    let eps = 0.001;
    let thinned = env_thin_rel_pinned(&hull, d_min, d_max, eps, &rungs, None);
    assert!(thinned.len() < hull.len(), "thinning should compress 25 smooth tangents");
    assert!(thinned.windows(2).all(|w| w[0].l > w[1].l));

    for &r in &rungs {
        let orig = eval_slice(&hull, r);
        let thin = eval_slice(&thinned, r);
        assert!(
            (thin - orig).abs() <= 1e-12 * orig.max(1.0),
            "pinned rung {r} must be exact: orig={orig}, thin={thin}"
        );
    }
    for step in 0..=1000 {
        let d = d_min + (d_max - d_min) * (step as f64 / 1000.0);
        let orig = eval_slice(&hull, d);
        let thin = eval_slice(&thinned, d);
        assert!(thin >= orig - 1e-12 * orig.max(1.0), "thinned must never underestimate");
        assert!(
            thin <= orig * (1.0 + eps) + 1e-10,
            "off-rung error exceeded eps={eps} at d={d}: orig={orig}, thin={thin}"
        );
    }

    // Forced-keep mask: force segment index 12 to survive even at eps = 0.05.
    let mut forced_mask = vec![false; hull.len()];
    forced_mask[12] = true;
    let thinned_forced = env_thin_rel_pinned(&hull, d_min, d_max, 0.05, &rungs, Some(&forced_mask));
    assert!(
        thinned_forced.iter().any(|&s| s == hull[12]),
        "forced_keep_mask must unconditionally retain segment 12"
    );

    // Zero eps retains every segment identically.
    let thinned_exact = env_thin_rel_pinned(&hull, d_min, d_max, 0.0, &rungs, None);
    assert_eq!(thinned_exact, hull);

    // Verify `push_hull_wit` preserves witness ids on lower hull.
    let mut w_hull = Vec::new();
    let w_input = [
        WitSeg { w0: 100.0, l: 1.0, z: 10 },
        WitSeg { w0: 300.0, l: 0.5, z: 20 },
        WitSeg { w0: 600.0, l: 0.1, z: 30 },
    ];
    for ws in w_input {
        push_hull_wit(&mut w_hull, ws, d_min, d_max);
    }
    assert_eq!(w_hull.len(), 3);
    assert_eq!(w_hull[0].z, 10);
    assert_eq!(w_hull[1].z, 20);
    assert_eq!(w_hull[2].z, 30);
}

// ============================================================================
// 4. Hot & Cold Record Codec Round-Trips (All Escapes)
// ============================================================================

#[test]
fn hot_and_cold_record_codec_round_trips_all_escapes() {
    // Case A: deg == 0, 0 arcs, parent == NONE (both hot and cold).
    {
        let mut hot_buf = Vec::new();
        encode_hot_record_v3(5, 3, 0, NONE, &[], &[], &[], &[], &[], &[], &[], &[], &[], &[], &[], &mut hot_buf).unwrap();
        let hr = HotRecordV3::parse(&hot_buf).unwrap();
        assert_eq!(hr.consumed, hot_buf.len());
        assert_eq!(hr.deg, 0);
        assert_eq!(hr.parent_pos, NONE);
        let hv = HotClimbViewV3::parse(5, 100, &hot_buf).unwrap();
        assert_eq!(hv.deg, 0);
        assert_eq!(hv.parent_pos, NONE);
        assert!(hv.unpack_tail().unwrap().up_mids.is_empty());

        let mut cold_buf = Vec::new();
        encode_cold_record_v3(5, 3, 0, NONE, &[], &[], &[], &[], &[], &[], &[], &[], &[], &[], &mut cold_buf).unwrap();
        let mut dec = ColdRecordDecodedV3::default();
        let used = decode_cold_record_v3(5, &cold_buf, &mut dec).unwrap();
        assert_eq!(used, cold_buf.len());
        assert_eq!(dec.deg, 0);
        assert_eq!(dec.parent_pos, NONE);
        let mut cbuf = ColdClimbBufV3::default();
        let cv = ColdClimbViewV3::parse(5, 100, &cold_buf, &mut cbuf).unwrap();
        assert_eq!(cv.deg, 0);
        assert_eq!(cv.parent_pos, NONE);
    }

    // Case B: Heavy escapes — deg = 20 (LARGE_COUNTS), parent_inline, WIDE_PORTS (>= 8),
    // LONG_ARC (count = 260 >= 255), seg_len = 260 (>= 255), wide loop ports (15, 15) & (18, 19),
    // loop seg_len = 260, mixed WIT_DIRECT (NONE) and shortcut witnesses.
    let x_pos = 50u32;
    let node_id = 42u32;
    let deg = 20usize;
    let parent_pos = 49u32; // inline because arcs have y_pos = 10 and 30 (< 49)
    let mut t_raw = vec![f32::INFINITY; deg * deg];
    for p in 0..deg {
        t_raw[p * deg + p] = 0.0;
        t_raw[p * deg + (p + 1) % deg] = 12.5;
    }

    // Build 260 upward entries on arc 0 (y_pos = 10) and 1 downward multi-seg (260 segs) on arc 1 (y_pos = 30).
    let mut up_entries = Vec::new();
    let mut up_segs = Vec::new();
    let mut up_mids = Vec::new();
    for i in 0..260usize {
        let a = (i / 13) as u16;
        let b = (i % 13) as u16;
        let s_start = up_segs.len() as u32;
        let seg_len: u16 = if i == 0 {
            260
        } else if i % 5 == 0 {
            3
        } else {
            1
        };
        for k in 0..seg_len {
            up_segs.push(SegF32 {
                w0: 10.0 + k as f32 * 5.0,
                l: 2.0 - k as f32 * 0.005,
            });
            up_mids.push(if (i + k as usize).is_multiple_of(2) {
                NONE
            } else {
                x_pos + 1 + (k as u32 % 17)
            });
        }
        up_entries.push(V3EntryMeta {
            a,
            b,
            seg_start: s_start,
            seg_len,
        });
    }
    let dn_entries = vec![V3EntryMeta {
        a: 18,
        b: 19,
        seg_start: 0,
        seg_len: 2,
    }];
    let dn_segs = vec![SegF32 { w0: 5.0, l: 1.0 }, SegF32 { w0: 50.0, l: 0.2 }];
    let dn_mids = vec![NONE, x_pos + 9];

    let arcs_asc = vec![
        V3ArcRange {
            y_pos: 10,
            up_lo: 0,
            up_hi: 260,
            dn_lo: 0,
            dn_hi: 0,
        },
        V3ArcRange {
            y_pos: 30,
            up_lo: 260,
            up_hi: 260,
            dn_lo: 0,
            dn_hi: 1,
        },
    ];
    let arcs_desc = vec![arcs_asc[1], arcs_asc[0]];

    let mut loop_segs = Vec::new();
    for k in 0..260usize {
        loop_segs.push(SegF32 {
            w0: 1.0 + k as f32,
            l: 1.0 - k as f32 * 0.002,
        });
    }
    loop_segs.push(SegF32 { w0: 3.0, l: 0.1 });
    let loops = vec![
        V3LoopSpan {
            p: 15,
            q: 15,
            seg_start: 0,
            seg_len: 260,
        },
        V3LoopSpan {
            p: 17,
            q: 19,
            seg_start: 260,
            seg_len: 1,
        },
    ];
    let loop_wits = vec![x_pos + 2, x_pos + 11, x_pos + 40];

    // Hot encode + parse + climb + unpack_tail
    let mut hot_buf = Vec::new();
    let h_stats = encode_hot_record_v3(
        x_pos,
        node_id,
        deg,
        parent_pos,
        &t_raw,
        &arcs_asc,
        &up_entries,
        &up_segs,
        &up_mids,
        &dn_entries,
        &dn_segs,
        &dn_mids,
        &loops,
        &loop_segs,
        &loop_wits,
        &mut hot_buf,
    )
    .unwrap();
    assert_eq!(h_stats.long_arcs, 1);
    assert!(h_stats.wide_ports > 0);
    assert_eq!(hot_buf.len() & 3, 0);

    let hr = HotRecordV3::parse(&hot_buf).unwrap();
    assert_eq!(hr.consumed, hot_buf.len());
    assert_eq!(hr.node_id, node_id);
    assert_eq!(hr.deg, deg);
    assert_eq!(hr.parent_pos, parent_pos);
    assert_eq!(hr.tot_up_entries, 260);
    assert_eq!(hr.tot_dn_entries, 1);
    assert_eq!(hr.up_mids, &up_mids[..]);
    assert_eq!(hr.down_mids, &dn_mids[..]);
    assert_eq!(hr.loop_wits, &loop_wits[..]);

    let hv = HotClimbViewV3::parse(x_pos, 200, &hot_buf).unwrap();
    assert_eq!(hv.find_arc(10), Some(0));
    assert_eq!(hv.find_arc(30), Some(1));
    assert_eq!(hv.find_arc(20), None);
    assert_eq!(hv.find_loop_segs(15, 15).unwrap().len(), 260);
    assert_eq!(hv.find_loop_segs(17, 19).unwrap(), &[SegF32 { w0: 3.0, l: 0.1 }]);
    let mut t_eval = Vec::new();
    let mut t_flags = Vec::new();
    hv.eval_loop_matrix_with_flags_at(200.0, &mut t_eval, &mut t_flags);
    assert!(t_flags[17 * deg + 19], "loop (17, 19) beats INF in t_raw");
    assert_eq!(t_eval[17 * deg + 19], 3.0 + 0.1 * 200.0);
    assert!(!t_flags[15 * deg + 15], "loop (15, 15) must not beat t_raw=0.0");
    assert_eq!(t_eval[15 * deg + 15], 0.0);
    assert_eq!(hv.collect_port_mask::<true>(0xFFFF), 0xFFFF);

    let tail = hv.unpack_tail().unwrap();
    assert_eq!(tail.up_mids, &up_mids[..]);
    assert_eq!(tail.down_mids, &dn_mids[..]);
    assert_eq!(tail.loop_wits, &loop_wits[..]);

    let mut scanned_up = 0usize;
    hv.scan_arcs_at::<true, (), ()>(
        400.0,
        |y| (y == 10).then_some(()),
        |_, a, b, w, best_rel, flat| {
            let e = up_entries[scanned_up];
            assert_eq!((a as u16, b as u16), (e.a, e.b));
            let s0 = e.seg_start as usize;
            let (exp_w, exp_rel) = eval_entry_at(&up_segs[s0..s0 + e.seg_len as usize], 400.0);
            assert_eq!(w, exp_w);
            assert_eq!(best_rel, exp_rel);
            assert_eq!(flat, s0 + exp_rel);
            scanned_up += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(scanned_up, 260);

    // Cold encode + decode + climb
    let mut cold_buf = Vec::new();
    let c_stats = encode_cold_record_v3(
        x_pos,
        node_id,
        deg,
        parent_pos,
        &arcs_desc,
        &up_entries,
        &up_segs,
        &up_mids,
        &dn_entries,
        &dn_segs,
        &dn_mids,
        &loops,
        &loop_segs,
        &loop_wits,
        &mut cold_buf,
    )
    .unwrap();
    assert_eq!(c_stats, h_stats);

    let mut dec = ColdRecordDecodedV3::default();
    let used = decode_cold_record_v3(x_pos, &cold_buf, &mut dec).unwrap();
    assert_eq!(used, cold_buf.len());
    assert_eq!(dec.node_id, node_id);
    assert_eq!(dec.deg, deg);
    assert_eq!(dec.parent_pos, parent_pos);
    assert_eq!(dec.up_head_pos, vec![30, 10]);
    assert_eq!(dec.up_segs, up_segs);
    assert_eq!(dec.dn_segs, dn_segs);
    assert_eq!(dec.up_mids, up_mids);
    assert_eq!(dec.dn_mids, dn_mids);
    assert_eq!(dec.loops, loops);
    assert_eq!(dec.loop_segs, loop_segs);
    assert_eq!(dec.loop_wits, loop_wits);

    let mut cbuf = ColdClimbBufV3::default();
    let cv = ColdClimbViewV3::parse(x_pos, 200, &cold_buf, &mut cbuf).unwrap();
    assert_eq!(cv.up_head_pos, &[30, 10]);
    let mut t_eval_c = Vec::new();
    cv.eval_loop_matrix_at(&t_raw, 200.0, &mut t_eval_c);
    assert_eq!(t_eval_c, t_eval);
    let mut scanned_dn = 0usize;
    cv.scan_arcs_at::<false, (), ()>(
        400.0,
        |y| (y == 30).then_some(()),
        |_, a, b, w, best_rel, flat| {
            assert_eq!((a, b), (18, 19));
            let (exp_w, exp_rel) = eval_entry_at(&dn_segs, 400.0);
            assert_eq!(w, exp_w);
            assert_eq!(best_rel, exp_rel);
            assert_eq!(flat, exp_rel);
            assert_eq!(cv.seg_at::<false>(flat), Some(dn_segs[exp_rel]));
            scanned_dn += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(scanned_dn, 1);
}

// ============================================================================
// 5. End-to-End Streaming Build, Determinism, Cancellation & Scalar V2 Parity
// ============================================================================

#[test]
fn synthetic_busy_quiet_pturn_grid_end_to_end_and_v2_parity() {
    let g = build_busy_quiet_pturn_grid();
    let j = Junctions::of(&g);
    let ord = junction_order(&j, &OrderParams { leaf: 3, ..Default::default() });
    let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord.clone());

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer", &safer_base, spec.clone()).unwrap();
    let hot_min = 4u32;
    let fmt_v3 = TtFormat::V3 { hot_min, spec: spec.clone() };

    let dir = temp_test_dir("synthetic-e2e");
    let fixed_meta = json!({"seconds": null});

    // 1. Streaming write in Memory mode vs Disk mode across 1, 2, 4 threads:
    //    must produce byte-for-byte identical files and zero leaked spill files.
    let run_v3 = |threads: usize, mode: SpillMode, tag: &str| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        let dst = dir.join(format!("v3-{tag}.tt"));
        let opts = StreamOptions {
            frontal_budget_bytes: 64 << 20,
            spill_parent: Some(&dir),
            existing_order: Some(&ord),
            perfect_prune: true,
            format: fmt_v3.clone(),
            finalize_meta: None,
            cancel: None,
        };
        let rep = pool
            .install(|| {
                customize_parametric_inner(
                    Some(&dst),
                    &g,
                    &id,
                    &h,
                    &prep.junction,
                    prep.supernodes(),
                    &prof_v3,
                    &fixed_meta,
                    &opts,
                    mode,
                    false,
                    &|| false,
                )
            })
            .unwrap()
            .unwrap();
        assert_no_leaks(&dir);
        let bytes = std::fs::read(&dst).unwrap();
        (rep, bytes, dst)
    };

    let (r_mem, b_mem, p_mem) = run_v3(1, SpillMode::Memory, "t1-mem");
    assert_eq!(r_mem.format, 3);
    assert_eq!(r_mem.file_bytes, b_mem.len() as u64);
    assert!(r_mem.hot_count > 0 && (r_mem.hot_count as usize) < h.n_states(), "need both hot and cold");
    assert!((r_mem.hot_bytes & 4095) == 0 && r_mem.hot_bytes >= r_mem.hot_raw_bytes);
    assert!(r_mem.counts.loop_nodes > 0, "P-turn grid must produce loop_nodes > 0");
    assert!(r_mem.counts.loop_segments >= r_mem.counts.loop_entries);
    assert!(
        r_mem.counts.up_segments > r_mem.counts.up_entries || r_mem.counts.down_segments > r_mem.counts.down_entries,
        "busy/quiet grid should produce multi-segment parametric envelopes"
    );

    for threads in [1usize, 2, 4] {
        let (r_disk, b_disk, _) = run_v3(threads, SpillMode::Disk, &format!("t{threads}-disk"));
        assert_eq!(r_disk.counts, r_mem.counts);
        assert_eq!(r_disk.hot_count, r_mem.hot_count);
        assert_eq!(r_disk.hot_raw_bytes, r_mem.hot_raw_bytes);
        assert_eq!(r_disk.hot_bytes, r_mem.hot_bytes);
        assert!(r_disk.peak_spill_bytes > 0, "forced Disk spill must track spill bytes");
        assert_eq!(b_disk, b_mem, "V3 output must be byte-identical at {threads} threads");
    }

    // 2. Public entry points (`customize_parametric_to_file_with_prep`, `customize_to_file_with_options`,
    //    `customize_parametric_dry_run_with_prep`) all match identically.
    let opts_pub = StreamOptions {
        spill_parent: Some(&dir),
        format: fmt_v3.clone(),
        ..StreamOptions::default()
    };
    let p_prep = dir.join("v3-pub-prep.tt");
    let r_prep = customize_parametric_to_file_with_prep(&p_prep, &g, &id, &h, &prep, &prof_v3, &fixed_meta, &opts_pub)
        .unwrap()
        .unwrap();
    assert_eq!(r_prep.counts, r_mem.counts);
    assert_eq!(std::fs::read(&p_prep).unwrap(), b_mem);

    let p_opts = dir.join("v3-pub-opts.tt");
    let r_opts = customize_to_file_with_options(&p_opts, &g, &h, &id, &prof_v3, &opts_pub, &fixed_meta, &|| false)
        .unwrap()
        .unwrap();
    assert_eq!(r_opts.counts, r_mem.counts);
    assert_eq!(std::fs::read(&p_opts).unwrap(), b_mem);

    let r_dry = customize_parametric_dry_run_with_prep(&g, &h, &prep, &prof_v3, &opts_pub, &|| false)
        .unwrap()
        .unwrap();
    assert_eq!(r_dry.file_bytes, 0);
    assert_eq!(r_dry.format, 3);
    assert_eq!(r_dry.counts, r_mem.counts);
    assert_eq!(r_dry.hot_count, r_mem.hot_count);
    assert_eq!(r_dry.hot_bytes, r_mem.hot_bytes);

    // 3. `load_verified` with `down = None` leaves `order` untouched, exposes page-aligned
    //    `hot_pin_ranges()`, and passes `validate_v3_deep`.
    let ord_lock = Arc::new(OnceLock::new());
    let loaded = io::load_verified(&p_mem, &g, &id, Arc::clone(&h), None, Arc::clone(&ord_lock)).unwrap();
    assert!(ord_lock.get().is_none(), "V3 load_verified must not populate order");
    assert_eq!(loaded.table.format_version(), 3);
    assert_eq!(loaded.table.parametric_spec(), Some(&spec));
    assert_eq!(loaded.table.hot_min(), Some(hot_min));
    assert_eq!(loaded.table.hot_count(), Some(r_mem.hot_count as usize));
    assert_eq!(loaded.table.hot_bytes(), Some(r_mem.hot_bytes as usize));
    let pin = loaded.table.hot_pin_ranges().expect("V3 must provide hot_pin_ranges");
    assert_eq!(pin.records.len(), r_mem.hot_bytes as usize);
    assert_eq!(pin.records.as_ptr() as usize & 4095, 0, "hot records slice must be 4 KiB-aligned");
    assert!(!loaded.table.is_mapping_shared());

    let v3 = loaded.table.v3().unwrap();
    validate_v3_deep(v3, &g, &h, &p_mem).unwrap();

    // Verify record accessors + `lookup_witness_v3` + `lookup_loop_witness_v3` across ALL records.
    let mut wits_tmp = Vec::new();
    let mut cbuf = ColdClimbBufV3::default();
    let mut checked_loop_nodes = 0usize;
    for pos in 0..v3.n_nodes() as u32 {
        let nid = v3.record_node_id(pos).unwrap();
        let deg = v3.record_deg(pos).unwrap();
        assert_eq!(deg, g.out_arcs(nid).len());
        let ppos = v3.record_parent_pos(pos).unwrap();
        if ppos != NONE {
            assert!(ppos < pos);
        }
        if v3.is_hot(pos) {
            let hv = v3.hot_climb(pos).unwrap();
            assert_eq!(hv.node_id, nid);
            assert_eq!(hv.parent_pos, ppos);
            if hv.has_loops() {
                checked_loop_nodes += 1;
                let hr = HotRecordV3::parse(v3.record_bytes_checked(pos).unwrap()).unwrap();
                let mut l_spans = Vec::new();
                hr.decode_loops(&mut l_spans).unwrap();
                for ls in &l_spans {
                    let seg = v3.lookup_loop_witness_v3(pos, ls.p, ls.q, 0, &mut wits_tmp).unwrap();
                    assert!(seg.w0.is_finite() && seg.l.is_finite());
                    assert!(wits_tmp.iter().all(|&w| w > pos));
                }
            }
        } else {
            let cv = v3.cold_climb(pos, &mut cbuf).unwrap();
            assert_eq!(cv.node_id, nid);
            assert_eq!(cv.parent_pos, ppos);
            if cv.has_loops() {
                checked_loop_nodes += 1;
                for ls in cv.loops {
                    let seg = v3.lookup_loop_witness_v3(pos, ls.p, ls.q, 0, &mut wits_tmp).unwrap();
                    assert!(seg.w0.is_finite() && seg.l.is_finite());
                    assert!(wits_tmp.iter().all(|&w| w > pos));
                }
            }
        }
    }
    assert_eq!(checked_loop_nodes as u64, r_mem.counts.loop_nodes);

    // 4. Scalar `SWTTCH02` parity across all 6 pinned rungs `{200, 400, 800, 1600, 3200, 6400}`.
    for &d in &DEFAULT_SAFER_PIN_RUNGS {
        let mut p_d = safer_base.clone();
        p_d.distance_influence = d;
        let prof_v2 = Profile::of(&g, "safer", &p_d).unwrap();
        let v2_path = dir.join(format!("v2-d{d}.tt"));
        customize_to_file_with_prep_format(
            &v2_path,
            &g,
            &h,
            &id,
            &prof_v2,
            true,
            TtFormat::V2 { hot_min },
            &prep,
            &fixed_meta,
            Some(&dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let loaded_v2 = io::load_verified(&v2_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let m_d = Metric::lazy(&g, p_d);
        let (checked_entries, checked_turns) = assert_v2_v3_weight_parity(&loaded_v2.table, &loaded.table, &g, &m_d, d, 1e-5).unwrap();
        assert!(checked_entries > 0 && checked_turns > 0);
    }

    // 5. Cooperative cancellation via `StreamOptions::cancel` leaves zero leaked files.
    for limit in [0usize, 1, 2, 5, 15, 40] {
        let calls = AtomicUsize::new(0);
        let cancel_fn = || calls.fetch_add(1, Ordering::Relaxed) >= limit;
        let dst = dir.join(format!("v3-cancelled-{limit}.tt"));
        let opts = StreamOptions {
            spill_parent: Some(&dir),
            format: fmt_v3.clone(),
            cancel: Some(&cancel_fn),
            ..StreamOptions::default()
        };
        let res = customize_parametric_to_file_with_prep(&dst, &g, &id, &h, &prep, &prof_v3, &fixed_meta, &opts).unwrap();
        if res.is_none() {
            assert!(!dst.exists(), "cancelled V3 run must not publish destination file");
        }
        assert_no_leaks(&dir);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 6. Corrupt / Truncated `SWTTCH03` Rejection & Panic-Free Verification
// ============================================================================

#[test]
fn corrupt_and_truncated_swttch03_rejected_without_panic() {
    let g = build_busy_quiet_pturn_grid();
    let j = Junctions::of(&g);
    let ord = junction_order(&j, &OrderParams { leaf: 3, ..Default::default() });
    let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord.clone());

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer", &safer_base, spec.clone()).unwrap();

    let dir = temp_test_dir("corrupt");
    let valid_path = dir.join("valid.tt");
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 { hot_min: 4, spec },
        ..StreamOptions::default()
    };
    customize_parametric_to_file_with_prep(&valid_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();

    let secs = MappedSections::open(&valid_path, MAGIC_V3).unwrap();
    let base_meta = secs.get("meta").unwrap().to_vec();
    let base_hot_ranks: Vec<u32> = secs.get_pod("hot_ranks").unwrap().to_vec();
    let base_hot_rank_pos: Vec<u32> = secs.get_pod("hot_rank_pos").unwrap().to_vec();
    let base_block_off: Vec<u64> = secs.get_pod("block_off").unwrap().to_vec();
    let base_rec_rel: Vec<u32> = secs.get_pod("rec_rel").unwrap().to_vec();
    let base_records = secs.get("records").unwrap().to_vec();

    let loaded_ok = io::load_verified(&valid_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
    let base_v3 = loaded_ok.table.v3().unwrap();
    let hot_count = base_v3.hot_count;
    let hot_raw_bytes = base_v3.hot_raw_bytes;
    let hot_bytes = base_v3.hot_bytes;
    let n = base_v3.n_nodes();
    assert!(hot_count >= 2 && hot_count < n);

    let write_mutated = |tag: &str, magic: &[u8; 8], gid: &[u8], meta_bytes: &[u8], block_off: &[u64], rec_rel: &[u32], recs: &[u8]| {
        let p = dir.join(format!("{tag}.tt"));
        let mut w = Writer::staged(&p, magic, 7).unwrap();
        w.write("graph_id", gid).unwrap();
        w.write("hot_ranks", bytemuck::cast_slice(&base_hot_ranks)).unwrap();
        w.write("hot_rank_pos", bytemuck::cast_slice(&base_hot_rank_pos)).unwrap();
        w.write("block_off", bytemuck::cast_slice(block_off)).unwrap();
        w.write("rec_rel", bytemuck::cast_slice(rec_rel)).unwrap();
        let rec_off = w.reserve_aligned("records", recs.len() as u64, V2_PAGE_ALIGN as u64).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::FileExt::write_all_at(w.file(), recs, rec_off).unwrap();
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = w.file();
            f.seek(SeekFrom::Start(rec_off)).unwrap();
            f.write_all(recs).unwrap();
        }
        w.write("meta", meta_bytes).unwrap();
        w.commit().unwrap();
        p
    };

    let assert_rejected = |tag: &str, p: &Path| {
        let res = io::load_verified(p, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()));
        assert!(res.is_err(), "corrupt SWTTCH03 case '{tag}' must be rejected by load_verified");
    };

    // 1. Bad magic
    let p = write_mutated("bad-magic", b"SWTTCH99", &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &base_records);
    assert_rejected("bad-magic", &p);

    // 2. Bad graph_id
    let mut bad_gid = g.graph_id.to_vec();
    bad_gid[0] ^= 0xFF;
    let p = write_mutated("bad-gid", MAGIC_V3, &bad_gid, &base_meta, &base_block_off, &base_rec_rel, &base_records);
    assert_rejected("bad-gid", &p);

    // 3. Bad meta.format
    let mut m_val: serde_json::Value = serde_json::from_slice(&base_meta).unwrap();
    m_val["format"] = json!(FORMAT_V3 + 1);
    let p = write_mutated(
        "bad-format",
        MAGIC_V3,
        &g.graph_id,
        &serde_json::to_vec(&m_val).unwrap(),
        &base_block_off,
        &base_rec_rel,
        &base_records,
    );
    assert_rejected("bad-format", &p);

    // 4. Mismatched meta.parametric vs meta.key.parametric_distance_influence
    let mut m_val: serde_json::Value = serde_json::from_slice(&base_meta).unwrap();
    m_val["parametric"]["d_max"] = json!(3200.0);
    let p = write_mutated(
        "bad-param-mismatch",
        MAGIC_V3,
        &g.graph_id,
        &serde_json::to_vec(&m_val).unwrap(),
        &base_block_off,
        &base_rec_rel,
        &base_records,
    );
    assert_rejected("bad-param-mismatch", &p);

    // 5. Misaligned hot_bytes
    let mut m_val: serde_json::Value = serde_json::from_slice(&base_meta).unwrap();
    m_val["hot_bytes"] = json!(hot_bytes + 4);
    let p = write_mutated(
        "bad-hot-align",
        MAGIC_V3,
        &g.graph_id,
        &serde_json::to_vec(&m_val).unwrap(),
        &base_block_off,
        &base_rec_rel,
        &base_records,
    );
    assert_rejected("bad-hot-align", &p);

    // 6. Non-zero hot padding byte
    if hot_bytes > hot_raw_bytes {
        let mut recs = base_records.clone();
        recs[hot_raw_bytes] = 0xAA;
        let p = write_mutated("bad-hot-pad", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-hot-pad", &p);
    }

    // 7. Non-monotonic block_off / OOB rec_rel
    let mut bad_rel = base_rec_rel.clone();
    bad_rel[1] = u32::MAX;
    let p = write_mutated("bad-rec-rel", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &bad_rel, &base_records);
    assert_rejected("bad-rec-rel", &p);

    // 8. Corrupt hot record: out-of-range node_id
    {
        let mut recs = base_records.clone();
        let (s, _) = base_v3.record_range(0);
        recs[s..s + 4].copy_from_slice(&(n as u32 + 5).to_le_bytes());
        let p = write_mutated("bad-hot-node", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-hot-node", &p);
    }

    // 9. Corrupt hot record: NaN in t_raw
    {
        let mut recs = base_records.clone();
        let pos = (0..hot_count as u32).find(|&p| base_v3.record_deg(p).unwrap() > 0).unwrap();
        let (s, _) = base_v3.record_range(pos);
        let hv = base_v3.hot_climb(pos).unwrap();
        let t_off = hv.t_raw.as_ptr() as usize - base_v3.record_bytes_checked(pos).unwrap().as_ptr() as usize;
        recs[s + t_off..s + t_off + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        let p = write_mutated("bad-hot-nan-turn", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-hot-nan-turn", &p);
    }

    // 10. Corrupt hot record: negative w0 on a segment
    {
        let pos = (0..hot_count as u32)
            .find(|&p| base_v3.hot_climb(p).is_some_and(|hv| !hv.up_segs.is_empty()))
            .unwrap();
        let mut recs = base_records.clone();
        let (s, _) = base_v3.record_range(pos);
        let hv = base_v3.hot_climb(pos).unwrap();
        let seg_off = hv.up_segs.as_ptr() as usize - base_v3.record_bytes_checked(pos).unwrap().as_ptr() as usize;
        recs[s + seg_off..s + seg_off + 4].copy_from_slice(&(-1.0f32).to_le_bytes());
        let p = write_mutated("bad-hot-neg-w0", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-hot-neg-w0", &p);
    }

    // 11. Corrupt hot record: invalid witness mid_pos <= pos
    {
        let pos = (0..hot_count as u32)
            .find(|&p| base_v3.hot_climb(p).is_some_and(|hv| !hv.up_segs.is_empty()))
            .unwrap();
        let mut recs = base_records.clone();
        let (s, _) = base_v3.record_range(pos);
        let hv = base_v3.hot_climb(pos).unwrap();
        let tail = hv.unpack_tail().unwrap();
        let mid_off = tail.up_mids.as_ptr() as usize - base_v3.record_bytes_checked(pos).unwrap().as_ptr() as usize;
        recs[s + mid_off..s + mid_off + 4].copy_from_slice(&pos.to_le_bytes());
        let p = write_mutated("bad-hot-wit", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-hot-wit", &p);
    }

    // 12. Corrupt cold record: flip invalid port code 0x55 AND test lazy panic-freedom on
    //     all hot/cold read views (even skipping deep verification).
    {
        let cold_pos = (hot_count as u32..n as u32)
            .find(|&p| {
                let mut cb = ColdClimbBufV3::default();
                base_v3.cold_climb(p, &mut cb).is_some_and(|cv| !cv.up_ports.is_empty())
            })
            .unwrap();
        let mut recs = base_records.clone();
        let (s, _) = base_v3.record_range(cold_pos);
        let mut cb = ColdClimbBufV3::default();
        let cv = base_v3.cold_climb(cold_pos, &mut cb).unwrap();
        let port_off = cv.up_ports.as_ptr() as usize - base_v3.record_bytes_checked(cold_pos).unwrap().as_ptr() as usize;
        recs[s + port_off] = 0x55;
        let p = write_mutated("bad-cold-port", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
        assert_rejected("bad-cold-port", &p);

        // Lazy load (deep_limit = 0, force_deep = false) must NOT panic on any accessor!
        let ctx = LoadContext {
            g: &g,
            hierarchy_id: &id,
            topology: Arc::clone(&h),
            down: None,
            order: Arc::new(OnceLock::new()),
        };
        let lazy = load_inner(&p, ctx, 0, false).unwrap();
        let lv3 = lazy.table.v3().unwrap();
        let mut cb2 = ColdClimbBufV3::default();
        let mut t_out = Vec::new();
        let mut wits = Vec::new();
        let _ = lv3.record_node_id(cold_pos);
        let _ = lv3.record_deg(cold_pos);
        let _ = lv3.record_parent_pos(cold_pos);
        if let Some(cv2) = lv3.cold_climb(cold_pos, &mut cb2) {
            let _ = cv2.scan_arcs_at::<true, (), ()>(200.0, |_| Some(()), |_, _, _, _, _, _| Ok(()));
            let _ = cv2.collect_port_mask::<true>(0xFFFF);
        }
        let _ = lv3.eval_loop_matrix_at(cold_pos, 200.0, Some(&vec![0.0; lv3.record_deg(cold_pos).unwrap_or(0).pow(2)]), &mut t_out);
        let _ = lv3.lookup_witness_v3(cold_pos, 0, true, 0, 0, 0);
        let _ = lv3.lookup_loop_witness_v3(cold_pos, 0, 0, 0, &mut wits);
    }

    // 13. Truncation fuzz: EVERY prefix length of a valid hot record and a valid cold record
    //     must return Err / None without panicking.
    {
        let hot_pos = (0..hot_count as u32)
            .find(|&p| base_v3.hot_climb(p).is_some_and(|hv| !hv.up_segs.is_empty()))
            .unwrap();
        let hot_bytes_rec = base_v3.record_bytes_checked(hot_pos).unwrap();
        for len in 0..hot_bytes_rec.len() {
            let prefix = &hot_bytes_rec[..len];
            assert!(HotRecordV3::parse(prefix).is_err(), "truncated hot record len={len} must fail");
            let _ = HotClimbViewV3::parse(hot_pos, n as u32, prefix);
        }

        let cold_pos = (hot_count as u32..n as u32)
            .find(|&p| {
                let mut cb = ColdClimbBufV3::default();
                base_v3.cold_climb(p, &mut cb).is_some_and(|cv| !cv.up_segs_bytes_is_empty_for_test())
            })
            .unwrap_or(hot_count as u32);
        let cold_bytes_rec = base_v3.record_bytes_checked(cold_pos).unwrap();
        let mut dec = ColdRecordDecodedV3::default();
        let mut cb = ColdClimbBufV3::default();
        for len in 0..cold_bytes_rec.len() {
            let prefix = &cold_bytes_rec[..len];
            assert!(
                decode_cold_record_v3(cold_pos, prefix, &mut dec).is_err(),
                "truncated cold record len={len} must fail"
            );
            let _ = ColdClimbViewV3::parse(cold_pos, n as u32, prefix, &mut cb);
        }
    }

    // 14. Corrupt non-decreasing slopes (multi-segment entry with l[0] <= l[1]) rejected by validate_v3_deep.
    {
        let multi_pos = (0..hot_count as u32).find(|&p| base_v3.hot_climb(p).is_some_and(|hv| hv.tot_up_segs > hv.tot_up_entries));
        if let Some(pos) = multi_pos {
            let mut recs = base_records.clone();
            let (s, _) = base_v3.record_range(pos);
            let hv = base_v3.hot_climb(pos).unwrap();
            // Find first multi-seg entry in up_ports.
            for (seg_cur, &code) in hv.up_ports.iter().enumerate() {
                if (code & 0x80) != 0 {
                    // Make segment seg_cur+1 have the same slope as seg_cur (violates strict l[0] > l[1]).
                    let l0 = hv.up_segs[seg_cur].l;
                    let base_off = hv.up_segs.as_ptr() as usize - base_v3.record_bytes_checked(pos).unwrap().as_ptr() as usize;
                    let l1_off = s + base_off + (seg_cur + 1) * 8 + 4;
                    recs[l1_off..l1_off + 4].copy_from_slice(&l0.to_le_bytes());
                    break;
                }
            }
            let p = write_mutated("bad-slope-order", MAGIC_V3, &g.graph_id, &base_meta, &base_block_off, &base_rec_rel, &recs);
            assert_rejected("bad-slope-order", &p);
        }
    }

    // Keep unused import check clean (`Metric` used for sanity verify).
    let _ = Metric::lazy(&g, safer_base);

    let _ = std::fs::remove_dir_all(&dir);
}

trait ColdViewTestExt {
    fn up_segs_bytes_is_empty_for_test(&self) -> bool;
}

impl ColdViewTestExt for ColdClimbViewV3<'_> {
    fn up_segs_bytes_is_empty_for_test(&self) -> bool {
        self.tot_up_segs == 0
    }
}

// ============================================================================
// 7. Stage 3B: Direct Query, Cold Prefetch/Unpack, RPHAST & Pool Integration
// ============================================================================

#[test]
fn v3_direct_query_cold_prefetch_unpack_rphast_and_pool_on_pturn_grid() {
    use super::super::prefetch;
    use super::super::query::{Outcome, Query, QueryResult};
    use super::super::rphast::{MatrixCell, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, metric_eligible};
    use crate::hierarchy::Pool;
    use crate::search::{Search, SearchControl};
    use crate::test_support::at;

    let g = build_busy_quiet_pturn_grid();
    let dir = temp_test_dir("stage3b-pturn");
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("pturn.swmap.hier");
    h_built.write_serving(&hier_path, &json!({ "graph": crate::hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = crate::hierarchy::load(&hier_path, &g).unwrap();
    assert!(loaded_hier.down.is_none());
    let h = Arc::new(loaded_hier.hierarchy);
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer-parametric", &safer_base, spec.clone()).unwrap();
    let tt3_path = super::super::path_for(&hier_path, &prof_v3);
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 {
            hot_min: 4,
            spec: spec.clone(),
        },
        ..StreamOptions::default()
    };
    let rep = customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();
    assert!(rep.counts.loop_nodes > 0 && rep.counts.loop_segments > 0, "must exercise V3 loops");

    // Reload via Pool on `--no-down` hierarchy: `order` must remain unallocated.
    let pool = Pool::load(&hier_path, &g).unwrap();
    assert!(!pool.has_down());
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    assert!(pool.order.get().is_none());
    assert_eq!(pool.turn_tables.len(), 1);

    // Pool lookup: pinned rungs, intermediate rungs, out-of-range, and certifying lookup.
    for &d in &[200.0f32, 300.0, 400.0, 800.0, 1200.0, 1600.0, 3200.0, 6400.0] {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        assert_eq!(pool.turn_table_for(&g, &p).unwrap().format_version(), 3, "d={d}");
        assert!(pool.has_static_turn_table(&g, &p), "has_static_turn_table d={d}");
    }
    for &d in &[100.0f32, 8000.0] {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        assert!(pool.turn_table_for(&g, &p).is_none(), "out of range d={d}");
        assert!(!pool.has_static_turn_table(&g, &p), "out of range static d={d}");
    }
    let mut new_rider_200 = safer_base.clone();
    new_rider_200.new_rider = true;
    assert!(pool.turn_table_for(&g, &new_rider_200).is_none());
    assert!(!pool.has_static_turn_table(&g, &new_rider_200));
    let (cert_tt, cert_base) = pool.certifying_turn_table_for(&g, &new_rider_200).expect("pinned 200 certifies");
    assert_eq!(cert_tt.format_version(), 3);
    assert_eq!(cert_base.distance_influence, 200.0);

    let mut new_rider_800 = new_rider_200.clone();
    new_rider_800.distance_influence = 800.0;
    let (_, cert_base_800) = pool.certifying_turn_table_for(&g, &new_rider_800).expect("pinned 800 certifies");
    assert_eq!(cert_base_800.distance_influence, 800.0);

    let mut new_rider_300 = new_rider_200.clone();
    new_rider_300.distance_influence = 300.0;
    assert!(
        pool.certifying_turn_table_for(&g, &new_rider_300).is_none(),
        "unpinned intermediate d=300 must NEVER certify"
    );

    let tt_v3 = pool.turn_table_for(&g, &safer_base).unwrap();
    let snaps: Vec<_> = (0..g.n_edges() as u32).step_by(5).take(12).map(|e| at(&g, e, 0.45)).collect();
    let mut search_tt = Search::new(&g);
    let mut search_ref = Search::new(&g);
    search_ref.disable_turn_tables = true;
    let mut q_direct = Query::default();
    let ctrl = SearchControl::unlimited();

    // Exact parity across all 6 pinned rungs (warm + forced-cold prefetch/unpack).
    for &d in &DEFAULT_SAFER_PIN_RUNGS {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        let m = Metric::lazy(&g, p).with_turn_table(Some(Arc::clone(&tt_v3)));
        for (i, a) in snaps.iter().enumerate() {
            for (j, b) in snaps.iter().enumerate() {
                if i == j {
                    continue;
                }
                let want = search_ref.route(&g, &m, a, b);
                let got = search_tt.route(&g, &m, a, b);
                assert_eq!(search_tt.last_turn_table, Outcome::Used, "warm d={d} pair ({i},{j})");
                match (want, got) {
                    (Some(w), Some(r)) => {
                        let rel = (f64::from(r.weight) - f64::from(w.weight)).abs() / f64::from(w.weight).max(1.0);
                        assert!(rel <= 1e-4, "pinned d={d} pair ({i},{j}): got={} want={}", r.weight, w.weight);
                    }
                    (None, None) => {}
                    (w, r) => panic!("reachability mismatch at d={d} ({i},{j}): want={} got={}", w.is_some(), r.is_some()),
                }
                if i < 3 && j < 4 {
                    let _cold = prefetch::force_cold_guard();
                    let got_cold = search_tt.route(&g, &m, a, b);
                    assert_eq!(search_tt.last_turn_table, Outcome::Used, "cold d={d} pair ({i},{j})");
                    assert_eq!(
                        got_cold.as_ref().map(|x| x.weight.to_bits()),
                        search_ref.route(&g, &m, a, b).as_ref().map(|x| x.weight.to_bits())
                    );
                }
            }
        }
    }

    // Intermediate unpinned rungs: <= 0.1% relative cost vs A*.
    for &d in &[300.0f32, 1200.0, 2400.0] {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        let m = Metric::lazy(&g, p).with_turn_table(Some(Arc::clone(&tt_v3)));
        for a in snaps.iter().take(6) {
            for b in snaps.iter().take(6) {
                let want = search_ref.route(&g, &m, a, b);
                let got = search_tt.route(&g, &m, a, b);
                assert_eq!(search_tt.last_turn_table, Outcome::Used, "intermediate d={d}");
                if let (Some(w), Some(r)) = (want, got) {
                    let rel = (f64::from(r.weight) - f64::from(w.weight)) / f64::from(w.weight).max(1.0);
                    assert!(
                        (-1e-4..=0.0012).contains(&rel),
                        "intermediate d={d}: got={} want={} rel={rel}",
                        r.weight,
                        w.weight
                    );
                }
            }
        }
    }

    // Out-of-range `d` returns `Outcome::Ineligible`.
    {
        let mut p_low = safer_base.clone();
        p_low.distance_influence = 100.0;
        let m_low = Metric::lazy(&g, p_low).with_turn_table(Some(Arc::clone(&tt_v3)));
        assert!(metric_eligible(&m_low).is_none());
        let res = q_direct.route(&tt_v3, &g, &m_low, &snaps[0], &snaps[5], &ctrl);
        assert!(matches!(
            res,
            QueryResult::Fallback {
                reason: Outcome::Ineligible,
                settled: 0
            }
        ));
    }

    // RPHAST (`SharedForwardQuery` + `TurnTableTargetSelection`/`TurnTableRphastQuery`) parity at d=200 & d=800.
    let mut shared = SharedForwardQuery::default();
    let mut rphast = TurnTableRphastQuery::default();
    for &d in &[200.0f32, 800.0] {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        let m = Metric::lazy(&g, p).with_turn_table(Some(Arc::clone(&tt_v3)));
        assert!(metric_eligible(&m).is_some());

        let dsts = &snaps[..8];
        let srcs = &snaps[..4];
        let sel = TurnTableTargetSelection::new(&tt_v3, &g, &m, dsts, &ctrl).unwrap();
        let (mat, _) = rphast.many_to_many(&tt_v3, &g, &m, &sel, srcs, &ctrl).unwrap();
        let costs = rphast.many_to_many_costs(&tt_v3, &g, &m, &sel, srcs);
        assert_eq!(mat.len(), srcs.len() * dsts.len());

        let mut row_shared = vec![MatrixCell::Unreachable; dsts.len()];
        for (si, src) in srcs.iter().enumerate() {
            shared.one_to_many(&tt_v3, &g, &m, src, dsts, &ctrl, &mut row_shared).unwrap();
            for (di, dst) in dsts.iter().enumerate() {
                let want = search_ref.route(&g, &m, src, dst);
                let cell_s = row_shared[di];
                let cell_r = mat[si * dsts.len() + di];
                let cost_r = costs[si * dsts.len() + di];
                match (want, cell_s, cell_r) {
                    (
                        Some(w),
                        MatrixCell::Reached {
                            cost: cs,
                            distance: ds,
                            duration: ts,
                        },
                        MatrixCell::Reached {
                            cost: cr,
                            distance: dr,
                            duration: tr,
                        },
                    ) => {
                        let tol = 1e-4 * f64::from(w.weight).max(1.0);
                        assert!((f64::from(cs) - f64::from(w.weight)).abs() <= tol, "shared d={d} ({si},{di})");
                        assert!((f64::from(cr) - f64::from(w.weight)).abs() <= tol, "rphast d={d} ({si},{di})");
                        assert!((f64::from(cost_r) - f64::from(w.weight)).abs() <= tol, "rphast_costs d={d} ({si},{di})");
                        assert!((ds - dr).abs() <= 1e-3 && (ts - tr).abs() <= 1e-3);
                    }
                    (None, MatrixCell::Unreachable, MatrixCell::Unreachable) => {
                        assert!(!cost_r.is_finite());
                    }
                    (w, cs, cr) => panic!("RPHAST mismatch d={d} ({si},{di}): want={} shared={cs:?} rphast={cr:?}", w.is_some()),
                }
            }
        }

        // `many_to_one` parity as well.
        let mut col_shared = vec![MatrixCell::Unreachable; srcs.len()];
        shared.many_to_one(&tt_v3, &g, &m, srcs, &dsts[5], &ctrl, &mut col_shared).unwrap();
        for (si, src) in srcs.iter().enumerate() {
            let want = search_ref.route(&g, &m, src, &dsts[5]);
            match (want, col_shared[si]) {
                (Some(w), MatrixCell::Reached { cost, .. }) => {
                    assert!((f64::from(cost) - f64::from(w.weight)).abs() <= 1e-4 * f64::from(w.weight).max(1.0));
                }
                (None, MatrixCell::Unreachable) => {}
                (w, c) => panic!("many_to_one mismatch d={d} si={si}: want={} got={c:?}", w.is_some()),
            }
        }
    }

    // Mismatched `d` between selection (`d=200`) and query (`d=800`) returns `Ineligible`.
    {
        let m200 = Metric::lazy(&g, safer_base.clone()).with_turn_table(Some(Arc::clone(&tt_v3)));
        let mut p800 = safer_base.clone();
        p800.distance_influence = 800.0;
        let m800 = Metric::lazy(&g, p800).with_turn_table(Some(Arc::clone(&tt_v3)));
        let sel200 = TurnTableTargetSelection::new(&tt_v3, &g, &m200, &snaps[..4], &ctrl).unwrap();
        let mut out = vec![MatrixCell::Unreachable; 4];
        rphast.one_to_many(&tt_v3, &g, &m800, &sel200, &snaps[0], &ctrl, &mut out).unwrap();
        assert!(out.iter().all(|&c| c == MatrixCell::Fallback(Outcome::Ineligible)));
    }

    assert!(pool.order.get().is_none(), "V3 queries and RPHAST must never populate Pool::order");
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 8. Regression Tests: Corrupt Lazy-Loaded V3, Cold OOM Guard & OnlineGuard
// ============================================================================

#[test]
fn corrupt_lazy_v3_hot_rank_pos_and_nan_weights_fail_closed() {
    use super::super::query::{Outcome, Query, QueryResult};
    use super::super::rphast::{MatrixCell, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection};
    use super::super::{TurnTable, TurnTableRepr};
    use super::format::V3Data;
    use crate::search::SearchControl;
    use crate::sections::MappedSlice;
    use crate::test_support::at;

    let g = build_busy_quiet_pturn_grid();
    let dir = temp_test_dir("corrupt-lazy-v3");
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("corrupt-lazy.swmap.hier");
    h_built.write_serving(&hier_path, &json!({ "graph": crate::hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = crate::hierarchy::load(&hier_path, &g).unwrap();
    let h = Arc::new(loaded_hier.hierarchy);
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer-parametric", &safer_base, spec.clone()).unwrap();
    let tt3_path = super::super::path_for(&hier_path, &prof_v3);
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 {
            hot_min: 4,
            spec: spec.clone(),
        },
        ..StreamOptions::default()
    };
    customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();

    let loaded = super::super::load_verified(&tt3_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
    let base_v3 = match &loaded.table.repr {
        TurnTableRepr::V3(v3) => v3,
        _ => panic!("expected V3"),
    };
    assert!(base_v3.hot_count > 0);
    let hot_rank0 = base_v3.hot_ranks[0];
    let hot_node0 = base_v3.record_node_id(base_v3.hot_rank_pos[0]).unwrap();
    // Pick an edge incident to `hot_node0` (so seeding hits `hot_rank0`) and a distinct other edge.
    let hot_edge = g.out_arcs(hot_node0)[0] >> 1;
    let other_edge = (0..g.n_edges() as u32)
        .find(|&e| e != hot_edge && g.head(e * 2) != hot_node0 && g.tail(e * 2) != hot_node0)
        .unwrap();
    let snap_hot = at(&g, hot_edge, 0.5);
    let snap_other = at(&g, other_edge, 0.5);

    let clone_v3 = |hot_rank_pos: Vec<u32>, records: Vec<u8>| -> Arc<TurnTable> {
        let v3 = V3Data {
            n: base_v3.n,
            spec: base_v3.spec.clone(),
            hot_min: base_v3.hot_min,
            hot_count: base_v3.hot_count,
            hot_raw_bytes: base_v3.hot_raw_bytes,
            hot_bytes: base_v3.hot_bytes,
            hot_ranks: MappedSlice::from_vec(base_v3.hot_ranks.to_vec()),
            hot_rank_pos: MappedSlice::from_vec(hot_rank_pos),
            block_off: MappedSlice::from_vec(base_v3.block_off.to_vec()),
            rec_rel: MappedSlice::from_vec(base_v3.rec_rel.to_vec()),
            records: MappedSlice::from_vec(records),
        };
        Arc::new(TurnTable {
            topology: Arc::clone(&h),
            down: None,
            order: Arc::new(OnceLock::new()),
            counts: loaded.table.counts,
            repr: TurnTableRepr::V3(Box::new(v3)),
        })
    };

    let m = Metric::lazy(&g, safer_base.clone());
    let ctrl = SearchControl::unlimited();

    // 1. Corrupt `hot_rank_pos[0]` = `u32::MAX` (NONE) and `n as u32` (out-of-bounds).
    for bad_pos in [u32::MAX, base_v3.n as u32] {
        let mut hrp = base_v3.hot_rank_pos.to_vec();
        hrp[0] = bad_pos;
        let bad_tt = clone_v3(hrp, base_v3.records.to_vec());
        let bad_v3 = match &bad_tt.repr {
            TurnTableRepr::V3(v) => v,
            _ => unreachable!(),
        };
        assert_eq!(bad_v3.rank_to_pos_checked(hot_rank0), None);
        assert_eq!(bad_v3.rank_to_pos_checked(base_v3.n as u32), None);

        // Query::route MUST return Fallback(UnpackFallback), NEVER panic or NoRoute!
        let mut q = Query::default();
        let res_fwd = q.route(&bad_tt, &g, &m, &snap_hot, &snap_other, &ctrl);
        assert!(
            matches!(
                res_fwd,
                QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    ..
                }
            ),
            "bad_pos={bad_pos} fwd must fail closed to UnpackFallback"
        );
        let res_bwd = q.route(&bad_tt, &g, &m, &snap_other, &snap_hot, &ctrl);
        assert!(
            matches!(
                res_bwd,
                QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    ..
                }
            ),
            "bad_pos={bad_pos} bwd must fail closed to UnpackFallback"
        );

        // SharedForwardQuery::one_to_many (corrupt src AND corrupt dst).
        let mut shared = SharedForwardQuery::default();
        let mut cells = [MatrixCell::Unreachable; 1];
        shared.one_to_many(&bad_tt, &g, &m, &snap_hot, &[snap_other], &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::UnpackFallback));
        shared.one_to_many(&bad_tt, &g, &m, &snap_other, &[snap_hot], &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::UnpackFallback));

        // SharedForwardQuery::many_to_one (corrupt dst AND corrupt src).
        shared.many_to_one(&bad_tt, &g, &m, &[snap_other], &snap_hot, &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::UnpackFallback));
        shared.many_to_one(&bad_tt, &g, &m, &[snap_hot], &snap_other, &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::UnpackFallback));

        // TurnTableTargetSelection::new with corrupt dst -> empty selection (Fallback(Ineligible), NEVER Unreachable!).
        let sel_bad = TurnTableTargetSelection::new(&bad_tt, &g, &m, &[snap_hot], &ctrl).unwrap();
        let mut rphast = TurnTableRphastQuery::default();
        rphast.one_to_many(&bad_tt, &g, &m, &sel_bad, &snap_other, &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::Ineligible));

        // TurnTableRphastQuery::one_to_many with corrupt src -> Fallback(UnpackFallback)!
        let sel_ok = TurnTableTargetSelection::new(&loaded.table, &g, &m, &[snap_other], &ctrl).unwrap();
        rphast.one_to_many(&bad_tt, &g, &m, &sel_ok, &snap_hot, &ctrl, &mut cells).unwrap();
        assert_eq!(cells[0], MatrixCell::Fallback(Outcome::UnpackFallback));
    }

    // 2. Corrupt `record_deg` with `d3 == 7` and `FLAG_LARGE_COUNTS == 0` returns `None`.
    {
        let mut recs = base_v3.records.to_vec();
        let (s, _) = base_v3.record_range(0);
        // Set d3 = 7 and clear FLAG_LARGE_COUNTS (0x80).
        recs[s + 4] = (recs[s + 4] & !0x80) | 0x07;
        let bad_tt = clone_v3(base_v3.hot_rank_pos.to_vec(), recs);
        let bad_v3 = match &bad_tt.repr {
            TurnTableRepr::V3(v) => v,
            _ => unreachable!(),
        };
        assert_eq!(bad_v3.record_deg(0), None);
    }

    // 3. Corrupt `NaN` weight in hot `up_segs` fails closed into `Fallback(UnpackFallback)`.
    if let Some(pos) = (0..base_v3.hot_count as u32).find(|&p| base_v3.hot_climb(p).is_some_and(|hv| hv.tot_up_segs > 0)) {
        let mut recs = base_v3.records.to_vec();
        let (s, _) = base_v3.record_range(pos);
        let hv = base_v3.hot_climb(pos).unwrap();
        let seg_off = hv.up_segs.as_ptr() as usize - base_v3.record_bytes_checked(pos).unwrap().as_ptr() as usize;
        // Corrupt every upward segment on `pos` to NaN so any upward expansion from `pos` hits NaN.
        for k in 0..hv.tot_up_segs {
            let off = s + seg_off + k * 8;
            recs[off..off + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        }
        let bad_tt = clone_v3(base_v3.hot_rank_pos.to_vec(), recs);
        let node_p = base_v3.record_node_id(pos).unwrap();
        let anc_pos = hv.up_head_pos[0];
        let node_anc = base_v3.record_node_id(anc_pos).unwrap();
        // Pick an edge incident to `node_p` and an edge incident to ancestor `node_anc` (not sharing `node_p`),
        // so forward climb from `pos` MUST expand `pos`'s upward arcs before meeting at `anc_pos`.
        let e_p = g.out_arcs(node_p)[0] >> 1;
        let e_anc = g
            .out_arcs(node_anc)
            .iter()
            .map(|&de| de >> 1)
            .find(|&e| e != e_p && g.head(e * 2) != node_p && g.tail(e * 2) != node_p)
            .unwrap();
        let mut q = Query::default();
        let res = q.route(&bad_tt, &g, &m, &at(&g, e_p, 0.5), &at(&g, e_anc, 0.5), &ctrl);
        assert!(
            matches!(
                res,
                QueryResult::Fallback {
                    reason: Outcome::UnpackFallback,
                    ..
                }
            ),
            "NaN up_seg must fail closed to UnpackFallback"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn decode_cold_record_v3_rejects_oom_amplification_before_alloc() {
    use super::super::v2::{FLAG_HAS_LOOPS, FLAG_LARGE_COUNTS, FLAG_LONG_ARC};
    use super::format::ColdRecordDecodedV3;

    // 1. Giant `up_seg_lens` amplification: 1 arc with 100 multi-seg entries each claiming 65_535 segs
    //    (= 6_553_500 segs = 52 MB claimed in a ~420-byte buffer!). Must fail immediately without OOM.
    {
        let mut out = ColdRecordDecodedV3::default();
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes()); // node_id
        buf.push(3u8 | FLAG_LONG_ARC); // deg=3, FLAG_LONG_ARC
        buf.push(1u8); // live_up = 1
        buf.push(1u8); // up_head gap = 1 (x_pos = 10 -> y_pos = 9)
        buf.push(0x0F); // uc=15 (long), dc=0
        buf.push(100u8); // long ext: uc = 100
        // 100 multi-seg port codes (0x80 = a=0, b=0, multi)
        buf.extend(std::iter::repeat_n(0x80u8, 100));
        // 100 seg_lens each 0xFF 0xFF 0xFF (65_535 segments each!)
        for _ in 0..100 {
            buf.push(0xFF);
            buf.extend_from_slice(&u16::MAX.to_le_bytes());
        }
        let err = decode_cold_record_v3(10, &buf, &mut out).unwrap_err().to_string();
        assert!(err.contains("truncated cold segs"), "unexpected err: {err}");
        assert_eq!(out.up_segs.capacity(), 0, "must reject before reserving up_segs");
    }

    // 2. Giant `live_up = 65_535` in a 10-byte record rejected before `up_head_pos.reserve`.
    {
        let mut out = ColdRecordDecodedV3::default();
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes()); // node_id
        buf.push(3u8 | FLAG_LARGE_COUNTS); // deg=3, FLAG_LARGE_COUNTS
        buf.push(255u8); // live_up sentinel
        buf.extend_from_slice(&u16::MAX.to_le_bytes()); // live_up = 65_535
        let err = decode_cold_record_v3(100_000, &buf, &mut out).unwrap_err().to_string();
        assert!(err.contains("truncated cold up_head_pos"), "unexpected err: {err}");
        assert_eq!(out.up_head_pos.capacity(), 0, "must reject before reserving up_head_pos");
    }

    // 3. Giant `n_loops = 65_535` in a 14-byte record rejected before `loops.reserve`.
    {
        let mut out = ColdRecordDecodedV3::default();
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes()); // node_id
        buf.push(3u8 | FLAG_HAS_LOOPS | FLAG_LARGE_COUNTS);
        buf.push(0u8); // live_up = 0
        buf.push(255u8); // n_loops sentinel
        buf.push(1u8); // n_loop_wits = 1
        buf.extend_from_slice(&u16::MAX.to_le_bytes()); // n_loops = 65_535
        let err = decode_cold_record_v3(10, &buf, &mut out).unwrap_err().to_string();
        assert!(err.contains("truncated cold loops"), "unexpected err: {err}");
        assert_eq!(out.loops.capacity(), 0, "must reject before reserving loops");
    }
}

#[test]
fn online_guard_respects_min_segs_and_large_front() {
    use super::envelope::{WitEnv, thin_env_deferred, thin_wit_env_deferred};

    let pin_rungs = [200.0, 6400.0];
    let guard_16 = OnlineGuard {
        eps: 1e-2,
        large_front: true,
        min_segs: 16,
        pin_rungs: &pin_rungs,
    };
    assert!(!guard_16.should_thin(3));
    assert!(!guard_16.should_thin_deferred(3));
    assert!(!guard_16.should_thin(16));
    assert!(!guard_16.should_thin_deferred(16));
    assert!(guard_16.should_thin(17));
    assert!(guard_16.should_thin_deferred(17));

    let guard_small_front = OnlineGuard {
        eps: 1e-2,
        large_front: false,
        min_segs: 2,
        pin_rungs: &pin_rungs,
    };
    assert!(!guard_small_front.should_thin(100));
    assert!(!guard_small_front.should_thin_deferred(100));

    // A 3-segment envelope whose middle segment only improves by ~0.1% (< eps=1e-2)
    // must NOT be thinned when `min_segs = 16`, and MUST be thinned when `min_segs = 2`.
    let segs3 = vec![Seg { w0: 100.0, l: 1.0 }, Seg { w0: 199.0, l: 0.9 }, Seg { w0: 400.0, l: 0.8 }];
    let mut built = Vec::new();
    build_envelope(&mut segs3.clone(), 200.0, 6400.0, &mut built);
    assert_eq!(built.len(), 3, "test fixture must have 3 active hull segments");

    let mut env_16 = Env::Many(built.clone());
    let mut tsc = ThinScratch::default();
    thin_env_deferred(&mut env_16, 200.0, 6400.0, guard_16, &mut tsc);
    assert_eq!(env_16.as_slice().len(), 3, "min_segs=16 must NOT thin a 3-seg Env");

    let mut wit_16 = WitEnv::Many(built.iter().map(|&s| WitSeg::from_seg(s, 7)).collect());
    thin_wit_env_deferred(&mut wit_16, 200.0, 6400.0, guard_16, &mut tsc);
    assert_eq!(wit_16.len(), 3, "min_segs=16 must NOT thin a 3-seg WitEnv");

    let guard_2 = OnlineGuard {
        eps: 0.05,
        large_front: true,
        min_segs: 2,
        pin_rungs: &pin_rungs,
    };
    assert!(!guard_2.should_thin(12));
    assert!(guard_2.should_thin(13));
    assert!(!guard_2.should_thin_deferred(2));
    assert!(guard_2.should_thin_deferred(3));
    let mut env_2 = Env::Many(built.clone());
    thin_env_deferred(&mut env_2, 200.0, 6400.0, guard_2, &mut tsc);
    assert!(env_2.as_slice().len() < 3, "min_segs=2 with eps=0.05 must thin a 3-seg Env");
}

#[test]
fn pool_order_remains_isolated_when_corrupt_v1_fails_beside_valid_v3() {
    use crate::hierarchy::Pool;

    let g = build_busy_quiet_pturn_grid();
    let dir = temp_test_dir("pool-order-iso");
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("iso.swmap.hier");
    h_built.write(&hier_path, &json!({ "graph": crate::hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = crate::hierarchy::load(&hier_path, &g).unwrap();
    let h = Arc::new(loaded_hier.hierarchy);
    let down = Arc::new(loaded_hier.down.unwrap());
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);

    // 1. Write a valid V3 sidecar (`safer-parametric`).
    let safer = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer-parametric", &safer, spec.clone()).unwrap();
    let tt3_path = super::super::path_for(&hier_path, &prof_v3);
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 { hot_min: 4, spec },
        ..StreamOptions::default()
    };
    customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();

    // 2. Write a V1 sidecar (`direct`) and corrupt its `up_weights` so deep validation
    //    fails AFTER populating the temporary `order` `OnceLock`.
    let direct = Params::builtin("direct", None).unwrap();
    let prof_v1 = Profile::of(&g, "direct", &direct).unwrap();
    let mut c_v1 = super::super::customize(&g, &h, &down, &prof_v1);
    if let Some(w) = c_v1.up_weights.first_mut() {
        *w = -1.0;
    }
    let tt1_path = super::super::path_for(&hier_path, &prof_v1);
    super::super::write(&tt1_path, &g, &id, &prof_v1, &c_v1, &json!({})).unwrap();

    let pool = Pool::load(&hier_path, &g).unwrap();
    assert_eq!(pool.turn_tables.len(), 1, "only valid V3 sidecar should load");
    assert_eq!(pool.refused.len(), 1, "corrupt V1 sidecar must be refused");
    assert!(pool.order.get().is_none(), "Pool::order must not remain populated");
    assert_eq!(
        pool.turn_tables[0].table.order_bytes(),
        0,
        "V3 TurnTable must NOT pin the temporary order populated while validating refused V1"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
