//! Independent regression cases for the L03 review.
//!
//! The two `#[ignore]`d tests below are counterexamples: known landmark-exactness
//! failures, kept as a record of them. They go away with #87 7e, the deletion of
//! the landmark code.
use sidewinder_core::test_support as support;
use sidewinder_core::{
    cost::{Metric, Params},
    graph, landmark_tiles, landmarks,
    search::{LOWER_BOUND_SCALE, Search},
    sections,
};
use support::{Network, at};

fn invalid_rank_file(rank: u32, label: &str) -> (graph::Graph, std::path::PathBuf) {
    let mut n = Network::new(&[[0, 0], [1000, 0]]);
    n.edge(0, 1);
    let g = n.build();
    let path = std::env::temp_dir().join(format!("sidewinder-l03-review-rank-{}-{rank}-{label}.alt", std::process::id()));
    let raw = serde_json::json!({"format":3,"stamp":landmarks::stamp_of(&g),"sets":[],"tiles":[{
        "params":Params::builtin("safer",None).unwrap(),"grid":landmark_tiles::Grid::default(),"tables":[{
            "nodes":[0],"key":[0,0],"start":0,"members":2,"scale":1.0,"bits":"bits","ranks":"ranks","rows":"rows"
        }]
    }]});
    sections::write(
        &path,
        landmarks::MAGIC3,
        &[
            ("index", &serde_json::to_vec(&raw).unwrap()),
            ("bits", bytemuck::cast_slice(&[3u64])),
            ("ranks", bytemuck::cast_slice(&[rank])),
            ("rows", bytemuck::cast_slice(&[0u16; 4])),
        ],
    )
    .unwrap();
    (g, path)
}

#[test]
fn corrupt_tile_rank_is_rejected_before_routing() {
    let (g, path) = invalid_rank_file(1, "corrupt");
    let loaded = landmarks::load_all(&path, &g);
    std::fs::remove_file(path).unwrap();
    if let Ok(loaded) = &loaded {
        let table = &loaded.tiles[0].tables()[0];
        let panic = std::panic::catch_unwind(|| table.bound(0, 1, &[0])).is_err();
        eprintln!("accepted corrupt rank; bound panics: {panic}");
    }
    assert!(loaded.is_err(), "corrupt rank must be rejected at load time");
}

