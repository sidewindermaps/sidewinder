use sidewinder_core::alternatives::{self, Config as AltConfig, DetourPolicy};
use sidewinder_core::car::{CAR_TOLL, CarWay};
use sidewinder_core::cost::{Metric, Overlay, Params};
use sidewinder_core::geo::haversine;
use sidewinder_core::graph::{self, W_BRIDGE};
use sidewinder_core::hierarchy::customize::TopologyPrep;
use sidewinder_core::hierarchy::turn_table::{
    self, ParametricSpec, StreamOptions, TtFormat, customize_parametric_to_file_with_prep, customize_to_file_with_prep_format,
};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order};
use sidewinder_core::kinds::{BUSY, N_SIGNALS, RoadClass};
use sidewinder_core::plan;
use sidewinder_core::preferences::{Modifiers, Preferences, finish, start};
use sidewinder_core::search::{Found, Search, SearchControl, Snap, Tree};
use sidewinder_core::snap::Snapper;
use sidewinder_core::test_support::{Network, at};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

#[test]
fn tt_potential_end_to_end_parity_all_modes() {
    // 6x6 synthetic grid with signals, one-way, busy primary, motorway + toll, and a car via-ban.
    let mut pts = Vec::with_capacity(36);
    for r in 0..6 {
        for c in 0..6 {
            pts.push([-90_200_000 + c * 25_000, 38_600_000 + r * 25_000]);
        }
    }
    let mut net = Network::new(&pts);
    for &n in &[7usize, 8, 13, 14, 20, 21] {
        net.flags[n] |= N_SIGNALS;
    }
    let mut car_ways = Vec::new();
    for r in 0..6u32 {
        for c in 0..5u32 {
            let e = net.edge(r * 6 + c, r * 6 + c + 1);
            let mut cw = CarWay {
                fwd: 40,
                bwd: 40,
                flags: 0,
                _pad: 0,
            };
            if r == 2 {
                e.way.road_class = RoadClass::Primary as u8;
                e.way.level = BUSY;
                e.way.lanes = 4;
                e.way.bike_priority = 0.25;
                cw.fwd = 55;
                cw.bwd = 55;
            } else if r == 0 && c == 2 {
                e.way.bike_speed_bwd = 0.0;
                cw.bwd = 0;
            } else if r == 5 {
                e.way.road_class = RoadClass::Motorway as u8;
                e.way.level = BUSY;
                e.way.lanes = 4;
                e.way.bike_speed_fwd = 0.0;
                e.way.bike_speed_bwd = 0.0;
                cw.fwd = 100;
                cw.bwd = 100;
                if c == 2 {
                    cw.flags |= CAR_TOLL;
                }
            }
            car_ways.push(cw);
        }
    }
    for r in 0..5u32 {
        for c in 0..6u32 {
            let e = net.edge(r * 6 + c, (r + 1) * 6 + c);
            let mut cw = CarWay {
                fwd: 40,
                bwd: 40,
                flags: 0,
                _pad: 0,
            };
            if c == 3 {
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
    let mut g = net.build();
    g.car_ways = Box::leak(car_ways.into_boxed_slice());
    let j = Junctions::of(&g);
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

    let dir = std::env::temp_dir().join(format!("sw-tt-pot-int-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let p_direct = Params::builtin("direct", None).unwrap();
    let p_car = Params::builtin("car", None).unwrap();
    let p_car_nohw = Params::builtin("car-no-highways", None).unwrap();
    let p_safer = Params::builtin("safer", None).unwrap();
    let apply_pref = |mode: &str, profile: &str, mods: Modifiers| {
        let (m, s, base) = start(mode, Some(profile)).unwrap();
        let pm = sidewinder_core::preferences::Mode::from_name(m).unwrap();
        let p = Preferences::parse(pm, "{}").unwrap();
        finish(m, s, &base, p, mods).unwrap().params
    };
    let p_car_notolls = apply_pref(
        "car",
        "fastest",
        Modifiers {
            avoid_tolls: true,
            ..Default::default()
        },
    );
    let p_safer_nr = apply_pref(
        "bike",
        "safer",
        Modifiers {
            new_rider: true,
            ..Default::default()
        },
    );

    let spec = ParametricSpec::safer_default();
    let path_d = dir.join("direct.tt");
    customize_to_file_with_prep_format(
        &path_d,
        &g,
        &h,
        &id,
        &turn_table::Profile::of(&g, "direct", &p_direct).unwrap(),
        true,
        TtFormat::V2 { hot_min: 3 },
        &prep,
        &serde_json::json!({}),
        None,
        &|| false,
    )
    .unwrap()
    .unwrap();
    let tt_direct = turn_table::load(&path_d, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
        .unwrap()
        .table;

    let path_c = dir.join("car.tt");
    customize_to_file_with_prep_format(
        &path_c,
        &g,
        &h,
        &id,
        &turn_table::Profile::of(&g, "car", &p_car).unwrap(),
        true,
        TtFormat::V2 { hot_min: 3 },
        &prep,
        &serde_json::json!({}),
        None,
        &|| false,
    )
    .unwrap()
    .unwrap();
    let tt_car = turn_table::load(&path_c, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
        .unwrap()
        .table;

    let path_s = dir.join("safer.tt");
    customize_parametric_to_file_with_prep(
        &path_s,
        &g,
        &id,
        &h,
        &prep,
        &turn_table::Profile::of_parametric(&g, "safer-param", &p_safer, spec.clone()).unwrap(),
        &serde_json::json!({}),
        &StreamOptions {
            format: TtFormat::V3 { hot_min: 3, spec },
            ..StreamOptions::default()
        },
    )
    .unwrap()
    .unwrap();
    let tt_safer = turn_table::load(&path_s, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new()))
        .unwrap()
        .table;

    let mut s_ref = Search::new(&g);
    s_ref.disable_tt_potential = true;
    let mut s_tt = Search::new(&g);

    let a = at(&g, 0, 0.25);
    let b = at(&g, 24, 0.75);
    let mut a_hdg = a;
    a_hdg.dir = Some(0);
    let mut b_hdg = b;
    b_hdg.dir = Some(1);
    let b_same = at(&g, 0, 0.85);

    let assert_route_eq = |label: &str, m: &Metric, sa: &Snap, sb: &Snap, s_ref: &mut Search, s_tt: &mut Search, expect_eval: bool| {
        s_tt.tt_potential.evaluated = 0;
        s_tt.tt_potential.ancestors = 0;
        let ra = s_ref.route(&g, m, sa, sb);
        let rb = s_tt.route(&g, m, sa, sb);
        assert_eq!(ra.as_ref().map(|f| &f.des), rb.as_ref().map(|f| &f.des), "{label}: route diff");
        if expect_eval {
            assert!(
                s_tt.tt_potential.evaluated > 0 || s_tt.tt_potential.ancestors > 0,
                "{label}: expected TT-Potential to run"
            );
        }
    };

    // 1. Direct SWTTCH02 with on-route overlay (no .w -> TT-Potential always active)
    let m_direct_base = Metric::lazy(&g, p_direct.clone()).with_turn_table(Some(Arc::clone(&tt_direct)));
    let base_direct = s_ref.route(&g, &m_direct_base, &a, &b).unwrap().des;
    let d_mid = base_direct[base_direct.len() / 2] >> 1;
    let m_direct_ov = m_direct_base.clone().with_overlay(Arc::new(Overlay::new(vec![(d_mid, 400.0)])));
    assert_route_eq("direct-soft-ov", &m_direct_ov, &a, &b, &mut s_ref, &mut s_tt, true);
    assert_route_eq("direct-hdg", &m_direct_base, &a_hdg, &b_hdg, &mut s_ref, &mut s_tt, true);
    assert_route_eq("direct-same-edge", &m_direct_ov, &a, &b_same, &mut s_ref, &mut s_tt, false);

    // 2. Car SWTTCH02 (no .w -> TT-Potential active on on-route overlay, heading, car-no-highways, car+avoidTolls)
    let m_car_base = Metric::lazy(&g, p_car.clone()).with_turn_table(Some(Arc::clone(&tt_car)));
    let base_car = s_ref.route(&g, &m_car_base, &a, &b).unwrap().des;
    let c_mid = base_car[base_car.len() / 2] >> 1;
    let m_car_ov = m_car_base.clone().with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![c_mid])));
    assert_route_eq("car-hard-ov", &m_car_ov, &a, &b, &mut s_ref, &mut s_tt, true);
    assert_route_eq("car-hdg", &m_car_base, &a_hdg, &b_hdg, &mut s_ref, &mut s_tt, true);
    let m_car_nohw = Metric::lazy(&g, p_car_nohw).with_certifying_turn_table(Some((Arc::clone(&tt_car), p_car.clone())));
    assert_route_eq("car-nohw-cert", &m_car_nohw, &a_hdg, &b, &mut s_ref, &mut s_tt, true);
    let m_car_notolls = Metric::lazy(&g, p_car_notolls).with_certifying_turn_table(Some((Arc::clone(&tt_car), p_car)));
    assert_route_eq("car-notolls-cert", &m_car_notolls, &a_hdg, &b, &mut s_ref, &mut s_tt, true);

    // 3. Safer SWTTCH03 pinned rungs + on-route overlays + newRider + plan::capped + alternatives Phase 2
    let make_safer = |p: &Params, ov: Option<Arc<Overlay>>| {
        let mut m = Metric::lazy(&g, p.clone());
        if p.rules == "gh-direct" {
            m = m.with_turn_table(Some(Arc::clone(&tt_direct)));
        } else if p.new_rider {
            let base = Params {
                distance_influence: p.distance_influence,
                ..p_safer.clone()
            };
            m = m.with_certifying_turn_table(Some((Arc::clone(&tt_safer), base)));
        } else {
            m = m.with_turn_table(Some(Arc::clone(&tt_safer)));
        }
        if let Some(o) = ov { m.with_overlay(o) } else { m }
    };
    let base_safer = s_ref.route(&g, &make_safer(&p_safer, None), &a, &b).unwrap().des;
    let ov_soft = Arc::new(Overlay::new(vec![(base_safer[base_safer.len() / 2] >> 1, 400.0)]));
    for d in [200.0f32, 400.0, 800.0, 1600.0, 3200.0, 6400.0] {
        let p_d = Params {
            distance_influence: d,
            detour_cap: 0.0,
            ..p_safer.clone()
        };
        let base_d = s_ref.route(&g, &make_safer(&p_d, None), &a, &b).unwrap().des;
        let mid_d = base_d[base_d.len() / 2] >> 1;
        assert_route_eq(
            &format!("safer-soft-d{d}"),
            &make_safer(&p_d, Some(Arc::new(Overlay::new(vec![(mid_d, 400.0)])))),
            &a,
            &b,
            &mut s_ref,
            &mut s_tt,
            true,
        );
        assert_route_eq(
            &format!("safer-hard-d{d}"),
            &make_safer(&p_d, Some(Arc::new(Overlay::with_blocked(Vec::new(), vec![mid_d])))),
            &a,
            &b,
            &mut s_ref,
            &mut s_tt,
            true,
        );
        let p_nr_d = Params {
            distance_influence: d,
            detour_cap: 0.0,
            ..p_safer_nr.clone()
        };
        assert_route_eq(&format!("safer-nr-d{d}"), &make_safer(&p_nr_d, None), &a_hdg, &b, &mut s_ref, &mut s_tt, true);
    }

    // plan::capped parity with soft avoid and newRider
    let m_cap_ov = make_safer(&p_safer, Some(Arc::clone(&ov_soft)));
    let (r_ref, _) = plan::capped(&mut s_ref, &g, &m_cap_ov, &a, &b, |q| Box::new(make_safer(&q, Some(Arc::clone(&ov_soft))))).unwrap();
    let (r_tt, _) = plan::capped(&mut s_tt, &g, &m_cap_ov, &a, &b, |q| Box::new(make_safer(&q, Some(Arc::clone(&ov_soft))))).unwrap();
    assert_eq!(
        r_ref.pieces.iter().map(|p| p.de).collect::<Vec<_>>(),
        r_tt.pieces.iter().map(|p| p.de).collect::<Vec<_>>(),
        "plan::capped safer+avoid parity"
    );

    // alternatives Phase 2 parity
    let m_safer_base = make_safer(&p_safer, None);
    let (primary, _) = plan::capped(&mut s_tt, &g, &m_safer_base, &a, &b, |q| Box::new(make_safer(&q, None))).unwrap();
    let mut ft = Tree::new(&g);
    let mut bt = Tree::new(&g);
    let mk_det = || DetourPolicy {
        detour_cap: p_safer.detour_cap,
        detour_extra_m: p_safer.detour_extra_m,
        limit_m: None,
        direct_metric: Some(Box::new(|dp| make_safer(&dp, None))),
    };
    let alt_ref = alternatives::find_alternatives(
        &g,
        &m_safer_base,
        &a,
        &b,
        &primary,
        AltConfig::default(),
        mk_det(),
        &SearchControl::default(),
        &mut s_ref,
        &mut ft,
        &mut bt,
    )
    .unwrap();
    let alt_tt = alternatives::find_alternatives(
        &g,
        &m_safer_base,
        &a,
        &b,
        &primary,
        AltConfig::default(),
        mk_det(),
        &SearchControl::default(),
        &mut s_tt,
        &mut ft,
        &mut bt,
    )
    .unwrap();
    assert_eq!(
        alt_ref
            .routes
            .iter()
            .map(|r| r.pieces.iter().map(|p| p.de).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        alt_tt
            .routes
            .iter()
            .map(|r| r.pieces.iter().map(|p| p.de).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        "alternatives Phase 2 parity"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[allow(clippy::too_many_arguments)]
fn summarize_row(label: &str, sw_ms: &[f64], tt_ms: &[f64], sw_settled: &[usize], tt_settled: &[usize], diffs: usize, n: usize, peak_tt_bytes: usize) {
    let mut sw_m = sw_ms.to_vec();
    let mut tt_m = tt_ms.to_vec();
    let sw_med = median(&mut sw_m);
    let tt_med = median(&mut tt_m);
    let sw_sum: f64 = sw_ms.iter().sum();
    let tt_sum: f64 = tt_ms.iter().sum();
    let sw_max = sw_ms.iter().copied().fold(0.0f64, f64::max);
    let tt_max = tt_ms.iter().copied().fold(0.0f64, f64::max);
    let sw_set: usize = sw_settled.iter().sum();
    let tt_set: usize = tt_settled.iter().sum();
    let sp_sum = if tt_sum > 0.0 { sw_sum / tt_sum } else { 0.0 };
    let sp_set = if tt_set > 0 { sw_set as f64 / tt_set as f64 } else { 0.0 };
    eprintln!(
        "{label:<32} | n={n:>2} | SW sum={sw_sum:>8.2}ms med={sw_med:>6.2} max={sw_max:>7.2} | TT sum={tt_sum:>8.2}ms med={tt_med:>6.2} max={tt_max:>7.2} | time={sp_sum:>5.2}x | set {sw_set:>9} -> {tt_set:>9} ({sp_set:>5.2}x) | diffs={diffs} | peakTT={:.1}KB",
        peak_tt_bytes as f64 / 1024.0
    );
}

#[test]
#[ignore = "requires local Missouri .swmap stack via SIDEWINDER_BENCH_GRAPH"]
fn missouri_tt_potential_8workload_parity_and_bench() {
    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH"));
    let trips_path = std::env::var("SIDEWINDER_BENCH_TRIPS").map(PathBuf::from).unwrap_or_else(|_| {
        let local = PathBuf::from("bench/trips-missouri.json");
        if local.exists() {
            local
        } else {
            PathBuf::from("../../bench/trips-missouri.json")
        }
    });
    let hier_path = sidewinder_core::hierarchy::path_for(&graph_path);
    let g = graph::load(&graph_path).expect("load graph");
    let pool = Arc::new(Pool::load(&hier_path, &g).expect("load pool"));
    let snapper = Snapper::new(&g);

    eprintln!(
        "Loaded MO: {} nodes, {} edges; profiles={:?}; turn_tables={:?}",
        g.n_nodes(),
        g.n_edges(),
        pool.names(),
        pool.turn_table_names()
    );

    let raw: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&trips_path).unwrap()).unwrap();
    let mut trips: Vec<(String, [f64; 2], [f64; 2], f64)> = raw
        .into_iter()
        .map(|(name, v)| {
            let pts: Vec<[f64; 2]> = serde_json::from_value(v).unwrap();
            let d = haversine(pts[0], pts[pts.len() - 1]);
            (name, pts[0], pts[pts.len() - 1], d)
        })
        .collect();
    trips.sort_by(|a, b| a.3.total_cmp(&b.3));

    let apply_pref = |mode: &str, profile: &str, prefs: &str, mods: Modifiers| {
        let (m, s, base) = start(mode, Some(profile)).unwrap();
        let pm = sidewinder_core::preferences::Mode::from_name(m).unwrap();
        let p = Preferences::parse(pm, prefs).unwrap();
        finish(m, s, &base, p, mods).unwrap().params
    };

    let build_metric = |p: &Params| {
        let tt = pool.turn_table_for(&g, p);
        let cert = if tt.is_none() { pool.certifying_turn_table_for(&g, p) } else { None };
        Metric::lazy(&g, p.clone())
            .with_potentials(pool.potentials_for(&g, p))
            .with_turn_table(tt)
            .with_certifying_turn_table(cert)
            .with_dist_potential(pool.distance_for(p))
    };

    let p_safer = Params::builtin("safer", None).unwrap();
    let p_direct = Params::builtin("direct", None).unwrap();
    let p_car = Params::builtin("car", None).unwrap();
    let p_car_nohw = Params::builtin("car-no-highways", None).unwrap();
    let p_car_notolls = apply_pref(
        "car",
        "fastest",
        "{}",
        Modifiers {
            avoid_tolls: true,
            ..Default::default()
        },
    );
    let p_safer_nr = apply_pref(
        "bike",
        "safer",
        "{}",
        Modifiers {
            new_rider: true,
            ..Default::default()
        },
    );

    // Pre-compute baseline safer routes to construct per-trip on-route soft/hard avoids.
    let m_safer = build_metric(&p_safer);
    let mut safer_base_routes: Vec<(Snap, Snap, Vec<u32>)> = Vec::new();
    {
        let mut s = Search::new(&g);
        for (name, a, b, _) in &trips {
            let sa = snapper.snap(&g, &m_safer, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m_safer, *b, 500.0).unwrap();
            let (r, _) = plan::capped(&mut s, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q))).unwrap_or_else(|| panic!("safer base {name}"));
            let des: Vec<u32> = r.pieces.iter().map(|pc| pc.de).collect();
            safer_base_routes.push((sa, sb, des));
        }
    }

    // Build per-trip soft avoid (penalize 5 middle edges by +600s) and hard avoid (block 3 middle edges).
    let mut soft_overlays = Vec::new();
    let mut hard_overlays = Vec::new();
    for (_, _, des) in &safer_base_routes {
        let mid = des.len() / 2;
        let lo = mid.saturating_sub(2).max(1);
        let hi = (mid + 3).min(des.len().saturating_sub(1));
        let soft: Vec<(u32, f32)> = des[lo..hi].iter().map(|&de| (de >> 1, 600.0)).collect();
        let hard_lo = mid.saturating_sub(1).max(1);
        let hard_hi = (mid + 2).min(des.len().saturating_sub(1));
        let hard: Vec<u32> = des[hard_lo..hard_hi].iter().map(|&de| de >> 1).collect();
        soft_overlays.push(Arc::new(Overlay::new(soft)));
        hard_overlays.push(Arc::new(Overlay::with_blocked(Vec::new(), hard)));
    }

    let mut s_sw = Search::new(&g);
    s_sw.disable_tt_potential = true;
    let mut s_tt = Search::new(&g);
    let mut total_diffs = 0usize;

    let run_capped_workload =
        |label: &str, base_p: &Params, overlays: Option<&[Arc<Overlay>]>, s_sw: &mut Search, s_tt: &mut Search, total_diffs: &mut usize| {
            let m0 = build_metric(base_p);
            let mut sw_ms = Vec::new();
            let mut tt_ms = Vec::new();
            let mut sw_set = Vec::new();
            let mut tt_set = Vec::new();
            let mut diffs = 0usize;
            let mut peak_tt = 0usize;
            let mut short_sw = Vec::new();
            let mut short_tt = Vec::new();
            let mut med_sw = Vec::new();
            let mut med_tt = Vec::new();
            let mut long_sw = Vec::new();
            let mut long_tt = Vec::new();

            for (i, (name, a, b, crow_m)) in trips.iter().enumerate() {
                let sa = snapper.snap(&g, &m0, *a, 500.0).unwrap();
                let sb = snapper.snap(&g, &m0, *b, 500.0).unwrap();
                let ov = overlays.map(|v| Arc::clone(&v[i]));
                let make_m = |p: &Params| {
                    let m = build_metric(p);
                    match &ov {
                        Some(o) => m.with_overlay(Arc::clone(o)),
                        None => m,
                    }
                };
                let m = make_m(base_p);

                // Warmup once
                let _ = plan::capped(s_sw, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                let _ = plan::capped(s_tt, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));

                let mut t_sw = [0.0f64; 3];
                let mut t_tt = [0.0f64; 3];
                let mut res_sw: Option<(Vec<u32>, usize, f32)> = None;
                let mut res_tt: Option<(Vec<u32>, usize, f32)> = None;
                for rep in 0..3 {
                    if rep % 2 == 0 {
                        let t0 = Instant::now();
                        let r = plan::capped(s_sw, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                        t_sw[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                        res_sw = r.map(|(r, _)| (r.pieces.iter().map(|p| p.de).collect(), r.settled, r.weight));
                        let t0 = Instant::now();
                        let r = plan::capped(s_tt, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                        t_tt[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                        peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
                        res_tt = r.map(|(r, _)| (r.pieces.iter().map(|p| p.de).collect(), r.settled, r.weight));
                    } else {
                        let t0 = Instant::now();
                        let r = plan::capped(s_tt, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                        t_tt[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                        peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
                        res_tt = r.map(|(r, _)| (r.pieces.iter().map(|p| p.de).collect(), r.settled, r.weight));
                        let t0 = Instant::now();
                        let r = plan::capped(s_sw, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                        t_sw[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                        res_sw = r.map(|(r, _)| (r.pieces.iter().map(|p| p.de).collect(), r.settled, r.weight));
                    }
                }
                let ms_a = median(&mut t_sw);
                let ms_b = median(&mut t_tt);
                let set_a = res_sw.as_ref().map_or(s_sw.settled, |x| x.1);
                let set_b = res_tt.as_ref().map_or(s_tt.settled, |x| x.1);
                let des_a = res_sw.as_ref().map(|x| &x.0);
                let des_b = res_tt.as_ref().map(|x| &x.0);
                if des_a != des_b {
                    diffs += 1;
                    eprintln!(
                        "  DIFF [{label}] {name}: sw_w={:?} tt_w={:?} sw_len={:?} tt_len={:?}",
                        res_sw.as_ref().map(|x| x.2),
                        res_tt.as_ref().map(|x| x.2),
                        des_a.map(|v| v.len()),
                        des_b.map(|v| v.len())
                    );
                }
                sw_ms.push(ms_a);
                tt_ms.push(ms_b);
                sw_set.push(set_a);
                tt_set.push(set_b);
                if *crow_m < 5_000.0 {
                    short_sw.push(ms_a);
                    short_tt.push(ms_b);
                } else if *crow_m < 50_000.0 {
                    med_sw.push(ms_a);
                    med_tt.push(ms_b);
                } else {
                    long_sw.push(ms_a);
                    long_tt.push(ms_b);
                }
            }
            *total_diffs += diffs;
            summarize_row(label, &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, trips.len(), peak_tt);
            eprintln!(
                "    tiers: short(<5km,n={}) {:.2}->{:.2}ms | med(5-50km,n={}) {:.2}->{:.2}ms | long(>=50km,n={}) {:.2}->{:.2}ms",
                short_sw.len(),
                short_sw.iter().sum::<f64>(),
                short_tt.iter().sum::<f64>(),
                med_sw.len(),
                med_sw.iter().sum::<f64>(),
                med_tt.iter().sum::<f64>(),
                long_sw.len(),
                long_sw.iter().sum::<f64>(),
                long_tt.iter().sum::<f64>(),
            );
        };

    eprintln!("\n=== 8-Workload Missouri 3.6.1 Parity & Benchmark (26 trips) ===");
    // 1. safer + on-route soft avoid
    run_capped_workload(
        "1. safer + on-route soft avoid",
        &p_safer,
        Some(&soft_overlays),
        &mut s_sw,
        &mut s_tt,
        &mut total_diffs,
    );
    // 2. safer + on-route hard avoid
    run_capped_workload(
        "2. safer + on-route hard avoid",
        &p_safer,
        Some(&hard_overlays),
        &mut s_sw,
        &mut s_tt,
        &mut total_diffs,
    );
    // 3. safer + newRider
    run_capped_workload("3. safer + newRider", &p_safer_nr, None, &mut s_sw, &mut s_tt, &mut total_diffs);
    // 4. car + car-no-highways
    run_capped_workload("4. car + car-no-highways", &p_car_nohw, None, &mut s_sw, &mut s_tt, &mut total_diffs);
    // 4b. car + car-no-highways WITHOUT car.w (forces SWTTCH02 TT-Potential on all 26 trips)
    {
        let m = Metric::lazy(&g, p_car_nohw.clone()).with_certifying_turn_table(pool.certifying_turn_table_for(&g, &p_car_nohw));
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, a, b, _) in &trips {
            let sa = snapper.snap(&g, &m, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m, *b, 500.0).unwrap();
            let t0 = Instant::now();
            let ra = s_sw.route(&g, &m, &sa, &sb);
            let ma = t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let rb = s_tt.route(&g, &m, &sa, &sb);
            let mb = t0.elapsed().as_secs_f64() * 1000.0;
            peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            if ra.as_ref().map(|f| &f.des) != rb.as_ref().map(|f| &f.des) {
                diffs += 1;
                eprintln!("  DIFF [4b. car-nohw TT-only] {name}");
            }
            sw_ms.push(ma);
            tt_ms.push(mb);
            sw_set.push(ra.as_ref().map_or(s_sw.settled, |f| f.settled));
            tt_set.push(rb.as_ref().map_or(s_tt.settled, |f| f.settled));
        }
        total_diffs += diffs;
        summarize_row("4b. car-nohw (no .w, TT-Pot)", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, trips.len(), peak_tt);
    }
    // 5. car + avoidTolls (both natural AND forced-A* via heading to exercise TT-Potential A*)
    run_capped_workload("5a. car + avoidTolls (natural)", &p_car_notolls, None, &mut s_sw, &mut s_tt, &mut total_diffs);
    {
        let m = build_metric(&p_car_notolls);
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, a, b, _) in &trips {
            let mut sa = snapper.snap(&g, &m, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m, *b, 500.0).unwrap();
            sa.dir = Some(0); // heading forces A* path while exercising car+avoidTolls certifying car.tt!
            let _ = s_sw.route(&g, &m, &sa, &sb);
            let _ = s_tt.route(&g, &m, &sa, &sb);
            let mut t_sw = [0.0; 3];
            let mut t_tt = [0.0; 3];
            let (mut ra, mut rb): (Option<Found>, Option<Found>) = (None, None);
            for rep in 0..3 {
                let t0 = Instant::now();
                ra = s_sw.route(&g, &m, &sa, &sb);
                t_sw[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                let t0 = Instant::now();
                rb = s_tt.route(&g, &m, &sa, &sb);
                t_tt[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            }
            if ra.as_ref().map(|f| &f.des) != rb.as_ref().map(|f| &f.des) {
                diffs += 1;
                eprintln!("  DIFF [5b. car+avoidTolls+hdg] {name}");
            }
            sw_ms.push(median(&mut t_sw));
            tt_ms.push(median(&mut t_tt));
            sw_set.push(ra.as_ref().map_or(s_sw.settled, |f| f.settled));
            tt_set.push(rb.as_ref().map_or(s_tt.settled, |f| f.settled));
        }
        total_diffs += diffs;
        summarize_row("5b. car + avoidTolls (hdg A*)", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, trips.len(), peak_tt);
    }

    // 6. Via-ban fallback: find real Missouri car/bike pairs whose direct TT-CCH hits ViaBanFallback!
    {
        let m_car = build_metric(&p_car);
        let mut vb_pairs: Vec<(String, Snap, Snap)> = Vec::new();
        let mut s_probe = Search::new(&g);
        // Probe endpoints around actual car via-ban restrictions in Missouri!
        let mut tested = 0usize;
        for (vi, &via_de) in g.car_via_states.iter().enumerate() {
            if vb_pairs.len() >= 20 || tested >= 400 {
                break;
            }
            let e_first = via_de >> 1;
            if e_first as usize >= g.n_edges() {
                continue;
            }
            let v_from = g.edge_from(e_first as usize);
            let c_from = g.coord(v_from);
            // Pair with a destination ~3–30 km away in the direction of the banned turn
            let dst_pt = [c_from[0] + 0.05 * ((vi % 3) as f64 - 1.0), c_from[1] + 0.05 * (((vi / 3) % 3) as f64 - 1.0)];
            let Some(sa) = snapper.snap(&g, &m_car, c_from, 100.0) else { continue };
            let Some(sb) = snapper.snap(&g, &m_car, dst_pt, 500.0) else { continue };
            tested += 1;
            let _ = s_probe.route(&g, &m_car, &sa, &sb);
            if s_probe.last_turn_table == sidewinder_core::hierarchy::turn_table::Outcome::ViaBanFallback {
                vb_pairs.push((format!("vb_{vi}"), sa, sb));
            }
        }
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, sa, sb) in &vb_pairs {
            let _ = s_sw.route(&g, &m_car, sa, sb);
            let _ = s_tt.route(&g, &m_car, sa, sb);
            let mut t_sw = [0.0; 3];
            let mut t_tt = [0.0; 3];
            let (mut ra, mut rb) = (None, None);
            for rep in 0..3 {
                let t0 = Instant::now();
                ra = s_sw.route(&g, &m_car, sa, sb);
                t_sw[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                let t0 = Instant::now();
                rb = s_tt.route(&g, &m_car, sa, sb);
                t_tt[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            }
            if ra.as_ref().map(|f| &f.des) != rb.as_ref().map(|f| &f.des) {
                diffs += 1;
                eprintln!("  DIFF [6. via-ban] {name}");
            }
            sw_ms.push(median(&mut t_sw));
            tt_ms.push(median(&mut t_tt));
            sw_set.push(ra.as_ref().map_or(s_sw.settled, |f| f.settled));
            tt_set.push(rb.as_ref().map_or(s_tt.settled, |f| f.settled));
        }
        total_diffs += diffs;
        summarize_row("6. car via-ban fallback", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, vb_pairs.len(), peak_tt);
    }

    // 6b. safer heading-constrained queries (a.dir + b.dir, all 26 trips)
    {
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, a, b, _) in &trips {
            let mut sa = snapper.snap(&g, &m_safer, *a, 500.0).unwrap();
            let mut sb = snapper.snap(&g, &m_safer, *b, 500.0).unwrap();
            sa.dir = Some(0);
            sb.dir = Some(0);
            let _ = plan::capped(&mut s_sw, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q)));
            let _ = plan::capped(&mut s_tt, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q)));
            let t0 = Instant::now();
            let ra = plan::capped(&mut s_sw, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q)));
            let ma = t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let rb = plan::capped(&mut s_tt, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q)));
            let mb = t0.elapsed().as_secs_f64() * 1000.0;
            peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            let des_a: Option<Vec<u32>> = ra.as_ref().map(|(r, _)| r.pieces.iter().map(|pc| pc.de).collect());
            let des_b: Option<Vec<u32>> = rb.as_ref().map(|(r, _)| r.pieces.iter().map(|pc| pc.de).collect());
            if des_a != des_b {
                diffs += 1;
                eprintln!("  DIFF [6b. safer heading] {name}");
            }
            sw_ms.push(ma);
            tt_ms.push(mb);
            sw_set.push(ra.as_ref().map_or(s_sw.settled, |(r, _)| r.settled));
            tt_set.push(rb.as_ref().map_or(s_tt.settled, |(r, _)| r.settled));
        }
        total_diffs += diffs;
        summarize_row("6b. safer heading (a+b dir)", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, trips.len(), peak_tt);
    }

    // 7. alternatives Phase 2 (on safer, direct, car across 26 trips)
    let mut fwd_tree = Tree::new(&g);
    let mut bwd_tree = Tree::new(&g);
    for (alt_label, p) in [
        ("7a. alternatives safer", &p_safer),
        ("7b. alternatives direct", &p_direct),
        ("7c. alternatives car", &p_car),
    ] {
        let m = build_metric(p);
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        let cfg = AltConfig::default();
        for (name, a, b, _) in &trips {
            let sa = snapper.snap(&g, &m, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m, *b, 500.0).unwrap();
            let Some((primary, rm)) = plan::capped(&mut s_tt, &g, &m, &sa, &sb, |q| Box::new(build_metric(&q))) else {
                continue;
            };
            let leg_m = rm.as_deref().unwrap_or(&m);
            let make_detour = || DetourPolicy {
                detour_cap: leg_m.p.detour_cap,
                detour_extra_m: leg_m.p.detour_extra_m,
                limit_m: None,
                direct_metric: Some(Box::new(|dp| build_metric(&dp))),
            };
            // Warmup
            let _ = alternatives::find_alternatives(
                &g,
                leg_m,
                &sa,
                &sb,
                &primary,
                cfg,
                make_detour(),
                &SearchControl::default(),
                &mut s_sw,
                &mut fwd_tree,
                &mut bwd_tree,
            );
            let _ = alternatives::find_alternatives(
                &g,
                leg_m,
                &sa,
                &sb,
                &primary,
                cfg,
                make_detour(),
                &SearchControl::default(),
                &mut s_tt,
                &mut fwd_tree,
                &mut bwd_tree,
            );

            let t0 = Instant::now();
            let res_sw = alternatives::find_alternatives(
                &g,
                leg_m,
                &sa,
                &sb,
                &primary,
                cfg,
                make_detour(),
                &SearchControl::default(),
                &mut s_sw,
                &mut fwd_tree,
                &mut bwd_tree,
            )
            .unwrap();
            let ms_a = t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let res_tt = alternatives::find_alternatives(
                &g,
                leg_m,
                &sa,
                &sb,
                &primary,
                cfg,
                make_detour(),
                &SearchControl::default(),
                &mut s_tt,
                &mut fwd_tree,
                &mut bwd_tree,
            )
            .unwrap();
            let ms_b = t0.elapsed().as_secs_f64() * 1000.0;
            peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            let des_sw: Vec<Vec<u32>> = res_sw.routes.iter().map(|r| r.pieces.iter().map(|pc| pc.de).collect()).collect();
            let des_tt: Vec<Vec<u32>> = res_tt.routes.iter().map(|r| r.pieces.iter().map(|pc| pc.de).collect()).collect();
            // `find_alternatives` caps each Phase 2 pass at `PENALTY_PASS_CAP` (500k settles).
            // When TT-Potential finishes passes where SW exhausted the settle budget, TT returns
            // additional valid alternatives while matching every route SW completed.
            if des_sw != des_tt {
                let sw_capped = des_tt.len() > des_sw.len() && res_sw.settled >= 1_500_000 && des_tt[..des_sw.len()] == des_sw[..];
                if sw_capped {
                    eprintln!(
                        "  RESCUED [{alt_label}] {name}: SW capped at {} set ({} alts) -> TT {} set ({} alts, prefix exact)",
                        res_sw.settled,
                        des_sw.len(),
                        res_tt.settled,
                        des_tt.len()
                    );
                } else {
                    diffs += 1;
                    eprintln!(
                        "  DIFF [{alt_label}] {name}: sw_cnt={} (set={}) tt_cnt={} (set={})",
                        des_sw.len(),
                        res_sw.settled,
                        des_tt.len(),
                        res_tt.settled
                    );
                }
            }
            sw_ms.push(ms_a);
            tt_ms.push(ms_b);
            sw_set.push(res_sw.settled);
            tt_set.push(res_tt.settled);
        }
        total_diffs += diffs;
        summarize_row(alt_label, &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, sw_ms.len(), peak_tt);
    }

    // 7d. Direct Phase 2 penalty-overlay pass (safer, unlimited settle budget, all 26 trips):
    // proves 0 directed-edge route diffs on every single Phase 2 corridor-penalty search!
    {
        s_sw.control = SearchControl::unlimited();
        s_tt.control = SearchControl::unlimited();
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, a, b, _) in &trips {
            let sa = snapper.snap(&g, &m_safer, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m_safer, *b, 500.0).unwrap();
            let Some((primary, rm)) = plan::capped(&mut s_tt, &g, &m_safer, &sa, &sb, |q| Box::new(build_metric(&q))) else {
                continue;
            };
            let leg_m = rm.as_deref().unwrap_or(&m_safer);
            let mut pen: Vec<(u32, f32)> = primary
                .pieces
                .iter()
                .filter(|pc| pc.de >> 1 != sa.edge && pc.de >> 1 != sb.edge)
                .map(|pc| (pc.de >> 1, leg_m.weight(pc.de) * 0.5))
                .collect();
            pen.sort_unstable_by_key(|&(e, _)| e);
            pen.dedup_by_key(|x| x.0);
            let m_pen = leg_m.clone().with_overlay(Arc::new(Overlay::new(pen)));
            let _ = s_sw.route(&g, &m_pen, &sa, &sb);
            let _ = s_tt.route(&g, &m_pen, &sa, &sb);
            let t0 = Instant::now();
            let ra = s_sw.route(&g, &m_pen, &sa, &sb);
            let ma = t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let rb = s_tt.route(&g, &m_pen, &sa, &sb);
            let mb = t0.elapsed().as_secs_f64() * 1000.0;
            peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            if ra.as_ref().map(|f| &f.des) != rb.as_ref().map(|f| &f.des) {
                diffs += 1;
                eprintln!(
                    "  DIFF [7d. alt Phase2 unlimited] {name}: sw={:?}(set={}) tt={:?}(set={})",
                    ra.as_ref().map(|f| f.weight),
                    s_sw.settled,
                    rb.as_ref().map(|f| f.weight),
                    s_tt.settled
                );
            }
            sw_ms.push(ma);
            tt_ms.push(mb);
            sw_set.push(ra.as_ref().map_or(s_sw.settled, |f| f.settled));
            tt_set.push(rb.as_ref().map_or(s_tt.settled, |f| f.settled));
        }
        s_sw.control = SearchControl::default();
        s_tt.control = SearchControl::default();
        total_diffs += diffs;
        summarize_row("7d. alt Phase2 safer (nocap)", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, sw_ms.len(), peak_tt);
    }

    // 8. Adversarial river-bridge hard-avoid closure (block a 500m-radius cluster around the
    //    Missouri River crossing on cross-river trips, forcing huge multi-km / multi-county detours!).
    {
        let river_trips = [
            "stl_to_st_charles",
            "stl_to_wentzville",
            "stl_to_columbia",
            "stl_to_kansas_city",
            "columbia_to_jefferson_city",
        ];
        for (mode_label, base_p) in [("8a. river-bridge closure safer", &p_safer), ("8b. river-bridge closure car", &p_car)] {
            let m_base = build_metric(base_p);
            let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let (mut diffs, mut peak_tt) = (0, 0);
            for &tname in &river_trips {
                let Some((_, a, b, _)) = trips.iter().find(|t| t.0 == tname) else { continue };
                let sa = snapper.snap(&g, &m_base, *a, 500.0).unwrap();
                let sb = snapper.snap(&g, &m_base, *b, 500.0).unwrap();
                let Some((base_r, _)) = plan::capped(&mut s_tt, &g, &m_base, &sa, &sb, |q| Box::new(build_metric(&q))) else {
                    continue;
                };
                // Find the longest bridge / river-crossing edge on the route (or middle bridge edge).
                let bridge_de = base_r
                    .pieces
                    .iter()
                    .filter(|pc| g.way_flags_of(pc.de) & W_BRIDGE != 0)
                    .max_by(|x, y| x.len.total_cmp(&y.len))
                    .map(|pc| pc.de)
                    .unwrap_or(base_r.pieces[base_r.pieces.len() / 2].de);
                let center = g.coord(g.edge_from((bridge_de >> 1) as usize));
                // Hard-block EVERY edge within 800m of the bridge midpoint so parallel ramps/decks are blocked too!
                let blocked: Vec<u32> = (0..g.n_edges() as u32)
                    .filter(|&e| haversine(g.coord(g.edge_from(e as usize)), center) <= 800.0)
                    .collect();
                let ov = Arc::new(Overlay::with_blocked(Vec::new(), blocked));
                let make_m = |p: &Params| build_metric(p).with_overlay(Arc::clone(&ov));
                let m = make_m(base_p);

                let _ = plan::capped(&mut s_sw, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                let _ = plan::capped(&mut s_tt, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));

                let t0 = Instant::now();
                let r_sw = plan::capped(&mut s_sw, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                let ms_a = t0.elapsed().as_secs_f64() * 1000.0;
                let t0 = Instant::now();
                let r_tt = plan::capped(&mut s_tt, &g, &m, &sa, &sb, |q| Box::new(make_m(&q)));
                let ms_b = t0.elapsed().as_secs_f64() * 1000.0;
                peak_tt = peak_tt.max(s_tt.tt_potential.bytes());

                let des_a: Option<Vec<u32>> = r_sw.as_ref().map(|(r, _)| r.pieces.iter().map(|pc| pc.de).collect());
                let des_b: Option<Vec<u32>> = r_tt.as_ref().map(|(r, _)| r.pieces.iter().map(|pc| pc.de).collect());
                if des_a != des_b {
                    diffs += 1;
                    eprintln!("  DIFF [{mode_label}] {tname}");
                }
                let sa_n = r_sw.as_ref().map_or(s_sw.settled, |(r, _)| r.settled);
                let sb_n = r_tt.as_ref().map_or(s_tt.settled, |(r, _)| r.settled);
                eprintln!(
                    "    bridge {tname}: SW={ms_a:.2}ms ({sa_n} set) -> TT={ms_b:.2}ms ({sb_n} set) ({:.2}x)",
                    ms_a / ms_b.max(1e-6)
                );
                sw_ms.push(ms_a);
                tt_ms.push(ms_b);
                sw_set.push(sa_n);
                tt_set.push(sb_n);
            }
            total_diffs += diffs;
            summarize_row(mode_label, &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, sw_ms.len(), peak_tt);
        }
    }

    // Extra: short city trips (0.3–1.2 km) with on-route soft avoid to verify zero short-trip regression!
    {
        let short_pts = [
            ("short_0.3km", [-90.2555, 38.6075], [-90.2520, 38.6075]),
            ("short_0.5km", [-90.2615, 38.6442], [-90.2558, 38.6442]),
            ("short_0.8km", [-90.2238, 38.6025], [-90.2145, 38.6025]),
            ("short_1.2km", [-90.2855, 38.6388], [-90.2718, 38.6388]),
            ("short_1.8km", [-90.2498, 38.6142], [-90.2295, 38.6142]),
        ];
        let (mut sw_ms, mut tt_ms, mut sw_set, mut tt_set) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut diffs, mut peak_tt) = (0, 0);
        for (name, a, b) in short_pts {
            let sa = snapper.snap(&g, &m_safer, a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m_safer, b, 500.0).unwrap();
            let base = s_tt.route(&g, &m_safer, &sa, &sb).unwrap();
            let mid = base.des[base.des.len() / 2] >> 1;
            let ov = Arc::new(Overlay::new(vec![(mid, 600.0)]));
            let m = build_metric(&p_safer).with_overlay(ov);
            let _ = s_sw.route(&g, &m, &sa, &sb);
            let _ = s_tt.route(&g, &m, &sa, &sb);
            let mut t_sw = [0.0; 7];
            let mut t_tt = [0.0; 7];
            let (mut ra, mut rb) = (None, None);
            for rep in 0..7 {
                let t0 = Instant::now();
                ra = s_sw.route(&g, &m, &sa, &sb);
                t_sw[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                let t0 = Instant::now();
                rb = s_tt.route(&g, &m, &sa, &sb);
                t_tt[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                peak_tt = peak_tt.max(s_tt.tt_potential.bytes());
            }
            if ra.as_ref().map(|f| &f.des) != rb.as_ref().map(|f| &f.des) {
                diffs += 1;
                eprintln!("  DIFF [short] {name}");
            }
            let ma = median(&mut t_sw);
            let mb = median(&mut t_tt);
            let sa_n = ra.as_ref().unwrap().settled;
            let sb_n = rb.as_ref().unwrap().settled;
            eprintln!("    {name}: SW={ma:.3}ms ({sa_n} set) -> TT={mb:.3}ms ({sb_n} set)");
            sw_ms.push(ma);
            tt_ms.push(mb);
            sw_set.push(sa_n);
            tt_set.push(sb_n);
        }
        total_diffs += diffs;
        summarize_row("short 0.3-1.8km safer avoid", &sw_ms, &tt_ms, &sw_set, &tt_set, diffs, short_pts.len(), peak_tt);
    }

    s_tt.trim();
    eprintln!(
        "After trim(): tt_potential.bytes() = {} B ({:.1} KiB)",
        s_tt.tt_potential.bytes(),
        s_tt.tt_potential.bytes() as f64 / 1024.0
    );
    assert_eq!(total_diffs, 0, "MUST have 0 directed-edge route diffs across all 8 Missouri workloads");
}
