//! `sidewinder busy-streets`: export busy streets, bridges, and lights in a bounding box as JSON.
use anyhow::Result;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to read.
    #[arg(long)]
    graph: PathBuf,
    /// Bounding box as `west,south,east,north` in decimal degrees.
    #[arg(long, allow_hyphen_values = true)]
    bbox: String,
    /// Output JSON file path.
    #[arg(long)]
    out: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, bbox, out } = args;
    let g = graph::load(&graph)?;
    let b: Vec<f64> = bbox.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>()?;
    let bbox: [f64; 4] = b.try_into().map_err(|_| anyhow::anyhow!("bbox needs west,south,east,north"))?;
    let data = sidewinder_core::crossings::data(&g, bbox);
    eprintln!(
        "{} busy or moderate stretches, {} bridges, {} lights",
        data["streets"].as_array().unwrap().len(),
        data["bridges"].as_array().unwrap().len(),
        data["lights"].as_array().unwrap().len()
    );
    std::fs::write(&out, serde_json::to_string(&data)?)?;

    Ok(())
}
