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

/// `serve`'s flags. A downstream binary adding its own endpoints flattens these
/// alongside its own flags. Each flag's `display_order` keeps `--help` ordered.
#[derive(clap::Args)]
pub struct Args {
    /// Hashed client keys and plans (`clients.json`), reloaded every five seconds.
    #[arg(long, display_order = 1)]
    pub clients: Option<PathBuf>,
    /// Daily usage counts directory; defaults to `$STATE_DIRECTORY/usage` when set.
    #[arg(long, display_order = 6)]
    pub usage_dir: Option<PathBuf>,
    /// Graph file to serve; repeat for multiple regions.
    #[arg(long, required = true, display_order = 7)]
    pub graph: Vec<PathBuf>,
    /// The address to listen on: this machine only by default; 0.0.0.0 for every interface.
    #[arg(long, default_value = "127.0.0.1", display_order = 8)]
    pub host: String,
    /// TCP port to listen on.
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
    /// Work out bike weights during search on every graph, the first too;
    /// skip the graph-wide profile warm-up.
    #[arg(long, display_order = 13)]
    pub lazy_weights: bool,
    /// MiB of lazy weights kept as they're worked out, one budget across
    /// every lazy graph (default 384); 0 keeps none.
    #[arg(long, value_name = "MIB", display_order = 14)]
    pub weight_cache_mb: Option<usize>,
    /// Enable public transit routing from each graph's `<graph>.transit` timetable
    /// and mount the `/v1/transit*` endpoints.
    #[arg(long, display_order = 21)]
    pub transit: bool,
    /// Regional bike-share docks JSON file, or `DIR/<region>/current.share.json`; repeatable.
    #[arg(long, display_order = 22)]
    pub share: Vec<PathBuf>,
    /// Leave each graph's long-trip hierarchy (`<graph>.hier` and weights) unread.
    #[arg(long, display_order = 23)]
    pub no_hierarchy: bool,
    /// Custom profiles' own long-trip weights, customized on demand:
    /// `REGION=N` keeps up to N cached weight files for that region (at most 16);
    /// repeatable. Unlisted regions or 0 disable on-demand customization.
    #[arg(long, value_name = "REGION=N", display_order = 24)]
    pub customize: Vec<String>,
    /// Directory for on-demand customized weights (one subdirectory per region);
    /// defaults to `$STATE_DIRECTORY/potentials`, else `./potentials`.
    #[arg(long, display_order = 25)]
    pub customize_dir: Option<PathBuf>,
    /// Minimum free disk space in GB that on-demand customization must preserve.
    #[arg(long, default_value_t = 50.0, display_order = 26)]
    pub customize_keep_free_gb: f64,
    /// Memory headroom reserved beyond customization's estimate, in decimal GB.
    #[arg(long, default_value_t = 6.0, display_order = 27)]
    pub customize_memory_margin_gb: f64,
    /// Optional lock file checked read-only before starting a customization:
    /// while another process holds an exclusive flock on it, customization defers.
    #[arg(long, display_order = 28)]
    pub customize_lock_file: Option<PathBuf>,
    /// Low-priority worker threads for on-demand customization; defaults to a
    /// third of search workers, at least two.
    #[arg(long, display_order = 29)]
    pub customize_threads: Option<usize>,
    /// Maximum new on-demand customizations per hour across the server.
    #[arg(long, default_value_t = serve::customizer::PER_HOUR, display_order = 30)]
    pub customize_per_hour: usize,
    /// Settled-directions threshold above which a custom profile's long leg
    /// triggers on-demand customization when permitted.
    #[arg(long, default_value_t = serve::customizer::AFTER_SETTLED, display_order = 31)]
    pub customize_after_settled: usize,
    /// Qualifying `/v1/route` hits within one hour before a public key's custom
    /// profile auto-promotes to on-demand customization; 0 disables public
    /// customization (both route promotion and `POST /v1/profiles/prepare`).
    #[arg(long, default_value_t = 0, display_order = 32)]
    pub customize_public_hits: usize,
    /// Maximum new public on-demand customizations per hour across the server;
    /// omitted defaults to max(1, per_hour / 3) (0 when per_hour <= 1), capped
    /// below per_hour. 0 disables public customization explicitly.
    #[arg(long, display_order = 33)]
    pub customize_public_per_hour: Option<usize>,
    /// GeoJSON FeatureCollection of places (docs/API.md, "A places file"):
    /// powers `passPlaces`, corner `cues`, and `ref` stops. Validated once at
    /// startup; a malformed file prevents the server from starting.
    #[arg(long, value_name = "FILE", display_order = 34)]
    pub place_list: Option<PathBuf>,
}

