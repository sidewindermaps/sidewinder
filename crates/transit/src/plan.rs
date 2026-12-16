//! Trips for a rider: RAPTOR
//! forward for the earliest arrival, backward for the latest departure that
//! still makes it, again from just after it for the next; then the options
//! chosen and ranked. Station boards need no search.

use crate::bikes::{self, FeedRules};
use crate::raptor::{Journey, Leg, Query, Raptor};
use crate::tt::Timetable;
use chrono::{Offset, TimeZone};

/// At most this many rides in a trip.
pub const MAX_RIDES: usize = 6;
/// No trip longer than this, door to door.
pub const HORIZON_S: i64 = 3 * 3600;
/// How long a rider may wait at the start for the first ride; when nothing at
/// all runs that soon (late at night), the first service of the morning.
pub const WAIT_S: i64 = 2 * 3600;
pub const NIGHT_WAIT_S: i64 = 10 * 3600;
/// Options are looked for within this long after the time asked (before it, arriving by).
pub const WINDOW_S: i64 = 2 * 3600;
/// An option arriving this much after the best (leaving this much before it,
/// arriving by) needs fewer rides to be shown.
pub const LATE_S: i64 = 30 * 60;
/// What a change costs in the ranking, beyond its time.
pub const TRANSFER_S: i64 = 180;

pub struct Ask<'a> {
    pub access: &'a [(u32, u32)],
    pub egress: &'a [(u32, u32)],
    pub take_train: bool,
    pub take_bus: bool,
    /// The rider brings a bike on board.
    pub bike: bool,
    pub step_free: bool,
    /// Per feed, the ledger's bike rules.
    pub rules: &'a [FeedRules],
    /// Per time zone of the timetable, parsed.
    pub zones: &'a [chrono_tz::Tz],
    pub options: usize,
}

/// Whether a ride takes a bike: the trip's own word, else its line's, else the
/// agency's rules at the ride's local time. UNKNOWN when nothing says.
pub fn bikes_on(tt: &Timetable, rules: &[FeedRules], zones: &[chrono_tz::Tz], trip: u32, stop: u32, line: u32, t: i64) -> u8 {
    // The feed's no is final. Otherwise the agency's rules, by the ride's
    // day and time, come first: a feed's yes says the vehicle takes bikes,
    // not that the agency allows them in the rush (NS says yes on trains it
    // keeps bikes off in the peaks). Then the feed's yes, then the default.
    let tr = &tt.trips[trip as usize];
    if tr.bikes == bikes::NO {
        return bikes::NO;
    }
    let l = &tt.lines[line as usize];
    let Some(r) = rules.get(l.feed as usize) else { return tr.bikes };
    let agency = tt.str(l.agency_id);
    let ruled = if l.bikes == bikes::RULES {
        let tz = zones.get(tt.stops[stop as usize].tz as usize).copied().unwrap_or(chrono_tz::UTC);
        tz.timestamp_opt(tt.unix(t), 0)
            .single()
            .and_then(|d| r.rule_at(l.mode, agency, d.naive_local()))
    } else {
        r.rule_static(l.mode, agency)
    };
    match ruled {
        Some(v) if v != bikes::UNKNOWN => v,
        _ if tr.bikes == bikes::YES => bikes::YES,
        _ => r.default,
    }
}

fn route_ok(tt: &Timetable, ask: &Ask, r: u32) -> bool {
    match bikes::take_kind(tt.line_of(r).mode) {
        0 => ask.take_train,
        1 => ask.take_bus,
        2 | 3 => true,
        _ => false,
    }
}

fn query<'a>(
    ask: &'a Ask,
    time: i64,
    horizon: i64,
    rides: usize,
    route_ok: &'a dyn Fn(u32) -> bool,
    trip_ok: &'a dyn Fn(u32, i64, usize, usize) -> bool,
) -> Query<'a> {
    Query {
        access: ask.access,
        egress: ask.egress,
        time,
        rides,
        horizon,
        route_ok,
        trip_ok,
    }
}

/// RAPTOR rounds a journey used (seated continuations included).
fn rounds(j: &Journey) -> usize {
    j.legs.iter().filter(|l| matches!(l, Leg::Ride { .. })).count()
}

pub struct Found {
    pub journeys: Vec<Journey>,
    pub runs: usize,
}

