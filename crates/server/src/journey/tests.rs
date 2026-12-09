use super::*;
use crate::{Map, support};
use axum::{
    body::{Body as HttpBody, to_bytes},
    http::Request,
};
use tower::ServiceExt;

pub(crate) fn fixture() -> App {
    let points: Vec<_> = (0..401).map(|x| [x * 1000, 0]).collect();
    let mut n = support::Network::new(&points);
    for i in 0..400 {
        n.edge(i, i + 1);
    }
    let map = Map::new(Box::leak(Box::new(n.build())));
    let system = |id: &str, policy: &str, positions: &[f64]| {
        json!({
            "id":id,"name":id,"url":"https://example.org","clients":policy,
            "credit":id,"licence":{"kind":"test","checked":"2026-11-09","by":"test"},
            "fetchedAt":"2026-11-09T00:00:00Z","offers":["classic","electric"],"unlock":120,"dockTime":60,
            "docks":positions.iter().enumerate().map(|(i,x)| json!({"id":format!("{id}-{i}"),"name":format!("Dock {i}"),"at":[x,0],"capacity":10,"rental":{"ios":"https://example.org/rent"}})).collect::<Vec<_>>()
        })
    };
    let path = std::env::temp_dir().join(format!("journey-{}.json", getrandom::u64().unwrap()));
    std::fs::write(
        &path,
        json!({"builtAt":"2026-11-09T00:00:00Z","systems":[
            system("held","internal", &[0.002,0.004,0.028,0.03]),
            system("public","public", &[0.003,0.029]),
            system("start-only","public", &[0.001]),
            system("end-only","public", &[0.031])
        ]})
        .to_string(),
    )
    .unwrap();
    let app = App::of(map).with_share(vec![path.clone()]).unwrap();
    std::fs::remove_file(path).unwrap();
    app
}
fn ask() -> Value {
    json!({"from":[0.001,0],"to":[0.031,0],"modes":["share"],"sides":false,"departAt":"2026-11-14T09:45:00-06:00"})
}
async fn post(router: axum::Router, path: &str, body: &Value, key: bool) -> (u16, Value) {
    let mut req = Request::post(path).header("content-type", "application/json");
    if key {
        req = req.header("authorization", "Bearer test-key");
    }
    let res = router.oneshot(req.body(HttpBody::from(body.to_string())).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    (status, serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap())
}
#[test]
fn variety_preserves_cost_order_and_relaxes_only_when_needed() {
    let make = |from, to, cost, seconds| Routed {
        candidate: Candidate { system: 0, from, to, cost },
        cost,
        seconds,
        last_seconds: 0.0,
        legs: vec![],
    };
    let routes = [
        make(0, 10, 10.0, 100.0),
        make(0, 11, 11.0, 90.0),
        make(0, 12, 12.0, 80.0),
        make(1, 10, 13.0, 70.0),
        make(2, 13, 14.0, 60.0),
    ];
    let refs: Vec<_> = routes.iter().collect();
    let selected = varied(&refs, 3);
    assert_eq!(selected.iter().map(|r| r.cost).collect::<Vec<_>>(), [10.0, 13.0, 14.0]);
    // A faster, costlier route must not replace the model's first choice.
    assert_eq!(selected[0].seconds, 100.0);
    let selected = varied(&refs, 4);
    assert_eq!(selected.iter().map(|r| r.candidate.from).collect::<Vec<_>>(), [0, 0, 1, 2]);
    assert_eq!(varied(&refs[..3], 3).len(), 3); // Only one pickup available.
    let duplicate = [refs[0], refs[0]];
    assert_eq!(varied(&duplicate, 3).len(), 1);
}

#[tokio::test]
async fn endpoint_is_keyed_and_validates_modes() {
    let app = Arc::new(fixture().with_keys(vec!["test-key".into()]));
    let router = crate::router(app);
    assert_eq!(post(router.clone(), "/v1/journey", &ask(), false).await.0, 401);
    for modes in [json!([]), json!(["transit"]), json!(["share", "share"]), json!(["bike"])] {
        let mut b = ask();
        b["modes"] = modes;
        assert_eq!(post(router.clone(), "/v1/journey", &b, true).await.0, 400);
    }
    assert_eq!(post(router, "/v1/journey", &ask(), true).await.0, 200);
}
#[test]
fn journey_rules_exclusions_and_public_visibility() {
    let app = fixture();
    let run = |v: Value, public| {
        let b: Body = crate::journey::read(v, None).unwrap();
        if public {
            app.share_journey::<true>(&b, &SearchControl::request())
        } else {
            app.share_journey::<false>(&b, &SearchControl::request())
        }
    };
    let value = run(ask(), false).unwrap();
    let mut used = std::collections::BTreeSet::new();
    for option in value["options"].as_array().unwrap() {
        assert_eq!(option["rides"], 0);
        let legs = option["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 3);
        let leg = &legs[1];
        assert_ne!(leg["from"]["dock"]["id"], leg["to"]["dock"]["id"]);
        assert_eq!(leg["from"]["dock"]["system"], leg["to"]["dock"]["system"]);
        used.insert(format!("share:{}", leg["vehicle"]["system"].as_str().unwrap()));
    }
    let credits: std::collections::BTreeSet<_> = value["attribution"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["source"].as_str().filter(|s| s.starts_with("share:")).map(str::to_owned))
        .collect();
    assert_eq!(used, credits);
    let first = &value["options"][0]["legs"][1];
    let mut blocked = ask();
    blocked["docks"] = json!({"empty":[first["from"]["dock"]["id"]], "full":[first["to"]["dock"]["id"]]});
    let retry = run(blocked, false).unwrap();
    for option in retry["options"].as_array().unwrap() {
        for leg in option["legs"].as_array().unwrap().iter().filter(|l| l["kind"] == "bike") {
            assert_ne!(leg["from"]["dock"]["id"], first["from"]["dock"]["id"]);
            assert_ne!(leg["to"]["dock"]["id"], first["to"]["dock"]["id"]);
        }
    }
    let public = run(ask(), true).unwrap();
    assert!(!public.to_string().contains("held"));
    let mut blocked_public = ask();
    blocked_public["docks"] = json!({"empty":["public-0"],"full":["public-1"]});
    // Start-only and end-only systems cannot be combined into a journey.
    assert_eq!(run(blocked_public, true).unwrap_err().code, "no_share");
    let mut short = ask();
    short["to"] = json!([0.0011, 0]);
    let walked = run(short, false).unwrap();
    assert_eq!(walked["options"][0]["legs"].as_array().unwrap().len(), 1);
    assert_eq!(walked["options"][0]["legs"][0]["kind"], "walk");
    assert!(
        walked["attribution"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| !c["source"].as_str().unwrap().starts_with("share:"))
    );
    let mut arriving = ask();
    arriving.as_object_mut().unwrap().remove("departAt");
    arriving["arriveBy"] = json!("2026-11-14T10:00:00Z");
    assert_eq!(run(arriving, false).unwrap()["options"][0]["arriveAt"], "2026-11-14T10:00:00Z");
}
#[test]
fn request_models_and_exclusion_limits() {
    let app = fixture();
    for (key, value) in [("modifiers", json!({"newRider":true})), ("bike", json!({"profile":"direct"}))] {
        let mut body = ask();
        body[key] = value;
        let answer = app
            .share_journey::<false>(&crate::journey::read(body, None).unwrap(), &SearchControl::request())
            .unwrap();
        assert_eq!(answer["options"][0]["legs"][1]["kind"], "bike");
    }
    for key in ["empty", "full"] {
        for len in [500, 501] {
            let mut body = ask();
            body["docks"] = json!({key: vec!["unknown";len]});
            let result = app.share_journey::<false>(&crate::journey::read(body, None).unwrap(), &SearchControl::request());
            if len == 500 {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.unwrap_err().status, axum::http::StatusCode::BAD_REQUEST);
            }
        }
    }
    let mut body = ask();
    body["bikeSpeed"] = json!(0.01);
    assert_eq!(
        app.share_journey::<false>(&crate::journey::read(body, None).unwrap(), &SearchControl::request())
            .unwrap_err()
            .code,
        "no_share"
    );
    // The 2.89 km ride between public-0 (0.003) and public-1 (0.029) takes ~37 min at
    // 1.3 m/s (within the 45-minute cap) and ~50 min at 0.95 m/s (over the cap).
    let mut medium = ask();
    medium["bikeSpeed"] = json!(1.3);
    medium["speed"] = json!(0.7);
    let ok = app
        .share_journey::<true>(&crate::journey::read(medium, None).unwrap(), &SearchControl::request())
        .unwrap();
    assert_eq!(ok["options"][0]["legs"][1]["kind"], "bike");
    let mut too_long = ask();
    too_long["bikeSpeed"] = json!(0.95);
    assert_eq!(
        app.share_journey::<true>(&crate::journey::read(too_long, None).unwrap(), &SearchControl::request())
            .unwrap_err()
            .code,
        "no_share"
    );
}

/// Same HTTP router/handlers without a socket, for sandboxed offline benches.
#[tokio::test]
#[ignore]
async fn chicago_router_bench() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let g = sidewinder_core::graph::load(&root.join("data/graphs/illinois.swmap")).unwrap();
    let g = Box::leak(Box::new(g));
    let transit = std::env::var_os("SHARE_TRANSIT_BENCH").is_some();
    let map = if transit {
        Map::new(g).with_transit(crate::transit::Transit::load(&root.join("target/chicago.transit"), g).unwrap())
    } else {
        Map::new(g)
    };
    let app = App::of(map)
        .with_share(vec![
            root.join(std::env::var("SHARE_BENCH_DOCKS").unwrap_or_else(|_| "target/chicago.share.json".into())),
        ])
        .unwrap();
    let app = Arc::new(if transit { app.with_transit() } else { app });
    let router = crate::router(app);
    let trips: Value =
        serde_json::from_slice(&std::fs::read(root.join(std::env::var("SHARE_BENCH_TRIPS").unwrap_or_else(|_| "bench/share/trips.json".into()))).unwrap())
            .unwrap();
    let variant = std::env::var("SHARE_BENCH_VARIANT").unwrap_or_else(|_| "calm".into());
    assert!(["calm", "new-rider", "direct"].contains(&variant.as_str()));
    let mut records = Vec::new();
    for trip in trips.as_array().unwrap() {
        if (trip["body"]["modes"].as_array().unwrap().len() > 1) != transit {
            continue;
        }
        let mut body = trip["body"].clone();
        if variant == "new-rider" {
            body["rider"] = json!({"newRider":true});
        } else if variant == "direct" {
            body["vibe"] = json!("direct");
        }
        let b = &body;
        for mode in ["walk", "bike"] {
            let mut body = json!({"waypoints":[b["from"],b["to"]],"mode":mode,"vibe":b["vibe"]});
            if let Some(modifiers) = b.get("rider") {
                body["rider"] = modifiers.clone();
            }
            let (status, answer) = post(router.clone(), "/v1/route", &body, false).await;
            records.push(json!({"path":"/v1/route","body":body,"status":status,"answer":answer}));
        }
        let (status, answer) = post(router.clone(), "/v1/journey", b, false).await;
        eprintln!("{}: {} {}", trip["id"], status, answer["meta"]["ms"]);
        assert_ne!(answer["code"], "search_exhausted", "{} {variant}", trip["id"]);
        if let Some(options) = answer["options"].as_array() {
            let mut pairs = HashSet::new();
            for option in options {
                if let Some(ride) = option["legs"].as_array().unwrap().iter().find(|l| l["kind"] == "bike")
                    && !transit
                {
                    assert!(pairs.insert((ride["from"]["dock"].to_string(), ride["to"]["dock"].to_string())));
                }
            }
        }
        records.push(json!({"path":"/v1/journey","body":b,"status":status,"answer":answer}));
        if let Some(legs) = answer["options"][0]["legs"].as_array()
            && let Some(ride) = legs.iter().find(|l| l["kind"] == "bike")
        {
            let mut retry = b.clone();
            retry["docks"] = json!({"empty":[ride["from"]["dock"]["id"]],"full":[ride["to"]["dock"]["id"]]});
            let (status, answer) = post(router.clone(), "/v1/journey", &retry, false).await;
            records.push(json!({"path":"/v1/journey","body":retry,"status":status,"answer":answer}));
        }
    }
    if transit && std::env::var_os("SHARE_VERIFY_PLAIN").is_some() {
        for record in records.iter().filter(|r| r["path"] == "/v1/journey" && r["status"] == 200) {
            let (status, plain) = post(router.clone(), "/v1/transit", &record["body"], false).await;
            assert_eq!(status, 200);
            assert!(
                record["answer"]["options"].as_array().unwrap().contains(&plain["options"][0]),
                "best no-bike fallback missing"
            );
        }
        let mut body = trips.as_array().unwrap().iter().find(|t| t["id"] == "transit-elgin-beach").unwrap()["body"].clone();
        body["options"] = json!(1);
        let (_, plain) = post(router.clone(), "/v1/transit", &body, false).await;
        let (status, answer) = post(router.clone(), "/v1/journey", &body, false).await;
        assert_eq!(status, 200);
        assert_eq!(answer["options"].as_array().unwrap().len(), 1);
        assert!(answer["options"][0]["arriveAt"].as_str().unwrap() < plain["options"][0]["arriveAt"].as_str().unwrap());
        assert!(answer["options"][0]["legs"].as_array().unwrap().iter().any(|l| l["vehicle"]["shared"] == true));

        let body = json!({"from":[-87.63620,41.86215],"to":[-87.75475,41.93414],
            "modes":["transit","share"],"arriveBy":"2026-11-14T14:00:00-06:00"});
        let (status, answer) = post(router.clone(), "/v1/journey", &body, false).await;
        assert_eq!(status, 200);
        for option in answer["options"].as_array().unwrap() {
            let legs = option["legs"].as_array().unwrap();
            for chain in legs.windows(3).filter(|l| l[1]["vehicle"]["shared"] == true) {
                let from = &chain[0]["geometry"]["coordinates"][0];
                let to = chain[2]["geometry"]["coordinates"].as_array().unwrap().last().unwrap();
                let (_, walk) = post(
                    router.clone(),
                    "/v1/route",
                    &json!({"waypoints":[from,to],"mode":"walk","profile":"chill"}),
                    false,
                )
                .await;
                let seconds: f64 = chain.iter().map(|l| l["duration"].as_f64().unwrap()).sum();
                let walking = walk["time"].as_f64().unwrap() * (5.0 / 3.6) / crate::transit::pace(false, None);
                assert!(seconds <= walking + 3.0, "share {seconds} loses to walking {walking}");
            }
        }
    }
    std::fs::write(
        root.join(format!("target/share-router-{}{variant}.json", if transit { "transit-" } else { "" })),
        serde_json::to_vec_pretty(&records).unwrap(),
    )
    .unwrap();
}
/// An answer without its timings, which are all that may differ between runs.
fn untimed(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.retain(|k, _| k != "ms" && !k.ends_with("Ms"));
            o.values_mut().for_each(untimed);
        }
        Value::Array(a) => a.iter_mut().for_each(untimed),
        _ => {}
    }
}
#[test]
fn share_trips_answer_the_same_with_idle_workers_helping_or_none() {
    let app = fixture();
    let bodies = [
        ask(),
        json!({"from":[0.002,0],"to":[0.03,0],"modes":["share"],"sides":false,"arriveBy":"2026-11-14T10:45:00-06:00"}),
        json!({"from":[0.0035,0],"to":[0.0285,0],"modes":["share"],"sides":false,"departAt":"2026-11-14T07:05:00-06:00"}),
    ];
    let answers = || -> Vec<Value> {
        bodies
            .iter()
            .map(|b| {
                let mut v = app
                    .share_journey::<false>(&crate::journey::read(b.clone(), None).unwrap(), &SearchControl::request())
                    .unwrap();
                untimed(&mut v);
                v
            })
            .collect()
    };
    let helped = answers();
    let search = app.admission.search.clone();
    let busy = search.clone().try_acquire_many_owned(search.available_permits() as u32).unwrap();
    let alone = answers();
    drop(busy);
    assert_eq!(helped, alone);
    assert!(helped.iter().all(|v| !v["options"].as_array().unwrap().is_empty()));
}
