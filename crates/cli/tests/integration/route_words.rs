//! `sidewinder route` takes a model by name or a request's own words (mode,
//! profile, preferences, modifiers): the same words give the same route as
//! the model they stand for, and legacy names still work.
use std::{path::PathBuf, process::Command};

fn route(graph: &std::path::Path, words: &[&str]) -> Result<String, String> {
    let out = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
        .args(["route", "--graph"])
        .arg(graph)
        .args(words)
        .args(["--from", "-90.2540,38.6075", "--to", "-90.2460,38.6075"])
        .output()
        .unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    // The first line has timings and the memory peak; the turns after it are the route.
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    Ok(text.split_once('\n').map_or(String::new(), |(_, turns)| turns.to_string()))
}

#[test]
fn route_takes_a_models_name_or_a_requests_words() {
    let dir = std::env::temp_dir().join(format!("sidewinder-route-words-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (graph, _) = sidewinder_build::build(extract, None).unwrap();
    let path = dir.join("map.swmap");
    sidewinder_core::graph::save(&graph, &path).unwrap();

    for (words, same_as) in [
        (&["--mode", "bike", "--profile", "safer"][..], &["--model", "safer"][..]),
        (&["--mode", "bike", "--profile", "calm"], &["--model", "calm"]),
        (&["--mode", "bike", "--profile", "scofflaw"], &["--model", "scofflaw"]),
        (&["--mode", "bike", "--profile", "alleycat"], &["--model", "alleycat"]),
        (&["--mode", "bike", "--profile", "explore"], &["--model", "explore"]),
        (&["--mode", "walk"], &["--model", "walk-chill"]),
        (&["--mode", "foot", "--profile", "calm"], &["--model", "walk-local"]),
        (&["--mode", "walk", "--profile", "direct"], &["--model", "walk-direct"]),
        (&["--mode", "car", "--profile", "no-highways"], &["--model", "car-no-highways"]),
        (&["--mode", "car", "--profile", "no-motorways"], &["--model", "car-no-motorways"]),
        (&[], &["--model", "safer"]),
    ] {
        assert_eq!(route(&path, words).unwrap(), route(&path, same_as).unwrap(), "{words:?} against {same_as:?}");
    }
    // The old and the new name of a model are one model.
    assert_eq!(route(&path, &["--model", "calm"]).unwrap(), route(&path, &["--model", "safer"]).unwrap());
    // Preferences go on top of a profile's model, and so do modifiers.
    let preferred = route(&path, &["--mode", "bike", "--profile", "explore", "--preferences", r#"{"parks":1.5}"#]);
    assert!(preferred.is_ok(), "{preferred:?}");
    let modified = route(&path, &["--mode", "bike", "--modifiers", r#"{"newRider":true,"cargo":true}"#]);
    assert!(modified.is_ok(), "{modified:?}");
    let car_pref = route(
        &path,
        &["--mode", "car", "--profile", "blank", "--preferences", r#"{"motorways":0.2,"turns":0.5}"#],
    );
    assert!(car_pref.is_ok(), "{car_pref:?}");
    let car_mod = route(&path, &["--mode", "car", "--modifiers", r#"{"avoidTolls":true,"avoidFerries":true}"#]);
    assert!(car_mod.is_ok(), "{car_mod:?}");

    for (words, said) in [
        (&["--model", "safer", "--mode", "bike"][..], "names a model whole"),
        (&["--mode", "boat"], "There's no boat mode"),
        (&["--mode", "walk", "--profile", "scofflaw"], "no profile called scofflaw for walks"),
        (&["--mode", "bike", "--profile", "chill"], "no profile called chill for bikes"),
        (&["--mode", "car", "--profile", "calm"], "no profile called calm for drives"),
        (&["--mode", "bike", "--modifiers", r#"{"hills":true}"#], "no modifier called hills"),
        (&["--mode", "bike", "--modifiers", r#"{"cargo":"yes"}"#], "true or false"),
        (
            &["--mode", "bike", "--modifiers", r#"{"avoidTolls":true}"#],
            "avoidTolls is a driving modifier.",
        ),
        (
            &["--mode", "walk", "--modifiers", r#"{"avoidFerries":true}"#],
            "avoidFerries is a driving modifier.",
        ),
        (&["--mode", "car", "--modifiers", r#"{"newRider":true}"#], "newRider is a bike modifier."),
        (&["--mode", "car", "--modifiers", r#"{"stepFree":true}"#], "stepFree is a walking modifier."),
        (&["--mode", "bike", "--preferences", r#"{"park":1.5}"#], "There's no preference called park."),
        (&["--mode", "bike", "--preferences", r#"{"park":"#], "Couldn't read those preferences"),
        (
            &["--mode", "bike", "--profile", "direct", "--preferences", r#"{"crossings":2}"#],
            "Direct doesn't price crossings",
        ),
    ] {
        let error = route(&path, words).unwrap_err();
        assert!(error.contains(said), "{words:?}: {error}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
