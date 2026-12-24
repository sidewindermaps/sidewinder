//! Snapping a point to the network: the nearest stretch the rider can use,
//! never a motorway, a trunk road or a tunnel (a client's snap_preventions),
//! and never an island of under 200 usable stretches, where no route could
//! start or end (`MIN_NETWORK_EDGES`). Islands are worked out
//! for bikes and for walkers separately: a footpath network can be cut off
//! for one and not the other.
//!
//! The index is a packed tree of boxes over runs of 16 consecutive stretches.
//! Stretches are numbered along a Hilbert curve (sidewinder-build), so a run is a
//! small patch of map. The boxes, level by level, and the islands are worked
//! out when the graph is saved and kept in its file, used in place: nothing
//! to rebuild when a server starts, and about 1 byte of memory per stretch.

use crate::cost::{self, Metric};
use crate::geo::{bearing, haversine, interpolate, longitude_delta, to_deg};
use crate::graph::{self, Graph};
use crate::kinds::RoadClass;
use crate::search::Snap;
use crate::sections::MappedSlice;
use anyhow::{Context, Result, ensure};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

const LEAF: usize = 16;
const FANOUT: usize = 16;
/// Islands under this many usable stretches are never snapped to.
pub const MIN_NETWORK_EDGES: u32 = 200;
/// Default angular tolerance around a requested waypoint heading, degrees.
pub const DEFAULT_HEADING_TOLERANCE_DEG: f64 = 45.0;
/// Maximum vertices accepted in an avoid polygon ring (open or closed).
pub const MAX_AVOID_POLYGON_VERTICES: usize = 64;
/// Maximum local width or height of an avoid polygon bounding box, metres.
pub const MAX_AVOID_POLYGON_SPAN_M: f64 = 25_000.0;
/// Minimum planar area of a non-degenerate avoid polygon, square metres.
pub const MIN_AVOID_POLYGON_AREA_M2: f64 = 1.0;
/// Maximum planar area of an avoid polygon, square metres (100 km^2).
pub const MAX_AVOID_POLYGON_AREA_M2: f64 = 100_000_000.0;
/// Maximum aggregate area across all avoid polygons in a single request (100 km^2).
pub const MAX_AVOID_TOTAL_AREA_M2: f64 = 100_000_000.0;
/// Maximum total matched edges across avoid entries in a single request.
pub const MAX_AVOID_MATCHED_EDGES: usize = 50_000;
/// Maximum total stretches whose geometry may be inspected across avoid
/// polygons in a single request (prevents adversarial polygon scans from
/// faulting excessive cold geometry pages without hitting the matched cap).
pub const MAX_AVOID_INSPECTED_EDGES: usize = 500_000;

/// Why an avoid-polygon spatial scan stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvoidPolygonStop {
    /// Request cancellation or shared search work-budget exhaustion.
    Stopped(crate::search::SearchStopped),
    /// Exceeded the matched-street limit (`max_edges`).
    MatchedCap,
    /// Exceeded the cumulative inspected-street limit (`remaining_inspected`).
    InspectedCap,
}
const MAGIC: u32 = 0x32504e53; // "SNP2"

/// Optional compass heading constraint for endpoint snapping.
#[derive(Clone, Copy, Debug)]
pub struct HeadingFilter {
    /// Compass heading in degrees `[0, 360)`, clockwise from true north.
    pub heading: f64,
    /// Allowed angular difference in degrees `(0, 180]`.
    pub tolerance: f64,
}

/// Shortest angular difference in degrees `[0, 180]` between two compass bearings.
#[inline]
pub fn angular_diff_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(360.0);
    d.min(360.0 - d)
}

/// Travel bearing (degrees `[0, 360)`) of directed edge `de` at geometry segment `seg`.
/// Scans neighboring segments if the projected segment is degenerate (zero length).
pub fn segment_bearing(g: &Graph, de: u32, seg: u32) -> Option<f64> {
    let pts = g.edge_points((de >> 1) as usize);
    if pts.len() < 2 {
        return None;
    }
    let last_seg = pts.len() - 2;
    let idx = (seg as usize).min(last_seg);
    let forward = de & 1 == 0;
    let try_seg = |i: usize| {
        let (a, b) = if forward { (pts[i], pts[i + 1]) } else { (pts[i + 1], pts[i]) };
        (a != b).then(|| bearing([to_deg(a[0]), to_deg(a[1])], [to_deg(b[0]), to_deg(b[1])]))
    };
    if let Some(b) = try_seg(idx) {
        return Some(b);
    }
    for step in 1..=last_seg {
        if let Some(i) = idx.checked_add(step).filter(|&i| i <= last_seg)
            && let Some(b) = try_seg(i)
        {
            return Some(b);
        }
        if let Some(i) = idx.checked_sub(step)
            && let Some(b) = try_seg(i)
        {
            return Some(b);
        }
    }
    None
}

/// Representative travel bearing (degrees `[0, 360)`) at `snap` for API responses.
/// Honors `snap.dir` when restricted; otherwise prefers the usable direction closest
/// to `heading` (if supplied) or the first usable direction.
pub fn matched_bearing(g: &Graph, m: &Metric, snap: &Snap, heading: Option<HeadingFilter>) -> Option<f64> {
    if m.is_blocked(snap.edge) {
        return None;
    }
    if let Some(d) = snap.dir {
        return segment_bearing(g, snap.edge * 2 + u32::from(d), snap.seg);
    }
    let mut best: Option<(f64, f64)> = None;
    for de in [snap.edge * 2, snap.edge * 2 + 1] {
        let usable = if m.p.alleycat {
            cost::bike_usable(g, de) || (m.rider_view().is_some() && cost::opened_bike_usable(g, de))
        } else {
            m.usable(de)
        };
        if !usable {
            continue;
        }
        let Some(b) = segment_bearing(g, de, snap.seg) else {
            continue;
        };
        let score = heading.map_or(0.0, |h| angular_diff_deg(b, h.heading));
        if best.is_none_or(|(s, _)| score < s) {
            best = Some((score, b));
        }
    }
    best.map(|(_, b)| b)
}

