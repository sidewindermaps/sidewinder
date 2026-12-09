//! RAPTOR (Delling, Pajor and Werneck): a round per ride, so each round's best
//! is the best for that many rides. Forward from many stops with their own
//! times to many stops; backward, the mirror, for the latest departure that
//! still arrives in time. State is touched sparsely and reset by a list of
//! what was touched, so a search costs what it explores, not the timetable's
//! size. Feeds' trip-to-trip rules and blocks (staying on board) are honoured
//! at each boarding; change times at the same stop come from the timetable.

use crate::tt::{NONE, Timetable};

const LATE: i64 = i64::MAX;
const EARLY: i64 = i64::MIN;

/// Trip flags, set at build time.
pub const RULES_FROM: u16 = 1;
pub const RULES_INTO: u16 = 2;
pub const CONTINUED_FROM: u16 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Parent {
    None,
    /// Reached from the start (forward) or the finish (backward).
    End(u32),
    Ride {
        route: u32,
        trip: u32,
        day: i32,
        board: u16,
        alight: u16,
    },
    /// Forward: walked here from `other`. Backward: walk on to `other`.
    Walk {
        other: u32,
        secs: u32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Leg {
    Access {
        stop: u32,
        secs: u32,
    },
    Ride {
        route: u32,
        trip: u32,
        day: i32,
        board: u16,
        alight: u16,
        dep: i64,
        arr: i64,
        /// Stays on from the ride before (a block, or the feed's rule).
        seated: bool,
    },
    Walk {
        from: u32,
        to: u32,
        secs: u32,
    },
    Egress {
        stop: u32,
        secs: u32,
    },
}

#[derive(Clone, Debug)]
pub struct Journey {
    pub legs: Vec<Leg>,
}

impl Journey {
    pub fn rides(&self) -> usize {
        self.legs.iter().filter(|l| matches!(l, Leg::Ride { seated: false, .. })).count()
    }

    /// When the rider leaves the start: the first ride's departure less the
    /// way to it (seconds after t0).
    pub fn leave(&self) -> i64 {
        let mut before = 0i64;
        for l in &self.legs {
            match l {
                Leg::Access { secs, .. } | Leg::Walk { secs, .. } => before += i64::from(*secs),
                Leg::Ride { dep, .. } => return dep - before,
                Leg::Egress { .. } => {}
            }
        }
        0
    }

    /// When the rider gets to the finish.
    pub fn arrive(&self) -> i64 {
        let mut after = 0i64;
        for l in self.legs.iter().rev() {
            match l {
                Leg::Egress { secs, .. } | Leg::Walk { secs, .. } => after += i64::from(*secs),
                Leg::Ride { arr, .. } => return arr + after,
                Leg::Access { .. } => {}
            }
        }
        0
    }
}

pub struct Query<'a> {
    /// Stops the rider can get to, with the seconds it takes (getting on included).
    pub access: &'a [(u32, u32)],
    /// Stops the rider can finish from, with the seconds to the finish.
    pub egress: &'a [(u32, u32)],
    /// Forward: leaving the start then. Backward: at the finish by then.
    pub time: i64,
    /// At most this many rides.
    pub rides: usize,
    /// Nothing arriving after (forward), or leaving before (backward), this.
    pub horizon: i64,
    pub route_ok: &'a dyn Fn(u32) -> bool,
    /// Whether this trip on this day may be ridden from board to alight
    /// (route stop positions), including the whole interval: bikes.
    pub trip_ok: &'a dyn Fn(u32, i64, usize, usize) -> bool,
}

pub struct State {
    rounds: usize,
    n: usize,
    label: Vec<i64>,
    parent: Vec<Parent>,
    best: Vec<i64>,
    /// Each round's ride to each stop (`ride`), as `label` is laid out: the
    /// stop's place in `rides`, or NONE. A walk on in the same round can
    /// overwrite `label` and `parent`, so a round's ride is kept apart from
    /// them; reset with them by `touched`.
    ride_at: Vec<u32>,
    /// The ride arrivals (forward; departures backward) a search has found,
    /// with their parents, in the order found.
    rides: Vec<(i64, Parent)>,
    /// Seconds from each stop to the far end (forward: egress; backward:
    /// access), the least where the query names a stop twice; set and
    /// cleared by each search.
    end_secs: Vec<Option<u32>>,
    touched: Vec<u32>,
    is_touched: Vec<bool>,
    marked: Vec<bool>,
    route_at: Vec<u32>,
    queued: Vec<u32>,
    empty: i64,
    pub scanned_routes: usize,
}

pub struct Raptor {
    state: State,
    other: State,
}

impl std::ops::Deref for Raptor {
    type Target = State;
    fn deref(&self) -> &State {
        &self.state
    }
}
impl std::ops::DerefMut for Raptor {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

impl State {
    fn new(tt: &Timetable, rounds: usize, empty: i64) -> State {
        let n = tt.stops.len();
        State {
            rounds,
            n,
            label: vec![empty; n * (rounds + 1)],
            parent: vec![Parent::None; n * (rounds + 1)],
            best: vec![empty; n],
            ride_at: vec![NONE; n * (rounds + 1)],
            rides: Vec::new(),
            end_secs: vec![None; n],
            touched: Vec::new(),
            is_touched: vec![false; n],
            marked: vec![false; n],
            route_at: vec![NONE; tt.routes.len()],
            queued: Vec::new(),
            empty,
            scanned_routes: 0,
        }
    }
}
impl Raptor {
    pub fn new(tt: &Timetable, rounds: usize) -> Self {
        Self {
            state: State::new(tt, rounds, LATE),
            other: State::new(tt, rounds, EARLY),
        }
    }
    pub fn bytes(&self) -> usize {
        [&self.state, &self.other]
            .iter()
            .map(|s| {
                s.label.len() * 8
                    + s.parent.len() * std::mem::size_of::<Parent>()
                    + s.ride_at.len() * 4
                    + s.rides.capacity() * std::mem::size_of::<(i64, Parent)>()
                    + s.n * 18
            })
            .sum()
    }
    fn prepare(&mut self, empty: i64) {
        if self.empty != empty {
            std::mem::swap(&mut self.state, &mut self.other);
        }
        let state = &mut self.state;
        state.rides.clear();
        for s in state.touched.drain(..) {
            let s = s as usize;
            for k in 0..=state.rounds {
                state.label[k * state.n + s] = empty;
                state.parent[k * state.n + s] = Parent::None;
                state.ride_at[k * state.n + s] = NONE;
            }
            state.best[s] = empty;
            state.is_touched[s] = false;
            state.marked[s] = false;
        }
    }

    pub fn forward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.prepare(LATE);
        self.state.forward(tt, q)
    }
    pub fn backward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.prepare(EARLY);
        self.state.backward(tt, q)
    }
    /// Backward search with a separate predicate on the first boarded ride
    /// `(trip, day, board_stop_index, access_seconds)`.
    /// Later rides remain unrestricted by it (including next-service-day transfers).
    pub fn backward_first(&mut self, tt: &Timetable, q: &Query, first: &dyn Fn(u32, i64, usize, u32) -> bool) -> Vec<Journey> {
        self.prepare(EARLY);
        self.state.backward_select(tt, q, Some(first))
    }
}
impl State {
    fn touch(&mut self, s: usize) {
        if !self.is_touched[s] {
            self.is_touched[s] = true;
            self.touched.push(s as u32);
        }
    }

