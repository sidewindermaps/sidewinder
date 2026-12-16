//! A bounded, static-timetable last departure. No realtime or coverage promise.
//!
//! The answer comes from the trips with stated times. What could change it
//! is checked against the journeys that could be the answer: a route
//! or feed counts only if some journey of at most three hours between these
//! ends could use it, and a trip on approximate headways only if it could
//! run late enough to give a later departure than the one claimed.
use crate::{
    build::day_origin,
    plan,
    raptor::{Journey, Query as RaptorQuery, Raptor},
    tt::{self, Timetable},
};
use anyhow::{Context, Result};
use chrono::{NaiveDate, TimeZone};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn iso(t: i64) -> String {
    plan::local_iso(t, chrono_tz::UTC, true)
}

pub struct Query<'a> {
    pub access: &'a [(u32, u32)],
    pub egress: &'a [(u32, u32)],
    pub date: NaiveDate,
    pub zone: chrono_tz::Tz,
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
/// Maximum trip/provenance records scanned in uncertainty checks before giving up.
const MAX_INSPECTED_TRIPS: usize = 2_000_000;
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

struct ServiceWindow {
    t0_date: NaiveDate,
    date: NaiveDate,
    next: NaiveDate,
    index: i64,
    start: i64,
    end: i64,
}

struct RouteReach {
    relevant: Vec<bool>,
    feeds: Vec<u16>,
    reach: Vec<u16>,
}

struct SearchEnv<'a, 't> {
    tt: &'a Timetable<'t>,
    query: &'a Query<'a>,
    relevant: &'a [bool],
    stopped: &'a dyn Fn() -> bool,
}

impl SearchEnv<'_, '_> {
    fn search_latest(&self, r: &mut Raptor, time: i64, horizon: i64, first: &dyn Fn(u32, i64, usize, u32) -> bool) -> Result<Option<Journey>, &'static str> {
        let route_ok = |x: u32| self.relevant[x as usize];
        // Generated headway departures are never ridden: their times are invented.
        let exact = |trip: u32, _: i64, _: usize, _: usize| self.tt.provenance[trip as usize].timing != 2;
        let mut rq = RaptorQuery {
            access: self.query.access,
            egress: self.query.egress,
            time,
            horizon,
            rides: plan::MAX_RIDES,
            route_ok: &route_ok,
            trip_ok: &exact,
        };
        let mut best = r.backward_first(self.tt, &rq, first).into_iter().max_by_key(Journey::leave);
        // A late deadline can leave a rider waiting at a transfer until noon.
        // A journey within the limit leaves no later than the latest one, so
        // arrives by three hours after it: search again to that deadline.
        // Each pass leaves earlier or settles it; none left means none counts.
        for _ in 0..TIGHTEN {
            let Some(ref cur) = best else { break };
            if cur.arrive() - cur.leave() <= plan::HORIZON_S || (self.stopped)() {
                break;
            }
            rq.time = cur.leave() + plan::HORIZON_S;
            best = r.backward_first(self.tt, &rq, first).into_iter().max_by_key(Journey::leave);
        }
        if (self.stopped)() {
            return Err("work_limit");
        }
        if best.as_ref().is_some_and(|j| j.arrive() - j.leave() > plan::HORIZON_S) {
            return Err("journey_exceeds_limit");
        }
        Ok(best)
    }
}

fn has_day(dates: &tt::Days, i: i64) -> bool {
    (0..tt::DAYS as i64).contains(&i) && dates[i as usize / 64] & (1 << (i % 64)) != 0
}

fn lb(v: &[u32], s: u32) -> Option<i64> {
    Some(i64::from(v[s as usize])).filter(|&t| t != i64::from(FAR))
}

fn zone_of(tt: &Timetable, z: u16) -> Option<chrono_tz::Tz> {
    tt.meta["timeZones"][z as usize].as_str().and_then(|s| s.parse::<chrono_tz::Tz>().ok())
}

