//! Clients, limits and persistence through the same router used in production.
use super::*;
use crate::admission::{METERED, Metered, identity, run};
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, header};
use clients::{Identity, Plan, Registry, Store, hash};
use sidewinder_core::graph;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("sidewinder-clients-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(super) fn store(&self) -> PathBuf {
        self.0.join("clients.json")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn store() -> Store {
    let mut store = Store::defaults();
    for (id, plan, key) in [("client-a", "internal", "fixture-secret"), ("second", "standard", "second-secret")] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, hash(key)).unwrap();
    }
    store
}
fn app(temp: &Temp, store: &Store) -> Arc<App> {
    store.write(&temp.store()).unwrap();
    let base = security_tests::app();
    Arc::new(
        App::new(base.maps[0].g)
            .with_workers(2)
            .with_keys(vec!["fixture-secret".into(), "env-only".into()])
            .with_clients(temp.store())
            .unwrap()
            .with_usage_dir(Some(temp.0.join("usage")))
            .unwrap(),
    )
}
async fn request(router: &Router, endpoint: &str, key: &str, body: &str) -> Response {
    let req = Request::post(format!("/v1/{endpoint}"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router.clone().oneshot(req).await.unwrap()
}
async fn value(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY_BYTES * 4).await.unwrap()).unwrap()
}

#[test]
fn strict_store_validation_and_safe_errors() {
    let t = Temp::new();
    let good = serde_json::to_value(store()).unwrap();
    let mut invalid = vec![];
    for path in ["root", "plan", "client", "key"] {
        let mut v = good.clone();
        let object = match path {
            "root" => &mut v,
            "plan" => &mut v["plans"]["standard"],
            "client" => &mut v["clients"][0],
            _ => &mut v["clients"][0]["keys"][0],
        };
        object["unexpected"] = json!("sensitive-test-marker");
        invalid.push(v);
    }
    let mut v = good.clone();
    v["clients"][1]["id"] = v["clients"][0]["id"].clone();
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][1]["keys"][0]["sha256"] = v["clients"][0]["keys"][0]["sha256"].clone();
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["plan"] = json!("missing");
    invalid.push(v);
    let mut v = good.clone();
    v["plans"]["trial"].as_object_mut().unwrap().remove("burst");
    invalid.push(v);
    let mut v = good.clone();
    v["plans"]["trial"]["burst"] = Value::Null;
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["keys"][0]["created"] = json!("2026-02-30");
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["keys"][0]["sha256"] = json!("sensitive-test-marker");
    invalid.push(v);
    let mut v = good.clone();
    v["version"] = json!(2);
    invalid.push(v);
    for v in invalid {
        std::fs::write(t.store(), serde_json::to_vec(&v).unwrap()).unwrap();
        let error = Store::read(&t.store()).err().expect("invalid store accepted").to_string();
        assert!(!error.contains("sensitive-test-marker"));
        assert!(Registry::open(t.store()).is_err());
    }
    std::fs::write(t.store(), b"{").unwrap();
    assert!(Store::read(&t.store()).is_err());
    store().write(&t.store()).unwrap();
    assert!(Store::read(&t.store()).is_ok());
}

#[test]
fn reload_atomic_replacement_bad_file_and_revocation() {
    let t = Temp::new();
    let mut s = store();
    s.write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    assert!(!registry.reload().unwrap());
    std::fs::write(t.store(), b"{bad").unwrap();
    assert!(registry.reload().is_err());
    assert_eq!(registry.lookup(&hash("fixture-secret")).unwrap().unwrap().id, "client-a");
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    assert!(registry.lookup(&hash("fixture-secret")).unwrap().is_none());
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err());
    assert!(registry.lookup(&hash("second-secret")).unwrap().is_some());
}

