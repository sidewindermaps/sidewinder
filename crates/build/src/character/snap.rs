//! Street-name normalization, physical barrier indexing, and two-tier
//! POI-to-edge snapping (preventing parallel alley and cross-barrier bleed).

use super::CharacterPoint;
use rayon::prelude::*;
use sidewinder_core::cost;
use sidewinder_core::geo::{haversine, longitude_delta, to_deg, wrap_longitude};
use sidewinder_core::graph::{self, Graph, HotWay};
use sidewinder_core::kinds::RoadClass;
use sidewinder_core::snap::Snapper;
use std::collections::HashMap;

/// Maximum snap radius from a POI point, metres.
pub const POINT_SNAP_RADIUS_M: f64 = 45.0;
/// Maximum snap radius from a POI outline polygon boundary, metres.
pub const OUTLINE_SNAP_RADIUS_M: f64 = 25.0;
/// Maximum separation between dual carriageways of the same street name for 50/50 split.
pub const DUAL_CARRIAGEWAY_MAX_M: f64 = 25.0;
/// Minimum lateral separation from the primary carriageway to avoid splitting consecutive blocks.
const DUAL_CARRIAGEWAY_MIN_LATERAL_M: f64 = 3.0;
/// Maximum bearing difference (undirected, degrees) between dual carriageways.
const DUAL_CARRIAGEWAY_MAX_ANGLE_DEG: f64 = 25.0;
/// Maximum outline vertex radius from POI point before falling back to point snapping.
const MAX_OUTLINE_RADIUS_M: f64 = 500.0;
/// Maximum total vertices across a POI outline before falling back to point snapping.
const MAX_OUTLINE_VERTICES: usize = 256;

/// Grid cell size for barrier spatial indexing (~100 m at mid-latitudes).
const BARRIER_CELL_LNG: f64 = 0.00125;
const BARRIER_CELL_LAT: f64 = 0.001;
const BARRIER_LNG_PERIOD: i64 = (360.0 / BARRIER_CELL_LNG) as i64;

/// Whether a graph stretch is eligible to receive character scores: walkable or
/// bikeable, excluding motorways, trunks, motorway/trunk links, indoor corridors,
/// transit platforms, ferries, and tunnels.
#[inline]
pub fn is_character_edge(g: &Graph, e: usize) -> bool {
    let de = (e * 2) as u32;
    let wi = g.way_hot_of(de);
    if matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk | RoadClass::Corridor | RoadClass::Platform)
        || wi.has(graph::W_FERRY)
        || wi.has(graph::W_TUNNEL)
    {
        return false;
    }
    cost::foot_usable(g, de) || cost::foot_usable(g, de + 1) || cost::bike_usable(g, de) || cost::bike_usable(g, de + 1)
}

/// Whether a stretch is an alley or service road (blocked from receiving smooth
/// bleed from non-alley streets).
#[inline]
pub fn is_alley_or_service(wi: HotWay) -> bool {
    wi.has3(graph::W3_ALLEY) || wi.rc() == RoadClass::Service
}

fn fold_char(c: char, out: &mut String) {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => out.push('e'),
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => out.push('i'),
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ŏ' | 'ő' => out.push('o'),
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => out.push('u'),
        'ý' | 'ÿ' | 'ŷ' => out.push('y'),
        'ñ' | 'ń' | 'ņ' | 'ň' => out.push('n'),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => out.push('c'),
        'ß' => out.push_str("ss"),
        'æ' => out.push_str("ae"),
        'œ' => out.push_str("oe"),
        'ł' | 'ĺ' | 'ļ' | 'ľ' => out.push('l'),
        'ś' | 'ŝ' | 'ş' | 'š' => out.push('s'),
        'ź' | 'ż' | 'ž' => out.push('z'),
        'ŕ' | 'ŗ' | 'ř' => out.push('r'),
        'ď' | 'đ' => out.push('d'),
        'ğ' | 'ĝ' | 'ġ' | 'ģ' => out.push('g'),
        'ť' | 'ţ' => out.push('t'),
        '\u{0300}'..='\u{036F}' => {}
        '\'' | '’' | '`' => {}
        c if c.is_alphanumeric() => out.push(c),
        _ => out.push(' '),
    }
}

fn is_directional(tok: &str) -> bool {
    matches!(
        tok,
        "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw" | "north" | "south" | "east" | "west" | "northeast" | "northwest" | "southeast" | "southwest"
    )
}