fn service_on(tt: &Timetable, trip: u32, day: i64, d: NaiveDate, idx: i64) -> bool {
    let p = &tt.provenance[trip as usize];
    if !has_day(&p.dates, idx) {
        return false;
    }
    let tz = zone_of(tt, p.zone).unwrap_or(chrono_tz::UTC);
    day_origin(tz, d) - tt.t0 + i64::from(p.start) == day * 86400 + i64::from(tt.trips[trip as usize].first_dep)
}

fn classify_routes(tt: &Timetable, permitted: &[bool], from: &[u32], to: &[u32], w: &ServiceWindow) -> RouteReach {
    // Routes and feeds this client may use. A route is searched only if it
    // runs near the service day (a trip of a UTC day reaches its stops within
    // two); the bounds, and so which feeds' calendars must cover the night,
    // count every allowed route, so a feed whose calendar ran out still does.
    let (first_day, last_day) = ((w.start - 86_400).div_euclid(86_400) - 2, (w.end + plan::HORIZON_S).div_euclid(86_400));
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
                    .then(|| lb(from, tt.route_stop[at + i]).map(|t| t - i64::from(tt.route_maxdep[at + i])))
                    .flatten()
            },
            |j| {
                (tt.route_flags[at + j] & tt::ALIGHT != 0)
                    .then(|| lb(to, tt.route_stop[at + j]).map(|t| t + i64::from(tt.route_minarr[at + j])))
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
    let mut feeds: Vec<u16> = feed_set.into_iter().collect();
    feeds.sort_unstable();
    let mut reach: Vec<u16> = reach_set.into_iter().collect();
    reach.sort_unstable();
    RouteReach { relevant, feeds, reach }
}

fn check_calendars(tt: &Timetable, reach: &[u16], date: NaiveDate, next: NaiveDate) -> Result<(), &'static str> {
    // Feeds with a route within reach, running or not: their calendars must
    // cover the night, or one that has run out would look like no service.
    for &f in reach {
        let meta = &tt.meta["feeds"][f as usize];
        let dates = || {
            Some((
                NaiveDate::parse_from_str(meta["validFrom"].as_str()?, "%Y-%m-%d").ok()?,
                NaiveDate::parse_from_str(meta["validTo"].as_str()?, "%Y-%m-%d").ok()?,
            ))
        };
        if dates().is_none_or(|(a, b)| date < a || next > b) {
            return Err("incomplete_calendar");
        }
    }
    Ok(())
}

fn overnight_bounds(tt: &Timetable, next: NaiveDate, zone: chrono_tz::Tz) -> Result<(i64, i64), &'static str> {
    // Each local boundary is converted separately: DST nights have 5 or 7
    // elapsed hours, never a fabricated fixed-length civil day.
    let night = next
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| zone.from_local_datetime(&dt).earliest())
        .and_then(|t| t.timestamp().checked_sub(tt.t0))
        .ok_or("ambiguous_overnight_boundary")?;
    let morning = zone
        .from_local_datetime(&next.and_hms_opt(6, 0, 0).expect("valid time"))
        .single()
        .map(|t| t.timestamp() - tt.t0)
        .ok_or("ambiguous_overnight_boundary")?;
    if !(1..=8 * 3600).contains(&(morning - night)) {
        return Err("overnight_exceeds_limit");
    }
    Ok((night, morning))
}

fn search_evening(env: &SearchEnv<'_, '_>, r: &mut Raptor, w: &ServiceWindow, night: i64, last: &mut Option<Journey>) -> Result<(), &'static str> {
    // Before local midnight, a feed whose agency timezone lies east of the
    // origin (or a post-midnight ride whose access walk starts before midnight)
    // can carry a late-evening departure under the next GTFS service date.
    let Some(initial) = last.as_ref() else {
        return Ok(());
    };
    if initial.leave() >= night {
        return Ok(());
    }
    let lo = initial.leave() + 1;
    let hi = night - 1;
    if lo <= hi
        && let Some(evening) = env.search_latest(r, hi + plan::HORIZON_S, lo - 1, &|trip, day, i, secs| {
            let leave = env.tt.at(trip, day, i).1 - i64::from(secs);
            leave >= lo && leave <= hi && env.tt.provenance[trip as usize].timing != 2 && service_on(env.tt, trip, day, w.next, w.index + 1)
        })?
    {
        *last = Some(evening);
    }
    Ok(())
}

