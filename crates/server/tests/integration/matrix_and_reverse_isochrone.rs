//! Integration tests for #316: rectangular `N × M` (including `N × 1` reverse)
//! matrices on `POST /v1/matrix` and reverse isochrones (`direction: "to"`) on
//! `POST /v1/isochrone`.

use crate::support::{Temp, tower_grove};
use crate::town::town;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::car::{CAR_ENDS_ONLY, CarWay};
use sidewinder_core::cost::Params;
use sidewinder_core::geo::interpolate;
use sidewinder_core::graph::{FOOT_BWD, FOOT_FWD, Graph, W_BIKE_BWD, W_BIKE_FWD};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::search::SearchControl;
use sidewinder_core::test_support::{Network, at};
use sidewinder_server::{App, IsochroneBody, Map, MatrixBody, MatrixEngine, clients, router, street};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sw-srv-316-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_pool(g: &Graph, dir: &Path, weight_profiles: &[&str], tt_profiles: &[&str]) -> Arc<Pool> {
    let j = Junctions::of(g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &order).unwrap();
    let down = h.down();
    let id = h.id();
    let hier_path = dir.join("test.swmap.hier");
    h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
    for &name in weight_profiles {
        let p = Params::builtin(name, None).unwrap();
        let prof = weights::Profile::of(g, name, &p);
        let c = weights::customize(g, &h, &down, &prof);
        weights::write(&weights::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    for &name in tt_profiles {
        let p = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &p).unwrap();
        let c = turn_table::customize(g, &h, &down, &prof);
        turn_table::write(&turn_table::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);
    Arc::new(pool)
}

async fn post_json(app: &Arc<App>, path: &str, body: Value, key: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(k) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    let res = router(app.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Whether `p` is inside a GeoJSON MultiPolygon's coordinates (ray-casting).
fn in_area(polygons: &Value, p: [f64; 2]) -> bool {
    polygons.as_array().unwrap().iter().any(|polygon| {
        let rings = polygon.as_array().unwrap();
        in_ring(&rings[0], p) && !rings[1..].iter().any(|hole| in_ring(hole, p))
    })
}

fn in_ring(ring: &Value, p: [f64; 2]) -> bool {
    let mut inside = false;
    for w in ring.as_array().unwrap().windows(2) {
        let (x1, y1) = (w[0][0].as_f64().unwrap(), w[0][1].as_f64().unwrap());
        let (x2, y2) = (w[1][0].as_f64().unwrap(), w[1][1].as_f64().unwrap());
        if (y1 > p[1]) != (y2 > p[1]) && p[0] < (x2 - x1) * (p[1] - y1) / (y2 - y1) + x1 {
            inside = !inside;
        }
    }
    inside
}

#[tokio::test]
async fn matrix_single_origin_backward_compatibility_and_rect_validation() {
    let app = Arc::new(App::new(tower_grove()).with_workers(4));
    let a = [-90.2595, 38.6076];
    let b = [-90.2470, 38.6052];
    let c = [-90.2530, 38.6020];

    // Legacy 1×N shape is 100% unchanged.
    let (status, single) = post_json(&app, "/v1/matrix", json!({"from": a, "to": [b, c]}), None).await;
    assert_eq!(status, StatusCode::OK, "{single}");
    assert!(single["results"].is_array());
    assert!(single.get("durations").is_none());
    assert!(single.get("distances").is_none());
    assert!(single["profile"].is_object());
    assert!(single["attribution"].is_array());
    assert!(single["meta"].is_object());

    // Equivalent 1×N rectangular form matches single-origin cell-for-cell.
    let (status, rect_1xn) = post_json(&app, "/v1/matrix", json!({"origins": [a], "destinations": [b, c]}), None).await;
    assert_eq!(status, StatusCode::OK, "{rect_1xn}");
    assert!(rect_1xn.get("results").is_none());
    assert_eq!(rect_1xn["durations"].as_array().unwrap().len(), 1);
    assert_eq!(rect_1xn["distances"].as_array().unwrap().len(), 1);
    for j in 0..2 {
        assert_eq!(rect_1xn["durations"][0][j], single["results"][j]["duration"]);
        assert_eq!(rect_1xn["distances"][0][j], single["results"][j]["distance"]);
    }

    // Strict validation errors (400 bad_request).
    let bad_bodies = [
        // Mixing single and rectangular fields.
        json!({"from": a, "to": [b], "origins": [a], "destinations": [b]}),
        json!({"from": a, "destinations": [b]}),
        json!({"origins": [a], "to": [b]}),
        // Missing half or neither.
        json!({"from": a}),
        json!({"to": [b]}),
        json!({"origins": [a]}),
        json!({"destinations": [b]}),
        json!({}),
        // Empty arrays.
        json!({"origins": [], "destinations": [b]}),
        json!({"origins": [a], "destinations": []}),
        // Over per-axis cap (201).
        json!({"origins": vec![a; 201], "destinations": [b]}),
        json!({"origins": [a], "destinations": vec![b; 201]}),
        // Over pair cap (51 × 51 = 2601 > 2500).
        json!({"origins": vec![a; 51], "destinations": vec![b; 51]}),
        // Invalid coordinate.
        json!({"origins": [[200.0, 38.6]], "destinations": [b]}),
        json!({"origins": [a], "destinations": [[0.0]]}),
        // Unknown field.
        json!({"origins": [a], "destinations": [b], "bogusField": 1}),
        // Negative maxDuration.
        json!({"origins": [a], "destinations": [b], "maxDuration": -1}),
        // sides: true on bike.
        json!({"origins": [a], "destinations": [b], "mode": "bike", "sides": true}),
    ];
    for body in bad_bodies {
        let (status, err) = post_json(&app, "/v1/matrix", body.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {body}, got {status}: {err}");
        assert_eq!(err["code"], "bad_request", "{err}");
    }
    // Unknown field must name the field.
    let (_, err) = post_json(&app, "/v1/matrix", json!({"origins": [a], "destinations": [b], "bogusField": 1}), None).await;
    assert!(err["message"].as_str().unwrap().contains("bogusField"), "{err}");

    // All points off-map -> 422 off_map.
    let (status, err) = post_json(&app, "/v1/matrix", json!({"origins": [[0.0, 0.0]], "destinations": [[1.0, 1.0]]}), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert_eq!(err["code"], "off_map");

    // Partial off-map origin and destination -> 200 with null row/col.
    let (status, partial) = post_json(&app, "/v1/matrix", json!({"origins": [a, [0.0, 0.0]], "destinations": [b, [0.0, 0.0]]}), None).await;
    assert_eq!(status, StatusCode::OK, "{partial}");
    assert!(partial["durations"][0][0].is_number(), "{partial}");
    assert!(partial["durations"][0][1].is_null(), "{partial}");
    assert!(partial["durations"][1][0].is_null(), "{partial}");
    assert!(partial["durations"][1][1].is_null(), "{partial}");
    assert!(partial["distances"][0][1].is_null(), "{partial}");
    assert!(partial["distances"][1][0].is_null(), "{partial}");

    // Car driving gate enforced on rectangular matrix too.
    let temp = Temp::new("rect-car-gate");
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.write(&temp.store()).unwrap();
    let keyed = Arc::new(App::new(tower_grove()).with_clients(temp.store()).unwrap());
    let (status, err) = post_json(
        &keyed,
        "/v1/matrix",
        json!({"origins": [a], "destinations": [b], "mode": "car"}),
        Some("pub-key"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "bad_request");

    // Exhausted search budget returns 422 search_exhausted instead of silent nulls.
    let rect_body: MatrixBody = street::read(json!({"origins": [a, c], "destinations": [b], "profile": "direct"})).unwrap();
    let tight = SearchControl {
        max_settled: 3,
        ..SearchControl::default()
    };
    let err = app.matrix_with_engine_controlled(&rect_body, &tight, MatrixEngine::Auto).unwrap_err();
    assert_eq!(err.code, "search_exhausted");
}

/// Attach a dummy tail of `MIN_NETWORK_EDGES` stretches to `anchor` so the
/// snapper does not classify a small synthetic test network as an island.
fn attach_network_tail(net: &mut Network, anchor: u32) {
    let base = net.nodes[anchor as usize];
    let mut prev = anchor;
    for k in 0..sidewinder_core::snap::MIN_NETWORK_EDGES {
        let next = net.nodes.len() as u32;
        net.nodes.push([base[0] - ((k as i32) + 1) * 100, base[1] - 50_000]);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
}

/// Every cell `[i][j]` in an `N × M` matrix across all backends (`Tree`,
/// `PotentialAstar`, `TurnTableShared`, `TurnTableRphast`, `Auto`) must match
/// individual `/v1/route` answers across bike, walk, and car, for `1×N`,
/// `N×1` reverse, and `M×N` rectangular shapes.
#[test]
fn rectangular_matrix_engines_and_route_symmetry_parity() {
    let g = tower_grove();
    let dir = scratch_dir("tg-rect");
    let pool = build_pool(
        g,
        &dir,
        &["safer", "direct", "explore", "walk-direct", "car"],
        &["safer", "direct", "walk-direct", "car"],
    );
    let app = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4);

    // 6 distinct points across Tower Grove (includes one-way streets in real OSM!).
    let pts = [
        [-90.2595, 38.6076],
        [-90.2470, 38.6052],
        [-90.2530, 38.6020],
        [-90.2620, 38.6040],
        [-90.2495, 38.6090],
        [-90.2560, 38.6060],
    ];
    let hazard = [-90.2545, 38.6062];

    let configs: Vec<(&str, Value)> = vec![
        ("bike/direct", json!({"mode": "bike", "profile": "direct", "maxDuration": 3600})),
        ("bike/safer", json!({"mode": "bike", "profile": "safer", "maxDuration": 3600})),
        ("bike/explore", json!({"mode": "bike", "profile": "explore", "maxDuration": 3600})),
        (
            "bike/custom",
            json!({"mode": "bike", "profile": "safer", "preferences": {"busy": 2.0, "hills": 1.5}, "maxDuration": 3600}),
        ),
        (
            "bike/avoid",
            json!({"mode": "bike", "profile": "direct", "avoid": [{"id": "h1", "point": hazard, "radius": 30, "penalty": 1800}], "maxDuration": 3600}),
        ),
        (
            "walk/direct-unsided",
            json!({"mode": "walk", "profile": "direct", "sides": false, "maxDuration": 3600}),
        ),
        (
            "walk/direct-sided",
            json!({"mode": "walk", "profile": "direct", "sides": true, "maxDuration": 3600}),
        ),
        ("walk/chill", json!({"mode": "walk", "profile": "chill", "maxDuration": 3600})),
        ("car/fastest", json!({"mode": "car", "profile": "fastest", "maxDuration": 3600})),
        ("car/fewer-turns", json!({"mode": "car", "profile": "fewer-turns", "maxDuration": 3600})),
        ("car/no-highways", json!({"mode": "car", "profile": "no-highways", "maxDuration": 3600})),
    ];

    let shapes = [
        ("1x6", vec![pts[0]], pts.to_vec()),
        ("6x1-reverse", pts.to_vec(), vec![pts[1]]),
        ("4x3", pts[0..4].to_vec(), pts[2..5].to_vec()),
        ("3x5", pts[1..4].to_vec(), pts[0..5].to_vec()),
    ];

    let engines = [
        ("Auto", MatrixEngine::Auto),
        ("Tree", MatrixEngine::Tree),
        ("PotentialAstar", MatrixEngine::PotentialAstar),
        ("TurnTableShared", MatrixEngine::TurnTableShared),
        ("TurnTableRphast", MatrixEngine::TurnTableRphast),
    ];

    for (cfg_name, base_cfg) in &configs {
        // Compute reference individual `/v1/route` answers for all 6 × 6 pairs.
        let mut route_ref: Vec<Vec<Option<(f64, f64)>>> = vec![vec![None; pts.len()]; pts.len()];
        for i in 0..pts.len() {
            for j in 0..pts.len() {
                if i == j {
                    route_ref[i][j] = Some((0.0, 0.0));
                    continue;
                }
                let mut req = base_cfg.clone();
                req.as_object_mut().unwrap().remove("maxDuration");
                req["waypoints"] = json!([pts[i], pts[j]]);
                let rbody = street::read(req).unwrap();
                route_ref[i][j] = app
                    .route(&rbody)
                    .ok()
                    .map(|r| (r["duration"].as_f64().unwrap(), r["distance"].as_f64().unwrap()));
            }
        }

        for (shape_name, origs, dests) in &shapes {
            let mut req = base_cfg.clone();
            req["origins"] = json!(origs);
            req["destinations"] = json!(dests);
            let body: MatrixBody = street::read(req).unwrap();

            let baseline = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap();
            for &(eng_name, eng) in &engines {
                let got = app.matrix_with_engine(&body, eng).unwrap();
                assert_eq!(got["durations"], baseline["durations"], "{cfg_name} {shape_name} {eng_name} durations != Tree");
                assert_eq!(got["distances"], baseline["distances"], "{cfg_name} {shape_name} {eng_name} distances != Tree");
            }

            // Verify every cell `[i][j]` matches individual `route(origins[i] -> destinations[j])`.
            for (i, o) in origs.iter().enumerate() {
                let oi = pts.iter().position(|p| p == o).unwrap();
                for (j, d) in dests.iter().enumerate() {
                    let dj = pts.iter().position(|p| p == d).unwrap();
                    let dur = baseline["durations"][i][j].as_f64();
                    let dist = baseline["distances"][i][j].as_f64();
                    match route_ref[oi][dj] {
                        Some((rdur, rdist)) => {
                            let dur = dur.unwrap_or_else(|| panic!("{cfg_name} {shape_name} [{i}][{j}] unexpectedly null (route: {rdur}s)"));
                            let dist = dist.unwrap();
                            assert!(
                                (dur - rdur).abs() <= 1.0 && (dist - rdist).abs() <= 2.0,
                                "{cfg_name} {shape_name} [{i}][{j}] mismatch: matrix=({dur}s, {dist}m) vs route=({rdur}s, {rdist}m)"
                            );
                        }
                        None => {
                            assert!(dur.is_none() && dist.is_none(), "{cfg_name} {shape_name} [{i}][{j}] should be null");
                        }
                    }
                }
            }
        }
    }

    // `maxDuration` clipping check (0 s keeps only diagonal; short horizon clips farther pairs).
    let diag_body: MatrixBody = street::read(json!({
        "origins": [pts[0], pts[1]],
        "destinations": [pts[0], pts[1]],
        "profile": "direct",
        "maxDuration": 0
    }))
    .unwrap();
    let zero_out = app.matrix(&diag_body).unwrap();
    assert_eq!(zero_out["durations"], json!([[0.0, null], [null, 0.0]]));
    assert_eq!(zero_out["distances"], json!([[0.0, null], [null, 0.0]]));

    let full_body: MatrixBody = street::read(json!({
        "origins": [pts[0], pts[1]],
        "destinations": [pts[0], pts[1]],
        "profile": "direct",
        "maxDuration": 3600
    }))
    .unwrap();
    let full_out = app.matrix(&full_body).unwrap();
    let t01 = full_out["durations"][0][1].as_f64().unwrap();
    assert!(t01 > 20.0);
    let clip_body: MatrixBody = street::read(json!({
        "origins": [pts[0], pts[1]],
        "destinations": [pts[0], pts[1]],
        "profile": "direct",
        "maxDuration": t01 - 10.0
    }))
    .unwrap();
    let clipped = app.matrix(&clip_body).unwrap();
    assert!(clipped["durations"][0][1].is_null(), "t01={t01} must be clipped: {clipped}");
    assert_eq!(clipped["durations"][0][0], json!(0.0));

    let _ = std::fs::remove_dir_all(&dir);
}

/// `N × 1` reverse matrices must execute via a single backward climb / backward
/// tree (comparable work to `1 × N`, NOT `N` separate forward searches).
#[test]
fn rectangular_matrix_nx1_reverse_matches_1xn_efficiency() {
    let g = town();
    let dir = scratch_dir("nx1-eff");
    let pool = build_pool(g, &dir, &["direct"], &["direct"]);
    let app_tt = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4);
    let app_tree = App::new(g).with_workers(1);

    let hub = at(g, 3, 0.4).point;
    let ring: Vec<[f64; 2]> = (10..260).step_by(10).map(|e| at(g, e as u32, 0.5).point).collect();
    assert_eq!(ring.len(), 25);

    // Without TT-CCH (Tree): 25×1 uses 1 backward tree instead of 25 forward trees.
    let fwd_tree: MatrixBody = street::read(json!({"origins": [hub], "destinations": ring, "profile": "direct", "maxDuration": 3600})).unwrap();
    let rev_tree: MatrixBody = street::read(json!({"origins": ring, "destinations": [hub], "profile": "direct", "maxDuration": 3600})).unwrap();
    let out_fwd_t = app_tree.matrix_with_engine(&fwd_tree, MatrixEngine::Tree).unwrap();
    let out_rev_t = app_tree.matrix_with_engine(&rev_tree, MatrixEngine::Tree).unwrap();
    let w_fwd_t = out_fwd_t["meta"]["work"].as_u64().unwrap();
    let w_rev_t = out_rev_t["meta"]["work"].as_u64().unwrap();
    assert!(
        w_rev_t <= w_fwd_t * 3 + 200,
        "25×1 backward Tree work ({w_rev_t}) should be ~1 tree like 1×25 ({w_fwd_t})"
    );

    // With TT-CCH: 25×1 uses SharedForwardQuery::many_to_one (1 shared backward climb).
    let out_fwd_tt = app_tt.matrix_with_engine(&fwd_tree, MatrixEngine::Auto).unwrap();
    let out_rev_tt = app_tt.matrix_with_engine(&rev_tree, MatrixEngine::Auto).unwrap();
    let w_fwd_tt = out_fwd_tt["meta"]["work"].as_u64().unwrap();
    let w_rev_tt = out_rev_tt["meta"]["work"].as_u64().unwrap();
    assert!(
        w_rev_tt <= w_fwd_tt * 4 + 200,
        "25×1 TT-CCH work ({w_rev_tt}) should stay comparable to 1×25 ({w_fwd_tt})"
    );
    // Exact parity between Tree and TT-CCH on 25×1 reverse!
    assert_eq!(out_rev_tt["durations"], out_rev_t["durations"]);
    assert_eq!(out_rev_tt["distances"], out_rev_t["distances"]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Directed one-way street asymmetry and car private-enclave admission in
/// rectangular matrices across bike, walk, and car.
#[test]
fn rectangular_matrix_directed_oneway_and_car_enclaves() {
    // One-way ring: 0 -> 1 (short 200m), 1 -> 2 -> 3 -> 0 (long 1200m return),
    // plus a private car driveway 3 <-> 4 (CAR_ENDS_ONLY, area 1).
    let mut net = Network::new(&[
        [-902_000_000, 386_000_000],
        [-901_998_000, 386_000_000],
        [-901_998_000, 386_004_000],
        [-902_000_000, 386_004_000],
        [-902_002_000, 386_004_000],
    ]);
    // Edge 0: 0 -> 1 one-way for bikes & cars.
    let e0 = net.edge(0, 1);
    e0.way.flags &= !W_BIKE_BWD;
    e0.way.foot &= !FOOT_BWD;
    // Edge 1: 1 -> 2 one-way.
    let e1 = net.edge(1, 2);
    e1.way.flags &= !W_BIKE_BWD;
    e1.way.foot &= !FOOT_BWD;
    // Edge 2: 2 -> 3 one-way.
    let e2 = net.edge(2, 3);
    e2.way.flags &= !W_BIKE_BWD;
    e2.way.foot &= !FOOT_BWD;
    // Edge 3: 3 -> 0 one-way.
    let e3 = net.edge(3, 0);
    e3.way.flags &= !W_BIKE_BWD;
    e3.way.foot &= !FOOT_BWD;
    // Edge 4: 3 <-> 4 two-way (private for cars).
    net.edge(3, 4);
    attach_network_tail(&mut net, 0);
    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 40,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 20,
            bwd: 20,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ];
    car_ways.resize(
        g.n_ways(),
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        },
    );
    g.car_ways = car_ways.leak();
    g.car_ends = vec![[4, 1]].leak();
    let g: &'static Graph = Box::leak(Box::new(g));
    let app = App::new(g);

    let p0 = at(g, 0, 0.2).point;
    let p1 = at(g, 0, 0.8).point;
    let p_priv = at(g, 4, 0.5).point;

    for (mode, profile) in [("bike", "direct"), ("car", "fastest")] {
        let body: MatrixBody = street::read(json!({
            "origins": [p0, p1, p_priv],
            "destinations": [p0, p1, p_priv],
            "mode": mode,
            "profile": profile,
            "maxDuration": 3600
        }))
        .unwrap();
        let mat = app.matrix(&body).unwrap();
        // p0 -> p1 is straight along one-way edge 0 (short), while p1 -> p0 must loop all the way around!
        let d_short = mat["distances"][0][1].as_f64().unwrap();
        let d_long = mat["distances"][1][0].as_f64().unwrap();
        assert!(
            d_long > d_short * 4.0,
            "{mode}: expected strong one-way asymmetry ({d_short}m vs {d_long}m): {mat}"
        );
        // Every cell (including private car driveway `p_priv`) matches `/v1/route`!
        let pts = [p0, p1, p_priv];
        for i in 0..3 {
            for j in 0..3 {
                if i == j {
                    assert_eq!(mat["durations"][i][j], json!(0.0));
                    continue;
                }
                let rb = street::read(json!({"waypoints": [pts[i], pts[j]], "mode": mode, "profile": profile})).unwrap();
                let r = app.route(&rb).unwrap();
                assert_eq!(mat["durations"][i][j].as_f64(), r["duration"].as_f64(), "{mode} [{i}][{j}] duration");
                assert_eq!(mat["distances"][i][j].as_f64(), r["distance"].as_f64(), "{mode} [{i}][{j}] distance");
            }
        }
    }

    // Graph without `car_ways`: rectangular car matrix returns 422 off_map.
    let no_car_g: &'static Graph = Box::leak(Box::new({
        let mut n = Network::new(&[[-902_000_000, 386_000_000], [-901_990_000, 386_000_000]]);
        n.edge(0, 1);
        n.build()
    }));
    let no_car_app = App::new(no_car_g);
    let err = no_car_app
        .matrix(
            &street::read(json!({
                "origins": [[-90.2, 38.6]],
                "destinations": [[-90.199, 38.6]],
                "mode": "car"
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!((err.status, err.code), (422, "off_map"));
}

/// Reverse isochrone (`direction: "to"`) exact symmetry on directed one-way
/// streets and steep sloped grades:
/// 1. One-way `A -> B` (no `B -> A`): `direction: "to"` from B includes A at
///    horizon `>= t(A->B)` while `direction: "from"` from B excludes A.
/// 2. Steep slope `A -> B` uphill (`t_up > t_down`): at `t_down < H < t_up`,
///    `direction: "from"` from B includes A (downhill) while `direction: "to"`
///    from B excludes A (uphill); at `H >= t_up`, `direction: "to"` includes A.
#[test]
fn reverse_isochrone_oneway_and_slope_exact_symmetry() {
    // One-way chain: 0 -> 1 -> 2 (~610 m total, well beyond the 100 m bike buffer).
    let mut net_ow = Network::new(&[[-902_000_000, 386_000_000], [-901_965_000, 386_000_000], [-901_930_000, 386_000_000]]);
    let e0 = net_ow.edge(0, 1);
    e0.way.flags &= !W_BIKE_BWD;
    e0.way.foot &= !FOOT_BWD;
    let e1 = net_ow.edge(1, 2);
    e1.way.flags &= !W_BIKE_BWD;
    e1.way.foot &= !FOOT_BWD;
    attach_network_tail(&mut net_ow, 0);
    let g_ow: &'static Graph = Box::leak(Box::new(net_ow.build()));
    let app_ow = App::new(g_ow);

    let pt_a = interpolate(g_ow.coord(0), g_ow.coord(1), 0.1);
    let pt_b = interpolate(g_ow.coord(1), g_ow.coord(2), 0.9);
    let r_ab = app_ow
        .route(&street::read(json!({"waypoints": [pt_a, pt_b], "profile": "direct"})).unwrap())
        .unwrap();
    let t_ab = r_ab["duration"].as_f64().unwrap();
    assert!(
        app_ow
            .route(&street::read(json!({"waypoints": [pt_b, pt_a], "profile": "direct"})).unwrap())
            .is_err(),
        "B -> A must be blocked by one-way"
    );

    let horizon = t_ab + 30.0;
    let iso_from_b = app_ow
        .isochrone(&street::read(json!({"from": pt_b, "direction": "from", "profile": "direct", "bands": [horizon]})).unwrap())
        .unwrap();
    let iso_to_b = app_ow
        .isochrone(&street::read(json!({"from": pt_b, "direction": "to", "profile": "direct", "bands": [horizon]})).unwrap())
        .unwrap();
    assert!(
        !in_area(&iso_from_b["bands"][0]["area"]["coordinates"], pt_a),
        "forward isochrone from B must NOT include upstream one-way point A"
    );
    assert!(
        in_area(&iso_to_b["bands"][0]["area"]["coordinates"], pt_a),
        "reverse isochrone (direction: \"to\") at B must include A at horizon {horizon}s >= {t_ab}s"
    );
    // And with direction: "to" from A, downstream B cannot reach A!
    let iso_to_a = app_ow
        .isochrone(&street::read(json!({"from": pt_a, "direction": "to", "profile": "direct", "bands": [horizon]})).unwrap())
        .unwrap();
    assert!(
        !in_area(&iso_to_a["bands"][0]["area"]["coordinates"], pt_b),
        "reverse isochrone at A must NOT include downstream B on one-way street"
    );

    // Steep slope: 0 <-> 1 (~1.5 km, +150 m climb from 0 to 1, -150 m descent from 1 to 0).
    let mut net_hill = Network::new(&[[-902_000_000, 386_000_000], [-901_830_000, 386_000_000]]);
    let hill = net_hill.edge(0, 1);
    hill.climb = sidewinder_core::kinds::Climb {
        up: 150.0,
        down: 0.0,
        avg_slope: 10.0,
        max_up_fwd: 10.0,
        max_up_bwd: 0.0,
    };
    attach_network_tail(&mut net_hill, 0);
    let g_hill: &'static Graph = Box::leak(Box::new(net_hill.build()));
    let app_hill = App::new(g_hill);

    let bottom = interpolate(g_hill.coord(0), g_hill.coord(1), 0.05);
    let summit = interpolate(g_hill.coord(0), g_hill.coord(1), 0.95);
    let t_up = app_hill
        .route(&street::read(json!({"waypoints": [bottom, summit], "profile": "direct"})).unwrap())
        .unwrap()["duration"]
        .as_f64()
        .unwrap();
    let t_down = app_hill
        .route(&street::read(json!({"waypoints": [summit, bottom], "profile": "direct"})).unwrap())
        .unwrap()["duration"]
        .as_f64()
        .unwrap();
    assert!(t_up > t_down + 60.0, "expected strong uphill/downhill asymmetry: up={t_up}s vs down={t_down}s");

    let mid = ((t_down + t_up) * 0.5).round();
    let hi = (t_up + 30.0).round();
    let iso_from_summit = app_hill
        .isochrone(&street::read(json!({"from": summit, "direction": "from", "profile": "direct", "bands": [mid, hi]})).unwrap())
        .unwrap();
    let iso_to_summit = app_hill
        .isochrone(&street::read(json!({"from": summit, "direction": "to", "profile": "direct", "bands": [mid, hi]})).unwrap())
        .unwrap();

    // At `mid` (t_down < mid < t_up): forward from summit reaches bottom downhill,
    // reverse to summit EXCLUDES bottom because climbing uphill exceeds `mid`!
    assert!(
        in_area(&iso_from_summit["bands"][0]["area"]["coordinates"], bottom),
        "downhill summit->bottom ({t_down}s) must fit inside forward band {mid}s"
    );
    assert!(
        !in_area(&iso_to_summit["bands"][0]["area"]["coordinates"], bottom),
        "uphill bottom->summit ({t_up}s) must be EXCLUDED from reverse band {mid}s"
    );
    // At `hi` (>= t_up): reverse to summit INCLUDES bottom!
    assert!(
        in_area(&iso_to_summit["bands"][1]["area"]["coordinates"], bottom),
        "uphill bottom->summit ({t_up}s) must be INCLUDED in reverse band {hi}s"
    );

    // One-way bike lane vs reverse direction check: confirm directional bike lane flags work too (~520 m).
    let mut net_rev = Network::new(&[[-902_000_000, 386_000_000], [-901_940_000, 386_000_000]]);
    let rev = net_rev.edge(0, 1);
    rev.way.flags &= !W_BIKE_FWD; // only 1 -> 0 allowed
    rev.way.foot &= !FOOT_FWD;
    attach_network_tail(&mut net_rev, 0);
    let g_rev: &'static Graph = Box::leak(Box::new(net_rev.build()));
    let app_rev = App::new(g_rev);
    let west = interpolate(g_rev.coord(0), g_rev.coord(1), 0.1);
    let east = interpolate(g_rev.coord(0), g_rev.coord(1), 0.9);
    let iso_to_west = app_rev
        .isochrone(&street::read(json!({"from": west, "direction": "to", "profile": "direct", "bands": [300]})).unwrap())
        .unwrap();
    let iso_from_west = app_rev
        .isochrone(&street::read(json!({"from": west, "direction": "from", "profile": "direct", "bands": [300]})).unwrap())
        .unwrap();
    assert!(in_area(&iso_to_west["bands"][0]["area"]["coordinates"], east));
    assert!(!in_area(&iso_from_west["bands"][0]["area"]["coordinates"], east));
}

/// Live Tower Grove fixture tests for reverse isochrones across bike, walk
/// (sided & unsided), car, `avoid`, parallel determinism, and strict validation.
#[tokio::test]
async fn reverse_isochrone_live_fixture_modes_symmetry_and_validation() {
    let app = Arc::new(App::new(tower_grove()).with_workers(3));
    let target = [-90.2530, 38.6060];
    let probes = [
        [-90.2595, 38.6076],
        [-90.2470, 38.6052],
        [-90.2530, 38.6020],
        [-90.2620, 38.6040],
        [-90.2495, 38.6090],
    ];

    // Strict validation: invalid `direction` returns 400 bad_request.
    for bad in [json!("both"), json!("reverse"), json!(""), json!("TO"), json!(123)] {
        let (status, err) = post_json(&app, "/v1/isochrone", json!({"from": target, "direction": bad, "bands": [300]}), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for direction={bad}: {err}");
        assert_eq!(err["code"], "bad_request");
    }

    let strip_ms = |mut v: Value| {
        if let Some(meta) = v.get_mut("meta").and_then(Value::as_object_mut) {
            meta.remove("ms");
        }
        v
    };

    // Omitted `direction` matches explicit `direction: "from"` bit-for-bit.
    let (_, omitted) = post_json(&app, "/v1/isochrone", json!({"from": target, "bands": [180, 360]}), None).await;
    let (_, explicit_from) = post_json(&app, "/v1/isochrone", json!({"from": target, "direction": "from", "bands": [180, 360]}), None).await;
    assert_eq!(strip_ms(omitted), strip_ms(explicit_from));

    // Across bike (safer, direct), walk (chill sided, direct unsided), and car (fastest, fewer-turns),
    // any probe whose `route(probe -> target)` fits within a band is inside the reverse isochrone!
    let mode_cases = [
        json!({"mode": "bike", "profile": "safer", "bands": [120, 240, 480]}),
        json!({"mode": "bike", "profile": "direct", "bands": [120, 240, 480]}),
        json!({"mode": "walk", "profile": "chill", "sides": true, "bands": [180, 360, 720]}),
        json!({"mode": "walk", "profile": "direct", "sides": false, "bands": [180, 360, 720]}),
        json!({"mode": "car", "profile": "fastest", "bands": [60, 120, 240]}),
        json!({"mode": "car", "profile": "fewer-turns", "bands": [60, 120, 240]}),
        json!({"mode": "bike", "profile": "direct", "avoid": [{"id": "h1", "point": [-90.255, 38.606], "radius": 30, "penalty": 1800}], "bands": [180, 360]}),
    ];

    for cfg in &mode_cases {
        let mut iso_req = cfg.clone();
        iso_req["from"] = json!(target);
        iso_req["direction"] = json!("to");
        let (status, iso) = post_json(&app, "/v1/isochrone", iso_req, None).await;
        assert_eq!(status, StatusCode::OK, "failed for {cfg}: {iso}");
        let bands = iso["bands"].as_array().unwrap();
        assert_eq!(bands.len(), cfg["bands"].as_array().unwrap().len());
        // Anchor target itself must be inside every band.
        for b in bands {
            assert!(in_area(&b["area"]["coordinates"], target), "target missing from band for {cfg}");
        }
        // Every probe reaching `target` within band duration must lie inside that band's polygon.
        for &p in &probes {
            let mut r_req = cfg.clone();
            r_req.as_object_mut().unwrap().remove("bands");
            r_req["waypoints"] = json!([p, target]);
            let rbody = street::read(r_req).unwrap();
            let Ok(route) = app.route(&rbody) else { continue };
            let snapped_start = [
                route["geometry"]["coordinates"][0][0].as_f64().unwrap(),
                route["geometry"]["coordinates"][0][1].as_f64().unwrap(),
            ];
            let dur = route["duration"].as_f64().unwrap();
            for b in bands {
                let horizon = b["duration"].as_f64().unwrap();
                if dur <= horizon - 1.0 && cfg["profile"] != "fewer-turns" {
                    assert!(
                        in_area(&b["area"]["coordinates"], snapped_start),
                        "probe {p:?} (snapped {snapped_start:?}) reaches target in {dur}s <= {horizon}s but is outside direction:\"to\" isochrone for {cfg}"
                    );
                }
            }
        }
    }

    // Parallel helper execution vs saturated single-worker determinism for `direction: "to"`
    // (including `safer` with speculative `Fastest::new_backward` + `aux.backward_time_capped`).
    for body_json in [
        json!({"from": target, "direction": "to", "mode": "bike", "profile": "safer", "bands": [120, 300, 600]}),
        json!({"from": target, "direction": "to", "mode": "walk", "profile": "chill", "bands": [120, 300, 600]}),
        json!({"from": target, "direction": "to", "mode": "car", "profile": "fastest", "bands": [60, 180]}),
    ] {
        let body: IsochroneBody = street::read(body_json).unwrap();
        let par = strip_ms(app.isochrone(&body).unwrap());
        assert_eq!(app.admission().search.available_permits(), 3);
        let _busy = app.admission().search.clone().try_acquire_many_owned(3).unwrap();
        let seq = strip_ms(app.isochrone(&body).unwrap());
        drop(_busy);
        assert_eq!(app.admission().search.available_permits(), 3);
        assert_eq!(par, seq, "direction:\"to\" parallel output diverged from single-worker output");
    }
}
