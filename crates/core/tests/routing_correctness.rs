#[path = "cases/alleycat.rs"]
mod alleycat;
#[path = "cases/avoid.rs"]
mod avoid;
#[path = "cases/busy_grade.rs"]
mod busy_grade;
#[path = "cases/busy_junctions.rs"]
mod busy_junctions;
#[path = "cases/crossing_costs.rs"]
mod crossing_costs;
#[path = "cases/crossing_instructions.rs"]
mod crossing_instructions;
#[path = "cases/crossings.rs"]
mod crossings;
#[path = "cases/detour_cap.rs"]
mod detour_cap;
#[path = "cases/detours.rs"]
mod detours;
#[path = "cases/driving.rs"]
mod driving;
#[path = "cases/ferries.rs"]
mod ferries;
#[path = "cases/lazy_weights.rs"]
mod lazy_weights;
#[path = "cases/left_hand.rs"]
mod left_hand;
#[path = "cases/median_links.rs"]
mod median_links;
#[path = "cases/pass_by.rs"]
mod pass_by;
#[path = "cases/potentials.rs"]
mod potentials;
#[path = "cases/private_streets.rs"]
mod private_streets;
#[path = "cases/protected.rs"]
mod protected;
#[path = "cases/roundabouts.rs"]
mod roundabouts;
#[path = "cases/snapping.rs"]
mod snapping;
#[path = "cases/stops.rs"]
mod stops;
use sidewinder_core::test_support as support;
#[path = "cases/via.rs"]
mod via_bans;
#[path = "cases/walk_areas.rs"]
mod walk_areas;

use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::search::Search;
use support::{Network, at, close, plain, reference, validate};

fn compare(g: &graph::Graph, m: &Metric, src: &sidewinder_core::search::Snap, dst: &sidewinder_core::search::Snap, search: &mut Search) {
    let expected = reference(g, m, src, dst);
    let found = search.route(g, m, src, dst);
    assert_eq!(found.is_some(), expected.is_some(), "{}:{} -> {}:{}", src.edge, src.frac, dst.edge, dst.frac);
    if let (Some(found), Some(expected)) = (found, expected) {
        close(found.weight as f64, expected, "reference search");
        validate(g, m, src, dst, &found);
    }
}

#[test]
fn partial_streets_and_curved_geometry_both_directions() {
    let mut n = Network::new(&[[0, 0], [4000, 0], [5000, 1000]]);
    n.edge(0, 1).shape = vec![[0, 0], [1000, 1000], [3000, 1000], [4000, 0]];
    n.edge(1, 2);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let mut search = Search::new(&g);
    for edge in 0..2 {
        for a in [0.0, 0.1, 0.35, 0.5, 0.7, 0.9, 1.0] {
            for b in [0.0, 0.15, 0.4, 0.5, 0.8, 1.0] {
                compare(&g, &m, &at(&g, edge, a), &at(&g, edge, b), &mut search);
                compare(&g, &m, &at(&g, 0, a), &at(&g, 1, b), &mut search);
            }
        }
    }
}

