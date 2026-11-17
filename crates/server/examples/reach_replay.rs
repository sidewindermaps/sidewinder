//! Replay reach (or isochrone) requests through the HTTP handler, as the server
//! answers them (landmarks loaded), and print each answer with its work.
//! cargo run --release -p sidewinder-server --example reach_replay -- GRAPH < requests.jsonl
//! A request line is {"endpoint": "matrix", "body": {...}} (or "isochrone"), in
//! 1.0.0's names. Each output line is {"status", "answer" (without `meta`),
//! "settled" (`meta.work`), "ms"}, for comparing answers across binaries
//! (`settled` and `ms` aside) and timing them.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::{graph, landmarks};
use sidewinder_server::{App, Map, router};
use std::{
    io::{self, BufRead},
    path::Path,
    sync::Arc,
    time::Instant,
};
use tower::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let path = Path::new(&path);
    let g = Box::leak(Box::new(graph::load(path)?));
    let mut map = Map::new(g);
    if landmarks::path_for(path).exists() {
        let loaded = landmarks::load_all(&landmarks::path_for(path), g)?;
        map = map.with_landmarks(loaded.sets).with_tiles(loaded.tiles);
    }
    let app = Arc::new(App::of(map).with_workers(1));
    app.warm();
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        let request = Request::post(format!("/v1/{}", case["endpoint"].as_str().unwrap()))
            .header("content-type", "application/json")
            .body(Body::from(case["body"].to_string()))?;
        let started = Instant::now();
        let response = router(app.clone()).oneshot(request).await?;
        let status = response.status().as_u16();
        let mut answer: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 26).await?)?;
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let settled = answer.get("meta").and_then(|e| e.get("work")).cloned().unwrap_or(Value::Null);
        if let Some(a) = answer.as_object_mut() {
            a.remove("meta");
        }
        println!(
            "{}",
            json!({"status": status, "answer": answer, "settled": settled, "ms": (ms * 10.0).round() / 10.0})
        );
    }
    Ok(())
}
