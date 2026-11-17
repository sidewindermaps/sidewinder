use crate::support::{Network, at, close, plain, reference, unsided, validate};
use sidewinder_core::{
    cost::{Metric, Overlay, Params},
    graph, landmarks, route,
    search::{Search, Snap, Tree},
    snap::Snapper,
};
use std::{collections::HashSet, sync::Arc};

#[test]
fn radius_matches_geometry_parallel_streets_and_both_carriageways() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [0, 2000], [10000, 2000], [0, 5000], [10000, 5000]]);
    n.edge(0, 1).shape = vec![[0, 0], [2000, 0], [8000, 0], [10000, 0]];
    // Usable only in reverse, and excluded from endpoint snaps by its tunnel.
    n.edge(3, 2).way.flags = graph::W_BIKE | graph::W_BIKE_BWD | graph::W_ROUNDABOUT | graph::W_TUNNEL;
    n.edge(4, 5);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let s = Snapper::new(&g);
    assert_eq!(s.within_radius(&g, &m, [0.0005, 0.0001], 15.0), [0, 1]);
    assert_eq!(s.within_radius(&g, &m, [0.0005, 0.0], 25.0), [0, 1]);
    assert_eq!(s.within_radius(&g, &m, [0.0005, 0.0], 15.0), [0]);
    assert_eq!(s.within_radius(&g, &m, [0.0005, 0.00045], 10.0), [2]);
    assert!(
        s.snap(&g, &m, [0.0005, 0.0], 500.0).is_none(),
        "islands still prevent snapping, not hazard matching"
    );
}

#[test]
fn radius_preserves_date_line_projection_and_index_pruning() {
    let mut nodes = vec![[1799999000, 0], [-1799999000, 0]];
    nodes.extend((0..40).map(|i| [i * 10000, 1000000]));
    let mut n = Network::new(&nodes);
    n.edge(0, 1);
    for i in 2..41 {
        n.edge(i, i + 1);
    }
    let g = n.build();
    let m = Metric::lazy(&g, plain());
    let s = Snapper::new(&g);
    for p in [[180.0, 0.0], [-180.0, 0.0], [179.99999, 0.0], [-179.99999, 0.0]] {
        assert_eq!(s.within_radius(&g, &m, p, 1.0), [0]);
    }
    assert!(s.within_radius(&g, &m, [0.0, 0.0], 50.0).is_empty());
}

#[test]
fn radius_filters_by_the_actual_model_including_alleycat_permissions() {
    let mut n = Network::new(&[[0, 0], [10000, 0]]);
    n.edge(0, 1);
    let foot = &mut n.edge(0, 1).way;
    foot.flags = 0;
    foot.flags3 = graph::W3_FOOTWAY;
    foot.road_class = sidewinder_core::kinds::RoadClass::Footway as u8;
    let closed = &mut n.edge(0, 1).way;
    closed.flags = 0;
    closed.foot = 0;
    closed.flags3 = graph::W3_CLOSED;
    let bike = &mut n.edge(0, 1).way;
    bike.foot = 0;
    let g = n.build();
    let s = Snapper::new(&g);
    for (name, expected) in [("direct", vec![0, 3]), ("walk-direct", vec![0, 1]), ("scofflaw", vec![0, 1, 3])] {
        let m = Metric::lazy(&g, Params::builtin(name, None).unwrap());
        assert_eq!(s.within_radius(&g, &m, [0.0005, 0.0], 1.0), expected, "{name}");
    }
}

