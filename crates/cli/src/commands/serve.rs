//! `sidewinder serve`: Sidewinder's API over HTTP (docs/API.md).
use super::clients;
use crate::maps::{customizer_settings, parse_customize_tt, server_app_with};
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
    #[arg(long, required_unless_present = "graphs", display_order = 7)]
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
    /// Low-priority worker threads per active customization lane (scalar `.w`,
    /// and `.tt` when `--customize-tt` is enabled); defaults to a third of
    /// search workers, at least two.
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
    /// Custom profiles' exact Turn-Table CCH sidecars (`.tt`), customized on
    /// demand: `REGION=N` keeps up to N cached `.tt` files for that region
    /// (at most 8); repeatable. Unlisted regions or 0 disable custom `.tt`.
    #[arg(long, value_name = "REGION=N", display_order = 35)]
    pub customize_tt: Vec<String>,
    /// Maximum new on-demand `.tt` customizations per hour across the server.
    #[arg(long, default_value_t = serve::customizer::TT_PER_HOUR, display_order = 36)]
    pub customize_tt_per_hour: usize,
    /// Maximum new public `customize`-capability `.tt` customizations per hour
    /// across the server (0 disables public `.tt` builds; clamped below
    /// `--customize-tt-per-hour` so internal always retains capacity).
    #[arg(long, default_value_t = 0, display_order = 37)]
    pub customize_tt_public_per_hour: usize,
    /// Optional stricter minimum free disk space in GB preserved after `.tt`
    /// output and transient spill estimates; defaults to `--customize-keep-free-gb`
    /// (values below `--customize-keep-free-gb` are ignored).
    #[arg(long, value_name = "GB", display_order = 38)]
    pub customize_tt_keep_free_gb: Option<f64>,
    /// Global frontal and contribution-block RAM cap in MiB for on-demand `.tt`
    /// builds (64..=2048, default 384).
    #[arg(long, value_name = "MIB", default_value_t = serve::customizer::DEFAULT_TT_FRONTAL_MB, display_order = 39)]
    pub customize_tt_frontal_mb: usize,
    /// Qualifying `/v1/route` or `/v1/matrix` hits within one hour before an
    /// internal custom profile auto-promotes to a `.tt` build; 0 disables.
    #[arg(long, default_value_t = 0, display_order = 40)]
    pub customize_tt_auto_hits: usize,
    /// Qualifying `/v1/route` or `/v1/matrix` hits within one hour before a
    /// public `customize`-capability profile auto-promotes to a `.tt` build;
    /// 0 disables.
    #[arg(long, default_value_t = 0, display_order = 41)]
    pub customize_tt_public_auto_hits: usize,
    /// Mount the embedded interactive local viewer at `/`, `/explore`, and `/demo`.
    #[arg(long, display_order = 42)]
    pub explore: bool,
    /// Graph files to serve (shorthand for repeating `--graph`).
    #[arg(value_name = "GRAPH", display_order = 43)]
    pub graphs: Vec<PathBuf>,
    /// Extra hostname or IP allowed in `Host`/`Origin` headers on an open
    /// (keyless) server alongside loopback (for Docker service names, LAN IPs,
    /// or reverse proxies); repeatable. Ignored when API keys are configured.
    #[arg(long, value_name = "HOST", display_order = 44)]
    pub allow_host: Vec<String>,
}

