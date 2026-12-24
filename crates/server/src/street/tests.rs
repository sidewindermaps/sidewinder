//! The street choice: mode, profile, preferences and modifiers across endpoints.
//! preferences and modifiers on every endpoint that plans on streets; every
//! request read strictly; every answer with its `meta` and its `profile`.
use crate::support::at;
use crate::town::{town, write_pool};
use crate::*;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use tower::ServiceExt;

fn tower_grove() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
        Box::leak(Box::new(sidewinder_build::build(ex, None).unwrap().0))
    })
}

const A: [f64; 2] = [-90.2595, 38.6076];
const B: [f64; 2] = [-90.2470, 38.6052];

async fn call(app: &Arc<App>, path: &str, body: Value) -> (u16, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(app.clone()).oneshot(req).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn get(app: &Arc<App>, path: &str) -> (u16, Value) {
    let response = router(app.clone()).oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Each endpoint that takes a street choice, with a valid body without one.
fn endpoints() -> Vec<(&'static str, Value)> {
    vec![
        ("route", json!({"waypoints": [A, B]})),
        ("snap", json!({"point": A, "maxDistance": 50})),
        ("loop", json!({"from": A, "distance": 2000})),
        ("sketch", json!({"line": [A, B]})),
        ("detours", json!({"from": A, "to": B, "stops": [B]})),
        ("matrix", json!({"from": A, "to": [B]})),
        ("annotate", json!({"line": [A, B]})),
        ("isochrone", json!({"from": A, "bands": [300]})),
        ("corridors", json!({"from": A, "maxDuration": 300})),
        ("profiles/prepare", json!({})),
    ]
}

/// Every endpoint answers a built-in and a blank custom profile, by bike and
/// on foot, and says which profile it was, beside its `meta`.
#[tokio::test]
async fn every_endpoint_answers_a_built_in_and_a_custom_profile() {
    let app = Arc::new(App::new(tower_grove()));
    for (endpoint, body) in endpoints() {
        for (mode, profile, preferences) in [
            ("bike", "safer", json!({})),
            ("walk", "chill", json!({})),
            ("bike", "blank", json!({"residential": 2, "busy": 0.3})),
            ("walk", "blank", json!({"parks": 2})),
            ("bike", "explore", json!({"hills": 0.2})),
        ] {
            let mut body = body.clone();
            body["mode"] = json!(mode);
            body["profile"] = json!(profile);
            body["preferences"] = preferences.clone();
            let (status, a) = call(&app, &format!("/v1/{endpoint}"), body).await;
            let ok = if endpoint == "profiles/prepare" { 202 } else { 200 };
            assert_eq!(status, ok, "{endpoint} {mode} {profile}: {a}");
            if endpoint == "profiles/prepare" {
                assert!(a["id"].as_str().unwrap().starts_with("p2-"));
                continue;
            }
            assert_eq!(a["profile"]["start"], json!(profile), "{endpoint}");
            assert_eq!(a["meta"]["engine"], "sidewinder", "{endpoint}");
            assert_eq!(a["meta"]["maps"][0]["region"], json!(app.maps[0].region()), "{endpoint}");
            assert!(a["attribution"].is_array(), "{endpoint}");
        }
    }
}

/// A built-in with only `hills` set stays a built-in: the same model as its
/// hill setting, never a custom profile.
#[test]
fn hills_alone_keeps_a_built_in() {
    for (mode, profile, hills) in [
        ("bike", "safer", 0.2),
        ("bike", "scofflaw", 5.0),
        ("walk", "chill", 0.45),
        ("walk", "direct", 5.0),
    ] {
        let p = crate::street::model(mode, profile, json!({"hills": hills}), json!({}));
        assert!(!p.custom, "{mode} {profile}");
        assert_ne!(p.hills, "any");
        let other = if profile == "scofflaw" {
            json!({"hills": hills, "alleys": 2})
        } else {
            json!({"hills": hills, "parks": 2})
        };
        assert!(
            crate::street::model(mode, profile, other, json!({})).custom,
            "{mode} {profile} with another preference"
        );
    }
    // Scofflaw takes hills and alleys, and nothing else.
    let p = crate::street::model("bike", "scofflaw", json!({"alleys": 2}), json!({}));
    assert!(p.custom && p.alleycat_alley > 3.0);
}

/// Every endpoint refuses a field it doesn't take, by its name, and so the
/// old names: nothing is silently ignored.
#[tokio::test]
async fn every_endpoint_refuses_unknown_and_old_fields() {
    let app = Arc::new(App::new(tower_grove()));
    for (endpoint, body) in endpoints() {
        for (key, value) in [("bogus", json!(1)), ("vibe", json!("calm")), ("rider", json!({})), ("tune", json!({}))] {
            let mut body = body.clone();
            body[key] = value;
            let (status, a) = call(&app, &format!("/v1/{endpoint}"), body).await;
            assert_eq!(status, 400, "{endpoint} {key}: {a}");
            assert_eq!(a["code"], "bad_request");
            assert!(a["message"].as_str().unwrap().contains(&format!("no field called {key}")), "{endpoint}: {a}");
        }
    }
    for path in [
        "/v2/route",
        "/v2/loop",
        "/v2/sketch",
        "/v2/detours",
        "/v2/reach",
        "/v2/profiles/prepare",
        "/v1/reach",
    ] {
        let (status, a) = call(&app, path, json!({"waypoints": [A, B]})).await;
        assert_eq!((status, a["code"].as_str()), (404, Some("not_found")), "{path}");
    }
    assert_eq!(get(&app, "/v2/health").await.0, 404);
}

/// Refusals speak a rider's words, naming what was sent.
#[tokio::test]
async fn refusals_speak_a_riders_words() {
    let app = Arc::new(App::new(tower_grove()));
    for (path, body, message) in [
        (
            "route",
            json!({"waypoints": [A, B], "profile": "bike"}),
            "mode is bike, walk or car. Send mode: \"bike\".",
        ),
        ("route", json!({"waypoints": [A, B], "profile": "foot"}), "Send mode: \"walk\"."),
        ("route", json!({"waypoints": [A, B], "mode": "foot"}), "There's no foot mode."),
        ("loop", json!({"from": A, "distance": 2000, "mode": "car"}), "There's no car mode for loop."),
        (
            "route",
            json!({"waypoints": [A, B], "profile": "calm"}),
            "There's no profile called calm for bikes.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "walk", "profile": "safer"}),
            "There's no profile called safer for walks.",
        ),
        (
            "loop",
            json!({"from": A, "distance": 2000, "profile": "scofflaw"}),
            "Loops can be safer, direct, explore or blank.",
        ),
        (
            "sketch",
            json!({"line": [A, B], "profile": "scofflaw"}),
            "Sketches can be safer, direct, explore or blank.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "preferences": {"park": 2}}),
            "There's no preference called park.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "preferences": {"sidewalks": 2}}),
            "sidewalks is a walking preference.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "preferences": {"parks": 9}}),
            "parks is a number from 0.2 to 5.",
        ),
        ("route", json!({"waypoints": [A, B], "preferences": 2}), "preferences is an object of numbers"),
        (
            "route",
            json!({"waypoints": [A, B], "profile": "direct", "preferences": {"crossings": 2}}),
            "Direct doesn't price crossings",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "profile": "scofflaw", "preferences": {"parks": 2}}),
            "Scofflaw takes only hills and alleys.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "modifiers": {"wheels": true}}),
            "There's no modifier called wheels",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "modifiers": {"cargo": 1}}),
            "The modifier cargo is true or false.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "modifiers": {"stepFree": true}}),
            "stepFree is a walking modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "walk", "modifiers": {"cargo": true}}),
            "cargo is a bike modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "modifiers": {"avoidTolls": true}}),
            "avoidTolls is a driving modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "walk", "modifiers": {"avoidFerries": true}}),
            "avoidFerries is a driving modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "car", "modifiers": {"cargo": true}}),
            "cargo is a bike modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "car", "modifiers": {"stepFree": true}}),
            "stepFree is a walking modifier.",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "hills": 2}),
            "hills is a preference: send it in preferences",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "car", "tolls": 0.5}),
            "tolls is a preference: send it in preferences",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "cargo": true}),
            "cargo is a modifier: send it in modifiers",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "car", "avoidTolls": true}),
            "avoidTolls is a modifier: send it in modifiers",
        ),
        (
            "route",
            json!({"waypoints": [A, B], "mode": "car", "avoidFerries": true}),
            "avoidFerries is a modifier: send it in modifiers",
        ),
        (
            "matrix",
            json!({"from": A, "points": [B]}),
            "There's no field called points in a matrix request.",
        ),
        ("annotate", json!({"coords": [A, B]}), "There's no field called coords in an annotate request."),
    ] {
        let (status, a) = call(&app, &format!("/v1/{path}"), body.clone()).await;
        assert_eq!(status, 400, "{body}: {a}");
        assert!(a["message"].as_str().unwrap().contains(message), "{body}: {a}");
    }
    // Keyless local servers allow car routing out of the box.
    assert_eq!(call(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "car"})).await.0, 200);
    // A modifier for the other mode is fine when false.
    let walk = json!({"waypoints": [A, B], "mode": "walk", "modifiers": {"newRider": false, "cargo": false, "stepFree": true}});
    assert_eq!(call(&app, "/v1/route", walk).await.0, 200);
}

