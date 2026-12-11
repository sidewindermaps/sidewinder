//! A found route, put together: its line, the stretches it rides, and the
//! facts each stretch carries (street, class, posted speed, lanes, how busy).

use crate::cost::Metric;
use crate::geo::{haversine, to_deg};
use crate::graph::Graph;
use crate::search::{Found, Snap};

/// One stretch of the route, in the direction travelled. The first and last
/// may be partial: they start or end at the snapped points.
#[derive(Clone)]
pub struct Piece {
    pub de: u32,
    pub pts: Vec<[f64; 2]>,
    /// Elevation at each point, metres (NaN where unknown).
    pub ele: Vec<f32>,
    pub len: f64,
    pub secs: f64,
    pub tail_real: bool,
    pub head_real: bool,
}

#[derive(Clone)]
pub struct Route {
    pub pieces: Vec<Piece>,
    /// Chosen travel-relative sidewalk sides, empty on direction-only routes.
    pub sides: Vec<u8>,
    /// Where each piece starts in `coords`.
    pub piece_first: Vec<usize>,
    pub coords: Vec<[f64; 2]>,
    /// Elevation at each coordinate, metres (NaN where unknown).
    pub ele: Vec<f32>,
    pub distance: f64,
    pub time: f64,
    pub weight: f32,
    pub ascent: f64,
    pub descent: f64,
    pub settled: usize,
    /// The model's detour cap wasn't held: its searches (Direct's reference,
    /// or a retry) ran out of work first, so the route may run past it.
    pub cap_skipped: bool,
}

fn edge_pts(g: &Graph, e: u32) -> Vec<[f64; 3]> {
    let ele = g.edge_ele(e as usize);
    g.edge_points(e as usize)
        .iter()
        .zip(ele)
        .map(|(p, z)| [to_deg(p[0]), to_deg(p[1]), z as f64])
        .collect()
}

fn line_len(pts: &[[f64; 2]]) -> f64 {
    pts.windows(2).map(|w| haversine(w[0], w[1])).sum()
}

/// A snapped point with its elevation, between its segment's ends.
fn at_snap(pts: &[[f64; 3]], s: &Snap) -> [f64; 3] {
    let i = (s.seg as usize).min(pts.len() - 2);
    let (a, b) = (pts[i], pts[i + 1]);
    let whole = haversine([a[0], a[1]], [b[0], b[1]]);
    let t = if whole > 0.0 {
        (haversine([a[0], a[1]], s.point) / whole).clamp(0.0, 1.0)
    } else {
        0.0
    };
    [s.point[0], s.point[1], a[2] + (b[2] - a[2]) * t]
}

/// The part of a direction between the snapped points at its cut ends (all
/// of it where there's no cut), in the order travelled, with elevations.
fn partial(g: &Graph, de: u32, from: Option<&Snap>, to: Option<&Snap>) -> (Vec<[f64; 2]>, Vec<f32>) {
    let pts = edge_pts(g, de >> 1);
    let n = pts.len();
    let forward = de & 1 == 0;
    // Cut in edge order, then reverse for a backward direction.
    let (start, end) = if forward { (from, to) } else { (to, from) };
    let mut out: Vec<[f64; 3]> = Vec::with_capacity(n + 2);
    match start {
        Some(s) => {
            out.push(at_snap(&pts, s));
            out.extend_from_slice(&pts[(s.seg as usize + 1).min(n)..]);
        }
        None => out.extend_from_slice(&pts),
    }
    if let Some(e) = end {
        // Keep the points up to and including the end segment's first.
        let keep = match start {
            Some(s) => (e.seg as usize + 1).saturating_sub(s.seg as usize + 1) + 1,
            None => e.seg as usize + 1,
        };
        out.truncate(keep.min(out.len()));
        out.push(at_snap(&pts, e));
    }
    if !forward {
        out.reverse();
    }
    out.dedup_by(|a, b| a[0] == b[0] && a[1] == b[1]);
    if out.len() < 2 {
        let p = out.first().copied().unwrap_or(pts[0]);
        out = vec![p, p];
    }
    (out.iter().map(|p| [p[0], p[1]]).collect(), out.iter().map(|p| p[2] as f32).collect())
}

