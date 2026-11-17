//! Adversarial isochrone regressions from the isochrone review of c8fd28f
//! (reach review), brought over
//! and passing: an area across the antimeridian keeps its start, an area at a
//! pole stays on Earth, a shorter band stays inside a longer one, and hostile
//! bands are refused. Its two reach reproducers stay with their own tracking.
//! Then the second isochrone review: the capped
//! search's times against a finished tree's, with ferries and every rider
//! setting; bands still nested once rounded (fixed, no longer ignored); awkward
//! starts. And the second review's Calm finding: places Calm's distance cap
//! reroutes in time are inside their band.
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

use serde_json::json;
use sidewinder_core::isochrone::{Polygon, Shape, areas};
use sidewinder_server::App;

const SHAPE: Shape = sidewinder_server::isochrone::BIKE;

fn inside(r: &[[f64; 2]], p: [f64; 2]) -> bool {
    let mut inside = false;
    for w in r.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) {
            inside = !inside;
        }
    }
    inside
}

fn contained(polygons: &[Polygon], p: [f64; 2]) -> bool {
    polygons.iter().any(|poly| inside(&poly[0], p) && !poly[1..].iter().any(|r| inside(r, p)))
}

fn app_on_street(p: [f64; 2]) -> App {
    let nodes = [[p[0] - 0.0001, p[1]], [p[0] + 0.0001, p[1]]].map(|p| p.map(|x| (x * 1e7).round() as i32));
    let mut n = support::Network::new(&nodes);
    for _ in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        n.edge(0, 1);
    }
    App::new(Box::leak(Box::new(n.build())))
}

#[test]
fn antimeridian_band_keeps_its_start() {
    let p = [179.9998, 0.0];
    let app = app_on_street(p);
    let answer = app
        .isochrone(&sidewinder_server::street::read(json!({"from": p, "bands": [1]})).unwrap())
        .unwrap();
    let polygons: Vec<Polygon> = serde_json::from_value(answer["bands"][0]["area"]["coordinates"].clone()).unwrap();
    assert!(contained(&polygons, p), "the polygon must contain its reachable start: {answer}");
    assert!(polygons.iter().flatten().flatten().all(|q| (-180.0..=180.0).contains(&q[0])));
}

#[test]
fn polar_band_stays_on_earth() {
    let p = [0.0, 89.9999];
    let app = app_on_street(p);
    let answer = app
        .isochrone(&sidewinder_server::street::read(json!({"from": p, "bands": [1]})).unwrap())
        .unwrap();
    let polygons: Vec<Polygon> = serde_json::from_value(answer["bands"][0]["area"]["coordinates"].clone()).unwrap();
    let max_lat = polygons.iter().flatten().flatten().map(|p| p[1]).fold(-90.0, f64::max);
    assert!(max_lat <= 90.0, "latitude {max_lat} is outside Earth");
    assert!(contained(&polygons, p), "and keeps its start: {answer}");
}

#[test]
fn shorter_band_is_contained_by_longer_band() {
    // Two timed samples 25 m apart. Both bands share the same raster coordinates.
    let points = [([-90.2, 38.6], 0.0), ([-90.2, 38.60022483025316], 100.0)];
    let a = areas(&points, &[0..1, 1..2], &[], &[60.0, 120.0], &SHAPE);
    // Witnesses on a 5 m lattice over the shorter band: every one inside it is inside the longer.
    let mut tried = 0;
    for i in -60..=60 {
        for j in -60..=60 {
            let w = [-90.2 + f64::from(i) * 5.0 / 87_000.0, 38.6 + f64::from(j) * 5.0 / 111_195.0];
            if contained(&a[0], w) {
                tried += 1;
                assert!(contained(&a[1], w), "longer band must retain the shorter band's interior: {w:?}");
            }
        }
    }
    assert!(tried > 100);
    // The review's own witness, which once fell outside the longer band.
    let witness = [-90.20114801149425, 38.599824236701295];
    assert!(!contained(&a[0], witness) || contained(&a[1], witness));
}

#[test]
fn hostile_isochrone_bands_are_rejected_and_duplicates_are_stable() {
    let p = [-90.2, 38.6];
    let app = app_on_street(p);
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.0, 3601.0] {
        let mut body: sidewinder_server::IsochroneBody = sidewinder_server::street::read(json!({"from": p})).unwrap();
        body.bands = vec![value];
        assert_eq!(app.isochrone(&body).unwrap_err().status, 400);
    }
    let answer = app
        .isochrone(&sidewinder_server::street::read(json!({"from": p, "bands": [1200, 600, 1200]})).unwrap())
        .unwrap();
    assert_eq!(answer["bands"][0], answer["bands"][2]);
    assert_eq!(answer["bands"][1]["duration"], 600);
}

