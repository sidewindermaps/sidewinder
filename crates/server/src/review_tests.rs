use super::*;
use crate::admission::run;
use crate::matrix::{REACH_CAP_CHECKS, reach_needs_capped_search};
use sidewinder_core::graph;
use sidewinder_core::search::{Search, SearchControl, Tree};
use std::sync::{Barrier, OnceLock};

fn cap_app() -> App {
    let mut n = crate::support::shortcut_network(2000.0);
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
    App::new(Box::leak(Box::new(n.build())))
}
fn ends(app: &App) -> ([f64; 2], [f64; 2]) {
    let g = app.maps[0].g;
    (crate::support::at(g, 0, 0.5).point, crate::support::at(g, 2, 0.5).point)
}
#[test]
fn cap_retries_do_not_add_cached_weight_arrays() {
    let app = cap_app();
    let map = &app.maps[0];
    let calm = map.metric(&Params::builtin("safer", None).unwrap());
    map.metric(&Params::builtin("direct", None).unwrap());
    let count = || map.metrics.lock().unwrap().values().filter_map(|m| m.get()).filter(|m| m.is_cached()).count();
    let before = count();
    let (a, b) = ends(&app);
    let (route, retry) = map
        .search_capped_controlled(&calm, &map.snap(&calm, a).unwrap(), &map.snap(&calm, b).unwrap(), &SearchControl::default())
        .unwrap();
    assert!(route.distance < 2200.0);
    assert!(retry.p.distance_influence > calm.p.distance_influence);
    assert_eq!(count(), before, "request retries must stay lazy");
}

#[test]
fn calm_cap_retries_keep_request_costs_and_reach_agrees() {
    let app = cap_app();
    let map = &app.maps[0];
    let p = Params::builtin("safer", None).unwrap();
    let a = crate::support::at(map.g, 0, 0.5);
    let b = crate::support::at(map.g, 2, 0.5);
    // The long quiet way round forces a cap retry; the start's charge cannot
    // be avoided and must still be present on that retry and in its weight.
    let avoid: Avoid = serde_json::from_value(json!([{"id":"start","point":a.point,"radius":1,"penalty":120}])).unwrap();
    let resolved = avoid.resolve(map, &p);
    let (route, retry) = map.search_capped_controlled(&resolved.metric, &a, &b, &SearchControl::default()).unwrap();
    assert!(retry.p.distance_influence > p.distance_influence);
    let retry_base = Metric::lazy(map.g, retry.p.clone());
    crate::support::close(f64::from(retry.weight(a.edge * 2) - retry_base.weight(a.edge * 2)), 120.0, "cap keeps overlay");
    let found = Search::new(map.g).route(map.g, &retry, &a, &b).unwrap();
    crate::support::close(f64::from(route.weight), f64::from(found.weight), "cap retry weight");
    let body = json!({"waypoints":[a.point,b.point],"avoid":[{"id":"start","point":a.point,"radius":1}]});
    let answer = app.route(&crate::street::read(body.clone()).unwrap()).unwrap();
    assert_eq!(answer["avoid"], json!({"matched":["start"],"used":["start"]}));
    let reach = app
        .matrix(&crate::street::read(json!({"from":a.point,"to":[b.point],"maxDuration":3600,"avoid":body["avoid"]})).unwrap())
        .unwrap();
    assert_eq!(reach["results"][0]["distance"].as_f64(), answer["distance"].as_f64());
    assert_eq!(reach["results"][0]["duration"].as_f64(), answer["duration"].as_f64());
    assert_eq!(reach["avoid"], json!({"matched":["start"]}));
}