#[test]
fn a_traversal_pays_once_and_partial_ends_pay_their_share() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0]]);
    n.edge(0, 1).shape = vec![[0, 0], [2000, 0], [5000, 0], [10000, 0]];
    n.edge(1, 2);
    let g = n.build();
    for base in [Metric::cached(&g, plain()), Metric::lazy(&g, plain())] {
        let m = base.with_overlay(Arc::new(Overlay::new(vec![(0, 80.0), (0, 40.0), (1, 60.0)])));
        assert_eq!(m.weight(0), base.weight(0) + 120.0);
        assert_eq!(m.weight(1), base.weight(1) + 120.0);
        assert_eq!(m.seconds(0), base.seconds(0));
        for (src, dst, penalty) in [
            (at(&g, 0, 0.2), at(&g, 0, 0.7), 60.0),
            (at(&g, 0, 0.7), at(&g, 0, 0.2), 60.0),
            (at(&g, 0, 0.25), at(&g, 1, 0.5), 120.0),
            (at(&g, 0, 0.0), at(&g, 1, 1.0), 180.0),
        ] {
            let a = Search::new(&g).route(&g, &base, &src, &dst).unwrap();
            let b = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            close(f64::from(b.weight - a.weight), penalty, "fractional penalty");
            assert_eq!(a.des, b.des);
            let a = route::assemble(&g, &base, &a, &src, &dst);
            let b = route::assemble(&g, &m, &b, &src, &dst);
            assert_eq!(
                (a.distance, a.time, a.ascent, a.descent, a.coords),
                (b.distance, b.time, b.ascent, b.descent, b.coords)
            );
        }
        // Separate traversals of the same stretch each pay, in either direction.
        let a = at(&g, 0, 0.0);
        let b = at(&g, 0, 1.0);
        let mut extra = 0.0;
        for (src, dst) in [(&a, &b), (&b, &a)] {
            extra += Search::new(&g).route(&g, &m, src, dst).unwrap().weight - Search::new(&g).route(&g, &base, src, dst).unwrap().weight;
        }
        close(f64::from(extra), 240.0, "two traversals");
    }
}

// Independent Dijkstra on explicit direction states and virtual endpoints.
// No A*, batched turns, partial-edge helpers or Search state is shared.
fn dijkstra(g: &graph::Graph, m: &Metric, a: &Snap, b: &Snap) -> Option<f64> {
    let n = g.n_edges() * 2;
    let mut arcs = vec![Vec::new(); n + 2];
    for (de, outgoing) in arcs.iter_mut().enumerate().take(n) {
        let de = de as u32;
        for &next in g.out_arcs(g.head(de)) {
            outgoing.push((next as usize, f64::from(m.turn(de, next)) + f64::from(m.weight(next))));
        }
        for dir in [b.edge * 2, b.edge * 2 + 1] {
            if g.head(de) == g.tail(dir) {
                let share = if dir & 1 == 0 { b.frac } else { 1.0 - b.frac };
                outgoing.push((n + 1, f64::from(m.turn(de, dir)) + f64::from(m.weight(dir)) * share));
            }
        }
    }
    for dir in [a.edge * 2, a.edge * 2 + 1] {
        let share = if dir & 1 == 0 { 1.0 - a.frac } else { a.frac };
        arcs[n].push((dir as usize, f64::from(m.weight(dir)) * share));
        if a.edge == b.edge && ((dir & 1 == 0 && b.frac >= a.frac) || (dir & 1 == 1 && b.frac <= a.frac)) {
            arcs[n].push((n + 1, f64::from(m.weight(dir)) * (b.frac - a.frac).abs()));
        }
    }
    let mut costs = vec![f64::INFINITY; n + 2];
    let mut seen = vec![false; n + 2];
    costs[n] = 0.0;
    loop {
        let v = (0..n + 2)
            .filter(|&v| !seen[v] && costs[v].is_finite())
            .min_by(|&a, &b| costs[a].total_cmp(&costs[b]))?;
        if v == n + 1 {
            return Some(costs[v]);
        }
        seen[v] = true;
        for &(to, w) in &arcs[v] {
            costs[to] = costs[to].min(costs[v] + w);
        }
    }
}

#[test]
fn overlay_routes_with_landmarks_equal_independent_dijkstra() {
    for seed in 1..=3 {
        let g = crate::varied_grid(seed);
        let path = std::env::temp_dir().join(format!("sidewinder-avoid-{}-{seed}.alt", std::process::id()));
        let profiles = ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"];
        let mut builder = landmarks::Builder::new_l03(&path, profiles.len(), landmarks::stamp_of(&g)).unwrap();
        for name in profiles {
            builder.add(&g, &Metric::cached(&g, unsided(Params::builtin(name, None).unwrap())), 4).unwrap();
        }
        builder.finish().unwrap();
        let sets = landmarks::load(&path, &g).unwrap();
        std::fs::remove_file(path).unwrap();
        for name in profiles {
            let base = Metric::cached(&g, unsided(Params::builtin(name, None).unwrap())).with_landmarks(&sets);
            assert!(base.alt.is_some());
            let m = base.with_overlay(Arc::new(Overlay::new((0..g.n_edges() as u32).step_by(3).map(|e| (e, 120.0)).collect())));
            for src in [0, 4, 12, 23] {
                for dst in 0..g.n_edges() as u32 {
                    let (a, b) = (at(&g, src, 0.2), at(&g, dst, 0.7));
                    let expected = dijkstra(&g, &m, &a, &b);
                    let actual = Search::new(&g).route(&g, &m, &a, &b);
                    assert_eq!(actual.is_some(), expected.is_some());
                    if let (Some(actual), Some(expected)) = (actual, expected) {
                        close(f64::from(actual.weight), expected, "overlay Dijkstra with ALT");
                        validate(&g, &m, &a, &b, &actual);
                    }
                }
            }
        }
    }
}

