//! Where a time-bounded tree reaches in time: points along the streets it
//! reached, each with the riding time of the traveller's own route there, or
//! a lower bound on it where the search stopped before settling it, or where
//! /v1/route could take another route there.

use super::heap::{Keyed, Quad};
use super::{Pages, SearchControl, SearchStopped, Snap, Tree, portion, sides};
use crate::cost::{INF, Metric};
use crate::geo::{haversine, interpolate, to_deg};
use crate::graph::Graph;

/// A point along a street: where, how far along (a share of its length), and
/// the seconds to it: the route's own when `exact`, else a lower bound.
#[derive(Clone, Copy, Debug)]
pub struct Timed {
    pub frac: f64,
    pub point: [f64; 2],
    pub time: f32,
    pub exact: bool,
}

/// What `timed_streets` samples: up to `seconds`, every `step` metres; the
/// start's own street bounded by `top_speed` (metres a second); and the
/// streets it can't reach in time within `margin` metres of those it can.
#[derive(Clone, Copy, Debug)]
pub struct Sampling {
    pub seconds: f32,
    pub step: f64,
    pub top_speed: f64,
    pub margin: f64,
}

/// `along`'s working space, kept from one stretch to the next.
#[derive(Default)]
struct Along {
    points: Vec<[f64; 2]>,
    lens: Vec<f64>,
}

/// Points about every `step` metres along a stretch, its ends included:
/// (share of its length, point, segment).
fn along(g: &Graph, e: u32, step: f64, out: &mut Vec<(f64, [f64; 2], u32)>, space: &mut Along, control: &SearchControl) -> Result<(), SearchStopped> {
    out.clear();
    if !step.is_finite() || step <= 0.0 {
        return Ok(());
    }
    let Along { points, lens } = space;
    points.clear();
    points.extend(g.edge_points(e as usize).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]));
    if points.is_empty() {
        return Ok(());
    }
    lens.clear();
    lens.extend(points.windows(2).map(|w| haversine(w[0], w[1])));
    let total: f64 = lens.iter().sum();
    let raw = (total / step).ceil();
    if !raw.is_finite() {
        return Ok(());
    }
    let n = (raw as usize).clamp(1, 10_000_000);
    let (mut seg, mut before) = (0usize, 0.0);
    for k in 0..=n {
        if k % 4096 == 0 {
            control.request_result()?;
        }
        let at = total * k as f64 / n as f64;
        while seg + 1 < lens.len() && before + lens[seg] < at {
            before += lens[seg];
            seg += 1;
        }
        let t = if lens.is_empty() || lens[seg] <= 0.0 {
            0.0
        } else {
            ((at - before) / lens[seg]).clamp(0.0, 1.0)
        };
        let point = if points.len() < 2 {
            points[0]
        } else {
            interpolate(points[seg], points[seg + 1], t)
        };
        out.push((if total > 0.0 { at / total } else { 0.0 }, point, seg as u32));
    }
    Ok(())
}

/// A direction and the earliest any route could enter it, for the bound's search.
#[derive(Clone, Copy)]
struct Entry(f32, u32);
impl Keyed for Entry {
    #[inline]
    fn key(&self) -> f32 {
        self.0
    }
}

/// A search state's direction of travel.
fn physical(g: &Graph, m: &Metric, id: u32) -> u32 {
    if m.sided() {
        sides::decode(g, id).0
    } else if !m.p.foot && g.has_via_bans() {
        g.physical::<true>(id)
    } else {
        id
    }
}

/// A direction's search states, each with its weight.
fn states<'a>(g: &'a Graph, m: &'a Metric, de: u32) -> impl Iterator<Item = (u32, f32)> + 'a {
    let sided = m.sided();
    let via = !sided && !m.p.foot && g.has_via_bans();
    let w = m.weight(de);
    let sided_states = sided.then(|| {
        sides::choices(g, de)
            .iter()
            .map(move |&side| (sides::id(g, de, side), w * sides::factor(m, de, side)))
    });
    let via_states = via.then(|| g.states::<true>(de).map(move |s| (s, w)));
    let plain = (!sided && !via).then_some((de, w));
    sided_states.into_iter().flatten().chain(via_states.into_iter().flatten()).chain(plain)
}

