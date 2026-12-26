//! Stage (c) on-demand custom-profile `.tt` server customizer tests:
//! end-to-end `POST /v1/profiles/prepare {"turnTable": true}`, `Map::custom`
//! cache coherence, route/matrix/detours parity, backward compatibility,
//! eligibility & `--no-down` enforcement, strict scalar-before-`.tt` priority,
//! public/internal isolation, two-phase eviction with `touch_tt` &
//! `is_mapping_shared`, disk guard, panic/cancel preservation, startup debris
//! sweep & reload, mid-build `rebuild.lock` cooperative yield, and opt-in
//! `tt_auto_hits`.

use super::*;
use crate::support::at;
use crate::town::{town, write_pool};
use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use sidewinder_core::hierarchy::turn_table;
use std::sync::mpsc;
use tower::ServiceExt;

const POOL: &[&str] = &["safer", "direct", "explore", "walk-direct", "bike-blank"];

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sidewinder-tt-customizer-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn custom_bike(prefs: Value) -> Params {
    sidewinder_core::preferences::resolve("bike", Some("safer"), Some(&prefs), Default::default())
        .unwrap()
        .params
}

fn wide_bike() -> Params {
    custom_bike(json!({"parks": 5, "vibrant": 5}))
}

fn tt_hash(g: &Graph, p: &Params) -> String {
    turn_table::Profile::of(g, "", p).unwrap().key_hash()
}

fn runner(app: &App) -> &Arc<Runner> {
    app.customizer.as_ref().expect("a customizer runner")
}

fn cache(app: &App) -> &Arc<Cache> {
    app.maps[0].cache.as_ref().expect("a region cache")
}

fn settle_all(app: &App) {
    let t = Instant::now();
    loop {
        let busy = app.maps.iter().any(|m| {
            let r = &m.region;
            runner(app).preparing_count(r) > 0 || runner(app).tt_preparing_count(r) > 0
        });
        if !busy {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "customizer never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hold_tt(app: &App) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (in_tx, in_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    *runner(app).tt_at_level.lock().unwrap() = Some(Arc::new(move || {
        let _ = in_tx.send(());
        let _ = go_rx.lock().unwrap().recv();
    }));
    (go_tx, in_rx)
}

fn release_tt(app: &App) {
    *runner(app).tt_at_level.lock().unwrap() = None;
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

async fn get_health(app: &Arc<App>, key: Option<&str>) -> Value {
    let mut req = Request::get("/v1/health?coverage=0");
    if let Some(key) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let response = router(app.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    serde_json::from_slice(&to_bytes(response.into_body(), 64 << 20).await.unwrap()).unwrap()
}

fn served_tt(dir: &Path, files: usize, tt_files: usize) -> Arc<App> {
    let g = town();
    let pool = write_pool(g, &dir.join("map"), POOL);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [(region.clone(), files)].into_iter().collect(),
        tt_files: [(region, tt_files)].into_iter().collect(),
        keep_free: 0,
        threads: 2,
        per_hour: usize::MAX,
        tt_per_hour: usize::MAX,
        tt_public_per_hour: 0,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        lock_file: None,
        memory_margin: 0,
        ..Settings::default()
    };
    let app = App::of(map).with_customizer(&settings).unwrap();
    if let Some(c) = &app.maps[0].cache {
        c.set_in_use(Duration::ZERO);
        c.set_tt_in_use(Duration::ZERO);
    }
    Arc::new(app)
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

/// 1. End-to-end `POST /v1/profiles/prepare {"turnTable": true}`:
/// - Pre-warms `Map::custom` LRU *before* requesting `.tt` (critical cache-coherence test).
/// - Builds `.tt` in background, hot-attaches to `Pool`, invalidates `Map::custom`.
/// - Immediately serves `/v1/route`, `/v1/matrix`, and `/v1/detours` via `Outcome::Used`
///   with exact parity against baseline A*.
/// - Verifies internal `/v1/health` reports `turnTables` and public `/v1/health` hides it.
#[tokio::test]
async fn tt_prepare_end_to_end_invalidates_custom_lru_and_matches_astar_on_route_matrix_detours() {
    let dir = scratch("e2e-coherence");
    let g = town();
    let pool = write_pool(g, &dir.join("map"), POOL);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("potentials"),
        files: [(region.clone(), 4)].into_iter().collect(),
        tt_files: [(region.clone(), 2)].into_iter().collect(),
        keep_free: 0,
        threads: 2,
        per_hour: 10,
        tt_per_hour: 4,
        tt_public_per_hour: 0,
        tt_keep_free: Some(0),
        tt_frontal_mb: 128,
        memory_margin: 0,
        ..Settings::default()
    };
    let mut store = clients::Store::defaults();
    for (id, plan, key) in [("int", "internal", "int-key"), ("pub", "standard", "pub-key")] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, clients::hash(key)).unwrap();
    }
    let store_path = dir.join("clients.json");
    store.write(&store_path).unwrap();
    let app = Arc::new(App::of(map).with_clients(store_path).unwrap().with_customizer(&settings).unwrap());

    let prefs = json!({"parks": 5, "vibrant": 5});
    let p = custom_bike(prefs.clone());
    let (a, b, stop) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point, at(g, 80, 0.5).point);

    // Pre-populate `Map::custom` BEFORE `.tt` exists!
    let route_body = json!({"mode": "bike", "profile": "safer", "preferences": prefs, "waypoints": [a, b]});
    let matrix_body = json!({"mode": "bike", "profile": "safer", "preferences": prefs, "from": a, "to": [b, stop]});
    let detours_body = json!({"mode": "bike", "profile": "safer", "preferences": prefs, "from": a, "to": b, "stops": [stop]});

    let (st, base_route) = call_as(&app, paths::ROUTE, route_body.clone(), Some("int-key")).await;
    assert_eq!(st, 200, "{base_route}");
    let (st, base_matrix) = call_as(&app, paths::MATRIX, matrix_body.clone(), Some("int-key")).await;
    assert_eq!(st, 200, "{base_matrix}");
    let (st, base_detours) = call_as(&app, paths::DETOURS, detours_body.clone(), Some("int-key")).await;
    assert_eq!(st, 200, "{base_detours}");

    assert!(app.maps[0].peek_metric(&p).expect("cached in Map::custom").turn_table.is_none());
    let h_before = get_health(&app, Some("int-key")).await;
    assert_eq!(h_before["telemetry"]["turnTable"]["bike"]["used"], 0);
    assert_eq!(h_before["telemetry"]["matrixTurnTable"]["bike"]["used"], 0);

    // Request `.tt` preparation.
    let prep_body = json!({"mode": "bike", "profile": "safer", "preferences": prefs, "turnTable": true});
    let (st, prep_res) = call_as(&app, paths::PREPARE, prep_body.clone(), Some("int-key")).await;
    assert_eq!(st, 202, "{prep_res}");
    assert_eq!(prep_res["estimate"], "preparing");
    assert!(matches!(prep_res["turnTable"]["status"].as_str(), Some("queued" | "building")), "{prep_res}");
    assert!(prep_res["turnTable"]["regions"][&region].is_string(), "{prep_res}");

    settle_all(&app);

    // Dynamic `.tt` MUST write `SWTTCH02` (V2) on disk and MUST NOT populate persistent `Pool::order`.
    let built_hash = tt_hash(g, &p);
    let built_path = cache(&app).dir().join(tt_file_name(&built_hash));
    assert_eq!(&std::fs::read(&built_path).unwrap()[..8], turn_table::MAGIC_V2);
    let loaded_tt = app.maps[0].turn_table_for(&p).expect("dynamic V2 .tt attached");
    assert_eq!(loaded_tt.format_version(), 2);
    let pool_ref = app.maps[0].hierarchy().unwrap();
    assert!(pool_ref.order.get().is_none(), "TT2 customizer must not populate Pool::order");
    assert_eq!(pool_ref.order_bytes(), 0);

    // `Map::custom` must have been invalidated upon publish, so stale
    // `turn_table: None` metrics are gone before the next request!
    assert_eq!(app.maps[0].custom_metrics(), 0, "publish must invalidate stale Map::custom");

    // Re-calling prepare reports both scalar `own` and turnTable `ready`.
    let (st, ready_res) = call_as(&app, paths::PREPARE, prep_body, Some("int-key")).await;
    assert_eq!(st, 202, "{ready_res}");
    assert_eq!(ready_res["estimate"], "own");
    assert_eq!(ready_res["turnTable"]["status"], "ready");
    assert_eq!(ready_res["turnTable"]["regions"][&region], "ready");

    // The very next `/v1/route`, `/v1/matrix`, and `/v1/detours` immediately use the hot-loaded `.tt`!

    let (st, tt_route) = call_as(&app, paths::ROUTE, route_body, Some("int-key")).await;
    assert_eq!(st, 200, "{tt_route}");
    assert!(app.maps[0].peek_metric(&p).expect("re-cached with tt").turn_table.is_some());
    assert_eq!(tt_route["distance"], base_route["distance"]);
    assert_eq!(tt_route["duration"], base_route["duration"]);
    assert_eq!(tt_route["geometry"]["coordinates"], base_route["geometry"]["coordinates"]);

    let (st, tt_matrix) = call_as(&app, paths::MATRIX, matrix_body, Some("int-key")).await;
    assert_eq!(st, 200, "{tt_matrix}");
    assert_eq!(tt_matrix["results"], base_matrix["results"]);

    let (st, tt_detours) = call_as(&app, paths::DETOURS, detours_body, Some("int-key")).await;
    assert_eq!(st, 200, "{tt_detours}");
    assert_eq!(tt_detours["stops"], base_detours["stops"]);

    // Verify internal health telemetry & additive `.tt` customizer/hierarchy blocks.
    let h_int = get_health(&app, Some("int-key")).await;
    assert!(h_int["telemetry"]["turnTable"]["bike"]["used"].as_u64().unwrap_or(0) >= 1, "{h_int}");
    assert!(h_int["telemetry"]["matrixTurnTable"]["bike"]["used"].as_u64().unwrap_or(0) >= 1, "{h_int}");
    let tt_h = &h_int["customizer"][&region]["turnTables"];
    assert_eq!(tt_h["files"], 2);
    assert_eq!(tt_h["cached"], 1);
    assert_eq!(tt_h["publicCached"], 0);
    assert_eq!(tt_h["queued"], 0);
    assert_eq!(tt_h["building"], false);
    assert!(tt_h["bytes"].as_u64().unwrap_or(0) > 0);
    assert_eq!(tt_h["frontalBudgetMb"], 128);
    assert_eq!(tt_h["made"], 1);
    assert_eq!(tt_h["publicMade"], 0);
    assert_eq!(h_int["hierarchy"][&region]["turnTablesCached"], 1);
    assert_eq!(h_int["hierarchy"][&region]["turnTablesPreparing"], 0);

    // Public health must NEVER leak customizer, hierarchy, or turnTables.
    let h_pub = get_health(&app, Some("pub-key")).await;
    assert!(h_pub.get("customizer").is_none(), "{h_pub}");
    assert!(h_pub.get("hierarchy").is_none(), "{h_pub}");
    assert!(h_pub.get("telemetry").is_none(), "{h_pub}");

    runner(&app).shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 2. Backward compatibility when `tt_files == 0` or `turnTable` is omitted,
