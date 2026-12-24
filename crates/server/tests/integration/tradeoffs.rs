//! Integration tests for budget-constrained routing (`POST /v1/route` with
//! `budget`) and approximate Pareto trade-off sweeps (`POST /v1/tradeoffs`).

use crate::support::{Network, tower_grove as graph};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::car::CarWay;
use sidewinder_core::graph as gmod;
use sidewinder_core::kinds::{self, Climb, RoadClass};
use sidewinder_server::admission::{self, Keys, Refusal};
use sidewinder_server::clients::{self, Identity};
use sidewinder_server::gates::Capability;
use sidewinder_server::{App, router};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2640, 38.6095];
const B: [f64; 2] = [-90.2425, 38.6032];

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

fn assert_pareto_invariants(ans: &Value, max_options: usize, ceiling_extra: Option<f64>, max_duration: Option<f64>) {
    let baseline = &ans["baseline"];
    let base_dur = baseline["summary"]["duration"].as_f64().expect("baseline.summary.duration");
    let options = ans["options"].as_array().expect("options array");
    assert!(!options.is_empty(), "options must be non-empty: {ans}");
    assert!(options.len() <= max_options, "options len {} > maxOptions {max_options}", options.len());

    let mut prev: Option<(f64, f64)> = None;
    let base_coords = baseline["geometry"]["coordinates"].as_array().expect("baseline coords");
    for (i, opt) in options.iter().enumerate() {
        let dur = opt["summary"]["duration"].as_f64().expect("opt summary duration");
        let score = opt["objectiveScore"].as_f64().expect("opt objectiveScore");
        let extra = opt["extraDuration"].as_f64().expect("opt extraDuration");
        assert!((0.0..=100.0).contains(&score), "score out of range: {score}");
        assert!(
            ((dur - base_dur) - extra).abs() < 0.2,
            "extraDuration mismatch on opt {i}: {extra} vs {} - {}",
            dur,
            base_dur
        );
        if let Some(max_extra) = ceiling_extra {
            assert!(extra <= max_extra + 1e-6, "opt {i} exceeded maxExtraDuration: extra={extra} > {max_extra}");
        }
        if let Some(max_d) = max_duration {
            assert!(dur <= max_d + 1e-6, "opt {i} exceeded maxDuration: dur={dur} > {max_d}");
        }
        if let Some((pd, ps)) = prev {
            assert!(dur > pd, "frontier duration not strictly increasing at {i}: {pd} -> {dur}");
            assert!(score > ps, "frontier objectiveScore not strictly increasing at {i}: {ps} -> {score}");
        }
        prev = Some((dur, score));

        // Exact comparison delta reconciliation against summary.
        let cmp = &opt["comparison"];
        let delta = &cmp["delta"];
        let base_s = &baseline["summary"];
        let opt_s = &opt["summary"];
        let check_f = |field: &str, a: f64, b: f64| {
            let got = delta[field].as_f64().unwrap();
            assert!(((b - a) - got).abs() < 0.2, "opt {i} delta.{field}: got {got}, expected {}", b - a);
        };
        check_f("duration", base_s["duration"].as_f64().unwrap(), opt_s["duration"].as_f64().unwrap());
        check_f("distance", base_s["distance"].as_f64().unwrap(), opt_s["distance"].as_f64().unwrap());
        check_f("ascent", base_s["ascent"].as_f64().unwrap(), opt_s["ascent"].as_f64().unwrap());
        check_f(
            "busyMeters",
            base_s["traffic"]["busy"]["meters"].as_f64().unwrap(),
            opt_s["traffic"]["busy"]["meters"].as_f64().unwrap(),
        );
        check_f(
            "unprotectedBusyMeters",
            base_s["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap(),
            opt_s["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap(),
        );
        check_f(
            "parkMeters",
            base_s["parks"]["meters"].as_f64().unwrap(),
            opt_s["parks"]["meters"].as_f64().unwrap(),
        );
        assert_eq!(
            delta["turns"].as_i64().unwrap(),
            opt_s["turns"].as_i64().unwrap() - base_s["turns"].as_i64().unwrap(),
            "opt {i} delta.turns"
        );
        assert_eq!(
            delta["unsignalizedBusyCrossings"].as_i64().unwrap(),
            opt_s["crossings"]["busyUnsignalized"].as_i64().unwrap() - base_s["crossings"]["busyUnsignalized"].as_i64().unwrap(),
            "opt {i} delta.unsignalizedBusyCrossings"
        );

        // Pre-RDP divergence spans must lie strictly within simplified geometry bounds.
        let opt_coords = opt["geometry"]["coordinates"].as_array().expect("opt coords");
        for div in cmp["divergences"].as_array().expect("divergences") {
            let bspan = div["baselineSpan"].as_array().unwrap();
            let cspan = div["candidateSpan"].as_array().unwrap();
            let (b0, b1) = (bspan[0].as_u64().unwrap() as usize, bspan[1].as_u64().unwrap() as usize);
            let (c0, c1) = (cspan[0].as_u64().unwrap() as usize, cspan[1].as_u64().unwrap() as usize);
            assert!(
                b0 <= b1 && b1 < base_coords.len(),
                "baselineSpan out of bounds: [{b0}, {b1}] len={}",
                base_coords.len()
            );
            assert!(
                c0 <= c1 && c1 < opt_coords.len(),
                "candidateSpan out of bounds: [{c0}, {c1}] len={}",
                opt_coords.len()
            );
        }
    }
}

#[tokio::test]
async fn tradeoffs_monotone_and_non_dominated_across_all_modes_and_objectives_on_fixture() {
    let app = Arc::new(App::new(graph()));
    for (mode, objective) in [
        ("bike", "comfort"),
        ("bike", "scenic"),
        ("bike", "flat"),
        ("walk", "comfort"),
        ("walk", "scenic"),
        ("walk", "flat"),
        ("car", "no-highways"),
        ("car", "fewer-turns"),
        ("car", "flat"),
    ] {
        let (status, ans) = post_json(
            &app,
            "/v1/tradeoffs",
            json!({
                "waypoints": [A, B],
                "mode": mode,
                "optimize": objective,
                "maxExtraDuration": 600,
                "maxOptions": 5
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode}/{objective}: {ans}");
        assert_eq!(ans["optimize"], objective);
        assert_eq!(ans["relativeTo"], if mode == "car" { "fastest" } else { "direct" });
        assert!(ans["meta"]["work"].as_u64().unwrap() > 0);
        assert!(ans["attribution"].is_array());
        assert_pareto_invariants(&ans, 5, Some(600.0), None);
    }

    // Also verify bike/comfort finds >= 2 distinct options on Tower Grove between A and B.
    let (status, bike_comfort) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600,
            "maxOptions": 5
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        bike_comfort["options"].as_array().unwrap().len() >= 2,
        "expected multiple comfort trade-off options on Tower Grove: {bike_comfort}"
    );
}

/// Appends a 200-edge western tail so `Snapper`'s `MIN_NETWORK_EDGES` island filter
/// treats the synthetic network as a connected street graph for bike and walk modes.
fn attach_network_tail(net: &mut Network, anchor: u32) {
    let mut prev = anchor;
    for k in 0..200 {
        let mut pt = net.nodes[anchor as usize];
        pt[0] -= (k + 1) * 100;
        let next = net.nodes.len() as u32;
        net.nodes.push(pt);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
}

#[tokio::test]
async fn synthetic_graphs_exercise_every_objective_tradeoff_curve() {
    // 1. Car no-highways: fast motorway (100 km/h, 1100 m -> ~40 s) vs slower residential bypass (35 km/h, 1550 m -> ~160 s).
    {
        let nodes = [[0, 0], [50_000, 0], [50_000, 60_000], [100_000, 0]];
        let mut net = Network::new(&nodes);
        for &(a, b) in &[(0, 1), (1, 3)] {
            net.edge(a, b).way.road_class = RoadClass::Motorway as u8;
        }
        for &(a, b) in &[(0, 2), (2, 3)] {
            net.edge(a, b).way.road_class = RoadClass::Residential as u8;
        }
        let mut g = net.build();
        g.car_ways = Box::leak(
            vec![
                CarWay {
                    fwd: 100,
                    bwd: 100,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 100,
                    bwd: 100,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 35,
                    bwd: 35,
                    flags: 0,
                    _pad: 0,
                },
                CarWay {
                    fwd: 35,
                    bwd: 35,
                    flags: 0,
                    _pad: 0,
                },
            ]
            .into_boxed_slice(),
        );
        let app = Arc::new(App::new(Box::leak(Box::new(g))));
        let (status, ans) = post_json(
            &app,
            "/v1/tradeoffs",
            json!({
                "waypoints": [[0.0, 0.0], [0.01, 0.0]],
                "mode": "car",
                "optimize": "no-highways",
                "maxExtraDuration": 300
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ans}");
        assert_pareto_invariants(&ans, 5, Some(300.0), None);
        let opts = ans["options"].as_array().unwrap();
        assert_eq!(opts.len(), 2, "expected motorway + non-highway bypass: {ans}");
        assert!(opts[0]["metrics"]["motorwayMeters"].as_f64().unwrap() > 900.0);
        assert_eq!(opts[1]["metrics"]["motorwayMeters"].as_f64().unwrap(), 0.0);
    }

    // 2. Car fewer-turns: fast zig-zag with 2 turns vs slightly slower straight road with 0 turns.
    {
        // Straight: 0 -> 5 (1112 m @ 36 km/h = 111 s, 0 turns)
        // Zig-zag:  0 -> 1 -> 2 -> 3 -> 5 (faster 80 km/h, ~60 s, 2+ turns at junctions with stubs)
        let nodes = [
            [0, 0],
            [30_000, 0],
            [30_000, 15_000],
            [70_000, 15_000],
            [70_000, 0],
            [100_000, 0],
            [30_000, -15_000],
            [70_000, 30_000],
        ];
        let mut net = Network::new(&nodes);
        // Edge 0: straight 0 -> 5 (35 km/h)
        net.edge(0, 5);
        // Zig-zag: 0->1->2->3->4->5 (90 km/h)
        net.edge(0, 1);
        net.edge(1, 2);
        net.edge(2, 3);
        net.edge(3, 4);
        net.edge(4, 5);
        // Junction stubs so turn instructions emit real 90-deg turns at nodes 1, 3.
        net.edge(1, 6);
        net.edge(3, 7);
        let mut g = net.build();
        let mut cw = vec![
            CarWay {
                fwd: 90,
                bwd: 90,
                flags: 0,
                _pad: 0
            };
            8
        ];
        cw[0] = CarWay {
            fwd: 35,
            bwd: 35,
            flags: 0,
            _pad: 0,
        };
        g.car_ways = Box::leak(cw.into_boxed_slice());
        let app = Arc::new(App::new(Box::leak(Box::new(g))));
        let (status, ans) = post_json(
            &app,
            "/v1/tradeoffs",
            json!({
                "waypoints": [[0.0, 0.0], [0.01, 0.0]],
                "mode": "car",
                "optimize": "fewer-turns",
                "maxExtraDuration": 300
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ans}");
        assert_pareto_invariants(&ans, 5, Some(300.0), None);
        let opts = ans["options"].as_array().unwrap();
        assert_eq!(opts.len(), 2, "expected zig-zag + straight bypass: {ans}");
        assert!(opts[0]["metrics"]["turns"].as_u64().unwrap() > opts[1]["metrics"]["turns"].as_u64().unwrap());
    }

    // 3. Bike/walk/car flat on a hilly graph (50 m hill on short route vs 0 m climb bypass).
    {
        let nodes = [[0, 0], [50_000, 0], [50_000, 60_000], [100_000, 0]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).climb = Climb {
            up: 50.0,
            down: 0.0,
            avg_slope: 9.0,
            max_up_fwd: 9.0,
            max_up_bwd: 0.0,
        };
        net.edge(1, 3).climb = Climb {
            up: 0.0,
            down: 50.0,
            avg_slope: -9.0,
            max_up_fwd: 0.0,
            max_up_bwd: 9.0,
        };
        net.edge(0, 2);
        net.edge(2, 3);
        attach_network_tail(&mut net, 0);
        let n_edges = net.streets.len();
        let mut g = net.build();
        g.car_ways = Box::leak(
            vec![
                CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: 0,
                    _pad: 0
                };
                n_edges
            ]
            .into_boxed_slice(),
        );
        let mut ele = vec![1000i16; g.geom.len()];
        ele[1] = 1500;
        ele[2] = 1500;
        g.geom_ele = Box::leak(ele.into_boxed_slice());
        let app = Arc::new(App::new(Box::leak(Box::new(g))));
        for mode in ["bike", "walk", "car"] {
            let (status, ans) = post_json(
                &app,
                "/v1/tradeoffs",
                json!({
                    "waypoints": [[0.0, 0.0], [0.01, 0.0]],
                    "mode": mode,
                    "optimize": "flat",
                    "maxExtraDuration": 1200
                }),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{mode}: {ans}");
            assert_pareto_invariants(&ans, 5, Some(1200.0), None);
            let opts = ans["options"].as_array().unwrap();
            assert_eq!(opts.len(), 2, "{mode} expected hilly + flat bypass: {ans}");
            assert!(opts[0]["metrics"]["ascentMeters"].as_f64().unwrap() >= 45.0);
            assert!(opts[1]["metrics"]["ascentMeters"].as_f64().unwrap() < 1.0);
        }
    }

    // 4. Bike/walk scenic: direct street vs longer park path.
    {
        let nodes = [[0, 0], [50_000, 0], [50_000, 110_000], [100_000, 0]];
        let mut net = Network::new(&nodes);
        for &(a, b) in &[(0, 1), (1, 3)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = kinds::BUSY;
        }
        for &(a, b) in &[(0, 2), (2, 3)] {
            let e = net.edge(a, b);
            e.way.road_class = RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.area = gmod::AREA_PARK;
        }
        attach_network_tail(&mut net, 0);
        let app = Arc::new(App::new(Box::leak(Box::new(net.build()))));
        for mode in ["bike", "walk"] {
            let (status, ans) = post_json(
                &app,
                "/v1/tradeoffs",
                json!({
                    "waypoints": [[0.0, 0.0], [0.01, 0.0]],
                    "mode": mode,
                    "optimize": "scenic",
                    "maxExtraDuration": 1800
                }),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{mode}: {ans}");
            assert_pareto_invariants(&ans, 5, Some(1800.0), None);
            let opts = ans["options"].as_array().unwrap();
            assert_eq!(opts.len(), 2, "{mode} expected street + park bypass: {ans}");
            assert!(opts[1]["metrics"]["scenicShare"].as_f64().unwrap() > opts[0]["metrics"]["scenicShare"].as_f64().unwrap());
        }
    }
}

#[tokio::test]
async fn route_budget_enforces_extra_and_max_duration_and_returns_baseline_comparison() {
    let app = Arc::new(App::new(graph()));

    // First get baseline direct duration.
    let (status, base) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "direct"}), None).await;
    assert_eq!(status, StatusCode::OK, "{base}");
    let base_dur = base["summary"]["duration"].as_f64().unwrap();

    // 1. Tight extraDuration = 0 returns baseline with extraDuration == 0.0.
    let (status, zero) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"relativeTo": "direct", "extraDuration": 0}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{zero}");
    assert_eq!(zero["budget"]["extraDuration"].as_f64().unwrap(), 0.0);
    assert_eq!(zero["budget"]["optimize"], "comfort");
    assert_eq!(zero["budget"]["relativeTo"], "direct");
    assert!(zero["baselineComparison"].is_object());
    assert_eq!(zero["baselineComparison"]["delta"]["duration"].as_f64().unwrap(), 0.0);

    // 2. Generous extraDuration = 300 stays strictly within budget and improves comfort score.
    let (status, budgeted) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"relativeTo": "direct", "extraDuration": 300}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{budgeted}");
    let got_dur = budgeted["summary"]["duration"].as_f64().unwrap();
    let extra = budgeted["budget"]["extraDuration"].as_f64().unwrap();
    assert!(got_dur <= base_dur + 300.0 + 1e-6, "got_dur={got_dur} > {}", base_dur + 300.0);
    assert!(extra <= 300.0 + 1e-6, "extra={extra} > 300");
    assert!(
        budgeted["budget"]["objectiveScore"].as_f64().unwrap() >= budgeted["budget"]["baselineObjectiveScore"].as_f64().unwrap(),
        "budgeted score must be >= baseline score: {}",
        budgeted["budget"]
    );
    let cmp_dur = budgeted["baselineComparison"]["delta"]["duration"].as_f64().unwrap();
    assert!((cmp_dur - extra).abs() < 0.2, "comparison delta {cmp_dur} != budget.extraDuration {extra}");

    // 3. `compareBaseline: false` omits `baselineComparison`.
    let (status, no_cmp) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"extraDuration": 300, "compareBaseline": false}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{no_cmp}");
    assert!(no_cmp.get("baselineComparison").is_none());
    assert!(no_cmp["budget"].is_object());

    // 4. Absolute maxDuration that is impossible -> 422 no_route.
    let (status, impossible) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"maxDuration": 5}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{impossible}");
    assert_eq!(impossible["code"], "no_route");

    // 5. Same impossible maxDuration on `/v1/tradeoffs` -> 422 no_route.
    let (status, impossible_t) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxDuration": 5
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{impossible_t}");
    assert_eq!(impossible_t["code"], "no_route");

    // 6. Feasible absolute maxDuration caps the returned route strictly.
    let cap = (base_dur + 30.0).round();
    let (status, capped) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"maxDuration": cap}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capped}");
    assert!(capped["summary"]["duration"].as_f64().unwrap() <= cap + 1e-6);
}

