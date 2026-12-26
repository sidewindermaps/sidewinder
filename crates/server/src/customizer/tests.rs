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
use customizer::{CustomizeAccess, Origin, Runner, Settings};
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
    served_public(dir, files, keep_free, per_hour, keyed, 0, None)
}

fn served_public(dir: &Path, files: usize, keep_free: u64, per_hour: usize, keyed: bool, public_hits: usize, public_per_hour: Option<usize>) -> Arc<App> {
    served_graph_public(town(), dir, files, keep_free, per_hour, keyed, (public_hits, public_per_hour))
}

fn served_graph_public(
    g: &'static sidewinder_core::graph::Graph,
    dir: &Path,
    files: usize,
    keep_free: u64,
    per_hour: usize,
    keyed: bool,
    (public_hits, public_per_hour): (usize, Option<usize>),
) -> Arc<App> {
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
        public_hits,
        public_per_hour,
        ..Settings::default()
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
/// wide or mild; then its long legs are searched under its own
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
        (json!({"mode": "car", "profile": "safer"}), "There's no profile called safer for drives."),
        (json!({"profile": "safer", "parks": 2}), "parks is a preference"),
        (json!({"profile": "safer", "preferences": {"parks": 9}}), "parks"),
        (json!({"vibe": "calm"}), "There's no field called vibe in a prepare request."),
    ] {
        let (status, out) = call(&app, paths::PREPARE, body.clone()).await;
        assert_eq!(status, 400, "{body}: {out}");
        assert!(out["message"].as_str().unwrap().contains(says), "{body}: {out}");
    }
    let (status, car_out) = call(&app, paths::PREPARE, json!({"mode": "car", "profile": "fastest"})).await;
    assert_eq!((status, car_out["estimate"].clone()), (202, json!("none")));
    assert!(car_out["id"].as_str().unwrap().starts_with("p2-"));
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
/// it answers, once its first search settled `after_settled` or more;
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
    body.customize = CustomizeAccess::Internal;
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
    for (p, may) in [
        (safer, CustomizeAccess::Internal),
        (short.clone(), CustomizeAccess::Internal),
        (other.clone(), CustomizeAccess::Off),
    ] {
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
    body.customize = CustomizeAccess::Internal;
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
    body.customize = CustomizeAccess::Internal;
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

/// Mild profiles yield to wide ones: they take at most half the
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
    body.customize = CustomizeAccess::Internal;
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
    let mut other_map = Arc::try_unwrap(write_pool(g, &dir.join("rebuilt"), &["safer", "direct"])).ok().unwrap();
    other_map.id = format!("{}x", other_map.id);
    let other_map = Arc::new(other_map);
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

/// A long town corridor spanning ~30 km with short (~330 m) edges so standard
/// HTTP `/v1/route` requests snap cleanly and cross the default 25 km
/// `long_leg_m` threshold without modifying request parameters.
fn wide_town() -> &'static sidewinder_core::graph::Graph {
    use crate::support::Network;
    use sidewinder_core::kinds::{BUSY, MODERATE, QUIET, RoadClass};
    let (cols, rows) = (90u32, 4u32);
    let mut seed = 0x51de_9e37u32;
    let mut next = |k: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % k
    };
    // 30_000 units in 1e7 deg = 0.003 deg (~333 m per edge; 89 steps ~29.6 km).
    let nodes: Vec<[i32; 2]> = (0..cols * rows)
        .map(|i| [((i % cols) * 30_000 + next(3_000)) as i32, ((i / cols) * 30_000 + next(3_000)) as i32])
        .collect();
    let mut n = Network::new(&nodes);
    for i in 0..cols * rows {
        let (x, y) = (i % cols, i / cols);
        for (to, ok) in [(i + 1, x + 1 < cols), (i + cols, y + 1 < rows)] {
            if ok {
                let s = n.edge(i, to);
                let (level, class) = match (x % 5 == 2 && to == i + cols, y == 1 && to == i + 1, next(5)) {
                    (true, _, _) | (_, true, _) => (BUSY, RoadClass::Primary),
                    (_, _, 0) => (MODERATE, RoadClass::Tertiary),
                    (_, _, 1) => (QUIET, RoadClass::Cycleway),
                    _ => (QUIET, RoadClass::Residential),
                };
                s.way.level = level;
                s.way.road_class = class as u8;
            }
        }
    }
    Box::leak(Box::new(n.build()))
}

/// Wrapper around `ClientKeys` that selectively refuses capabilities per client id.
struct GatedKeys {
    inner: Arc<clients::ClientKeys>,
    refused: HashMap<String, Vec<gates::Capability>>,
}

impl admission::Keys for GatedKeys {
    fn identify(&self, key: &admission::Presented) -> admission::Who {
        self.inner.identify(key)
    }
    fn open(&self) -> bool {
        self.inner.open()
    }
    fn refuse(&self, who: &clients::Identity, uses: &[gates::Capability]) -> Option<admission::Refusal> {
        let denied = self.refused.get(&who.id)?;
        uses.iter().find(|c| denied.contains(c)).map(|&capability| admission::Refusal {
            capability,
            name: capability.0.to_string(),
        })
    }
}

fn read_meta_origin(path: &Path) -> Option<String> {
    let secs = sidewinder_core::sections::MappedSections::open(path, sidewinder_core::hierarchy::weights::MAGIC).ok()?;
    let meta: Value = serde_json::from_slice(secs.get("meta")?).ok()?;
    meta["origin"].as_str().map(str::to_string)
}

#[test]
fn public_per_hour_budget_math_preserves_internal_capacity() {
    use customizer::{public_mild_per_hour, public_per_hour};
    // Disabled when public_hits == 0, per_hour <= 1, or configured == Some(0).
    assert_eq!(public_per_hour(6, 0, None), 0);
    assert_eq!(public_per_hour(6, 0, Some(4)), 0);
    assert_eq!(public_per_hour(6, 3, Some(0)), 0);
    assert_eq!(public_per_hour(0, 3, None), 0);
    assert_eq!(public_per_hour(0, 3, Some(2)), 0);
    assert_eq!(public_per_hour(1, 3, None), 0);
    assert_eq!(public_per_hour(1, 3, Some(5)), 0);
    // Auto mode (configured == None): (per_hour / 3).max(1) for per_hour >= 2, clamped <= per_hour - 1.
    assert_eq!(public_per_hour(2, 3, None), 1);
    assert_eq!(public_per_hour(3, 3, None), 1);
    assert_eq!(public_per_hour(6, 3, None), 2);
    assert_eq!(public_per_hour(9, 3, None), 3);
    // Explicit override still clamped <= per_hour - 1 whenever per_hour >= 2.
    assert_eq!(public_per_hour(2, 3, Some(2)), 1);
    assert_eq!(public_per_hour(6, 3, Some(4)), 4);
    assert_eq!(public_per_hour(6, 3, Some(6)), 5);
    assert_eq!(public_per_hour(6, 3, Some(99)), 5);
    assert_eq!(public_per_hour(usize::MAX, 3, Some(usize::MAX)), usize::MAX - 1);

    // Public mild cap always preserves at least 1 dedicated internal mild slot
    // whenever mild_per_hour(per_hour) >= 1.
    assert_eq!(public_mild_per_hour(0, 0), 0);
    assert_eq!(public_mild_per_hour(2, 1), 0);
    assert_eq!(public_mild_per_hour(3, 1), 0);
    assert_eq!(public_mild_per_hour(4, 1), 1);
    assert_eq!(public_mild_per_hour(6, 2), 1);
    assert_eq!(public_mild_per_hour(6, 5), 2);
    assert_eq!(public_mild_per_hour(6, 0), 0);
    assert_eq!(public_mild_per_hour(12, 4), 2);
}

