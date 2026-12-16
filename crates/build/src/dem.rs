//! Elevation from Copernicus GLO-30: free, worldwide, 1 arc-second (about
//! 30 m). Tiles are 1° squares, cloud-optimized GeoTIFFs as published on AWS
//! (copernicus-dem-30m), read in pure Rust.
//!
//! It's a surface model, not bare earth: in cities, trees and buildings can
//! put a bump in a street. Slopes are worked out over at least 30 m so a
//! bump on a short stretch doesn't read as a wall.
//!
//! Tiles are read when first needed and kept in a bounded cache, the least
//! recently used going first: a GLO-30 tile is about 52 MB in memory, and
//! the US has about 1,200 of them. Stretches are laid out along a Hilbert
//! curve, so the builder works through a tile's streets together and the
//! cache stays small.

use anyhow::{Context, Result};
pub use sidewinder_core::kinds::Climb;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Tiles kept in memory at once: about 3.3 GB of GLO-30.
pub const MAX_TILES: usize = 64;

pub struct Tile {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
    /// The tile's south-west corner (whole degrees).
    pub lat0: i32,
    pub lon0: i32,
}

/// How a tile is cleaned toward the ground as it's read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Filter {
    Raw,
    /// The mean of each 3x3 block.
    Mean,
    /// The lowest of each 3x3 block.
    Erode,
    /// The lowest, then the mean: what Sidewinder builds with.
    ErodeMean,
}

/// A tile once it's been read: None when its file wouldn't decode.
type Slot = Arc<OnceLock<Option<Arc<Tile>>>>;

pub struct Dem {
    /// Tile files by their south-west corner (lat, lon).
    files: HashMap<(i32, i32), PathBuf>,
    filter: Filter,
    max_tiles: usize,
    /// Tiles read so far, with when each was last asked for.
    cache: Mutex<HashMap<(i32, i32), (Slot, u64)>>,
    tick: AtomicU64,
    /// Loads attempted, and time decoding and filtering successful loads.
    reads: AtomicU64,
    read_ns: AtomicU64,
}

/// Copernicus's file name for the 1° tile whose south-west corner is (lat, lon).
pub fn tile_name(lat: i32, lon: i32) -> String {
    let ns = if lat >= 0 { 'N' } else { 'S' };
    let ew = if lon >= 0 { 'E' } else { 'W' };
    format!("Copernicus_DSM_COG_10_{ns}{:02}_00_{ew}{:03}_00_DEM", lat.abs(), lon.abs())
}

/// Ways to clean a surface model (trees, roofs) toward the ground: each pixel
/// replaced by the lowest (erode) or the mean of its 3x3 neighbourhood.
#[cfg(test)]
fn filter3(t: &Tile, min: bool) -> Vec<f32> {
    let (w, h) = (t.width, t.height);
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (mut acc, mut n, mut lo) = (0.0f32, 0.0f32, f32::MAX);
            for dy in [-1i64, 0, 1] {
                for dx in [-1i64, 0, 1] {
                    let (xx, yy) = (x as i64 + dx, y as i64 + dy);
                    if xx < 0 || yy < 0 || xx >= w as i64 || yy >= h as i64 {
                        continue;
                    }
                    let v = t.data[yy as usize * w + xx as usize];
                    acc += v;
                    n += 1.0;
                    lo = lo.min(v);
                }
            }
            out[y * w + x] = if min { lo } else { acc / n };
        }
    }
    out
}

