//! Loops past places worth seeing (`/v1/loop` with `passPlaces`, docs/API.md,
//! "POST /v1/loop"), from a places file (`serve --place-list`): the Tower
//! Grove routing fixture (tests/fixtures/tower-grove.osm.pbf, OSM ODbL) and
//! `tests/fixtures/place-list.geojson`, a few made-up sights in and beside
//! the park.

#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_core::kinds::{BUSY, N_SIGNALS, QUIET, RoadClass};
use sidewinder_core::outline::Polygons;
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::place_source::{Along, AlongAsk, PlaceSource};
use sidewinder_server::{App, router};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const START: [f64; 2] = [-90.2555, 38.6075];

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

fn app() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/place-list.geojson");
        Arc::new(App::new(graph()).with_place_source(Arc::new(PlaceList::load(&path).expect("the fixture loads"))))
    })
    .clone()
}

async fn post_to(app: Arc<App>, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/v1/loop")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

async fn a_loop_on(app: Arc<App>, body: Value) -> Value {
    let (s, v) = post_to(app, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn a_loop(body: Value) -> Value {
    a_loop_on(app(), body).await
}

fn request(mode: &str, distance: u32, seed: i64, pass_places: Option<Value>) -> Value {
    let mut body = json!({"from": START, "mode": mode, "distance": distance, "seed": seed});
    if let Some(p) = pass_places {
        body["passPlaces"] = p;
    }
    body
}

/// The places named: (id, planned).
fn named(v: &Value) -> Vec<(String, bool)> {
    v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["planned"].as_bool().unwrap()))
        .collect()
}

/// The answer without what `passPlaces` adds, or what varies by the run.
fn loop_only(v: &Value) -> Value {
    let mut v = v.clone();
    let o = v.as_object_mut().unwrap();
    o.remove("passPlaces");
    o["attribution"].as_array_mut().unwrap().retain(|c| c["source"] != "made-up");
    let meta = o["meta"].as_object_mut().unwrap();
    meta.remove("ms");
    meta.remove("places");
    meta.remove("work");
    v
}

#[tokio::test]
async fn places_are_picked_passed_and_named() {
    let mut planned_somewhere = 0;
    for mode in ["bike", "walk"] {
        for seed in 0..4 {
            let v = a_loop(request(mode, 3000, seed, Some(json!({})))).await;
            let plain = a_loop(request(mode, 3000, seed, None)).await;
            let pp = &v["passPlaces"];
            let places = pp["places"].as_array().unwrap();
            assert!(!places.is_empty() && places.len() <= 3, "{mode} {seed}: {pp}");
            for p in places {
                // Every place named is passed, within 40 m of the loop's line, at its edge for the garden.
                assert!((0..=40).contains(&p["off"].as_i64().unwrap()), "{p}");
                for k in ["at", "side", "index", "planned", "point", "sightseeing", "tags"] {
                    assert!(p.get(k).is_some(), "{k} in {p}");
                }
                // A loop prices no place alone.
                assert!(p.get("extraDuration").is_none(), "{p}");
            }
            // The section a route's has, but the budget: a loop's length is its budget.
            assert!(pp.get("budget").is_none() && pp["unknown"] == json!([]), "{pp}");
            assert_eq!(pp["plain"], json!({"distance": plain["distance"], "duration": plain["duration"]}));
            let extra = (v["duration"].as_f64().unwrap() - plain["duration"].as_f64().unwrap()).max(0.0);
            assert!((pp["extraDuration"].as_f64().unwrap() - extra).abs() <= 1.0, "{pp}");
            if named(&v).iter().any(|n| n.1) {
                planned_somewhere += 1;
                assert_ne!(v["geometry"], plain["geometry"]);
            } else {
                assert_eq!(loop_only(&v), loop_only(&plain), "named only places passed anyway: the plain loop");
            }
            // The stamp, the file's credit once, and the loop's own fields.
            assert_eq!(v["meta"]["places"], json!([{"region": "tower-grove", "builtAt": "2026-11-17T00:00:00Z"}]));
            let credits = v["attribution"].as_array().unwrap();
            assert_eq!(credits.iter().filter(|c| c["source"] == "made-up").count(), 1, "{credits:?}");
            assert_eq!(v["loop"], json!({"target": {"distance": 3000.0}, "seed": seed}));
            let coords = v["geometry"]["coordinates"].as_array().unwrap();
            assert_eq!(coords.first(), coords.last());
        }
    }
    assert!(planned_somewhere >= 4, "{planned_somewhere} of 8 loops planned past a place");
}

#[tokio::test]
async fn the_length_stays_the_riders() {
    for mode in ["bike", "walk"] {
        for (target, seeds) in [(2000.0, 0..4), (3000.0, 0..4)] {
            for seed in seeds {
                let v = a_loop(request(mode, target as u32, seed, Some(json!({})))).await;
                let d = v["distance"].as_f64().unwrap();
                // Within 15% of the target, as any loop (rounding aside).
                assert!((d / target - 1.0).abs() <= 0.151, "{mode} {target} {seed}: {d}");
            }
        }
    }
    // And by time: within 15% of the duration asked.
    let v = a_loop(json!({"from": START, "mode": "bike", "duration": 600, "passPlaces": {}})).await;
    assert!((v["duration"].as_f64().unwrap() / 600.0 - 1.0).abs() <= 0.151, "{}", v["duration"]);
    assert_eq!(v["loop"]["target"], json!({"duration": 600.0}));
}

#[tokio::test]
async fn another_seed_gives_other_places() {
    let mut sets: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut lines = BTreeSet::new();
    for seed in 0..6 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({})))).await;
        let mut ids: Vec<String> = named(&v).into_iter().filter(|n| n.1).map(|n| n.0).collect();
        ids.sort();
        sets.insert(ids);
        lines.insert(v["geometry"].to_string());
    }
    assert!(sets.len() >= 3, "{sets:?}");
    assert!(lines.len() >= 4, "{} loops of 6 differ", lines.len());
    // The same seed, the same loop.
    let a = a_loop(request("bike", 3000, 2, Some(json!({})))).await;
    let b = a_loop(request("bike", 3000, 2, Some(json!({})))).await;
    assert_eq!(loop_only(&a), loop_only(&b));
    assert_eq!(a["passPlaces"], b["passPlaces"]);
}