/// Backward compatibility: with `public_hits == 0` (the default) OR explicit
/// `public_per_hour == Some(0)`, public keys never trigger customization via
/// long legs or `/v1/profiles/prepare`.
#[tokio::test]
async fn public_disabled_by_default_never_enqueues() {
    let dir = scratch("pub-disabled");
    let g = wide_town();
    let app = served_graph_public(g, &dir, 4, 0, 6, true, (0, Some(3)));
    assert!(!runner(&app).public_enabled());
    assert_eq!(runner(&app).public_per_hour(), 0);
    let region = app.maps[0].region().to_string();
    let wide_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (a, b) = (at(g, 0, 0.2).point, at(g, g.n_edges() as u32 - 1, 0.8).point);
    assert!(sidewinder_core::graph::haversine(a, b) >= 25_000.0);
    let mut route = wide_body.clone();
    route["waypoints"] = json!([a, b]);
    for _ in 0..5 {
        let (status, out) = call_as(&app, paths::ROUTE, route.clone(), Some("standard-secret")).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["profile"]["estimate"], "none");
    }
    let (status, out) = call_as(&app, paths::PREPARE, wide_body, Some("standard-secret")).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("none")));
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert!(cache(&app).is_empty());
    assert!(!app.maps[0].record_public_hit(&wide()));
    std::fs::remove_dir_all(&dir).unwrap();

    // Explicit `public_per_hour = Some(0)` also disables public customization even when `public_hits > 0`.
    let dir_zero = scratch("pub-zero-budget");
    let app_zero = served_graph_public(g, &dir_zero, 4, 0, 6, true, (1, Some(0)));
    assert!(!runner(&app_zero).public_enabled());
    assert_eq!(runner(&app_zero).public_per_hour(), 0);
    assert!(!app_zero.maps[0].record_public_hit(&wide()));
    std::fs::remove_dir_all(&dir_zero).unwrap();
}

/// With `public_hits = 3`, hits 1 and 2 do not enqueue, hit 3 enqueues and
/// builds a file tagged `"origin": "public"`, and subsequent requests get
/// `estimate == "own"`. Multi-leg routes and wide+costly legs count as a single
/// hit per request; expired hits outside the 1-hour window do not carry over.
#[tokio::test]
async fn public_hit_threshold_promotes_on_third_hit_and_deduplicates_per_request() {
    let dir = scratch("pub-hits");
    let g = wide_town();
    let app = served_graph_public(g, &dir, 4, 0, 6, true, (3, None));
    let region = app.maps[0].region().to_string();
    let wide_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (a, b) = (at(g, 0, 0.2).point, at(g, g.n_edges() as u32 - 1, 0.8).point);
    assert!(sidewinder_core::graph::haversine(a, b) >= 25_000.0);

    // Lower after_settled to 0 so the same wide leg also qualifies as costly_leg:
    // a single multi-leg request must still record only ONE hit!
    runner(&app).after_settled.store(0, Ordering::Relaxed);
    let mut multi_leg_route = wide_body.clone();
    multi_leg_route["waypoints"] = json!([a, b, a, b]);

    // Hit 1 (3 wide+costly legs in one request -> still 1 hit).
    let (status, out) = call_as(&app, paths::ROUTE, multi_leg_route.clone(), Some("standard-secret")).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["profile"]["estimate"], "none");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert_eq!(runner(&app).public_tracked_count(), 1);
    assert!(cache(&app).is_empty());

    // Hit 2 -> still not enqueued.
    let mut single_leg_route = wide_body.clone();
    single_leg_route["waypoints"] = json!([a, b]);
    let (status, out) = call_as(&app, paths::ROUTE, single_leg_route.clone(), Some("standard-secret")).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["profile"]["estimate"], "none");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert_eq!(runner(&app).public_tracked_count(), 1);

    // Hit 3 -> enqueues and builds as Origin::Public!
    let (go, entered) = hold(&app);
    let (status, out) = call_as(&app, paths::ROUTE, single_leg_route.clone(), Some("standard-secret")).await;
    assert_eq!(status, 200, "{out}");
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(runner(&app).preparing_count(&region), 1);
    assert_eq!(runner(&app).public_tracked_count(), 0, "promoted entry freed from hit tracker");
    release(&app);
    drop(go);
    settle(&app);

    let k = key(&app, &wide());
    assert!(cache(&app).has(&k));
    assert_eq!(cache(&app).origin_of(&k), Some(Origin::Public));
    assert_eq!(read_meta_origin(&cache(&app).dir().join(format!("{k}.w"))).as_deref(), Some("public"));

    // Subsequent requests get `estimate == "own"`.
    let (status, out) = call_as(&app, paths::ROUTE, single_leg_route, Some("standard-secret")).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["profile"]["estimate"], "own");

    // Internal health reports public counters; public health still omits customizer.
    let internal: Value = serde_json::from_slice(&app.internal_health(false)).unwrap();
    assert_eq!(internal["customizer"][&region]["publicMade"], 1);
    assert_eq!(internal["customizer"][&region]["publicCached"], 1);
    let public = health(&app).await;
    assert!(public.get("customizer").is_none());

    // Costly mild leg promotion via public hits: hits 1 and 2 quiet, hit 3 builds.
    let mut mild_p = custom(json!({"busy": 0.2}));
    mild_p.long_leg_m = 100.0;
    assert_eq!(app.maps[0].estimate_of(&mild_p), "shared");
    let mut body: RouteBody = crate::street::read(json!({"waypoints": [a, b], "mode": "bike"})).unwrap();
    body.street.as_mut().unwrap().params = mild_p.clone();
    body.customize = CustomizeAccess::Public;
    app.route(&body).unwrap();
    app.route(&body).unwrap();
    assert_eq!(runner(&app).preparing_count(&region), 0);
    app.route(&body).unwrap();
    settle(&app);
    let mk = key(&app, &mild_p);
    assert!(cache(&app).has(&mk));
    assert_eq!(cache(&app).origin_of(&mk), Some(Origin::Public));
    assert_eq!(app.maps[0].estimate_of(&mild_p), "own");

    // Rolling 1-hour TTL expiration in the hit tracker.
    let t0 = Instant::now();
    assert!(!runner(&app).record_public_hit_at(&region, "0000000000000001", t0));
    assert!(!runner(&app).record_public_hit_at(&region, "0000000000000001", t0 + Duration::from_secs(1800)));
    // t0 expired (> 3600 s ago), so only t0+1800 and t0+3700 remain (2 < 3).
    assert!(!runner(&app).record_public_hit_at(&region, "0000000000000001", t0 + Duration::from_secs(3700)));
    // Third hit within the rolling window promotes!
    assert!(runner(&app).record_public_hit_at(&region, "0000000000000001", t0 + Duration::from_secs(3800)));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// A public key whose `Keys::refuse` refuses `Capability::CUSTOMIZE` never
