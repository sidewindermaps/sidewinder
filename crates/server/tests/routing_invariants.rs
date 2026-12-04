//! Routing invariants across maps, seams, avoid areas, top-speed pruning and
//! ref placement through the public server API.
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_server::refs::{LookedUp, Lookup, Named, RefSource};
use sidewinder_server::{App, Coverage, Map, Problem, router, street, top_speed};
use std::sync::Arc;
use tower::ServiceExt;

fn cap_graph() -> &'static Graph {
    let mut n = support::shortcut_network(2000.0);
    // A connected stub puts this tiny fixture above the production island threshold.
    let mut previous = 0;
    for k in 0..200 {
        let mut point = n.nodes[0];
        point[0] -= (k + 1) * 100;
        let next = n.nodes.len() as u32;
        n.nodes.push(point);
        n.flags.push(0);
        n.edge(previous, next);
        previous = next;
    }
    Box::leak(Box::new(n.build()))
}

fn ends(g: &Graph) -> ([f64; 2], [f64; 2]) {
    (support::at(g, 0, 0.5).point, support::at(g, 2, 0.5).point)
}

#[test]
fn detours_and_reach_choose_the_penalized_streets_without_adding_travel_time() {
    let g = cap_graph();
    let app = App::new(g);
    let (a, b) = ends(g);
    let hazard = support::at(g, 1, 0.5).point;
    let avoid = json!([{"id":"busy-shortcut","point":hazard,"radius":1,"penalty":3600}]);
    let request = json!({"from":a,"to":b,"stops":[hazard,b],"profile":"direct","maxExtraDuration":1800});
    let before = app.detours(&street::read(request.clone()).unwrap()).unwrap();
    let mut request = request;
    request["avoid"] = avoid.clone();
    let after = app.detours(&street::read(request).unwrap()).unwrap();
    assert!(after["distance"].as_f64() > before["distance"].as_f64());
    assert_eq!(after["avoid"], json!({"matched":["busy-shortcut"],"used":[]}));
    let r = app
        .route(&street::read(json!({"waypoints":[a,b],"profile":"direct","avoid":avoid})).unwrap())
        .unwrap();
    let reach = app
        .matrix(&street::read(json!({"from":a,"to":[b],"profile":"direct","avoid":avoid,"maxDuration":3600})).unwrap())
        .unwrap();
    assert_eq!(reach["results"][0]["distance"].as_f64(), r["distance"].as_f64());
    assert_eq!(reach["results"][0]["duration"].as_f64(), r["duration"].as_f64());
    assert_eq!(after["duration"].as_f64(), r["duration"].as_f64());
    // Hypothetical stops use both tree directions and their unpenalized times.
    assert!(after["stops"][0].is_object());
    assert_eq!(after["stops"][1], json!({"extraDistance":0.0,"extraDuration":0.0}));
}

#[test]
fn reach_agrees_with_capped_route_and_detours_keeps_uncapped_base() {
    let g = cap_graph();
    let app = App::new(g);
    let (a, b) = ends(g);
    let r = app.route(&street::read(json!({"waypoints": [a, b]})).unwrap()).unwrap();
    let d = app
        .detours(&street::read(json!({"from": a, "to": b, "stops": [b], "maxExtraDuration": 0})).unwrap())
        .unwrap();
    let (rt, dt) = (r["duration"].as_f64().unwrap(), d["duration"].as_f64().unwrap());
    assert!(dt > rt * 2.0, "{r} {d}");
    let reach = app
        .matrix(&street::read(json!({"from": a, "to": [b], "maxDuration": (rt + dt) / 2.0})).unwrap())
        .unwrap();
    assert_eq!(reach["results"][0]["duration"].as_f64(), r["duration"].as_f64(), "{reach}");
    assert_eq!(reach["results"][0]["distance"].as_f64(), r["distance"].as_f64());
    assert!(d["stops"][0].is_object());
}

