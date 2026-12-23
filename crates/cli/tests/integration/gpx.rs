//! End-to-end GPX export (`sidewinder route --gpx`) and import (`sidewinder annotate --gpx`).
use serde_json::Value;
use std::{path::PathBuf, process::Command};

#[test]
fn route_gpx_export_round_trips_through_annotate_and_rejects_bad_gpx() {
    let dir = std::env::temp_dir().join(format!("sidewinder-cli-gpx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (graph, _) = sidewinder_build::build(extract, None).unwrap();
    let graph_path = dir.join("map.swmap");
    sidewinder_core::graph::save(&graph, &graph_path).unwrap();

    let gpx_path = dir.join("out.gpx");
    let route_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["route", "--graph"])
        .arg(&graph_path)
        .args([
            "--mode",
            "bike",
            "--profile",
            "safer",
            "--from",
            "-90.2590,38.6076",
            "--to",
            "-90.2500,38.6076",
            "--gpx",
        ])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(route_out.status.success(), "{}", String::from_utf8_lossy(&route_out.stderr));

    let xml = std::fs::read_to_string(&gpx_path).unwrap();
    assert!(xml.contains("<gpx version=\"1.1\""), "{xml}");
    assert!(xml.contains("<wpt "), "{xml}");
    assert!(xml.contains("<rtept "), "{xml}");
    assert!(xml.contains("<trkpt lat=\"38.60"), "GPX must use lat/lon order: {xml}");
    assert!(xml.contains("lon=\"-90.25"), "GPX must use lat/lon order: {xml}");

    let ann_text = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--gpx"])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(ann_text.status.success(), "{}", String::from_utf8_lossy(&ann_text.stderr));
    let stdout = String::from_utf8_lossy(&ann_text.stdout);
    assert!(stdout.contains("100.0% matched"), "{stdout}");
    assert!(stdout.contains("busyness:"), "{stdout}");

    let ann_json = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .args(["--mode", "bike", "--profile", "safer", "--json", "--gpx"])
        .arg(&gpx_path)
        .output()
        .unwrap();
    assert!(ann_json.status.success(), "{}", String::from_utf8_lossy(&ann_json.stderr));
    let v: Value = serde_json::from_slice(&ann_json.stdout).unwrap();
    assert_eq!(v["matched"], 1.0, "{v}");
    assert!(v["distance"].as_f64().unwrap() > 500.0, "{v}");
    assert!(v["duration"].as_f64().unwrap() > 30.0, "{v}");
    assert!(v["unmatched"].as_array().unwrap().is_empty(), "{v}");
    assert!(v["busyness"].is_object(), "{v}");

    let bad_path = dir.join("bad.gpx");
    std::fs::write(&bad_path, r#"<gpx><trkpt lat="NaN" lon="-90.25"/><trkpt lat="38.6" lon="-90.24"/></gpx>"#).unwrap();
    let bad_out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["annotate", "--graph"])
        .arg(&graph_path)
        .arg("--gpx")
        .arg(&bad_path)
        .output()
        .unwrap();
    assert!(!bad_out.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}
