use crate::support::{Network, at, close, plain};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::kinds::RoadClass;
use sidewinder_core::snap::{MIN_NETWORK_EDGES, SnapKind, Snapper};

#[test]
fn snapping_respects_profile_access_and_preventions() {
    let mut nodes: Vec<_> = (0..=MIN_NETWORK_EDGES as i32).map(|v| [0, v * 1000]).collect();
    nodes.extend((0..9).map(|v| [10000, v * 1000]));
    let mut n = Network::new(&nodes);
    for v in 0..MIN_NETWORK_EDGES {
        n.edge(v, v + 1);
    }
    for v in 0..9 {
        let s = n.edge(v, MIN_NETWORK_EDGES + 1 + v);
        match v {
            0 => s.way.foot = 0,
            1 => {
                s.way.flags = 0;
                s.way.flags3 = graph::W3_FOOTWAY;
            }
            2 => s.way.road_class = RoadClass::Steps as u8,
            3 => s.way.max_width = 8,
            4 => s.way.flags |= graph::W_TUNNEL,
            5 => s.way.flags |= graph::W_FERRY,
            6 => s.way.road_class = RoadClass::Trunk as u8,
            7 => s.way.road_class = RoadClass::Motorway as u8,
            _ => {}
        }
    }
    let g = n.build();
    let snapper = Snapper::new(&g);
    let bike = Metric::lazy(&g, plain());
    let alleycat = Metric::lazy(&g, Params::builtin("scofflaw", None).unwrap());
    let cargo = Metric::lazy(&g, Params::for_request("bike", "calm", false, true, "any", false, false).unwrap());
    let foot = Metric::lazy(&g, Params::for_request("foot", "direct", false, false, "any", false, false).unwrap());
    let accessible = Metric::lazy(&g, Params::for_request("foot", "direct", false, false, "any", true, false).unwrap());
    for (m, allowed) in [
        (&bike, [true, false, true, true, false, false, false, false, true]),
        (&alleycat, [true, false, true, true, false, false, false, false, true]),
        (&cargo, [true, false, true, true, false, false, false, false, true]),
        (&foot, [false, true, true, true, false, false, false, false, true]),
        (&accessible, [false, true, true, true, false, false, false, false, true]),
    ] {
        for (v, yes) in allowed.into_iter().enumerate() {
            let e = MIN_NETWORK_EDGES + v as u32;
            let p = at(&g, e, 0.5);
            let found = snapper.snap(&g, m, p.point, 2.0);
            assert_eq!(
                found.is_some(),
                yes,
                "branch {v}, foot={}, cargo={}, step_free={}",
                m.p.foot,
                m.p.cargo,
                m.p.step_free
            );
            if let Some(found) = found {
                assert_eq!(found.edge, e);
            }
            let kind = if g.way_of(e * 2).rc().is_path() { SnapKind::Path } else { SnapKind::Street };
            assert_eq!(snapper.snap_kind(&g, m, p.point, 2.0, Some(kind)).is_some(), yes);
        }
    }
    // These rider settings currently penalize steps and narrow ways; they
    // do not forbid them. Snapping should preserve that existing policy.
    for e in [MIN_NETWORK_EDGES + 2, MIN_NETWORK_EDGES + 3] {
        assert!(cargo.weight(e * 2) > bike.weight(e * 2));
        assert!(accessible.weight(e * 2) > foot.weight(e * 2));
    }
    // If the nearest street is unusable, keep looking within the radius.
    let p = at(&g, MIN_NETWORK_EDGES + 1, 0.5);
    let found = snapper.snap(&g, &bike, p.point, 20.0).unwrap();
    assert_ne!(found.edge, p.edge);
    assert!(bike.usable(found.edge * 2) || bike.usable(found.edge * 2 + 1));
}

