//! OSM waterfront feature indexing and per-edge waterfront grading.
//!
//! Identifies walkable and bikeable promenades, towpaths, and streets
//! immediately facing qualifying water bodies or waterways (rivers, canals,
//! lakes, bays, harbors, coastlines) with no intervening motorway/trunk/rail
//! barrier and at least `60 m` of connected water-facing continuity.

use super::BuiltEdgePulse;
use super::snap::{BarrierIndex, for_each_segment_cell, is_character_edge, tangent_angle_deg};
use rayon::prelude::*;
use sidewinder_core::geo::{haversine, interpolate, longitude_delta, to_deg, unwrap_longitude, wrap_longitude};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{BUSY, MODERATE, QUIET, RoadClass};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast non-cryptographic hasher for internal packed `u64` spatial grid keys.
#[derive(Default)]
struct CoordHasher(u64);

impl Hasher for CoordHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.rotate_left(5) ^ u64::from(b);
            h = h.wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
        self.0 ^= self.0 >> 32;
    }
}

type CoordMap<V> = HashMap<u64, V, BuildHasherDefault<CoordHasher>>;
type CoordSet = HashSet<u64, BuildHasherDefault<CoordHasher>>;

/// Minimum area (m²) for a `natural=water` polygon to qualify (excludes ponds/fountains).
pub const MIN_WATER_AREA_M2: f64 = 5_000.0;
/// Maximum distance from water boundary/waterway, metres.
pub const WATERFRONT_MAX_DIST_M: f64 = 35.0;
/// Full proximity score up to this distance from water, metres.
pub const WATERFRONT_FULL_DIST_M: f64 = 15.0;
/// Minimum connected water-facing run length along the network, metres.
pub const WATERFRONT_MIN_CONTINUITY_M: f64 = 60.0;
/// Sampling interval along edges, metres.
const SAMPLE_M: f64 = 10.0;

/// Grid cell size for water segment spatial indexing (~100 m at mid-latitudes).
const WATER_CELL_LNG: f64 = 0.00125;
const WATER_CELL_LAT: f64 = 0.001;
const WATER_LNG_PERIOD: i64 = (360.0 / WATER_CELL_LNG) as i64;

/// Two-level road-occupancy filter grid used during PBF extraction to discard
/// wilderness water bodies and railway segments far from any eligible street.
///
/// Fine resolution matches `WATER_CELL_LNG x WATER_CELL_LAT` (~110 m) and is
/// packed as `8 x 8` bitmask tiles (`0.01° x 0.008°`, one `u64` per tile) for
/// compact continental RAM (~150 MB on North America) and O(1) lookup.
/// `COARSE` is an exact `5 x 5` grouping of tiles (`0.05° x 0.04°`, ~4.4 km).
const FILTER_FINE_LNG: f64 = WATER_CELL_LNG;
const FILTER_FINE_LAT: f64 = WATER_CELL_LAT;
const FILTER_FINE_LNG_PERIOD: i64 = WATER_LNG_PERIOD;
const FILTER_TILE_SHIFT: i64 = 8;
const FILTER_TILE_LNG_PERIOD: i64 = FILTER_FINE_LNG_PERIOD / FILTER_TILE_SHIFT;
const FILTER_COARSE_TILE_SCALE: i64 = 5;
const FILTER_COARSE_LNG: f64 = FILTER_FINE_LNG * (FILTER_TILE_SHIFT * FILTER_COARSE_TILE_SCALE) as f64;
const FILTER_COARSE_LAT: f64 = FILTER_FINE_LAT * (FILTER_TILE_SHIFT * FILTER_COARSE_TILE_SCALE) as f64;
const FILTER_COARSE_LNG_PERIOD: i64 = FILTER_TILE_LNG_PERIOD / FILTER_COARSE_TILE_SCALE;
/// Conservative safety margin (metres) covering both waterfront proximity
/// (`35 m`) and urban POI barrier rays (`45 m`).
const FILTER_MARGIN_M: f64 = 60.0;

/// Two-level promenade-bridge occupancy grid used to keep `WaterPolygon` rings
/// only where `score_waterfront` can actually query `in_water_polygon`.
const BRIDGE_FINE_CELL: f64 = 0.01;
const BRIDGE_FINE_PERIOD: i64 = (360.0 / BRIDGE_FINE_CELL) as i64;
const BRIDGE_COARSE_SCALE: i64 = 25;
const BRIDGE_COARSE_CELL: f64 = BRIDGE_FINE_CELL * BRIDGE_COARSE_SCALE as f64;
const BRIDGE_COARSE_PERIOD: i64 = BRIDGE_FINE_PERIOD / BRIDGE_COARSE_SCALE;

/// Graph-derived spatial occupancy mask for filtering PBF water and railway
/// geometry before indexing. Guarantees zero false negatives for every
/// character-eligible edge in the graph while discarding remote wilderness
/// lakes, coastlines, and interior polygon rings far from any bridge.
#[derive(Clone, Debug)]
pub struct WaterFilter {
    /// `8 x 8` bitmasks of `~110 m` (`WATER_CELL_LNG x WATER_CELL_LAT`) fine
    /// cells keyed by `0.01° x 0.008°` tile coordinates.
    fine_road_tiles: CoordMap<u64>,
    /// Pre-dilated (`±1` cell) `0.05° x 0.04°` occupancy set for O(1) rejection
    /// of remote wilderness lakes and coastlines.
    coarse_road_cells: CoordSet,
    /// Pre-dilated (`±1` cell) `0.01°` cells containing promenade bridges
    /// (`is_character_edge && W_BRIDGE && promenade`).
    bridge_fine_cells: CoordSet,
    /// Pre-dilated (`±1` cell) `0.25°` cells covering `bridge_fine_cells` for
    /// fast bbox checks on very large water polygons.
    bridge_coarse_cells: CoordSet,
}

