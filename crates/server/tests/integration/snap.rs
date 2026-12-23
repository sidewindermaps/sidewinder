//! Map taps are bounded graph projections, then ordinary route endpoints.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::test_support as support;
use sidewinder_core::{graph, kinds::RoadClass};
use sidewinder_server::{App, SnapBody, router};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn graph() -> &'static graph::Graph {
    static GRAPH: OnceLock<&'static graph::Graph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        let mut points: Vec<_> = (0..221).map(|x| [x * 1000, 0]).collect();
        points.extend((0..221).map(|x| [x * 1000, 800]));
        let mut network = support::Network::new(&points);
        for i in 0..220 {
            network.edge(i, i + 1);
            network.edge(221 + i, 222 + i).way.road_class = RoadClass::Footway as u8;
        }
        network.edge(0, 221);
        Box::leak(Box::new(network.build()))
    })
}

async fn call(app: Arc<App>, endpoint: &str, body: Value, key: Option<&str>) -> (u16, Value) {
    let mut request = Request::post(format!("/v1/{endpoint}")).header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app).oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn request() -> Value {
    json!({"point":[0.00505,0.0001],"maxDistance":15})
}

#[tokio::test]
async fn visible_kind_overrides_nearest_and_route_keeps_the_accepted_point() {
    let app = Arc::new(App::new(graph()));
    for (mode, profiles) in [
        ("bike", &["safer", "direct", "explore", "scofflaw"][..]),
        ("walk", &["chill", "direct", "explore"][..]),
    ] {
        for profile in profiles {
            for (kind, latitude) in [(Some("street"), 0.0), (Some("path"), 0.00008), (None, 0.00008)] {
                let mut body = request();
                body["mode"] = json!(mode);
                body["profile"] = json!(profile);
                if mode == "bike" {
                    body["modifiers"] = json!({"cargo": true});
                    body["preferences"] = if *profile == "direct" {
                        json!({"hills": 0.2})
                    } else {
                        json!({"hills": 0.2, "alleys": 3.3})
                    };
                } else {
                    body["modifiers"] = json!({"stepFree": true});
                    body["preferences"] = json!({"hills": 0.45});
                }
                if let Some(kind) = kind {
                    body["kind"] = json!(kind);
                }
                let (status, snapped) = call(app.clone(), "snap", body.clone(), None).await;
                assert_eq!(status, 200, "{mode}/{profile}/{kind:?}: {snapped}");
                let point: [f64; 2] = serde_json::from_value(snapped["point"].clone()).unwrap();
                assert!((point[0] - 0.00505).abs() < 1e-10 && (point[1] - latitude).abs() < 1e-10, "{snapped}");
                let distance = graph::haversine([0.00505, 0.0001], point);
                assert!((snapped["distance"].as_f64().unwrap() - distance).abs() < 1e-8);
                assert_eq!(snapped.as_object().unwrap().len(), 5, "point, distance, attribution, meta, profile");
                let mut route_body = json!({"waypoints": [point, [0.00805, latitude]]});
                for key in ["mode", "profile", "preferences", "modifiers"] {
                    route_body[key] = body[key].clone();
                }
                let (status, route) = call(app.clone(), "route", route_body, None).await;
                assert_eq!(status, 200, "{route}");
                let start = &route["geometry"]["coordinates"][0];
                assert!(
                    graph::haversine(point, [start[0].as_f64().unwrap(), start[1].as_f64().unwrap()]) < 0.01,
                    "{route}"
                );
            }
        }
    }
}

