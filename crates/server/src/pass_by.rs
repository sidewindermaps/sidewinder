//! Pass-by points on `/v1/route`:
//! a waypoint the route goes past, within `within` metres, instead of to.
//!
//! A waypoint is `[lng, lat]` (a stop, as ever) or an object; an object
//! with `pass: true` is a pass-by point. Each one belongs to the leg between
//! the stops either side of it, and a leg past points is one search
//! (`Search::route_passing`), so the route keeps its heading and turn
//! history across them and gets no step for them. A point no stretch
//! passes, or one that adds more than its `maxExtra` (measured alone,
//! against the leg without it), is dropped and the leg planned without it:
//! the trip doesn't fail. The answer's `passes` says what became of each.

use crate::{Map, Problem, point};
use serde::Deserialize;
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use sidewinder_core::cost::Metric;
use sidewinder_core::pass::{Pass, Passes};
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, Snap};
use sidewinder_core::snap::HeadingFilter;
use std::sync::Arc;

/// At most this many pass-by points in a request (within its 30 waypoints).
pub(crate) const MAX_PASSES: usize = 10;
/// `within`'s default and limits, metres: one default on foot and by bike
/// (a design call).
pub(crate) const DEFAULT_WITHIN_M: f64 = 40.0;
const WITHIN_M: std::ops::RangeInclusive<f64> = 10.0..=200.0;
/// `maxExtra`'s limits, seconds.
const MAX_EXTRA_S: std::ops::RangeInclusive<f64> = 0.0..=3600.0;
/// `id`'s length, characters.
const MAX_ID_CHARS: usize = 64;
/// `place`'s length, characters: a places id or alias, as places requests take.
const MAX_PLACE_CHARS: usize = 128;

/// A search with a way back closed (`passing_route`) may settle this many
/// times what the largest one search for the route it closed did, and at
/// least `CLOSED_FLOOR`.
const CLOSED_WORK: usize = 2;
const CLOSED_FLOOR: usize = 200_000;

/// What a leg past pass-by points may settle in all (`search_passing`):
/// the leg without them, searched first on the leg's whole allowance as a
/// request without points would be, and then every search past the points
/// (every stage, closure and `maxExtra` measurement) on an allowance of its
/// own beside it (`SearchControl::beside`), whatever the first left of
/// `total`, and never less than `floor`. Spent, the points left are
/// dropped (`too_costly`) and the leg is the one without them. About 2 s of
/// searching on a state-sized map at the most (back-and-forth cases); ordinary
/// requests with points in order along the route stay well within this cap.
pub(crate) const PASS_WORK: Work = Work {
    total: 5_000_000,
    floor: 1_000_000,
};

/// A leg's work past its points (`PASS_WORK`): in all, and the least for its points.
#[derive(Clone, Copy)]
pub(crate) struct Work {
    pub total: usize,
    pub floor: usize,
}

pub(crate) const UNREACHABLE: &str = "unreachable";
pub(crate) const TOO_COSTLY: &str = "too_costly";

/// A waypoint as sent: `[lng, lat]`, or an object: a stop or a pass-by
/// point at a point, or a stop given by its `ref` (`crate::refs`).
#[derive(Clone)]
pub enum Waypoint {
    Point(Vec<f64>),
    Object(WaypointObject),
    /// `{"ref": id}`: a stop where a trip to what the id names ends, until
    /// the handler resolves it to that point (`App::resolve_refs`).
    Ref(String),
}

/// A waypoint object: a stop (`pass` false or missing) or a pass-by point.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WaypointObject {
    pub point: Vec<f64>,
    #[serde(default)]
    pub pass: bool,
    pub within: Option<f64>,
    #[serde(rename = "maxExtraDuration")]
    pub max_extra: Option<f64>,
    pub id: Option<String>,
    /// A places id: passed at its outline's edge where the places
    /// index has one, else at `point`; echoed in its `passes` entry.
    pub place: Option<String>,
    /// Stop-only compass heading in degrees `[0, 360)`, clockwise from true north.
    #[serde(default, deserialize_with = "optional_f64")]
    pub heading: Option<f64>,
    /// Stop-only heading tolerance in degrees `(0, 180]`, default `45`.
    #[serde(default, deserialize_with = "optional_f64")]
    pub heading_tolerance: Option<f64>,
}

fn optional_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}