#[tokio::test]
async fn the_filter_exclude_and_max() {
    // Only the garden is under nature and parks.
    for seed in 0..3 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({"filter": {"tags": ["nature_and_parks"]}})))).await;
        let ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
        assert!(ids.iter().all(|id| id == "garden"), "{ids:?}");
    }
    // Excluded places are never named.
    for seed in 0..3 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({"exclude": ["garden", "statue-off-the-way"]})))).await;
        assert!(named(&v).iter().all(|n| n.0 == "statue-on-the-way"), "{:?}", named(&v));
    }
    // At most max.
    for seed in 0..3 {
        let v = a_loop(request("walk", 3000, seed, Some(json!({"max": 1})))).await;
        assert!(named(&v).len() <= 1, "{:?}", named(&v));
    }
}

#[tokio::test]
async fn with_no_places_near_the_loop_is_the_plain_one() {
    // Unknown tags: nothing qualifies, and they're said.
    let plain = a_loop(request("bike", 3000, 1, None)).await;
    assert!(plain.get("passPlaces").is_none() && plain["meta"].get("places").is_none(), "{}", plain["meta"]);
    let v = a_loop(request("bike", 3000, 1, Some(json!({"filter": {"tags": ["no-such-tag"]}})))).await;
    assert_eq!(
        (v["passPlaces"]["places"].clone(), v["passPlaces"]["unknown"].clone()),
        (json!([]), json!(["no-such-tag"]))
    );
    assert_eq!(v["passPlaces"]["extraDuration"], json!(0));
    assert_eq!(loop_only(&v), loop_only(&plain));
    // A places file with nothing nearby: an honest empty list, not a failure.
    let far = PlaceList::parse(
        &json!({"type": "FeatureCollection", "region": "far", "builtAt": "2026-11-17T00:00:00Z", "features": [
            {"type": "Feature", "properties": {"id": "far", "name": "Far Away", "sightseeing": 10, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": [-90.40, 38.70]}}]})
        .to_string(),
        "t",
    )
    .unwrap();
    let far_app = Arc::new(App::new(graph()).with_place_source(Arc::new(far)));
    for mode in ["bike", "walk"] {
        let plain = a_loop_on(far_app.clone(), request(mode, 3000, 0, None)).await;
        let v = a_loop_on(far_app.clone(), request(mode, 3000, 0, Some(json!({})))).await;
        let pp = &v["passPlaces"];
        assert_eq!(
            (pp["places"].clone(), pp["dropped"].clone(), pp["extraDuration"].clone()),
            (json!([]), json!([]), json!(0)),
            "{pp}"
        );
        assert_eq!(v["meta"]["places"], json!([{"region": "far", "builtAt": "2026-11-17T00:00:00Z"}]));
        let mut v = v.clone();
        v.as_object_mut().unwrap().remove("passPlaces");
        let strip = |v: &mut Value| {
            let meta = v["meta"].as_object_mut().unwrap();
            meta.remove("ms");
            meta.remove("places");
        };
        let mut plain = plain.clone();
        strip(&mut v);
        strip(&mut plain);
        assert_eq!(v, plain, "{mode}: the plain loop, its work too");
    }
    // No place source at all: the same, with no stamp.
    let bare = Arc::new(App::new(graph()));
    let v = a_loop_on(bare, request("bike", 3000, 0, Some(json!({})))).await;
    assert_eq!((v["passPlaces"]["places"].clone(), v["meta"]["places"].clone()), (json!([]), json!([])));
}

#[tokio::test]
async fn refusals() {
    for (pp, message) in [
        (
            json!({"maxExtraDuration": 60}),
            "passPlaces.maxExtraDuration is for routes: a loop's places fit inside its length.",
        ),
        (
            json!({"maxExtraShare": 0.1}),
            "passPlaces.maxExtraShare is for routes: a loop's places fit inside its length.",
        ),
        (
            json!({"corridor": 300}),
            "passPlaces.corridor is for routes: a loop's places fit inside its length.",
        ),
        (json!({"max": 6}), "passPlaces.max is a whole number from 1 to 5."),
        (json!({"within": 5}), "passPlaces.within is a number of metres from 10 to 200."),
        (json!({"only": []}), "passPlaces.only needs at least one id."),
        (
            json!({"only": (0..101).map(|i| format!("p{i}")).collect::<Vec<_>>()}),
            "passPlaces can list up to 100 ids in only.",
        ),
    ] {
        let (s, v) = post_to(app(), request("bike", 3000, 0, Some(pp))).await;
        assert_eq!((s, v["message"].as_str()), (StatusCode::BAD_REQUEST, Some(message)), "{v}");
    }
    let (s, v) = post_to(app(), request("bike", 3000, 0, Some(json!({"nearby": true})))).await;
    assert_eq!((s, v["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")), "{v}");
}

/// A `PlaceSource` wrapper that strips `ask.only` before forwarding, to prove
/// the engine itself still filters rows by `only`.
struct IgnoresOnly(PlaceList);

impl PlaceSource for IgnoresOnly {
    fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
        let stripped = AlongAsk { only: None, ..*ask };
        self.0.along(line, &stripped)
    }
    fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], Polygons)> {
        self.0.outline(near, id)
    }
}

#[tokio::test]
async fn only_restricts_loops_past_source_cap_and_when_source_ignores_it() {
    // Only the garden: never names the statues.
    for seed in 0..3 {
        let v = a_loop(request("bike", 3000, seed, Some(json!({"only": ["garden"]})))).await;
        let ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
        assert_eq!(ids, vec!["garden"], "seed {seed}: {}", v["passPlaces"]);
    }
    // Even if a source ignores `AlongAsk::only`, the engine filters to those ids.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/place-list.geojson");
    let list = PlaceList::load(&path).unwrap();
    let ignoring = Arc::new(App::new(graph()).with_place_source(Arc::new(IgnoresOnly(list))));
    let v = a_loop_on(ignoring, request("bike", 3000, 0, Some(json!({"only": ["garden"]})))).await;
    let ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
    assert_eq!(ids, vec!["garden"], "{}", v["passPlaces"]);
    // `only` finds a lower-scoring place even when > LOOP_LIMIT (60) higher-scoring
    // distractors crowd the area.
    let mut features: Vec<Value> = (0..80)
        .map(|i| {
            let angle = i as f64 * std::f64::consts::TAU / 80.0;
            let p = [START[0] + 0.004 * angle.cos(), START[1] + 0.003 * angle.sin()];
            json!({"type": "Feature", "properties": {"id": format!("crowd-{i}"), "name": format!("Crowd {i}"), "sightseeing": 10, "tags": ["sight"]},
                   "geometry": {"type": "Point", "coordinates": p}})
        })
        .collect();
    features.push(json!({"type": "Feature",
        "properties": {"id": "chosen", "name": "Chosen Statue", "sightseeing": 6.5, "tags": ["sight"]},
        "geometry": {"type": "Point", "coordinates": [-90.25291, 38.60585]}}));
    let crowded = PlaceList::parse(&json!({"type": "FeatureCollection", "features": features}).to_string(), "t").unwrap();
    let crowded_app = Arc::new(App::new(graph()).with_place_source(Arc::new(crowded)));
    let v = a_loop_on(crowded_app, request("bike", 3000, 0, Some(json!({"only": ["chosen"]})))).await;
    assert_eq!(named(&v), vec![("chosen".into(), true)], "{}", v["passPlaces"]);
}

/// A synthetic 11x11 residential grid (200 m blocks, 2000 m square, >200
/// stretches so it is not an island, start at the centre `(5, 5)`), with:
/// - one 200 m busy block `(7, 5)--(7, 6)` (lit at both ends): within the
///   per-place busy-approach allowance (`<= 300 m`);
/// - one 800 m busy arterial `(3, 7)--(7, 7)` with no cross streets along it
///   (lit at both ends): well past the per-place cap so the busy guard drops
///   any loop through it.
fn busy_grid() -> (&'static Graph, [f64; 2], impl Fn(f64, f64) -> [f64; 2]) {
    let to_deg_x = |m: f64| m / 111_320.0;
    let to_deg_y = |m: f64| m / 110_540.0;
    let coord = move |gx: f64, gy: f64| [to_deg_x(gx * 200.0), to_deg_y(gy * 200.0)];
    let mut nodes = Vec::new();
    for y in 0..11 {
        for x in 0..11 {
            let p = coord(x as f64, y as f64);
            nodes.push([(p[0] * 1e7).round() as i32, (p[1] * 1e7).round() as i32]);
        }
    }
    let idx = |x: u32, y: u32| y * 11 + x;
    let mut n = support::Network::new(&nodes);
    // Horizontal quiet edges, leaving a gap on y=7 from x=3..7 for the 800 m busy arterial.
    for y in 0..11u32 {
        for x in 0..10u32 {
            if y == 7 && (3..7).contains(&x) {
                continue;
            }
            let s = n.edge(idx(x, y), idx(x + 1, y));
            s.way.level = QUIET;
            s.way.road_class = RoadClass::Residential as u8;
        }
    }
    // Vertical quiet edges, leaving out cross streets into the middle of the 800 m busy arterial
    // and marking (7, 5)--(7, 6) as the 200 m busy block.
    for y in 0..10u32 {
        for x in 0..11u32 {
            if (y == 6 || y == 7) && (4..=6).contains(&x) {
                continue;
            }
            let s = n.edge(idx(x, y), idx(x, y + 1));
            if x == 7 && y == 5 {
                s.way.level = BUSY;
                s.way.road_class = RoadClass::Primary as u8;
            } else {
                s.way.level = QUIET;
                s.way.road_class = RoadClass::Residential as u8;
            }
        }
    }
    // The 800 m busy arterial directly joining (3, 7) and (7, 7).
    let long = n.edge(idx(3, 7), idx(7, 7));
    long.way.level = BUSY;
    long.way.road_class = RoadClass::Primary as u8;
    // Traffic lights at the busy stretches' junctions so only busy riding (not unlit crossings) is tested.
    for (x, y) in [(3, 7), (7, 7), (7, 5), (7, 6)] {
        n.flags[idx(x, y) as usize] = N_SIGNALS;
    }
    let g: &'static Graph = Box::leak(Box::new(n.build()));
    (g, coord(5.0, 5.0), coord)
}

#[tokio::test]
async fn dropped_first_set_retries_a_disjoint_set_and_passes_its_places() {
    let (g, start, coord) = busy_grid();
    // Set 1 (scores 10, 9.5): two places on the 800 m busy arterial -> dropped by busy_streets.
    // Set 2 (scores 8, 7.5): two quiet places on the south side -> tried on retry and passed.
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "busy-a", "name": "Busy A", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(4.5, 7.0)}},
            {"type": "Feature", "properties": {"id": "busy-b", "name": "Busy B", "sightseeing": 9.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(5.8, 7.0)}},
            {"type": "Feature", "properties": {"id": "quiet-a", "name": "Quiet A", "sightseeing": 8.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(4.0, 3.0)}},
            {"type": "Feature", "properties": {"id": "quiet-b", "name": "Quiet B", "sightseeing": 7.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(6.0, 3.0)}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let grid_app = Arc::new(App::new(g).with_place_source(Arc::new(list)));
    // With default busyGuard: Set 1 is dropped as busy_streets, retry passes Set 2.
    let v = a_loop_on(
        grid_app.clone(),
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"max": 2}}),
    )
    .await;
    let passed_ids: Vec<String> = named(&v).into_iter().filter(|n| n.1).map(|n| n.0).collect();
    assert!(
        !passed_ids.is_empty() && passed_ids.iter().all(|id| id == "quiet-a" || id == "quiet-b"),
        "expected quiet fallback places, got {}",
        v["passPlaces"]
    );
    let dropped = v["passPlaces"]["dropped"].as_array().unwrap();
    assert!(
        dropped
            .iter()
            .any(|d| (d["id"] == "busy-a" || d["id"] == "busy-b") && d["reason"] == "busy_streets"),
        "expected Set 1 dropped as busy_streets, got {}",
        v["passPlaces"]
    );
    // With busyGuard: false, Set 1 IS passed (proving it was reachable and dropped only by the guard).
    let unguarded = a_loop_on(
        grid_app,
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"max": 2, "busyGuard": false}}),
    )
    .await;
    let unguarded_ids: Vec<String> = named(&unguarded).into_iter().map(|n| n.0).collect();
    assert!(
        unguarded_ids.iter().any(|id| id == "busy-a" || id == "busy-b"),
        "expected Set 1 passed when busyGuard is false, got {}",
        unguarded["passPlaces"]
    );
    // Same-side cluster: two quiet places right beside the busy arterial (every north heading sees both).
    let same_side = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "busy-a", "name": "Busy A", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(4.5, 7.0)}},
            {"type": "Feature", "properties": {"id": "busy-b", "name": "Busy B", "sightseeing": 9.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(5.8, 7.0)}},
            {"type": "Feature", "properties": {"id": "near-a", "name": "Near A", "sightseeing": 8.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(3.0, 6.5)}},
            {"type": "Feature", "properties": {"id": "near-b", "name": "Near B", "sightseeing": 7.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(7.0, 6.5)}}
        ]
    });
    let same_app = Arc::new(App::new(g).with_place_source(Arc::new(PlaceList::parse(&same_side.to_string(), "t").unwrap())));
    let v = a_loop_on(
        same_app,
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"max": 2}}),
    )
    .await;
    let ids: Vec<String> = named(&v).into_iter().filter(|n| n.1).map(|n| n.0).collect();
    assert!(
        !ids.is_empty() && ids.iter().all(|id| id == "near-a" || id == "near-b"),
        "expected same-side quiet places on retry, got {}",
        v["passPlaces"]
    );
}