/// Options leaving at `depart` or after (seconds after t0).
pub fn leave_at(r: &mut Raptor, tt: &Timetable, ask: &Ask, depart: i64) -> Found {
    leave_at_filtered(r, tt, ask, depart, |_| true)
}

/// As `leave_at`, considering only routes allowed by the caller. The unrestricted
/// entry point specializes away this predicate for internal clients.
pub fn leave_at_filtered<F: Fn(u32) -> bool>(r: &mut Raptor, tt: &Timetable, ask: &Ask, depart: i64, allowed: F) -> Found {
    let routes = |x: u32| allowed(x) && route_ok(tt, ask, x);
    let trips = |trip: u32, day: i64, i: usize, j: usize| trip_ok(tt, ask, trip, day, i, j);
    let mut out: Vec<Journey> = Vec::new();
    let mut runs = 0;
    let mut tau = depart;
    let mut wait = WAIT_S;
    for _ in 0..8 {
        if tau > depart + WINDOW_S.max(wait) {
            break;
        }
        let mut fwd = r.forward(tt, &query(ask, tau, tau + wait + HORIZON_S, MAX_RIDES, &routes, &trips));
        runs += 1;
        if fwd.is_empty() && out.is_empty() && wait < NIGHT_WAIT_S {
            wait = NIGHT_WAIT_S;
            fwd = r.forward(tt, &query(ask, tau, tau + wait + HORIZON_S, MAX_RIDES, &routes, &trips));
            runs += 1;
        }
        let Some(best) = fwd.last() else { break };
        let best_arrive = best.arrive();
        let mut latest_leave = tau;
        for j in &fwd {
            // The latest departure that still arrives as early, with no more rides.
            let bwd = r.backward(tt, &query(ask, j.arrive(), tau, rounds(j), &routes, &trips));
            runs += 1;
            let tight = bwd
                .into_iter()
                .filter(|b| b.arrive() <= j.arrive() && b.leave() >= tau)
                .max_by_key(|b| (b.leave(), -(b.rides() as i64)));
            let chosen = match tight {
                Some(b) if b.leave() >= j.leave() => b,
                _ => j.clone(),
            };
            if j.arrive() == best_arrive {
                latest_leave = latest_leave.max(chosen.leave());
            }
            out.push(chosen);
        }
        tau = latest_leave + 60;
        let good = out.iter().filter(|j| j.arrive() <= best_arrive + LATE_S).count();
        if good > ask.options {
            break;
        }
    }
    Found {
        journeys: choose_ranked(out, ask.options, false, &|j| ask.step_free && !known_step_free(tt, j)),
        runs,
    }
}

/// Options at the finish by `deadline` (seconds after t0).
pub fn arrive_by(r: &mut Raptor, tt: &Timetable, ask: &Ask, deadline: i64) -> Found {
    arrive_by_filtered(r, tt, ask, deadline, |_| true)
}

/// As `arrive_by`, considering only routes allowed by the caller. The unrestricted
/// entry point specializes away this predicate for internal clients.
pub fn arrive_by_filtered<F: Fn(u32) -> bool>(r: &mut Raptor, tt: &Timetable, ask: &Ask, deadline: i64, allowed: F) -> Found {
    let routes = |x: u32| allowed(x) && route_ok(tt, ask, x);
    let trips = |trip: u32, day: i64, i: usize, j: usize| trip_ok(tt, ask, trip, day, i, j);
    let mut out: Vec<Journey> = Vec::new();
    let mut runs = 0;
    let mut by = deadline;
    let mut wait = WAIT_S;
    for _ in 0..8 {
        if by < deadline - WINDOW_S.max(wait) {
            break;
        }
        let mut bwd = r.backward(tt, &query(ask, by, by - wait - HORIZON_S, MAX_RIDES, &routes, &trips));
        runs += 1;
        if bwd.is_empty() && out.is_empty() && wait < NIGHT_WAIT_S {
            wait = NIGHT_WAIT_S;
            bwd = r.backward(tt, &query(ask, by, by - wait - HORIZON_S, MAX_RIDES, &routes, &trips));
            runs += 1;
        }
        let Some(best) = bwd.last() else { break };
        let best_leave = best.leave();
        let mut earliest_arrive = by;
        for j in &bwd {
            // The earliest arrival leaving then, with no more rides.
            let fwd = r.forward(tt, &query(ask, j.leave(), by + 1, rounds(j), &routes, &trips));
            runs += 1;
            let tight = fwd
                .into_iter()
                .filter(|f| f.arrive() <= by && f.leave() >= j.leave())
                .min_by_key(|f| (f.arrive(), f.rides()));
            let chosen = match tight {
                Some(f) if f.arrive() <= j.arrive() => f,
                _ => j.clone(),
            };
            if j.leave() == best_leave {
                earliest_arrive = earliest_arrive.min(chosen.arrive());
            }
            out.push(chosen);
        }
        by = earliest_arrive - 60;
        let good = out.iter().filter(|j| j.leave() >= best_leave - LATE_S).count();
        if good > ask.options {
            break;
        }
    }
    Found {
        journeys: choose_ranked(out, ask.options, true, &|j| ask.step_free && !known_step_free(tt, j)),
        runs,
    }
}

