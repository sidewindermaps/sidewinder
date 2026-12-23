use super::support::{Network, at, close, plain, reference, unsided, validate};
use sidewinder_core::{
    cost::{Metric, Overlay, Params},
    graph,
    hierarchy::Pool,
    route,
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
fn overlay_routes_with_potentials_equal_independent_dijkstra() {
    for seed in 1..=3 {
        let g = super::varied_grid(seed);
        let dir = std::env::temp_dir().join(format!("sidewinder-avoid-{}-{seed}", std::process::id()));
        let profiles = ["safer", "direct", "explore", "walk-chill", "walk-direct", "walk-explore"];
        let pool = Pool::load(&super::potentials::write_pool(&g, &dir, &profiles), &g).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            let p = unsided(Params::builtin(name, None).unwrap());
            let base = Metric::cached(&g, p.clone()).with_potential(pool.potential_for(&g, &p));
            assert_eq!(base.potential.is_some(), name != "scofflaw");
            let m = base.with_overlay(Arc::new(Overlay::new((0..g.n_edges() as u32).step_by(3).map(|e| (e, 120.0)).collect())));
            for src in [0, 4, 12, 23] {
                for dst in 0..g.n_edges() as u32 {
                    let (a, b) = (at(&g, src, 0.2), at(&g, dst, 0.7));
                    let expected = dijkstra(&g, &m, &a, &b);
                    let actual = Search::new(&g).route(&g, &m, &a, &b);
                    assert_eq!(actual.is_some(), expected.is_some());
                    if let (Some(actual), Some(expected)) = (actual, expected) {
                        close(f64::from(actual.weight), expected, "overlay Dijkstra with potential");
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

#[test]
fn polygon_matching_covers_interior_crossing_boundary_and_dateline() {
    use sidewinder_core::snap::validate_polygon;
    let mut n = Network::new(&[
        [0, 0],           // 0
        [10000, 0],       // 1: edge 0 lies wholly outside then crosses [2000..8000]
        [4000, 2000],     // 2
        [6000, 2000],     // 3: edge 1 wholly inside box [2000..8000, 1000..3000]
        [0, 5000],        // 4
        [10000, 5000],    // 5: edge 2 wholly outside
        [0, 3000],        // 6
        [2000, 3000],     // 7: edge 3 touches north boundary
        [1799990000, 0],  // 8
        [-1799990000, 0], // 9: edge 4 crosses antimeridian
    ]);
    n.edge(0, 1); // 0
    n.edge(2, 3); // 1
    n.edge(4, 5); // 2
    n.edge(6, 7); // 3
    n.edge(8, 9); // 4
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let s = Snapper::new(&g);

    // Open ring crossing edge 0 (both endpoints outside!), enclosing edge 1, touching edge 3.
    let poly = [[0.0002, -0.0001], [0.0008, -0.0001], [0.0008, 0.0003], [0.0002, 0.0003]];
    assert!(validate_polygon(&poly).is_ok());
    assert_eq!(s.within_polygon(&g, &m, &poly), vec![0, 1, 3]);

    // Closed GeoJSON ring gives identical match.
    let closed = [poly[0], poly[1], poly[2], poly[3], poly[0]];
    assert_eq!(s.within_polygon(&g, &m, &closed), vec![0, 1, 3]);

    // Antimeridian polygon matches edge 4 cleanly.
    let seam = [
        [179.9995, -0.001],
        [-179.9995, -0.001],
        [-179.9995, 0.001],
        [179.9995, 0.001],
        [179.9995, -0.001],
    ];
    assert!(validate_polygon(&seam).is_ok());
    assert_eq!(s.within_polygon(&g, &m, &seam), vec![4]);

    // Validation bounds: too few, too many, degenerate area, >25 km span, >100 km^2 area.
    assert!(validate_polygon(&[[0.0, 0.0], [0.001, 0.0]]).is_err());
    assert!(validate_polygon(&[[0.0, 0.0], [0.001, 0.0], [0.0, 0.0]]).is_err());
    assert!(validate_polygon(&[[0.0, 0.0], [0.001, 0.0], [0.002, 0.0]]).is_err());
    let too_many: Vec<[f64; 2]> = (0..65)
        .map(|i| {
            let a = std::f64::consts::TAU * i as f64 / 65.0;
            [0.001 * a.cos(), 0.001 * a.sin()]
        })
        .collect();
    assert!(validate_polygon(&too_many).is_err());
    // 30 km tall x 0.1 km wide -> exceeds 25 km bbox span cap.
    assert!(validate_polygon(&[[0.0, 0.0], [0.001, 0.0], [0.001, 0.3], [0.0, 0.3]]).is_err());
    // ~15 km x 15 km -> ~225 km^2 > 100 km^2 area cap.
    assert!(validate_polygon(&[[0.0, 0.0], [0.15, 0.0], [0.15, 0.15], [0.0, 0.15]]).is_err());
}

#[test]
fn hard_exclusions_block_turn_table_cch_shortcuts_and_match_dijkstra() {
    use sidewinder_core::hierarchy::{Junctions, OrderParams, TurnTable, junction_hierarchy, junction_order, turn_table};
    use std::sync::OnceLock;

    // Two islands linked by a primary bridge (edge 2: node 1 -> 2) and a longer detour (edges 3..5).
    let mut n = Network::new(&[
        [0, 0],        // 0
        [10000, 0],    // 1
        [20000, 0],    // 2
        [30000, 0],    // 3
        [10000, 5000], // 4
        [20000, 5000], // 5
    ]);
    n.edge(0, 1); // 0
    n.edge(2, 3); // 1
    n.edge(1, 2); // 2 (direct bridge)
    n.edge(1, 4); // 3 (detour)
    n.edge(4, 5); // 4 (detour)
    n.edge(5, 2); // 5 (detour)
    let g = n.build();

    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 2,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
    let down = Arc::new(h.down());
    let p = plain();
    let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();
    let tc = turn_table::customize(&g, &h, &down, &tp);
    let tt = Arc::new(TurnTable::from_customized(h, down, Arc::new(OnceLock::new()), tc));

    let base = Metric::cached(&g, p).with_turn_table(Some(tt));
    let (a, b) = (at(&g, 0, 0.2), at(&g, 1, 0.8));

    // Unblocked route uses TT-CCH and takes bridge edge 2.
    let mut search = Search::new(&g);
    let unblocked = search.route(&g, &base, &a, &b).unwrap();
    assert_eq!(search.last_turn_table, turn_table::Outcome::Used);
    assert!(unblocked.des.iter().any(|de| de >> 1 == 2));

    // Hard-block bridge edge 2: TT-CCH MUST be bypassed, route detours via 3,4,5 and matches Dijkstra.
    let detour_m = base.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![2])));
    assert!(detour_m.is_blocked(2));
    assert!(!detour_m.usable(4) && !detour_m.usable(5));
    let detoured = search.route(&g, &detour_m, &a, &b).unwrap();
    assert_eq!(search.last_turn_table, turn_table::Outcome::Ineligible);
    assert!(!detoured.des.iter().any(|de| de >> 1 == 2));
    assert!(detoured.des.iter().any(|de| de >> 1 == 4));
    close(
        f64::from(detoured.weight),
        dijkstra(&g, &detour_m, &a, &b).unwrap(),
        "hard detour matches dijkstra",
    );

    // Hard-block both bridge edge 2 and detour edge 4: disconnected -> None.
    let cut_m = base.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![2, 4])));
    assert!(search.route(&g, &cut_m, &a, &b).is_none());
    assert_eq!(search.last_turn_table, turn_table::Outcome::Ineligible);
    assert!(dijkstra(&g, &cut_m, &a, &b).is_none());
}