    /// Round `k`'s ride to stop `p`, if a ride reached it that round.
    fn ride(&self, k: usize, p: u32) -> Option<(i64, Parent)> {
        let i = self.ride_at[k * self.n + p as usize];
        (i != NONE).then(|| self.rides[i as usize])
    }

    /// Round `k`'s ride to stop `p`, replacing any before it; the one it
    /// replaced. A stop given a ride must be touched or its ride taken back
    /// (`unset_ride`) before the next search.
    fn set_ride(&mut self, k: usize, p: u32, ride: (i64, Parent)) -> Option<(i64, Parent)> {
        let at = &mut self.ride_at[k * self.n + p as usize];
        if *at == NONE {
            *at = self.rides.len() as u32;
            self.rides.push(ride);
            None
        } else {
            Some(std::mem::replace(&mut self.rides[*at as usize], ride))
        }
    }

    fn unset_ride(&mut self, k: usize, p: u32) {
        self.ride_at[k * self.n + p as usize] = NONE;
    }

    /// The query's far ends (`end_secs`), the least seconds for each stop.
    fn set_ends(&mut self, ends: &[(u32, u32)]) {
        for &(s, secs) in ends {
            let e = &mut self.end_secs[s as usize];
            *e = Some(e.map_or(secs, |e| e.min(secs)));
        }
    }

