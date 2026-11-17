//! Request overlay resolution, lookup candidates and search, without sockets.
//! cargo run --release -p sidewinder-server --example heads_bench -- GRAPH
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Overlay, Params},
    geo, graph, landmarks,
    plan::Planner,
    snap::Snapper,
};
use sidewinder_server::{App, Map};
use std::{collections::HashMap, hint::black_box, path::Path, sync::Arc, time::Instant};

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let path = Path::new(&path);
    let g = Box::leak(Box::new(graph::load(path)?));
    let loaded = landmarks::load_all(&landmarks::path_for(path), g)?;
    let m = Metric::cached(g, Params::builtin("safer", None)?)
        .with_landmarks(&loaded.sets)
        .with_tiles(&loaded.tiles);
    anyhow::ensure!(m.alt.is_some() || m.tiles.is_some(), "Calm needs accepted landmarks");
    let snapper = Snapper::new(g);
    let (a, b) = ([-90.3245, 38.6128], [-90.2555, 38.6075]);
    let base = Planner::new(g, &m, &snapper).plan_capped(a, b)?;
    let points: Vec<_> = (0..64)
        .map(|i| {
            let p = &base.pieces[i * base.pieces.len() / 64];
            let pts = g.edge_points((p.de >> 1) as usize);
            let pair = &pts[(pts.len() / 2).saturating_sub(1)..];
            geo::interpolate(
                [graph::to_deg(pair[0][0]), graph::to_deg(pair[0][1])],
                [graph::to_deg(pair[1][0]), graph::to_deg(pair[1][1])],
                0.5,
            )
        })
        .collect();
    let resolve = || -> Vec<(u32, f32)> {
        points
            .iter()
            .flat_map(|&p| snapper.within_radius(g, &m, p, 15.0).into_iter().map(|e| (e, 120.0)))
            .collect()
    };
    let mut resolution = Vec::new();
    for _ in 0..101 {
        let t = Instant::now();
        black_box(Overlay::new(resolve()));
        resolution.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let pairs = resolve();
    let mut combined = HashMap::<u32, f32>::new();
    for &(e, p) in &pairs {
        *combined.entry(e).or_default() += p;
    }
    let mut sorted: Vec<_> = combined.iter().map(|(&e, &p)| (e, p)).collect();
    sorted.sort_unstable_by_key(|&(e, _)| e);
    let mut lookups = Vec::new();
    for hit_every in [2, 100] {
        let mut seed = 0x12345678u32;
        let queries: Vec<_> = (0..1_000_000)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if i % hit_every == 0 {
                    sorted[seed as usize % sorted.len()].0
                } else {
                    seed % (g.n_edges() as u32)
                }
            })
            .collect();
        let mut vec_times = Vec::new();
        let mut hash_times = Vec::new();
        for round in 0..12 {
            for kind in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let mut sum = 0.0;
                for &e in &queries {
                    sum += if kind == 0 {
                        sorted.binary_search_by_key(&black_box(e), |&(e, _)| e).map_or(0.0, |i| sorted[i].1)
                    } else {
                        combined.get(&black_box(e)).copied().unwrap_or(0.0)
                    };
                }
                black_box(sum);
                let ns = t.elapsed().as_nanos() as f64 / queries.len() as f64;
                if kind == 0 { vec_times.push(ns) } else { hash_times.push(ns) }
            }
        }
        lookups.push(json!({"hit_percent":100/hit_every,"sorted_ns":median(vec_times),"hash_ns":median(hash_times)}));
    }
    let overlay = m.with_overlay(Arc::new(Overlay::new(pairs)));
    let mut searches = Vec::new();
    for (name, metric) in [("base", &m), ("64 heads-ups", &overlay)] {
        let mut planner = Planner::new(g, metric, &snapper);
        let mut times = Vec::new();
        let mut settled = 0;
        for _ in 0..31 {
            let t = Instant::now();
            let r = planner.plan_capped(a, b)?;
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            settled = r.settled;
        }
        searches.push(json!({"name":name,"ms":median(times),"settled":settled}));
    }
    let app = App::of(Map::new(g).with_landmarks(loaded.sets).with_tiles(loaded.tiles));
    let request = json!({"waypoints":[a,b]});
    let before = app
        .route(&sidewinder_server::street::read(request.clone())?)
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let mut example = Value::Null;
    for piece in base.pieces.iter().skip(1).take(base.pieces.len().saturating_sub(2)) {
        let way = g.way_of(piece.de);
        let name = g.name(way.name);
        if name.is_empty() {
            continue;
        }
        let pts = g.edge_points((piece.de >> 1) as usize);
        let pair = &pts[(pts.len() / 2).saturating_sub(1)..];
        let point = geo::interpolate(
            [graph::to_deg(pair[0][0]), graph::to_deg(pair[0][1])],
            [graph::to_deg(pair[1][0]), graph::to_deg(pair[1][1])],
            0.5,
        );
        let mut body = request.clone();
        body["avoid"] = json!([{"id":"stl-example","point":point,"penalty":120}]);
        let after = app
            .route(&sidewinder_server::street::read(body.clone())?)
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let still_on_street = after["steps"].as_array().unwrap().iter().any(|s| s["street"].as_str() == Some(name));
        if after["avoid"]["used"] == json!([]) && after["geometry"]["coordinates"] != before["geometry"]["coordinates"] && !still_on_street {
            example = json!({"request":body,"street":name,"before_distance":before["distance"],"after_distance":after["distance"],"avoid":after["avoid"]});
            break;
        }
    }
    anyhow::ensure!(!example.is_null(), "no named-street avoidance example found");
    println!(
        "{}",
        json!({"resolution_ms":median(resolution),"matched_stretches":sorted.len(),"lookup":lookups,"search":searches,"example":example})
    );
    Ok(())
}
