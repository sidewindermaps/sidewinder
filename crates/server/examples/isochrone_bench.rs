//! Time /v1/isochrone through the HTTP handler and measure its answers.
//! cargo run --release -p sidewinder-server --example isochrone_bench -- GRAPH OUT_DIR < cases.jsonl
//! A case is {"name": ..., "body": {...}}. Prints one line per case: the median
//! of five warm calls' ms, settled, the answer's KB, whether it's `complete`,
//! and per band its polygons, holes and points; writes each answer to OUT_DIR/<name>.geojson as a
//! FeatureCollection (one feature per band) for a look and a validity check.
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
    let args: Vec<String> = std::env::args().collect();
    let path = Path::new(&args[1]);
    let out = Path::new(&args[2]);
    std::fs::create_dir_all(out)?;
    let g = Box::leak(Box::new(graph::load(path)?));
    let mut map = Map::new(g);
    if landmarks::path_for(path).exists() {
        let loaded = landmarks::load_all(&landmarks::path_for(path), g)?;
        map = map.with_landmarks(loaded.sets).with_tiles(loaded.tiles);
    }
    if std::env::var_os("LAZY").is_some() {
        map = map.with_lazy_weights();
    }
    let app = Arc::new(App::of(map).with_workers(1));
    app.warm();
    println!("case,ms,settled,kb,complete,bands");
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        let mut times = Vec::new();
        let mut last = (0u16, Vec::new());
        for call in 0..6 {
            let request = Request::post("/v1/isochrone")
                .header("content-type", "application/json")
                .body(Body::from(case["body"].to_string()))?;
            let started = Instant::now();
            let response = router(app.clone()).oneshot(request).await?;
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 1 << 28).await?.to_vec();
            if call > 0 {
                times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            last = (status, bytes);
        }
        times.sort_by(f64::total_cmp);
        let answer: Value = serde_json::from_slice(&last.1)?;
        let name = case["name"].as_str().unwrap_or("case");
        if last.0 != 200 {
            println!("{name},{:.1},,,,{} {}", times[2], last.0, answer["code"]);
            continue;
        }
        let mut summary = Vec::new();
        let mut features = Vec::new();
        for band in answer["bands"].as_array().unwrap() {
            let polygons = band["area"]["coordinates"].as_array().unwrap();
            let holes: usize = polygons.iter().map(|p| p.as_array().unwrap().len() - 1).sum();
            let points: usize = polygons.iter().flat_map(|p| p.as_array().unwrap()).map(|r| r.as_array().unwrap().len()).sum();
            summary.push(format!("{}s: {} polygons {} holes {} points", band["duration"], polygons.len(), holes, points));
            features.push(json!({"type": "Feature", "properties": {"duration": band["duration"]}, "geometry": band["area"]}));
        }
        std::fs::write(
            out.join(format!("{name}.geojson")),
            json!({"type": "FeatureCollection", "features": features}).to_string(),
        )?;
        println!(
            "{name},{:.1},{},{:.1},{},{}",
            times[2],
            answer["meta"]["work"],
            last.1.len() as f64 / 1024.0,
            answer["complete"],
            summary.join("; ")
        );
    }
    Ok(())
}
