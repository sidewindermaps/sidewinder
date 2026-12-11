//! The area a traveller reaches in time, as polygons (/v1/isochrone).
//!
//! The input is runs of timed points along the streets the traveller can use
//! (`Tree::timed_streets`): each point's time is that of the traveller's own
//! route there, or a lower bound on it where the search couldn't settle it.
//! They go on a grid whose nodes keep the earliest time anything reaches them:
//!
//! - every square of nodes a street passes through gets the time of the
//!   street's points there, and so do the squares round them out to
//!   `Shape::tolerance`, so a street point in time is always inside its
//!   band's area, the simplified outline's too;
//! - a node within `Shape::buffer` of a street takes the time of the
//!   nearest street point, plus the walk from it at `Shape::speed`: blocks
//!   fill in where there's time to spare, the area's edge stays close to its
//!   streets, and ground nearer a street nobody reaches in time (one across
//!   a river or a highway, `beside`) stays out.
//!
//! Each band is contoured by marching squares through the nodes (diagonal
//! neighbours joined), so its rings are closed and never cross, and the bands
//! nest. Rows past either pole and columns across the antimeridian are left
//! out, so an area stops at 90 degrees and is cut at 180, each piece in
//! ordinary longitudes. Holes under `Shape::min_hole` are filled. The
//! outlines are then simplified together (Douglas-Peucker, within
//! `Shape::tolerance` of the grid's), every band's at once, each run of
//! outline shared by several bands simplified once, and any run that would
//! then cross another, or come within `NEAR` steps of one, kept as drawn, so
//! the bands still nest. That's checked where the points land on the 1e-5
//! degree lattice the answer comes on (`LATTICE`), so rounding can't undo it.
//! A band of more than `Shape::max_vertices` points is drawn again on cells
//! half as big again, tolerance and all.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// How the area is drawn: metres, seconds and square metres.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The grid's spacing.
    pub cell: f64,
    /// How far round a point it reaches, with time to spare.
    pub buffer: f64,
    /// How fast it reaches round a point, metres a second.
    pub speed: f64,
    /// How far a simplified outline may stray from the grid's, either way.
    pub tolerance: f64,
    /// Points in a band above which it's drawn again on bigger cells.
    pub max_vertices: usize,
    /// Holes smaller than this are filled.
    pub min_hole: f64,
}

/// [lng, lat] points, closed (the last is the first).
pub type Ring = Vec<[f64; 2]>;
/// An outer ring, anticlockwise, then its holes, clockwise: GeoJSON's order.
pub type Polygon = Vec<Ring>;

/// Metres in a degree of latitude, on the sphere `geo::haversine` uses.
const M_PER_DEG: f64 = 6_371_008.8 * std::f64::consts::PI / 180.0;

/// Coordinates come out on a lattice of 1e-5 degrees (about a metre), and
/// outlines are checked for crossings there, as they're served.
const LATTICE: f64 = 1e5;

/// Lattice steps within which another outline counts as touching: rounding
/// moves each point under 0.71 of one, so two outlines can only swap sides in
/// rounding where they came within 2.84 of each other.
const NEAR: f64 = 3.0;

/// The most grid nodes an area is drawn on: past this its cells grow.
const MAX_NODES: f64 = 4_000_000.0;

/// A point on the grid in doubled node units: node (i, j) at (2i, 2j), so
/// marching squares' edge midpoints are integers.
type Point = [i64; 2];
type Key = i64;

#[inline(always)]
fn key(p: Point) -> Key {
    (p[0] << 32) | p[1]
}

#[inline(always)]
fn unkey(k: Key) -> Point {
    [k >> 32, k & 0xffff_ffff]
}

/// Fast non-cryptographic hasher for internal integer keys in contouring.
#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;

/// Open-addressed map from nonnegative `Key` to `Key`, supporting in-place
/// visited marking during ring tracing (no separate `HashSet`).
struct KeyMap {
    slots: Vec<(Key, Key)>,
    mask: usize,
    len: usize,
}

const EMPTY_KEY: Key = -1;

