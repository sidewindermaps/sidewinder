//! How much of the exact in-time area a cost cap keeps (/v1/isochrone's `CAP`).
//! cargo run --release -p sidewinder-server --example isochrone_cap_study -- GRAPH LNG LAT MODE PROFILE [cargo|newrider|hills]
//!
//! Runs the uncapped time-bounded tree to 1,800 s (the whole search /v1/reach
//! would need), samples every reached street every 25 m (13 on foot), and puts
//! each point's exact answer in a 75 m cell (40 m on foot). For 600, 1,200 and
//! 1,800 s and caps of 1.5 to 4 times the cost of the first direction settled
//! at the time bound, prints the share of in-time cells a capped search keeps
//! (answers cheaper than the cap are final, so the same) and what it settles.
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::geo::{haversine, interpolate, to_deg};
use sidewinder_core::graph;
use sidewinder_core::search::{Snap, Tree};
use sidewinder_core::snap::Snapper;
use std::collections::HashMap;
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let g = Box::leak(Box::new(graph::load(Path::new(&a[1]))?));
    let from = [a[2].parse::<f64>()?, a[3].parse::<f64>()?];
    let (mode, profile) = (a[4].as_str(), a[5].as_str());
    let setting = a.get(6).map_or("none", String::as_str);
    let hills = if setting == "hills" { "avoid" } else { "any" };
    let p = Params::for_request(mode, profile, setting == "newrider", setting == "cargo", hills, false, false)?;
    let foot = p.foot;
    let m = Metric::new(g, p);
    let src = Snapper::new(g).snap(g, &m, from, 500.0).expect("a street near the start");
    let cell = if foot { 40.0 } else { 75.0 };
    let (dy, dx) = (cell / 111_320.0, cell / (111_320.0 * from[1].to_radians().cos()));
    let mut tree = Tree::new(g);
    tree.forward_time(g, &m, &src, 1800.0);
    let mut costs: Vec<f32> = tree.reached().map(|(_, v)| v.0).collect();
    costs.sort_by(f32::total_cmp);
    let physical = |id: u32| if !foot && g.has_via_bans() { g.physical::<true>(id) } else { id };
    let mut edges: Vec<u32> = tree
        .reached()
        .map(|(id, _)| physical(id) >> 1)
        .filter(|&e| (e as usize) < g.n_edges())
        .collect();
    edges.sort_unstable();
    edges.dedup();
    // (cell, cost, seconds) for points along every reached street.
    let mut samples: Vec<((i64, i64), f32, f32)> = Vec::new();
    for &e in &edges {
        let pts: Vec<[f64; 2]> = g.edge_points(e as usize).iter().map(|q| [to_deg(q[0]), to_deg(q[1])]).collect();
        let lens: Vec<f64> = pts.windows(2).map(|w| haversine(w[0], w[1])).collect();
        let total: f64 = lens.iter().sum::<f64>().max(1e-9);
        let n = (total / (cell / 3.0)).ceil().max(1.0) as usize;
        let (mut seg, mut before) = (0usize, 0.0);
        for k in 0..=n {
            let along = total * k as f64 / n as f64;
            while seg + 1 < lens.len() && before + lens[seg] < along {
                before += lens[seg];
                seg += 1;
            }
            let t = if lens.is_empty() || lens[seg] <= 0.0 {
                0.0
            } else {
                ((along - before) / lens[seg]).clamp(0.0, 1.0)
            };
            let point = if pts.len() < 2 { pts[0] } else { interpolate(pts[seg], pts[seg + 1], t) };
            let s = Snap {
                edge: e,
                frac: along / total,
                point,
                seg: seg as u32,
                dist_m: 0.0,
                original: None,
            };
            if let Some((c, _, secs)) = tree.to_point(g, &m, &s) {
                samples.push((((point[0] / dx).floor() as i64, (point[1] / dy).floor() as i64), c, secs));
            }
        }
    }
    println!("{mode} {profile} {setting} from {from:?}: {} settled to 1800 s", tree.settled);
    for t in [600.0f32, 1200.0, 1800.0] {
        // Each in-time cell, and the cheapest answer in it.
        let mut exact: HashMap<(i64, i64), f32> = HashMap::new();
        for &(k, c, s) in &samples {
            if s <= t {
                let e = exact.entry(k).or_insert(f32::INFINITY);
                *e = e.min(c);
            }
        }
        // The cheapest direction whose time reaches the bound: the first the search settles there.
        let first = tree.reached().filter(|x| x.1.2 >= t).map(|x| x.1.0).fold(f32::INFINITY, f32::min);
        let line: Vec<String> = [1.5f32, 2.0, 3.0, 4.0]
            .iter()
            .map(|&f| {
                let kept = exact.values().filter(|&&c| c < f * first).count();
                format!(
                    "x{f}: {:.2}% cells, {} settled",
                    100.0 * kept as f64 / exact.len() as f64,
                    costs.partition_point(|&c| c <= f * first)
                )
            })
            .collect();
        println!("  {t} s: first {first:.0}, {} cells | {}", exact.len(), line.join(" | "));
    }
    Ok(())
}
