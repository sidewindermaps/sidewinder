//! Contract checks keeping `docs/openapi.yaml` aligned with the live router's
//! request validation and response serialization.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::{App, router};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const A: [f64; 2] = [-90.2595, 38.6076];
const B: [f64; 2] = [-90.2470, 38.6052];

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

fn openapi() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.yaml");
    std::fs::read_to_string(&path).expect("read docs/openapi.yaml")
}

/// Extracts the YAML block for `components.schemas.<name>` (4-space indented).
fn schema_block(yaml: &str, name: &str) -> String {
    let mut in_schemas = false;
    let mut collecting = false;
    let target = format!("    {name}:");
    let mut lines = Vec::new();
    for line in yaml.lines() {
        if line == "  schemas:" {
            in_schemas = true;
            continue;
        }
        if !in_schemas {
            continue;
        }
        if !line.is_empty() && !line.starts_with("    ") && !line.starts_with('#') {
            break;
        }
        if line == target {
            collecting = true;
            lines.push(line);
            continue;
        }
        if collecting {
            if line.starts_with("    ") && !line.starts_with("     ") && !line.trim_start().starts_with('#') {
                break;
            }
            lines.push(line);
        }
    }
    assert!(!lines.is_empty(), "schema `{name}` not found in docs/openapi.yaml");
    lines.join("\n")
}

/// Extracts the YAML block for `paths.<path>` (2-space indented).
fn path_block(yaml: &str, path: &str) -> String {
    let mut in_paths = false;
    let mut collecting = false;
    let target = format!("  {path}:");
    let mut lines = Vec::new();
    for line in yaml.lines() {
        if line == "paths:" {
            in_paths = true;
            continue;
        }
        if !in_paths {
            continue;
        }
        if !line.is_empty() && !line.starts_with("  ") && !line.starts_with('#') {
            break;
        }
        if line == target {
            collecting = true;
            lines.push(line);
            continue;
        }
        if collecting {
            if line.starts_with("  ") && !line.starts_with("   ") && !line.trim_start().starts_with('#') {
                break;
            }
            lines.push(line);
        }
    }
    assert!(!lines.is_empty(), "path `{path}` not found in docs/openapi.yaml");
    lines.join("\n")
}

