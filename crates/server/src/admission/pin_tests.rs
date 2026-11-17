//! What admission does today, pinned before the server split moves it
//! (design notes, section 1.6): the items its table marks
//! **none**, through the production router. Each test names its item.
//! Places' and geocode's own pins (items 9, 17 and 18 for their pools) are
//! beside their pools, in places.rs and geocode.rs; those with portal keys
//! and tiers are in external key providers.
use crate::admission::{ADMITTED, Admitted, QueueKind, ROUTING, search_within_limits};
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
    let app = security_tests::app(); // one worker, a queue of two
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
    let app = security_tests::app();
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
    // Two workers, so a queue of four; one is held throughout, so the
    // waiting requests take the other one at a time.
    let app = Arc::new(
        App::new(security_tests::app().maps[0].g)
            .with_workers(2)
            .with_keys(vec!["fixture-secret".into()]),
    );
    let _other = app.admission.search.clone().acquire_owned().await.unwrap();
    let held = app.admission.search.clone().acquire_owned().await.unwrap();
    let r = router(app.clone());
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for n in 0..4 {
        let (r, order) = (r.clone(), order.clone());
        tasks.push(tokio::spawn(async move {
            let (s, _, _) = send(
                &r,
                post(paths::ROUTE, Some("fixture-secret"), Body::from(json!({"waypoints": [A, B]}).to_string())),
            )
            .await;
            order.lock().unwrap().push((n, s));
        }));
        // Each is waiting before the next arrives.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    drop(held);
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(*order.lock().unwrap(), [(0, 200), (1, 200), (2, 200), (3, 200)]);
}

// ---------------------------------------------------------------- items 6, 16 and 28

/// The engine's endpoints' declarations, with transit on: each in the
/// routing queue, with its endpoint gate, counted under its path, only its
/// POSTs counted. An engine-only server mounts nothing else: places' and
/// geocode's endpoints are families the cloud mounts (downstream
/// tests list every endpoint with them).
#[test]
fn every_endpoint_declares_its_queue_gate_label_and_counting() {
    use crate::gates::Capability as C;
    let app = App::new(security_tests::app().maps[0].g).with_transit();
    let got: Vec<_> = endpoints(&app)
        .into_iter()
        .map(|e| (e.path, e.queue, e.capability.map(|c| c.0), e.label, e.counted_gets))
        .collect();
    let routing = |path, cap: Option<C>| (path, "routing", cap.map(|c| c.0), path, false);
    let want = vec![
        routing(paths::ROUTE, None),
        routing(paths::JOURNEY, None),
        routing(paths::SNAP, None),
        routing(paths::LOOP, Some(C::LOOP)),
        routing(paths::SKETCH, Some(C::SKETCH)),
        routing(paths::DETOURS, Some(C::DETOURS)),
        routing(paths::MATRIX, Some(C::MATRIX)),
        routing(paths::ANNOTATE, Some(C::ANNOTATE)),
        routing(paths::ISOCHRONE, Some(C::ISOCHRONE)),
        routing(paths::PREPARE, None),
        routing(paths::TRANSIT, Some(C::TRANSIT)),
        routing(paths::TRANSIT_BOARD, Some(C::TRANSIT)),
        routing(paths::TRANSIT_LAST_DEPARTURE, Some(C::TRANSIT)),
        routing(paths::TRANSIT_SOURCES, Some(C::TRANSIT)),
    ];
    assert_eq!(got, want);
    for e in endpoints(&app) {
        assert_eq!(app.admission.kind(e.queue), QueueKind::Routing, "{}", e.path);
        assert_eq!(e.queue, ROUTING);
    }
    // Without the switch, transit isn't mounted.
    let plain: Vec<_> = endpoints(&App::new(security_tests::app().maps[0].g)).into_iter().map(|e| e.path).collect();
    assert!(!plain.iter().any(|p| p.starts_with(paths::TRANSIT)));
    assert_eq!(plain.len(), want.len() - 4);
}

/// An engine-only server answers 404 on places' and geocode's paths, and
/// its health has no `places` or `geocode` block.
#[tokio::test]
async fn an_engine_only_server_has_no_places_or_geocode() {
    let app = security_tests::app();
    let r = router(app.clone());
    for path in [
        paths::PLACES_SEARCH,
        paths::PLACES_CATEGORIES,
        paths::GEOCODE_REVERSE,
        paths::PLACES_AUTOCOMPLETE,
    ] {
        let (s, _, v) = send(&r, post(path, Some("fixture-secret"), Body::from("{}"))).await;
        assert_eq!((s, &v["code"]), (404, &json!("not_found")), "{path}");
    }
    let mut req = Request::get("/v1/health?coverage=0").body(Body::empty()).unwrap();
    req.headers_mut().insert(header::AUTHORIZATION, bearer("fixture-secret").parse().unwrap());
    let (s, _, v) = send(&r, req).await;
    assert_eq!(s, 200);
    assert!(v.get("places").is_none() && v.get("geocode").is_none(), "{v}");
}
