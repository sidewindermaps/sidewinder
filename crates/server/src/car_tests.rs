//! Car admission and answers through the production HTTP router.
use super::*;
use crate::client_tests::Temp;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2432, 38.6036];
const B: [f64; 2] = [-90.2432, 38.6005];

async fn post(app: &Arc<App>, endpoint: &str, key: &str, body: Value) -> (u16, Value) {
    let response = router(app.clone())
        .oneshot(
            Request::post(format!("/v1/{endpoint}"))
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

fn app(temp: &Temp) -> Arc<App> {
    let mut store = clients::Store::defaults();
    store.plans.insert(
        "driver".into(),
        clients::Plan {
            internal: false,
            driving: true,
            ..clients::Plan::internal()
        },
    );
    for plan in ["internal", "trial", "driver"] {
        store.add(plan.into(), plan.into(), plan.into()).unwrap();
        store.add_hash(plan, clients::hash(plan)).unwrap();
    }
    store.write(&temp.store()).unwrap();
    Arc::new(App::new(security_tests::app().maps[0].g).with_clients(temp.store()).unwrap())
}

#[tokio::test]
async fn car_admission_defaults_snapping_and_three_leg_rounding() {
    let temp = Temp::new();
    let app = app(&temp);
    let body = json!({"mode":"car", "waypoints":[A,B,A,B]});
    let (status, error) = post(&app, "route", "trial", body.clone()).await;
    assert_eq!(status, 400);
    assert_eq!(error, json!({"code":"bad_request", "message":"There's no car mode."}));
    let (status, snap_error) = post(&app, "snap", "trial", json!({"mode":"car", "point":A, "maxDistance":50})).await;
    assert_eq!(status, 400);
    assert_eq!(snap_error, error);
    for key in ["internal", "driver"] {
        let (status, answer) = post(&app, "route", key, body.clone()).await;
        assert_eq!(status, 200, "{answer}");
        let steps = answer["steps"].as_array().unwrap();
        assert_eq!(steps.iter().map(|s| s["duration"].as_i64().unwrap()).sum::<i64>(), answer["duration"]);
        assert_eq!(answer["infra"], json!([]));
        assert_eq!(answer["crossings"], json!([]));
        // Drives ignore modifiers.
        for modifiers in [json!({}), json!({"cargo": true, "newRider": true})] {
            let mut request = body.clone();
            request["profile"] = json!("fastest");
            request["modifiers"] = modifiers;
            let (status, mut other) = post(&app, "route", key, request).await;
            assert_eq!(status, 200, "{other}");
            let mut expected = answer.clone();
            for v in [&mut other, &mut expected] {
                v.as_object_mut().unwrap().remove("meta");
                v.as_object_mut().unwrap().remove("profile");
            }
            assert_eq!(other, expected);
        }
        for profile in ["no-highways", "fewer-turns"] {
            let mut request = body.clone();
            request["profile"] = json!(profile);
            let (status, answer) = post(&app, "route", key, request).await;
            assert_eq!(status, 200, "{profile}: {answer}");
            assert_eq!(
                answer["steps"].as_array().unwrap().iter().map(|s| s["duration"].as_i64().unwrap()).sum::<i64>(),
                answer["duration"]
            );
        }
        let (status, snapped) = post(
            &app,
            "snap",
            key,
            json!({"mode":"car", "point":[answer["geometry"]["coordinates"][0][0],answer["geometry"]["coordinates"][0][1]], "maxDistance":50}),
        )
        .await;
        assert_eq!(status, 200, "{snapped}");
    }
    assert!(!app.maps[0].metric(&Params::builtin("car", None).unwrap()).is_cached());
    let (_, route) = post(&app, "route", "internal", body.clone()).await;
    let on_street = json!([route["geometry"]["coordinates"][0][0], route["geometry"]["coordinates"][0][1]]);
    let mut avoided = body;
    avoided["avoid"] = json!([
        {"id":"car", "point":on_street, "mode":"car", "penalty":0},
        {"id":"bike", "point":on_street, "mode":"bike"},
        {"id":"foot", "point":on_street, "mode":"walk"}
    ]);
    let (status, answer) = post(&app, "route", "internal", avoided).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["avoid"]["matched"], json!(["car"]));
}

#[tokio::test]
async fn car_errors_and_unsupported_endpoints() {
    let temp = Temp::new();
    let app = app(&temp);
    for (body, status, code) in [
        (json!({"waypoints":[[0,0],[2,0]]}), 400, "too_far"),
        (json!({"waypoints":[A,B],"sides":true}), 400, "bad_request"),
        (json!({"waypoints":[A,B],"profile":"safer"}), 400, "bad_request"),
    ] {
        let mut body = body;
        body["mode"] = json!("car");
        let (got, answer) = post(&app, "route", "internal", body).await;
        assert_eq!((got, answer["code"].as_str().unwrap()), (status, code), "{answer}");
    }
    let (status, unknown) = post(&app, "route", "internal", json!({"mode":"car", "waypoints":[A,B], "profile":"unknown"})).await;
    assert_eq!(status, 400);
    assert_eq!(unknown["message"], "There's no profile called unknown for drives.");
    let (status, answer) = post(&app, "snap", "internal", json!({"mode":"car", "point":A, "maxDistance":50, "sides":true})).await;
    assert_eq!(status, 400, "{answer}");
    for (endpoint, mut body) in [
        ("loop", json!({"from":A,"distance":2000})),
        ("sketch", json!({"line":[A,B]})),
        ("detours", json!({"from":A,"to":B,"stops":[B]})),
        ("matrix", json!({"from":A,"to":[B]})),
        ("annotate", json!({"line":[A,B]})),
        ("isochrone", json!({"from":A,"bands":[600]})),
    ] {
        body["mode"] = json!("car");
        let (status, answer) = post(&app, endpoint, "internal", body).await;
        assert_eq!(status, 400, "{endpoint}: {answer}");
        assert_eq!(answer["message"], format!("There's no car mode for {endpoint}."), "{endpoint}");
    }
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..app.maps[0].g.clone()
    }));
    let old = Arc::new(App::new(no_car).with_keys(vec!["internal".into()]));
    for (endpoint, body) in [
        ("route", json!({"mode":"car","waypoints":[A,B]})),
        ("snap", json!({"mode":"car","point":A,"maxDistance":50})),
    ] {
        let (status, answer) = post(&old, endpoint, "internal", body).await;
        assert_eq!(status, 422, "{answer}");
        assert_eq!(answer["code"], "off_map");
    }
    // Retain car facts but close every car street: inside coverage, no snap within 500 m.
    let closed = Box::leak(Box::new(Graph {
        car_ways: vec![sidewinder_core::car::CarWay::default(); app.maps[0].g.ways.len()].leak(),
        ..app.maps[0].g.clone()
    }));
    let closed = Arc::new(App::new(closed).with_keys(vec!["internal".into()]));
    let (status, answer) = post(&closed, "route", "internal", json!({"mode":"car","waypoints":[A,B]})).await;
    assert_eq!(status, 422, "{answer}");
    assert_eq!(answer["code"], "not_near");
}

