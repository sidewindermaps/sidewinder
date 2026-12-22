//! Car admission, keyless local driving, errors and health visibility through
//! the production HTTP router.

use crate::support::{Temp, tower_grove};
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use serde_json::{Value, json};
use sidewinder_core::graph::Graph;
use sidewinder_server::admission::{Keys, Presented, Who};
use sidewinder_server::gates::Capability;
use sidewinder_server::{App, clients, router};
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2432, 38.6036];
const B: [f64; 2] = [-90.2432, 38.6005];

async fn post(app: &Arc<App>, endpoint: &str, key: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = Request::post(format!("/v1/{endpoint}")).header("content-type", "application/json");
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn health(app: &Arc<App>, query: &str, key: Option<&str>) -> Value {
    let mut req = Request::get(format!("/v1/health{query}"));
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app.clone()).oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn app(temp: &Temp) -> Arc<App> {
    let mut store = clients::Store::defaults();
    store.plans.insert(
        "driver".into(),
        clients::Plan {
            internal: false,
            driving: true,
            ..clients::Plan::internal()
        },
    );
    for plan in ["internal", "trial", "driver"] {
        store.add(plan.into(), plan.into(), plan.into()).unwrap();
        store.add_hash(plan, clients::hash(plan)).unwrap();
    }
    store.write(&temp.store()).unwrap();
    Arc::new(App::new(tower_grove()).with_clients(temp.store()).unwrap())
}

fn expected_car_mode() -> Value {
    let all = json!([
        "motorways",
        "trunks",
        "primary",
        "secondary",
        "tertiary",
        "residential",
        "service",
        "tolls",
        "ferries",
        "turns",
        "detour",
    ]);
    let basic = json!([
        "motorways",
        "trunks",
        "primary",
        "secondary",
        "tertiary",
        "residential",
        "service",
        "tolls",
        "ferries",
    ]);
    let fewer_turns = json!([
        "motorways",
        "trunks",
        "primary",
        "secondary",
        "tertiary",
        "residential",
        "service",
        "tolls",
        "ferries",
        "turns",
    ]);
    json!({
        "profiles": ["fastest", "no-highways", "fewer-turns", "blank"],
        "preferences": all,
        "takes": {
            "fastest": basic,
            "no-highways": basic,
            "fewer-turns": fewer_turns,
            "blank": all,
        },
        "renamed": {},
    })
}

#[tokio::test]
async fn keyless_local_server_serves_car_route_snap_and_health() {
    let app = Arc::new(App::new(tower_grove()));
    let (status, route) = post(&app, "route", None, json!({"mode": "car", "waypoints": [A, B]})).await;
    assert_eq!(status, 200, "{route}");
    assert!(route["distance"].as_f64().unwrap() > 0.0);
    let on_street = json!([route["geometry"]["coordinates"][0][0], route["geometry"]["coordinates"][0][1]]);
    let (status, snapped) = post(&app, "snap", None, json!({"mode": "car", "point": on_street, "maxDistance": 50})).await;
    assert_eq!(status, 200, "{snapped}");
    let h = health(&app, "", None).await;
    assert_eq!(h["modes"]["car"], expected_car_mode());
    // Without car ways on the map, car stays absent from health.
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..tower_grove().clone()
    }));
    let no_car_app = Arc::new(App::new(no_car));
    assert!(health(&no_car_app, "", None).await["modes"].get("car").is_none());
}

#[tokio::test]
async fn car_admission_defaults_snapping_and_three_leg_rounding() {
    let temp = Temp::new("car");
    let app = app(&temp);
    let body = json!({"mode":"car", "waypoints":[A,B,A,B]});
    let (status, error) = post(&app, "route", Some("trial"), body.clone()).await;
    assert_eq!(status, 400);
    assert_eq!(error, json!({"code":"bad_request", "message":"There's no car mode."}));
    let (status, snap_error) = post(&app, "snap", Some("trial"), json!({"mode":"car", "point":A, "maxDistance":50})).await;
    assert_eq!(status, 400);
    assert_eq!(snap_error, error);
    for key in ["internal", "driver"] {
        let (status, answer) = post(&app, "route", Some(key), body.clone()).await;
        assert_eq!(status, 200, "{answer}");
        let steps = answer["steps"].as_array().unwrap();
        assert_eq!(steps.iter().map(|s| s["duration"].as_i64().unwrap()).sum::<i64>(), answer["duration"]);
        assert_eq!(answer["infra"], json!([]));
        assert_eq!(answer["crossings"], json!([]));
        // Drives accept false wrong-mode modifiers and driving modifiers, and refuse true bike/walk modifiers.
        for modifiers in [
            json!({}),
            json!({"cargo": false, "newRider": false, "stepFree": false, "avoidTolls": false, "avoidFerries": false}),
        ] {
            let mut request = body.clone();
            request["profile"] = json!("fastest");
            request["modifiers"] = modifiers;
            let (status, mut other) = post(&app, "route", Some(key), request).await;
            assert_eq!(status, 200, "{other}");
            let mut expected = answer.clone();
            for v in [&mut other, &mut expected] {
                v.as_object_mut().unwrap().remove("meta");
                v.as_object_mut().unwrap().remove("profile");
            }
            assert_eq!(other, expected);
        }
        for (modifiers, want_msg) in [
            (json!({"cargo": true}), "cargo is a bike modifier."),
            (json!({"newRider": true}), "newRider is a bike modifier."),
            (json!({"stepFree": true}), "stepFree is a walking modifier."),
        ] {
            let mut request = body.clone();
            request["modifiers"] = modifiers;
            let (status, err) = post(&app, "route", Some(key), request).await;
            assert_eq!(status, 400, "{err}");
            assert_eq!(err["message"], want_msg);
        }
        for modifiers in [
            json!({"avoidTolls": true}),
            json!({"avoidFerries": true}),
            json!({"avoidTolls": true, "avoidFerries": true}),
        ] {
            let mut request = body.clone();
            request["modifiers"] = modifiers;
            let (status, ans) = post(&app, "route", Some(key), request).await;
            assert_eq!(status, 200, "{ans}");
        }
        for profile in ["no-highways", "fewer-turns", "blank"] {
            let mut request = body.clone();
            request["profile"] = json!(profile);
            let (status, answer) = post(&app, "route", Some(key), request).await;
            assert_eq!(status, 200, "{profile}: {answer}");
            assert_eq!(
                answer["steps"].as_array().unwrap().iter().map(|s| s["duration"].as_i64().unwrap()).sum::<i64>(),
                answer["duration"]
            );
        }
        let (status, snapped) = post(
            &app,
            "snap",
            Some(key),
            json!({"mode":"car", "point":[answer["geometry"]["coordinates"][0][0],answer["geometry"]["coordinates"][0][1]], "maxDistance":50}),
        )
        .await;
        assert_eq!(status, 200, "{snapped}");
    }
    let (_, route) = post(&app, "route", Some("internal"), body.clone()).await;
    let on_street = json!([route["geometry"]["coordinates"][0][0], route["geometry"]["coordinates"][0][1]]);
    let mut avoided = body;
    avoided["avoid"] = json!([
        {"id":"car", "point":on_street, "mode":"car", "penalty":0},
        {"id":"bike", "point":on_street, "mode":"bike"},
        {"id":"foot", "point":on_street, "mode":"walk"}
    ]);
    let (status, answer) = post(&app, "route", Some("internal"), avoided).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["avoid"]["matched"], json!(["car"]));
}

