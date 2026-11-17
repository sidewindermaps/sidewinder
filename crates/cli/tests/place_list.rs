//! `serve --place-list`: a bad places file refuses to start, naming the
//! feature and the problem, before a map is read (docs/API.md, "A places file").
use std::process::Command;

fn serve(list: &str, text: Option<&str>) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!("sidewinder-cli-place-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(list);
    if let Some(text) = text {
        std::fs::write(&path, text).unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["serve", "--graph"])
        .arg(dir.join("no-such-map.byway"))
        .arg("--place-list")
        .arg(&path)
        .env_remove("SIDEWINDER_API_KEYS")
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn a_bad_file_refuses_to_start_and_names_the_feature() {
    let (ok, err) = serve(
        "no-name.geojson",
        Some(
            r#"{"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {"id": "a", "name": "A"}, "geometry": {"type": "Point", "coordinates": [0, 0]}},
            {"type": "Feature", "properties": {"id": "b"}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]}"#,
        ),
    );
    assert!(!ok);
    assert!(
        err.contains("no-name.geojson") && err.contains("feature 2 (id \"b\"): name is missing"),
        "{err}"
    );
    assert!(!err.contains("no-such-map"), "the file is checked before the map: {err}");
}

#[test]
fn a_missing_file_refuses_to_start() {
    let (ok, err) = serve("absent.geojson", None);
    assert!(!ok);
    assert!(err.contains("the place list") && err.contains("absent.geojson"), "{err}");
}

#[test]
fn a_good_file_goes_on_to_the_map() {
    let (ok, err) = serve(
        "good.geojson",
        Some(
            r#"{"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {"id": "a", "name": "A"}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]}"#,
        ),
    );
    assert!(!ok);
    assert!(err.contains("place list: 1 places"), "{err}");
    assert!(err.contains("no-such-map"), "{err}");
}
