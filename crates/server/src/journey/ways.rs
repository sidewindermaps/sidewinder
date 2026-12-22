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
#[derive(Clone, Debug)]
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

/// Checked-out `(forward, backward)` street trees reused across widening
/// access limits and always returned to `map.trees` on drop.
pub(crate) struct TransitTrees<'a> {
    map: &'a Map,
    trees: Option<(Tree, Tree)>,
    grown: bool,
}

impl<'a> TransitTrees<'a> {
    pub(crate) fn checkout(map: &'a Map) -> Self {
        let pair = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(map.g), Tree::new(map.g)));
        Self {
            map,
            trees: Some(pair),
            grown: false,
        }
    }
}

impl Drop for TransitTrees<'_> {
    fn drop(&mut self) {
        if let Some((fwd, bwd)) = self.trees.take() {
            self.map.return_trees(fwd, bwd);
        }
    }
}

pub(crate) struct TransitPairAsk<'a> {
    pub(crate) a: [f64; 2],
    pub(crate) src: &'a Snap,
    pub(crate) b: [f64; 2],
    pub(crate) dst: &'a Snap,
    pub(crate) walk_fwd: TransitEndsWalk,
    pub(crate) walk_bwd: TransitEndsWalk,
    pub(crate) max_limit: f64,
    pub(crate) parallel: bool,
}

fn ends_from_tree(ctx: &TransitEndsCtx<'_>, tree: &Tree, at: [f64; 2], src: &Snap, walk: TransitEndsWalk) -> Ends {
    let (map, tr, m) = (ctx.map, ctx.tr, ctx.m);
    let TransitEndsWalk {
        forward,
        limit,
        pace,
        nominal,
        buffer,
    } = walk;
    let g = map.g;
    let bike = !m.p.foot;
    let nominal_limit = (limit * pace / nominal) as f32;
    let candidates = tr.near(src.point, top_speed(&m.p) * f64::from(nominal_limit) + 50.0);
    let mut stops: Vec<(u32, u32)> = Vec::new();
    let mut links = HashMap::new();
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
    // At the stop already (within 40 m): no way to it and nothing to
    // find, as a client has it (NEAR_M).
    for (s, _) in tr.near(at, AT_STOP_M) {
        match stops.iter_mut().find(|x| x.0 == s) {
            Some(x) => x.1 = 0,
            None => stops.push((s, 0)),
        }
    }
    Ends {
        links,
        stops,
        settled: tree.settled,
        shares: HashMap::new(),
    }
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
        let (map, m, control) = (ctx.map, ctx.m, ctx.control);
        let g = map.g;
        let nominal_limit = (walk.limit * walk.pace / walk.nominal) as f32;
        let mut pooled = TransitTrees::checkout(map);
        let (fwd, bwd) = pooled.trees.as_mut().unwrap();
        let tree = if walk.forward { fwd } else { bwd };
        tree.control = control.clone();
        // Only what's in time, and a rim: a route the rider's model
        // prices far above its time (a long busy road) doesn't draw the
        // tree across the map proving cheaper routes past it too slow.
        if walk.forward {
            tree.forward_within(g, m, src, nominal_limit, crate::isochrone::WIDEN_UNTIL);
        } else {
            tree.backward_within(g, m, src, nominal_limit, crate::isochrone::WIDEN_UNTIL);
        }
        if let Err(reason) = tree.result() {
            return Err(stopped(reason));
        }
        Ok(ends_from_tree(ctx, tree, at, src, walk))
    }

    /// Grow or widen a checked-out `(forward, backward)` tree pair in lockstep
    /// to `ask.walk_fwd.limit` (resuming from the previous limit when `trees`
    /// has already been grown) and read reachable stops from both ends.
    pub(crate) fn transit_ends_pair(&self, ctx: &TransitEndsCtx<'_>, trees: &mut TransitTrees<'_>, ask: &TransitPairAsk<'_>) -> Result<(Ends, Ends), Problem> {
        let (fwd, bwd) = trees.trees.as_mut().unwrap();
        let resuming = trees.grown;
        let nominal_limit = (ask.walk_fwd.limit * ask.walk_fwd.pace / ask.walk_fwd.nominal) as f32;
        let nominal_max = (ask.max_limit * ask.walk_fwd.pace / ask.walk_fwd.nominal) as f32;
        let mut run_fwd = || -> Result<Ends, Problem> {
            fwd.control = ctx.control.clone();
            if resuming {
                fwd.widen_within(ctx.map.g, ctx.m, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            } else if ask.max_limit > ask.walk_fwd.limit {
                fwd.forward_within_resumable(ctx.map.g, ctx.m, ask.src, nominal_limit, nominal_max, crate::isochrone::WIDEN_UNTIL);
            } else {
                fwd.forward_within(ctx.map.g, ctx.m, ask.src, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            }
            if let Err(reason) = fwd.result() {
                return Err(stopped(reason));
            }
            Ok(ends_from_tree(ctx, fwd, ask.a, ask.src, ask.walk_fwd))
        };
        let mut run_bwd = || -> Result<Ends, Problem> {
            bwd.control = ctx.control.clone();
            if resuming {
                bwd.widen_within(ctx.map.g, ctx.m, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            } else if ask.max_limit > ask.walk_bwd.limit {
                bwd.backward_within_resumable(ctx.map.g, ctx.m, ask.dst, nominal_limit, nominal_max, crate::isochrone::WIDEN_UNTIL);
            } else {
                bwd.backward_within(ctx.map.g, ctx.m, ask.dst, nominal_limit, crate::isochrone::WIDEN_UNTIL);
            }
            if let Err(reason) = bwd.result() {
                return Err(stopped(reason));
            }
            Ok(ends_from_tree(ctx, bwd, ask.b, ask.dst, ask.walk_bwd))
        };
        let (there, back) = if ask.parallel { self.join(run_fwd, run_bwd) } else { (run_fwd(), run_bwd()) };
        let (there, back) = (there?, back?);
        trees.grown = true;
        Ok((there, back))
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
