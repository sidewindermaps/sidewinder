//! Real OSM fixture (`tests/fixtures/tower-grove.osm.pbf`) end-to-end validation
//! for `SWTTCH03` Parametric Turn-Table CCH on a `--no-down` hierarchy.

use serde_json::json;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::hierarchy::customize::TopologyPrep;
use sidewinder_core::hierarchy::turn_table::v3::format::assert_v2_v3_weight_parity;
use sidewinder_core::hierarchy::turn_table::v3::{ColdClimbBufV3, DEFAULT_SAFER_PIN_RUNGS, ParametricSpec, customize_parametric_to_file_with_prep};
use sidewinder_core::hierarchy::turn_table::{self, Profile, StreamOptions, TtFormat, customize_to_file_with_prep_format};
use sidewinder_core::hierarchy::{self, Junctions, OrderParams, junction_hierarchy, junction_order};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

fn pbf() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf")
}

#[test]
fn tower_grove_no_down_swttch03_round_trip_and_v2_parity() {
    let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).expect("read tower-grove fixture");
    let (g, _) = sidewinder_build::build(ex, None).expect("build tower-grove fixture");

    let dir = std::env::temp_dir().join(format!("sw-tower-grove-tt3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Build and write a `--no-down` hierarchy (`has_down = false`) and reload it from disk.
    let j = Junctions::of(&g);
    let ord = junction_order(&j, &OrderParams::default());
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("tower-grove.swmap.hier");
    h_built.write_serving(&hier_path, &json!({ "graph": hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = hierarchy::load(&hier_path, &g).unwrap();
    assert!(loaded_hier.down.is_none(), "hierarchy must be --no-down (has_down = false)");
    let h = Arc::new(loaded_hier.hierarchy);
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer", &safer_base, spec.clone()).unwrap();
    let hot_min = 16u32;

    let tt3_path = turn_table::path_for(&hier_path, &prof_v3);
    let opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 { hot_min, spec: spec.clone() },
        ..StreamOptions::default()
    };
    let rep = customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &opts)
        .unwrap()
        .unwrap();
    assert_eq!(rep.format, 3);
    assert!(rep.file_bytes > 0);
    assert!(rep.hot_count > 0 && (rep.hot_count as usize) < h.n_states());
    assert!((rep.hot_bytes & 4095) == 0 && rep.hot_bytes >= rep.hot_raw_bytes);
    assert!(rep.counts.up_segments >= rep.counts.up_entries);
    assert!(rep.counts.down_segments >= rep.counts.down_entries);

    // `load_verified` on `--no-down` hierarchy must pass deep verification, leave `order`
    // unpopulated, and expose a non-empty page-aligned `hot_pin_ranges()`.
    let order_lock = Arc::new(OnceLock::new());
    let loaded_v3 = turn_table::load_verified(&tt3_path, &g, &id, Arc::clone(&h), None, Arc::clone(&order_lock)).unwrap();
    assert!(order_lock.get().is_none(), "V3 load_verified must not populate order");
    assert_eq!(loaded_v3.table.format_version(), 3);
    assert_eq!(loaded_v3.table.parametric_spec(), Some(&spec));
    let pin = loaded_v3.table.hot_pin_ranges().expect("V3 must expose hot_pin_ranges");
    assert!(!pin.records.is_empty());
    assert_eq!(pin.records.as_ptr() as usize & 4095, 0, "hot records slice must be page-aligned");

    let v3 = loaded_v3.table.v3().unwrap();
    assert_eq!(v3.hot_count(), rep.hot_count as usize);
    let mut cbuf = ColdClimbBufV3::default();
    for pos in 0..v3.n_nodes() as u32 {
        let nid = v3.record_node_id(pos).unwrap();
        assert_eq!(v3.record_deg(pos).unwrap(), g.out_arcs(nid).len());
        if v3.is_hot(pos) {
            assert!(v3.hot_climb(pos).is_some(), "hot record {pos} must decode cleanly");
        } else {
            assert!(v3.cold_climb(pos, &mut cbuf).is_some(), "cold record {pos} must decode cleanly");
        }
    }

    // Verify exact parity (< 1e-5 relative error) against scalar `SWTTCH02` across all 6 pinned rungs.
    for &d in &DEFAULT_SAFER_PIN_RUNGS {
        let mut p_d = safer_base.clone();
        p_d.distance_influence = d;
        let prof_v2 = Profile::of(&g, "safer", &p_d).unwrap();
        let v2_path = dir.join(format!("tower-grove-v2-d{d}.tt"));
        customize_to_file_with_prep_format(
            &v2_path,
            &g,
            &h,
            &id,
            &prof_v2,
            true,
            TtFormat::V2 { hot_min },
            &prep,
            &json!({}),
            Some(&dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let loaded_v2 = turn_table::load_verified(&v2_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let m_d = Metric::lazy(&g, p_d);
        let (checked_entries, checked_turns) = assert_v2_v3_weight_parity(&loaded_v2.table, &loaded_v3.table, &g, &m_d, d, 1e-5).unwrap();
        assert!(checked_entries > 0 && checked_turns > 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tower_grove_no_down_swttch03_query_capped_certification_and_rphast() {
    use sidewinder_core::cost::Overlay;
    use sidewinder_core::hierarchy::Pool;
    use sidewinder_core::hierarchy::turn_table::prefetch;
    use sidewinder_core::hierarchy::turn_table::{MatrixCell, Outcome, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, metric_eligible};
    use sidewinder_core::kinds::N_VIA_BAN;
    use sidewinder_core::plan::Planner;
    use sidewinder_core::search::{Search, SearchControl};
    use sidewinder_core::snap::Snapper;
    use sidewinder_core::via_bans;

    let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).expect("read tower-grove fixture");
    let (g, _) = sidewinder_build::build(ex, None).expect("build tower-grove fixture");

    let dir = std::env::temp_dir().join(format!("sw-tower-grove-tt3-3b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Build `--no-down` hierarchy + `safer-parametric` (`SWTTCH03`) + `direct` (`SWTTCH02`).
    let j = Junctions::of(&g);
    let ord = junction_order(&j, &OrderParams::default());
    let h_built = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir.join("tower-grove.swmap.hier");
    h_built.write_serving(&hier_path, &json!({ "graph": hierarchy::stamp_of(&g) })).unwrap();

    let loaded_hier = hierarchy::load(&hier_path, &g).unwrap();
    assert!(loaded_hier.down.is_none());
    let h = Arc::new(loaded_hier.hierarchy);
    let id = h.id();
    let prep = TopologyPrep::with_order(&h, ord);
    let hot_min = 16u32;

    let safer_base = Params::builtin("safer", None).unwrap();
    let spec = ParametricSpec::safer_default();
    let prof_v3 = Profile::of_parametric(&g, "safer-parametric", &safer_base, spec.clone()).unwrap();
    let tt3_path = turn_table::path_for(&hier_path, &prof_v3);
    let v3_opts = StreamOptions {
        spill_parent: Some(&dir),
        format: TtFormat::V3 { hot_min, spec: spec.clone() },
        ..StreamOptions::default()
    };
    customize_parametric_to_file_with_prep(&tt3_path, &g, &id, &h, &prep, &prof_v3, &json!({}), &v3_opts)
        .unwrap()
        .unwrap();

    let direct_base = Params::builtin("direct", None).unwrap();
    let prof_direct = Profile::of(&g, "direct", &direct_base).unwrap();
    customize_to_file_with_prep_format(
        &turn_table::path_for(&hier_path, &prof_direct),
        &g,
        &h,
        &id,
        &prof_direct,
        true,
        TtFormat::V2 { hot_min },
        &prep,
        &json!({}),
        Some(&dir),
        &|| false,
    )
    .unwrap()
    .unwrap();

    let pool = Arc::new(Pool::load(&hier_path, &g).unwrap());
    assert!(!pool.has_down());
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    assert!(pool.order.get().is_none(), "V3+V2 pool must leave order unallocated");
    assert_eq!(pool.turn_tables.len(), 2);

    let snapper = Snapper::new(&g);
    let m_safer_base = Metric::lazy(&g, safer_base.clone());
    // Sample 24 bike-reachable snaps across Tower Grove.
    let mut snaps = Vec::new();
    let step = (g.n_edges() / 40).max(1);
    for e in (0..g.n_edges()).step_by(step) {
        let de = (e as u32) * 2;
        if m_safer_base.weight(de).is_finite() {
            let pts = g.edge_points(e);
            let raw = pts[pts.len() / 2];
            let p = [f64::from(raw[0]) * 1e-7, f64::from(raw[1]) * 1e-7];
            if let Some(s) = snapper.snap(&g, &m_safer_base, p, 30.0) {
                snaps.push(s);
                if snaps.len() == 24 {
                    break;
                }
            }
        }
    }
    assert!(snaps.len() >= 16, "expected >= 16 reachable snaps in tower-grove");

    let pairs: Vec<(usize, usize)> = (0..snaps.len())
        .flat_map(|i| [(i, (i + 7) % snaps.len()), (i, (i + 13) % snaps.len())])
        .take(40)
        .collect();

    let mut search_tt = Search::new(&g);
    let mut search_ref = Search::new(&g);
    search_ref.disable_turn_tables = true;

    // 1. Exact parity across all 6 pinned rungs `{200, 400, 800, 1600, 3200, 6400}` (`Outcome::Used`).
    for &d in &DEFAULT_SAFER_PIN_RUNGS {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        let tt = pool.turn_table_for(&g, &p).expect("pinned rung must resolve to V3");
        assert_eq!(tt.format_version(), 3);
        let m = Metric::lazy(&g, p).with_turn_table(Some(tt));
        for &(ia, ib) in &pairs {
            let (a, b) = (&snaps[ia], &snaps[ib]);
            let want = search_ref.route(&g, &m, a, b);
            let got = search_tt.route(&g, &m, a, b);
            assert_eq!(search_tt.last_turn_table, Outcome::Used, "pinned d={d} pair ({ia},{ib})");
            match (want, got) {
                (Some(w), Some(r)) => {
                    let rel = (f64::from(r.weight) - f64::from(w.weight)).abs() / f64::from(w.weight).max(1.0);
                    assert!(rel <= 1e-4, "pinned d={d} pair ({ia},{ib}): got={} want={}", r.weight, w.weight);
                }
                (None, None) => {}
                (w, r) => panic!("reachability mismatch d={d} ({ia},{ib}): want={} got={}", w.is_some(), r.is_some()),
            }
        }
        // Also exercise forced-cold prefetch & unpack path on a subset of pairs.
        let _cold = prefetch::force_cold_guard();
        for &(ia, ib) in pairs.iter().take(6) {
            let (a, b) = (&snaps[ia], &snaps[ib]);
            let want = search_ref.route(&g, &m, a, b);
            let got = search_tt.route(&g, &m, a, b);
            assert_eq!(search_tt.last_turn_table, Outcome::Used, "forced-cold d={d} ({ia},{ib})");
            if let (Some(w), Some(r)) = (want, got) {
                let rel = (f64::from(r.weight) - f64::from(w.weight)).abs() / f64::from(w.weight).max(1.0);
                assert!(rel <= 1e-4, "forced-cold d={d} ({ia},{ib}): got={} want={}", r.weight, w.weight);
            }
        }
    }

    // 2. Intermediate unpinned `{300, 1200, 2400}`: `Outcome::Used` and <= 0.1% relative cost vs A*.
    for &d in &[300.0f32, 1200.0, 2400.0] {
        let mut p = safer_base.clone();
        p.distance_influence = d;
        let tt = pool.turn_table_for(&g, &p).expect("intermediate rung must resolve to V3");
        assert_eq!(tt.format_version(), 3);
        let m = Metric::lazy(&g, p).with_turn_table(Some(tt));
        for &(ia, ib) in pairs.iter().take(20) {
            let (a, b) = (&snaps[ia], &snaps[ib]);
            let want = search_ref.route(&g, &m, a, b);
            let got = search_tt.route(&g, &m, a, b);
            assert_eq!(search_tt.last_turn_table, Outcome::Used, "intermediate d={d} ({ia},{ib})");
            if let (Some(w), Some(r)) = (want, got) {
                let rel = (f64::from(r.weight) - f64::from(w.weight)) / f64::from(w.weight).max(1.0);
                assert!(
                    (-1e-4..=0.0012).contains(&rel),
                    "intermediate d={d} ({ia},{ib}): got={} want={} rel={rel}",
                    r.weight,
                    w.weight
                );
            }
        }
    }

    // 3. `Planner::plan_capped` exact parity vs A* with `Outcome::Used` on primary AND retries.
    for (label, cap, extra_m) in [("default-cap", safer_base.detour_cap, safer_base.detour_extra_m), ("tight-cap", 1.05, 0.0)] {
        let mut p_cap = safer_base.clone();
        p_cap.detour_cap = cap;
        p_cap.detour_extra_m = extra_m;
        let tt = pool.turn_table_for(&g, &p_cap).unwrap();
        let m_cap = Metric::lazy(&g, p_cap).with_turn_table(Some(tt));
        let mut planner_tt = Planner::new(&g, &m_cap, &snapper).with_hierarchy(Some(Arc::clone(&pool)));
        let mut planner_ref = Planner::new(&g, &m_cap, &snapper).with_hierarchy(Some(Arc::clone(&pool)));
        planner_ref.search.disable_turn_tables = true;
        let mut used_count = 0usize;
        for &(ia, ib) in pairs.iter().take(16) {
            let (pa, pb) = (snaps[ia].point, snaps[ib].point);
            let want = planner_ref.plan_capped(pa, pb);
            let got = planner_tt.plan_capped(pa, pb);
            match (want, got) {
                (Ok(w), Ok(r)) => {
                    assert_eq!(planner_tt.search.last_turn_table, Outcome::Used, "{label} pair ({ia},{ib})");
                    used_count += 1;
                    assert!(
                        (r.distance - w.distance).abs() <= 0.5,
                        "{label} pair ({ia},{ib}) distance mismatch: got={} want={}",
                        r.distance,
                        w.distance
                    );
                    assert!(
                        (r.time - w.time).abs() <= 0.5,
                        "{label} pair ({ia},{ib}) time mismatch: got={} want={}",
                        r.time,
                        w.time
                    );
                }
                (Err(_), Err(_)) => {}
                (w, r) => panic!("{label} reachability mismatch ({ia},{ib}): want={} got={}", w.is_ok(), r.is_ok()),
            }
        }
        assert!(used_count > 0, "{label} must route at least one pair via SWTTCH03");
    }

    // 4. Track B zero-touch certification:
    //    (a) `safer + off-route avoid` overlay hits SWTTCH03 at pinned {200, 400, 800},
    //        refuses certification (`Outcome::Ineligible`) at unpinned d=300.
    {
        // Pick an edge NOT on the first route so the overlay is guaranteed off-route.
        let (a, b) = (&snaps[0], &snaps[7]);
        let base_found = search_ref.route(&g, &m_safer_base, a, b).expect("reachable pair");
        let on_route: std::collections::HashSet<u32> = base_found.des.iter().map(|&de| de >> 1).collect();
        let off_edge = (0..g.n_edges() as u32).find(|e| !on_route.contains(e)).expect("off-route edge");
        let overlay = Arc::new(Overlay::new(vec![(off_edge, 5000.0)]));

        for &d in &[200.0f32, 400.0, 800.0] {
            let mut p = safer_base.clone();
            p.distance_influence = d;
            let tt = pool.turn_table_for(&g, &p).unwrap();
            let m = Metric::lazy(&g, p).with_turn_table(Some(tt)).with_overlay(Arc::clone(&overlay));
            let want = search_ref.route(&g, &m, a, b).unwrap();
            let got = search_tt.route(&g, &m, a, b).unwrap();
            assert_eq!(search_tt.last_turn_table, Outcome::Used, "off-route avoid at pinned d={d} must certify");
            assert!((f64::from(got.weight) - f64::from(want.weight)).abs() <= 1e-4 * f64::from(want.weight).max(1.0));
        }

        let mut p300 = safer_base.clone();
        p300.distance_influence = 300.0;
        let tt300 = pool.turn_table_for(&g, &p300).unwrap();
        let m300 = Metric::lazy(&g, p300).with_turn_table(Some(tt300)).with_overlay(overlay);
        let want300 = search_ref.route(&g, &m300, a, b).unwrap();
        let got300 = search_tt.route(&g, &m300, a, b).unwrap();
        assert_eq!(
            search_tt.last_turn_table,
            Outcome::Ineligible,
            "off-route avoid at unpinned d=300 must refuse Track B certification"
        );
        assert!((f64::from(got300.weight) - f64::from(want300.weight)).abs() <= 1e-4 * f64::from(want300.weight).max(1.0));
    }

    //    (b) `safer + newRider` hits certifying SWTTCH03 at pinned {200, 400, 800},
    //        refuses certification (`certifying_turn_table_for == None`) at unpinned d=300.
    {
        for &d in &[200.0f32, 400.0, 800.0] {
            let mut p = safer_base.clone();
            p.new_rider = true;
            p.distance_influence = d;
            assert!(pool.turn_table_for(&g, &p).is_none());
            let cert = pool.certifying_turn_table_for(&g, &p).expect("pinned newRider must get certifying V3");
            assert_eq!(cert.0.format_version(), 3);
            assert_eq!(cert.1.distance_influence, d);
            let m = Metric::lazy(&g, p).with_certifying_turn_table(Some(cert));
            let mut certified_hits = 0usize;
            for &(ia, ib) in pairs.iter().take(24) {
                let (a, b) = (&snaps[ia], &snaps[ib]);
                let want = search_ref.route(&g, &m, a, b);
                let got = search_tt.route(&g, &m, a, b);
                if search_tt.last_turn_table == Outcome::Used {
                    certified_hits += 1;
                }
                match (want, got) {
                    (Some(w), Some(r)) => {
                        let rel = (f64::from(r.weight) - f64::from(w.weight)).abs() / f64::from(w.weight).max(1.0);
                        assert!(rel <= 1e-4, "newRider d={d} ({ia},{ib}): got={} want={}", r.weight, w.weight);
                    }
                    (None, None) => {}
                    _ => panic!("newRider reachability mismatch d={d} ({ia},{ib})"),
                }
            }
            assert!(certified_hits > 0, "expected >= 1 zero-touch certified hit for newRider at d={d}");
        }

        let mut p300 = safer_base.clone();
        p300.new_rider = true;
        p300.distance_influence = 300.0;
        assert!(
            pool.certifying_turn_table_for(&g, &p300).is_none(),
            "newRider at unpinned d=300 must not receive certifying V3"
        );
    }

    // 5. `SharedForwardQuery` + `TurnTableRphastQuery` exact matrix parity at d=200 & d=800 + out-of-range d=100.
    {
        let ctrl = SearchControl::unlimited();
        let mut shared = SharedForwardQuery::default();
        let mut rphast = TurnTableRphastQuery::default();
        let dsts = &snaps[..10];
        let srcs = &snaps[..4];

        for &d in &[200.0f32, 800.0] {
            let mut p = safer_base.clone();
            p.distance_influence = d;
            let tt = pool.turn_table_for(&g, &p).unwrap();
            let m = Metric::lazy(&g, p).with_turn_table(Some(Arc::clone(&tt)));
            assert!(metric_eligible(&m).is_some());

            let sel = TurnTableTargetSelection::new(&tt, &g, &m, dsts, &ctrl).unwrap();
            let (mat, _) = rphast.many_to_many(&tt, &g, &m, &sel, srcs, &ctrl).unwrap();
            let mut row_s = vec![MatrixCell::Unreachable; dsts.len()];
            for (si, src) in srcs.iter().enumerate() {
                shared.one_to_many(&tt, &g, &m, src, dsts, &ctrl, &mut row_s).unwrap();
                for (di, dst) in dsts.iter().enumerate() {
                    let want = search_ref.route(&g, &m, src, dst);
                    match (want, row_s[di], mat[si * dsts.len() + di]) {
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
                            assert!((ds - dr).abs() <= 1e-3 && (ts - tr).abs() <= 1e-3);
                        }
                        (None, MatrixCell::Unreachable, MatrixCell::Unreachable) => {}
                        (w, cs, cr) => panic!("matrix mismatch d={d} ({si},{di}): want={} shared={cs:?} rphast={cr:?}", w.is_some()),
                    }
                }
            }
        }

        // Out-of-range d=100 is ineligible for both RPHAST and SharedForwardQuery.
        let mut p100 = safer_base.clone();
        p100.distance_influence = 100.0;
        let tt_v3 = pool.turn_table_for(&g, &safer_base).unwrap();
        let m100 = Metric::lazy(&g, p100).with_turn_table(Some(Arc::clone(&tt_v3)));
        assert!(metric_eligible(&m100).is_none());
        let mut out100 = vec![MatrixCell::Unreachable; 4];
        shared.one_to_many(&tt_v3, &g, &m100, &snaps[0], &snaps[..4], &ctrl, &mut out100).unwrap();
        assert!(out100.iter().all(|&c| c == MatrixCell::Fallback(Outcome::Ineligible)));

        // Multi-edge via-ban triggers `ViaBanFallback` cleanly on V3 direct query, SharedForwardQuery, and RPHAST.
        let found_vb = search_ref
            .route(&g, &m_safer_base, &snaps[0], &snaps[7])
            .filter(|f| f.des.len() >= 3)
            .expect("need >= 3-edge route for via-ban test");
        let ban_chain = vec![found_vb.des[0], found_vb.des[1], found_vb.des[2]];
        let mut g_vb = g.clone();
        let expanded = via_bans::expand(&[ban_chain], g_vb.n_edges() * 2, |de| g_vb.head(de), |de| g_vb.out_arcs(g_vb.head(de)).to_vec());
        let mut flags = g_vb.node_flags.to_vec();
        for &v in &expanded.junctions {
            flags[v as usize] |= u32::from(N_VIA_BAN);
        }
        g_vb.node_flags = Box::leak(flags.into_boxed_slice());
        g_vb.via_states = Box::leak(expanded.states.into_boxed_slice());
        g_vb.via_turns = Box::leak(expanded.turns.into_boxed_slice());
        g_vb.via_back = Box::leak(expanded.back.into_boxed_slice());
        g_vb.via_clones = Box::leak(expanded.clones.into_boxed_slice());

        let m_vb = Metric::lazy(&g_vb, safer_base.clone()).with_turn_table(Some(Arc::clone(&tt_v3)));
        let mut s_vb = Search::new(&g_vb);
        let _ = s_vb.route(&g_vb, &m_vb, &snaps[0], &snaps[7]);
        assert_eq!(s_vb.last_turn_table, Outcome::ViaBanFallback);
        let mut cell_s = [MatrixCell::Unreachable];
        shared
            .one_to_many(&tt_v3, &g_vb, &m_vb, &snaps[0], std::slice::from_ref(&snaps[7]), &ctrl, &mut cell_s)
            .unwrap();
        assert_eq!(cell_s[0], MatrixCell::Fallback(Outcome::ViaBanFallback));
        let sel_vb = TurnTableTargetSelection::new(&tt_v3, &g_vb, &m_vb, std::slice::from_ref(&snaps[7]), &ctrl).unwrap();
        let mut cell_r = [MatrixCell::Unreachable];
        rphast.one_to_many(&tt_v3, &g_vb, &m_vb, &sel_vb, &snaps[0], &ctrl, &mut cell_r).unwrap();
        assert_eq!(cell_r[0], MatrixCell::Fallback(Outcome::ViaBanFallback));
    }

    assert!(pool.order.get().is_none(), "V3 tests on --no-down must never allocate Pool::order");
    let _ = std::fs::remove_dir_all(&dir);
}
