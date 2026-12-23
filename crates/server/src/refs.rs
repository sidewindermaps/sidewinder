//! Stops given by `ref` on `/v1/route` (docs/API.md, "Stops given by ref"):
//! a waypoint `{"ref": id}` is a stop at what the id names (an address, a
//! street, a place), where a trip to it in the route's own mode and profile
//! ends: on its own street where the source names one (`App::trip_end`), so
//! a route to a house ends in front of it, not in the alley behind.
//!
//! The engine reads no ids itself: a `RefSource` the server is built with
//! does (a geocoder; `serve --place-list`'s file). Without one, a request
//! with a ref is refused. The handler resolves every ref to its point before
//! the route is planned, so the route itself plans points, as ever, and a
//! request without a ref is answered exactly as before.

use crate::gates::Capability;
use crate::pass_by::{self, Waypoint};
use crate::trip_end::{PREFERRED_STREET_M, Prefer};
use crate::{App, Problem, route};
use serde_json::{Map, Value, json};
use sidewinder_core::cost::Params;
use std::time::Instant;

/// A ref's length, characters: as long as the places index's ids and the
/// geocoder's.
pub const MAX_REF_CHARS: usize = 128;

/// Where a stop's ref is looked up: what an id names, and where it is.
pub trait RefSource: Send + Sync + 'static {
    /// What a key's plan needs to route to `id`, checked with the request's
    /// other gates before anything is looked up. None: nothing more.
    fn uses(&self, id: &str) -> Option<Capability>;
    /// What each of `ids` names, in order, a request's together: read now,
    /// from one set of snapshots, within one deadline of the source's own.
    /// Err for an id the source can't read (a 400), or a source that can't
    /// answer now (a 503; any `busy` error is labelled with `reason: "lookup"`).
    fn look_up(&self, ids: &[&str]) -> Result<LookedUp, Problem>;
}

/// A request's refs, looked up.
pub struct LookedUp {
    /// What each id names, as many as were asked, in order.
    pub found: Vec<Lookup>,
    /// What the answer's `meta` says of what was read (every snapshot, and
    /// the source's version): a list joins `meta`'s list of that name, each
    /// item once; anything else is set.
    pub meta: Map<String, Value>,
    /// The credits for what's named, each once beside the route's.
    pub credits: Vec<Value>,
}

/// What a ref names.
pub enum Lookup {
    Found(Named),
    /// Something the source knows that isn't where a trip ends (an area, a
    /// postcode: its point is a centre), by its type.
    NotAStop(String),
    /// Nothing the source knows.
    Unknown,
    /// Something the source knew, that has gone.
    Gone,
}

/// Whether a street's name, as the map names it, is the one wanted: the
/// source's own reading of names, so its spellings fold as it knows how.
pub type StreetTest = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// What a ref names, as the answer's `refs` describes it.
pub struct Named {
    /// What it is: `address`, `street`, `place`, as the source says.
    pub kind: String,
    /// Its own line ("4100 Manchester Ave"), and one line to show
    /// ("4100 Manchester Ave, St. Louis, MO 63110").
    pub name: String,
    pub label: String,
    /// Where it is, `[lng, lat]`.
    pub point: [f64; 2],
    /// The street a trip to it should end on, as the source reads names:
    /// whether a stretch's street (`TripEnd::street`'s name) is it. None
    /// takes the nearest way the trip can use, as a point would.
    pub street: Option<StreetTest>,
}

/// A request's refs, resolved: what the answer adds.
pub(crate) struct Refs {
    entries: Vec<Value>,
    meta: Map<String, Value>,
    credits: Vec<Value>,
    /// How long looking them up took, added to `meta.ms`.
    ms: f64,
}

/// A request with a ref to a server that can't look refs up.
pub(crate) fn no_source() -> Problem {
    Problem::bad("This server can't look up a stop's ref: send the stop's point.")
}

/// A lookup that went wrong in the server or the source.
pub(crate) fn fault() -> Problem {
    Problem::new(500, "internal", "Couldn't look that stop up. Try again in a moment.")
}

/// A request refused before its search, answered and logged.
pub(crate) fn refused(what: &str, p: Problem) -> axum::response::Response {
    eprintln!("{}", refused_line(what, &p));
    crate::answer(Err(p))
}

/// What the log says of it: the request's fixed words, the status and the
/// code; never the message, an id or a point.
fn refused_line(what: &str, p: &Problem) -> String {
    format!("{what}: {} {} looking up its stops", p.status, p.code)
}

