use std::{path::PathBuf, process::Command};

#[test]
fn bench_reports_exhausted_sided_search_on_a_map_without_sidewalk_facts() {
    let dir = std::env::temp_dir().join(format!("sidewinder-bench-diagnostics-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (mut graph, _) = sidewinder_build::build(extract, None).unwrap();
    graph.way_sides = &[];
    let path = dir.join("map.byway");
    sidewinder_core::graph::save(&graph, &path).unwrap();
    let trips = dir.join("trips.json");
    std::fs::write(&trips, r#"{"trip":[[-90.2540,38.6075],[-90.2460,38.6075]]}"#).unwrap();
    let out = dir.join("out.json");
    let result = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["bench", "--graph"])
        .arg(path)
        .args(["--model", "walk-chill", "--repeat", "1", "--weights", "lazy", "--trips"])
        .arg(trips)
        .arg("--out")
        .arg(&out)
        .env("SIDEWINDER_MAX_SETTLED", "0")
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let answer: serde_json::Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
    let trip = &answer["trip"];
    assert!(trip["error"].as_str().unwrap().contains("gave up"));
    assert_eq!(trip["last_search_exhausted"], true);
    assert_eq!(trip["last_search_settled"], 0);
    assert!(trip["ms"].as_f64().unwrap().is_finite());
    assert!(trip["search_bytes"].is_u64());
    assert!(trip["directory_bytes"].is_u64());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn car_arm_explanations_are_absent_on_unmarked_maps() {
    let dir = std::env::temp_dir().join(format!("sidewinder-car-explanation-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (mut graph, _) = sidewinder_build::build(extract, None).unwrap();
    let trips = dir.join("trips.json");
    std::fs::write(&trips, r#"{"trip":[[-90.2540,38.6075],[-90.2460,38.6075]]}"#).unwrap();
    for marked in [true, false] {
        graph.car_roads = marked;
        if !marked {
            let mut meta = graph.meta();
            meta.as_object_mut().unwrap().remove("car_roads");
            graph.meta = Box::leak(serde_json::to_vec(&meta).unwrap().into_boxed_slice());
        }
        let path = dir.join("map.byway");
        sidewinder_core::graph::save(&graph, &path).unwrap();
        let out = dir.join("out.json");
        let result = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["bench", "--graph"])
            .arg(path)
            .args(["--model", "safer", "--explain", "--repeat", "1", "--trips"])
            .arg(&trips)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let answer: serde_json::Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
        let rows = answer["trip"]["explanation"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r.get("car_arms").is_some() == marked));
    }
    std::fs::remove_dir_all(dir).unwrap();
}
