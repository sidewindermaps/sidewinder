//! The API over HTTP, on a real, small graph: Tower Grove Park and South
//! Grand in St. Louis (tests/fixtures/tower-grove.osm.pbf; OpenStreetMap
//! data, ODbL).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::{App, router};

/// The built-in profiles, by mode.
const BIKE_PROFILES: [&str; 4] = ["safer", "direct", "explore", "scofflaw"];
const WALK_PROFILES: [&str; 3] = ["chill", "direct", "explore"];
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tower::ServiceExt;

use crate::support::tower_grove as graph;

fn app() -> Arc<App> {
    static APP: OnceLock<Arc<App>> = OnceLock::new();
    APP.get_or_init(|| Arc::new(App::new(graph()))).clone()
}

async fn call(req: Request<Body>) -> (StatusCode, Value) {
    call_on(app(), req).await
}

async fn call_on(app: Arc<App>, req: Request<Body>) -> (StatusCode, Value) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let res = router(app).oneshot(req).await.unwrap();
        let status = res.status();
        assert_eq!(res.headers()["content-type"], "application/json");
        let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).expect("a JSON answer"))
    })
    .await
    .expect("the request finishes within ten seconds")
}

async fn post(path: &str, body: &str) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    call(req).await
}

async fn route(body: Value) -> (StatusCode, Value) {
    post("/v1/route", &body.to_string()).await
}

const GRAND_ARSENAL: [f64; 2] = [-90.2432, 38.6036];
const PARK_WEST: [f64; 2] = [-90.2600, 38.6080];
/// Inside Tower Grove Park, between the two.
const PARK_MIDDLE: [f64; 2] = [-90.2530, 38.6060];

#[tokio::test]
async fn local_walk_tuning_preserves_bikes_and_reports_walk_areas() {
    let flags = vec![sidewinder_core::graph::AREA_BUSY | sidewinder_core::graph::AREA_PARK; graph().n_edges()];
    let g = Box::leak(Box::new(Graph {
        edge_area: Box::leak(flags.into_boxed_slice()),
        ..graph().clone()
    }));
    let ordinary = App::new(g);
    let tuned = App::new(g)
        .with_walk_params(&json!({"walk-local": {"park_factor": 3, "cross_busy": 150}}))
        .unwrap();
    for profile in BIKE_PROFILES {
        let body = sidewinder_server::street::read(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "profile": profile})).unwrap();
        let a = ordinary.route(&body).unwrap();
        let b = tuned.route(&body).unwrap();
        assert_eq!(a["geometry"]["coordinates"], b["geometry"]["coordinates"]);
        assert_eq!(a["distance"], b["distance"]);
        assert!(b.get("areas").is_none());
    }
    let body = sidewinder_server::street::read(json!({"waypoints": [GRAND_ARSENAL, PARK_MIDDLE, PARK_WEST], "mode": "walk"})).unwrap();
    let answer = tuned.route(&body).unwrap();
    let distance = answer["distance"].as_f64().unwrap();
    for area in ["busy", "park"] {
        assert!(
            (answer["areas"][area].as_f64().unwrap() - distance).abs() < 1.0,
            "all walked pieces, including partial ends and both legs"
        );
    }
    assert_eq!(answer["areas"]["vibrant"].to_string(), "0.0", "no area reads 0.0, not -0.0");
    assert_eq!(answer["areas"]["lively"], answer["areas"]["vibrant"], "the old name beside the new");
    assert!(sidewinder_server::serve(tuned, "0.0.0.0", 0).await.is_err());
}

#[tokio::test]
async fn answers_a_route_in_its_shape() {
    let modifiers = json!({"newRider": false, "cargo": false, "stepFree": false});
    let (status, r) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "profile": "safer", "modifiers": modifiers})).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    let distance = r["distance"].as_f64().unwrap();
    assert!((1500.0..2600.0).contains(&distance), "{distance} m");
    for key in ["duration", "ascent", "descent", "infra", "crossings"] {
        assert!(r.get(key).is_some(), "no {key}");
    }
    let coords = r["geometry"]["coordinates"].as_array().unwrap();
    assert!(coords.iter().all(|c| c.as_array().unwrap().len() == 3), "[lng, lat, elevation] each");
    let steps = r["steps"].as_array().unwrap();
    for key in ["distance", "duration", "street", "roadClass", "traffic", "maneuver", "text", "from", "to"] {
        assert!(steps[0].get(key).is_some(), "a step has no {key}");
    }
    assert_eq!(steps.last().unwrap()["maneuver"], "arrive", "ends with Arrive");
    // [from, to, roadClass, traffic], and a rough surface only where there is one.
    let classes = r["classes"].as_array().unwrap();
    assert_eq!(classes[0][0], 0);
    assert_eq!(classes.last().unwrap()[1].as_u64().unwrap() as usize, coords.len() - 1);
    assert!(classes.iter().all(|c| (4..=5).contains(&c.as_array().unwrap().len())));
    assert_eq!(r["meta"]["engine"], "sidewinder");
}

#[tokio::test]
async fn every_profile_and_setting_answers() {
    for profile in BIKE_PROFILES {
        for (preferences, modifiers) in [
            (json!({}), json!({})),
            (json!({}), json!({"newRider": true})),
            (json!({}), json!({"cargo": true})),
            (json!({"hills": 0.2}), json!({})),
            (json!({"hills": 5}), json!({})),
            (json!({"alleys": 3.3}), json!({})),
        ] {
            let alleys = preferences.get("alleys").is_some();
            if alleys && profile == "direct" {
                continue;
            }
            let (status, r) =
                route(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "profile": profile, "preferences": preferences, "modifiers": modifiers})).await;
            assert_eq!(status, StatusCode::OK, "{profile} {modifiers}: {r}");
            let distance = r["distance"].as_f64().unwrap();
            assert!((1400.0..5000.0).contains(&distance), "{profile} {modifiers}: {distance} m");
        }
    }
}

#[tokio::test]
async fn preferring_alleys_leaves_direct_and_walks_and_its_absence_alone() {
    let points = json!([GRAND_ARSENAL, PARK_WEST]);
    let answer = |body: Value| async move {
        let (status, mut r) = route(body).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        r.as_object_mut().unwrap().remove("meta");
        r
    };
    for (mode, profile) in [("bike", "safer"), ("bike", "direct"), ("walk", "chill"), ("walk", "explore")] {
        let plain = answer(json!({"waypoints": points, "mode": mode, "profile": profile})).await;
        let off = answer(json!({"waypoints": points, "mode": mode, "profile": profile, "modifiers": {}})).await;
        assert_eq!(plain, off, "{mode} {profile}: false is the default");
    }
}

fn metres(a: &Value, b: [f64; 2]) -> f64 {
    let (dx, dy) = ((a[0].as_f64().unwrap() - b[0]) * 87_000.0, (a[1].as_f64().unwrap() - b[1]) * 111_000.0);
    dx.hypot(dy)
}

#[tokio::test]
async fn stops_on_the_way() {
    let (_, direct) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST]})).await;
    let (status, r) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_MIDDLE, PARK_WEST]})).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    let coords = r["geometry"]["coordinates"].as_array().unwrap();
    let steps = r["steps"].as_array().unwrap();
    // One step marks the stop, where the route passes it: Go and ride mode split trips there.
    let stops: Vec<&Value> = steps.iter().filter(|s| s["maneuver"] == "waypoint").collect();
    assert_eq!(stops.len(), 1, "one waypoint");
    assert_eq!(stops[0]["from"], stops[0]["to"]);
    assert_eq!(stops[0]["text"], "Waypoint 1");
    let at = stops[0]["from"].as_u64().unwrap() as usize;
    assert!(metres(&coords[at], PARK_MIDDLE) < 300.0, "the stop is at {}", coords[at]);
    let last = steps.last().unwrap();
    let end = Some(coords.len() as u64 - 1);
    assert_eq!(
        (last["maneuver"].as_str(), last["from"].as_u64(), last["to"].as_u64()),
        (Some("arrive"), end, end)
    );
    assert!(r["distance"].as_f64().unwrap() >= direct["distance"].as_f64().unwrap() - 1.0);
}

#[tokio::test]
async fn turning_back_at_a_stop_is_a_u_turn() {
    let (status, r) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST, GRAND_ARSENAL]})).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    let steps = r["steps"].as_array().unwrap();
    let stop = steps.iter().position(|s| s["maneuver"] == "waypoint").unwrap();
    let next = &steps[stop + 1];
    assert!(
        ["uTurn", "uTurnLeft", "uTurnRight"].contains(&next["maneuver"].as_str().unwrap()),
        "after the stop: {next}"
    );
    assert!(next["text"].as_str().unwrap().starts_with("Make a U-turn"), "{next}");
}

#[tokio::test]
async fn indexes_count_points_on_the_simplified_line() {
    let (_, r) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_MIDDLE, PARK_WEST]})).await;
    let n = r["geometry"]["coordinates"].as_array().unwrap().len() as u64;
    let idx = |v: &Value| v.as_u64().unwrap();
    for s in r["steps"].as_array().unwrap() {
        assert!(idx(&s["from"]) <= idx(&s["to"]) && idx(&s["to"]) < n, "{s}");
    }
    let mut end = 0;
    for c in r["classes"].as_array().unwrap() {
        assert_eq!(idx(&c[0]), end, "classes run on from each other");
        assert!(idx(&c[1]) > idx(&c[0]));
        end = idx(&c[1]);
    }
    assert_eq!(end, n - 1);
    for i in r["infra"].as_array().unwrap() {
        assert!(idx(&i[0]) < idx(&i[1]) && idx(&i[1]) < n, "{i}");
    }
    for c in r["crossings"].as_array().unwrap() {
        assert!(["cross", "left"].contains(&c["kind"].as_str().unwrap()), "{c}");
        let at = &r["geometry"]["coordinates"][idx(&c["index"]) as usize];
        assert!(
            metres(at, [c["coord"][0].as_f64().unwrap(), c["coord"][1].as_f64().unwrap()]) < 2.0,
            "{c} at {at}"
        );
    }
}

#[tokio::test]
async fn problems_have_the_wire_words_and_statuses() {
    let cases = [
        (json!({"waypoints": [GRAND_ARSENAL]}), 400, "bad_request", "A route needs a start and a finish."),
        (
            json!({"waypoints": vec![GRAND_ARSENAL; 31]}),
            400,
            "bad_request",
            "Routing works with up to 30 points at a time.",
        ),
        (
            json!({"waypoints": [GRAND_ARSENAL, [-90.26, 98.6]]}),
            400,
            "bad_request",
            "A point is off the map.",
        ),
        (
            // No distance cap on routes (0.25.0): a far point is checked against the map.
            json!({"waypoints": [GRAND_ARSENAL, [-94.58, 39.10]]}),
            422,
            "off_map",
            "There's no map there yet.",
        ),
        (
            json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "boat"}),
            400,
            "bad_request",
            "There's no boat mode.",
        ),
        (
            // No distance cap on routes (0.25.0): a far point is checked against the map.
            json!({"waypoints": [GRAND_ARSENAL, [-94.58, 39.10]], "mode": "walk"}),
            422,
            "off_map",
            "There's no map there yet.",
        ),
        (
            json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "profile": "scenic"}),
            400,
            "bad_request",
            "There's no profile called scenic for bikes.",
        ),
        // Twelve kilometres west: outside the fixture's map altogether.
        (
            json!({"waypoints": [GRAND_ARSENAL, [-90.40, 38.60]]}),
            422,
            "off_map",
            "There's no map there yet.",
        ),
        // In a cell the map covers, but kilometres from its streets.
        (
            json!({"waypoints": [GRAND_ARSENAL, [-90.29, 38.69]]}),
            422,
            "not_near",
            "One of those points isn't near a street or path. Try moving it.",
        ),
    ];
    for (body, status, code, message) in cases {
        let (got, r) = route(body.clone()).await;
        let answer = (got.as_u16(), r["code"].as_str().unwrap_or(""), r["message"].as_str().unwrap_or(""));
        assert_eq!(answer, (status, code, message), "{body}");
    }
    let (status, r) = post("/v1/route", "not json").await;
    assert_eq!((status, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")));
    assert!(r["message"].as_str().unwrap().starts_with("Couldn't read that request"), "{r}");
}

#[tokio::test]
async fn detours_to_stops() {
    let (_, trip) = route(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST]})).await;
    let on_route = trip["geometry"]["coordinates"][trip["geometry"]["coordinates"].as_array().unwrap().len() / 2].clone();
    let body = json!({
        "from": GRAND_ARSENAL,
        "to": PARK_WEST,
        "stops": [on_route, [-90.2500, 38.6100], [-90.40, 38.60]],
    });
    let (status, r) = post("/v1/detours", &body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["distance"], trip["distance"].as_f64().unwrap());
    let stops = r["stops"].as_array().unwrap();
    assert_eq!(stops.len(), 3);
    assert!(stops[0]["extraDuration"].as_f64().unwrap() < 5.0, "on the way: {}", stops[0]);
    assert!(stops[1]["extraDistance"].as_f64().unwrap() > 50.0, "a block off: {}", stops[1]);
    assert!(stops[2].is_null(), "off the map");
}