#[test]
fn sub_metre_streets_still_have_routes() {
    let mut n = Network::new(&[[0, 0], [30, 0], [60, 0], [90, 0]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(2, 3);
    let g = n.build();
    for m in [Metric::cached(&g, plain()), Metric::lazy(&g, plain())] {
        compare(&g, &m, &at(&g, 0, 0.5), &at(&g, 2, 0.5), &mut Search::new(&g));
    }
}

#[test]
fn short_streets_can_be_the_cheapest_way_around() {
    let mut nodes = vec![[-2000, 0], [0, 0], [300, 0], [2300, 0]];
    nodes.extend((0..=10).map(|x| [x * 30, 30]));
    let mut n = Network::new(&nodes);
    for (a, b) in [(0, 1), (2, 3), (1, 2)] {
        let w = &mut n.edge(a, b).way;
        w.bike_speed_fwd = 6.0;
        w.bike_speed_bwd = 6.0;
    }
    // A faster path split into short stretches initially heads away from
    // the destination. Skipping those stretches in the heuristic's bound
    // makes the search stop early on the slower, direct street.
    n.edge(1, 4);
    for v in 4..14 {
        n.edge(v, v + 1);
    }
    n.edge(14, 2);
    let g = n.build();
    for m in [Metric::cached(&g, plain()), Metric::lazy(&g, plain())] {
        compare(&g, &m, &at(&g, 0, 1.0), &at(&g, 1, 0.0), &mut Search::new(&g));
    }
}

#[test]
fn blocked_directions_dead_ends_and_disconnected_streets() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [1000, 1000], [0, 1000], [4000, 0], [5000, 0]]);
    // A roundabout direction is really prohibited; ordinary bike oneways
    // intentionally permit pushing in the other direction at a higher cost.
    for (a, b) in [(0, 1), (1, 2), (2, 0)] {
        n.edge(a, b).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    }
    n.edge(0, 3);
    n.edge(4, 5);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    assert!(!m.usable(1));
    let mut search = Search::new(&g);
    for (a, b) in [(0, 0), (0, 1), (0, 3), (3, 0), (0, 4), (4, 0), (1, 2)] {
        compare(&g, &m, &at(&g, a, 0.8), &at(&g, b, 0.2), &mut search);
    }
    let mut p = Params::builtin("safer", None).unwrap();
    p.u_turn = 3.0;
    let m = Metric::cached(&g, p);
    compare(&g, &m, &at(&g, 3, 0.5), &at(&g, 0, 0.5), &mut search);
}

#[test]
fn zero_length_streets_do_not_poison_search() {
    let mut n = Network::new(&[[0, 0], [0, 0], [0, 0]]);
    n.edge(0, 1);
    n.edge(1, 2);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    assert!(m.min_per_m.is_finite());
    compare(&g, &m, &at(&g, 0, 0.5), &at(&g, 1, 0.5), &mut Search::new(&g));
}

#[test]
fn walking_search_accounts_for_faster_ferry_connections() {
    use sidewinder_core::kinds::RoadClass;
    let mut n = Network::new(&[[-1000, 0], [0, 0], [10000, 0], [11000, 0], [0, 1000]]);
    for (a, b) in [(0, 1), (2, 3), (1, 2)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Primary as u8;
        w.foot_priority = 12;
    }
    n.edge(1, 4);
    let ferry = &mut n.edge(4, 2).way;
    ferry.flags |= graph::W_FERRY;
    ferry.road_class = RoadClass::Other as u8;
    ferry.bike_priority = 0.9;
    ferry.bike_speed_fwd = 10.0; // tagged duration in seconds, capped at 15 km/h on foot
    let g = n.build();
    for name in ["walk-blank", "walk-direct", "walk-chill", "walk-explore"] {
        let p = Params::builtin(name, None).unwrap();
        for m in [Metric::cached(&g, p.clone()), Metric::lazy(&g, p)] {
            compare(&g, &m, &at(&g, 0, 1.0), &at(&g, 1, 0.0), &mut Search::new(&g));
        }
    }
}

#[test]
fn walking_bound_covers_ferries_on_walking_routes() {
    use sidewinder_core::kinds::RoadClass;
    for network in [0, 1] {
        let mut n = Network::new(&[[0, 0], [10000, 0]]);
        let ferry = n.edge(0, 1);
        ferry.way.flags |= graph::W_FERRY;
        ferry.way.road_class = RoadClass::Other as u8;
        ferry.way.bike_speed_fwd = 10.0;
        ferry.way.foot_net = network;
        ferry.area = graph::AREA_PARK | graph::AREA_VIBRANT;
        let g = n.build();
        for profile in ["calm", "direct", "explore"] {
            for hills in ["any", "avoid", "seek"] {
                for step_free in [false, true] {
                    let p = Params::for_request("foot", profile, false, false, hills, step_free, false).unwrap();
                    let m = Metric::lazy(&g, p);
                    let actual = m.weight(0) / g.edge_len[0];
                    assert!(
                        m.min_per_m <= actual + 1e-6,
                        "{profile} {hills} step_free={step_free} network={network}: bound {} exceeds {actual}",
                        m.min_per_m
                    );
                }
            }
        }
    }
}

