use sidewinder_core::test_support as support;

use sidewinder_core::{
    cost::{Metric, Params},
    crossings::Index,
    geo::{longitude_delta, wrap_longitude},
    graph::{self, Graph},
    kinds::{BUSY, N_SIGNALS, N_STOP, N_STOP_ALL, RoadClass},
    snap::{MIN_NETWORK_EDGES, Snapper},
};
use support::Network;

fn point(lon: f64, x: f64, y: f64) -> [i32; 2] {
    [(wrap_longitude(lon + x) * 1e7).round() as i32, (y * 1e7).round() as i32]
}

#[test]
fn snapping_projects_the_short_segment_and_searches_across_the_seam() {
    for (a, b, query, expected, frac) in [
        (179.9999, -179.9999, 180.0, 180.0, 0.5),
        (179.9999, -179.9999, -180.0, 180.0, 0.5),
        (-179.9999, 179.9999, 179.99995, 179.99995, 0.75),
        // Neither endpoint crosses: pruning must still find the far-side box.
        (179.999, 179.9999, -179.99995, 179.9999, 1.0),
        (-179.999, -179.9999, 179.99995, -179.9999, 1.0),
    ] {
        let mut n = Network::new(&[point(a, 0.0, 0.0), point(b, 0.0, 0.0)]);
        for _ in 0..MIN_NETWORK_EDGES {
            n.edge(0, 1);
        }
        let g = n.build();
        let m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let s = Snapper::new(&g).snap(&g, &m, [query, 0.0], 25.0).expect("a nearby short arc");
        assert!(longitude_delta(s.point[0], expected).abs() < 1e-8, "{s:?}");
        assert!((s.frac - frac).abs() < 1e-6, "{s:?}");
    }
}

fn busy_cross(lon: f64, flag: u16) -> Graph {
    let mut n = Network::new(&[
        point(lon, -0.001, 0.0),
        point(lon, 0.0, 0.0),
        point(lon, 0.001, 0.0),
        point(lon, 0.0, -0.001),
        point(lon, 0.0, 0.001),
        point(lon, 0.0002, 0.0),
    ]);
    for (a, b) in [(0, 1), (1, 2), (3, 1), (1, 4)] {
        n.edge(a, b).way.level = BUSY;
    }
    n.flags[5] = flag;
    // No stored bits: the junction's lights are worked out, as a rebuilt map stores them.
    n.build()
}

#[test]
fn signal_and_stop_turn_prices_use_short_distances_on_existing_maps() {
    let p = Params::builtin("safer", Some(r#"{"through_busy":40,"through_busy_light":12,"cross_stop_all_factor":0.5}"#)).unwrap();
    for flag in [N_SIGNALS, N_STOP | N_STOP_ALL] {
        let (base, seam) = (busy_cross(0.0, flag), busy_cross(179.9999, flag));
        for cached in [false, true] {
            let metric = |g| if cached { Metric::cached(g, p.clone()) } else { Metric::lazy(g, p.clone()) };
            let (a, b) = (metric(&base), metric(&seam));
            assert_eq!(a.turn(0, 2), b.turn(0, 2));
            let mut zero = p.clone();
            zero.through_busy = 0.0;
            zero.through_busy_light = 0.0;
            let extra = b.turn(0, 2) - Metric::lazy(&seam, zero).turn(0, 2);
            assert_eq!(extra, if flag == N_SIGNALS { 12.0 } else { 20.0 });
            let mut turns = Vec::new();
            b.turns_from(0, &mut turns);
            assert_eq!(turns[seam.out_arcs(1).iter().position(|&a| a == 2).unwrap()], b.turn(0, 2));
        }
    }
}

#[test]
fn old_maps_keep_lending_their_stored_signal_bits() {
    // Today's maps stored bits under the same rules label: they are trusted
    // until the weekly rebuild, rather than rescanned at every first trip.
    let p = Params::builtin("safer", Some(r#"{"through_busy":40,"through_busy_light":12}"#)).unwrap();
    let mut g = busy_cross(179.9999, N_SIGNALS);
    g.meta = br#"{"near_signals":{"radius":25.0,"rules":1}}"#;
    g.near_signals = &[0];
    let mut zero = p.clone();
    zero.through_busy = 0.0;
    zero.through_busy_light = 0.0;
    assert_eq!(Metric::lazy(&g, p).turn(0, 2) - Metric::lazy(&g, zero).turn(0, 2), 40.0);
}

#[test]
fn crossing_geometry_lights_stops_and_stored_grids_agree_across_the_seam() {
    for flag in [N_SIGNALS, N_STOP | N_STOP_ALL] {
        for lon in [0.0, 179.9999, -179.9999] {
            let mut n = Network::new(&[point(lon, -0.002, 0.0), point(lon, 0.002, 0.0), point(lon, 0.0002, 0.0001)]);
            let w = &mut n.edge(0, 1).way;
            w.level = BUSY;
            w.road_class = RoadClass::Primary as u8;
            n.flags[2] = flag;
            let g = n.build();
            let x = wrap_longitude(lon + 0.0001);
            let line = [[x, -0.001], [x, 0.001]];
            let index = Index::from_graph(&g);
            assert!(index.entries()[0] < 100, "the seam segment occupies local cells");
            let hits = index.crossings(&g, &line);
            assert_eq!(hits.len(), 1, "longitude {lon}");
            assert_eq!(hits[0].light, flag == N_SIGNALS);
            assert_eq!(hits[0].stop, if flag == N_SIGNALS { None } else { Some("all") });
            assert!(longitude_delta(hits[0].coord[0], x).abs() < 1e-5);
            assert_eq!(hits[0].coord[1], 0.0);
            let path = std::env::temp_dir().join(format!("sidewinder-seam-{lon}-{flag}-{}.swmap", std::process::id()));
            graph::save(&g, &path).unwrap();
            let mapped = graph::load(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let stored = Index::from_graph(&mapped);
            assert_eq!(stored.bytes(), 0);
            assert_eq!(stored.lists(), index.lists());
        }
    }
}

#[test]
fn an_isolated_light_that_rounds_to_the_seam_is_found() {
    let mut n = Network::new(&[point(179.99998, 0.0, -0.001), point(179.99998, 0.0, 0.001), point(179.9999999, 0.0, 0.0)]);
    let w = &mut n.edge(0, 1).way;
    w.level = BUSY;
    w.road_class = RoadClass::Primary as u8;
    n.flags[2] = N_SIGNALS;
    let g = n.build();
    assert!(g.longitude_span() < 1.0);
    let index = Index::from_graph(&g);
    assert!(index.entries()[0] > 0);
    let hits = index.crossings(&g, &[[179.999, 0.0], [-179.999, 0.0]]);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].light);
}
