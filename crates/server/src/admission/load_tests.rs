use crate::admission::{METERED, Metered, ROUTING, run, run_within_limits};
use crate::*;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

fn app(workers: usize) -> Arc<App> {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    let g = G.get_or_init(|| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let extract = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
        Box::leak(Box::new(sidewinder_build::build(extract, None).unwrap().0))
    });
    Arc::new(App::new(g).with_workers(workers))
}

/// The plans the monthly-limit tests compare: one like today's store and
/// free plans (no monthly rule), a tier with a null monthly limit, and a tier
/// with a limit it never reaches.
fn month_plans() -> [clients::Plan; 3] {
    let free = clients::Plan {
        requests_per_second: None,
        burst: None,
        daily_requests: Some(u64::MAX),
        concurrent: Some(4),
        internal: false,
        ..clients::Plan::internal()
    };
    let tier_null = clients::Plan {
        over_monthly: Some(clients::OverMonthly::Refuse),
        ..free.clone()
    };
    let capped = clients::Plan {
        monthly_requests: Some(u64::MAX),
        ..tier_null.clone()
    };
    [free, tier_null, capped]
}

/// Monthly limits do no month work while every limit is null: under load
/// (eight threads, across a midnight and a month's end), the month is looked
/// up only for the plan with a limit, once a request, and the null plans'
/// answers are the same.
#[test]
fn null_monthly_limits_do_no_month_work_under_load() {
    let [free, tier_null, capped] = month_plans();
    let first = 1_796_083_200 - 2; // 2026-11-30 23:59:58 UTC
    for (plan, lookups) in [(&free, 0), (&tier_null, 0), (&capped, 8 * 300)] {
        let meter = usage::Meter::open_at(None, first).unwrap();
        std::thread::scope(|scope| {
            for n in 0..8u64 {
                let (meter, plan) = (&meter, plan.clone());
                scope.spawn(move || {
                    let id = clients::Identity::new(format!("ext_{n:016x}"), plan).with_managed(true);
                    for i in 0..300 {
                        let (ticket, lease) = meter.begin(&id, "/v1/route", crate::admission::QueueKind::Routing, first + i / 100, Instant::now());
                        assert!(lease.is_ok());
                        drop(lease);
                        ticket.answer(200, None);
                    }
                });
            }
        });
        assert_eq!(meter.month_lookups.load(Ordering::Relaxed), lookups);
    }
}

