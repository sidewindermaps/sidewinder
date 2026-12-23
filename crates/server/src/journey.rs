//! `POST /v1/journey`: walking and share-bike legs, with transit or without.
//! Share-only journeys are planned here; with transit, the transit planner
//! (`transit::trip`) plans them, its ways to and from the rides by share
//! bike from `transit_share`. Systems are filtered before any search or
//! diagnostics.

use crate::gates::Capability;
use crate::share::{Clients, Dock, System};
use crate::{App, Problem, off_map, point, stopped};
use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::graph::haversine;
use sidewinder_core::preferences::{self, Resolved};
use sidewinder_core::search::{SearchControl, SearchStopped, Seed, SeedTree, Tree};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};
use ways::{LEG_WORK, StreetPreferences, TransitWayAsk, Way};

#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod transit_share;
pub(crate) mod ways;

// Foot travel can include a 15 km/h ferry, three times nominal walking
// speed. Include the dock's 100 m snap offset; the endpoint is already snapped.
fn near_walk(dock: [f64; 2], endpoint: [f64; 2], seconds: f64, pace: f64) -> bool {
    haversine(dock, endpoint) <= seconds * pace * 3.0 + 100.0
}

/// A journey (`POST /v1/journey`): walking and share-bike legs, with transit
/// or without. Its street choice is one profile per mode, `walk` and `bike`,
/// each `{profile, preferences}`, and the request's `modifiers` (each applies
/// to its own mode's legs).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Body {
    from: Vec<f64>,
    to: Vec<f64>,
    modes: Vec<String>,
    take: Option<Vec<String>>,
    depart_at: Option<String>,
    arrive_by: Option<String>,
    speed: Option<f64>,
    bike_speed: Option<f64>,
    share_bike: Option<String>,
    sides: Option<bool>,
    options: Option<usize>,
    #[serde(default)]
    avoid: Value,
    #[serde(default)]
    docks: Excluded,
    #[serde(skip)]
    walk: Option<Resolved>,
    #[serde(skip)]
    bike: Option<Resolved>,
}

impl Body {
    fn walk(&self) -> &Resolved {
        crate::street::of(&self.walk)
    }
    fn bike(&self) -> &Resolved {
        crate::street::of(&self.bike)
    }
    /// The share bike legs' street choice, as a transit trip carries it (tests).
    #[cfg(test)]
    pub(crate) fn bike_choice(&self) -> Option<Resolved> {
        self.bike.clone()
    }
}

