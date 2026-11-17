//! Socket-free HTTP proof that original points survive every walking entry.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::{graph::Graph, kinds};
use sidewinder_server::{App, router};
use std::sync::Arc;
use tower::ServiceExt;
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

fn road(crossing: bool) -> &'static Graph {
    let points: Vec<_> = (0..221).map(|x| [x * 1000, 500000]).collect();
    let mut n = support::Network::new(&points);
    for i in 0..220 {
        let e = n.edge(i, i + 1);
        e.way.level = kinds::BUSY;
        e.way.road_class = kinds::RoadClass::Secondary as u8;
    }
    if crossing {
        n.flags[105] = kinds::N_CROSSING;
    }
    Box::leak(Box::new(n.build()))
}
async fn call(app: Arc<App>, endpoint: &str, mut body: Value) -> (u16, Value) {
    body["mode"] = json!("walk");
    body["sides"] = json!(true);
    let req = Request::post(format!("/v1/{endpoint}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(app).oneshot(req).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
#[tokio::test]
async fn opposite_side_requires_a_mapped_crossing_through_api_and_trees() {
    let a = [0.010025, 0.0501];
    let b = [0.010075, 0.0501];
    let opposite = [0.010075, 0.0499];
    for crossing in [false, true] {
        let app = Arc::new(App::new(road(crossing)));
        let (status, route) = call(app.clone(), "route", json!({"waypoints":[a, opposite]})).await;
        assert_eq!(status, if crossing { 200 } else { 422 }, "{route}");
        if !crossing {
            assert_eq!(route["code"], "no_route");
        }
        if crossing {
            assert!(route["distance"].as_f64().unwrap() > 90.0);
        }
        let (_, multi) = call(app.clone(), "route", json!({"waypoints":[a, b, opposite]})).await;
        assert_eq!(multi.get("code").is_none(), crossing);
        let (status, reach) = call(app.clone(), "matrix", json!({"from":a,"to":[b,opposite],"maxDuration":3600})).await;
        assert_eq!(status, 200);
        assert!(!reach["results"][0].is_null());
        assert_eq!(!reach["results"][1].is_null(), crossing, "{reach}");
        let (status, detours) = call(app.clone(), "detours", json!({"from":a,"to":b,"stops":[opposite],"maxExtraDuration":1800})).await;
        assert_eq!(status, 200);
        assert_eq!(!detours["stops"][0].is_null(), crossing, "{detours}");
        if !crossing {
            let (status, sketch) = call(app.clone(), "sketch", json!({"line":[a,opposite]})).await;
            assert_eq!(status, 422, "{sketch}");
        }
        // The 2 m tolerance deliberately allows either side.
        let (status, _) = call(app, "route", json!({"waypoints":[a,[0.010075,0.05001]]})).await;
        assert_eq!(status, 200);
    }
}

async fn post(app: Arc<App>, body: Value) -> (u16, Value) {
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(app).oneshot(req).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn walks_are_sided_by_default_and_false_opts_out() {
    // No mapped crossing: only an unsided walk may reach the opposite side.
    let app = Arc::new(App::new(road(false)));
    let (a, opposite) = ([0.010025, 0.0501], [0.010075, 0.0499]);
    let walk = |sides: Option<bool>| {
        let mut body = json!({"waypoints":[a, opposite], "mode":"walk"});
        if let Some(s) = sides {
            body["sides"] = json!(s);
        }
        body
    };
    assert_eq!(post(app.clone(), walk(None)).await.0, 422, "a walk without the field is sided");
    assert_eq!(post(app.clone(), walk(Some(true))).await.0, 422);
    assert_eq!(post(app.clone(), walk(Some(false))).await.0, 200, "false opts out");
    let ride = |sides: bool| json!({"waypoints":[a, opposite], "mode":"bike", "sides": sides});
    assert_eq!(post(app.clone(), ride(false)).await.0, 200, "false is harmless on a bike");
    assert_eq!(post(app, ride(true)).await.0, 400, "sides is a walking setting");
}
