//! Offline endpoint audit: GRAPH POINTS_JSON OUT (named [lon,lat] points).
//! Shows nearby roads, including ones driving cannot snap to.
use serde_json::{Value, json};
use sidewinder_core::{car, cost, graph, snap};
use std::{collections::BTreeMap, path::Path};
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(args.len() == 4, "GRAPH POINTS_JSON OUT");
    let g = graph::load(Path::new(&args[1]))?;
    let s = snap::Snapper::new(&g);
    let car = cost::Metric::cached(&g, cost::Params::builtin("car", None)?);
    let foot = cost::Metric::cached(&g, cost::Params::builtin("walk-direct", None)?);
    let points: BTreeMap<String, [f64; 2]> = serde_json::from_slice(&std::fs::read(&args[2])?)?;
    let mut result = BTreeMap::new();
    for (name, p) in points {
        let mut near = s.near(&g, &car, p, 250.);
        near.extend(s.near(&g, &foot, p, 250.));
        near.sort_by(|a, b| a.dist_m.total_cmp(&b.dist_m).then(a.edge.cmp(&b.edge)));
        near.dedup_by_key(|c| c.edge);
        let rows: Vec<Value> = near
            .iter()
            .take(12)
            .map(|c| {
                let de = c.edge * 2;
                let w = g.way_of(de);
                json!({"way":w.osm_id, "name":g.name(w.name), "class":w.rc().name(), "link":w.link,
                "distance_m":c.dist_m, "point":snap::snap_at(&g,c.edge,c.seg,c.t,c.dist_m.into()).point,
                "fwd_kmh":car::speed(&g,de), "bwd_kmh":car::speed(&g,de+1),
                "island":snap::Snapper::on_car_island(&g,c.edge), "flags":w.flags,
                "from_node":g.node_osm[g.tail(de) as usize], "to_node":g.node_osm[g.head(de) as usize]})
            })
            .collect();
        let chosen = s
            .snap(&g, &car, p, 500.)
            .map(|c| json!({"way":g.way_of(c.edge*2).osm_id,"point":c.point,"distance_m":c.dist_m}));
        result.insert(name, json!({"chosen":chosen,"near":rows}));
    }
    std::fs::write(&args[3], serde_json::to_vec_pretty(&result)?)?;
    Ok(())
}
