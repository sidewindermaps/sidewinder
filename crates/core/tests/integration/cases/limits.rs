use super::support::{Network, at, plain};
use sidewinder_core::{
    cost::Metric,
    search::{SearchControl, SearchStopped, Tree},
};
use std::sync::{Arc, atomic::AtomicBool};

#[test]
fn forward_and_backward_trees_report_exhaustion() {
    let mut n = Network::new(&(0..100).map(|i| [-900_000_000 + i * 1000, 380_000_000]).collect::<Vec<_>>());
    for i in 0..99 {
        n.edge(i, i + 1);
    }
    let g = n.build();
    let m = Metric::lazy(&g, plain());
    let src = at(&g, 0, 0.5);
    let dst = at(&g, 98, 0.5);
    let mut tree = Tree::new(&g);
    tree.control.max_settled = 3;
    tree.forward(&g, &m, &src, dst.point, 1e9);
    assert_eq!(tree.result(), Err(SearchStopped::Exhausted));
    assert_eq!(tree.settled, 3);
    tree.backward(&g, &m, &dst, src.point, 1e9);
    assert_eq!(tree.result(), Err(SearchStopped::Exhausted));
    assert_eq!(tree.settled, 3);
    tree.forward_time_to(&g, &m, &src, 1e9, &[dst]);
    assert_eq!(tree.result(), Err(SearchStopped::Exhausted));
}
#[test]
fn cancelled_tree_stops_before_settling_and_can_be_reused() {
    let mut n = Network::new(&[[-900_000_000, 380_000_000], [-899_990_000, 380_000_000]]);
    n.edge(0, 1);
    let g = n.build();
    let m = Metric::lazy(&g, plain());
    let src = at(&g, 0, 0.5);
    let mut tree = Tree::new(&g);
    tree.control = SearchControl {
        cancelled: Arc::new(AtomicBool::new(true)),
        ..SearchControl::default()
    };
    let started = std::time::Instant::now();
    tree.forward_time(&g, &m, &src, 1e9);
    assert_eq!(tree.result(), Err(SearchStopped::Cancelled));
    assert_eq!(tree.settled, 0);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    tree.backward(&g, &m, &src, src.point, 1e9);
    assert_eq!(tree.result(), Err(SearchStopped::Cancelled));
    tree.control = SearchControl::default();
    tree.forward_time(&g, &m, &src, 1e9);
    assert_eq!(tree.result(), Ok(()));
    assert!(tree.settled > 0);
}
