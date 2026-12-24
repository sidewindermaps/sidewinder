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
use sidewinder_core::test_support::{Network, attach_character};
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

    // 3. Valid `passPlaces.openAt` + `openFilter: "open"` + `characterPlaces: true` + `parkNames: true`:
    // verifies `openAt`/`openFilter` forwarding, park boundary shifting keeping highlight indices valid,
    // chain exclusion (`chain-cafe` filtered out!), and non-empty `highlights[].places`.
    let (st, r) = post_json(
        &app,
        "/v1/route",
        json!({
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
        }),
    )
    .await;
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
