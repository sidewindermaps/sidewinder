//! Busy severity changes price, never the map's three traffic labels.
use crate::support::{Network, close};
use sidewinder_core::{
    cost::{self, Metric, Params},
    hierarchy::Pool,
    kinds::{BUSY, INFRA_BY_DIRECTION, INFRA_PAINT, INFRA_PROTECTED, MODERATE, QUIET, RoadClass, traffic_points},
};

#[test]
fn severity_uses_class_raw_lanes_and_posted_speed() {
    use RoadClass::*;
    let severity = |rc, lanes, speed| (traffic_points(rc, speed, lanes) - 2.0).max(0.0);
    for (rc, expected) in [
        (Residential, 0.0),
        (Tertiary, 0.0),
        (Secondary, 0.0),
        (Primary, 1.0),
        (Trunk, 2.0),
        (Motorway, 2.0),
    ] {
        assert_eq!(severity(rc, None, None), expected);
    }
    for (lanes, expected) in [(0, 0.0), (2, 0.0), (3, 0.0), (4, 1.0), (5, 1.0), (6, 2.0), (8, 2.0)] {
        assert_eq!(severity(Secondary, Some(lanes), None), expected);
    }
    for (mph, expected) in [(25.0, 0.5), (30.0, 1.0), (35.0, 2.0), (45.0, 3.0)] {
        assert_eq!(severity(Primary, None, Some(mph * 1.609344)), expected);
    }
    for speed in [None, Some(f32::NAN), Some(0.0), Some(150.0)] {
        assert_eq!(severity(Primary, None, speed), 1.0);
    }
    assert_eq!(severity(Tertiary, Some(2), None), 0.0, "a newly busy one-way keeps the base busy factor");
    assert_eq!(severity(Motorway, Some(6), Some(80.0)), 6.0);
}

