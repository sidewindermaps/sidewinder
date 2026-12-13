//! On-demand customization: the queue keeps one entry per key; a shutdown
//! stops a customization and its file is never served; a new map drops the
//! old one's files; the cache evicts the least recently used; the disk is
//! never taken below what's kept free; prepare checks its fields and answers
//! `own` for a key already made; and with every region off, nothing changes.
use crate::support::at;
use crate::town::{town, write_pool};
use crate::*;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::http::header;
use customizer::{Runner, Settings};
use sidewinder_core::search::SearchControl;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use tower::ServiceExt;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sidewinder-customizer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const POOL: &[&str] = &["safer", "direct", "explore", "walk-direct", "bike-blank"];

/// The town with its pool, served with the customizer keeping `files`
/// (none when 0), its cache under `dir`, keeping `keep_free` bytes free.
fn served(dir: &Path, files: usize, keep_free: u64) -> Arc<App> {
    served_with(dir, files, keep_free, usize::MAX, false)
}

/// `served`, with at most `per_hour` new customizations an hour, and with
/// `keyed` the keys `internal-secret` (an internal plan) and
/// `standard-secret` (not). Files used lately may be evicted (tests set
/// `IN_USE` themselves).
fn served_with(dir: &Path, files: usize, keep_free: u64, per_hour: usize, keyed: bool) -> Arc<App> {
    let g = town();
    let pool = write_pool(g, &dir.join("map"), POOL);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [(region, files)].into_iter().collect(),
        keep_free,
        threads: 2,
        per_hour,
        lock_file: None,
        memory_margin: 0,
        after_settled: customizer::AFTER_SETTLED,
    };
    let mut app = App::of(map);
    if keyed {
        let mut store = clients::Store::defaults();
        for (id, plan, key) in [("client-a", "internal", "internal-secret"), ("second", "standard", "standard-secret")] {
            store.add(id.into(), id.into(), plan.into()).unwrap();
            store.add_hash(id, clients::hash(key)).unwrap();
        }
        let path = dir.join("clients.json");
        store.write(&path).unwrap();
        app = app.with_keys(vec!["internal-secret".into()]).with_clients(path).unwrap();
    }
    let app = app.with_customizer(&settings).unwrap();
    if let Some(cache) = &app.maps[0].cache {
        cache.set_in_use(Duration::ZERO);
    }
    Arc::new(app)
}

fn custom(prefs: Value) -> Params {
    sidewinder_core::preferences::resolve("bike", Some("safer"), Some(&prefs), Default::default())
        .unwrap()
        .params
}

/// Parks and vibrant both at 5: no pool profile bounds it within λ 3.
fn wide() -> Params {
    custom(json!({"parks": 5, "vibrant": 5}))
}

fn key(app: &App, p: &Params) -> String {
    profiles::weights_key(app.maps[0].g, p)
}

fn runner(app: &App) -> &Arc<Runner> {
    app.customizer.as_ref().expect("a customizer")
}

fn cache(app: &App) -> &Arc<customizer::Cache> {
    app.maps[0].cache.as_ref().expect("a cache")
}