/// Health lists each mode's profiles and preferences; it has no `profiles`
/// or `map`, and the hierarchy is for internal keys.
#[tokio::test]
async fn health_lists_the_modes() {
    let app = Arc::new(App::new(tower_grove()));
    let (_, h) = get(&app, "/v1/health").await;
    assert_eq!(h["engine"], "sidewinder");
    assert!(h.get("profiles").is_none() && h.get("map").is_none() && h.get("hierarchy").is_none());
    assert_eq!(h["modes"]["bike"]["profiles"], json!(["safer", "direct", "explore", "scofflaw", "blank"]));
    assert_eq!(h["modes"]["walk"]["profiles"], json!(["chill", "direct", "explore", "blank"]));
    // Canonical preferences only (no deprecated `lively` advertised in 3.5.0).
    assert_eq!(h["modes"]["bike"]["preferences"].as_array().unwrap().len(), 23);
    assert_eq!(h["modes"]["walk"]["preferences"].as_array().unwrap().len(), 21);
    assert_eq!(
        h["modes"]["walk"]["preferences"].as_array().unwrap()[8..15],
        [
            json!("parks"),
            json!("vibrant"),
            json!("indie"),
            json!("nightlife"),
            json!("food"),
            json!("culture"),
            json!("waterfront")
        ]
    );
    assert_eq!(h["modes"]["bike"]["renamed"], json!({}));
    assert_eq!(h["modes"]["walk"]["renamed"], json!({}));
    assert!(h["modes"].get("car").is_some(), "keyless local server drives on a map with car ways");
    assert_eq!(h["modes"]["car"]["profiles"], json!(["fastest", "no-highways", "fewer-turns", "blank"]));
    assert_eq!(h["modes"]["car"]["preferences"].as_array().unwrap().len(), 11);
    assert_eq!(h["modes"]["car"]["takes"]["blank"].as_array().unwrap().len(), 11);
    assert_eq!(h["modes"]["car"]["takes"]["fastest"].as_array().unwrap().len(), 9);
    assert_eq!(h["modes"]["car"]["takes"]["fewer-turns"].as_array().unwrap().len(), 10);
    assert_eq!(h["modes"]["car"]["renamed"], json!({}));
    let keyed = Arc::new(App::new(tower_grove()).with_keys(vec!["k".into()]));
    let (_, kh) = get(&keyed, "/v1/health").await;
    assert!(
        kh["modes"].get("car").is_none(),
        "keyed server without a driving plan omits car from public health"
    );
    let takes = &h["modes"]["bike"]["takes"];
    assert_eq!(takes["blank"].as_array().unwrap().len(), 23);
    assert_eq!(takes["safer"].as_array().unwrap().len(), 23);
    assert!(!takes["direct"].as_array().unwrap().contains(&json!("crossings")));
    assert_eq!(takes["explore"].as_array().unwrap().len(), 23, "Explore takes turns since 1.5.0");
    assert_eq!(takes["scofflaw"], json!(["alleys", "hills"]));
    let internal: Value = serde_json::from_slice(&app.internal_health(false)).unwrap();
    assert_eq!(internal["hierarchy"], json!({app.maps[0].region(): "none"}));
}