#[tokio::test]
async fn slim_tradeoffs_still_pin_divergence_spans_prior_to_rdp() {
    let app = Arc::new(App::new(graph()));
    let (status, slim) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600,
            "steps": false,
            "classes": false,
            "infra": false,
            "crossings": false
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{slim}");
    assert_pareto_invariants(&slim, 5, Some(600.0), None);
    for opt in slim["options"].as_array().unwrap() {
        assert!(opt.get("steps").is_none());
        assert!(opt.get("classes").is_none());
        assert!(opt.get("infra").is_none());
        assert!(opt.get("crossings").is_none());
        assert!(opt["summary"].is_object());
    }
}

#[tokio::test]
async fn tradeoffs_respect_hard_avoid_polygons_and_waypoint_headings() {
    let app = Arc::new(App::new(graph()));
    // First get baseline route midpoint to block with a hard polygon avoid.
    let (status, base) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "direct"}), None).await;
    assert_eq!(status, StatusCode::OK);
    let coords = base["geometry"]["coordinates"].as_array().unwrap();
    let mid = &coords[coords.len() / 2];
    let (mx, my) = (mid[0].as_f64().unwrap(), mid[1].as_f64().unwrap());
    let d = 0.0004;
    let poly = json!([[mx - d, my - d], [mx + d, my - d], [mx + d, my + d], [mx - d, my + d]]);

    let (status, ans) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [
                {"point": A, "heading": 90.0, "headingTolerance": 90.0},
                B
            ],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600,
            "avoid": [{"id": "block-mid", "polygon": poly, "hard": true}]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ans}");
    assert_pareto_invariants(&ans, 5, Some(600.0), None);
    // Hard avoid must never be used on baseline OR any Pareto option!
    assert_eq!(ans["baseline"]["avoid"]["used"], json!([]));
    for opt in ans["options"].as_array().unwrap() {
        assert_eq!(opt["avoid"]["used"], json!([]));
    }
}

