//! Offline adversarial checks through the real router and fixture graph.
use super::*;
use crate::admission::{run, run_within, same};
use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::Request;
use axum::http::header;
use sidewinder_core::graph;
use sidewinder_core::search::{Search, SearchControl, Tree};
use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
};
use tower::ServiceExt;

pub(super) fn app() -> Arc<App> {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    let g = G.get_or_init(|| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let extract = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
        Box::leak(Box::new(sidewinder_build::build(extract, None).unwrap().0))
    });
    Arc::new(App::new(g).with_workers(1).with_keys(vec!["fixture-secret".into()]))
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

// A body which would panic if parsed or even buffered. Unlike a malformed
// JSON response test, this proves that authentication doesn't read a byte.
pub(super) struct UnreadBody;
impl HttpBody for UnreadBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        panic!("request body read before authentication or for a non-body endpoint")
    }
}

#[tokio::test]
async fn auth_and_unknown_paths_do_not_read_bodies_or_wait_for_workers() {
    let app = app();
    let router = router(app.clone());
    let _worker = app.admission.search.clone().acquire_owned().await.unwrap();
    let started = Instant::now();
    let mut count = 0;
    for _ in 0..100 {
        for (endpoint, _) in requests() {
            for auth in [None, Some(""), Some("Bearer "), Some("Bearer wrong"), Some("Basic fixture-secret")] {
                let mut request = Request::post(format!("/v1/{endpoint}"));
                if let Some(auth) = auth {
                    request = request.header(header::AUTHORIZATION, auth);
                }
                let response = tokio::time::timeout(Duration::from_secs(1), router.clone().oneshot(request.body(Body::new(UnreadBody)).unwrap()))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                count += 1;
            }
        }
    }
    eprintln!(
        "security auth: {count} rejected requests in {:.3} ms (in-process)",
        started.elapsed().as_secs_f64() * 1000.0
    );
    for (path, method, auth, status) in [
        ("/v1/unknown", "POST", None, 404),
        ("/v1/route/", "POST", None, 404),
        ("/v1/route", "GET", None, 401),
        ("/v1/route", "GET", Some("Bearer fixture-secret"), 405),
        ("/v1/health", "GET", None, 200),
        ("/v1/health", "HEAD", None, 200),
    ] {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(auth) = auth {
            request = request.header(header::AUTHORIZATION, auth);
        }
        let response = router.clone().oneshot(request.body(Body::new(UnreadBody)).unwrap()).await.unwrap();
        assert_eq!(response.status().as_u16(), status);
    }
    assert!(app.maps[0].metrics.lock().unwrap().is_empty());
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
    // The log names a resolved choice: a mode and a built-in's id, never the request's words.
    let walk: MatrixBody = crate::street::read(json!({"from": [0, 0], "to": [[0, 0]], "mode": "walk", "profile": "explore"})).unwrap();
    assert_eq!(
        crate::street::log_line("isochrone", walk.street(), usize::MAX),
        format!("isochrone walk/explore {} items", usize::MAX)
    );
    let custom: MatrixBody = crate::street::read(json!({"from": [0, 0], "to": [[0, 0]], "profile": "blank"})).unwrap();
    assert_eq!(crate::street::log_line("snap", custom.street(), 1), "snap bike/blank custom 1 items");
    for value in ["fake\nroute bike/direct: 200", "fixture-secret"] {
        let e = crate::street::read::<MatrixBody>(json!({"from": [0, 0], "to": [[0, 0]], "profile": value}))
            .err()
            .unwrap();
        assert_eq!(e.code, "bad_request");
    }
}

#[test]
fn key_comparison_rejects_each_changed_byte_and_length() {
    let key = b"fixture-secret";
    assert!(same(key, key));
    for i in 0..key.len() {
        let mut wrong = key.to_vec();
        wrong[i] ^= 1;
        assert!(!same(key, &wrong));
        assert!(!same(key, &key[..i]));
    }
    assert!(!same(key, b"fixture-secret-extra"));
    // This is a correctness test, not a compiler-independent timing proof.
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
            " ".repeat(MAX_BODY_BYTES + 1),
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
        // Deep ignored JSON and trailing coordinate numbers exercise serde's
        // skip path as well as typed extraction. Total bytes remain bounded.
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
        assert!(!app.maps[0].metrics.is_poisoned());
        assert!(!app.maps[0].searches.is_poisoned());
        assert!(!app.maps[0].trees.is_poisoned());
    }
    // GET health has no JSON extractor; malformed query encodings must also
    // stay away from search and remain bounded by the transport's URI limit.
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

