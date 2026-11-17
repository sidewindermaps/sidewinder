//! Separate a long trip's own search from its detour-cap work on one map.
//!
//! cap_probe GRAPH ALT TRIPS [EXTRA_ALT]
//!
//! ALT may be an old or new placement on the same graph. EXTRA_ALT supplies
//! the same continental Direct set to both comparisons when ALT has only
//! Calm tiles, or an additional experimental tile catalog. Unlike
//! Planner::plan_capped, retries select from all loaded sets, as the server
//! does. The last repeat replays every point search to report its work and
//! bound slack separately; its residual settled count is the distance proof.
//! Slack is against the chosen route suffix, reconstructed in f64, before
//! heuristic inflation and the numerical safety margin. It is not an oracle
//! for the optimal suffix. Outputs JSON lines; save large results locally.
use anyhow::{Context, Result};
use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph, landmarks, plan, route,
    search::{Search, Snap},
    snap::Snapper,
};
use std::{path::Path, time::Instant};
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(args.len() >= 4, "cap_probe GRAPH ALT TRIPS [EXTRA_ALT]");
    let g = graph::load(Path::new(&args[1]))?;
    let mut loaded = landmarks::load_all(Path::new(&args[2]), &g)?;
    if let Some(path) = args.get(4) {
        let extra = landmarks::load_all(Path::new(path), &g)?;
        loaded.sets.extend(extra.sets);
        loaded.tiles.extend(extra.tiles);
    }
    let metric = |p| Box::new(Metric::lazy(&g, p).with_landmarks(&loaded.sets).with_tiles(&loaded.tiles));
    let p = Params::builtin("safer", None)?;
    let m = metric(p.clone());
    let snapper = Snapper::new(&g);
    let trips: std::collections::BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_slice(&std::fs::read(&args[3])?)?;
    for (name, pts) in trips {
        anyhow::ensure!(pts.len() == 2, "{name}: cap_probe needs exactly two points");
        let a = snapper.snap(&g, &m, pts[0], plan::SNAP_M).context("source")?;
        let b = snapper.snap(&g, &m, *pts.last().unwrap(), plan::SNAP_M).context("target")?;
        // Use the same endpoint junctions as Search::route for active selection.
        let from = g.edge_from[a.edge as usize];
        let to = g.edge_from[b.edge as usize];
        if let Some((catalog, div)) = &m.tiles
            && let Some(t) = catalog.table_for(a.point, b.point)
        {
            let active = t.active(from, to);
            eprintln!(
                "{}",
                json!({"tile":t.key,"div":div,"active":active,"landmarks":t.nodes.iter().enumerate().map(|(i,&v)|json!({"node":v,"coord":g.coord(v),"bound":t.bound(from,to,&[i])/div})).collect::<Vec<_>>()})
            );
        }
        for (mode, params) in [
            ("own", Params { detour_cap: 0.0, ..p.clone() }),
            (
                "cap_off",
                Params {
                    detour_extra_m: 0.0,
                    ..p.clone()
                },
            ),
            ("cap_on", p.clone()),
            ("direct", Params::builtin("direct", None)?),
        ] {
            let m = metric(params);
            let mut search = Search::new(&g);
            for repeat in 0..3 {
                let mut searches = Vec::new();
                let mut attempts = vec![m.p.clone()];
                let start = Instant::now();
                let (r, _) = plan::capped(&mut search, &g, &m, &a, &b, |p| {
                    attempts.push(p.clone());
                    searches.push(json!({"rules":p.rules,"influence":p.distance_influence}));
                    metric(p)
                })
                .context("route")?;
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "{}",
                    json!({"trip":name,"mode":mode,"repeat":repeat,"distance":r.distance,"weight":r.weight,"time":r.time,"settled":r.settled,"ms":ms,"extra_searches":searches,"tiles":m.tiles.is_some(),"continental":m.alt.is_some(),"directions":r.pieces.iter().map(|p|p.de).collect::<Vec<_>>(),"points":r.coords.len()})
                );
                // Replay the actual metrics requested by capped, rather than
                // duplicating its decision ladder here. Residual work is the
                // relaxed distance proof, which does not request a metric.
                if repeat == 2 {
                    let mut stages = Vec::new();
                    let mut point_settled = 0;
                    for params in attempts {
                        let stage = metric(params);
                        let start = Instant::now();
                        let found = search.route(&g, &stage, &a, &b).context("replay route")?;
                        let ms = start.elapsed().as_secs_f64() * 1000.0;
                        point_settled += found.settled;
                        let replay = route::assemble(&g, &stage, &found, &a, &b);
                        stages.push(json!({"rules":stage.p.rules,"influence":stage.p.distance_influence,
                            "settled":found.settled,"ms":ms,"distance":replay.distance,"weight":found.weight,
                            "bounds":bounds(&g, &stage, &a, &b, &replay)}));
                    }
                    anyhow::ensure!(point_settled <= r.settled, "replayed work exceeds reported total");
                    println!(
                        "{}",
                        json!({"trip":name,"mode":mode,"trace":stages,
                        "distance_proof_settled":r.settled-point_settled,"total_settled":r.settled})
                    );
                }
            }
        }
    }
    Ok(())
}

fn bounds(g: &graph::Graph, m: &Metric, a: &Snap, b: &Snap, r: &route::Route) -> serde_json::Value {
    let from = g.edge_from[a.edge as usize];
    let (first, second) = (g.edge_from[b.edge as usize], g.edge_to[b.edge as usize]);
    let tile = m
        .tiles
        .as_ref()
        .and_then(|(c, div)| c.table_for(a.point, b.point).map(|t| (t, *div, t.active(from, first))));
    let continental = m.alt.as_ref().map(|(lm, div)| (lm, *div, lm.active_count(from, first, 4)));
    let mut left = vec![0.0f64; r.pieces.len()];
    for i in (0..left.len().saturating_sub(1)).rev() {
        let next = &r.pieces[i + 1];
        let share = next.len / f64::from(g.edge_len[(next.de >> 1) as usize]);
        left[i] = left[i + 1] + f64::from(m.weight(next.de)) * share + f64::from(m.turn(r.pieces[i].de, next.de));
    }
    let samples: Vec<_> = (0..10)
        .map(|step| {
            let i = (r.pieces.len() - 1) * step / 10;
            let v = g.head(r.pieces[i].de);
            let straight = graph::haversine(g.coord(v), b.point) as f32 * m.min_per_m;
            let tb = tile
                .as_ref()
                .map_or(0.0, |(t, div, act)| t.bound(v, first, act).min(t.bound(v, second, act)) / div);
            let cb = continental
                .as_ref()
                .map_or(0.0, |(lm, div, act)| lm.bound(v, first, act).min(lm.bound(v, second, act)) / div);
            let bound = straight.max(if tile.is_some() { tb } else { cb });
            json!({"piece_percent":step*10,"coord":g.coord(v),"remaining":left[i],"straight":straight,
            "tile":tb,"continental":cb,"lower_bound":bound,"slack":left[i]-f64::from(bound)})
        })
        .collect();
    json!({"tile":tile.as_ref().map(|(t,div,act)| json!({"key":t.key,"div":div,"active":act,
        "landmarks":t.nodes.iter().map(|&v|g.coord(v)).collect::<Vec<_>>()})),
        "continental_attached":continental.is_some(),"samples":samples})
}