#[tokio::test]
async fn car_errors_and_unsupported_endpoints() {
    let temp = Temp::new("car-errors");
    let app = app(&temp);
    for (body, status, code) in [
        (json!({"waypoints":[[0,0],[2,0]]}), 400, "too_far"),
        (json!({"waypoints":[A,B],"sides":true}), 400, "bad_request"),
        (json!({"waypoints":[A,B],"profile":"safer"}), 400, "bad_request"),
    ] {
        let mut body = body;
        body["mode"] = json!("car");
        let (got, answer) = post(&app, "route", Some("internal"), body).await;
        assert_eq!((got, answer["code"].as_str().unwrap()), (status, code), "{answer}");
    }
    let (status, unknown) = post(&app, "route", Some("internal"), json!({"mode":"car", "waypoints":[A,B], "profile":"unknown"})).await;
    assert_eq!(status, 400);
    assert_eq!(unknown["message"], "There's no profile called unknown for drives.");
    let (status, answer) = post(&app, "snap", Some("internal"), json!({"mode":"car", "point":A, "maxDistance":50, "sides":true})).await;
    assert_eq!(status, 400, "{answer}");
    for (endpoint, mut body) in [
        ("loop", json!({"from":A,"distance":2000})),
        ("sketch", json!({"line":[A,B]})),
        ("annotate", json!({"line":[A,B]})),
    ] {
        body["mode"] = json!("car");
        let (status, answer) = post(&app, endpoint, Some("internal"), body).await;
        assert_eq!(status, 400, "{endpoint}: {answer}");
        assert_eq!(answer["message"], format!("There's no car mode for {endpoint}."), "{endpoint}");
    }
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..tower_grove().clone()
    }));
    let old = Arc::new(App::new(no_car).with_keys(vec!["internal".into()]));
    for (endpoint, body) in [
        ("route", json!({"mode":"car","waypoints":[A,B]})),
        ("snap", json!({"mode":"car","point":A,"maxDistance":50})),
        ("matrix", json!({"mode":"car","from":A,"to":[B]})),
        ("isochrone", json!({"mode":"car","from":A,"bands":[600]})),
        ("detours", json!({"mode":"car","from":A,"to":B,"stops":[B]})),
    ] {
        let (status, answer) = post(&old, endpoint, Some("internal"), body).await;
        assert_eq!(status, 422, "{endpoint}: {answer}");
        assert_eq!(answer["code"], "off_map");
    }
    // Retain car facts but close every car street: inside coverage, no snap within 500 m.
    let closed = Box::leak(Box::new(Graph {
        car_ways: vec![sidewinder_core::car::CarWay::default(); tower_grove().n_ways()].leak(),
        ..tower_grove().clone()
    }));
    let closed = Arc::new(App::new(closed).with_keys(vec!["internal".into()]));
    let (status, answer) = post(&closed, "route", Some("internal"), json!({"mode":"car","waypoints":[A,B]})).await;
    assert_eq!(status, 422, "{answer}");
    assert_eq!(answer["code"], "not_near");
}

#[test]
fn driving_is_optional_and_false_is_never_written() {
    let plan = clients::Plan::internal();
    let value = serde_json::to_value(&plan).unwrap();
    assert!(value.get("driving").is_none());
    assert!(!serde_json::from_value::<clients::Plan>(value).unwrap().driving);
    let plan = clients::Plan { driving: true, ..plan };
    assert_eq!(serde_json::to_value(plan).unwrap()["driving"], true);
}