    fn clear_ends(&mut self, ends: &[(u32, u32)]) {
        for &(s, _) in ends {
            self.end_secs[s as usize] = None;
        }
    }

    /// The time to change at a stop after arriving there by `p`: the stop's
    /// own after a ride, nothing after a walk or from the start.
    fn change(tt: &Timetable, p: Parent, stop: usize) -> i64 {
        match p {
            Parent::Ride { .. } => i64::from(tt.stop_change[stop]),
            _ => 0,
        }
    }

    fn forward_change(tt: &Timetable, how: Parent, p: u32, c: u32, i: usize, arrived: i64, dep: i64) -> bool {
        if let Parent::Ride { trip, .. } = how {
            let rule = tt.trip_rule_at(tt.trips[trip as usize].gtfs, tt.trips[c as usize].gtfs, p, p);
            match rule.map(|r| (r.kind, r.min)) {
                Some((1 | 4, _)) => return true,
                Some((2, min)) => return dep >= arrived + i64::from(min),
                Some((3, _)) => return false,
                _ => {}
            }
            if rule.is_none_or(|r| r.kind != 5) && tt.trips[trip as usize].next == c && i == 0 {
                return true;
            }
        }
        dep >= arrived + Self::change(tt, how, p as usize)
    }
    #[allow(clippy::too_many_arguments)]
    fn backward_change(tt: &Timetable, how: Parent, p: u32, c: u32, i: usize, end: usize, leaving: i64, arr: i64) -> bool {
        if let Parent::Ride { trip, .. } = how {
            let rule = tt.trip_rule_at(tt.trips[c as usize].gtfs, tt.trips[trip as usize].gtfs, p, p);
            match rule.map(|r| (r.kind, r.min)) {
                Some((1 | 4, _)) => return true,
                Some((2, min)) => return arr <= leaving - i64::from(min),
                Some((3, _)) => return false,
                _ => {}
            }
            if rule.is_none_or(|r| r.kind != 5) && tt.trips[c as usize].next == trip && i + 1 == end {
                return true;
            }
        }
        arr <= leaving - Self::change(tt, how, p as usize)
    }

