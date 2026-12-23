//! Integration tests for #312: standardized `RouteSummary`, structured route
//! comparison (`POST /v1/compare`), and opt-in cost-model breakdown (`explain: true`).

use crate::support::tower_grove as graph;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_server::{App, admission, clients, gates, router};
use std::sync::Arc;
use tower::ServiceExt;

// Across Tower Grove Park / South Grand / Arsenal in the bundled St. Louis fixture.
const A: [f64; 2] = [-90.2640, 38.6095];
const B: [f64; 2] = [-90.2425, 38.6032];

fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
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

fn assert_summary_invariants(summary: &Value, crossings_arr: Option<&[Value]>, steps_arr: Option<&[Value]>) {
    let dist = summary["distance"].as_f64().expect("summary.distance");
    assert!(dist >= 0.0);
    assert!(summary["duration"].as_f64().is_some());
    assert!(summary["ascent"].as_f64().is_some());
    assert!(summary["descent"].as_f64().is_some());

    // Traffic partition sums to total distance.
    let t = &summary["traffic"];
    let t_sum = t["quiet"]["meters"].as_f64().unwrap() + t["moderate"]["meters"].as_f64().unwrap() + t["busy"]["meters"].as_f64().unwrap();
    assert!((t_sum - dist).abs() < 1e-6, "traffic sum {t_sum} != {dist}: {summary}");
    for k in ["quiet", "moderate", "busy"] {
        let s = t[k]["share"].as_f64().unwrap();
        assert!((0.0..=1.0).contains(&s), "traffic.{k}.share out of range: {s}");
    }

    // Infra partition sums to total distance.
    let inf = &summary["infra"];
    let i_sum = inf["protected"]["meters"].as_f64().unwrap()
        + inf["path"]["meters"].as_f64().unwrap()
        + inf["painted"]["meters"].as_f64().unwrap()
        + inf["unprotectedBusy"]["meters"].as_f64().unwrap()
        + inf["other"]["meters"].as_f64().unwrap();
    assert!((i_sum - dist).abs() < 1e-6, "infra sum {i_sum} != {dist}: {summary}");

    // Surface partition sums to total distance (unmapped stays distinct from unpaved).
    let surf = &summary["surfaces"];
    let s_sum = surf["paved"]["meters"].as_f64().unwrap() + surf["unpaved"]["meters"].as_f64().unwrap() + surf["unmapped"]["meters"].as_f64().unwrap();
    assert!((s_sum - dist).abs() < 1e-6, "surface sum {s_sum} != {dist}: {summary}");

    // Parks bounded by total distance.
    let park_m = summary["parks"]["meters"].as_f64().unwrap();
    let park_s = summary["parks"]["share"].as_f64().unwrap();
    assert!(park_m >= 0.0 && park_m <= dist + 1e-6);
    assert!((0.0..=1.0).contains(&park_s));

    // Crossing summary internal consistency.
    let c = &summary["crossings"];
    let bs = c["busySignalized"].as_u64().unwrap();
    let bu = c["busyUnsignalized"].as_u64().unwrap();
    let ms = c["moderateSignalized"].as_u64().unwrap();
    let mu = c["moderateUnsignalized"].as_u64().unwrap();
    let sig = c["signalized"].as_u64().unwrap();
    let unsig = c["unsignalized"].as_u64().unwrap();
    let total = c["total"].as_u64().unwrap();
    assert_eq!(sig, bs + ms);
    assert_eq!(unsig, bu + mu);
    assert_eq!(total, sig + unsig);
    if let Some(arr) = crossings_arr {
        assert_eq!(total as usize, arr.len(), "summary.crossings.total must match crossings array length");
        let lit_count = arr.iter().filter(|x| x["light"] == json!(true)).count();
        assert_eq!(sig as usize, lit_count, "summary.crossings.signalized must match light==true count");
    }

    // Turn count matches significant turns in steps[].
    if let Some(steps) = steps_arr {
        let expected_turns = steps
            .iter()
            .filter(|s| !matches!(s["maneuver"].as_str(), Some("continue" | "arrive" | "waypoint" | "ferry") | None))
            .count();
        assert_eq!(summary["turns"].as_u64().unwrap() as usize, expected_turns);
    }
}

