use super::path_names::{BESIDE_M, Named, to_segment};
use super::vibrance::{CELL_LAT, CELL_LNG, VIBRANT_MIN, cell_of, places_enough, vibrant_cells};
use super::*;

#[test]
fn seam_samples_parks_holes_and_vibrant_neighbours_stay_local() {
    let pts = samples(&[[179.9995, 0.0], [-179.9995, 0.0]]);
    assert!(pts.len() > 10);
    assert!(pts.iter().all(|p| p[0].abs() > 179.99));
    let geometry = serde_json::json!({"type":"Polygon", "coordinates":[
        [[179.9995,0.0],[-179.9995,0.0],[-179.9995,0.002],[179.9995,0.002],[179.9995,0.0]],
        [[179.9999,0.0005],[-179.9999,0.0005],[-179.9999,0.0015],[179.9999,0.0015],[179.9999,0.0005]]
    ]});
    let feature = Feature::from_geojson(&serde_json::json!({"geometry": geometry}));
    assert!(centre(&feature.geometry).unwrap()[0].abs() > 179.99);
    let dir = std::env::temp_dir().join(format!("sidewinder-areas-seam-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("areas.geojsonseq");
    let mut lines = format!(
        "{}\n",
        serde_json::json!({"type":"Feature", "properties":{"leisure":"park"}, "geometry":geometry})
    );
    for lon in [179.99995, -179.99995] {
        for _ in 0..4 {
            lines.push_str(&format!(
                "{}\n",
                serde_json::json!({"type":"Feature", "properties":{"amenity":"cafe"},
                "geometry":{"type":"Point","coordinates":[lon,0.001]}})
            ));
        }
    }
    std::fs::write(&path, lines).unwrap();
    let a = Areas::read(&path).unwrap();
    assert_eq!(a.parks, 1);
    assert!(a.in_park([179.9997, 0.001]));
    assert!(a.in_park([-179.9997, 0.001]));
    assert!(!a.in_park([180.0, 0.001]), "in the hole");
    assert!(!a.in_park([0.0, 0.001]), "not across Greenwich");
    assert_eq!(a.vibrant_cells(), 2, "neighbouring cells across the date line");
    assert!(a.is_vibrant([179.99995, 0.001]));
    assert!(a.is_vibrant([-179.99995, 0.001]));
    assert!(a.park_grid.len() < 10, "a local box");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn names_only_real_named_parks_including_small_ones() {
    let dir = std::env::temp_dir().join(format!("named-parks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("areas.jsonl");
    let geometry = serde_json::json!({"type":"Polygon","coordinates":[[[0.0,0.0],[0.0001,0.0],[0.0001,0.0001],[0.0,0.0001],[0.0,0.0]]]});
    let props = [
        serde_json::json!({"leisure":"park","name":"Pocket Park"}),
        serde_json::json!({"leisure":"park"}),
        serde_json::json!({"leisure":"park","name":"  "}),
        serde_json::json!({"leisure":"garden","name":"Garden"}),
        serde_json::json!({"landuse":"cemetery","name":"Cemetery"}),
    ];
    let lines = props
        .iter()
        .map(|p| format!("{}\n", serde_json::json!({"properties":p,"geometry":geometry})))
        .collect::<String>();
    std::fs::write(&path, lines).unwrap();
    let areas = Areas::read(&path).unwrap();
    assert_eq!(areas.named_parks.len(), 1);
    assert_eq!(areas.named_parks[0].name, "Pocket Park");
    assert_eq!(areas.parks, 0, "walking flags retain their existing size cutoff");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_point_in_a_ring() {
    let square = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]];
    assert!(inside(&square, [0.5, 0.5]));
    assert!(!inside(&square, [1.5, 0.5]));
    assert!(!inside(&square, [0.5, -0.1]));
}

#[test]
fn sidewalk_radius_includes_twenty_metres_and_checks_segment_ends() {
    let street = Named {
        a: (-10.0, 0.0),
        b: (10.0, 0.0),
        name: 1,
    };
    assert_eq!(to_segment((0.0, 20.0), &street), BESIDE_M);
    assert!(to_segment((0.0, 20.001), &street) > BESIDE_M);
    assert!(to_segment((0.0, 19.999), &street) < BESIDE_M);
    assert_eq!(to_segment((30.0, 0.0), &street), BESIDE_M);
    assert!(to_segment((30.001, 0.0), &street) > BESIDE_M, "distance to the finite segment, not its line");
}

#[test]
fn parks_and_vibrant_blocks_from_osmium_lines() {
    let dir = std::env::temp_dir().join(format!("sidewinder-areas-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("areas.geojsonseq");
    let mut lines = Vec::new();
    // A park about 280 m square, and a pond too small to count.
    let ring = |w: f64, s: f64, e: f64, n: f64| serde_json::json!([[[w, s], [e, s], [e, n], [w, n], [w, s]]]);
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "MultiPolygon", "coordinates": [ring(-90.262, 38.606, -90.259, 38.6085)]}, "properties": {"leisure": "park"}}));
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.25, 38.60, -90.2499, 38.6001)}, "properties": {"leisure": "garden"}}));
    // Playing fields, as most of the map tags a recreation ground, with a
    // market on them: a park and a place both, as a client counts it.
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.28, 38.62, -90.278, 38.6215)}, "properties": {"landuse": "recreation_ground", "amenity": "marketplace", "@type": "way", "@id": 7}}));
    // A park that's a relation isn't a place: a client asks for nodes and ways.
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Polygon", "coordinates": ring(-90.29, 38.63, -90.288, 38.6315)}, "properties": {"leisure": "park", "amenity": "marketplace", "@type": "relation", "@id": 8}}));
    // Eight cafés on one block make that block vibrant, not the empty ones
    // around it; a vacant shop and a kerb don't count.
    for k in 0..8 {
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.2433 + k as f64 * 0.00001, 38.6036]}, "properties": {"amenity": "cafe"}}));
    }
    // A bakery drawn as a building comes twice from osmium, as a line and
    // as an area; seven of them aren't eight places.
    for k in 0..7 {
        let square = ring(-90.255 + k as f64 * 0.00002, 38.611, -90.25499 + k as f64 * 0.00002, 38.61101);
        let props = serde_json::json!({"shop": "bakery", "@type": "way", "@id": 100 + k});
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "LineString", "coordinates": square[0]}, "properties": props}));
        lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "MultiPolygon", "coordinates": [square]}, "properties": props}));
    }
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.30, 38.70]}, "properties": {"shop": "vacant"}}));
    lines.push(serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.30, 38.70]}, "properties": {"barrier": "kerb"}}));
    std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    let areas = Areas::read(&path).unwrap();
    assert_eq!((areas.parks, areas.places), (3, 16));
    assert_eq!(areas.vibrant_cells(), 1, "the cafés' cell, as a client's lively_cells");
    assert!(areas.in_park([-90.2605, 38.607]));
    assert!(areas.in_park([-90.279, 38.6207]), "a recreation ground");
    assert!(!areas.in_park([-90.2499, 38.60005]), "too small to be a park");
    assert!(areas.is_vibrant([-90.2433, 38.6036]));
    assert!(!areas.is_vibrant([-90.2433, 38.6036 + 0.001]), "the empty block next door");
    assert!(!areas.is_vibrant([-90.30, 38.70]));
    assert!(!areas.is_vibrant([-90.25495, 38.611005]), "seven bakeries, each drawn once");
    std::fs::remove_dir_all(&dir).unwrap();
}