/// Metres climbed and descended along a profile, ignoring wiggles under a metre.
pub fn climbing(ele: &[f32]) -> (f64, f64) {
    let (mut up, mut down) = (0.0f64, 0.0f64);
    let mut anchor: Option<f32> = None;
    for &z in ele.iter().filter(|z| z.is_finite()) {
        match anchor {
            None => anchor = Some(z),
            Some(a) if (z - a).abs() >= 1.0 => {
                if z > a {
                    up += (z - a) as f64
                } else {
                    down += (a - z) as f64
                }
                anchor = Some(z);
            }
            _ => {}
        }
    }
    (up, down)
}

pub fn assemble(g: &Graph, m: &Metric, found: &Found, src: &Snap, dst: &Snap) -> Route {
    let n = found.des.len();
    let mut pieces = Vec::with_capacity(n);
    for (i, &de) in found.des.iter().enumerate() {
        let first = i == 0;
        let last = i == n - 1;
        let (pts, ele) = partial(g, de, first.then_some(src), last.then_some(dst));
        let full = g.edge_len((de >> 1) as usize) as f64;
        let len = if first || last { line_len(&pts) } else { full };
        let secs = m.seconds(de) as f64 * if full > 0.0 { len / full } else { 0.0 };
        pieces.push(Piece {
            de,
            pts,
            ele,
            len,
            secs,
            tail_real: !first,
            head_real: !last,
        });
    }
    let mut coords: Vec<[f64; 2]> = Vec::new();
    let mut ele: Vec<f32> = Vec::new();
    let mut piece_first = Vec::with_capacity(n);
    for p in &pieces {
        if coords.is_empty() {
            piece_first.push(0);
            coords.extend_from_slice(&p.pts);
            ele.extend_from_slice(&p.ele);
        } else {
            piece_first.push(coords.len() - 1);
            coords.extend_from_slice(&p.pts[1..]);
            ele.extend_from_slice(&p.ele[1..]);
        }
    }
    let distance = pieces.iter().map(|p| p.len).sum();
    let mut time: f64 = pieces.iter().map(|p| p.secs).sum();
    if m.is_car() {
        // A drive's time includes its turns and its waits at lights and
        // signs: time a driver spends, not a preference.
        time += found.des.windows(2).map(|w| f64::from(m.car_turn_seconds(w[0], w[1]))).sum::<f64>();
        for (i, w) in found.des.windows(2).enumerate() {
            pieces[i + 1].secs += f64::from(m.car_turn_seconds(w[0], w[1]));
        }
    }
    let (ascent, descent) = climbing(&ele);
    Route {
        sides: found.sides.clone(),
        pieces,
        piece_first,
        coords,
        ele,
        distance,
        time,
        weight: found.weight,
        ascent,
        descent,
        settled: found.settled,
        cap_skipped: false,
    }
}