/// Nanoseconds a metered request spends in the meter (`begin`, then `answer`),
/// eight threads at once on the managed shard, each its own key: the best of
/// five rounds of 20,000 a thread.
fn meter_ns(plan: &clients::Plan) -> f64 {
    let (threads, each) = (8u64, 20_000u64);
    let mut best = f64::MAX;
    for _ in 0..5 {
        let meter = usage::Meter::open(None).unwrap();
        let started = Instant::now();
        std::thread::scope(|scope| {
            for n in 0..threads {
                let (meter, plan) = (&meter, plan.clone());
                scope.spawn(move || {
                    let id = clients::Identity::new(format!("ext_{n:016x}"), plan).with_managed(true);
                    let unix = usage::now();
                    for _ in 0..each {
                        let (ticket, lease) = meter.begin(&id, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
                        assert!(lease.is_ok());
                        drop(lease);
                        ticket.answer(200, None);
                    }
                });
            }
        });
        best = best.min(started.elapsed().as_nanos() as f64 / (threads * each) as f64);
    }
    best
}

/// Timing benchmark for monthly-limit overhead in the usage meter. Run with
/// `cargo test --release -p sidewinder-server --lib monthly_limits_meter_timing -- --ignored --nocapture`.
#[test]
#[ignore = "timing: run by hand, release build"]
fn monthly_limits_meter_timing() {
    let [free, tier_null, capped] = month_plans();
    // Interleaved, so a busy machine slows each alike.
    let (mut a, mut b, mut c) = (f64::MAX, f64::MAX, f64::MAX);
    for _ in 0..3 {
        a = a.min(meter_ns(&free));
        b = b.min(meter_ns(&tier_null));
        c = c.min(meter_ns(&capped));
    }
    eprintln!("meter ns per request: store-like {a:.0}, tier with a null month {b:.0}, tier with a month {c:.0}");
}

#[test]
fn lazy_server_skips_warmup_and_keeps_the_same_weights() {
    let cached = app(1);
    let lazy = App::new(cached.maps[0].g).with_lazy_weights();
    lazy.warm();
    assert!(lazy.maps[0].metrics.read().unwrap().is_empty());
    for profile in ["safer", "direct", "explore", "scofflaw"] {
        let a = cached.metric("bike", profile);
        let b = lazy.metric("bike", profile);
        assert!(a.is_cached());
        assert!(!b.is_cached());
        assert!(b.is_paged(), "lazy weights are kept as they're worked out (#274)");
        // Worked out, then kept: the same bits both times.
        for _ in 0..2 {
            for de in 0..cached.maps[0].g.n_edges() as u32 * 2 {
                assert_eq!(a.weight(de).to_bits(), b.weight(de).to_bits());
                assert_eq!(a.seconds(de).to_bits(), b.seconds(de).to_bits());
                let ((aw, as_), (bw, bs)) = (a.weight_and_seconds(de), b.weight_and_seconds(de));
                assert_eq!((aw.to_bits(), as_.to_bits()), (bw.to_bits(), bs.to_bits()));
            }
        }
    }
    assert!(lazy.maps[0].weight_pool().is_some_and(|p| p.pages() > 0));
}

#[test]
fn lazy_maps_share_one_weight_budget() {
    let g = app(1).maps[0].g;
    let both = App::of(Map::new(g).with_region("a").with_lazy_weights()).with_map(Map::new(g).with_region("b").with_lazy_weights());
    let (a, b) = (both.maps[0].weight_pool().unwrap(), both.maps[1].weight_pool().unwrap());
    assert!(Arc::ptr_eq(a, b), "one pool for every lazy map");
    let tuned = both.with_weight_cache_mb(1);
    assert!(Arc::ptr_eq(tuned.maps[0].weight_pool().unwrap(), tuned.maps[1].weight_pool().unwrap()));
    assert_eq!(tuned.maps[0].weight_pool().unwrap().capacity(), 32);
    let off = tuned.with_weight_cache_mb(0);
    assert!(off.maps.iter().all(|m| m.weight_pool().is_none()));
    assert!(!off.metric("bike", "safer").is_paged());
    // A map that keeps cached weights gets no pool.
    assert!(App::new(g).with_weight_cache_mb(64).maps[0].weight_pool().is_none());
}

#[tokio::test]
async fn a_full_server_keeps_health_free_and_does_not_run_expired_work() {
    let app = app(1);
    let held = app.admission.search.clone().acquire_owned().await.unwrap();
    let called = Arc::new(AtomicBool::new(false));
    let marker = called.clone();
    let started = Instant::now();
    let waiting = tokio::spawn(run(app.clone(), "test full queue".into(), move |_, _| {
        marker.store(true, Ordering::SeqCst);
        Ok(json!({}))
    }));
    let health = tokio::time::timeout(
        Duration::from_secs(1),
        router(app.clone()).oneshot(Request::get("/v1/health").body(Body::empty()).unwrap()),
    )
    .await
    .expect("health does not queue behind searches")
    .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let response = tokio::time::timeout(QUEUE_WAIT + Duration::from_secs(2), waiting).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(started.elapsed() >= QUEUE_WAIT);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], "busy");
    assert_eq!(v["reason"], "queue");
    assert_eq!(v["message"], "Routing is busy right now. Try again in a minute.");
    drop(held);
    assert_eq!(run(app, "test recovered queue".into(), |_, _| Ok(json!({}))).await.status(), StatusCode::OK);
    assert!(!called.load(Ordering::SeqCst), "expired work never runs later");
}

