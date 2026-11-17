//! Inspect the sparse facility section and a named OSM way, offline.
//! cargo run --release -p sidewinder-build --example facility_report -- map.byway [osm-way-id]
use anyhow::Result;
use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
};
use std::{collections::BTreeSet, path::Path};
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let g = graph::load(Path::new(&args[0]))?;
    let id = args.get(1).map(|s| s.parse::<i64>()).transpose()?.unwrap_or(25376353);
    let calm = Metric::lazy(&g, Params::builtin("safer", None)?);
    let mut p = Params::builtin("safer", None)?;
    p.cargo = true;
    let cargo = Metric::lazy(&g, p);
    let ways: BTreeSet<_> = g.facility_facts.iter().map(|f| f.way).collect();
    let mut stretches = Vec::new();
    for (e, &w) in g.edge_way.iter().enumerate().filter(|(_, w)| g.ways[**w as usize].osm_id == id) {
        let wi = &g.ways[w as usize];
        for direction in 0..2 {
            let de = e as u32 * 2 + direction;
            let f = g.facility(de);
            stretches.push(json!({"de":de,"way":w,"length_m":g.edge_len[e],
                "road":{"surface":g.name(wi.surface),"smoothness":wi.smoothness,"width_dm":wi.max_width,
                    "speed_kmh":if direction==0 {wi.bike_speed_fwd} else {wi.bike_speed_bwd}},
                "facility":f.map(|f|json!({"surface":g.name(f.surface),"smoothness":f.smoothness,
                    "width_dm":f.max_width,"speed_kmh":f.speed})),
                "calm_weight":calm.weight(de),"calm_seconds":calm.seconds(de),"cargo_weight":cargo.weight(de)}));
        }
    }
    println!(
        "{}",
        json!({"map":args[0],"ways":g.ways.len(),"facility_ways":ways.len(),
        "records":g.facility_facts.len(),"section_bytes":std::mem::size_of_val(g.facility_facts),
        "sorted":g.facility_facts.windows(2).all(|w|(w[0].way,w[0].against)<(w[1].way,w[1].against)),
        "osm_way":id,"stretches":stretches})
    );
    Ok(())
}