impl WaterFilter {
    /// Builds an exact ~110 m road and promenade-bridge occupancy mask from `g`.
    pub fn from_graph(g: &Graph) -> Self {
        let n_edges = g.n_edges();
        if n_edges == 0 {
            return Self {
                fine_road_tiles: CoordMap::default(),
                coarse_road_cells: CoordSet::default(),
                bridge_fine_cells: CoordSet::default(),
                bridge_coarse_cells: CoordSet::default(),
            };
        }

        const CHUNK: usize = 65_536;
        const WAVE: usize = 32;
        let n_chunks = n_edges.div_ceil(CHUNK);

        let mut fine_road_tiles: CoordMap<u64> = CoordMap::default();
        let mut bridge_raw: CoordSet = CoordSet::default();

        for wave_start in (0..n_chunks).step_by(WAVE) {
            let wave_end = (wave_start + WAVE).min(n_chunks);
            let parts: Vec<(CoordMap<u64>, Vec<u64>)> = (wave_start..wave_end)
                .into_par_iter()
                .map(|chunk_idx| {
                    let start = chunk_idx * CHUNK;
                    let end = (start + CHUNK).min(n_edges);
                    let mut local_tiles: CoordMap<u64> = CoordMap::default();
                    let mut local_bridge = Vec::new();
                    for e in start..end {
                        if !is_character_edge(g, e) {
                            continue;
                        }
                        let pts = g.edge_points(e);
                        if pts.len() < 2 {
                            continue;
                        }
                        let wi = g.way_hot_of((e * 2) as u32);
                        let is_prom_bridge =
                            wi.has(graph::W_BRIDGE) && matches!(wi.rc(), RoadClass::Pedestrian | RoadClass::Path | RoadClass::Cycleway | RoadClass::Footway);
                        for w in pts.windows(2) {
                            let a = [to_deg(w[0][0]), to_deg(w[0][1])];
                            let b = [to_deg(w[1][0]), to_deg(w[1][1])];
                            for_each_segment_cell(a, b, FILTER_FINE_LNG, FILTER_FINE_LAT, FILTER_FINE_LNG_PERIOD, |wx, y| {
                                let tx = wx.div_euclid(FILTER_TILE_SHIFT);
                                let lx = wx.rem_euclid(FILTER_TILE_SHIFT) as u32;
                                let ty = y.div_euclid(FILTER_TILE_SHIFT);
                                let ly = y.rem_euclid(FILTER_TILE_SHIFT) as u32;
                                let bit = 1u64 << ((ly << 3) | lx);
                                *local_tiles.entry(cell_key(tx, ty)).or_insert(0) |= bit;
                            });
                            if is_prom_bridge {
                                for_each_segment_cell(a, b, BRIDGE_FINE_CELL, BRIDGE_FINE_CELL, BRIDGE_FINE_PERIOD, |wx, y| {
                                    local_bridge.push(cell_key(wx, y));
                                });
                            }
                        }
                    }
                    local_bridge.sort_unstable();
                    local_bridge.dedup();
                    (local_tiles, local_bridge)
                })
                .collect();

            for (tiles, bridges) in parts {
                for (k, mask) in tiles {
                    *fine_road_tiles.entry(k).or_insert(0) |= mask;
                }
                bridge_raw.extend(bridges);
            }
        }
        fine_road_tiles.shrink_to_fit();

        let mut coarse_road_cells: CoordSet = CoordSet::default();
        for &k in fine_road_tiles.keys() {
            let (tx, ty) = unpack_cell_key(k);
            let cx = tx.div_euclid(FILTER_COARSE_TILE_SCALE);
            let cy = ty.div_euclid(FILTER_COARSE_TILE_SCALE);
            for dx in -1..=1 {
                let wx = wrap_cell(cx + dx, FILTER_COARSE_LNG_PERIOD);
                for dy in -1..=1 {
                    coarse_road_cells.insert(cell_key(wx, cy + dy));
                }
            }
        }
        coarse_road_cells.shrink_to_fit();

        let mut bridge_fine_cells: CoordSet = CoordSet::default();
        let mut bridge_coarse_cells: CoordSet = CoordSet::default();
        for &k in &bridge_raw {
            let (bx, by) = unpack_cell_key(k);
            for dx in -1..=1 {
                let wx = wrap_cell(bx + dx, BRIDGE_FINE_PERIOD);
                for dy in -1..=1 {
                    bridge_fine_cells.insert(cell_key(wx, by + dy));
                }
            }
            let cx = bx.div_euclid(BRIDGE_COARSE_SCALE);
            let cy = by.div_euclid(BRIDGE_COARSE_SCALE);
            for dx in -1..=1 {
                let wx = wrap_cell(cx + dx, BRIDGE_COARSE_PERIOD);
                for dy in -1..=1 {
                    bridge_coarse_cells.insert(cell_key(wx, cy + dy));
                }
            }
        }
        bridge_fine_cells.shrink_to_fit();
        bridge_coarse_cells.shrink_to_fit();

        Self {
            fine_road_tiles,
            coarse_road_cells,
            bridge_fine_cells,
            bridge_coarse_cells,
        }
    }

    /// Concise summary of occupied cell counts for profiling logs.
    pub(crate) fn stats_summary(&self) -> String {
        format!(
            "fine_tiles={} coarse_road={} bridge_fine={} bridge_coarse={}",
            self.fine_road_tiles.len(),
            self.coarse_road_cells.len(),
            self.bridge_fine_cells.len(),
            self.bridge_coarse_cells.len()
        )
    }

    #[inline]
    fn has_fine_road(&self, wx: i64, y: i64) -> bool {
        let tx = wx.div_euclid(FILTER_TILE_SHIFT);
        let lx = wx.rem_euclid(FILTER_TILE_SHIFT) as u32;
        let ty = y.div_euclid(FILTER_TILE_SHIFT);
        let ly = y.rem_euclid(FILTER_TILE_SHIFT) as u32;
        self.fine_road_tiles
            .get(&cell_key(tx, ty))
            .is_some_and(|&mask| (mask & (1u64 << ((ly << 3) | lx))) != 0)
    }

