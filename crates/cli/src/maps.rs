//! Loading maps as the server serves them: shared by `serve`, `route`,
//! `route-trips`, `transit plan` and `api-replay`.
use anyhow::{Context, Result, bail};
use sidewinder_core::graph;
use sidewinder_server as serve;
use std::path::PathBuf;

/// Shared by HTTP serving and the socket-free server bench.
/// The server for these maps. The first (North America's) keeps its bike
/// weights; the others work them out as the search goes
/// (historical notes, "Serving the planet from 64 GB"), and so
/// does the first with `lazy_weights`.
pub fn server_app(paths: &[PathBuf], lazy_weights: bool, hierarchy: bool) -> Result<serve::App> {
    server_app_with(paths, lazy_weights, false, hierarchy)
}

/// A map's hierarchy and its profiles' weights, each refusal said in
/// the log; None without a `.hier`, or with one that's refused or has no
/// profile: the map then serves on straight-line bounds.
pub fn load_hierarchy(g: &graph::Graph, path: &std::path::Path) -> Option<std::sync::Arc<sidewinder_core::hierarchy::Pool>> {
    let hier = sidewinder_core::hierarchy::path_for(path);
    if !hier.exists() {
        return None;
    }
    match sidewinder_core::hierarchy::Pool::load(&hier, g) {
        Ok(pool) => {
            for why in &pool.refused {
                eprintln!("{why}; left out");
            }
            if pool.profiles.is_empty() {
                eprintln!("{}: no profile's weights beside it; continuing without the hierarchy", hier.display());
                return None;
            }
            Some(std::sync::Arc::new(pool))
        }
        Err(e) => {
            eprintln!(
                "{}: {e:#}; continuing without the hierarchy; run `sidewinder hierarchy --customize` again",
                hier.display()
            );
            None
        }
    }
}

/// `serve`'s customizer flags as settings (#87, milestone 6).
pub fn customizer_settings(
    files: &[String],
    dir: Option<PathBuf>,
    keep_free_gb: f64,
    threads: Option<usize>,
    workers: Option<usize>,
) -> Result<serve::customizer::Settings> {
    let mut by_region = std::collections::HashMap::new();
    for f in files {
        let (region, n) = f.split_once('=').with_context(|| format!("--customize {f}: REGION=N"))?;
        let n: usize = n.parse().with_context(|| format!("--customize {f}: N is a count of files"))?;
        anyhow::ensure!(
            n <= serve::customizer::MAX_FILES,
            "--customize {f}: at most {} files",
            serve::customizer::MAX_FILES
        );
        by_region.insert(region.to_string(), n);
    }
    anyhow::ensure!(keep_free_gb.is_finite() && keep_free_gb >= 0.0, "--customize-keep-free-gb is a size in GB");
    let workers = workers.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    Ok(serve::customizer::Settings {
        dir: dir.unwrap_or_else(|| {
            std::env::var_os("STATE_DIRECTORY")
                .map(PathBuf::from)
                // No state directory: `potentials` in the working directory.
                .unwrap_or_default()
                .join("potentials")
        }),
        root: PathBuf::from("."),
        memory_margin: 6_000_000_000,
        files: by_region,
        keep_free: (keep_free_gb * 1e9) as u64,
        threads: threads.unwrap_or_else(|| serve::customizer::Settings::threads_for(workers)),
        per_hour: serve::customizer::PER_HOUR,
        after_settled: serve::customizer::AFTER_SETTLED,
    })
}

pub fn server_app_with(paths: &[PathBuf], lazy_weights: bool, transit: bool, hierarchy: bool) -> Result<serve::App> {
    let mut app: Option<serve::App> = None;
    for (i, path) in paths.iter().enumerate() {
        let g = Box::leak(Box::new(graph::load(path)?));
        let pool = if hierarchy { load_hierarchy(g, path) } else { None };
        // Reuse the already-mapped graph and areas slices for residency reporting
        // instead of mapping the files a second time.
        let pinned_set = g.pinned_sections();
        let marks = sidewinder_core::rider_ends::Marks {
            hierarchy: pool.as_ref().and_then(|p| p.rider_ends()),
        };
        let rider_ends = rider_rule(g, path, marks);
        let mut map = serve::Map::new(g)
            .with_hierarchy(pool)
            .with_pinned_set(pinned_set)
            .with_rider_ends(rider_ends);
        // A map whose build didn't name its region goes by its file's name
        // (every live map names its own).
        if g.meta()["region"].is_null() {
            map = map.with_region(&path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default());
        }
        if lazy_weights || i > 0 {
            map = map.with_lazy_weights();
        }
        if app.as_ref().is_some_and(|a| a.maps().iter().any(|m| m.region() == map.region())) {
            bail!("two maps for {}: {}", map.region(), path.display());
        }
        eprintln!("map {}: {}", map.region(), path.display());
        match map.hierarchy() {
            Some(pool) => eprintln!(
                "hierarchy {}: {}, {} profiles ({}); {}",
                map.region(),
                pool.path.display(),
                pool.all_names().len(),
                pool.all_names().join(", "),
                map.estimate()
            ),
            None if !hierarchy => eprintln!("hierarchy {}: off (--no-hierarchy); {}", map.region(), map.estimate()),
            None => eprintln!("hierarchy {}: none; {}", map.region(), map.estimate()),
        }
        if transit {
            let tpath = serve::transit::path_for(path);
            if tpath.exists() {
                match serve::Transit::load(&tpath, g) {
                    Ok(t) => {
                        eprintln!(
                            "transit {}: {} ({} stops, {} trips)",
                            map.region(),
                            tpath.display(),
                            t.tt.stops.len(),
                            t.tt.trips.len()
                        );
                        map = map.with_transit(t);
                    }
                    // Wrong links are never served: no transit in that region.
                    Err(e) => eprintln!("transit {}: {e}; none served there", map.region()),
                }
            }
        }
        app = Some(match app {
            None => serve::App::of(map),
            Some(a) => a.with_map(map),
        });
    }
    let app = app.context("no map to serve")?;
    Ok(if transit { app.with_transit() } else { app })
}

/// Whether a map's routes may use private streets (#92), said in the log:
/// only a map with their facts whose estimates were worked out for them.
pub fn rider_rule(g: &graph::Graph, path: &std::path::Path, marks: sidewinder_core::rider_ends::Marks) -> bool {
    match sidewinder_core::rider_ends::rule(g, marks) {
        Ok(true) => {
            eprintln!("{}: private streets for riders: {}", path.display(), sidewinder_core::rider_ends::summary(g));
            true
        }
        Ok(false) => false,
        Err(why) => {
            eprintln!("{}: private streets for riders off: {why}", path.display());
            false
        }
    }
}
