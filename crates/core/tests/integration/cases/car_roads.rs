use super::support::Network;
use sidewinder_core::{
    cost::{Metric, Params},
    coverage, elevation_holes, graph,
    kinds::{BUSY, RoadClass},
    snap::Snapper,
};
fn closed(w: &mut graph::WayInfo) {
    w.flags = 0;
    w.flags3 = graph::W3_CLOSED;
    w.foot = 0;
    w.level = BUSY;
    w.road_class = RoadClass::Motorway as u8;
    w.bike_priority = 0.0;
}
#[test]
fn ramp_crossings_and_busy_through_junctions_have_the_existing_prices() {
    for bridge in [0, graph::W_BRIDGE] {
        for foot in [false, true] {
            for both in [false, true] {
                if foot && !both {
                    continue;
                }
                let mut n = Network::new(&[[-10000, 0], [0, 0], [10000, 0], [0, 10000], [0, -10000]]);
                for (a, b) in [(0, 1), (1, 2)] {
                    let w = &mut n.edge(a, b).way;
                    if foot {
                        w.road_class = RoadClass::Footway as u8;
                    } else {
                        w.level = BUSY;
                    }
                }
                closed(&mut n.edge(1, 3).way);
                n.streets.last_mut().unwrap().way.flags |= bridge;
                if both {
                    closed(&mut n.edge(1, 4).way);
                    n.streets.last_mut().unwrap().way.flags |= bridge;
                }
                let g = n.build();
                let p = Params::builtin(if foot { "walk-chill" } else { "safer" }, None).unwrap();
                let expected = if foot {
                    p.cross_busy
                } else if both {
                    p.through_busy
                } else {
                    0.0
                };
                let m = Metric::lazy(&g, p);
                assert_eq!(m.turn(0, 2), expected);
                assert_eq!(m.ramp_crossing_arms(0, 2).len(), if both { 2 } else { 0 });
            }
        }
    }
}

#[test]
fn car_only_squares_are_listed_but_do_not_count_or_fail_heights() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000000, 0], [20100000, 0], [40000000, 0], [40100000, 0]]);
    n.edge(0, 1).way.flags |= graph::W_FOOT;
    closed(&mut n.edge(2, 3).way);
    let w = &mut n.edge(4, 5).way;
    w.flags = 0;
    w.foot = 0;
    w.flags3 = graph::W3_PRIVATE;
    let mut g = n.build();
    g.geom_ele = Box::leak(vec![i16::MIN; g.geom.len()].into_boxed_slice());
    let (_, rows) = coverage::rider_cells(&g);
    assert_eq!(rows, vec![[0, 0, 0], [0, 40, 40]]);
    let cells = coverage::elevation_cells(&g);
    assert_eq!(cells[&(0, 0)], 2);
    assert_eq!(cells[&(0, 2)], 0);
    assert_eq!(cells[&(0, 4)], 2);
    let squares = elevation_holes::squares(&g);
    let car = squares.iter().find(|s| s.lon == 2).unwrap();
    assert!(car.car_missing_km > 1.0);
    assert_eq!(car.km, 0.0);
    assert!(!car.fails(1.0));
    assert!(squares.iter().find(|s| s.lon == 4).unwrap().fails(1.0));
}
#[test]
fn starts_beside_motorways_snap_to_a_riders_street() {
    let nodes: Vec<_> = (0..202).map(|i| [i * 1000, 0]).chain([[0, 500], [201000, 500]]).collect();
    let mut n = Network::new(&nodes);
    for i in 0..201 {
        n.edge(i, i + 1).way.flags |= graph::W_FOOT;
    }
    closed(&mut n.edge(202, 203).way);
    let g = n.build();
    let s = Snapper::new(&g);
    for model in ["safer", "walk-chill"] {
        let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
        let snap = s.snap(&g, &m, [0.01, 0.00005], 100.0).expect("street nearby");
        assert_eq!(g.way_of(snap.edge * 2).rc(), RoadClass::Residential);
    }
}
