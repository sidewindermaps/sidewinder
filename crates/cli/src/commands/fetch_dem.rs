//! `sidewinder fetch-dem`: download Copernicus GLO-30 / GLO-90 elevation GeoTIFFs.
//!
//! Fetches missing 1° Copernicus DEM tiles from the public AWS S3 buckets
//! (`copernicus-dem-30m` and `copernicus-dem-90m`) for a bounding box, an
//! OpenStreetMap PBF extract, a built map, or a cells list from
//! `sidewinder elevation-cells`. Existing non-empty tiles are skipped,
//! partial writes use an atomic `.part` swap, and sea squares (404 in both
//! resolutions) are recorded in `<out>/unpublished.txt`.

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use sidewinder_core::graph;
use sidewinder_osm::pbf::Pbf;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const UNPUBLISHED_FILE: &str = "unpublished.txt";
const GLO30_BASE: &str = "https://copernicus-dem-30m.s3.amazonaws.com";
const GLO90_BASE: &str = "https://copernicus-dem-90m.s3.amazonaws.com";

#[derive(clap::Args)]
pub struct Args {
    /// Bounding box to fetch: west,south,east,north in decimal degrees.
    #[arg(long, allow_hyphen_values = true, conflicts_with_all = ["pbf", "graph", "cells"])]
    pub bbox: Option<String>,
    /// OpenStreetMap PBF extract: scan node locations to find required 1° tiles.
    #[arg(long, conflicts_with_all = ["bbox", "graph", "cells"])]
    pub pbf: Option<PathBuf>,
    /// Built map file: fetch every 1° tile containing streets or geometry.
    #[arg(long, conflicts_with_all = ["bbox", "pbf", "cells"])]
    pub graph: Option<PathBuf>,
    /// File of "lat lon [junctions]" lines (or "-" for stdin), as printed by `elevation-cells`.
    #[arg(long, conflicts_with_all = ["bbox", "pbf", "graph"])]
    pub cells: Option<PathBuf>,
    /// Output directory for downloaded GeoTIFF tiles (created if missing).
    #[arg(long)]
    pub out: PathBuf,
    /// Target Copernicus DEM resolution in metres: 30 (GLO-30) or 90 (GLO-90).
    #[arg(long, default_value_t = 30)]
    pub resolution: u8,
    /// Minimum junction/node count in a square to use GLO-30 instead of GLO-90.
    #[arg(long)]
    pub glo30_min: Option<u64>,
    /// Concurrent download workers (1 to 32).
    #[arg(long, default_value_t = 8)]
    pub jobs: usize,
    /// Do not fall back to the other resolution when a tile returns 404.
    #[arg(long)]
    pub no_fallback: bool,
    /// Print required squares and skip downloading.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    lat: i32,
    lon: i32,
    count: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchStatus {
    Fetched(u64),
    Kept,
    Sea,
}

#[derive(Default)]
struct Summary {
    fetched_30: usize,
    kept_30: usize,
    removed_30: usize,
    fetched_90: usize,
    kept_90: usize,
    removed_90: usize,
    sea: Vec<(i32, i32)>,
    fallbacks: Vec<(i32, i32)>,
    bytes: u64,
}

/// Copernicus COG base name (without `.tif`) for a 1° south-west corner.
pub(crate) fn tile_name(lat: i32, lon: i32, resolution: u8) -> String {
    let ns = if lat >= 0 { 'N' } else { 'S' };
    let ew = if lon >= 0 { 'E' } else { 'W' };
    let cog = if resolution == 30 { 10 } else { 30 };
    format!("Copernicus_DSM_COG_{cog}_{ns}{:02}_00_{ew}{:03}_00_DEM", lat.abs(), lon.abs())
}

/// Candidate on-disk tile paths accepted by `Dem::load_dir` for `(lat, lon, resolution)`.
fn tile_paths(out: &Path, lat: i32, lon: i32, resolution: u8) -> Vec<PathBuf> {
    let name = tile_name(lat, lon, resolution);
    let mut paths = vec![out.join(format!("{name}.tif"))];
    if resolution == 30 {
        let suffix = name.split_once("_10_").map(|(_, rest)| rest.trim_end_matches("_DEM")).unwrap_or(&name);
        paths.push(out.join(format!("cop30_{suffix}.tif")));
    }
    paths
}

fn tile_url(base_30: &str, base_90: &str, lat: i32, lon: i32, resolution: u8) -> String {
    let base = if resolution == 30 { base_30 } else { base_90 };
    let name = tile_name(lat, lon, resolution);
    format!("{base}/{name}/{name}.tif")
}

fn is_tiff_header(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && (bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"))
}

fn is_valid_tile(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 8 {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    file.read_exact(&mut head).is_ok() && is_tiff_header(&head)
}

fn has_nonempty_tile(paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| is_valid_tile(p))
}

fn normalize_corner(lat: i32, lon: i32) -> Option<(i32, i32)> {
    ((-90..=90).contains(&lat) && (-180..=180).contains(&lon)).then(|| {
        let lat = if lat == 90 { 89 } else { lat };
        let lon = if lon == 180 { -180 } else { lon };
        (lat, lon)
    })
}

fn parse_bbox(raw: &str) -> Result<Vec<Cell>> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("invalid --bbox {raw:?}: expected west,south,east,north"))?;
    ensure!(parts.len() == 4, "invalid --bbox {raw:?}: expected west,south,east,north");
    let [west, south, east, north] = [parts[0], parts[1], parts[2], parts[3]];
    ensure!(
        parts.iter().all(|v| v.is_finite())
            && (-180.0..=180.0).contains(&west)
            && (-180.0..=180.0).contains(&east)
            && (-90.0..=90.0).contains(&south)
            && (-90.0..=90.0).contains(&north),
        "invalid --bbox {raw:?}: coordinates must be finite degrees within [-180,180] x [-90,90]"
    );
    ensure!(
        west <= east && south <= north,
        "invalid --bbox {raw:?}: expected west <= east and south <= north"
    );
    let lat0 = (south.floor() as i32).clamp(-90, 89);
    let lat1 = (north.floor() as i32).clamp(-90, 89);
    let lon0 = (west.floor() as i32).clamp(-180, 179);
    let lon1 = (east.floor() as i32).clamp(-180, 179);
    let mut cells = Vec::new();
    for lat in lat0..=lat1 {
        for lon in lon0..=lon1 {
            cells.push(Cell { lat, lon, count: None });
        }
    }
    Ok(cells)
}

