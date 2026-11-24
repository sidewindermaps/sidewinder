//! Where a trip in a mode ends near a point (`App::trip_end`): the point on
//! the road map a route to it would stop at, with one street preferred. A
//! geocoder's address is on a street; a trip to it should end on that
//! street, not in the alley behind or on the highway beside, though either
//! may be nearer. A family answers it beside its results (the cloud's
//! geocoder, `access`), and a route can end there unmoved: the point is
//! one routing's own snap keeps where it is.

use crate::{App, Map};
use sidewinder_core::cost::Params;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::plan::SNAP_M;
use std::cell::RefCell;
use std::collections::HashMap;

/// How far from the point a stretch of the preferred street may be and
/// still be taken over a nearer one, metres: a deep lot's street, past the
/// alley behind it; not a street a block away.
pub const PREFERRED_STREET_M: f64 = 150.0;

/// A street to prefer: a stretch whose street name `named` accepts, within
/// `within` metres. The test is the caller's, so it can fold spellings
/// ("Manchester Ave" and "Manchester Avenue") as it knows how.
pub struct Prefer<'f> {
    pub within: f64,
    pub named: &'f dyn Fn(&str) -> bool,
}

/// Where a trip ends.
pub struct TripEnd<'a> {
    /// On the road map, where a route to the point stops.
    pub point: [f64; 2],
    /// Metres from the point asked.
    pub distance: f64,
    /// The street it's on, as the map names it: the stretch's own name, or
    /// for an unnamed path, the street it runs beside (when the map's areas
    /// file says). None when it has neither.
    pub street: Option<&'static str>,
    /// Whether it's on the preferred street.
    pub preferred: bool,
    /// The map it's on, for an answer's `meta.maps` (`Map::stamp`).
    pub map: &'a Map,
}

/// A stretch's street: its own name, else the street an unnamed path runs
/// beside.
fn street_of(g: &Graph, e: u32) -> Option<&'static str> {
    let own = g.name(g.way_of(e * 2).name);
    if !own.is_empty() {
        return Some(own);
    }
    g.path_name(e).filter(|p| p.beside != 0).map(|p| g.name(p.beside)).filter(|n| !n.is_empty())
}

impl App {
    /// Where a trip under `params` (a mode's profile and preferences, as a
    /// route takes them) to `p` ends: with `prefer`, the nearest stretch of
    /// that street within its reach, else the ordinary snap a route makes
    /// (within `SNAP_M`). None off every map, with nothing usable near, or
    /// by car on a map without driving.
    pub fn trip_end(&self, params: &Params, p: [f64; 2], prefer: Option<&Prefer>) -> Option<TripEnd<'_>> {
        self.plan(&[p]).ok()?.into_iter().next()?.trip_end(params, p, prefer)
    }
}

impl Map {
    /// `App::trip_end` on this map: the one a route's leg to or from `p`
    /// is planned on, which near a seam between regions may not be the one
    /// that owns `p`.
    pub fn trip_end(&self, params: &Params, p: [f64; 2], prefer: Option<&Prefer>) -> Option<TripEnd<'_>> {
        let map = self;
        if params.is_car() && map.g.car_ways.is_empty() {
            return None;
        }
        let g = map.g;
        let metric = map.metric(params);
        let opened = map.opened(&metric);
        let m = opened.as_ref().unwrap_or(&*metric);
        let (snap, preferred) = match prefer {
            Some(prefer) => {
                // Each name asked once: a block's stretches share a few.
                let seen: RefCell<HashMap<&'static str, bool>> = RefCell::default();
                let keep = |e: u32| {
                    let Some(name) = street_of(g, e) else { return false };
                    *seen.borrow_mut().entry(name).or_insert_with(|| (prefer.named)(name))
                };
                map.snapper.snap_preferring(g, m, p, SNAP_M, prefer.within, &keep)?
            }
            None => (map.snapper.snap(g, m, p, SNAP_M)?, false),
        };
        Some(TripEnd {
            point: snap.point,
            distance: graph::haversine(p, snap.point),
            street: street_of(g, snap.edge),
            preferred,
            map,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn tower_grove() -> &'static Graph {
        static G: OnceLock<&'static Graph> = OnceLock::new();
        G.get_or_init(|| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
            let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
            Box::leak(Box::new(sidewinder_build::build(ex, None).unwrap().0))
        })
    }

    fn walk() -> Params {
        sidewinder_core::preferences::resolve("walk", None, None, Default::default()).unwrap().params
    }

    #[test]
    fn a_preferred_street_is_where_the_trip_ends_and_a_route_keeps_it() {
        let app = App::new(tower_grove());
        let map = &app.maps[0];
        // A point 100 m west of South Grand Boulevard, the park's east
        // side: the park's paths and drives are nearer.
        let g = map.g;
        let stretch = (0..g.n_edges() as u32).find(|&e| street_of(g, e) == Some("South Grand Boulevard")).unwrap();
        let on_grand = sidewinder_core::snap::snap_at(g, stretch, 0, 0.5, 0.0).point;
        let p = [on_grand[0] - 0.00115, on_grand[1]];
        let plain = app.trip_end(&walk(), p, None).unwrap();
        assert!(!plain.preferred);
        let named = |want: &'static str| move |n: &str| n == want;
        let grand = named("South Grand Boulevard");
        let prefer = Prefer {
            within: PREFERRED_STREET_M,
            named: &grand,
        };
        let on = app.trip_end(&walk(), p, Some(&prefer)).unwrap();
        assert!(on.preferred, "found {:?}", on.street);
        assert_ne!(plain.street, on.street);
        assert_eq!(on.street, Some("South Grand Boulevard"));
        assert!(on.distance >= plain.distance);
        // A route to it ends where it is.
        let m = map.metric(&walk());
        let routed = map.snap_point(&m, on.point).unwrap();
        assert!(graph::haversine(routed.point, on.point) < 0.01);
        // Out of reach, or no such street: the ordinary snap.
        let far = Prefer { within: 1.0, named: &grand };
        let none = |_: &str| false;
        for prefer in [
            far,
            Prefer {
                within: PREFERRED_STREET_M,
                named: &none,
            },
        ] {
            let t = app.trip_end(&walk(), p, Some(&prefer)).unwrap();
            assert!(!t.preferred && t.point == plain.point);
        }
        assert!(app.trip_end(&walk(), [0.0, 0.0], None).is_none());
    }
}