#[test]
fn detours_and_reach_choose_the_penalized_streets_without_adding_travel_time() {
    let app = cap_app();
    let map = &app.maps[0];
    let (a, b) = ends(&app);
    let hazard = crate::support::at(map.g, 1, 0.5).point;
    let avoid = json!([{"id":"busy-shortcut","point":hazard,"radius":1,"penalty":3600}]);
    let request = json!({"from":a,"to":b,"stops":[hazard,b],"profile":"direct","maxExtraDuration":1800});
    let before = app.detours(&crate::street::read(request.clone()).unwrap()).unwrap();
    let mut request = request;
    request["avoid"] = avoid.clone();
    let after = app.detours(&crate::street::read(request).unwrap()).unwrap();
    assert!(after["distance"].as_f64() > before["distance"].as_f64());
    assert_eq!(after["avoid"], json!({"matched":["busy-shortcut"],"used":[]}));
    let r = app
        .route(&crate::street::read(json!({"waypoints":[a,b],"profile":"direct","avoid":avoid})).unwrap())
        .unwrap();
    let reach = app
        .matrix(&crate::street::read(json!({"from":a,"to":[b],"profile":"direct","avoid":avoid,"maxDuration":3600})).unwrap())
        .unwrap();
    assert_eq!(reach["results"][0]["distance"].as_f64(), r["distance"].as_f64());
    assert_eq!(reach["results"][0]["duration"].as_f64(), r["duration"].as_f64());
    assert_eq!(after["duration"].as_f64(), r["duration"].as_f64());
    // Hypothetical stops use both tree directions and their unpenalized times.
    assert!(after["stops"][0].is_object());
    assert_eq!(after["stops"][1], json!({"extraDistance":0.0,"extraDuration":0.0}));
}
#[test]
fn concurrent_metric_initialization_builds_once_per_key() {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    let g = G.get_or_init(|| {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
        Box::leak(Box::new(sidewinder_build::build(ex, None).unwrap().0))
    });
    let map = Map::new(g);
    let barrier = Barrier::new(8);
    let metrics = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    map.metric(&Params::builtin("safer", None).unwrap())
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    assert!(
        metrics.iter().all(|m| Arc::ptr_eq(m, &metrics[0])),
        "every caller receives the single initialized metric"
    );
}
#[test]
fn reach_agrees_with_capped_route_and_detours_keeps_uncapped_base() {
    let app = cap_app();
    let (a, b) = ends(&app);
    let r = app.route(&crate::street::read(json!({"waypoints": [a,b]})).unwrap()).unwrap();
    let d = app
        .detours(&crate::street::read(json!({"from": a, "to": b, "stops": [b], "maxExtraDuration": 0})).unwrap())
        .unwrap();
    let (rt, dt) = (r["duration"].as_f64().unwrap(), d["duration"].as_f64().unwrap());
    assert!(dt > rt * 2.0, "{r} {d}");
    let reach = app
        .matrix(&crate::street::read(json!({"from": a, "to": [b], "maxDuration": (rt+dt)/2.0})).unwrap())
        .unwrap();
    assert_eq!(reach["results"][0]["duration"].as_f64(), r["duration"].as_f64(), "{reach}");
    assert_eq!(reach["results"][0]["distance"].as_f64(), r["distance"].as_f64());
    assert!(d["stops"][0].is_object());
}

/// A reach point gets /route's capped search only where the cap could matter:
/// the tree's route is longer than the cap times the straight line, or the tree
/// didn't reach it but a straight line at 30 km/h (15 on foot) could in time.
#[test]
fn reach_searches_only_points_a_capped_route_could_change() {
    let calm = Params::builtin("safer", None).unwrap();
    assert_eq!(calm.detour_cap, 2.0);
    assert!(!reach_needs_capped_search(&calm, Some(1900.0), 1000.0, 600.0), "under the cap");
    assert!(reach_needs_capped_search(&calm, Some(2100.0), 1000.0, 600.0), "over it");
    assert!(reach_needs_capped_search(&calm, None, 4900.0, 600.0), "30 km/h could make it");
    assert!(!reach_needs_capped_search(&calm, None, 5100.0, 600.0), "nothing could");
    let walk = Params { foot: true, ..calm.clone() };
    assert!(reach_needs_capped_search(&walk, None, 2400.0, 600.0));
    assert!(!reach_needs_capped_search(&walk, None, 2600.0, 600.0));
    let uncapped = Params { detour_cap: 0.0, ..calm };
    assert!(!reach_needs_capped_search(&uncapped, None, 10.0, 600.0));
}

/// Up to eight points needing the cap are each searched as /route would; past
/// that, every point keeps the one outward search's answer, so a chaser far
/// behind costs one search, and no answer is half one rule, half the other.
#[test]
fn many_capped_reach_points_keep_the_trees_answers() {
    let app = cap_app();
    let (a, b) = ends(&app);
    let reach = |n: usize| {
        let points: Vec<_> = (0..n).map(|_| b).collect();
        app.matrix(&crate::street::read(json!({"from": a, "to": points, "maxDuration": 3600.0})).unwrap())
            .unwrap()
    };
    let r = app.route(&crate::street::read(json!({"waypoints": [a, b]})).unwrap()).unwrap();
    let few = reach(REACH_CAP_CHECKS);
    let many = reach(REACH_CAP_CHECKS + 1);
    for p in few["results"].as_array().unwrap() {
        assert_eq!(
            (p["duration"].as_f64(), p["distance"].as_f64()),
            (r["duration"].as_f64(), r["distance"].as_f64()),
            "{few}"
        );
    }
    let first = &many["results"][0];
    assert!(first["distance"].as_f64() > r["distance"].as_f64(), "the tree's own, uncapped route: {many}");
    assert!(many["results"].as_array().unwrap().iter().all(|p| p == first), "{many}");
    let tree = app
        .matrix(&crate::street::read(json!({"from": a, "to": [b], "maxDuration": 3600.0, "profile": "safer"})).unwrap())
        .unwrap();
    assert!(
        many["meta"]["work"].as_u64() < tree["meta"]["work"].as_u64(),
        "no per-point searches: {many} {tree}"
    );
}