fn is_street_suffix(tok: &str) -> bool {
    matches!(
        tok,
        "st" | "street"
            | "ave"
            | "avenue"
            | "rd"
            | "road"
            | "blvd"
            | "boulevard"
            | "dr"
            | "drive"
            | "ln"
            | "lane"
            | "way"
            | "pl"
            | "place"
            | "ct"
            | "court"
            | "pkwy"
            | "parkway"
            | "cir"
            | "circle"
            | "ter"
            | "terr"
            | "terrace"
            | "trl"
            | "trail"
            | "sq"
            | "square"
            | "aly"
            | "alley"
            | "hwy"
            | "highway"
            | "expy"
            | "expressway"
            | "fwy"
            | "freeway"
            | "row"
            | "walk"
            | "mall"
            | "promenade"
            | "esplanade"
            | "str"
            | "strasse"
            | "rue"
            | "via"
            | "calle"
            | "plaza"
            | "plz"
            | "pike"
            | "pass"
            | "loop"
            | "cres"
            | "crescent"
            | "close"
            | "mews"
            | "gdns"
            | "gardens"
            | "grn"
            | "green"
    )
}

fn is_street_prefix(tok: &str) -> bool {
    matches!(
        tok,
        "rue" | "via" | "calle" | "avenue" | "ave" | "boulevard" | "blvd" | "place" | "pl" | "corso" | "viale" | "piazza" | "avenida" | "paseo" | "carrera"
    )
}

/// Normalizes a street name for matching addresses to graph streets across
/// languages and abbreviations: lowercase, Latin accent folding, punctuation
/// stripping, and removal of leading/trailing directionals and street suffixes.
pub fn normalize_street_name(raw: &str) -> String {
    let mut folded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        for lc in ch.to_lowercase() {
            fold_char(lc, &mut folded);
        }
    }
    let mut tokens: Vec<&str> = folded.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }
    // Strip trailing compass directional (e.g. "4th St N" -> "4th St").
    if tokens.len() > 1 && is_directional(tokens[tokens.len() - 1]) {
        tokens.pop();
    }
    // Strip trailing street suffix (e.g. "Cherokee St" -> "Cherokee").
    if tokens.len() > 1 && is_street_suffix(tokens[tokens.len() - 1]) {
        tokens.pop();
    }
    // Strip leading compass directional (e.g. "S Grand" -> "Grand").
    if tokens.len() > 1 && is_directional(tokens[0]) {
        tokens.remove(0);
    }
    // Strip leading Romance street-type prefix (e.g. "Rue de Rivoli" -> "de Rivoli").
    if tokens.len() > 1 && is_street_prefix(tokens[0]) {
        tokens.remove(0);
    }
    // Handle remaining "st" -> "saint" (after trailing suffix removal) and
    // German compound street names ("Friedrichstraße"/"Domstraße"/"Domstr.").
    let mut out = String::with_capacity(folded.len() + 4);
    for (i, &tok) in tokens.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let cleaned = if tok == "st" {
            "saint"
        } else if i + 1 == tokens.len() {
            if tok.len() >= 10 && tok.ends_with("strasse") {
                &tok[..tok.len() - 7]
            } else if tok.len() >= 6 && tok.ends_with("str") {
                &tok[..tok.len() - 3]
            } else {
                tok
            }
        } else {
            tok
        };
        out.push_str(cleaned);
    }
    out
}

/// Dense intern table mapping graph string IDs to normalized street-name IDs
/// (`0` means empty/unnamed). Enables O(1) `u32` street equality checks in both
/// snapping and 1D network smoothing.
pub struct StreetNameTable {
    str_to_norm: Vec<u32>,
    lookup: HashMap<String, u32>,
}

impl StreetNameTable {
    /// Builds the intern table over all strings in `g`.
    pub fn build(g: &Graph) -> Self {
        let n_str = g.str_offsets.len().saturating_sub(1);
        let mut str_to_norm = vec![0u32; n_str];
        let mut lookup: HashMap<String, u32> = HashMap::with_capacity(n_str / 2);
        let mut next_id = 1u32;
        for (id, slot) in str_to_norm.iter_mut().enumerate() {
            let raw = g.name(id as u32);
            if raw.is_empty() {
                continue;
            }
            let norm = normalize_street_name(raw);
            if norm.is_empty() {
                continue;
            }
            let norm_id = *lookup.entry(norm).or_insert_with(|| {
                let assigned = next_id;
                next_id += 1;
                assigned
            });
            *slot = norm_id;
        }
        Self { str_to_norm, lookup }
    }

    /// Normalized street-name ID for a graph string table entry (`0` if empty).
    #[inline]
    pub fn str_norm_id(&self, str_id: u32) -> u32 {
        self.str_to_norm.get(str_id as usize).copied().unwrap_or(0)
    }

    /// Normalized street-name ID for stretch `e` (`0` if unnamed).
    #[inline]
    pub fn edge_norm_id(&self, g: &Graph, e: usize) -> u32 {
        let name_id = g.way_cold_of((e * 2) as u32).name;
        self.str_norm_id(name_id)
    }

    /// Looks up a raw address street string (`0` if empty or absent from graph).
    #[inline]
    pub fn lookup_raw(&self, raw: &str) -> u32 {
        let norm = normalize_street_name(raw);
        if norm.is_empty() {
            return 0;
        }
        self.lookup.get(&norm).copied().unwrap_or(0)
    }
}