struct DrivingOfferedGate(Arc<clients::ClientKeys>);
impl Keys for DrivingOfferedGate {
    fn open(&self) -> bool {
        self.0.open()
    }
    fn identify(&self, presented: &admission::Presented<'_>) -> admission::Who {
        self.0.identify(presented)
    }
    fn reload(&self, usage: &sidewinder_server::usage::Meter) {
        self.0.reload(usage);
    }
    fn offers(&self, capability: Capability) -> bool {
        capability == Capability::DRIVING
    }
    fn refuse(&self, who: &Identity, uses: &[Capability]) -> Option<Refusal> {
        if !who.drives && uses.contains(&Capability::DRIVING) {
            return Some(Refusal {
                capability: Capability::DRIVING,
                name: "driving".into(),
            });
        }
        None
    }
}

#[tokio::test]
async fn tradeoffs_and_route_budget_enforce_driving_gate() {
    // 1. Store key without driving (when driving isn't offered) -> 400.
    let tmp = std::env::temp_dir().join(format!("sidewinder-tradeoffs-gate-{}.json", std::process::id()));
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("int", clients::hash("int-key")).unwrap();
    store.write(&tmp).unwrap();
    let keyed = Arc::new(App::new(graph()).with_clients(tmp.clone()).unwrap());
    let _ = std::fs::remove_file(&tmp);

    let car_tradeoffs = json!({"waypoints": [A, B], "mode": "car", "optimize": "no-highways"});
    let car_budget = json!({"waypoints": [A, B], "mode": "car", "optimize": "no-highways", "budget": {"extraDuration": 300}});

    for (path, req) in [("/v1/tradeoffs", &car_tradeoffs), ("/v1/route", &car_budget)] {
        let (status, err) = post_json(&keyed, path, req.clone(), Some("pub-key")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {err}");
        let (status, ok) = post_json(&keyed, path, req.clone(), Some("int-key")).await;
        assert_eq!(status, StatusCode::OK, "{path}: {ok}");
    }

    // 2. Plan offering driving -> 403 not_in_plan with feature: "driving" for non-driving key.
    let gated = Arc::new(App::new(graph()).with_key_source(Arc::new(DrivingOfferedGate(keyed.client_keys().clone()))));
    for (path, req) in [("/v1/tradeoffs", &car_tradeoffs), ("/v1/route", &car_budget)] {
        let (status, err) = post_json(&gated, path, req.clone(), Some("pub-key")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {err}");
        assert_eq!(err["code"], "not_in_plan");
        assert_eq!(err["feature"], "driving");
        let (status, ok) = post_json(&gated, path, req.clone(), Some("int-key")).await;
        assert_eq!(status, StatusCode::OK, "{path}: {ok}");
    }
}

#[tokio::test]
async fn strict_validation_rejects_invalid_modes_unknown_fields_and_explicit_nulls() {
    let app = Arc::new(App::new(graph()));

    let bad_tradeoffs = [
        // Missing optimize
        json!({"waypoints": [A, B]}),
        // Cross-mode optimize mismatches
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "no-highways"}),
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "fewer-turns"}),
        json!({"waypoints": [A, B], "mode": "walk", "optimize": "no-highways"}),
        json!({"waypoints": [A, B], "mode": "walk", "optimize": "fewer-turns"}),
        json!({"waypoints": [A, B], "mode": "car", "optimize": "comfort"}),
        json!({"waypoints": [A, B], "mode": "car", "optimize": "scenic"}),
        // Cross-mode relativeTo mismatches
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "comfort", "relativeTo": "fastest"}),
        json!({"waypoints": [A, B], "mode": "car", "optimize": "flat", "relativeTo": "direct"}),
        // Unknown fields
        json!({"waypoints": [A, B], "optimize": "comfort", "profile": "direct"}),
        json!({"waypoints": [A, B], "optimize": "comfort", "preferences": {"parks": 2}}),
        json!({"waypoints": [A, B], "optimize": "comfort", "unknownField": 123}),
        // Explicit nulls
        json!({"waypoints": [A, B], "mode": null, "optimize": "comfort"}),
        json!({"waypoints": [A, B], "optimize": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "relativeTo": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxExtraDuration": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxDuration": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxOptions": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "modifiers": null}),
        json!({"waypoints": [A, B], "optimize": "comfort", "sides": null}),
        // Out of range
        json!({"waypoints": [A, B], "optimize": "comfort", "maxOptions": 1}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxOptions": 7}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxExtraDuration": -10}),
        json!({"waypoints": [A, B], "optimize": "comfort", "maxDuration": 0}),
        // Sides on bike
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "comfort", "sides": true}),
    ];
    for body in bad_tradeoffs {
        let (status, err) = post_json(&app, "/v1/tradeoffs", body.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {body}, got {status}: {err}");
        assert_eq!(err["code"], "bad_request");
    }

    // Check non-misleading error hints on /v1/tradeoffs (must not suggest `preferences`).
    let (status, num_steps) = post_json(&app, "/v1/tradeoffs", json!({"waypoints": [A, B], "optimize": "comfort", "steps": 2}), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{num_steps}");
    assert!(
        !num_steps["message"].as_str().unwrap().contains("preferences"),
        "tradeoffs must not suggest preferences: {num_steps}"
    );
    let (status, bare_pref) = post_json(&app, "/v1/tradeoffs", json!({"waypoints": [A, B], "optimize": "comfort", "parks": 2}), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bare_pref}");
    assert!(
        !bare_pref["message"].as_str().unwrap().contains("preferences"),
        "tradeoffs must not suggest preferences: {bare_pref}"
    );

    let bad_route_budget = [
        // optimize without budget
        json!({"waypoints": [A, B], "optimize": "comfort"}),
        // empty budget
        json!({"waypoints": [A, B], "budget": {}}),
        // explicit profile alongside budget
        json!({"waypoints": [A, B], "profile": "direct", "optimize": "comfort", "budget": {"extraDuration": 300}}),
        json!({"waypoints": [A, B], "profile": "safer", "budget": {"extraDuration": 300}}),
        // cross-mode optimize
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "no-highways", "budget": {"extraDuration": 300}}),
        json!({"waypoints": [A, B], "mode": "car", "optimize": "comfort", "budget": {"extraDuration": 300}}),
        // cross-mode relativeTo
        json!({"waypoints": [A, B], "mode": "bike", "optimize": "comfort", "budget": {"relativeTo": "fastest", "extraDuration": 300}}),
        // explicit nulls
        json!({"waypoints": [A, B], "optimize": null, "budget": {"extraDuration": 300}}),
        json!({"waypoints": [A, B], "budget": null}),
        json!({"waypoints": [A, B], "budget": {"relativeTo": null, "extraDuration": 300}}),
        json!({"waypoints": [A, B], "budget": {"extraDuration": null}}),
        json!({"waypoints": [A, B], "budget": {"maxDuration": null}}),
        json!({"waypoints": [A, B], "budget": {"extraDuration": 300, "compareBaseline": null}}),
        // unknown field inside budget
        json!({"waypoints": [A, B], "budget": {"extraDuration": 300, "bogus": true}}),
        // out of range
        json!({"waypoints": [A, B], "budget": {"extraDuration": -1}}),
        json!({"waypoints": [A, B], "budget": {"maxDuration": 0}}),
        // incompatible combinations
        json!({"waypoints": [A, B], "preferences": {"parks": 2}, "optimize": "comfort", "budget": {"extraDuration": 300}}),
        json!({"waypoints": [A, B], "character": {"street_art": 2}, "optimize": "comfort", "budget": {"extraDuration": 300}}),
        json!({"waypoints": [A, B], "passPlaces": {}, "budget": {"extraDuration": 300}}),
    ];
    for body in bad_route_budget {
        let (status, err) = post_json(&app, "/v1/route", body.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {body}, got {status}: {err}");
        assert_eq!(err["code"], "bad_request");
    }
}

