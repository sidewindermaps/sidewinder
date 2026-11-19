//! The car model and its search (#91 Step 3, docs/DRIVING.md sections 2-4).
use crate::support::{Network, at, close, reference, validate};
use sidewinder_core::car::{self, CAR_ENDS_FWD, CAR_ENDS_ONLY, CarWay};
use sidewinder_core::cost::{INF, Metric, Params};
use sidewinder_core::geo::haversine;
use sidewinder_core::graph::Graph;
use sidewinder_core::kinds::{self, RoadClass};
use sidewinder_core::landmarks;
use sidewinder_core::plan::Planner;
use sidewinder_core::search::Search;
use sidewinder_core::snap::Snapper;

fn car() -> Params {
    Params::builtin("car", None).unwrap()
}

/// Every way open to cars both ways at `kmh`.
fn drivable(g: &mut Graph, kmh: u8) {
    g.car_ways = vec![
        CarWay {
            fwd: kmh,
            bwd: kmh,
            flags: 0,
            _pad: 0,
        };
        g.ways.len()
    ]
    .leak();
}

/// Within a twentieth of a second (DRIVING.md rounds OSRM's delays to tenths).
fn about(actual: f32, expected: f32, context: &str) {
    assert!((actual - expected).abs() < 0.05, "{context}: {actual} != {expected}");
}

fn flag(g: &mut Graph, v: u32, f: u16) {
    let mut flags = g.node_flags.to_vec();
    flags[v as usize] |= f;
    g.node_flags = flags.leak();
}

fn way(g: &mut Graph, e: usize, change: impl FnOnce(CarWay) -> CarWay) {
    let mut ways = g.car_ways.to_vec();
    ways[e] = change(ways[e]);
    g.car_ways = ways.leak();
}

