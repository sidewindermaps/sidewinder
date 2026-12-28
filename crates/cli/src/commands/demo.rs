//! `sidewinder demo`: compile the bundled Tower Grove Park OSM extract into a
//! cached graph + sidecars and start the local server with the embedded viewer.

use super::{areas, build, extract_places, hierarchy};
use crate::maps::server_app_with;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use sidewinder_core::{cost, graph, hierarchy::weights};
use sidewinder_server::place_list::PlaceList;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const EMBEDDED_PBF: &[u8] = include_bytes!("../../assets/tower-grove.osm.pbf");
const DEMO_REGION: &str = "tower-grove";
const DEMO_PROFILES: &[&str] = &["safer", "direct", "explore", "walk-chill", "walk-direct", "car"];

#[derive(clap::Args)]
pub struct Args {
    /// TCP port to listen on.
    #[arg(long, default_value_t = 8780)]
    pub port: u16,
    /// Host interface to bind (loopback by default).
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Do not open the interactive viewer in a browser automatically.
    #[arg(long)]
    pub no_open: bool,
    /// Cache directory for the compiled demo graph and sidecars.
    #[arg(long)]
    pub dir: Option<PathBuf>,
}

/// Removes an unfinished sibling staging directory on drop unless disarmed after
/// atomic rename into the final cache directory.
struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Deterministic cache key covering the embedded fixture, engine version,
/// graph format, and pre-customized profile set.
pub(crate) fn cache_key() -> String {
    let mut hasher = Sha256::new();
    hasher.update(EMBEDDED_PBF);
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(graph::FORMAT.to_le_bytes());
    for p in DEMO_PROFILES {
        hasher.update(p.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).with_context(|| format!("creating private directory {}", path.display()))?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).with_context(|| format!("creating directory {}", path.display()))?;
    }
    Ok(())
}

fn temp_fallback_cache_dir() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is thread-safe and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("sidewinder-demo-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("sidewinder-demo")
    }
}

fn default_cache_dir() -> (PathBuf, bool) {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return (PathBuf::from(xdg).join("sidewinder").join("demo"), false);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        #[cfg(target_os = "macos")]
        {
            return (PathBuf::from(home).join("Library").join("Caches").join("sidewinder").join("demo"), false);
        }
        #[cfg(not(target_os = "macos"))]
        {
            return (PathBuf::from(home).join(".cache").join("sidewinder").join("demo"), false);
        }
    }
    (temp_fallback_cache_dir(), true)
}

fn is_nonempty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn bundle_is_ready(bundle_dir: &Path) -> bool {
    let graph_path = bundle_dir.join(format!("{DEMO_REGION}.swmap"));
    let areas_path = graph::areas_path(&graph_path);
    let hier_path = sidewinder_core::hierarchy::path_for(&graph_path);
    let places_path = bundle_dir.join("places.geojson");
    let ready_path = bundle_dir.join(".ready");

    if !(ready_path.exists()
        && is_nonempty_file(&graph_path)
        && is_nonempty_file(&areas_path)
        && is_nonempty_file(&hier_path)
        && is_nonempty_file(&places_path))
    {
        return false;
    }

    let Ok(g) = graph::load(&graph_path) else {
        return false;
    };
    DEMO_PROFILES.iter().all(|name| {
        let Ok(params) = cost::Params::builtin(name, None) else {
            return false;
        };
        let profile = weights::Profile::of(&g, name, &params);
        is_nonempty_file(&weights::path_for(&hier_path, &profile))
    })
}

fn is_rename_race_error(err: &std::io::Error) -> bool {
    if matches!(err.kind(), ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty) {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY)) {
        return true;
    }
    false
}

/// Compiled demo graph bundle in `bundle_dir`.
pub(crate) struct DemoBundle {
    pub graph: PathBuf,
    pub places: PathBuf,
    pub cached: bool,
}

