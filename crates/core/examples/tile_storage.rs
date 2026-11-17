//! Count a map's regional landmark catalog (L03) without building potentials
//! or writing data: the build's own plan and section sizes, so the bytes are
//! what `sidewinder landmarks --tiles` writes for one tiled model.
//! tile_storage GRAPH TILE_KM MARGIN_KM OUT.json
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sidewinder_core::{graph, landmark_tiles};
use std::path::Path;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(args.len() == 4, "tile_storage GRAPH TILE_KM MARGIN_KM OUT.json");
    let g = graph::load(Path::new(&args[0]))?;
    let tile = args[1].parse::<f64>()? * 1000.0;
    let margin = args[2].parse::<f64>()? * 1000.0;
    ensure!(tile.is_finite() && tile > 0.0 && margin.is_finite() && margin >= 0.0, "invalid tile or margin");
    let plan = landmark_tiles::Plan::new(
        &g,
        landmark_tiles::Grid {
            tile_m: tile,
            margin_m: margin,
            ..landmark_tiles::Grid::default()
        },
    );
    let mut rows = Vec::new();
    let mut total = 0u64;
    for (i, ((x, y), members)) in plan.keys.iter().zip(&plan.members).enumerate() {
        let (bits, ranks, table) = plan.section_sizes(i);
        let bytes = bits + ranks + table;
        total += bytes;
        rows.push(json!({"tile_key": format!("{x},{y}"), "box_junctions": members.len(), "membership_bytes": bits + ranks, "bytes": bytes}));
    }
    let memberships = plan.memberships();
    let out = json!({
        "graph_junctions": g.n_nodes(),
        "tile_km": tile / 1000.0,
        "margin_km": margin / 1000.0,
        "tile_count": plan.keys.len(),
        "landmarks_per_tile": landmark_tiles::COUNT,
        "sum_box_junctions": memberships,
        "overlap": memberships as f64 / g.n_nodes() as f64,
        "bytes_per_model": total,
        "bytes_per_graph_junction": total as f64 / g.n_nodes() as f64,
        "tiles": rows,
    });
    std::fs::write(&args[3], serde_json::to_vec_pretty(&out)?).context("write catalog counts")?;
    eprintln!(
        "{} tiles, {memberships} box memberships (overlap {:.3}), {:.1} MB a tiled model",
        plan.keys.len(),
        memberships as f64 / g.n_nodes() as f64,
        total as f64 / 1e6
    );
    Ok(())
}
