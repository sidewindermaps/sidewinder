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
