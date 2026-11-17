//! Sidewalk facts survive the PBF reader and Hilbert way reordering, without
//! changing the ordinary graph. Includes malformed and mismatched sources.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    graph,
    search::sides::{ABSENT, ATTACHED, Facts, LEFT, RIGHT, UNKNOWN},
};

#[test]
fn sidewalks_from_pbf_keep_original_sides_and_default_graph_bytes() {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [(1, 0.0, 0.0), (2, 0.001, 0.0), (3, 0.002, 0.0), (4, 0.001, 0.001)] {
        p.node(id, x, y, &[]);
    }
    p.way(
        10,
        &[1, 2, 3],
        &[
            ("highway", "secondary"),
            ("sidewalk", "no"),
            ("sidewalk:both", "yes"),
            ("sidewalk:right", "separate"),
        ],
    );
    p.way(20, &[2, 4], &[("highway", "tertiary"), ("sidewalk", "left"), ("sidewalk:left", "unknown")]);
    let source = pbf::File::new(&p.blocks());
    let ex = Extract::read_on(&source.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    let (g, _) = sidewinder_build::build(ex, None).unwrap();
    let path = source.0.with_extension("sides");
    let map = source.0.with_extension("byway");
    graph::save(&g, &map).unwrap();
    let before = std::fs::read(&map).unwrap();
    sidewinder_build::sides::write(&g, &source.0, &path).unwrap();
    assert_eq!(std::fs::read(&map).unwrap(), before);
    let facts = Facts::load(&g, &path).unwrap();
    assert_eq!(g.way_sides, facts.ways, "the graph section supersedes the sidecar");
    for edge in 0..g.n_edges() as u32 {
        let expected = if g.way_of(edge * 2).osm_id == 10 {
            [ATTACHED, ABSENT]
        } else {
            [UNKNOWN, ABSENT]
        };
        assert_eq!([facts.side(&g, edge * 2, LEFT), facts.side(&g, edge * 2, RIGHT)], expected);
        assert_eq!([facts.side(&g, edge * 2 + 1, RIGHT), facts.side(&g, edge * 2 + 1, LEFT)], expected);
    }
    let empty = pbf::File::new(&pbf::Pbf::default().blocks());
    assert!(sidewinder_build::sides::write(&g, &empty.0, &path).is_err());
    // A failed read cannot replace a previously valid sidecar.
    assert_eq!(Facts::load(&g, &path).unwrap().ways, facts.ways);
    std::fs::write(&empty.0, b"corrupt PBF").unwrap();
    assert!(sidewinder_build::sides::write(&g, &empty.0, &path).is_err());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(map).unwrap();
}
