//! Stops given by `ref` (docs/API.md, "Stops given by ref"): a route to and
//! from ids a ref source looks up, on the Tower Grove routing fixture
//! (tests/fixtures/tower-grove.osm.pbf, OSM ODbL), with the places file of
//! `tests/place_list.rs` and a made-up source naming a street.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Map, Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::family::{Capability, Endpoint, Family, LookedUp, Lookup, Mount, Named, Problem, QueueKind, RefSource, StreetTest};
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::{App, router};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const FROM: [f64; 2] = [-90.2432, 38.6036];
const TO: [f64; 2] = [-90.2600, 38.6080];
/// In Tower Grove Park, about 100 m in from South Grand Boulevard: the
/// park's paths are nearer than the boulevard.
const IN_THE_PARK: [f64; 2] = [-90.2418 - 0.00115, 38.6050];

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

fn list() -> Arc<PlaceList> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/place-list.geojson");
    Arc::new(PlaceList::load(&path).expect("the fixture loads"))
}

/// A source with one address on South Grand Boulevard, set back in the
/// park, and one of each refusal; it counts the lookups made of it.
#[derive(Default)]
struct Made {
    lookups: AtomicUsize,
}

fn made(id: &str) -> Lookup {
    let named = |street: Option<&'static str>| {
        Lookup::Found(Named {
            kind: "address".into(),
            name: "1 Park Lane".into(),
            label: "1 Park Lane, St. Louis".into(),
            point: IN_THE_PARK,
            street: street.map(|s| Box::new(move |n: &str| n == s) as StreetTest),
        })
    };
    match id {
        "on-grand" => named(Some("South Grand Boulevard")),
        "anywhere" => named(None),
        "gone" => Lookup::Gone,
        "a-postcode" => Lookup::NotAStop("postcode".into()),
        _ => Lookup::Unknown,
    }
}

impl RefSource for Made {
    fn uses(&self, _id: &str) -> Option<Capability> {
        None
    }

    fn look_up(&self, ids: &[&str]) -> Result<LookedUp, Problem> {
        self.lookups.fetch_add(ids.len(), Ordering::SeqCst);
        if ids.contains(&"busy") {
            return Err(Problem::new(503, "busy", "Busy."));
        }
        if ids.contains(&"busy-timeout") {
            return Err(Problem::new(503, "busy", "Lookup timed out.").with_reason(Problem::REASON_TIMEOUT));
        }
        if ids.contains(&"unavailable") {
            return Err(Problem::new(503, "unavailable", "No index loaded."));
        }
        let mut meta = Map::new();
        meta.insert("made".into(), json!([{"builtAt": "2026-11-23T00:00:00Z"}]));
        meta.insert("madeVersion".into(), json!("1"));
        Ok(LookedUp {
            found: ids.iter().map(|id| made(id)).collect(),
            meta,
            credits: vec![json!({"source": "made", "credit": "Made up", "licence": "CC0-1.0"})],
        })
    }
}

fn with_list() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| {
        let list = list();
        Arc::new(App::new(graph()).with_place_source(list.clone()).with_ref_source(list))
    })
    .clone()
}

fn with_made() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| Arc::new(App::new(graph()).with_ref_source(Arc::new(Made::default()))))
        .clone()
}

fn bare() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| Arc::new(App::new(graph()))).clone()
}

async fn post_bytes(app: Arc<App>, body: &Value) -> (StatusCode, Vec<u8>) {
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app).oneshot(req).await.unwrap();
    let status = res.status();
    (status, to_bytes(res.into_body(), 64 << 20).await.unwrap().to_vec())
}

async fn post(app: Arc<App>, body: Value) -> (StatusCode, Value) {
    let (s, bytes) = post_bytes(app, &body).await;
    (s, serde_json::from_slice(&bytes).expect("a JSON answer"))
}

/// The answer without its time.
fn steady(mut v: Value) -> Value {
    v["meta"].as_object_mut().unwrap().remove("ms");
    v
}

fn last(v: &Value) -> [f64; 2] {
    let c = v["geometry"]["coordinates"].as_array().unwrap().last().unwrap();
    [c[0].as_f64().unwrap(), c[1].as_f64().unwrap()]
}

