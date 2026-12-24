//! Focused admissibility checks: stamped weights refuse changed map areas,
//! and the numerical counterexamples run on every check.
use sidewinder_core::test_support as support;

use sidewinder_core::{
    cost::{self, Metric, Params},
    graph,
    hierarchy::{self, Junctions, OrderParams, Pool, weights},
    search::{LOWER_BOUND_SCALE, Search, Tree},
};
use support::{Network, at};

fn build_pool(g: &graph::Graph, p: Params, label: &str) -> (std::path::PathBuf, Pool) {
    let dir = std::env::temp_dir().join(format!("sidewinder-bounds-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hier = dir.join("g.swmap.hier");
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier, &serde_json::json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let loaded = hierarchy::load(&hier, g).unwrap();
    let profile = weights::Profile::of(g, label, &p);
    let c = weights::customize(g, &loaded.hierarchy, loaded.down.as_ref().unwrap(), &profile);
    weights::write(&weights::path_for(&hier, &profile), g, loaded.id(), &profile, &c, &serde_json::json!({})).unwrap();
    let pool = Pool::load(&hier, g).unwrap();
    (dir, pool)
}

/// Explore's area bonuses lower stretch costs, so weights built before the
/// map's areas changed could overestimate and must be refused.
#[test]
fn areas_changed_after_weights_refuse_the_file() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    n.edge(0, 1);
    n.edge(1, 2);
    let mut g = n.build();
    let p = Params::builtin("explore", None).unwrap();
    let (dir, pool) = build_pool(&g, p, "areas");
    assert_eq!(pool.profiles.len(), 1, "the same map loads its weights");
    g.edge_area = &[graph::AREA_PARK | graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE; 2];
    let reloaded = Pool::load(&dir.join("g.swmap.hier"), &g).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(reloaded.profiles.is_empty(), "weights built before the areas changed must be refused");
    assert!(!reloaded.refused.is_empty());
}

#[test]
fn weights_built_after_areas_bound_the_discounted_cost() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    for v in 0..2 {
        n.edge(v, v + 1).area = graph::AREA_PARK | graph::AREA_VIBRANT;
    }
    let g = n.build();
    let p = Params::builtin("explore", None).unwrap();
    let (dir, pool) = build_pool(&g, p.clone(), "areas-first");
    let m = Metric::lazy(&g, p).with_potential(pool.potential_for(&g, &Params::builtin("explore", None).unwrap()));
    assert!(m.potential.is_some());
    let (a, b) = (at(&g, 0, 0.2), at(&g, 1, 0.7));
    let guided = Search::new(&g).route(&g, &m, &a, &b).unwrap();
    let mut plain = m.clone();
    plain.potential = None;
    plain.min_per_m = 0.0;
    let exact = Search::new(&g).route(&g, &plain, &a, &b).unwrap();
    assert_eq!(guided.weight, exact.weight);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn walking_ferry_straight_bound_must_round_conservatively() {
    let mut n = Network::new(&[[0, 0], [1_000_004, 0]]);
    let s = n.edge(0, 1);
    s.way.flags |= graph::W_FERRY;
    s.way.road_class = sidewinder_core::kinds::RoadClass::Other as u8;
    s.way.bike_speed_fwd = 10.0;
    let g = n.build();
    let m = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
    let raw = graph::haversine(g.coord(0), g.coord(1)) as f32 * m.min_per_m;
    assert!(raw > m.weight(0), "keep the rounding counterexample");
    let h = raw * LOWER_BOUND_SCALE;
    assert!(h <= m.weight(0), "bound {h} exceeds cost {}", m.weight(0));
}

#[test]
fn ferry_detour_trees_keep_a_trip_at_the_exact_cost_limit() {
    // Zero-length connectors make the trees test a remaining ferry bound
    // before travelling it, without hiding the rounding error in another cost.
    let mut n = Network::new(&[[0, 0], [0, 0], [0, 0], [1_000_004, 0], [1_000_004, 0], [1_000_004, 0]]);
    for v in 0..5 {
        let s = n.edge(v, v + 1);
        if v == 2 {
            s.way.flags |= graph::W_FERRY;
            s.way.road_class = sidewinder_core::kinds::RoadClass::Other as u8;
            s.way.bike_speed_fwd = 10.0;
        }
    }
    let g = n.build();
    let m = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
    let (src, dst) = (at(&g, 0, 0.0), at(&g, 4, 1.0));
    let limit = m.weight(4);
    let mut tree = Tree::new(&g);
    tree.forward(&g, &m, &src, dst.point, limit);
    assert_eq!(tree.to_point(&g, &m, &dst).unwrap().0, limit);
    tree.backward(&g, &m, &dst, src.point, limit);
    assert_eq!(tree.from_point(&g, &m, &src).unwrap().0, limit);
}

#[test]
fn snapped_endpoint_bound_must_cover_fraction_rounding() {
    let mut n = Network::new(&[[0, 0], [10000, 0]]);
    for _ in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        n.edge(0, 1);
    }
    let g = n.build();
    let m = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
    let snap = sidewinder_core::snap::Snapper::new(&g)
        .snap(&g, &m, [0.001 * (1.0 - 1e-8), 0.0], 500.0)
        .unwrap();
    assert!(snap.frac < 1.0);
    assert_eq!(snap.frac as f32, 1.0, "keep the f32 endpoint counterexample");
    let h = graph::haversine(g.coord(1), snap.point) as f32 * m.min_per_m * LOWER_BOUND_SCALE;
    let remaining = (f64::from(m.weight(1)) * (1.0 - snap.frac)) as f32;
    assert!(h > 0.0 && remaining > 0.0);
    assert!(h <= remaining, "bound {h} exceeds remaining cost {remaining}");
    // Exercise partial costs in the actual search in both directions.
    let end = at(&g, snap.edge, 1.0);
    for (src, dst) in [(&snap, &end), (&end, &snap)] {
        let found = Search::new(&g).route(&g, &m, src, dst).unwrap();
        assert!(found.weight > 0.0);
        assert_eq!(found.weight, remaining);
    }
}

