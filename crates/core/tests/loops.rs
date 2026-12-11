use sidewinder_core::test_support as support;
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
    loops::{self, Target},
    route,
    search::{Found, Search, SearchStopped},
    snap::Snapper,
};

fn grid() -> graph::Graph {
    let nodes: Vec<_> = (0..21)
        .flat_map(|y| (0..21).map(move |x| [-900_000_000 + (x - 10) * 23000, 380_000_000 + (y - 10) * 18000]))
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
fn loops_close_meet_bounds_and_repeat_exactly_for_distance_and_time() {
    let g = grid();
    let snapper = Snapper::new(&g);
    for mode in ["bike", "foot"] {
        let m = Metric::cached(&g, Params::for_request(mode, "wander", false, false, "any", false, false).unwrap());
        let start = snapper.snap(&g, &m, [-90.0, 38.0], 500.0).unwrap();
        let mut search = Search::new(&g);
        for target in [Target::Distance(3000.0), Target::Time(if mode == "bike" { 600.0 } else { 2400.0 })] {
            let mut distinct = std::collections::HashSet::new();
            for seed in 0..5 {
                let a = loops::plan(&g, &m, &snapper, &mut search, &start, target, seed).unwrap().expect("grid loop");
                let b = loops::plan(&g, &m, &snapper, &mut search, &start, target, seed).unwrap().unwrap();
                assert_eq!(a.coords, b.coords);
                assert_eq!(a.settled, b.settled);
                assert_eq!(a.coords.first(), a.coords.last());
                assert!((target.measure(&a) / target.value() - 1.0).abs() <= 0.15);
                assert!(loops::reuse(&g, &a, &start) <= 0.15);
                for pair in a.pieces.windows(2) {
                    assert_eq!(g.head(pair[0].de), g.tail(pair[1].de));
                }
                distinct.insert(a.pieces.iter().map(|p| p.de).collect::<Vec<_>>());
            }
            assert!(distinct.len() >= 4, "seeds should choose distinct loops");
        }
    }
}

#[test]
fn budget_and_cancellation_apply_to_the_whole_loop_and_are_restored() {
    let g = grid();
    let snapper = Snapper::new(&g);
    let m = Metric::cached(&g, support::plain());
    let start = snapper.snap(&g, &m, [-90.0, 38.0], 500.0).unwrap();
    let mut search = Search::new(&g);
    search.control.max_settled = 5;
    assert!(matches!(
        loops::plan(&g, &m, &snapper, &mut search, &start, Target::Distance(3000.0), 0),
        Err(SearchStopped::Exhausted)
    ));
    assert_eq!(search.control.max_settled, 5);
    search.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        loops::plan(&g, &m, &snapper, &mut search, &start, Target::Distance(3000.0), 0),
        Err(SearchStopped::Cancelled)
    ));
}

