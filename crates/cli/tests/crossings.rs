//! Crossings detection and busy-streets export on the Tower Grove fixture.
use serde_json::Value;
use sidewinder_core::{crossings::Index, graph};
use std::path::PathBuf;
use std::process::Command;

#[test]
fn busy_streets_export_and_crossing_detection_on_fixture() {
    let dir = std::env::temp_dir().join(format!("sidewinder-crossings-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fixture.swmap");
    let tile = dir.join("tile.json");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let ex = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let g = sidewinder_build::build(ex, None).unwrap().0;
    graph::save(&g, &path).unwrap();
    let export = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .arg("busy-streets")
        .arg("--graph")
        .arg(&path)
        .arg("--bbox=-180,-90,180,90")
        .arg("--out")
        .arg(&tile)
        .output()
        .unwrap();
    assert!(export.status.success(), "{}", String::from_utf8_lossy(&export.stderr));
    let data: Value = serde_json::from_slice(&std::fs::read(&tile).unwrap()).unwrap();
    let streets = data["streets"].as_array().unwrap();
    let ids: std::collections::HashSet<_> = streets.iter().map(|s| s[0].as_u64().unwrap()).collect();
    assert_eq!(ids.len(), streets.len(), "every split stretch has a distinct exported ID");
    assert!(!streets.is_empty(), "fixture exports busy streets");

    let mut lines = vec![
        vec![],
        vec![[-90.243, 38.603]],
        vec![[-90.246, 38.605], [-90.237, 38.605]],
        vec![[-90.246, 38.607], [-90.237, 38.607]],
        vec![[-90.243, 38.600], [-90.243, 38.610]],
        vec![[-90.246, 38.605], [-90.246, 38.605], [-90.237, 38.605]],
    ];
    // Across and along the same streets, in both directions, at many junctions.
    for i in 0..40 {
        let lat = 38.596 + i as f64 * 0.0004;
        lines.push(vec![[-90.264, lat], [-90.230, lat]]);
        lines.push(vec![[-90.230, lat], [-90.264, lat]]);
    }
    let index = Index::new(&g);
    let loaded = graph::load(&path).unwrap();
    let from_graph = Index::from_graph(&loaded);
    let mut count = 0;
    for line in &lines {
        let actual = index.crossings(&g, line);
        assert_eq!(actual, from_graph.crossings(&loaded, line));
        count += actual.len();
    }
    assert!(count > 10, "the fixture must exercise real crossings");
    std::fs::remove_dir_all(dir).unwrap();
}
