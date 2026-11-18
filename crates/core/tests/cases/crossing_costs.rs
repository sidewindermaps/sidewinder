use crate::support::Network;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::Graph;
use sidewinder_core::kinds::{BUSY, MODERATE, N_SIGNALS, RoadClass};

#[test]
fn landmarks_keep_old_weights_after_crossing_tuning() {
    use crate::support::{at, close, reference};
    use sidewinder_core::{landmarks, search::Search};
    let mut g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, None);
    let mut ways = g.ways.to_vec();
    ways[0].level = MODERATE;
    g.ways = Box::leak(ways.into_boxed_slice());
    let p = Params::builtin("safer", None).unwrap();
    let old = Params {
        moderate_factor: 1.0,
        bike_crossings: false,
        crossing_signal_radius: 0.0,
        right: 15.0,
        left: 15.0,
        enter_busy: 0.0,
        cross_busy: 40.0,
        distance_influence: 120.0,
        ..p.clone()
    };
    let path = std::env::temp_dir().join(format!("sidewinder-crossing-costs-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &Metric::cached(&g, old.clone()), 4).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(landmarks::pick(&sets, &p).is_some());
    assert_eq!(landmarks::fit(&sets, &p), "weaker", "an older model's set is a looser bound");
    assert_eq!(landmarks::fit(&sets, &old), "own");
    for change in [
        Params {
            moderate_factor: 1.1,
            ..p.clone()
        },
        Params { busy_factor: 0.5, ..p.clone() },
        Params {
            distance_influence: 100.0,
            ..p.clone()
        },
        Params { cross_busy: -1.0, ..p.clone() },
    ] {
        assert!(landmarks::pick(&sets, &change).is_none(), "a bound cannot survive a lower cost");
    }
    let plain = Metric::cached(&g, p.clone());
    let accelerated = Metric::cached(&g, p).with_landmarks(&sets);
    for a in 0..g.n_edges() as u32 {
        for b in 0..g.n_edges() as u32 {
            let (src, dst) = (at(&g, a, 0.3), at(&g, b, 0.7));
            let expected = reference(&g, &plain, &src, &dst).unwrap();
            let got = Search::new(&g).route(&g, &accelerated, &src, &dst).unwrap();
            close(got.weight as f64, expected, "old landmarks, new crossings");
        }
    }
}

fn point(x: f64, y: f64) -> [i32; 2] {
    [
        (-90.0e7 + x / (38_f64.to_radians().cos() * 111320.0) * 1e7).round() as i32,
        (38.0e7 + y / 110540.0 * 1e7).round() as i32,
    ]
}

fn junction(out: [f64; 2], arms: &[[f64; 2]], path: bool, light: Option<f64>) -> Graph {
    let mut nodes = vec![point(-100.0, 0.0), point(0.0, 0.0), point(out[0], out[1])];
    nodes.extend(arms.iter().map(|p| point(p[0], p[1])));
    nodes.push(point(0.0, light.unwrap_or(1000.0)));
    let mut n = Network::new(&nodes);
    for (a, b) in [(0, 1), (1, 2)] {
        let w = &mut n.edge(a, b).way;
        if path {
            w.road_class = RoadClass::Footway as u8;
        }
    }
    for v in 0..arms.len() {
        let w = &mut n.edge(1, v as u32 + 3).way;
        w.level = BUSY;
        w.road_class = RoadClass::Secondary as u8;
    }
    if light.is_some() {
        *n.flags.last_mut().unwrap() = N_SIGNALS;
    }
    n.build()
}

fn assert_turn(g: &Graph, p: Params, expected: f32) {
    for p in [
        p.clone(),
        Params {
            through_busy: 40.0,
            through_busy_light: 12.0,
            ..p
        },
    ] {
        for m in [Metric::lazy(g, p.clone()), Metric::cached(g, p)] {
            assert_eq!(m.turn(0, 2), expected);
            for incoming in 0..g.n_edges() as u32 * 2 {
                let mut costs = Vec::new();
                m.turns_from(incoming, &mut costs);
                for (&out, &cost) in g.out_arcs(g.head(incoming)).iter().zip(&costs) {
                    assert_eq!(cost, m.turn(incoming, out), "{incoming} -> {out}");
                }
            }
        }
    }
}

#[test]
fn a_large_junction_prices_its_turns_one_at_a_time_and_together_alike() {
    let arms: Vec<_> = (0..15)
        .map(|i| {
            let a = (i as f64 * 24.0).to_radians();
            [a.cos() * 100.0, a.sin() * 100.0]
        })
        .collect();
    let g = junction([100.0, 0.0], &arms, false, None);
    let p = Params::builtin("safer", None).unwrap();
    assert_turn(&g, p.clone(), p.cross_busy);
}

#[test]
fn oblique_street_and_one_sided_junction_have_crossing_costs() {
    let p = Params::builtin("safer", None).unwrap();
    // Gravois / Michigan: about 39 degrees, outside the old 45-degree window.
    let g = junction([100.0, 0.0], &[[80.0, 65.0], [-80.0, -65.0]], false, None);
    assert_turn(&g, p.clone(), p.cross_busy);
    assert_turn(
        &g,
        Params {
            bike_crossings: false,
            ..p.clone()
        },
        0.0,
    );
    // The ruler also counts a line crossing at the end of a street.
    let g = junction([100.0, 0.0], &[[0.0, 100.0]], false, None);
    assert_turn(&g, p.clone(), p.cross_busy);
}

#[test]
fn a_path_can_cross_while_turning_but_a_corner_does_not_cross() {
    let p = Params::builtin("safer", None).unwrap();
    let g = junction([60.0, 80.0], &[[0.0, 100.0], [0.0, -100.0]], true, None);
    assert_turn(&g, p.clone(), p.left + p.cross_busy);
    let g = junction([-60.0, 80.0], &[[0.0, 100.0], [0.0, -100.0]], true, None);
    assert_turn(&g, p.clone(), p.left + p.sharp_extra);
}

#[test]
fn nearby_signal_is_shared_by_crossings_and_left_turns_only_for_bikes() {
    let p = Params::builtin("safer", None).unwrap();
    for (metres, lit) in [(24.0, true), (26.0, false)] {
        let g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, Some(metres));
        assert_turn(&g, p.clone(), if lit { p.cross_busy_light } else { p.cross_busy });
        let m = Metric::lazy(&g, p.clone());
        assert_eq!(
            m.turn(0, 4),
            p.left + p.enter_busy + if lit { p.left_across_busy_light } else { p.left_across_busy }
        );
        for name in ["walk-chill", "walk-direct", "walk-explore"] {
            let walk = Params::builtin(name, None).unwrap();
            assert_turn(&g, walk.clone(), walk.cross_busy);
            assert_turn(
                &g,
                Params {
                    bike_crossings: true,
                    crossing_signal_radius: 25.0,
                    ..walk.clone()
                },
                walk.cross_busy,
            );
        }
    }
}