/// The same filter, keeping only the previous input row and the next output
/// row. A full output tile per worker would add about 52 MB each while tiles
/// are loaded in parallel. Keep the pixel and addition order of `filter3`.
fn filter3_in_place(t: &mut Tile, min: bool) {
    let (w, h) = (t.width, t.height);
    let mut previous = vec![0.0; w];
    let mut row = vec![0.0; w];
    for y in 0..h {
        for (x, out) in row.iter_mut().enumerate() {
            let (mut acc, mut n, mut lo) = (0.0f32, 0.0f32, f32::MAX);
            for dy in [-1i64, 0, 1] {
                let yy = y as i64 + dy;
                if yy < 0 || yy >= h as i64 {
                    continue;
                }
                let input = if dy == -1 {
                    &previous
                } else {
                    &t.data[yy as usize * w..(yy as usize + 1) * w]
                };
                for dx in [-1i64, 0, 1] {
                    let xx = x as i64 + dx;
                    if xx < 0 || xx >= w as i64 {
                        continue;
                    }
                    let v = input[xx as usize];
                    acc += v;
                    n += 1.0;
                    lo = lo.min(v);
                }
            }
            *out = if min { lo } else { acc / n };
        }
        previous.copy_from_slice(&t.data[y * w..(y + 1) * w]);
        t.data[y * w..(y + 1) * w].copy_from_slice(&row);
    }
}

impl Dem {
    /// The tiles in `dir`, named as Copernicus names them (or
    /// cop30_N38_00_W091_00.tif). Nothing is read until it's needed. Where a
    /// square has both, GLO-30 is used over GLO-90.
    pub fn load_dir(dir: &Path) -> Result<Dem> {
        let mut files: HashMap<(i32, i32), PathBuf> = HashMap::new();
        for entry in std::fs::read_dir(dir)? {
            let path: PathBuf = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.ends_with(".tif") {
                continue;
            }
            let Some(corner) = parse_corner(name) else { continue };
            let finer = |n: &str| n.contains("_COG_10_") || n.starts_with("cop30");
            match files.get(&corner) {
                Some(have) if finer(&have.to_string_lossy()) && !finer(name) => {}
                _ => {
                    files.insert(corner, path);
                }
            }
        }
        Ok(Dem {
            files,
            filter: Filter::Raw,
            // SIDEWINDER_DEM_TILES changes it, to measure a small state as if it
            // were a continent; the graph comes out the same either way.
            max_tiles: sidewinder_core::env::var("DEM_TILES")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(MAX_TILES),
            cache: Mutex::new(HashMap::new()),
            tick: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            read_ns: AtomicU64::new(0),
        })
    }

    /// The same tiles, cleaned another way as they're read.
    pub fn with_filter(self, filter: Filter) -> Dem {
        Dem {
            filter,
            cache: Mutex::new(HashMap::new()),
            ..self
        }
    }

    /// Toward the ground: the lowest of each 3x3 block (about 90 m), which
    /// drops most trees and roofs from the surface model, then the mean of
    /// each 3x3 block to smooth it. On 512 St. Louis routes this put total
    /// climbing at 0.92x reference elevation gain, against 2.7x for the raw
    /// surface model.
    pub fn cleaned(self) -> Dem {
        self.with_filter(Filter::ErodeMean)
    }

    pub fn tile_count(&self) -> usize {
        self.files.len()
    }

