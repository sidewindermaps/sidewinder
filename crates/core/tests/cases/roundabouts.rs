use crate::support::{Network, at, plain};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph::{Graph, W_BIKE, W_BIKE_FWD, W_FOOT, W_ROUNDABOUT};
use sidewinder_core::instructions::{USE_ROUNDABOUT, instructions};
use sidewinder_core::route::assemble;
use sidewinder_core::search::Found;

/// A roundabout traffic goes round clockwise (north, east, south, west), as
/// in Britain and Japan. Arms: from the north, two-way (edge 0); to the
/// east, a footpath bikes may not use (edge 5); south and west, two-way
/// (edges 6 and 7).
fn roundabout() -> Graph {
    let mut n = Network::new(&[[0, 1000], [1000, 0], [0, -1000], [-1000, 0], [0, 5000], [5000, 0], [0, -5000], [-5000, 0]]);
    n.edge(4, 0);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        n.edge(a, b).way.flags = W_BIKE | W_BIKE_FWD | W_ROUNDABOUT;
    }
    n.edge(1, 5).way.flags = W_FOOT;
    n.edge(2, 6);
    n.edge(3, 7);
    n.build()
}

#[test]
fn exits_count_only_ways_out_and_not_the_way_in() {
    let g = roundabout();
    let m = Metric::cached(&g, plain());
    assert!(!m.usable(5 * 2), "no bikes on the east arm");
    // In from partway along the north arm, round past the east arm (no way
    // out by bike) and the south arm (exit 1), and out on the west (exit 2).
    let found = Found {
        sides: Vec::new(),
        weight: 0.0,
        des: vec![0, 2, 4, 6, 14],
        same_edge: false,
        settled: 0,
    };
    let r = assemble(&g, &m, &found, &at(&g, 0, 0.5), &at(&g, 7, 0.5));
    let steps = instructions(&g, &m, &r);
    let round: Vec<_> = steps.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1);
    assert_eq!(round[0].text(), "At roundabout, take exit 2");
}
