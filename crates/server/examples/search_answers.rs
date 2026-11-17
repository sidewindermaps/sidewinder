//! Exercise the real pooled API paths in process, without opening ports.
//! search_answers GRAPH > answers.json (300 reach + 300 detour requests).
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
    snap::Snapper,
};
use sidewinder_server::{App, DetoursBody, MatrixBody};
use std::path::Path;
fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("graph")?;
    let g = Box::leak(Box::new(graph::load(Path::new(&path))?));
    let app = App::new(g).with_workers(1);
    let points: Vec<_> = (0..200)
        .map(|i| [-90.36 + f64::from(i % 20) * 0.175 / 19.0, 38.52 + f64::from(i / 20) * 0.24 / 9.0])
        .collect();
    let m = Metric::lazy(g, Params::builtin("safer", None)?);
    let snapper = Snapper::new(g);
    let starts: Vec<_> = points.iter().filter_map(|&p| snapper.snap(g, &m, p, 1000.0).map(|s| s.point)).collect();
    anyhow::ensure!(starts.len() >= 150, "too few street origins");
    let clean = |r: Result<Value, sidewinder_server::Problem>| -> Value {
        match r {
            Ok(mut v) => {
                v["meta"].as_object_mut().unwrap().remove("ms");
                v
            }
            Err(e) => json!({"error":e.message,"status":e.status,"code":e.code}),
        }
    };
    let mut rows = Vec::new();
    for i in 0..300 {
        if i % 100 == 0 {
            eprintln!("API request {i}/300");
        }
        let from = starts[i % starts.len()];
        let to = starts[(i * 31 + 73) % starts.len()];
        let mode = if i % 2 == 0 { "bike" } else { "walk" };
        let profile = [if mode == "bike" { "safer" } else { "chill" }, "direct", "explore"][i % 3];
        let body: MatrixBody =
            sidewinder_server::street::read(json!({"from":from,"to":points,"mode":mode,"profile":profile,"maxDuration":([900,1800,3600][i%3])}))?;
        let reach = clean(app.matrix(&body));
        let body: DetoursBody =
            sidewinder_server::street::read(json!({"from":from,"to":to,"stops":points,"mode":mode,"profile":profile,"maxExtraDuration":([300,600,900][i%3])}))?;
        rows.push(json!({"id":i,"reach":reach,"detours":clean(app.detours(&body))}));
    }
    println!("{}", json!(rows));
    Ok(())
}