fn e7(lon: f64, lat: f64) -> [i32; 2] {
    [(lon * 1e7).round() as i32, (lat * 1e7).round() as i32]
}

/// Eight OSM cafés on one block (vibrant by the extract), and the places
/// file's five independent places on another.
fn osm_and_places(dir: &Path) -> (std::path::PathBuf, PlacesAreas) {
    let path = dir.join("areas.geojsonseq");
    let lines: String = (0..8)
        .map(|k| {
            format!(
                "{}\n",
                serde_json::json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": [-90.2433 + k as f64 * 0.00001, 38.6036]}, "properties": {"amenity": "cafe"}})
            )
        })
        .collect();
    std::fs::write(&path, lines).unwrap();
    let places = PlacesAreas {
        sights: vec![
            Sight::new(-90.2280, 38.5930, 7.5, "history"),
            Sight::new(-90.2290, 38.5930, 3.5, "art"),
            Sight::new(-90.2200, 38.5930, 4.0, "art"),
        ],
        vibrant: (0..VIBRANT_MIN_PLACES).map(|k| e7(-90.2280 + f64::from(k) * 0.00001, 38.5932)).collect(),
        meta: serde_json::json!({"region": "test", "builtAt": "2026-11-10T00:00:00Z"}),
    };
    (path, places)
}