/// triggers customization on routes or `POST /v1/profiles/prepare`. An allowed
/// public key can queue customization directly via `POST /v1/profiles/prepare`
/// (under `Origin::Public` isolation, without populating `Map::custom` on a
/// miss) and can also earn it via qualifying `/v1/route` hits reaching
/// `public_hits`.
#[tokio::test]
async fn capability_gate_blocks_unauthorized_public_keys_and_allows_authorized_ones() {
    let dir = scratch("pub-cap");
    let g = wide_town();
    let pool = write_pool(g, &dir.join("map"), POOL);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [(region.clone(), 4)].into_iter().collect(),
        keep_free: 0,
        threads: 2,
        per_hour: 6,
        lock_file: None,
        memory_margin: 0,
        after_settled: customizer::AFTER_SETTLED,
        public_hits: 3,
        public_per_hour: None,
        ..Settings::default()
    };
    let mut store = clients::Store::defaults();
    for (id, plan, key) in [
        ("internal-client", "internal", "internal-secret"),
        ("allowed-pub", "standard", "allowed-secret"),
        ("blocked-cust", "standard", "blocked-cust-secret"),
        ("blocked-prefs", "standard", "blocked-prefs-secret"),
    ] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, clients::hash(key)).unwrap();
    }
    let path = dir.join("clients.json");
    store.write(&path).unwrap();
    let mut app = App::of(map).with_clients(path).unwrap().with_customizer(&settings).unwrap();
    let inner = app.client_keys().clone();
    let refused = HashMap::from([
        ("blocked-cust".to_string(), vec![gates::Capability::CUSTOMIZE]),
        ("blocked-prefs".to_string(), vec![gates::Capability::PREFERENCES]),
    ]);
    app = app.with_key_source(Arc::new(GatedKeys { inner, refused }));
    if let Some(c) = &app.maps[0].cache {
        c.set_in_use(Duration::ZERO);
    }
    let app = Arc::new(app);

    let wide_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (a, b) = (at(g, 0, 0.2).point, at(g, g.n_edges() as u32 - 1, 0.8).point);
    let mut route = wide_body.clone();
    route["waypoints"] = json!([a, b]);

    // Blocked from CUSTOMIZE: 5 qualifying long routes and prepare enqueue nothing.
    for _ in 0..5 {
        let (status, out) = call_as(&app, paths::ROUTE, route.clone(), Some("blocked-cust-secret")).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(out["profile"]["estimate"], "none");
    }
    let (status, out) = call_as(&app, paths::PREPARE, wide_body.clone(), Some("blocked-cust-secret")).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("none")));
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert_eq!(runner(&app).public_tracked_count(), 0);
    assert!(cache(&app).is_empty());

    // Blocked from PREFERENCES: prepare is refused with 403 not_in_plan without queueing.
    let (status, out) = call_as(&app, paths::PREPARE, wide_body.clone(), Some("blocked-prefs-secret")).await;
    assert_eq!(status, 403, "{out}");
    assert_eq!(out["code"], "not_in_plan");
    assert_eq!(out["feature"], "preferences");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert!(cache(&app).is_empty());

    // Allowed public key queues directly via `/v1/profiles/prepare` under `Origin::Public`
    // without inserting into `Map::custom` LRU or the route hit tracker.
    let before_lru = app.maps[0].custom_metrics();
    let (go, entered) = hold(&app);
    let (status, out) = call_as(&app, paths::PREPARE, wide_body.clone(), Some("allowed-secret")).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("preparing")), "{out}");
    assert_eq!(app.maps[0].custom_metrics(), before_lru, "public prepare must not insert into Map::custom LRU");
    assert_eq!(runner(&app).public_tracked_count(), 0);
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    release(&app);
    drop(go);
    settle(&app);
    let k = key(&app, &wide());
    assert!(cache(&app).has(&k));
    assert_eq!(cache(&app).origin_of(&k), Some(Origin::Public));
    // Once built, prepare reports `own` to any key without inserting into `Map::custom`.
    let before_own_lru = app.maps[0].custom_metrics();
    let (status, out) = call_as(&app, paths::PREPARE, wide_body, Some("allowed-secret")).await;
    assert_eq!((status, out["estimate"].clone()), (202, json!("own")));
    assert_eq!(app.maps[0].custom_metrics(), before_own_lru);

    // Allowed public key still earns customization via 3 qualifying `/v1/route` hits
    // on a separate custom profile (consuming the second of `public_per_hour = 2`).
    runner(&app).after_settled.store(0, Ordering::Relaxed);
    let second_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 4}});
    let mut second_route = second_body.clone();
    second_route["waypoints"] = json!([a, b]);
    for _ in 0..2 {
        let (status, out) = call_as(&app, paths::ROUTE, second_route.clone(), Some("allowed-secret")).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(runner(&app).preparing_count(&region), 0);
    }
    let (go, entered) = hold(&app);
    let (status, out) = call_as(&app, paths::ROUTE, second_route, Some("allowed-secret")).await;
    assert_eq!(status, 200, "{out}");
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    release(&app);
    drop(go);
    settle(&app);
    let second_k = key(&app, &custom(json!({"parks": 5, "vibrant": 4})));
    assert!(cache(&app).has(&second_k));
    assert_eq!(cache(&app).origin_of(&second_k), Some(Origin::Public));

    // Once the 2/hr public budget is spent, another public prepare is refused cleanly
    // without polluting `Map::custom` LRU, while an internal key still queues immediately.
    let third_body = json!({"profile": "safer", "preferences": {"parks": 5, "sights": 5}});
    let before_lru = app.maps[0].custom_metrics();
    let (status, out) = call_as(&app, paths::PREPARE, third_body.clone(), Some("allowed-secret")).await;
    assert_eq!(status, 202, "{out}");
    assert_ne!(out["estimate"], "preparing", "{out}");
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert_eq!(app.maps[0].custom_metrics(), before_lru);

    let (status, out) = call_as(&app, paths::PREPARE, third_body, Some("internal-secret")).await;
    assert_eq!(status, 202);
    assert!(matches!(out["estimate"].as_str(), Some("preparing" | "own")), "{out}");
    settle(&app);
    let third_k = key(&app, &custom(json!({"parks": 5, "sights": 5})));
    assert_eq!(cache(&app).origin_of(&third_k), Some(Origin::Internal));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Public `POST /v1/profiles/prepare` cannot evict an internal cache entry and