/// A waypoint object with a `ref`, read: the id, alone (`pass: false` may
/// say it's a stop). As serde's words, which the request's reading puts
/// after "Couldn't read that request: ".
pub(crate) fn read(o: &Map<String, Value>) -> Result<String, String> {
    if o.get("pass") == Some(&Value::Bool(true)) {
        return Err("ref is for stops: a pass-by point is passed at its point.".into());
    }
    if o.keys().any(|k| k != "ref" && k != "pass") {
        return Err("a stop given by ref takes nothing else: send its point or its ref, not both.".into());
    }
    if o.get("pass").is_some_and(|p| !p.is_boolean()) {
        return Err("pass is true or false.".into());
    }
    match o.get("ref") {
        Some(Value::String(id)) if !id.is_empty() && id.chars().count() <= MAX_REF_CHARS => Ok(id.clone()),
        _ => Err(format!("ref is an id of 1 to {MAX_REF_CHARS} characters.")),
    }
}

/// The refs among a request's waypoints.
pub(crate) fn asked(waypoints: &[Waypoint]) -> impl Iterator<Item = &str> {
    waypoints.iter().filter_map(|w| match w {
        Waypoint::Ref(id) => Some(id.as_str()),
        _ => None,
    })
}

/// What waypoint `i`'s ref names, or the refusal: 422 `unknown_ref` for
/// nothing (unknown, or gone), `no_trip_end` for an area or a postcode.
fn lookup(found: Lookup, i: usize) -> Result<Named, Problem> {
    match found {
        Lookup::Found(named) => Ok(named),
        Lookup::Unknown => Err(Problem::new(
            422,
            "unknown_ref",
            format!("There's nothing with waypoint {i}'s ref: look it up again."),
        )),
        Lookup::Gone => Err(Problem::new(
            422,
            "unknown_ref",
            format!("What waypoint {i}'s ref named has gone: look it up again."),
        )),
        Lookup::NotAStop(kind) => Err(Problem::new(
            422,
            "no_trip_end",
            format!("Waypoint {i}'s ref is a {kind}, not somewhere a trip ends: send a point in it."),
        )),
    }
}

/// To a tenth of a metre.
fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

impl App {
    /// Where a stop's ref is looked up.
    pub fn with_ref_source(mut self, source: std::sync::Arc<dyn RefSource>) -> App {
        self.ref_source = Some(source);
        self
    }

    /// What a key's plan needs for the refs among `waypoints`, each once;
    /// or the refusal, with no source.
    pub(crate) fn ref_uses(&self, waypoints: &[Waypoint]) -> Result<Vec<Capability>, Problem> {
        let source = self.ref_source.as_ref().ok_or_else(no_source)?;
        let mut uses = Vec::new();
        for c in asked(waypoints).filter_map(|id| source.uses(id)) {
            if !uses.contains(&c) {
                uses.push(c);
            }
        }
        Ok(uses)
    }

