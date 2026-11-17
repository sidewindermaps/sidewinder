use crate::support::{Network, at};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::search::Search;

fn point(x: f64, y: f64) -> [i32; 2] {
    [
        (-90.0e7 + x / (38_f64.to_radians().cos() * 111320.0) * 1e7).round() as i32,
        (38.0e7 + y / 110540.0 * 1e7).round() as i32,
    ]
}

/// A walk between two spurs: straight along 300 m beside a busy street on a
/// vibrant block, or round by a quiet vibrant one, 8% longer.
#[test]
fn a_busy_street_on_a_vibrant_block_costs_a_little() {
    let mut n = Network::new(&[point(-50.0, 0.0), point(0.0, 0.0), point(300.0, 0.0), point(350.0, 0.0), point(150.0, 60.0)]);
    n.edge(0, 1);
    n.edge(1, 2).area = graph::AREA_BUSY | graph::AREA_VIBRANT;
    n.edge(2, 3);
    n.edge(1, 4).area = graph::AREA_VIBRANT;
    n.edge(4, 2).area = graph::AREA_VIBRANT;
    let g = n.build();
    let (src, dst) = (at(&g, 0, 0.0), at(&g, 2, 1.0));
    let takes_busy = |p: Params| {
        let m = Metric::lazy(&g, p);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        found.des.iter().any(|&de| de >> 1 == 1)
    };
    for model in ["walk-chill", "walk-explore"] {
        let p = Params::builtin(model, None).unwrap();
        assert_eq!(p.vibrant_busy_factor, 0.8, "{model}");
        assert!(!takes_busy(p.clone()), "{model}: round by the quiet block");
        assert!(takes_busy(Params { vibrant_busy_factor: 1.0, ..p }), "{model}: before #36, straight on");
    }
    assert_eq!(
        Params::builtin("walk-direct", None).unwrap().vibrant_busy_factor,
        1.0,
        "Direct walks don't mind"
    );
}

/// Two ways between two spurs: straight along 300 m, or round past a sight,
/// 10% longer (#128). Explore and wander go round for a sight; Calm,
/// Direct and Chill never do, and nobody goes round without one.
#[test]
fn explore_and_wander_go_past_a_sight() {
    let goes_round = |grade: u8, model: &str| {
        let mut n = Network::new(&[point(-50.0, 0.0), point(0.0, 0.0), point(300.0, 0.0), point(350.0, 0.0), point(150.0, 69.0)]);
        n.edge(0, 1);
        n.edge(1, 2);
        n.edge(2, 3);
        n.edge(1, 4).area = grade << graph::AREA_SIGHT_SHIFT;
        n.edge(4, 2).area = grade << graph::AREA_SIGHT_SHIFT;
        let g = n.build();
        let (src, dst) = (at(&g, 0, 0.0), at(&g, 2, 1.0));
        let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        found.des.iter().any(|&de| de >> 1 == 3)
    };
    let top = graph::grade_of_score(10.0);
    for model in ["explore", "walk-explore"] {
        assert!(goes_round(top, model), "{model}: round past a detourScore 10");
        assert!(!goes_round(0, model), "{model}: straight on without a sight");
    }
    for model in ["safer", "direct", "walk-chill", "walk-direct"] {
        assert!(!goes_round(top, model), "{model} doesn't mind sights");
    }
}
