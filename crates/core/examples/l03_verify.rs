//! L03 review driver with an optional heuristic-free oracle; JSON lines on stdin.
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Params},
    graph, landmarks, plan, route,
    search::Search,
    snap::Snapper,
};
use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

fn main() -> Result<()> {
    let path = std::env::args().nth(1).unwrap();
    let g = graph::load(Path::new(&path))?;
    let load_start = Instant::now();
    let loaded = landmarks::load_all(&landmarks::path_for(Path::new(&path)), &g)?;
    eprintln!(
        "L03 load {:.3} ms; {} catalogs, {} tables, {} bytes",
        load_start.elapsed().as_secs_f64() * 1000.0,
        loaded.tiles.len(),
        loaded.tiles.iter().map(|c| c.tables().len()).sum::<usize>(),
        loaded.tiles.iter().map(|c| c.bytes()).sum::<usize>()
    );
    let sets = loaded.sets;
    let snapper = Snapper::new(&g);
    let mut search = Search::new(&g);
    let mut metrics = HashMap::new();
    println!("{}", json!({"ready":true,"nodes":g.n_nodes(),"edges":g.n_edges()}));
    io::stdout().flush()?;
    for line in io::stdin().lock().lines() {
        let q: Value = serde_json::from_str(&line?)?;
        let p = Params::builtin(q["model"].as_str().unwrap(), q["params"].as_str())?;
        let key = format!("{}:{}:{}", serde_json::to_string(&p)?, q["lazy"], q["oracle"]);
        let t = Instant::now();
        let m = metrics.entry(key).or_insert_with(|| {
            Arc::new(
                if q["lazy"] == true {
                    Metric::lazy(&g, p.clone())
                } else {
                    Metric::new(&g, p.clone())
                }
                .with_landmarks(&sets)
                .with_tiles(&loaded.tiles),
            )
        });
        let m = Arc::get_mut(m).unwrap();
        if q["oracle"] == true {
            m.min_per_m = 0.0;
            m.alt = None;
            m.tiles = None;
        }
        let metric_ms = t.elapsed().as_secs_f64() * 1000.0;
        let pts: Vec<[f64; 2]> = serde_json::from_value(q["points"].clone())?;
        let t = Instant::now();
        let (Some(a), Some(b)) = (snapper.snap(&g, m, pts[0], 500.0), snapper.snap(&g, m, pts[1], 500.0)) else {
            println!("{}", json!({"error":"snap"}));
            io::stdout().flush()?;
            continue;
        };
        let snap_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let result = if q["capped"] == true {
            plan::capped(&mut search, &g, m, &a, &b, |p| {
                Arc::new(Metric::lazy(&g, p).with_landmarks(&sets).with_tiles(&loaded.tiles))
            })
            .map(|(r, _)| r)
        } else {
            search.route(&g, m, &a, &b).map(|f| route::assemble(&g, m, &f, &a, &b))
        };
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let row = match result {
            Some(r) => {
                json!({"weight":r.weight,"distance":r.distance,"time":r.time,"des":r.pieces.iter().map(|s|s.de).collect::<Vec<_>>(),"settled":r.settled,"ms":ms,"snap_ms":snap_ms,"metric_ms":metric_ms,"alt":landmarks::fit(&sets,&p)})
            }
            None => json!({"error":"route","gave_up":search.gave_up,"ms":ms}),
        };
        println!("{row}");
        io::stdout().flush()?;
    }
    Ok(())
}