/// #137: Explore by bike pays Safer's price for an unlit turn across busy
/// traffic, and keeps its own cheap one at a light; Explore on foot pays
/// no turn-across price at all.
#[test]
fn explore_turns_across_busy_traffic_at_safers_unlit_price() {
    let (explore, safer) = (Params::builtin("explore", None).unwrap(), Params::builtin("safer", None).unwrap());
    assert_eq!((explore.left_across_busy, explore.left_across_busy_light), (safer.left_across_busy, 7.0));
    assert_eq!(
        (explore.cross_busy, explore.enter_busy),
        (40.0, 0.0),
        "the rest of Explore's crossing prices stay"
    );
    for (metres, lit) in [(24.0, true), (26.0, false)] {
        let g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, Some(metres));
        let m = Metric::lazy(&g, explore.clone());
        assert_eq!(m.turn(0, 4), explore.left + if lit { 7.0 } else { 45.0 });
    }
    let walk = Params::for_request("foot", "explore", false, false, "any", false, false).unwrap();
    assert_eq!((walk.left_across_busy, walk.left_across_busy_light), (0.0, 0.0));
}

#[test]
fn a_street_without_a_shared_node_is_not_a_routing_crossing() {
    let mut n = Network::new(&[point(-100.0, 0.0), point(0.0, 0.0), point(100.0, 0.0), point(0.0, -100.0), point(0.0, 100.0)]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(3, 4).way.level = BUSY;
    let g = n.build();
    let p = Params::builtin("safer", None).unwrap();
    assert_turn(&g, p, 0.0);
}

#[test]
fn moderate_cost_only_applies_between_quiet_ways_without_signals() {
    let p = Params::builtin("safer", None).unwrap();
    for light in [None, Some(20.0)] {
        let mut g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, light);
        let mut ways = g.ways.to_vec();
        ways[2].level = MODERATE;
        ways[3].level = MODERATE;
        g.ways = Box::leak(ways.into_boxed_slice());
        assert_turn(&g, p.clone(), if light.is_some() { 0.0 } else { p.cross_moderate });
    }
}

