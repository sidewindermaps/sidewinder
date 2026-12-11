//! `sidewinder upgrade`: convert an existing v4 `.swmap` graph to the v5
//! hot/cold layout (`SWMAP005`), optionally carrying over its `.areas` sidecar.
use anyhow::{Result, ensure};
use sidewinder_core::graph;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Input `.swmap` file (format v4 or v5).
    #[arg(long)]
    graph: PathBuf,
    /// Output `SWMAP005` file path (must differ from `--graph`).
    #[arg(long)]
    out: PathBuf,
    /// Do not copy and re-stamp a sibling `.areas` sidecar if present.
    #[arg(long)]
    no_areas: bool,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, out, no_areas } = args;
    ensure!(graph != out, "--out must differ from --graph");
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let t0 = Instant::now();
    let in_bytes = std::fs::metadata(&graph)?.len();
    let up = graph::upgrade_v5(&graph, &out)?;
    eprintln!(
        "upgraded {} ({:.1} MB) -> {} ({:.1} MB, SWMAP005) in {:.2?}",
        graph.display(),
        in_bytes as f64 / 1e6,
        out.display(),
        up.bytes as f64 / 1e6,
        t0.elapsed(),
    );
    eprintln!(
        "graph_id: {} -> {}",
        sidewinder_core::sha256::hex(&up.old_graph_id),
        sidewinder_core::sha256::hex(&up.new_graph_id),
    );
    if !no_areas {
        let src_areas = graph::areas_path(&graph);
        if src_areas.exists() {
            let dst_areas = graph::areas_path(&out);
            let t_areas = Instant::now();
            let area_bytes = graph::restamp_areas(&src_areas, &up.old_graph_id, &dst_areas, up.new_graph_id, up.n_edges, up.n_strings)?;
            eprintln!(
                "restamped {} -> {} ({:.1} MB) in {:.2?}",
                src_areas.display(),
                dst_areas.display(),
                area_bytes as f64 / 1e6,
                t_areas.elapsed(),
            );
        }
    }
    Ok(())
}
