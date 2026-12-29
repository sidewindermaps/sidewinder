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
use sidewinder_core::coverage::Coverage;
use sidewinder_core::geo::interpolate;
use sidewinder_core::graph::{FOOT_BWD, FOOT_FWD, Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::kinds::{N_CAR_BAN, N_PRIVATE_BIKE, N_VIA_BAN};
use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay};
use sidewinder_core::search::SearchControl;
use sidewinder_core::test_support::{Network, at};
use sidewinder_core::via_bans;
use sidewinder_server::admission::{Keys, Presented, Refusal, Who};
use sidewinder_server::gates::Capability;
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

/// Multi-region, border overlap-seam, and mixed car/non-car rectangular `/v1/matrix`.
#[tokio::test]
async fn rectangular_matrix_multi_region_overlap_seam_and_mixed_car_maps() {
    // Build two small grids: Region A around (-80.0, 38.6) WITHOUT car ways,
    // and Region B around (-90.2, 38.6) WITH car ways.
    let build_grid = |base_lon: i32, with_car: bool| -> &'static Graph {
        let mut nodes = Vec::new();
        for y in 0..4i32 {
            for x in 0..4i32 {
                nodes.push([base_lon + x * 4_000, 386_000_000 + y * 4_000]);
            }
        }
        let mut net = Network::new(&nodes);
        for y in 0..4u32 {
            for x in 0..4u32 {
                let u = y * 4 + x;
                if x + 1 < 4 {
                    net.edge(u, u + 1);
                }
                if y + 1 < 4 {
                    net.edge(u, u + 4);
                }
            }
        }
        attach_network_tail(&mut net, 0);
        let mut g = net.build();
        if with_car {
            g.car_ways = vec![
                CarWay {
                    fwd: 40,
                    bwd: 40,
                    flags: 0,
                    _pad: 0,
                };
                g.n_ways()
            ]
            .leak();
        }
        Box::leak(Box::new(g))
    };

    let g_a = build_grid(-800_000_000, false);
    let g_b = build_grid(-902_000_000, true);
    let a1 = at(g_a, 0, 0.5).point;
    let a2 = at(g_a, 5, 0.5).point;
    let b1 = at(g_b, 0, 0.5).point;
    let b2 = at(g_b, 5, 0.5).point;

    let app = Arc::new(
        App::of(Map::new(g_a).with_region("region-a"))
            .with_map(Map::new(g_b).with_region("region-b"))
            .with_workers(2),
    );

    // `origins[0]` is in Region A while `(origins[1], destinations[0])` is in Region B:
    // Region B pair must succeed, cross-region pair `[0][0]` must be null.
    let (status, out) = post_json(
        &app,
        "/v1/matrix",
        json!({"origins": [a1, b1], "destinations": [b2], "profile": "direct"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(out["durations"][0][0].is_null(), "{out}");
    assert!(out["durations"][1][0].is_number(), "{out}");
    let r_b = app.route(&street::read(json!({"waypoints": [b1, b2], "profile": "direct"})).unwrap()).unwrap();
    assert_eq!(out["durations"][1][0].as_f64(), r_b["duration"].as_f64());
    assert_eq!(out["distances"][1][0].as_f64(), r_b["distance"].as_f64());
    assert_eq!(out["meta"]["maps"].as_array().unwrap().len(), 1);
    assert_eq!(out["meta"]["maps"][0]["region"], "region-b");

    // Both regions active in one matrix: merges cells, meta.maps, and avoid.matched.
    let (status, both) = post_json(
        &app,
        "/v1/matrix",
        json!({
            "origins": [a1, b1],
            "destinations": [a2, b2],
            "profile": "direct",
            "avoid": [
                {"id": "hz-a", "point": a1, "radius": 30, "penalty": 60},
                {"id": "hz-b", "point": b1, "radius": 30, "penalty": 60}
            ]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{both}");
    assert!(both["durations"][0][0].is_number(), "{both}");
    assert!(both["durations"][0][1].is_null(), "{both}");
    assert!(both["durations"][1][0].is_null(), "{both}");
    assert!(both["durations"][1][1].is_number(), "{both}");
    assert_eq!(both["meta"]["maps"].as_array().unwrap().len(), 2);
    let matched: Vec<_> = both["avoid"]["matched"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(matched.contains(&"hz-a") && matched.contains(&"hz-b"), "{both}");

    // Disjoint regions only (no pair shares a map) -> 200 all-null.
    let (status, disjoint) = post_json(&app, "/v1/matrix", json!({"origins": [a1], "destinations": [b2], "profile": "direct"}), None).await;
    assert_eq!(status, StatusCode::OK, "{disjoint}");
    assert_eq!(disjoint["durations"], json!([[null]]));
    assert_eq!(disjoint["distances"], json!([[null]]));

    // Mixed car / non-car maps: `origins[0]` on non-car Region A + valid car pair on Region B succeeds!
    let (status, car_mixed) = post_json(
        &app,
        "/v1/matrix",
        json!({"origins": [a1, b1], "destinations": [b2], "mode": "car", "profile": "fastest"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{car_mixed}");
    assert!(car_mixed["durations"][0][0].is_null(), "{car_mixed}");
    assert!(car_mixed["durations"][1][0].is_number(), "{car_mixed}");

    // Points ONLY on non-car Region A with `mode: "car"` -> 422 off_map (`NO_DRIVING`).
    let (status, no_car) = post_json(&app, "/v1/matrix", json!({"origins": [a1], "destinations": [a2], "mode": "car"}), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{no_car}");
    assert_eq!(no_car["code"], "off_map");

    // Border overlap seam: West owns `overlap` but only covers `[west, overlap]`;
    // East owns `east` and covers `[overlap, east]`.
    let g_seam = build_grid(-902_000_000, false);
    let p_west = at(g_seam, 0, 0.2).point; // x ~ -90.1999
    let p_overlap = at(g_seam, 2, 0.5).point; // x ~ -90.1994
    let p_east = at(g_seam, 4, 0.8).point; // x ~ -90.1989
    let cell = 0.0002;
    let box_cov = |lo_x: f64, hi_x: f64, lo_y: f64, hi_y: f64| {
        let c0 = (lo_x / cell).floor() as i32;
        let c1 = (hi_x / cell).floor() as i32;
        let r0 = (lo_y / cell).floor() as i32;
        let r1 = (hi_y / cell).floor() as i32;
        let rows: Vec<[i32; 3]> = (r0..=r1).map(|r| [r, c0, c1]).collect();
        Coverage::from_rows(cell, &rows)
    };
    let cov_west = box_cov(-90.2010, -90.1993, 38.5990, 38.6020);
    let area_west = box_cov(-90.2010, -90.1993, 38.5990, 38.6020);
    let cov_east = box_cov(-90.1995, -90.1980, 38.5990, 38.6020);
    let area_east = box_cov(-90.1992, -90.1980, 38.5990, 38.6020);
    assert!(cov_west.contains(p_overlap) && area_west.contains(p_overlap) && !cov_west.contains(p_east));
    assert!(cov_east.contains(p_overlap) && !area_east.contains(p_overlap) && cov_east.contains(p_east));

    let seam_app = Arc::new(
        App::of(Map::new(g_seam).with_region("west").with_coverage(cov_west).with_area(area_west))
            .with_map(Map::new(g_seam).with_region("east").with_coverage(cov_east).with_area(area_east)),
    );
    // Origin owned by West, destinations in West and East -> `[0][0]` routes on West, `[0][1]` routes on East!
    let (status, seam) = post_json(
        &seam_app,
        "/v1/matrix",
        json!({"origins": [p_overlap], "destinations": [p_west, p_east], "profile": "direct"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{seam}");
    assert!(seam["durations"][0][0].is_number(), "{seam}");
    assert!(seam["durations"][0][1].is_number(), "{seam}");
    assert_eq!(seam["meta"]["maps"].as_array().unwrap().len(), 2, "{seam}");
}

/// Explicit JSON `null` for `from`/`to`/`origins`/`destinations` on `/v1/matrix`
/// and `direction: null` on `/v1/isochrone` must be strictly rejected with `400 bad_request`.
#[tokio::test]
async fn explicit_null_rejected_on_matrix_and_isochrone() {
    let app = Arc::new(App::new(tower_grove()));
    let a = [-90.2595, 38.6076];
    let b = [-90.2470, 38.6052];

    for body in [
        json!({"from": null, "origins": [a], "destinations": [b]}),
        json!({"to": null, "origins": [a], "destinations": [b]}),
        json!({"from": a, "to": [b], "origins": null}),
        json!({"from": a, "to": [b], "destinations": null}),
        json!({"origins": null, "destinations": [b]}),
        json!({"origins": [a], "destinations": null}),
        json!({"from": null, "to": [b]}),
        json!({"from": a, "to": null}),
    ] {
        let (status, err) = post_json(&app, "/v1/matrix", body.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {body}, got {status}: {err}");
        assert_eq!(err["code"], "bad_request", "{err}");
    }

    let (status, err) = post_json(&app, "/v1/isochrone", json!({"from": a, "direction": null, "bands": [300]}), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for direction:null: {err}");
    assert_eq!(err["code"], "bad_request");
}

/// Safer `detour_cap` parity across all backends when slow routes exceed
/// `maxDuration`, plus atomic per-slice capping under `RECT_CAP_CHECKS_MAX` (64).
#[test]
fn safer_detour_cap_backend_parity_and_atomic_slice_capping() {
    // 1. Slow-route parity: on Tower Grove with `.hier` + `.weights` + `.tt`,
    // pick a short `maxDuration` where several safer routes take `> maxDuration`
    // while `straight <= top_speed * maxDuration`. Every backend must agree bit-for-bit.
    let g = tower_grove();
    let dir = scratch_dir("safer-cap-parity");
    let pool = build_pool(g, &dir, &["safer", "direct"], &["safer", "direct"]);
    let app = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4);

    let pts = [
        [-90.2595, 38.6076],
        [-90.2470, 38.6052],
        [-90.2530, 38.6020],
        [-90.2620, 38.6040],
        [-90.2495, 38.6090],
        [-90.2560, 38.6060],
    ];
    for max_dur in [60.0, 120.0, 180.0, 300.0] {
        let body: MatrixBody = street::read(json!({
            "origins": &pts[0..3],
            "destinations": &pts[0..6],
            "mode": "bike",
            "profile": "safer",
            "maxDuration": max_dur
        }))
        .unwrap();
        let baseline = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap();
        for eng in [
            MatrixEngine::Auto,
            MatrixEngine::PotentialAstar,
            MatrixEngine::TurnTableShared,
            MatrixEngine::TurnTableRphast,
        ] {
            let got = app.matrix_with_engine(&body, eng).unwrap();
            assert_eq!(got["durations"], baseline["durations"], "safer maxDuration={max_dur} {eng:?} durations");
            assert_eq!(got["distances"], baseline["distances"], "safer maxDuration={max_dur} {eng:?} distances");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Atomic per-slice cap check: 9 distinct origin slices × 9 distinct destinations
    // (8 far destinations triggering `detour_cap` + 1 nearby destination right next to
    // the origins that does NOT trigger `detour_cap`), so `n_origs == 9 <= n_dests == 9`
    // runs row-wise with 9 rows × 8 capped checks = 72 > RECT_CAP_CHECKS_MAX (64).
    // Rows 0..8 (64 total) must be 100% capped; row 8 must be 100% uncapped (never half-capped).
    let mut net = sidewinder_core::test_support::shortcut_network(2000.0);
    let p_start_base = net.nodes[0];
    let p_end_base = net.nodes[3];
    let mut orig_edges = Vec::new();
    for k in 0..9i32 {
        let nid = net.nodes.len() as u32;
        net.nodes.push([p_start_base[0] - (k + 1) * 500, p_start_base[1] + k * 200]);
        net.flags.push(0);
        orig_edges.push(net.streets.len() as u32);
        net.edge(0, nid);
    }
    let mut dest_edges = Vec::new();
    for k in 0..8i32 {
        let nid = net.nodes.len() as u32;
        net.nodes.push([p_end_base[0] + (k + 1) * 500, p_end_base[1] + k * 200]);
        net.flags.push(0);
        dest_edges.push(net.streets.len() as u32);
        net.edge(3, nid);
    }
    // 9th destination is 300 m south of the origin hub (straight ≈ route, so no detour cap needed).
    let near_dest_edge = net.streets.len() as u32;
    let near_nid = net.nodes.len() as u32;
    net.nodes.push([p_start_base[0], p_start_base[1] - 30_000]);
    net.flags.push(0);
    net.edge(0, near_nid);
    dest_edges.push(near_dest_edge);
    attach_network_tail(&mut net, 0);
    let g_cap: &'static Graph = Box::leak(Box::new(net.build()));
    let app_cap = App::new(g_cap).with_workers(1);

    let origs: Vec<[f64; 2]> = orig_edges.iter().map(|&e| at(g_cap, e, 0.5).point).collect();
    let dests: Vec<[f64; 2]> = dest_edges.iter().map(|&e| at(g_cap, e, 0.5).point).collect();
    let r_capped = app_cap
        .route(&street::read(json!({"waypoints": [origs[0], dests[0]], "profile": "safer"})).unwrap())
        .unwrap();
    let capped_dist = r_capped["distance"].as_f64().unwrap();
    assert!(capped_dist < 1500.0, "expected capped direct route < 1500m, got {capped_dist}");

    let body: MatrixBody = street::read(json!({
        "origins": origs,
        "destinations": dests,
        "profile": "safer",
        "maxDuration": 3600
    }))
    .unwrap();
    let out = app_cap.matrix(&body).unwrap();
    // Rows 0..8 (64 capped checks) take the capped direct arterial (< 1500m).
    for i in 0..8 {
        for j in 0..8 {
            let d = out["distances"][i][j].as_f64().unwrap();
            assert!(d < 1500.0, "row {i} col {j} should be capped (<1500m), got {d}");
        }
    }
    // Row 8 would push total_capped to 72 > 64, so ALL 8 far cells in row 8 stay uncapped (> 4000m).
    for j in 0..8 {
        let d = out["distances"][8][j].as_f64().unwrap();
        assert!(d > 4000.0, "row 8 col {j} must stay atomically uncapped (>4000m), got {d}");
    }
}

/// Asymmetric `N > M` (`many_to_one` and `backward_time_reach`) with car via-way bans,
/// car shut-in enclaves, `rider_ends` private streets, and strict `max_settled` exhaustion.
#[test]
fn asymmetric_n_gt_m_with_via_bans_car_shutin_and_rider_ends() {
    // 1. Car via-way ban + shut-in private enclave on a 4 × 2 (`N > M`) matrix.
    // Graph: 0 -> 1 -> 2 -> 3 (with car via-ban on [0->1, 1->2, 2->3]), bypass 1 -> 4 -> 2,
    // plus private CAR_ENDS_ONLY driveway 3 <-> 5 (area 1) and extra origin stubs at 0.
    let mut net = Network::new(&[
        [-902_000_000, 386_000_000], // 0
        [-901_990_000, 386_000_000], // 1
        [-901_980_000, 386_000_000], // 2
        [-901_970_000, 386_000_000], // 3
        [-901_985_000, 386_008_000], // 4 (detour around via-ban)
        [-901_960_000, 386_000_000], // 5 (private enclave end)
        [-902_010_000, 386_004_000], // 6 (extra origin)
        [-902_010_000, 385_996_000], // 7 (extra origin)
    ]);
    net.edge(0, 1); // e0
    net.edge(1, 2); // e1
    net.edge(2, 3); // e2
    net.edge(1, 4); // e3
    net.edge(4, 2); // e4
    net.edge(3, 5); // e5 (private CAR_ENDS_ONLY)
    net.edge(6, 0); // e6
    net.edge(7, 0); // e7
    attach_network_tail(&mut net, 0);
    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        };
        g.n_ways()
    ];
    car_ways[5].flags = CAR_ENDS_ONLY;
    g.car_ways = car_ways.leak();
    g.car_ends = vec![[5, 1]].leak();
    // Multi-edge car via-ban: [e0_fwd(0), e1_fwd(2), e2_fwd(4)].
    let car_ex = via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in car_ex.junctions {
        flags[v as usize] |= u32::from(N_CAR_BAN);
    }
    g.node_flags = flags.leak();
    g.car_via_states = car_ex.states.leak();
    g.car_via_turns = car_ex.turns.leak();
    g.car_via_back = car_ex.back.leak();
    g.car_via_clones = car_ex.clones.leak();
    g.graph_id = sidewinder_core::graph::compute_graph_id(&g);
    let g: &'static Graph = Box::leak(Box::new(g));

    let dir = scratch_dir("asym-car-viaban");
    let pool = build_pool(g, &dir, &["car"], &["car"]);
    let app = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(2);

    let origs = [at(g, 0, 0.2).point, at(g, 6, 0.5).point, at(g, 7, 0.5).point, at(g, 3, 0.5).point];
    let dests_1 = [at(g, 2, 0.8).point];
    let dests_2 = [at(g, 2, 0.8).point, at(g, 5, 0.5).point];

    for dests in [&dests_1[..], &dests_2[..]] {
        let body: MatrixBody = street::read(json!({
            "origins": origs,
            "destinations": dests,
            "mode": "car",
            "profile": "fastest",
            "maxDuration": 3600
        }))
        .unwrap();
        let baseline = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap();
        for eng in [
            MatrixEngine::Auto,
            MatrixEngine::TurnTableShared,
            MatrixEngine::TurnTableRphast,
            MatrixEngine::PotentialAstar,
        ] {
            let got = app.matrix_with_engine(&body, eng).unwrap();
            assert_eq!(got["durations"], baseline["durations"], "car N>M {eng:?} durations");
            assert_eq!(got["distances"], baseline["distances"], "car N>M {eng:?} distances");
        }
        // Every cell (including via-ban detour and private car enclave `e5`) matches `/v1/route`!
        for (i, &o) in origs.iter().enumerate() {
            for (j, &d) in dests.iter().enumerate() {
                let r = app
                    .route(&street::read(json!({"waypoints": [o, d], "mode": "car", "profile": "fastest"})).unwrap())
                    .unwrap();
                assert_eq!(baseline["durations"][i][j].as_f64(), r["duration"].as_f64(), "car [{i}][{j}] duration");
                assert_eq!(baseline["distances"][i][j].as_f64(), r["distance"].as_f64(), "car [{i}][{j}] distance");
            }
        }
    }

    // Tight `max_settled` on a private-enclave pair must fail with `422 search_exhausted`, NEVER silent `null`!
    let priv_body: MatrixBody = street::read(json!({
        "origins": [at(g, 6, 0.5).point],
        "destinations": [at(g, 5, 0.5).point],
        "mode": "car",
        "profile": "fastest"
    }))
    .unwrap();
    let tight = SearchControl {
        max_settled: 2,
        ..SearchControl::default()
    };
    for eng in [MatrixEngine::Tree, MatrixEngine::TurnTableShared, MatrixEngine::Auto] {
        let err = app.matrix_with_engine_controlled(&priv_body, &tight, eng).unwrap_err();
        assert_eq!(err.code, "search_exhausted", "private car pair must return search_exhausted on {eng:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Bike `rider_ends` private street on `4 × 1` and `4 × 2` (`N > M`).
    let mut g_r = town().clone();
    let priv_e = 50u32;
    let mut r_flags = g_r.node_flags.to_vec();
    r_flags[g_r.edge_from(priv_e as usize) as usize] |= u32::from(N_PRIVATE_BIKE);
    g_r.node_flags = Box::leak(r_flags.into_boxed_slice());
    let mut ways = g_r.v4_ways().unwrap().to_vec();
    let priv_way = g_r.edge_way(priv_e as usize);
    ways[priv_way as usize].flags = 0;
    ways[priv_way as usize].foot = 0;
    g_r.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    g_r.rider_ways = Box::leak(
        vec![RiderWay {
            way: priv_way,
            bike_priority: 1.0,
            modes: RIDER_BIKE,
            flags: W_BIKE | W_BIKE_FWD | W_BIKE_BWD,
            foot: 0,
            foot_priority: 0,
            flags3: 0,
            _pad: [0; 3],
        }]
        .into_boxed_slice(),
    );
    g_r.bike_ends = Box::leak(vec![[priv_e, 1]].into_boxed_slice());
    let mut bits = vec![0u32; g_r.n_edges().div_ceil(32)];
    bits[priv_e as usize / 32] |= 1 << (priv_e as usize % 32);
    g_r.rider_end_bits = Box::leak(bits.into_boxed_slice());
    g_r.graph_id = sidewinder_core::graph::compute_graph_id(&g_r);
    let g_r: &'static Graph = Box::leak(Box::new(g_r));
    let dir_r = scratch_dir("asym-rider-ends");
    let pool_r = build_pool(g_r, &dir_r, &["direct"], &["direct"]);
    let app_r = App::of(Map::new(g_r).with_rider_ends(true).with_hierarchy(Some(pool_r))).with_workers(2);

    let r_origs = [
        at(g_r, 5, 0.4).point,
        at(g_r, 20, 0.5).point,
        at(g_r, 80, 0.5).point,
        at(g_r, priv_e, 0.5).point,
    ];
    let r_dests = [at(g_r, 120, 0.5).point, at(g_r, priv_e, 0.5).point];
    let r_body: MatrixBody = street::read(json!({
        "origins": r_origs,
        "destinations": r_dests,
        "profile": "direct",
        "maxDuration": 3600
    }))
    .unwrap();
    let r_base = app_r.matrix_with_engine(&r_body, MatrixEngine::Tree).unwrap();
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
        MatrixEngine::PotentialAstar,
    ] {
        let got = app_r.matrix_with_engine(&r_body, eng).unwrap();
        assert_eq!(got["durations"], r_base["durations"], "rider_ends N>M {eng:?}");
        assert_eq!(got["distances"], r_base["distances"], "rider_ends N>M {eng:?}");
    }
    for (i, &o) in r_origs.iter().enumerate() {
        for (j, &d) in r_dests.iter().enumerate() {
            if o == d {
                assert_eq!(r_base["durations"][i][j], json!(0.0));
                continue;
            }
            let r = app_r.route(&street::read(json!({"waypoints": [o, d], "profile": "direct"})).unwrap()).unwrap();
            assert_eq!(r_base["durations"][i][j].as_f64(), r["duration"].as_f64());
            assert_eq!(r_base["distances"][i][j].as_f64(), r["distance"].as_f64());
        }
    }
    let _ = std::fs::remove_dir_all(&dir_r);
}

/// Reverse isochrone (`direction: "to"`) edge cases: destination inside `CAR_ENDS_ONLY`
/// enclave, car & bike via-way bans, Safer `detour_cap` (`EdgeDirect::new_backward`),
/// midblock walking `sides: true`, and `complete: false` under unsettled cap.
#[test]
fn reverse_isochrone_car_enclaves_via_bans_detour_cap_and_incomplete() {
    // 1. Destination inside `CAR_ENDS_ONLY` private enclave + car via-way ban.
    // 0 -> 1 (~1.1 km so `p_orig` is well outside node 1's 300 m car buffer) -> 2 -> 3
    // (via-ban [0->1, 1->2, 2->3]), long detour 1 -> 4 -> 2 (~3.3 km),
    // and private enclave 3 <-> 5 (`CAR_ENDS_ONLY`, area 1).
    let mut net = Network::new(&[
        [-902_100_000, 386_000_000], // 0
        [-901_970_000, 386_000_000], // 1
        [-901_940_000, 386_000_000], // 2
        [-901_910_000, 386_000_000], // 3
        [-901_955_000, 386_150_000], // 4 (long detour ~3.3 km)
        [-901_880_000, 386_000_000], // 5 (private enclave destination)
    ]);
    net.edge(0, 1); // e0
    net.edge(1, 2); // e1
    net.edge(2, 3); // e2
    net.edge(1, 4); // e3
    net.edge(4, 2); // e4
    net.edge(3, 5); // e5 (private)
    attach_network_tail(&mut net, 0);
    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        };
        g.n_ways()
    ];
    car_ways[5].flags = CAR_ENDS_ONLY;
    g.car_ways = car_ways.leak();
    g.car_ends = vec![[5, 1]].leak();
    // Apply BOTH car and bike via-ban on [0, 2, 4].
    let ex = via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for &v in &ex.junctions {
        flags[v as usize] |= u32::from(N_CAR_BAN) | u32::from(N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.car_via_states = Box::leak(ex.states.clone().into_boxed_slice());
    g.car_via_turns = Box::leak(ex.turns.clone().into_boxed_slice());
    g.car_via_back = Box::leak(ex.back.clone().into_boxed_slice());
    g.car_via_clones = Box::leak(ex.clones.clone().into_boxed_slice());
    g.via_states = Box::leak(ex.states.into_boxed_slice());
    g.via_turns = Box::leak(ex.turns.into_boxed_slice());
    g.via_back = Box::leak(ex.back.into_boxed_slice());
    g.via_clones = Box::leak(ex.clones.into_boxed_slice());
    let g: &'static Graph = Box::leak(Box::new(g));
    let app = App::new(g);

    let p_orig = at(g, 0, 0.2).point;
    let p_priv_dst = at(g, 5, 0.5).point;

    // Car reverse isochrone into `CAR_ENDS_ONLY` destination admits the enclave (`car::Ends::to`),
    // respects the car via-ban (so `p_orig` requires the long detour, NOT the banned straight line!).
    let r_car = app
        .route(&street::read(json!({"waypoints": [p_orig, p_priv_dst], "mode": "car", "profile": "fastest"})).unwrap())
        .unwrap();
    let t_car = r_car["duration"].as_f64().unwrap();
    // A straight-line shortcut through the banned via-way would take ~150 s; detour takes > 220 s.
    assert!(t_car > 220.0, "expected via-ban detour > 220s, got {t_car}");
    let iso_car = app
        .isochrone(
            &street::read(json!({
                "from": p_priv_dst,
                "direction": "to",
                "mode": "car",
                "profile": "fastest",
                "bands": [180.0, t_car + 30.0]
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(
        !in_area(&iso_car["bands"][0]["area"]["coordinates"], p_orig),
        "car via-ban must exclude p_orig at 180s (route takes {t_car}s)"
    );
    assert!(
        in_area(&iso_car["bands"][1]["area"]["coordinates"], p_orig),
        "car reverse isochrone into private enclave must include p_orig at {}s",
        t_car + 30.0
    );

    // Bike via-ban check on `direction: "to"` as well.
    let p_bike_dst = at(g, 2, 0.8).point;
    let r_bike = app
        .route(&street::read(json!({"waypoints": [p_orig, p_bike_dst], "mode": "bike", "profile": "direct"})).unwrap())
        .unwrap();
    let t_bike = r_bike["duration"].as_f64().unwrap();
    let iso_bike = app
        .isochrone(
            &street::read(json!({
                "from": p_bike_dst,
                "direction": "to",
                "mode": "bike",
                "profile": "direct",
                "bands": [t_bike * 0.5, t_bike + 30.0]
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(!in_area(&iso_bike["bands"][0]["area"]["coordinates"], p_orig));
    assert!(in_area(&iso_bike["bands"][1]["area"]["coordinates"], p_orig));

    // 2. Safer `detour_cap` (`EdgeDirect::new_backward`) on reverse isochrone:
    // `shortcut_network(2000.0)` has a 1 km busy arterial vs a 5 km quiet detour.
    // At a band between the capped arterial time (~250 s) and the uncapped detour time (~1000 s),
    // `direction: "to"` must include the origin because Safer's detour cap caps `/v1/route`!
    let mut net_cap = sidewinder_core::test_support::shortcut_network(2000.0);
    attach_network_tail(&mut net_cap, 0);
    let g_cap: &'static Graph = Box::leak(Box::new(net_cap.build()));
    let app_cap = App::new(g_cap);
    let o_cap = at(g_cap, 0, 0.5).point;
    let d_cap = at(g_cap, 2, 0.5).point;
    let r_safer = app_cap
        .route(&street::read(json!({"waypoints": [o_cap, d_cap], "mode": "bike", "profile": "safer"})).unwrap())
        .unwrap();
    let t_safer = r_safer["duration"].as_f64().unwrap();
    assert!(t_safer < 400.0, "expected capped safer route < 400s, got {t_safer}");
    let iso_safer = app_cap
        .isochrone(&street::read(json!({"from": d_cap, "direction": "to", "mode": "bike", "profile": "safer", "bands": [t_safer + 20.0]})).unwrap())
        .unwrap();
    assert!(
        in_area(&iso_safer["bands"][0]["area"]["coordinates"], o_cap),
        "reverse safer isochrone must include origin via EdgeDirect::new_backward detour cap"
    );

    // 2b. Midblock busy-street walking `sides: true` on `direction: "to"`:
    // destination snapped slightly off-center on a busy arterial; origins on the
    // near side and across the street must both be handled cleanly and agree with `/v1/route`.
    let tg_app = App::new(tower_grove());
    // Grand Blvd (busy arterial in Tower Grove): midblock point slightly east/west of centerline.
    let grand_east = [-90.2431, 38.6030];
    let grand_west = [-90.2434, 38.6030];
    let grand_north = [-90.2431, 38.6050];
    let iso_walk_sided = tg_app
        .isochrone(
            &street::read(json!({
                "from": grand_east,
                "direction": "to",
                "mode": "walk",
                "profile": "chill",
                "sides": true,
                "bands": [180, 360]
            }))
            .unwrap(),
        )
        .unwrap();
    for probe in [grand_west, grand_north] {
        let r = tg_app
            .route(&street::read(json!({"waypoints": [probe, grand_east], "mode": "walk", "profile": "chill", "sides": true})).unwrap())
            .unwrap();
        let dur = r["duration"].as_f64().unwrap();
        let start = [
            r["geometry"]["coordinates"][0][0].as_f64().unwrap(),
            r["geometry"]["coordinates"][0][1].as_f64().unwrap(),
        ];
        if dur <= 359.0 {
            assert!(
                in_area(&iso_walk_sided["bands"][1]["area"]["coordinates"], start),
                "midblock sided walk probe ({dur}s <= 360s) must lie inside direction:\"to\" band"
            );
        }
    }

    // 3. `complete: false` verification on `timed_backward` when a capped search leaves
    // unsettled directions in time (tested directly on `town()` with tiny budget).
    let g_t = town();
    let m_safer = sidewinder_core::cost::Metric::lazy(g_t, Params::builtin("safer", None).unwrap());
    let dst_t = at(g_t, 50, 0.5);
    let mut bwd_t = sidewinder_core::search::Tree::new(g_t);
    bwd_t.backward_time_capped(g_t, &m_safer, &dst_t, 1200.0, 1.0, 5);
    assert!(!bwd_t.finished());
    let (share, earliest) = bwd_t.unsettled_bound(g_t, &m_safer, &dst_t, 1200.0, None).unwrap();
    assert!(share > sidewinder_server::isochrone::UNSETTLED, "expected high unsettled share, got {share}");
    let mut pts_out = vec![(dst_t.point, 0.0)];
    let mut runs_out = Vec::new();
    runs_out.push(0..1);
    let mut beside_out = Vec::new();
    let sampled = bwd_t
        .timed_streets_into_parallel(
            g_t,
            &m_safer,
            &dst_t,
            sidewinder_core::search::Sampling {
                seconds: 1200.0,
                step: 12.5,
                top_speed: 30.0 / 3.6,
                margin: 100.0,
            },
            None,
            sidewinder_core::search::TimedHints {
                earliest: Some(earliest),
                ..Default::default()
            },
            1,
            &mut pts_out,
            &mut runs_out,
            &mut beside_out,
        )
        .unwrap();
    let timing = sidewinder_server::isochrone::Timing {
        points: pts_out,
        runs: runs_out,
        beside: beside_out,
        settled: bwd_t.settled + sampled.settled,
        stages: vec![(bwd_t.settled, share)],
        sampled,
    };
    assert!(!timing.complete(), "incomplete reverse isochrone must report complete: false");
}

/// Custom `Keys` offering `Capability::DRIVING` and refusing it for non-internal
/// plans must return `403 not_in_plan` (`feature: "driving"`) on BOTH rectangular
/// `/v1/matrix` and reverse `/v1/isochrone` (`direction: "to"`).
#[tokio::test]
async fn driving_not_in_plan_gate_on_rect_matrix_and_reverse_isochrone() {
    struct DrivingGated(Arc<clients::ClientKeys>);
    impl Keys for DrivingGated {
        fn identify(&self, key: &Presented) -> Who {
            self.0.identify(key)
        }
        fn open(&self) -> bool {
            self.0.open()
        }
        fn offers(&self, cap: Capability) -> bool {
            cap == Capability::DRIVING
        }
        fn refuse(&self, who: &clients::Identity, uses: &[Capability]) -> Option<Refusal> {
            if !who.drives && uses.contains(&Capability::DRIVING) {
                return Some(Refusal {
                    capability: Capability::DRIVING,
                    name: "driving".to_string(),
                });
            }
            None
        }
    }

    let temp = Temp::new("driving-gate-316");
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("int", clients::hash("int-key")).unwrap();
    store.write(&temp.store()).unwrap();
    let base = App::new(tower_grove()).with_clients(temp.store()).unwrap();
    let gated = Arc::new(DrivingGated(base.client_keys().clone()));
    let app = Arc::new(base.with_key_source(gated));

    let a = [-90.2595, 38.6076];
    let b = [-90.2470, 38.6052];

    let (status, err) = post_json(
        &app,
        "/v1/matrix",
        json!({"origins": [a, b], "destinations": [b], "mode": "car"}),
        Some("pub-key"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{err}");
    assert_eq!(err["code"], "not_in_plan");
    assert_eq!(err["feature"], "driving");

    let (status, err) = post_json(
        &app,
        "/v1/isochrone",
        json!({"from": a, "direction": "to", "mode": "car", "bands": [180]}),
        Some("pub-key"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{err}");
    assert_eq!(err["code"], "not_in_plan");
    assert_eq!(err["feature"], "driving");

    // Internal key with driving passes both.
    let (status, ok_m) = post_json(
        &app,
        "/v1/matrix",
        json!({"origins": [a, b], "destinations": [b], "mode": "car"}),
        Some("int-key"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok_m}");
    let (status, ok_i) = post_json(
        &app,
        "/v1/isochrone",
        json!({"from": a, "direction": "to", "mode": "car", "bands": [180]}),
        Some("int-key"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok_i}");
}

/// Verifies that provable Safer detour-cap skipping preserves `REACH_CAP_CHECKS` (8)
/// and `RECT_CAP_CHECKS_MAX` (64) slice admission identically to `Tree` in both
/// `row_wise` and column-wise orientations, and that `SWTTCH03` parametric Safer
/// symmetric matrices (with diagonal self-pairs) match `Tree` bit-for-bit across
/// short, medium, and long horizons without spurious `rect_via_tree` fallbacks.
#[test]
fn safer_detour_cap_skip_preserves_slice_admission_and_tree_parity() {
    // 1. Mixed slow-skippable + real-detour network:
    //    `shortcut_network(2000.0)` gives a real detour pair (~1000m straight, ~1000m capped,
    //    ~4200m / ~1050s uncapped Safer — visible under `maxDuration = 1500s`).
    //    Add 8 straight calm branches of ~9.5 km from node 0: their Safer route is ~9.5 km
    //    (<= `detour_limit` 19 km) and takes ~2000s (> 1500s), while `straight <= top_speed * 1500s`
    //    (~12500m), so `Tree` puts them in `slice_need` and non-Tree exact backends skip their
    //    redundant `search_capped_controlled` while still counting them in `slice_need` and `total_capped`.
    let mut net = sidewinder_core::test_support::shortcut_network(2000.0);
    let p_start = net.nodes[0];
    let p_end = net.nodes[3];

    let mut orig_edges = Vec::new();
    for k in 0..9i32 {
        let nid = net.nodes.len() as u32;
        net.nodes.push([p_start[0] - (k + 1) * 500, p_start[1] + k * 200]);
        net.flags.push(0);
        orig_edges.push(net.streets.len() as u32);
        net.edge(0, nid);
    }

    // Real detour destination right past node 3.
    let detour_nid = net.nodes.len() as u32;
    net.nodes.push([p_end[0] + 500, p_end[1]]);
    net.flags.push(0);
    let detour_edge = net.streets.len() as u32;
    net.edge(3, detour_nid);

    // Nearby non-detour destination south of node 0 so every origin reaches it in-time
    // well below `detour_limit` (`straight ≈ route`).
    let near_nid = net.nodes.len() as u32;
    net.nodes.push([p_start[0], p_start[1] - 30_000]);
    net.flags.push(0);
    let near_edge = net.streets.len() as u32;
    net.edge(0, near_nid);

    // 8 distinct straight slow-skippable destinations ~9.5 km north of node 0
    // (1e5 = 0.01 deg lat ≈ 1111 m, so 855_000 ≈ 9500 m).
    let mut slow_edges = Vec::new();
    for k in 0..8i32 {
        let mut prev = 0u32;
        let dx = (k - 4) * 3_000;
        let total_dy = 855_000 + k * 5_000;
        let steps = 8;
        let mut last_e = 0u32;
        for s in 1..=steps {
            let nid = net.nodes.len() as u32;
            net.nodes.push([p_start[0] + dx * s / steps, p_start[1] + total_dy * s / steps]);
            net.flags.push(0);
            last_e = net.streets.len() as u32;
            net.edge(prev, nid);
            prev = nid;
        }
        slow_edges.push(last_e);
    }
    attach_network_tail(&mut net, 0);
    let g: &'static Graph = Box::leak(Box::new(net.build()));
    let dir = scratch_dir("detour-cap-skip-admission");
    let pool = build_pool(g, &dir, &["safer", "direct"], &["safer", "direct"]);
    let app = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4);

    let origs: Vec<[f64; 2]> = orig_edges.iter().map(|&e| at(g, e, 0.5).point).collect();
    let detour_pt = at(g, detour_edge, 0.5).point;
    let near_pt = at(g, near_edge, 0.5).point;
    let slow_pts: Vec<[f64; 2]> = slow_edges.iter().map(|&e| at(g, e, 0.5).point).collect();

    // Case A: 2 origins × (1 detour + 7 slow-skippable) = 8 checks per row (<= REACH_CAP_CHECKS).
    // Slice MUST be admitted: detour cell is capped (< 1500m), slow cells are null.
    let mut dests_8 = vec![detour_pt];
    dests_8.extend_from_slice(&slow_pts[..7]);
    let body_8: MatrixBody = street::read(json!({
        "origins": &origs[..2],
        "destinations": &dests_8,
        "profile": "safer",
        "maxDuration": 1500
    }))
    .unwrap();
    let tree_8 = app.matrix_with_engine(&body_8, MatrixEngine::Tree).unwrap();
    for i in 0..2 {
        let d = tree_8["distances"][i][0].as_f64().unwrap();
        assert!(d < 1500.0, "case A row {i} detour cell should be capped (<1500m), got {d}");
        for j in 1..8 {
            assert!(tree_8["durations"][i][j].is_null(), "case A slow cell ({i},{j}) should be null");
        }
    }
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::PotentialAstar,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
    ] {
        let got = app.matrix_with_engine(&body_8, eng).unwrap();
        assert_eq!(got["durations"], tree_8["durations"], "case A {eng:?} durations");
        assert_eq!(got["distances"], tree_8["distances"], "case A {eng:?} distances");
    }

    // Case B: 2 origins × (1 detour + 8 slow-skippable) = 9 checks per row (> REACH_CAP_CHECKS).
    // Counting skippable cells in `slice_need` MUST reject the slice identically to `Tree`,
    // keeping the real detour cell uncapped (> 4000m).
    let mut dests_9 = vec![detour_pt];
    dests_9.extend_from_slice(&slow_pts[..8]);
    let body_9: MatrixBody = street::read(json!({
        "origins": &origs[..2],
        "destinations": &dests_9,
        "profile": "safer",
        "maxDuration": 1500
    }))
    .unwrap();
    let tree_9 = app.matrix_with_engine(&body_9, MatrixEngine::Tree).unwrap();
    for i in 0..2 {
        let d = tree_9["distances"][i][0].as_f64().unwrap();
        assert!(d > 4000.0, "case B row {i} detour cell must stay uncapped (>4000m), got {d}");
    }
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::PotentialAstar,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
    ] {
        let got = app.matrix_with_engine(&body_9, eng).unwrap();
        assert_eq!(got["durations"], tree_9["durations"], "case B {eng:?} durations");
        assert_eq!(got["distances"], tree_9["distances"], "case B {eng:?} distances");
    }

    // Case C: Column-wise (`!row_wise`) transpose of Case B (`9 × 2`): 9 origins × 2 destinations
    // where each column has 1 detour + 8 slow-skippable = 9 checks (> REACH_CAP_CHECKS).
    let body_9_col: MatrixBody = street::read(json!({
        "origins": &dests_9,
        "destinations": &origs[..2],
        "profile": "safer",
        "maxDuration": 1500
    }))
    .unwrap();
    let tree_9_col = app.matrix_with_engine(&body_9_col, MatrixEngine::Tree).unwrap();
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::PotentialAstar,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
    ] {
        let got = app.matrix_with_engine(&body_9_col, eng).unwrap();
        assert_eq!(got["durations"], tree_9_col["durations"], "case C col-wise {eng:?} durations");
        assert_eq!(got["distances"], tree_9_col["distances"], "case C col-wise {eng:?} distances");
    }

    // Case D: Cumulative `RECT_CAP_CHECKS_MAX` (64) budget accounting across 9 rows × 8 checks
    // (each row has 1 detour + 7 slow-skippable + 1 nearby non-detour = 9 dests so `9 <= 9` runs row-wise).
    // Rows 0..8 consume 64 checks (including skipped slow cells); row 8 would hit 72 > 64 and MUST
    // stay uncapped (> 4000m) identically to `Tree`.
    let mut dests_cum = vec![detour_pt];
    dests_cum.extend_from_slice(&slow_pts[..7]);
    dests_cum.push(near_pt);
    let body_cum: MatrixBody = street::read(json!({
        "origins": &origs,
        "destinations": &dests_cum,
        "profile": "safer",
        "maxDuration": 1500
    }))
    .unwrap();
    let tree_cum = app.matrix_with_engine(&body_cum, MatrixEngine::Tree).unwrap();
    for i in 0..8 {
        let d = tree_cum["distances"][i][0].as_f64().unwrap();
        assert!(d < 1500.0, "case D row {i} should be capped (<1500m), got {d}");
    }
    let d8 = tree_cum["distances"][8][0].as_f64().unwrap();
    assert!(d8 > 4000.0, "case D row 8 must stay uncapped (>4000m), got {d8}");
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::PotentialAstar,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
    ] {
        let got = app.matrix_with_engine(&body_cum, eng).unwrap();
        assert_eq!(got["durations"], tree_cum["durations"], "case D {eng:?} durations");
        assert_eq!(got["distances"], tree_cum["distances"], "case D {eng:?} distances");
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Symmetric `10 × 10` (with diagonal self-pairs) on Tower Grove with `SWTTCH03`
    // parametric Safer turn table across short, medium, and long horizons.
    let tg = tower_grove();
    let dir_v3 = scratch_dir("safer-v3-sym-parity");
    let j = Junctions::of(tg);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = h.down();
    let id = h.id();
    let hier_path = dir_v3.join("tg.swmap.hier");
    h.write_serving(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(tg)}))
        .unwrap();
    for &name in &["safer", "direct"] {
        let p = Params::builtin(name, None).unwrap();
        let prof = weights::Profile::of(tg, name, &p);
        let c = weights::customize(tg, &h, &down, &prof);
        weights::write(&weights::path_for(&hier_path, &prof), tg, &id, &prof, &c, &json!({})).unwrap();
    }
    let safer_p = Params::builtin("safer", None).unwrap();
    let spec = turn_table::ParametricSpec::safer_default();
    let prof_v3 = turn_table::Profile::of_parametric(tg, "safer-parametric", &safer_p, spec.clone()).unwrap();
    let v3_opts = turn_table::StreamOptions {
        spill_parent: Some(&dir_v3),
        existing_order: Some(&order),
        perfect_prune: true,
        format: turn_table::TtFormat::V3 { hot_min: 8, spec },
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(
        &turn_table::path_for(&hier_path, &prof_v3),
        tg,
        &h,
        &id,
        &prof_v3,
        &v3_opts,
        &json!({}),
        &|| false,
    )
    .unwrap()
    .unwrap();
    let pool_v3 = Arc::new(Pool::load(&hier_path, tg).unwrap());
    assert!(pool_v3.refused.is_empty(), "refused: {:?}", pool_v3.refused);
    let app_v3 = App::of(Map::new(tg).with_hierarchy(Some(pool_v3))).with_workers(4);

    let sym_pts = [
        [-90.2595, 38.6076],
        [-90.2470, 38.6052],
        [-90.2530, 38.6020],
        [-90.2620, 38.6040],
        [-90.2495, 38.6090],
        [-90.2560, 38.6060],
        [-90.2510, 38.6045],
        [-90.2580, 38.6025],
        [-90.2485, 38.6075],
        [-90.2610, 38.6065],
    ];
    for max_dur in [60.0, 120.0, 180.0, 300.0, 900.0, 1800.0, 3600.0] {
        let body: MatrixBody = street::read(json!({
            "origins": &sym_pts,
            "destinations": &sym_pts,
            "mode": "bike",
            "profile": "safer",
            "maxDuration": max_dur
        }))
        .unwrap();
        let baseline = app_v3.matrix_with_engine(&body, MatrixEngine::Tree).unwrap();
        for eng in [
            MatrixEngine::Auto,
            MatrixEngine::PotentialAstar,
            MatrixEngine::TurnTableShared,
            MatrixEngine::TurnTableRphast,
        ] {
            let got = app_v3.matrix_with_engine(&body, eng).unwrap();
            assert_eq!(got["durations"], baseline["durations"], "v3 sym maxDuration={max_dur} {eng:?} durations");
            assert_eq!(got["distances"], baseline["distances"], "v3 sym maxDuration={max_dur} {eng:?} distances");
        }
    }
    let _ = std::fs::remove_dir_all(&dir_v3);
}