#[test]
fn explore_prices_busy_crossings_at_half_calms() {
    let p = Params::builtin("explore", None).unwrap();
    let calm = Params::builtin("safer", None).unwrap();
    assert_eq!(p.cross_busy, calm.cross_busy / 2.0);
    // An unlit left across it is Safer's price since #137.
    for (light, across, left) in [(None, 40.0, 45.0), (Some(20.0), 6.0, 7.0)] {
        let g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, light);
        assert_turn(&g, p.clone(), across);
        // A left onto the busy street costs what it crosses, and the turn
        // itself (6 s since 1.5.0, #217).
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 4), left + p.left);
    }
}

#[test]
fn joining_busy_traffic_has_a_cost_even_when_turning_right() {
    let g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], false, None);
    let mut p = Params::builtin("safer", None).unwrap();
    p.enter_busy = 30.0;
    let m = Metric::cached(&g, p.clone());
    assert_eq!(m.turn(0, 6), p.right + p.enter_busy);
    assert_eq!(m.turn(0, 4), p.left + p.enter_busy + p.left_across_busy);
    assert_eq!(m.turn(5, 6), 0.0, "continuing along a busy street does not join it again");
    let mut costs = Vec::new();
    m.turns_from(0, &mut costs);
    for (&out, &cost) in g.out_arcs(1).iter().zip(&costs) {
        assert_eq!(cost, m.turn(0, out));
    }
    let mut walk = Params::builtin("walk-chill", None).unwrap();
    let original = Metric::lazy(&g, walk.clone()).turn(0, 6);
    walk.enter_busy = 30.0;
    assert_eq!(Metric::lazy(&g, walk).turn(0, 6), original);
}

