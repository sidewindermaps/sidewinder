//! Fit a stroke with a continuous street search, not compulsory waypoints.
//!
//! A soft corridor leaves room for the model to choose streets and turns.
//! An ordered corridor check prevents skipping a bend of the stroke;
//! repeated physical portions are refused. The final path retains continuous turn history.
use crate::{
    cost::Metric,
    graph::{Graph, haversine, to_deg},
    route::{self, Route},
    search::{Found, Search, SearchControl, SearchStopped, Snap},
    snap::Snapper,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
};

const STEP: f64 = 20.0;
const CELL: f64 = 200.0;
pub const MAX_OFFSET: f64 = 300.0;
const CLOSE_DISTANCE: f64 = 50.0;
const DEAD_BAND: f64 = 50.0;

/// A near-closed drawing returns to its start snap. Keep short open strokes
/// usable: proximity alone does not make a line under 100 m into a loop.
pub fn is_closed(stroke: &[[f64; 2]]) -> bool {
    stroke.len() > 2
        && haversine(stroke[0], *stroke.last().unwrap()) <= CLOSE_DISTANCE
        && stroke.windows(2).map(|w| haversine(w[0], w[1])).sum::<f64>() > 2.0 * CLOSE_DISTANCE
}

#[derive(Debug, Clone, Copy)]
pub struct Offsets {
    pub mean: f64,
    pub max: f64,
}

pub struct Fit {
    pub route: Route,
    pub offsets: Offsets,
}

/// A local metre projection. Unwrap longitude about the start, including at
/// the date line; all accepted strokes are at most 150 km long.
struct Plane {
    origin: [f64; 2],
    sin_lat: f64,
    cos_lat: f64,
}
impl Plane {
    fn new(p: [f64; 2]) -> Self {
        let (sin_lat, cos_lat) = p[1].to_radians().sin_cos();
        Self { origin: p, sin_lat, cos_lat }
    }
    fn xy(&self, p: [f64; 2]) -> [f64; 2] {
        // Azimuthal equidistant, including poles/date line. Transverse error
        // over the 150 km request cap is below 0.01 percent.
        let lon = crate::geo::longitude_delta(self.origin[0], p[0]).to_radians();
        let (sin_lat, cos_lat) = p[1].to_radians().sin_cos();
        let (sin_lon, cos_lon) = lon.sin_cos();
        let c = (self.sin_lat * sin_lat + self.cos_lat * cos_lat * cos_lon).clamp(-1.0, 1.0).acos();
        let k = if c < 1e-8 { 6_371_000.0 } else { 6_371_000.0 * c / c.sin() };
        [k * cos_lat * sin_lon, k * (self.cos_lat * sin_lat - self.sin_lat * cos_lat * cos_lon)]
    }
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}
fn lerp(a: [f64; 2], b: [f64; 2], t: f64) -> [f64; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}
fn cell(p: [f64; 2]) -> (i32, i32) {
    ((p[0] / CELL).floor() as i32, (p[1] / CELL).floor() as i32)
}

/// Split long segments while retaining every corner, so uneven input cannot
/// change the corridor or discard a short sharp bend.
fn densify(line: &[[f64; 2]], step: f64) -> Vec<[f64; 2]> {
    let mut out = vec![line[0]];
    for w in line.windows(2) {
        let n = (distance(w[0], w[1]) / step).ceil() as usize;
        for i in 1..=n {
            out.push(lerp(w[0], w[1], i as f64 / n as f64));
        }
    }
    out
}

