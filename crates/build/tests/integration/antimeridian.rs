//! Exact seam aliases through the PBF reader, build, and bike/walk search.
use sidewinder_osm::test_support as pbf;

use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    geo::interpolate,
    graph::Graph,
    search::{Search, Snap},
};
use std::path::Path;

fn build(path: &Path) -> Graph {
    let ex = Extract::read_on(path, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}

fn snap(g: &Graph, way: i64) -> Snap {
    let edge = (0..g.n_edges()).find(|&e| g.way_of(e as u32 * 2).osm_id == way).unwrap() as u32;
    Snap {
        edge,
        frac: 0.5,
        point: interpolate(g.coord(g.edge_from(edge as usize)), g.coord(g.edge_to(edge as usize)), 0.5),
        seg: 0,
        dist_m: 0.0,
        original: None,
        dir: None,
    }
}

fn connected(g: &Graph, model: &str, reverse: bool) -> bool {
    let m = Metric::lazy(g, Params::builtin(model, None).unwrap());
    let (a, b) = if reverse { (1201723816, 188268745) } else { (188268745, 1201723816) };
    let route = Search::new(g).route(g, &m, &snap(g, a), &snap(g, b));
    if let Some(found) = &route {
        let r = sidewinder_core::route::assemble(g, &m, found, &snap(g, a), &snap(g, b));
        assert!(
            r.distance > 100.0 && r.distance < 110.0,
            "short crossing, not a world-sized segment: {}",
            r.distance
        );
    }
    route.is_some()
}

#[test]
fn taveuni_duplicate_ends_connect_for_bikes_and_walkers_both_ways() {
    let g = build(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/antimeridian.osm.pbf"));
    assert_eq!(g.n_nodes(), 3);
    assert_eq!(g.n_edges(), 2);
    for model in ["safer", "direct", "explore", "walk-chill", "walk-direct", "walk-explore"] {
        for reverse in [false, true] {
            assert!(connected(&g, model, reverse), "{model} {reverse}");
        }
    }
}

fn variant(west: f64, east: f64, east_lat: f64, tags: &[(&str, &str)], node_tags: &[(&str, &str)], extra: u8, via: Option<i64>) -> Graph {
    let mut p = pbf::Pbf::default();
    p.node(1, west - 0.001, -16.793516, &[]);
    p.node(2, east + 0.001, east_lat, &[]);
    p.node(1988843413, east, east_lat, node_tags);
    p.node(1988920972, west, -16.793516, &[]);
    if extra != 0 {
        p.node(3, east, east_lat, &[]);
        p.node(4, east + 0.002, east_lat, &[]);
    }
    p.way(188268745, &[1, 1988920972], &[("highway", "tertiary"), ("name", "West Coast Road")]);
    p.way(1201723816, &[1988843413, 2], tags);
    if extra != 0 {
        p.way(1201723817, &[if extra == 1 { 3 } else { 1988843413 }, 4], tags);
    }
    if let Some(via) = via {
        p.relation(
            10,
            &[(1, 188268745, "from"), (0, via, "via"), (1, 1201723816, "to")],
            &[("type", "restriction"), ("restriction", "no_straight_on")],
        );
    }
    let f = pbf::File::new(&p.blocks());
    build(&f.0)
}

const TAGS: &[(&str, &str)] = &[("highway", "tertiary"), ("name", "West Coast Road")];

#[test]
fn near_seam_and_ordinary_coincident_nodes_are_not_joined() {
    for (w, e, lat) in [
        (179.9999999, -180.0, -16.793516),
        (180.0, -179.9999999, -16.793516),
        (180.0, -180.0, -16.7935161),
        (90.0, 90.0, -16.793516),
    ] {
        let g = variant(w, e, lat, TAGS, &[], 0, None);
        assert!(!connected(&g, "direct", false));
        assert!(!connected(&g, "walk-direct", false));
    }
}

#[test]
fn incompatible_structures_names_and_tagged_nodes_stay_separate() {
    for (key, value) in [
        ("layer", "1"),
        ("level", "1"),
        ("bridge", "yes"),
        ("tunnel", "yes"),
        ("location", "underground"),
        ("indoor", "yes"),
    ] {
        let mut tags = TAGS.to_vec();
        tags.push((key, value));
        assert!(!connected(&variant(180.0, -180.0, -16.793516, &tags, &[], 0, None), "direct", false), "{key}");
    }
    for tags in [&[("highway", "tertiary"), ("name", "Another Road")][..], &[("highway", "tertiary")][..]] {
        assert!(!connected(&variant(180.0, -180.0, -16.793516, tags, &[], 0, None), "direct", false));
    }
    for tags in [&[("barrier", "gate"), ("access", "private")][..], &[("level", "1")][..]] {
        assert!(!connected(&variant(180.0, -180.0, -16.793516, TAGS, tags, 0, None), "walk-direct", false));
    }
}

#[test]
fn multiple_matches_and_already_shared_endpoints_stay_separate() {
    for extra in [1, 2] {
        assert!(!connected(&variant(180.0, -180.0, -16.793516, TAGS, &[], extra, None), "direct", false));
    }
}

#[test]
fn turn_restrictions_on_either_original_node_survive_the_join() {
    for via in [1988843413, 1988920972] {
        let g = variant(180.0, -180.0, -16.793516, TAGS, &[], 0, Some(via));
        assert_eq!(g.n_nodes(), 3);
        assert_eq!(g.turn_bans.len(), 1);
        assert!(!connected(&g, "direct", false));
        assert!(connected(&g, "direct", true));
        assert!(connected(&g, "walk-direct", false));
    }
}

#[test]
fn interior_seam_nodes_and_same_side_duplicates_stay_separate() {
    for interior in [false, true] {
        let mut p = pbf::Pbf::default();
        p.node(1, 179.999, -16.793516, &[]);
        p.node(2, if interior { -179.999 } else { 179.998 }, -16.793516, &[]);
        p.node(3, -179.998, -16.794, &[]);
        p.node(1988843413, if interior { -180.0 } else { 180.0 }, -16.793516, &[]);
        p.node(1988920972, 180.0, -16.793516, &[]);
        // Deliberately reverse way-id order to exercise the import's reorder.
        p.way(1201723816, if interior { &[3, 1988843413, 2] } else { &[1988843413, 2] }, TAGS);
        p.way(188268745, &[1, 1988920972], TAGS);
        let f = pbf::File::new(&p.blocks());
        let g = build(&f.0);
        assert!(!connected(&g, "direct", false));
        assert!(!connected(&g, "walk-direct", false));
    }
}