#[test]
fn route_work_budget_is_per_leg() {
    let app = app();
    let (a, b) = ([-90.259, 38.6076], [-90.254, 38.6076]);
    let leg = |points: Value| {
        app.route(&crate::street::read(json!({"waypoints":points,"profile":"direct"})).unwrap())
            .unwrap()
    };
    let counts: Vec<_> = [leg(json!([a, b])), leg(json!([b, a]))]
        .iter()
        .map(|r| r["meta"]["work"].as_u64().unwrap() as usize)
        .collect();
    let limit = *counts.iter().max().unwrap() + 1;
    assert!(counts.iter().all(|&n| n > limit / 2), "counts: {counts:?}");
    let control = SearchControl {
        work: Arc::new(sidewinder_core::search::WorkBudget::new(limit)),
        ..SearchControl::default()
    };
    let body = crate::street::read(json!({"waypoints":[a,b,a], "profile":"direct"})).unwrap();
    app.route_controlled(&body, &control).unwrap();
    assert_eq!(control.work.used(), counts.iter().sum::<usize>());
    assert!(control.work.used() > limit);
    leg(json!([a, b]));
}

#[test]
fn map_returns_routes_found_on_last_budget_unit() {
    let app = app();
    let map = &app.maps[0];
    let m = map.metric(&Params::builtin("direct", None).unwrap());
    let a = map.snap(&m, [-90.259, 38.6076]).unwrap();
    let b = map.snap(&m, [-90.25, 38.6076]).unwrap();
    for capped in [false, true] {
        let run = |control: &SearchControl| {
            if capped {
                map.search_capped_controlled(&m, &a, &b, control).map(|r| r.0)
            } else {
                map.search(&m, &a, &b, control)
            }
        };
        let control = SearchControl::request();
        run(&control).unwrap();
        let exact = SearchControl {
            work: Arc::new(sidewinder_core::search::WorkBudget::new(control.work.used())),
            ..SearchControl::default()
        };
        run(&exact).unwrap();
        assert!(exact.work.exhausted());
    }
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
    let response = router(app.clone())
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
    assert_eq!(
        app.admission.queue(crate::admission::ROUTING).available_permits(),
        app.admission.search.available_permits() * 2
    );
}

/// Optional real-map retention regression: no sockets and no graph writes.
/// SECURITY_GRAPH=data/graphs/california.byway cargo test ... -- --ignored --nocapture
#[test]
#[ignore = "requires SECURITY_GRAPH, runs long loop/sketch requests"]
fn long_loop_and_sketch_return_only_trimmed_workspaces() {
    let path = std::env::var("SECURITY_GRAPH").expect("SECURITY_GRAPH");
    let g = Box::leak(Box::new(graph::load(std::path::Path::new(&path)).unwrap()));
    let app = App::new(g).with_lazy_weights();
    // First exercise the exact pool-return helper with genuinely oversized
    // state. Small fixture routes cannot reach its 32 MiB retention threshold.
    let map = &app.maps[0];
    let metric = map.metric(&Params::builtin("direct", None).unwrap());
    let start = map.snap(&metric, [-122.4194, 37.7749]).unwrap();
    let end = map.snap(&metric, [-119.6982, 34.4208]).unwrap();
    let mut search = Search::new(g);
    search.route(g, &metric, &start, &end);
    let before = search.bytes();
    assert!(before > 32 * 1024 * 1024, "the retention test must cross the threshold");
    map.return_search(search);
    let after = map.searches.lock().unwrap()[0].bytes();
    eprintln!("security pool return: {before} -> {after} bytes");
    assert!(after <= 32 * 1024 * 1024);
    let loop_body: LoopBody = crate::street::read(json!({"from":[-122.4194,37.7749],"distance":100000,"seed":5})).unwrap();
    let sketch_body: SketchBody = crate::street::read(json!({"line":[[-122.4194,37.7749],[-122.2727,37.8715],[-122.04,37.37]],"profile":"safer"})).unwrap();
    for endpoint in ["loop", "sketch"] {
        let result = if endpoint == "loop" {
            app.loop_route(&loop_body)
        } else {
            app.sketch(&sketch_body)
        };
        let bytes: Vec<_> = app.maps[0].searches.lock().unwrap().iter().map(Search::bytes).collect();
        assert!(!bytes.is_empty());
        eprintln!(
            "security {endpoint} idle bytes: {bytes:?}; result {}",
            result.as_ref().map_or_else(|p| p.code.to_string(), |v| v["meta"].to_string())
        );
        assert!(bytes.iter().all(|&n| n <= 32 * 1024 * 1024));
    }
}

