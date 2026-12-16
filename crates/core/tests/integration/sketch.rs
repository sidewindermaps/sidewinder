use sidewinder_core::test_support as support;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::Graph,
    search::{Search, SearchStopped},
    sketch,
};

fn grid() -> Graph {
    let nodes: Vec<_> = (0..21)
        .flat_map(|y| (0..21).map(move |x| [-900_000_000 + x * 10000, 380_000_000 + y * 8000]))
        .collect();
    let mut n = support::Network::new(&nodes);
    for y in 0..21 {
        for x in 0..21 {
            let a = y * 21 + x;
            if x < 20 {
                n.edge(a, a + 1);
            }
            if y < 20 {
                n.edge(a, a + 21);
            }
        }
    }
    n.build()
}

#[test]
fn fit_uneven_corner_cutting_and_wobble_without_brushing_stops() {
    let g = grid();
    let start = support::at(&g, 0, 0.2);
    let end = support::at(&g, 30, 0.8);
    let stroke = [
        start.point,
        [-89.997, 38.0003],
        [-89.994, 38.0007],
        [-89.9938, 38.00005],
        [-89.990, 38.0003],
        end.point,
    ];
    for mode in ["bike", "foot"] {
        for profile in ["calm", "direct", "wander"] {
            let m = Metric::cached(&g, Params::for_request(mode, profile, false, false, "any", false, false).unwrap());
            let mut search = Search::new(&g);
            let a = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut search, &stroke, &start, &end)
                .unwrap()
                .unwrap();
            let b = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut search, &stroke, &start, &end)
                .unwrap()
                .unwrap();
            assert_eq!(a.route.coords, b.route.coords);
            assert_eq!(a.route.settled, b.route.settled);
            assert_eq!(sketch::reuse(&g, &a.route, &start, &end), 0.0);
            assert!(a.offsets.max < 100.0);
            assert!(a.route.distance < 1600.0);
            assert_eq!(a.route.coords.first(), Some(&start.point));
            assert_eq!(a.route.coords.last(), Some(&end.point));
        }
    }
}

#[test]
fn no_fit_and_request_budget_and_cancellation() {
    let g = grid();
    let m = Metric::cached(&g, support::plain());
    let start = support::at(&g, 0, 0.2);
    let end = support::at(&g, 30, 0.8);
    let mut search = Search::new(&g);
    let stroke = [start.point, [-89.99, 38.1], end.point];
    assert!(
        sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut search, &stroke, &start, &end)
            .unwrap()
            .is_none()
    );
    search.control.max_settled = 2;
    assert!(matches!(
        sketch::fit(
            &g,
            &m,
            &sidewinder_core::snap::Snapper::new(&g),
            &mut search,
            &[start.point, end.point],
            &start,
            &end
        ),
        Err(SearchStopped::Exhausted)
    ));
    assert_eq!(search.control.max_settled, 2);
    search.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut search, &stroke, &start, &end),
        Err(SearchStopped::Cancelled)
    ));
}

#[test]
fn a_short_partial_long_edge_is_not_extended() {
    let mut n = support::Network::new(&[[-900000000, 380000000], [-899000000, 380000000]]);
    n.edge(0, 1);
    let g = n.build();
    let m = Metric::cached(&g, support::plain());
    let a = support::at(&g, 0, 0.49);
    let b = support::at(&g, 0, 0.51);
    let fit = sketch::fit(
        &g,
        &m,
        &sidewinder_core::snap::Snapper::new(&g),
        &mut Search::new(&g),
        &[a.point, b.point],
        &a,
        &b,
    )
    .unwrap()
    .unwrap();
    assert!(fit.route.distance < 180.0);
    assert!(fit.offsets.max < 0.01);
    assert_eq!(sketch::reuse(&g, &fit.route, &a, &b), 0.0);
}

