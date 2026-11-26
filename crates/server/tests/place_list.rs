//! A places file (`serve --place-list`, docs/API.md, "A places file") read by
//! `passPlaces` and a pass-by point's `place`: the trips of
//! external place-source tests, on the Tower Grove
//! routing fixture (tests/fixtures/tower-grove.osm.pbf, OSM ODbL), over
//! `tests/fixtures/place-list.geojson`: a statue on Explore's way through
//! the park, one a hundred metres off it, a garden with an outline and a
//! chain's café.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_core::outline::Polygons;
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::place_source::{Along, AlongAsk, PlaceSource};
use sidewinder_server::{App, router};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const FROM: [f64; 2] = [-90.2432, 38.6036];
const TO: [f64; 2] = [-90.2600, 38.6080];
const OFF_THE_WAY: [f64; 2] = [-90.25291, 38.60585];
const GARDEN: [f64; 2] = [-90.2525, 38.6030];

fn list_file() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/place-list.geojson")
}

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
        let list = PlaceList::load(&list_file()).expect("the fixture loads");
        assert_eq!(list.len(), 4);
        Arc::new(App::new(graph()).with_place_source(Arc::new(list)))
    })
    .clone()
}

async fn post_to(app: Arc<App>, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 64 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

async fn post(body: Value) -> (StatusCode, Value) {
    post_to(app(), body).await
}

async fn explore(pass_places: Option<Value>) -> Value {
    let mut body = json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore"});
    if let Some(p) = pass_places {
        body["passPlaces"] = p;
    }
    let (s, v) = post(body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

fn names(v: &Value) -> Vec<(&str, bool)> {
    v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["planned"].as_bool().unwrap()))
        .collect()
}

fn route_only(v: &Value) -> Value {
    let mut v = v.clone();
    let o = v.as_object_mut().unwrap();
    o.remove("passPlaces");
    // The file's credit comes with a place named, as the index's do.
    o["attribution"].as_array_mut().unwrap().retain(|c| c["source"] != "made-up");
    let meta = o["meta"].as_object_mut().unwrap();
    meta.remove("ms");
    meta.remove("places");
    meta.remove("work");
    v
}

#[tokio::test]
async fn places_worth_seeing_are_passed_and_named() {
    let plain = explore(None).await;
    assert!(plain.get("passPlaces").is_none() && plain["meta"].get("places").is_none(), "{}", plain["meta"]);
    let v = explore(Some(json!({}))).await;
    let pp = &v["passPlaces"];
    // The statue on the way is passed anyway; the one off it is planned. The chain's café isn't asked for.
    assert_eq!(names(&v), vec![("Statue On The Way", false), ("Statue Off The Way", true)], "{pp}");
    assert_eq!((pp["dropped"].clone(), pp["unknown"].clone()), (json!([]), json!([])));
    assert_eq!(pp["plain"], json!({"distance": plain["distance"], "duration": plain["duration"]}));
    assert!(pp["extraDuration"].as_i64().unwrap() > 0 && pp["error"].is_null());
    assert_ne!(v["geometry"], plain["geometry"]);
    // The row is /v1/places/along's: the file's fields, and null where it has none.
    let row = &pp["places"][1];
    for (k, expected) in [
        ("id", json!("statue-off-the-way")),
        ("category", json!("statue")),
        ("sightseeing", json!(10.0)),
        ("offbeat", Value::Null),
        ("quality", json!(6.0)),
        ("tags", json!(["arts_and_culture", "artwork", "sight", "statue"])),
        ("point", json!(OFF_THE_WAY)),
        ("chain", json!(false)),
        ("categoryLabel", Value::Null),
        ("street", Value::Null),
        ("area", Value::Null),
        ("confidence", Value::Null),
        ("heritage", json!(false)),
        ("facts", json!([])),
        ("planned", json!(true)),
    ] {
        assert_eq!(row[k], expected, "{k} in {row}");
    }
    for k in ["kind", "cat", "cats", "interests", "detourScore"] {
        assert!(row.get(k).is_none(), "{k} in {row}");
    }
    for k in ["at", "off", "side", "index", "extraDuration"] {
        assert!(row.get(k).is_some(), "{k} in {row}");
    }
    assert!((0..=40).contains(&row["off"].as_i64().unwrap()), "{row}");
    // The stamp, and the file's credit beside OpenStreetMap's, once each.
    assert_eq!(v["meta"]["places"], json!([{"region": "tower-grove", "builtAt": "2026-11-17T00:00:00Z"}]));
    let credits = v["attribution"].as_array().unwrap();
    assert_eq!(credits.iter().filter(|c| c["source"] == "made-up").count(), 1, "{credits:?}");
    assert_eq!(credits.iter().filter(|c| c["credit"] == "© OpenStreetMap contributors").count(), 1);
}

#[tokio::test]
async fn max_and_the_budget_and_floors_work_as_with_the_index() {
    let plain = explore(None).await;
    let v = explore(Some(json!({"max": 1}))).await;
    assert_eq!(names(&v), vec![("Statue On The Way", false)]);
    assert_eq!(route_only(&v), route_only(&plain), "the plain route, byte for byte but for passPlaces and meta");
    let v = explore(Some(json!({"maxExtraDuration": 0, "maxExtraShare": 0}))).await;
    assert_eq!(names(&v), vec![("Statue On The Way", false)]);
    assert_eq!(route_only(&v), route_only(&plain));
    // A floor nothing meets: no place qualifies, the route is the plain one.
    let v = explore(Some(json!({"filter": {"minSightseeing": 10}, "corridor": 50, "within": 10}))).await;
    assert_eq!(route_only(&v), route_only(&plain));
}

#[tokio::test]
async fn excluded_places_and_the_filter() {
    // The garden, 130 m from the way at its edge, is next; the route passes
    // it within 40 m (26 m since 1.5.0, #217, when Explore's turns gained a
    // price: it went into the garden before).
    let v = explore(Some(json!({"exclude": ["statue-off-the-way"]}))).await;
    assert_eq!(
        names(&v),
        vec![("Statue On The Way", false), ("Garden With An Edge", true)],
        "{}",
        v["passPlaces"]
    );
    let off = v["passPlaces"]["places"][1]["off"].as_i64().unwrap();
    assert!(off <= 40, "{}", v["passPlaces"]["places"][1]);
    // Excluding both leaves only the one passed anyway.
    let v = explore(Some(json!({"exclude": ["statue-off-the-way", "garden"]}))).await;
    assert_eq!(names(&v), vec![("Statue On The Way", false)]);
    // A tag: only places with it.
    let v = explore(Some(json!({"filter": {"tags": ["nature_and_parks"]}}))).await;
    assert_eq!(names(&v), vec![("Garden With An Edge", true)], "{}", v["passPlaces"]);
    // Unknown tags are told, and nothing qualifies.
    let plain = explore(None).await;
    let v = explore(Some(json!({"filter": {"tags": ["no-such-tag"]}}))).await;
    assert_eq!(v["passPlaces"]["unknown"], json!(["no-such-tag"]));
    assert_eq!(v["passPlaces"]["places"], json!([]));
    assert_eq!(route_only(&v), route_only(&plain));
    // The chain's café, a few metres from the statue on the way, isn't a
    // sight: it's passed when the filter asks for it.
    let v = explore(Some(json!({"filter": {"tags": ["food_and_drink"]}}))).await;
    assert!(names(&v).contains(&("A Chain Café", false)), "{}", v["passPlaces"]);
    let cafe = v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "A Chain Café")
        .unwrap();
    assert_eq!((cafe["chain"].clone(), cafe["id"].clone()), (json!(true), json!("a-chain-café")));
    let v = explore(Some(json!({"filter": {"tags": ["food_and_drink"], "excludeTags": ["chain"]}}))).await;
    assert_eq!(names(&v), vec![], "{}", v["passPlaces"]);
}