#[test]
fn openapi_declares_tradeoffs_and_route_budget_schemas() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.yaml");
    let yaml = std::fs::read_to_string(&path).expect("read docs/openapi.yaml");
    for needle in [
        "  /v1/tradeoffs:",
        "    TradeoffObjective:",
        "    BudgetRequest:",
        "    BudgetMeta:",
        "    ObjectiveMetrics:",
        "    TradeoffsRequest:",
        "    TradeoffOption:",
        "    TradeoffsResponse:",
        "baselineComparison:",
    ] {
        assert!(yaml.contains(needle), "docs/openapi.yaml missing `{needle}`");
    }
}

#[tokio::test]
async fn tradeoffs_and_budget_support_refs_hoisting_meta_ms_and_credits() {
    use sidewinder_server::family::{Capability, LookedUp, Lookup, Named, Problem, RefSource};

    struct TestRefSource;
    impl RefSource for TestRefSource {
        fn uses(&self, _id: &str) -> Option<Capability> {
            None
        }
        fn look_up(&self, ids: &[&str]) -> Result<LookedUp, Problem> {
            let mut meta = serde_json::Map::new();
            meta.insert("refSourceMeta".into(), json!([{"builtAt": "2026-12-01T00:00:00Z"}]));
            Ok(LookedUp {
                found: ids
                    .iter()
                    .map(|&id| match id {
                        "park-stop" => Lookup::Found(Named {
                            kind: "place".into(),
                            name: "Park Pavilion".into(),
                            label: "Park Pavilion, St. Louis".into(),
                            point: [-90.25291, 38.60585],
                            street: None,
                        }),
                        _ => Lookup::Unknown,
                    })
                    .collect(),
                meta,
                credits: vec![json!({"source": "test-geocoder", "credit": "Test Geocoder", "licence": "CC0-1.0"})],
            })
        }
    }

    let app = Arc::new(App::new(graph()).with_ref_source(Arc::new(TestRefSource)));

    // 1. /v1/tradeoffs with ref stop: hoisted refs, meta, meta.ms, and attribution credits.
    let (status, ans) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, {"ref": "park-stop"}],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ans}");
    assert!(ans["baseline"].get("meta").is_none());
    assert!(ans["baseline"].get("attribution").is_none());
    assert!(ans["meta"]["refSourceMeta"].is_array(), "missing ref meta: {}", ans["meta"]);
    assert!(ans["meta"]["ms"].as_f64().unwrap() >= 0.0);
    assert!(
        ans["attribution"].as_array().unwrap().iter().any(|c| c["source"] == "test-geocoder"),
        "missing ref credit: {}",
        ans["attribution"]
    );
    assert_eq!(ans["refs"].as_array().unwrap().len(), 1);
    assert_eq!(ans["refs"], ans["baseline"]["refs"]);
    for opt in ans["options"].as_array().unwrap() {
        assert!(opt.get("meta").is_none());
        assert!(opt.get("attribution").is_none());
        assert_eq!(opt["refs"], ans["refs"]);
    }

    // 2. Budgeted /v1/route with ref stop.
    let (status, br) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, {"ref": "park-stop"}],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"extraDuration": 300}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{br}");
    assert_eq!(br["refs"].as_array().unwrap().len(), 1);
    assert!(br["meta"]["refSourceMeta"].is_array());
    assert!(br["meta"]["ms"].as_f64().unwrap() >= 0.0);
    assert!(br["attribution"].as_array().unwrap().iter().any(|c| c["source"] == "test-geocoder"));
}