fn walk_overnight(env: &SearchEnv<'_, '_>, r: &mut Raptor, night: i64, morning: i64, last: &mut Option<Journey>) -> Result<(bool, Option<i64>), &'static str> {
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
            if (env.stopped)() {
                return Err("work_limit");
            }
            let lo = if first_step {
                first_step = false;
                night
            } else {
                cursor + 1
            };
            let hi = cursor + OVERNIGHT_GAP_S;
            let found = env.search_latest(r, hi + plan::HORIZON_S, lo - 1, &|trip, day, i, secs| {
                let leave = env.tt.at(trip, day, i).1 - i64::from(secs);
                leave >= lo && leave <= hi && env.tt.provenance[trip as usize].timing != 2
            })?;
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
                *last = Some(found);
            }
            cursor = leave;
        }
        if !through && gap_from.is_none() {
            return Err("later_departure_on_next_service_day");
        }
    }
    if let Some(j) = last.as_ref()
        && !through
    {
        if j.arrive() - j.leave() > plan::HORIZON_S {
            return Err("journey_exceeds_limit");
        }
        // A trip of the service day that first boards after 06:00 the next
        // morning (a long-distance train on its second day, a feed whose
        // operating day runs into the morning) isn't the night's last: the
        // next day's service has begun, and a morning train isn't claimed.
        if j.leave() >= morning {
            return Err("service_day_exceeds_horizon");
        }
    }
    Ok((through, gap_from))
}

fn check_dropped_trips(tt: &Timetable, permitted: &[bool], from: &[u32], to: &[u32]) -> Result<(), &'static str> {
    // A feed that dropped trips for broken times can't say where they run: it
    // refuses if any of its stops is within three hours of either end (its
    // broken trips' stops are mostly its others').
    let dropped = |f: u16| {
        tt.meta["feeds"][f as usize]["warnings"]["trips whose times go back or are missing at an end (dropped)"]
            .as_u64()
            .unwrap_or(0)
            > 0
    };
    // Any feed this client may use, whether or not a route of it is within
    // reach: a broken trip may be the only service at its stops.
    let mut broken: Vec<u16> = (0..tt.routes.len())
        .filter(|&r| permitted[r])
        .map(|r| tt.line_of(r as u32).feed)
        .filter(|&f| dropped(f))
        .collect();
    broken.sort_unstable();
    broken.dedup();
    if !broken.is_empty() && (0..tt.stops.len() as u32).any(|s| broken.contains(&tt.stops[s as usize].feed) && (lb(from, s).is_some() || lb(to, s).is_some())) {
        return Err("incomplete_stop_times");
    }
    Ok(())
}