    /// Forward: the best journey for each number of rides, fewest first; each
    /// arrives earlier than the one before.
    pub fn forward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        let n = self.n;
        let rounds = q.rides.min(self.rounds);
        let mut target = q.horizon;
        let mut found: Vec<(usize, u32)> = Vec::new();
        let mut marked: Vec<u32> = Vec::new();
        for &(s, secs) in q.access {
            let s = s as usize;
            let t = q.time + i64::from(secs);
            if t < self.label[s] && t < target {
                self.touch(s);
                self.label[s] = t;
                self.best[s] = t;
                self.parent[s] = Parent::End(secs);
                if !self.marked[s] {
                    self.marked[s] = true;
                    marked.push(s as u32);
                }
            }
        }
        self.set_ends(q.egress);
        for k in 1..=rounds {
            for &s in &marked {
                self.marked[s as usize] = false;
                for &[r, pos] in tt.stop_routes(s) {
                    if !(q.route_ok)(r) {
                        continue;
                    }
                    let f = &mut self.route_at[r as usize];
                    if *f == NONE {
                        self.queued.push(r);
                    }
                    *f = (*f).min(pos);
                }
            }
            marked.clear();
            let (prev, cur) = ((k - 1) * n, k * n);
            let queued = std::mem::take(&mut self.queued);
            let mut improved: Vec<u32> = Vec::new();
            for &r in &queued {
                let from = self.route_at[r as usize] as usize;
                self.route_at[r as usize] = NONE;
                self.scanned_routes += 1;
                let route = &tt.routes[r as usize];
                let mut on: Option<(u32, i64, usize, bool)> = None; // trip, day, boarded at, seated
                for i in from..route.n_stops as usize {
                    let at = route.stops_at as usize + i;
                    let p = tt.route_stop[at] as usize;
                    let flags = tt.route_flags[at];
                    if let Some((trip, day, b, seated)) = on
                        && flags & crate::tt::ALIGHT != 0
                    {
                        let board_stop = tt.route_stops(r)[b];
                        let candidate = if (q.trip_ok)(trip, day, b, i) {
                            Some((trip, day, 0))
                        } else {
                            tt.earliest(r, b, tt.at(trip, day, b).1, |c, d, dep| {
                                (q.trip_ok)(c, d, b, i)
                                    && Self::forward_change(
                                        tt,
                                        self.parent[prev + board_stop as usize],
                                        board_stop,
                                        c,
                                        b,
                                        self.label[prev + board_stop as usize],
                                        dep,
                                    )
                            })
                        };
                        if let Some((trip, day, _)) = candidate {
                            let a = tt.at(trip, day, i).0;
                            if a < self.best[p].min(target) {
                                self.touch(p);
                                self.label[cur + p] = a;
                                self.best[p] = a;
                                self.parent[cur + p] = Parent::Ride {
                                    route: r,
                                    trip,
                                    day: day as i32,
                                    board: b as u16,
                                    alight: i as u16,
                                };
                                let _ = seated;
                                self.set_ride(k, p as u32, (a, self.parent[cur + p]));
                                improved.push(p as u32);
                            }
                        }
                    }
                    if flags & crate::tt::BOARD == 0 || self.label[prev + p] == LATE {
                        continue;
                    }
                    let arrived = self.label[prev + p];
                    let how = self.parent[prev + p];
                    let current = on.map(|(trip, day, _, _)| tt.at(trip, day, i).1);
                    if current.is_some_and(|d| arrived >= d) {
                        continue;
                    }
                    let next = tt
                        .earliest(r, i, arrived, |c, day, dep| {
                            Self::forward_change(tt, how, p as u32, c, i, arrived, dep) && (q.trip_ok)(c, day, i, i)
                        })
                        .map(|(c, d, dep)| (c, d, dep, false));
                    if let Some((trip, day, dep, seated)) = next
                        && current.is_none_or(|d| dep < d)
                    {
                        on = Some((trip, day, i, seated));
                    }
                }
            }
            self.queued = queued;
            self.queued.clear();
            // Walking on from stops a ride reached.
            let mut walked: Vec<u32> = Vec::new();
            for &p in &improved {
                let p = p as usize;
                // Only from a ride's arrival: walks don't chain.
                let Some((a, _)) = self.ride(k, p as u32) else { continue };
                for &[o, secs] in tt.foot_out(p as u32) {
                    let o = o as usize;
                    let t = a + i64::from(secs);
                    if t < self.best[o].min(target) {
                        self.touch(o);
                        self.label[cur + o] = t;
                        self.best[o] = t;
                        self.parent[cur + o] = Parent::Walk { other: p as u32, secs };
                        walked.push(o as u32);
                    }
                }
            }
            for &p in improved.iter().chain(&walked) {
                if !self.marked[p as usize] {
                    self.marked[p as usize] = true;
                    marked.push(p);
                }
            }
            let mut round_best: Option<(i64, u32)> = None;
            for &p in &marked {
                // The finish from a stop a ride reached: the tree into the
                // finish already times the way from every stop near it, so a
                // walk on to another stop first would only stretch the way
                // past its limit.
                let Some((ride_time, _)) = self.ride(k, p) else { continue };
                if let Some(secs) = self.end_secs[p as usize] {
                    let t = ride_time + i64::from(secs);
                    if t < target && round_best.is_none_or(|b| t < b.0) {
                        round_best = Some((t, p));
                    }
                }
            }
            if let Some((t, p)) = round_best {
                target = t;
                found.push((k, p));
            }
            if marked.is_empty() {
                break;
            }
        }
        for &s in &marked {
            self.marked[s as usize] = false;
        }
        let journeys: Vec<Journey> = found
            .into_iter()
            .filter_map(|(k, p)| self.journey_forward(tt, k, p, self.end_secs[p as usize].expect("an egress stop")))
            .collect();
        self.clear_ends(q.egress);
        journeys
    }

    fn journey_forward(&self, tt: &Timetable, mut k: usize, mut p: u32, egress: u32) -> Option<Journey> {
        let n = self.n;
        let mut legs = vec![Leg::Egress { stop: p, secs: egress }];
        let mut guard = 0;
        let mut ride = true;
        loop {
            guard += 1;
            if guard > 64 {
                return None;
            }
            let parent = if ride { self.ride(k, p)?.1 } else { self.parent[k * n + p as usize] };
            ride = false;
            match parent {
                Parent::Ride {
                    route,
                    trip,
                    day,
                    board,
                    alight,
                } => {
                    let dep = tt.at(trip, i64::from(day), board as usize).1;
                    let arr = tt.at(trip, i64::from(day), alight as usize).0;
                    legs.push(Leg::Ride {
                        route,
                        trip,
                        day,
                        board,
                        alight,
                        dep,
                        arr,
                        seated: false,
                    });
                    p = tt.route_stops(route)[board as usize];
                    k -= 1;
                }
                Parent::Walk { other, secs } => {
                    legs.push(Leg::Walk { from: other, to: p, secs });
                    p = other;
                    ride = true;
                }
                Parent::End(secs) => {
                    legs.push(Leg::Access { stop: p, secs });
                    break;
                }
                Parent::None => return None,
            }
        }
        legs.reverse();
        mark_seated(tt, &mut legs);
        Some(Journey { legs })
    }

    /// Backward: for each number of rides, fewest first, the latest the rider
    /// can leave and still be at the finish by `q.time`; each leaves later
    /// than the one before.
    pub fn backward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.backward_select(tt, q, None)
    }

    fn backward_select(&mut self, tt: &Timetable, q: &Query, first: Option<&dyn Fn(u32, i64, usize, u32) -> bool>) -> Vec<Journey> {
        let mut selected = Vec::new();
        let n = self.n;
        let rounds = q.rides.min(self.rounds);
        let mut target = q.horizon;
        let mut found: Vec<(usize, u32)> = Vec::new();
        let mut marked: Vec<u32> = Vec::new();
        for &(s, secs) in q.egress {
            let s = s as usize;
            let t = q.time - i64::from(secs);
            if t > self.label[s] && t > target {
                self.touch(s);
                self.label[s] = t;
                self.best[s] = t;
                self.parent[s] = Parent::End(secs);
                if !self.marked[s] {
                    self.marked[s] = true;
                    marked.push(s as u32);
                }
            }
        }
        self.set_ends(q.access);
        for k in 1..=rounds {
            for &s in &marked {
                self.marked[s as usize] = false;
                for &[r, pos] in tt.stop_routes(s) {
                    if !(q.route_ok)(r) {
                        continue;
                    }
                    let f = &mut self.route_at[r as usize];
                    if *f == NONE {
                        self.queued.push(r);
                        *f = pos;
                    } else {
                        *f = (*f).max(pos);
                    }
                }
            }
            marked.clear();
            let (prev, cur) = ((k - 1) * n, k * n);
            let queued = std::mem::take(&mut self.queued);
            let mut improved: Vec<u32> = Vec::new();
            let mut first_best: Option<(i64, u32, Parent)> = None;
            for &r in &queued {
                let to = self.route_at[r as usize] as usize;
                self.route_at[r as usize] = NONE;
                self.scanned_routes += 1;
                let route = &tt.routes[r as usize];
                let mut on: Option<(u32, i64, usize)> = None; // trip, day, alighting at
                for i in (0..=to).rev() {
                    let at = route.stops_at as usize + i;
                    let p = tt.route_stop[at] as usize;
                    let flags = tt.route_flags[at];
                    if let Some((trip, day, a)) = on
                        && flags & crate::tt::BOARD != 0
                    {
                        let alight_stop = tt.route_stops(r)[a];
                        if let Some(first) = first
                            && let Some(secs) = self.end_secs[p]
                        {
                            let deadline = self.label[prev + alight_stop as usize];
                            let chosen = tt.latest(r, a, deadline, |c, d, arr| {
                                first(c, d, i, secs)
                                    && (q.trip_ok)(c, d, i, a)
                                    && Self::backward_change(
                                        tt,
                                        self.parent[prev + alight_stop as usize],
                                        alight_stop,
                                        c,
                                        a,
                                        route.n_stops as usize,
                                        deadline,
                                        arr,
                                    )
                            });
                            if let Some((c, d, _)) = chosen {
                                let leaving = tt.at(c, d, i).1 - i64::from(secs);
                                if leaving > target && first_best.is_none_or(|b| leaving > b.0) {
                                    first_best = Some((
                                        leaving,
                                        p as u32,
                                        Parent::Ride {
                                            route: r,
                                            trip: c,
                                            day: d as i32,
                                            board: i as u16,
                                            alight: a as u16,
                                        },
                                    ));
                                }
                            }
                        }
                        let candidate = if (q.trip_ok)(trip, day, i, a) {
                            Some((trip, day, 0))
                        } else {
                            tt.latest(r, a, tt.at(trip, day, a).0, |c, d, arr| {
                                (q.trip_ok)(c, d, i, a)
                                    && Self::backward_change(
                                        tt,
                                        self.parent[prev + alight_stop as usize],
                                        alight_stop,
                                        c,
                                        a,
                                        route.n_stops as usize,
                                        self.label[prev + alight_stop as usize],
                                        arr,
                                    )
                            })
                        };
                        if let Some((trip, day, _)) = candidate {
                            let d = tt.at(trip, day, i).1;
                            if d > self.best[p].max(target) {
                                self.touch(p);
                                self.label[cur + p] = d;
                                self.best[p] = d;
                                self.parent[cur + p] = Parent::Ride {
                                    route: r,
                                    trip,
                                    day: day as i32,
                                    board: i as u16,
                                    alight: a as u16,
                                };
                                self.set_ride(k, p as u32, (d, self.parent[cur + p]));
                                improved.push(p as u32);
                            }
                        }
                    }
                    if flags & crate::tt::ALIGHT == 0 || self.label[prev + p] == EARLY {
                        continue;
                    }
                    let leaving = self.label[prev + p];
                    let how = self.parent[prev + p];
                    let current = on.map(|(trip, day, _)| tt.at(trip, day, i).0);
                    if current.is_some_and(|a| leaving <= a) {
                        continue;
                    }
                    let next = tt.latest(r, i, leaving, |c, day, arr| {
                        Self::backward_change(tt, how, p as u32, c, i, route.n_stops as usize, leaving, arr) && (q.trip_ok)(c, day, i, i)
                    });
                    if let Some((trip, day, arr)) = next
                        && current.is_none_or(|a| arr > a)
                    {
                        on = Some((trip, day, i));
                    }
                }
            }
            self.queued = queued;
            self.queued.clear();
            let mut walked: Vec<u32> = Vec::new();
            for &p in &improved {
                let p = p as usize;
                let Some((d, _)) = self.ride(k, p as u32) else { continue };
                for &[o, secs] in tt.foot_in(p as u32) {
                    let o = o as usize;
                    let t = d - i64::from(secs);
                    if t > self.best[o].max(target) {
                        self.touch(o);
                        self.label[cur + o] = t;
                        self.best[o] = t;
                        self.parent[cur + o] = Parent::Walk { other: p as u32, secs };
                        walked.push(o as u32);
                    }
                }
            }
            for &p in improved.iter().chain(&walked) {
                if !self.marked[p as usize] {
                    self.marked[p as usize] = true;
                    marked.push(p);
                }
            }
            if let Some((leaving, p, parent)) = first_best {
                let secs = self.end_secs[p as usize].expect("an access stop");
                // The first ride stands in for the round's own ride to `p`
                // only while its journey is read back.
                let old = self.set_ride(k, p, (leaving + i64::from(secs), parent));
                if let Some(j) = self.journey_backward(tt, k, p, secs) {
                    target = leaving;
                    selected.push(j);
                }
                match old {
                    Some(old) => {
                        self.set_ride(k, p, old);
                    }
                    None => self.unset_ride(k, p),
                }
            }
            let mut round_best: Option<(i64, u32)> = None;
            for &p in &marked {
                let Some((ride_time, _)) = self.ride(k, p) else { continue };
                if first.is_none()
                    && let Some(secs) = self.end_secs[p as usize]
                {
                    let t = ride_time - i64::from(secs);
                    if t > target && round_best.is_none_or(|b| t > b.0) {
                        round_best = Some((t, p));
                    }
                }
            }
            if let Some((t, p)) = round_best {
                target = t;
                found.push((k, p));
            }
            if marked.is_empty() {
                break;
            }
        }
        for &s in &marked {
            self.marked[s as usize] = false;
        }
        let journeys: Vec<Journey> = if first.is_some() {
            selected
        } else {
            found
                .into_iter()
                .filter_map(|(k, p)| self.journey_backward(tt, k, p, self.end_secs[p as usize].expect("an access stop")))
                .collect()
        };
        self.clear_ends(q.access);
        journeys
    }

    fn journey_backward(&self, tt: &Timetable, mut k: usize, mut p: u32, access: u32) -> Option<Journey> {
        let n = self.n;
        let mut legs = vec![Leg::Access { stop: p, secs: access }];
        let mut guard = 0;
        let mut ride = true;
        loop {
            guard += 1;
            if guard > 64 {
                return None;
            }
            let parent = if ride { self.ride(k, p)?.1 } else { self.parent[k * n + p as usize] };
            ride = false;
            match parent {
                Parent::Ride {
                    route,
                    trip,
                    day,
                    board,
                    alight,
                } => {
                    let dep = tt.at(trip, i64::from(day), board as usize).1;
                    let arr = tt.at(trip, i64::from(day), alight as usize).0;
                    legs.push(Leg::Ride {
                        route,
                        trip,
                        day,
                        board,
                        alight,
                        dep,
                        arr,
                        seated: false,
                    });
                    p = tt.route_stops(route)[alight as usize];
                    k -= 1;
                }
                Parent::Walk { other, secs } => {
                    legs.push(Leg::Walk { from: p, to: other, secs });
                    p = other;
                    ride = true;
                }
                Parent::End(secs) => {
                    legs.push(Leg::Egress { stop: p, secs });
                    break;
                }
                Parent::None => return None,
            }
        }
        mark_seated(tt, &mut legs);
        Some(Journey { legs })
    }
}