async fn post_json(app: &Arc<App>, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn openapi_matches_live_route_step_crossing_and_avoid_contracts() {
    let yaml = openapi();
    let app = Arc::new(App::new(graph()));

    // Live `/v1/route` response with `avoid`.
    let (status, route) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "avoid": [{"id": "h1", "point": [-90.253, 38.606]}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{route}");
    let steps = route["steps"].as_array().expect("route steps");
    assert!(!steps.is_empty());
    for step in steps {
        assert!(step["from"].is_u64(), "step.from: {step}");
        assert!(step["to"].is_u64(), "step.to: {step}");
        assert!(step["traffic"].is_string(), "step.traffic: {step}");
        assert!(step["distance"].is_number(), "step.distance: {step}");
        assert!(step["duration"].is_i64(), "step.duration: {step}");
        assert!(step["street"].is_string(), "step.street: {step}");
        assert!(step["roadClass"].is_string(), "step.roadClass: {step}");
        assert!(step["maneuver"].is_string(), "step.maneuver: {step}");
        assert!(step["text"].is_string(), "step.text: {step}");
        assert!(step.get("interval").is_none(), "step must not emit interval: {step}");
        if let Some(exit) = step.get("exit") {
            assert!(exit.is_string(), "step.exit must be string: {step}");
        }
    }
    if let Some(crossings) = route["crossings"].as_array() {
        for c in crossings {
            if let Some(ms) = c.get("maxspeed") {
                assert!(ms.is_null() || ms.is_number(), "crossing.maxspeed: {c}");
            }
        }
    }

    // `Step` schema invariants.
    let step_schema = schema_block(&yaml, "Step");
    assert!(step_schema.contains("from:"), "{step_schema}");
    assert!(step_schema.contains("to:"), "{step_schema}");
    assert!(step_schema.contains("traffic:"), "{step_schema}");
    assert!(step_schema.contains("crosses:"), "{step_schema}");
    assert!(!step_schema.contains("interval"), "Step must not list interval:\n{step_schema}");
    assert!(step_schema.contains("exit: { type: string }"), "{step_schema}");
    assert!(!step_schema.contains("[integer, string]"), "{step_schema}");

    // `Crossing` schema invariants.
    let crossing_schema = schema_block(&yaml, "Crossing");
    assert!(crossing_schema.contains(r#"maxspeed: { type: ["number", "null"] }"#), "{crossing_schema}");
    assert!(!crossing_schema.contains(r#"maxspeed: { type: ["integer", "null"] }"#), "{crossing_schema}");
    for field in ["road:", "ref:", "ramp:"] {
        assert!(crossing_schema.contains(field), "Crossing missing `{field}`:\n{crossing_schema}");
    }

    // `AvoidEntry.point` requires 2-element `[lng, lat]` (rejects 3-element coords at runtime).
    let (status, bad_avoid) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "avoid": [{"id": "h1", "point": [-90.253, 38.606, 100.0]}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_avoid}");
    assert_eq!(bad_avoid["code"], "bad_request");
    let avoid_schema = schema_block(&yaml, "AvoidEntry");
    assert!(avoid_schema.contains(r##"point: { $ref: "#/components/schemas/LngLat2" }"##), "{avoid_schema}");
}

#[tokio::test]
async fn openapi_matches_live_snap_matrix_isochrone_and_health_contracts() {
    let yaml = openapi();
    let app = Arc::new(App::new(graph()));

    // `/v1/snap`: `"street"` and `"path"` are valid `SnapKind` values; `"any"` is rejected.
    let (status, ok_street) = post_json(&app, "/v1/snap", json!({"point": A, "maxDistance": 50, "kind": "street"})).await;
    assert_eq!(status, StatusCode::OK, "{ok_street}");
    let (status, ok_path) = post_json(&app, "/v1/snap", json!({"point": A, "maxDistance": 50, "kind": "path"})).await;
    assert!(
        matches!(status, StatusCode::OK | StatusCode::UNPROCESSABLE_ENTITY),
        "kind=path should be accepted by schema (got {status}): {ok_path}"
    );
    let (status, bad_any) = post_json(&app, "/v1/snap", json!({"point": A, "maxDistance": 50, "kind": "any"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_any}");
    assert_eq!(bad_any["code"], "bad_request");

    let snap_schema = schema_block(&yaml, "SnapRequest");
    assert!(snap_schema.contains("kind: { type: string, enum: [street, path] }"), "{snap_schema}");
    assert!(!snap_schema.contains("any"), "SnapRequest must not list `any`:\n{snap_schema}");

    // `/v1/matrix` and `/v1/isochrone` emit `avoid` when requested and declare it in OpenAPI.
    let (status, matrix) = post_json(
        &app,
        "/v1/matrix",
        json!({"from": A, "to": [B], "avoid": [{"id": "h1", "point": [-90.253, 38.606]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{matrix}");
    assert!(matrix["avoid"]["matched"].is_array(), "{matrix}");
    let matrix_path = path_block(&yaml, "/v1/matrix");
    assert!(
        matrix_path.contains(r##"avoid: { $ref: "#/components/schemas/AvoidResponse" }"##),
        "{matrix_path}"
    );

    let (status, iso) = post_json(
        &app,
        "/v1/isochrone",
        json!({"from": A, "bands": [300], "avoid": [{"id": "h1", "point": [-90.253, 38.606]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{iso}");
    assert!(iso["avoid"]["matched"].is_array(), "{iso}");
    let iso_path = path_block(&yaml, "/v1/isochrone");
    assert!(iso_path.contains(r##"avoid: { $ref: "#/components/schemas/AvoidResponse" }"##), "{iso_path}");

    // `/v1/health` emits `Cache-Control: private, no-cache` and `Vary: Authorization`.
    let res = router(app).oneshot(Request::get("/v1/health").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(res.headers()[header::VARY], "Authorization");
    let health_path = path_block(&yaml, "/v1/health");
    assert!(health_path.contains("Cache-Control:"), "{health_path}");
    assert!(health_path.contains("Vary:"), "{health_path}");
}