#[tokio::test]
async fn tradeoffs_and_budget_support_polyline_park_names_ramp_crossings_explain_and_cues() {
    let app = Arc::new(App::new(graph()));

    // Polyline & polyline6 geometry formats.
    for geom in ["polyline", "polyline6"] {
        let (status, ans) = post_json(
            &app,
            "/v1/tradeoffs",
            json!({
                "waypoints": [A, B],
                "mode": "bike",
                "optimize": "comfort",
                "geometry": geom,
                "maxExtraDuration": 600
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{geom}: {ans}");
        assert!(ans["baseline"]["geometry"].is_string(), "{geom} baseline geometry must be string");
        for opt in ans["options"].as_array().unwrap() {
            assert!(opt["geometry"].is_string(), "{geom} option geometry must be string");
        }
    }

    // parkNames: true, rampCrossings: true, explain: true, cues: ["ordinal", "landmark"].
    let (status, rich) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "parkNames": true,
            "rampCrossings": true,
            "explain": true,
            "cues": ["ordinal", "landmark"],
            "maxExtraDuration": 600
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rich}");
    assert_pareto_invariants(&rich, 5, Some(600.0), None);
    assert!(rich["baseline"]["explanation"].is_object());
    assert!(rich["baseline"]["parks"].is_array());
    for (i, opt) in rich["options"].as_array().unwrap().iter().enumerate() {
        assert!(opt["explanation"].is_object(), "opt {i} missing explanation");
        assert!(opt["parks"].is_array(), "opt {i} missing parks");
        // Crossings in `metrics` MUST reconcile exactly with `summary.crossings` even with `rampCrossings: true`.
        let sc = &opt["summary"]["crossings"];
        let om = &opt["metrics"];
        assert_eq!(om["unsignalizedBusyCrossings"], sc["busyUnsignalized"], "opt {i} busyUnsignalized mismatch");
        assert_eq!(
            om["unsignalizedModerateCrossings"], sc["moderateUnsignalized"],
            "opt {i} moderateUnsignalized mismatch"
        );
        assert_eq!(om["signalizedBusyCrossings"], sc["busySignalized"], "opt {i} busySignalized mismatch");
    }

    // Same rich flags on budgeted /v1/route.
    let (status, rich_route) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"extraDuration": 300},
            "parkNames": true,
            "rampCrossings": true,
            "explain": true,
            "cues": ["ordinal", "landmark"]
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rich_route}");
    assert!(rich_route["explanation"].is_object());
    assert!(rich_route["parks"].is_array());
    assert_eq!(
        rich_route["budget"]["metrics"]["unsignalizedBusyCrossings"],
        rich_route["summary"]["crossings"]["busyUnsignalized"]
    );
    assert_eq!(
        rich_route["budget"]["metrics"]["signalizedBusyCrossings"],
        rich_route["summary"]["crossings"]["busySignalized"]
    );
}