    /// Tests if any fine cell within `(±dx_pad, ±1)` of `(wx, y)` is road-occupied,
    /// using a single-instruction 3x3 bitmask test for interior tile cells when `dx_pad == 1`.
    #[inline]
    fn has_fine_road_near(&self, wx: i64, y: i64, dx_pad: i64) -> bool {
        if dx_pad == 1 {
            let lx = wx.rem_euclid(FILTER_TILE_SHIFT) as u32;
            let ly = y.rem_euclid(FILTER_TILE_SHIFT) as u32;
            if (1..=6).contains(&lx) && (1..=6).contains(&ly) {
                let tx = wx.div_euclid(FILTER_TILE_SHIFT);
                let ty = y.div_euclid(FILTER_TILE_SHIFT);
                let row = 0b111u64 << (lx - 1);
                let pat = (row << ((ly - 1) << 3)) | (row << (ly << 3)) | (row << ((ly + 1) << 3));
                return self.fine_road_tiles.get(&cell_key(tx, ty)).is_some_and(|&m| (m & pat) != 0);
            }
        }
        for dx in -dx_pad..=dx_pad {
            let nwx = wrap_cell(wx + dx, FILTER_FINE_LNG_PERIOD);
            for dy in -1..=1 {
                if self.has_fine_road(nwx, y + dy) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns `false` only when no point inside the unwrapped bounding box
    /// `[min_lon, min_lat, max_lon, max_lat]` can lie within `FILTER_MARGIN_M`
    /// of any `is_character_edge` stretch.
    pub fn bbox_may_hit_road(&self, bbox: [f64; 4]) -> bool {
        if self.coarse_road_cells.is_empty() {
            return false;
        }
        if !bbox.iter().all(|v| v.is_finite()) {
            return true;
        }
        if bbox[0] > bbox[2] || bbox[1] > bbox[3] {
            return false;
        }
        if bbox[2] - bbox[0] >= 180.0 || bbox[1] < -90.0 || bbox[3] > 90.0 {
            return true;
        }
        let x0 = (bbox[0] / FILTER_COARSE_LNG).floor() as i64;
        let x1 = (bbox[2] / FILTER_COARSE_LNG).floor() as i64;
        let y0 = (bbox[1] / FILTER_COARSE_LAT).floor() as i64;
        let y1 = (bbox[3] / FILTER_COARSE_LAT).floor() as i64;
        let nx = x1.saturating_sub(x0).saturating_add(1);
        let ny = y1.saturating_sub(y0).saturating_add(1);
        if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > 64 {
            return true;
        }
        for x in x0..=x1 {
            let wx = wrap_cell(x, FILTER_COARSE_LNG_PERIOD);
            for y in y0..=y1 {
                if self.coarse_road_cells.contains(&cell_key(wx, y)) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns `false` only when the segment `a -> b` cannot come within
    /// `FILTER_MARGIN_M` of any `is_character_edge` stretch.
    pub fn segment_may_hit_road(&self, a: [f64; 2], b: [f64; 2]) -> bool {
        if self.coarse_road_cells.is_empty() {
            return false;
        }
        if !a[0].is_finite() || !a[1].is_finite() || !b[0].is_finite() || !b[1].is_finite() {
            return false;
        }
        // Fast O(1) coarse-cell rejection for the common case where both endpoints
        // fall in the same ~4.4 km coarse cell.
        let ca = (
            wrap_cell((a[0] / FILTER_COARSE_LNG).floor() as i64, FILTER_COARSE_LNG_PERIOD),
            (a[1] / FILTER_COARSE_LAT).floor() as i64,
        );
        let cb = (
            wrap_cell((b[0] / FILTER_COARSE_LNG).floor() as i64, FILTER_COARSE_LNG_PERIOD),
            (b[1] / FILTER_COARSE_LAT).floor() as i64,
        );
        if ca == cb && longitude_delta(a[0], b[0]).abs() < FILTER_COARSE_LNG {
            if !self.coarse_road_cells.contains(&cell_key(ca.0, ca.1)) {
                return false;
            }
        } else {
            let mut coarse_hit = false;
            for_each_segment_cell(a, b, FILTER_COARSE_LNG, FILTER_COARSE_LAT, FILTER_COARSE_LNG_PERIOD, |wx, y| {
                if !coarse_hit && self.coarse_road_cells.contains(&cell_key(wx, y)) {
                    coarse_hit = true;
                }
            });
            if !coarse_hit {
                return false;
            }
        }

        // Fine check: any point on `a -> b` within FILTER_MARGIN_M of a fine road cell
        // must visit a fine cell within `(dx_pad, 1)` of that road cell.
        let max_abs_lat = a[1].abs().max(b[1].abs());
        let kx = max_abs_lat.to_radians().cos().abs().max(0.05) * 111_320.0;
        let dx_pad = (FILTER_MARGIN_M / (FILTER_FINE_LNG * kx)).ceil().max(1.0) as i64;
        let mut fine_hit = false;
        for_each_segment_cell(a, b, FILTER_FINE_LNG, FILTER_FINE_LAT, FILTER_FINE_LNG_PERIOD, |wx, y| {
            if !fine_hit && self.has_fine_road_near(wx, y, dx_pad) {
                fine_hit = true;
            }
        });
        fine_hit
    }

    /// Returns `false` only when no promenade-bridge edge in the graph can
    /// overlap the unwrapped polygon bounding box `[min_lon, min_lat, max_lon, max_lat]`.
    pub fn bbox_may_hit_bridge(&self, bbox: [f64; 4]) -> bool {
        if self.bridge_fine_cells.is_empty() {
            return false;
        }
        if !bbox.iter().all(|v| v.is_finite()) {
            return true;
        }
        if bbox[0] > bbox[2] || bbox[1] > bbox[3] {
            return false;
        }
        if bbox[2] - bbox[0] >= 180.0 || bbox[1] < -90.0 || bbox[3] > 90.0 {
            return true;
        }
        let fx0 = (bbox[0] / BRIDGE_FINE_CELL).floor() as i64;
        let fx1 = (bbox[2] / BRIDGE_FINE_CELL).floor() as i64;
        let fy0 = (bbox[1] / BRIDGE_FINE_CELL).floor() as i64;
        let fy1 = (bbox[3] / BRIDGE_FINE_CELL).floor() as i64;
        let fnx = fx1.saturating_sub(fx0).saturating_add(1);
        let fny = fy1.saturating_sub(fy0).saturating_add(1);
        if fnx > 0 && fny > 0 && fnx.saturating_mul(fny) <= 256 {
            for x in fx0..=fx1 {
                let wx = wrap_cell(x, BRIDGE_FINE_PERIOD);
                for y in fy0..=fy1 {
                    if self.bridge_fine_cells.contains(&cell_key(wx, y)) {
                        return true;
                    }
                }
            }
            return false;
        }
        let cx0 = (bbox[0] / BRIDGE_COARSE_CELL).floor() as i64;
        let cx1 = (bbox[2] / BRIDGE_COARSE_CELL).floor() as i64;
        let cy0 = (bbox[1] / BRIDGE_COARSE_CELL).floor() as i64;
        let cy1 = (bbox[3] / BRIDGE_COARSE_CELL).floor() as i64;
        let cnx = cx1.saturating_sub(cx0).saturating_add(1);
        let cny = cy1.saturating_sub(cy0).saturating_add(1);
        if cnx <= 0 || cny <= 0 || cnx.saturating_mul(cny) > 4_096 {
            return true;
        }
        for x in cx0..=cx1 {
            let wx = wrap_cell(x, BRIDGE_COARSE_PERIOD);
            for y in cy0..=cy1 {
                if self.bridge_coarse_cells.contains(&cell_key(wx, y)) {
                    return true;
                }
            }
        }
        false
    }
}

/// Two-level polygon containment grid parameters (matching `map_areas`).
const POLY_FINE_CELL: f64 = 0.01;
const POLY_COARSE_CELL: f64 = 0.25;
const MAX_FINE_CELLS: usize = 4_096;
const MAX_TOTAL_FINE_CELLS: usize = 25_000_000;
const MAX_COARSE_CELLS: usize = 4_096;
const MAX_TOTAL_COARSE_CELLS: usize = 10_000_000;

/// One water shoreline or linear waterway segment (`1e-7` degree endpoints).
#[derive(Clone, Copy, Debug)]
pub struct WaterSegment {
    pub a: [i32; 2],
    pub b: [i32; 2],
    /// Water prominence factor (`1.0` coastline/bay/harbor/river/lake, `0.85` canal).
    pub prominence: f32,
    /// True for linear centerlines (`waterway=river|canal`), false for polygon banks / coastlines.
    pub is_linear_waterway: bool,
}

impl WaterSegment {
    #[inline]
    pub fn a_deg(&self) -> [f64; 2] {
        [to_deg(self.a[0]), to_deg(self.a[1])]
    }

    #[inline]
    pub fn b_deg(&self) -> [f64; 2] {
        [to_deg(self.b[0]), to_deg(self.b[1])]
    }
}

#[inline]
fn deg_to_i32(p: [f64; 2]) -> [i32; 2] {
    [(wrap_longitude(p[0]) * 1e7).round() as i32, (p[1].clamp(-90.0, 90.0) * 1e7).round() as i32]
}

/// One assembled qualifying water polygon (outer ring + holes in unwrapped local frame).
#[derive(Clone, Debug)]
pub struct WaterPolygon {
    pub outer: Vec<[f64; 2]>,
    pub holes: Vec<Vec<[f64; 2]>>,
    pub bbox: [f64; 4],
}

/// Qualifying water geometry and railway barriers extracted from OSM (or synthetic tests).
#[derive(Clone, Debug, Default)]
pub struct WaterFeatures {
    pub segments: Vec<WaterSegment>,
    pub polygons: Vec<WaterPolygon>,
    pub rail_barriers: Vec<([f64; 2], [f64; 2])>,
}

fn ring_area_m2(ring: &[[f64; 2]], lat: f64) -> f64 {
    if ring.len() < 4 {
        return 0.0;
    }
    let kx = 111_320.0 * lat.to_radians().cos().abs().max(1e-6);
    let ky = 110_540.0;
    let [x0, y0] = ring[0];
    let mut sum = 0.0;
    for w in ring.windows(2) {
        let ax = longitude_delta(x0, w[0][0]) * kx;
        let ay = (w[0][1] - y0) * ky;
        let bx = longitude_delta(x0, w[1][0]) * kx;
        let by = (w[1][1] - y0) * ky;
        sum += ax * by - bx * ay;
    }
    sum.abs() * 0.5
}

fn ensure_closed(mut ring: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    if ring.len() >= 3 && ring.first() != ring.last() {
        let first = ring[0];
        ring.push(first);
    }
    ring
}

impl WaterFeatures {
    /// Adds an assembled water polygon if its net area is at least `min_area_m2`.
    /// Indexes all outer and hole boundary segments into `self.segments`.
    pub fn add_polygon(&mut self, outer: Vec<[f64; 2]>, holes: Vec<Vec<[f64; 2]>>, prominence: f32, min_area_m2: f64) -> bool {
        self.add_polygon_filtered(outer, holes, prominence, min_area_m2, None)
    }

    /// Like [`Self::add_polygon`], optionally discarding segments far from any
    /// road and polygon rings that cannot overlap any promenade bridge.
    pub fn add_polygon_filtered(
        &mut self,
        outer: Vec<[f64; 2]>,
        holes: Vec<Vec<[f64; 2]>>,
        prominence: f32,
        min_area_m2: f64,
        filter: Option<&WaterFilter>,
    ) -> bool {
        let mut outer = ensure_closed(outer);
        if outer.len() < 4 {
            return false;
        }
        let origin = outer[0][0];
        let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for p in &mut outer {
            p[0] = unwrap_longitude(origin, p[0]);
            bbox[0] = bbox[0].min(p[0]);
            bbox[1] = bbox[1].min(p[1]);
            bbox[2] = bbox[2].max(p[0]);
            bbox[3] = bbox[3].max(p[1]);
        }
        if let Some(f) = filter
            && !f.bbox_may_hit_road(bbox)
        {
            return false;
        }
        let holes: Vec<Vec<[f64; 2]>> = holes
            .into_iter()
            .map(ensure_closed)
            .filter(|r| r.len() >= 4)
            .map(|mut r| {
                for p in &mut r {
                    p[0] = unwrap_longitude(origin, p[0]);
                }
                r
            })
            .collect();
        let lat = outer.iter().map(|p| p[1]).sum::<f64>() / outer.len() as f64;
        let area = ring_area_m2(&outer, lat) - holes.iter().map(|h| ring_area_m2(h, lat)).sum::<f64>();
        if !area.is_finite() || area < min_area_m2 {
            return false;
        }
        let mut kept_any_seg = false;
        for ring in std::iter::once(&outer).chain(holes.iter()) {
            for w in ring.windows(2) {
                if let Some(f) = filter
                    && !f.segment_may_hit_road(w[0], w[1])
                {
                    continue;
                }
                let a = deg_to_i32(w[0]);
                let b = deg_to_i32(w[1]);
                if a != b {
                    self.segments.push(WaterSegment {
                        a,
                        b,
                        prominence,
                        is_linear_waterway: false,
                    });
                    kept_any_seg = true;
                }
            }
        }
        let keep_poly = filter.is_none_or(|f| f.bbox_may_hit_bridge(bbox));
        if keep_poly {
            self.polygons.push(WaterPolygon { outer, holes, bbox });
        }
        kept_any_seg || keep_poly
    }

    /// Adds a linear waterway (`river`, `canal`) or shoreline (`coastline`).
    pub fn add_linear(&mut self, pts: &[[f64; 2]], prominence: f32, is_linear_waterway: bool) {
        self.add_linear_filtered(pts, prominence, is_linear_waterway, None);
    }

    /// Like [`Self::add_linear`], optionally discarding segments far from any road.
    pub fn add_linear_filtered(&mut self, pts: &[[f64; 2]], prominence: f32, is_linear_waterway: bool, filter: Option<&WaterFilter>) -> bool {
        let mut kept = false;
        for w in pts.windows(2) {
            if let Some(f) = filter
                && !f.segment_may_hit_road(w[0], w[1])
            {
                continue;
            }
            let a = deg_to_i32(w[0]);
            let b = deg_to_i32(w[1]);
            if a != b {
                self.segments.push(WaterSegment {
                    a,
                    b,
                    prominence,
                    is_linear_waterway,
                });
                kept = true;
            }
        }
        kept
    }

    /// Adds a railway barrier polyline.
    pub fn add_rail_barrier(&mut self, pts: &[[f64; 2]]) {
        self.add_rail_barrier_filtered(pts, None);
    }

    /// Like [`Self::add_rail_barrier`], optionally discarding segments far from any road.
    pub fn add_rail_barrier_filtered(&mut self, pts: &[[f64; 2]], filter: Option<&WaterFilter>) -> bool {
        let mut kept = false;
        for w in pts.windows(2) {
            if w[0] != w[1] && filter.is_none_or(|f| f.segment_may_hit_road(w[0], w[1])) {
                self.rail_barriers.push((w[0], w[1]));
                kept = true;
            }
        }
        kept
    }
}

/// Whether OSM tags describe an excluded non-scenic water subtype.
pub(crate) fn is_excluded_water_subtype(water: Option<&str>) -> bool {
    matches!(water, Some("wastewater" | "basin" | "sewage" | "drain" | "ditch"))
}

/// Returns `(prominence, min_area_m2)` if the OSM tags qualify as a water polygon.
pub(crate) fn water_polygon_qualifies(natural: Option<&str>, waterway: Option<&str>, water: Option<&str>) -> Option<(f32, f64)> {
    if matches!(natural, Some("bay" | "harbor" | "harbour")) {
        return Some((1.0, 0.0));
    }
    if waterway == Some("riverbank") {
        return Some((1.0, 0.0));
    }
    if natural == Some("water") && !is_excluded_water_subtype(water) {
        let prom = if water == Some("canal") { 0.85 } else { 1.0 };
        return Some((prom, MIN_WATER_AREA_M2));
    }
    None
}

/// Returns `(prominence, is_linear_waterway)` if OSM tags qualify as a visible
/// surface linear waterway or shoreline (excludes culverted/buried tunnels).
pub(crate) fn water_linear_qualifies(natural: Option<&str>, waterway: Option<&str>, tunnel: Option<&str>, covered: Option<&str>) -> Option<(f32, bool)> {
    if matches!(tunnel, Some("yes" | "culvert" | "building_passage" | "avalanche_protector")) || covered == Some("yes") {
        return None;
    }
    if natural == Some("coastline") {
        return Some((1.0, false));
    }
    match waterway {
        Some("river") => Some((1.0, true)),
        Some("canal") => Some((0.85, true)),
        _ => None,
    }
}

/// Whether OSM tags describe a surface heavy/light railway barrier way.
/// Excludes street-running trams and underground/covered rail alignments.
pub(crate) fn is_rail_barrier(railway: Option<&str>, tunnel: Option<&str>, location: Option<&str>, covered: Option<&str>, layer: Option<&str>) -> bool {
    if !matches!(railway, Some("rail" | "light_rail" | "subway")) {
        return false;
    }
    if matches!(tunnel, Some("yes" | "building_passage" | "avalanche_protector" | "culvert"))
        || location == Some("underground")
        || matches!(covered, Some("yes" | "arcade" | "colonnade"))
    {
        return false;
    }
    if railway == Some("subway") && layer.and_then(|s| s.trim().parse::<i32>().ok()).is_some_and(|l| l < 0) {
        return false;
    }
    true
}

#[inline]
fn wrap_cell(x: i64, period: i64) -> i64 {
    (x + period / 2).rem_euclid(period) - period / 2
}

#[inline]
fn water_cell(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / WATER_CELL_LNG).floor() as i64, WATER_LNG_PERIOD),
        (p[1] / WATER_CELL_LAT).floor() as i64,
    )
}

#[inline]
fn cell_key(x: i64, y: i64) -> u64 {
    ((x as i32 as u32 as u64) << 32) | (y as i32 as u32 as u64)
}

#[inline]
fn unpack_cell_key(k: u64) -> (i64, i64) {
    let x = ((k >> 32) as u32 as i32) as i64;
    let y = (k as u32 as i32) as i64;
    (x, y)
}

struct WaterIndex<'a> {
    segments: &'a [WaterSegment],
    /// Sorted `(cell_key, seg_idx)` list for ~100 m cells.
    seg_grid: Vec<(u64, u32)>,
    polygons: &'a [WaterPolygon],
    fine_polys: HashMap<(i32, i32), Vec<u32>>,
    coarse_polys: HashMap<(i32, i32), Vec<u32>>,
    big_polys: Vec<u32>,
}

impl<'a> WaterIndex<'a> {
    fn build(water: &'a WaterFeatures) -> Self {
        const SEG_CHUNK: usize = 8_192;
        let seg_chunks: Vec<Vec<(u64, u32)>> = water
            .segments
            .par_chunks(SEG_CHUNK)
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let base = chunk_idx * SEG_CHUNK;
                let mut cells = Vec::with_capacity(chunk.len() * 2);
                for (offset, seg) in chunk.iter().enumerate() {
                    let idx = (base + offset) as u32;
                    for_each_segment_cell(seg.a_deg(), seg.b_deg(), WATER_CELL_LNG, WATER_CELL_LAT, WATER_LNG_PERIOD, |wx, y| {
                        cells.push((cell_key(wx, y), idx));
                    });
                }
                cells
            })
            .collect();
        let total_cells: usize = seg_chunks.iter().map(Vec::len).sum();
        let mut seg_grid: Vec<(u64, u32)> = Vec::with_capacity(total_cells);
        for chunk in seg_chunks {
            seg_grid.extend(chunk);
        }
        seg_grid.par_sort_unstable();
        seg_grid.dedup();
        seg_grid.shrink_to_fit();

        let mut fine_polys: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut coarse_polys: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut big_polys: Vec<u32> = Vec::new();
        let mut total_fine = 0usize;
        let mut total_coarse = 0usize;
        let grid_bounds = |bbox: [f64; 4], step: f64, max_cells: usize| -> Option<(i64, i64, i64, i64, usize)> {
            let (x0, x1) = ((bbox[0] / step).floor(), (bbox[2] / step).floor());
            let (y0, y1) = ((bbox[1] / step).floor(), (bbox[3] / step).floor());
            let nx = x1 - x0 + 1.0;
            let ny = y1 - y0 + 1.0;
            if nx.is_finite() && ny.is_finite() && nx >= 0.0 && ny >= 0.0 {
                let prod = nx * ny;
                if prod <= max_cells as f64 {
                    return Some((x0 as i64, x1 as i64, y0 as i64, y1 as i64, prod as usize));
                }
            }
            None
        };
        let fine_period = (360.0 / POLY_FINE_CELL) as i64;
        let coarse_period = (360.0 / POLY_COARSE_CELL) as i64;
        for (i, poly) in water.polygons.iter().enumerate() {
            if let Some((x0, x1, y0, y1, n)) =
                grid_bounds(poly.bbox, POLY_FINE_CELL, MAX_FINE_CELLS).filter(|&(_, _, _, _, n)| total_fine.saturating_add(n) <= MAX_TOTAL_FINE_CELLS)
            {
                total_fine += n;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        fine_polys.entry((wrap_cell(x, fine_period) as i32, y as i32)).or_default().push(i as u32);
                    }
                }
            } else if let Some((x0, x1, y0, y1, n)) =
                grid_bounds(poly.bbox, POLY_COARSE_CELL, MAX_COARSE_CELLS).filter(|&(_, _, _, _, n)| total_coarse.saturating_add(n) <= MAX_TOTAL_COARSE_CELLS)
            {
                total_coarse += n;
                for x in x0..=x1 {
                    for y in y0..=y1 {
                        coarse_polys.entry((wrap_cell(x, coarse_period) as i32, y as i32)).or_default().push(i as u32);
                    }
                }
            } else {
                big_polys.push(i as u32);
            }
        }

        Self {
            segments: &water.segments,
            seg_grid,
            polygons: &water.polygons,
            fine_polys,
            coarse_polys,
            big_polys,
        }
    }

    #[inline]
    fn cell_segments(&self, x: i64, y: i64) -> &[(u64, u32)] {
        let k = cell_key(x, y);
        let lo = self.seg_grid.partition_point(|row| row.0 < k);
        let hi = lo + self.seg_grid[lo..].partition_point(|row| row.0 == k);
        &self.seg_grid[lo..hi]
    }

    /// Exact conservative bbox check: returns `false` ONLY when no point on `pts`
    /// can possibly come within `WATERFRONT_MAX_DIST_M` of any indexed water segment.
    fn bbox_may_hit_water(&self, pts: &[[i32; 2]]) -> bool {
        let mut min_lon = pts[0][0];
        let mut max_lon = min_lon;
        let mut min_lat = pts[0][1];
        let mut max_lat = min_lat;
        for &p in &pts[1..] {
            min_lon = min_lon.min(p[0]);
            max_lon = max_lon.max(p[0]);
            min_lat = min_lat.min(p[1]);
            max_lat = max_lat.max(p[1]);
        }
        // Antimeridian guard: never skip wide-spanning edges.
        if i64::from(max_lon) - i64::from(min_lon) >= 1_790_000_000 {
            return true;
        }
        let max_abs_lat = to_deg(min_lat).abs().max(to_deg(max_lat).abs());
        let kx = max_abs_lat.to_radians().cos().abs().max(0.05) * 111_320.0;
        let pad_lon = WATERFRONT_MAX_DIST_M / kx;
        let pad_lat = WATERFRONT_MAX_DIST_M / 110_540.0;
        let x0 = ((to_deg(min_lon) - pad_lon) / WATER_CELL_LNG).floor() as i64;
        let x1 = ((to_deg(max_lon) + pad_lon) / WATER_CELL_LNG).floor() as i64;
        let y0 = ((to_deg(min_lat) - pad_lat) / WATER_CELL_LAT).floor() as i64;
        let y1 = ((to_deg(max_lat) + pad_lat) / WATER_CELL_LAT).floor() as i64;
        if (x1 - x0 + 1).saturating_mul(y1 - y0 + 1) > 32 {
            return true;
        }
        for x in x0..=x1 {
            let wx = wrap_cell(x, WATER_LNG_PERIOD);
            for y in y0..=y1 {
                if !self.cell_segments(wx, y).is_empty() {
                    return true;
                }
            }
        }
        false
    }

    fn contains_poly(&self, idx: u32, p: [f64; 2]) -> bool {
        let poly = &self.polygons[idx as usize];
        let p = [unwrap_longitude(poly.outer[0][0], p[0]), p[1]];
        p[0] >= poly.bbox[0]
            && p[0] <= poly.bbox[2]
            && p[1] >= poly.bbox[1]
            && p[1] <= poly.bbox[3]
            && point_in_ring(&poly.outer, p)
            && !poly.holes.iter().any(|h| point_in_ring(h, p))
    }

    fn in_water_polygon(&self, p: [f64; 2]) -> bool {
        if self.polygons.is_empty() {
            return false;
        }
        let fine_key = (
            wrap_cell((p[0] / POLY_FINE_CELL).floor() as i64, (360.0 / POLY_FINE_CELL) as i64) as i32,
            (p[1] / POLY_FINE_CELL).floor() as i32,
        );
        if self.fine_polys.get(&fine_key).is_some_and(|ids| ids.iter().any(|&i| self.contains_poly(i, p))) {
            return true;
        }
        if !self.coarse_polys.is_empty() {
            let coarse_key = (
                wrap_cell((p[0] / POLY_COARSE_CELL).floor() as i64, (360.0 / POLY_COARSE_CELL) as i64) as i32,
                (p[1] / POLY_COARSE_CELL).floor() as i32,
            );
            if self
                .coarse_polys
                .get(&coarse_key)
                .is_some_and(|ids| ids.iter().any(|&i| self.contains_poly(i, p)))
            {
                return true;
            }
        }
        self.big_polys.iter().any(|&i| self.contains_poly(i, p))
    }
}

