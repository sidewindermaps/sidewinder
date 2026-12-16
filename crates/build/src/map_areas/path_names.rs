//! Sidewalk and path association with nearby parallel and crossing named streets.

use super::Pieces;
use rayon::prelude::*;
use sidewinder_core::geo::to_deg;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::RoadClass;
use std::collections::HashMap;

/// A sidewalk is this close to its street's line (a wide boulevard's are furthest).
pub(super) const BESIDE_M: f64 = 20.0;
/// ...and runs this close to its direction, in degrees.
const IN_LINE: f64 = 25.0;
/// A line this close to a street's runs along it, not across.
const MIN_CROSSING_ANGLE: f64 = 25.0;
/// Paths are looked at every this many metres for the street beside them.
const NAME_SAMPLE_M: f64 = 5.0;
/// Named streets are found through a grid of cells this many metres across.
const NAME_CELL_M: f64 = 50.0;
/// The sphere used by geo::haversine and the graph's stretch lengths.
const NAME_DEG_M: f64 = 6_371_008.8 * std::f64::consts::PI / 180.0;
/// Fixed longitude cells, about NAME_CELL_M wide at the equator. Queries
/// widen with latitude. An integer period keeps the cells joined at ±180.
const NAME_LNG_CELLS: i64 = (360.0 * NAME_DEG_M / NAME_CELL_M) as i64;

fn name_cell(p: [f64; 2]) -> (i64, i64) {
    (
        ((p[0] + 180.0) / 360.0 * NAME_LNG_CELLS as f64).floor() as i64,
        (p[1] * NAME_DEG_M / NAME_CELL_M).floor() as i64,
    )
}

fn wrap_lng(d: f64) -> f64 {
    (d + 180.0).rem_euclid(360.0) - 180.0
}

/// A shared tangent frame for a path segment and every street compared
/// with it. All distances, angles and credited lengths use these metres.
#[derive(Clone, Copy)]
struct NameFrame {
    origin: [f64; 2],
    kx: f64,
}

impl NameFrame {
    fn new(a: [f64; 2], b: [f64; 2]) -> Self {
        let lat = (a[1] + b[1]) / 2.0;
        Self {
            origin: [a[0], lat],
            kx: (NAME_DEG_M * lat.to_radians().cos()).max(1e-9),
        }
    }

    fn project(self, p: [f64; 2]) -> (f64, f64) {
        (wrap_lng(p[0] - self.origin[0]) * self.kx, (p[1] - self.origin[1]) * NAME_DEG_M)
    }

    fn unproject(self, p: (f64, f64)) -> [f64; 2] {
        [self.origin[0] + p.0 / self.kx, self.origin[1] + p.1 / NAME_DEG_M]
    }
}

/// A named street's piece, in the path segment's local frame, with the name.
#[derive(Clone, Copy)]
pub(super) struct Named {
    pub(super) a: (f64, f64),
    pub(super) b: (f64, f64),
    pub(super) name: u32,
}

fn is_named_street(g: &Graph, e: usize) -> bool {
    let w = g.way_of((e * 2) as u32);
    w.name != 0
        && !w.has2(graph::W2_AREA)
        && matches!(
            w.rc(),
            RoadClass::Trunk
                | RoadClass::Primary
                | RoadClass::Secondary
                | RoadClass::Tertiary
                | RoadClass::Unclassified
                | RoadClass::Residential
                | RoadClass::LivingStreet
                | RoadClass::Pedestrian
                | RoadClass::Service
        )
}

fn is_unnamed_path(g: &Graph, e: usize) -> bool {
    let w = g.way_of((e * 2) as u32);
    w.name == 0
        && matches!(
            w.rc(),
            RoadClass::Footway | RoadClass::Path | RoadClass::Cycleway | RoadClass::Pedestrian | RoadClass::Track
        )
}

/// The smallest angle between two directions, ignoring which way they run (0..90).
fn line_angle(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    let x = ((b.1 - a.1).atan2(b.0 - a.0) - (d.1 - c.1).atan2(d.0 - c.0)).to_degrees().abs() % 180.0;
    x.min(180.0 - x)
}

pub(super) fn to_segment(p: (f64, f64), s: &Named) -> f64 {
    let (sx, sy) = (s.b.0 - s.a.0, s.b.1 - s.a.1);
    let l2 = (sx * sx + sy * sy).max(1e-12);
    let t = (((p.0 - s.a.0) * sx + (p.1 - s.a.1) * sy) / l2).clamp(0.0, 1.0);
    (p.0 - (s.a.0 + t * sx)).hypot(p.1 - (s.a.1 + t * sy))
}