/// Prepare (or reuse) the compiled Tower Grove demo graph, areas, contraction
/// hierarchy, and places GeoJSON inside `base_dir/<cache_key>/` via an atomic
/// sibling staging directory.
pub(crate) fn prepare_bundle(base_dir: &Path) -> Result<DemoBundle> {
    let key = cache_key();
    let bundle_dir = base_dir.join(format!("{DEMO_REGION}-{key}"));
    let graph_path = bundle_dir.join(format!("{DEMO_REGION}.swmap"));
    let places_path = bundle_dir.join("places.geojson");

    if bundle_is_ready(&bundle_dir) {
        return Ok(DemoBundle {
            graph: graph_path,
            places: places_path,
            cached: true,
        });
    }

    fs::create_dir_all(base_dir).with_context(|| format!("creating demo cache directory {}", base_dir.display()))?;

    static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
    let stage_dir = base_dir.join(format!(".{DEMO_REGION}-{key}.tmp.{}.{seq}", std::process::id()));
    fs::create_dir_all(&stage_dir).with_context(|| format!("creating demo staging directory {}", stage_dir.display()))?;
    let mut stage_guard = TempDirGuard::new(stage_dir.clone());

    let stage_graph = stage_dir.join(format!("{DEMO_REGION}.swmap"));
    let stage_places = stage_dir.join("places.geojson");
    let stage_ready = stage_dir.join(".ready");
    let stage_pbf = stage_dir.join(format!("{DEMO_REGION}.osm.pbf"));
    fs::write(&stage_pbf, EMBEDDED_PBF).with_context(|| format!("writing embedded demo extract to {}", stage_pbf.display()))?;

    build::run(build::Args {
        pbf: stage_pbf.clone(),
        dem: None,
        region: Some(DEMO_REGION.to_string()),
        area: None,
        within: Vec::new(),
        default_speeds: None,
        format: graph::FORMAT,
        out: stage_graph.clone(),
    })?;

    areas::run(areas::Args {
        graph: stage_graph.clone(),
        pbf: stage_pbf.clone(),
        places: None,
    })?;

    hierarchy::build::run_quiet(hierarchy::build::Args {
        graph: stage_graph.clone(),
        out: None,
        dry_run: false,
        no_down: false,
        customize: DEMO_PROFILES.iter().map(|s| (*s).to_string()).collect(),
        turn_tables: Vec::new(),
        tt_format: 1,
        tt_hot_min: sidewinder_core::hierarchy::turn_table::DEFAULT_HOT_MIN,
        distance: false,
        distance_scope: None,
        perfect_prune_tt: true,
        from_hier: None,
        prune_dominated: false,
        leaf: 256,
        balance: 0.25,
        threads: None,
        order_file: None,
        fresh_order: false,
        order_rules: sidewinder_core::hierarchy::reuse::Rules {
            max_age_days: 7.0,
            max_new_share: 0.02,
            tolerance: 0.05,
        },
        expanded: false,
        lift: "stretch".to_string(),
        collapse: false,
        within: None,
    })?;

    extract_places::run(extract_places::Args {
        pbf: stage_pbf.clone(),
        out: stage_places,
        region: Some(DEMO_REGION.to_string()),
        bbox: None,
        min_quality: None,
    })?;

    let _ = fs::remove_file(&stage_pbf);
    fs::write(&stage_ready, b"ok\n").with_context(|| format!("writing ready marker {}", stage_ready.display()))?;
    ensure!(
        bundle_is_ready(&stage_dir),
        "staged demo bundle {} is missing required sidecars",
        stage_dir.display()
    );

    if bundle_dir.exists() && !bundle_is_ready(&bundle_dir) {
        let _ = fs::remove_dir_all(&bundle_dir);
    }

    match fs::rename(&stage_dir, &bundle_dir) {
        Ok(()) => {
            stage_guard.disarm();
            Ok(DemoBundle {
                graph: graph_path,
                places: places_path,
                cached: false,
            })
        }
        Err(err) if is_rename_race_error(&err) && bundle_is_ready(&bundle_dir) => {
            // Another process completed the exact same bundle concurrently; Drop cleans up `stage_dir`.
            Ok(DemoBundle {
                graph: graph_path,
                places: places_path,
                cached: true,
            })
        }
        Err(err) => Err(err).with_context(|| format!("publishing demo cache {} -> {}", stage_dir.display(), bundle_dir.display())),
    }
}

fn is_headless_env() -> bool {
    if std::env::var_os("CI").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if std::env::var("TERM").is_ok_and(|t| t == "dumb") {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display && !has_wayland {
            return true;
        }
    }
    false
}

