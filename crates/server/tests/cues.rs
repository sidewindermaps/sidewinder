//! Cues on turn steps (#41; docs/API.md, "Cues") on the Tower Grove fixture
//! (tests/fixtures/tower-grove.osm.pbf, OpenStreetMap data, ODbL): a
//! request without `cues` answers as before, an ordinal is said only where
//! the rules allow, and a landmark comes from the places source, one read a
//! route, or not at all without one.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::geo::haversine;
use sidewinder_core::graph::Graph;
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::{App, router};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

/// Trips across the fixture's streets and the park.
const TRIPS: [([f64; 2], [f64; 2]); 5] = [
    ([-90.2432, 38.6036], [-90.2600, 38.6080]),
    ([-90.2540, 38.6075], [-90.2460, 38.6075]),
    ([-90.2590, 38.6020], [-90.2440, 38.6090]),
    ([-90.2450, 38.6020], [-90.2580, 38.6100]),
    ([-90.2610, 38.6050], [-90.2430, 38.6060]),
];
const PROFILES: [(&str, &str); 6] = [
    ("bike", "safer"),
    ("bike", "direct"),
    ("bike", "explore"),
    ("bike", "scofflaw"),
    ("walk", "chill"),
    ("walk", "direct"),
];

fn ask(app: &App, body: Value) -> Result<Value, sidewinder_server::Problem> {
    let body = sidewinder_server::street::read(body).expect("a request");
    app.route(&body)
}

/// Every trip in every profile, with `extra` in the request.
fn answers(app: &App, extra: Value) -> Vec<Value> {
    let mut out = Vec::new();
    for (a, b) in TRIPS {
        for (mode, profile) in PROFILES {
            let mut body = json!({"waypoints": [a, b], "mode": mode, "profile": profile});
            for (k, v) in extra.as_object().unwrap() {
                body[k] = v.clone();
            }
            if let Ok(mut v) = ask(app, body) {
                v["meta"]["ms"] = json!(0);
                out.push(v);
            }
        }
    }
    out
}

#[test]
fn a_request_without_cues_answers_as_before() {
    let app = App::new(graph());
    let plain = answers(&app, json!({}));
    assert!(plain.len() >= 25, "{} answers", plain.len());
    assert_eq!(plain, answers(&app, json!({"cues": []})), "an empty list is no cues");
    // An ordinal changes only the steps' `ordinal` and `text`.
    let cued = answers(&app, json!({"cues": ["ordinal"]}));
    assert_eq!(plain.len(), cued.len());
    for (a, b) in plain.iter().zip(&cued) {
        let strip = |v: &Value| {
            let mut v = v.clone();
            for s in v["steps"].as_array_mut().unwrap() {
                let s = s.as_object_mut().unwrap();
                s.remove("ordinal");
                s.remove("text");
            }
            v
        };
        assert_eq!(strip(a), strip(b));
        assert!(a["steps"].as_array().unwrap().iter().all(|s| s.get("ordinal").is_none()));
    }
}

#[test]
fn ordinals_where_the_rules_allow() {
    let app = App::new(graph());
    let (mut said, mut turns) = (0, 0);
    for v in answers(&app, json!({"cues": ["ordinal"]})) {
        for s in v["steps"].as_array().unwrap() {
            let maneuver = s["maneuver"].as_str().unwrap();
            let turn = ["slightLeft", "left", "sharpLeft", "slightRight", "right", "sharpRight"].contains(&maneuver);
            turns += usize::from(turn);
            let Some(o) = s.get("ordinal") else { continue };
            assert!(turn, "an ordinal on a {maneuver}");
            said += 1;
            let n = o["n"].as_u64().unwrap();
            let after = o.get("after").and_then(Value::as_str);
            assert!((1..=if after.is_some() { 2 } else { 3 }).contains(&n), "{o}");
            assert!(o["counts"] == "streets" || (o["counts"] == "paths" && after.is_none()), "{o}");
            let unnamed = s["street"] == "" && s.get("crosses").is_none();
            let text = s["text"].as_str().unwrap();
            // Only a turn onto a way without a name changes its words.
            assert_eq!(text.starts_with("Take the "), unnamed, "{s}");
            if unnamed {
                let side = if maneuver.contains("Left") || maneuver == "left" { "left" } else { "right" };
                assert!(text.contains(side), "{text}");
                if let Some(after) = after {
                    assert!(text.ends_with(&format!("after {after}")), "{text}");
                }
            }
        }
    }
    assert!(said > 0 && said < turns, "{said} ordinals on {turns} turns");
}

