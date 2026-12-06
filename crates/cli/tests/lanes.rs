//! `sidewinder-tools lanes` on a fixture with a track, paint, contraflow, a one-way
//! cycleway and a closed loop (#82). The LANES tiles made of it are
//! `sidewinder map-tiles`' (tests/map_tiles.rs).
use serde_json::{Value, json};
use sidewinder_core::graph;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn exports_routing_labels_and_client_shape() {
    let dir = std::env::temp_dir().join(format!("sidewinder-lanes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fixture.swmap");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/lanes.osm.pbf");
    let ex = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let g = sidewinder_build::build(ex, None).unwrap().0;
    graph::save(&g, &path).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder-tools"))
        .args(["lanes", "--graph"])
        .arg(&path)
        .args(["--out", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout.clone()).unwrap();
    let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines[0]["meta"]["format"], 1);
    assert_eq!(lines[0]["meta"]["engine"], env!("CARGO_PKG_VERSION"));
    let ways: Vec<&Value> = lines[1..].iter().collect();
    let ids: Vec<i64> = ways.iter().map(|w| w["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [10, 20, 30, 40, 50], "by OSM id; streets without infrastructure left out");
    let facts = |w: &Value| json!([w["name"], w["forward"], w["backward"], w["ride_forward"], w["ride_backward"]]);
    // The same labels routing reports in a route's `infra`.
    for &w in &ways {
        let way = g.ways.iter().position(|i| i.osm_id == w["id"].as_i64().unwrap()).unwrap();
        let info = &g.ways[way];
        let name = |k: u8| match k {
            0 => Value::Null,
            k => json!(sidewinder_core::kinds::INFRA_NAMES[k as usize]),
        };
        assert_eq!(w["forward"], name(info.infra_for(false)));
        assert_eq!(w["backward"], name(info.infra_for(true)));
    }
    assert_eq!(facts(ways[0]), json!(["Track Street", "protected", "paint", true, true]));
    assert_eq!(facts(ways[1]), json!(["Paint Street", "paint", "paint", true, true]));
    assert_eq!(
        facts(ways[2]),
        json!(["Contraflow Street", null, "paint", true, true]),
        "contraflow: paint only against the one-way, which bikes may ride"
    );
    assert_eq!(facts(ways[3]), json!(["", "path", "path", true, false]), "a one-way cycleway");
    // Whole ways in OSM order, across the junctions that split them, at
    // OSM's seven decimals.
    assert_eq!(ways[0]["coords"], json!([[-90.0, 38.0], [-89.999, 38.0], [-89.998, 38.0], [-89.997, 38.0]]));
    assert!(text.contains("[-89.9960001,38.0000003]"), "seven decimals exactly");
    assert_eq!(ways[1]["coords"], json!([[-89.998, 38.001], [-89.999, 38.001]]), "drawn direction kept");
    // A closed way comes back closed, the way round it was drawn, from one of
    // its junctions (the graph doesn't keep which one it started at).
    let lp: Vec<[f64; 2]> = serde_json::from_value(ways[4]["coords"].clone()).unwrap();
    assert_eq!(lp.len(), 4);
    assert_eq!(lp[0], lp[3]);
    let drawn = [[-89.999, 38.002], [-89.998, 38.003], [-89.997, 38.002]];
    let at = drawn.iter().position(|p| *p == lp[0]).unwrap();
    for (i, p) in lp[..3].iter().enumerate() {
        assert_eq!(*p, drawn[(at + i) % 3]);
    }
    std::fs::remove_dir_all(&dir).ok();
}