#[test]
fn overlay_reaches_every_search_weight_closure_and_tree_direction() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [10000, 10000], [30000, 0]]);
    for (a, b) in [(0, 1), (1, 2), (1, 3), (3, 2), (2, 4)] {
        n.edge(a, b);
    }
    let g = n.build();
    let base = Metric::cached(&g, plain());
    let m = base.with_overlay(Arc::new(Overlay::new(vec![(1, 120.0)])));
    let (a, b) = (at(&g, 0, 0.5), at(&g, 4, 0.5));
    let mut search = Search::new(&g);
    for found in [
        search.route(&g, &m, &a, &b),
        search.route_penalized(&g, &m, &a, &b, &HashSet::new()),
        search.route_corridor(&g, &m, &a, &b, |_| 0.0),
    ] {
        let found = found.unwrap();
        assert!(!found.des.iter().any(|de| de >> 1 == 1));
        close(f64::from(found.weight), reference(&g, &m, &a, &b).unwrap(), "overlay closure");
    }
    let mut fwd = Tree::new(&g);
    let mut bwd = Tree::new(&g);
    let mut reach = Tree::new(&g);
    fwd.forward(&g, &m, &a, b.point, 10000.0);
    bwd.backward(&g, &m, &b, a.point, 10000.0);
    reach.forward_time_to(&g, &m, &a, 1000.0, &[b]);
    for e in 0..g.n_edges() as u32 {
        let stop = at(&g, e, 0.3);
        close(
            f64::from(fwd.to_point(&g, &m, &stop).unwrap().0),
            reference(&g, &m, &a, &stop).unwrap(),
            "forward overlay",
        );
        close(
            f64::from(bwd.from_point(&g, &m, &stop).unwrap().0),
            reference(&g, &m, &stop, &b).unwrap(),
            "backward overlay",
        );
    }
    close(
        f64::from(reach.to_point(&g, &m, &b).unwrap().0),
        reference(&g, &m, &a, &b).unwrap(),
        "reach overlay",
    );
}

#[test]
fn endpoint_snap_crosses_the_date_line_on_an_existing_index() {
    for side in [-1, 1] {
        let mut n = Network::new(&[
            [side * 1799999000, -167936160],
            [side * 1799999000, -167934160],
            [-side * 1799980000, -167936160],
            [-side * 1799980000, -167934160],
        ]);
        for _ in 0..208 {
            n.edge(0, 1);
        }
        for _ in 0..208 {
            n.edge(2, 3);
        }
        let mut g = n.build();
        let words = sidewinder_core::snap::build_index(&g);
        g.snap = bytemuck::cast_slice::<u32, u8>(Box::leak(words.into_boxed_slice()));
        let m = Metric::lazy(&g, plain());
        let s = Snapper::new(&g);
        let hit = s.snap(&g, &m, [-f64::from(side) * 179.99999, -16.793516], 250.0).unwrap();
        assert!(hit.edge < 208, "nearest street is across the seam");
        assert!(hit.dist_m < 12.0);
        assert!(hit.point[0].abs() > 179.9998);
    }
}

#[test]
fn endpoint_snap_does_not_prune_short_arcs_hidden_by_legacy_boxes() {
    let mut n = Network::new(&[[1799999000, -168000000], [-1799999000, -168000000]]);
    for _ in 0..208 {
        n.edge(0, 1);
    }
    let mut g = n.build();
    let words = sidewinder_core::snap::build_index(&g);
    g.snap = bytemuck::cast_slice::<u32, u8>(Box::leak(words.into_boxed_slice()));
    let m = Metric::lazy(&g, plain());
    let s = Snapper::new(&g);
    for p in [[180.0, -16.8], [-180.0, -16.8], [179.99999, -16.8], [-179.99999, -16.8]] {
        let hit = s.snap(&g, &m, p, 1.0).unwrap();
        assert!(hit.dist_m < 0.001);
        assert!(hit.point[0].abs() > 179.9999);
    }
    assert!(s.snap(&g, &m, [0.0, -16.8], 1000.0).is_none(), "no false Greenwich segment");
}
