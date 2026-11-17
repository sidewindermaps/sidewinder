use crate::support::Network;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{BUSY, INFRA_PROTECTED, N_SIGNALS, N_STOP, N_STOP_ALL, QUIET};

fn params() -> Params {
    Params::builtin("safer", Some(r#"{"through_busy":40,"through_busy_light":12}"#)).unwrap()
}

fn cross(level: u8) -> Network {
    let mut n = Network::new(&[[-10000, 0], [0, 0], [10000, 0], [0, -10000], [0, 10000], [0, 2000]]);
    for (a, b) in [(0, 1), (1, 2), (3, 1), (1, 4)] {
        n.edge(a, b).way.level = if a == 0 || b == 2 { BUSY } else { level };
    }
    n
}

fn agree(g: &Graph, p: Params) {
    for m in [Metric::lazy(g, p.clone()), Metric::cached(g, p)] {
        for incoming in 0..g.n_edges() as u32 * 2 {
            let mut costs = Vec::new();
            m.turns_from(incoming, &mut costs);
            for (&a, &cost) in g.out_arcs(g.head(incoming)).iter().zip(&costs) {
                assert_eq!(cost, m.turn(incoming, a), "{incoming} -> {a}");
            }
        }
    }
}

fn added(g: &Graph, p: &Params, incoming: u32, outgoing: u32) -> f32 {
    let mut zero = p.clone();
    zero.through_busy = 0.0;
    zero.through_busy_light = 0.0;
    Metric::lazy(g, p.clone()).turn(incoming, outgoing) - Metric::lazy(g, zero).turn(incoming, outgoing)
}

#[test]
fn through_busy_requires_two_busy_arms_and_straight_busy_riding() {
    let p = params();
    for level in [QUIET, BUSY] {
        let g = cross(level).build();
        assert_eq!(added(&g, &p, 0, 2), if level == BUSY { 40.0 } else { 0.0 });
        assert_eq!(added(&g, &p, 0, 6), 0.0, "turning is not riding through");
        agree(&g, p.clone());
    }
    let mut n = cross(BUSY);
    n.streets.pop();
    let g = n.build();
    assert_eq!(added(&g, &p, 0, 2), 0.0, "one busy arm is a T");
    agree(&g, p.clone());
    let mut n = cross(BUSY);
    for s in &mut n.streets[..2] {
        s.way.level = QUIET;
    }
    let g = n.build();
    assert_eq!(added(&g, &p, 0, 2), 0.0);
    assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.cross_busy);
    agree(&g, p);
}

#[test]
fn light_stop_and_protection_use_existing_rules() {
    let p = params();
    for (flag, expected) in [(N_SIGNALS, 12.0), (N_STOP | N_STOP_ALL, 20.0)] {
        let mut n = cross(BUSY);
        n.flags[1] = flag;
        let g = n.build();
        let p = Params {
            cross_stop_all_factor: 0.5,
            ..p.clone()
        };
        assert_eq!(added(&g, &p, 0, 2), expected);
        agree(&g, p);
    }
    let mut n = cross(BUSY);
    n.flags[5] = N_SIGNALS; // 22 m away, inside Calm's signal radius.
    let g = n.build();
    assert_eq!(added(&g, &p, 0, 2), 12.0);
    agree(&g, p.clone());
    for protected in [0, 1] {
        let mut n = cross(BUSY);
        n.streets[protected].way.infra = INFRA_PROTECTED;
        let g = n.build();
        assert_eq!(added(&g, &p, 0, 2), 0.0);
        agree(&g, p.clone());
    }
}

#[test]
fn ring_passes_two_arms_but_entry_exit_and_quiet_arms_add_nothing() {
    let mut n = Network::new(&[
        [0, 0],
        [10000, 0],
        [10000, 10000],
        [0, 10000],
        [-10000, 0],
        [20000, 0],
        [20000, 10000],
        [-10000, 10000],
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        let w = &mut n.edge(a, b).way;
        w.level = BUSY;
        w.flags = graph::W_ROUNDABOUT | graph::W_BIKE | graph::W_BIKE_FWD;
    }
    for (a, b) in [(4, 0), (1, 5), (2, 6), (3, 7)] {
        n.edge(a, b).way.level = BUSY;
    }
    let g = n.build();
    let p = params();
    assert_eq!(added(&g, &p, 0, 2) + added(&g, &p, 2, 4), 80.0);
    assert_eq!(added(&g, &p, 8, 0), 0.0, "entry");
    assert_eq!(added(&g, &p, 4, 14), 0.0, "exit");
    agree(&g, p.clone());
    let mut ways = g.ways.to_vec();
    ways[5].level = QUIET;
    let g = Graph {
        ways: Box::leak(ways.into_boxed_slice()),
        ..g
    };
    assert_eq!(added(&g, &p, 0, 2), 0.0);
    agree(&g, p);
}

#[test]
fn other_models_walks_disabled_costs_and_large_junctions() {
    let mut n = cross(BUSY);
    for _ in 0..16 {
        n.edge(1, 5);
    }
    let g = n.build();
    assert_eq!(added(&g, &params(), 0, 2), 40.0);
    agree(&g, params());
    for model in ["direct", "explore", "scofflaw", "gh-calm", "walk-direct", "walk-chill", "walk-explore"] {
        let p = Params::builtin(model, None).unwrap();
        assert_eq!((p.through_busy, p.through_busy_light), (0.0, 0.0));
        assert_eq!(added(&g, &p, 0, 2), 0.0);
        if p.foot {
            let p = Params {
                through_busy: 40.0,
                through_busy_light: 12.0,
                ..p.clone()
            };
            assert_eq!(added(&g, &p, 0, 2), 0.0);
            agree(&g, p);
        }
        agree(&g, p);
    }
    agree(&g, Params { turns: false, ..params() });
}

#[test]
fn old_landmarks_bound_new_junctions_and_turn_prices() {
    use crate::support::{at, close, reference};
    use sidewinder_core::{landmark_tiles, landmarks, search::Search};
    use std::sync::Arc;
    let g = cross(BUSY).build();
    let old = Params::builtin(
        "safer",
        Some(r#"{"through_busy":0,"through_busy_light":0,"right":16,"left":16,"moderate_factor":0.85}"#),
    )
    .unwrap();
    let old_metric = Metric::cached(&g, old.clone());
    let members = (0..g.n_nodes() as u32).collect::<Vec<_>>();
    let table = landmark_tiles::Table::with_landmarks(&g, &old_metric, 10000.0, vec![0, 2, 3, 4], &members);
    let catalogs = vec![Arc::new(landmark_tiles::Catalog::single(old, table))];
    let path = std::env::temp_dir().join(format!("sidewinder-busy-junctions-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &old_metric, 4).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    let p = Params {
        right: 30.0,
        left: 30.0,
        moderate_factor: 0.65,
        ..params()
    };
    let m = Metric::lazy(&g, p).with_tiles(&catalogs).with_landmarks(&sets);
    assert!(m.tiles.is_some() && m.alt.is_some());
    for from in 0..g.n_edges() as u32 {
        for to in 0..g.n_edges() as u32 {
            let (src, dst) = (at(&g, from, 0.3), at(&g, to, 0.7));
            let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            close(found.weight as f64, reference(&g, &m, &src, &dst).unwrap(), "old bounds, dearer junctions");
        }
    }
}

#[test]
fn contexts_bans_and_bearing_boundaries_still_agree() {
    let p = params();
    let mut g = cross(BUSY).build();
    g.street_context = &[[0, 0, 0], [1, 0, 0]];
    assert_eq!(added(&g, &p, 0, 2), 40.0);
    agree(&g, p.clone());
    let mut flags = g.node_flags.to_vec();
    flags[1] = sidewinder_core::kinds::N_TURN_BAN;
    g.node_flags = Box::leak(flags.into_boxed_slice());
    g.turn_bans = &[[0, 2]];
    assert!(Metric::lazy(&g, p.clone()).turn(0, 2).is_infinite());
    agree(&g, p.clone());
    let mut g = cross(BUSY).build();
    for (bearing, expected) in [(11999, 40.0), (12000, 0.0)] {
        let mut bearings = g.de_bearing.to_vec();
        bearings[2][0] = bearing;
        g.de_bearing = Box::leak(bearings.into_boxed_slice());
        assert_eq!(added(&g, &p, 0, 2), expected);
        agree(&g, p.clone());
    }
}
