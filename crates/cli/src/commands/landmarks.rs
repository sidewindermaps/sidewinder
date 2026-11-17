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
    #[arg(long)]
    graph: PathBuf,
    /// The built-in profiles to give landmarks (their models), comma-separated;
    /// Safer, Direct and Explore by default. The old names still work.
    #[arg(long, default_value = "safer,direct,explore")]
    models: String,
    /// Of those, the ones given regional tiles (L03, historical notes)
    /// instead of a continental set; empty for an L02 file of continental sets.
    #[arg(long, default_value = "safer")]
    tiles: String,
    /// Tiles worked out at once; limited further by --tile-memory-mib.
    #[arg(long, default_value_t = 4)]
    workers: usize,
    /// Admission budget for estimated tile workspaces, MiB; limits --workers.
    /// Excludes shared graph/weights, allocator retention and file cache.
    /// Includes a 1 GiB per-worker heap allowance, not a hard RSS bound.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    tile_memory_mib: Option<u64>,
    /// Landmarks per model (default: 16 for Calm, 8 for Direct beside tiled Calm, else 16, 12 for Explore, 8 for car).
    #[arg(long)]
    count: Option<usize>,
    /// Changes to every model listed, as JSON (experiments: a custom
    /// profile's floor set, historical notes). The rebuild never uses it.
    #[arg(long)]
    params: Option<String>,
    /// Add the car's continental set of 8 (#91; on request only: the
    /// rebuild enables it by region). Same as listing `car` in --models.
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
