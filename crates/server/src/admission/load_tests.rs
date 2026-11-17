use crate::admission::{run, run_within_limits};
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

/// Monthly limits (#197 T4) do no month work while every limit is null:
/// under load (eight threads, across a midnight and a month's end), the month
/// is looked up only for the plan with a limit, once a request, and the null
/// plans' answers are the same.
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
                    let id = clients::Identity::new(format!("p_{n:016x}"), plan);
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
/// eight threads at once on one portal half, each its own key: the best of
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
                    let id = clients::Identity::new(format!("p_{n:016x}"), plan);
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

/// The figures in docs/measurements, "Monthly limits' cost in the meter":
/// timing, so not run by default. Run it with `cargo test --release
/// --manifest-path engine/Cargo.toml -p sidewinder-server --lib
/// monthly_limits_meter_timing -- --ignored --nocapture`.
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
    assert!(lazy.maps[0].metrics.lock().unwrap().is_empty());
    for profile in ["safer", "direct", "explore", "scofflaw"] {
        let a = cached.metric("bike", profile);
        let b = lazy.metric("bike", profile);
        assert!(a.is_cached());
        assert!(!b.is_cached());
        for de in 0..cached.maps[0].g.n_edges() as u32 * 2 {
            assert_eq!(a.weight(de), b.weight(de));
        }
    }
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
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["code"], "busy");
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
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["code"], "busy");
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