/// plus `sides`/`region` validation and multi-region targeting.
#[tokio::test]
async fn tt_disabled_preserves_health_and_prepare_contract_and_validates_fields() {
    let dir = scratch("compat");
    let app_scalar_only = served_tt(&dir.join("scalar-only"), 2, 0);
    let region = app_scalar_only.maps[0].region().to_string();

    // When `tt_files == 0`, no `.tt` worker thread or rayon pool is spawned.
    assert!(runner(&app_scalar_only).tt_thread.lock().unwrap().is_none());
    assert!(runner(&app_scalar_only).tt_pool.get().is_none());

    // When `tt_files == 0`, internal health omits `turnTables` and `turnTablesCached`/`Preparing`.
    let h = app_scalar_only.health();
    assert!(h["customizer"][&region].is_object(), "{h}");
    assert!(h["customizer"][&region].get("turnTables").is_none(), "{h}");
    assert!(h["hierarchy"][&region].is_object(), "{h}");
    assert!(h["hierarchy"][&region].get("turnTablesCached").is_none(), "{h}");
    assert!(h["hierarchy"][&region].get("turnTablesPreparing").is_none(), "{h}");

    // `POST /v1/profiles/prepare` without `turnTable` omits the `turnTable` key.
    let (st, res) = call(
        &app_scalar_only,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert!(res.get("turnTable").is_none(), "omitted turnTable must keep exact legacy schema: {res}");

    // `turnTable: true` when `tt_files == 0` reports `disabled / custom_tt_disabled`.
    let (st, res) = call(
        &app_scalar_only,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "turnTable": true}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "disabled");
    assert_eq!(res["turnTable"]["reason"], "custom_tt_disabled");
    runner(&app_scalar_only).shutdown(Duration::from_secs(5));

    // Multi-region app with `tt_files = 2` on both: verify validation, `turnTable: false`, and `region` filter.
    let g = town();
    let pool_a = write_pool(g, &dir.join("multi-a"), POOL);
    let pool_b = write_pool(g, &dir.join("multi-b"), POOL);
    let map_a = Map::new(g).with_region("region-a").with_hierarchy(Some(pool_a));
    let map_b = Map::new(g).with_region("region-b").with_hierarchy(Some(pool_b));
    let settings = Settings {
        dir: dir.join("multi-potentials"),
        files: [("region-a".into(), 2), ("region-b".into(), 2)].into_iter().collect(),
        tt_files: [("region-a".into(), 2), ("region-b".into(), 2)].into_iter().collect(),
        keep_free: 0,
        threads: 2,
        per_hour: 10,
        tt_per_hour: 10,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        memory_margin: 0,
        ..Settings::default()
    };
    let multi = Arc::new(App::of(map_a).with_map(map_b).with_customizer(&settings).unwrap());

    // `sides: true` on bike -> 400.
    let (st, err) = call(&multi, paths::PREPARE, json!({"mode": "bike", "sides": true, "turnTable": true})).await;
    assert_eq!(st, 400, "{err}");
    assert!(err["message"].as_str().unwrap().contains("Sides is a walking setting."));

    // Unknown `region` -> 400.
    let (st, err) = call(&multi, paths::PREPARE, json!({"region": "atlantis", "turnTable": true})).await;
    assert_eq!(st, 400, "{err}");
    assert!(err["message"].as_str().unwrap().contains("no region called atlantis"));

    // Explicit `turnTable: false` omits `turnTable` key even when `tt_files > 0`.
    let (st, res) = call(
        &multi,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 2}, "turnTable": false}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert!(res.get("turnTable").is_none());
    settle_all(&multi);

    // `region: "region-b"` builds `.tt` ONLY on `region-b`.
    let (st, res) = call(
        &multi,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "region": "region-b", "turnTable": true}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert!(res["turnTable"]["regions"].get("region-a").is_none(), "{res}");
    assert!(res["turnTable"]["regions"].get("region-b").is_some(), "{res}");
    settle_all(&multi);
    assert_eq!(multi.maps[0].cache.as_ref().unwrap().tt_len(), 0, "region-a must not build");
    assert_eq!(multi.maps[1].cache.as_ref().unwrap().tt_len(), 1, "region-b must build");

    runner(&multi).shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 3. Eligibility refusals (`sided_walk`, `alleycat`, `dynamic_car_turns`,
/// `not_custom` vs static `.tt`), unsided walk (`sides: false`), and `--no-down`.
#[tokio::test]
async fn tt_eligibility_refusals_unsided_walk_and_no_down_hierarchy() {
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams, Pool, weights};

    let dir = scratch("eligibility");
    let app = served_tt(&dir.join("main"), 2, 2);
    let g = town();

    // Sided walk (omitted `sides` and explicit `sides: true`) -> ineligible / sided_walk.
    for body in [
        json!({"mode": "walk", "profile": "chill", "preferences": {"parks": 2}, "turnTable": true}),
        json!({"mode": "walk", "profile": "chill", "preferences": {"parks": 2}, "sides": true, "turnTable": true}),
    ] {
        let (st, res) = call(&app, paths::PREPARE, body).await;
        assert_eq!(st, 202, "{res}");
        assert_eq!(res["turnTable"]["status"], "ineligible");
        assert_eq!(res["turnTable"]["reason"], "sided_walk");
    }

    // Explicit `sides: false` custom walk -> accepted, built, and served via TT-CCH!
    let walk_prefs = json!({"parks": 2});
    let (st, res) = call(
        &app,
        paths::PREPARE,
        json!({"mode": "walk", "profile": "chill", "preferences": walk_prefs, "sides": false, "turnTable": true}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert!(matches!(res["turnTable"]["status"].as_str(), Some("queued" | "building")), "{res}");
    settle_all(&app);
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let (st, r_walk) = call(
        &app,
        paths::ROUTE,
        json!({"mode": "walk", "profile": "chill", "preferences": walk_prefs, "sides": false, "waypoints": [a, b]}),
    )
    .await;
    assert_eq!(st, 200, "{r_walk}");
    let h = app.health();
    assert!(h["telemetry"]["turnTable"]["walk"]["used"].as_u64().unwrap_or(0) >= 1, "{h}");

    // Custom scofflaw (`alleycat: true`) -> ineligible / alleycat.
    let (st, res) = call(
        &app,
        paths::PREPARE,
        json!({"mode": "bike", "profile": "scofflaw", "preferences": {"hills": 2}, "turnTable": true}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "ineligible");
    assert_eq!(res["turnTable"]["reason"], "alleycat");

    // Custom car `fewer-turns` (`car_turn_per_km > 0`) -> ineligible / dynamic_car_turns.
    let (st, res) = call(
        &app,
        paths::PREPARE,
        json!({"mode": "car", "profile": "fewer-turns", "preferences": {"turns": 0.5}, "turnTable": true}),
    )
    .await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "ineligible");
    assert_eq!(res["turnTable"]["reason"], "dynamic_car_turns");

    // Built-in non-custom (`bike/safer` without prefs) when no static `.tt` -> refused / not_custom.
    let (st, res) = call(&app, paths::PREPARE, json!({"mode": "bike", "profile": "safer", "turnTable": true})).await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "refused");
    assert_eq!(res["turnTable"]["reason"], "not_custom");

    runner(&app).shutdown(Duration::from_secs(5));

    // Built-in `bike/safer` WITH prebuilt static `.tt` -> `ready`!
    let static_dir = dir.join("static-tt");
    let pool = write_pool(g, &static_dir, &["safer", "direct"]);
    let hier = static_dir.join("town.swmap.hier");
    let safer = Params::builtin("safer", None).unwrap();
    let tp = turn_table::Profile::of(g, "safer", &safer).unwrap();
    let tc = turn_table::customize(g, pool.topology(), pool.down.as_deref().unwrap(), &tp);
    turn_table::write(&turn_table::path_for(&hier, &tp), g, &pool.id, &tp, &tc, &json!({})).unwrap();
    let pool_with_static = Arc::new(Pool::load(&hier, g).unwrap());
    let static_app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool_with_static))));
    let (st, res) = call(&static_app, paths::PREPARE, json!({"mode": "bike", "profile": "safer", "turnTable": true})).await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "ready");

    // `--no-down` hierarchy with `--customize` and `--customize-tt`: starts cleanly,
    // builds both scalar `.w` and `SWTTCH02` `.tt` on demand, serves exact routes,
    // never populates `Pool::order`, and rejects/cleans up stale `SWTTCH01` files on reload.
    let nodown_dir = dir.join("no-down");
    std::fs::create_dir_all(&nodown_dir).unwrap();
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(&j, &OrderParams { leaf: 8, ..Default::default() });
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let hier_nd = nodown_dir.join("town.swmap.hier");
    h.write_serving(&hier_nd, &json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let id = h.id();
    for name in ["safer", "direct"] {
        let wp = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let wc = weights::customize_basic(g, &h, &wp);
        weights::write(&weights::path_for(&hier_nd, &wp), g, &id, &wp, &wc, &json!({})).unwrap();
    }
    let pool_nd = Arc::new(Pool::load(&hier_nd, g).unwrap());
    assert!(!pool_nd.has_down());
    assert!(pool_nd.order.get().is_none());
    let map_nd = Map::new(g).with_hierarchy(Some(pool_nd.clone()));
    let reg = map_nd.region().to_string();
    let nd_settings = Settings {
        dir: dir.join("nd-potentials"),
        files: [(reg.clone(), 2)].into_iter().collect(),
        tt_files: [(reg.clone(), 2)].into_iter().collect(),
        keep_free: 0,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        threads: 1,
        memory_margin: 0,
        ..Settings::default()
    };
    let nd_app = Arc::new(App::of(map_nd).with_customizer(&nd_settings).unwrap());
    assert!(nd_app.customizer.is_some());
    assert!(nd_app.maps[0].cache.is_some());

    let nd_prefs = json!({"parks": 5, "vibrant": 5});
    let nd_params = custom_bike(nd_prefs.clone());
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let nd_route_body = json!({"mode": "bike", "profile": "safer", "preferences": nd_prefs, "waypoints": [a, b]});
    let (st, base_nd_route) = call(&nd_app, paths::ROUTE, nd_route_body.clone()).await;
    assert_eq!(st, 200, "{base_nd_route}");

    let (st, res) = call(&nd_app, paths::PREPARE, json!({"profile": "safer", "preferences": nd_prefs, "turnTable": true})).await;
    assert_eq!(st, 202, "{res}");
    assert!(matches!(res["turnTable"]["status"].as_str(), Some("queued" | "building")), "{res}");
    settle_all(&nd_app);

    let nd_hash = tt_hash(g, &nd_params);
    let nd_tt_path = cache(&nd_app).dir().join(tt_file_name(&nd_hash));
    assert_eq!(&std::fs::read(&nd_tt_path).unwrap()[..8], turn_table::MAGIC_V2);
    assert_eq!(nd_app.maps[0].turn_table_for(&nd_params).unwrap().format_version(), 2);
    assert!(pool_nd.order.get().is_none(), "--no-down TT2 build must not populate Pool::order");
    assert_eq!(pool_nd.order_bytes(), 0);

    let (st, tt_nd_route) = call(&nd_app, paths::ROUTE, nd_route_body).await;
    assert_eq!(st, 200, "{tt_nd_route}");
    assert_eq!(tt_nd_route["distance"], base_nd_route["distance"]);
    assert_eq!(tt_nd_route["geometry"]["coordinates"], base_nd_route["geometry"]["coordinates"]);
    assert!(nd_app.health()["telemetry"]["turnTable"]["bike"]["used"].as_u64().unwrap_or(0) >= 1);

    // Plant a legacy V1 `.tt` file into the `--no-down` cache directory and verify
    // startup reload rejects and removes the incompatible V1 file while keeping the V2 file.
    let v1_other = custom_bike(json!({"parks": 3, "vibrant": 3}));
    let v1_prof = turn_table::Profile::of(g, "custom", &v1_other).unwrap();
    let v1_hash = v1_prof.key_hash();
    let v1_path = cache(&nd_app).dir().join(tt_file_name(&v1_hash));
    let v1_opts = turn_table::StreamOptions {
        perfect_prune: true,
        format: turn_table::TtFormat::V1,
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(&v1_path, g, &h, &id, &v1_prof, &v1_opts, &json!({}), &|| false)
        .unwrap()
        .unwrap();
    assert_eq!(&std::fs::read(&v1_path).unwrap()[..8], turn_table::MAGIC);
    runner(&nd_app).shutdown(Duration::from_secs(5));

    let reloaded_nd_pool = Arc::new(Pool::load(&hier_nd, g).unwrap());
    let reload_runner = Runner::start(1, 0, usize::MAX).unwrap();
    let (reopened_nd, removed_nd) = Cache::open_with_tt(
        &reg,
        &dir.join("nd-potentials"),
        2,
        TtCacheConfig {
            files: 2,
            keep_free: Some(0),
            frontal_mb: 64,
        },
        g,
        reloaded_nd_pool.clone(),
        reload_runner.clone(),
        Default::default(),
    )
    .unwrap();
    assert!(!v1_path.exists(), "legacy V1 .tt must be rejected and removed on --no-down .hier");
    assert!(
        removed_nd.iter().any(|r| r.contains(&v1_hash) && r.contains("no downward topology")),
        "expected V1 no-down removal reason: {removed_nd:?}"
    );
    assert!(reopened_nd.has_tt_profile(&nd_params), "V2 .tt must reload cleanly on --no-down .hier");
    assert!(reloaded_nd_pool.order.get().is_none());
    reload_runner.shutdown(Duration::from_secs(5));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// 4. Dedicated two-lane execution (running `.tt` never blocks `.w`), `.tt`
/// internal-before-public priority, and public vs internal `.tt` isolation
/// (`Capability::CUSTOMIZE`, `tt_public_per_hour`, `TT_PUBLIC_QUEUE`, eviction
/// protection, and in-flight internal promotion).
#[tokio::test]
async fn tt_two_lane_nonblocking_priority_and_public_internal_isolation() {
    let dir = scratch("priority-isolation");
    let g = town();

    // Part A: A running `.tt` job on the `.tt` lane MUST NOT block an incoming
    // scalar `.w` job (even with `threads == 1`), and within the `.tt` lane
    // internal `.tt` jobs outrank public `.tt` jobs.
    let pool = write_pool(g, &dir.join("prio-map"), POOL);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = Settings {
        dir: dir.join("prio-potentials"),
        files: [(region.clone(), 6)].into_iter().collect(),
        tt_files: [(region.clone(), 4)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: 10,
        public_hits: 1,
        public_per_hour: Some(4),
        tt_per_hour: 6,
        tt_public_per_hour: 3,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        memory_margin: 0,
        ..Settings::default()
    };
    let app = Arc::new(App::of(map).with_customizer(&settings).unwrap());
    cache(&app).set_in_use(Duration::ZERO);
    cache(&app).set_tt_in_use(Duration::ZERO);
    assert!(runner(&app).tt_thread.lock().unwrap().is_some());
    assert!(runner(&app).tt_pool.get().is_some());

    // Start and hold a running Public `.tt` job mid-build.
    let (go_tt, entered_tt) = hold_tt(&app);
    let p_tt_run = custom_bike(json!({"parks": 2, "vibrant": 2}));
    assert_eq!(cache(&app).request_tt_with_origin(&p_tt_run, Origin::Public), TtRequestOutcome::Queued);
    entered_tt.recv_timeout(Duration::from_secs(10)).unwrap();

    // While the `.tt` job is actively blocked mid-build, enqueue scalar `.w`
    // jobs (Internal wide + Public mild) and verify BOTH complete immediately
    // WITHOUT waiting for `.tt` to finish!
    let p_int_wide = custom_bike(json!({"parks": 4.5, "vibrant": 4.5}));
    let p_pub_mild = custom_bike(json!({"parks": 1.4}));
    let k_int_wide = profiles::weights_key(g, &p_int_wide);
    let k_pub_mild = profiles::weights_key(g, &p_pub_mild);
    assert!(cache(&app).request_with_origin(&k_int_wide, &p_int_wide, false, Origin::Internal));
    assert!(cache(&app).request_with_origin(&k_pub_mild, &p_pub_mild, true, Origin::Public));
    let t = Instant::now();
    while runner(&app).preparing_count(&region) > 0 {
        assert!(t.elapsed() < Duration::from_secs(15), "scalar .w must not wait behind running .tt");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(cache(&app).has_profile(&k_int_wide, &p_int_wide));
    assert!(cache(&app).has_profile(&k_pub_mild, &p_pub_mild));
    assert!(
        !cache(&app).has_tt_profile(&p_tt_run),
        "held .tt must still be mid-build after scalar .w completed"
    );

    // Enqueue Public `.tt` FIRST, then Internal `.tt` -> Internal must jump ahead in `q.tt_jobs`!
    let p_tt_pub = custom_bike(json!({"parks": 3, "vibrant": 2}));
    let p_tt_int = custom_bike(json!({"parks": 5, "vibrant": 5}));
    let k_tt_pub = tt_hash(g, &p_tt_pub);
    let k_tt_int = tt_hash(g, &p_tt_int);
    assert_ne!(k_tt_pub, k_tt_int);
    assert_eq!(cache(&app).request_tt_with_origin(&p_tt_pub, Origin::Public), TtRequestOutcome::Queued);
    assert_eq!(cache(&app).request_tt_with_origin(&p_tt_int, Origin::Internal), TtRequestOutcome::Queued);
    {
        let q = runner(&app).queue.lock().unwrap();
        let kinds: Vec<(JobKind, Origin)> = q.tt_jobs.iter().map(|j| (j.kind, j.origin)).collect();
        assert_eq!(kinds, vec![(JobKind::TurnTable, Origin::Internal), (JobKind::TurnTable, Origin::Public),]);
    }

    // Record `.tt` lane execution order to confirm Internal runs before Public.
    let ran: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ran_hook = ran.clone();
    let r_hook = runner(&app).clone();
    *runner(&app).tt_at_level.lock().unwrap() = Some(Arc::new(move || {
        let cur = r_hook.queue.lock().unwrap().running_tt.as_ref().map(|r| r.key.clone());
        if let Some(item) = cur {
            let mut log = ran_hook.lock().unwrap();
            if log.last() != Some(&item) {
                log.push(item);
            }
        }
    }));
    drop(go_tt);
    settle_all(&app);
    release_tt(&app);
    {
        let log = ran.lock().unwrap();
        let p_int = log.iter().position(|k| k == &k_tt_int).expect("internal .tt ran");
        let p_pub = log.iter().position(|k| k == &k_tt_pub).expect("public .tt ran");
        assert!(p_int < p_pub, "expected internal .tt before public .tt: {log:?}");
    }
    assert!(cache(&app).has_tt_profile(&p_tt_run));
    assert!(cache(&app).has_tt_profile(&p_tt_int));
    assert!(cache(&app).has_tt_profile(&p_tt_pub));
    runner(&app).shutdown(Duration::from_secs(5));

    // Part B: Capability::CUSTOMIZE gate + `tt_public_per_hour == 0` default refusal + no LRU mutation.
    let pool2 = write_pool(g, &dir.join("iso0-map"), POOL);
    let map2 = Map::new(g).with_hierarchy(Some(pool2));
    let reg2 = map2.region().to_string();
    let s2 = Settings {
        dir: dir.join("iso0-potentials"),
        files: [(reg2.clone(), 4)].into_iter().collect(),
        tt_files: [(reg2.clone(), 2)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: 10,
        tt_per_hour: 4,
        tt_public_per_hour: 0, // Public `.tt` disabled by default!
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        memory_margin: 0,
        ..Settings::default()
    };
    let mut store = clients::Store::defaults();
    for (id, plan, key) in [
        ("int", "internal", "int-secret"),
        ("pro", "standard", "pro-secret"),
        ("free", "standard", "free-secret"),
    ] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, clients::hash(key)).unwrap();
    }
    let store_path = dir.join("clients2.json");
    store.write(&store_path).unwrap();
    let mut app2 = App::of(map2).with_clients(store_path.clone()).unwrap().with_customizer(&s2).unwrap();
    let inner = app2.client_keys().clone();
    let refused = HashMap::from([("free".to_string(), vec![gates::Capability::CUSTOMIZE])]);
    app2 = app2.with_key_source(Arc::new(GatedKeys { inner, refused }));
    let app2 = Arc::new(app2);

    let body = json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "turnTable": true});
    // Key without CUSTOMIZE -> refused / not_in_plan, zero LRU mutation.
    let (st, res) = call_as(&app2, paths::PREPARE, body.clone(), Some("free-secret")).await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "refused");
    assert_eq!(res["turnTable"]["reason"], "not_in_plan");
    assert_eq!(app2.maps[0].custom_metrics(), 0);

    // Key WITH CUSTOMIZE while `tt_public_per_hour == 0` -> refused / public_disabled, zero LRU mutation.
    let (st, res) = call_as(&app2, paths::PREPARE, body.clone(), Some("pro-secret")).await;
    assert_eq!(st, 202, "{res}");
    assert_eq!(res["turnTable"]["status"], "refused");
    assert_eq!(res["turnTable"]["reason"], "public_disabled");
    assert_eq!(app2.maps[0].custom_metrics(), 0);

    // Internal key succeeds; once ready, even `free` and `pro` see `"ready"`.
    let (st, res) = call_as(&app2, paths::PREPARE, body.clone(), Some("int-secret")).await;
    assert_eq!(st, 202, "{res}");
    assert!(matches!(res["turnTable"]["status"].as_str(), Some("queued" | "building")));
    settle_all(&app2);
    let (_, free_after) = call_as(&app2, paths::PREPARE, body.clone(), Some("free-secret")).await;
    assert_eq!(free_after["turnTable"]["status"], "ready");
    let (_, pro_after) = call_as(&app2, paths::PREPARE, body, Some("pro-secret")).await;
    assert_eq!(pro_after["turnTable"]["status"], "ready");
    runner(&app2).shutdown(Duration::from_secs(5));

    // Part C: Public hourly cap, queue cap, eviction protection, and internal promotion.
    let pool3 = write_pool(g, &dir.join("iso1-map"), POOL);
    let map3 = Map::new(g).with_hierarchy(Some(pool3));
    let reg3 = map3.region().to_string();
    let s3 = Settings {
        dir: dir.join("iso1-potentials"),
        files: [(reg3.clone(), 4)].into_iter().collect(),
        tt_files: [(reg3.clone(), 1)].into_iter().collect(), // 1-slot cache for eviction isolation test
        keep_free: 0,
        threads: 1,
        per_hour: 10,
        tt_per_hour: 4,
        tt_public_per_hour: 1, // Public gets 1/hr; internal still has 3/hr
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        memory_margin: 0,
        ..Settings::default()
    };
    let mut app3 = App::of(map3).with_clients(store_path.clone()).unwrap().with_customizer(&s3).unwrap();
    let inner3 = app3.client_keys().clone();
    app3 = app3.with_key_source(Arc::new(GatedKeys {
        inner: inner3,
        refused: HashMap::from([("free".to_string(), vec![gates::Capability::CUSTOMIZE])]),
    }));
    let app3 = Arc::new(app3);
    cache(&app3).set_in_use(Duration::ZERO);
    cache(&app3).set_tt_in_use(Duration::ZERO);

    let p1 = custom_bike(json!({"parks": 2.0}));
    let p2 = custom_bike(json!({"parks": 3.0}));
    let p3 = custom_bike(json!({"parks": 4.0}));
    // Public builds 1st `.tt` (Origin::Public).
    let (_, r1) = call_as(
        &app3,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 2.0}, "turnTable": true}),
        Some("pro-secret"),
    )
    .await;
    assert!(matches!(r1["turnTable"]["status"].as_str(), Some("queued" | "building")), "{r1}");
    settle_all(&app3);
    assert_eq!(cache(&app3).tt_origin_of(&tt_hash(g, &p1)), Some(Origin::Public));

    // 2nd public `.tt` hits `public_limit`!
    let (_, r2) = call_as(
        &app3,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 3.0}, "turnTable": true}),
        Some("pro-secret"),
    )
    .await;
    assert_eq!(r2["turnTable"]["status"], "refused", "{r2}");
    assert_eq!(r2["turnTable"]["reason"], "public_limit", "{r2}");

    // Internal CAN evict idle public `.tt` (`p1`) and install internal `p2`!
    let (_, r3) = call_as(
        &app3,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 3.0}, "turnTable": true}),
        Some("int-secret"),
    )
    .await;
    assert!(matches!(r3["turnTable"]["status"].as_str(), Some("queued" | "building")), "{r3}");
    settle_all(&app3);
    assert!(!cache(&app3).has_tt_profile(&p1), "internal must evict idle public .tt");
    assert_eq!(cache(&app3).tt_origin_of(&tt_hash(g, &p2)), Some(Origin::Internal));

    // Public CANNOT evict internal `.tt` even with fresh hourly budget!
    runner(&app3).queue.lock().unwrap().tt_accepted.clear();
    let (_, r4) = call_as(
        &app3,
        paths::PREPARE,
        json!({"profile": "safer", "preferences": {"parks": 4.0}, "turnTable": true}),
        Some("pro-secret"),
    )
    .await;
    assert_eq!(r4["turnTable"]["status"], "refused", "{r4}");
    assert_eq!(r4["turnTable"]["reason"], "cache_full", "{r4}");
    assert!(
        r4["turnTable"]["message"].as_str().unwrap_or("").contains("internal"),
        "cache_full message must explain internal cache occupancy: {r4}"
    );
    assert!(cache(&app3).has_tt_profile(&p2), "internal .tt must stay protected from public");
    assert!(!cache(&app3).has_tt_profile(&p3));
    runner(&app3).shutdown(Duration::from_secs(5));

    // Part D: `TT_PUBLIC_QUEUE = 2` cap and in-flight public->internal promotion.
    let pool4 = write_pool(g, &dir.join("iso-q-map"), POOL);
    let map4 = Map::new(g).with_hierarchy(Some(pool4));
    let reg4 = map4.region().to_string();
    let s4 = Settings {
        dir: dir.join("iso-q-potentials"),
        files: [(reg4.clone(), 4)].into_iter().collect(),
        tt_files: [(reg4.clone(), 4)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: 10,
        tt_per_hour: 10,
        tt_public_per_hour: 5,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        memory_margin: 0,
        ..Settings::default()
    };
    let app4 = Arc::new(App::of(map4).with_customizer(&s4).unwrap());
    let (go, entered) = hold_tt(&app4);
    let blk = custom_bike(json!({"parks": 1.1}));
    assert_eq!(cache(&app4).request_tt_with_origin(&blk, Origin::Internal), TtRequestOutcome::Queued);
    entered.recv_timeout(Duration::from_secs(10)).unwrap();

    let qa = custom_bike(json!({"parks": 2, "vibrant": 2}));
    let qb = custom_bike(json!({"parks": 3, "vibrant": 2}));
    let qc = custom_bike(json!({"parks": 4, "vibrant": 2}));
    let qd = custom_bike(json!({"parks": 5, "vibrant": 2}));
    assert_ne!(tt_hash(g, &qa), tt_hash(g, &qb));
    assert_ne!(tt_hash(g, &qb), tt_hash(g, &qc));
    assert_ne!(tt_hash(g, &qc), tt_hash(g, &qd));
    assert_eq!(cache(&app4).request_tt_with_origin(&qa, Origin::Public), TtRequestOutcome::Queued);
    assert_eq!(cache(&app4).request_tt_with_origin(&qb, Origin::Public), TtRequestOutcome::Queued);
    // 3rd public `.tt` hits `TT_PUBLIC_QUEUE == 2` (`QueueFull`).
    assert_eq!(
        cache(&app4).request_tt_with_origin(&qc, Origin::Public),
        TtRequestOutcome::Refused(TtRefusal::QueueFull)
    );
    // Internal still fits in `TT_QUEUE == 4`!
    assert_eq!(cache(&app4).request_tt_with_origin(&qd, Origin::Internal), TtRequestOutcome::Queued);
    // Internal promotes queued public `qa` to Internal!
    assert_eq!(cache(&app4).request_tt_with_origin(&qa, Origin::Internal), TtRequestOutcome::Queued);
    release_tt(&app4);
    drop(go);
    settle_all(&app4);
    assert_eq!(cache(&app4).tt_origin_of(&tt_hash(g, &qa)), Some(Origin::Internal));
    assert_eq!(cache(&app4).tt_origin_of(&tt_hash(g, &qb)), Some(Origin::Public));
    assert_eq!(cache(&app4).tt_origin_of(&tt_hash(g, &qd)), Some(Origin::Internal));
    runner(&app4).shutdown(Duration::from_secs(5));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// 5. Two-phase eviction safety, `touch_tt` on `Map::custom` LRU hits under
/// `TT_IN_USE`, and `TurnTable::is_mapping_shared()` rollback on active holders.
#[tokio::test]
async fn tt_two_phase_eviction_touch_tt_and_is_mapping_shared_rollback() {
    let dir = scratch("evict-tt");
    let app = served_tt(&dir, 2, 1);
    let g = town();
    let p1 = wide_bike();
    let h1 = tt_hash(g, &p1);
    let p2 = custom_bike(json!({"parks": 4.2, "vibrant": 4.2}));

    assert_eq!(cache(&app).request_tt_with_origin(&p1, Origin::Internal), TtRequestOutcome::Queued);
    settle_all(&app);
    assert!(cache(&app).has_tt_profile(&p1));
    assert!(app.maps[0].turn_table_for(&p1).is_some());

    // Simulate startup state (`last = None`) then verify that a `Map::custom` HIT
    // calls `touch_tt` and protects the `.tt` under `TT_IN_USE`!
    let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
    let route_body = json!({"mode": "bike", "profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "waypoints": [a, b]});
    // 1st route populates `Map::custom`.
    let (st, _) = call(&app, paths::ROUTE, route_body.clone()).await;
    assert_eq!(st, 200);
    // Reset `last = None` while `Map::custom` still holds `Arc<Metric>`.
    cache(&app).tt_entries.lock().unwrap().list[0].last = None;
    cache(&app).set_tt_in_use(TT_IN_USE);
    // 2nd route hits `Map::custom` directly (never calls `turn_table_for`) -> MUST call `touch_tt`!
    let (st, _) = call(&app, paths::ROUTE, route_body).await;
    assert_eq!(st, 200);
    assert!(
        cache(&app).tt_entries.lock().unwrap().list[0].last.is_some(),
        "Map::custom hit must call cache.touch_tt()"
    );
    assert!(
        cache(&app).evict_tt(&h1, Origin::Internal).is_err(),
        "TT_IN_USE must protect recently-touched .tt"
    );
    assert_eq!(
        cache(&app).request_tt_with_origin(&p2, Origin::Internal),
        TtRequestOutcome::Refused(TtRefusal::InUse)
    );
    // Still attached in Pool after failed eviction!
    assert!(app.maps[0].turn_table_for(&p1).is_some());

    // Now expire `TT_IN_USE` and verify active `Arc<TurnTable>` + `Arc<Mmap>` rollback!
    cache(&app).set_tt_in_use(Duration::ZERO);
    let pooled = cache(&app).tt_profiles().pop().unwrap();
    let table_handle = pooled.table.clone();
    let weak_mmap = Arc::downgrade(table_handle.mapping().unwrap());
    drop(pooled);

    // 1. Active in-flight search holding `Arc<TurnTable>` blocks eviction and rolls back into Pool.
    assert!(cache(&app).evict_tt(&h1, Origin::Internal).is_err());
    assert!(
        app.maps[0].turn_table_for(&p1).is_some(),
        "rollback must restore victim into Pool::dynamic_turn_tables"
    );
    assert!(cache(&app).dir().join(tt_file_name(&h1)).exists());

    // 2. External `Arc<Mmap>` clone (with `Arc<TurnTable>` dropped) triggers `is_mapping_shared()`.
    let held_mmap = table_handle.mapping().unwrap().clone();
    drop(table_handle);
    assert!(cache(&app).evict_tt(&h1, Origin::Internal).is_err());
    assert!(app.maps[0].turn_table_for(&p1).is_some());
    assert!(cache(&app).dir().join(tt_file_name(&h1)).exists());

    // 3. Dropping external handle allows clean eviction, unmapping, and file deletion.
    drop(held_mmap);
    assert!(cache(&app).evict_tt(&h1, Origin::Internal).is_ok());
    assert!(weak_mmap.upgrade().is_none(), "mmap must be unmapped immediately after eviction");
    assert!(app.maps[0].turn_table_for(&p1).is_none());
    assert!(!cache(&app).dir().join(tt_file_name(&h1)).exists());

    runner(&app).shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 6. Disk budget refusal, panic/cancel warm-file preservation, startup debris
/// sweep & restart reload, mid-build `rebuild.lock` yield, and opt-in `tt_auto_hits`.
#[tokio::test]
async fn tt_disk_panic_cancel_sweep_reload_lock_yield_and_auto_hits() {
    let dir = scratch("lifecycle");
    let g = town();

    // A. Tight disk refuses up-front with `disk_full` and leaves zero spill dirs.
    {
        let pool = write_pool(g, &dir.join("disk-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let s = Settings {
            dir: dir.join("disk-pot"),
            files: [(reg.clone(), 2)].into_iter().collect(),
            tt_files: [(reg, 2)].into_iter().collect(),
            keep_free: 0,
            tt_keep_free: Some(u64::MAX),
            threads: 1,
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        let (st, res) = call(
            &app,
            paths::PREPARE,
            json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "turnTable": true}),
        )
        .await;
        assert_eq!(st, 202, "{res}");
        assert_eq!(res["turnTable"]["status"], "refused");
        assert_eq!(res["turnTable"]["reason"], "disk_full");
        assert!(files_in(cache(&app).dir()).is_empty(), "zero spill or partial files on refusal");
        runner(&app).shutdown(Duration::from_secs(5));
    }

    // B. Panic mid-build & shutdown cancel mid-build preserve warm `.tt` and leave zero debris.
    {
        let app = served_tt(&dir.join("panic-cancel"), 2, 1);
        let p_a = wide_bike();
        let h_a = tt_hash(g, &p_a);
        assert_eq!(cache(&app).request_tt_with_origin(&p_a, Origin::Internal), TtRequestOutcome::Queued);
        settle_all(&app);
        assert!(cache(&app).has_tt_profile(&p_a));
        let path_a = cache(&app).dir().join(tt_file_name(&h_a));
        assert!(path_a.exists());

        // Panic on replacement `.tt` build.
        let p_b = custom_bike(json!({"parks": 4.4, "vibrant": 4.4}));
        let h_b = tt_hash(g, &p_b);
        runner(&app).tt_panic_next.store(true, Ordering::Relaxed);
        assert_eq!(cache(&app).request_tt_with_origin(&p_b, Origin::Internal), TtRequestOutcome::Queued);
        settle_all(&app);
        assert_eq!(cache(&app).health()["turnTables"]["failed"], 1);
        assert!(cache(&app).has_tt_profile(&p_a), "panicked .tt build must not evict warm .tt");
        assert!(path_a.exists());
        assert!(!cache(&app).has_tt(&h_b));
        assert_eq!(
            cache(&app).request_tt_with_origin(&p_b, Origin::Internal),
            TtRequestOutcome::Refused(TtRefusal::FailedCooldown)
        );

        // Shutdown cancellation mid-build preserves warm `.tt` and leaves zero spill/building debris.
        let p_c = custom_bike(json!({"parks": 3.7, "vibrant": 3.7}));
        let (go, entered) = hold_tt(&app);
        assert_eq!(cache(&app).request_tt_with_origin(&p_c, Origin::Internal), TtRequestOutcome::Queued);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        let r = runner(&app).clone();
        let stopper = std::thread::spawn(move || r.shutdown(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        release_tt(&app);
        drop(go);
        stopper.join().unwrap();

        assert!(cache(&app).has_tt_profile(&p_a));
        assert!(path_a.exists());
        assert_eq!(files_in(cache(&app).dir()), vec![tt_file_name(&h_a)], "zero leftover debris");

        // C. Startup sweep deletes pre-planted debris & reloads valid `<hash>.tt` on restart!
        let build_dir = cache(&app).dir().to_path_buf();
        std::fs::create_dir_all(build_dir.join("spill-0123456789abcdef-99-0")).unwrap();
        std::fs::write(build_dir.join("spill-0123456789abcdef-99-0/up-shard.tmp"), b"x").unwrap();
        std::fs::create_dir_all(build_dir.join(".sw-tt-spill-99-0")).unwrap();
        std::fs::write(build_dir.join(".sw-tt-spill-99-0/out.tmp"), b"y").unwrap();
        std::fs::write(build_dir.join("0123456789abcdef.tt.building"), b"half").unwrap();
        std::fs::write(build_dir.join("0123456789abcdef.tt.building.partial.123.4"), b"half").unwrap();
        std::fs::write(build_dir.join("0123456789abcdef.tt.partial.123.4"), b"half").unwrap();
        std::fs::write(build_dir.join("0123456789abcdef.w.partial.123.4"), b"half").unwrap();

        // Reload using the existing `.hier` on disk so `pool.id` matches `<build_dir>`.
        let existing_hier = dir.join("panic-cancel").join("map").join("town.swmap.hier");
        let reloaded_pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&existing_hier, g).unwrap());
        let reg = app.maps[0].region().to_string();
        let new_runner = Runner::start(1, 0, usize::MAX).unwrap();
        let tt_cfg = TtCacheConfig {
            files: 2,
            keep_free: Some(0),
            frontal_mb: 64,
        };
        let (reopened, removed) = Cache::open_with_tt(
            &reg,
            &dir.join("panic-cancel").join("potentials"),
            2,
            tt_cfg,
            g,
            reloaded_pool.clone(),
            new_runner.clone(),
            Default::default(),
        )
        .unwrap();
        assert_eq!(removed.len(), 6, "all 6 pre-planted debris entries must be swept: {removed:?}");
        assert_eq!(files_in(reopened.dir()), vec![tt_file_name(&h_a)]);
        assert_eq!(reopened.tt_len(), 1);
        assert!(reopened.has_tt_profile(&p_a));
        assert!(
            reloaded_pool.turn_table_for(g, &p_a).is_some(),
            "reloaded .tt must be attached into Pool::dynamic_turn_tables"
        );
        new_runner.shutdown(Duration::from_secs(5));
    }

    // D. Mid-build `rebuild.lock` cooperative yield!
    {
        let lock_path = dir.join("rebuild.lock");
        let lock_file = std::fs::File::create(&lock_path).unwrap();
        drop(lock_file);

        let pool = write_pool(g, &dir.join("lock-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let s = Settings {
            dir: dir.join("lock-pot"),
            files: [(reg.clone(), 0)].into_iter().collect(),
            tt_files: [(reg.clone(), 2)].into_iter().collect(),
            keep_free: 0,
            tt_keep_free: Some(0),
            tt_frontal_mb: 64,
            threads: 1,
            lock_file: Some(lock_path.clone()),
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        runner(&app).set_tt_lock_check_interval(Duration::ZERO);
        let p = wide_bike();

        let (go, entered) = hold_tt(&app);
        assert_eq!(cache(&app).request_tt_with_origin(&p, Origin::Internal), TtRequestOutcome::Queued);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();

        // Acquire exclusive flock while Stage (b) is mid-build, then release `tt_at_level`.
        let held_lock = std::fs::File::open(&lock_path).unwrap();
        assert!(probe::try_lock_exclusive(&held_lock));
        release_tt(&app);
        drop(go);

        // Wait until the `.tt` job yields cooperatively and re-queues as deferred.
        let t = Instant::now();
        while cache(&app).health()["turnTables"]["deferred"].as_u64().unwrap_or(0) == 0 {
            assert!(t.elapsed() < Duration::from_secs(10), "expected mid-build lock deferral");
            std::thread::sleep(Duration::from_millis(5));
        }
        let h = cache(&app).health();
        assert_eq!(h["turnTables"]["lastDeferred"], "rebuild lock acquired mid-build");
        assert_eq!(h["turnTables"]["failed"], 0);
        assert_eq!(cache(&app).tt_len(), 0);
        assert!(files_in(cache(&app).dir()).is_empty(), "cooperative yield leaves zero debris");
        // While deferred, `prepare {"turnTable": true}` reports `"building"`!
        let (_, mid_res) = call(
            &app,
            paths::PREPARE,
            json!({"profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "turnTable": true}),
        )
        .await;
        assert_eq!(mid_res["turnTable"]["status"], "building", "{mid_res}");

        // Release exclusive lock and wake deferred job -> completes cleanly!
        drop(held_lock);
        {
            let mut q = runner(&app).queue.lock().unwrap();
            for j in &mut q.tt_jobs {
                j.ready = Instant::now();
            }
            runner(&app).wake.notify_all();
        }
        settle_all(&app);
        assert!(cache(&app).has_tt_profile(&p));
        assert!(app.maps[0].turn_table_for(&p).is_some());
        runner(&app).shutdown(Duration::from_secs(5));
    }

    // E. Opt-in `tt_auto_hits = 2`: 1st route does not build `.tt`, 2nd route promotes it!
    {
        let pool = write_pool(g, &dir.join("auto-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let s = Settings {
            dir: dir.join("auto-pot"),
            files: [(reg.clone(), 0)].into_iter().collect(),
            tt_files: [(reg.clone(), 2)].into_iter().collect(),
            keep_free: 0,
            tt_keep_free: Some(0),
            tt_frontal_mb: 64,
            tt_auto_hits: 2,
            threads: 1,
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        let (a, b) = (at(g, 3, 0.4).point, at(g, 200, 0.6).point);
        let body = json!({"mode": "bike", "profile": "safer", "preferences": {"parks": 5, "vibrant": 5}, "waypoints": [a, b]});
        let (st, _) = call(&app, paths::ROUTE, body.clone()).await;
        assert_eq!(st, 200);
        settle_all(&app);
        assert_eq!(cache(&app).tt_len(), 0, "1st hit below threshold must not enqueue");

        let (st, _) = call(&app, paths::ROUTE, body).await;
        assert_eq!(st, 200);
        settle_all(&app);
        assert_eq!(cache(&app).tt_len(), 1, "2nd hit reaching threshold must promote .tt");
        runner(&app).shutdown(Duration::from_secs(5));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

/// 7. Review regression tests:
/// - `tt_keep_free` never loosens the global `keep_free` floor (`.max(keep_free)`).
/// - Mid-build public->internal `.tt` promotion persists `"origin": "internal"` on disk
///   and reloads as `Origin::Internal` after restart.
/// - Eviction treats `ErrorKind::NotFound` on `remove_file` as success for both `.tt` and `.w`.
/// - `MAX_DEFER` is measured from `first_deferred` (never queue wait time).
#[tokio::test]
async fn tt_review_regressions_keep_free_floor_promotion_meta_not_found_evict_and_first_deferred() {
    let dir = scratch("review-regressions");
    let g = town();

    // 1. `tt_keep_free` cannot loosen global `keep_free` floor.
    {
        let pool = write_pool(g, &dir.join("floor-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let s = Settings {
            dir: dir.join("floor-pot"),
            files: [(reg.clone(), 2)].into_iter().collect(),
            tt_files: [(reg, 2)].into_iter().collect(),
            keep_free: u64::MAX,
            tt_keep_free: Some(0), // Must NOT override stricter `keep_free`!
            threads: 1,
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        let p = wide_bike();
        assert_eq!(
            cache(&app).request_tt_with_origin(&p, Origin::Internal),
            TtRequestOutcome::Refused(TtRefusal::DiskFull),
            "tt_keep_free must never weaken global keep_free"
        );
        runner(&app).shutdown(Duration::from_secs(5));
    }

    // 2. Mid-build public->internal `.tt` promotion persists `"origin": "internal"` to disk
    //    and reloads as `Origin::Internal` across restart.
    {
        let pool = write_pool(g, &dir.join("promo-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let s = Settings {
            dir: dir.join("promo-pot"),
            files: [(reg.clone(), 2)].into_iter().collect(),
            tt_files: [(reg.clone(), 2)].into_iter().collect(),
            keep_free: 0,
            tt_keep_free: Some(0),
            tt_per_hour: 4,
            tt_public_per_hour: 2,
            tt_frontal_mb: 64,
            threads: 1,
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        let p = wide_bike();
        let h = tt_hash(g, &p);

        let (go, entered) = hold_tt(&app);
        assert_eq!(cache(&app).request_tt_with_origin(&p, Origin::Public), TtRequestOutcome::Queued);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();

        // Promote mid-build to Internal!
        assert_eq!(cache(&app).request_tt_with_origin(&p, Origin::Internal), TtRequestOutcome::Building);
        release_tt(&app);
        drop(go);
        settle_all(&app);

        assert_eq!(cache(&app).tt_origin_of(&h), Some(Origin::Internal));
        let path = cache(&app).dir().join(tt_file_name(&h));
        assert_eq!(&std::fs::read(&path).unwrap()[..8], turn_table::MAGIC_V2);
        assert_eq!(
            read_origin(&path, turn_table::MAGIC_V2),
            Origin::Internal,
            "mid-build promoted .tt must persist origin=internal on disk"
        );
        runner(&app).shutdown(Duration::from_secs(5));

        // Reload on a fresh Cache to confirm persisted internal origin survives restart.
        let hier = dir.join("promo-map").join("town.swmap.hier");
        let reloaded_pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier, g).unwrap());
        let new_runner = Runner::start(1, 0, usize::MAX).unwrap();
        let (reopened, _) = Cache::open_with_tt(
            &reg,
            &dir.join("promo-pot"),
            2,
            TtCacheConfig {
                files: 2,
                keep_free: Some(0),
                frontal_mb: 64,
            },
            g,
            reloaded_pool,
            new_runner.clone(),
            Default::default(),
        )
        .unwrap();
        assert_eq!(reopened.tt_origin_of(&h), Some(Origin::Internal));
        new_runner.shutdown(Duration::from_secs(5));
    }

    // 3. `ErrorKind::NotFound` during eviction `remove_file` completes eviction cleanly
    //    for both `.tt` and `.w` instead of rolling back and wedging eviction.
    {
        let app = served_tt(&dir.join("notfound-evict"), 1, 1);
        let p = wide_bike();
        let w_key = profiles::weights_key(g, &p);
        let t_key = tt_hash(g, &p);
        assert!(cache(&app).request(&w_key, &p));
        assert_eq!(cache(&app).request_tt_with_origin(&p, Origin::Internal), TtRequestOutcome::Queued);
        settle_all(&app);
        assert!(cache(&app).has_profile(&w_key, &p));
        assert!(cache(&app).has_tt_profile(&p));

        // Simulate an operator deleting both files on disk before eviction runs.
        std::fs::remove_file(cache(&app).dir().join(file_name(&w_key))).unwrap();
        std::fs::remove_file(cache(&app).dir().join(tt_file_name(&t_key))).unwrap();

        assert!(
            cache(&app).evict(&w_key, Origin::Internal, false).is_ok(),
            "NotFound during .w eviction must succeed"
        );
        assert!(!cache(&app).has(&w_key));
        assert!(
            cache(&app).evict_tt(&t_key, Origin::Internal).is_ok(),
            "NotFound during .tt eviction must succeed"
        );
        assert!(!cache(&app).has_tt(&t_key));
        assert!(app.maps[0].turn_table_for(&p).is_none());
        runner(&app).shutdown(Duration::from_secs(5));
    }

    // 4. `MAX_DEFER` is measured from `first_deferred`, so a fresh `.tt` job that
    //    only waited in queue (never deferred yet) builds cleanly, while a job
    //    whose `first_deferred` exceeded `MAX_DEFER` refuses without failing.
    {
        let app = served_tt(&dir.join("first-deferred"), 2, 2);
        let p_fresh = custom_bike(json!({"parks": 2, "vibrant": 3}));
        let h_fresh = tt_hash(g, &p_fresh);
        let p_exp = custom_bike(json!({"parks": 4, "vibrant": 3}));
        let h_exp = tt_hash(g, &p_exp);
        {
            let mut q = runner(&app).queue.lock().unwrap();
            // Fresh job with `ready` in the past (simulating long queue wait) and `first_deferred: None`.
            q.tt_jobs.push_back(Job {
                cache: cache(&app).clone(),
                kind: JobKind::TurnTable,
                origin: Origin::Internal,
                key: h_fresh.clone(),
                params: p_fresh.clone(),
                ready: Instant::now() - Duration::from_secs(7200),
                first_deferred: None,
            });
            // Already-deferred job whose `first_deferred` exceeded `MAX_DEFER`.
            q.tt_jobs.push_back(Job {
                cache: cache(&app).clone(),
                kind: JobKind::TurnTable,
                origin: Origin::Internal,
                key: h_exp.clone(),
                params: p_exp.clone(),
                ready: Instant::now(),
                first_deferred: Some(Instant::now() - MAX_DEFER - Duration::from_secs(1)),
            });
            runner(&app).wake.notify_all();
        }
        settle_all(&app);
        assert!(
            cache(&app).has_tt_profile(&p_fresh),
            "long queue wait without prior deferral must never expire a fresh job"
        );
        assert!(!cache(&app).has_tt_profile(&p_exp), "expired first_deferred job must be refused");
        assert_eq!(cache(&app).health()["turnTables"]["failed"], 0);
        assert_eq!(cache(&app).health()["turnTables"]["refused"], 1);
        runner(&app).shutdown(Duration::from_secs(5));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

/// 8. Cross-lane memory and disk admission reservations:
/// - While `.tt` is active, `.w`'s memory probe receives `w_mem + tt_mem`,
///   deferring when the combined budget exceeds available RAM and succeeding
///   when combined fits.
/// - While `.tt` holds a disk reservation, `.w` defers when `free < w_disk + tt_disk + keep_free`
///   (while solo fits) and succeeds immediately once `.tt` clears its reservation.
/// - Reservations reset to `(0, 0)` on both normal completion and panic unwind.
#[tokio::test]
async fn tt_cross_lane_memory_and_disk_reservations_prevent_double_booking_and_clear_on_drop() {
    let dir = scratch("cross-lane-reserve");
    let g = town();

    // Part A: Cross-lane memory reservation + clear on completion and panic.
    {
        let app = served_tt(&dir.join("mem"), 2, 2);
        let topology = cache(&app).pool.topology();
        let w_mem = estimated_w_mem_bytes(topology);
        let tt_mem = estimated_tt_anon_bytes(g, topology, cache(&app).tt_frontal_bytes() as u64);
        let tt_disk = estimated_tt_bytes(topology).saturating_add(estimated_spill_bytes(topology));
        assert!(w_mem > 0 && tt_mem > 0 && tt_disk > 0);

        // Allow `.tt` alone, but reject `w_mem + tt_mem` combined!
        let mem_limit = Arc::new(AtomicU64::new(tt_mem + w_mem - 1));
        let seen_needs: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let limit_hook = mem_limit.clone();
        let seen_hook = seen_needs.clone();
        *runner(&app).probe.lock().unwrap() = Arc::new(move |need| {
            seen_hook.lock().unwrap().push(need);
            if need > limit_hook.load(Ordering::Relaxed) {
                Err(format!("need {need} exceeds limit"))
            } else {
                Ok(())
            }
        });

        let p_tt = wide_bike();
        let p_w = custom_bike(json!({"parks": 3, "vibrant": 4}));
        let k_w = profiles::weights_key(g, &p_w);

        let (go_tt, entered_tt) = hold_tt(&app);
        assert_eq!(cache(&app).request_tt_with_origin(&p_tt, Origin::Internal), TtRequestOutcome::Queued);
        entered_tt.recv_timeout(Duration::from_secs(10)).unwrap();

        // While `.tt` is held mid-build, its reservation must be active.
        {
            let res = *runner(&app).admission.lock().unwrap();
            assert_eq!(res.turn_table, LaneReservation { mem: tt_mem, disk: tt_disk });
            assert_eq!(res.weights, LaneReservation::default());
        }

        // Enqueue `.w`: probe MUST see `w_mem + tt_mem` and defer cleanly!
        assert!(cache(&app).request(&k_w, &p_w));
        let t = Instant::now();
        while cache(&app).health()["deferred"].as_u64().unwrap_or(0) == 0 {
            assert!(t.elapsed() < Duration::from_secs(10), "expected .w to defer under combined memory limit");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            seen_needs.lock().unwrap().contains(&(w_mem + tt_mem)),
            "scalar .w probe must include active .tt memory reservation: {:?}",
            *seen_needs.lock().unwrap()
        );
        assert!(!cache(&app).has_profile(&k_w, &p_w));
        assert_eq!(
            runner(&app).admission.lock().unwrap().weights,
            LaneReservation::default(),
            "deferred .w must hold zero reservation"
        );

        // Raise limit to `w_mem + tt_mem`: combined now fits -> `.w` completes while `.tt` is STILL held!
        mem_limit.store(w_mem + tt_mem, Ordering::Relaxed);
        {
            let mut q = runner(&app).queue.lock().unwrap();
            for j in &mut q.jobs {
                j.ready = Instant::now();
            }
            runner(&app).wake.notify_all();
        }
        let t = Instant::now();
        while runner(&app).preparing_count(app.maps[0].region()) > 0 {
            assert!(t.elapsed() < Duration::from_secs(15), ".w should succeed once combined memory fits");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cache(&app).has_profile(&k_w, &p_w));
        assert!(!cache(&app).has_tt_profile(&p_tt), ".tt must still be held mid-build after .w completed");
        {
            let res = *runner(&app).admission.lock().unwrap();
            assert_eq!(res.weights, LaneReservation::default(), ".w reservation clears on completion");
            assert_eq!(res.turn_table, LaneReservation { mem: tt_mem, disk: tt_disk });
        }

        // Release `.tt` -> completes and zeroes `.tt` reservation!
        release_tt(&app);
        drop(go_tt);
        settle_all(&app);
        assert!(cache(&app).has_tt_profile(&p_tt));
        {
            let res = *runner(&app).admission.lock().unwrap();
            assert_eq!(res.weights, LaneReservation::default());
            assert_eq!(res.turn_table, LaneReservation::default());
        }

        // Panic on `.tt` lane must ALSO zero `.tt` reservation via RAII Drop!
        let p_panic = custom_bike(json!({"parks": 4, "vibrant": 2}));
        runner(&app).tt_panic_next.store(true, Ordering::Relaxed);
        assert_eq!(cache(&app).request_tt_with_origin(&p_panic, Origin::Internal), TtRequestOutcome::Queued);
        settle_all(&app);
        assert_eq!(cache(&app).health()["turnTables"]["failed"], 1);
        assert_eq!(
            runner(&app).admission.lock().unwrap().turn_table,
            LaneReservation::default(),
            "panicked .tt build must clear reservation on Drop"
        );

        runner(&app).shutdown(Duration::from_secs(5));
    }

    // Part B: Cross-lane disk reservation defers `.w` when `free < w_disk + tt_disk + keep_free`
    // (even though each fits solo) and succeeds once `.tt` clears its disk reservation.
    {
        let pool = write_pool(g, &dir.join("disk-map"), POOL);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let reg = map.region().to_string();
        let keep_free = 100 << 20; // 100 MiB reserve
        let s = Settings {
            dir: dir.join("disk-pot"),
            files: [(reg.clone(), 2)].into_iter().collect(),
            tt_files: [(reg.clone(), 2)].into_iter().collect(),
            keep_free,
            tt_keep_free: None,
            tt_frontal_mb: 64,
            threads: 1,
            per_hour: 10,
            tt_per_hour: 10,
            memory_margin: 0,
            ..Settings::default()
        };
        let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
        *runner(&app).probe.lock().unwrap() = Arc::new(|_| Ok(()));

        let topology = cache(&app).pool.topology();
        let w_disk = estimated_w_bytes(topology);
        let tt_disk = estimated_tt_bytes(topology).saturating_add(estimated_spill_bytes(topology));
        assert!(tt_disk > w_disk);
        // Enough free space for `.tt` alone or `.w` alone, NOT both simultaneously!
        let simulated_free = keep_free + tt_disk + (w_disk / 2);
        *runner(&app).disk_free_override.lock().unwrap() = Some(simulated_free);

        let p_tt = wide_bike();
        let p_w = custom_bike(json!({"parks": 3, "vibrant": 4}));
        let k_w = profiles::weights_key(g, &p_w);

        let (go_tt, entered_tt) = hold_tt(&app);
        assert_eq!(cache(&app).request_tt_with_origin(&p_tt, Origin::Internal), TtRequestOutcome::Queued);
        entered_tt.recv_timeout(Duration::from_secs(10)).unwrap();

        // While `.tt` holds `tt_disk`, `.w` must defer on concurrent disk reserve (NOT refuse!).
        assert!(cache(&app).request(&k_w, &p_w));
        let t = Instant::now();
        while cache(&app).health()["deferred"].as_u64().unwrap_or(0) == 0 {
            assert!(t.elapsed() < Duration::from_secs(10), "expected .w to defer on concurrent disk reserve");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cache(&app).health()["lastDeferred"], "concurrent customization disk reserve");
        assert_eq!(cache(&app).health()["refused"], 0);
        assert!(!cache(&app).has_profile(&k_w, &p_w));

        // Let `.tt` finish and drop its disk reservation, then wake `.w` -> succeeds!
        release_tt(&app);
        drop(go_tt);
        let t = Instant::now();
        while runner(&app).tt_preparing_count(&reg) > 0 {
            assert!(t.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cache(&app).has_tt_profile(&p_tt));
        assert_eq!(runner(&app).admission.lock().unwrap().turn_table, LaneReservation::default());
        {
            let mut q = runner(&app).queue.lock().unwrap();
            for j in &mut q.jobs {
                j.ready = Instant::now();
            }
            runner(&app).wake.notify_all();
        }
        settle_all(&app);
        assert!(cache(&app).has_profile(&k_w, &p_w));
        assert_eq!(cache(&app).health()["refused"], 0);
        runner(&app).shutdown(Duration::from_secs(5));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

/// 9. Cached `SWTTCH02` `.tt` files reload cleanly on server restart, preserve
///    `"origin": "public"`, serve routes accurately, and evict cleanly via `Pool`.
#[tokio::test]
async fn v2_tt_cache_startup_reload_preserves_public_origin_serves_and_evicts() {
    let dir = scratch("v2-reload");
    let g = town();
    let p_custom = wide_bike();
    let prof = turn_table::Profile::of(g, "custom", &p_custom).unwrap();
    let key = prof.key_hash();

    // Open once to create the build cache directory, then write a SWTTCH02 file
    // tagged `"origin": "public"` into it and reopen to exercise startup reload.
    let (cache_dir, pool) = {
        let app0 = served_tt(&dir.join("seed"), 2, 2);
        let d = cache(&app0).dir().to_path_buf();
        let p = cache(&app0).pool.clone();
        runner(&app0).shutdown(Duration::from_secs(5));
        (d, p)
    };
    let v2_path = cache_dir.join(tt_file_name(&key));
    let opts = turn_table::StreamOptions {
        perfect_prune: true,
        format: turn_table::TtFormat::V2 { hot_min: 8 },
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(&v2_path, g, pool.topology(), &pool.id, &prof, &opts, &json!({ "origin": "public" }), &|| false)
        .unwrap()
        .unwrap();

    // Reopen Cache on the same directory and verify V2 reload + public origin + serving + eviction!
    let map = Map::new(g).with_hierarchy(Some(pool.clone()));
    let reg = map.region().to_string();
    let new_runner = Runner::start(1, 0, usize::MAX).unwrap();
    let (reopened, removed) = Cache::open_with_tt(
        &reg,
        &dir.join("seed").join("potentials"),
        2,
        TtCacheConfig {
            files: 2,
            keep_free: Some(0),
            frontal_mb: 64,
        },
        g,
        pool.clone(),
        new_runner.clone(),
        Default::default(),
    )
    .unwrap();
    assert!(removed.is_empty(), "V2 cached .tt must not be removed on reload: {removed:?}");
    assert!(reopened.has_tt_profile(&p_custom));
    assert_eq!(
        reopened.tt_origin_of(&key),
        Some(Origin::Public),
        "SWTTCH02 reload must preserve public origin via read_origin_any"
    );
    let loaded_tt = pool.turn_table_for(g, &p_custom).expect("V2 loaded into pool");
    assert_eq!(loaded_tt.format_version(), 2);

    // Confirm V2 routes cleanly and then evicts cleanly from Pool + disk.
    let mut s_astar = sidewinder_core::search::Search::new(g);
    let mut s_v2 = sidewinder_core::search::Search::new(g);
    let m_base = sidewinder_core::cost::Metric::lazy(g, p_custom.clone());
    let m_v2 = m_base.clone().with_turn_table(Some(loaded_tt));
    let sa = at(g, 3, 0.4);
    let sb = at(g, 200.min((g.n_edges() - 1) as u32), 0.6);
    let want = s_astar.route(g, &m_base, &sa, &sb).unwrap();
    let got = s_v2.route(g, &m_v2, &sa, &sb).unwrap();
    assert_eq!(s_v2.last_turn_table, turn_table::Outcome::Used);
    assert!((got.weight - want.weight).abs() <= want.weight.abs() * 1e-4 + 1e-2);
    drop(m_v2);

    assert!(reopened.evict_tt(&key, Origin::Public).is_ok());
    assert!(!reopened.has_tt(&key));
    assert!(pool.turn_table_for(g, &p_custom).is_none());
    assert!(!v2_path.exists());

    new_runner.shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 10. Backward compatibility: a pre-existing cached `SWTTCH01` `.tt` file on a
///     full (`has_down`) `.hier` reloads cleanly on restart and coexists with
///     newly built `SWTTCH02` dynamic `.tt` files.
#[tokio::test]
async fn legacy_v1_tt_reloads_on_full_hier_alongside_new_v2_dynamic_tt() {
    let dir = scratch("v1-compat-reload");
    let g = town();
    let p_v1 = custom_bike(json!({"parks": 3, "vibrant": 3}));
    let prof_v1 = turn_table::Profile::of(g, "custom", &p_v1).unwrap();
    let key_v1 = prof_v1.key_hash();

    let (cache_dir, pool) = {
        let app0 = served_tt(&dir.join("seed"), 2, 2);
        let d = cache(&app0).dir().to_path_buf();
        let p = cache(&app0).pool.clone();
        runner(&app0).shutdown(Duration::from_secs(5));
        (d, p)
    };
    assert!(pool.has_down());
    let v1_path = cache_dir.join(tt_file_name(&key_v1));
    let opts = turn_table::StreamOptions {
        perfect_prune: true,
        format: turn_table::TtFormat::V1,
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(
        &v1_path,
        g,
        pool.topology(),
        &pool.id,
        &prof_v1,
        &opts,
        &json!({ "origin": "internal" }),
        &|| false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(&std::fs::read(&v1_path).unwrap()[..8], turn_table::MAGIC);

    let map = Map::new(g).with_hierarchy(Some(pool.clone()));
    let reg = map.region().to_string();
    let s = Settings {
        dir: dir.join("seed").join("potentials"),
        files: [(reg.clone(), 2)].into_iter().collect(),
        tt_files: [(reg, 2)].into_iter().collect(),
        keep_free: 0,
        tt_keep_free: Some(0),
        tt_frontal_mb: 64,
        threads: 1,
        memory_margin: 0,
        ..Settings::default()
    };
    let app = Arc::new(App::of(map).with_customizer(&s).unwrap());
    assert!(cache(&app).has_tt_profile(&p_v1), "legacy V1 .tt must reload on full .hier");
    assert_eq!(pool.turn_table_for(g, &p_v1).unwrap().format_version(), 1);
    assert!(pool.order_if_loaded().is_some(), "loaded V1 .tt populates Pool::order");

    // Newly requested dynamic `.tt` builds as `SWTTCH02` alongside the reloaded V1 `.tt`.
    let p_v2 = wide_bike();
    let key_v2 = tt_hash(g, &p_v2);
    assert_eq!(cache(&app).request_tt_with_origin(&p_v2, Origin::Internal), TtRequestOutcome::Queued);
    settle_all(&app);
    let v2_path = cache(&app).dir().join(tt_file_name(&key_v2));
    assert_eq!(&std::fs::read(&v2_path).unwrap()[..8], turn_table::MAGIC_V2);
    assert_eq!(pool.turn_table_for(g, &p_v2).unwrap().format_version(), 2);

    runner(&app).shutdown(Duration::from_secs(5));
    std::fs::remove_dir_all(&dir).unwrap();
}
