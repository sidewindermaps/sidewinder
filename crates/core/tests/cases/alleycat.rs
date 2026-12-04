use crate::support::{Network, at, close};
use sidewinder_core::cost::{Liberty, Metric, Params, bike_usable, liberties};
use sidewinder_core::graph::{self, W3_ALLEY, W3_CLOSED, W3_FOOTWAY, W3_PEDESTRIAN, W3_PRIVATE};
use sidewinder_core::kinds::{BUSY, MODERATE, N_TURN_BAN, QUIET, RoadClass};

#[test]
fn liberties_pay_by_length_and_keep_riding_time() {
    for (flag, rc, kind, field) in [
        (0, RoadClass::Residential, Liberty::WrongWay, "alleycat_wrong_way"),
        (W3_FOOTWAY, RoadClass::Footway, Liberty::Footway, "alleycat_footway"),
        (W3_ALLEY, RoadClass::Service, Liberty::Alley, "alleycat_alley"),
        (W3_PRIVATE, RoadClass::Service, Liberty::Private, "alleycat_private"),
        (W3_PEDESTRIAN, RoadClass::Pedestrian, Liberty::Pedestrian, "alleycat_pedestrian"),
    ] {
        let mut n = Network::new(&[[0, 0], [1000, 0], [3000, 0]]);
        for (a, b) in [(0, 1), (1, 2)] {
            let s = n.edge(a, b);
            s.way.road_class = rc as u8;
            s.way.flags3 = flag;
            if flag == 0 {
                s.way.flags = graph::W_BIKE | graph::W_BIKE_BWD;
            }
            if flag == W3_PRIVATE || flag == W3_FOOTWAY {
                s.way.flags = 0;
            }
            s.way.bike_speed_fwd = 4.0;
            s.riding_speed = Some((12.0, 12.0));
        }
        let g = n.build();
        assert_eq!(liberties(&g, 0).collect::<Vec<_>>(), [kind]);
        let p = |factor| Params::builtin("scofflaw", Some(&serde_json::json!({field: factor}).to_string())).unwrap();
        let ordinary = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        if flag == W3_PRIVATE || flag == W3_FOOTWAY {
            assert!(!ordinary.usable(0) && !bike_usable(&g, 0));
        }
        let full = Metric::lazy(&g, p(1.0));
        let half = Metric::lazy(&g, p(0.5));
        if flag == 0 {
            assert_eq!(full.seconds(1), ordinary.seconds(1), "the permitted direction keeps its normal speed");
        }
        for de in [0, 2] {
            close(full.seconds(de) as f64, g.edge_len[(de / 2) as usize] as f64 / (12.0 / 3.6), "riding time");
            assert_eq!(full.seconds(de), half.seconds(de));
            let distance_cost = g.edge_len[(de / 2) as usize] * full.p.distance_influence / 1000.0;
            close(
                (half.weight(de) - distance_cost) as f64,
                2.0 * (full.weight(de) - distance_cost) as f64,
                "priority factor",
            );
        }
        close(
            (half.weight(2) - full.weight(2)) as f64,
            2.0 * (half.weight(0) - full.weight(0)) as f64,
            "cost grows with length",
        );
    }
}

#[test]
fn wrong_way_is_quiet_only_and_stairs_keep_the_bike_cost() {
    for level in [QUIET, MODERATE, BUSY] {
        let mut n = Network::new(&[[0, 0], [1000, 0]]);
        let w = &mut n.edge(0, 1).way;
        w.flags = graph::W_BIKE | graph::W_BIKE_FWD;
        w.level = level;
        let g = n.build();
        let m = Metric::lazy(&g, Params::builtin("scofflaw", None).unwrap());
        assert!(m.usable(0));
        // Ridden the wrong way only on a quiet street; on a busier one,
        // Alleycat does what an ordinary bike does there (here, pushing).
        let direct = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        if level == QUIET {
            assert!(m.usable(1) && m.seconds(1) < direct.seconds(1).max(f32::MAX / 2.0));
        } else {
            assert_eq!(m.usable(1), direct.usable(1));
            assert_eq!(m.seconds(1), direct.seconds(1));
        }
    }
    for flag in [0, W3_CLOSED] {
        let mut n = Network::new(&[[0, 0], [1000, 0]]);
        let s = n.edge(0, 1);
        s.way.road_class = RoadClass::Steps as u8;
        s.way.bike_speed_fwd = 2.0;
        s.way.bike_speed_bwd = 2.0;
        s.way.flags3 = flag;
        let g = n.build();
        let direct = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let m = Metric::lazy(&g, Params::builtin("scofflaw", None).unwrap());
        // Never stricter than an ordinary bike route, even where the build closed it to Alleycat.
        assert_eq!(m.usable(0), direct.usable(0));
        if flag == 0 {
            assert_eq!(m.weight(0), direct.weight(0));
            assert_eq!(m.seconds(0), direct.seconds(0));
            assert_eq!(liberties(&g, 0).collect::<Vec<_>>(), [Liberty::Stairs]);
        }
    }
}

