//! Offline loop quality and full response-shaping benchmark; bench/loops.py drives it.
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Params},
    crossings, graph, kinds,
    loops::{self, Target},
    plan, route,
    search::Search,
    snap::Snapper,
};
use std::{
    collections::BTreeMap,
    io::{self, BufRead},
    path::Path,
    time::Instant,
};

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let g = graph::load(Path::new(&path))?;
    eprintln!("graph metadata: {}", g.meta());
    if std::env::args().any(|arg| arg == "--endpoint") {
        let app = sidewinder_server::App::new(Box::leak(Box::new(g)));
        for line in io::stdin().lock().lines() {
            let input: Value = serde_json::from_str(&line?)?;
            // bench/loops.py's case, as a 1.0.0 loop request (Explore, as the core bench plans).
            let mode = if input["profile"] == "foot" { "walk" } else { "bike" };
            let mut request = json!({"from": input["start"], "mode": mode, "profile": "explore", "seed": input["seed"]});
            match input["distance"].as_f64() {
                Some(d) => request["distance"] = json!(d),
                None => request["duration"] = input["time"].clone(),
            }
            let body: sidewinder_server::LoopBody = sidewinder_server::street::read(request)?;
            let began = Instant::now();
            let result = app.loop_route(&body);
            let mut out = json!({"endpoint":true,"request":input,"ms":began.elapsed().as_secs_f64()*1000.0});
            match result {
                Ok(r) => {
                    out["distance"] = r["distance"].clone();
                    out["time"] = r["duration"].clone();
                    out["settled"] = r["meta"]["work"].clone();
                }
                Err(e) => {
                    out["error"] = json!(e.code);
                }
            }
            println!("{out}");
        }
        return Ok(());
    }
    let snapper = Snapper::new(&g);
    let crossings = crossings::Index::from_graph(&g);
    let metrics: Vec<_> = ["bike", "foot"]
        .iter()
        .map(|p| Metric::cached(&g, Params::for_request(p, "wander", false, false, "any", false, false).unwrap()))
        .collect();
    let mut search = Search::new(&g);
    for line in io::stdin().lock().lines() {
        let input: Value = serde_json::from_str(&line?)?;
        let mode = input["profile"].as_str().unwrap();
        let m = &metrics[usize::from(mode == "foot")];
        let start = [input["start"][0].as_f64().unwrap(), input["start"][1].as_f64().unwrap()];
        let target = if let Some(d) = input["distance"].as_f64() {
            Target::Distance(d)
        } else {
            Target::Time(input["time"].as_f64().unwrap())
        };
        let seed = input["seed"].as_i64().unwrap();
        let began = Instant::now();
        let Some(snap) = snapper.snap(&g, m, start, plan::SNAP_M) else {
            println!("{}", json!({"request":input,"error":"not_near","ms":began.elapsed().as_secs_f64()*1000.0}));
            continue;
        };
        let result = loops::plan(&g, m, &snapper, &mut search, &snap, target, seed);
        let mut out = json!({"request":input});
        let busy = |r: &route::Route| r.pieces.iter().filter(|p| g.way_of(p.de).level == kinds::BUSY).map(|p| p.len).sum::<f64>();
        let area_busy = |r: &route::Route| {
            r.pieces
                .iter()
                .filter(|p| g.area((p.de >> 1) as usize) & graph::AREA_BUSY != 0)
                .map(|p| p.len)
                .sum::<f64>()
        };
        match result {
            Ok(Some(r)) => {
                let shaped = sidewinder_server::shape(&g, m, std::slice::from_ref(&r), &crossings);
                out["ms"] = json!(began.elapsed().as_secs_f64() * 1000.0);
                out["distance"] = json!(r.distance);
                out["time"] = json!(r.time);
                out["error_fraction"] = json!(target.measure(&r) / target.value() - 1.0);
                out["reuse"] = json!(loops::reuse(&g, &r, &snap));
                out["settled"] = json!(r.settled);
                if seed == 0 && !input["warmup"].as_bool().unwrap_or(false) {
                    let again = loops::plan(&g, m, &snapper, &mut search, &snap, target, seed)
                        .expect("repeat completes")
                        .expect("repeat succeeds");
                    out["deterministic"] =
                        json!(r.coords == again.coords && r.distance == again.distance && r.time == again.time && r.settled == again.settled);
                }
                let mut edges = BTreeMap::<u32, f64>::new();
                for p in &r.pieces {
                    *edges.entry(p.de >> 1).or_default() += p.len;
                }
                out["edges"] = json!(edges);
                out["busy_m"] = json!(busy(&r));
                out["busy_area_m"] = json!(area_busy(&r));
                out["closed"] =
                    json!(shaped["geometry"]["coordinates"].as_array().unwrap().first() == shaped["geometry"]["coordinates"].as_array().unwrap().last());
                // Explore to the loop's farthest point: same start, neighbourhood,
                // mode and scale, using the actual point-to-point capped planner.
                let far = r
                    .coords
                    .iter()
                    .max_by(|a, b| graph::haversine(start, **a).total_cmp(&graph::haversine(start, **b)))
                    .unwrap();
                if let Some(dst) = snapper.snap(&g, m, *far, 500.0) {
                    let mut planner = plan::Planner::new(&g, m, &snapper);
                    if let Ok(base) = planner.plan_capped(snap.point, dst.point) {
                        out["paired_busy_m"] = json!(busy(&base));
                        out["paired_distance"] = json!(base.distance);
                    }
                }
            }
            Ok(None) => {
                out["error"] = json!("no_route");
                out["ms"] = json!(began.elapsed().as_secs_f64() * 1000.0);
            }
            Err(e) => {
                out["error"] = json!(format!("{e:?}"));
                out["ms"] = json!(began.elapsed().as_secs_f64() * 1000.0);
            }
        }
        // A separate, fixed point-to-point sample, independent of the chosen
        // loop: five compass directions at one third of the requested length.
        let heading = seed as f64 * 2.399963229728653;
        let dest = loops::destination(start, target.estimated_metres(mode == "foot") / 3.0, heading);
        let mut planner = plan::Planner::new(&g, m, &snapper);
        if let Ok(base) = planner.plan_capped(start, dest) {
            out["baseline_distance"] = json!(base.distance);
            out["baseline_busy_m"] = json!(busy(&base));
            out["baseline_busy_area_m"] = json!(area_busy(&base));
        }
        println!("{out}");
    }
    Ok(())
}