/// A T: 0 -e0- 1 -e1- 2 heading east, and e2 from 1 north to 3. About 111 m an arm.
fn tee() -> Graph {
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [10_000, 10_000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(1, 3);
    let mut g = n.build();
    drivable(&mut g, 36);
    g
}

#[test]
fn a_drive_takes_its_stored_speed_and_counts_its_waits() {
    let mut g = tee();
    let (a, b) = (at(&g, 0, 0.5), at(&g, 1, 0.5));
    let time = |g: &Graph| {
        let m = Metric::cached(g, car());
        let found = Search::new(g).route(g, &m, &a, &b).unwrap();
        validate(g, &m, &a, &b, &found);
        let r = sidewinder_core::route::assemble(g, &m, &found, &a, &b);
        // The car's weight is its time, waits included.
        close(r.time, f64::from(found.weight), "time is the weight");
        r.time
    };
    let len = f64::from(g.edge_len[0]) / 2.0 + f64::from(g.edge_len[1]) / 2.0;
    // 36 km/h is 10 m/s, and straight on at a T costs a sliver of OSRM's sigmoid.
    let plain = time(&g);
    assert!(plain > len / 10.0 && plain < len / 10.0 + 0.2, "{plain} for {len} m");
    flag(&mut g, 1, kinds::N_SIGNALS);
    close(time(&g), plain + 8.0, "a light's wait");
    let mut g = tee();
    flag(&mut g, 1, kinds::N_STOP);
    close(time(&g), plain + 2.0, "a stop sign");
    let mut g = tee();
    flag(&mut g, 1, kinds::N_GIVE_WAY);
    close(time(&g), plain + 1.0, "give way");
    // Slower where the way says so; zero speed is closed.
    let mut g = tee();
    way(&mut g, 1, |c| CarWay { fwd: 18, bwd: 18, ..c });
    assert!(time(&g) > plain + f64::from(g.edge_len[1]) / 2.0 / 10.0 * 0.99);
    way(&mut g, 1, |c| CarWay { fwd: 0, bwd: 18, ..c });
    let m = Metric::cached(&g, car());
    assert!(Search::new(&g).route(&g, &m, &a, &b).is_none(), "one-way against");
}

#[test]
fn turns_cost_osrms_delays_and_obey_barriers_and_the_cars_own_bans() {
    let mut g = tee();
    let m = Metric::lazy(&g, car());
    // Arriving at 1 along e0 (direction 0): back (1), straight (2), left (4).
    assert_eq!(m.turn(0, 1), 20.0, "a U-turn");
    assert!(m.turn(0, 2) < 0.1, "straight on");
    about(m.turn(0, 4), 7.3, "a left at right angles, across oncoming traffic");
    // Coming south down e2 and turning right, onto e0 westbound: away from oncoming traffic.
    about(m.turn(5, 1), 2.1, "a right");
    // Where traffic drives on the left, the same turns are mirrored.
    let mut ways = g.ways.to_vec();
    for w in &mut ways {
        w.flags3 |= sidewinder_core::graph::W3_LEFT_HAND;
    }
    g.ways = ways.leak();
    let m = Metric::lazy(&g, car());
    about(m.turn(0, 4), 2.1, "a left where traffic drives on the left");
    about(m.turn(5, 1), 7.3, "a right there");
    // A car barrier closes the junction, except for turning back at it.
    let mut g = tee();
    flag(&mut g, 1, kinds::N_BLOCKS_CAR);
    let m = Metric::lazy(&g, car());
    assert_eq!(m.turn(0, 2), INF);
    assert_eq!(m.turn(0, 1), 20.0);
    let mut turns = Vec::new();
    m.turns_from(0, &mut turns);
    assert_eq!(turns, vec![20.0, INF, INF], "the same, for the search");
    // A bike's barrier and bans don't bind a car; a car's don't bind a bike.
    let mut g = tee();
    flag(&mut g, 1, kinds::N_BLOCKS_BIKE | kinds::N_TURN_BAN | kinds::N_CAR_BAN);
    g.turn_bans = vec![[0, 4]].leak();
    g.car_turn_bans = vec![[0, 2]].leak();
    let drive = Metric::lazy(&g, car());
    assert_eq!(drive.turn(0, 2), INF, "the car's ban");
    assert!(drive.turn(0, 4).is_finite(), "the bike's barrier and ban, ignored");
    let mut g = tee();
    flag(&mut g, 1, kinds::N_TURN_BAN | kinds::N_CAR_BAN | kinds::N_BLOCKS_CAR);
    g.turn_bans = vec![[0, 4]].leak();
    g.car_turn_bans = vec![[0, 2]].leak();
    let calm = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    assert_eq!(calm.turn(0, 4), INF, "the bike's ban");
    assert!(calm.turn(0, 2).is_finite(), "the car's barrier and ban, ignored");
}

/// A grid of 4 x 4 junctions about 111 m apart, lights at some, a one-way and a slow street.
fn grid() -> Graph {
    let mut nodes = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            nodes.push([x * 10_000, y * 10_000]);
        }
    }
    let mut n = Network::new(&nodes);
    for y in 0..4u32 {
        for x in 0..4u32 {
            let v = y * 4 + x;
            if x < 3 {
                n.edge(v, v + 1);
            }
            if y < 3 {
                n.edge(v, v + 4);
            }
        }
    }
    let mut g = n.build();
    drivable(&mut g, 50);
    for v in [5, 6, 10] {
        flag(&mut g, v, kinds::N_SIGNALS);
    }
    way(&mut g, 3, |c| CarWay { fwd: 50, bwd: 0, ..c });
    way(&mut g, 8, |c| CarWay { fwd: 10, bwd: 10, ..c });
    g
}

const GRID_TRIPS: [(u32, u32); 5] = [(0, 23), (23, 0), (4, 19), (11, 2), (16, 7)];