impl Waypoint {
    /// The point as sent, `[lng, lat]` and anything after.
    pub fn coords(&self) -> &[f64] {
        match self {
            Waypoint::Point(p) => p,
            Waypoint::Object(o) => &o.point,
            Waypoint::Ref(_) => &[],
        }
    }
}

impl<'de> Deserialize<'de> for Waypoint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Either;
        impl<'de> Visitor<'de> for Either {
            type Value = Waypoint;
            // As a `[lng, lat]` alone said it, so an old request's error reads as it did.
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a sequence")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Waypoint, A::Error> {
                Vec::<f64>::deserialize(SeqAccessDeserializer::new(seq)).map(Waypoint::Point)
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Waypoint, A::Error> {
                // An object without `ref` is read as it always was, errors
                // and all; one with it is a stop given by its ref alone.
                let o = serde_json::Map::<String, Value>::deserialize(MapAccessDeserializer::new(map))?;
                if o.contains_key("ref") {
                    return crate::refs::read(&o).map(Waypoint::Ref).map_err(A::Error::custom);
                }
                WaypointObject::deserialize(Value::Object(o)).map(Waypoint::Object).map_err(A::Error::custom)
            }
        }
        d.deserialize_any(Either)
    }
}

/// A pass-by point, checked.
#[derive(Clone)]
pub(crate) struct PassBy {
    /// Its index in the request's `waypoints`.
    pub waypoint: usize,
    /// The leg it's on: after this many stops, less one.
    pub leg: usize,
    pub point: [f64; 2],
    pub within: f64,
    pub max_extra: Option<f64>,
    pub id: Option<String>,
    /// The places id it was sent with.
    pub place: Option<String>,
    /// That place's outline, where the places index has one: the point is
    /// passed at its edge (`pass_places::outline_pass`). Set after reading.
    pub outline: Option<Arc<crate::pass_places::Outline>>,
}

/// Whether a request has a route's number of points.
pub(crate) fn sized(points: usize, max_points: usize) -> Result<(), Problem> {
    if points < 2 {
        return Err(Problem::bad("A route needs a start and a finish."));
    }
    if points > max_points {
        return Err(Problem::bad(format!("Routing works with up to {max_points} points at a time.")));
    }
    Ok(())
}

/// Parsed stops, optional per-stop heading filters, and pass-by points.
pub(crate) struct ReadWaypoints {
    pub stops: Vec<[f64; 2]>,
    pub headings: Vec<Option<HeadingFilter>>,
    pub passes: Vec<PassBy>,
}

/// A request's waypoints read: its stops' points (with optional heading filters),
/// which make the legs, and its pass-by points.
pub(crate) fn read(waypoints: &[Waypoint], max_points: usize) -> Result<ReadWaypoints, Problem> {
    // A stop given by ref is a point by now, wherever refs are looked up.
    if waypoints.iter().any(|w| matches!(w, Waypoint::Ref(_))) {
        return Err(crate::refs::no_source());
    }
    let points = waypoints.iter().map(|w| point(w.coords())).collect::<Result<Vec<_>, _>>()?;
    sized(points.len(), max_points)?;
    let mut stops = Vec::with_capacity(points.len());
    let mut headings = Vec::with_capacity(points.len());
    let mut passes = Vec::new();
    for (i, (w, &p)) in waypoints.iter().zip(&points).enumerate() {
        let Waypoint::Object(o) = w else {
            stops.push(p);
            headings.push(None);
            continue;
        };
        if o.place.is_some() && !o.pass {
            return Err(Problem::bad("place is for pass-by points: send it with pass: true."));
        }
        if o.place.as_ref().is_some_and(|p| p.is_empty() || p.chars().count() > MAX_PLACE_CHARS) {
            return Err(Problem::bad("A pass-by point's place is a places id of at most 128 characters."));
        }
        if !o.pass {
            if o.within.is_some() || o.max_extra.is_some() || o.id.is_some() {
                return Err(Problem::bad(
                    "within, maxExtraDuration and id are for pass-by points: send them with pass: true.",
                ));
            }
            let heading = crate::snap::parse_heading(o.heading, o.heading_tolerance)?;
            stops.push(p);
            headings.push(heading);
            continue;
        }
        if o.heading.is_some() || o.heading_tolerance.is_some() {
            return Err(Problem::bad("heading and headingTolerance are for stops, not pass-by points."));
        }
        if i == 0 || i + 1 == waypoints.len() {
            return Err(Problem::bad(
                "A route starts and finishes at stops: the first and last waypoints can't be pass-by points.",
            ));
        }
        let within = o.within.unwrap_or(DEFAULT_WITHIN_M);
        if !WITHIN_M.contains(&within) {
            return Err(Problem::bad("within is a number of metres from 10 to 200."));
        }
        if o.max_extra.is_some_and(|s| !MAX_EXTRA_S.contains(&s)) {
            return Err(Problem::bad("maxExtraDuration is a number of seconds from 0 to 3600."));
        }
        if o.id.as_ref().is_some_and(|id| id.chars().count() > MAX_ID_CHARS) {
            return Err(Problem::bad(format!("A pass-by point's id is at most {MAX_ID_CHARS} characters.")));
        }
        passes.push(PassBy {
            waypoint: i,
            leg: stops.len() - 1,
            point: p,
            within,
            max_extra: o.max_extra,
            id: o.id.clone(),
            place: o.place.clone(),
            outline: None,
        });
    }
    if passes.len() > MAX_PASSES {
        return Err(Problem::bad(format!("A route can pass up to {MAX_PASSES} points.")));
    }
    Ok(ReadWaypoints { stops, headings, passes })
}

