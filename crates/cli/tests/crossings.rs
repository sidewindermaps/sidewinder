//! The Rust geometry against the unchanged Python port, using the real exporter.
use serde_json::{Value, json};
use sidewinder_core::{crossings::Index, graph};
use std::path::PathBuf;
use std::process::Command;

#[test]
fn matches_python_on_exported_fixture_lines() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    // The oracle, crossings-oracle.py, is outside engine/ (#113, R2): skipped in a checkout without it.
    if !root.join("crossings-oracle.py").exists() {
        eprintln!("crossings parity skipped: no crossings-oracle.py");
        return;
    }
    let dir = std::env::temp_dir().join(format!("sidewinder-crossings-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fixture.byway");
    let tile = dir.join("tile.json");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let ex = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let g = sidewinder_build::build(ex, None).unwrap().0;
    graph::save(&g, &path).unwrap();
    let export = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .arg("crossing-data")
        .arg("--graph")
        .arg(&path)
        .arg("--bbox=-180,-90,180,90")
        .arg("--out")
        .arg(&tile)
        .output()
        .unwrap();
    assert!(export.status.success(), "{}", String::from_utf8_lossy(&export.stderr));
    let data: Value = serde_json::from_slice(&std::fs::read(&tile).unwrap()).unwrap();
    let ids: std::collections::HashSet<_> = data["streets"].as_array().unwrap().iter().map(|s| s[0].as_u64().unwrap()).collect();
    assert_eq!(
        ids.len(),
        data["streets"].as_array().unwrap().len(),
        "every split stretch survives Python's deduplication"
    );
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
    let lines_path = dir.join("lines.json");
    std::fs::write(&lines_path, serde_json::to_vec(&lines).unwrap()).unwrap();
    let py = Command::new("python3").arg("-I").arg("-c").arg(
        "import json,runpy,sys; c=runpy.run_path(sys.argv[1])['crossings']; tile=json.load(open(sys.argv[2])); print(json.dumps([c(line,[tile]) for line in json.load(open(sys.argv[3]))]))"
    ).arg(root.join("crossings-oracle.py")).arg(&tile).arg(&lines_path).output().unwrap();
    assert!(py.status.success(), "{}", String::from_utf8_lossy(&py.stderr));
    let expected: Value = serde_json::from_slice(&py.stdout).unwrap();
    let index = Index::new(&g);
    let mut count = 0;
    for (i, line) in lines.iter().enumerate() {
        let actual = index.crossings(&g, line);
        count += actual.len();
        assert_eq!(json!(actual), expected[i], "line {i}: {line:?}");
    }
    assert!(count > 10, "the fixture must exercise real crossings");
    std::fs::remove_dir_all(dir).unwrap();
}
