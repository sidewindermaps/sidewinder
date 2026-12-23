//! Bridge outlines through the real PBF importer, graph and instructions.
use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    graph::Graph,
    instructions,
    search::{Search, Snap},
};
use sidewinder_osm::test_support as pbf;
use std::path::Path;

fn build(path: &Path) -> Graph {
    sidewinder_build::build(Extract::read_on(path, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap(), None)
        .unwrap()
        .0
}
fn name(g: &Graph, id: i64) -> &str {
    g.name(g.ways_iter().find(|w| w.osm_id == id).unwrap().name)
}
fn snap(g: &Graph, way: i64) -> Snap {
    let edge = (0..g.n_edges()).find(|&e| g.way_of(e as u32 * 2).osm_id == way).unwrap() as u32;
    Snap {
        edge,
        frac: 0.5,
        point: sidewinder_core::geo::interpolate(g.coord(g.edge_from(edge as usize)), g.coord(g.edge_to(edge as usize)), 0.5),
        seg: 0,
        dist_m: 0.0,
        original: None,
        dir: None,
    }
}
#[test]
fn outline_changes_only_the_bridge_name_and_its_instruction() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bridge-names.osm.pbf");
    let mut g = build(&fixture);
    assert_eq!(g.n_edges(), 4, "outlines cannot create roads");
    assert_eq!(name(&g, 101), "Test International Bridge");
    assert_eq!(name(&g, 100), "Approach");
    assert_eq!(name(&g, 102), "Exit");
    let answer = |g: &Graph| {
        let m = Metric::lazy(g, Params::builtin("direct", None).unwrap());
        let (a, b) = (snap(g, 100), snap(g, 102));
        let found = Search::new(g).route(g, &m, &a, &b).unwrap();
        let r = sidewinder_core::route::assemble(g, &m, &found, &a, &b);
        (r.distance, r.coords.clone(), instructions::instructions(g, &m, &r))
    };
    let (after_d, after_coords, after) = answer(&g);
    let mut ways: Vec<_> = g.ways_iter().collect();
    let wi = ways.iter().position(|w| w.osm_id == 101).unwrap();
    ways[wi].name = 0;
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let (before_d, before_coords, before) = answer(&g);
    assert_eq!(before_d, after_d);
    assert_eq!(before_coords, after_coords);
    assert_eq!(before.len(), after.len());
    let mut changed = 0;
    for (a, b) in before.iter().zip(&after) {
        assert_eq!((a.sign, a.from, a.to, a.distance, a.time), (b.sign, b.from, b.to, b.distance, b.time));
        if a.text() != b.text() {
            changed += 1;
            assert_eq!(a.text(), "Turn slight left");
            assert_eq!(b.text(), "Turn slight left onto Test International Bridge");
        }
    }
    assert_eq!(changed, 1);
}

fn variant(tags: &[(&str, &str)], line: &[(f64, f64)], hole: bool, conflict: bool, missing: bool, multipart: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    let at = |x: f64, y: f64| (-90.0 + x * 0.001, 38.0 + y * 0.001);
    for (id, (x, y)) in [
        (10, (0., 0.)),
        (11, (4., 0.)),
        (12, (4., 4.)),
        (13, (0., 4.)),
        (20, (1.5, 1.5)),
        (21, (2.5, 1.5)),
        (22, (2.5, 2.5)),
        (23, (1.5, 2.5)),
    ] {
        if missing && id == 12 {
            continue;
        }
        let (x, y) = at(x, y);
        p.node(id, x, y, &[]);
    }
    for (i, &(x, y)) in line.iter().enumerate() {
        let (x, y) = at(x, y);
        p.node(30 + i as i64, x, y, &[]);
    }
    p.way(100, &(0..line.len()).map(|i| 30 + i as i64).collect::<Vec<_>>(), tags);
    if multipart {
        p.way(200, &[10, 11, 12], &[]);
        p.way(201, &[10, 13, 12], &[]); // reversed second half
        let mut members = vec![(1, 200, "outer"), (1, 201, "outer")];
        if hole {
            p.way(202, &[20, 21, 22, 23, 20], &[]);
            members.push((1, 202, "inner"));
        }
        p.relation(
            300,
            &members,
            &[("type", "multipolygon"), ("man_made", "bridge"), ("name", "Outline"), ("layer", "1")],
        );
    } else {
        p.way(200, &[10, 11, 12, 13, 10], &[("man_made", "bridge"), ("name", "Outline"), ("layer", "1")]);
    }
    if conflict {
        p.way(203, &[10, 11, 12, 13, 10], &[("man_made", "bridge"), ("name", "Other"), ("layer", "1")]);
    }
    let f = pbf::File::new(&p.blocks());
    build(&f.0)
}
const BRIDGE: &[(&str, &str)] = &[("highway", "cycleway"), ("bridge", "yes"), ("layer", "1")];
#[test]
fn complete_outlines_only_preserve_names_and_reject_conflicting_structure() {
    for multipart in [false, true] {
        assert_eq!(name(&variant(BRIDGE, &[(0.5, 1.), (3.5, 1.)], true, false, false, multipart), 100), "Outline");
        for (key, value) in [
            ("name", "Own"),
            ("bridge:name", "Own"),
            ("layer", "2"),
            ("layer", "bad"),
            ("bridge", "no"),
            ("tunnel", "yes"),
            ("location", "underground"),
        ] {
            let mut t = BRIDGE.iter().copied().filter(|(k, _)| *k != key).collect::<Vec<_>>();
            t.push((key, value));
            let expected = if key == "name" || key == "bridge:name" { "Own" } else { "" };
            assert_eq!(
                name(&variant(&t, &[(0.5, 1.), (3.5, 1.)], false, false, false, multipart), 100),
                expected,
                "{key}"
            );
        }
        for (line, conflict, missing) in [
            (&[(0.5, 1.), (4.5, 1.)][..], false, false),
            (&[(0., 1.), (0., 3.)], false, false),
            (&[(0.5, 1.), (3.5, 1.)], true, false),
            (&[(0.5, 1.), (3.5, 1.)], false, true),
        ] {
            assert_eq!(name(&variant(BRIDGE, line, false, conflict, missing, multipart), 100), "");
        }
    }
    // Both endpoints inside the outer, but the segment crosses a hole.
    assert_eq!(name(&variant(BRIDGE, &[(0.5, 2.), (3.5, 2.)], true, false, false, true), 100), "");
}

#[test]
fn seam_outline_works_but_an_adjacent_named_deck_is_not_a_donor() {
    for outline in [false, true] {
        let mut p = pbf::Pbf::default();
        for (id, x, y) in [
            (1, 179.999, 0.001),
            (2, -179.999, 0.001),
            (10, 179.998, 0.0),
            (11, -179.998, 0.0),
            (12, -179.998, 0.004),
            (13, 179.998, 0.004),
        ] {
            p.node(id, x, y, &[]);
        }
        // No explicit layer on the path is not evidence of a mismatch.
        p.way(100, &[1, 2], &[("highway", "cycleway"), ("bridge", "yes")]);
        p.way(
            101,
            &[1, 2],
            &[("highway", "motorway"), ("foot", "yes"), ("bridge", "yes"), ("bridge:name", "Deck Name")],
        );
        if outline {
            p.way(200, &[10, 11, 12, 13, 10], &[("man_made", "bridge"), ("name", "Seam Bridge"), ("layer", "1")]);
        }
        let f = pbf::File::new(&p.blocks());
        let g = build(&f.0);
        assert_eq!(name(&g, 100), if outline { "Seam Bridge" } else { "" });
        assert_eq!(name(&g, 101), "Deck Name");
    }
}
