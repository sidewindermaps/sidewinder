//! Why a no-motorways drive still uses a motorway (#95). For each trip, the
//! no-motorways route, then the best drive between the same snaps with every
//! motorway and ramp closed (an in-memory copy of the car facts; maps are
//! never written). A remaining motorway is explained when an end is on one,
//! when there's no motorway-free way at all, or when the way round the
//! motorway takes at least three times its time (the price guarantees that).
//!
//! `cargo run --release --example car_styles -- GRAPH TRIPS OUT`
use serde_json::{Value, json};
use sidewinder_core::{cost, graph, hierarchy, kinds::RoadClass, route, search::Search, snap};
use std::{collections::BTreeMap, path::Path};

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    anyhow::ensure!(a.len() == 4, "GRAPH TRIPS OUT");
    let path = Path::new(&a[1]);
    let mut g = graph::load(path)?;
    let pool = hierarchy::Pool::load(&hierarchy::path_for(path), &g).ok();
    let trips: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_slice(&std::fs::read(&a[2])?)?;
    let p = cost::Params::builtin("car-no-highways", None)?;
    let pot = pool.as_ref().and_then(|pool| pool.potential_for(&g, &p));
    let style = cost::Metric::lazy(&g, p).with_potential(pot);
    let snapper = snap::Snapper::new(&g);
    let mut search = Search::new(&g);
    let mut kept = Vec::new();
    for (name, pts) in trips {
        let (Some(from), Some(to)) = (snapper.snap(&g, &style, pts[0], 500.), snapper.snap(&g, &style, *pts.last().unwrap(), 500.)) else {
            continue;
        };
        let Some(found) = search.route(&g, &style, &from, &to) else {
            continue;
        };
        let r = route::assemble(&g, &style, &found, &from, &to);
        let on = |de: u32| g.way_of(de).rc() == RoadClass::Motorway;
        // The motorway's own driving seconds, the ones priced: a piece's
        // `secs` also carries the turn into it.
        let secs: f64 = r
            .pieces
            .iter()
            .filter(|p| on(p.de))
            .map(|p| f64::from(style.seconds(p.de)) * p.len / f64::from(g.edge_len[(p.de >> 1) as usize]).max(1e-9))
            .sum();
        let metres: f64 = r.pieces.iter().filter(|p| on(p.de)).map(|p| p.len).sum();
        if metres > 0.0 {
            let end = on(from.edge * 2) || on(to.edge * 2);
            kept.push((name, from, to, r.time, secs, metres, end));
        }
    }
    drop(style);
    let mut ways = g.car_ways.to_vec();
    for (wi, w) in g.ways.iter().enumerate() {
        if w.rc() == RoadClass::Motorway {
            ways[wi].fwd = 0;
            ways[wi].bwd = 0;
        }
    }
    g.car_ways = ways.leak();
    let closed = cost::Metric::lazy(&g, cost::Params::builtin("car", None)?);
    let mut out = BTreeMap::new();
    for (name, from, to, time, secs, metres, end) in kept {
        let mut row = json!({"style_s": time, "motorway_s": secs, "motorway_m": metres});
        let cause = if end {
            "an end on a motorway or ramp".to_string()
        } else {
            match search.route(&g, &closed, &from, &to) {
                Some(found) => {
                    let free = route::assemble(&g, &closed, &found, &from, &to).time;
                    // The way round the motorway: what the motorway-free drive
                    // spends in place of the motorway's own seconds.
                    let round = (free - (time - secs)) / secs;
                    row["free_s"] = json!(free);
                    row["way_round"] = json!(round);
                    format!("way round {:.1} times the motorway's time", round)
                }
                None if search.gave_up => "the motorway-free search ran out of work".to_string(),
                None => "no motorway-free way between the snaps".to_string(),
            }
        };
        row["cause"] = Value::from(cause);
        out.insert(name, row);
    }
    std::fs::write(&a[3], serde_json::to_vec_pretty(&out)?)?;
    Ok(())
}