#[tokio::test]
async fn trial_car_validation_keeps_the_old_order() {
    let temp = Temp::new("car-order");
    let app = app(&temp);
    // A key that may not drive is refused before anything else is read.
    for (points, message) in [(json!([A]), "There's no car mode."), (json!([A, B]), "There's no car mode.")] {
        let (status, answer) = post(&app, "route", Some("trial"), json!({"mode":"car", "waypoints":points})).await;
        assert_eq!(status, 400);
        assert_eq!(answer["message"], message);
    }
}

#[tokio::test]
async fn snap_sides_are_rejected_for_every_mode() {
    let temp = Temp::new("car-snap-sides");
    let app = app(&temp);
    let (status, route) = post(&app, "route", Some("internal"), json!({"mode":"car", "waypoints":[A,B]})).await;
    assert_eq!(status, 200);
    let on_street = json!([route["geometry"]["coordinates"][0][0], route["geometry"]["coordinates"][0][1]]);
    for mode in ["bike", "walk", "car"] {
        for sides in [json!(true), json!(false), Value::Null, json!("x"), json!(7)] {
            let (status, answer) = post(
                &app,
                "snap",
                Some("internal"),
                json!({"mode":mode, "point":on_street, "maxDistance":50, "sides":sides}),
            )
            .await;
            // Snaps take no sides: the field is refused, whatever its value.
            assert_eq!(status, 400, "{mode} {sides}: {answer}");
            assert_eq!(answer["message"], "There's no field called sides in a snap request.");
        }
    }
}

struct OfferingDriving(Arc<clients::ClientKeys>);
impl Keys for OfferingDriving {
    fn identify(&self, key: &Presented) -> Who {
        self.0.identify(key)
    }
    fn open(&self) -> bool {
        self.0.open()
    }
    fn offers(&self, cap: Capability) -> bool {
        cap == Capability::DRIVING
    }
}

#[tokio::test]
async fn only_internal_health_says_where_drives_route_and_public_lists_car_when_offered() {
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..tower_grove().clone()
    }));
    let car = expected_car_mode();
    for (g, drives) in [(tower_grove(), true), (no_car, false)] {
        let plain = Arc::new(App::new(g).with_keys(vec!["internal".into()]));
        let offered_app = App::new(g).with_keys(vec!["internal".into()]);
        let wrapper = Arc::new(OfferingDriving(offered_app.client_keys().clone()));
        let offered_app = Arc::new(offered_app.with_key_source(wrapper));
        for query in ["", "?coverage=1"] {
            let internal = health(&plain, query, Some("internal")).await;
            let public = health(&plain, query, None).await;
            let offered = health(&offered_app, query, None).await;
            assert_eq!(internal["maps"][0].get("driving"), drives.then_some(&json!(true)));
            assert_eq!(public["maps"][0].get("driving"), None);
            assert_eq!(offered["maps"][0].get("driving"), None);
            assert!(internal.get("map").is_none() && public.get("map").is_none());
            // Car is in public health only while a tier offers driving, and
            // only on a server that drives; otherwise the answers are equal.
            assert_eq!(internal["modes"].get("car"), drives.then_some(&car));
            assert_eq!(public["modes"].get("car"), None);
            assert_eq!(offered["modes"].get("car"), drives.then_some(&car));
            let mut without = offered.clone();
            without["modes"].as_object_mut().unwrap().remove("car");
            assert_eq!(without, public);
        }
    }
}

fn coord(g: &Graph, v: u32) -> [f64; 2] {
    g.coord(v)
}

fn diamond_graph(
    direct_flags: u8,
    direct_rc: sidewinder_core::kinds::RoadClass,
    direct_kmh: u8,
    detour_rc: sidewinder_core::kinds::RoadClass,
    detour_kmh: u8,
    detour_lat_offset: i32,
    include_detour: bool,
) -> &'static Graph {
    use sidewinder_core::car::CarWay;
    use sidewinder_core::test_support::Network;

    let mut nodes = vec![[0, 0], [100_000, 0], [300_000, 0], [400_000, 0]];
    if include_detour {
        nodes.push([200_000, detour_lat_offset]);
    }
    let mut net = Network::new(&nodes);
    net.edge(0, 1).way.road_class = sidewinder_core::kinds::RoadClass::Primary as u8;
    net.edge(1, 2).way.road_class = direct_rc as u8;
    net.edge(2, 3).way.road_class = sidewinder_core::kinds::RoadClass::Primary as u8;
    if include_detour {
        net.edge(1, 4).way.road_class = detour_rc as u8;
        net.edge(4, 2).way.road_class = detour_rc as u8;
    }
    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 60,
            bwd: 60,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: direct_kmh,
            bwd: direct_kmh,
            flags: direct_flags,
            _pad: 0,
        },
        CarWay {
            fwd: 60,
            bwd: 60,
            flags: 0,
            _pad: 0,
        },
    ];
    if include_detour {
        car_ways.push(CarWay {
            fwd: detour_kmh,
            bwd: detour_kmh,
            flags: 0,
            _pad: 0,
        });
        car_ways.push(CarWay {
            fwd: detour_kmh,
            bwd: detour_kmh,
            flags: 0,
            _pad: 0,
        });
    }
    g.car_ways = car_ways.leak();
    Box::leak(Box::new(g))
}

