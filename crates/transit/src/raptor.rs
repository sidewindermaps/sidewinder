//! RAPTOR (Delling, Pajor and Werneck): a round per ride, so each round's best
//! is the best for that many rides. Forward from many stops with their own
//! times to many stops; backward, the mirror, for the latest departure that
//! still arrives in time. State is touched sparsely and reset by a list of
//! what was touched, so a search costs what it explores, not the timetable's
//! size. Feeds' trip-to-trip rules and blocks (staying on board) are honoured
//! at each boarding; change times at the same stop come from the timetable.

use crate::tt::{NONE, Timetable};

/// Unset label/best sentinel shared by forward and backward searches so one
/// `State` serves both directions without re-filling untouched stops.
const EMPTY: i64 = i64::MAX;
const EARLY: i64 = i64::MIN;

#[inline]
fn backward_time(v: i64) -> i64 {
    if v == EMPTY { EARLY } else { v }
}

/// Trip flags, set at build time.
pub(crate) const RULES_FROM: u16 = 1;
pub(crate) const RULES_INTO: u16 = 2;
pub(crate) const CONTINUED_FROM: u16 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Parent {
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

struct State {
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
}

struct BackwardChange {
    how: Parent,
    stop: u32,
    trip: u32,
    alight: usize,
    n_stops: usize,
    leaving: i64,
    arr: i64,
}

struct ForwardRound {
    k: usize,
    target: i64,
    improved: Vec<u32>,
}

#[derive(Clone, Copy)]
struct FirstBest {
    leaving: i64,
    stop: u32,
    secs: u32,
    parent: Parent,
}

struct BackwardRound<'a> {
    k: usize,
    target: i64,
    first: Option<&'a dyn Fn(u32, i64, usize, u32) -> bool>,
    improved: Vec<u32>,
    first_best: Option<FirstBest>,
}

pub struct Raptor {
    state: State,
}

impl State {
    fn new(tt: &Timetable, rounds: usize) -> State {
        let n = tt.stops.len();
        State {
            rounds,
            n,
            label: vec![EMPTY; n * (rounds + 1)],
            parent: vec![Parent::None; n * (rounds + 1)],
            best: vec![EMPTY; n],
            ride_at: vec![NONE; n * (rounds + 1)],
            rides: Vec::new(),
            end_secs: vec![None; n],
            touched: Vec::new(),
            is_touched: vec![false; n],
            marked: vec![false; n],
            route_at: vec![NONE; tt.routes.len()],
            queued: Vec::new(),
        }
    }
}
impl Raptor {
    pub fn new(tt: &Timetable, rounds: usize) -> Self {
        Self { state: State::new(tt, rounds) }
    }
    pub fn bytes(&self) -> usize {
        let s = &self.state;
        s.label.len() * 8
            + s.parent.len() * std::mem::size_of::<Parent>()
            + s.ride_at.len() * 4
            + s.rides.capacity() * std::mem::size_of::<(i64, Parent)>()
            + s.route_at.len() * 4
            + s.n * 18
    }
    fn prepare(&mut self) {
        let state = &mut self.state;
        state.rides.clear();
        for s in state.touched.drain(..) {
            let s = s as usize;
            for k in 0..=state.rounds {
                state.label[k * state.n + s] = EMPTY;
                state.parent[k * state.n + s] = Parent::None;
                state.ride_at[k * state.n + s] = NONE;
            }
            state.best[s] = EMPTY;
            state.is_touched[s] = false;
            state.marked[s] = false;
        }
    }