#[tokio::test]
async fn panic_outside_shared_locks_returns_generic_fault_and_does_not_poison_app() {
    let app = app();
    let response = run(app.clone(), "injected panic".into(), |app, _| {
        app.maps[0].metric(&Params::builtin("safer", None).unwrap());
        panic!("test-only internal path /private/not-for-clients")
    })
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"code":"internal","message":"Couldn't get a route. Try again in a moment."})
    );
    assert!(!app.maps[0].metrics.is_poisoned());
    assert!(!app.maps[0].searches.is_poisoned());
    assert!(!app.maps[0].trees.is_poisoned());
    assert_eq!(app.admission.search.available_permits(), 1);
    let router = router(app);
    let (endpoint, body) = requests().remove(0);
    assert_eq!(post(&router, endpoint, body.to_string()).await.0, 200);
}

#[test]
fn empty_configured_keys_are_refused() {
    for key in ["", " ", "\t"] {
        assert!(std::panic::catch_unwind(|| App::new(app().maps[0].g).with_keys(vec![key.into()])).is_err());
    }
}

#[tokio::test]
async fn health_statistics_require_a_valid_key_even_on_a_keyless_server() {
    for keyed in [true, false] {
        let app = if keyed { app() } else { Arc::new(App::new(app().maps[0].g)) };
        let router = router(app);
        for coverage in ["", "?coverage=0"] {
            for key in [None, Some("Bearer wrong"), Some("Bearer fixture-secret")] {
                let mut req = Request::get(format!("/v1/health{coverage}"));
                if let Some(key) = key {
                    req = req.header(header::AUTHORIZATION, key);
                }
                let response = router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
                let private = keyed && key == Some("Bearer fixture-secret");
                for field in ["source", "elevation", "junctions", "stretches"] {
                    assert_eq!(value["maps"][0].get(field).is_some(), private);
                }
                assert_eq!(value["maps"][0].get("resident").is_some(), private);
                assert!(value.get("map").is_none());
                for field in ["builtAt", "osmAsOf", "coverage"] {
                    assert!(value["maps"][0].get(field).is_some());
                }
                assert_eq!(value["maps"][0]["coverage"].get("rows").is_some(), coverage.is_empty());
                assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
                assert!(value["modes"].is_object());
            }
        }
    }
}

struct DelayedBody {
    wait: Pin<Box<tokio::time::Sleep>>,
    bytes: Option<Bytes>,
}
impl HttpBody for DelayedBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        use std::future::Future;
        if self.wait.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(self.bytes.take().map(|b| Ok(http_body::Frame::data(b))))
    }
}
fn delayed_request(delay: Duration, endpoint: &str, payload: String) -> Request {
    Request::post(format!("/v1/{endpoint}"))
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::new(DelayedBody {
            wait: Box::pin(tokio::time::sleep(delay)),
            bytes: Some(payload.into()),
        }))
        .unwrap()
}