#[tokio::test]
async fn guard_allows_a_places_unavoidable_short_busy_approach_but_caps_long_roads() {
    let (g, start, coord) = busy_grid();
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "short-busy", "name": "Short Busy", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(7.0, 5.5)}},
            {"type": "Feature", "properties": {"id": "long-busy", "name": "Long Busy", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(5.0, 7.0)}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let grid_app = Arc::new(App::new(g).with_place_source(Arc::new(list)));
    // Short 200 m busy block: > 49 m (25 m + 1% of 2400 m) but within its ~200 m unavoidable approach -> passed.
    let v = a_loop_on(
        grid_app.clone(),
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"only": ["short-busy"]}}),
    )
    .await;
    assert_eq!(named(&v), vec![("short-busy".into(), true)], "{}", v["passPlaces"]);
    // Long 800 m busy arterial: exceeds the 300 m per-place approach cap -> still dropped as busy_streets.
    let v = a_loop_on(
        grid_app.clone(),
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"only": ["long-busy"]}}),
    )
    .await;
    assert_eq!(named(&v), vec![], "{}", v["passPlaces"]);
    assert_eq!(
        v["passPlaces"]["dropped"],
        json!([{"id": "long-busy", "name": "Long Busy", "reason": "busy_streets"}])
    );
    // Switching busyGuard off still lets it through.
    let v = a_loop_on(
        grid_app,
        json!({"from": start, "mode": "bike", "distance": 2400, "seed": 0, "passPlaces": {"only": ["long-busy"], "busyGuard": false}}),
    )
    .await;
    assert_eq!(named(&v), vec![("long-busy".into(), true)], "{}", v["passPlaces"]);
}