/// A journey read: its `walk` and `bike` choices resolved, the rest strictly.
pub(crate) fn read(body: Value, tuned: Option<&std::collections::HashMap<String, sidewinder_core::cost::Params>>) -> Result<Body, Problem> {
    let Value::Object(mut v) = body else {
        return Err(Problem::bad("Couldn't read that request: it isn't a JSON object."));
    };
    let m = crate::street::modifiers(v.remove("modifiers"))?;
    let mut part = |mode: &str, default: &str, modifiers: preferences::Modifiers| -> Result<Resolved, Problem> {
        let (profile, prefs) = match v.remove(mode) {
            None | Some(Value::Null) => (default.to_string(), None),
            Some(Value::Object(mut o)) => {
                let profile = match o.remove("profile") {
                    None => default.to_string(),
                    Some(Value::String(p)) => p,
                    Some(_) => return Err(Problem::bad("profile is a built-in profile's id, or blank.")),
                };
                let prefs = o.remove("preferences");
                if let Some(k) = o.keys().next() {
                    return Err(Problem::bad(format!(
                        "There's no field called {} in a journey's {mode}: profile or preferences.",
                        crate::street::sanitize_field(k)
                    )));
                }
                (profile, prefs)
            }
            Some(_) => return Err(Problem::bad(format!("{mode} is an object, like {{\"profile\": \"{default}\"}}."))),
        };
        crate::street::resolve(mode, &profile, prefs, modifiers, crate::street::Endpoint::Transit, tuned)
    };
    let walk = part(
        "walk",
        "chill",
        preferences::Modifiers {
            step_free: m.step_free,
            ..Default::default()
        },
    )?;
    let bike = part("bike", "safer", preferences::Modifiers { step_free: false, ..m })?;
    let mut body: Body = crate::street::fields(Value::Object(v), "journey")?;
    body.walk = Some(walk);
    body.bike = Some(bike);
    Ok(body)
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Excluded {
    #[serde(default)]
    empty: Vec<String>,
    #[serde(default)]
    full: Vec<String>,
}
/// Maximum share-bike riding duration on a standalone share journey (seconds),
/// excluding unlocking and docking.
const SHARE_RIDE_S: f64 = 45.0 * 60.0;
/// Settled-direction allowance for the standalone 45-minute share-bike tree
/// (matching bike isochrone tree budgets so dense cities do not exhaust early).
const SHARE_TREE_WORK: usize = 1_000_000;

fn no_share() -> Problem {
    Problem::new(422, "no_share", "There's no share bike for that trip.")
}
fn dock(s: &System, d: &Dock) -> Value {
    json!({"system":s.id, "id":d.id, "capacity":d.capacity, "rental":d.rental})
}
struct Candidate {
    system: usize,
    from: usize,
    to: usize,
    cost: f64,
}
struct Routed {
    candidate: Candidate,
    legs: Vec<Value>,
    seconds: f64,
    last_seconds: f64,
    cost: f64,
}

// Input and output are ordered by model cost. Prefer both ends distinct, then
// prefer unused pickups, permit a second use, then fill from remaining pairs.
fn varied<'a>(routes: &[&'a Routed], count: usize) -> Vec<&'a Routed> {
    let mut selected = Vec::new();
    let mut pairs = HashSet::new();
    let mut pickups = HashMap::new();
    let mut dropoffs = HashSet::new();
    for pass in 0..4 {
        for &r in routes {
            let c = &r.candidate;
            let from = (c.system, c.from);
            let to = (c.system, c.to);
            let uses = pickups.get(&from).copied().unwrap_or(0);
            if selected.len() == count {
                break;
            }
            if pairs.contains(&(from, to)) || (pass == 0 && (uses > 0 || dropoffs.contains(&to))) || (pass == 1 && uses > 0) || (pass == 2 && uses >= 2) {
                continue;
            }
            pairs.insert((from, to));
            pickups.insert(from, uses + 1);
            dropoffs.insert(to);
            selected.push(r);
        }
    }
    selected.sort_by(|a, b| a.cost.total_cmp(&b.cost));
    selected
}

