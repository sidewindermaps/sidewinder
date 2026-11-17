//! Replay {"endpoint":"route", "body":{...}} JSON lines without opening a socket.
//! Normalize only the variable meta.ms for byte comparisons across binaries.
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
};
use tower::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let path = Path::new(&path);
    let g = Box::leak(Box::new(graph::load(path)?));
    let loaded = landmarks::load_all(&landmarks::path_for(path), g)?;
    let app = Arc::new(App::of(Map::new(g).with_landmarks(loaded.sets).with_tiles(loaded.tiles)));
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        let request = Request::post(format!("/v1/{}", case["endpoint"].as_str().unwrap()))
            .header("content-type", "application/json")
            .body(Body::from(case["body"].to_string()))?;
        let response = router(app.clone()).oneshot(request).await?;
        let status = response.status().as_u16();
        let mut answer: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1 << 24).await?)?;
        if let Some(meta) = answer.get_mut("meta") {
            meta["ms"] = json!(0);
        }
        println!("{}", json!({"status":status,"answer":answer}));
    }
    Ok(())
}
