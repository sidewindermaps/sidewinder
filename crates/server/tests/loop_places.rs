//! Loops past places worth seeing (`/v1/loop` with `passPlaces`, docs/API.md,
//! "POST /v1/loop"), from a places file (`serve --place-list`): the Tower
//! Grove routing fixture (tests/fixtures/tower-grove.osm.pbf, OSM ODbL) and
//! `tests/fixtures/place-list.geojson`, a few made-up sights in and beside
//! the park.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::{App, router};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const START: [f64; 2] = [-90.2555, 38.6075];

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

fn app() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/place-list.geojson");
        Arc::new(App::new(graph()).with_place_source(Arc::new(PlaceList::load(&path).expect("the fixture loads"))))
    })
    .clone()
}

async fn post_to(app: Arc<App>, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/v1/loop")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

async fn a_loop_on(app: Arc<App>, body: Value) -> Value {
    let (s, v) = post_to(app, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn a_loop(body: Value) -> Value {
    a_loop_on(app(), body).await
}

fn request(mode: &str, distance: u32, seed: i64, pass_places: Option<Value>) -> Value {
    let mut body = json!({"from": START, "mode": mode, "distance": distance, "seed": seed});
    if let Some(p) = pass_places {
        body["passPlaces"] = p;
    }
    body
}

/// The places named: (id, planned).
fn named(v: &Value) -> Vec<(String, bool)> {
    v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["planned"].as_bool().unwrap()))
        .collect()
}

/// The answer without what `passPlaces` adds, or what varies by the run.
fn loop_only(v: &Value) -> Value {
    let mut v = v.clone();
    let o = v.as_object_mut().unwrap();
    o.remove("passPlaces");
    o["attribution"].as_array_mut().unwrap().retain(|c| c["source"] != "made-up");
    let meta = o["meta"].as_object_mut().unwrap();
    meta.remove("ms");
    meta.remove("places");
    meta.remove("work");
    v
}

#[tokio::test]
async fn places_are_picked_passed_and_named() {
    let mut planned_somewhere = 0;
    for mode in ["bike", "walk"] {
        for seed in 0..4 {
            let v = a_loop(request(mode, 3000, seed, Some(json!({})))).await;
            let plain = a_loop(request(mode, 3000, seed, None)).await;
            let pp = &v["passPlaces"];
            let places = pp["places"].as_array().unwrap();
            assert!(!places.is_empty() && places.len() <= 3, "{mode} {seed}: {pp}");
            for p in places {
                // Every place named is passed, within 40 m of the loop's line, at its edge for the garden.
                assert!((0..=40).contains(&p["off"].as_i64().unwrap()), "{p}");
                for k in ["at", "side", "index", "planned", "point", "detourScore"] {
                    assert!(p.get(k).is_some(), "{k} in {p}");
                }
                // A loop prices no place alone.
                assert!(p.get("extraDuration").is_none(), "{p}");
            }
            // The section a route's has, but the budget: a loop's length is its budget.
            assert!(pp.get("budget").is_none() && pp["unknown"] == json!([]), "{pp}");
            assert_eq!(pp["plain"], json!({"distance": plain["distance"], "duration": plain["duration"]}));
            let extra = (v["duration"].as_f64().unwrap() - plain["duration"].as_f64().unwrap()).max(0.0);
            assert!((pp["extraDuration"].as_f64().unwrap() - extra).abs() <= 1.0, "{pp}");
            if named(&v).iter().any(|n| n.1) {
                planned_somewhere += 1;
                assert_ne!(v["geometry"], plain["geometry"]);
            } else {
                assert_eq!(loop_only(&v), loop_only(&plain), "named only places passed anyway: the plain loop");
            }
            // The stamp, the file's credit once, and the loop's own fields.
            assert_eq!(v["meta"]["places"], json!([{"region": "tower-grove", "builtAt": "2026-11-17T00:00:00Z"}]));
            let credits = v["attribution"].as_array().unwrap();
            assert_eq!(credits.iter().filter(|c| c["source"] == "made-up").count(), 1, "{credits:?}");
            assert_eq!(v["loop"], json!({"target": {"distance": 3000.0}, "seed": seed}));
            let coords = v["geometry"]["coordinates"].as_array().unwrap();
            assert_eq!(coords.first(), coords.last());
        }
    }
    assert!(planned_somewhere >= 4, "{planned_somewhere} of 8 loops planned past a place");
}

#[tokio::test]
async fn the_length_stays_the_riders() {
    for mode in ["bike", "walk"] {
        for (target, seeds) in [(2000.0, 0..4), (3000.0, 0..4)] {
            for seed in seeds {
                let v = a_loop(request(mode, target as u32, seed, Some(json!({})))).await;
                let d = v["distance"].as_f64().unwrap();
                // Within 15% of the target, as any loop (rounding aside).
                assert!((d / target - 1.0).abs() <= 0.151, "{mode} {target} {seed}: {d}");
            }
        }
    }
    // And by time: within 15% of the duration asked.
    let v = a_loop(json!({"from": START, "mode": "bike", "duration": 600, "passPlaces": {}})).await;
    assert!((v["duration"].as_f64().unwrap() / 600.0 - 1.0).abs() <= 0.151, "{}", v["duration"]);
    assert_eq!(v["loop"]["target"], json!({"duration": 600.0}));
}

#[tokio::test]
async fn another_seed_gives_other_places() {
    let mut sets: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut lines = BTreeSet::new();
    for seed in 0..6 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({})))).await;
        let mut ids: Vec<String> = named(&v).into_iter().filter(|n| n.1).map(|n| n.0).collect();
        ids.sort();
        sets.insert(ids);
        lines.insert(v["geometry"].to_string());
    }
    assert!(sets.len() >= 3, "{sets:?}");
    assert!(lines.len() >= 4, "{} loops of 6 differ", lines.len());
    // The same seed, the same loop.
    let a = a_loop(request("bike", 3000, 2, Some(json!({})))).await;
    let b = a_loop(request("bike", 3000, 2, Some(json!({})))).await;
    assert_eq!(loop_only(&a), loop_only(&b));
    assert_eq!(a["passPlaces"], b["passPlaces"]);
}

