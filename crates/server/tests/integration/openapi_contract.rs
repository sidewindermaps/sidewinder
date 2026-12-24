//! Contract checks keeping `docs/openapi.yaml` aligned with the live router's
//! request validation and response serialization.

use crate::support::tower_grove as graph;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_server::{App, clients, router};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2595, 38.6076];
const B: [f64; 2] = [-90.2470, 38.6052];

fn openapi() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.yaml");
    std::fs::read_to_string(&path).expect("read docs/openapi.yaml")
}

/// Returns `info.version` from `docs/openapi.yaml`.
fn info_version(yaml: &str) -> Option<String> {
    let mut in_info = false;
    for line in yaml.lines() {
        if line == "info:" {
            in_info = true;
            continue;
        }
        if !in_info {
            continue;
        }
        if !line.is_empty() && !line.starts_with("  ") && !line.starts_with('#') {
            break;
        }
        if let Some(rest) = line.strip_prefix("  version:") {
            let val = rest.split('#').next().unwrap_or(rest).trim().trim_matches(|c| c == '"' || c == '\'');
            return Some(val.to_string());
        }
    }
    None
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
    assert!(matrix_path.contains("durations:"), "{matrix_path}");
    assert!(matrix_path.contains("distances:"), "{matrix_path}");
    let matrix_req = schema_block(&yaml, "MatrixRequest");
    assert!(matrix_req.contains("origins:"), "{matrix_req}");
    assert!(matrix_req.contains("destinations:"), "{matrix_req}");
    assert!(matrix_req.contains("not:"), "MatrixRequest.oneOf must disallow mixing branches:\n{matrix_req}");

    // Live rectangular `/v1/matrix` response matches OpenAPI (`durations`, `distances`, `avoid`).
    let (status, rect_matrix) = post_json(
        &app,
        "/v1/matrix",
        json!({"origins": [A, B], "destinations": [B, A], "avoid": [{"id": "h1", "point": [-90.253, 38.606]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rect_matrix}");
    assert_eq!(rect_matrix["durations"].as_array().unwrap().len(), 2);
    assert_eq!(rect_matrix["distances"].as_array().unwrap().len(), 2);
    assert!(rect_matrix.get("results").is_none(), "{rect_matrix}");
    assert!(rect_matrix["avoid"]["matched"].is_array(), "{rect_matrix}");

    // Explicit `null` for `from`/`to`/`origins`/`destinations` or `direction` is rejected with 400.
    for bad in [
        json!({"from": null, "origins": [A], "destinations": [B]}),
        json!({"from": A, "to": [B], "origins": null}),
    ] {
        let (status, err) = post_json(&app, "/v1/matrix", bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    }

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
    let iso_req = schema_block(&yaml, "IsochroneRequest");
    assert!(iso_req.contains("direction:"), "{iso_req}");
    assert!(iso_req.contains("enum: [from, to]"), "{iso_req}");

    // Live reverse `/v1/isochrone` (`direction: "to"`) matches OpenAPI and rejects invalid directions.
    let (status, rev_iso) = post_json(&app, "/v1/isochrone", json!({"from": A, "direction": "to", "bands": [300]})).await;
    assert_eq!(status, StatusCode::OK, "{rev_iso}");
    assert!(rev_iso["bands"].is_array() && rev_iso["complete"].is_boolean(), "{rev_iso}");
    let (status, bad_dir) = post_json(&app, "/v1/isochrone", json!({"from": A, "direction": "both", "bands": [300]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_dir}");
    assert_eq!(bad_dir["code"], "bad_request");

    // `/v1/health` emits `Cache-Control: private, no-cache` and `Vary: Authorization, Origin`.
    let res = router(app).oneshot(Request::get("/v1/health").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(res.headers()[header::VARY], "Authorization");
    let vary: Vec<String> = res
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    assert!(vary.iter().any(|v| v == "authorization"), "Vary missing Authorization: {vary:?}");
    assert!(vary.iter().any(|v| v == "origin"), "Vary missing Origin: {vary:?}");
    let health_path = path_block(&yaml, "/v1/health");
    assert!(health_path.contains("Cache-Control:"), "{health_path}");
    assert!(health_path.contains("Vary:"), "{health_path}");
}

async fn get_json(app: &Arc<App>, uri: &str, key: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::get(uri);
    if let Some(k) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    let res = router(app.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn openapi_matches_live_car_endpoints_modifiers_preferences_and_coverage_contracts() {
    let yaml = openapi();
    let app = Arc::new(App::new(graph()));
    let version = env!("CARGO_PKG_VERSION");

    // `info.version` in `docs/openapi.yaml` matches the crate version and live `/v1/health`.
    assert!(
        yaml.contains(&format!("  version: {version}\n")),
        "docs/openapi.yaml info.version must match {version}"
    );

    // `StreetChoice` schema declares car endpoints, car preferences, and driving modifiers.
    let street_schema = schema_block(&yaml, "StreetChoice");
    for needle in [
        "/v1/route",
        "/v1/snap",
        "/v1/matrix",
        "/v1/isochrone",
        "/v1/detours",
        "/v1/profiles/prepare",
        "avoidTolls:",
        "avoidFerries:",
        "motorways",
        "tolls",
        "ferries",
    ] {
        assert!(street_schema.contains(needle), "StreetChoice missing `{needle}`:\n{street_schema}");
    }
    assert!(
        !street_schema.contains("only accepted on `/v1/route` and `/v1/snap`"),
        "StreetChoice still restricts car to route and snap:\n{street_schema}"
    );

    // Live car `/v1/route` with `blank`, car preferences, and `avoidTolls` / `avoidFerries`.
    let car_prefs = [
        "motorways",
        "trunks",
        "primary",
        "secondary",
        "tertiary",
        "residential",
        "service",
        "tolls",
        "ferries",
        "turns",
        "detour",
    ];
    let (status, car_route) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "car",
            "profile": "blank",
            "preferences": {"motorways": 0.5, "tolls": 0.5, "ferries": 0.5, "turns": 0.5, "detour": 0.5},
            "modifiers": {"avoidTolls": true, "avoidFerries": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_route}");
    assert_eq!(car_route["profile"]["start"], "blank");
    let echoed = car_route["profile"]["preferences"].as_object().expect("car profile preferences");
    assert_eq!(echoed.len(), car_prefs.len(), "{echoed:?}");
    for pref in car_prefs {
        assert!(echoed.get(pref).and_then(Value::as_f64).is_some(), "missing car pref `{pref}`: {echoed:?}");
    }

    // Live car `/v1/snap`, `/v1/matrix`, `/v1/isochrone`, `/v1/detours`, and `/v1/profiles/prepare`.
    let on_street = json!([car_route["geometry"]["coordinates"][0][0], car_route["geometry"]["coordinates"][0][1]]);
    let (status, car_snap) = post_json(
        &app,
        "/v1/snap",
        json!({"point": on_street, "maxDistance": 50, "mode": "car", "modifiers": {"avoidTolls": true}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_snap}");

    let (status, car_matrix) = post_json(
        &app,
        "/v1/matrix",
        json!({
            "from": A,
            "to": [B],
            "mode": "car",
            "profile": "fewer-turns",
            "preferences": {"turns": 0.5},
            "modifiers": {"avoidTolls": true, "avoidFerries": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_matrix}");
    assert!(car_matrix["results"].is_array(), "{car_matrix}");
    assert_eq!(car_matrix["profile"]["start"], "fewer-turns");

    let (status, car_iso) = post_json(
        &app,
        "/v1/isochrone",
        json!({
            "from": A,
            "bands": [300],
            "mode": "car",
            "profile": "no-highways",
            "modifiers": {"avoidTolls": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_iso}");
    assert!(car_iso["bands"].is_array() && car_iso["complete"].is_boolean(), "{car_iso}");

    let (status, car_detours) = post_json(
        &app,
        "/v1/detours",
        json!({
            "from": A,
            "to": B,
            "stops": [[-90.253, 38.606]],
            "mode": "car",
            "modifiers": {"avoidFerries": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_detours}");
    assert!(car_detours["stops"].is_array(), "{car_detours}");

    let (status, car_prepare) = post_json(
        &app,
        "/v1/profiles/prepare",
        json!({
            "mode": "car",
            "profile": "blank",
            "preferences": {"tolls": 0.5, "turns": 0.5},
            "modifiers": {"avoidTolls": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{car_prepare}");
    assert!(car_prepare["id"].is_string() && car_prepare["estimate"].is_string(), "{car_prepare}");

    // Refused car endpoints and cross-mode modifiers / unpriced car preferences.
    for (path, body) in [
        ("/v1/loop", json!({"from": A, "distance": 5000, "mode": "car"})),
        ("/v1/sketch", json!({"line": [A, B], "mode": "car"})),
        ("/v1/annotate", json!({"line": [A, B], "mode": "car"})),
        ("/v1/route", json!({"waypoints": [A, B], "mode": "bike", "modifiers": {"avoidTolls": true}})),
        ("/v1/route", json!({"waypoints": [A, B], "mode": "walk", "modifiers": {"avoidFerries": true}})),
        ("/v1/route", json!({"waypoints": [A, B], "mode": "car", "modifiers": {"newRider": true}})),
        (
            "/v1/route",
            json!({"waypoints": [A, B], "mode": "car", "profile": "fastest", "preferences": {"turns": 0.5}}),
        ),
    ] {
        let (status, err) = post_json(&app, path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {err}");
        assert_eq!(err["code"], "bad_request", "{path}: {err}");
    }

    // Live `/v1/health` advertises `version`, `source`, and `modes.car` (`profiles`, `preferences`, `takes`, `renamed`).
    let (status, health) = get_json(&app, "/v1/health", None).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(health["version"], version);
    assert_eq!(health["source"], "https://github.com/sidewindermaps/sidewinder");
    let health_schema = schema_block(&yaml, "HealthResponse");
    assert!(
        health_schema.contains("required: [ok, engine, version, source, modes, maps]"),
        "HealthResponse missing required `source`:\n{health_schema}"
    );
    assert!(
        health_schema.contains("source: { type: string, format: uri"),
        "HealthResponse missing `source` property:\n{health_schema}"
    );
    let car_mode = &health["modes"]["car"];
    assert_eq!(car_mode["profiles"], json!(["fastest", "no-highways", "fewer-turns", "blank"]));
    assert_eq!(car_mode["preferences"], json!(car_prefs));
    assert_eq!(car_mode["takes"]["fastest"], json!(&car_prefs[..9]));
    assert_eq!(car_mode["takes"]["no-highways"], json!(&car_prefs[..9]));
    assert_eq!(car_mode["takes"]["fewer-turns"], json!(&car_prefs[..10]));
    assert_eq!(car_mode["takes"]["blank"], json!(car_prefs));
    assert_eq!(car_mode["renamed"], json!({}));

    // `/v1/coverage` schemas advertise `enum: [bike, foot, car]` and match live point/world views.
    for schema in ["CoverageRoutingPoint", "CoverageRoutingRegion"] {
        let block = schema_block(&yaml, schema);
        assert!(block.contains("enum: [bike, foot, car]"), "{schema} missing car enum:\n{block}");
    }

    let (status, cov_pt) = get_json(&app, &format!("/v1/coverage?at={},{}", A[0], A[1]), None).await;
    assert_eq!(status, StatusCode::OK, "{cov_pt}");
    assert_eq!(cov_pt["routing"]["profiles"], json!(["bike", "foot", "car"]));
    assert_eq!(cov_pt["engine"]["version"], version);

    let (status, cov_world) = get_json(&app, "/v1/coverage", None).await;
    assert_eq!(status, StatusCode::OK, "{cov_world}");
    let regions = cov_world["regions"].as_object().expect("coverage regions");
    assert!(!regions.is_empty());
    for entry in regions.values() {
        assert_eq!(entry["routing"]["profiles"], json!(["bike", "foot", "car"]));
    }

    // Non-driving key sees `["bike", "foot"]` on `/v1/coverage` while internal key sees `["bike", "foot", "car"]`.
    let tmp = std::env::temp_dir().join(format!("sidewinder-openapi-contract-{}.json", std::process::id()));
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("int", clients::hash("int-key")).unwrap();
    store.write(&tmp).unwrap();
    let keyed = Arc::new(App::new(graph()).with_clients(tmp.clone()).unwrap());
    let _ = std::fs::remove_file(&tmp);

    let (status, pub_pt) = get_json(&keyed, &format!("/v1/coverage?at={},{}", A[0], A[1]), Some("pub-key")).await;
    assert_eq!(status, StatusCode::OK, "{pub_pt}");
    assert_eq!(pub_pt["routing"]["profiles"], json!(["bike", "foot"]));

    let (status, int_pt) = get_json(&keyed, &format!("/v1/coverage?at={},{}", A[0], A[1]), Some("int-key")).await;
    assert_eq!(status, StatusCode::OK, "{int_pt}");
    assert_eq!(int_pt["routing"]["profiles"], json!(["bike", "foot", "car"]));
}

#[tokio::test]
async fn openapi_matches_live_alternatives_contract() {
    let yaml = openapi();
    let app = Arc::new(App::new(graph()));

    // Schema assertions for RouteRequest.alternatives, AlternativesOptions,
    // RouteResponse.alternatives, and AlternativeRouteResponse.
    let route_req = schema_block(&yaml, "RouteRequest");
    assert!(route_req.contains("alternatives:"), "RouteRequest missing alternatives:\n{route_req}");
    assert!(
        route_req.contains(r##"$ref: "#/components/schemas/AlternativesOptions""##),
        "RouteRequest.alternatives missing AlternativesOptions ref:\n{route_req}"
    );

    let alt_opts = schema_block(&yaml, "AlternativesOptions");
    for needle in [
        "additionalProperties: false",
        "count:",
        "minimum: 1",
        "maximum: 3",
        "maxExtraDuration:",
        "maxStretch:",
        "maxOverlap:",
    ] {
        assert!(alt_opts.contains(needle), "AlternativesOptions missing `{needle}`:\n{alt_opts}");
    }

    let route_res = schema_block(&yaml, "RouteResponse");
    assert!(
        route_res.contains(r##"items: { $ref: "#/components/schemas/AlternativeRouteResponse" }"##),
        "RouteResponse.alternatives missing AlternativeRouteResponse items ref:\n{route_res}"
    );

    let alt_res = schema_block(&yaml, "AlternativeRouteResponse");
    for needle in [
        "distance:",
        "duration:",
        "ascent:",
        "descent:",
        "geometry:",
        "steps:",
        "classes:",
        "infra:",
        "crossings:",
        "summary:",
        "explanation:",
        "avoid:",
        r##"comparison: { $ref: "#/components/schemas/RouteComparison" }"##,
    ] {
        assert!(alt_res.contains(needle), "AlternativeRouteResponse missing `{needle}`:\n{alt_res}");
    }
    for hoisted in ["attribution:", "meta:", "profile:", "refs:", "alternatives:"] {
        assert!(
            !alt_res.contains(hoisted),
            "AlternativeRouteResponse must not declare hoisted `{hoisted}`:\n{alt_res}"
        );
    }

    // Live POST /v1/route with alternatives + explain + avoid matches OpenAPI schemas.
    let (status, ans) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "explain": true,
            "avoid": [{"id": "h1", "point": [-90.253, 38.606]}],
            "alternatives": {"count": 2, "maxExtraDuration": 300, "maxStretch": 1.35, "maxOverlap": 0.75}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ans}");
    let alts = ans["alternatives"].as_array().expect("alternatives array");
    assert!(!alts.is_empty() && alts.len() <= 2, "{ans}");
    for alt in alts {
        for required in [
            "distance",
            "duration",
            "ascent",
            "descent",
            "geometry",
            "summary",
            "explanation",
            "avoid",
            "comparison",
        ] {
            assert!(alt.get(required).is_some(), "live alternative missing `{required}`: {alt}");
        }
        assert!(alt["comparison"]["sharedDistance"].is_number());
        assert!(alt["comparison"]["sharedShare"].is_number());
        assert!(alt["comparison"]["delta"].is_object());
        assert!(alt["comparison"]["divergences"].is_array());
        assert!(alt["avoid"]["matched"].is_array());
        assert!(alt["avoid"]["used"].is_array());
        for hoisted in ["attribution", "meta", "profile", "refs", "alternatives"] {
            assert!(alt.get(hoisted).is_none(), "live alternative emitted hoisted `{hoisted}`");
        }
    }

    // Explicit `null` and unknown keys in `alternatives` are rejected with 400.
    for bad in [Value::Null, json!({"unknownField": true}), json!({"count": 0})] {
        let (status, err) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "alternatives": bad})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {bad}: {err}");
        assert_eq!(err["code"], "bad_request");
    }
}

#[test]
fn openapi_info_version_matches_crate_version() {
    let yaml = openapi();
    assert_eq!(
        info_version(&yaml).as_deref(),
        Some(env!("CARGO_PKG_VERSION")),
        "docs/openapi.yaml info.version drifted from Cargo.toml",
    );
}

#[tokio::test]
async fn openapi_matches_live_annotate_audit_and_repair_contracts() {
    let yaml = openapi();
    let annotate_path = path_block(&yaml, "/v1/annotate");
    for field in ["hotspots:", "repairs:", "repairSummary:", "repairedGeometry:"] {
        assert!(annotate_path.contains(field), "/v1/annotate missing `{field}`:\n{annotate_path}");
    }
    let req_block = schema_block(&yaml, "AnnotateRequest");
    for field in ["audit:", "maxHotspots:", "repair:", "maxFixes:", "maxExtraDuration:", "maxFixExtraDuration:"] {
        assert!(req_block.contains(field), "AnnotateRequest missing `{field}`:\n{req_block}");
    }
    for schema in ["Hotspot", "RepairDelta", "RepairEntry", "RepairSummary"] {
        let _ = schema_block(&yaml, schema);
    }

    let app = Arc::new(App::new(graph()));
    let (status, route) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "direct"})).await;
    assert_eq!(status, StatusCode::OK, "{route}");
    let coords = &route["geometry"]["coordinates"];

    let (status, resp) = post_json(
        &app,
        "/v1/annotate",
        json!({"line": coords, "mode": "bike", "profile": "direct", "audit": true, "repair": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert!(resp["hotspots"].is_array());
    assert!(resp["repairs"].is_array());
    assert!(resp["repairSummary"].is_object());
    assert!(resp["repairedGeometry"]["coordinates"].is_array());
    for h in resp["hotspots"].as_array().unwrap() {
        for key in [
            "id",
            "rank",
            "kind",
            "severity",
            "score",
            "street",
            "inputSpan",
            "coord",
            "bbox",
            "distance",
            "duration",
        ] {
            assert!(h.get(key).is_some(), "hotspot missing {key}: {h}");
        }
    }
    for key in [
        "busyMetersAvoided",
        "fixCount",
        "summary",
        "totalExtraDistance",
        "totalExtraDuration",
        "unprotectedBusyMetersAvoided",
        "unsignalizedCrossingsAvoided",
    ] {
        assert!(resp["repairSummary"].get(key).is_some(), "repairSummary missing {key}: {resp}");
    }
    let (status, err) = post_json(&app, "/v1/annotate", json!({"line": coords, "audit": null})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "bad_request");
    let (status, err) = post_json(&app, "/v1/annotate", json!({"line": coords, "repair": {"maxFixes": 9}})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "bad_request");
}

#[tokio::test]
async fn openapi_matches_live_tradeoffs_and_route_budget_contracts() {
    let yaml = openapi();
    let app = Arc::new(App::new(graph()));

    // Verify OpenAPI path and schemas for `/v1/tradeoffs` and budgeted `/v1/route`.
    let tradeoffs_path = path_block(&yaml, "/v1/tradeoffs");
    assert!(
        tradeoffs_path.contains(r##"$ref: "#/components/schemas/TradeoffsRequest""##),
        "{tradeoffs_path}"
    );
    assert!(
        tradeoffs_path.contains(r##"$ref: "#/components/schemas/TradeoffsResponse""##),
        "{tradeoffs_path}"
    );
    let tradeoffs_resp = schema_block(&yaml, "TradeoffsResponse");
    assert!(tradeoffs_resp.contains("minItems: 1"), "{tradeoffs_resp}");
    let route_req = schema_block(&yaml, "RouteRequest");
    assert!(route_req.contains("optimize:"), "{route_req}");
    assert!(route_req.contains("budget:"), "{route_req}");
    let route_resp = schema_block(&yaml, "RouteResponse");
    assert!(route_resp.contains("budget:"), "{route_resp}");
    assert!(route_resp.contains("baselineComparison:"), "{route_resp}");

    // Live `/v1/tradeoffs` response matches `TradeoffsResponse` required fields.
    let (status, t_resp) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600,
            "maxOptions": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{t_resp}");
    for key in ["baseline", "options", "optimize", "relativeTo", "attribution", "meta"] {
        assert!(t_resp.get(key).is_some(), "TradeoffsResponse missing `{key}`: {t_resp}");
    }
    let options = t_resp["options"].as_array().expect("options array");
    assert!(!options.is_empty());
    for opt in options {
        for key in [
            "distance",
            "duration",
            "ascent",
            "descent",
            "geometry",
            "profile",
            "extraDuration",
            "objectiveScore",
            "metrics",
            "comparison",
        ] {
            assert!(opt.get(key).is_some(), "TradeoffOption missing `{key}`: {opt}");
        }
    }

    // Live budgeted `/v1/route` response matches `RouteResponse` + `BudgetMeta` + `RouteComparison`.
    let (status, b_resp) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"relativeTo": "direct", "extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{b_resp}");
    assert!(b_resp["baselineComparison"].is_object());
    let bm = &b_resp["budget"];
    for key in [
        "optimize",
        "relativeTo",
        "baselineDuration",
        "budgetDuration",
        "extraDuration",
        "objectiveScore",
        "baselineObjectiveScore",
        "metrics",
        "evaluated",
        "frontierSize",
    ] {
        assert!(bm.get(key).is_some(), "BudgetMeta missing `{key}`: {bm}");
    }
}

#[tokio::test]
async fn openapi_matches_live_corridors_and_phase3_at_and_loop_character_places_contracts() {
    let yaml = openapi();

    // 1. `/v1/corridors` path and schemas exist in OpenAPI.
    let corr_path = path_block(&yaml, "/v1/corridors");
    assert!(
        corr_path.contains(r##"$ref: "#/components/schemas/CorridorsRequest""##),
        "missing CorridorsRequest ref:\n{corr_path}"
    );
    assert!(
        corr_path.contains(r##"$ref: "#/components/schemas/CorridorsResponse""##),
        "missing CorridorsResponse ref:\n{corr_path}"
    );

    let corr_req = schema_block(&yaml, "CorridorsRequest");
    for field in ["from:", "maxDuration:", "themes:", "at:", "limit:", "includePlaces:", "character:"] {
        assert!(corr_req.contains(field), "CorridorsRequest missing `{field}`:\n{corr_req}");
    }
    let corr_resp = schema_block(&yaml, "CorridorsResponse");
    for field in [
        "activityNote:",
        "at:",
        "attribution:",
        "corridors:",
        "from:",
        "maxDuration:",
        "meta:",
        "mode:",
        "profile:",
        "themes:",
    ] {
        assert!(corr_resp.contains(field), "CorridorsResponse missing `{field}`:\n{corr_resp}");
    }
    let disc = schema_block(&yaml, "DiscoveredCorridor");
    for field in [
        "activity:",
        "center:",
        "entry:",
        "geometry:",
        "intensity:",
        "length:",
        "minDistance:",
        "minDuration:",
        "places:",
        "scores:",
        "street:",
        "themes:",
    ] {
        assert!(disc.contains(field), "DiscoveredCorridor missing `{field}`:\n{disc}");
    }

    // 2. `at` is declared on RouteRequest, TradeoffsRequest, LoopRequest; `characterPlaces` on LoopRequest.
    for schema in ["RouteRequest", "TradeoffsRequest", "LoopRequest"] {
        let block = schema_block(&yaml, schema);
        assert!(block.contains("at:"), "{schema} missing `at:`:\n{block}");
    }
    let loop_req = schema_block(&yaml, "LoopRequest");
    assert!(loop_req.contains("characterPlaces:"), "LoopRequest missing `characterPlaces:`:\n{loop_req}");
    let meta_schema = schema_block(&yaml, "Meta");
    assert!(meta_schema.contains("truncated:"), "Meta missing `truncated:`:\n{meta_schema}");

    // 3. Live `POST /v1/corridors` on Tower Grove fixture returns every required CorridorsResponse key.
    let app = Arc::new(App::new(graph()));
    let (status, resp) = post_json(
        &app,
        "/v1/corridors",
        json!({"from": A, "mode": "bike", "maxDuration": 600, "at": "2026-06-15T19:30"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    for key in [
        "activityNote",
        "at",
        "attribution",
        "corridors",
        "from",
        "maxDuration",
        "meta",
        "mode",
        "profile",
        "themes",
    ] {
        assert!(resp.get(key).is_some(), "live /v1/corridors missing `{key}`: {resp}");
    }
    assert_eq!(resp["corridors"], json!([]));
}
