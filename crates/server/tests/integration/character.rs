//! Integration tests for Phase 2 Street-Character Routing over HTTP:
//! - custom `.char` `character` weights & validation across all 5 endpoints
//! - generalized `budget` + `preferences` / `character` (`budget.optimize == "custom"`)
//! - 8 new `/v1/tradeoffs` objectives + custom `character` frontier sweeps
//! - `passPlaces.openAt` & `openFilter` validation & forwarding
//! - `characterPlaces: true` highlight place enrichment, `parkNames: true` index
//!   shifting, chain exclusion, and graceful absent/busy `PlaceSource` fallback
//! - `summary.character`, `comparison.delta.character`, and `explanation.factors.character`

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{self, RoadClass};
use sidewinder_core::parks::{Park, Parks};
use sidewinder_core::test_support::{Network, attach_character, attach_character_with_tod};
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::place_source::{Along, AlongAsk, OpenFilter, PlaceSource};
use sidewinder_server::{App, Map, router};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

fn attach_strings(g: &mut Graph, strings: &[&str]) {
    let mut offsets = Vec::with_capacity(strings.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in strings {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    g.str_offsets = Box::leak(offsets.into_boxed_slice());
    g.str_bytes = Box::leak(bytes.into_boxed_slice());
}

/// Synthetic diamond graph near (0.0, 0.0) with:
/// - Direct southern arm (`0 -> 1 -> 2 -> 3`, ~1.2 km, plain primary busy street `"Plain Blvd"`)
/// - Northern scenic/character arm (`0 -> 1 -> 4 -> 5 -> 2 -> 3`, ~1.8 km, `"Arts Row"` with
///   strong `vibrant`, `indie`, `nightlife`, `food`, `culture`, `waterfront`, and custom `street_art`,
///   plus a named park spanning the midpoint of edge `4 -> 5` so `parkNames: true` inserts vertices!).
/// - Extra loop edges so `/v1/loop` also routes cleanly.
fn char_graph(with_char: bool) -> &'static Graph {
    // 10_000 units = 0.001 deg (~111 m at equator).
    let nodes = [
        [0, 0],            // 0: origin
        [20_000, 0],       // 1: split
        [80_000, 0],       // 2: rejoin (~667 m direct)
        [100_000, 0],      // 3: dest
        [20_000, 30_000],  // 4: north west (~333 m north)
        [80_000, 30_000],  // 5: north east (~667 m east, "Arts Row")
        [50_000, -30_000], // 6: south loop anchor
    ];
    let mut net = Network::new(&nodes);
    {
        let e = net.edge(0, 1);
        e.way.name = 1;
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
    }
    {
        // Edge 1: direct busy arm
        let e = net.edge(1, 2);
        e.way.name = 2;
        e.way.road_class = RoadClass::Primary as u8;
        e.way.level = kinds::BUSY;
        e.way.maxspeed_fwd = 60.0;
        e.way.maxspeed_bwd = 60.0;
    }
    {
        let e = net.edge(2, 3);
        e.way.name = 1;
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
    }
    {
        // Edge 3: north approach
        let e = net.edge(1, 4);
        e.way.name = 3;
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
    }
    {
        // Edge 4: "Arts Row" (~667 m), park + sight + full character channels
        let e = net.edge(4, 5);
        e.way.name = 4;
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
        e.area = graph::AREA_PARK | (graph::SIGHT_GRADES << graph::AREA_SIGHT_SHIFT);
    }
    {
        // Edge 5: north return
        let e = net.edge(5, 2);
        e.way.name = 3;
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
    }
    {
        // Edges 6, 7: south quiet loop return
        net.edge(1, 6).way.name = 5;
        net.edge(6, 2).way.name = 5;
    }
    // Attach a 200-edge western tail so Snapper's MIN_NETWORK_EDGES filter keeps the component.
    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([-((k as i32) + 1) * 100, -50_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let mut g = net.build();
    attach_strings(&mut g, &["", "Entry St", "Plain Blvd", "North Connector", "Arts Row", "South Loop"]);
    g.parks = Some(Arc::new(Parks::new(vec![Park {
        name: "Arts Plaza Park".into(),
        outer: vec![[0.004, 0.002], [0.006, 0.002], [0.006, 0.004], [0.004, 0.004], [0.004, 0.002]],
        holes: vec![],
    }])));
    if with_char {
        attach_character(
            &mut g,
            &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art"],
            &[
                (3, &[10, 10, 12, 10, 8, 6, 12]),
                (4, &[14, 15, 15, 14, 13, 12, 15]),
                (5, &[10, 10, 12, 10, 8, 6, 12]),
            ],
        );
    }
    Box::leak(Box::new(g))
}

async fn post_json(app: &Arc<App>, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[derive(Clone, Debug)]
struct RecordedAsk {
    open_at: Option<String>,
    open_filter: Option<OpenFilter>,
    corridor: f64,
    limit: usize,
    exclude_chain: bool,
}

struct SpyPlaceSource {
    inner: PlaceList,
    recorded: Arc<Mutex<Vec<RecordedAsk>>>,
    busy: bool,
}

impl PlaceSource for SpyPlaceSource {
    fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
        self.recorded.lock().unwrap().push(RecordedAsk {
            open_at: ask.open_at.map(str::to_string),
            open_filter: ask.open_filter,
            corridor: ask.corridor,
            limit: ask.limit,
            exclude_chain: ask.filter.exclude_tags.iter().any(|t| t == "chain"),
        });
        if self.busy {
            return Err("busy");
        }
        self.inner.along(line, ask)
    }

    fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
        self.inner.outline(near, id)
    }
}

fn arts_row_place_list() -> PlaceList {
    let geojson = json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": {
                    "id": "indie-bar",
                    "name": "Velvet Lounge",
                    "category": "bar",
                    "tags": ["nightlife", "food_and_drink"],
                    "quality": 9.0,
                    "sightseeing": 7.0
                },
                "geometry": { "type": "Point", "coordinates": [0.0035, 0.0030] }
            },
            {
                "type": "Feature",
                "properties": {
                    "id": "chain-cafe",
                    "name": "MegaCoffee",
                    "category": "cafe",
                    "tags": ["food_and_drink", "chain"],
                    "quality": 8.0
                },
                "geometry": { "type": "Point", "coordinates": [0.0050, 0.0030] }
            },
            {
                "type": "Feature",
                "properties": {
                    "id": "mural-gallery",
                    "name": "East Mural Gallery",
                    "category": "gallery",
                    "tags": ["arts_and_culture", "sight"],
                    "quality": 8.5,
                    "sightseeing": 9.0
                },
                "geometry": { "type": "Point", "coordinates": [0.0065, 0.0030] }
            }
        ]
    });
    PlaceList::parse(&geojson.to_string(), "test-places").unwrap()
}

