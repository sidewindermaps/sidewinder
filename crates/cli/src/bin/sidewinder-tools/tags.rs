//! `tags`: a way's raw tags from an extract (debugging).
use anyhow::Result;
use sidewinder_build::osm;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    pbf: PathBuf,
    #[arg(long)]
    way: Vec<i64>,
}

pub fn run(args: Args) -> Result<()> {
    let Args { pbf, way } = args;
    let raw = osm::read(&pbf)?;
    for id in way {
        match raw.ways.binary_search_by_key(&id, |w| w.id) {
            Ok(i) => println!("way {id}: {:?}  bike_net={:?}", raw.ways[i].tags, raw.bike_net.get(&id)),
            Err(_) => println!("way {id}: not a routable way in this extract"),
        }
    }

    Ok(())
}
