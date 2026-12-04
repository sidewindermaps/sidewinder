//! CLI integration tests for ledger-free `sidewinder transit build --gtfs`
//! and optional `sidewinder build --default-speeds <path.tsv>`.
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn transit_build_from_plain_gtfs_without_ledger() {
    let dir = std::env::temp_dir().join(format!("sidewinder-cli-gtfs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let feed = root().join("tests/fixtures/transit/synthetic-metro");
    let out = dir.join("transit.swtt");
    let status = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["transit", "build", "--gtfs"])
        .arg(&feed)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "sidewinder transit build --gtfs failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let tt = sidewinder_transit::tt::Timetable::load(&out).unwrap();
    assert!(!tt.stops.is_empty());
    assert!(!tt.routes.is_empty());
    assert!(!tt.trips.is_empty());
    assert_eq!(tt.meta["region"], "local");
    assert_eq!(tt.meta["feeds"][0]["id"], "synthetic-metro");
    assert_eq!(tt.meta["feeds"][0]["name"], "Synthetic Metro");
    assert!(tt.meta["feeds"][0]["clients"].is_null());

    // Repeatable `--gtfs` works with a map (`--graph`) and no `--out`.
    let graph = dir.join("tg.byway");
    let build = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["build", "--pbf"])
        .arg(root().join("tests/fixtures/tower-grove.osm.pbf"))
        .arg("--out")
        .arg(&graph)
        .output()
        .unwrap();
    assert!(build.status.success(), "sidewinder build failed: {}", String::from_utf8_lossy(&build.stderr));

    let linked = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["transit", "build", "--gtfs"])
        .arg(&feed)
        .arg("--gtfs")
        .arg(&feed)
        .arg("--graph")
        .arg(&graph)
        .output()
        .unwrap();
    assert!(
        linked.status.success(),
        "sidewinder transit build --gtfs --graph failed: {}",
        String::from_utf8_lossy(&linked.stderr)
    );
    let linked_path = PathBuf::from(format!("{}.transit", graph.display()));
    let linked_tt = sidewinder_transit::tt::Timetable::load(&linked_path).unwrap();
    assert_eq!(linked_tt.meta["feeds"].as_array().unwrap().len(), 2);
    assert_eq!(linked_tt.meta["feeds"][0]["id"], "synthetic-metro");
    assert_eq!(linked_tt.meta["feeds"][1]["id"], "synthetic-metro-2");
    assert!(linked_tt.meta["links"]["foot"]["near"].as_u64().unwrap() > 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn build_accepts_optional_default_speeds_tsv_override() {
    let dir = std::env::temp_dir().join(format!("sidewinder-cli-speeds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let tsv = dir.join("speeds.tsv");
    std::fs::write(&tsv, "# Custom override\nDE\turban\t40\nXX\trural\t75\n").unwrap();
    let graph = dir.join("lanes.byway");
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["build", "--pbf"])
        .arg(root().join("tests/fixtures/lanes.osm.pbf"))
        .arg("--default-speeds")
        .arg(&tsv)
        .arg("--out")
        .arg(&graph)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sidewinder build --default-speeds failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("loaded 2 entries"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