fn chain(count: u32) -> graph::Graph {
    let nodes: Vec<_> = (0..=count).map(|i| [i as i32 * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for i in 0..count {
        n.edge(i, i + 1);
    }
    n.build()
}

#[test]
#[ignore = "review counterexample: accepted legacy f32 L02 tables exceed the 10 ppm allowance"]
fn legacy_l02_bound_survives_ten_ppm_margin() {
    let count = 4096u32;
    let g = chain(count);
    let p = Params::builtin("direct", None).unwrap();
    let m = Metric::cached(&g, p.clone());
    // Reproduce the pre-L03 builder's f32 distances on a chain from node 0.
    let mut d = vec![0.0f32; count as usize + 1];
    for v in 0..count as usize {
        d[v + 1] = d[v] + m.weight(v as u32 * 2);
    }
    let scale = (d[count as usize] / 65534.0).max(1e-3);
    let mut rows = Vec::new();
    for &x in &d {
        let q = (x / scale).floor().min(65534.0) as u16;
        rows.extend_from_slice(&[q, q]);
    }
    let raw = serde_json::json!([{"params":p,"nodes":[0],"scale_from":[scale],"scale_to":[scale]}]);
    let path = std::env::temp_dir().join(format!("sidewinder-l03-review-legacy-{}.alt", std::process::id()));
    sections::write(
        &path,
        landmarks::MAGIC,
        &[("index", &serde_json::to_vec(&raw).unwrap()), ("costs0", bytemuck::cast_slice(&rows))],
    )
    .unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    let lm = landmarks::pick(&sets, &p).unwrap().0;
    let mut cost = 0.0f64;
    let mut worst = (0.0f64, 0u32, 0.0f32, 0.0f64);
    // Destination is the start of the final edge: match the production
    // minimum over both destination endpoints, with the active landmark.
    for v in (0..count - 1).rev() {
        cost += f64::from(m.weight(v * 2));
        let active = lm.active(v, count - 1);
        let h = lm.bound(v, count - 1, &active).min(lm.bound(v, count, &active)) * LOWER_BOUND_SCALE;
        if f64::from(h) - cost > worst.0 {
            worst = (f64::from(h) - cost, v, h, cost);
        }
    }
    assert!(
        worst.0 <= 0.0,
        "legacy L02: node {}, h {} > remaining {} by {}",
        worst.1,
        worst.2,
        worst.3,
        worst.0
    );
}

#[test]
#[ignore = "review counterexample: lat/lon interpolation can exceed the charged great-circle fraction"]
fn partial_street_straight_bound_stays_below_remaining_cost() {
    let mut n = Network::new(&[[0, 800_000_000], [20_000_000, 800_000_000], [-100_000, 800_000_000]]);
    for _ in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        n.edge(0, 1);
    }
    // A real arrival from the west can continue onto the snapped street
    // without a turn charge that would hide the overestimate.
    n.edge(2, 0);
    let g = n.build();
    let m = Metric::cached(&g, Params::builtin("direct", None).unwrap());
    let dst = sidewinder_core::snap::Snapper::new(&g).snap(&g, &m, [1.0, 80.0], 500.0).unwrap();
    assert_eq!(m.turn((g.n_edges() as u32 - 1) * 2, dst.edge * 2), 0.0);
    let h = graph::haversine(g.coord(0), dst.point) as f32 * m.min_per_m * LOWER_BOUND_SCALE;
    let cost = (f64::from(m.weight(dst.edge * 2)) * dst.frac) as f32;
    assert!(h <= cost, "partial street: h {h} > cost {cost}, fraction {}", dst.frac);
}

#[test]
fn tile_selection_covers_settings_walks_and_retries_and_accepts_raised_turns() {
    use std::sync::Arc;
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [0, 1000], [1000, 1000], [2000, 1000]]);
    for (a, b) in [(0, 1), (1, 2), (3, 4), (4, 5), (0, 3), (1, 4), (2, 5)] {
        n.edge(a, b);
    }
    let g = n.build();
    let mut combinations = std::collections::BTreeSet::new();
    let mut checked = 0;
    let mut positive = 0;
    for mode in ["bike", "foot"] {
        for profile in ["calm", "direct", "explore", "alleycat"] {
            let Ok(base) = Params::for_request(mode, profile, false, false, "any", false, false) else {
                continue;
            };
            let m = Metric::lazy(&g, base.clone());
            let table = landmark_tiles::Table::with_landmarks(&g, &m, 100.0, vec![0, 2, 3, 5], &(0..6).collect::<Vec<_>>());
            let catalogs = vec![Arc::new(landmark_tiles::Catalog::single(base.clone(), table))];
            for hills in ["any", "avoid", "seek"] {
                for bits in 0..16 {
                    let p = Params::for_request(mode, profile, bits & 1 != 0, bits & 2 != 0, hills, bits & 4 != 0, bits & 8 != 0).unwrap();
                    if !combinations.insert(serde_json::to_string(&p).unwrap()) {
                        continue;
                    }
                    let mut m = Metric::lazy(&g, p.clone()).with_tiles(&catalogs);
                    // Alleycat's prefer-alleys setting changes a weight parameter,
                    // so its unmodified catalog must be rejected.
                    // Sided walks (the default since #79) refuse tiles: old turn-aware
                    // walking tables could overestimate a sided corner.
                    assert_eq!(
                        m.tiles.is_some(),
                        !(p.foot && p.sides) && p.alleycat_alley == base.alleycat_alley,
                        "{mode}/{profile}/{hills}/{bits}"
                    );
                    m.p.long_leg_m = 0.0;
                    m.p.tile_leg_weight = 1.0;
                    for (a, b) in [(at(&g, 0, 0.2), at(&g, 3, 0.8)), (at(&g, 6, 0.5), at(&g, 4, 0.5))] {
                        let f = Search::new(&g).route(&g, &m, &a, &b).unwrap();
                        let exact = support::reference(&g, &m, &a, &b).unwrap();
                        assert!((f64::from(f.weight) - exact).abs() < 1e-4, "{mode}/{profile}/{hills}/{bits}");
                        if let Some((c, div)) = m.tiles.as_ref() {
                            let t = c.table_for(a.point, b.point).unwrap();
                            let h = t.bound(g.edge_to[a.edge as usize], g.edge_from[b.edge as usize], &t.active(1, 4)) / div;
                            positive += usize::from(h > 0.0);
                        }
                        checked += 1;
                    }
                }
            }
            if base.foot && base.sides {
                // Sided walks never select tiles (above); nothing below applies.
                continue;
            }
            let mut changed = base.clone();
            changed.left += 1.0;
            assert!(landmark_tiles::pick(&catalogs, &changed).is_some());
            // A detour-cap retry raises distance influence, which only raises
            // stretch weights: it keeps the tiles as a looser bound (#49), and
            // still finds the best route under its own weights.
            for influence in sidewinder_core::plan::DETOUR_STEPS {
                let mut retry = base.clone();
                retry.distance_influence = influence;
                let mut m = Metric::lazy(&g, retry.clone()).with_tiles(&catalogs);
                assert!(m.tiles.is_some(), "{mode}/{profile} retry at {influence} keeps its tiles");
                m.p.long_leg_m = 0.0;
                m.p.tile_leg_weight = 1.0;
                for (a, b) in [(at(&g, 0, 0.2), at(&g, 3, 0.8)), (at(&g, 6, 0.5), at(&g, 4, 0.5))] {
                    let f = Search::new(&g).route(&g, &m, &a, &b).unwrap();
                    let exact = support::reference(&g, &m, &a, &b).unwrap();
                    assert!((f64::from(f.weight) - exact).abs() < 1e-4, "{mode}/{profile} retry at {influence}");
                }
                // A cheaper retry (lower distance influence) can't use them.
                let mut cheaper = base.clone();
                cheaper.distance_influence = base.distance_influence / 2.0;
                assert!(landmark_tiles::pick(&catalogs, &cheaper).is_none() || base.distance_influence == 0.0);
            }
        }
    }
    assert_eq!(combinations.len(), 66);
    assert_eq!(checked, 132);
    assert!(positive > 0, "exercise a nonzero tile bound");
}

