//! Minimal Rust library example: load a built map, plan a Safer bike route,
//! and print turn-by-turn instructions.
//!
//! Run after building a map (e.g. `sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --out /tmp/tg.swmap`):
//!
//!     cargo run --release -p sidewinder-core --example basic_route -- \
//!       /tmp/tg.swmap -90.2432 38.6036 -90.2600 38.6080

use anyhow::{Context, Result, ensure};
use sidewinder_core::{cost, graph, instructions, plan::Planner, snap};
use std::path::Path;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ensure!(args.len() == 5, "usage: basic_route <map-path> <from-lon> <from-lat> <to-lon> <to-lat>");

    let from = [args[1].parse::<f64>().context("from-lon")?, args[2].parse::<f64>().context("from-lat")?];
    let to = [args[3].parse::<f64>().context("to-lon")?, args[4].parse::<f64>().context("to-lat")?];

    let g = graph::load(Path::new(&args[0]))?;
    let params = cost::Params::builtin("safer", None)?;
    let metric = cost::Metric::new(&g, params);
    let snapper = snap::Snapper::new(&g);

    let mut planner = Planner::new(&g, &metric, &snapper);
    let route = planner.plan_capped(from, to)?;

    println!(
        "{:.2} km, {:.1} min, +{:.0} m / -{:.0} m ({} directions settled)",
        route.distance / 1000.0,
        route.time / 60.0,
        route.ascent,
        route.descent,
        route.settled,
    );
    for step in instructions::instructions(&g, planner.leg.as_ref().unwrap_or(&metric), &route) {
        println!("  {:>6.0} m  {}", step.distance, step.text());
    }
    Ok(())
}