#[tokio::test]
async fn small_cluster_varies_subsets_across_seeds() {
    // Five art places clustered east of START on the Tower Grove fixture, max: 2.
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "m1", "name": "Mural 1", "sightseeing": 10.0, "tags": ["sight"], "tags": ["sight", "artwork"]},
             "geometry": {"type": "Point", "coordinates": [-90.25291, 38.60585]}},
            {"type": "Feature", "properties": {"id": "m2", "name": "Mural 2", "sightseeing": 9.5, "tags": ["sight"], "tags": ["sight", "artwork"]},
             "geometry": {"type": "Point", "coordinates": [-90.24946, 38.60474]}},
            {"type": "Feature", "properties": {"id": "m3", "name": "Mural 3", "sightseeing": 9.0, "tags": ["sight"], "tags": ["sight", "artwork"]},
             "geometry": {"type": "Point", "coordinates": [-90.2525, 38.6030]}},
            {"type": "Feature", "properties": {"id": "m4", "name": "Mural 4", "sightseeing": 8.5, "tags": ["sight"], "tags": ["sight", "artwork"]},
             "geometry": {"type": "Point", "coordinates": [-90.2465, 38.6062]}},
            {"type": "Feature", "properties": {"id": "m5", "name": "Mural 5", "sightseeing": 8.0, "tags": ["sight"], "tags": ["sight", "artwork"]},
             "geometry": {"type": "Point", "coordinates": [-90.2498, 38.6075]}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let cluster_app = Arc::new(App::new(graph()).with_place_source(Arc::new(list)));
    let mut sets: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut lines: BTreeSet<String> = BTreeSet::new();
    for seed in 0..5 {
        let v = a_loop_on(
            cluster_app.clone(),
            request("bike", 3000, seed, Some(json!({"only": ["m1", "m2", "m3", "m4", "m5"], "max": 2}))),
        )
        .await;
        let mut ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
        ids.sort();
        assert!(!ids.is_empty() && ids.len() <= 2, "seed {seed}: {}", v["passPlaces"]);
        sets.insert(ids);
        lines.insert(v["geometry"].to_string());
    }
    assert!(sets.len() >= 3, "expected varied subsets across seeds, got {sets:?}");
    assert!(lines.len() >= 3, "expected varied loops across seeds, got {}", lines.len());
}