impl KeyMap {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            mask: 0,
            len: 0,
        }
    }

    fn with_capacity(n: usize) -> Self {
        if n == 0 {
            return Self::new();
        }
        let cap = (n * 2).next_power_of_two().max(256);
        Self {
            slots: vec![(EMPTY_KEY, EMPTY_KEY); cap],
            mask: cap - 1,
            len: 0,
        }
    }

    #[inline(always)]
    fn hash(k: Key) -> usize {
        let mut h = (k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= h >> 32;
        h as usize
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_cap = if self.slots.is_empty() { 256 } else { self.slots.len() * 2 };
        let new_mask = new_cap - 1;
        let mut new_slots = vec![(EMPTY_KEY, EMPTY_KEY); new_cap];
        for &(k, v) in &self.slots {
            if k != EMPTY_KEY {
                let mut idx = Self::hash(k) & new_mask;
                while new_slots[idx].0 != EMPTY_KEY {
                    idx = (idx + 1) & new_mask;
                }
                new_slots[idx] = (k, v);
            }
        }
        self.slots = new_slots;
        self.mask = new_mask;
    }

    #[inline(always)]
    fn insert(&mut self, k: Key, v: Key) {
        debug_assert!(k != EMPTY_KEY && v != EMPTY_KEY);
        if (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mut idx = Self::hash(k) & self.mask;
        loop {
            let slot = &mut self.slots[idx];
            if slot.0 == EMPTY_KEY {
                *slot = (k, v);
                self.len += 1;
                return;
            }
            if slot.0 == k {
                slot.1 = v;
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    #[inline(always)]
    fn take(&mut self, k: Key) -> Option<Key> {
        if self.slots.is_empty() {
            return None;
        }
        let mut idx = Self::hash(k) & self.mask;
        loop {
            let slot = &mut self.slots[idx];
            if slot.0 == k {
                let v = slot.1;
                if v == EMPTY_KEY {
                    return None;
                }
                slot.1 = EMPTY_KEY;
                return Some(v);
            }
            if slot.0 == EMPTY_KEY {
                return None;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn keys(&self) -> Vec<Key> {
        let mut out = Vec::with_capacity(self.len);
        for &(k, _) in &self.slots {
            if k != EMPTY_KEY {
                out.push(k);
            }
        }
        out
    }
}

/// Marching squares directed half-edges per 4-bit corner mask (diagonal
/// neighbours joined). Each pair `(start_edge, end_edge)` indexes the
/// square's edges anticlockwise: 0 bottom, 1 right, 2 top, 3 left.
const MS_EDGES: [&[(u8, u8)]; 16] = [
    &[],               // 0000
    &[(0, 3)],         // 0001
    &[(1, 0)],         // 0010
    &[(1, 3)],         // 0011
    &[(2, 1)],         // 0100
    &[(0, 1), (2, 3)], // 0101 (saddle, diagonal joined)
    &[(2, 0)],         // 0110
    &[(2, 3)],         // 0111
    &[(3, 2)],         // 1000
    &[(0, 2)],         // 1001
    &[(1, 2), (3, 0)], // 1010 (saddle, diagonal joined)
    &[(1, 2)],         // 1011
    &[(3, 1)],         // 1100
    &[(0, 1)],         // 1101
    &[(3, 0)],         // 1110
    &[],               // 1111
];

/// Each band's area (a MultiPolygon's polygons, largest first), from timed
/// points: `points[run]` for each run are consecutive points along a street
/// (a run of one is a lone point). Times are seconds; a point counts for
/// every band at or above its time. `beside` are points on streets nobody
/// reaches in time.
pub fn areas(points: &[([f64; 2], f32)], runs: &[Range<usize>], beside: &[[f64; 2]], bands: &[f32], shape: &Shape) -> Vec<Vec<Polygon>> {
    areas_until(points, runs, beside, bands, shape, &|| false)
}

/// Reusable grid buffers kept across `scale` retries in `areas_until`, so a
/// redraw on larger cells avoids re-faulting multi-megabyte temporary vectors.
#[derive(Default)]
struct GridScratch {
    time: Vec<f32>,
    time_atomic: Vec<AtomicU32>,
    reach_atomic: Vec<AtomicU64>,
    tmp: Vec<f32>,
    counts: Vec<u32>,
    /// CSR cell offsets (`wh + 1` entries) into `binned`.
    cell_offsets: Vec<u32>,
    /// Current write cursor per cell during single-threaded scatter.
    write_pos: Vec<u32>,
    /// Bit-packed per-row masks (`h * w.div_ceil(64)` words, LSB-first).
    has_reach_bits: Vec<u64>,
    near_reach_bits: Vec<u64>,
    active_bits: Vec<u64>,
    need_bits: Vec<u64>,
    h_bits: Vec<u64>,
    occ_bits: Vec<u64>,
    /// Scratch for exact Manhattan distance transform.
    h_buf: Vec<u8>,
    occ_l1: Vec<u8>,
    /// Staged projected points `(gx, gy, t, cidx)` surviving `need_bits`.
    staged: Vec<(f64, f64, f32, u32)>,
    /// Points grouped contiguously by cell index.
    binned: Vec<(f64, f64, f32)>,
}

/// Precomputed bounding box and properties of the input runs, computed once
/// across all scale retries.
struct Bounds {
    first: [f64; 2],
    lo: [f64; 2],
    hi: [f64; 2],
    cos: f64,
    has_nan: bool,
}

impl Bounds {
    fn compute(points: &[([f64; 2], f32)], runs: &[Range<usize>], longest: f32, stop: &dyn Fn() -> bool) -> Option<Bounds> {
        let mut first: Option<[f64; 2]> = None;
        let mut lo = [0.0f64; 2];
        let mut hi = [0.0f64; 2];
        let mut has_nan = false;
        let mut include = |p: [f64; 2]| match first {
            None => {
                first = Some(p);
                lo = p;
                hi = p;
            }
            Some(f) => {
                let q = [f[0] + crate::geo::longitude_delta(f[0], p[0]), p[1]];
                lo = [lo[0].min(q[0]), lo[1].min(q[1])];
                hi = [hi[0].max(q[0]), hi[1].max(q[1])];
            }
        };
        let mut step_count = 0usize;
        for run in runs {
            if run.is_empty() {
                continue;
            }
            let slice = &points[run.clone()];
            if slice.len() == 1 {
                step_count += 1;
                if step_count.is_multiple_of(4096) && stop() {
                    return None;
                }
                let (p, t) = slice[0];
                if t.is_nan() {
                    has_nan = true;
                } else if t <= longest {
                    include(p);
                }
                continue;
            }
            for k in 0..slice.len() {
                step_count += 1;
                if step_count.is_multiple_of(4096) && stop() {
                    return None;
                }
                let (p, t) = slice[k];
                if t.is_nan() {
                    has_nan = true;
                }
                // A point counts if it or an adjacent point in its run is in time.
                let used = t <= longest || (k > 0 && slice[k - 1].1 <= longest) || (k + 1 < slice.len() && slice[k + 1].1 <= longest);
                if used {
                    include(p);
                }
            }
        }
        let first = first?;
        let cos = ((lo[1] + hi[1]) / 2.0).to_radians().cos().max(0.01);
        Some(Bounds { first, lo, hi, cos, has_nan })
    }
}

/// `areas`, given up (each band empty) once `stop` says so: it's asked
/// between grids and between their pieces.
pub fn areas_until(
    points: &[([f64; 2], f32)],
    runs: &[Range<usize>],
    beside: &[[f64; 2]],
    bands: &[f32],
    shape: &Shape,
    stop: &dyn Fn() -> bool,
) -> Vec<Vec<Polygon>> {
    areas_impl(points, runs, beside, bands, shape, 1, stop, None)
}

/// `areas_until`, optionally splitting independent grid-row work across up to
/// `threads` worker threads (`1` runs wholly on the calling thread). Produces
/// bit-for-bit identical polygons for any `threads >= 1`.
pub fn areas_until_parallel(
    points: &[([f64; 2], f32)],
    runs: &[Range<usize>],
    beside: &[[f64; 2]],
    bands: &[f32],
    shape: &Shape,
    threads: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Vec<Vec<Polygon>> {
    areas_impl(points, runs, beside, bands, shape, threads.max(1), &|| stop(), Some(stop))
}

#[allow(clippy::too_many_arguments)]
fn areas_impl(
    points: &[([f64; 2], f32)],
    runs: &[Range<usize>],
    beside: &[[f64; 2]],
    bands: &[f32],
    shape: &Shape,
    threads: usize,
    stop: &dyn Fn() -> bool,
    sync_stop: Option<&(dyn Fn() -> bool + Sync)>,
) -> Vec<Vec<Polygon>> {
    let mut times: Vec<f32> = bands.iter().copied().filter(|b| b.is_finite()).collect();
    times.sort_by(f32::total_cmp);
    times.dedup();
    if times.is_empty() {
        return vec![Vec::new(); bands.len()];
    }
    let shortest = times[0];
    let longest = times.last().copied().unwrap_or(0.0);
    let Some(bounds) = Bounds::compute(points, runs, longest, stop) else {
        return vec![Vec::new(); bands.len()];
    };
    let mut scratch = GridScratch::default();
    let mut found: Vec<Vec<Polygon>> = vec![Vec::new(); times.len()];
    let scales = [1.0, 1.5, 2.25, 3.375, 5.0625];
    for (si, &scale) in scales.iter().enumerate() {
        found = vec![Vec::new(); times.len()];
        if stop() {
            return vec![Vec::new(); bands.len()];
        }
        let Some(grid) = Grid::build(
            points,
            runs,
            beside,
            &bounds,
            shortest,
            longest,
            shape,
            scale,
            threads,
            &mut scratch,
            stop,
            sync_stop,
        ) else {
            break;
        };
        let can_retry = si + 1 < scales.len();
        let mut exceeded = false;
        for view in &grid.views {
            if stop() {
                return vec![Vec::new(); bands.len()];
            }
            let Some(view_polys) = grid.view_areas(view, &times, can_retry.then_some(shape.max_vertices), threads, stop, sync_stop) else {
                exceeded = true;
                break;
            };
            if stop() {
                return vec![Vec::new(); bands.len()];
            }
            for (k, polygons) in view_polys.into_iter().enumerate() {
                found[k].extend(polygons);
            }
        }
        scratch.time = grid.time;
        if exceeded {
            continue;
        }
        let most = found.iter().map(|b| b.iter().flatten().map(Vec::len).sum::<usize>()).max().unwrap_or(0);
        if most <= shape.max_vertices {
            break;
        }
    }
    for polygons in &mut found {
        polygons.sort_by(|a, b| ring_area(&b[0]).total_cmp(&ring_area(&a[0])));
    }
    bands
        .iter()
        .map(|b| times.iter().position(|t| t == b).map_or_else(Vec::new, |i| found[i].clone()))
        .collect()
}

fn ring_area(ring: &Ring) -> f64 {
    ring.windows(2).map(|w| w[0][0] * w[1][1] - w[1][0] * w[0][1]).sum::<f64>().abs()
}

/// The buffer in cells (`Grid::nearest`), squared as it's tested, the
/// square of nodes round a point it can reach, and of each row of it, how
/// many columns either side of the point's: wherever the point is in its
/// cell, and wider than rounding could make a node pass the test.
struct Reach {
    r2_f32: f32,
    n: i64,
    columns: Vec<i64>,
}
impl Reach {
    fn new(r: f64) -> Reach {
        let n = r.ceil() as i64 + 1;
        // A node `rows` rows from the point's cell is at least `rows - 0.5`
        // cells across rows from it, and its column `cols` from the point's
        // more than `cols - 0.5` along.
        let reach = r * r * (1.0 + 1e-5) + 1e-9;
        let columns = (0..=n)
            .map(|rows| {
                let across = (rows as f64 - 0.5).max(0.0);
                ((reach - across * across).max(0.0).sqrt() + 0.5).floor().min(n as f64) as i64
            })
            .collect();
        Reach {
            r2_f32: (r * r) as f32,
            n,
            columns,
        }
    }
}

/// The points `Grid::nearest` takes, streets' and those beside them (no
/// time), without most repeats: a point at the same place as another, no
/// earlier, can't change a node's nearest, and a junction ends every stretch
/// from it, so it's in several runs, and beside too. The nearest of a node
/// is the least (distance, time) of the points in reach, whatever order they
/// come in; with a NaN time it isn't, so then all of them, as they came.
#[cfg(test)]
fn splats(points: &[([f64; 2], f32)], runs: &[Range<usize>], beside: &[[f64; 2]]) -> Vec<([f64; 2], f32)> {
    let all = || runs.iter().flat_map(|run| points[run.clone()].iter().copied());
    if all().any(|(_, t)| t.is_nan()) {
        return all().chain(beside.iter().map(|&p| (p, f32::INFINITY))).collect();
    }
    // A run's inner points are each its own: only its ends and the points
    // beside (each stretch's ends among them) are looked for twice.
    let mut out: Vec<([f64; 2], f32)> = runs
        .iter()
        .filter(|run| run.len() > 2)
        .flat_map(|run| points[run.start + 1..run.end - 1].iter().copied())
        .collect();
    let ends = out.len();
    out.extend(runs.iter().filter(|run| !run.is_empty()).flat_map(|run| {
        let last = (run.len() > 1).then(|| points[run.end - 1]);
        std::iter::once(points[run.start]).chain(last)
    }));
    out.extend(beside.iter().map(|&p| (p, f32::INFINITY)));
    let place = |p: [f64; 2]| (p[0].to_bits(), p[1].to_bits());
    let shared = &mut out[ends..];
    shared.sort_unstable_by(|a, b| place(a.0).cmp(&place(b.0)).then(a.1.total_cmp(&b.1)));
    let mut kept = ends;
    for k in ends..out.len() {
        if kept == ends || place(out[k].0) != place(out[kept - 1].0) {
            out[kept] = out[k];
            kept += 1;
        }
    }
    out.truncate(kept);
    out
}

/// 1D sliding-window minimum: `dst[i] = min_{x in [i-(m+1)..=i+m]} src[x]`,
/// clamped to `0..src.len()`. Runs in O(len) for any `m >= 0`, with a
/// vectorizable fast path for `m == 1`.
fn min_window_1d(src: &[f32], dst: &mut [f32], m: usize, deque: &mut VecDeque<(usize, f32)>) {
    let len = src.len();
    if len == 0 {
        return;
    }
    if m == 1 {
        if len == 1 {
            dst[0] = src[0];
            return;
        }
        if len == 2 {
            let v = src[0].min(src[1]);
            dst[0] = v;
            dst[1] = v;
            return;
        }
        dst[0] = src[0].min(src[1]);
        dst[1] = src[0].min(src[1]).min(src[2]);
        for i in 2..len - 1 {
            dst[i] = src[i - 2].min(src[i - 1]).min(src[i].min(src[i + 1]));
        }
        dst[len - 1] = src[len - 3].min(src[len - 2]).min(src[len - 1]);
        return;
    }
    deque.clear();
    let preload = m.min(len);
    for (x, &v) in src.iter().enumerate().take(preload) {
        while deque.back().is_some_and(|&(_, bv)| bv >= v) {
            deque.pop_back();
        }
        deque.push_back((x, v));
    }
    for (i, slot) in dst.iter_mut().enumerate().take(len) {
        let enter = i + m;
        if enter < len {
            let v = src[enter];
            while deque.back().is_some_and(|&(_, bv)| bv >= v) {
                deque.pop_back();
            }
            deque.push_back((enter, v));
        }
        let min_idx = i.saturating_sub(m + 1);
        while deque.front().is_some_and(|&(idx, _)| idx < min_idx) {
            deque.pop_front();
        }
        *slot = deque.front().map_or(f32::INFINITY, |&(_, v)| v);
    }
}

/// 2D separable vertical sliding-window minimum on `h` rows of width `w`:
/// `dst[j*w + i] = min_{y in [j-(m+1)..=j+m]} src[y*w + i]`.
fn min_window_vertical(src: &[f32], dst: &mut [f32], w: usize, h: usize, m: usize) {
    if w == 0 || h == 0 {
        return;
    }
    if m == 1 {
        if h == 1 {
            dst[..w].copy_from_slice(&src[..w]);
            return;
        }
        if h == 2 {
            let (r0, r1) = (&src[..w], &src[w..2 * w]);
            for i in 0..w {
                let v = r0[i].min(r1[i]);
                dst[i] = v;
                dst[w + i] = v;
            }
            return;
        }
        {
            let (r0, r1, r2) = (&src[..w], &src[w..2 * w], &src[2 * w..3 * w]);
            let (d0, d1) = dst.split_at_mut(w);
            let d1 = &mut d1[..w];
            for i in 0..w {
                let a = r0[i].min(r1[i]);
                d0[i] = a;
                d1[i] = a.min(r2[i]);
            }
        }
        for j in 2..h - 1 {
            let r0 = &src[(j - 2) * w..(j - 1) * w];
            let r1 = &src[(j - 1) * w..j * w];
            let r2 = &src[j * w..(j + 1) * w];
            let r3 = &src[(j + 1) * w..(j + 2) * w];
            let out = &mut dst[j * w..(j + 1) * w];
            for i in 0..w {
                out[i] = r0[i].min(r1[i]).min(r2[i].min(r3[i]));
            }
        }
        {
            let r0 = &src[(h - 3) * w..(h - 2) * w];
            let r1 = &src[(h - 2) * w..(h - 1) * w];
            let r2 = &src[(h - 1) * w..h * w];
            let out = &mut dst[(h - 1) * w..h * w];
            for i in 0..w {
                out[i] = r0[i].min(r1[i]).min(r2[i]);
            }
        }
        return;
    }
    for j in 0..h {
        let y0 = j.saturating_sub(m + 1);
        let y1 = (j + m).min(h - 1);
        let out = &mut dst[j * w..(j + 1) * w];
        out.copy_from_slice(&src[y0 * w..(y0 + 1) * w]);
        for y in (y0 + 1)..=y1 {
            let row = &src[y * w..(y + 1) * w];
            for i in 0..w {
                out[i] = out[i].min(row[i]);
            }
        }
    }
}

/// Horizontal 1-bit-per-cell dilation of one bit-packed row by radius `r` (`1 <= r <= 32`).
#[inline]
fn dilate_row_bits_le32(src: &[u64], dst: &mut [u64], r: u32, tail_mask: u64) {
    let words = src.len();
    for k in 0..words {
        let cur = src[k];
        let prev = if k > 0 { src[k - 1] } else { 0 };
        let next = if k + 1 < words { src[k + 1] } else { 0 };
        let mut x: u128 = u128::from(prev >> 32) | (u128::from(cur) << 32) | (u128::from(next & 0xFFFF_FFFF) << 96);
        let mut rem = r;
        let mut step = 1u32;
        while rem > 0 {
            let s = step.min(rem);
            x |= (x << s) | (x >> s);
            rem -= s;
            step <<= 1;
        }
        dst[k] = (x >> 32) as u64;
    }
    if let Some(last) = dst.last_mut() {
        *last &= tail_mask;
    }
}

/// 2-pass bit-packed Chebyshev dilation of a 1-bit-per-cell mask `src` by
/// radius `n` into `dst`, using `h_bits` as scratch (`h * words` `u64`s).
fn dilate_chebyshev_bits(src: &[u64], dst: &mut [u64], h_bits: &mut [u64], w: usize, h: usize, n: usize) {
    let words = w.div_ceil(64);
    if words == 0 || h == 0 {
        return;
    }
    let tail_mask = if w.is_multiple_of(64) { u64::MAX } else { (1u64 << (w % 64)) - 1 };
    if n == 0 {
        dst[..h * words].copy_from_slice(&src[..h * words]);
        return;
    }
    // Horizontal pass: 128-bit exponential doubling handles `n <= 32` in
    // O(log n) word ops; larger `n` decomposes into repeated passes of `<= 32`.
    if n <= 32 {
        let r = n as u32;
        for j in 0..h {
            let off = j * words;
            dilate_row_bits_le32(&src[off..off + words], &mut h_bits[off..off + words], r, tail_mask);
        }
    } else {
        let mut row_a = vec![0u64; words];
        let mut row_b = vec![0u64; words];
        for j in 0..h {
            let off = j * words;
            row_a.copy_from_slice(&src[off..off + words]);
            let mut rem = n;
            while rem > 0 {
                let r = rem.min(32) as u32;
                dilate_row_bits_le32(&row_a, &mut row_b, r, tail_mask);
                std::mem::swap(&mut row_a, &mut row_b);
                rem -= r as usize;
            }
            h_bits[off..off + words].copy_from_slice(&row_a);
        }
    }
    // Vertical pass: OR `2*n + 1` rows of `words` u64s (auto-vectorizes to SIMD OR).
    for j in 0..h {
        let y0 = j.saturating_sub(n);
        let y1 = (j + n).min(h - 1);
        let out = &mut dst[j * words..(j + 1) * words];
        out.copy_from_slice(&h_bits[y0 * words..(y0 + 1) * words]);
        for y in (y0 + 1)..=y1 {
            let row = &h_bits[y * words..(y + 1) * words];
            for k in 0..words {
                out[k] |= row[k];
            }
        }
    }
}

/// Horizontal L1 distance for one bit-packed row (`occ_row`), writing distances
/// capped at `inf` into `hrow` (length `w`).
fn manhattan_row(occ_row: &[u64], hrow: &mut [u8], w: usize, inf: u8) {
    let words = occ_row.len();
    let mut d = inf;
    for (k, &bits) in occ_row.iter().enumerate() {
        let i0 = k * 64;
        let i1 = (i0 + 64).min(w);
        if bits == 0 {
            if d == inf {
                hrow[i0..i1].fill(inf);
            } else {
                for slot in &mut hrow[i0..i1] {
                    d = d.saturating_add(1).min(inf);
                    *slot = d;
                }
            }
        } else if bits == u64::MAX {
            hrow[i0..i1].fill(0);
            d = 0;
        } else {
            let mut b = bits;
            for slot in &mut hrow[i0..i1] {
                d = if b & 1 != 0 { 0 } else { d.saturating_add(1).min(inf) };
                *slot = d;
                b >>= 1;
            }
        }
    }
    d = inf;
    for k in (0..words).rev() {
        let bits = occ_row[k];
        let i0 = k * 64;
        let i1 = (i0 + 64).min(w);
        if bits == 0 {
            if d < inf {
                for slot in hrow[i0..i1].iter_mut().rev() {
                    d = d.saturating_add(1).min(inf);
                    if d < *slot {
                        *slot = d;
                    } else {
                        break;
                    }
                }
            }
        } else if bits == u64::MAX {
            d = 0;
        } else {
            for i in (i0..i1).rev() {
                d = if (bits >> (i - i0)) & 1 != 0 { 0 } else { d.saturating_add(1).min(inf) };
                if d < hrow[i] {
                    hrow[i] = d;
                }
            }
        }
    }
}

/// 2-pass exact Manhattan (L1) distance transform capped at `cap` (values
/// `> cap` saturate to `cap + 1`). Horizontal pass runs word-wide (parallel
/// across `threads` on large grids); vertical pass auto-vectorizes to SIMD
/// `min(h, prev + 1)`.
fn manhattan_dist(occ_bits: &[u64], out: &mut [u8], h_buf: &mut [u8], w: usize, h: usize, cap: u8, threads: usize) {
    let inf = cap.saturating_add(1);
    let words = w.div_ceil(64);
    if w == 0 || h == 0 {
        return;
    }
    if threads > 1 && w * h >= 200_000 && h >= threads * 4 {
        let chunk_rows = h.div_ceil(threads);
        std::thread::scope(|s| {
            let mut h_rest = &mut h_buf[..w * h];
            let mut j0 = 0;
            let mut tasks = Vec::with_capacity(threads);
            while !h_rest.is_empty() {
                let rows = chunk_rows.min(h - j0);
                let (head, tail) = h_rest.split_at_mut(rows * w);
                let occ_slice = &occ_bits[j0 * words..(j0 + rows) * words];
                tasks.push((occ_slice, head, rows));
                j0 += rows;
                h_rest = tail;
            }
            let mut iter = tasks.into_iter();
            let first = iter.next().unwrap();
            let handles: Vec<_> = iter
                .map(|(os, hb, rows)| {
                    s.spawn(move || {
                        for r in 0..rows {
                            manhattan_row(&os[r * words..(r + 1) * words], &mut hb[r * w..(r + 1) * w], w, inf);
                        }
                    })
                })
                .collect();
            for r in 0..first.2 {
                manhattan_row(&first.0[r * words..(r + 1) * words], &mut first.1[r * w..(r + 1) * w], w, inf);
            }
            for hnd in handles {
                if let Err(panic) = hnd.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        });
    } else {
        for j in 0..h {
            manhattan_row(&occ_bits[j * words..(j + 1) * words], &mut h_buf[j * w..(j + 1) * w], w, inf);
        }
    }
    // Vertical pass: `h_buf[i] <= inf` already, so `min(h_buf[i], prev[i].saturating_add(1))`
    // stays `<= inf` without a second clamp and auto-vectorizes cleanly.
    out[..w].copy_from_slice(&h_buf[..w]);
    for j in 1..h {
        let off = j * w;
        let hrow = &h_buf[off..off + w];
        let (prev_all, rest) = out.split_at_mut(off);
        let prev = &prev_all[off - w..off];
        let cur = &mut rest[..w];
        for i in 0..w {
            cur[i] = hrow[i].min(prev[i].saturating_add(1));
        }
    }
    for j in (0..h.saturating_sub(1)).rev() {
        let off = j * w;
        let (cur_all, next_all) = out.split_at_mut(off + w);
        let cur = &mut cur_all[off..off + w];
        let next = &next_all[..w];
        for i in 0..w {
            cur[i] = cur[i].min(next[i].saturating_add(1));
        }
    }
}

/// Columns drawn as one piece, and what to add to their longitudes.
struct View {
    cols: Range<usize>,
    shift: f64,
}

struct Grid {
    /// The south-west corner of cell (0, 0), and a cell's size, in degrees.
    origin: [f64; 2],
    dx: f64,
    dy: f64,
    w: usize,
    h: usize,
    /// Each node's earliest time.
    time: Vec<f32>,
    /// Rows between the poles.
    rows: Range<usize>,
    views: Vec<View>,
    /// The cell in metres, and the shape scaled to it.
    cell: f64,
    shape: Shape,
}

impl Grid {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        points: &[([f64; 2], f32)],
        runs: &[Range<usize>],
        splats: &[([f64; 2], f32)],
        longest: f32,
        shape: &Shape,
        scale: f64,
        stop: &dyn Fn() -> bool,
    ) -> Option<Grid> {
        let bounds = Bounds::compute(points, runs, longest, stop)?;
        let mut scratch = GridScratch::default();
        let mut grid = Self::allocate(&bounds, shape, scale, &mut scratch.time);
        let first = bounds.first;
        let (origin_lng, origin_lat, dx, dy) = (grid.origin[0], grid.origin[1], grid.dx, grid.dy);
        let at = |p: [f64; 2]| {
            let q = [first[0] + crate::geo::longitude_delta(first[0], p[0]), p[1]];
            [(q[0] - origin_lng) / dx, (q[1] - origin_lat) / dy]
        };
        let mut edge_covers = Vec::new();
        let m = (grid.shape.tolerance / grid.cell).ceil().max(0.0) as i64;
        let sq = |v: f64| (v - 0.5).floor() as i64;
        let (w, h) = (grid.w, grid.h);
        for run in runs {
            let slice = &points[run.clone()];
            for k in 0..slice.len() {
                let (p, t) = slice[k];
                let (q, u) = if k + 1 < slice.len() { slice[k + 1] } else { (p, t) };
                let tmin = t.min(u);
                if tmin <= longest {
                    let (a, b) = (at(p), at(q));
                    let (x0, x1) = (sq(a[0].min(b[0])), sq(a[0].max(b[0])));
                    let (y0, y1) = (sq(a[1].min(b[1])), sq(a[1].max(b[1])));
                    if x0 >= 0 && x1 < w as i64 && y0 >= 0 && y1 < h as i64 {
                        for y in y0..=y1 {
                            for x in x0..=x1 {
                                let slot = &mut grid.time[y as usize * w + x as usize];
                                *slot = slot.min(tmin);
                            }
                        }
                    } else {
                        edge_covers.push((x0 - m, x1 + 1 + m, y0 - m, y1 + 1 + m, tmin));
                    }
                }
            }
        }
        grid.finish_cover(&mut scratch.tmp, m as usize, &edge_covers);
        let mut nearest = vec![(f32::INFINITY, f32::INFINITY); grid.w * grid.h];
        let reach = Reach::new(grid.shape.buffer / grid.cell);
        for (i, &(p, t)) in splats.iter().enumerate() {
            if i % 4096 == 0 && stop() {
                return None;
            }
            grid.nearest(&mut nearest, at(p), t, &reach);
        }
        let walk = (grid.cell / grid.shape.speed) as f32;
        for (n, &(d2, t)) in grid.time.iter_mut().zip(&nearest) {
            if t <= longest {
                *n = n.min(t + d2.sqrt() * walk);
            }
        }
        Some(grid)
    }

    fn allocate(bounds: &Bounds, shape: &Shape, scale: f64, time_buf: &mut Vec<f32>) -> Grid {
        let (lo, hi, cos) = (bounds.lo, bounds.hi, bounds.cos);
        // Bound the grid: past MAX_NODES the cell grows, and the shape with it.
        let reach = shape.buffer + 3.0 * shape.cell;
        let span = [(hi[0] - lo[0]) * M_PER_DEG * cos + 2.0 * reach, (hi[1] - lo[1]) * M_PER_DEG + 2.0 * reach];
        let scale = scale * (span[0] * span[1] / (shape.cell * shape.cell * scale * scale) / MAX_NODES).sqrt().max(1.0);
        let shape = Shape {
            cell: shape.cell * scale,
            tolerance: shape.tolerance * scale,
            ..*shape
        };
        let cell = shape.cell;
        let dy = cell / M_PER_DEG;
        let dx = dy / cos;
        let pad = (shape.buffer / cell).ceil() + (shape.tolerance / cell).ceil() + 3.0;
        // Rows: 90 degrees on a cell's edge when the area comes near it, the rows past it left out.
        let (y0, y1) = (lo[1] - pad * dy, hi[1] + pad * dy);
        let (origin_lat, h, rows) = if y1 > 90.0 {
            let top = ((90.0 - y0) / dy).ceil() as usize;
            (90.0 - top as f64 * dy, top + 1, 0..top)
        } else if y0 < -90.0 {
            let h = ((y1 + 90.0) / dy).ceil() as usize + 2;
            (-90.0 - dy, h, 1..h)
        } else {
            let h = ((y1 - y0) / dy).ceil() as usize + 1;
            (y0, h, 0..h)
        };
        // Columns: the antimeridian on a cell's edge, each side its own piece.
        let (x0, x1) = (lo[0] - pad * dx, hi[0] + pad * dx);
        let meridian = if x1 > 180.0 {
            Some(180.0)
        } else if x0 < -180.0 {
            Some(-180.0)
        } else {
            None
        };
        let (origin_lng, w, views) = match meridian {
            Some(m) => {
                let west = ((m - x0) / dx).ceil() as usize;
                let w = west + ((x1 - m) / dx).ceil() as usize + 1;
                let (west_shift, east_shift) = if m > 0.0 { (0.0, -360.0) } else { (360.0, 0.0) };
                let views = vec![
                    View {
                        cols: 0..west,
                        shift: west_shift,
                    },
                    View {
                        cols: west..w,
                        shift: east_shift,
                    },
                ];
                (m - west as f64 * dx, w, views)
            }
            None => {
                let w = ((x1 - x0) / dx).ceil() as usize + 1;
                (x0, w, vec![View { cols: 0..w, shift: 0.0 }])
            }
        };
        let mut time = std::mem::take(time_buf);
        time.clear();
        time.resize(w * h, f32::INFINITY);
        Grid {
            origin: [origin_lng, origin_lat],
            dx,
            dy,
            w,
            h,
            time,
            rows,
            views,
            cell,
            shape,
        }
    }

    fn finish_cover(&mut self, tmp: &mut Vec<f32>, m: usize, edge_covers: &[(i64, i64, i64, i64, f32)]) {
        let (w, h) = (self.w, self.h);
        tmp.clear();
        tmp.resize(w * h, f32::INFINITY);
        let mut deque = VecDeque::new();
        for j in 0..h {
            min_window_1d(&self.time[j * w..(j + 1) * w], &mut tmp[j * w..(j + 1) * w], m, &mut deque);
        }
        min_window_vertical(tmp, &mut self.time, w, h, m);
        let (w_i64, h_i64) = (w as i64, h as i64);
        for &(i0, i1, j0, j1, t) in edge_covers {
            for j in j0.max(0)..=j1.min(h_i64 - 1) {
                let row = j as usize * w;
                for i in i0.max(0)..=i1.min(w_i64 - 1) {
                    let slot = &mut self.time[row + i as usize];
                    *slot = slot.min(t);
                }
            }
        }
    }

    /// Build the grid: fused single-pass coordinate projection + separable
    /// exact `cover`, followed by cell-bucketed, ring-pruned exact `nearest`
    /// (with Chebyshev reachability & occupied-ring skipping and optional
    /// row-parallel execution across idle workers).
    #[allow(clippy::too_many_arguments)]
    fn build(
        points: &[([f64; 2], f32)],
        runs: &[Range<usize>],
        beside: &[[f64; 2]],
        bounds: &Bounds,
        shortest: f32,
        longest: f32,
        shape: &Shape,
        scale: f64,
        threads: usize,
        scratch: &mut GridScratch,
        stop: &dyn Fn() -> bool,
        sync_stop: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Option<Grid> {
        let mut grid = Self::allocate(bounds, shape, scale, &mut scratch.time);
        let first = bounds.first;
        let (origin_lng, origin_lat, dx, dy) = (grid.origin[0], grid.origin[1], grid.dx, grid.dy);
        let at = |p: [f64; 2]| {
            let q = [first[0] + crate::geo::longitude_delta(first[0], p[0]), p[1]];
            [(q[0] - origin_lng) / dx, (q[1] - origin_lat) / dy]
        };

        let (w, h) = (grid.w, grid.h);
        let (w_i64, h_i64) = (w as i64, h as i64);
        let wh = w * h;
        let m = (grid.shape.tolerance / grid.cell).ceil().max(0.0) as i64;
        let sq = |v: f64| (v - 0.5).floor() as i64;
        let r = grid.shape.buffer / grid.cell;

        if bounds.has_nan || r <= 0.0 {
            let mut edge_covers: Vec<(i64, i64, i64, i64, f32)> = Vec::new();
            let mut count = 0usize;
            for run in runs {
                let slice = &points[run.clone()];
                for k in 0..slice.len() {
                    count += 1;
                    if count.is_multiple_of(4096) && stop() {
                        return None;
                    }
                    let (p, t) = slice[k];
                    let (q, u) = if k + 1 < slice.len() { slice[k + 1] } else { (p, t) };
                    let tmin = t.min(u);
                    if tmin <= longest {
                        let (a, b) = (at(p), at(q));
                        let (x0, x1) = (sq(a[0].min(b[0])), sq(a[0].max(b[0])));
                        let (y0, y1) = (sq(a[1].min(b[1])), sq(a[1].max(b[1])));
                        if x0 >= 0 && x1 < w_i64 && y0 >= 0 && y1 < h_i64 {
                            for y in y0..=y1 {
                                let row = y as usize * w;
                                for x in x0..=x1 {
                                    let slot = &mut grid.time[row + x as usize];
                                    *slot = slot.min(tmin);
                                }
                            }
                        } else {
                            edge_covers.push((x0 - m, x1 + 1 + m, y0 - m, y1 + 1 + m, tmin));
                        }
                    }
                }
            }
            grid.finish_cover(&mut scratch.tmp, m as usize, &edge_covers);
            if r > 0.0 {
                let mut nearest = vec![(f32::INFINITY, f32::INFINITY); wh];
                let reach = Reach::new(r);
                let mut idx = 0usize;
                for run in runs {
                    for &(p, t) in &points[run.clone()] {
                        if idx.is_multiple_of(4096) && stop() {
                            return None;
                        }
                        idx += 1;
                        grid.nearest(&mut nearest, at(p), t, &reach);
                    }
                }
                for &p in beside {
                    if idx.is_multiple_of(4096) && stop() {
                        return None;
                    }
                    idx += 1;
                    grid.nearest(&mut nearest, at(p), f32::INFINITY, &reach);
                }
                let walk = (grid.cell / grid.shape.speed) as f32;
                for (n, &(d2, t)) in grid.time.iter_mut().zip(&nearest) {
                    if t <= longest {
                        *n = n.min(t + d2.sqrt() * walk);
                    }
                }
            }
            return Some(grid);
        }

        // Pass 1: project `runs` ONLY (skipping `beside` and writing zero bytes
        // to `staged`), stamping `cover` core rectangles and setting the compact
        // 1-bit/cell `has_reach_bits` mask.
        let r2_f32 = (r * r) as f32;
        let n_i64 = r.ceil() as i64 + 1;
        let n = n_i64 as usize;
        let words = w.div_ceil(64);
        let bit_len = h * words;

        scratch.has_reach_bits.clear();
        scratch.has_reach_bits.resize(bit_len, 0);
        let mut outside_reach: Vec<([f64; 2], f32)> = Vec::new();
        let mut edge_covers: Vec<(i64, i64, i64, i64, f32)> = Vec::new();
        let mut checked = 0usize;

        if let Some(s_stop) = sync_stop
            && threads > 1
            && points.len() >= 65_536
            && runs.len() >= threads * 4
        {
            struct Pass1Out {
                outside_reach: Vec<([f64; 2], f32)>,
                edge_covers: Vec<(i64, i64, i64, i64, f32)>,
            }
            #[inline(always)]
            fn atomic_min_f32(slot: &AtomicU32, val: f32) {
                let mut cur = slot.load(Ordering::Relaxed);
                while val < f32::from_bits(cur) {
                    match slot.compare_exchange_weak(cur, val.to_bits(), Ordering::Relaxed, Ordering::Relaxed) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
            }
            let inf_bits = f32::INFINITY.to_bits();
            if scratch.time_atomic.len() < wh {
                scratch.time_atomic.resize_with(wh, || AtomicU32::new(inf_bits));
            }
            for slot in &mut scratch.time_atomic[..wh] {
                *slot.get_mut() = inf_bits;
            }
            if scratch.reach_atomic.len() < bit_len {
                scratch.reach_atomic.resize_with(bit_len, || AtomicU64::new(0));
            }
            for slot in &mut scratch.reach_atomic[..bit_len] {
                *slot.get_mut() = 0;
            }
            let time_atomic = &scratch.time_atomic[..wh];
            let reach_atomic = &scratch.reach_atomic[..bit_len];
            let run_chunk = runs.len().div_ceil(threads).max(1);
            let p1_worker = |r_slice: &[Range<usize>]| -> Option<Pass1Out> {
                let mut local_out = Vec::new();
                let mut local_edge = Vec::new();
                let mut cnt = 0usize;
                for run in r_slice {
                    if run.is_empty() {
                        continue;
                    }
                    let slice = &points[run.clone()];
                    let (p0, t0) = slice[0];
                    let mut a = at(p0);
                    let mut ta = t0;
                    if ta <= longest {
                        let (ci, cj) = (a[0].floor() as i64, a[1].floor() as i64);
                        if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                            let wi = cj as usize * words + (ci as usize >> 6);
                            let bit = 1u64 << (ci as usize & 63);
                            if reach_atomic[wi].load(Ordering::Relaxed) & bit == 0 {
                                reach_atomic[wi].fetch_or(bit, Ordering::Relaxed);
                            }
                        } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                            local_out.push((a, ta));
                        }
                    }
                    if slice.len() == 1 {
                        if ta <= longest {
                            let (x, y) = (sq(a[0]), sq(a[1]));
                            if x >= 0 && x < w_i64 && y >= 0 && y < h_i64 {
                                atomic_min_f32(&time_atomic[y as usize * w + x as usize], ta);
                            } else {
                                local_edge.push((x - m, x + 1 + m, y - m, y + 1 + m, ta));
                            }
                        }
                        continue;
                    }
                    for &(q, tb) in &slice[1..] {
                        cnt += 1;
                        if cnt.is_multiple_of(8192) && s_stop() {
                            return None;
                        }
                        let b = at(q);
                        if tb <= longest {
                            let (ci, cj) = (b[0].floor() as i64, b[1].floor() as i64);
                            if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                                let wi = cj as usize * words + (ci as usize >> 6);
                                let bit = 1u64 << (ci as usize & 63);
                                if reach_atomic[wi].load(Ordering::Relaxed) & bit == 0 {
                                    reach_atomic[wi].fetch_or(bit, Ordering::Relaxed);
                                }
                            } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                                local_out.push((b, tb));
                            }
                        }
                        let tmin = ta.min(tb);
                        if tmin <= longest {
                            let (x0, x1) = (sq(a[0].min(b[0])), sq(a[0].max(b[0])));
                            let (y0, y1) = (sq(a[1].min(b[1])), sq(a[1].max(b[1])));
                            if x0 >= 0 && x1 < w_i64 && y0 >= 0 && y1 < h_i64 {
                                for y in y0..=y1 {
                                    let row = y as usize * w;
                                    for x in x0..=x1 {
                                        atomic_min_f32(&time_atomic[row + x as usize], tmin);
                                    }
                                }
                            } else {
                                local_edge.push((x0 - m, x1 + 1 + m, y0 - m, y1 + 1 + m, tmin));
                            }
                        }
                        a = b;
                        ta = tb;
                    }
                    if ta <= longest {
                        let (x, y) = (sq(a[0]), sq(a[1]));
                        if x >= 0 && x < w_i64 && y >= 0 && y < h_i64 {
                            atomic_min_f32(&time_atomic[y as usize * w + x as usize], ta);
                        } else {
                            local_edge.push((x - m, x + 1 + m, y - m, y + 1 + m, ta));
                        }
                    }
                }
                Some(Pass1Out {
                    outside_reach: local_out,
                    edge_covers: local_edge,
                })
            };
            let p1_res = std::thread::scope(|s| {
                let mut slices = Vec::with_capacity(threads);
                for t in 0..threads {
                    let r0 = (t * run_chunk).min(runs.len());
                    let r1 = ((t + 1) * run_chunk).min(runs.len());
                    slices.push(&runs[r0..r1]);
                }
                let mut iter = slices.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter.map(|rs| s.spawn(move || p1_worker(rs))).collect();
                let mut out = Vec::with_capacity(threads);
                out.push(p1_worker(first));
                for hnd in handles {
                    match hnd.join() {
                        Ok(r) => out.push(r),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                out
            });
            for res in p1_res {
                let part = res?;
                outside_reach.extend(part.outside_reach);
                edge_covers.extend(part.edge_covers);
            }
            for (dst, slot) in grid.time.iter_mut().zip(&mut scratch.time_atomic[..wh]) {
                *dst = f32::from_bits(*slot.get_mut());
            }
            for (dst, slot) in scratch.has_reach_bits.iter_mut().zip(&mut scratch.reach_atomic[..bit_len]) {
                *dst = *slot.get_mut();
            }
        } else {
            for run in runs {
                if run.is_empty() {
                    continue;
                }
                let slice = &points[run.clone()];
                let (p0, t0) = slice[0];
                let mut a = at(p0);
                let mut ta = t0;
                if ta <= longest {
                    let (ci, cj) = (a[0].floor() as i64, a[1].floor() as i64);
                    if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                        let wi = cj as usize * words + (ci as usize >> 6);
                        scratch.has_reach_bits[wi] |= 1u64 << (ci as usize & 63);
                    } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                        outside_reach.push((a, ta));
                    }
                }
                if slice.len() == 1 {
                    if ta <= longest {
                        let (x, y) = (sq(a[0]), sq(a[1]));
                        if x >= 0 && x < w_i64 && y >= 0 && y < h_i64 {
                            let slot = &mut grid.time[y as usize * w + x as usize];
                            *slot = slot.min(ta);
                        } else {
                            edge_covers.push((x - m, x + 1 + m, y - m, y + 1 + m, ta));
                        }
                    }
                    continue;
                }
                for &(q, tb) in &slice[1..] {
                    checked += 1;
                    if checked.is_multiple_of(8192) && stop() {
                        return None;
                    }
                    let b = at(q);
                    if tb <= longest {
                        let (ci, cj) = (b[0].floor() as i64, b[1].floor() as i64);
                        if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                            let wi = cj as usize * words + (ci as usize >> 6);
                            scratch.has_reach_bits[wi] |= 1u64 << (ci as usize & 63);
                        } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                            outside_reach.push((b, tb));
                        }
                    }
                    let tmin = ta.min(tb);
                    if tmin <= longest {
                        let (x0, x1) = (sq(a[0].min(b[0])), sq(a[0].max(b[0])));
                        let (y0, y1) = (sq(a[1].min(b[1])), sq(a[1].max(b[1])));
                        if x0 >= 0 && x1 < w_i64 && y0 >= 0 && y1 < h_i64 {
                            for y in y0..=y1 {
                                let row = y as usize * w;
                                for x in x0..=x1 {
                                    let slot = &mut grid.time[row + x as usize];
                                    *slot = slot.min(tmin);
                                }
                            }
                        } else {
                            edge_covers.push((x0 - m, x1 + 1 + m, y0 - m, y1 + 1 + m, tmin));
                        }
                    }
                    a = b;
                    ta = tb;
                }
                // Match original cover's trailing lone-end iteration `(last, last)` when `ta <= longest`.
                if ta <= longest {
                    let (x, y) = (sq(a[0]), sq(a[1]));
                    if x >= 0 && x < w_i64 && y >= 0 && y < h_i64 {
                        let slot = &mut grid.time[y as usize * w + x as usize];
                        *slot = slot.min(ta);
                    } else {
                        edge_covers.push((x - m, x + 1 + m, y - m, y + 1 + m, ta));
                    }
                }
            }
        }

        // Complete separable `cover` so `grid.time` holds all covered nodes.
        grid.finish_cover(&mut scratch.tmp, m as usize, &edge_covers);

        // Compute `near_reach_bits`: nodes within Chebyshev radius `n` of a reachable cell.
        scratch.h_bits.resize(bit_len, 0);
        scratch.near_reach_bits.resize(bit_len, 0);
        dilate_chebyshev_bits(&scratch.has_reach_bits, &mut scratch.near_reach_bits, &mut scratch.h_bits, w, h, n);
        if !outside_reach.is_empty() {
            let reach = Reach::new(r);
            for &(p, _) in &outside_reach {
                let (ci, cj) = (p[0].floor() as i64, p[1].floor() as i64);
                for j in (cj - reach.n).max(0)..=(cj + reach.n).min(h_i64 - 1) {
                    let ey = j as f64 + 0.5 - p[1];
                    let ey2 = ey * ey;
                    if ey2 as f32 > r2_f32 {
                        continue;
                    }
                    let span = reach.columns[(j - cj).unsigned_abs() as usize];
                    let row_w = j as usize * words;
                    for i in (ci - span).max(0)..=(ci + span).min(w_i64 - 1) {
                        let ex = i as f64 + 0.5 - p[0];
                        if (ex * ex + ey2) as f32 <= r2_f32 {
                            scratch.near_reach_bits[row_w + (i as usize >> 6)] |= 1u64 << (i as usize & 63);
                        }
                    }
                }
            }
        }

        // Compute `active_bits` (`grid.time > shortest && near_reach`) and dilate
        // by `n` to find `need_bits`: cells at least one active node could query.
        scratch.active_bits.resize(bit_len, 0);
        scratch.need_bits.resize(bit_len, 0);
        let mut active_count = 0usize;
        for j in 0..h {
            let row_t = &grid.time[j * w..(j + 1) * w];
            let nr_row = &scratch.near_reach_bits[j * words..(j + 1) * words];
            let act_row = &mut scratch.active_bits[j * words..(j + 1) * words];
            for k in 0..words {
                let mut nr = nr_row[k];
                if nr == 0 {
                    act_row[k] = 0;
                    continue;
                }
                let base = k * 64;
                let mut act = 0u64;
                while nr != 0 {
                    let tz = nr.trailing_zeros() as usize;
                    nr &= nr - 1;
                    if row_t[base + tz] > shortest {
                        act |= 1u64 << tz;
                    }
                }
                act_row[k] = act;
                active_count += act.count_ones() as usize;
            }
        }
        if active_count == 0 {
            return Some(grid);
        }
        dilate_chebyshev_bits(&scratch.active_bits, &mut scratch.need_bits, &mut scratch.h_bits, w, h, n);

        // Pass 2: project and bin ONLY points whose cell has `need_bits` set
        // (and collect rare rim points into `outside`). On multi-threaded runs
        // over large inputs, split point projection + row-band counting sort
        // across idle worker threads with zero lock contention.
        let mut outside: Vec<([f64; 2], f32)> = Vec::new();
        scratch.counts.clear();
        scratch.counts.resize(wh, 0);
        scratch.cell_offsets.clear();
        scratch.cell_offsets.resize(wh + 1, 0);
        scratch.occ_bits.clear();
        scratch.occ_bits.resize(bit_len, 0);

        let total_pts_est = points.len() + beside.len();
        let kept_pts: usize;
        if let Some(s_stop) = sync_stop
            && threads > 1
            && total_pts_est >= 65_536
            && h >= threads * 4
        {
            let band_rows = h.div_ceil(threads);
            let n_bands = h.div_ceil(band_rows);
            let need_bits = &scratch.need_bits;
            let run_chunk = runs.len().div_ceil(threads).max(1);
            let bes_chunk = beside.len().div_ceil(threads).max(1);

            struct ProjOut {
                bands: Vec<Vec<(f64, f64, f32, u32)>>,
                outside: Vec<([f64; 2], f32)>,
                stopped: bool,
            }
            let proj_worker = |r_slice: &[Range<usize>], b_slice: &[[f64; 2]]| -> ProjOut {
                let est_per_band = ((r_slice.len() * 4 + b_slice.len()) / n_bands).max(64);
                let mut bands: Vec<Vec<(f64, f64, f32, u32)>> = (0..n_bands).map(|_| Vec::with_capacity(est_per_band)).collect();
                let mut out_rim = Vec::new();
                let mut cnt = 0usize;
                for run in r_slice {
                    for &(p, t) in &points[run.clone()] {
                        cnt += 1;
                        if cnt.is_multiple_of(8192) && s_stop() {
                            return ProjOut {
                                bands,
                                outside: out_rim,
                                stopped: true,
                            };
                        }
                        let g = at(p);
                        let (ci, cj) = (g[0].floor() as i64, g[1].floor() as i64);
                        if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                            let cju = cj as usize;
                            let ciu = ci as usize;
                            if (need_bits[cju * words + (ciu >> 6)] >> (ciu & 63)) & 1 != 0 {
                                let cidx = (cju * w + ciu) as u32;
                                bands[cju / band_rows].push((g[0], g[1], t, cidx));
                            }
                        } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                            out_rim.push((g, t));
                        }
                    }
                }
                for &p in b_slice {
                    cnt += 1;
                    if cnt.is_multiple_of(8192) && s_stop() {
                        return ProjOut {
                            bands,
                            outside: out_rim,
                            stopped: true,
                        };
                    }
                    let g = at(p);
                    let (ci, cj) = (g[0].floor() as i64, g[1].floor() as i64);
                    if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                        let cju = cj as usize;
                        let ciu = ci as usize;
                        if (need_bits[cju * words + (ciu >> 6)] >> (ciu & 63)) & 1 != 0 {
                            let cidx = (cju * w + ciu) as u32;
                            bands[cju / band_rows].push((g[0], g[1], f32::INFINITY, cidx));
                        }
                    } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                        out_rim.push((g, f32::INFINITY));
                    }
                }
                ProjOut {
                    bands,
                    outside: out_rim,
                    stopped: false,
                }
            };

            let proj_results: Vec<ProjOut> = std::thread::scope(|s| {
                let mut tasks = Vec::with_capacity(threads);
                for t in 0..threads {
                    let r0 = (t * run_chunk).min(runs.len());
                    let r1 = ((t + 1) * run_chunk).min(runs.len());
                    let b0 = (t * bes_chunk).min(beside.len());
                    let b1 = ((t + 1) * bes_chunk).min(beside.len());
                    tasks.push((&runs[r0..r1], &beside[b0..b1]));
                }
                let mut iter = tasks.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter.map(|(rs, bs)| s.spawn(move || proj_worker(rs, bs))).collect();
                let mut res = Vec::with_capacity(threads);
                res.push(proj_worker(first.0, first.1));
                for hnd in handles {
                    match hnd.join() {
                        Ok(r) => res.push(r),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                res
            });
            if proj_results.iter().any(|r| r.stopped) {
                return None;
            }
            for r in &proj_results {
                outside.extend_from_slice(&r.outside);
            }
            let mut band_totals = vec![0usize; n_bands];
            for r in &proj_results {
                for (b, v) in r.bands.iter().enumerate() {
                    band_totals[b] += v.len();
                }
            }
            let mut band_bases = vec![0usize; n_bands];
            let mut running = 0usize;
            for b in 0..n_bands {
                band_bases[b] = running;
                running += band_totals[b];
            }
            kept_pts = running;
            scratch.binned.clear();
            scratch.binned.resize(kept_pts, (0.0, 0.0, f32::INFINITY));
            scratch.cell_offsets[wh] = kept_pts as u32;

            // Phase 2b: each thread owns one row-band exclusively: count, prefix-sum
            // CSR offsets, mark `occ_bits`, and scatter into its disjoint `binned` slice.
            let proj_ref = &proj_results;
            let mut counts_rest = scratch.counts.as_mut_slice();
            let mut off_rest = &mut scratch.cell_offsets[..wh];
            let mut occ_rest = scratch.occ_bits.as_mut_slice();
            let mut bin_rest = scratch.binned.as_mut_slice();
            let mut band_tasks = Vec::with_capacity(n_bands);
            for b in 0..n_bands {
                let row0 = b * band_rows;
                let rows_here = band_rows.min(h - row0);
                let cells_here = rows_here * w;
                let (c_head, c_tail) = counts_rest.split_at_mut(cells_here);
                counts_rest = c_tail;
                let (o_head, o_tail) = off_rest.split_at_mut(cells_here);
                off_rest = o_tail;
                let (occ_head, occ_tail) = occ_rest.split_at_mut(rows_here * words);
                occ_rest = occ_tail;
                let (b_head, b_tail) = bin_rest.split_at_mut(band_totals[b]);
                bin_rest = b_tail;
                band_tasks.push((b, row0 * w, rows_here, band_bases[b] as u32, c_head, o_head, occ_head, b_head));
            }
            let scatter_band = |b: usize,
                                cell_base: usize,
                                rows_here: usize,
                                bin_base: u32,
                                counts_sl: &mut [u32],
                                off_sl: &mut [u32],
                                occ_sl: &mut [u64],
                                bin_sl: &mut [(f64, f64, f32)]| {
                for r in proj_ref {
                    for &(_, _, _, cidx) in &r.bands[b] {
                        counts_sl[cidx as usize - cell_base] += 1;
                    }
                }
                let mut sum = 0u32;
                for local_j in 0..rows_here {
                    let row_c = local_j * w;
                    let occ_row = &mut occ_sl[local_j * words..(local_j + 1) * words];
                    for i in 0..w {
                        let lc = row_c + i;
                        let cnt = counts_sl[lc];
                        off_sl[lc] = bin_base + sum;
                        if cnt != 0 {
                            occ_row[i >> 6] |= 1u64 << (i & 63);
                            // Reuse `counts_sl` as the relative write cursor inside `bin_sl`.
                            counts_sl[lc] = sum;
                            sum += cnt;
                        }
                    }
                }
                for r in proj_ref {
                    for &(gx, gy, t, cidx) in &r.bands[b] {
                        let lc = cidx as usize - cell_base;
                        let pos = counts_sl[lc] as usize;
                        bin_sl[pos] = (gx, gy, t);
                        counts_sl[lc] = (pos + 1) as u32;
                    }
                }
            };
            std::thread::scope(|s| {
                let mut iter = band_tasks.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter
                    .map(|(b, cb, rh, bb, cs, os, occs, bs)| s.spawn(move || scatter_band(b, cb, rh, bb, cs, os, occs, bs)))
                    .collect();
                scatter_band(first.0, first.1, first.2, first.3, first.4, first.5, first.6, first.7);
                for hnd in handles {
                    if let Err(panic) = hnd.join() {
                        std::panic::resume_unwind(panic);
                    }
                }
            });
        } else {
            scratch.staged.clear();
            for run in runs {
                for &(p, t) in &points[run.clone()] {
                    checked += 1;
                    if checked.is_multiple_of(8192) && stop() {
                        return None;
                    }
                    let g = at(p);
                    let (ci, cj) = (g[0].floor() as i64, g[1].floor() as i64);
                    if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                        let cju = cj as usize;
                        let ciu = ci as usize;
                        if (scratch.need_bits[cju * words + (ciu >> 6)] >> (ciu & 63)) & 1 != 0 {
                            let cidx = (cju * w + ciu) as u32;
                            scratch.counts[cidx as usize] += 1;
                            scratch.staged.push((g[0], g[1], t, cidx));
                        }
                    } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                        outside.push((g, t));
                    }
                }
            }
            for &p in beside {
                checked += 1;
                if checked.is_multiple_of(8192) && stop() {
                    return None;
                }
                let g = at(p);
                let (ci, cj) = (g[0].floor() as i64, g[1].floor() as i64);
                if ci >= 0 && ci < w_i64 && cj >= 0 && cj < h_i64 {
                    let cju = cj as usize;
                    let ciu = ci as usize;
                    if (scratch.need_bits[cju * words + (ciu >> 6)] >> (ciu & 63)) & 1 != 0 {
                        let cidx = (cju * w + ciu) as u32;
                        scratch.counts[cidx as usize] += 1;
                        scratch.staged.push((g[0], g[1], f32::INFINITY, cidx));
                    }
                } else if ci >= -n_i64 && ci < w_i64 + n_i64 && cj >= -n_i64 && cj < h_i64 + n_i64 {
                    outside.push((g, f32::INFINITY));
                }
            }
            kept_pts = scratch.staged.len();
            scratch.write_pos.clear();
            scratch.write_pos.resize(wh, 0);
            let mut sum = 0u32;
            for j in 0..h {
                let row_c = j * w;
                let occ_row = &mut scratch.occ_bits[j * words..(j + 1) * words];
                for i in 0..w {
                    let c = row_c + i;
                    let cnt = scratch.counts[c];
                    scratch.cell_offsets[c] = sum;
                    scratch.write_pos[c] = sum;
                    if cnt != 0 {
                        occ_row[i >> 6] |= 1u64 << (i & 63);
                        sum += cnt;
                    }
                }
            }
            scratch.cell_offsets[wh] = sum;
            scratch.binned.clear();
            scratch.binned.resize(kept_pts, (0.0, 0.0, f32::INFINITY));
            for &(gx, gy, t, cidx) in &scratch.staged {
                let c = cidx as usize;
                let pos = scratch.write_pos[c] as usize;
                scratch.binned[pos] = (gx, gy, t);
                scratch.write_pos[c] = (pos + 1) as u32;
            }
        }

        // Handle rare rim points outside [0, w) x [0, h), if any.
        let mut outside_map: FxHashMap<usize, (f32, f32)> = FxHashMap::default();
        if !outside.is_empty() {
            let reach = Reach::new(r);
            for &(p, t) in &outside {
                let (ci, cj) = (p[0].floor() as i64, p[1].floor() as i64);
                for j in (cj - reach.n).max(0)..=(cj + reach.n).min(h_i64 - 1) {
                    let ey = j as f64 + 0.5 - p[1];
                    let ey2 = ey * ey;
                    if ey2 as f32 > r2_f32 {
                        continue;
                    }
                    let span = reach.columns[(j - cj).unsigned_abs() as usize];
                    let row = j as usize * w;
                    for i in (ci - span).max(0)..=(ci + span).min(w_i64 - 1) {
                        let ex = i as f64 + 0.5 - p[0];
                        let d2 = (ex * ex + ey2) as f32;
                        if d2 <= r2_f32 {
                            let idx = row + i as usize;
                            let entry = outside_map.entry(idx).or_insert((f32::INFINITY, f32::INFINITY));
                            if d2 < entry.0 || (d2 == entry.0 && t < entry.1) {
                                *entry = (d2, t);
                            }
                        }
                    }
                }
            }
        }

        // Exact Manhattan (L1) distance to nearest occupied binned cell, capped at `2 * n`.
        let cap_u8 = (2 * n).min(254) as u8;
        scratch.h_buf.resize(wh, 0);
        scratch.occ_l1.resize(wh, 0);
        manhattan_dist(&scratch.occ_bits, &mut scratch.occ_l1, &mut scratch.h_buf, w, h, cap_u8, threads);

        // Precompute cell offsets `(di, dj, min_d2)` sorted by `min_d2`, plus a
        // `ring_start[d1]` jump table: if the nearest occupied cell is at L1
        // distance `d1`, every offset with `min_d2` below the smallest `min_d2`
        // among offsets having `|di| + |dj| >= d1` is guaranteed empty.
        let mut offsets: Vec<(i32, i32, f32)> = Vec::new();
        for dj in -n_i64 as i32..=n_i64 as i32 {
            let min_dy = (f64::from(dj.abs()) - 0.5).max(0.0);
            for di in -n_i64 as i32..=n_i64 as i32 {
                let min_dx = (f64::from(di.abs()) - 0.5).max(0.0);
                let exact_min = min_dx * min_dx + min_dy * min_dy;
                let min_d2 = (exact_min * (1.0 - 1e-5)) as f32;
                if min_d2 <= r2_f32 {
                    offsets.push((di, dj, min_d2));
                }
            }
        }
        offsets.sort_by(|a, b| a.2.total_cmp(&b.2));
        let deltas: Vec<(isize, f32)> = offsets
            .iter()
            .map(|&(di, dj, min_d2)| (dj as isize * w as isize + di as isize, min_d2))
            .collect();
        let mut ring_start = vec![0usize; cap_u8 as usize + 2];
        for (d1, slot) in ring_start.iter_mut().enumerate() {
            let min_thr = offsets
                .iter()
                .filter(|&&(di, dj, _)| (di.abs() + dj.abs()) as usize >= d1)
                .map(|o| o.2)
                .fold(f32::INFINITY, f32::min);
            *slot = if min_thr.is_finite() {
                offsets.partition_point(|o| o.2 < min_thr)
            } else {
                offsets.len()
            };
        }

        // Pass 4: node-driven exact nearest over active rows (iterating set
        // bits of `active_bits`, optionally split across idle worker threads).
        let walk = (grid.cell / grid.shape.speed) as f32;
        let has_outside = !outside_map.is_empty();
        let active_bits = &scratch.active_bits;
        let occ_l1 = &scratch.occ_l1;
        let cell_offsets = &scratch.cell_offsets;
        let binned = &scratch.binned;
        let w_u32 = w as u32;
        let h_u32 = h as u32;

        let run_rows = |j_start: usize, time_slice: &mut [f32], check_stop: &dyn Fn() -> bool| -> bool {
            let rows_here = time_slice.len() / w;
            for local_j in 0..rows_here {
                if local_j.is_multiple_of(16) && check_stop() {
                    return false;
                }
                let j = j_start + local_j;
                let ny = j as f64 + 0.5;
                let row_off = j * w;
                let y_interior = j >= n && j + n < h;
                let time_row = &mut time_slice[local_j * w..(local_j + 1) * w];
                let act_row = &active_bits[j * words..(j + 1) * words];
                for (k, &word) in act_row.iter().enumerate() {
                    let mut bits = word;
                    if bits == 0 {
                        continue;
                    }
                    let base_i = k * 64;
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let i = base_i + tz;
                        let idx = row_off + i;
                        let start_off = ring_start[occ_l1[idx] as usize];
                        let (mut best_d2, mut best_t) = if has_outside {
                            outside_map.get(&idx).copied().unwrap_or((r2_f32, f32::INFINITY))
                        } else {
                            if start_off >= deltas.len() {
                                continue;
                            }
                            (r2_f32, f32::INFINITY)
                        };
                        let nx = i as f64 + 0.5;
                        if y_interior && i >= n && i + n < w {
                            for &(delta, min_d2) in &deltas[start_off..] {
                                if min_d2 > best_d2 {
                                    break;
                                }
                                let cidx = idx.wrapping_add_signed(delta);
                                let start = cell_offsets[cidx];
                                let end = cell_offsets[cidx + 1];
                                if start == end {
                                    continue;
                                }
                                for &(px, py, t) in &binned[start as usize..end as usize] {
                                    let ex = nx - px;
                                    let ey = ny - py;
                                    let d2 = (ex * ex + ey * ey) as f32;
                                    if d2 < best_d2 || (d2 == best_d2 && t < best_t) {
                                        best_d2 = d2;
                                        best_t = t;
                                    }
                                }
                            }
                        } else {
                            for &(di, dj, min_d2) in &offsets[start_off..] {
                                if min_d2 > best_d2 {
                                    break;
                                }
                                let ci = i as i32 + di;
                                let cj = j as i32 + dj;
                                if (ci as u32) >= w_u32 || (cj as u32) >= h_u32 {
                                    continue;
                                }
                                let cidx = cj as usize * w + ci as usize;
                                let start = cell_offsets[cidx];
                                let end = cell_offsets[cidx + 1];
                                if start == end {
                                    continue;
                                }
                                for &(px, py, t) in &binned[start as usize..end as usize] {
                                    let ex = nx - px;
                                    let ey = ny - py;
                                    let d2 = (ex * ex + ey * ey) as f32;
                                    if d2 < best_d2 || (d2 == best_d2 && t < best_t) {
                                        best_d2 = d2;
                                        best_t = t;
                                    }
                                }
                            }
                        }
                        if best_t <= longest {
                            time_row[i] = time_row[i].min(best_t + best_d2.sqrt() * walk);
                        }
                    }
                }
            }
            true
        };

        let ok = if let Some(s_stop) = sync_stop
            && threads > 1
            && active_count >= 8_192
            && h >= threads * 4
        {
            let chunk_rows = h.div_ceil(threads);
            let chunk_elems = chunk_rows * w;
            let mut slices: Vec<(usize, &mut [f32])> = Vec::with_capacity(threads);
            let mut rest = grid.time.as_mut_slice();
            let mut j0 = 0;
            while !rest.is_empty() {
                let take = chunk_elems.min(rest.len());
                let (head, tail) = rest.split_at_mut(take);
                slices.push((j0, head));
                j0 += take / w;
                rest = tail;
            }
            std::thread::scope(|s| {
                let mut iter = slices.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter.map(|(j_s, sl)| s.spawn(move || run_rows(j_s, sl, &|| s_stop()))).collect();
                let mut all_ok = run_rows(first.0, first.1, &|| s_stop());
                for hnd in handles {
                    match hnd.join() {
                        Ok(r) => all_ok &= r,
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                all_ok
            })
        } else {
            run_rows(0, &mut grid.time, stop)
        };
        if !ok {
            return None;
        }
        Some(grid)
    }

    /// Make a point the nearest street point of the nodes within the buffer
    /// it's nearer to than any so far (an earlier time breaks a tie).
    fn nearest(&self, nearest: &mut [(f32, f32)], p: [f64; 2], t: f32, reach: &Reach) {
        let Reach { r2_f32, n, ref columns } = *reach;
        let (ci, cj) = (p[0].floor() as i64, p[1].floor() as i64);
        for j in (cj - n).max(0)..=(cj + n).min(self.h as i64 - 1) {
            let ey = j as f64 + 0.5 - p[1];
            let ey2 = ey * ey;
            // Rounding is monotonic, so no node in a row is nearer than its
            // offset across rows alone.
            if ey2 as f32 > r2_f32 {
                continue;
            }
            // The test below still decides each node of the row's span.
            let span = columns[(j - cj).unsigned_abs() as usize];
            let (i0, i1) = ((ci - span).max(0), (ci + span).min(self.w as i64 - 1));
            let row = j as usize * self.w;
            for i in i0..=i1 {
                let ex = i as f64 + 0.5 - p[0];
                let d2 = (ex * ex + ey2) as f32;
                if d2 <= r2_f32 {
                    let slot = &mut nearest[row + i as usize];
                    if d2 < slot.0 || (d2 == slot.0 && t < slot.1) {
                        *slot = (d2, t);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_ring_rows(
        &self,
        ci0: usize,
        ci1: usize,
        cj0: usize,
        cj1: usize,
        bands: &[f32],
        rows: Range<usize>,
        check_stop: &dyn Fn() -> bool,
        mut emit_edge: impl FnMut(usize, Key, Key),
    ) -> bool {
        let w = self.w;
        let b_min = bands[0];
        let b_max = bands[bands.len() - 1];
        let i_start = ci0 - 1;
        let i_end = ci1;
        let mut emit = |b: usize, i: usize, j: usize, mask: usize| {
            let (x, y) = (2 * i as i64, 2 * j as i64);
            let mid = [key([x + 1, y]), key([x + 2, y + 1]), key([x + 1, y + 2]), key([x, y + 1])];
            for &(s, e) in MS_EDGES[mask] {
                emit_edge(b, mid[s as usize], mid[e as usize]);
            }
        };
        for j in rows.clone() {
            if (j - rows.start).is_multiple_of(16) && check_stop() {
                return false;
            }
            let r0_ok = j >= cj0 && j < cj1;
            let r1_ok = j + 1 >= cj0 && j + 1 < cj1;
            let row0 = &self.time[j * w..(j + 1) * w];
            let row1 = &self.time[(j + 1) * w..(j + 2) * w];
            if r0_ok && r1_ok && ci1 > ci0 + 1 {
                {
                    let i = i_start;
                    let (t10, t11) = (row0[ci0], row1[ci0]);
                    if t10.min(t11) <= b_max {
                        for (b, &band) in bands.iter().enumerate() {
                            let mask = (usize::from(t10 <= band) << 1) | (usize::from(t11 <= band) << 2);
                            if mask != 0 {
                                emit(b, i, j, mask);
                            }
                        }
                    }
                }
                let mut t00 = row0[ci0];
                let mut t01 = row1[ci0];
                for i in ci0..(ci1 - 1) {
                    let t10 = row0[i + 1];
                    let t11 = row1[i + 1];
                    let lo = t00.min(t10).min(t11.min(t01));
                    let hi = t00.max(t10).max(t11.max(t01));
                    if lo <= b_max && hi > b_min {
                        for (b, &band) in bands.iter().enumerate() {
                            if lo <= band && hi > band {
                                let mask = usize::from(t00 <= band)
                                    | (usize::from(t10 <= band) << 1)
                                    | (usize::from(t11 <= band) << 2)
                                    | (usize::from(t01 <= band) << 3);
                                emit(b, i, j, mask);
                            }
                        }
                    }
                    t00 = t10;
                    t01 = t11;
                }
                {
                    let i = ci1 - 1;
                    if t00.min(t01) <= b_max {
                        for (b, &band) in bands.iter().enumerate() {
                            let mask = usize::from(t00 <= band) | (usize::from(t01 <= band) << 3);
                            if mask != 0 {
                                emit(b, i, j, mask);
                            }
                        }
                    }
                }
            } else {
                for i in i_start..i_end {
                    let c0_ok = i >= ci0 && i < ci1;
                    let c1_ok = i + 1 >= ci0 && i + 1 < ci1;
                    let t00 = if r0_ok && c0_ok { row0[i] } else { f32::INFINITY };
                    let t10 = if r0_ok && c1_ok { row0[i + 1] } else { f32::INFINITY };
                    let t11 = if r1_ok && c1_ok { row1[i + 1] } else { f32::INFINITY };
                    let t01 = if r1_ok && c0_ok { row1[i] } else { f32::INFINITY };
                    let lo = t00.min(t10).min(t11.min(t01));
                    let hi = t00.max(t10).max(t11.max(t01));
                    if lo <= b_max && hi > b_min {
                        for (b, &band) in bands.iter().enumerate() {
                            if lo <= band && hi > band {
                                let mask = usize::from(t00 <= band)
                                    | (usize::from(t10 <= band) << 1)
                                    | (usize::from(t11 <= band) << 2)
                                    | (usize::from(t01 <= band) << 3);
                                emit(b, i, j, mask);
                            }
                        }
                    }
                }
            }
        }
        true
    }

    /// Marching squares over all bands at once in one pass over the view:
    /// rings with each band on their left, so outer rings run anticlockwise
    /// and holes clockwise. Splits row scanning and per-band ring tracing
    /// across `threads` on large views with bit-identical output.
    fn all_rings(
        &self,
        view: &View,
        bands: &[f32],
        threads: usize,
        stop: &dyn Fn() -> bool,
        sync_stop: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Vec<Vec<Vec<Key>>> {
        let nb = bands.len();
        if nb == 0 || self.w < 3 || self.h < 3 {
            return vec![Vec::new(); nb];
        }
        let ci0 = view.cols.start.max(1);
        let ci1 = view.cols.end.min(self.w - 1);
        let cj0 = self.rows.start.max(1);
        let cj1 = self.rows.end.min(self.h - 1);
        if ci0 >= ci1 || cj0 >= cj1 {
            return vec![Vec::new(); nb];
        }
        let j_start = cj0 - 1;
        let j_end = cj1;

        let trace_map = |mut next: KeyMap| -> Vec<Vec<Key>> {
            let mut starts = next.keys();
            starts.sort_unstable();
            let mut rings = Vec::new();
            for start in starts {
                let Some(mut at) = next.take(start) else {
                    continue;
                };
                let mut ring = vec![start];
                while at != start {
                    ring.push(at);
                    at = next.take(at).expect("closed marching-squares ring");
                }
                rings.push(ring);
            }
            rings
        };

        let view_cells = (ci1 - ci0) * (cj1 - cj0);
        if let Some(s_stop) = sync_stop
            && threads > 1
            && view_cells >= 200_000
            && (j_end - j_start) >= threads * 8
        {
            type BandEdges = Vec<Vec<(Key, Key)>>;
            let n_rows = j_end - j_start;
            let chunk = n_rows.div_ceil(threads);
            let chunks: Vec<Option<BandEdges>> = std::thread::scope(|s| {
                let mut ranges = Vec::with_capacity(threads);
                for t in 0..threads {
                    let r0 = j_start + (t * chunk).min(n_rows);
                    let r1 = j_start + ((t + 1) * chunk).min(n_rows);
                    if r0 < r1 {
                        ranges.push(r0..r1);
                    }
                }
                let run_strip = |r: Range<usize>| -> Option<BandEdges> {
                    let mut per_band: BandEdges = (0..nb).map(|_| Vec::new()).collect();
                    let ok = self.scan_ring_rows(ci0, ci1, cj0, cj1, bands, r, &|| s_stop(), |b, a, e| per_band[b].push((a, e)));
                    ok.then_some(per_band)
                };
                let mut iter = ranges.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter.map(|r| s.spawn(move || run_strip(r))).collect();
                let mut out = Vec::with_capacity(threads);
                out.push(run_strip(first));
                for hnd in handles {
                    match hnd.join() {
                        Ok(r) => out.push(r),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                out
            });
            if chunks.iter().any(Option::is_none) {
                return vec![Vec::new(); nb];
            }
            let chunks: Vec<BandEdges> = chunks.into_iter().map(Option::unwrap).collect();
            let chunks_ref = &chunks;
            let trace_band = |b: usize| -> Vec<Vec<Key>> {
                let total: usize = chunks_ref.iter().map(|c| c[b].len()).sum();
                let mut map = KeyMap::with_capacity(total);
                for c in chunks_ref {
                    for &(a, e) in &c[b] {
                        map.insert(a, e);
                    }
                }
                trace_map(map)
            };
            let b_workers = threads.min(nb);
            if b_workers <= 1 {
                return (0..nb).map(trace_band).collect();
            }
            let b_chunk = nb.div_ceil(b_workers);
            return std::thread::scope(|s| {
                let mut ranges = Vec::with_capacity(b_workers);
                for w_idx in 0..b_workers {
                    let b0 = (w_idx * b_chunk).min(nb);
                    let b1 = ((w_idx + 1) * b_chunk).min(nb);
                    if b0 < b1 {
                        ranges.push(b0..b1);
                    }
                }
                let mut iter = ranges.into_iter();
                let first = iter.next().unwrap();
                let handles: Vec<_> = iter.map(|r| s.spawn(move || r.map(trace_band).collect::<Vec<_>>())).collect();
                let mut out: Vec<Vec<Vec<Key>>> = Vec::with_capacity(nb);
                out.extend(first.map(trace_band));
                for hnd in handles {
                    match hnd.join() {
                        Ok(part) => out.extend(part),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                out
            });
        }

        let mut maps: Vec<KeyMap> = (0..nb).map(|_| KeyMap::new()).collect();
        if !self.scan_ring_rows(ci0, ci1, cj0, cj1, bands, j_start..j_end, stop, |b, a, e| maps[b].insert(a, e)) {
            return vec![Vec::new(); nb];
        }
        maps.into_iter().map(trace_map).collect()
    }

    /// Each band's polygons in a view, bands ascending.
    /// When `abort_above` is `Some(max_v)`, returns `None` early (before
    /// crossing resolution and polygon assembly) if any band already has more
    /// than `max_v` vertices after Douglas-Peucker.
    fn view_areas(
        &self,
        view: &View,
        bands: &[f32],
        abort_above: Option<usize>,
        threads: usize,
        stop: &dyn Fn() -> bool,
        sync_stop: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Option<Vec<Vec<Polygon>>> {
        let unit_area = self.cell * self.cell / 4.0;
        let rings: Vec<Vec<Vec<Key>>> = self
            .all_rings(view, bands, threads, stop, sync_stop)
            .into_iter()
            .map(|band_rings| {
                band_rings
                    .into_iter()
                    .filter(|r| {
                        let a = area2_keys(r);
                        a > 0 || (-a as f64 / 2.0) * unit_area >= self.shape.min_hole
                    })
                    .collect()
            })
            .collect();
        if stop() {
            return Some(vec![Vec::new(); bands.len()]);
        }
        let cuts_x: Vec<i64> = [
            (view.cols.start > 0).then(|| 2 * view.cols.start as i64 - 1),
            (view.cols.end < self.w).then(|| 2 * view.cols.end as i64 - 1),
        ]
        .into_iter()
        .flatten()
        .collect();
        let cuts_y: Vec<i64> = [
            (self.rows.start > 0).then(|| 2 * self.rows.start as i64 - 1),
            (self.rows.end < self.h).then(|| 2 * self.rows.end as i64 - 1),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut outline = Outline::new(&rings, |p| cuts_x.contains(&p[0]) || cuts_y.contains(&p[1]));
        if !outline.simplify(2.0 * self.shape.tolerance / self.cell, &|p| self.served(view, p), NEAR, abort_above) {
            return None;
        }
        Some((0..bands.len()).map(|b| self.polygons(view, outline.band(b))).collect())
    }

    /// Where a grid point is served: on the lattice, in 1e-5 degrees.
    fn served(&self, view: &View, [x, y]: Point) -> Point {
        let (gx, gy) = (x as f64 / 2.0 + 0.5, y as f64 / 2.0 + 0.5);
        let lng = (self.origin[0] + gx * self.dx + view.shift).clamp(-180.0, 180.0);
        let lat = (self.origin[1] + gy * self.dy).clamp(-90.0, 90.0);
        [(lng * LATTICE).round() as i64, (lat * LATTICE).round() as i64]
    }

    /// A band's rings, sorted into outer rings and the holes in each.
    fn polygons(&self, view: &View, rings: Vec<Vec<Point>>) -> Vec<Polygon> {
        let mut outers: Vec<(i64, Vec<Point>)> = Vec::new();
        let mut holes = Vec::new();
        for ring in rings {
            let a = area2(&ring);
            if a > 0 {
                outers.push((a, ring));
            } else if a < 0 {
                holes.push(ring);
            }
        }
        // Each hole belongs to the smallest outer ring round it.
        outers.sort_by_key(|o| o.0);
        let boxes: Vec<[i64; 4]> = outers.iter().map(|(_, r)| bounds(r)).collect();
        let mut polygons: Vec<Vec<&Vec<Point>>> = outers.iter().map(|(_, r)| vec![r]).collect();
        for hole in &holes {
            let b = bounds(hole);
            if let Some(k) = (0..outers.len())
                .find(|&k| boxes[k][0] <= b[0] && boxes[k][1] <= b[1] && boxes[k][2] >= b[2] && boxes[k][3] >= b[3] && contains(&outers[k].1, hole[0]))
            {
                polygons[k].push(hole);
            }
        }
        polygons
            .into_iter()
            .map(|rings| rings.into_iter().map(|r| self.to_lng_lat(view, r)).collect())
            .collect()
    }

    fn to_lng_lat(&self, view: &View, ring: &[Point]) -> Ring {
        let mut out: Ring = ring.iter().map(|&p| self.served(view, p).map(|v| v as f64 / LATTICE)).collect();
        out.push(out[0]);
        out
    }
}

/// Every band's outline in a view, as chains: runs of outline between the
/// points where bands' outlines meet or part, each shared by the bands it
/// bounds, simplified once for all of them.
struct Outline {
    /// Each chain's points as the grid drew them (straight runs merged), and now.
    drawn: Vec<Vec<Point>>,
    now: Vec<Vec<Point>>,
    /// Whether a chain is a whole ring with no meeting point on it.
    closed: Vec<bool>,
    /// Each band's rings, as the chains they're made of, in order.
    rings: Vec<Vec<Vec<usize>>>,
}

impl Outline {
    fn new(bands: &[Vec<Vec<Key>>], fixed: impl Fn(Point) -> bool) -> Outline {
        let total_pts: usize = bands.iter().flat_map(|b| b.iter()).map(Vec::len).sum();
        let mut around: FxHashMap<Key, (Key, Key)> = FxHashMap::with_capacity_and_hasher(total_pts, Default::default());
        let mut nodes: FxHashSet<Key> = FxHashSet::default();
        for rings in bands {
            nodes.extend(rings.iter().flatten().copied().filter(|&k| fixed(unkey(k))));
            for ring in rings {
                let n = ring.len();
                for (k, &v) in ring.iter().enumerate() {
                    let pair = (ring[(k + 1) % n], ring[(k + n - 1) % n]);
                    match around.get(&v) {
                        Some(&p) if p != pair => {
                            nodes.insert(v);
                        }
                        Some(_) => {}
                        None => {
                            around.insert(v, pair);
                        }
                    }
                }
            }
        }
        let mut drawn: Vec<Vec<Point>> = Vec::new();
        let mut closed = Vec::new();
        let mut from: FxHashMap<(Key, Key), usize> = FxHashMap::default();
        let mut whole: FxHashMap<Key, usize> = FxHashMap::default();
        let mut chain_rings = Vec::new();
        for rings in bands {
            let mut band = Vec::new();
            for ring in rings {
                let n = ring.len();
                let Some(first) = (0..n).find(|&k| nodes.contains(&ring[k])) else {
                    let lowest = (0..n).min_by_key(|&k| ring[k]).unwrap();
                    let id = *whole.entry(ring[lowest]).or_insert_with(|| {
                        drawn.push(straighten(&(0..n).map(|d| unkey(ring[(lowest + d) % n])).collect::<Vec<_>>(), true));
                        closed.push(true);
                        drawn.len() - 1
                    });
                    band.push(vec![id]);
                    continue;
                };
                let mut ids = Vec::new();
                let mut k = first;
                loop {
                    let mut run = vec![ring[k]];
                    let mut d = (k + 1) % n;
                    loop {
                        run.push(ring[d]);
                        if nodes.contains(&ring[d]) {
                            break;
                        }
                        d = (d + 1) % n;
                    }
                    let id = *from.entry((run[0], run[1])).or_insert_with(|| {
                        drawn.push(straighten(&run.iter().map(|&k| unkey(k)).collect::<Vec<_>>(), false));
                        closed.push(false);
                        drawn.len() - 1
                    });
                    ids.push(id);
                    k = d;
                    if k == first {
                        break;
                    }
                }
                band.push(ids);
            }
            chain_rings.push(band);
        }
        Outline {
            now: drawn.clone(),
            drawn,
            closed,
            rings: chain_rings,
        }
    }

    fn band(&self, b: usize) -> Vec<Vec<Point>> {
        self.rings[b].iter().map(|ids| self.ring(ids)).collect()
    }

    fn ring(&self, ids: &[usize]) -> Vec<Point> {
        let mut out = Vec::new();
        for &id in ids {
            let c = &self.now[id];
            if self.closed[id] {
                out.extend_from_slice(c);
            } else {
                out.extend_from_slice(&c[..c.len() - 1]);
            }
        }
        out
    }

    /// Simplify every chain to `tolerance` (doubled units), then put
    /// back as drawn any chain that would cross or come within `near` of
    /// another, or collapse a ring, where `served` puts its points, until none
    /// does. Drawn chains never do: different outlines are cells apart, more
    /// than rounding can close.
    ///
    /// Returns `false` if `abort_above` is `Some(max_v)` and some band already
    /// exceeds `max_v` vertices right after Douglas-Peucker (crossing
    /// restoration can only restore chains to `drawn`, never reduce vertices).
    fn simplify(&mut self, tolerance: f64, served: &dyn Fn(Point) -> Point, near: f64, abort_above: Option<usize>) -> bool {
        self.now = (0..self.drawn.len()).map(|id| simplify(&self.drawn[id], self.closed[id], tolerance)).collect();
        let mut drawn_signs: Vec<Vec<i64>> = Vec::with_capacity(self.rings.len());
        let mut tmp_drawn = Vec::new();
        for rings in &self.rings {
            let mut signs = Vec::with_capacity(rings.len());
            for ids in rings {
                tmp_drawn.clear();
                for &id in ids {
                    let c = &self.drawn[id];
                    tmp_drawn.extend_from_slice(if self.closed[id] { c } else { &c[..c.len() - 1] });
                }
                signs.push(area2(&tmp_drawn).signum());
            }
            drawn_signs.push(signs);
        }
        // Every marching-squares outer ring and every hole enclosed by one stays
        // in the final polygons; crossing restoration only grows chains.
        if let Some(max_v) = abort_above {
            for (rings, signs) in self.rings.iter().zip(&drawn_signs) {
                let mut lower = 0usize;
                for (ids, &sign) in rings.iter().zip(signs) {
                    if sign != 0 {
                        let pts: usize = ids
                            .iter()
                            .map(|&id| if self.closed[id] { self.now[id].len() } else { self.now[id].len() - 1 })
                            .sum();
                        lower += pts + 1;
                    }
                }
                if lower > max_v {
                    return false;
                }
            }
        }
        let mut served_chains: Vec<Vec<Point>> = self.now.iter().map(|c| c.iter().map(|&p| served(p)).collect()).collect();
        let mut restored = vec![false; self.drawn.len()];
        let mut ring_buf = Vec::new();
        loop {
            let mut back = self.crossing_served(&served_chains, near);
            for (rings, signs) in self.rings.iter().zip(&drawn_signs) {
                for (ids, &d_sign) in rings.iter().zip(signs) {
                    ring_buf.clear();
                    for &id in ids {
                        let c = &served_chains[id];
                        ring_buf.extend_from_slice(if self.closed[id] { c } else { &c[..c.len() - 1] });
                    }
                    let a = area2(&ring_buf);
                    if ring_buf.len() < 3 || a == 0 || a.signum() != d_sign {
                        back.extend(ids.iter().copied());
                    }
                }
            }
            back.retain(|&id| !restored[id] && self.now[id] != self.drawn[id]);
            if back.is_empty() {
                break;
            }
            for id in back {
                restored[id] = true;
                self.now[id] = self.drawn[id].clone();
                served_chains[id] = self.now[id].iter().map(|&p| served(p)).collect();
            }
            if let Some(max_v) = abort_above {
                for (rings, signs) in self.rings.iter().zip(&drawn_signs) {
                    let mut lower = 0usize;
                    for (ids, &sign) in rings.iter().zip(signs) {
                        if sign != 0 {
                            let pts: usize = ids
                                .iter()
                                .map(|&id| if self.closed[id] { self.now[id].len() } else { self.now[id].len() - 1 })
                                .sum();
                            lower += pts + 1;
                        }
                    }
                    if lower > max_v {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[cfg(test)]
    fn crossing(&self, served: &dyn Fn(Point) -> Point, near: f64) -> Vec<usize> {
        let served_chains: Vec<Vec<Point>> = self.now.iter().map(|c| c.iter().map(|&p| served(p)).collect()).collect();
        self.crossing_served(&served_chains, near)
    }

    fn crossing_served(&self, served_chains: &[Vec<Point>], near: f64) -> Vec<usize> {
        #[derive(Clone, Copy)]
        struct SweepSeg {
            x0: i64,
            x1_pad: i64,
            y0: i64,
            y1: i64,
            chain: usize,
            idx: usize,
            a: Point,
            b: Point,
        }
        let pad = near.max(0.0).ceil() as i64;
        let near2 = near * near;
        // 1D X-sweep-line sorted by `x0`: for `s < t`, `s.x0 <= t.x0`, so the X
        // intervals are within `pad` iff `t.x0 <= s.x1_pad`; every candidate pair
        // is visited at most once with zero bucket-map or dedup-set allocations.
        let mut segments: Vec<SweepSeg> = Vec::new();
        for (id, c) in served_chains.iter().enumerate() {
            let n = c.len();
            let count = if self.closed[id] { n } else { n - 1 };
            for k in 0..count {
                let a = c[k];
                let b = c[(k + 1) % n];
                segments.push(SweepSeg {
                    x0: a[0].min(b[0]),
                    x1_pad: a[0].max(b[0]) + pad,
                    y0: a[1].min(b[1]),
                    y1: a[1].max(b[1]),
                    chain: id,
                    idx: k,
                    a,
                    b,
                });
            }
        }
        segments.sort_unstable_by_key(|s| s.x0);
        let mut bad = vec![false; served_chains.len()];
        let close = |p: Point, a: Point, b: Point| p != a && p != b && distance2(p, a, b) < near2;
        for s in 0..segments.len() {
            let seg_s = segments[s];
            let (cs, ks, a, b) = (seg_s.chain, seg_s.idx, seg_s.a, seg_s.b);
            let ay0_pad = seg_s.y0 - pad;
            let ay1_pad = seg_s.y1 + pad;
            for &seg_t in &segments[s + 1..] {
                if seg_t.x0 > seg_s.x1_pad {
                    break;
                }
                let (ct, kt, c, d) = (seg_t.chain, seg_t.idx, seg_t.a, seg_t.b);
                if bad[cs] && bad[ct] {
                    continue;
                }
                if seg_t.y1 < ay0_pad || seg_t.y0 > ay1_pad {
                    continue;
                }
                let shared = if a == c || a == d {
                    Some(a)
                } else if b == c || b == d {
                    Some(b)
                } else {
                    None
                };
                let ok = match shared {
                    Some(o) => {
                        let p = if a == o { b } else { a };
                        let q = if c == o { d } else { c };
                        let legal = if cs == ct {
                            let n = served_chains[cs].len();
                            (ks + 1) % n == kt || (kt + 1) % n == ks
                        } else {
                            true
                        };
                        legal && !(cross(o, p, q) == 0 && (p[0] - o[0]) * (q[0] - o[0]) + (p[1] - o[1]) * (q[1] - o[1]) > 0)
                    }
                    None => !meet(a, b, c, d),
                };
                let ok = ok && (cs == ct || near <= 0.0 || !(close(a, c, d) || close(b, c, d) || close(c, a, b) || close(d, a, b)));
                if !ok {
                    bad[cs] = true;
                    bad[ct] = true;
                }
            }
        }
        (0..bad.len()).filter(|&id| bad[id]).collect()
    }
}

/// Twice the signed area of a key-encoded ring without allocating.
fn area2_keys(ring: &[Key]) -> i64 {
    let Some(&first) = ring.first() else { return 0 };
    let o = unkey(first);
    let n = ring.len();
    let mut sum = 0i64;
    let mut a = o;
    for k in 0..n {
        let b = unkey(ring[(k + 1) % n]);
        sum += (a[0] - o[0]) * (b[1] - o[1]) - (b[0] - o[0]) * (a[1] - o[1]);
        a = b;
    }
    sum
}

/// Twice the signed area: positive anticlockwise (from the first point, so
/// lattice coordinates' products stay small).
fn area2(ring: &[Point]) -> i64 {
    let Some(&o) = ring.first() else { return 0 };
    (0..ring.len())
        .map(|k| {
            let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
            (a[0] - o[0]) * (b[1] - o[1]) - (b[0] - o[0]) * (a[1] - o[1])
        })
        .sum()
}

/// Squared distance from `p` to segment `ab`.
#[inline]
fn distance2(p: Point, a: Point, b: Point) -> f64 {
    let (ab, ap) = ([(b[0] - a[0]) as f64, (b[1] - a[1]) as f64], [(p[0] - a[0]) as f64, (p[1] - a[1]) as f64]);
    let len2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if len2 > 0.0 {
        ((ap[0] * ab[0] + ap[1] * ab[1]) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = ap[0] - t * ab[0];
    let dy = ap[1] - t * ab[1];
    dx * dx + dy * dy
}

fn cross(o: Point, a: Point, b: Point) -> i64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

/// Drop points in the middle of a straight run (a chain's ends stay).
fn straighten(points: &[Point], closed: bool) -> Vec<Point> {
    let n = points.len();
    let keep = |k: usize| {
        if !closed && (k == 0 || k == n - 1) {
            return true;
        }
        cross(points[(k + n - 1) % n], points[k], points[(k + 1) % n]) != 0
    };
    let out: Vec<Point> = (0..n).filter(|&k| keep(k)).map(|k| points[k]).collect();
    if closed && out.len() < 3 { points.to_vec() } else { out }
}

/// Douglas-Peucker: a stretch is replaced by a straight line when every
/// point it skips lies within `tolerance` of it. A chain's ends stay; a whole
/// ring keeps its first point and the farthest from it.
fn simplify(points: &[Point], closed: bool, tolerance: f64) -> Vec<Point> {
    let n = points.len();
    if n < 3 || tolerance <= 0.0 {
        return points.to_vec();
    }
    let d2 = |a: Point, b: Point| ((a[0] - b[0]).pow(2) + (a[1] - b[1]).pow(2)) as f64;
    let mut keep = vec![false; n + 1];
    keep[0] = true;
    let mut stack = Vec::new();
    // Indices past n - 1 wrap round a whole ring.
    let at = |k: usize| points[k % n];
    if closed {
        let far = (1..n).max_by(|&a, &b| d2(points[0], points[a]).total_cmp(&d2(points[0], points[b]))).unwrap();
        keep[far] = true;
        stack.push((0, far));
        stack.push((far, n));
    } else {
        keep[n - 1] = true;
        stack.push((0, n - 1));
    }
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (pa, pb) = (at(a), at(b));
        let len = d2(pa, pb).sqrt();
        let off = |k: usize| {
            if len == 0.0 {
                d2(pa, at(k)).sqrt()
            } else {
                cross(pa, pb, at(k)).abs() as f64 / len
            }
        };
        let far = (a + 1..b).max_by(|&x, &y| off(x).total_cmp(&off(y))).unwrap();
        if off(far) > tolerance {
            keep[far] = true;
            stack.push((a, far));
            stack.push((far, b));
        }
    }
    (0..n).filter(|&k| keep[k]).map(|k| points[k]).collect()
}

/// Whether segments ab and cd share any point.
fn meet(a: Point, b: Point, c: Point, d: Point) -> bool {
    let on = |p: Point, q: Point, r: Point| q[0] >= p[0].min(r[0]) && q[0] <= p[0].max(r[0]) && q[1] >= p[1].min(r[1]) && q[1] <= p[1].max(r[1]);
    let (d1, d2, d3, d4) = (
        cross(c, d, a).signum(),
        cross(c, d, b).signum(),
        cross(a, b, c).signum(),
        cross(a, b, d).signum(),
    );
    (d1 * d2 < 0 && d3 * d4 < 0) || (d1 == 0 && on(c, a, d)) || (d2 == 0 && on(c, b, d)) || (d3 == 0 && on(a, c, b)) || (d4 == 0 && on(a, d, b))
}

fn bounds(ring: &[Point]) -> [i64; 4] {
    ring.iter().fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |b, p| {
        [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])]
    })
}

/// Whether `p`, not on the ring, is inside it (crossings of a ray east).
fn contains(ring: &[Point], p: Point) -> bool {
    let mut inside = false;
    for k in 0..ring.len() {
        let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let num = (a[0] - p[0]) * (b[1] - a[1]) + (p[1] - a[1]) * (b[0] - a[0]);
            if (num > 0) == (b[1] > a[1]) {
                inside = !inside;
            }
        }
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPE: Shape = Shape {
        cell: 30.0,
        buffer: 100.0,
        speed: 5.0,
        tolerance: 20.0,
        max_vertices: 2500,
        min_hole: 10_000.0,
    };

    /// Points every 10 m along a line from `a` to `b` (metres east and north of
    /// 38.6 N, 90.2 W), their time growing from `t` at `speed` metres a second.
    fn line(a: [f64; 2], b: [f64; 2], t: f32, speed: f32) -> Vec<([f64; 2], f32)> {
        let len = (b[0] - a[0]).hypot(b[1] - a[1]);
        let n = (len / 10.0).ceil().max(1.0) as usize;
        (0..=n)
            .map(|k| {
                let f = k as f64 / n as f64;
                let (x, y) = (a[0] + f * (b[0] - a[0]), a[1] + f * (b[1] - a[1]));
                (lng_lat(x, y), t + (f * len) as f32 / speed)
            })
            .collect()
    }

    fn lng_lat(x: f64, y: f64) -> [f64; 2] {
        [-90.2 + x / (M_PER_DEG * 38.6f64.to_radians().cos()), 38.6 + y / M_PER_DEG]
    }

    fn draw(lines: &[Vec<([f64; 2], f32)>], bands: &[f32], shape: &Shape) -> Vec<Vec<Polygon>> {
        let mut points = Vec::new();
        let mut runs = Vec::new();
        for l in lines {
            runs.push(points.len()..points.len() + l.len());
            points.extend_from_slice(l);
        }
        areas(&points, &runs, &[], bands, shape)
    }

    fn inside_ring(r: &[[f64; 2]], p: [f64; 2]) -> bool {
        let mut inside = false;
        for w in r.windows(2) {
            let (a, b) = (w[0], w[1]);
            if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) {
                inside = !inside;
            }
        }
        inside
    }

    fn inside(polygons: &[Polygon], p: [f64; 2]) -> bool {
        polygons
            .iter()
            .any(|poly| inside_ring(&poly[0], p) && !poly[1..].iter().any(|r| inside_ring(r, p)))
    }

    fn signed(ring: &Ring) -> f64 {
        ring.windows(2).map(|w| w[0][0] * w[1][1] - w[1][0] * w[0][1]).sum::<f64>() / 2.0
    }

    fn check(polygons: &[Polygon]) {
        for polygon in polygons {
            for (k, ring) in polygon.iter().enumerate() {
                assert!(ring.len() >= 4 && ring[0] == *ring.last().unwrap(), "closed");
                assert!(
                    if k == 0 { signed(ring) > 0.0 } else { signed(ring) < 0.0 },
                    "outer anticlockwise, holes clockwise"
                );
            }
        }
    }

    /// Witnesses on a 7 m lattice over the area: every one in a shorter band is in the longer.
    fn nested(shorter: &[Polygon], longer: &[Polygon]) {
        let pts: Vec<[f64; 2]> = shorter.iter().flatten().flatten().copied().collect();
        let (x0, x1) = pts.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p[0]), b.max(p[0])));
        let (y0, y1) = pts.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p[1]), b.max(p[1])));
        let step = 7.0 / M_PER_DEG;
        let mut tried = 0;
        let mut y = y0;
        while y <= y1 {
            let mut x = x0;
            while x <= x1 {
                if inside(shorter, [x, y]) {
                    tried += 1;
                    assert!(inside(longer, [x, y]), "{x},{y} is in the shorter band only");
                }
                x += step;
            }
            y += step;
        }
        assert!(tried > 50, "{tried} witnesses");
    }

    /// `Grid::nearest` as it was: every node of the square round a point.
    fn nearest_by_square(grid: &Grid, nearest: &mut [(f32, f32)], p: [f64; 2], t: f32) {
        let r = grid.shape.buffer / grid.cell;
        let (ci, cj) = (p[0].floor() as i64, p[1].floor() as i64);
        let n = r.ceil() as i64 + 1;
        for j in (cj - n).max(0)..=(cj + n).min(grid.h as i64 - 1) {
            for i in (ci - n).max(0)..=(ci + n).min(grid.w as i64 - 1) {
                let (ex, ey) = (i as f64 + 0.5 - p[0], j as f64 + 0.5 - p[1]);
                let d2 = (ex * ex + ey * ey) as f32;
                if d2 <= (r * r) as f32 {
                    let slot = &mut nearest[j as usize * grid.w + i as usize];
                    if d2 < slot.0 || (d2 == slot.0 && t < slot.1) {
                        *slot = (d2, t);
                    }
                }
            }
        }
    }

    #[test]
    fn each_point_once_and_the_circle_alone_draw_the_same_nodes() {
        // A street grid: every inner junction ends four stretches, so is in four runs.
        let mut lines = Vec::new();
        for k in 0..5 {
            let at = f64::from(k) * 150.0;
            for (a, b) in [
                ([at, 0.0], [at, 150.0]),
                ([at, 150.0], [at, 300.0]),
                ([0.0, at], [150.0, at]),
                ([150.0, at], [300.0, at]),
            ] {
                lines.push(line(a, b, (a[0] + a[1]) as f32 / 4.0, 5.0));
            }
        }
        let (mut points, mut runs) = (Vec::new(), Vec::new());
        for l in &lines {
            runs.push(points.len()..points.len() + l.len());
            points.extend_from_slice(l);
        }
        // Points beside, some on the streets' own.
        let beside: Vec<[f64; 2]> = (0..40)
            .map(|k| lng_lat(f64::from(k) * 9.7 - 50.0, 320.0))
            .chain(points.iter().step_by(7).map(|p| p.0))
            .collect();
        let once = splats(&points, &runs, &beside);
        let mut all: Vec<([f64; 2], f32)> = runs.iter().flat_map(|r| points[r.clone()].iter().copied()).collect();
        all.extend(beside.iter().map(|&p| (p, f32::INFINITY)));
        assert!(once.len() < all.len(), "{} of {} points drawn", once.len(), all.len());
        for shape in [
            SHAPE,
            Shape { cell: 25.0, ..SHAPE },
            Shape {
                cell: 10.0,
                buffer: 50.0,
                ..SHAPE
            },
            Shape {
                cell: 7.3,
                buffer: 61.0,
                ..SHAPE
            },
            Shape {
                cell: 45.0,
                buffer: 45.0,
                ..SHAPE
            },
        ] {
            let drawn = Grid::new(&points, &runs, &once, 400.0, &shape, 1.0, &|| false).unwrap();
            let before = Grid::new(&points, &runs, &all, 400.0, &shape, 1.0, &|| false).unwrap();
            let bounds = Bounds::compute(&points, &runs, 400.0, &|| false).unwrap();
            let mut scratch = GridScratch::default();
            let exact = Grid::build(
                &points,
                &runs,
                &beside,
                &bounds,
                f32::NEG_INFINITY,
                400.0,
                &shape,
                1.0,
                1,
                &mut scratch,
                &|| false,
                None,
            )
            .unwrap();
            let exact_par = Grid::build(
                &points,
                &runs,
                &beside,
                &bounds,
                f32::NEG_INFINITY,
                400.0,
                &shape,
                1.0,
                4,
                &mut scratch,
                &|| false,
                Some(&|| false),
            )
            .unwrap();
            assert!(drawn.time.iter().zip(&before.time).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert!(exact.time.iter().zip(&before.time).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert!(exact_par.time.iter().zip(&before.time).all(|(a, b)| a.to_bits() == b.to_bits()));
            // Each point alone, against the square, wherever it falls in a cell.
            let reach = Reach::new(shape.buffer / drawn.cell);
            let empty = (f32::INFINITY, f32::INFINITY);
            let (mut circle, mut square) = (vec![empty; drawn.time.len()], vec![empty; drawn.time.len()]);
            let mut alone = |p: [f64; 2]| {
                drawn.nearest(&mut circle, p, 1.0, &reach);
                nearest_by_square(&drawn, &mut square, p, 1.0);
                let mut reached = 0;
                for (a, b) in circle.iter_mut().zip(&mut square) {
                    assert!(a.0.to_bits() == b.0.to_bits() && a.1.to_bits() == b.1.to_bits(), "{p:?}");
                    reached += usize::from(a.0.is_finite());
                    (*a, *b) = (empty, empty);
                }
                assert!(reached > 0);
            };
            let mut state = 11u64;
            for k in 0..300 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let f = (state >> 11) as f64 / (1u64 << 53) as f64;
                alone([5.0 + f64::from(k % 17) + f, 5.0 + f64::from(k / 17) * 0.37 + (f * 7.0).fract()]);
            }
            // On the lattice of quarter cells, where nodes fall right on the circle.
            for k in 0..144 {
                alone([6.0 + f64::from(k % 12) * 0.25, 6.0 + f64::from(k / 12) * 0.25]);
            }
        }
    }

    #[test]
    fn a_street_in_time_is_inside_and_the_edge_stays_close() {
        let street = line([0.0, 0.0], [2000.0, 0.0], 0.0, 5.0);
        let bands = draw(std::slice::from_ref(&street), &[100.0, 400.0], &SHAPE);
        for (b, &t) in bands.iter().zip(&[100.0f32, 400.0]) {
            assert_eq!(b.len(), 1);
            check(b);
            for (p, time) in &street {
                if *time <= t {
                    assert!(inside(b, *p), "{p:?} at {time} s is in the {t} s band");
                }
            }
            // The far end of the band: at most about a cell and the tolerance past the last point in time.
            let east = b[0][0].iter().map(|p| p[0]).fold(f64::MIN, f64::max);
            let reach = (east - (-90.2)) * M_PER_DEG * 38.6f64.to_radians().cos();
            // The last piece (10 m), its square and one more round it, half a cell, the tolerance.
            assert!(reach <= f64::from(t) * 5.0 + 10.0 + 3.0 * 30.0 + 20.0 + 1.0, "{t} s band reaches {reach} m");
        }
        nested(&bands[0], &bands[1]);
        // Well inside, the street is widened by the buffer either side.
        let lat: Vec<f64> = bands[1][0][0]
            .iter()
            .filter(|p| (p[0] + 90.2).abs() * M_PER_DEG < 200.0)
            .map(|p| p[1])
            .collect();
        let span = (lat.iter().cloned().fold(f64::MIN, f64::max) - lat.iter().cloned().fold(f64::MAX, f64::min)) * M_PER_DEG;
        assert!((160.0..=300.0).contains(&span), "a buffer either side: {span} m");
    }

    #[test]
    fn a_block_ring_keeps_its_middle_as_a_hole_and_small_blocks_fill() {
        let square = |s: f64| {
            vec![
                line([0.0, 0.0], [s, 0.0], 0.0, 1e9),
                line([s, 0.0], [s, s], 0.0, 1e9),
                line([s, s], [0.0, s], 0.0, 1e9),
                line([0.0, s], [0.0, 0.0], 0.0, 1e9),
            ]
        };
        let big = draw(&square(1000.0), &[10.0], &SHAPE);
        assert_eq!(big[0].len(), 1);
        assert_eq!(big[0][0].len(), 2, "a lake in the middle stays out");
        check(&big[0]);
        let small = draw(&square(150.0), &[10.0], &SHAPE);
        assert_eq!(small[0][0].len(), 1, "a block's middle fills in");
    }

    #[test]
    fn bands_nest_through_shared_and_separate_outlines() {
        // A grid of streets timed outwards from a corner, a river, and a far piece.
        let mut lines = Vec::new();
        for k in 0..12 {
            let d = f64::from(k) * 180.0;
            lines.push(line([0.0, d], [2000.0, d], d as f32 / 5.0, 4.0));
            lines.push(line([d, 0.0], [d, 2000.0], d as f32 / 5.0, 6.0));
        }
        lines.push(line([0.0, 3000.0], [800.0, 3000.0], 200.0, 5.0));
        let bands = draw(&lines, &[200.0, 300.0, 450.0], &SHAPE);
        for b in &bands {
            check(b);
        }
        nested(&bands[0], &bands[1]);
        nested(&bands[1], &bands[2]);
    }

    #[test]
    fn two_points_25_m_apart_nest() {
        // Edge case: two timed points 25 m apart, each in its own run.
        let points = [([-90.2, 38.6], 0.0), ([-90.2, 38.60022483025316], 100.0)];
        let a = areas(&points, &[0..1, 1..2], &[], &[60.0, 120.0], &SHAPE);
        check(&a[0]);
        check(&a[1]);
        nested(&a[0], &a[1]);
    }

    #[test]
    fn simplified_outlines_never_cross_and_big_areas_stay_small() {
        // Streets 150 m apart, wiggling: their outlines run close.
        let mut lines = Vec::new();
        for k in 0..40 {
            let x = f64::from(k) * 50.0;
            let wiggle = if k % 2 == 0 { 30.0 } else { -30.0 };
            lines.push(line([x, wiggle], [x + 50.0, -wiggle], 10.0, 1e9));
            lines.push(line([x, 400.0 + wiggle], [x + 50.0, 400.0 - wiggle], 20.0, 1e9));
        }
        for shape in [SHAPE, Shape { tolerance: 200.0, ..SHAPE }, Shape { max_vertices: 10, ..SHAPE }] {
            let bands = draw(&lines, &[15.0, 25.0], &shape);
            for polygons in &bands {
                check(polygons);
                let rings: Vec<Vec<Point>> = polygons
                    .iter()
                    .flatten()
                    .map(|r| {
                        r[..r.len() - 1]
                            .iter()
                            .map(|p| [(p[0] * 1e6).round() as i64, (p[1] * 1e6).round() as i64])
                            .collect()
                    })
                    .collect();
                let o = Outline {
                    drawn: rings.clone(),
                    now: rings.clone(),
                    closed: vec![true; rings.len()],
                    rings: vec![(0..rings.len()).map(|k| vec![k]).collect()],
                };
                assert!(o.crossing(&|p| p, 0.0).is_empty());
            }
            nested(&bands[0], &bands[1]);
        }
    }

    #[test]
    fn the_antimeridian_cuts_and_the_poles_stop() {
        let east = |x: f64| [179.9998 + x / M_PER_DEG, 0.0];
        let street: Vec<([f64; 2], f32)> = (0..=40).map(|k| (east(f64::from(k) * 5.0 - 100.0), 0.0)).collect();
        let a = areas(&street, std::slice::from_ref(&(0..street.len())), &[], &[60.0], &SHAPE);
        check(&a[0]);
        assert!(a[0].len() >= 2, "a piece each side");
        assert!(a[0].iter().flatten().flatten().all(|p| (-180.0..=180.0).contains(&p[0])));
        for (p, _) in &street {
            let q = [if p[0] > 180.0 { p[0] - 360.0 } else { p[0] }, p[1]];
            assert!(inside(&a[0], q) || (q[0].abs() - 180.0).abs() < 1e-9, "{q:?}");
        }
        let polar = [([0.0, 89.9999], 0.0)];
        let p = areas(&polar, std::slice::from_ref(&(0..1)), &[], &[60.0], &SHAPE);
        check(&p[0]);
        assert!(p[0].iter().flatten().flatten().all(|q| q[1] <= 90.0));
        assert!(inside(&p[0], [0.0, 89.9999]));
    }

    #[test]
    fn crossing_chains_are_caught() {
        let outline = |rings: Vec<Vec<Point>>| Outline {
            drawn: rings.clone(),
            now: rings.clone(),
            closed: vec![true; rings.len()],
            rings: vec![(0..rings.len()).map(|k| vec![k]).collect()],
        };
        let a: Vec<Point> = vec![[0, 0], [10, 0], [10, 10], [0, 10]];
        let b: Vec<Point> = vec![[5, 5], [15, 5], [15, 15], [5, 15]];
        assert!(!outline(vec![a.clone(), b]).crossing(&|p| p, 0.0).is_empty());
        let c: Vec<Point> = vec![[2, 2], [2, 4], [4, 4], [4, 2]];
        assert!(outline(vec![a.clone(), c]).crossing(&|p| p, 0.0).is_empty());
        let bow: Vec<Point> = vec![[0, 0], [10, 10], [10, 0], [0, 10]];
        assert!(!outline(vec![bow]).crossing(&|p| p, 0.0).is_empty());
        assert!(contains(&a, [5, 5]) && !contains(&a, [15, 5]));
        // A point barely off a side goes; a corner stays.
        let square: Vec<Point> = vec![[0, 0], [100, 0], [100, 100], [50, 101], [0, 100]];
        let s = simplify(&square, true, 5.0);
        assert_eq!(s, vec![[0, 0], [100, 0], [100, 100], [0, 100]]);
    }

    #[test]
    fn keymap_insert_grow_overwrite_and_take() {
        let mut m = KeyMap::new();
        assert_eq!(m.take(key([0, 0])), None);
        for i in 0..600i64 {
            let k = key([i * 2 + 1, i * 3 + 2]);
            let v = key([i * 2 + 2, i * 3 + 3]);
            m.insert(k, v);
        }
        // Overwrite an existing entry and verify count stays 600.
        let k0 = key([1, 2]);
        let v0_new = key([42, 99]);
        m.insert(k0, v0_new);
        let keys = m.keys();
        assert_eq!(keys.len(), 600);
        assert_eq!(m.take(k0), Some(v0_new));
        assert_eq!(m.take(k0), None);
        for i in 1..600i64 {
            let k = key([i * 2 + 1, i * 3 + 2]);
            let v = key([i * 2 + 2, i * 3 + 3]);
            assert_eq!(m.take(k), Some(v));
            assert_eq!(m.take(k), None);
        }
    }

    #[test]
    fn min_window_1d_and_vertical_match_bruteforce() {
        let mut deque = VecDeque::new();
        for len in [1usize, 2, 3, 7, 19] {
            let src: Vec<f32> = (0..len).map(|i| if i % 4 == 1 { f32::INFINITY } else { ((i * 7 + 3) % 13) as f32 }).collect();
            for m in [0usize, 1, 2, 5] {
                let mut got = vec![0.0; len];
                min_window_1d(&src, &mut got, m, &mut deque);
                for (i, &g) in got.iter().enumerate() {
                    let lo = i.saturating_sub(m + 1);
                    let hi = (i + m).min(len - 1);
                    let want = src[lo..=hi].iter().copied().fold(f32::INFINITY, f32::min);
                    assert_eq!(g.to_bits(), want.to_bits(), "1d len={len} m={m} i={i}");
                }
            }
        }
        for h in [1usize, 2, 3, 8] {
            let w = 9;
            let src: Vec<f32> = (0..w * h).map(|k| ((k * 11 + 5) % 17) as f32).collect();
            for m in [0usize, 1, 2, 4] {
                let mut got = vec![0.0; w * h];
                min_window_vertical(&src, &mut got, w, h, m);
                for j in 0..h {
                    let y0 = j.saturating_sub(m + 1);
                    let y1 = (j + m).min(h - 1);
                    for i in 0..w {
                        let want = (y0..=y1).map(|y| src[y * w + i]).fold(f32::INFINITY, f32::min);
                        assert_eq!(got[j * w + i].to_bits(), want.to_bits(), "vert h={h} m={m} ({i},{j})");
                    }
                }
            }
        }
    }

    #[test]
    fn dilate_chebyshev_bits_and_manhattan_dist_match_bruteforce() {
        let get_bit = |bits: &[u64], words: usize, i: usize, j: usize| (bits[j * words + (i >> 6)] >> (i & 63)) & 1 != 0;
        for w in [1usize, 63, 64, 65, 130] {
            let h = 11usize;
            let words = w.div_ceil(64);
            let mut src = vec![0u64; h * words];
            // Seed sparse points across word boundaries and corners.
            let seeds: Vec<(usize, usize)> = [(0, 0), (w - 1, h - 1), (w / 2, h / 2), (63.min(w - 1), 2), (64.min(w - 1), 7)]
                .into_iter()
                .collect();
            for &(si, sj) in &seeds {
                src[sj * words + (si >> 6)] |= 1u64 << (si & 63);
            }
            let mut dst = vec![0u64; h * words];
            let mut h_bits = vec![0u64; h * words];
            for n in [0usize, 1, 2, 5, 32, 33, 65] {
                dilate_chebyshev_bits(&src, &mut dst, &mut h_bits, w, h, n);
                for j in 0..h {
                    for i in 0..w {
                        let want = seeds.iter().any(|&(si, sj)| i.abs_diff(si).max(j.abs_diff(sj)) <= n);
                        assert_eq!(get_bit(&dst, words, i, j), want, "dilate w={w} n={n} ({i},{j})");
                    }
                }
            }
            // Verify manhattan_dist against brute-force L1 distance capped at `cap` (1t & 4t).
            let cap = 7u8;
            let inf = cap + 1;
            let mut h_buf = vec![0u8; w * h];
            for threads in [1usize, 4] {
                let mut out = vec![0u8; w * h];
                manhattan_dist(&src, &mut out, &mut h_buf, w, h, cap, threads);
                for j in 0..h {
                    for i in 0..w {
                        let want = seeds
                            .iter()
                            .map(|&(si, sj)| (i.abs_diff(si) + j.abs_diff(sj)).min(inf as usize) as u8)
                            .min()
                            .unwrap_or(inf);
                        assert_eq!(out[j * w + i], want, "l1 w={w} t={threads} ({i},{j})");
                    }
                }
            }
        }
    }

    #[test]
    fn areas_until_parallel_matches_sequential_bit_for_bit() {
        // Large enough multi-band grid with holes, `beside` barrier, and `max_vertices` retry.
        let mut points = Vec::new();
        let mut runs = Vec::new();
        for k in 0..=14 {
            let d = f64::from(k) * 150.0;
            for l in [
                line([0.0, d], [2100.0, d], d as f32 / 5.0, 5.0),
                line([d, 0.0], [d, 2100.0], d as f32 / 5.0, 5.0),
            ] {
                let start = points.len();
                points.extend(l);
                runs.push(start..points.len());
            }
        }
        let beside: Vec<[f64; 2]> = line([0.0, 2220.0], [2100.0, 2220.0], 0.0, 5.0).into_iter().map(|(p, _)| p).collect();
        let bands = [200.0, 350.0, 500.0];
        for shape in [SHAPE, Shape { max_vertices: 40, ..SHAPE }] {
            let seq = areas_until(&points, &runs, &beside, &bands, &shape, &|| false);
            let par = areas_until_parallel(&points, &runs, &beside, &bands, &shape, 4, &|| false);
            assert_eq!(seq.len(), par.len());
            for (b_seq, b_par) in seq.iter().zip(&par) {
                assert_eq!(b_seq, b_par);
                check(b_par);
            }
            nested(&par[0], &par[1]);
            nested(&par[1], &par[2]);
        }
    }

    #[test]
    fn antimeridian_cancel_during_second_view_returns_empty_bands() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let east = |x: f64| [179.9998 + x / M_PER_DEG, 0.0];
        let street: Vec<([f64; 2], f32)> = (0..=40).map(|k| (east(f64::from(k) * 5.0 - 100.0), 0.0)).collect();
        let run = 0..street.len();
        let runs = std::slice::from_ref(&run);
        let bands = [30.0f32, 60.0];

        // Count every `stop()` poll across the 2-view antimeridian draw, and verify
        // the uncancelled run produces pieces on both sides of the antimeridian.
        let total_polls = AtomicUsize::new(0);
        let full = areas_until(&street, runs, &[], &bands, &SHAPE, &|| {
            total_polls.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert!(full[0].len() >= 2 && full[1].len() >= 2, "expected 2-view antimeridian polygons");
        let n_polls = total_polls.load(Ordering::Relaxed);
        assert!(n_polls >= 4, "expected polls across both views, got {n_polls}");

        // Flipping `stop()` at ANY poll (including inside view 1's `all_rings` / `view_areas`)
        // must return empty bands rather than a half-isochrone from view 0.
        for trigger in 1..=n_polls {
            let calls = AtomicUsize::new(0);
            let tripped = AtomicBool::new(false);
            let stop = || {
                if tripped.load(Ordering::Relaxed) || calls.fetch_add(1, Ordering::Relaxed) + 1 >= trigger {
                    tripped.store(true, Ordering::Relaxed);
                    true
                } else {
                    false
                }
            };
            let seq = areas_until(&street, runs, &[], &bands, &SHAPE, &stop);
            assert!(
                seq.iter().all(Vec::is_empty),
                "sequential trigger={trigger}/{n_polls} leaked partial antimeridian bands: {:?}",
                seq.iter().map(Vec::len).collect::<Vec<_>>()
            );

            calls.store(0, Ordering::Relaxed);
            tripped.store(false, Ordering::Relaxed);
            let par = areas_until_parallel(&street, runs, &[], &bands, &SHAPE, 2, &stop);
            assert!(
                par.iter().all(Vec::is_empty),
                "parallel trigger={trigger}/{n_polls} leaked partial antimeridian bands: {:?}",
                par.iter().map(Vec::len).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn bounds_compute_honors_stop_on_single_point_runs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let points: Vec<([f64; 2], f32)> = (0..10_000).map(|i| ([-90.2 + f64::from(i) * 1e-6, 38.6], 10.0)).collect();
        let runs: Vec<Range<usize>> = (0..points.len()).map(|i| i..i + 1).collect();
        let polls = AtomicUsize::new(0);
        let res = Bounds::compute(&points, &runs, 60.0, &|| {
            polls.fetch_add(1, Ordering::Relaxed);
            true
        });
        assert!(res.is_none());
        assert_eq!(polls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn crossing_served_clamps_negative_near() {
        let outline = |rings: Vec<Vec<Point>>| Outline {
            drawn: rings.clone(),
            now: rings.clone(),
            closed: vec![true; rings.len()],
            rings: vec![(0..rings.len()).map(|k| vec![k]).collect()],
        };
        let a: Vec<Point> = vec![[0, 0], [10, 0], [10, 10], [0, 10]];
        let b: Vec<Point> = vec![[5, 5], [15, 5], [15, 15], [5, 15]];
        assert_eq!(outline(vec![a.clone(), b]).crossing(&|p| p, -100.0), vec![0, 1]);
        // Non-crossing nearby chains stay clean when `near <= 0.0`.
        let c: Vec<Point> = vec![[11, 0], [20, 0], [20, 10], [11, 10]];
        assert!(outline(vec![a, c]).crossing(&|p| p, -10.0).is_empty());
    }
}
