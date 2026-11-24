//! `sidewinder serve`: Sidewinder's API over HTTP (docs/API.md).
use super::clients;
use crate::maps::{customizer_settings, server_app_with};
use crate::peak_rss_mb;
use anyhow::Result;
use sidewinder_server::place_list::PlaceList;
use sidewinder_server::{self as serve, App};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// `serve`'s flags: the engine's. A binary that adds its own (the cloud's)
/// flattens these beside them. Each flag's `display_order` keeps `--help`
/// in one order across both.
#[derive(clap::Args)]
pub struct Args {
    /// Hashed client keys and plans, reloaded every five seconds.
    #[arg(long, display_order = 1)]
    pub clients: Option<PathBuf>,
    /// Daily counts; defaults to $STATE_DIRECTORY/usage when set.
    #[arg(long, display_order = 6)]
    pub usage_dir: Option<PathBuf>,
    /// A map to serve; repeat it for each region's, North America's first.
    #[arg(long, required = true, display_order = 7)]
    pub graph: Vec<PathBuf>,
    /// The address to listen on: this machine only by default; 0.0.0.0 for every interface.
    #[arg(long, default_value = "127.0.0.1", display_order = 8)]
    pub host: String,
    #[arg(long, default_value_t = 8780, display_order = 9)]
    pub port: u16,
    /// Searches at once (one per hardware thread if not given); more wait, then answer "busy".
    #[arg(long, display_order = 10)]
    pub workers: Option<usize>,
    /// Drives at once; defaults to max(1, workers / 6), within the search limit.
    #[arg(long, display_order = 11)]
    pub car_workers: Option<usize>,
    /// Fixed walking parameters by model, from a JSON file. Loopback only.
    #[arg(long, display_order = 12)]
    pub walk_params: Option<PathBuf>,
    /// Work out bike weights during search on every map, the first too;
    /// skip the graph-wide profile warm-up.
    #[arg(long, display_order = 13)]
    pub lazy_weights: bool,
    /// Serve transit (#98, phase 1): each map's `<graph>.transit`, and
    /// the /v1/transit endpoints. Off by default until signed off.
    #[arg(long, display_order = 14)]
    pub transit: bool,
    /// Regional docks JSON file, or DIR/<region>/current.share.json; repeatable.
    #[arg(long, display_order = 19)]
    pub share: Vec<PathBuf>,
    /// Leave each map's hierarchy (`<graph>.hier` and its weights, #87)
    /// unread: long trips search under landmarks, as before 0.37.0.
    #[arg(long, display_order = 21)]
    pub no_hierarchy: bool,
    /// Custom profiles' own long-trip weights, made on demand (#87,
    /// milestone 6): REGION=N keeps up to N files for the region (at
    /// most 16); repeatable. A region not named, or 0, has none.
    #[arg(long, value_name = "REGION=N", display_order = 22)]
    pub customize: Vec<String>,
    /// Where the customized files live, a directory a region; defaults
    /// to $STATE_DIRECTORY/potentials, else `potentials` in the working directory.
    #[arg(long, display_order = 23)]
    pub customize_dir: Option<PathBuf>,
    /// The free disk, in GB, a customization never takes the server
    /// below (the launcher script passes what the next pull needs).
    #[arg(long, default_value_t = 50.0, display_order = 24)]
    pub customize_keep_free_gb: f64,
    /// Memory reserved beyond customization's estimate, decimal GB.
    #[arg(long, default_value_t = 6.0, display_order = 25)]
    pub customize_memory_margin_gb: f64,
    /// A directory that may hold `rebuild.lock`, opened read-only: a customization
    /// waits while a rebuild holds it. Defaults to the working directory, where a
    /// missing lock means no rebuild to wait for.
    #[arg(long, display_order = 26)]
    pub customize_root: Option<PathBuf>,
    /// The customizer's threads, at the lowest priority; defaults to a
    /// third of the search workers, at least two.
    #[arg(long, display_order = 27)]
    pub customize_threads: Option<usize>,
    /// New customizations an hour on the whole server; past it a
    /// profile's own weights wait for the next hour.
    #[arg(long, default_value_t = serve::customizer::PER_HOUR, display_order = 28)]
    pub customize_per_hour: usize,
    /// A custom profile's long leg whose first search settles this many
    /// directions or more (cut off or not; the detour cap's retries aren't
    /// counted) asks for the profile's own weights, whatever its λ, when
    /// the key may ask (#84). The log's `custom long leg` lines say what
    /// each leg's first search settled.
    #[arg(long, default_value_t = serve::customizer::AFTER_SETTLED, display_order = 28)]
    pub customize_after_settled: usize,
    /// Places of your own, a GeoJSON file (docs/API.md, "A places file"):
    /// `passPlaces` and a pass-by point's `place` read it. Read once at
    /// start; a bad file refuses to start. A server takes one source of
    /// places: not with the cloud binary's `--places`.
    #[arg(long, value_name = "FILE", display_order = 29)]
    pub place_list: Option<PathBuf>,
}