impl App {
    pub(crate) fn share_journey<const PUBLIC: bool>(&self, body: &Body, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        if body.modes == ["transit", "share"] || body.modes == ["share", "transit"] {
            let transit = crate::transit::TransitBody {
                from: body.from.clone(),
                to: body.to.clone(),
                depart_at: body.depart_at.clone(),
                arrive_by: body.arrive_by.clone(),
                speed: body.speed,
                take: body.take.clone(),
                sides: body.sides,
                avoid: body.avoid.clone(),
                options: body.options,
                street: Some(body.walk().clone()),
                bike: Some(body.bike().clone()),
            };
            return self.transit_with_share::<PUBLIC>(&transit, control, Some(body));
        }
        if body.modes != ["share"] {
            return Err(Problem::bad(
                "Modes must be [\"share\"] or [\"transit\", \"share\"]. Use /v1/route for walking or your own bike, /v1/transit for transit.",
            ));
        }
        if body.docks.empty.len() > 500 || body.docks.full.len() > 500 {
            return Err(Problem::bad("Docks empty and full each allow at most 500 ids."));
        }
        let empty: HashSet<_> = body.docks.empty.iter().collect();
        let full: HashSet<_> = body.docks.full.iter().collect();
        let a = point(&body.from)?;
        let b = point(&body.to)?;
        let count = body.options.unwrap_or(3);
        if !(1..=5).contains(&count) {
            return Err(Problem::bad("Options are 1 to 5."));
        }
        let planned = body.share_bike.as_deref().unwrap_or("classic");
        if !matches!(planned, "classic" | "electric") {
            return Err(Problem::bad("ShareBike is classic or electric."));
        }
        if body.bike_speed.is_some_and(|s| !s.is_finite() || s <= 0.0) {
            return Err(Problem::bad("BikeSpeed must be positive metres per second."));
        }
        let walk_pace = crate::transit::pace(false, body.speed);
        let when = match body.arrive_by.as_deref().or(body.depart_at.as_deref()) {
            Some(t) => sidewinder_transit::plan::parse_iso(t).ok_or_else(|| Problem::bad("Times are ISO 8601 with an offset."))?,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
        };
        let avoid: crate::avoid::Avoid = if body.avoid.is_null() {
            Default::default()
        } else {
            serde_json::from_value(body.avoid.clone()).map_err(|e| Problem::bad(format!("Couldn't read avoid: {e}")))?
        };
        let mut foot = body.walk().params.clone();
        if let Some(sides) = body.sides {
            foot.sides = sides;
        }
        let bike = body.bike().params.clone();
        let map = self.maps.iter().find(|m| m.holds(a) && m.holds(b)).ok_or_else(off_map)?;
        let snapshot = self
            .share
            .as_ref()
            .and_then(|s| s.snapshot(self.maps.iter().position(|m| std::ptr::eq(m, map)).unwrap()))
            .ok_or_else(no_share)?;
        let systems: Vec<_> = snapshot
            .file
            .systems
            .iter()
            .filter(|s| (!PUBLIC || s.clients == Clients::Public) && s.offers.iter().any(|o| o == planned))
            .collect();
        if systems.is_empty() {
            return Err(no_share());
        }
        let fm = avoid.resolve_for_route_controlled(map, &foot, control)?.metric;
        let bm = avoid.resolve_for_route_controlled(map, &bike, control)?.metric;
        let src = map.snap_point(&fm, a)?;
        let dst = map.snap_point(&fm, b)?;
        let tree_start = Instant::now();
        let (mut out, mut back) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(map.g), Tree::new(map.g)));
        out.control = control.shared(LEG_WORK);
        back.control = control.shared(LEG_WORK);
        let bound = (600.0 * walk_pace / (5.0 / 3.6)) as f32;
        // Each its own allowance: grown at once, they answer as one after the other.
        self.join(
            || out.forward_within(map.g, &fm, &src, bound, crate::isochrone::WIDEN_UNTIL),
            || back.backward_within(map.g, &fm, &dst, bound, crate::isochrone::WIDEN_UNTIL),
        );
        if let Err(reason) = out.result().and(back.result()) {
            map.return_trees(out, back);
            return Err(stopped(reason));
        }
        // Reject geographically impossible docks before request-metric placement.
        // Default walking snaps can be unreachable under this request's model.
        let mut ends = Vec::new();
        let mut placed = HashMap::new();
        let opened_foot = map.opened(&fm);
        let opened_bike = map.opened(&bm);
        for (si, system) in systems.iter().enumerate() {
            let mut pickups = Vec::new();
            let mut dropoffs = Vec::new();
            for (di, d) in system.docks.iter().enumerate() {
                if empty.contains(&d.id) && full.contains(&d.id) {
                    continue;
                }
                if !near_walk(d.at, src.point, 600.0, walk_pace) && !near_walk(d.at, dst.point, 600.0, walk_pace) {
                    continue;
                }
                let Some(f) = map.snapper.snap(map.g, opened_foot.as_ref().unwrap_or(&fm), d.at, 100.0) else {
                    continue;
                };

                if !empty.contains(&d.id)
                    && let Some((_, _, secs)) = out.to_point(map.g, &fm, &f)
                {
                    let secs = f64::from(secs) * (5.0 / 3.6) / walk_pace;
                    if secs <= 600.0 {
                        pickups.push((di, secs));
                    }
                }
                if !full.contains(&d.id)
                    && let Some((_, _, secs)) = back.from_point(map.g, &fm, &f)
                {
                    let secs = f64::from(secs) * (5.0 / 3.6) / walk_pace;
                    if secs <= 600.0 {
                        dropoffs.push((di, secs));
                    }
                }
            }
            // Only docks actually reached on foot need a bike snap.
            for &(di, _) in pickups.iter().chain(&dropoffs) {
                placed
                    .entry((si, di))
                    .or_insert_with(|| map.snapper.snap(map.g, opened_bike.as_ref().unwrap_or(&bm), system.docks[di].at, 100.0));
            }
            pickups.retain(|(di, _)| placed[&(si, *di)].is_some());
            dropoffs.retain(|(di, _)| placed[&(si, *di)].is_some());
            pickups.sort_by(|a, b| a.1.total_cmp(&b.1));
            pickups.truncate(64);
            dropoffs.sort_by(|a, b| a.1.total_cmp(&b.1));
            dropoffs.truncate(64);
            if !pickups.is_empty() && !dropoffs.is_empty() {
                ends.push((si, pickups, dropoffs));
            }
        }
        let mut settled = out.settled + back.settled;
        ends.sort_by(|a, b| (a.1[0].1 + a.2[0].1).total_cmp(&(b.1[0].1 + b.2[0].1)));
        ends.truncate(2);
        map.return_trees(out, back);
        ends.retain(|(_, from, to)| !from.is_empty() && !to.is_empty());
        if ends.is_empty() {
            return Err(no_share());
        }
        let pickups: usize = ends.iter().map(|e| e.1.len()).sum();
        let dropoffs: usize = ends.iter().map(|e| e.2.len()).sum();
        let mut candidates = Vec::new();
        for (si, from, to) in &ends {
            let system = systems[*si];
            let bike_pace = system.bike_pace(planned, body.bike_speed);
            // The metric remains nominal. Convert accumulated seconds and cost
            // into its units, then convert point answers back to the rider's pace.
            let scale = bike_pace / 5.0;
            let seeds: Vec<_> = from
                .iter()
                .map(|&(di, secs)| Seed {
                    snap: placed[&(*si, di)].unwrap(),
                    cost: ((secs + f64::from(system.unlock)) * scale) as f32,
                    seconds: ((secs + f64::from(system.unlock)) * scale) as f32,
                    label: di as u32,
                })
                .collect();
            let targets: Vec<_> = to.iter().map(|&(di, _)| placed[&(*si, di)].unwrap()).collect();
            let mut tree = SeedTree::new(map.g);
            tree.control = control.shared(SHARE_TREE_WORK);
            tree.forward_seeds(
                map.g,
                &bm,
                &seeds,
                ((SHARE_RIDE_S + 600.0 + f64::from(system.unlock)) * scale) as f32,
                crate::isochrone::WIDEN_UNTIL,
                Some(&targets),
            );
            if let Err(reason) = tree.result() {
                control.request_result().map_err(stopped)?;
                if reason != SearchStopped::Exhausted {
                    return Err(stopped(reason));
                }
            }
            settled += tree.settled;
            for &(di, walk) in to {
                if tree.result().is_err() && !tree.point_is_final(map.g, &bm, &placed[&(*si, di)].unwrap()) {
                    continue;
                }
                if let Some(((cost, _, secs), label)) = tree.to_point_labelled(map.g, &bm, &placed[&(*si, di)].unwrap()) {
                    let fi = label as usize;
                    let initial = from.iter().find(|x| x.0 == fi).unwrap().1 + f64::from(system.unlock);
                    let elapsed = f64::from(secs) / scale;
                    if fi != di && elapsed - initial <= SHARE_RIDE_S {
                        candidates.push(Candidate {
                            system: *si,
                            from: fi,
                            to: di,
                            cost: f64::from(cost) / scale + walk + f64::from(system.dock_time),
                        });
                    }
                }
            }
        }
        let trees_ms = tree_start.elapsed().as_secs_f64() * 1000.0;
        let legs_start = Instant::now();
        let prefs = StreetPreferences {
            sides: body.sides,
            avoid: &body.avoid,
        };
        let bike_prefs = StreetPreferences { sides: None, ..prefs };
        let (walk_street, bike_street) = (body.walk(), body.bike());
        let walk_ask = TransitWayAsk {
            prefs: &prefs,
            street: walk_street,
            kind: "walk",
            pace: walk_pace,
            nominal: 5.0 / 3.6,
            control,
        };
        let walk = self.transit_way(&walk_ask, a, b, ("", ""));
        candidates.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        let mut routed = Vec::new();
        // Bound geometry work as well as trees. Spare candidates supply backups
        // and allow for routes rejected by the final walk/ride bounds.
        for candidate in candidates.into_iter().take(count + 4) {
            let s = systems[candidate.system];
            let bike_pace = s.bike_pace(planned, body.bike_speed);
            let bike_ask = TransitWayAsk {
                prefs: &bike_prefs,
                street: bike_street,
                kind: "bike",
                pace: bike_pace,
                nominal: 5.0,
                control,
            };
            let (f, t) = (&s.docks[candidate.from], &s.docks[candidate.to]);
            let Some(first) = self.transit_way(&walk_ask, a, f.at, ("", &f.name)) else {
                continue;
            };
            let Some(mut ride) = self.transit_way(&bike_ask, f.at, t.at, (&f.name, &t.name)) else {
                continue;
            };
            let Some(last) = self.transit_way(&walk_ask, t.at, b, (&t.name, "")) else {
                continue;
            };
            if first.seconds > 600.0 || last.seconds > 600.0 || ride.seconds > SHARE_RIDE_S {
                continue;
            }
            let cost = first.seconds + ride.cost + last.seconds + f64::from(s.unlock + s.dock_time);
            ride.seconds += f64::from(s.unlock + s.dock_time);
            ride.leg["duration"] = json!(ride.seconds.round());
            let seconds = first.seconds + ride.seconds + last.seconds;
            ride.leg["vehicle"] = json!({"shared":true,"system":s.id,"name":s.name,"type":"bike","planned":planned,"offers":s.offers});
            ride.leg["from"]["dock"] = dock(s, f);
            ride.leg["to"]["dock"] = dock(s, t);
            ride.leg["unlock"] = json!(s.unlock);
            ride.leg["dockTime"] = json!(s.dock_time);
            routed.push(Routed {
                candidate,
                cost,
                seconds,
                last_seconds: last.seconds,
                legs: vec![first.leg, ride.leg, last.leg],
            });
        }
        // transit_way uses Option for an unroutable leg. Preserve cancellation
        // and request-budget errors rather than converting them to no_share.
        control.request_result().map_err(stopped)?;
        routed.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        // Evaluate bounded pickup alternatives before ranking the final options.
        let mut alternatives = Vec::new();
        for r in &routed {
            let s = systems[r.candidate.system];
            let bike_pace = s.bike_pace(planned, body.bike_speed);
            let bike_ask = TransitWayAsk {
                prefs: &bike_prefs,
                street: bike_street,
                kind: "bike",
                pace: bike_pace,
                nominal: 5.0,
                control,
            };
            let (_, pickups, _) = ends.iter().find(|e| e.0 == r.candidate.system).unwrap();
            let chosen_to = &s.docks[r.candidate.to];
            let mut choices = Vec::new();
            for &(di, _) in pickups.iter().filter(|(di, _)| *di != r.candidate.from && *di != r.candidate.to).take(2) {
                let d = &s.docks[di];
                let Some(first) = self.transit_way(&walk_ask, a, d.at, ("", &d.name)) else {
                    continue;
                };
                let Some(mut ride) = self.transit_way(&bike_ask, d.at, chosen_to.at, (&d.name, &chosen_to.name)) else {
                    continue;
                };
                if first.seconds > 600.0 || ride.seconds > SHARE_RIDE_S {
                    continue;
                }
                ride.seconds += f64::from(s.unlock + s.dock_time);
                ride.leg["duration"] = json!(ride.seconds.round());
                for field in ["vehicle", "unlock", "dockTime"] {
                    ride.leg[field] = r.legs[1][field].clone();
                }
                ride.leg["from"]["dock"] = dock(s, d);
                ride.leg["to"]["dock"] = dock(s, chosen_to);
                choices.push(Routed {
                    candidate: Candidate {
                        system: r.candidate.system,
                        from: di,
                        to: r.candidate.to,
                        cost: 0.0,
                    },
                    cost: first.seconds + ride.cost + r.last_seconds + f64::from(s.unlock + s.dock_time),
                    seconds: first.seconds + ride.seconds + r.last_seconds,
                    last_seconds: r.last_seconds,
                    legs: vec![first.leg, ride.leg, r.legs[2].clone()],
                });
            }
            choices.sort_by(|a, b| a.cost.total_cmp(&b.cost));
            alternatives.extend(choices);
        }
        control.request_result().map_err(stopped)?;
        if routed.is_empty() {
            return Err(no_share());
        }
        routed.extend(alternatives);
        routed.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        let mut pairs = HashSet::new();
        routed.retain(|r| pairs.insert((r.candidate.system, r.candidate.from, r.candidate.to)));
        let eligible: Vec<_> = routed.iter().filter(|r| walk.as_ref().is_none_or(|w| r.seconds < w.seconds)).collect();
        let selected = varied(&eligible, count);
        let mut used = Vec::new();
        let mut options = Vec::new();
        for r in selected {
            let s = systems[r.candidate.system];
            if !used.contains(&r.candidate.system) {
                used.push(r.candidate.system);
            }
            let backups = |pickup: bool| {
                let mut choices: Vec<_> = routed
                    .iter()
                    .filter(|alt| {
                        alt.candidate.system == r.candidate.system
                            && (alt.cost > r.cost || (alt.cost == r.cost && alt.seconds >= r.seconds))
                            && if pickup {
                                alt.candidate.to == r.candidate.to && alt.candidate.from != r.candidate.from
                            } else {
                                alt.candidate.from == r.candidate.from && alt.candidate.to != r.candidate.to
                            }
                    })
                    .collect();
                choices.sort_by(|a, b| a.cost.total_cmp(&b.cost));
                let mut seen = HashSet::new();
                choices
                    .into_iter()
                    .filter_map(|alt| {
                        let di = if pickup { alt.candidate.from } else { alt.candidate.to };
                        if !seen.insert(di) {
                            return None;
                        }
                        let d = &s.docks[di];
                        Some(json!({"dock":dock(s,d),"name":d.name,"extra":(alt.seconds-r.seconds).round()}))
                    })
                    .take(2)
                    .collect::<Vec<_>>()
            };
            let mut legs = r.legs.clone();
            legs[1]["alternatives"] = json!({"from":backups(true),"to":backups(false)});
            options.push(option(legs, when, body.arrive_by.is_some()));
        }
        if options.is_empty() {
            let Way { leg, .. } = walk.ok_or_else(no_share)?;
            options.push(option(vec![leg], when, body.arrive_by.is_some()));
        }
        let mut credits = crate::elevation_attribution(&[map]).as_array().unwrap().clone();
        for i in used {
            let s = systems[i];
            credits.push(s.credit());
        }
        let mut engine = self.meta(started, Some(settled), &[map]);
        engine["share"] = json!({"systems":ends.iter().map(|e| &systems[e.0].id).collect::<Vec<_>>(),"pickups":pickups,"dropoffs":dropoffs,"treesMs":trees_ms,"legsMs":legs_start.elapsed().as_secs_f64()*1000.0});
        Ok(json!({"options":options,"attribution":credits,"meta":engine}))
    }
}
fn option(mut legs: Vec<Value>, when: i64, arriving: bool) -> Value {
    let duration: i64 = legs.iter().map(|l| l["duration"].as_f64().unwrap().round() as i64).sum();
    let leave = if arriving { when - duration } else { when };
    let mut at = leave;
    let iso = |t| {
        chrono::DateTime::from_timestamp(t, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    for leg in &mut legs {
        leg["from"]["time"] = json!(iso(at));
        at += leg["duration"].as_f64().unwrap().round() as i64;
        leg["to"]["time"] = json!(iso(at));
    }
    let distance: f64 = legs.iter().map(|l| l["distance"].as_f64().unwrap_or(0.0)).sum();
    json!({"leaveAt":iso(leave),"arriveAt":iso(at),"duration":duration,"distance":distance,"rides":0,"legs":legs})
}
pub(crate) async fn handler(
    State(app): State<Arc<App>>,
    Extension(grant): Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let access = grant.access;
    let (body, mut uses) = match body {
        Ok(Json(v)) => {
            let uses = crate::gates::street_uses(&v);
            match read(v, app.walk_params.as_ref()) {
                Ok(b) => (b, uses),
                Err(p) => return crate::answer(Err(p)),
            }
        }
        Err(e) => return crate::unreadable(e),
    };
    // The request gates: transit and share bikes, by the modes asked for.
    for (mode, capability) in [("transit", Capability::TRANSIT), ("share", Capability::BIKE_SHARE)] {
        if body.modes.iter().any(|m| m == mode) {
            uses.push(capability);
        }
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    crate::admission::run(app, "journey share".into(), move |app, control| {
        if access == crate::clients::Access::Public {
            app.share_journey::<true>(&body, control)
        } else {
            app.share_journey::<false>(&body, control)
        }
        .map(|mut out| {
            let regions = crate::street::regions(&out);
            out["profiles"] = json!({
                "walk": crate::street::echo(app, body.walk(), &regions),
                "bike": crate::street::echo(app, body.bike(), &regions),
            });
            out
        })
    })
    .await
}

#[cfg(test)]
mod strict_tests {
    use super::*;

    #[test]
    fn excluded_docks_rejects_unknown_fields() {
        let ok = read(
            json!({"from": [0.0, 0.0], "to": [0.01, 0.0], "modes": ["share"], "docks": {"empty": ["a"], "full": ["b"]}}),
            None,
        );
        assert!(ok.is_ok());

        let err = read(
            json!({"from": [0.0, 0.0], "to": [0.01, 0.0], "modes": ["share"], "docks": {"empty": ["a"], "bogus": ["b"]}}),
            None,
        )
        .err()
        .expect("unknown field in docks must fail");
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "bad_request");
    }
}