fn parse_cells_reader(reader: impl BufRead, label: &str) -> Result<Vec<Cell>> {
    let mut squares: BTreeMap<(i32, i32), Option<u64>> = BTreeMap::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading {label}"))?;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        ensure!(cols.len() == 2 || cols.len() == 3, "{label}:{}: expected `lat lon [junctions]`", idx + 1);
        let lat: i32 = cols[0].parse().with_context(|| format!("{label}:{}: invalid lat", idx + 1))?;
        let lon: i32 = cols[1].parse().with_context(|| format!("{label}:{}: invalid lon", idx + 1))?;
        ensure!(
            (-90..=90).contains(&lat) && (-180..=180).contains(&lon),
            "{label}:{}: coordinate out of range",
            idx + 1
        );
        let (lat, lon) = normalize_corner(lat, lon).expect("checked above");
        let count = if cols.len() == 3 {
            Some(cols[2].parse::<u64>().with_context(|| format!("{label}:{}: invalid count", idx + 1))?)
        } else {
            None
        };
        squares
            .entry((lat, lon))
            .and_modify(|existing| {
                *existing = match (*existing, count) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            })
            .or_insert(count);
    }
    Ok(squares.into_iter().map(|((lat, lon), count)| Cell { lat, lon, count }).collect())
}

