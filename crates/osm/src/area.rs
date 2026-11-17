//! Areas from OSM's ways: a closed way, or a multipolygon relation's member
//! ways, assembled into polygons the way osmium's export assembles them
//! (libosmium's area assembler), so a reader of OSM needs no osmium.
//!
//! The rules, each osmium's:
//! - **Segments, not ways.** Every member way is cut into its segments (a
//!   node at the same place as the one before it adds none). A segment that
//!   comes twice cancels out, in pairs: two ways drawn along the same line
//!   (a shared edge between two outers) leave nothing there, three leave
//!   one. osmium takes a relation's member way once however often it's
//!   listed; so should a caller. Roles are not read: where a ring is decides
//!   whether it's an outer or an inner.
//! - **Valid or nothing.** Two segments that cross, touch anywhere but at a
//!   shared end, or run along each other make no area at all, and nor does
//!   a ring left open (a place where an odd number of segments meet), or
//!   no segments at all.
//! - **Rings** are walked along the segments, from the lowest one not yet
//!   used (by place: longitude, then latitude), keeping the area on the
//!   walk's left: at a place where more than two segments meet (rings
//!   touching at a point), the walk takes the first segment clockwise from
//!   the one it came by, so it goes round one piece of the area and never
//!   crosses into the next, and it splits off a ring each time it comes
//!   back to a place it has passed. So two outers touching at two points
//!   are two outers, not one outer with a hole between them.
//! - **Outer or inner** by how many other rings hold it: none or an even
//!   number, an outer; odd, an inner of the smallest ring holding it. An
//!   island in a hole is an outer of its own.
//! - **Out:** each outer with its inners; outers counterclockwise, inners
//!   clockwise, every ring closed (its first place again at its end). A
//!   ring starts at its lowest place, or, through places where rings touch,
//!   at the lowest of those. Rings through such places come first, then
//!   the rest, each by where it starts, then (touching rings starting at
//!   one place) the one lying west of it first; inners by where they start.
//!
//! Measured against osmium 1.19.1 (#205, MEASUREMENTS "Map areas without
//! osmium"): every way area and every relation's shape alike on Missouri,
//! the Netherlands and swus; in 0.2 to 1.3% of relations, rings where
//! several touch come in another order or start at another of their places.
//!
//! Places are osmium's: 1e-7 degrees, `[lon, lat]`. All arithmetic is exact
//! (integers), so the answer never depends on rounding.

use std::collections::HashMap;

/// A place: longitude and latitude in 1e-7 degrees.
pub type Location = [i32; 2];

/// One outer ring and the inner rings (holes) it holds, each closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Polygon {
    pub outer: Vec<Location>,
    pub inners: Vec<Vec<Location>>,
}

/// Why ways make no area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// No segments, or all of them cancelled out.
    Empty,
    /// A ring left open: an odd number of segments meet somewhere.
    Open,
    /// Two segments cross, touch away from their ends, or overlap.
    Intersection,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Problem::Empty => "no segments",
            Problem::Open => "a ring left open",
            Problem::Intersection => "segments that cross or overlap",
        })
    }
}

type Segment = (Location, Location);

/// The sign of the turn a → b → c: positive to the left.
fn orient(a: Location, b: Location, c: Location) -> i32 {
    let (ax, ay) = (i128::from(a[0]), i128::from(a[1]));
    let v = (i128::from(b[0]) - ax) * (i128::from(c[1]) - ay) - (i128::from(b[1]) - ay) * (i128::from(c[0]) - ax);
    v.signum() as i32
}

/// Whether two segments (each lowest place first) meet anywhere but at a
/// shared end: crossing, an end on the other's middle, or overlapping.
fn intersect(s: Segment, t: Segment) -> bool {
    let (o1, o2) = (orient(s.0, s.1, t.0), orient(s.0, s.1, t.1));
    if o1 == 0 && o2 == 0 {
        // On one line, where places in order are places along it: they
        // overlap if they share more than an end.
        return s.0.max(t.0) < s.1.min(t.1);
    }
    if s.0 == t.0 || s.0 == t.1 || s.1 == t.0 || s.1 == t.1 {
        return false;
    }
    let (o3, o4) = (orient(t.0, t.1, s.0), orient(t.0, t.1, s.1));
    o1 * o2 <= 0 && o3 * o4 <= 0
}