fn first(v: &Value) -> [f64; 2] {
    let c = &v["geometry"]["coordinates"][0];
    [c[0].as_f64().unwrap(), c[1].as_f64().unwrap()]
}

fn near(a: [f64; 2], b: &Value) -> bool {
    (a[0] - b[0].as_f64().unwrap()).abs() < 1e-5 && (a[1] - b[1].as_f64().unwrap()).abs() < 1e-5
}

#[tokio::test]
async fn a_route_to_a_ref_ends_where_a_trip_to_it_does_and_says_so() {
    for mode in ["walk", "bike"] {
        let (s, v) = post(with_list(), json!({"waypoints": [FROM, {"ref": "statue-off-the-way"}], "mode": mode})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let r = &v["refs"][0];
        assert_eq!(v["refs"].as_array().unwrap().len(), 1);
        assert_eq!(
            (
                r["waypoint"].clone(),
                r["ref"].clone(),
                r["type"].clone(),
                r["name"].clone(),
                r["label"].clone(),
                r["point"].clone()
            ),
            (
                json!(1),
                json!("statue-off-the-way"),
                json!("place"),
                json!("Statue Off The Way"),
                json!("Statue Off The Way"),
                json!([-90.25291, 38.60585])
            ),
        );
        let access = &r["access"];
        assert!(access["distance"].as_f64().unwrap() < 500.0, "{r}");
        assert!(near(last(&v), &access["point"]), "{mode}: ends at {:?}, not {}", last(&v), access["point"]);
        // The same route as to its point: only the ref's parts differ.
        let (s, plain) = post(with_list(), json!({"waypoints": [FROM, access["point"]], "mode": mode})).await;
        assert_eq!(s, StatusCode::OK);
        for k in ["geometry", "steps", "distance", "duration", "profile"] {
            assert_eq!(v[k], plain[k], "{mode} {k}");
        }
        // The file read, and its credit.
        assert_eq!(v["meta"]["places"], json!([{"region": "tower-grove", "builtAt": "2026-11-17T00:00:00Z"}]));
        assert!(
            v["attribution"].as_array().unwrap().iter().any(|c| c["source"] == "made-up"),
            "{}",
            v["attribution"]
        );
        assert!(plain.get("refs").is_none() && plain["meta"].get("places").is_none());
    }
}

#[tokio::test]
async fn refs_start_and_stop_a_route_too() {
    let (s, v) = post(
        with_list(),
        json!({"waypoints": [{"ref": "statue-on-the-way"}, {"ref": "a-chain-café", "pass": false}, TO], "mode": "walk"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let refs = v["refs"].as_array().unwrap();
    assert_eq!(refs.iter().map(|r| r["waypoint"].as_u64().unwrap()).collect::<Vec<_>>(), [0, 1]);
    assert!(near(first(&v), &refs[0]["access"]["point"]), "{:?} {}", first(&v), refs[0]);
    // The middle stop is a stop: a "Waypoint" step there.
    assert!(v["steps"].as_array().unwrap().iter().any(|s| s["text"] == "Waypoint 1"));
    // One file, listed once.
    assert_eq!(v["meta"]["places"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_ref_on_a_street_ends_on_that_street() {
    for mode in ["walk", "bike"] {
        let (s, on) = post(with_made(), json!({"waypoints": [FROM, {"ref": "on-grand"}], "mode": mode})).await;
        assert_eq!(s, StatusCode::OK, "{on}");
        let (s, any) = post(with_made(), json!({"waypoints": [FROM, {"ref": "anywhere"}], "mode": mode})).await;
        assert_eq!(s, StatusCode::OK, "{any}");
        let (a, b) = (&on["refs"][0]["access"], &any["refs"][0]["access"]);
        assert_eq!(a["street"], "South Grand Boulevard", "{mode}");
        assert_ne!(b["street"], "South Grand Boulevard", "{mode}");
        assert!(a["distance"].as_f64() > b["distance"].as_f64(), "{a} {b}");
        assert!(near(last(&on), &a["point"]) && near(last(&any), &b["point"]), "{mode}");
        // What the source read is in meta, its lists joined, and its credit.
        assert_eq!(on["meta"]["made"], json!([{"builtAt": "2026-11-23T00:00:00Z"}]));
        assert_eq!(on["meta"]["madeVersion"], "1");
        assert!(on["attribution"].as_array().unwrap().iter().any(|c| c["source"] == "made"));
    }
    // The route's own model: a custom profile ends on the street too.
    let (s, v) = post(
        with_made(),
        json!({"waypoints": [FROM, {"ref": "on-grand"}], "mode": "bike", "profile": "blank", "preferences": {"busy": 0.3}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["refs"][0]["access"]["street"], "South Grand Boulevard");
}

#[tokio::test]
async fn refs_that_name_nothing_or_no_stop_are_refused_each_its_way() {
    let refused = |code: &str, message: &str| json!({"code": code, "message": message});
    let to = |id: &str| json!({"waypoints": [FROM, {"ref": id}]});
    let cases = [
        (
            with_list(),
            to("no-such-place"),
            422,
            refused("unknown_ref", "There's nothing with waypoint 1's ref: look it up again."),
        ),
        (
            with_made(),
            to("gone"),
            422,
            refused("unknown_ref", "What waypoint 1's ref named has gone: look it up again."),
        ),
        (
            with_made(),
            to("a-postcode"),
            422,
            refused("no_trip_end", "Waypoint 1's ref is a postcode, not somewhere a trip ends: send a point in it."),
        ),
        (with_made(), to("busy"), 503, json!({"code": "busy", "reason": "lookup", "message": "Busy."})),
        (
            with_made(),
            to("busy-timeout"),
            503,
            json!({"code": "busy", "reason": "lookup", "message": "Lookup timed out."}),
        ),
        (with_made(), to("unavailable"), 503, refused("unavailable", "No index loaded.")),
        (
            bare(),
            to("statue-on-the-way"),
            400,
            refused("bad_request", "This server can't look up a stop's ref: send the stop's point."),
        ),
    ];
    for (app, body, status, want) in cases {
        let (s, v) = post(app, body.clone()).await;
        assert_eq!((s.as_u16(), v), (status, want), "{body}");
    }
    // Read strictly: a ref alone, of 1 to 128 characters, on a stop.
    let long = "x".repeat(129);
    for (w, why) in [
        (json!({"ref": ""}), "ref is an id of 1 to 128 characters."),
        (json!({"ref": long}), "ref is an id of 1 to 128 characters."),
        (json!({"ref": 7}), "ref is an id of 1 to 128 characters."),
        (
            json!({"ref": "statue-on-the-way", "point": TO}),
            "a stop given by ref takes nothing else: send its point or its ref, not both.",
        ),
        (
            json!({"ref": "statue-on-the-way", "pass": true}),
            "ref is for stops: a pass-by point is passed at its point.",
        ),
        (json!({"ref": "statue-on-the-way", "pass": 1}), "pass is true or false."),
    ] {
        let (s, v) = post(with_list(), json!({"waypoints": [FROM, w, TO]})).await;
        assert_eq!(
            (s, v["message"].clone()),
            (StatusCode::BAD_REQUEST, json!(format!("Couldn't read that request: {why}"))),
            "{w}"
        );
    }
}

/// A request of too many points, or too few, is refused as ever, and looks
/// nothing up; one it plans looks each ref up once.
#[tokio::test]
async fn a_request_of_the_wrong_size_looks_nothing_up() {
    let source = Arc::new(Made::default());
    let app = Arc::new(App::new(graph()).with_ref_source(source.clone()));
    let refs = |n: usize| json!({"waypoints": vec![json!({"ref": "anywhere"}); n]});
    for (n, why) in [
        (1, "A route needs a start and a finish."),
        (31, "Routing works with up to 30 points at a time."),
        (3000, "Routing works with up to 30 points at a time."),
    ] {
        let (s, v) = post(app.clone(), refs(n)).await;
        assert_eq!((s, v["message"].clone()), (StatusCode::BAD_REQUEST, json!(why)), "{n}");
    }
    assert_eq!(source.lookups.load(Ordering::SeqCst), 0);
    let (s, v) = post(app, json!({"waypoints": [FROM, {"ref": "anywhere"}, {"ref": "on-grand"}]})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(source.lookups.load(Ordering::SeqCst), 2);
    assert_eq!(v["meta"]["made"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn requests_without_a_ref_answer_byte_for_byte_as_without_a_source() {
    let cases = [
        json!({"waypoints": [FROM, TO], "mode": "walk"}),
        json!({"waypoints": [FROM, {"point": [-90.2493, 38.6047], "pass": true}, TO], "mode": "bike"}),
        json!({"waypoints": [FROM, {"point": TO, "pass": false}], "mode": "bike", "profile": "explore"}),
        // Errors too, serde's words and all.
        json!({"waypoints": [FROM, {"point": TO, "colour": "red"}]}),
        json!({"waypoints": [FROM, {"pass": false}]}),
        json!({"waypoints": [FROM, {"point": "here"}]}),
        json!({"waypoints": [FROM, {"place": "garden"}]}),
    ];
    for body in cases {
        let (s1, with) = post_bytes(with_made(), &body).await;
        let (s2, without) = post_bytes(bare(), &body).await;
        assert_eq!(s1, s2, "{body}");
        if s1 == StatusCode::OK {
            let (a, b): (Value, Value) = (serde_json::from_slice(&with).unwrap(), serde_json::from_slice(&without).unwrap());
            assert_eq!(steady(a.clone()), steady(b), "{body}");
            // Bytes too, but for the time: put the other's back.
            let mut a2 = a;
            a2["meta"]["ms"] = serde_json::from_slice::<Value>(&without).unwrap()["meta"]["ms"].clone();
            assert_eq!(serde_json::to_vec(&a2).unwrap(), without, "{body}");
        } else {
            assert_eq!(with, without, "{body}");
        }
    }
    // An old error reads as it did: the fields a waypoint object takes don't name ref.
    let (_, v) = post(bare(), json!({"waypoints": [FROM, {"point": TO, "colour": "red"}]})).await;
    assert!(!v["message"].as_str().unwrap().contains("ref"), "{v}");
}

#[tokio::test]
async fn busy_reason_tells_a_ref_lookup_from_a_full_queue() {
    struct ExtFamily;
    impl Family for ExtFamily {
        fn mount(self: Arc<Self>, m: &mut Mount) {
            m.queue("ext", 1, QueueKind::Search, || Problem::new(503, "busy", "Extension is busy."));
            m.route(
                Endpoint::new("/v1/ext", "ext"),
                axum::routing::post(|| async { sidewinder_server::family::answer(Ok(json!({"ok": true}))) }),
            );
        }
    }

    let source = Arc::new(Made::default());
    let app = Arc::new(App::new(graph()).with_workers(1).with_ref_source(source.clone()).mount(Arc::new(ExtFamily)));

    // 1. Routing admission queue full: reason is "queue", and no ref lookup runs.
    let q = app.admission().queue(sidewinder_server::admission::ROUTING);
    let full = q.clone().acquire_many_owned(q.available_permits() as u32).await.unwrap();
    let (s, v) = post(app.clone(), json!({"waypoints": [FROM, {"ref": "on-grand"}]})).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        v,
        json!({"code": "busy", "reason": "queue", "message": "Routing is busy right now. Try again in a minute."})
    );
    assert_eq!(source.lookups.load(Ordering::SeqCst), 0);
    drop(full);

    // 2. Routing queue open, ref lookup busy: reason is "lookup".
    let (s, v) = post(app.clone(), json!({"waypoints": [FROM, {"ref": "busy"}]})).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v, json!({"code": "busy", "reason": "lookup", "message": "Busy."}));
    assert_eq!(source.lookups.load(Ordering::SeqCst), 1);

    // 3. Mounted family admission queue full: reason defaults to "queue".
    let ext_q = app.admission().queue("ext");
    let ext_full = ext_q.clone().acquire_many_owned(ext_q.available_permits() as u32).await.unwrap();
    let req = Request::post("/v1/ext")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body, json!({"code": "busy", "reason": "queue", "message": "Extension is busy."}));
    drop(ext_full);
}