#[tokio::test]
async fn cancelling_a_request_does_not_free_its_running_search() {
    let app = app(1);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(run(app.clone(), "test cancellation".into(), move |_, _| {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(json!({}))
    }));
    entered_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    assert!(
        app.admission.search.clone().try_acquire_owned().is_err(),
        "the blocking search still owns its permit"
    );
    release_tx.send(()).unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), app.admission.search.clone().acquire_owned())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
}

#[tokio::test]
async fn bursts_never_run_more_than_the_worker_count() {
    let app = app(4);
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..32 {
        let (active, peak) = (active.clone(), peak.clone());
        tasks.push(tokio::spawn(run(app.clone(), "test burst".into(), move |_, _| {
            let n = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(json!({}))
        })));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().status(), StatusCode::OK);
    }
    assert!(peak.load(Ordering::SeqCst) <= 4);
    assert_eq!(active.load(Ordering::SeqCst), 0);
}

#[test]
fn car_workers_default_to_one_in_six_and_can_be_overridden() {
    assert_eq!(app(12).admission.car.available_permits(), 2);
    assert_eq!(app(1).admission.car.available_permits(), 1);
    let custom = App::new(app(12).maps[0].g).with_workers(12).with_car_workers(3);
    assert_eq!(custom.admission.car.available_permits(), 3);
}

#[tokio::test]
async fn waiting_drives_leave_rider_permits_free_and_share_the_queue_deadline() {
    let app = app(2); // One drive, two general permits.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let first = tokio::spawn(run_within_limits(
        app.clone(),
        "first drive".into(),
        Instant::now(),
        QUEUE_WAIT,
        true,
        move |_, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(json!({}))
        },
    ));
    entered_rx.await.unwrap();
    let called = Arc::new(AtomicBool::new(false));
    let marker = called.clone();
    let second = tokio::spawn(run_within_limits(
        app.clone(),
        "second drive".into(),
        Instant::now(),
        QUEUE_WAIT,
        true,
        move |_, _| {
            marker.store(true, Ordering::SeqCst);
            Ok(json!({}))
        },
    ));
    // Poll the pending drive, then prove a rider can run while it waits.
    tokio::task::yield_now().await;
    assert!(!called.load(Ordering::SeqCst));
    let calm = tokio::time::timeout(
        Duration::from_secs(1),
        router(app.clone()).oneshot(
            Request::post("/v1/route")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"mode":"bike", "profile":"safer", "waypoints":[[-90.259,38.6076],[-90.25,38.6076]]}).to_string(),
                ))
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(calm.unwrap().status(), StatusCode::OK);
    assert!(!called.load(Ordering::SeqCst));
    let expired = run_within_limits(app.clone(), "expired drive".into(), Instant::now(), Duration::from_millis(20), true, |_, _| {
        panic!("expired drive must not run")
    })
    .await;
    assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(expired.into_body(), 4096).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["code"], "busy");
    assert_eq!(v["reason"], "queue");
    release_tx.send(()).unwrap();
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);
    assert!(called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_cancelled_drive_keeps_its_car_permit_until_work_exits() {
    let app = app(2);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(run_within_limits(
        app.clone(),
        "cancelled drive".into(),
        Instant::now(),
        QUEUE_WAIT,
        true,
        move |_, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(json!({}))
        },
    ));
    entered_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    assert!(app.admission.car.clone().try_acquire_owned().is_err());
    release_tx.send(()).unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), app.admission.car.clone().acquire_owned())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
}