/// What became of a pass-by point on its leg.
#[derive(Default, Clone, Copy)]
pub(crate) struct Outcome {
    /// The index of the leg's piece it's passed on.
    pub(crate) piece: Option<usize>,
    pub(crate) reason: Option<&'static str>,
    /// Seconds passing it alone adds to the leg, when `maxExtra` was sent.
    pub(crate) extra: Option<f64>,
}

/// Where a route rides some stretch one way and later the other: the
/// first and last pieces of everything between, over every such stretch,
/// and the directions it rides back on. A U-turn is never searched, so
/// this is a spur with a loop at its end: out along a street, round a
/// block and back.
fn rides_back(des: &[u32]) -> Option<(std::ops::RangeInclusive<usize>, Vec<u32>)> {
    let mut first = std::collections::HashMap::new();
    let (mut span, mut back): (Option<(usize, usize)>, Vec<u32>) = (None, Vec::new());
    for (j, &de) in des.iter().enumerate() {
        if let Some(&i) = first.get(&(de ^ 1)) {
            span = Some(span.map_or((i, j), |(a, b): (usize, usize)| (a.min(i), b.max(j))));
            back.push(de);
        }
        first.entry(de).or_insert(j);
    }
    span.map(|(i, j)| (i..=j, back))
}

/// A leg's route past points: the route, its metric, and for each point,
/// None where the route passes it, or why it was dropped.
pub(crate) type Passing = (Option<(Route, Arc<Metric<'static>>)>, Vec<Option<&'static str>>);

/// A leg past its pass-by points: its route, the metric it was found under,
/// and what became of each point.
pub(crate) type Passed = Result<(Route, Arc<Metric<'static>>, Vec<Outcome>), Problem>;

impl Map {
    /// The leg past as many of `points` as it can, in order
    /// (`search_capped_with`), never riding back along its way to pass one.
    /// A route that rides out and back past a point is searched again with
    /// the way back closed, and the closures kept; the point is dropped
    /// (`unreachable`) if it needs a second, or if the closures leave no
    /// route, as is a point no route passes after those before it. A search
    /// with a way back closed may settle `CLOSED_WORK` times what the route
    /// it closed took (and at least `CLOSED_FLOOR`): past that, the way back
    /// was the only way, and the point is dropped, rather than searching
    /// everything else for another. A search that runs out of work
    /// otherwise drops every point left (`too_costly`). With every point
    /// dropped, there's no route here: the caller has the leg without them.
    /// At most twice as many searches as points, and one.
    pub(crate) fn passing_route(&self, m: &Arc<Metric<'static>>, a: &Snap, b: &Snap, control: &SearchControl, points: &[Pass]) -> Result<Passing, Problem> {
        let mut why: Vec<Option<&'static str>> = vec![None; points.len()];
        let mut kept: Vec<usize> = (0..points.len()).collect();
        // The ways back closed, and the point each was closed for.
        let mut closed: Vec<(usize, Vec<u32>)> = Vec::new();
        let mut cap = usize::MAX;
        while !kept.is_empty() {
            let mut passes = Passes::new(kept.iter().map(|&i| points[i].clone()).collect());
            for (_, back) in &closed {
                passes.ban(back);
            }
            let most = if closed.is_empty() { usize::MAX } else { cap };
            let (found, ladder) = self.search_capped_with(m, a, b, control, Some(&passes), most);
            let (route, rm) = match found {
                Ok(r) => r,
                // The last closure left none, or no route passes a point
                // after those before it: the first that none passes.
                Err(e) if e.code == "no_route" || (e.code == "search_exhausted" && !closed.is_empty() && !control.work.exhausted()) => {
                    let gone = closed.last().map_or_else(|| kept[ladder.reached.min(kept.len() - 1)], |c| c.0);
                    kept.retain(|&i| i != gone);
                    closed.retain(|c| c.0 != gone);
                    why[gone] = Some(UNREACHABLE);
                    continue;
                }
                Err(e) if e.code == "search_exhausted" => {
                    for i in kept.drain(..) {
                        why[i] = Some(TOO_COSTLY);
                    }
                    break;
                }
                Err(e) => return Err(e),
            };
            let des: Vec<u32> = route.pieces.iter().map(|p| p.de).collect();
            // Only a way out and back that passes a point is a spur to it.
            let spur = rides_back(&des).and_then(|(span, back)| {
                let at = passes.locate(&des, a, b);
                at.iter().position(|x| x.is_some_and(|x| span.contains(&x))).map(|k| (kept[k], back))
            });
            let Some((point, back)) = spur else { return Ok((Some((route, rm)), why)) };
            if closed.iter().any(|c| c.0 == point) {
                kept.retain(|&i| i != point);
                closed.retain(|c| c.0 != point);
                why[point] = Some(UNREACHABLE);
            } else {
                closed.push((point, back));
                cap = (ladder.biggest * CLOSED_WORK).max(CLOSED_FLOOR);
            }
        }
        Ok((None, why))
    }

    /// A leg from `a` to `b` past `points`, in order (`passing_route`),
    /// with what became of each. Each point with a `maxExtra` is first
    /// searched alone, against the leg without it, and dropped if it adds
    /// more; then the leg is searched past the rest. A point no stretch
    /// passes is dropped before any search. The leg without its points is
    /// searched first, on the leg's own `control`, whole, as it would be
    /// without them: the leg fails only where it would fail without its
    /// points, and that route is the one a leg that drops them all answers.
    /// The searches past the points share what's left of `work` (`Work`).
    #[cfg(test)]
    pub(crate) fn search_passing(&self, m: &Arc<Metric<'static>>, a: &Snap, b: &Snap, control: &SearchControl, points: &[&PassBy], work: Work) -> Passed {
        self.search_passing_counted(m, a, b, control, points, work).0
    }

    /// `search_passing`, and what the leg's first search settled
    /// (`Ladder::first`), for the customizer's ask.
    pub(crate) fn search_passing_counted(
        &self,
        m: &Arc<Metric<'static>>,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
        points: &[&PassBy],
        work: Work,
    ) -> (Passed, usize) {
        self.search_passing_with_mode(m, a, b, control, points, work, false)
    }

    /// Like `search_passing_counted` when `control` is a shared multi-candidate
    /// sweep budget: pass-by searches draw from and decrement `control.work`
    /// rather than creating a fresh uncapped `beside` budget.
    pub(crate) fn search_passing_shared_counted(
        &self,
        m: &Arc<Metric<'static>>,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
        points: &[&PassBy],
        work: Work,
    ) -> (Passed, usize) {
        self.search_passing_with_mode(m, a, b, control, points, work, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_passing_with_mode(
        &self,
        m: &Arc<Metric<'static>>,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
        points: &[&PassBy],
        work: Work,
        shared_budget: bool,
    ) -> (Passed, usize) {
        let before = control.work.used();
        let (plain, ladder) = self.search_capped_with(m, a, b, control, None, usize::MAX);
        let plain_used = control.work.used().saturating_sub(before);
        let ctx = PassingCtx { m, a, b, control };
        (
            plain.and_then(|plain| self.passing_after(&ctx, points, work, plain_used, shared_budget, plain)),
            ladder.first,
        )
    }

    /// `search_passing` past its points, after the leg's plain search.
    fn passing_after(
        &self,
        ctx: &PassingCtx<'_>,
        points: &[&PassBy],
        work: Work,
        plain_used: usize,
        shared_budget: bool,
        plain: (Route, Arc<Metric<'static>>),
    ) -> Result<(Route, Arc<Metric<'static>>, Vec<Outcome>), Problem> {
        let (m, a, b, control) = (ctx.m, ctx.a, ctx.b, ctx.control);
        let base = plain.0.time;
        let passing_limit = work.total.saturating_sub(plain_used).max(work.floor);
        let passing = if shared_budget {
            control.shared(passing_limit.min(control.work.remaining()))
        } else {
            control.beside(passing_limit)
        };
        let mut out: Vec<Outcome> = points.iter().map(|_| Outcome::default()).collect();
        let mut near: Vec<Option<Pass>> = points
            .iter()
            .map(|p| {
                let pass = self.holds(p.point).then(|| {
                    match &p.outline {
                        Some(o) => crate::pass_places::outline_pass(&self.snapper, self.g, m, o, p.within),
                        None => Pass::near(&self.snapper, self.g, m, p.point, p.within),
                    }
                    .through(self.g, m, a, b)
                });
                pass.filter(|pass| !pass.is_empty())
            })
            .collect();
        for (o, n) in out.iter_mut().zip(&near) {
            if n.is_none() {
                o.reason = Some(UNREACHABLE);
            }
        }
        let mut alone: Vec<Option<(Route, Arc<Metric<'static>>)>> = points.iter().map(|_| None).collect();
        for (i, p) in points.iter().enumerate() {
            let (Some(max), Some(pass)) = (p.max_extra, &near[i]) else { continue };
            match self.passing_route(m, a, b, &passing, std::slice::from_ref(pass))? {
                (Some((route, rm)), _) => {
                    let extra = (route.time - base).max(0.0).round();
                    out[i].extra = Some(extra);
                    if extra > max {
                        out[i].reason = Some(TOO_COSTLY);
                        near[i] = None;
                    } else {
                        alone[i] = Some((route, rm));
                    }
                }
                (None, why) => {
                    if shared_budget && control.work.exhausted() {
                        return Err(crate::stopped(sidewinder_core::search::SearchStopped::Exhausted));
                    }
                    out[i].reason = why[0];
                    near[i] = None;
                }
            }
        }
        let kept: Vec<usize> = (0..points.len()).filter(|&i| near[i].is_some()).collect();
        let mut passed = kept.clone();
        let found = match kept[..] {
            [] => None,
            [only] if alone[only].is_some() => alone[only].take(),
            _ => {
                let pts: Vec<Pass> = kept.iter().filter_map(|&i| near[i].clone()).collect();
                let (found, why) = self.passing_route(m, a, b, &passing, &pts)?;
                if found.is_none() && shared_budget && control.work.exhausted() {
                    return Err(crate::stopped(sidewinder_core::search::SearchStopped::Exhausted));
                }
                for (&i, why) in kept.iter().zip(why) {
                    if why.is_some() {
                        out[i].reason = why;
                        passed.retain(|&k| k != i);
                    }
                }
                found
            }
        };
        let (mut route, rm) = match found {
            Some(r) => r,
            None => {
                passed.clear();
                plain
            }
        };
        // This leg's work is only its own plain search plus its own pass-by
        // searches (never cumulative prior legs/candidates on a shared budget).
        route.settled = route.settled.max(plain_used + passing.work.used());
        let des: Vec<u32> = route.pieces.iter().map(|p| p.de).collect();
        let pts: Vec<Pass> = passed.iter().filter_map(|&i| near[i].clone()).collect();
        for (&i, piece) in passed.iter().zip(Passes::new(pts).locate(&des, a, b)) {
            match piece {
                Some(piece) => out[i].piece = Some(piece),
                None => {
                    // The search passes each in order, so this would be a fault.
                    eprintln!("pass-by: a route searched past a point doesn't pass it");
                    out[i].reason = Some(UNREACHABLE);
                }
            }
        }
        Ok((route, rm, out))
    }
}

struct PassingCtx<'a> {
    m: &'a Arc<Metric<'static>>,
    a: &'a Snap,
    b: &'a Snap,
    control: &'a SearchControl,
}

/// The answer's `passes`, one entry per pass-by point in request order:
/// `routes` are the trip's legs as the answer joined them (`shape_legs_kept`),
/// and `kept` the joined line's points the answer's `coords` kept.
pub(crate) fn answer(passes: &[PassBy], outcomes: &[Vec<Outcome>], routes: &[Route], kept: &[usize]) -> Value {
    // The legs' lines joined, a shared stop once, as the answer joins them;
    // where each leg starts on it, and the metres along it to each point.
    let (line, starts) = crate::shape::join_coords(routes.iter().map(|r| r.coords.as_slice()));
    let along = crate::shape::cumulative_distances(&line);
    let mut next = vec![0; outcomes.len()];
    let entries: Vec<Value> = passes
        .iter()
        .map(|p| {
            let o = &outcomes[p.leg][next[p.leg]];
            next[p.leg] += 1;
            let mut v = json!({"waypoint": p.waypoint});
            if let Some(id) = &p.id {
                v["id"] = json!(id);
            }
            if let Some(place) = &p.place {
                v["place"] = json!(place);
            }
            match o.piece {
                Some(piece) => {
                    let (at, off) = approach(&routes[p.leg], piece, starts[p.leg], &along, &line, p);
                    // The kept coordinate nearest that approach along the line.
                    let k = kept.partition_point(|&i| along[i] < at);
                    let index = [k.saturating_sub(1), k.min(kept.len() - 1)]
                        .into_iter()
                        .min_by(|&x, &y| (along[kept[x]] - at).abs().total_cmp(&(along[kept[y]] - at).abs()))
                        .unwrap_or(0);
                    v["passed"] = json!(true);
                    v["at"] = json!(at.round() as i64);
                    v["off"] = json!(off.round() as i64);
                    v["index"] = json!(index);
                }
                None => {
                    v["passed"] = json!(false);
                    v["reason"] = json!(o.reason.unwrap_or(UNREACHABLE));
                }
            }
            if let Some(extra) = o.extra {
                v["extraDuration"] = json!(extra as i64);
            }
            v
        })
        .collect();
    json!(entries)
}

/// The route's closest approach to a point it passes on piece `piece` of
/// its leg: over that piece and the pieces either side of it that come
/// within `within` too, metres along the joined line and metres off it.
fn approach(route: &Route, piece: usize, start: usize, along: &[f64], line: &[[f64; 2]], p: &PassBy) -> (f64, f64) {
    let range = |k: usize| {
        let first = start + route.piece_first[k];
        first..=first + route.pieces[k].pts.len().saturating_sub(1)
    };
    // To the outline's edge where the point is a place's outline.
    let fitter = p.outline.as_ref().map(|o| crate::pass_places::Fitter::new(o.point, Some(o)));
    let nearest = |range: std::ops::RangeInclusive<usize>| match &fitter {
        Some(f) => f.closest(line, range),
        None => closest(line, range, p.point),
    };
    let near = |k: usize| nearest(range(k)).0 <= p.within + 0.01;
    let mut lo = piece;
    while lo > 0 && near(lo - 1) {
        lo -= 1;
    }
    let mut hi = piece;
    while hi + 1 < route.pieces.len() && near(hi + 1) {
        hi += 1;
    }
    let (off, i, t) = nearest(*range(lo).start()..=*range(hi).end());
    let at = if i + 1 < line.len() {
        along[i] + (along[i + 1] - along[i]) * t
    } else {
        along[i]
    };
    (at, off)
}

/// The nearest point of `line[range]` to `p`, on the snapping index's local
/// flat measure: (metres, the segment's first point, how far along it).
pub(crate) fn closest(line: &[[f64; 2]], range: std::ops::RangeInclusive<usize>, p: [f64; 2]) -> (f64, usize, f64) {
    let kx = p[1].to_radians().cos() * 111_320.0;
    let ky = 110_540.0;
    let xy = |q: [f64; 2]| (sidewinder_core::geo::longitude_delta(p[0], q[0]) * kx, (q[1] - p[1]) * ky);
    let (start, end) = (*range.start(), *range.end());
    let mut best = (f64::INFINITY, start, 0.0);
    if start == end {
        let (x, y) = xy(line[start]);
        return (x.hypot(y), start, 0.0);
    }
    for i in start..end {
        let ((ax, ay), (bx, by)) = (xy(line[i]), xy(line[i + 1]));
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 { (-(ax * vx + ay * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
        let d = (ax + t * vx).hypot(ay + t * vy);
        if d < best.0 {
            best = (d, i, t);
        }
    }
    best
}

/// Refused before any search: a drive (`point_params`' car) past points.
pub(crate) fn refuse_drive(passes: &[PassBy], car: bool) -> Result<(), Problem> {
    if car && !passes.is_empty() {
        return Err(Problem::bad("Pass-by points are for trips by bike and on foot."));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
