//! Squares whose streets have no elevation (`sidewinder holes`).
use sidewinder_core::test_support as support;

use sidewinder_core::elevation_holes;
use support::Network;

/// A street along 38.5° N from 91.5° W to 90.5° W, every 0.05°: half in the
/// square at 91° W (its south-west corner -92), half in the one at 90° W (-91).
fn street() -> sidewinder_core::graph::Graph {
    let nodes: Vec<[i32; 2]> = (0..=20).map(|i| [-915_000_000 + i * 500_000, 385_000_000]).collect();
    let mut n = Network::new(&nodes);
    for i in 0..20 {
        n.edge(i, i + 1);
    }
    n.build()
}

#[test]
fn a_square_without_elevation_fails_and_a_partial_one_does_not() {
    let mut g = street();
    // Every point west of 91° W loses its elevation, and one stretch east of it.
    let mut ele = g.geom_ele.to_vec();
    for e in 0..g.n_edges() {
        let (a, b) = (g.edge_geom[e] as usize, g.edge_geom[e + 1] as usize);
        let west = g.geom[a][0] < -910_000_000 && g.geom[b - 1][0] <= -910_000_000;
        if west || e == 15 {
            ele[a..b].fill(i16::MIN);
        }
    }
    g.geom_ele = Box::leak(ele.into_boxed_slice());
    let squares = elevation_holes::squares(&g);
    assert_eq!(squares.iter().map(|s| (s.lat, s.lon)).collect::<Vec<_>>(), [(38, -92), (38, -91)]);
    let (west, east) = (&squares[0], &squares[1]);
    assert!((west.km - 43.6).abs() < 1.0 && (east.km - 43.6).abs() < 1.0, "{} {}", west.km, east.km);
    assert!(west.missing_share() > 0.999 && west.fails(10.0), "no elevation at all");
    assert!(
        east.missing_share() > 0.05 && east.missing_share() < 0.2 && !east.fails(10.0),
        "partly: {}",
        east.missing_share()
    );
    assert!(!west.fails(50.0), "under the street length that counts");
}

/// A ferry over open sea has no elevation tile to fetch: its square never
/// fails, however long the crossing, and its kilometres are reported apart.
#[test]
fn ferries_without_elevation_never_fail_a_square() {
    let nodes: Vec<[i32; 2]> = (0..=20).map(|i| [-915_000_000 + i * 500_000, 385_000_000]).collect();
    let mut n = Network::new(&nodes);
    for i in 0..20 {
        let s = n.edge(i, i + 1);
        if i < 10 {
            s.way.flags |= sidewinder_core::graph::W_FERRY;
        }
    }
    let mut g = n.build();
    let mut ele = g.geom_ele.to_vec();
    for e in 0..g.n_edges() {
        if g.way_of(e as u32 * 2).has(sidewinder_core::graph::W_FERRY) {
            let (a, b) = (g.edge_geom[e] as usize, g.edge_geom[e + 1] as usize);
            ele[a..b].fill(i16::MIN);
        }
    }
    g.geom_ele = Box::leak(ele.into_boxed_slice());
    let squares = elevation_holes::squares(&g);
    let west = &squares[0];
    assert_eq!((west.lat, west.lon), (38, -92));
    assert_eq!(west.km, 0.0, "no streets in the sea square");
    assert!((west.ferry_km - 43.6).abs() < 1.0 && (west.ferry_missing_km - west.ferry_km).abs() < 1e-9);
    assert!(squares.iter().all(|s| !s.fails(10.0)));
}

#[test]
fn elevation_everywhere_fails_nothing() {
    let g = street();
    assert!(elevation_holes::squares(&g).iter().all(|s| s.missing_km == 0.0 && !s.fails(0.0)));
}