#[tokio::test]
async fn places_at_the_loops_start_do_not_use_max_and_big_outlines_are_named() {
    // A small point right at START, a tiny building outline around START (~15 m
    // from edge, within 40 m), plus two away-from-start places, with max: 2.
    // The small start places don't take a `max` slot or count toward plain worth,
    // so both away-from-start places are still picked; and the start places are
    // still named as passed (`planned: false`).
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "start-point", "name": "Start Point", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": START}},
            {"type": "Feature", "properties": {"id": "start-cafe", "name": "Start Cafe", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Polygon", "coordinates": [[
                 [START[0] - 0.00015, START[1] - 0.00015],
                 [START[0] + 0.00015, START[1] - 0.00015],
                 [START[0] + 0.00015, START[1] + 0.00015],
                 [START[0] - 0.00015, START[1] + 0.00015],
                 [START[0] - 0.00015, START[1] - 0.00015]
             ]]}},
            {"type": "Feature", "properties": {"id": "statue-off", "name": "Statue Off", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": [-90.25291, 38.60585]}},
            {"type": "Feature", "properties": {"id": "statue-on", "name": "Statue On", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": [-90.24946, 38.60474]}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let start_app = Arc::new(App::new(graph()).with_place_source(Arc::new(list)));
    let v = a_loop_on(start_app.clone(), request("bike", 3000, 0, Some(json!({"max": 2})))).await;
    let got = named(&v);
    let away: Vec<&str> = got.iter().filter(|n| n.0.starts_with("statue-")).map(|n| n.0.as_str()).collect();
    assert_eq!(away.len(), 2, "small start places must not take max slots: {}", v["passPlaces"]);
    assert!(
        got.iter().any(|n| n.0 == "start-point" && !n.1),
        "start place is still named as passed: {}",
        v["passPlaces"]
    );
    assert!(
        got.iter().any(|n| n.0 == "start-cafe" && !n.1),
        "small outline at start is still named as passed: {}",
        v["passPlaces"]
    );
    assert_eq!(v["passPlaces"]["dropped"], json!([]));

    // With `only: ["start-point"]` and start right at it, it is still named (not `places: []`).
    let only_start = a_loop_on(start_app, request("bike", 3000, 0, Some(json!({"only": ["start-point"]})))).await;
    assert_eq!(named(&only_start), vec![("start-point".into(), false)], "{}", only_start["passPlaces"]);

    // A big park outline containing START (~500 m wide, START ~250 m from its edge)
    // passed along for its length is named.
    let big_park = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "big-park", "name": "Big Park", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Polygon", "coordinates": [[
                 [START[0] - 0.003, START[1] - 0.002],
                 [START[0] + 0.006, START[1] - 0.002],
                 [START[0] + 0.006, START[1] + 0.002],
                 [START[0] - 0.003, START[1] + 0.002],
                 [START[0] - 0.003, START[1] - 0.002]
             ]]}}
        ]
    });
    let big_app = Arc::new(App::new(graph()).with_place_source(Arc::new(PlaceList::parse(&big_park.to_string(), "t").unwrap())));
    let v = a_loop_on(big_app, request("bike", 3000, 0, Some(json!({})))).await;
    let ids: Vec<String> = named(&v).into_iter().map(|n| n.0).collect();
    assert_eq!(ids, vec!["big-park"], "big outline containing start must be named: {}", v["passPlaces"]);
}

