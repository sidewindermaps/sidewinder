//! Calm rides a protected lane apart from its road's traffic (#45).
use crate::support::Network;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::Graph;
use sidewinder_core::kinds::{BUSY, INFRA_BY_DIRECTION, INFRA_PAINT, INFRA_PROTECTED, QUIET, RoadClass};

fn point(x: f64, y: f64) -> [i32; 2] {
    [
        (-90.0e7 + x / (38_f64.to_radians().cos() * 111320.0) * 1e7).round() as i32,
        (38.0e7 + y / 110540.0 * 1e7).round() as i32,
    ]
}

/// A track along the way as drawn, and paint against it.
const TRACK_ALONG: u8 = INFRA_BY_DIRECTION | INFRA_PROTECTED | (INFRA_PAINT << 3);
const TRACK_BOTH: u8 = INFRA_BY_DIRECTION | INFRA_PROTECTED | (INFRA_PROTECTED << 3);

/// One stretch, 200 m: a busy secondary with `infra`, or a cycleway.
fn stretch(infra: Option<u8>) -> Graph {
    let mut n = Network::new(&[point(0.0, 0.0), point(200.0, 0.0)]);
    let w = &mut n.edge(0, 1).way;
    w.bike_priority = 1.3; // GraphHopper's VERY_NICE: a track, or a cycleway
    match infra {
        Some(infra) => {
            w.road_class = RoadClass::Secondary as u8;
            w.level = BUSY;
            w.maxspeed_fwd = 50.0;
            w.maxspeed_bwd = 50.0;
            w.infra = infra;
        }
        None => {
            w.road_class = RoadClass::Cycleway as u8;
            w.level = QUIET;
        }
    }
    n.build()
}

#[test]
fn a_track_is_priced_as_the_cycleway_it_would_be_drawn_as() {
    let calm = Params::builtin("safer", None).unwrap();
    let road = stretch(Some(TRACK_ALONG));
    let path = stretch(None);
    for m in [Metric::lazy(&road, calm.clone()), Metric::cached(&road, calm.clone())] {
        let cycleway = Metric::cached(&path, calm.clone()).weight(0);
        assert_eq!(m.weight(0), cycleway, "along: the track");
        assert!(
            m.weight(1) > 1.5 * m.weight(0),
            "against: paint, in the busy road's traffic ({} vs {})",
            m.weight(1),
            m.weight(0)
        );
    }
    // Off, or in a client's own Calm, the track pays the busy road's way.
    let off = Metric::cached(
        &road,
        Params {
            protected_as_cycleway: false,
            ..calm.clone()
        },
    );
    assert!(off.weight(0) > 1.5 * Metric::cached(&path, calm).weight(0));
    let reference = Metric::cached(&road, Params::builtin("gh-calm", None).unwrap());
    assert_eq!(reference.weight(0), reference.weight(1));
}

#[test]
fn a_new_rider_and_a_cargo_bike_ride_a_protected_secondary() {
    let road = stretch(Some(TRACK_ALONG));
    let calm = Params::builtin("safer", None).unwrap();
    let plain = Metric::cached(&road, calm.clone());
    let new_rider = Metric::cached(
        &road,
        Params {
            new_rider: true,
            ..calm.clone()
        },
    );
    assert_eq!(new_rider.weight(0), plain.weight(0), "the track isn't the secondary's traffic");
    assert!(new_rider.weight(1) > 5.0 * plain.weight(1), "the painted lane is");
    // A cargo bike takes the track as the cycleway it's priced as.
    let cargo = Metric::cached(&road, Params { cargo: true, ..calm });
    assert!(cargo.weight(0) < plain.weight(0));
    assert_eq!(cargo.weight(1), plain.weight(1));
}

/// A quiet street from the west meets a north-south road at node 1; the
/// road's two arms carry `road` infra, and the east arm is `east_level`.
fn crossroads(road: u8, east_level: u8) -> Graph {
    let nodes = [point(-100.0, 0.0), point(0.0, 0.0), point(0.0, 100.0), point(0.0, -100.0), point(100.0, 0.0)];
    let mut n = Network::new(&nodes);
    n.edge(0, 1); // 0, 1: from the west
    for to in [2, 3] {
        // 2, 3: north; 4, 5: south
        let w = &mut n.edge(1, to).way;
        w.road_class = RoadClass::Secondary as u8;
        w.level = BUSY;
        w.infra = road;
    }
    let w = &mut n.edge(1, 4).way; // 6, 7: east
    if east_level == BUSY {
        w.road_class = RoadClass::Secondary as u8;
    }
    w.level = east_level;
    n.build()
}

fn turns_agree(g: &Graph, m: &Metric) {
    for incoming in 0..g.n_edges() as u32 * 2 {
        let mut costs = Vec::new();
        m.turns_from(incoming, &mut costs);
        for (&out, &cost) in g.out_arcs(g.head(incoming)).iter().zip(&costs) {
            assert_eq!(cost, m.turn(incoming, out), "{incoming} -> {out}");
        }
    }
}