/// Validated polygon projected into local metres around `origin`.
struct LocalPolygon {
    origin: [f64; 2],
    cos_lat: f64,
    verts: Vec<[f64; 2]>,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl LocalPolygon {
    fn new(ring: &[[f64; 2]]) -> std::result::Result<Self, &'static str> {
        if ring.len() < 3 {
            return Err("an avoid polygon needs at least 3 vertices.");
        }
        if ring.len() > MAX_AVOID_POLYGON_VERTICES {
            return Err("an avoid polygon accepts at most 64 vertices.");
        }
        for p in ring {
            if !(-180.0..=180.0).contains(&p[0]) || !(-90.0..=90.0).contains(&p[1]) {
                return Err("an avoid polygon vertex must be [longitude, latitude] on Earth.");
            }
        }
        let raw = if ring.len() >= 2 && ring.last() == Some(&ring[0]) {
            &ring[..ring.len() - 1]
        } else {
            ring
        };
        if raw.len() < 3 {
            return Err("an avoid polygon needs at least 3 distinct vertices.");
        }
        let origin = raw[0];
        let mean_lat = raw.iter().map(|p| p[1]).sum::<f64>() / raw.len() as f64;
        let cos_lat = mean_lat.to_radians().cos().abs().max(1e-6);
        let mx = cos_lat * 111_320.0;
        let my = 110_540.0;
        let mut verts = Vec::with_capacity(raw.len());
        let (mut min_dx, mut max_dx) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for p in raw {
            let dx_deg = longitude_delta(origin[0], p[0]);
            min_dx = min_dx.min(dx_deg);
            max_dx = max_dx.max(dx_deg);
            let x = dx_deg * mx;
            let y = (p[1] - origin[1]) * my;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            verts.push([x, y]);
        }
        if max_dx - min_dx > 180.0 {
            return Err("an avoid polygon cannot span more than 180 degrees of longitude.");
        }
        if max_x - min_x > MAX_AVOID_POLYGON_SPAN_M || max_y - min_y > MAX_AVOID_POLYGON_SPAN_M {
            return Err("an avoid polygon bounding box must be at most 25 km across.");
        }
        let n = verts.len();
        for i in 0..n {
            if verts[i] == verts[(i + 1) % n] {
                return Err("an avoid polygon cannot contain consecutive duplicate vertices.");
            }
        }
        for i in 0..n {
            let a = verts[i];
            let b = verts[(i + 1) % n];
            for j in (i + 2)..n {
                if i == 0 && j == n - 1 {
                    continue;
                }
                if segments_intersect(a, b, verts[j], verts[(j + 1) % n]) {
                    return Err("an avoid polygon cannot intersect itself.");
                }
            }
        }
        let mut area2 = 0.0;
        for i in 0..n {
            let a = verts[i];
            let b = verts[(i + 1) % n];
            area2 += a[0] * b[1] - b[0] * a[1];
        }
        let area = area2.abs() * 0.5;
        if !area.is_finite() || area < MIN_AVOID_POLYGON_AREA_M2 {
            return Err("an avoid polygon must enclose at least 1 square metre.");
        }
        if area > MAX_AVOID_POLYGON_AREA_M2 {
            return Err("an avoid polygon area must be at most 100 square kilometres.");
        }
        Ok(Self {
            origin,
            cos_lat,
            verts,
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    fn area_m2(&self) -> f64 {
        let mut area2 = 0.0;
        let n = self.verts.len();
        for i in 0..n {
            let a = self.verts[i];
            let b = self.verts[(i + 1) % n];
            area2 += a[0] * b[1] - b[0] * a[1];
        }
        area2.abs() * 0.5
    }

    fn intersects_box(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
        const EPS: f64 = 1e-6;
        if x1 < self.min_x - EPS || x0 > self.max_x + EPS || y1 < self.min_y - EPS || y0 > self.max_y + EPS {
            return false;
        }
        let (rx0, ry0, rx1, ry1) = (x0 - EPS, y0 - EPS, x1 + EPS, y1 + EPS);
        let n = self.verts.len();
        for &v in &self.verts {
            if v[0] >= rx0 && v[0] <= rx1 && v[1] >= ry0 && v[1] <= ry1 {
                return true;
            }
        }
        if point_in_polygon([x0, y0], &self.verts) {
            return true;
        }
        for i in 0..n {
            if segment_intersects_box(self.verts[i], self.verts[(i + 1) % n], rx0, ry0, rx1, ry1) {
                return true;
            }
        }
        false
    }

    fn intersects_edge(&self, g: &Graph, e: u32) -> bool {
        let pts = g.edge_points(e as usize);
        if pts.is_empty() {
            return false;
        }
        let mx = self.cos_lat * 111_320.0;
        let my = 110_540.0;
        if pts.len() == 1 {
            let p = [
                longitude_delta(self.origin[0], to_deg(pts[0][0])) * mx,
                (to_deg(pts[0][1]) - self.origin[1]) * my,
            ];
            return p[0] >= self.min_x && p[0] <= self.max_x && p[1] >= self.min_y && p[1] <= self.max_y && point_in_polygon(p, &self.verts);
        }
        for w in pts.windows(2) {
            let lon0 = to_deg(w[0][0]);
            let lon1 = to_deg(w[1][0]);
            let ax = longitude_delta(self.origin[0], lon0) * mx;
            let ay = (to_deg(w[0][1]) - self.origin[1]) * my;
            let bx = ax + longitude_delta(lon0, lon1) * mx;
            let by = (to_deg(w[1][1]) - self.origin[1]) * my;
            if ax.max(bx) < self.min_x - 1e-9 || ax.min(bx) > self.max_x + 1e-9 || ay.max(by) < self.min_y - 1e-9 || ay.min(by) > self.max_y + 1e-9 {
                continue;
            }
            let a = [ax, ay];
            let b = [bx, by];
            if point_in_polygon(a, &self.verts) || point_in_polygon(b, &self.verts) {
                return true;
            }
            for i in 0..self.verts.len() {
                if segments_intersect(a, b, self.verts[i], self.verts[(i + 1) % self.verts.len()]) {
                    return true;
                }
            }
        }
        false
    }
}

fn segment_intersects_box(a: [f64; 2], b: [f64; 2], x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
    let mut tmin = 0.0_f64;
    let mut tmax = 1.0_f64;
    let dx = b[0] - a[0];
    if dx.abs() <= 1e-12 {
        if a[0] < x0 || a[0] > x1 {
            return false;
        }
    } else {
        let inv = 1.0 / dx;
        let mut t0 = (x0 - a[0]) * inv;
        let mut t1 = (x1 - a[0]) * inv;
        if t0 > t1 {
            std::mem::swap(&mut t0, &mut t1);
        }
        tmin = tmin.max(t0);
        tmax = tmax.min(t1);
        if tmin > tmax {
            return false;
        }
    }
    let dy = b[1] - a[1];
    if dy.abs() <= 1e-12 {
        if a[1] < y0 || a[1] > y1 {
            return false;
        }
    } else {
        let inv = 1.0 / dy;
        let mut t0 = (y0 - a[1]) * inv;
        let mut t1 = (y1 - a[1]) * inv;
        if t0 > t1 {
            std::mem::swap(&mut t0, &mut t1);
        }
        tmin = tmin.max(t0);
        tmax = tmax.min(t1);
        if tmin > tmax {
            return false;
        }
    }
    tmin <= tmax
}

/// Validates an avoid polygon ring against vertex, simplicity, span, and area limits,
/// returning its local planar area in square metres.
pub fn validate_polygon(ring: &[[f64; 2]]) -> std::result::Result<f64, &'static str> {
    LocalPolygon::new(ring).map(|p| p.area_m2())
}

#[inline]
fn cross_2d(o: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

#[inline]
fn point_on_segment(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> bool {
    const EPS: f64 = 1e-9;
    let scale = (a[0] - b[0]).hypot(a[1] - b[1]).max(1.0);
    cross_2d(a, b, p).abs() <= EPS * scale
        && p[0] >= a[0].min(b[0]) - EPS
        && p[0] <= a[0].max(b[0]) + EPS
        && p[1] >= a[1].min(b[1]) - EPS
        && p[1] <= a[1].max(b[1]) + EPS
}

fn point_in_polygon(p: [f64; 2], poly: &[[f64; 2]]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if point_on_segment(p, a, b) {
            return true;
        }
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x_int = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x_int {
                inside = !inside;
            }
        }
    }
    inside
}

fn segments_intersect(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> bool {
    const EPS: f64 = 1e-9;
    let s1 = (a[0] - b[0]).hypot(a[1] - b[1]).max(1.0);
    let s2 = (c[0] - d[0]).hypot(c[1] - d[1]).max(1.0);
    let d1 = cross_2d(a, b, c);
    let d2 = cross_2d(a, b, d);
    let d3 = cross_2d(c, d, a);
    let d4 = cross_2d(c, d, b);
    if ((d1 > EPS * s1 && d2 < -EPS * s1) || (d1 < -EPS * s1 && d2 > EPS * s1)) && ((d3 > EPS * s2 && d4 < -EPS * s2) || (d3 < -EPS * s2 && d4 > EPS * s2)) {
        return true;
    }
    point_on_segment(c, a, b) || point_on_segment(d, a, b) || point_on_segment(a, c, d) || point_on_segment(b, c, d)
}

/// The visible kind of way a map tap selected. Tracks can be drawn as rough
/// roads or as designated bike trails, so either kind can select one.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapKind {
    Street,
    Path,
}

impl SnapKind {
    pub fn matches(self, rc: RoadClass) -> bool {
        match self {
            Self::Street => !rc.is_path() || rc == RoadClass::Track,
            Self::Path => rc.is_path(),
        }
    }
}

/// A box in OSM's units (1e-7 degrees): west, south, east, north.
type BoxI = [i32; 4];

pub struct Snapper {
    /// levels[0] has a box per run of LEAF stretches; the last level is the root.
    levels: Vec<MappedSlice<BoxI>>,
    /// A bit per stretch: on an island too small to route from, by bike and on foot.
    island_bike: MappedSlice<u32>,
    island_foot: MappedSlice<u32>,
    n_edges: usize,
}

/// The tree and islands, as the words a graph file keeps (section "snap").
pub fn build_index(g: &Graph) -> Vec<u32> {
    let n = g.n_edges();
    let mut levels: Vec<Vec<BoxI>> = Vec::new();
    let leaves: Vec<BoxI> = (0..n.div_ceil(LEAF))
        .map(|run| {
            let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
            for e in run * LEAF..((run + 1) * LEAF).min(n) {
                for p in g.edge_points(e) {
                    b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
                }
            }
            b
        })
        .collect();
    levels.push(leaves);
    while levels.last().unwrap().len() > 1 {
        let below = levels.last().unwrap();
        let up: Vec<BoxI> = below
            .chunks(FANOUT)
            .map(|kids| {
                kids.iter().fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, b| {
                    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
                })
            })
            .collect();
        levels.push(up);
    }
    let mut words: Vec<u32> = vec![MAGIC, n as u32, levels.len() as u32];
    words.extend(levels.iter().map(|l| l.len() as u32));
    for l in &levels {
        for b in l {
            words.extend(b.iter().map(|&v| v as u32));
        }
    }
    words.extend(islands(g, cost::bike_usable, crate::kinds::N_BLOCKS_BIKE));
    words.extend(islands(g, cost::foot_usable, crate::kinds::N_BLOCKS_FOOT));
    words
}

/// Stretches on islands of under MIN_NETWORK_EDGES, among those `can` lets someone use.
/// A junction with a barrier closed to them (`blocks`, such as a private gate)
/// joins nothing, as the search can't pass it (barriers split connectivity).
fn islands(g: &Graph, can: fn(&Graph, u32) -> bool, blocks: u16) -> Vec<u32> {
    let n = g.n_nodes();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(parent: &mut [u32], mut x: u32) -> u32 {
        while parent[x as usize] != x {
            parent[x as usize] = parent[parent[x as usize] as usize];
            x = parent[x as usize];
        }
        x
    }
    let usable = |e: usize| can(g, (e * 2) as u32) || can(g, (e * 2 + 1) as u32);
    let open = |v: u32| g.node_flags[v as usize] & u32::from(blocks) == 0;
    for e in 0..g.n_edges() {
        let he = g.hot_edge(e);
        let (a, b) = (he.from, he.to);
        if usable(e) && open(a) && open(b) {
            let (a, b) = (find(&mut parent, a), find(&mut parent, b));
            if a != b {
                parent[a as usize] = b;
            }
        }
    }
    // Each usable stretch's island, by an open end. NONE: unusable, or closed
    // at both ends (an island of its own).
    const NONE: u32 = u32::MAX;
    let roots: Vec<u32> = (0..g.n_edges())
        .map(|e| {
            let he = g.hot_edge(e);
            let end = [he.from, he.to].into_iter().find(|&v| open(v));
            match end {
                Some(v) if usable(e) => find(&mut parent, v),
                _ => NONE,
            }
        })
        .collect();
    let mut size = vec![0u32; n];
    for &root in &roots {
        if root != NONE {
            size[root as usize] += 1;
        }
    }
    let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
    for e in 0..g.n_edges() {
        let small = if roots[e] == NONE {
            usable(e)
        } else {
            size[roots[e] as usize] < MIN_NETWORK_EDGES
        };
        if small {
            bits[e / 32] |= 1 << (e % 32);
        }
    }
    bits
}

#[derive(Clone, Copy, Debug)]
struct Item {
    d: f64,
    level: u32,
    idx: u32,
}
impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.d.total_cmp(&o.d) == Ordering::Equal
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        o.d.total_cmp(&self.d)
    }
}