struct Line {
    points: Vec<[f64; 2]>,
    cells: HashMap<(i32, i32), Vec<usize>>,
}
impl Line {
    fn new(points: Vec<[f64; 2]>) -> Self {
        let mut cells: HashMap<_, Vec<_>> = HashMap::new();
        for (i, &p) in points.iter().enumerate() {
            cells.entry(cell(p)).or_default().push(i);
        }
        Self { points, cells }
    }
    fn nearby(&self, p: [f64; 2], radius: f64) -> Vec<usize> {
        let (x, y) = cell(p);
        let n = ((radius + STEP) / CELL).ceil() as i32;
        let mut out = Vec::new();
        for dx in -n..=n {
            for dy in -n..=n {
                if let Some(ids) = self.cells.get(&(x + dx, y + dy)) {
                    out.extend_from_slice(ids);
                }
            }
        }
        out
    }
    fn offset(&self, p: [f64; 2]) -> f64 {
        let mut best = f64::INFINITY;
        for i in self.nearby(p, MAX_OFFSET + STEP) {
            let a = self.points[i];
            let b = self.points[(i + 1).min(self.points.len() - 1)];
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let l2 = dx * dx + dy * dy;
            let t = if l2 > 0.0 {
                (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            best = best.min(distance(p, lerp(a, b, t)));
        }
        best
    }
    /// Discrete Frechet reachability, sparse in the corridor. Both lines
    /// advance monotonically, may wait for the other, and must reach their
    /// ends. Unlike nearest-point progress this tolerates a finger wobble.
    fn ordered(&self, route: &[[f64; 2]], radius: f64, control: &SearchControl) -> Result<bool, SearchStopped> {
        let mut previous = Vec::<usize>::new();
        for (row, &p) in route.iter().enumerate() {
            if control.cancelled.load(Ordering::Relaxed) {
                return Err(SearchStopped::Cancelled);
            }
            let mut candidates = self.nearby(p, radius);
            candidates.sort_unstable();
            let mut current = Vec::new();
            for j in candidates {
                if distance(p, self.points[j]) <= radius
                    && ((row == 0 && j == 0)
                        || previous.binary_search(&j).is_ok()
                        || (j > 0 && (previous.binary_search(&(j - 1)).is_ok() || current.last() == Some(&(j - 1)))))
                {
                    current.push(j);
                }
            }
            if current.is_empty() {
                return Ok(false);
            }
            previous = current;
        }
        Ok(previous.last() == Some(&(self.points.len() - 1)))
    }
}

/// Fraction of distance travelled on portions used more than once, counting
/// both traversals. Partial endpoints are handled even on the same edge.
pub fn reuse(g: &Graph, r: &Route, start: &Snap, end: &Snap) -> f64 {
    let mut intervals: HashMap<u32, Vec<(f64, i32)>> = HashMap::new();
    for (i, p) in r.pieces.iter().enumerate() {
        let (mut from, mut to) = if p.de & 1 == 0 { (0.0, 1.0) } else { (1.0, 0.0) };
        if i == 0 {
            from = start.frac;
        }
        if i + 1 == r.pieces.len() {
            to = end.frac;
        }
        let events = intervals.entry(p.de >> 1).or_default();
        events.extend([(from.min(to), 1), (from.max(to), -1)]);
    }
    let mut repeated = 0.0;
    // Addition order must not depend on HashMap's randomized iteration.
    let mut intervals: Vec<_> = intervals.into_iter().collect();
    intervals.sort_unstable_by_key(|(e, _)| *e);
    for (edge, mut events) in intervals {
        events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let (mut count, mut previous) = (0, 0.0);
        for (at, delta) in events {
            if count > 1 {
                repeated += (at - previous) * f64::from(g.edge_len(edge as usize)) * f64::from(count);
            }
            count += delta;
            previous = at;
        }
    }
    repeated / r.distance.max(1.0)
}

/// Geometry facts before answer simplification. Mean is distance-weighted;
/// max samples every <=20 m and includes every geometry vertex and endpoint.
fn offsets(line: &Line, points: &[[f64; 2]]) -> Offsets {
    let (mut sum, mut length, mut max) = (0.0, 0.0, line.offset(points[0]));
    for w in points.windows(2) {
        let len = distance(w[0], w[1]);
        let a = line.offset(w[0]);
        let b = line.offset(w[1]);
        sum += len * (a + b) / 2.0;
        length += len;
        max = max.max(a).max(b);
    }
    Offsets {
        mean: if length > 0.0 { sum / length } else { max },
        max,
    }
}

struct Corridor<'a> {
    plane: &'a Plane,
    line: &'a Line,
    start: &'a Snap,
    end: &'a Snap,
    strength: f64,
    used: &'a HashSet<u32>,
    depart_dir: Option<u32>,
    finish_dir: Option<u32>,
}

/// Sparse per-request edge costs, never a graph-sized cache or metric mutation.
fn corridor(g: &Graph, m: &Metric, search: &mut Search, args: &Corridor<'_>) -> Option<Found> {
    let cache = RefCell::new(HashMap::<u32, f32>::new());
    let extra = |de: u32| {
        let e = de >> 1;
        // Close the loop along the unused half of the start street, never
        // by retracing the departure. Disjoint partial halves are still legal.
        if (e == args.start.edge && args.depart_dir.is_some_and(|dir| de != dir)) || (e == args.end.edge && args.finish_dir.is_some_and(|dir| de != dir)) {
            return f32::INFINITY;
        }
        // Prefer a fresh street; leave anchor spurs available for the joiner.
        let penalty = if args.used.contains(&e) && e != args.start.edge && e != args.end.edge {
            8.0 * m.weight(de)
        } else {
            0.0
        };
        if let Some(&w) = cache.borrow().get(&e) {
            return w + penalty;
        }
        let pts: Vec<_> = g.edge_points(e as usize).iter().map(|p| args.plane.xy([to_deg(p[0]), to_deg(p[1])])).collect();
        let pts = densify(&pts, STEP);
        let mut sum = 0.0;
        let mut len = 0.0;
        for w in pts.windows(2) {
            let d = args.line.offset(lerp(w[0], w[1], 0.5));
            let l = distance(w[0], w[1]);
            // Endpoint streets may extend well beyond the drawn part. Use
            // their local mean, then check only the assembled partial route.
            if d > MAX_OFFSET {
                if e == args.start.edge || e == args.end.edge {
                    continue;
                }
                sum = f64::INFINITY;
                break;
            }
            sum += l * (0.05 + args.strength * ((d - DEAD_BAND).max(0.0) / 200.0).powi(2));
            len += l;
        }
        let cost = if len > 0.0 { sum / len * f64::from(g.edge_len(e as usize)) } else { sum } as f32;
        cache.borrow_mut().insert(e, cost);
        cost + penalty
    };
    search.route_corridor(g, m, args.start, args.end, extra)
}

/// Split by drawn distance, retaining corners and interpolating across the
/// date line in the short direction. Each leg must see its own corridor:
/// searching the whole loop lets both legs take the same side of the loop.
fn sections(stroke: &[[f64; 2]], count: usize, length: f64) -> Vec<Vec<[f64; 2]>> {
    let mut out = vec![vec![stroke[0]]];
    let mut along = 0.0;
    for w in stroke.windows(2) {
        let len = haversine(w[0], w[1]);
        if len <= 0.0 {
            continue;
        }
        while out.len() < count && length * out.len() as f64 / count as f64 <= along + len {
            let t = (length * out.len() as f64 / count as f64 - along) / len;
            let point = crate::geo::interpolate(w[0], w[1], t);
            out.last_mut().unwrap().push(point);
            out.push(vec![point]);
        }
        out.last_mut().unwrap().push(w[1]);
        along += len;
    }
    out
}

/// Open strokes try two continuous searches, then four section-specific legs.
/// Loops try two half-stroke legs in each departure direction, then four
/// quarter-stroke legs in each direction. All searches share one work budget.
/// Internal spurs are removed and turn history checked across the whole path.
/// None means no acceptable candidate, not proof of network disconnection.
pub fn fit(g: &Graph, m: &Metric, snapper: &Snapper, search: &mut Search, stroke: &[[f64; 2]], start: &Snap, end: &Snap) -> Result<Option<Fit>, SearchStopped> {
    if search.control.cancelled.load(Ordering::Relaxed) {
        return Err(SearchStopped::Cancelled);
    }
    if search.control.max_settled == 0 {
        return Err(SearchStopped::Exhausted);
    }
    if stroke.len() < 2 {
        return Ok(None);
    }
    let length: f64 = stroke.windows(2).map(|w| haversine(w[0], w[1])).sum();
    if length <= 0.0 {
        return Ok(None);
    }
    let closed = is_closed(stroke);
    let end = if closed { start } else { end };
    let plane = Plane::new(stroke[0]);
    let points: Vec<_> = stroke.iter().map(|&p| plane.xy(p)).collect();
    let line = Line::new(densify(&points, STEP));
    let original = search.control.clone();
    let check = |route: Route| -> Result<Option<Fit>, SearchStopped> {
        // A tiny route cannot stand in for a closed drawing even if the
        // entire drawing fits inside the offset tolerance.
        if route.distance < length * 0.5 || route.distance > length * 3.0 + 1000.0 || reuse(g, &route, start, end) > 1e-6 {
            return Ok(None);
        }
        let points: Vec<_> = route.coords.iter().map(|&p| plane.xy(p)).collect();
        let points = densify(&points, STEP);
        let facts = offsets(&line, &points);
        if facts.max <= MAX_OFFSET && line.ordered(&points, MAX_OFFSET, &original)? {
            Ok(Some(Fit { route, offsets: facts }))
        } else {
            Ok(None)
        }
    };
    let result = (|| {
        let mut settled = 0;
        let mut used = HashSet::new();
        for strength in if closed { &[][..] } else { &[1.0, 4.0][..] } {
            search.control.max_settled = original.max_settled.saturating_sub(settled);
            let found = corridor(
                g,
                m,
                search,
                &Corridor {
                    plane: &plane,
                    line: &line,
                    start,
                    end,
                    strength: *strength,
                    used: &used,
                    depart_dir: None,
                    finish_dir: None,
                },
            );
            settled += search.settled;
            if let Some(reason) = search.stopped {
                return Err(reason);
            }
            let Some(mut found) = found else {
                return Ok(None);
            };
            found.settled = settled;
            if let Some(fit) = check(route::assemble(g, m, &found, start, end))? {
                return Ok(Some(fit));
            }
        }
        for &(count, direction) in if closed {
            &[(2, Some(0)), (2, Some(1)), (4, Some(0)), (4, Some(1))][..]
        } else {
            &[(4, None)][..]
        } {
            let sections = sections(stroke, count, length);
            let mut anchors = vec![*start];
            for section in &sections[1..] {
                let Some(snap) = snapper.snap(g, m, section[0], 150.0) else {
                    return Ok(None);
                };
                anchors.push(snap);
            }
            anchors.push(*end);
            let mut des = Vec::new();
            let mut weight = 0.0;
            used.clear();
            for (i, (section, pair)) in sections.iter().zip(anchors.windows(2)).enumerate() {
                let leg = Line::new(densify(&section.iter().map(|&p| plane.xy(p)).collect::<Vec<_>>(), STEP));
                search.control.max_settled = original.max_settled.saturating_sub(settled);
                let depart_dir = if i == 0 { direction.map(|d| start.edge * 2 + d) } else { None };
                let finish_dir = if closed && i + 1 == count { des.first().copied() } else { None };
                let found = corridor(
                    g,
                    m,
                    search,
                    &Corridor {
                        plane: &plane,
                        line: &leg,
                        start: &pair[0],
                        end: &pair[1],
                        strength: if count == 2 { 1.0 } else { 4.0 },
                        used: &used,
                        depart_dir,
                        finish_dir,
                    },
                );
                settled += search.settled;
                if let Some(reason) = search.stopped {
                    return Err(reason);
                }
                let Some(found) = found else {
                    des.clear();
                    break;
                };
                weight += found.weight;
                crate::loops::join(&mut des, &found.des);
                used.clear();
                used.extend(des.iter().map(|de| de >> 1));
            }
            if des.first().map(|de| de >> 1) != Some(start.edge)
                || des.last().map(|de| de >> 1) != Some(end.edge)
                || (!m.sided() && !crate::loops::legal(g, m, &des))
            {
                continue;
            }
            let found = if m.sided() {
                let Some(mut found) = crate::search::sides::along(g, m, &des, start, end) else {
                    continue;
                };
                found.settled = settled;
                found
            } else {
                Found {
                    weight,
                    des,
                    sides: Vec::new(),
                    same_edge: false,
                    settled,
                }
            };
            if let Some(fit) = check(route::assemble(g, m, &found, start, end))? {
                return Ok(Some(fit));
            }
        }
        Ok(None)
    })();
    search.control = original;
    result
}

/// Bench diagnostic: an ordered correspondence within `radius` metres, with
/// <=20 m subdivisions on both lines. Progress can wait but never reverse.
pub fn ordered(stroke: &[[f64; 2]], route: &[[f64; 2]], radius: f64) -> bool {
    ordered_controlled(stroke, route, radius, &SearchControl::default()).unwrap_or(false)
}

pub fn ordered_controlled(stroke: &[[f64; 2]], route: &[[f64; 2]], radius: f64, control: &SearchControl) -> Result<bool, SearchStopped> {
    control.request_result()?;
    if stroke.is_empty() || route.is_empty() || !(0.0..=MAX_OFFSET).contains(&radius) {
        return Ok(false);
    }
    let plane = Plane::new(stroke[0]);
    let stroke: Vec<_> = stroke.iter().map(|&p| plane.xy(p)).collect();
    let route: Vec<_> = route.iter().map(|&p| plane.xy(p)).collect();
    Line::new(densify(&stroke, STEP)).ordered(&densify(&route, STEP), radius, control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support as support;

    #[test]
    fn sections_skips_zero_length_segments_on_boundary() {
        let a = [0.0, 0.0];
        let b = [0.0078125, 0.0];
        let c = [0.015625, 0.0];
        let stroke = [a, b, b, c];
        let length: f64 = stroke.windows(2).map(|w| haversine(w[0], w[1])).sum();
        let parts = sections(&stroke, 2, length);
        assert_eq!(parts.len(), 2);
        for part in &parts {
            assert!(part.len() >= 2);
            for p in part {
                assert!(p[0].is_finite() && p[1].is_finite(), "non-finite point: {p:?}");
            }
        }
        assert_eq!(parts[0].first(), Some(&a));
        assert_eq!(parts[1].last(), Some(&c));
        let split = *parts[0].last().unwrap();
        assert!((split[0] - b[0]).abs() < 1e-9 && (split[1] - b[1]).abs() < 1e-9);
        assert_eq!(parts[1].first(), Some(&split));

        // Direct call on a wholly zero-length stroke produces finite points without NaN.
        let zero = sections(&[a, a], 2, 0.0);
        assert!(!zero.is_empty());
        for part in &zero {
            for p in part {
                assert!(p[0].is_finite() && p[1].is_finite(), "non-finite point: {p:?}");
            }
        }
    }

    #[test]
    fn fit_rejects_zero_length_stroke() {
        let mut net = support::Network::new(&[[-900_000_000, 380_000_000], [-899_900_000, 380_000_000]]);
        net.edge(0, 1);
        let g = net.build();
        let m = Metric::lazy(&g, support::plain());
        let snapper = Snapper::new(&g);
        let mut search = Search::new(&g);
        let start = support::at(&g, 0, 0.2);
        let end = support::at(&g, 0, 0.8);
        assert!(matches!(
            fit(&g, &m, &snapper, &mut search, &[start.point, start.point], &start, &end),
            Ok(None)
        ));
        assert!(matches!(
            fit(&g, &m, &snapper, &mut search, &[start.point, start.point], &start, &start),
            Ok(None)
        ));
    }
}