struct Random(u32);

impl Random {
    fn next(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % n
    }
}

fn varied_grid(seed: u32) -> graph::Graph {
    use sidewinder_core::kinds::{Climb, N_BLOCKS_BIKE, N_BLOCKS_FOOT, N_SIGNALS, RoadClass};
    let mut rng = Random(seed);
    let mut nodes: Vec<_> = (0..16).map(|v| [-900_000_000 + (v % 4) * 5000, 380_000_000 + (v / 4) * 5000]).collect();
    nodes.extend([[-900_010_000, 380_000_000], [-900_015_000, 380_000_000]]);
    let mut n = Network::new(&nodes);
    for v in 0..16 {
        for to in [v + 1, v + 4] {
            if to >= 16 || (to == v + 1 && v % 4 == 3) {
                continue;
            }
            let s = n.edge(v, to);
            match rng.next(8) {
                0 => s.way.flags = 0, // walking only
                1 => s.way.foot = 0,  // bikes only
                2 => s.way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT,
                3 => s.way.flags = graph::W_BIKE | graph::W_BIKE_FWD, // pushing back
                _ => {}
            }
            s.way.road_class = [
                RoadClass::Residential,
                RoadClass::Secondary,
                RoadClass::Cycleway,
                RoadClass::Steps,
                RoadClass::Path,
            ][rng.next(5) as usize] as u8;
            match rng.next(8) {
                0 => {
                    s.way.flags = 0;
                    s.way.foot = 0;
                    s.way.flags3 = graph::W3_PRIVATE;
                    s.way.road_class = RoadClass::Service as u8;
                }
                1 => {
                    s.way.flags3 = graph::W3_FOOTWAY;
                    s.way.road_class = RoadClass::Footway as u8;
                    s.riding_speed = Some((12.0, 12.0));
                }
                2 => {
                    s.way.flags3 = graph::W3_ALLEY;
                    s.way.road_class = RoadClass::Service as u8;
                }
                3 => s.way.flags3 = graph::W3_CLOSED,
                _ => {}
            }
            s.way.level = rng.next(3) as u8;
            s.way.bike_priority = [0.5, 1.0, 1.5][rng.next(3) as usize];
            s.way.bike_speed_fwd = [6.0, 12.0, 18.0][rng.next(3) as usize];
            s.way.bike_speed_bwd = [6.0, 12.0, 18.0][rng.next(3) as usize];
            s.way.foot_priority = [5, 10, 12][rng.next(3) as usize];
            s.way.bike_net = rng.next(5) as u8;
            s.way.foot_net = rng.next(5) as u8;
            s.way.infra = rng.next(5) as u8;
            s.way.max_width = [graph::NO_WIDTH, 8, 20][rng.next(3) as usize];
            s.way.smoothness = rng.next(6) as u8;
            // Every area bit: busy, park, vibrant, the sight grade (3-5) and
            // Explore's vibrant blocks from places (6), as 0.36.0 writes them.
            s.area = rng.next(128) as u8;
            let slope = rng.next(17) as f32 - 8.0;
            s.climb = Climb {
                up: slope.max(0.0),
                down: (-slope).max(0.0),
                avg_slope: slope,
                max_up_fwd: slope.max(0.0),
                max_up_bwd: (-slope).max(0.0),
            };
            if rng.next(3) == 0 {
                let a = s.shape[0];
                let b = s.shape[1];
                s.shape.insert(1, [(a[0] + b[0]) / 2 + 500, (a[1] + b[1]) / 2 - 500]);
            }
        }
        n.flags[v as usize] = match rng.next(8) {
            0 => N_BLOCKS_BIKE,
            1 => N_BLOCKS_FOOT,
            2 => N_SIGNALS,
            _ => 0,
        };
    }
    n.edge(16, 17); // requests also alternate reachable and unreachable components
    n.build()
}