#[test]
fn grade_prices_each_severity_and_direction_but_not_protection_or_other_levels() {
    let p = Params::builtin("safer", Some(r#"{"busy_grade":0.8}"#)).unwrap();
    let off = Params { busy_grade: 1.0, ..p.clone() };
    for (rc, lanes, speed, severity) in [
        (RoadClass::Tertiary, 2, f32::NAN, 0.0),
        (RoadClass::Primary, 2, 40.0, 0.5),
        (RoadClass::Primary, 2, 50.0, 1.0),
        (RoadClass::Primary, 4, 40.0, 1.5),
        (RoadClass::Primary, 4, 50.0, 2.0),
        (RoadClass::Primary, 6, 40.0, 2.5),
        (RoadClass::Primary, 6, 50.0, 3.0),
        (RoadClass::Trunk, 6, 40.0, 3.5),
        (RoadClass::Primary, 6, 60.0, 4.0),
        (RoadClass::Primary, 6, 80.0, 5.0),
        (RoadClass::Trunk, 6, 80.0, 6.0),
    ] {
        for level in [QUIET, MODERATE, BUSY] {
            for protected in [false, true] {
                let mut n = Network::new(&[[0, 0], [10000, 0]]);
                let w = &mut n.edge(0, 1).way;
                w.road_class = rc as u8;
                w.lanes = lanes;
                w.maxspeed_fwd = speed;
                w.maxspeed_bwd = 30.0;
                w.level = level;
                w.infra = INFRA_BY_DIRECTION | if protected { INFRA_PROTECTED } else { INFRA_PAINT };
                let g = n.build();
                let old = Metric::lazy(&g, off.clone());
                for new in [Metric::lazy(&g, p.clone()), Metric::cached(&g, p.clone())] {
                    for de in [0, 1] {
                        let grade = if level != BUSY || (de == 0 && protected) {
                            1.0
                        } else {
                            let severity = if de == 0 {
                                severity
                            } else {
                                (traffic_points(rc, Some(30.0), Some(lanes)) - 2.0).max(0.0)
                            };
                            0.8_f32.powf(severity)
                        };
                        let distance_cost = g.edge_len[0] * p.distance_influence / 1000.0;
                        close(
                            new.weight(de) as f64,
                            ((old.weight(de) - distance_cost) / grade + distance_cost) as f64,
                            "graded factor",
                        );
                        assert!(new.weight(de) >= old.weight(de));
                        assert_eq!(new.seconds(de), old.seconds(de));
                        assert_eq!(g.way_of(de).level, level);
                    }
                }
            }
        }
    }
}

#[test]
fn grading_defaults_off_for_every_other_model_and_rejects_cost_reductions() {
    assert_eq!(serde_json::from_str::<Params>("{}").unwrap().busy_grade, 1.0);
    for name in [
        "scofflaw",
        "direct",
        "explore",
        "gh-calm",
        "gh-direct",
        "gh-direct-walk",
        "gh-explore-walk",
        "gh-foot",
        "gh-local-walk",
        "gh-plain",
        "gh-wander",
        "walk-direct",
        "walk-explore",
        "walk-chill",
    ] {
        assert_eq!(Params::builtin(name, None).unwrap().busy_grade, 1.0, "{name}");
    }
    for value in ["0", "-0.1", "1.1", "null"] {
        assert!(Params::builtin("safer", Some(&format!(r#"{{"busy_grade":{value}}}"#))).is_err());
    }
}

#[test]
fn older_ungraded_bounds_are_accepted_but_graded_bounds_cannot_price_cheaper_models() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    for (a, b) in [(0, 1), (1, 2)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Primary as u8;
        w.level = BUSY;
        w.maxspeed_fwd = 80.0;
    }
    let g = n.build();
    let off = Params::builtin("safer", Some(r#"{"busy_grade":1}"#)).unwrap();
    let on = Params {
        busy_grade: 0.8,
        ..off.clone()
    };
    let stronger = Params {
        busy_grade: 0.6,
        ..on.clone()
    };
    assert_eq!(cost::lowering(&off, &on, true), Some(1.0));
    assert_eq!(cost::lowering(&on, &off, true), None);
    assert_eq!(cost::lowering(&on, &stronger, true), Some(1.0));
    let dir = std::env::temp_dir().join(format!("sidewinder-busy-grade-{}", std::process::id()));
    let pool_off = Pool::load(&crate::potentials::write_pool_params(&g, &dir.join("off"), &[("off", &off)]), &g).unwrap();
    let pool_on = Pool::load(&crate::potentials::write_pool_params(&g, &dir.join("on"), &[("on", &on)]), &g).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(pool_off.potential_for(&g, &on).is_some());
    assert!(pool_on.potential_for(&g, &off).is_none());
    assert!(pool_on.potential_for(&g, &stronger).is_some());
}

/// Explore rides busy traffic at 0.8 since 1.5.0 (#217), where it was 1.
/// Weights worked out at 1 still bound it, looser, and routes stay exact;
/// weights at 0.8 divide to bound a model at 1.
#[test]
fn explore_keeps_its_older_weights_when_busy_riding_gets_dearer() {
    use crate::support::{at, reference};
    use sidewinder_core::search::Search;
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [0, 6000], [10000, 6000], [20000, 6000]]);
    for (a, b) in [(0, 1), (1, 2)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Primary as u8;
        w.level = BUSY;
        w.maxspeed_fwd = 60.0;
        w.maxspeed_bwd = 60.0;
    }
    for (a, b) in [(3, 4), (4, 5), (0, 3), (1, 4), (2, 5)] {
        n.edge(a, b);
    }
    let g = n.build();
    let explore = Params::builtin("explore", None).unwrap();
    assert_eq!(explore.busy_factor, 0.8);
    // 1.4's Explore: busy riding at 1 and free turns.
    let before = Params {
        busy_factor: 1.0,
        right: 0.0,
        left: 0.0,
        ..explore.clone()
    };
    assert_eq!(cost::lowering(&before, &explore, true), Some(1.0));
    assert!(cost::lowering(&explore, &before, false).is_some_and(|l| l > 1.0));
    assert_eq!(cost::lowering(&explore, &before, true), None);
    let dir = std::env::temp_dir().join(format!("sidewinder-explore-busy-{}", std::process::id()));
    let old = Pool::load(&crate::potentials::write_pool_params(&g, &dir, &[("old", &before)]), &g).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let plain = Metric::cached(&g, explore.clone());
    let accelerated = Metric::cached(&g, explore.clone()).with_potential(old.potential_for(&g, &explore));
    assert!(accelerated.potential.is_some());
    for a in 0..g.n_edges() as u32 {
        for b in 0..g.n_edges() as u32 {
            let (src, dst) = (at(&g, a, 0.3), at(&g, b, 0.7));
            let expected = reference(&g, &plain, &src, &dst).unwrap();
            let got = Search::new(&g).route(&g, &accelerated, &src, &dst).unwrap();
            close(got.weight as f64, expected, "1.4's Explore weights, 1.5's Explore");
        }
    }
}