#[tokio::test]
async fn summary_emitted_and_consistent_across_route_loop_sketch_and_annotate() {
    let app = Arc::new(App::new(graph()));

    // 1. /v1/route across bike, walk, and car + opt-out toggle.
    for (mode, profile) in [("bike", "safer"), ("bike", "direct"), ("walk", "chill"), ("car", "fastest")] {
        let (status, ans) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": mode, "profile": profile}), None).await;
        assert_eq!(status, StatusCode::OK, "{mode}/{profile}: {ans}");
        assert!(ans.get("explanation").is_none(), "explanation must be omitted by default");
        let summary = ans.get("summary").expect("summary present by default");
        assert_summary_invariants(
            summary,
            ans["crossings"].as_array().map(Vec::as_slice),
            ans["steps"].as_array().map(Vec::as_slice),
        );
        if mode == "car" {
            assert_eq!(summary["crossings"]["total"], 0);
            assert_eq!(summary["infra"]["protected"]["meters"], 0.0);
        }

        // summary: false omits summary cleanly.
        let (status, no_sum) = post_json(
            &app,
            "/v1/route",
            json!({"waypoints": [A, B], "mode": mode, "profile": profile, "summary": false}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(no_sum.get("summary").is_none());
    }

    // summary remains identical when steps/classes/infra/crossings are turned off.
    let (_, full) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "safer"}), None).await;
    let (_, slim_with_summary) = post_json(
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
            "summary": true
        }),
        None,
    )
    .await;
    assert_eq!(slim_with_summary["summary"]["distance"], full["summary"]["distance"]);
    assert_eq!(slim_with_summary["summary"]["traffic"], full["summary"]["traffic"]);
    assert_eq!(slim_with_summary["summary"]["infra"], full["summary"]["infra"]);
    assert_eq!(slim_with_summary["summary"]["surfaces"], full["summary"]["surfaces"]);
    assert_eq!(slim_with_summary["summary"]["turns"], full["summary"]["turns"]);

    // 2. /v1/annotate emits summary matching crossings and supports summary: false.
    let (status, ann) = post_json(
        &app,
        "/v1/annotate",
        json!({"line": full["geometry"]["coordinates"], "mode": "bike", "profile": "safer"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ann}");
    assert_summary_invariants(
        ann.get("summary").expect("annotate summary"),
        ann["crossings"].as_array().map(Vec::as_slice),
        None,
    );
    let (status, ann_no_sum) = post_json(
        &app,
        "/v1/annotate",
        json!({"line": full["geometry"]["coordinates"], "mode": "bike", "profile": "safer", "summary": false}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ann_no_sum.get("summary").is_none());

    // 3. /v1/loop emits summary and supports summary: false.
    let (status, lp) = post_json(&app, "/v1/loop", json!({"from": [-90.2555, 38.6075], "distance": 2000}), None).await;
    assert_eq!(status, StatusCode::OK, "{lp}");
    assert_summary_invariants(
        lp.get("summary").expect("loop summary"),
        lp["crossings"].as_array().map(Vec::as_slice),
        lp["steps"].as_array().map(Vec::as_slice),
    );
    let (status, lp_no_sum) = post_json(&app, "/v1/loop", json!({"from": [-90.2555, 38.6075], "distance": 2000, "summary": false}), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(lp_no_sum.get("summary").is_none());

    // 4. /v1/sketch emits summary and supports summary: false.
    let sketch_line = json!([[-90.259, 38.6076], [-90.256, 38.6073], [-90.25, 38.6076]]);
    let (status, sk) = post_json(&app, "/v1/sketch", json!({"line": sketch_line}), None).await;
    assert_eq!(status, StatusCode::OK, "{sk}");
    assert_summary_invariants(
        sk.get("summary").expect("sketch summary"),
        sk["crossings"].as_array().map(Vec::as_slice),
        sk["steps"].as_array().map(Vec::as_slice),
    );
    let (status, sk_no_sum) = post_json(&app, "/v1/sketch", json!({"line": sketch_line, "summary": false}), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sk_no_sum.get("summary").is_none());
}

#[tokio::test]
async fn compare_identical_and_distinct_routes_reconcile_deltas_and_divergences() {
    let app = Arc::new(App::new(graph()));

    // Identical routes: zero divergences, sharedShare == 1.0, all deltas zero.
    let (status, same) = post_json(
        &app,
        "/v1/compare",
        json!({
            "waypoints": [A, B],
            "baseline": {"mode": "bike", "profile": "safer"},
            "candidate": {"mode": "bike", "profile": "safer"}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["comparison"]["sharedShare"], json!(1.0));
    assert_eq!(same["comparison"]["divergences"], json!([]));
    let d = &same["comparison"]["delta"];
    for k in [
        "distance",
        "duration",
        "ascent",
        "descent",
        "busyMeters",
        "protectedMeters",
        "pathMeters",
        "unprotectedBusyMeters",
        "parkMeters",
    ] {
        assert_eq!(d[k].as_f64(), Some(0.0), "identical delta.{k}");
    }
    for k in ["turns", "unsignalizedBusyCrossings", "unsignalizedCrossings", "signalizedCrossings"] {
        assert_eq!(d[k].as_i64(), Some(0), "identical delta.{k}");
    }

    // Distinct routes on tower-grove fixture: bike direct vs bike safer.
    let (status, diff) = post_json(
        &app,
        "/v1/compare",
        json!({
            "waypoints": [A, B],
            "baseline": {"mode": "bike", "profile": "direct"},
            "candidate": {"mode": "bike", "profile": "safer"}
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(diff["baseline"]["profile"]["start"], "direct");
    assert_eq!(diff["candidate"]["profile"]["start"], "safer");
    assert!(diff["meta"]["work"].as_u64().unwrap() > 0);
    assert!(diff["attribution"].is_array());

    let sum_a = &diff["baseline"]["summary"];
    let sum_b = &diff["candidate"]["summary"];
    assert_summary_invariants(
        sum_a,
        diff["baseline"]["crossings"].as_array().map(Vec::as_slice),
        diff["baseline"]["steps"].as_array().map(Vec::as_slice),
    );
    assert_summary_invariants(
        sum_b,
        diff["candidate"]["crossings"].as_array().map(Vec::as_slice),
        diff["candidate"]["steps"].as_array().map(Vec::as_slice),
    );

    let cmp = &diff["comparison"];
    let delta = &cmp["delta"];
    // Exact delta reconciliation against candidate.summary - baseline.summary.
    assert_eq!(
        delta["distance"].as_f64().unwrap(),
        tenth(sum_b["distance"].as_f64().unwrap() - sum_a["distance"].as_f64().unwrap())
    );
    assert_eq!(
        delta["duration"].as_f64().unwrap(),
        tenth(sum_b["duration"].as_f64().unwrap() - sum_a["duration"].as_f64().unwrap())
    );
    assert_eq!(
        delta["ascent"].as_f64().unwrap(),
        tenth(sum_b["ascent"].as_f64().unwrap() - sum_a["ascent"].as_f64().unwrap())
    );
    assert_eq!(
        delta["descent"].as_f64().unwrap(),
        tenth(sum_b["descent"].as_f64().unwrap() - sum_a["descent"].as_f64().unwrap())
    );
    assert_eq!(
        delta["turns"].as_i64().unwrap(),
        sum_b["turns"].as_i64().unwrap() - sum_a["turns"].as_i64().unwrap()
    );
    assert_eq!(
        delta["busyMeters"].as_f64().unwrap(),
        tenth(sum_b["traffic"]["busy"]["meters"].as_f64().unwrap() - sum_a["traffic"]["busy"]["meters"].as_f64().unwrap())
    );
    assert_eq!(
        delta["protectedMeters"].as_f64().unwrap(),
        tenth(sum_b["infra"]["protected"]["meters"].as_f64().unwrap() - sum_a["infra"]["protected"]["meters"].as_f64().unwrap())
    );
    assert_eq!(
        delta["pathMeters"].as_f64().unwrap(),
        tenth(sum_b["infra"]["path"]["meters"].as_f64().unwrap() - sum_a["infra"]["path"]["meters"].as_f64().unwrap())
    );
    assert_eq!(
        delta["unprotectedBusyMeters"].as_f64().unwrap(),
        tenth(sum_b["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap() - sum_a["infra"]["unprotectedBusy"]["meters"].as_f64().unwrap())
    );
    assert_eq!(
        delta["unsignalizedBusyCrossings"].as_i64().unwrap(),
        sum_b["crossings"]["busyUnsignalized"].as_i64().unwrap() - sum_a["crossings"]["busyUnsignalized"].as_i64().unwrap()
    );
    assert_eq!(
        delta["signalizedCrossings"].as_i64().unwrap(),
        sum_b["crossings"]["signalized"].as_i64().unwrap() - sum_a["crossings"]["signalized"].as_i64().unwrap()
    );
    assert_eq!(
        delta["parkMeters"].as_f64().unwrap(),
        tenth(sum_b["parks"]["meters"].as_f64().unwrap() - sum_a["parks"]["meters"].as_f64().unwrap())
    );

    // Direct vs safer across Tower Grove produces genuine divergences with valid spans.
    let divs = cmp["divergences"].as_array().unwrap();
    assert!(!divs.is_empty(), "expected distinct corridors between direct and safer: {cmp}");
    let len_a = diff["baseline"]["geometry"]["coordinates"].as_array().unwrap().len();
    let len_b = diff["candidate"]["geometry"]["coordinates"].as_array().unwrap().len();
    for div in divs {
        let sa0 = div["baselineSpan"][0].as_u64().unwrap() as usize;
        let sa1 = div["baselineSpan"][1].as_u64().unwrap() as usize;
        let sb0 = div["candidateSpan"][0].as_u64().unwrap() as usize;
        let sb1 = div["candidateSpan"][1].as_u64().unwrap() as usize;
        assert!(sa0 <= sa1 && sa1 < len_a, "invalid baselineSpan [{sa0}, {sa1}] for len {len_a}");
        assert!(sb0 <= sb1 && sb1 < len_b, "invalid candidateSpan [{sb0}, {sb1}] for len {len_b}");
        assert!(div["startCoord"].as_array().unwrap().len() == 2);
        assert!(div["endCoord"].as_array().unwrap().len() == 2);
        assert!(div["baselineStreets"].is_array());
        assert!(div["candidateStreets"].is_array());
    }

    // Cross-mode comparison (bike vs walk) succeeds cleanly.
    let (status, cross_mode) = post_json(
        &app,
        "/v1/compare",
        json!({
            "waypoints": [A, B],
            "baseline": {"mode": "bike", "profile": "safer"},
            "candidate": {"mode": "walk", "profile": "chill"},
            "explain": true
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cross_mode}");
    assert!(cross_mode["baseline"]["explanation"].is_object());
    assert!(cross_mode["candidate"]["explanation"].is_object());
}

#[tokio::test]
async fn explain_opt_in_reconciles_with_cost_model_and_reflects_avoid() {
    let app = Arc::new(App::new(graph()));

    for (mode, profile) in [("bike", "safer"), ("bike", "direct"), ("walk", "chill"), ("car", "fewer-turns")] {
        let (status, ans) = post_json(
            &app,
            "/v1/route",
            json!({"waypoints": [A, B], "mode": mode, "profile": profile, "explain": true}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode}/{profile}: {ans}");
        let exp = ans.get("explanation").expect("explanation present when explain=true");
        let phys = exp["physicalDuration"].as_f64().unwrap();
        let gen_cost = exp["generalizedCost"].as_f64().unwrap();
        let total_pen = exp["totalPenalty"].as_f64().unwrap();
        assert!((phys - ans["summary"]["duration"].as_f64().unwrap()).abs() <= 0.2);
        assert!((gen_cost - phys - total_pen).abs() <= 0.2);

        let f = &exp["factors"];
        let f_sum = f["roadClass"].as_f64().unwrap()
            + f["busyness"].as_f64().unwrap()
            + f["infra"].as_f64().unwrap()
            + f["crossings"].as_f64().unwrap()
            + f["turns"].as_f64().unwrap()
            + f["hills"].as_f64().unwrap()
            + f["parksAndVibrant"].as_f64().unwrap()
            + f["detour"].as_f64().unwrap()
            + f["modifiers"].as_f64().unwrap()
            + f["avoid"].as_f64().unwrap();
        assert!((f_sum - total_pen).abs() <= 0.8, "{mode}/{profile}: factors sum {f_sum} != {total_pen}: {exp}");

        let n_coords = ans["geometry"]["coordinates"].as_array().unwrap().len();
        for stretch in exp["topStretches"].as_array().unwrap() {
            let from = stretch["from"].as_u64().unwrap() as usize;
            let to = stretch["to"].as_u64().unwrap() as usize;
            assert!(from <= to && to < n_coords, "stretch span [{from}, {to}] out of bounds {n_coords}");
            assert!(stretch["penaltySeconds"].as_f64().unwrap() > 0.0);
            assert!(stretch["primaryFactor"].is_string());
        }
    }

    // Adding an avoid penalty directly on the route's start shows up in factors.avoid when used.
    let (_, base) = post_json(&app, "/v1/route", json!({"waypoints": [A, B], "mode": "bike", "profile": "direct"}), None).await;
    let mid = &base["geometry"]["coordinates"][0];
    let (status, avoided) = post_json(
        &app,
        "/v1/route",
        json!({
            "waypoints": [A, B],
            "mode": "bike",
            "profile": "direct",
            "avoid": [{"id": "pin", "point": [mid[0], mid[1]], "radius": 20, "penalty": 180}],
            "explain": true
        }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{avoided}");
    if avoided["avoid"]["used"].as_array().is_some_and(|u| !u.is_empty()) {
        assert!(avoided["explanation"]["factors"]["avoid"].as_f64().unwrap() > 0.0);
    }
}

#[tokio::test]
async fn compare_strict_validation_and_driving_gate_enforcement() {
    let app = Arc::new(App::new(graph()));

    // Unknown fields at top-level or inside baseline/candidate -> 400 bad_request naming field.
    for (body, needle) in [
        (json!({"waypoints": [A, B], "baseline": {}, "candidate": {}, "bogusField": true}), "bogusField"),
        (json!({"waypoints": [A, B], "baseline": {"bogusInner": 1}, "candidate": {}}), "bogusInner"),
        (json!({"waypoints": [A, B], "baseline": {}, "candidate": {"anotherBad": "x"}}), "anotherBad"),
        (json!({"waypoints": [A, B], "baseline": {}}), "candidate"),
        (json!({"waypoints": [A, B], "candidate": {}}), "baseline"),
        (json!({"waypoints": [A, B], "baseline": 42, "candidate": {}}), "baseline"),
        (
            json!({"waypoints": [A, B], "baseline": {"mode": "bike", "sides": true}, "candidate": {}}),
            "Sides",
        ),
        (
            json!({"waypoints": [A, B], "baseline": {}, "candidate": {}, "steps": false, "cues": ["ordinal"]}),
            "cues",
        ),
        (
            json!({"waypoints": [A, B], "baseline": {}, "candidate": {}, "crossings": false, "rampCrossings": true}),
            "rampCrossings",
        ),
    ] {
        let (status, err) = post_json(&app, "/v1/compare", body.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {body}: {err}");
        assert_eq!(err["code"], "bad_request");
        assert!(err["message"].as_str().unwrap_or("").contains(needle), "error should mention `{needle}`: {err}");
    }

    // Driving gate enforcement with store keys: standard key (no driving) gets 400; internal key gets 200.
    let tmp = std::env::temp_dir().join(format!("sidewinder-compare-gate-{}.json", std::process::id()));
    let mut store = clients::Store::defaults();
    store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("pub", clients::hash("pub-key")).unwrap();
    store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("int", clients::hash("int-key")).unwrap();
    store.write(&tmp).unwrap();
    let keyed = Arc::new(App::new(graph()).with_clients(tmp.clone()).unwrap());
    let _ = std::fs::remove_file(&tmp);

    let car_compare = json!({
        "waypoints": [A, B],
        "baseline": {"mode": "bike", "profile": "safer"},
        "candidate": {"mode": "car", "profile": "fastest"}
    });
    let (status, err) = post_json(&keyed, "/v1/compare", car_compare.clone(), Some("pub-key")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "bad_request");

    let (status, ok) = post_json(&keyed, "/v1/compare", car_compare.clone(), Some("int-key")).await;
    assert_eq!(status, StatusCode::OK, "{ok}");
    assert_eq!(ok["candidate"]["profile"]["start"], "fastest");

    // Admission extension offering `driving` refuses a non-driving key with 403 not_in_plan (feature: driving).
    struct DrivingGateKeys(Arc<clients::ClientKeys>);
    impl admission::Keys for DrivingGateKeys {
        fn open(&self) -> bool {
            self.0.open()
        }
        fn identify(&self, presented: &admission::Presented<'_>) -> admission::Who {
            self.0.identify(presented)
        }
        fn reload(&self, usage: &sidewinder_server::usage::Meter) {
            self.0.reload(usage);
        }
        fn offers(&self, capability: gates::Capability) -> bool {
            capability == gates::Capability::DRIVING
        }
        fn refuse(&self, who: &clients::Identity, uses: &[gates::Capability]) -> Option<admission::Refusal> {
            if !who.drives && uses.contains(&gates::Capability::DRIVING) {
                return Some(admission::Refusal {
                    capability: gates::Capability::DRIVING,
                    name: "driving".into(),
                });
            }
            None
        }
    }
    let gated = Arc::new(App::new(graph()).with_key_source(Arc::new(DrivingGateKeys(keyed.client_keys().clone()))));
    let (status, refused) = post_json(&gated, "/v1/compare", car_compare, Some("pub-key")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["code"], "not_in_plan");
    assert_eq!(refused["feature"], "driving");
}
