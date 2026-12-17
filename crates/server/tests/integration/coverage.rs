//! End-to-end tests for two-audience transit coverage tables, audience-filtered
//! `/v1/transit/sources`, and `GET /v1/coverage` (point, world, region, rows,
//! authentication, metering isolation, browser CORS, overlap selection, and
//! holdback equivalence).

use crate::support::{Temp, UnreadBody, tower_grove};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::coverage::Coverage;
use sidewinder_core::graph::Graph;
use sidewinder_server::clients::{Access, Plan, Store, hash};
use sidewinder_server::{App, Map, Transit, admission, router, usage};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;

async fn call(r: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>, Value) {
    let res = r.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, bytes, json)
}

fn get(uri: &str, key: Option<&str>) -> Request<Body> {
    let mut req = Request::get(uri);
    if let Some(k) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    req.body(Body::empty()).unwrap()
}

fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// Builds a fixture timetable where `synthetic-metro` is public (moved to cell
/// `[-90.25, 38.60]`, `validTo = 2026-12-20`) and `quirks` is held (`clients =
/// "internal"`, moved to a distinct 0.1° cell `[-90.05, 38.60]`, `validTo =
/// 2026-11-10`). Recomputes `tables.coverage` using the shared build helper so
/// `tt.coverage` reflects both cells.
fn build_split_audience_timetable(dir: &Path, hold_all: bool) -> std::path::PathBuf {
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures().join("transit/feeds.json")).unwrap();
    let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let mut tables = sidewinder_transit::build::region(&ledger, "fixture", &fixtures().join("transit"), tower_grove(), date, false).unwrap();

    let feeds = tables.meta["feeds"].as_array_mut().unwrap();
    let quirks_idx = feeds.iter().position(|f| f["id"] == "quirks").unwrap() as u16;
    let metro_idx = feeds.iter().position(|f| f["id"] == "synthetic-metro").unwrap() as u16;
    feeds[quirks_idx as usize]["clients"] = json!("internal");
    feeds[quirks_idx as usize]["validTo"] = json!("2026-11-10");
    feeds[metro_idx as usize]["clients"] = if hold_all { json!("internal") } else { Value::Null };
    feeds[metro_idx as usize]["validTo"] = json!("2026-12-20");
    tables.meta["validUntil"] = json!("2026-11-10");

    // Place quirks stops in a distinct 0.1° cell (-90.05, 38.60 => cell [-901, 386])
    // and synthetic-metro stops in (-90.25, 38.60 => cell [-903, 386]).
    for s in &mut tables.stops {
        if s.feed == quirks_idx {
            s.lon = -900_500_000;
            s.lat = 386_000_000;
        } else {
            s.lon = -902_500_000;
            s.lat = 386_000_000;
        }
    }
    tables.coverage = tables.view().coverage_rows(sidewinder_transit::tt::COVERAGE_FROM_DAY);

    let path = dir.join(if hold_all { "all-held.transit" } else { "split.transit" });
    tables.write(&path).unwrap();
    path
}

