//! Audit isochrone widening independently of the HTTP handler.
//! cargo run --release -p sidewinder-server --example review_isochrone_work -- GRAPH [OUT_DIR] < cases.jsonl
//! Input: {"name":...,"body": ISOCHRONE_BODY}. No avoid overlays in this probe.
//! Runs the handler's own search and sampling (`isochrone::timed`) and prints
//! the settled count and estimated unsettled share at each widening, the
//! in-time points drawn on the search's lower bound and on the fastest time
//! (Calm's distance cap), and the work; writes the polygons to OUT_DIR.
use serde_json::{Value, json};
use sidewinder_core::{cost::Metric, graph, isochrone::areas, plan, search::Tree, snap::Snapper};
use sidewinder_server::{
    IsochroneBody,
    isochrone::{BIKE, FOOT, timed},
};
use std::{
    io::{self, BufRead},
    path::Path,
    time::Instant,
};

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let g = graph::load(Path::new(&args[1]))?;
    let snapper = Snapper::new(&g);
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        anyhow::ensure!(case["body"]["avoid"].is_null(), "this probe does not resolve avoid overlays");
        let body: IsochroneBody = sidewinder_server::street::read(case["body"].clone())?;
        let mut p = body.street().params.clone();
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let shape = if p.foot { FOOT } else { BIKE };
        let longest = body.bands.iter().copied().fold(0.0, f64::max) as f32;
        let m = Metric::lazy(&g, p);
        let direct = (m.p.detour_cap > 0.0).then(|| plan::direct_params(&m)).flatten().map(|d| Metric::lazy(&g, d));
        let Some(src) = snapper.snap(&g, &m, [body.from[0], body.from[1]], 500.0) else {
            println!("{}", json!({"name": case["name"], "error": "not_near"}));
            continue;
        };
        let (mut fwd, mut aux) = (Tree::new(&g), Tree::new(&g));
        let started = Instant::now();
        let timing = timed(&g, &m, direct.as_ref(), &src, longest, &shape, &mut fwd, &mut aux).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let search_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        let bands: Vec<f32> = body.bands.iter().map(|b| *b as f32).collect();
        let polygons = areas(&timing.points, &timing.runs, &timing.beside, &bands, &shape);
        let draw_ms = started.elapsed().as_secs_f64() * 1000.0;
        if let Some(dir) = args.get(2) {
            std::fs::create_dir_all(dir)?;
            let features: Vec<_> = polygons
                .into_iter()
                .enumerate()
                .map(|(b, p)| json!({"type":"Feature", "properties":{"time":body.bands[b]}, "geometry":{"type":"MultiPolygon","coordinates":p}}))
                .collect();
            let name = case["name"].as_str().unwrap_or("case");
            std::fs::write(
                Path::new(dir).join(format!("{name}.geojson")),
                json!({"type":"FeatureCollection","features":features}).to_string(),
            )?;
        }
        let stages: Vec<Value> = timing
            .stages
            .iter()
            .map(|&(settled, share)| json!({"settled": settled, "share": share}))
            .collect();
        println!(
            "{}",
            json!({
                "name": case["name"],
                "stages": stages,
                "tree_settled": fwd.settled,
                "settled": timing.settled,
                "bounded": timing.sampled.bounded,
                "fastest": timing.sampled.fastest,
                "unsettled": timing.sampled.unsettled,
                "complete": timing.complete(),
                "work": timing.sampled.work,
                "points": timing.points.len(),
                "search_ms": search_ms,
                "draw_ms": draw_ms,
            })
        );
    }
    Ok(())
}
