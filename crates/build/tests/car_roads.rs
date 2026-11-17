//! Car roads retained as junction arms, through the real PBF importer.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, Graph},
    kinds::N_SIGNALS,
};

fn build(p: &pbf::Pbf) -> (Graph, sidewinder_build::build::BuildStats) {
    let f = pbf::File::new(&p.blocks());
    let ex = Extract::read_on(&f.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap()
}
fn junction(tags: &[(&str, &str)], restriction: Option<&str>, signal: bool) -> pbf::Pbf {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [(1, -90.001, 38.0), (2, -90.0, 38.0), (3, -89.999, 38.0), (4, -90.0, 38.001)] {
        p.node(
            id,
            x,
            y,
            if signal && id == 2 {
                &[("highway", "traffic_signals"), ("traffic_signals", "ramp_meter")]
            } else {
                &[]
            },
        );
    }
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.way(20, &[2, 3], &[("highway", "residential")]);
    p.way(30, &[2, 4], tags);
    if let Some(kind) = restriction {
        p.relation(
            100,
            &[(1, 10, "from"), (0, 2, "via"), (1, 30, "to")],
            &[("type", "restriction"), ("restriction", kind)],
        );
    }
    p
}
fn direction(g: &Graph, id: i64) -> u32 {
    g.edge_way.iter().position(|&w| g.ways[w as usize].osm_id == id).unwrap() as u32 * 2
}
#[test]
fn only_turn_onto_a_ramp_does_not_bind_bikes_but_private_bans_bind_alleycat() {
    let (g, stats) = build(&junction(&[("highway", "motorway_link")], Some("only_right_turn"), false));
    assert_eq!(stats.restrictions.not_bike, 1);
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    assert!(m.turn(direction(&g, 10), direction(&g, 20)).is_finite());
    assert!(!m.weight(direction(&g, 30)).is_finite());
    let (g, stats) = build(&junction(&[("highway", "service"), ("access", "private")], Some("no_right_turn"), false));
    assert_eq!(stats.restrictions.not_bike, 0);
    assert_eq!(stats.restrictions.used, 1);
    let m = Metric::lazy(&g, Params::builtin("scofflaw", None).unwrap());
    assert!(m.weight(direction(&g, 30)).is_finite());
    assert!(!m.turn(direction(&g, 10), direction(&g, 30)).is_finite());
}
#[test]
fn busways_require_each_travellers_explicit_permission() {
    for (permission, bike, foot) in [
        (None, false, false),
        (Some(("bicycle", "designated")), true, false),
        (Some(("foot", "yes")), false, true),
        (Some(("access", "yes")), false, false),
        (Some(("motorcar", "yes")), false, false),
    ] {
        let mut tags = vec![("highway", "busway")];
        if let Some(p) = permission {
            tags.push(p);
        }
        let (g, _) = build(&junction(&tags, None, false));
        let w = g.ways.iter().find(|w| w.osm_id == 30);
        assert_eq!(w.is_some(), bike || foot);
        if let Some(w) = w {
            assert_eq!(w.has(graph::W_BIKE), bike);
            assert_eq!(w.has(graph::W_FOOT), foot);
            let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
            assert_eq!(m.weight(direction(&g, 30)).is_finite(), bike);
        }
    }
}
#[test]
fn ramp_meters_never_become_rider_lights() {
    let (g, _) = build(&junction(&[("highway", "motorway_link")], None, true));
    let node = g.node_osm.iter().position(|&id| id == 2).unwrap();
    assert_eq!(g.node_flags[node] & N_SIGNALS, 0);
    assert!(g.near_signals.iter().all(|&v| v == 0));
    assert!(g.cross_lights.is_empty());
    let ramps = sidewinder_core::crossings::Index::from_graph(&g).ramp_crossings(&g, &[[-90.001, 38.0], [-89.999, 38.0]], &[]);
    assert_eq!(ramps.len(), 1);
    assert!(!ramps[0].light);
    assert_eq!(ramps[0].ramp.as_ref().unwrap().road, "ramp");
}
#[test]
fn added_roads_are_closed_with_zero_priority_and_do_not_open_driveways() {
    for tags in [
        vec![("highway", "motorway")],
        vec![("highway", "residential"), ("access", "private")],
        vec![("highway", "primary"), ("motorroad", "yes")],
        vec![("highway", "residential"), ("bicycle", "no"), ("foot", "no")],
    ] {
        let (g, _) = build(&junction(&tags, None, false));
        let w = g.way_of(direction(&g, 30));
        assert!(w.has3(graph::W3_CLOSED));
        assert!(!w.has(graph::W_BIKE | graph::W_FOOT));
        assert_eq!(w.bike_priority, 0.0);
        assert_eq!(w.foot_priority, 0);
    }
    let (g, _) = build(&junction(
        &[("highway", "service"), ("service", "driveway"), ("access", "private")],
        None,
        false,
    ));
    assert!(!g.ways.iter().any(|w| w.osm_id == 30));
}

#[test]
fn dated_car_only_roads_have_no_rider_priority_or_private_escape() {
    use sidewinder_build::tags;
    let tags = [("highway", "service"), ("access", "private"), ("access:conditional", "no @ Oct")];
    let w = tags::way_info_on(&tags[..], 1, Date::parse("2026-10-18").unwrap(), &mut |_| 0).unwrap().0;
    assert!(!w.has(graph::W_BIKE | graph::W_FOOT));
    assert!(w.has3(graph::W3_CLOSED));
    assert!(!w.has3(graph::W3_PRIVATE));
    assert_eq!(w.bike_priority, 0.0);
    assert_eq!(w.foot_priority, 0);
}

#[test]
fn only_turn_onto_a_walk_only_busway_does_not_bind_any_bike_profile() {
    let (g, stats) = build(&junction(&[("highway", "busway"), ("foot", "yes")], Some("only_right_turn"), false));
    assert_eq!(stats.restrictions.not_bike, 1);
    assert!(g.turn_bans.is_empty());
    assert!(g.way_of(direction(&g, 30)).has(graph::W_FOOT));
    for model in ["safer", "direct", "explore", "scofflaw"] {
        let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
        assert!(!m.weight(direction(&g, 30)).is_finite());
        assert!(m.turn(direction(&g, 10), direction(&g, 20)).is_finite());
        // Immediate reversal may be forbidden by the model itself, but this
        // relation must never add a ban to it (or to any other bike turn).
        assert!(g.turn_bans.is_empty());
    }
}

#[test]
fn bans_between_alleycat_only_ways_survive() {
    // Castro Street relation 7453119: two pedestrian ways, bicycle=no,
    // and a no-U-turn ban. Also cover the other liberty flags from tags.rs.
    for tags in [
        vec![("highway", "pedestrian"), ("bicycle", "no")],
        vec![("highway", "footway"), ("bicycle", "no")],
        vec![("highway", "service"), ("service", "alley"), ("bicycle", "no")],
        vec![("highway", "service"), ("access", "private")],
    ] {
        let mut p = pbf::Pbf::default();
        for (id, x) in [(1, -90.001), (2, -90.0), (3, -89.999)] {
            p.node(id, x, 38.0, &[]);
        }
        p.way(10, &[1, 2], &tags);
        p.way(20, &[2, 3], &tags);
        p.relation(
            7453119,
            &[(1, 10, "from"), (0, 2, "via"), (1, 20, "to")],
            &[("type", "restriction"), ("restriction", "no_u_turn")],
        );
        let (g, stats) = build(&p);
        assert_eq!(stats.restrictions.not_bike, 0);
        assert_eq!(stats.restrictions.used, 1);
        for model in ["safer", "direct", "explore", "scofflaw"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            for id in [10, 20] {
                assert!(!g.way_of(direction(&g, id)).has(graph::W_BIKE));
                assert_eq!(m.weight(direction(&g, id)).is_finite(), model == "scofflaw");
            }
            assert!(!m.turn(direction(&g, 10), direction(&g, 20)).is_finite());
        }
    }
}

#[test]
fn unmarked_english_map_keeps_the_old_median_crossing_price() {
    let mut p = pbf::Pbf::default();
    for (i, (x, y)) in [
        (-0.102, 51.5),
        (-0.1004, 51.5),
        (-0.1002, 51.5),
        (-0.1000, 51.5),
        (-0.098, 51.5),
        (-0.1004, 51.501),
        (-0.1004, 51.499),
        (-0.1000, 51.499),
        (-0.1000, 51.501),
        (-0.1002, 51.502),
    ]
    .iter()
    .enumerate()
    {
        p.node(i as i64 + 1, *x, *y, &[]);
    }
    for (id, nodes, tags) in [
        (10, vec![1, 2], vec![("highway", "residential")]),
        (20, vec![2, 3, 4], vec![("highway", "primary")]),
        (30, vec![4, 5], vec![("highway", "residential")]),
        (40, vec![6, 2, 7], vec![("highway", "primary"), ("oneway", "yes")]),
        (50, vec![8, 4, 9], vec![("highway", "primary"), ("oneway", "yes")]),
        (
            60,
            vec![3, 10],
            vec![("highway", "primary"), ("designation", "public_footpath"), ("foot", "no")],
        ),
    ] {
        p.way(id, &nodes, &tags);
    }
    // Keep the component above the production snapper's island cutoff.
    for i in 0..205 {
        p.node(1000 + i, -0.102 - (i as f64 + 1.0) * 0.0001, 51.5, &[]);
        p.way(1000 + i, &[if i == 0 { 1 } else { 999 + i }, 1000 + i], &[("highway", "residential")]);
    }
    let (mut g, _) = build(&p);
    assert!(g.car_roads);
    assert_eq!(sidewinder_core::coverage::elevation_cells(&g).values().sum::<u64>(), 214);
    assert!(!sidewinder_core::elevation_holes::squares(&g).iter().any(|s| s.fails(2.2)));
    assert!(g.ways.iter().find(|w| w.osm_id == 60).unwrap().is_car_only_non_trunk());
    let incoming = direction(&g, 10);
    let outgoing = direction(&g, 20);
    let params = Params::builtin("safer", None).unwrap();
    assert_eq!(Metric::lazy(&g, params.clone()).turn(incoming, outgoing), 125.0);
    let marked_stamp = sidewinder_core::landmarks::stamp_of(&g);
    // An old importer keeps exactly these ways, but writes no capability marker.
    g.car_roads = false;
    g.meta = b"{}";
    let path = std::env::temp_dir().join(format!("sidewinder-old-car-roads-{}.byway", std::process::id()));
    graph::save(&g, &path).unwrap();
    let old = graph::load(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(!old.car_roads);
    assert_eq!(sidewinder_core::coverage::elevation_cells(&old).values().sum::<u64>(), 215);
    let squares = sidewinder_core::elevation_holes::squares(&old);
    assert!(squares.iter().any(|s| s.fails(2.2)));
    assert!(squares.iter().all(|s| s.car_km == 0.0));
    let m = Metric::lazy(&old, params);
    assert_eq!(m.turn(incoming, outgoing), 45.0);
    let snapper = sidewinder_core::snap::Snapper::new(&old);
    let src = snapper.snap(&old, &m, [-0.101, 51.5], 200.0).unwrap();
    let dst = snapper.snap(&old, &m, [-0.099, 51.5], 200.0).unwrap();
    let route = sidewinder_core::search::Search::new(&old).route(&old, &m, &src, &dst).unwrap();
    assert!((route.weight - 401.5319).abs() < 0.001, "{}", route.weight);
    assert_eq!(sidewinder_core::landmarks::stamp_of(&old), marked_stamp);
}

#[test]
fn closed_ramps_retain_explicit_motor_direction_without_opening_to_riders() {
    for (value, flag) in [("yes", graph::W3_WRONG_BWD), ("-1", graph::W3_WRONG_FWD), ("no", 0)] {
        let (g, _) = build(&junction(&[("highway", "motorway_link"), ("oneway", value)], None, false));
        let de = direction(&g, 30);
        let w = g.way_of(de);
        assert_eq!(w.flags3 & (graph::W3_WRONG_FWD | graph::W3_WRONG_BWD), flag);
        assert!(!w.has(graph::W_BIKE | graph::W_FOOT));
        assert!(!sidewinder_core::cost::alleycat_opens_way(w));
        assert_eq!(w.level, sidewinder_core::kinds::BUSY);
        for model in ["safer", "explore", "direct", "walk-chill", "walk-direct", "walk-explore", "scofflaw"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            assert!(!m.weight(de).is_finite());
            assert!(!m.weight(de ^ 1).is_finite());
        }
    }
}

#[test]
fn motor_bits_never_reach_rider_access_or_liberties() {
    for extra in [
        vec![("bicycle", "yes"), ("oneway:bicycle", "no"), ("access", "no")],
        vec![("bicycle", "dismount")],
        vec![("foot", "yes")],
        vec![("bicycle", "yes"), ("oneway:bicycle", "no")],
    ] {
        let mut values = vec![("highway", "motorway_link"), ("oneway", "yes")];
        values.extend(extra);
        let (g, _) = build(&junction(&values, None, false));
        let de = direction(&g, 30);
        let w = g.way_of(de);
        assert_eq!(w.flags3 & (graph::W3_WRONG_FWD | graph::W3_WRONG_BWD), 0, "{values:?}");
        assert!(!sidewinder_core::cost::alleycat_opens_way(w));
        if values.contains(&("oneway:bicycle", "no")) {
            for d in [de, de ^ 1] {
                assert!(
                    !sidewinder_core::cost::liberties(&g, d).any(|l| l == sidewinder_core::cost::Liberty::WrongWay),
                    "{values:?}"
                );
            }
        }
    }
}