fn trip_ok(tt: &Timetable, ask: &Ask, trip: u32, day: i64, i: usize, j: usize) -> bool {
    if !ask.bike && !ask.step_free {
        return true;
    }
    let route = tt.routes.partition_point(|r| r.trips_at + r.n_trips <= trip) as u32;
    let stops = tt.route_stops(route);
    if ask.step_free && tt.step_free(trip, stops[i], stops[j]) == "no" {
        return false;
    }
    if !ask.bike {
        return true;
    }
    let stop = stops[i];
    let line = tt.routes[route as usize].line;
    let start = tt.at(trip, day, i).1;
    let end = tt.at(trip, day, j).0.max(start);
    let allowed = |t| bikes_on(tt, ask.rules, ask.zones, trip, stop, line, t) != bikes::NO;
    if !allowed(start) {
        return false;
    }
    let l = &tt.lines[line as usize];
    if l.bikes != bikes::RULES || start == end {
        return true;
    }
    let Some(rules) = ask.rules.get(l.feed as usize) else { return true };
    let tz = ask.zones.get(tt.stops[stop as usize].tz as usize).copied().unwrap_or(chrono_tz::UTC);
    let (Some(a), Some(b)) = (tz.timestamp_opt(tt.unix(start), 0).single(), tz.timestamp_opt(tt.unix(end), 0).single()) else {
        return false;
    };
    // At a clock change use UTC minutes, so both occurrences of an hour
    // and a rule starting in a skipped hour are handled correctly.
    if a.offset().fix() != b.offset().fix() {
        return ((start.div_euclid(60) + 1) * 60..=end).step_by(60).all(allowed);
    }
    // Otherwise only local rule boundaries can change the answer. Include
    // midnight for day/month rules, and preserve first-rule precedence.
    let mut date = a.date_naive();
    while date <= b.date_naive() {
        for minute in std::iter::once(0).chain(
            rules
                .rules
                .iter()
                .filter(|r| r.covers(l.mode, tt.str(l.agency_id)))
                .flat_map(|r| r.boundaries()),
        ) {
            let local = date.and_hms_opt(0, 0, 0).expect("valid midnight") + chrono::Duration::minutes(i64::from(minute));
            if let Some(t) = tz.from_local_datetime(&local).single() {
                let t = t.timestamp() - tt.t0;
                if start < t && t <= end && !allowed(t) {
                    return false;
                }
            }
        }
        let Some(next) = date.succ_opt() else { return false };
        date = next;
    }
    true
}

/// Walking, waiting aside, beyond the first ten minutes: what the ranking
/// weighs on top of the time door to door.
fn walking(j: &Journey) -> i64 {
    j.legs
        .iter()
        .map(|l| match l {
            Leg::Access { secs, .. } | Leg::Egress { secs, .. } | Leg::Walk { secs, .. } => i64::from(*secs),
            _ => 0,
        })
        .sum()
}

pub fn cost(j: &Journey) -> i64 {
    let transfers = j.rides().saturating_sub(1) as i64;
    (j.arrive() - j.leave()) + TRANSFER_S * transfers + (walking(j) - 600).max(0) / 2
}