impl Snapper {
    /// Validates raw `snap` section bytes against `expected_edges` without
    /// panicking on truncated, misaligned, or overflowing inputs.
    pub fn validate_bytes(bytes: &[u8], expected_edges: usize) -> Result<()> {
        let words: &[u32] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
        Self::validate_words(words, expected_edges).map(|_| ())
    }

    fn validate_words(w: &[u32], expected_edges: usize) -> Result<(usize, Vec<usize>, usize)> {
        ensure!(w.len() >= 3 && w[0] == MAGIC, "invalid snap index header");
        let n_edges = w[1] as usize;
        ensure!(n_edges == expected_edges, "snap index edge count {n_edges} != graph edges {expected_edges}");
        let n_levels = w[2] as usize;
        ensure!((1..=64).contains(&n_levels), "invalid snap level count {n_levels}");
        let header_end = 3usize.checked_add(n_levels).context("snap header overflows")?;
        ensure!(header_end <= w.len(), "truncated snap level header");
        let lens: Vec<usize> = w[3..header_end].iter().map(|&l| l as usize).collect();
        let mut expected_len = n_edges.div_ceil(LEAF);
        for (lvl, &len) in lens.iter().enumerate() {
            ensure!(len == expected_len, "snap level {lvl} length {len} != expected {expected_len}");
            if lvl + 1 < n_levels {
                ensure!(len > 1, "snap has excess levels after root");
                expected_len = len.div_ceil(FANOUT);
            } else {
                ensure!(len <= 1, "snap root level has {len} entries (expected <= 1)");
            }
        }
        let mut at = header_end;
        for &len in &lens {
            let box_words = len.checked_mul(4).context("snap box count overflows")?;
            at = at.checked_add(box_words).context("snap offset overflows")?;
            ensure!(at <= w.len(), "truncated snap level data");
        }
        let bits = n_edges.div_ceil(32);
        let island_words = bits.checked_mul(2).context("snap island word count overflows")?;
        let end = at.checked_add(island_words).context("snap end offset overflows")?;
        ensure!(end == w.len(), "snap index length {} != expected {end}", w.len());
        Ok((header_end, lens, at))
    }

    /// Parses and validates raw `snap` section bytes into a `Snapper`, copying
    /// into owned slices when not `'static`.
    pub fn try_from_bytes(bytes: &[u8], expected_edges: usize) -> Result<Snapper> {
        let words: &[u32] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
        let (header_end, lens, islands_at) = Self::validate_words(words, expected_edges)?;
        let mut at = header_end;
        let mut levels = Vec::with_capacity(lens.len());
        for len in lens {
            let slice: &[BoxI] = bytemuck::try_cast_slice(&words[at..at + len * 4]).map_err(|e| anyhow::anyhow!("snap level cast: {e:?}"))?;
            levels.push(MappedSlice::from_vec(slice.to_vec()));
            at += len * 4;
        }
        let bits = expected_edges.div_ceil(32);
        Ok(Snapper {
            levels,
            island_bike: MappedSlice::from_vec(words[islands_at..islands_at + bits].to_vec()),
            island_foot: MappedSlice::from_vec(words[islands_at + bits..islands_at + 2 * bits].to_vec()),
            n_edges: expected_edges,
        })
    }

    fn try_from_static_words(w: &'static [u32], expected_edges: usize) -> Result<Snapper> {
        let (header_end, lens, islands_at) = Self::validate_words(w, expected_edges)?;
        let mut at = header_end;
        let mut levels = Vec::with_capacity(lens.len());
        for len in lens {
            let slice: &'static [BoxI] = bytemuck::try_cast_slice(&w[at..at + len * 4]).map_err(|e| anyhow::anyhow!("snap level cast: {e:?}"))?;
            levels.push(MappedSlice::from_static(slice));
            at += len * 4;
        }
        let bits = expected_edges.div_ceil(32);
        Ok(Snapper {
            levels,
            island_bike: MappedSlice::from_static(&w[islands_at..islands_at + bits]),
            island_foot: MappedSlice::from_static(&w[islands_at + bits..islands_at + 2 * bits]),
            n_edges: expected_edges,
        })
    }

    /// The graph's own validated index when present; otherwise builds one in
    /// owned memory (without leaking).
    pub fn try_new(g: &Graph) -> Result<Snapper> {
        if g.snap.is_empty() {
            let words = build_index(g);
            Self::try_from_bytes(bytemuck::cast_slice(&words), g.n_edges())
        } else {
            let words: &'static [u32] = bytemuck::try_cast_slice(g.snap).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
            Self::try_from_static_words(words, g.n_edges())
        }
    }

    /// The graph's own index when its file has one; otherwise worked out now.
    pub fn new(g: &Graph) -> Snapper {
        Self::try_new(g).expect("a snapping index matching its graph")
    }

    pub fn on_island(&self, e: u32, foot: bool) -> bool {
        let bits: &[u32] = if foot { &self.island_foot } else { &self.island_bike };
        bits[e as usize / 32] & (1 << (e % 32)) != 0
    }

    /// A stretch on a car island (`car_islands`, strongly connected, from
    /// the build): too small, or a one-way or ban trap, to drive from.
    pub fn on_car_island(g: &Graph, e: u32) -> bool {
        g.car_islands.get(e as usize / 32).is_some_and(|bits| bits & (1 << (e % 32)) != 0)
    }

