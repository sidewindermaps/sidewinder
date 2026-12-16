//! `sidewinder info`: what's in a graph.
use anyhow::Result;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to inspect.
    #[arg(long)]
    graph: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph } = args;
    let g = graph::load(&graph)?;
    println!(
        "{} junctions, {} stretches, {} line points, {} ways (format v{})",
        g.n_nodes(),
        g.n_edges(),
        g.geom.len(),
        g.n_ways(),
        g.format()
    );
    println!("graph_id: {}", g.graph_id_hex());
    println!("built from: {}", g.meta());
    for (name, size) in graph::section_sizes(&g) {
        println!("  {name:12} {:8.1} MB", size as f64 / 1e6);
    }

    Ok(())
}