fn cells_from_pbf(path: &Path) -> Result<Vec<Cell>> {
    let pbf = Pbf::open(path).with_context(|| format!("opening {}", path.display()))?;
    let ranges = pbf.ranges()?;
    ranges.cover(pbf.len()).with_context(|| path.display().to_string())?;
    let per_block: Vec<BTreeMap<(i32, i32), u64>> = pbf.each(ranges.nodes.clone(), |seq, block| {
        ranges.holds(seq, block).with_context(|| path.display().to_string())?;
        let mut counts: BTreeMap<(i32, i32), u64> = BTreeMap::new();
        block
            .nodes(|_id, lon, lat, _tags| {
                let lat_deg = lat.div_euclid(10_000_000);
                let lon_deg = lon.div_euclid(10_000_000);
                if let Some(cell) = normalize_corner(lat_deg, lon_deg) {
                    *counts.entry(cell).or_insert(0) += 1;
                }
                Ok(())
            })
            .with_context(|| format!("{}: block {seq}", path.display()))?;
        Ok(counts)
    })?;
    let mut merged: BTreeMap<(i32, i32), u64> = BTreeMap::new();
    for map in per_block {
        for (cell, count) in map {
            *merged.entry(cell).or_insert(0) += count;
        }
    }
    Ok(merged.into_iter().map(|((lat, lon), n)| Cell { lat, lon, count: Some(n) }).collect())
}

fn resolve_cells(args: &Args) -> Result<Vec<Cell>> {
    if let Some(raw) = &args.bbox {
        parse_bbox(raw)
    } else if let Some(pbf) = &args.pbf {
        cells_from_pbf(pbf)
    } else if let Some(graph_path) = &args.graph {
        let g = graph::load(graph_path).with_context(|| format!("loading graph {}", graph_path.display()))?;
        let mut squares: BTreeMap<(i32, i32), u64> = BTreeMap::new();
        for ((lat, lon), junctions) in sidewinder_core::coverage::elevation_cells(&g) {
            if let Some(cell) = normalize_corner(lat, lon) {
                *squares.entry(cell).or_insert(0) += junctions;
            }
        }
        Ok(squares
            .into_iter()
            .map(|((lat, lon), junctions)| Cell {
                lat,
                lon,
                count: Some(junctions),
            })
            .collect())
    } else if let Some(cells_path) = &args.cells {
        if cells_path == Path::new("-") {
            parse_cells_reader(io::stdin().lock(), "stdin")
        } else {
            let f = File::open(cells_path).with_context(|| format!("opening {}", cells_path.display()))?;
            parse_cells_reader(BufReader::new(f), &cells_path.display().to_string())
        }
    } else {
        bail!("provide one of --bbox, --pbf, --graph, or --cells");
    }
}

fn b64_char(v: u32) -> char {
    match v {
        0..=25 => (b'A' + v as u8) as char,
        26..=51 => (b'a' + (v - 26) as u8) as char,
        52..=61 => (b'0' + (v - 52) as u8) as char,
        62 => '+',
        63 => '/',
        _ => unreachable!(),
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(b64_char((n >> 18) & 0x3f));
        out.push(b64_char((n >> 12) & 0x3f));
        if chunk.len() > 1 {
            out.push(b64_char((n >> 6) & 0x3f));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(b64_char(n & 0x3f));
        } else {
            out.push('=');
        }
    }
    out
}

struct PartGuard(PathBuf);

impl Drop for PartGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn unique_part_path(out_path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = out_path.file_name().and_then(|s| s.to_str()).unwrap_or("tile.tif");
    parent.join(format!(".{name}.part.{pid}.{seq}"))
}

fn should_verify_sha256(expected: &str, checksum_type: Option<&str>) -> bool {
    !expected.contains('-') && checksum_type.is_none_or(|t| t.eq_ignore_ascii_case("FULL_OBJECT"))
}

