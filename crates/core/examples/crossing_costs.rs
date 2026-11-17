//! Dump route junctions for the offline crossing-cost audit.
//! crossing_costs GRAPH TRIPS OUT [PARAMS]
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::{cost, graph, plan::Planner, snap::Snapper};
use std::{collections::BTreeMap, path::Path};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(args.len() >= 4, "crossing_costs GRAPH TRIPS OUT [PARAMS]");
    let g = graph::load(Path::new(&args[1]))?;
    let p = cost::Params::builtin("safer", args.get(4).map(String::as_str))?;
    let m = cost::Metric::cached(&g, p);
    let snapper = Snapper::new(&g);
    let mut planner = Planner::new(&g, &m, &snapper);
    let trips: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_slice(&std::fs::read(&args[2])?)?;
    let way = |de| {
        let w = g.way_of(de);
        json!({"de": de, "osm": w.osm_id, "name": g.name(w.name), "class": w.rc().name(),
            "level": w.level, "flags2": w.flags2, "length": g.edge_len[(de >> 1) as usize],
            "bearing": g.bearing_out(de)})
    };
    let mut result = BTreeMap::<String, Value>::new();
    for (name, pts) in trips {
        let r = planner.plan(pts[0], *pts.last().unwrap())?;
        let mut nodes = Vec::new();
        for pair in r.pieces.windows(2) {
            let (a, b) = (pair[0].de, pair[1].de);
            let v = g.head(a);
            nodes.push(json!({"node": v, "osm": g.node_osm[v as usize], "coord": g.coord(v),
                "flags": g.node_flags[v as usize], "cost": m.turn(a,b),
                "delta": cost::angle_delta(g.bearing_in(a), g.bearing_out(b)),
                "in": way(a), "out": way(b),
                "arcs": g.out_arcs(v).iter().map(|&de| way(de)).collect::<Vec<_>>()}));
        }
        result.insert(name, json!({"nodes": nodes, "weight": r.weight, "distance": r.distance, "settled": r.settled}));
    }
    std::fs::write(&args[3], serde_json::to_vec(&result)?)?;
    Ok(())
}
