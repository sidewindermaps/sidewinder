//! `sidewinder elevation-cells`: the 1° squares a graph needs elevation for.
use anyhow::Result;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to scan for 1° elevation squares.
    #[arg(long)]
    graph: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph } = args;
    let g = graph::load(&graph)?;
    let cells = sidewinder_core::coverage::elevation_cells(&g);
    for ((lat, lon), junctions) in cells {
        println!("{lat} {lon} {junctions}");
    }

    Ok(())
}