#[tokio::test]
async fn too_far_from_the_selected_kind_is_refused_without_a_wider_snap() {
    let app = Arc::new(App::new(graph()));
    let mut body = request();
    body["kind"] = json!("street");
    body["maxDistance"] = json!(5);
    let (status, error) = call(app.clone(), "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("not_near")));
    let mut body = request();
    body["point"] = json!([0.00505, 0.0003]);
    let (status, error) = call(app.clone(), "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("not_near")));
    let mut body = request();
    body["point"] = json!([10, 10]);
    let (status, error) = call(app, "snap", body, None).await;
    assert_eq!((status, error["code"].as_str()), (422, Some("off_map")));
}

#[tokio::test]
async fn validates_coordinates_radius_kind_and_existing_profile_settings() {
    let app = Arc::new(App::new(graph()));
    for (field, values) in [
        (
            "point",
            vec![json!([]), json!([0]), json!([0, 0, 0]), json!([181, 0]), json!([0, 91]), json!([null, 0])],
        ),
        ("maxDistance", vec![json!(0), json!(-1), json!(50.1), json!(null), json!("15")]),
        ("kind", vec![json!("sidewalk"), json!(1)]),
        ("profile", vec![json!("car"), json!("")]),
        ("vibe", vec![json!("unknown")]),
        ("rider", vec![json!({"hills":"flat"})]),
    ] {
        for value in values {
            let mut body = request();
            body[field] = value;
            let (status, error) = call(app.clone(), "snap", body.clone(), None).await;
            assert_eq!((status, error["code"].as_str()), (400, Some("bad_request")), "{body}: {error}");
        }
    }
    let mut body = request();
    body["profile"] = json!("foot");
    body["vibe"] = json!("alleycat");
    assert_eq!(call(app.clone(), "snap", body, None).await.0, 400);
    let mut body = request();
    body.as_object_mut().unwrap().remove("maxDistance");
    assert_eq!(call(app.clone(), "snap", body, None).await.0, 400);
    // JSON cannot encode these, but direct callers must not bypass validation.
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut body: SnapBody = sidewinder_server::street::read(request()).unwrap();
        body.max_distance = value;
        assert_eq!(app.snap(&body).unwrap_err().status, 400);
        body.max_distance = 15.0;
        body.point[0] = value;
        assert_eq!(app.snap(&body).unwrap_err().status, 400);
    }
    let mut body = request();
    body["maxDistance"] = json!(50);
    assert_eq!(call(app, "snap", body, None).await.0, 200);
}

#[tokio::test]
async fn snap_uses_the_existing_bearer_key_middleware() {
    let app = Arc::new(App::new(graph()).with_keys(vec!["test-key".into()]));
    for key in [None, Some("wrong-key")] {
        let (status, error) = call(app.clone(), "snap", request(), key).await;
        assert_eq!((status, error["code"].as_str()), (401, Some("unauthorized")));
    }
    assert_eq!(call(app, "snap", request(), Some("test-key")).await.0, 200);
}

fn divided_graph() -> &'static graph::Graph {
    static DIV: OnceLock<&'static graph::Graph> = OnceLock::new();
    DIV.get_or_init(|| {
        // Two-way street block with divided one-way north/south avenue in the middle:
        // x = +0.0001 (1000) goes north only (0 -> 1); x = -0.0001 (-1000) goes south only (2 -> 3).
        let mut nodes = vec![
            [1000, 0],      // 0
            [1000, 20000],  // 1
            [-1000, 20000], // 2
            [-1000, 0],     // 3
            [1000, 10000],  // 4
            [20000, 10000], // 5
            [20000, 20000], // 6
            [20000, 0],     // 7
        ];
        for k in 0..210 {
            nodes.push([20000 + (k + 1) * 500, 0]);
        }
        let mut n = support::Network::new(&nodes);
        // NB one-way: 0 -> 4 -> 1
        {
            let e = n.edge(0, 4);
            e.way.flags = graph::W_BIKE | graph::W_BIKE_FWD;
            e.way.foot = 0;
        }
        {
            let e = n.edge(4, 1);
            e.way.flags = graph::W_BIKE | graph::W_BIKE_FWD;
            e.way.foot = 0;
        }
        // SB one-way: 2 -> 3
        {
            let e = n.edge(2, 3);
            e.way.flags = graph::W_BIKE | graph::W_BIKE_FWD;
            e.way.foot = 0;
        }
        // Two-way connectors forming a loop
        n.edge(1, 2);
        n.edge(3, 0);
        n.edge(4, 5);
        n.edge(5, 6);
        n.edge(6, 1);
        n.edge(5, 7);
        n.edge(7, 0);
        for k in 0..209 {
            n.edge(8 + k, 9 + k);
        }
        n.edge(7, 8);
        Box::leak(Box::new(n.build()))
    })
}