/// never populates `Map::custom` when refused.
#[tokio::test]
async fn public_prepare_cannot_evict_internal_cache_entry() {
    let dir = scratch("pub-prep-evict");
    let app = served_graph_public(wide_town(), &dir, 1, 0, 6, true, (3, Some(2)));
    cache(&app).set_in_use(Duration::ZERO);
    let internal_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}});
    let (status, _) = call_as(&app, paths::PREPARE, internal_body, Some("internal-secret")).await;
    assert_eq!(status, 202);
    settle(&app);
    let ik = key(&app, &wide());
    assert_eq!(cache(&app).origin_of(&ik), Some(Origin::Internal));

    let before_lru = app.maps[0].custom_metrics();
    let pub_body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 4}});
    let (status, out) = call_as(&app, paths::PREPARE, pub_body, Some("standard-secret")).await;
    assert_eq!(status, 202, "{out}");
    assert_ne!(out["estimate"], "preparing");
    assert_eq!(cache(&app).origin_of(&ik), Some(Origin::Internal));
    assert_eq!(app.maps[0].custom_metrics(), before_lru);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Flooding 500 unique custom profiles stays strictly bounded (`<= MAX_PUBLIC_TRACKED`)
/// and enqueues 0 jobs; flooding refused public requests also keeps the public
/// refusal table bounded and never blocks internal callers on the same key.
#[test]
fn public_spam_flood_stays_bounded_and_enqueues_zero_jobs() {
    let dir = scratch("pub-flood");
    let app = served_public(&dir, 4, 0, 6, false, 3, Some(1));
    let region = app.maps[0].region().to_string();
    let c = cache(&app);

    for i in 0..500usize {
        let mut p = wide();
        p.park_factor += (i as f32) * 0.001;
        let k = key(&app, &p);
        assert!(!c.record_public_hit(&k, &p, false));
        assert!(runner(&app).public_tracked_count() <= customizer::MAX_PUBLIC_TRACKED);
    }
    assert_eq!(runner(&app).public_tracked_count(), customizer::MAX_PUBLIC_TRACKED);
    assert_eq!(runner(&app).preparing_count(&region), 0);
    assert!(c.is_empty());

    // Exhaust the 1/hr public quota, then flood 400 distinct public prepares.
    let first = wide();
    assert!(c.request_with_origin(&key(&app, &first), &first, false, Origin::Public));
    settle(&app);
    let mut refused_profile = None;
    for i in 1..=400usize {
        let mut p = wide();
        p.vibrant_factor += (i as f32) * 0.001;
        let k = key(&app, &p);
        assert!(!c.request_with_origin(&k, &p, false, Origin::Public));
        if i == 400 {
            refused_profile = Some((k, p));
        }
    }
    assert!(c.status.lock().unwrap().public_tried.len() <= customizer::MAX_PUBLIC_TRACKED);

    // An internal caller asking for the exact key just refused to public is NOT blocked!
    let (rk, rp) = refused_profile.unwrap();
    assert!(c.request(&rk, &rp), "public refusal cooldown must never suppress internal callers");
    settle(&app);
    assert!(c.has(&rk));
    assert_eq!(c.origin_of(&rk), Some(Origin::Internal));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Hourly quota isolation: public jobs cap at `public_per_hour` while internal
/// jobs continue to enqueue and build freely up to `per_hour`.
#[test]
fn public_hourly_quota_is_isolated_from_internal_budget() {
    let dir = scratch("pub-quota");
    // per_hour = 6, auto public_per_hour = 6 / 3 = 2 -> internal retains 4 guaranteed slots.
    let app = served_public(&dir, 8, 0, 6, false, 1, None);
    assert_eq!(runner(&app).public_per_hour(), 2);
    let c = cache(&app);
    let prof = |i: usize| {
        let mut p = wide();
        p.park_factor += (i as f32) * 0.05;
        p
    };

    // Public jobs 1 and 2 succeed; public job 3 is refused.
    for i in 0..2 {
        let p = prof(i);
        assert!(c.request_with_origin(&key(&app, &p), &p, false, Origin::Public), "public {i}");
    }
    let p3 = prof(2);
    assert!(!c.request_with_origin(&key(&app, &p3), &p3, false, Origin::Public), "public hourly cap reached");
    assert_eq!(c.health()["publicRefused"], 1);

    // Internal jobs 3..=6 still succeed freely!
    for i in 3..7 {
        let p = prof(i);
        assert!(c.request(&key(&app, &p), &p), "internal {i} must have reserved hourly budget");
    }
    // 7th total job hits server-wide per_hour = 6.
    let p7 = prof(7);
    assert!(!c.request(&key(&app, &p7), &p7), "total server per_hour reached");
    settle(&app);
    assert_eq!(c.len(), 6);
    assert_eq!(c.health()["made"], 6);
    assert_eq!(c.health()["publicMade"], 2);

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Queue priority and reserve isolation:
/// - Public jobs can fill at most `PUBLIC_QUEUE` (half of `QUEUE`), reserving
///   the rest for internal jobs.
/// - Execution order is strictly Internal wide > Public wide > Internal mild > Public mild.
/// - An internal request for an already-queued public job upgrades it in place.
#[test]
fn queue_reserves_half_for_internal_and_orders_by_priority() {
    let dir = scratch("pub-queue");
    let app = served_public(&dir, customizer::MAX_FILES, 0, usize::MAX, false, 1, None);
    let c = cache(&app);
    let (go, entered) = hold(&app);

    let prof = |base: Params, i: usize| {
        let mut p = base;
        p.park_factor += (i as f32) * 0.02;
        p
    };
    let mild_base = custom(json!({"busy": 0.2}));

    // Occupy the worker with one running job.
    let running = prof(wide(), 0);
    assert!(c.request(&key(&app, &running), &running));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();

    // Fill PUBLIC_QUEUE (4) waiting slots with public jobs; 5th public job is refused!
    let mut pub_keys = Vec::new();
    for i in 1..=customizer::PUBLIC_QUEUE {
        let p = prof(wide(), i);
        let k = key(&app, &p);
        assert!(c.request_with_origin(&k, &p, false, Origin::Public), "public slot {i}");
        pub_keys.push((k, p));
    }
    let extra_pub = prof(wide(), 99);
    assert!(
        !c.request_with_origin(&key(&app, &extra_pub), &extra_pub, false, Origin::Public),
        "public queue cap must reserve half of QUEUE for internal"
    );

    // Internal jobs still take the remaining QUEUE - PUBLIC_QUEUE slots!
    let mut int_keys = Vec::new();
    for i in 10..10 + (customizer::QUEUE - customizer::PUBLIC_QUEUE) {
        let p = prof(wide(), i);
        let k = key(&app, &p);
        assert!(c.request(&k, &p), "internal slot {i} must be reserved");
        int_keys.push(k);
    }
    // Check queue order: all internal wide jobs are ahead of all public wide jobs!
    {
        let q = runner(&app).queue.lock().unwrap();
        let queued: Vec<&str> = q.jobs.iter().map(|j| j.key.as_str()).collect();
        let want: Vec<&str> = int_keys.iter().map(String::as_str).chain(pub_keys.iter().map(|(k, _)| k.as_str())).collect();
        assert_eq!(queued, want, "internal wide must precede public wide");
    }
    release(&app);
    drop(go);
    settle(&app);

    // Now test all 4 priority tiers queued in reverse order:
    // Public mild, Internal mild, Public wide, Internal wide -> must order IW, PW, IM, PM.
    let (go, entered) = hold(&app);
    let blocker = prof(wide(), 200);
    assert!(c.request(&key(&app, &blocker), &blocker));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();

    let pm = prof(mild_base.clone(), 1);
    let im = prof(mild_base.clone(), 2);
    let pw = prof(wide(), 201);
    let iw = prof(wide(), 202);
    let (k_pm, k_im, k_pw, k_iw) = (key(&app, &pm), key(&app, &im), key(&app, &pw), key(&app, &iw));

    assert!(c.request_with_origin(&k_pm, &pm, true, Origin::Public));
    assert!(c.request_with_origin(&k_im, &im, true, Origin::Internal));
    assert!(c.request_with_origin(&k_pw, &pw, false, Origin::Public));
    assert!(c.request_with_origin(&k_iw, &iw, false, Origin::Internal));
    {
        let q = runner(&app).queue.lock().unwrap();
        let order: Vec<&str> = q.jobs.iter().map(|j| j.key.as_str()).collect();
        assert_eq!(order, vec![k_iw.as_str(), k_pw.as_str(), k_im.as_str(), k_pm.as_str()]);
    }

    // Upgrading an already-queued public mild job to internal wide moves it ahead without duplicating!
    let accepted_before = runner(&app).queue.lock().unwrap().accepted.len();
    assert!(c.request_with_origin(&k_pm, &pm, false, Origin::Internal));
    {
        let q = runner(&app).queue.lock().unwrap();
        assert_eq!(q.accepted.len(), accepted_before, "upgrade must not double-count accepted");
        let order: Vec<&str> = q.jobs.iter().map(|j| j.key.as_str()).collect();
        assert_eq!(order, vec![k_iw.as_str(), k_pm.as_str(), k_pw.as_str(), k_im.as_str()]);
    }
    release(&app);
    drop(go);
    settle(&app);
    assert_eq!(c.origin_of(&k_pm), Some(Origin::Internal));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Cache eviction isolation:
/// - Public jobs can NEVER evict internal files (even idle ones).
/// - Public jobs CAN evict idle public files.
/// - Internal jobs evict idle public files FIRST before idle internal files
///   (even when the public file was used more recently!).
#[test]
fn cache_eviction_protects_internal_from_public_and_evicts_public_first() {
    let dir = scratch("pub-evict");
    let app = served_public(&dir, 2, 0, usize::MAX, false, 1, None);
    let c = cache(&app);
    let [i1, i2, p1, p2, p3, i3] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0].map(|l| {
        let mut p = wide();
        p.park_factor += l * 0.05;
        p
    });
    let [ki1, ki2, kp1, kp2, kp3, ki3] = [&i1, &i2, &p1, &p2, &p3, &i3].map(|p| key(&app, p));

    // 1. Fill cache completely with internal files: public MUST NOT evict either!
    assert!(c.request(&ki1, &i1));
    settle(&app);
    assert!(c.request(&ki2, &i2));
    settle(&app);
    assert!(c.has(&ki1) && c.has(&ki2));
    assert!(!c.request_with_origin(&kp1, &p1, false, Origin::Public), "public cannot evict internal");
    assert!(!c.request_with_origin(&kp1, &p1, true, Origin::Public), "public mild cannot evict internal");
    assert!(c.evict(&ki1, Origin::Public, false).is_err(), "direct evict enforces isolation too");
    assert!(c.has(&ki1) && c.has(&ki2) && !c.has(&kp1));

    // 2. Evict i2 to leave 1 internal + 1 free slot; public takes the free slot,
    //    then a second public job evicts ONLY the public slot, never i1!
    assert!(c.evict(&ki2, Origin::Internal, false).is_ok());
    assert!(c.request_with_origin(&kp2, &p2, false, Origin::Public));
    settle(&app);
    assert!(c.has(&ki1) && c.has(&kp2));
    assert_eq!(c.origin_of(&ki1), Some(Origin::Internal));
    assert_eq!(c.origin_of(&kp2), Some(Origin::Public));

    // Touch p2 so p2 is MORE recently used than i1 (i1 is LRU).
    drop(app.maps[0].metric(&p2));
    // Public p3 still evicts p2 (Public), NOT i1 (Internal, even though i1 is LRU)!
    assert!(c.request_with_origin(&kp3, &p3, false, Origin::Public));
    settle(&app);
    assert!(c.has(&ki1) && c.has(&kp3) && !c.has(&kp2), "public rotates among public slots only");

    // 3. Touch p3 so p3 is MORE recently used than i1. Now internal i3 arrives:
    //    internal MUST evict idle public p3 FIRST before idle internal i1!
    drop(app.maps[0].metric(&p3));
    assert!(c.request(&ki3, &i3));
    settle(&app);
    assert!(c.has(&ki1) && c.has(&ki3) && !c.has(&kp3), "internal evicts idle public before idle internal");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Restart persistence: `"origin": "public"` survives `Cache::open` reload,
/// legacy files without `"origin"` load as `Origin::Internal`, and post-restart
/// eviction and file-count trimming respect the reloaded origins.
#[test]
fn public_origin_persists_across_cache_reopen() {
    let dir = scratch("pub-restart");
    let app = served_public(&dir, 2, 0, usize::MAX, false, 1, None);
    let region = app.maps[0].region().to_string();
    let pool = app.maps[0].hierarchy().unwrap().clone();
    let g = town();
    let c = cache(&app);

    let [int_p, pub_p, pub_new] = [1.0, 2.0, 3.0].map(|l| {
        let mut p = wide();
        p.park_factor += l * 0.05;
        p
    });
    let (k_int, k_pub, k_new) = (key(&app, &int_p), key(&app, &pub_p), key(&app, &pub_new));

    assert!(c.request(&k_int, &int_p));
    settle(&app);
    assert!(c.request_with_origin(&k_pub, &pub_p, false, Origin::Public));
    settle(&app);
    assert_eq!(read_meta_origin(&c.dir().join(format!("{k_int}.w"))).as_deref(), Some("internal"));
    assert_eq!(read_meta_origin(&c.dir().join(format!("{k_pub}.w"))).as_deref(), Some("public"));
    runner(&app).shutdown(Duration::from_secs(5));

    // Reopen cache with files = 2 and public enabled: both origins must survive reload!
    let runner2 = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
    let (reopened, _) = customizer::Cache::open(&region, &dir.join("potentials"), 2, g, pool.clone(), runner2.clone(), Default::default()).unwrap();
    reopened.set_in_use(Duration::ZERO);
    assert_eq!(reopened.len(), 2);
    assert_eq!(reopened.origin_of(&k_int), Some(Origin::Internal));
    assert_eq!(reopened.origin_of(&k_pub), Some(Origin::Public));
    assert_eq!(reopened.public_len(), 1);

    // After restart, a public job can evict the reloaded public file, never the internal one.
    assert!(reopened.request_with_origin(&k_new, &pub_new, false, Origin::Public));
    let t = Instant::now();
    while runner2.preparing_count(&region) > 0 {
        assert!(t.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reopened.has(&k_int) && reopened.has(&k_new) && !reopened.has(&k_pub));
    assert_eq!(reopened.origin_of(&k_new), Some(Origin::Public));
    runner2.shutdown(Duration::from_secs(5));

    // Reopen with files = 1: trimming drops the public file and keeps the internal file.
    let runner3 = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
    let (trimmed, removed) = customizer::Cache::open(&region, &dir.join("potentials"), 1, g, pool.clone(), runner3.clone(), Default::default()).unwrap();
    assert_eq!(trimmed.len(), 1);
    assert!(trimmed.has(&k_int) && !trimmed.has(&k_new));
    assert_eq!(removed.len(), 1);
    runner3.shutdown(Duration::from_secs(5));

    // Legacy file without `"origin"` in meta loads as Origin::Internal.
    let legacy_dir = dir.join("legacy");
    let runner4 = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
    let (legacy, _) = customizer::Cache::open(&region, &legacy_dir, 2, g, pool.clone(), runner4.clone(), Default::default()).unwrap();
    let prof = sidewinder_core::hierarchy::weights::Profile::of(g, "custom", &int_p);
    let cust = sidewinder_core::hierarchy::weights::customize(g, pool.topology(), pool.down.as_deref().unwrap(), &prof);
    let legacy_path = legacy.dir().join(format!("{}.w", prof.key_hash()));
    sidewinder_core::hierarchy::weights::write(&legacy_path, g, &pool.id, &prof, &cust, &json!({"by": "server"})).unwrap();
    drop(legacy);
    let (legacy_reloaded, _) = customizer::Cache::open(&region, &legacy_dir, 2, g, pool, runner4.clone(), Default::default()).unwrap();
    assert_eq!(legacy_reloaded.origin_of(&prof.key_hash()), Some(Origin::Internal));
    runner4.shutdown(Duration::from_secs(5));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Public mild jobs have their own hourly cap strictly below `mild_per_hour`,
/// so public mild jobs can never starve internal mild jobs even at small
/// `per_hour` values (`per_hour == 2` and `per_hour == 6`).
#[test]
fn public_mild_quota_never_starves_internal_mild_jobs() {
    // Case 1: per_hour = 2 -> mild_per_hour = 1, public_per_hour = 1, public_mild_per_hour = 0.
    // Public mild is refused while public wide and internal mild both succeed.
    let dir2 = scratch("pub-mild-2");
    let app2 = served_public(&dir2, 4, 0, 2, false, 1, None);
    assert_eq!(runner(&app2).public_per_hour(), 1);
    assert_eq!(runner(&app2).public_mild_per_hour(), 0);
    let c2 = cache(&app2);
    let m1 = custom(json!({"busy": 0.2}));
    let m2 = custom(json!({"busy": 0.25}));
    let w1 = wide();
    assert!(
        !c2.request_with_origin(&key(&app2, &m1), &m1, true, Origin::Public),
        "public mild must yield when mild_per_hour == 1"
    );
    assert!(
        c2.request_with_origin(&key(&app2, &w1), &w1, false, Origin::Public),
        "public wide still allowed"
    );
    assert!(c2.request_as(&key(&app2, &m2), &m2, true), "internal mild retains its dedicated slot");
    settle(&app2);
    assert!(c2.has(&key(&app2, &w1)) && c2.has(&key(&app2, &m2)) && !c2.has(&key(&app2, &m1)));
    std::fs::remove_dir_all(&dir2).unwrap();

    // Case 2: per_hour = 6 -> mild_per_hour = 3, public_per_hour = 2, public_mild_per_hour = 1.
    // Public takes at most 1 mild (and 1 wide); internal still takes 2 mild slots.
    let dir6 = scratch("pub-mild-6");
    let app6 = served_public(&dir6, 8, 0, 6, false, 1, None);
    assert_eq!(runner(&app6).public_per_hour(), 2);
    assert_eq!(runner(&app6).public_mild_per_hour(), 1);
    let c6 = cache(&app6);
    let [pm1, pm2, im1, im2] = [0.2, 0.25, 0.3, 0.35].map(|b| custom(json!({"busy": b})));
    assert!(c6.request_with_origin(&key(&app6, &pm1), &pm1, true, Origin::Public));
    assert!(
        !c6.request_with_origin(&key(&app6, &pm2), &pm2, true, Origin::Public),
        "second public mild must be refused at public_mild_per_hour == 1"
    );
    assert!(
        c6.request_with_origin(&key(&app6, &w1), &w1, false, Origin::Public),
        "public wide takes 2nd public slot"
    );
    assert!(c6.request_as(&key(&app6, &im1), &im1, true), "internal mild 1");
    assert!(c6.request_as(&key(&app6, &im2), &im2, true), "internal mild 2");
    settle(&app6);
    assert!(c6.has(&key(&app6, &pm1)) && !c6.has(&key(&app6, &pm2)));
    assert!(c6.has(&key(&app6, &im1)) && c6.has(&key(&app6, &im2)));
    std::fs::remove_dir_all(&dir6).unwrap();
}

/// A public job queued while a cache slot is free, whose slot is then taken by
/// internal files before `make()` executes, refuses cleanly without evicting
/// any internal file and without poisoning internal `s.tried`.
#[test]
fn queued_public_job_refuses_cleanly_when_cache_fills_with_internal_before_make() {
    let dir = scratch("pub-race-fill");
    let app = served_public(&dir, 2, 0, usize::MAX, false, 1, None);
    let c = cache(&app);
    let [i1, i2, p1] = [1.0, 2.0, 3.0].map(|l| {
        let mut p = wide();
        p.park_factor += l * 0.05;
        p
    });
    let (ki1, ki2, kp1) = (key(&app, &i1), key(&app, &i2), key(&app, &p1));

    // Slot 1 filled by i1; slot 2 still free.
    assert!(c.request(&ki1, &i1));
    settle(&app);
    assert_eq!(c.len(), 1);

    // Hold i2 while running; slot 2 is still free so p1 (Public) enqueues!
    let (go, entered) = hold(&app);
    assert!(c.request(&ki2, &i2));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(c.request_with_origin(&kp1, &p1, false, Origin::Public), "slot 2 still free at enqueue time");

    // Release i2: i2 fills slot 2 -> cache is now [i1 (Internal), i2 (Internal)].
    // Next, p1 runs `make()` and must refuse cleanly without touching i1 or i2!
    release(&app);
    drop(go);
    settle(&app);
    assert!(c.has(&ki1) && c.has(&ki2) && !c.has(&kp1));
    assert_eq!(c.health()["publicRefused"], 1);
    assert!(!c.status.lock().unwrap().tried.contains_key(&kp1), "internal cooldown must not be poisoned");
    assert!(c.status.lock().unwrap().public_tried.contains_key(&kp1));

    // Internal caller immediately asking for kp1 succeeds (not poisoned by public refusal).
    assert!(c.request(&kp1, &p1));
    settle(&app);
    assert!(c.has(&kp1));
    assert_eq!(c.origin_of(&kp1), Some(Origin::Internal));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// In-flight promotion of a running public job to internal:
/// 1. `Made::Done`: writes `"origin": "internal"` to disk so it survives `Cache::open`.
/// 2. `Made::Deferred`: retains `Origin::Internal` atomically across re-queue.
/// 3. `Made::Refused`: never poisons internal `s.tried` and re-runs as `Origin::Internal`.
#[test]
fn running_public_job_promoted_to_internal_persists_defers_and_never_poisons_internal_cooldown() {
    let dir = scratch("pub-inflight-promo");
    let app = served_public(&dir, 2, 0, usize::MAX, false, 1, None);
    let region = app.maps[0].region().to_string();
    let pool = app.maps[0].hierarchy().unwrap().clone();
    let g = town();
    let c = cache(&app);

    // 1. Made::Done: hold running Public job at_level, promote to Internal, verify disk persistence!
    let p_done = wide();
    let k_done = key(&app, &p_done);
    let (go, entered) = hold(&app);
    assert!(c.request_with_origin(&k_done, &p_done, false, Origin::Public));
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(c.request(&k_done, &p_done), "internal promotes running public job");
    release(&app);
    drop(go);
    settle(&app);
    assert_eq!(c.origin_of(&k_done), Some(Origin::Internal));
    assert_eq!(
        read_meta_origin(&c.dir().join(format!("{k_done}.w"))).as_deref(),
        Some("internal"),
        "in-flight promotion must persist as internal on disk"
    );
    // Verify it reloads as Origin::Internal after restart.
    let check_runner = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
    let (reopened, _) = customizer::Cache::open(&region, &dir.join("potentials"), 2, g, pool.clone(), check_runner.clone(), Default::default()).unwrap();
    assert_eq!(reopened.origin_of(&k_done), Some(Origin::Internal));
    check_runner.shutdown(Duration::from_secs(5));

    // 2. Made::Deferred: pause inside probe while Public mild job is running,
    //    promote to Internal wide, let probe return Err (Deferred), and verify
    //    the re-queued job retains Origin::Internal and mild == false atomically!
    let p_def = custom(json!({"busy": 0.2}));
    let k_def = key(&app, &p_def);
    let (probe_in_tx, probe_in_rx) = mpsc::channel::<()>();
    let (probe_go_tx, probe_go_rx) = mpsc::channel::<()>();
    let probe_go_rx = Mutex::new(probe_go_rx);
    *runner(&app).probe.lock().unwrap() = Arc::new(move |_| {
        let _ = probe_in_tx.send(());
        let _ = probe_go_rx.lock().unwrap().recv();
        Err("test deferral".into())
    });
    assert!(c.request_with_origin(&k_def, &p_def, true, Origin::Public));
    probe_in_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // Promote while running inside probe!
    assert!(c.request(&k_def, &p_def));
    probe_go_tx.send(()).unwrap();
    let t = Instant::now();
    loop {
        let q = runner(&app).queue.lock().unwrap();
        if q.running.is_none() && q.jobs.iter().any(|j| j.key == k_def) {
            let job = q.jobs.iter().find(|j| j.key == k_def).unwrap();
            assert_eq!(job.origin, Origin::Internal, "deferred job must retain Internal promotion");
            assert_eq!(
                job.kind,
                customizer::JobKind::Weights { mild: false },
                "deferred job must retain wide promotion"
            );
            break;
        }
        drop(q);
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    // Restore probe and wake deferred job: completes and persists as Internal.
    *runner(&app).probe.lock().unwrap() = Arc::new(|_| Ok(()));
    {
        let mut q = runner(&app).queue.lock().unwrap();
        for j in &mut q.jobs {
            j.ready = Instant::now();
        }
        runner(&app).wake.notify_all();
    }
    settle(&app);
    assert!(c.has(&k_def));
    assert_eq!(c.origin_of(&k_def), Some(Origin::Internal));
    assert_eq!(read_meta_origin(&c.dir().join(format!("{k_def}.w"))).as_deref(), Some("internal"));

    // 3. Made::Refused on a running Public job never poisons internal `s.tried`,
    //    and promoting a running Public job while cache fills with internal files
    //    lets it succeed as `Origin::Internal` instead of failing under public eviction rules.
    let mut p_ref = wide();
    p_ref.park_factor += 0.25;
    let k_ref = key(&app, &p_ref);
    assert!(c.evict(&k_def, Origin::Internal, false).is_ok());
    let (p2_in_tx, p2_in_rx) = mpsc::channel::<()>();
    let (p2_go_tx, p2_go_rx) = mpsc::channel::<()>();
    let p2_go_rx = Mutex::new(p2_go_rx);
    let fired = std::sync::atomic::AtomicBool::new(false);
    *runner(&app).probe.lock().unwrap() = Arc::new(move |_| {
        if !fired.swap(true, Ordering::SeqCst) {
            let _ = p2_in_tx.send(());
            let _ = p2_go_rx.lock().unwrap().recv();
        }
        Ok(())
    });
    assert!(c.request_with_origin(&k_ref, &p_ref, false, Origin::Public));
    p2_in_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // Promote `k_ref` while running inside `probe`, then release: `make()` picks up
    // `Origin::Internal` via `running_effective` and persists `"origin": "internal"`.
    assert!(c.request(&k_ref, &p_ref), "internal promotes running public job");
    p2_go_tx.send(()).unwrap();
    settle(&app);
    assert!(c.has(&k_ref));
    assert_eq!(c.origin_of(&k_ref), Some(Origin::Internal));
    assert_eq!(read_meta_origin(&c.dir().join(format!("{k_ref}.w"))).as_deref(), Some("internal"));
    assert!(!c.status.lock().unwrap().tried.contains_key(&k_ref));

    // Also verify an expired Public job (`Made::Refused(Origin::Public, ...)`) never
    // poisons internal `s.tried`, so an internal caller immediately succeeds on the same key.
    let mut p_exp = wide();
    p_exp.park_factor += 0.55;
    let k_exp = key(&app, &p_exp);
    *runner(&app).probe.lock().unwrap() = Arc::new(|_| Ok(()));
    let (go3, entered3) = hold(&app);
    let mut blocker = wide();
    blocker.park_factor += 0.45;
    assert!(c.request(&key(&app, &blocker), &blocker));
    entered3.recv_timeout(Duration::from_secs(10)).unwrap();
    {
        let mut q = runner(&app).queue.lock().unwrap();
        q.jobs.push_back(customizer::Job {
            cache: c.clone(),
            kind: customizer::JobKind::Weights { mild: false },
            origin: Origin::Public,
            key: k_exp.clone(),
            params: p_exp.clone(),
            ready: Instant::now(),
            first_deferred: Some(Instant::now() - Duration::from_secs(7200)),
        });
    }
    release(&app);
    drop(go3);
    settle(&app);
    assert!(!c.has(&k_exp));
    assert!(
        !c.status.lock().unwrap().tried.contains_key(&k_exp),
        "expired public job must never poison internal s.tried"
    );
    assert!(c.status.lock().unwrap().public_tried.contains_key(&k_exp));
    assert!(c.request(&k_exp, &p_exp), "internal caller succeeds immediately after public refusal");
    settle(&app);
    assert!(c.has(&k_exp));
    assert_eq!(c.origin_of(&k_exp), Some(Origin::Internal));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Corrupt or non-string `"origin"` metadata values in `.w` files default safely
/// to `Origin::Internal` on `Cache::open`.
#[test]
fn corrupt_or_non_string_origin_metadata_defaults_to_internal() {
    let dir = scratch("pub-corrupt-meta");
    let g = town();
    let pool = write_pool(g, &dir.join("map"), POOL);
    let runner = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
    let (init_cache, _) = customizer::Cache::open("corrupt", &dir.join("potentials"), 8, g, pool.clone(), runner.clone(), Default::default()).unwrap();
    let cache_dir = init_cache.dir().to_path_buf();
    drop(init_cache);

    let bad_origins = [json!(123), json!(true), json!({"nested": "public"}), json!(null), json!("unknown")];
    let mut keys = Vec::new();
    for (i, bad) in bad_origins.iter().enumerate() {
        let mut p = wide();
        p.park_factor += (i as f32 + 1.0) * 0.05;
        let prof = sidewinder_core::hierarchy::weights::Profile::of(g, "custom", &p);
        let cust = sidewinder_core::hierarchy::weights::customize(g, pool.topology(), pool.down.as_deref().unwrap(), &prof);
        let k = prof.key_hash();
        let path = cache_dir.join(format!("{k}.w"));
        sidewinder_core::hierarchy::weights::write(&path, g, &pool.id, &prof, &cust, &json!({"by": "server", "origin": bad})).unwrap();
        keys.push(k);
    }

    let (reopened, _) = customizer::Cache::open("corrupt", &dir.join("potentials"), 8, g, pool, runner.clone(), Default::default()).unwrap();
    assert_eq!(reopened.len(), keys.len());
    assert_eq!(reopened.public_len(), 0);
    for k in &keys {
        assert_eq!(reopened.origin_of(k), Some(Origin::Internal), "bad origin for {k} must default to Internal");
    }
    runner.shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// On-demand scalar `.w` customization works on a stripped (`--no-down`)
/// hierarchy without downward topology: `Cache::open` and `App::with_customizer`
/// start cleanly, customize custom profiles on demand, and serve exact routes.
#[test]
fn customizer_works_on_serving_hier_without_downward_topology() {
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
    let id = h.id();
    for name in ["safer", "direct"] {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize_basic(g, &h, &profile);
        weights::write(&weights::path_for(&hier, &profile), g, &id, &profile, &c, &json!({})).unwrap();
    }
    let pool = Arc::new(Pool::load(&hier, g).unwrap());
    assert!(!pool.has_down());
    assert_eq!(pool.profiles.len(), 2);
    assert!(pool.order_if_loaded().is_none());

    // App::with_customizer enables the customizer on the --no-down region and customizes on demand.
    let map = Map::new(g).with_hierarchy(Some(pool.clone()));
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
        public_hits: 0,
        public_per_hour: None,
        ..Settings::default()
    };
    let app = App::of(map).with_customizer(&settings).unwrap();
    assert!(app.maps[0].cache.is_some());
    assert!(app.customizer.is_some());

    let p = wide();
    let k = key(&app, &p);
    let plain = App::of(Map::new(g));
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let mut body: RouteBody = crate::street::read(json!({"waypoints": [a, b], "mode": "bike"})).unwrap();
    body.street.as_mut().unwrap().params = p.clone();
    let baseline = plain.route(&body).unwrap();

    assert!(cache(&app).request(&k, &p));
    settle(&app);
    assert!(cache(&app).has_profile(&k, &p));
    assert_eq!(app.maps[0].estimate_of(&p), "own");
    assert!(pool.order_if_loaded().is_none(), "scalar customization must not populate Pool::order");
    let got = app.route(&body).unwrap();
    assert_eq!(got["distance"], baseline["distance"]);
    assert_eq!(got["geometry"]["coordinates"], baseline["geometry"]["coordinates"]);

    runner(&app).shutdown(Duration::from_secs(2));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With two regions enabled in customizer settings — one backed by a stripped
/// (`--no-down`) hierarchy and one backed by a full hierarchy — `with_customizer`
/// enables caches on both regions, customizes on both, and serves `/v1/health` cleanly.
#[tokio::test]
async fn mixed_regions_customizer_serves_both_stripped_and_full() {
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
    let id = h.id();
    for name in ["safer", "direct"] {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize_basic(g, &h, &profile);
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
        public_hits: 0,
        public_per_hour: None,
        ..Settings::default()
    };
    let app = Arc::new(App::of(map_a).with_map(map_b).with_customizer(&settings).unwrap());
    assert!(app.customizer.is_some());
    assert!(app.maps[0].cache.is_some(), "stripped region must have customizer on");
    assert!(app.maps[1].cache.is_some(), "full region must have customizer on");

    let p = wide();
    let k = key(&app, &p);
    assert!(app.maps[0].cache.as_ref().unwrap().request(&k, &p));
    assert!(app.maps[1].cache.as_ref().unwrap().request(&k, &p));
    let t = Instant::now();
    while runner(&app).preparing_count("region-a") > 0 || runner(&app).preparing_count("region-b") > 0 {
        assert!(t.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.maps[0].cache.as_ref().unwrap().has_profile(&k, &p));
    assert!(app.maps[1].cache.as_ref().unwrap().has_profile(&k, &p));

    let h_json = health(&app).await;
    assert_eq!(h_json["maps"].as_array().map(Vec::len), Some(2));
    assert_eq!(h_json["maps"][0]["region"], "region-a");
    assert_eq!(h_json["maps"][1]["region"], "region-b");

    runner(&app).shutdown(Duration::from_secs(2));
    std::fs::remove_dir_all(&dir).unwrap();
}
