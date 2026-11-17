//! Offline surface census on routable highway candidates (not an access/legal audit).
//! cargo run --release -p sidewinder-build --example surface_counts -- extract.osm.pbf ...
use anyhow::Result;
use serde_json::json;
use sidewinder_build::{osm::ROUTABLE, tags::Tags};
use sidewinder_osm::pbf::Pbf;
use std::{collections::BTreeMap, path::Path};

fn main() -> Result<()> {
    for path in std::env::args().skip(1) {
        let mut counts = BTreeMap::<String, usize>::new();
        let pbf = Pbf::open(Path::new(&path))?;
        for seq in pbf.ranges()?.ways {
            pbf.with_block(seq, |block| {
                block.ways(|way| {
                    let tags: Vec<_> = block.tags(way.tags).collect::<Result<_>>()?;
                    if ROUTABLE.contains(&tags.as_slice().tag("highway").unwrap_or(""))
                        && let Some(surface) = tags.as_slice().tag("surface")
                    {
                        *counts.entry(surface.into()).or_default() += 1;
                    }
                    Ok(())
                })
            })?;
        }
        println!("{}", json!({"extract": path, "surface_way_counts": counts}));
    }
    Ok(())
}