#[tokio::test]
async fn heading_snaps_to_matching_divided_carriageway_and_prevents_wrong_way_start() {
    let app = Arc::new(App::new(divided_graph()));

    // Between NB (x=+0.0001) and SB (x=-0.0001) carriageways.
    let (status, nb) = call(
        app.clone(),
        "snap",
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 0, "headingTolerance": 45}),
        None,
    )
    .await;
    assert_eq!(status, 200, "{nb}");
    assert!(nb["point"][0].as_f64().unwrap() > 0.0, "expected northbound carriageway: {nb}");
    let bearing = nb["bearing"].as_f64().unwrap();
    assert!(bearing < 1.0 || bearing > 359.0, "expected ~0 deg bearing: {nb}");

    let (status, sb) = call(
        app.clone(),
        "snap",
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 180, "headingTolerance": 45}),
        None,
    )
    .await;
    assert_eq!(status, 200, "{sb}");
    assert!(sb["point"][0].as_f64().unwrap() < 0.0, "expected southbound carriageway: {sb}");
    assert!((sb["bearing"].as_f64().unwrap() - 180.0).abs() < 1.0, "{sb}");

    let (status, miss) = call(
        app.clone(),
        "snap",
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 90, "headingTolerance": 30}),
        None,
    )
    .await;
    assert_eq!((status, miss["code"].as_str()), (422, Some("not_near")));

    // On two-way east-west edge (7 <-> 0, eastbound 90 deg, westbound 270 deg):
    // starting near x=0.0010 facing east (90 deg) toward a destination behind at x=0.0005
    // must depart eastbound (increasing longitude) rather than riding backward west.
    let (status, route_eb) = call(
        app.clone(),
        "route",
        json!({
            "waypoints": [
                {"point": [0.0010, 0.0], "heading": 90, "headingTolerance": 30},
                [0.0005, 0.0]
            ]
        }),
        None,
    )
    .await;
    assert_eq!(status, 200, "{route_eb}");
    let coords = route_eb["geometry"]["coordinates"].as_array().unwrap();
    assert!(coords.len() >= 3, "{route_eb}");
    assert!(
        coords[1][0].as_f64().unwrap() > coords[0][0].as_f64().unwrap(),
        "must depart eastbound without reversing: {coords:?}"
    );
    assert!(route_eb["distance"].as_f64().unwrap() > 200.0, "must loop around block: {route_eb}");

    // Without heading, direct westbound hop on the same edge is ~55 m.
    let (status, route_plain) = call(app, "route", json!({"waypoints": [[0.0010, 0.0], [0.0005, 0.0]]}), None).await;
    assert_eq!(status, 200, "{route_plain}");
    assert!(route_plain["distance"].as_f64().unwrap() < 80.0, "{route_plain}");
}

#[tokio::test]
async fn validates_heading_and_heading_tolerance_on_snap_and_route() {
    let app = Arc::new(App::new(divided_graph()));
    for bad in [
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": -0.1}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 360.0}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": null}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 0.0, "headingTolerance": null}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 0.0, "headingTolerance": 0.0}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": 0.0, "headingTolerance": 180.1}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "headingTolerance": 45.0}),
        json!({"point": [0.0, 0.0005], "maxDistance": 25, "heading": "north"}),
    ] {
        let (status, err) = call(app.clone(), "snap", bad.clone(), None).await;
        assert_eq!((status, err["code"].as_str()), (400, Some("bad_request")), "{bad}: {err}");
    }
    for bad_wp in [
        json!([{"point": [0.0, 0.0005], "heading": 360.0}, [0.0005, 0.0]]),
        json!([{"point": [0.0, 0.0005], "heading": null}, [0.0005, 0.0]]),
        json!([{"point": [0.0, 0.0005], "heading": 0.0, "headingTolerance": null}, [0.0005, 0.0]]),
        json!([{"point": [0.0, 0.0005], "headingTolerance": 30.0}, [0.0005, 0.0]]),
        json!([[0.0, 0.0005], {"point": [0.0005, 0.0], "pass": true, "heading": 90.0}, [0.001, 0.0]]),
        json!([{"point": [0.0, 0.0005], "unknownField": 1}, [0.0005, 0.0]]),
    ] {
        let (status, err) = call(app.clone(), "route", json!({"waypoints": bad_wp}), None).await;
        assert_eq!((status, err["code"].as_str()), (400, Some("bad_request")), "{bad_wp}: {err}");
    }
    // Negative zero (`-0.0`) normalizes within `[0, 360)` and succeeds cleanly.
    let mut neg_zero = sidewinder_server::street::read::<SnapBody>(json!({"point": [0.0, 0.0005], "maxDistance": 25})).unwrap();
    neg_zero.heading = Some(-0.0);
    assert!(app.snap(&neg_zero).is_ok());

    let mut direct = sidewinder_server::street::read::<SnapBody>(json!({"point": [0.0, 0.0005], "maxDistance": 25})).unwrap();
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        direct.heading = Some(v);
        direct.heading_tolerance = None;
        assert_eq!(app.snap(&direct).unwrap_err().status, 400);
        direct.heading = Some(0.0);
        direct.heading_tolerance = Some(v);
        assert_eq!(app.snap(&direct).unwrap_err().status, 400);
    }
}