/// The least riding time from a start to anywhere, with turn rules aside: no
/// route there takes less, whatever model chose it (Calm's distance cap can
/// give a place a route of its retries', `plan::capped`).
pub struct Fastest {
    /// The earliest entry to each direction, seconds (within the bound).
    entry: Pages<f32>,
    edge: u32,
    frac: f64,
    pub settled: usize,
    pub stopped: Option<SearchStopped>,
}

impl Fastest {
    /// Every direction a traveller could enter within `bound` seconds of `src`.
    pub fn new(g: &Graph, m: &Metric, src: &Snap, bound: f32, control: &SearchControl) -> Fastest {
        let mut entry = Pages::new(g.n_edges() * 2, INF);
        entry.reset();
        let mut heap = Quad::new();
        let offer = |de: u32, t: f32, entry: &mut Pages<f32>, heap: &mut Quad<Entry>| {
            if t <= bound && t < entry.get(de) && m.usable(de) {
                entry.set(de, t);
                heap.push(Entry(t, de));
            }
        };
        let e = src.edge;
        for (de, share) in [(e * 2, 1.0 - src.frac), (e * 2 + 1, src.frac)] {
            if m.usable(de) {
                let at = portion(m.seconds(de), share);
                if at <= bound {
                    for &o in g.out_arcs(g.head(de)) {
                        offer(o, at, &mut entry, &mut heap);
                    }
                }
            }
        }
        let mut settled = 0;
        let mut stopped = None;
        let mut work = control.batch();
        while let Some(Entry(t, de)) = heap.pop() {
            if t > entry.get(de) {
                continue;
            }
            stopped = work.settle(settled);
            if stopped.is_some() {
                break;
            }
            settled += 1;
            let out = t + m.seconds(de);
            if out <= bound {
                for &o in g.out_arcs(g.head(de)) {
                    offer(o, out, &mut entry, &mut heap);
                }
            }
        }
        Fastest {
            entry,
            edge: e,
            frac: src.frac,
            settled,
            stopped,
        }
    }

    /// The directions entered within the bound.
    pub fn reached(&self) -> impl Iterator<Item = u32> + '_ {
        self.entry.written().filter(|(_, v)| v.is_finite()).map(|(de, _)| de)
    }

    /// The earliest anyone could be `frac` along stretch `e` (INF past the bound).
    pub fn at(&self, m: &Metric, e: u32, frac: f64) -> f32 {
        let mut best = INF;
        for (de, share) in [(e * 2, frac), (e * 2 + 1, 1.0 - frac)] {
            if m.usable(de) {
                let whole = m.seconds(de);
                best = best.min(self.entry.get(de) + portion(whole, share));
                // Straight along the start's own street.
                if e == self.edge {
                    let ahead = if de & 1 == 0 { frac - self.frac } else { self.frac - frac };
                    if ahead >= 0.0 {
                        best = best.min(portion(whole, ahead));
                    }
                }
            }
        }
        best
    }
}

/// Calm's distance cap (`plan::capped`), for `timed_streets`: a place whose
/// route runs more than the cap allows against the straight line, and against
/// Direct's route there, gets a more direct route from /v1/route.
pub struct CapCheck<'a, 'g> {
    /// Direct's model, which the cap measures a route against.
    pub direct: &'a Metric<'g>,
    /// A tree to search it with, to the same time, its cost capped at
    /// `factor` and its work at `budget` (`forward_time_capped`).
    pub tree: &'a mut Tree,
    pub factor: f32,
    pub budget: usize,
}

/// What `timed_streets` drew on: points the search's lower bound puts in time
/// (`bounded`: none when it ran to its own bound); points in time on the
/// fastest time there, where Calm's distance cap or a long trip's search could
/// give them another route (`fastest`), and of those, how many the search
/// didn't settle (`unsettled`); and what its own searches settled.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sampled {
    pub bounded: usize,
    pub fastest: usize,
    pub unsettled: usize,
    pub settled: usize,
    /// Of those: the fastest times', Direct's.
    pub work: [usize; 2],
}

