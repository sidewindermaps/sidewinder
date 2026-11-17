//! `sidewalks`: experimental sidewalk facts for an existing graph.
use anyhow::Result;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    graph: PathBuf,
    #[arg(long)]
    pbf: PathBuf,
    #[arg(long)]
    out: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, pbf, out } = args;
    let g = graph::load(&graph)?;
    sidewinder_build::sides::write(&g, &pbf, &out)?;

    Ok(())
}
