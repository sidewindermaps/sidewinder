//! Offline /v1/sketch bench. Real Axum router, JSON, auth, worker and shaping;
//! no listener or network. bench/sketch.py creates synthetic requests.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sidewinder_core::{cost::Metric, graph, plan::Planner, search::Search, sketch, snap::Snapper};
use sidewinder_server::{App, RouteBody};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};
use tower::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let g = Box::leak(Box::new(graph::load(Path::new(&path))?));
    eprintln!("metadata: {}", g.meta());
    let app = Arc::new(App::new(g).with_keys(vec!["offline-bench".into()]));
    app.warm();
    let snapper = Snapper::new(g);
    let mut search = Search::new(g);
    for input in io::stdin().lock().lines() {
        let input: Value = serde_json::from_str(&input?)?;
        let body = &input["body"];
        // The request's street choice, in the API's names.
        let mut choice = body.as_object().cloned().unwrap_or_default();
        let params = sidewinder_server::street::choice(&mut choice, sidewinder_server::street::Endpoint::Sketch, None)?.params;
        let m = Metric::lazy(g, app.maps()[0].model(&params));
        if input["op"] == "source" {
            let points: Vec<[f64; 2]> = serde_json::from_value(body["waypoints"].clone())?;
            let mut planner = Planner::new(g, &m, &snapper);
            match planner.plan_capped(points[0], points[1]) {
                Ok(route) => println!("{}", json!({"line":route.coords,"distance":route.distance})),
                Err(e) => println!("{}", json!({"error":e.to_string()})),
            }
        } else {
            let mut times = Vec::new();
            let mut answer = Value::Null;
            let mut deterministic = true;
            let mut status = 0;
            for _ in 0..input["repeat"].as_u64().unwrap_or(1) {
                let started = Instant::now();
                let req = Request::post("/v1/sketch")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer offline-bench")
                    .body(Body::from(body.to_string()))?;
                let response = sidewinder_server::router(app.clone()).oneshot(req).await?;
                status = response.status().as_u16();
                let bytes = to_bytes(response.into_body(), 16 << 20).await?;
                times.push(started.elapsed().as_secs_f64() * 1000.0);
                let mut next: Value = serde_json::from_slice(&bytes)?;
                if next.get("meta").is_some() {
                    next["meta"]["ms"] = json!(0);
                }
                if !answer.is_null() && next != answer {
                    deterministic = false;
                }
                answer = next;
            }
            let mut output = json!({"status":status,"answer":answer,"ms":times,"deterministic":deterministic});
            // Untimed comparator: the requested profile's ordinary route between
            // the original stroke endpoints, including its normal instructions.
            // Keep failures too; a same-point loop has no useful per-km baseline.
            let points: Vec<[f64; 2]> = serde_json::from_value(body["line"].clone())?;
            let mut reference = json!({"waypoints": [points[0], points.last().unwrap()]});
            for key in ["mode", "profile", "preferences", "modifiers"] {
                if let Some(v) = body.get(key) {
                    reference[key] = v.clone();
                }
            }
            let reference: RouteBody = sidewinder_server::street::read(reference)?;
            output["endpoint_gap_m"] = json!(graph::haversine(points[0], *points.last().unwrap()));
            output["reference"] = match app.route(&reference) {
                Ok(route) => {
                    let distance = route["distance"].as_f64().unwrap();
                    let steps = route["steps"].as_array().unwrap().len();
                    json!({"distance": distance, "steps": steps,
                        "steps_per_km": if distance >= 1.0 { Some(steps as f64 * 1000.0 / distance) } else { None },
                        "coords": route["geometry"]["coordinates"]})
                }
                Err(e) => json!({"error": e.code}),
            };
            if status == 200 {
                output["steps_per_km"] = json!(answer["steps"].as_array().unwrap().len() as f64 * 1000.0 / answer["distance"].as_f64().unwrap());
                let start = snapper.snap(g, &m, points[0], 500.0).unwrap();
                let end = if sketch::is_closed(&points) {
                    start
                } else {
                    snapper.snap(g, &m, *points.last().unwrap(), 500.0).unwrap()
                };
                let fit = sketch::fit(g, &m, &snapper, &mut search, &points, &start, &end).unwrap().unwrap();
                output["reuse"] = json!(sketch::reuse(g, &fit.route, &start, &end));
                output["ordered150"] = json!(sketch::ordered(&points, &fit.route.coords, 150.0));
                output["ordered300"] = json!(sketch::ordered(&points, &fit.route.coords, 300.0));
                output["core_coords"] = json!(fit.route.coords);
                output["busy_m"] = json!(
                    fit.route
                        .pieces
                        .iter()
                        .filter(|p| g.way_of(p.de).level == sidewinder_core::kinds::BUSY)
                        .map(|p| p.len)
                        .sum::<f64>()
                );
            }
            println!("{output}");
        }
        io::stdout().flush()?;
    }
    Ok(())
}
