//! Health through axum without a socket. See local benchmarks for comparisons.
//! cargo run --release -p sidewinder-server --example health_bench -- GRAPH...
//! --no-resident isolates serialization; --cell=0.005 enlarges coverage using
//! the actual junctions. Neither option changes any map file.
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_server::{App, Coverage, Map, router};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut no_resident = false;
    let mut cell = None;
    let mut paths = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--no-resident" {
            no_resident = true;
        } else if let Some(value) = arg.strip_prefix("--cell=") {
            let value: f64 = value.parse()?;
            anyhow::ensure!(value.is_finite() && value > 0.0, "cell must be positive");
            cell = Some(value);
        } else {
            anyhow::ensure!(!arg.starts_with('-'), "unknown option {arg}");
            paths.push(arg);
        }
    }
    anyhow::ensure!(!paths.is_empty(), "supply at least one graph");
    let mut app: Option<App> = None;
    for path in &paths {
        let path = Path::new(path);
        let g = Box::leak(Box::new(graph::load(path)?));
        let mut map = Map::new(g).with_lazy_weights();
        if g.meta()["region"].is_null() {
            map = map.with_region(&path.file_stem().unwrap().to_string_lossy());
        }
        if !no_resident {
            map = map.with_pinned_set(graph::pinned_set(path)?.0.into_iter().map(|(_, s)| s).collect());
        }
        if let Some(cell) = cell {
            map = map.with_coverage(Coverage::of(g, cell));
        }
        app = Some(match app {
            None => App::of(map),
            Some(a) => a.with_map(map),
        });
    }
    let app = Arc::new(app.unwrap());
    app.warm();
    let service = router(app);
    for query in ["", "?coverage=0"] {
        let mut timings = Vec::new();
        let mut size = 0;
        let mut resident = Vec::new();
        // One untimed request, then 20 samples. Time the handler and body
        // collection, excluding request construction and JSON parsing.
        for call in 0..=20 {
            let request = Request::get(format!("/v1/health{query}")).body(Body::empty())?;
            let service = service.clone();
            let started = Instant::now();
            let response = service.oneshot(request).await?;
            anyhow::ensure!(response.status().is_success(), "{}", response.status());
            let bytes = to_bytes(response.into_body(), 64 << 20).await?;
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            size = bytes.len();
            if call > 0 {
                timings.push(ms);
            }
            if call == 0 {
                let answer: Value = serde_json::from_slice(&bytes)?;
                resident = answer["maps"].as_array().unwrap().iter().map(|m| m["resident"].clone()).collect();
            }
        }
        let mut sorted = timings.clone();
        sorted.sort_by(f64::total_cmp);
        println!(
            "{}",
            json!({
                "query": query, "bytes": size, "calls": 20,
                "median_ms": (sorted[9] + sorted[10]) / 2.0,
                "p95_ms": sorted[18], "samples_ms": timings,
                "resident": resident, "no_resident": no_resident, "cell": cell,
            })
        );
    }
    Ok(())
}