#[tokio::test]
async fn admission_precedes_body_and_releases_on_cancel() {
    let app = app();
    let router = router(app.clone());
    let mut tasks = Vec::new();
    for _ in 0..2 {
        tasks.push(tokio::spawn(router.clone().oneshot(delayed_request(
            Duration::from_secs(60),
            "route",
            "{}".into(),
        ))));
    }
    for _ in 0..100 {
        if app.admission.queue(crate::admission::ROUTING).available_permits() == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(app.admission.queue(crate::admission::ROUTING).available_permits(), 0);
    let request = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .body(Body::new(UnreadBody))
        .unwrap();
    assert_eq!(router.oneshot(request).await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    assert_eq!(app.admission.queue(crate::admission::ROUTING).available_permits(), 2);
    assert_eq!(app.admission.search.available_permits(), 1);
}

#[tokio::test]
async fn slow_upload_times_out_but_a_slow_annotation_succeeds() {
    // The 15 s limit is App::upload_wait: this test runs the same two cases (a
    // body that takes 0.3 of the limit arrives, a body that never does times
    // out) with the limit set to half a second, instead of waiting out 15 s.
    let mut app = app();
    Arc::get_mut(&mut app).unwrap().admission.upload_wait = Duration::from_millis(500);
    let router = router(app.clone());
    let slow = tokio::spawn(router.clone().oneshot(delayed_request(Duration::from_secs(60), "route", "{}".into())));
    let coords: Vec<_> = (0..10000).map(|i| [-90.259 + 0.009 * i as f64 / 9999.0, 38.6076]).collect();
    let mut payload = json!({"line":coords}).to_string();
    payload.extend(std::iter::repeat_n(' ', 1_000_000 - payload.len()));
    let response = router
        .clone()
        .oneshot(delayed_request(Duration::from_millis(150), "annotate", payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = tokio::time::timeout(Duration::from_secs(10), slow).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
    assert_eq!(value["message"], "The request took too long to arrive.");
    assert_eq!(value["code"], "timeout");
    assert_eq!(app.admission.queue(crate::admission::ROUTING).available_permits(), 2);
}

#[test]
fn all_search_endpoints_honor_the_request_budget() {
    let app = app();
    for (endpoint, body) in requests().into_iter().filter(|(e, _)| *e != "snap") {
        let control = SearchControl {
            work: Arc::new(sidewinder_core::search::WorkBudget::new(1)),
            ..SearchControl::default()
        };
        let result = match endpoint {
            "route" => app.route_controlled(&crate::street::read(body).unwrap(), &control),
            "matrix" => app.matrix_controlled(&crate::street::read(body).unwrap(), &control),
            "detours" => app.detours_controlled(&crate::street::read(body).unwrap(), &control),
            "isochrone" => app.isochrone_controlled(&crate::street::read(body).unwrap(), &control),
            "loop" => app.loop_controlled(&crate::street::read(body).unwrap(), &control),
            "sketch" => app.sketch_controlled(&crate::street::read(body).unwrap(), &control),
            "annotate" => app.annotate_controlled(&crate::street::read(body).unwrap(), &control),
            _ => unreachable!(),
        };
        let error = result.unwrap_err();
        assert_eq!(error.status, 422, "{endpoint}");
        assert_eq!(error.code, "search_exhausted", "{endpoint}");
        if endpoint == "loop" {
            assert!(control.work.used() >= 1);
        } else {
            assert_eq!(control.work.used(), 1, "{endpoint}");
        }
    }
}

#[test]
fn failed_searches_and_isochrone_auxiliaries_charge_actual_work() {
    use sidewinder_core::search::{Fastest, WorkBudget};
    let app = app();
    let map = &app.maps[0];
    let m = map.metric(&Params::builtin("direct", None).unwrap());
    let src = map.snap(&m, [-90.259, 38.6076]).unwrap();
    let dst = map.snap(&m, [-90.25, 38.6076]).unwrap();
    let control = SearchControl {
        max_settled: 2,
        work: Arc::new(WorkBudget::new(5)),
        ..SearchControl::default()
    };
    let mut search = Search::new(map.g);
    search.control = control.clone();
    for expected in [2, 4, 5] {
        assert!(search.route(map.g, &m, &src, &dst).is_none());
        assert_eq!(control.work.used(), expected);
    }
    let control = SearchControl {
        work: Arc::new(WorkBudget::new(3)),
        ..SearchControl::default()
    };
    let fastest = Fastest::new(map.g, &m, &src, 3600.0, &control);
    assert_eq!(fastest.stopped, Some(SearchStopped::Exhausted));
    assert_eq!(fastest.settled, 3);
    assert_eq!(control.work.used(), 3);
    // Force a paused primary tree so earliest must perform auxiliary work.
    let mut tree = Tree::new(map.g);
    tree.forward_time_capped(map.g, &m, &src, 3600.0, 1.0, 1);
    tree.control = SearchControl {
        work: Arc::new(WorkBudget::new(3)),
        ..SearchControl::default()
    };
    assert_eq!(tree.unsettled_share(map.g, &m, &src, 3600.0), Err(SearchStopped::Exhausted));
    assert_eq!(tree.control.work.used(), 3);
    tree.control = SearchControl::default();
    tree.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(tree.unsettled_share(map.g, &m, &src, 3600.0), Err(SearchStopped::Cancelled));
    assert_eq!(Fastest::new(map.g, &m, &src, 3600.0, &tree.control).stopped, Some(SearchStopped::Cancelled));
}

#[tokio::test]
async fn expired_absolute_queue_deadline_never_starts_a_free_worker() {
    let app = app();
    let response = run_within(app.clone(), "deadline-test".into(), Instant::now() - QUEUE_WAIT, QUEUE_WAIT, |_, _| {
        panic!("expired work must not run even if a worker is already free")
    })
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(app.admission.search.available_permits(), 1);
}

#[test]
fn cancelling_during_isochrone_sampling_discards_partial_samples() {
    use sidewinder_core::search::Sampling;
    let app = app();
    let map = &app.maps[0];
    let m = map.metric(&Params::builtin("direct", None).unwrap());
    let src = map.snap(&m, [-90.259, 38.6076]).unwrap();
    let mut tree = Tree::new(map.g);
    tree.forward_time_capped(map.g, &m, &src, 60.0, 1.5, 1000);
    let mut visits = 0;
    let result = tree.timed_streets(
        map.g,
        &m,
        &src,
        Sampling {
            seconds: 60.0,
            step: 10.0,
            top_speed: 10.0,
            margin: 100.0,
        },
        None,
        |_, _| {
            visits += 1;
            tree.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        },
        |_| {},
    );
    assert_eq!(result.unwrap_err(), SearchStopped::Cancelled);
    assert_eq!(visits, 1);
}

#[tokio::test]
async fn browser_keys_cors_preflight_origin_enforcement_and_quota_isolation() {
    let t = crate::client_tests::Temp::new();
    let mut store = clients::Store::defaults();
    // Tight plan: 1 request a day, so any quota burn from a refused origin would block a legitimate request.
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

    // Server keys serialize without allowed_origins; browser keys carry it.
    let raw: Value = serde_json::from_slice(&std::fs::read(t.store()).unwrap()).unwrap();
    assert!(raw["clients"][0]["keys"][0].get("allowed_origins").is_none());
    assert_eq!(raw["clients"][1]["keys"][0]["allowed_origins"][0], "https://app.example.com");

    let base = app();
    let test_app = Arc::new(
        App::new(base.maps[0].g)
            .with_workers(1)
            .with_clients(t.store())
            .unwrap()
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap(),
    );
    let r = router(test_app.clone());

    // 1. OPTIONS preflight on known routes: 204 without auth, body never read, no credentials header.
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

    // 2. OPTIONS on unknown path -> 404 without ACAO; malformed/duplicate Origin -> 403 without ACAO;
    //    non-preflight OPTIONS (no Access-Control-Request-Method) -> 401 on keyed route, 405 on health.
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

    // 3. Server key works with or without Origin and NEVER gets Access-Control-Allow-Origin.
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

    // 4. Browser key rejects missing, mismatched, null and duplicate Origin BEFORE reading body or spending quota.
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

    // 5. Matched browser key still has its full daily quota of 1, gets CORS on 200 and on 429/405!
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

    // Second request hits the 1/day quota: 429 MUST carry CORS headers so browser JS can read Retry-After and JSON.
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

    // 405 on matched browser key carries CORS too.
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
    assert_eq!(wrong_method.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "capacitor://localhost");

    // 6. Health: public unauthenticated with Origin gets *, server key gets NO ACAO,
    //    matched browser key gets echoed Origin, mismatched browser key gets NO ACAO.
    let h_anon = r
        .clone()
        .oneshot(
            Request::get("/v1/health?coverage=0")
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
            Request::get("/v1/health?coverage=0")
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
            Request::get("/v1/health?coverage=0")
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
            Request::get("/v1/health?coverage=0")
                .header(header::AUTHORIZATION, "Bearer browser-secret")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_browser_bad.status(), StatusCode::OK);
    assert!(h_browser_bad.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // 7. Usage counted the 8 origin_not_allowed refusals without spending admitted quota.
    test_app.usage.flush().unwrap();
    let daily = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let c = &daily.clients["web-client"]["/v1/route"];
    assert_eq!(c.admitted, 1);
    assert_eq!(c.rejections["origin_not_allowed"], 8);
    assert_eq!(c.answers["4xx:origin_not_allowed"], 8);

    // 8. Hot reload updates a browser key's allowed origins without restart.
    store.set_origins("web-client", "k1", vec!["https://new.example.com".into()]).unwrap();
    store.write(&t.store()).unwrap();
    assert!(test_app.clients().unwrap().reload().unwrap());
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
    assert_eq!(new_origin.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://new.example.com");
}

#[test]
fn store_rejects_invalid_and_duplicate_allowed_origins_without_leaking() {
    let t = crate::client_tests::Temp::new();
    let mut base = clients::Store::defaults();
    base.add("web".into(), "Web".into(), "standard".into()).unwrap();
    base.add_hash("web", clients::hash("k")).unwrap();
    let good = serde_json::to_value(&base).unwrap();
    let too_many: Vec<String> = (0..=crate::origins::MAX_ORIGINS).map(|i| format!("https://s{i}.example.com")).collect();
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
