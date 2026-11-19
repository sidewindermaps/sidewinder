//! The routing guard (#208): every trip in `guard/trips.json`, on the Tower
//! Grove fixture, in every built-in bike and walk profile and in six custom
//! ones (`CUSTOM`), as `sidewinder serve` answers it, compared with the
//! answers recorded in `guard/baseline.json`. The map is made as a server's is: `build`, `areas`,
//! `landmarks`.
//!
//! Any change to a route fails it: its length, time, climb, steps or line.
//! When a change is meant, record the new answers and bump the version:
//!
//!     SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard
use serde_json::{Value, json};
use sidewinder_server::RouteBody;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROFILES: [(&str, &str); 7] = [
    ("bike", "safer"),
    ("bike", "direct"),
    ("bike", "explore"),
    ("bike", "scofflaw"),
    ("walk", "chill"),
    ("walk", "direct"),
    ("walk", "explore"),
];

/// Custom profiles, pinned as exactly as the built-ins (#84): the blanks every
/// blank-started profile follows, and four that between them reach every
/// preference's path: a class and an area both ways; prices and the detour
/// cap a blank gains; lowering past λ 3; and a walk's own families.
const CUSTOM: [(&str, &str, &str); 6] = [
    ("bike", "blank", "{}"),
    ("walk", "blank", "{}"),
    ("bike", "safer", r#"{"primary": 0.2, "parks": 5}"#),
    ("bike", "blank", r#"{"busy": 0.2, "crossings": 0.2, "turns": 0.2, "detour": 0.5}"#),
    ("bike", "explore", r#"{"sights": 5, "vibrant": 5, "detour": 5}"#),
    ("walk", "blank", r#"{"sidewalks": 5, "busy": 0.2, "paths": 5}"#),
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sidewinder(args: &[&str], graph: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder")).args(args).arg(graph).output().unwrap();
    assert!(out.status.success(), "sidewinder {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// The fixture's map, with its areas and landmarks, in a directory of its own.
fn map(dir: &Path) -> PathBuf {
    let pbf = root().join("tests/fixtures/tower-grove.osm.pbf");
    let graph = dir.join("guard.byway");
    let pbf = pbf.to_str().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["build", "--pbf", pbf, "--out"])
        .arg(&graph)
        .env("SIDEWINDER_BUILT_AT", "1700000000")
        .output()
        .unwrap();
    assert!(out.status.success(), "sidewinder build: {}", String::from_utf8_lossy(&out.stderr));
    sidewinder(&["areas", "--pbf", pbf, "--graph"], &graph);
    sidewinder(&["landmarks", "--graph"], &graph);
    graph
}

/// FNV-1a over the line, to six decimals (about 10 cm).
fn line_hash(coords: &[Value]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in coords {
        let s = format!("{:.6},{:.6};", c[0].as_f64().unwrap(), c[1].as_f64().unwrap());
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// What the guard keeps of an answer.
fn summary(answer: Result<Value, sidewinder_server::Problem>) -> Value {
    let a = match answer {
        Ok(a) => a,
        Err(p) => return json!({"code": p.code}),
    };
    let round = |v: &Value| (v.as_f64().unwrap_or(f64::NAN) * 10.0).round() / 10.0;
    let coords = a["geometry"]["coordinates"].as_array().cloned().unwrap_or_default();
    json!({
        "distance": round(&a["distance"]),
        "duration": round(&a["duration"]),
        "ascent": round(&a["ascent"]),
        "steps": a["steps"].as_array().map_or(0, Vec::len),
        "points": coords.len(),
        "line": line_hash(&coords),
    })
}

#[test]
fn fixture_routes_match_the_baseline() {
    let dir = std::env::temp_dir().join(format!("sidewinder-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let graph = map(&dir);
    let app = sidewinder_cli::maps::server_app_with(std::slice::from_ref(&graph), true, false, true).unwrap();
    let trips: Value = serde_json::from_str(&std::fs::read_to_string(root().join("guard/trips.json")).unwrap()).unwrap();
    let mut answers = BTreeMap::new();
    for trip in trips["trips"].as_array().unwrap() {
        for (mode, profile) in PROFILES {
            let body: RouteBody = sidewinder_server::street::read(json!({"waypoints": trip["waypoints"], "mode": mode, "profile": profile})).unwrap();
            answers.insert(format!("{} {mode}/{profile}", trip["name"].as_str().unwrap()), summary(app.route(&body)));
        }
        for (mode, profile, prefs) in CUSTOM {
            let prefs: Value = serde_json::from_str(prefs).unwrap();
            let mut ask = json!({"waypoints": trip["waypoints"], "mode": mode, "profile": profile});
            let mut key = format!("{} {mode}/{profile}", trip["name"].as_str().unwrap());
            if prefs.as_object().is_some_and(|o| !o.is_empty()) {
                key += &format!(" {prefs}");
                ask["preferences"] = prefs;
            }
            let body: RouteBody = sidewinder_server::street::read(ask).unwrap();
            answers.insert(key, summary(app.route(&body)));
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    let path = root().join("guard/baseline.json");
    let now = json!({"about": "The guard's recorded answers (crates/cli/tests/guard.rs); rewrite with SIDEWINDER_GUARD_UPDATE=1.", "answers": answers});
    if std::env::var_os("SIDEWINDER_GUARD_UPDATE").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
        eprintln!("guard: recorded {} answers in {}", answers.len(), path.display());
        return;
    }
    let before: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("guard/baseline.json: record it with SIDEWINDER_GUARD_UPDATE=1")).unwrap();
    let before = before["answers"].as_object().unwrap();
    let mut changed = Vec::new();
    for (key, answer) in &answers {
        match before.get(key) {
            Some(old) if old == answer => {}
            Some(old) => changed.push(format!("{key}: was {old}, now {answer}")),
            None => changed.push(format!("{key}: new, {answer}")),
        }
    }
    changed.extend(before.keys().filter(|k| !answers.contains_key(*k)).map(|k| format!("{k}: no longer asked")));
    assert!(
        changed.is_empty(),
        "{} of {} answers differ from guard/baseline.json:\n{}\nIf that's meant, record them with SIDEWINDER_GUARD_UPDATE=1 and bump the version.",
        changed.len(),
        answers.len(),
        changed.join("\n")
    );
}