#[test]
fn calm_prefers_quiet_parallel_street_and_direct_the_shorter_busy_street() {
    use sidewinder_core::{graph, kinds};
    // Common approach and departure, 877 m busy main street, and a quiet
    // parallel street 50 m north. The drawing is between the two choices.
    let mut n = support::Network::new(&[
        [-900010000, 380000000],
        [-900000000, 380000000],
        [-899900000, 380000000],
        [-899890000, 380000000],
        [-900000000, 380004500],
        [-899900000, 380004500],
    ]);
    n.edge(0, 1);
    n.edge(2, 3);
    let busy = n.edge(1, 2);
    busy.way.road_class = kinds::RoadClass::Primary as u8;
    busy.way.level = kinds::BUSY;
    busy.way.maxspeed_fwd = 50.0;
    busy.way.maxspeed_bwd = 50.0;
    busy.way.flags |= graph::W_BIKE_FWD | graph::W_BIKE_BWD;
    n.edge(1, 4);
    n.edge(4, 5);
    n.edge(5, 2);
    let g = n.build();
    let start = support::at(&g, 0, 0.5);
    let end = support::at(&g, 1, 0.5);
    let stroke = [start.point, [-89.9995, 38.000225], [-89.9905, 38.000225], end.point];
    let mut answers = Vec::new();
    for profile in ["calm", "direct"] {
        let m = Metric::cached(&g, Params::for_request("bike", profile, false, false, "any", false, false).unwrap());
        let fit = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &start, &end)
            .unwrap()
            .unwrap();
        let busy: f64 = fit.route.pieces.iter().filter(|p| g.way_of(p.de).level == kinds::BUSY).map(|p| p.len).sum();
        eprintln!(
            "{profile}: {} m, busy {busy} m, offset {} / {} m",
            fit.route.distance, fit.offsets.mean, fit.offsets.max
        );
        assert!(sketch::ordered(&stroke, &fit.route.coords, 150.0));
        assert_eq!(sketch::reuse(&g, &fit.route, &start, &end), 0.0);
        answers.push((fit.route.distance, busy));
    }
    assert_eq!(answers[0].1, 0.0);
    assert!(answers[1].1 > 800.0);
    assert!(answers[0].0 > answers[1].0);
}

#[test]
fn ordered_fit_cannot_skip_a_large_bend_or_follow_it_backwards() {
    let stroke = [[-90.0, 38.0], [-90.0, 38.01], [-89.99, 38.01], [-89.99, 38.0]];
    assert!(sketch::ordered(&stroke, &stroke, 25.0));
    assert!(!sketch::ordered(&stroke, &[stroke[0], stroke[3]], 300.0));
    let reversed: Vec<_> = stroke.iter().copied().rev().collect();
    assert!(!sketch::ordered(&stroke, &reversed, 300.0));
}

