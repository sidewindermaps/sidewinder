//! Export stored way facts for independent, raw-OSM benchmark attribution.
//! cargo run --release -p sidewinder-core --example way_facts -- graph.byway
use serde_json::json;
use sidewinder_core::{graph, kinds};
use std::io::Write;

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let g = graph::load(std::path::Path::new(&path))?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for w in g.ways {
        writeln!(
            out,
            "{}",
            json!({"way": w.osm_id, "road_class": w.rc().name(), "link": w.link != 0,
                "traffic": (["quiet", "moderate", "busy"][w.level as usize]),
                "infra_forward": kinds::INFRA_NAMES[w.infra_for(false) as usize],
                "infra_backward": kinds::INFRA_NAMES[w.infra_for(true) as usize],
                "speed_forward": w.maxspeed(false), "speed_backward": w.maxspeed(true),
                "lanes": (w.lanes > 0).then_some(w.lanes), "gh_priority": w.bike_priority,
                "bike_network": w.bike_net})
        )?;
    }
    Ok(())
}