impl Args {
    /// All graph paths provided via `--graph` and positional arguments, in order.
    pub fn graph_paths(&self) -> Vec<PathBuf> {
        let mut out = self.graph.clone();
        out.extend(self.graphs.iter().cloned());
        out
    }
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
    customizer.tt_files = parse_customize_tt(&args.customize_tt)?;
    customizer.tt_per_hour = args.customize_tt_per_hour;
    customizer.tt_public_per_hour = args.customize_tt_public_per_hour;
    if let Some(gb) = args.customize_tt_keep_free_gb {
        anyhow::ensure!(gb.is_finite() && gb >= 0.0, "--customize-tt-keep-free-gb is a size in GB");
        customizer.tt_keep_free = Some((gb * 1e9) as u64);
    }
    anyhow::ensure!(
        (serve::customizer::MIN_TT_FRONTAL_MB..=serve::customizer::MAX_TT_FRONTAL_MB).contains(&args.customize_tt_frontal_mb),
        "--customize-tt-frontal-mb must be between {} and {} MiB",
        serve::customizer::MIN_TT_FRONTAL_MB,
        serve::customizer::MAX_TT_FRONTAL_MB
    );
    customizer.tt_frontal_mb = args.customize_tt_frontal_mb;
    customizer.tt_auto_hits = args.customize_tt_auto_hits;
    customizer.tt_public_auto_hits = args.customize_tt_public_auto_hits;
    // Keys callers must send (Authorization: Bearer <key>), comma-separated.
    let keys = api_keys()?;
    for host in &args.allow_host {
        serve::origins::normalize_allowed_host(host).map_err(|msg| anyhow::anyhow!("{msg}: {host:?}"))?;
    }
    let graphs = args.graph_paths();
    let mut app = server_app_with(&graphs, args.lazy_weights, args.transit, !args.no_hierarchy)?
        .with_keys(keys)
        .with_allowed_hosts(&args.allow_host)
        .with_usage_dir(args.usage_dir.clone().or_else(clients::usage_dir))?;
    if args.explore {
        app = app.with_explore();
    }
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
    fn customize_tt_flags_default_disabled_and_parse_overrides() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::Args,
        }
        let defaults = Wrapper::try_parse_from(["serve", "--graph", "region.swmap"]).unwrap().args;
        assert!(defaults.customize_tt.is_empty());
        assert_eq!(defaults.customize_tt_per_hour, sidewinder_server::customizer::TT_PER_HOUR);
        assert_eq!(defaults.customize_tt_public_per_hour, 0);
        assert_eq!(defaults.customize_tt_keep_free_gb, None);
        assert_eq!(defaults.customize_tt_frontal_mb, sidewinder_server::customizer::DEFAULT_TT_FRONTAL_MB);
        assert_eq!(defaults.customize_tt_auto_hits, 0);
        assert_eq!(defaults.customize_tt_public_auto_hits, 0);

        let custom = Wrapper::try_parse_from([
            "serve",
            "--graph",
            "region.swmap",
            "--customize-tt",
            "europe=2",
            "--customize-tt",
            "north-america=1",
            "--customize-tt-per-hour",
            "4",
            "--customize-tt-public-per-hour",
            "1",
            "--customize-tt-keep-free-gb",
            "80",
            "--customize-tt-frontal-mb",
            "512",
            "--customize-tt-auto-hits",
            "10",
            "--customize-tt-public-auto-hits",
            "20",
        ])
        .unwrap()
        .args;
        assert_eq!(custom.customize_tt, vec!["europe=2", "north-america=1"]);
        assert_eq!(custom.customize_tt_per_hour, 4);
        assert_eq!(custom.customize_tt_public_per_hour, 1);
        assert_eq!(custom.customize_tt_keep_free_gb, Some(80.0));
        assert_eq!(custom.customize_tt_frontal_mb, 512);
        assert_eq!(custom.customize_tt_auto_hits, 10);
        assert_eq!(custom.customize_tt_public_auto_hits, 20);
        let parsed = crate::maps::parse_customize_tt(&custom.customize_tt).unwrap();
        assert_eq!(parsed.get("europe"), Some(&2));
        assert_eq!(parsed.get("north-america"), Some(&1));
        assert!(crate::maps::parse_customize_tt(&["europe=9".to_string()]).is_err());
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

    #[test]
    fn serve_accepts_explore_flag_and_positional_graphs() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::Args,
        }
        let parsed = Wrapper::try_parse_from([
            "serve",
            "a.swmap",
            "b.swmap",
            "--explore",
            "--allow-host",
            "sidewinder",
            "--allow-host",
            "fd00::1",
        ])
        .unwrap()
        .args;
        assert!(parsed.explore);
        assert_eq!(parsed.allow_host, vec!["sidewinder", "fd00::1"]);
        assert_eq!(
            parsed.graph_paths(),
            vec![std::path::PathBuf::from("a.swmap"), std::path::PathBuf::from("b.swmap")]
        );

        let mixed = Wrapper::try_parse_from(["serve", "--graph", "a.swmap", "b.swmap"]).unwrap().args;
        assert!(!mixed.explore);
        assert_eq!(
            mixed.graph_paths(),
            vec![std::path::PathBuf::from("a.swmap"), std::path::PathBuf::from("b.swmap")]
        );

        assert!(Wrapper::try_parse_from(["serve", "--explore"]).is_err());
    }
}
