//! Busy severity changes price, never the map's three traffic labels.
use crate::support::{Network, close};
use sidewinder_core::{
    cost::{Metric, Params},
    kinds::{BUSY, INFRA_BY_DIRECTION, INFRA_PAINT, INFRA_PROTECTED, MODERATE, QUIET, RoadClass, traffic_points},
    landmark_tiles, landmarks,
};
use std::sync::Arc;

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
    let path = std::env::temp_dir().join(format!("sidewinder-busy-grade-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 2).unwrap();
    builder.add(&g, &Metric::cached(&g, off.clone()), 2).unwrap();
    builder.add(&g, &Metric::cached(&g, on.clone()), 2).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(landmarks::fit(&sets[..1], &on), "weaker");
    assert_eq!(landmarks::fit(&sets, &on), "own");
    assert_eq!(landmarks::fit(&sets[1..], &off), "none");
    let catalogs: Vec<_> = [off.clone(), on.clone()]
        .into_iter()
        .map(|p| {
            let table = landmark_tiles::Table::with_landmarks(&g, &Metric::lazy(&g, p.clone()), 100.0, vec![0, 2], &[0, 1, 2]);
            Arc::new(landmark_tiles::Catalog::single(p, table))
        })
        .collect();
    assert!(landmark_tiles::pick(&catalogs[..1], &on).is_some());
    assert_eq!(landmark_tiles::pick(&catalogs, &on).unwrap().0.params.busy_grade, 0.8);
    assert!(landmark_tiles::pick(&catalogs[1..], &off).is_none());
    let stronger = Params { busy_grade: 0.6, ..on };
    assert!(landmarks::pick(&sets[1..], &stronger).is_some());
    assert!(landmark_tiles::pick(&catalogs[1..], &stronger).is_some());
    let metric = Metric::lazy(&g, stronger);
    let cost = metric.weight(0) + metric.weight(2);
    for set in &sets {
        let bound = set.bound(0, 2, &set.active(0, 2));
        assert!(bound > 0.0 && bound <= cost);
    }
    for catalog in &catalogs {
        let table = &catalog.tables()[0];
        let bound = table.bound(0, 2, &table.active(0, 2));
        assert!(bound > 0.0 && bound <= cost);
    }
}

/// Explore rides busy traffic at 0.8 since 1.5.0 (#217), where it was 1. A
/// set worked out at 1 still bounds it, looser, so a map keeps Explore's
/// landmarks until they're made again, and routes stay exact; a set at 0.8
/// never bounds a model at 1, which rides busy streets cheaper.
#[test]
fn explore_keeps_its_older_landmarks_when_busy_riding_gets_dearer() {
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
    // 1.4's Explore: busy riding at 1 and free turns (turns never enter a set).
    let before = Params {
        busy_factor: 1.0,
        right: 0.0,
        left: 0.0,
        ..explore.clone()
    };
    let set = |p: &Params, name: &str| {
        let path = std::env::temp_dir().join(format!("sidewinder-explore-busy-{name}-{}.alt", std::process::id()));
        let mut builder = landmarks::Builder::new(&path, 1).unwrap();
        builder.add(&g, &Metric::cached(&g, p.clone()), 2).unwrap();
        builder.finish().unwrap();
        let sets = landmarks::load(&path, &g).unwrap();
        std::fs::remove_file(path).unwrap();
        sets
    };
    let (old, new) = (set(&before, "old"), set(&explore, "new"));
    assert_eq!(landmarks::fit(&old, &before), "own");
    assert_eq!(landmarks::fit(&old, &explore), "weaker", "an older Explore's set is a looser bound");
    assert_eq!(landmarks::fit(&new, &explore), "own");
    assert_eq!(landmarks::fit(&new, &before), "none", "a set at 0.8 could overestimate busy riding at 1");
    let cheaper = Params {
        busy_factor: 1.2,
        ..explore.clone()
    };
    assert!(landmarks::pick(&old, &cheaper).is_none());
    let plain = Metric::cached(&g, explore.clone());
    let accelerated = Metric::cached(&g, explore).with_landmarks(&old);
    assert!(accelerated.alt.is_some());
    for a in 0..g.n_edges() as u32 {
        for b in 0..g.n_edges() as u32 {
            let (src, dst) = (at(&g, a, 0.3), at(&g, b, 0.7));
            let expected = reference(&g, &plain, &src, &dst).unwrap();
            let got = Search::new(&g).route(&g, &accelerated, &src, &dst).unwrap();
            close(got.weight as f64, expected, "1.4's Explore landmarks, 1.5's Explore");
        }
    }
}