#[tokio::test]
async fn interests_floors_exclude_and_max() {
    // Only the garden has "nature".
    for seed in 0..3 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({"interests": ["nature"]})))).await;
        let ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
        assert!(ids.iter().all(|id| id == "garden"), "{ids:?}");
    }
    // Excluded places are never named.
    for seed in 0..3 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({"exclude": ["garden", "statue-off-the-way"]})))).await;
        assert!(named(&v).iter().all(|n| n.0 == "statue-on-the-way"), "{:?}", named(&v));
    }
    // At most max.
    for seed in 0..3 {
        let v = a_loop(request("walk", 3000, seed, Some(json!({"max": 1})))).await;
        assert!(named(&v).len() <= 1, "{:?}", named(&v));
    }
}

#[tokio::test]
async fn with_no_places_near_the_loop_is_the_plain_one() {
    // Unknown interests: nothing qualifies, and they're said.
    let plain = a_loop(request("bike", 3000, 1, None)).await;
    assert!(plain.get("passPlaces").is_none() && plain["meta"].get("places").is_none(), "{}", plain["meta"]);
    let v = a_loop(request("bike", 3000, 1, Some(json!({"interests": ["no-such-interest"]})))).await;
    assert_eq!(
        (v["passPlaces"]["places"].clone(), v["passPlaces"]["unknown"].clone()),
        (json!([]), json!(["no-such-interest"]))
    );
    assert_eq!(v["passPlaces"]["extraDuration"], json!(0));
    assert_eq!(loop_only(&v), loop_only(&plain));
    // A places file with nothing nearby: an honest empty list, not a failure.
    let far = PlaceList::parse(
        &json!({"type": "FeatureCollection", "region": "far", "builtAt": "2026-11-17T00:00:00Z", "features": [
            {"type": "Feature", "properties": {"id": "far", "name": "Far Away", "score": 10},
             "geometry": {"type": "Point", "coordinates": [-90.40, 38.70]}}]})
        .to_string(),
        "t",
    )
    .unwrap();
    let far_app = Arc::new(App::new(graph()).with_place_source(Arc::new(far)));
    for mode in ["bike", "walk"] {
        let plain = a_loop_on(far_app.clone(), request(mode, 3000, 0, None)).await;
        let v = a_loop_on(far_app.clone(), request(mode, 3000, 0, Some(json!({})))).await;
        let pp = &v["passPlaces"];
        assert_eq!(
            (pp["places"].clone(), pp["dropped"].clone(), pp["extraDuration"].clone()),
            (json!([]), json!([]), json!(0)),
            "{pp}"
        );
        assert_eq!(v["meta"]["places"], json!([{"region": "far", "builtAt": "2026-11-17T00:00:00Z"}]));
        let mut v = v.clone();
        v.as_object_mut().unwrap().remove("passPlaces");
        let strip = |v: &mut Value| {
            let meta = v["meta"].as_object_mut().unwrap();
            meta.remove("ms");
            meta.remove("places");
        };
        let mut plain = plain.clone();
        strip(&mut v);
        strip(&mut plain);
        assert_eq!(v, plain, "{mode}: the plain loop, its work too");
    }
    // No place source at all: the same, with no stamp.
    let bare = Arc::new(App::new(graph()));
    let v = a_loop_on(bare, request("bike", 3000, 0, Some(json!({})))).await;
    assert_eq!((v["passPlaces"]["places"].clone(), v["meta"]["places"].clone()), (json!([]), json!([])));
}

#[tokio::test]
async fn refusals() {
    for (pp, message) in [
        (
            json!({"maxExtraDuration": 60}),
            "passPlaces.maxExtraDuration is for routes: a loop's places fit inside its length.",
        ),
        (
            json!({"maxExtraShare": 0.1}),
            "passPlaces.maxExtraShare is for routes: a loop's places fit inside its length.",
        ),
        (
            json!({"corridor": 300}),
            "passPlaces.corridor is for routes: a loop's places fit inside its length.",
        ),
        (json!({"max": 6}), "passPlaces.max is a whole number from 1 to 5."),
        (json!({"within": 5}), "passPlaces.within is a number of metres from 10 to 200."),
    ] {
        let (s, v) = post_to(app(), request("bike", 3000, 0, Some(pp))).await;
        assert_eq!((s, v["message"].as_str()), (StatusCode::BAD_REQUEST, Some(message)), "{v}");
    }
    let (s, v) = post_to(app(), request("bike", 3000, 0, Some(json!({"nearby": true})))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")), "{v}");
}
