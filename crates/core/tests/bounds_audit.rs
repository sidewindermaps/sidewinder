//! Focused admissibility checks: stamped tables refuse changed map areas,
//! and the numerical counterexamples run on every check.
use sidewinder_core::test_support as support;

use sidewinder_core::{
    cost::{self, Metric, Params},
    graph, landmarks,
    search::{LOWER_BOUND_SCALE, Search, Tree},
};
use support::{Network, at};

fn tables(g: &graph::Graph, p: Params, label: &str) -> Vec<std::sync::Arc<landmarks::Landmarks>> {
    let path = std::env::temp_dir().join(format!("sidewinder-bounds-{}-{label}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(g, &Metric::cached(g, p), 4).unwrap();
    builder.finish().unwrap();
    let result = landmarks::load(&path, g).unwrap();
    std::fs::remove_file(path).unwrap();
    result
}

/// Explore's area bonuses lower stretch costs, so a table built before the
/// map's areas changed could overestimate. `sidewinder landmarks` writes stamped
/// files (L03, since 2ee1f5e), whose stamp hashes the area flags: such a
/// table is refused rather than trusted (#40). Unstamped L02 files can't
/// tell, which is why nothing writes them any more.
#[test]
fn areas_changed_after_landmarks_refuse_the_table() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    n.edge(0, 1);
    n.edge(1, 2);
    let mut g = n.build();
    let p = Params::builtin("explore", None).unwrap();
    let path = std::env::temp_dir().join(format!("sidewinder-bounds-{}-areas.alt", std::process::id()));
    let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&g)).unwrap();
    builder.add(&g, &Metric::cached(&g, p), 4).unwrap();
    builder.finish().unwrap();
    assert!(landmarks::load_all(&path, &g).is_ok(), "the same map loads its table");
    g.edge_area = &[graph::AREA_PARK | graph::AREA_VIBRANT; 2];
    let refused = landmarks::load_all(&path, &g);
    std::fs::remove_file(path).unwrap();
    assert!(refused.is_err(), "a table built before the areas changed must be refused");
}

#[test]
fn landmark_rounding_must_cover_accumulation_error() {
    let count = 4096u32;
    let nodes: Vec<_> = (0..=count).map(|i| [i as i32 * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for i in 0..count {
        n.edge(i, i + 1);
    }
    let g = n.build();
    let p = Params::builtin("direct", None).unwrap();
    let m = Metric::cached(&g, p.clone());
    let sets = tables(&g, p, "rounding");
    let lm = &sets[0];
    let mut true_cost = 0.0f64;
    let mut worst = (0.0f64, 0, 0.0f32, 0.0f64);
    for v in (0..count).rev() {
        true_cost += f64::from(m.weight(v * 2));
        let h = lm.bound(v, count, &lm.active(v, count));
        if f64::from(h) - true_cost > worst.0 {
            worst = (f64::from(h) - true_cost, v, h, true_cost);
        }
    }
    assert!(worst.0 <= 0.0, "node {}: bound {} exceeds actual {} by {}", worst.1, worst.2, worst.3, worst.0);
}

#[test]
fn landmarks_built_after_areas_bound_the_discounted_cost() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    for v in 0..2 {
        n.edge(v, v + 1).area = graph::AREA_PARK | graph::AREA_VIBRANT;
    }
    let g = n.build();
    let p = Params::builtin("explore", None).unwrap();
    let sets = tables(&g, p.clone(), "areas-first");
    let m = Metric::lazy(&g, p).with_landmarks(&sets);
    let (lm, div) = m.alt.as_ref().unwrap();
    let h = lm.bound(0, 2, &lm.active(0, 2)) / div;
    assert!(h <= m.weight(0) + m.weight(2));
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
                                assert!(m.min_per_m * g.edge_len[0] <= actual + actual * 1e-6);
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
fn raised_distance_influence_keeps_older_landmarks_valid() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [30000, 0]]);
    for v in 0..3 {
        n.edge(v, v + 1);
    }
    let g = n.build();
    let base = Params::builtin("safer", None).unwrap();
    let sets = tables(&g, base.clone(), "retry");
    for influence in sidewinder_core::plan::DETOUR_STEPS {
        let mut m = Metric::lazy(
            &g,
            Params {
                distance_influence: influence,
                ..base.clone()
            },
        )
        .with_landmarks(&sets);
        assert!(m.alt.is_some());
        let (a, b) = (at(&g, 0, 0.2), at(&g, 2, 0.7));
        let found = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        m.min_per_m = 0.0;
        m.alt = None;
        let exact = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        assert_eq!(found.weight, exact.weight);
    }
}

#[test]
fn compatibility_only_relaxes_cost_increasing_parameters() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    for v in 0..2 {
        n.edge(v, v + 1).way.level = sidewinder_core::kinds::MODERATE;
    }
    let g = n.build();
    let older = Params {
        distance_influence: 120.0,
        moderate_factor: 1.0,
        ..Params::builtin("safer", None).unwrap()
    };
    let sets = tables(&g, older.clone(), "compatibility");
    for factor in [0.0, 0.4, 0.85, 1.0, 1.1] {
        for influence in [0.0, 100.0, 120.0, 200.0, 6400.0] {
            let p = Params {
                moderate_factor: factor,
                distance_influence: influence,
                ..older.clone()
            };
            let chosen = landmarks::pick(&sets, &p);
            assert_eq!(chosen.is_some(), factor <= 1.0 && influence >= 120.0);
            if let Some((lm, div)) = chosen {
                let m = Metric::lazy(&g, p);
                assert!(lm.bound(0, 2, &lm.active(0, 2)) / div <= m.weight(0) + m.weight(2));
            }
        }
    }
    let mut shortcut = older.clone();
    shortcut.alleycat = true;
    assert!(landmarks::pick(&sets, &shortcut).is_none());
    let mut changed_areas = older;
    changed_areas.park_factor = 2.0;
    assert!(landmarks::pick(&sets, &changed_areas).is_none());
}