/// Whether the area (inside an odd number of the rings the segments make,
/// whichever way they're joined) is on the left of segment `i` walked from
/// its lowest place: counted along a ray from its middle, west (or north,
/// for a segment running east), never through a segment's end.
fn left_inside(segs: &[Segment], i: usize) -> bool {
    let (a, b) = segs[i];
    // Doubled, so the middle is whole.
    let m = [i128::from(a[0]) + i128::from(b[0]), i128::from(a[1]) + i128::from(b[1])];
    let (along, across) = if a[1] != b[1] { (1, 0) } else { (0, 1) };
    let mut odd = false;
    // Sorted by their lowest place: those starting east of the middle
    // can't cross a ray west or north from it.
    let end = segs.partition_point(|s| i128::from(s.0[0]) * 2 <= m[0]);
    for (j, s) in segs[..end].iter().enumerate() {
        let (p, q) = (
            [i128::from(s.0[0]) * 2, i128::from(s.0[1]) * 2],
            [i128::from(s.1[0]) * 2, i128::from(s.1[1]) * 2],
        );
        if j == i || (p[along] > m[along]) == (q[along] > m[along]) {
            continue;
        }
        // Where it meets the ray's line, against the middle: west of it
        // (a ray across), or north of it (a ray along).
        let d = q[along] - p[along];
        let lhs = (p[across] - m[across]) * d + (q[across] - p[across]) * (m[along] - p[along]);
        let crossed = if across == 0 { (lhs < 0) == (d > 0) } else { (lhs > 0) == (d > 0) };
        if crossed {
            odd = !odd;
        }
    }
    // West is left walking north; north is left walking east.
    if along == 1 { odd == (b[1] > a[1]) } else { odd }
}

/// Which of `a` and `b` (seen from `at`) comes first turning clockwise
/// from `back`. None is in `back`'s direction: they'd overlap.
fn clockwise(at: Location, back: Location, a: Location, b: Location) -> std::cmp::Ordering {
    // 0: clockwise of back by less than half a turn; 1: straight on; 2: more.
    let half = |d: Location| match orient(at, back, d) {
        o if o < 0 => 0,
        0 => 1,
        _ => 2,
    };
    half(a).cmp(&half(b)).then_with(|| match orient(at, a, b) {
        o if o < 0 => std::cmp::Ordering::Less,
        0 => std::cmp::Ordering::Equal,
        _ => std::cmp::Ordering::Greater,
    })
}

/// Where a ring lies from its first place: the direction halfway round
/// its corner there (from its first segment, counterclockwise to its last),
/// in turns counterclockwise from north. Rings touching where they start
/// come west of it first, as osmium orders them.
fn bearing(ring: &[Location]) -> u64 {
    let angle = |p: Location| (f64::from(p[1]) - f64::from(ring[0][1])).atan2(f64::from(p[0]) - f64::from(ring[0][0]));
    let tau = std::f64::consts::TAU;
    let (first, last) = (angle(ring[1]), angle(ring[ring.len() - 2]));
    let sweep = (last - first).rem_euclid(tau);
    let mid = first + sweep / 2.0 - std::f64::consts::FRAC_PI_2;
    (mid.rem_euclid(tau) / tau * 1e12) as u64
}

/// Twice a ring's signed area (positive counterclockwise), exactly.
fn area2(ring: &[Location]) -> i128 {
    let o = ring[0];
    let mut s = 0i128;
    for w in ring.windows(2) {
        let (ax, ay) = (i128::from(w[0][0]) - i128::from(o[0]), i128::from(w[0][1]) - i128::from(o[1]));
        let (bx, by) = (i128::from(w[1][0]) - i128::from(o[0]), i128::from(w[1][1]) - i128::from(o[1]));
        s += ax * by - bx * ay;
    }
    s
}