#[test]
fn l03_rejects_changed_areas_and_weights_version() {
    let (mut g, path) = invalid_rank_file(0, "stamp");
    assert!(landmarks::load_all(&path, &g).is_ok());
    g.edge_area = &[graph::AREA_PARK];
    assert!(landmarks::load_all(&path, &g).is_err());
    g.edge_area = &[0];
    let sections = sections::read(&path, landmarks::MAGIC3).unwrap();
    // A newer version is refused; of the older ones, only those whose files
    // still bound this binary's models (3 for #45, 5 for #43, 6 for #50/#53,
    // 7 for #55's pushes, 8 for unaffected #59 models) are read. Version 4's
    // Alleycat tables can overestimate after the review's held-track fix.
    let current = sidewinder_core::cost::WEIGHTS_VERSION;
    for (weights, ok) in [
        (current + 1, false),
        (3, true),
        (4, false),
        (5, true),
        (6, true),
        (7, true),
        (8, true),
        (9, true),
        (10, true),
        (2, false),
        (current, true),
    ] {
        let mut index: serde_json::Value = serde_json::from_slice(sections["index"]).unwrap();
        index["stamp"]["weights"] = serde_json::json!(weights);
        if weights <= 9 {
            index["tiles"][0]["params"].as_object_mut().unwrap().remove("busy_grade");
        }
        if weights <= 6 {
            let params = index["tiles"][0]["params"].as_object_mut().unwrap();
            params.remove("through_busy");
            params.remove("through_busy_light");
        }
        let changed = path.with_extension("weights.alt");
        let bytes = serde_json::to_vec(&index).unwrap();
        sections::write(
            &changed,
            landmarks::MAGIC3,
            &[
                ("index", &bytes),
                ("bits", sections["bits"]),
                ("ranks", sections["ranks"]),
                ("rows", sections["rows"]),
            ],
        )
        .unwrap();
        let loaded = landmarks::load_all(&changed, &g);
        assert_eq!(loaded.is_ok(), ok, "weights {weights}");
        if (5..=10).contains(&weights) {
            let loaded = loaded.unwrap();
            let calm = Params::builtin("safer", None).unwrap();
            assert!(
                landmark_tiles::pick(&loaded.tiles, &calm).is_none(),
                "version {weights} bike crossing tiles are refused"
            );
            assert!(Metric::lazy(&g, calm).with_tiles(&loaded.tiles).tiles.is_none());
        }
        std::fs::remove_file(changed).unwrap();
    }
    // A version that still bounds doesn't excuse a different graph.
    g.edge_area = &[graph::AREA_PARK];
    assert!(landmarks::load_all(&path, &g).is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn old_turn_aware_tiles_on_seam_maps_wait_for_recalculation() {
    let (mut g, path) = invalid_rank_file(0, "seam-tiles");
    // Include isolated signal/stop nodes, even when no line crosses the seam.
    g.node_coord = &[[1_799_999_000, 0], [-1_799_999_000, 0]];
    let sections = sections::read(&path, landmarks::MAGIC3).unwrap();
    let changed = path.with_extension("changed.alt");
    for weights in [9, 10, sidewinder_core::cost::WEIGHTS_VERSION] {
        for turns in [false, true] {
            let mut raw: serde_json::Value = serde_json::from_slice(sections["index"]).unwrap();
            raw["stamp"]["weights"] = serde_json::json!(weights);
            raw["tiles"][0]["params"]["turns"] = serde_json::json!(turns);
            sections::write(
                &changed,
                landmarks::MAGIC3,
                &[
                    ("index", &serde_json::to_vec(&raw).unwrap()),
                    ("bits", sections["bits"]),
                    ("ranks", sections["ranks"]),
                    ("rows", sections["rows"]),
                ],
            )
            .unwrap();
            let loaded = landmarks::load_all(&changed, &g).expect("the file and continental sets remain compatible");
            assert_eq!(loaded.tiles.len(), usize::from(!turns || weights == sidewinder_core::cost::WEIGHTS_VERSION));
        }
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(changed).unwrap();
}

#[test]
fn tiles_accept_only_cheaper_turn_catalogs_and_keep_crossing_geometry_exact() {
    use std::sync::Arc;
    let fields = [
        "right",
        "left",
        "sharp_extra",
        "u_turn",
        "left_across_busy",
        "left_across_busy_light",
        "enter_busy",
        "cross_busy",
        "cross_busy_light",
        "cross_moderate",
        "through_busy",
        "through_busy_light",
    ];
    let base = Params::builtin("safer", Some(r#"{"through_busy":40,"through_busy_light":12}"#)).unwrap();
    let catalog = |p: Params| vec![Arc::new(landmark_tiles::Catalog::new(p, landmark_tiles::Grid::default(), vec![]))];
    for field in fields {
        let mut lower = serde_json::to_value(&base).unwrap();
        lower[field] = serde_json::json!(lower[field].as_f64().unwrap() / 2.0);
        let lower: Params = serde_json::from_value(lower).unwrap();
        assert!(landmark_tiles::pick(&catalog(lower.clone()), &base).is_some(), "lower {field}");
        assert!(landmark_tiles::pick(&catalog(base.clone()), &lower).is_none(), "higher {field}");
    }
    let old = Params::builtin(
        "safer",
        Some(r#"{"right":16,"left":16,"moderate_factor":0.85,"through_busy":0,"through_busy_light":0}"#),
    )
    .unwrap();
    let dearer = Params {
        right: 30.0,
        left: 30.0,
        moderate_factor: 0.65,
        ..base.clone()
    };
    assert!(landmark_tiles::pick(&catalog(old), &dearer).is_some());
    for p in [
        Params {
            crossing_signal_radius: 24.0,
            ..base.clone()
        },
        Params {
            bike_crossings: false,
            ..base.clone()
        },
    ] {
        assert!(landmark_tiles::pick(&catalog(p.clone()), &base).is_none());
        assert!(landmark_tiles::pick(&catalog(base.clone()), &p).is_none());
    }
}

#[test]
fn old_signal_weights_filter_only_affected_sets_and_tiles() {
    let (g, path) = invalid_rank_file(0, "walking");
    let sections = sections::read(&path, landmarks::MAGIC3).unwrap();
    for weights in [3, 5, 6, 7, 8, 9, 10, sidewinder_core::cost::WEIGHTS_VERSION] {
        for model in [
            "safer",
            "direct",
            "explore",
            "gh-plain",
            "bike-left-only",
            "bike-moderate-only",
            "bike-through-only",
            "bike-equal-signals",
            "walk-chill",
            "walk-direct",
            "walk-explore",
            "gh-foot",
            "gh-direct-walk",
            "gh-local-walk",
            "gh-explore-walk",
            "left-only",
            "zero-turns",
        ] {
            let params = match model {
                "bike-left-only" => Params::builtin("gh-plain", Some(r#"{"turns":true,"left_across_busy":10}"#)).unwrap(),
                "bike-moderate-only" => Params::builtin("gh-plain", Some(r#"{"turns":true,"cross_moderate":10}"#)).unwrap(),
                "bike-through-only" => Params::builtin("gh-plain", Some(r#"{"turns":true,"through_busy":10}"#)).unwrap(),
                "bike-equal-signals" => Params::builtin("gh-plain", Some(r#"{"turns":true,"cross_busy":10,"cross_busy_light":10}"#)).unwrap(),
                "left-only" => Params::builtin("gh-foot", Some(r#"{"turns":true,"left_across_busy":10}"#)).unwrap(),
                "zero-turns" => Params::builtin("gh-foot", Some(r#"{"turns":true}"#)).unwrap(),
                _ => Params::builtin(model, None).unwrap(),
            };
            let mut raw: serde_json::Value = serde_json::from_slice(sections["index"]).unwrap();
            raw["stamp"]["weights"] = serde_json::json!(weights);
            raw["tiles"][0]["params"] = serde_json::to_value(&params).unwrap();
            raw["sets"] = serde_json::json!([{"params":params,"nodes":[0],"scale_from":[1.0],"scale_to":[1.0]}]);
            let changed = path.with_extension("walking.alt");
            sections::write(
                &changed,
                landmarks::MAGIC3,
                &[
                    ("index", &serde_json::to_vec(&raw).unwrap()),
                    ("bits", sections["bits"]),
                    ("ranks", sections["ranks"]),
                    ("rows", sections["rows"]),
                    ("costs0", bytemuck::cast_slice(&[0u16; 4])),
                ],
            )
            .unwrap();
            let loaded = landmarks::load_all(&changed, &g).unwrap();
            let approach = params.foot && matches!(model, "walk-chill" | "walk-explore" | "gh-local-walk" | "gh-explore-walk");
            let walking_turn = params.foot && matches!(model, "walk-chill" | "walk-direct" | "walk-explore" | "left-only");
            let bike_turn = matches!(model, "safer" | "explore" | "bike-left-only" | "bike-moderate-only" | "bike-through-only");
            let accepted = !(weights < 9 && walking_turn || weights < 11 && (approach || bike_turn));
            assert_eq!(!loaded.tiles.is_empty(), accepted, "tile {weights}: {model}");
            // A sided walk (the default since #79) never selects a tile.
            assert_eq!(
                landmark_tiles::pick(&loaded.tiles, &params).is_some(),
                accepted && !(params.foot && params.sides),
                "selected tile {weights}: {model}"
            );
            assert_eq!(!loaded.sets.is_empty(), weights >= 11 || !approach, "continental {weights}: {model}");
            // L02 has no weights stamp: affected walking sets cannot prove
            // compatibility; all bike and Direct walking sets still load.
            let legacy = path.with_extension("legacy.alt");
            sections::write(
                &legacy,
                landmarks::MAGIC,
                &[
                    ("index", &serde_json::to_vec(&raw["sets"]).unwrap()),
                    ("costs0", bytemuck::cast_slice(&[0u16; 4])),
                ],
            )
            .unwrap();
            assert_eq!(!landmarks::load_all(&legacy, &g).unwrap().sets.is_empty(), !approach, "L02: {model}");
            std::fs::remove_file(legacy).unwrap();
            std::fs::remove_file(changed).unwrap();
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn sided_walks_keep_stretch_landmarks_but_refuse_direction_turn_tiles() {
    let g = chain(8);
    let plain = Params::builtin("walk-chill", None).unwrap();
    let m = Metric::cached(&g, plain.clone());
    let path = std::env::temp_dir().join(format!("sidewinder-sided-landmarks-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&g)).unwrap();
    builder.add(&g, &m, 2).unwrap();
    builder.finish().unwrap();
    let loaded = landmarks::load_all(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    let mut p = plain.clone();
    p.sides = true;
    p.absent_side_factor = 1.5;
    assert!(landmarks::pick(&loaded.sets, &p).is_some());
    let catalogs = vec![std::sync::Arc::new(landmark_tiles::Catalog::new(
        plain,
        landmark_tiles::Grid::default(),
        vec![],
    ))];
    assert!(landmark_tiles::pick(&catalogs, &p).is_none());
    // A falsely labelled catalog from the direction-only builder isn't safe either.
    let catalogs = vec![std::sync::Arc::new(landmark_tiles::Catalog::new(
        p.clone(),
        landmark_tiles::Grid::default(),
        vec![],
    ))];
    assert!(landmark_tiles::pick(&catalogs, &p).is_none());
    let m = Metric::cached(&g, p).with_landmarks(&loaded.sets);
    let a = at(&g, 0, 0.3);
    let b = at(&g, 7, 0.7);
    let mut search = Search::new(&g);
    let bound = search.route(&g, &m, &a, &b).unwrap();
    let mut without = m.clone();
    without.alt = None;
    assert_eq!(bound.weight, search.route(&g, &without, &a, &b).unwrap().weight);
}
