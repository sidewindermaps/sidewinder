//! Admission invariants checked through the production router.
use crate::admission::{ADMITTED, Admitted, QueueKind, ROUTING, run, run_within, same, search_within_limits};
use crate::test_util::{UnreadBody, fixture_app, fixture_graph};
use crate::*;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, header};
use std::sync::Mutex;
use tower::ServiceExt;

const A: [f64; 2] = [-90.259, 38.6076];
const B: [f64; 2] = [-90.25, 38.6076];

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

async fn send(r: &Router, req: Request) -> (u16, HeaderMap, Value) {
    let response = tokio::time::timeout(Duration::from_secs(20), r.clone().oneshot(req))
        .await
        .expect("answered")
        .unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let bytes = to_bytes(response.into_body(), MAX_BODY_BYTES * 4).await.unwrap();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn post(path: &str, key: Option<&str>, body: Body) -> Request {
    let mut req = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        req = req.header(header::AUTHORIZATION, bearer(key));
    }
    req.body(body).unwrap()
}

// ---------------------------------------------------------------- item 17

#[tokio::test]
async fn the_routing_queue_place_is_given_back_once_the_search_has_a_worker() {
    let app = fixture_app(); // one worker, a queue of two
    let place = app.admission.queue(crate::admission::ROUTING).clone().try_acquire_owned().unwrap();
    let held = app.admission.search.clone().acquire_owned().await.unwrap();
    let worker = app.clone();
    let task = tokio::spawn(ADMITTED.scope(
        Admitted {
            queued: Instant::now(),
            permit: Mutex::new(Some(place)),
            queue: crate::admission::ROUTING,
        },
        search_within_limits(app.clone(), "pin".into(), Instant::now(), QUEUE_WAIT, false, move |_, _| {
            Ok(json!({"queue": worker.admission.queue(crate::admission::ROUTING).available_permits()}))
        }),
    ));
    // Waiting for a worker, it keeps its place.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(app.admission.queue(crate::admission::ROUTING).available_permits(), 1);
    drop(held);
    // Running, it doesn't.
    let seen = task.await.unwrap().unwrap();
    assert_eq!(seen["queue"], 2);
    assert_eq!(app.admission.queue(crate::admission::ROUTING).available_permits(), 2);
}

// ---------------------------------------------------------------- items 23 and 27