    /// Whether any square's elevation is GLO-90 (the lean storage policy
    /// keeps GLO-30 for towns and cities only).
    pub fn has_glo90(&self) -> bool {
        self.files
            .values()
            .any(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains("_COG_30_")))
    }

    /// Geometry is complete: release decoded tiles before the file's indexes
    /// are built. Load counts and timings still describe the whole build.
    pub(crate) fn release_tiles(&self) {
        self.cache.lock().expect("dem cache mutex poisoned").clear();
    }

    /// Cumulative loads and seconds spent in them, summed across workers.
    pub(crate) fn work(&self) -> (u64, f64) {
        (self.reads.load(Ordering::Relaxed), self.read_ns.load(Ordering::Relaxed) as f64 / 1e9)
    }

    fn read(&self, corner: (i32, i32)) -> Option<Arc<Tile>> {
        let path = self.files.get(&corner)?;
        let started = std::time::Instant::now();
        self.reads.fetch_add(1, Ordering::Relaxed);
        let decode = || -> Result<Tile> {
            let f = std::io::BufReader::new(std::fs::File::open(path)?);
            let mut dec = tiff::decoder::Decoder::new(f)?;
            let (w, h) = dec.dimensions()?;
            anyhow::ensure!(w > 0 && h > 0, "DEM tile has zero dimension ({w}x{h})");
            let expected = (w as usize).checked_mul(h as usize).context("DEM tile dimensions overflow")?;
            let data = match dec.read_image()? {
                tiff::decoder::DecodingResult::F32(v) => v,
                _ => anyhow::bail!("expected 32-bit float elevations"),
            };
            anyhow::ensure!(data.len() == expected, "DEM tile length {} != expected {expected} ({w}x{h})", data.len());
            Ok(Tile {
                width: w as usize,
                height: h as usize,
                data,
                lat0: corner.0,
                lon0: corner.1,
            })
        };
        let mut t = match decode() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("elevation: {} skipped: {e}", path.display());
                return None;
            }
        };
        if matches!(self.filter, Filter::Erode | Filter::ErodeMean) {
            filter3_in_place(&mut t, true);
        }
        if matches!(self.filter, Filter::Mean | Filter::ErodeMean) {
            filter3_in_place(&mut t, false);
        }
        self.read_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Some(Arc::new(t))
    }

    /// The tile whose south-west corner is (lat, lon), read now if it hasn't
    /// been. Threads asking for the same tile wait for one read.
    pub fn tile(&self, lat: i32, lon: i32) -> Option<Arc<Tile>> {
        let corner = (lat, lon);
        if !self.files.contains_key(&corner) {
            return None;
        }
        let now = self.tick.fetch_add(1, Ordering::Relaxed);
        let slot = {
            let mut cache = self.cache.lock().expect("dem cache mutex poisoned");
            if let Some((slot, used)) = cache.get_mut(&corner) {
                *used = now;
                slot.clone()
            } else {
                if cache.len() >= self.max_tiles
                    && let Some(oldest) = cache.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| *k)
                {
                    cache.remove(&oldest);
                }
                let slot: Slot = Arc::new(OnceLock::new());
                cache.insert(corner, (slot.clone(), now));
                slot
            }
        };
        slot.get_or_init(|| self.read(corner)).clone()
    }

    /// Metres above sea level at a point (bilinear), or None outside the tiles.
    pub fn elevation(&self, lon: f64, lat: f64) -> Option<f32> {
        let lon = tile_longitude(lon);
        self.tile(lat.floor() as i32, lon.floor() as i32)?.sample(lon, lat)
    }

    /// For many points in a row: keeps hold of the tile it's in, so the cache
    /// is only asked when the points cross into another.
    pub fn sampler(&self) -> Sampler<'_> {
        Sampler { dem: self, last: None }
    }
}

/// A tile's corner, and the tile (None where there's none).
type Held = ((i32, i32), Option<Arc<Tile>>);

pub struct Sampler<'a> {
    dem: &'a Dem,
    last: Option<Held>,
}

/// Tile corners use [-180, 180), including a sample exactly on the seam.
fn tile_longitude(lon: f64) -> f64 {
    if (-180.0..180.0).contains(&lon) {
        lon
    } else {
        let lon = sidewinder_core::geo::wrap_longitude(lon);
        if lon == 180.0 { -180.0 } else { lon }
    }
}

impl Sampler<'_> {
    pub fn elevation(&mut self, lon: f64, lat: f64) -> Option<f32> {
        let lon = tile_longitude(lon);
        let corner = (lat.floor() as i32, lon.floor() as i32);
        if self.last.as_ref().map(|l| l.0) != Some(corner) {
            self.last = Some((corner, self.dem.tile(corner.0, corner.1)));
        }
        self.last.as_ref()?.1.as_ref()?.sample(lon, lat)
    }
}