#[inline]
fn wrap_cell(x: i64, period: i64) -> i64 {
    (x + period / 2).rem_euclid(period) - period / 2
}

#[inline]
fn barrier_cell(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / BARRIER_CELL_LNG).floor() as i64, BARRIER_LNG_PERIOD),
        (p[1] / BARRIER_CELL_LAT).floor() as i64,
    )
}

#[inline]
fn cell_key(x: i64, y: i64) -> u64 {
    ((x as i32 as u32 as u64) << 32) | (y as i32 as u32 as u64)
}

/// Visits every grid cell crossed by segment `a -> b` (antimeridian-safe 2D DDA),
/// avoiding O(L^2) cell blowup on long diagonal segments.
pub(crate) fn for_each_segment_cell(a: [f64; 2], b: [f64; 2], cell_lng: f64, cell_lat: f64, lng_period: i64, mut emit: impl FnMut(i64, i64)) {
    if !a[0].is_finite() || !a[1].is_finite() || !b[0].is_finite() || !b[1].is_finite() {
        return;
    }
    let b_lon = sidewinder_core::geo::unwrap_longitude(a[0], b[0]);
    let x0 = a[0] / cell_lng;
    let y0 = a[1] / cell_lat;
    let x1 = b_lon / cell_lng;
    let y1 = b[1] / cell_lat;

    let mut cx = x0.floor() as i64;
    let mut cy = y0.floor() as i64;
    let ex = x1.floor() as i64;
    let ey = y1.floor() as i64;

    emit(wrap_cell(cx, lng_period), cy);
    if cx == ex && cy == ey {
        return;
    }

    let dx = x1 - x0;
    let dy = y1 - y0;
    let step_x = if ex > cx {
        1i64
    } else if ex < cx {
        -1i64
    } else {
        0i64
    };
    let step_y = if ey > cy {
        1i64
    } else if ey < cy {
        -1i64
    } else {
        0i64
    };

    let (mut t_max_x, t_delta_x) = if step_x != 0 && dx.abs() > 1e-12 {
        let next_x = if step_x > 0 { (cx + 1) as f64 } else { cx as f64 };
        (((next_x - x0) / dx).abs(), (1.0 / dx).abs())
    } else {
        (f64::INFINITY, f64::INFINITY)
    };
    let (mut t_max_y, t_delta_y) = if step_y != 0 && dy.abs() > 1e-12 {
        let next_y = if step_y > 0 { (cy + 1) as f64 } else { cy as f64 };
        (((next_y - y0) / dy).abs(), (1.0 / dy).abs())
    } else {
        (f64::INFINITY, f64::INFINITY)
    };

    let max_steps = (ex - cx).abs().saturating_add((ey - cy).abs()).saturating_add(4);
    for _ in 0..max_steps {
        if cx == ex && cy == ey {
            break;
        }
        if t_max_x < t_max_y {
            if cx == ex {
                cy += step_y;
                t_max_y += t_delta_y;
            } else {
                cx += step_x;
                t_max_x += t_delta_x;
            }
            emit(wrap_cell(cx, lng_period), cy);
        } else if t_max_y < t_max_x {
            if cy == ey {
                cx += step_x;
                t_max_x += t_delta_x;
            } else {
                cy += step_y;
                t_max_y += t_delta_y;
            }
            emit(wrap_cell(cx, lng_period), cy);
        } else {
            // Exact corner crossing: emit both adjacent cells before stepping diagonally.
            let prev_x = cx;
            let prev_y = cy;
            if cx != ex {
                cx += step_x;
                t_max_x += t_delta_x;
            }
            if cy != ey {
                cy += step_y;
                t_max_y += t_delta_y;
            }
            if cx != prev_x && cy != prev_y {
                emit(wrap_cell(cx, lng_period), prev_y);
                emit(wrap_cell(prev_x, lng_period), cy);
            }
            emit(wrap_cell(cx, lng_period), cy);
        }
    }
}

#[inline]
fn barrier_deg_to_i32(p: [f64; 2]) -> [i32; 2] {
    [(wrap_longitude(p[0]) * 1e7).round() as i32, (p[1].clamp(-90.0, 90.0) * 1e7).round() as i32]
}

/// Spatial index over physical barriers (surface motorways, trunks, and railway
/// ways) used to block cross-barrier POI snapping and waterfront line-of-sight.
pub struct BarrierIndex {
    /// Endpoints in OSM `1e-7` degree units (`16 B/segment`, half of `f64`).
    segs: Vec<([i32; 2], [i32; 2])>,
    /// Sorted `(cell_key, seg_idx)` list for low-memory binary-search lookup.
    grid: Vec<(u64, u32)>,
}