#[test]
fn divided_street_prices_each_connected_carriageway_and_keeps_joining_separate() {
    let mut n = Network::new(&[
        point(-100.0, 0.0),
        point(0.0, 0.0),
        point(15.0, 0.0),
        point(100.0, 0.0),
        point(0.0, 100.0),
        point(15.0, -100.0),
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        n.edge(a, b);
    }
    for (a, b) in [(1, 4), (2, 5)] {
        n.edge(a, b).way.level = BUSY;
    }
    let g = n.build();
    let p = Params::builtin("safer", None).unwrap();
    let m = Metric::cached(&g, p.clone());
    assert_eq!(m.turn(0, 2) + m.turn(2, 4), p.cross_busy * 2.0);
    assert_eq!(m.turn(0, 6), p.left + p.enter_busy + p.left_across_busy);
    assert_eq!(m.turn(0, 1), p.u_turn);
}

#[test]
fn walking_way_signals_apply_only_to_the_traversed_movement() {
    use sidewinder_core::{
        graph::{W2_CROSSING, W2_CROSSING_SIGNALS},
        kinds::N_CROSSING,
    };
    for level in [BUSY, MODERATE] {
        // No signals, node signals, incoming/outgoing crossing signals,
        // an unrelated arm's signals, and a nearby node's signals.
        for source in ["none", "node", "in", "out", "arm", "near"] {
            let mut g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], true, (source == "near").then_some(20.0));
            let mut flags = g.node_flags.to_vec();
            flags[1] |= N_CROSSING;
            if source == "node" {
                flags[1] |= N_SIGNALS;
            }
            g.node_flags = Box::leak(flags.into_boxed_slice());
            let mut ways = g.ways.to_vec();
            ways[2].level = level;
            ways[3].level = level;
            if let Some(i) = match source {
                "in" => Some(0),
                "out" => Some(1),
                "arm" => Some(2),
                _ => None,
            } {
                ways[i].flags2 |= W2_CROSSING | W2_CROSSING_SIGNALS;
            }
            g.ways = Box::leak(ways.into_boxed_slice());
            for model in ["walk-chill", "walk-direct", "walk-explore"] {
                let p = Params::builtin(model, None).unwrap();
                // A nonzero signalled price proves this selects the same
                // price as a node rather than bypassing the crossing.
                for light_price in [0.0, 7.0] {
                    let p = Params {
                        cross_busy_light: light_price,
                        ..p.clone()
                    };
                    let signalled = matches!(source, "node" | "in" | "out");
                    let expected = if level == BUSY {
                        if signalled { light_price } else { p.cross_busy }
                    } else if signalled {
                        0.0
                    } else {
                        p.cross_moderate
                    };
                    assert_turn(&g, p.clone(), expected);
                    assert_eq!(Metric::lazy(&g, p).turn(3, 1), expected, "reverse {source}");
                }
            }
            // Bikes use their traversed way signals too, retaining nearby nodes.
            let bike = Params::builtin("safer", None).unwrap();
            let lit = matches!(source, "node" | "near" | "in" | "out");
            assert_turn(
                &g,
                bike.clone(),
                if level == BUSY {
                    if lit { bike.cross_busy_light } else { bike.cross_busy }
                } else if lit {
                    0.0
                } else {
                    bike.cross_moderate
                },
            );
        }
    }
}

#[test]
fn continental_walking_landmarks_omit_crossing_costs() {
    use crate::support::{at, close, reference};
    use sidewinder_core::{graph::W2_CROSSING_SIGNALS, kinds::N_CROSSING, landmarks};
    for model in ["walk-chill", "walk-direct", "walk-explore"] {
        let mut g = junction([100.0, 0.0], &[[0.0, 100.0], [0.0, -100.0]], true, None);
        let mut flags = g.node_flags.to_vec();
        flags[1] |= N_CROSSING;
        g.node_flags = Box::leak(flags.into_boxed_slice());
        let p = Params::builtin(model, None).unwrap();
        let path = std::env::temp_dir().join(format!("sidewinder-walk-landmarks-{}-{model}.alt", std::process::id()));
        let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&g)).unwrap();
        builder.add(&g, &Metric::cached(&g, p.clone()), 4).unwrap();
        builder.finish().unwrap();
        // Same stretch weights, cheaper crossing: continental tables are
        // still bounds because their builder never included that turn.
        let mut ways = g.ways.to_vec();
        ways[1].flags2 |= W2_CROSSING_SIGNALS;
        g.ways = Box::leak(ways.into_boxed_slice());
        let sets = landmarks::load(&path, &g).unwrap();
        std::fs::remove_file(path).unwrap();
        let m = Metric::cached(&g, p).with_landmarks(&sets);
        assert!(m.alt.is_some());
        assert_eq!(m.turn(0, 2), 0.0);
        let (src, dst) = (at(&g, 0, 0.3), at(&g, 1, 0.7));
        let got = sidewinder_core::search::Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        close(got.weight as f64, reference(&g, &m, &src, &dst).unwrap(), model);
    }
}