#[tokio::test]
async fn shared_busy_approach_is_not_allowed_twice_on_a_loop() {
    // 11x11 grid with custom column x-positions:
    // x = 0..4 (200 m steps), x = 5..6 is a 120 m busy barrier (lit at both ends),
    // x = 6..10 (200 m steps, so x = 8 is 400 m quiet from x = 6 and 400 m from x = 10).
    // On column x = 8, y = 4..6 is ONE 300 m busy block (150 m + 150 m, no cross street at y = 5,
    // lit at (8, 4) and (8, 6)) holding two murals ~210 m apart.
    // Start at (4, 5): any loop passing both murals crosses the 120 m busy barrier twice (+240 m)
    // plus the 300 m mural block = 540 m busy. Each mural's least-busy approach is that 300 m block
    // (escaping east/west on 400 m quiet streets). Counting the shared block once gives 300 m
    // allowance (355 m total < 540 m -> dropped as busy_streets); counting it twice would give
    // 600 m and let 540 m through.
    let xs_m = [0.0, 200.0, 400.0, 600.0, 800.0, 1000.0, 1120.0, 1320.0, 1520.0, 1720.0, 1920.0];
    let ys_m = [0.0, 200.0, 400.0, 600.0, 800.0, 950.0, 1100.0, 1300.0, 1500.0, 1700.0, 1900.0];
    let coord = |xm: f64, ym: f64| [xm / 111_320.0, ym / 110_540.0];
    let mut nodes = Vec::new();
    for &ym in &ys_m {
        for &xm in &xs_m {
            let p = coord(xm, ym);
            nodes.push([(p[0] * 1e7).round() as i32, (p[1] * 1e7).round() as i32]);
        }
    }
    let idx = |x: u32, y: u32| y * 11 + x;
    let mut n = support::Network::new(&nodes);
    for y in 0..11u32 {
        for x in 0..10u32 {
            // No cross street at (8, 5) so (8, 4)--(8, 5)--(8, 6) is one 300 m busy block.
            if y == 5 && (x == 7 || x == 8) {
                continue;
            }
            let s = n.edge(idx(x, y), idx(x + 1, y));
            if x == 5 {
                s.way.level = BUSY;
                s.way.road_class = RoadClass::Primary as u8;
            } else {
                s.way.level = QUIET;
                s.way.road_class = RoadClass::Residential as u8;
            }
        }
    }
    for y in 0..10u32 {
        for x in 0..11u32 {
            let s = n.edge(idx(x, y), idx(x, y + 1));
            if x == 8 && (y == 4 || y == 5) {
                s.way.level = BUSY;
                s.way.road_class = RoadClass::Primary as u8;
            } else {
                s.way.level = QUIET;
                s.way.road_class = RoadClass::Residential as u8;
            }
        }
    }
    for y in 0..11u32 {
        n.flags[idx(5, y) as usize] = N_SIGNALS;
        n.flags[idx(6, y) as usize] = N_SIGNALS;
    }
    n.flags[idx(8, 4) as usize] = N_SIGNALS;
    n.flags[idx(8, 6) as usize] = N_SIGNALS;
    let g: &'static Graph = Box::leak(Box::new(n.build()));
    let start = coord(xs_m[4], ys_m[5]);
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "mural-a", "name": "Mural A", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(xs_m[8], 845.0)}},
            {"type": "Feature", "properties": {"id": "mural-b", "name": "Mural B", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(xs_m[8], 1055.0)}}
        ]
    });
    let grid_app = Arc::new(App::new(g).with_place_source(Arc::new(PlaceList::parse(&fc.to_string(), "t").unwrap())));
    // Guarded: 540 m busy exceeds plain (0) + slack (~55 m) + union approach (300 m) -> dropped.
    let guarded = a_loop_on(
        grid_app.clone(),
        json!({"from": start, "mode": "bike", "distance": 2600, "seed": 0, "passPlaces": {"only": ["mural-a", "mural-b"], "max": 2}}),
    )
    .await;
    assert_eq!(
        named(&guarded),
        vec![],
        "shared busy block must not be counted twice: {}",
        guarded["passPlaces"]
    );
    assert!(
        guarded["passPlaces"]["dropped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["reason"] == "busy_streets"),
        "{}",
        guarded["passPlaces"]
    );
    // Unguarded: both murals are reachable and passed on the same request.
    let unguarded = a_loop_on(
        grid_app,
        json!({"from": start, "mode": "bike", "distance": 2600, "seed": 0,
               "passPlaces": {"only": ["mural-a", "mural-b"], "max": 2, "busyGuard": false}}),
    )
    .await;
    let mut ids: Vec<String> = named(&unguarded).into_iter().map(|n| n.0).collect();
    ids.sort();
    assert_eq!(ids, vec!["mural-a", "mural-b"], "{}", unguarded["passPlaces"]);
}

