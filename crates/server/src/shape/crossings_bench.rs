//! Opt-in CPU timings for bench/crossings_check.py. No production switch.
use crate::*;
use axum::extract::Request;
use sidewinder_core::graph;

#[tokio::test]
#[ignore = "needs state graphs; run bench/crossings_check.py --timings"]
async fn crossings_timings() {
    let path = std::path::PathBuf::from(sidewinder_core::env::var("CROSSINGS_GRAPH").unwrap());
    let requests: Vec<Value> = serde_json::from_slice(&std::fs::read(sidewinder_core::env::var("CROSSINGS_REQUESTS").unwrap()).unwrap()).unwrap();
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let started = Instant::now();
    let crossings = CrossingIndex::new(g);
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;
    let entries = crossings.entries();
    let bytes = crossings.bytes();
    let mut app = App::indexed(g, crossings);
    if let Ok(sets) = sidewinder_core::landmarks::load(&sidewinder_core::landmarks::path_for(&path), g) {
        app = app.with_landmarks(sets);
    }
    let repeats = sidewinder_core::env::var("CROSSINGS_REPEATS").ok().and_then(|s| s.parse().ok()).unwrap_or(15);
    let mut rows = Vec::new();
    for request in &requests {
        if repeats == 0 {
            break;
        }
        let body: RouteBody = street::read(request["body"].clone()).unwrap();
        let answer = app.route(&body).unwrap();
        let coords: Vec<Vec<f64>> = serde_json::from_value(answer["geometry"]["coordinates"].clone()).unwrap();
        let coords: Vec<_> = coords.iter().map(|p| [p[0], p[1]]).collect();
        let mut on = Vec::new();
        let mut off = Vec::new();
        let mut geometry = Vec::new();
        for i in 0..repeats {
            // Alternate the order so the second run does not always favour one.
            for enabled in if i % 2 == 0 { [true, false] } else { [false, true] } {
                let saved = if enabled { None } else { Some(std::mem::take(&mut app.maps[0].crossings)) };
                let t = Instant::now();
                std::hint::black_box(app.route(&body).unwrap());
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if let Some(index) = saved {
                    app.maps[0].crossings = index;
                }
                if enabled {
                    on.push(ms);
                } else {
                    off.push(ms);
                }
            }
            let t = Instant::now();
            for _ in 0..20 {
                std::hint::black_box(app.maps[0].crossings.crossings(g, &coords));
            }
            geometry.push(t.elapsed().as_secs_f64() * 1000.0 / 20.0);
        }
        let median = |mut values: Vec<f64>| {
            values.sort_by(f64::total_cmp);
            values[values.len() / 2]
        };
        rows.push(json!({"name": request["name"], "with_ms": median(on), "without_ms": median(off), "geometry_ms": median(geometry)}));
    }
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;
    let app = Arc::new(app);
    let mut answers = Vec::new();
    for request in requests {
        let req = Request::post("/v1/route")
            .header("content-type", "application/json")
            .body(Body::from(request["body"].to_string()))
            .unwrap();
        let response = router(app.clone()).oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 32 << 20).await.unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{}: {answer}", request["name"]);
        answers.push(json!({"name": request["name"], "body": request["body"], "answer": answer}));
    }
    let out = json!({"graph": path, "edges": g.n_edges(), "entries": entries, "bytes": bytes, "build_ms": build_ms, "requests": rows, "answers": answers});
    std::fs::write(
        sidewinder_core::env::var("CROSSINGS_TIMINGS").unwrap(),
        serde_json::to_vec_pretty(&out).unwrap(),
    )
    .unwrap();
}
