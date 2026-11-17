//! Map taps are bounded graph projections, then ordinary route endpoints.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::{graph, kinds::RoadClass};
use sidewinder_server::{App, SnapBody, router};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

fn graph() -> &'static graph::Graph {
    static GRAPH: OnceLock<&'static graph::Graph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        let mut points: Vec<_> = (0..221).map(|x| [x * 1000, 0]).collect();
        points.extend((0..221).map(|x| [x * 1000, 800]));
        let mut network = support::Network::new(&points);
        for i in 0..220 {
            network.edge(i, i + 1);
            network.edge(221 + i, 222 + i).way.road_class = RoadClass::Footway as u8;
        }
        network.edge(0, 221);
        Box::leak(Box::new(network.build()))
    })
}

async fn call(app: Arc<App>, endpoint: &str, body: Value, key: Option<&str>) -> (u16, Value) {
    let mut request = Request::post(format!("/v1/{endpoint}")).header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app).oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn request() -> Value {
    json!({"point":[0.00505,0.0001],"maxDistance":15})
}

#[tokio::test]
async fn visible_kind_overrides_nearest_and_route_keeps_the_accepted_point() {
    let app = Arc::new(App::new(graph()));
    for (mode, profiles) in [
        ("bike", &["safer", "direct", "explore", "scofflaw"][..]),
        ("walk", &["chill", "direct", "explore"][..]),
    ] {
        for profile in profiles {
            for (kind, latitude) in [(Some("street"), 0.0), (Some("path"), 0.00008), (None, 0.00008)] {
                let mut body = request();
                body["mode"] = json!(mode);
                body["profile"] = json!(profile);
                if mode == "bike" {
                    body["modifiers"] = json!({"cargo": true});
                    body["preferences"] = if *profile == "direct" {
                        json!({"hills": 0.2})
                    } else {
                        json!({"hills": 0.2, "alleys": 3.3})
                    };
                } else {
                    body["modifiers"] = json!({"stepFree": true});
                    body["preferences"] = json!({"hills": 0.45});
                }
                if let Some(kind) = kind {
                    body["kind"] = json!(kind);
                }
                let (status, snapped) = call(app.clone(), "snap", body.clone(), None).await;
                assert_eq!(status, 200, "{mode}/{profile}/{kind:?}: {snapped}");
                let point: [f64; 2] = serde_json::from_value(snapped["point"].clone()).unwrap();
                assert!((point[0] - 0.00505).abs() < 1e-10 && (point[1] - latitude).abs() < 1e-10, "{snapped}");
                let distance = graph::haversine([0.00505, 0.0001], point);
                assert!((snapped["distance"].as_f64().unwrap() - distance).abs() < 1e-8);
                assert_eq!(snapped.as_object().unwrap().len(), 5, "point, distance, attribution, meta, profile");
                let mut route_body = json!({"waypoints": [point, [0.00805, latitude]]});
                for key in ["mode", "profile", "preferences", "modifiers"] {
                    route_body[key] = body[key].clone();
                }
                let (status, route) = call(app.clone(), "route", route_body, None).await;
                assert_eq!(status, 200, "{route}");
                let start = &route["geometry"]["coordinates"][0];
                assert!(
                    graph::haversine(point, [start[0].as_f64().unwrap(), start[1].as_f64().unwrap()]) < 0.01,
                    "{route}"
                );
            }
        }
    }
}

#[tokio::test]
async fn too_far_from_the_selected_kind_is_refused_without_a_wider_snap() {
    let app = Arc::new(App::new(graph()));
    let mut body = request();
    body["kind"] = json!("street");
    body["maxDistance"] = json!(5);
    let (status, error) = call(app.clone(), "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("not_near")));
    let mut body = request();
    body["point"] = json!([0.00505, 0.0003]);
    let (status, error) = call(app.clone(), "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("not_near")));
    let mut body = request();
    body["point"] = json!([10, 10]);
    let (status, error) = call(app, "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("off_map")));
}

#[tokio::test]
async fn validates_coordinates_radius_kind_and_existing_profile_settings() {
    let app = Arc::new(App::new(graph()));
    for (field, values) in [
        (
            "point",
            vec![json!([]), json!([0]), json!([0, 0, 0]), json!([181, 0]), json!([0, 91]), json!([null, 0])],
        ),
        ("maxDistance", vec![json!(0), json!(-1), json!(50.1), json!(null), json!("15")]),
        ("kind", vec![json!("sidewalk"), json!(1)]),
        ("profile", vec![json!("car"), json!("")]),
        ("vibe", vec![json!("unknown")]),
        ("rider", vec![json!({"hills":"flat"})]),
    ] {
        for value in values {
            let mut body = request();
            body[field] = value;
            let (status, error) = call(app.clone(), "snap", body.clone(), None).await;
            assert_eq!((status, error["code"].as_str()), (400, Some("bad_request")), "{body}: {error}");
        }
    }
    let mut body = request();
    body["profile"] = json!("foot");
    body["vibe"] = json!("alleycat");
    assert_eq!(call(app.clone(), "snap", body, None).await.0, 400);
    let mut body = request();
    body.as_object_mut().unwrap().remove("maxDistance");
    assert_eq!(call(app.clone(), "snap", body, None).await.0, 400);
    // JSON cannot encode these, but direct callers must not bypass validation.
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut body: SnapBody = sidewinder_server::street::read(request()).unwrap();
        body.max_distance = value;
        assert_eq!(app.snap(&body).unwrap_err().status, 400);
        body.max_distance = 15.0;
        body.point[0] = value;
        assert_eq!(app.snap(&body).unwrap_err().status, 400);
    }
    let mut body = request();
    body["maxDistance"] = json!(50);
    assert_eq!(call(app, "snap", body, None).await.0, 200);
}

#[tokio::test]
async fn snap_uses_the_existing_bearer_key_middleware() {
    let app = Arc::new(App::new(graph()).with_keys(vec!["test-key".into()]));
    for key in [None, Some("wrong-key")] {
        let (status, error) = call(app.clone(), "snap", request(), key).await;
        assert_eq!((status, error["code"].as_str()), (401, Some("unauthorized")));
    }
    assert_eq!(call(app, "snap", request(), Some("test-key")).await.0, 200);
}
