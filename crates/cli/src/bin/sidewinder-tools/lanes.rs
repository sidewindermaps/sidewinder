//! `lanes`: the map's bike layer from the graph's own labels, as NDJSON.
use anyhow::{Context, Result};
use sidewinder_core::graph;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    graph: PathBuf,
    /// A file, or `-` for standard output.
    #[arg(long)]
    out: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, out } = args;
    let t = Instant::now();
    let g = graph::load(&graph)?;
    let stats = if out.as_os_str() == "-" {
        sidewinder_core::lanes::export(&g, &mut std::io::BufWriter::with_capacity(1 << 20, std::io::stdout().lock()))?
    } else {
        let file = std::fs::File::create(&out).with_context(|| format!("creating {}", out.display()))?;
        sidewinder_core::lanes::export(&g, &mut std::io::BufWriter::with_capacity(1 << 20, file))?
    };
    eprintln!(
        "lanes: {} ways ({} extra pieces), {} stretches, {} points in {:.1} s",
        stats.ways,
        stats.extra_pieces,
        stats.stretches,
        stats.points,
        t.elapsed().as_secs_f64()
    );

    Ok(())
}