#[test]
fn api_settings_keep_baseline_stretch_costs_bounded() {
    use sidewinder_core::kinds::{Climb, RoadClass};
    for rc in [
        RoadClass::Residential,
        RoadClass::Cycleway,
        RoadClass::Service,
        RoadClass::Pedestrian,
        RoadClass::Secondary,
        RoadClass::Path,
    ] {
        for slope in [-16.0f32, -4.0, 0.0, 2.5, 4.5, 6.5, 12.0, 16.0] {
            let mut n = Network::new(&[[0, 0], [10000, 0]]);
            let s = n.edge(0, 1);
            s.way.road_class = rc as u8;
            s.way.bike_net = 3;
            s.way.foot_net = 3;
            s.way.bike_priority = 1.5;
            s.way.smoothness = 1;
            if rc == RoadClass::Service {
                s.way.flags3 = graph::W3_ALLEY;
            }
            s.area = graph::AREA_PARK | graph::AREA_VIBRANT;
            s.climb = Climb {
                avg_slope: slope,
                max_up_fwd: 16.0,
                max_up_bwd: 16.0,
                ..Climb::default()
            };
            let g = n.build();
            for mode in ["bike", "foot"] {
                for profile in ["calm", "direct", "explore", "alleycat"] {
                    for hills in ["any", "avoid", "seek"] {
                        for bits in 0..16 {
                            let Ok(p) = Params::for_request(mode, profile, bits & 1 != 0, bits & 2 != 0, hills, bits & 4 != 0, bits & 8 != 0) else {
                                continue;
                            };
                            let base = Metric::lazy(&g, cost::profile_only(&p));
                            let m = Metric::lazy(&g, p);
                            for de in [0, 1] {
                                let actual = m.weight(de);
                                assert!(m.min_per_m * g.edge_len(0) <= actual + actual * 1e-6);
                                assert!(base.weight(de) / cost::modifier_factor_max(&m.p) <= actual + actual * 1e-6);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn raised_distance_influence_keeps_hierarchy_weights_valid() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [30000, 0]]);
    for v in 0..3 {
        n.edge(v, v + 1);
    }
    let g = n.build();
    let base = Params::builtin("safer", None).unwrap();
    let (dir, pool) = build_pool(&g, base.clone(), "retry");
    for influence in sidewinder_core::plan::DETOUR_STEPS {
        let p = Params {
            distance_influence: influence,
            ..base.clone()
        };
        let mut m = Metric::lazy(&g, p.clone()).with_potential(pool.potential_for(&g, &p));
        assert!(m.potential.is_some());
        let (a, b) = (at(&g, 0, 0.2), at(&g, 2, 0.7));
        let found = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        m.min_per_m = 0.0;
        m.potential = None;
        let exact = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        assert_eq!(found.weight, exact.weight);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Exhaustive edge-by-edge admissibility matrix across BOTH `.char`-loaded graphs
/// and `.areas`-only fallback graphs for all built-ins, multi-channel combos,
/// pure avoidance (`quiet`), and custom `.char` channels.
#[test]
fn street_character_lowering_and_min_per_m_admissible_with_and_without_char() {
    use serde_json::json;
    use sidewinder_core::kinds::{Climb, RoadClass};
    use sidewinder_core::preferences::{Modifiers, resolve};

    // Build a diverse graph mixing road classes, busy/moderate/quiet, parks,
    // sights, vibrant areas, slopes, and varied `.char` intensities (including
    // sparse inactive edges, partial nibbles, maxed multi-channel edges, and custom channels).
    let mut net = Network::new(&[
        [0, 0],
        [5000, 0],
        [10_000, 0],
        [15_000, 0],
        [20_000, 0],
        [25_000, 0],
        [30_000, 0],
        [35_000, 0],
        [40_000, 0],
    ]);
    let configs: [(RoadClass, u8, u8, f32); 8] = [
        (RoadClass::Residential, sidewinder_core::kinds::QUIET, 0, 0.0),
        (
            RoadClass::Residential,
            sidewinder_core::kinds::QUIET,
            graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE,
            2.0,
        ),
        (RoadClass::Primary, sidewinder_core::kinds::BUSY, graph::AREA_BUSY | graph::AREA_VIBRANT, -3.0),
        (RoadClass::Primary, sidewinder_core::kinds::BUSY, graph::AREA_BUSY, 5.0),
        (
            RoadClass::Cycleway,
            sidewinder_core::kinds::QUIET,
            graph::AREA_PARK | (graph::SIGHT_GRADES << graph::AREA_SIGHT_SHIFT),
            0.0,
        ),
        (RoadClass::Footway, sidewinder_core::kinds::QUIET, graph::AREA_BUSY | graph::AREA_PARK, 0.0),
        (
            RoadClass::Secondary,
            sidewinder_core::kinds::MODERATE,
            graph::AREA_VIBRANT_EXPLORE | (4 << graph::AREA_SIGHT_SHIFT),
            4.0,
        ),
        (RoadClass::Pedestrian, sidewinder_core::kinds::QUIET, graph::AREA_VIBRANT, 0.0),
    ];
    for (i, &(rc, lv, area, slope)) in configs.iter().enumerate() {
        let e = net.edge(i as u32, (i + 1) as u32);
        e.way.road_class = rc as u8;
        e.way.level = lv;
        e.area = area;
        e.climb = Climb {
            avg_slope: slope,
            max_up_fwd: slope.max(0.0),
            max_up_bwd: (-slope).max(0.0),
            ..Climb::default()
        };
    }
    let g_fallback = net.build();
    let mut g_char = g_fallback.clone();
    // Channels: [vibrant, indie, nightlife, food, culture, waterfront, street_art, bike_bus]
    // Edge 0 and 3 remain inactive (testing 1-bit fast exit); edges 1,2,4,5,6,7 span single,
    // partial, threshold, and saturated multi-channel combinations.
    support::attach_character(
        &mut g_char,
        &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art", "bike_bus"],
        &[
            (1, &[15, 15, 15, 15, 15, 15, 15, 15]),
            (2, &[6, 0, 12, 8, 0, 0, 10, 0]),
            (4, &[0, 0, 0, 0, 15, 15, 0, 12]),
            (5, &[5, 7, 7, 7, 0, 0, 0, 0]), // below walk AREA_BUSY vibrant threshold
            (6, &[10, 12, 0, 14, 9, 4, 15, 6]),
            (7, &[0, 0, 15, 0, 0, 15, 8, 15]),
        ],
    );
    let mut g_char_tod = g_fallback.clone();
    support::attach_character_with_tod(
        &mut g_char_tod,
        &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art", "bike_bus"],
        &[
            (1, &[15, 15, 15, 15, 15, 15, 15, 15]),
            (2, &[6, 0, 12, 8, 0, 0, 10, 0]),
            (4, &[0, 0, 0, 0, 15, 15, 0, 12]),
            (5, &[5, 7, 7, 7, 0, 0, 0, 0]),
            (6, &[10, 12, 0, 14, 9, 4, 15, 6]),
            (7, &[0, 0, 15, 0, 0, 15, 8, 15]),
        ],
        &[
            (1, [15, 15, 15, 15]),
            (2, [0, 3, 13, 15]),
            (4, [15, 12, 2, 0]),
            (5, [8, 8, 8, 8]),
            (6, [14, 13, 4, 1]),
            (7, [0, 0, 10, 15]),
        ],
    );

    let custom_char = |mut p: Params, entries: &[(&str, f32)]| -> Params {
        p.custom_char = entries.iter().map(|&(k, v)| (k.to_string(), v)).collect();
        p.custom = true;
        p
    };
    let with_tod = |mut p: Params, h: u8, m: u8| -> Params {
        p.char_tod_weights = Some(cost::tod_weights_for_local_time_quantized(h, m));
        p.custom = true;
        p
    };

    let bike_models: Vec<(&str, Params)> = vec![
        ("safer", Params::builtin("safer", None).unwrap()),
        ("direct", Params::builtin("direct", None).unwrap()),
        ("explore", Params::builtin("explore", None).unwrap()),
        ("scofflaw", Params::builtin("scofflaw", None).unwrap()),
        ("bike-blank", Params::builtin("bike-blank", None).unwrap()),
        (
            "direct+nightlife=2",
            resolve("bike", Some("direct"), Some(&json!({"nightlife": 2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "direct+nightlife=2@09:00",
            with_tod(
                resolve("bike", Some("direct"), Some(&json!({"nightlife": 2})), Modifiers::default())
                    .unwrap()
                    .params,
                9,
                0,
            ),
        ),
        (
            "direct+nightlife=2@23:30",
            with_tod(
                resolve("bike", Some("direct"), Some(&json!({"nightlife": 2})), Modifiers::default())
                    .unwrap()
                    .params,
                23,
                30,
            ),
        ),
        (
            "direct+multi(4,2,2)",
            resolve(
                "bike",
                Some("direct"),
                Some(&json!({"nightlife": 4, "food": 2, "indie": 2})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        (
            "direct+multi(4,2,2)@00:15",
            with_tod(
                resolve(
                    "bike",
                    Some("direct"),
                    Some(&json!({"nightlife": 4, "food": 2, "indie": 2})),
                    Modifiers::default(),
                )
                .unwrap()
                .params,
                0,
                15,
            ),
        ),
        (
            "explore+all5",
            resolve(
                "bike",
                Some("explore"),
                Some(&json!({"vibrant": 5, "culture": 5, "waterfront": 5, "nightlife": 5})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        ("explore@19:30", with_tod(Params::builtin("explore", None).unwrap(), 19, 30)),
        (
            "direct+quiet_avoid",
            resolve(
                "bike",
                Some("direct"),
                Some(&json!({"vibrant": 0.2, "nightlife": 0.2, "food": 0.5})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        (
            "direct+quiet_avoid@23:00",
            with_tod(
                resolve(
                    "bike",
                    Some("direct"),
                    Some(&json!({"vibrant": 0.2, "nightlife": 0.2, "food": 0.5})),
                    Modifiers::default(),
                )
                .unwrap()
                .params,
                23,
                0,
            ),
        ),
        (
            "direct+custom_boost",
            custom_char(Params::builtin("direct", None).unwrap(), &[("street_art", 3.5), ("bike_bus", 2.0)]),
        ),
        (
            "direct+custom_avoid",
            custom_char(Params::builtin("direct", None).unwrap(), &[("street_art", 0.25)]),
        ),
        (
            "explore+mixed_custom",
            custom_char(
                resolve("bike", Some("explore"), Some(&json!({"nightlife": 0.25})), Modifiers::default())
                    .unwrap()
                    .params,
                &[("street_art", 4.0)],
            ),
        ),
    ];

    let walk_models: Vec<(&str, Params)> = vec![
        ("walk-chill", Params::builtin("walk-chill", None).unwrap()),
        ("walk-direct", Params::builtin("walk-direct", None).unwrap()),
        ("walk-explore", Params::builtin("walk-explore", None).unwrap()),
        ("walk-blank", Params::builtin("walk-blank", None).unwrap()),
        (
            "walk-direct+nightlife=2",
            resolve("walk", Some("direct"), Some(&json!({"nightlife": 2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "walk-direct+nightlife=2@08:30",
            with_tod(
                resolve("walk", Some("direct"), Some(&json!({"nightlife": 2})), Modifiers::default())
                    .unwrap()
                    .params,
                8,
                30,
            ),
        ),
        (
            "walk-direct+multi(4,2,2)",
            resolve(
                "walk",
                Some("direct"),
                Some(&json!({"nightlife": 4, "food": 2, "indie": 2})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        (
            "walk-explore+all5",
            resolve(
                "walk",
                Some("explore"),
                Some(&json!({"vibrant": 5, "culture": 5, "waterfront": 5})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        ("walk-explore@23:45", with_tod(Params::builtin("walk-explore", None).unwrap(), 23, 45)),
        (
            "walk-chill+quiet_avoid",
            resolve("walk", Some("chill"), Some(&json!({"vibrant": 0.2, "nightlife": 0.2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "walk-direct+custom",
            custom_char(Params::builtin("walk-direct", None).unwrap(), &[("street_art", 4.5), ("bike_bus", 0.3)]),
        ),
    ];

    // Check tight certified bounds for key pairs.
    let direct_bike = &bike_models[1].1;
    let direct_night2 = &bike_models[5].1;
    let direct_night2_morn = &bike_models[6].1;
    let direct_night2_late = &bike_models[7].1;
    let direct_multi = &bike_models[8].1;
    let direct_quiet = &bike_models[12].1;
    let l_night2 = cost::lowering(direct_bike, direct_night2, false).expect("direct -> nightlife=2");
    assert!((l_night2 - 2.0).abs() < 0.05, "expected tight lambda ~2.0 (<= 3.0 shared), got {l_night2}");
    // Differing tod_weights MUST NOT take the 1.0 identical shortcut!
    let l_morn_to_late = cost::lowering(direct_night2_morn, direct_night2_late, false).expect("morning -> late");
    assert!(
        l_morn_to_late >= 1.99,
        "differing char_tod_weights must use general char_max/char_min bound (~2.0), got {l_morn_to_late}"
    );
    let l_multi = cost::lowering(direct_bike, direct_multi, false).expect("direct -> multi(4,2,2)");
    assert!(
        (l_multi - direct_multi.char_max()).abs() < 1e-4 && l_multi <= 5.0,
        "capped convex multi-channel must equal char_max() <= 5.0, got {l_multi} vs {}",
        direct_multi.char_max()
    );
    let l_quiet = cost::lowering(direct_bike, direct_quiet, false).expect("direct -> quiet avoid");
    assert_eq!(l_quiet, 1.0, "pure character avoidance must keep lambda == 1.0");

    for (g_label, g) in [("with_char", &g_char), ("with_char_tod", &g_char_tod), ("areas_fallback", &g_fallback)] {
        for family in [&bike_models, &walk_models] {
            let metrics: Vec<Metric<'_>> = family.iter().map(|(_, p)| Metric::lazy(g, p.clone())).collect();
            for ((name, _), m) in family.iter().zip(&metrics) {
                for de in 0..(g.n_edges() as u32 * 2) {
                    let actual = m.weight(de);
                    if actual.is_finite() {
                        let e = (de >> 1) as usize;
                        assert!(
                            m.min_per_m * g.edge_len(e) <= actual + actual * 1e-5,
                            "{g_label} {name} de={de}: min_per_m*len={} > actual={actual}",
                            m.min_per_m * g.edge_len(e)
                        );
                    }
                }
            }
            for ((s_name, sp), ms) in family.iter().zip(&metrics) {
                for ((t_name, tp), mt) in family.iter().zip(&metrics) {
                    for opened in [false, true] {
                        let Some(lambda) = cost::lowering(sp, tp, opened) else {
                            continue;
                        };
                        assert!(lambda.is_finite() && lambda >= 1.0, "{s_name} -> {t_name}: invalid {lambda}");
                        for de in 0..(g.n_edges() as u32 * 2) {
                            let ws = ms.weight(de);
                            let wt = mt.weight(de);
                            if wt.is_finite() {
                                assert!(
                                    wt * lambda >= ws * (1.0 - 1e-5),
                                    "{g_label} {s_name} -> {t_name} (opened={opened}) de={de}: wt*λ={} < ws={ws} (wt={wt}, λ={lambda})",
                                    wt * lambda
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Conditional `char_hash` stamping: mutating `.char` invalidates `.w` and `.tt`
/// sidecars ONLY for profiles that depend on street character (`explore`,
/// `walk-explore`, `walk-chill`, custom character profiles) while non-character
/// profiles (`safer`, `direct`, `walk-direct`, `car`) continue loading cleanly.
#[test]
fn char_hash_conditional_stamping_invalidates_only_character_profiles() {
    use serde_json::json;
    use sidewinder_core::hierarchy::turn_table;
    use sidewinder_core::preferences::{Modifiers, resolve};
    use std::sync::{Arc, OnceLock};

    let mut net = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [10_000, 10_000]]);
    for &(a, b) in &[(0, 1), (1, 2), (0, 3), (3, 2)] {
        let e = net.edge(a, b);
        e.way.road_class = sidewinder_core::kinds::RoadClass::Residential as u8;
    }
    let mut g = net.build();
    support::attach_character(&mut g, &["vibrant", "nightlife"], &[(0, &[12, 8])]);

    let dir = std::env::temp_dir().join(format!("sidewinder-char-stamp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hier = dir.join("g.swmap.hier");
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();
    let loaded = hierarchy::load(&hier, &g).unwrap();
    let loaded_id = loaded.id().to_string();
    let hier_arc = Arc::new(loaded.hierarchy);
    let down_arc = loaded.down.map(Arc::new);
    let down = down_arc.as_deref().unwrap();
    let order_lock = Arc::new(OnceLock::new());

    let non_char_profiles: Vec<(&str, Params)> = vec![
        ("safer", Params::builtin("safer", None).unwrap()),
        ("direct", Params::builtin("direct", None).unwrap()),
        ("walk-direct", Params::builtin("walk-direct", None).unwrap()),
    ];
    let char_profiles: Vec<(&str, Params)> = vec![
        ("explore", Params::builtin("explore", None).unwrap()),
        ("walk-explore", Params::builtin("walk-explore", None).unwrap()),
        ("walk-chill", Params::builtin("walk-chill", None).unwrap()),
        (
            "custom-nightlife",
            resolve("bike", Some("direct"), Some(&json!({"nightlife": 3})), Modifiers::default())
                .unwrap()
                .params,
        ),
    ];

    let mut tt_paths: Vec<(&str, bool, std::path::PathBuf)> = Vec::new();
    for (expects_invalidation, list) in [(false, &non_char_profiles), (true, &char_profiles)] {
        for (label, p) in list {
            assert_eq!(p.depends_on_character(), expects_invalidation, "{label}");
            let wp = weights::Profile::of(&g, label, p);
            let wc = weights::customize(&g, &hier_arc, down, &wp);
            weights::write(&weights::path_for(&hier, &wp), &g, &loaded_id, &wp, &wc, &json!({})).unwrap();
            if let Some(tp) = turn_table::Profile::of(&g, label, p) {
                let tt_path = turn_table::path_for(&hier, &tp);
                let tc = turn_table::customize(&g, &hier_arc, down, &tp);
                turn_table::write(&tt_path, &g, &loaded_id, &tp, &tc, &json!({})).unwrap();
                tt_paths.push((label, expects_invalidation, tt_path));
            }
        }
    }

    // Before `.char` refresh: every profile's `.w` and `.tt` loads cleanly.
    let pool_v1 = Pool::load(&hier, &g).unwrap();
    assert_eq!(pool_v1.profiles.len(), non_char_profiles.len() + char_profiles.len());
    assert!(pool_v1.refused.is_empty(), "{:?}", pool_v1.refused);
    for (label, _, tt_path) in &tt_paths {
        assert!(
            turn_table::load(tt_path, &g, &loaded_id, hier_arc.clone(), down_arc.clone(), order_lock.clone()).is_ok(),
            "v1 tt {label} must load"
        );
    }

    // Mutate `.char` sidecar to v2 (different `char_id`).
    support::attach_character(&mut g, &["vibrant", "nightlife"], &[(0, &[15, 14]), (1, &[9, 0])]);

    // After `.char` refresh: ONLY character-dependent profiles are refused!
    let pool_v2 = Pool::load(&hier, &g).unwrap();
    let loaded_names: Vec<&str> = pool_v2.profiles.iter().map(|p| p.name.as_str()).collect();
    for (label, _) in &non_char_profiles {
        assert!(
            loaded_names.contains(label),
            "non-character profile {label} must STILL load after .char refresh; loaded={loaded_names:?}"
        );
    }
    for (label, _) in &char_profiles {
        assert!(
            !loaded_names.contains(label),
            "character profile {label} must be refused after .char refresh; loaded={loaded_names:?}"
        );
    }
    let char_tt_count = tt_paths.iter().filter(|(_, invalid, _)| *invalid).count();
    assert_eq!(pool_v2.refused.len(), char_profiles.len() + char_tt_count);

    for (label, expects_invalidation, tt_path) in &tt_paths {
        let res = turn_table::load(tt_path, &g, &loaded_id, hier_arc.clone(), down_arc.clone(), order_lock.clone());
        if *expects_invalidation {
            assert!(res.is_err(), "v2 tt {label} must be refused after .char refresh");
        } else {
            assert!(res.is_ok(), "v2 tt {label} must STILL load after .char refresh: {:?}", res.err());
        }
    }

    // Removing `.char` also invalidates `.char`-built character files while keeping non-character valid.
    g.character = None;
    let pool_no_char = Pool::load(&hier, &g).unwrap();
    let no_char_names: Vec<&str> = pool_no_char.profiles.iter().map(|p| p.name.as_str()).collect();
    for (label, _) in &non_char_profiles {
        assert!(no_char_names.contains(label), "non-character {label} must load without .char");
    }
    for (label, _) in &char_profiles {
        assert!(!no_char_names.contains(label), ".char-built {label} must be refused once .char is removed");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Pre-3.5.0 v11 `.w` files built without a `.char` sidecar (no `"char_hash"`
/// key in `meta.stamp`) must continue loading on graphs without `.char` —
/// including `walk-chill` (`own`) and legacy `3.4.0` `explore`/`walk-explore`
/// (serving 3.5.0 `explore`/`walk-explore` via certified lowering rather than
/// falling back to straight-line A*) — and must be refused as soon as a `.char`
/// sidecar is attached.
#[test]
fn pre_350_weights_without_char_load_until_char_attached() {
    use serde_json::json;
    use std::sync::Arc;

    let mut net = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [10_000, 10_000]]);
    for &(a, b) in &[(0, 1), (1, 2), (0, 3), (3, 2)] {
        let e = net.edge(a, b);
        e.way.road_class = sidewinder_core::kinds::RoadClass::Residential as u8;
    }
    let mut g = net.build();
    assert!(g.character.is_none());

    let dir = std::env::temp_dir().join(format!("sidewinder-pre350-stamp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hier = dir.join("g.swmap.hier");
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();
    let loaded = hierarchy::load(&hier, &g).unwrap();
    let loaded_id = loaded.id().to_string();
    let hier_arc = Arc::new(loaded.hierarchy);
    let down = loaded.down.as_ref().unwrap();

    // Without `.char`, `stamp_for_profile` must equal `stamp_of` (no `char_hash` key).
    assert_eq!(weights::stamp_for_profile(&g, &loaded_id, true), weights::stamp_of(&g, &loaded_id));
    assert!(weights::stamp_for_profile(&g, &loaded_id, true).get("char_hash").is_none());

    // Build pre-3.5.0-shape `walk-chill`, `explore` (3.4.0 vibrant=1.4), and `walk-explore` (3.4.0 vibrant=1.4).
    let legacy_explore = Params {
        vibrant_factor: 1.4,
        char_factors: [1.0; sidewinder_core::graph::CHAR_CHANNELS],
        ..Params::builtin("explore", None).unwrap()
    };
    let legacy_walk_explore = Params {
        vibrant_factor: 1.4,
        char_factors: [1.0; sidewinder_core::graph::CHAR_CHANNELS],
        ..Params::builtin("walk-explore", None).unwrap()
    };
    let profiles = [
        ("safer", Params::builtin("safer", None).unwrap()),
        ("walk-chill", Params::builtin("walk-chill", None).unwrap()),
        ("explore", legacy_explore),
        ("walk-explore", legacy_walk_explore),
    ];
    for (label, p) in &profiles {
        let wp = weights::Profile::of(&g, label, p);
        let wc = weights::customize(&g, &hier_arc, down, &wp);
        weights::write(&weights::path_for(&hier, &wp), &g, &loaded_id, &wp, &wc, &json!({})).unwrap();
    }

    // All 4 load cleanly with 0 refused on a graph without `.char`, and 3.5.0
    // `explore` / `walk-explore` receive a certified hierarchy estimate (not straight-line).
    let pool = Pool::load(&hier, &g).unwrap();
    assert_eq!(pool.profiles.len(), 4);
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    for name in ["walk-chill", "explore", "walk-explore"] {
        let p = Params::builtin(name, None).unwrap();
        let picked = pool.which(&g, &p);
        assert!(picked.is_some(), "3.5.0 {name} must pick a hierarchy estimate from pre-3.5.0 pool");
        if name == "walk-chill" {
            let (which_name, lambda, extra) = picked.unwrap();
            assert_eq!(which_name, "walk-chill");
            assert_eq!(lambda, 1.0);
            assert_eq!(extra, 0.0);
        }
    }

    // The moment a `.char` sidecar is attached, all 3 character-dependent pre-3.5.0
    // files are refused while `safer` still loads.
    support::attach_character(&mut g, &["vibrant"], &[(0, &[12])]);
    let pool_with_char = Pool::load(&hier, &g).unwrap();
    let names: Vec<&str> = pool_with_char.profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["safer"]);
    assert_eq!(pool_with_char.refused.len(), 3);
    std::fs::remove_dir_all(dir).unwrap();
}
