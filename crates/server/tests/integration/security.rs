//! Offline adversarial security, CORS, method/405, health and transit board
//! metering checks through the production HTTP router.

use crate::support::{Temp, UnreadBody, tower_grove};
use axum::Router;
use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use serde_json::{Value, json};
use sidewinder_server::{App, Map, MatrixBody, Transit, clients, router, street, usage};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tower::ServiceExt;

const MAX_BODY: usize = 1 << 20;

fn app() -> Arc<App> {
    Arc::new(App::new(tower_grove()).with_workers(1).with_keys(vec!["fixture-secret".into()]))
}

fn requests() -> Vec<(&'static str, Value)> {
    let (a, b) = ([-90.259, 38.6076], [-90.25, 38.6076]);
    vec![
        ("route", json!({"waypoints":[a,b]})),
        ("snap", json!({"point":a,"maxDistance":50})),
        ("loop", json!({"from":a,"distance":2000})),
        ("sketch", json!({"line":[a,b]})),
        ("annotate", json!({"line":[a,b]})),
        ("matrix", json!({"from":a,"to":[b]})),
        ("detours", json!({"from":a,"to":b,"stops":[b]})),
        ("isochrone", json!({"from":a,"bands":[60]})),
    ]
}

async fn post(router: &Router, endpoint: &str, body: String) -> (u16, Value) {
    let request = Request::post(format!("/v1/{endpoint}"))
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), router.clone().oneshot(request))
        .await
        .expect("fixture request hung")
        .unwrap();
    let status = response.status().as_u16();
    assert!(!response.status().is_server_error(), "{endpoint}: {status}");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    let value = serde_json::from_slice(&bytes).expect("JSON, including escaped errors");
    (status, value)
}

#[tokio::test]
async fn duplicate_authorization_headers_are_rejected() {
    let router = router(app());
    for (first, second, expected) in [("Bearer fixture-secret", "Bearer wrong", 401), ("Bearer wrong", "Bearer fixture-secret", 401)] {
        let request = Request::post("/v1/route")
            .header(header::AUTHORIZATION, first)
            .header(header::AUTHORIZATION, second)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(router.clone().oneshot(request).await.unwrap().status().as_u16(), expected);
    }
}

#[test]
fn logs_only_contain_fixed_labels_and_counts() {
    let walk: MatrixBody = street::read(json!({"from": [0, 0], "to": [[0, 0]], "mode": "walk", "profile": "explore"})).unwrap();
    assert_eq!(
        sidewinder_server::family::log_line("isochrone", walk.street(), usize::MAX),
        format!("isochrone walk/explore {} items", usize::MAX)
    );
    let custom: MatrixBody = street::read(json!({"from": [0, 0], "to": [[0, 0]], "profile": "blank"})).unwrap();
    assert_eq!(
        sidewinder_server::family::log_line("snap", custom.street(), 1),
        "snap bike/blank custom 1 items"
    );
    for value in ["fake\nroute bike/direct: 200", "fixture-secret"] {
        let e = street::read::<MatrixBody>(json!({"from": [0, 0], "to": [[0, 0]], "profile": value}))
            .err()
            .unwrap();
        assert_eq!(e.code, "bad_request");
    }
}

