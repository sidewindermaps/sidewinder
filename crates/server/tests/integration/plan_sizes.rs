//! A plan's size caps (`Keys::most`, `gates::Size`) through the production
//! HTTP router: where a matrix's points are refused, and what the refusal
//! spends.

use crate::support::{Temp, tower_grove};
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use serde_json::{Value, json};
use sidewinder_server::admission::{Keys, Presented, Who};
use sidewinder_server::gates::Size;
use sidewinder_server::{App, clients, router, usage};
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2432, 38.6036];
const B: [f64; 2] = [-90.2432, 38.6005];

/// The engine's keys, with the client `trial`'s matrix capped at 2 points.
struct Capped(Arc<clients::ClientKeys>);
impl Keys for Capped {
    fn identify(&self, key: &Presented) -> Who {
        self.0.identify(key)
    }
    fn open(&self) -> bool {
        self.0.open()
    }
    fn most(&self, who: &clients::Identity, size: Size) -> Option<usize> {
        (who.id == "trial" && size == Size::MATRIX_POINTS).then_some(2)
    }
}

fn app(temp: &Temp) -> Arc<App> {
    let mut store = clients::Store::defaults();
    for plan in ["internal", "trial"] {
        store.add(plan.into(), plan.into(), plan.into()).unwrap();
        store.add_hash(plan, clients::hash(plan)).unwrap();
    }
    store.write(&temp.store()).unwrap();
    let app = App::new(tower_grove())
        .with_clients(temp.store())
        .unwrap()
        .with_usage_dir(Some(temp.0.join("usage")))
        .unwrap();
    let capped = Arc::new(Capped(app.client_keys().clone()));
    Arc::new(app.with_key_source(capped))
}

async fn matrix(app: &Arc<App>, key: &str, points: usize) -> (u16, Value) {
    let body = json!({"from": A, "to": vec![B; points]});
    let response = router(app.clone())
        .oneshot(
            Request::post("/v1/matrix")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_matrix_past_its_plans_points_is_refused_before_any_search_and_not_spent() {
    let temp = Temp::new("plan-sizes");
    let app = app(&temp);
    let (status, answer) = matrix(&app, "trial", 2).await;
    assert_eq!(status, 200, "{answer}");
    let (status, answer) = matrix(&app, "trial", 3).await;
    assert_eq!(
        (status, answer),
        (
            403,
            json!({"code": "plan_limit", "message": "Your plan's matrix takes up to 2 points at a time.",
                   "limit": "matrix_points", "max": 2})
        )
    );
    // Past the engine's own limit too, the plan's cap answers first.
    let (status, answer) = matrix(&app, "trial", 201).await;
    assert_eq!((status, &answer["code"]), (403, &json!("plan_limit")));
    // A key whose plan sets no cap meets only the engine's own.
    let (status, answer) = matrix(&app, "internal", 3).await;
    assert_eq!(status, 200, "{answer}");
    let (status, answer) = matrix(&app, "internal", 201).await;
    assert_eq!((status, &answer["code"]), (400, &json!("bad_request")));
    // Three asked, one admitted: each refusal gave its count back, for the
    // day and so for the month, and is counted as `plan_limit`.
    app.usage().flush().unwrap();
    let dir = temp.0.join("usage");
    let day = usage::Daily::read(&dir, &usage::today()).unwrap();
    let trial: Vec<_> = day.clients["trial"].values().collect();
    assert_eq!(trial.iter().map(|c| c.requests).sum::<u64>(), 3);
    assert_eq!(trial.iter().map(|c| c.admitted).sum::<u64>(), 1);
    assert_eq!(trial.iter().map(|c| *c.rejections.get("plan_limit").unwrap_or(&0)).sum::<u64>(), 2);
    assert_eq!(usage::month_totals(&dir, &usage::today()).unwrap()["trial"], 1);
    assert!(day.summary().lines().next().unwrap().ends_with("\tNOT_IN_PLAN\tPLAN_LIMIT"));
}

#[tokio::test]
async fn rectangular_matrix_enforces_matrix_points_plan_limit() {
    let temp = Temp::new("plan-sizes-rect");
    let app = app(&temp);
    let post = |key: &str, body: Value| {
        let app = app.clone();
        let key = key.to_string();
        async move {
            let response = router(app)
                .oneshot(
                    Request::post("/v1/matrix")
                        .header("content-type", "application/json")
                        .header("authorization", format!("Bearer {key}"))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };

    // `max(origins.len(), destinations.len()) <= 2` is allowed on `trial`.
    let (status, ans) = post("trial", json!({"origins": [A, B], "destinations": [B]})).await;
    assert_eq!(status, 200, "{ans}");
    assert_eq!(ans["durations"].as_array().unwrap().len(), 2);
    let (status, ans) = post("trial", json!({"origins": [A, B], "destinations": [A, B]})).await;
    assert_eq!(status, 200, "{ans}");

    // 3 origins × 1 destination exceeds `matrix_points = 2` -> 403 `plan_limit`.
    let (status, ans) = post("trial", json!({"origins": [A, B, A], "destinations": [B]})).await;
    assert_eq!(
        (status, ans),
        (
            403,
            json!({"code": "plan_limit", "message": "Your plan's matrix takes up to 2 origins or destinations at a time.",
                   "limit": "matrix_points", "max": 2})
        )
    );
    // 1 origin × 3 destinations also exceeds `matrix_points = 2` -> 403 `plan_limit`.
    let (status, ans) = post("trial", json!({"origins": [A], "destinations": [A, B, A]})).await;
    assert_eq!((status, &ans["code"]), (403, &json!("plan_limit")));
    // Past engine hard cap (201) on `trial`: plan limit answers first (403).
    let (status, ans) = post("trial", json!({"origins": vec![A; 201], "destinations": [B]})).await;
    assert_eq!((status, &ans["code"]), (403, &json!("plan_limit")));
    // Internal plan has no cap on `matrix_points`, so 3×1 succeeds and 201×1 hits engine 400.
    let (status, ans) = post("internal", json!({"origins": [A, B, A], "destinations": [B]})).await;
    assert_eq!(status, 200, "{ans}");
    let (status, ans) = post("internal", json!({"origins": vec![A; 201], "destinations": [B]})).await;
    assert_eq!((status, &ans["code"]), (400, &json!("bad_request")));
}