/// Reach leaves out points a straight line at `top_speed` can't reach in
/// time. That holds only while no stretch is faster: downhill riding, fast
/// ferries and every profile and rider setting included.
#[test]
fn no_stretch_is_faster_than_the_top_speed() {
    use sidewinder_core::kinds::Climb;
    let mut n = crate::support::Network::new(&[[0, 0], [100_000, 0], [200_000, 0], [300_000, 0], [400_000, 0]]);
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
                let p = crate::street::model(mode, profile, preferences, modifiers);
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
    let app = cap_app();
    let (a, b) = ends(&app);
    let g = app.maps[0].g;
    let far = crate::support::at(g, g.n_edges() as u32 - 1, 0.5).point;
    let straight = graph::haversine(a, far);
    let max_time = straight / top_speed(&Params::builtin("safer", None).unwrap()) * 0.9;
    let ask = |points: Vec<[f64; 2]>| {
        app.matrix(&crate::street::read(json!({"from": a, "to": points, "maxDuration": max_time})).unwrap())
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
    let mut west = crate::support::Network::new(&[[-900_200_000, y], [-900_100_000, y], [-900_000_000, y]]);
    west.edge(0, 1);
    west.edge(1, 2);
    let mut east = crate::support::Network::new(&[[-900_000_000, y + gap], [-899_900_000, y + gap], [-899_800_000, y + gap]]);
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
#[test]
fn a_ref_near_a_seam_ends_on_its_leg_s_map() {
    use crate::refs::{LookedUp, Lookup, Named, RefSource};
    struct Corner;
    impl RefSource for Corner {
        fn uses(&self, _id: &str) -> Option<crate::gates::Capability> {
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
    let app = app.with_ref_source(Arc::new(Corner));
    let at = |p: [f64; 2]| crate::Waypoint::Point(p.to_vec());
    let corner = || crate::Waypoint::Ref("corner".into());
    let (west, east) = (38.001, 38.00115);
    for (mut waypoints, i, want) in [
        (vec![at(points[0]), corner()], 1, west),
        (vec![corner(), at(points[2])], 0, east),
        (vec![at(points[0]), corner(), at(points[2])], 1, west),
        (vec![at(points[2]), corner()], 1, east),
    ] {
        let p = Params::builtin("safer", None).unwrap();
        app.resolve_refs(&mut waypoints, &p).unwrap();
        let end = waypoints[i].coords();
        assert!((end[1] - want).abs() < 1e-6, "{end:?}, not {want}");
        // And a route through it goes, ending there.
        let body = json!({"waypoints": waypoints.iter().map(|w| w.coords().to_vec()).collect::<Vec<_>>(), "profile": "safer"});
        let r = app.route(&crate::street::read(body).unwrap()).unwrap();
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
        let r = app
            .route(&crate::street::read(json!({"waypoints": points, "profile": "direct"})).unwrap())
            .unwrap();
        let mut sum = 0.0;
        for w in points.windows(2) {
            sum += app.route(&crate::street::read(json!({"waypoints": w, "profile": "direct"})).unwrap()).unwrap()["distance"]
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
    let err = app.route(&crate::street::read(json!({"waypoints": points})).unwrap()).unwrap_err();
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
            .route(&crate::street::read(json!({"waypoints":points,"profile":"direct","avoid":avoid})).unwrap())
            .unwrap();
        assert_eq!(crate::street::regions(&out), ["west", "east"]);
        assert_eq!(out["avoid"], json!({"matched":["east","west","seam"],"used":["east","west","seam"]}));
        let out = app
            .route(&crate::street::read(json!({"waypoints":[points[0],points[1],points[0]],"profile":"direct","avoid":avoid})).unwrap())
            .unwrap();
        assert_eq!(out["avoid"], json!({"matched":["west","seam"],"used":["west","seam"]}));
    }
}

#[test]
fn exhausted_trees_are_errors_instead_of_null_points_or_stops() {
    let app = cap_app();
    let (a, b) = ends(&app);
    let control = SearchControl {
        max_settled: 3,
        ..SearchControl::default()
    };
    let err = app
        .matrix_controlled(
            &crate::street::read(json!({"from": a, "to": [b], "profile": "direct", "maxDuration": 10000})).unwrap(),
            &control,
        )
        .unwrap_err();
    assert_eq!(err.code, "search_exhausted");
    // Same-edge base route takes no search; the tree still has plenty to explore.
    let err = app
        .detours_controlled(
            &crate::street::read(json!({"from": a, "to": a, "stops": [b], "maxExtraDuration": 10000})).unwrap(),
            &control,
        )
        .unwrap_err();
    assert_eq!(err.code, "search_exhausted");
}

#[tokio::test]
async fn dropping_running_request_cancels_tree_and_releases_worker() {
    let app = Arc::new(cap_app().with_workers(1));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(run(app.clone(), "tree cancellation".into(), move |app, control| {
        let g = app.maps[0].g;
        let m = Metric::lazy(g, Params::builtin("direct", None).unwrap());
        let mut tree = Tree::new(g);
        tree.control = control.clone();
        started_tx.send(()).unwrap();
        loop {
            tree.forward_time(g, &m, &crate::support::at(g, 0, 0.5), 1e9);
            if tree.result() == Err(SearchStopped::Cancelled) {
                break;
            }
        }
        done_tx.send(()).unwrap();
        Err(stopped(SearchStopped::Cancelled))
    }));
    started_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), done_rx)
        .await
        .expect("cancelled tree finishes promptly")
        .unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), app.admission.search.clone().acquire_owned())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
}