#[tokio::test]
async fn avoid_tolls_and_ferries_detour_when_possible_and_still_route_when_only_option() {
    use sidewinder_core::car::{CAR_FERRY, CAR_TOLL};
    use sidewinder_core::kinds::RoadClass;

    // Toll road (direct 2.2 km @ 100 km/h) vs free detour (2.8 km @ 70 km/h).
    let toll_g = diamond_graph(CAR_TOLL, RoadClass::Motorway, 100, RoadClass::Primary, 70, 80_000, true);
    let toll_app = Arc::new(App::new(toll_g));
    let (start, end) = (coord(toll_g, 0), coord(toll_g, 3));

    let (st, fast) = post(&toll_app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{fast}");
    let (st, no_toll) = post(
        &toll_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "modifiers": {"avoidTolls": true}}),
    )
    .await;
    assert_eq!(st, 200, "{no_toll}");
    assert!(
        no_toll["distance"].as_f64().unwrap() > fast["distance"].as_f64().unwrap() + 100.0,
        "avoidTolls should detour onto free road: fast={} no_toll={}",
        fast["distance"],
        no_toll["distance"]
    );
    assert!(
        no_toll["duration"].as_f64().unwrap() < fast["duration"].as_f64().unwrap() * 3.0,
        "duration stays realistic driving time: fast={} no_toll={}",
        fast["duration"],
        no_toll["duration"]
    );
    // `preferences: {"tolls": 0.2}` also avoids the toll road.
    let (st, pref_toll) = post(
        &toll_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "preferences": {"tolls": 0.2}}),
    )
    .await;
    assert_eq!(st, 200, "{pref_toll}");
    assert_eq!(pref_toll["distance"], no_toll["distance"]);

    // Toll-only bridge (no free alternative): avoidTolls still routes with realistic duration.
    let bridge_g = diamond_graph(CAR_TOLL, RoadClass::Motorway, 100, RoadClass::Primary, 70, 80_000, false);
    let bridge_app = Arc::new(App::new(bridge_g));
    let (st, bridge_fast) = post(&bridge_app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{bridge_fast}");
    let (st, bridge_avoid) = post(
        &bridge_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "modifiers": {"avoidTolls": true}}),
    )
    .await;
    assert_eq!(st, 200, "toll-only bridge must not fail with no_route: {bridge_avoid}");
    assert_eq!(bridge_avoid["distance"], bridge_fast["distance"]);
    assert_eq!(bridge_avoid["duration"], bridge_fast["duration"], "avoidTolls must not inflate driving time");

    // Car ferry (direct @ 40 km/h) vs longer land detour (@ 50 km/h).
    let ferry_g = diamond_graph(CAR_FERRY, RoadClass::Other, 40, RoadClass::Primary, 50, 180_000, true);
    let ferry_app = Arc::new(App::new(ferry_g));
    let (st, ferry_fast) = post(&ferry_app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{ferry_fast}");
    let (st, no_ferry) = post(
        &ferry_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "modifiers": {"avoidFerries": true}}),
    )
    .await;
    assert_eq!(st, 200, "{no_ferry}");
    assert!(
        no_ferry["distance"].as_f64().unwrap() > ferry_fast["distance"].as_f64().unwrap() + 100.0,
        "avoidFerries should detour onto land road: fast={} no_ferry={}",
        ferry_fast["distance"],
        no_ferry["distance"]
    );
    let (st, pref_ferry) = post(
        &ferry_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "preferences": {"ferries": 0.2}}),
    )
    .await;
    assert_eq!(st, 200, "{pref_ferry}");
    assert_eq!(pref_ferry["distance"], no_ferry["distance"]);

    // Island-only ferry (no land bridge): avoidFerries still routes with realistic duration.
    let island_g = diamond_graph(CAR_FERRY, RoadClass::Other, 40, RoadClass::Primary, 50, 180_000, false);
    let island_app = Arc::new(App::new(island_g));
    let (st, island_fast) = post(&island_app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{island_fast}");
    let (st, island_avoid) = post(
        &island_app,
        "route",
        None,
        json!({"mode": "car", "waypoints": [start, end], "modifiers": {"avoidFerries": true}}),
    )
    .await;
    assert_eq!(st, 200, "island-only ferry must not fail with no_route: {island_avoid}");
    assert_eq!(island_avoid["distance"], island_fast["distance"]);
    assert_eq!(island_avoid["duration"], island_fast["duration"], "avoidFerries must not inflate driving time");

    // Driving modifiers are refused on bike and walk when true, accepted when false.
    let tg = Arc::new(App::new(tower_grove()));
    for mode in ["bike", "walk"] {
        for key in ["avoidTolls", "avoidFerries"] {
            let (st, err) = post(&tg, "route", None, json!({"mode": mode, "waypoints": [A, B], "modifiers": {key: true}})).await;
            assert_eq!(st, 400, "{mode} {key}: {err}");
            assert_eq!(err["message"], format!("{key} is a driving modifier."));
            let (st, ok) = post(&tg, "route", None, json!({"mode": mode, "waypoints": [A, B], "modifiers": {key: false}})).await;
            assert_eq!(st, 200, "{mode} {key}=false: {ok}");
        }
    }
}

