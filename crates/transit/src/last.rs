//! A bounded, static-timetable last departure. No realtime or coverage promise.
//!
//! The answer comes from the trips with stated times. What could change it
//! is checked against the journeys that could be the answer (#199): a route
//! or feed counts only if some journey of at most three hours between these
//! ends could use it, and a trip on approximate headways only if it could
//! run late enough to give a later departure than the one claimed.
use crate::{
    build::day_origin,
    plan,
    raptor::{Journey, Query, Raptor},
    tt::{self, Timetable},
};
use anyhow::{Context, Result};
use chrono::{NaiveDate, TimeZone};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn iso(t: i64) -> String {
    plan::local_iso(t, chrono_tz::UTC, true)
}

pub struct Answer {
    pub value: Value,
    pub feeds: Vec<u16>,
}

/// Past the journey limit: no journey that counts passes this stop.
const FAR: u32 = u32::MAX;
/// Searches after the first to find the latest departure within the limit.
const TIGHTEN: usize = 4;
/// Maximum elapsed gap between consecutive departures in continuous overnight service.
const OVERNIGHT_GAP_S: i64 = 7200;
/// Maximum forward steps across an overnight span (at most 8 elapsed hours;
/// every two steps advance strictly past `OVERNIGHT_GAP_S`).
const MAX_OVERNIGHT_STEPS: usize = 12;
/// Stops to look at next, each once.
struct Pending {
    list: Vec<u32>,
    on: Vec<bool>,
}

impl Pending {
    fn improve(&mut self, lb: &mut [u32], s: u32, t: i64) {
        if t <= plan::HORIZON_S && (t.max(0) as u32) < lb[s as usize] {
            lb[s as usize] = t.max(0) as u32;
            if !self.on[s as usize] {
                self.on[s as usize] = true;
                self.list.push(s);
            }
        }
    }
    fn take(&mut self) -> Vec<u32> {
        let list = std::mem::take(&mut self.list);
        for &s in &list {
            self.on[s as usize] = false;
        }
        list
    }
}

/// Lower bounds on the seconds from the start to each stop (`reverse`: from
/// each stop to the finish), for journeys of at most six rides and three
/// hours: the walk at the end, rides and footpaths, without waits or change
/// times. A ride takes at least its route's quickest arrival offset less its
/// slowest departure offset. FAR: no journey within the limit passes there.
fn bounds(tt: &Timetable, ends: &[(u32, u32)], reverse: bool, route_ok: &impl Fn(u32) -> bool, stopped: &impl Fn() -> bool) -> Vec<u32> {
    let mut lb = vec![FAR; tt.stops.len()];
    let mut pending = Pending {
        list: Vec::new(),
        on: vec![false; tt.stops.len()],
    };
    let mut seen = vec![u32::MAX; tt.routes.len()];
    for &(s, secs) in ends {
        pending.improve(&mut lb, s, i64::from(secs));
    }
    let (on, off) = if reverse { (tt::ALIGHT, tt::BOARD) } else { (tt::BOARD, tt::ALIGHT) };
    for round in 0..=plan::MAX_RIDES as u32 {
        if stopped() {
            break;
        }
        // Footpaths from what the last round reached (and from the ends).
        let reached = pending.take();
        for &s in &reached {
            let feet = if reverse { tt.foot_in(s) } else { tt.foot_out(s) };
            for &[q, secs] in feet {
                let t = i64::from(lb[s as usize]) + i64::from(secs);
                pending.improve(&mut lb, q, t);
            }
        }
        let marked: Vec<u32> = reached.into_iter().chain(pending.take()).collect();
        if round == plan::MAX_RIDES as u32 || marked.is_empty() {
            break;
        }
        for &s in &marked {
            for &[r, _] in tt.stop_routes(s) {
                if seen[r as usize] == round || !route_ok(r) {
                    continue;
                }
                seen[r as usize] = round;
                let route = &tt.routes[r as usize];
                let (at, n) = (route.stops_at as usize, route.n_stops as usize);
                let mut best = i64::MAX;
                for k in 0..n {
                    let p = at + if reverse { n - 1 - k } else { k };
                    let s = tt.route_stop[p];
                    let (dep, arr) = (i64::from(tt.route_maxdep[p]), i64::from(tt.route_minarr[p]));
                    if best != i64::MAX && tt.route_flags[p] & off != 0 {
                        pending.improve(&mut lb, s, if reverse { best - dep } else { best + arr });
                    }
                    if tt.route_flags[p] & on != 0 && lb[s as usize] != FAR {
                        let here = i64::from(lb[s as usize]);
                        best = best.min(if reverse { here + arr } else { here - dep });
                    }
                }
            }
        }
    }
    lb
}

