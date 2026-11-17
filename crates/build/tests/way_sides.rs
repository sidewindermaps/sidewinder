//! Dense sidewalk facts through both way permutations, country rereads,
//! route membership, the streaming writer and the core save/load path.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use graph::Side::{Absent, Attached, Unknown};
use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{graph, landmarks, sections};

#[test]
fn tags_country_network_and_both_way_orders_match_the_sidecar() {
    let cases: &[(&[(&str, &str)], u8)] = &[
        (&[], 0),
        (&[("sidewalk", "unknown")], 0),
        (&[("sidewalk", "yes")], 5),
        (&[("sidewalk", "both")], 5),
        (&[("sidewalk", "left")], 9),
        (&[("sidewalk", "right")], 6),
        (&[("sidewalk", "no")], 10),
        (&[("sidewalk", "none")], 10),
        (&[("sidewalk", "separate")], 10),
        (&[("sidewalk:left", "yes")], 1),
        (&[("sidewalk:right", "yes")], 4),
        (&[("sidewalk:left", "no")], 2),
        (&[("sidewalk:right", "separate")], 8),
        (&[("sidewalk:both", "yes")], 5),
        (&[("sidewalk:both", "no")], 10),
        (&[("sidewalk:both", "separate")], 10),
        (&[("sidewalk", "no"), ("sidewalk:both", "yes"), ("sidewalk:right", "separate")], 9),
        (&[("sidewalk", "both"), ("sidewalk:both", "separate"), ("sidewalk:left", "yes")], 9),
        (&[("sidewalk:both", "yes"), ("sidewalk:left", "unknown")], 4),
        (&[("sidewalk", "yes"), ("sidewalk:both", "unknown")], 0),
        (&[("sidewalk", "yes"), ("foot", "no")], 0),
        (&[("sidewalk", "left"), ("oneway:foot", "-1")], 9),
    ];
    for (x, y, reread) in [(13.4, 52.5, false), (-0.12, 51.5, true)] {
        for network in [false, true] {
            let mut p = pbf::Pbf::default();
            for i in 0..cases.len() {
                let x = x + (cases.len() - i) as f64 * 0.001;
                p.node((2 * i + 1) as i64, x, y, &[]);
                p.node((2 * i + 2) as i64, x, y + 0.0005, &[]);
            }
            // Reverse id order forces osm::by_id, then the Hilbert ordering
            // changes it again. Distinct asymmetric bytes expose a scramble.
            for (i, (tags, _)) in cases.iter().enumerate().rev() {
                let mut tags = tags.to_vec();
                tags.push(("highway", "residential"));
                let id = 100 + i as i64;
                p.way(id, &[(2 * i + 1) as i64, (2 * i + 2) as i64], &tags);
                if network {
                    p.bike_relation(1000 + id, id);
                }
            }
            let source = pbf::File::new(&p.blocks());
            let ex = Extract::read_on(&source.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
            assert_eq!(ex.countries.reread, if reread { cases.len() } else { 0 });
            let (g, _) = sidewinder_build::build(ex, None).unwrap();
            assert_eq!(g.way_sides.len(), g.ways.len());
            assert!(g.ways.windows(2).any(|w| w[0].osm_id > w[1].osm_id), "spatial reorder must run");
            for (i, w) in g.ways.iter().enumerate() {
                assert_eq!(w.bike_net > 0, network);
                assert_eq!(g.way_sides[i], cases[(w.osm_id - 100) as usize].1, "way {}", w.osm_id);
            }
            let path = source.0.with_extension("sides");
            sidewinder_build::sides::write(&g, &source.0, &path).unwrap();
            let sidecar = sidewinder_core::search::sides::Facts::load(&g, &path).unwrap();
            assert_eq!(sidecar.ways, g.way_sides);
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[test]
fn country_reread_clears_sides_when_walking_becomes_forbidden() {
    // Japan closes untagged cycleways to walkers. France closes trunks with
    // no attached sidewalk to both modes, retaining the way as crossing traffic.
    for (x, y, highway, sidewalk) in [(139.75, 35.68, "cycleway", "yes"), (2.35, 48.86, "trunk", "separate")] {
        let mut p = pbf::Pbf::default();
        p.node(1, x, y, &[]);
        p.node(2, x + 0.001, y, &[]);
        p.way(10, &[1, 2], &[("highway", highway), ("sidewalk", sidewalk)]);
        let source = pbf::File::new(&p.blocks());
        let ex = Extract::read(&source.0, &std::env::temp_dir()).unwrap();
        assert_eq!(ex.countries.reread, 1);
        let (g, _) = sidewinder_build::build(ex, None).unwrap();
        assert_eq!(g.ways.len(), 1);
        assert_eq!(g.ways[0].foot, 0);
        assert_eq!(g.way_sides, &[0]);
        let path = source.0.with_extension("sides");
        sidewinder_build::sides::write(&g, &source.0, &path).unwrap();
        assert_eq!(sidewinder_core::search::sides::Facts::load(&g, &path).unwrap().ways, g.way_sides);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn saves_dense_unknowns_and_loads_missing_malformed_and_future_facts() {
    let mut p = pbf::Pbf::default();
    p.node(1, 13.4, 52.5, &[]);
    p.node(2, 13.401, 52.5, &[]);
    p.way(10, &[1, 2], &[("highway", "residential")]);
    let source = pbf::File::new(&p.blocks());
    let ex = Extract::read(&source.0, &std::env::temp_dir()).unwrap();
    let (mut g, _) = sidewinder_build::build(ex, None).unwrap();
    let path = source.0.with_extension("byway");
    assert_eq!(g.way_sides, &[0], "streaming build always writes even all-unknown facts");
    assert_eq!(g.way_sides(0), (Unknown, Unknown));
    graph::save(&g, &path).unwrap();
    let baseline = source.0.with_extension("baseline.byway");
    std::fs::rename(&path, &baseline).unwrap();
    let sections = sections::read(&baseline, graph::MAGIC).unwrap();
    assert_eq!(sections["way_sides"], &[0]);
    assert!(!graph::SEARCH_SECTIONS.contains(&"way_sides"));
    let stamp = landmarks::stamp_of(&g);
    for (byte, expected) in [
        (1, (Attached, Unknown)),
        (6, (Absent, Attached)),
        (9, (Attached, Absent)),
        (3, (Unknown, Unknown)),
        (7, (Unknown, Attached)),
        (13, (Attached, Unknown)),
        (0x19, (Unknown, Unknown)),
        (0x29, (Unknown, Unknown)),
        (0x49, (Unknown, Unknown)),
        (0x89, (Unknown, Unknown)),
    ] {
        g.way_sides = Box::leak(vec![byte].into_boxed_slice());
        graph::save(&g, &path).unwrap();
        let back = graph::load(&path).unwrap();
        assert_eq!(back.way_sides(0), expected, "{byte:#04x}");
        assert_eq!(landmarks::stamp_of(&back), stamp, "unused facts must not change landmark stamps");
    }
    // Older maps have no section. Short, empty and overlong sections are
    // ignored wholesale; the way count and the rest of the map stay usable.
    for bytes in [None, Some(&[][..]), Some(&[5, 9][..])] {
        let mut secs: Vec<_> = sections
            .iter()
            .filter(|(n, _)| n.as_str() != "way_sides")
            .map(|(n, b)| (n.as_str(), *b))
            .collect();
        if let Some(bytes) = bytes {
            secs.push(("way_sides", bytes));
        }
        sections::write(&path, graph::MAGIC, &secs).unwrap();
        let mut old = graph::load(&path).unwrap();
        assert_eq!(old.ways.len(), 1);
        assert!(old.way_sides.is_empty());
        assert_eq!(old.way_sides(0), (Unknown, Unknown));
        let resaved = source.0.with_extension("resaved.byway");
        graph::save(&old, &resaved).unwrap();
        old = graph::load(&resaved).unwrap();
        std::fs::remove_file(resaved).unwrap();
        assert_eq!(old.way_sides, &[0], "core save also writes dense unknowns for old maps");
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(baseline).unwrap();
}
