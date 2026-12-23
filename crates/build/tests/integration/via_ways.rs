use sidewinder_build::osm::Extract;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::search::{Search, Snap, Tree};
use std::path::PathBuf;

fn extract() -> Extract {
    let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/via-ways.osm.pbf");
    let mut ex = Extract::read(&pbf, &std::env::temp_dir()).unwrap();
    assert_eq!(ex.restrictions.len(), 3);
    assert!(ex.restrictions[1].conditional);
    assert_eq!(ex.restrictions[2].except, "bus;bicycle");
    // The two other relations exercise parsing, then each test chooses the
    // rule to apply to the same street network.
    ex.restrictions.truncate(1);
    ex
}

fn build(kind: &str, except: &str) -> Graph {
    let mut ex = extract();
    assert_eq!(ex.restrictions.len(), 1);
    assert_eq!(ex.restrictions[0].via_ways, [20, 21]);
    ex.restrictions[0].kind = kind.into();
    ex.restrictions[0].except = except.into();
    let (g, stats) = sidewinder_build::build(ex, None).unwrap();
    assert_eq!(stats.restrictions.via.used, usize::from(except.is_empty()));
    assert_eq!(stats.restrictions.via.except_bicycle, usize::from(!except.is_empty()));
    g
}

fn snap(g: &Graph, way: i64, frac: f64) -> Snap {
    let e = (0..g.n_edges()).find(|&e| g.way_cold(g.edge_way(e)).osm_id() == way).unwrap() as u32;
    let a = g.coord(g.edge_from(e as usize));
    let b = g.coord(g.edge_to(e as usize));
    Snap {
        edge: e,
        frac,
        point: [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac],
        seg: 0,
        dist_m: 0.0,
        original: None,
        dir: None,
    }
}

fn ways(g: &Graph, des: &[u32]) -> Vec<i64> {
    des.iter().map(|&de| g.way_of(de).osm_id).collect()
}

#[test]
fn bike_avoids_the_whole_banned_sequence_but_walk_does_not() {
    let g = build("no_straight_on", "");
    for (model, banned) in [("bike-blank", true), ("safer", true), ("scofflaw", true), ("walk-direct", false)] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        let r = Search::new(&g).route(&g, &m, &snap(&g, 10, 0.5), &snap(&g, 30, 0.5)).unwrap();
        assert_eq!(ways(&g, &r.des).windows(4).any(|p| p == [10, 20, 21, 30]), !banned);
        // Starting within the via way has no prior from-way restriction.
        let r = Search::new(&g).route(&g, &m, &snap(&g, 20, 0.5), &snap(&g, 30, 0.5)).unwrap();
        assert_eq!(ways(&g, &r.des), [20, 21, 30]);
    }
}

#[test]
fn only_restriction_prevents_leaving_early_and_except_bicycle_keeps_the_direct_route() {
    for kind in ["only_straight_on", "no_straight_on"] {
        let g = build(kind, "bus; bicycle");
        assert!(!g.has_via_bans());
        let m = Metric::cached(&g, Params::builtin("bike-blank", None).unwrap());
        let r = Search::new(&g).route(&g, &m, &snap(&g, 10, 0.5), &snap(&g, 30, 0.5)).unwrap();
        assert_eq!(ways(&g, &r.des), [10, 20, 21, 30]);
    }
    let g = build("only_straight_on", "");
    let m = Metric::cached(&g, Params::builtin("bike-blank", None).unwrap());
    let r = Search::new(&g).route(&g, &m, &snap(&g, 10, 0.5), &snap(&g, 40, 0.5)).unwrap();
    let w = ways(&g, &r.des);
    let entered = w.windows(2).position(|p| p == [10, 20]).unwrap();
    assert_eq!(&w[entered..entered + 4], [10, 20, 21, 30]);
}

#[test]
fn detour_trees_agree_with_routes_in_both_directions_including_partial_via_edges() {
    for kind in ["no_straight_on", "only_straight_on"] {
        let g = build(kind, "");
        for model in ["bike-blank", "walk-direct"] {
            let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
            let mut search = Search::new(&g);
            for source in [10, 20, 21, 30, 40, 50, 60] {
                let a = snap(&g, source, 0.3);
                let mut forward = Tree::new(&g);
                forward.forward(&g, &m, &a, a.point, 1e8);
                for target in [10, 20, 21, 30, 40, 50, 60] {
                    let b = snap(&g, target, 0.7);
                    let r = search.route(&g, &m, &a, &b).unwrap();
                    let mut backward = Tree::new(&g);
                    backward.backward(&g, &m, &b, b.point, 1e8);
                    for (name, value) in [("forward", forward.to_point(&g, &m, &b)), ("backward", backward.from_point(&g, &m, &a))] {
                        let weight = value.unwrap().0;
                        assert!(
                            (weight - r.weight).abs() < 0.001 * r.weight.max(1.0),
                            "{kind} {model} {source}->{target} {name}: {weight} != {}",
                            r.weight
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn optional_sections_survive_a_file_round_trip() {
    let g = build("no_straight_on", "");
    let path = std::env::temp_dir().join(format!("sidewinder-via-{}.swmap", std::process::id()));
    graph::save(&g, &path).unwrap();
    let back = graph::load(&path).unwrap();
    assert_eq!(back.via_states, g.via_states);
    assert_eq!(back.via_turns, g.via_turns);
    assert_eq!(back.via_back, g.via_back);
    assert_eq!(back.via_clones, g.via_clones);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn unsupported_relations_are_counted_without_guessing() {
    for (kind, member_case, reason) in [
        ("no_right_turn_on_red", 0, "kind"),
        ("no_left_turn", 4, "kind"),
        ("no_straight_on", 1, "missing"),
        ("no_straight_on", 2, "malformed"),
        ("no_straight_on", 3, "disconnected"),
    ] {
        let mut ex = extract();
        let r = &mut ex.restrictions[0];
        r.kind = kind.into();
        match member_case {
            1 => r.via_ways.push(999),
            2 => r.ambiguous_members = true,
            3 => r.via_ways = vec![50],
            4 => r.conditional = true,
            _ => {}
        }
        let (g, stats) = sidewinder_build::build(ex, None).unwrap();
        let v = stats.restrictions.via;
        assert_eq!((v.used, v.skipped()), (0, 1), "{reason}");
        assert_eq!(
            match reason {
                "kind" => v.unknown_kind,
                "missing" => v.missing_way,
                "malformed" => v.malformed,
                _ => v.disconnected,
            },
            1
        );
        assert!(!g.has_via_bans());
    }
}