#[tokio::test]
async fn generated_json_never_panics_faults_or_hangs_and_keeps_server_usable() {
    let app = app();
    let router = router(app.clone());
    let mutations = [
        json!(null),
        json!(true),
        json!("bad\n\"<script>"),
        json!(1e308),
        json!(-1e308),
        json!(0),
        json!([]),
        json!({}),
        json!([0]),
        json!([181, 91]),
        json!([[1e308, 0]]),
        json!({"hills":"bad"}),
    ];
    let mut count = 0;
    let mut seed = 0x736563617069_u64;
    for (endpoint, base) in requests() {
        assert_eq!(post(&router, endpoint, base.to_string()).await.0, 200, "{endpoint}");
        let mut cases = vec![
            "".into(),
            "{".into(),
            "[]".into(),
            "null".into(),
            "{\"x\":NaN}".into(),
            "{\"x\":Infinity}".into(),
            "{\"x\":1e400}".into(),
            "[".repeat(256),
            " ".repeat(MAX_BODY + 1),
        ];
        let mut full = base.clone();
        full["profile"] = json!("bike");
        full["vibe"] = json!("calm");
        full["rider"] = json!({});
        full["sides"] = json!(null);
        full["avoid"] = json!([]);
        for key in full.as_object().unwrap().keys() {
            for value in &mutations {
                let mut changed = full.clone();
                changed[key] = value.clone();
                cases.push(changed.to_string());
            }
            let mut missing = full.clone();
            missing.as_object_mut().unwrap().remove(key);
            cases.push(missing.to_string());
        }
        let raw = base.to_string();
        for literal in ["NaN", "Infinity", "-Infinity", "1e400", "1e308"] {
            cases.push(raw.replace("-90.259", literal));
        }
        if endpoint == "isochrone" {
            for bands in [json!([1e-308]), json!([3600, 3600, 3600]), json!([1, 2, 3, 4]), json!([1e308])] {
                let mut changed = base.clone();
                changed["bands"] = bands;
                cases.push(changed.to_string());
            }
        }
        cases.push(format!("{{\"unknown\":{}0{},{}", "[".repeat(1024), "]".repeat(1024), &raw[1..]));
        for key in ["waypoints", "points", "stops", "sketch", "coords", "bands"] {
            if base.get(key).is_some() {
                let mut changed = base.clone();
                changed[key] = json!(vec![json!([-90.259, 38.6076]); 10_001]);
                cases.push(changed.to_string());
            }
        }
        for _ in 0..64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut changed = base.clone();
            let fields: Vec<_> = base.as_object().unwrap().keys().collect();
            let field = fields[seed as usize % fields.len()];
            let values = [-180.0, 180.0, -90.0, 90.0, 1e308, -1e308, 1e-308, 0.0];
            let p = json!([values[(seed >> 8) as usize % values.len()], values[(seed >> 16) as usize % values.len()]]);
            changed[field] = if matches!(field.as_str(), "waypoints" | "points" | "stops" | "sketch" | "coords") {
                json!([p, p])
            } else {
                p
            };
            cases.push(changed.to_string());
        }
        for payload in cases {
            post(&router, endpoint, payload).await;
            count += 1;
        }
        assert_eq!(post(&router, endpoint, base.to_string()).await.0, 200, "still usable: {endpoint}");
    }
    for query in ["", "?coverage=0", "?coverage=false", "?coverage=%FF", "?x=%", "?coverage=0&coverage=1"] {
        let response = router
            .clone()
            .oneshot(Request::get(format!("/v1/health{query}")).body(Body::new(UnreadBody)).unwrap())
            .await
            .unwrap();
        assert!(!response.status().is_server_error());
    }
    eprintln!("security generated corpus: {count} POST cases, 6 health queries; no panic/5xx/timeout");
}

#[tokio::test]
async fn stopped_upload_is_bad_request_not_payload_too_large() {
    struct StoppedUpload;
    impl HttpBody for StoppedUpload {
        type Data = Bytes;
        type Error = std::io::Error;
        fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
            Poll::Ready(Some(Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))))
        }
    }
    let app = app();
    let response = router(app)
        .oneshot(
            Request::post("/v1/route")
                .header(header::AUTHORIZATION, "Bearer fixture-secret")
                .body(Body::new(StoppedUpload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["message"], "Couldn't read that request: the upload stopped.");
    assert_eq!(value["code"], "bad_request");
}

#[test]
fn empty_configured_keys_are_refused() {
    for key in ["", " ", "\t"] {
        assert!(std::panic::catch_unwind(|| App::new(tower_grove()).with_keys(vec![key.into()])).is_err());
    }
}

#[tokio::test]
async fn health_statistics_require_a_valid_key_even_on_a_keyless_server() {
    for keyed in [true, false] {
        let app = if keyed { app() } else { Arc::new(App::new(tower_grove())) };
        let router = router(app);
        for (coverage, public_rows, internal_rows) in [
            ("", false, true),
            ("?coverage=0", false, false),
            ("?coverage=false", false, false),
            ("?coverage=1", true, true),
            ("?coverage=true", true, true),
        ] {
            for key in [None, Some("Bearer wrong"), Some("Bearer fixture-secret")] {
                let mut req = Request::get(format!("/v1/health{coverage}"));
                if let Some(key) = key {
                    req = req.header(header::AUTHORIZATION, key);
                }
                let response = router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY).await.unwrap()).unwrap();
                let private = keyed && key == Some("Bearer fixture-secret");
                for field in ["source", "elevation", "junctions", "stretches"] {
                    assert_eq!(value["maps"][0].get(field).is_some(), private);
                }
                assert_eq!(value["maps"][0].get("resident").is_some(), private);
                assert!(value.get("map").is_none());
                for field in ["builtAt", "osmAsOf", "coverage"] {
                    assert!(value["maps"][0].get(field).is_some());
                }
                let has_rows = if private { internal_rows } else { public_rows };
                assert_eq!(value["maps"][0]["coverage"].get("rows").is_some(), has_rows);
                assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
                assert_eq!(value["source"], "https://github.com/sidewindermaps/sidewinder");
                assert!(value["modes"].is_object());
            }
        }
    }
}

