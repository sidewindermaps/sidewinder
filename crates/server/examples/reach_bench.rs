//! cargo run --release -p sidewinder-server --example reach_bench -- path/to/missouri.byway
//! A 200-point city grid and 50 points along a group ride, with a chaser off its route.
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_server::{App, RouteBody, router};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;

fn ride_points(app: &App) -> anyhow::Result<(Vec<[f64; 2]>, [f64; 2])> {
    // Tower Grove Park to Union Station, with the chaser west of the park.
    let body: RouteBody = sidewinder_server::street::read(json!({
        "waypoints": [[-90.2555, 38.6075], [-90.2076, 38.6272]], "mode": "bike", "profile": "safer"
    }))?;
    let r = app.route(&body).map_err(|e| anyhow::anyhow!("route: {}", e.message))?;
    let coords: Vec<[f64; 2]> = r["geometry"]["coordinates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()])
        .collect();
    let mut distances = vec![0.0];
    for segment in coords.windows(2) {
        distances.push(distances.last().unwrap() + graph::haversine(segment[0], segment[1]));
    }
    let length = *distances.last().unwrap();
    eprintln!("group ride: {} m by route, {length:.1} m along its line", r["distance"]);
    anyhow::ensure!((7000.0..=8000.0).contains(&length), "the group ride must be 7-8 km");
    let points = (0..50)
        .map(|i| {
            let distance = length * f64::from(i) / 49.0;
            let end = distances.partition_point(|&d| d < distance).clamp(1, coords.len() - 1);
            let fraction = (distance - distances[end - 1]) / (distances[end] - distances[end - 1]);
            let (a, b) = (coords[end - 1], coords[end]);
            [a[0] + fraction * (b[0] - a[0]), a[1] + fraction * (b[1] - a[1])]
        })
        .collect();
    let from: [f64; 2] = [-90.2730, 38.6075];
    // Project onto each segment to measure the chaser's distance off the route.
    let nearest = coords
        .windows(2)
        .map(|s| {
            let scale = from[1].to_radians().cos();
            let (dx, dy) = ((s[1][0] - s[0][0]) * scale, s[1][1] - s[0][1]);
            let t = (((from[0] - s[0][0]) * scale * dx + (from[1] - s[0][1]) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            let point = [s[0][0] + t * (s[1][0] - s[0][0]), s[0][1] + t * (s[1][1] - s[0][1])];
            graph::haversine(from, point)
        })
        .fold(f64::INFINITY, f64::min);
    eprintln!("group ride: 50 points, {:.1} m apart; chaser {nearest:.1} m off the route", length / 49.0);
    anyhow::ensure!((1000.0..=2000.0).contains(&nearest), "the chaser must be 1-2 km off the group ride");
    Ok((points, from))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("a graph path");
    let g = Box::leak(Box::new(graph::load(Path::new(&path))?));
    let app = Arc::new(App::new(g).with_workers(1));
    let spread: Vec<_> = (0..200)
        .map(|i| [-90.36 + f64::from(i % 20) * 0.175 / 19.0, 38.52 + f64::from(i / 20) * 0.24 / 9.0])
        .collect();
    let (ride, chaser) = ride_points(&app)?;
    println!("set,profile,maxTime,call,wall_ms,engine_ms,settled,reached");
    for (set, points, from) in [("spread", spread, [-90.2432, 38.6036]), ("ride", ride, chaser)] {
        for mode in ["bike", "walk"] {
            for seconds in [900, 1800, 3600] {
                let body = json!({"from": from, "to": points, "mode": mode, "profile": "safer", "maxDuration": seconds}).to_string();
                // The first call warms the metric, graph pages and pooled tree.
                for call in 0..=5 {
                    let req = Request::post("/v1/matrix")
                        .header("content-type", "application/json")
                        .body(Body::from(body.clone()))?;
                    let start = Instant::now();
                    let response = router(app.clone()).oneshot(req).await?;
                    anyhow::ensure!(response.status().is_success(), "reach failed: {}", response.status());
                    let bytes = to_bytes(response.into_body(), 1 << 20).await?;
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    let r: Value = serde_json::from_slice(&bytes)?;
                    let reached = r["points"].as_array().unwrap().iter().filter(|p| !p.is_null()).count();
                    println!("{set},{mode},{seconds},{call},{ms:.1},{},{},{reached}", r["meta"]["ms"], r["meta"]["work"]);
                }
            }
        }
    }
    Ok(())
}
