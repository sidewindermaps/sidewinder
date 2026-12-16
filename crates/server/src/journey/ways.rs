//! Street access, egress and legs shared by journey planners: the trees to
//! the stops in reach, the ways to and from the rides, routed as `/v1/route`
//! routes them, and the share-bike way to a stop (`TransitSharePath`).
//! Below both planners (`transit::trip` and the share-only one in `journey`):
//! it names nothing above it.

use crate::transit::Transit;
use crate::{App, Map, Problem, RouteBody, stopped, top_speed};
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_core::preferences::Resolved;
use sidewinder_core::search::{SearchControl, Snap, Tree};
use sidewinder_transit::link;
use std::collections::HashMap;

/// Closer than this to a stop, the rider is at it.
pub(crate) const AT_STOP_M: f64 = 40.0;
/// Directions a way to or from the rides may settle: a 75-minute walk or a
/// 20-minute ride across a city takes a few hundred thousand at most.
pub(crate) const LEG_WORK: usize = 400_000;

/// Stops the rider reaches from (or to) a point, with the rider's seconds.
#[derive(Debug)]
pub(crate) struct Ends {
    pub(crate) links: HashMap<u32, sidewinder_transit::tt::LinkRec>,
    pub(crate) stops: Vec<(u32, u32)>,
    pub(crate) settled: usize,
    pub(crate) shares: HashMap<u32, TransitSharePath>,
}

/// Only street-routing choices, independent of any planner's request body.
pub(crate) struct StreetPreferences<'a> {
    pub(crate) sides: Option<bool>,
    pub(crate) avoid: &'a Value,
}

pub(crate) struct Way {
    pub(crate) leg: Value,
    pub(crate) seconds: f64,
    pub(crate) cost: f64,
}

pub(crate) struct TransitEndsCtx<'a> {
    pub(crate) map: &'a Map,
    pub(crate) tr: &'a Transit,
    pub(crate) m: &'a sidewinder_core::cost::Metric<'static>,
    pub(crate) control: &'a SearchControl,
}

#[derive(Clone, Copy)]
pub(crate) struct TransitEndsWalk {
    pub(crate) forward: bool,
    pub(crate) limit: f64,
    pub(crate) pace: f64,
    pub(crate) nominal: f64,
    pub(crate) buffer: f64,
}

pub(crate) struct TransitWayAsk<'a> {
    pub(crate) prefs: &'a StreetPreferences<'a>,
    pub(crate) street: &'a Resolved,
    pub(crate) kind: &'a str,
    pub(crate) pace: f64,
    pub(crate) nominal: f64,
    pub(crate) control: &'a SearchControl,
}

impl App {
    /// The tree from the start (`forward`) or into the finish, read at every
    /// stop in reach.
    pub(crate) fn transit_ends(&self, ctx: &TransitEndsCtx<'_>, at: [f64; 2], walk: TransitEndsWalk) -> Result<Ends, Problem> {
        let src = ctx.map.snap_point(ctx.m, at)?;
        self.transit_ends_from(ctx, at, &src, walk)
    }