impl Tile {
    /// Metres above sea level at a point in this tile (bilinear), or None
    /// where the tile has no value.
    pub fn sample(&self, lon: f64, lat: f64) -> Option<f32> {
        let t = self;
        if t.width == 0 || t.height == 0 || t.data.len() < t.width.saturating_mul(t.height) {
            return None;
        }
        // Pixel centres sit on whole arc-seconds from the tile's north-west corner.
        let fx = (lon - t.lon0 as f64) * t.width as f64;
        let fy = ((t.lat0 + 1) as f64 - lat) * t.height as f64;
        let x0 = (fx.floor() as isize).clamp(0, t.width as isize - 1) as usize;
        let y0 = (fy.floor() as isize).clamp(0, t.height as isize - 1) as usize;
        let x1 = (x0 + 1).min(t.width - 1);
        let y1 = (y0 + 1).min(t.height - 1);
        let dx = (fx - x0 as f64).clamp(0.0, 1.0) as f32;
        let dy = (fy - y0 as f64).clamp(0.0, 1.0) as f32;
        let v = |x: usize, y: usize| t.data[y * t.width + x];
        let (a, b, c, d) = (v(x0, y0), v(x1, y0), v(x0, y1), v(x1, y1));
        if [a, b, c, d].iter().any(|z| !z.is_finite() || *z < -1000.0) {
            return None;
        }
        Some(a * (1.0 - dx) * (1.0 - dy) + b * dx * (1.0 - dy) + c * (1.0 - dx) * dy + d * dx * dy)
    }
}

/// The south-west corner in a tile's name: ..._N38_00_W091_00... (Copernicus's
/// names, or cop30_N38_00_W091_00.tif).
fn parse_corner(name: &str) -> Option<(i32, i32)> {
    for (i, c) in name.char_indices() {
        if c != 'N' && c != 'S' {
            continue;
        }
        let Some(rest) = name.get(i + 1..i + 14) else { continue };
        let (Some(lat), Some("_00_"), Some(ew), Some(lon), Some("_00")) = (
            rest.get(0..2).and_then(|v| v.parse::<i32>().ok()),
            rest.get(2..6),
            rest.get(6..7),
            rest.get(7..10).and_then(|v| v.parse::<i32>().ok()),
            rest.get(10..13),
        ) else {
            continue;
        };
        if ew != "E" && ew != "W" {
            continue;
        }
        return Some((if c == 'S' { -lat } else { lat }, if ew == "W" { -lon } else { lon }));
    }
    None
}

const SAMPLE_M: f64 = 15.0;
const SLOPE_MIN_M: f64 = 30.0;