    /// Whether a stretch is on an island too small to route from under this
    /// model. A stretch outside every area keeps today's island; one in an
    /// area, under a view that opens private streets, takes the opened
    /// network's.
    pub(crate) fn islanded(&self, g: &Graph, m: &Metric, e: u32) -> bool {
        if m.rider_view().is_some() && crate::rider_ends::area_of(g, e, m.p.foot).is_some() {
            crate::rider_ends::islanded(g, e, m.p.foot)
        } else {
            self.on_island(e, m.p.foot)
        }
    }

    fn dir_usable(&self, g: &Graph, m: &Metric, de: u32) -> bool {
        if m.is_blocked(de >> 1) {
            return false;
        }
        if m.is_car() {
            return m.usable(de);
        }
        let opened = m.rider_view().is_some();
        if m.p.alleycat {
            cost::bike_usable(g, de) || (opened && cost::opened_bike_usable(g, de))
        } else {
            m.usable(de)
        }
    }

    /// Returns the allowed direction restriction for `e` at segment `seg` when
    /// matching `h`, or `None` if neither usable direction lies within tolerance.
    fn matching_dir(&self, g: &Graph, m: &Metric, e: u32, seg: u32, h: HeadingFilter) -> Option<Option<u8>> {
        let fwd_ok = self.dir_usable(g, m, e * 2) && segment_bearing(g, e * 2, seg).is_some_and(|b| angular_diff_deg(b, h.heading) <= h.tolerance);
        let bwd_ok = self.dir_usable(g, m, e * 2 + 1) && segment_bearing(g, e * 2 + 1, seg).is_some_and(|b| angular_diff_deg(b, h.heading) <= h.tolerance);
        match (fwd_ok, bwd_ok) {
            (true, true) => Some(None),
            (true, false) => Some(Some(0)),
            (false, true) => Some(Some(1)),
            (false, false) => None,
        }
    }

