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

use std::collections::{HashMap, HashSet};
use std::ops::Range;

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

fn key(p: Point) -> Key {
    (p[0] << 32) | p[1]
}

fn unkey(k: Key) -> Point {
    [k >> 32, k & 0xffff_ffff]
}

/// Each band's area (a MultiPolygon's polygons, largest first), from timed
/// points: `points[run]` for each run are consecutive points along a street
/// (a run of one is a lone point). Times are seconds; a point counts for
/// every band at or above its time. `beside` are points on streets nobody
/// reaches in time.
pub fn areas(points: &[([f64; 2], f32)], runs: &[Range<usize>], beside: &[[f64; 2]], bands: &[f32], shape: &Shape) -> Vec<Vec<Polygon>> {
    areas_until(points, runs, beside, bands, shape, &|| false)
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
    let mut times: Vec<f32> = bands.iter().copied().filter(|b| b.is_finite()).collect();
    times.sort_by(f32::total_cmp);
    times.dedup();
    if times.is_empty() {
        return vec![Vec::new(); bands.len()];
    }
    let longest = times.last().copied().unwrap_or(0.0);
    let mut found: Vec<Vec<Polygon>> = vec![Vec::new(); times.len()];
    let splats = splats(points, runs, beside);
    for scale in [1.0, 1.5, 2.25, 3.375, 5.0625] {
        found = vec![Vec::new(); times.len()];
        if stop() {
            return vec![Vec::new(); bands.len()];
        }
        let Some(grid) = Grid::new(points, runs, &splats, longest, shape, scale, stop) else {
            break;
        };
        for view in &grid.views {
            if stop() {
                return vec![Vec::new(); bands.len()];
            }
            for (k, polygons) in grid.view_areas(view, &times, stop).into_iter().enumerate() {
                found[k].extend(polygons);
            }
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
        // What counts: points in time, and both ends of a stretch in time.
        let mut used = vec![false; points.len()];
        for run in runs {
            for k in run.clone() {
                if k % 4096 == 0 && stop() {
                    return None;
                }
                if points[k].1 <= longest {
                    used[k] = true;
                    if k + 1 < run.end {
                        used[k + 1] = true;
                    }
                    if k > run.start {
                        used[k - 1] = true;
                    }
                }
            }
        }
        let first = points.iter().zip(&used).find(|(_, u)| **u)?.0.0;
        let unwrap = |p: [f64; 2]| [first[0] + crate::geo::longitude_delta(first[0], p[0]), p[1]];
        let (mut lo, mut hi) = (unwrap(first), unwrap(first));
        for (p, _) in points.iter().zip(&used).filter(|(_, u)| **u).map(|(p, _)| p) {
            let q = unwrap(*p);
            lo = [lo[0].min(q[0]), lo[1].min(q[1])];
            hi = [hi[0].max(q[0]), hi[1].max(q[1])];
        }
        let cos = ((lo[1] + hi[1]) / 2.0).to_radians().cos().max(0.01);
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
        let mut grid = Grid {
            origin: [origin_lng, origin_lat],
            dx,
            dy,
            w,
            h,
            time: vec![f32::INFINITY; w * h],
            rows,
            views,
            cell,
            shape,
        };
        let at = |p: [f64; 2]| {
            let q = unwrap(p);
            [(q[0] - origin_lng) / dx, (q[1] - origin_lat) / dy]
        };
        for run in runs {
            for k in run.clone() {
                if k % 4096 == 0 && stop() {
                    return None;
                }
                let (p, t) = points[k];
                let (q, u) = if k + 1 < run.end { points[k + 1] } else { (p, t) };
                let tmin = t.min(u);
                if tmin <= longest {
                    grid.cover(at(p), at(q), tmin);
                }
            }
        }
        // The nearest street point to each node, in cells squared, and its time.
        let mut nearest = vec![(f32::INFINITY, f32::INFINITY); w * h];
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

    fn set(&mut self, i: i64, j: i64, t: f32) {
        if i >= 0 && j >= 0 && (i as usize) < self.w && (j as usize) < self.h {
            let n = &mut self.time[j as usize * self.w + i as usize];
            *n = n.min(t);
        }
    }

    /// Every node of every square a stretch from `a` to `b` (grid units) can
    /// pass through (the squares round both ends and between them), and of
    /// the squares round those out to the tolerance: a point on the stretch is
    /// then more than the tolerance inside the band's outline, so simplifying
    /// it can't leave the point out.
    fn cover(&mut self, a: [f64; 2], b: [f64; 2], t: f32) {
        // Node (i, j) sits at (i + 0.5, j + 0.5); square (i, j) spans nodes i..=i+1, j..=j+1.
        let sq = |v: f64| (v - 0.5).floor() as i64;
        let m = (self.shape.tolerance / self.cell).ceil() as i64;
        let (i0, i1) = (sq(a[0].min(b[0])) - m, sq(a[0].max(b[0])) + 1 + m);
        let (j0, j1) = (sq(a[1].min(b[1])) - m, sq(a[1].max(b[1])) + 1 + m);
        for j in j0..=j1 {
            for i in i0..=i1 {
                self.set(i, j, t);
            }
        }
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

    /// Whether a node is in a band, in a view. The grid's own edge never is,
    /// so every outline closes.
    fn inside(&self, view: &View, i: usize, j: usize, band: f32) -> bool {
        i > 0 && j > 0 && i + 1 < self.w && j + 1 < self.h && view.cols.contains(&i) && self.rows.contains(&j) && self.time[j * self.w + i] <= band
    }

    /// Marching squares over a band's nodes in a view: rings with the band on
    /// their left, so outer rings run anticlockwise and holes clockwise.
    fn rings(&self, view: &View, band: f32, stop: &dyn Fn() -> bool) -> Vec<Vec<Key>> {
        let mut next: HashMap<Key, Key> = HashMap::new();
        for j in 0..self.h - 1 {
            for i in 0..self.w - 1 {
                if (j * self.w + i).is_multiple_of(4096) && stop() {
                    return Vec::new();
                }
                let corner = [
                    self.inside(view, i, j, band),
                    self.inside(view, i + 1, j, band),
                    self.inside(view, i + 1, j + 1, band),
                    self.inside(view, i, j + 1, band),
                ];
                if corner.iter().all(|&c| c) || corner.iter().all(|&c| !c) {
                    continue;
                }
                let (x, y) = (2 * i as i64, 2 * j as i64);
                // The square's edges anticlockwise: bottom, right, top, left.
                let mid = [[x + 1, y], [x + 2, y + 1], [x + 1, y + 2], [x, y + 1]];
                // Leaving the band (a start) or entering it (an end), going round.
                let crossing: [Option<bool>; 4] = std::array::from_fn(|k| {
                    let (a, b) = (corner[k], corner[(k + 1) % 4]);
                    (a != b).then_some(a)
                });
                for k in 0..4 {
                    if crossing[k] == Some(true) {
                        let end = (1..4).map(|d| (k + d) % 4).find(|&q| crossing[q] == Some(false)).unwrap();
                        next.insert(key(mid[k]), key(mid[end]));
                    }
                }
            }
        }
        let mut starts: Vec<Key> = next.keys().copied().collect();
        starts.sort_unstable();
        let mut seen: HashSet<Key> = HashSet::with_capacity(next.len());
        let mut rings = Vec::new();
        for start in starts {
            if !seen.insert(start) {
                continue;
            }
            let mut ring = vec![start];
            let mut at = next[&start];
            while at != start {
                seen.insert(at);
                ring.push(at);
                at = next[&at];
            }
            rings.push(ring);
        }
        rings
    }

    /// Each band's polygons in a view, bands ascending.
    fn view_areas(&self, view: &View, bands: &[f32], stop: &dyn Fn() -> bool) -> Vec<Vec<Polygon>> {
        // A doubled unit squared is a quarter of a cell.
        let unit_area = self.cell * self.cell / 4.0;
        // Holes too small to keep go before anything else: a band's holes lie
        // within the shorter bands', so it fills theirs' smaller ones too.
        let rings: Vec<Vec<Vec<Key>>> = bands
            .iter()
            .map(|&band| {
                self.rings(view, band, stop)
                    .into_iter()
                    .filter(|r| {
                        let a = area2(&r.iter().map(|&k| unkey(k)).collect::<Vec<_>>());
                        a > 0 || (-a as f64 / 2.0) * unit_area >= self.shape.min_hole
                    })
                    .collect()
            })
            .collect();
        // Outlines along the antimeridian or a pole stay put: in-time streets
        // can be right beside them, with no ground beyond to spare.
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
        outline.simplify(2.0 * self.shape.tolerance / self.cell, &|p| self.served(view, p), NEAR);
        (0..bands.len()).map(|b| self.polygons(view, outline.band(b))).collect()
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
        // Meeting points: where bands' outlines arrive or leave differently.
        let mut around: HashMap<Key, (Key, Key)> = HashMap::new();
        let mut nodes: HashSet<Key> = HashSet::new();
        for rings in bands {
            nodes.extend(rings.iter().flatten().filter(|&&k| fixed(unkey(k))));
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
        let mut from: HashMap<(Key, Key), usize> = HashMap::new();
        let mut whole: HashMap<Key, usize> = HashMap::new();
        let mut chain_rings = Vec::new();
        for rings in bands {
            let mut band = Vec::new();
            for ring in rings {
                let n = ring.len();
                let Some(first) = (0..n).find(|&k| nodes.contains(&ring[k])) else {
                    // No meeting point: the whole ring is one chain, the same in every band it bounds.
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

    /// A band's rings as points, from its chains as they are now.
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
    fn simplify(&mut self, tolerance: f64, served: &dyn Fn(Point) -> Point, near: f64) {
        self.now = (0..self.drawn.len()).map(|id| simplify(&self.drawn[id], self.closed[id], tolerance)).collect();
        loop {
            let mut back = self.crossing(served, near);
            for rings in &self.rings {
                for ids in rings {
                    let ring: Vec<Point> = self.ring(ids).into_iter().map(served).collect();
                    let drawn = {
                        let mut out = Vec::new();
                        for &id in ids {
                            let c = &self.drawn[id];
                            out.extend_from_slice(if self.closed[id] { c } else { &c[..c.len() - 1] });
                        }
                        out
                    };
                    let (a, d) = (area2(&ring), area2(&drawn));
                    if ring.len() < 3 || a == 0 || a.signum() != d.signum() {
                        back.extend(ids.iter().copied());
                    }
                }
            }
            back.retain(|&id| self.now[id] != self.drawn[id]);
            if back.is_empty() {
                break;
            }
            for id in back {
                self.now[id] = self.drawn[id].clone();
            }
        }
    }

    /// Chains with a segment that meets another's anywhere but at a shared
    /// end (consecutive segments of a chain, or chains at a meeting point),
    /// or that folds back over it there, with their points where `served`
    /// puts them; or, for another chain, whose end comes within `near` of it.
    fn crossing(&self, served: &dyn Fn(Point) -> Point, near: f64) -> Vec<usize> {
        const B: i64 = 32;
        let pad = near.ceil() as i64;
        let mut segments: Vec<(usize, usize, Point, Point)> = Vec::new();
        for (id, c) in self.now.iter().enumerate() {
            let n = c.len();
            let count = if self.closed[id] { n } else { n - 1 };
            let c: Vec<Point> = c.iter().map(|&p| served(p)).collect();
            for k in 0..count {
                segments.push((id, k, c[k], c[(k + 1) % n]));
            }
        }
        let mut buckets: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        for (s, &(_, _, a, b)) in segments.iter().enumerate() {
            for bx in (a[0].min(b[0]) - pad).div_euclid(B)..=(a[0].max(b[0]) + pad).div_euclid(B) {
                for by in (a[1].min(b[1]) - pad).div_euclid(B)..=(a[1].max(b[1]) + pad).div_euclid(B) {
                    buckets.entry((bx, by)).or_default().push(s);
                }
            }
        }
        let mut bad: HashSet<usize> = HashSet::new();
        let mut pairs: Vec<(usize, usize)> = buckets
            .values()
            .flat_map(|list| {
                list.iter()
                    .enumerate()
                    .flat_map(move |(x, &s)| list[x + 1..].iter().map(move |&t| (s.min(t), s.max(t))))
            })
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        for (s, t) in pairs {
            let (cs, ks, a, b) = segments[s];
            let (ct, kt, c, d) = segments[t];
            let shared = if a == c || a == d {
                Some(a)
            } else if b == c || b == d {
                Some(b)
            } else {
                None
            };
            let ok = match shared {
                // Segments with a common end may meet only there, without overlapping.
                Some(o) => {
                    let p = if a == o { b } else { a };
                    let q = if c == o { d } else { c };
                    let legal = if cs == ct {
                        let n = self.now[cs].len();
                        (ks + 1) % n == kt || (kt + 1) % n == ks
                    } else {
                        true
                    };
                    legal && !(cross(o, p, q) == 0 && (p[0] - o[0]) * (q[0] - o[0]) + (p[1] - o[1]) * (q[1] - o[1]) > 0)
                }
                None => !meet(a, b, c, d),
            };
            // Another chain's end near a segment, unless it's the end they share.
            let close = |p: Point, a: Point, b: Point| p != a && p != b && distance(p, a, b) < near;
            let ok = ok && (cs == ct || near <= 0.0 || !(close(a, c, d) || close(b, c, d) || close(c, a, b) || close(d, a, b)));
            if !ok {
                bad.insert(cs);
                bad.insert(ct);
            }
        }
        let mut bad: Vec<usize> = bad.into_iter().collect();
        bad.sort_unstable();
        bad
    }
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

/// How far `p` is from the segment ab.
fn distance(p: Point, a: Point, b: Point) -> f64 {
    let (ab, ap) = ([(b[0] - a[0]) as f64, (b[1] - a[1]) as f64], [(p[0] - a[0]) as f64, (p[1] - a[1]) as f64]);
    let len2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if len2 > 0.0 {
        ((ap[0] * ab[0] + ap[1] * ab[1]) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((ap[0] - t * ab[0]).powi(2) + (ap[1] - t * ab[1]).powi(2)).sqrt()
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
            assert!(drawn.time.iter().zip(&before.time).all(|(a, b)| a.to_bits() == b.to_bits()));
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
}
