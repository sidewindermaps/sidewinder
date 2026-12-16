//! Places snapshot (`PlacesAreas`) and sightseeing point lookup for map areas.

use super::Areas;
use super::vibrance::wrap_cell;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use sidewinder_core::geo::{longitude_delta, to_deg};
use sidewinder_core::graph::{self, SIGHT_REACH_M, Sight};
use std::collections::HashMap;
use std::path::Path;

/// The "areas places" file: what the graph's areas need from a places snapshot.
pub const PLACES_AREAS_MAGIC: &[u8; 8] = b"SWPLAC04";
pub const PLACES_AREAS_FORMAT: u64 = 4;
/// The vibrant places section and meta count key.
pub const PLACES_AREAS_VIBRANT: &str = "vibrant";

/// Sights worth a detour, and the independent places worth a look of the
/// vibrant kinds, with what they came from.
#[derive(Default)]
pub struct PlacesAreas {
    pub sights: Vec<Sight>,
    /// Degrees times 1e7, as the graph's points.
    pub vibrant: Vec<[i32; 2]>,
    pub meta: Value,
}

impl PlacesAreas {
    pub fn write(&self, path: &Path) -> Result<u64> {
        let mut meta = self.meta.clone();
        if !meta.is_object() {
            meta = serde_json::json!({});
        }
        meta["format"] = PLACES_AREAS_FORMAT.into();
        meta["sights"] = self.sights.len().into();
        meta[PLACES_AREAS_VIBRANT] = self.vibrant.len().into();
        let meta = serde_json::to_vec(&meta)?;
        sidewinder_core::sections::write_atomic(
            path,
            PLACES_AREAS_MAGIC,
            &[
                ("meta", &meta),
                ("sights", bytemuck::cast_slice(&self.sights)),
                (PLACES_AREAS_VIBRANT, bytemuck::cast_slice(&self.vibrant)),
            ],
        )
    }

    /// The file, checked: its format, its counts, and every point on Earth.
    pub fn read(path: &Path) -> Result<PlacesAreas> {
        let secs = sidewinder_core::sections::MappedSections::open(path, PLACES_AREAS_MAGIC)?;
        let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?).context("its meta")?;
        if meta["format"].as_u64() != Some(PLACES_AREAS_FORMAT) {
            bail!("{}: format {} (this build reads {PLACES_AREAS_FORMAT})", path.display(), meta["format"]);
        }
        let vibrant = secs.get(PLACES_AREAS_VIBRANT).context("no vibrant places")?;
        let sights = secs.get("sights").context("no sights")?;
        if !sights.len().is_multiple_of(std::mem::size_of::<Sight>()) || !vibrant.len().is_multiple_of(std::mem::size_of::<[i32; 2]>()) {
            bail!("{}: truncated sections", path.display());
        }
        let misaligned = |e| anyhow::anyhow!("{}: misaligned section ({e:?})", path.display());
        let sights: Vec<Sight> = if sights.is_empty() {
            Vec::new()
        } else {
            bytemuck::try_cast_slice(sights).map_err(misaligned)?.to_vec()
        };
        let vibrant: Vec<[i32; 2]> = if vibrant.is_empty() {
            Vec::new()
        } else {
            bytemuck::try_cast_slice(vibrant).map_err(misaligned)?.to_vec()
        };
        let vibrant_n = meta.get(PLACES_AREAS_VIBRANT).and_then(Value::as_u64);
        if meta["sights"].as_u64() != Some(sights.len() as u64) || vibrant_n != Some(vibrant.len() as u64) {
            bail!("{}: counts differ from its meta", path.display());
        }
        let on_earth = |lon: i32, lat: i32| (-1_800_000_000..=1_800_000_000).contains(&lon) && (-900_000_000..=900_000_000).contains(&lat);
        if !sights.iter().all(|s| on_earth(s.lon, s.lat)) || !vibrant.iter().all(|p| on_earth(p[0], p[1])) {
            bail!("{}: a point off the earth", path.display());
        }
        Ok(PlacesAreas { sights, vibrant, meta })
    }
}

/// The sights grid: cells this many degrees across (about 55 m of latitude).
const SIGHT_CELL: f64 = 0.0005;

fn sight_cell(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / SIGHT_CELL).floor() as i64, (360.0 / SIGHT_CELL) as i64),
        (p[1] / SIGHT_CELL).floor() as i64,
    )
}

pub(super) struct SightGrid {
    pub(super) sights: Vec<Sight>,
    pub(super) cells: HashMap<(i64, i64), Vec<u32>>,
}

pub(super) fn build_sight_grid(places: Option<&PlacesAreas>) -> SightGrid {
    let sights: Vec<Sight> = places
        .map(|p| p.sights.iter().copied().filter(|s| graph::grade_of_score(s.score()) > 0).collect())
        .unwrap_or_default();
    let mut cells: HashMap<(i64, i64), Vec<u32>> = HashMap::new();
    for (i, s) in sights.iter().enumerate() {
        cells.entry(sight_cell([to_deg(s.lon), to_deg(s.lat)])).or_default().push(i as u32);
    }
    SightGrid { sights, cells }
}

impl Areas {
    /// The best grade of the sights within SIGHT_REACH_M of a point (0 for none).
    pub(super) fn sight_grade(&self, p: [f64; 2]) -> u8 {
        if self.sight_grid.is_empty() {
            return 0;
        }
        let (kx, ky) = (111_320.0 * p[1].to_radians().cos().max(0.01), 110_540.0);
        let (dx, dy) = (SIGHT_REACH_M / kx, SIGHT_REACH_M / ky);
        let period = (360.0 / SIGHT_CELL) as i64;
        let (x0, y0) = sight_cell([p[0] - dx, p[1] - dy]);
        let (_, y1) = sight_cell([p[0] + dx, p[1] + dy]);
        // Cells to the east of x0, counted, so the date line needs no care.
        let span = ((2.0 * dx / SIGHT_CELL).ceil() as i64 + 1).min(period);
        let mut best = 0;
        for x in x0..=x0 + span {
            for y in y0..=y1 {
                let Some(ids) = self.sight_grid.get(&(wrap_cell(x, period), y)) else {
                    continue;
                };
                for &i in ids {
                    let s = &self.sights[i as usize];
                    let d = (longitude_delta(p[0], to_deg(s.lon)) * kx).hypot((to_deg(s.lat) - p[1]) * ky);
                    if d <= SIGHT_REACH_M {
                        best = best.max(graph::grade_of_score(s.score()));
                    }
                }
            }
        }
        best
    }
}
