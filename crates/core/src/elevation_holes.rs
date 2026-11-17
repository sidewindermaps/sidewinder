//! Where a map's streets have no elevation: street length per 1° square, and
//! how much of it has none. A square with streets and no elevation at all is
//! a missing or unreadable elevation tile, and its routes would read as flat;
//! one partly without (a coast, a pier) is usually the tile's edge. Ferries
//! are counted apart. On marked maps car-only roads are counted apart too;
//! unmarked maps retain their original street totals and height verdict.

use crate::geo::{haversine, to_deg};
use crate::graph::{Graph, W_FERRY};
use std::collections::BTreeMap;

/// One 1° square, by its south-west corner (whole degrees).
#[derive(Default)]
pub struct Square {
    pub lat: i32,
    pub lon: i32,
    /// Rider street length in the square, km: excludes ferries and car-only roads.
    pub km: f64,
    /// Of which with no elevation at one end or both, km.
    pub missing_km: f64,
    /// Ferries in the square, and those without elevation, km. They never fail it.
    pub ferry_km: f64,
    pub ferry_missing_km: f64,
    /// Closed roads no rider can use, counted apart from the height gate.
    pub car_km: f64,
    pub car_missing_km: f64,
}

impl Square {
    pub fn missing_share(&self) -> f64 {
        if self.km > 0.0 { self.missing_km / self.km } else { 0.0 }
    }

    /// At least `min_km` of streets, and elevation on under 1% of them.
    pub fn fails(&self, min_km: f64) -> bool {
        self.km >= min_km && self.missing_share() > 0.99
    }
}

/// Every square with streets or ferries: each piece of a stretch's line counts
/// in the square its first point is in, as missing when either end has no
/// elevation.
pub fn squares(g: &Graph) -> Vec<Square> {
    let mut by_corner: BTreeMap<(i32, i32), Square> = BTreeMap::new();
    for e in 0..g.n_edges() {
        let w = g.way_of(e as u32 * 2);
        let ferry = w.has(W_FERRY);
        let car = g.car_roads && !w.has(crate::graph::W_BIKE | crate::graph::W_FOOT) && w.has3(crate::graph::W3_CLOSED);
        let (a, b) = (g.edge_geom[e] as usize, g.edge_geom[e + 1] as usize);
        let (pts, ele) = (&g.geom[a..b], &g.geom_ele[a..b]);
        for k in 1..pts.len() {
            let (p, q) = (pts[k - 1], pts[k]);
            let km = haversine([to_deg(p[0]), to_deg(p[1])], [to_deg(q[0]), to_deg(q[1])]) / 1000.0;
            let missing = if ele[k - 1] == i16::MIN || ele[k] == i16::MIN { km } else { 0.0 };
            let (lat, lon) = (p[1].div_euclid(10_000_000), p[0].div_euclid(10_000_000));
            let square = by_corner.entry((lat, lon)).or_insert_with(|| Square { lat, lon, ..Square::default() });
            if ferry {
                square.ferry_km += km;
                square.ferry_missing_km += missing;
            } else if car {
                square.car_km += km;
                square.car_missing_km += missing;
            } else {
                square.km += km;
                square.missing_km += missing;
            }
        }
    }
    by_corner.into_values().collect()
}