/// Compare the capped sampler against the completed preference search, including
/// fast ferries and all API rider switches. The oracle is the uncapped tree, not
/// the direction-only reference: walking sides retain their production default.
#[test]
fn capped_times_bound_completed_routes_with_ferries_and_rider_settings() {
    use sidewinder_core::cost::Metric;
    use sidewinder_core::graph;
    use sidewinder_core::search::{Sampling, Tree};
    let mut nodes = Vec::new();
    for y in 0..8 {
        for x in 0..8 {
            nodes.push([-900_000_000 + x * 30_000, 380_000_000 + y * 30_000]);
        }
    }
    let mut n = support::Network::new(&nodes);
    for y in 0..8 {
        for x in 0..8 {
            let a = y * 8 + x;
            for b in [(x < 7).then_some(a + 1), (y < 7).then_some(a + 8)].into_iter().flatten() {
                let e = n.edge(a, b);
                match (a + b) % 5 {
                    0 => {
                        e.way.flags |= graph::W_FERRY;
                        e.way.bike_speed_fwd = 1.0; // Deliberately tags a ferry faster than the clamp.
                    }
                    1 => {
                        e.way.road_class = sidewinder_core::kinds::RoadClass::Primary as u8;
                        e.way.level = sidewinder_core::kinds::BUSY;
                        e.way.maxspeed_fwd = 80.0;
                        e.way.maxspeed_bwd = 80.0;
                    }
                    2 => e.way.road_class = sidewinder_core::kinds::RoadClass::Cycleway as u8,
                    3 => e.way.road_class = sidewinder_core::kinds::RoadClass::Steps as u8,
                    _ => {}
                }
            }
        }
    }
    let g = n.build();
    let mut compared = 0;
    let mut bounded = 0;
    for source_edge in [0, 3] {
        let src = support::at(&g, source_edge, 0.25);
        for mode in ["bike", "walk"] {
            let profiles: &[&str] = if mode == "bike" {
                &["safer", "direct", "explore", "scofflaw"]
            } else {
                &["chill", "direct", "explore"]
            };
            for &profile in profiles {
                for switches in 0..16 {
                    for hills in ["any", "avoid", "seek"] {
                        let walk = mode == "walk";
                        let mut prefs = serde_json::Map::new();
                        match hills {
                            "avoid" => _ = prefs.insert("hills".into(), json!(if walk { 0.45 } else { 0.2 })),
                            "seek" => _ = prefs.insert("hills".into(), json!(5)),
                            _ => {}
                        }
                        if switches & 8 != 0 && !walk && profile != "direct" {
                            prefs.insert("alleys".into(), json!(3.3));
                        }
                        let modifiers = sidewinder_core::preferences::Modifiers {
                            new_rider: !walk && switches & 1 != 0,
                            cargo: !walk && switches & 2 != 0,
                            step_free: walk && switches & 4 != 0,
                        };
                        let p = sidewinder_core::preferences::resolve(mode, Some(profile), Some(&serde_json::Value::Object(prefs)), modifiers)
                            .unwrap()
                            .params;
                        let sampling = Sampling {
                            seconds: 120.0,
                            step: 25.0,
                            top_speed: sidewinder_server::top_speed(&p),
                            margin: 0.0,
                        };
                        let m = Metric::lazy(&g, p);
                        let mut full = Tree::new(&g);
                        full.forward(&g, &m, &src, src.point, f32::INFINITY);
                        let mut capped = Tree::new(&g);
                        capped.forward_time_capped(&g, &m, &src, sampling.seconds, 1.5, usize::MAX);
                        let mut samples = std::collections::HashMap::new();
                        capped
                            .timed_streets(
                                &g,
                                &m,
                                &src,
                                sampling,
                                None,
                                |edge, ts| {
                                    for (k, t) in ts.iter().enumerate() {
                                        samples.insert((edge, k), *t);
                                    }
                                },
                                |_| {},
                            )
                            .unwrap();
                        full.timed_streets(
                            &g,
                            &m,
                            &src,
                            sampling,
                            None,
                            |edge, ts| {
                                for (k, t) in ts.iter().enumerate().filter(|(_, t)| t.time <= sampling.seconds) {
                                    assert!(t.exact, "the uncapped oracle must have finalized this point");
                                    let bound = samples.get(&(edge, k)).expect("an in-time street must be sampled");
                                    assert!(
                                        bound.time <= t.time + 0.01,
                                        "{mode}/{profile}/{switches}/{hills}, edge {edge} at {}: bound {} > full {}",
                                        t.frac,
                                        bound.time,
                                        t.time
                                    );
                                    compared += 1;
                                    bounded += usize::from(!bound.exact);
                                }
                            },
                            |_| {},
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
    assert!(compared > 10_000 && bounded > 50, "{compared} comparisons, {bounded} lower bounds");
    eprintln!("{compared} comparisons, {bounded} lower bounds");
}

/// Second review: rounding to 1e-5 degrees after the outlines were
/// checked let one band's edge cross another's by 0.0024 m². The check is now
/// made on the rounded points, as served.
#[test]
fn rounded_walking_bands_remain_nested() {
    let points = [
        ([-89.99620689655173, 38.005216061873284], 96.86764),
        ([-89.9951724137931, 38.00530599397455], 10.413757),
        ([-89.99701149425287, 38.00485633346823], 188.20078),
        ([-89.99609195402299, 38.00458653716444], 190.53409),
        ([-90.0, 38.00260803093664], 44.63041),
    ];
    let mut bands = areas(
        &points,
        &[0..1, 1..2, 2..3, 3..4, 4..5],
        &[],
        &[60.0, 120.0, 180.0],
        &sidewinder_server::isochrone::FOOT,
    );
    let witness = [-89.9965794007216, 38.00507964088398];
    // The joint simplifier is nested, on the lattice the API serves.
    assert!(!contained(&bands[1], witness) || contained(&bands[2], witness));
    for p in bands.iter_mut().flatten().flatten().flatten() {
        *p = p.map(|v| (v * 1e5).round() / 1e5);
    }
    assert!(contained(&bands[1], witness));
    assert!(contained(&bands[2], witness), "HTTP rounding must retain the smaller band's interior");
}

#[test]
fn ferry_terminal_bridge_island_and_motorway_starts() {
    use sidewinder_core::graph;
    use sidewinder_core::kinds::RoadClass;
    // Two landing streets and a separate island, each large enough to snap.
    let nodes = [
        [0, 0],
        [10_000, 0],
        [210_000, 0],
        [220_000, 0],
        [500_000, 0],
        [510_000, 0],
        [0, 10_000],
        [10_000, 10_000],
    ];
    for ferry in [false, true] {
        let mut n = support::Network::new(&nodes);
        for _ in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
            n.edge(0, 1);
            n.edge(2, 3);
            n.edge(4, 5);
        }
        let crossing = n.edge(1, 2);
        if ferry {
            crossing.way.flags |= graph::W_FERRY;
            crossing.way.bike_speed_fwd = 1.0;
        } else {
            crossing.way.flags |= graph::W_BRIDGE;
        }
        n.edge(6, 7).way.road_class = RoadClass::Motorway as u8;
        let app = App::new(Box::leak(Box::new(n.build())));
        for mode in ["bike", "walk"] {
            let from = [0.0005, 0.0];
            let answer = app
                .isochrone(&sidewinder_server::street::read(json!({"from":from,"mode":mode,"bands":[60,660,1800]})).unwrap())
                .unwrap();
            let bands: Vec<Vec<Polygon>> = answer["bands"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| serde_json::from_value(b["area"]["coordinates"].clone()).unwrap())
                .collect();
            assert!(bands.iter().all(|p| contained(p, from)));
            assert!(!contained(&bands[0], [0.0215, 0.0]));
            assert!(contained(&bands[2], [0.0215, 0.0]));
            assert!(bands.iter().all(|p| !contained(p, [0.0505, 0.0])));
            if ferry {
                assert!(contained(&bands[1], [0.0215, 0.0]));
                assert!(!contained(&bands[2], [0.011, 0.0]), "ferry water stays unshaded");
            }
            for from in [[0.0505, 0.0], [0.0005, 0.001]] {
                let a = app
                    .isochrone(&sidewinder_server::street::read(json!({"from":from,"mode":mode,"bands":[60]})).unwrap())
                    .unwrap();
                let p: Vec<Polygon> = serde_json::from_value(a["bands"][0]["area"]["coordinates"].clone()).unwrap();
                let snapped = [from[0], 0.0];
                assert!(contained(&p, snapped));
            }
        }
    }
    let mut tiny = support::Network::new(&[[0, 0], [10_000, 0]]);
    tiny.edge(0, 1);
    let app = App::new(Box::leak(Box::new(tiny.build())));
    let err = app
        .isochrone(&sidewinder_server::street::read(json!({"from":[0.0005,0.0]})).unwrap())
        .unwrap_err();
    assert_eq!(err.code, "not_near");
}

/// The second review's finding: across a river, Calm's own route goes round
/// to a quiet bridge, more than twice the straight line and twice Direct's
/// route, so /v1/route (and reach, asked a few points at a time) takes the
/// busy bridge instead, in time. The band must hold every place those answer
/// in time, and here some are places the tree alone puts out of time.
#[test]
fn calms_capped_routes_are_inside_their_bands() {
    use sidewinder_core::graph;
    use sidewinder_core::kinds::{BUSY, RoadClass};
    const N: i32 = 8;
    const STEP: i32 = 10_000; // 0.001 degrees, about 88 m east-west here
    const RIVER: i32 = 60_000; // 0.006 degrees, about 670 m
    let (x0, y0) = (-900_000_000, 380_000_000);
    // The south bank, the north bank, then blocks south of the south bank.
    let mut nodes: Vec<[i32; 2]> = (0..=N).map(|i| [x0 + i * STEP, y0]).collect();
    nodes.extend((0..=N).map(|i| [x0 + i * STEP, y0 + RIVER]));
    let rows = 12;
    for r in 1..=rows {
        nodes.extend((0..=N).map(|i| [x0 + i * STEP, y0 - r * STEP]));
    }
    let id = |row: i32, i: i32| -> u32 {
        (match row {
            0 => i,
            1 => N + 1 + i,
            r => (N + 1) * r + i,
        }) as u32
    };
    let mut n = support::Network::new(&nodes);
    for i in 0..N {
        n.edge(id(0, i), id(0, i + 1));
        n.edge(id(1, i), id(1, i + 1));
    }
    let bridge = n.edge(id(0, 0), id(1, 0));
    bridge.way.road_class = RoadClass::Primary as u8;
    bridge.way.level = BUSY;
    bridge.way.flags |= graph::W_BRIDGE;
    bridge.way.maxspeed_fwd = 50.0;
    bridge.way.maxspeed_bwd = 50.0;
    n.edge(id(0, N), id(1, N)).way.flags |= graph::W_BRIDGE;
    // Blocks to the south, joined to the south bank: enough streets to snap to.
    for r in 2..=rows + 1 {
        let above = if r == 2 { 0 } else { r - 1 };
        for i in 0..=N {
            n.edge(id(above, i), id(r, i));
            if i < N {
                n.edge(id(r, i), id(r, i + 1));
            }
        }
    }
    let app = App::new(Box::leak(Box::new(n.build())));
    let deg = |p: [i32; 2]| [f64::from(p[0]) / 1e7, f64::from(p[1]) / 1e7];
    let from = [deg(nodes[0])[0] + 0.0002, deg(nodes[0])[1]];
    let band = 300.0;
    // Street points along the north bank, every 20 m or so.
    let north: Vec<[f64; 2]> = (0..N * 4)
        .map(|k| [deg(nodes[id(1, 0) as usize])[0] + f64::from(k) * 0.00025, deg(nodes[id(1, 0) as usize])[1]])
        .collect();
    let reach = |points: &[[f64; 2]]| -> Vec<Option<f64>> {
        let body = json!({"from": from, "to": points, "maxDuration": band});
        app.matrix(&sidewinder_server::street::read(body).unwrap()).unwrap()["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["duration"].as_f64())
            .collect()
    };
    let route = |to: [f64; 2]| -> f64 {
        let body = json!({"waypoints": [from, to]});
        app.route(&sidewinder_server::street::read(body).unwrap()).unwrap()["duration"]
            .as_f64()
            .unwrap()
    };
    // The precondition: one at a time, reach and route take the busy bridge
    // in time, where all at once (the tree's answers) they're late.
    let near = north[2];
    let alone = reach(&[near])[0];
    assert!(alone.is_some_and(|t| t <= band), "{alone:?}");
    assert_eq!(Some(route(near)), alone);
    assert!(reach(&north)[2].is_none(), "the tree alone is late across the river");
    let answer = app
        .isochrone(&sidewinder_server::street::read(json!({"from": from, "bands": [band / 2.0, band]})).unwrap())
        .unwrap();
    let bands: Vec<Vec<Polygon>> = answer["bands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_value(b["area"]["coordinates"].clone()).unwrap())
        .collect();
    let mut checked = 0;
    for &p in &north {
        let t = route(p);
        for (b, &time) in [band / 2.0, band].iter().enumerate() {
            if t <= time {
                checked += 1;
                assert!(contained(&bands[b], p), "{p:?}: {t} s by route, outside the {time} s band");
            }
        }
    }
    assert!(checked > 5, "{checked} points checked");
}