#[test]
fn driving_is_optional_and_false_is_never_written() {
    let plan = clients::Plan::internal();
    let value = serde_json::to_value(&plan).unwrap();
    assert!(value.get("driving").is_none());
    assert!(!serde_json::from_value::<clients::Plan>(value).unwrap().driving);
    let plan = clients::Plan { driving: true, ..plan };
    assert_eq!(serde_json::to_value(plan).unwrap()["driving"], true);
}

#[tokio::test]
async fn trial_car_validation_keeps_the_old_order() {
    let temp = Temp::new();
    let app = app(&temp);
    // A key that may not drive is refused before anything else is read.
    for (points, message) in [(json!([A]), "There's no car mode."), (json!([A, B]), "There's no car mode.")] {
        let (status, answer) = post(&app, "route", "trial", json!({"mode":"car", "waypoints":points})).await;
        assert_eq!(status, 400);
        assert_eq!(answer["message"], message);
    }
}

#[tokio::test]
async fn snap_sides_are_lenient_for_riders_and_only_true_is_rejected_for_cars() {
    let temp = Temp::new();
    let app = app(&temp);
    let (status, route) = post(&app, "route", "internal", json!({"mode":"car", "waypoints":[A,B]})).await;
    assert_eq!(status, 200);
    let on_street = json!([route["geometry"]["coordinates"][0][0], route["geometry"]["coordinates"][0][1]]);
    // Even car snaps bypass the drive semaphore.
    let _held = app
        .admission
        .car
        .clone()
        .acquire_many_owned(app.admission.car.available_permits() as u32)
        .await
        .unwrap();
    for mode in ["bike", "walk", "car"] {
        for sides in [json!(true), json!(false), Value::Null, json!("x"), json!(7)] {
            let (status, answer) = post(
                &app,
                "snap",
                "internal",
                json!({"mode":mode, "point":on_street, "maxDistance":50, "sides":sides}),
            )
            .await;
            // Snaps take no sides: the field is refused, whatever its value.
            assert_eq!(status, 400, "{mode} {sides}: {answer}");
            assert_eq!(answer["message"], "There's no field called sides in a snap request.");
        }
    }
}

#[test]
fn only_internal_health_says_where_drives_route_and_public_lists_car_when_offered() {
    let temp = Temp::new();
    let app = app(&temp);
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..app.maps[0].g.clone()
    }));
    let old = App::new(no_car);
    for (app, drives) in [(&*app, true), (&old, false)] {
        for coverage in [false, true] {
            let internal: Value = serde_json::from_slice(&app.health_cache().body(coverage)).unwrap();
            let public: Value = serde_json::from_slice(&app.health_cache().public_body(coverage, false)).unwrap();
            let offered: Value = serde_json::from_slice(&app.health_cache().public_body(coverage, true)).unwrap();
            assert_eq!(internal["maps"][0].get("driving"), drives.then_some(&json!(true)));
            assert_eq!(public["maps"][0].get("driving"), None);
            assert_eq!(offered["maps"][0].get("driving"), None);
            assert!(internal.get("map").is_none() && public.get("map").is_none());
            // Car is in public health only while a tier offers driving, and
            // only on a server that drives; otherwise the answers are equal.
            let car = json!({"profiles": ["fastest", "no-highways", "fewer-turns"], "preferences": []});
            assert_eq!(internal["modes"].get("car"), drives.then_some(&car));
            assert_eq!(public["modes"].get("car"), None);
            assert_eq!(offered["modes"].get("car"), drives.then_some(&car));
            let mut without = offered.clone();
            without["modes"].as_object_mut().unwrap().remove("car");
            assert_eq!(without, public);
        }
    }
}