#[tokio::test]
async fn tradeoffs_and_budget_support_multileg_pass_by_and_zero_distance_trips() {
    let app = Arc::new(App::new(graph()));
    let mid = [-90.2535, 38.6062];

    // 1. Multi-leg (3 stops).
    let (status, multi) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, mid, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{multi}");
    assert_pareto_invariants(&multi, 5, Some(600.0), None);

    // 2. Pass-by waypoint (`pass: true`).
    let (status, passed) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, {"point": mid, "pass": true, "id": "via-mid"}, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 600
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{passed}");
    assert_pareto_invariants(&passed, 5, Some(600.0), None);
    assert!(passed["baseline"]["passes"].is_array());
    for opt in passed["options"].as_array().unwrap() {
        assert!(opt["passes"].is_array());
    }

    // 3. Zero-distance trip (`[A, A]`) on both /v1/tradeoffs and budgeted /v1/route.
    let (status, zero_t) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, A],
            "mode": "bike",
            "optimize": "comfort"
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{zero_t}");
    assert_eq!(zero_t["options"].as_array().unwrap().len(), 1);
    assert_eq!(zero_t["options"][0]["distance"].as_i64().unwrap(), 0);
    assert_eq!(zero_t["options"][0]["extraDuration"].as_f64().unwrap(), 0.0);

    let (status, zero_r) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, A],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"extraDuration": 60}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{zero_r}");
    assert_eq!(zero_r["distance"].as_i64().unwrap(), 0);
    assert_eq!(zero_r["budget"]["extraDuration"].as_f64().unwrap(), 0.0);
}