#[test]
fn profiles_and_reused_workspaces_match_reference() {
    for seed in 1..=8 {
        let g = varied_grid(seed);
        let mut reused = Search::new(&g);
        let mut rng = Random(seed * 12345);
        let queries: Vec<_> = (0..48)
            .map(|_| {
                (
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let mut params = Vec::new();
        for mode in ["bike", "foot"] {
            for profile in ["calm", "direct", "explore"] {
                for hills in ["any", "avoid", "seek"] {
                    let settings = hills != "any";
                    params.push(Params::for_request(mode, profile, settings, settings, hills, settings, settings).unwrap());
                }
            }
        }
        for hills in ["any", "avoid", "seek"] {
            params.push(Params::for_request("bike", "alleycat", true, true, hills, false, false).unwrap());
        }
        // The reference is direction-only; sided walks have their own oracle.
        let params: Vec<_> = params.into_iter().map(support::unsided).collect();
        for p in params {
            for cached in [true, false] {
                let m = if cached { Metric::cached(&g, p.clone()) } else { Metric::lazy(&g, p.clone()) };
                for (src, dst) in &queries {
                    let expected = reference(&g, &m, src, dst);
                    let found = reused.route(&g, &m, src, dst);
                    let fresh = Search::new(&g).route(&g, &m, src, dst);
                    let context = format!(
                        "seed {seed}, {} foot={} hills={} cached={cached}, {}:{} -> {}:{}",
                        p.rules, p.foot, p.hills, src.edge, src.frac, dst.edge, dst.frac
                    );
                    assert_eq!(found.is_some(), expected.is_some(), "{context}");
                    assert_eq!(
                        found.as_ref().map(|f| (&f.des, f.weight)),
                        fresh.as_ref().map(|f| (&f.des, f.weight)),
                        "reused workspace: {context}"
                    );
                    if let (Some(found), Some(expected)) = (found, expected) {
                        close(found.weight as f64, expected, &context);
                        validate(&g, &m, src, dst, &found);
                    }
                    for (name, experimental) in [
                        ("tight", reused.route_tight(&g, &m, src, dst, 8)),
                        (
                            "bidirectional",
                            sidewinder_core::search::bidirectional::Bidirectional::new(&g).route(&g, &m, src, dst, 4),
                        ),
                    ] {
                        assert_eq!(experimental.is_some(), expected.is_some(), "{name} {context}");
                        if let (Some(found), Some(expected)) = (experimental, expected) {
                            close(found.weight as f64, expected, &format!("{name} {context}"));
                            validate(&g, &m, src, dst, &found);
                        }
                    }
                }
            }
        }
    }
}

/// On a long leg without a hierarchy potential, the straight-line bound is
/// inflated: a route costs at least the best and at most long_leg_weight times it.
#[test]
fn long_legs_stay_within_their_weight_of_the_best() {
    for seed in 1..=8 {
        let g = varied_grid(seed);
        let mut rng = Random(seed * 4242);
        for (profile, w) in [("calm", 1.2f32), ("direct", 1.05), ("calm", 2.0)] {
            let p = Params {
                long_leg_m: 0.0,
                long_leg_weight: w,
                ..Params::builtin(profile, None).unwrap()
            };
            let m = Metric::lazy(&g, p);
            for _ in 0..48 {
                let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let expected = reference(&g, &m, &src, &dst);
                let found = Search::new(&g).route(&g, &m, &src, &dst);
                let context = format!("seed {seed}, {profile} x{w}");
                assert_eq!(found.is_some(), expected.is_some(), "{context}");
                if let (Some(found), Some(best)) = (found, expected) {
                    let got = found.weight as f64;
                    assert!(got >= best - 1e-3 * best.max(1.0), "{context}: {got} under the best {best}");
                    assert!(got <= best * f64::from(w) + 1e-3 * best.max(1.0), "{context}: {got} over {w} x {best}");
                    validate(&g, &m, &src, &dst, &found);
                }
            }
        }
    }
}

/// Node-based potentials from the junction hierarchy, with and without each
/// direction's least turn, kept as f32 and as u16, on a long-leg gate of 0
/// with weighted A* asked for: the search is exact against the oracle for
/// every mode and setting, since a potential turns the weight off.
#[test]
fn junction_potentials_match_reference() {
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams};
    use std::sync::Arc;
    for seed in 1..=6 {
        let g = varied_grid(seed);
        let j = Junctions::of(&g);
        let order = hierarchy::junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let topology = Arc::new(hierarchy::junction_hierarchy(&j, &order).unwrap());
        let mut rng = Random(seed * 777);
        let queries: Vec<_> = (0..40)
            .map(|_| {
                (
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let mut search = Search::new(&g);
        for mode in ["bike", "foot"] {
            for profile in ["calm", "direct", "explore"] {
                for hills in ["any", "avoid", "seek"] {
                    let settings = hills != "any";
                    let p = Params {
                        long_leg_m: 0.0,
                        long_leg_weight: 1.5,
                        ..support::unsided(Params::for_request(mode, profile, settings, settings, hills, settings, settings).unwrap())
                    };
                    for (least_turn, encoding) in [(false, Encoding::F32), (true, Encoding::F32), (true, Encoding::U16)] {
                        let w = customize::direction_weights(&Metric::lazy(&g, p.clone()), least_turn);
                        let pots = Arc::new(Potentials::customize(topology.clone(), &j, &w, encoding));
                        let mut m = Metric::lazy(&g, p.clone());
                        m.potential = Some(hierarchy::Estimate::exact(pots));
                        for (src, dst) in &queries {
                            let expected = reference(&g, &m, src, dst);
                            let found = search.route(&g, &m, src, dst);
                            let context = format!("seed {seed}, {mode} {profile} hills {hills}, least turn {least_turn}, {encoding:?}");
                            assert_eq!(found.is_some(), expected.is_some(), "{context}");
                            if let (Some(found), Some(expected)) = (found, expected) {
                                close(found.weight as f64, expected, &context);
                                validate(&g, &m, src, dst, &found);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// preferAlleys alone lowers alleys' weights: hierarchy potentials built for
/// the profile without it must be divided to stay admissible bounds.
#[test]
fn preferred_alleys_with_the_profiles_potentials_match_reference() {
    use sidewinder_core::cost;
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams};
    use std::sync::Arc;
    for seed in 1..=8 {
        let g = varied_grid(seed);
        let j = Junctions::of(&g);
        let order = hierarchy::junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let topology = Arc::new(hierarchy::junction_hierarchy(&j, &order).unwrap());
        let mut rng = Random(seed * 777);
        for profile in ["calm", "explore"] {
            let p = Params::for_request("bike", profile, false, false, "any", false, true).unwrap();
            let base = cost::profile_only(&p);
            let w = customize::direction_weights(&Metric::lazy(&g, base.clone()), true);
            let pots = Arc::new(Potentials::customize(topology.clone(), &j, &w, Encoding::U16));
            let (divide, per_m) = cost::bound(&base, &p, true).unwrap();
            let m = Metric::lazy(&g, p).with_potential(Some(hierarchy::Estimate {
                potentials: pots,
                divide,
                per_m,
                blend: None,
            }));
            assert!(m.potential.is_some());
            for _ in 0..48 {
                let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let expected = reference(&g, &m, &src, &dst);
                let found = Search::new(&g).route(&g, &m, &src, &dst);
                let context = format!("seed {seed}, {profile}, {}:{} -> {}:{}", src.edge, src.frac, dst.edge, dst.frac);
                assert_eq!(found.is_some(), expected.is_some(), "{context}");
                if let (Some(found), Some(expected)) = (found, expected) {
                    close(found.weight as f64, expected, &context);
                }
            }
        }
    }
}

#[path = "cases/limits.rs"]
mod limits;

#[path = "cases/car_roads.rs"]
mod car_roads;

#[path = "cases/car_instructions.rs"]
mod car_instructions;