#[tokio::test]
async fn cues_are_read_strictly_and_not_for_drives() {
    let app = Arc::new(App::new(graph()));
    let (a, b) = TRIPS[0];
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(json!({"waypoints": [a, b], "mode": "bike", "cues": ["junction"]}).to_string()))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(v["code"], "bad_request");
    let e = ask(&app, json!({"waypoints": [a, b], "mode": "car", "cues": ["ordinal"]})).unwrap_err();
    assert_eq!((e.status, e.message.as_str()), (400, "Cues are for trips by bike and on foot."));
    // A loop and a sketch take them too.
    let body: sidewinder_server::LoopBody =
        sidewinder_server::street::read(json!({"from": a, "distance": 3000, "mode": "bike", "cues": ["ordinal", "landmark"]})).unwrap();
    let l = app.loop_route(&body).unwrap();
    assert_eq!(l["meta"]["places"], json!([]), "no places source: none read");
    let body: sidewinder_server::SketchBody = sidewinder_server::street::read(json!({"line": [a, b], "mode": "walk", "cues": ["ordinal"]})).unwrap();
    assert!(app.sketch(&body).is_ok());
}

/// A shop 9 m from the junction of each turn step of `answer`, diagonally
/// before it on the turn's side, each its own chain.
fn shops(answer: &Value) -> Vec<(String, [f64; 2])> {
    let line: Vec<[f64; 2]> = answer["geometry"]["coordinates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| [c[0].as_f64().unwrap(), c[1].as_f64().unwrap()])
        .collect();
    let names = [
        "Alder", "Birch", "Cedar", "Damson", "Elder", "Fir", "Ginkgo", "Hazel", "Iroko", "Juniper", "Kapok", "Larch",
    ];
    let mut out = Vec::new();
    for s in answer["steps"].as_array().unwrap() {
        let m = s["maneuver"].as_str().unwrap();
        let left = matches!(m, "slightLeft" | "left" | "sharpLeft");
        if !left && !matches!(m, "slightRight" | "right" | "sharpRight") || out.len() == names.len() {
            continue;
        }
        let i = s["from"].as_u64().unwrap() as usize;
        let (at, before) = (line[i], line[i.saturating_sub(1)]);
        let k = at[1].to_radians().cos();
        let (dx, dy) = ((at[0] - before[0]) * k, at[1] - before[1]);
        let len = dx.hypot(dy).max(1e-12);
        let (ux, uy) = (dx / len, dy / len);
        // 6 m back along the way in, 6 m to the turn's side.
        let side = if left { 1.0 } else { -1.0 };
        let m_deg = 1.0 / 111_320.0;
        let (ox, oy) = ((-6.0 * ux - side * 6.0 * uy) * m_deg, (-6.0 * uy + side * 6.0 * ux) * m_deg);
        out.push((format!("{} Mart", names[out.len()]), [at[0] + ox / k, at[1] + oy]));
    }
    out
}

#[tokio::test]
async fn landmarks_from_a_places_file() {
    let (a, b) = TRIPS[0];
    let body = json!({"waypoints": [a, b], "mode": "bike", "profile": "safer", "cues": ["ordinal", "landmark"]});
    // Without a places source: no landmark, and no places read.
    let bare = ask(&App::new(graph()), body.clone()).unwrap();
    assert_eq!(bare["meta"]["places"], json!([]));
    assert!(bare["steps"].as_array().unwrap().iter().all(|s| s.get("landmark").is_none()));
    let placed = shops(&bare);
    assert!(placed.len() >= 3, "{} turns", placed.len());
    let features: Vec<Value> = placed
        .iter()
        .enumerate()
        .map(|(i, (name, at))| {
            json!({"type": "Feature", "geometry": {"type": "Point", "coordinates": at},
                   "properties": {"id": format!("shop-{i}"), "name": name, "category": "convenience", "tags": ["chain"], "quality": 2}})
        })
        .collect();
    let dir = std::env::temp_dir().join(format!("sidewinder-cues-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shops.geojson");
    let file = json!({"type": "FeatureCollection", "region": "fixture", "builtAt": "2026-11-19T00:00:00Z",
                      "attribution": [{"source": "shops", "credit": "Shops of the fixture", "licence": "CC0-1.0"}],
                      "features": features});
    std::fs::write(&path, file.to_string()).unwrap();
    let app = App::new(graph()).with_place_source(Arc::new(PlaceList::load(&path).unwrap()));
    let v = ask(&app, body).unwrap();
    assert_eq!(v["meta"]["places"], json!([{"region": "fixture", "builtAt": "2026-11-19T00:00:00Z"}]));
    let line = v["geometry"]["coordinates"].as_array().unwrap();
    let mut named = 0;
    for s in v["steps"].as_array().unwrap() {
        let Some(l) = s.get("landmark") else { continue };
        named += 1;
        let at = &line[s["from"].as_u64().unwrap() as usize];
        let junction = [at[0].as_f64().unwrap(), at[1].as_f64().unwrap()];
        let point = [l["point"][0].as_f64().unwrap(), l["point"][1].as_f64().unwrap()];
        // Its own corner's shop, before the junction on the turn's side.
        assert!(haversine(junction, point) <= 25.0, "{l}");
        assert!(l["distance"].as_i64().unwrap() <= 25, "{l}");
        let left = s["maneuver"].as_str().unwrap().to_lowercase().contains("left");
        assert_eq!(l["side"], if left { "left" } else { "right" }, "{l}");
        assert_eq!(
            (l["corner"].as_str(), l["chain"].as_bool(), l["category"].as_str()),
            (Some("before"), Some(true), Some("convenience"))
        );
        if s["street"] == "" && s.get("crosses").is_none() {
            assert!(s["text"].as_str().unwrap().ends_with(&format!("at {}", l["name"].as_str().unwrap())), "{s}");
        } else {
            assert!(!s["text"].as_str().unwrap().contains(" at "), "a named street's words don't change: {s}");
        }
    }
    assert!(named > 0, "no landmark at {} corners", placed.len());
    let credits = v["attribution"].as_array().unwrap();
    assert!(credits.iter().any(|c| c["source"] == "shops"), "{credits:?}");

    // Landmarks work identically when geometry is an encoded polyline (over HTTP too),
    // and also when crossings, classes, and infra are omitted.
    let app = Arc::new(app);
    for fmt in ["polyline", "polyline6"] {
        let mut body = json!({"waypoints": [a, b], "mode": "bike", "profile": "safer", "cues": ["ordinal", "landmark"]});
        body["geometry"] = json!(fmt);
        let req = Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = router(app.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{fmt}");
        let p: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert!(p["geometry"].is_string(), "{fmt}");
        assert_eq!(p["steps"], v["steps"], "{fmt}: landmarks and step text must match GeoJSON");
        assert_eq!(p["meta"]["places"], v["meta"]["places"], "{fmt}");
        assert_eq!(p["attribution"], v["attribution"], "{fmt}");
    }
    let slim_landmark = json!({
        "waypoints": [a, b],
        "mode": "bike",
        "profile": "safer",
        "geometry": "polyline",
        "cues": ["landmark"],
        "crossings": false,
        "classes": false,
        "infra": false
    });
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(slim_landmark.to_string()))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let slim: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert!(slim["geometry"].is_string());
    for omitted in ["crossings", "classes", "infra"] {
        assert!(slim.get(omitted).is_none(), "expected {omitted} to be omitted");
    }
    let slim_landmarks: Vec<_> = slim["steps"].as_array().unwrap().iter().filter_map(|s| s.get("landmark")).collect();
    let full_landmarks: Vec<_> = v["steps"].as_array().unwrap().iter().filter_map(|s| s.get("landmark")).collect();
    assert!(!slim_landmarks.is_empty());
    assert_eq!(slim_landmarks, full_landmarks);
    assert_eq!(slim["meta"]["places"], v["meta"]["places"]);
    assert_eq!(slim["attribution"], v["attribution"]);
}