#[tokio::test]
async fn migration_auth_bodies_and_health_plan_visibility() {
    let t = Temp::new();
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    assert!(app.client_keys.kept() == 0, "store mode must retain only hashes");
    for (key, id) in [("fixture-secret", "client-a"), ("env-only", "env"), ("second-secret", "second")] {
        let headers = HeaderMap::from_iter([(header::AUTHORIZATION, format!("Bearer {key}").parse().unwrap())]);
        assert_eq!(identity(&app, &headers).unwrap().id, id);
    }
    for (key, internal) in [("fixture-secret", true), ("env-only", true), ("second-secret", false), ("unknown", false)] {
        let req = Request::get("/v1/health?coverage=0")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let v = value(router.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(v["maps"][0].get("junctions").is_some(), internal);
        assert_eq!(v.get("clientStore").is_some(), internal);
        if internal {
            assert_eq!(v["clientStore"], "current");
        }
    }
    let unknown = request(&router, "route", "unknown", "{}").await;
    assert_eq!(unknown.status(), 401);
    let unknown = value(unknown).await;
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    app.clients().unwrap().reload().unwrap();
    let revoked = request(&router, "route", "fixture-secret", "{}").await;
    assert_eq!(revoked.status(), 401);
    assert_eq!(value(revoked).await, unknown);
    let req = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer env-only")
        .header(header::AUTHORIZATION, "Bearer second-secret")
        .body(Body::empty())
        .unwrap();
    let duplicate = router.oneshot(req).await.unwrap();
    assert_eq!(duplicate.status(), 401);
    assert_eq!(value(duplicate).await, unknown);
    app.usage.flush().unwrap();
    let d = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    assert_eq!(d.clients.len(), 1, "health GETs do not count");
    assert_eq!(d.clients["_unauthenticated"]["all"].requests, 3);
}

#[tokio::test]
async fn background_reload_revokes_without_restarting_router() {
    let t = Temp::new();
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    let (reload, flush) = maintenance(app);
    // Let the immediate tick see the original file, then exercise the next tick.
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if request(&router, "route", "fixture-secret", "{}").await.status() == 401 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    reload.abort();
    flush.abort();
}

fn identity_for(plan: Plan) -> Identity {
    Identity::new("second", plan)
}
#[test]
fn token_bucket_clock_refill_and_plan_updates() {
    let meter = usage::Meter::open(None).unwrap();
    let at = Instant::now();
    let mut client = identity_for(Plan {
        requests_per_second: Some(2),
        burst: Some(2),
        ..Plan::internal()
    });
    for _ in 0..2 {
        assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_ok());
    }
    let limited = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.err().unwrap();
    assert_eq!(limited.seconds, 1);
    assert!(
        meter
            .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(499))
            .1
            .is_err()
    );
    assert!(
        meter
            .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(500))
            .1
            .is_ok()
    );
    assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_err());
    assert!(
        meter
            .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(600))
            .1
            .is_err(),
        "out-of-order arrivals must not refill twice"
    );
    client.plan.requests_per_second = None;
    client.plan.burst = None;
    assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_ok());
}

#[test]
fn daily_quota_persists_and_rolls_over_at_utc_midnight() {
    let t = Temp::new();
    let unix = 1_700_006_399;
    let midnight = unix / 86400 * 86400 + 86400;
    let client = identity_for(Plan {
        daily_requests: Some(1),
        ..Plan::internal()
    });
    let at = Instant::now();
    let meter = usage::Meter::open_at(Some(t.0.clone()), unix).unwrap();
    let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
    assert!(lease.is_ok());
    drop(lease);
    ticket.answer(200, None);
    ticket.work(2, 1234, 10);
    meter.flush().unwrap();
    drop(meter);
    let meter = usage::Meter::open_at(Some(t.0.clone()), unix).unwrap();
    let (reject, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
    assert_eq!(lease.err().unwrap().seconds, midnight - unix);
    reject.answer(429, Some("rate_limited"));
    assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight, at).1.is_ok());
    // Work finishing after midnight stays with its request's UTC day.
    // A fresh request at midnight starts the new day.
    meter.flush().unwrap();
    let old = usage::Daily::read(&t.0, &usage::day(unix)).unwrap();
    let new = usage::Daily::read(&t.0, &usage::day(midnight)).unwrap();
    assert_eq!(old.clients["second"]["route"].requests, 2);
    assert_eq!(new.clients["second"]["route"].requests, 1);
    assert_eq!(old.clients["second"]["route"].settled, 1234);
    assert_eq!(std::fs::metadata(t.0.join(format!("{}.json", usage::day(unix)))).unwrap().mode() & 0o777, 0o644);
}