#[test]
fn a_drive_matches_the_slow_reference_with_its_turns_and_lights() {
    let g = grid();
    let m = Metric::cached(&g, car());
    let mut search = Search::new(&g);
    for (s, t) in GRID_TRIPS {
        let (a, b) = (at(&g, s, 0.3), at(&g, t, 0.6));
        let found = search.route(&g, &m, &a, &b).unwrap();
        validate(&g, &m, &a, &b, &found);
        close(f64::from(found.weight), reference(&g, &m, &a, &b).unwrap(), "the drive is the cheapest");
    }
}

#[test]
fn the_car_set_bounds_drives_and_no_rider_picks_it() {
    let mut g = grid();
    // A private street the landmarks count as usable and a drive may not.
    way(&mut g, 10, |c| CarWay { flags: CAR_ENDS_ONLY, ..c });
    g.car_ends = vec![[10, 1]].leak();
    let path = std::env::temp_dir().join(format!("sidewinder-car-set-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new_l03(&path, 2, landmarks::stamp_of(&g)).unwrap();
    builder.add(&g, &Metric::cached(&g, Params::builtin("direct", None).unwrap()), 4).unwrap();
    builder.add(&g, &Metric::cached(&g, car()), landmarks::CAR_COUNT).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(sets.len(), 2);
    let (picked, divisor) = landmarks::pick(&sets, &car()).unwrap();
    assert!(picked.params.is_car() && divisor == 1.0);
    for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
        let p = Params::builtin(name, None).unwrap();
        assert!(landmarks::pick(&sets, &p).is_none_or(|(l, _)| !l.params.is_car()), "{name} took the car's set");
    }
    let plain = Metric::cached(&g, car());
    let bounded = Metric::cached(&g, car()).with_landmarks(&sets);
    assert!(bounded.alt.is_some());
    for (s, t) in GRID_TRIPS {
        let (a, b) = (at(&g, s, 0.3), at(&g, t, 0.6));
        let without = Search::new(&g).route(&g, &plain, &a, &b).unwrap();
        let with = Search::new(&g).route(&g, &bounded, &a, &b).unwrap();
        assert_eq!(with.des, without.des);
        assert!(!with.des.contains(&20) && !with.des.contains(&21), "through the private street");
        close(f64::from(with.weight), f64::from(without.weight), "landmarks only speed a drive");
    }
}

#[test]
fn the_cars_via_bans_bind_drives_and_not_rides() {
    // 0 -e0- 1 -e1- 2 -e2- 3 eastward, and a way round from 1 to 2 by 4.
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [15_000, 8_000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(2, 3);
    n.edge(1, 4);
    n.edge(4, 2);
    let mut g = n.build();
    drivable(&mut g, 40);
    // No driving e0, e1, e2 in a row: a via-way restriction.
    let ex = sidewinder_core::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    for &v in &ex.junctions {
        flag(&mut g, v, kinds::N_CAR_BAN);
    }
    g.car_via_states = ex.states.leak();
    g.car_via_turns = ex.turns.leak();
    g.car_via_back = ex.back.leak();
    g.car_via_clones = ex.clones.leak();
    let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let drive = Metric::cached(&g, car());
    let found = Search::new(&g).route(&g, &drive, &a, &b).unwrap();
    assert_eq!(found.des, vec![0, 6, 8, 4], "round by 4");
    let calm = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let ride = Search::new(&g).route(&g, &calm, &a, &b).unwrap();
    assert_eq!(ride.des, vec![0, 2, 4], "straight on by bike");
    // Ending on e1 itself isn't the banned sequence.
    let mid = at(&g, 1, 0.5);
    assert_eq!(Search::new(&g).route(&g, &drive, &a, &mid).unwrap().des, vec![0, 2]);
}

/// 0 -e0- 1 -e1 (private, short)- 2 -e4- 4, and a public way round, e2 1-3 and e3 3-2.
fn gated() -> Graph {
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [15_000, 20_000], [30_000, 0]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(1, 3);
    n.edge(3, 2);
    n.edge(2, 4);
    let mut g = n.build();
    drivable(&mut g, 40);
    way(&mut g, 1, |c| CarWay { flags: CAR_ENDS_ONLY, ..c });
    g.car_ends = vec![[1, 1]].leak();
    g
}

#[test]
fn private_streets_serve_a_drives_ends_only() {
    let g = gated();
    let m = Metric::cached(&g, car());
    let mut search = Search::new(&g);
    let (start, finish, inside) = (at(&g, 0, 0.5), at(&g, 4, 0.5), at(&g, 1, 0.5));
    let through = search.route(&g, &m, &start, &finish).unwrap();
    assert_eq!(through.des, vec![0, 4, 6, 8], "not through the private street");
    // To and from a point on it, the private street serves the trip.
    assert_eq!(search.route(&g, &m, &start, &inside).unwrap().des, vec![0, 2]);
    assert_eq!(search.route(&g, &m, &inside, &finish).unwrap().des, vec![2, 8]);
    // Nothing of one request's areas stays with the shared weights.
    assert_eq!(search.route(&g, &m, &start, &finish).unwrap().des, vec![0, 4, 6, 8]);
    // The landmarks' own search treats it as usable: a relaxation.
    assert!(m.weight(2).is_finite() && m.weight(3).is_finite());
    // A restricted direction leaves its reverse public: eastbound only is private.
    let mut g = gated();
    way(&mut g, 1, |c| CarWay { flags: CAR_ENDS_FWD, ..c });
    let m = Metric::cached(&g, car());
    let mut search = Search::new(&g);
    assert_eq!(search.route(&g, &m, &start, &finish).unwrap().des, vec![0, 4, 6, 8]);
    let back = search.route(&g, &m, &finish, &start).unwrap();
    assert_eq!(back.des, vec![9, 3, 1], "westbound is public");
}

#[test]
fn a_one_way_into_a_private_lot_leaves_by_its_private_exit() {
    // A loop of public streets 0-1-4-3-0 (e0, e3, e4, e5), a public one-way
    // e1 from 1 into a lot at 2, and the lot's private road e2 out to 3.
    let lot = |entrance_forward: bool| {
        let mut n = Network::new(&[[0, 0], [10_000, 0], [15_000, 10_000], [10_000, 20_000], [20_000, 10_000]]);
        n.edge(0, 1);
        n.edge(1, 2);
        n.edge(2, 3);
        n.edge(1, 4);
        n.edge(4, 3);
        n.edge(3, 0);
        let mut g = n.build();
        drivable(&mut g, 30);
        way(&mut g, 1, |c| if entrance_forward { CarWay { bwd: 0, ..c } } else { CarWay { fwd: 0, ..c } });
        way(&mut g, 2, |c| CarWay { flags: CAR_ENDS_ONLY, ..c });
        // As the build makes them: the one-way's public piece is the main one.
        g.car_ends = vec![[2, 1]].leak();
        g
    };
    let g = lot(true);
    let m = Metric::cached(&g, car());
    let (inside, out) = (at(&g, 1, 0.5), at(&g, 5, 0.5));
    let found = Search::new(&g).route(&g, &m, &inside, &out).unwrap();
    assert_eq!(found.des, vec![2, 4, 10], "out by the private road");
    // Through traffic still keeps off it.
    let (a, b) = (at(&g, 0, 0.5), at(&g, 4, 0.5));
    assert!(!Search::new(&g).route(&g, &m, &a, &b).unwrap().des.contains(&4));
    // The same for a destination whose only way in is private.
    let g = lot(false);
    let m = Metric::cached(&g, car());
    let found = Search::new(&g).route(&g, &m, &out, &inside).unwrap();
    assert_eq!(found.des, vec![11, 5, 3], "in by the private road");
}

#[test]
fn an_enclosed_public_piece_leaves_through_its_private_roads() {
    // A public loop (e2, 2-3 and back) behind a private road e1 from the street e0.
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [20_000, 10_000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(2, 3);
    let mut g = n.build();
    drivable(&mut g, 40);
    way(&mut g, 1, |c| CarWay { flags: CAR_ENDS_ONLY, ..c });
    // As the build makes them: the enclosed piece joins the private road's area.
    g.car_ends = vec![[1, 1], [2, 1]].leak();
    let m = Metric::cached(&g, car());
    let (inside, street) = (at(&g, 2, 0.5), at(&g, 0, 0.5));
    assert_eq!(Search::new(&g).route(&g, &m, &inside, &street).unwrap().des, vec![5, 3, 1]);
    assert_eq!(Search::new(&g).route(&g, &m, &street, &inside).unwrap().des, vec![0, 2, 4]);
}

#[test]
fn a_drive_starts_on_a_street_never_a_motorway_ramp_tunnel_ferry_or_island() {
    // Parallel ways 11 m apart, nearest first: motorway, tunnel, ferry, then
    // two trunks (streets, for a car), the first of them on a car island.
    let rows = || {
        let mut nodes = Vec::new();
        for r in 0..5 {
            nodes.push([0, r * 1000]);
            nodes.push([20_000, r * 1000]);
        }
        let mut n = Network::new(&nodes);
        for r in 0..5u32 {
            let s = n.edge(r * 2, r * 2 + 1);
            match r {
                0 => s.way.road_class = RoadClass::Motorway as u8,
                1 => s.way.flags |= sidewinder_core::graph::W_TUNNEL,
                2 => s.way.flags |= sidewinder_core::graph::W_FERRY,
                _ => s.way.road_class = RoadClass::Trunk as u8,
            }
        }
        let mut g = n.build();
        drivable(&mut g, 60);
        g
    };
    let mut g = rows();
    g.car_islands = vec![1 << 3].leak();
    let snapper = Snapper::new(&g);
    let p = at(&g, 0, 0.5).point;
    let q = [p[0], p[1] - 0.0001];
    assert_eq!(snapper.snap(&g, &Metric::lazy(&g, car()), q, 500.0).unwrap().edge, 4, "past the island");
    let g = rows();
    assert_eq!(snapper.snap(&g, &Metric::lazy(&g, car()), q, 500.0).unwrap().edge, 3, "the nearest street");
    // A rider never starts on a trunk (a client's snap preventions).
    assert!(snapper.snap(&g, &Metric::lazy(&g, Params::builtin("safer", None).unwrap()), q, 500.0).is_none());
}

#[test]
fn drives_are_capped_at_100_km_a_leg_and_need_car_facts() {
    // A chain of 100 streets of about a kilometre each, eastward.
    let mut nodes = vec![[0, 0]];
    for k in 1..=100 {
        nodes.push([k * 90_000, 0]);
    }
    let chain = || {
        let mut n = Network::new(&nodes);
        for k in 0..100 {
            n.edge(k, k + 1);
        }
        n.build()
    };
    let bare = chain();
    let mut g = chain();
    drivable(&mut g, 100);
    let snapper = Snapper::new(&g);
    let m = Metric::cached(&g, car());
    let mut p = Planner::new(&g, &m, &snapper);
    let point = |k: u32| at(&g, k, 0.0).point;
    assert!(sidewinder_core::graph::haversine(point(0), point(99)) < car::LEG_MAX_M);
    let legs = p.plan_drive(&[point(0), point(50), point(99)]).unwrap();
    assert_eq!(legs.len(), 2);
    assert!(legs.iter().all(|r| r.distance > 40_000.0));
    assert!(p.plan_capped(point(0), point(99)).is_ok());
    let far = at(&g, 99, 1.0).point;
    let err = p.plan_capped(point(0), far).err().unwrap().to_string();
    assert!(sidewinder_core::graph::haversine(point(0), far) > car::LEG_MAX_M);
    assert_eq!(err, car::TOO_FAR);
    // A map without car facts has no driving.
    let snapper = Snapper::new(&bare);
    let m = Metric::cached(&bare, car());
    let err = Planner::new(&bare, &m, &snapper).plan_capped(point(0), point(5)).err().unwrap().to_string();
    assert_eq!(err, car::NO_DRIVING);
}

#[test]
fn car_styles_only_add_cost_and_keep_the_fastest_landmarks() {
    let mut g = grid();
    let mut ways = g.ways.to_vec();
    // Include both motorway mainline and ramps, and an unpenalized trunk.
    ways[0].road_class = RoadClass::Motorway as u8;
    ways[1].road_class = RoadClass::Motorway as u8;
    ways[1].link = 1;
    ways[2].road_class = RoadClass::Trunk as u8;
    g.ways = ways.leak();
    let fastest = Metric::cached(&g, car());
    let path = std::env::temp_dir().join(format!("sidewinder-car-styles-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&g)).unwrap();
    builder.add(&g, &fastest, landmarks::CAR_COUNT).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    for name in ["car-no-highways", "car-fewer-turns"] {
        let styled = Metric::cached(&g, Params::builtin(name, None).unwrap()).with_landmarks(&sets);
        assert!(styled.alt.is_some(), "{name} must use the existing car set");
        for (s, t) in GRID_TRIPS {
            let (a, b) = (at(&g, s, 0.3), at(&g, t, 0.6));
            // fewer-turns prices a turn by the leg: the search's own model.
            let leg = styled.for_drive_leg(haversine(a.point, b.point));
            for de in 0..g.n_edges() as u32 * 2 {
                assert!(leg.weight(de) >= fastest.weight(de), "{name} stretch {de}");
                assert_eq!(leg.seconds(de), fastest.seconds(de));
                let mut turns = Vec::new();
                leg.turns_from(de, &mut turns);
                for (&out, &batched) in g.out_arcs(g.head(de)).iter().zip(&turns) {
                    assert_eq!(batched, leg.turn(de, out));
                    assert!(batched >= fastest.turn(de, out), "{name} turn {de}/{out}");
                }
            }
            let found = Search::new(&g).route(&g, &styled, &a, &b).unwrap();
            let oracle = reference(&g, &leg, &a, &b).unwrap();
            close(f64::from(found.weight), oracle, "style landmark bound");
            let route = sidewinder_core::route::assemble(&g, &styled, &found, &a, &b);
            let physical = sidewinder_core::route::assemble(&g, &fastest, &found, &a, &b);
            assert_eq!(route.time, physical.time, "preferences aren't driving time");
            let quickest = Search::new(&g).route(&g, &fastest, &a, &b).unwrap();
            assert!(route.time >= f64::from(quickest.weight) - 1e-3, "{name} is never quicker than fastest");
        }
    }
    let avoid = Metric::cached(&g, Params::builtin("car-no-highways", None).unwrap());
    close(f64::from(avoid.weight(0)), 3.0 * f64::from(fastest.weight(0)), "motorway");
    close(f64::from(avoid.weight(2)), 3.0 * f64::from(fastest.weight(2)), "motorway ramp");
    assert_eq!(avoid.weight(4), fastest.weight(4), "trunk keeps fastest price");
    // Avoidance is a price: a motorway-only drive still routes.
    let (a, b) = (at(&g, 0, 0.2), at(&g, 0, 0.8));
    assert!(Search::new(&g).route(&g, &avoid, &a, &b).is_some());
}

#[test]
fn car_style_preferences_are_nonnegative_and_turns_keep_real_delays() {
    for field in [
        "car_motorway_extra",
        "car_trunk_extra",
        "car_turn_extra",
        "car_turn_per_km",
        "car_turn_max",
        "car_bend_extra",
    ] {
        let overrides = format!("{{\"{field}\":-1}}");
        assert!(Params::builtin("car", Some(&overrides)).is_err());
    }
    let g = tee();
    let base = Metric::cached(&g, car());
    let style = Metric::cached(&g, Params::builtin("car-fewer-turns", None).unwrap());
    // 5.5 s a kilometre of the leg, up to 300 s from 55 km.
    let leg = style.for_drive_leg(10_000.0);
    assert_eq!(base.turn(0, 2), leg.turn(0, 2), "straight along the road");
    about(leg.turn(0, 4) - base.turn(0, 4), 55.0, "a real turn");
    about(leg.turn(0, 1) - base.turn(0, 1), 55.0, "a U-turn");
    about(style.for_drive_leg(90_000.0).turn(0, 4) - base.turn(0, 4), 300.0, "capped");
    assert_eq!(style.for_drive_leg(0.0).turn(0, 4), base.turn(0, 4), "nothing on a leg of no length");
}

#[test]
fn fewer_turns_takes_fewer_turns_for_a_little_more_time() {
    // A 4 x 4 grid, its edge streets at 30 km/h and the inside at 80: the
    // quickest way from the middle of 0-1 to the middle of 11-15 zigzags
    // through the inside; round the edge it bends once, at 3, where no other
    // road meets it: no turn to make.
    let mut g = grid();
    let ways: Vec<_> = (0..g.n_edges())
        .map(|e| {
            let (u, v) = (g.edge_from[e], g.edge_to[e]);
            let edge = [u % 4, v % 4] == [0, 0] || [u % 4, v % 4] == [3, 3] || [u / 4, v / 4] == [0, 0] || [u / 4, v / 4] == [3, 3];
            let kmh = if edge { 30 } else { 80 };
            CarWay {
                fwd: kmh,
                bwd: kmh,
                ..g.car_ways[e]
            }
        })
        .collect();
    g.car_ways = ways.leak();
    g.node_flags = vec![0; g.node_flags.len()].leak();
    let fastest = Metric::cached(&g, car());
    // A leg of a few hundred metres: a minute a turn on top.
    let style = Metric::cached(&g, Params::builtin("car-fewer-turns", Some(r#"{"car_turn_extra": 60}"#)).unwrap());
    let (a, b) = (at(&g, 0, 0.5), at(&g, 20, 0.5));
    let leg = style.for_drive_leg(haversine(a.point, b.point));
    // A real turn: where the leg's model charges more than fastest's.
    let turns = |des: &[u32]| des.windows(2).filter(|w| leg.turn(w[0], w[1]) > fastest.turn(w[0], w[1]) + 0.5).count();
    let quick = Search::new(&g).route(&g, &fastest, &a, &b).unwrap();
    let fewer = Search::new(&g).route(&g, &style, &a, &b).unwrap();
    assert!(turns(&quick.des) >= 3, "fastest zigzags: {:?}", quick.des);
    assert_eq!(turns(&fewer.des), 0, "round the edge: {:?}", fewer.des);
    let time = sidewinder_core::route::assemble(&g, &style, &fewer, &a, &b).time;
    assert!(time > f64::from(quick.weight), "for a little more time");
}

/// A drive from a junction keeps the junction's turn and its light's wait in
/// its time, as its search priced them, and its steps tell the same time
/// from the street it sets off on.
#[test]
fn a_drive_from_a_junction_keeps_its_start_junctions_time() {
    let mut g = tee();
    flag(&mut g, 1, kinds::N_SIGNALS);
    let m = Metric::cached(&g, car());
    // The end of e0, at the junction, to halfway up the north arm.
    let (a, b) = (at(&g, 0, 1.0), at(&g, 2, 0.5));
    let found = Search::new(&g).route(&g, &m, &a, &b).unwrap();
    let r = sidewinder_core::route::assemble(&g, &m, &found, &a, &b);
    assert!(r.pieces[0].len < 0.01, "the snap's own stretch, of no length, comes first");
    close(r.time, f64::from(found.weight), "time is the weight, the light's wait included");
    // 36 km/h is 10 m/s; the light at the start junction waits 8 s.
    let riding = r.distance / 10.0;
    assert!(r.time >= riding + 8.0, "{} s for {riding} s of driving", r.time);
    let ins = sidewinder_core::instructions::instructions(&g, &m, &r);
    close(ins.iter().map(|i| i.time).sum::<f64>(), r.time, "the steps' time");
    assert_eq!(ins[0].from, 0);
}
