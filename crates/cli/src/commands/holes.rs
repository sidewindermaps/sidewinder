//! `sidewinder elevation-holes`: where a graph's streets have no elevation.
use anyhow::{Result, bail};
use serde_json::json;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to check for missing elevation data.
    #[arg(long)]
    graph: PathBuf,
    /// Write every square with missing elevation as JSON to this path.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Minimum street kilometres in a square with no elevation to fail the check.
    #[arg(long, default_value_t = 10.0)]
    min_km: f64,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, out, min_km } = args;
    let g = graph::load(&graph)?;
    let points = g.geom_ele.len();
    let missing = g.geom_ele.iter().filter(|&&z| z == i16::MIN).count();
    let squares = sidewinder_core::elevation_holes::squares(&g);
    let partial: Vec<_> = squares.iter().filter(|s| s.missing_km > 0.0).collect();
    let failed: Vec<_> = squares.iter().filter(|s| s.fails(min_km)).collect();
    println!(
        "{}: elevation {}; {missing} of {points} points without it ({:.3}%); {} squares with streets, {} with some without, {} failing ({min_km} km of streets or more, none with elevation)",
        graph.display(),
        g.meta()["elevation"],
        missing as f64 * 100.0 / points.max(1) as f64,
        squares.len(),
        partial.len(),
        failed.len()
    );
    for s in &failed {
        println!("  fails: {} {}: {:.1} km of streets, none with elevation", s.lat, s.lon, s.km);
    }
    for s in partial.iter().filter(|s| !s.fails(min_km) && s.missing_share() >= 0.01).take(20) {
        println!("  partly: {} {}: {:.1} of {:.1} km without", s.lat, s.lon, s.missing_km, s.km);
    }
    // Ferries over open sea have no elevation tile in either release; they never fail a map.
    let ferries: Vec<_> = squares.iter().filter(|s| s.ferry_missing_km > 0.0).collect();
    let (ferry_km, ferry_missing): (f64, f64) = squares.iter().fold((0.0, 0.0), |(a, b), s| (a + s.ferry_km, b + s.ferry_missing_km));
    println!(
        "  ferries (not counted): {ferry_missing:.1} of {ferry_km:.1} km without elevation, in {} squares",
        ferries.len()
    );
    let cars: Vec<_> = squares.iter().filter(|s| s.car_missing_km > 0.0).collect();
    let (car_km, car_missing): (f64, f64) = squares.iter().fold((0.0, 0.0), |(a, b), s| (a + s.car_km, b + s.car_missing_km));
    println!(
        "  car-only roads (not counted): {car_missing:.1} of {car_km:.1} km without elevation, in {} squares",
        cars.len()
    );
    if let Some(out) = out {
        let row = |s: &&sidewinder_core::elevation_holes::Square| {
            json!({"lat": s.lat, "lon": s.lon, "km": s.km, "missing_km": s.missing_km, "share": s.missing_share(),
                   "ferry_km": s.ferry_km, "ferry_missing_km": s.ferry_missing_km, "car_km": s.car_km, "car_missing_km": s.car_missing_km})
        };
        let report = json!({
            "graph": graph, "elevation": g.meta()["elevation"], "points": points, "missing_points": missing, "min_km": min_km,
            "squares": squares.len(), "failed": failed.iter().map(row).collect::<Vec<_>>(), "without_some": partial.iter().map(row).collect::<Vec<_>>(),
            "ferries_without": ferries.iter().map(row).collect::<Vec<_>>(),
            "car_roads_without": cars.iter().map(row).collect::<Vec<_>>(),
        });
        std::fs::write(&out, serde_json::to_vec_pretty(&report)?)?;
    }
    if !failed.is_empty() {
        bail!("{} squares with streets have no elevation", failed.len());
    }

    Ok(())
}