/// The vibrance count: the flag's own count at a cell's centre,
/// blended between cells' centres with no step at their edges, from the
/// places' count when Explore's blocks are, with that count's threshold.
#[test]
fn vibrance_is_the_flags_count_smoothed() {
    let dir = std::env::temp_dir().join(format!("areas-vibrance-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (lines, places) = osm_and_places(&dir);
    let osm = Areas::read(&lines).unwrap();
    assert_eq!(osm.vibrance_min, VIBRANT_MIN);
    let (i, j) = cell_of([-90.2433, 38.6036]);
    let centre = |i: i64, j: i64| [(i as f64 + 0.5) * CELL_LNG, (j as f64 + 0.5) * CELL_LAT];
    // The eight cafés' cell and its neighbours all sum 8 at their centres;
    // two cells off, nothing.
    assert!((osm.vibrance_at(centre(i, j)) - 8.0).abs() < 1e-9);
    assert!((osm.vibrance_at(centre(i + 1, j - 1)) - 8.0).abs() < 1e-9);
    assert!(osm.vibrance_at(centre(i + 3, j)) < 1e-9);
    // Walking east from the cafés' cell, it falls off without a jump.
    let mut last = osm.vibrance_at(centre(i, j));
    for k in 1..=300 {
        let p = [centre(i, j)[0] + f64::from(k) * CELL_LNG / 100.0, centre(i, j)[1]];
        let v = osm.vibrance_at(p);
        assert!(v <= last + 1e-9 && last - v < 0.1, "{k}: {last} to {v}");
        last = v;
    }
    assert!(last < 1e-9);
    // With places: their count, and their threshold.
    let with = Areas::read_with(&lines, Some(&places)).unwrap();
    assert_eq!(with.vibrance_min, VIBRANT_MIN_PLACES);
    let (pi, pj) = cell_of([-90.2280, 38.5932]);
    assert!((with.vibrance_at(centre(pi, pj)) - f64::from(VIBRANT_MIN_PLACES)).abs() < 1e-9);
    assert!(with.vibrance_at(centre(i, j)) < 1e-9, "the extract's cafés don't count");
    // The byte keeps the count to about 2%.
    for c in [0.3, 1.0, 5.0, 37.5, 200.0] {
        let back = graph::vibrance_count(graph::vibrance_code(c));
        assert!((back - c).abs() / c < 0.025, "{c} {back}");
    }
    assert_eq!(graph::vibrance_code(0.0), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

fn short_points(places: &PlacesAreas) -> Vec<[f64; 2]> {
    places.vibrant[1..].iter().map(|q| [to_deg(q[0]), to_deg(q[1])]).collect()
}

#[test]
fn vibrant_blocks_from_independent_places_with_osm_as_fallback() {
    let dir = std::env::temp_dir().join(format!("areas-places-vibrant-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (lines, places) = osm_and_places(&dir);
    let (cafes, independent) = ([-90.2433, 38.6036], [-90.2280, 38.5932]);
    // Without places, as before: the cafés' block, for every model.
    let osm = Areas::read(&lines).unwrap();
    assert_eq!(
        (osm.vibrant_from, osm.vibrant_cells(), osm.vibrant_explore_cells(), osm.sights.len()),
        ("osm", 1, 1, 0)
    );
    assert!(osm.is_vibrant(cafes) && !osm.is_vibrant(independent));
    assert!(osm.is_vibrant_explore(cafes) && !osm.is_vibrant_explore(independent));
    // With them: Explore's is the places' block, not the cafés' (chains,
    // say); every other model's stays the cafés'.
    let with = Areas::read_with(&lines, Some(&places)).unwrap();
    assert_eq!(
        (with.vibrant_from, with.vibrant_places, with.vibrant_explore_cells()),
        ("places", VIBRANT_MIN_PLACES as usize, 1)
    );
    assert!(with.is_vibrant_explore(independent) && !with.is_vibrant_explore(cafes));
    assert!(with.is_vibrant(cafes) && !with.is_vibrant(independent), "the extract's count, unchanged");
    // One place short of the threshold isn't vibrant: the places then find
    // none of the extract's one vibrant cell, too thin, so Explore keeps
    // the extract's block.
    let short = PlacesAreas {
        vibrant: places.vibrant[1..].to_vec(),
        ..PlacesAreas::default()
    };
    let short = Areas::read_with(&lines, Some(&short)).unwrap();
    assert_eq!(
        vibrant_cells(
            &{
                let mut c = HashMap::new();
                for q in &short_points(&places) {
                    *c.entry(cell_of(*q)).or_insert(0u32) += 1;
                }
                c
            },
            VIBRANT_MIN_PLACES
        )
        .len(),
        0
    );
    assert_eq!(
        (short.vibrant_from, short.vibrant_explore_cells(), short.vibrant_cells()),
        ("osm (places thin)", 1, 1)
    );
    assert!(short.is_vibrant_explore(cafes) && !short.is_vibrant_explore(independent));
    // A places file with no vibrant places at all (an index without
    // quality) falls back to the extract's count; its sights still count.
    let sights_only = PlacesAreas {
        sights: places.sights.clone(),
        ..PlacesAreas::default()
    };
    let fallback = Areas::read_with(&lines, Some(&sights_only)).unwrap();
    assert_eq!((fallback.vibrant_from, fallback.vibrant_explore_cells(), fallback.sights.len()), ("osm", 1, 2));
    assert!(fallback.is_vibrant_explore(cafes));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn thin_places_keep_the_extracts_vibrant_blocks() {
    // St. Louis measured 557 places-vibrant cells against 560 from OSM: kept.
    assert!(places_enough(560, 557));
    assert!(places_enough(560, 280));
    // A region whose places find a seventh of the extract's (a city-only
    // places file on a state's graph): the extract's blocks stay.
    assert!(!places_enough(560, 80));
    assert!(!places_enough(10, 4));
    // No OSM blocks at all: the places' count, whatever it is.
    assert!(places_enough(0, 0) && places_enough(0, 3));
}

#[test]
fn sights_grade_points_within_forty_metres_by_the_best_score() {
    let dir = std::env::temp_dir().join(format!("areas-places-sights-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (lines, places) = osm_and_places(&dir);
    let areas = Areas::read_with(&lines, Some(&places)).unwrap();
    assert_eq!(areas.sights.len(), 2, "a 3.5 isn't worth a detour");
    let m = 1.0 / (111_320.0 * 38.593_f64.to_radians().cos());
    let at = |metres: f64| areas.sight_grade([-90.2280 + metres * m, 38.5930]);
    assert_eq!(at(0.0), graph::grade_of_score(7.5));
    assert_eq!(at(39.0), graph::grade_of_score(7.5), "within 40 m");
    assert_eq!(at(-41.0), 0, "beyond, and the 3.5 nearby doesn't count");
    assert_eq!(areas.sight_grade([-90.2240, 38.5930]), 0, "350 m from either");
    assert_eq!(areas.sight_grade([-90.2200, 38.5933]), graph::grade_of_score(4.0));
    // Two in reach: the better one's grade.
    let two = PlacesAreas {
        sights: vec![Sight::new(-90.2200, 38.5930, 4.0, "art"), Sight::new(-90.2200, 38.5932, 9.0, "view")],
        ..PlacesAreas::default()
    };
    let both = Areas::read_with(&lines, Some(&two)).unwrap();
    assert_eq!(both.sight_grade([-90.2200, 38.5931]), graph::grade_of_score(9.0));
    // No places: no grades.
    assert_eq!(Areas::read(&lines).unwrap().sight_grade([-90.2280, 38.5930]), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_places_file_reads_back_and_refuses_damage() {
    let dir = std::env::temp_dir().join(format!("areas-places-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_, places) = osm_and_places(&dir);
    let path = dir.join("test.areas-places");
    places.write(&path).unwrap();
    let back = PlacesAreas::read(&path).unwrap();
    assert_eq!((back.sights, back.vibrant.clone()), (places.sights.clone(), places.vibrant.clone()));
    let secs = sidewinder_core::sections::MappedSections::open(&path, PLACES_AREAS_MAGIC).unwrap();
    let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").unwrap()).unwrap();
    assert_eq!(secs.get("vibrant").unwrap().len(), places.vibrant.len() * 8);
    assert_eq!(secs.get("sights").unwrap().len(), places.sights.len() * std::mem::size_of::<Sight>());
    assert_eq!(
        (meta["format"].as_u64(), meta["sights"].as_u64(), meta["vibrant"].as_u64()),
        (Some(PLACES_AREAS_FORMAT), Some(places.sights.len() as u64), Some(places.vibrant.len() as u64))
    );
    assert!(secs.get("lively").is_none() && meta.get("lively").is_none());
    assert_eq!(
        (back.meta["region"].as_str(), back.meta["format"].as_u64()),
        (Some("test"), Some(PLACES_AREAS_FORMAT))
    );
    let bytes = std::fs::read(&path).unwrap();
    let refused = |name: &str, data: &[u8]| {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        assert!(PlacesAreas::read(&p).is_err(), "{name}");
    };
    refused("truncated", &bytes[..bytes.len() - 5]);
    refused("empty", b"");
    refused("other magic", &[b"SWAREA04".as_slice(), &bytes[8..]].concat());
    refused("garbage", &[7u8; 300]);
    // Another format, or counts that disagree with the sections.
    let rewrite = |name: &str, meta: serde_json::Value| {
        let p = dir.join(name);
        let m = serde_json::to_vec(&meta).unwrap();
        sidewinder_core::sections::write(
            &p,
            PLACES_AREAS_MAGIC,
            &[
                ("meta", &m),
                ("sights", bytemuck::cast_slice(&places.sights)),
                ("vibrant", bytemuck::cast_slice(&places.vibrant)),
            ],
        )
        .unwrap();
        assert!(PlacesAreas::read(&p).is_err(), "{name}");
    };
    rewrite("format 2", serde_json::json!({"format": 2, "sights": 3, "vibrant": places.vibrant.len()}));
    rewrite(
        "counts",
        serde_json::json!({"format": PLACES_AREAS_FORMAT, "sights": 2, "vibrant": places.vibrant.len()}),
    );
    assert!(PlacesAreas::read(&dir.join("missing")).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn oversized_park_polygon_spills_without_oom_and_in_park_works() {
    let huge = Feature {
        kind: Some(Ty::Way),
        id: Some(1),
        tags: AreaTags {
            leisure: Some("park".into()),
            ..Default::default()
        },
        geometry: Geometry::Polygons(vec![vec![vec![
            [0.0, -80.0],
            [179.0, -80.0],
            [179.0, 80.0],
            [-179.0, 80.0],
            [-179.0, -80.0],
            [0.0, -80.0],
        ]]]),
    };
    let areas = Areas::from_features(&[huge], None, VIBRANT_MIN_PLACES);
    assert_eq!(areas.parks, 1);
    assert!(areas.park_grid.is_empty());
    assert!(areas.coarse_park_grid.is_empty());
    assert_eq!(areas.big, vec![0]);
    assert!(areas.in_park([0.0, 0.0]));
    assert!(areas.in_park([100.0, 40.0]));
    assert!(areas.in_park([-100.0, -40.0]));
    assert!(!areas.in_park([0.0, 85.0]));
    assert!(!areas.in_park([179.5, 0.0]));
}

#[test]
fn large_national_park_uses_coarse_grid_without_spilling_to_big() {
    let reserve = Feature {
        kind: Some(Ty::Way),
        id: Some(2),
        tags: AreaTags {
            leisure: Some("nature_reserve".into()),
            ..Default::default()
        },
        // 6° x 6° reserve straddling the antimeridian.
        geometry: Geometry::Polygons(vec![vec![vec![
            [177.0, -25.0],
            [-177.0, -25.0],
            [-177.0, -19.0],
            [177.0, -19.0],
            [177.0, -25.0],
        ]]]),
    };
    let areas = Areas::from_features(&[reserve], None, VIBRANT_MIN_PLACES);
    assert_eq!(areas.parks, 1);
    assert!(areas.park_grid.is_empty());
    assert!(!areas.coarse_park_grid.is_empty());
    assert!(areas.big.is_empty());
    assert!(areas.in_park([179.5, -22.0]));
    assert!(areas.in_park([-179.5, -22.0]));
    assert!(!areas.in_park([176.0, -22.0]));
    assert!(!areas.in_park([0.0, -22.0]));
}

#[test]
fn near_busy_reach_stays_finite_and_bounded_near_poles() {
    let max_x_cells = (360.0 / BUSY_CELL) as i64 + 1;
    for p in [[0.0, 89.999], [179.9, 89.999], [-45.0, -90.0], [0.0, 90.0], [0.0, 0.0]] {
        let (kx, dx, x0, x1, y0, y1) = busy_reach(p);
        assert!(kx.is_finite() && kx > 0.0, "kx for {p:?}: {kx}");
        assert!(dx.is_finite() && dx > 0.0 && dx <= 180.0, "dx for {p:?}: {dx}");
        assert!(x1 >= x0 && x1 - x0 <= max_x_cells, "x span for {p:?}: {x0}..={x1}");
        assert!(y1 >= y0 && y1 - y0 <= 4, "y span for {p:?}: {y0}..={y1}");
    }
}

#[test]
fn flags_and_vibrance_matches_separate_passes() {
    let mut n = crate::test_support::Network::new(&[[-902433000, 386036000], [-902432000, 386036000], [-902431000, 386036000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    let g = n.build();
    let dir = std::env::temp_dir().join(format!("areas-combined-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (lines, places) = osm_and_places(&dir);
    let areas = Areas::read_with(&lines, Some(&places)).unwrap();
    assert_eq!(flags_and_vibrance(&g, &areas), (flags(&g, &areas), vibrance(&g, &areas)));
    std::fs::remove_dir_all(dir).unwrap();
}