/// When `app` started, for `run`'s "ready in".
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// The server with everything the engine owns: its maps, keys from the
/// environment, the usage directory, the client store, the workers, the car
/// workers, walking parameters, share docks and the customizer.
pub fn app(args: &Args) -> Result<App> {
    STARTED.get_or_init(Instant::now);
    // The cheap check first: a bad file refuses before a map is read.
    let places = args
        .place_list
        .as_deref()
        .map(PlaceList::load)
        .transpose()
        .map_err(anyhow::Error::msg)?
        .inspect(|list| eprintln!("place list: {} places", list.len()));
    let mut customizer = customizer_settings(
        &args.customize,
        args.customize_dir.clone(),
        args.customize_keep_free_gb,
        args.customize_threads,
        args.workers,
    )?;
    anyhow::ensure!(
        args.customize_memory_margin_gb.is_finite() && args.customize_memory_margin_gb >= 0.0,
        "--customize-memory-margin-gb is a size in GB"
    );
    customizer.memory_margin = (args.customize_memory_margin_gb * 1e9) as u64;
    customizer.root = args.customize_root.clone().unwrap_or_else(|| PathBuf::from("."));
    customizer.per_hour = args.customize_per_hour;
    customizer.after_settled = args.customize_after_settled;
    // Keys callers must send (Authorization: Bearer <key>), comma-separated.
    let keys = api_keys()?;
    let mut app = server_app_with(&args.graph, args.lazy_weights, args.transit, !args.no_hierarchy)?
        .with_keys(keys)
        .with_usage_dir(args.usage_dir.clone().or_else(clients::usage_dir))?;
    if let Some(path) = &args.clients {
        app = app.with_clients(path.clone())?;
    }
    if let Some(n) = args.workers {
        app = app.with_workers(n);
    }
    if let Some(n) = args.car_workers {
        app = app.with_car_workers(n);
    }
    if let Some(path) = &args.walk_params {
        let changes = serde_json::from_slice(&std::fs::read(path)?)?;
        app = app.with_walk_params(&changes)?;
    }
    app = app.with_share(args.share.clone())?;
    app = app.with_customizer(&customizer)?;
    if let Some(list) = places {
        // Its places are passed (`passPlaces`, `place`) and routed to (`ref`).
        let list = Arc::new(list);
        app = app.with_place_source(list.clone()).with_ref_source(list);
    }
    Ok(app)
}

/// Warms `app` and serves it until asked to stop.
pub fn run(app: App, args: &Args) -> Result<()> {
    if app.keys().open() {
        eprintln!("no SIDEWINDER_API_KEYS: open to anyone");
    }
    app.warm();
    let started = STARTED.get_or_init(Instant::now);
    eprintln!("ready in {:.1?}; peak memory {:.0} MB", started.elapsed(), peak_rss_mb());
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve::serve(app, &args.host, args.port))?;

    Ok(())
}

// Shared by Serve and the isolated environment regression test below.
fn api_keys() -> Result<Vec<String>> {
    match std::env::var("SIDEWINDER_API_KEYS") {
        Ok(value) => sidewinder_server::clients::parse_api_keys(&value),
        Err(_) => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod environment_tests {
    #[test]
    fn api_keys_read_in_child() {
        if let Ok(expected) = std::env::var("EXPECTED_KEYS") {
            let keys = super::api_keys();
            if expected == "ERROR" {
                assert!(keys.unwrap_err().to_string().contains("Configured API keys"));
            } else {
                assert_eq!(keys.unwrap().join(","), expected);
            }
        }
    }

    #[test]
    fn serve_keys_read_only_the_sidewinder_name() {
        // BYWAY_API_KEYS is the deployment's to map (the launcher script).
        for (new, old, expected) in [
            (Some(" new-one, new-two "), Some("old"), "new-one,new-two"),
            (None, Some("old"), ""),
            (Some(""), Some("old"), "ERROR"),
            (Some(" , , "), None, "ERROR"),
            (Some(" first, , second, "), None, "first,second"),
            (None, None, ""),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "commands::serve::environment_tests::api_keys_read_in_child"])
                .env_remove("SIDEWINDER_API_KEYS")
                .env_remove("BYWAY_API_KEYS")
                .env("EXPECTED_KEYS", expected);
            if let Some(v) = new {
                child.env("SIDEWINDER_API_KEYS", v);
            }
            if let Some(v) = old {
                child.env("BYWAY_API_KEYS", v);
            }
            assert!(child.status().unwrap().success());
        }
    }
}