impl Tree {
    /// The bound's search (`timed_streets`): the earliest any route could
    /// enter each direction the last search didn't wholly settle, within
    /// `seconds`. Nothing when the search ran to its own bound.
    /// Directions it didn't enter read INF.
    fn earliest(&self, g: &Graph, m: &Metric, src: &Snap, seconds: f32) -> Result<Pages<f32>, SearchStopped> {
        let next = self.frontier;
        let settled = |state: u32| self.get(state) < next;
        let blocked = |de: u32| states(g, m, de).all(|(s, _)| settled(s));
        let mut earliest = Pages::new(g.n_edges() * 2, INF);
        earliest.reset();
        let mut heap = Quad::new();
        let offer = |de: u32, t: f32, earliest: &mut Pages<f32>, heap: &mut Quad<Entry>| {
            if t <= seconds && m.usable(de) && t < earliest.get(de) && !blocked(de) {
                earliest.set(de, t);
                heap.push(Entry(t, de));
            }
        };
        if self.finished() || !next.is_finite() {
            return Ok(earliest);
        }
        for (i, (id, (c, _, t))) in self.reached().enumerate() {
            if i % 4096 == 0 {
                self.control.request_result()?;
            }
            // Settled directions in time, and the start's own when the search didn't settle them.
            let arc = physical(g, m, id);
            let seed = arc >> 1 == src.edge && !settled(id);
            if (c < next || seed) && t <= seconds {
                for &o in g.out_arcs(g.head(arc)) {
                    offer(o, t, &mut earliest, &mut heap);
                }
            }
        }
        let mut work = 0;
        let mut batch = self.control.batch();
        while let Some(Entry(t, de)) = heap.pop() {
            if t > earliest.get(de) {
                continue;
            }
            if let Some(reason) = batch.settle(work) {
                return Err(reason);
            }
            work += 1;
            let out = t + m.seconds(de);
            if out <= seconds {
                for &o in g.out_arcs(g.head(de)) {
                    offer(o, out, &mut earliest, &mut heap);
                }
            }
        }
        Ok(earliest)
    }

    /// How much of what could be in time the last search left unsettled:
    /// directions the bound's search enters within `seconds`, against
    /// directions settled within them (none when it ran to its own bound).
    /// The isochrone widens its search while this is large and falling, so it
    /// shades on bounds as little as it can afford.
    pub fn unsettled_share(&self, g: &Graph, m: &Metric, src: &Snap, seconds: f32) -> Result<f64, SearchStopped> {
        let next = self.frontier;
        let settled = self.reached().filter(|(_, (c, _, t))| *c < next && *t <= seconds).count();
        let entered = self.earliest(g, m, src, seconds)?.written().filter(|(_, t)| t.is_finite()).count();
        Ok(entered as f64 / settled.max(1) as f64)
    }