#[tokio::test]
async fn heading_works_with_walk_sides_car_profiles_and_multi_leg_stops() {
    use sidewinder_core::car::CarWay;
    // Build a walkable+drivable version of divided_graph so walk (sides: true) can circulate too.
    let mut nodes = vec![
        [1000, 0],
        [1000, 20000],
        [-1000, 20000],
        [-1000, 0],
        [1000, 10000],
        [20000, 10000],
        [20000, 20000],
        [20000, 0],
    ];
    for k in 0..210 {
        nodes.push([20000 + (k + 1) * 500, 0]);
    }
    let mut n = support::Network::new(&nodes);
    n.edge(0, 4);
    n.edge(4, 1);
    n.edge(2, 3);
    n.edge(1, 2);
    n.edge(3, 0);
    n.edge(4, 5);
    n.edge(5, 6);
    n.edge(6, 1);
    n.edge(5, 7);
    n.edge(7, 0);
    for k in 0..209 {
        n.edge(8 + k, 9 + k);
    }
    n.edge(7, 8);
    let mut g = n.build();
    let car_ways: Vec<CarWay> = (0..g.n_ways())
        .map(|_| CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        })
        .collect();
    g.car_ways = Box::leak(car_ways.into_boxed_slice());
    let app = Arc::new(App::new(Box::leak(Box::new(g))));

    // Walk with sides: true + heading on two-way street (7 <-> 0).
    let (st, walk) = call(
        app.clone(),
        "route",
        json!({
            "mode": "walk",
            "sides": true,
            "waypoints": [
                {"point": [0.0010, 0.0], "heading": 90, "headingTolerance": 30},
                [0.0005, 0.0]
            ]
        }),
        None,
    )
    .await;
    assert_eq!(st, 200, "{walk}");
    let coords = walk["geometry"]["coordinates"].as_array().unwrap();
    assert!(coords[1][0].as_f64().unwrap() > coords[0][0].as_f64().unwrap(), "{coords:?}");

    // Car fastest & fewer-turns with heading.
    for profile in ["fastest", "fewer-turns"] {
        let (st, car) = call(
            app.clone(),
            "route",
            json!({
                "mode": "car",
                "profile": profile,
                "waypoints": [
                    {"point": [0.0010, 0.0], "heading": 90, "headingTolerance": 30},
                    [0.0005, 0.0]
                ]
            }),
            None,
        )
        .await;
        assert_eq!(st, 200, "{profile}: {car}");
        let coords = car["geometry"]["coordinates"].as_array().unwrap();
        assert!(coords[1][0].as_f64().unwrap() > coords[0][0].as_f64().unwrap(), "{profile}: {coords:?}");
    }

    // Multi-leg route [A, B_with_heading, C].
    let (st, multi) = call(
        app,
        "route",
        json!({
            "waypoints": [
                [0.0005, 0.0],
                {"point": [0.0010, 0.0], "heading": 90, "headingTolerance": 30},
                [0.0015, 0.0]
            ]
        }),
        None,
    )
    .await;
    assert_eq!(st, 200, "{multi}");
    assert!(multi["distance"].as_f64().unwrap() > 100.0, "{multi}");
}
