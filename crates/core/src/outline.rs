//! Outlines in longitude/latitude (polygons of rings, outer then holes) and
//! measuring a line against one: the planner's `passPlaces` and places' along
//! search use the same code. Simplifying outlines is the places build's.

pub type Polygons = Vec<Vec<Vec<[f64; 2]>>>;

/// Metres a degree, as a client's along-a-line plane has them.
pub const M_PER_DEG_LAT: f64 = 110540.0;
pub const M_PER_DEG_LNG: f64 = 111320.0;

/// `a - b`.
pub fn sub(a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    [a[0] - b[0], a[1] - b[1]]
}
/// The 2D cross product.
pub fn cross(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}
/// Fraction along `a`-`b` of the point nearest `p`, its distance, and its
/// signed side.
pub fn project(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> (f64, f64, f64) {
    let d = sub(b, a);
    let v = sub(p, a);
    let l = d[0] * d[0] + d[1] * d[1];
    let t = if l > 0.0 { ((v[0] * d[0] + v[1] * d[1]) / l).clamp(0.0, 1.0) } else { 0.0 };
    (t, (v[0] - t * d[0]).hypot(v[1] - t * d[1]), cross(d, v))
}
#[derive(Clone, Copy)]
struct Bbox([f64; 4]);
impl Bbox {
    fn new(pts: &[[f64; 2]]) -> Self {
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for p in pts {
            b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
        }
        Self(b)
    }
    fn distance(self, other: Self) -> f64 {
        let a = self.0;
        let b = other.0;
        (a[0] - b[2]).max(b[0] - a[2]).max(0.0).hypot((a[1] - b[3]).max(b[1] - a[3]).max(0.0))
    }
    fn contains(self, p: [f64; 2]) -> bool {
        p[0] >= self.0[0] && p[0] <= self.0[2] && p[1] >= self.0[1] && p[1] <= self.0[3]
    }
}
struct Ring {
    points: Vec<[f64; 2]>,
    bbox: Bbox,
    runs: Vec<Bbox>,
}
impl Ring {
    fn contains(&self, p: [f64; 2]) -> bool {
        self.bbox.contains(p) && ring_contains(&self.points, p)
    }
}
/// Prepared once per candidate, in the query's metre plane. Each run covers
/// 64 edges, including its last endpoint and the implicit closing edge.
pub struct Prepared(Vec<Vec<Ring>>);
impl Prepared {
    pub fn new(polygons: Polygons) -> Self {
        Self(
            polygons
                .into_iter()
                .map(|p| {
                    p.into_iter()
                        .map(|points| {
                            let bbox = Bbox::new(&points);
                            let runs = (0..points.len())
                                .step_by(64)
                                .map(|start| {
                                    let end = (start + 64).min(points.len());
                                    let mut pts = points[start..end].to_vec();
                                    pts.push(points[end % points.len()]);
                                    Bbox::new(&pts)
                                })
                                .collect();
                            Ring { points, bbox, runs }
                        })
                        .collect()
                })
                .collect(),
        )
    }
    /// Fraction along segment, metres off it, signed side. Bounds only reject
    /// strictly worse edges, preserving earliest-point and side ties exactly.
    pub fn fit(&self, a: [f64; 2], b: [f64; 2], point: [f64; 2], within: f64) -> (f64, f64, f64) {
        if self.0.is_empty() {
            return project(point, a, b);
        }
        let mut best = (0.0, f64::INFINITY, 0.0);
        let d = sub(b, a);
        let segment = Bbox::new(&[a, b]);
        for polygon in &self.0 {
            if polygon.first().is_some_and(|r| r.contains(a)) && !polygon.iter().skip(1).any(|r| r.contains(a)) {
                return (0.0, 0.0, 0.0);
            }
            for ring in polygon {
                for (run, bbox) in ring.runs.iter().enumerate() {
                    if bbox.distance(segment) > best.1.min(within) + 1e-7 {
                        continue;
                    }
                    for i in run * 64..((run + 1) * 64).min(ring.points.len()) {
                        let c = ring.points[i];
                        let e = ring.points[(i + 1) % ring.points.len()];
                        let edge = sub(e, c);
                        let v = sub(c, a);
                        let det = cross(d, edge);
                        let mut consider = |v: (f64, f64, f64)| {
                            if v.1 < best.1 || (v.1 == best.1 && v.0 < best.0) {
                                best = v;
                            }
                        };
                        if det != 0.0 {
                            let t = cross(v, edge) / det;
                            let u = cross(v, d) / det;
                            if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                                consider((t, 0.0, 0.0));
                            }
                        }
                        consider(project(c, a, b));
                        consider(project(e, a, b));
                        for (p, t) in [(a, 0.0), (b, 1.0)] {
                            let (u, off, _) = project(p, c, e);
                            let nearest = [c[0] + u * edge[0], c[1] + u * edge[1]];
                            consider((t, off, cross(d, sub(nearest, a))));
                        }
                    }
                }
            }
        }
        best
    }
    /// Metres from `q` to `point` (when empty) or to the nearest edge of any
    /// polygon ring (never 0 merely for being inside), looking at nothing
    /// farther than `within`.
    pub fn to_edge(&self, q: [f64; 2], point: [f64; 2], within: f64) -> f64 {
        if self.0.is_empty() {
            return (point[0] - q[0]).hypot(point[1] - q[1]);
        }
        let mut best = f64::INFINITY;
        let pbox = Bbox::new(&[q]);
        for polygon in &self.0 {
            for ring in polygon {
                for (run, bbox) in ring.runs.iter().enumerate() {
                    if bbox.distance(pbox) > best.min(within) + 1e-7 {
                        continue;
                    }
                    for i in run * 64..((run + 1) * 64).min(ring.points.len()) {
                        let c = ring.points[i];
                        let e = ring.points[(i + 1) % ring.points.len()];
                        let (_, off, _) = project(q, c, e);
                        if off < best {
                            best = off;
                        }
                    }
                }
            }
        }
        best
    }
}
/// Even-odd: inside when a ray from `p` crosses the ring an odd number of times.
pub fn ring_contains(pts: &[[f64; 2]], p: [f64; 2]) -> bool {
    let mut inside = false;
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (a, b) = (pts[i], pts[j]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
        j = i;
    }
    inside
}
#[cfg(test)]
fn fit(a: [f64; 2], b: [f64; 2], point: [f64; 2], polygons: &Polygons) -> (f64, f64, f64) {
    Prepared::new(polygons.clone()).fit(a, b, point, f64::INFINITY)
}
#[cfg(test)]
mod tests {
    use super::*;
    /// Fraction along route segment, metres off it, and signed side. On an
    /// intersection (or starting inside), choose the first overlap, side right.
    fn brute(a: [f64; 2], b: [f64; 2], point: [f64; 2], polygons: &Polygons) -> (f64, f64, f64) {
        if polygons.is_empty() {
            return project(point, a, b);
        }
        let mut best = (0.0, f64::INFINITY, 0.0);
        let d = sub(b, a);
        let mut consider = |v: (f64, f64, f64)| {
            if v.1 < best.1 || (v.1 == best.1 && v.0 < best.0) {
                best = v;
            }
        };
        for polygon in polygons {
            if polygon.first().is_some_and(|r| ring_contains(r, a)) && !polygon.iter().skip(1).any(|r| ring_contains(r, a)) {
                return (0.0, 0.0, 0.0);
            }
            for ring in polygon {
                for (c, e) in ring.iter().zip(ring.iter().cycle().skip(1)).take(ring.len()) {
                    let edge = sub(*e, *c);
                    let v = sub(*c, a);
                    let det = cross(d, edge);
                    if det != 0.0 {
                        let t = cross(v, edge) / det;
                        let u = cross(v, d) / det;
                        if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                            consider((t, 0.0, 0.0));
                        }
                    }
                    consider(project(*c, a, b));
                    consider(project(*e, a, b));
                    for (p, t) in [(a, 0.0), (b, 1.0)] {
                        let (u, off, _) = project(p, *c, *e);
                        let nearest = [c[0] + u * edge[0], c[1] + u * edge[1]];
                        consider((t, off, cross(d, sub(nearest, a))));
                    }
                }
            }
        }
        best
    }

    fn ring(lo: f64, hi: f64) -> Vec<[f64; 2]> {
        vec![[lo, lo], [hi, lo], [hi, hi], [lo, hi], [lo, lo]]
    }
    #[test]
    fn edges_crossings_holes_and_multiple_polygons() {
        let p = vec![vec![ring(0.0, 10.0), ring(3.0, 7.0)], vec![ring(20.0, 21.0)]];
        let (_, off, side) = fit([-5.0, -2.0], [15.0, -2.0], [5.0, 5.0], &p);
        assert_eq!(off, 2.0);
        assert!(side > 0.0);
        assert_eq!(fit([-5.0, 1.0], [15.0, 1.0], [5.0, 5.0], &p), (0.25, 0.0, 0.0));
        assert_eq!(fit([1.0, 1.0], [2.0, 2.0], [5.0, 5.0], &p).1, 0.0);
        assert_eq!(fit([4.0, 5.0], [6.0, 5.0], [5.0, 5.0], &p).1, 1.0);
        assert_eq!(fit([20.5, 20.5], [20.6, 20.5], [5.0, 5.0], &p).1, 0.0);
        assert_eq!(fit([1.0, -1.0], [1.0, -1.0], [5.0, 5.0], &p).1, 1.0);
        assert_eq!(fit([-5.0, 0.0], [15.0, 0.0], [5.0, 5.0], &p).1, 0.0);
        // `to_edge` measures to the nearest ring edge even inside the polygon.
        let prep = Prepared::new(p);
        assert_eq!(prep.to_edge([1.0, 1.0], [5.0, 5.0], f64::INFINITY), 1.0);
        assert_eq!(prep.to_edge([5.0, 5.0], [5.0, 5.0], f64::INFINITY), 2.0);
        assert_eq!(prep.to_edge([1.0, -2.0], [5.0, 5.0], f64::INFINITY), 2.0);
        assert!(prep.to_edge([5.0, 5.0], [5.0, 5.0], 1.5) > 1.5);
        assert_eq!(Prepared::new(Vec::new()).to_edge([2.0, 6.0], [5.0, 2.0], f64::INFINITY), 5.0);
    }
    #[test]
    fn prepared_matches_brute_force_random_lines() {
        let mut seed = 130_u64;
        let mut random = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as f64 / u32::MAX as f64
        };
        let mut random_ring: Vec<_> = (0..2048)
            .map(|i| {
                let angle = i as f64 * std::f64::consts::TAU / 2048.0;
                let radius = 800.0 + random() * 200.0;
                [radius * angle.cos(), radius * angle.sin()]
            })
            .collect();
        random_ring.push(random_ring[0]);
        let polygons = vec![vec![random_ring, ring(-100.0, 100.0)]];
        let prepared = Prepared::new(polygons.clone());
        for _ in 0..400 {
            let a = [random() * 4000.0 - 2000.0, random() * 4000.0 - 2000.0];
            let b = [random() * 4000.0 - 2000.0, random() * 4000.0 - 2000.0];
            let expected = brute(a, b, [0.0, 0.0], &polygons);
            assert_eq!(prepared.fit(a, b, [0.0, 0.0], f64::INFINITY), expected);
            let bounded = prepared.fit(a, b, [0.0, 0.0], 100.0);
            if expected.1 <= 100.0 {
                assert_eq!(bounded, expected);
            } else {
                assert!(bounded.1 > 100.0);
            }
        }
    }
}