impl BarrierIndex {
    /// Builds a barrier index from all non-tunnel `Motorway` and `Trunk` edges
    /// in `g` plus any explicit railway barrier segments from OSM.
    pub fn build(g: &Graph, rail_segments: &[([f64; 2], [f64; 2])]) -> Self {
        let mut segs: Vec<([i32; 2], [i32; 2])> = (0..g.n_edges())
            .into_par_iter()
            .filter(|&e| {
                let wi = g.way_hot_of((e * 2) as u32);
                matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk) && !wi.has(graph::W_TUNNEL)
            })
            .flat_map_iter(|e| g.edge_points(e).windows(2).map(|w| (w[0], w[1])))
            .collect();
        segs.reserve_exact(rail_segments.len());
        for &(a, b) in rail_segments {
            if a[0].is_finite() && a[1].is_finite() && b[0].is_finite() && b[1].is_finite() {
                segs.push((barrier_deg_to_i32(a), barrier_deg_to_i32(b)));
            }
        }
        segs.shrink_to_fit();

        const BARRIER_CHUNK: usize = 8_192;
        let grid_chunks: Vec<Vec<(u64, u32)>> = segs
            .par_chunks(BARRIER_CHUNK)
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let base = chunk_idx * BARRIER_CHUNK;
                let mut cells = Vec::with_capacity(chunk.len() * 2);
                for (offset, &(a, b)) in chunk.iter().enumerate() {
                    let idx = (base + offset) as u32;
                    for_each_segment_cell(
                        [to_deg(a[0]), to_deg(a[1])],
                        [to_deg(b[0]), to_deg(b[1])],
                        BARRIER_CELL_LNG,
                        BARRIER_CELL_LAT,
                        BARRIER_LNG_PERIOD,
                        |wx, y| {
                            cells.push((cell_key(wx, y), idx));
                        },
                    );
                }
                cells
            })
            .collect();
        let total_cells: usize = grid_chunks.iter().map(Vec::len).sum();
        let mut grid: Vec<(u64, u32)> = Vec::with_capacity(total_cells);
        for chunk in grid_chunks {
            grid.extend(chunk);
        }
        grid.par_sort_unstable();
        grid.dedup();
        grid.shrink_to_fit();
        Self { segs, grid }
    }

    pub fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }
}

/// Checks whether `p0 -> p1` crosses `q0 -> q1` at parameter `t in (0.001, 0.98)`
/// along `p0 -> p1` and `u in [0.0, 1.0]` along `q0 -> q1`.
#[inline]
pub(crate) fn ray_crosses_segment_strict(p0: [f64; 2], p1: [f64; 2], q0: [f64; 2], q1: [f64; 2]) -> bool {
    let rx = p1[0] - p0[0];
    let ry = p1[1] - p0[1];
    let sx = q1[0] - q0[0];
    let sy = q1[1] - q0[1];
    let denom = rx * sy - ry * sx;
    if denom.abs() < 1e-9 {
        return false;
    }
    let dx = q0[0] - p0[0];
    let dy = q0[1] - p0[1];
    let t = (dx * sy - dy * sx) / denom;
    let u = (dx * ry - dy * rx) / denom;
    t > 0.001 && t < 0.98 && (-1e-6..=1.0 + 1e-6).contains(&u)
}

impl BarrierIndex {
    #[inline]
    fn cell_entries(&self, x: i64, y: i64) -> &[(u64, u32)] {
        let k = cell_key(x, y);
        let lo = self.grid.partition_point(|row| row.0 < k);
        let hi = lo + self.grid[lo..].partition_point(|row| row.0 == k);
        &self.grid[lo..hi]
    }