/// Up to `n` options from the candidates: none another beats on leaving,
/// arriving and rides; none arriving much later than the best (leaving much
/// earlier, arriving by) without fewer rides; one per leave and arrive time
/// (to the minute); the best always, the rest by cost. Soonest arrival first
/// (latest departure first, arriving by).
pub fn known_step_free(tt: &Timetable, j: &Journey) -> bool {
    j.legs.iter().all(|l| match *l {
        Leg::Ride {
            route, trip, board, alight, ..
        } => {
            let stops = tt.route_stops(route);
            tt.step_free(trip, stops[board as usize], stops[alight as usize]) == "yes"
        }
        _ => true,
    })
}

pub fn choose(all: Vec<Journey>, n: usize, arriving_by: bool) -> Vec<Journey> {
    choose_ranked(all, n, arriving_by, &|_| false)
}

fn choose_ranked(mut all: Vec<Journey>, n: usize, arriving_by: bool, unknown: &dyn Fn(&Journey) -> bool) -> Vec<Journey> {
    all.retain(|j| j.arrive() - j.leave() <= HORIZON_S);
    all.sort_by_key(|j| (j.leave() / 60, j.arrive() / 60, unknown(j), j.rides(), cost(j)));
    all.dedup_by_key(|j| (j.leave() / 60, j.arrive() / 60));
    let key: Vec<(i64, i64, usize)> = all.iter().map(|j| (j.leave(), j.arrive(), j.rides())).collect();
    let mut kept: Vec<Journey> = all
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            let (l, a, r) = key[*i];
            !key.iter()
                .enumerate()
                .any(|(o, &(ol, oa, or))| o != *i && ol >= l && oa <= a && or <= r && (ol, oa, or) != (l, a, r))
        })
        .map(|(_, j)| j)
        .collect();
    let Some(first) = kept.first() else {
        return kept;
    };
    let key_of = |j: &Journey| if arriving_by { j.leave() } else { j.arrive() };
    let mut best = key_of(first);
    let mut best_rides = first.rides();
    for j in &kept[1..] {
        let k = key_of(j);
        let better = if arriving_by { k > best } else { k < best };
        if better {
            best = k;
            best_rides = j.rides();
        } else if k == best {
            best_rides = best_rides.min(j.rides());
        }
    }
    kept.retain(|j| {
        let late = if arriving_by { best - j.leave() } else { j.arrive() - best };
        late <= LATE_S || j.rides() < best_rides
    });
    // The best first, then by cost.
    kept.sort_by_key(|j| {
        let is_best = if arriving_by { j.leave() == best } else { j.arrive() == best };
        (!is_best, cost(j))
    });
    if kept.iter().any(unknown) {
        kept.sort_by_key(|j| (j.arrive() / 60, unknown(j), cost(j)));
    }
    kept.truncate(n);
    if arriving_by {
        kept.sort_by_key(|j| (-j.leave(), j.arrive()));
    } else if kept.iter().any(unknown) {
        kept.sort_by_key(|j| (j.arrive() / 60, unknown(j), j.arrive(), -j.leave()));
    } else {
        kept.sort_by_key(|j| (j.arrive(), -j.leave()));
    }
    kept
}

/// Unix seconds of an ISO 8601 time with an offset, seconds optional
/// (a client sends "2026-11-02T08:13-06:00" too).
pub fn parse_iso(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp());
    }
    if s.len() >= 16 && s.is_char_boundary(16) && s.as_bytes().get(16).is_none_or(|&c| c != b':') {
        let (a, b) = s.split_at(16);
        return chrono::DateTime::parse_from_rfc3339(&format!("{a}:00{b}")).ok().map(|t| t.timestamp());
    }
    None
}

/// A time as the stop's own local time with its offset, as HERE gives them:
/// to the second, or to the minute.
pub fn local_iso(unix: i64, tz: chrono_tz::Tz, seconds: bool) -> String {
    match tz.timestamp_opt(unix, 0).single() {
        Some(t) if seconds => t.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        Some(t) => t.format("%Y-%m-%dT%H:%M%:z").to_string(),
        None => String::new(),
    }
}

/// One line and direction at a station, with its next departures.
pub struct BoardLine {
    pub line: u32,
    pub headsign: u32,
    pub departures: Vec<i64>,
}

/// The next departures from these stops at or after `t`, one entry per line
/// and headsign, `per_line` departures each.
pub fn board(tt: &Timetable, stops: &[u32], t: i64, per_line: usize) -> Vec<BoardLine> {
    board_filtered(tt, stops, t, per_line, |_| true)
}