#[test]
fn island_threshold_is_separate_for_bikes_and_walkers() {
    let nodes: Vec<_> = (0..=MIN_NETWORK_EDGES as i32).map(|v| [v * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for v in 0..MIN_NETWORK_EDGES {
        n.edge(v, v + 1);
    }
    // One foot-only end stretch leaves the bike network just below the
    // threshold, while walking has exactly enough connected stretches.
    n.streets.last_mut().unwrap().way.flags = 0;
    let g = n.build();
    let snapper = Snapper::new(&g);
    let p = at(&g, 0, 0.5);
    let bike = Metric::lazy(&g, plain());
    let foot = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
    assert!(snapper.on_island(0, false));
    assert!(!snapper.on_island(0, true));
    assert!(snapper.snap(&g, &bike, p.point, 2.0).is_none());
    assert!(snapper.snap_kind(&g, &bike, p.point, 2.0, Some(SnapKind::Street)).is_none());
    assert_eq!(snapper.snap(&g, &foot, p.point, 2.0).unwrap().edge, 0);
}

#[test]
fn a_closed_gate_cuts_off_an_island() {
    // A long street, then a gate closed to walkers and two stretches beyond it
    // (Balboa Park's private footway 121747833): walks never snap past the gate.
    let last = MIN_NETWORK_EDGES as i32 + 2;
    let nodes: Vec<_> = (0..=last).map(|v| [v * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for v in 0..last as u32 {
        n.edge(v, v + 1);
    }
    let mut g = n.build();
    let mut flags = vec![0u32; g.n_nodes()];
    flags[MIN_NETWORK_EDGES as usize] = u32::from(sidewinder_core::kinds::N_BLOCKS_FOOT);
    g.node_flags = Box::leak(flags.into_boxed_slice());
    let snapper = Snapper::new(&g);
    let beyond = MIN_NETWORK_EDGES;
    assert!(snapper.on_island(beyond, true) && !snapper.on_island(beyond, false));
    assert!(!snapper.on_island(0, true) && !snapper.on_island(MIN_NETWORK_EDGES - 1, true));
    let foot = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
    let p = at(&g, beyond, 0.5);
    assert_eq!(snapper.snap(&g, &foot, p.point, 20.0).unwrap().edge, MIN_NETWORK_EDGES - 1);
}

#[test]
fn snapping_curves_keeps_the_segment_fraction_and_radius() {
    let nodes: Vec<_> = (0..=MIN_NETWORK_EDGES as i32).map(|v| [v * 4000, 0]).collect();
    let mut n = Network::new(&nodes);
    for v in 0..MIN_NETWORK_EDGES {
        n.edge(v, v + 1);
    }
    // Repeated points and unequal segment lengths exercise projection and
    // distance-based fractions, rather than a fraction of the vertex count.
    n.streets[0].shape = vec![[0, 0], [0, 0], [1000, 1000], [3000, 1000], [4000, 0]];
    let g = n.build();
    let snapper = Snapper::new(&g);
    let m = Metric::lazy(&g, plain());
    for f in [0.1, 0.35, 0.5, 0.75, 0.95] {
        let want = at(&g, 0, f);
        let found = snapper.snap(&g, &m, want.point, 1.0).unwrap();
        assert_eq!((found.edge, found.seg), (want.edge, want.seg));
        close(found.frac, want.frac, "snap fraction");
        assert!(graph::haversine(found.point, want.point) < 0.001);
    }
    let p = [0.0002, 0.00013]; // three metres north of the flat middle segment
    assert!(snapper.snap(&g, &m, p, 2.0).is_none());
    let found = snapper.snap(&g, &m, p, 4.0).unwrap();
    assert_eq!((found.edge, found.seg), (0, 2));
    assert!((3.0..4.0).contains(&found.dist_m));
}

/// A point in a courtyard whose way to the street is a gate closed to bikes
/// snaps, by bike, to the street a few metres away instead of the courtyard
/// path, which only the long way round reaches (Moscow, Pyatnitskaya). On
/// foot, or with the gate open, it stays in the courtyard.
#[test]
fn a_point_behind_a_gate_closed_to_bikes_snaps_to_the_street() {
    use sidewinder_core::kinds::N_BLOCKS_BIKE;
    let build = |gate: bool| {
        // The street, east-west, about 11 m between junctions.
        let mut nodes: Vec<[i32; 2]> = (0..=MIN_NETWORK_EDGES as i32).map(|v| [v * 1000, 0]).collect();
        let street_end = MIN_NETWORK_EDGES;
        // The gate 3 m north of junction 20, the courtyard path beyond it.
        let gate_node = nodes.len() as u32;
        nodes.push([20_000, 300]);
        let yard = nodes.len() as u32;
        nodes.push([20_000, 1500]);
        nodes.push([21_000, 1500]);
        // The far way out: a long path round the block back to the street's end.
        let first_far = nodes.len() as u32;
        for k in 1..=60 {
            nodes.push([21_000 + k * 1000, 1500 + (k % 2) * 100]);
        }
        let mut n = Network::new(&nodes);
        for v in 0..street_end {
            n.edge(v, v + 1);
        }
        n.edge(20, gate_node);
        n.edge(gate_node, yard);
        n.edge(yard, yard + 1);
        n.edge(yard + 1, first_far);
        for k in 0..59 {
            n.edge(first_far + k, first_far + k + 1);
        }
        n.edge(first_far + 59, street_end);
        for edge in &mut n.streets[MIN_NETWORK_EDGES as usize + 1..] {
            edge.way.road_class = RoadClass::Path as u8;
        }
        if gate {
            n.flags[gate_node as usize] = N_BLOCKS_BIKE;
        }
        (n.build(), yard)
    };
    // Half a metre from the courtyard path, 8 m from the street.
    let point = [sidewinder_core::geo::to_deg(20_050), sidewinder_core::geo::to_deg(700)];
    for gate in [true, false] {
        let (g, yard) = build(gate);
        let snapper = Snapper::new(&g);
        let bike = Metric::lazy(&g, plain());
        let foot = Metric::lazy(&g, Params::for_request("foot", "direct", false, false, "any", false, false).unwrap());
        let on = |m: &Metric| {
            let s = snapper.snap(&g, m, point, 500.0).unwrap();
            let (a, b) = (g.edge_from[s.edge as usize], g.edge_to[s.edge as usize]);
            a == yard || b == yard
        };
        assert_eq!(on(&bike), !gate, "by bike, gate {gate}");
        assert!(on(&foot), "on foot, gate {gate}");
        // Selecting the path cannot promise a point that /route would move
        // back onto the street because of the closed gate.
        assert_eq!(snapper.snap_kind(&g, &bike, point, 20.0, Some(SnapKind::Path)).is_some(), !gate);
        assert!(snapper.snap_kind(&g, &foot, point, 20.0, Some(SnapKind::Path)).is_some());
    }
}

#[test]
fn map_kinds_select_parallel_ways_and_accept_tracks_as_either_kind() {
    let kinds = [
        RoadClass::Cycleway,
        RoadClass::Footway,
        RoadClass::Path,
        RoadClass::Pedestrian,
        RoadClass::Steps,
        RoadClass::Bridleway,
        RoadClass::Platform,
        RoadClass::Corridor,
    ];
    for rc in kinds {
        assert!(SnapKind::Path.matches(rc), "{rc:?}");
        assert!(!SnapKind::Street.matches(rc), "{rc:?}");
    }
    for rc in [RoadClass::Residential, RoadClass::LivingStreet, RoadClass::Service] {
        assert!(SnapKind::Street.matches(rc), "{rc:?}");
        assert!(!SnapKind::Path.matches(rc), "{rc:?}");
    }
    let count = MIN_NETWORK_EDGES;
    let mut nodes: Vec<_> = (0..=count as i32).map(|x| [x * 1000, 0]).collect();
    nodes.extend((0..=count as i32).map(|x| [x * 1000, 800]));
    let mut n = Network::new(&nodes);
    for i in 0..count {
        n.edge(i, i + 1);
        n.edge(count + 1 + i, count + 2 + i).way.road_class = RoadClass::Cycleway as u8;
    }
    n.streets[100].way.road_class = RoadClass::Track as u8;
    n.edge(0, count + 1);
    let g = n.build();
    let snapper = Snapper::new(&g);
    let m = Metric::lazy(&g, plain());
    let point = [0.00505, 0.0001];
    let plain_snap = snapper.snap(&g, &m, point, 20.0).unwrap();
    assert_eq!(g.way_of(plain_snap.edge * 2).rc(), RoadClass::Cycleway);
    for kind in [SnapKind::Street, SnapKind::Path] {
        let snapped = snapper.snap_kind(&g, &m, point, 20.0, Some(kind)).unwrap();
        assert!(kind.matches(g.way_of(snapped.edge * 2).rc()));
        let routed = snapper.snap(&g, &m, snapped.point, sidewinder_core::plan::SNAP_M).unwrap();
        assert_eq!(routed.edge, snapped.edge);
        assert!(graph::haversine(routed.point, snapped.point) < 0.001);
    }
    assert!(snapper.snap_kind(&g, &m, point, 5.0, Some(SnapKind::Street)).is_none());
    // OMT shows a track as a road; a bicycle=designated overlay shows the
    // same way as a bike trail. Both hints must resolve onto that track.
    for kind in [SnapKind::Street, SnapKind::Path] {
        let snapped = snapper.snap_kind(&g, &m, [0.00505, 0.0], 5.0, Some(kind)).unwrap();
        assert_eq!(g.way_of(snapped.edge * 2).rc(), RoadClass::Track);
    }
}

#[test]
fn a_preferred_stretch_wins_within_its_reach_and_stays_put_for_routing() {
    // A street and, nearer the point, a path beside it: a trip to an
    // address on the street ends on the street when it's preferred.
    let count = MIN_NETWORK_EDGES;
    let mut nodes: Vec<_> = (0..=count as i32).map(|x| [x * 1000, 0]).collect();
    nodes.extend((0..=count as i32).map(|x| [x * 1000, 800]));
    let mut n = Network::new(&nodes);
    for i in 0..count {
        n.edge(i, i + 1);
        n.edge(count + 1 + i, count + 2 + i).way.road_class = RoadClass::Cycleway as u8;
    }
    n.edge(0, count + 1);
    let g = n.build();
    let snapper = Snapper::new(&g);
    let m = Metric::lazy(&g, plain());
    let point = [0.00505, 0.0001];
    let street = |e: u32| g.way_of(e * 2).rc() != RoadClass::Cycleway;
    let (s, preferred) = snapper.snap_preferring(&g, &m, point, 500.0, 150.0, &street).unwrap();
    assert!(preferred && street(s.edge));
    let routed = snapper.snap(&g, &m, s.point, sidewinder_core::plan::SNAP_M).unwrap();
    assert!(graph::haversine(routed.point, s.point) < 0.001);
    // Out of the preference's reach: the ordinary snap, the nearer path.
    let (s, preferred) = snapper.snap_preferring(&g, &m, point, 500.0, 5.0, &street).unwrap();
    assert!(!preferred && !street(s.edge));
    // Nothing preferred anywhere: the ordinary snap.
    let (s, preferred) = snapper.snap_preferring(&g, &m, point, 500.0, 150.0, &|_| false).unwrap();
    assert!(!preferred && !street(s.edge));
    assert!(snapper.snap_preferring(&g, &m, [1.0, 1.0], 500.0, 150.0, &street).is_none());
}