#[tokio::test]
async fn only_lifts_the_default_filter_but_keeps_one_sent() {
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "low-mural", "name": "Low Mural", "sightseeing": 4.0},
             "geometry": {"type": "Point", "coordinates": [-90.25291, 38.60585]}},
            {"type": "Feature", "properties": {"id": "unscored-mural", "name": "Unscored Mural"},
             "geometry": {"type": "Point", "coordinates": [-90.24946, 38.60474]}},
            {"type": "Feature", "properties": {"id": "low-quality", "name": "Low Quality", "quality": 3.5},
             "geometry": {"type": "Point", "coordinates": [-90.2525, 38.6030]}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let custom = Arc::new(App::new(graph()).with_place_source(Arc::new(list)));
    // Without `only`, the default filter (sights and offbeat places) leaves out all three.
    let plain = a_loop_on(custom.clone(), request("bike", 3000, 0, Some(json!({})))).await;
    assert_eq!(named(&plain), vec![], "{}", plain["passPlaces"]);
    // With `only`, the default filter doesn't apply: lower-scored and unscored murals are passed.
    let low = a_loop_on(custom.clone(), request("bike", 3000, 0, Some(json!({"only": ["low-mural"]})))).await;
    assert_eq!(named(&low), vec![("low-mural".into(), true)], "{}", low["passPlaces"]);
    let unscored = a_loop_on(custom.clone(), request("bike", 3000, 0, Some(json!({"only": ["unscored-mural"]})))).await;
    assert!(
        !named(&unscored).is_empty() && named(&unscored)[0].0 == "unscored-mural",
        "{}",
        unscored["passPlaces"]
    );
    // A filter sent alongside `only` still applies.
    let explicit_score = a_loop_on(
        custom.clone(),
        request("bike", 3000, 0, Some(json!({"only": ["low-mural"], "filter": {"minSightseeing": 5}}))),
    )
    .await;
    assert_eq!(named(&explicit_score), vec![], "{}", explicit_score["passPlaces"]);
    let explicit_quality = a_loop_on(
        custom,
        request("bike", 3000, 0, Some(json!({"only": ["low-quality"], "filter": {"minQuality": 6}}))),
    )
    .await;
    assert_eq!(named(&explicit_quality), vec![], "{}", explicit_quality["passPlaces"]);
}