/// A stretch's climb from its points (lon, lat) and their lengths, sampling the
/// elevation every 15 m. None when the stretch is off the tiles.
pub fn climb(dem: &mut Sampler, pts: &[[f64; 2]], seg_len: &[f64]) -> Option<Climb> {
    let total: f64 = seg_len.iter().sum();
    let mut prof: Vec<(f64, f32)> = Vec::with_capacity(pts.len() + (total / SAMPLE_M) as usize + 2);
    let mut at = 0.0;
    for (i, w) in pts.windows(2).enumerate() {
        let len = seg_len[i];
        let n = ((len / SAMPLE_M).ceil() as usize).max(1);
        for k in 0..n {
            let f = k as f64 / n as f64;
            let [lon, lat] = sidewinder_core::geo::interpolate(w[0], w[1], f);
            prof.push((at + len * f, dem.elevation(lon, lat)?));
        }
        at += len;
    }
    let last = pts.last()?;
    prof.push((total, dem.elevation(last[0], last[1])?));
    let (mut up, mut down) = (0.0f32, 0.0f32);
    for w in prof.windows(2) {
        let d = w[1].1 - w[0].1;
        if d > 0.0 { up += d } else { down -= d }
    }
    let rise = prof.last()?.1 - prof[0].1;
    let avg_slope = (rise as f64 / total.max(SLOPE_MIN_M) * 100.0) as f32;
    // The steepest window of at least 30 m, each way.
    let (mut max_fwd, mut max_bwd) = (0.0f32, 0.0f32);
    let mut j = 0;
    for i in 0..prof.len() {
        while j < prof.len() && prof[j].0 - prof[i].0 < SLOPE_MIN_M {
            j += 1;
        }
        if j >= prof.len() {
            break;
        }
        let s = ((prof[j].1 - prof[i].1) as f64 / (prof[j].0 - prof[i].0) * 100.0) as f32;
        max_fwd = max_fwd.max(s);
        max_bwd = max_bwd.max(-s);
    }
    if total < SLOPE_MIN_M {
        max_fwd = max_fwd.max(avg_slope);
        max_bwd = max_bwd.max(-avg_slope);
    }
    Some(Climb {
        up,
        down,
        avg_slope,
        max_up_fwd: max_fwd,
        max_up_bwd: max_bwd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_filters_keep_every_bit_of_the_full_tile_filters() {
        for (width, height) in [(1, 1), (1, 7), (9, 1), (4, 3), (17, 19)] {
            for voids in [false, true] {
                let data: Vec<f32> = (0..width * height)
                    .map(|i| {
                        if voids && i % 11 == 0 {
                            f32::from_bits(0x7fc0_0123)
                        } else {
                            (i as f32 * 1.2345).sin() * 3000.0 - 1000.0
                        }
                    })
                    .collect();
                for filters in [&[true][..], &[false][..], &[true, false][..]] {
                    let mut reference = Tile {
                        width,
                        height,
                        data: data.clone(),
                        lat0: 0,
                        lon0: 0,
                    };
                    let mut row = Tile {
                        data: data.clone(),
                        ..reference
                    };
                    for &min in filters {
                        reference.data = filter3(&reference, min);
                        filter3_in_place(&mut row, min);
                        assert_eq!(bytemuck::cast_slice::<_, u8>(&reference.data), bytemuck::cast_slice::<_, u8>(&row.data));
                    }
                }
            }
        }
    }

    fn write_tile(dir: &Path, lat: i32, lon: i32, metres: f32) {
        let f = std::fs::File::create(dir.join(format!("{}.tif", tile_name(lat, lon)))).unwrap();
        let mut enc = tiff::encoder::TiffEncoder::new(f).unwrap();
        enc.write_image::<tiff::encoder::colortype::Gray32Float>(4, 4, &[metres; 16]).unwrap();
    }

    #[test]
    fn climb_samples_seam_tiles_instead_of_the_other_side_of_the_world() {
        let dir = std::env::temp_dir().join(format!("sidewinder-dem-seam-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_tile(&dir, 0, 179, 100.0);
        write_tile(&dir, 0, -180, 110.0);
        let dem = Dem::load_dir(&dir).unwrap();
        assert_eq!(dem.elevation(180.0, 0.5), Some(110.0));
        for reverse in [false, true] {
            let mut pts = [[179.9999, 0.5], [-179.9999, 0.5]];
            if reverse {
                pts.reverse();
            }
            let length = sidewinder_core::geo::haversine(pts[0], pts[1]);
            let c = climb(&mut dem.sampler(), &pts, &[length]).expect("all samples stay on the two seam tiles");
            assert_eq!((c.up, c.down), if reverse { (0.0, 10.0) } else { (10.0, 0.0) });
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn corners_from_names() {
        assert_eq!(parse_corner("Copernicus_DSM_COG_10_N38_00_W091_00_DEM.tif"), Some((38, -91)));
        assert_eq!(parse_corner("Copernicus_DSM_COG_30_S12_00_E130_00_DEM.tif"), Some((-12, 130)));
        assert_eq!(parse_corner("cop30_N38_00_W090_00.tif"), Some((38, -90)));
        assert_eq!(parse_corner("readme.tif"), None);
    }

    #[test]
    fn says_whether_any_square_is_glo90() {
        let dir = std::env::temp_dir().join(format!("sidewinder-dem-glo90-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_tile(&dir, 38, -91, 100.0);
        assert!(!Dem::load_dir(&dir).unwrap().has_glo90());
        let f = std::fs::File::create(dir.join("Copernicus_DSM_COG_30_N39_00_W091_00_DEM.tif")).unwrap();
        tiff::encoder::TiffEncoder::new(f)
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(4, 4, &[50.0; 16])
            .unwrap();
        assert!(Dem::load_dir(&dir).unwrap().has_glo90());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tiles_are_read_when_needed_and_few_are_kept() {
        let dir = std::env::temp_dir().join(format!("sidewinder-dem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (lon, metres) in [(-91, 100.0), (-90, 200.0), (-89, 300.0)] {
            write_tile(&dir, 38, lon, metres);
        }
        let mut dem = Dem::load_dir(&dir).unwrap().cleaned();
        dem.max_tiles = 2;
        assert_eq!(dem.tile_count(), 3);
        let mut s = dem.sampler();
        assert_eq!(s.elevation(-90.5, 38.5), Some(100.0));
        assert_eq!(s.elevation(-89.5, 38.5), Some(200.0));
        assert_eq!(s.elevation(-88.5, 38.5), Some(300.0));
        assert!(dem.cache.lock().unwrap().len() <= 2, "the oldest tile goes");
        assert_eq!(dem.elevation(-90.5, 38.5), Some(100.0), "and is read again when it's wanted");
        assert_eq!(dem.elevation(-80.5, 38.5), None, "no tile there");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_zero_dim_and_mismatched_length_tiffs_return_none_without_panicking() {
        let dir = std::env::temp_dir().join(format!("sidewinder-dem-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1) Zero-dimension TIFF: patch IFD ImageWidth tag (256) to 0.
        let base_path = dir.join(format!("{}.tif", tile_name(38, -91)));
        {
            let f = std::fs::File::create(&base_path).unwrap();
            tiff::encoder::TiffEncoder::new(f)
                .unwrap()
                .write_image::<tiff::encoder::colortype::Gray32Float>(1, 4, &[10.0; 4])
                .unwrap();
        }
        let mut zero_dim = std::fs::read(&base_path).unwrap();
        let ifd_off = u32::from_le_bytes(zero_dim[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(zero_dim[ifd_off..ifd_off + 2].try_into().unwrap()) as usize;
        for i in 0..count {
            let entry = ifd_off + 2 + i * 12;
            let tag = u16::from_le_bytes(zero_dim[entry..entry + 2].try_into().unwrap());
            if tag == 256 {
                zero_dim[entry + 8..entry + 12].copy_from_slice(&0u32.to_le_bytes());
            }
        }
        std::fs::write(&base_path, &zero_dim).unwrap();
        let dem_zero = Dem::load_dir(&dir).unwrap();
        assert_eq!(dem_zero.elevation(-90.5, 38.5), None);

        // 2) Mismatched decoded length vs (width * height): a 3-channel
        // RGB32Float 4x4 TIFF decodes as DecodingResult::F32 with 48 floats != 16.
        {
            let f = std::fs::File::create(&base_path).unwrap();
            tiff::encoder::TiffEncoder::new(f)
                .unwrap()
                .write_image::<tiff::encoder::colortype::RGB32Float>(4, 4, &[10.0; 48])
                .unwrap();
        }
        let dem_mismatch = Dem::load_dir(&dir).unwrap();
        assert_eq!(dem_mismatch.elevation(-90.5, 38.5), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tile_sample_rejects_zero_dimensions_and_short_data() {
        for (width, height, data) in [(0, 4, vec![1.0; 4]), (4, 0, vec![1.0; 4]), (0, 0, vec![]), (4, 4, vec![1.0; 8])] {
            let t = Tile {
                width,
                height,
                data,
                lat0: 38,
                lon0: -91,
            };
            assert_eq!(t.sample(-90.5, 38.5), None);
        }
    }
}
