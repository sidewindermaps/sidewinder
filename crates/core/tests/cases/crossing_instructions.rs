use crate::support::{Network, at, close, plain};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph::{Graph, W2_CROSSING};
use sidewinder_core::instructions::{CONTINUE_ON_STREET, FINISH, TURN_LEFT, TURN_RIGHT, instructions};
use sidewinder_core::kinds::RoadClass;
use sidewinder_core::route::{Route, assemble};
use sidewinder_core::search::Found;

// Reforma's pattern: approach, sideways island link, crosswalk split at
// carriageways/kerbs, sideways island link, another crosswalk, then a real turn.
fn reforma(long: bool, different_road: bool) -> Graph {
    let mut n = Network::new(&[
        [-5000, 0],
        [0, 0],
        [0, -2000],
        [800, -2000],
        [800, -3000],
        [800, -4000],
        [1400, -4000],
        [1400, -6000],
        [5000, -6000],
        [-5000, -3000],
        [5000, -3000],
    ]);
    for a in 0..8 {
        let w = &mut n.edge(a, a + 1).way;
        if (1..=6).contains(&a) {
            w.road_class = RoadClass::Footway as u8;
            if [3, 4, 6].contains(&a) {
                w.flags2 |= W2_CROSSING;
            }
        } else {
            w.name = 1;
        }
    }
    // The named road is crossed at two mapped carriageways.
    n.edge(9, 4).way.name = 1;
    n.edge(4, 10).way.name = 1;
    if different_road {
        n.streets[7].way.name = 2;
    }
    if long {
        // Its short end-to-end chord must not hide a long mapped footway.
        n.streets[1].shape.insert(1, [10000, -1000]);
    }
    // Every bend is a choice, as it is among the island sidewalks in OSM.
    for k in 1..8 {
        let p = n.nodes[k];
        let prev = n.nodes[k - 1];
        let end = n.nodes.len() as u32;
        n.nodes.push([p[0] * 2 - prev[0], p[1] * 2 - prev[1]]);
        n.flags.push(0);
        n.edge(k as u32, end).way.road_class = RoadClass::Footway as u8;
    }
    let mut g = n.build();
    g.str_bytes = b"Avenida Paseo de la ReformaOther Road";
    g.str_offsets = &[0, 0, 27, 37];
    g
}

fn route(g: &Graph, m: &Metric) -> Route {
    assemble(
        g,
        m,
        &Found {
            sides: Vec::new(),
            weight: 0.0,
            des: (0..8).map(|e| e * 2).collect(),
            same_edge: false,
            settled: 0,
        },
        &at(g, 0, 0.5),
        &at(g, 7, 0.5),
    )
}

#[test]
fn reforma_is_one_crossing_with_the_exit_turn_kept() {
    let g = reforma(false, false);
    let m = Metric::cached(&g, plain());
    let r = route(&g, &m);
    let steps = instructions(&g, &m, &r);
    assert_eq!(
        steps.iter().map(|s| s.sign).collect::<Vec<_>>(),
        [CONTINUE_ON_STREET, TURN_RIGHT, TURN_LEFT, FINISH]
    );
    let s = &steps[1];
    assert!(s.crossing);
    assert_eq!(s.text(), "Cross Avenida Paseo de la Reforma");
    assert_eq!((s.from, s.to), (r.piece_first[1], r.piece_first[7]));
    close(s.distance, r.pieces[1..7].iter().map(|p| p.len).sum(), "crossing length");
    close(s.time, r.pieces[1..7].iter().map(|p| p.secs).sum(), "crossing time");
    assert!(s.distance > 60.0, "a client must show the whole crossing");
    assert_eq!(steps[2].text(), "Turn left onto Avenida Paseo de la Reforma");
    assert!(!s.via.is_empty(), "retain the old geometry anchors");
    close(steps.iter().map(|s| s.distance).sum(), r.distance, "step lengths");
    close(steps.iter().map(|s| s.time).sum(), r.time, "step times");
}

#[test]
fn long_footways_and_crossings_of_different_roads_are_not_combined() {
    for (long, different) in [(true, false), (false, true)] {
        let g = reforma(long, different);
        let m = Metric::cached(&g, plain());
        let r = route(&g, &m);
        let steps = instructions(&g, &m, &r);
        assert!(!steps.iter().any(|s| s.crossing && s.from == r.piece_first[1] && s.to == r.piece_first[7]));
        assert_eq!(steps[steps.len() - 2].sign, TURN_LEFT);
    }
}

#[test]
fn a_short_footway_turn_after_the_crosswalk_stays_separate() {
    let mut g = reforma(false, false);
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[7].road_class = RoadClass::Footway as u8;
    ways[7].name = 0;
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let m = Metric::cached(&g, plain());
    let r = route(&g, &m);
    let steps = instructions(&g, &m, &r);
    assert!(steps[1].crossing);
    assert_eq!(steps[2].sign, TURN_LEFT);
    assert_eq!(steps[2].from, r.piece_first[7]);
}

#[test]
fn merged_crossings_ignore_only_car_only_non_trunk_names() {
    use sidewinder_core::graph::{W_BIKE, W_FOOT, W3_CLOSED, W3_PRIVATE};
    // The departing named arm conflicts with Reforma unless it is car-only.
    // Also test car-only arms alone: they must not supply the crossing name.
    for only_car_name in [false, true] {
        for (class, flags, flags3, ignored) in [
            (RoadClass::Motorway, 0, W3_CLOSED, true),
            (RoadClass::Trunk, 0, W3_CLOSED, false),
            (RoadClass::Service, 0, W3_PRIVATE, false),
            (RoadClass::Residential, W_BIKE, 0, false),
            (RoadClass::Residential, W_FOOT, 0, false),
        ] {
            let mut g = reforma(false, true);
            let mut ways: Vec<_> = g.ways_iter().collect();
            ways[7].road_class = class as u8;
            ways[7].flags = flags;
            ways[7].flags3 = flags3;
            if only_car_name {
                ways[8].name = 0;
                ways[9].name = 0;
            }
            g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
            let m = Metric::cached(&g, plain());
            let r = route(&g, &m);
            let steps = instructions(&g, &m, &r);
            let merged = steps.iter().find(|s| s.crossing);
            assert_eq!(merged.is_some(), if only_car_name { !ignored } else { ignored });
            if let Some(s) = merged {
                assert_eq!(s.name, if only_car_name { "Other Road" } else { "Avenida Paseo de la Reforma" });
            }
            g.car_roads = false;
            let m = Metric::cached(&g, plain());
            let r = route(&g, &m);
            let steps = instructions(&g, &m, &r);
            assert_eq!(steps.iter().any(|s| s.crossing), only_car_name, "unmarked maps count every old arm");
        }
    }
}