#[tokio::test]
async fn browser_keys_cors_preflight_origin_enforcement_and_quota_isolation() {
    let t = Temp::new("security-cors");
    let mut store = clients::Store::defaults();
    let tight = clients::Plan {
        requests_per_second: Some(10),
        burst: Some(10),
        daily_requests: Some(1),
        monthly_requests: None,
        concurrent: Some(2),
        internal: false,
        driving: false,
        over_monthly: None,
    };
    store.plans.insert("one_day".into(), tight);
    store.add("server-client".into(), "Server".into(), "internal".into()).unwrap();
    store.add_hash("server-client", clients::hash("server-secret")).unwrap();
    store.add("web-client".into(), "Web".into(), "one_day".into()).unwrap();
    store
        .add_hash_with_origins(
            "web-client",
            clients::hash("browser-secret"),
            vec![
                "https://app.example.com".into(),
                "http://localhost:*".into(),
                "http://private:*".into(),
                "capacitor://localhost".into(),
            ],
        )
        .unwrap();
    store.write(&t.store()).unwrap();

    let raw: Value = serde_json::from_slice(&std::fs::read(t.store()).unwrap()).unwrap();
    assert!(raw["clients"][0]["keys"][0].get("allowed_origins").is_none());
    assert_eq!(raw["clients"][1]["keys"][0]["allowed_origins"][0], "https://app.example.com");

    let test_app = Arc::new(
        App::new(tower_grove())
            .with_workers(1)
            .with_clients(t.store())
            .unwrap()
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap(),
    );
    let r = router(test_app.clone());

    for path in ["/v1/route", "/v1/snap", "/v1/health"] {
        let req = Request::builder()
            .method("OPTIONS")
            .uri(path)
            .header(header::ORIGIN, "https://app.example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization, content-type")
            .body(Body::new(UnreadBody))
            .unwrap();
        let res = r.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT, "{path}");
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_METHODS], "GET, POST, OPTIONS");
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS], "Authorization, Content-Type");
        assert_eq!(res.headers()[header::ACCESS_CONTROL_MAX_AGE], "86400");
        assert_eq!(res.headers()[header::VARY], "Origin");
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
    }

    let unknown_opt = r
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/v1/nope")
                .header(header::ORIGIN, "https://app.example.com")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::new(UnreadBody))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_opt.status(), StatusCode::NOT_FOUND);
    assert!(unknown_opt.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let bad_opt = r
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/v1/route")
                .header(header::ORIGIN, "null")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::new(UnreadBody))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_opt.status(), StatusCode::FORBIDDEN);
    assert!(bad_opt.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let dup_opt = r
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/v1/route")
                .header(header::ORIGIN, "https://app.example.com")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::new(UnreadBody))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_opt.status(), StatusCode::FORBIDDEN);
    assert!(dup_opt.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let bare_opt = r
        .clone()
        .oneshot(Request::builder().method("OPTIONS").uri("/v1/route").body(Body::new(UnreadBody)).unwrap())
        .await
        .unwrap();
    assert_eq!(bare_opt.status(), StatusCode::UNAUTHORIZED);
    let health_bare_opt = r
        .clone()
        .oneshot(Request::builder().method("OPTIONS").uri("/v1/health").body(Body::new(UnreadBody)).unwrap())
        .await
        .unwrap();
    assert_eq!(health_bare_opt.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(health_bare_opt.headers()[header::ALLOW], "GET");

    let health_post = r.clone().oneshot(Request::post("/v1/health").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(health_post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        health_post
            .headers()
            .get(header::ALLOW)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("GET"))
    );
    let health_post_json: Value = serde_json::from_slice(&to_bytes(health_post.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(health_post_json["code"], "method_not_allowed");
    assert!(!health_post_json["message"].as_str().unwrap().is_empty());

    let (a, b) = ([-90.259, 38.6076], [-90.25, 38.6076]);
    let route_body = json!({"waypoints": [a, b]}).to_string();
    for origin in [None, Some("https://app.example.com")] {
        let mut req = Request::post("/v1/route")
            .header(header::AUTHORIZATION, "Bearer server-secret")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        let res = r.clone().oneshot(req.body(Body::from(route_body.clone())).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
    }

    for origins in [
        vec![],
        vec!["https://evil.example"],
        vec!["https://app.example.com.evil.example"],
        vec!["http://app.example.com"],
        vec!["https://localhost:5173"],
        vec!["http://8.8.8.8:80"],
        vec!["null"],
        vec!["https://app.example.com", "https://evil.example"],
    ] {
        let mut req = Request::post("/v1/route")
            .header(header::AUTHORIZATION, "Bearer browser-secret")
            .header(header::CONTENT_TYPE, "application/json");
        for o in &origins {
            req = req.header(header::ORIGIN, *o);
        }
        let res = r.clone().oneshot(req.body(Body::new(UnreadBody)).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "origins={origins:?}");
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
        let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["code"], "origin_not_allowed");
    }

    let ok_res = r
        .clone()
        .oneshot(
            Request::post("/v1/route")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "http://localhost:5173")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(route_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);
    assert_eq!(ok_res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "http://localhost:5173");
    assert_eq!(ok_res.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS], "Retry-After");
    assert_eq!(ok_res.headers()[header::VARY], "Origin");
    assert!(ok_res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());

    let limited = r
        .clone()
        .oneshot(
            Request::post("/v1/route")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "http://192.168.1.20:5180")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(route_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "http://192.168.1.20:5180");
    assert_eq!(limited.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS], "Retry-After");
    assert!(limited.headers().get(header::RETRY_AFTER).is_some());
    assert_eq!(limited.headers()[header::VARY], "Origin");

    let wrong_method = r
        .clone()
        .oneshot(
            Request::get("/v1/route")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "capacitor://localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong_method.headers()[header::ALLOW], "POST");
    assert_eq!(wrong_method.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "capacitor://localhost");

    let h_anon = r
        .clone()
        .oneshot(
            Request::get("/v1/health")
                .header(header::ORIGIN, "https://any.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_anon.status(), StatusCode::OK);
    assert_eq!(h_anon.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");

    let h_server = r
        .clone()
        .oneshot(
            Request::get("/v1/health")
                .header(header::AUTHORIZATION, "Bearer server-secret")
                .header(header::ORIGIN, "https://app.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_server.status(), StatusCode::OK);
    assert!(h_server.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let h_browser_ok = r
        .clone()
        .oneshot(
            Request::get("/v1/health")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "https://app.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_browser_ok.status(), StatusCode::OK);
    assert_eq!(h_browser_ok.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");

    let h_browser_bad = r
        .clone()
        .oneshot(
            Request::get("/v1/health")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_browser_bad.status(), StatusCode::OK);
    assert!(h_browser_bad.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    test_app.usage().flush().unwrap();
    let daily = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let c = &daily.clients["web-client"]["/v1/route"];
    assert_eq!(c.admitted, 1);
    assert_eq!(c.rejections["origin_not_allowed"], 8);
    assert_eq!(c.answers["4xx:origin_not_allowed"], 8);

    store.set_origins("web-client", "k1", vec!["https://new.example.com".into()]).unwrap();
    store.write(&t.store()).unwrap();
    assert!(test_app.client_keys().clients().unwrap().reload().unwrap());
    let old_origin = r
        .clone()
        .oneshot(
            Request::post("/v1/route")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "https://app.example.com")
                .body(Body::new(UnreadBody))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(old_origin.status(), StatusCode::FORBIDDEN);
    let new_origin = r
        .clone()
        .oneshot(
            Request::get("/v1/route")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "https://new.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_origin.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(new_origin.headers()[header::ALLOW], "POST");
    assert_eq!(new_origin.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://new.example.com");
}

#[test]
fn store_rejects_invalid_and_duplicate_allowed_origins_without_leaking() {
    let t = Temp::new("security-origins");
    let mut base = clients::Store::defaults();
    base.add("web".into(), "Web".into(), "standard".into()).unwrap();
    base.add_hash("web", clients::hash("k")).unwrap();
    let good = serde_json::to_value(&base).unwrap();
    let too_many: Vec<String> = (0..=sidewinder_server::origins::MAX_ORIGINS)
        .map(|i| format!("https://s{i}.example.com"))
        .collect();
    for bad in [
        json!(["*"]),
        json!(["https://*.example.com"]),
        json!(["http://example.com"]),
        json!(["https://App.Example.com"]),
        json!(["https://example.com/sensitive-test-marker"]),
        json!(["https://a.example.com", "https://a.example.com"]),
        json!(too_many),
    ] {
        let mut v = good.clone();
        v["clients"][0]["keys"][0]["allowed_origins"] = bad;
        std::fs::write(t.store(), serde_json::to_vec(&v).unwrap()).unwrap();
        let err = clients::Store::read(&t.store()).err().expect("invalid origins accepted").to_string();
        assert!(!err.contains("sensitive-test-marker"), "{err}");
    }
}

/// Regression: `GET /v1/transit/board` is metered and rate-limited like any
/// other blocking search, while wrong HTTP methods on GET and POST endpoints
/// return accurate 405 + `Allow` headers without burning quota.
#[tokio::test]
async fn transit_board_is_rate_limited_metered_and_rejects_wrong_methods_without_burning_quota() {
    let t = Temp::new("security-board-limit");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
    let tables = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures.join("transit"),
        tower_grove(),
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    let tt_path = t.0.join("fixture.transit");
    tables.write(&tt_path).unwrap();

    let mut store = clients::Store::defaults();
    store.plans.insert(
        "board_limited".into(),
        clients::Plan {
            requests_per_second: Some(1),
            burst: Some(1),
            daily_requests: Some(1),
            monthly_requests: None,
            concurrent: Some(2),
            internal: false,
            driving: false,
            over_monthly: None,
        },
    );
    store.add("board-user".into(), "Board User".into(), "board_limited".into()).unwrap();
    store.add_hash("board-user", clients::hash("board-secret")).unwrap();
    store.write(&t.store()).unwrap();

    let map = Map::new(tower_grove()).with_transit(Transit::load(&tt_path, tower_grove()).unwrap());
    let app = Arc::new(
        App::of(map)
            .with_transit()
            .with_workers(2)
            .with_clients(t.store())
            .unwrap()
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap(),
    );
    let r = router(app.clone());

    // Wrong methods on GET and POST endpoints must return 405 with accurate
    // Allow header and message, and MUST NOT burn the 1/day quota or read body.
    for (method, uri, allow, expected_msg) in [
        (
            "POST",
            "/v1/transit/board?at=-90.2436,38.5960",
            "GET",
            "Couldn't read that request: use GET for this request.",
        ),
        (
            "HEAD",
            "/v1/transit/board?at=-90.2436,38.5960",
            "GET",
            "Couldn't read that request: use GET for this request.",
        ),
        ("POST", "/v1/transit/sources", "GET", "Couldn't read that request: use GET for this request."),
        ("GET", "/v1/route", "POST", "Couldn't read that request: use POST for this request."),
        ("PUT", "/v1/transit", "POST", "Couldn't read that request: use POST for this request."),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer board-secret")
            .body(Body::new(UnreadBody))
            .unwrap();
        let res = r.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
        assert_eq!(res.headers()[header::ALLOW], allow, "{method} {uri}");
        if method != "HEAD" {
            let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["code"], "method_not_allowed", "{method} {uri}");
            assert_eq!(v["message"], expected_msg, "{method} {uri}");
        }
    }

    // First legitimate GET /v1/transit/board succeeds (proving none of the 405s burned quota).
    let board_uri = "/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00";
    let res = r
        .clone()
        .oneshot(
            Request::get(board_uri)
                .header(header::AUTHORIZATION, "Bearer board-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Second GET /v1/transit/board hits the 1/day quota -> 429 + Retry-After!
    let limited = r
        .clone()
        .oneshot(
            Request::get(board_uri)
                .header(header::AUTHORIZATION, "Bearer board-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    let v: Value = serde_json::from_slice(&to_bytes(limited.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(v["code"], "rate_limited");

    // Usage recorded both attempts under /v1/transit/board (1 admitted, 1 rate_limited).
    app.usage().flush().unwrap();
    let day = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let stats = &day.clients["board-user"]["/v1/transit/board"];
    assert_eq!(stats.requests, 2);
    assert_eq!(stats.admitted, 1);
    assert_eq!(stats.rejections["rate_limited"], 1);
    assert!(!day.clients["board-user"].contains_key("/v1/route"), "405 must not charge /v1/route");
}