/// Whether a point (in doubled coordinates, so a segment's middle is a
/// whole number) is inside a ring; never on it, as the rings don't meet.
fn holds(ring: &[Location], p: [i64; 2]) -> bool {
    let mut inside = false;
    for w in ring.windows(2) {
        let (a, b) = (
            [i64::from(w[0][0]) * 2, i64::from(w[0][1]) * 2],
            [i64::from(w[1][0]) * 2, i64::from(w[1][1]) * 2],
        );
        if (a[1] > p[1]) != (b[1] > p[1]) {
            // Where the edge is at p's latitude, against p's longitude:
            // x = a.x + (b.x - a.x) * (p.y - a.y) / (b.y - a.y), compared
            // without dividing.
            let (dy, num) = (i128::from(b[1] - a[1]), i128::from(b[0] - a[0]) * i128::from(p[1] - a[1]));
            let lhs = i128::from(p[0] - a[0]) * dy;
            if if dy > 0 { lhs < num } else { lhs > num } {
                inside = !inside;
            }
        }
    }
    inside
}

/// The polygons the ways make, or why they make none.
pub fn assemble<'a>(ways: impl IntoIterator<Item = &'a [Location]>) -> Result<Vec<Polygon>, Problem> {
    let mut segs: Vec<Segment> = Vec::new();
    for way in ways {
        for w in way.windows(2) {
            if w[0] != w[1] {
                segs.push((w[0].min(w[1]), w[0].max(w[1])));
            }
        }
    }
    segs.sort_unstable();
    // Twice the same segment cancels out, in pairs.
    let mut kept = Vec::with_capacity(segs.len());
    let mut i = 0;
    while i < segs.len() {
        if i + 1 < segs.len() && segs[i] == segs[i + 1] {
            i += 2;
        } else {
            kept.push(segs[i]);
            i += 1;
        }
    }
    let segs = kept;
    if segs.is_empty() {
        return Err(Problem::Empty);
    }
    // Sorted by their lowest place, a segment can only meet those after it
    // that start no further east than it ends.
    for (i, s) in segs.iter().enumerate() {
        let (lo, hi) = (s.0[1].min(s.1[1]), s.0[1].max(s.1[1]));
        for t in &segs[i + 1..] {
            if t.0[0] > s.1[0] {
                break;
            }
            if t.0[1].max(t.1[1]) < lo || t.0[1].min(t.1[1]) > hi {
                continue;
            }
            if intersect(*s, *t) {
                return Err(Problem::Intersection);
            }
        }
    }
    // Each place's segments, in the segments' order.
    let mut ends: Vec<(Location, u32)> = segs.iter().enumerate().flat_map(|(i, s)| [(s.0, i as u32), (s.1, i as u32)]).collect();
    ends.sort_unstable();
    let mut at: HashMap<Location, (u32, u32)> = HashMap::new();
    let mut k = 0;
    while k < ends.len() {
        let loc = ends[k].0;
        let start = k;
        while k < ends.len() && ends[k].0 == loc {
            k += 1;
        }
        if !(k - start).is_multiple_of(2) {
            return Err(Problem::Open);
        }
        at.insert(loc, (start as u32, k as u32));
    }
    let complex = at.values().any(|&(from, to)| to - from > 2);
    let mut used = vec![false; segs.len()];
    let mut rings: Vec<Vec<Location>> = Vec::new();
    let mut path: Vec<Location> = Vec::new();
    let mut on_path: HashMap<Location, usize> = HashMap::new();
    let other = |s: Segment, l: Location| if s.0 == l { s.1 } else { s.0 };
    for first in 0..segs.len() {
        if used[first] {
            continue;
        }
        // Along the lowest segment not yet used, the way that keeps the
        // area on the walk's left. Only where rings touch does the way
        // matter, so only then is it worked out.
        let (start, next) = if !complex || left_inside(&segs, first) {
            segs[first]
        } else {
            (segs[first].1, segs[first].0)
        };
        used[first] = true;
        path.clear();
        on_path.clear();
        path.push(start);
        on_path.insert(start, 0);
        let mut prev = start;
        let mut here = next;
        loop {
            if let Some(&k) = on_path.get(&here) {
                // Back at a place passed before: the loop since is a ring.
                let mut ring = path.split_off(k);
                for l in &ring[1..] {
                    on_path.remove(l);
                }
                ring.push(here);
                path.push(here);
                rings.push(ring);
                if path.len() == 1 {
                    break;
                }
            } else {
                on_path.insert(here, path.len());
                path.push(here);
            }
            // Onwards by the first segment clockwise from the one it came
            // by: the walk keeps one face on its left, so where rings touch
            // it goes round that face and never crosses into the next.
            let (from, to) = at[&here];
            let Some(s) = ends[from as usize..to as usize]
                .iter()
                .map(|e| e.1 as usize)
                .filter(|&i| !used[i])
                .min_by(|&i, &j| clockwise(here, prev, other(segs[i], here), other(segs[j], here)))
            else {
                // Every place has an even number of segments, so a walk
                // only ends where it started.
                unreachable!("a walk stopped away from its start");
            };
            used[s] = true;
            prev = here;
            here = other(segs[s], here);
        }
    }
    // How many rings hold each: tested at the middle of its first segment,
    // which can't be on another ring.
    let boxes: Vec<[i32; 4]> = rings
        .iter()
        .map(|r| {
            r.iter().fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |b, p| {
                [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])]
            })
        })
        .collect();
    let probe = |r: &[Location]| [i64::from(r[0][0]) + i64::from(r[1][0]), i64::from(r[0][1]) + i64::from(r[1][1])];
    let holders: Vec<Vec<usize>> = rings
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let p = probe(r);
            (0..rings.len())
                .filter(|&j| {
                    let b = boxes[j];
                    j != i
                        && p[0] >= i64::from(b[0]) * 2
                        && p[0] <= i64::from(b[2]) * 2
                        && p[1] >= i64::from(b[1]) * 2
                        && p[1] <= i64::from(b[3]) * 2
                        && holds(&rings[j], p)
                })
                .collect()
        })
        .collect();
    let depth: Vec<usize> = holders.iter().map(Vec::len).collect();
    // A ring through a place where rings touch (more than two segments
    // meet) starts at the lowest such place on it, as osmium's do; any
    // other at its lowest place.
    let touching = |l: &Location| at.get(l).is_some_and(|&(from, to)| to - from > 2);
    let mut rings: Vec<(bool, u64, Vec<Location>)> = rings
        .into_iter()
        .zip(&depth)
        .map(|(mut ring, &d)| {
            let n = ring.len() - 1;
            let split = ring[..n]
                .iter()
                .enumerate()
                .filter(|(_, l)| touching(l))
                .min_by_key(|(_, l)| **l)
                .map(|(k, _)| k);
            let k = split.unwrap_or_else(|| (0..n).min_by_key(|&k| ring[k]).unwrap());
            ring.pop();
            ring.rotate_left(k);
            ring.push(ring[0]);
            // Outers counterclockwise, inners clockwise, from where they start.
            let a = area2(&ring);
            if (d.is_multiple_of(2) && a < 0) || (!d.is_multiple_of(2) && a > 0) {
                ring[1..n].reverse();
            }
            let bearing = bearing(&ring);
            (split.is_some(), bearing, ring)
        })
        .collect();
    // Rings through touching places first, then the rest; each by where
    // it starts, then (rings touching there) by where it lies from there.
    let mut order: Vec<usize> = (0..rings.len()).collect();
    order.sort_by_key(|&i| (!rings[i].0, rings[i].2[0], rings[i].1));
    let mut polygons: Vec<Polygon> = Vec::new();
    let mut polygon_of: Vec<Option<usize>> = vec![None; rings.len()];
    for &i in &order {
        if depth[i].is_multiple_of(2) {
            polygon_of[i] = Some(polygons.len());
            polygons.push(Polygon {
                outer: std::mem::take(&mut rings[i].2),
                inners: Vec::new(),
            });
        }
    }
    order.sort_by_key(|&i| (rings[i].2.first().copied(), rings[i].1));
    for &i in &order {
        if !depth[i].is_multiple_of(2) {
            // The smallest ring holding it: the one holding it that's held
            // by one fewer.
            let parent = holders[i].iter().copied().find(|&j| depth[j] + 1 == depth[i]).expect("an inner ring's outer");
            let inner = std::mem::take(&mut rings[i].2);
            polygons[polygon_of[parent].expect("an outer ring")].inners.push(inner);
        }
    }
    Ok(polygons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(x: i32, y: i32, s: i32) -> Vec<Location> {
        vec![[x, y], [x + s, y], [x + s, y + s], [x, y + s], [x, y]]
    }

    fn one(ways: &[Vec<Location>]) -> Result<Vec<Polygon>, Problem> {
        assemble(ways.iter().map(Vec::as_slice))
    }

    #[test]
    fn a_closed_way_starts_at_its_lowest_place_counterclockwise() {
        // Drawn clockwise from its top right corner.
        let way = vec![[10, 10], [10, 0], [0, 0], [0, 10], [10, 10]];
        let p = one(&[way]).unwrap();
        assert_eq!(
            p,
            vec![Polygon {
                outer: square(0, 0, 10),
                inners: vec![]
            }]
        );
    }

    #[test]
    fn a_hole_goes_with_its_outer_clockwise_and_an_island_in_it_stands_alone() {
        let p = one(&[square(0, 0, 100), square(10, 10, 50), square(20, 20, 10)]).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].outer, square(0, 0, 100));
        assert_eq!(p[0].inners, vec![vec![[10, 10], [10, 60], [60, 60], [60, 10], [10, 10]]]);
        assert_eq!(
            p[1],
            Polygon {
                outer: square(20, 20, 10),
                inners: vec![]
            }
        );
    }

    #[test]
    fn ways_join_end_to_end_whatever_their_direction() {
        let a = vec![[0, 0], [10, 0], [10, 10]];
        let b = vec![[0, 0], [0, 10], [10, 10]];
        assert_eq!(one(&[a, b]).unwrap()[0].outer, square(0, 0, 10));
    }

    #[test]
    fn a_shared_edge_cancels_and_a_repeated_node_adds_nothing() {
        // Two outers side by side, sharing their middle edge: one outline.
        let left = vec![[0, 0], [10, 0], [10, 0], [10, 10], [0, 10], [0, 0]];
        let right = vec![[10, 0], [20, 0], [20, 10], [10, 10], [10, 0]];
        let p = one(&[left, right]).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].outer, vec![[0, 0], [10, 0], [20, 0], [20, 10], [10, 10], [0, 10], [0, 0]]);
        // The same way twice is nothing at all.
        assert_eq!(one(&[square(0, 0, 10), square(0, 0, 10)]), Err(Problem::Empty));
    }

    #[test]
    fn rings_touching_at_a_point_stay_separate() {
        // A figure of eight, as one way through its waist twice.
        let eight = vec![[0, 0], [10, 10], [20, 0], [20, 20], [10, 10], [0, 20], [0, 0]];
        let p = one(&[eight]).unwrap();
        assert_eq!(p.len(), 2);
        assert!(p.iter().all(|p| p.outer.len() == 4 && p.inners.is_empty()));
        // Two outers touching at two points, a gap between them: two outers,
        // as osmium has them, not one outline round both with the gap a hole.
        let west = vec![[0, 5], [10, 0], [8, 5], [10, 10], [0, 5]];
        let east = vec![[10, 0], [20, 5], [10, 10], [12, 5], [10, 0]];
        let p = one(&[west, east]).unwrap();
        assert_eq!(p.len(), 2);
        assert!(p.iter().all(|p| p.inners.is_empty()));
        assert_eq!(
            p[0].outer,
            vec![[10, 0], [8, 5], [10, 10], [0, 5], [10, 0]],
            "the west one first, from the lower touch"
        );
        assert_eq!(p[1].outer, vec![[10, 0], [20, 5], [10, 10], [12, 5], [10, 0]]);
        // A hole touching its outer at a corner is still a hole.
        let p = one(&[square(0, 0, 10), vec![[0, 0], [5, 2], [2, 5], [0, 0]]]).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].inners.len(), 1);
    }

    #[test]
    fn crossing_touching_overlapping_and_open_rings_make_nothing() {
        let bowtie = vec![[0, 0], [10, 10], [10, 0], [0, 10], [0, 0]];
        assert_eq!(one(&[bowtie]), Err(Problem::Intersection));
        // A corner of one on the middle of the other's edge.
        assert_eq!(one(&[square(0, 0, 10), vec![[10, 5], [20, 0], [20, 10], [10, 5]]]), Err(Problem::Intersection));
        // Two squares overlapping along part of an edge.
        assert_eq!(one(&[square(0, 0, 10), square(10, 5, 10)]), Err(Problem::Intersection));
        assert_eq!(one(&[vec![[0, 0], [10, 0], [10, 10]]]), Err(Problem::Open));
        assert_eq!(one(&[]), Err(Problem::Empty));
    }
}