fn try_open_browser(url: &str) {
    if is_headless_env() {
        return;
    }
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(not(target_os = "macos"))]
    let cmd = "xdg-open";

    let _ = Command::new(cmd)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn display_url(host: &str, port: u16) -> String {
    let shown_host = match host {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        h if h.contains(':') && !h.starts_with('[') => return format!("http://[{h}]:{port}/"),
        other => other,
    };
    format!("http://{shown_host}:{port}/")
}

pub fn run(args: Args) -> Result<()> {
    let t0 = Instant::now();
    let (base_dir, is_temp_fallback) = match args.dir {
        Some(dir) => (dir, false),
        None => default_cache_dir(),
    };
    if is_temp_fallback {
        ensure_private_dir(&base_dir)?;
    }
    let bundle = prepare_bundle(&base_dir)?;
    let prep_elapsed = t0.elapsed();
    if bundle.cached {
        eprintln!("demo: reused cached graph in {:.2}s ({})", prep_elapsed.as_secs_f64(), bundle.graph.display());
    } else {
        eprintln!(
            "demo: compiled embedded Tower Grove Park extract in {:.2}s ({})",
            prep_elapsed.as_secs_f64(),
            bundle.graph.display()
        );
    }

    let places = PlaceList::load(&bundle.places).map_err(anyhow::Error::msg)?;
    let places = Arc::new(places);
    let app = server_app_with(std::slice::from_ref(&bundle.graph), false, false, true)?
        .with_place_source(places.clone())
        .with_ref_source(places)
        .with_explore()
        .with_bind_host(&args.host);
    app.warm();

    let host = args.host;
    let port = args.port;
    let no_open = args.no_open;

    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async move {
        let tcp = tokio::net::TcpListener::bind((host.as_str(), port))
            .await
            .with_context(|| format!("binding {host}:{port}"))?;
        let actual_port = tcp.local_addr()?.port();
        let url = display_url(&host, actual_port);
        println!("Sidewinder demo ready at {url}");
        println!("API endpoints: {url}v1/health, {url}v1/route, {url}v1/compare, {url}v1/tradeoffs, {url}v1/annotate");
        println!("Press Ctrl+C to stop.");
        let _ = std::io::stdout().flush();
        if !no_open {
            try_open_browser(&url);
        }
        sidewinder_server::serve_listener(app, tcp).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn embedded_fixture_is_compact_and_valid() {
        assert!(EMBEDDED_PBF.len() > 100_000);
        assert!(EMBEDDED_PBF.len() < 1_000_000, "embedded demo fixture should stay under 1 MB");
    }

    #[test]
    fn prepare_bundle_stages_atomically_verifies_weights_and_reuses_cache() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("sidewinder-demo-unit-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);

        let first = prepare_bundle(&dir).expect("first build");
        assert!(!first.cached);
        assert!(first.graph.exists());
        assert!(graph::areas_path(&first.graph).exists());
        assert!(sidewinder_core::hierarchy::path_for(&first.graph).exists());
        assert!(first.places.exists());
        assert!(bundle_is_ready(first.graph.parent().unwrap()));

        // No leftover sibling `.tmp.*` directories remain after atomic publish.
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover.is_empty(), "leftover staging dirs: {leftover:?}");

        let second = prepare_bundle(&dir).expect("cached reuse");
        assert!(second.cached);
        assert_eq!(first.graph, second.graph);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_fallback_cache_dir_is_uid_scoped_and_private() {
        let p = temp_fallback_cache_dir();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let uid = unsafe { libc::geteuid() };
            assert!(p.file_name().unwrap().to_string_lossy().ends_with(&format!("-{uid}")));
            let probe = std::env::temp_dir().join(format!("sidewinder-demo-perm-probe-{}-{}", std::process::id(), uid));
            let _ = fs::remove_dir_all(&probe);
            ensure_private_dir(&probe).unwrap();
            let mode = fs::metadata(&probe).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            let _ = fs::remove_dir_all(&probe);
        }
    }

    #[test]
    fn display_url_normalizes_wildcard_and_ipv6() {
        assert_eq!(display_url("127.0.0.1", 8780), "http://127.0.0.1:8780/");
        assert_eq!(display_url("0.0.0.0", 8780), "http://127.0.0.1:8780/");
        assert_eq!(display_url("::1", 8780), "http://[::1]:8780/");
        assert_eq!(display_url("localhost", 9000), "http://localhost:9000/");
    }
}