/// Reach leaves out points a straight line at `top_speed` can't reach in
/// time. That holds only while no stretch is faster: downhill riding, fast
/// ferries and every profile and rider setting included.
#[test]
fn no_stretch_is_faster_than_the_top_speed() {
    use sidewinder_core::kinds::Climb;
    let mut n = support::Network::new(&[[0, 0], [100_000, 0], [200_000, 0], [300_000, 0], [400_000, 0]]);
    let steep = Climb {
        up: 0.0,
        down: 8.0,
        avg_slope: -8.0,
        max_up_fwd: 0.0,
        max_up_bwd: 8.0,
    };
    let fast = n.edge(0, 1);
    fast.way.bike_speed_fwd = 18.0;
    fast.way.bike_speed_bwd = 18.0;
    fast.climb = steep;
    let ferry = n.edge(1, 2);
    ferry.way.flags |= graph::W_FERRY;
    ferry.way.bike_speed_fwd = 10.0; // ten seconds for over a kilometre: 400 km/h as tagged
    let alley = n.edge(2, 3);
    alley.riding_speed = Some((18.0, 18.0));
    alley.climb = steep;
    n.edge(3, 4).way.road_class = sidewinder_core::kinds::RoadClass::Footway as u8;
    let g = Box::leak(Box::new(n.build()));
    for (mode, profiles) in [
        ("bike", &["safer", "direct", "explore", "scofflaw"][..]),
        ("walk", &["chill", "direct", "explore"][..]),
    ] {
        for profile in profiles {
            let (all, alleys) = if mode == "bike" {
                (json!({"newRider": true, "cargo": true}), json!({"alleys": 3.3}))
            } else {
                (json!({"stepFree": true}), json!({}))
            };
            for (preferences, modifiers) in [
                (json!({}), json!({})),
                (
                    {
                        let mut p = alleys.clone();
                        p["hills"] = json!(5);
                        p
                    },
                    all,
                ),
                (
                    {
                        let mut p = alleys.clone();
                        p["hills"] = json!(0.2);
                        p
                    },
                    json!({}),
                ),
            ] {
                let mut body = json!({"mode": mode, "profile": profile, "preferences": preferences, "modifiers": modifiers});
                let p = street::choice(body.as_object_mut().unwrap(), street::Endpoint::Route, None).unwrap().params;
                let m = Metric::lazy(g, p.clone());
                for de in 0..g.n_edges() as u32 * 2 {
                    if m.usable(de) {
                        let speed = f64::from(g.edge_len[(de >> 1) as usize]) / f64::from(m.seconds(de));
                        assert!(speed <= top_speed(&p) * 1.0001, "{mode} {profile} {de}: {:.1} km/h", speed * 3.6);
                    }
                }
            }
        }
    }
}

/// Points out of reach in a straight line answer null without a search, and
/// leave the other points' answers as they were.
#[test]
fn reach_points_beyond_a_straight_line_cost_no_search() {
    let g = cap_graph();
    let app = App::new(g);
    let (a, b) = ends(g);
    let far = support::at(g, g.n_edges() as u32 - 1, 0.5).point;
    let straight = graph::haversine(a, far);
    let max_time = straight / top_speed(&Params::builtin("safer", None).unwrap()) * 0.9;
    let ask = |points: Vec<[f64; 2]>| {
        app.matrix(&street::read(json!({"from": a, "to": points, "maxDuration": max_time})).unwrap())
            .unwrap()
    };
    let alone = ask(vec![far]);
    assert!(alone["results"][0].is_null());
    assert_eq!(alone["meta"]["work"], 0, "{alone}");
    let both = ask(vec![b, far]);
    let near = ask(vec![b]);
    assert_eq!(both["results"][0], near["results"][0]);
    assert!(both["results"][1].is_null());
}

fn seam_app(gap: i32, reverse: bool) -> (App, Vec<[f64; 2]>) {
    let y = 380_010_000;
    let mut west = support::Network::new(&[[-900_200_000, y], [-900_100_000, y], [-900_000_000, y]]);
    west.edge(0, 1);
    west.edge(1, 2);
    let mut east = support::Network::new(&[[-900_000_000, y + gap], [-899_900_000, y + gap], [-899_800_000, y + gap]]);
    // Different geometries and edge directions. Edge 0 in the east can have
    // exactly the reverse directed ID of the west's last edge, despite going east.
    if reverse {
        east.edge(2, 1);
        east.edge(1, 0);
    } else {
        east.edge(0, 1);
        east.edge(1, 2);
    }
    for n in [&mut west, &mut east] {
        let mut previous = 1;
        for k in 0..200 {
            let mut point = n.nodes[1];
            point[1] -= (k + 1) * 100;
            let next = n.nodes.len() as u32;
            n.nodes.push(point);
            n.flags.push(0);
            n.edge(previous, next);
            previous = next;
        }
    }
    let covers = |a, b| Coverage::from_rows(0.01, &[[3800, a, b]]);
    let west = Map::new(Box::leak(Box::new(west.build())))
        .with_region("west")
        .with_coverage(covers(-9002, -9000));
    let east = Map::new(Box::leak(Box::new(east.build())))
        .with_region("east")
        .with_coverage(covers(-9000, -8998));
    (
        App::of(west).with_map(east),
        vec![[-90.015, 38.001], [-90.0, 38.001], [-89.985, 38.001 + gap as f64 * 1e-7]],
    )
}