fn check_headway_uncertainties(env: &SearchEnv<'_, '_>, w: &ServiceWindow, after: i64, inspected: &mut usize) -> Result<Option<&'static str>> {
    // A trip on approximate headways runs roughly so from its first generated
    // departure to its last plus one headway (the greatest gap between them),
    // then the trip's length to its last stop. It refuses if that could reach
    // past `after`. With one generated departure its headway is unknown, so it
    // refuses on its dates.
    for (ri, route) in env.tt.routes.iter().enumerate() {
        if !env.relevant[ri] {
            continue;
        }
        if (env.stopped)() {
            return Ok(Some("work_limit"));
        }
        // (GTFS trip, date) -> its generated starts, zone and length.
        let mut windows: HashMap<(u32, i64), (Vec<u32>, u16, i64)> = HashMap::new();
        for ti in route.trips_at..route.trips_at + route.n_trips {
            *inspected += 1;
            if *inspected > MAX_INSPECTED_TRIPS {
                return Ok(Some("work_limit"));
            }
            let p = &env.tt.provenance[ti as usize];
            if p.timing != 2 {
                continue;
            }
            let trip = &env.tt.trips[ti as usize];
            let length = i64::from(env.tt.profiles[trip.profile as usize + 2 * (route.n_stops as usize - 1)]);
            for i in w.index - 2..=w.index + 1 {
                if has_day(&p.dates, i) {
                    let entry = windows.entry((trip.gtfs, i)).or_insert((Vec::new(), p.zone, length));
                    entry.0.push(p.start);
                    entry.2 = entry.2.max(length);
                }
            }
        }
        for ((_, i), (mut starts, zone, length)) in windows {
            let Some(tz) = zone_of(env.tt, zone) else {
                return Ok(Some("unknown_timezone"));
            };
            starts.sort_unstable();
            starts.dedup();
            let target_date = w
                .t0_date
                .checked_add_days(chrono::Days::new(i.max(0) as u64))
                .context("headway date out of range")?;
            let origin = day_origin(tz, target_date) - env.tt.t0;
            let lo = origin + i64::from(starts[0]);
            let gap = starts.windows(2).map(|pair| i64::from(pair[1] - pair[0])).max();
            let hi = gap.map(|g| origin + i64::from(starts[starts.len() - 1]) + g + length);
            if hi.is_none_or(|hi| hi >= after) && lo <= w.end + plan::HORIZON_S {
                return Ok(Some("headway_service_has_no_exact_departure"));
            }
        }
    }
    Ok(None)
}

fn check_outside_horizon(env: &SearchEnv<'_, '_>, w: &ServiceWindow, inspected: &mut usize) -> Result<(), &'static str> {
    // A trip of the service day whose first boarding falls outside the searched
    // interval leaves "no service" unproven. (Next to a claimed departure it
    // can't matter: it would leave before the interval, or after next-day
    // noon, a day past the night in question.)
    for (ri, route) in env.tt.routes.iter().enumerate() {
        if !env.relevant[ri] {
            continue;
        }
        if (env.stopped)() {
            return Err("work_limit");
        }
        for ti in route.trips_at..route.trips_at + route.n_trips {
            *inspected += 1;
            if *inspected > MAX_INSPECTED_TRIPS {
                return Err("work_limit");
            }
            let p = &env.tt.provenance[ti as usize];
            if p.timing == 2 || !has_day(&p.dates, w.index) {
                continue;
            }
            let Some(tz) = zone_of(env.tt, p.zone) else {
                return Err("unknown_timezone");
            };
            let first = day_origin(tz, w.date) - env.tt.t0 + i64::from(p.start);
            for (i, &stop) in env.tt.route_stops(ri as u32).iter().enumerate() {
                if env.query.access.iter().any(|&(s, _)| s == stop) {
                    let dep = first + i64::from(env.tt.profiles[env.tt.trips[ti as usize].profile as usize + 2 * i + 1]);
                    if dep < w.start || dep >= w.end {
                        return Err("service_day_exceeds_horizon");
                    }
                }
            }
        }
    }
    Ok(())
}

fn earliest_arrival(env: &SearchEnv<'_, '_>, r: &mut Raptor, j: &Journey) -> i64 {
    // Backward search maximizes departure against a loose deadline and can pick
    // a later transfer than necessary; one forward pass from the winning
    // departure gives the earliest arrival for leaving at `leave`.
    let leave = j.leave();
    let route_ok = |x: u32| env.relevant[x as usize];
    let exact = |trip: u32, _: i64, _: usize, _: usize| env.tt.provenance[trip as usize].timing != 2;
    r.forward(
        env.tt,
        &RaptorQuery {
            access: env.query.access,
            egress: env.query.egress,
            time: leave,
            horizon: j.arrive(),
            rides: plan::MAX_RIDES,
            route_ok: &route_ok,
            trip_ok: &exact,
        },
    )
    .into_iter()
    .filter(|f| f.leave() == leave && f.arrive() < j.arrive())
    .map(|f| f.arrive())
    .min()
    .unwrap_or_else(|| j.arrive())
}

