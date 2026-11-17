//! Map-area counterexamples from #65 and #66, including the build's PBF paths.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;

use sidewinder_build::{map_areas, osm::Extract};
use sidewinder_core::graph::{AREA_PARK, Graph};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Dir(PathBuf);
impl Dir {
    fn new(label: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sidewinder-areas-review-{}-{}-{label}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn build(path: &Path, dir: &Path) -> Graph {
    sidewinder_build::build(Extract::read(path, dir).unwrap(), None).unwrap().0
}

fn probes(g: &Graph, a: &map_areas::Areas) {
    let flags = map_areas::flags(g, a);
    for (id, expected) in [
        (1000, true),
        (1001, false),
        (1002, true),
        (1003, false),
        (1004, true),
        (1005, false),
        (1006, false),
        (1007, false),
    ] {
        let edges: Vec<_> = (0..g.n_edges()).filter(|&e| g.way_of(e as u32 * 2).osm_id == id).collect();
        assert!(!edges.is_empty(), "probe way {id} was imported");
        for e in edges {
            assert_eq!(flags[e] & AREA_PARK != 0, expected, "probe way {id}");
        }
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/areas.osm.pbf")
}

#[test]
fn park_holes_islands_and_net_cutoff_through_the_pbf() {
    let dir = Dir::new("pbf-parks");
    let g = build(&fixture(), &dir.0);
    let (a, read) = map_areas::Areas::from_extract(&fixture(), None).unwrap();
    probes(&g, &a);
    assert_eq!(
        a.parks, 3,
        "main polygon, island with a hole, and separate outer; two undersized components excluded"
    );
    assert_eq!(read.relation_areas, 1);
}

/// What the areas read of an extract is what osmium's tags-filter and
/// export gave them (#205): every park's polygons and every place, the same
/// numbers in the same order, where osmium is installed.
#[test]
fn the_extract_reads_as_osmium_exported_it() {
    match std::process::Command::new("osmium").arg("--version").output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped the comparison with osmium: install osmium-tool");
            return;
        }
        Err(e) => panic!("cannot run osmium: {e}"),
        Ok(out) => assert!(out.status.success()),
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    for name in ["areas.osm.pbf", "tower-grove.osm.pbf", "london.osm.pbf"] {
        let pbf = fixtures.join(name);
        let dir = Dir::new("osmium");
        // osmium also writes the members and nodes it pulled in; the areas
        // read a park's polygons and a place, nothing else.
        let read = |f: &map_areas::Feature| {
            (f.tags.place() && f.kind != Some(sidewinder_osm::pbf::Ty::Relation)) || (f.tags.park() && matches!(f.geometry, map_areas::Geometry::Polygons(_)))
        };
        let mut osmium: Vec<_> = map_areas::read_features(&map_areas::extract(&pbf, &dir.0).unwrap())
            .unwrap()
            .into_iter()
            .filter(read)
            .collect();
        let (rust, _) = map_areas::read_extract(&pbf).unwrap();
        let mut rust: Vec<_> = rust.into_iter().filter(read).collect();
        assert!(!rust.is_empty(), "{name}");
        // osmium writes areas as its buffers fill; the features are the same.
        let key = |f: &map_areas::Feature| (f.kind.map(|k| k as u8), f.id, !matches!(f.geometry, map_areas::Geometry::Polygons(_)));
        osmium.sort_by_key(key);
        rust.sort_by_key(key);
        assert_eq!(osmium.len(), rust.len(), "{name}");
        for (a, b) in osmium.iter().zip(&rust) {
            assert_eq!(a, b, "{name}");
        }
    }
}

#[test]
fn polygon_and_multipolygon_keep_holes_and_separate_members() {
    let dir = Dir::new("geojson-parks");
    let g = build(&fixture(), &dir.0);
    let kx = 111_320.0 * 38.0_f64.to_radians().cos();
    let ring =
        |w: f64, s: f64, e: f64, n: f64| serde_json::json!([[w, s], [e, s], [e, n], [w, n], [w, s]].map(|[x, y]| [-90.0 + x / kx, 38.0 + y / 110_540.0]));
    let polygons = vec![
        serde_json::json!([ring(0.0, 0.0, 300.0, 300.0), ring(50.0, 50.0, 250.0, 250.0)]),
        serde_json::json!([ring(100.0, 100.0, 200.0, 200.0), ring(130.0, 130.0, 170.0, 170.0)]),
        serde_json::json!([ring(400.0, 0.0, 500.0, 100.0)]),
        // Outer 10,000 m², hole 9,216 m²: net 784 m², below cutoff.
        serde_json::json!([ring(600.0, 0.0, 700.0, 100.0), ring(602.0, 2.0, 698.0, 98.0)]),
        serde_json::json!([ring(800.0, 0.0, 820.0, 20.0)]),
    ];
    for multipolygon in [false, true] {
        let geometries = if multipolygon {
            vec![serde_json::json!({"type": "MultiPolygon", "coordinates": polygons})]
        } else {
            polygons.iter().map(|p| serde_json::json!({"type": "Polygon", "coordinates": p})).collect()
        };
        let text: String = geometries
            .iter()
            .map(|geometry| {
                format!(
                    "{}\n",
                    serde_json::json!({"type": "Feature", "geometry": geometry, "properties": {"leisure": "park"}})
                )
            })
            .collect();
        let path = dir.0.join("parks.geojsonseq");
        std::fs::write(&path, text).unwrap();
        let a = map_areas::Areas::read(&path).unwrap();
        probes(&g, &a);
        assert_eq!(a.parks, 3);
    }
}

/// Local evidence only: uses the supplied London extract without changing data/.
#[test]
#[ignore = "requires data/osm/greater-london-latest.osm.pbf, and osmium-tool to cut the road"]
fn bowling_green_close_is_outside_park_through_london_export() {
    let dir = Dir::new("london");
    let london = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/osm/greater-london-latest.osm.pbf");
    let road = dir.0.join("bowling-green.osm.pbf");
    assert!(
        std::process::Command::new("osmium")
            .args(["getid", "--add-referenced", "--overwrite", "-o"])
            .arg(&road)
            .arg(&london)
            .arg("w3617977")
            .status()
            .unwrap()
            .success()
    );
    let g = build(&road, &dir.0);
    let a = map_areas::Areas::from_extract(&london, None).unwrap().0;
    let flags = map_areas::flags(&g, &a);
    assert!(g.n_edges() > 0);
    let marked = flags.iter().filter(|&&f| f & AREA_PARK != 0).count();
    eprintln!("Bowling Green Close 3617977: {marked}/{} stretches marked park", g.n_edges());
    assert_eq!(marked, 0);
}

fn naming_probe(lng: f64, offset_m: f64, angle_deg: f64) -> (String, u32, String) {
    let dir = Dir::new(&format!("names-{lng}-{offset_m}-{angle_deg}"));
    let mut p = pbf::Pbf::default();
    let lat = 35.68_f64;
    let degree_m = sidewinder_core::geo::haversine([0.0, 0.0], [0.0, 1.0]);
    let kx = degree_m * lat.to_radians().cos();
    let angle = angle_deg.to_radians();
    let point = |along: f64, across: f64| {
        let x = along * angle.sin() + across * angle.cos();
        let y = along * angle.cos() - across * angle.sin();
        [((lng + x / kx + 180.0).rem_euclid(360.0)) - 180.0, lat + y / degree_m]
    };
    for (id, along, across) in [
        (1, -30.0, 0.0),
        (2, 533.0, 0.0),
        (3, 250.0, -50.0),
        (4, 250.0, 50.0),
        (5, 0.0, offset_m),
        (6, 503.0, offset_m),
    ] {
        let [x, y] = point(along, across);
        p.node(id, x, y, &[]);
    }
    p.way(10, &[1, 2], &[("highway", "residential"), ("name", "Parallel Street")]);
    p.way(20, &[3, 4], &[("highway", "residential"), ("name", "Cross Street")]);
    p.way(30, &[5, 6], &[("highway", "footway"), ("footway", "sidewalk")]);
    let file = pbf::File::new(&p.blocks());
    let g = build(&file.0, &dir.0);
    let names = map_areas::path_names(&g);
    let e = (0..g.n_edges()).find(|&e| g.way_of(e as u32 * 2).osm_id == 30).unwrap();
    let name = names.iter().find(|n| n.edge == e as u32).unwrap();
    if name.beside != 0 {
        assert!(
            (f64::from(name.beside_dm) / 10.0 - f64::from(g.edge_len[e])).abs() < 0.15,
            "fully credited path uses the graph's metres: {} dm vs {} m",
            name.beside_dm,
            g.edge_len[e]
        );
    }
    (g.name(name.beside).to_string(), name.beside_dm, g.name(name.crosses).to_string())
}

#[test]
fn sidewalk_names_and_credit_are_longitude_invariant_after_pbf_import() {
    for angle in [0.0, 45.0, 90.0] {
        for offset in [10.0, 25.0] {
            let base = naming_probe(0.0, offset, angle);
            assert_eq!(base.0, if offset < 20.0 { "Parallel Street" } else { "" });
            assert_eq!(base.2, "Cross Street");
            if offset < 20.0 {
                assert!(base.1.abs_diff(5030) <= 2, "503 m path gets its own length: {base:?}");
            } else {
                assert_eq!(base.1, 0);
            }
            for lng in [139.76, 179.9999, -179.9999] {
                let got = naming_probe(lng, offset, angle);
                assert_eq!(got.0, base.0, "longitude {lng}, offset {offset}, angle {angle}");
                assert_eq!(got.2, base.2, "crossing at longitude {lng}, offset {offset}, angle {angle}");
                assert!(got.1.abs_diff(base.1) <= 1, "credited decimetres at longitude {lng}: {got:?} vs {base:?}");
            }
        }
    }
}

#[test]
fn a_path_twenty_five_metres_from_a_tokyo_street_gets_no_name() {
    let got = naming_probe(139.76, 25.0, 0.0);
    assert_eq!(got.0, "", "25 m is outside the 20 m radius: {got:?}");
    assert_eq!(got.1, 0);
}

/// A park, a cafe and a street, in three blocks: nodes, ways, relations.
fn park_blocks() -> Vec<Vec<u8>> {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [(1, -90.0, 38.0), (2, -89.99, 38.0), (3, -89.99, 38.01), (4, -90.0, 38.01)] {
        p.node(id, x, y, &[]);
    }
    p.node(5, -89.995, 38.005, &[("amenity", "cafe")]);
    p.way(10, &[1, 2, 3, 4, 1], &[("leisure", "park"), ("name", "Square")]);
    p.way(11, &[1, 2], &[("highway", "residential")]);
    p.bike_relation(100, 11);
    p.blocks()
}

/// An extract out of order (ways before nodes) is refused by the areas, as
/// by the build, rather than read as no parks and no places (#205 review).
#[test]
fn an_unsorted_extract_is_refused_not_read_as_empty() {
    let sorted = park_blocks();
    let f = pbf::File::new(&sorted);
    let (features, _) = map_areas::read_extract(&f.0).unwrap();
    assert_eq!(features.len(), 3, "the cafe, and the park's line and area");
    let unsorted = [sorted[1].clone(), sorted[0].clone(), sorted[2].clone()];
    let f = pbf::File::new(&unsorted);
    let message = format!("{:#}", map_areas::read_extract(&f.0).expect_err("an unsorted extract must fail"));
    assert!(message.contains("isn't sorted"), "{message}");
    let message = format!("{:#}", Extract::read(&f.0, &std::env::temp_dir()).err().expect("the build refuses it too"));
    assert!(message.contains("isn't sorted"), "{message}");
}

/// A tag that isn't UTF-8 fails the read, naming the object that has it.
#[test]
fn a_tag_that_isnt_utf8_names_its_object() {
    let f = pbf::File::new(&park_blocks());
    let mut bytes = std::fs::read(&f.0).unwrap();
    // The test blocks aren't compressed: the park's name is in its table.
    // Every block repeats the table, so the street's block has it too.
    let mut at = 0;
    while let Some(i) = bytes[at..].windows(6).position(|w| w == b"Square") {
        bytes[at + i] = 0xff;
        at += i + 6;
    }
    std::fs::write(&f.0, bytes).unwrap();
    let message = format!("{:#}", map_areas::read_extract(&f.0).expect_err("a bad string must fail"));
    assert!(message.contains("way 10") && message.contains("UTF-8"), "{message}");
    let message = format!("{:#}", Extract::read(&f.0, &std::env::temp_dir()).err().expect("the build fails too"));
    assert!(message.contains("UTF-8"), "{message}");
}

#[test]
fn sidewalk_twenty_metre_radius_after_pbf_import() {
    // More than the PBF coordinate rounding (about 1 cm) either side.
    for lng in [0.0, 139.76, 179.9999, -179.9999] {
        for (offset, expected) in [(19.98, "Parallel Street"), (20.02, "")] {
            let got = naming_probe(lng, offset, 0.0);
            assert_eq!(got.0, expected, "longitude {lng}, offset {offset}: {got:?}");
            assert_eq!(got.2, "Cross Street");
        }
    }
}
