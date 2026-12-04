//! Hierarchy routing through the HTTP router and public API: routes with a
//! hierarchy match routes without it, internal health reports per-model
//! estimates, every endpoint serves without landmarks, and long drives lift the
//! 100 km cap where the hierarchy carries car weights.
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;
#[path = "support/town.rs"]
mod town;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::{self, Graph};
use sidewinder_server::{App, Map, RouteBody, router, street};
use std::sync::Arc;
use support::{Network, at};
use tower::ServiceExt;
use town::{town, write_pool};

async fn health(app: &Arc<App>, key: Option<&str>) -> Value {
    let mut req = Request::get("/v1/health");
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_map_with_its_hierarchy_answers_the_same_routes_and_says_so() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-server-hierarchy-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct"]);
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    let with = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_keys(vec!["internal".into()]));
    let without = Arc::new(App::of(Map::new(g)).with_keys(vec!["internal".into()]));
    let trips = [
        vec![at(g, 3, 0.4).point, at(g, 200, 0.6).point],
        vec![at(g, 250, 0.1).point, at(g, 40, 0.9).point],
        vec![at(g, 120, 0.5).point, at(g, 10, 0.5).point, at(g, 300, 0.3).point],
        vec![at(g, 77, 0.2).point, at(g, 80, 0.8).point],
    ];
    let mut compared = 0;
    for (mode, profiles) in [
        ("bike", &["safer", "direct", "explore", "scofflaw"][..]),
        ("walk", &["chill", "direct", "explore"][..]),
    ] {
        for profile in profiles {
            let settings = if mode == "bike" { json!({"cargo": true}) } else { json!({"stepFree": true}) };
            let hills = if mode == "bike" { 0.2 } else { 0.45 };
            for (preferences, modifiers) in [(json!({}), json!({})), (json!({"hills": hills}), settings)] {
                for points in &trips {
                    let body: RouteBody =
                        street::read(json!({"mode": mode, "profile": profile, "preferences": preferences, "modifiers": modifiers, "waypoints": points}))
                            .unwrap();
                    let (a, b) = (with.route(&body).unwrap(), without.route(&body).unwrap());
                    for field in ["geometry", "distance", "duration", "ascent"] {
                        assert_eq!(a[field], b[field], "{mode} {profile} {modifiers}: {field}");
                    }
                    compared += 1;
                }
            }
        }
    }
    assert_eq!(compared, 7 * 2 * trips.len());
    // Internal health says which estimate each map uses, model by model;
    // public health doesn't.
    let said = health(&with, Some("internal")).await["maps"][0]["estimate"].clone();
    let said: Vec<&str> = said.as_str().unwrap().split(", ").collect();
    assert_eq!(
        said,
        [
            "calm hierarchy own",
            "direct hierarchy own",
            "wander hierarchy own",
            "alleycat straight line",
            "walk-direct hierarchy own",
            "walk-chill straight line",
            "walk-explore straight line"
        ]
    );
    assert_eq!(
        health(&without, Some("internal")).await["maps"][0]["estimate"],
        json!(
            "calm straight line, direct straight line, wander straight line, alleycat straight line, walk-direct straight line, walk-chill straight line, walk-explore straight line"
        )
    );
    let public = health(&with, None).await;
    assert!(public["maps"][0].get("estimate").is_none(), "{public}");
    // A pool without any profile is no hierarchy.
    let empty = write_pool(g, &dir.join("empty"), &[]);
    assert!(empty.profiles.is_empty());
    assert!(Map::new(g).with_hierarchy(Some(empty)).hierarchy().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_map_with_its_hierarchy_and_no_landmarks_serves_every_model() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-no-alt-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct"]);
    assert!(!dir.join("town.byway.alt").exists());
    let app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_keys(vec!["internal".into()]));
    let (a, b) = (at(g, 3, 0.4), at(g, 200, 0.6));
    for (mode, profile) in [
        ("bike", "safer"),
        ("bike", "direct"),
        ("bike", "explore"),
        ("bike", "scofflaw"),
        ("walk", "direct"),
        ("walk", "chill"),
        ("walk", "explore"),
    ] {
        for (endpoint, fields) in [
            ("route", json!({"waypoints": [a.point, b.point]})),
            ("matrix", json!({"from": a.point, "to": [b.point]})),
            ("detours", json!({"from": a.point, "to": b.point, "stops": [b.point]})),
            ("isochrone", json!({"from": a.point, "bands": [60.0]})),
            ("sketch", json!({"line": [a.point, b.point]})),
            ("loop", json!({"from": a.point, "distance": 2000.0, "seed": 1})),
            ("annotate", json!({"line": [a.point, b.point]})),
        ] {
            if profile == "scofflaw" && ["loop", "sketch"].contains(&endpoint) {
                continue;
            }
            let mut body = fields;
            body["mode"] = json!(mode);
            body["profile"] = json!(profile);
            let req = Request::post(format!("/v1/{endpoint}"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer internal")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = router(app.clone()).oneshot(req).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{mode} {profile} {endpoint}: {}", String::from_utf8_lossy(&bytes));
        }
    }
    for (mode, profile, preferences, said) in [
        ("bike", "safer", json!({}), "own"),
        ("bike", "scofflaw", json!({}), "none"),
        ("bike", "explore", json!({"parks": 1.5}), "shared"),
        ("walk", "chill", json!({}), "none"),
        ("walk", "explore", json!({}), "none"),
        ("bike", "blank", json!({}), "none"),
        ("walk", "blank", json!({}), "shared"),
    ] {
        for endpoint in ["route", "detours", "matrix", "loop", "sketch"] {
            if profile == "scofflaw" && ["loop", "sketch"].contains(&endpoint) {
                continue;
            }
            let mut body = match endpoint {
                "route" => json!({"waypoints": [a.point, b.point]}),
                "detours" => json!({"from": a.point, "to": b.point, "stops": [b.point]}),
                "matrix" => json!({"from": a.point, "to": [b.point]}),
                "loop" => json!({"from": a.point, "distance": 2000.0, "seed": 1}),
                _ => json!({"line": [a.point, b.point]}),
            };
            body["mode"] = json!(mode);
            body["profile"] = json!(profile);
            if preferences != json!({}) {
                body["preferences"] = preferences.clone();
            }
            let req = Request::post(format!("/v1/{endpoint}"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer internal")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = router(app.clone()).oneshot(req).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{mode} {profile} {endpoint}: {}", String::from_utf8_lossy(&bytes));
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(answer["profile"]["estimate"], json!(said), "{mode} {profile} {endpoint}: {answer}");
        }
    }
    let h = health(&app, Some("internal")).await;
    let said = h["maps"][0]["estimate"].as_str().unwrap().to_string();
    assert!(!said.contains("tiles") && !said.contains("landmarks"), "{said}");
    assert!(said.contains("alleycat straight line") && said.contains("walk-explore straight line"), "{said}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A drive's leg over 100 km in a straight line: searched where the map's
/// hierarchy carries the car's weights; refused before snapping, 400 `too_far`,
/// without a hierarchy or where its pool has no car.
#[test]
fn a_long_drive_answers_where_the_hierarchy_serves_the_car() {
    let nodes: Vec<[i32; 2]> = (0..=200).map(|k| [k * 90_000, 0]).collect();
    let mut n = Network::new(&nodes);
    for k in 0..200 {
        n.edge(k, k + 1);
    }
    let mut g = n.build();
    g.car_ways = vec![
        sidewinder_core::car::CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        };
        g.ways.len()
    ]
    .leak();
    let g: &'static Graph = Box::leak(Box::new(g));
    let dir = std::env::temp_dir().join(format!("sidewinder-server-car-cap-{}", std::process::id()));
    let (start, near, far) = (at(g, 0, 0.0).point, at(g, 90, 0.0).point, at(g, 199, 1.0).point);
    assert!(graph::haversine(start, near) < sidewinder_core::car::LEG_MAX_M);
    assert!(graph::haversine(start, far) > 1.9 * sidewinder_core::car::LEG_MAX_M);
    let drive = |points: &[[f64; 2]]| -> RouteBody { street::read(json!({"mode": "car", "waypoints": points})).unwrap() };
    let car = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.join("car"), &["car"]))));
    let bike = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.join("bike"), &["direct"]))));
    let bare = App::of(Map::new(g));
    for points in [vec![start, far], vec![near, start, far]] {
        let answer = car.route(&drive(&points)).unwrap();
        assert!(answer["distance"].as_f64().unwrap() > 190_000.0, "{answer}");
        for profile in ["no-highways", "fewer-turns"] {
            let body: RouteBody = street::read(json!({"mode": "car", "profile": profile, "waypoints": points})).unwrap();
            assert!(car.route(&body).is_ok(), "{profile}");
        }
        for app in [&bike, &bare] {
            let e = app.route(&drive(&points)).unwrap_err();
            assert_eq!((e.status, e.code, e.message.as_str()), (400, "too_far", sidewinder_core::car::TOO_FAR));
        }
    }
    let short = car.route(&drive(&[start, near])).unwrap();
    for app in [&bike, &bare] {
        let other = app.route(&drive(&[start, near])).unwrap();
        for field in ["geometry", "distance", "duration", "steps"] {
            assert_eq!(short[field], other[field], "{field}");
        }
    }
    let e = car.route(&drive(&[start, [50.0, 50.0]])).unwrap_err();
    assert_eq!((e.status, e.code), (400, "too_far"));
    std::fs::remove_dir_all(dir).unwrap();
}