#[tokio::test]
async fn reach_matches_routes_on_the_fixture() {
    let points = [GRAND_ARSENAL, PARK_MIDDLE, PARK_WEST, [-90.2500, 38.6100], [-90.2450, 38.6080]];
    for mode in ["bike", "walk"] {
        for &profile in if mode == "bike" { &BIKE_PROFILES[..] } else { &WALK_PROFILES[..] } {
            let settings = if mode == "bike" {
                json!({"newRider": true, "cargo": true})
            } else {
                json!({"stepFree": true})
            };
            let hills = json!({"hills": if mode == "bike" { 0.2 } else { 0.45 }});
            for (preferences, modifiers) in [(json!({}), json!({})), (hills, settings)] {
                let body = json!({"from": GRAND_ARSENAL, "to": points, "mode": mode, "profile": profile, "preferences": preferences, "modifiers": modifiers});
                let (status, r) = post("/v1/matrix", &body.to_string()).await;
                assert_eq!(status, StatusCode::OK, "{r}");
                assert_eq!(r.as_object().unwrap().len(), 4, "results, attribution, meta and profile");
                assert_eq!(r["results"].as_array().unwrap().len(), points.len());
                assert_eq!(r["meta"]["engine"], "sidewinder");
                assert!(r["meta"]["work"].as_u64().unwrap() > 0);
                for (i, point) in points.iter().enumerate() {
                    let (status, route) = route(
                        json!({"waypoints": [GRAND_ARSENAL, point], "mode": mode, "profile": profile, "preferences": preferences, "modifiers": modifiers}),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{route}");
                    // Tree sums use f32; routes assemble their stretches in
                    // f64. Allow one rounded second and metre, not a detour.
                    for field in ["duration", "distance"] {
                        let actual = r["results"][i][field].as_f64().expect("a reachable point");
                        let expected = route[field].as_f64().unwrap();
                        assert!(
                            (actual - expected).abs() <= 1.0,
                            "{mode}/{profile} {modifiers} point {i}: {field} {actual} vs {expected}"
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn reach_counts_limits_and_null_points() {
    let path = "/v1/matrix";
    for count in [0, 1, 200, 201] {
        let body = json!({"from": GRAND_ARSENAL, "to": vec![PARK_MIDDLE; count]});
        let answer = post(path, &body.to_string()).await;
        if count == 0 || count > 200 {
            problem(answer, 400, "bad_request", "A matrix works with 1 to 200 points at a time.");
        } else {
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
            assert_eq!(answer.1["results"].as_array().unwrap().len(), count);
        }
    }
    let mut body = valid_body(path);
    body["maxDuration"] = json!(-1);
    problem(
        post(path, &body.to_string()).await,
        400,
        "bad_request",
        "maxDuration is a number of seconds, 0 or more.",
    );
    for invalid in ["1e400", "NaN", "Infinity", "-Infinity"] {
        body["maxDuration"] = json!("INVALID");
        problem(
            post(path, &body.to_string().replace("\"INVALID\"", invalid)).await,
            400,
            "bad_request",
            UNREADABLE,
        );
    }
    let default = post(path, &valid_body(path).to_string()).await.1;
    for (seconds, expected) in [(1800.0, &default), (3600.0, &default), (1e300, &default)] {
        body["maxDuration"] = json!(seconds);
        let (status, r) = post(path, &body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["results"], expected["results"]);
        if seconds >= 3600.0 {
            body["maxDuration"] = json!(3600);
            assert_eq!(r["meta"]["work"], post(path, &body.to_string()).await.1["meta"]["work"]);
        }
    }
    body["to"] = json!([GRAND_ARSENAL, PARK_MIDDLE, [-90.40, 38.60], [-90.29, 38.69]]);
    body["maxDuration"] = json!(0);
    let (status, r) = post(path, &body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["results"], json!([{"duration": 0.0, "distance": 0.0}, null, null, null]));
    body["maxDuration"] = json!(1800);
    let (_, r) = post(path, &body.to_string()).await;
    assert!(!r["results"][1].is_null());
    assert!(r["results"][2].is_null() && r["results"][3].is_null());
    let time = r["results"][1]["duration"].as_f64().unwrap();
    for (limit, reached) in [(time - 1.0, false), (time + 1.0, true)] {
        body["maxDuration"] = json!(limit);
        let (_, r) = post(path, &body.to_string()).await;
        assert_eq!(!r["results"][1].is_null(), reached, "{r}");
    }
    body["to"] = json!([[-90.40, 38.60], [-90.29, 38.69]]);
    let (status, r) = post(path, &body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["results"], json!([null, null]));
    assert_eq!(r["meta"]["work"], 0, "nothing snapped, so no tree is needed");
    body["from"] = json!([-90.29, 38.69]);
    problem(
        post(path, &body.to_string()).await,
        422,
        "not_near",
        "One of those points isn't near a street or path. Try moving it.",
    );
    body["from"] = json!(GRAND_ARSENAL);
    body["mode"] = json!("walk");
    body["profile"] = json!("scofflaw");
    problem(
        post(path, &body.to_string()).await,
        400,
        "bad_request",
        "There's no profile called scofflaw for walks.",
    );
}

#[test]
fn reach_rejects_nonfinite_seconds_without_json() {
    for seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut body: sidewinder_server::MatrixBody = sidewinder_server::street::read(valid_body("/v1/matrix")).unwrap();
        body.max_duration = seconds;
        let error = app().matrix(&body).unwrap_err();
        assert_eq!((error.status, error.code), (400, "bad_request"));
    }
}

#[test]
fn reach_snaps_for_the_profile_and_leaves_disconnected_points_null() {
    let mut n = support::Network::new(&[
        [-902500000, 386000000],
        [-902499000, 386000000],
        [-902460000, 386000000],
        [-902459000, 386000000],
        [-902499000, 386030000],
    ]);
    // Each component is large enough for the snapper's island check.
    for _ in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        n.edge(0, 1);
        n.edge(2, 3);
    }
    n.edge(1, 4).way.flags = 0; // Walking access only, over 200 m from a bike street.
    let app = App::new(Box::leak(Box::new(n.build())));
    for mode in ["bike", "walk"] {
        let body: sidewinder_server::MatrixBody = sidewinder_server::street::read(json!({
            "from": [-90.24995, 38.6], "to": [[-90.2499, 38.6029], [-90.24595, 38.6]], "mode": mode
        }))
        .unwrap();
        let r = app.matrix(&body).unwrap();
        assert_eq!(r["results"][0].is_null(), mode == "bike", "{r}");
        assert!(r["results"][1].is_null(), "the street snaps, but has no way from the start: {r}");
    }
}

/// Twice a ring's signed area in degrees: positive anticlockwise.
fn ring_area(ring: &Value) -> f64 {
    let r = ring.as_array().unwrap();
    r.windows(2)
        .map(|w| w[0][0].as_f64().unwrap() * w[1][1].as_f64().unwrap() - w[1][0].as_f64().unwrap() * w[0][1].as_f64().unwrap())
        .sum()
}

/// Whether `p` is inside a MultiPolygon's coordinates (crossings of a ray east).
fn in_area(polygons: &Value, p: [f64; 2]) -> bool {
    polygons.as_array().unwrap().iter().any(|polygon| {
        let mut odd = false;
        for ring in polygon.as_array().unwrap() {
            let r: Vec<[f64; 2]> = ring
                .as_array()
                .unwrap()
                .iter()
                .map(|q| [q[0].as_f64().unwrap(), q[1].as_f64().unwrap()])
                .collect();
            for w in r.windows(2) {
                let (a, b) = (w[0], w[1]);
                if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) {
                    odd = !odd;
                }
            }
        }
        odd
    })
}

/// Each band is a MultiPolygon of closed rings, outer ones anticlockwise and
/// holes clockwise, growing with time, and every street point /v1/reach
/// answers within a band is inside its area.
#[tokio::test]
async fn isochrones_are_valid_areas_that_hold_what_reach_reaches() {
    let g = graph();
    let m = sidewinder_core::cost::Metric::lazy(g, sidewinder_core::cost::Params::builtin("safer", None).unwrap());
    let snapper = sidewinder_core::snap::Snapper::new(g);
    // Street points over the fixture, every 150 m or so.
    let points: Vec<[f64; 2]> = (0..12)
        .flat_map(|i| (0..8).map(move |j| [-90.2650 + f64::from(i) * 0.002, 38.5990 + f64::from(j) * 0.0016]))
        .filter_map(|p| snapper.snap(g, &m, p, 100.0).map(|s| s.point))
        .collect();
    assert!(points.len() > 60);
    for mode in ["bike", "walk"] {
        for &profile in if mode == "bike" { &BIKE_PROFILES[..] } else { &WALK_PROFILES[..] } {
            let bands = [60.0, 180.0, 420.0];
            let body = json!({"from": GRAND_ARSENAL, "mode": mode, "profile": profile, "bands": bands});
            let (status, r) = post("/v1/isochrone", &body.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{r}");
            assert_eq!(r.as_object().unwrap().len(), 5, "bands, complete, attribution, meta, profile");
            assert!(r["complete"].is_boolean());
            assert!(r["meta"]["work"].as_u64().unwrap() > 0);
            let mut sizes = Vec::new();
            for (band, &time) in r["bands"].as_array().unwrap().iter().zip(&bands) {
                assert_eq!(band["duration"].as_f64(), Some(time));
                assert_eq!(band["area"]["type"], "MultiPolygon");
                let polygons = &band["area"]["coordinates"];
                let mut size = 0.0;
                for polygon in polygons.as_array().unwrap() {
                    for (k, ring) in polygon.as_array().unwrap().iter().enumerate() {
                        let r = ring.as_array().unwrap();
                        assert!(r.len() >= 4 && r[0] == r[r.len() - 1], "closed rings");
                        let a = ring_area(ring);
                        assert!(if k == 0 { a > 0.0 } else { a < 0.0 }, "outer anticlockwise, holes clockwise");
                        size += a;
                    }
                }
                sizes.push(size);
                let reach = json!({"from": GRAND_ARSENAL, "to": points, "mode": mode, "profile": profile, "maxDuration": time});
                let (status, reached) = post("/v1/matrix", &reach.to_string()).await;
                assert_eq!(status, StatusCode::OK);
                for (p, row) in points.iter().zip(reached["results"].as_array().unwrap()) {
                    assert!(row.is_null() || in_area(polygons, *p), "{mode}/{profile} {time} s: {p:?} {row} outside");
                }
            }
            assert!(sizes[0] > 0.0 && sizes[0] < sizes[1] && sizes[1] < sizes[2], "{mode}/{profile}: {sizes:?}");
            // Nested: anywhere in a band is in the longer ones, on a 20 m lattice over the fixture.
            let areas: Vec<&Value> = r["bands"].as_array().unwrap().iter().map(|b| &b["area"]["coordinates"]).collect();
            for i in 0..120 {
                for j in 0..80 {
                    let w = [-90.2700 + f64::from(i) * 0.00023, 38.5950 + f64::from(j) * 0.00018];
                    let within: Vec<bool> = areas.iter().map(|a| in_area(a, w)).collect();
                    assert!(within.windows(2).all(|x| !x[0] || x[1]), "{mode}/{profile}: {w:?} {within:?}");
                }
            }
        }
    }
}

#[tokio::test]
async fn isochrones_check_their_bands_and_ask_like_reach() {
    let bad = "Bands are 1 to 3 times in seconds, each more than 0 and at most 3600.";
    for bands in [json!([]), json!([600, 1200, 1800, 2400]), json!([0]), json!([-60]), json!([3601])] {
        let body = json!({"from": GRAND_ARSENAL, "bands": bands});
        problem(post("/v1/isochrone", &body.to_string()).await, 400, "bad_request", bad);
    }
    let (status, r) = post("/v1/isochrone", &json!({"from": GRAND_ARSENAL}).to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let times: Vec<f64> = r["bands"].as_array().unwrap().iter().map(|b| b["duration"].as_f64().unwrap()).collect();
    assert_eq!(times, [600.0, 1200.0, 1800.0], "10, 20 and 30 minutes unless asked");
    let (status, r) = post("/v1/isochrone", &json!({"from": GRAND_ARSENAL, "bands": [1200, 300]}).to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["bands"][0]["duration"], 1200.0, "in the order asked");
    let (_, again) = post("/v1/isochrone", &json!({"from": GRAND_ARSENAL, "bands": [1200, 300]}).to_string()).await;
    assert_eq!(r["bands"], again["bands"], "the same answer every time, for caching");
    problem(
        post("/v1/isochrone", &json!({"from": [-90.40, 38.60]}).to_string()).await,
        422,
        "off_map",
        "There's no map there yet.",
    );
    problem(
        post("/v1/isochrone", &json!({"from": GRAND_ARSENAL, "sides": true}).to_string()).await,
        400,
        "bad_request",
        "Sides is a walking setting.",
    );
    problem(
        call(Request::get("/v1/isochrone").body(Body::empty()).unwrap()).await,
        405,
        "method_not_allowed",
        "Couldn't read that request: use POST for this request.",
    );
    let keyed = Arc::new(App::new(graph()).with_keys(vec!["first-key".into()]));
    let ask = |key: Option<&str>| {
        let mut req = Request::post("/v1/isochrone").header("content-type", "application/json");
        if let Some(key) = key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        req.body(Body::from(json!({"from": GRAND_ARSENAL}).to_string())).unwrap()
    };
    problem(call_on(keyed.clone(), ask(None)).await, 401, "unauthorized", "That needs a key.");
    assert_eq!(call_on(keyed, ask(Some("first-key"))).await.0, StatusCode::OK);
}

#[tokio::test]
async fn health_says_what_map_it_has() {
    let (status, h) = call(Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["ok"], true);
    assert_eq!(h["source"], "https://github.com/sidewindermaps/sidewinder");
    assert!(!h.to_string().contains("car_roads"), "build capability stays internal");
    assert_eq!(
        h["modes"]["bike"]["profiles"].as_array().unwrap()[..4],
        json!(BIKE_PROFILES).as_array().unwrap()[..]
    );
    assert!(h.get("map").is_none() && h.get("profiles").is_none());
    assert!(h["maps"][0].get("stretches").is_none());
    assert_eq!(h["maps"][0]["coverage"]["cell"], 0.1);
    assert!(h["maps"][0]["coverage"].get("rows").is_none(), "coverage rows are opt-in");
    // Grand & Arsenal's cell is covered; Kansas City's isn't.
    let (status, h) = call(Request::get("/v1/health?coverage=1").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let cov = &h["maps"][0]["coverage"];
    assert_eq!(cov["cell"], 0.1);
    let covered = |p: [f64; 2]| {
        let (x, y) = ((p[0] / 0.1).floor() as i64, (p[1] / 0.1).floor() as i64);
        cov["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r[0] == y && r[1].as_i64().unwrap() <= x && x <= r[2].as_i64().unwrap())
    };
    assert!(covered(GRAND_ARSENAL) && covered(PARK_WEST));
    assert!(!covered([-94.58, 39.10]));
}

#[tokio::test]
async fn keys_when_the_server_has_them() {
    let keyed = Arc::new(App::new(graph()).with_keys(vec!["first-key".into(), "second-key".into()]));
    let body = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST]}).to_string();
    let ask = |key: Option<&str>| {
        let mut req = Request::post("/v1/route").header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        req.body(Body::from(body.clone())).unwrap()
    };
    let (status, r) = call_on(keyed.clone(), ask(None)).await;
    let answer = (status, r["code"].as_str(), r["message"].as_str());
    assert_eq!(answer, (StatusCode::UNAUTHORIZED, Some("unauthorized"), Some("That needs a key.")));
    assert_eq!(call_on(keyed.clone(), ask(Some("second-kez"))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call_on(keyed.clone(), ask(Some("second-key"))).await.0, StatusCode::OK);
    let health = Request::get("/v1/health").body(Body::empty()).unwrap();
    assert_eq!(call_on(keyed, health).await.0, StatusCode::OK, "health needs no key");
}

#[tokio::test]
async fn walks_answer_with_named_sidewalks() {
    // The fixture's unnamed paths, named for the streets beside them, as `sidewinder areas` would.
    static WALKS: OnceLock<Arc<App>> = OnceLock::new();
    let app = WALKS
        .get_or_init(|| {
            let g = graph();
            let names = sidewinder_build::map_areas::path_names(g);
            let g = Box::leak(Box::new(Graph {
                path_names: Box::leak(names.into_boxed_slice()),
                ..g.clone()
            }));
            Arc::new(App::new(g))
        })
        .clone();
    for profile in WALK_PROFILES {
        let body = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "walk", "profile": profile, "modifiers": {}});
        let req = Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, r) = call_on(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "{profile}: {r}");
        let km = r["distance"].as_f64().unwrap() / 1000.0;
        assert!((1.4..3.0).contains(&km), "{profile}: {km} km");
        let minutes = r["duration"].as_f64().unwrap() / 60.0;
        assert!(minutes > km * 9.0, "walking pace: {minutes} min for {km} km");
    }
    // On a walk along the fixture's sidewalks, the path steps say whose sidewalk they are.
    let body = json!({"waypoints": [GRAND_ARSENAL, [-90.2432, 38.6080]], "mode": "walk", "profile": "direct"});
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (_, r) = call_on(app, req).await;
    let steps = r["steps"].as_array().unwrap();
    let paths: Vec<&Value> = steps
        .iter()
        .filter(|s| ["footway", "path"].contains(&s["roadClass"].as_str().unwrap_or("")))
        .collect();
    assert!(!paths.is_empty(), "the walk uses sidewalks: {steps:?}");
    assert!(
        paths.iter().any(|s| !s["street"].as_str().unwrap().is_empty() || s.get("crosses").is_some()),
        "{paths:?}"
    );
}

const PATHS: [&str; 3] = ["/v1/route", "/v1/detours", "/v1/matrix"];

fn valid_body(path: &str) -> Value {
    if path == "/v1/route" {
        json!({"waypoints": [GRAND_ARSENAL, PARK_WEST]})
    } else if path == "/v1/matrix" {
        json!({"from": GRAND_ARSENAL, "to": [PARK_MIDDLE]})
    } else {
        json!({"from": GRAND_ARSENAL, "to": PARK_WEST, "stops": [PARK_MIDDLE]})
    }
}

fn problem(answer: (StatusCode, Value), status: u16, code: &str, message: &str) {
    let (got, r) = answer;
    assert_eq!(got.as_u16(), status, "{r}");
    assert_eq!(r.as_object().expect("an error object").len(), 2, "{r}");
    assert_eq!(r["code"], code, "{r}");
    if message.ends_with(": ") {
        assert!(r["message"].as_str().unwrap().starts_with(message), "{r}");
    } else {
        assert_eq!(r["message"], message, "{r}");
    }
}

const UNREADABLE: &str = "Couldn't read that request: ";

#[tokio::test]
async fn rejects_unreadable_bodies_and_missing_fields() {
    for path in PATHS {
        for body in ["", "not json", "{", "[]", "[1, 2]", "\"a string\"", "null", "true", "42", "{}"] {
            problem(post(path, body).await, 400, "bad_request", UNREADABLE);
        }
        let required = if path == "/v1/route" {
            vec!["waypoints"]
        } else if path == "/v1/matrix" {
            vec!["from", "to"]
        } else {
            vec!["from", "to", "stops"]
        };
        for field in required {
            let mut body = valid_body(path);
            body.as_object_mut().unwrap().remove(field);
            problem(post(path, &body.to_string()).await, 400, "bad_request", UNREADABLE);
        }
    }
}

#[tokio::test]
async fn rejects_wrong_field_types() {
    for path in PATHS {
        // The street choice's own words, whatever the field.
        let mut street = vec![
            ("mode", json!(1)),
            ("profile", json!([])),
            ("modifiers", json!("modifiers")),
            ("preferences", json!("x")),
        ];
        for field in ["newRider", "cargo", "stepFree"] {
            street.push(("modifiers", json!({field: "true"})));
            street.push(("modifiers", json!({field: 1})));
        }
        street.push(("preferences", json!({"hills": "1"})));
        for (field, value) in street {
            let mut body = valid_body(path);
            body[field] = value;
            let (status, r) = post(path, &body.to_string()).await;
            assert_eq!((status, r["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")), "{body}: {r}");
        }
        let mut fields = vec![];
        if path == "/v1/route" {
            fields.extend([
                ("waypoints", json!({})),
                ("waypoints", json!(null)),
                ("waypoints", json!([["-90.2", 38.6], PARK_WEST])),
            ]);
        } else if path == "/v1/matrix" {
            fields.extend([
                ("from", json!({})),
                ("from", json!(["-90.2", 38.6])),
                ("to", json!({})),
                ("to", json!(null)),
                ("to", json!([null])),
                ("to", json!([["-90.2", 38.6]])),
                ("maxDuration", json!("1800")),
                ("maxDuration", json!(null)),
            ]);
        } else {
            fields.extend([
                ("from", json!({})),
                ("to", json!(["-90.2", 38.6])),
                ("stops", json!({})),
                ("stops", json!(null)),
                ("stops", json!([null])),
                ("stops", json!([["-90.2", 38.6]])),
                ("maxExtraDuration", json!("360")),
            ]);
        }
        for (field, value) in fields {
            let mut body = valid_body(path);
            body[field] = value;
            problem(post(path, &body.to_string()).await, 400, "bad_request", UNREADABLE);
        }
        let coordinate = match path {
            "/v1/route" => "waypoints",
            "/v1/matrix" => "to",
            _ => "stops",
        };
        let mut body = valid_body(path);
        body[coordinate] = json!([["OVERFLOW", 38.6], PARK_WEST]);
        problem(
            post(path, &body.to_string().replace("\"OVERFLOW\"", "1e400")).await,
            400,
            "bad_request",
            UNREADABLE,
        );
    }
}

#[tokio::test]
async fn unknown_fields_are_refused_and_optional_defaults_accepted() {
    for path in PATHS {
        let (status, r) = post(path, &valid_body(path).to_string()).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        let distance = if path == "/v1/matrix" { &r["results"][0]["distance"] } else { &r["distance"] };
        assert!(distance.as_f64().unwrap() > 0.0);
        for (field, value) in [("futureField", json!({"anything": [null, true, 123]})), ("rider", json!({}))] {
            let mut body = valid_body(path);
            body[field] = value;
            let (status, r) = post(path, &body.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{r}");
            assert!(r["message"].as_str().unwrap().contains(&format!("no field called {field}")), "{r}");
        }
        let mut body = valid_body(path);
        body["modifiers"] = json!({"futureSetting": true});
        assert_eq!(post(path, &body.to_string()).await.0, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn waypoint_counts_and_coordinates_are_checked() {
    for (points, message) in [
        (vec![], "A route needs a start and a finish."),
        (vec![GRAND_ARSENAL], "A route needs a start and a finish."),
        (vec![GRAND_ARSENAL; 31], "Routing works with up to 30 points at a time."),
    ] {
        problem(route(json!({"waypoints": points})).await, 400, "bad_request", message);
    }
    for path in PATHS {
        for point in [json!([]), json!([-90.2]), json!([200, 38.6]), json!([-90.2, 95]), json!([38.6036, -90.2432])] {
            let fields = match path {
                "/v1/route" => vec!["waypoints"],
                "/v1/matrix" => vec!["from"],
                _ => vec!["from", "to"],
            };
            for field in fields {
                let mut body = valid_body(path);
                body[field] = if field == "waypoints" { json!([point, PARK_WEST]) } else { point.clone() };
                problem(post(path, &body.to_string()).await, 400, "bad_request", "A point is off the map.");
            }
            if path == "/v1/matrix" {
                // A point that can't be read is refused, as a route's is.
                let mut body = valid_body(path);
                body["to"] = json!([PARK_MIDDLE, point]);
                problem(post(path, &body.to_string()).await, 400, "bad_request", "A point is off the map.");
            } else if path == "/v1/detours" {
                // A stop that can't be placed has no detour; the others still answer.
                let mut body = valid_body(path);
                body["stops"] = json!([point, PARK_MIDDLE]);
                let (status, r) = post(path, &body.to_string()).await;
                assert_eq!(status, StatusCode::OK, "{r}");
                assert!(r["stops"][0].is_null() && !r["stops"][1].is_null(), "{r}");
            }
        }
        // Only detours keep the 90-mile cap (routes lost theirs in 0.25.0).
        for mode in ["bike", "walk"].into_iter().filter(|_| path == "/v1/detours") {
            let mut body = valid_body(path);
            body["mode"] = json!(mode);
            if path == "/v1/route" {
                body["waypoints"] = json!([GRAND_ARSENAL, [-94.58, 39.10]]);
            } else {
                body["to"] = json!([-94.58, 39.10]);
            }
            let message = if mode == "bike" {
                "That's too far to plan by bike."
            } else {
                "That's too far to plan on foot."
            };
            problem(post(path, &body.to_string()).await, 400, "too_far", message);
        }
    }
}

#[tokio::test]
async fn unknown_settings_are_rejected() {
    for path in PATHS {
        for (field, value, message) in [
            ("mode", json!("boat"), "There's no boat mode."),
            ("profile", json!("scenic"), "There's no profile called scenic for bikes."),
            ("preferences", json!({"hills": "flat"}), "hills is a number from 0.2 to 5."),
            ("preferences", json!({"hills": 1, "flat": 2}), "There's no preference called flat."),
        ] {
            let mut body = valid_body(path);
            body[field] = value;
            problem(post(path, &body.to_string()).await, 400, "bad_request", message);
        }
    }
    problem(
        post("/v1/loop", &json!({"from": GRAND_ARSENAL, "distance": 2000, "mode": "car"}).to_string()).await,
        400,
        "bad_request",
        "There's no car mode for loop.",
    );
}

#[tokio::test]
async fn identical_points_still_answer() {
    for points in [
        vec![GRAND_ARSENAL; 2],
        vec![GRAND_ARSENAL, GRAND_ARSENAL, PARK_WEST],
        vec![GRAND_ARSENAL, PARK_WEST, PARK_WEST],
    ] {
        let (status, r) = route(json!({"waypoints": points})).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["steps"].as_array().unwrap().last().unwrap()["maneuver"], "arrive");
    }
    let (status, r) = route(json!({"waypoints": vec![GRAND_ARSENAL; 30]})).await;
    assert_eq!(status, StatusCode::OK, "30 points are allowed: {r}");
    let mut body = valid_body("/v1/detours");
    body["to"] = json!(GRAND_ARSENAL);
    let (status, r) = post("/v1/detours", &body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{r}");
}

#[tokio::test]
async fn body_size_is_limited() {
    for path in PATHS {
        for size in [1 << 20, (1 << 20) + 1, 10 << 20] {
            // Valid JSON padded with whitespace, so only its size can reject it.
            let mut body = valid_body(path).to_string();
            body.extend(std::iter::repeat_n(' ', size - body.len()));
            let answer = post(path, &body).await;
            if size == 1 << 20 {
                assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
            } else {
                problem(answer, 413, "too_large", "Requests can be up to 1 MB.");
            }
        }
    }
}

#[tokio::test]
async fn content_type_and_method_errors_are_json() {
    for path in PATHS {
        for content_type in [None, Some("text/plain"), Some("application/octet-stream")] {
            let mut req = Request::post(path);
            if let Some(value) = content_type {
                req = req.header("content-type", value);
            }
            problem(
                call(req.body(Body::from(valid_body(path).to_string())).unwrap()).await,
                400,
                "bad_request",
                UNREADABLE,
            );
        }
        for content_type in ["application/json", "application/json; charset=utf-8", "application/geo+json"] {
            let req = Request::post(path)
                .header("content-type", content_type)
                .body(Body::from(valid_body(path).to_string()))
                .unwrap();
            assert_eq!(call(req).await.0, StatusCode::OK);
        }
        problem(
            call(Request::get(path).body(Body::empty()).unwrap()).await,
            405,
            "method_not_allowed",
            "Couldn't read that request: use POST for this request.",
        );
    }
}

#[tokio::test]
async fn keys_cover_all_endpoints_and_malformed_headers() {
    let keyed = Arc::new(App::new(graph()).with_keys(vec!["first-key".into(), "second-key".into()]));
    for path in PATHS {
        for auth in [
            None,
            Some("Bearer wrong"),
            Some("Basic first-key"),
            Some("first-key"),
            Some("Bearer"),
            Some("Bearer "),
            Some("Bearer first-key extra"),
        ] {
            let mut req = Request::post(path).header("content-type", "application/json");
            if let Some(auth) = auth {
                req = req.header("authorization", auth);
            }
            problem(
                call_on(keyed.clone(), req.body(Body::from(valid_body(path).to_string())).unwrap()).await,
                401,
                "unauthorized",
                "That needs a key.",
            );
        }
        let req = Request::post(path)
            .header("content-type", "application/json")
            .header("authorization", "Bearer second-key")
            .body(Body::from(valid_body(path).to_string()))
            .unwrap();
        assert_eq!(call_on(keyed.clone(), req).await.0, StatusCode::OK);
    }
    let req = Request::post("/v1/route")
        .header("authorization", axum::http::HeaderValue::from_bytes(b"Bearer \xff").unwrap())
        .body(Body::empty())
        .unwrap();
    problem(call_on(keyed.clone(), req).await, 401, "unauthorized", "That needs a key.");
    let (status, r) = call_on(
        keyed,
        Request::get("/v1/health").header("authorization", "malformed").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["ok"], true);
}

#[tokio::test]
async fn detour_stop_counts_and_time_limits() {
    let path = "/v1/detours";
    for count in [0, 1, 200, 201] {
        let mut body = valid_body(path);
        body["stops"] = json!(vec![PARK_MIDDLE; count]);
        let answer = post(path, &body.to_string()).await;
        if count > 200 {
            problem(answer, 400, "bad_request", "Detours work with up to 200 stops at a time.");
        } else {
            assert_eq!(answer.0, StatusCode::OK);
            assert_eq!(answer.1["stops"].as_array().unwrap().len(), count);
        }
    }
    for seconds in [-1.0, 0.0, 1e300] {
        let mut body = valid_body(path);
        body["maxExtraDuration"] = json!(seconds);
        let answer = post(path, &body.to_string()).await;
        if seconds < 0.0 {
            problem(answer, 400, "bad_request", "maxExtraDuration is a number of seconds, 0 or more.");
        } else {
            assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
        }
    }
    let mut body = valid_body(path);
    body["maxExtraDuration"] = json!("OVERFLOW");
    problem(
        post(path, &body.to_string().replace("\"OVERFLOW\"", "1e400")).await,
        400,
        "bad_request",
        UNREADABLE,
    );
    body.as_object_mut().unwrap().remove("maxExtraDuration");
    body["stops"] = json!([[-90.40, 38.60]]);
    let (status, r) = post(path, &body.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["stops"], json!([null]));
}

#[tokio::test]
async fn a_handler_panic_is_a_fault_and_releases_its_worker() {
    // A damaged traffic level panics while shaping a route, after the search.
    // Detours don't shape turn instructions, so they can still use this graph.
    let mut ways: Vec<_> = graph().ways_iter().collect();
    for way in &mut ways {
        way.level = u8::MAX;
    }
    let mut damaged_graph = graph().clone();
    damaged_graph.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let damaged = Box::leak(Box::new(damaged_graph));
    let app = Arc::new(App::new(damaged).with_workers(1));
    for _ in 0..2 {
        let req = Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(valid_body("/v1/route").to_string()))
            .unwrap();
        problem(call_on(app.clone(), req).await, 500, "internal", "Couldn't get a route. Try again in a moment.");
        let req = Request::post("/v1/detours")
            .header("content-type", "application/json")
            .body(Body::from(valid_body("/v1/detours").to_string()))
            .unwrap();
        let (status, r) = call_on(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "the sole worker is free again: {r}");
        assert!(r["distance"].as_f64().unwrap() > 0.0);
        let (status, r) = call_on(app.clone(), Request::get("/v1/health").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(r["ok"], true);
    }
}

#[tokio::test]
async fn off_map_trip_ends_are_errors_for_all_endpoints() {
    for path in PATHS {
        let mut body = valid_body(path);
        if path == "/v1/route" {
            body["waypoints"] = json!([GRAND_ARSENAL, [-90.40, 38.60]]);
        } else if path == "/v1/matrix" {
            body["from"] = json!([-90.40, 38.60]);
        } else {
            body["to"] = json!([-90.40, 38.60]);
        }
        problem(post(path, &body.to_string()).await, 422, "off_map", "There's no map there yet.");
    }
}

#[tokio::test]
async fn alleycat_route_detours_and_foot_rejection() {
    let points = json!([GRAND_ARSENAL, PARK_WEST]);
    let (status, mut base) = route(json!({"waypoints": points, "profile": "scofflaw"})).await;
    assert_eq!(status, StatusCode::OK, "{base}");
    assert!(base["liberties"].is_array());
    for entry in base["liberties"].as_array().unwrap() {
        let from = entry["from"].as_u64().unwrap();
        let to = entry["to"].as_u64().unwrap();
        assert!(from < to && to < base["geometry"]["coordinates"].as_array().unwrap().len() as u64);
        assert!(entry["distance"].as_f64().unwrap() > 0.0);
        assert!(entry["street"].is_string());
    }
    let (_, mut settings) = route(json!({"waypoints": points, "profile": "scofflaw", "modifiers": {"cargo": true, "newRider": true}})).await;
    base.as_object_mut().unwrap().remove("meta");
    settings.as_object_mut().unwrap().remove("meta");
    assert_eq!(base, settings);
    for profile in WALK_PROFILES {
        let (_, normal) = route(json!({"waypoints": points, "mode": "walk", "profile": profile})).await;
        assert!(normal.get("liberties").is_none());
    }
    for mode in ["bike", "walk"] {
        let (status, value) = post(
            "/v1/detours",
            &json!({"from": GRAND_ARSENAL, "to": PARK_WEST, "stops": [PARK_MIDDLE], "mode": mode, "profile": "scofflaw"}).to_string(),
        )
        .await;
        assert_eq!(status, if mode == "walk" { StatusCode::BAD_REQUEST } else { StatusCode::OK }, "{value}");
        if mode == "walk" {
            assert_eq!(value["code"], "bad_request");
        }
    }
    let (status, value) = route(json!({"waypoints": points, "mode": "walk", "profile": "scofflaw"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(value["code"], "bad_request");
    assert_eq!(
        app().health()["modes"]["walk"]["profiles"].as_array().unwrap()[..3],
        json!(WALK_PROFILES).as_array().unwrap()[..]
    );
}

use sidewinder_core::test_support as support;

#[test]
fn liberty_ranges_merge_across_stops_and_keep_simplified_indexes() {
    use sidewinder_core::{
        cost::{Metric, Params},
        graph,
        kinds::RoadClass,
        route,
        search::Search,
    };
    // Stretches about 110 m long: liberties under 25 m aren't listed.
    let mut n = support::Network::new(&[[0, 0], [10000, 0], [20000, 0], [30000, 0], [40000, 0], [50000, 0]]);
    for v in 0..5 {
        let s = n.edge(v, v + 1);
        s.shape.insert(1, [v as i32 * 10000 + 5000, 1]); // simplified away
        if v < 2 || v == 3 {
            s.way.flags3 = graph::W3_FOOTWAY;
            s.way.road_class = RoadClass::Footway as u8;
        }
        if v == 4 {
            s.way.flags3 = graph::W3_PRIVATE | graph::W3_WRONG_FWD;
            s.way.road_class = RoadClass::Service as u8;
        }
    }
    let mut g = n.build();
    g.str_offsets = &[0, 0, 6];
    g.str_bytes = b"Beside";
    g.path_names = Box::leak(
        (0..4)
            .map(|edge| graph::PathName {
                edge,
                beside: 1,
                beside_dm: 100,
                crosses: 0,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let m = Metric::lazy(&g, Params::builtin("scofflaw", None).unwrap());
    let snaps = [support::at(&g, 0, 0.2), support::at(&g, 1, 0.5), support::at(&g, 4, 0.8)];
    let legs: Vec<_> = snaps
        .windows(2)
        .map(|w| {
            let f = Search::new(&g).route(&g, &m, &w[0], &w[1]).unwrap();
            route::assemble(&g, &m, &f, &w[0], &w[1])
        })
        .collect();
    let answer = sidewinder_server::shape(&g, &m, &legs, &sidewinder_core::crossings::Index::new(&g));
    let entries = answer["liberties"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "{answer}");
    let foot: Vec<_> = entries.iter().filter(|e| e["kind"] == "footway").collect();
    assert_eq!(foot.len(), 2, "an ordinary stretch separates the two warnings");
    assert!(foot.iter().all(|e| e["street"] == "Beside"));
    let stop = answer["steps"].as_array().unwrap().iter().find(|s| s["maneuver"] == "waypoint").unwrap()["from"]
        .as_u64()
        .unwrap();
    assert!(foot[0]["from"].as_u64().unwrap() < stop && foot[0]["to"].as_u64().unwrap() > stop);
    assert!(answer["geometry"]["coordinates"].as_array().unwrap().len() < legs.iter().map(|r| r.coords.len()).sum::<usize>() - 1);
    let last = answer["geometry"]["coordinates"].as_array().unwrap().len() - 1;
    assert_eq!(entries[3]["to"], last);
    let expected = g.edge_len(0) as f64 * 0.8 + g.edge_len(1) as f64;
    assert!((foot[0]["distance"].as_f64().unwrap() - expected).abs() < 0.1);
    let empty = sidewinder_server::shape(&g, &m, &[], &sidewinder_core::crossings::Index::new(&g));
    assert_eq!(empty["liberties"], json!([]));
}

#[test]
fn junction_start_on_crosswalk_meeting_path_does_not_cross_the_street() {
    use sidewinder_core::{
        cost::{Metric, Params},
        graph,
        kinds::RoadClass,
        route,
        search::Search,
    };
    // Crosswalk (edge 0, ~11 m) meets a short unnamed path (edge 1, ~33 m < 60 m)
    // at junction 1. Starting (or ending) at junction 1 snapped onto edge 0 leaves
    // edge 0 as a zero-length head (or tail) piece that isn't told in the steps.
    let mut n = support::Network::new(&[[0, 0], [1000, 0], [1000, 3000]]);
    {
        let s = n.edge(0, 1);
        s.way.road_class = RoadClass::Footway as u8;
        s.way.flags2 = graph::W2_CROSSING;
        s.way.flags3 = graph::W3_FOOTWAY;
    }
    {
        let s = n.edge(1, 2);
        s.way.road_class = RoadClass::Footway as u8;
        s.way.flags3 = graph::W3_FOOTWAY;
    }
    let mut g = n.build();
    g.str_offsets = &[0, 0, 5];
    g.str_bytes = b"Grand";
    g.path_names = Box::leak(Box::new([graph::PathName {
        edge: 0,
        beside: 0,
        beside_dm: 0,
        crosses: 1,
    }]));
    let m = Metric::lazy(&g, Params::builtin("walk-blank", None).unwrap());
    let crossings = sidewinder_core::crossings::Index::new(&g);

    // Start at junction 1 on the crosswalk's end, walk north along the short path.
    let (src, dst) = (support::at(&g, 0, 1.0), support::at(&g, 1, 1.0));
    let f = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
    let r = route::assemble(&g, &m, &f, &src, &dst);
    assert!(r.pieces.len() == 2 && r.pieces[0].len < 0.01, "expected empty head piece at junction start");
    let answer = sidewinder_server::shape(&g, &m, &[r], &crossings);
    let first = &answer["steps"][0];
    assert!(
        first.get("crosses").is_none(),
        "junction start onto path must not inherit crosswalk's crosses: {first}"
    );

    // Reverse: walk south along the short path and end at junction 1 on the crosswalk's end.
    let f = Search::new(&g).route(&g, &m, &dst, &src).unwrap();
    let r = route::assemble(&g, &m, &f, &dst, &src);
    assert!(r.pieces.len() == 2 && r.pieces[1].len < 0.01, "expected empty tail piece at junction end");
    let answer = sidewinder_server::shape(&g, &m, &[r], &crossings);
    let first = &answer["steps"][0];
    assert!(
        first.get("crosses").is_none(),
        "junction end meeting crosswalk must not inherit crosswalk's crosses: {first}"
    );
}

#[test]
#[ignore = "needs SIDEWINDER_OLD_GRAPH and SIDEWINDER_NEW_GRAPH, including their areas files"]
fn missouri_rebuild_preserves_ordinary_api_answers() {
    let load = |key| {
        let path = std::env::var(key).expect("supply both Missouri graph paths");
        Box::leak(Box::new(sidewinder_core::graph::load(std::path::Path::new(&path)).unwrap()))
    };
    let (old, new) = (App::new(load("SIDEWINDER_OLD_GRAPH")), App::new(load("SIDEWINDER_NEW_GRAPH")));
    let mut changed = Vec::new();
    let mut count = 0;
    for (file, mode) in [("bike_trips", "bike"), ("bike_trips_holdout", "bike"), ("walk_trips", "walk")] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../../bench/{file}.json"));
        let trips: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for (name, points) in trips.as_object().unwrap().iter().filter(|(k, _)| !k.contains(':')) {
            for profile in WALK_PROFILES {
                let body: sidewinder_server::RouteBody =
                    sidewinder_server::street::read(json!({"waypoints": points, "mode": mode, "profile": profile})).unwrap();
                let (mut a, mut b) = (old.route(&body).unwrap(), new.route(&body).unwrap());
                // Search effort and elapsed time change with the larger graph.
                a.as_object_mut().unwrap().remove("meta");
                b.as_object_mut().unwrap().remove("meta");
                if a != b {
                    let keys: Vec<_> = a
                        .as_object()
                        .unwrap()
                        .iter()
                        .filter(|(k, v)| b.get(k) != Some(*v))
                        .map(|(k, _)| k.clone())
                        .collect();
                    changed.push(format!("{file}/{profile}/{name}: {keys:?}"));
                }
                assert!(b.get("liberties").is_none());
                count += 1;
            }
        }
    }
    assert_eq!(count, 150);
    assert!(changed.is_empty(), "{} of {count} changed: {changed:?}", changed.len());
}

// ---------------------------------------------------------------- several maps
// One graph served as two regions' maps, split in Tower Grove Park on a grid
// of 0.005° cells: "west" has the cells up to the park's middle, "east" those
// from the middle on, and each owns its side. The search is the same graph
// either way, so an answer that changes map at a stop must equal one map's.

const CELL: f64 = 0.005;
/// A point's column of cells.
fn column(p: [f64; 2]) -> i32 {
    (p[0] / CELL).floor() as i32
}

fn cells(keep: impl Fn(i32) -> bool) -> sidewinder_server::Coverage {
    let all = sidewinder_server::Coverage::of(graph(), CELL).to_json();
    let rows: Vec<[i32; 3]> = serde_json::from_value(all["rows"].clone()).unwrap();
    let mut kept = Vec::new();
    for [y, a, b] in rows {
        for x in a..=b {
            if keep(x) {
                kept.push([y, x, x]);
            }
        }
    }
    sidewinder_server::Coverage::from_rows(CELL, &kept)
}

/// A second copy of the fixture's graph, so the two maps are as separate as
/// two regions' files.
fn graph_again() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

fn two_maps() -> Arc<App> {
    use sidewinder_server::Map;
    let middle = column(PARK_MIDDLE);
    assert!(column(PARK_WEST) < middle && middle < column(GRAND_ARSENAL));
    let west = Map::new(graph())
        .with_region("west")
        .with_coverage(cells(|x| x <= middle))
        .with_area(cells(|x| x <= middle));
    let east = Map::new(graph_again())
        .with_region("east")
        .with_coverage(cells(|x| x >= middle))
        .with_area(cells(|x| x > middle));
    Arc::new(App::of(west).with_map(east))
}

async fn route_on(app: Arc<App>, body: Value) -> (StatusCode, Value) {
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    call_on(app, req).await
}

/// East of South Grand, so a trip there from the park crosses it.
const EAST_OF_GRAND: [f64; 2] = [-90.2300, 38.6040];

#[tokio::test]
async fn a_trip_changes_map_at_a_stop_and_reads_as_one() {
    assert!(column(EAST_OF_GRAND) > column(PARK_MIDDLE));
    for (mode, profile) in [("bike", "safer"), ("bike", "scofflaw"), ("walk", "direct")] {
        let body = json!({"waypoints": [PARK_WEST, PARK_MIDDLE, EAST_OF_GRAND], "mode": mode, "profile": profile});
        let (s1, mut one) = route_on(app(), body.clone()).await;
        let (s2, mut two) = route_on(two_maps(), body).await;
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK), "{mode} {profile}: {two}");
        let regions = |a: &Value| a["meta"]["maps"].as_array().unwrap().iter().map(|m| m["region"].clone()).collect::<Vec<_>>();
        assert_eq!(
            regions(&two),
            [json!("west"), json!("east")],
            "the first leg on west's map, the second on east's"
        );
        assert_eq!(regions(&one).len(), 1);
        let kinds = |a: &Value| a["crossings"].as_array().unwrap().iter().filter(|c| c["kind"] == "cross").count();
        assert!(kinds(&one) > 0, "{mode} {profile}: a busy street is crossed, so each map's crossings are read");
        for answer in [&mut one, &mut two] {
            answer.as_object_mut().unwrap().remove("meta");
        }
        assert_eq!(one, two, "{mode} {profile}");
    }
}

#[tokio::test]
async fn each_leg_goes_on_the_map_whose_own_area_it_starts_in() {
    let region = |answer: &Value| answer["meta"]["maps"][0]["region"].as_str().unwrap_or_default().to_string();
    // Both ends on both maps, in west's own area: west.
    let (_, r) = route_on(two_maps(), json!({"waypoints": [PARK_MIDDLE, PARK_MIDDLE], "profile": "safer"})).await;
    assert_eq!(region(&r), "west");
    // Only west has the start: west.
    let (_, r) = route_on(two_maps(), json!({"waypoints": [PARK_WEST, PARK_MIDDLE], "profile": "safer"})).await;
    assert_eq!(region(&r), "west");
    // West owns the start but hasn't the end; east owns the end and has the start: east.
    let (_, r) = route_on(two_maps(), json!({"waypoints": [PARK_MIDDLE, GRAND_ARSENAL], "profile": "safer"})).await;
    assert_eq!(region(&r), "east");
    // No map has both ends of a leg: off the map.
    let (status, r) = route_on(two_maps(), json!({"waypoints": [PARK_WEST, GRAND_ARSENAL], "profile": "safer"})).await;
    assert_eq!((status, r["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("off_map")));
}

#[tokio::test]
async fn detours_and_reach_use_one_map() {
    let app = two_maps();
    let detours = json!({"from": PARK_MIDDLE, "to": GRAND_ARSENAL, "stops": [PARK_WEST, PARK_MIDDLE], "profile": "safer"});
    let req = Request::post("/v1/detours")
        .header("content-type", "application/json")
        .body(Body::from(detours.to_string()))
        .unwrap();
    let (status, d) = call_on(app.clone(), req).await;
    assert_eq!(status, StatusCode::OK, "{d}");
    assert_eq!(d["meta"]["maps"][0]["region"], "east");
    assert!(d["stops"][0].is_null(), "east's map hasn't the west of the park");
    assert!(d["stops"][1].is_object());
    let reach = json!({"from": PARK_WEST, "to": [PARK_MIDDLE, GRAND_ARSENAL], "profile": "safer"});
    let req = Request::post("/v1/matrix")
        .header("content-type", "application/json")
        .body(Body::from(reach.to_string()))
        .unwrap();
    let (status, r) = call_on(app, req).await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["meta"]["maps"][0]["region"], "west");
    assert!(r["results"][0].is_object() && r["results"][1].is_null());
}

#[tokio::test]
async fn health_lists_every_map() {
    let (_, compact) = call_on(two_maps(), Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    for m in compact["maps"].as_array().unwrap() {
        assert_eq!(m["coverage"]["cell"], CELL);
        assert!(m["coverage"].get("rows").is_none());
    }
    let (_, h) = call_on(two_maps(), Request::get("/v1/health?coverage=1").body(Body::empty()).unwrap()).await;
    let maps = h["maps"].as_array().unwrap();
    assert_eq!(maps.iter().map(|m| m["region"].as_str().unwrap()).collect::<Vec<_>>(), ["west", "east"]);
    for m in maps {
        assert_eq!(m["coverage"]["cell"], CELL);
        assert!(!m["coverage"]["rows"].as_array().unwrap().is_empty());
        assert!(m.get("builtAt").is_some() && m.get("osmAsOf").is_some());
    }
    assert!(h.get("map").is_none(), "maps is the list (1.0.0)");
    // One map built before regions: north-america.
    let (_, h) = call(Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(h["maps"].as_array().unwrap().len(), 1);
    assert_eq!(h["maps"][0]["region"], "north-america");
}

// The health builder before caching (3e811d5). Keep this independent of the
// production templates so a missing or changed field fails the comparison.
struct LegacyHealthMap {
    g: &'static Graph,
    region: String,
    built_at: Option<String>,
    osm_as_of: Value,
    coverage: sidewinder_server::Coverage,
    pinned_set: Vec<&'static [u8]>,
}

impl LegacyHealthMap {
    fn health(&self) -> Value {
        let meta = self.g.meta();
        json!({
            "source": meta["source"],
            "osmAsOf": meta["osm_as_of"],
            "builtAt": self.built_at,
            "elevation": meta["elevation"],
            "junctions": self.g.n_nodes(),
            "stretches": self.g.n_edges(),
            "coverage": self.coverage.to_json(),
        })
    }
}

/// Health as an internal key gets it (1.0.0): each map's own facts in its
/// `maps` entry, the modes, and each map's long-trip pool.
fn legacy_health(maps: &[LegacyHealthMap]) -> Value {
    json!({
        "ok": true,
        "engine": "sidewinder",
        "version": env!("CARGO_PKG_VERSION"),
        "source": "https://github.com/sidewindermaps/sidewinder",
        "modes": sidewinder_server::profiles::modes(false),
        "hierarchy": maps.iter().map(|m| (m.region.clone(), json!("none"))).collect::<serde_json::Map<_, _>>(),
        "telemetry": {
            "threadRusageSupported": cfg!(target_os = "linux"),
            "pageFaults": {
                "requests": 0,
                "warmRequests": 0,
                "warmUsTotal": 0,
                "coldRequests": 0,
                "coldUsTotal": 0,
                "majfltTotal": 0,
                "majfltMax": 0,
                "minfltTotal": 0,
                "buckets": { "0": 0, "1-10": 0, "11-100": 0, "101-1000": 0, ">1000": 0 },
            },
            "turnTable": {
                "bike": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                "walk": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                "car": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
            },
            "matrixTurnTable": {
                "bike": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                "walk": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                "car": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
            },
        },
        "maps": maps.iter().map(|m| json!({
            "region": m.region,
            "builtAt": m.built_at,
            "osmAsOf": m.osm_as_of,
            "coverage": m.coverage.to_json(),
            "source": m.health()["source"],
            "elevation": m.health()["elevation"],
            "junctions": m.health()["junctions"],
            "stretches": m.health()["stretches"],
            "resident": (!m.pinned_set.is_empty())
                .then(|| (sidewinder_core::sections::resident(&m.pinned_set) * 1000.0).floor() / 1000.0),
            // 0.37.0: which estimate long trips use; these maps have
            // neither landmarks nor a hierarchy, and don't drive.
            "estimate": "calm straight line, direct straight line, wander straight line, alleycat straight line, walk-direct straight line, walk-chill straight line, walk-explore straight line",
        })).collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn cached_health_matches_the_old_builder_with_and_without_rows() {
    use sidewinder_server::{Coverage, Map};
    static SECTION: [u8; 8192] = [23; 8192];
    let with_meta = |g: &'static Graph, meta: Value| -> &'static Graph {
        Box::leak(Box::new(Graph {
            meta: Box::leak(serde_json::to_vec(&meta).unwrap().into_boxed_slice()),
            car_roads: false,
            car_ways: &[],
            car_signs: &[],
            car_exits: &[],
            car_turn_bans: &[],
            car_via_states: &[],
            car_via_turns: &[],
            car_via_back: &[],
            car_via_clones: &[],
            car_ends: &[],
            car_islands: &[],
            rider_ways: &[],
            bike_ends: &[],
            foot_ends: &[],
            rider_end_bits: &[],
            rider_islands: &[],
            ..g.clone()
        }))
    };
    let west = with_meta(
        graph(),
        json!({"source": "west\".osm.pbf", "osm_as_of": "2026-10-10T01:02:03Z", "built_at_unix": 1_792_000_000, "elevation": "west DEM"}),
    );
    let north = with_meta(
        graph_again(),
        json!({"source": "north.osm.pbf", "osm_as_of": "2026-10-11T01:02:03Z", "built_at_unix": 1_792_100_000, "elevation": "north DEM"}),
    );
    // North America is deliberately second. Include disjoint runs, negative
    // coordinates and JSON escapes, and a map with no monitored sections.
    let specs = [
        (west, "west\"\n", vec![[1, -3, -1], [1, 2, 4], [3, 0, 2]], vec![]),
        (north, "north-america", vec![[-2, -4, 0], [0, 1, 3], [0, 5, 9]], vec![SECTION.as_slice()]),
    ];
    let mut oracle_maps = Vec::new();
    let mut app: Option<App> = None;
    for (g, region, rows, sections) in specs {
        let meta = g.meta();
        oracle_maps.push(LegacyHealthMap {
            g,
            region: region.into(),
            built_at: meta["built_at_unix"].as_i64().map(sidewinder_core::graph::iso8601),
            osm_as_of: meta["osm_as_of"].clone(),
            coverage: Coverage::from_rows(0.1, &rows),
            pinned_set: sections.clone(),
        });
        let map = Map::new(g)
            .with_region(region)
            .with_coverage(Coverage::from_rows(0.1, &rows))
            .with_pinned_set(sections);
        app = Some(match app {
            None => App::of(map),
            Some(a) => {
                // A builder used after first use must invalidate its cache.
                a.health();
                a.with_map(map)
            }
        });
    }
    let app = Arc::new(app.unwrap().with_keys(vec!["health-fixture".into()]));
    let expected = legacy_health(&oracle_maps);
    assert_eq!(app.health(), expected);
    let mut compact = expected.clone();
    for map in compact["maps"].as_array_mut().unwrap() {
        map["coverage"].as_object_mut().unwrap().remove("rows");
    }
    for query in [
        "",
        "?coverage=1",
        "?coverage=true",
        "?coverage=FALSE",
        "?coverage=anything",
        "?coverage=",
        "?other=0",
        "?coverage=0",
        "?coverage=false",
    ] {
        let request = Request::get(format!("/v1/health{query}"))
            .header("authorization", "Bearer health-fixture")
            .body(Body::empty())
            .unwrap();
        let (status, mut actual) = call_on(app.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        let mut wanted = if matches!(query, "?coverage=0" | "?coverage=false") {
            compact.clone()
        } else {
            expected.clone()
        };
        for i in 0..oracle_maps.len() {
            let observed = actual["maps"][i]["resident"].take();
            let sampled = wanted["maps"][i]["resident"].take();
            assert_eq!(observed, sampled, "{query}, resident on map {i}");
        }
        assert_eq!(actual, wanted, "{query}");
    }
}

#[test]
fn maps_without_startup_sections_still_serve_identical_answers() {
    let g = graph();
    let dir = std::env::temp_dir().join(format!("sidewinder-old-startup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("with.swmap");
    sidewinder_core::graph::save(g, &path).unwrap();
    let sections = sidewinder_core::sections::read(&path, sidewinder_core::graph::MAGIC).unwrap();
    let mut meta: Value = serde_json::from_slice(sections["meta"]).unwrap();
    meta.as_object_mut().unwrap().remove("crossing_grids");
    let meta_bytes = serde_json::to_vec(&meta).unwrap();
    let old: Vec<_> = sections
        .iter()
        .filter(|(n, _)| !["coverage", "coverage_bbox", "area", "cross_streets", "cross_bridges", "cross_lights"].contains(&n.as_str()))
        .map(|(n, b)| (n.as_str(), if n == "meta" { &meta_bytes[..] } else { *b }))
        .collect();
    let path = dir.join("old.swmap");
    sidewinder_core::sections::write(&path, sidewinder_core::graph::MAGIC, &old).unwrap();
    let old = Box::leak(Box::new(sidewinder_core::graph::load(&path).unwrap()));
    assert!(old.cross_streets.is_empty() && old.coverage.is_empty());
    let old = App::new(old).with_lazy_weights();
    let new = App::new(g).with_lazy_weights();
    assert_eq!(old.health(), new.health());
    for mode in ["bike", "walk"] {
        let body = sidewinder_server::street::read(json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": mode})).unwrap();
        let mut a = old.route(&body).unwrap();
        let mut b = new.route(&body).unwrap();
        a["meta"]["ms"] = Value::Null;
        b["meta"]["ms"] = Value::Null;
        assert_eq!(a, b);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Pin the complete public items independently of the prepared constants:
/// exact array equality checks optional-field omission, order and duplicates.
/// Elevation attribution is emitted only when the map carries elevation data.
#[tokio::test]
async fn map_endpoint_attribution_contract() {
    let osm = json!({
        "source": "osm", "credit": "© OpenStreetMap contributors", "licence": "ODbL-1.0",
        "url": "https://www.openstreetmap.org/copyright",
        "licenceUrl": "https://opendatacommons.org/licenses/odbl/1-0/"
    });
    let copernicus = json!({
        "source": "copernicus-dem", "credit": "Elevation: Copernicus DEM", "licence": "Copernicus-DEM",
        "url": "https://dataspace.copernicus.eu/explore-data/data-collections/copernicus-contributing-missions/collections-description/COP-DEM",
        "notice": "Elevation data produced using Copernicus WorldDEM-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. Elevation data produced using Copernicus WorldDEM™-90 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM-30. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM™-90."
    });
    let dem_meta = {
        let mut m = graph().meta();
        m["elevation"] = json!("Copernicus GLO-30");
        Box::leak(serde_json::to_vec(&m).unwrap().into_boxed_slice())
    };
    let dem_graph: &'static Graph = Box::leak(Box::new(Graph {
        meta: dem_meta,
        ..graph().clone()
    }));
    let dem_app = Arc::new(App::new(dem_graph));
    for (endpoint, body, uses_elevation) in [
        ("route", valid_body("/v1/route"), true),
        ("loop", json!({"from":[-90.2555,38.6075],"distance":2000}), true),
        (
            "sketch",
            json!({"line":[[-90.259,38.6076],[-90.258,38.6077],[-90.256,38.6073],[-90.254,38.6077],[-90.25,38.6076]]}),
            true,
        ),
        ("snap", json!({"point": [-90.2555,38.6075], "maxDistance": 50}), false),
        ("annotate", json!({"line":[[-90.259,38.6076],[-90.25,38.6076]]}), false),
        ("detours", valid_body("/v1/detours"), false),
        ("matrix", valid_body("/v1/matrix"), false),
        ("isochrone", json!({"from": GRAND_ARSENAL, "bands": [300]}), false),
    ] {
        for mode in ["bike", "walk"] {
            let mut body = body.clone();
            body["mode"] = json!(mode);
            // Elevation-free fixture never claims Copernicus DEM attribution.
            let (status, answer) = post(&format!("/v1/{endpoint}"), &body.to_string()).await;
            assert_eq!(status, StatusCode::OK, "flat {endpoint}/{mode}: {answer}");
            assert_eq!(answer["attribution"], json!([osm]), "flat {endpoint}/{mode}");
            // Map built with elevation emits Copernicus DEM on elevation-bearing endpoints only.
            let req = Request::post(format!("/v1/{endpoint}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let (status, answer) = call_on(dem_app.clone(), req).await;
            assert_eq!(status, StatusCode::OK, "dem {endpoint}/{mode}: {answer}");
            let expected = if uses_elevation { json!([osm, copernicus]) } else { json!([osm]) };
            assert_eq!(answer["attribution"], expected, "dem {endpoint}/{mode}");
        }
    }
}

#[test]
fn park_names_opt_in_preserves_default_bytes_on_bikes_and_walks() {
    use sidewinder_core::parks::{Park, Parks};
    let parks = Arc::new(Parks::new(vec![Park {
        name: "Tower Grove Park".into(),
        outer: vec![[-90.258, 38.604], [-90.25, 38.604], [-90.25, 38.61], [-90.258, 38.61], [-90.258, 38.604]],
        holes: vec![],
    }]));
    let named = App::new(Box::leak(Box::new(Graph {
        parks: Some(parks),
        ..graph().clone()
    })));
    let old = App::new(graph());
    let bytes = |mut v: Value| {
        v["meta"].as_object_mut().unwrap().remove("ms");
        serde_json::to_vec(&v).unwrap()
    };
    for mode in ["bike", "walk"] {
        let mut request = json!({"waypoints":[PARK_WEST,PARK_MIDDLE],"mode":mode});
        let baseline = old.route(&sidewinder_server::street::read(request.clone()).unwrap()).unwrap();
        let absent = named.route(&sidewinder_server::street::read(request.clone()).unwrap()).unwrap();
        assert!(absent.get("parks").is_none());
        assert_eq!(bytes(baseline.clone()), bytes(absent));
        request["parkNames"] = json!(false);
        assert_eq!(
            bytes(baseline.clone()),
            bytes(named.route(&sidewinder_server::street::read(request.clone()).unwrap()).unwrap())
        );
        request["parkNames"] = json!(true);
        let answer = named.route(&sidewinder_server::street::read(request.clone()).unwrap()).unwrap();
        assert!(!answer["parks"].as_array().unwrap().is_empty());
        assert_eq!(answer["parks"][0][2], "Tower Grove Park");
        for field in ["distance", "duration", "ascent", "descent"] {
            assert_eq!(answer[field], baseline[field]);
        }
        // Parks add one field, and never a null for a field this answer lacks.
        let keys = |value: &serde_json::Value| -> Vec<String> { value.as_object().unwrap().keys().filter(|key| *key != "parks").cloned().collect() };
        assert_eq!(keys(&answer), keys(&baseline));
        let mut answer = old.route(&sidewinder_server::street::read(request).unwrap()).unwrap();
        assert_eq!(answer.as_object_mut().unwrap().remove("parks"), Some(json!([])));
        assert_eq!(bytes(answer), bytes(baseline));
    }
}

#[test]
fn area_sidecars_with_and_without_parks_load_without_rebuilding_graph() {
    use sidewinder_core::{graph, parks::Park};
    let dir = std::env::temp_dir().join(format!("park-sidecars-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.swmap");
    graph::save(graph(), &path).unwrap();
    assert!(graph::load(&path).unwrap().parks.is_none());
    let flags = vec![0; graph().n_edges()];
    graph::save_areas(&path, &flags, &[], &json!({})).unwrap();
    assert!(graph::load(&path).unwrap().parks.is_none());
    let park = Park {
        name: "Park".into(),
        outer: vec![[0.0, 0.0], [0.01, 0.0], [0.01, 0.01], [0.0, 0.01], [0.0, 0.0]],
        holes: vec![],
    };
    graph::save_areas_with_parks(&path, &flags, &[], &json!({}), &[park]).unwrap();
    let loaded = graph::load(&path).unwrap();
    assert_eq!(loaded.parks.as_ref().unwrap().spans(&[[0.001, 0.001], [0.009, 0.009]]).len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// v4 area sidecars carry sights and reject damaged sections cleanly.
#[test]
fn areas_files_with_and_without_sights_load() {
    use sidewinder_core::{graph, sections};
    let dir = std::env::temp_dir().join(format!("sight-sidecars-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.swmap");
    graph::save(graph(), &path).unwrap();
    let n = graph().n_edges();
    let without_sights = vec![graph::AREA_PARK; n];
    graph::save_areas(&path, &without_sights, &[], &json!({"parks": 1})).unwrap();
    let g = graph::load(&path).unwrap();
    assert!(g.sights.is_empty());
    assert!((0..n).all(|e| g.area(e) == graph::AREA_PARK && graph::sight_grade(g.area(e)) == 0));
    let grade = graph::grade_of_score(8.0);
    let flags = vec![graph::AREA_VIBRANT | grade << graph::AREA_SIGHT_SHIFT; n];
    let sights = [graph::Sight::new(-90.25, 38.6, 8.0, "art"), graph::Sight::new(-90.24, 38.61, 4.5, "odd")];
    graph::save_areas_with_sights(&path, &flags, &[], &json!({}), &[], &sights).unwrap();
    let g = graph::load(&path).unwrap();
    assert_eq!(g.sights, &sights[..]);
    assert_eq!((g.sights[0].score(), g.sights[0].kind_name(), g.sights[1].kind_name()), (8.0, "art", "odd"));
    assert!((0..n).all(|e| g.area(e) & graph::AREA_VIBRANT != 0 && graph::sight_grade(g.area(e)) == grade));
    let secs = sections::read(&graph::areas_path(&path), graph::AREAS_MAGIC).unwrap();
    let meta: serde_json::Value = serde_json::from_slice(secs["meta"]).unwrap();
    assert_eq!(meta["format"], graph::AREAS_FORMAT);
    // A damaged sights section is rejected without panicking.
    let meta_bytes = serde_json::to_vec(&json!({"format": graph::AREAS_FORMAT})).unwrap();
    sections::write(
        &graph::areas_path(&path),
        graph::AREAS_MAGIC,
        &[("graph_id", &g.graph_id), ("meta", &meta_bytes), ("edge_area", &flags), ("sights", &[1u8; 13])],
    )
    .unwrap();
    let mut g2 = graph::load(&path).unwrap();
    assert!(g2.try_load_areas(&graph::areas_path(&path)).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Pass-by points over HTTP: by bike and on foot, a
/// point in the park passed with no step for it; a waypoint object's
/// unknown field refused, as any request's is.
#[tokio::test]
async fn pass_by_points_over_http() {
    let pass = json!({"point": PARK_MIDDLE, "pass": true, "within": 60, "maxExtraDuration": 900, "id": "middle"});
    for (path, body) in [
        (
            "/v1/route",
            json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "bike", "profile": "safer"}),
        ),
        (
            "/v1/route",
            json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "walk", "profile": "chill"}),
        ),
        (
            "/v1/route",
            json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "bike", "profile": "explore"}),
        ),
        (
            "/v1/route",
            json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "walk", "profile": "direct"}),
        ),
    ] {
        let (status, answer) = post(path, &body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{path} {answer}");
        let p = &answer["passes"][0];
        assert_eq!(
            (&p["waypoint"], &p["id"], &p["passed"]),
            (&json!(1), &json!("middle"), &json!(true)),
            "{path} {p}"
        );
        assert!(p["off"].as_f64().unwrap() <= 60.0 && p["extraDuration"].as_f64().is_some(), "{p}");
        assert!(
            answer["steps"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| !s["text"].as_str().unwrap().contains("Waypoint"))
        );
    }
    for path in ["/v1/route"] {
        let body = json!({"waypoints": [GRAND_ARSENAL, {"point": PARK_MIDDLE, "pass": true, "radius": 40}, PARK_WEST]});
        let (status, answer) = post(path, &body.to_string()).await;
        assert_eq!((status, &answer["code"]), (StatusCode::BAD_REQUEST, &json!("bad_request")), "{answer}");
        assert!(answer["message"].as_str().unwrap().contains("unknown field `radius`"), "{answer}");
    }
}

fn decode_polyline(encoded: &str, precision: u8) -> Vec<[f64; 2]> {
    let scale = if precision == 6 { 1_000_000.0 } else { 100_000.0 };
    let bytes = encoded.as_bytes();
    let mut i = 0;
    let (mut lat, mut lon) = (0_i64, 0_i64);
    let mut pts = Vec::new();
    while i < bytes.len() {
        let mut next = || -> i64 {
            let (mut res, mut shift) = (0_u64, 0_u32);
            loop {
                let b = (bytes[i] - 63) as u64;
                i += 1;
                res |= (b & 0x1f) << shift;
                shift += 5;
                if b < 0x20 {
                    break;
                }
            }
            if res & 1 != 0 { !((res >> 1) as i64) } else { (res >> 1) as i64 }
        };
        lat += next();
        lon += next();
        pts.push([lon as f64 / scale, lat as f64 / scale]);
    }
    pts
}

#[tokio::test]
async fn route_default_http_matches_explicit_defaults_and_app_route() {
    let app = Arc::new(App::new(graph()));
    for (mode, profile) in [("bike", "safer"), ("bike", "direct"), ("bike", "scofflaw"), ("walk", "chill")] {
        let omitted = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": mode, "profile": profile});
        let explicit = json!({
            "waypoints": [GRAND_ARSENAL, PARK_WEST],
            "mode": mode,
            "profile": profile,
            "geometry": "geojson",
            "steps": true,
            "classes": true,
            "infra": true,
            "crossings": true
        });
        let (s1, mut a) = call_on(
            app.clone(),
            Request::post("/v1/route")
                .header("content-type", "application/json")
                .body(Body::from(omitted.to_string()))
                .unwrap(),
        )
        .await;
        let (s2, mut b) = call_on(
            app.clone(),
            Request::post("/v1/route")
                .header("content-type", "application/json")
                .body(Body::from(explicit.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));
        let mut direct = app.route(&sidewinder_server::street::read(omitted).unwrap()).unwrap();
        a["meta"]["ms"] = json!(0);
        b["meta"]["ms"] = json!(0);
        direct["meta"]["ms"] = json!(0);
        assert_eq!(a, b, "{mode}/{profile}: explicit defaults must equal omitted defaults");
        assert!(a.as_object_mut().unwrap().remove("profile").is_some());
        assert_eq!(a, direct, "{mode}/{profile}: HTTP zero-DOM bytes must match App::route");
    }
}

#[tokio::test]
async fn route_polyline_and_polyline6_match_geojson_points() {
    let base = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "profile": "safer"});
    let (s, geo) = post("/v1/route", &base.to_string()).await;
    assert_eq!(s, StatusCode::OK);
    let coords = geo["geometry"]["coordinates"].as_array().unwrap();

    for (fmt, prec, tol) in [("polyline", 5u8, 1e-5), ("polyline6", 6u8, 1e-5)] {
        let mut req = base.clone();
        req["geometry"] = json!(fmt);
        let (status, ans) = post("/v1/route", &req.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{fmt}: {ans}");
        let encoded = ans["geometry"].as_str().expect("polyline string");
        let decoded = decode_polyline(encoded, prec);
        assert_eq!(decoded.len(), coords.len(), "{fmt}: point count");
        for (idx, (dec, gj)) in decoded.iter().zip(coords.iter()).enumerate() {
            let (gx, gy) = (gj[0].as_f64().unwrap(), gj[1].as_f64().unwrap());
            if prec == 5 {
                assert!((dec[0] - gx).abs() < 1e-9 && (dec[1] - gy).abs() < 1e-9, "p5 [{idx}]: {dec:?} vs [{gx}, {gy}]");
            } else {
                assert!((dec[0] - gx).abs() <= tol && (dec[1] - gy).abs() <= tol, "p6 [{idx}]: {dec:?} vs [{gx}, {gy}]");
            }
        }
        if prec == 6 {
            // Prove polyline6 quantized directly from raw coordinates, not round5.
            let has_sixth_decimal = decoded
                .iter()
                .any(|p| ((p[0] * 1e6).round() as i64 % 10 != 0) || ((p[1] * 1e6).round() as i64 % 10 != 0));
            assert!(has_sixth_decimal, "polyline6 must preserve 6th decimal precision");
        }
        // All non-geometry fields stay identical.
        for key in [
            "distance",
            "duration",
            "ascent",
            "descent",
            "steps",
            "classes",
            "infra",
            "crossings",
            "attribution",
            "profile",
        ] {
            assert_eq!(ans[key], geo[key], "{fmt} field {key}");
        }
    }
}

#[tokio::test]
async fn route_opt_out_flags_omit_sections_and_preserve_remaining_fields() {
    let base = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "profile": "safer"});
    let (_, full) = post("/v1/route", &base.to_string()).await;

    // Individual opt-outs omit exactly that key and keep the other three.
    for opt in ["steps", "classes", "infra", "crossings"] {
        let mut req = base.clone();
        req[opt] = json!(false);
        let (status, ans) = post("/v1/route", &req.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{opt}: {ans}");
        assert!(ans.get(opt).is_none(), "{opt} must be omitted");
        for other in ["steps", "classes", "infra", "crossings"] {
            if other != opt {
                assert!(ans.get(other).is_some(), "{other} must remain when {opt}=false");
            }
        }
        for core in ["distance", "duration", "ascent", "descent"] {
            assert_eq!(ans[core], full[core], "{opt}=false changed {core}");
        }
    }

    // classes: false + steps: true must still populate steps[].roadClass and steps[].traffic identically.
    let mut no_classes = base.clone();
    no_classes["classes"] = json!(false);
    let (status, ans) = post("/v1/route", &no_classes.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ans.get("classes").is_none());
    let full_steps = full["steps"].as_array().unwrap();
    let got_steps = ans["steps"].as_array().unwrap();
    assert_eq!(got_steps.len(), full_steps.len());
    for (g, f) in got_steps.iter().zip(full_steps.iter()) {
        for field in ["distance", "duration", "street", "roadClass", "traffic", "maneuver", "text"] {
            assert_eq!(g[field], f[field], "step {field} must match with classes: false");
        }
    }

    // Conventional slim request: polyline + all four false.
    let slim = json!({
        "waypoints": [GRAND_ARSENAL, PARK_WEST],
        "mode": "bike",
        "profile": "safer",
        "geometry": "polyline",
        "steps": false,
        "classes": false,
        "infra": false,
        "crossings": false
    });
    let (status, ans) = post("/v1/route", &slim.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{ans}");
    assert!(ans["geometry"].is_string());
    assert!(decode_polyline(ans["geometry"].as_str().unwrap(), 5).len() >= 2);
    for omitted in ["steps", "classes", "infra", "crossings"] {
        assert!(ans.get(omitted).is_none(), "slim must omit {omitted}");
    }
    for kept in ["distance", "duration", "ascent", "descent"] {
        assert_eq!(ans[kept], full[kept], "slim changed {kept}");
    }

    // Scofflaw liberties stay present even with slim options.
    let scofflaw_slim = json!({
        "waypoints": [GRAND_ARSENAL, PARK_WEST],
        "mode": "bike",
        "profile": "scofflaw",
        "geometry": "polyline",
        "steps": false,
        "classes": false,
        "infra": false,
        "crossings": false
    });
    let (status, ans) = post("/v1/route", &scofflaw_slim.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{ans}");
    assert!(ans["liberties"].is_array());
}

#[tokio::test]
async fn route_new_options_validation_errors() {
    let base = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "profile": "safer"});
    for bad in [
        json!({"geometry": "wkt"}),
        json!({"geometry": "Geojson"}),
        json!({"geometry": null}),
        json!({"geometry": 5}),
        json!({"geometry": true}),
        json!({"steps": null}),
        json!({"steps": 2}),
        json!({"steps": "false"}),
        json!({"classes": null}),
        json!({"classes": 0}),
        json!({"infra": null}),
        json!({"infra": "no"}),
        json!({"crossings": null}),
        json!({"crossings": 2}),
    ] {
        let mut req = base.clone();
        req.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
        let (status, ans) = post("/v1/route", &req.to_string()).await;
        assert_eq!((status, ans["code"].as_str()), (StatusCode::BAD_REQUEST, Some("bad_request")), "{bad}: {ans}");
    }

    // Dependent option conflicts.
    let mut ramp_conflict = base.clone();
    ramp_conflict["crossings"] = json!(false);
    ramp_conflict["rampCrossings"] = json!(true);
    let (status, ans) = post("/v1/route", &ramp_conflict.to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(ans["code"], "bad_request");
    assert_eq!(ans["message"], "rampCrossings requires crossings: true.");

    let mut cues_conflict = base.clone();
    cues_conflict["steps"] = json!(false);
    cues_conflict["cues"] = json!(["ordinal"]);
    let (status, ans) = post("/v1/route", &cues_conflict.to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(ans["code"], "bad_request");
    assert_eq!(ans["message"], "cues requires steps: true.");

    // Non-conflicting explicit false/empty values are accepted.
    let mut ok = base.clone();
    ok["steps"] = json!(false);
    ok["cues"] = json!([]);
    ok["crossings"] = json!(false);
    ok["rampCrossings"] = json!(false);
    let (status, ans) = post("/v1/route", &ok.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{ans}");

    // Numeric top-level `steps` and `crossings` on /v1/route give a helpful preference hint.
    for (field, val) in [("steps", json!(0.5)), ("crossings", json!(2))] {
        let mut req = base.clone();
        req[field] = val;
        let (status, ans) = post("/v1/route", &req.to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(ans["code"], "bad_request");
        let msg = ans["message"].as_str().unwrap();
        assert!(msg.contains("is true or false"), "{field}: {msg}");
        assert!(msg.contains("put it in preferences"), "{field}: {msg}");
    }

    // On other endpoints (e.g. /v1/loop), top-level `crossings` still reports the preference hint.
    let (status, ans) = post("/v1/loop", &json!({"from": PARK_MIDDLE, "distance": 2000, "crossings": 2}).to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(ans["message"].as_str().unwrap().contains("crossings is a preference"), "{ans}");
}

#[tokio::test]
async fn route_polyline_works_with_park_names_cues_and_pass_by() {
    use sidewinder_core::parks::{Park, Parks};
    let parks = Arc::new(Parks::new(vec![Park {
        name: "Tower Grove Park".into(),
        outer: vec![[-90.258, 38.604], [-90.25, 38.604], [-90.25, 38.61], [-90.258, 38.61], [-90.258, 38.604]],
        holes: vec![],
    }]));
    let named = Arc::new(App::new(Box::leak(Box::new(Graph {
        parks: Some(parks),
        ..graph().clone()
    }))));

    // geometry: "polyline" + parkNames: true
    let req_geo = json!({"waypoints": [PARK_WEST, PARK_MIDDLE], "mode": "bike", "parkNames": true});
    let req_poly = json!({"waypoints": [PARK_WEST, PARK_MIDDLE], "mode": "bike", "parkNames": true, "geometry": "polyline"});
    let req_poly6 = json!({"waypoints": [PARK_WEST, PARK_MIDDLE], "mode": "bike", "parkNames": true, "geometry": "polyline6", "crossings": false});
    let (sg, geo) = call_on(
        named.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(req_geo.to_string()))
            .unwrap(),
    )
    .await;
    let (sp, poly) = call_on(
        named.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(req_poly.to_string()))
            .unwrap(),
    )
    .await;
    let (sp6, poly6) = call_on(
        named.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(req_poly6.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!((sg, sp, sp6), (StatusCode::OK, StatusCode::OK, StatusCode::OK));
    assert_eq!(poly["parks"], geo["parks"]);
    assert!(!poly["parks"].as_array().unwrap().is_empty());
    let dec = decode_polyline(poly["geometry"].as_str().unwrap(), 5);
    assert_eq!(dec.len(), geo["geometry"]["coordinates"].as_array().unwrap().len());
    let dec6 = decode_polyline(poly6["geometry"].as_str().unwrap(), 6);
    assert!(!poly6["parks"].as_array().unwrap().is_empty());
    for span in poly6["parks"].as_array().unwrap() {
        let a = span[0].as_u64().unwrap() as usize;
        let b = span[1].as_u64().unwrap() as usize;
        assert!(a <= b && b < dec6.len());
    }

    // geometry: "polyline6" + cues: ["ordinal"]
    let req_cues_geo = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "cues": ["ordinal"]});
    let req_cues_p6 = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "cues": ["ordinal"], "geometry": "polyline6"});
    let (_, cg) = post("/v1/route", &req_cues_geo.to_string()).await;
    let (s, cp6) = post("/v1/route", &req_cues_p6.to_string()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(cp6["steps"], cg["steps"]);

    // geometry: "polyline" + pass_by waypoint
    let pass = json!({"point": PARK_MIDDLE, "pass": true, "within": 60, "maxExtraDuration": 900, "id": "middle"});
    let req_pb_geo = json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "bike", "profile": "safer"});
    let req_pb_poly = json!({"waypoints": [GRAND_ARSENAL, pass, PARK_WEST], "mode": "bike", "profile": "safer", "geometry": "polyline"});
    let (_, pbg) = post("/v1/route", &req_pb_geo.to_string()).await;
    let (s, pbp) = post("/v1/route", &req_pb_poly.to_string()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pbp["passes"], pbg["passes"]);
    let dec_pb = decode_polyline(pbp["geometry"].as_str().unwrap(), 5);
    assert!((pbp["passes"][0]["index"].as_u64().unwrap() as usize) < dec_pb.len());

    // geometry: "polyline" + passPlaces + parkNames: true (with and without crossings)
    let dir = std::env::temp_dir().join(format!("sidewinder-api-pass-places-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let places_path = dir.join("places.geojson");
    let fc = json!({
        "type": "FeatureCollection",
        "region": "fixture",
        "builtAt": "2026-11-19T00:00:00Z",
        "features": [{
            "type": "Feature",
            "geometry": {"type": "Point", "coordinates": PARK_MIDDLE},
            "properties": {"id": "pavilion", "name": "Music Stand", "category": "sight", "tags": ["sight"], "quality": 8, "sightseeing": 8}
        }]
    });
    std::fs::write(&places_path, fc.to_string()).unwrap();
    let list = Arc::new(sidewinder_server::place_list::PlaceList::load(&places_path).unwrap());
    let with_places = Arc::new(
        App::new(Box::leak(Box::new(Graph {
            parks: Some(Arc::new(Parks::new(vec![Park {
                name: "Tower Grove Park".into(),
                outer: vec![[-90.258, 38.604], [-90.25, 38.604], [-90.25, 38.61], [-90.258, 38.61], [-90.258, 38.604]],
                holes: vec![],
            }]))),
            ..graph().clone()
        })))
        .with_place_source(list),
    );
    let pp_geo = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "parkNames": true, "passPlaces": {"within": 80}});
    let pp_poly = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "parkNames": true, "passPlaces": {"within": 80}, "geometry": "polyline"});
    let pp_poly_nc = json!({"waypoints": [GRAND_ARSENAL, PARK_WEST], "mode": "bike", "parkNames": true, "passPlaces": {"within": 80}, "geometry": "polyline", "crossings": false});
    let (s1, gpp) = call_on(
        with_places.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(pp_geo.to_string()))
            .unwrap(),
    )
    .await;
    let (s2, ppp) = call_on(
        with_places.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(pp_poly.to_string()))
            .unwrap(),
    )
    .await;
    let (s3, ppp_nc) = call_on(
        with_places.clone(),
        Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(pp_poly_nc.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!((s1, s2, s3), (StatusCode::OK, StatusCode::OK, StatusCode::OK));
    assert_eq!(ppp["passPlaces"], gpp["passPlaces"]);
    assert_eq!(ppp["parks"], gpp["parks"]);
    assert!(!ppp["passPlaces"]["places"].as_array().unwrap().is_empty());
    let dec_pp = decode_polyline(ppp["geometry"].as_str().unwrap(), 5);
    let idx = ppp["passPlaces"]["places"][0]["index"].as_u64().unwrap() as usize;
    assert!(idx < dec_pp.len());
    assert!(ppp_nc.get("crossings").is_none());
    assert!(!ppp_nc["passPlaces"]["places"].as_array().unwrap().is_empty());
    assert!(!ppp_nc["parks"].as_array().unwrap().is_empty());
    let dec_nc = decode_polyline(ppp_nc["geometry"].as_str().unwrap(), 5);
    assert!((ppp_nc["passPlaces"]["places"][0]["index"].as_u64().unwrap() as usize) < dec_nc.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn route_car_mode_supports_polyline_and_opt_outs() {
    let base = json!({"waypoints": [GRAND_ARSENAL, [-90.2432, 38.6005]], "mode": "car"});
    let (s, geo) = post("/v1/route", &base.to_string()).await;
    assert_eq!(s, StatusCode::OK, "{geo}");
    let coords = geo["geometry"]["coordinates"].as_array().unwrap();

    // Car with polyline preserves all default fields and exact points.
    let mut poly_req = base.clone();
    poly_req["geometry"] = json!("polyline");
    let (s, poly) = post("/v1/route", &poly_req.to_string()).await;
    assert_eq!(s, StatusCode::OK, "{poly}");
    let dec = decode_polyline(poly["geometry"].as_str().unwrap(), 5);
    assert_eq!(dec.len(), coords.len());
    assert_eq!(poly["steps"], geo["steps"]);
    assert_eq!(poly["infra"], json!([]));
    assert_eq!(poly["crossings"], json!([]));

    // Car slim: polyline6 + all four opt-outs.
    let slim = json!({
        "waypoints": [GRAND_ARSENAL, [-90.2432, 38.6005]],
        "mode": "car",
        "geometry": "polyline6",
        "steps": false,
        "classes": false,
        "infra": false,
        "crossings": false
    });
    let (s, ans) = post("/v1/route", &slim.to_string()).await;
    assert_eq!(s, StatusCode::OK, "{ans}");
    assert!(ans["geometry"].is_string());
    assert!(decode_polyline(ans["geometry"].as_str().unwrap(), 6).len() >= 2);
    for omitted in ["steps", "classes", "infra", "crossings"] {
        assert!(ans.get(omitted).is_none(), "car slim must omit {omitted}");
    }
    for kept in ["distance", "duration", "ascent", "descent"] {
        assert_eq!(ans[kept], geo[kept], "car slim changed {kept}");
    }
}

#[tokio::test]
async fn route_http_escapes_backslash_in_encoded_polyline() {
    // Delta -15 at 1e5 (-0.00015 deg = -1500 in 1e-7 graph units) encodes to
    // zigzag 29 -> 29 + 63 = 92 = ASCII '\\'. Attach a 200-edge chain so the
    // component meets `MIN_NETWORK_EDGES` for normal snapping.
    let mut net = sidewinder_core::test_support::Network::new(&[[-902_500_000, 386_000_000], [-902_501_500, 385_998_500]]);
    net.edge(0, 1);
    let mut prev = 0_u32;
    for k in 1..=200 {
        let next = net.nodes.len() as u32;
        net.nodes.push([-902_500_000 + k * 1_000, 386_000_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    let g = Box::leak(Box::new(net.build()));
    let app = Arc::new(App::new(g));
    let body = json!({
        "waypoints": [[-90.25, 38.6], [-90.25015, 38.59985]],
        "mode": "bike",
        "geometry": "polyline",
        "steps": false,
        "classes": false,
        "infra": false,
        "crossings": false
    });
    let req = Request::post("/v1/route")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let raw = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let raw_str = std::str::from_utf8(&raw).unwrap();
    assert!(raw_str.contains("\\\\"), "HTTP JSON must escape backslash: {raw_str}");
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    let encoded = parsed["geometry"].as_str().unwrap();
    assert!(encoded.contains('\\'), "decoded JSON string must contain raw backslash: {encoded:?}");
    let pts = decode_polyline(encoded, 5);
    assert_eq!(pts, vec![[-90.25, 38.6], [-90.25015, 38.59985]]);
}