#[tokio::test]
async fn car_preferences_and_blank_steer_classes_turns_and_detour() {
    use sidewinder_core::car::CarWay;
    use sidewinder_core::kinds::RoadClass;
    use sidewinder_core::test_support::Network;

    // 1. Road-class preferences (motorways vs residential) and profile echo.
    let g = diamond_graph(0, RoadClass::Motorway, 100, RoadClass::Residential, 70, 80_000, true);
    let app = Arc::new(App::new(g));
    let (start, end) = (coord(g, 0), coord(g, 3));
    let (st, fast) = post(&app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{fast}");
    let (st, no_mw) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fastest", "waypoints": [start, end], "preferences": {"motorways": 0.2}}),
    )
    .await;
    assert_eq!(st, 200, "{no_mw}");
    assert!(no_mw["distance"].as_f64().unwrap() > fast["distance"].as_f64().unwrap() + 100.0);
    assert_eq!(no_mw["profile"]["start"], "fastest");
    assert_eq!(no_mw["profile"]["preferences"].as_object().unwrap().len(), 11);
    assert_eq!(no_mw["profile"]["preferences"]["motorways"], json!(0.2));
    assert!(no_mw["profile"]["id"].as_str().unwrap().starts_with("p2-"));

    // Raising residential preference strongly also pulls off the motorway; lowering residential keeps motorway.
    let (st, prefer_res) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fastest", "waypoints": [start, end], "preferences": {"residential": 5.0}}),
    )
    .await;
    assert_eq!(st, 200, "{prefer_res}");
    assert_eq!(prefer_res["distance"], no_mw["distance"]);

    // 2. `detour` preference on `blank`: short slower road (2.2 km @ 36 km/h = 220 s)
    // vs longer faster highway (3.6 km @ 90 km/h = 144 s; saves 76 s for +1.4 km = 54 s/km).
    let det_g = diamond_graph(0, RoadClass::Residential, 36, RoadClass::Motorway, 90, 140_000, true);
    let det_app = Arc::new(App::new(det_g));
    let (st, det_fast) = post(&det_app, "route", None, json!({"mode": "car", "waypoints": [start, end]})).await;
    assert_eq!(st, 200, "{det_fast}");
    let (st, det_tight) = post(
        &det_app,
        "route",
        None,
        json!({"mode": "car", "profile": "blank", "waypoints": [start, end], "preferences": {"detour": 0.2}}),
    )
    .await;
    assert_eq!(st, 200, "{det_tight}");
    let (st, det_loose) = post(
        &det_app,
        "route",
        None,
        json!({"mode": "car", "profile": "blank", "waypoints": [start, end], "preferences": {"detour": 5.0}}),
    )
    .await;
    assert_eq!(st, 200, "{det_loose}");
    assert!(
        det_tight["distance"].as_f64().unwrap() + 100.0 < det_fast["distance"].as_f64().unwrap(),
        "detour=0.2 on blank should prefer shorter direct route: tight={} fast={}",
        det_tight["distance"],
        det_fast["distance"]
    );
    assert_eq!(det_loose["distance"], det_fast["distance"], "detour=5 on blank keeps faster loop");

    // 3. `turns` preference on `blank`: 4x4 grid with fast zigzag interior vs slower zero-turn edge.
    let mut nodes = Vec::new();
    for y in 0..4i32 {
        for x in 0..4i32 {
            nodes.push([x * 30_000, y * 30_000]);
        }
    }
    let mut net = Network::new(&nodes);
    let mut edge_speeds = Vec::new();
    for y in 0..4u32 {
        for x in 0..4u32 {
            let u = y * 4 + x;
            for v in [(x + 1 < 4).then_some(u + 1), (y + 1 < 4).then_some(u + 4)].into_iter().flatten() {
                net.edge(u, v).way.road_class = RoadClass::Residential as u8;
                let edge = [u % 4, v % 4] == [0, 0] || [u % 4, v % 4] == [3, 3] || [u / 4, v / 4] == [0, 0] || [u / 4, v / 4] == [3, 3];
                edge_speeds.push(if edge { 40u8 } else { 90u8 });
            }
        }
    }
    let mut tg = net.build();
    tg.car_ways = edge_speeds
        .into_iter()
        .map(|kmh| CarWay {
            fwd: kmh,
            bwd: kmh,
            flags: 0,
            _pad: 0,
        })
        .collect::<Vec<_>>()
        .leak();
    let tg: &'static Graph = Box::leak(Box::new(tg));
    let turn_app = Arc::new(App::new(tg));
    let (p0, p1) = (
        [0.5 * (tg.coord(0)[0] + tg.coord(1)[0]), 0.5 * (tg.coord(0)[1] + tg.coord(1)[1])],
        [0.5 * (tg.coord(11)[0] + tg.coord(15)[0]), 0.5 * (tg.coord(11)[1] + tg.coord(15)[1])],
    );
    let (st, t_fast) = post(&turn_app, "route", None, json!({"mode": "car", "waypoints": [p0, p1]})).await;
    assert_eq!(st, 200, "{t_fast}");
    let (st, t_few) = post(
        &turn_app,
        "route",
        None,
        json!({"mode": "car", "profile": "blank", "waypoints": [p0, p1], "preferences": {"turns": 0.2}}),
    )
    .await;
    assert_eq!(st, 200, "{t_few}");
    assert!(
        t_few["steps"].as_array().unwrap().len() < t_fast["steps"].as_array().unwrap().len(),
        "turns=0.2 on blank should reduce turns: few={} fast={}",
        t_few["steps"].as_array().unwrap().len(),
        t_fast["steps"].as_array().unwrap().len()
    );

    // 4. Unpriced preferences refused cleanly on fastest/no-highways/fewer-turns.
    let (st, err) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fastest", "waypoints": [start, end], "preferences": {"turns": 0.5}}),
    )
    .await;
    assert_eq!(st, 400);
    assert!(err["message"].as_str().unwrap().contains("Fastest doesn't price turns"));
    let (st, err) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "waypoints": [start, end], "preferences": {"detour": 0.5}}),
    )
    .await;
    assert_eq!(st, 400);
    assert!(err["message"].as_str().unwrap().contains("Fewer turns doesn't price detour"));
}