#[tokio::test]
async fn custom_character_validation_across_all_five_endpoints() {
    let g_with = char_graph(true);
    let g_without = char_graph(false);
    let app_with = Arc::new(App::of(Map::new(g_with)));
    let app_without = Arc::new(App::of(Map::new(g_without)));

    let a = [0.0, 0.0];
    let b = [0.010, 0.0];

    // 1. Valid custom channel `street_art` succeeds on all 5 endpoints when `.char` is loaded!
    let (st, r) = post_json(
        &app_with,
        "/v1/route",
        json!({"waypoints": [a, b], "mode": "bike", "profile": "direct", "preferences": {"detour": 4.0}, "character": {"street_art": 4.0}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert!(r["profile"]["character"]["street_art"].as_f64().unwrap() > 3.5, "{r}");
    assert!(
        r["summary"]["character"]["custom"]["street_art"]["meters"].as_f64().unwrap() > 500.0,
        "custom street_art channel should steer onto Arts Row: {r}"
    );

    let (st, lp) = post_json(
        &app_with,
        "/v1/loop",
        json!({"from": [0.002, 0.0], "mode": "bike", "distance": 2200, "character": {"street_art": 2.0}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{lp}");
    assert!(lp["profile"]["character"]["street_art"].as_f64().unwrap() > 1.8);

    let (st, cmp) = post_json(
        &app_with,
        "/v1/compare",
        json!({
            "waypoints": [a, b],
            "baseline": {"mode": "bike", "profile": "direct"},
            "candidate": {"mode": "bike", "profile": "direct", "preferences": {"detour": 4.0}, "character": {"street_art": 4.0}}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cmp}");
    assert!(cmp["comparison"]["delta"]["character"]["nightlifeMeters"].as_f64().unwrap() > 500.0);
    assert!(cmp["comparison"]["divergences"][0]["character"]["indieMeters"].as_f64().unwrap() > 500.0);

    let (st, tf) = post_json(
        &app_with,
        "/v1/tradeoffs",
        json!({"waypoints": [a, b], "mode": "bike", "character": {"street_art": 4.0}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tf}");
    assert_eq!(tf["optimize"], "custom");
    assert!(!tf["options"].as_array().unwrap().is_empty());

    let (st, prep) = post_json(
        &app_with,
        "/v1/profiles/prepare",
        json!({"mode": "bike", "profile": "direct", "character": {"street_art": 3.0}}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{prep}");
    assert!(prep["id"].as_str().unwrap().starts_with("p2-"));

    // 2. Built-in channel names in `character` -> 400 telling caller to use `preferences`.
    for builtin_key in ["vibrant", "lively", "indie", "nightlife", "food", "culture", "waterfront"] {
        let (st, err) = post_json(&app_with, "/v1/route", json!({"waypoints": [a, b], "character": {builtin_key: 2.0}})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{builtin_key}: {err}");
        assert!(
            err["message"].as_str().unwrap().contains("preferences"),
            "expected preferences hint for {builtin_key}: {err}"
        );
    }

    // 3. Out-of-range, invalid channel name, car/scofflaw, and unknown channel -> 400.
    for (path, body) in [
        ("/v1/route", json!({"waypoints": [a, b], "character": {"street_art": 0.1}})),
        ("/v1/route", json!({"waypoints": [a, b], "character": {"street_art": 6.0}})),
        ("/v1/route", json!({"waypoints": [a, b], "character": {"Bad Name": 2.0}})),
        ("/v1/route", json!({"waypoints": [a, b], "mode": "car", "character": {"street_art": 2.0}})),
        (
            "/v1/route",
            json!({"waypoints": [a, b], "profile": "scofflaw", "character": {"street_art": 2.0}}),
        ),
        ("/v1/route", json!({"waypoints": [a, b], "character": {"unknown_chan": 2.0}})),
        ("/v1/loop", json!({"from": a, "distance": 1500, "character": {"unknown_chan": 2.0}})),
        (
            "/v1/tradeoffs",
            json!({"waypoints": [a, b], "optimize": "nightlife", "character": {"street_art": 2.0}}),
        ),
        ("/v1/tradeoffs", json!({"waypoints": [a, b], "mode": "car", "character": {"street_art": 2.0}})),
        ("/v1/tradeoffs", json!({"waypoints": [a, b], "character": null})),
        ("/v1/tradeoffs", json!({"waypoints": [a, b], "character": {"unknown_chan": 2.0}})),
        ("/v1/profiles/prepare", json!({"mode": "bike", "character": {"unknown_chan": 2.0}})),
    ] {
        let (st, err) = post_json(&app_with, path, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{path} {body} -> {st}: {err}");
    }

    // 4. Graph without `.char` sidecar rejects custom `character` on all 5 endpoints with 400.
    for (path, body) in [
        ("/v1/route", json!({"waypoints": [a, b], "character": {"street_art": 2.0}})),
        ("/v1/loop", json!({"from": a, "distance": 1500, "character": {"street_art": 2.0}})),
        ("/v1/tradeoffs", json!({"waypoints": [a, b], "character": {"street_art": 2.0}})),
        (
            "/v1/compare",
            json!({
                "waypoints": [a, b],
                "baseline": {"mode": "bike"},
                "candidate": {"mode": "bike", "character": {"street_art": 2.0}}
            }),
        ),
        ("/v1/profiles/prepare", json!({"mode": "bike", "character": {"street_art": 2.0}})),
    ] {
        let (st, err) = post_json(&app_without, path, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "no-.char {path} {body} -> {st}: {err}");
    }
}

#[tokio::test]
async fn route_budget_with_preferences_and_character_and_all_new_tradeoff_objectives() {
    let g = char_graph(true);
    let app = Arc::new(App::of(Map::new(g)));
    let a = [0.0, 0.0];
    let b = [0.010, 0.0];

    // 1. Generalized `budget` + `preferences` returns `budget.optimize == "custom"`.
    let (st, r) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "preferences": {"nightlife": 4.0, "indie": 2.0},
            "budget": {"extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r["budget"]["optimize"], "custom");
    assert!(r["budget"]["metrics"]["preferenceScore"].as_f64().is_some());
    assert!(
        r["budget"]["objectiveScore"].as_f64().unwrap() > r["budget"]["baselineObjectiveScore"].as_f64().unwrap(),
        "budget custom preference route should improve score over direct baseline: {}",
        r["budget"]
    );
    assert!(r["summary"]["character"]["nightlife"]["meters"].as_f64().unwrap() > 500.0);

    // 2. Generalized `budget` + `character` returns `budget.optimize == "custom"`.
    let (st, rc) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "character": {"street_art": 4.0},
            "budget": {"extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rc}");
    assert_eq!(rc["budget"]["optimize"], "custom");
    assert!(rc["profile"]["character"]["street_art"].as_f64().unwrap() > 3.5);

    // 3. All 8 new `/v1/tradeoffs` objectives succeed on both bike and walk!
    for mode in ["bike", "walk"] {
        for obj in ["vibrant", "indie", "nightlife", "food", "culture", "green", "waterfront", "quiet"] {
            let (st, tf) = post_json(&app, "/v1/tradeoffs", json!({"waypoints": [a, b], "mode": mode, "optimize": obj})).await;
            assert_eq!(st, StatusCode::OK, "{mode}/{obj}: {tf}");
            assert_eq!(tf["optimize"], obj);
            assert!(!tf["options"].as_array().unwrap().is_empty());
        }
    }

    // 4. `explain: true` reconciles 7-factor LMDI including `factors.character`.
    let (st, exp_r) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "profile": "explore",
            "preferences": {"nightlife": 3.0},
            "explain": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{exp_r}");
    let exp = &exp_r["explanation"];
    let factors = exp["factors"].as_object().unwrap();
    assert!(factors.contains_key("character"), "{exp}");
    let sum: f64 = factors.values().map(|v| v.as_f64().unwrap()).sum();
    let phys = exp["physicalDuration"].as_f64().unwrap();
    let gen_cost = exp["generalizedCost"].as_f64().unwrap();
    assert!((phys + sum - gen_cost).abs() <= 0.2, "LMDI mismatch: {phys} + {sum} != {gen_cost} ({exp})");
}

#[tokio::test]
async fn pass_places_open_at_validation_and_character_places_with_park_names_and_fallback() {
    let g = char_graph(true);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let spy = Arc::new(SpyPlaceSource {
        inner: arts_row_place_list(),
        recorded: recorded.clone(),
        busy: false,
    });
    let app = Arc::new(App::of(Map::new(g)).with_place_source(spy));
    let a = [0.0, 0.0];
    let b = [0.010, 0.0];

    // 1. Invalid `openAt` / `openFilter` without `openAt` -> 400.
    for pp in [
        json!({"openAt": "2026-06-15T19:30Z"}),
        json!({"openAt": "2026-06-15T19:30:00+00:00"}),
        json!({"openAt": "2026-06-15T19:30:00-05:00"}),
        json!({"openAt": "2026-02-30T12:00"}),
        json!({"openFilter": "open"}),
    ] {
        let (st, err) = post_json(&app, "/v1/route", json!({"waypoints": [a, b], "passPlaces": pp})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{pp}: {err}");
    }

    // 2. Refusals for `characterPlaces`: car mode or `summary: false`.
    let (st, _) = post_json(&app, "/v1/route", json!({"waypoints": [a, b], "mode": "car", "characterPlaces": true})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = post_json(&app, "/v1/route", json!({"waypoints": [a, b], "summary": false, "characterPlaces": true})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 3. Strict hours also apply to character highlights. Local GeoJSON
    // places have unknown hours, so the strict request omits them.
    let mut request = json!({
        "waypoints": [a, b],
        "mode": "bike",
        "profile": "explore",
        "preferences": {"nightlife": 4.0},
        "parkNames": true,
        "characterPlaces": true,
        "passPlaces": {
            "openAt": "2026-06-15T20:00",
            "openFilter": "open",
            "corridor": 500
        }
    });
    let (st, strict) = post_json(&app, "/v1/route", request.clone()).await;
    assert_eq!(st, StatusCode::OK, "{strict}");
    let highlights = strict["summary"]["character"]["highlights"].as_array().unwrap();
    assert!(highlights.iter().any(|h| h["street"] == "Arts Row"));
    assert!(highlights.iter().all(|h| h.get("places").is_none()), "{highlights:?}");

    // Allow unknown hours to check park boundary shifts and chain exclusions.
    request["passPlaces"]["openFilter"] = json!("openOrUnknown");
    let (st, r) = post_json(&app, "/v1/route", request).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let coords_len = r["geometry"]["coordinates"].as_array().unwrap().len();
    assert!(!r["parks"].as_array().unwrap().is_empty(), "Arts Plaza Park should insert park span: {r}");
    let highlights = r["summary"]["character"]["highlights"].as_array().unwrap();
    let arts = highlights.iter().find(|h| h["street"] == "Arts Row").expect("Arts Row highlight");
    let from = arts["from"].as_u64().unwrap() as usize;
    let to = arts["to"].as_u64().unwrap() as usize;
    assert!(
        from < to && to < coords_len,
        "highlight indices ({from}..={to}) must stay valid after parkNames ({coords_len})"
    );
    let places = arts["places"].as_array().expect("characterPlaces should populate highlights[].places");
    assert!(!places.is_empty(), "expected places along Arts Row");
    assert!(
        places.iter().all(|p| p["id"] != "chain-cafe"),
        "chain places must be excluded for themed highlights: {places:?}"
    );
    let asks = recorded.lock().unwrap().clone();
    assert!(
        asks.iter().any(|a| a.open_at.as_deref() == Some("2026-06-15T20:00")
            && a.open_filter == Some(OpenFilter::Open)
            && (a.corridor - 35.0).abs() < 1e-6
            && a.limit == 3
            && a.exclude_chain),
        "expected characterPlaces query to forward openAt/openFilter and corridor=35/limit=3/exclude chain: {asks:?}"
    );

    // 4. Graceful degradation when PlaceSource is absent or returns `Err("busy")`.
    let app_bare = Arc::new(App::of(Map::new(g)));
    let (st, rb) = post_json(
        &app_bare,
        "/v1/route",
        json!({"waypoints": [a, b], "mode": "bike", "profile": "explore", "preferences": {"nightlife": 4.0}, "characterPlaces": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rb}");
    for h in rb["summary"]["character"]["highlights"].as_array().unwrap() {
        assert!(h.get("places").is_none(), "absent PlaceSource must leave places omitted: {h}");
    }

    let busy_spy = Arc::new(SpyPlaceSource {
        inner: arts_row_place_list(),
        recorded: Arc::new(Mutex::new(Vec::new())),
        busy: true,
    });
    let app_busy = Arc::new(App::of(Map::new(g)).with_place_source(busy_spy));
    let (st, rbusy) = post_json(
        &app_busy,
        "/v1/route",
        json!({"waypoints": [a, b], "mode": "bike", "profile": "explore", "preferences": {"nightlife": 4.0}, "characterPlaces": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rbusy}");
    for h in rbusy["summary"]["character"]["highlights"].as_array().unwrap() {
        assert!(h.get("places").is_none(), "busy PlaceSource must leave places omitted gracefully: {h}");
    }
}

#[tokio::test]
async fn review_regressions_rdp_invariance_dedup_cancellation_budget_defaults_and_neutral_character() {
    use sidewinder_core::search::SearchControl;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // 1. Plain route RDP geometry is 100% identical with `summary: true` vs `summary: false`
    //    (highlights do NOT pin extra vertices into plain geometry), and `characterPlaces: true`
    //    still queries raw unsimplified highlight polylines!
    let g = char_graph(true);
    let app = Arc::new(App::of(Map::new(g)).with_place_source(Arc::new(arts_row_place_list())));
    let a = [0.0, 0.0];
    let b = [0.010, 0.0];
    let (st1, r_sum) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "profile": "explore",
            "preferences": {"nightlife": 4.0},
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false,
            "summary": true,
            "characterPlaces": true
        }),
    )
    .await;
    let (st2, r_nosum) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "profile": "explore",
            "preferences": {"nightlife": 4.0},
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false,
            "summary": false
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{r_sum}");
    assert_eq!(st2, StatusCode::OK, "{r_nosum}");
    assert_eq!(r_sum["geometry"], r_nosum["geometry"], "summary: true must not perturb RDP geometry");
    let arts = r_sum["summary"]["character"]["highlights"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["street"] == "Arts Row")
        .expect("Arts Row highlight");
    assert!(
        !arts["places"].as_array().unwrap().is_empty(),
        "characterPlaces must still populate from raw highlight polyline: {arts}"
    );

    // 2. Neutral-only `character` rejected on `/v1/tradeoffs` (400), while `/v1/route`
    //    unifies `validate_route_budget` predicate symmetrically with neutral `preferences`.
    for bad_tf in [
        json!({"waypoints": [a, b], "character": {}}),
        json!({"waypoints": [a, b], "character": {"street_art": 1.0}}),
    ] {
        let (st, err) = post_json(&app, "/v1/tradeoffs", bad_tf.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_tf}: {err}");
    }
    let (st, ok_neutral) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "character": {"street_art": 1.0},
            "optimize": "comfort",
            "budget": {"extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_neutral}");
    assert_eq!(ok_neutral["budget"]["optimize"], "comfort");
    let (st, bad_unknown_neutral) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "character": {"nonexistent": 1.0},
            "optimize": "comfort",
            "budget": {"extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_unknown_neutral}");

    // 3. `POST /v1/route` `budget` default profile consistency:
    //    `crossings` is unpriced on default baseline `direct` -> 400; with `relativeTo: "safer"` -> 200!
    let (st, err_direct) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "preferences": {"crossings": 0.5},
            "budget": {"extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err_direct}");
    let (st, ok_safer) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "preferences": {"crossings": 0.5},
            "budget": {"relativeTo": "safer", "extraDuration": 300}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ok_safer}");
    assert_eq!(ok_safer["budget"]["optimize"], "custom");
    assert_eq!(ok_safer["budget"]["relativeTo"], "safer");

    // 3b. `!baseline_fits` fallback under `SweepGoal::Custom`: `safer` takes ~356 s (> 260 s)
    //     while `direct` takes ~222 s (<= 260 s); must fall back cleanly without Frankenstein flags.
    for prefs in [json!({"parks": 3.0}), json!({"crossings": 0.5})] {
        let (st, fb) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [a, b],
                "mode": "bike",
                "preferences": prefs,
                "budget": {"relativeTo": "safer", "maxDuration": 260}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "fallback {prefs}: {fb}");
        assert_eq!(fb["budget"]["optimize"], "custom");
        assert!(fb["summary"]["duration"].as_f64().unwrap() <= 260.0);
    }

    // 4. Cross-highlight place deduplication AND SearchControl cancellation in `attach_character_places`:
    //    Two adjacent highlights ("First Ave" then "Second Ave") share a corner venue at [0.005, 0.0].
    let nodes = [[0, 0], [50_000, 0], [100_000, 0]];
    let mut net = Network::new(&nodes);
    net.edge(0, 1).way.name = 1;
    net.edge(1, 2).way.name = 2;
    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([-((k as i32) + 1) * 100, -50_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let mut g2 = net.build();
    attach_strings(&mut g2, &["", "First Ave", "Second Ave"]);
    attach_character(&mut g2, &["vibrant", "nightlife"], &[(0, &[15, 15]), (1, &[14, 14])]);
    let g2: &'static Graph = Box::leak(Box::new(g2));

    let make_corner_places = || {
        PlaceList::parse(
            &json!({
                "type": "FeatureCollection",
                "features": [
                    {
                        "type": "Feature",
                        "properties": {"id": "corner-bar", "name": "Corner Bar", "category": "bar", "tags": ["nightlife"], "quality": 9.5},
                        "geometry": {"type": "Point", "coordinates": [0.0050, 0.0]}
                    },
                    {
                        "type": "Feature",
                        "properties": {"id": "second-bar", "name": "Second Bar", "category": "bar", "tags": ["nightlife"], "quality": 8.0},
                        "geometry": {"type": "Point", "coordinates": [0.0075, 0.0]}
                    }
                ]
            })
            .to_string(),
            "corner-test",
        )
        .unwrap()
    };

    // Dedup check: `corner-bar` appears in First Ave's places and is excluded from Second Ave's places!
    let app_dedup = Arc::new(App::of(Map::new(g2)).with_place_source(Arc::new(make_corner_places())));
    let (st, r_dedup) = post_json(
        &app_dedup,
        "/v1/route",
        json!({"waypoints": [[0.0, 0.0], [0.010, 0.0]], "mode": "bike", "characterPlaces": true}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r_dedup}");
    let hl = r_dedup["summary"]["character"]["highlights"].as_array().unwrap();
    assert_eq!(hl.len(), 2, "expected 2 adjacent highlights: {hl:?}");
    let ids0: Vec<&str> = hl[0]["places"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    let ids1: Vec<&str> = hl[1]["places"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert!(ids0.contains(&"corner-bar"), "first highlight should pick corner-bar: {ids0:?}");
    assert!(!ids1.contains(&"corner-bar"), "second highlight must deduplicate corner-bar: {ids1:?}");
    assert!(ids1.contains(&"second-bar"), "second highlight should pick second-bar: {ids1:?}");

    // Cancellation check: flipping `control.cancelled` during the first highlight stops querying the second!
    struct CancellingSource {
        inner: PlaceList,
        cancelled: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }
    impl PlaceSource for CancellingSource {
        fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.cancelled.store(true, Ordering::SeqCst);
            self.inner.along(line, ask)
        }
        fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
            self.inner.outline(near, id)
        }
    }
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let app_cancel = App::of(Map::new(g2)).with_place_source(Arc::new(CancellingSource {
        inner: make_corner_places(),
        cancelled: cancel_flag.clone(),
        calls: calls.clone(),
    }));
    let body: sidewinder_server::RouteBody = sidewinder_server::street::read(json!({
        "waypoints": [[0.0, 0.0], [0.010, 0.0]],
        "mode": "bike",
        "characterPlaces": true
    }))
    .unwrap();
    let control = SearchControl {
        cancelled: cancel_flag,
        ..SearchControl::default()
    };
    let out = sidewinder_server::family::route(&app_cancel, &body, &control).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "cancelled control must stop querying subsequent highlights");
    let hl_c = out["summary"]["character"]["highlights"].as_array().unwrap();
    assert!(hl_c[0].get("places").is_some());
    assert!(hl_c[1].get("places").is_none());
}

/// Symmetric three-arm graph with `tod_periods` for testing `at` across
/// `/v1/route` and `/v1/tradeoffs`:
/// - Shared stem `0 -> 1` (entry) and `4 -> 5` (exit)
/// - North arm `1 -> 2 -> 4`: `"Cafe Row"` (`vibrant=14, food=14`, morning active `[15, 12, 2, 0]`)
/// - South arm `1 -> 3 -> 4`: `"Nightlife Blvd"` (`vibrant=14, nightlife=14`, late active `[0, 2, 14, 15]`)
/// - Far-north arm `1 -> 6 -> 4`: `"River Trail"` (`waterfront=15`, zero urban TOD `[0, 0, 0, 0]`)
fn tod_switch_graph() -> &'static Graph {
    let nodes = [
        [0, 0],            // 0: origin
        [10_000, 0],       // 1: split
        [50_000, 25_000],  // 2: Cafe Row mid
        [50_000, -25_000], // 3: Nightlife Blvd mid
        [90_000, 0],       // 4: rejoin
        [100_000, 0],      // 5: dest
        [50_000, 32_000],  // 6: River Trail mid (slightly longer)
    ];
    let mut net = Network::new(&nodes);
    net.edge(0, 1).way.name = 1; // 0: stem
    net.edge(1, 2).way.name = 2; // 1: Cafe Row a
    net.edge(2, 4).way.name = 2; // 2: Cafe Row b
    net.edge(1, 3).way.name = 3; // 3: Nightlife Blvd a
    net.edge(3, 4).way.name = 3; // 4: Nightlife Blvd b
    net.edge(4, 5).way.name = 1; // 5: exit
    net.edge(1, 6).way.name = 4; // 6: River Trail a
    net.edge(6, 4).way.name = 4; // 7: River Trail b
    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([-((k as i32) + 1) * 100, -60_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let mut g = net.build();
    attach_strings(&mut g, &["", "Entry St", "Cafe Row", "Nightlife Blvd", "River Trail"]);
    attach_character_with_tod(
        &mut g,
        &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"],
        &[
            (1, &[14, 10, 2, 14, 6, 0]),
            (2, &[14, 10, 2, 14, 6, 0]),
            (3, &[14, 10, 14, 6, 6, 0]),
            (4, &[14, 10, 14, 6, 6, 0]),
            (6, &[0, 0, 0, 0, 0, 15]),
            (7, &[0, 0, 0, 0, 0, 15]),
        ],
        &[
            (1, [15, 12, 2, 0]),
            (2, [15, 12, 2, 0]),
            (3, [0, 2, 14, 15]),
            (4, [0, 2, 14, 15]),
            (6, [0, 0, 0, 0]),
            (7, [0, 0, 0, 0]),
        ],
    );
    Box::leak(Box::new(g))
}

#[tokio::test]
async fn at_parameter_switches_morning_cafe_vs_late_nightlife_leaves_waterfront_unattenuated_and_validates() {
    let g = tod_switch_graph();
    let app = Arc::new(App::of(Map::new(g)));
    let a = [0.0, 0.0];
    let b = [0.010, 0.0];

    // 1. `/v1/route` with `vibrant: 3.0` switches between Cafe Row (09:00) and Nightlife Blvd (23:00)!
    let (st_m, r_m) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "profile": "direct",
            "preferences": {"vibrant": 3.0, "detour": 3.0},
            "at": "2026-06-15T09:00",
            "explain": true
        }),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK, "{r_m}");
    let hl_m = r_m["summary"]["character"]["highlights"].as_array().unwrap();
    assert!(
        hl_m.iter().any(|h| h["street"] == "Cafe Row"),
        "09:00 vibrant route should pick Cafe Row: {hl_m:?}"
    );
    // LMDI explanation with `at` reconciles within 0.2 s!
    let exp = &r_m["explanation"];
    let sum: f64 = exp["factors"].as_object().unwrap().values().map(|v| v.as_f64().unwrap()).sum();
    let phys = exp["physicalDuration"].as_f64().unwrap();
    let gen_cost = exp["generalizedCost"].as_f64().unwrap();
    assert!((phys + sum - gen_cost).abs() <= 0.2, "LMDI with at mismatch: {exp}");

    let (st_l, r_l) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [a, b],
            "mode": "bike",
            "profile": "direct",
            "preferences": {"vibrant": 3.0, "detour": 3.0},
            "at": "2026-06-15T23:00"
        }),
    )
    .await;
    assert_eq!(st_l, StatusCode::OK, "{r_l}");
    let hl_l = r_l["summary"]["character"]["highlights"].as_array().unwrap();
    assert!(
        hl_l.iter().any(|h| h["street"] == "Nightlife Blvd"),
        "23:00 vibrant route should switch to Nightlife Blvd: {hl_l:?}"
    );

    // 2. Waterfront is NEVER attenuated by `at` (even with zero urban TOD nibbles at 23:00!).
    for at in ["2026-06-15T09:00", "2026-06-15T23:00"] {
        let (st_w, r_w) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [a, b],
                "mode": "bike",
                "profile": "direct",
                "preferences": {"waterfront": 4.0, "detour": 3.0},
                "at": at
            }),
        )
        .await;
        assert_eq!(st_w, StatusCode::OK, "{at}: {r_w}");
        let hl_w = r_w["summary"]["character"]["highlights"].as_array().unwrap();
        assert!(
            hl_w.iter().any(|h| h["street"] == "River Trail"),
            "waterfront at {at} should stay unattenuated and pick River Trail: {hl_w:?}"
        );
    }

    // 3. `/v1/tradeoffs` honors `at` when sweeping `optimize: "vibrant"`.
    let (st_tm, tf_m) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({"waypoints": [a, b], "mode": "bike", "optimize": "vibrant", "at": "2026-06-15T09:00"}),
    )
    .await;
    assert_eq!(st_tm, StatusCode::OK, "{tf_m}");
    let best_m = tf_m["options"].as_array().unwrap().last().unwrap();
    assert!(
        best_m["summary"]["character"]["highlights"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["street"] == "Cafe Row"),
        "09:00 tradeoffs vibrant best option should pick Cafe Row: {best_m}"
    );

    let (st_tl, tf_l) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({"waypoints": [a, b], "mode": "bike", "optimize": "vibrant", "at": "2026-06-15T23:00"}),
    )
    .await;
    assert_eq!(st_tl, StatusCode::OK, "{tf_l}");
    let best_l = tf_l["options"].as_array().unwrap().last().unwrap();
    assert!(
        best_l["summary"]["character"]["highlights"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["street"] == "Nightlife Blvd"),
        "23:00 tradeoffs vibrant best option should pick Nightlife Blvd: {best_l}"
    );

    // 4. Reject UTC `Z`, offsets, invalid calendar dates, explicit `null`, and `car` + `at` with 400!
    for (path, body) in [
        ("/v1/route", json!({"waypoints": [a, b], "at": "2026-06-15T09:00Z"})),
        ("/v1/route", json!({"waypoints": [a, b], "at": "2026-06-15T09:00:00+02:00"})),
        ("/v1/route", json!({"waypoints": [a, b], "at": "2026-02-30T09:00"})),
        ("/v1/route", json!({"waypoints": [a, b], "at": null})),
        ("/v1/route", json!({"waypoints": [a, b], "mode": "car", "at": "2026-06-15T09:00"})),
        ("/v1/tradeoffs", json!({"waypoints": [a, b], "optimize": "vibrant", "at": "2026-06-15T09:00Z"})),
        (
            "/v1/tradeoffs",
            json!({"waypoints": [a, b], "mode": "car", "optimize": "flat", "at": "2026-06-15T09:00"}),
        ),
        ("/v1/loop", json!({"from": a, "distance": 2000, "at": "2026-06-15T09:00-05:00"})),
        ("/v1/corridors", json!({"from": a, "at": "2026-06-15T09:00Z"})),
        ("/v1/corridors", json!({"from": a, "at": null})),
    ] {
        let (st, err) = post_json(&app, path, body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{path} {body}: {err}");
    }
}

/// Builds a 7×7 200 m residential grid around `(0, 0)` with two distinct corridors
/// (`East Arts Ave` at x=+400 m, `West Market St` at x=-400 m) and one far northern
/// corridor (`Far Promenade` at y=+1400 m) for HTTP `/v1/loop` and `/v1/corridors` tests.
fn corridors_grid_graph(with_char: bool) -> &'static Graph {
    let pt = |ix: i32, iy: i32| -> [i32; 2] {
        let x_m = f64::from(ix - 3) * 200.0;
        let y_m = f64::from(iy - 3) * 200.0;
        [(x_m / 111_320.0 * 1e7).round() as i32, (y_m / 110_540.0 * 1e7).round() as i32]
    };
    let mut nodes = Vec::new();
    for iy in 0..7 {
        for ix in 0..7 {
            nodes.push(pt(ix, iy));
        }
    }
    // Far northern extension from (ix=3, iy=6) -> y=+1400 m -> Far Promenade east (+400 m)
    let far_approach = nodes.len() as u32;
    nodes.push([0, (1400.0_f64 / 110_540.0 * 1e7).round() as i32]);
    let far_mid = nodes.len() as u32;
    nodes.push([(200.0_f64 / 111_320.0 * 1e7).round() as i32, (1400.0_f64 / 110_540.0 * 1e7).round() as i32]);
    let far_end = nodes.len() as u32;
    nodes.push([(400.0_f64 / 111_320.0 * 1e7).round() as i32, (1400.0_f64 / 110_540.0 * 1e7).round() as i32]);

    let id = |ix: i32, iy: i32| (iy * 7 + ix) as u32;
    let mut net = Network::new(&nodes);
    let mut east_edges = Vec::new();
    let mut west_edges = Vec::new();
    for iy in 0..7 {
        for ix in 0..7 {
            if ix + 1 < 7 {
                net.edge(id(ix, iy), id(ix + 1, iy)).way.name = (iy + 1) as u32;
            }
            if iy + 1 < 7 {
                let idx = net.streets.len() as u32;
                net.edge(id(ix, iy), id(ix, iy + 1)).way.name = (10 + ix) as u32;
                if ix == 5 && (2..=3).contains(&iy) {
                    east_edges.push(idx);
                }
                if ix == 1 && (2..=3).contains(&iy) {
                    west_edges.push(idx);
                }
            }
        }
    }
    // Far corridor approach (800 m north from y=+600 to y=+1400) + Far Promenade (400 m)
    net.edge(id(3, 6), far_approach).way.name = 13;
    let far_e1 = net.streets.len() as u32;
    net.edge(far_approach, far_mid).way.name = 17;
    let far_e2 = net.streets.len() as u32;
    net.edge(far_mid, far_end).way.name = 17;

    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([(-700 - (k as i32) * 5) * 100, -700_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let mut g = net.build();
    attach_strings(
        &mut g,
        &[
            "",
            "Row 0",
            "Row 1",
            "Row 2",
            "Center Ave",
            "Row 4",
            "Row 5",
            "Row 6",
            "Unused8",
            "Unused9",
            "Col 0",
            "West Market St",
            "Col 2",
            "Col 3",
            "Col 4",
            "East Arts Ave",
            "Col 6",
            "Far Promenade",
        ],
    );
    if with_char {
        let mut scores: Vec<(u32, &[u8])> = Vec::new();
        let mut tods: Vec<(u32, [u8; 4])> = Vec::new();
        for &e in &east_edges {
            // Morning cafe/food corridor
            scores.push((e, &[14, 12, 2, 15, 10, 0, 0]));
            tods.push((e, [15, 13, 2, 0]));
        }
        for &e in &west_edges {
            // Late-night nightlife + custom street_art corridor
            scores.push((e, &[14, 12, 15, 6, 8, 0, 15]));
            tods.push((e, [0, 2, 14, 15]));
        }
        for e in [far_e1, far_e2] {
            scores.push((e, &[15, 15, 12, 15, 14, 14, 10]));
            tods.push((e, [12, 14, 12, 8]));
        }
        scores.sort_by_key(|&(e, _)| e);
        tods.sort_by_key(|&(e, _)| e);
        attach_character_with_tod(
            &mut g,
            &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art"],
            &scores,
            &tods,
        );
    }
    Box::leak(Box::new(g))
}

#[tokio::test]
async fn corridor_anchored_loop_and_character_places_over_http() {
    let g = corridors_grid_graph(true);
    let east_x = 400.0 / 111_320.0;
    let west_x = -400.0 / 111_320.0;
    let places = PlaceList::parse(
        &json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": "east-cafe", "name": "Sunrise Roasters", "category": "cafe", "tags": ["food_and_drink"], "quality": 9.0},
                    "geometry": {"type": "Point", "coordinates": [east_x, 0.0]}
                },
                {
                    "type": "Feature",
                    "properties": {"id": "west-bar", "name": "Moonlight Tap", "category": "bar", "tags": ["nightlife"], "quality": 9.2},
                    "geometry": {"type": "Point", "coordinates": [west_x, 0.0]}
                }
            ]
        })
        .to_string(),
        "loop-places",
    )
    .unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let spy = Arc::new(SpyPlaceSource {
        inner: places,
        recorded: recorded.clone(),
        busy: false,
    });
    let app = Arc::new(App::of(Map::new(g)).with_place_source(spy));

    // 1. Morning `seed=0` anchors onto East Arts Ave and attaches `characterPlaces` honoring `at`!
    let (st0, lp0) = post_json(
        &app,
        "/v1/loop",
        json!({
            "from": [0.0, 0.0],
            "mode": "bike",
            "profile": "explore",
            "distance": 2000,
            "seed": 0,
            "at": "2026-06-15T09:00",
            "characterPlaces": true
        }),
    )
    .await;
    assert_eq!(st0, StatusCode::OK, "{lp0}");
    let hl0 = lp0["summary"]["character"]["highlights"].as_array().unwrap();
    let east_h = hl0.iter().find(|h| h["street"] == "East Arts Ave").expect("seed 0 should visit East Arts Ave");
    let east_places = east_h["places"].as_array().expect("characterPlaces on /v1/loop");
    assert!(east_places.iter().any(|p| p["id"] == "east-cafe"), "{east_places:?}");
    assert!(
        recorded.lock().unwrap().iter().any(|a| a.open_at.as_deref() == Some("2026-06-15T09:00")),
        "loop characterPlaces should forward `at` as openAt"
    );

    // 2. `seed=1` at the same time switches to the second distinct corridor (West Market St)!
    let (st1, lp1) = post_json(
        &app,
        "/v1/loop",
        json!({
            "from": [0.0, 0.0],
            "mode": "bike",
            "profile": "explore",
            "distance": 2000,
            "seed": 1,
            "at": "2026-06-15T09:00"
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{lp1}");
    let hl1 = lp1["summary"]["character"]["highlights"].as_array().unwrap();
    assert!(
        hl1.iter().any(|h| h["street"] == "West Market St"),
        "seed 1 should switch to West Market St: {hl1:?}"
    );

    // 3. `characterPlaces: true` with `summary: false` -> 400 bad_request.
    let (st_bad, _) = post_json(
        &app,
        "/v1/loop",
        json!({"from": [0.0, 0.0], "distance": 2000, "summary": false, "characterPlaces": true}),
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    // 4. Without `.char`, `/v1/loop` falls back cleanly to plain geometric loop.
    let app_plain = Arc::new(App::of(Map::new(corridors_grid_graph(false))));
    let (st_plain, lp_plain) = post_json(
        &app_plain,
        "/v1/loop",
        json!({"from": [0.0, 0.0], "mode": "bike", "profile": "explore", "distance": 2000, "seed": 0}),
    )
    .await;
    assert_eq!(st_plain, StatusCode::OK, "{lp_plain}");
}

#[tokio::test]
async fn corridors_endpoint_discovers_ranks_filters_reflects_tod_enriches_places_and_validates() {
    use sidewinder_core::search::{SearchControl, WorkBudget};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let g = corridors_grid_graph(true);
    let east_x = 400.0 / 111_320.0;
    let west_x = -400.0 / 111_320.0;
    let place_list = PlaceList::parse(
        &json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": "east-1", "name": "Morning Bakery", "category": "cafe", "tags": ["food_and_drink"], "quality": 9.0},
                    "geometry": {"type": "Point", "coordinates": [east_x, 0.0]}
                },
                {
                    "type": "Feature",
                    "properties": {"id": "west-1", "name": "Velvet Bar", "category": "bar", "tags": ["nightlife"], "quality": 9.1},
                    "geometry": {"type": "Point", "coordinates": [west_x, 0.0]}
                }
            ]
        })
        .to_string(),
        "corridor-places",
    )
    .unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let spy = Arc::new(SpyPlaceSource {
        inner: place_list,
        recorded: recorded.clone(),
        busy: false,
    });
    let app = Arc::new(App::of(Map::new(g)).with_place_source(spy));

    // 1. Tight `maxDuration: 180` s (bike ~900 m): reaches East & West (~400 m), excludes Far Promenade (~1400 m)!
    let (st, resp) = post_json(
        &app,
        "/v1/corridors",
        json!({
            "from": [0.0, 0.0],
            "mode": "bike",
            "maxDuration": 180,
            "at": "2026-06-15T09:00",
            "includePlaces": true
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["mode"], "bike");
    assert_eq!(resp["profile"]["start"], "direct", "corridors default profile must be direct");
    assert_eq!(resp["maxDuration"], 180);
    assert_eq!(resp["at"], "2026-06-15T09:00");
    assert!(resp["activityNote"].as_str().unwrap().contains("time-of-day"));
    assert!(resp["meta"]["places"].is_array(), "includePlaces should record meta.places: {resp}");
    let corrs = resp["corridors"].as_array().unwrap();
    assert_eq!(corrs.len(), 2, "only near East & West should fit in 180 s: {corrs:?}");
    assert!(corrs.iter().all(|c| c["street"] != "Far Promenade"));
    // At 09:00, morning-active East Arts Ave ranks #1 ahead of late-active West Market St!
    assert_eq!(corrs[0]["street"], "East Arts Ave", "{corrs:?}");
    assert!(corrs[0]["activity"].as_f64().unwrap() > corrs[1]["activity"].as_f64().unwrap());
    assert!(corrs[0]["places"].as_array().unwrap().iter().any(|p| p["id"] == "east-1"));
    assert!(corrs[1]["places"].as_array().unwrap().iter().any(|p| p["id"] == "west-1"));
    assert!(
        recorded
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.open_at.as_deref() == Some("2026-06-15T09:00") && (a.corridor - 35.0).abs() < 1e-6),
        "includePlaces must forward `at` as openAt with corridor=35"
    );

    // 2. At 23:00, ranking flips so late-night West Market St beats morning East Arts Ave!
    let (st_late, resp_late) = post_json(
        &app,
        "/v1/corridors",
        json!({
            "from": [0.0, 0.0],
            "mode": "bike",
            "maxDuration": 180,
            "at": "2026-06-15T23:00"
        }),
    )
    .await;
    assert_eq!(st_late, StatusCode::OK, "{resp_late}");
    let corrs_late = resp_late["corridors"].as_array().unwrap();
    assert_eq!(corrs_late[0]["street"], "West Market St", "23:00 should rank West Market St #1: {corrs_late:?}");
    assert!(corrs_late[0]["activity"].as_f64().unwrap() > corrs_late[1]["activity"].as_f64().unwrap());

    // 3. Expanding `maxDuration: 900` reaches Far Promenade as well; `limit: 2` caps output cleanly.
    let (st_wide, resp_wide) = post_json(&app, "/v1/corridors", json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 900})).await;
    assert_eq!(st_wide, StatusCode::OK, "{resp_wide}");
    let wide_names: Vec<&str> = resp_wide["corridors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["street"].as_str().unwrap())
        .collect();
    assert!(wide_names.contains(&"Far Promenade"), "900 s should reach Far Promenade: {wide_names:?}");

    let (st_lim, resp_lim) = post_json(
        &app,
        "/v1/corridors",
        json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 900, "limit": 2}),
    )
    .await;
    assert_eq!(st_lim, StatusCode::OK, "{resp_lim}");
    assert_eq!(resp_lim["corridors"].as_array().unwrap().len(), 2);

    // 4. Theme filtering: built-in `"food"` returns East Arts Ave (not West), custom `"street_art"` returns West Market St!
    let (st_food, resp_food) = post_json(
        &app,
        "/v1/corridors",
        json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 180, "themes": ["food"]}),
    )
    .await;
    assert_eq!(st_food, StatusCode::OK, "{resp_food}");
    assert_eq!(resp_food["themes"], json!(["food"]));
    let food_names: Vec<&str> = resp_food["corridors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["street"].as_str().unwrap())
        .collect();
    assert!(food_names.contains(&"East Arts Ave"), "{food_names:?}");

    let (st_custom, resp_custom) = post_json(
        &app,
        "/v1/corridors",
        json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 180, "themes": ["street_art"]}),
    )
    .await;
    assert_eq!(st_custom, StatusCode::OK, "{resp_custom}");
    let custom_names: Vec<&str> = resp_custom["corridors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["street"].as_str().unwrap())
        .collect();
    assert_eq!(custom_names, vec!["West Market St"]);

    // 5. Validation errors -> 400 bad_request.
    for bad in [
        json!({"from": [0.0, 0.0], "mode": "car"}),
        json!({"from": [0.0, 0.0], "maxDuration": 59}),
        json!({"from": [0.0, 0.0], "maxDuration": 3601}),
        json!({"from": [0.0, 0.0], "limit": 0}),
        json!({"from": [0.0, 0.0], "limit": 21}),
        json!({"from": [0.0, 0.0], "themes": ["bogus_theme"]}),
        json!({"from": [0.0, 0.0], "themes": [""]}),
        json!({"from": [0.0, 0.0], "themes": vec!["food"; 33]}),
        json!({"from": [0.0, 0.0], "at": "2026-06-15T19:00Z"}),
        json!({"from": [0.0, 0.0], "unknownField": true}),
    ] {
        let (st_b, err) = post_json(&app, "/v1/corridors", bad.clone()).await;
        assert_eq!(st_b, StatusCode::BAD_REQUEST, "{bad}: {err}");
    }

    // 6. Without `.char`, returns `200 OK` with `corridors: []` cleanly (and rejects unknown custom theme).
    let app_no_char = Arc::new(App::of(Map::new(corridors_grid_graph(false))));
    let (st_nc, resp_nc) = post_json(
        &app_no_char,
        "/v1/corridors",
        json!({"from": [0.0, 0.0], "mode": "walk", "themes": ["food"], "at": "2026-06-15T12:00"}),
    )
    .await;
    assert_eq!(st_nc, StatusCode::OK, "{resp_nc}");
    assert_eq!(resp_nc["profile"]["start"], "direct", "walk corridors default profile must be direct");
    assert_eq!(resp_nc["corridors"], json!([]));
    assert!(resp_nc["activityNote"].as_str().unwrap().contains("unattenuated"));
    let (st_nc_bad, _) = post_json(&app_no_char, "/v1/corridors", json!({"from": [0.0, 0.0], "themes": ["street_art"]})).await;
    assert_eq!(st_nc_bad, StatusCode::BAD_REQUEST);

    // 7. Work-budget exhaustion and mid-`includePlaces` cancellation are honored strictly!
    let body: sidewinder_server::CorridorsBody =
        sidewinder_server::street::read(json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 180, "includePlaces": true})).unwrap();
    let tight = SearchControl {
        work: Arc::new(WorkBudget::new(1)),
        ..SearchControl::default()
    };
    assert_eq!(app.corridors_controlled(&body, &tight).unwrap_err().code, "search_exhausted");
    let zero_settled = SearchControl {
        max_settled: 0,
        ..SearchControl::default()
    };
    assert_eq!(app.corridors_controlled(&body, &zero_settled).unwrap_err().code, "search_exhausted");
    let tight_settled = SearchControl {
        max_settled: 5,
        ..SearchControl::default()
    };
    assert_eq!(app.corridors_controlled(&body, &tight_settled).unwrap_err().code, "search_exhausted");

    struct CancelOnFirstCorridor {
        inner: PlaceList,
        cancelled: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }
    impl PlaceSource for CancelOnFirstCorridor {
        fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.cancelled.store(true, Ordering::SeqCst);
            self.inner.along(line, ask)
        }
        fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
            self.inner.outline(near, id)
        }
    }
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let cancel_places = PlaceList::parse(
        &json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": "east-1", "name": "Morning Bakery", "category": "cafe", "tags": ["food_and_drink"], "quality": 9.0},
                    "geometry": {"type": "Point", "coordinates": [east_x, 0.0]}
                }
            ]
        })
        .to_string(),
        "cancel-test",
    )
    .unwrap();
    let app_cancel = App::of(Map::new(g)).with_place_source(Arc::new(CancelOnFirstCorridor {
        inner: cancel_places,
        cancelled: cancel_flag.clone(),
        calls: calls.clone(),
    }));
    let cancel_ctrl = SearchControl {
        cancelled: cancel_flag,
        ..SearchControl::default()
    };
    assert_eq!(app_cancel.corridors_controlled(&body, &cancel_ctrl).unwrap_err().code, "cancelled");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "cancelled control must stop querying subsequent corridors");

    // 8. Cross-corridor place deduplication & attribution credit merging on `/v1/corridors`.
    let adj_nodes = [[0, 0], [30_000, 0], [60_000, 0]];
    let mut adj_net = Network::new(&adj_nodes);
    adj_net.edge(0, 1).way.name = 1;
    adj_net.edge(1, 2).way.name = 2;
    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = adj_net.nodes.len() as u32;
        adj_net.nodes.push([-((k as i32) + 1) * 100, -50_000]);
        adj_net.flags.push(0);
        adj_net.edge(prev, next);
        prev = next;
    }
    let mut g_adj = adj_net.build();
    attach_strings(&mut g_adj, &["", "First Ave", "Second Ave"]);
    attach_character(&mut g_adj, &["vibrant", "nightlife"], &[(0, &[15, 15]), (1, &[14, 14])]);
    let g_adj: &'static Graph = Box::leak(Box::new(g_adj));

    let shared_places = PlaceList::parse(
        &json!({
            "type": "FeatureCollection",
            "attribution": [
                {"source": "custom-places", "credit": "Test Venues", "licence": "CC-BY-4.0"}
            ],
            "features": [
                {
                    "type": "Feature",
                    "properties": {"id": "shared-corner", "name": "Corner Club", "category": "bar", "tags": ["nightlife"], "quality": 9.5},
                    "geometry": {"type": "Point", "coordinates": [0.0030, 0.0]}
                },
                {
                    "type": "Feature",
                    "properties": {"id": "second-only", "name": "Second Lounge", "category": "bar", "tags": ["nightlife"], "quality": 8.0},
                    "geometry": {"type": "Point", "coordinates": [0.0045, 0.0]}
                }
            ]
        })
        .to_string(),
        "shared-corridor-places",
    )
    .unwrap();
    let app_adj = Arc::new(App::of(Map::new(g_adj)).with_place_source(Arc::new(shared_places)));
    let (st_adj, resp_adj) = post_json(
        &app_adj,
        "/v1/corridors",
        json!({"from": [0.0, 0.0], "mode": "bike", "maxDuration": 600, "includePlaces": true}),
    )
    .await;
    assert_eq!(st_adj, StatusCode::OK, "{resp_adj}");
    let adj_corrs = resp_adj["corridors"].as_array().unwrap();
    assert_eq!(adj_corrs.len(), 2, "expected 2 adjacent corridors: {adj_corrs:?}");
    let p0: Vec<&str> = adj_corrs[0]["places"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    let p1: Vec<&str> = adj_corrs[1]["places"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert!(p0.contains(&"shared-corner"), "first corridor should pick shared-corner: {p0:?}");
    assert!(!p1.contains(&"shared-corner"), "second corridor must deduplicate shared-corner: {p1:?}");
    assert!(p1.contains(&"second-only"), "second corridor should pick second-only: {p1:?}");
    assert!(
        resp_adj["attribution"].as_array().unwrap().iter().any(|c| c["source"] == "custom-places"),
        "includePlaces must merge venue credits into attribution: {}",
        resp_adj["attribution"]
    );

    // 9. HIGH-3 & MEDIUM-3: `uses_urban_character()` keeps non-character & pure-waterfront
    //    profiles off custom LRU even with `at`, while timed urban profiles report accurate
    //    `profile.estimate` (never falsely `"own"`).
    let direct_p = sidewinder_core::cost::Params::builtin("direct", None).unwrap();
    let safer_p = sidewinder_core::cost::Params::builtin("safer", None).unwrap();
    let explore_p = sidewinder_core::cost::Params::builtin("explore", None).unwrap();
    let mut wf_only = direct_p.clone();
    wf_only.char_factors[graph::CH_WATERFRONT] = 3.0;
    assert!(!direct_p.uses_urban_character());
    assert!(!safer_p.uses_urban_character());
    assert!(!wf_only.uses_urban_character());
    assert!(explore_p.uses_urban_character());

    // Build a tiny hierarchy pool for `direct` + `explore` on `tod_switch_graph()` to prove
    // `direct + at` retains `estimate == "own"` (100% `.tt`/`.w` hit!) while `explore + at`
    // switches to `estimate == "shared"` because `char_tod_weights` is active!
    let g_tod = tod_switch_graph();
    let dir_h = std::env::temp_dir().join(format!("sw-tod-est-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_h);
    let pool = crate::town::write_pool(g_tod, &dir_h, &["direct", "explore"]);
    let map_h = Map::new(g_tod).with_hierarchy(Some(pool));
    let app_h = Arc::new(App::of(map_h));

    let (st_da, r_da) = post_json(
        &app_h,
        "/v1/route",
        json!({"waypoints": [[0.0, 0.0], [0.010, 0.0]], "mode": "bike", "profile": "direct", "at": "2026-06-15T23:00"}),
    )
    .await;
    assert_eq!(st_da, StatusCode::OK, "{r_da}");
    assert_eq!(
        r_da["profile"]["estimate"], "own",
        "non-character `direct` with `at` must preserve its own hierarchy/TT hit: {r_da}"
    );

    let (st_ea, r_ea) = post_json(
        &app_h,
        "/v1/route",
        json!({"waypoints": [[0.0, 0.0], [0.010, 0.0]], "mode": "bike", "profile": "explore", "at": "2026-06-15T23:00"}),
    )
    .await;
    assert_eq!(st_ea, StatusCode::OK, "{r_ea}");
    assert_ne!(
        r_ea["profile"]["estimate"], "own",
        "timed urban `explore` with `at` must NOT falsely claim `estimate: own`: {r_ea}"
    );

    let _ = std::fs::remove_dir_all(&dir_h);
}

#[tokio::test]
async fn tradeoffs_profile_collinear_highlights_annotate_remap_and_places_gate() {
    use sidewinder_server::admission::{Keys, Presented, Refusal, Who};
    use sidewinder_server::clients::{Identity, Store, hash};
    use sidewinder_server::gates::Capability;

    // 1. `POST /v1/tradeoffs` with custom `character` preserves `character`
    //    and distinct `profile.id` on non-baseline `options[].profile`.
    let tf_nodes = [[0, 0], [20_000, 0], [80_000, 0], [100_000, 0], [20_000, 10_000], [80_000, 10_000]];
    let mut tf_net = Network::new(&tf_nodes);
    tf_net.edge(0, 1).way.name = 1;
    tf_net.edge(1, 2).way.name = 2; // direct arm (~667 m)
    tf_net.edge(2, 3).way.name = 1;
    tf_net.edge(1, 4).way.name = 3; // northern street_art arm (~889 m, +33%)
    tf_net.edge(4, 5).way.name = 3;
    tf_net.edge(5, 2).way.name = 3;
    let mut tf_prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = tf_net.nodes.len() as u32;
        tf_net.nodes.push([-((k as i32) + 1) * 100, -50_000]);
        tf_net.flags.push(0);
        tf_net.edge(tf_prev, next);
        tf_prev = next;
    }
    let mut g_char = tf_net.build();
    attach_strings(&mut g_char, &["", "Entry St", "Direct St", "Mural Row"]);
    attach_character(&mut g_char, &["street_art"], &[(3, &[15]), (4, &[15]), (5, &[15])]);
    let g_char: &'static Graph = Box::leak(Box::new(g_char));
    let app_char = Arc::new(App::of(Map::new(g_char)));
    let (st_tf, tf) = post_json(
        &app_char,
        "/v1/tradeoffs",
        json!({
            "waypoints": [[0.0, 0.0], [0.010, 0.0]],
            "mode": "bike",
            "character": {"street_art": 5.0},
            "maxExtraDuration": 600
        }),
    )
    .await;
    assert_eq!(st_tf, StatusCode::OK, "{tf}");
    let base_id = tf["baseline"]["profile"]["id"].as_str().unwrap();
    let opts = tf["options"].as_array().unwrap();
    let non_base: Vec<_> = opts.iter().filter(|opt| opt["extraDuration"].as_f64().unwrap_or(0.0) > 0.0).collect();
    assert!(!non_base.is_empty(), "expected non-baseline custom character tradeoff option: {tf}");
    for opt in non_base {
        assert_eq!(
            opt["profile"]["character"]["street_art"].as_f64().unwrap(),
            5.0,
            "options[].profile must preserve custom character: {opt}"
        );
        assert_ne!(
            opt["profile"]["id"].as_str().unwrap(),
            base_id,
            "options[].profile.id must not collide with baseline: {opt}"
        );
    }

    // 2. Straight collinear street with 10 equal 100 m edges
    //    where the middle 300 m (`edges 3..=5`) has vibrant=15 (`Main St`).
    //    - `/v1/route` with slim flags simplifies interior collinear vertices to `[0, 1]`:
    //      `summary.character.highlights[0]` must keep non-degenerate `from < to` (`[0, 1]`),
    //      while `geometry.coordinates` stays byte-identical to `summary: false`!
    //    - `/v1/annotate` with a sparse 3-point `line` along the street must remap
    //      `summary.character.highlights[0].from/to` into `0..line.len()` with `from < to`!
    let mut nodes = Vec::new();
    for k in 0..=10 {
        nodes.push([k * 9000, 0]);
    }
    let mut net = Network::new(&nodes);
    for k in 0..10u32 {
        let e = net.edge(k, k + 1);
        e.way.road_class = RoadClass::Residential as u8;
        e.way.level = kinds::QUIET;
        e.way.name = 1;
    }
    let mut prev = 0u32;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([-((k as i32) + 1) * 100, -50_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let mut g_line = net.build();
    attach_strings(&mut g_line, &["", "Main St"]);
    attach_character(&mut g_line, &["vibrant"], &[(3, &[15]), (4, &[15]), (5, &[15])]);
    let g_line: &'static Graph = Box::leak(Box::new(g_line));
    let app_line = Arc::new(App::of(Map::new(g_line)));

    let (st_sum, r_sum) = post_json(
        &app_line,
        "/v1/route",
        json!({
            "waypoints": [[0.0, 0.0], [0.009, 0.0]],
            "mode": "bike",
            "profile": "direct",
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false,
            "summary": true
        }),
    )
    .await;
    assert_eq!(st_sum, StatusCode::OK, "{r_sum}");
    let (st_nosum, r_nosum) = post_json(
        &app_line,
        "/v1/route",
        json!({
            "waypoints": [[0.0, 0.0], [0.009, 0.0]],
            "mode": "bike",
            "profile": "direct",
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false,
            "summary": false
        }),
    )
    .await;
    assert_eq!(st_nosum, StatusCode::OK, "{r_nosum}");
    assert_eq!(
        r_sum["geometry"]["coordinates"], r_nosum["geometry"]["coordinates"],
        "summary:true must keep geometry byte-identical to summary:false"
    );
    let coords = r_sum["geometry"]["coordinates"].as_array().unwrap();
    assert_eq!(coords.len(), 2, "straight collinear street should simplify to 2 vertices: {coords:?}");
    let hl = &r_sum["summary"]["character"]["highlights"][0];
    assert_eq!(hl["street"], "Main St");
    assert_eq!(
        (hl["from"].as_u64(), hl["to"].as_u64()),
        (Some(0), Some(1)),
        "highlight must not collapse: {hl}"
    );

    // Sparse 3-point `/v1/annotate` along the 10-edge street (matched route has 11 raw vertices).
    let sparse_line = vec![[0.0, 0.0], [0.0045, 0.0], [0.009, 0.0]];
    let (st_ann, ann) = post_json(
        &app_line,
        "/v1/annotate",
        json!({
            "line": sparse_line,
            "mode": "bike",
            "profile": "direct",
            "summary": true
        }),
    )
    .await;
    assert_eq!(st_ann, StatusCode::OK, "{ann}");
    let ann_hl = &ann["summary"]["character"]["highlights"][0];
    let af = ann_hl["from"].as_u64().unwrap() as usize;
    let at_idx = ann_hl["to"].as_u64().unwrap() as usize;
    assert!(
        af < at_idx && at_idx < sparse_line.len(),
        "annotate highlight [{af}, {at_idx}] must index input line (len {}): {ann_hl}",
        sparse_line.len()
    );

    // 3. `Capability::PLACES` gates `characterPlaces`, `includePlaces`,
    //    and `cues: ["landmark"]` when a PlaceSource is mounted and a custom plan omits `places`.
    struct NoPlacesKeys(Arc<sidewinder_server::clients::ClientKeys>);
    impl Keys for NoPlacesKeys {
        fn identify(&self, key: &Presented) -> Who {
            self.0.identify(key)
        }
        fn open(&self) -> bool {
            false
        }
        fn refuse(&self, who: &Identity, uses: &[Capability]) -> Option<Refusal> {
            if !who.plan.internal && uses.contains(&Capability::PLACES) {
                Some(Refusal {
                    capability: Capability::PLACES,
                    name: "places".into(),
                })
            } else {
                None
            }
        }
    }
    let tmp = crate::support::Temp::new("places-gate");
    let mut store = Store::defaults();
    store.add("pub".into(), "Pub".into(), "standard".into()).unwrap();
    store.add_hash("pub", hash("pub-key")).unwrap();
    store.write(&tmp.store()).unwrap();
    let places_list = PlaceList::parse(
        &json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {"id": "p1", "name": "Cafe", "category": "cafe", "quality": 8.0},
                "geometry": {"type": "Point", "coordinates": [0.0045, 0.0]}
            }]
        })
        .to_string(),
        "gate-places",
    )
    .unwrap();
    let gated_base = App::of(Map::new(g_line))
        .with_place_source(Arc::new(places_list))
        .with_clients(tmp.store())
        .unwrap();
    let wrapper = Arc::new(NoPlacesKeys(gated_base.client_keys().clone()));
    let gated_router = router(Arc::new(gated_base.with_key_source(wrapper)));

    for (uri, payload) in [
        ("/v1/route", json!({"waypoints": [[0.0, 0.0], [0.009, 0.0]], "characterPlaces": true})),
        ("/v1/route", json!({"waypoints": [[0.0, 0.0], [0.009, 0.0]], "cues": ["landmark"]})),
        ("/v1/sketch", json!({"line": [[0.0, 0.0], [0.009, 0.0]], "cues": ["landmark"]})),
        ("/v1/corridors", json!({"from": [0.0, 0.0], "maxDuration": 300, "includePlaces": true})),
        (
            "/v1/tradeoffs",
            json!({"waypoints": [[0.0, 0.0], [0.009, 0.0]], "optimize": "vibrant", "cues": ["landmark"]}),
        ),
        (
            "/v1/compare",
            json!({"waypoints": [[0.0, 0.0], [0.009, 0.0]], "baseline": {"profile": "direct"}, "candidate": {"profile": "safer"}, "cues": ["landmark"]}),
        ),
    ] {
        let req = Request::post(uri)
            .header(axum::http::header::AUTHORIZATION, "Bearer pub-key")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let res = gated_router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}: {payload}");
        let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(v["code"], "not_in_plan", "{uri}: {v}");
        assert_eq!(v["feature"], "places", "{uri}: {v}");
    }
}