#[test]
fn reuse_counts_both_directions_but_not_disjoint_start_halves() {
    let mut n = support::Network::new(&[
        [-900000000, 380000000],
        [-899980000, 380000000],
        [-899980000, 380020000],
        [-900000000, 380020000],
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        n.edge(a, b);
    }
    let g = n.build();
    let m = Metric::cached(&g, support::plain());
    let start = support::at(&g, 0, 0.4);
    let make = |des| {
        route::assemble(
            &g,
            &m,
            &Found {
                sides: Vec::new(),
                des,
                weight: 0.0,
                same_edge: false,
                settled: 0,
            },
            &start,
            &start,
        )
    };
    let ring = make(vec![0, 2, 4, 6, 0]);
    assert!(loops::reuse(&g, &ring, &start) < 1e-6);
    let back = make(vec![0, 2, 3, 1]);
    assert!((loops::reuse(&g, &back, &start) - 1.0).abs() < 1e-5);
}

#[test]
fn penalties_avoid_a_used_street_without_changing_base_search() {
    let g = grid();
    let m = Metric::cached(&g, support::plain());
    let mut search = Search::new(&g);
    let snapper = Snapper::new(&g);
    let a = snapper.snap(&g, &m, [-90.0, 38.0], 500.0).unwrap();
    let b = snapper.snap(&g, &m, [-89.99, 38.0], 500.0).unwrap();
    let first = search.route(&g, &m, &a, &b).unwrap();
    let used = first.des.iter().map(|de| de >> 1).collect();
    let detour = search.route_penalized(&g, &m, &a, &b, &used).unwrap();
    assert_ne!(first.des, detour.des);
    assert_eq!(first.des, search.route(&g, &m, &a, &b).unwrap().des);
    support::validate(&g, &m, &a, &b, &first);
}

#[test]
fn a_tree_network_cannot_be_returned_as_a_loop() {
    let nodes: Vec<_> = (0..220).map(|i| [-900000000 + i * 1000, 380000000]).collect();
    let mut n = support::Network::new(&nodes);
    for i in 0..219 {
        n.edge(i, i + 1);
    }
    let g = n.build();
    let snapper = Snapper::new(&g);
    let m = Metric::cached(&g, support::plain());
    let start = support::at(&g, 100, 0.5);
    let mut search = Search::new(&g);
    for seed in 0..5 {
        assert!(
            loops::plan(&g, &m, &snapper, &mut search, &start, Target::Distance(1000.0), seed)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn sided_loop_keeps_sides_and_prices_the_joined_line() {
    let mut g = grid();
    let mut ways: Vec<_> = g.ways_iter().collect();
    for w in &mut ways {
        w.level = sidewinder_core::kinds::BUSY;
    }
    g.set_v4_ways(ways.leak());
    let mut p = Params::builtin("walk-explore", None).unwrap();
    p.sides = true;
    let m = Metric::cached(&g, p);
    let snapper = Snapper::new(&g);
    let start = snapper.snap(&g, &m, [-90.0005, 38.0001], 500.0).unwrap();
    let r = loops::plan(&g, &m, &snapper, &mut Search::new(&g), &start, Target::Distance(3000.0), 0)
        .unwrap()
        .unwrap();
    assert_eq!(r.sides.len(), r.pieces.len());
    assert!(r.sides.iter().all(|&s| s < 2));
    let mut weight = 0.0;
    for (i, p) in r.pieces.iter().enumerate() {
        weight += m.weight(p.de) * (p.len / f64::from(g.edge_len((p.de >> 1) as usize))) as f32;
        if i > 0 {
            weight += sidewinder_core::search::sides::turn(&g, &m, r.pieces[i - 1].de, r.sides[i - 1], p.de, r.sides[i]);
        }
    }
    assert!((weight - r.weight).abs() < 0.01);
    let first = r.pieces[0].de;
    let last = r.pieces.last().unwrap().de;
    assert_eq!(r.sides[0] ^ (first & 1) as u8, *r.sides.last().unwrap() ^ (last & 1) as u8);
}

/// From a junction the route's first and last stretches are the snap's own,
/// of no length: an out and back from there still counts as reused.
#[test]
fn reuse_from_a_junction_counts_the_way_back() {
    let mut n = support::Network::new(&[
        [-900000000, 380000000],
        [-899980000, 380000000],
        [-899980000, 380020000],
        [-900000000, 380020000],
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        n.edge(a, b);
    }
    let g = n.build();
    let m = Metric::cached(&g, support::plain());
    // Node 0, the start of stretch 0.
    let start = support::at(&g, 0, 0.0);
    let found = Found {
        sides: Vec::new(),
        // In on stretch 0's no-length end, out along stretch 3 and back,
        // and away on stretch 0's.
        des: vec![1, 7, 6, 0],
        weight: 0.0,
        same_edge: false,
        settled: 0,
    };
    let r = route::assemble(&g, &m, &found, &start, &start);
    let reuse = loops::reuse(&g, &r, &start);
    assert!((reuse - 1.0).abs() < 1e-5, "{reuse}");
}
