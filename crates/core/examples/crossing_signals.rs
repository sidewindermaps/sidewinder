//! Count stored crossing-way signal evidence without modifying the map.
//! cargo run --release -p sidewinder-core --example crossing_signals -- MAP
use serde_json::json;
use sidewinder_core::{cost::Params, graph, kinds, landmarks, sections};
use std::{collections::BTreeSet, path::Path};

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let g = graph::load(Path::new(&path))?;
    let (mut ways, mut node_lit_ways, mut junctions, mut busy_junctions) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for e in 0..g.n_edges() as u32 {
        let w = g.way_of(e * 2);
        if !w.has2(graph::W2_CROSSING_SIGNALS) {
            continue;
        }
        ways.insert(w.osm_id);
        for v in [g.tail(e * 2), g.head(e * 2)] {
            let f = g.node_flags[v as usize];
            if f & kinds::N_SIGNALS != 0 {
                node_lit_ways.insert(w.osm_id);
            } else if f & kinds::N_CROSSING != 0 {
                junctions.insert(g.node_osm[v as usize]);
                if g.out_arcs(v).iter().any(|&a| !g.way_of(a).rc().is_path() && g.way_of(a).level == kinds::BUSY) {
                    busy_junctions.insert(g.node_osm[v as usize]);
                }
            }
        }
    }
    let mut out = json!({"signal_ways":ways.len(), "way_only_signal_ways":ways.difference(&node_lit_ways).count(),
        "way_only_crossing_nodes":junctions.len(), "way_only_busy_crossing_nodes":busy_junctions.len(),
        "nodes":g.n_nodes(),"edges":g.n_edges(),"crossing_grids":g.meta()["crossing_grids"]});
    let path = landmarks::path_for(Path::new(&path));
    if path.exists() {
        let sections = sections::read(&path, landmarks::MAGIC3)?;
        let index: serde_json::Value = serde_json::from_slice(sections["index"])?;
        let loaded = landmarks::load_all(&path, &g)?;
        let p = Params::builtin("safer", None)?;
        out["landmarks"] = json!({"stamp":index["stamp"],"stored_sets":index["sets"].as_array().map(Vec::len),
            "stored_catalogs":index["tiles"].as_array().map(Vec::len),"accepted_sets":loaded.sets.len(),
            "accepted_catalogs":loaded.tiles.len(),"calm_continental":landmarks::pick(&loaded.sets,&p).is_some(),
            "accepted_set_rules":loaded.sets.iter().map(|s|s.params.rules.as_str()).collect::<Vec<_>>(),
            "calm_tiles":sidewinder_core::landmark_tiles::pick(&loaded.tiles,&p).map(|(c,_)|c.tables().len())});
    }
    println!("{out}");
    Ok(())
}
