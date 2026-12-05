//! Named parks are answer context only. Clip the returned line, never search costs.
use crate::geo::unwrap_longitude;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Park {
    pub name: String,
    pub outer: Vec<[f64; 2]>,
    pub holes: Vec<Vec<[f64; 2]>>,
}

#[derive(Default)]
pub struct Parks {
    parks: Vec<Park>,
    grid: HashMap<(i32, i32), Vec<usize>>,
    coarse_grid: HashMap<(i32, i32), Vec<usize>>,
}
const CELL: f64 = 0.01;
const COARSE_CELL: f64 = 0.25;
fn cell(x: f64) -> i32 {
    (x / CELL).floor() as i32
}
fn coarse_cell(x: f64) -> i32 {
    (x / COARSE_CELL).floor() as i32
}
fn wrap(x: i32) -> i32 {
    (x + 18000).rem_euclid(36000) - 18000
}
fn wrap_coarse(x: i32) -> i32 {
    (x + 720).rem_euclid(1440) - 720
}
fn cross(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}
fn sub(a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    [a[0] - b[0], a[1] - b[1]]
}
fn point(a: [f64; 2], b: [f64; 2], t: f64) -> [f64; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

// Boundary points are outside, including collinear travel along an edge.
fn inside(ring: &[[f64; 2]], p: [f64; 2]) -> (bool, bool) {
    let mut odd = false;
    for w in ring.windows(2) {
        let (a, b) = (w[0], w[1]);
        let d = sub(b, a);
        if cross(d, sub(p, a)).abs() <= 1e-12 * d[0].hypot(d[1])
            && p[0] >= a[0].min(b[0]) - 1e-12
            && p[0] <= a[0].max(b[0]) + 1e-12
            && p[1] >= a[1].min(b[1]) - 1e-12
            && p[1] <= a[1].max(b[1]) + 1e-12
        {
            return (false, true);
        }
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0] {
            odd = !odd;
        }
    }
    (odd, false)
}
const MAX_FINE_PARK_CELLS: usize = 4_096;
const MAX_TOTAL_FINE_CELLS: usize = 25_000_000;
const MAX_COARSE_PARK_CELLS: usize = 4_096;
const MAX_TOTAL_COARSE_CELLS: usize = 10_000_000;

impl Parks {
    /// Builds a two-level spatial park index (0.01° fine + 0.25° coarse),
    /// validating coordinates, degree spans, and cell budgets so malformed
    /// polygons cannot exhaust memory while real large national parks still load.
    pub fn try_new(mut parks: Vec<Park>) -> Result<Self> {
        parks.retain(|p| !p.name.trim().is_empty() && p.outer.len() >= 4);
        let mut grid: HashMap<_, Vec<_>> = HashMap::new();
        let mut coarse_grid: HashMap<_, Vec<_>> = HashMap::new();
        let mut total_fine_cells: usize = 0;
        let mut total_coarse_cells: usize = 0;
        for (id, p) in parks.iter_mut().enumerate() {
            for v in p.outer.iter().chain(p.holes.iter().flatten()) {
                ensure!(v[0].is_finite() && v[1].is_finite(), "park {:?} has non-finite coordinate", p.name);
                ensure!((-90.0..=90.0).contains(&v[1]), "park {:?} has out-of-range latitude {}", p.name, v[1]);
                ensure!((-360.0..=360.0).contains(&v[0]), "park {:?} has out-of-range longitude {}", p.name, v[0]);
            }
            let origin = p.outer[0][0];
            for v in p.outer.iter_mut().chain(p.holes.iter_mut().flatten()) {
                v[0] = unwrap_longitude(origin, v[0]);
            }
            let mut lo = [f64::INFINITY; 2];
            let mut hi = [f64::NEG_INFINITY; 2];
            for v in &p.outer {
                for k in 0..2 {
                    lo[k] = lo[k].min(v[k]);
                    hi[k] = hi[k].max(v[k]);
                }
            }
            ensure!(
                hi[0] - lo[0] <= 180.0 && hi[1] - lo[1] <= 180.0,
                "park {:?} spans {}x{} degrees (limit 180)",
                p.name,
                hi[0] - lo[0],
                hi[1] - lo[1]
            );
            let (fx0, fx1) = (cell(lo[0]), cell(hi[0]));
            let (fy0, fy1) = (cell(lo[1]), cell(hi[1]));
            let fnx = i64::from(fx1) - i64::from(fx0) + 1;
            let fny = i64::from(fy1) - i64::from(fy0) + 1;
            let fine_cells = fnx.checked_mul(fny).and_then(|c| usize::try_from(c).ok());
            if let Some(n) = fine_cells.filter(|&n| n <= MAX_FINE_PARK_CELLS && total_fine_cells.saturating_add(n) <= MAX_TOTAL_FINE_CELLS) {
                total_fine_cells += n;
                for x in fx0..=fx1 {
                    for y in fy0..=fy1 {
                        grid.entry((wrap(x), y)).or_default().push(id);
                    }
                }
            } else {
                let (cx0, cx1) = (coarse_cell(lo[0]), coarse_cell(hi[0]));
                let (cy0, cy1) = (coarse_cell(lo[1]), coarse_cell(hi[1]));
                let cnx = i64::from(cx1) - i64::from(cx0) + 1;
                let cny = i64::from(cy1) - i64::from(cy0) + 1;
                let coarse_cells = cnx
                    .checked_mul(cny)
                    .and_then(|c| usize::try_from(c).ok())
                    .context("park coarse cell count overflow")?;
                ensure!(
                    coarse_cells <= MAX_COARSE_PARK_CELLS,
                    "park {:?} covers {coarse_cells} coarse grid cells (limit {MAX_COARSE_PARK_CELLS})",
                    p.name
                );
                total_coarse_cells = total_coarse_cells
                    .checked_add(coarse_cells)
                    .filter(|&n| n <= MAX_TOTAL_COARSE_CELLS)
                    .with_context(|| format!("park coarse grid exceeds {MAX_TOTAL_COARSE_CELLS} total cells"))?;
                for x in cx0..=cx1 {
                    for y in cy0..=cy1 {
                        coarse_grid.entry((wrap_coarse(x), y)).or_default().push(id);
                    }
                }
            }
        }
        Ok(Self { parks, grid, coarse_grid })
    }

