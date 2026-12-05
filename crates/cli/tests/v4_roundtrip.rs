//! End-to-end v4 CLI round-trip: build -> areas -> hierarchy -> info -> route.
use serde_json::Value;
use sidewinder_core::{graph, hierarchy, sections};
use std::path::PathBuf;
use std::process::Command;

#[test]
fn v4_build_areas_hierarchy_and_route_round_trip() {
    let dir = std::env::temp_dir().join(format!("sidewinder-v4-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_sidewinder");
    let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let map_path = dir.join("tower-grove.swmap");

    // 1. Build v4 `.swmap`.
    let out = Command::new(bin)
        .args(["build", "--pbf"])
        .arg(&pbf)
        .arg("--out")
        .arg(&map_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "build failed: {}", String::from_utf8_lossy(&out.stderr));
    let raw = std::fs::read(&map_path).unwrap();
    assert_eq!(&raw[..8], graph::MAGIC);
    let g = graph::load(&map_path).unwrap();
    assert_ne!(g.graph_id, [0; 16]);
    assert!(g.meta().get("sidewinder").is_some(), "v4 meta uses 'sidewinder' key: {}", g.meta());
    assert!(g.meta().get("byway").is_none(), "v4 meta omits legacy 'byway' key: {}", g.meta());

    // 2. Build v4 `.swmap.areas` with matching `graph_id`.
    let out = Command::new(bin)
        .args(["areas", "--graph"])
        .arg(&map_path)
        .arg("--pbf")
        .arg(&pbf)
        .output()
        .unwrap();
    assert!(out.status.success(), "areas failed: {}", String::from_utf8_lossy(&out.stderr));
    let areas_path = graph::areas_path(&map_path);
    assert_eq!(&std::fs::read(&areas_path).unwrap()[..8], graph::AREAS_MAGIC);
    let area_secs = sections::read(&areas_path, graph::AREAS_MAGIC).unwrap();
    assert_eq!(area_secs["graph_id"], &g.graph_id[..]);

    // 3. Build v4 `.swmap.hier` + `.swmap.hier.<sha256-16hex>` weights.
    let out = Command::new(bin)
        .args(["hierarchy", "--graph"])
        .arg(&map_path)
        .args(["--customize", "safer,direct", "--threads", "1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "hierarchy failed: {}", String::from_utf8_lossy(&out.stderr));
    let hier_path = hierarchy::path_for(&map_path);
    assert_eq!(&std::fs::read(&hier_path).unwrap()[..8], hierarchy::MAGIC);
    let hier_secs = sections::read(&hier_path, hierarchy::MAGIC).unwrap();
    assert_eq!(hier_secs["graph_id"], &g.graph_id[..]);

    let g_with_areas = graph::load(&map_path).unwrap();
    let pool = hierarchy::Pool::load(&hier_path, &g_with_areas).unwrap();
    assert_eq!(pool.profiles.len(), 2);
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);

    // 4. `sidewinder info` succeeds on v4 map.
    let out = Command::new(bin).args(["info", "--graph"]).arg(&map_path).output().unwrap();
    assert!(out.status.success(), "info failed: {}", String::from_utf8_lossy(&out.stderr));

    // 5. `sidewinder route` succeeds on v4 map with hierarchy.
    let route_out = Command::new(bin)
        .args(["route", "--graph"])
        .arg(&map_path)
        .args(["--model", "safer", "--from=-90.2432,38.6036", "--to=-90.2600,38.6080"])
        .output()
        .unwrap();
    assert!(route_out.status.success(), "route failed: {}", String::from_utf8_lossy(&route_out.stderr));

    // 6. `sidewinder route-trips` produces identical routes with and without hierarchy.
    let trips_path = dir.join("trips.json");
    std::fs::write(&trips_path, r#"{"park":[[-90.2432,38.6036],[-90.2600,38.6080]]}"#).unwrap();
    let out_with = dir.join("with.json");
    let out_without = dir.join("without.json");
    let run_with = Command::new(bin)
        .args(["route-trips", "--graph"])
        .arg(&map_path)
        .args(["--hierarchy", "--model", "safer", "--repeat", "1", "--trips"])
        .arg(&trips_path)
        .arg("--out")
        .arg(&out_with)
        .output()
        .unwrap();
    assert!(
        run_with.status.success(),
        "route-trips --hierarchy failed: {}",
        String::from_utf8_lossy(&run_with.stderr)
    );
    let run_without = Command::new(bin)
        .args(["route-trips", "--graph"])
        .arg(&map_path)
        .args(["--model", "safer", "--repeat", "1", "--trips"])
        .arg(&trips_path)
        .arg("--out")
        .arg(&out_without)
        .output()
        .unwrap();
    assert!(
        run_without.status.success(),
        "route-trips failed: {}",
        String::from_utf8_lossy(&run_without.stderr)
    );
    let a: Value = serde_json::from_slice(&std::fs::read(&out_with).unwrap()).unwrap();
    let b: Value = serde_json::from_slice(&std::fs::read(&out_without).unwrap()).unwrap();
    assert_eq!(a["park"]["coords"], b["park"]["coords"]);
    assert_eq!(a["park"]["distance_m"], b["park"]["distance_m"]);
    assert_eq!(a["park"]["time_s"], b["park"]["time_s"]);

    std::fs::remove_dir_all(&dir).unwrap();
}