#[tokio::test]
async fn concurrency_and_rate_limits_precede_global_admission_and_upload() {
    let t = Temp::new();
    let mut s = store();
    s.plans.get_mut("standard").unwrap().concurrent = Some(1);
    let app = app(&t, &s);
    let router = router(app.clone());
    let client = identity_for(s.plans["standard"].clone());
    let (_, held) = app
        .usage
        .begin(&client, "/v1/route", crate::admission::QueueKind::Routing, usage::now(), Instant::now());
    let held = held.ok().unwrap();
    // All global admission slots are also held: the client limit must win.
    let global = app.admission.queue(crate::admission::ROUTING).clone().acquire_many_owned(4).await.unwrap();
    let unread = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer second-secret")
        .body(Body::new(security_tests::UnreadBody))
        .unwrap();
    let response = router.clone().oneshot(unread).await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    assert_eq!(value(response).await["code"], "rate_limited");
    assert_eq!(request(&router, "route", "fixture-secret", "{}").await.status(), 503);
    drop(global);
    assert_eq!(
        request(&router, "snap", "fixture-secret", r#"{"point":[-90.259,38.6076],"maxDistance":50}"#)
            .await
            .status(),
        200
    );
    drop(held);
    assert_eq!(request(&router, "route", "second-secret", "{}").await.status(), 400);
}

#[tokio::test]
async fn token_and_daily_retry_after_headers() {
    let t = Temp::new();
    let mut s = store();
    let p = s.plans.get_mut("standard").unwrap();
    p.requests_per_second = Some(1);
    p.burst = Some(1);
    let app = app(&t, &s);
    let router = router(app.clone());
    let _ = request(&router, "route", "second-secret", "{}").await;
    let response = request(&router, "route", "second-secret", "{}").await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    s.plans.get_mut("standard").unwrap().daily_requests = Some(0);
    s.write(&t.store()).unwrap();
    app.clients().unwrap().reload().unwrap();
    let before = usage::now();
    let response = request(&router, "route", "second-secret", "{}").await;
    let after = usage::now();
    assert_eq!(response.status(), 429);
    let retry: u64 = response.headers()[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!(retry == 86400 - before % 86400 || retry == 86400 - after % 86400);
}

#[tokio::test]
async fn meter_records_work_status_rejections_and_no_request_material() {
    let t = Temp::new();
    let app = app(&t, &store());
    let router = router(app.clone());
    let response = request(&router, "route", "fixture-secret", r#"{"waypoints":[[-90.259,38.6076],[-90.25,38.6076]]}"#).await;
    assert_eq!(response.status(), 200);
    let _ = request(&router, "route", "fixture-secret", "{}").await;
    let _ = request(&router, "route", "unknown", "{}").await;
    let global = app.admission.queue(crate::admission::ROUTING).clone().acquire_many_owned(4).await.unwrap();
    assert_eq!(request(&router, "route", "fixture-secret", "{}").await.status(), 503);
    drop(global);
    app.usage.flush().unwrap();
    let path = t.0.join("usage").join(format!("{}.json", usage::today()));
    let text = std::fs::read_to_string(path).unwrap();
    // Grep the serialized artifact, not just the in-memory aggregate schema.
    for forbidden in [
        "-90.",
        "38.6076",
        "fixture-secret",
        "unknown",
        &hash("fixture-secret"),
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

#[test]
fn key_generation_atomic_modes_and_private_listing() {
    let t = Temp::new();
    let mut s = store();
    s.write(&t.store()).unwrap();
    let before = std::fs::metadata(t.store()).unwrap();
    assert_eq!(before.mode() & 0o777, 0o640);
    std::fs::set_permissions(t.store(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let key = clients::new_key().unwrap();
    assert_eq!(key.len(), 46);
    assert!(key.starts_with("sw_"));
    assert!(key[3..].bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)));
    s.add_hash("second", hash(&key)).unwrap();
    s.write(&t.store()).unwrap();
    let after = std::fs::metadata(t.store()).unwrap();
    assert_ne!(before.ino(), after.ino());
    assert_eq!(after.uid(), before.uid());
    assert_eq!(after.gid(), before.gid());
    assert_eq!(after.mode() & 0o777, 0o600);
    assert!(!s.listing().contains(&key));
    assert!(!s.listing().contains(&hash(&key)));
}

#[tokio::test]
async fn bench_answers_identical_with_internal_store() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let path = root.join("data/graphs/missouri.byway");
    if !path.exists() {
        eprintln!("skip client bench parity: Missouri graph unavailable");
        return;
    }
    if !root.join("bench/bike_trips_holdout.json").exists() {
        eprintln!("skip client bench parity: no bench/ (#113, R2)");
        return;
    }
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let t = Temp::new();
    store().write(&t.store()).unwrap();
    let legacy = router(Arc::new(App::new(g).with_lazy_weights().with_keys(vec!["fixture-secret".into()])));
    let stored = router(Arc::new(
        App::new(g)
            .with_lazy_weights()
            .with_keys(vec!["fixture-secret".into()])
            .with_clients(t.store())
            .unwrap(),
    ));
    let mut count = 0;
    for name in ["bike_trips.json", "bike_trips_holdout.json"] {
        let trips: std::collections::BTreeMap<String, Value> = serde_json::from_slice(&std::fs::read(root.join("bench").join(name)).unwrap()).unwrap();
        for (name, points) in trips.into_iter().filter(|(name, _)| !name.contains(':')) {
            let body = json!({"waypoints":points,"profile":"safer"}).to_string();
            let a = request(&legacy, "route", "fixture-secret", &body).await;
            let b = request(&stored, "route", "fixture-secret", &body).await;
            assert_eq!(a.status(), 200, "{name}");
            assert_eq!(a.status(), b.status());
            // Replace just the numeric engine.ms bytes; retain field order,
            // whitespace, number spellings and every other byte of the body.
            async fn without_time(response: Response) -> Vec<u8> {
                let mut text = String::from_utf8(to_bytes(response.into_body(), MAX_BODY_BYTES * 4).await.unwrap().to_vec()).unwrap();
                let engine = text.find("\"meta\":{").unwrap();
                let start = engine + text[engine..].find("\"ms\":").unwrap() + 5;
                let end = start + text[start..].find([',', '}']).unwrap();
                text.replace_range(start..end, "0");
                text.into_bytes()
            }
            assert_eq!(without_time(a).await, without_time(b).await, "{name}");
            count += 1;
        }
    }
    eprintln!("client store parity: {count} bench/holdout route answers byte-identical (engine.ms excluded)");
}

#[tokio::test]
async fn cancelled_requests_keep_the_client_slot_until_blocking_work_exits() {
    let t = Temp::new();
    let mut s = store();
    let p = s.plans.get_mut("standard").unwrap();
    p.concurrent = Some(1);
    p.requests_per_second = None;
    p.burst = None;
    let app = app(&t, &s);
    let client = identity_for(s.plans["standard"].clone());
    let (ticket, lease) = app
        .usage
        .begin(&client, "/v1/route", crate::admission::QueueKind::Routing, usage::now(), Instant::now());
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
    let router = router(app.clone());
    assert_eq!(request(&router, "route", "second-secret", "{}").await.status(), 429);
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.usage.active() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(request(&router, "route", "second-secret", "{}").await.status(), 400);
    app.usage.flush().unwrap();
    let d = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    let c = &d.clients["second"]["/v1/route"];
    assert_eq!(c.legs, 1);
    assert!(c.settled > 0);
    assert_eq!(c.requests, 3);
    assert!(!c.answers.contains_key("200"), "a disconnected request has no answer");
}

/// A route's stops being looked up hold its queue place and its key's lease
/// when its client goes away, and give both back when the lookup ends; a
/// request that stays gets its place back for its search.
#[tokio::test]
async fn a_cancelled_lookup_keeps_its_queue_place_and_client_slot_until_it_exits() {
    use crate::refs::{LookedUp, Lookup, RefSource};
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
    let t = Temp::new();
    let mut s = store();
    let p = s.plans.get_mut("standard").unwrap();
    (p.concurrent, p.requests_per_second, p.burst) = (Some(1), None, None);
    let (started, has_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let app = Arc::into_inner(app(&t, &s)).unwrap().with_ref_source(Arc::new(Slow {
        started: started.into(),
        release: released.into(),
    }));
    let app = Arc::new(app);
    let router = router(app.clone());
    let queue = app.admission.queue(crate::admission::ROUTING).clone();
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
        let router = router.clone();
        tokio::spawn(async move { request(&router, "route", "second-secret", body).await })
    };
    let has_started = wait(has_started).await;
    asking.abort();
    let _ = asking.await;
    // The client has gone; the lookup runs on, its place and its slot held.
    assert_eq!(queue.available_permits(), whole - 1);
    assert_eq!(request(&router, "route", "second-secret", "{}").await.status(), 429);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.usage.active() != 0 || queue.available_permits() != whole {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // One that stays: answered, and its place given back.
    let asking = {
        let router = router.clone();
        tokio::spawn(async move { request(&router, "route", "second-secret", body).await })
    };
    let _ = wait(has_started).await;
    assert_eq!(queue.available_permits(), whole - 1);
    release.send(()).unwrap();
    let response = asking.await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(value(response).await["code"], "unknown_ref");
    assert_eq!((app.usage.active(), queue.available_permits()), (0, whole));
}

#[test]
fn late_work_is_charged_to_arrival_day_and_failed_flush_retries() {
    let t = Temp::new();
    let client = identity_for(Plan::internal());
    let midnight = 1_700_006_400 / 86400 * 86400;
    let at = Instant::now();
    let meter = usage::Meter::open_at(Some(t.0.clone()), midnight - 1).unwrap();
    let (old, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight - 1, at);
    drop(lease);
    let (new, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight, at);
    drop(lease);
    old.work(2, 100, 2);
    old.answer(200, None);
    new.work(1, 10, 1);
    new.answer(500, Some("fault"));
    let old_path = t.0.join(format!("{}.json", usage::day(midnight - 1)));
    std::fs::create_dir(&old_path).unwrap();
    assert!(meter.flush().is_err());
    std::fs::remove_dir(old_path).unwrap();
    meter.flush().unwrap();
    assert_eq!(
        usage::Daily::read(&t.0, &usage::day(midnight - 1)).unwrap().clients["second"]["route"].settled,
        100
    );
    assert_eq!(usage::Daily::read(&t.0, &usage::day(midnight)).unwrap().clients["second"]["route"].settled, 10);
    let bad = t.0.join(format!("{}.json", usage::day(midnight)));
    std::fs::write(bad, b"{bad").unwrap();
    assert!(usage::Meter::open_at(Some(t.0.clone()), midnight).is_ok());
}

#[tokio::test]
async fn environment_keys_follow_the_reloaded_internal_plan() {
    let t = Temp::new();
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    assert_eq!(request(&router, "route", "env-only", "{}").await.status(), 400);
    s.plans.get_mut("internal").unwrap().daily_requests = Some(1);
    s.write(&t.store()).unwrap();
    app.clients().unwrap().reload().unwrap();
    let response = request(&router, "route", "env-only", "{}").await;
    assert_eq!(response.status(), 429);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    s.plans.remove("internal");
    assert!(s.validate().is_err());
}

#[test]
fn unreadable_usage_days_fail_open_at_startup_and_midnight() {
    let unix = 1_700_006_399;
    let midnight = unix / 86400 * 86400 + 86400;
    for startup in [true, false] {
        for bad in ["json", "version", "day", "directory", "permissions"] {
            let t = Temp::new();
            let when = if startup { unix } else { midnight };
            let day = usage::day(when);
            let path = t.0.join(format!("{day}.json"));
            let meter = (!startup).then(|| usage::Meter::open_at(Some(t.0.clone()), unix).unwrap());
            match bad {
                "json" => std::fs::write(&path, b"{bad").unwrap(),
                "version" => std::fs::write(&path, json!({"version":2,"day":day,"clients":{}}).to_string()).unwrap(),
                "day" => std::fs::write(&path, r#"{"version":1,"day":"1970-01-01","clients":{}}"#).unwrap(),
                "directory" => std::fs::create_dir(&path).unwrap(),
                _ => {
                    // Root can read mode 000; other cases still cover read errors.
                    if unsafe { libc::geteuid() } == 0 {
                        continue;
                    }
                    std::fs::write(&path, json!({"version":1,"day":day,"clients":{}}).to_string()).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
                }
            }
            let meter = meter.unwrap_or_else(|| usage::Meter::open_at(Some(t.0.clone()), when).unwrap());
            let (ticket, lease) = meter.begin(
                &identity_for(Plan::internal()),
                "route",
                crate::admission::QueueKind::Routing,
                when,
                Instant::now(),
            );
            assert!(lease.is_ok());
            ticket.answer(200, None);
            assert!(!path.exists(), "{bad}, startup={startup}");
            let quarantined = std::fs::read_dir(&t.0)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with(&format!("{day}.json.bad-")))
                .count();
            assert_eq!(quarantined, 1);
            meter.flush().unwrap();
            let c = usage::Daily::read(&t.0, &day).unwrap();
            assert_eq!(c.clients["second"]["route"].requests, 1);
        }
    }
}

#[tokio::test]
async fn unavailable_usage_directory_does_not_stop_requests_or_shutdown() {
    let t = Temp::new();
    let path = t.0.join("not-a-directory");
    std::fs::write(&path, b"blocked").unwrap();
    let base = security_tests::app();
    let app = Arc::new(
        App::new(base.maps[0].g)
            .with_keys(vec!["fixture-secret".into()])
            .with_usage_dir(Some(path))
            .unwrap(),
    );
    assert_eq!(request(&router(app.clone()), "route", "fixture-secret", "{}").await.status(), 400);
    assert!(app.usage.flush().is_err());
    drain_usage(&app.usage, Duration::from_millis(20)).await;
}

#[test]
fn rejected_attempts_leave_daily_quota_and_legacy_daily_files_load() {
    let t = Temp::new();
    let unix = usage::now();
    let at = Instant::now();
    let meter = usage::Meter::open(Some(t.0.clone())).unwrap();
    let client = identity_for(Plan {
        daily_requests: Some(3),
        requests_per_second: Some(1),
        burst: Some(1),
        ..Plan::internal()
    });
    let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
    assert!(lease.is_ok());
    drop(lease);
    ticket.answer(200, None);
    for _ in 0..1000 {
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
        assert!(lease.is_err());
        ticket.answer(429, Some("rate_limited"));
    }
    for seconds in 1..=2 {
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at + Duration::from_secs(seconds));
        assert!(lease.is_ok(), "rate hammer must leave remaining daily quota");
        drop(lease);
        ticket.answer(200, None);
    }
    assert!(
        meter
            .begin(&client, "route", crate::admission::QueueKind::Routing, unix, at + Duration::from_secs(3))
            .1
            .is_err()
    );
    meter.flush().unwrap();
    let file = t.0.join(format!("{}.json", usage::day(unix)));
    let mut d: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(d["version"], 1);
    assert_eq!(d["clients"]["second"]["route"]["requests"], 1004);
    assert_eq!(d["clients"]["second"]["route"]["admitted"], 3);
    d["clients"]["second"]["route"].as_object_mut().unwrap().remove("admitted");
    std::fs::write(file, d.to_string()).unwrap();
    let old = usage::Daily::read(&t.0, &usage::day(unix)).unwrap();
    assert_eq!(old.clients["second"]["route"].admitted, 0);
}

#[test]
fn all_rejected_admissions_refund_daily_quota() {
    let meter = usage::Meter::open(None).unwrap();
    let client = identity_for(Plan {
        daily_requests: Some(1),
        ..Plan::internal()
    });
    for (status, code) in [(429, None), (429, Some("anything")), (503, Some("busy"))] {
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now());
        assert!(lease.is_ok());
        drop(lease);
        ticket.answer(status, code);
    }
    let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now());
    assert!(lease.is_ok());
    drop(lease);
    ticket.answer(503, Some("fault"));
    assert!(
        meter
            .begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now())
            .1
            .is_err()
    );
}

#[test]
fn server_never_writes_client_files_and_falls_back_only_when_valid() {
    let t = Temp::new();
    let backup = t.0.join("clients.last-good.json");
    let mut s = store();
    s.write(&t.store()).unwrap();
    let original = std::fs::metadata(t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    assert!(!registry.last_good());
    assert!(!backup.exists(), "startup must not create a backup");
    assert_eq!(std::fs::metadata(t.store()).unwrap().ino(), original.ino());
    s.write_last_good(&t.store()).unwrap(); // Simulate the admin CLI.
    let saved = std::fs::read(&backup).unwrap();
    let saved_inode = std::fs::metadata(&backup).unwrap().ino();
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    registry.reload().unwrap();
    assert_eq!(std::fs::read(&backup).unwrap(), saved, "reload must not rewrite the backup");
    assert_eq!(std::fs::metadata(&backup).unwrap().ino(), saved_inode);
    assert!(registry.lookup(&hash("fixture-secret")).unwrap().is_none());
    s.write_last_good(&t.store()).unwrap(); // Admin persists the revocation.
    let saved = std::fs::read(&backup).unwrap();
    for missing in [false, true] {
        if missing {
            std::fs::remove_file(t.store()).unwrap();
        } else {
            std::fs::write(t.store(), b"{bad").unwrap();
        }
        let recovered = Registry::open(t.store()).unwrap();
        assert!(recovered.last_good());
        assert!(recovered.lookup(&hash("fixture-secret")).unwrap().is_none());
        assert!(recovered.lookup(&hash("second-secret")).unwrap().is_some());
        assert_eq!(std::fs::read(&backup).unwrap(), saved);
        assert_eq!(t.store().exists(), !missing, "fallback must not repair the store");
    }
    std::fs::write(&backup, b"{bad").unwrap();
    assert!(Registry::open(t.store()).is_err());
    std::fs::remove_file(&backup).unwrap();
    assert!(Registry::open(t.store()).is_err());
    // An unwritable backup never prevents use of a valid current store.
    std::fs::create_dir(&backup).unwrap();
    s.write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    s.add_hash("second", hash("another-test-key")).unwrap();
    s.write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    assert!(registry.lookup(&hash("another-test-key")).unwrap().is_some());
}

#[test]
fn reload_reports_each_failure_state_once_and_recovers() {
    let t = Temp::new();
    store().write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    for content in ["{bad", "{different bad"] {
        std::fs::write(t.store(), content).unwrap();
        assert!(registry.reload().is_err());
        for _ in 0..10 {
            assert!(!registry.reload().unwrap());
        }
    }
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err());
    assert!(!registry.reload().unwrap());
    store().write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err(), "recovery resets the failure state");
}