fn fetch_one(agent: &ureq::Agent, base_30: &str, base_90: &str, out: &Path, lat: i32, lon: i32, resolution: u8) -> Result<FetchStatus> {
    let (lat, lon) = normalize_corner(lat, lon).with_context(|| format!("invalid elevation cell ({lat}, {lon})"))?;
    ensure!(resolution == 30 || resolution == 90, "unsupported resolution {resolution}");
    let paths = tile_paths(out, lat, lon, resolution);
    if has_nonempty_tile(&paths) {
        return Ok(FetchStatus::Kept);
    }
    let dest = &paths[0];
    let part = unique_part_path(dest);
    let guard = PartGuard(part.clone());

    let url = tile_url(base_30, base_90, lat, lon, resolution);
    let mut response = agent
        .get(&url)
        .header("x-amz-checksum-mode", "ENABLED")
        .call()
        .with_context(|| format!("requesting {url}"))?;
    let status = response.status().as_u16();
    if status == 404 {
        return Ok(FetchStatus::Sea);
    }
    ensure!(status == 200, "unexpected HTTP {status} for {url}");

    let expected_len: Option<u64> = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse().ok());
    let expected_sha256: Option<String> = response
        .headers()
        .get("x-amz-checksum-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());
    let checksum_type: Option<String> = response
        .headers()
        .get("x-amz-checksum-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&part)
        .with_context(|| format!("creating {}", part.display()))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut reader = response.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut head = Vec::with_capacity(8);
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buf).with_context(|| format!("reading {url}"))?;
        if n == 0 {
            break;
        }
        if head.len() < 8 {
            let take = (8 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        writer.write_all(&buf[..n]).with_context(|| format!("writing {}", part.display()))?;
        hasher.update(&buf[..n]);
        written += n as u64;
    }
    writer.flush().with_context(|| format!("flushing {}", part.display()))?;
    let file = writer
        .into_inner()
        .map_err(|e| e.into_error())
        .with_context(|| format!("finishing {}", part.display()))?;

    ensure!(written > 0, "empty elevation tile from {url}");
    if let Some(len) = expected_len {
        ensure!(written == len, "truncated elevation tile from {url}: got {written} of {len} bytes");
    }
    if let Some(expected) = expected_sha256
        && should_verify_sha256(&expected, checksum_type.as_deref())
    {
        let actual = base64_encode(&hasher.finalize());
        ensure!(actual == expected, "SHA-256 mismatch for {url}: got {actual}, expected {expected}");
    }
    ensure!(written >= 8 && is_tiff_header(&head), "downloaded response from {url} is not a valid TIFF tile");
    file.sync_all().with_context(|| format!("syncing {}", part.display()))?;
    drop(file);
    fs::rename(&part, dest).with_context(|| format!("renaming {} to {}", part.display(), dest.display()))?;
    std::mem::forget(guard);
    Ok(FetchStatus::Fetched(written))
}

fn read_unpublished(out: &Path) -> BTreeSet<(i32, i32)> {
    let Ok(text) = fs::read_to_string(out.join(UNPUBLISHED_FILE)) else {
        return BTreeSet::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let lat: i32 = it.next()?.parse().ok()?;
            let lon: i32 = it.next()?.parse().ok()?;
            if it.next().is_none() { Some((lat, lon)) } else { None }
        })
        .collect()
}

