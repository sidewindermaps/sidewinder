#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use sidewinder_build::osm::Extract;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::Graph,
    search::{Search, Snap},
};

fn build(p: &pbf::Pbf) -> Graph {
    let f = pbf::File::new(&p.blocks());
    sidewinder_build::build(Extract::read(&f.0, &std::env::temp_dir()).unwrap(), None).unwrap().0
}
fn line(node_tags: &[(&str, &str)], way_tags: &[(&str, &str)]) -> Graph {
    let mut p = pbf::Pbf::default();
    for id in 1..=4 {
        p.node(id, -90.0 + id as f64 * 0.001, 38.0, if id == 2 { node_tags } else { &[] });
    }
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.way(20, &[2, 3], way_tags);
    p.way(30, &[3, 4], &[("highway", "residential")]);
    build(&p)
}
fn snap(g: &Graph, id: i64, frac: f64) -> Snap {
    let edge = g.edge_way.iter().position(|&w| g.ways[w as usize].osm_id == id).unwrap() as u32;
    let a = g.coord(g.edge_from[edge as usize]);
    let b = g.coord(g.edge_to[edge as usize]);
    Snap {
        edge,
        frac,
        point: [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac],
        seg: 0,
        dist_m: 0.0,
        original: None,
    }
}
fn routes(g: &Graph, model: &str) -> bool {
    let m = Metric::lazy(g, Params::builtin(model, None).unwrap());
    Search::new(g).route(g, &m, &snap(g, 10, 0.5), &snap(g, 30, 0.5)).is_some()
}
#[test]
fn gate_mode_restrictions_survive_import_and_block_only_that_traveller() {
    for value in ["no", "private"] {
        let g = line(&[("barrier", "gate"), ("bicycle", value)], &[("highway", "residential")]);
        assert!(!routes(&g, "direct"), "bicycle={value}");
        assert!(routes(&g, "walk-direct"));
        let g = line(&[("barrier", "gate"), ("foot", value)], &[("highway", "residential")]);
        assert!(routes(&g, "direct"));
        assert!(!routes(&g, "walk-direct"), "foot={value}");
    }
}
#[test]
fn private_cycleway_is_not_ridden_after_import() {
    let g = line(&[], &[("highway", "cycleway"), ("bicycle", "private")]);
    assert!(!routes(&g, "direct"));
    assert!(routes(&g, "walk-direct"));
}
#[test]
fn explicit_permission_overrides_generic_access_after_import() {
    for allow in ["yes", "designated", "permissive", "dismount"] {
        let g = line(
            &[("barrier", "gate"), ("access", "no"), ("bicycle", allow)],
            &[("highway", "residential"), ("access", "no"), ("bicycle", allow)],
        );
        assert!(routes(&g, "direct"), "bicycle={allow}");
        assert!(!routes(&g, "walk-direct"));
    }
}

#[test]
fn corrupt_node_and_way_relation_blocks_fail_import() {
    let mut p = pbf::Pbf::default();
    p.node(1, -90.0, 38.0, &[]);
    p.node(2, -89.99, 38.0, &[]);
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.bike_relation(100, 10);
    for bad in 0..3 {
        let mut blocks = p.blocks();
        // A truncated length-delimited PrimitiveBlock field, inside a valid blob.
        blocks[bad] = vec![0x0a, 0x80];
        let f = pbf::File::new(&blocks);
        assert!(
            sidewinder_build::osm::read(&f.0).is_err(),
            "the diagnostic reader must also reject corrupt blocks"
        );
        let err = Extract::read(&f.0, &std::env::temp_dir()).err().expect("corrupt PBF must fail");
        let message = format!("{err:#}");
        // Found where the reader first unpacks it: finding each kind's
        // blocks, or a pass.
        assert!(message.contains(&format!("block {bad}")), "{message}");
    }
    let f = pbf::File::new(&p.blocks());
    let mut bytes = std::fs::read(&f.0).unwrap();
    bytes.pop();
    std::fs::write(&f.0, bytes).unwrap();
    let err = Extract::read(&f.0, &std::env::temp_dir()).err().expect("truncated blob must fail");
    // Found as the reader indexes the file, before any pass.
    assert!(format!("{err:#}").contains("past the end of the file"), "{err:#}");
}

#[test]
fn valid_extract_with_missing_references_still_builds() {
    let mut p = pbf::Pbf::default();
    for id in [1, 2, 4, 5] {
        p.node(id, -90.0 + id as f64 * 0.001, 38.0, &[]);
    }
    p.way(10, &[1, 2, 3, 4, 5], &[("highway", "residential")]);
    let g = build(&p);
    assert_eq!(g.n_edges(), 2, "the absent boundary node breaks the way");
}

#[test]
fn ferry_duration_survives_a_connected_intermediate_node() {
    let ferry = |split| {
        let mut p = pbf::Pbf::default();
        for id in 1..=3 {
            p.node(id, -90.0 + (id - 1) as f64 * 0.01, 38.0, &[]);
        }
        p.way(10, &[1, 2, 3], &[("route", "ferry"), ("duration", "00:10")]);
        if split {
            p.node(4, -89.99, 38.001, &[]);
            p.way(20, &[2, 4], &[("highway", "residential")]);
        }
        build(&p)
    };
    let (whole, split) = (ferry(false), ferry(true));
    for model in ["direct", "walk-direct"] {
        let sum = |g: &Graph| {
            let m = Metric::lazy(g, Params::builtin(model, None).unwrap());
            g.edge_way
                .iter()
                .enumerate()
                .filter(|&(_, &w)| g.ways[w as usize].osm_id == 10)
                .map(|(e, _)| m.seconds(e as u32 * 2) as f64)
                .sum::<f64>()
        };
        let (a, b) = (sum(&whole), sum(&split));
        assert!((a - b).abs() < 0.01, "{model}: whole {a}, split {b}");
    }
}

#[test]
fn imported_maxwidth_controls_step_free_cost() {
    for (key, value, expected) in [("maxwidth", "0.8", 8), ("maxwidth:physical", "2'6\"", 8)] {
        let g = line(&[], &[("highway", "residential"), (key, value), ("width", "5")]);
        let e = snap(&g, 20, 0.5).edge * 2;
        assert_eq!(g.way_of(e).max_width, expected, "{key}={value}");
        let normal = Metric::lazy(&g, Params::builtin("walk-direct", None).unwrap());
        let accessible = Metric::lazy(
            &g,
            Params {
                step_free: true,
                ..normal.p.clone()
            },
        );
        assert!(accessible.weight(e) > normal.weight(e) * 2.0, "narrowness affects step-free routing");
    }
}