#[test]
fn the_custom_cache_forgets_the_least_recently_used() {
    let g = town();
    let map = Map::new(g);
    let blank = |k: i32| {
        sidewinder_core::preferences::resolve(
            "bike",
            Some("blank"),
            Some(&json!({"parks": sidewinder_core::preferences::step_value(k)})),
            Default::default(),
        )
        .unwrap()
        .params
    };
    let first = map.metric(&blank(-16));
    for i in 0..profiles::CUSTOM_METRICS as i32 + 40 {
        // Keep the first in use: it stays.
        assert!(Arc::ptr_eq(&first, &map.metric(&blank(-16))));
        let mut p = blank(i % 33 - 16);
        p.right = 5.0 + i as f32;
        map.metric(&p);
        assert!(map.custom_metrics() <= profiles::CUSTOM_METRICS);
    }
    assert_eq!(map.custom_metrics(), profiles::CUSTOM_METRICS);
    assert!(Arc::ptr_eq(&first, &map.metric(&blank(-16))));
    // Built-ins never go in it.
    let safer = Params::builtin("safer", None).unwrap();
    map.metric(&safer);
    assert_eq!(map.custom_metrics(), profiles::CUSTOM_METRICS);
}

/// On a map with a hierarchy: a custom profile is searched under the pool
/// profile that bounds it best, divided by λ, with the same routes as with
/// no estimate at all; the answer says how close the estimate was; and a
/// divisor past `KEEP_LANDMARKS_ABOVE_LAMBDA` leaves a custom profile on
/// its landmarks, as it does a built-in's settings.
#[test]
fn custom_profiles_under_the_pool() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-v2-pool-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct", "bike-blank"]);
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    let without_blank = write_pool(g, &dir.join("no-blank"), &["safer", "direct", "explore", "walk-direct"]);
    let with = App::of(Map::new(g).with_hierarchy(Some(pool)));
    let fewer = App::of(Map::new(g).with_hierarchy(Some(without_blank)));
    let plain = App::of(Map::new(g));
    let resolve = |mode: &str, profile: &str, prefs: Value| {
        sidewinder_core::preferences::resolve(mode, Some(profile), Some(&prefs), Default::default())
            .unwrap()
            .params
    };
    for (mode, profile, prefs, estimate, estimate_without_blank) in [
        ("bike", "safer", json!({}), "own", "own"),
        ("bike", "safer", json!({"parks": 1.5}), "shared", "shared"),
        ("bike", "safer", json!({"busy": 0.2, "primary": 0.2}), "shared", "shared"),
        ("bike", "safer", json!({"parks": 5, "vibrant": 5}), "none", "none"),
        ("bike", "blank", json!({}), "own", "none"),
        ("bike", "blank", json!({"residential": 2}), "shared", "none"),
        ("bike", "explore", json!({"detour": 2}), "shared", "shared"),
        ("walk", "blank", json!({}), "shared", "shared"),
        ("walk", "direct", json!({"sidewalks": 5}), "own", "own"),
    ] {
        let p = resolve(mode, profile, prefs.clone());
        assert_eq!(with.maps[0].estimate_of(&p), estimate, "{mode} {profile} {prefs}");
        assert_eq!(fewer.maps[0].estimate_of(&p), estimate_without_blank, "{mode} {profile} {prefs} without blank");
        let m = with.maps[0].metric(&p);
        // The same routes as without any estimate.
        for (a, b) in [(at(g, 3, 0.4), at(g, 200, 0.6)), (at(g, 250, 0.1), at(g, 40, 0.9))] {
            let body = |app: &App| -> Value {
                let mut body: RouteBody = crate::street::read(json!({"waypoints": [a.point, b.point], "mode": mode})).unwrap();
                body.street.as_mut().unwrap().params = p.clone();
                app.route(&body).unwrap()
            };
            let (x, y) = (body(&with), body(&plain));
            assert_eq!(x["geometry"], y["geometry"], "{mode} {profile} {prefs}");
            assert_eq!(x["distance"], y["distance"]);
        }
        if estimate == "own" || estimate == "shared" {
            assert!(
                m.potential.as_ref().is_some_and(|e| e.divide <= profiles::POTENTIAL_LAMBDA_MAX),
                "{mode} {profile} {prefs}"
            );
        }
    }
    // Custom profiles use the hierarchy potential regardless of divisor.
    let pool = write_pool(g, &dir.join("again"), &["safer"]);
    let with_hier = App::of(Map::new(g).with_hierarchy(Some(pool)));
    let wide = resolve("bike", "safer", json!({"parks": 5, "vibrant": 5, "sights": 5}));
    let m = with_hier.maps[0].metric(&wide);
    assert!(m.potential.is_some());
    let mild = resolve("bike", "safer", json!({"parks": 2}));
    let m = with_hier.maps[0].metric(&mild);
    assert!(m.potential.is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}