/// Where a-b meets the street's piece, as a share along a-b.
fn intersect(a: (f64, f64), b: (f64, f64), s: &Named) -> Option<f64> {
    let (rx, ry) = (b.0 - a.0, b.1 - a.1);
    let (sx, sy) = (s.b.0 - s.a.0, s.b.1 - s.a.1);
    let denom = rx * sy - ry * sx;
    if denom.abs() < 1e-9 {
        return None;
    }
    let (qx, qy) = (s.a.0 - a.0, s.a.1 - a.1);
    let t = (qx * sy - qy * sx) / denom;
    let u = (qx * ry - qy * rx) / denom;
    ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then_some(t)
}

/// What each unnamed path is to the named streets around it: the street it
/// runs beside for most of its length (and how far), and the first street
/// it crosses, worked out per stretch at build.
pub fn path_names(g: &Graph) -> Vec<graph::PathName> {
    let deg = |p: [i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    let named = Pieces::new(g, |e| is_named_street(g, e), |p| name_cell(deg(p)), Some(NAME_LNG_CELLS));
    let named = &named;
    let mut out: Vec<graph::PathName> = (0..g.n_edges())
        .into_par_iter()
        .filter(|&e| is_unnamed_path(g, e))
        .filter_map(|e| {
            let pts = g.edge_points(e);
            let mut by_name: HashMap<u32, f64> = HashMap::new();
            let mut crosses = 0;
            for w in pts.windows(2) {
                let frame = NameFrame::new(deg(w[0]), deg(w[1]));
                let (a, b) = (frame.project(deg(w[0])), frame.project(deg(w[1])));
                let near = |p: (f64, f64), pad: f64| {
                    let p = frame.unproject(p);
                    let (dx, dy) = ((pad / frame.kx).min(180.0), pad / NAME_DEG_M);
                    let (lo, hi) = (name_cell([p[0] - dx, p[1] - dy]), name_cell([p[0] + dx, p[1] + dy]));
                    (lo.0..=hi.0)
                        .flat_map(move |x| (lo.1..=hi.1).map(move |y| (x, y)))
                        .flat_map(move |(x, y)| named.at(x.rem_euclid(NAME_LNG_CELLS), y))
                        .map(move |&(_, e, i)| {
                            let pts = g.edge_points(e as usize);
                            Named {
                                a: frame.project(deg(pts[i as usize])),
                                b: frame.project(deg(pts[i as usize + 1])),
                                name: g.way_of(e * 2).name,
                            }
                        })
                };
                let len = (b.0 - a.0).hypot(b.1 - a.1);
                if len == 0.0 {
                    continue;
                }
                let n = ((len / NAME_SAMPLE_M) as usize).max(1);
                for i in 0..n {
                    let t = (i as f64 + 0.5) / n as f64;
                    let p = (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1));
                    let best = near(p, BESIDE_M)
                        .filter(|s| line_angle(a, b, s.a, s.b) <= IN_LINE)
                        .map(|s| (to_segment(p, &s), s.name))
                        .filter(|&(d, _)| d <= BESIDE_M)
                        .min_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal));
                    if let Some((_, name)) = best {
                        *by_name.entry(name).or_default() += len / n as f64;
                    }
                }
                if crosses == 0 {
                    let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
                    crosses = near(mid, len / 2.0 + 1.0)
                        .filter(|s| line_angle(a, b, s.a, s.b) >= MIN_CROSSING_ANGLE)
                        .filter_map(|s| intersect(a, b, &s).map(|t| (t, s.name)))
                        .min_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal))
                        .map_or(0, |(_, name)| name);
                }
            }
            // The street beside it for the most metres; a tie goes to the
            // lower name number, so each build says the same.
            let (beside, metres) = by_name
                .into_iter()
                .max_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal).then(y.0.cmp(&x.0)))
                .unwrap_or((0, 0.0));
            (beside != 0 || crosses != 0).then(|| graph::PathName {
                edge: e as u32,
                beside,
                beside_dm: (metres * 10.0).round() as u32,
                crosses,
            })
        })
        .collect();
    out.sort_by_key(|p| p.edge);
    out
}