    /// `transit_ends` from `at` snapped already (`src`), as a planner that
    /// grows trees from the same ends more than once snaps them once.
    pub(crate) fn transit_ends_from(&self, ctx: &TransitEndsCtx<'_>, at: [f64; 2], src: &Snap, walk: TransitEndsWalk) -> Result<Ends, Problem> {
        let (map, tr, m, control) = (ctx.map, ctx.tr, ctx.m, ctx.control);
        let TransitEndsWalk {
            forward,
            limit,
            pace,
            nominal,
            buffer,
        } = walk;
        let g = map.g;
        let bike = !m.p.foot;
        let mut stops: Vec<(u32, u32)> = Vec::new();
        let mut links = HashMap::new();
        let settled;
        {
            let nominal_limit = (limit * pace / nominal) as f32;
            let candidates = tr.near(src.point, top_speed(&m.p) * f64::from(nominal_limit) + 50.0);
            let (mut fwd, mut bwd) = map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
            let tree = if forward { &mut fwd } else { &mut bwd };
            tree.control = control.clone();
            // Only what's in time, and a rim: a route the rider's model
            // prices far above its time (a long busy road) doesn't draw the
            // tree across the map proving cheaper routes past it too slow.
            if forward {
                tree.forward_within(g, m, src, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            } else {
                tree.backward_within(g, m, src, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            }
            if let Err(reason) = tree.result() {
                map.return_trees(fwd, bwd);
                return Err(stopped(reason));
            }
            for (s, _) in candidates {
                let best = tr
                    .tt
                    .stop_links(s, bike)
                    .filter_map(|l| {
                        let snap = link::snap_of(g, &l);
                        let found = if forward { tree.to_point(g, m, &snap) } else { tree.from_point(g, m, &snap) };
                        found.and_then(|(_, _, secs)| {
                            let ride = f64::from(secs) * nominal / pace;
                            (ride <= limit).then_some((ride + f64::from(l.extra), l))
                        })
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((secs, l)) = best {
                    stops.push((s, (secs + buffer).round() as u32));
                    links.insert(s, l);
                }
            }
            settled = tree.settled;
            map.return_trees(fwd, bwd);
        }
        // At the stop already (within 40 m): no way to it and nothing to
        // find, as a client has it (NEAR_M).
        for (s, _) in tr.near(at, AT_STOP_M) {
            match stops.iter_mut().find(|x| x.0 == s) {
                Some(x) => x.1 = 0,
                None => stops.push((s, 0)),
            }
        }
        Ok(Ends {
            links,
            stops,
            settled,
            shares: HashMap::new(),
        })
    }

    /// A way to or from the rides, routed as `/v1/route` routes it.
    pub(crate) fn transit_way(&self, ask: &TransitWayAsk<'_>, a: [f64; 2], b: [f64; 2], names: (&str, &str)) -> Option<Way> {
        let (prefs, street, kind, pace, nominal, control) = (ask.prefs, ask.street, ask.kind, ask.pace, ask.nominal, ask.control);
        // Platforms can share the exact street link. There is no street
        // segment to route; the timetable retains the station change time.
        if graph::haversine(a, b) < 0.01 {
            return Some(Way {
                seconds: 0.0,
                cost: 0.0,
                leg: json!({
                    "kind": kind,
                    "from": {"name": names.0, "coord": round_point(a), "time": Value::Null},
                    "to": {"name": names.1, "coord": round_point(b), "time": Value::Null},
                    "geometry": {"type": "LineString", "coordinates": [round_point(a)]}, "distance": 0, "duration": 0,
                    "ascent": 0, "steps": [], "classes": [], "infra": [],
                }),
            });
        }
        let mut ask = json!({"waypoints": [a, b]});
        if let Some(sides) = prefs.sides {
            ask["sides"] = json!(sides);
        }
        if !prefs.avoid.is_null() {
            ask["avoid"] = prefs.avoid.clone();
        }
        let mut route_body: RouteBody = serde_json::from_value(ask).ok()?;
        route_body.street = Some(street.clone());
        // Its own small allowance: a way into an island (a point inside a
        // station) fails fast instead of searching the whole map first.
        let (r, cost) = self.route_with_cost(&route_body, &control.shared(LEG_WORK)).ok()?;
        let seconds = r["duration"].as_f64().unwrap_or(0.0) * nominal / pace;
        Some(Way {
            leg: way_leg(&r, a, b, names, kind, seconds),
            seconds,
            cost: cost * nominal / pace,
        })
    }
}

pub(crate) fn way_leg(r: &Value, a: [f64; 2], b: [f64; 2], names: (&str, &str), kind: &str, seconds: f64) -> Value {
    let mut leg = json!({
        "kind": kind,
        "from": {"name": names.0, "coord": round_point(a), "time": Value::Null},
        "to": {"name": names.1, "coord": round_point(b), "time": Value::Null},
        "geometry": r["geometry"],
        "distance": r["distance"],
        "duration": seconds.round(),
        "ascent": r["ascent"],
        "steps": r["steps"],
        "classes": r["classes"],
        "infra": r["infra"],
    });
    if let Some(c) = r.get("crossings") {
        leg["crossings"] = c.clone();
    }
    leg
}

pub(crate) fn round_point(p: [f64; 2]) -> [f64; 2] {
    [(p[0] * 1e5).round() / 1e5, (p[1] * 1e5).round() / 1e5]
}

/// A way to or from a stop by share bike: a walk to the dock, the ride, and
/// a walk from the dock (`transit_share`).
#[derive(Clone, Debug)]
pub(crate) struct TransitSharePath {
    pub(super) points: [[f64; 2]; 4],
    pub(super) names: [String; 4],
    pub(super) ride: Value,
    pub(super) seconds: f64,
    pub(super) link: sidewinder_transit::tt::LinkRec,
    pub(super) forward: bool,
    pub(super) bike_pace: f64,
}
