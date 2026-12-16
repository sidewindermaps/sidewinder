//! Explore by bike across a street grid (1.5.0): from Tower Grove South to
//! South Broadway in Carondelet, St. Louis, on `tests/fixtures/carondelet.osm.pbf`.
//! The grid there runs at an angle to the trip and many of its avenues stop
//! short at a cross street, so some jogs are forced. With turns free, Explore
//! turned 29 times, 20 of them a block's jog back the other way; Safer turns 12
//! times. A turn's price keeps it to a handful of jogs.
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// (turns, jogs): every step but continue and arrive; and a turn followed
/// within 250 m by a turn the other way.
fn turns(answer: &Value) -> (usize, usize) {
    let steps = answer["steps"].as_array().unwrap();
    let turning = |s: &Value| !matches!(s["maneuver"].as_str().unwrap(), "continue" | "arrive" | "waypoint");
    let right = |s: &Value| s["maneuver"].as_str().unwrap().to_lowercase().contains("right");
    let turns = steps.iter().filter(|s| turning(s)).count();
    let jogs = steps
        .windows(2)
        .filter(|w| turning(&w[0]) && turning(&w[1]) && w[0]["distance"].as_f64().unwrap() < 250.0 && right(&w[0]) != right(&w[1]))
        .count();
    (turns, jogs)
}

#[test]
fn explore_crosses_a_grid_without_a_staircase() {
    let dir = std::env::temp_dir().join(format!("sidewinder-explore-turns-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pbf = root().join("tests/fixtures/carondelet.osm.pbf");
    let graph = dir.join("carondelet.swmap");
    for args in [
        vec!["build", "--pbf", pbf.to_str().unwrap(), "--out", graph.to_str().unwrap()],
        vec!["areas", "--pbf", pbf.to_str().unwrap(), "--graph", graph.to_str().unwrap()],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(&args)
            .env("SIDEWINDER_BUILT_AT", "1700000000")
            .output()
            .unwrap();
        assert!(out.status.success(), "sidewinder {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    let app = sidewinder_cli::maps::server_app_with(std::slice::from_ref(&graph), true, false, false).unwrap();
    let route = |profile: &str| {
        let body = json!({"waypoints": [[-90.2541, 38.6034], [-90.257068, 38.548499]], "mode": "bike", "profile": profile});
        app.route(&sidewinder_server::street::read(body).unwrap()).unwrap()
    };
    let (explore, safer) = (route("explore"), route("safer"));
    std::fs::remove_dir_all(&dir).unwrap();
    let ((turns, jogs), (safer_turns, _)) = (turns(&explore), turns(&safer));
    // 14 turns and 3 jogs at 1.5.0, two where an avenue stops (Alaska at
    // Bates Street, Colorado at Holly Hills Avenue); Safer turns 12 times.
    assert!(turns <= 18, "Explore turned {turns} times (Safer {safer_turns})");
    assert!(jogs <= 7, "Explore jogged {jogs} times across the grid");
    // Still about as far as Safer: no long way round to save turns.
    let (d, ds) = (explore["distance"].as_f64().unwrap(), safer["distance"].as_f64().unwrap());
    assert!(d < ds * 1.08, "Explore {d} m, Safer {ds} m");
}