#[test]
fn joining_a_protected_lane_is_not_joining_the_traffic() {
    let p = Params::builtin("safer", None).unwrap();
    let off = Params {
        protected_as_cycleway: false,
        ..p.clone()
    };
    let g = crossroads(TRACK_BOTH, QUIET);
    let (on, old) = (Metric::cached(&g, p.clone()), Metric::cached(&g, off));
    turns_agree(&g, &on);
    // From the west: right is south (4), left is north (2).
    assert_eq!(on.turn(0, 4), p.right, "onto the near side's track");
    assert_eq!(old.turn(0, 4), p.right + p.enter_busy);
    // A left turn still crosses the road's traffic to reach its far side.
    assert_eq!(on.turn(0, 2), p.left + p.left_across_busy);
    assert_eq!(old.turn(0, 2), p.left + p.enter_busy + p.left_across_busy);
    // Turning off the track across the road's traffic still costs that.
    assert_eq!(on.turn(3, 1), p.right, "north arm going south, right is west");
    assert_eq!(on.turn(5, 1), p.left + p.left_across_busy, "south arm going north, left is west");
    // Without a protected lane, nothing changes.
    let paint = crossroads(INFRA_BY_DIRECTION | INFRA_PAINT | (INFRA_PAINT << 3), QUIET);
    assert_eq!(Metric::cached(&paint, p.clone()).turn(0, 4), p.right + p.enter_busy);
}

#[test]
fn a_protected_lane_crosses_a_busy_street_as_a_path_does() {
    let p = Params::builtin("safer", None).unwrap();
    // The east arm and the west street are both busy now; riding south on
    // the track, straight on, crosses that busy street.
    let mut g = crossroads(TRACK_BOTH, BUSY);
    let mut ways = g.ways.to_vec();
    let west = g.edge_way[0] as usize;
    ways[west].level = BUSY;
    ways[west].road_class = RoadClass::Secondary as u8;
    g.ways = Box::leak(ways.into_boxed_slice());
    let on = Metric::cached(&g, p.clone());
    turns_agree(&g, &on);
    assert_eq!(on.turn(3, 4), p.cross_busy, "north arm to south arm, across the busy street");
    let old = Metric::cached(
        &g,
        Params {
            protected_as_cycleway: false,
            ..p
        },
    );
    assert_eq!(old.turn(3, 4), old.p.through_busy, "riding in traffic pays the through-junction price");
}

#[test]
fn a_held_track_bonus_goes_to_the_direction_the_track_protects() {
    use sidewinder_core::kinds::{INFRA_TRACK_HELD, TRACK_PRIORITY};
    // As the build stores a secondary with a track one way and paint the
    // other: GraphHopper's priority for the secondary with its lane.
    let held = {
        let mut n = Network::new(&[point(0.0, 0.0), point(200.0, 0.0)]);
        let w = &mut n.edge(0, 1).way;
        w.road_class = RoadClass::Secondary as u8;
        w.level = BUSY;
        w.bike_priority = 0.9;
        w.infra = TRACK_ALONG | INFRA_TRACK_HELD;
        n.build()
    };
    let credited = {
        let mut n = Network::new(&[point(0.0, 0.0), point(200.0, 0.0)]);
        let w = &mut n.edge(0, 1).way;
        w.road_class = RoadClass::Secondary as u8;
        w.level = BUSY;
        w.bike_priority = TRACK_PRIORITY;
        w.infra = TRACK_ALONG;
        n.build()
    };
    for p in ["direct", "explore", "safer", "scofflaw"] {
        let p = Params::builtin(p, None).unwrap();
        let (h, c) = (Metric::cached(&held, p.clone()), Metric::cached(&credited, p));
        assert_eq!(h.weight(0), c.weight(0), "the track's own direction keeps its bonus");
        assert!(h.weight(1) > c.weight(1), "the painted direction no longer borrows it");
    }
}

#[test]
fn walking_up_a_one_way_cycleway_is_dearer_than_the_footway_beside_it() {
    use sidewinder_core::graph;
    // A one-way cycleway, and a footway of the same length beside it.
    let mut n = Network::new(&[point(0.0, 0.0), point(200.0, 0.0)]);
    let w = &mut n.edge(0, 1).way;
    w.road_class = RoadClass::Cycleway as u8;
    w.bike_priority = 1.3;
    w.flags = graph::W_BIKE | graph::W_BIKE_FWD;
    let w = &mut n.edge(0, 1).way;
    w.road_class = RoadClass::Footway as u8;
    w.bike_priority = 0.9;
    w.bike_speed_fwd = 6.0;
    w.bike_speed_bwd = 6.0;
    let g = n.build();
    for p in ["safer", "direct", "explore"] {
        let m = Metric::cached(&g, Params::builtin(p, None).unwrap());
        // Still reachable the wrong way (a cycleway-only bridge is no dead end),
        // but the footway beside it is the way to walk.
        assert!(m.weight(1).is_finite(), "{p}");
        assert!(m.weight(1) > m.weight(3), "{p}: {} against the footway's {}", m.weight(1), m.weight(3));
    }
    // Against an ordinary one-way street, the push costs half as much.
    let mut n = Network::new(&[point(0.0, 0.0), point(200.0, 0.0)]);
    let w = &mut n.edge(0, 1).way;
    w.road_class = RoadClass::Cycleway as u8;
    w.flags = graph::W_BIKE | graph::W_BIKE_FWD;
    let w = &mut n.edge(0, 1).way;
    w.flags = graph::W_BIKE | graph::W_BIKE_FWD;
    let g = n.build();
    let m = Metric::cached(&g, Params::builtin("gh-plain", None).unwrap());
    assert!(m.weight(1) > 1.9 * m.weight(3), "{} against {}", m.weight(1), m.weight(3));
}

#[test]
fn an_older_calm_landmark_set_is_not_used() {
    use sidewinder_core::landmarks;
    let g = stretch(Some(TRACK_ALONG));
    let calm = Params::builtin("safer", None).unwrap();
    let old = Params {
        protected_as_cycleway: false,
        ..calm.clone()
    };
    let path = std::env::temp_dir().join(format!("sidewinder-protected-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &Metric::cached(&g, old.clone()), 1).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(landmarks::fit(&sets, &old), "own");
    assert_eq!(landmarks::fit(&sets, &calm), "none", "its bound could overestimate the cheaper track");
}