/// Waits until nothing is queued or running.
fn settle(app: &App) {
    let region = app.maps[0].region().to_string();
    let t = Instant::now();
    while runner(app).preparing_count(&region) > 0 {
        assert!(t.elapsed() < Duration::from_secs(60), "the customizer never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Holds the customizer at its next level until the returned sender sends
/// (or is dropped); says on `entered` each time it's held.
fn hold(app: &App) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (in_tx, in_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    *runner(app).at_level.lock().unwrap() = Some(Arc::new(move || {
        let _ = in_tx.send(());
        let _ = go_rx.lock().unwrap().recv();
    }));
    (go_tx, in_rx)
}

fn release(app: &App) {
    *runner(app).at_level.lock().unwrap() = None;
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    out.sort();
    out
}

async fn call(app: &Arc<App>, path: &str, body: Value) -> (u16, Value) {
    call_as(app, path, body, None).await
}

async fn call_as(app: &Arc<App>, path: &str, body: Value, key: Option<&str>) -> (u16, Value) {
    let mut req = Request::post(path).header("content-type", "application/json");
    if let Some(key) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    let response = router(app.clone()).oneshot(req).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn health(app: &Arc<App>) -> Value {
    let response = router(app.clone())
        .oneshot(Request::get("/v1/health?coverage=0").body(Body::empty()).unwrap())
        .await
        .unwrap();
    serde_json::from_slice(&to_bytes(response.into_body(), 64 << 20).await.unwrap()).unwrap()
}

/// With every region at 0 there's no runner and no cache, and answers,
/// estimates and health are those of a server without the settings.
#[tokio::test]
async fn off_is_as_before() {
    let dir = scratch("off");
    let off = served(&dir, 0, 0);
    let g = town();
    let plain = Arc::new(App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.join("plain"), POOL)))));
    assert!(off.customizer.is_none() && off.maps[0].cache.is_none());
    assert!(!dir.join("potentials").exists(), "no directory made");
    for p in [wide(), custom(json!({"parks": 1.5})), Params::builtin("safer", None).unwrap()] {
        assert_eq!(off.maps[0].estimate_of(&p), plain.maps[0].estimate_of(&p));
        assert!(!off.maps[0].prepare(&p));
    }
    assert_eq!(off.maps[0].estimate_of(&wide()), "none", "nothing will prepare it where it's off");
    let mut a = health(&off).await;
    let mut b = health(&plain).await;
    for h in [&mut a, &mut b] {
        h["maps"][0].as_object_mut().unwrap().remove("resident");
    }
    assert_eq!(a["hierarchy"], b["hierarchy"]);
    assert_eq!(a, b);
    let internal = |app: &App| -> Value { serde_json::from_slice(&app.internal_health(false)).unwrap() };
    assert!(internal(&off).get("customizer").is_none());
    // The same routes, a custom profile's long leg too (25 km made short).
    let mut long = wide();
    long.long_leg_m = 100.0;
    for (x, y) in [(at(g, 3, 0.4), at(g, 200, 0.6)), (at(g, 250, 0.1), at(g, 40, 0.9))] {
        for p in [long.clone(), Params::builtin("safer", None).unwrap()] {
            let mut body: RouteBody = crate::street::read(json!({"waypoints": [x.point, y.point], "mode": "bike"})).unwrap();
            body.street.as_mut().unwrap().params = p;
            let (r1, r2) = (off.route(&body).unwrap(), plain.route(&body).unwrap());
            assert_eq!(r1["geometry"]["coordinates"], r2["geometry"]["coordinates"]);
            assert_eq!(r1["distance"], r2["distance"]);
        }
    }
    // Prepare answers none: nothing will be made.
    let (status, out) = call(&off, paths::PREPARE, json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}})).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("none")));
    // Every v2 answer says the same: a wide profile's route, loop, sketch,
    // detours and reach say none too, where a long leg still gets the
    // larger work limit.
    let g = town();
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let wide_body = |mut body: Value| {
        body["profile"] = json!("safer");
        body["preferences"] = json!({"parks": 5, "vibrant": 5});
        body
    };
    for (path, body) in [
        (paths::ROUTE, json!({"waypoints": [a, b]})),
        (paths::LOOP, json!({"from": a, "distance": 2000})),
        (paths::SKETCH, json!({"line": [a, b]})),
        (paths::MATRIX, json!({"from": a, "to": [b]})),
    ] {
        let (status, out) = call(&off, path, wide_body(body)).await;
        assert_eq!(status, 200, "{path}: {out}");
        assert_eq!(out["profile"]["estimate"], "none", "{path}");
    }
    assert!(
        profiles::preparing_leg(&off.maps[0], &wide(), [0.0, 0.0], [0.0, 1.0]),
        "a long leg keeps the larger limit"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Prepare refuses what v2 refuses, answers `own` at once for a built-in
/// and for a key already made, and `preparing` while a custom one is made,
/// wide or mild (#84); then its long legs are searched under its own
/// weights, exactly, with the same routes. A mild profile's routes say
/// `shared` while its weights are made.
#[tokio::test]
async fn prepare_checks_its_fields_and_answers_own_once_made() {
    let dir = scratch("prepare");
    let app = served(&dir, 2, 0);
    for (body, says) in [
        (
            json!({"profile": "safer", "waypoints": [[0, 0], [1, 1]]}),
            "There's no field called waypoints in a prepare request.",
        ),
        (json!({"profile": "bike"}), "profile is the kind of route"),
        (json!({"mode": "car", "profile": "fastest"}), "There's no car mode for prepare."),
        (json!({"profile": "safer", "parks": 2}), "parks is a preference"),
        (json!({"profile": "safer", "preferences": {"parks": 9}}), "parks"),
        (json!({"vibe": "calm"}), "There's no field called vibe in a prepare request."),
    ] {
        let (status, out) = call(&app, paths::PREPARE, body.clone()).await;
        assert_eq!(status, 400, "{body}: {out}");
        assert!(out["message"].as_str().unwrap().contains(says), "{body}: {out}");
    }
    let (status, out) = call(&app, paths::PREPARE, json!({"mode": "bike", "profile": "safer"})).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("own")));
    assert!(out["id"].as_str().unwrap().starts_with("p2-"));
    let wide_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (go, entered) = hold(&app);
    let (status, out) = call(&app, paths::PREPARE, wide_body.clone()).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("preparing")));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(app.maps[0].estimate_of(&wide()), "preparing");
    // A route says it too: the same word as prepare while it's made.
    let (g0, b0) = (at(town(), 3, 0.4).point, at(town(), 200, 0.6).point);
    let mut route = wide_body.clone();
    route["waypoints"] = json!([g0, b0]);
    let (status, routed) = call(&app, paths::ROUTE, route.clone()).await;
    assert_eq!((status, routed["profile"]["estimate"].clone()), (200, json!("preparing")), "{routed}");
    // The hierarchy's state is an operator's view: internal health only.
    let h: Value = serde_json::from_slice(&app.internal_health(false)).unwrap();
    assert_eq!(h["hierarchy"][app.maps[0].region()]["preparing"], 1, "{}", h["hierarchy"]);
    assert_eq!(h["hierarchy"][app.maps[0].region()]["cached"], 0);
    release(&app);
    drop(go);
    settle(&app);
    let (status, again) = call(&app, paths::PREPARE, wide_body).await;
    assert_eq!((status, again["estimate"].clone()), (202, json!("own")));
    assert_eq!(again["id"], out["id"]);
    let (_, routed) = call(&app, paths::ROUTE, route).await;
    assert_eq!(routed["profile"]["estimate"], "own", "{routed}");
    let h: Value = serde_json::from_slice(&app.internal_health(false)).unwrap();
    assert_eq!(h["hierarchy"][app.maps[0].region()]["cached"], 1);
    let internal: Value = serde_json::from_slice(&app.internal_health(false)).unwrap();
    assert_eq!(internal["customizer"][app.maps[0].region()]["made"], 1, "{internal}");
    // Its own weights now, exactly; the same routes as with no estimate.
    let m = app.maps[0].metric(&wide());
    assert_eq!(m.potential.as_ref().map(|e| (e.divide, e.per_m)), Some((1.0, 0.0)));
    let g = town();
    let plain = App::of(Map::new(g));
    for (x, y) in [(at(g, 3, 0.4), at(g, 200, 0.6)), (at(g, 250, 0.1), at(g, 40, 0.9))] {
        let mut body: RouteBody = crate::street::read(json!({"waypoints": [x.point, y.point], "mode": "bike"})).unwrap();
        body.street.as_mut().unwrap().params = wide();
        let (r1, r2) = (app.route(&body).unwrap(), plain.route(&body).unwrap());
        assert_eq!(r1["geometry"]["coordinates"], r2["geometry"]["coordinates"]);
        assert_eq!(r1["distance"], r2["distance"]);
    }
    // A mild profile, bounded within 3 times: made too, where it once
    // answered `shared` and made nothing; its routes say `shared` meanwhile.
    let mild_body = json!({"profile": "safer", "preferences": {"parks": 1.5}});
    let mild = custom(json!({"parks": 1.5}));
    let (go, entered) = hold(&app);
    let (status, out) = call(&app, paths::PREPARE, mild_body.clone()).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("preparing")), "{out}");
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(app.maps[0].estimate_of(&mild), "shared");
    let mut route = mild_body.clone();
    route["waypoints"] = json!([g0, b0]);
    let (status, routed) = call(&app, paths::ROUTE, route.clone()).await;
    assert_eq!((status, routed["profile"]["estimate"].clone()), (200, json!("shared")), "{routed}");
    release(&app);
    drop(go);
    settle(&app);
    let (_, out) = call(&app, paths::PREPARE, mild_body).await;
    assert_eq!(out["estimate"], "own");
    let (_, after) = call(&app, paths::ROUTE, route).await;
    assert_eq!(after["profile"]["estimate"], "own", "{after}");
    assert_eq!(after["geometry"], routed["geometry"], "the same route under its own weights");
    assert_eq!(after["distance"], routed["distance"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A long leg bounded within λ 3 asks for its profile's own weights after
/// it answers, once its first search settled `after_settled` or more (#84);
/// just under it, short, or for a built-in, it asks nothing.
#[test]
fn a_costly_long_leg_asks_for_its_own_weights() {
    let dir = scratch("costly");
    let app = served(&dir, customizer::MAX_FILES, 0);
    let region = app.maps[0].region().to_string();
    let map = &app.maps[0];
    let mut mild = custom(json!({"busy": 0.2}));
    mild.long_leg_m = 100.0;
    assert_eq!(map.estimate_of(&mild), "shared");
    let g = town();
    let (pa, pb) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    // The leg's first search, as the route will make it.
    let m = map.metric(&mild);
    let (sa, sb) = (map.snap_point(&m, pa).unwrap(), map.snap_point(&m, pb).unwrap());
    let lm = map.leg_metric(&m, &sa, &sb);
    let (_, ladder) = map.search_capped_with(&lm, &sa, &sb, &SearchControl::request(), None, usize::MAX);
    let first = ladder.first;
    assert!(first > 0);
    let mut body: RouteBody = crate::street::read(json!({"waypoints": [pa, pb], "mode": "bike"})).unwrap();
    body.street.as_mut().unwrap().params = mild.clone();
    body.customize = true;
    let before = app.route(&body).unwrap();
    assert_eq!(runner(&app).preparing_count(&region), 0, "under the default threshold");
    // Just under the threshold: quiet.
    runner(&app).after_settled.store(first + 1, Ordering::Relaxed);
    app.route(&body).unwrap();
    assert_eq!(runner(&app).preparing_count(&region), 0, "one direction short of the threshold");
    assert!(!cache(&app).has(&key(&app, &mild)));
    // At it: asked once it answers.
    runner(&app).after_settled.store(first, Ordering::Relaxed);
    let (go, entered) = hold(&app);
    let during = app.route(&body).unwrap();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(cache(&app).preparing(&key(&app, &mild)));
    assert_eq!(map.estimate_of(&mild), "shared", "routes say shared while it's made");
    assert_eq!(map.prepare_estimate(&mild), "preparing", "prepare says it's coming");
    assert_eq!(during["geometry"], before["geometry"]);
    // Neither a built-in, nor a short leg, nor a key that may not ask.
    let mut safer = Params::builtin("safer", None).unwrap();
    safer.long_leg_m = 100.0;
    let mut short = custom(json!({"busy": 0.25}));
    short.long_leg_m = 1e9;
    let mut other = custom(json!({"busy": 0.3}));
    other.long_leg_m = 100.0;
    for (p, may) in [(safer, true), (short.clone(), true), (other.clone(), false)] {
        body.street.as_mut().unwrap().params = p;
        body.customize = may;
        app.route(&body).unwrap();
    }
    assert_eq!(runner(&app).preparing_count(&region), 1);
    release(&app);
    drop(go);
    settle(&app);
    assert!(cache(&app).has(&key(&app, &mild)));
    assert!(!cache(&app).has(&key(&app, &short)) && !cache(&app).has(&key(&app, &other)));
    body.street.as_mut().unwrap().params = mild.clone();
    body.customize = true;
    let after = app.route(&body).unwrap();
    assert_eq!(map.estimate_of(&mild), "own");
    assert_eq!(after["geometry"], before["geometry"], "the same route under its own weights");
    // A leg cancelled, or run out, after enough work in its first search
    // asks too: the work is what counts, not how it ended.
    assert!(profiles::costly_leg(map, &other, [0.0, 0.0], [0.0, 1.0], first));
    assert!(!profiles::costly_leg(map, &other, [0.0, 0.0], [0.0, 1.0], first - 1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A leg that stops short, cut off by its work limit or by its client going
/// away, counts what its first search did before it stopped (both stop in
/// the search's same settle check), and a cancelled leg still reaches the
/// ask.
#[test]
fn a_leg_stopped_short_counts_its_work() {
    let dir = scratch("stopped");
    let app = served(&dir, customizer::MAX_FILES, 0);
    let region = app.maps[0].region().to_string();
    let map = &app.maps[0];
    let mut mild = custom(json!({"busy": 0.2}));
    mild.long_leg_m = 100.0;
    let g = town();
    let (pa, pb) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let m = map.metric(&mild);
    let (sa, sb) = (map.snap_point(&m, pa).unwrap(), map.snap_point(&m, pb).unwrap());
    let lm = map.leg_metric(&m, &sa, &sb);
    // Cut off halfway: its first search counts what it did.
    let (_, whole) = map.search_capped_with(&lm, &sa, &sb, &SearchControl::request(), None, usize::MAX);
    let half = whole.first / 2;
    assert!(half > 1, "{}", whole.first);
    let mut cut = SearchControl::request();
    cut.max_settled = half;
    let (found, ladder) = map.search_capped_with(&lm, &sa, &sb, &cut, None, usize::MAX);
    assert_eq!(found.err().map(|e| e.code), Some("search_exhausted"));
    assert!((half - 1..=half).contains(&ladder.first), "{} of {half}", ladder.first);
    // A route its client cancelled still reaches the ask (the threshold at
    // 0 here); before, a cancelled leg counted as no work at all.
    runner(&app).after_settled.store(0, Ordering::Relaxed);
    let mut body: RouteBody = crate::street::read(json!({"waypoints": [pa, pb], "mode": "bike"})).unwrap();
    body.street.as_mut().unwrap().params = mild.clone();
    body.customize = true;
    let control = SearchControl::request();
    control.cancelled.store(true, Ordering::Relaxed);
    let (go, entered) = hold(&app);
    assert!(app.route_controlled(&body, &control).is_err(), "its client went away");
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(cache(&app).preparing(&key(&app, &mild)), "a cancelled leg asks");
    release(&app);
    drop(go);
    settle(&app);
    assert_eq!(runner(&app).preparing_count(&region), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Mild profiles yield to wide ones (#84): they take at most half the
/// hour's customizations, and a mild one's file never evicts a wide one's,
/// while a wide one may evict a mild one's.
#[test]
fn mild_profiles_leave_room_for_wide_ones() {
    let dir = scratch("mild-wide");
    let app = served_with(&dir, 1, 0, 4, false);
    let c = cache(&app);
    let mild = |busy: f64| custom(json!({"busy": busy}));
    // Half the hour (2 of 4) for mild profiles, then refused.
    let (m1, m2, m3) = (mild(0.2), mild(0.25), mild(0.3));
    assert!(c.request_as(&key(&app, &m1), &m1, true));
    settle(&app);
    assert!(c.has(&key(&app, &m1)));
    assert!(c.request_as(&key(&app, &m2), &m2, true), "a mild file evicts a mild one");
    settle(&app);
    assert!(c.has(&key(&app, &m2)) && !c.has(&key(&app, &m1)));
    assert!(!c.request_as(&key(&app, &m3), &m3, true), "mild profiles' half of the hour is spent");
    // A wide one still gets in, and evicts the mild file.
    let w = wide();
    assert!(c.request(&key(&app, &w), &w), "the rest of the hour is wide profiles'");
    settle(&app);
    assert!(c.has(&key(&app, &w)) && !c.has(&key(&app, &m2)));
    // A mild one never evicts it, even unused.
    let (m4, m5) = (mild(0.35), mild(0.4));
    runner(&app).queue.lock().unwrap().accepted.clear();
    assert!(!c.request_as(&key(&app, &m4), &m4, true), "the only file is a wide profile's");
    assert!(c.has(&key(&app, &w)));
    // Map::prepare sorts them: a mild profile asks as mild.
    runner(&app).queue.lock().unwrap().accepted.clear();
    assert!(!app.maps[0].prepare(&m5), "mild, and the only file is wide");
    assert!(c.has(&key(&app, &w)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A long leg with no close estimate asks for its own weights and goes on
/// at once; asking again while it's queued or made queues nothing more.
#[test]
fn a_long_leg_queues_once() {
    let dir = scratch("dedup");
    let app = served(&dir, customizer::MAX_FILES, 0);
    let region = app.maps[0].region().to_string();
    let (go, entered) = hold(&app);
    let mut long = wide();
    long.long_leg_m = 100.0;
    let g = town();
    let mut body: RouteBody = crate::street::read(json!({"waypoints": [at(g, 3, 0.4).point, at(g, 200, 0.6).point], "mode": "bike"})).unwrap();
    body.street.as_mut().unwrap().params = long.clone();
    body.customize = true;
    app.route(&body).unwrap();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(cache(&app).preparing(&key(&app, &long)));
    // The same key again, by a route and by prepare: still one.
    app.route(&body).unwrap();
    assert!(app.maps[0].prepare(&long));
    assert_eq!(runner(&app).preparing_count(&region), 1);
    // Another key queues behind it, once.
    let other = custom(json!({"parks": 5, "vibrant": 4}));
    assert!(cache(&app).request(&key(&app, &other), &other));
    assert!(cache(&app).request(&key(&app, &other), &other));
    assert_eq!(runner(&app).preparing_count(&region), 2);
    // The queue is bounded: past it, a key is refused for now.
    // `other` waits already: the rest of the queue.
    for name in ["busy", "primary", "secondary", "tertiary", "residential", "cycleways", "paths", "service"]
        .into_iter()
        .take(customizer::QUEUE - 1)
    {
        let p = custom(json!({"parks": 5, "vibrant": 2, name: 0.3}));
        assert!(cache(&app).request(&key(&app, &p), &p));
    }
    let late = custom(json!({"parks": 4, "vibrant": 4, "busy": 0.25}));
    assert!(!cache(&app).request(&key(&app, &late), &late), "a full queue");
    assert_eq!(runner(&app).preparing_count(&region), 1 + customizer::QUEUE);
    release(&app);
    drop(go);
    settle(&app);
    assert!(cache(&app).has(&key(&app, &long)));
    assert!(!cache(&app).has(&key(&app, &late)));
    // A short leg asks nothing.
    let mut short = custom(json!({"parks": 5, "vibrant": 3}));
    short.long_leg_m = 1e9;
    body.street.as_mut().unwrap().params = short.clone();
    app.route(&body).unwrap();
    assert!(!cache(&app).preparing(&key(&app, &short)) && !cache(&app).has(&key(&app, &short)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A shutdown (a map swap restarts the server) stops a customization at
/// its next level: its file is deleted and never served. The next map's
/// start drops the old map's files and anything left unfinished.
#[test]
fn a_shutdown_cancels_and_a_new_map_drops_the_old_files() {
    let dir = scratch("cancel");
    let app = served(&dir, 2, 0);
    let made = cache(&app).dir().to_path_buf();
    // One made first: it stays on disk for this map.
    let mild = custom(json!({"parks": 5, "vibrant": 3}));
    assert!(cache(&app).request(&key(&app, &mild), &mild));
    settle(&app);
    assert_eq!(files_in(&made), vec![format!("{}.w", key(&app, &mild))]);
    let (go, entered) = hold(&app);
    // (The cached one bounds this one within 3 times now: asked directly.)
    assert!(cache(&app).request(&key(&app, &wide()), &wide()));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    let stopping = {
        let r = runner(&app).clone();
        std::thread::spawn(move || r.shutdown(Duration::from_secs(30)))
    };
    // Let it reach its next level, where it sees the stop.
    std::thread::sleep(Duration::from_millis(50));
    release(&app);
    drop(go);
    stopping.join().unwrap();
    assert!(!cache(&app).has(&key(&app, &wide())));
    assert_eq!(files_in(&made), vec![format!("{}.w", key(&app, &mild))], "nothing of the cancelled one");
    assert_ne!(app.maps[0].estimate_of(&wide()), "own");
    // After a shutdown nothing more is queued.
    let other = custom(json!({"parks": 4, "vibrant": 5}));
    assert!(!cache(&app).request(&key(&app, &other), &other));
    // The same map again keeps its file, and drops an unfinished one.
    std::fs::write(made.join(format!("{}.w.partial", key(&app, &wide()))), b"half").unwrap();
    std::fs::write(made.join("0123456789abcdef.w"), b"not weights").unwrap();
    let g = town();
    let pool = app.maps[0].hierarchy().unwrap().clone();
    let runner = Runner::start(1, 0, usize::MAX).unwrap();
    let region = app.maps[0].region().to_string();
    let (again, removed) = customizer::Cache::open(&region, &dir.join("potentials"), 2, g, pool.clone(), runner.clone(), Default::default()).unwrap();
    assert_eq!(again.len(), 1);
    assert!(again.has(&key(&app, &mild)));
    assert_eq!(removed.len(), 2, "{removed:?}");
    assert_eq!(files_in(&made), vec![format!("{}.w", key(&app, &mild))]);
    // Another map (another build): the old map's directory goes.
    let other_map = write_pool(g, &dir.join("rebuilt"), &["safer", "direct"]);
    let other_map = Arc::new(sidewinder_core::hierarchy::Pool {
        id: format!("{}x", other_map.id),
        ..Arc::try_unwrap(other_map).ok().unwrap()
    });
    let (fresh, removed) = customizer::Cache::open(&region, &dir.join("potentials"), 2, g, other_map, runner.clone(), Default::default()).unwrap();
    assert!(fresh.is_empty());
    assert!(!made.exists(), "the old build's files are gone: {removed:?}");
    runner.shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A full cache evicts the least recently used file, from disk too.
#[test]
fn the_least_recently_used_goes_first() {
    let dir = scratch("lru");
    let app = served(&dir, 2, 0);
    let [a, b, c] = [3.0, 4.0, 5.0].map(|l| custom(json!({"parks": 5, "vibrant": l})));
    for p in [&a, &b] {
        assert!(cache(&app).request(&key(&app, p), p));
        settle(&app);
    }
    assert_eq!(cache(&app).len(), 2);
    // b is searched under (its metric kept among the custom ones), then a:
    // b is now the least recently used.
    drop(app.maps[0].metric(&b));
    let m = app.maps[0].metric(&a);
    assert_eq!(m.potential.as_ref().map(|e| e.divide), Some(1.0));
    let generation = cache(&app).generation();
    let b_mapping = {
        let cached = cache(&app).profiles();
        let b_pooled = cached.iter().find(|x| x.key_hash == key(&app, &b)).unwrap();
        Arc::downgrade(b_pooled.potentials.mapping().unwrap())
    };
    assert!(cache(&app).request(&key(&app, &c), &c));
    settle(&app);
    assert!(cache(&app).generation() > generation);
    // Its file is unmapped as well as deleted: the disk comes back.
    assert!(b_mapping.upgrade().is_none(), "the evicted file is still mapped");
    assert!(cache(&app).has(&key(&app, &a)) && cache(&app).has(&key(&app, &c)));
    assert!(!cache(&app).has(&key(&app, &b)));
    let mut want = vec![format!("{}.w", key(&app, &a)), format!("{}.w", key(&app, &c))];
    want.sort();
    assert_eq!(files_in(cache(&app).dir()), want);
    // b's metric no longer has its own weights.
    assert_ne!(app.maps[0].estimate_of(&b), "own");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A customization that would take the disk below what's kept free is
/// refused: nothing written, the estimate says none, and the key isn't
/// asked again for a while.
#[test]
fn the_disk_is_kept_free() {
    let dir = scratch("disk");
    let app = served(&dir, 2, u64::MAX / 4);
    let wide = wide();
    assert!(app.maps[0].prepare(&wide), "queued: the disk is checked when it starts");
    settle(&app);
    assert!(cache(&app).is_empty());
    assert!(files_in(cache(&app).dir()).is_empty());
    assert_eq!(app.maps[0].estimate_of(&wide), "none");
    assert!(!app.maps[0].prepare(&wide), "not asked again for a while");
    let h = cache(&app).health();
    assert_eq!((h["refused"].clone(), h["made"].clone()), (json!(1), json!(0)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Only an internal key queues a customization, by prepare or by a long
/// leg; any other gets the estimate as it stands and queues nothing.
#[tokio::test]
async fn only_internal_keys_make_them() {
    let dir = scratch("keys");
    let app = served_with(&dir, 2, 0, usize::MAX, true);
    let region = app.maps[0].region().to_string();
    let wide_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (status, out) = call_as(&app, paths::PREPARE, wide_body.clone(), Some("standard-secret")).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("none")), "{out}");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    // A long leg by a standard key: answered, nothing queued.
    let g = town();
    let mut route = wide_body.clone();
    route["waypoints"] = json!([at(g, 3, 0.4).point, at(g, 200, 0.6).point]);
    let (status, out) = call_as(&app, paths::ROUTE, route.clone(), Some("standard-secret")).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert!(cache(&app).is_empty());
    // No key at all on a keyed server: refused before anything.
    assert_eq!(call_as(&app, paths::PREPARE, wide_body.clone(), None).await.0, 401);
    // The internal key's prepare makes it.
    let (status, out) = call_as(&app, paths::PREPARE, wide_body.clone(), Some("internal-secret")).await;
    assert_eq!(status, 202);
    assert!(matches!(out["estimate"].as_str(), Some("preparing" | "own")), "{out}");
    settle(&app);
    assert!(cache(&app).has(&key(&app, &wide())));
    // Then every key benefits.
    let (_, out) = call_as(&app, paths::PREPARE, wide_body, Some("standard-secret")).await;
    assert_eq!(out["estimate"], "own");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A full cache never evicts a file used within `IN_USE`: the new one is
/// refused, and its estimate says nothing is coming. The hour's cap
/// refuses past it the same way.
#[test]
fn files_in_use_stay_and_the_hour_is_capped() {
    let dir = scratch("in-use");
    let app = served(&dir, 1, 0);
    cache(&app).set_in_use(customizer::IN_USE);
    let [a, b] = [3.0, 4.0].map(|l| custom(json!({"parks": 5, "vibrant": l})));
    assert!(cache(&app).request(&key(&app, &a), &a));
    settle(&app);
    assert!(!cache(&app).request(&key(&app, &b), &b), "a was just made: it stays");
    assert!(cache(&app).has(&key(&app, &a)) && !cache(&app).has(&key(&app, &b)));
    assert_eq!(cache(&app).health()["refused"], 1);
    std::fs::remove_dir_all(&dir).unwrap();
    // The hour's cap.
    let dir = scratch("per-hour");
    let app = served_with(&dir, 4, 0, 1, false);
    let [a, b] = [3.0, 4.0].map(|l| custom(json!({"parks": 5, "vibrant": l})));
    assert!(cache(&app).request(&key(&app, &a), &a));
    assert!(!cache(&app).request(&key(&app, &b), &b), "one an hour");
    settle(&app);
    assert!(cache(&app).has(&key(&app, &a)) && !cache(&app).has(&key(&app, &b)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A customization that panics fails its key: never `preparing` for good,
/// its files gone, the runner free for the next, and the key not tried
/// again for a while.
#[test]
fn a_panic_fails_the_key() {
    let dir = scratch("panic");
    let app = served(&dir, 2, 0);
    let region = app.maps[0].region().to_string();
    runner(&app).panic_next.store(true, std::sync::atomic::Ordering::Relaxed);
    let w = wide();
    assert!(cache(&app).request(&key(&app, &w), &w));
    settle(&app);
    assert!(!cache(&app).has(&key(&app, &w)));
    assert_eq!(cache(&app).health()["failed"], 1);
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert!(files_in(cache(&app).dir()).is_empty());
    assert!(!cache(&app).request(&key(&app, &w), &w), "not again for a while");
    assert_eq!(app.maps[0].estimate_of(&w), "none");
    // The runner goes on.
    let other = custom(json!({"parks": 5, "vibrant": 3}));
    assert!(cache(&app).request(&key(&app, &other), &other));
    settle(&app);
    assert!(cache(&app).has(&key(&app, &other)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An idle runner stops at once, and takes nothing after.
#[test]
fn an_idle_shutdown_stops_at_once() {
    let dir = scratch("idle");
    let app = served(&dir, 2, 0);
    let t = Instant::now();
    runner(&app).shutdown(Duration::from_secs(5));
    assert!(t.elapsed() < Duration::from_secs(1));
    let w = wide();
    assert!(!cache(&app).request(&key(&app, &w), &w));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The cache's start touches only its own names: another build's
/// directory goes, and anything else under the directory stays.
#[test]
fn the_start_leaves_what_isnt_its_own() {
    let dir = scratch("own");
    let root = dir.join("potentials");
    let app = served(&dir, 2, 0);
    let region = app.maps[0].region().to_string();
    let theirs = root.join(&region).join("notes");
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("keep.txt"), b"mine").unwrap();
    let old = root.join(&region).join("1700000000-0123456789abcdef-0.37.0");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("0123456789abcdef.w"), b"old").unwrap();
    let made = cache(&app).dir().to_path_buf();
    std::fs::write(made.join("README"), b"left").unwrap();
    assert!(made.file_name().unwrap().to_str().unwrap().ends_with(env!("CARGO_PKG_VERSION")));
    let runner = Runner::start(1, 0, usize::MAX).unwrap();
    let pool = app.maps[0].hierarchy().unwrap().clone();
    customizer::Cache::open(&region, &root, 2, town(), pool, runner.clone(), Default::default()).unwrap();
    assert!(!old.exists());
    assert!(theirs.join("keep.txt").exists());
    assert!(made.join("README").exists());
    runner.shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A cached file that bounds another custom profile counts as used: the
/// one searched under lately as a bound outlives one that wasn't.
#[test]
fn a_bound_counts_as_use() {
    let dir = scratch("bound");
    let app = served(&dir, 2, 0);
    let [a, b] = [3.0, 5.0].map(|l| custom(json!({"parks": 5, "vibrant": l})));
    for p in [&a, &b] {
        assert!(cache(&app).request(&key(&app, p), p));
        settle(&app);
    }
    let near = custom(json!({"parks": 5, "vibrant": 4}));
    let bound = |app: &App| {
        let m = app.maps[0].metric(&near);
        let e = m.potential.clone().expect("an estimate");
        cache(app)
            .profiles()
            .iter()
            .find(|x| Arc::ptr_eq(&x.potentials, &e.potentials))
            .map(|x| x.key_hash.clone())
    };
    let x = bound(&app).expect("bounded by a cached file");
    let other = if x == key(&app, &a) { &b } else { &a };
    // The other searched under as its own, then `near` again: x last.
    drop(app.maps[0].metric(other));
    assert_eq!(bound(&app).as_deref(), Some(x.as_str()));
    let d = custom(json!({"parks": 4, "vibrant": 5}));
    assert!(cache(&app).request(&key(&app, &d), &d));
    settle(&app);
    assert!(cache(&app).has(&x), "the bound stays");
    assert!(!cache(&app).has(&key(&app, other)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A profile whose dials don't come back from JSON text bit for bit
/// (primary at 5^(-1/16): 0.9043038487434387 reads back as ...388) is
/// still its own file once made, not refused when read back.
#[test]
fn a_float_json_rounds_still_matches_its_file() {
    let dir = scratch("roundtrip");
    let app = served(&dir, customizer::MAX_FILES, 0);
    let p = custom(json!({"parks": 5, "vibrant": 5, "primary": 5f64.powf(-1.0 / 16.0)}));
    assert!(app.maps[0].prepare(&p));
    settle(&app);
    assert!(cache(&app).has(&key(&app, &p)), "made and kept, not refused on read-back");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// On-demand customization requires downward topology in `.hier`: `Cache::open`
/// refuses a stripped (`--no-down`) hierarchy with a clear error, and
/// `App::with_customizer` leaves the customizer off while serving normally.
#[test]
fn customizer_refuses_serving_hier_without_downward_topology() {
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams, Pool, weights};

    let dir = scratch("no-down");
    let g = town();
    let map_dir = dir.join("map");
    std::fs::create_dir_all(&map_dir).unwrap();
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(
        &j,
        &OrderParams {
            leaf: 8,
            ..OrderParams::default()
        },
    );
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let hier = map_dir.join("town.swmap.hier");
    h.write_serving(&hier, &json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for name in ["safer", "direct"] {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize(g, &h, &down, &profile);
        weights::write(&weights::path_for(&hier, &profile), g, &id, &profile, &c, &json!({})).unwrap();
    }
    let pool = Arc::new(Pool::load(&hier, g).unwrap());
    assert!(!pool.has_down());
    assert_eq!(pool.profiles.len(), 2);

    // Direct Cache::open fails with a clear message pointing at --no-down.
    let runner = Runner::start(1, 0, usize::MAX).unwrap();
    let err = match customizer::Cache::open("town", &dir.join("cache"), 2, g, pool.clone(), runner.clone(), Default::default()) {
        Ok(_) => panic!("Cache::open must reject a serving .hier without downward topology"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("downward topology") && err.contains("--no-down"), "unexpected error: {err}");
    runner.shutdown(Duration::from_secs(2));

    // App::with_customizer leaves customizer off on that region while routing stays intact.
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [(region, 2)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: usize::MAX,
        lock_file: None,
        memory_margin: 0,
        after_settled: customizer::AFTER_SETTLED,
    };
    let app = App::of(map).with_customizer(&settings).unwrap();
    assert!(app.maps[0].cache.is_none());
    assert!(app.customizer.is_none());
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let body: RouteBody = crate::street::read(json!({"waypoints": [a, b], "mode": "bike"})).unwrap();
    assert!(app.route(&body).is_ok());

    std::fs::remove_dir_all(&dir).unwrap();
}

/// With two regions enabled in customizer settings — one backed by a stripped
/// (`--no-down`) hierarchy and one backed by a full hierarchy — `with_customizer`
/// keeps the runner alive, disables only the stripped region's cache, enables
/// the full region's cache, and serves `/v1/health` cleanly.
#[tokio::test]
async fn mixed_regions_customizer_skips_stripped_and_serves_full() {
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams, Pool, weights};

    let dir = scratch("mixed-no-down");
    let g = town();
    let stripped_dir = dir.join("map-a");
    std::fs::create_dir_all(&stripped_dir).unwrap();
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(
        &j,
        &OrderParams {
            leaf: 8,
            ..OrderParams::default()
        },
    );
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let hier_a = stripped_dir.join("town.swmap.hier");
    h.write_serving(&hier_a, &json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for name in ["safer", "direct"] {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize(g, &h, &down, &profile);
        weights::write(&weights::path_for(&hier_a, &profile), g, &id, &profile, &c, &json!({})).unwrap();
    }
    let pool_a = Arc::new(Pool::load(&hier_a, g).unwrap());
    assert!(!pool_a.has_down());
    let pool_b = write_pool(g, &dir.join("map-b"), &["safer", "direct"]);
    assert!(pool_b.has_down());

    let map_a = Map::new(g).with_region("region-a").with_hierarchy(Some(pool_a));
    let map_b = Map::new(g).with_region("region-b").with_hierarchy(Some(pool_b));
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [("region-a".to_string(), 2), ("region-b".to_string(), 2)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: usize::MAX,
        lock_file: None,
        memory_margin: 0,
        after_settled: customizer::AFTER_SETTLED,
    };
    let app = Arc::new(App::of(map_a).with_map(map_b).with_customizer(&settings).unwrap());
    assert!(app.customizer.is_some());
    assert!(app.maps[0].cache.is_none(), "stripped region must have customizer off");
    assert!(app.maps[1].cache.is_some(), "full region must have customizer on");

    let h_json = health(&app).await;
    assert_eq!(h_json["maps"].as_array().map(Vec::len), Some(2));
    assert_eq!(h_json["maps"][0]["region"], "region-a");
    assert_eq!(h_json["maps"][1]["region"], "region-b");

    runner(&app).shutdown(Duration::from_secs(2));
    std::fs::remove_dir_all(&dir).unwrap();
}