pub fn assess(tt: &Timetable, r: &mut Raptor, query: &Query<'_>, allowed: impl Fn(u32) -> bool, stopped: impl Fn() -> bool) -> Result<Answer> {
    let t0_date = chrono::DateTime::from_timestamp(tt.t0, 0).context("timetable t0 out of range")?.date_naive();
    let next = query.date.succ_opt().context("service date past NaiveDate::MAX")?;
    let start = day_origin(query.zone, query.date).checked_sub(tt.t0).context("timetable t0 out of range")?;
    let end = day_origin(query.zone, next)
        .checked_sub(tt.t0)
        .and_then(|v| v.checked_add(12 * 3600))
        .context("timetable t0 out of range")?;
    let mut value = json!({"status":"unknown", "serviceDay":query.date.to_string(), "timezone":query.zone.name(),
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
    let w = ServiceWindow {
        t0_date,
        date: query.date,
        next,
        index: query.date.signed_duration_since(t0_date).num_days(),
        start,
        end,
    };
    let permitted: Vec<bool> = (0..tt.routes.len() as u32).map(&allowed).collect();
    let route_ok = |ri: u32| permitted[ri as usize];
    let from = bounds(tt, query.access, false, &route_ok, &stopped);
    let to = bounds(tt, query.egress, true, &route_ok, &stopped);
    if stopped() {
        unknown!("work_limit");
    }
    let routes = classify_routes(tt, &permitted, &from, &to, &w);
    feeds = routes.feeds;
    if let Err(reason) = check_calendars(tt, &routes.reach, query.date, next) {
        unknown!(reason);
    }
    let env = SearchEnv {
        tt,
        query,
        relevant: &routes.relevant,
        stopped: &stopped,
    };
    let mut last = match env.search_latest(r, end + plan::HORIZON_S, start - 2701, &|trip, day, i, _| {
        let dep = tt.at(trip, day, i).1;
        dep >= start && dep < end && tt.provenance[trip as usize].timing != 2 && service_on(tt, trip, day, query.date, w.index)
    }) {
        Ok(j) => j,
        Err(reason) => unknown!(reason),
    };
    let (night, morning) = match overnight_bounds(tt, next, query.zone) {
        Ok(bounds) => bounds,
        Err(reason) => unknown!(reason),
    };
    if let Err(reason) = search_evening(&env, r, &w, night, &mut last) {
        unknown!(reason);
    }
    let (through, gap_from) = match walk_overnight(&env, r, night, morning, &mut last) {
        Ok(res) => res,
        Err(reason) => unknown!(reason),
    };
    let mut inspected = 0usize;
    if !(last.is_some() && through) {
        // More trips can only add journeys, so throughNight stands. Otherwise
        // a journey that could change the answer leaves after the claimed
        // departure (or fills the overnight gap) and boards before next-day
        // noon, so it runs between `after` and `end` plus three hours.
        let after = match &last {
            Some(j) => (j.leave() + 1).min(gap_from.unwrap_or(i64::MAX)),
            None => start - 2700,
        };
        if let Err(reason) = check_dropped_trips(tt, &permitted, &from, &to) {
            unknown!(reason);
        }
        if let Some(reason) = check_headway_uncertainties(&env, &w, after, &mut inspected)? {
            unknown!(reason);
        }
    }
    if last.is_none()
        && let Err(reason) = check_outside_horizon(&env, &w, &mut inspected)
    {
        unknown!(reason);
    }
    value["searched"]["overnightFrom"] = json!(iso(tt.unix(night)));
    if last.is_some() && through {
        value["status"] = json!("throughNight");
    } else if let Some(j) = last {
        let leave = j.leave();
        let arrive = earliest_arrival(&env, r, &j);
        value["status"] = json!("lastDeparture");
        value["departure"] = json!(iso(tt.unix(leave)));
        value["arrival"] = json!(iso(tt.unix(arrive)));
    } else {
        value["status"] = json!("noService");
    }
    Ok(Answer { value, feeds })
}
