//! Build only the tiles exercised by a trip file, for placement experiments.
//! tile_placement GRAPH TRIPS OUTPUT [WORKERS] [PARAMS_JSON] [CEILING]
use anyhow::{Context, Result};
use sidewinder_core::{
    cost::{Metric, Params},
    graph, landmark_tiles, landmarks,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let g = graph::load(Path::new(args.get(1).context("GRAPH TRIPS OUTPUT [WORKERS]")?))?;
    let trips: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_slice(&std::fs::read(args.get(2).context("TRIPS required")?)?)?;
    let grid = landmark_tiles::Grid {
        ceiling: args.get(6).map_or(Ok(landmark_tiles::CEILING), |s| s.parse())?,
        ..landmark_tiles::Grid::default()
    };
    anyhow::ensure!(grid.ceiling.is_finite() && grid.ceiling > 0.0, "positive finite ceiling required");
    let keys: BTreeSet<_> = trips.values().filter_map(|p| Some(grid.key_of_leg(*p.first()?, *p.last()?))).collect();
    let mut plan = landmark_tiles::Plan::new(&g, grid);
    let selected: Vec<_> = plan.keys.into_iter().zip(plan.members).filter(|(key, _)| keys.contains(key)).collect();
    (plan.keys, plan.members) = selected.into_iter().unzip();
    let m = Metric::cached(&g, Params::builtin("safer", args.get(5).map(String::as_str))?);
    let mut writer = landmarks::Builder::new_l03(Path::new(args.get(3).context("OUTPUT required")?), 3 * plan.keys.len(), landmarks::stamp_of(&g))?;
    writer.add_tiles(&g, &m, &plan, args.get(4).map_or(Ok(1), |s| s.parse())?, false)?;
    eprintln!("{} bytes", writer.finish()?);
    Ok(())
}