#[tokio::test]
async fn car_prepare_enforces_driving_gate_and_skips_carless_maps() {
    use sidewinder_core::hierarchy::{self, OrderParams, Pool, weights};
    use sidewinder_server::Map;

    struct RefusingDriving(Arc<clients::ClientKeys>);
    impl Keys for RefusingDriving {
        fn identify(&self, key: &Presented) -> Who {
            self.0.identify(key)
        }
        fn open(&self) -> bool {
            self.0.open()
        }
        fn offers(&self, cap: Capability) -> bool {
            cap == Capability::DRIVING
        }
        fn refuse(&self, who: &clients::Identity, uses: &[Capability]) -> Option<sidewinder_server::admission::Refusal> {
            if !who.drives && uses.contains(&Capability::DRIVING) {
                Some(sidewinder_server::admission::Refusal {
                    capability: Capability::DRIVING,
                    name: "driving".into(),
                })
            } else {
                None
            }
        }
    }

    let temp = Temp::new("car-prepare");
    let gated = app(&temp);
    let body = json!({"mode": "car", "profile": "blank", "preferences": {"motorways": 0.2}});

    // Trial key on a server where no tier offers driving gets 400.
    let (st, err) = post(&gated, "profiles/prepare", Some("trial"), body.clone()).await;
    assert_eq!(st, 400, "{err}");
    assert_eq!(err["message"], "There's no car mode.");

    // Driving & internal keys succeed with 202.
    for key in ["driver", "internal"] {
        let (st, ans) = post(&gated, "profiles/prepare", Some(key), body.clone()).await;
        assert_eq!(st, 202, "{key}: {ans}");
        assert!(ans["id"].as_str().unwrap().starts_with("p2-"));
    }

    // When a tier offers driving, a non-driving key gets 403 `not_in_plan` for `driving`.
    let temp2 = Temp::new("car-prepare-403");
    let mut store = clients::Store::defaults();
    store.add("trial".into(), "trial".into(), "trial".into()).unwrap();
    store.add_hash("trial", clients::hash("trial")).unwrap();
    store.write(&temp2.store()).unwrap();
    let app_403 = App::new(tower_grove()).with_clients(temp2.store()).unwrap();
    let wrapper = Arc::new(RefusingDriving(app_403.client_keys().clone()));
    let app_403 = Arc::new(app_403.with_key_source(wrapper));
    let (st, err) = post(&app_403, "profiles/prepare", Some("trial"), body.clone()).await;
    assert_eq!(st, 403, "{err}");
    assert_eq!(err["code"], "not_in_plan");
    assert_eq!(err["feature"], "driving");

    // On a carless map with a customizer enabled, car prepare returns 202 `none`
    // and never queues a car customization job.
    let g = diamond_graph(
        0,
        sidewinder_core::kinds::RoadClass::Primary,
        60,
        sidewinder_core::kinds::RoadClass::Residential,
        40,
        80_000,
        true,
    );
    let no_car = Box::leak(Box::new(Graph { car_ways: &[], ..g.clone() }));
    let temp3 = Temp::new("car-prepare-carless");
    let hier_path = temp3.0.join("carless.swmap.hier");
    let j = hierarchy::Junctions::of(no_car);
    let ord = hierarchy::junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
    let h = hierarchy::junction_hierarchy(&j, &ord).unwrap();
    let down = h.down();
    h.write(&hier_path, &json!({ "graph": hierarchy::stamp_of(no_car) })).unwrap();
    let wp = weights::Profile::of(no_car, "direct", &sidewinder_core::cost::Params::builtin("direct", None).unwrap());
    let wc = weights::customize(no_car, &h, &down, &wp);
    weights::write(&weights::path_for(&hier_path, &wp), no_car, &h.id(), &wp, &wc, &json!({})).unwrap();
    let pool = Arc::new(Pool::load(&hier_path, no_car).unwrap());
    let map = Map::new(no_car).with_hierarchy(Some(pool));
    let region = map.region().to_string();
    let settings = sidewinder_server::customizer::Settings {
        dir: temp3.0.join("potentials"),
        files: [(region, 4)].into_iter().collect(),
        keep_free: 0,
        threads: 1,
        per_hour: 6,
        lock_file: None,
        memory_margin: 0,
        after_settled: sidewinder_server::customizer::AFTER_SETTLED,
        public_hits: 0,
        public_per_hour: None,
        ..sidewinder_server::customizer::Settings::default()
    };
    let carless_app = Arc::new(App::of(map).with_customizer(&settings).unwrap());
    let (st, ans) = post(&carless_app, "profiles/prepare", None, body).await;
    assert_eq!(st, 202, "{ans}");
    assert_eq!(ans["estimate"], "none");
    assert_eq!(carless_app.maps()[0].cache().unwrap().health()["preparing"], json!(0));
}

