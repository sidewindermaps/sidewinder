//! Socket-free HTTP acceptance harness. Input: {endpoint, body?, internal?} JSONL.
//! The optional second path selects a hierarchy file without changing a shared sidecar.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::{graph, hierarchy};
use sidewinder_server::{App, Map, router};
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::Arc,
};
use tower::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = PathBuf::from(std::env::args().nth(1).expect("graph path"));
    let hier = std::env::args().nth(2).map(PathBuf::from).unwrap_or_else(|| hierarchy::path_for(&path));
    let g = Box::leak(Box::new(graph::load(&path)?));
    let pool = hier.exists().then(|| hierarchy::Pool::load(&hier, g).map(Arc::new)).transpose()?;
    let pinned = g.pinned_sections();
    // Stabilize the live residency sample for raw health-byte comparisons.
    // These are the exact mapped slices health samples, including map areas.
    for section in &pinned {
        for byte in section.iter().step_by(4096) {
            std::hint::black_box(*byte);
        }
        if let Some(byte) = section.last() {
            std::hint::black_box(*byte);
        }
    }
    let mut map = Map::new(g).with_hierarchy(pool).with_pinned_set(pinned);
    if g.meta()["region"].is_null() {
        map = map.with_region(path.file_stem().unwrap().to_str().unwrap());
    }
    let key = "local-car-api-measurement";
    let app = Arc::new(App::of(map).with_keys(vec![key.into()]));
    app.warm();
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        let path = format!("/v1/{}", case["endpoint"].as_str().unwrap());
        let mut request = if case.get("body").is_some() {
            Request::post(path)
        } else {
            Request::get(path)
        };
        if case["internal"] != false {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let request = request
            .header("content-type", "application/json")
            .body(case.get("body").map_or(Body::empty(), |b| Body::from(b.to_string())))?;
        let response = router(app.clone()).oneshot(request).await?;
        let status = response.status().as_u16();
        let raw = to_bytes(response.into_body(), 1 << 26).await?;
        println!("{}", json!({"status":status,"raw":std::str::from_utf8(&raw)?}));
        io::stdout().flush()?;
    }
    Ok(())
}