#[test]
fn restrictions_are_continuous_over_the_stroke_and_ordinary_routes_stay_the_same() {
    use sidewinder_core::kinds;
    let mut n = support::Network::new(&[
        [-900000000, 380000000],
        [-899990000, 380000000],
        [-899980000, 380000000],
        [-899970000, 380000000],
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    let ex = sidewinder_core::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for node in ex.junctions {
        flags[node as usize] |= u32::from(kinds::N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
    let a = support::at(&g, 0, 0.5);
    let b = support::at(&g, 2, 0.5);
    let stroke = [a.point, g.coord(1), g.coord(2), b.point];
    let bike = Metric::cached(&g, support::plain());
    // No allowed non-retracing bike path; samples must not clear via history.
    assert!(
        sketch::fit(&g, &bike, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &a, &b)
            .unwrap()
            .is_none()
    );
    let foot = Metric::cached(&g, Params::builtin("walk-direct", None).unwrap());
    let mut search = Search::new(&g);
    let before = search.route(&g, &foot, &a, &b).unwrap();
    let fit = sketch::fit(&g, &foot, &sidewinder_core::snap::Snapper::new(&g), &mut search, &stroke, &a, &b)
        .unwrap()
        .unwrap();
    assert_eq!(fit.route.pieces.iter().map(|p| p.de).collect::<Vec<_>>(), vec![0, 2, 4]);
    let after = search.route(&g, &foot, &a, &b).unwrap();
    assert_eq!(before.des, after.des);
    assert_eq!(before.weight, after.weight);
}

#[test]
fn roundabout_one_way_and_blocked_junction_are_not_soft_preferences() {
    use sidewinder_core::{graph, kinds};
    let mut n = support::Network::new(&[[-900000000, 380000000], [-899990000, 380000000], [-899980000, 380000000]]);
    n.edge(0, 1).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    n.edge(1, 2).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    let mut g = n.build();
    let a = support::at(&g, 0, 0.5);
    let b = support::at(&g, 1, 0.5);
    {
        let m = Metric::cached(&g, support::plain());
        let snapper = sidewinder_core::snap::Snapper::new(&g);
        assert!(
            sketch::fit(&g, &m, &snapper, &mut Search::new(&g), &[a.point, b.point], &a, &b)
                .unwrap()
                .is_some()
        );
        assert!(
            sketch::fit(&g, &m, &snapper, &mut Search::new(&g), &[b.point, a.point], &b, &a)
                .unwrap()
                .is_none()
        );
    }
    let mut flags = g.node_flags.to_vec();
    flags[1] |= u32::from(kinds::N_BLOCKS_BIKE);
    g.node_flags = flags.leak();
    let m = Metric::cached(&g, support::plain());
    assert!(
        sketch::fit(
            &g,
            &m,
            &sidewinder_core::snap::Snapper::new(&g),
            &mut Search::new(&g),
            &[a.point, b.point],
            &a,
            &b
        )
        .unwrap()
        .is_none()
    );
    assert!(
        sketch::fit(
            &g,
            &m,
            &sidewinder_core::snap::Snapper::new(&g),
            &mut Search::new(&g),
            &[b.point, a.point],
            &b,
            &a
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn a_small_closed_stroke_is_a_cycle_not_a_zero_length_route() {
    let g = grid();
    let m = Metric::cached(&g, support::plain());
    let start = support::at(&g, 0, 0.2);
    let stroke = [start.point, [-89.998, 38.0], [-89.998, 38.0016], [-90.0, 38.0016], [-90.0, 38.0], start.point];
    let fit = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &start, &start)
        .unwrap()
        .unwrap();
    assert!(fit.route.distance > 500.0);
    assert!(fit.offsets.max < 100.0);
    assert_eq!(sketch::reuse(&g, &fit.route, &start, &start), 0.0);
    assert!(sketch::ordered(&stroke, &fit.route.coords, 100.0));
}

#[test]
fn a_brush_down_a_side_street_does_not_become_an_out_and_back() {
    use sidewinder_core::kinds;
    let mut n = support::Network::new(&[
        [-900000000, 380000000],
        [-899990000, 380000000],
        [-899980000, 380000000],
        [-899990000, 380008000],
    ]);
    n.edge(0, 1);
    n.edge(1, 2);
    let arterial = n.edge(1, 3);
    arterial.way.road_class = kinds::RoadClass::Primary as u8;
    arterial.way.level = kinds::BUSY;
    let g = n.build();
    let a = support::at(&g, 0, 0.1);
    let b = support::at(&g, 1, 0.9);
    let stroke = [a.point, [-89.9992, 38.0001], [-89.999, 38.00075], [-89.9988, 38.0001], b.point];
    for profile in ["calm", "direct", "wander"] {
        let m = Metric::cached(&g, Params::for_request("bike", profile, false, false, "any", false, false).unwrap());
        let fit = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &a, &b)
            .unwrap()
            .unwrap();
        assert_eq!(fit.route.pieces.iter().map(|p| p.de).collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(sketch::reuse(&g, &fit.route, &a, &b), 0.0);
        assert!(sketch::ordered(&stroke, &fit.route.coords, 100.0));
    }
}

#[test]
fn closed_near_closed_and_open_loops_keep_partial_endpoints_without_reuse() {
    let g = grid();
    let snapper = sidewinder_core::snap::Snapper::new(&g);
    let start = support::at(&g, 0, 0.9);
    for profile in ["calm", "direct", "wander"] {
        let m = Metric::cached(&g, Params::for_request("bike", profile, false, false, "any", false, false).unwrap());
        for gap in [0.0, 15.0, 60.0] {
            let end = support::at(&g, 0, start.frac - gap / f64::from(g.edge_len(0)));
            let stroke = [start.point, g.coord(6), g.coord(6 * 21 + 6), g.coord(6 * 21), g.coord(0), end.point];
            assert_eq!(sketch::is_closed(&stroke), gap <= 50.0);
            let mut search = Search::new(&g);
            let fit = sketch::fit(&g, &m, &snapper, &mut search, &stroke, &start, &end).unwrap().unwrap();
            let finish = if gap <= 50.0 { &start } else { &end };
            assert_eq!(fit.route.coords.first(), Some(&start.point));
            assert_eq!(fit.route.coords.last(), Some(&finish.point));
            assert!(fit.route.distance > 1500.0);
            assert_eq!(sketch::reuse(&g, &fit.route, &start, finish), 0.0);
            assert!(sketch::ordered(&stroke, &fit.route.coords, 150.0));
            let repeat = sketch::fit(&g, &m, &snapper, &mut search, &stroke, &start, &end).unwrap().unwrap();
            assert_eq!(repeat.route.coords, fit.route.coords);
            assert_eq!(repeat.route.settled, fit.route.settled);
            search.control.max_settled = fit.route.settled - 1;
            assert!(matches!(
                sketch::fit(&g, &m, &snapper, &mut search, &stroke, &start, &end),
                Err(SearchStopped::Exhausted)
            ));
            assert_eq!(search.control.max_settled, fit.route.settled - 1);
            search.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(matches!(
                sketch::fit(&g, &m, &snapper, &mut search, &stroke, &start, &end),
                Err(SearchStopped::Cancelled)
            ));
        }
    }
}

#[test]
fn figure_eight_may_cross_a_junction_but_cannot_retrace_a_street() {
    let mut n = support::Network::new(&[
        [-900000000, 380000000],
        [-900060000, 380000000],
        [-900060000, 380060000],
        [-900000000, 380060000],
        [-899940000, 380000000],
        [-899940000, 379940000],
        [-900000000, 379940000],
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0), (0, 4), (4, 5), (5, 6), (6, 0)] {
        // At least 200 physical stretches, so the real snapper accepts this
        // fixture as a connected network rather than a small island.
        let (from, to) = (n.nodes[a], n.nodes[b]);
        let mut previous = a as u32;
        for part in 1..=25 {
            let next = if part == 25 {
                b as u32
            } else {
                n.nodes.push([from[0] + (to[0] - from[0]) * part / 25, from[1] + (to[1] - from[1]) * part / 25]);
                n.flags.push(0);
                (n.nodes.len() - 1) as u32
            };
            n.edge(previous, next);
            previous = next;
        }
    }
    let mut g = n.build();
    let start = support::at(&g, 0, 0.5);
    let mut stroke = vec![start.point];
    stroke.extend([1, 2, 3, 0, 4, 5, 6, 0].map(|v| g.coord(v)));
    stroke.push(start.point);
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let fit = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &start, &start)
        .unwrap()
        .unwrap();
    assert!(fit.route.distance > 4500.0);
    assert_eq!(fit.route.coords.first(), fit.route.coords.last());
    assert_eq!(sketch::reuse(&g, &fit.route, &start, &start), 0.0);
    assert!(sketch::ordered(&stroke, &fit.route.coords, 25.0));
    drop(m);
    // This via restriction straddles the first quarter anchor. Independent
    // legs cannot clear its history and quietly assemble an illegal loop.
    let ex = sidewinder_core::via_bans::expand(&[vec![98, 100, 102]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for node in ex.junctions {
        flags[node as usize] |= u32::from(sidewinder_core::kinds::N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    assert!(
        sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &start, &start)
            .unwrap()
            .is_none()
    );
}

#[test]
fn short_open_lines_are_not_mistaken_for_loops() {
    let g = grid();
    let m = Metric::cached(&g, support::plain());
    let a = support::at(&g, 0, 0.2);
    let b = support::at(&g, 0, 0.6);
    let stroke = [a.point, support::at(&g, 0, 0.4).point, b.point];
    assert!(!sketch::is_closed(&stroke));
    let fit = sketch::fit(&g, &m, &sidewinder_core::snap::Snapper::new(&g), &mut Search::new(&g), &stroke, &a, &b)
        .unwrap()
        .unwrap();
    assert_eq!(fit.route.coords.last(), Some(&b.point));
    assert!(fit.route.distance < 50.0);
}

#[test]
fn finger_wobble_keeps_the_profiles_through_street_but_a_deliberate_bend_leaves_it() {
    use sidewinder_core::{instructions::instructions, route};
    let g = grid();
    let snapper = sidewinder_core::snap::Snapper::new(&g);
    let start = support::at(&g, 5 * 41, 0.2);
    let end = support::at(&g, 5 * 41 + 38, 0.8);
    let mut stroke = vec![start.point];
    stroke.extend((1..20).map(|x| [-90.0 + f64::from(x) * 0.001, 38.004 + if x % 6 < 3 { 0.00065 } else { 0.0 }]));
    stroke.push(end.point);
    for profile in ["calm", "direct"] {
        let m = Metric::cached(&g, Params::builtin(profile, None).unwrap());
        let mut search = Search::new(&g);
        let found = search.route(&g, &m, &start, &end).unwrap();
        let normal = route::assemble(&g, &m, &found, &start, &end);
        let fit = sketch::fit(&g, &m, &snapper, &mut search, &stroke, &start, &end).unwrap().unwrap();
        assert!(instructions(&g, &m, &fit.route).len() <= instructions(&g, &m, &normal).len() + 1);
        assert_eq!(sketch::reuse(&g, &fit.route, &start, &end), 0.0);
        let bend = [start.point, [-89.9998, 38.0104], [-89.9802, 38.0104], end.point];
        let fit = sketch::fit(&g, &m, &snapper, &mut search, &bend, &start, &end).unwrap().unwrap();
        assert!(fit.route.coords.iter().any(|p| p[1] > 38.008));
        assert!(sketch::ordered(&bend, &fit.route.coords, 300.0));
        assert_eq!(sketch::reuse(&g, &fit.route, &start, &end), 0.0);
    }
}

#[test]
fn sided_open_and_closed_sketches_keep_continuous_sides() {
    let mut g = grid();
    let mut ways: Vec<_> = g.ways_iter().collect();
    for w in &mut ways {
        w.level = sidewinder_core::kinds::BUSY;
    }
    g.set_v4_ways(ways.leak());
    let mut p = Params::builtin("walk-explore", None).unwrap();
    p.sides = true;
    let m = Metric::cached(&g, p);
    let snapper = sidewinder_core::snap::Snapper::new(&g);
    for closed in [false, true] {
        let mut stroke = vec![[-89.9985, 38.0001], [-89.9905, 38.0001]];
        if closed {
            stroke.extend([[-89.9905, 38.0081], [-89.9985, 38.0081], stroke[0]]);
        }
        let a = snapper.snap(&g, &m, stroke[0], 500.0).unwrap();
        let b = snapper.snap(&g, &m, *stroke.last().unwrap(), 500.0).unwrap();
        let fit = sketch::fit(&g, &m, &snapper, &mut Search::new(&g), &stroke, &a, &b).unwrap().unwrap();
        let r = fit.route;
        assert_eq!(r.sides.len(), r.pieces.len());
        for i in 1..r.pieces.len() {
            assert!(sidewinder_core::search::sides::turn(&g, &m, r.pieces[i - 1].de, r.sides[i - 1], r.pieces[i].de, r.sides[i]).is_finite());
        }
        if closed {
            assert_eq!(r.coords.first(), r.coords.last());
        }
    }
}
