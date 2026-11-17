//! Experimental sidecar, retained while search moves to the way_sides section.
use crate::tags::{Sidewalk, sidewalks};
use anyhow::{Context, Result, ensure};
use sidewinder_core::{
    graph::Graph,
    search::sides::{ABSENT, ATTACHED, Facts, UNKNOWN},
};
use sidewinder_osm::pbf::Pbf;
use std::{collections::HashMap, path::Path};

pub fn write(g: &Graph, pbf: &Path, out: &Path) -> Result<()> {
    let ids: HashMap<_, _> = g.ways.iter().enumerate().map(|(i, w)| (w.osm_id, i)).collect();
    let mut facts = Facts { ways: vec![0; g.ways.len()] };
    let mut seen = vec![false; g.ways.len()];
    let pbf = Pbf::open(pbf)?;
    for seq in pbf.ranges()?.ways {
        pbf.with_block(seq, |block| {
            block.ways(|way| {
                let Some(&i) = ids.get(&way.id) else { return Ok(()) };
                let tags: Vec<_> = block.tags(way.tags).collect::<Result<_>>().with_context(|| format!("way {}", way.id))?;
                let values = sidewalks(tags.as_slice()).map(|s| match s {
                    Sidewalk::OnRoad => ATTACHED,
                    Sidewalk::Absent | Sidewalk::Separate => ABSENT,
                    Sidewalk::Unknown => UNKNOWN,
                });
                // Match the dense map section: unusable walking ways are unknown.
                facts.ways[i] = if g.ways[i].foot != 0 { values[0] | (values[1] << 2) } else { 0 };
                seen[i] = true;
                Ok(())
            })
        })?;
    }
    ensure!(
        seen.iter().all(|b| *b),
        "{} graph ways missing from sidewalk source",
        seen.iter().filter(|b| !**b).count()
    );
    facts.write(g, out)
}