/// Fast `(distance_m, duration_s)` readout for a [`Found`] route without
/// assembling polyline geometry or elevation profiles, accumulating edge
/// lengths and durations in the exact same `f32` order as `Tree::to_point`
/// (plus `car_turn_seconds` for car metrics).
pub fn measure(g: &Graph, m: &Metric, found: &Found, src: &Snap, dst: &Snap) -> (f64, f64) {
    let des = &found.des;
    if des.is_empty() {
        return (0.0, 0.0);
    }
    if des.len() == 1 {
        let de = des[0];
        let el = g.edge_len((de >> 1) as usize);
        let secs = m.seconds(de);
        let (dist, time) = if de & 1 == 0 {
            let s0 = 1.0 - src.frac;
            let s1 = 1.0 - dst.frac;
            (
                ((f64::from(el) * s0) as f32 - (f64::from(el) * s1) as f32).max(0.0),
                ((f64::from(secs) * s0) as f32 - (f64::from(secs) * s1) as f32).max(0.0),
            )
        } else {
            (
                ((f64::from(el) * src.frac) as f32 - (f64::from(el) * dst.frac) as f32).max(0.0),
                ((f64::from(secs) * src.frac) as f32 - (f64::from(secs) * dst.frac) as f32).max(0.0),
            )
        };
        return (f64::from(dist), f64::from(time));
    }
    let last_idx = des.len() - 1;
    let s0 = if des[0] & 1 == 0 { 1.0 - src.frac } else { src.frac };
    let mut dist = (f64::from(g.edge_len((des[0] >> 1) as usize)) * s0) as f32;
    let mut secs = (f64::from(m.seconds(des[0])) * s0) as f32;
    let is_car = m.is_car();
    for i in 0..last_idx {
        let next = des[i + 1];
        if is_car {
            secs += m.car_turn_seconds(des[i], next);
        }
        if i + 1 == last_idx {
            let sk = if next & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
            dist += (f64::from(g.edge_len((next >> 1) as usize)) * sk) as f32;
            secs += (f64::from(m.seconds(next)) * sk) as f32;
        } else {
            dist += g.edge_len((next >> 1) as usize);
            secs += m.seconds(next);
        }
    }
    (f64::from(dist), f64::from(secs))
}

/// A first or last piece shorter than this is the snapped junction itself.
const EMPTY_M: f64 = 0.01;

/// Whether the route's first and last pieces are a junction's no-length
/// ones: never every piece.
pub(crate) fn empty_ends(r: &Route) -> (bool, bool) {
    let n = r.pieces.len();
    let head = n > 1 && r.pieces[0].len < EMPTY_M;
    (head, n > 1 + usize::from(head) && r.pieces[n - 1].len < EMPTY_M)
}

/// The route as its steps are told, where it starts or ends on a junction:
/// without the piece of no length (a nanometre or so, from snapping) that
/// the search seeds there, on the snapped stretch's far side of the
/// junction. That piece isn't ridden, and told it gives the trip a made-up
/// heading, first street and turn. The route itself keeps it: its stretches
/// begin and end on the snaps' own, as pass-by points, loops, sketches,
/// drive times and sides read them. `coords` is kept whole, so the view's
/// indices are the route's; `None` where there's nothing to drop.
pub fn steps_view(r: &Route) -> Option<Route> {
    let (head, tail) = empty_ends(r);
    let n = r.pieces.len();
    if !head && !tail {
        return None;
    }
    let keep = usize::from(head)..n - usize::from(tail);
    let mut v = r.clone();
    v.pieces = r.pieces[keep.clone()].to_vec();
    v.piece_first = r.piece_first[keep.clone()].to_vec();
    if !r.sides.is_empty() {
        v.sides = r.sides[keep].to_vec();
    }
    Some(v)
}

/// The first and last pieces as told (`steps_view`).
pub fn told_ends(r: &Route) -> Option<(&Piece, &Piece)> {
    let (head, tail) = empty_ends(r);
    let n = r.pieces.len();
    let told = &r.pieces[usize::from(head)..n - usize::from(tail)];
    Some((told.first()?, told.last()?))
}

/// Span details: `[from, to, value]` over coordinate indices,
/// merged where the value doesn't change.
pub fn details<T: PartialEq + Clone>(r: &Route, value: impl Fn(&Piece) -> T) -> Vec<(usize, usize, T)> {
    let mut out: Vec<(usize, usize, T)> = Vec::new();
    for (i, p) in r.pieces.iter().enumerate() {
        let a = r.piece_first[i];
        let b = a + p.pts.len() - 1;
        let v = value(p);
        if let Some(last) = out.last_mut()
            && last.2 == v
            && last.1 == a
        {
            last.1 = b;
            continue;
        }
        out.push((a, b, v));
    }
    out
}