/// Whether a ride from an earlier stop `i` to a later `j` of `n` fits within
/// the journey limit: `from(i) + to(j)` at most three hours, each `None` where
/// the ride can't start or end (the hop's least time is folded into them).
fn rideable(n: usize, from: impl Fn(usize) -> Option<i64>, to: impl Fn(usize) -> Option<i64>) -> bool {
    let mut best = i64::MAX;
    for j in 0..n {
        if best != i64::MAX
            && let Some(t) = to(j)
            && best + t <= plan::HORIZON_S
        {
            return true;
        }
        if let Some(f) = from(j) {
            best = best.min(f);
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub fn assess(
    tt: &Timetable,
    r: &mut Raptor,
    access: &[(u32, u32)],
    egress: &[(u32, u32)],
    date: NaiveDate,
    zone: chrono_tz::Tz,
    allowed: impl Fn(u32) -> bool,
    stopped: impl Fn() -> bool,
) -> Result<Answer> {
    let t0_date = chrono::DateTime::from_timestamp(tt.t0, 0).context("timetable t0 out of range")?.date_naive();
    let next = date.succ_opt().context("service date past NaiveDate::MAX")?;
    let midnight = |d: NaiveDate| {
        d.and_hms_opt(0, 0, 0)
            .and_then(|dt| zone.from_local_datetime(&dt).earliest())
            .and_then(|t| t.timestamp().checked_sub(tt.t0))
    };
    let start = day_origin(zone, date).checked_sub(tt.t0).context("timetable t0 out of range")?;
    let end = day_origin(zone, next)
        .checked_sub(tt.t0)
        .and_then(|v| v.checked_add(12 * 3600))
        .context("timetable t0 out of range")?;
    let mut value = json!({"status":"unknown", "serviceDay":date.to_string(), "timezone":zone.name(),
        "searched":{"from":iso(tt.unix(start)), "to":iso(tt.unix(end + plan::HORIZON_S)),
        "maxRides":plan::MAX_RIDES, "maxJourneySeconds":plan::HORIZON_S, "accessSeconds":2700,
        "overnight":"no gap over two elapsed hours between usable departures from local midnight to 06:00"}});
    let mut feeds = Vec::new();
    macro_rules! unknown {
        ($reason:expr) => {{
            value["reason"] = json!($reason);
            return Ok(Answer { value, feeds });
        }};
    }
    if tt.provenance.is_empty() {
        unknown!("missing_service_provenance");
    }
    if start < 0 || end + plan::HORIZON_S >= (crate::tt::DAYS as i64 - 1) * 86400 {
        unknown!("outside_timetable_window");
    }
    let zone_of = |z: u16| tt.meta["timeZones"][z as usize].as_str().and_then(|s| s.parse::<chrono_tz::Tz>().ok());
    let index = date.signed_duration_since(t0_date).num_days();
    let has = |dates: &tt::Days, i: i64| (0..crate::tt::DAYS as i64).contains(&i) && dates[i as usize / 64] & (1 << (i % 64)) != 0;
    // Routes and feeds this client may use. A route is searched only if it
    // runs near the service day (a trip of a UTC day reaches its stops within
    // two); the bounds, and so which feeds' calendars must cover the night,
    // count every allowed route, so a feed whose calendar ran out still does.
    let (first_day, last_day) = ((start - 86_400).div_euclid(86_400) - 2, (end + plan::HORIZON_S).div_euclid(86_400));
    let permitted: Vec<bool> = (0..tt.routes.len() as u32).map(&allowed).collect();
    let route_ok = |ri: u32| permitted[ri as usize];
    let from = bounds(tt, access, false, &route_ok, &stopped);
    let to = bounds(tt, egress, true, &route_ok, &stopped);
    if stopped() {
        unknown!("work_limit");
    }
    let lb = |v: &[u32], s: u32| Some(i64::from(v[s as usize])).filter(|&t| t != i64::from(FAR));
    // A route counts if a ride on it fits in a journey within the limit.
    let mut relevant = vec![false; tt.routes.len()];
    let mut feed_set = HashSet::new();
    let mut reach_set = HashSet::new();
    for (ri, route) in tt.routes.iter().enumerate() {
        if !permitted[ri] {
            continue;
        }
        let at = route.stops_at as usize;
        let ok = rideable(
            route.n_stops as usize,
            |i| {
                (tt.route_flags[at + i] & tt::BOARD != 0)
                    .then(|| lb(&from, tt.route_stop[at + i]).map(|t| t - i64::from(tt.route_maxdep[at + i])))
                    .flatten()
            },
            |j| {
                (tt.route_flags[at + j] & tt::ALIGHT != 0)
                    .then(|| lb(&to, tt.route_stop[at + j]).map(|t| t + i64::from(tt.route_minarr[at + j])))
                    .flatten()
            },
        );
        if !ok {
            continue;
        }
        reach_set.insert(tt.lines[route.line as usize].feed);
        if (first_day..=last_day).any(|d| tt.route_runs(ri as u32, d)) {
            relevant[ri] = true;
            feed_set.insert(tt.lines[route.line as usize].feed);
        }
    }
    let relevant = |x: u32| relevant[x as usize];
    feeds = feed_set.into_iter().collect();
    feeds.sort_unstable();
    // Feeds with a route within reach, running or not: their calendars must
    // cover the night, or one that has run out would look like no service.
    let mut reach: Vec<u16> = reach_set.into_iter().collect();
    reach.sort_unstable();
    for &f in &reach {
        let meta = &tt.meta["feeds"][f as usize];
        let dates = || {
            Some((
                NaiveDate::parse_from_str(meta["validFrom"].as_str()?, "%Y-%m-%d").ok()?,
                NaiveDate::parse_from_str(meta["validTo"].as_str()?, "%Y-%m-%d").ok()?,
            ))
        };
        if dates().is_none_or(|(a, b)| date < a || next > b) {
            unknown!("incomplete_calendar");
        }
    }
    let has_date = |p: &crate::tt::Provenance| has(&p.dates, index);
    let approximate = |trip: u32| tt.provenance[trip as usize].timing == 2;
    let mut inspected = 0usize;
    let service_on = |trip: u32, day: i64, d: NaiveDate, idx: i64| {
        let p = &tt.provenance[trip as usize];
        if !has(&p.dates, idx) {
            return false;
        }
        let tz = zone_of(p.zone).unwrap_or(chrono_tz::UTC);
        day_origin(tz, d) - tt.t0 + i64::from(p.start) == day * 86400 + i64::from(tt.trips[trip as usize].first_dep)
    };
    let service = |trip: u32, day: i64| service_on(trip, day, date, index);
    // Generated headway departures are never ridden: their times are invented.
    let exact = |trip: u32, _: i64, _: usize, _: usize| !approximate(trip);
    let mut search = |time: i64, horizon: i64, first: &dyn Fn(u32, i64, usize, u32) -> bool| -> Option<Journey> {
        let mut query = Query {
            access,
            egress,
            time,
            horizon,
            rides: plan::MAX_RIDES,
            route_ok: &relevant,
            trip_ok: &exact,
        };
        let mut best = r.backward_first(tt, &query, first).into_iter().max_by_key(Journey::leave)?;
        // A late deadline can leave a rider waiting at a transfer until noon.
        // A journey within the limit leaves no later than the latest one, so
        // arrives by three hours after it: search again to that deadline.
        // Each pass leaves earlier or settles it; none left means none counts.
        for _ in 0..TIGHTEN {
            if best.arrive() - best.leave() <= plan::HORIZON_S || stopped() {
                return Some(best);
            }
            query.time = best.leave() + plan::HORIZON_S;
            best = r.backward_first(tt, &query, first).into_iter().max_by_key(Journey::leave)?;
        }
        // Still too long: returned so the caller says it can't settle it.
        Some(best)
    };
    let mut last = search(end + plan::HORIZON_S, start - 2701, &|trip, day, i, _| {
        let dep = tt.at(trip, day, i).1;
        dep >= start && dep < end && !approximate(trip) && service(trip, day)
    });
    if stopped() {
        unknown!("work_limit");
    }
    if last.as_ref().is_some_and(|j| j.arrive() - j.leave() > plan::HORIZON_S) {
        unknown!("journey_exceeds_limit");
    }
    // Each local boundary is converted separately: DST nights have 5 or 7
    // elapsed hours, never a fabricated fixed-length civil day.
    let Some(night) = midnight(next) else {
        unknown!("ambiguous_overnight_boundary");
    };
    let Some(morning) = zone
        .from_local_datetime(&next.and_hms_opt(6, 0, 0).unwrap())
        .single()
        .map(|t| t.timestamp() - tt.t0)
    else {
        unknown!("ambiguous_overnight_boundary");
    };
    if !(1..=8 * 3600).contains(&(morning - night)) {
        unknown!("overnight_exceeds_limit");
    }
    // Before local midnight, a feed whose agency timezone lies east of the
    // origin (or a post-midnight ride whose access walk starts before midnight)
    // can carry a late-evening departure under the next GTFS service date.
    if let Some(initial) = &last
        && initial.leave() < night
    {
        let lo = initial.leave() + 1;
        let hi = night - 1;
        if lo <= hi {
            let evening = search(hi + plan::HORIZON_S, lo - 1, &|trip, day, i, secs| {
                let leave = tt.at(trip, day, i).1 - i64::from(secs);
                leave >= lo && leave <= hi && !approximate(trip) && service_on(trip, day, next, index + 1)
            });
            if stopped() {
                unknown!("work_limit");
            }
            if evening.as_ref().is_some_and(|j| j.arrive() - j.leave() > plan::HORIZON_S) {
                unknown!("journey_exceeds_limit");
            }
            if let Some(evening) = evening {
                last = Some(evening);
            }
        }
    }
    // Walk overnight departures forward from local midnight, each within two
    // elapsed hours of the last. Reaching local 06:00 without a gap over two
    // hours is throughNight; otherwise the first gap over two hours marks the
    // overnight break, and next-service-day morning trips beyond it are never
    // claimed.
    let mut through = false;
    let mut gap_from = None;
    if last.is_some() {
        let mut cursor = night;
        let mut first_step = true;
        for _ in 0..MAX_OVERNIGHT_STEPS {
            if stopped() {
                unknown!("work_limit");
            }
            let lo = if first_step {
                first_step = false;
                night
            } else {
                cursor + 1
            };
            let hi = cursor + OVERNIGHT_GAP_S;
            let found = search(hi + plan::HORIZON_S, lo - 1, &|trip, day, i, secs| {
                let leave = tt.at(trip, day, i).1 - i64::from(secs);
                leave >= lo && leave <= hi && !approximate(trip)
            });
            if stopped() {
                unknown!("work_limit");
            }
            if found.as_ref().is_some_and(|j| j.arrive() - j.leave() > plan::HORIZON_S) {
                unknown!("journey_exceeds_limit");
            }
            let Some(found) = found else {
                gap_from = Some(lo);
                break;
            };
            let leave = found.leave();
            if leave >= morning {
                through = true;
                break;
            }
            if last.as_ref().is_none_or(|j| leave > j.leave()) {
                last = Some(found);
            }
            cursor = leave;
        }
        if !through && gap_from.is_none() {
            unknown!("later_departure_on_next_service_day");
        }
    }
    if let Some(j) = &last
        && !through
    {
        if j.arrive() - j.leave() > plan::HORIZON_S {
            unknown!("journey_exceeds_limit");
        }
        // A trip of the service day that first boards after 06:00 the next
        // morning (a long-distance train on its second day, a feed whose
        // operating day runs into the morning) isn't the night's last: the
        // next day's service has begun, and a morning train isn't claimed.
        if j.leave() >= morning {
            unknown!("service_day_exceeds_horizon");
        }
    }
    if !(last.is_some() && through) {
        // More trips can only add journeys, so throughNight stands. Otherwise
        // a journey that could change the answer leaves after the claimed
        // departure (or fills the overnight gap) and boards before next-day
        // noon, so it runs between `after` and `end` plus three hours.
        let after = match &last {
            Some(j) => (j.leave() + 1).min(gap_from.unwrap_or(i64::MAX)),
            None => start - 2700,
        };
        // A feed that dropped trips for broken times can't say where they
        // run: it refuses if any of its stops is within three hours of
        // either end (its broken trips' stops are mostly its others').
        let dropped = |f: u16| {
            tt.meta["feeds"][f as usize]["warnings"]["trips whose times go back or are missing at an end (dropped)"]
                .as_u64()
                .unwrap_or(0)
                > 0
        };
        // Any feed this client may use, whether or not a route of it is
        // within reach: a broken trip may be the only service at its stops.
        let mut broken: Vec<u16> = (0..tt.routes.len())
            .filter(|&r| permitted[r])
            .map(|r| tt.line_of(r as u32).feed)
            .filter(|&f| dropped(f))
            .collect();
        broken.sort_unstable();
        broken.dedup();
        if !broken.is_empty()
            && (0..tt.stops.len() as u32).any(|s| broken.contains(&tt.stops[s as usize].feed) && (lb(&from, s).is_some() || lb(&to, s).is_some()))
        {
            unknown!("incomplete_stop_times");
        }
        // A trip on approximate headways runs roughly so from its first
        // generated departure to its last plus one headway (the greatest gap
        // between them), then the trip's length to its last stop. It refuses
        // if that could reach past `after`. With one generated departure its
        // headway is unknown, so it refuses on its dates.
        for (ri, route) in tt.routes.iter().enumerate() {
            if !relevant(ri as u32) {
                continue;
            }
            if stopped() {
                unknown!("work_limit");
            }
            // (GTFS trip, date) -> its generated starts, zone and length.
            let mut windows: HashMap<(u32, i64), (Vec<u32>, u16, i64)> = HashMap::new();
            for ti in route.trips_at..route.trips_at + route.n_trips {
                inspected += 1;
                if inspected > 2_000_000 {
                    unknown!("work_limit");
                }
                let p = &tt.provenance[ti as usize];
                if p.timing != 2 {
                    continue;
                }
                let trip = &tt.trips[ti as usize];
                let length = i64::from(tt.profiles[trip.profile as usize + 2 * (route.n_stops as usize - 1)]);
                for i in index - 2..=index + 1 {
                    if has(&p.dates, i) {
                        let w = windows.entry((trip.gtfs, i)).or_insert((Vec::new(), p.zone, length));
                        w.0.push(p.start);
                        w.2 = w.2.max(length);
                    }
                }
            }
            for ((_, i), (mut starts, zone, length)) in windows {
                let Some(tz) = zone_of(zone) else {
                    unknown!("unknown_timezone");
                };
                starts.sort_unstable();
                starts.dedup();
                let target_date = t0_date
                    .checked_add_days(chrono::Days::new(i.max(0) as u64))
                    .context("headway date out of range")?;
                let origin = day_origin(tz, target_date) - tt.t0;
                let lo = origin + i64::from(starts[0]);
                let gap = starts.windows(2).map(|w| i64::from(w[1] - w[0])).max();
                let hi = gap.map(|g| origin + i64::from(starts[starts.len() - 1]) + g + length);
                if hi.is_none_or(|hi| hi >= after) && lo <= end + plan::HORIZON_S {
                    unknown!("headway_service_has_no_exact_departure");
                }
            }
        }
    }
    if last.is_none() {
        // A trip of the service day whose first boarding falls outside the
        // searched interval leaves "no service" unproven. (Next to a claimed
        // departure it can't matter: it would leave before the interval, or
        // after next-day noon, a day past the night in question.)
        for (ri, route) in tt.routes.iter().enumerate() {
            if !relevant(ri as u32) {
                continue;
            }
            if stopped() {
                unknown!("work_limit");
            }
            for ti in route.trips_at..route.trips_at + route.n_trips {
                inspected += 1;
                if inspected > 2_000_000 {
                    unknown!("work_limit");
                }
                let p = &tt.provenance[ti as usize];
                if p.timing == 2 || !has_date(p) {
                    continue;
                }
                let Some(tz) = zone_of(p.zone) else {
                    unknown!("unknown_timezone");
                };
                let first = day_origin(tz, date) - tt.t0 + i64::from(p.start);
                for (i, &stop) in tt.route_stops(ri as u32).iter().enumerate() {
                    if access.iter().any(|&(s, _)| s == stop) {
                        let dep = first + i64::from(tt.profiles[tt.trips[ti as usize].profile as usize + 2 * i + 1]);
                        if dep < start || dep >= end {
                            unknown!("service_day_exceeds_horizon");
                        }
                    }
                }
            }
        }
    }
    value["searched"]["overnightFrom"] = json!(iso(tt.unix(night)));
    if last.is_some() && through {
        value["status"] = json!("throughNight");
    } else if let Some(j) = last {
        // Backward search maximizes departure against a loose deadline and can
        // pick a later transfer than necessary; one forward pass from the
        // winning departure gives the earliest arrival for leaving at `leave`.
        let leave = j.leave();
        let arrive = r
            .forward(
                tt,
                &Query {
                    access,
                    egress,
                    time: leave,
                    horizon: j.arrive(),
                    rides: plan::MAX_RIDES,
                    route_ok: &relevant,
                    trip_ok: &exact,
                },
            )
            .into_iter()
            .filter(|f| f.leave() == leave && f.arrive() < j.arrive())
            .map(|f| f.arrive())
            .min()
            .unwrap_or_else(|| j.arrive());
        value["status"] = json!("lastDeparture");
        value["departure"] = json!(iso(tt.unix(leave)));
        value["arrival"] = json!(iso(tt.unix(arrive)));
    } else {
        value["status"] = json!("noService");
    }
    Ok(Answer { value, feeds })
}