#[test]
fn alleycat_bounds_cover_large_factors_and_hills() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0]]);
    let s = n.edge(0, 1);
    s.way.flags = graph::W_BIKE | graph::W_BIKE_BWD;
    s.way.flags3 = W3_PRIVATE | W3_FOOTWAY | W3_ALLEY | W3_PEDESTRIAN;
    s.way.road_class = RoadClass::Pedestrian as u8;
    s.way.bike_net = 4;
    s.riding_speed = Some((18.0, 18.0));
    s.climb.avg_slope = -8.0;
    n.edge(1, 2);
    let mut g = n.build();
    g.turn_bans = &[[0, 2]];
    g.node_flags = Box::leak(vec![0, u32::from(N_TURN_BAN), 0].into_boxed_slice());
    for hills in ["any", "avoid", "seek"] {
        let p = Params::builtin(
            "scofflaw",
            Some(
                &serde_json::json!({
                    "alleycat_wrong_way": 3, "alleycat_footway": 4, "alleycat_alley": 5,
                    "alleycat_private": 6, "alleycat_pedestrian": 7, "hills": hills,
                })
                .to_string(),
            ),
        )
        .unwrap();
        for m in [Metric::lazy(&g, p.clone()), Metric::cached(&g, p)] {
            assert!(m.min_per_m <= m.weight(0) / g.edge_len[0] + 1e-6);
            assert!(m.turn(0, 2).is_infinite());
            let mut turns = Vec::new();
            m.turns_from(0, &mut turns);
            assert!(turns[g.out_arcs(1).iter().position(|&de| de == 2).unwrap()].is_infinite());
            crate::compare(&g, &m, &at(&g, 0, 0.3), &at(&g, 1, 0.7), &mut sidewinder_core::search::Search::new(&g));
        }
    }
}

#[test]
fn alleycat_ignores_cargo_and_new_rider_but_keeps_hills() {
    assert!(Params::for_request("foot", "alleycat", false, false, "any", false, false).is_err());
    for hills in ["any", "avoid", "seek"] {
        let p = Params::for_request("bike", "alleycat", true, true, hills, true, false).unwrap();
        assert!(p.alleycat && !p.new_rider && !p.cargo && !p.step_free);
        assert_eq!(p.hills, hills);
        assert_eq!(p.hills_strength, if hills == "avoid" { 2.0 } else { 1.0 });
    }
}

#[test]
fn factors_cannot_turn_two_negative_penalties_into_a_shortcut() {
    assert!(Params::builtin("scofflaw", Some(r#"{"alleycat_wrong_way":-2,"alleycat_alley":-2}"#)).is_err());
}

#[test]
fn a_private_entrance_does_not_change_a_walks_curvature_preference() {
    let points = [[0, 0], [1000, 1000], [2000, 0]];
    let mut whole = Network::new(&points);
    let s = whole.edge(0, 2);
    s.shape = points.to_vec();
    s.way.road_class = RoadClass::Footway as u8;
    let whole = whole.build();
    let mut split = Network::new(&points);
    for (a, b) in [(0, 1), (1, 2)] {
        split.edge(a, b).way.road_class = RoadClass::Footway as u8;
    }
    let mut split = split.build();
    split.context_geom = Box::leak(Box::new(points));
    split.street_context = &[[0, 0, 3], [1, 0, 3]];
    for name in ["safer", "direct", "explore", "walk-chill", "walk-direct", "walk-explore"] {
        let p = Params::builtin(name, None).unwrap();
        let before = Metric::lazy(&whole, p.clone());
        let after = Metric::lazy(&split, p);
        for (a, b) in [(0, 2), (3, 1)] {
            assert_eq!(after.turn(a, b), 0.0, "{name}: no new turn on the same street");
            let mut turns = Vec::new();
            after.turns_from(a, &mut turns);
            let i = split.out_arcs(split.head(a)).iter().position(|&de| de == b).unwrap();
            assert_eq!(turns[i], 0.0);
            close((after.weight(a) + after.weight(b)) as f64, before.weight(a % 2) as f64, name);
        }
    }
}