fn point_in_ring(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    let mut odd = false;
    for w in ring.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]) {
            odd = !odd;
        }
    }
    odd
}

/// Checks if two 2D segments strictly intersect (`t, u in [0, 1]`).
#[inline]
fn segs_cross(a0: [f64; 2], a1: [f64; 2], b0: [f64; 2], b1: [f64; 2]) -> bool {
    let rx = a1[0] - a0[0];
    let ry = a1[1] - a0[1];
    let sx = b1[0] - b0[0];
    let sy = b1[1] - b0[1];
    let denom = rx * sy - ry * sx;
    if denom.abs() < 1e-9 {
        return false;
    }
    let dx = b0[0] - a0[0];
    let dy = b0[1] - a0[1];
    let t = (dx * sy - dy * sx) / denom;
    let u = (dx * ry - dy * rx) / denom;
    (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)
}

/// Checks whether edge `e` crosses a linear waterway (`river` / `canal`) at an
/// angle greater than 30 degrees (typical bridge crossing).
fn crosses_linear_waterway(g: &Graph, e: usize, idx: &WaterIndex<'_>) -> bool {
    let pts = g.edge_points(e);
    for w in pts.windows(2) {
        let a = [to_deg(w[0][0]), to_deg(w[0][1])];
        let b = [to_deg(w[1][0]), to_deg(w[1][1])];
        let lat = (a[1] + b[1]) * 0.5;
        let kx = lat.to_radians().cos().abs().max(1e-6) * 111_320.0;
        let ky = 110_540.0;
        let ea = [0.0, 0.0];
        let eb = [longitude_delta(a[0], b[0]) * kx, (b[1] - a[1]) * ky];
        let elen = eb[0].hypot(eb[1]);
        if elen < 1e-6 {
            continue;
        }
        let etan = [eb[0] / elen, eb[1] / elen];
        let ca = water_cell(a);
        let cb = water_cell(b);
        let (mut x0, mut x1) = (ca.0.min(cb.0), ca.0.max(cb.0));
        if x1 - x0 > WATER_LNG_PERIOD / 2 {
            (x0, x1) = (x1, x0 + WATER_LNG_PERIOD);
        }
        let (y0, y1) = (ca.1.min(cb.1), ca.1.max(cb.1));
        for x in (x0 - 1)..=(x1 + 1) {
            let wx = wrap_cell(x, WATER_LNG_PERIOD);
            for y in (y0 - 1)..=(y1 + 1) {
                for &(_, sidx) in idx.cell_segments(wx, y) {
                    let seg = idx.segments[sidx as usize];
                    if !seg.is_linear_waterway {
                        continue;
                    }
                    let seg_a = seg.a_deg();
                    let seg_b = seg.b_deg();
                    let wa = [longitude_delta(a[0], seg_a[0]) * kx, (seg_a[1] - a[1]) * ky];
                    let wb = [wa[0] + longitude_delta(seg_a[0], seg_b[0]) * kx, (seg_b[1] - a[1]) * ky];
                    if segs_cross(ea, eb, wa, wb) {
                        let wlen = (wb[0] - wa[0]).hypot(wb[1] - wa[1]);
                        if wlen > 1e-6 {
                            let wtan = [(wb[0] - wa[0]) / wlen, (wb[1] - wa[1]) / wlen];
                            if tangent_angle_deg(etan, wtan) > 30.0 {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Evaluates all walkable/bikeable edges in `g` against `water` and `barriers`,
/// applying perpendicular bridge rejection, barrier filtering, 1D continuity
/// (`>= 60 m`), and proximity × prominence × path-class grading (`1..=15`).
pub fn score_waterfront(g: &Graph, water: &WaterFeatures, barriers: &BarrierIndex) -> Vec<BuiltEdgePulse> {
    if water.segments.is_empty() || g.n_edges() == 0 {
        return Vec::new();
    }
    let idx = WaterIndex::build(water);

    let candidates: Vec<(u32, u8)> = (0..g.n_edges())
        .into_par_iter()
        .map_init(Vec::new, |samples, e| {
            if !is_character_edge(g, e) {
                return None;
            }
            let pts = g.edge_points(e);
            if pts.len() < 2 {
                return None;
            }
            let wi = g.way_hot_of((e * 2) as u32);
            let is_promenade = matches!(wi.rc(), RoadClass::Pedestrian | RoadClass::Path | RoadClass::Cycleway | RoadClass::Footway);
            let is_bridge = wi.has(graph::W_BRIDGE);
            // Road bridges over rivers and viaducts are not waterfront promenades.
            if is_bridge && !is_promenade {
                return None;
            }

            // Exact conservative bbox rejection against the water segment grid.
            if !idx.bbox_may_hit_water(pts) {
                return None;
            }
            let first = [to_deg(pts[0][0]), to_deg(pts[0][1])];

            if is_bridge && crosses_linear_waterway(g, e, &idx) {
                return None;
            }

            // Sample points every SAMPLE_M metres along the edge, recording segment tangent.
            samples.clear();
            let mut prev = first;
            for &raw in &pts[1..] {
                let next = [to_deg(raw[0]), to_deg(raw[1])];
                let d = haversine(prev, next);
                let lat = (prev[1] + next[1]) * 0.5;
                let kx = lat.to_radians().cos().abs().max(1e-6) * 111_320.0;
                let ky = 110_540.0;
                let vx = longitude_delta(prev[0], next[0]) * kx;
                let vy = (next[1] - prev[1]) * ky;
                let vlen = vx.hypot(vy);
                let tan = if vlen > 1e-9 { [vx / vlen, vy / vlen] } else { [1.0, 0.0] };
                if samples.is_empty() {
                    samples.push((prev, tan));
                }
                let n = (d / SAMPLE_M).ceil().max(1.0) as usize;
                for k in 1..=n {
                    samples.push((interpolate(prev, next, k as f64 / n as f64), tan));
                }
                prev = next;
            }
            if samples.is_empty() {
                return None;
            }

            let mut hits = 0usize;
            let mut deep_water_inside = 0usize;
            let mut sum_score = 0.0f64;

            for &(p, edge_tan) in samples.iter() {
                let (cx, cy) = water_cell(p);
                let kx = p[1].to_radians().cos().abs().max(0.05) * 111_320.0;
                let ky = 110_540.0;
                let dx_cells = (WATERFRONT_MAX_DIST_M / (WATER_CELL_LNG * kx)).ceil().max(1.0) as i64;
                let mut best_sample = 0.0f64;
                let mut min_parallel_bank_d = f64::INFINITY;
                let mut hit_any = false;

                // Search cell window guaranteed to cover WATERFRONT_MAX_DIST_M at any latitude.
                for dx in -dx_cells..=dx_cells {
                    let wx = wrap_cell(cx + dx, WATER_LNG_PERIOD);
                    for dy in -1..=1 {
                        for &(_, sidx) in idx.cell_segments(wx, cy + dy) {
                            let seg = idx.segments[sidx as usize];
                            let seg_a = seg.a_deg();
                            let seg_b = seg.b_deg();
                            let ax = longitude_delta(p[0], seg_a[0]) * kx;
                            let ay = (seg_a[1] - p[1]) * ky;
                            let bx = ax + longitude_delta(seg_a[0], seg_b[0]) * kx;
                            let by = (seg_b[1] - p[1]) * ky;
                            let (sx, sy) = (bx - ax, by - ay);
                            let l2 = sx * sx + sy * sy;
                            let t = if l2 > 0.0 { (-(ax * sx + ay * sy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                            let qx = ax + t * sx;
                            let qy = ay + t * sy;
                            let d = qx.hypot(qy);
                            if d > WATERFRONT_MAX_DIST_M {
                                continue;
                            }
                            if is_bridge {
                                let slen = l2.sqrt();
                                if slen > 1e-9 {
                                    let wtan = [sx / slen, sy / slen];
                                    if tangent_angle_deg(edge_tan, wtan) > 35.0 {
                                        continue;
                                    }
                                }
                                if !seg.is_linear_waterway && d < min_parallel_bank_d {
                                    min_parallel_bank_d = d;
                                }
                            }
                            let q_deg = interpolate(seg_a, seg_b, t);
                            if barriers.segment_crosses_barrier(p, q_deg) {
                                continue;
                            }
                            let prox = (1.0 - ((d - WATERFRONT_FULL_DIST_M).max(0.0) / (WATERFRONT_MAX_DIST_M - WATERFRONT_FULL_DIST_M))).clamp(0.0, 1.0);
                            let score = prox * f64::from(seg.prominence);
                            if score > 0.0 {
                                hit_any = true;
                                if score > best_sample {
                                    best_sample = score;
                                }
                            }
                        }
                    }
                }

                // A cantilevered boardwalk <= 12 m over the water edge parallel to the bank
                // is allowed; bridges spanning deep water interior (> 12 m from parallel bank) are rejected.
                if is_bridge && !idx.polygons.is_empty() && idx.in_water_polygon(p) && min_parallel_bank_d > 12.0 {
                    deep_water_inside += 1;
                }

                if hit_any {
                    hits += 1;
                    sum_score += best_sample;
                }
            }

            if is_bridge && deep_water_inside * 10 >= samples.len() * 3 {
                return None;
            }

            if hits * 2 < samples.len() {
                return None;
            }
            let mean_score = sum_score / samples.len() as f64;
            let class_bonus = if is_promenade {
                1.0
            } else {
                match wi.level() {
                    QUIET => 0.85,
                    MODERATE => 0.70,
                    BUSY => 0.50,
                    _ => 0.70,
                }
            };
            let grade = mean_score * class_bonus;
            if grade <= 0.0 {
                return None;
            }
            let nibble = (grade * 15.0).round().clamp(1.0, 15.0) as u8;
            Some((e as u32, nibble))
        })
        .flatten()
        .collect();

    if candidates.is_empty() {
        return Vec::new();
    }

    // 1D network continuity filter: require >= 60 m connected water-facing run.
    let n = candidates.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    let mut node_owner: HashMap<u32, usize> = HashMap::with_capacity(n * 2);
    for (i, &(e, _)) in candidates.iter().enumerate() {
        let he = g.hot_edge(e as usize);
        for node in [he.from, he.to] {
            match node_owner.entry(node) {
                std::collections::hash_map::Entry::Occupied(ent) => {
                    let ra = find(&mut parent, *ent.get());
                    let rb = find(&mut parent, i);
                    if ra != rb {
                        parent[ra] = rb;
                    }
                }
                std::collections::hash_map::Entry::Vacant(ent) => {
                    ent.insert(i);
                }
            }
        }
    }
    let mut comp_len: Vec<f64> = vec![0.0; n];
    for (i, &(e, _)) in candidates.iter().enumerate() {
        let root = find(&mut parent, i);
        comp_len[root] += f64::from(g.edge_len(e as usize).max(0.0));
    }

    let mut out: Vec<BuiltEdgePulse> = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(i, (edge, nibble))| {
            let root = find(&mut parent, i);
            if comp_len[root] < WATERFRONT_MIN_CONTINUITY_M {
                return None;
            }
            let intensity_step = ((f64::from(nibble) * 16.0 / 15.0).round() as u8).clamp(1, 16);
            Some(BuiltEdgePulse {
                edge,
                intensity_step,
                local_step: 0,
                routing_nibble: nibble,
            })
        })
        .collect();
    out.sort_unstable_by_key(|p| p.edge);
    out
}