#[tokio::test]
async fn unreachable_sets_count_toward_sets_tried() {
    let (g, start, coord) = busy_grid();
    // Six places 200 m outside the 11x11 grid's edges: within the loop's reach and
    // heading pools, but no road comes within `within` of them (`points.is_empty()`).
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "u1", "name": "U1", "sightseeing": 10.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(5.0, 11.0)}},
            {"type": "Feature", "properties": {"id": "u2", "name": "U2", "sightseeing": 9.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(11.0, 5.0)}},
            {"type": "Feature", "properties": {"id": "u3", "name": "U3", "sightseeing": 9.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(5.0, -1.0)}},
            {"type": "Feature", "properties": {"id": "u4", "name": "U4", "sightseeing": 8.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(-1.0, 5.0)}},
            {"type": "Feature", "properties": {"id": "u5", "name": "U5", "sightseeing": 8.0, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(8.0, 11.0)}},
            {"type": "Feature", "properties": {"id": "u6", "name": "U6", "sightseeing": 7.5, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": coord(2.0, -1.0)}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let grid_app = Arc::new(App::new(g).with_place_source(Arc::new(list)));
    let v = a_loop_on(
        grid_app,
        json!({"from": start, "mode": "bike", "distance": 5000, "seed": 0, "passPlaces": {"max": 1}}),
    )
    .await;
    assert_eq!(named(&v), vec![], "{}", v["passPlaces"]);
    let dropped = v["passPlaces"]["dropped"].as_array().unwrap();
    assert_eq!(dropped.len(), 2, "at most SETS_TRIED (2) unreachable sets tried: {}", v["passPlaces"]);
    assert!(dropped.iter().all(|d| d["reason"] == "unreachable"), "{}", v["passPlaces"]);
}