#[tokio::test]
async fn on_foot_too() {
    let (s, v) = post(json!({"waypoints": [FROM, TO], "mode": "walk", "profile": "explore", "passPlaces": {}})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(names(&v).contains(&("Statue On The Way", false)), "{}", v["passPlaces"]);
}

/// A `PlaceSource` wrapper that strips `ask.only` before forwarding, to prove
/// the engine itself still filters by `only`.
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
async fn only_restricts_a_route_to_those_ids_even_if_the_source_ignores_it() {
    // Only the garden: leaves out both higher-convenience statues, still passes the garden.
    let v = explore(Some(json!({"only": ["garden"]}))).await;
    assert_eq!(names(&v), vec![("Garden With An Edge", true)], "{}", v["passPlaces"]);
    // `only` still obeys `exclude` and floors.
    let v = explore(Some(json!({"only": ["garden"], "exclude": ["garden"]}))).await;
    assert_eq!(names(&v), vec![]);
    let v = explore(Some(json!({"only": ["garden"], "filter": {"tags": ["artwork"]}}))).await;
    assert_eq!(names(&v), vec![]);
    // Even if a source ignores `AlongAsk::only`, the engine filters the rows it gets.
    let list = PlaceList::load(&list_file()).unwrap();
    let ignoring = Arc::new(App::new(graph()).with_place_source(Arc::new(IgnoresOnly(list))));
    let (s, v) = post_to(
        ignoring,
        json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore", "passPlaces": {"only": ["garden"]}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(names(&v), vec![("Garden With An Edge", true)], "{}", v["passPlaces"]);
    // Refusals: empty list and > 100 ids.
    for (pp, msg) in [
        (json!({"only": []}), "passPlaces.only needs at least one id."),
        (
            json!({"only": (0..101).map(|i| format!("p{i}")).collect::<Vec<_>>()}),
            "passPlaces can list up to 100 ids in only.",
        ),
    ] {
        let (s, v) = post(json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore", "passPlaces": pp})).await;
        assert_eq!((s, v["message"].as_str()), (StatusCode::BAD_REQUEST, Some(msg)), "{v}");
    }
}

#[tokio::test]
async fn only_lifts_the_default_filter_on_routes_but_keeps_one_sent() {
    let fc = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature", "properties": {"id": "low-mural", "name": "Low Mural", "sightseeing": 4.0},
             "geometry": {"type": "Point", "coordinates": OFF_THE_WAY}},
            {"type": "Feature", "properties": {"id": "unscored-mural", "name": "Unscored Mural"},
             "geometry": {"type": "Point", "coordinates": [-90.24946, 38.60474]}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let custom = Arc::new(App::new(graph()).with_place_source(Arc::new(list)));
    let ask = |pp: Value| {
        post_to(
            custom.clone(),
            json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore", "passPlaces": pp}),
        )
    };
    // Without `only`, the default filter (sights and offbeat places) leaves both out.
    let (s, v) = ask(json!({})).await;
    assert_eq!((s, v["passPlaces"]["places"].clone()), (StatusCode::OK, json!([])));
    // With `only`, lower-scored and unscored places are picked and passed.
    let (s, v) = ask(json!({"only": ["low-mural"]})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["passPlaces"]["places"][0]["id"], json!("low-mural"), "{}", v["passPlaces"]);
    assert_eq!(v["passPlaces"]["places"][0]["planned"], json!(true), "{}", v["passPlaces"]);
    let (s, v) = ask(json!({"only": ["unscored-mural"]})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["passPlaces"]["places"][0]["id"], json!("unscored-mural"), "{}", v["passPlaces"]);
    // An explicitly sent floor still filters.
    let (s, v) = ask(json!({"only": ["low-mural"], "filter": {"minSightseeing": 5}})).await;
    assert_eq!((s, v["passPlaces"]["places"].clone()), (StatusCode::OK, json!([])));
}

#[tokio::test]
async fn places_at_start_stops_and_end_do_not_use_max_but_stay_named() {
    // Three high-scoring places right at FROM (a small building outline ~15 m
    // from edge), MID and TO, plus the two en-route statues. With max: 2, the
    // stop places don't take `max` slots (so both en-route statues are still
    // picked, including the off-the-way one), and the stop places are still
    // named as passed (`planned: false`).
    let mid = [-90.2512, 38.6048];
    let fc = json!({
        "type": "FeatureCollection",
        "region": "stops",
        "builtAt": "2026-11-19T00:00:00Z",
        "features": [
            {"type": "Feature",
             "properties": {"id": "at-start", "name": "Start Cafe", "sightseeing": 10, "tags": ["sight"]},
             "geometry": {"type": "Polygon", "coordinates": [[
                 [FROM[0] - 0.00015, FROM[1] - 0.00015],
                 [FROM[0] + 0.00015, FROM[1] - 0.00015],
                 [FROM[0] + 0.00015, FROM[1] + 0.00015],
                 [FROM[0] - 0.00015, FROM[1] + 0.00015],
                 [FROM[0] - 0.00015, FROM[1] - 0.00015]
             ]]}},
            {"type": "Feature",
             "properties": {"id": "at-mid", "name": "Mid Stop", "sightseeing": 10, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": mid}},
            {"type": "Feature",
             "properties": {"id": "at-end", "name": "End Point", "sightseeing": 10, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": TO}},
            {"type": "Feature",
             "properties": {"id": "statue-on-the-way", "name": "Statue On The Way", "sightseeing": 9, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": [-90.24946, 38.60474]}},
            {"type": "Feature",
             "properties": {"id": "statue-off-the-way", "name": "Statue Off The Way", "sightseeing": 9, "tags": ["sight"]},
             "geometry": {"type": "Point", "coordinates": OFF_THE_WAY}}
        ]
    });
    let list = PlaceList::parse(&fc.to_string(), "t").unwrap();
    let custom = Arc::new(App::new(graph()).with_place_source(Arc::new(list)));
    let (s, v) = post_to(
        custom,
        json!({"waypoints": [FROM, mid, TO], "mode": "bike", "profile": "explore", "passPlaces": {"max": 2}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let got: Vec<(&str, bool)> = v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["planned"].as_bool().unwrap()))
        .collect();
    // Both en-route statues got the 2 `max` slots (off-the-way planned past),
    // and the start, stop and end places are still named as passed.
    assert!(got.contains(&("statue-on-the-way", false)), "{}", v["passPlaces"]);
    assert!(got.contains(&("statue-off-the-way", true)), "{}", v["passPlaces"]);
    assert!(got.contains(&("at-start", false)), "{}", v["passPlaces"]);
    assert!(got.contains(&("at-mid", false)), "{}", v["passPlaces"]);
    assert!(got.contains(&("at-end", false)), "{}", v["passPlaces"]);
    assert_eq!(v["passPlaces"]["dropped"], json!([]));

    // A big park outline containing FROM (FROM ~200 m from its edge) passed
    // along for its length is named too.
    let big_park = json!({
        "type": "FeatureCollection",
        "features": [
            {"type": "Feature",
             "properties": {"id": "big-park", "name": "Big Park", "sightseeing": 10, "tags": ["sight"]},
             "geometry": {"type": "Polygon", "coordinates": [[
                 [FROM[0] - 0.0025, FROM[1] - 0.002],
                 [FROM[0] + 0.006, FROM[1] - 0.002],
                 [FROM[0] + 0.006, FROM[1] + 0.002],
                 [FROM[0] - 0.0025, FROM[1] + 0.002],
                 [FROM[0] - 0.0025, FROM[1] - 0.002]
             ]]}}
        ]
    });
    let big_app = Arc::new(App::new(graph()).with_place_source(Arc::new(PlaceList::parse(&big_park.to_string(), "t").unwrap())));
    let (s, v) = post_to(
        big_app,
        json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore", "passPlaces": {}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ids: Vec<&str> = v["passPlaces"]["places"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["big-park"], "{}", v["passPlaces"]);
}

#[tokio::test]
async fn a_pass_by_point_with_a_place_is_passed_at_its_outline() {
    let body = |place: Option<&str>| {
        let mut w = json!({"point": GARDEN, "pass": true, "id": "g"});
        if let Some(p) = place {
            w["place"] = json!(p);
        }
        json!({"waypoints": [FROM, w, TO], "mode": "bike", "profile": "explore"})
    };
    let (s, at_point) = post(body(None)).await;
    assert_eq!(s, StatusCode::OK, "{at_point}");
    let (s, at_edge) = post(body(Some("garden"))).await;
    assert_eq!(s, StatusCode::OK, "{at_edge}");
    let (p, e) = (&at_point["passes"][0], &at_edge["passes"][0]);
    assert_eq!((p["passed"].clone(), e["passed"].clone()), (json!(true), json!(true)), "{p} {e}");
    assert!(p.get("place").is_none());
    assert_eq!((e["place"].as_str(), e["id"].as_str()), (Some("garden"), Some("g")));
    // Within 40 m of the garden's edge is sooner than within 40 m of its point.
    assert!(at_edge["duration"].as_i64().unwrap() <= at_point["duration"].as_i64().unwrap(), "{e} {p}");
    assert!(e["off"].as_i64().unwrap() <= 40);
    // A place with no outline, and an unknown one: passed at the point sent.
    for place in ["statue-on-the-way", "no-such-place"] {
        let (s, v) = post(body(Some(place))).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["geometry"], at_point["geometry"], "{place}");
    }
}

#[tokio::test]
async fn without_a_place_source_the_route_is_the_plain_one() {
    let bare = Arc::new(App::new(graph()));
    let body = json!({"waypoints": [FROM, TO], "mode": "bike", "profile": "explore", "passPlaces": {}});
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(bare).oneshot(req).await.unwrap();
    let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 64 << 20).await.unwrap()).unwrap();
    assert_eq!((v["passPlaces"]["places"].clone(), v["meta"]["places"].clone()), (json!([]), json!([])));
}

// ---------------------------------------------------------------- the file

fn temp(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sidewinder-place-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

fn refused(path: &Path) -> String {
    PlaceList::load(path).err().expect("a refusal")
}

#[test]
fn a_bad_file_is_refused_naming_the_feature_and_the_problem() {
    let two_alike = r#"{"type": "FeatureCollection", "features": [
        {"type": "Feature", "properties": {"id": "a", "name": "A"}, "geometry": {"type": "Point", "coordinates": [0, 0]}},
        {"type": "Feature", "properties": {"id": "a", "name": "B"}, "geometry": {"type": "Point", "coordinates": [1, 1]}}]}"#;
    let no_name = r#"{"type": "FeatureCollection", "features": [
        {"type": "Feature", "properties": {"id": "a"}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]}"#;
    let bad_score = r#"{"type": "FeatureCollection", "features": [
        {"type": "Feature", "properties": {"id": "a", "name": "A", "sightseeing": 12, "tags": ["sight"]}, "geometry": {"type": "Point", "coordinates": [0, 0]}}]}"#;
    let path = temp("two-alike.geojson", two_alike);
    let e = refused(&path);
    assert!(e.starts_with("the place list "), "{e}");
    assert!(
        e.contains("two-alike.geojson") && e.ends_with("feature 2 (id \"a\"): the id is used by an earlier feature"),
        "{e}"
    );
    assert!(refused(&temp("no-name.geojson", no_name)).ends_with("feature 1 (id \"a\"): name is missing"));
    assert!(refused(&temp("bad-score.geojson", bad_score)).ends_with("feature 1 (id \"a\"): sightseeing is a number from 0 to 10"));
    assert!(refused(&temp("not-json.geojson", "places")).contains("not JSON"));
    assert!(refused(&temp("missing.geojson", "{}")).ends_with("expected a GeoJSON FeatureCollection (\"type\": \"FeatureCollection\")"));
    let missing = std::env::temp_dir().join("sidewinder-place-list-no-such-file.geojson");
    assert!(refused(&missing).contains("No such file"), "{}", refused(&missing));
}

#[test]
fn a_list_with_no_builtat_is_stamped_with_the_files_time() {
    let path = temp("stamped.geojson", r#"{"type": "FeatureCollection", "features": []}"#);
    let list = PlaceList::load(&path).unwrap();
    assert!(list.is_empty());
    let line = [[0.0, 0.0], [0.01, 0.0]];
    let ask = sidewinder_server::place_source::AlongAsk {
        corridor: 100.0,
        limit: 5,
        filter: &sidewinder_server::place_source::PlaceFilter::default(),
        exclude: &[],
        only: None,
    };
    use sidewinder_server::place_source::PlaceSource;
    let along = list.along(&line, &ask).unwrap().unwrap();
    assert_eq!(along.stamp["region"], json!("place-list"));
    let built = along.stamp["builtAt"].as_str().unwrap();
    assert!(built.len() == 20 && built.ends_with('Z') && built.starts_with("20"), "{built}");
}