    /// Visit every street the last forward search could put a traveller on
    /// within `seconds`, with points about every `step` metres along it, ends
    /// included. A point's time is what `to_point` gives (so what /v1/reach
    /// answers) when that's final; otherwise it's a lower bound on the time of
    /// the route there, so a place the route reaches in time never gets a
    /// time past `seconds`. Ferries are left out (their landings aren't).
    ///
    /// The bound: the search settled every direction cheaper than its
    /// frontier, and a route that leaves those for one it didn't settle never
    /// comes back to them (a direction on it would cost more than the
    /// frontier). So from the settled directions in time, a search by riding
    /// time alone through the unsettled ones (turn rules aside, which only
    /// lowers it) gives each the earliest a route could enter it. On the
    /// start's own street, the straight line at `top_speed`. A search that ran
    /// to its own bound needs none: every place it didn't settle is late.
    ///
    /// /v1/route can give a place another route than the tree's: Calm's
    /// distance cap a more direct one where the tree's runs more than the cap
    /// allows (`cap`), and a trip of `long_leg_m` or more in a straight line
    /// a route its weighted search finds. Those places, and places the tree
    /// can't say how far it goes to, take the fastest time there (`Fastest`)
    /// where that's earlier: no route takes less.
    ///
    /// Then `beside` gets points along the other streets the search reached
    /// within `margin` of those: streets nobody gets to in time, so a drawing
    /// doesn't spill onto them.
    #[allow(clippy::too_many_arguments)]
    pub fn timed_streets(
        &self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        how: Sampling,
        cap: Option<CapCheck>,
        mut visit: impl FnMut(u32, &[Timed]),
        mut beside: impl FnMut(&[[f64; 2]]),
    ) -> Result<Sampled, SearchStopped> {
        let Sampling {
            seconds,
            step,
            top_speed,
            margin,
        } = how;
        let physical = |id: u32| physical(g, m, id);
        let states = |de: u32| states(g, m, de);
        let next = self.frontier;
        let below = next - next.abs() * 1e-6;
        let settled = |state: u32| self.get(state) < next;
        let earliest = self.earliest(g, m, src, seconds)?;
        // A search that ran to its own bound settled every route in time: the
        // places it didn't are late, and need no bound.
        let finished = self.finished();
        let mut out = Sampled::default();
        // Where another route than the tree's could be quicker: Calm's cap,
        // and trips long enough in a straight line for a weighted search.
        let calm = m.p.detour_cap > 0.0 && cap.is_some();
        let long = top_speed * f64::from(seconds) >= f64::from(m.p.long_leg_m);
        let mut fastest = calm.then(|| Fastest::new(g, m, src, seconds, &self.control));
        if let Some(reason) = fastest.as_ref().and_then(|f| f.stopped) {
            return Err(reason);
        }
        out.work[0] += fastest.as_ref().map_or(0, |f| f.settled);
        let mut cap = cap;
        let mut direct_searched = false;
        // A street has a point in time only if some way onto it is.
        let mut edges: Vec<u32> = self
            .reached()
            .filter_map(|(id, (_, _, t))| {
                let de = physical(id);
                (t - m.seconds(de) <= seconds || de >> 1 == src.edge).then_some(de >> 1)
            })
            .chain(earliest.written().filter(|(_, t)| t.is_finite()).map(|(de, _)| de >> 1))
            .chain(fastest.iter().flat_map(|f| f.reached().map(|de| de >> 1)))
            .collect();
        edges.sort_unstable();
        edges.dedup();
        // Each way onto a street: (direction, entry cost, entry seconds, weight, seconds along, settled, entry metres).
        let mut entries: Vec<(u32, f32, f32, f32, f32, bool, f32)> = Vec::new();
        let mut samples = Vec::new();
        let mut space = Along::default();
        let mut timed: Vec<Timed> = Vec::new();
        for &e in &edges {
            self.control.request_result()?;
            if g.way_of(e * 2).has(crate::graph::W_FERRY) {
                continue;
            }
            let el = g.edge_len[e as usize];
            entries.clear();
            for de in [e * 2, e * 2 + 1] {
                if m.usable(de) {
                    let secs = m.seconds(de);
                    for (s, w) in states(de) {
                        let (c, l, t) = self.state.get(s);
                        entries.push((de, c - w, t - secs, w, secs, settled(s), l - el));
                    }
                }
            }
            along(g, e, step, &mut samples, &mut space, &self.control)?;
            timed.clear();
            for (i, &(frac, point, seg)) in samples.iter().enumerate() {
                if i % 4096 == 0 {
                    self.control.request_result()?;
                }
                let share = |de: u32| if de & 1 == 0 { frac } else { 1.0 - frac };
                let here = Snap {
                    edge: e,
                    frac,
                    point,
                    seg,
                    dist_m: 0.0,
                    original: None,
                };
                // (seconds, whether they're the route's own, and its metres if so).
                let (mut time, mut exact, metres) = if e == src.edge {
                    match self.to_point(g, m, &here).filter(|&(c, _, _)| c < next) {
                        Some((_, d, t)) => (t, true, d),
                        None if finished => (INF, false, INF),
                        None => ((haversine(src.point, point) / top_speed) as f32, false, INF),
                    }
                } else {
                    // The cheapest way in, and whether nothing still to come could beat it.
                    let best = entries
                        .iter()
                        .filter(|x| x.1.is_finite())
                        .map(|&(de, entry, at, w, secs, _, len)| (entry + portion(w, share(de)), at + portion(secs, share(de)), len + portion(el, share(de))))
                        .fold(None, |b: Option<(f32, f32, f32)>, x| if b.is_none_or(|b| x.0 < b.0) { Some(x) } else { b });
                    let final_answer = best.filter(|&(cost, _, _)| {
                        cost < next
                            || entries
                                .iter()
                                .all(|&(de, entry, _, w, _, _, _)| (entry.is_finite() && entry < below) || next + portion(w, share(de)) > cost)
                    });
                    match final_answer {
                        Some((_, t, d)) => (t.max(0.0), true, d.max(0.0)),
                        None if finished => (INF, false, INF),
                        None => {
                            // The earliest any route could get here: in through a
                            // settled direction, or one the bound's search entered.
                            let mut bound = INF;
                            for de in [e * 2, e * 2 + 1] {
                                if !m.usable(de) {
                                    continue;
                                }
                                let along = portion(m.seconds(de), share(de));
                                for x in entries.iter().filter(|x| x.0 == de && x.5) {
                                    bound = bound.min(x.2 + along);
                                }
                                let at = earliest.get(de);
                                if at.is_finite() {
                                    bound = bound.min(at + along);
                                }
                            }
                            (bound.max(0.0), false, INF)
                        }
                    }
                };
                let straight = if calm || long { haversine(src.point, point) } else { 0.0 };
                let long_trip = long && straight >= f64::from(m.p.long_leg_m);
                if time <= seconds && !exact {
                    out.bounded += 1;
                }
                let settled_answer = exact;
                if calm || long_trip {
                    let f = fastest.get_or_insert_with(|| {
                        let f = Fastest::new(g, m, src, seconds, &self.control);
                        out.work[0] += f.settled;
                        f
                    });
                    if let Some(reason) = f.stopped {
                        return Err(reason);
                    }
                    let quick = f.at(m, e, frac);
                    if quick <= seconds && quick < time {
                        let stands = |reference: f64| exact && f64::from(metres) <= crate::plan::detour_limit(&m.p, reference);
                        // The tree's route is /v1/route's unless the trip is
                        // long, or Calm's cap rejects it against the straight
                        // line and then against Direct's route.
                        let other = long_trip
                            || (calm
                                && !stands(straight)
                                && !stands({
                                    let c = cap.as_mut().unwrap();
                                    if !direct_searched {
                                        direct_searched = true;
                                        c.tree.forward_time_capped(g, c.direct, src, seconds, c.factor, c.budget);
                                        out.work[1] += c.tree.settled;
                                    }
                                    c.tree
                                        .to_point(g, c.direct, &here)
                                        .filter(|&(cost, _, _)| cost < c.tree.frontier() && c.tree.result().is_ok())
                                        .map_or(0.0, |(_, d, _)| f64::from(d))
                                }));
                        if other {
                            time = quick;
                            exact = false;
                            out.fastest += 1;
                            out.unsettled += usize::from(!settled_answer);
                        }
                    }
                }
                if direct_searched {
                    cap.as_ref().unwrap().tree.result()?;
                }
                timed.push(Timed { frac, point, time, exact });
            }
            visit(e, &timed);
        }
        // The streets beside those: reached, but with no way onto them in time.
        let Some(lo) = edges
            .iter()
            .map(|&e| g.coord(g.edge_from[e as usize]))
            .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1])])
        else {
            out.settled = out.work.iter().sum();
            return Ok(out);
        };
        let hi = edges
            .iter()
            .map(|&e| g.coord(g.edge_from[e as usize]))
            .fold(lo, |a, b| [a[0].max(b[0]), a[1].max(b[1])]);
        let (dy, dx) = (margin / 111_195.0, margin / (111_195.0 * lo[1].to_radians().cos().max(0.01)));
        let near = |p: [f64; 2]| p[0] >= lo[0] - dx && p[0] <= hi[0] + dx && p[1] >= lo[1] - dy && p[1] <= hi[1] + dy;
        let mut others: Vec<u32> = self.reached().map(|(id, _)| physical(id) >> 1).collect();
        others.sort_unstable();
        others.dedup();
        let mut points = Vec::new();
        for e in others {
            self.control.request_result()?;
            if edges.binary_search(&e).is_ok() || g.way_of(e * 2).has(crate::graph::W_FERRY) {
                continue;
            }
            if !near(g.coord(g.edge_from[e as usize])) && !near(g.coord(g.edge_to[e as usize])) {
                continue;
            }
            along(g, e, step, &mut samples, &mut space, &self.control)?;
            points.clear();
            points.extend(samples.iter().map(|s| s.1));
            beside(&points);
        }
        out.settled = out.work.iter().sum();
        Ok(out)
    }
}
