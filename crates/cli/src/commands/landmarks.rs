//! `sidewinder landmarks`: landmarks for long trips (`<graph>.alt`).
use crate::peak_rss_mb;
use anyhow::{Context, Result};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::landmarks;
use std::path::PathBuf;
use std::time::Instant;

mod rss;

#[derive(clap::Args)]
pub struct Args {
    /// Built map file to compute landmarks for.
    #[arg(long)]
    graph: PathBuf,
    /// Built-in profiles to build landmarks for, comma-separated (`safer,direct,explore` by default).
    #[arg(long, default_value = "safer,direct,explore")]
    models: String,
    /// Subset of `--models` built as regional tiles instead of continental sets; empty for continental sets only.
    #[arg(long, default_value = "safer")]
    tiles: String,
    /// Tiles computed concurrently; limited further by `--tile-memory-mib`.
    #[arg(long, default_value_t = 4)]
    workers: usize,
    /// Memory budget for estimated tile workspaces in MiB; limits `--workers`.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    tile_memory_mib: Option<u64>,
    /// Landmarks per model (defaults: 16 Safer, 8 Direct beside tiled Safer else 16, 12 Explore, 8 car).
    #[arg(long)]
    count: Option<usize>,
    /// JSON parameter overrides applied to each listed model (for experiments).
    #[arg(long)]
    params: Option<String>,
    /// Also build a continental landmark set of 8 for driving (same as adding `car` to `--models`).
    #[arg(long)]
    car: bool,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        models,
        tiles,
        workers,
        tile_memory_mib,
        count,
        params,
        car,
    } = args;
    rss::start();
    eprintln!("landmark phase: load");
    let g = graph::load(&graph)?;
    eprintln!(
        "landmark graph: {} junctions, {} stretches, {} via states",
        g.n_nodes(),
        g.n_edges(),
        g.via_states.len()
    );
    let mut names: Vec<&str> = models.split(',').filter(|s| !s.is_empty()).collect();
    if car && !names.contains(&"car") {
        names.push("car");
    }
    anyhow::ensure!(
        !names.contains(&"car") || !g.car_ways.is_empty(),
        "{} has no car facts: build it again for a car set",
        graph.display()
    );
    anyhow::ensure!(!tiles.split(',').any(|s| s == "car"), "the car has a continental set, not tiles");
    let models: Vec<_> = names
        .into_iter()
        .map(|name| cost::Params::builtin(name, params.as_deref()).map(|p| (name, p)))
        .collect::<Result<_>>()?;
    // Only models being written need tile sections. The default
    // `--tiles calm` must not reserve absent Calm sections when a
    // caller asks for, say, `--models direct`.
    let tiled: Vec<&str> = models
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| tiles.split(',').any(|s| cost::canonical_model(s) == cost::canonical_model(name)))
        .collect();
    let out = landmarks::path_for(&graph);
    let mut builder = if tiled.is_empty() {
        // Always stamped, even without tiles: an unstamped L02 file
        // can't prove its weights version (#76's walking sets) or
        // its map's facility facts (#60), so it would be refused.
        landmarks::Builder::new_l03(&out, models.len(), landmarks::stamp_of(&g))?
    } else {
        // The catalog count first: every section's size before writing.
        let t = Instant::now();
        eprintln!("landmark phase: plan");
        let plan = sidewinder_core::landmark_tiles::Plan::new(&g, sidewinder_core::landmark_tiles::Grid::default());
        eprintln!("{} tiles, {} box memberships, in {:.1?}", plan.keys.len(), plan.memberships(), t.elapsed());
        let workers = if let Some(mib) = tile_memory_mib {
            let budget = mib.checked_mul(1024 * 1024).context("tile memory budget too large")?;
            let (admitted, bytes) = plan.workers_for_memory(&g, workers, budget)?;
            eprintln!(
                "landmark admission: {admitted} of {workers} workers, {:.0} MiB tile workspaces within {mib} MiB (shared memory/cache excluded)",
                bytes as f64 / 1048576.0
            );
            admitted
        } else {
            workers
        };
        let continental = models.iter().filter(|(name, _)| !tiled.contains(name)).count();
        let mut builder = landmarks::Builder::new_l03(&out, continental + 3 * plan.keys.len() * tiled.len(), landmarks::stamp_of(&g))?;
        for (name, p) in models.iter().filter(|(name, _)| tiled.contains(name)) {
            let t = Instant::now();
            eprintln!("landmark phase: {name} weights");
            let m = opened_for_landmarks(&g, cost::Metric::cached(&g, p.clone()));
            eprintln!("landmark phase: {name} tiles");
            let built = builder.add_tiles(&g, &m, &plan, workers, tile_memory_mib.is_some())?;
            eprintln!("{name}: {built} tiles in {:.1?}", t.elapsed());
        }
        builder
    };
    for (name, p) in models.into_iter().filter(|(name, _)| !tiled.contains(name)) {
        let t = Instant::now();
        // Each profile's weights are freed before starting the next one.
        eprintln!("landmark phase: {name} weights");
        let m = opened_for_landmarks(&g, cost::Metric::cached(&g, p));
        eprintln!("landmark phase: {name} continental");
        let count = count.unwrap_or(match cost::canonical_model(name) {
            "explore" => landmarks::EXPLORE_COUNT,
            "car" => landmarks::CAR_COUNT,
            // Direct beside tiled Calm: 8 is enough (MEASUREMENTS, "Direct with 8").
            "direct" if !tiled.is_empty() => landmarks::DIRECT_COUNT,
            _ => landmarks::DEFAULT_COUNT,
        });
        let built = builder.add(&g, &m, count)?;
        eprintln!("{name}: {built} landmarks in {:.1?}", t.elapsed());
    }
    if g.rider_ends {
        // Rider sets and tiles on the opened network (#92): a bound
        // for the private-street rule and for today's network alike.
        builder.mark_rider_ends();
        eprintln!(
            "landmarks: rider sets and tiles on the opened network ({})",
            sidewinder_core::rider_ends::summary(&g)
        );
    }
    eprintln!("landmark phase: finish");
    let bytes = builder.finish()?;
    eprintln!("{}: {:.1} MB; peak memory {:.0} MB", out.display(), bytes as f64 / 1e6, peak_rss_mb());

    Ok(())
}

/// A rider model with every private street open, as its landmarks are
/// worked out on a map with the facts (#92); other models as they are.
fn opened_for_landmarks<'g>(g: &'g graph::Graph, m: cost::Metric<'g>) -> cost::Metric<'g> {
    if g.rider_ends && !m.is_car() {
        m.with_rider_view(sidewinder_core::rider_ends::View::everywhere())
    } else {
        m
    }
}
