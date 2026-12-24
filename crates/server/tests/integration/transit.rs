//! Transit behind --transit, over HTTP, on the Tower Grove fixture map
//! and the synthetic fixture timetables (`tests/fixtures/transit`).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::{App, Map, Transit, router};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

use crate::support::tower_grove as graph;

fn timetable() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures().join("transit/feeds.json")).unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let tables = sidewinder_transit::build::region(&ledger, "fixture", &fixtures().join("transit"), graph(), date, false).unwrap();
        let path = std::env::temp_dir().join(format!("tower-grove-{}.transit", std::process::id()));
        tables.write(&path).unwrap();
        path
    })
    .clone()
}

fn app(transit: bool) -> Arc<App> {
    let map = Map::new(graph()).with_transit(Transit::load(&timetable(), graph()).unwrap());
    let app = App::of(map);
    Arc::new(if transit { app.with_transit() } else { app })
}

async fn call(app: Arc<App>, req: Request<Body>) -> (StatusCode, Value) {
    let res = router(app).oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn post(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Along Grand, past Tower Grove Park, on a weekday morning.
fn trip() -> Value {
    json!({
        "from": [-90.2436, 38.5905], "to": [-90.2440, 38.6175],
        "mode": "walk", "take": ["train", "bus"], "profile": "chill",
        "departAt": "2026-11-02T06:58:00-06:00"
    })
}

#[tokio::test]
async fn off_without_the_flag() {
    let (status, _) = call(app(false), post("/v1/transit", trip())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for path in ["/v1/transit/board?at=-90.24,38.6", "/v1/transit/sources"] {
        let (status, _) = call(app(false), Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (_, health) = call(app(false), Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert!(health["maps"][0].get("transit").is_none());
}

#[tokio::test]
async fn a_trip_in_the_clients_shape_with_its_ways_routed() {
    let (status, v) = call(app(true), post("/v1/transit", trip())).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let options = v["options"].as_array().unwrap();
    assert!(!options.is_empty() && options.len() <= 3);
    let o = &options[0];
    for key in ["leaveAt", "arriveAt", "duration", "distance", "legs"] {
        assert!(o.get(key).is_some(), "{key}");
    }
    let legs = o["legs"].as_array().unwrap();
    let rides: Vec<&Value> = legs.iter().filter(|l| matches!(l["kind"].as_str(), Some("train" | "bus" | "ferry"))).collect();
    assert!(!rides.is_empty());
    for r in &rides {
        // On foot too, a ride's bikes is worked out for its own time.
        assert!(matches!(r["bikes"].as_str(), Some("yes" | "no" | "unknown")), "{}", r["bikes"]);
        for key in [
            "name",
            "short",
            "headsign",
            "color",
            "textColor",
            "stops",
            "geometry",
            "stopTimes",
            "agency",
            "bikes",
            "trip",
            "realtime",
        ] {
            assert!(r.get(key).is_some(), "ride {key}");
        }
        assert!(r["from"]["time"].as_str().unwrap().ends_with("-06:00"));
    }
    // The way to the first ride is routed (steps and classes), not drawn.
    let first = &legs[0];
    if first["kind"] == "walk" {
        assert!(first.get("straight").is_none(), "{first}");
        assert!(first["steps"].as_array().is_some_and(|s| !s.is_empty()));
    }
    sidewinder_core::credit::prepare();
    let osm = sidewinder_core::credit::MAP.as_array().unwrap()[0].clone();
    let credits = v["attribution"].as_array().unwrap();
    assert!(!credits.is_empty());
    // One credit shape: base OSM credit first (no Copernicus DEM on an
    // elevation-free graph), then only the feeds of the options returned.
    assert_eq!(credits[0], osm, "{credits:?}");
    assert!(!credits.iter().any(|c| c["source"] == "copernicus-dem"), "{credits:?}");
    let rode: std::collections::BTreeSet<String> = v["options"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|o| o["legs"].as_array().unwrap())
        .filter_map(|l| l["trip"].as_str().and_then(|t| t.split(':').next()).map(str::to_string))
        .collect();
    let mut credited_feeds = std::collections::BTreeSet::new();
    for c in &credits[1..] {
        let feed = c["feed"].as_str().unwrap();
        assert_eq!(c["source"], format!("transit:{feed}"), "{c}");
        assert!(rode.contains(feed), "{c} {rode:?}");
        assert!(credited_feeds.insert(feed.to_string()), "duplicate feed credit: {c}");
    }
    assert_eq!(credited_feeds, rode);
    assert!(v["options"].as_array().unwrap().iter().all(|o| o.get("_feeds").is_none()));
    assert!(v["meta"]["transit"]["builtAt"].is_string());
    // Leaving at: none another beats.
    let key = |o: &Value| (o["leaveAt"].as_str().unwrap().to_string(), o["arriveAt"].as_str().unwrap().to_string());
    let keys: Vec<_> = options.iter().map(key).collect();
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(keys, sorted, "soonest arrival first");
}

#[tokio::test]
async fn arriving_by_and_by_bike() {
    let mut t = trip();
    t.as_object_mut().unwrap().remove("departAt");
    t["arriveBy"] = json!("2026-11-02T09:00:00-06:00");
    let (status, v) = call(app(true), post("/v1/transit", t.clone())).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["attribution"][0]["source"], "osm", "{v}");
    for o in v["options"].as_array().unwrap() {
        assert!(o["arriveAt"].as_str().unwrap() <= "2026-11-02T09:00-06:00");
    }
    // A bike: never on a ride that doesn't take bikes then (the fixture's
    // rail line keeps them off 07:00-09:00 on weekdays).
    t["mode"] = json!("bike");
    t["profile"] = json!("safer");
    t["take"] = json!(["train"]);
    let (status, v) = call(app(true), post("/v1/transit", t)).await;
    if status == StatusCode::OK {
        assert_eq!(v["attribution"][0]["source"], "osm", "{v}");
        for o in v["options"].as_array().unwrap() {
            for l in o["legs"].as_array().unwrap() {
                assert_ne!(l["bikes"], "no", "{l}");
            }
        }
    } else {
        assert_eq!(v["code"], "no_transit");
    }
}

#[tokio::test]
async fn problems_are_the_usual_ones() {
    let mut t = trip();
    t["mode"] = json!("car");
    let (status, _) = call(app(true), post("/v1/transit", t)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let mut t = trip();
    t["bike"] = json!("park");
    t["mode"] = json!("bike");
    t["profile"] = json!("safer");
    let (status, _) = call(app(true), post("/v1/transit", t)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Long after the timetable's days.
    let mut t = trip();
    t["departAt"] = json!("2027-06-01T08:00:00-05:00");
    let (status, v) = call(app(true), post("/v1/transit", t)).await;
    assert_eq!((status, v["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("no_transit")));
}

#[tokio::test]
async fn boards_sources_and_health() {
    let req = Request::get("/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00")
        .body(Body::empty())
        .unwrap();
    let (status, v) = call(app(true), req).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let lines = v["lines"].as_array().unwrap();
    assert!(!lines.is_empty());
    // Trains first.
    let kinds: Vec<&str> = lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert!(kinds.windows(2).all(|w| !(w[0] == "bus" && w[1] == "train")), "{kinds:?}");
    assert!(lines.iter().all(|l| l["departures"].as_array().is_some_and(|d| (1..=2).contains(&d.len()))));
    // The feeds behind the lines are credited, as /v1/transit credits them.
    let credits = v["attribution"].as_array().unwrap();
    assert!(!credits.is_empty(), "{v}");
    assert!(
        credits
            .iter()
            .all(|c| c["feed"].is_string() && c["credit"].is_string() && c.get("updatedAt").is_some())
    );
    // A credit's link (the ledger's licence.link) is there only for a feed with one.
    for c in credits {
        match c["feed"].as_str() {
            Some("synthetic-metro") => assert_eq!(c["url"], "https://example.org/synthetic-metro", "{c}"),
            _ => assert!(c.get("url").is_none(), "{c}"),
        }
    }
    let (status, v) = call(app(true), Request::get("/v1/transit/sources").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let feeds = v["regions"][0]["feeds"].as_array().unwrap();
    assert_eq!(feeds.len(), 2);
    for f in feeds {
        match f["id"].as_str() {
            Some("synthetic-metro") => assert_eq!(f["url"], "https://example.org/synthetic-metro", "{f}"),
            // The synthetic feed's licence page isn't a URL, so no link.
            _ => assert!(f.get("url").is_none(), "{f}"),
        }
    }
    let (_, compact) = call(app(true), Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert!(compact["maps"][0]["transit"]["coverage"].get("rows").is_none());
    let (_, health) = call(app(true), Request::get("/v1/health?coverage=1").body(Body::empty()).unwrap()).await;
    assert!(health["maps"][0]["transit"]["coverage"]["rows"].as_array().is_some_and(|r| !r.is_empty()));
}

#[test]
fn a_timetable_linked_to_another_map_is_refused() {
    let other = sidewinder_build::build(
        sidewinder_build::osm::Extract::read(&fixtures().join("via-ways.osm.pbf"), &std::env::temp_dir()).unwrap(),
        None,
    )
    .unwrap()
    .0;
    assert!(Transit::load(&timetable(), &other).is_err());
}

#[tokio::test]
async fn malformed_unicode_time_is_a_bad_request() {
    for c in ["é", "İ", "🚲", "中"] {
        let mut t = trip();
        t["departAt"] = json!(format!("2026-11-02T06:4{c}-06:00"));
        let (status, _) = call(app(true), post("/v1/transit", t)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

/// Run with --ignored --nocapture for the internal-key comparison.
#[tokio::test]
#[ignore]
async fn internal_transit_latency() {
    let map = Map::new(graph()).with_transit(Transit::load(&timetable(), graph()).unwrap());
    let r = router(Arc::new(App::of(map).with_transit().with_keys(vec!["client-a-timing".into()])));
    let mut samples = Vec::new();
    for i in 0..1010 {
        let mut req = post("/v1/transit", trip());
        req.headers_mut().insert("authorization", "Bearer client-a-timing".parse().unwrap());
        let start = std::time::Instant::now();
        let res = r.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        if i >= 10 {
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "internal transit HTTP fixture: median {:.3} ms, p95 {:.3} ms (1000, after 10 warmups)",
        samples[500], samples[949]
    );
}

#[tokio::test]
async fn public_feed_holdback_covers_trips_boards_sources_and_credits() {
    for held in [vec!["quirks"], vec!["synthetic-metro"], vec!["quirks", "synthetic-metro"]] {
        check_feed_holdback(held, MetaPolicy::Normal).await;
    }
}

#[tokio::test]
async fn plain_timetables_without_clients_field_are_open_for_self_hosting() {
    check_feed_holdback(vec![], MetaPolicy::OmitClients).await;
}

#[tokio::test]
async fn unknown_clients_policy_fails_closed_for_public_keys() {
    check_feed_holdback(vec!["quirks", "synthetic-metro"], MetaPolicy::UnknownClients).await;
}

#[derive(Copy, Clone)]
enum MetaPolicy {
    Normal,
    OmitClients,
    UnknownClients,
}

async fn check_feed_holdback(held: Vec<&str>, policy: MetaPolicy) {
    use sidewinder_server::clients::{Store, hash};
    use sidewinder_transit::ledger::{Clients, Ledger};
    let tag = match policy {
        MetaPolicy::Normal => "normal",
        MetaPolicy::OmitClients => "omit",
        MetaPolicy::UnknownClients => "unknown",
    };
    // Alternate the held feed, then hold both. This checks both default-open
    // feeds and the no-vehicle case over the same (partly shared) stops.
    let dir = std::env::temp_dir().join(format!("feed-holdback-{}-{tag}-{}", std::process::id(), held.join("-")));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ledger = Ledger::read(&fixtures().join("transit/feeds.json")).unwrap();
    for f in &mut ledger.feeds {
        if held.contains(&f.id.as_str()) {
            f.clients = Some(Clients::Internal);
        }
    }
    // Exercise the real ledger reader and builder, not just edited meta.
    let ledger_path = dir.join("feeds.json");
    std::fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    let ledger = Ledger::read(&ledger_path).unwrap();
    let mut tables = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures().join("transit"),
        graph(),
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    for f in tables.meta["feeds"].as_array().unwrap() {
        let restricted = held.contains(&f["id"].as_str().unwrap());
        assert_eq!(f.get("clients"), Some(&if restricted { json!("internal") } else { Value::Null }));
    }
    match policy {
        MetaPolicy::Normal => {}
        MetaPolicy::OmitClients => {
            for f in tables.meta["feeds"].as_array_mut().unwrap() {
                f.as_object_mut().unwrap().remove("clients");
            }
        }
        MetaPolicy::UnknownClients => {
            for f in tables.meta["feeds"].as_array_mut().unwrap() {
                f["clients"] = json!("restricted");
            }
        }
    }
    let path = dir.join("fixture.transit");
    tables.write(&path).unwrap();
    let map = Map::new(graph()).with_transit(Transit::load(&path, graph()).unwrap());
    let mut store = Store::defaults();
    // Internal store keys retain all feeds; non-internal plans are public.
    store.add("partner".into(), "Existing partner".into(), "standard".into()).unwrap();
    store.add_hash("partner", hash("public-store-key")).unwrap();
    store.add("client-a".into(), "Client A".into(), "internal".into()).unwrap();
    store.add_hash("client-a", hash("store-key")).unwrap();
    store.write(&dir.join("clients.json")).unwrap();
    let app = Arc::new(
        App::of(map)
            .with_transit()
            // Four workers, whatever the machine.
            .with_workers(4)
            .with_keys(vec!["client-a-key".into()])
            .with_clients(dir.join("clients.json"))
            .unwrap(),
    );
    // Unauthenticated /v1/health exposes ONLY public-audience transit feeds and
    // coverage, omitting `transit` completely on internal-only regions.
    let loaded = Transit::load(&path, graph()).unwrap();
    let (status, health) = call(app.clone(), Request::get("/v1/health?coverage=1").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    if held.len() == 2 {
        assert!(
            health["maps"][0].get("transit").is_none(),
            "internal-only transit must not leak on unauthenticated health: {health}"
        );
    } else {
        let pub_transit = loaded.health_for(sidewinder_server::clients::Access::Public).unwrap();
        assert_eq!(health["maps"][0]["transit"]["feeds"].as_array().unwrap().len(), 2 - held.len());
        assert_eq!(health["maps"][0]["transit"]["coverage"], pub_transit["coverage"]);
    }
    // Authenticated internal keys still see all feeds and full coverage.
    let mut int_req = Request::get("/v1/health?coverage=1").body(Body::empty()).unwrap();
    int_req.headers_mut().insert("authorization", "Bearer client-a-key".parse().unwrap());
    let (int_status, int_health) = call(app.clone(), int_req).await;
    assert_eq!(int_status, StatusCode::OK);
    assert_eq!(int_health["maps"][0]["transit"]["feeds"].as_array().unwrap().len(), 2);
    assert_eq!(int_health["maps"][0]["transit"]["coverage"], loaded.health()["coverage"]);
    for key in ["client-a-key", "store-key", "public-store-key"] {
        let public = key == "public-store-key";
        let mut req = Request::get("/v1/transit/sources").body(Body::empty()).unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {key}").parse().unwrap());
        let (status, sources) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{sources}");
        let ids: Vec<_> = sources["regions"][0]["feeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), if public { 2 - held.len() } else { 2 });
        for f in &ledger.feeds {
            assert_eq!(ids.contains(&f.id.as_str()), !public || !held.contains(&f.id.as_str()));
        }
        let mut req = post(
            "/v1/transit/last-departure",
            json!({"from":[-90.2436,38.5905],"to":[-90.2440,38.6175],"serviceDay":"2026-11-02"}),
        );
        req.headers_mut().insert("authorization", format!("Bearer {key}").parse().unwrap());
        let (status, last) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{last}");
        for credit in last["attribution"].as_array().unwrap() {
            assert!(!public || !held.contains(&credit["feed"].as_str().unwrap()), "{last}");
        }
        if public && held.len() == 2 {
            assert_eq!(last["status"], "unknown");
        }
        let mut req = Request::get("/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00")
            .body(Body::empty())
            .unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {key}").parse().unwrap());
        let (status, board) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{board}");
        let credits = board["attribution"].as_array().unwrap();
        let board_ids: Vec<_> = credits.iter().map(|f| f["feed"].as_str().unwrap()).collect();
        assert_eq!(board_ids.len(), if public { 2 - held.len() } else { 2 }, "{board}");
        assert!(board_ids.iter().all(|id| !public || !held.contains(id)));
        assert_eq!(board["lines"].as_array().unwrap().is_empty(), public && held.len() == 2);
        if public && held.len() == 2 {
            assert_eq!(board["name"], "", "{board}");
            assert!(credits.is_empty());
        } else {
            assert!(!board["name"].as_str().unwrap().is_empty());
        }
        if public {
            // A board entry must belong to an allowed feed's line, even
            // when a held feed has departures at the same nearby stops.
            let tt = tables.view();
            for line in board["lines"].as_array().unwrap() {
                assert!(
                    tt.lines.iter().any(|l| {
                        !held.contains(&tt.meta["feeds"][l.feed as usize]["id"].as_str().unwrap())
                            && line["name"].as_str() == Some(tt.str(l.name))
                            && line["short"].as_str() == Some(tt.str(l.short))
                    }),
                    "{line}"
                );
            }
        }
        for arriving_by in [false, true] {
            let mut t = trip();
            if arriving_by {
                t.as_object_mut().unwrap().remove("departAt");
                t["arriveBy"] = json!("2026-11-02T09:00:00-06:00");
            }
            let mut req = post("/v1/transit", t);
            req.headers_mut().insert("authorization", format!("Bearer {key}").parse().unwrap());
            let (status, answer) = call(app.clone(), req).await;
            if public && held.len() == 2 {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
                assert_eq!(answer["code"], "no_transit");
                assert!(answer.get("options").is_none());
                assert!(answer.get("attribution").is_none());
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{answer}");
            for option in answer["options"].as_array().unwrap() {
                for leg in option["legs"].as_array().unwrap() {
                    if let Some(trip) = leg["trip"].as_str() {
                        assert!(!public || held.iter().all(|id| !trip.starts_with(&format!("{id}:"))), "{leg}");
                    }
                }
            }
            let answer_credits = answer["attribution"].as_array().unwrap();
            assert_eq!(answer_credits[0]["source"], "osm", "{answer_credits:?}");
            assert!(!answer_credits.iter().any(|c| c["source"] == "copernicus-dem"), "{answer_credits:?}");
            for credit in &answer_credits[1..] {
                assert!(!public || !held.contains(&credit["feed"].as_str().unwrap()), "{credit}");
            }
            let summary = answer["meta"]["transit"]["feeds"].as_array().unwrap();
            assert_eq!(summary.len(), if public { 2 - held.len() } else { 2 });
            assert!(summary.iter().all(|f| !public || !held.contains(&f["id"].as_str().unwrap())));
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fixture_entrance_holdback_changes_no_existing_stop_links() {
    use sidewinder_transit::{
        link,
        tt::{LinkRec, Tables, Timetable},
    };
    let tt = Timetable::load(&timetable()).unwrap();
    let mut t = Tables::from_view(&tt);
    let original = t.clone();
    let entrances = serde_json::from_value(t.meta["linkInputs"]["entrances"].clone()).unwrap();
    let rows: Vec<[u32; 4]> = serde_json::from_value(t.meta["linkInputs"]["stopRules"].clone()).unwrap();
    let rules = rows.into_iter().map(|[a, b, k, m]| ((a, b), (k as u8, m))).collect();
    for f in t.meta["feeds"].as_array_mut().unwrap() {
        if f["id"] == "quirks" {
            f["clients"] = json!("internal");
        }
    }
    link::link(&mut t, graph(), &rules, &entrances).unwrap();
    let key = |l: &LinkRec| (l.edge, l.seg, l.t.to_bits(), l.extra, l.dist);
    let changed = (0..t.stops.len())
        .filter(|&s| key(&t.link_foot[s]) != key(&original.link_foot[s]) || key(&t.link_bike[s]) != key(&original.link_bike[s]))
        .count();
    println!("fixture entrance holdback: {changed}/{} stops changed (foot or bike)", t.stops.len());
    assert_eq!(changed, 0);
}

#[test]
fn feed_client_policy_rejects_unknown_values() {
    use sidewinder_transit::ledger::Ledger;
    let ledger = Ledger::read(&fixtures().join("transit/feeds.json")).unwrap();
    let mut value = serde_json::to_value(&ledger.feeds[0]).unwrap();
    value["clients"] = json!("typo");
    assert!(serde_json::from_value::<sidewinder_transit::ledger::Entry>(value).is_err());
}

#[tokio::test]
async fn last_departure_is_separate_read_only_and_validates_service_day() {
    let body = json!({"from":[-90.2436,38.5905],"to":[-90.2440,38.6175],"serviceDay":"2026-11-02"});
    let (status, v) = call(app(true), post("/v1/transit/last-departure", body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["status"].is_string());
    assert!(v["attribution"].is_array());
    let (status, _) = call(app(false), post("/v1/transit/last-departure", body.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut bad = body;
    bad["serviceDay"] = json!("tomorrow");
    let (status, _) = call(app(true), post("/v1/transit/last-departure", bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn old_timetable_last_departure_is_unknown_and_existing_board_is_identical() {
    let tt = sidewinder_transit::tt::Timetable::load(&timetable()).unwrap();
    let mut old = sidewinder_transit::tt::Tables::from_view(&tt);
    old.provenance.clear();
    let path = std::env::temp_dir().join(format!("last-old-api-{}.transit", std::process::id()));
    old.write(&path).unwrap();
    let old_app = Arc::new(App::of(Map::new(graph()).with_transit(Transit::load(&path, graph()).unwrap())).with_transit());
    let (status, v) = call(
        old_app.clone(),
        post(
            "/v1/transit/last-departure",
            json!({"from":[-90.2436,38.5905],"to":[-90.2440,38.6175],"serviceDay":"2026-11-02"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["status"], "unknown");
    assert_eq!(v["reason"], "missing_service_provenance");
    let board = "/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00";
    let (_, mut a) = call(app(true), Request::get(board).body(Body::empty()).unwrap()).await;
    let (_, mut b) = call(old_app, Request::get(board).body(Body::empty()).unwrap()).await;
    // The time each took is the only thing allowed to differ.
    for v in [&mut a, &mut b] {
        v["meta"].as_object_mut().unwrap().remove("ms");
    }
    assert_eq!(serde_json::to_vec(&a).unwrap(), serde_json::to_vec(&b).unwrap());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn journey_without_share_coverage_returns_plain_transit() {
    let app = app(true);
    sidewinder_core::credit::prepare();
    let osm = sidewinder_core::credit::MAP.as_array().unwrap()[0].clone();
    for arriving in [false, true] {
        let mut body = trip();
        if arriving {
            body.as_object_mut().unwrap().remove("departAt");
            body["arriveBy"] = json!("2026-11-02T08:00:00-06:00");
        }
        let (status, plain) = call(app.clone(), post("/v1/transit", body.clone())).await;
        assert_eq!(status, StatusCode::OK);
        let plain_credits = plain["attribution"].as_array().unwrap();
        assert_eq!(plain_credits[0], osm, "{plain_credits:?}");
        assert_eq!(plain_credits.iter().filter(|c| c["source"] == "osm").count(), 1, "{plain_credits:?}");
        body["modes"] = json!(["transit", "share"]);
        // A journey names one profile per mode.
        let obj = body.as_object_mut().unwrap();
        obj.remove("mode");
        obj.remove("profile");
        body["walk"] = json!({"profile": "chill"});
        let (status, journey) = call(app.clone(), post("/v1/journey", body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{journey}");
        assert_eq!(journey["options"], plain["options"]);
        assert_eq!(journey["attribution"], plain["attribution"]);
        body["bikeSpeed"] = json!(-1);
        let (status, _) = call(app.clone(), post("/v1/journey", body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

fn dem_graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let dem_meta = {
            let mut m = graph().meta();
            m["elevation"] = json!("Copernicus GLO-30");
            Box::leak(serde_json::to_vec(&m).unwrap().into_boxed_slice())
        };
        Box::leak(Box::new(Graph {
            meta: dem_meta,
            ..graph().clone()
        }))
    })
}

#[tokio::test]
async fn journey_fallback_carries_dem_attribution_when_map_has_elevation() {
    sidewinder_core::credit::prepare();
    let expected_base = sidewinder_core::credit::ELEVATION.as_array().unwrap();
    let dem_app = Arc::new(App::of(Map::new(dem_graph()).with_transit(Transit::load(&timetable(), dem_graph()).unwrap())).with_transit());
    let plain_body = trip();
    let (status, plain) = call(dem_app.clone(), post("/v1/transit", plain_body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    let plain_credits = plain["attribution"].as_array().unwrap();
    assert_eq!(&plain_credits[..2], expected_base.as_slice(), "{plain_credits:?}");
    let mut body = plain_body;
    body["modes"] = json!(["transit", "share"]);
    let obj = body.as_object_mut().unwrap();
    obj.remove("mode");
    obj.remove("profile");
    body["walk"] = json!({"profile": "chill"});
    let (status, journey) = call(dem_app, post("/v1/journey", body)).await;
    assert_eq!(status, StatusCode::OK, "{journey}");
    assert_eq!(journey["attribution"], plain["attribution"]);
    let sources: Vec<&str> = journey["attribution"].as_array().unwrap().iter().filter_map(|c| c["source"].as_str()).collect();
    assert!(sources.iter().any(|s| s.starts_with("transit:")), "{sources:?}");
    assert!(sources.contains(&"osm"), "{sources:?}");
    assert!(sources.contains(&"copernicus-dem"), "{sources:?}");
    let unique: std::collections::HashSet<&str> = sources.iter().copied().collect();
    assert_eq!(unique.len(), sources.len(), "duplicate attribution entries: {sources:?}");
}

#[tokio::test]
async fn timetable_only_endpoints_and_empty_answers_never_credit_osm_or_dem() {
    let dem_app = Arc::new(App::of(Map::new(dem_graph()).with_transit(Transit::load(&timetable(), dem_graph()).unwrap())).with_transit());
    // Station board with departures: feed credits only, even on a DEM graph.
    let req = Request::get("/v1/transit/board?at=-90.2436,38.5960&time=2026-11-02T07:00:00-06:00")
        .body(Body::empty())
        .unwrap();
    let (status, board) = call(dem_app.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "{board}");
    let board_credits = board["attribution"].as_array().unwrap();
    assert!(!board_credits.is_empty());
    assert!(
        board_credits
            .iter()
            .all(|c| c["source"].as_str().is_some_and(|s| s.starts_with("transit:")) && c["feed"].is_string()),
        "{board_credits:?}"
    );
    // Station board with no departures: empty attribution, never OSM/DEM.
    let req = Request::get("/v1/transit/board?at=-90.2436,38.5960&time=2027-06-01T07:00:00-05:00")
        .body(Body::empty())
        .unwrap();
    let (status, empty_board) = call(dem_app.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "{empty_board}");
    assert_eq!(empty_board["lines"], json!([]));
    assert_eq!(empty_board["attribution"], json!([]));
    // Last departure: timetable assessment only, never OSM/DEM.
    let (status, last) = call(
        dem_app.clone(),
        post(
            "/v1/transit/last-departure",
            json!({"from":[-90.2436,38.5905],"to":[-90.2440,38.6175],"serviceDay":"2026-11-02"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert!(
        last["attribution"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["source"].as_str().is_some_and(|s| s.starts_with("transit:")) && c["feed"].is_string()),
        "{last}"
    );
    // Plain /v1/transit with no routes found returns 422 no_transit with no attribution.
    let mut no_routes = trip();
    no_routes["departAt"] = json!("2027-06-01T08:00:00-05:00");
    let (status, err) = call(dem_app, post("/v1/transit", no_routes)).await;
    assert_eq!((status, err["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("no_transit")));
    assert!(err.get("attribution").is_none(), "{err}");
}

#[tokio::test]
async fn transit_with_share_and_walk_fallback_deduplicates_base_credits() {
    sidewinder_core::credit::prepare();
    let share_path = std::env::temp_dir().join(format!("tower-grove-share-{}.json", std::process::id()));
    std::fs::write(
        &share_path,
        json!({
            "builtAt": "2026-11-01T00:00:00Z",
            "systems": [{
                "id": "fixture-bike",
                "name": "Fixture Bike",
                "url": "https://example.org/bike",
                "clients": "public",
                "credit": "Fixture Bike Share",
                "licence": {"kind": "CC0-1.0", "checked": "2026-11-01", "by": "test"},
                "fetchedAt": "2026-11-01T00:00:00Z",
                "offers": ["classic", "electric"],
                "unlock": 30,
                "dockTime": 30,
                "docks": [
                    {"id": "d-west", "name": "West Dock", "at": [-90.2625, 38.6062], "capacity": 10, "rental": {}},
                    {"id": "d-grand", "name": "Grand Dock", "at": [-90.2436, 38.6062], "capacity": 10, "rental": {}}
                ]
            }]
        })
        .to_string(),
    )
    .unwrap();
    for (g, has_dem) in [(graph(), false), (dem_graph(), true)] {
        let map = Map::new(g).with_transit(Transit::load(&timetable(), g).unwrap());
        let app = Arc::new(App::of(map).with_transit().with_share(vec![share_path.clone()]).unwrap());
        let body = json!({
            "from": [-90.2625, 38.6062],
            "to": [-90.2440, 38.6175],
            "modes": ["transit", "share"],
            "take": ["train", "bus"],
            "walk": {"profile": "chill"},
            "bike": {"profile": "safer"},
            "options": 3,
            "departAt": "2026-11-02T06:50:00-06:00"
        });
        let (status, journey) = call(app, post("/v1/journey", body)).await;
        assert_eq!(status, StatusCode::OK, "has_dem={has_dem}: {journey}");
        let options = journey["options"].as_array().unwrap();
        assert!(
            options
                .iter()
                .any(|o| o["legs"].as_array().unwrap().iter().any(|l| l["vehicle"]["shared"] == true)),
            "expected a share+transit option: {journey}"
        );
        assert!(
            options
                .iter()
                .any(|o| o["legs"].as_array().unwrap().iter().all(|l| l["vehicle"]["shared"] != true)),
            "expected a plain walk+transit fallback option: {journey}"
        );
        let sources: Vec<&str> = journey["attribution"].as_array().unwrap().iter().filter_map(|c| c["source"].as_str()).collect();
        let unique: std::collections::HashSet<&str> = sources.iter().copied().collect();
        assert_eq!(unique.len(), sources.len(), "duplicate attribution entries (has_dem={has_dem}): {sources:?}");
        assert_eq!(sources[0], "osm", "{sources:?}");
        assert_eq!(sources.contains(&"copernicus-dem"), has_dem, "{sources:?}");
        assert!(sources.contains(&"share:fixture-bike"), "{sources:?}");
        assert!(sources.iter().any(|s| s.starts_with("transit:")), "{sources:?}");
    }
    let _ = std::fs::remove_file(&share_path);
}

#[tokio::test]
async fn transit_board_query_rejection_returns_json_problem() {
    for uri in ["/v1/transit/board", "/v1/transit/board?at=0,0&radius=notanumber"] {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let (status, body) = call(app(true), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], "bad_request", "{uri}: {body}");
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()), "{uri}: {body}");
    }
}