/// A body that arrives after `delay`.
struct Delayed {
    wait: std::pin::Pin<Box<tokio::time::Sleep>>,
    bytes: Option<axum::body::Bytes>,
}
impl http_body::Body for Delayed {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        use std::future::Future;
        if self.wait.as_mut().poll(cx).is_pending() {
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(self.bytes.take().map(|b| Ok(http_body::Frame::data(b))))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_search_wait_starts_once_the_body_is_in() {
    // The body takes a second; the worker is free 5.5 s after arrival:
    // within 5 s of the body, past 5 s of the arrival.
    let app = fixture_app();
    let held = app.admission.search.clone().acquire_owned().await.unwrap();
    let body = Body::new(Delayed {
        wait: Box::pin(tokio::time::sleep(Duration::from_secs(1))),
        bytes: Some(json!({"waypoints": [A, B]}).to_string().into()),
    });
    let r = router(app.clone());
    let task = tokio::spawn(async move { send(&r, post(paths::ROUTE, Some("fixture-secret"), body)).await });
    tokio::time::sleep(Duration::from_millis(5500)).await;
    drop(held);
    let (s, _, v) = task.await.unwrap();
    assert_eq!(s, 200, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_for_a_worker_are_first_come_first_served() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Record acquisition order inside the search closure while the worker
    // permit is still held, rather than after HTTP response delivery (the
    // permit releases when spawn_blocking exits, so a later task could
    // otherwise finish reading its HTTP response before an earlier task).
    struct FifoFamily {
        entered: AtomicUsize,
        order: Mutex<Vec<usize>>,
    }
    impl Family for FifoFamily {
        fn mount(self: Arc<Self>, m: &mut Mount) {
            let own = axum::Extension(self);
            m.route(
                Endpoint::new("/v1/test/fifo", ROUTING),
                axum::routing::post(
                    |axum::extract::State(app): axum::extract::State<Arc<App>>,
                     axum::Extension(family): axum::Extension<Arc<FifoFamily>>,
                     axum::Json(body): axum::Json<Value>| async move {
                        let n = body["n"].as_u64().unwrap() as usize;
                        family.entered.fetch_add(1, Ordering::SeqCst);
                        run(app, format!("fifo {n}"), move |_, _| {
                            family.order.lock().unwrap().push(n);
                            Ok(json!({"n": n}))
                        })
                        .await
                    },
                )
                .layer(own),
            );
        }
    }

    // Two workers, so a queue of four; one is held throughout, so the
    // waiting requests take the other one at a time.
    let family = Arc::new(FifoFamily {
        entered: AtomicUsize::new(0),
        order: Mutex::new(Vec::new()),
    });
    let app = Arc::new(
        App::new(fixture_graph())
            .with_workers(2)
            .with_keys(vec!["fixture-secret".into()])
            .mount(family.clone()),
    );
    let _other = app.admission.search.clone().acquire_owned().await.unwrap();
    let held = app.admission.search.clone().acquire_owned().await.unwrap();
    let r = router(app.clone());
    let mut tasks = Vec::new();
    for n in 0..4 {
        let r = r.clone();
        tasks.push(tokio::spawn(async move {
            send(&r, post("/v1/test/fifo", Some("fixture-secret"), Body::from(json!({"n": n}).to_string())))
                .await
                .0
        }));
        // Wait until request `n` has passed auth, queue admission, and body
        // parsing and entered the handler immediately before `acquire_owned`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while family.entered.load(Ordering::SeqCst) < n + 1 {
            assert!(Instant::now() < deadline, "request {n} never entered handler");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Let the straight-line poll register on `admission.search` before the next arrives.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(app.admission.queue(ROUTING).available_permits(), 0);
    drop(held);
    for task in tasks {
        assert_eq!(task.await.unwrap(), 200);
    }
    assert_eq!(*family.order.lock().unwrap(), [0, 1, 2, 3]);
}

// ---------------------------------------------------------------- items 6, 16 and 28

/// The engine's endpoints' declarations, with transit on: each in the
/// routing queue, with its endpoint gate, method, label, and GET metering.
#[test]
fn every_endpoint_declares_its_queue_gate_label_and_counting() {
    use crate::gates::Capability as C;
    let app = App::new(fixture_graph()).with_transit();
    let got: Vec<_> = endpoints(&app)
        .into_iter()
        .map(|e| (e.path, e.queue, e.capability.map(|c| c.0), e.label, e.counted_gets, e.method))
        .collect();
    let post = |path, cap: Option<C>| (path, "routing", cap.map(|c| c.0), path, false, AllowedMethod::Post);
    let get_counted = |path, cap: Option<C>| (path, "routing", cap.map(|c| c.0), path, true, AllowedMethod::Get);
    let get_plain = |path, cap: Option<C>| (path, "routing", cap.map(|c| c.0), path, false, AllowedMethod::Get);
    let want = vec![
        get_plain(paths::COVERAGE, None),
        post(paths::ROUTE, None),
        post(paths::COMPARE, None),
        post(paths::TRADEOFFS, None),
        post(paths::JOURNEY, None),
        post(paths::SNAP, None),
        post(paths::LOOP, Some(C::LOOP)),
        post(paths::SKETCH, Some(C::SKETCH)),
        post(paths::DETOURS, Some(C::DETOURS)),
        post(paths::MATRIX, Some(C::MATRIX)),
        post(paths::ANNOTATE, Some(C::ANNOTATE)),
        post(paths::ISOCHRONE, Some(C::ISOCHRONE)),
        post(paths::CORRIDORS, Some(C::ISOCHRONE)),
        post(paths::PREPARE, None),
        post(paths::TRANSIT, Some(C::TRANSIT)),
        get_counted(paths::TRANSIT_BOARD, Some(C::TRANSIT)),
        post(paths::TRANSIT_LAST_DEPARTURE, Some(C::TRANSIT)),
        get_plain(paths::TRANSIT_SOURCES, Some(C::TRANSIT)),
    ];
    assert_eq!(got, want);
    for e in endpoints(&app) {
        assert_eq!(app.admission.kind(e.queue), QueueKind::Routing, "{}", e.path);
        assert_eq!(e.queue, ROUTING);
        assert_eq!(e.optional_key, matches!(e.path, paths::COVERAGE | paths::TRANSIT_SOURCES), "{}", e.path);
    }
    // Without the switch, transit isn't mounted.
    let plain: Vec<_> = endpoints(&App::new(fixture_graph())).into_iter().map(|e| e.path).collect();
    assert!(!plain.iter().any(|p| p.starts_with(paths::TRANSIT)));
    assert_eq!(plain.len(), want.len() - 4);
}

/// An engine-only server answers 404 on unmounted extension paths, and its
/// health carries no unmounted extension blocks.
#[tokio::test]
async fn an_engine_only_server_has_no_unmounted_extensions() {
    let app = fixture_app();
    let r = router(app.clone());
    for path in ["/v1/places/search", "/v1/places/tags", "/v1/geocode/reverse", "/v1/places/autocomplete"] {
        let (s, _, v) = send(&r, post(path, Some("fixture-secret"), Body::from("{}"))).await;
        assert_eq!((s, &v["code"]), (404, &json!("not_found")), "{path}");
    }
    let mut req = Request::get("/v1/health").body(Body::empty()).unwrap();
    req.headers_mut().insert(header::AUTHORIZATION, bearer("fixture-secret").parse().unwrap());
    let (s, _, v) = send(&r, req).await;
    assert_eq!(s, 200);
    assert!(v.get("places").is_none() && v.get("geocode").is_none(), "{v}");
}

#[tokio::test]
async fn auth_and_unknown_paths_do_not_read_bodies_or_wait_for_workers() {
    let app = fixture_app();
    let router = router(app.clone());
    let _worker = app.admission.search.clone().acquire_owned().await.unwrap();
    for endpoint in [
        "route",
        "compare",
        "tradeoffs",
        "snap",
        "loop",
        "sketch",
        "annotate",
        "matrix",
        "detours",
        "isochrone",
        "corridors",
    ] {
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
        }
    }
    for (path, method, auth, status) in [
        ("/v1/unknown", "POST", None, 404),
        ("/v1/route/", "POST", None, 404),
        ("/v1/route", "GET", None, 401),
        ("/v1/route", "GET", Some("Bearer fixture-secret"), 405),
        ("/v1/coverage", "GET", None, 200),
        ("/v1/coverage", "GET", Some("Bearer wrong"), 401),
        ("/v1/coverage", "POST", None, 405),
        ("/v1/coverage", "POST", Some("Bearer fixture-secret"), 405),
        ("/v1/coverage", "GET", Some("Bearer fixture-secret"), 200),
        ("/v1/health", "GET", None, 200),
        ("/v1/health", "HEAD", None, 200),
    ] {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(auth) = auth {
            request = request.header(header::AUTHORIZATION, auth);
        }
        let response = router.clone().oneshot(request.body(Body::new(UnreadBody)).unwrap()).await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{method} {path} auth={auth:?}");
        if status == 405 && path == "/v1/coverage" {
            assert_eq!(response.headers()[header::ALLOW], "GET");
        }
    }
    assert!(app.maps[0].metrics.read().unwrap().is_empty());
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
}

#[tokio::test]
async fn panic_outside_shared_locks_returns_generic_fault_and_does_not_poison_app() {
    let app = fixture_app();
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
    let r = router(app);
    let (status, _, _) = send(
        &r,
        post(paths::ROUTE, Some("fixture-secret"), Body::from(json!({"waypoints":[A,B]}).to_string())),
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn slow_uploads_do_not_hold_routing_permits_and_full_queue_fails_fast() {
    let app = fixture_app();
    let router = router(app.clone());
    // Open more slow-POST uploads (4) than `ROUTING` queue capacity (2 * workers = 2).
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let body = Body::new(Delayed {
            wait: Box::pin(tokio::time::sleep(Duration::from_secs(60))),
            bytes: Some("{}".into()),
        });
        tasks.push(tokio::spawn(router.clone().oneshot(post(paths::ROUTE, Some("fixture-secret"), body))));
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    // Slow uploads must NOT hold ROUTING permits: a fast route succeeds immediately.
    assert_eq!(app.admission.queue(ROUTING).available_permits(), 2);
    let (status, _, _) = send(
        &router,
        post(paths::ROUTE, Some("fixture-secret"), Body::from(json!({"waypoints":[A,B]}).to_string())),
    )
    .await;
    assert_eq!(status, 200);

    // When ROUTING IS genuinely full, new requests still fail fast without reading the body.
    let held = app.hold_queue_for_test(ROUTING).await;
    assert_eq!(app.admission.queue(ROUTING).available_permits(), 0);
    let request = Request::post(paths::ROUTE)
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .body(Body::new(UnreadBody))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"code": "busy", "reason": "queue", "message": "Routing is busy right now. Try again in a minute."})
    );
    drop(held);

    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    assert_eq!(app.admission.queue(ROUTING).available_permits(), 2);
    assert_eq!(app.admission.search.available_permits(), 1);
}

#[tokio::test]
async fn slow_upload_times_out_but_a_slow_annotation_succeeds() {
    let mut app = fixture_app();
    Arc::get_mut(&mut app).unwrap().admission.upload_wait = Duration::from_millis(500);
    let router = router(app.clone());
    let slow = tokio::spawn(router.clone().oneshot(post(
        paths::ROUTE,
        Some("fixture-secret"),
        Body::new(Delayed {
            wait: Box::pin(tokio::time::sleep(Duration::from_secs(60))),
            bytes: Some("{}".into()),
        }),
    )));
    let coords: Vec<_> = (0..10000).map(|i| [-90.259 + 0.009 * i as f64 / 9999.0, 38.6076]).collect();
    let mut payload = json!({"line":coords}).to_string();
    payload.extend(std::iter::repeat_n(' ', 1_000_000 - payload.len()));
    let response = router
        .clone()
        .oneshot(post(
            paths::ANNOTATE,
            Some("fixture-secret"),
            Body::new(Delayed {
                wait: Box::pin(tokio::time::sleep(Duration::from_millis(150))),
                bytes: Some(payload.into()),
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = tokio::time::timeout(Duration::from_secs(10), slow).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
    assert_eq!(value["message"], "The request took too long to arrive.");
    assert_eq!(value["code"], "timeout");
    assert_eq!(app.admission.queue(ROUTING).available_permits(), 2);
}

#[tokio::test]
async fn expired_absolute_queue_deadline_never_starts_a_free_worker() {
    let app = fixture_app();
    let response = run_within(app.clone(), "deadline-test".into(), Instant::now() - QUEUE_WAIT, QUEUE_WAIT, |_, _| {
        panic!("expired work must not run even if a worker is already free")
    })
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["code"], "busy");
    assert_eq!(body["reason"], "queue");
    assert_eq!(app.admission.search.available_permits(), 1);
}

#[tokio::test]
async fn transit_handlers_without_grant_extension_fail_closed() {
    let dev = Arc::new(App::new(fixture_graph()));
    let bare = transit::routes(crate::Routes::new()).into_router().with_state(dev);
    for uri in ["/v1/transit/sources", "/v1/transit/board?at=0,0"] {
        let response = bare.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    let response = bare
        .oneshot(
            Request::post("/v1/transit")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