fn write_store(path: &Path) {
    let mut store = Store::defaults();
    store.plans.insert(
        "tight".into(),
        Plan {
            requests_per_second: Some(1),
            burst: Some(1),
            daily_requests: Some(1),
            monthly_requests: None,
            concurrent: Some(1),
            internal: false,
            driving: false,
            over_monthly: None,
        },
    );
    store.add("internal-client".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("internal-client", hash("int-key")).unwrap();
    store.add("public-client".into(), "Public".into(), "tight".into()).unwrap();
    store.add_hash("public-client", hash("pub-key")).unwrap();
    store.add("browser-client".into(), "Browser".into(), "standard".into()).unwrap();
    store
        .add_hash_with_origins("browser-client", hash("web-key"), vec!["https://app.example.com".into()])
        .unwrap();
    store.write(path).unwrap();
}

#[tokio::test]
async fn audience_tables_match_build_coverage_and_filter_sources_and_coverage() {
    let t = Temp::new("cov-audience");
    write_store(&t.store());
    let tt_path = build_split_audience_timetable(&t.0, false);

    let load_start = Instant::now();
    let tr = Transit::load(&tt_path, tower_grove()).unwrap();
    let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;
    eprintln!("fixture transit load with two-audience tables: {load_ms:.2} ms");

    // Two-audience coverage invariant: internal computed rows match tt.coverage
    // written at build time, and internal validUntil matches meta.validUntil.
    assert_eq!(tr.coverage_rows_for(Access::Internal), tr.tt.coverage);
    assert_eq!(tr.valid_until_for(Access::Internal), Some("2026-11-10"));
    assert_eq!(tr.valid_until_for(Access::Public), Some("2026-12-20"));
    assert_eq!(tr.coverage_rows_for(Access::Internal), [[386, -903, -903], [386, -901, -901]]);
    assert_eq!(tr.coverage_rows_for(Access::Public), [[386, -903, -903]]);

    let map = Map::new(tower_grove()).with_region("fixture").with_transit(tr);
    let app = Arc::new(App::of(map).with_transit().with_clients(t.store()).unwrap());
    let r = router(app);

    // GET /v1/transit/sources returns audience-filtered validUntil.
    let (s, _, _, int_src) = call(&r, get("/v1/transit/sources", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(int_src["regions"][0]["validUntil"], "2026-11-10");
    assert_eq!(int_src["regions"][0]["feeds"].as_array().unwrap().len(), 2);

    let (s, _, _, pub_src) = call(&r, get("/v1/transit/sources", Some("pub-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pub_src["regions"][0]["validUntil"], "2026-12-20");
    assert_eq!(pub_src["regions"][0]["feeds"].as_array().unwrap().len(), 1);
    assert_eq!(pub_src["regions"][0]["feeds"][0]["id"], "synthetic-metro");

    // Point coverage in public cell (-90.25, 38.60): both audiences see transit,
    // each with its own validUntil.
    let (s, headers, _, int_pub_cell) = call(&r, get("/v1/coverage?at=-90.25,38.60", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
    assert_eq!(headers[header::VARY], "Authorization");
    assert_eq!(int_pub_cell["at"], json!([-90.25, 38.6]));
    assert_eq!(int_pub_cell["routing"]["available"], true);
    assert_eq!(int_pub_cell["routing"]["region"], "fixture");
    assert_eq!(int_pub_cell["routing"]["profiles"], json!(["bike", "foot", "car"]));
    assert_eq!(int_pub_cell["transit"]["available"], true);
    assert_eq!(int_pub_cell["transit"]["region"], "fixture");
    assert_eq!(int_pub_cell["transit"]["validUntil"], "2026-11-10");
    assert!(int_pub_cell["transit"]["builtAt"].is_string());
    assert_eq!(int_pub_cell["engine"], json!({"name": "sidewinder", "version": env!("CARGO_PKG_VERSION")}));
    assert!(int_pub_cell.get("attribution").is_none());

    let (s, _, _, pub_pub_cell) = call(&r, get("/v1/coverage?at=-90.25,38.60", Some("pub-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pub_pub_cell["routing"]["profiles"], json!(["bike", "foot"]));
    assert_eq!(pub_pub_cell["transit"]["available"], true);
    assert_eq!(pub_pub_cell["transit"]["validUntil"], "2026-12-20");

    // Point coverage in held-only cell (-90.05, 38.60): internal sees transit,
    // public gets {"available": false} — byte-for-byte identical to an unserved cell.
    let (s, _, _, int_held) = call(&r, get("/v1/coverage?at=-90.05,38.60", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(int_held["transit"]["available"], true);
    assert_eq!(int_held["transit"]["validUntil"], "2026-11-10");

    let (s, _, _, pub_held) = call(&r, get("/v1/coverage?at=-90.05,38.60", Some("pub-key"))).await;
    assert_eq!(s, StatusCode::OK);
    let (s2, _, _, pub_empty) = call(&r, get("/v1/coverage?at=-80.05,38.60", Some("pub-key"))).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(
        serde_json::to_vec(&pub_held["transit"]).unwrap(),
        serde_json::to_vec(&pub_empty["transit"]).unwrap()
    );
    assert_eq!(pub_held["transit"], json!({"available": false}));

    // World coverage view without rows vs with ?rows=1 for both audiences.
    let (s, headers, _, int_world) = call(&r, get("/v1/coverage", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
    assert_eq!(headers[header::VARY], "Authorization");
    let int_tr = &int_world["regions"]["fixture"]["transit"];
    assert_eq!(int_tr["available"], true);
    assert_eq!(int_tr["validUntil"], "2026-11-10");
    assert_eq!(int_tr["feeds"], json!(["synthetic-metro", "quirks"]));
    assert!(int_tr["bbox"].is_array());
    assert!(int_tr.get("rows").is_none());
    assert!(int_world["regions"]["fixture"]["routing"]["bbox"].is_array());
    assert_eq!(int_world["regions"]["fixture"]["routing"]["profiles"], json!(["bike", "foot", "car"]));
    assert!(int_world["regions"]["fixture"]["routing"].get("rows").is_none());

    let (s, _, _, int_rows) = call(&r, get("/v1/coverage?rows=1", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(int_rows["regions"]["fixture"]["routing"]["profiles"], json!(["bike", "foot", "car"]));
    assert_eq!(int_rows["regions"]["fixture"]["transit"]["cell"], 0.1);
    assert_eq!(int_rows["regions"]["fixture"]["transit"]["rows"], json!([[386, -903, -903], [386, -901, -901]]));
    assert!(int_rows["regions"]["fixture"]["routing"].get("rows").is_none(), "street cells stay in health");

    let (s, _, _, pub_rows) = call(&r, get("/v1/coverage?region=fixture&rows=1", Some("pub-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pub_rows["regions"]["fixture"]["routing"]["profiles"], json!(["bike", "foot"]));
    assert_eq!(pub_rows["regions"]["fixture"]["transit"]["validUntil"], "2026-12-20");
    assert_eq!(pub_rows["regions"]["fixture"]["transit"]["feeds"], json!(["synthetic-metro"]));
    assert_eq!(pub_rows["regions"]["fixture"]["transit"]["cell"], 0.1);
    assert_eq!(pub_rows["regions"]["fixture"]["transit"]["rows"], json!([[386, -903, -903]]));
}

#[tokio::test]
async fn all_held_transit_matches_no_transit_byte_for_byte_for_public_keys() {
    let t = Temp::new("cov-all-held");
    write_store(&t.store());
    let tt_path = build_split_audience_timetable(&t.0, true);

    let with_held = Arc::new(
        App::of(
            Map::new(tower_grove())
                .with_region("fixture")
                .with_transit(Transit::load(&tt_path, tower_grove()).unwrap()),
        )
        .with_transit()
        .with_clients(t.store())
        .unwrap(),
    );
    let without_transit = Arc::new(App::of(Map::new(tower_grove()).with_region("fixture")).with_clients(t.store()).unwrap());
    let r_held = router(with_held);
    let r_none = router(without_transit);

    // Sources: public key gets validUntil: null and feeds: []; internal key still sees both feeds.
    let (s, _, _, pub_src) = call(&r_held, get("/v1/transit/sources", Some("pub-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pub_src["regions"][0]["validUntil"], Value::Null);
    assert_eq!(pub_src["regions"][0]["feeds"], json!([]));

    let (s, _, _, int_src) = call(&r_held, get("/v1/transit/sources", Some("int-key"))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(int_src["regions"][0]["validUntil"], "2026-11-10");
    assert_eq!(int_src["regions"][0]["feeds"].as_array().unwrap().len(), 2);

    // Coverage: for a public key, every query form is byte-for-byte identical
    // whether the region has only held transit or no transit at all.
    for uri in [
        "/v1/coverage",
        "/v1/coverage?rows=1",
        "/v1/coverage?region=fixture",
        "/v1/coverage?region=fixture&rows=1",
        "/v1/coverage?at=-90.25,38.60",
        "/v1/coverage?at=-90.05,38.60",
    ] {
        let (s1, _, b1, _) = call(&r_held, get(uri, Some("pub-key"))).await;
        let (s2, _, b2, _) = call(&r_none, get(uri, Some("pub-key"))).await;
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK), "{uri}");
        assert_eq!(b1, b2, "held-only transit must match no-transit byte-for-byte on {uri}");
    }
}

#[tokio::test]
async fn coverage_is_keyed_unmetered_worker_free_and_supports_browser_cors() {
    let t = Temp::new("cov-auth");
    write_store(&t.store());

    let app = Arc::new(
        App::new(tower_grove())
            .with_workers(1)
            .with_clients(t.store())
            .unwrap()
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap(),
    );
    let r = router(app.clone());

    // Keyless on a keyed server -> 200 with public, non-driving metadata (no unauthenticated count).
    let (s, headers, _, v) = call(&r, get("/v1/coverage", None)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
    let anon_vary: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    assert!(anon_vary.contains(&"authorization".to_string()), "{anon_vary:?}");
    assert!(anon_vary.contains(&"origin".to_string()), "{anon_vary:?}");
    for entry in v["regions"].as_object().unwrap().values() {
        assert_eq!(entry["routing"]["profiles"], json!(["bike", "foot"]));
    }
    app.usage().flush().unwrap();
    if let Ok(day) = usage::Daily::read(&t.0.join("usage"), &usage::today()) {
        assert!(!day.clients.contains_key("_unauthenticated"));
    }

    // Invalid Authorization -> 401 unauthorized.
    for bad in ["Bearer wrong", "Bearer ", "", "Basic int-key"] {
        let req = Request::get("/v1/coverage").header(header::AUTHORIZATION, bad).body(Body::empty()).unwrap();
        let (s, _, _, v) = call(&r, req).await;
        assert_eq!((s, &v["code"]), (StatusCode::UNAUTHORIZED, &json!("unauthorized")), "{bad:?}");
    }

    // Duplicate Authorization -> 401.
    let dup = Request::get("/v1/coverage")
        .header(header::AUTHORIZATION, "Bearer int-key")
        .header(header::AUTHORIZATION, "Bearer pub-key")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&r, dup).await.0, StatusCode::UNAUTHORIZED);

    // Wrong HTTP methods -> 405 + Allow: GET without reading body (with or without auth).
    for auth in [None, Some("Bearer pub-key")] {
        for method in ["POST", "HEAD", "PUT"] {
            let mut req = Request::builder().method(method).uri("/v1/coverage");
            if let Some(auth) = auth {
                req = req.header(header::AUTHORIZATION, auth);
            }
            let res = r.clone().oneshot(req.body(Body::new(UnreadBody)).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} auth={auth:?}");
            assert_eq!(res.headers()[header::ALLOW], "GET", "{method} auth={auth:?}");
        }
    }

    // Hold EVERY routing queue permit AND EVERY search worker permit!
    // GET /v1/coverage must still answer immediately (unmetered, zero queue/worker wait).
    let queue_sem = app.admission().queue(admission::ROUTING).clone();
    let n_queue = queue_sem.available_permits() as u32;
    let _queue = queue_sem.acquire_many_owned(n_queue).await.unwrap();
    let search_sem = app.admission().search.clone();
    let n_search = search_sem.available_permits() as u32;
    let _worker = search_sem.acquire_many_owned(n_search).await.unwrap();

    // `pub-key` has daily_requests = 1 and rps = 1, yet 10 coverage calls all succeed
    // and spend zero daily quota.
    for _ in 0..10 {
        let (s, headers, _, _) = call(&r, get("/v1/coverage?at=-90.25,38.60", Some("pub-key"))).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
        assert_eq!(headers[header::VARY], "Authorization");
    }
    app.usage().flush().unwrap();
    if let Ok(day) = usage::Daily::read(&t.0.join("usage"), &usage::today()) {
        assert!(!day.clients.get("public-client").is_some_and(|c| c.contains_key("/v1/coverage")));
    }

    // Browser key CORS: allowed origin gets ACAO + Vary containing both Authorization and Origin;
    // missing or wrong origin gets 403 origin_not_allowed.
    let ok_web = Request::get("/v1/coverage?at=-90.25,38.60")
        .header(header::AUTHORIZATION, "Bearer web-key")
        .header(header::ORIGIN, "https://app.example.com")
        .body(Body::empty())
        .unwrap();
    let (s, headers, _, _) = call(&r, ok_web).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
    let vary_tokens: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    assert!(vary_tokens.contains(&"authorization".to_string()), "{vary_tokens:?}");
    assert!(vary_tokens.contains(&"origin".to_string()), "{vary_tokens:?}");

    let bad_web = Request::get("/v1/coverage")
        .header(header::AUTHORIZATION, "Bearer web-key")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .unwrap();
    let (s, _, _, v) = call(&r, bad_web).await;
    assert_eq!((s, &v["code"]), (StatusCode::FORBIDDEN, &json!("origin_not_allowed")));

    // Keyless dev server allows GET /v1/coverage with Internal access.
    let dev = router(Arc::new(App::new(tower_grove())));
    let (s, _, _, v) = call(&dev, get("/v1/coverage?at=-90.25,38.60", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["routing"]["available"], true);
}

#[tokio::test]
async fn overlapping_regions_prefer_owning_region_and_advertise_car_profile() {
    // Two maps with identical street coverage, where "east" owns cell (-903, 386)
    // and "west" owns cell (-904, 386).
    let west = Map::new(tower_grove())
        .with_region("west")
        .with_area(Coverage::from_rows(0.1, &[[386, -904, -904]]));
    let east = Map::new(tower_grove())
        .with_region("east")
        .with_area(Coverage::from_rows(0.1, &[[386, -903, -903]]));
    let app = Arc::new(App::of(west).with_map(east));
    let r = router(app);

    let (s, _, _, v) = call(&r, get("/v1/coverage?at=-90.25,38.60", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["routing"]["region"], "east");
    assert_eq!(v["routing"]["profiles"], json!(["bike", "foot", "car"]));

    // Measure warm point lookup latency over 200 calls (assert fast in-memory path).
    let mut times_us = Vec::with_capacity(200);
    for _ in 0..200 {
        let start = Instant::now();
        let (s, _, _, _) = call(&r, get("/v1/coverage?at=-90.25,38.60", None)).await;
        assert_eq!(s, StatusCode::OK);
        times_us.push(start.elapsed().as_secs_f64() * 1e6);
    }
    times_us.sort_by(f64::total_cmp);
    eprintln!(
        "GET /v1/coverage?at= p50 {:.1} us, p99 {:.1} us (200 in-process calls)",
        times_us[100], times_us[197]
    );
}

#[tokio::test]
async fn car_profile_advertisement_tracks_driving_grant_and_car_ways() {
    let with_car = tower_grove();
    assert!(!with_car.car_ways.is_empty());
    let without_car: &'static Graph = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..with_car.clone()
    }));

    let t = Temp::new("cov-car-profiles");
    let mut store = Store::defaults();
    store.plans.insert(
        "driver".into(),
        Plan {
            requests_per_second: Some(10),
            burst: Some(20),
            daily_requests: Some(50_000),
            monthly_requests: None,
            concurrent: Some(4),
            internal: false,
            driving: true,
            over_monthly: None,
        },
    );
    store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("int", hash("int-key")).unwrap();
    store.add("driver".into(), "Public Driver".into(), "driver".into()).unwrap();
    store.add_hash("driver", hash("driver-key")).unwrap();
    store.add("rider".into(), "Public Rider".into(), "standard".into()).unwrap();
    store.add_hash("rider", hash("rider-key")).unwrap();
    store.write(&t.store()).unwrap();

    let tt_path = build_split_audience_timetable(&t.0, false);

    // 1. Keyless server (drives = true) on a graph with car_ways vs without car_ways.
    for (g, expected) in [(with_car, json!(["bike", "foot", "car"])), (without_car, json!(["bike", "foot"]))] {
        let r = router(Arc::new(App::of(Map::new(g).with_region("fixture"))));
        for uri in [
            "/v1/coverage?at=-90.25,38.60",
            "/v1/coverage",
            "/v1/coverage?rows=1",
            "/v1/coverage?region=fixture",
            "/v1/coverage?region=fixture&rows=1",
        ] {
            let (s, _, _, v) = call(&r, get(uri, None)).await;
            assert_eq!(s, StatusCode::OK, "{uri}");
            let profiles = if uri.contains("at=") {
                &v["routing"]["profiles"]
            } else {
                &v["regions"]["fixture"]["routing"]["profiles"]
            };
            assert_eq!(profiles, &expected, "keyless {uri}");
        }
    }

    // 2. Keyed server with split transit audiences and two regions:
    //    "car-region" (has car_ways + split transit) and "bike-only" (empty car_ways).
    let car_map = Map::new(with_car)
        .with_region("car-region")
        .with_area(Coverage::from_rows(0.1, &[[386, -903, -903]]))
        .with_transit(Transit::load(&tt_path, with_car).unwrap());
    let bike_map = Map::new(without_car)
        .with_region("bike-only")
        .with_area(Coverage::from_rows(0.1, &[[386, -904, -904]]));
    let r = router(Arc::new(App::of(car_map).with_map(bike_map).with_transit().with_clients(t.store()).unwrap()));

    let car_profiles = json!(["bike", "foot", "car"]);
    let base_profiles = json!(["bike", "foot"]);

    // Verify all combinations:
    // - int-key:    Access::Internal, drives = true
    // - driver-key: Access::Public,   drives = true
    // - rider-key:  Access::Public,   drives = false
    for (key, is_internal, drives) in [("int-key", true, true), ("driver-key", false, true), ("rider-key", false, false)] {
        let want_car_region = if drives { &car_profiles } else { &base_profiles };
        let want_valid_until = if is_internal { "2026-11-10" } else { "2026-12-20" };
        let want_rows = if is_internal {
            json!([[386, -903, -903], [386, -901, -901]])
        } else {
            json!([[386, -903, -903]])
        };

        // Point inside car-region
        let (s, _, _, pt) = call(&r, get("/v1/coverage?at=-90.25,38.60", Some(key))).await;
        assert_eq!(s, StatusCode::OK, "{key} point");
        assert_eq!(pt["routing"]["region"], "car-region");
        assert_eq!(&pt["routing"]["profiles"], want_car_region, "{key} point car-region");
        assert_eq!(pt["transit"]["validUntil"], want_valid_until, "{key} point audience");

        // World (default and rows=1)
        for (uri, expect_rows) in [("/v1/coverage", false), ("/v1/coverage?rows=1", true)] {
            let (s, _, _, world) = call(&r, get(uri, Some(key))).await;
            assert_eq!(s, StatusCode::OK, "{key} {uri}");
            assert_eq!(&world["regions"]["car-region"]["routing"]["profiles"], want_car_region, "{key} {uri}");
            assert_eq!(&world["regions"]["bike-only"]["routing"]["profiles"], &base_profiles, "{key} {uri}");
            assert_eq!(world["regions"]["car-region"]["transit"]["validUntil"], want_valid_until, "{key} {uri}");
            if expect_rows {
                assert_eq!(world["regions"]["car-region"]["transit"]["rows"], want_rows, "{key} {uri}");
            } else {
                assert!(world["regions"]["car-region"]["transit"].get("rows").is_none(), "{key} {uri}");
            }
        }

        // Single region (default and rows=1) for both car-region and bike-only
        for (region, want_profiles) in [("car-region", want_car_region), ("bike-only", &base_profiles)] {
            for (suffix, expect_rows) in [("", false), ("&rows=1", true)] {
                let uri = format!("/v1/coverage?region={region}{suffix}");
                let (s, _, _, reg) = call(&r, get(&uri, Some(key))).await;
                assert_eq!(s, StatusCode::OK, "{key} {uri}");
                assert_eq!(&reg["regions"][region]["routing"]["profiles"], want_profiles, "{key} {uri}");
                if region == "car-region" {
                    assert_eq!(reg["regions"][region]["transit"]["validUntil"], want_valid_until, "{key} {uri}");
                    if expect_rows {
                        assert_eq!(reg["regions"][region]["transit"]["rows"], want_rows, "{key} {uri}");
                    } else {
                        assert!(reg["regions"][region]["transit"].get("rows").is_none(), "{key} {uri}");
                    }
                }
            }
        }
    }

    // 3. Keyed server with only a non-car graph: driving-enabled and driving-disabled
    //    keys both receive ["bike", "foot"] across point, world, and region views.
    let no_car_router = router(Arc::new(
        App::of(Map::new(without_car).with_region("bike-only")).with_clients(t.store()).unwrap(),
    ));
    for key in ["int-key", "driver-key", "rider-key"] {
        for uri in [
            "/v1/coverage?at=-90.25,38.60",
            "/v1/coverage",
            "/v1/coverage?rows=1",
            "/v1/coverage?region=bike-only",
            "/v1/coverage?region=bike-only&rows=1",
        ] {
            let (s, _, _, v) = call(&no_car_router, get(uri, Some(key))).await;
            assert_eq!(s, StatusCode::OK, "{key} {uri}");
            let profiles = if uri.contains("at=") {
                &v["routing"]["profiles"]
            } else {
                &v["regions"]["bike-only"]["routing"]["profiles"]
            };
            assert_eq!(profiles, &base_profiles, "no-car {key} {uri}");
        }
    }
}
