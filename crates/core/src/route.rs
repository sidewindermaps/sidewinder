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

#[inline(always)]
fn decode_ele(z: i16) -> f32 {
    if z == i16::MIN { f32::NAN } else { z as f32 / 10.0 }
}

fn edge_pts(g: &Graph, e: u32) -> Vec<[f64; 3]> {
    let e = e as usize;
    let lo = g.edge_geom[e] as usize;
    let hi = g.edge_geom[e + 1] as usize;
    g.geom[lo..hi]
        .iter()
        .zip(&g.geom_ele[lo..hi])
        .map(|(p, &z)| [to_deg(p[0]), to_deg(p[1]), decode_ele(z) as f64])
        .collect()
}

/// An interior (uncut) direction's points and elevations in travel order,
/// matching `partial(g, de, None, None)` bit-for-bit with zero intermediate
/// `Vec` allocations.
fn full_edge(g: &Graph, de: u32) -> (Vec<[f64; 2]>, Vec<f32>) {
    let e = (de >> 1) as usize;
    let lo = g.edge_geom[e] as usize;
    let hi = g.edge_geom[e + 1] as usize;
    let raw_pts = &g.geom[lo..hi];
    let raw_ele = &g.geom_ele[lo..hi];
    let n = raw_pts.len();
    let forward = de & 1 == 0;
    if n == 2 && raw_pts[0] != raw_pts[1] {
        let (a, b, za, zb) = if forward {
            (raw_pts[0], raw_pts[1], raw_ele[0], raw_ele[1])
        } else {
            (raw_pts[1], raw_pts[0], raw_ele[1], raw_ele[0])
        };
        return (
            vec![[to_deg(a[0]), to_deg(a[1])], [to_deg(b[0]), to_deg(b[1])]],
            vec![decode_ele(za), decode_ele(zb)],
        );
    }
    let cap = n.max(2);
    let mut pts = Vec::with_capacity(cap);
    let mut ele = Vec::with_capacity(cap);
    if n > 0 {
        if forward {
            let mut prev = raw_pts[0];
            pts.push([to_deg(prev[0]), to_deg(prev[1])]);
            ele.push(decode_ele(raw_ele[0]));
            for i in 1..n {
                let p = raw_pts[i];
                if p != prev {
                    prev = p;
                    pts.push([to_deg(p[0]), to_deg(p[1])]);
                    ele.push(decode_ele(raw_ele[i]));
                }
            }
        } else {
            let mut prev = raw_pts[n - 1];
            pts.push([to_deg(prev[0]), to_deg(prev[1])]);
            ele.push(decode_ele(raw_ele[n - 1]));
            for i in (0..n - 1).rev() {
                let p = raw_pts[i];
                if p != prev {
                    prev = p;
                    pts.push([to_deg(p[0]), to_deg(p[1])]);
                    ele.push(decode_ele(raw_ele[i]));
                }
            }
        }
    }
    if pts.len() < 2 {
        let (p, z) = if let Some(&p0) = pts.first() {
            (p0, ele[0])
        } else {
            let p0 = raw_pts[0];
            ([to_deg(p0[0]), to_deg(p0[1])], decode_ele(raw_ele[0]))
        };
        pts.clear();
        ele.clear();
        pts.push(p);
        pts.push(p);
        ele.push(z);
        ele.push(z);
    }
    (pts, ele)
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
    if from.is_none() && to.is_none() {
        return full_edge(g, de);
    }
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

/// Length in metres of the cut portion of a direction, matching
/// `line_len(&partial(g, de, from, to).0)` bit-for-bit without reading
/// elevations or allocating.
pub(crate) fn partial_distance(g: &Graph, de: u32, from: Option<&Snap>, to: Option<&Snap>) -> f64 {
    let e = (de >> 1) as usize;
    let lo = g.edge_geom[e] as usize;
    let hi = g.edge_geom[e + 1] as usize;
    let raw = &g.geom[lo..hi];
    let n = raw.len();
    let forward = de & 1 == 0;
    // Cut in edge order, then reverse for a backward direction.
    let (start, end) = if forward { (from, to) } else { (to, from) };

    let mid_start = match start {
        Some(s) => (s.seg as usize + 1).min(n),
        None => 0,
    };
    let mid_end = match end {
        Some(e) => match start {
            Some(s) => {
                let s_idx = (s.seg as usize + 1).min(n);
                let base_len = 1 + (n - s_idx);
                let keep = ((e.seg as usize + 1).saturating_sub(s.seg as usize + 1) + 1).min(base_len);
                s_idx + (keep - 1)
            }
            None => (e.seg as usize + 1).min(n),
        },
        None => n,
    };

    let mut prev: Option<[f64; 2]> = None;
    let mut dist = 0.0f64;
    let mut push = |p: [f64; 2]| {
        if let Some(q) = prev {
            if p[0] != q[0] || p[1] != q[1] {
                dist += haversine(q, p);
                prev = Some(p);
            }
        } else {
            prev = Some(p);
        }
    };

    if forward {
        if let Some(s) = start {
            push(s.point);
        }
        for p in &raw[mid_start..mid_end] {
            push([to_deg(p[0]), to_deg(p[1])]);
        }
        if let Some(e) = end {
            push(e.point);
        }
    } else {
        if let Some(e) = end {
            push(e.point);
        }
        for p in raw[mid_start..mid_end].iter().rev() {
            push([to_deg(p[0]), to_deg(p[1])]);
        }
        if let Some(s) = start {
            push(s.point);
        }
    }
    dist
}

/// Exact distance in metres that [`assemble`] computes for `found`, bit-for-bit,
/// without allocating geometry, elevation profiles, or pieces.
pub fn assembled_distance(g: &Graph, found: &Found, src: &Snap, dst: &Snap) -> f64 {
    let Some((&first_de, rest)) = found.des.split_first() else {
        return 0.0;
    };
    let Some((&last_de, middle)) = rest.split_last() else {
        return 0.0 + partial_distance(g, first_de, Some(src), Some(dst));
    };
    let mut distance = 0.0 + partial_distance(g, first_de, Some(src), None);
    for &de in middle {
        distance += g.edge_len((de >> 1) as usize) as f64;
    }
    distance += partial_distance(g, last_de, None, Some(dst));
    distance
}

/// Metres climbed and descended along a profile, ignoring wiggles under a metre.
pub fn climbing(ele: &[f32]) -> (f64, f64) {
    let Some(first) = ele.iter().position(|z| z.is_finite()) else {
        return (0.0, 0.0);
    };
    let (mut up, mut down) = (0.0f64, 0.0f64);
    let mut anchor = ele[first];
    for &z in &ele[first + 1..] {
        let d = z - anchor;
        if d.abs() >= 1.0 && z.is_finite() {
            if d > 0.0 {
                up += d as f64;
            } else {
                down += (anchor - z) as f64;
            }
            anchor = z;
        }
    }
    (up, down)
}

pub fn assemble(g: &Graph, m: &Metric, found: &Found, src: &Snap, dst: &Snap) -> Route {
    let n = found.des.len();
    let mut pieces = Vec::with_capacity(n);
    let mut reader = m.fast_reader();
    let mut total_coords = 0usize;
    let mut distance = 0.0f64;
    let mut time = 0.0f64;
    for (i, &de) in found.des.iter().enumerate() {
        let first = i == 0;
        let last = i == n - 1;
        let (pts, p_ele) = if first || last {
            partial(g, de, first.then_some(src), last.then_some(dst))
        } else {
            full_edge(g, de)
        };
        let full = g.edge_len((de >> 1) as usize) as f64;
        let raw_secs = reader.seconds(de) as f64;
        let (len, secs) = if first || last {
            let len = line_len(&pts);
            let secs = raw_secs * if full > 0.0 { len / full } else { 0.0 };
            (len, secs)
        } else {
            let secs = if full > 0.0 { raw_secs } else { raw_secs * 0.0 };
            (full, secs)
        };
        total_coords += if i == 0 { pts.len() } else { pts.len() - 1 };
        distance += len;
        time += secs;
        pieces.push(Piece {
            de,
            pts,
            ele: p_ele,
            len,
            secs,
            tail_real: !first,
            head_real: !last,
        });
    }
    let mut coords: Vec<[f64; 2]> = Vec::with_capacity(total_coords);
    let mut ele: Vec<f32> = Vec::with_capacity(total_coords);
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
    if m.is_car() {
        // A drive's time includes its turns and its waits at lights and
        // signs: time a driver spends, not a preference.
        let mut turn_time = 0.0f64;
        for (i, w) in found.des.windows(2).enumerate() {
            let t = f64::from(m.car_turn_seconds(w[0], w[1]));
            turn_time += t;
            pieces[i + 1].secs += t;
        }
        time += turn_time;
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
    let mut reader = m.fast_reader();
    if des.len() == 1 {
        let de = des[0];
        let el = g.edge_len((de >> 1) as usize);
        let secs = reader.seconds(de);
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
    let mut secs = (f64::from(reader.seconds(des[0])) * s0) as f32;
    let is_car = m.is_car();
    for i in 0..last_idx {
        let next = des[i + 1];
        if is_car {
            secs += m.car_turn_seconds(des[i], next);
        }
        if i + 1 == last_idx {
            let sk = if next & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
            dist += (f64::from(g.edge_len((next >> 1) as usize)) * sk) as f32;
            secs += (f64::from(reader.seconds(next)) * sk) as f32;
        } else {
            dist += g.edge_len((next >> 1) as usize);
            secs += reader.seconds(next);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Network;

    /// Reference implementation matching the original `partial(g, de, None, None)`
    /// through `edge_pts`, `reverse`, `dedup_by`, and `< 2` fallback.
    fn reference_full_edge(g: &Graph, de: u32) -> (Vec<[f64; 2]>, Vec<f32>) {
        let ele = g.edge_ele((de >> 1) as usize);
        let pts: Vec<[f64; 3]> = g
            .edge_points((de >> 1) as usize)
            .iter()
            .zip(ele)
            .map(|(p, z)| [to_deg(p[0]), to_deg(p[1]), z as f64])
            .collect();
        let mut out = pts.clone();
        if de & 1 == 1 {
            out.reverse();
        }
        out.dedup_by(|a, b| a[0] == b[0] && a[1] == b[1]);
        if out.len() < 2 {
            let p = out.first().copied().unwrap_or(pts[0]);
            out = vec![p, p];
        }
        (out.iter().map(|p| [p[0], p[1]]).collect(), out.iter().map(|p| p[2] as f32).collect())
    }

    fn reference_climbing(ele: &[f32]) -> (f64, f64) {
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

    #[test]
    fn decode_ele_matches_f64_roundtrip_bit_for_bit() {
        for z in i16::MIN..=i16::MAX {
            let direct = decode_ele(z);
            let via_f64 = (if z == i16::MIN { f32::NAN } else { z as f32 / 10.0 } as f64) as f32;
            if direct.is_nan() {
                assert!(via_f64.is_nan());
            } else {
                assert_eq!(direct.to_bits(), via_f64.to_bits(), "mismatch at raw i16={z}");
            }
        }
    }

    #[test]
    fn full_edge_matches_reference_bit_for_bit() {
        let nodes = [[0, 0], [1000, 0], [2000, 500], [2000, 500]];
        let mut net = Network::new(&nodes);
        // 2-point straight edge
        net.edge(0, 1);
        // Multi-point with adjacent duplicates carrying different elevations
        let s1 = net.edge(1, 2);
        s1.shape = vec![nodes[1], nodes[1], [1500, 250], [1500, 250], nodes[2]];
        // Degenerate zero-length duplicate endpoints (triggers `< 2` fallback)
        let s2 = net.edge(2, 3);
        s2.shape = vec![nodes[2], nodes[2]];
        let mut g = net.build();
        let ele: Vec<i16> = vec![100, i16::MIN, 110, 125, i16::MIN, 140, 155, 200, 250];
        assert_eq!(ele.len(), g.geom.len());
        g.geom_ele = Box::leak(ele.into_boxed_slice());

        for e in 0..g.n_edges() as u32 {
            for dir in [e * 2, e * 2 + 1] {
                let (got_pts, got_ele) = full_edge(&g, dir);
                let (want_pts, want_ele) = reference_full_edge(&g, dir);
                assert_eq!(got_pts.len(), want_pts.len(), "pts len for de={dir}");
                for (a, b) in got_pts.iter().zip(&want_pts) {
                    assert_eq!(a[0].to_bits(), b[0].to_bits(), "lon bits for de={dir}");
                    assert_eq!(a[1].to_bits(), b[1].to_bits(), "lat bits for de={dir}");
                }
                assert_eq!(got_ele.len(), want_ele.len(), "ele len for de={dir}");
                for (&a, &b) in got_ele.iter().zip(&want_ele) {
                    if b.is_nan() {
                        assert!(a.is_nan(), "expected NaN for de={dir}");
                    } else {
                        assert_eq!(a.to_bits(), b.to_bits(), "ele bits for de={dir}");
                    }
                }
            }
        }
    }

    #[test]
    fn climbing_matches_reference_on_special_values() {
        let cases: &[&[f32]] = &[
            &[],
            &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY],
            &[f32::NAN, 10.0, 10.5, 11.0, f32::NAN, 9.5, f32::INFINITY, 12.25, f32::NEG_INFINITY, 11.25],
            &[100.0, 99.0, 100.0, 99.0001, 98.0, 105.5],
        ];
        for &case in cases {
            let (gu, gd) = climbing(case);
            let (wu, wd) = reference_climbing(case);
            assert_eq!(gu.to_bits(), wu.to_bits(), "up mismatch on {case:?}");
            assert_eq!(gd.to_bits(), wd.to_bits(), "down mismatch on {case:?}");
        }
    }

    #[test]
    fn assembled_distance_matches_assemble_bit_for_bit() {
        use crate::cost::{Metric, Params};

        let snap_at = |g: &Graph, e: u32, seg: usize, t: f64| -> Snap {
            let pts = g.edge_points(e as usize);
            let i = seg.min(pts.len() - 2);
            let a = [to_deg(pts[i][0]), to_deg(pts[i][1])];
            let b = [to_deg(pts[i + 1][0]), to_deg(pts[i + 1][1])];
            Snap {
                edge: e,
                seg: i as u32,
                point: [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t],
                frac: (i as f64 + t) / (pts.len() - 1) as f64,
                dist_m: 0.0,
                original: None,
                dir: None,
            }
        };

        let nodes = [[0, 0], [100_000, 0], [250_000, 50_000], [400_000, 20_000], [400_000, 20_000]];
        let mut net = Network::new(&nodes);
        // Edge 0: multi-point with consecutive duplicate vertices.
        let s0 = net.edge(0, 1);
        s0.shape = vec![nodes[0], nodes[0], [40_000, 10_000], [40_000, 10_000], [80_000, -5_000], nodes[1]];
        // Edge 1: simple 2-point straight edge.
        net.edge(1, 2);
        // Edge 2: 3-point edge.
        let s2 = net.edge(2, 3);
        s2.shape = vec![nodes[2], [320_000, 80_000], nodes[3]];
        // Edge 3: degenerate zero-length duplicate edge.
        let s3 = net.edge(3, 4);
        s3.shape = vec![nodes[3], nodes[3]];
        let g = net.build();
        let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());

        let mk_found = |des: Vec<u32>| Found {
            same_edge: des.len() == 1,
            des,
            sides: Vec::new(),
            weight: 1.0,
            settled: 7,
        };

        let check = |name: &str, des: Vec<u32>, src: &Snap, dst: &Snap| {
            let f = mk_found(des);
            let got = assembled_distance(&g, &f, src, dst);
            let want = assemble(&g, &m, &f, src, dst).distance;
            assert_eq!(got.to_bits(), want.to_bits(), "{name}: got={got:?} want={want:?}");
        };

        let s_dummy = snap_at(&g, 0, 0, 0.0);
        // 0 edges.
        check("empty", vec![], &s_dummy, &s_dummy);

        // 1 edge: forward and backward, including same-segment, cross-segment,
        // inverted order, identical points, and degenerate zero-length edge.
        for e in 0..4u32 {
            let segs = g.edge_points(e as usize).len() - 1;
            for dir in [e * 2, e * 2 + 1] {
                for sa in 0..segs {
                    for sb in 0..segs {
                        for ta in [0.0, 0.3, 1.0] {
                            for tb in [0.0, 0.7, 1.0] {
                                let a = snap_at(&g, e, sa, ta);
                                let b = snap_at(&g, e, sb, tb);
                                check(&format!("single de={dir} sa={sa}/{ta} sb={sb}/{tb}"), vec![dir], &a, &b);
                            }
                        }
                    }
                }
            }
        }

        // 1 edge with out-of-range segment index (exercises clamping in partial/partial_distance).
        let clamped_a = Snap {
            seg: 99,
            ..snap_at(&g, 1, 0, 0.25)
        };
        let clamped_b = Snap {
            seg: 99,
            ..snap_at(&g, 1, 0, 0.75)
        };
        check("single clamped fwd", vec![2], &clamped_a, &clamped_b);
        check("single clamped rev", vec![3], &clamped_a, &clamped_b);

        // 2 edges: all direction combinations and zero-length snapped junctions.
        for d0 in [0, 1] {
            for d1 in [2, 3] {
                let a_mid = snap_at(&g, 0, 2, 0.4);
                let b_mid = snap_at(&g, 1, 0, 0.6);
                check(&format!("two-edge mid {d0}->{d1}"), vec![d0, d1], &a_mid, &b_mid);
                let a_end = snap_at(&g, 0, 4, 1.0);
                let b_start = snap_at(&g, 1, 0, 0.0);
                check(&format!("two-edge junction {d0}->{d1}"), vec![d0, d1], &a_end, &b_start);
            }
        }

        // 3 and 4 edges: interior edges summed in exact order, including degenerate edge.
        let a0 = snap_at(&g, 0, 1, 0.2);
        let b2 = snap_at(&g, 2, 1, 0.8);
        let b3 = snap_at(&g, 3, 0, 0.5);
        check("three-edge fwd", vec![0, 2, 4], &a0, &b2);
        check("three-edge mixed", vec![1, 2, 5], &a0, &b2);
        check("four-edge with degen end", vec![0, 2, 4, 6], &a0, &b3);
        check("four-edge with degen interior", vec![0, 6, 2, 5], &a0, &b2);
        check("three-edge zero-length ends", vec![0, 2, 4], &snap_at(&g, 0, 4, 1.0), &snap_at(&g, 2, 0, 0.0));
    }
}