#[test]
fn heading_snap_distinguishes_divided_oneways_and_two_way_directions() {
    use sidewinder_core::snap::{HeadingFilter, angular_diff_deg, segment_bearing};

    // Divided north/south boulevard with separate one-way carriageways 20 m apart,
    // plus a loop connector at the north end so routing can circulate.
    let mut nodes = vec![[1000, 0], [1000, 10000], [-1000, 10000], [-1000, 0]];
    // Add enough edges to exceed MIN_NETWORK_EDGES (200) so snapping keeps them.
    for k in 0..210 {
        nodes.push([1000 + (k + 1) * 100, 10000]);
    }
    let mut n = Network::new(&nodes);
    let nb = n.edge(0, 1); // edge 0: northbound only (bearing ~0)
    nb.way.flags = graph::W_BIKE | graph::W_BIKE_FWD; // forward only
    nb.way.foot = 0; // no pushing against traffic
    let sb = n.edge(2, 3); // edge 1: southbound only (bearing ~180)
    sb.way.flags = graph::W_BIKE | graph::W_BIKE_FWD; // forward only (2 -> 3)
    sb.way.foot = 0; // no pushing against traffic
    n.edge(1, 2); // edge 2: north connector
    n.edge(3, 0); // edge 3: south connector
    for k in 0..209 {
        n.edge(4 + k, 5 + k);
    }
    n.edge(1, 4);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let s = Snapper::new(&g);

    assert!(angular_diff_deg(segment_bearing(&g, 0, 0).unwrap(), 0.0) < 1.0);
    assert!(angular_diff_deg(segment_bearing(&g, 2, 0).unwrap(), 180.0) < 1.0);

    let mid = [0.0, 0.0005];
    let north = s
        .snap_with_heading(&g, &m, mid, 50.0, Some(HeadingFilter { heading: 0.0, tolerance: 45.0 }))
        .unwrap();
    assert_eq!(north.edge, 0);
    assert_eq!(north.dir, Some(0));

    let south = s
        .snap_with_heading(
            &g,
            &m,
            mid,
            50.0,
            Some(HeadingFilter {
                heading: 180.0,
                tolerance: 45.0,
            }),
        )
        .unwrap();
    assert_eq!(south.edge, 1);
    assert_eq!(south.dir, Some(0));

    // Perpendicular heading (east = 90 deg) with 45 deg tolerance matches neither carriageway.
    assert!(
        s.snap_with_heading(
            &g,
            &m,
            mid,
            50.0,
            Some(HeadingFilter {
                heading: 90.0,
                tolerance: 45.0
            })
        )
        .is_none()
    );

    // On a two-way street (edge 2: east-west at north end, node 1 -> 2 is westbound ~270 deg),
    // heading east restricts dir to Some(1) (reverse direction 2 -> 1).
    let eb = s
        .snap_with_heading(
            &g,
            &m,
            [0.0, 0.001],
            20.0,
            Some(HeadingFilter {
                heading: 90.0,
                tolerance: 45.0,
            }),
        )
        .unwrap();
    assert_eq!(eb.edge, 2);
    assert_eq!(eb.dir, Some(1));
}