#[tokio::test]
async fn health_reports_last_good_only_internally_until_current_store_recovers() {
    let t = Temp::new();
    store().write_last_good(&t.store()).unwrap();
    std::fs::write(t.store(), b"{bad").unwrap();
    let base = security_tests::app();
    let app = Arc::new(
        App::new(base.maps[0].g)
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap()
            .with_clients(t.store())
            .unwrap(),
    );
    let router = router(app.clone());
    for (key, expected) in [("fixture-secret", Some("last-good")), ("second-secret", None)] {
        let req = Request::get("/v1/health?coverage=0")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let v = value(router.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(v.get("clientStore").and_then(Value::as_str), expected);
    }
    assert_eq!(request(&router, "route", "fixture-secret", "{}").await.status(), 400);
    store().write(&t.store()).unwrap();
    assert!(app.clients().unwrap().reload().unwrap());
    let req = Request::get("/v1/health?coverage=0")
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(value(router.oneshot(req).await.unwrap()).await["clientStore"], "current");
}

#[tokio::test]
async fn shutdown_drain_has_a_deadline_and_still_flushes() {
    let t = Temp::new();
    let meter = usage::Meter::open(Some(t.0.clone())).unwrap();
    let (ticket, lease) = meter.begin(
        &identity_for(Plan::internal()),
        "route",
        crate::admission::QueueKind::Routing,
        usage::now(),
        Instant::now(),
    );
    ticket.work(1, 3, 2);
    assert_eq!(meter.active(), 1);
    tokio::time::timeout(Duration::from_secs(1), drain_usage(&meter, Duration::from_millis(40)))
        .await
        .unwrap();
    assert_eq!(meter.active(), 1, "deadline must not require the worker to finish");
    assert_eq!(usage::Daily::read(&t.0, &usage::today()).unwrap().clients["second"]["route"].settled, 3);
    drop(lease);
    tokio::time::timeout(Duration::from_millis(100), drain_usage(&meter, Duration::from_secs(10)))
        .await
        .unwrap();
}

// The constructor is shared after all identity paths and before GET dispatch.
// (That a portal key is Public is pinned in external key providers.)
#[tokio::test]
async fn access_is_required_and_follows_each_identity_and_plan_reload() {
    use axum::Extension;
    use axum::http::StatusCode;
    use clients::Access;
    async fn access(Extension(grant): Extension<crate::gates::Grant>) -> &'static str {
        match grant.access {
            Access::Public => "public",
            Access::Internal => "internal",
        }
    }
    async fn read(r: &Router, key: &str) -> (StatusCode, String) {
        let response = r
            .clone()
            .oneshot(
                Request::get("/access")
                    .header(header::AUTHORIZATION, format!("Bearer {key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        (
            response.status(),
            String::from_utf8(to_bytes(response.into_body(), MAX_BODY_BYTES).await.unwrap().to_vec()).unwrap(),
        )
    }
    fn probe(app: Arc<App>) -> Router {
        Router::new()
            .route("/access", get(access))
            .route_layer(middleware::from_fn_with_state(
                crate::admission::Keyed {
                    app: app.clone(),
                    endpoints: Arc::new([("/access", crate::Endpoint::new("/access", crate::admission::ROUTING))].into_iter().collect()),
                },
                crate::admission::require_key,
            ))
            .with_state(app)
    }
    let t = Temp::new();
    let mut s = Store::defaults();
    s.add("client-a".into(), "Client A".into(), "internal".into()).unwrap();
    s.add_hash("client-a", hash("store-key")).unwrap();
    s.add("public".into(), "Public".into(), "standard".into()).unwrap();
    s.add_hash("public", hash("public-key")).unwrap();
    s.write(&t.store()).unwrap();
    let app = Arc::new(
        App::new(security_tests::app().maps[0].g)
            .with_keys(vec!["env-key".into()])
            .with_clients(t.store())
            .unwrap(),
    );
    let r = probe(app.clone());
    for (key, expected) in [("env-key", "internal"), ("store-key", "internal"), ("public-key", "public")] {
        assert_eq!(read(&r, key).await, (StatusCode::OK, expected.into()));
    }
    // A plan reload keeps a store key's access as its plan says.
    s.plans.get_mut("standard").unwrap().burst = Some(9);
    s.write(&t.store()).unwrap();
    app.clients().unwrap().reload().unwrap();
    assert_eq!(read(&r, "public-key").await, (StatusCode::OK, "public".into()));
    // An account's id is Public, whatever its plan says.
    let forged = clients::Identity::new("p_0123456789abcdef", clients::Plan::internal());
    assert_eq!(Access::new(Some(&forged)), Access::Public);
    for key in ["env-key", "store-key"] {
        assert_eq!(read(&r, key).await, (StatusCode::OK, "internal".into()));
    }
    let legacy = Arc::new(App::new(app.maps[0].g).with_keys(vec!["legacy-key".into()]));
    assert_eq!(read(&probe(legacy), "legacy-key").await, (StatusCode::OK, "internal".into()));
    let dev = Arc::new(App::new(app.maps[0].g));
    assert_eq!(read(&probe(dev.clone()), "").await, (StatusCode::OK, "internal".into()));
    // Real transit handlers must not silently fall back to internal access.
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