fn record_unpublished(out: &Path, asked: &[(i32, i32)], sea: &[(i32, i32)]) -> Result<()> {
    let mut squares = read_unpublished(out);
    for c in asked {
        squares.remove(c);
    }
    for &c in sea {
        squares.insert(c);
    }
    let path = out.join(UNPUBLISHED_FILE);
    if squares.is_empty() && !path.exists() {
        return Ok(());
    }
    let part = unique_part_path(&path);
    let guard = PartGuard(part.clone());
    let mut body = String::new();
    for (lat, lon) in squares {
        body.push_str(&format!("{lat} {lon}\n"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&part)
        .with_context(|| format!("creating {}", part.display()))?;
    file.write_all(body.as_bytes()).with_context(|| format!("writing {}", part.display()))?;
    file.sync_all().with_context(|| format!("syncing {}", part.display()))?;
    drop(file);
    fs::rename(&part, &path).with_context(|| format!("renaming {} to {}", part.display(), path.display()))?;
    std::mem::forget(guard);
    Ok(())
}

fn build_agent(https_only: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(https_only)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(format!("sidewinder/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

struct FetchConfig<'a> {
    base_30: &'a str,
    base_90: &'a str,
    out: &'a Path,
    default_res: u8,
    glo30_min: Option<u64>,
    fallback: bool,
    jobs: usize,
}

fn fetch_all(agent: &ureq::Agent, cfg: &FetchConfig<'_>, cells: &[Cell]) -> Result<Summary> {
    fs::create_dir_all(cfg.out).with_context(|| format!("creating {}", cfg.out.display()))?;
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let total_bytes = AtomicU64::new(0);
    let total = cells.len();
    let summary = Mutex::new(Summary::default());
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = cfg.jobs.clamp(1, 32).min(total.max(1));

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&cell) = cells.get(idx) else {
                        break;
                    };
                    let mut res = match cfg.glo30_min {
                        Some(min) => match cell.count {
                            Some(n) if n < min => 90,
                            _ => 30,
                        },
                        None => cfg.default_res,
                    };
                    let mut status = match fetch_one(agent, cfg.base_30, cfg.base_90, cfg.out, cell.lat, cell.lon, res) {
                        Ok(st) => st,
                        Err(e) => {
                            let mut slot = first_err.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            break;
                        }
                    };
                    let mut fell_back = false;
                    if status == FetchStatus::Sea && cfg.fallback {
                        let other = if res == 30 { 90 } else { 30 };
                        match fetch_one(agent, cfg.base_30, cfg.base_90, cfg.out, cell.lat, cell.lon, other) {
                            Ok(other_status) => {
                                fell_back = res == 30 && other_status != FetchStatus::Sea;
                                res = other;
                                status = other_status;
                            }
                            Err(e) => {
                                let mut slot = first_err.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(e);
                                }
                                break;
                            }
                        }
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    let mut removed_other = 0usize;
                    if status != FetchStatus::Sea && cfg.glo30_min.is_some() {
                        let other = if res == 30 { 90 } else { 30 };
                        for p in tile_paths(cfg.out, cell.lat, cell.lon, other) {
                            if p.exists() && fs::remove_file(&p).is_ok() {
                                removed_other += 1;
                            }
                        }
                    }
                    let mut guard = summary.lock().unwrap();
                    match status {
                        FetchStatus::Fetched(bytes) => {
                            total_bytes.fetch_add(bytes, Ordering::Relaxed);
                            guard.bytes += bytes;
                            if res == 30 {
                                guard.fetched_30 += 1;
                                guard.removed_90 += removed_other;
                            } else {
                                guard.fetched_90 += 1;
                                guard.removed_30 += removed_other;
                            }
                            eprintln!("[{n}/{total}] fetched {:+} {:+} (GLO-{res}, {:.1} MB)", cell.lat, cell.lon, bytes as f64 / 1e6);
                        }
                        FetchStatus::Kept => {
                            if res == 30 {
                                guard.kept_30 += 1;
                                guard.removed_90 += removed_other;
                            } else {
                                guard.kept_90 += 1;
                                guard.removed_30 += removed_other;
                            }
                        }
                        FetchStatus::Sea => {
                            guard.sea.push((cell.lat, cell.lon));
                        }
                    }
                    if fell_back {
                        guard.fallbacks.push((cell.lat, cell.lon));
                    }
                }
            });
        }
    });

    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }
    let summary = summary.into_inner().unwrap();
    let asked: Vec<(i32, i32)> = cells.iter().map(|c| (c.lat, c.lon)).collect();
    record_unpublished(cfg.out, &asked, &summary.sea)?;
    Ok(summary)
}