/// A ride that continues the one before it (its block, or the feed's
/// staying-on rule) is the same vehicle: the rider stays on.
fn mark_seated(tt: &Timetable, legs: &mut [Leg]) {
    for i in 1..legs.len() {
        let (a, b) = legs.split_at_mut(i);
        if let (
            Leg::Ride {
                trip: t1, route: r1, alight, ..
            },
            Leg::Ride {
                trip: t2,
                route: r2,
                board,
                seated,
                ..
            },
        ) = (&a[i - 1], &mut b[0])
        {
            let (g1, g2) = (tt.trips[*t1 as usize].gtfs, tt.trips[*t2 as usize].gtfs);
            let rule = tt.trip_rule_at(g1, g2, tt.route_stops(*r1)[*alight as usize], tt.route_stops(*r2)[*board as usize]);
            if rule.is_none_or(|r| r.kind != 5) && ((tt.trips[*t1 as usize].next == *t2 && *board == 0) || rule.is_some_and(|r| r.kind == 4)) {
                *seated = true;
            }
        }
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::tt::{StopRec, Tables, TripRec, TripRule};
    #[test]
    fn switching_directions_keeps_untouched_labels_and_resets_only_touched_stops() {
        let t = Tables {
            stops: vec![StopRec::default(); 1000],
            ..Default::default()
        };
        let mut r = Raptor::new(&t.view(), 7);
        r.state.label[999] = 123; // sentinel: no search touched this stop
        r.touch(1);
        r.state.label[1] = 456;
        r.prepare(EARLY);
        r.prepare(LATE);
        assert_eq!(r.label[999], 123);
        assert_eq!(r.label[1], LATE);
        assert_eq!(r.other.empty, EARLY);
    }
    #[test]
    fn timed_rules_apply_at_their_stops_and_five_prevents_staying_seated() {
        let mut t = Tables {
            stops: vec![StopRec::default(); 3],
            stop_change: vec![120; 3],
            trips: vec![
                TripRec { next: 1, ..Default::default() },
                TripRec {
                    gtfs: 1,
                    next: NONE,
                    ..Default::default()
                },
            ],
            trip_rules: vec![TripRule {
                from: 0,
                to: 1,
                kind: 1,
                min: 0,
                from_stop: 1,
                to_stop: 1,
            }],
            ..Default::default()
        };
        let how = Parent::Ride {
            route: 0,
            trip: 0,
            day: 0,
            board: 0,
            alight: 1,
        };
        assert!(State::forward_change(&t.view(), how, 1, 1, 1, 100, 100));
        assert!(!State::forward_change(&t.view(), how, 2, 1, 1, 100, 100));
        let back = Parent::Ride {
            route: 0,
            trip: 1,
            day: 0,
            board: 1,
            alight: 2,
        };
        assert!(State::backward_change(&t.view(), back, 1, 0, 1, 3, 100, 100));
        assert!(!State::backward_change(&t.view(), back, 2, 0, 1, 3, 100, 100));
        t.trip_rules[0].kind = 5;
        assert!(!State::forward_change(&t.view(), how, 1, 1, 0, 100, 100));
        t.routes = vec![crate::tt::RouteRec {
            n_stops: 2,
            ..Default::default()
        }];
        t.route_stop = vec![0, 1];
        let mut legs = vec![
            Leg::Ride {
                route: 0,
                trip: 0,
                day: 0,
                board: 0,
                alight: 1,
                dep: 0,
                arr: 100,
                seated: false,
            },
            Leg::Ride {
                route: 0,
                trip: 1,
                day: 0,
                board: 1,
                alight: 1,
                dep: 100,
                arr: 200,
                seated: false,
            },
        ];
        mark_seated(&t.view(), &mut legs);
        assert!(matches!(legs[1], Leg::Ride { seated: false, .. }));
    }
}