#[tokio::test]
async fn non_default_relative_to_and_max_duration_tighter_than_baseline_fallback() {
    let app = Arc::new(App::new(graph()));

    for (mode, relative_to, optimize) in [
        ("bike", "safer", "comfort"),
        ("bike", "explore", "scenic"),
        ("bike", "scofflaw", "comfort"),
        ("walk", "chill", "comfort"),
        ("walk", "explore", "scenic"),
        ("car", "no-highways", "no-highways"),
        ("car", "fewer-turns", "fewer-turns"),
    ] {
        let (status, ans) = post_json(
            &app,
            "/v1/tradeoffs",
            json!({
                "waypoints": [A, B],
                "mode": mode,
                "relativeTo": relative_to,
                "optimize": optimize,
                "maxExtraDuration": 600
            }),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode}/{relative_to}/{optimize}: {ans}");
        assert_eq!(ans["relativeTo"], relative_to);
        assert_eq!(ans["baseline"]["profile"]["start"], relative_to);
        assert_pareto_invariants(&ans, 5, Some(600.0), None);
        // No returned option may have a strictly worse objective score than baseline when baseline fits.
        let base_dur = ans["baseline"]["summary"]["duration"].as_f64().unwrap();
        let opts = ans["options"].as_array().unwrap();
        for opt in opts {
            if opt["summary"]["duration"].as_f64().unwrap() < base_dur {
                // Only allowed if it dominates baseline (better/equal objective in less time).
                assert!(opt["extraDuration"].as_f64().unwrap() < 0.0);
            }
        }
    }

    // Construct a synthetic bike graph where `safer` (~1.7x quiet bypass, within safer's
    // 2.0x detour_cap) exceeds `maxDuration`, while `direct` (short busy street) fits inside
    // `maxDuration`: fallback MUST succeed!
    let nodes = [[0, 0], [50_000, 0], [50_000, 70_000], [100_000, 0]];
    let mut net = Network::new(&nodes);
    for &(a, b) in &[(0, 1), (1, 3)] {
        let e = net.edge(a, b);
        e.way.road_class = RoadClass::Secondary as u8;
        e.way.level = kinds::BUSY;
        e.way.infra = kinds::INFRA_NONE;
        e.way.maxspeed_fwd = 70.0;
        e.way.maxspeed_bwd = 70.0;
    }
    for &(a, b) in &[(0, 2), (2, 3)] {
        let e = net.edge(a, b);
        e.way.road_class = RoadClass::Cycleway as u8;
        e.way.level = kinds::QUIET;
        e.way.infra = kinds::INFRA_PATH;
    }
    attach_network_tail(&mut net, 0);
    let synth = Arc::new(App::new(Box::leak(Box::new(net.build()))));

    let (_, direct_r) = post_json(
        &synth,
        "/v1/route",
        json!({"waypoints": [[0.0, 0.0], [0.01, 0.0]], "mode": "bike", "profile": "direct"}),
        None,
    )
    .await;
    let (_, safer_r) = post_json(
        &synth,
        "/v1/route",
        json!({"waypoints": [[0.0, 0.0], [0.01, 0.0]], "mode": "bike", "profile": "safer"}),
        None,
    )
    .await;
    let direct_dur = direct_r["summary"]["duration"].as_f64().unwrap();
    let safer_dur = safer_r["summary"]["duration"].as_f64().unwrap();
    assert!(safer_dur > direct_dur + 50.0, "expected safer ({safer_dur}) >> direct ({direct_dur})");

    let mid_cap = ((direct_dur + safer_dur) * 0.5).floor();
    let (status, fallback) = post_json(
        &synth,
        "/v1/route",
        json!({
            "waypoints": [[0.0, 0.0], [0.01, 0.0]],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"relativeTo": "safer", "maxDuration": mid_cap}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "expected fastest fallback within maxDuration={mid_cap}: {fallback}");
    assert!(
        fallback["summary"]["duration"].as_f64().unwrap() <= mid_cap + 1e-9,
        "fallback exceeded maxDuration={mid_cap}: {}",
        fallback["summary"]["duration"]
    );
    assert!(
        fallback["budget"]["budgetDuration"].as_f64().unwrap() <= mid_cap + 1e-9,
        "budgetDuration exceeded maxDuration={mid_cap}: {}",
        fallback["budget"]
    );
}

#[tokio::test]
async fn fractional_non_tenth_budgets_are_never_exceeded_by_rounding() {
    let app = Arc::new(App::new(graph()));
    let (_, base) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "direct"}), None).await;
    let base_dur = base["summary"]["duration"].as_f64().unwrap();

    // Fractional extraDuration = 30.06 on /v1/route and /v1/tradeoffs.
    let (status, r_extra) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"extraDuration": 30.06}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{r_extra}");
    assert!(
        r_extra["budget"]["extraDuration"].as_f64().unwrap() <= 30.06 + 1e-9,
        "extraDuration exceeded 30.06: {}",
        r_extra["budget"]
    );
    assert!(
        r_extra["budget"]["budgetDuration"].as_f64().unwrap() <= base_dur + 30.06 + 1e-9,
        "budgetDuration exceeded base + 30.06: {}",
        r_extra["budget"]
    );

    let (status, t_extra) = post_json(
        &app,
        "/v1/tradeoffs",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "maxExtraDuration": 30.06
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{t_extra}");
    assert_pareto_invariants(&t_extra, 5, Some(30.06), None);

    // Fractional maxDuration = base_dur + 10.06 (or >= 130.06).
    let frac_max = (base_dur + 10.06).max(130.06);
    let (status, r_max) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "optimize": "comfort",
            "budget": {"maxDuration": frac_max}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{r_max}");
    assert!(r_max["summary"]["duration"].as_f64().unwrap() <= frac_max + 1e-9);
    assert!(r_max["budget"]["budgetDuration"].as_f64().unwrap() <= frac_max + 1e-9);
}