    pub fn forward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.prepare();
        self.state.forward(tt, q)
    }
    pub fn backward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.prepare();
        self.state.backward(tt, q)
    }
    /// Backward search with a separate predicate on the first boarded ride
    /// `(trip, day, board_stop_index, access_seconds)`.
    /// Later rides remain unrestricted by it (including next-service-day transfers).
    pub fn backward_first(&mut self, tt: &Timetable, q: &Query, first: &dyn Fn(u32, i64, usize, u32) -> bool) -> Vec<Journey> {
        self.prepare();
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
    fn backward_change(tt: &Timetable, ctx: &BackwardChange) -> bool {
        if let Parent::Ride { trip, .. } = ctx.how {
            let rule = tt.trip_rule_at(tt.trips[ctx.trip as usize].gtfs, tt.trips[trip as usize].gtfs, ctx.stop, ctx.stop);
            match rule.map(|r| (r.kind, r.min)) {
                Some((1 | 4, _)) => return true,
                Some((2, min)) => return ctx.arr <= ctx.leaving - i64::from(min),
                Some((3, _)) => return false,
                _ => {}
            }
            if rule.is_none_or(|r| r.kind != 5) && tt.trips[ctx.trip as usize].next == trip && ctx.alight + 1 == ctx.n_stops {
                return true;
            }
        }
        ctx.arr <= ctx.leaving - Self::change(tt, ctx.how, ctx.stop as usize)
    }

    fn seed_forward(&mut self, access: &[(u32, u32)], time: i64, target: i64, marked: &mut Vec<u32>) {
        for &(s, secs) in access {
            let s = s as usize;
            let t = time + i64::from(secs);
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
    }

    fn seed_backward(&mut self, egress: &[(u32, u32)], time: i64, target: i64, marked: &mut Vec<u32>) {
        for &(s, secs) in egress {
            let s = s as usize;
            let t = time - i64::from(secs);
            if t < EMPTY && t > backward_time(self.label[s]) && t > target {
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
    }

    fn queue_routes(&mut self, tt: &Timetable, route_ok: &dyn Fn(u32) -> bool, marked: &mut Vec<u32>, forward: bool) {
        for &s in marked.iter() {
            self.marked[s as usize] = false;
            for &[r, pos] in tt.stop_routes(s) {
                if !route_ok(r) {
                    continue;
                }
                let f = &mut self.route_at[r as usize];
                if *f == NONE {
                    self.queued.push(r);
                    *f = pos;
                } else if forward {
                    *f = (*f).min(pos);
                } else {
                    *f = (*f).max(pos);
                }
            }
        }
        marked.clear();
    }

    fn mark_stops(&mut self, improved: &[u32], walked: &[u32], marked: &mut Vec<u32>) {
        for &p in improved.iter().chain(walked) {
            if !self.marked[p as usize] {
                self.marked[p as usize] = true;
                marked.push(p);
            }
        }
    }

    fn clear_marks(&mut self, marked: &[u32]) {
        for &s in marked {
            self.marked[s as usize] = false;
        }
    }

    fn scan_forward_route(&mut self, tt: &Timetable, q: &Query, r: u32, round: &mut ForwardRound) {
        let from = self.route_at[r as usize] as usize;
        self.route_at[r as usize] = NONE;
        let route = &tt.routes[r as usize];
        let (prev, cur) = ((round.k - 1) * self.n, round.k * self.n);
        let mut on: Option<(u32, i64, usize)> = None; // trip, day, boarded at
        for i in from..route.n_stops as usize {
            let at = route.stops_at as usize + i;
            let p = tt.route_stop[at] as usize;
            let flags = tt.route_flags[at];
            if let Some((trip, day, b)) = on
                && flags & crate::tt::ALIGHT != 0
            {
                let board_stop = tt.route_stops(r)[b];
                let candidate = if (q.trip_ok)(trip, day, b, i) {
                    Some((trip, day))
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
                    .map(|(c, d, _)| (c, d))
                };
                if let Some((trip, day)) = candidate {
                    let a = tt.at(trip, day, i).0;
                    if a < self.best[p].min(round.target) {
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
                        self.set_ride(round.k, p as u32, (a, self.parent[cur + p]));
                        round.improved.push(p as u32);
                    }
                }
            }
            if flags & crate::tt::BOARD == 0 || self.label[prev + p] == EMPTY {
                continue;
            }
            let arrived = self.label[prev + p];
            let how = self.parent[prev + p];
            let current = on.map(|(trip, day, _)| tt.at(trip, day, i).1);
            if current.is_some_and(|d| arrived >= d) {
                continue;
            }
            let next = tt.earliest(r, i, arrived, |c, day, dep| {
                Self::forward_change(tt, how, p as u32, c, i, arrived, dep) && (q.trip_ok)(c, day, i, i)
            });
            if let Some((trip, day, dep)) = next
                && current.is_none_or(|d| dep < d)
            {
                on = Some((trip, day, i));
            }
        }
    }

    fn relax_forward_footpaths(&mut self, tt: &Timetable, round: &ForwardRound, walked: &mut Vec<u32>) {
        let cur = round.k * self.n;
        for &p in &round.improved {
            let p = p as usize;
            // Only from a ride's arrival: walks don't chain.
            let Some((a, _)) = self.ride(round.k, p as u32) else { continue };
            for &[o, secs] in tt.foot_out(p as u32) {
                let o = o as usize;
                let t = a + i64::from(secs);
                if t < self.best[o].min(round.target) {
                    self.touch(o);
                    self.label[cur + o] = t;
                    self.best[o] = t;
                    self.parent[cur + o] = Parent::Walk { other: p as u32, secs };
                    walked.push(o as u32);
                }
            }
        }
    }

    fn best_forward_egress(&self, k: usize, target: i64, marked: &[u32]) -> Option<(i64, u32, u32)> {
        let mut round_best: Option<(i64, u32, u32)> = None;
        for &p in marked {
            // The finish from a stop a ride reached: the tree into the
            // finish already times the way from every stop near it, so a
            // walk on to another stop first would only stretch the way
            // past its limit.
            let Some((ride_time, _)) = self.ride(k, p) else { continue };
            if let Some(secs) = self.end_secs[p as usize] {
                let t = ride_time + i64::from(secs);
                if t < target && round_best.is_none_or(|b| t < b.0) {
                    round_best = Some((t, p, secs));
                }
            }
        }
        round_best
    }

    /// Forward: the best journey for each number of rides, fewest first; each
    /// arrives earlier than the one before.
    fn forward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        let rounds = q.rides.min(self.rounds);
        let mut target = q.horizon;
        let mut found: Vec<(usize, u32, u32)> = Vec::new();
        let mut marked: Vec<u32> = Vec::new();
        self.seed_forward(q.access, q.time, target, &mut marked);
        self.set_ends(q.egress);
        for k in 1..=rounds {
            self.queue_routes(tt, q.route_ok, &mut marked, true);
            let mut round = ForwardRound {
                k,
                target,
                improved: Vec::new(),
            };
            let queued = std::mem::take(&mut self.queued);
            for &r in &queued {
                self.scan_forward_route(tt, q, r, &mut round);
            }
            self.queued = queued;
            self.queued.clear();
            let mut walked: Vec<u32> = Vec::new();
            self.relax_forward_footpaths(tt, &round, &mut walked);
            self.mark_stops(&round.improved, &walked, &mut marked);
            if let Some((t, p, secs)) = self.best_forward_egress(k, target, &marked) {
                target = t;
                found.push((k, p, secs));
            }
            if marked.is_empty() {
                break;
            }
        }
        self.clear_marks(&marked);
        let journeys: Vec<Journey> = found.into_iter().filter_map(|(k, p, secs)| self.journey_forward(tt, k, p, secs)).collect();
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
    fn backward(&mut self, tt: &Timetable, q: &Query) -> Vec<Journey> {
        self.backward_select(tt, q, None)
    }

    fn scan_backward_route(&mut self, tt: &Timetable, q: &Query, r: u32, round: &mut BackwardRound<'_>) {
        let to = self.route_at[r as usize] as usize;
        self.route_at[r as usize] = NONE;
        let route = &tt.routes[r as usize];
        let (prev, cur) = ((round.k - 1) * self.n, round.k * self.n);
        let mut on: Option<(u32, i64, usize)> = None; // trip, day, alighting at
        for i in (0..=to).rev() {
            let at = route.stops_at as usize + i;
            let p = tt.route_stop[at] as usize;
            let flags = tt.route_flags[at];
            if let Some((trip, day, a)) = on
                && flags & crate::tt::BOARD != 0
            {
                let alight_stop = tt.route_stops(r)[a];
                if let Some(first) = round.first
                    && let Some(secs) = self.end_secs[p]
                {
                    let deadline = self.label[prev + alight_stop as usize];
                    let chosen = tt.latest(r, a, deadline, |c, d, arr| {
                        first(c, d, i, secs)
                            && (q.trip_ok)(c, d, i, a)
                            && Self::backward_change(
                                tt,
                                &BackwardChange {
                                    how: self.parent[prev + alight_stop as usize],
                                    stop: alight_stop,
                                    trip: c,
                                    alight: a,
                                    n_stops: route.n_stops as usize,
                                    leaving: deadline,
                                    arr,
                                },
                            )
                    });
                    if let Some((c, d, _)) = chosen {
                        let leaving = tt.at(c, d, i).1 - i64::from(secs);
                        if leaving > round.target && round.first_best.is_none_or(|b| leaving > b.leaving) {
                            round.first_best = Some(FirstBest {
                                leaving,
                                stop: p as u32,
                                secs,
                                parent: Parent::Ride {
                                    route: r,
                                    trip: c,
                                    day: d as i32,
                                    board: i as u16,
                                    alight: a as u16,
                                },
                            });
                        }
                    }
                }
                let candidate = if (q.trip_ok)(trip, day, i, a) {
                    Some((trip, day))
                } else {
                    tt.latest(r, a, tt.at(trip, day, a).0, |c, d, arr| {
                        (q.trip_ok)(c, d, i, a)
                            && Self::backward_change(
                                tt,
                                &BackwardChange {
                                    how: self.parent[prev + alight_stop as usize],
                                    stop: alight_stop,
                                    trip: c,
                                    alight: a,
                                    n_stops: route.n_stops as usize,
                                    leaving: self.label[prev + alight_stop as usize],
                                    arr,
                                },
                            )
                    })
                    .map(|(c, d, _)| (c, d))
                };
                if let Some((trip, day)) = candidate {
                    let d = tt.at(trip, day, i).1;
                    if d > backward_time(self.best[p]).max(round.target) {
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
                        self.set_ride(round.k, p as u32, (d, self.parent[cur + p]));
                        round.improved.push(p as u32);
                    }
                }
            }
            if flags & crate::tt::ALIGHT == 0 || self.label[prev + p] == EMPTY {
                continue;
            }
            let leaving = self.label[prev + p];
            let how = self.parent[prev + p];
            let current = on.map(|(trip, day, _)| tt.at(trip, day, i).0);
            if current.is_some_and(|a| leaving <= a) {
                continue;
            }
            let next = tt.latest(r, i, leaving, |c, day, arr| {
                Self::backward_change(
                    tt,
                    &BackwardChange {
                        how,
                        stop: p as u32,
                        trip: c,
                        alight: i,
                        n_stops: route.n_stops as usize,
                        leaving,
                        arr,
                    },
                ) && (q.trip_ok)(c, day, i, i)
            });
            if let Some((trip, day, arr)) = next
                && current.is_none_or(|a| arr > a)
            {
                on = Some((trip, day, i));
            }
        }
    }

    fn relax_backward_footpaths(&mut self, tt: &Timetable, round: &BackwardRound<'_>, walked: &mut Vec<u32>) {
        let cur = round.k * self.n;
        for &p in &round.improved {
            let p = p as usize;
            let Some((d, _)) = self.ride(round.k, p as u32) else { continue };
            for &[o, secs] in tt.foot_in(p as u32) {
                let o = o as usize;
                let t = d - i64::from(secs);
                if t > backward_time(self.best[o]).max(round.target) {
                    self.touch(o);
                    self.label[cur + o] = t;
                    self.best[o] = t;
                    self.parent[cur + o] = Parent::Walk { other: p as u32, secs };
                    walked.push(o as u32);
                }
            }
        }
    }

    fn record_first_best(&mut self, tt: &Timetable, k: usize, fb: FirstBest, target: &mut i64, selected: &mut Vec<Journey>) {
        // The first ride stands in for the round's own ride to `fb.stop`
        // only while its journey is read back.
        let old = self.set_ride(k, fb.stop, (fb.leaving + i64::from(fb.secs), fb.parent));
        if let Some(j) = self.journey_backward(tt, k, fb.stop, fb.secs) {
            *target = fb.leaving;
            selected.push(j);
        }
        match old {
            Some(old) => {
                self.set_ride(k, fb.stop, old);
            }
            None => self.unset_ride(k, fb.stop),
        }
    }

    fn best_backward_access(&self, k: usize, target: i64, marked: &[u32]) -> Option<(i64, u32, u32)> {
        let mut round_best: Option<(i64, u32, u32)> = None;
        for &p in marked {
            let Some((ride_time, _)) = self.ride(k, p) else { continue };
            if let Some(secs) = self.end_secs[p as usize] {
                let t = ride_time - i64::from(secs);
                if t > target && round_best.is_none_or(|b| t > b.0) {
                    round_best = Some((t, p, secs));
                }
            }
        }
        round_best
    }

    fn backward_select(&mut self, tt: &Timetable, q: &Query, first: Option<&dyn Fn(u32, i64, usize, u32) -> bool>) -> Vec<Journey> {
        let mut selected = Vec::new();
        let rounds = q.rides.min(self.rounds);
        let mut target = q.horizon;
        let mut found: Vec<(usize, u32, u32)> = Vec::new();
        let mut marked: Vec<u32> = Vec::new();
        self.seed_backward(q.egress, q.time, target, &mut marked);
        self.set_ends(q.access);
        for k in 1..=rounds {
            self.queue_routes(tt, q.route_ok, &mut marked, false);
            let mut round = BackwardRound {
                k,
                target,
                first,
                improved: Vec::new(),
                first_best: None,
            };
            let queued = std::mem::take(&mut self.queued);
            for &r in &queued {
                self.scan_backward_route(tt, q, r, &mut round);
            }
            self.queued = queued;
            self.queued.clear();
            let mut walked: Vec<u32> = Vec::new();
            self.relax_backward_footpaths(tt, &round, &mut walked);
            self.mark_stops(&round.improved, &walked, &mut marked);
            if let Some(fb) = round.first_best {
                self.record_first_best(tt, k, fb, &mut target, &mut selected);
            }
            if first.is_none()
                && let Some((t, p, secs)) = self.best_backward_access(k, target, &marked)
            {
                target = t;
                found.push((k, p, secs));
            }
            if marked.is_empty() {
                break;
            }
        }
        self.clear_marks(&marked);
        let journeys: Vec<Journey> = if first.is_some() {
            selected
        } else {
            found.into_iter().filter_map(|(k, p, secs)| self.journey_backward(tt, k, p, secs)).collect()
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
            stop_routes_at: vec![0; 1001],
            ..Default::default()
        };
        let tt = t.view();
        let mut r = Raptor::new(&tt, crate::plan::MAX_RIDES);
        r.state.label[999] = 123; // sentinel: no search touched this stop
        r.state.touch(1);
        r.state.label[1] = 456;
        r.state.best[1] = 456;
        let q_bwd = Query {
            access: &[(2, 0)],
            egress: &[(3, 0)],
            time: 1000,
            rides: crate::plan::MAX_RIDES,
            horizon: 0,
            route_ok: &|_| true,
            trip_ok: &|_, _, _, _| true,
        };
        assert!(r.backward(&tt, &q_bwd).is_empty());
        assert_eq!(r.state.label[999], 123);
        assert_eq!(r.state.label[1], EMPTY);
        assert_eq!(r.state.best[1], EMPTY);
        assert_eq!(r.state.label[3], 1000);
        let q_fwd = Query {
            access: &[(4, 0)],
            egress: &[(5, 0)],
            time: 1000,
            rides: crate::plan::MAX_RIDES,
            horizon: 5000,
            route_ok: &|_| true,
            trip_ok: &|_, _, _, _| true,
        };
        assert!(r.forward(&tt, &q_fwd).is_empty());
        assert_eq!(r.state.label[999], 123);
        assert_eq!(r.state.label[3], EMPTY);
        assert_eq!(r.state.best[3], EMPTY);
        assert_eq!(r.state.label[4], 1000);
    }

    #[test]
    fn single_state_bytes_cuts_workspace_below_half_of_old_allocation() {
        let n = 10_000;
        let routes = 2_000;
        let t = Tables {
            stops: vec![StopRec::default(); n],
            routes: vec![crate::tt::RouteRec::default(); routes],
            ..Default::default()
        };
        let tt = t.view();
        let r = Raptor::new(&tt, crate::plan::MAX_RIDES);
        let row_bytes = 8 + std::mem::size_of::<Parent>() + 4;
        let want = n * ((crate::plan::MAX_RIDES + 1) * row_bytes + 18) + routes * 4;
        assert_eq!(r.bytes(), want);
        // Previous allocation held two States with MAX_RIDES + 2 (8) rows each.
        let old_two_state_bytes = 2 * (n * ((crate::plan::MAX_RIDES + 2) * row_bytes + 18) + routes * 4);
        assert!(r.bytes() * 2 < old_two_state_bytes, "new={} old={old_two_state_bytes}", r.bytes());
    }

    #[test]
    fn interleaved_forward_backward_matches_fresh_across_edge_cases() {
        use crate::tt::{ALIGHT, BOARD, FORMAT, LineRec, RouteRec};

        // 10 stops:
        // - 0 -> 1 -> 2 -> 3 -> 4 -> 5 -> 6 -> 7: 7-leg chain (tests MAX_RIDES=6 cap,
        //   seated continuation on leg 2->3 via block `next`, and footpath 3->8).
        // - 8 -> 6: shortcut route after footpath transfer.
        // - 9: isolated unreachable stop.
        let mut routes = Vec::new();
        let mut route_stop = Vec::new();
        let mut route_flags = Vec::new();
        let mut route_maxdep = Vec::new();
        let mut route_minarr = Vec::new();
        let mut trips = Vec::new();
        let mut profiles = Vec::new();

        // Build 8 routes: 7 chain hops (0->1 .. 6->7) plus shortcut (8->6).
        // Each route has daytime trips (08:00, 09:00) and an overnight trip (23:50 on day 0
        // arriving past midnight into day 1, plus 00:30 on day 1).
        let hops: &[(u32, u32, u32)] = &[
            (0, 1, 0),
            (1, 2, 600),
            (2, 3, 1200),
            (3, 4, 1800),
            (4, 5, 2400),
            (5, 6, 3000),
            (6, 7, 3600),
            (8, 6, 2100),
        ];
        for (ri, &(a, b, offset)) in hops.iter().enumerate() {
            let stops_at = route_stop.len() as u32;
            route_stop.extend_from_slice(&[a, b]);
            route_flags.extend_from_slice(&[BOARD, ALIGHT]);
            route_maxdep.extend_from_slice(&[0, 300]);
            route_minarr.extend_from_slice(&[0, 300]);
            let trips_at = trips.len() as u32;
            let profile = profiles.len() as u32;
            profiles.extend_from_slice(&[0, 0, 300, 300]);
            let base_deps: [u32; 3] = [
                8 * 3600 + offset,
                9 * 3600 + offset,
                23 * 3600 + 30 * 60 + offset, // crosses midnight into next UTC day
            ];
            for dep in base_deps {
                let id = trips.len() as u32;
                // Link leg 1->2 directly into leg 2->3 as a seated block continuation.
                let next = if ri == 1 { id + 3 } else { NONE };
                trips.push(TripRec {
                    first_dep: dep,
                    profile,
                    days: 0,
                    next,
                    gtfs: id,
                    ..Default::default()
                });
            }
            routes.push(RouteRec {
                stops_at,
                n_stops: 2,
                trips_at,
                n_trips: 3,
                line: 0,
                days: 0,
                shape: NONE,
            });
        }

        // Build stop_routes adjacency.
        let n_stops = 10usize;
        let mut by_stop: Vec<Vec<[u32; 2]>> = vec![Vec::new(); n_stops];
        for (ri, r) in routes.iter().enumerate() {
            for pos in 0..r.n_stops {
                let s = route_stop[(r.stops_at + pos) as usize] as usize;
                by_stop[s].push([ri as u32, pos]);
            }
        }
        let mut stop_routes_at = Vec::with_capacity(n_stops + 1);
        let mut stop_routes = Vec::new();
        for list in &by_stop {
            stop_routes_at.push(stop_routes.len() as u32);
            stop_routes.extend_from_slice(list);
        }
        stop_routes_at.push(stop_routes.len() as u32);

        // Footpath transfer 3 -> 8 (120s).
        let mut foot_out_at = vec![0u32; n_stops + 1];
        let mut foot_out = Vec::new();
        let mut foot_kind = Vec::new();
        for (s, slot) in foot_out_at.iter_mut().enumerate().take(n_stops) {
            *slot = foot_out.len() as u32;
            if s == 3 {
                foot_out.push([8, 120]);
                foot_kind.push(1);
            }
        }
        foot_out_at[n_stops] = foot_out.len() as u32;
        let mut foot_in_at = vec![0u32; n_stops + 1];
        let mut foot_in = Vec::new();
        for (s, slot) in foot_in_at.iter_mut().enumerate().take(n_stops) {
            *slot = foot_in.len() as u32;
            if s == 8 {
                foot_in.push([3, 120]);
            }
        }
        foot_in_at[n_stops] = foot_in.len() as u32;

        let t = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [{"id": "synthetic"}],
            }),
            stops: vec![StopRec::default(); n_stops],
            stop_change: vec![60; n_stops],
            lines: vec![LineRec::default()],
            routes,
            route_stop,
            route_flags,
            route_maxdep,
            route_minarr,
            stop_routes_at,
            stop_routes,
            trips,
            profiles,
            day_sets: vec![[0b111, 0]], // days 0, 1, 2
            foot_out_at,
            foot_out,
            foot_kind,
            foot_in_at,
            foot_in,
            ..Default::default()
        };
        let tt = t.view();
        let rounds = crate::plan::MAX_RIDES;
        let mut reused = Raptor::new(&tt, rounds);
        let legs_of = |js: Vec<Journey>| js.into_iter().map(|j| j.legs).collect::<Vec<_>>();
        let first_even = |c: u32, _: i64, _: usize, _: u32| c.is_multiple_of(2);

        struct Case<'a> {
            name: &'a str,
            access: &'a [(u32, u32)],
            egress: &'a [(u32, u32)],
            time: i64,
            horizon: i64,
            rides: usize,
            dir: u8, // 0=fwd, 1=bwd, 2=bwd_first
        }

        let cases = [
            // 6-ride exact chain with seated block continuation + footpath shortcut (0->6).
            Case {
                name: "fwd 6-ride + footpath + seated",
                access: &[(0, 60)],
                egress: &[(6, 60)],
                time: 7 * 3600 + 50 * 60,
                horizon: 12 * 3600,
                rides: rounds,
                dir: 0,
            },
            Case {
                name: "bwd 6-ride + footpath + seated",
                access: &[(0, 60)],
                egress: &[(6, 60)],
                time: 12 * 3600,
                horizon: 7 * 3600,
                rides: rounds,
                dir: 1,
            },
            // 7-ride chain (0->7) via footpath shortcut uses 5 rides (<=6), while direct chain needs 7.
            Case {
                name: "fwd 7-hop via footpath",
                access: &[(0, 0)],
                egress: &[(7, 0)],
                time: 7 * 3600 + 55 * 60,
                horizon: 12 * 3600,
                rides: rounds,
                dir: 0,
            },
            Case {
                name: "bwd_first 7-hop via footpath",
                access: &[(0, 0)],
                egress: &[(7, 0)],
                time: 12 * 3600,
                horizon: 7 * 3600,
                rides: rounds,
                dir: 2,
            },
            // Overnight crossing midnight (day 0 23:30 -> day 1 00:30+).
            Case {
                name: "fwd overnight",
                access: &[(0, 30)],
                egress: &[(6, 30)],
                time: 23 * 3600 + 25 * 60,
                horizon: 86_400 + 3 * 3600,
                rides: rounds,
                dir: 0,
            },
            Case {
                name: "bwd overnight",
                access: &[(0, 30)],
                egress: &[(6, 30)],
                time: 86_400 + 2 * 3600,
                horizon: 22 * 3600,
                rides: rounds,
                dir: 1,
            },
            // Zero-ride query and unreachable stop.
            Case {
                name: "fwd zero rides",
                access: &[(0, 0)],
                egress: &[(6, 0)],
                time: 8 * 3600,
                horizon: 12 * 3600,
                rides: 0,
                dir: 0,
            },
            Case {
                name: "bwd unreachable stop",
                access: &[(0, 0)],
                egress: &[(9, 0)],
                time: 12 * 3600,
                horizon: 6 * 3600,
                rides: rounds,
                dir: 1,
            },
            // Negative timestamps and extreme horizons (i64::MIN / i64::MAX).
            Case {
                name: "bwd negative time and i64::MIN horizon",
                access: &[(0, 60)],
                egress: &[(3, 60)],
                time: -3600,
                horizon: i64::MIN,
                rides: rounds,
                dir: 1,
            },
            Case {
                name: "fwd negative time and i64::MAX horizon",
                access: &[(0, 60)],
                egress: &[(3, 60)],
                time: -3600,
                horizon: i64::MAX,
                rides: rounds,
                dir: 0,
            },
            Case {
                name: "bwd day 2 with i64::MIN horizon",
                access: &[(0, 60), (1, 120)],
                egress: &[(5, 60), (6, 90)],
                time: 2 * 86_400 + 11 * 3600,
                horizon: i64::MIN,
                rides: rounds,
                dir: 1,
            },
            Case {
                name: "fwd day 2 with i64::MAX horizon",
                access: &[(0, 60), (1, 120)],
                egress: &[(5, 60), (6, 90)],
                time: 2 * 86_400 + 7 * 3600,
                horizon: i64::MAX,
                rides: rounds,
                dir: 0,
            },
        ];

        let mut non_empty = 0usize;
        let mut saw_seated = false;
        // Run forward, backward, and reversed order to exercise repeated direction flips.
        for c in cases.iter().chain(cases.iter().rev()) {
            let q = Query {
                access: c.access,
                egress: c.egress,
                time: c.time,
                rides: c.rides,
                horizon: c.horizon,
                route_ok: &|_| true,
                trip_ok: &|_, _, _, _| true,
            };
            let mut fresh = Raptor::new(&tt, rounds);
            let (got, want) = match c.dir {
                0 => (reused.forward(&tt, &q), fresh.forward(&tt, &q)),
                1 => (reused.backward(&tt, &q), fresh.backward(&tt, &q)),
                _ => (reused.backward_first(&tt, &q, &first_even), fresh.backward_first(&tt, &q, &first_even)),
            };
            for j in &want {
                if j.legs.iter().any(|l| matches!(l, Leg::Ride { seated: true, .. })) {
                    saw_seated = true;
                }
            }
            if !want.is_empty() {
                non_empty += 1;
            }
            assert_eq!(legs_of(got), legs_of(want), "mismatch in case {}", c.name);
        }
        // Also verify direct 6-ride chain without shortcut reaches stop 6 in 6 rounds.
        let no_shortcut = Query {
            access: &[(0, 0)],
            egress: &[(6, 0)],
            time: 7 * 3600 + 55 * 60,
            rides: rounds,
            horizon: 12 * 3600,
            route_ok: &|r| r != 7,
            trip_ok: &|_, _, _, _| true,
        };
        let got_6 = reused.forward(&tt, &no_shortcut);
        let want_6 = Raptor::new(&tt, rounds).forward(&tt, &no_shortcut);
        assert_eq!(legs_of(got_6.clone()), legs_of(want_6));
        assert!(got_6.iter().any(|j| j.legs.iter().filter(|l| matches!(l, Leg::Ride { .. })).count() == 6));
        // And verify plan::leave_at + plan::arrive_by parity on reused vs fresh MAX_RIDES workspace.
        let ask = crate::plan::Ask {
            access: &[(0, 60)],
            egress: &[(6, 60)],
            take_train: true,
            take_bus: true,
            bike: false,
            step_free: false,
            rules: &[],
            zones: &[chrono_tz::UTC],
            options: 3,
        };
        let leave_reused = crate::plan::leave_at(&mut reused, &tt, &ask, 7 * 3600 + 50 * 60);
        let leave_fresh = crate::plan::leave_at(&mut Raptor::new(&tt, rounds), &tt, &ask, 7 * 3600 + 50 * 60);
        assert_eq!(legs_of(leave_reused.journeys), legs_of(leave_fresh.journeys));
        let arr_reused = crate::plan::arrive_by(&mut reused, &tt, &ask, 11 * 3600);
        let arr_fresh = crate::plan::arrive_by(&mut Raptor::new(&tt, rounds), &tt, &ask, 11 * 3600);
        assert_eq!(legs_of(arr_reused.journeys), legs_of(arr_fresh.journeys));

        assert!(non_empty >= 10);
        assert!(saw_seated);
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
        assert!(State::backward_change(
            &t.view(),
            &BackwardChange {
                how: back,
                stop: 1,
                trip: 0,
                alight: 1,
                n_stops: 3,
                leaving: 100,
                arr: 100,
            },
        ));
        assert!(!State::backward_change(
            &t.view(),
            &BackwardChange {
                how: back,
                stop: 2,
                trip: 0,
                alight: 1,
                n_stops: 3,
                leaving: 100,
                arr: 100,
            },
        ));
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