/// A stop given by ref ends on the map of the leg that arrives at it (the
/// first stop, of the leg that leaves it), not on the map that owns it.
#[tokio::test]
async fn a_ref_near_a_seam_ends_on_its_leg_s_map() {
    struct Corner;
    impl RefSource for Corner {
        fn uses(&self, _id: &str) -> Option<sidewinder_server::gates::Capability> {
            None
        }
        fn look_up(&self, ids: &[&str]) -> Result<LookedUp, Problem> {
            let found = ids
                .iter()
                .map(|_| {
                    Lookup::Found(Named {
                        kind: "address".into(),
                        name: "Corner".into(),
                        label: "Corner".into(),
                        // Nearer east's street, 16.7 m north of west's.
                        point: [-90.0, 38.0011],
                        street: None,
                    })
                })
                .collect();
            Ok(LookedUp {
                found,
                meta: Default::default(),
                credits: Vec::new(),
            })
        }
    }
    let (app, points) = seam_app(1500, false);
    let app = Arc::new(app.with_ref_source(Arc::new(Corner)));
    let (west, east) = (38.001, 38.00115);
    let corner = || json!({"ref": "corner"});
    for (waypoints, want) in [
        (json!([points[0], corner()]), west),
        (json!([corner(), points[2]]), east),
        (json!([points[0], corner(), points[2]]), west),
        (json!([points[2], corner()]), east),
    ] {
        let req = Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(json!({"waypoints": waypoints, "profile": "safer"}).to_string()))
            .unwrap();
        let response = router(app.clone()).oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
        let r: Value = serde_json::from_slice(&bytes).unwrap();
        let resolved_y = r["refs"].as_array().unwrap().iter().find(|s| s["ref"] == "corner").unwrap()["access"]["point"][1]
            .as_f64()
            .unwrap();
        assert!((resolved_y - want).abs() < 1e-6, "resolved {resolved_y}, not {want}: {r}");
        assert!(
            r["geometry"]["coordinates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| (c[1].as_f64().unwrap() - want).abs() < 1.1e-5),
            "{r}"
        );
    }
}

#[test]
fn distinct_maps_keep_transfer_geometry_distance_and_local_edge_identity() {
    for reverse in [false, true] {
        let (app, points) = seam_app(1500, reverse); // 16.7 m apart
        let r = app.route(&street::read(json!({"waypoints": points, "profile": "direct"})).unwrap()).unwrap();
        let mut sum = 0.0;
        for w in points.windows(2) {
            sum += app.route(&street::read(json!({"waypoints": w, "profile": "direct"})).unwrap()).unwrap()["distance"]
                .as_f64()
                .unwrap();
        }
        let a = [-90.0, 38.001];
        let b = [-90.0, 38.00115];
        let coords = r["geometry"]["coordinates"].as_array().unwrap();
        for p in [a, b] {
            assert!(
                coords
                    .iter()
                    .any(|v| (v[0].as_f64().unwrap() - p[0]).abs() < 1e-7 && (v[1].as_f64().unwrap() - p[1]).abs() < 1e-7),
                "missing transfer point {p:?}: {r}"
            );
        }
        assert!(
            (r["distance"].as_f64().unwrap() - sum - graph::haversine(a, b)).abs() <= 2.0,
            "transfer distance: {r}"
        );
        let steps = r["steps"].as_array().unwrap();
        assert!(!steps.iter().any(|s| s["maneuver"] == "uTurn"), "different graphs' IDs aren't turns: {r}");
        // The transfer is part of the next leg's first step: no instruction of its own.
        assert!(!steps.iter().any(|s| s["text"].as_str().unwrap_or("").contains("map")), "{r}");
        let total: f64 = steps.iter().map(|s| s["distance"].as_f64().unwrap()).sum();
        assert!((total - r["distance"].as_f64().unwrap()).abs() <= 2.0, "steps add up to the trip: {r}");
        for w in steps.windows(2) {
            assert!(w[1]["from"] == w[0]["to"], "steps cover the line without gaps: {r}");
        }
    }
}

#[test]
fn distant_region_snaps_are_rejected() {
    let (app, points) = seam_app(10_000, false); // 111 m apart
    let err = app.route(&street::read(json!({"waypoints": points})).unwrap()).unwrap_err();
    assert_eq!(err.code, "disconnected_maps");
    assert!(err.message.contains("50"));
}

#[test]
fn avoid_resolves_per_map_and_keeps_request_order_across_legs() {
    for reverse in [false, true] {
        let (app, points) = seam_app(1500, reverse);
        let avoid = json!([
            {"id":"east","point":[-89.995,38.00115],"radius":1},
            {"id":"ignored","point":[-90.01,38.001],"mode":"walk"},
            {"id":"west","point":[-90.01,38.001],"radius":1,"penalty":0},
            {"id":"neither","point":[0,0]},
            {"id":"seam","point":[-90.0,38.001075],"radius":15}
        ]);
        let out = app
            .route(&street::read(json!({"waypoints":points,"profile":"direct","avoid":avoid})).unwrap())
            .unwrap();
        let regions: Vec<_> = out["meta"]["maps"].as_array().unwrap().iter().map(|m| m["region"].as_str().unwrap()).collect();
        assert_eq!(regions, ["west", "east"]);
        assert_eq!(out["avoid"], json!({"matched":["east","west","seam"],"used":["east","west","seam"]}));
        let out = app
            .route(&street::read(json!({"waypoints":[points[0],points[1],points[0]],"profile":"direct","avoid":avoid})).unwrap())
            .unwrap();
        assert_eq!(out["avoid"], json!({"matched":["west","seam"],"used":["west","seam"]}));
    }
}