    fn snappable(&self, g: &Graph, m: &Metric, e: u32) -> bool {
        if m.is_blocked(e) {
            return false;
        }
        if m.is_car() {
            // A drive starts and ends on a street: trunks are streets in much
            // of the world, but not motorways or their ramps, tunnels or
            // ferries; and never on a car island, so the next street is tried.
            let wi = g.way_hot_of(e * 2);
            return (m.usable(e * 2) || m.usable(e * 2 + 1))
                && !Self::on_car_island(g, e)
                && wi.rc() != RoadClass::Motorway
                && !wi.has(graph::W_TUNNEL)
                && !wi.has(graph::W_FERRY);
        }
        // A view that opens private streets snaps to them too, and
        // judges islands on the network it opens.
        let opened = m.rider_view().is_some();
        let usable = if m.p.alleycat {
            cost::bike_usable(g, e * 2)
                || cost::bike_usable(g, e * 2 + 1)
                || (opened && (cost::opened_bike_usable(g, e * 2) || cost::opened_bike_usable(g, e * 2 + 1)))
        } else {
            m.usable(e * 2) || m.usable(e * 2 + 1)
        };
        if self.islanded(g, m, e) || !usable {
            return false;
        }
        let wi = g.way_hot_of(e * 2);
        !matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk) && !wi.has(graph::W_TUNNEL) && !wi.has(graph::W_FERRY)
    }

    /// Shared box-tree traversal for radius queries: calls `visit(edge, qx, qy, kx, ky)`
    /// for every edge in every leaf box within `radius` metres of `p`.
    fn visit_within(&self, p: [f64; 2], radius: f64, mut visit: impl FnMut(u32, f64, f64, f64, f64)) {
        let Some(proj) = LocalProjection::new(self, p, radius) else {
            return;
        };
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        while let Some((level, idx)) = pending.pop() {
            if proj.box_distance(&self.levels[level][idx]) > radius {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    visit(e as u32, proj.qx, proj.qy, proj.kx, proj.ky);
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
    }

    /// Calls `visit(edge)` for every stretch whose leaf box lies within `radius`
    /// metres of `p`, unfiltered by access rules.
    pub fn visit_edges_near(&self, p: [f64; 2], radius: f64, mut visit: impl FnMut(u32)) {
        self.visit_within(p, radius, |e, _, _, _, _| visit(e));
    }

    /// Calls `visit(edge)` for stretches whose leaf boxes lie within `radius`
    /// metres of `p`, stopping immediately when `visit` returns `false`.
    pub(crate) fn visit_edges_near_until(&self, p: [f64; 2], radius: f64, mut visit: impl FnMut(u32) -> bool) {
        let Some(proj) = LocalProjection::new(self, p, radius) else {
            return;
        };
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        while let Some((level, idx)) = pending.pop() {
            if proj.box_distance(&self.levels[level][idx]) > radius {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    if !visit(e as u32) {
                        return;
                    }
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
    }

    /// Every stretch whose geometry passes within `radius` metres of `p`,
    /// unfiltered by access rules, sorted nearest-first (ties by stretch id).
    pub fn edges_near(&self, g: &Graph, p: [f64; 2], radius: f64) -> Vec<(u32, f64)> {
        let mut found = Vec::new();
        self.visit_within(p, radius, |e, qx, qy, kx, ky| {
            if let Some((d, _, _)) = nearest_segment(g, e, qx, qy, kx, ky)
                && d <= radius
            {
                found.push((e, d));
            }
        });
        found.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        found
    }

    /// Every model-usable stretch whose geometry passes within `radius`
    /// metres. Unlike endpoint snapping, this includes tunnels, ferries,
    /// small islands and Alleycat-only ways. No access or snap rules change.
    pub fn within_radius(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<u32> {
        let mut found = Vec::new();
        self.visit_within(p, radius, |e, qx, qy, kx, ky| {
            if (m.usable(e * 2) || m.usable(e * 2 + 1)) && nearest_segment(g, e, qx, qy, kx, ky).is_some_and(|(d, _, _)| d <= radius) {
                found.push(e);
            }
        });
        found.sort_unstable();
        found
    }

    /// Every model-usable stretch (either direction) whose line passes within
    /// `radius` metres, with the nearest point on each, nearest first (ties
    /// by stretch). As `within_radius`, it keeps tunnels, ferries and small
    /// islands: for laying a line onto the graph (`matching`), not choosing
    /// where a route starts.
    pub fn near(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<Candidate> {
        let mut found: Vec<(f64, u32, u32, f64)> = Vec::new();
        self.visit_within(p, radius, |e, qx, qy, kx, ky| {
            if let Some((d, seg, t)) = nearest_segment(g, e, qx, qy, kx, ky)
                && d <= radius
                && (m.usable(e * 2) || m.usable(e * 2 + 1))
            {
                found.push((d, e, seg, t));
            }
        });
        found.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        found
            .into_iter()
            .map(|(d, e, seg, t)| Candidate {
                edge: e,
                seg,
                t,
                frac: share(g, e, seg, t),
                dist_m: d as f32,
            })
            .collect()
    }

    /// The stretches a route could pass a point on (`crate::pass`):
    /// every stretch the model can ride (either way) whose line comes within
    /// `radius` metres of `p`, sorted, each with the shares of it (as
    /// `Snap::frac` counts, from its first junction) that do, in order. On
    /// the same local flat measure as snapping. Not a tunnel or a ferry,
    /// where a rider can't see the point, nor a small island no route
    /// reaches (the islands snapping keeps off).
    pub fn passing(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<(u32, Vec<(f64, f64)>)> {
        let mut found = Vec::new();
        self.visit_within(p, radius, |e, qx, qy, kx, ky| {
            if !(m.usable(e * 2) || m.usable(e * 2 + 1)) || self.islanded(g, m, e) {
                return;
            }
            let wi = g.way_hot_of(e * 2);
            if wi.has(graph::W_TUNNEL) || wi.has(graph::W_FERRY) {
                return;
            }
            let spans = spans_within(g, e, qx, qy, kx, ky, radius);
            if !spans.is_empty() {
                found.push((e, spans));
            }
        });
        found.sort_unstable_by_key(|x| x.0);
        found
    }

    /// Every model-usable stretch whose geometry intersects `ring` (in either
    /// direction), sorted. Keeps tunnels, ferries, small islands and Alleycat-only
    /// ways, matching `within_radius`. Returns an empty list for invalid polygons.
    pub fn within_polygon(&self, g: &Graph, m: &Metric, ring: &[[f64; 2]]) -> Vec<u32> {
        let mut unlimited = usize::MAX;
        self.within_polygon_budgeted(g, m, ring, None, usize::MAX, &mut unlimited).unwrap_or_default()
    }

    /// Like `within_polygon`, testing geometry intersection before querying lazy
    /// edge weights (preventing `WeightPool` pollution outside the polygon),
    /// charging `control.work` per inspected node/edge, polling `control` for
    /// cancellation/exhaustion, and failing with `Err(None)` if more than
    /// `max_edges` stretches match or more than `MAX_AVOID_INSPECTED_EDGES`
    /// stretches are inspected.
    pub fn within_polygon_controlled(
        &self,
        g: &Graph,
        m: &Metric,
        ring: &[[f64; 2]],
        control: Option<&crate::search::SearchControl>,
        max_edges: usize,
    ) -> std::result::Result<Vec<u32>, Option<crate::search::SearchStopped>> {
        let mut inspected_budget = MAX_AVOID_INSPECTED_EDGES;
        self.within_polygon_budgeted(g, m, ring, control, max_edges, &mut inspected_budget)
            .map_err(|err| match err {
                AvoidPolygonStop::Stopped(reason) => Some(reason),
                AvoidPolygonStop::MatchedCap | AvoidPolygonStop::InspectedCap => None,
            })
    }

    /// Like `within_polygon_controlled`, sharing `remaining_inspected` across
    /// multiple avoid polygons in the same request and distinguishing matched
    /// vs. inspected caps.
    pub fn within_polygon_budgeted(
        &self,
        g: &Graph,
        m: &Metric,
        ring: &[[f64; 2]],
        control: Option<&crate::search::SearchControl>,
        max_edges: usize,
        remaining_inspected: &mut usize,
    ) -> std::result::Result<Vec<u32>, AvoidPolygonStop> {
        let Ok(poly) = LocalPolygon::new(ring) else {
            return Ok(Vec::new());
        };
        if self.levels.is_empty() || self.n_edges == 0 {
            return Ok(Vec::new());
        }
        let ox = poly.origin[0] * 1e7;
        let oy = poly.origin[1] * 1e7;
        let kx = poly.cos_lat * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let box_overlaps = |b: &BoxI| {
            let by0 = (b[1] as f64 - oy) * ky;
            let by1 = (b[3] as f64 - oy) * ky;
            if by1 < poly.min_y - 1e-6 || by0 > poly.max_y + 1e-6 {
                return false;
            }
            if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
                return true;
            }
            [-3.6e9, 0.0, 3.6e9].into_iter().any(|shift| {
                let bx0 = (b[0] as f64 + shift - ox) * kx;
                let bx1 = (b[2] as f64 + shift - ox) * kx;
                poly.intersects_box(bx0, by0, bx1, by1)
            })
        };
        if let Some(c) = control {
            c.request_result().map_err(AvoidPolygonStop::Stopped)?;
        }
        let edge_work = poly.verts.len().div_ceil(8).max(1);
        let mut pending_work = 0usize;
        let flush_work = |pending: &mut usize| -> std::result::Result<(), AvoidPolygonStop> {
            let charge = std::mem::take(pending);
            if let Some(c) = control {
                if c.is_cancelled() {
                    return Err(AvoidPolygonStop::Stopped(crate::search::SearchStopped::Cancelled));
                }
                if charge > 0 {
                    c.work.charge(charge).map_err(AvoidPolygonStop::Stopped)?;
                }
            }
            Ok(())
        };

        let mut found = Vec::new();
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        while let Some((level, idx)) = pending.pop() {
            pending_work += edge_work;
            if pending_work >= 64 {
                flush_work(&mut pending_work)?;
            }
            if !box_overlaps(&self.levels[level][idx]) {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    if *remaining_inspected == 0 {
                        flush_work(&mut pending_work)?;
                        return Err(AvoidPolygonStop::InspectedCap);
                    }
                    *remaining_inspected -= 1;
                    pending_work += edge_work;
                    if pending_work >= 64 {
                        flush_work(&mut pending_work)?;
                    }
                    let e = e as u32;
                    // Test geometry before querying lazy edge weights so edges outside
                    // the polygon never touch or evict WeightPool entries.
                    if poly.intersects_edge(g, e) && (m.usable(e * 2) || m.usable(e * 2 + 1)) {
                        found.push(e);
                        if found.len() > max_edges {
                            flush_work(&mut pending_work)?;
                            return Err(AvoidPolygonStop::MatchedCap);
                        }
                    }
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
        flush_work(&mut pending_work)?;
        found.sort_unstable();
        Ok(found)
    }

    /// The nearest usable stretch within `max_m` metres.
    pub fn snap(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64) -> Option<Snap> {
        self.snap_filtered(g, m, p, max_m, &|_| true)
    }

    /// The nearest usable stretch within `max_m` metres matching `heading`, when supplied.
    pub fn snap_with_heading(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, heading: Option<HeadingFilter>) -> Option<Snap> {
        self.snap_filtered_heading(g, m, p, max_m, &|_| true, heading)
    }

    /// A map-selected kind of way, under the ordinary endpoint rules. The
    /// returned projection must stay put when /route snaps it without a kind.
    /// In particular, a class filter cannot bypass the closed-gate heuristic.
    pub fn snap_kind(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, kind: Option<SnapKind>) -> Option<Snap> {
        self.snap_kind_with_heading(g, m, p, max_m, kind, None)
    }

    /// Like `snap_kind`, optionally restricting candidates to edges aligned with `heading`.
    pub fn snap_kind_with_heading(
        &self,
        g: &Graph,
        m: &Metric,
        p: [f64; 2],
        max_m: f64,
        kind: Option<SnapKind>,
        heading: Option<HeadingFilter>,
    ) -> Option<Snap> {
        let snapped = self.snap_filtered_heading(g, m, p, max_m, &|e| kind.is_none_or(|kind| kind.matches(g.way_hot_of(e * 2).rc())), heading)?;
        let routed = self.snap_with_heading(g, m, snapped.point, crate::plan::SNAP_M, heading)?;
        if haversine(snapped.point, routed.point) > 0.01 || kind.is_some_and(|kind| !kind.matches(g.way_hot_of(routed.edge * 2).rc())) {
            return None;
        }
        Some(snapped)
    }

    /// Where a trip to `p` ends when some stretches are preferred: the
    /// nearest stretch `prefer` keeps within `prefer_m` metres (a street by
    /// its name, say), under the ordinary endpoint rules, when routing's own
    /// snap (`snap` within `SNAP_M`) keeps that point where it is; else the
    /// ordinary snap within `max_m`. The flag says whether the preferred
    /// stretch was taken. A route sent to the point ends there, unmoved.
    pub fn snap_preferring(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, prefer_m: f64, prefer: &dyn Fn(u32) -> bool) -> Option<(Snap, bool)> {
        if let Some(s) = self.snap_filtered(g, m, p, prefer_m.min(max_m), prefer)
            && self
                .snap(g, m, s.point, crate::plan::SNAP_M)
                .is_some_and(|routed| haversine(routed.point, s.point) <= 0.01)
        {
            return Some((s, true));
        }
        self.snap(g, m, p, max_m).map(|s| (s, false))
    }

    /// A leg's ends moved off the islands they're shut in, when its
    /// search found no way through: an end whose piece of the map (the
    /// stretches `search` can use, either way, joined at junctions it can
    /// pass) has fewer than `ISLAND_MAX_EDGES` stretches and doesn't hold the
    /// other end is snapped again, under `snap` (the model points are placed
    /// with), to the nearest stretch outside every such piece within
    /// `ISLAND_MOVE_M` of the point asked for. `a` moves only when `move_a`
    /// (a stop shared with the leg before stays where that leg ended). None
    /// when neither end moves; a moved end's `dist_m` is from the point asked.
    pub fn off_islands(&self, g: &Graph, snap: &Metric, search: &Metric, a: &Snap, b: &Snap, move_a: bool) -> Option<(Snap, Snap)> {
        self.off_islands_with_heading(g, snap, search, a, b, move_a, None, None)
    }

    /// Like `off_islands`, keeping optional heading constraints on moved ends.
    #[allow(clippy::too_many_arguments)]
    pub fn off_islands_with_heading(
        &self,
        g: &Graph,
        snap: &Metric,
        search: &Metric,
        a: &Snap,
        b: &Snap,
        move_a: bool,
        heading_a: Option<HeadingFilter>,
        heading_b: Option<HeadingFilter>,
    ) -> Option<(Snap, Snap)> {
        // Check genuine graph connectivity without request overlays so hard avoid
        // barriers never masquerade as disconnected islands and teleport endpoints.
        let base_search = search.without_overlay();
        let shut_in = |s: &Snap, other: &Snap| island_of(g, &base_search, s.edge).filter(|piece| !piece.contains(&other.edge));
        let moved = |s: &Snap, other: &Snap, piece, h| self.off_island(g, snap, &base_search, s.original.unwrap_or(s.point), other.edge, piece, h);
        let na = if move_a {
            shut_in(a, b).and_then(|piece| moved(a, b, piece, heading_a))
        } else {
            None
        };
        let nb = shut_in(b, a).and_then(|piece| moved(b, a, piece, heading_b));
        if na.is_none() && nb.is_none() {
            return None;
        }
        Some((na.unwrap_or(*a), nb.unwrap_or(*b)))
    }

    /// The nearest snap to `p` off `piece`, within `ISLAND_MOVE_M`, on a
    /// large piece (`island_of`) or the one holding stretch `other`; other
    /// small pieces found on the way are passed over.
    #[allow(clippy::too_many_arguments)]
    fn off_island(
        &self,
        g: &Graph,
        snap: &Metric,
        search: &Metric,
        p: [f64; 2],
        other: u32,
        mut piece: HashSet<u32>,
        heading: Option<HeadingFilter>,
    ) -> Option<Snap> {
        for _ in 0..ISLAND_TRIES {
            let s = self.snap_filtered_heading(g, snap, p, ISLAND_MOVE_M, &|e| !piece.contains(&e), heading)?;
            match island_of(g, search, s.edge) {
                Some(small) if !small.contains(&other) => piece.extend(small),
                _ => return Some(s),
            }
        }
        None
    }

    fn snap_filtered(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, keep: &dyn Fn(u32) -> bool) -> Option<Snap> {
        self.snap_filtered_heading(g, m, p, max_m, keep, None)
    }

    fn snap_filtered_heading(
        &self,
        g: &Graph,
        m: &Metric,
        p: [f64; 2],
        max_m: f64,
        keep: &dyn Fn(u32) -> bool,
        heading: Option<HeadingFilter>,
    ) -> Option<Snap> {
        let proj = LocalProjection::new(self, p, max_m)?;
        let top = self.levels.len() - 1;
        let mut heap = BinaryHeap::new();
        for (i, b) in self.levels[top].iter().enumerate() {
            heap.push(Item {
                d: proj.box_distance(b),
                level: top as u32,
                idx: i as u32,
            });
        }
        // The nearest, and the others within SHUT_IN_ALT_M of it, in case the
        // nearest is shut in (`shut_in`).
        type SnapHit = (f64, (u32, u32, f64), Option<u8>);
        let mut found: Vec<SnapHit> = Vec::new();
        let nearest = |found: &[SnapHit]| found.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
        while let Some(Item { d, level, idx }) = heap.pop() {
            if d > max_m || d > nearest(&found) + SHUT_IN_ALT_M {
                break;
            }
            if level == 0 {
                let first = idx as usize * LEAF;
                for e in first..(first + LEAF).min(self.n_edges) {
                    let e = e as u32;
                    let Some((raw_dist, raw_seg, raw_t)) = nearest_segment(g, e, proj.qx, proj.qy, proj.kx, proj.ky) else {
                        continue;
                    };
                    if raw_dist > max_m || raw_dist > nearest(&found) + SHUT_IN_ALT_M || !self.snappable(g, m, e) || !keep(e) {
                        continue;
                    }
                    let (dist, seg, t, dir) = match heading {
                        Some(h) => match nearest_matching_segment(g, e, proj.qx, proj.qy, proj.kx, proj.ky, |seg| self.matching_dir(g, m, e, seg, h)) {
                            Some(hit) if hit.0 <= max_m && hit.0 <= nearest(&found) + SHUT_IN_ALT_M => hit,
                            _ => continue,
                        },
                        None => (raw_dist, raw_seg, raw_t, None),
                    };
                    found.push((dist, (e, seg, t), dir));
                }
            } else {
                let below = &self.levels[level as usize - 1];
                let first = idx as usize * FANOUT;
                for k in first..(first + FANOUT).min(below.len()) {
                    heap.push(Item {
                        d: proj.box_distance(&below[k]),
                        level: level - 1,
                        idx: k as u32,
                    });
                }
            }
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        let nearest_d = found.first()?.0;
        found.retain(|c| c.0 <= nearest_d + SHUT_IN_ALT_M);
        let plain: Vec<(f64, (u32, u32, f64))> = found.iter().map(|&(d, k, _)| (d, k)).collect();
        let (dist, (e, seg, t), dir) = found[shut_in(g, m, &plain)];
        Some(Snap {
            original: Some(p),
            dir,
            ..snap_at(g, e, seg, t, dist)
        })
    }
}

/// Local equirectangular scale around a query point in OSM units (`1e-7` deg)
/// for bounding-box pruning across `visit_within` and `snap_filtered`.
struct LocalProjection {
    qx: f64,
    qy: f64,
    kx: f64,
    ky: f64,
}

impl LocalProjection {
    fn new(snapper: &Snapper, p: [f64; 2], limit_m: f64) -> Option<Self> {
        if snapper.levels.is_empty() || snapper.n_edges == 0 || !p[0].is_finite() || !p[1].is_finite() || !limit_m.is_finite() || limit_m < 0.0 {
            return None;
        }
        let kx = p[1].to_radians().cos() * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let (qx, qy) = (p[0] * 1e7, p[1] * 1e7);
        if !qx.is_finite() || !qy.is_finite() {
            return None;
        }
        Some(Self { qx, qy, kx, ky })
    }

    /// Distance in metres from the query point to `b`, unwrapping longitude
    /// across the date line and leaving >180-degree boxes unpruned in longitude.
    #[inline]
    fn box_distance(&self, b: &BoxI) -> f64 {
        let gap = |x: f64| (b[0] as f64 - x).max(x - b[2] as f64).max(0.0);
        // A stored box spanning more than half the world can contain a short-arc
        // segment crossing the date line outside its numeric longitude interval.
        let dx = if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
            0.0
        } else {
            gap(self.qx).min(gap(self.qx - 3.6e9)).min(gap(self.qx + 3.6e9)) * self.kx
        };
        let dy = (b[1] as f64 - self.qy).max(self.qy - b[3] as f64).max(0.0) * self.ky;
        (dx * dx + dy * dy).sqrt()
    }
}

/// A piece of the map with fewer stretches than this, cut off from a leg's
/// other end, is an island the end is moved off. The largest pieces apart from
/// the main network are typically isolated airport road networks and ferry-linked
/// islands (~350-3,800 stretches).
pub const ISLAND_MAX_EDGES: usize = 5_000;
/// How far from the point asked for a moved end may be, metres: as far as
/// any point may snap (`plan::SNAP_M`).
pub const ISLAND_MOVE_M: f64 = crate::plan::SNAP_M;
/// How many pieces a moved end tries before giving up.
const ISLAND_TRIES: usize = 4;

/// The stretches of the piece of the map holding `e`, when it has fewer than
/// `ISLAND_MAX_EDGES`: those `m` can use either way, joined at junctions it
/// can pass. None for a larger piece (the main network, as a rule).
pub fn island_of(g: &Graph, m: &Metric, e: u32) -> Option<HashSet<u32>> {
    let usable = |de: u32| m.usable(de) || m.usable(de ^ 1);
    let mut edges = HashSet::from([e]);
    let mut seen = HashSet::new();
    let he = g.hot_edge(e as usize);
    let mut stack = vec![he.from, he.to];
    while let Some(v) = stack.pop() {
        if !seen.insert(v) || !m.passable(v) {
            continue;
        }
        for &de in g.out_arcs(v) {
            if usable(de) && edges.insert(de >> 1) {
                if edges.len() >= ISLAND_MAX_EDGES {
                    return None;
                }
                stack.push(g.head(de));
            }
        }
    }
    Some(edges)
}

/// Another stretch this much further than the nearest may be taken instead
/// when a barrier shuts the nearest off from it, metres.
const SHUT_IN_ALT_M: f64 = 30.0;
/// How far along the streets the two must fail to meet, metres.
const SHUT_IN_REACH_M: f64 = 300.0;
/// How close they are along the streets once barriers are ignored, metres.
const SHUT_IN_NEAR_M: f64 = 60.0;

/// Which candidate to snap to: the nearest, unless a barrier closed to this
/// traveller shuts it off from another candidate within 30 m more of the
/// point, on the side with more streets: a courtyard behind a gate a route
/// can only enter the long way round (Moscow, a courtyard off Pyatnitskaya
/// behind a `bicycle=no` gate: 7.4 km instead of 3.9). Shut off means the
/// two meet within 60 m along the streets when barriers are ignored, and not
/// within 300 m when they're respected. Two stretches apart for other reasons
/// (a river, a bridge above a path) aren't, and keep the nearest.
fn shut_in(g: &Graph, m: &Metric, found: &[(f64, (u32, u32, f64))]) -> usize {
    if found.len() < 2 {
        return 0;
    }
    let near = found[0].1.0;
    // Most points have no barrier closed to them near: one small search says so.
    let (_, close, barrier) = surroundings(g, m, near, SHUT_IN_NEAR_M, false);
    if !barrier {
        return 0;
    }
    let (near_len, reached, _) = surroundings(g, m, near, SHUT_IN_REACH_M, true);
    for (i, c) in found.iter().enumerate().skip(1) {
        let e = c.1.0;
        if reached.contains(&e) {
            return 0; // the nearest meets the others nearby
        }
        if close.contains(&e) && surroundings(g, m, e, SHUT_IN_REACH_M, true).0 > near_len {
            return i;
        }
    }
    0
}

/// The length of the streets this traveller can reach within `reach_m` of an
/// edge's ends, those edges, and whether a barrier closed to them was met;
/// without passing such a barrier, when `barriers`.
fn surroundings(g: &Graph, m: &Metric, e: u32, reach_m: f64, barriers: bool) -> (f64, std::collections::HashSet<u32>, bool) {
    use std::collections::{HashMap, HashSet};
    let usable = |de: u32| m.usable(de) || m.usable(de ^ 1);
    let mut dist: HashMap<u32, f64> = HashMap::new();
    let mut heap = BinaryHeap::new();
    let he = g.hot_edge(e as usize);
    for v in [he.from, he.to] {
        dist.insert(v, 0.0);
        heap.push(Item { d: 0.0, level: 0, idx: v });
    }
    let mut edges = HashSet::from([e]);
    let mut length = f64::from(he.len);
    let mut barrier = false;
    while let Some(Item { d, idx: v, .. }) = heap.pop() {
        if d > dist.get(&v).copied().unwrap_or(f64::INFINITY) {
            continue;
        }
        if !m.passable(v) {
            barrier = true;
            if barriers {
                continue;
            }
        }
        for &de in g.out_arcs(v) {
            if !usable(de) {
                continue;
            }
            let len = f64::from(g.edge_len((de >> 1) as usize));
            if edges.insert(de >> 1) {
                length += len;
            }
            let (u, nd) = (g.head(de), d + len);
            if nd <= reach_m && nd < dist.get(&u).copied().unwrap_or(f64::INFINITY) {
                dist.insert(u, nd);
                heap.push(Item { d: nd, level: 0, idx: u });
            }
        }
    }
    (length, edges, barrier)
}

/// Project segment `w` and query `(qx, qy)` into local metres around `w[0]`,
/// unwrapping longitude across the antimeridian when needed.
#[inline]
fn unwrap_segment(w: &[[i32; 2]], qx: f64, qy: f64, kx: f64, ky: f64) -> ([f64; 2], [f64; 2], [f64; 2]) {
    let (ax, ay) = (w[0][0] as f64 * kx, w[0][1] as f64 * ky);
    let (mut bx, by) = (w[1][0] as f64 * kx, w[1][1] as f64 * ky);
    let (mut px, py) = (qx * kx, qy * ky);
    let (dx, dq) = (w[1][0] as f64 - w[0][0] as f64, qx - w[0][0] as f64);
    if dx > 1.8e9 || dx <= -1.8e9 || dq > 1.8e9 || dq <= -1.8e9 {
        bx = ax + crate::geo::longitude_delta(to_deg(w[0][0]), to_deg(w[1][0])) * 1e7 * kx;
        px = ax + crate::geo::longitude_delta(to_deg(w[0][0]), qx * 1e-7) * 1e7 * kx;
    }
    ([ax, ay], [bx, by], [px, py])
}

/// The nearest segment of an edge whose bearing satisfies `match_dir`.
/// Checks every segment so curved or hairpin edges and exact bend vertices
/// match the segment aligned with the requested heading.
fn nearest_matching_segment(
    g: &Graph,
    e: u32,
    qx: f64,
    qy: f64,
    kx: f64,
    ky: f64,
    match_dir: impl Fn(u32) -> Option<Option<u8>>,
) -> Option<(f64, u32, f64, Option<u8>)> {
    let pts = g.edge_points(e as usize);
    let mut best: Option<(f64, u32, f64, Option<u8>)> = None;
    for (i, w) in pts.windows(2).enumerate() {
        let Some(dir) = match_dir(i as u32) else {
            continue;
        };
        let ([ax, ay], [bx, by], [px, py]) = unwrap_segment(w, qx, qy, kx, ky);
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 {
            (((px - ax) * vx + (py - ay) * vy) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d2 = (px - ax - t * vx).powi(2) + (py - ay - t * vy).powi(2);
        if best.is_none_or(|b| d2 < b.0) {
            best = Some((d2, i as u32, t, dir));
        }
    }
    best.map(|(d2, i, t, dir)| (d2.sqrt(), i, t, dir))
}

/// The nearest segment of an edge to a point, all in OSM units scaled by
/// (kx, ky) metres: (metres, segment, how far along it).
#[inline]
fn nearest_segment(g: &Graph, e: u32, qx: f64, qy: f64, kx: f64, ky: f64) -> Option<(f64, u32, f64)> {
    let pts = g.edge_points(e as usize);
    let mut best: Option<(f64, u32, f64)> = None;
    for (i, w) in pts.windows(2).enumerate() {
        let ([ax, ay], [bx, by], [px, py]) = unwrap_segment(w, qx, qy, kx, ky);
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 {
            (((px - ax) * vx + (py - ay) * vy) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d2 = (px - ax - t * vx).powi(2) + (py - ay - t * vy).powi(2);
        if best.is_none_or(|b| d2 < b.0) {
            best = Some((d2, i as u32, t));
        }
    }
    best.map(|(d2, i, t)| (d2.sqrt(), i, t))
}

/// The shares of an edge (as `Snap::frac` counts) whose line is within
/// `radius` metres of a point, on `nearest_segment`'s measure: per segment,
/// where the segment crosses the circle, joined where they meet.
fn spans_within(g: &Graph, e: u32, qx: f64, qy: f64, kx: f64, ky: f64, radius: f64) -> Vec<(f64, f64)> {
    let pts = g.edge_points(e as usize);
    let len = |w: &[[i32; 2]]| haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    let total: f64 = pts.windows(2).map(len).sum::<f64>().max(1e-9);
    let mut before = 0.0;
    let mut out: Vec<(f64, f64)> = Vec::new();
    for w in pts.windows(2) {
        let ([ax, ay], [bx, by], [px, py]) = unwrap_segment(w, qx, qy, kx, ky);
        // |a + t v - p|^2 <= r^2, for t in [0, 1].
        let (vx, vy) = (bx - ax, by - ay);
        let (wx, wy) = (ax - px, ay - py);
        let a = vx * vx + vy * vy;
        let b = 2.0 * (wx * vx + wy * vy);
        let c = wx * wx + wy * wy - radius * radius;
        let span = if a <= 0.0 {
            (c <= 0.0).then_some((0.0, 1.0))
        } else {
            let disc = b * b - 4.0 * a * c;
            (disc >= 0.0)
                .then(|| {
                    let root = disc.sqrt();
                    (((-b - root) / (2.0 * a)).max(0.0), ((-b + root) / (2.0 * a)).min(1.0))
                })
                .filter(|(t0, t1)| t0 <= t1)
        };
        let here = len(w);
        if let Some((t0, t1)) = span {
            let (lo, hi) = ((before + here * t0) / total, (before + here * t1) / total);
            match out.last_mut() {
                Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
                _ => out.push((lo, hi)),
            }
        }
        before += here;
    }
    out
}

/// A stretch near a point (`Snapper::near`): where on it, and how far, kept
/// small; `snap_at` makes the snap.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub edge: u32,
    /// The segment of the stretch's line nearest the point, and how far along it.
    pub seg: u32,
    pub t: f64,
    /// How far along the whole stretch, as a share of its length (`Snap::frac`).
    pub frac: f64,
    pub dist_m: f32,
}

/// `snap_at`'s share of the whole edge, without its allocations: the same
/// sums in the same order.
fn share(g: &Graph, e: u32, seg: u32, t: f64) -> f64 {
    let pts = g.edge_points(e as usize);
    let len = |w: &[[i32; 2]]| haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    let total: f64 = pts.windows(2).map(len).sum::<f64>().max(1e-9);
    let before: f64 = pts.windows(2).take(seg as usize).map(len).sum();
    let here = pts.windows(2).nth(seg as usize).map_or(0.0, len);
    (before + here * t) / total
}

/// The snapped point at a segment's share `t`, with its share of the whole edge.
pub fn snap_at(g: &Graph, e: u32, seg: u32, t: f64, dist: f64) -> Snap {
    let pts: Vec<[f64; 2]> = g.edge_points(e as usize).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
    let lens: Vec<f64> = pts.windows(2).map(|w| haversine(w[0], w[1])).collect();
    let total: f64 = lens.iter().sum::<f64>().max(1e-9);
    let before: f64 = lens[..seg as usize].iter().sum();
    let (a, b) = (pts[seg as usize], pts[seg as usize + 1]);
    let point = interpolate(a, b, t);
    Snap {
        edge: e,
        frac: (before + lens[seg as usize] * t) / total,
        point,
        seg,
        dist_m: dist as f32,
        original: None,
        dir: None,
    }
}

#[cfg(test)]
mod tests {
    use super::Item;

    #[test]
    fn item_ord_is_a_strict_total_order_with_nan_and_signed_zero() {
        let vals = [f64::NAN, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1.0, f64::INFINITY];
        let mut items: Vec<Item> = vals.iter().enumerate().map(|(i, &d)| Item { d, level: 0, idx: i as u32 }).collect();
        items.sort();
        for i in 0..items.len() {
            for j in i..items.len() {
                assert!(items[i] <= items[j]);
                assert!(items[j] >= items[i]);
                if i == j {
                    assert_eq!(items[i], items[j]);
                }
            }
        }
    }

    #[test]
    fn box_distance_handles_wrapping_and_wide_antimeridian_boxes() {
        use super::{LocalProjection, Snapper};
        use crate::cost::{Metric, Params};
        use crate::test_support::Network;

        let mut net = Network::new(&[[1_799_990_000, 0], [-1_799_990_000, 0]]);
        net.edge(0, 1);
        let g = net.build();
        let snapper = Snapper::new(&g);
        let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());

        let proj = LocalProjection::new(&snapper, [179.9995, 0.0], 500.0).unwrap();
        // Normal box just west of query.
        assert!(proj.box_distance(&[1_799_980_000, -1_000, 1_799_990_000, 1_000]) < 150.0);
        // Box on -180 side wrapped across the date line.
        assert!(proj.box_distance(&[-1_799_995_000, -1_000, -1_799_990_000, 1_000]) < 200.0);
        // Wide box (>180 deg) never prunes in longitude.
        assert_eq!(proj.box_distance(&[-1_799_990_000, 0, 1_799_990_000, 0]), 0.0);
        // Shared visit_within / snap_filtered agrees on the wrapped edge.
        let near = snapper.within_radius(&g, &m, [179.9995, 0.0], 500.0);
        assert_eq!(near, vec![0]);
    }

    #[test]
    fn within_polygon_prunes_diagonal_quadrants_charges_work_and_enforces_caps() {
        use super::{AvoidPolygonStop, LocalPolygon, Snapper};
        use crate::cost::{Metric, Params};
        use crate::search::{SearchControl, SearchStopped, WorkBudget};
        use crate::test_support::Network;
        use std::sync::Arc;

        // Build a 20x20 street grid spanning (0.0, 0.0) .. (0.019, 0.019) (~2.1 km x 2.1 km, 760 edges),
        // emitting edges in 4x4 spatial tiles (mirroring real Hilbert-ordered graphs so R-tree
        // leaf boxes represent compact local patches rather than full-width stripes).
        let mut nodes = Vec::new();
        for y in 0..20 {
            for x in 0..20 {
                nodes.push([x * 10_000, y * 10_000]);
            }
        }
        let mut net = Network::new(&nodes);
        for ty in 0..5 {
            for tx in 0..5 {
                for y in ty * 4..(ty + 1) * 4 {
                    for x in tx * 4..(tx + 1) * 4 {
                        if x + 1 < 20 {
                            net.edge(y * 20 + x, y * 20 + x + 1);
                        }
                        if y + 1 < 20 {
                            net.edge(y * 20 + x, (y + 1) * 20 + x);
                        }
                    }
                }
            }
        }
        let g = net.build();
        let snapper = Snapper::new(&g);
        let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());

        // 1. Hairline L-shaped polygon whose AABB covers the entire grid while
        //    staying strictly outside all grid edges: R-tree polygon-vs-box
        //    pruning skips every grid leaf (0 edges inspected) while still
        //    charging work for the tested tree nodes.
        let hairline_l = [
            [-0.0005, -0.0005],
            [0.0195, -0.0005],
            [0.0195, -0.0004],
            [-0.0004, -0.0004],
            [-0.0004, 0.0195],
            [-0.0005, 0.0195],
        ];
        let mut l_budget = 10_000usize;
        let ctrl_l = SearchControl {
            work: Arc::new(WorkBudget::new(100_000)),
            ..SearchControl::default()
        };
        let l_matched = snapper
            .within_polygon_budgeted(&g, &m, &hairline_l, Some(&ctrl_l), 50_000, &mut l_budget)
            .unwrap();
        assert!(l_matched.is_empty());
        assert_eq!(l_budget, 10_000, "exact R-tree box pruning should inspect 0 grid edges outside L");
        assert!(ctrl_l.work.used() > 0, "R-tree node checks must still charge work");

        // 2. Narrow diagonal corridor across the 20x20 grid: its coarse AABB
        //    covers all 760 edges, yet R-tree polygon-vs-box pruning skips
        //    off-diagonal quadrants while matching the exact brute-force set.
        let diag = [[0.0005, -0.0002], [0.0192, 0.0185], [0.0185, 0.0192], [-0.0002, 0.0005]];
        let poly = LocalPolygon::new(&diag).unwrap();
        let expected: Vec<u32> = (0..g.n_edges() as u32)
            .filter(|&e| poly.intersects_edge(&g, e) && (m.usable(e * 2) || m.usable(e * 2 + 1)))
            .collect();
        assert!(!expected.is_empty());
        let mut diag_budget = 10_000usize;
        let ctrl_d = SearchControl {
            work: Arc::new(WorkBudget::new(100_000)),
            ..SearchControl::default()
        };
        let diag_matched = snapper.within_polygon_budgeted(&g, &m, &diag, Some(&ctrl_d), 50_000, &mut diag_budget).unwrap();
        assert_eq!(diag_matched, expected, "R-tree pruning must match brute-force edges exactly");
        let inspected = 10_000 - diag_budget;
        assert!(
            inspected < g.n_edges() / 2,
            "diagonal corridor should prune >50% of coarse AABB (inspected {inspected} of {} edges)",
            g.n_edges()
        );
        assert!(ctrl_d.work.used() >= inspected);

        // 3. Tight WorkBudget aborts scan with AvoidPolygonStop::Stopped(Exhausted).
        let tight = SearchControl {
            work: Arc::new(WorkBudget::new(5)),
            ..SearchControl::default()
        };
        let mut b_tight = 10_000usize;
        assert_eq!(
            snapper.within_polygon_budgeted(&g, &m, &diag, Some(&tight), 50_000, &mut b_tight),
            Err(AvoidPolygonStop::Stopped(SearchStopped::Exhausted))
        );

        // 4. Inspected-edge cap vs matched-edge cap return distinct errors.
        let mut inspected_cap = 8usize;
        assert_eq!(
            snapper.within_polygon_budgeted(&g, &m, &diag, None, 50_000, &mut inspected_cap),
            Err(AvoidPolygonStop::InspectedCap)
        );
        assert_eq!(inspected_cap, 0);

        let mut plenty_inspected = 10_000usize;
        assert_eq!(
            snapper.within_polygon_budgeted(&g, &m, &diag, None, 2, &mut plenty_inspected),
            Err(AvoidPolygonStop::MatchedCap)
        );
    }
}