    /// Each stop given by ref made the point where a trip under `params`
    /// (the route's mode, profile, preferences and sides) to what it names
    /// ends (`trip_end`, its street preferred), in place; and what the
    /// answer says of them. A request of too many points is refused before
    /// any lookup. A stop off every map, or a drive's on a map without
    /// driving, is its point, and the route refuses it as it would that point.
    pub(crate) fn resolve_refs(&self, waypoints: &mut [Waypoint], params: &Params) -> Result<Refs, Problem> {
        let source = self.ref_source.as_ref().ok_or_else(no_source)?;
        let started = Instant::now();
        pass_by::sized(waypoints.len(), route::MAX_POINTS)?;
        // Every ref looked up first, together; the first that names nothing
        // refuses the request before anything is snapped.
        let ids: Vec<&str> = asked(waypoints).collect();
        let LookedUp { found: looked, meta, credits } = source
            .look_up(&ids)
            .map_err(|p| if p.code == "busy" { p.with_reason(Problem::REASON_LOOKUP) } else { p })?;
        if looked.len() != ids.len() {
            return Err(fault());
        }
        let mut looked = looked.into_iter();
        let mut found: Vec<Option<Named>> = Vec::with_capacity(waypoints.len());
        for (i, w) in waypoints.iter().enumerate() {
            found.push(match w {
                Waypoint::Ref(_) => Some(lookup(looked.next().expect("one an id"), i)?),
                _ => None,
            });
        }
        let mut refs = Refs {
            entries: Vec::with_capacity(ids.len()),
            meta,
            credits,
            ms: 0.0,
        };
        // The trip's stops, a ref at what it names, planned as the route
        // will plan them: each ref ends on the map of the leg that arrives
        // at it (the first, of the leg that leaves it), which near a seam
        // between regions may not be the map that owns it. A trip that
        // can't be planned is left to the route to refuse.
        let mut stops: Vec<[f64; 2]> = Vec::new();
        let mut stop_of = vec![0; waypoints.len()];
        for (i, w) in waypoints.iter().enumerate() {
            if matches!(w, Waypoint::Object(o) if o.pass) {
                continue;
            }
            stop_of[i] = stops.len();
            stops.push(match &found[i] {
                Some(named) => named.point,
                None => crate::point(w.coords()).unwrap_or([f64::NAN; 2]),
            });
        }
        let plan = if stops.len() >= 2 && stops.iter().all(|p| p[0].is_finite()) {
            self.plan(&stops).ok()
        } else {
            None
        };
        for (i, w) in waypoints.iter_mut().enumerate() {
            let Waypoint::Ref(id) = w else { continue };
            let named = found[i].take().expect("looked up");
            let map = plan.as_ref().map(|plan| plan[stop_of[i].saturating_sub(1).min(plan.len() - 1)]);
            let prefer = named.street.as_ref().map(|street| Prefer {
                within: PREFERRED_STREET_M,
                named: &**street,
            });
            let end = match map {
                Some(map) => map.trip_end(params, named.point, prefer.as_ref()),
                None => self.trip_end(params, named.point, prefer.as_ref()),
            };
            let Some(end) = end else {
                // Off every map, or a drive where the map has no driving:
                // the route refuses the point as it would anyone's.
                let off = map.is_none_or(|m| params.is_car() && m.g.car_ways.is_empty());
                if off {
                    *w = Waypoint::Point(named.point.to_vec());
                    continue;
                }
                return Err(Problem::new(
                    422,
                    "not_near",
                    format!("What waypoint {i}'s ref names isn't near a street or path this trip can use."),
                ));
            };
            let at = end.point;
            let entry: Value = json!({
                "waypoint": i, "ref": id, "type": named.kind, "name": named.name, "label": named.label, "point": named.point,
                "access": {"point": end.point, "street": end.street, "distance": tenth(end.distance)},
            });
            refs.entries.push(entry);
            *w = Waypoint::Point(at.to_vec());
        }
        refs.ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(refs)
    }
}

impl Refs {
    /// The resolved `refs` entries in waypoint order.
    pub(crate) fn entries(&self) -> &[Value] {
        &self.entries
    }

    /// Merge `refs` metadata, lookup duration (`ms`), and credits directly into
    /// top-level `meta` and `attribution` (used by `/v1/compare`, where `meta`
    /// and `attribution` are hoisted above `baseline` and `candidate`).
    pub(crate) fn apply_top(&self, meta: &mut crate::shape::ShapedMeta<'_>, attribution: &mut crate::shape::Attribution) {
        for (k, v) in &self.meta {
            if k == "places"
                && let (Some(have), Value::Array(more)) = (&mut meta.places, v)
            {
                sidewinder_core::credit::merge(have, more);
            } else if k == "places"
                && let Value::Array(more) = v
                && meta.places.is_none()
                && !meta.extra.contains_key("places")
            {
                meta.places = Some(more.clone());
            } else {
                match (meta.extra.get_mut(k), v) {
                    (Some(Value::Array(have)), Value::Array(more)) => sidewinder_core::credit::merge(have, more),
                    _ => {
                        meta.extra.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        meta.ms = tenth(meta.ms + self.ms);
        if !self.credits.is_empty() {
            attribution.merge(&self.credits);
        }
    }

    /// `refs`, in waypoint order; what was read, in `meta`; the credits;
    /// and the time taken, in `meta.ms`.
    pub(crate) fn apply<'a>(&'a self, answer: &mut crate::shape::RouteAnswer<'a>) {
        answer.refs = Some(&self.entries);
        if let Some(meta) = &mut answer.meta {
            let mut dummy = crate::shape::Attribution::Owned(Vec::new());
            let attribution = answer.attribution.as_mut().unwrap_or(&mut dummy);
            self.apply_top(meta, attribution);
            if answer.attribution.is_none() && !self.credits.is_empty() {
                answer.attribution = Some(crate::shape::Attribution::Owned(self.credits.clone()));
            }
        } else if !self.credits.is_empty() {
            match &mut answer.attribution {
                Some(attribution) => attribution.merge(&self.credits),
                None => answer.attribution = Some(crate::shape::Attribution::Owned(self.credits.clone())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_s_log_line_says_nothing_of_the_stop() {
        let line = refused_line(
            "route bike/safer 2 items",
            &Problem::new(422, "unknown_ref", "There's nothing at a1b2~4100, -90.2, 38.6."),
        );
        assert_eq!(line, "route bike/safer 2 items: 422 unknown_ref looking up its stops");
    }
}
