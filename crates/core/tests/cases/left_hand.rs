use crate::support::Network;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{Graph, W3_LEFT_HAND};
use sidewinder_core::kinds::BUSY;

/// A quiet street from the south meeting a busy one at a T: directed 0 comes
/// up to the junction, 2 turns left (west) onto the busy street, 4 right (east).
fn t_junction(left_hand: bool) -> Graph {
    let mut n = Network::new(&[[0, 0], [0, 10000], [-10000, 10000], [10000, 10000]]);
    n.edge(0, 1);
    n.edge(1, 2).way.level = BUSY;
    n.edge(1, 3).way.level = BUSY;
    if left_hand {
        for s in &mut n.streets {
            s.way.flags3 |= W3_LEFT_HAND;
        }
    }
    n.build()
}

#[test]
fn the_turn_across_traffic_is_the_right_one_where_traffic_drives_on_the_left() {
    let calm = Params::builtin("safer", None).unwrap();
    // Joining the busy street costs the same either way; crossing its traffic costs more.
    let (turn, across) = (calm.left + calm.enter_busy, calm.left_across_busy);
    assert_eq!(calm.right, calm.left, "the plain turn costs are the same either way");
    for (left_hand, left, right) in [(false, turn + across, turn), (true, turn, turn + across)] {
        let g = t_junction(left_hand);
        let m = Metric::cached(&g, calm.clone());
        assert_eq!(m.turn(0, 2), left, "left turn, left-hand traffic: {left_hand}");
        assert_eq!(m.turn(0, 4), right, "right turn, left-hand traffic: {left_hand}");
        // turns_from prices every turn at the junction at once, the same way.
        let mut costs = Vec::new();
        m.turns_from(0, &mut costs);
        for (&arc, &cost) in g.out_arcs(1).iter().zip(&costs) {
            assert_eq!(cost, m.turn(0, arc), "arc {arc}, left-hand traffic: {left_hand}");
        }
    }
}