pub fn run(args: Args) -> Result<()> {
    ensure!(
        args.resolution == 30 || args.resolution == 90,
        "--resolution must be 30 (GLO-30) or 90 (GLO-90)"
    );
    ensure!((1..=32).contains(&args.jobs), "--jobs must be between 1 and 32");
    let started = Instant::now();
    let cells = resolve_cells(&args)?;
    if cells.is_empty() {
        eprintln!("fetch-dem: no 1° squares found");
        return Ok(());
    }
    if args.dry_run {
        let mut kept = 0usize;
        let mut missing = 0usize;
        for c in &cells {
            let res = match args.glo30_min {
                Some(min) => match c.count {
                    Some(n) if n < min => 90,
                    _ => 30,
                },
                None => args.resolution,
            };
            let present = has_nonempty_tile(&tile_paths(&args.out, c.lat, c.lon, res));
            if present {
                kept += 1;
            } else {
                missing += 1;
            }
            println!("{} {} GLO-{res} {}", c.lat, c.lon, if present { "kept" } else { "missing" });
        }
        eprintln!("fetch-dem: dry-run: {} squares ({missing} missing, {kept} already on disk)", cells.len());
        return Ok(());
    }
    eprintln!(
        "fetch-dem: checking {} 1° square(s) into {} ({} worker{})",
        cells.len(),
        args.out.display(),
        args.jobs.min(cells.len()),
        if args.jobs.min(cells.len()) == 1 { "" } else { "s" }
    );
    let agent = build_agent(true);
    let cfg = FetchConfig {
        base_30: GLO30_BASE,
        base_90: GLO90_BASE,
        out: &args.out,
        default_res: args.resolution,
        glo30_min: args.glo30_min,
        fallback: !args.no_fallback,
        jobs: args.jobs,
    };
    let s = fetch_all(&agent, &cfg, &cells)?;
    eprintln!(
        "fetch-dem: GLO-30: {} fetched, {} kept, {} removed; GLO-90: {} fetched, {} kept, {} removed; {} at sea; {:.1} MB in {:.1?}",
        s.fetched_30,
        s.kept_30,
        s.removed_30,
        s.fetched_90,
        s.kept_90,
        s.removed_90,
        s.sea.len(),
        s.bytes as f64 / 1e6,
        started.elapsed()
    );
    if !s.fallbacks.is_empty() {
        let mut fb = s.fallbacks;
        fb.sort_unstable();
        let list: Vec<String> = fb.iter().map(|(lat, lon)| format!("{lat} {lon}")).collect();
        eprintln!("fetch-dem: {} square(s) filled from GLO-90 after GLO-30 gaps: {}", fb.len(), list.join("; "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn tile_names_cover_all_hemispheres() {
        assert_eq!(tile_name(38, -91, 30), "Copernicus_DSM_COG_10_N38_00_W091_00_DEM");
        assert_eq!(tile_name(38, -91, 90), "Copernicus_DSM_COG_30_N38_00_W091_00_DEM");
        assert_eq!(tile_name(-34, 151, 30), "Copernicus_DSM_COG_10_S34_00_E151_00_DEM");
        assert_eq!(tile_name(0, 0, 30), "Copernicus_DSM_COG_10_N00_00_E000_00_DEM");
        assert_eq!(tile_name(-1, -1, 90), "Copernicus_DSM_COG_30_S01_00_W001_00_DEM");
    }

    #[test]
    fn bbox_parsing_handles_negatives_and_rejects_inverted() {
        let cells = parse_bbox("-90.4,38.5,-89.9,39.1").unwrap();
        let coords: Vec<(i32, i32)> = cells.iter().map(|c| (c.lat, c.lon)).collect();
        assert_eq!(coords, [(38, -91), (38, -90), (39, -91), (39, -90)]);
        assert!(parse_bbox("10,20,5,25").is_err());
        assert!(parse_bbox("-200,0,0,10").is_err());
        assert!(parse_bbox("1,2,3").is_err());
    }

    #[test]
    fn cells_reader_merges_duplicates_and_skips_comments() {
        let input = "# comment\n38 -91 500\n38 -91 1200 # higher\n39 -90\n\n";
        let cells = parse_cells_reader(io::Cursor::new(input), "test").unwrap();
        assert_eq!(
            cells,
            [
                Cell {
                    lat: 38,
                    lon: -91,
                    count: Some(1200)
                },
                Cell {
                    lat: 39,
                    lon: -90,
                    count: None
                },
            ]
        );
    }

    #[test]
    fn pbf_scan_finds_tower_grove_square() {
        let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let cells = cells_from_pbf(&pbf).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!((cells[0].lat, cells[0].lon), (38, -91));
        assert!(cells[0].count.unwrap() > 100);
    }

    #[test]
    fn base64_matches_standard_sha256() {
        let digest = Sha256::digest(b"sidewinder");
        // Verify length and standard alphabet/padding (32 bytes -> 44 base64 chars ending in '=').
        let encoded = base64_encode(&digest);
        assert_eq!(encoded.len(), 44);
        assert!(encoded.ends_with('='));
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn local_http_fetch_verifies_checksum_skips_existing_and_records_sea() {
        let mut payload = b"II*\0\x08\0\0\0".to_vec();
        payload.extend_from_slice(b"fake-geotiff-bytes-for-test");
        let sha_b64 = base64_encode(&Sha256::digest(&payload));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let good_path = format!("/{0}/{0}.tif", tile_name(38, -91, 30));
        let payload_copy = payload.clone();
        let server = std::thread::spawn(move || {
            // Expect 3 requests: tile 38,-91 (200), sea 0,0 GLO-30 (404), sea 0,0 GLO-90 (404).
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap();
                let req = String::from_utf8_lossy(&req_buf[..n]);
                assert!(
                    req.lines().any(|l| l.eq_ignore_ascii_case("x-amz-checksum-mode: ENABLED")),
                    "missing x-amz-checksum-mode header in request:\n{req}"
                );
                let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                if path == good_path {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-checksum-sha256: {sha_b64}\r\nConnection: close\r\n\r\n",
                        payload_copy.len()
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(&payload_copy).unwrap();
                } else {
                    stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap();
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("sidewinder-fetch-dem-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let base = format!("http://{addr}");
        let agent = build_agent(false);
        let cells = [
            Cell {
                lat: 38,
                lon: -91,
                count: Some(5000),
            },
            Cell {
                lat: 0,
                lon: 0,
                count: Some(1),
            },
        ];
        let cfg = FetchConfig {
            base_30: &base,
            base_90: &base,
            out: &dir,
            default_res: 30,
            glo30_min: None,
            fallback: true,
            jobs: 1,
        };
        let summary = fetch_all(&agent, &cfg, &cells).unwrap();
        server.join().unwrap();

        assert_eq!(summary.fetched_30, 1);
        assert_eq!(summary.sea, [(0, 0)]);
        assert_eq!(fs::read(dir.join(format!("{}.tif", tile_name(38, -91, 30)))).unwrap(), payload);
        assert_eq!(read_unpublished(&dir), BTreeSet::from([(0, 0)]));

        // Second run skips the already-downloaded tile without touching the network.
        let again = fetch_all(&agent, &cfg, &cells[..1]).unwrap();
        assert_eq!(again.kept_30, 1);
        assert_eq!(again.fetched_30, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_rejects_redirects_and_non_tiff_payloads_and_bad_cached_tiles() {
        let dir = std::env::temp_dir().join(format!("sidewinder-fetch-dem-hardening-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Corrupt or truncated cached files must not be accepted as valid TIFFs.
        let tile = dir.join(format!("{}.tif", tile_name(38, -91, 30)));
        fs::write(&tile, b"<html>AccessDenied</html>").unwrap();
        assert!(!has_nonempty_tile(std::slice::from_ref(&tile)));
        fs::write(&tile, b"II*\0").unwrap();
        assert!(!has_nonempty_tile(std::slice::from_ref(&tile)));
        fs::write(&tile, b"MM\0*\0\0\0\x08").unwrap();
        assert!(has_nonempty_tile(std::slice::from_ref(&tile)));
        fs::remove_file(&tile).unwrap();

        let agent = build_agent(false);
        for response in [
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            "HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n<html>error</html>".to_string(),
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nII*\0".to_string(),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                stream.write_all(response.as_bytes()).unwrap();
            });
            let base = format!("http://{addr}");
            let err = fetch_one(&agent, &base, &base, &dir, 38, -91, 30).unwrap_err();
            server.join().unwrap();
            assert!(!tile.exists(), "invalid response left {tile:?}: {err}");
            let leftover: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".part"))
                .collect();
            assert!(leftover.is_empty(), "part file leaked: {leftover:?} ({err})");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipart_s3_composite_checksums_skip_strict_full_object_comparison() {
        let digest = base64_encode(&[0u8; 32]);
        let composite = format!("{digest}-4");
        assert!(should_verify_sha256(&digest, None));
        assert!(should_verify_sha256(&digest, Some("FULL_OBJECT")));
        assert!(!should_verify_sha256(&composite, None));
        assert!(!should_verify_sha256(&digest, Some("COMPOSITE")));

        let mut payload = b"II*\0\x08\0\0\0".to_vec();
        payload.extend_from_slice(b"multipart-geotiff-bytes");
        let dir = std::env::temp_dir().join(format!("sidewinder-fetch-dem-multipart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let agent = build_agent(false);

        // 1. Composite `<b64>-4` and `x-amz-checksum-type: COMPOSITE` succeed cleanly.
        for header in [
            "x-amz-checksum-sha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=-4\r\nx-amz-checksum-type: COMPOSITE\r\n",
            "x-amz-checksum-sha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=-2\r\n",
            "x-amz-checksum-sha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\r\nx-amz-checksum-type: COMPOSITE\r\n",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let payload_copy = payload.clone();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{header}Connection: close\r\n\r\n", payload_copy.len());
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&payload_copy).unwrap();
            });
            let base = format!("http://{addr}");
            let tile = dir.join(format!("{}.tif", tile_name(38, -91, 30)));
            let _ = fs::remove_file(&tile);
            let res = fetch_one(&agent, &base, &base, &dir, 38, -91, 30).unwrap();
            server.join().unwrap();
            assert_eq!(res, FetchStatus::Fetched(payload.len() as u64));
            assert_eq!(fs::read(&tile).unwrap(), payload);
        }

        // 2. Explicit `FULL_OBJECT` mismatch still fails cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_copy = payload.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-checksum-sha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\r\nx-amz-checksum-type: FULL_OBJECT\r\nConnection: close\r\n\r\n",
                payload_copy.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&payload_copy).unwrap();
        });
        let base = format!("http://{addr}");
        let tile = dir.join(format!("{}.tif", tile_name(38, -91, 30)));
        let _ = fs::remove_file(&tile);
        assert!(fetch_one(&agent, &base, &base, &dir, 38, -91, 30).is_err());
        server.join().unwrap();
        assert!(!tile.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corner_normalization_wraps_antimeridian_and_clamps_north_pole() {
        let cells = parse_cells_reader(io::Cursor::new("90 180 50\n89 -180 120\n"), "edge").unwrap();
        assert_eq!(
            cells,
            [Cell {
                lat: 89,
                lon: -180,
                count: Some(120),
            }]
        );
        assert_eq!(normalize_corner(90, 180), Some((89, -180)));
        assert_eq!(normalize_corner(91, 0), None);
        assert_eq!(normalize_corner(0, 181), None);

        // `fetch_one` normalizes (90, 180) to N89 W180.
        let dir = std::env::temp_dir().join(format!("sidewinder-fetch-dem-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let expected = dir.join(format!("{}.tif", tile_name(89, -180, 30)));
        fs::write(&expected, b"II*\0\x08\0\0\0").unwrap();
        let agent = build_agent(false);
        assert_eq!(
            fetch_one(&agent, "http://127.0.0.1:1", "http://127.0.0.1:1", &dir, 90, 180, 30).unwrap(),
            FetchStatus::Kept
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