/// Station boards look at most this far ahead (24 hours), regardless of UTC midnight.
pub const BOARD_HORIZON_S: i64 = 24 * 3600;

/// A board with vehicles from disallowed routes omitted before departures are scanned.
pub fn board_filtered<F: Fn(u32) -> bool>(tt: &Timetable, stops: &[u32], t: i64, per_line: usize, allowed: F) -> Vec<BoardLine> {
    let mut lines: Vec<BoardLine> = Vec::new();
    let deadline = t + BOARD_HORIZON_S;
    for &s in stops {
        for &[r, pos] in tt.stop_routes(s) {
            if !allowed(r) {
                continue;
            }
            let route = &tt.routes[r as usize];
            let at = (route.stops_at + pos) as usize;
            if pos + 1 >= route.n_stops || tt.route_flags[at] & crate::tt::BOARD == 0 {
                continue;
            }
            let mut from = t;
            for _ in 0..per_line * 2 {
                let Some((trip, _, dep)) = tt.earliest(r, pos as usize, from, |_, _, _| true) else {
                    break;
                };
                if dep > deadline {
                    break;
                }
                let headsign = tt.trips[trip as usize].headsign;
                match lines.iter_mut().find(|l| l.line == route.line && l.headsign == headsign) {
                    Some(l) => {
                        if !l.departures.contains(&dep) {
                            l.departures.push(dep);
                        }
                    }
                    None => lines.push(BoardLine {
                        line: route.line,
                        headsign,
                        departures: vec![dep],
                    }),
                }
                from = dep + 1;
            }
        }
    }
    for l in &mut lines {
        l.departures.sort_unstable();
        l.departures.truncate(per_line);
    }
    lines
}

#[cfg(test)]
mod accessibility_tests {
    use super::*;
    #[test]
    fn known_accessibility_wins_equal_minute_before_deduplication() {
        let make = |trip, arr| Journey {
            legs: vec![Leg::Ride {
                route: 0,
                trip,
                day: 0,
                board: 0,
                alight: 1,
                dep: 120,
                arr,
                seated: false,
            }],
        };
        let unknown = |j: &Journey| matches!(j.legs[0], Leg::Ride { trip: 0, .. });
        let kept = choose_ranked(vec![make(0, 600), make(1, 620)], 1, false, &unknown);
        assert!(!unknown(&kept[0]));
        assert!(choose(Vec::new(), 3, false).is_empty());
        assert!(choose(Vec::new(), 3, true).is_empty());
    }

    #[test]
    fn board_crosses_utc_midnight_and_caps_at_24_hours() {
        use crate::tt::{ALIGHT, BOARD, FORMAT, LineRec, NONE, RouteRec, StopRec, Tables, TripRec};
        let t = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [{"id": "commuter"}],
            }),
            stops: vec![StopRec::default(), StopRec::default()],
            lines: vec![LineRec::default()],
            routes: vec![RouteRec {
                stops_at: 0,
                n_stops: 2,
                trips_at: 0,
                n_trips: 1,
                line: 0,
                days: 0,
                shape: NONE,
            }],
            route_stop: vec![0, 1],
            route_flags: vec![BOARD, ALIGHT],
            route_maxdep: vec![0, 600],
            route_minarr: vec![0, 600],
            stop_routes_at: vec![0, 1, 1],
            stop_routes: vec![[0, 0]],
            trips: vec![TripRec {
                first_dep: 1680, // 00:28 UTC
                profile: 0,
                days: 0,
                next: NONE,
                ..Default::default()
            }],
            profiles: vec![0, 0, 600, 600],
            day_sets: vec![[1 << 2, 0]], // runs on day 2 only
            ..Default::default()
        };
        let tt = t.view();
        // Day 1 at 23:30 UTC: 58 minutes before day 2 00:28 UTC -> visible on the board.
        let near = board(&tt, &[0], 86_400 + 23 * 3600 + 30 * 60, 2);
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].departures, vec![2 * 86_400 + 1680]);
        // Day 1 at 00:01 UTC: 24h 27m before day 2 00:28 UTC -> beyond 24h board horizon.
        let far = board(&tt, &[0], 86_400 + 60, 2);
        assert!(far.is_empty());
    }
}
