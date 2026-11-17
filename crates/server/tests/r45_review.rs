//! Per-map landmark selection during the #45 rollout.
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

use sidewinder_core::{
    cost::{Metric, Params},
    graph::Graph,
    landmark_tiles, landmarks,
};
use sidewinder_server::Map;
use std::sync::Arc;

fn graph() -> &'static Graph {
    let mut n = support::Network::new(&[[-900000000, 380000000], [-899990000, 380000000]]);
    n.edge(0, 1);
    Box::leak(Box::new(n.build()))
}

#[test]
fn an_old_map_keeps_its_compatible_weaker_calm_landmarks() {
    let g = graph();
    let current = Params::builtin("safer", None).unwrap();
    // The actual Missouri L02 file predates the distance/moderate tuning.
    let previous = Params {
        protected_as_cycleway: false,
        distance_influence: 120.0,
        moderate_factor: 1.0,
        ..current.clone()
    };
    let path = std::env::temp_dir().join(format!("sidewinder-r45-weaker-{}.alt", std::process::id()));
    let mut b = landmarks::Builder::new(&path, 1).unwrap();
    b.add(g, &Metric::lazy(g, previous), 1).unwrap();
    b.finish().unwrap();
    let sets = landmarks::load(&path, g).unwrap();
    std::fs::remove_file(path).unwrap();
    let old = Params {
        protected_as_cycleway: false,
        ..current.clone()
    };
    assert_eq!(landmarks::fit(&sets, &old), "weaker");
    let map = Map::new(g).with_landmarks(sets.clone());
    let chosen = map.model(&current);
    assert!(!chosen.protected_as_cycleway, "keep the old model when its bounds are weaker but valid");
    assert_eq!(landmarks::fit(&sets, &chosen), "weaker");
    for influence in sidewinder_core::plan::DETOUR_STEPS {
        let retry = Params {
            distance_influence: influence,
            detour_cap: 0.0,
            ..chosen.clone()
        };
        let m = Metric::lazy(g, retry).with_landmarks(&sets);
        assert!(!m.p.protected_as_cycleway);
        assert!(m.alt.is_some(), "retry {influence} keeps the old bound");
    }
}

#[test]
fn mixed_maps_select_their_own_calm_for_every_rider_setting() {
    let g = graph();
    let current = Params::builtin("safer", None).unwrap();
    let old = Params {
        protected_as_cycleway: false,
        ..current.clone()
    };
    let catalog = |p: Params| {
        let table = landmark_tiles::Table::with_landmarks(g, &Metric::lazy(g, p.clone()), 100.0, vec![0, 1], &[0, 1]);
        Arc::new(landmark_tiles::Catalog::single(p, table))
    };
    let old_map = Map::new(g).with_tiles(vec![catalog(old)]);
    let new_map = Map::new(g).with_tiles(vec![catalog(current)]);
    for hills in ["any", "avoid", "seek"] {
        for bits in 0..16 {
            let p = Params::for_request("bike", "calm", bits & 1 != 0, bits & 2 != 0, hills, bits & 4 != 0, bits & 8 != 0).unwrap();
            assert!(!old_map.model(&p).protected_as_cycleway);
            assert!(new_map.model(&p).protected_as_cycleway);
            let mut expected = p.clone();
            expected.protected_as_cycleway = false;
            assert_eq!(serde_json::to_value(old_map.model(&p)).unwrap(), serde_json::to_value(expected).unwrap());
        }
    }
}
