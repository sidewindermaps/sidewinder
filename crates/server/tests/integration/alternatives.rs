//! Integration tests for #313: native alternative routes on `POST /v1/route`.

use crate::support::tower_grove as graph;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::car::CarWay;
use sidewinder_core::cost::Params;
use sidewinder_core::graph::Graph;
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table};
use sidewinder_core::parks::{Park, Parks};
use sidewinder_core::test_support::Network;
use sidewinder_server::{App, Map, router};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2640, 38.6095];
const B: [f64; 2] = [-90.2425, 38.6032];

fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
}

async fn post_json(app: &Arc<App>, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = router(app.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn decode_polyline(s: &str, precision: u32) -> Vec<[f64; 2]> {
    let scale = 10f64.powi(precision as i32);
    let bytes = s.as_bytes();
    let mut i = 0;
    let (mut lat, mut lon) = (0i64, 0i64);
    let mut out = Vec::new();
    while i < bytes.len() {
        let mut next = || -> i64 {
            let (mut shift, mut acc) = (0u32, 0i64);
            loop {
                let b = (bytes[i] as i64) - 63;
                i += 1;
                acc |= (b & 0x1f) << shift;
                shift += 5;
                if b < 0x20 {
                    break;
                }
            }
            if acc & 1 != 0 { !(acc >> 1) } else { acc >> 1 }
        };
        lat += next();
        lon += next();
        out.push([lon as f64 / scale, lat as f64 / scale]);
    }
    out
}

fn attach_strings(g: &mut Graph, strings: &[&str]) {
    let mut offsets = Vec::with_capacity(strings.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in strings {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    g.str_offsets = Box::leak(offsets.into_boxed_slice());
    g.str_bytes = Box::leak(bytes.into_boxed_slice());
}

fn assert_delta_reconciles_with_summaries(primary_sum: &Value, alt_sum: &Value, delta: &Value) {
    let check_f = |k: &str, got: f64, want: f64| {
        assert!((got - tenth(want)).abs() < 1e-6, "delta.{k}: got {got}, want {}", tenth(want));
    };
    check_f(
        "distance",
        delta["distance"].as_f64().unwrap(),
        alt_sum["distance"].as_f64().unwrap() - primary_sum["distance"].as_f64().unwrap(),
    );
    check_f(
        "duration",
        delta["duration"].as_f64().unwrap(),
        alt_sum["duration"].as_f64().unwrap() - primary_sum["duration"].as_f64().unwrap(),
    );
    check_f(
        "ascent",
        delta["ascent"].as_f64().unwrap(),
        alt_sum["ascent"].as_f64().unwrap() - primary_sum["ascent"].as_f64().unwrap(),
    );
    check_f(
        "descent",
        delta["descent"].as_f64().unwrap(),
        alt_sum["descent"].as_f64().unwrap() - primary_sum["descent"].as_f64().unwrap(),
    );
    check_f(
        "busyMeters",
        delta["busyMeters"].as_f64().unwrap(),
        alt_sum["traffic"]["busy"]["meters"].as_f64().unwrap() - primary_sum["traffic"]["busy"]["meters"].as_f64().unwrap(),
    );
    check_f(
        "protectedMeters",
        delta["protectedMeters"].as_f64().unwrap(),
        alt_sum["infra"]["protected"]["meters"].as_f64().unwrap() - primary_sum["infra"]["protected"]["meters"].as_f64().unwrap(),
    );
    check_f(
        "pathMeters",
        delta["pathMeters"].as_f64().unwrap(),
        alt_sum["infra"]["path"]["meters"].as_f64().unwrap() - primary_sum["infra"]["path"]["meters"].as_f64().unwrap(),
    );
    check_f(
        "unprotectedBusyMeters",
        delta["unprotectedBusyMeters"].as_f64().unwrap(),
        alt_sum["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap() - primary_sum["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap(),
    );
    check_f(
        "parkMeters",
        delta["parkMeters"].as_f64().unwrap(),
        alt_sum["parks"]["meters"].as_f64().unwrap() - primary_sum["parks"]["meters"].as_f64().unwrap(),
    );
    assert_eq!(
        delta["turns"].as_i64().unwrap(),
        alt_sum["turns"].as_i64().unwrap() - primary_sum["turns"].as_i64().unwrap()
    );
    assert_eq!(
        delta["signalizedCrossings"].as_i64().unwrap(),
        alt_sum["crossings"]["signalized"].as_i64().unwrap() - primary_sum["crossings"]["signalized"].as_i64().unwrap()
    );
    assert_eq!(
        delta["unsignalizedCrossings"].as_i64().unwrap(),
        alt_sum["crossings"]["unsignalized"].as_i64().unwrap() - primary_sum["crossings"]["unsignalized"].as_i64().unwrap()
    );
    assert_eq!(
        delta["unsignalizedBusyCrossings"].as_i64().unwrap(),
        alt_sum["crossings"]["busyUnsignalized"].as_i64().unwrap() - primary_sum["crossings"]["busyUnsignalized"].as_i64().unwrap()
    );
}

#[tokio::test]
async fn alternatives_return_distinct_corridors_across_bike_walk_and_car_on_tower_grove() {
    let app = Arc::new(App::new(graph()));

    for (label, req_extra) in [
        ("bike/safer", json!({"mode": "bike", "profile": "safer"})),
        ("bike/direct", json!({"mode": "bike", "profile": "direct"})),
        ("walk/chill sides=true", json!({"mode": "walk", "profile": "chill", "sides": true})),
        ("walk/chill sides=false", json!({"mode": "walk", "profile": "chill", "sides": false})),
        ("car/fastest", json!({"mode": "car", "profile": "fastest"})),
        ("car/fewer-turns", json!({"mode": "car", "profile": "fewer-turns"})),
    ] {
        let mut body = json!({
            "waypoints": [A, B],
            "explain": true,
            "alternatives": {
                "count": 3,
                "maxStretch": 1.35,
                "maxOverlap": 0.75
            }
        });
        body.as_object_mut().unwrap().extend(req_extra.as_object().unwrap().clone());

        let (status, ans) = post_json(&app, "/v1/route", body).await;
        assert_eq!(status, StatusCode::OK, "{label}: {ans}");
        let alts = ans["alternatives"].as_array().expect("alternatives array");
        assert!(!alts.is_empty() && alts.len() <= 3, "{label}: expected 1..=3 alternatives, got {}", alts.len());

        let primary_sum = &ans["summary"];
        let primary_dur = primary_sum["duration"].as_f64().unwrap();
        let primary_cost = ans["explanation"]["generalizedCost"].as_f64().unwrap();
        let primary_coords = ans["geometry"]["coordinates"].as_array().unwrap();

        let mut seen_geoms = vec![primary_coords.clone()];
        for (i, alt) in alts.iter().enumerate() {
            // Hoisted fields must be omitted on embedded alternatives.
            for hoisted in ["attribution", "meta", "profile", "refs", "alternatives"] {
                assert!(alt.get(hoisted).is_none(), "{label}[{i}] must not carry `{hoisted}`");
            }
            // Required route fields + summary + explanation + comparison present.
            for key in [
                "distance",
                "duration",
                "ascent",
                "descent",
                "geometry",
                "steps",
                "classes",
                "infra",
                "crossings",
                "summary",
                "explanation",
                "comparison",
            ] {
                assert!(alt.get(key).is_some(), "{label}[{i}] missing `{key}`");
            }

            let alt_coords = alt["geometry"]["coordinates"].as_array().unwrap();
            assert!(!seen_geoms.contains(alt_coords), "{label}[{i}] duplicated another route geometry");
            seen_geoms.push(alt_coords.clone());

            // Strict stretch & overlap invariants.
            let alt_dur = alt["summary"]["duration"].as_f64().unwrap();
            let alt_cost = alt["explanation"]["generalizedCost"].as_f64().unwrap();
            assert!(
                alt_dur <= primary_dur * 1.35 + 0.2,
                "{label}[{i}] duration {alt_dur} exceeds 1.35 * {primary_dur}"
            );
            assert!(
                alt_cost <= primary_cost * 1.35 + 0.5,
                "{label}[{i}] cost {alt_cost} exceeds 1.35 * {primary_cost}"
            );
            let shared_share = alt["comparison"]["sharedShare"].as_f64().unwrap();
            assert!(shared_share <= 0.75 + 1e-6, "{label}[{i}] sharedShare {shared_share} > 0.75");

            // Comparison delta reconciles exactly with `alt.summary - primary.summary`.
            assert_delta_reconciles_with_summaries(primary_sum, &alt["summary"], &alt["comparison"]["delta"]);

            // Every divergence span indexes cleanly into primary and alternative coordinates.
            let divs = alt["comparison"]["divergences"].as_array().unwrap();
            assert!(!divs.is_empty(), "{label}[{i}] distinct alternative must report at least one divergence");
            for d in divs {
                let b0 = d["baselineSpan"][0].as_u64().unwrap() as usize;
                let b1 = d["baselineSpan"][1].as_u64().unwrap() as usize;
                let c0 = d["candidateSpan"][0].as_u64().unwrap() as usize;
                let c1 = d["candidateSpan"][1].as_u64().unwrap() as usize;
                assert!(
                    b0 <= b1 && b1 < primary_coords.len(),
                    "{label}[{i}] invalid baselineSpan [{b0}, {b1}] / {}",
                    primary_coords.len()
                );
                assert!(
                    c0 <= c1 && c1 < alt_coords.len(),
                    "{label}[{i}] invalid candidateSpan [{c0}, {c1}] / {}",
                    alt_coords.len()
                );
            }

            // Explanation consistency under true unpenalized profile.
            let exp = &alt["explanation"];
            let phys = exp["physicalDuration"].as_f64().unwrap();
            let gen_cost = exp["generalizedCost"].as_f64().unwrap();
            let pen = exp["totalPenalty"].as_f64().unwrap();
            assert!(((gen_cost - phys) - pen).abs() < 0.2, "{label}[{i}] explanation penalty mismatch: {exp}");
        }
    }
}

#[tokio::test]
async fn alternatives_enforce_extra_duration_overlap_and_honest_cardinality_on_bridge_graph() {
    let tg = Arc::new(App::new(graph()));

    // First fetch with default overlap 0.75 to inspect actual extra duration and sharedShare.
    let (st, base) = post_json(
        &tg,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "profile": "direct",
            "alternatives": {"count": 3, "maxStretch": 1.5, "maxOverlap": 0.75}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{base}");
    let alts = base["alternatives"].as_array().unwrap();
    assert!(!alts.is_empty(), "expected at least one alternative on direct");

    // Enforce tight maxExtraDuration: every returned alternative must stay <= maxExtraDuration.
    let max_extra = 20.0;
    let (st, capped_time) = post_json(
        &tg,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "profile": "direct",
            "alternatives": {"count": 3, "maxExtraDuration": max_extra, "maxStretch": 1.5, "maxOverlap": 0.75}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{capped_time}");
    for alt in capped_time["alternatives"].as_array().unwrap() {
        let dt = alt["comparison"]["delta"]["duration"].as_f64().unwrap();
        assert!(dt <= max_extra + 1e-6, "extra duration {dt} exceeded cap {max_extra}");
    }

    // Tightening maxOverlap below the first alternative's sharedShare must filter out routes exceeding it.
    let first_share = alts[0]["comparison"]["sharedShare"].as_f64().unwrap();
    if first_share >= 0.15 {
        let tight_overlap = (first_share - 0.05).clamp(0.05, 0.95);
        let (st, tight) = post_json(
            &tg,
            "/v1/route",
            json!({
                "waypoints": [A, B],
                "mode": "bike",
                "profile": "direct",
                "alternatives": {"count": 3, "maxStretch": 1.5, "maxOverlap": tight_overlap}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{tight}");
        for alt in tight["alternatives"].as_array().unwrap() {
            let s = alt["comparison"]["sharedShare"].as_f64().unwrap();
            assert!(s <= tight_overlap + 1e-6, "sharedShare {s} > {tight_overlap}");
        }
    }

    // Single-corridor bridge graph with a dead-end side spur: must honestly return `alternatives: []`
    // and never invent a hairpin/loop onto the dead-end spur.
    let mut nodes = vec![
        [0, 0],
        [30_000, 0],
        [60_000, 0],
        [90_000, 0],
        [30_000, 10_000], // dead-end spur off node 1
    ];
    let tail_start = nodes.len() as u32;
    for k in 1..=210i32 {
        nodes.push([-k * 500, 0]);
    }
    let mut net = Network::new(&nodes);
    net.edge(0, 1);
    net.edge(1, 2);
    net.edge(2, 3);
    net.edge(1, 4); // dead-end spur
    net.edge(0, tail_start);
    for k in 0..209u32 {
        net.edge(tail_start + k, tail_start + k + 1);
    }
    let mut built = net.build();
    built.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0
            };
            built.n_ways()
        ]
        .into_boxed_slice(),
    );
    let bridge_app = Arc::new(App::new(Box::leak(Box::new(built))));

    for mode in ["bike", "walk", "car"] {
        let (st, res) = post_json(
            &bridge_app,
            "/v1/route",
            json!({
                "waypoints": [[0.0005, 0.0], [0.0085, 0.0]],
                "mode": mode,
                "alternatives": {"count": 3, "maxStretch": 2.0, "maxOverlap": 0.95}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mode}: {res}");
        assert_eq!(
            res["alternatives"].as_array().unwrap().len(),
            0,
            "{mode} on single-corridor bridge must return []: {res}"
        );
    }
}

#[tokio::test]
async fn alternatives_pin_collinear_divergence_spans_across_geometries_park_names_and_slim_modes() {
    // Perfectly collinear primary road (0 -> 1 -> 2 -> 3) with two parallel corridors
    // (north through a named park, south on a parallel street). Without pre-RDP pinning,
    // straight-line junctions 1 and 2 on the primary route would simplify away.
    let mut nodes = vec![
        [0, 0],            // 0: start
        [30_000, 0],       // 1: split
        [130_000, 0],      // 2: rejoin
        [160_000, 0],      // 3: end
        [80_000, 20_000],  // 4: north park apex
        [80_000, -25_000], // 5: south street apex
    ];
    let tail_start = nodes.len() as u32;
    for k in 1..=210i32 {
        nodes.push([-k * 500, 0]);
    }
    let mut net = Network::new(&nodes);
    net.edge(0, 1).way.name = 1;
    net.edge(1, 2).way.name = 1;
    net.edge(2, 3).way.name = 1;
    net.edge(1, 4).way.name = 2;
    net.edge(4, 2).way.name = 2;
    net.edge(1, 5).way.name = 3;
    net.edge(5, 2).way.name = 3;
    net.edge(0, tail_start).way.name = 1;
    for k in 0..209u32 {
        net.edge(tail_start + k, tail_start + k + 1).way.name = 1;
    }
    let mut g = net.build();
    attach_strings(&mut g, &["", "Main St", "Park Trail", "South St"]);
    g.parks = Some(Arc::new(Parks::new(vec![Park {
        name: "North Park".into(),
        outer: vec![[0.005, 0.0005], [0.011, 0.0005], [0.011, 0.003], [0.005, 0.003], [0.005, 0.0005]],
        holes: vec![],
    }])));
    let app = Arc::new(App::new(Box::leak(Box::new(g))));

    let (src, dst) = ([0.0005, 0.0], [0.0155, 0.0]);
    for (geom, park_names, slim, include_summary) in [
        ("geojson", false, false, true),
        ("geojson", true, true, true),
        ("polyline", false, true, true),
        ("polyline6", true, true, false),
    ] {
        let (st, ans) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [src, dst],
                "mode": "bike",
                "profile": "direct",
                "geometry": geom,
                "parkNames": park_names,
                "steps": !slim,
                "classes": !slim,
                "infra": !slim,
                "crossings": !slim,
                "summary": include_summary,
                "explain": true,
                "alternatives": {"count": 2, "maxStretch": 1.4, "maxOverlap": 0.75}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "geom={geom} park={park_names} slim={slim}: {ans}");
        if include_summary {
            assert!(ans.get("summary").is_some());
        } else {
            assert!(ans.get("summary").is_none());
        }

        let decode = |route: &Value| -> Vec<[f64; 2]> {
            match geom {
                "geojson" => route["geometry"]["coordinates"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()])
                    .collect(),
                "polyline" => decode_polyline(route["geometry"].as_str().unwrap(), 5),
                "polyline6" => decode_polyline(route["geometry"].as_str().unwrap(), 6),
                _ => unreachable!(),
            }
        };

        let pts_p = decode(&ans);
        let alts = ans["alternatives"].as_array().unwrap();
        assert_eq!(alts.len(), 2, "expected 2 alternatives on diamond graph");

        for (i, alt) in alts.iter().enumerate() {
            if include_summary {
                assert!(alt.get("summary").is_some());
                assert_delta_reconciles_with_summaries(&ans["summary"], &alt["summary"], &alt["comparison"]["delta"]);
            } else {
                assert!(alt.get("summary").is_none());
            }
            let pts_a = decode(alt);
            let divs = alt["comparison"]["divergences"].as_array().unwrap();
            assert_eq!(divs.len(), 1, "geom={geom} alt[{i}]: {divs:?}");
            let div = &divs[0];
            let sa0 = div["baselineSpan"][0].as_u64().unwrap() as usize;
            let sa1 = div["baselineSpan"][1].as_u64().unwrap() as usize;
            let sb0 = div["candidateSpan"][0].as_u64().unwrap() as usize;
            let sb1 = div["candidateSpan"][1].as_u64().unwrap() as usize;
            assert!(
                sa0 < sa1 && sa1 < pts_p.len(),
                "collinear primary baselineSpan collapsed: [{sa0}, {sa1}] len={}",
                pts_p.len()
            );
            assert!(sb0 < sb1 && sb1 < pts_a.len(), "candidateSpan collapsed: [{sb0}, {sb1}] len={}", pts_a.len());
            let sc = [div["startCoord"][0].as_f64().unwrap(), div["startCoord"][1].as_f64().unwrap()];
            let ec = [div["endCoord"][0].as_f64().unwrap(), div["endCoord"][1].as_f64().unwrap()];
            assert!(sidewinder_core::graph::haversine(pts_p[sa0], sc) < 2.0, "primary start mismatch");
            assert!(sidewinder_core::graph::haversine(pts_p[sa1], ec) < 2.0, "primary end mismatch");
            assert!(sidewinder_core::graph::haversine(pts_a[sb0], sc) < 2.0, "alt start mismatch");
            assert!(sidewinder_core::graph::haversine(pts_a[sb1], ec) < 2.0, "alt end mismatch");
        }
    }
}

#[tokio::test]
async fn alternatives_honor_hard_avoid_polygons_with_tt_cch_and_waypoint_heading() {
    // Three-corridor graph padded past TT-CCH size, with prebuilt Turn-Table CCH sidecars
    // for bike/direct, walk/walk-direct, and car/fastest.
    let mut nodes = vec![
        [0, 0],            // 0: start
        [20_000, 0],       // 1: split
        [120_000, 0],      // 2: rejoin
        [140_000, 0],      // 3: end
        [70_000, 20_000],  // 4: north apex
        [70_000, -25_000], // 5: south apex
    ];
    for k in 0..215 {
        nodes.push([-(k + 1) * 500, 0]);
    }
    let mut net = Network::new(&nodes);
    net.edge(0, 1); // 0
    net.edge(1, 2); // 1 (middle)
    net.edge(2, 3); // 2
    net.edge(1, 4); // 3 (north a)
    net.edge(4, 2); // 4 (north b)
    net.edge(1, 5); // 5 (south a)
    net.edge(5, 2); // 6 (south b)
    net.edge(0, 6);
    for k in 0..214 {
        net.edge(6 + k, 7 + k);
    }
    let mut built = net.build();
    built.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0
            };
            built.n_ways()
        ]
        .into_boxed_slice(),
    );
    let g: &'static Graph = Box::leak(Box::new(built));

    let dir = std::env::temp_dir().join(format!("sw-alts-tt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let j = Junctions::of(g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &ord).unwrap();
    let down = h.down();
    let id = h.id();
    let hier_path = dir.join("g.swmap.hier");
    h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
    for name in ["direct", "walk-direct", "car"] {
        let p = Params::builtin(name, None).unwrap();
        let tp = turn_table::Profile::of(g, name, &p).unwrap();
        let tc = turn_table::customize(g, &h, &down, &tp);
        turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();
    }
    let pool = Arc::new(Pool::load(&hier_path, g).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    let map = Map::new(g).with_hierarchy(Some(pool));
    let app = Arc::new(App::of(map));

    let (src, dst) = ([0.0005, 0.0], [0.0135, 0.0]);
    let north_poly = json!([[0.0065, 0.0015], [0.0075, 0.0015], [0.0075, 0.0025], [0.0065, 0.0025]]);
    let south_poly = json!([[0.0065, -0.0030], [0.0075, -0.0030], [0.0075, -0.0020], [0.0065, -0.0020]]);

    for (mode, profile) in [("bike", "direct"), ("walk", "direct"), ("car", "fastest")] {
        // Unblocked: 2 alternatives (north and south).
        let (st, unblocked) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [src, dst],
                "mode": mode,
                "profile": profile,
                "alternatives": {"count": 3, "maxStretch": 1.5, "maxOverlap": 0.75}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mode}: {unblocked}");
        assert_eq!(unblocked["alternatives"].as_array().unwrap().len(), 2, "{mode}: {unblocked}");

        // Hard-block north corridor -> only south corridor remains (1 alternative, north never entered).
        let (st, one_blocked) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [src, dst],
                "mode": mode,
                "profile": profile,
                "avoid": [{"id": "north", "polygon": north_poly, "hard": true}],
                "alternatives": {"count": 3, "maxStretch": 1.5, "maxOverlap": 0.75}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mode}: {one_blocked}");
        let alts = one_blocked["alternatives"].as_array().unwrap();
        assert_eq!(alts.len(), 1, "{mode} with north hard-blocked should have 1 alt");
        assert_eq!(alts[0]["avoid"], json!({"matched": ["north"], "used": []}));
        for pt in alts[0]["geometry"]["coordinates"].as_array().unwrap() {
            assert!(pt[1].as_f64().unwrap() <= 0.0005, "{mode}: alt entered hard-blocked north corridor: {pt}");
        }

        // Hard-block BOTH north and south corridors -> 0 alternatives honestly.
        let (st, both_blocked) = post_json(
            &app,
            "/v1/route",
            json!({
                "waypoints": [src, dst],
                "mode": mode,
                "profile": profile,
                "avoid": [
                    {"id": "north", "polygon": north_poly, "hard": true},
                    {"id": "south", "polygon": south_poly, "hard": true}
                ],
                "alternatives": {"count": 3, "maxStretch": 1.5, "maxOverlap": 0.75}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mode}: {both_blocked}");
        assert_eq!(both_blocked["alternatives"].as_array().unwrap().len(), 0);
    }

    // Waypoint heading (eastbound = 90 deg) preserved on primary and every alternative.
    let (st, headed) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [
                {"point": src, "heading": 90, "headingTolerance": 30},
                {"point": dst, "heading": 90, "headingTolerance": 30}
            ],
            "mode": "bike",
            "profile": "direct",
            "alternatives": {"count": 2, "maxStretch": 1.5, "maxOverlap": 0.75}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{headed}");
    assert_eq!(headed["alternatives"].as_array().unwrap().len(), 2);
    for alt in headed["alternatives"].as_array().unwrap() {
        let coords = alt["geometry"]["coordinates"].as_array().unwrap();
        assert!(coords[1][0].as_f64().unwrap() > coords[0][0].as_f64().unwrap(), "start must depart eastbound");
        let n = coords.len();
        assert!(
            coords[n - 1][0].as_f64().unwrap() > coords[n - 2][0].as_f64().unwrap(),
            "end must arrive eastbound"
        );
    }
}

#[tokio::test]
async fn alternatives_validation_false_incompatibilities_and_openapi_contract() {
    let app = Arc::new(App::new(graph()));

    // Omitted vs `alternatives: false`: identical answer without `alternatives` key.
    let (s1, mut r_omitted) = post_json(&app, "/v1/route", json!({"waypoints": [A, B]})).await;
    let (s2, mut r_false) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "alternatives": false})).await;
    assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));
    assert!(r_omitted.get("alternatives").is_none());
    assert!(r_false.get("alternatives").is_none());
    r_omitted["meta"]["ms"] = json!(0);
    r_false["meta"]["ms"] = json!(0);
    assert_eq!(serde_json::to_vec(&r_omitted).unwrap(), serde_json::to_vec(&r_false).unwrap());

    // `alternatives: true` and `alternatives: {}` both work with defaults.
    for val in [json!(true), json!({})] {
        let (st, ans) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "alternatives": val})).await;
        assert_eq!(st, StatusCode::OK, "{val}: {ans}");
        assert!(ans["alternatives"].is_array());
        assert!(ans["alternatives"].as_array().unwrap().len() <= 2);
    }

    // Strict 400 bad_request validation: null, wrong types, unknown keys, out-of-range bounds.
    let bad_alternatives = vec![
        Value::Null,
        json!(2),
        json!("yes"),
        json!([]),
        json!({"count": 0}),
        json!({"count": 4}),
        json!({"count": -1}),
        json!({"count": 1.5}),
        json!({"count": null}),
        json!({"count": "2"}),
        json!({"maxExtraDuration": -0.1}),
        json!({"maxExtraDuration": null}),
        json!({"maxExtraDuration": "300"}),
        json!({"maxStretch": 0.99}),
        json!({"maxStretch": 2.01}),
        json!({"maxStretch": null}),
        json!({"maxOverlap": 0.04}),
        json!({"maxOverlap": 0.96}),
        json!({"maxOverlap": null}),
        json!({"unknownKey": 1}),
    ];
    for bad in bad_alternatives {
        let (st, err) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "alternatives": bad})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for alternatives={bad}, got {err}");
        assert_eq!(err["code"], "bad_request");
    }

    // Incompatibilities refused with 400 bad_request.
    let mid = [-90.2530, 38.6060];
    for (desc, body) in [
        ("multi-stop (>2 waypoints)", json!({"waypoints": [A, mid, B], "alternatives": {"count": 2}})),
        (
            "pass-by waypoint",
            json!({"waypoints": [A, {"point": mid, "pass": true}, B], "alternatives": true}),
        ),
        ("passPlaces", json!({"waypoints": [A, B], "passPlaces": {}, "alternatives": {"count": 2}})),
    ] {
        let (st, err) = post_json(&app, "/v1/route", body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{desc}: {err}");
        assert_eq!(err["code"], "bad_request", "{desc}: {err}");
    }

    // `alternatives: false` remains allowed on multi-stop and pass-by routes.
    let (st, multi_ok) = post_json(&app, "/v1/route", json!({"waypoints": [A, mid, B], "alternatives": false})).await;
    assert_eq!(st, StatusCode::OK, "{multi_ok}");
    assert!(multi_ok.get("alternatives").is_none());

    // Non-finite numeric literals in `alternatives` are rejected with 400 bad_request.
    for literal in ["NaN", "Infinity", "-Infinity", "1e400"] {
        let payload = format!(r#"{{"waypoints":[{A:?},{B:?}],"alternatives":{{"maxExtraDuration":{literal}}}}}"#);
        let req = Request::post("/v1/route")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap();
        let res = router(app.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "expected 400 for {literal}");
    }

    // Slim opt-outs (`steps: false, crossings: false, summary: false`) preserve identical comparison deltas.
    let (s_full, full_res) = post_json(
        &app,
        "/v1/route",
        json!({"waypoints": [A, B], "mode": "bike", "profile": "safer", "alternatives": {"count": 2}}),
    )
    .await;
    let (s_slim, slim_res) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "profile": "safer",
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false,
            "summary": false,
            "alternatives": {"count": 2}
        }),
    )
    .await;
    assert_eq!((s_full, s_slim), (StatusCode::OK, StatusCode::OK));
    let full_alts = full_res["alternatives"].as_array().unwrap();
    let slim_alts = slim_res["alternatives"].as_array().unwrap();
    assert_eq!(full_alts.len(), slim_alts.len());
    for (fa, sa) in full_alts.iter().zip(slim_alts) {
        assert!(sa.get("steps").is_none());
        assert!(sa.get("crossings").is_none());
        assert!(sa.get("summary").is_none());
        assert_eq!(sa["comparison"]["delta"], fa["comparison"]["delta"]);
        assert_eq!(sa["comparison"]["sharedDistance"], fa["comparison"]["sharedDistance"]);
        assert_eq!(sa["comparison"]["sharedShare"], fa["comparison"]["sharedShare"]);
    }

    // OpenAPI schema contract checks.
    let yaml_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.yaml");
    let yaml = std::fs::read_to_string(&yaml_path).expect("read docs/openapi.yaml");
    for needle in [
        "    AlternativesOptions:",
        "    AlternativeRouteResponse:",
        "items: { $ref: \"#/components/schemas/AlternativeRouteResponse\" }",
        "$ref: \"#/components/schemas/AlternativesOptions\"",
    ] {
        assert!(yaml.contains(needle), "docs/openapi.yaml missing `{needle}`");
    }
}