#[tokio::test]
async fn plain_fastest_hits_car_turn_table_while_modifiers_and_prefs_use_potential() {
    use sidewinder_core::car::CAR_TOLL;
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{self, OrderParams, Pool, turn_table, weights};
    use sidewinder_core::preferences::{Modifiers, resolve};
    use sidewinder_server::Map;

    let g = diamond_graph(
        CAR_TOLL,
        sidewinder_core::kinds::RoadClass::Motorway,
        100,
        sidewinder_core::kinds::RoadClass::Primary,
        70,
        80_000,
        true,
    );
    let temp = Temp::new("car-tt");
    let hier_path = temp.0.join("diamond.swmap.hier");
    let j = hierarchy::Junctions::of(g);
    let ord = hierarchy::junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
    let h = hierarchy::junction_hierarchy(&j, &ord).unwrap();
    let down = h.down();
    let id = h.id();
    h.write(&hier_path, &json!({ "graph": hierarchy::stamp_of(g) })).unwrap();

    let car = Params::builtin("car", None).unwrap();
    let wp = weights::Profile::of(g, "car", &car);
    let wc = weights::customize(g, &h, &down, &wp);
    weights::write(&weights::path_for(&hier_path, &wp), g, &id, &wp, &wc, &json!({})).unwrap();
    let tp = turn_table::Profile::of(g, "car", &car).unwrap();
    let tc = turn_table::customize(g, &h, &down, &tp);
    turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();

    let pool = Arc::new(Pool::load(&hier_path, g).unwrap());
    let with_hier = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))));
    let plain = Arc::new(App::new(g));
    let map = &with_hier.maps()[0];

    // Plain `fastest` hits `car.tt` and reports `own`.
    let fastest = resolve("car", Some("fastest"), None, Modifiers::default()).unwrap().params;
    assert!(map.turn_table_for(&fastest).is_some(), "plain car/fastest must still hit car.tt");
    assert_eq!(map.estimate_of(&fastest), "own");

    // Modified and custom car profiles skip `car.tt` and use `car`'s SWWGHT04 potential.
    let (start, end) = (coord(g, 0), coord(g, 3));
    for (label, req_body, p, expected_estimate) in [
        (
            "avoidTolls",
            json!({"mode": "car", "waypoints": [start, end], "modifiers": {"avoidTolls": true}}),
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
            "shared",
        ),
        (
            "motorways=0.2",
            json!({"mode": "car", "waypoints": [start, end], "preferences": {"motorways": 0.2}}),
            resolve("car", Some("fastest"), Some(&json!({"motorways": 0.2})), Modifiers::default())
                .unwrap()
                .params,
            "shared",
        ),
        (
            "car-blank",
            json!({"mode": "car", "profile": "blank", "waypoints": [start, end]}),
            resolve("car", Some("blank"), None, Modifiers::default()).unwrap().params,
            "shared",
        ),
        (
            "motorways=5",
            json!({"mode": "car", "waypoints": [start, end], "preferences": {"motorways": 5}}),
            resolve("car", Some("fastest"), Some(&json!({"motorways": 5})), Modifiers::default())
                .unwrap()
                .params,
            "none",
        ),
    ] {
        assert!(map.turn_table_for(&p).is_none(), "{label} must not hit car.tt");
        assert!(map.potential_for(&p).is_some(), "{label} must get car SWWGHT04 potential");
        assert!(map.drives_far(&p), "{label} must support drives_far on car hierarchy");
        assert_eq!(map.estimate_of(&p), expected_estimate, "{label}");
        let (st1, a) = post(&with_hier, "route", None, req_body.clone()).await;
        let (st2, b) = post(&plain, "route", None, req_body).await;
        assert_eq!((st1, st2), (200, 200), "{label}: {a} vs {b}");
        assert_eq!(a["distance"], b["distance"], "{label} distance parity");
        assert_eq!(a["duration"], b["duration"], "{label} duration parity");
        assert_eq!(a["geometry"], b["geometry"], "{label} geometry parity");
    }
}

