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
    for name in ["gh-foot", "walk-direct", "walk-chill", "walk-explore"] {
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

/// A file with an older model's set ahead of the model's own: `pick` uses
/// the own set, and `fit` names the set it uses.
#[test]
fn landmarks_prefer_the_models_own_set_over_an_older_one_ahead_of_it() {
    use sidewinder_core::landmarks;
    let g = varied_grid(3);
    let calm = Params::builtin("safer", None).unwrap();
    let older = Params {
        distance_influence: 120.0,
        ..calm.clone()
    };
    let path = std::env::temp_dir().join(format!("sidewinder-older-first-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 2).unwrap();
    builder.add(&g, &Metric::cached(&g, older), 4).unwrap();
    builder.add(&g, &Metric::cached(&g, calm.clone()), 4).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    let (chosen, _) = landmarks::pick(&sets, &calm).unwrap();
    assert_eq!(chosen.params.distance_influence, 200.0, "the older set ahead of the own one was picked");
    assert_eq!(landmarks::fit(&sets, &calm), "own");
    // Only the older set: still a bound, and said to be weaker.
    assert_eq!(landmarks::fit(&sets[..1], &calm), "weaker");
    assert!(landmarks::pick(&sets[..1], &calm).is_some());
    // A model cheaper than both: neither bounds it.
    let cheaper = Params {
        distance_influence: 0.0,
        ..calm
    };
    assert!(landmarks::pick(&sets, &cheaper).is_none());
}

/// A map whose centre falls on a road cut off from the rest still gets its
/// landmarks round the main network, not round the cut-off road.
#[test]
fn landmarks_ring_the_main_network_when_the_centre_is_cut_off() {
    use sidewinder_core::landmarks;
    // An 8 x 8 grid, 200 m apart in units of 1e-7 degrees (about 1,800), and
    // a two-junction road alone at the grid's centre.
    let step = 1_800;
    let mut nodes: Vec<[i32; 2]> = (0..64).map(|v| [-900_000_000 + (v % 8) * step, 380_000_000 + (v / 8) * step]).collect();
    let centre = [-900_000_000 + 7 * step / 2, 380_000_000 + 7 * step / 2];
    nodes.extend([[centre[0] - 50, centre[1]], [centre[0] + 50, centre[1]]]);
    let mut n = Network::new(&nodes);
    for v in 0..64u32 {
        if v % 8 != 7 {
            n.edge(v, v + 1);
        }
        if v + 8 < 64 {
            n.edge(v, v + 8);
        }
    }
    n.edge(64, 65);
    let g = n.build();
    let path = std::env::temp_dir().join(format!("sidewinder-cut-off-centre-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    let count = builder.add(&g, &Metric::cached(&g, plain()), 8).unwrap();
    builder.finish().unwrap();
    let sets = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(count, 8, "landmarks: {:?}", sets[0].nodes);
    assert!(sets[0].nodes.iter().all(|&v| v < 64), "a landmark on the cut-off road: {:?}", sets[0].nodes);
}

/// Ferry endpoints must not displace landmarks on the main land network.
/// Ferries remain routable, and their paths must still obey the tile bounds.
#[test]
fn tile_placement_ignores_ferry_outliers_and_is_deterministic() {
    use sidewinder_core::landmark_tiles;
    use std::sync::Arc;
    let step = 1_800;
    let mut nodes: Vec<[i32; 2]> = (0..64).map(|v| [-900_000_000 + (v % 8) * step, 380_000_000 + (v / 8) * step]).collect();
    let centre = [-900_000_000 + 7 * step / 2, 380_000_000 + 7 * step / 2];
    // A ferry-only outlier on either side; a small disconnected road at the
    // mean tests the connected-middle fallback as well.
    nodes.extend([
        [centre[0] - 100_000, centre[1]],
        [centre[0] + 100_000, centre[1]],
        [centre[0] - 50, centre[1]],
        [centre[0] + 50, centre[1]],
    ]);
    let mut n = Network::new(&nodes);
    for v in 0..64u32 {
        if v % 8 != 7 {
            n.edge(v, v + 1);
        }
        if v + 8 < 64 {
            n.edge(v, v + 8);
        }
    }
    // A useful ferry shortcut between mainland junctions must remain in
    // potential construction even though placement traversals skip ferries.
    let shortcut = n.streets.len() as u32;
    let ferry = n.edge(0, 63);
    ferry.way.flags |= graph::W_FERRY;
    ferry.way.bike_speed_fwd = 1.0;
    for (a, b) in [(0, 64), (63, 65)] {
        let ferry = n.edge(a, b);
        ferry.way.flags |= graph::W_FERRY;
        ferry.way.bike_speed_fwd = 100.0;
        ferry.way.bike_speed_bwd = 100.0;
    }
    n.edge(66, 67);
    let g = n.build();
    let mut m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let members: Vec<_> = (0..g.n_nodes() as u32).collect();
    let grid = landmark_tiles::Grid::default();
    let (nodes, scale, rows) = landmark_tiles::build_table(&g, &m, grid, &members, landmark_tiles::COUNT, false);
    assert_eq!(nodes.len(), landmark_tiles::COUNT);
    assert!(nodes.iter().all(|&v| v < 64), "non-mainland landmarks: {nodes:?}");
    // Compare IDs and every stored value, not only the number selected.
    assert_eq!(
        (nodes.clone(), scale, rows.clone()),
        landmark_tiles::build_table(&g, &m, grid, &members, landmark_tiles::COUNT, false)
    );
    let (bits, ranks) = landmark_tiles::Index::build(&members);
    let index = landmark_tiles::Index::new(0, Box::leak(bits.into_boxed_slice()), Box::leak(ranks.into_boxed_slice()));
    // Catalog::single uses its own grid, with the matching key for this map.
    let key = landmark_tiles::Grid {
        tile_m: 4.0e7,
        margin_m: 0.0,
        ceiling: grid.ceiling,
    }
    .key(g.coord(0));
    let table = landmark_tiles::Table::new(key, nodes, scale, index, Box::leak(rows.into_boxed_slice()));
    m.tiles = Some((Arc::new(landmark_tiles::Catalog::single(m.p.clone(), table)), 1.0));
    m.p.tile_leg_weight = 1.0;
    let mut search = Search::new(&g);
    let found = search.route(&g, &m, &at(&g, 0, 0.1), &at(&g, shortcut - 1, 0.9)).unwrap();
    assert!(found.des.iter().any(|de| de / 2 == shortcut), "the ferry shortcut should matter");
    for a in 0..g.n_edges() as u32 {
        for b in [0, 25, 70, shortcut - 1, g.n_edges() as u32 - 3, g.n_edges() as u32 - 2] {
            compare(&g, &m, &at(&g, a, 0.3), &at(&g, b, 0.7), &mut search);
        }
    }
}

/// A wide grid exercises sampled pair coverage and row compaction, which
/// tiny city fixtures do not: its junctions span several density cells.
#[test]
fn sampled_tile_placement_matches_the_routing_oracle() {
    use sidewinder_core::{landmark_tiles, landmarks};
    let nodes: Vec<[i32; 2]> = (0..144)
        .map(|v| [-900_000_000 + (v % 12) * 200_000, 380_000_000 + (v / 12) * 200_000])
        .collect();
    let mut n = Network::new(&nodes);
    for v in 0..144u32 {
        if v % 12 != 11 {
            n.edge(v, v + 1);
        }
        if v + 12 < 144 {
            n.edge(v, v + 12);
        }
    }
    let g = n.build();
    let base = Params::builtin("safer", None).unwrap();
    let plan = landmark_tiles::Plan::new(
        &g,
        landmark_tiles::Grid {
            tile_m: 10_000.0,
            margin_m: 10_000.0,
            ..landmark_tiles::Grid::default()
        },
    );
    assert!(plan.keys.len() >= 4);
    let path = std::env::temp_dir().join(format!("sidewinder-tile-placement-wide-{}.alt", std::process::id()));
    let metric = Metric::cached(&g, base.clone());
    let mut first = Vec::new();
    for (workers, serial_placement) in [(1, false), (2, false), (1, true), (2, true)] {
        let mut builder = landmarks::Builder::new_l03(&path, 3 * plan.keys.len(), landmarks::stamp_of(&g)).unwrap();
        builder.add_tiles(&g, &metric, &plan, workers, serial_placement).unwrap();
        builder.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        if first.is_empty() {
            first = bytes;
        } else {
            assert_eq!(first, bytes, "worker scheduling or serial placement changed the file");
        }
    }
    let loaded = landmarks::load_all(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    let m = Metric::cached(&g, Params { tile_leg_weight: 1.0, ..base }).with_tiles(&loaded.tiles);
    assert!(m.tiles.is_some());
    let mut rng = Random(78);
    let mut search = Search::new(&g);
    for _ in 0..128 {
        let src = at(&g, rng.next(g.n_edges() as u32), f64::from(rng.next(11)) / 10.0);
        let dst = at(&g, rng.next(g.n_edges() as u32), f64::from(rng.next(11)) / 10.0);
        compare(&g, &m, &src, &dst, &mut search);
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
fn profiles_landmarks_and_reused_workspaces_match_reference() {
    use sidewinder_core::{cost, landmarks};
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
        let path = std::env::temp_dir().join(format!("sidewinder-reference-{}-{seed}.alt", std::process::id()));
        let mut builder = landmarks::Builder::new_l03(&path, 7, landmarks::stamp_of(&g)).unwrap();
        for (i, p) in params.iter().step_by(3).enumerate() {
            let base = cost::profile_only(p);
            let selection = match seed % 3 {
                0 => landmarks::Selection::Coverage,
                1 => landmarks::Selection::Geographic,
                _ => landmarks::Selection::Farthest,
            };
            let count = builder.add_selected(&g, &Metric::cached(&g, base), [8, 12, 16][i % 3], selection).unwrap();
            assert!(count > 0, "seed {seed}: no landmarks");
        }
        builder.finish().unwrap();
        let landmarks = landmarks::load(&path, &g).unwrap();
        std::fs::remove_file(path).unwrap();
        let ordinary: Vec<_> = landmarks.iter().filter(|l| !l.params.alleycat).cloned().collect();
        assert!(landmarks::pick(&ordinary, &Params::builtin("scofflaw", None).unwrap()).is_none());
        for p in params {
            for mode in 0..4 {
                let m = if mode % 2 == 0 {
                    Metric::cached(&g, p.clone())
                } else {
                    Metric::lazy(&g, p.clone())
                };
                let m = if mode >= 2 { m.with_landmarks(&landmarks) } else { m };
                assert_eq!(m.alt.is_some(), mode >= 2);
                for (src, dst) in &queries {
                    let expected = reference(&g, &m, src, dst);
                    let found = reused.route(&g, &m, src, dst);
                    let fresh = Search::new(&g).route(&g, &m, src, dst);
                    let context = format!(
                        "seed {seed}, {} foot={} hills={} mode={mode}, {}:{} -> {}:{}",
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

/// On a long leg the search's bound is inflated (#13): a route costs at
/// least the best and at most long_leg_weight times it, with or without
/// landmarks. The gate is set to 0 so the small grids count as long.
#[test]
fn long_legs_stay_within_their_weight_of_the_best() {
    use sidewinder_core::landmarks;
    for seed in 1..=8 {
        let g = varied_grid(seed);
        let mut rng = Random(seed * 4242);
        for (profile, w) in [("calm", 1.2f32), ("direct", 1.05), ("calm", 2.0)] {
            let p = Params {
                long_leg_m: 0.0,
                long_leg_weight: w,
                ..Params::builtin(profile, None).unwrap()
            };
            let path = std::env::temp_dir().join(format!("sidewinder-long-{}-{seed}-{profile}-{w}.alt", std::process::id()));
            let mut builder = landmarks::Builder::new(&path, 1).unwrap();
            builder.add(&g, &Metric::cached(&g, p.clone()), 8).unwrap();
            builder.finish().unwrap();
            let landmarks = landmarks::load(&path, &g).unwrap();
            std::fs::remove_file(path).unwrap();
            for with_landmarks in [false, true] {
                let m = Metric::lazy(&g, p.clone());
                let m = if with_landmarks { m.with_landmarks(&landmarks) } else { m };
                assert_eq!(m.alt.is_some(), with_landmarks);
                for _ in 0..48 {
                    let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let expected = reference(&g, &m, &src, &dst);
                    let found = Search::new(&g).route(&g, &m, &src, &dst);
                    let context = format!("seed {seed}, {profile} x{w}, landmarks {with_landmarks}");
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
}

/// Node-based potentials from the junction hierarchy (#87, milestones 1b
/// and 2), with and without each direction's least turn, kept as f32 and as
/// u16, alone and with the model's landmarks, on a long-leg gate of 0 with
/// weighted A* asked for: the search is exact against the oracle for every
/// mode and setting, since a potential turns the weight off.
#[test]
fn junction_potentials_match_reference() {
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams};
    use sidewinder_core::landmarks;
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
                    let path = std::env::temp_dir().join(format!("sidewinder-potentials-{}-{seed}-{mode}-{profile}-{hills}.alt", std::process::id()));
                    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
                    builder.add(&g, &Metric::cached(&g, p.clone()), 4).unwrap();
                    builder.finish().unwrap();
                    let sets = landmarks::load(&path, &g).unwrap();
                    std::fs::remove_file(path).unwrap();
                    for (least_turn, encoding) in [(false, Encoding::F32), (true, Encoding::F32), (true, Encoding::U16)] {
                        let w = customize::direction_weights(&Metric::lazy(&g, p.clone()), least_turn);
                        let pots = Arc::new(Potentials::customize(topology.clone(), &j, &w, encoding));
                        for with_landmarks in [false, true] {
                            let m = Metric::lazy(&g, p.clone());
                            let mut m = if with_landmarks { m.with_landmarks(&sets) } else { m };
                            m.potential = Some(hierarchy::Estimate::exact(pots.clone()));
                            for (src, dst) in &queries {
                                let expected = reference(&g, &m, src, dst);
                                let found = search.route(&g, &m, src, dst);
                                let context =
                                    format!("seed {seed}, {mode} {profile} hills {hills}, least turn {least_turn}, {encoding:?}, landmarks {with_landmarks}");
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
}

/// Regional landmarks (L03) on tiles small enough that the grid spans
/// several, with their boxes' margins: an exact search with them finds the
/// best route, including trips across tile edges and junctions outside the
/// leg's box, and a weighted one stays within its weight. A low ceiling
/// clips the longer costs; a rider's settings divide the bound.
#[test]
fn regional_landmarks_keep_the_best_route_across_tiles() {
    use sidewinder_core::{landmark_tiles, landmarks};
    for seed in 1..=6 {
        let g = varied_grid(seed);
        let mut rng = Random(seed * 919);
        for (profile, ceiling) in [("calm", 600_000.0f32), ("calm", 30.0), ("direct", 600_000.0)] {
            let grid = landmark_tiles::Grid {
                tile_m: 110.0,
                margin_m: 40.0,
                ceiling,
            };
            let plan = landmark_tiles::Plan::new(&g, grid);
            assert!(plan.keys.len() >= 4, "seed {seed}: {} tiles", plan.keys.len());
            let path = std::env::temp_dir().join(format!("sidewinder-tiler-{}-{seed}-{profile}-{ceiling}.alt", std::process::id()));
            let mut builder = landmarks::Builder::new_l03(&path, 3 * plan.keys.len(), landmarks::stamp_of(&g)).unwrap();
            let built = builder
                .add_tiles(&g, &Metric::cached(&g, Params::builtin(profile, None).unwrap()), &plan, 2, false)
                .unwrap();
            assert_eq!(built, plan.keys.len());
            builder.finish().unwrap();
            let loaded = landmarks::load_all(&path, &g).unwrap();
            std::fs::remove_file(path).unwrap();
            assert!(loaded.sets.is_empty());
            assert_eq!(loaded.tiles.len(), 1);
            // The bounds must matter: most pairs in a box get one above 0
            // (an inflated one fails this test).
            let (mut bounded, mut pairs) = (0, 0);
            for t in loaded.tiles[0].tables() {
                for s in 0..g.n_nodes() as u32 {
                    for e in 0..g.n_nodes() as u32 {
                        if t.row(s).is_some() && t.row(e).is_some() {
                            pairs += 1;
                            bounded += usize::from(t.bound(s, e, &t.active(s, e)) > 0.0);
                        }
                    }
                }
            }
            assert!(
                bounded * 3 > pairs,
                "seed {seed}, {profile} ceiling {ceiling}: {bounded} of {pairs} pairs bounded"
            );
            let settings = Params::for_request("bike", profile, true, true, "avoid", true, true).unwrap();
            for (w, base) in [
                (1.0f32, Params::builtin(profile, None).unwrap()),
                (1.2, Params::builtin(profile, None).unwrap()),
                (1.0, settings),
            ] {
                let p = Params {
                    long_leg_m: 0.0,
                    tile_leg_weight: w,
                    ..base
                };
                let m = Metric::lazy(&g, p).with_tiles(&loaded.tiles);
                assert!(m.tiles.is_some());
                for _ in 0..48 {
                    let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let expected = reference(&g, &m, &src, &dst);
                    let found = Search::new(&g).route(&g, &m, &src, &dst);
                    let context = format!(
                        "seed {seed}, {profile} ceiling {ceiling} x{w}, {}:{} -> {}:{}",
                        src.edge, src.frac, dst.edge, dst.frac
                    );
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
}

/// Every junction is a member of its own tile's box, members are sorted and
/// distinct, and an L03 file is refused for another graph's stamp. An L03
/// file with a continental set beside tiles, and an L02 file, both load.
#[test]
fn regional_landmark_plans_and_files() {
    use sidewinder_core::{landmark_tiles, landmarks};
    let g = varied_grid(3);
    let grid = landmark_tiles::Grid {
        tile_m: 110.0,
        margin_m: 40.0,
        ceiling: 600_000.0,
    };
    let plan = landmark_tiles::Plan::new(&g, grid);
    for (k, members) in plan.keys.iter().zip(&plan.members) {
        assert!(members.windows(2).all(|w| w[0] < w[1]), "{k:?}");
    }
    for v in 0..g.n_nodes() as u32 {
        let i = plan.keys.binary_search(&grid.key(g.coord(v))).expect("its own tile");
        assert!(plan.members[i].binary_search(&v).is_ok(), "junction {v}");
    }
    let calm = Params::builtin("safer", None).unwrap();
    let direct = Params::builtin("direct", None).unwrap();
    let path = std::env::temp_dir().join(format!("sidewinder-tile-file-{}.alt", std::process::id()));
    for stamp in [serde_json::json!({ "graph": "another" }), landmarks::stamp_of(&g)] {
        let mut builder = landmarks::Builder::new_l03(&path, 3 * plan.keys.len() + 1, stamp.clone()).unwrap();
        builder.add_tiles(&g, &Metric::cached(&g, calm.clone()), &plan, 1, false).unwrap();
        builder.add(&g, &Metric::cached(&g, direct.clone()), 4).unwrap();
        builder.finish().unwrap();
        let loaded = landmarks::load_all(&path, &g);
        if stamp == landmarks::stamp_of(&g) {
            let loaded = loaded.unwrap();
            assert_eq!((loaded.sets.len(), loaded.tiles.len()), (1, 1));
            assert!(landmark_tiles::pick(&loaded.tiles, &calm).is_some());
            assert!(landmark_tiles::pick(&loaded.tiles, &direct).is_none());
            assert!(landmarks::pick(&loaded.sets, &direct).is_some());
            assert_eq!(landmarks::load(&path, &g).unwrap().len(), 1);
        } else {
            assert!(loaded.is_err(), "another graph's stamp");
        }
    }
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &Metric::cached(&g, calm), 4).unwrap();
    builder.finish().unwrap();
    let loaded = landmarks::load_all(&path, &g).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!((loaded.sets.len(), loaded.tiles.len()), (1, 0));
}

/// preferAlleys alone lowers alleys' weights: landmarks built for the profile
/// without it, near-exact on a small grid, must be divided to stay bounds.
#[test]
fn preferred_alleys_with_the_profiles_landmarks_match_reference() {
    use sidewinder_core::{cost, landmarks};
    for seed in 1..=8 {
        let g = varied_grid(seed);
        let mut rng = Random(seed * 777);
        for profile in ["calm", "explore"] {
            let p = Params::for_request("bike", profile, false, false, "any", false, true).unwrap();
            let path = std::env::temp_dir().join(format!("sidewinder-alleys-{}-{seed}-{profile}.alt", std::process::id()));
            let mut builder = landmarks::Builder::new(&path, 1).unwrap();
            builder.add(&g, &Metric::cached(&g, cost::profile_only(&p)), 8).unwrap();
            builder.finish().unwrap();
            let landmarks = landmarks::load(&path, &g).unwrap();
            std::fs::remove_file(path).unwrap();
            let m = Metric::lazy(&g, p).with_landmarks(&landmarks);
            assert!(m.alt.is_some());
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

#[test]
fn landmarks_publish_whole_files_and_read_the_existing_layout() {
    use sidewinder_core::{landmarks, sections};
    let g = varied_grid(17);
    let p = Params::builtin("safer", None).unwrap();
    let m = Metric::cached(&g, p);
    let path = std::env::temp_dir().join(format!("sidewinder-landmark-file-{}.alt", std::process::id()));
    std::fs::write(&path, b"previous file").unwrap();
    {
        let mut builder = landmarks::Builder::new(&path, 1).unwrap();
        assert!(builder.add(&g, &m, 0).is_err());
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"previous file");
    {
        let mut builder = landmarks::Builder::new(&path, 1).unwrap();
        builder.add(&g, &m, 12).unwrap();
        // Dropping an unfinished build must leave the old file alone too.
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"previous file");
    let mut incomplete = landmarks::Builder::new(&path, 2).unwrap();
    incomplete.add(&g, &m, 12).unwrap();
    assert!(incomplete.finish().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"previous file");
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &m, 12).unwrap();
    let bytes = builder.finish().unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes);
    let streamed = landmarks::load(&path, &g).unwrap();
    let sections = sections::read(&path, b"BYWAYL02").unwrap();
    // The old writer put the index first; costs and scales have not changed.
    let old = path.with_extension("old.alt");
    sections::write(&old, b"BYWAYL02", &[("index", sections["index"]), ("costs0", sections["costs0"])]).unwrap();
    let loaded = landmarks::load(&old, &g).unwrap();
    assert_eq!(loaded[0].nodes, streamed[0].nodes);
    for s in 0..g.n_nodes() as u32 {
        for t in 0..g.n_nodes() as u32 {
            let active = loaded[0].active(s, t);
            assert_eq!(active, streamed[0].active(s, t));
            assert_eq!(loaded[0].bound(s, t, &active), streamed[0].bound(s, t, &active));
        }
    }
    std::fs::remove_file(&old).unwrap();
    sections::write(&old, b"BYWAYL01", &[]).unwrap();
    assert!(landmarks::load(&old, &g).is_err());
    let mut index: serde_json::Value = serde_json::from_slice(sections["index"]).unwrap();
    index[0]["scale_to"] = serde_json::json!([]);
    std::fs::remove_file(&old).unwrap();
    sections::write(
        &old,
        b"BYWAYL02",
        &[("index", &serde_json::to_vec(&index).unwrap()), ("costs0", sections["costs0"])],
    )
    .unwrap();
    assert!(landmarks::load(&old, &g).is_err());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(old).unwrap();
}

/// Costs past the ceiling are clipped: far along a line, the bound into the
/// landmark's ball is still nearly the ceiling, and a distant cut-off piece is
/// clipped rather than given a finite cost.
#[test]
fn tile_bounds_clip_at_the_ceiling() {
    use sidewinder_core::landmark_tiles::Table;
    let nodes: Vec<_> = (0..600).map(|v| [v * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for v in 0..598 {
        n.edge(v, v + 1);
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let members: Vec<u32> = (0..600).collect();
    let table = Table::with_landmarks(&g, &m, 20.0, vec![0], &members);
    let active = table.active(550, 0);
    let bound = table.bound(550, 0, &active);
    assert!(bound > 19.0 && bound <= 20.0, "{bound}");
    assert!(table.bound(599, 0, &active) > 19.0, "the cut-off junction is clipped");
    assert_eq!(table.bound(0, 0, &active), 0.0);
    assert_eq!(table.bound(550, 599, &active), 0.0);
}

/// Admissible box bounds can be inconsistent enough that closing weighted
/// states permanently loses even the advertised inflation-factor guarantee:
/// 0.11.0's settle-once answered 18 here. The search reopens (0.12.0), and
/// finds the best. a, g and z are inside the box; s, x and y outside. With
/// the landmark at the target, h(a)=9 and h(x)=h(y)=0.
#[test]
fn reopening_repairs_the_box_boundary_counterexample() {
    use sidewinder_core::landmark_tiles::{Catalog, Table};
    use std::sync::Arc;
    let mut n = Network::new(&[[0, 0]; 7]);
    for (a, b) in [(3, 4), (4, 0), (0, 5), (4, 5), (5, 6), (6, 1), (1, 2)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    // Synthetic lengths give costs 0,1,1,10,1,7,0 at 5 m/s. Coincident
    // coordinates remove the unrelated straight-line bound from this test.
    g.edge_len = Box::leak(vec![0.0, 5.0, 5.0, 50.0, 5.0, 35.0, 0.0].into_boxed_slice());
    let mut m = Metric::cached(
        &g,
        Params {
            long_leg_m: 0.0,
            tile_leg_weight: 1.2,
            ..plain()
        },
    );
    let table = Table::with_landmarks(&g, &m, 1000.0, vec![1], &[0, 1, 2, 3]);
    assert!(table.bound(0, 1, &table.active(0, 1)) > 8.9);
    m.tiles = Some((Arc::new(Catalog::single(m.p.clone(), table)), 1.0));
    let src = sidewinder_core::search::Snap {
        edge: 0,
        frac: 1.0,
        point: [0.0, 0.0],
        seg: 0,
        dist_m: 0.0,
        original: None,
    };
    let dst = sidewinder_core::search::Snap {
        edge: 6,
        frac: 0.0,
        point: [0.0, 0.0],
        seg: 0,
        dist_m: 0.0,
        original: None,
    };
    let best = reference(&g, &m, &src, &dst).unwrap();
    let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
    assert_eq!(best, 10.0);
    assert_eq!(found.weight, 10.0, "0.11.0 settled once and answered 18");
}

/// Min/max junction envelopes retain admissibility across turn costs and
/// clipping, with exact and 1%-bounded searches checked by a separate oracle.
#[test]
fn clipped_turn_envelopes_keep_the_oracle_costs() {
    use sidewinder_core::landmark_tiles::{Catalog, Table};
    use std::sync::Arc;
    for seed in 1..=6 {
        let g = varied_grid(seed);
        let mut rng = Random(seed * 673);
        let members: Vec<u32> = (0..g.n_nodes() as u32).collect();
        for profile in ["calm", "explore"] {
            let mut m = Metric::cached(
                &g,
                Params {
                    long_leg_m: 0.0,
                    ..Params::builtin(profile, None).unwrap()
                },
            );
            for ceiling in [20.0, 200.0, 2000.0] {
                let table = Table::with_landmarks(&g, &m, ceiling, vec![0, 5, 15], &members);
                m.tiles = Some((Arc::new(Catalog::single(m.p.clone(), table)), 1.0));
                for _ in 0..32 {
                    let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                    let expected = reference(&g, &m, &src, &dst);
                    for weight in [1.0, 1.01] {
                        m.p.tile_leg_weight = weight;
                        let found = Search::new(&g).route(&g, &m, &src, &dst);
                        assert_eq!(found.is_some(), expected.is_some());
                        if let (Some(f), Some(best)) = (found, expected) {
                            assert!(f64::from(f.weight) <= f64::from(weight) * best + 1e-3 * best.max(1.0));
                            assert!(f64::from(f.weight) >= best - 1e-3 * best.max(1.0));
                            validate(&g, &m, &src, &dst, &f);
                        }
                    }
                }
            }
        }
    }
}

/// Every partial-edge pair on several directed, priced grids: exact Calm
/// and Explore agree with an independent Dijkstra, including routes leaving
/// the stored box; Calm at 1.01 retains its bound. Inside values are bit for
/// bit the whole graph's bounds, so storage alone cannot change active selection.
#[test]
fn boxed_turn_potentials_match_every_pair() {
    use sidewinder_core::landmark_tiles::{Catalog, Table};
    use std::sync::Arc;
    let mut escaped = 0;
    for seed in 1..=6 {
        let g = varied_grid(seed);
        // The western two columns; the other columns and disconnected pair
        // are outside.
        let members: Vec<u32> = (0..16).filter(|v| v % 4 < 2).collect();
        let everything: Vec<u32> = (0..g.n_nodes() as u32).collect();
        for profile in ["calm", "explore"] {
            let mut m = Metric::cached(
                &g,
                Params {
                    long_leg_m: 0.0,
                    ..Params::builtin(profile, None).unwrap()
                },
            );
            for ceiling in [20.0, 200.0, 2000.0] {
                let ball = Table::with_landmarks(&g, &m, ceiling, vec![0, 5, 15], &everything);
                let table = Table::with_landmarks(&g, &m, ceiling, vec![0, 5, 15], &members);
                for &v in &members {
                    for &t in &members {
                        assert_eq!(table.active(v, t), ball.active(v, t));
                        let active = table.active(v, t);
                        assert_eq!(table.bound(v, t, &active), ball.bound(v, t, &active));
                    }
                }
                let holds = |v: u32| table.row(v).is_some();
                let inside: Vec<bool> = (0..g.n_nodes() as u32).map(holds).collect();
                m.tiles = Some((Arc::new(Catalog::single(m.p.clone(), table)), 1.0));
                let mut search = Search::new(&g);
                for es in 0..g.n_edges() as u32 {
                    for et in 0..g.n_edges() as u32 {
                        // Includes endpoints, interior snaps, same-edge routes
                        // and unreachable components, with reused workspaces.
                        let src = at(&g, es, [0.0, 0.37, 1.0][es as usize % 3]);
                        let dst = at(&g, et, [1.0, 0.61, 0.0][et as usize % 3]);
                        let best = reference(&g, &m, &src, &dst);
                        for weight in if profile == "calm" { &[1.0, 1.01][..] } else { &[1.0][..] } {
                            m.p.tile_leg_weight = *weight;
                            let found = search.route(&g, &m, &src, &dst);
                            assert_eq!(found.is_some(), best.is_some());
                            if let (Some(f), Some(best)) = (found, best) {
                                let got = f64::from(f.weight);
                                if *weight == 1.0 {
                                    close(got, best, &format!("box seed {seed} {profile} {es}->{et} C={ceiling}"));
                                } else {
                                    assert!(got <= f64::from(*weight) * best + 0.001 + best * 1e-5);
                                }
                                validate(&g, &m, &src, &dst, &f);
                                let held = |v: u32| inside[v as usize];
                                if [g.tail(es * 2), g.head(es * 2), g.tail(et * 2), g.head(et * 2)].iter().all(|&v| held(v))
                                    && f.des.iter().any(|&de| !held(g.head(de)))
                                {
                                    escaped += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(escaped > 0, "exercise routes with both endpoints inside and a detour outside");
}

/// Membership is not inferred from values. A hole next to a stored value
/// contributes zero, while an inside member past the ceiling keeps it. Rank
/// lookup spans word and 512-bit directory seams.
#[test]
fn boxed_turn_potentials_distinguish_outside_from_clipped() {
    use sidewinder_core::landmark_tiles::Table;
    let nodes: Vec<_> = (0..900).map(|v| [v * 1000, 0]).collect();
    let mut n = Network::new(&nodes);
    for v in 0..898 {
        n.edge(v, v + 1);
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let members: Vec<u32> = (0..900).filter(|&v| v != 2 && v != 511 && v != 700).collect();
    let everything: Vec<u32> = (0..900).collect();
    let ball = Table::with_landmarks(&g, &m, 20.0, vec![0], &everything);
    let table = Table::with_landmarks(&g, &m, 20.0, vec![0], &members);
    let active = table.active(550, 0);
    for v in 0..900 {
        assert_eq!(table.row(v).is_some(), members.contains(&v));
        if members.contains(&v) {
            assert_eq!(table.bound(v, 0, &active), ball.bound(v, 0, &active));
        } else {
            assert_eq!(table.bound(v, 0, &active), 0.0);
            assert_eq!(table.bound(550, v, &active), 0.0);
        }
    }
    assert!(table.bound(550, 0, &active) > 19.0);
    assert!(table.bound(899, 0, &active) > 19.0, "disconnected inside member is clipped");
    assert_eq!(table.bound(900, 0, &active), 0.0);
    assert_eq!(table.bound(u32::MAX, 0, &active), 0.0);
}

#[path = "cases/limits.rs"]
mod limits;

#[path = "cases/car_roads.rs"]
mod car_roads;

#[path = "cases/car_instructions.rs"]
mod car_instructions;