#[tokio::test]
async fn tradeoffs_and_route_budget_enforce_modifiers_pass_by_and_long_trips_gates() {
    struct FeatureGate {
        inner: Arc<clients::ClientKeys>,
        denied: Capability,
    }
    impl Keys for FeatureGate {
        fn open(&self) -> bool {
            self.inner.open()
        }
        fn identify(&self, presented: &admission::Presented<'_>) -> admission::Who {
            self.inner.identify(presented)
        }
        fn reload(&self, usage: &sidewinder_server::usage::Meter) {
            self.inner.reload(usage);
        }
        fn offers(&self, capability: Capability) -> bool {
            capability == self.denied
        }
        fn refuse(&self, _who: &Identity, uses: &[Capability]) -> Option<Refusal> {
            uses.contains(&self.denied).then(|| Refusal {
                capability: self.denied,
                name: self.denied.0.into(),
            })
        }
    }

    let tmp = std::env::temp_dir().join(format!("sidewinder-tradeoffs-caps-{}.json", std::process::id()));
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.write(&tmp).unwrap();
    let base_app = App::new(graph()).with_clients(tmp.clone()).unwrap();
    let keys = base_app.client_keys().clone();
    let _ = std::fs::remove_file(&tmp);

    // 1. MODIFIERS gate
    let mod_app = Arc::new(App::new(graph()).with_key_source(Arc::new(FeatureGate {
        inner: keys.clone(),
        denied: Capability::MODIFIERS,
    })));
    for (path, req) in [
        (
            "/v1/tradeoffs",
            json!({"waypoints": [A, B], "mode": "bike", "optimize": "comfort", "modifiers": {"cargo": true}}),
        ),
        (
            "/v1/route",
            json!({"waypoints": [A, B], "mode": "bike", "optimize": "comfort", "modifiers": {"cargo": true}, "budget": {"extraDuration": 300}}),
        ),
    ] {
        let (status, err) = post_json(&mod_app, path, req, Some("pub-key")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {err}");
        assert_eq!(err["code"], "not_in_plan");
        assert_eq!(err["feature"], "modifiers");
    }

    // 2. PASS_BY gate
    let pass_app = Arc::new(App::new(graph()).with_key_source(Arc::new(FeatureGate {
        inner: keys.clone(),
        denied: Capability::PASS_BY,
    })));
    let mid = [-90.2535, 38.6062];
    for (path, req) in [
        (
            "/v1/tradeoffs",
            json!({"waypoints": [A, {"point": mid, "pass": true}, B], "mode": "bike", "optimize": "comfort"}),
        ),
        (
            "/v1/route",
            json!({"waypoints": [A, {"point": mid, "pass": true}, B], "mode": "bike", "optimize": "comfort", "budget": {"extraDuration": 300}}),
        ),
    ] {
        let (status, err) = post_json(&pass_app, path, req, Some("pub-key")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {err}");
        assert_eq!(err["code"], "not_in_plan");
        assert_eq!(err["feature"], "pass_by");
    }

    // 3. LONG_TRIPS gate (straight-line leg >= 25 km)
    let long_app = Arc::new(App::new(graph()).with_key_source(Arc::new(FeatureGate {
        inner: keys,
        denied: Capability::LONG_TRIPS,
    })));
    let far = [-90.60, 38.60];
    for (path, req) in [
        ("/v1/tradeoffs", json!({"waypoints": [A, far], "mode": "bike", "optimize": "comfort"})),
        (
            "/v1/route",
            json!({"waypoints": [A, far], "mode": "bike", "optimize": "comfort", "budget": {"extraDuration": 300}}),
        ),
    ] {
        let (status, err) = post_json(&long_app, path, req, Some("pub-key")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {err}");
        assert_eq!(err["code"], "not_in_plan");
        assert_eq!(err["feature"], "long_trips");
    }
}
