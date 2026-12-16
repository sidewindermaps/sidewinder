use super::support::{Network, at, close, plain};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{Graph, W_FERRY};
use sidewinder_core::instructions::{FERRY, FINISH, instructions};
use sidewinder_core::route::assemble;
use sidewinder_core::search::Found;

fn crossing(named: bool) -> Graph {
    let mut n = Network::new(&[[0, 0], [10000, 0], [10000, 10000], [20000, 10000], [20000, 20000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
        let w = &mut n.edge(a, b).way;
        if a == 1 || a == 2 {
            w.flags |= W_FERRY;
        }
        if named {
            w.name = if a == 1 || a == 2 { 1 } else { 2 };
        }
    }
    let mut g = n.build();
    g.str_bytes = b"Harbor FerryPier Road";
    g.str_offsets = &[0, 0, 12, 21];
    g
}

#[test]
fn boarding_crossing_and_landing_have_their_own_steps() {
    for named in [false, true] {
        let g = crossing(named);
        for params in [plain(), Params::builtin("walk-direct", None).unwrap()] {
            let m = Metric::cached(&g, params);
            let found = Found {
                sides: Vec::new(),
                weight: 0.0,
                des: vec![0, 2, 4, 6],
                same_edge: false,
                settled: 0,
            };
            let r = assemble(&g, &m, &found, &at(&g, 0, 0.5), &at(&g, 3, 0.5));
            let steps = instructions(&g, &m, &r);
            assert_eq!(steps.iter().map(|s| s.sign).collect::<Vec<_>>(), [0, FERRY, 0, FINISH]);
            assert_eq!(steps[1].text(), if named { "Take the ferry Harbor Ferry" } else { "Take the ferry" });
            assert_eq!(steps[2].text(), if named { "Leave the ferry onto Pier Road" } else { "Leave the ferry" });
            assert_eq!((steps[1].from, steps[1].to), (r.piece_first[1], r.piece_first[3]));
            close(steps[1].distance, r.pieces[1].len + r.pieces[2].len, "crossing length");
            close(steps[1].time, r.pieces[1].secs + r.pieces[2].secs, "crossing time");
            close(steps.iter().map(|s| s.distance).sum(), r.distance, "step lengths");
        }
    }
}

#[test]
fn a_trip_starting_or_ending_on_the_ferry_keeps_its_partial_crossing() {
    let g = crossing(true);
    let m = Metric::cached(&g, plain());
    for (first, last) in [(0, 2), (1, 3), (1, 2), (1, 1)] {
        let found = Found {
            sides: Vec::new(),
            weight: 0.0,
            des: (first..=last).map(|e| e * 2).collect(),
            same_edge: first == last,
            settled: 0,
        };
        let r = assemble(&g, &m, &found, &at(&g, first, 0.25), &at(&g, last, 0.75));
        let steps = instructions(&g, &m, &r);
        let boarding: Vec<_> = steps.iter().filter(|s| s.text().starts_with("Take the ferry")).collect();
        assert_eq!(boarding.len(), 1);
        assert_eq!(boarding[0].sign, FERRY);
        assert_eq!(steps.iter().any(|s| s.text().starts_with("Leave the ferry")), last == 3);
        close(steps.iter().map(|s| s.distance).sum(), r.distance, "partial step lengths");
    }
}