#[tokio::test]
async fn a_drive_does_not_get_a_fresh_deadline_after_its_car_permit() {
    let app = app(1);
    let general = app.admission.search.clone().acquire_owned().await.unwrap();
    let car = app.admission.car.clone().acquire_owned().await.unwrap();
    let waiting = tokio::spawn(run_within_limits(
        app.clone(),
        "drive waiting twice".into(),
        Instant::now() - Duration::from_millis(200),
        Duration::from_millis(300),
        true,
        |_, _| panic!("expired drive must not run"),
    ));
    tokio::task::yield_now().await;
    drop(car);
    // Only 100 ms remain, including the wait for the general permit. Resetting
    // the 300 ms allowance after taking the car permit would miss this bound.
    let response = tokio::time::timeout(Duration::from_millis(200), waiting).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(app.admission.car.available_permits(), 1);
    drop(general);
}

fn client_store() -> clients::Store {
    let mut store = clients::Store::defaults();
    for (id, plan, key) in [("client-a", "internal", "fixture-secret"), ("second", "standard", "second-secret")] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, clients::hash(key)).unwrap();
    }
    store
}

fn metered_app(temp: &crate::test_util::Temp, store: &clients::Store) -> Arc<App> {
    store.write(&temp.store()).unwrap();
    Arc::new(
        App::new(crate::test_util::fixture_graph())
            .with_workers(2)
            .with_keys(vec!["fixture-secret".into(), "env-only".into()])
            .with_clients(temp.store())
            .unwrap()
            .with_usage_dir(Some(temp.0.join("usage")))
            .unwrap(),
    )
}

