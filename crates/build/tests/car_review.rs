//! #91 round-two regressions through real encoded PBF input.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use sidewinder_build::osm::Extract;
use sidewinder_core::{graph::Graph, kinds::N_BLOCKS_CAR};
fn build(p: &pbf::Pbf) -> Graph {
    let file = pbf::File::new(&p.blocks());
    let ex = Extract::read(&file.0, &std::env::temp_dir()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}
fn roads(tags: &[(&str, &str)]) -> pbf::Pbf {
    let mut p = pbf::Pbf::default();
    p.node(1, -90., 38., &[]);
    p.node(2, -89.999, 38., tags);
    p.node(3, -89.998, 38., &[]);
    p.node(4, -89.999, 38.001, &[]);
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.way(20, &[2, 3], &[("highway", "residential")]);
    p.way(30, &[2, 4], &[("highway", "residential"), ("oneway", "yes")]);
    p
}
#[test]
fn gates_obey_their_own_car_access_hierarchy() {
    for tags in [
        vec![("barrier", "gate"), ("motor_vehicle", "bus")],
        vec![("barrier", "gate"), ("vehicle", "no")],
    ] {
        let g = build(&roads(&tags));
        let v = g.node_osm.iter().position(|&n| n == 2).unwrap();
        assert_ne!(g.node_flags[v] & u32::from(N_BLOCKS_CAR), 0, "{tags:?}");
    }
}
#[test]
fn car_exemptions_and_vehicle_kind_and_plain_beside_conditional() {
    for (tags, expected) in [
        (vec![("restriction", "no_left_turn"), ("except", "vehicle")], 0),
        (vec![("restriction", "no_left_turn"), ("except", "motor_vehicle")], 0),
        (vec![("restriction:vehicle", "no_left_turn")], 1),
        (vec![("restriction", "no_left_turn"), ("restriction:conditional", "no_right_turn @ (Mo-Fr)")], 1),
    ] {
        let mut p = roads(&[]);
        let mut rt = vec![("type", "restriction")];
        rt.extend(tags);
        p.relation(100, &[(1, 10, "from"), (0, 2, "via"), (1, 20, "to")], &rt);
        assert_eq!(build(&p).car_turn_bans.len(), expected, "{rt:?}");
    }
}
#[test]
fn only_turn_bans_do_not_store_closed_departures() {
    let mut p = roads(&[]);
    // Way 30 leaves the via node, so its reverse cannot be banned there.
    p.relation(
        100,
        &[(1, 10, "from"), (0, 2, "via"), (1, 20, "to")],
        &[("type", "restriction"), ("restriction", "only_right_turn")],
    );
    let g = build(&p);
    for &[a, b] in g.car_turn_bans {
        for de in [a, b] {
            let c = g.car_ways[g.edge_way[(de / 2) as usize] as usize];
            assert!(if de & 1 == 0 { c.fwd > 0 } else { c.bwd > 0 });
        }
    }
    // Reverse the from way's allowed direction: no car can arrive on it.
    let mut p = roads(&[]);
    p.relation(
        100,
        &[(1, 30, "from"), (0, 2, "via"), (1, 20, "to")],
        &[("type", "restriction"), ("restriction", "no_left_turn")],
    );
    assert!(build(&p).car_turn_bans.is_empty());
}
#[test]
fn geometry_exit_has_a_route_location_without_a_new_junction() {
    let mut p = pbf::Pbf::default();
    for id in 1..=3 {
        p.node(
            id,
            -90. + id as f64 * 0.001,
            38.,
            if id == 2 { &[("highway", "motorway_junction"), ("ref", "7")] } else { &[] },
        );
    }
    p.way(10, &[1, 2, 3], &[("highway", "residential")]);
    let g = build(&p);
    assert_eq!(g.n_nodes(), 2);
    assert_eq!(g.car_exits.len(), 1);
    let e = &g.car_exits[0];
    assert_eq!(std::mem::size_of_val(e), 24);
    assert_eq!(e.point, 1);
    assert_eq!(g.edge_points(e.location as usize)[e.point as usize], [-899980000, 380000000]);
    let out = std::env::temp_dir().join(format!("car-exit-points-{}.swmap", std::process::id()));
    sidewinder_core::graph::save(&g, &out).unwrap();
    let loaded = sidewinder_core::graph::load(&out).unwrap();
    assert_eq!(bytemuck::cast_slice::<_, u8>(g.car_exits), bytemuck::cast_slice::<_, u8>(loaded.car_exits));
    std::fs::remove_file(out).unwrap();
}
#[test]
fn exits_on_discarded_runs_are_skipped_and_counted_before_sizing() {
    for retained_exit in [false, true] {
        let mut p = pbf::Pbf::default();
        for id in 1..=4 {
            let tags: &[(&str, &str)] = if id == 4 || (id == 2 && retained_exit) {
                &[("highway", "motorway_junction"), ("ref", "7")]
            } else {
                &[]
            };
            p.node(id, -90. + id as f64 * 0.001, 38., tags);
        }
        p.way(10, &[1, 2, 3], &[("highway", "residential")]);
        // Both neighbours of exit 4 are absent. Its singleton run is discarded.
        p.way(20, &[98, 4, 99], &[("highway", "motorway_link")]);
        let file = pbf::File::new(&p.blocks());
        let ex = Extract::read(&file.0, &std::env::temp_dir()).unwrap();
        let out = std::env::temp_dir().join(format!("car-cut-exits-{}-{retained_exit}.byway", std::process::id()));
        let (g, stats) = sidewinder_build::build::build_file(ex, None, serde_json::json!({}), &out).unwrap();
        assert_eq!(stats.car_exits_skipped, 1);
        assert_eq!(g.n_edges(), 1);
        assert_eq!(g.car_exits.len(), usize::from(retained_exit));
        if retained_exit {
            assert_eq!(g.car_exits[0].node, 2);
            assert_eq!(g.car_exits[0].point, 1);
            assert_eq!(g.edge_points(g.car_exits[0].location as usize)[1], [-899980000, 380000000]);
        }
        let loaded = sidewinder_core::graph::load(&out).unwrap();
        assert_eq!(bytemuck::cast_slice::<_, u8>(g.car_exits), bytemuck::cast_slice::<_, u8>(loaded.car_exits));
        std::fs::remove_file(out).unwrap();
    }
}
fn via_roads(tags: &[(&str, &str)]) -> pbf::Pbf {
    let mut p = pbf::Pbf::default();
    for id in 1..=5 {
        p.node(id, -90. + id as f64 * 0.001, 38., &[]);
    }
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.way(20, &[2, 3], &[("highway", "residential")]);
    p.way(30, &[3, 4], &[("highway", "residential")]);
    p.way(40, &[5, 3], &[("highway", "residential"), ("oneway", "yes")]);
    let mut rt = vec![("type", "restriction")];
    rt.extend_from_slice(tags);
    p.relation(100, &[(1, 10, "from"), (1, 20, "via"), (1, 30, "to")], &rt);
    p
}
#[test]
fn via_exemptions_vehicle_kind_and_plain_beside_conditional() {
    for (tags, expected) in [
        (vec![("restriction", "no_left_turn"), ("except", "vehicle")], false),
        (vec![("restriction", "no_left_turn"), ("except", "motor_vehicle")], false),
        (vec![("restriction:vehicle", "no_left_turn")], true),
        (
            vec![("restriction", "no_left_turn"), ("restriction:conditional", "no_right_turn @ (Mo-Fr)")],
            true,
        ),
    ] {
        assert_eq!(!build(&via_roads(&tags)).car_via_turns.is_empty(), expected, "{tags:?}");
    }
}
#[test]
fn via_rows_only_reference_drivable_directions() {
    let g = build(&via_roads(&[("restriction", "only_right_turn")]));
    assert!(!g.car_via_turns.is_empty());
    for &[state, de, to] in g.car_via_turns {
        for state in [state, de, to] {
            if state == sidewinder_core::graph::NONE {
                continue;
            }
            let de = if (state as usize) < g.n_edges() * 2 {
                state
            } else {
                g.car_via_states[state as usize - g.n_edges() * 2]
            };
            let c = g.car_ways[g.edge_way[(de / 2) as usize] as usize];
            assert!(if de & 1 == 0 { c.fwd > 0 } else { c.bwd > 0 }, "closed direction {de}");
        }
    }
}