    /// Returns true if the straight line from `a` to `b` crosses any surface
    /// motorway, trunk, or railway barrier strictly before arriving at `b`.
    pub fn segment_crosses_barrier(&self, a: [f64; 2], b: [f64; 2]) -> bool {
        if self.segs.is_empty() || haversine(a, b) < 2.0 {
            return false;
        }
        let ca = barrier_cell(a);
        let cb = barrier_cell(b);
        let (mut x0, mut x1) = (ca.0.min(cb.0), ca.0.max(cb.0));
        if x1 - x0 > BARRIER_LNG_PERIOD / 2 {
            (x0, x1) = (x1, x0 + BARRIER_LNG_PERIOD);
        }
        let (y0, y1) = (ca.1.min(cb.1), ca.1.max(cb.1));
        let lat = (a[1] + b[1]) * 0.5;
        let kx = lat.to_radians().cos().abs().max(1e-6) * 111_320.0;
        let ky = 110_540.0;
        let p0 = [0.0f64, 0.0f64];
        let p1 = [longitude_delta(a[0], b[0]) * kx, (b[1] - a[1]) * ky];
        let min_x = p0[0].min(p1[0]);
        let max_x = p0[0].max(p1[0]);
        let min_y = p0[1].min(p1[1]);
        let max_y = p0[1].max(p1[1]);

        for x in (x0 - 1)..=(x1 + 1) {
            let wx = wrap_cell(x, BARRIER_LNG_PERIOD);
            for y in (y0 - 1)..=(y1 + 1) {
                for &(_, idx) in self.cell_entries(wx, y) {
                    let (ci, di) = self.segs[idx as usize];
                    let c = [to_deg(ci[0]), to_deg(ci[1])];
                    let d = [to_deg(di[0]), to_deg(di[1])];
                    let q0 = [longitude_delta(a[0], c[0]) * kx, (c[1] - a[1]) * ky];
                    let q1 = [q0[0] + longitude_delta(c[0], d[0]) * kx, (d[1] - a[1]) * ky];
                    if q0[0].max(q1[0]) < min_x - 1e-6 || q0[0].min(q1[0]) > max_x + 1e-6 || q0[1].max(q1[1]) < min_y - 1e-6 || q0[1].min(q1[1]) > max_y + 1e-6
                    {
                        continue;
                    }
                    if ray_crosses_segment_strict(p0, p1, q0, q1) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Result of snapping one `CharacterPoint` to 1 edge (or 2 dual carriageways 50/50).
/// Each entry is `(edge_id, weight_share, edge_frac)` where `edge_frac` is the
/// longitudinal fraction in `[0.0, 1.0]` along the edge geometry.
#[derive(Clone, Copy, Debug)]
pub struct SnappedTarget {
    pub edges: [(u32, f32, f32); 2],
    pub count: u8,
    pub street_matched: bool,
}

impl SnappedTarget {
    #[inline]
    pub fn slice(&self) -> &[(u32, f32, f32)] {
        &self.edges[..self.count as usize]
    }
}

#[derive(Clone, Copy)]
struct SnapCand {
    edge: u32,
    dist_m: f64,
    frac: f32,
    ray_origin: [f64; 2],
    edge_pt: [f64; 2],
    tangent: [f64; 2],
    norm_name: u32,
    wi: HotWay,
}

#[inline]
fn class_bias_m(wi: HotWay) -> f64 {
    if wi.has3(graph::W3_ALLEY) {
        return 35.0;
    }
    if wi.has2(graph::W2_SIDEWALK | graph::W2_CROSSING) {
        return 20.0;
    }
    match wi.rc() {
        RoadClass::Pedestrian
        | RoadClass::LivingStreet
        | RoadClass::Primary
        | RoadClass::Secondary
        | RoadClass::Tertiary
        | RoadClass::Residential
        | RoadClass::Unclassified
        | RoadClass::Road => 0.0,
        RoadClass::Footway | RoadClass::Path | RoadClass::Cycleway => 5.0,
        RoadClass::Service | RoadClass::Track | RoadClass::Bridleway => 15.0,
        RoadClass::Steps | RoadClass::Platform | RoadClass::Corridor | RoadClass::Other | RoadClass::Motorway | RoadClass::Trunk => 20.0,
    }
}

/// Closest point on edge `e` to `origin` in local metres around `origin`.
struct PointHit {
    dist_m: f64,
    frac: f32,
    edge_pt: [f64; 2],
    tangent: [f64; 2],
}

fn point_to_edge(g: &Graph, e: u32, origin: [f64; 2], kx: f64, ky: f64) -> Option<PointHit> {
    let pts = g.edge_points(e as usize);
    if pts.len() < 2 {
        return None;
    }
    let mut best_d2 = f64::INFINITY;
    let mut best_pt = [0.0, 0.0];
    let mut best_tan = [1.0, 0.0];
    let mut best_along = 0.0f64;
    let mut total_len = 0.0f64;
    for w in pts.windows(2) {
        let a_deg = [to_deg(w[0][0]), to_deg(w[0][1])];
        let b_deg = [to_deg(w[1][0]), to_deg(w[1][1])];
        let ax = longitude_delta(origin[0], a_deg[0]) * kx;
        let ay = (a_deg[1] - origin[1]) * ky;
        let bx = ax + longitude_delta(a_deg[0], b_deg[0]) * kx;
        let by = (b_deg[1] - origin[1]) * ky;
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let seg_len = l2.sqrt();
        let t = if l2 > 0.0 { (-(ax * vx + ay * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
        let cx = ax + t * vx;
        let cy = ay + t * vy;
        let d2 = cx * cx + cy * cy;
        if d2 < best_d2 {
            best_d2 = d2;
            best_pt = [
                sidewinder_core::geo::wrap_longitude(a_deg[0] + longitude_delta(a_deg[0], b_deg[0]) * t),
                a_deg[1] + (b_deg[1] - a_deg[1]) * t,
            ];
            best_along = total_len + seg_len * t;
            if seg_len > 1e-9 {
                best_tan = [vx / seg_len, vy / seg_len];
            }
        }
        total_len += seg_len;
    }
    let frac = if total_len > 0.0 {
        (best_along / total_len).clamp(0.0, 1.0) as f32
    } else {
        0.5
    };
    best_d2.is_finite().then(|| PointHit {
        dist_m: best_d2.sqrt(),
        frac,
        edge_pt: best_pt,
        tangent: best_tan,
    })
}

fn point_in_local_ring(p: [f64; 2], ring: &[[f64; 2]]) -> bool {
    let mut inside = false;
    let n = ring.len();
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x_int = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x_int {
                inside = !inside;
            }
        }
    }
    inside
}

/// Closest points between 2D segments `a0-a1` and `b0-b1`.
/// Returns `(dist_m, pt_on_a, pt_on_b)`.
fn seg_to_seg(a0: [f64; 2], a1: [f64; 2], b0: [f64; 2], b1: [f64; 2]) -> (f64, [f64; 2], [f64; 2]) {
    let rx = a1[0] - a0[0];
    let ry = a1[1] - a0[1];
    let sx = b1[0] - b0[0];
    let sy = b1[1] - b0[1];
    let denom = rx * sy - ry * sx;
    if denom.abs() > 1e-9 {
        let dx = b0[0] - a0[0];
        let dy = b0[1] - a0[1];
        let t = (dx * sy - dy * sx) / denom;
        let u = (dx * ry - dy * rx) / denom;
        if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
            let p = [a0[0] + t * rx, a0[1] + t * ry];
            return (0.0, p, p);
        }
    }
    let proj = |p: [f64; 2], s0: [f64; 2], s1: [f64; 2]| -> (f64, [f64; 2]) {
        let vx = s1[0] - s0[0];
        let vy = s1[1] - s0[1];
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 {
            (((p[0] - s0[0]) * vx + (p[1] - s0[1]) * vy) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = [s0[0] + t * vx, s0[1] + t * vy];
        ((p[0] - q[0]).hypot(p[1] - q[1]), q)
    };
    let (d1, q1) = proj(a0, b0, b1);
    let mut best = (d1, a0, q1);
    let (d2, q2) = proj(a1, b0, b1);
    if d2 < best.0 {
        best = (d2, a1, q2);
    }
    let (d3, q3) = proj(b0, a0, a1);
    if d3 < best.0 {
        best = (d3, q3, b0);
    }
    let (d4, q4) = proj(b1, a0, a1);
    if d4 < best.0 {
        best = (d4, q4, b1);
    }
    best
}

struct ProjectedOutline {
    rings: Vec<Vec<[f64; 2]>>,
    max_radius_m: f64,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

/// Closest geometric hit between a polygon outline and a graph stretch.
struct OutlineHit {
    dist_m: f64,
    frac: f32,
    boundary_pt: [f64; 2],
    edge_pt: [f64; 2],
    tangent: [f64; 2],
}

impl ProjectedOutline {
    fn from_rings(origin: [f64; 2], kx: f64, ky: f64, rings: &[Vec<[f64; 2]>]) -> Option<Self> {
        let mut proj_rings = Vec::new();
        let mut total_verts = 0usize;
        let mut max_r2 = 0.0f64;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for ring in rings {
            if ring.len() < 3 {
                continue;
            }
            let raw = if ring.len() >= 4 && ring.first() == ring.last() {
                &ring[..ring.len() - 1]
            } else {
                ring.as_slice()
            };
            if raw.len() < 3 {
                continue;
            }
            total_verts = total_verts.saturating_add(raw.len());
            if total_verts > MAX_OUTLINE_VERTICES {
                return None;
            }
            let mut pr = Vec::with_capacity(raw.len());
            for p in raw {
                if !p[0].is_finite() || !p[1].is_finite() {
                    return None;
                }
                let x = longitude_delta(origin[0], p[0]) * kx;
                let y = (p[1] - origin[1]) * ky;
                max_r2 = max_r2.max(x * x + y * y);
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                pr.push([x, y]);
            }
            proj_rings.push(pr);
        }
        let max_radius_m = max_r2.sqrt();
        if proj_rings.is_empty() || !max_radius_m.is_finite() || max_radius_m > MAX_OUTLINE_RADIUS_M {
            return None;
        }
        Some(Self {
            rings: proj_rings,
            max_radius_m,
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    /// Distance from edge `e` to the outline rings (`0.0` if inside or crossing).
    fn distance_to_edge(&self, g: &Graph, e: u32, origin: [f64; 2], kx: f64, ky: f64) -> Option<OutlineHit> {
        let pts = g.edge_points(e as usize);
        if pts.len() < 2 {
            return None;
        }
        let unproj = |p: [f64; 2]| [sidewinder_core::geo::wrap_longitude(origin[0] + p[0] / kx), origin[1] + p[1] / ky];
        let mut best_d = f64::INFINITY;
        let mut best_b = [0.0, 0.0];
        let mut best_e = [0.0, 0.0];
        let mut best_tan = [1.0, 0.0];
        let mut best_along = 0.0f64;
        let mut total_len = 0.0f64;
        let pad = OUTLINE_SNAP_RADIUS_M + 1e-6;

        for w in pts.windows(2) {
            let a_deg = [to_deg(w[0][0]), to_deg(w[0][1])];
            let b_deg = [to_deg(w[1][0]), to_deg(w[1][1])];
            let ea = [longitude_delta(origin[0], a_deg[0]) * kx, (a_deg[1] - origin[1]) * ky];
            let eb = [ea[0] + longitude_delta(a_deg[0], b_deg[0]) * kx, (b_deg[1] - origin[1]) * ky];
            let vx = eb[0] - ea[0];
            let vy = eb[1] - ea[1];
            let seg_len = vx.hypot(vy);
            if ea[0].max(eb[0]) < self.min_x - pad
                || ea[0].min(eb[0]) > self.max_x + pad
                || ea[1].max(eb[1]) < self.min_y - pad
                || ea[1].min(eb[1]) > self.max_y + pad
            {
                total_len += seg_len;
                continue;
            }
            let tan = if seg_len > 1e-9 { [vx / seg_len, vy / seg_len] } else { [1.0, 0.0] };
            let mid = [(ea[0] + eb[0]) * 0.5, (ea[1] + eb[1]) * 0.5];
            let along_of = |p: [f64; 2]| -> f64 {
                if seg_len > 1e-9 {
                    let t = (((p[0] - ea[0]) * vx + (p[1] - ea[1]) * vy) / (seg_len * seg_len)).clamp(0.0, 1.0);
                    total_len + seg_len * t
                } else {
                    total_len
                }
            };
            for ring in &self.rings {
                if point_in_local_ring(ea, ring) {
                    best_d = 0.0;
                    best_b = ea;
                    best_e = ea;
                    best_tan = tan;
                    best_along = total_len;
                    break;
                }
                if point_in_local_ring(eb, ring) {
                    best_d = 0.0;
                    best_b = eb;
                    best_e = eb;
                    best_tan = tan;
                    best_along = total_len + seg_len;
                    break;
                }
                if point_in_local_ring(mid, ring) {
                    best_d = 0.0;
                    best_b = mid;
                    best_e = mid;
                    best_tan = tan;
                    best_along = total_len + seg_len * 0.5;
                    break;
                }
                let n = ring.len();
                for i in 0..n {
                    let (d, pe, pb) = seg_to_seg(ea, eb, ring[i], ring[(i + 1) % n]);
                    if d < best_d {
                        best_d = d;
                        best_b = pb;
                        best_e = pe;
                        best_tan = tan;
                        best_along = along_of(pe);
                    }
                }
            }
            total_len += seg_len;
        }
        let frac = if total_len > 0.0 {
            (best_along / total_len).clamp(0.0, 1.0) as f32
        } else {
            0.5
        };
        best_d.is_finite().then(|| OutlineHit {
            dist_m: best_d,
            frac,
            boundary_pt: unproj(best_b),
            edge_pt: unproj(best_e),
            tangent: best_tan,
        })
    }
}

/// Undirected angle in degrees `[0, 90]` between two unit tangent vectors.
#[inline]
pub(crate) fn tangent_angle_deg(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dot = (a[0] * b[0] + a[1] * b[1]).abs().clamp(0.0, 1.0);
    dot.acos().to_degrees()
}

fn shares_endpoint(g: &Graph, a: u32, b: u32) -> bool {
    let ha = g.hot_edge(a as usize);
    let hb = g.hot_edge(b as usize);
    ha.from == hb.from || ha.from == hb.to || ha.to == hb.from || ha.to == hb.to
}

/// Snaps one `CharacterPoint` to its street edge (or dual carriageways 50/50).
pub fn snap_point(g: &Graph, snapper: &Snapper, names: &StreetNameTable, barriers: &BarrierIndex, pt: &CharacterPoint) -> Option<SnappedTarget> {
    if !pt.lng.is_finite() || !pt.lat.is_finite() || !(-180.0..=180.0).contains(&pt.lng) || !(-90.0..=90.0).contains(&pt.lat) {
        return None;
    }
    let origin = [pt.lng, pt.lat];
    let kx = origin[1].to_radians().cos().abs().max(1e-6) * 111_320.0;
    let ky = 110_540.0;
    let outline = pt.outline.as_deref().and_then(|rings| ProjectedOutline::from_rings(origin, kx, ky, rings));
    let search_r = outline
        .as_ref()
        .map_or(POINT_SNAP_RADIUS_M, |o| (o.max_radius_m + OUTLINE_SNAP_RADIUS_M).max(POINT_SNAP_RADIUS_M));

    let mut raw_edges = Vec::with_capacity(32);
    snapper.visit_edges_near(origin, search_r, |e| {
        if is_character_edge(g, e as usize) {
            raw_edges.push(e);
        }
    });
    if raw_edges.is_empty() {
        return None;
    }
    raw_edges.sort_unstable();
    raw_edges.dedup();

    // Evaluate outline distances first when present; fall back to point distances if
    // no eligible edge is within OUTLINE_SNAP_RADIUS_M of the outline.
    let mut outline_cands: Vec<SnapCand> = Vec::new();
    let mut point_cands: Vec<SnapCand> = Vec::new();
    for e in raw_edges {
        let wi = g.way_hot_of(e * 2);
        let norm_name = names.edge_norm_id(g, e as usize);
        if let Some(ref o) = outline
            && let Some(hit) = o.distance_to_edge(g, e, origin, kx, ky)
            && hit.dist_m <= OUTLINE_SNAP_RADIUS_M
        {
            outline_cands.push(SnapCand {
                edge: e,
                dist_m: hit.dist_m,
                frac: hit.frac,
                ray_origin: hit.boundary_pt,
                edge_pt: hit.edge_pt,
                tangent: hit.tangent,
                norm_name,
                wi,
            });
        }
        if let Some(hit) = point_to_edge(g, e, origin, kx, ky)
            && hit.dist_m <= POINT_SNAP_RADIUS_M
        {
            point_cands.push(SnapCand {
                edge: e,
                dist_m: hit.dist_m,
                frac: hit.frac,
                ray_origin: origin,
                edge_pt: hit.edge_pt,
                tangent: hit.tangent,
                norm_name,
                wi,
            });
        }
    }

    let tier1_match = |pool: &[SnapCand], wanted: u32| -> Option<SnappedTarget> {
        let mut matched: Vec<SnapCand> = pool.iter().copied().filter(|c| c.norm_name == wanted).collect();
        if matched.is_empty() {
            return None;
        }
        let has_non_sidewalk = matched.iter().any(|c| !c.wi.has2(graph::W2_SIDEWALK | graph::W2_CROSSING));
        if has_non_sidewalk {
            matched.retain(|c| !c.wi.has2(graph::W2_SIDEWALK | graph::W2_CROSSING));
        }
        matched.sort_unstable_by(|a, b| a.dist_m.total_cmp(&b.dist_m).then(a.edge.cmp(&b.edge)));
        let best = matched[0];
        let mut best_twin: Option<(f64, u32, f32)> = None;
        for other in &matched[1..] {
            if shares_endpoint(g, best.edge, other.edge) {
                continue;
            }
            let sep = haversine(best.edge_pt, other.edge_pt);
            if sep > DUAL_CARRIAGEWAY_MAX_M {
                continue;
            }
            if tangent_angle_deg(best.tangent, other.tangent) > DUAL_CARRIAGEWAY_MAX_ANGLE_DEG {
                continue;
            }
            let dx = longitude_delta(best.edge_pt[0], other.edge_pt[0]) * kx;
            let dy = (other.edge_pt[1] - best.edge_pt[1]) * ky;
            let lateral = (dx * best.tangent[1] - dy * best.tangent[0]).abs();
            if lateral < DUAL_CARRIAGEWAY_MIN_LATERAL_M {
                continue;
            }
            if best_twin.is_none_or(|(d, e, _)| sep < d || (sep == d && other.edge < e)) {
                best_twin = Some((sep, other.edge, other.frac));
            }
        }
        if let Some((_, twin, twin_frac)) = best_twin {
            Some(SnappedTarget {
                edges: [(best.edge, 0.5, best.frac), (twin, 0.5, twin_frac)],
                count: 2,
                street_matched: true,
            })
        } else {
            Some(SnappedTarget {
                edges: [(best.edge, 1.0, best.frac), (0, 0.0, 0.0)],
                count: 1,
                street_matched: true,
            })
        }
    };

    // Tier 1: Street-name match (preferring outline candidates when present, falling back to point candidates).
    let wanted_norm = pt.street.as_deref().map_or(0, |s| names.lookup_raw(s));
    if wanted_norm != 0
        && let Some(hit) = tier1_match(&outline_cands, wanted_norm).or_else(|| tier1_match(&point_cands, wanted_norm))
    {
        return Some(hit);
    }

    // Tier 2: Nearest frontage fallback with barrier check and class bias.
    // Falls back to point candidates if barrier filtering rejects all outline candidates.
    let tier2_match = |pool: &[SnapCand]| -> Option<SnappedTarget> {
        let mut best: Option<(f64, f64, u32, f32)> = None;
        for c in pool {
            if c.dist_m >= 2.0 && barriers.segment_crosses_barrier(c.ray_origin, c.edge_pt) {
                continue;
            }
            let eff = c.dist_m + class_bias_m(c.wi);
            let better = match best {
                None => true,
                Some((beff, bdist, bedge, _)) => eff
                    .total_cmp(&beff)
                    .then_with(|| c.dist_m.total_cmp(&bdist))
                    .then_with(|| c.edge.cmp(&bedge))
                    .is_lt(),
            };
            if better {
                best = Some((eff, c.dist_m, c.edge, c.frac));
            }
        }
        best.map(|(_, _, edge, frac)| SnappedTarget {
            edges: [(edge, 1.0, frac), (0, 0.0, 0.0)],
            count: 1,
            street_matched: false,
        })
    };

    tier2_match(&outline_cands).or_else(|| tier2_match(&point_cands))
}