async fn post_json(router: &Router, endpoint: &str, key: &str, body: &str) -> Response {
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;
    let req = Request::post(format!("/v1/{endpoint}"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn concurrency_and_rate_limits_precede_global_admission_and_upload() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use tower::ServiceExt;
    let t = crate::test_util::Temp::new();
    let mut s = client_store();
    s.plans.get_mut("standard").unwrap().concurrent = Some(1);
    let app = metered_app(&t, &s);
    let r = router(app.clone());
    let client = clients::Identity::new("second", s.plans["standard"].clone());
    let (_, held) = app.usage.begin(&client, "/v1/route", QueueKind::Routing, usage::now(), Instant::now());
    let held = held.ok().unwrap();
    // All global admission slots are also held: the client limit must win.
    let global = app.admission.queue(ROUTING).clone().acquire_many_owned(4).await.unwrap();
    let unread = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer second-secret")
        .body(Body::new(crate::test_util::UnreadBody))
        .unwrap();
    let response = r.clone().oneshot(unread).await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    let v: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
    assert_eq!(v["code"], "rate_limited");
    assert_eq!(post_json(&r, "route", "fixture-secret", "{}").await.status(), 503);
    drop(global);
    assert_eq!(
        post_json(&r, "snap", "fixture-secret", r#"{"point":[-90.259,38.6076],"maxDistance":50}"#)
            .await
            .status(),
        200
    );
    drop(held);
    assert_eq!(post_json(&r, "route", "second-secret", "{}").await.status(), 400);
}

#[tokio::test]
async fn meter_records_work_status_rejections_and_no_request_material() {
    let t = crate::test_util::Temp::new();
    let app = metered_app(&t, &client_store());
    let r = router(app.clone());
    let response = post_json(&r, "route", "fixture-secret", r#"{"waypoints":[[-90.259,38.6076],[-90.25,38.6076]]}"#).await;
    assert_eq!(response.status(), 200);
    let _ = post_json(&r, "route", "fixture-secret", "{}").await;
    let _ = post_json(&r, "route", "unknown", "{}").await;
    let global = app.admission.queue(ROUTING).clone().acquire_many_owned(4).await.unwrap();
    assert_eq!(post_json(&r, "route", "fixture-secret", "{}").await.status(), 503);
    drop(global);
    app.usage.flush().unwrap();
    let path = t.0.join("usage").join(format!("{}.json", usage::today()));
    let text = std::fs::read_to_string(path).unwrap();
    for forbidden in [
        "-90.",
        "38.6076",
        "fixture-secret",
        "unknown",
        &clients::hash("fixture-secret"),
        "waypoints",
        "coordinates",
        "sha256",
    ] {
        assert!(!text.contains(forbidden), "usage leaked {forbidden}");
    }
    assert!(!text.contains('.'), "coordinate-like decimal in counts");
    let d = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let c = &d.clients["client-a"]["/v1/route"];
    assert_eq!(c.requests, 3);
    assert_eq!(c.admitted, 2);
    assert_eq!(c.answers["200"], 1);
    assert_eq!(c.answers["5xx"], 1);
    assert_eq!(c.rejections["busy"], 1);
    assert!(c.settled > 0);
    assert_eq!(c.legs, 1);
    assert_eq!(d.clients["_unauthenticated"]["all"].rejections["auth"], 1);
}

#[tokio::test]
async fn cancelled_requests_keep_the_client_slot_until_blocking_work_exits() {
    let t = crate::test_util::Temp::new();
    let mut s = client_store();
    let p = s.plans.get_mut("standard").unwrap();
    p.concurrent = Some(1);
    p.requests_per_second = None;
    p.burst = None;
    let app = metered_app(&t, &s);
    let client = clients::Identity::new("second", s.plans["standard"].clone());
    let (ticket, lease) = app.usage.begin(&client, "/v1/route", QueueKind::Routing, usage::now(), Instant::now());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let work_app = app.clone();
    let handler = tokio::spawn(METERED.scope(
        Metered {
            ticket,
            _lease: lease.ok().unwrap(),
            _hold: Default::default(),
        },
        run(work_app, "route bike/calm 2 items".into(), move |_, control| {
            let _ = control.for_leg();
            let _ = control.settle(0);
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(json!({}))
        }),
    ));
    started_rx.await.unwrap();
    handler.abort();
    let _ = handler.await;
    let r = router(app.clone());
    assert_eq!(post_json(&r, "route", "second-secret", "{}").await.status(), 429);
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.usage.active() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(post_json(&r, "route", "second-secret", "{}").await.status(), 400);
    app.usage.flush().unwrap();
    let d = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let c = &d.clients["second"]["/v1/route"];
    assert_eq!(c.legs, 1);
    assert!(c.settled > 0);
    assert_eq!(c.requests, 3);
    assert!(!c.answers.contains_key("200"), "a disconnected request has no answer");
}

#[tokio::test]
async fn a_cancelled_lookup_keeps_its_queue_place_and_client_slot_until_it_exits() {
    use crate::refs::{LookedUp, Lookup, RefSource};
    use axum::body::to_bytes;
    use std::sync::mpsc::{Receiver, Sender};
    struct Slow {
        started: std::sync::Mutex<Sender<()>>,
        release: std::sync::Mutex<Receiver<()>>,
    }
    impl RefSource for Slow {
        fn uses(&self, _id: &str) -> Option<crate::gates::Capability> {
            None
        }
        fn look_up(&self, ids: &[&str]) -> Result<LookedUp, Problem> {
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Ok(LookedUp {
                found: ids.iter().map(|_| Lookup::Unknown).collect(),
                meta: Default::default(),
                credits: Vec::new(),
            })
        }
    }
    let t = crate::test_util::Temp::new();
    let mut s = client_store();
    let p = s.plans.get_mut("standard").unwrap();
    (p.concurrent, p.requests_per_second, p.burst) = (Some(1), None, None);
    let (started, has_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let app = Arc::into_inner(metered_app(&t, &s)).unwrap().with_ref_source(Arc::new(Slow {
        started: started.into(),
        release: released.into(),
    }));
    let app = Arc::new(app);
    let r = router(app.clone());
    let queue = app.admission.queue(ROUTING).clone();
    let whole = queue.available_permits();
    let body = r#"{"waypoints":[[-90.2432,38.6036],{"ref":"x"}]}"#;
    let wait = |rx: std::sync::mpsc::Receiver<()>| async move {
        tokio::task::spawn_blocking(move || {
            rx.recv().unwrap();
            rx
        })
        .await
        .unwrap()
    };
    let asking = {
        let r = r.clone();
        tokio::spawn(async move { post_json(&r, "route", "second-secret", body).await })
    };
    let has_started = wait(has_started).await;
    asking.abort();
    let _ = asking.await;
    assert_eq!(queue.available_permits(), whole - 1);
    assert_eq!(post_json(&r, "route", "second-secret", "{}").await.status(), 429);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.usage.active() != 0 || queue.available_permits() != whole {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let asking = {
        let r = r.clone();
        tokio::spawn(async move { post_json(&r, "route", "second-secret", body).await })
    };
    let _ = wait(has_started).await;
    assert_eq!(queue.available_permits(), whole - 1);
    release.send(()).unwrap();
    let response = asking.await.unwrap();
    assert_eq!(response.status(), 422);
    let v: Value = serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
    assert_eq!(v["code"], "unknown_ref");
    assert_eq!((app.usage.active(), queue.available_permits()), (0, whole));
}

#[tokio::test]
async fn car_snap_bypasses_car_semaphore() {
    let app = Arc::new(App::new(crate::test_util::fixture_graph()).with_keys(vec!["fixture-secret".into()]));
    let r = router(app.clone());
    let route = post_json(
        &r,
        "route",
        "fixture-secret",
        r#"{"mode":"car","waypoints":[[-90.2432,38.6036],[-90.2432,38.6005]]}"#,
    )
    .await;
    assert_eq!(route.status(), 200);
    let body: Value = serde_json::from_slice(&to_bytes(route.into_body(), MAX_BODY_BYTES).await.unwrap()).unwrap();
    let on_street = &body["geometry"]["coordinates"][0];
    let _held = app
        .admission
        .car
        .clone()
        .acquire_many_owned(app.admission.car.available_permits() as u32)
        .await
        .unwrap();
    let snap = json!({"mode": "car", "point": [on_street[0], on_street[1]], "maxDistance": 50}).to_string();
    let response = post_json(&r, "snap", "fixture-secret", &snap).await;
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn dropping_running_request_cancels_tree_and_releases_worker() {
    use sidewinder_core::search::Tree;
    let app = app(1);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(run(app.clone(), "tree cancellation".into(), move |app, control| {
        let g = app.maps[0].g;
        let m = Metric::lazy(g, Params::builtin("direct", None).unwrap());
        let mut tree = Tree::new(g);
        tree.control = control.clone();
        started_tx.send(()).unwrap();
        loop {
            tree.forward_time(g, &m, &crate::support::at(g, 0, 0.5), 1e9);
            if tree.result() == Err(SearchStopped::Cancelled) {
                break;
            }
        }
        done_tx.send(()).unwrap();
        Err(stopped(SearchStopped::Cancelled))
    }));
    started_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), done_rx)
        .await
        .expect("cancelled tree finishes promptly")
        .unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), app.admission.search.clone().acquire_owned())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
}

#[tokio::test]
async fn transit_board_respects_routing_queue_cap() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use tower::ServiceExt;
    let t = crate::test_util::Temp::new();
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
    let tables = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures.join("transit"),
        crate::test_util::fixture_graph(),
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    let tt_path = t.0.join("fixture.transit");
    tables.write(&tt_path).unwrap();
    let map = Map::new(crate::test_util::fixture_graph()).with_transit(Transit::load(&tt_path, crate::test_util::fixture_graph()).unwrap());
    let app = Arc::new(App::of(map).with_transit().with_workers(1).with_keys(vec!["fixture-secret".into()]));
    let _full = app.hold_queue_for_test(ROUTING).await;
    let res = router(app)
        .oneshot(
            Request::get("/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00")
                .header(header::AUTHORIZATION, "Bearer fixture-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(v["code"], "busy");
    assert_eq!(v["reason"], "queue");
}