    pub fn new(parks: Vec<Park>) -> Self {
        Self::try_new(parks).expect("valid park polygons")
    }

    /// Fractional coordinate indexes on the supplied line; holes and edges excluded.
    pub fn spans(&self, line: &[[f64; 2]]) -> Vec<(f64, f64, String)> {
        let mut spans: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
        if self.parks.is_empty() {
            return Vec::new();
        }
        for (i, w) in line.windows(2).enumerate() {
            let a = w[0];
            let b = [unwrap_longitude(a[0], w[1][0]), w[1][1]];
            let mut ids = HashSet::new();
            for x in cell(a[0].min(b[0]))..=cell(a[0].max(b[0])) {
                for y in cell(a[1].min(b[1]))..=cell(a[1].max(b[1])) {
                    if let Some(found) = self.grid.get(&(wrap(x), y)) {
                        ids.extend(found.iter().copied());
                    }
                }
            }
            if !self.coarse_grid.is_empty() {
                for x in coarse_cell(a[0].min(b[0]))..=coarse_cell(a[0].max(b[0])) {
                    for y in coarse_cell(a[1].min(b[1]))..=coarse_cell(a[1].max(b[1])) {
                        if let Some(found) = self.coarse_grid.get(&(wrap_coarse(x), y)) {
                            ids.extend(found.iter().copied());
                        }
                    }
                }
            }
            for id in ids {
                let park = &self.parks[id];
                let a = [unwrap_longitude(park.outer[0][0], a[0]), a[1]];
                let b = [unwrap_longitude(a[0], b[0]), b[1]];
                let d = sub(b, a);
                if d == [0.0, 0.0] {
                    continue;
                }
                let mut cuts = vec![0.0, 1.0];
                for ring in std::iter::once(&park.outer).chain(&park.holes) {
                    for edge in ring.windows(2) {
                        let e = sub(edge[1], edge[0]);
                        let q = sub(edge[0], a);
                        let denom = cross(d, e);
                        if denom.abs() > 1e-20 {
                            let t = cross(q, e) / denom;
                            let u = cross(q, d) / denom;
                            if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                                cuts.push(t);
                            }
                        } else if cross(q, d).abs() <= 1e-12 * d[0].hypot(d[1]) {
                            let k = usize::from(d[1].abs() > d[0].abs());
                            for v in edge {
                                cuts.push(((v[k] - a[k]) / d[k]).clamp(0.0, 1.0));
                            }
                        }
                    }
                }
                cuts.sort_by(f64::total_cmp);
                cuts.dedup_by(|a, b| (*a - *b).abs() < 1e-10);
                for c in cuts.windows(2) {
                    let mid = point(a, b, (c[0] + c[1]) / 2.0);
                    if inside(&park.outer, mid).0
                        && !park.holes.iter().any(|h| {
                            let (inside, edge) = inside(h, mid);
                            inside || edge
                        })
                    {
                        spans.entry(&park.name).or_default().push((i as f64 + c[0], i as f64 + c[1]));
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (name, mut intervals) in spans {
            intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut merged: Vec<(f64, f64)> = Vec::new();
            for (a, b) in intervals {
                if let Some(last) = merged.last_mut()
                    && a <= last.1 + 1e-10
                {
                    last.1 = last.1.max(b);
                } else {
                    merged.push((a, b));
                }
            }
            out.extend(merged.into_iter().map(|(a, b)| (a, b, name.to_owned())));
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn square(name: &str, x: f64) -> Park {
        Park {
            name: name.into(),
            outer: vec![[x, 0.0], [x + 0.01, 0.0], [x + 0.01, 0.01], [x, 0.01], [x, 0.0]],
            holes: vec![],
        }
    }
    #[test]
    fn clips_two_parks_and_excludes_unnamed_and_edges() {
        let parks = Parks::new(vec![square("First", 0.0), square("Second", 0.02), square("", 0.04)]);
        let spans = parks.spans(&[[-0.01, 0.005], [0.05, 0.005]]);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].2, "First");
        assert_eq!(spans[1].2, "Second");
        assert!((spans[0].0 - 1.0 / 6.0).abs() < 1e-10);
        assert!((spans[0].1 - 1.0 / 3.0).abs() < 1e-10);
        for y in [0.0, 0.01, -0.001] {
            assert!(parks.spans(&[[-0.01, y], [0.05, y]]).is_empty());
        }
        assert!(Parks::default().spans(&[[-0.01, 0.005], [0.05, 0.005]]).is_empty());
    }
    #[test]
    fn holes_reverse_travel_and_antimeridian() {
        let mut p = square("Park", 0.0);
        p.holes
            .push(vec![[0.003, 0.003], [0.007, 0.003], [0.007, 0.007], [0.003, 0.007], [0.003, 0.003]]);
        let parks = Parks::new(vec![p]);
        let spans = parks.spans(&[[0.01, 0.005], [0.0, 0.005]]);
        assert_eq!(spans.len(), 2);
        assert!((spans[0].1 - 0.3).abs() < 1e-10);
        assert!((spans[1].0 - 0.7).abs() < 1e-10);
        let parks = Parks::new(vec![square("Seam", 179.995)]);
        assert_eq!(parks.spans(&[[179.99, 0.005], [-179.99, 0.005]]).len(), 1);
        assert!(parks.spans(&[[-0.01, 0.005], [0.01, 0.005]]).is_empty());
    }

    #[test]
    fn try_new_rejects_non_finite_out_of_range_and_oom_polygons() {
        let poly = |name: &str, outer: Vec<[f64; 2]>| Park {
            name: name.into(),
            outer,
            holes: vec![],
        };
        // Non-finite coordinates.
        assert!(Parks::try_new(vec![poly("NaN", vec![[f64::NAN, 0.0], [0.01, 0.0], [0.01, 0.01], [0.0, 0.01]])]).is_err());
        assert!(Parks::try_new(vec![poly("Inf", vec![[0.0, f64::INFINITY], [0.01, 0.0], [0.01, 0.01], [0.0, 0.01]])]).is_err());
        // Out-of-range latitude / longitude.
        assert!(Parks::try_new(vec![poly("Lat", vec![[0.0, 91.0], [0.01, 91.0], [0.01, 91.01], [0.0, 91.01]])]).is_err());
        assert!(Parks::try_new(vec![poly("Lon", vec![[1e20, 0.0], [1e20 + 1.0, 0.0], [1e20 + 1.0, 0.01], [1e20, 0.01]])]).is_err());
        // Excessive span (> 180 deg).
        assert!(Parks::try_new(vec![poly("Wide", vec![[0.0, 0.0], [-170.0, 0.0], [170.0, 0.0], [170.0, 0.01], [0.0, 0.01]])]).is_err());
        // A real 6 deg x 6 deg national park uses the 0.25 deg coarse grid and clips lines cleanly.
        let big = Parks::try_new(vec![poly("Big Reserve", vec![[0.0, 0.0], [6.0, 0.0], [6.0, 6.0], [0.0, 6.0], [0.0, 0.0]])]).unwrap();
        assert_eq!(big.spans(&[[-1.0, 3.0], [7.0, 3.0]]).len(), 1);
        // Exceeds per-park coarse cell budget (4_096 cells): 20 deg x 20 deg = 6_561 coarse cells.
        assert!(Parks::try_new(vec![poly("Huge", vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]])]).is_err());
        // Exceeds total coarse grid cell budget (10_000_000): 2_501 parks of 15.75 x 15.75 = 4_096 coarse cells each.
        let many: Vec<Park> = (0..2_501)
            .map(|i| {
                let x = (i % 5) as f64;
                poly(&format!("Big-{i}"), vec![[x, 0.0], [x + 15.75, 0.0], [x + 15.75, 15.75], [x, 15.75], [x, 0.0]])
            })
            .collect();
        assert!(Parks::try_new(many).is_err());
    }
}