/// When `app` started, for `run`'s "ready in".
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// The server with everything the engine owns: its graphs, keys from the
/// environment, the usage directory, the client store, the workers, the car
/// workers, walking parameters, share docks and the customizer.
pub fn app(args: &Args) -> Result<App> {
    STARTED.get_or_init(Instant::now);
    // The cheap check first: a bad file refuses before a graph is read.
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
    customizer.lock_file = args.customize_lock_file.clone();
    customizer.per_hour = args.customize_per_hour;
    customizer.after_settled = args.customize_after_settled;
    customizer.public_hits = args.customize_public_hits;
    customizer.public_per_hour = args.customize_public_per_hour;
    // Keys callers must send (Authorization: Bearer <key>), comma-separated.
    let keys = api_keys()?;
    let mut app = server_app_with(&args.graph, args.lazy_weights, args.transit, !args.no_hierarchy)?
        .with_keys(keys)
        .with_usage_dir(args.usage_dir.clone().or_else(clients::usage_dir))?;
    if let Some(path) = &args.clients {
        app = app.with_clients(path.clone())?;
    }
    if let Some(mb) = args.weight_cache_mb {
        app = app.with_weight_cache_mb(mb);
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
        // Only SIDEWINDER_API_KEYS is read; other env vars are ignored.
        for (new, other, expected) in [
            (Some(" new-one, new-two "), Some("other"), "new-one,new-two"),
            (None, Some("other"), ""),
            (Some(""), Some("other"), "ERROR"),
            (Some(" , , "), None, "ERROR"),
            (Some(" first, , second, "), None, "first,second"),
            (None, None, ""),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "commands::serve::environment_tests::api_keys_read_in_child"])
                .env_remove("SIDEWINDER_API_KEYS")
                .env_remove("OTHER_API_KEYS")
                .env("EXPECTED_KEYS", expected);
            if let Some(v) = new {
                child.env("SIDEWINDER_API_KEYS", v);
            }
            if let Some(v) = other {
                child.env("OTHER_API_KEYS", v);
            }
            assert!(child.status().unwrap().success());
        }
    }

    #[test]
    fn customize_public_flags_default_disabled_and_parse_overrides() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::Args,
        }
        let defaults = Wrapper::try_parse_from(["serve", "--graph", "region.swmap"]).unwrap().args;
        assert_eq!(defaults.customize_public_hits, 0);
        assert_eq!(defaults.customize_public_per_hour, None);

        let custom = Wrapper::try_parse_from([
            "serve",
            "--graph",
            "region.swmap",
            "--customize",
            "na=4",
            "--customize-per-hour",
            "6",
            "--customize-public-hits",
            "3",
            "--customize-public-per-hour",
            "2",
        ])
        .unwrap()
        .args;
        assert_eq!(custom.customize_public_hits, 3);
        assert_eq!(custom.customize_public_per_hour, Some(2));
        assert_eq!(custom.customize_per_hour, 6);

        let disabled_explicit = Wrapper::try_parse_from([
            "serve",
            "--graph",
            "region.swmap",
            "--customize-public-hits",
            "3",
            "--customize-public-per-hour",
            "0",
        ])
        .unwrap()
        .args;
        assert_eq!(disabled_explicit.customize_public_hits, 3);
        assert_eq!(disabled_explicit.customize_public_per_hour, Some(0));
    }

    #[test]
    fn serve_display_orders_are_unique_and_collision_free_with_cloud_args() {
        use clap::{CommandFactory, Parser};
        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::Args,
        }
        // Reserved by downstream CloudArgs (`portal_*`, `tiers`, `places*`, `geocode*`).
        const CLOUD_ORDERS: &[usize] = &[2, 3, 4, 5, 15, 16, 17, 18, 20];
        let mut seen = std::collections::HashSet::new();
        for arg in Wrapper::command().get_arguments() {
            if matches!(arg.get_id().as_str(), "help" | "version") {
                continue;
            }
            let order = arg.get_display_order();
            assert!(
                !CLOUD_ORDERS.contains(&order),
                "flag --{} collides with CloudArgs display_order {order}",
                arg.get_id()
            );
            assert!(seen.insert(order), "duplicate display_order {order} on flag --{}", arg.get_id());
        }
    }
}