#[test]
#[ignore = "requires MISSOURI_GRAPH; verifies exhaustive admissibility and long-leg car benchmarks"]
fn missouri_car_preferences_admissibility_and_benchmark() {
    use sidewinder_core::cost::{self, Metric, Params};
    use sidewinder_core::graph;
    use sidewinder_core::hierarchy::{self, Pool};
    use sidewinder_core::preferences::{Modifiers, resolve};
    use sidewinder_core::route;
    use sidewinder_core::search::Search;
    use sidewinder_core::snap::Snapper;
    use std::path::Path;
    use std::time::Instant;

    let path = std::env::var("MISSOURI_GRAPH").expect("MISSOURI_GRAPH");
    let graph_path = Path::new(&path);
    let g: &'static Graph = Box::leak(Box::new(graph::load(graph_path).expect("load graph")));
    let hier_path = hierarchy::path_for(graph_path);
    let pool = Arc::new(Pool::load(&hier_path, g).expect("load hierarchy pool"));
    assert!(pool.refused.is_empty(), "refused hierarchy files: {:?}", pool.refused);
    eprintln!(
        "Loaded graph ({} edges) and {} hierarchy profiles (0 refused)",
        g.n_edges(),
        pool.profiles.len()
    );

    let car_base = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(g, car_base.clone());

    let profiles: Vec<(&str, Params)> = vec![
        ("fastest", resolve("car", Some("fastest"), None, Modifiers::default()).unwrap().params),
        (
            "avoidTolls",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
        ),
        (
            "avoidFerries",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_ferries: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
        ),
        (
            "motorways=0.2",
            resolve("car", Some("fastest"), Some(&json!({"motorways": 0.2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "residential=0.3",
            resolve("car", Some("fastest"), Some(&json!({"residential": 0.3})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "motorways=2.0",
            resolve("car", Some("fastest"), Some(&json!({"motorways": 2.0})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "motorways=5+tolls=5+ferries=5",
            resolve(
                "car",
                Some("fastest"),
                Some(&json!({"motorways": 5.0, "tolls": 5.0, "ferries": 5.0})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
        ),
        ("car-blank", resolve("car", Some("blank"), None, Modifiers::default()).unwrap().params),
        (
            "car-blank+turns=0.2+detour=0.2",
            resolve("car", Some("blank"), Some(&json!({"turns": 0.2, "detour": 0.2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "no-highways+motorways=5",
            resolve("car", Some("no-highways"), Some(&json!({"motorways": 5.0})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "fewer-turns+turns=2",
            resolve("car", Some("fewer-turns"), Some(&json!({"turns": 2.0})), Modifiers::default())
                .unwrap()
                .params,
        ),
    ];

    // 1. Exhaustive edge-level admissibility across ALL directed edges of the graph.
    for (label, p) in &profiles {
        let l = cost::lowering(&car_base, p, false).unwrap_or_else(|| panic!("{label}: no λ"));
        let (divide, per_m) = cost::bound(&car_base, p, false).unwrap();
        let m = Metric::lazy(g, p.clone());
        let mut usable = 0usize;
        for de in 0..(g.n_edges() * 2) as u32 {
            let ws = m_base.weight(de);
            let wt = m.weight(de);
            assert_eq!(ws.is_finite(), wt.is_finite(), "{label} edge {de}");
            if ws.is_finite() {
                usable += 1;
                let len = g.edge_len((de >> 1) as usize);
                assert!(wt * l >= ws * (1.0 - 1e-5), "{label} de={de}: wt={wt} ws={ws} λ={l}");
                assert!(
                    wt * (1.0 + 1e-5) >= ws / divide + per_m * len,
                    "{label} de={de}: bound violated wt={wt} ws={ws} divide={divide} per_m={per_m} len={len}"
                );
                assert!(
                    wt >= len * m.min_per_m * (1.0 - 1e-5),
                    "{label} de={de}: min_per_m violated wt={wt} len*min_per_m={}",
                    len * m.min_per_m
                );
                assert_eq!(m.seconds(de).to_bits(), m_base.seconds(de).to_bits(), "{label} de={de} secs altered");
            }
        }
        assert!(usable > 100_000, "{label}: expected >100k usable car edges, got {usable}");
    }
    eprintln!(
        "Exhaustive admissibility passed across all {} profiles on {} edges",
        profiles.len(),
        g.n_edges()
    );

    // 2. PotentialAstar vs plain Dijkstra parity on a 10 km urban leg.
    let snapper = Snapper::new(g);
    let stl_a = snapper.snap(g, &m_base, [-90.2850, 38.6270], 500.0).expect("snap stl_a");
    let stl_b = snapper.snap(g, &m_base, [-90.1994, 38.6270], 500.0).expect("snap stl_b"); // ~7.5 km
    let stl_10k = snapper.snap(g, &m_base, [-90.3990, 38.6270], 500.0).expect("snap 10k"); // ~10 km
    let stl_50k = snapper.snap(g, &m_base, [-90.7500, 38.8050], 500.0).expect("snap 50k"); // ~48 km (Wentzville)
    let columbia = snapper.snap(g, &m_base, [-92.3341, 38.9517], 500.0).expect("snap Columbia"); // ~185 km
    let kc = snapper.snap(g, &m_base, [-94.5786, 39.0997], 500.0).expect("snap KC"); // ~380 km (St. Louis -> KC)

    for (label, p) in &profiles {
        let pot = pool.potential_for(g, p).unwrap_or_else(|| panic!("{label}: no potential"));
        let m_plain = Metric::lazy(g, p.clone());
        let m_pot = Metric::lazy(g, p.clone()).with_potential(Some(pot));
        let mut s_plain = Search::new(g);
        let mut s_pot = Search::new(g);
        let r_plain = s_plain.route(g, &m_plain, &stl_a, &stl_b).unwrap();
        let r_pot = s_pot.route(g, &m_pot, &stl_a, &stl_b).unwrap();
        assert!(
            (r_plain.weight - r_pot.weight).abs() <= 1e-3 * r_plain.weight.max(1.0),
            "{label} parity: pot={} vs plain={}",
            r_pot.weight,
            r_plain.weight
        );
    }
    eprintln!("PotentialAstar vs Dijkstra parity passed across all {} profiles", profiles.len());

    // 3. Long-leg Missouri benchmarks (10 km, 50 km, ~185 km, ~380 km St. Louis -> KC).
    let legs = [
        ("10km", stl_a, stl_10k),
        ("50km", stl_a, stl_50k),
        ("185km_STL_COL", stl_b, columbia),
        ("380km_STL_KC", stl_b, kc),
    ];
    let bench_profiles = [
        "fastest",
        "avoidTolls",
        "avoidFerries",
        "motorways=0.2",
        "residential=0.3",
        "motorways=2.0",
        "car-blank",
    ];
    let mut search = Search::new(g);
    for (leg_name, a, b) in legs {
        let straight_km = graph::haversine(a.point, b.point) / 1000.0;
        for name in bench_profiles {
            let p = &profiles.iter().find(|(n, _)| *n == name).unwrap().1;
            let pair = pool.potentials_for(g, p).unwrap();
            let lambda = pair.0.divide;
            let per_m = pair.0.per_m;
            let m = Metric::lazy(g, p.clone()).with_potentials(Some(pair));
            let t0 = Instant::now();
            let found = search.route(g, &m, &a, &b);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            match found {
                Some(f) => {
                    let (dist, dur) = route::measure(g, &m, &f, &a, &b);
                    eprintln!(
                        "BENCH leg={leg_name} ({straight_km:.1} km) profile={name:16} lambda={lambda:.3} per_m={per_m:.4} ms={ms:7.2} settled={:7} dist={:.1}km dur={:.1}min",
                        f.settled,
                        dist / 1000.0,
                        dur / 60.0
                    );
                }
                None => {
                    eprintln!(
                        "BENCH leg={leg_name} ({straight_km:.1} km) profile={name:16} lambda={lambda:.3} per_m={per_m:.4} ms={ms:7.2} FAILED settled={}",
                        search.settled
                    );
                }
            }
        }
    }
}
